#!/usr/bin/env python3
"""GTK3/GTK4 on the FerrumOS Linux ABI: reproducible feasibility test.

The test has three independent parts:

  host     build the real GTK probes, run them against the test-fixture
           Wayland compositor on the host (fast protocol baseline);
  bios     boot FerrumOS (q35 + virtio-gpu), run the same GTK3/GTK4 probes
           against the fixture compositor, verify QMP scanout pixels, then
           demonstrate the shipped G6 compositor blockers on a second socket;
  uefi     repeat the fixture GTK3 window proof under OVMF.

The fixture compositor is a *test-only* extension of user/wayland: it adds
wl_shm_pool resize, a minimal wl_data_device_manager, a real XKB_V1 keymap
file, and late ack_configure handling.  It is not the shipped compositor.
The shipped G6 blockers are reported separately and are expected to fail.

No VM, Linux kernel or reimplementation is used.  QEMU TCG executes the
FerrumOS kernel; the GTK binaries are the host's real dynamically-linked
Linux ELF files loaded by FerrumOS's own Linux ABI.
"""

from __future__ import annotations

import argparse
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
sys.path.insert(0, os.path.join(ROOT, "tests", "wayland"))
import wayland_test as w  # noqa: E402

BUILD = os.path.join(ROOT, "build")
GTK_DIR = os.path.join(BUILD, "gtk")
FS_BASE = os.path.join(BUILD, "ferrumfs.img")
BIOS = os.path.join(BUILD, "ferrum-bios.img")
UEFI = os.path.join(BUILD, "ferrum-uefi.img")
ESP = os.path.join(BUILD, "efi-fat.img")
KERNEL = os.path.join(BUILD, "kernel.bin")
STAGE1 = os.path.join(BUILD, "stage1.bin")
STAGE2 = os.path.join(BUILD, "stage2.bin")
HOSTFS = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
SHIPPED = os.path.join(BUILD, "diskbin", "wayland")
GTK3 = os.path.join(BUILD, "diskbin", "gtk3-hello")
GTK4 = os.path.join(BUILD, "diskbin", "gtk4-hello")
LAUNCH = os.path.join(BUILD, "diskbin", "gtk-launch")
FIXTURE = os.path.join(GTK_DIR, "wayland-fixture")
XKB_KEYMAP = os.path.join(ROOT, "tests", "gtk", "fixtures", "us.xkb")
FIXTURE_PATCH = os.path.join(ROOT, "tests", "gtk", "wayland-fixture.patch")
LOG = os.path.join(BUILD, "gtk-test.log")
HOST_LOG = os.path.join(BUILD, "gtk-host.log")
BLOCKER_LOG = os.path.join(BUILD, "gtk-blocker.log")

OVMF_CODE = "/usr/share/edk2/x64/OVMF_CODE.4m.fd"
OVMF_VARS = "/usr/share/edk2/x64/OVMF_VARS.4m.fd"


class Fail(Exception):
    pass


def out(msg: str = "") -> None:
    print(msg)
    with open(LOG, "a") as f:
        f.write(msg + "\n")


def run(cmd: list[str], *, cwd: str | None = None, env: dict | None = None,
        timeout: float = 600, quiet: bool = False) -> subprocess.CompletedProcess:
    r = subprocess.run(cmd, cwd=cwd, env=env, capture_output=True, text=True,
                       timeout=timeout)
    if r.returncode != 0:
        raise Fail("command failed: %s\n%s\n%s" %
                   (" ".join(cmd), r.stdout[-4000:], r.stderr[-4000:]))
    if not quiet and (r.stdout.strip() or r.stderr.strip()):
        out("  " + (r.stdout + r.stderr).strip()[-1500:])
    return r


def require(path: str, hint: str = "") -> None:
    if not os.path.exists(path):
        raise Fail(f"missing {path}" + (f" ({hint})" if hint else ""))


def pkg_libs(pkg: str) -> list[str]:
    r = subprocess.run(["pkg-config", "--libs", pkg], capture_output=True, text=True)
    if r.returncode != 0:
        raise Fail(f"pkg-config {pkg} missing; install libgtk-3-dev/libgtk-4-dev")
    return r.stdout.split()


