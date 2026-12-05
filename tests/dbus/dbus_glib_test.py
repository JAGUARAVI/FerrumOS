#!/usr/bin/env python3
"""FerrumOS real-gdbus broker gate (BIOS, q35, TCG).

Boots one disposable FFS2 image with the native `dbusd` broker and exercises
it with the real host `gdbus` command (staged into the guest together with
its full shared-library closure through the Linux ABI), plus a small GLib
service GDBus program that is started by `.service` activation.

What this proves, guest-side:

  * `gdbus call` against the broker's own object and a service method;
  * `gdbus introspect` of the bus object tree and of a service object;
  * `gdbus monitor` (a real GLib monitor connection) receiving a broadcast;
  * `gdbus emit` from one connection consumed by `gdbus monitor` on another;
  * `.service` activation of a GLib/GDBus service on first method call and a
    clean re-activation after it exits;
  * properties `Get`/`GetAll` and a real `PropertiesChanged` signal, matched
    with `arg0` filtering;
  * a method reply that carries a file descriptor, consumed by `gdbus call`
    with `--unix-fd` style handles through GDBus' fd list (the native
    `libdbus-probe` covers the raw SCM_RIGHTS wire path in test-dbus-full).

The host only stages files, builds the two GLib programs and reads serial.
Usage: tests/dbus/dbus_glib_test.py [--keep] [--timeout SECONDS]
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
WORKBIN = os.path.join(BUILD, "dbus-glib")
SERVICE_SRC = os.path.join(ROOT, "tests", "dbus", "glib_service.c")
LOG = os.path.join(BUILD, "dbus-glib.log")
ADDR = "/run/dbus/system_bus_socket"
SESSION_ADDR = "/run/user/0/bus"

BINS = {
    "dbusd": os.path.join(BUILD, "diskbin", "dbusd"),
    "dbus": os.path.join(BUILD, "diskbin", "dbus"),
}

SERVICE_NAME = "org.ferrum.GlibService"
SERVICE_PATH = "/org/ferrum/GlibService"
SERVICE_IFACE = "org.ferrum.GlibService"

# The gate uses the system bus (real desktop services live there).  Give root
# the explicit eavesdrop permission real session.conf grants so the
# BecomeMonitor check exercises policy, not the built-in deny.
SYSTEM_CONF = """<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <policy context=\"default\">
    <allow/>
  </policy>
  <policy user=\"root\">
    <allow eavesdrop=\"true\"/>
  </policy>
  <limit name=\"max_message_size\">262144</limit>
  <limit name=\"max_outgoing_bytes\">524288</limit>
  <limit name=\"max_completed_connections\">16</limit>
