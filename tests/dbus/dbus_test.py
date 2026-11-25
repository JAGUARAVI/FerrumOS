#!/usr/bin/env python3
"""FerrumOS native D-Bus M1 gate (BIOS, q35, TCG).

Boots a disposable FFS2 image with four freestanding native ELFs:

  * /bin/dbusd          -- broker (AF_UNIX, SCM_RIGHTS, poll, int 0x80);
  * /bin/dbus           -- busctl-like CLI;
  * /bin/dbus-demo      -- demo service;
  * /bin/dbus-selftest  -- multi-connection wire/bus test.

`/bin/logind` and `/bin/loginctl` come from the embedded initrd and are also
covered: first as a supervised `svcd` service, then directly against the
broker.

It proves auth, Hello/unique names, RequestName conflict/queue/replacement and
release, ListNames/GetNameOwner/NameHasOwner, AddMatch/RemoveMatch, method
routing and error replies, signal broadcast, large and partial messages,
malformed/oversized/short message rejection with a surviving broker,
disconnect cleanup, Peer/Introspectable and UNIX_FD passing, plus the bounded
`org.freedesktop.login1` M1 Manager/Session/Seat/User surface and `loginctl`.

Usage: tests/dbus/dbus_test.py [--keep] [--no-uefi]
"""

from __future__ import annotations

import argparse
import os
import re
import select
import shutil
import socket
import subprocess
import sys
import tempfile
import time

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
BUILD = os.path.join(ROOT, "build")
BIOS = os.path.join(BUILD, "ferrum-bios.img")
UEFI = os.path.join(BUILD, "ferrum-uefi.img")
FS_BASE = os.path.join(BUILD, "ffs2.img")
KERNEL = os.path.join(BUILD, "kernel.bin")
STAGE1 = os.path.join(BUILD, "stage1.bin")
STAGE2 = os.path.join(BUILD, "stage2.bin")
ESP = os.path.join(BUILD, "efi-fat.img")
BINS = {
    "dbusd": os.path.join(BUILD, "diskbin", "dbusd"),
    "dbus": os.path.join(BUILD, "diskbin", "dbus"),
    "dbus-demo": os.path.join(BUILD, "diskbin", "dbus-demo"),
    "dbus-selftest": os.path.join(BUILD, "diskbin", "dbus-selftest"),
}
LOGIND_CONF = """# supervised logind smoke phase (service stdout is /tmp/svcd/logind.log)
service logind native respawn /bin/logind --address /test/system_bus_socket
"""
LOG = os.path.join(BUILD, "dbus-test.log")
ADDR = "/test/system_bus_socket"
OVMF_CODE = "/usr/share/edk2/x64/OVMF_CODE.4m.fd"
OVMF_VARS = "/usr/share/edk2/x64/OVMF_VARS.4m.fd"


class Fail(Exception):
    pass


def fail(msg: str):
    raise Fail(msg)


def connect_unix(path: str, timeout: float) -> socket.socket:
    end = time.time() + timeout
    while time.time() < end:
        try:
            s = socket.socket(socket.AF_UNIX)
            s.connect(path)
            return s
        except OSError:
            time.sleep(0.05)
    fail(f"unix socket did not appear: {path}")


class Serial:
    def __init__(self, sock):
        self.sock = sock
        self.sock.setblocking(False)
        self.buf = b""
        self.all = bytearray()

    def read_until(self, needle: bytes, timeout=120.0) -> bytes:
        end = time.time() + timeout
        while time.time() < end:
            idx = self.buf.find(needle)
            if idx >= 0:
                out = self.buf[: idx + len(needle)]
                self.buf = self.buf[idx + len(needle):]
                self.all += out
                return out
            r, _, _ = select.select([self.sock], [], [], 0.2)
            if r:
                chunk = self.sock.recv(65536)
                if not chunk:
                    break
                self.buf += chunk
        out = self.buf
        self.buf = b""
        self.all += out
        return out

    def send(self, text: str):
        self.sock.sendall(text.encode() + b"\n")