# ---------------------------------------------------------------------------
# Build the real GTK probes, launcher, and test-fixture compositor
# ---------------------------------------------------------------------------

def build_probes() -> None:
    os.makedirs(os.path.dirname(GTK3), exist_ok=True)
    if not shutil.which("pkg-config"):
        raise Fail("pkg-config missing; install libgtk-3-dev libgtk-4-dev pkg-config")
    for pkg, src, dst, desc in (
        ("gtk+-3.0", os.path.join(ROOT, "tests/gtk/gtk3_hello.c"), GTK3, "GTK3"),
        ("gtk4", os.path.join(ROOT, "tests/gtk/gtk4_hello.c"), GTK4, "GTK4"),
    ):
        out(f"  build {desc} probe")
        run(["gcc", "-O2", "-Wall", "-Wextra",
             *subprocess.run(["pkg-config", "--cflags", pkg],
                             capture_output=True, text=True, check=True).stdout.split(),
             src, "-o", dst,
             *pkg_libs(pkg)])
    out("  build static launcher")
    run(["gcc", "-O2", "-Wall", "-Wextra", "-static", "-no-pie",
         os.path.join(ROOT, "tests/gtk/gtk_launch.c"), "-o", LAUNCH])


def build_fixture() -> None:
    src = os.path.join(GTK_DIR, "wayland-src")
    if os.path.isdir(src):
        shutil.rmtree(src)
    shutil.copytree(os.path.join(ROOT, "user", "wayland"), src)
    run(["patch", "-p1", "-i", FIXTURE_PATCH], cwd=src, quiet=True)
    out("  build test-fixture Wayland compositor")
    run(["rustc", "--edition", "2021", "-O",
         "-C", "target-feature=+crt-static", "-C", "relocation-model=static",
         "-C", "linker=cc", "-C", "link-arg=-fuse-ld=bfd",
         "-C", "link-arg=-no-pie",
         "-C", "link-arg=-Wl,-Ttext-segment=0x400000",
         "-C", "link-arg=-Wl,--build-id=none", "-C", "strip=symbols",
         os.path.join(src, "main.rs"), "-o", FIXTURE],
        timeout=300, quiet=True)
    r = subprocess.run(["readelf", "-lW", FIXTURE], capture_output=True, text=True)
    if "INTERP" in r.stdout:
        raise Fail("fixture compositor is not static")
    loads = []
    for line in r.stdout.splitlines():
        p = line.split()
        if p and p[0] == "LOAD":
            loads.append((int(p[2], 16), int(p[5], 16)))
    lo = min(v for v, _ in loads)
    hi = max(v + n for v, n in loads)
    if lo < 0x400000 or hi > 0x1000000:
        raise Fail(f"fixture LOAD range {lo:#x}..{hi:#x} outside 4..16 MiB")
    out(f"  fixture static ET_EXEC LOAD {lo:#x}..{hi:#x} OK")


# ---------------------------------------------------------------------------
# Host baseline: real GTK against the fixture compositor, no QEMU
# ---------------------------------------------------------------------------

def host_env(sock: str, hold: str = "2") -> dict:
    e = dict(os.environ)
    e.update({
        "WAYLAND_DISPLAY": sock,
        "GDK_BACKEND": "wayland",
        "XDG_RUNTIME_DIR": tempfile.mkdtemp(prefix="gtk-xdg-"),
        "HOME": tempfile.mkdtemp(prefix="gtk-home-"),
        "GTK_HOLD": hold,
        "GTK_A11Y": "none",
        "NO_AT_BRIDGE": "1",
        "DBUS_SESSION_BUS_ADDRESS": "disabled:",
        "GSETTINGS_BACKEND": "memory",
        "GDK_GL": "disable",
        "GSK_RENDERER": "cairo",
        "LANG": "C",
        "LC_ALL": "C",
        "XKB_CONFIG_ROOT": "/usr/share/X11/xkb",
    })
    return e