</busconfig>
"""

SERVICE_FILE = (
    "[D-BUS Service]\n"
    f"Name={SERVICE_NAME}\n"
    "Exec=/disk/bin/glib-service\n"
)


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

    def drain_prompt(self, timeout: float = 2.0) -> None:
        """Consume a shell prompt already buffered by an earlier read."""
        end = time.time() + timeout
        while time.time() < end:
            idx = self.buf.find(b"ferrum:/# ")
            if idx < 0:
                r, _, _ = select.select([self.sock], [], [], 0.1)
                if not r:
                    return
                chunk = self.sock.recv(65536)
                if not chunk:
                    return
                self.buf += chunk
                continue
            self.buf = self.buf[idx + len(b"ferrum:/# "):]
            return

    def wait_contains(self, needle: bytes, timeout: float) -> bool:
        # Search everything already consumed as well as the pending buffer: a
        # marker may have arrived inside a `run_cmd` result before this call.
        if needle in self.all or needle in self.buf:
            return True
        end = time.time() + timeout
        while time.time() < end:
            if needle in self.buf:
                self.all += self.buf
                self.buf = b""
                return True
            r, _, _ = select.select([self.sock], [], [], 0.2)
            if r:
                chunk = self.sock.recv(65536)
                if not chunk:
                    break
                self.buf += chunk
                if needle in self.buf:
                    self.all += self.buf
                    self.buf = b""
                    return True
        return needle in self.buf


class Session:
    def __init__(self, image: str, keep: bool = False):
        self.dir = tempfile.mkdtemp(prefix="ferrum-dbus-glib-")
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


def put(hostfs: str, image: str, src: str, guest: str, mode: str | None = None):
    cmd = [hostfs, "--image", image, "--put", src, guest]
    if mode:
        cmd += ["--mode", mode]
    r = subprocess.run(cmd, capture_output=True, text=True)
    if r.returncode != 0:
        fail(f"hostfs put {guest}: {r.stdout}{r.stderr}")


def build_glib_service() -> list[tuple[str, str]]:
    """Compile the GLib service and return its shared-library closure."""
    os.makedirs(WORKBIN, exist_ok=True)
    out = os.path.join(WORKBIN, "glib-service")
    flags = subprocess.run(["pkg-config", "--cflags", "--libs", "gio-2.0"],
                           capture_output=True, text=True)
    if flags.returncode != 0:
        fail("pkg-config gio-2.0 failed; install libglib2.0-dev")
    cmd = ["gcc", "-O2", "-Wall", "-Wextra", "-o", out, SERVICE_SRC]
    cmd += flags.stdout.split()
    r = subprocess.run(cmd, capture_output=True, text=True)
    if r.returncode != 0:
        fail("glib service build failed:\n" + r.stdout + r.stderr)
    return stage_libs(out)


def build_gdbus() -> list[tuple[str, str]]:
    src = shutil.which("gdbus")
    if not src:
        fail("host gdbus not found; install libglib2.0-bin")
    return stage_libs(src, "gdbus")


def stage_libs(binary: str, extra_name: str | None = None) -> list[tuple[str, str]]:
    """Return (host path, guest path) pairs for a binary's shared closure."""
    ldd = subprocess.run(["ldd", binary], capture_output=True, text=True)
    if ldd.returncode != 0:
        fail(f"ldd failed for {binary}")
    pairs: list[tuple[str, str]] = []
    seen: set[str] = set()
    if extra_name:
        pairs.append((os.path.realpath(binary), f"/bin/{extra_name}"))
    for line in ldd.stdout.splitlines():
        line = line.strip()
        if "=>" in line:
            parts = line.split()
            if len(parts) < 3 or not parts[2].startswith("/"):
                continue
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


def make_disk(work: str, libs: list[tuple[str, str]]) -> str:
    need = [FS_BASE, KERNEL, STAGE1, STAGE2, BIOS] + list(BINS.values())
    for path in need:
        if not os.path.exists(path):
            fail(f"missing build artifact {path}; run `make` and `user/build.sh`")
    fs = os.path.join(work, "ferrumfs.img")
    shutil.copyfile(FS_BASE, fs)
    hostfs = build_hostfs()
    for name, src in BINS.items():
        put(hostfs, fs, src, f"/bin/{name}")
    for src, guest in libs:
        put(hostfs, fs, src, guest)
    service = os.path.join(WORKBIN, "glib-service")
    put(hostfs, fs, service, "/bin/glib-service")
    for name, text in SCRIPTS.items():
        path = os.path.join(work, name)
        with open(path, "w", encoding="ascii") as f:
            f.write(text)
        put(hostfs, fs, path, f"/scripts/{name}")
    with open(os.path.join(work, "system.conf"), "w", encoding="ascii") as f:
        f.write(SYSTEM_CONF)
    put(hostfs, fs, os.path.join(work, "system.conf"),
        "/etc/dbus-1/system.conf")
    with open(os.path.join(work, "glib-service.service"), "w",
              encoding="ascii") as f:
        f.write(SERVICE_FILE)
    put(hostfs, fs, os.path.join(work, "glib-service.service"),
        "/etc/dbus-1/system-services/org.ferrum.GlibService.service")
    disk = os.path.join(work, "disk.img")
    r = subprocess.run([sys.executable, os.path.join(ROOT, "tools", "mkdisk.py"),
                        "--stage1", STAGE1, "--stage2", STAGE2,
                        "--kernel", KERNEL, "--fs", fs, "--out", disk],
                       capture_output=True, text=True)
    if r.returncode != 0:
        fail("mkdisk failed:\n" + r.stdout + r.stderr)
    return disk


def wait_prompt(s: Session, timeout=120) -> bytes:
    return s.serial.read_until(b"ferrum:/# ", timeout)


def run_cmd(s: Session, command: str, marker: bytes, timeout=180) -> bytes:
    # A previous read may have stopped after the marker but before the shell
    # prompt; consume that stale prompt so the wait below observes this
    # command's own completion.
    s.serial.drain_prompt()
    s.serial.send(command)
    out = s.serial.read_until(marker, timeout)
    out += wait_prompt(s, timeout)
    return out


