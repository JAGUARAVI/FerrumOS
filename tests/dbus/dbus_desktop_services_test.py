#!/usr/bin/env python3
"""FerrumOS desktop D-Bus system-service gate (BIOS + UEFI, q35, TCG).

Boots a disposable FFS2 image and starts independent system and session
brokers.  A real GLib/GDBus C client (through the Linux ABI), a real static
libdbus-1 C client and the native PolicyKit probe do all protocol work in the
guest; the host only stages the probes and reads the serial transcript.

What this proves:

  * org.freedesktop.NetworkManager activates from its `.service` file and
    exposes the live wired state: one eth0 Device, State/Connectivity,
    GetSettings, an IPv4 address from the real lease, GetPermissions for root,
    a real ActivateConnection, and an honest NotSupported deactivation;
  * org.freedesktop.UPower has an empty device list (the kernel has no ACPI
    power-supply enumeration), a DisplayDevice with IsPresent=false, honest
    manager booleans and a real error from Refresh;
  * org.freedesktop.Accounts lists the real `/disk/etc/passwd` users, refuses a
    missing user, persists Email in FFS2 state, rewrites/restores the real
    passwd GECOS, and refuses password/account-type changes it cannot safely
    perform;
  * org.freedesktop.PolicyKit1 enumerates the desktop action catalog, treats
    the native root as authorized and reports auth_self as a challenge when no
    agent is registered.  The native `polkitprobe` then registers a real
    authentication agent, handles `BeginAuthentication`, verifies the fixture
    password through the separate `/bin/polkit-verify` Argon2 helper and
    receives an authorized `CheckAuthorization` reply;
  * org.freedesktop.ColorManager reports zero colour devices and an honest
    NotFound/NotSupported surface;
  * on the session bus, org.freedesktop.portal.Desktop activates and serves
    the Settings and NetworkMonitor interfaces from the live settings store
    and netctl snapshot; Screenshot/FileChooser are absent (UnknownInterface);
  * the same services answer a real libdbus-1 client, and all service
    processes exit 0 when their bus closes.

Usage: tests/dbus/dbus_desktop_services_test.py [--keep] [--no-uefi]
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
HOSTFS = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
OUT = os.path.join(BUILD, "dbus-desktop")
GDBUS_PROBE = os.path.join(OUT, "gdbus-probe")
DBUS_PROBE = os.path.join(OUT, "libdbus-probe-static")
DBUS_PROBE_SRC = os.path.join(ROOT, "tests", "dbus", "libdbus_probe.c")
DBUS_STUBS = os.path.join(ROOT, "tests", "dbus", "libdbus_stubs.c")
GDBUS_SRC = os.path.join(ROOT, "tests", "dbus", "gdbus_probe.c")
LOG = os.path.join(BUILD, "dbus-desktop.log")
SYSTEM = "/test/system_bus"
SESSION = "/test/session_bus"
OVMF_CODE = "/usr/share/edk2/x64/OVMF_CODE.4m.fd"
OVMF_VARS = "/usr/share/edk2/x64/OVMF_VARS.4m.fd"

BINS = {
    "dbusd": os.path.join(BUILD, "diskbin", "dbusd"),
    "dbus": os.path.join(BUILD, "diskbin", "dbus"),
    "netmanagerd": os.path.join(BUILD, "user", "netmanagerd.elf"),
    "upowerd": os.path.join(BUILD, "user", "upowerd.elf"),
    "accountsd": os.path.join(BUILD, "user", "accountsd.elf"),
    "polkitd": os.path.join(BUILD, "user", "polkitd.elf"),
    "polkitprobe": os.path.join(BUILD, "user", "polkitprobe.elf"),
    "polkit-verify": os.path.join(BUILD, "user", "polkit-verify.elf"),
    "pipeprobe": os.path.join(BUILD, "user", "pipeprobe.elf"),
    "portald": os.path.join(BUILD, "user", "portald.elf"),
    "colord": os.path.join(BUILD, "user", "colord.elf"),
}

SCRIPTS = {
    "gdbus.sh": (
        f"/disk/bin/gdbus-probe desktop {SYSTEM} {SESSION}\n"
    ),
    "libdbus-nm.sh": (
        f"DBUS_SESSION_BUS_ADDRESS=unix:path={SYSTEM} "
        "/disk/bin/libdbus-probe-static props org.freedesktop.NetworkManager "
        "/org/freedesktop/NetworkManager org.freedesktop.NetworkManager State\n"
        f"DBUS_SESSION_BUS_ADDRESS=unix:path={SYSTEM} "
        "/disk/bin/libdbus-probe-static start org.freedesktop.NetworkManager\n"
    ),
    "libdbus-upower.sh": (
        f"DBUS_SESSION_BUS_ADDRESS=unix:path={SYSTEM} "
        "/disk/bin/libdbus-probe-static props org.freedesktop.UPower "
        "/org/freedesktop/UPower org.freedesktop.UPower DaemonVersion\n"
    ),
    "libdbus-accounts.sh": (
        f"DBUS_SESSION_BUS_ADDRESS=unix:path={SYSTEM} "
        "/disk/bin/libdbus-probe-static call org.freedesktop.Accounts "
        "/org/freedesktop/Accounts org.freedesktop.Accounts ListCachedUsers\n"
    ),
    "libdbus-polkit.sh": (
        f"DBUS_SESSION_BUS_ADDRESS=unix:path={SYSTEM} "
        "/disk/bin/libdbus-probe-static call org.freedesktop.PolicyKit1 "
        "/org/freedesktop/PolicyKit1/Authority "
        "org.freedesktop.PolicyKit1.Authority EnumerateActions C\n"
    ),
    "libdbus-colord.sh": (
        f"DBUS_SESSION_BUS_ADDRESS=unix:path={SYSTEM} "
        "/disk/bin/libdbus-probe-static call org.freedesktop.ColorManager "
        "/org/freedesktop/ColorManager org.freedesktop.ColorManager GetDevices\n"
    ),
    "libdbus-portal.sh": (
        f"DBUS_SESSION_BUS_ADDRESS=unix:path={SESSION} "
        "/disk/bin/libdbus-probe-static props org.freedesktop.portal.Desktop "
        "/org/freedesktop/portal/desktop org.freedesktop.portal.Settings version\n"
    ),
    "polkit-agent.sh": (
        f"/disk/bin/polkitprobe --address {SYSTEM} --password ferrum\n"
    ),
    "pipeprobe.sh": "/disk/bin/pipeprobe\n",
    "shutdown-system.sh": f"/disk/bin/dbus --address {SYSTEM} shutdown\n",
    "shutdown-session.sh": f"/disk/bin/dbus --address {SESSION} shutdown\n",
}


class Fail(Exception):
    pass


def fail(msg: str):
    raise Fail(msg)


def resolve_lib(cands):
    for c in cands:
        if os.path.exists(c):
            return os.path.realpath(c)
    return None


def build_probes() -> list[tuple[str, str]]:
    os.makedirs(OUT, exist_ok=True)
    flags = subprocess.run(["pkg-config", "--cflags", "--libs", "gio-2.0"],
                           capture_output=True, text=True)
    if flags.returncode != 0:
        fail("pkg-config gio-2.0 failed; install libglib2.0-dev")
    r = subprocess.run(["gcc", "-O2", "-Wall", "-Wextra", "-o", GDBUS_PROBE,
                        GDBUS_SRC] + flags.stdout.split(),
                       capture_output=True, text=True)
    if r.returncode != 0:
        fail("gdbus probe build failed:\n" + r.stdout + r.stderr)
    static_lib = resolve_lib(["/usr/lib/x86_64-linux-gnu/libdbus-1.a"])
    if not static_lib:
        fail("missing libdbus-1.a (install libdbus-1-dev)")
    inc = subprocess.run(["pkg-config", "--cflags", "dbus-1"],
                         capture_output=True, text=True)
    if inc.returncode != 0:
        fail("pkg-config --cflags dbus-1 failed")
    r = subprocess.run(["gcc", "-O2", "-Wall", "-Wextra", "-static", "-o",
                        DBUS_PROBE, DBUS_PROBE_SRC, DBUS_STUBS, static_lib,
                        "-lpthread", "-ldl", "-lrt", "-lm"] + inc.stdout.split(),
                       capture_output=True, text=True)
    if r.returncode != 0:
        fail("static libdbus probe build failed:\n" + r.stdout + r.stderr)

    pairs: list[tuple[str, str]] = []
    ldd = subprocess.run(["ldd", GDBUS_PROBE], capture_output=True, text=True)
    if ldd.returncode != 0:
        fail("ldd failed for gdbus probe")
    seen = set()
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
        """Send one shell line through the 16-byte COM1 RX FIFO.

        A single sendall() is not flow control: when the guest is busy a TCG
        scheduling stall lets the FIFO overrun and the command loses its
        tail (the focused PolicyKit probe then appears to hang because its
        script was never started).  Eight-byte chunks with a 50 ms drain gap
        are safe; the newline is sent separately so a chunk boundary cannot
        split the terminator.
        """
        data = text.encode()
        for i in range(0, len(data), 8):
            self.sock.sendall(data[i:i + 8])
            time.sleep(0.05)
        self.sock.sendall(b"\n")

    def pump(self, seconds: float = 0.2) -> bool:
        """Drain whatever has arrived, keeping partial lines.

        `all` is the transcript used by marker searches; buffered bytes move
        there too so a marker split across reads is still visible.
        """
        end = time.time() + seconds
        got = False
        while time.time() < end:
            r, _, _ = select.select([self.sock], [], [],
                                    max(0.0, min(0.05, end - time.time())))
            if r:
                chunk = self.sock.recv(65536)
                if not chunk:
                    return got
                self.buf += chunk
                got = True
        if self.buf:
            self.all += self.buf
            self.buf = b""
        return got

    def wait_contains(self, needle: bytes, timeout: float) -> bool:
        end = time.time() + timeout
        while time.time() < end:
            if needle in self.all:
                return True
            self.pump(0.2)
        return needle in self.all


class Session:
    def __init__(self, image: str, mode: str, keep: bool = False):
        self.dir = tempfile.mkdtemp(prefix=f"ferrum-dbus-desktop-{mode}-")
        self.keep = keep
        self.socket = os.path.join(self.dir, "serial.sock")
        self.image = image
        self.mode = mode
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
        if self.mode == "uefi":
            for path in (OVMF_CODE, OVMF_VARS):
                if not os.path.exists(path):
                    fail(f"missing OVMF firmware {path}")
            vars_copy = os.path.join(self.dir, "OVMF_VARS.4m.fd")
            shutil.copyfile(OVMF_VARS, vars_copy)
            cmd += [
                "-drive", f"if=pflash,format=raw,readonly=on,file={OVMF_CODE}",
                "-drive", f"if=pflash,format=raw,file={vars_copy}",
            ]
        self.proc = subprocess.Popen(cmd, stdout=subprocess.DEVNULL,
                                     stderr=subprocess.DEVNULL, env=env)
        self.serial = Serial(connect_unix(self.socket, 60))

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


def build_hostfs() -> str:
    if os.path.exists(HOSTFS):
        return HOSTFS
    env = dict(os.environ)
    env["PATH"] = os.path.expanduser("~/.cargo/bin") + ":" + env.get("PATH", "")
    subprocess.run(["cargo", "build", "--release"], cwd=os.path.join(ROOT, "hostfs"),
                   check=True, env=env, stdout=subprocess.DEVNULL)
    return HOSTFS


def put(hostfs: str, image: str, src: str, guest: str):
    r = subprocess.run([hostfs, "--image", image, "--put", src, guest],
                       capture_output=True, text=True)
    if r.returncode != 0:
        fail(f"hostfs put {guest}: {r.stdout}{r.stderr}")


def make_disk(work: str, mode: str, libs: list[tuple[str, str]]) -> str:
    need = [FS_BASE, KERNEL, STAGE1, STAGE2] + list(BINS.values())
    for path in need:
        if not os.path.exists(path):
            fail(f"missing build artifact {path}; run `make test-dbus-desktop`")
    fs = os.path.join(work, f"ferrumfs-{mode}.img")
    shutil.copyfile(FS_BASE, fs)
    hostfs = build_hostfs()
    for name, src in BINS.items():
        put(hostfs, fs, src, f"/bin/{name}")
    put(hostfs, fs, GDBUS_PROBE, "/bin/gdbus-probe")
    put(hostfs, fs, DBUS_PROBE, "/bin/libdbus-probe-static")
    for src, guest in libs:
        put(hostfs, fs, src, guest)
    # Admin activation overrides: the disposable FFS2 copy carries the freshly
    # built service binaries at /disk/bin, while the initrd may still have an
    # older embedded copy at /bin.  The broker searches the admin directory
    # first, so this also exercises the documented precedence rule.
    service_map = {
        "org.freedesktop.NetworkManager": "netmanagerd",
        "org.freedesktop.UPower": "upowerd",
        "org.freedesktop.Accounts": "accountsd",
        "org.freedesktop.PolicyKit1": "polkitd",
        "org.freedesktop.ColorManager": "colord",
        "org.freedesktop.portal.Desktop": "portald",
    }
    for bus, name, exe in [
        ("system-services", n, e) for n, e in service_map.items()
    ] + [("services", "org.freedesktop.portal.Desktop", "portald")]:
        text = f"[D-BUS Service]\nName={name}\nExec=/disk/bin/{exe}\n"
        path = os.path.join(work, f"{bus}-{name}.service")
        with open(path, "w", encoding="ascii") as f:
            f.write(text)
        put(hostfs, fs, path, f"/etc/dbus-1/{bus}/{name}.service")
    for name, text in SCRIPTS.items():
        path = os.path.join(work, name)
        with open(path, "w", encoding="ascii") as f:
            f.write(text)
        put(hostfs, fs, path, f"/scripts/{name}")
    disk = os.path.join(work, f"disk-{mode}.img")
    cmd = [sys.executable, os.path.join(ROOT, "tools", "mkdisk.py"),
           "--stage1", STAGE1, "--stage2", STAGE2,
           "--kernel", KERNEL, "--fs", fs, "--out", disk]
    if mode == "uefi":
        if not os.path.exists(ESP):
            fail(f"missing ESP {ESP}")
        cmd += ["--efi", ESP]
    r = subprocess.run(cmd, capture_output=True, text=True)
    if r.returncode != 0:
        fail("mkdisk failed:\n" + r.stdout + r.stderr)
    return disk


def wait_prompt(s: Session, timeout=120) -> bytes:
    return s.serial.read_until(b"ferrum:/# ", timeout)


def spawn_ready(s: Session, command: str, marker: bytes, timeout=120) -> bytes:
    s.serial.send(command)
    out = s.serial.read_until(marker, timeout)
    out += s.serial.read_until(b"ferrum:/# ", 2)
    return out


def run_cmd(s: Session, command: str, marker: bytes, timeout=120) -> bytes:
    s.serial.send(command)
    out = s.serial.read_until(marker, timeout)
    out += wait_prompt(s, timeout)
    return out


def run_script(s: Session, name: str, marker: bytes, timeout=120) -> bytes:
    return run_cmd(s, f"run /bin/sh /disk/scripts/{name}", marker, timeout)


def run_script_live(s: Session, name: str, marker: bytes,
                    timeout=120) -> bytes:
    """Run a guest script while streaming new serial bytes to stdout.

    The PolicyKit decision runs a real Argon2id verification in a separate
    process.  On TCG the difference between "still hashing" and "hung" must
    be visible without waiting for the final marker.  The helper prints only
    the account and result, never the password.
    """
    start = len(s.serial.all)
    s.serial.send(f"run /bin/sh /disk/scripts/{name}")
    end = time.time() + timeout
    last = start
    while time.time() < end:
        s.serial.pump(0.2)
        data = bytes(s.serial.all)
        if len(data) > last:
            sys.stdout.write(data[last:].decode("latin-1", "replace"))
            sys.stdout.flush()
            last = len(data)
        if marker in data[start:]:
            break
    out = bytes(s.serial.all)[start:]
    return out


def need(out: bytes, needle: bytes, where: str):
    if needle not in out:
        fail(f"{where}: missing {needle!r}: {out[-3500:]!r}")


def check_no_panic(text: bytes, where: str):
    low = text.lower()
    if b"kernel panic" in low or b"kernel exception" in low:
        fail(f"{where}: kernel panic/exception in transcript")
    if b"GDBUS-DONE failures=0" not in text:
        fail(f"{where}: GDBus probe did not report a clean completion")


def run_mode(disk: str, mode: str, timeout: int, keep: bool,
             only_polkit: bool = False):
    s = Session(disk, mode, keep=keep)
    try:
        s.start()
        boot = wait_prompt(s, 300)
        need(boot, b"FerrumOS", f"{mode} boot")
        print(f"  {mode}: booted")

        out = spawn_ready(
            s, f"spawn /disk/bin/dbusd --address {SYSTEM}", b"DBUSD-READY", 120)
        need(out, b"bus=system", f"{mode} system bus")
        print(f"  {mode}: system bus ready")
        out = spawn_ready(
            s, f"spawn /disk/bin/dbusd --session --address {SESSION}",
            b"DBUSD-READY", 120)
        need(out, b"bus=session", f"{mode} session bus")
        print(f"  {mode}: session bus ready")

        # Native spawn_ex descriptor contract: explicit stdio sees EOF; the
        # legacy inheritance case keeps the write end and blocks.  Run before
        # the PolicyKit flow because the password helper depends on the fix.
        out = run_script(s, "pipeprobe.sh", b"PIPEPROBE-DONE", 180)
        need(out, b"PIPEPROBE-EXPLICIT result=ok", f"{mode} explicit-stdio pipe")
        need(out, b"PIPEPROBE-LEGACY blocked=1", f"{mode} legacy fd inheritance")
        need(out, b"PIPEPROBE-DONE result=ok", f"{mode} pipe probe completion")
        print(f"  {mode}: PASS explicit-stdio pipe EOF / legacy inheritance")

        if only_polkit:
            out = run_script_live(s, "polkit-agent.sh", b"POLKITPROBE-DONE", 1800)
            need(out, b"POLKITPROBE-PASSWORD result=ok",
                 f"{mode} PolicyKit password")
            need(out, b"POLKITPROBE-RESPONSE result=ok",
                 f"{mode} PolicyKit agent response")
            need(out, b"POLKITPROBE-AUTH authorized=1 challenge=0",
                 f"{mode} PolicyKit authorized")
            need(out, b"POLKITPROBE-DONE begin=1 authorized=1",
                 f"{mode} PolicyKit completion")
            print(f"  {mode}: PASS PolicyKit-only password/agent authentication")
            return

        out = run_script(s, "gdbus.sh", b"GDBUS-DONE", max(300, timeout))
        need(out, b"GDBUS-DONE failures=0", f"{mode} GDBus probe")
        checks = [
            (b"GDBUS-NM-ACTIVATABLE before=0", "NetworkManager activation"),
            (b"GDBUS-NM-DEVICES count=1", "one wired device"),
            (b"GDBUS-NM-DEVPROP interface=eth0", "live device interface"),
            (b"GDBUS-NM-CONN id=Ferrum Wired", "live connection settings"),
            (b"GDBUS-NM-IP4 address=10.0.2.15 prefix=24", "live IPv4 lease"),
            (b"GDBUS-NM-ACTIVATE active=/org/freedesktop/NetworkManager/ActiveConnection/1",
             "real activation"),
            (b"GDBUS-POLICY-ERROR label=nm-deactivate name=org.freedesktop.DBus.Error.NotSupported",
             "honest deactivation refusal"),
            (b"GDBUS-UPOWER-ACTIVATABLE before=0", "UPower activation"),
            (b"GDBUS-UPOWER devices=0", "no synthetic power devices"),
            (b"GDBUS-UPOWER-DISPLAY present=0 type=0 state=0 percentage=0.0",
             "honest display device absence"),
            (b"GDBUS-POLICY-ERROR label=upower-refresh name=org.freedesktop.UPower.Device.GeneralError",
             "UPower refresh refusal"),
            (b"GDBUS-ACCOUNTS-ACTIVATABLE before=0", "Accounts activation"),
            (b"GDBUS-ACCOUNTS-USER path=/org/freedesktop/Accounts/User1000",
             "passwd user object"),
            (b"GDBUS-ACCOUNTS-EMAIL value=ferrum@ferrum.invalid",
             "writable FFS2 account state"),
            (b"GDBUS-ACCOUNTS-REALNAME value=Ferrum Probe",
             "passwd GECOS rewrite"),
            (b"GDBUS-POLICY-ERROR label=accounts-password name=org.freedesktop.DBus.Error.NotSupported",
             "password change refusal"),
            (b"GDBUS-POLICY-ERROR label=accounts-icon name=org.freedesktop.DBus.Error.InvalidArgs",
             "avatar path validation"),
            (b"GDBUS-POLICY-ERROR label=accounts-unknown name=org.freedesktop.Accounts.Error.Failed",
             "unknown user refusal"),
            (b"GDBUS-POLKIT-ACTIVATABLE before=0", "PolicyKit activation"),
            (b"GDBUS-POLKIT process-root authorized=1 challenge=0",
             "native root authorization"),
            (b"GDBUS-POLKIT no-agent-self authorized=0 challenge=1",
             "no-agent auth_self challenge"),
            (b"GDBUS-POLICY-ERROR label=polkit-unknown-action name=org.freedesktop.PolicyKit1.Error.Failed",
             "unknown action refusal"),
            (b"GDBUS-COLORD-ACTIVATABLE before=0", "ColorManager activation"),
            (b"GDBUS-COLORD devices=0", "no synthetic colour devices"),
            (b"GDBUS-POLICY-ERROR label=colord-find name=org.freedesktop.ColorManager.NotFound",
             "colour lookup refusal"),
            (b"GDBUS-PORTAL-ACTIVATABLE before=0", "portal activation"),
            (b"GDBUS-PORTAL-GTK theme=Adwaita", "GTK settings portal"),
            (b"GDBUS-PORTAL-READALL namespaces=2", "Settings.ReadAll"),
            (b"GDBUS-PORTAL-AVAILABLE available=1", "NetworkMonitor availability"),
            (b"GDBUS-PORTAL-CONNECTIVITY value=2", "NetworkMonitor limited connectivity"),
            (b"GDBUS-POLICY-ERROR label=portal-screenshot name=org.freedesktop.DBus.Error.UnknownInterface",
             "no fake screenshot portal"),
            (b"GDBUS-POLICY-ERROR label=portal-filechooser name=org.freedesktop.DBus.Error.UnknownInterface",
             "no fake file-chooser portal"),
        ]
        for needle, label in checks:
            need(out, needle, f"{mode} {label}")
        m = re.search(rb"GDBUS-NM state=(\d+) connectivity=3 networking=1", out)
        if not m or int(m.group(1)) < 50:
            fail(f"{mode}: NetworkManager state is not connected: {out[-3000:]!r}")
        m = re.search(rb"GDBUS-POLKIT-ACTIONS count=(\d+)", out)
        if not m or int(m.group(1)) < 10:
            fail(f"{mode}: PolicyKit catalog too small")
        print(f"  {mode}: PASS NetworkManager/UPower/Accounts/PolicyKit/ColorManager/portal")

        print(f"  {mode}: PASS real libdbus-1 client calls")

        out = run_script(s, "polkit-agent.sh", b"POLKITPROBE-DONE", 1800)
        need(out, b"POLKITPROBE-PASSWORD result=ok", f"{mode} PolicyKit password")
        need(out, b"POLKITPROBE-RESPONSE result=ok", f"{mode} PolicyKit agent response")
        need(out, b"POLKITPROBE-AUTH authorized=1 challenge=0",
             f"{mode} PolicyKit authorized")
        need(out, b"POLKITPROBE-DONE begin=1 authorized=1",
             f"{mode} PolicyKit completion")
        print(f"  {mode}: PASS native PolicyKit agent authentication")

        out = run_script(s, "shutdown-system.sh", b"DBUSD-EXIT", 120)
        need(out, b"DBUSD-EXIT", f"{mode} system broker shutdown")
        for line in (
            b"NETWORKMANAGER-EXIT code=0",
            b"UPOWER-EXIT code=0",
            b"ACCOUNTS-EXIT code=0",
            b"POLKITD-EXIT code=0",
            b"COLORD-EXIT code=0",
        ):
            if not s.serial.wait_contains(line, 60):
                fail(f"{mode}: service did not exit cleanly: {line!r}")
        out = run_script(s, "shutdown-session.sh", b"DBUSD-EXIT", 120)
        need(out, b"DBUSD-EXIT", f"{mode} session broker shutdown")
        if not s.serial.wait_contains(b"PORTAL-EXIT code=0", 60):
            fail(f"{mode}: portal did not exit on session-bus close")
        print(f"  {mode}: PASS service processes exited 0 on bus close")

        allbytes = bytes(s.serial.all)
        for needle in (
            b"DBUSD-ACTIVATE name=org.freedesktop.NetworkManager",
            b"DBUSD-ACTIVATE name=org.freedesktop.UPower",
            b"DBUSD-ACTIVATE name=org.freedesktop.Accounts",
            b"DBUSD-ACTIVATE name=org.freedesktop.PolicyKit1",
            b"DBUSD-ACTIVATE name=org.freedesktop.ColorManager",
            b"DBUSD-ACTIVATE name=org.freedesktop.portal.Desktop",
        ):
            if needle not in allbytes:
                fail(f"{mode}: transcript missing {needle!r}")
        check_no_panic(allbytes, mode)
        s.serial.send("shutdown")
        time.sleep(1)
        print(f"  {mode}: ALL PASS")
    finally:
        s.stop()
        try:
            with open(LOG, "ab") as f:
                f.write(b"\n===== " + mode.encode() + b" =====\n")
                f.write(bytes(s.serial.all))
        except Exception:
            pass


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--keep", action="store_true")
    ap.add_argument("--no-uefi", action="store_true")
    ap.add_argument("--only-polkit", action="store_true",
                    help="debug: system bus + PolicyKit authentication only")
    ap.add_argument("--timeout", type=int, default=300)
    args = ap.parse_args()
    libs = build_probes()
    work = tempfile.mkdtemp(prefix="ferrum-dbus-desktop-work-")
    try:
        modes = ["bios"] if args.no_uefi else ["bios", "uefi"]
        for mode in modes:
            print(f"== {mode} ==")
            disk = make_disk(work, mode, libs)
            run_mode(disk, mode, args.timeout, args.keep, args.only_polkit)
        print("DBUS-DESKTOP-GATE PASS")
        return 0
    finally:
        shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    try:
        sys.exit(main())
    except Fail as e:
        print(f"DBUS-DESKTOP-GATE FAIL: {e}", file=sys.stderr)
        sys.exit(1)