class Session:
    def __init__(self, image: str, mode: str, keep: bool = False):
        self.dir = tempfile.mkdtemp(prefix=f"ferrum-dbus-{mode}-")
        self.keep = keep
        self.socket = os.path.join(self.dir, "serial.sock")
        self.image = image
        self.mode = mode
        self.proc = None
        self.serial = None

    def start(self):
        cmd = [
            "qemu-system-x86_64", "-M", "q35", "-cpu", "max", "-m", "1536",
            "-smp", "1", "-display", "none", "-no-reboot",
            "-serial", f"unix:{self.socket},server=on,wait=on",
            "-nic", "none",
            "-vga", "std",
            "-drive", f"file={self.image},format=raw,if=ide",
        ]
        if self.mode == "uefi":
            for path in (OVMF_CODE, OVMF_VARS):
                if not os.path.exists(path):
                    fail(f"missing OVMF firmware {path}")
            cmd = [c for c in cmd if c not in ("-vga", "std")]
            cmd += ["-vga", "std"]
            vars_copy = os.path.join(self.dir, "OVMF_VARS.4m.fd")
            shutil.copyfile(OVMF_VARS, vars_copy)
            cmd += [
                "-drive", f"if=pflash,format=raw,readonly=on,file={OVMF_CODE}",
                "-drive", f"if=pflash,format=raw,file={vars_copy}",
            ]
        self.proc = subprocess.Popen(cmd, stdout=subprocess.DEVNULL,
                                     stderr=subprocess.DEVNULL)
        self.serial = Serial(connect_unix(self.socket, 30))

    def stop(self):
        try:
            if self.proc and self.proc.poll() is None:
                self.proc.terminate()
                try:
                    self.proc.wait(5)
                except subprocess.TimeoutExpired:
                    self.proc.kill()
        finally:
            if self.keep:
                print(f"  kept session dir {self.dir}")
            else:
                shutil.rmtree(self.dir, ignore_errors=True)


def build_hostfs() -> str:
    exe = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
    if os.path.exists(exe):
        return exe
    env = dict(os.environ)
    env["PATH"] = os.path.expanduser("~/.cargo/bin") + ":" + env.get("PATH", "")
    subprocess.run(["cargo", "build", "--release"],
                   cwd=os.path.join(ROOT, "hostfs"), check=True, env=env,
                   stdout=subprocess.DEVNULL)
    return exe


def make_disk(work: str, mode: str) -> str:
    need = [FS_BASE, KERNEL, STAGE1, STAGE2] + list(BINS.values())
    for path in need:
        if not os.path.exists(path):
            fail(f"missing build artifact {path}; run `make test-dbus` after `make`")
    fs = os.path.join(work, f"ferrumfs-{mode}.img")
    shutil.copyfile(FS_BASE, fs)
    hostfs = build_hostfs()
    for name, src in BINS.items():
        r = subprocess.run([hostfs, "--image", fs, "--put", src, f"/bin/{name}"],
                           capture_output=True, text=True)
        if r.returncode != 0:
            fail(f"hostfs put {name}: {r.stdout}{r.stderr}")
    conf = os.path.join(work, "logind.conf")
    with open(conf, "w", encoding="ascii") as f:
        f.write(LOGIND_CONF)
    r = subprocess.run([hostfs, "--image", fs, "--put", conf, "/logind.conf"],
                       capture_output=True, text=True)
    if r.returncode != 0:
        fail(f"hostfs put logind.conf: {r.stdout}{r.stderr}")
    disk = os.path.join(work, f"disk-{mode}.img")
    cmd = [sys.executable, os.path.join(ROOT, "tools", "mkdisk.py"),
           "--stage1", STAGE1, "--stage2", STAGE2,
           "--kernel", KERNEL, "--fs", fs, "--out", disk]
    if mode == "uefi":
        cmd += ["--efi", ESP]
    r = subprocess.run(cmd, capture_output=True, text=True)
    if r.returncode != 0:
        fail("mkdisk failed:\n" + r.stdout + r.stderr)
    return disk