def run_host() -> None:
    out("== host GTK baseline against the test-fixture compositor")
    work = tempfile.mkdtemp(prefix="ferrum-gtk-host-")
    sock = os.path.join(work, "wayland-0")
    env = dict(os.environ)
    env["WAYLAND_KEYMAP"] = XKB_KEYMAP
    proc = subprocess.Popen([FIXTURE, "--socket", sock, "--width", "800",
                             "--height", "600"], env=env,
                            stdout=open(HOST_LOG, "w"), stderr=subprocess.STDOUT)
    try:
        deadline = time.time() + 15
        while time.time() < deadline and not os.path.exists(sock):
            if proc.poll() is not None:
                raise Fail("host fixture compositor exited during startup")
            time.sleep(0.05)
        if not os.path.exists(sock):
            raise Fail("host fixture socket did not appear")
        for name, elf, marker in (("GTK3", GTK3, "GTK3-MAIN-EXIT"),
                                  ("GTK4", GTK4, "GTK4-MAIN-EXIT")):
            r = subprocess.run([elf], env=host_env(sock), capture_output=True,
                               text=True, timeout=60)
            with open(HOST_LOG, "a") as f:
                f.write(f"\n--- {name} ---\n{r.stdout}\n{r.stderr}\n")
            if r.returncode != 0:
                raise Fail(f"host {name} exited {r.returncode}:\n"
                           f"{r.stdout[-3000:]}\n{r.stderr[-3000:]}")
            if marker not in r.stdout or "-MAP-OK" not in r.stdout:
                raise Fail(f"host {name} did not map/exit:\n{r.stdout[-3000:]}")
            out(f"  PASS host {name}: window mapped, cairo draw, clean exit")
    finally:
        proc.terminate()
        try:
            proc.wait(5)
        except subprocess.TimeoutExpired:
            proc.kill()


# ---------------------------------------------------------------------------
# Guest staging
# ---------------------------------------------------------------------------

def runtime_deps(path: str) -> list[tuple[str, str]]:
    r = subprocess.run(["ldd", path], capture_output=True, text=True)
    if r.returncode != 0:
        if "not a dynamic executable" in (r.stdout + r.stderr):
            return []
        raise Fail(f"ldd {path}: {r.stderr}")
    deps: list[tuple[str, str]] = []
    for line in r.stdout.splitlines():
        line = line.strip()
        if "=>" in line:
            name, rest = line.split("=>", 1)
            src = rest.strip().split(" (", 1)[0].strip()
            if name.strip() == "linux-vdso.so.1" or not src:
                continue
            deps.append((os.path.realpath(src), "/lib/" + name.strip()))
        elif line.startswith("/") and "ld-linux" in line:
            deps.append((os.path.realpath(line.split(" (", 1)[0].strip()),
                         "/lib64/ld-linux-x86-64.so.2"))
    return deps


def hostfs_put(image: str, src: str, dst: str) -> None:
    r = subprocess.run([HOSTFS, "--image", image, "--put", src, dst],
                       capture_output=True, text=True)
    if r.returncode != 0:
        raise Fail(f"hostfs put {src} {dst}: {r.stdout}{r.stderr}")


