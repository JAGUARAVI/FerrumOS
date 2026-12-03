#!/usr/bin/env python3
"""FerrumOS display-manager -> installed Sway/GTK gate.

This is the installable-session end-to-end proof for the Sway lane:

  1. build the real `ferrum-sway` .fpkg closure (real host Sway 1.9 /
     wlroots 0.17, the `swaybg` wallpaper client, the GTK session client,
     descriptor, config and the shared `ferrum-de-runtime-*` closure);
  2. install that package and its dependency closure into a fresh FFS2
     image with the guest `pkg` manager, verify the installed descriptor
     and package database, validate the post-install FFS2 generation and
     reboot;
  3. boot the display manager, type the account/password though QMP,
     select the installed `sway` descriptor, and prove PAM -> kernel
     session -> logind -> `ferrum-session` -> `/bin/session` -> Sway ->
     GTK3 with serial markers and QMP scanout pixels;
  4. drive real QMP pointer/keyboard through the parent wl_shm compositor,
     Sway and GTK (the `c` state toggle), check `loginctl`, then log out
     with the session client's `q` binding, require logind count 0 and a
     freshly mapped/painted greeter;
  5. press the returned greeter's Power off button and require logind's
     `PowerOff` action and a QEMU exit.

The Sway payload is fully installable: unlike the Hyprland lane it needs
no host-staged Mesa runtime (wlroots' nested backend uses the pixman
software renderer).  `--stage` is a development fallback that extracts the
same package payloads host-side; a passing `--stage` run is not an install
claim, the default run is.

Usage:
    tests/desktop/dm_sway_test.py [--keep] [--stage] [--image IMG]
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

import wayland_test as w  # noqa: E402
import de_hyprland_test as hypr  # noqa: E402
import sddm_test  # noqa: E402
import de_packages as de  # noqa: E402

FS_BASE = os.path.join(BUILD, "ffs2.img")
KERNEL = os.path.join(BUILD, "kernel.bin")
STAGE1 = os.path.join(BUILD, "stage1.bin")
STAGE2 = os.path.join(BUILD, "stage2.bin")
HOSTFS = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
PACKAGES = os.path.join(BUILD, "packages")
PKG = os.path.join(BUILD, "user", "pkg.elf")
SESSION = os.path.join(BUILD, "user", "session.elf")
NATIVE = os.path.join(BUILD, "diskbin", "wayland-native")
LAUNCH = os.path.join(BUILD, "de-launch")
CLIENT = os.path.join(BUILD, "de-session-client")
SWAY = "/usr/bin/sway"
SWAYBG = "/usr/bin/swaybg"
WALLPAPER = "/usr/share/backgrounds/sway/Sway_Wallpaper_Blue_1366x768.png"
LOG = os.path.join(BUILD, "dm-sway-test.log")
SHA_LOG = os.path.join(BUILD, "dm-sway-packages.json")

ACCENT = (0x8A, 0xA9, 0xFF)
SURFACE0 = (0x16, 0x1B, 0x28)
SURFACE1 = (0x1D, 0x23, 0x33)
MANTLE = (0x10, 0x14, 0x1F)

# GTK session client drawing area (state 0 and state 1).
GREEN = (46, 125, 51)
BLUE = (20, 102, 191)
RED = (204, 46, 46)
YELLOW = (230, 191, 25)
WHITE = (243, 243, 243)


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


def hostfs_put(image: str, src: str, dst: str) -> None:
    r = subprocess.run([HOSTFS, "--image", image, "--put", src, dst],
                       capture_output=True, text=True)
    if r.returncode != 0:
        raise w.Fail(f"hostfs put {src} -> {dst}: {r.stdout}{r.stderr}")


def sha256_file(path: str) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def package_evidence() -> list[dict]:
    """Record the real .fpkg sizes and SHA-256 values used by this run."""
    evidence = []
    for name in sorted(os.listdir(PACKAGES)):
        if not name.endswith(".fpkg"):
            continue
        path = os.path.join(PACKAGES, name)
        evidence.append({
            "name": name,
            "size": os.path.getsize(path),
            "sha256": sha256_file(path),
        })
    with open(SHA_LOG, "w", encoding="utf-8") as f:
        json.dump(evidence, f, indent=2, sort_keys=True)
        f.write("\n")
    for e in evidence:
        out(f"  package {e['name']}: {e['size']} bytes sha256={e['sha256']}")
    return evidence


def packages_ready() -> bool:
    if not os.path.exists(os.path.join(PACKAGES, "index.json")):
        return False
    required = [
        "ferrum-session-0.1.1-x86_64.fpkg",
        "ferrum-de-runtime-1-0.1.1-x86_64.fpkg",
        "ferrum-de-runtime-2-0.1.1-x86_64.fpkg",
        "ferrum-gtk-session-0.1.1-x86_64.fpkg",
        "ferrum-sway-0.1.1-x86_64.fpkg",
    ]
    if not all(os.path.exists(os.path.join(PACKAGES, n)) for n in required):
        return False
    meta = os.path.join(PACKAGES, "ferrum-sway-0.1.1-x86_64.meta.json")
    try:
        with open(meta, encoding="utf-8") as f:
            data = json.load(f)
    except (OSError, ValueError):
        return False
    files = {entry.get("path"): entry for entry in data.get("files", [])}
    required_files = {
        "bin/sway",
        "bin/swaybg",
        "bin/sway-session",
        "etc/sway/config",
        "usr/share/wayland-sessions/sway.desktop",
        "share/backgrounds/sway/" + os.path.basename(WALLPAPER),
        "share/licenses/swaybg/copyright",
        "share/licenses/sway-backgrounds/copyright",
    }
    if not required_files <= files.keys():
        return False
    runtime_files: set[str] = set()
    for i in (1, 2):
        meta = os.path.join(PACKAGES,
                            f"ferrum-de-runtime-{i}-0.1.1-x86_64.meta.json")
        try:
            with open(meta, encoding="utf-8") as f:
                data = json.load(f)
        except (OSError, ValueError):
            return False
        runtime_files |= {entry.get("path") for entry in data.get("files", [])}
    if "share/mime/mime.cache" not in runtime_files:
        return False
    # A package built from an older config/descriptor would install stale
    # files; compare the packaged copies with the sources before reusing the
    # closure.
    for rel, src in (
        ("etc/sway/config", os.path.join(ROOT, "system", "sway", "config")),
        ("usr/share/wayland-sessions/sway.desktop",
         os.path.join(ROOT, "system", "sessions", "wayland-sessions",
                      "sway.desktop")),
    ):
        try:
            with open(src, "rb") as f:
                want = hashlib.sha256(f.read()).hexdigest()
        except OSError:
            return False
        if files[rel].get("sha256") != want:
            return False
    return True


def build_components(rebuild_packages: bool = False) -> None:
    require(os.path.join(BUILD, "diskbin", "dm"), "run make test-dm")
    for name in ("greeter", "dm-auth", "ferrum-session", "dbusd"):
        require(os.path.join(BUILD, "diskbin", name), "run make test-dm")
    require(os.path.join(BUILD, "pam", "libpam.so.0"), "run make test-pam")
    require(SWAY, "install the host sway package (Ubuntu: sway)")
    require(SWAYBG, "install the host swaybg package")
    require(WALLPAPER, "install the host sway-backgrounds package")
    env = dict(os.environ)
    env["PATH"] = os.path.expanduser("~/.cargo/bin") + ":" + env.get("PATH", "")
    if not os.path.exists(NATIVE):
        out("  build native compositor")
        run([os.path.join(ROOT, "user/wayland/build.sh")], env=env)
    out("  build session launcher")
    run(["rustc", *hypr.RUST_FLAGS,
         os.path.join(ROOT, "user/programs/session.rs"), "-o", SESSION], env=env)
    if not os.path.exists(PKG):
        out("  build package manager")
        run(["rustc", *hypr.RUST_FLAGS,
             os.path.join(ROOT, "user/programs/pkg.rs"), "-o", PKG], env=env)
    if not os.path.exists(LAUNCH):
        run(["gcc", "-O2", "-Wall", "-Wextra", "-static", "-no-pie",
             os.path.join(ROOT, "tests/desktop/de_launch.c"), "-o", LAUNCH])
    if not os.path.exists(CLIENT):
        cflags = subprocess.run(["pkg-config", "--cflags", "gtk+-3.0"],
                                capture_output=True, text=True, check=True).stdout.split()
        libs = subprocess.run(["pkg-config", "--libs", "gtk+-3.0"],
                              capture_output=True, text=True, check=True).stdout.split()
        run(["gcc", "-O2", "-Wall", "-Wextra", *cflags,
             os.path.join(ROOT, "tests/desktop/de_session_client.c"),
             "-o", CLIENT, *libs])
    if rebuild_packages or not packages_ready():
        out("  build the ferrum-sway .fpkg repository")
        run([sys.executable, os.path.join(ROOT, "tests/desktop/de_packages.py"),
             "--out", PACKAGES])
    require(os.path.join(PACKAGES, "ferrum-sway-0.1.1-x86_64.fpkg"),
            "run tests/desktop/de_packages.py")


def prepare_ffs2(work: str, stage_packages: bool) -> tuple[str, list[dict]]:
    require(FS_BASE, "run make")
    require(KERNEL)
    require(STAGE1)
    require(STAGE2)
    require(HOSTFS, "run make hostfs")
    require(PKG)
    fs = os.path.join(work, "dm-sway-ffs2.img")
    run(["cp", "--sparse=always", FS_BASE, fs], quiet=True)

    diskbin = os.path.join(BUILD, "diskbin")
    pam = os.path.join(BUILD, "pam")
    for name in ("dm", "greeter", "dm-auth", "ferrum-session", "dbusd"):
        hostfs_put(fs, os.path.join(diskbin, name), "/bin/" + name)
    # Keep the whole DT_NEEDED closure of libpam.so.0; a subset fails in the
    # native loader before PAM is ever entered.
    for name in ("libpam.so.0", "libpam_unix.so", "libpam_permit.so",
                 "libpam_deny.so", "libpam_limits.so", "libpam_env.so",
                 "libpam_nologin.so", "libpam_systemd.so", "libpam_loginuid.so",
                 "libpam_securetty.so", "libpam_motd.so", "libpam_mail.so",
                 "libpam_umask.so", "libpam_faillock.so", "libpam_pwquality.so",
                 "libpam_keyinit.so", "libpam_gnome_keyring.so"):
        hostfs_put(fs, os.path.join(pam, name), "/lib/" + name)
    for src, dst in (
        (os.path.join(ROOT, "tests", "pam", "pam.d", "ferrum-dm"), "/etc/pam.d/ferrum-dm"),
        (os.path.join(ROOT, "tests", "pam", "limits.conf"), "/etc/security/limits.conf"),
        (os.path.join(ROOT, "tests", "pam", "environment"), "/etc/environment"),
        (PKG, "/bin/pkg"),
    ):
        hostfs_put(fs, src, dst)

    evidence = package_evidence()
    if stage_packages:
        out("  DEVELOPMENT FALLBACK: extracting .fpkg payloads host-side")
        root = os.path.join(work, "stage-root")
        files: list[tuple[str, str]] = []
        for name in sorted(os.listdir(PACKAGES)):
            if name.endswith(".fpkg"):
                files += sddm_test.extract_fpkg(os.path.join(PACKAGES, name), root)
        # sddm_test.extract_fpkg returns (host extracted path, /rel guest path).
        for src, guest in files:
            hostfs_put(fs, src, guest)
        flag = os.path.join(work, "dm.enabled")
        with open(flag, "w", encoding="ascii") as f:
            f.write("1\n")
        hostfs_put(fs, flag, "/etc/ferrum/dm.enabled")
    else:
        out("  stage the local .fpkg repository for the guest pkg transaction")
        # Stage only the Sway dependency closure; see the same ENOSPC fix in
        # dm_hyprland_test.py.  build/packages also holds the 244 MiB GNOME
        # package, which does not fit in the 384 MiB DM image alongside the
        # Sway/GTK runtime.
        repo = os.path.join(work, "pkgrepo")
        de.stage_package_closure(repo, [
            "ferrum-session",
            "ferrum-de-runtime-1",
            "ferrum-de-runtime-2",
            "ferrum-gtk-session",
            "ferrum-sway",
        ])
        for name in sorted(os.listdir(repo)):
            if name.endswith((".fpkg", ".json")):
                hostfs_put(fs, os.path.join(repo, name),
                           "/var/lib/pkg/repo/" + name)
    disk = os.path.join(work, "dm-sway-disk.img")
    run([sys.executable, os.path.join(ROOT, "tools/mkdisk.py"),
         "--stage1", STAGE1, "--stage2", STAGE2, "--kernel", KERNEL,
         "--fs", fs, "--out", disk], quiet=True)
    return disk, evidence


def wait_prompt(s, timeout: float = 300) -> bytes:
    return s.serial.read_until(b"ferrum:/#", timeout)


def cmd(s, line: str, timeout: float = 300) -> bytes:
    s.serial.send(line)
    return wait_prompt(s, timeout)


def expect(s, marker: bytes, start: int = 0, timeout: float = 600) -> bytes:
    end = time.time() + timeout
    while time.time() < end:
        data = bytes(s.serial.all)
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


def shot(s, name: str):
    ppm = os.path.join(BUILD, f"dm-sway-{name}.ppm")
    s.qmp.screendump(ppm)
    sw, sh, px = w.read_ppm(ppm)
    if w.save_png(ppm, ppm[:-4] + ".png"):
        out(f"  wrote {ppm[:-4]}.png")
    return sw, sh, px


def check(px, sw, sh, x, y, color, label, tol=16):
    w.check_rgb(px, sw, sh, x, y, color, label)


def check_dark(px, sw, sh, x, y, label):
    r, g, b = w.pixel(px, sw, x, y)
    if r > 48 or g > 56 or b > 92:
        fail(f"{label} at ({x},{y}) is not a dark wallpaper pixel: ({r},{g},{b})")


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
    """Cycle the greeter's real session chooser until it reports `target`."""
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
    sw, sh, px = shot(s, f"greeter-{stage}")
    check(px, sw, sh, card[0] + 20, card[1] + 30, SURFACE0, "greeter card")
    check(px, sw, sh, user[0] + 12, user[1] + 12, MANTLE, "username field")
    check(px, sw, sh, pw[0] + 12, pw[1] + 12, MANTLE, "password field")
    check(px, sw, sh, sess[0] + 12, sess[1] + 12, SURFACE1, "session field")
    check(px, sw, sh, btn[0] + 12, btn[1] + 12, ACCENT, "Sign in button")
    check_dark(px, sw, sh, 12, 300, "greeter wallpaper")
    out(f"  PASS greeter pixels ({stage}): card={card[:4]} button={btn[:4]}")
    return sw, sh, power


