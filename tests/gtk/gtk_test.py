#!/usr/bin/env python3
"""GTK3/GTK4 on the FerrumOS Linux ABI, against the shipped compositor.

The test has two independent parts:

  host     optional baseline: build the real GTK probes and run them against
           the shipped compositor on the host.  The shipped compositor opens
           the absolute guest path /disk/share/xkb/us.xkb for its XKB_V1
           keymap, so this part runs only when that path is already staged on
           the host and the host DRM node is not writable.  Otherwise it is
           skipped with an explicit reason; the guest runs are authoritative;
  bios     boot FerrumOS (q35 + virtio-gpu), run GTK3 and GTK4 against
           /disk/bin/wayland-shipped, verify the real XKB keymap and
           wl_data_device_manager, check QMP scanout pixels, then exit;
  uefi     repeat the same GTK3/GTK4 window proof under OVMF.

There is no fixture compositor and no test-only patch: both guest modes run
the shipped binary that `make test-wayland` exercises.  The guest image
stages the keymap at /disk/share/xkb/us.xkb, which is exactly the path the
shipped compositor opens.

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
FS_BASE = os.path.join(BUILD, "ffs2.img")
ESP = os.path.join(BUILD, "efi-fat.img")
KERNEL = os.path.join(BUILD, "kernel.bin")
STAGE1 = os.path.join(BUILD, "stage1.bin")
STAGE2 = os.path.join(BUILD, "stage2.bin")
HOSTFS = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
SHIPPED = os.path.join(BUILD, "diskbin", "wayland")
GTK3 = os.path.join(BUILD, "diskbin", "gtk3-hello")
GTK4 = os.path.join(BUILD, "diskbin", "gtk4-hello")
LAUNCH = os.path.join(BUILD, "diskbin", "gtk-launch")
XKB_KEYMAP = os.path.join(ROOT, "tests", "gtk", "fixtures", "us.xkb")
XKB_SIZE = os.path.getsize(XKB_KEYMAP)
SYSTEM_FONTS = os.path.join(ROOT, "system", "fonts")
LOG = os.path.join(BUILD, "gtk-test.log")
HOST_LOG = os.path.join(BUILD, "gtk-host.log")

# The shipped compositor opens this absolute path, both in the guest (where
# the test stages it into FFS2) and on the host.  A host baseline is only
# possible when the same path is already present; the test never creates
# /disk or edits user/wayland.
HOST_KEYMAP = "/disk/share/xkb/us.xkb"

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


def expect(blob: bytes, needle: bytes, label: str) -> None:
    if needle not in blob:
        raise Fail(f"{label}: missing {needle.decode(errors='replace')}:\n"
                   + blob.decode(errors="replace")[-6000:])


def expect_re(blob: bytes, pattern: bytes, label: str) -> re.Match:
    m = re.search(pattern, blob)
    if not m:
        raise Fail(f"{label}: no match for {pattern.decode(errors='replace')}:\n"
                   + blob.decode(errors="replace")[-6000:])
    return m


def pkg_libs(pkg: str) -> list[str]:
    r = subprocess.run(["pkg-config", "--libs", pkg], capture_output=True, text=True)
    if r.returncode != 0:
        raise Fail(f"pkg-config {pkg} missing; install libgtk-3-dev/libgtk-4-dev")
    return r.stdout.split()


# ---------------------------------------------------------------------------
# Build the real GTK probes and the static launcher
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


# ---------------------------------------------------------------------------
# Optional host baseline: real GTK against the shipped compositor, no QEMU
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


def host_baseline_reason() -> str | None:
    """Return None when the host can safely run the shipped compositor."""
    if not os.path.isfile(HOST_KEYMAP):
        return (f"the shipped compositor opens {HOST_KEYMAP}, which is not "
                "staged on this host and cannot be created without root")
    if not (0 < os.path.getsize(HOST_KEYMAP) < 1024 * 1024):
        return f"{HOST_KEYMAP} is not a plausible keymap"
    if os.access("/dev/dri/card0", os.R_OK | os.W_OK):
        return ("the shipped compositor would take over the host "
                "/dev/dri/card0; no --headless flag exists")
    return None


def run_host() -> bool:
    out("== host GTK baseline against the shipped compositor (optional)")
    reason = host_baseline_reason()
    if reason:
        out(f"  SKIP host baseline: {reason}.")
        out("       No fixture patch and no root/user-namespace mount is used.")
        out("       The BIOS/UEFI guest runs are the authoritative proof.")
        return False

    host_size = os.path.getsize(HOST_KEYMAP)
    work = tempfile.mkdtemp(prefix="ferrum-gtk-host-")
    sock = os.path.join(work, "wayland-0")
    open(HOST_LOG, "wb").close()
    comp_log = open(HOST_LOG, "ab", buffering=0)
    env = dict(os.environ)
    env["XDG_RUNTIME_DIR"] = work
    proc = subprocess.Popen([SHIPPED, "--socket", sock, "--width", "800",
                             "--height", "600"], env=env,
                            stdout=comp_log, stderr=subprocess.STDOUT)
    try:
        deadline = time.time() + 15
        while time.time() < deadline and not os.path.exists(sock):
            if proc.poll() is not None:
                raise Fail("host shipped compositor exited during startup")
            time.sleep(0.05)
        if not os.path.exists(sock):
            raise Fail("host shipped compositor socket did not appear")
        for name, elf, marker in (("GTK3", GTK3, "GTK3-MAIN-EXIT"),
                                  ("GTK4", GTK4, "GTK4-MAIN-EXIT")):
            r = subprocess.run([elf], env=host_env(sock), capture_output=True,
                               text=True, timeout=60)
            with open(HOST_LOG, "ab") as f:
                f.write(f"\n--- {name} ---\n{r.stdout}\n{r.stderr}\n".encode())
            if r.returncode != 0:
                raise Fail(f"host {name} exited {r.returncode}:\n"
                           f"{r.stdout[-3000:]}\n{r.stderr[-3000:]}")
            if marker not in r.stdout or "-MAP-OK" not in r.stdout:
                raise Fail(f"host {name} did not map/exit:\n{r.stdout[-3000:]}")
            out(f"  PASS host {name}: window mapped, cairo draw, clean exit")

        blob = open(HOST_LOG, "rb").read()
        expect(blob, f"WAYLAND-KEYMAP-FILE path={HOST_KEYMAP} size={host_size}".encode(),
               "host shipped compositor keymap file")
        expect_re(blob, rb"WAYLAND-KEYMAP client=\d+ format=1 size=%d\b" % host_size,
                  "host shipped compositor keymap delivery")
        out("  PASS host shipped compositor: XKB_V1 keymap delivered")
        return True
    finally:
        proc.terminate()
        try:
            proc.wait(5)
        except subprocess.TimeoutExpired:
            proc.kill()
        comp_log.close()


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
    require(SHIPPED, "run make first")
    require(XKB_KEYMAP, "tests/gtk/fixtures/us.xkb is missing")
    fs = os.path.join(work, "ffs2.img")
    shutil.copyfile(FS_BASE, fs)
    entries: list[tuple[str, str]] = []

    for elf, guest in ((GTK3, "/bin/gtk3-hello"),
                       (GTK4, "/bin/gtk4-hello"),
                       (LAUNCH, "/bin/gtk-launch"),
                       (SHIPPED, "/bin/wayland-shipped")):
        entries.append((elf, guest))
        for src, dst in runtime_deps(elf):
            entries.append((src, dst))

    # The probes and the shipped compositor live in the persistent FFS2,
    # mounted as /disk in the guest.  hostfs paths are partition-root paths,
    # so these are /fonts/... not /disk/fonts/...
    #
    # /share/xkb/us.xkb is the path the shipped compositor opens for its
    # XKB_V1 keymap; no patch or fixture compositor is involved.
    entries += [
        (XKB_KEYMAP, "/share/xkb/us.xkb"),
        ("/usr/share/glib-2.0/schemas/gschemas.compiled",
         "/share/glib-2.0/schemas/gschemas.compiled"),
    ]

    # Ship the whole curated collection, not just one face.  The guest sees
    # the FFS2 partition at /disk, so partition path /fonts/... is
    # /disk/fonts/... at runtime.
    if os.path.isdir(SYSTEM_FONTS):
        for name in sorted(os.listdir(SYSTEM_FONTS)):
            path = os.path.join(SYSTEM_FONTS, name)
            if os.path.isfile(path) and name.lower().endswith((".ttf", ".otf")):
                entries.append((path, "/fonts/" + name))
        licdir = os.path.join(SYSTEM_FONTS, "licenses")
        if os.path.isdir(licdir):
            for name in sorted(os.listdir(licdir)):
                path = os.path.join(licdir, name)
                if os.path.isfile(path):
                    entries.append((path, "/fonts/licenses/" + name))

    fonts_conf = os.path.join(work, "fonts.conf")
    source_conf = os.path.join(SYSTEM_FONTS, "fonts.conf")
    if os.path.isfile(source_conf):
        shutil.copyfile(source_conf, fonts_conf)
    else:
        with open(fonts_conf, "w") as f:
            f.write('<?xml version="1.0"?>\n'
                    '<!DOCTYPE fontconfig SYSTEM "fonts.dtd">\n'
                    '<fontconfig><dir>/disk/fonts</dir>'
                    '<cachedir>/tmp/cache/fontconfig</cachedir></fontconfig>\n')
    entries.append((fonts_conf, "/etc/fonts/fonts.conf"))

    # GTK3 calls xkb_keymap_new_from_names("evdev","pc105","us") at display
    # init, before the compositor's keymap event.  Stage the xkb-data tree so
    # that default keymap is valid even before the XKB_V1 keymap arrives.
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
    out(f"  staged {n} files into FFS2")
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


def window_rect(blob: bytes, label: str) -> tuple[int, int, int, int]:
    rects = []
    for m in re.finditer(
            rb"WAYLAND-MAP client=\d+ surface=\d+ x=(-?\d+) y=(-?\d+) "
            rb"w=(\d+) h=(\d+) scale=\d+", blob):
        x, y, ww, hh = (int(v) for v in m.groups())
        # Ignore cursor/panel-sized surfaces; the GTK toplevel is 480x240.
        if ww >= 400 and hh >= 200:
            rects.append((x, y, ww, hh))
    if not rects:
        raise Fail(f"{label}: no mapped toplevel in WAYLAND-MAP:\n"
                   + blob.decode(errors="replace")[-5000:])
    return rects[-1]


def check_window_pixels(ppm: str, rect: tuple[int, int, int, int],
                        label: str) -> None:
    sw, sh, px = w.read_ppm(ppm)
    if (sw, sh) != (1280, 800):
        raise Fail(f"{label}: scanout {sw}x{sh}, expected 1280x800")
    x, y, ww, hh = rect
    if x < 0 or y < 0 or x + ww > sw or y + hh > sh:
        raise Fail(f"{label}: window {ww}x{hh} at {x},{y} outside {sw}x{sh}")
    # The toplevel has a small top label; sample the three cairo bands well
    # below it in the drawing area, then search the centre for the magenta
    # square (the drawing area is not necessarily centred in the 480x240
    # window because of the label row).
    by = y + (hh * 7) // 10
    for num, den, want, name in ((1, 6, (255, 0, 0), "red"),
                                 (1, 2, (0, 255, 0), "green"),
                                 (5, 6, (0, 0, 255), "blue")):
        bx = x + (ww * num) // den
        w.check_rgb(px, sw, sh, bx, by, want, f"{label} {name}")
    found = False
    for cy in range(y + (hh * 2) // 5, y + (hh * 4) // 5, 2):
        for cx in range(x + (ww * 2) // 5, x + (ww * 3) // 5, 2):
            r, gg, b = w.pixel(px, sw, cx, cy)
            if abs(r - 255) <= 16 and abs(gg - 0) <= 16 and abs(b - 255) <= 16:
                found = True
                break
        if found:
            break
    if not found:
        raise Fail(f"{label}: no magenta centre square inside window "
                   f"{ww}x{hh} at {x},{y}")
    if w.save_png(ppm, ppm[:-4] + ".png"):
        out(f"  wrote {ppm[:-4]}.png")


def read_commit(g: Guest, blob: bytes, timeout: float = 120) -> bytes:
    """Return the bytes needed to complete a WAYLAND-COMMIT/RELEASE pair.

    The compositor logs the commit line and then immediately the release; the
    release marker guarantees the whole commit line (including 480x240) is in
    the captured bytes rather than split at the next read boundary.
    """
    if b"WAYLAND-COMMIT" not in blob or b"WAYLAND-RELEASE" not in blob:
        return g.serial.read_until(b"WAYLAND-RELEASE", timeout)
    return b""


def expect_no_old_blockers(blob: bytes, label: str) -> None:
    for bad in (b"pool resize beyond mapping", b"pool resize remap failed",
                b"ack_configure serial mismatch",
                b"does not provide one or more of the required interfaces",
                b"WAYLAND-ERROR"):
        if bad in blob:
            raise Fail(f"{label}: shipped compositor still reports "
                       f"{bad.decode(errors='replace')}:\n"
                       + blob.decode(errors="replace")[-6000:])


def run_windows(uefi: bool, fs: str, work: str) -> None:
    tag = "UEFI" if uefi else "BIOS"
    out(f"== {tag} shipped compositor: real GTK3/GTK4 windows")
    fwork = os.path.join(work, tag.lower())
    os.makedirs(fwork, exist_ok=True)
    disk = make_disk(fwork, fs, uefi)
    g = Guest(disk, uefi, virtio=True)
    g.start()
    transcript = bytearray()
    try:
        boot = g.serial.read_until(b"ferrum:/# ", 600)
        transcript += boot
        expect(boot, b"FerrumOS", f"{tag} boot")
        g.prompt(1)
        start = start_compositor(g, "/disk/bin/wayland-shipped",
                                 "/run/wayland-0")
        transcript += start
        expect(start, b"WAYLAND-READY socket=/run/wayland-0", f"{tag} ready")
        expect(start,
               f"WAYLAND-KEYMAP-FILE path=/disk/share/xkb/us.xkb size={XKB_SIZE}".encode(),
               f"{tag} shipped keymap file")
        out(f"  PASS {tag} shipped compositor: loaded "
            f"/disk/share/xkb/us.xkb ({XKB_SIZE} bytes)")

        # ---- GTK3 ------------------------------------------------------
        first = start_gtk(g, "/run/wayland-0", "gtk3-hello", "45",
                          "GTK3-MAP-OK")
        transcript += first
        if b"GTK3-MAP-OK" not in first:
            raise Fail(f"{tag}: GTK3 did not map:\n"
                       + first.decode(errors="replace")[-6000:])
        if b"GTK3-DRAW-OK" not in first:
            more = g.serial.read_until(b"GTK3-DRAW-OK", 60)
            first += more
            transcript += more
        more = read_commit(g, first)
        first += more
        transcript += more
        expect(first, b"GTK3-MAP-OK", f"{tag} GTK3 map")
        expect(first, b"GTK3-DRAW-OK", f"{tag} GTK3 draw")
        expect(first, b"GTK3-INIT-OK display=/run/wayland-0 type=GdkWaylandDisplay",
               f"{tag} GTK3 init")
        expect_re(first, rb"WAYLAND-KEYMAP client=\d+ format=1 size=%d\b" % XKB_SIZE,
                  f"{tag} GTK3 keymap delivery")
        expect_re(first, rb"WAYLAND-COMMIT client=\d+ surface=\d+ buffer=\d+ "
                          rb"480x240 attach=-?\d+,-?\d+ pos=-?\d+,-?\d+ z=\d+ serial=\d+",
                  f"{tag} GTK3 commit")
        rect3 = window_rect(first, f"{tag} GTK3")
        ppm = os.path.join(BUILD, f"gtk3-{tag.lower()}.ppm")
        time.sleep(1.0)
        g.qmp.screendump(ppm)
        check_window_pixels(ppm, rect3, f"{tag} GTK3")
        second = finish_gtk(g, "gtk3-hello", True)
        transcript += second
        expect(second, b"GTK3-MAIN-EXIT", f"{tag} GTK3 exit")
        out(f"  PASS {tag} GTK3: shipped XKB_V1 keymap, window mapped, "
            f"480x240 surface committed, pixels OK")

        # ---- GTK4 ------------------------------------------------------
        first4 = start_gtk(g, "/run/wayland-0", "gtk4-hello", "45",
                           "GTK4-MAP-OK")
        transcript += first4
        if b"GTK4-MAP-OK" not in first4:
            raise Fail(f"{tag}: GTK4 did not map:\n"
                       + first4.decode(errors="replace")[-6000:])
        if b"GTK4-DRAW-OK" not in first4:
            more4 = g.serial.read_until(b"GTK4-DRAW-OK", 60)
            first4 += more4
            transcript += more4
        more4 = read_commit(g, first4)
        first4 += more4
        transcript += more4
        expect(first4, b"GTK4-MAP-OK", f"{tag} GTK4 map")
        expect(first4, b"GTK4-DRAW-OK", f"{tag} GTK4 draw")
        expect(first4, b"GTK4-INIT-OK display=/run/wayland-0 type=GdkWaylandDisplay",
               f"{tag} GTK4 init")
        expect_re(first4, rb"WAYLAND-KEYMAP client=\d+ format=1 size=%d\b" % XKB_SIZE,
                  f"{tag} GTK4 keymap delivery")
        expect_re(first4,
                  rb"WAYLAND-BIND client=\d+ name=\d+ "
                  rb"interface=wl_data_device_manager version=3 id=\d+",
                  f"{tag} GTK4 wl_data_device_manager bind")
        out(f"  PASS {tag} GTK4: saw wl_data_device_manager version=3")
        expect_re(first4, rb"WAYLAND-COMMIT client=\d+ surface=\d+ buffer=\d+ "
                           rb"480x240 attach=-?\d+,-?\d+ pos=-?\d+,-?\d+ z=\d+ serial=\d+",
                  f"{tag} GTK4 commit")
        rect4 = window_rect(first4, f"{tag} GTK4")
        ppm4 = os.path.join(BUILD, f"gtk4-{tag.lower()}.ppm")
        time.sleep(1.0)
        g.qmp.screendump(ppm4)
        check_window_pixels(ppm4, rect4, f"{tag} GTK4")
        second4 = finish_gtk(g, "gtk4-hello", True)
        transcript += second4
        expect(second4, b"GTK4-MAIN-EXIT", f"{tag} GTK4 exit")
        out(f"  PASS {tag} GTK4: wl_data_device_manager, XKB_V1 keymap, "
            f"window mapped, cairo render, pixels OK")

        expect_no_old_blockers(bytes(transcript), f"{tag} shipped compositor")
    finally:
        try:
            g.prompt(5)
        except Exception:
            pass
        g.stop()
        log = os.path.join(BUILD, f"gtk-{tag.lower()}.log")
        with open(log, "wb") as f:
            f.write(bytes(transcript))
        out(f"  log: {log}")


def run_guest(uefi: bool) -> None:
    work = tempfile.mkdtemp(prefix=f"ferrum-gtk-{('uefi' if uefi else 'bios')}-")
    fs = stage_fs(work)
    run_windows(uefi, fs, work)


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--mode", choices=("all", "host", "bios", "uefi"),
                    default="all")
    a = ap.parse_args()
    open(LOG, "w").close()
    host_ran = False
    try:
        out("== build GTK3/GTK4 probes and static launcher")
        build_probes()
        if a.mode in ("all", "host"):
            host_ran = run_host()
        if a.mode in ("all", "bios"):
            run_guest(False)
        if a.mode in ("all", "uefi"):
            run_guest(True)
        if a.mode == "host" and not host_ran:
            out("\nGTK-TEST: PASS (host baseline skipped; no guest mode requested)")
        elif host_ran:
            out("\nGTK-TEST: PASS (shipped compositor; host baseline + "
                "BIOS/UEFI GTK3/GTK4 windows)")
        else:
            out("\nGTK-TEST: PASS (shipped compositor; BIOS/UEFI GTK3/GTK4 "
                "windows, host baseline skipped)")
        return 0
    except Fail as e:
        out(f"\nGTK-TEST: FAIL: {e}")
        return 1


if __name__ == "__main__":
    sys.exit(main())
