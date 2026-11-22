#!/usr/bin/env python3
"""FerrumOS native D-Bus M1 gate (BIOS, q35, TCG).

Boots a disposable FerrumFS image with four freestanding native ELFs:

  * /bin/dbusd          -- broker (AF_UNIX, SCM_RIGHTS, poll, int 0x80);
  * /bin/dbus           -- busctl-like CLI;
  * /bin/dbus-demo      -- demo service;
  * /bin/dbus-selftest  -- multi-connection wire/bus test.

It proves auth, Hello/unique names, RequestName conflict/queue/replacement and
release, ListNames/GetNameOwner/NameHasOwner, AddMatch/RemoveMatch, method
routing and error replies, signal broadcast, large and partial messages,
malformed/oversized/short message rejection with a surviving broker,
disconnect cleanup, Peer/Introspectable and UNIX_FD passing.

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
FS_BASE = os.path.join(BUILD, "ferrumfs.img")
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

        out = spawn_cmd(
            s,
            f"spawn /disk/bin/dbus-demo --address {ADDR}",
            b"DBUS-DEMO-READY", 60,
        )
        transcript.append(out)
        if b"DBUS-DEMO-READY name=org.ferrum.Demo" not in out:
            fail(f"{mode}: demo service did not start: {out[-2000:]!r}")
        print(f"  {mode}: PASS demo service Hello + RequestName")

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
            "--interface org.ferrum.Demo --member Pinged")
        ready = s.serial.read_until(b"DBUS-MONITOR-READY", 60)
        ready += wait_prompt(s, 20)
        transcript.append(ready)
        if b"DBUS-MONITOR-READY" not in ready:
            fail(f"{mode}: monitor did not become ready: {ready[-2000:]!r}")
        s.serial.send(
            f"run /disk/bin/dbus --address {ADDR} call org.ferrum.Demo "
            "/org/ferrum/Demo org.ferrum.Demo.Kick s:ping")
        mon = s.serial.read_until(b"DBUS-MONITOR-DONE", 60)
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
