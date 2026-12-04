#!/usr/bin/env python3
"""FerrumOS full D-Bus environment gate (BIOS, q35, TCG).

The guest does all protocol work.  The host only builds the real libdbus-1
client, stages the real shared objects into a disposable FFS2 image and reads
the serial transcript.

What is proven from the transcript:

  * native `dbusd` speaks the D-Bus wire protocol over AF_UNIX and the real
    libdbus-1.so.3 client completes EXTERNAL auth + Hello;
  * a libdbus client owns a well-known name, emits a signal, and a second
    libdbus process receives it; the native `/bin/dbus` client receives the
    same broadcast;
  * NameOwnerChanged is delivered to a native monitor;
  * a `/usr/share/dbus-1/services/*.service` file activates `logind` on the
    first call to `org.freedesktop.login1` (StartServiceByName also works);
  * `org.freedesktop.DBus.Properties` works on the bus and on logind, and the
    notification service exports Properties + ObjectManager + Introspectable;
  * `org.freedesktop.Notifications` Notify/CloseNotification/NotificationClosed
    and ActionInvoked round trips, including the explicit InvokeAction control
    path and a native notify-send client;
  * every process exits 0 and the broker shuts down cleanly.

The libdbus client and shared objects are the host's Ubuntu 24.04 packages
(dbus 1.14.10, libdbus-1-3; LGPL-2.1+/AFL-2.1 dual license for dbus,
libsystemd LGPL-2.1+, libcap BSD-3-Clause/GPL-2.0, libgcrypt/libgpg-error
LGPL-2.1+, liblz4 BSD-2-Clause, liblzma public domain, libzstd BSD-3-Clause/
GPL-2.0, glibc LGPL-2.1+).  They are copied into the disposable test image at
runtime; no binary is committed to the repository.

Usage: tests/dbus/dbus_full_test.py [--keep] [--timeout SECONDS]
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
DBUSD = os.path.join(BUILD, "diskbin", "dbusd")
DBUS = os.path.join(BUILD, "diskbin", "dbus")
PROBE = os.path.join(BUILD, "dbus-full", "libdbus-probe")
PROBE_STATIC = os.path.join(BUILD, "dbus-full", "libdbus-probe-static")
PROBE_SRC = os.path.join(ROOT, "tests", "dbus", "libdbus_probe.c")
PROBE_STUBS = os.path.join(ROOT, "tests", "dbus", "libdbus_stubs.c")
LOG = os.path.join(BUILD, "dbus-full.log")
ADDR = "/run/dbus/system_bus_socket"

# Host libraries resolved to their real files and installed under the SONAME
# the guest loader asks for.  The guest's in-tree ld.so searches /lib and
# /disk/lib.
LIBS = [
    ("libdbus-1.so.3", [
        "/usr/lib/x86_64-linux-gnu/libdbus-1.so.3",
        "/lib/x86_64-linux-gnu/libdbus-1.so.3",
    ]),
    ("libsystemd.so.0", [
        "/usr/lib/x86_64-linux-gnu/libsystemd.so.0",
        "/lib/x86_64-linux-gnu/libsystemd.so.0",
    ]),
    ("libcap.so.2", [
        "/usr/lib/x86_64-linux-gnu/libcap.so.2",
        "/lib/x86_64-linux-gnu/libcap.so.2",
    ]),
    ("libgcrypt.so.20", [
        "/usr/lib/x86_64-linux-gnu/libgcrypt.so.20",
        "/lib/x86_64-linux-gnu/libgcrypt.so.20",
    ]),
    ("liblz4.so.1", [
        "/usr/lib/x86_64-linux-gnu/liblz4.so.1",
        "/lib/x86_64-linux-gnu/liblz4.so.1",
    ]),
    ("liblzma.so.5", [
        "/usr/lib/x86_64-linux-gnu/liblzma.so.5",
        "/lib/x86_64-linux-gnu/liblzma.so.5",
    ]),
    ("libzstd.so.1", [
        "/usr/lib/x86_64-linux-gnu/libzstd.so.1",
        "/lib/x86_64-linux-gnu/libzstd.so.1",
    ]),
    ("libgpg-error.so.0", [
        "/usr/lib/x86_64-linux-gnu/libgpg-error.so.0",
        "/lib/x86_64-linux-gnu/libgpg-error.so.0",
    ]),
    ("libc.so.6", [
        "/usr/lib/x86_64-linux-gnu/libc.so.6",
        "/lib/x86_64-linux-gnu/libc.so.6",
    ]),
    ("libnss_files.so.2", [
        "/usr/lib/x86_64-linux-gnu/libnss_files.so.2",
        "/lib/x86_64-linux-gnu/libnss_files.so.2",
    ]),
]
LD_SO = "/lib64/ld-linux-x86-64.so.2"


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


class Session:
    def __init__(self, image: str, keep: bool = False):
        self.dir = tempfile.mkdtemp(prefix="ferrum-dbus-full-")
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
            "-nic", "none", "-vga", "std",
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


def build_probe():
    os.makedirs(os.path.dirname(PROBE), exist_ok=True)
    cflags = subprocess.run(["pkg-config", "--cflags", "--libs", "dbus-1"],
                            capture_output=True, text=True)
    if cflags.returncode != 0:
        fail("pkg-config dbus-1 failed; install libdbus-1-dev")
    cmd = ["gcc", "-O2", "-Wall", "-Wextra", "-o", PROBE, PROBE_SRC]
    cmd += cflags.stdout.split()
    r = subprocess.run(cmd, capture_output=True, text=True)
    if r.returncode != 0:
        fail("libdbus probe build failed:\n" + r.stdout + r.stderr)
    # The static build is the same real libdbus, used for the longer
    # activation/properties/notification sequence so the TCG gate does not
    # pay a glibc dynamic-loader startup for every helper process.  The core
    # two-process signal proof above uses the real shared object.
    static_lib = resolve_lib(["/usr/lib/x86_64-linux-gnu/libdbus-1.a"])
    if not static_lib:
        fail("missing libdbus-1.a (install libdbus-1-dev)")
    inc = subprocess.run(["pkg-config", "--cflags", "dbus-1"],
                         capture_output=True, text=True)
    if inc.returncode != 0:
        fail("pkg-config --cflags dbus-1 failed")
    cmd = ["gcc", "-O2", "-Wall", "-Wextra", "-static",
           "-o", PROBE_STATIC, PROBE_SRC, PROBE_STUBS, static_lib,
           "-lpthread", "-ldl", "-lrt", "-lm"]
    cmd += inc.stdout.split()
    r = subprocess.run(cmd, capture_output=True, text=True)
    if r.returncode != 0:
        fail("static libdbus probe build failed:\n" + r.stdout + r.stderr)


def resolve_lib(cands):
    for c in cands:
        if os.path.exists(c):
            return os.path.realpath(c)
    return None


def stage_files(fs: str, work: str):
    hostfs = build_hostfs()
    pairs = []
    for name, cands in LIBS:
        src = resolve_lib(cands)
        if not src:
            fail(f"missing host library {name} (install libdbus-1-3 and deps)")
        pairs.append((src, f"/lib/{name}"))
    ld = resolve_lib([LD_SO, "/usr/lib/x86_64-linux-gnu/ld-linux-x86-64.so.2"])
    if not ld:
        fail("missing host ld-linux-x86-64.so.2")
    pairs.append((ld, "/lib64/ld-linux-x86-64.so.2"))
    pairs.append((PROBE, "/bin/libdbus-probe"))
    pairs.append((PROBE_STATIC, "/bin/libdbus-probe-static"))
    pairs.append((DBUSD, "/bin/dbusd"))
    pairs.append((DBUS, "/bin/dbus"))
    for name in ("notify-send", "notifyd", "logind"):
        p = os.path.join(BUILD, "user", f"{name}.elf")
        if os.path.exists(p):
            pairs.append((p, f"/bin/{name}"))
    for host, guest in pairs:
        r = subprocess.run([hostfs, "--image", fs, "--put", host, guest],
                           capture_output=True, text=True)
        if r.returncode != 0:
            fail(f"hostfs put {guest}: {r.stdout}{r.stderr}")
    scripts = {
        "hello-libdbus.sh": (
            f"export DBUS_SESSION_BUS_ADDRESS=unix:path={ADDR}\n"
            "export LD_LIBRARY_PATH=/disk/lib:/disk/lib64\n"
            "/disk/bin/libdbus-probe-static hello\n"
        ),
        "serve-libdbus.sh": (
            f"export DBUS_SESSION_BUS_ADDRESS=unix:path={ADDR}\n"
            "export LD_LIBRARY_PATH=/disk/lib:/disk/lib64\n"
            "/disk/bin/libdbus-probe serve org.ferrum.LibdbusProbe\n"
        ),
        "monitor-libdbus.sh": (
            f"export DBUS_SESSION_BUS_ADDRESS=unix:path={ADDR}\n"
            "export LD_LIBRARY_PATH=/disk/lib:/disk/lib64\n"
            "/disk/bin/libdbus-probe monitor org.ferrum.Libdbus Pinged 600000\n"
        ),
        "call-emit.sh": (
            f"export DBUS_SESSION_BUS_ADDRESS=unix:path={ADDR}\n"
            "export LD_LIBRARY_PATH=/disk/lib:/disk/lib64\n"
            "/disk/bin/libdbus-probe call org.ferrum.LibdbusProbe "
            "/org/ferrum/Libdbus org.ferrum.Libdbus Emit hello-from-libdbus\n"
        ),
        "owner-libdbus.sh": (
            f"export DBUS_SESSION_BUS_ADDRESS=unix:path={ADDR}\n"
            "export LD_LIBRARY_PATH=/disk/lib:/disk/lib64\n"
            "/disk/bin/libdbus-probe-static owner org.ferrum.LibdbusProbe\n"
        ),
        "call-login1.sh": (
            f"export DBUS_SESSION_BUS_ADDRESS=unix:path={ADDR}\n"
            "export LD_LIBRARY_PATH=/disk/lib:/disk/lib64\n"
            "/disk/bin/libdbus-probe-static call org.freedesktop.login1 "
            "/org/freedesktop/login1 org.freedesktop.login1.Manager ListSeats\n"
        ),
        "start-login1.sh": (
            f"export DBUS_SESSION_BUS_ADDRESS=unix:path={ADDR}\n"
            "export LD_LIBRARY_PATH=/disk/lib:/disk/lib64\n"
            "/disk/bin/libdbus-probe-static start org.freedesktop.login1\n"
        ),
        "owner-login1.sh": (
            f"export DBUS_SESSION_BUS_ADDRESS=unix:path={ADDR}\n"
            "export LD_LIBRARY_PATH=/disk/lib:/disk/lib64\n"
            "/disk/bin/libdbus-probe-static owner org.freedesktop.login1\n"
        ),
        "props-login1.sh": (
            f"export DBUS_SESSION_BUS_ADDRESS=unix:path={ADDR}\n"
            "export LD_LIBRARY_PATH=/disk/lib:/disk/lib64\n"
            "/disk/bin/libdbus-probe-static props org.freedesktop.login1 "
            "/org/freedesktop/login1 org.freedesktop.login1.Manager "
            "NCurrentSessions\n"
        ),
        "props-bus-native.sh": (
            f"/disk/bin/dbus --address {ADDR} call org.freedesktop.DBus "
            "/org/freedesktop/DBus org.freedesktop.DBus.Properties.GetAll "
            "s:org.freedesktop.DBus\n"
        ),
        "start-notify.sh": (
            f"export DBUS_SESSION_BUS_ADDRESS=unix:path={ADDR}\n"
            "export LD_LIBRARY_PATH=/disk/lib:/disk/lib64\n"
            "/disk/bin/libdbus-probe-static start org.freedesktop.Notifications\n"
        ),
        "notify-roundtrip.sh": (
            f"export DBUS_SESSION_BUS_ADDRESS=unix:path={ADDR}\n"
            "export LD_LIBRARY_PATH=/disk/lib:/disk/lib64\n"
            "/disk/bin/libdbus-probe-static notify\n"
        ),
        "quit-libdbus.sh": (
            f"export DBUS_SESSION_BUS_ADDRESS=unix:path={ADDR}\n"
            "export LD_LIBRARY_PATH=/disk/lib:/disk/lib64\n"
            "/disk/bin/libdbus-probe-static call org.ferrum.LibdbusProbe "
            "/org/ferrum/Libdbus org.ferrum.Libdbus Quit\n"
        ),
        "quit-login1.sh": (
            f"/disk/bin/dbus --address {ADDR} call org.freedesktop.login1 "
            "/org/freedesktop/login1 org.ferrum.Login1.Exit\n"
        ),
        "quit-notify.sh": (
            f"/disk/bin/dbus --address {ADDR} call "
            "org.freedesktop.Notifications /org/freedesktop/Notifications "
            "org.ferrum.Notifications1.Quit\n"
        ),
        "native-noc-monitor.sh": (
            f"/disk/bin/dbus --address {ADDR} monitor --count 2 --timeout 900 "
            "--interface org.freedesktop.DBus --member NameOwnerChanged\n"
        ),
        "native-signal-monitor.sh": (
            f"/disk/bin/dbus --address {ADDR} monitor --count 1 --timeout 900 "
            "--interface org.ferrum.Libdbus --member Pinged\n"
        ),
    }
    for name, body in scripts.items():
        path = os.path.join(work, name)
        with open(path, "w", encoding="ascii") as f:
            f.write(body)
        r = subprocess.run([hostfs, "--image", fs, "--put", path,
                            f"/scripts/{name}"],
                           capture_output=True, text=True)
        if r.returncode != 0:
            fail(f"hostfs put script {name}: {r.stdout}{r.stderr}")

    # The shipped initrd carries the standard /usr/share/dbus-1/services
    # files.  Also stage the same names under the persistent partition so the
    # gate can run against an older kernel/initrd during bisection; the broker
    # de-duplicates by service name and the first directory wins.
    if os.environ.get("DBUS_FULL_FALLBACK_SERVICES") == "1":
        fallback = {
            "login1.service": (
                "[D-BUS Service]\nName=org.freedesktop.login1\n"
                "Exec=/disk/bin/logind\n"
            ),
            "notify.service": (
                "[D-BUS Service]\nName=org.freedesktop.Notifications\n"
                "Exec=/disk/bin/notifyd\n"
            ),
        }
        for name, body in fallback.items():
            path = os.path.join(work, name)
            with open(path, "w", encoding="ascii") as f:
                f.write(body)
            r = subprocess.run([hostfs, "--image", fs, "--put", path,
                                f"/etc/dbus-1/services/{name}"],
                               capture_output=True, text=True)
            if r.returncode != 0:
                fail(f"hostfs put fallback service {name}: {r.stdout}{r.stderr}")


def make_disk(work: str) -> str:
    for path in (BIOS, FS_BASE, KERNEL, STAGE1, STAGE2, DBUSD, DBUS):
        if not os.path.exists(path):
            fail(f"missing build artifact {path}; run `make` and `make test-dbus-full`")
    fs = os.path.join(work, "ferrumfs.img")
    shutil.copyfile(FS_BASE, fs)
    stage_files(fs, work)
    disk = os.path.join(work, "disk.img")
    cmd = [sys.executable, os.path.join(ROOT, "tools", "mkdisk.py"),
           "--stage1", STAGE1, "--stage2", STAGE2,
           "--kernel", KERNEL, "--fs", fs, "--out", disk]
    r = subprocess.run(cmd, capture_output=True, text=True)
    if r.returncode != 0:
        fail("mkdisk failed:\n" + r.stdout + r.stderr)
    return disk


def wait_prompt(s: Session, timeout=120) -> bytes:
    return s.serial.read_until(b"ferrum:/# ", timeout)


def run_cmd(s: Session, command: str, marker: bytes, timeout=120) -> bytes:
    s.serial.send(command)
    out = s.serial.read_until(marker, timeout)
    out += wait_prompt(s, timeout)
    return out


def spawn_cmd(s: Session, command: str, marker: bytes, timeout=120) -> bytes:
    # `spawn` returns the shell prompt before the child produces its marker,
    # so do not wait for a second prompt here.
    s.serial.send(command)
    return s.serial.read_until(marker, timeout)


def collect_until(s: Session, needles, timeout=120, prefix=b"") -> bytes:
    """Read complete serial lines until every needle is present.

    `prefix` is output already consumed by an earlier read (for example the
    method reply); markers that arrived before the reply are still evidence.
    """
    acc = bytearray(prefix)
    end = time.time() + timeout
    while time.time() < end:
        if all(n in acc for n in needles):
            return bytes(acc)
        chunk = s.serial.read_until(b"\n", 1.0)
        if chunk:
            acc += chunk
    return bytes(acc)


def check_no_panic(text: bytes, where: str):
    low = text.lower()
    if b"kernel panic" in low or b"kernel exception" in low:
        fail(f"{where}: kernel panic/exception in transcript")


def run_gate(disk: str, keep: bool, transcript: list[bytes]):
    s = Session(disk, keep=keep)
    try:
        s.start()
        boot = s.serial.read_until(b"ferrum:/# ", 300)
        transcript.append(boot)
        if b"FerrumOS" not in boot:
            fail("kernel did not boot")
        print("  bios: booted")

        verbose = " --verbose" if os.environ.get("DBUS_FULL_VERBOSE") else ""
        out = spawn_cmd(
            s,
            f"spawn /disk/bin/dbusd{verbose}",
            b"DBUSD-READY address=/run/dbus/system_bus_socket",
            90,
        )
        transcript.append(out)
        if b"DBUSD-READY address=/run/dbus/system_bus_socket" not in out:
            fail(f"dbusd did not start on the standard address: {out[-3000:]!r}")
        if os.environ.get("DBUS_FULL_FALLBACK_SERVICES") != "1":
            if b"source=/usr/share/dbus-1/services/org.freedesktop.login1.service" not in out:
                fail(f"login1 .service was not loaded from /usr/share: {out[-3000:]!r}")
            if b"source=/usr/share/dbus-1/services/notify.service" not in out:
                fail(f"Notifications .service was not loaded from /usr/share: {out[-3000:]!r}")
        print("  bios: PASS broker started at /run/dbus/system_bus_socket")

        out = run_cmd(s, "run /disk/bin/dbus list", b"DBUS-LIST", 60)
        transcript.append(out)
        if b"org.freedesktop.DBus" not in out:
            fail(f"native ListNames failed: {out[-2500:]!r}")
        out = run_cmd(s, "run /disk/bin/dbus activatable", b"DBUS-CALL-REPLY", 60)
        transcript.append(out)
        if b"org.freedesktop.login1" not in out:
            fail(f"ListActivatableNames missing login1: {out[-2500:]!r}")
        if b"org.freedesktop.Notifications" not in out:
            fail(f"ListActivatableNames missing Notifications: {out[-2500:]!r}")
        print("  bios: PASS ListNames/ListActivatableNames from .service files")

        # NameOwnerChanged for a real libdbus client owning a name.
        out = spawn_cmd(s, "spawn /bin/sh /disk/scripts/native-noc-monitor.sh",
                        b"DBUS-MONITOR-READY", 90)
        transcript.append(out)
        if b"DBUS-MONITOR-READY" not in out:
            fail(f"native NameOwnerChanged monitor did not start: {out[-2500:]!r}")
        out = spawn_cmd(s, "spawn /bin/sh /disk/scripts/serve-libdbus.sh",
                        b"LIBDBUS-SERVE-READY", 600)
        transcript.append(out)
        if b"LIBDBUS-NAME name=org.ferrum.LibdbusProbe result=1" not in out:
            fail(f"libdbus RequestName failed: {out[-4000:]!r}")
        if b"LIBDBUS-HELLO unique=:" not in out:
            fail(f"libdbus Hello did not run: {out[-4000:]!r}")
        noc = collect_until(
            s,
            [b"DBUS-MONITOR-DONE", b"org.ferrum.LibdbusProbe"],
            120,
            prefix=out,
        )
        transcript.append(noc)
        if b"member=NameOwnerChanged" not in noc:
            fail(f"NameOwnerChanged not delivered: {noc[-3000:]!r}")
        if b"org.ferrum.LibdbusProbe" not in noc:
            fail(f"NameOwnerChanged body missing the name: {noc[-3000:]!r}")
        print("  bios: PASS libdbus Hello/RequestName + NameOwnerChanged")

        out = run_cmd(s, "run /bin/sh /disk/scripts/owner-libdbus.sh",
                      b"LIBDBUS-OWNER", 60)
        transcript.append(out)
        if not re.search(rb"LIBDBUS-OWNER name=org\.ferrum\.LibdbusProbe owner=:\d+\.\d+", out):
            fail(f"GetNameOwner failed: {out[-2500:]!r}")
        print("  bios: PASS GetNameOwner for the libdbus client")

        # Two libdbus processes + the native CLI all receive one signal.
        out = spawn_cmd(s, "spawn /bin/sh /disk/scripts/monitor-libdbus.sh",
                        b"LIBDBUS-MONITOR-READY", 600)
        transcript.append(out)
        if b"LIBDBUS-MONITOR-READY" not in out:
            fail(f"libdbus monitor did not start: {out[-2500:]!r}")
        out = spawn_cmd(s, "spawn /bin/sh /disk/scripts/native-signal-monitor.sh",
                        b"DBUS-MONITOR-READY", 90)
        transcript.append(out)
        if b"DBUS-MONITOR-READY" not in out:
            fail(f"native signal monitor did not start: {out[-2500:]!r}")
        out = run_cmd(s, "run /bin/sh /disk/scripts/call-emit.sh",
                      b"LIBDBUS-REPLY", 600)
        transcript.append(out)
        if b"LIBDBUS-REPLY" not in out:
            fail(f"libdbus method call failed: {out[-3000:]!r}")
        if b"LIBDBUS-EMIT body=hello-from-libdbus" not in out:
            fail(f"libdbus service did not emit: {out[-3000:]!r}")
        sig_all = collect_until(
            s,
            [b"LIBDBUS-SIGNAL", b"DBUS-MONITOR-DONE", b"body=(s:hello-from-libdbus)"],
            120,
            prefix=out,
        )
        transcript.append(sig_all)
        if b"LIBDBUS-SIGNAL" not in sig_all or b"body=(s:hello-from-libdbus)" not in sig_all:
            fail(f"libdbus monitor did not receive the signal: {sig_all[-4000:]!r}")
        if b"DBUS-MONITOR type=signal" not in sig_all or b"member=Pinged" not in sig_all:
            fail(f"native monitor did not receive the libdbus signal: {sig_all[-4000:]!r}")
        print("  bios: PASS cross-process signal: libdbus -> libdbus + native")

        # First call to login1 activates /bin/logind from the .service file.
        out = run_cmd(s, "run /bin/sh /disk/scripts/call-login1.sh",
                      b"LIBDBUS-REPLY", 180)
        transcript.append(out)
        if b"DBUSD-ACTIVATE name=org.freedesktop.login1" not in out:
            fail(f"login1 was not activated: {out[-5000:]!r}")
        if b"LOGIND-READY name=org.freedesktop.login1" not in out:
            fail(f"activated logind did not start: {out[-5000:]!r}")
        if b"signature=a(so)" not in out or b"o:/org/freedesktop/login1/seat/seat0" not in out:
            fail(f"activated ListSeats reply wrong: {out[-5000:]!r}")
        print("  bios: PASS first-call activation started logind and routed the call")

        out = run_cmd(s, "run /bin/sh /disk/scripts/start-login1.sh",
                      b"LIBDBUS-START", 60)
        transcript.append(out)
        if b"LIBDBUS-START name=org.freedesktop.login1 result=2" not in out:
            fail(f"StartServiceByName for a running service wrong: {out[-2500:]!r}")
        out = run_cmd(s, "run /bin/sh /disk/scripts/owner-login1.sh",
                      b"LIBDBUS-OWNER", 60)
        transcript.append(out)
        if not re.search(rb"LIBDBUS-OWNER name=org\.freedesktop\.login1 owner=:\d+\.\d+", out):
            fail(f"login1 has no owner after activation: {out[-2500:]!r}")
        print("  bios: PASS StartServiceByName + login1 name ownership")

        out = run_cmd(s, "run /bin/sh /disk/scripts/props-login1.sh",
                      b"LIBDBUS-PROPS", 90)
        transcript.append(out)
        if b"LIBDBUS-PROPS iface=org.freedesktop.login1.Manager prop=NCurrentSessions" not in out:
            fail(f"Properties.Get on login1 failed: {out[-3000:]!r}")
        if b"t:0" not in out:
            fail(f"Properties.Get returned the wrong value: {out[-3000:]!r}")
        out = run_cmd(s, "run /bin/sh /disk/scripts/props-bus-native.sh",
                      b"DBUS-CALL-REPLY", 60)
        transcript.append(out)
        if b"VALUE a[" not in out or b"Features" not in out or b"Interfaces" not in out:
            fail(f"bus Properties.GetAll failed: {out[-3000:]!r}")
        print("  bios: PASS Properties on logind and on the bus object")

        # Notifications: activation, Notify/Close, signals, properties, OM.
        out = run_cmd(s, "run /bin/sh /disk/scripts/start-notify.sh",
                      b"LIBDBUS-START", 180)
        act = collect_until(
            s,
            [b"LIBDBUS-START name=org.freedesktop.Notifications result=1",
             b"NOTIFYD-READY name=org.freedesktop.Notifications"],
            120,
            prefix=out,
        )
        transcript.append(act)
        if b"LIBDBUS-START name=org.freedesktop.Notifications result=1" not in act:
            fail(f"Notifications activation result wrong: {act[-4000:]!r}")
        if b"NOTIFYD-READY name=org.freedesktop.Notifications" not in act:
            fail(f"activated notifyd did not start: {act[-4000:]!r}")
        print("  bios: PASS Notifications activated from its .service file")

        out = run_cmd(s, "run /bin/sh /disk/scripts/notify-roundtrip.sh",
                      b"LIBDBUS-NOTIFY-DONE", 600)
        transcript.append(out)
        checks = [
            (b"LIBDBUS-NOTIFY-SERVER signature=(ssss)", "GetServerInformation"),
            (b"LIBDBUS-NOTIFY-CAPS signature=as", "GetCapabilities"),
            (b"LIBDBUS-NOTIFY-PROP signature=v", "Properties.Get"),
            (b"LIBDBUS-NOTIFY-OM signature=a{oa{sa{sv}}}", "ObjectManager"),
            (b"LIBDBUS-NOTIFY id=", "Notify"),
            (b"LIBDBUS-NOTIFY-CLOSED id=", "NotificationClosed body"),
            (b"reason=3", "NotificationClosed reason 3"),
            (b"LIBDBUS-NOTIFY2 id=", "Notify 2"),
            (b"LIBDBUS-NOTIFY-ACTION id=", "ActionInvoked body"),
            (b"key=default", "ActionInvoked key"),
            (b"LIBDBUS-NOTIFY-SET type=3 error=org.freedesktop.DBus.Error.PropertyReadOnly",
             "read-only Properties.Set"),
        ]
        for needle, label in checks:
            if needle not in out:
                fail(f"notification {label} missing: {out[-6000:]!r}")
        print("  bios: PASS Notify/CloseNotification/NotificationClosed/ActionInvoked")

        out = run_cmd(s, 'run /disk/bin/notify-send "native summary" "native body"',
                      b"NOTIFY-SEND id=", 90)
        nn = collect_until(
            s,
            [b"NOTIFY-SEND id=", b"NOTIFYD-NOTIFY"],
            90,
            prefix=out,
        )
        transcript.append(nn)
        m = re.search(rb"NOTIFY-SEND id=(\d+)", nn)
        if not m:
            fail(f"native notify-send failed: {nn[-3000:]!r}")
        nid = m.group(1).decode()
        if b"NOTIFYD-NOTIFY" not in nn:
            fail(f"notifyd did not log the native notification: {nn[-3000:]!r}")
        out = run_cmd(s, f"run /disk/bin/notify-send --close {nid}",
                      b"NOTIFY-SEND-CLOSED", 90)
        transcript.append(out)
        if f"NOTIFY-SEND-CLOSED id={nid}".encode() not in out:
            fail(f"native CloseNotification failed: {out[-3000:]!r}")
        print("  bios: PASS native notify-send client")

        out = run_cmd(s, "run /bin/sh /disk/scripts/quit-notify.sh",
                      b"DBUS-CALL-REPLY", 90)
        transcript.append(out)
        exited = out
        if b"NOTIFYD-EXIT code=0" not in exited:
            exited += s.serial.read_until(b"NOTIFYD-EXIT code=0", 30)
            exited += wait_prompt(s, 20)
            transcript.append(exited)
        if b"NOTIFYD-EXIT code=0" not in exited:
            fail(f"notifyd did not exit cleanly: {exited[-3000:]!r}")

        out = run_cmd(s, "run /bin/sh /disk/scripts/quit-login1.sh",
                      b"DBUS-CALL-REPLY", 90)
        transcript.append(out)
        exited = out
        if b"LOGIND-EXIT code=0" not in exited:
            exited += s.serial.read_until(b"LOGIND-EXIT code=0", 30)
            exited += wait_prompt(s, 20)
            transcript.append(exited)
        if b"LOGIND-EXIT code=0" not in exited:
            fail(f"logind did not exit cleanly: {exited[-3000:]!r}")

        out = run_cmd(s, "run /bin/sh /disk/scripts/quit-libdbus.sh",
                      b"LIBDBUS-REPLY", 90)
        transcript.append(out)
        exited = out
        if b"LIBDBUS-SERVE-EXIT" not in exited:
            exited += s.serial.read_until(b"LIBDBUS-SERVE-EXIT", 30)
            exited += wait_prompt(s, 20)
            transcript.append(exited)
        if b"LIBDBUS-SERVE-EXIT" not in exited:
            fail(f"libdbus service did not exit cleanly: {exited[-3000:]!r}")

        out = run_cmd(s, "run /disk/bin/dbus shutdown", b"DBUSD-EXIT", 90)
        transcript.append(out)
        exited = out
        if b"DBUSD-EXIT" not in exited:
            exited += s.serial.read_until(b"DBUSD-EXIT", 30)
            exited += s.serial.read_until(b"exited (0)", 30)
            exited += wait_prompt(s, 20)
            transcript.append(exited)
        if b"DBUSD-EXIT" not in exited:
            fail(f"broker did not exit: {exited[-3000:]!r}")
        if not re.search(rb"pid \d+ exited \(0\)", exited):
            tail = bytes(s.serial.all[-4096:])
            if not re.search(rb"pid \d+ exited \(0\)", tail):
                fail(f"broker exit status not 0: {exited[-3000:]!r}")
        print("  bios: PASS clean service and broker exits")

        allbytes = bytes(s.serial.all)
        check_no_panic(allbytes, "bios")
        s.serial.send("shutdown")
        time.sleep(1)
    finally:
        s.stop()


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--keep", action="store_true")
    ap.add_argument("--timeout", type=int, default=2400)
    args = ap.parse_args()
    os.environ["QEMU_SLOTS"] = "1"
    for path in (BIOS, FS_BASE, KERNEL, STAGE1, STAGE2, DBUSD, DBUS):
        if not os.path.exists(path):
            print(f"missing {path}; run `make` first", file=sys.stderr)
            return 2
    work = tempfile.mkdtemp(prefix="ferrum-dbus-full-disk-")
    transcript: list[bytes] = []
    try:
        build_probe()
        disk = make_disk(work)
        print("== full D-Bus environment: bios ==")
        run_gate(disk, args.keep, transcript)
    except Exception as exc:
        print(f"  FAIL {exc}")
        print(f"  log: {LOG}")
        try:
            with open(LOG, "wb") as f:
                for part in transcript:
                    f.write(part)
        except OSError:
            pass
        return 1
    finally:
        shutil.rmtree(work, ignore_errors=True)
        try:
            with open(LOG, "wb") as f:
                for part in transcript:
                    f.write(part)
        except OSError:
            pass
    print("  PASS real libdbus-1.so client, native clients, activation, properties,")
    print("       ObjectManager and notification round trips")
    print(f"  log: {LOG}")
    print("DBUS-FULL: PASS")
    return 0


if __name__ == "__main__":
    sys.exit(main())