def click(s, x: int, y: int, sw: int, sh: int) -> None:
    s.qmp.abs(x * 32767 // max(1, sw - 1), y * 32767 // max(1, sh - 1))
    time.sleep(0.5)
    s.qmp.button(True)
    s.qmp.button(False)


def find_colour(px, width: int, height: int, want, tol: int = 20, step: int = 8):
    hits = []
    for y in range(step, height - step, step):
        for x in range(step, width - step, step):
            if w.pixel(px, width, x, y) == want:
                hits.append((x, y))
                if len(hits) >= 64:
                    return hits
    # Fuzzy fallback for compositor scaling/rounding.
    for y in range(step, height - step, step):
        for x in range(step, width - step, step):
            r, g, b = w.pixel(px, width, x, y)
            if (abs(r - want[0]) <= tol and abs(g - want[1]) <= tol
                    and abs(b - want[2]) <= tol):
                hits.append((x, y))
                if len(hits) >= 64:
                    return hits
    return hits


def is_wallpaper(r: int, g: int, b: int) -> bool:
    """True for the swaybg blue/cyan gradient (not GTK blue or white)."""
    return b > 180 and r > 70 and b - g >= 5 and g - r >= 50


def sway_output_rect(s):
    """Last parent-side wl_surface map, i.e. Sway's nested output."""
    latest = None
    for m in re.finditer(
            rb"WAYLAND-MAP client=0 surface=\d+ x=(-?\d+) y=(-?\d+) "
            rb"w=(\d+) h=(\d+)", all_text(s)):
        latest = tuple(int(v) for v in m.groups())
    return latest


def wallpaper_at(s, px, sw: int, sh: int):
    """Return a gap pixel painted by swaybg's Sway wallpaper, if any.

    The shipped Sway config sets an 8 px outer gap, so the layer-shell
    background is visible around the tiled GTK window.  The real
    Sway_Wallpaper_Blue image is a blue/cyan gradient; GTK's blue
    quadrant has r=20 and its white band has g==r, so the wall paper
    predicate is unambiguous.
    """
    rect = sway_output_rect(s)
    if rect is not None:
        rx, ry, rw, rh = rect
        for gx, gy in ((rx + 4, ry + 4), (rx + rw - 5, ry + 4),
                       (rx + 4, ry + rh - 5), (rx + rw // 2, ry + 4),
                       (rx + 4, ry + rh // 2)):
            if 0 <= gx < sw and 0 <= gy < sh:
                r, g, b = w.pixel(px, sw, gx, gy)
                if is_wallpaper(r, g, b):
                    return (gx, gy, (r, g, b))
    for y in range(2, sh, 4):
        for x in range(2, sw, 4):
            r, g, b = w.pixel(px, sw, x, y)
            if is_wallpaper(r, g, b):
                return (x, y, (r, g, b))
    return None


def install_packages(s) -> None:
    out("== remove base-image files the repo packages will own")
    # mkffs2 stages the stock session/compositor and descriptors without a
    # package-database entry.  pkg refuses untracked files, so clear exactly
    # the paths ferrum-session/ferrum-gtk-session/ferrum-sway own.
    for path in ("/disk/bin/wayland-native", "/disk/bin/session",
                 "/disk/bin/de-launch", "/disk/bin/de-session-client",
                 "/disk/usr/share/wayland-sessions/ferrum.desktop",
                 "/disk/usr/share/wayland-sessions/ferrum-gtk.desktop",
                 "/disk/usr/share/wayland-sessions/sway.desktop"):
        cmd(s, f"run /bin/rm -f {path}", 60)
    out("== pkg repo add ferrum-de /disk/var/lib/pkg/repo")
    r = cmd(s, "run /disk/bin/pkg repo add ferrum-de /disk/var/lib/pkg/repo", 300)
    if b"pkg: repo added" not in r and b"pkg: repo updated" not in r:
        fail("pkg repo add did not register the local repository:\n"
             + r.decode(errors="replace")[-5000:])
    out("  PASS local .fpkg repository registered")
    # The runtime closure is ~2,700 writes and FFS2 commits each one.  Install
    # each package as its own real transaction; the resolver still sees the
    # declared dependencies, and ferrum-sway then resolves alone.
    plan = ["ferrum-session", "ferrum-de-runtime-1", "ferrum-de-runtime-2",
            "ferrum-gtk-session", "ferrum-sway"]
    for name in plan:
        out(f"== pkg install {name}")
        r = cmd(s, f"run /disk/bin/pkg install {name}", 5400)
        text = r.decode(errors="replace")
        if f"pkg: installed {name}" not in text:
            fail(f"in-guest install of {name} did not complete:\n"
                 + text[-12000:])
    out("  PASS ferrum-sway and its dependencies installed in the guest")
    out("== installed Sway/swaybg versions")
    # Both are dynamic Linux-ABI binaries, so use the kernel monitor's
    # `linux-dyn` path (which loads /disk/lib64/ld-linux-x86-64.so.2 and the
    # installed runtime); plain `run` is the native spawn and returns ENOEXEC.
    r = cmd(s, "linux-dyn /disk/bin/sway --version", 180)
    if b"sway version 1.9" not in r:
        fail("the installed sway binary is not version 1.9:\n"
             + r.decode(errors="replace")[-4000:])
    r = cmd(s, "linux-dyn /disk/bin/swaybg --version", 180)
    if b"swaybg version 1.2.0" not in r:
        fail("the installed swaybg binary is not version 1.2.0:\n"
             + r.decode(errors="replace")[-4000:])
    out("  PASS installed sway 1.9 and swaybg 1.2.0")
    out("== installed package database and descriptor")
    r = cmd(s, "run /disk/bin/pkg list", 120)
    text = r.decode(errors="replace")
    installed = []
    for line in text.splitlines():
        m = re.match(r"^(\S+) \S+ files=\d+ deps=\d+$", line.strip())
        if m:
            installed.append(m.group(1))
    if sorted(installed) != sorted(plan):
        fail("the image does not contain exactly the Sway package closure; "
             f"installed={sorted(installed)} want={sorted(plan)}:\n"
             + text[-4000:])
    out("  PASS pkg database is exactly the five-package Sway closure")
    # FFS2 readdir may not expose a name created by the package transaction
    # until the volume is remounted.  Check the inode by path here and leave
    # the directory-listing proof for the reboot, where the DM rescans
    # /disk/usr/share/wayland-sessions and the greeter lists the entry.
    r = cmd(s, "run /bin/stat /disk/usr/share/wayland-sessions/sway.desktop", 120)
    if b"sway.desktop" not in r or b"type=file" not in r:
        fail("pkg install did not create the sway descriptor:\n"
             + r.decode(errors="replace")[-4000:])
    out("  PASS pkg installed the sway descriptor (listing checked after reboot)")
    r = cmd(s, "run /bin/stat /disk/bin/sway-session", 120)
    if b"sway-session" not in r or b"type=file" not in r:
        fail("pkg install did not create sway-session:\n"
             + r.decode(errors="replace")[-4000:])
    out("  PASS pkg installed the sway-session helper")
    # FFS2 readdir does not necessarily expose a name created by the package
    # transaction until the volume is remounted; the reboot below is the
    # authoritative installed-descriptor proof, because the display manager
    # rescans /disk/usr/share/wayland-sessions and the greeter lists the entry.
    cmd(s, "run /bin/mkdir /disk/etc/ferrum", 60)
    cmd(s, 'write /disk/etc/ferrum/dm.enabled 1', 60)
    out("== unmount the post-install FFS2 generation")
    cmd(s, "umount /disk", 180)


def write_evidence(disk: str, packages: list[dict], qmp: dict) -> None:
    pngs = {}
    for name in ("dm-sway-greeter-first.png", "dm-sway-session.png",
                 "dm-sway-toggled.png", "dm-sway-greeter-return.png"):
        path = os.path.join(BUILD, name)
        if os.path.exists(path):
            pngs[name] = {"size": os.path.getsize(path),
                          "sha256": sha256_file(path)}
    data = {
        "gate": "make test-dm-sway",
        "disk": {
            "name": os.path.basename(disk),
            "size": os.path.getsize(disk),
            "sha256": sha256_file(disk),
            "note": "post-run image (after install, reboot, login and poweroff)",
        },
        "packages": packages,
        "qmp": qmp,
        "captures": pngs,
    }
    path = os.path.join(BUILD, "dm-sway-evidence.json")
    with open(path, "w", encoding="utf-8") as f:
        json.dump(data, f, indent=2, sort_keys=True)
        f.write("\n")
    out(f"  evidence: {path}")


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--keep", action="store_true")
    ap.add_argument("--stage", action="store_true",
                    help="development fallback: host-side package extraction")
    ap.add_argument("--image", default=None,
                    help="debug: reuse a prepared disk image")
    ap.add_argument("--rebuild-packages", action="store_true",
                    help="rebuild the .fpkg closure even when it is present")
    args = ap.parse_args()
    open(LOG, "w").close()
    if not os.path.exists(FS_BASE):
        out("DM-SWAY: SKIP (build/ffs2.img missing; run make first)")
        return 2
    build_components(args.rebuild_packages)
    work = tempfile.mkdtemp(prefix="ferrum-dm-sway-")
    s = None
    disk = args.image
    packages: list[dict] = []
    qmp_evidence: dict = {}
    try:
        if not disk:
            disk, packages = prepare_ffs2(work, args.stage)
        out(f"  work={work} disk={disk}")
        if not args.stage and not args.image:
            s = w.Session(disk, virtio=True, keep=args.keep, disk_if="virtio")
            s.start()
            wait_prompt(s, 300)
            out("  booted installer shell")
            install_packages(s)
            s.stop()
            s = None
            # The QMP quit is not a clean unmount; check the post-install COW
            # generation with the host fsck before the reboot makes a corrupt
            # metadata ring look like a confusing ENOENT.
            hypr.check_ffs2(disk, work)
            out("== reboot into the display manager")
            s = w.Session(disk, virtio=True, keep=args.keep, disk_if="virtio")
            s.start()
        else:
            s = w.Session(disk, virtio=True, keep=args.keep, disk_if="virtio")
            s.start()
        boot = s.serial.read_until(b"ferrum:/#", 600)
        if b"FerrumOS" not in boot:
            fail("kernel did not boot")
        out("  booted FerrumOS")
        # The shell starts dm before printing its prompt, so the autostart
        # line can precede the prompt we just consumed.  Search the fresh
        # serial stream from zero.
        start = 0
        if not has_marker(s, b"dm: autostart enabled", start, 300):
            fail("dm did not autostart from /etc/ferrum/dm.enabled")
        expect(s, b"DM-READY", start, 900)
        expect(s, b"DM-LOGIND-READY", start, 900)
        expect(s, b"DM-SESSION-DESC id=sway", start, 300)
        expect(s, b"GREETER-READY", start, 900)
        expect(s, b"GREETER-SESSION-ENTRY id=sway", start, 300)
        text = all_text(s)[start:]
        if b"DM-SESSION-DESC id=sway" not in text:
            fail("dm did not scan the installed sway descriptor")
        out("  PASS dm, logind, greeter and installed Sway descriptor")
        sw, sh, power = greeter_pixels(s, "first")

        submit = len(s.serial.all)
        type_text(s, "ferrum")
        key(s, "tab")
        type_text(s, "ferrum")
        key(s, "tab")
        select_session(s, "sway")
        key(s, "ret", 0.3)
        expect(s, b"GREETER-SUBMIT user=ferrum session=sway", submit, 180)
        expect(s, b"DM-AUTH-OK user=ferrum uid=1000", submit, 900)
        expect(s, b"DM-SESSION-START user=ferrum uid=1000 session=sway", submit, 180)
        expect(s, b"DM-LOGIND-SESSION", submit, 180)
        expect(s, b"DM-SESSION-ENV id=sway", submit, 180)
        text = all_text(s)[submit:].decode("utf-8", "replace")
        m = re.search(
            r"DM-SESSION-ENV id=sway session_id=\S+ type=wayland "
            r"desktop=Sway runtime=/tmp/ferrum-dm-session wayland=\S+", text)
        if not m:
            fail("DM-SESSION-ENV did not carry the Wayland/Sway environment:\n"
                 + text[-8000:])
        expect(s, b"FERRUM-SESSION-EXEC", submit, 600)
        text = all_text(s)[submit:]
        if b"session=sway" not in text:
            fail("session launcher did not report the sway descriptor")
        expect(s, b"SESSION-START id=sway", submit, 600)
        expect(s, b"SESSION-COMPOSITOR-READY socket=/tmp/ferrum-dm-session/run-", submit, 900)
        expect(s, b"DE-SESSION-INIT-OK backend=wayland", submit, 900)
        env_text = all_text(s)[submit:].decode("utf-8", "replace")
        if not re.search(r"DE-SESSION-ENV [^\n]*uid=1000 gid=1000", env_text):
            fail("the GTK session client is not running as uid 1000/gid 1000:\n"
                 + env_text[-6000:])
        out("  PASS GTK session client runs as uid 1000 gid 1000")
        expect(s, b"DE-SESSION-MAP-OK", submit, 900)
        out("  PASS PAM -> kernel/logind -> installed Sway descriptor -> GTK client")
        text = all_text(s)[submit:]
        if b"SESSION-START id=sway" in text and b"abi=linux" in text:
            out("  PASS Sway session reported the Linux ABI")
        if b"wlroots - WL-1" in text:
            out("  PASS Sway's nested output mapped as WL-1 in the DM compositor")
        else:
            out("  (Sway nested-output map line not retained; QMP pixels authoritative)")

        # Wait for the composited frame.  Sway is much less chatty than
        # nested Hyprland, so the draw marker is normally retained; QMP
        # remains the pass condition for the mapped window.
        time.sleep(1.0)
        s.qmp.abs(320 * 32767 // max(1, sw - 1), 400 * 32767 // max(1, sh - 1))
        first = None
        shot_path = os.path.join(work, "sway-first.ppm")
        last = None
        for _ in range(120):
            s.qmp.abs(320 * 32767 // max(1, sw - 1), 400 * 32767 // max(1, sh - 1))
            time.sleep(0.2)
            s.qmp.screendump(shot_path)
            width, height, px = w.read_ppm(shot_path)
            green = find_colour(px, width, height, GREEN)
            blue = find_colour(px, width, height, BLUE)
            white = find_colour(px, width, height, WHITE)
            wall = wallpaper_at(s, px, width, height)
            if green and blue and white and wall:
                first = (width, height, green, blue, white, wall)
                break
            last = (len(green or []), len(blue or []), len(white or []), wall)
            time.sleep(0.8)
        if first is None:
            text = all_text(s)[submit:]
            fail(
                "QMP never showed the Sway wallpaper gap and GTK green/blue/white "
                f"frame (last={last}, "
                f"client_draws={text.count(b'DE-SESSION-DRAW-OK')}, "
                f"parent_draws={text.count(b'WAYLAND-DRAW')}); "
                "if the GTK colours are present but the gap is dark, swaybg "
                "did not map its layer-shell background; if the GTK colours "
                "are absent, the client never reached Sway's output")
        width, height, green, blue, white, wall = first
        qmp_evidence = {
            "screen": [width, height],
            "wallpaper": {"x": wall[0], "y": wall[1], "rgb": list(wall[2])},
            "gtk_initial": {"green": green[0], "blue": blue[0]},
        }
        out(f"  PASS QMP pixels: {width}x{height}, swaybg wallpaper at "
            f"{wall[:2]} {wall[2]}, green={green[0]}, blue={blue[0]}, "
            f"white={len(white)} samples")
        if w.save_png(shot_path, os.path.join(BUILD, "dm-sway-session.png")):
            out("  wrote build/dm-sway-session.png")

        # Wait for the GTK map's bounded repaint burst to go quiet before
        # toggling: a state=0 draw emitted by the burst after the key would
        # otherwise be mistaken for the key response (and a retry would
        # toggle the client back to 0).
        quiet_end = time.time() + 30
        last_count = all_text(s).count(b"DE-SESSION-DRAW-OK")
        stable_since = time.time()
        while time.time() < quiet_end:
            cur = all_text(s).count(b"DE-SESSION-DRAW-OK")
            if cur != last_count:
                last_count = cur
                stable_since = time.time()
            elif time.time() - stable_since > 2.5:
                break
            time.sleep(0.25)

        # Real pointer + keyboard through DM compositor -> Sway -> GTK.
        # The first key can race Sway's keyboard-focus handoff on a loaded
        # TCG host (the standalone Sway gate retries for the same reason).
        # Press `c` once per attempt and wait for a fresh state=1 draw; a
        # repeated press toggles, so stop as soon as state=1 is reported.
        gx, gy = green[0]
        click(s, gx, gy, width, height)
        time.sleep(2.0)
        draw_re = re.compile(rb"DE-SESSION-DRAW-OK \d+ \d+x\d+ state=(\d+)")
        toggle_state = None
        toggle_mark = len(s.serial.all)
        for _attempt in range(6):
            toggle_mark = len(s.serial.all)
            toggle_state = None
            key(s, "c", 0.3)
            end = time.time() + 90
            while time.time() < end:
                matches = list(draw_re.finditer(all_text(s)[toggle_mark:]))
                if matches:
                    toggle_state = matches[-1].group(1)
                    break
                time.sleep(0.1)
            if toggle_state == b"1":
                break
            if toggle_state is None:
                # No draw at all: the key likely raced focus.  Click to
                # re-assert focus, then try again.
                click(s, gx, gy, width, height)
                time.sleep(1.0)
        if toggle_state != b"1":
            fail("Sway/GTK client did not receive the 'c' toggle "
                 f"(last_state={toggle_state!r}):\n"
                 + all_text(s)[toggle_mark:].decode(errors="replace")[-4000:])
        out("  PASS QMP pointer/keyboard reached the Sway GTK client")
        if has_marker(s, b"WAYLAND-FRAME n=", toggle_mark, 180):
            out("  PASS DM compositor presented a frame after the toggle")

        red = yellow = wall2 = None
        for _ in range(24):
            s.qmp.abs(320 * 32767 // max(1, sw - 1), 400 * 32767 // max(1, sh - 1))
            time.sleep(0.2)
            s.qmp.screendump(shot_path)
            width, height, px = w.read_ppm(shot_path)
            red = find_colour(px, width, height, RED)
            yellow = find_colour(px, width, height, YELLOW)
            wall2 = wallpaper_at(s, px, width, height)
            if red and yellow and wall2:
                break
            time.sleep(0.8)
        if red and yellow and wall2:
            qmp_evidence["gtk_toggled"] = {
                "red": red[0], "yellow": yellow[0],
                "wallpaper": {"x": wall2[0], "y": wall2[1],
                              "rgb": list(wall2[2])},
            }
            out(f"  PASS QMP toggled frame: red={red[0]}, yellow={yellow[0]}, "
                f"wallpaper at {wall2[:2]} {wall2[2]}")
            if w.save_png(shot_path, os.path.join(BUILD, "dm-sway-toggled.png")):
                out("  wrote build/dm-sway-toggled.png")
        else:
            fail("QMP never showed the toggled red/yellow Sway client frame "
                 f"(red={len(red or [])}, yellow={len(yellow or [])}, wall={wall2})")

        lstart = len(s.serial.all)
        s.serial.send("run /bin/loginctl list-sessions")
        expect(s, b"LOGINCTL-SESSIONS count=1", lstart, 240)
        text = all_text(s)[lstart:]
        if b"user=ferrum" not in text or b"uid=1000" not in text:
            fail("loginctl did not show the ferrum uid 1000 session: "
                 + repr(text[-3000:]))
        out("  PASS loginctl shows the Sway login session")

        end = len(s.serial.all)
        key(s, "q", 0.3)
        expect(s, b"SESSION-CLIENT-EXIT pid=", end, 300)
        expect(s, b"SESSION-DONE id=sway status=0", end, 300)
        expect(s, b"DM-SESSION-END", end, 300)
        expect(s, b"DM-GREETER-RESTART", end, 300)
        expect(s, b"GREETER-READY", end, 900)
        text = all_text(s)[end:]
        m = re.search(rb"DM-SESSION-END pid=\d+ user=ferrum id=sway code=(\d+)", text)
        if not m or m.group(1) != b"0":
            fail("clean Sway logout did not report code=0: " + repr(text[-4000:]))
        out("  PASS Sway logout released the session and returned to greeter")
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
        out("  PASS returned greeter painted after logout")
        lstart = len(s.serial.all)
        s.serial.send("run /bin/loginctl list-sessions")
        expect(s, b"LOGINCTL-SESSIONS count=0", lstart, 240)
        out("  PASS logind session count is 0 after logout")

        # Power off through the returned greeter's own button and the real
        # logind method.  `-no-reboot` makes QEMU exit on SYS_SHUTDOWN.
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
        with open(os.path.join(BUILD, "dm-sway-serial.log"), "wb") as f:
            f.write(bytes(s.serial.all))
        write_evidence(disk, packages, qmp_evidence)
        out("DM-SWAY: PASS")
        return 0
    except Exception as exc:  # noqa: BLE001
        out(f"DM-SWAY: FAIL {exc}")
        if s is not None:
            try:
                tail = bytes(s.serial.all).decode("utf-8", "replace")
                with open(os.path.join(BUILD, "dm-sway-serial.log"), "w",
                          encoding="utf-8") as f:
                    f.write(tail)
                out("---- serial tail ----")
                out(tail[-20000:])
            except Exception:
                pass
        return 1
    finally:
        if s is not None:
            s.stop()
        if not args.keep:
            shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    raise SystemExit(main())
