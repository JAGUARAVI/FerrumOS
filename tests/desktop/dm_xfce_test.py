#!/usr/bin/env python3
"""FerrumOS display-manager -> installed Xfce 4.18 gate.

This is the installable-session end-to-end proof for the Xfce lane:

  1. build the real `ferrum-xfce` closure: pinned Xwayland 24.1.6, the
     Ubuntu 24.04 Xfce 4.18 binaries (xfce4-session, xfwm4, xfce4-panel,
     xfdesktop, xfsettingsd, xfconfd, xfce4-terminal), their GTK3/VTE
     runtime, data, the Daloa theme and the Ferrum session helpers;
  2. install that closure with the guest `pkg` manager into a fresh FFS2
     image, verify every package byte, unmount, fsck and reboot;
  3. log in through the typed greeter -> PAM -> kernel/logind path as
     uid 1000, selecting the installed `xfce` xsession descriptor;
  4. prove rootless Xwayland + the Xfce panel/desktop/terminal paint from
     QMP pixels, drive a real pointer click and keyboard input through the
     DM compositor/Xwayland/xfwm4, and trigger the real Xfce session
     logout from the terminal;
  5. require logind count 0, a repainted greeter and logind poweroff.

`--stage` is a development fallback that extracts the same `.fpkg` payloads
host-side.  The default run is the install claim.

Usage:
    tests/desktop/dm_xfce_test.py [--keep] [--stage] [--image IMG]
                                  [--rebuild-packages]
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

os.environ["PATH"] = os.path.join(ROOT, "tools", "qemu-slots") + os.pathsep + \
    os.environ.get("PATH", "")
os.environ.setdefault("QEMU_SLOTS", "1")

import wayland_test as w  # noqa: E402
import sddm_test as sm  # noqa: E402
import de_hyprland_test as hypr  # noqa: E402
import dm_sway_test as sw  # noqa: E402

BIOS = os.path.join(BUILD, "ferrum-bios.img")
FS_BASE = os.path.join(BUILD, "ffs2.img")
KERNEL = os.path.join(BUILD, "kernel.bin")
STAGE1 = os.path.join(BUILD, "stage1.bin")
STAGE2 = os.path.join(BUILD, "stage2.bin")
HOSTFS = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
PACKAGES = os.path.join(BUILD, "packages-xfce")
PKG = os.path.join(BUILD, "user", "pkg.elf")
SESSION = os.path.join(BUILD, "user", "session.elf")
NATIVE = os.path.join(BUILD, "diskbin", "wayland-native")
LAUNCH = os.path.join(BUILD, "de-launch")
X11_STAGE = os.path.join(ROOT, "compat", "x11", "stage")
LOG = os.path.join(BUILD, "dm-xfce-test.log")
SHA_LOG = os.path.join(BUILD, "dm-xfce-packages.json")

XFCE_FPKGS = [
    "ferrum-session-0.1.1-x86_64.fpkg",
    "ferrum-xfce-x11-24.1.6-x86_64.fpkg",
    "ferrum-xfce-runtime-1-4.18-x86_64.fpkg",
    "ferrum-xfce-data-4.18-x86_64.fpkg",
    "ferrum-xfce-theme-4.18-x86_64.fpkg",
    "ferrum-xfce-4.18-x86_64.fpkg",
]
INSTALL_PLAN = [
    "ferrum-session",
    "ferrum-xfce-x11",
    "ferrum-xfce-runtime-1",
    "ferrum-xfce-data",
    "ferrum-xfce-theme",
    "ferrum-xfce",
]

# Greeter palette (same greeter binary as the other DM gates).
ACCENT = (0x8A, 0xA9, 0xFF)
SURFACE0 = (0x16, 0x1B, 0x28)
SURFACE1 = (0x1D, 0x23, 0x33)
MANTLE = (0x10, 0x14, 0x1F)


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
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def build_helpers() -> None:
    env = dict(os.environ)
    env["PATH"] = os.path.expanduser("~/.cargo/bin") + ":" + env.get("PATH", "")
    for name, flags in (
        ("xfce-session", ["-lX11"]),
        ("xfce-x11wm", ["-lX11", "-lXcomposite"]),
    ):
        src = os.path.join(ROOT, "user", "xfce", name + ".c")
        dst = os.path.join(BUILD, "diskbin", name)
        if os.path.exists(dst) and os.path.getmtime(dst) >= os.path.getmtime(src):
            continue
        out(f"  build {name}")
        run(["gcc", "-O2", "-Wall", "-Wextra", src, "-o", dst, *flags])
    src = os.path.join(ROOT, "user", "xfce", "xfce-xwayland.c")
    dst = os.path.join(BUILD, "diskbin", "xfce-xwayland")
    if not os.path.exists(dst) or os.path.getmtime(dst) < os.path.getmtime(src):
        out("  build xfce-xwayland")
        run(["gcc", "-O2", "-Wall", "-Wextra", "-static", "-no-pie",
             src, "-o", dst])
    if not os.path.exists(LAUNCH):
        out("  build de-launch")
        run(["gcc", "-O2", "-Wall", "-Wextra", "-static", "-no-pie",
             os.path.join(ROOT, "tests", "desktop", "de_launch.c"),
             "-o", LAUNCH])


def ensure_x11_stage() -> None:
    if os.path.isdir(os.path.join(ROOT, "compat", "x11", "cache", "root")) is False:
        out("  fetch the pinned Xwayland/X11 closure")
        run(["bash", os.path.join(ROOT, "compat", "x11", "fetch.sh")])
    run([sys.executable, os.path.join(ROOT, "compat", "x11", "stage.py")])


def packages_ready() -> bool:
    if not os.path.exists(os.path.join(PACKAGES, "index.json")):
        return False
    for name in XFCE_FPKGS:
        if not os.path.exists(os.path.join(PACKAGES, name)):
            return False
    checks = [
        (os.path.join(PACKAGES, "ferrum-xfce-4.18-x86_64.meta.json"),
         "usr/share/xsessions/xfce.desktop",
         os.path.join(ROOT, "system", "sessions", "xsessions", "xfce.desktop")),
        (os.path.join(PACKAGES, "ferrum-xfce-4.18-x86_64.meta.json"),
         "etc/xdg/xfce4/xfconf/xfce-perchannel-xml/xfce4-session.xml",
         os.path.join(ROOT, "system", "xfce", "xfconf", "xfce4-session.xml")),
        (os.path.join(PACKAGES,
                      "ferrum-xfce-x11-24.1.6-x86_64.meta.json"),
         "bin/Xwayland", os.path.join(X11_STAGE, "bin", "Xwayland")),
    ]
    for meta_path, rel, src in checks:
        try:
            with open(meta_path, encoding="utf-8") as f:
                meta = json.load(f)
            files = {entry["path"]: entry for entry in meta.get("files", [])}
            with open(src, "rb") as f:
                want = hashlib.sha256(f.read()).hexdigest()
        except (OSError, ValueError, KeyError):
            return False
        if files.get(rel, {}).get("sha256") != want:
            return False
    return True


def build_components(rebuild_packages: bool = False) -> None:
    require(os.path.join(BUILD, "diskbin", "dm"), "run make test-dm")
    for name in ("greeter", "dm-auth", "ferrum-session", "dbusd"):
        require(os.path.join(BUILD, "diskbin", name), "run make test-dm")
    require(os.path.join(BUILD, "pam", "libpam.so.0"), "run make test-pam")
    require(BIOS, "run make")
    require(FS_BASE, "run make")
    require(KERNEL)
    require(STAGE1)
    require(STAGE2)
    require(HOSTFS, "run make hostfs")
    require(PKG)
    require(SESSION)
    require(NATIVE)
    if not os.path.exists(os.path.join(X11_STAGE, "bin", "Xwayland")):
        out("  stage the pinned Xwayland/X11 closure")
        ensure_x11_stage()
    build_helpers()
    if rebuild_packages or not packages_ready():
        out("  build the ferrum-xfce .fpkg repository")
        run([sys.executable, os.path.join(ROOT, "tests", "desktop",
                                          "de_packages.py"),
             "--xfce-only", "--out", PACKAGES,
             "--stage", os.path.join(BUILD, "de-pkg-xfce")])
    require(os.path.join(PACKAGES, "ferrum-xfce-4.18-x86_64.fpkg"),
            "run tests/desktop/de_packages.py --xfce-only")


def hostfs_put_list(image: str, pairs: list[tuple[str, str]]) -> None:
    if not pairs:
        return
    listfile = os.path.join(BUILD, "dm-xfce-put-list.txt")
    with open(listfile, "w", encoding="utf-8") as f:
        for src, dst in pairs:
            f.write(f"{src}\t{dst}\n")
    r = subprocess.run([HOSTFS, "--image", image, "--put-list", listfile],
                       capture_output=True, text=True)
    if r.returncode != 0:
        raise w.Fail(f"hostfs put-list: {r.stdout[-2000:]}{r.stderr[-2000:]}")


def package_evidence() -> list[dict]:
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


def prepare_ffs2(work: str, stage_packages: bool) -> tuple[str, list[dict]]:
    fs = os.path.join(work, "dm-xfce-ffs2.img")
    run(["cp", "--sparse=always", FS_BASE, fs], quiet=True)
    diskbin = os.path.join(BUILD, "diskbin")
    pam = os.path.join(BUILD, "pam")
    pairs: list[tuple[str, str]] = []
    for name in ("dm", "greeter", "dm-auth", "ferrum-session", "dbusd"):
        pairs.append((os.path.join(diskbin, name), "/bin/" + name))
    for name in ("libpam.so.0", "libpam_unix.so", "libpam_permit.so",
                 "libpam_deny.so", "libpam_limits.so", "libpam_env.so",
                 "libpam_nologin.so"):
        pairs.append((os.path.join(pam, name), "/lib/" + name))
    for src, dst in (
        (os.path.join(ROOT, "tests", "pam", "pam.d", "ferrum-dm"),
         "/etc/pam.d/ferrum-dm"),
        (os.path.join(ROOT, "tests", "pam", "limits.conf"),
         "/etc/security/limits.conf"),
        (os.path.join(ROOT, "tests", "pam", "environment"), "/etc/environment"),
        (PKG, "/bin/pkg"),
    ):
        pairs.append((src, dst))
    hostfs_put_list(fs, pairs)

    evidence = package_evidence()
    if stage_packages:
        out("  DEVELOPMENT FALLBACK: extracting .fpkg payloads host-side")
        root = os.path.join(work, "stage-root")
        stage_pairs: list[tuple[str, str]] = []
        for name in sorted(os.listdir(PACKAGES)):
            if name.endswith(".fpkg"):
                stage_pairs += sm.extract_fpkg(os.path.join(PACKAGES, name),
                                               root)
        hostfs_put_list(fs, stage_pairs)
        flag = os.path.join(work, "dm.enabled")
        with open(flag, "w", encoding="ascii") as f:
            f.write("1\n")
        hostfs_put_list(fs, [(flag, "/etc/ferrum/dm.enabled")])
    else:
        out("  stage the local .fpkg repository for the guest pkg transaction")
        repo_pairs = []
        for name in sorted(os.listdir(PACKAGES)):
            if name.endswith((".fpkg", ".json")):
                repo_pairs.append((os.path.join(PACKAGES, name),
                                   "/var/lib/pkg/repo/" + name))
        hostfs_put_list(fs, repo_pairs)

    disk = os.path.join(work, "dm-xfce-disk.img")
    run([sys.executable, os.path.join(ROOT, "tools", "mkdisk.py"),
         "--stage1", STAGE1, "--stage2", STAGE2, "--kernel", KERNEL,
         "--fs", fs, "--out", disk], quiet=True)
    return disk, evidence


def cmd(s, line: str, timeout: float = 300) -> bytes:
    s.serial.send(line)
    return sw.wait_prompt(s, timeout)


def expect(s, marker: bytes, start: int = 0, timeout: float = 600) -> bytes:
    return sw.expect(s, marker, start, timeout)


def all_text(s) -> bytes:
    return bytes(s.serial.all)


def has_marker(s, marker: bytes, start: int, timeout: float) -> bool:
    return sw.has_marker(s, marker, start, timeout)


def shot(s, name: str):
    ppm = os.path.join(BUILD, f"dm-xfce-{name}.ppm")
    s.qmp.screendump(ppm)
    swidth, sheight, px = w.read_ppm(ppm)
    if w.save_png(ppm, ppm[:-4] + ".png"):
        out(f"  wrote {ppm[:-4]}.png")
    return swidth, sheight, px


def is_wallpaper(r: int, g: int, b: int) -> bool:
    """The Ferrum 1280x800 magenta/purple wallpaper."""
    return r >= 30 and b >= 25 and r > g + 10 and b > g + 5


def check_rgb(px, swidth: int, sheight: int, x: int, y: int, want,
              label: str, tol: int = 20) -> None:
    got = w.pixel(px, swidth, x, y)
    if not (abs(got[0] - want[0]) <= tol and abs(got[1] - want[1]) <= tol
            and abs(got[2] - want[2]) <= tol):
        fail(f"{label} at ({x},{y}) is {got}, expected ~{want}")


def greeter_pixels(s, stage: str):
    card = sw.rect(s, rb"GREETER-CARD x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)", "card")
    user = sw.rect(s, rb"GREETER-USERNAME x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)", "username")
    pw = sw.rect(s, rb"GREETER-PASSWORD x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)", "password")
    sess = sw.rect(s, rb"GREETER-SESSION x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)", "session")
    btn = sw.rect(s, rb"GREETER-BUTTON x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)", "button")
    power = sw.rect(s, rb"GREETER-POWER-BUTTON x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)", "power")
    time.sleep(1.0)
    swidth, sheight, px = shot(s, f"greeter-{stage}")
    check_rgb(px, swidth, sheight, card[0] + 20, card[1] + 30, SURFACE0, "greeter card")
    check_rgb(px, swidth, sheight, user[0] + 12, user[1] + 12, MANTLE, "username field")
    check_rgb(px, swidth, sheight, pw[0] + 12, pw[1] + 12, MANTLE, "password field")
    check_rgb(px, swidth, sheight, sess[0] + 12, sess[1] + 12, SURFACE1, "session field")
    check_rgb(px, swidth, sheight, btn[0] + 12, btn[1] + 12, ACCENT, "Sign in button")
    out(f"  PASS greeter pixels ({stage}): card={card[:4]} button={btn[:4]}")
    return swidth, sheight, power


def login(s, username: str, password: str, session_id: str) -> int:
    start = len(s.serial.all)
    time.sleep(1.0)
    user = sm.rect(s, rb"GREETER-USERNAME x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)",
                   "username")
    s.qmp.abs((user[0] + user[2] // 2) * 32767 // 1279,
              (user[1] + user[3] // 2) * 32767 // 799)
    time.sleep(0.5)
    sw.type_text(s, username)
    sw.key(s, "tab")
    expect(s, b"GREETER-USERNAME value=" + username.encode(), start, 120)
    sw.type_text(s, password)
    sw.key(s, "tab")
    sw.select_session(s, session_id)
    expect(s, ("GREETER-SESSION-SELECT id=" + session_id).encode(), start, 120)
    sw.key(s, "ret", 0.3)
    return start


def install_packages(s) -> None:
    out("== remove base-image files the repo packages will own")
    for path in ("/disk/bin/wayland-native", "/disk/bin/session",
                 "/disk/bin/de-launch",
                 "/disk/usr/share/wayland-sessions/ferrum.desktop"):
        cmd(s, f"run /bin/rm -f {path}", 60)
    out("== pkg repo add ferrum-de /disk/var/lib/pkg/repo")
    r = cmd(s, "run /disk/bin/pkg repo add ferrum-de /disk/var/lib/pkg/repo", 300)
    if b"pkg: repo added" not in r and b"pkg: repo updated" not in r:
        fail("pkg repo add did not register the local repository:\n"
             + r.decode(errors="replace")[-5000:])
    out("  PASS local .fpkg repository registered")
    for name in INSTALL_PLAN:
        out(f"== pkg install {name}")
        r = cmd(s, f"run /disk/bin/pkg install {name}", 7200)
        text = r.decode(errors="replace")
        if f"pkg: installed {name}" not in text:
            fail(f"in-guest install of {name} did not complete:\n"
                 + text[-16000:])
    out("  PASS ferrum-xfce and its dependencies installed in the guest")
    out("== installed package database, files and byte verification")
    r = cmd(s, "run /disk/bin/pkg list", 180)
    text = r.decode(errors="replace")
    for name in INSTALL_PLAN:
        if name not in text:
            fail(f"pkg list has no {name}:\n" + text[-4000:])
    for name in INSTALL_PLAN:
        r = cmd(s, f"run /disk/bin/pkg verify {name}", 1800)
        if f"pkg: verify OK name={name}".encode() not in r:
            fail(f"pkg verify {name} failed:\n"
                 + r.decode(errors="replace")[-8000:])
    out("  PASS pkg verify OK for every installed Xfce package")
    for path in ("/disk/usr/share/xsessions/xfce.desktop",
                 "/disk/bin/xfce-session",
                 "/disk/bin/xfce-xwayland",
                 "/disk/bin/xfce-x11wm",
                 "/disk/bin/Xwayland",
                 "/disk/bin/xfwm4",
                 "/disk/bin/xfce4-panel",
                 "/disk/lib/xfce4/xfconf/xfconfd"):
        r = cmd(s, f"run /bin/stat {path}", 120)
        if b"type=file" not in r:
            fail(f"missing installed file {path}:\n"
                 + r.decode(errors="replace")[-4000:])
    out("  PASS installed descriptor, Xwayland, Xfce binaries and helpers")
    cmd(s, "run /bin/mkdir /disk/etc/ferrum", 60)
    cmd(s, "write /disk/etc/ferrum/dm.enabled 1", 60)
    out("== unmount the post-install FFS2 generation")
    cmd(s, "umount /disk", 240)


def x11_maps(s) -> list[dict]:
    maps = []
    for m in re.finditer(
            rb"WAYLAND-MAP client=(\d+) surface=(\d+) x=(-?\d+) y=(-?\d+) "
            rb"w=(\d+) h=(\d+)", all_text(s)):
        maps.append({
            "client": int(m[1]), "surface": int(m[2]),
            "x": int(m[3]), "y": int(m[4]), "w": int(m[5]), "h": int(m[6]),
        })
    return maps


def wait_xfce_maps(s, start: int, timeout: float = 1200) -> tuple[dict, dict, dict]:
    end = time.time() + timeout
    last = 0
    while time.time() < end:
        maps = x11_maps(s)
        panel = next((m for m in maps
                      if m["w"] == 1280 and 28 <= m["h"] <= 48), None)
        desktop = next((m for m in maps
                        if m["w"] == 1280 and m["h"] >= 700), None)
        term = next((m for m in maps
                     if m is not panel and m is not desktop
                     and m["w"] >= 500 and m["h"] >= 300), None)
        if panel and desktop and term:
            out(f"  PASS mapped X11 surfaces: panel={panel} desktop={desktop} "
                f"terminal={term}")
            return panel, desktop, term
        if int(time.time()) - int(end - timeout) > last + 30:
            last = int(time.time()) - int(end - timeout)
            out(f"  waiting for Xfce surfaces ({last}s): {maps[-4:]}")
        time.sleep(0.5)
    fail("Xfce panel/desktop/terminal never produced Xwayland surfaces: "
         + repr(x11_maps(s)[-12:]))


def colour_bbox(px, swidth: int, sheight: int, pred, step: int = 4):
    """Bounding box of pixels matching pred, sampled on a grid."""
    minx = miny = 10 ** 9
    maxx = maxy = -1
    count = 0
    for y in range(0, sheight, step):
        for x in range(0, swidth, step):
            if pred(w.pixel(px, swidth, x, y)):
                count += 1
                minx = min(minx, x)
                miny = min(miny, y)
                maxx = max(maxx, x)
                maxy = max(maxy, y)
    if maxx < 0 or maxx - minx < 100 or maxy - miny < 100:
        return None
    return (minx, miny, maxx - minx + 1, maxy - miny + 1, count)


def write_evidence(disk: str, packages: list[dict], qmp: dict) -> None:
    pngs = {}
    for name in ("dm-xfce-greeter-first.png", "dm-xfce-session.png",
                 "dm-xfce-key.png", "dm-xfce-menu.png",
                 "dm-xfce-greeter-return.png"):
        path = os.path.join(BUILD, name)
        if os.path.exists(path):
            pngs[name] = {"size": os.path.getsize(path),
                          "sha256": sha256_file(path)}
    data = {
        "gate": "make test-dm-xfce",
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
    path = os.path.join(BUILD, "dm-xfce-evidence.json")
    with open(path, "w", encoding="utf-8") as f:
        json.dump(data, f, indent=2, sort_keys=True)
        f.write("\n")
    out(f"  evidence: {path}")


def run_gate(work: str, disk: str, stage_packages: bool, keep: bool) -> int:
    packages: list[dict] = []
    qmp_evidence: dict = {}
    s = None
    try:
        if not stage_packages:
            s = w.Session(disk, virtio=False, keep=keep, disk_if="virtio")
            s.start()
            sw.wait_prompt(s, 300)
            out("  booted installer shell")
            install_packages(s)
            s.stop()
            s = None
            hypr.check_ffs2(disk, work)
            out("== reboot into the display manager")
        s = w.Session(disk, virtio=False, keep=keep, disk_if="virtio")
        s.start()
        boot = s.serial.read_until(b"ferrum:/#", 600)
        if b"FerrumOS" not in boot:
            fail("kernel did not boot")
        out("  booted FerrumOS")
        start = 0
        if not has_marker(s, b"dm: autostart enabled", start, 300):
            fail("dm did not autostart from /etc/ferrum/dm.enabled")
        expect(s, b"DM-READY", start, 900)
        expect(s, b"DM-LOGIND-READY", start, 900)
        expect(s, b"DM-SESSION-DESC id=xfce", start, 300)
        text = all_text(s)[start:]
        m = re.search(rb"DM-SESSION-DESC id=xfce .*available=yes", text)
        if not m:
            fail("dm did not mark the installed xfce descriptor available: "
                 + text[-5000:].decode(errors="replace"))
        expect(s, b"GREETER-READY", start, 900)
        expect(s, b"GREETER-SESSION-ENTRY id=xfce", start, 300)
        out("  PASS dm, logind, greeter and installed Xfce descriptor")
        swidth, sheight, power = greeter_pixels(s, "first")

        submit = login(s, "ferrum", "ferrum", "xfce")
        expect(s, b"GREETER-SUBMIT user=ferrum session=xfce", submit, 180)
        expect(s, b"DM-AUTH-OK user=ferrum uid=1000", submit, 900)
        expect(s, b"DM-SESSION-START user=ferrum uid=1000 session=xfce", submit, 180)
        expect(s, b"DM-SESSION-ENV id=xfce", submit, 180)
        text = all_text(s)[submit:].decode("utf-8", "replace")
        if not re.search(r"DM-SESSION-ENV id=xfce session_id=\S+ type=x11 ", text):
            fail("DM-SESSION-ENV did not carry the X11/Xfce environment:\n"
                 + text[-8000:])
        expect(s, b"FERRUM-SESSION-EXEC", submit, 600)
        expect(s, b"SESSION-START id=xfce", submit, 600)
        expect(s, b"SESSION-X11-SERVER-READY socket=/tmp/.X11-unix/X0", submit, 1200)
        expect(s, b"XFCE-SESSION-START", submit, 1200)
        expect(s, b"XFCE-XFCONFD-READY", submit, 600)
        expect(s, b"XFCE-WM-READY", submit, 900)
        expect(s, b"XFCE-SESSION-READY", submit, 900)
        out("  PASS PAM -> kernel/logind -> uid 1000 -> rootless Xwayland -> "
            "xfconfd/xfwm4/xfce4-session")

        panel, desktop, term = wait_xfce_maps(s, submit)
        time.sleep(3.0)
        ppm = os.path.join(BUILD, "dm-xfce-session.ppm")
        s.qmp.screendump(ppm)
        swidth, sheight, px = w.read_ppm(ppm)
        if w.save_png(ppm, os.path.join(BUILD, "dm-xfce-session.png")):
            out("  wrote build/dm-xfce-session.png")

        pxx = panel["x"] + panel["w"] // 2
        pxy = panel["y"] + panel["h"] // 2
        panel_px = w.pixel(px, swidth, pxx, pxy)
        wall_x = desktop["x"] + desktop["w"] // 2
        wall_y = min(sheight - 10, desktop["y"] + desktop["h"] - 30)
        wall_px = w.pixel(px, swidth, wall_x, wall_y)
        if not is_wallpaper(*wall_px):
            fail(f"desktop wallpaper pixel at ({wall_x},{wall_y}) is {wall_px}")
        if panel_px == wall_px:
            fail(f"panel pixel at ({pxx},{pxy}) is the wallpaper {panel_px}")
        if panel_px == (0, 0, 0):
            fail("panel pixel is black; panel did not paint")
        blue = colour_bbox(px, swidth, sheight,
                           lambda c: c[2] > 120 and c[0] < 70 and c[1] < 70)
        if blue is None:
            fail("no large blue xfce4-terminal region in the QMP frame")
        tx = blue[0] + blue[2] // 2
        ty = blue[1] + blue[3] // 2
        term_px = w.pixel(px, swidth, tx, ty)
        if not (term_px[2] > 120 and term_px[0] < 70 and term_px[1] < 70):
            fail(f"terminal pixel at ({tx},{ty}) is {term_px}, expected blue")
        term_rect = [blue[0], blue[1], blue[2], blue[3]]
        out(f"  PASS QMP pixels: {swidth}x{sheight} panel={panel_px} "
            f"wallpaper={wall_px} terminal={term_px}")
        qmp_evidence = {
            "screen": [swidth, sheight],
            "panel": {"rect": [panel["x"], panel["y"], panel["w"], panel["h"]],
                      "rgb": list(panel_px)},
            "wallpaper": {"rect": [desktop["x"], desktop["y"],
                                   desktop["w"], desktop["h"]],
                          "sample": [wall_x, wall_y], "rgb": list(wall_px)},
            "terminal": {"rect": term_rect,
                         "sample": [tx, ty], "rgb": list(term_px)},
        }

        # Pointer + keyboard through the DM wl_shm compositor -> Xwayland ->
        # xfwm4 focus -> xfce4-terminal -> VTE PTY -> dash.
        sw.click(s, tx, ty, swidth, sheight)
        time.sleep(1.5)
        red = None
        for _attempt in range(4):
            sw.key(s, "a", 0.3)
            sw.key(s, "ret", 0.3)
            end = time.time() + 60
            while time.time() < end:
                s.qmp.screendump(ppm)
                _w, _h, px = w.read_ppm(ppm)
                red = w.pixel(px, swidth, tx, ty)
                if red[0] > 120 and red[1] < 70 and red[2] < 70:
                    break
                time.sleep(0.5)
            if red[0] > 120 and red[1] < 70 and red[2] < 70:
                break
            sw.click(s, tx, ty, swidth, sheight)
            time.sleep(1.0)
        if not (red and red[0] > 120 and red[1] < 70 and red[2] < 70):
            fail(f"Xfce terminal did not change to red after QMP key (last={red})")
        qmp_evidence["keyboard"] = {"sample": [tx, ty], "rgb": list(red)}
        out(f"  PASS QMP keyboard reached the Xfce terminal: {red}")
        if w.save_png(ppm, os.path.join(BUILD, "dm-xfce-key.png")):
            out("  wrote build/dm-xfce-key.png")

        # Pointer proof: click the panel applications menu and require a
        # popup below the bar.  The menu is a real Xfce panel plugin window.
        menu_px = None
        for mx in (12, 24, 36):
            sw.click(s, mx, panel["y"] + panel["h"] // 2, swidth, sheight)
            time.sleep(1.5)
            s.qmp.screendump(ppm)
            _w, _h, px = w.read_ppm(ppm)
            probe_y = min(sheight - 1, panel["y"] + panel["h"] + 24)
            for probe_x in (24, 60, 120, 200):
                candidate = w.pixel(px, swidth, probe_x, probe_y)
                wp = w.pixel(px, swidth, wall_x, wall_y)
                if candidate != wp and candidate != panel_px and \
                        candidate != (0, 0, 0):
                    menu_px = candidate
                    break
            if menu_px:
                break
        if not menu_px:
            fail("QMP pointer click did not open the Xfce panel applications menu")
        qmp_evidence["pointer"] = {"menu_sample": list(menu_px)}
        out(f"  PASS QMP pointer opened the Xfce panel menu: {menu_px}")
        if w.save_png(ppm, os.path.join(BUILD, "dm-xfce-menu.png")):
            out("  wrote build/dm-xfce-menu.png")
        # Close the menu and re-focus the terminal.
        sw.click(s, tx, ty, swidth, sheight)
        time.sleep(0.8)

        lstart = len(s.serial.all)
        s.serial.send("run /bin/loginctl list-sessions")
        expect(s, b"LOGINCTL-SESSIONS count=1", lstart, 240)
        text = all_text(s)[lstart:]
        if b"user=ferrum" not in text or b"uid=1000" not in text:
            fail("loginctl did not show the ferrum uid 1000 X11 session: "
                 + repr(text[-3000:]))
        out("  PASS loginctl shows the Xfce uid 1000 X11 session")

        end = len(s.serial.all)
        sw.key(s, "q", 0.3)
        sw.key(s, "ret", 0.3)
        expect(s, b"XFCE-SESSION-EXIT status=0", end, 300)
        expect(s, b"SESSION-CLIENT-EXIT pid=", end, 300)
        expect(s, b"SESSION-DONE id=xfce status=0", end, 300)
        expect(s, b"DM-SESSION-END", end, 300)
        expect(s, b"DM-GREETER-RESTART", end, 300)
        expect(s, b"GREETER-READY", end, 900)
        text = all_text(s)[end:]
        m = re.search(rb"DM-SESSION-END pid=\d+ user=ferrum id=xfce code=(\d+)",
                      text)
        if not m or m.group(1) != b"0":
            fail("clean Xfce logout did not report code=0: "
                 + repr(text[-4000:]))
        out("  PASS Xfce logout released the session and returned to greeter")
        for attempt in range(30):
            try:
                swidth, sheight, power = greeter_pixels(s, "return")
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

        pstart = len(s.serial.all)
        sw.click(s, power[0] + power[2] // 2, power[1] + power[3] // 2,
                 swidth, sheight)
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
        with open(os.path.join(BUILD, "dm-xfce-serial.log"), "wb") as f:
            f.write(bytes(s.serial.all))
        write_evidence(disk, packages, qmp_evidence)
        out("DM-XFCE: PASS")
        return 0
    except Exception as exc:  # noqa: BLE001
        out(f"DM-XFCE: FAIL {exc}")
        if s is not None:
            try:
                tail = bytes(s.serial.all).decode("utf-8", "replace")
                with open(os.path.join(BUILD, "dm-xfce-serial.log"), "w",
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


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--keep", action="store_true")
    ap.add_argument("--stage", action="store_true",
                    help="development fallback: host-side package extraction")
    ap.add_argument("--image", default=None,
                    help="debug: reuse a prepared disk image")
    ap.add_argument("--rebuild-packages", action="store_true")
    args = ap.parse_args()
    open(LOG, "w").close()
    if not os.path.exists(FS_BASE):
        out("DM-XFCE: SKIP (build/ffs2.img missing; run make first)")
        return 2
    build_components(args.rebuild_packages)
    work = tempfile.mkdtemp(prefix="ferrum-dm-xfce-")
    try:
        if args.image:
            disk = args.image
            packages = []
        else:
            disk, packages = prepare_ffs2(work, args.stage)
        out(f"  work={work} disk={disk}")
        return run_gate(work, disk, args.stage, args.keep)
    finally:
        if not args.keep:
            shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    raise SystemExit(main())