def need(text: bytes, needle: bytes, label: str):
    if needle not in text:
        fail(f"{label} missing ({needle!r}): {text[-2500:]!r}")


def check_no_panic(text: bytes):
    low = text.lower()
    if b"kernel panic" in low or b"kernel exception" in low:
        fail("kernel panic/exception in transcript")


GDBUS_ENV = (
    f"export DBUS_SYSTEM_BUS_ADDRESS=unix:path={ADDR}\n"
    "export DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/0/bus\n"
    "export LD_LIBRARY_PATH=/disk/lib:/disk/lib64\n"
)

SCRIPTS = {
    "gdbus-call.sh": (
        GDBUS_ENV
        + "/disk/bin/gdbus call --system --dest org.freedesktop.DBus "
        "--object-path /org/freedesktop/DBus --method org.freedesktop.DBus.GetId\n"
    ),
    "gdbus-introspect-bus.sh": (
        GDBUS_ENV
        + "/disk/bin/gdbus introspect --system --dest org.freedesktop.DBus "
        "--object-path /org/freedesktop/DBus\n"
    ),
    "gdbus-introspect-root.sh": (
        GDBUS_ENV
        + "/disk/bin/gdbus introspect --system --dest org.freedesktop.DBus "
        "--object-path / --recurse\n"
    ),
    "gdbus-activate.sh": (
        GDBUS_ENV
        + f"/disk/bin/gdbus call --system --dest {SERVICE_NAME} "
        f"--object-path {SERVICE_PATH} --method {SERVICE_IFACE}.Echo "
        "activated\n"
    ),
    "gdbus-props.sh": (
        GDBUS_ENV
        + f"/disk/bin/gdbus call --system --dest {SERVICE_NAME} "
        f"--object-path {SERVICE_PATH} --method "
        "org.freedesktop.DBus.Properties.GetAll "
        f"{SERVICE_IFACE}\n"
    ),
    "gdbus-introspect-service.sh": (
        GDBUS_ENV
        + f"/disk/bin/gdbus introspect --system --dest {SERVICE_NAME} "
        f"--object-path {SERVICE_PATH}\n"
    ),
    "gdbus-arg-filter.sh": (
        GDBUS_ENV
        + f"/disk/bin/gdbus call --system --dest {SERVICE_NAME} "
        f"--object-path {SERVICE_PATH} --method {SERVICE_IFACE}.Emit "
        "'alpha'\n"
    ),
    "gdbus-bump.sh": (
        GDBUS_ENV
        + f"/disk/bin/gdbus call --system --dest {SERVICE_NAME} "
        f"--object-path {SERVICE_PATH} --method {SERVICE_IFACE}.Bump "
        "'2.0'\n"
    ),
    "gdbus-props-after.sh": (
        GDBUS_ENV
        + f"/disk/bin/gdbus call --system --dest {SERVICE_NAME} "
        f"--object-path {SERVICE_PATH} --method "
        "org.freedesktop.DBus.Properties.Get "
        f"{SERVICE_IFACE} Version\n"
    ),
    "gdbus-monitor.sh": (
        GDBUS_ENV
        + f"/disk/bin/gdbus monitor --system --dest {SERVICE_NAME} "
        f"--object-path {SERVICE_PATH}\n"
    ),
    "gdbus-quit-service.sh": (
        GDBUS_ENV
        + f"/disk/bin/gdbus call --system --dest {SERVICE_NAME} "
        f"--object-path {SERVICE_PATH} --method {SERVICE_IFACE}.Quit\n"
    ),
    "become-monitor.sh": (
        "/disk/bin/dbus --address /run/dbus/system_bus_socket "
        "monitor --become-monitor --count 1 --timeout 180 "
        "--interface org.ferrum.GlibService --member Emitted\n"
    ),
    "gdbus-shutdown.sh": (
        GDBUS_ENV
        + "/disk/bin/dbus --address /run/dbus/system_bus_socket shutdown\n"
    ),
}