def stage_fs(work: str) -> str:
    require(FS_BASE, "run make first")
    require(HOSTFS, "run make hostfs")
    require(SHIPPED, "run make test-wayland first")
    require(XKB_KEYMAP, "tests/gtk/fixtures/us.xkb is missing")
    fs = os.path.join(work, "ferrumfs.img")
    shutil.copyfile(FS_BASE, fs)
    entries: list[tuple[str, str]] = []

    for elf, guest in ((GTK3, "/bin/gtk3-hello"),
                       (GTK4, "/bin/gtk4-hello"),
                       (LAUNCH, "/bin/gtk-launch"),
                       (FIXTURE, "/bin/wayland-fixture"),
                       (SHIPPED, "/bin/wayland-shipped")):
        entries.append((elf, guest))
        for src, dst in runtime_deps(elf):
            entries.append((src, dst))

    # The probes and compositor live in the persistent FerrumFS, mounted as
    # /disk in the guest.  hostfs paths are partition-root paths, so these
    # are /fonts/... not /disk/fonts/...
    entries += [
        (XKB_KEYMAP, "/share/xkb/us.xkb"),
        ("/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf", "/fonts/DejaVuSans.ttf"),
        ("/usr/share/glib-2.0/schemas/gschemas.compiled",
         "/share/glib-2.0/schemas/gschemas.compiled"),
    ]

    fonts_conf = os.path.join(work, "fonts.conf")
    with open(fonts_conf, "w") as f:
        f.write('<?xml version="1.0"?>\n'
                '<!DOCTYPE fontconfig SYSTEM "fonts.dtd">\n'
                '<fontconfig><dir>/disk/fonts</dir>'
                '<cachedir>/tmp/cache/fontconfig</cachedir></fontconfig>\n')
    entries.append((fonts_conf, "/etc/fonts/fonts.conf"))

    # GTK3 calls xkb_keymap_new_from_names("evdev","pc105","us") at display
    # init, before the compositor's keymap event.  Stage the xkb-data tree so
    # that default keymap is valid even before the fixture keymap arrives.
    xkb = "/usr/share/X11/xkb"
    require(xkb, "install xkb-data")
    for dp, _, fns in os.walk(xkb):
        for fn in fns:
            src = os.path.join(dp, fn)
            rel = os.path.relpath(src, xkb)
            entries.append((src, "/share/X11/xkb/" + rel))

    # glibc iconv/gconv modules for the host glibc's log conversion path.
    gconv = "/usr/lib/x86_64-linux-gnu/gconv"
    if os.path.isdir(gconv):
        for fn in os.listdir(gconv):
            src = os.path.join(gconv, fn)
            if os.path.isfile(src):
                entries.append((src, "/lib/gconv/" + fn))

    seen: set[str] = set()
    n = 0
    for src, dst in entries:
        if dst in seen:
            continue
        seen.add(dst)
        require(src)
        hostfs_put(fs, os.path.realpath(src), dst)
        n += 1
        if n % 75 == 0:
            out(f"  staged {n} files...")
    out(f"  staged {n} files into FerrumFS")
    return fs


def make_disk(work: str, fs: str, uefi: bool) -> str:
    disk = os.path.join(work, "disk-uefi.img" if uefi else "disk-bios.img")
    cmd = [sys.executable, os.path.join(ROOT, "tools", "mkdisk.py"),
           "--stage1", STAGE1, "--stage2", STAGE2, "--kernel", KERNEL,
           "--fs", fs, "--out", disk]
    if uefi:
        require(ESP, "run make esp")
        cmd += ["--efi", ESP]
    run(cmd, quiet=True)
    return disk


# ---------------------------------------------------------------------------
# Guest QEMU session
# ---------------------------------------------------------------------------

