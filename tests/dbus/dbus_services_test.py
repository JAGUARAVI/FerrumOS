#!/usr/bin/env python3
"""FerrumOS desktop D-Bus services gate (BIOS, q35, TCG, e1000).

Boots one disposable FFS2 image and starts two independent native brokers:
the system bus with a real `.busconfig` policy and the session bus with its
built-in allow policy.  A real GLib/GDBus C client, the native CLI and the
native services do all protocol work in the guest; the host only builds the
image, stages the real shared libraries and reads the serial transcript.

What this proves:

  * a system and a session bus run side by side with separate names;
  * the `.busconfig` subset enforces own/send/receive allow and deny rules for
    a user and a group, last-match-wins, and logs every denial;
  * `.service` activation from `/usr/share/dbus-1/services` (logind) and from
    `/disk/etc/dbus-1/system-services` / `/disk/etc/dbus-1/services` (the
    fixture), including the failed Exec, the child-exit and restart paths;
  * a bidirectional `UNIX_FD` round trip through the activated service;
  * org.freedesktop.login1 ListSessions/LockSession/UnlockSession and
    CanPowerOff/CanReboot (refusal without --allow-power) over GDBus;
  * org.ferrum.Network1 and org.ferrum.Settings1 read the live kernel network
    snapshot and the shared settings store (a GDBus write is visible to the
    native `settings` CLI);
  * match rules and signals on the session bus, introspection and the bus
    Features property;
  * clean broker exit 0 for both buses and service exit through the closed
    bus connection.

Usage: tests/dbus/dbus_services_test.py [--keep] [--timeout SECONDS]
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
FS_BASE = os.path.join(BUILD, "ffs2.img")
KERNEL = os.path.join(BUILD, "kernel.bin")
STAGE1 = os.path.join(BUILD, "stage1.bin")
STAGE2 = os.path.join(BUILD, "stage2.bin")
HOSTFS = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
PROBE = os.path.join(BUILD, "dbus-services", "gdbus-probe")
PROBE_SRC = os.path.join(ROOT, "tests", "dbus", "gdbus_probe.c")
LOG = os.path.join(BUILD, "dbus-services.log")
SYSTEM_ADDR = "/test/system_bus"
SESSION_ADDR = "/test/session_bus"

BINS = {
    "dbusd": os.path.join(BUILD, "diskbin", "dbusd"),
    "dbus": os.path.join(BUILD, "diskbin", "dbus"),
    "dbus-test-service": os.path.join(BUILD, "diskbin", "dbus-test-service"),
    "logind": os.path.join(BUILD, "user", "logind.elf"),
    "loginctl": os.path.join(BUILD, "user", "loginctl.elf"),
    "netstatus": os.path.join(BUILD, "user", "netstatus.elf"),
    "settingsd": os.path.join(BUILD, "user", "settingsd.elf"),
    "settings": os.path.join(BUILD, "user", "settings.elf"),
}

TEST_POLICY = """<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <policy context="default">
    <allow/>
  </policy>
  <policy user="root">
    <allow eavesdrop="true"/>
    <deny own="org.ferrum.PolicyDenied"/>
  </policy>
  <policy group="root">
    <deny own="org.ferrum.GroupDenied"/>
  </policy>
  <policy context="default">
    <deny send_destination="org.ferrum.DeniedTarget"/>
    <deny receive_sender="org.ferrum.PolicySender" receive_type="signal"/>
  </policy>