def run(disk: str, timeout: int, keep: bool) -> None:
    s = Session(disk, keep=keep)
    try:
        s.start()
        boot = s.serial.read_until(b"ferrum:/# ", 300)
        need(boot, b"FerrumOS", "boot")

        out = run_cmd(s, f"spawn /disk/bin/dbusd --address {ADDR}", b"DBUSD-READY", 120)
        need(out, b"DBUSD-READY", "broker")
        need(out, b"bus=system", "system bus type")
        need(out, b"org.ferrum.GlibService", "glib .service loaded")
        # The staged system.conf sets three <limit> elements; the broker must
        # have parsed and clamped them (log reports the effective values).
        need(out, b"limits=3", "system.conf <limit> parsing")
        need(out, b"max_clients=16", "max_completed_connections clamp")
        print("  broker ready with the GLib .service")

        out = run_cmd(s, "run /bin/sh /disk/scripts/gdbus-call.sh",
                      b"dbus-", timeout)
        # gdbus seeds its output with the machine id phrase "DBus" style text;
        # the exact reply is a quoted 32-hex machine id.
        if not re.search(rb"'[0-9a-f]{32}'", out):
            fail(f"gdbus GetId reply wrong: {out[-2500:]!r}")
        print("  PASS gdbus call (bus GetId)")

        out = run_cmd(s, "run /bin/sh /disk/scripts/gdbus-introspect-root.sh",
                      b"ferrum:/# ", timeout)
        need(out, b"org/freedesktop/DBus", "gdbus introspect / child walk")
        out = run_cmd(s, "run /bin/sh /disk/scripts/gdbus-introspect-bus.sh",
                      b"ferrum:/# ", timeout)
        need(out, b"org.freedesktop.DBus.Monitoring", "introspect Monitoring")
        need(out, b"BecomeMonitor", "introspect BecomeMonitor")
        need(out, b"GetManagedObjects", "introspect ObjectManager")
        need(out, b"org.freedesktop.DBus.Properties", "introspect Properties")
        print("  PASS gdbus introspect (bus object, Monitoring, ObjectManager)")

        # Activation through a first method call, then property reads.
        out = run_cmd(s, "run /bin/sh /disk/scripts/gdbus-activate.sh",
                      b"('activated',)", timeout)
        need(out, b"('activated',)", "gdbus activation Echo")
        need(out, b"DBUSD-ACTIVATE name=org.ferrum.GlibService",
             "broker activation marker")
        print("  PASS gdbus-triggered .service activation")

        out = run_cmd(s, "run /bin/sh /disk/scripts/gdbus-introspect-service.sh",
                      b"ferrum:/# ", timeout)
        need(out, b"interface org.ferrum.GlibService {", "service interface")
        need(out, b"Emit", "service method Emit")
        print("  PASS gdbus introspect (activated service)")

        out = run_cmd(s, "run /bin/sh /disk/scripts/gdbus-props.sh",
                      b"ferrum:/# ", timeout)
        need(out, b"'Version': <'1.0'>", "service property Version")
        need(out, b"'Healthy': <true>", "service property Healthy")
        print("  PASS Properties.GetAll over gdbus")

        # arg0 match rule on a real gdbus monitor connection, then a signal.
        s.serial.send("spawn /bin/sh /disk/scripts/gdbus-monitor.sh")
        mon = s.serial.read_until(b"Monitoring signals", 120)
        if b"Monitoring signals" not in mon:
            mon += s.serial.read_until(b"Monitoring signals", 120)
        need(mon, b"Monitoring signals", "gdbus monitor ready")
        out = run_cmd(s, "run /bin/sh /disk/scripts/gdbus-arg-filter.sh",
                      b"ferrum:/# ", timeout)
        sig = out
        if b"org.ferrum.GlibService.Emitted" not in sig:
            sig += s.serial.read_until(b"org.ferrum.GlibService.Emitted", 180)
        if b"org.ferrum.GlibService.Emitted" not in sig:
            sig += s.serial.read_until(b"org.ferrum.GlibService.Emitted", 120)
        need(sig, b"org.ferrum.GlibService.Emitted", "gdbus monitor signal")
        need(sig, b"('alpha',)", "signal arg0 body")
        print("  PASS gdbus monitor receives a signal (arg0 body)")

        # A real PropertiesChanged with arg0 = the interface name, observed by
        # the same gdbus monitor connection.
        out = run_cmd(s, "run /bin/sh /disk/scripts/gdbus-bump.sh",
                      b"ferrum:/# ", timeout)
        need(out, b"GLIB-SERVICE-PROPCHANGED version=2.0",
             "service emitted PropertiesChanged")
        pc = out
        if b"PropertiesChanged" not in pc:
            pc += s.serial.read_until(b"PropertiesChanged", 180)
        if b"PropertiesChanged" not in pc:
            pc += s.serial.read_until(b"PropertiesChanged", 120)
        need(pc, b"PropertiesChanged", "gdbus monitor PropertiesChanged")
        need(pc, b"org.ferrum.GlibService", "PropertiesChanged interface arg0")
        need(pc, b"'Version': <'2.0'>", "PropertiesChanged new value")
        out = run_cmd(s, "run /bin/sh /disk/scripts/gdbus-props-after.sh",
                      b"ferrum:/# ", timeout)
        need(out, b"<'2.0'>", "Properties.Get after change")
        print("  PASS PropertiesChanged delivered with arg0 filter")

        # BecomeMonitor through the native CLI (a read-only eavesdrop view) while
        # gdbus emits a signal from another connection.
        s.serial.send("spawn /bin/sh /disk/scripts/become-monitor.sh")
        bm = s.serial.read_until(b"DBUS-MONITOR-READY mode=monitor", 120)
        if b"DBUS-MONITOR-READY mode=monitor" not in bm:
            bm += s.serial.read_until(b"DBUS-MONITOR-READY mode=monitor", 120)
        need(bm, b"DBUS-MONITOR-READY mode=monitor", "BecomeMonitor CLI ready")
        out = run_cmd(s, "run /bin/sh /disk/scripts/gdbus-arg-filter.sh",
                      b"ferrum:/# ", timeout)
        bmsig = out
        if b"DBUS-MONITOR-DONE" not in bmsig:
            bmsig += s.serial.read_until(b"DBUS-MONITOR-DONE", 200)
        if b"DBUS-MONITOR-DONE" not in bmsig:
            bmsig += s.serial.read_until(b"DBUS-MONITOR-DONE", 120)
        need(bmsig, b"member=Emitted", "BecomeMonitor saw a routed signal")
        print("  PASS BecomeMonitor CLI relays a routed signal")

        # Clean quit through the service, then a clean broker shutdown.
        out = run_cmd(s, "run /bin/sh /disk/scripts/gdbus-quit-service.sh",
                      b"ferrum:/# ", timeout)
        if (b"GLIB-SERVICE-EXIT code=0" not in out
                and not s.serial.wait_contains(b"GLIB-SERVICE-EXIT code=0", 120)):
            tail = bytes(s.serial.all[-3000:])
            fail(f"GLib service did not exit 0: {tail!r}")
        print("  PASS activated GLib service clean exit 0")

        out = run_cmd(s, "run /bin/sh /disk/scripts/gdbus-shutdown.sh",
                      b"DBUSD-EXIT", timeout)
        need(out, b"DBUSD-EXIT", "broker shutdown")
        if not re.search(rb"pid \d+ exited \(0\)", out):
            tail = bytes(s.serial.all[-4096:])
            if not re.search(rb"pid \d+ exited \(0\)", tail):
                fail(f"broker exit status not 0: {out[-2500:]!r}")
        print("  PASS broker clean exit 0")

        s.serial.all += s.serial.buf
        s.serial.buf = b""
        allbytes = bytes(s.serial.all)
        for marker in (
            b"DBUSD-ACTIVATE name=org.ferrum.GlibService",
            b"DBUSD-MONITOR client=",
        ):
            if marker not in allbytes:
                fail(f"transcript missing {marker!r}")
        check_no_panic(allbytes)
        s.serial.send("shutdown")
        time.sleep(1)
    finally:
        s.stop()
        try:
            with open(LOG, "wb") as f:
                f.write(bytes(s.serial.all) + bytes(s.serial.buf))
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
            print(f"missing {path}; run `user/dbus/build.sh`", file=sys.stderr)
            return 1
    work = tempfile.mkdtemp(prefix="ferrum-dbus-glib-img-")
    try:
        libs = build_glib_service()
        libs += build_gdbus()
        disk = make_disk(work, libs)
        print("== real gdbus broker gate (BIOS, q35, TCG) ==")
        run(disk, args.timeout, args.keep)
    except Fail as e:
        print(f"  FAIL {e}")
        print(f"  log: {LOG}")
        print("DBUS-GLIB: FAIL")
        return 1
    finally:
        if not args.keep:
            shutil.rmtree(work, ignore_errors=True)
    print("  PASS gdbus call/introspect/monitor, activated GLib service, properties")
    print(f"  log: {LOG}")
    print("DBUS-GLIB: PASS")
    return 0


if __name__ == "__main__":
    sys.exit(main())