class Guest:
    def __init__(self, image: str, uefi: bool, virtio: bool = True):
        self.dir = tempfile.mkdtemp(prefix="ferrum-gtk-")
        self.image = image
        self.uefi = uefi
        self.virtio = virtio
        self.proc = None
        self.serial = None
        self.qmp = None
        self.monitor = None

    def start(self) -> None:
        ser = os.path.join(self.dir, "serial.sock")
        mon = os.path.join(self.dir, "monitor.sock")
        qmp = os.path.join(self.dir, "qmp.sock")
        cmd = ["qemu-system-x86_64", "-cpu", "max", "-m", "1536",
               "-smp", "1", "-display", "none", "-no-reboot",
               "-serial", f"unix:{ser},server=on,wait=on",
               "-monitor", f"unix:{mon},server=on,wait=off",
               "-qmp", f"unix:{qmp},server=on,wait=off",
               "-nic", "none",
               "-device", "virtio-tablet-pci",
               "-drive", f"file={self.image},format=raw,if=ide"]
        if self.virtio:
            cmd += ["-device", "virtio-gpu-pci", "-vga", "none"]
        else:
            cmd += ["-vga", "std"]
        if self.uefi:
            require(OVMF_CODE, "install OVMF")
            require(OVMF_VARS, "install OVMF")
            self.vars = os.path.join(self.dir, "OVMF_VARS.fd")
            shutil.copyfile(OVMF_VARS, self.vars)
            cmd = ["qemu-system-x86_64", "-M", "pc", "-cpu", "max",
                   "-m", "1536", "-smp", "1", "-display", "none", "-no-reboot",
                   "-drive", f"if=pflash,format=raw,readonly=on,file={OVMF_CODE}",
                   "-drive", f"if=pflash,format=raw,file={self.vars}",
                   "-serial", f"unix:{ser},server=on,wait=on",
                   "-monitor", f"unix:{mon},server=on,wait=off",
                   "-qmp", f"unix:{qmp},server=on,wait=off",
                   "-nic", "none",
                   "-device", "virtio-tablet-pci",
                   "-drive", f"file={self.image},format=raw,if=ide"]
            if self.virtio:
                cmd += ["-device", "virtio-gpu-pci", "-vga", "none"]
            else:
                cmd += ["-vga", "std"]
        else:
            cmd[1:1] = ["-M", "q35"]
        self.proc = subprocess.Popen(cmd, stdout=subprocess.DEVNULL,
                                     stderr=subprocess.DEVNULL)
        self.serial = w.Serial(w.connect_unix(ser, 30))
        self.monitor = w.Monitor(w.connect_unix(mon, 5))
        self.qmp = w.QMP(w.connect_unix(qmp, 5))

    def sync(self, timeout: float = 60) -> None:
        """Prove the shell accepts input before sending a real command."""
        for _ in range(3):
            self.serial.send("echo __GTK_SYNC__")
            r = self.serial.read_until(b"__GTK_SYNC__", timeout)
            if b"__GTK_SYNC__" in r:
                self.prompt(5)
                return
            time.sleep(0.5)
        raise Fail("shell did not answer the __GTK_SYNC__ probe")

    def send(self, text: str) -> None:
        # The kernel console is a character device; a burst sent while the
        # previous command's output is still draining can drop characters.
        # A sync command makes the input path observable and retryable.
        self.sync()
        time.sleep(0.5)
        self.serial.send(text)

    def prompt(self, timeout: float = 120) -> bytes:
        return self.serial.read_until(b"ferrum:/# ", timeout)

    def stop(self) -> None:
        try:
            if self.qmp:
                self.qmp.cmd("quit")
        except Exception:
            pass
        if self.proc and self.proc.poll() is None:
            self.proc.terminate()
            try:
                self.proc.wait(5)
            except subprocess.TimeoutExpired:
                self.proc.kill()


def start_compositor(g: Guest, path: str, sock: str,
                     extra: str = "") -> bytes:
    g.send(f"linux-spawn {path} --socket {sock} {extra}".strip())
    r = g.serial.read_until(f"WAYLAND-READY socket={sock}".encode(), 600)
    if f"WAYLAND-READY socket={sock}".encode() not in r:
        raise Fail(f"compositor {path} did not become ready on {sock}:\n"
                   + r.decode(errors="replace")[-4000:])
    prompt = g.prompt(2)
    return r + prompt


def start_gtk(g: Guest, backend_display: str, program: str, hold: str,
              marker: str, timeout: float = 1800) -> bytes:
    cmd = (f"linux /disk/bin/gtk-launch /disk/bin/{program} wayland "
           f"plain {hold} {backend_display}")
    g.send(cmd)
    return g.serial.read_until(marker.encode(), timeout)


def finish_gtk(g: Guest, program: str, mapped: bool,
               timeout: float = 900) -> bytes:
    if mapped:
        exit_marker = b"GTK3-MAIN-EXIT" if program.startswith("gtk3") else b"GTK4-MAIN-EXIT"
        second = g.serial.read_until(exit_marker, timeout)
        if exit_marker in second:
            # Consume the shell prompt before the next command; a command sent
            # while the console is still draining can lose characters.
            return second + g.prompt(20)
    return g.prompt(timeout)