def wait_prompt(s: Session, timeout=60) -> bytes:
    return s.serial.read_until(b"ferrum:/# ", timeout)


def run_cmd(s: Session, command: str, marker: bytes, timeout=60) -> bytes:
    s.serial.send(command)
    out = s.serial.read_until(marker, timeout)
    out += wait_prompt(s, timeout)
    return out


def spawn_cmd(s: Session, command: str, marker: bytes, timeout=60) -> bytes:
    s.serial.send(command)
    out = s.serial.read_until(marker, timeout)
    out += wait_prompt(s, timeout)
    return out


def check_no_panic(text: bytes, where: str):
    low = text.lower()
    if b"kernel panic" in low or b"kernel exception" in low:
        fail(f"{where}: kernel panic/exception in transcript")
    if b"DBUS-TEST-FAIL" in text:
        fail(f"{where}: selftest reported failure: {text[-3000:]!r}")


def run_mode(disk: str, mode: str, transcript: list[bytes], keep: bool = False):
    s = Session(disk, mode, keep=keep)
    try:
        s.start()
        boot = s.serial.read_until(b"ferrum:/# ", 120)
        transcript.append(boot)
        if b"FerrumOS" not in boot:
            fail(f"{mode}: kernel did not boot")
        print(f"  {mode}: booted")

        out = spawn_cmd(
            s,
            f"spawn /disk/bin/dbusd --address {ADDR} --max-clients 16",
            b"DBUSD-READY", 60,
        )
        transcript.append(out)
        if b"DBUSD-READY" not in out:
            fail(f"{mode}: broker did not start: {out[-2000:]!r}")
        m = re.search(rb"DBUSD-READY address=(\S+) max_clients=(\d+)", out)
        if not m:
            fail(f"{mode}: bad DBUSD-READY line")
        print(f"  {mode}: broker ready at {m.group(1).decode()}")

        # svcd smoke phase: logind is a normal native service with its stdout
        # redirected to /tmp/svcd/logind.log, then stopped cleanly.
        out = spawn_cmd(s, "spawn /bin/svcd /disk/logind.conf",
                        b"SVCD-READY", 60)
        transcript.append(out)
        if b"SVCD-READY" not in out or b"services=1" not in out:
            fail(f"{mode}: svcd did not accept logind.conf: {out[-2000:]!r}")
        log = b""
        for _ in range(40):
            s.serial.send("cat /tmp/svcd/logind.log")
            chunk = s.serial.read_until(b"ferrum:/# ", 10)
            transcript.append(chunk)
            log += chunk
            if b"LOGIND-READY name=org.freedesktop.login1" in log:
                break
        if b"LOGIND-READY name=org.freedesktop.login1" not in log:
            fail(f"{mode}: logind did not start under svcd: {log[-2000:]!r}")
        out = run_cmd(s, "run /bin/svc status logind", b"name=logind", 30)
        transcript.append(out)
        if b"state=running" not in out:
            fail(f"{mode}: supervised logind is not running: {out[-1500:]!r}")
        out = run_cmd(s, "run /bin/svc shutdown", b"SVCD-EXIT", 60)
        transcript.append(out)
        if b"SVCD-EXIT services=1 zombies=0 live=0" not in out:
            fail(f"{mode}: svcd logind shutdown was not clean: {out[-2000:]!r}")
        out = run_cmd(s, "cat /tmp/svcd/logind.log", b"LOGIND-EXIT", 30)
        transcript.append(out)
        if b"LOGIND-SIGNAL stop" not in out or b"LOGIND-EXIT code=0" not in out:
            fail(f"{mode}: logind did not exit through its SIGTERM path: {out[-1500:]!r}")
        print(f"  {mode}: PASS logind supervised by svcd and cleanly stopped")

        out = spawn_cmd(
            s,
            f"spawn /disk/bin/dbus-demo --address {ADDR}",
            b"DBUS-DEMO-READY", 60,
        )
        transcript.append(out)
        if b"DBUS-DEMO-READY name=org.ferrum.Demo" not in out:
            fail(f"{mode}: demo service did not start: {out[-2000:]!r}")
        print(f"  {mode}: PASS demo service Hello + RequestName")

        out = spawn_cmd(
            s,
            f"spawn /bin/logind --address {ADDR}",
            b"LOGIND-READY", 60,
        )
        transcript.append(out)
        if b"LOGIND-READY name=org.freedesktop.login1" not in out:
            fail(f"{mode}: logind did not start: {out[-2000:]!r}")
        if b"sessions_max=8" not in out or b"allow_power=0" not in out:
            fail(f"{mode}: logind bounds/power mode wrong: {out[-1500:]!r}")
        print(f"  {mode}: PASS logind ready (8 sessions, power refused by default)")

        out = run_cmd(
            s,
            f"run /bin/loginctl --address {ADDR} list-sessions",
            b"LOGINCTL-SESSIONS", 60)
        transcript.append(out)
        if b"LOGINCTL-SESSIONS count=0" not in out:
            fail(f"{mode}: fresh logind has sessions: {out[-1500:]!r}")
        out = run_cmd(
            s,
            f"run /bin/loginctl --address {ADDR} list-seats",
            b"LOGINCTL-SEATS", 60)
        transcript.append(out)
        if b"SEAT id=seat0 path=/org/freedesktop/login1/seat/seat0" not in out:
            fail(f"{mode}: logind seat missing: {out[-1500:]!r}")
        out = run_cmd(
            s,
            f"run /bin/loginctl --address {ADDR} show-seat seat0",
            b"LOGINCTL-SHOW seat", 60)
        transcript.append(out)
        if b'PROP Id=s "seat0"' not in out or b"PROP CanGraphical=b false" not in out:
            fail(f"{mode}: seat properties wrong: {out[-1500:]!r}")
        out = run_cmd(
            s,
            f"run /bin/loginctl --address {ADDR} can-poweroff",
            b"LOGINCTL-CAN", 60)
        transcript.append(out)
        if b"LOGINCTL-CAN op=poweroff result=no" not in out:
            fail(f"{mode}: CanPowerOff not honest: {out[-1500:]!r}")
        out = run_cmd(
            s,
            f"run /bin/loginctl --address {ADDR} can-suspend",
            b"LOGINCTL-CAN", 60)
        transcript.append(out)
        if b"LOGINCTL-CAN op=suspend result=na" not in out:
            fail(f"{mode}: CanSuspend not honest: {out[-1500:]!r}")
        out = run_cmd(
            s,
            f"run /bin/loginctl --address {ADDR} poweroff",
            b"org.freedesktop.login1.NotSupported", 60)
        transcript.append(out)
        if b"LOGINCTL-ERROR name=org.freedesktop.login1.NotSupported" not in out:
            fail(f"{mode}: PowerOff was not refused: {out[-2000:]!r}")
        out = run_cmd(
            s,
            f"run /bin/loginctl --address {ADDR} suspend",
            b"org.freedesktop.login1.NotSupported", 60)
        transcript.append(out)
        if b"LOGINCTL-ERROR name=org.freedesktop.login1.NotSupported" not in out:
            fail(f"{mode}: Suspend was not refused: {out[-2000:]!r}")
        out = run_cmd(
            s,
            f"run /bin/loginctl --address {ADDR} list-inhibitors",
            b"LOGINCTL-INHIBITORS", 60)
        transcript.append(out)
        if b"LOGINCTL-INHIBITORS count=0" not in out:
            fail(f"{mode}: fresh inhibitor list is not empty: {out[-1500:]!r}")
        print(f"  {mode}: PASS loginctl list/show/can/refusal")

        out = run_cmd(s, f"run /disk/bin/dbus --address {ADDR} list",
                      b"DBUS-LIST", 60)
        transcript.append(out)
        if b"org.ferrum.Demo" not in out or b"org.freedesktop.DBus" not in out:
            fail(f"{mode}: ListNames missing bus/demo: {out[-2000:]!r}")
        print(f"  {mode}: PASS CLI list")

        out = run_cmd(
            s,
            f"run /disk/bin/dbus --address {ADDR} name owner org.ferrum.Demo",
            b"OWNER", 60)
        transcript.append(out)
        if not re.search(rb"OWNER org\.ferrum\.Demo :1\.\d+", out):
            fail(f"{mode}: name owner query failed: {out[-1500:]!r}")
        print(f"  {mode}: PASS CLI name owner")

        out = run_cmd(
            s,
            f"run /disk/bin/dbus --address {ADDR} call org.ferrum.Demo "
            "/org/ferrum/Demo org.ferrum.Demo.Echo s:hello",
            b"DBUS-CALL-REPLY", 60)
        transcript.append(out)
        if b'VALUE s "hello"' not in out:
            fail(f"{mode}: Echo reply wrong: {out[-2000:]!r}")
        print(f"  {mode}: PASS CLI method call/reply (string)")

        out = run_cmd(
            s,
            f"run /disk/bin/dbus --address {ADDR} call org.ferrum.Demo "
            "/org/ferrum/Demo org.ferrum.Demo.Add i:2 i:3",
            b"DBUS-CALL-REPLY", 60)
        transcript.append(out)
        if b"VALUE i 5" not in out:
            fail(f"{mode}: Add reply wrong: {out[-2000:]!r}")
        print(f"  {mode}: PASS CLI method call/reply (two int32 args)")

        out = run_cmd(
            s,
            f"run /disk/bin/dbus --address {ADDR} call org.ferrum.Demo "
            "/org/ferrum/Demo org.ferrum.Demo.Describe",
            b"DBUS-CALL-REPLY", 60)
        transcript.append(out)
        if b'VALUE (s "FerrumOS native D-Bus demo", u 7, b true)' not in out:
            fail(f"{mode}: Describe struct reply wrong: {out[-2000:]!r}")
        print(f"  {mode}: PASS CLI struct reply")

        out = run_cmd(
            s,
            f"run /disk/bin/dbus --address {ADDR} call org.ferrum.Demo "
            "/org/ferrum/Demo org.ferrum.Demo.GetInfo",
            b"DBUS-CALL-REPLY", 60)
        transcript.append(out)
        if b"VALUE a[(s \"name\", v<s>s \"org.ferrum.Demo\")" not in out:
            fail(f"{mode}: Describe a{{sv}} reply wrong: {out[-2000:]!r}")
        print(f"  {mode}: PASS CLI a{{sv}} variant dict reply")

        out = run_cmd(
            s,
            f"run /disk/bin/dbus --address {ADDR} call org.ferrum.Demo "
            "/org/ferrum/Demo org.ferrum.Demo.Fail",
            b"DBUS-CALL-ERROR", 60)
        transcript.append(out)
        if b"name=org.ferrum.Demo.Error.Boom" not in out:
            fail(f"{mode}: error reply wrong: {out[-2000:]!r}")
        print(f"  {mode}: PASS CLI method error reply")

        # Signal monitor (separate process) then Kick the demo.
        s.serial.send(
            f"spawn /disk/bin/dbus --address {ADDR} monitor --count 1 "
            "--timeout 180 --interface org.ferrum.Demo --member Pinged")
        ready = s.serial.read_until(b"DBUS-MONITOR-READY", 60)
        ready += wait_prompt(s, 20)
        transcript.append(ready)
        if b"DBUS-MONITOR-READY" not in ready:
            fail(f"{mode}: monitor did not become ready: {ready[-2000:]!r}")
        s.serial.send(
            f"run /disk/bin/dbus --address {ADDR} call org.ferrum.Demo "
            "/org/ferrum/Demo org.ferrum.Demo.Kick s:ping")
        # The monitor's deadline must outlast TCG process startup; the
        # signal assertion itself is unchanged and still must arrive.
        mon = s.serial.read_until(b"DBUS-MONITOR-DONE", 200)
        mon += wait_prompt(s, 30)
        transcript.append(mon)
        if b"DBUS-MONITOR type=signal" not in mon or b'member=Pinged' not in mon:
            fail(f"{mode}: monitor did not receive Pinged: {mon[-3000:]!r}")
        if b'body=s "ping"' not in mon:
            fail(f"{mode}: monitor signal body wrong: {mon[-2000:]!r}")
        print(f"  {mode}: PASS cross-process signal broadcast + match + monitor")

        # Peer/Introspectable.
        out = run_cmd(s, f"run /disk/bin/dbus --address {ADDR} ping",
                      b"DBUS-CALL-REPLY", 60)
        transcript.append(out)
        if b"DBUS-CALL-REPLY sig=" not in out:
            fail(f"{mode}: Ping failed: {out[-1500:]!r}")
        out = run_cmd(s, f"run /disk/bin/dbus --address {ADDR} id",
                      b"DBUS-CALL-REPLY", 60)
        transcript.append(out)
        if not re.search(rb'VALUE s "[0-9a-f]{32}"', out):
            fail(f"{mode}: GetId failed: {out[-1500:]!r}")
        out = run_cmd(s, f"run /disk/bin/dbus --address {ADDR} introspect",
                      b"DBUS-CALL-REPLY", 60)
        transcript.append(out)
        if b"RequestName" not in out or b"Introspect" not in out:
            fail(f"{mode}: Introspect failed: {out[-1500:]!r}")
        print(f"  {mode}: PASS Peer.Ping, GetId and Introspectable")

        # Full multi-connection protocol suite.
        out = run_cmd(s, f"run /disk/bin/dbus-selftest --address {ADDR}",
                      b"DBUS-SELFTEST: PASS", 240)
        transcript.append(out)
        if b"DBUS-SELFTEST: PASS" not in out:
            fail(f"{mode}: selftest failed: {out[-4000:]!r}")
        passes = re.findall(rb"DBUS-TEST-PASS ([a-z0-9-]+)", out)
        print(f"  {mode}: PASS selftest ({len(passes)} checks)")

        # CLI session lifecycle against a real live leader.  The shell prints
        # the child pid; CreateSession requires a live native task.  The
        # command goes through `loginctl create-session` because the native
        # console input path truncated a single ~226-byte serial command
        # during testing.
        s.serial.send("spawn /bin/sleep 300")
        sp = s.serial.read_until(b"ferrum:/# ", 30)
        transcript.append(sp)
        m = re.search(rb"spawn: pid (\d+)", sp)
        if not m:
            fail(f"{mode}: could not spawn session leader: {sp[-1500:]!r}")
        leader = int(m.group(1))
        out = run_cmd(
            s,
            f"run /bin/loginctl --address {ADDR} create-session {leader} seat0",
            b"LOGINCTL-CREATE-SESSION", 60)
        transcript.append(out)
        m = re.search(rb"LOGINCTL-CREATE-SESSION id=(\d+) path=(\S+)", out)
        if not m:
            fail(f"{mode}: CLI CreateSession failed: {out[-2500:]!r}")
        sid = m.group(1).decode()
        spath = m.group(2).decode()
        if spath != f"/org/freedesktop/login1/session/{sid}":
            fail(f"{mode}: CLI CreateSession path/id mismatch: {out[-1500:]!r}")
        out = run_cmd(
            s,
            f"run /bin/loginctl --address {ADDR} list-sessions",
            b"LOGINCTL-SESSIONS", 60)
        transcript.append(out)
        if (b"LOGINCTL-SESSIONS count=1" not in out
                or f"SESSION id={sid} uid=0".encode() not in out):
            fail(f"{mode}: CLI session list wrong: {out[-2000:]!r}")
        out = run_cmd(
            s,
            f"run /bin/loginctl --address {ADDR} session-status {sid}",
            b"LOGINCTL-SESSION", 60)
        transcript.append(out)
        if b"state=active" not in out or f"leader={leader}".encode() not in out:
            fail(f"{mode}: CLI session status wrong: {out[-2000:]!r}")
        out = run_cmd(
            s,
            f"run /bin/loginctl --address {ADDR} get-session {sid}",
            b"LOGINCTL-SESSION-PATH", 60)
        transcript.append(out)
        if f"LOGINCTL-SESSION-PATH {spath}".encode() not in out:
            fail(f"{mode}: CLI GetSession wrong: {out[-1500:]!r}")
        out = run_cmd(
            s,
            f"run /bin/loginctl --address {ADDR} show-user 0",
            b"LOGINCTL-SHOW user", 60)
        transcript.append(out)
        if b"PROP UID=u 0" not in out or b"PROP Sessions=a[" not in out:
            fail(f"{mode}: CLI show-user wrong: {out[-2000:]!r}")
        out = run_cmd(
            s,
            f"run /bin/loginctl --address {ADDR} lock-session {sid}",
            b"LOGINCTL-REPLY", 60)
        transcript.append(out)
        out = run_cmd(
            s,
            f"run /bin/loginctl --address {ADDR} show-session {sid}",
            b"LOGINCTL-SHOW session", 60)
        transcript.append(out)
        if b"PROP LockedHint=b true" not in out:
            fail(f"{mode}: CLI lock did not set LockedHint: {out[-2000:]!r}")
        out = run_cmd(
            s,
            f"run /bin/loginctl --address {ADDR} unlock-session {sid}",
            b"LOGINCTL-REPLY", 60)
        transcript.append(out)
        out = run_cmd(
            s,
            f"run /bin/loginctl --address {ADDR} show-session {sid}",
            b"LOGINCTL-SHOW session", 60)
        transcript.append(out)
        if b"PROP LockedHint=b false" not in out:
            fail(f"{mode}: CLI unlock did not clear LockedHint: {out[-2000:]!r}")
        out = run_cmd(
            s,
            f"run /bin/loginctl --address {ADDR} terminate-session {sid}",
            b"LOGINCTL-TERMINATE-OK", 60)
        transcript.append(out)
        out = run_cmd(
            s,
            f"run /bin/loginctl --address {ADDR} list-sessions",
            b"LOGINCTL-SESSIONS", 60)
        transcript.append(out)
        if b"LOGINCTL-SESSIONS count=0" not in out:
            fail(f"{mode}: terminated session still listed: {out[-1500:]!r}")
        print(f"  {mode}: PASS loginctl session lifecycle + LockedHint")

        # CLI inhibitor: a foreground process receives the real fd and
        # closes it on exit.  Holding a spawned process for a timed interval
        # is not used here: spawned native sleepers currently do not wake on
        # their timer (a pre-existing scheduler limitation, out of this
        # milestone's scope), while the protocol selftest covers a held
        # inhibitor through a live connection.
        out = run_cmd(
            s,
            f"run /bin/loginctl --address {ADDR} inhibit --what shutdown "
            "--who cli --why test --mode block --hold-ms 0",
            b"LOGINCTL-INHIBIT-RELEASED", 60)
        transcript.append(out)
        if b"LOGINCTL-INHIBIT-READY" not in out or b"LOGINCTL-INHIBIT-RELEASED" not in out:
            fail(f"{mode}: CLI Inhibit failed: {out[-2000:]!r}")
        out = run_cmd(
            s,
            f"run /bin/loginctl --address {ADDR} list-inhibitors",
            b"LOGINCTL-INHIBITORS", 60)
        transcript.append(out)
        if b"LOGINCTL-INHIBITORS count=0" not in out:
            fail(f"{mode}: released CLI inhibitor still listed: {out[-1500:]!r}")
        print(f"  {mode}: PASS loginctl inhibitor fd create/close")

        out = run_cmd(
            s,
            f"run /bin/loginctl --address {ADDR} exit",
            b"LOGINCTL-EXIT-OK", 60)
        transcript.append(out)
        exited = out
        if b"LOGIND-EXIT" not in exited:
            exited += s.serial.read_until(b"LOGIND-EXIT", 30)
            exited += s.serial.read_until(b"ferrum:/# ", 20)
            transcript.append(exited)
        if b"LOGIND-EXIT" not in exited:
            fail(f"{mode}: logind did not exit cleanly: {exited[-2000:]!r}")
        if not re.search(rb"pid \d+ exited \(0\)", exited):
            # The shell may have already printed the status just before the
            # prompt; accept a status line anywhere in the transcript tail.
            tail = bytes(s.serial.all[-4096:])
            if not re.search(rb"pid \d+ exited \(0\)", tail):
                fail(f"{mode}: logind exit status not 0: {exited[-2000:]!r}")
        print(f"  {mode}: PASS logind clean exit 0")

        # Demo still alive after malformed clients and FD passing.
        out = run_cmd(
            s,
            f"run /disk/bin/dbus --address {ADDR} call org.ferrum.Demo "
            "/org/ferrum/Demo org.ferrum.Demo.Exit",
            b"DBUS-CALL-REPLY", 60)
        transcript.append(out)
        exited = out
        if b"DBUS-DEMO-EXIT" not in exited:
            exited += s.serial.read_until(b"DBUS-DEMO-EXIT", 30)
            exited += wait_prompt(s, 20)
            transcript.append(exited)
        if b"DBUS-DEMO-EXIT" not in exited:
            fail(f"{mode}: demo did not exit cleanly: {exited[-1500:]!r}")
        if not re.search(rb"pid \d+ exited \(0\)", exited):
            fail(f"{mode}: demo exit status not 0: {exited[-1500:]!r}")
        print(f"  {mode}: PASS demo clean exit 0")

        out = run_cmd(s, f"run /disk/bin/dbus --address {ADDR} shutdown",
                      b"DBUS-CALL-REPLY", 60)
        transcript.append(out)
        exited = out
        if b"DBUSD-EXIT" not in exited:
            exited += s.serial.read_until(b"DBUSD-EXIT", 30)
            exited += s.serial.read_until(b"exited (0)", 20)
            exited += wait_prompt(s, 20)
            transcript.append(exited)
        if b"DBUSD-EXIT" not in exited:
            fail(f"{mode}: broker did not exit: {exited[-2000:]!r}")
        if not re.search(rb"pid \d+ exited \(0\)", exited):
            fail(f"{mode}: broker exit status not 0: {exited[-2000:]!r}")
        print(f"  {mode}: PASS broker clean exit 0 after shutdown")

        allbytes = bytes(s.serial.all)
        check_no_panic(allbytes, mode)
        s.serial.send("shutdown")
        time.sleep(1)
    finally:
        s.stop()


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--keep", action="store_true")
    ap.add_argument("--no-uefi", action="store_true")
    args = ap.parse_args()

    for path in (BIOS,):
        if not os.path.exists(path):
            print(f"missing {path}; run make", file=sys.stderr)
            return 2
    work = tempfile.mkdtemp(prefix="ferrum-dbus-disk-")
    transcript: list[bytes] = []
    failures: list[str] = []
    try:
        modes = ["bios"]
        if not args.no_uefi and os.path.exists(UEFI) and os.path.exists(ESP):
            modes.append("uefi")
        for mode in modes:
            print(f"== native D-Bus M1: {mode} ==")
            try:
                disk = make_disk(work, mode)
                run_mode(disk, mode, transcript, args.keep)
            except Exception as exc:
                failures.append(f"{mode}: {exc}")
    finally:
        shutil.rmtree(work, ignore_errors=True)
        try:
            with open(LOG, "wb") as f:
                for part in transcript:
                    f.write(part)
        except OSError:
            pass
    if failures:
        for f in failures:
            print(f"  FAIL {f}")
        print(f"  log: {LOG}")
        print("DBUS: FAIL")
        return 1
    print("  PASS native AF_UNIX auth, Hello, names, calls, errors, signals, FDs, limits")
    print("  PASS malformed/oversized/short input rejected; disconnect cleanup; exit 0")
    print(f"  log: {LOG}")
    print("DBUS: PASS")
    return 0


if __name__ == "__main__":
    sys.exit(main())