</busconfig>
"""

TEST_SERVICE = """[D-BUS Service]
Name=org.ferrum.TestActivatable
Exec=/disk/bin/dbus-test-service
"""

BROKEN_SERVICE = """[D-BUS Service]
Name=org.ferrum.Broken
Exec=/disk/bin/does-not-exist
"""

BROKEN_CHILD = """[D-BUS Service]
Name=org.ferrum.BrokenChild
Exec=/bin/hello
"""

SCRIPTS = {
    "bus-features.sh": (
        f"/disk/bin/dbus --address {SYSTEM_ADDR} call org.freedesktop.DBus "
        "/org/freedesktop/DBus org.freedesktop.DBus.Properties.Get "
        "s:org.freedesktop.DBus s:Features\n"
    ),
    "bus-introspect.sh": (
        f"/disk/bin/dbus --address {SYSTEM_ADDR} introspect\n"
    ),
    "emit-session.sh": (
        f"/disk/bin/dbus --address {SESSION_ADDR} emit /org/ferrum/Session "
        "org.ferrum.Session.Ping s:session-hello\n"
    ),
    "monitor-session.sh": (
        f"/disk/bin/dbus --address {SESSION_ADDR} monitor --count 1 "
        "--timeout 90 --interface org.ferrum.Session --member Ping\n"
    ),
    "monitor-policy.sh": (
        f"/disk/bin/dbus --address {SYSTEM_ADDR} monitor --count 1 "
        "--timeout 120 --interface org.ferrum.Policy\n"
    ),
    "start-logind.sh": (
        f"/disk/bin/dbus --address {SYSTEM_ADDR} start org.freedesktop.login1\n"
    ),
    "create-session.sh": (
        f"/disk/bin/loginctl --address {SYSTEM_ADDR} create-session \"$1\" seat0\n"
    ),
    "gdbus.sh": (
        f"/disk/bin/gdbus-probe main {SYSTEM_ADDR} {SESSION_ADDR} \"$1\"\n"
    ),
    "settings-get.sh": "/bin/settings get theme\necho SETTINGS-GET-DONE\n",
    "loginctl-sessions.sh": (
        f"/disk/bin/loginctl --address {SYSTEM_ADDR} list-sessions\n"
    ),
    "call-broken.sh": (
        f"/disk/bin/dbus --address {SYSTEM_ADDR} call org.ferrum.Broken "
        "/org/ferrum/Broken org.ferrum.Broken.Call\n"
    ),
    "call-broken-child.sh": (
        f"/disk/bin/dbus --address {SYSTEM_ADDR} call org.ferrum.BrokenChild "
        "/org/ferrum/Broken org.ferrum.Broken.Call\n"
    ),
    "shutdown-system.sh": (
        f"/disk/bin/dbus --address {SYSTEM_ADDR} shutdown\n"
    ),
    "shutdown-session.sh": (
        f"/disk/bin/dbus --address {SESSION_ADDR} shutdown\n"
    ),
}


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
    fail(f"serial socket did not appear: {path}")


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

    def drain(self, seconds: float = 0.5) -> None:
        """Move currently available bytes into `all` without a marker."""
        end = time.time() + seconds
        while time.time() < end:
            r, _, _ = select.select([self.sock], [], [], 0.1)
            if not r:
                continue
            chunk = self.sock.recv(65536)
            if not chunk:
                break
            self.buf += chunk
        self.all += self.buf
        self.buf = b""

    def wait_contains(self, needle: bytes, timeout: float) -> bool:
        end = time.time() + timeout
        while time.time() < end:
            if needle in self.all:
                return True
            self.drain(0.2)
        return needle in self.all


class Session:
    def __init__(self, image: str, keep: bool = False):
        self.dir = tempfile.mkdtemp(prefix="ferrum-dbus-services-")
        self.keep = keep
        self.socket = os.path.join(self.dir, "serial.sock")
        self.image = image
        self.proc = None
        self.serial = None

    def start(self):
        env = dict(os.environ)
        env["QEMU_SLOTS"] = "1"
        cmd = [
            "qemu-system-x86_64", "-M", "q35", "-cpu", "max", "-m", "1536",
            "-smp", "1", "-display", "none", "-no-reboot",
            "-serial", f"unix:{self.socket},server=on,wait=on",
            "-nic", "user,model=e1000",
            "-vga", "std",
            "-drive", f"file={self.image},format=raw,if=ide",
        ]
        self.proc = subprocess.Popen(cmd, stdout=subprocess.DEVNULL,
                                     stderr=subprocess.DEVNULL, env=env)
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
    if os.path.exists(HOSTFS):
        return HOSTFS
    env = dict(os.environ)
    env["PATH"] = os.path.expanduser("~/.cargo/bin") + ":" + env.get("PATH", "")
    subprocess.run(["cargo", "build", "--release"], cwd=os.path.join(ROOT, "hostfs"),
                   check=True, env=env, stdout=subprocess.DEVNULL)
    return HOSTFS


def build_probe() -> list[tuple[str, str]]:
    """Compile the GDBus client and return its shared-library closure."""
    os.makedirs(os.path.dirname(PROBE), exist_ok=True)
    flags = subprocess.run(["pkg-config", "--cflags", "--libs", "gio-2.0"],
                           capture_output=True, text=True)
    if flags.returncode != 0:
        fail("pkg-config gio-2.0 failed; install libglib2.0-dev")
    cmd = ["gcc", "-O2", "-Wall", "-Wextra", "-o", PROBE, PROBE_SRC]
    cmd += flags.stdout.split()
    r = subprocess.run(cmd, capture_output=True, text=True)
    if r.returncode != 0:
        fail("gdbus probe build failed:\n" + r.stdout + r.stderr)
    ldd = subprocess.run(["ldd", PROBE], capture_output=True, text=True)
    if ldd.returncode != 0:
        fail("ldd failed for gdbus probe")
    pairs: list[tuple[str, str]] = []
    seen = set()
    for line in ldd.stdout.splitlines():
        line = line.strip()
        if "=>" in line:
            parts = line.split()
            if len(parts) < 3 or not parts[2].startswith("/"):
                continue
            # Stage under the SONAME the ELF's DT_NEEDED entry asks for, not
            # the fully-versioned real file name (`libgio-2.0.so.0`, not
            # `libgio-2.0.so.0.8000.0`).
            name = parts[0]
            path = os.path.realpath(parts[2])
        elif line.startswith("/"):
            path = os.path.realpath(line.split()[0])
            name = os.path.basename(path)
        else:
            continue
        if name in seen or name.startswith("ld-linux"):
            continue
        seen.add(name)
        pairs.append((path, f"/lib/{name}"))
    for cand in ("/lib64/ld-linux-x86-64.so.2",
                 "/usr/lib/x86_64-linux-gnu/ld-linux-x86-64.so.2"):
        if os.path.exists(cand):
            pairs.append((os.path.realpath(cand), "/lib64/ld-linux-x86-64.so.2"))
            break
    else:
        fail("missing host ld-linux-x86-64.so.2")
    return pairs


def put(hostfs: str, image: str, src: str, guest: str):
    r = subprocess.run([hostfs, "--image", image, "--put", src, guest],
                       capture_output=True, text=True)
    if r.returncode != 0:
        fail(f"hostfs put {guest}: {r.stdout}{r.stderr}")


def make_disk(work: str, libs: list[tuple[str, str]]) -> str:
    need = [FS_BASE, KERNEL, STAGE1, STAGE2, BIOS] + list(BINS.values())
    for path in need:
        if not os.path.exists(path):
            fail(f"missing build artifact {path}; run `make test-dbus-services`")
    fs = os.path.join(work, "ferrumfs.img")
    shutil.copyfile(FS_BASE, fs)
    hostfs = build_hostfs()
    for name, src in BINS.items():
        put(hostfs, fs, src, f"/bin/{name}")
    for src, guest in libs:
        put(hostfs, fs, src, guest)
    put(hostfs, fs, PROBE, "/bin/gdbus-probe")
    for name, text in SCRIPTS.items():
        path = os.path.join(work, name)
        with open(path, "w", encoding="ascii") as f:
            f.write(text)
        put(hostfs, fs, path, f"/scripts/{name}")
    files = {
        "/etc/dbus-1/system.conf": TEST_POLICY,
        "/etc/dbus-1/system-services/org.ferrum.Test.service": TEST_SERVICE,
        "/etc/dbus-1/system-services/org.ferrum.Broken.service": BROKEN_SERVICE,
        "/etc/dbus-1/system-services/org.ferrum.BrokenChild.service": BROKEN_CHILD,
        "/etc/dbus-1/services/org.ferrum.Test.service": TEST_SERVICE,
    }
    for guest, text in files.items():
        path = os.path.join(work, guest.strip("/").replace("/", "_"))
        with open(path, "w", encoding="ascii") as f:
            f.write(text)
        put(hostfs, fs, path, guest)
    disk = os.path.join(work, "disk.img")
    r = subprocess.run([sys.executable, os.path.join(ROOT, "tools", "mkdisk.py"),
                        "--stage1", STAGE1, "--stage2", STAGE2,
                        "--kernel", KERNEL, "--fs", fs, "--out", disk],
                       capture_output=True, text=True)
    if r.returncode != 0:
        fail("mkdisk failed:\n" + r.stdout + r.stderr)
    return disk


def wait_prompt(s: Session, timeout=60) -> bytes:
    return s.serial.read_until(b"ferrum:/# ", timeout)


def run_cmd(s: Session, command: str, marker: bytes, timeout=120) -> bytes:
    s.serial.send(command)
    out = s.serial.read_until(marker, timeout)
    out += wait_prompt(s, timeout)
    return out


def spawn_ready(s: Session, command: str, marker: bytes, timeout=120) -> bytes:
    """Spawn a long-lived guest process.

    The kernel shell prints its prompt before the new child emits its READY
    line, so waiting for a second prompt here would only burn the timeout.
    """
    s.serial.send(command)
    out = s.serial.read_until(marker, timeout)
    # The prompt normally precedes the child's READY line; if it has not been
    # consumed yet, collect it so the next serial command is safe.
    out += s.serial.read_until(b"ferrum:/# ", 2)
    return out


def spawn_cmd(s: Session, command: str, marker: bytes, timeout=120) -> bytes:
    s.serial.send(command)
    out = s.serial.read_until(marker, timeout)
    out += wait_prompt(s, timeout)
    return out


def need(out: bytes, needle: bytes, where: str):
    if needle not in out:
        fail(f"{where}: missing {needle!r}: {out[-2500:]!r}")


def run_script(s: Session, name: str, marker: bytes, timeout=120,
               args: str = "") -> bytes:
    cmd = f"run /bin/sh /disk/scripts/{name}"
    if args:
        cmd += " " + args
    return run_cmd(s, cmd, marker, timeout)


def check_no_panic(text: bytes):
    low = text.lower()
    if b"kernel panic" in low or b"kernel exception" in low:
        fail("kernel panic/exception in transcript")
    if b"GDBUS-DONE failures=0" not in text:
        fail("GDBus probe did not report a clean completion")


def wait_for(s: Session, needle: bytes, timeout: float) -> bytes:
    return s.serial.read_until(needle, timeout)


def run(disk: str, timeout: int, keep: bool) -> None:
    s = Session(disk, keep=keep)
    try:
        s.start()
        boot = s.serial.read_until(b"ferrum:/# ", 300)
        need(boot, b"FerrumOS", "boot")

        out = spawn_ready(
            s,
            f"spawn /disk/bin/dbusd --address {SYSTEM_ADDR}",
            b"DBUSD-READY", 90)
        need(out, b"DBUSD-READY", "system broker")
        need(out, b"bus=system", "system broker bus type")
        need(out, b"DBUSD-POLICY type=system", "system policy load")
        print("  system bus ready")

        out = spawn_ready(
            s,
            f"spawn /disk/bin/dbusd --session --address {SESSION_ADDR}",
            b"DBUSD-READY", 90)
        need(out, b"DBUSD-READY", "session broker")
        need(out, b"bus=session", "session broker bus type")
        need(out, b"DBUSD-POLICY type=session", "session policy load")
        print("  session bus ready")

        out = run_script(s, "bus-features.sh", b"DBUS-CALL-REPLY", 60)
        need(out, b"UnixFileDescriptorPassing", "bus Features")
        out = run_script(s, "bus-introspect.sh", b"DBUS-CALL-REPLY", 60)
        need(out, b"RequestName", "bus introspection")
        print("  PASS bus Features + introspection")

        # Session-bus match rule and signal delivery.
        mon = spawn_ready(s, "spawn /bin/sh /disk/scripts/monitor-session.sh",
                          b"DBUS-MONITOR-READY", 60)
        need(mon, b"DBUS-MONITOR-READY", "session monitor")
        out = run_script(s, "emit-session.sh", b"DBUS-EMIT-OK", 60)
        need(out, b"DBUS-EMIT-OK", "session emit")
        # The monitor's signal/DONE can arrive before or after the emit
        # process's shell prompt; `run_script` already collected everything up
        # to the prompt, so only read further when it is not there.
        mon = out
        if b"DBUS-MONITOR-DONE" not in mon:
            mon += s.serial.read_until(b"DBUS-MONITOR-DONE", 120)
            mon += wait_prompt(s, 30)
        need(mon, b"interface=org.ferrum.Session", "session signal")
        need(mon, b"member=Ping", "session signal member")
        need(mon, b'body=s "session-hello"', "session signal body")
        print("  PASS session match rule + signal")

        # Activate the shipped login1 service from /usr/share.
        out = run_script(s, "start-logind.sh", b"DBUS-START", 120)
        need(out, b"name=org.freedesktop.login1 result=1", "logind activation")
        out = run_script(s, "start-logind.sh", b"DBUS-START", 60)
        need(out, b"name=org.freedesktop.login1 result=2", "logind already running")
        print("  PASS shipped logind .service activation")

        # A live session leader for ListSessions/LockSession.
        s.serial.send("spawn /bin/sleep 300")
        sp = wait_prompt(s, 30)
        m = re.search(rb"spawn: pid (\d+)", sp)
        if not m:
            fail(f"could not spawn session leader: {sp[-1500:]!r}")
        leader = int(m.group(1))
        out = run_script(s, "create-session.sh", b"LOGINCTL-CREATE-SESSION",
                         60, str(leader))
        m = re.search(rb"LOGINCTL-CREATE-SESSION id=(\d+) path=(\S+)", out)
        if not m:
            fail(f"CreateSession failed: {out[-2000:]!r}")
        sid = m.group(1).decode()
        print(f"  logind session {sid} created")

        # The policy monitor must receive only the allowed signal (the denied
        # one comes first from org.ferrum.PolicySender).
        mon = spawn_ready(s, "spawn /bin/sh /disk/scripts/monitor-policy.sh",
                          b"DBUS-MONITOR-READY", 60)
        need(mon, b"DBUS-MONITOR-READY", "policy monitor")

        out = run_script(s, "gdbus.sh", b"GDBUS-DONE", max(300, timeout), sid)
        need(out, b"GDBUS-DONE failures=0", "GDBus probe")
        checks = [
            (b"GDBUS-HELLO bus=system", "GDBus system Hello"),
            (b"GDBUS-HELLO bus=session", "GDBus session Hello"),
            (b"GDBUS-POLICY-ERROR label=own-user name=org.freedesktop.DBus.Error.AccessDenied",
             "user own denial"),
            (b"GDBUS-POLICY-ERROR label=own-group name=org.freedesktop.DBus.Error.AccessDenied",
             "group own denial"),
            (b"GDBUS-POLICY-ERROR label=send-destination name=org.freedesktop.DBus.Error.AccessDenied",
             "send denial"),
            (b"GDBUS-ACTIVATABLE before=0", "test service not pre-running"),
            (b"GDBUS-ACTIVATION echo=activated", "test service auto-start"),
            (b"GDBUS-ACTIVATABLE after=1", "test service owns name"),
            (b"GDBUS-FD-ECHO data=FERRUM-DBUS-FD", "bidirectional fd passing"),
            (b"GDBUS-FD-REPLY-CONTENT data=reply-fd-payload", "fd in a method reply"),
            (b"GDBUS-MATCH-ARGS body=alpha,beta", "arg0+arg1 match rule delivery"),
            (b"GDBUS-MONITOR-READONLY", "BecomeMonitor accepted + monitor read-only"),
            (b"GDBUS-ACTIVATION-RESTART pid1=", "activation restart"),
            (b"GDBUS-SIGNAL-EMITTED sender=org.ferrum.PolicySender", "denied signal emitted"),
            (b"GDBUS-SIGNAL-CALLED sender=org.ferrum.TestActivatable", "allowed signal called"),
            (b"GDBUS-NETWORK present=1 address=10.0.2.15", "network service"),
            (b"GDBUS-SETTINGS theme-after=nocturne", "settings write"),
            (b"GDBUS-LOGIN1 sessions=1", "logind ListSessions"),
            (b"GDBUS-LOGIN1 lock=", "logind LockSession"),
            (b"GDBUS-LOGIN1 unlock=", "logind UnlockSession"),
            (b"GDBUS-LOGIN1 CanPowerOff=no", "logind honest power refusal"),
            (b"GDBUS-SESSION names=", "session bus ListNames"),
            (b"GDBUS-ISOLATION system-sees-session-name=0", "bus name isolation"),
            (b"GDBUS-SESSION-ACTIVATION echo=session-activated", "session activation"),
        ]
        for needle, label in checks:
            need(out, needle, label)
        m = re.search(rb"GDBUS-ACTIVATION-RESTART pid1=(\d+) pid2=(\d+)", out)
        if not m:
            fail("activation restart did not report both pids")
        owners = dict(re.findall(rb"GDBUS-OWNER label=([\w-]+) unique=(\S+)", out))
        if b"test-init" not in owners or b"test" not in owners or b"policy" not in owners:
            fail(f"GDBus did not report the name owners: {out[-2000:]!r}")
        if owners[b"test-init"] == owners[b"test"]:
            # A restarted process may legitimately reuse the same OS pid; the
            # broker connection identity must still be new.
            fail("activation restart reused the old connection identity")
        print("  PASS GDBus policy/activation/fd/login1/network/settings/session")

        mon = out
        if b"DBUS-MONITOR-DONE" not in mon:
            mon += s.serial.read_until(b"DBUS-MONITOR-DONE", 180)
            mon += wait_prompt(s, 30)
        signals = re.findall(rb"DBUS-MONITOR type=signal[^\r\n]*", mon)
        if not signals:
            fail(f"policy monitor saw no signal: {mon[-2000:]!r}")
        sig = signals[0]
        need(sig, b"interface=org.ferrum.Policy", "policy signal arrived")
        need(sig, b"member=TestSignal", "receive policy delivered allowed signal")
        need(sig, b"sender=" + owners[b"test"], "allowed signal sender")
        if owners[b"policy"] in sig or b"DeniedSignal" in sig:
            fail(f"receive policy leaked the denied signal: {sig[-1000:]!r}")
        print("  PASS receive policy dropped the denied sender")

        out = run_script(s, "settings-get.sh", b"SETTINGS-GET-DONE", 60)
        need(out, b"nocturne", "native settings CLI sees GDBus write")
        out = run_script(s, "loginctl-sessions.sh", b"LOGINCTL-SESSIONS", 60)
        need(out, b"LOGINCTL-SESSIONS count=1", "native loginctl session list")
        print("  PASS settings store + native logind listing")

        out = run_script(s, "call-broken.sh", b"DBUS-CALL-ERROR", 60)
        need(out, b"org.freedesktop.DBus.Error.Spawn.ExecFailed",
             "failed Exec activation error")
        out = run_script(s, "call-broken-child.sh", b"DBUS-CALL-ERROR", 60)
        need(out, b"org.freedesktop.DBus.Error.Spawn.ChildExited",
             "child-exit activation error")
        print("  PASS failed activation errors")

        # Clean shutdown of both brokers; carried services must notice the
        # closed connection and exit rather than staying live on a dead bus.
        out = run_script(s, "shutdown-system.sh", b"DBUSD-EXIT", 120)
        need(out, b"DBUSD-EXIT", "system broker shutdown")
        if not re.search(rb"pid \d+ exited \(0\)", out):
            tail = bytes(s.serial.all[-4096:])
            if not re.search(rb"pid \d+ exited \(0\)", tail):
                fail(f"system broker exit status not 0: {out[-2000:]!r}")
        out = run_script(s, "shutdown-session.sh", b"DBUSD-EXIT", 120)
        need(out, b"DBUSD-EXIT", "session broker shutdown")
        if not re.search(rb"pid \d+ exited \(0\)", out):
            tail = bytes(s.serial.all[-4096:])
            if not re.search(rb"pid \d+ exited \(0\)", tail):
                fail(f"session broker exit status not 0: {out[-2000:]!r}")
        print("  PASS clean system + session bus shutdown")

        for line in (b"SETTINGSD-EXIT code=0", b"NETSTATUS-EXIT code=0",
                     b"DBUS-TEST-SERVICE-EXIT code=0", b"LOGIND-EXIT code=0"):
            if not s.serial.wait_contains(line, 60):
                fail(f"service did not exit on bus close: {line!r}")
        print("  PASS services exit through the closed bus connection")

        allbytes = bytes(s.serial.all)
        for needle in (
            b"DBUSD-ACTIVATE name=org.ferrum.TestActivatable",
            b"DBUSD-POLICY-DENY action=own",
            b"DBUSD-POLICY-DENY action=send",
            b"DBUSD-POLICY-DENY action=receive",
            b"DBUSD-ACTIVATE-FAIL name=org.ferrum.Broken",
            b"DBUSD-ACTIVATE-EXIT name=org.ferrum.BrokenChild",
            b"DBUSD-SHUTDOWN",
        ):
            if needle not in allbytes:
                fail(f"transcript missing {needle!r}")
        check_no_panic(allbytes)
        s.serial.send("shutdown")
        time.sleep(1)
    finally:
        s.stop()
        try:
            with open(LOG, "wb") as f:
                f.write(bytes(s.serial.all))
        except Exception:
            pass


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--keep", action="store_true")
    ap.add_argument("--timeout", type=int, default=300)
    args = ap.parse_args()
    os.makedirs(os.path.dirname(LOG), exist_ok=True)
    for path in (BIOS, FS_BASE, KERNEL, STAGE1, STAGE2):
        if not os.path.exists(path):
            print(f"missing {path}; run `make`", file=sys.stderr)
            return 1
    for name, path in BINS.items():
        if not os.path.exists(path):
            print(f"missing {path}; run `make` / `user/build.sh`",
                  file=sys.stderr)
            return 1
    work = tempfile.mkdtemp(prefix="ferrum-dbus-services-img-")
    try:
        libs = build_probe()
        disk = make_disk(work, libs)
        print("== desktop D-Bus services (BIOS, q35, TCG, e1000) ==")
        run(disk, args.timeout, args.keep)
    except Fail as e:
        print(f"  FAIL {e}")
        print(f"  log: {LOG}")
        print("DBUS-SERVICES: FAIL")
        return 1
    finally:
        if not args.keep:
            shutil.rmtree(work, ignore_errors=True)
    print("  PASS system/session buses, policy, auto-start, fds, login1, network, settings")
    print(f"  log: {LOG}")
    print("DBUS-SERVICES: PASS")
    return 0


if __name__ == "__main__":
    sys.exit(main())