def check_window_pixels(g: Guest, ppm: str, label: str) -> None:
    sw, sh, px = w.read_ppm(ppm)
    if (sw, sh) != (1280, 800):
        raise Fail(f"{label}: scanout {sw}x{sh}, expected 1280x800")
    # Window is mapped by the fixture at 16,16.  The colour bands start below
    # a small label (GTK3 ~26 px, GTK4 ~18 px); y=76 is inside both.
    for x, want, name in ((66, (255, 0, 0), "red"),
                          (256, (0, 255, 0), "green"),
                          (446, (0, 0, 255), "blue")):
        w.check_rgb(px, sw, sh, x, 76, want, f"{label} {name}")
    found = False
    # GTK4 adds a small client-side shadow/content offset even with
    # decorated=false, so search a rectangle rather than assuming the exact
    # 480x240 buffer origin.
    for y in range(110, 220):
        for x in range(220, 350):
            r, gg, b = w.pixel(px, sw, x, y)
            if abs(r - 255) <= 16 and abs(gg - 0) <= 16 and abs(b - 255) <= 16:
                found = True
                break
        if found:
            break
    if not found:
        raise Fail(f"{label}: no magenta centre square in x=220..349,y=110..219")
    if w.save_png(ppm, ppm[:-4] + ".png"):
        out(f"  wrote {ppm[:-4]}.png")


def run_fixture(uefi: bool, fs: str, work: str) -> None:
    tag = "UEFI" if uefi else "BIOS"
    out(f"== {tag} fixture compositor: real GTK3/GTK4 windows")
    fwork = os.path.join(work, "fixture")
    os.makedirs(fwork, exist_ok=True)
    disk = make_disk(fwork, fs, uefi)
    g = Guest(disk, uefi, virtio=True)
    g.start()
    transcript = bytearray()
    try:
        boot = g.serial.read_until(b"ferrum:/# ", 600)
        transcript += boot
        if b"FerrumOS" not in boot:
            raise Fail(f"{tag}: kernel did not boot")
        g.prompt(1)
        transcript += start_compositor(g, "/disk/bin/wayland-fixture",
                                       "/run/wayland-0")

        first = start_gtk(g, "/run/wayland-0", "gtk3-hello", "45",
                          "GTK3-MAP-OK")
        transcript += first
        if b"GTK3-MAP-OK" not in first:
            raise Fail(f"{tag}: GTK3 did not map:\n"
                       + first.decode(errors="replace")[-6000:])
        if b"GTK3-DRAW-OK" not in first:
            more = g.serial.read_until(b"GTK3-DRAW-OK", 30)
            first += more
            transcript += more
        ppm = os.path.join(BUILD, f"gtk3-{tag.lower()}.ppm")
        time.sleep(1.0)
        g.qmp.screendump(ppm)
        check_window_pixels(g, ppm, f"{tag} GTK3")
        second = finish_gtk(g, "gtk3-hello", True)
        transcript += second
        if b"GTK3-MAIN-EXIT" not in second:
            raise Fail(f"{tag}: GTK3 did not exit cleanly:\n"
                       + second.decode(errors="replace")[-4000:])
        out(f"  PASS {tag} GTK3: window mapped, 480x240 surface committed, pixels OK")

        first4 = start_gtk(g, "/run/wayland-0", "gtk4-hello", "45",
                           "GTK4-MAP-OK")
        transcript += first4
        if b"GTK4-MAP-OK" not in first4:
            raise Fail(f"{tag}: GTK4 did not map:\n"
                       + first4.decode(errors="replace")[-6000:])
        if b"GTK4-DRAW-OK" not in first4:
            more = g.serial.read_until(b"GTK4-DRAW-OK", 30)
            first4 += more
            transcript += more
        ppm4 = os.path.join(BUILD, f"gtk4-{tag.lower()}.ppm")
        time.sleep(1.0)
        g.qmp.screendump(ppm4)
        check_window_pixels(g, ppm4, f"{tag} GTK4")
        second4 = finish_gtk(g, "gtk4-hello", True)
        transcript += second4
        if b"GTK4-MAIN-EXIT" not in second4:
            raise Fail(f"{tag}: GTK4 did not exit cleanly:\n"
                       + second4.decode(errors="replace")[-4000:])
        out(f"  PASS {tag} GTK4: window mapped, cairo render, pixels OK")
    finally:
        try:
            g.prompt(5)
        except Exception:
            pass
        g.stop()
        with open(os.path.join(BUILD, f"gtk-{tag.lower()}.log"), "wb") as f:
            f.write(bytes(transcript))
        out(f"  log: {os.path.join(BUILD, f'gtk-{tag.lower()}.log')}")


