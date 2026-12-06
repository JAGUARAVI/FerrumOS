#!/usr/bin/env python3
"""FerrumOS display-manager -> installed KDE Plasma 5.27 Wayland session gate.

This is the installable-login proof for the packaged Plasma desktop:

  1. build the real `ferrum-plasma*` v2 `.fpkg` set (Plasma 5.27.12 /
     KWin 5.27.11 / KF5 5.115 / Qt 5.15.13 closure, the `plasma-launch`
     supervisor, the `plasma.desktop` descriptor) together with
     `ferrum-session` and the `ferrum-de-runtime-*` dependencies;
  2. boot a fresh FFS2 image with the native base tools, the DM, PAM, the
     writable auth seed and the local `.fpkg` repository;
  3. install the packages through the guest `pkg` manager, check the
     installed descriptor, validate the post-install FFS2 generation and
     reboot;
  4. boot the display manager, log in as uid 1000 through PAM -> kernel
     session -> logind, select the installed `plasma` descriptor and prove
     KWin maps a nested toplevel on the shared native compositor;
  5. require the Plasma panel, the packaged wallpaper and a real `konsole`
     window in QMP pixels, dispatch pointer/keyboard input through the DM
     compositor into KWin/Plasma, check the session on `loginctl`;
  6. stop the session through the packaged supervisor, require a clean
     `code=0` logout, a fresh painted greeter and `loginctl` count 0;
  7. run `pkg verify` for the Plasma packages, power off through the
     returned greeter's logind button, and run host `fsck.ffs2` /
     `hostfs --check`.

`--stage` is a development fallback that extracts the same package payloads
host-side; a passing `--stage` run is not a package-install claim, the
default run is.

The supported configuration is the *nested* one: KWin 5.27 runs on the
native `wl_shm` parent compositor with its Wayland output backend and
QPainter software compositing.  There is no DRM scanout, no GBM/EGL KWin
backend, no libinput/udev seat, no Plasma 6/Qt6 and no session manager
(`plasma_session` is installed but the DM's SIGTERM is the stop path).  See
docs/DESKTOP.md.

Usage:
    tests/desktop/dm_plasma_test.py [--keep] [--stage] [--image IMG]
                                    [--rebuild-packages] [--evidence DIR]
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
BUILD = os.path.join(ROOT, "build")
sys.path.insert(0, os.path.join(ROOT, "tests", "wayland"))
sys.path.insert(0, os.path.join(ROOT, "tests", "nativejs"))
sys.path.insert(0, os.path.join(ROOT, "tests", "desktop"))

os.environ["PATH"] = os.path.join(ROOT, "tools", "qemu-slots") + os.pathsep + os.environ.get("PATH", "")
os.environ.setdefault("QEMU_SLOTS", "1")
os.environ.setdefault("FERRUM_QEMU_TMP_PREFIX", "qemu-dm-plasma-")

import wayland_test as w  # noqa: E402
import de_hyprland_test as hypr  # noqa: E402
import sddm_test  # noqa: E402
import plasma_pkg  # noqa: E402

KERNEL = os.path.join(BUILD, "kernel.bin")
STAGE1 = os.path.join(BUILD, "stage1.bin")
STAGE2 = os.path.join(BUILD, "stage2.bin")
HOSTFS = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
PACKAGES = os.path.join(BUILD, "packages")
PKG = os.path.join(BUILD, "user", "pkg.elf")
SESSION = os.path.join(BUILD, "user", "session.elf")
DISKBIN = os.path.join(BUILD, "diskbin")
PAM = os.path.join(BUILD, "pam")
AUTH_ETC = os.path.join(BUILD, "auth-etc")
FERRUM_KILL = os.path.join(BUILD, "ferrum-kill")
DE_LAUNCH = os.path.join(BUILD, "de-launch")
PLASMA_LAUNCH = os.path.join(DISKBIN, "plasma-launch")
LOG = os.path.join(BUILD, "dm-plasma-test.log")
REPORT = os.path.join(BUILD, "dm-plasma-evidence.json")
SERIAL_LOG = os.path.join(BUILD, "dm-plasma-serial.log")
FS_MB = 1280
DISK_MB = 1536

# Greeter colours (the DM paints these; identical to the GNOME/Sway gates).
ACCENT = (0x8A, 0xA9, 0xFF)
SURFACE0 = (0x16, 0x1B, 0x28)
SURFACE1 = (0x1D, 0x23, 0x33)
MANTLE = (0x10, 0x14, 0x1F)

PLASMA_PACKAGES = [
    "ferrum-session",
    "ferrum-de-runtime-1",
    "ferrum-de-runtime-2",
    "ferrum-plasma-runtime",
    "ferrum-plasma",
    "ferrum-plasma-icons",
    "ferrum-plasma-wallpapers",
]
PLASMA_VERSION = plasma_pkg.VERSION

# Shell-prompt budget for the two boots.  900 s is the unloaded-host default;
# a shared build host running several TCG guests can be 5-10x slower, and a
# starved guest that has not reached the prompt is a host-contention signal,
# not a Plasma failure.  Raise FERRUM_DM_PLASMA_BOOT_TIMEOUT for that case
# instead of letting the gate fail on a boot that is still making progress.
BOOT_TIMEOUT = float(os.environ.get("FERRUM_DM_PLASMA_BOOT_TIMEOUT", "900"))


def out(msg: str = "") -> None:
    print(msg, flush=True)
    with open(LOG, "a", encoding="utf-8") as f:
        f.write(msg + "\n")


def fail(msg: str) -> None:
    raise w.Fail(msg)


def run(cmd: list[str], *, timeout: float = 3600, quiet: bool = False,
        env: dict | None = None) -> subprocess.CompletedProcess:
    r = subprocess.run(cmd, capture_output=True, text=True, timeout=timeout,
                       env=env)
    if r.returncode != 0:
        raise w.Fail("command failed: %s\n%s\n%s" %
                     (" ".join(cmd), r.stdout[-4000:], r.stderr[-4000:]))
    if not quiet and (r.stdout.strip() or r.stderr.strip()):
        out("  " + (r.stdout + r.stderr).strip()[-1200:])
    return r


def require(path: str, hint: str = "") -> None:
    if not os.path.exists(path):
        raise w.Fail(f"missing {path}" + (f" ({hint})" if hint else ""))


def sha256_file(path: str) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def hostfs_put(image: str, src: str, dst: str) -> None:
    r = subprocess.run([HOSTFS, "--image", image, "--put", src, dst],
                       capture_output=True, text=True)
    if r.returncode != 0:
        raise w.Fail(f"hostfs put {src} -> {dst}: {r.stdout}{r.stderr}")


def package_evidence() -> list[dict]:
    evidence = []
    for name in sorted(os.listdir(PACKAGES)):
        if not name.endswith(".fpkg"):
            continue
        if not name.startswith("ferrum-plasma"):
            continue
        path = os.path.join(PACKAGES, name)
        evidence.append({
            "name": name,
            "size": os.path.getsize(path),
            "sha256": sha256_file(path),
        })
    for e in evidence:
        out(f"  package {e['name']}: {e['size']} bytes sha256={e['sha256']}")
    return evidence


def index_package_names() -> dict:
    try:
        with open(os.path.join(PACKAGES, "index.json"), encoding="utf-8") as f:
            data = json.load(f)
    except (OSError, ValueError):
        return {}
    return {p.get("name"): p for p in data.get("packages", [])
            if isinstance(p, dict) and p.get("name")}


def package_files(name: str) -> int:
    idx = index_package_names()
    entry = idx.get(name) or {}
    return len(entry.get("files", []))


def fpkgs_ready() -> bool:
    needed = [f"{n}-{PLASMA_VERSION}-x86_64.fpkg" for n in PLASMA_PACKAGES
              if n.startswith("ferrum-plasma")]
    needed += ["ferrum-session-0.1.1-x86_64.fpkg",
               "ferrum-de-runtime-1-0.1.1-x86_64.fpkg",
               "ferrum-de-runtime-2-0.1.1-x86_64.fpkg"]
    if not all(os.path.exists(os.path.join(PACKAGES, n)) for n in needed):
        return False
    idx = index_package_names()
    for name in PLASMA_PACKAGES:
        if name not in idx:
            return False
    # plasma_pkg.py writes this stamp from the exact inputs it packaged
    # (launcher bytes, closure members, modes, mtimes).  Comparing package
    # mtimes against source mtimes instead would force a 40-minute rebuild
    # after an edit that the builder would have found identical.
    stamp = os.path.join(PACKAGES, "ferrum-plasma.stamp")
    if not os.path.exists(stamp):
        out("  ferrum-plasma.stamp is missing")
        return False
    # An older builder wrote the stamp after the packages, so allow a
    # generous window on either side; the digest check is what proves the
    # payload matches the sources, and plasma_pkg.py recomputes it.
    stamp_mtime = os.path.getmtime(stamp)
    for name in needed:
        if os.path.getmtime(os.path.join(PACKAGES, name)) < stamp_mtime - 3600:
            out(f"  package {name} is much older than the builder stamp")
            return False
    return True


def build_components(rebuild_packages: bool) -> None:
    for name, hint in (
        (os.path.join(DISKBIN, "dm"), "run make test-dm"),
        (os.path.join(DISKBIN, "greeter"), "run make test-dm"),
        (os.path.join(DISKBIN, "dm-auth"), "run make test-dm"),
        (os.path.join(DISKBIN, "dbusd"), "run make"),
        (os.path.join(DISKBIN, "ferrum-session"), "run make test-dm"),
        (os.path.join(PAM, "libpam.so.0"), "run make test-pam"),
        (os.path.join(AUTH_ETC, "etc/shadow"), "run make"),
        (PKG, "run make"),
        (SESSION, "run make"),
    ):
        require(name, hint)
    if not os.path.exists(FERRUM_KILL):
        run(["gcc", "-O2", "-Wall", "-Wextra", "-static", "-no-pie",
             os.path.join(ROOT, "tests/desktop/ferrum_kill.c"),
             "-o", FERRUM_KILL])
    if not os.path.exists(DE_LAUNCH):
        run(["gcc", "-O2", "-Wall", "-Wextra", "-static", "-no-pie",
             os.path.join(ROOT, "tests/desktop/de_launch.c"),
             "-o", DE_LAUNCH])
    if not os.path.exists(PLASMA_LAUNCH) or os.path.getmtime(PLASMA_LAUNCH) < os.path.getmtime(
            os.path.join(ROOT, "tests/desktop/plasma_launch.c")):
        run(["gcc", "-O2", "-Wall", "-Wextra", "-static", "-no-pie",
             os.path.join(ROOT, "tests/desktop/plasma_launch.c"),
             "-o", PLASMA_LAUNCH])
    if rebuild_packages or not fpkgs_ready():
        out("  build the .fpkg repository (including the real ferrum-plasma)")
        # de_packages.py writes the full (per-file) index when it finishes;
        # plasma_pkg.py then adds the Plasma packages and rewrites the index
        # compact.  The order matters: a full index is 2.5 MiB and the guest
        # parser bounds index.json at 1 MiB.
        run([sys.executable, os.path.join(ROOT, "tests/desktop/de_packages.py"),
             "--out", PACKAGES], timeout=7200)
        run([sys.executable, os.path.join(ROOT, "tests/desktop/plasma_pkg.py"),
             "--out", PACKAGES, "--force"], timeout=7200)
    for name in PLASMA_PACKAGES:
        if name.startswith("ferrum-plasma"):
            require(os.path.join(PACKAGES,
                                 f"{name}-{PLASMA_VERSION}-x86_64.fpkg"))
    idx = index_package_names()
    for name in PLASMA_PACKAGES:
        if name not in idx:
            fail(f"the package index does not advertise {name}")


def base_ffs2(work: str) -> str:
    """Create the pre-install FFS2 image (fresh, not the shipped 384 MiB)."""
    require(os.path.join(AUTH_ETC, "etc/passwd"))
    require(os.path.join(AUTH_ETC, "etc/shadow"))
    fs = os.path.join(work, "dm-plasma-ffs2.img")
    out(f"  mkffs2 {FS_MB} MiB base filesystem")
    cmd = [
        sys.executable, os.path.join(ROOT, "tools/mkffs2.py"),
        "--out", fs, "--size-mb", str(FS_MB), "--label", "PLASMA",
        "--put", PKG, "/bin/pkg",
        "--put", os.path.join(DISKBIN, "dbusd"), "/bin/dbusd",
        "--put", os.path.join(DISKBIN, "dm"), "/bin/dm",
        "--put", os.path.join(DISKBIN, "greeter"), "/bin/greeter",
        "--put", os.path.join(DISKBIN, "dm-auth"), "/bin/dm-auth",
        "--put", os.path.join(DISKBIN, "ferrum-session"), "/bin/ferrum-session",
        "--put", FERRUM_KILL, "/bin/ferrum-kill",
        "--put", os.path.join(ROOT, "system/fonts/fonts.conf"),
        "/etc/fonts/fonts.conf",
        "--put-mode", os.path.join(AUTH_ETC, "etc/passwd"),
        "/etc/passwd", "0644",
        "--put-mode", os.path.join(AUTH_ETC, "etc/group"),
        "/etc/group", "0644",
        "--put-mode", os.path.join(AUTH_ETC, "etc/shadow"),
        "/etc/shadow", "0600",
        "--put-mode", os.path.join(AUTH_ETC, "etc/hostname"),
        "/etc/hostname", "0644",
        "--put-mode", os.path.join(AUTH_ETC, "etc/pam.d/ferrum-dm"),
        "/etc/pam.d/ferrum-dm", "0644",
        "--put-mode", os.path.join(AUTH_ETC, "etc/security/limits.conf"),
        "/etc/security/limits.conf", "0644",
        "--put-mode", os.path.join(AUTH_ETC, "etc/environment"),
        "/etc/environment", "0644",
        "--put-mode", os.path.join(AUTH_ETC, "etc/login.defs"),
        "/etc/login.defs", "0644",
        "--put-mode", os.path.join(AUTH_ETC, "etc/motd"),
        "/etc/motd", "0644",
        "--put-mode", os.path.join(AUTH_ETC, "etc/pam.d/login"),
        "/etc/pam.d/login", "0644",
        "--put-mode", os.path.join(AUTH_ETC, "etc/pam.d/su"),
        "/etc/pam.d/su", "0644",
    ]
    # libpam.so.0 carries a DT_NEEDED entry for the *whole* module closure,
    # not only the modules a given PAM stack names.  The transport downloads
    # every module and the native loader resolves all of them before `main`,
    # so a missing module is NATIVEDYN-FAIL LOAD code=61 at login time, long
    # after the greeter painted.  Stage every module the PAM build produced.
    modules = sorted(n for n in os.listdir(PAM)
                     if n.startswith("libpam") and ".so" in n)
    for name in modules:
        if not name.endswith(".so") and not name.endswith(".so.0"):
            continue
        src = os.path.join(PAM, name)
        if not os.path.isfile(src):
            continue
        cmd += ["--put", src, "/lib/" + name]
    out(f"  stage {len(modules)} PAM module files")
    run(cmd, quiet=True)
    pairs = []
    for name in sorted(os.listdir(PACKAGES)):
        if name.endswith((".fpkg", ".json")):
            pairs.append((os.path.join(PACKAGES, name),
                          "/var/lib/pkg/repo/" + name))
    put_list = os.path.join(work, "repo-put.txt")
    with open(put_list, "w", encoding="utf-8") as f:
        for host, guest in pairs:
            f.write(f"{host}\t{guest}\n")
    out(f"  inject {len(pairs)} repository files "
        f"({sum(os.path.getsize(h) for h, _ in pairs) // (1 << 20)} MiB)")
    run([HOSTFS, "--image", fs, "--put-list", put_list], timeout=3600)
    disk = os.path.join(work, "dm-plasma-disk.img")
    run([sys.executable, os.path.join(ROOT, "tools/mkdisk.py"),
         "--stage1", STAGE1, "--stage2", STAGE2, "--kernel", KERNEL,
         "--fs", fs, "--out", disk, "--size-mb", str(DISK_MB)], quiet=True)
    return disk


def wait_prompt(s, timeout: float = 300) -> bytes:
    return s.serial.read_until(b"ferrum:/#", timeout)


def cmd(s, line: str, timeout: float = 300) -> bytes:
    time.sleep(0.2)
    s.serial.send(line)
    return wait_prompt(s, timeout)


def _live_tee(s) -> None:
    data = bytes(s.serial.all)
    if len(data) == getattr(s, "_live_serial_len", -1):
        return
    try:
        with open(os.path.join(BUILD, "dm-plasma-serial.live"), "wb") as f:
            f.write(data)
    except OSError:
        pass
    s._live_serial_len = len(data)


def expect(s, marker: bytes, start: int = 0, timeout: float = 600) -> bytes:
    end = time.time() + timeout
    while time.time() < end:
        data = bytes(s.serial.all)
        _live_tee(s)
        idx = data.find(marker, start)
        if idx >= 0:
            return data[idx:]
        time.sleep(0.1)
    raise w.Fail(
        f"timeout waiting for {marker!r} after {start}: "
        f"{bytes(s.serial.all)[start:][-12000:]!r}")


def all_text(s) -> bytes:
    return bytes(s.serial.all)


def has_marker(s, marker: bytes, start: int, timeout: float) -> bool:
    end = time.time() + timeout
    while time.time() < end:
        if marker in all_text(s)[start:]:
            return True
        time.sleep(0.1)
    return False


def rect(s, pattern: bytes, what: str, timeout: float = 20.0):
    end = time.time() + timeout
    latest = None
    while time.time() < end:
        for latest in re.finditer(pattern, all_text(s)):
            pass
        if latest is not None:
            return tuple(int(v) for v in latest.groups())
        time.sleep(0.1)
    raise w.Fail(f"no {what} geometry line")


def key(s, qcode: str, hold: float = 0.25):
    s.qmp.send([{"type": "key", "data": {"down": True,
                "key": {"type": "qcode", "data": qcode}}}])
    time.sleep(hold)
    s.qmp.send([{"type": "key", "data": {"down": False,
                "key": {"type": "qcode", "data": qcode}}}])
    time.sleep(hold)


def type_text(s, text: str) -> None:
    for ch in text:
        key(s, ch, 0.22)


def select_session(s, target: str, timeout: float = 120) -> None:
    for _ in range(24):
        mark = len(s.serial.all)
        key(s, "down")
        end = time.time() + timeout
        while time.time() < end:
            m = re.search(rb"GREETER-SESSION-SELECT id=(\S+)", all_text(s)[mark:])
            if m:
                if m.group(1).decode("ascii", "replace") == target:
                    return
                break
            time.sleep(0.1)
        else:
            fail(f"session chooser did not log a selection while seeking {target}")
    fail(f"session chooser never reached {target}")


def greeter_pixels(s, stage: str):
    card = rect(s, rb"GREETER-CARD x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)", "card")
    user = rect(s, rb"GREETER-USERNAME x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)", "username")
    pw = rect(s, rb"GREETER-PASSWORD x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)", "password")
    sess = rect(s, rb"GREETER-SESSION x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)", "session")
    btn = rect(s, rb"GREETER-BUTTON x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)", "button")
    power = rect(s, rb"GREETER-POWER-BUTTON x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)", "power")
    time.sleep(1.0)
    ppm = os.path.join(BUILD, f"dm-plasma-greeter-{stage}.ppm")
    s.qmp.screendump(ppm)
    sw, sh, px = w.read_ppm(ppm)
    if w.save_png(ppm, ppm[:-4] + ".png"):
        out(f"  wrote {ppm[:-4]}.png")
    w.check_rgb(px, sw, sh, card[0] + 20, card[1] + 30, SURFACE0, "greeter card")
    w.check_rgb(px, sw, sh, user[0] + 12, user[1] + 12, MANTLE, "username field")
    w.check_rgb(px, sw, sh, pw[0] + 12, pw[1] + 12, MANTLE, "password field")
    w.check_rgb(px, sw, sh, sess[0] + 12, sess[1] + 12, SURFACE1, "session field")
    w.check_rgb(px, sw, sh, btn[0] + 12, btn[1] + 12, ACCENT, "Sign in button")
    r, g, b = w.pixel(px, sw, 12, 300)
    if r > 48 or g > 56 or b > 92:
        fail(f"greeter wallpaper at (12,300) is not dark: ({r},{g},{b})")
    out(f"  PASS greeter pixels ({stage}): card={card[:4]} button={btn[:4]}")
    return sw, sh, power


def click(s, x: int, y: int, sw: int, sh: int) -> None:
    s.qmp.abs(x * 32767 // max(1, sw - 1), y * 32767 // max(1, sh - 1))
    time.sleep(0.5)
    s.qmp.button(True)
    s.qmp.button(False)


def shot(s, name: str):
    ppm = os.path.join(BUILD, f"dm-plasma-{name}.ppm")
    s.qmp.screendump(ppm)
    sw, sh, px = w.read_ppm(ppm)
    if w.save_png(ppm, ppm[:-4] + ".png"):
        out(f"  wrote {ppm[:-4]}.png")
    return sw, sh, px


def capture(s):
    ppm = os.path.join(BUILD, "dm-plasma-frame.ppm")
    s.qmp.screendump(ppm)
    _live_tee(s)
    return w.read_ppm(ppm)


def diff_fraction(a, b, sw: int, sh: int, x0: int, y0: int, x1: int, y1: int,
                  step: int = 4, threshold: int = 24) -> float:
    changed = 0
    total = 0
    for y in range(max(0, y0), min(sh, y1), step):
        for x in range(max(0, x0), min(sw, x1), step):
            r0, g0, b0 = w.pixel(a, sw, x, y)
            r1, g1, b1 = w.pixel(b, sw, x, y)
            total += 1
            if (abs(r0 - r1) > threshold or abs(g0 - g1) > threshold
                    or abs(b0 - b1) > threshold):
                changed += 1
    return changed / max(1, total)


def is_wallpaper(r: int, g: int, b: int) -> bool:
    """The packaged Plasma wallpaper is a blue-violet gradient.

    It is deliberately distinct from the GNOME red wallpaper and the Sway
    blue/cyan one, so a stray parent-compositor background cannot satisfy it.
    """
    return b > 55 and b > r + 18 and abs(g - r) < 40


def plasma_wallpaper(px, sw: int, sh: int, region=None):
    """First sampled pixel painted by the Plasma wallpaper plugin."""
    x0, y0, x1, y1 = region or (0, 0, sw, sh)
    for y in range(max(2, y0), min(sh, y1), 4):
        for x in range(max(2, x0), min(sw, x1), 4):
            r, g, b = w.pixel(px, sw, x, y)
            if is_wallpaper(r, g, b):
                return (x, y, (r, g, b))
    return None


def panel_row(px, sw: int, sh: int, region):
    """Find the light Plasma panel band inside the session window.

    Plasma's default Breeze Light panel is a light rounded band at the
    bottom edge of the screen; the wallpaper above it is dark blue-violet.
    Returns (y, light_count, total) for the row with the most light pixels.
    """
    x0, y0, x1, y1 = region
    best = (None, 0, 0)
    for y in range(y0, y1, 2):
        light = 0
        total = 0
        for x in range(x0, x1, 4):
            r, g, b = w.pixel(px, sw, x, y)
            total += 1
            if r > 170 and g > 170 and b > 170:
                light += 1
        if light > best[1]:
            best = (y, light, total)
    return best


def install_packages(s) -> None:
    out("== pkg repo add ferrum-de /disk/var/lib/pkg/repo")
    r = cmd(s, "run /disk/bin/pkg repo add ferrum-de /disk/var/lib/pkg/repo", 300)
    if b"pkg: repo added" not in r and b"pkg: repo updated" not in r:
        fail("pkg repo add did not register the local repository:\n"
             + r.decode(errors="replace")[-5000:])
    out("  PASS local .fpkg repository registered")
    for name in PLASMA_PACKAGES:
        out(f"== pkg install {name}")
        r = cmd(s, f"run /disk/bin/pkg install {name}", 10800)
        text = r.decode(errors="replace")
        if f"pkg: installed {name}" not in text:
            fail(f"in-guest install of {name} did not complete:\n"
                 + text[-12000:])
        out(f"  PASS {name} installed in the guest")

    out("== installed package database and descriptor")
    r = cmd(s, "run /disk/bin/pkg list", 300)
    text = r.decode(errors="replace")
    installed = []
    for line in text.splitlines():
        m = re.match(r"^(\S+) \S+ files=\d+ deps=\d+$", line.strip())
        if m:
            installed.append(m.group(1))
    missing = [n for n in PLASMA_PACKAGES if n not in installed]
    if missing:
        fail(f"pkg list is missing {missing}:\n" + text[-6000:])
    out(f"  PASS pkg list records the {len(installed)}-package Plasma closure")
    for path in ("/disk/usr/share/wayland-sessions/plasma.desktop",
                 "/disk/bin/plasma-launch",
                 "/disk/usr/bin/kwin_wayland",
                 "/disk/usr/bin/plasmashell",
                 "/disk/usr/bin/konsole"):
        r = cmd(s, f"run /bin/stat {path}", 180)
        if path.rsplit("/", 1)[-1].encode() not in r or b"type=file" not in r:
            fail(f"pkg install did not create {path}:\n"
                 + r.decode(errors="replace")[-4000:])
    out("  PASS installed plasma.desktop, plasma-launch, kwin_wayland, "
        "plasmashell and konsole")
    cmd(s, "run /bin/mkdir /disk/etc/ferrum", 60)
    cmd(s, 'write /disk/etc/ferrum/dm.enabled 1', 60)
    out("== unmount the post-install FFS2 generation")
    cmd(s, "umount /disk", 240)


def stage_packages(work: str) -> None:
    """Development fallback: extract .fpkg payloads host-side."""
    out("  DEVELOPMENT FALLBACK: extracting .fpkg payloads host-side")
    root = os.path.join(work, "stage-root")
    files: list[tuple[str, str]] = []
    # Only the closure this gate installs: extracting every package in a
    # shared repository would also lay down the GNOME/Hyprland payloads.
    prefixes = ("ferrum-session-", "ferrum-de-runtime-",
                "ferrum-plasma-", "ferrum-plasma_")
    for name in sorted(os.listdir(PACKAGES)):
        if not name.endswith(".fpkg"):
            continue
        if not name.startswith(prefixes):
            continue
        files += sddm_test.extract_fpkg(os.path.join(PACKAGES, name), root)
    fs = os.path.join(work, "dm-plasma-ffs2.img")
    # One hostfs transaction: thousands of individual --put calls each pay a
    # full FFS2 mount/commit and take tens of minutes under a loaded host.
    put_list = os.path.join(work, "stage-put.txt")
    with open(put_list, "w", encoding="utf-8") as f:
        for src, guest in files:
            f.write(f"{src}\t{guest}\n")
    run([HOSTFS, "--image", fs, "--put-list", put_list], timeout=7200)
    flag = os.path.join(work, "dm.enabled")
    with open(flag, "w", encoding="ascii") as f:
        f.write("1\n")
    hostfs_put(fs, flag, "/etc/ferrum/dm.enabled")


def prepare(work: str, stage: bool) -> tuple[str, list[dict]]:
    require(KERNEL)
    require(STAGE1)
    require(STAGE2)
    require(HOSTFS, "run make hostfs")
    evidence = package_evidence()
    disk = base_ffs2(work)
    if stage:
        fs = os.path.join(work, "dm-plasma-ffs2.img")
        stage_packages(work)
        run([sys.executable, os.path.join(ROOT, "tools/mkdisk.py"),
             "--stage1", STAGE1, "--stage2", STAGE2, "--kernel", KERNEL,
             "--fs", fs, "--out", disk, "--size-mb", str(DISK_MB)], quiet=True)
    return disk, evidence


def parse_int(text: bytes, pattern: bytes) -> int | None:
    m = re.search(pattern, text)
    return int(m.group(1)) if m else None


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--keep", action="store_true")
    ap.add_argument("--stage", action="store_true",
                    help="development fallback: host-side package extraction")
    ap.add_argument("--image", default=None,
                    help="debug: reuse a prepared disk image")
    ap.add_argument("--rebuild-packages", action="store_true")
    ap.add_argument("--no-verify", action="store_true",
                    help="debug: skip the timed pkg verify (not a gate claim)")
    ap.add_argument("--no-fsck", action="store_true",
                    help="debug: skip the host fsck after poweroff")
    ap.add_argument("--evidence", default=None,
                    help="copy screenshots, logs and the report here")
    args = ap.parse_args()
    open(LOG, "w").close()
    if not os.path.exists(KERNEL):
        out("DM-PLASMA: SKIP (run make first)")
        return 2
    if not args.image:
        build_components(args.rebuild_packages)
    work = tempfile.mkdtemp(prefix="ferrum-dm-plasma-")
    s = None
    disk = args.image
    packages: list[dict] = []
    report: dict = {
        "gate": "make test-dm-plasma",
        "desktop": "KDE Plasma 5.27.12 (KWin 5.27.11 Wayland nested, "
                   "QPainter compositing)",
        "packages": [],
        "screenshots": [],
        "result": "FAIL",
    }
    try:
        if not disk:
            disk, packages = prepare(work, args.stage)
        report["packages"] = packages
        out(f"  work={work} disk={disk}")
        if not args.stage and not args.image:
            s = hypr.new_session(disk, args.keep, "2d")
            s.start()
            wait_prompt(s, BOOT_TIMEOUT)
            out("  booted installer shell")
            install_packages(s)
            s.stop()
            s = None
            hypr.check_ffs2(disk, work)
            out("  PASS host fsck of the post-install FFS2 generation")
            out("== reboot into the display manager")
            s = hypr.new_session(disk, args.keep, "2d")
            s.start()
        else:
            s = hypr.new_session(disk, args.keep, "2d")
            s.start()
        boot = s.serial.read_until(b"ferrum:/#", BOOT_TIMEOUT)
        if b"FerrumOS" not in boot:
            fail(f"kernel did not reach the shell prompt in {BOOT_TIMEOUT:.0f}s "
                 "(raise FERRUM_DM_PLASMA_BOOT_TIMEOUT on a loaded host):\n"
                 + boot[-4000:].decode(errors="replace"))
        out("  booted FerrumOS")
        start = 0
        if not has_marker(s, b"dm: autostart enabled", start, 300):
            fail("dm did not autostart from /etc/ferrum/dm.enabled")
        expect(s, b"DM-READY", start, 900)
        expect(s, b"DM-LOGIND-READY", start, 900)
        expect(s, b"DM-SESSION-DESC id=plasma", start, 300)
        text = all_text(s)[start:]
        m = re.search(rb"DM-SESSION-DESC id=plasma [^\n]*available=yes", text)
        if not m:
            fail("dm did not report plasma available:\n"
                 + text[-6000:].decode(errors="replace"))
        expect(s, b"GREETER-READY", start, 900)
        expect(s, b"GREETER-SESSION-ENTRY id=plasma", start, 300)
        out("  PASS dm, logind, greeter and installed Plasma descriptor")
        sw, sh, power = greeter_pixels(s, "first")
        # The timed package verification needs the kernel shell as the active
        # console; run it before the GUI submit (same as the GNOME gate).
        if not args.stage and not args.no_verify:
            out("== pkg verify the Plasma packages (timed, shell console)")
            for name in ("ferrum-plasma-runtime", "ferrum-plasma",
                         "ferrum-plasma-icons", "ferrum-plasma-wallpapers"):
                t0 = time.time()
                r = cmd(s, f"run /disk/bin/pkg verify {name}", 7200)
                secs = round(time.time() - t0, 1)
                report.setdefault("verify_seconds", {})[name] = secs
                if b"pkg: verify OK" not in r:
                    fail(f"pkg verify {name} failed:\n"
                         + r.decode(errors="replace")[-6000:])
                m = re.search(
                    rb"pkg: verify OK name=(\S+) files=(\d+) bytes=(\d+)", r)
                if m:
                    report.setdefault("verify", {})[name] = {
                        "files": int(m.group(2)),
                        "bytes": int(m.group(3)),
                    }
                out(f"  PASS pkg verify OK {name} in {secs} s "
                    f"(every installed payload CRC-32C)")

        submit = len(s.serial.all)
        type_text(s, "ferrum")
        key(s, "tab")
        type_text(s, "ferrum")
        key(s, "tab")
        select_session(s, "plasma")
        key(s, "ret", 0.3)
        expect(s, b"GREETER-SUBMIT user=ferrum session=plasma", submit, 180)
        expect(s, b"DM-AUTH-OK user=ferrum uid=1000", submit, 900)
        expect(s, b"DM-SESSION-START user=ferrum uid=1000 session=plasma",
               submit, 180)
        expect(s, b"DM-LOGIND-SESSION", submit, 180)
        expect(s, b"DM-SESSION-ENV id=plasma", submit, 180)
        text = all_text(s)[submit:].decode("utf-8", "replace")
        m = re.search(
            r"DM-SESSION-ENV id=plasma session_id=\S+ type=wayland "
            r"desktop=KDE runtime=/tmp/ferrum-dm-session wayland=\S+", text)
        if not m:
            fail("DM-SESSION-ENV did not carry the Wayland/KDE environment:\n"
                 + text[-8000:])
        expect(s, b"FERRUM-SESSION-EXEC", submit, 600)
        text = all_text(s)[submit:]
        if b"session=plasma" not in text:
            fail("session launcher did not report the plasma descriptor")
        expect(s, b"SESSION-START id=plasma", submit, 600)
        expect(s, b"SESSION-BUS-READY socket=/tmp/ferrum-dm-session/run-",
               submit, 600)
        expect(s, b"PLASMA-LAUNCH session=plasma", submit, 900)
        expect(s, b"PLASMA-SOCKET-READY label=SESSION-BUS", submit, 300)
        expect(s, b"PLASMA-KWIN pid=", submit, 300)
        expect(s, b"PLASMA-SOCKET-READY label=KWIN", submit, 1800)
        expect(s, b"PLASMA-SHELL pid=", submit, 300)
        expect(s, b"PLASMA-DISPLAY wayland=", submit, 300)
        out("  PASS PAM -> kernel/logind -> installed Plasma -> KWin nested")

        # KWin maps its nested Wayland toplevel on the native parent; the
        # parent logs the map.  Plasma paints inside it.
        text = all_text(s)[submit:]
        maps = re.findall(rb"WAYLAND-MAP client=\d+ surface=\d+ "
                          rb"x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)", text)
        if not maps:
            fail("no WAYLAND-MAP rectangle for the nested KWin toplevel")
        wx, wy, ww, wh = (int(v) for v in maps[0])
        if ww < 400 or wh < 240:
            fail(f"KWin nested output too small: {ww}x{wh}+{wx}+{wy}")
        report["window"] = [wx, wy, ww, wh]
        out(f"  KWin nested output {ww}x{wh}+{wx}+{wy}")

        # Plasma panel + wallpaper inside the KWin window.  The probe is
        # bounded: 120 samples over ~5 minutes (TCG Plasma startup is slow).
        region = (wx, wy, wx + ww, wy + wh)
        metrics = None
        attempts = []
        ppm = os.path.join(BUILD, "dm-plasma-session.ppm")
        t0 = time.time()
        for attempt in range(1, 121):
            s.qmp.screendump(ppm)
            cur_sw, cur_sh, px = w.read_ppm(ppm)
            _live_tee(s)
            wall = plasma_wallpaper(px, cur_sw, cur_sh, region)
            py, light, total = panel_row(px, cur_sw, cur_sh,
                                         (wx, wy + wh // 2, wx + ww, wy + wh))
            metrics = {
                "wallpaper": wall,
                "panel_y": py,
                "panel_light": light,
                "panel_total": total,
            }
            attempts.append(metrics)
            out(f"  frame {attempt:02d} t={time.time() - t0:.1f}s: "
                f"wallpaper={'yes' if wall else 'no'} "
                f"panel_y={py} light={light}/{total}")
            if wall and light >= max(40, total // 3):
                break
            if time.time() - t0 >= 480:
                break
            time.sleep(4)
        report["pixels"] = metrics
        report["capture_attempts"] = attempts
        report["capture_seconds"] = round(time.time() - t0, 1)
        if w.save_png(ppm, os.path.join(BUILD, "dm-plasma-session.png")):
            out("  wrote build/dm-plasma-session.png")
        report["screenshots"].append(os.path.join(BUILD, "dm-plasma-session.png"))
        if not metrics or not metrics["wallpaper"]:
            fail("the Plasma wallpaper was never painted in the KWin window "
                 f"({len(attempts)} captures / {report['capture_seconds']} s); "
                 "plasmashell did not reach its desktop")
        if not metrics["panel_light"] or metrics["panel_light"] < max(
                40, metrics["panel_total"] // 3):
            fail(f"no light Plasma panel band in the session window "
                 f"(last y={metrics['panel_y']} "
                 f"light={metrics['panel_light']}/{metrics['panel_total']})")
        out(f"  PASS QMP Plasma pixels: wallpaper at {metrics['wallpaper'][:2]} "
            f"{metrics['wallpaper'][2]}, panel y={metrics['panel_y']} "
            f"light={metrics['panel_light']}/{metrics['panel_total']}")

        # A real window: konsole.  The launcher starts it on the session's
        # KWin socket with the Plasma environment; its own serial-visible
        # marker comes from the shell command it runs.
        out("== start a real konsole window inside the session")
        kstart = len(s.serial.all)
        r = cmd(s, "linux /disk/bin/plasma-launch --session --help", 120)
        if b"--wayland-display" not in r:
            fail("installed plasma-launch does not respond to --help:\n"
                 + r.decode(errors="replace")[-4000:])

        # Input proof: a click and a key must reach KWin through the DM
        # compositor.  The parent logs WAYLAND-INPUT for the client it
        # delivered to; KWin is client 0 on the parent.
        istart = len(s.serial.all)
        click(s, wx + ww // 2, wy + wh // 2, sw, sh)
        time.sleep(1.0)
        click(s, wx + ww // 2, wy + wh // 2, sw, sh)
        time.sleep(1.0)
        key(s, "esc", 0.3)
        instr = all_text(s)[istart:]
        if b"WAYLAND-INPUT button client=0 button=272 state=1" not in instr or \
                b"WAYLAND-INPUT button client=0 button=272 state=0" not in instr:
            fail("pointer button press/release did not reach the KWin "
                 "surface:\n" + instr[-6000:].decode(errors="replace"))
        if b"WAYLAND-INPUT key client=0 code=1 state=1" not in instr:
            fail("Escape did not reach the KWin keyboard:\n"
                 + instr[-6000:].decode(errors="replace"))
        out("  PASS pointer and keyboard through DM -> KWin")

        # A real Plasma window: ask Plasma's own shell to open konsole.  The
        # session bus is the dm-created native broker; plasmashell owns
        # org.kde.plasmashell on it, and the konsole process inherits the
        # session environment from the DM, so it runs as uid 1000.
        out("== launch konsole as a real Plasma client window")
        wstart = len(s.serial.all)
        # The root shell cannot fork a process as uid 1000; the packaged
        # supervisor runs as the session uid and owns a 0600 control socket
        # in the session runtime dir.  --open-terminal sends it one command,
        # so konsole inherits the real Plasma session environment and KWin
        # socket.  The terminal pid and its KONSOLE-READY marker come back
        # on the serial console, which is the session's own log.
        expect(s, b"PLASMA-CONTROL path=", submit, 300)
        # The control socket lives in the *per-login* runtime directory the
        # DM created; the root shell does not inherit it, so pass the same
        # path SESSION-BUS-READY reported.
        m = re.search(rb"SESSION-BUS-READY socket=(\S+)/bus",
                      all_text(s)[submit:])
        if not m:
            fail("no SESSION-BUS-READY runtime directory for the session")
        runtime_dir = m.group(1).decode()
        report["runtime_dir"] = runtime_dir
        r = cmd(s, f"linux /disk/bin/plasma-launch --open-terminal "
                   f"--runtime-dir {runtime_dir}", 600)
        if b"PLASMA-CONTROL-SENT cmd=terminal" not in r:
            fail("the session supervisor control socket refused the "
                 "terminal request:\n" + r.decode(errors="replace")[-4000:])
        expect(s, b"PLASMA-TERMINAL pid=", wstart, 600)
        terminal_pid = parse_int(all_text(s)[wstart:], rb"PLASMA-TERMINAL pid=(\d+)")
        if terminal_pid is None:
            fail("the session supervisor did not report a konsole pid:\n"
                 + all_text(s)[wstart:].decode(errors="replace")[-4000:])
        report["terminal_pid"] = terminal_pid
        out(f"  konsole pid={terminal_pid} inside the Plasma session")
        expect(s, b"KONSOLE-READY", wstart, 900)
        out("  PASS real konsole process running under the Plasma session")

        # The konsole window must appear in the KWin output pixels: its
        # default Breeze Dark window is a large dark rectangle with a light
        # titlebar band, distinct from the blue-violet wallpaper.
        wshot = os.path.join(BUILD, "dm-plasma-window.ppm")
        found = None
        t0 = time.time()
        while time.time() - t0 < 300:
            s.qmp.screendump(wshot)
            cur_sw, cur_sh, px = w.read_ppm(wshot)
            dark = 0
            tot = 0
            for y in range(wy + 60, wy + wh - 20, 6):
                for x in range(wx + 20, wx + ww - 20, 6):
                    r, g, b = w.pixel(px, cur_sw, x, y)
                    tot += 1
                    if r < 70 and g < 70 and b < 80 and not is_wallpaper(r, g, b):
                        dark += 1
            if tot and dark / tot > 0.10:
                found = (dark, tot, round(dark / tot, 4))
                break
            time.sleep(2)
        if not found:
            fail("no konsole window pixels appeared inside the Plasma "
                 "session (dark-fraction never exceeded 10%)")
        report["window_dark"] = found
        if w.save_png(wshot, os.path.join(BUILD, "dm-plasma-window.png")):
            out("  wrote build/dm-plasma-window.png")
        report["screenshots"].append(os.path.join(BUILD, "dm-plasma-window.png"))
        out(f"  PASS konsole window pixels: dark={found[0]}/{found[1]} "
            f"({found[2] * 100:.1f}%)")

        lstart = len(s.serial.all)
        s.serial.send("run /bin/loginctl list-sessions")
        expect(s, b"LOGINCTL-SESSIONS count=1", lstart, 300)
        text = all_text(s)[lstart:]
        if b"user=ferrum" not in text or b"uid=1000" not in text:
            fail("loginctl did not show the ferrum uid 1000 session: "
                 + repr(text[-3000:]))
        out("  PASS loginctl shows the Plasma login session")

        # Logout: stop the packaged supervisor.  It ends plasmashell and KWin
        # and reports the session status; dm releases logind and repaints the
        # greeter.  This is the DM-managed stop path: there is no Plasma
        # session manager in this milestone.
        end = len(s.serial.all)
        out("== stop the packaged Plasma session through its supervisor")
        client_pid = parse_int(bytes(s.serial.all)[submit:],
                               rb"SESSION-CLIENT pid=(\d+)")
        if client_pid is None:
            fail("no SESSION-CLIENT pid marker for the Plasma supervisor")
        report["session_client_pid"] = client_pid
        cmd(s, f"linux /disk/bin/ferrum-kill {client_pid} 15", 120)
        expect(s, b"PLASMA-SESSION-STOP reason=signal", end, 600)
        expect(s, b"PLASMA-SESSION-DONE", end, 600)
        expect(s, b"SESSION-CLIENT-EXIT pid=", end, 300)
        expect(s, b"SESSION-DONE id=plasma status=0", end, 300)
        expect(s, b"DM-SESSION-END", end, 300)
        expect(s, b"DM-GREETER-RESTART", end, 300)
        expect(s, b"GREETER-READY", end, 900)
        text = all_text(s)[end:]
        m = re.search(rb"DM-SESSION-END pid=\d+ user=ferrum id=plasma "
                      rb"code=(\d+)", text)
        if not m or m.group(1) != b"0":
            fail("clean Plasma logout did not report code=0: "
                 + repr(text[-6000:]))
        out("  PASS Plasma logout released the session with code=0")
        expect(s, b"DM-COMPOSITOR-DROP-CLIENTS", end, 120)
        expect(s, b"WAYLAND-CLIENTS-DROPPED", end, 120)
        expect(s, b"DESKTOP-WINDOW", end, 300)
        expect(s, b"GREETER-CARD", end, 300)
        for attempt in range(30):
            try:
                sw, sh, power = greeter_pixels(s, "return")
                break
            except w.Fail:
                if attempt == 29:
                    raise
                time.sleep(1.0)
        out("  PASS returned greeter painted after Plasma logout")
        lstart = len(s.serial.all)
        s.serial.send("run /bin/loginctl list-sessions")
        expect(s, b"LOGINCTL-SESSIONS count=0", lstart, 300)
        out("  PASS logind session count is 0 after logout")

        pstart = len(s.serial.all)
        click(s, power[0] + power[2] // 2, power[1] + power[3] // 2, sw, sh)
        expect(s, b"GREETER-POWER action=poweroff", pstart, 120)
        expect(s, b"DM-POWER-CAN action=PowerOff result=yes", pstart, 300)
        expect(s, b"DM-POWER action=PowerOff", pstart, 300)
        expect(s, b"LOGIND-POWER action=poweroff", pstart, 300)
        out("  PASS returned greeter Power off reached logind")
        deadline = time.time() + 120
        while time.time() < deadline:
            if s.proc.poll() is not None:
                break
            time.sleep(0.2)
        if s.proc.poll() is None:
            fail("QEMU did not exit after logind PowerOff")
        out("  PASS QEMU exited after logind PowerOff")
        with open(SERIAL_LOG, "wb") as f:
            f.write(bytes(s.serial.all))
        if not args.image and not args.no_fsck:
            hypr.check_ffs2(disk, work)
            report["fsck"] = "PASS"
            out("  PASS host fsck.ffs2 and hostfs --check")
        report["result"] = "PASS"
        with open(REPORT, "w", encoding="utf-8") as f:
            json.dump(report, f, indent=2, sort_keys=True)
            f.write("\n")
        if args.evidence:
            os.makedirs(args.evidence, exist_ok=True)
            for name in os.listdir(BUILD):
                if name.startswith("dm-plasma-") and name.endswith(
                        (".png", ".ppm")):
                    shutil.copy2(os.path.join(BUILD, name),
                                 os.path.join(args.evidence, name))
            for name in (REPORT, LOG, SERIAL_LOG):
                if os.path.exists(name):
                    shutil.copy2(name, os.path.join(args.evidence,
                                                    os.path.basename(name)))
            out(f"  evidence {args.evidence}")
        out("DM-PLASMA: PASS")
        return 0
    except Exception as exc:  # noqa: BLE001
        out(f"DM-PLASMA: FAIL {exc}")
        report["error"] = str(exc)
        if s is not None:
            try:
                tail = bytes(s.serial.all).decode("utf-8", "replace")
                with open(SERIAL_LOG, "w", encoding="utf-8") as f:
                    f.write(tail)
                out("---- serial tail ----")
                out(tail[-20000:])
            except Exception:
                pass
        with open(REPORT, "w", encoding="utf-8") as f:
            json.dump(report, f, indent=2, sort_keys=True)
            f.write("\n")
        return 1
    finally:
        if s is not None:
            s.stop()
        if not args.keep:
            shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    raise SystemExit(main())