def run_blocker(fs: str, work: str) -> None:
    out("== BIOS shipped G6 compositor: expected GTK blockers")
    bwork = os.path.join(work, "blocker")
    os.makedirs(bwork, exist_ok=True)
    disk = make_disk(bwork, fs, False)
    g = Guest(disk, False, virtio=False)
    g.start()
    transcript = bytearray()
    try:
        boot = g.serial.read_until(b"ferrum:/# ", 600)
        transcript += boot
        if b"FerrumOS" not in boot:
            raise Fail("blocker: kernel did not boot")
        g.prompt(1)
        transcript += start_compositor(g, "/disk/bin/wayland-shipped",
                                       "/run/wayland-0")

        # GTK4 fails during gtk_init_check and exits, so run it first.
        g.send("linux /disk/bin/gtk-launch /disk/bin/gtk4-hello wayland "
               "plain 10 /run/wayland-0")
        b4 = g.serial.read_until(b"required interfaces", 600)
        b4b = finish_gtk(g, "gtk4-hello", False, 120)
        transcript += b4 + b4b
        with open(BLOCKER_LOG, "ab") as f:
            f.write(b4 + b4b)
        if b"required interfaces" not in (b4 + b4b):
            raise Fail("shipped G6 did not reproduce the GTK4 "
                       "required-interface blocker:\n"
                       + (b4 + b4b).decode(errors="replace")[-4000:])
        out("  PASS shipped G6 blocker: GTK4 requires wl_data_device_manager")

        # GTK3 may stay in its main loop after the compositor drops the
        # connection.  Capture the protocol error and stop QEMU; do not wait
        # for a shell prompt.
        g.send("linux /disk/bin/gtk-launch /disk/bin/gtk3-hello wayland "
               "plain 10 /run/wayland-0")
        b3 = g.serial.read_until(b"pool resize beyond mapping", 600)
        b3 += g.serial.read_until(b"GTK3-INIT-OK", 20)
        transcript += b3
        with open(BLOCKER_LOG, "ab") as f:
            f.write(b3)
        if b"pool resize beyond mapping" not in b3:
            raise Fail("shipped G6 did not reproduce the shm resize blocker:\n"
                       + b3.decode(errors="replace")[-4000:])
        if b"GTK3-MAP-OK" in b3:
            raise Fail("GTK3 unexpectedly mapped on shipped G6")
        out("  PASS shipped G6 blocker: GTK3 stopped at wl_shm_pool.resize "
            "(pool resize beyond mapping)")
    finally:
        try:
            g.prompt(5)
        except Exception:
            pass
        g.stop()
        with open(os.path.join(BUILD, "gtk-blocker.log"), "wb") as f:
            f.write(bytes(transcript))
        out(f"  log: {os.path.join(BUILD, 'gtk-blocker.log')}")


def run_guest(uefi: bool) -> None:
    tag = "UEFI" if uefi else "BIOS"
    out(f"== {tag} GTK guest run")
    work = tempfile.mkdtemp(prefix=f"ferrum-gtk-{tag.lower()}-")
    fs = stage_fs(work)
    run_fixture(uefi, fs, work)
    if not uefi:
        run_blocker(fs, work)


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--mode", choices=("all", "host", "bios", "uefi"),
                    default="all")
    a = ap.parse_args()
    open(LOG, "w").close()
    open(BLOCKER_LOG, "w").close()
    try:
        out("== build GTK probes, launcher and test-fixture compositor")
        build_probes()
        build_fixture()
        if a.mode in ("all", "host"):
            run_host()
        if a.mode in ("all", "bios"):
            run_guest(False)
        if a.mode in ("all", "uefi"):
            run_guest(True)
        out("\nGTK-TEST: PASS (host + guest fixture; shipped blockers reproduced)")
        return 0
    except Fail as e:
        out(f"\nGTK-TEST: FAIL: {e}")
        return 1


if __name__ == "__main__":
    sys.exit(main())
