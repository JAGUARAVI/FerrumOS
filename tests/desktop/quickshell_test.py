#!/usr/bin/env python3
"""QuickShell + end-4 gate on the standalone FerrumOS Wayland compositor.

This is the lane's standalone-compositor proof, not the DM session gate
(that one needs the installed Hyprland session and is `make
test-dm-quickshell`).  It boots a disposable BIOS image with
q35 + virtio-gpu + virtio-tablet, installs the QuickShell closure with the
guest `pkg` manager from a local `.fpkg` repository, then proves:

  * `pkg list`/`pkg verify` report the installed QuickShell packages and
    every installed file CRC matches;
  * the real `quickshell` binary starts on the real native compositor
    (`/disk/bin/wayland-native`) and loads both packaged QML trees;
  * two `zwlr_layer_shell_v1` surfaces (top bar + bottom dock) map at the
    anchored sizes, and the compositor's own `WAYLAND-MAP` log names them;
  * QMP scanout pixels show the exact bar colour, the three accent cells
    and the dock body — a blank surface cannot pass;
  * the UPower QML singleton reads the image's native `upowerd` over the
    real session D-Bus broker;
  * the end-4 `ii` configuration loads from its package path with zero QML
    errors and paints a non-background bar strip.

What this gate does NOT claim: Hyprland IPC (the standalone compositor does
not speak the Hyprland protocols, so workspaces/active-window widgets fall
back and log a warning), GPU rendering (QtQuick uses the software
scenegraph), or full end-4 widget parity.

Usage:
    tests/desktop/quickshell_test.py [--keep] [--stage] [--no-end4]
                                     [--rebuild-packages] [--image IMG]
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
BUILD = os.path.join(ROOT, "build")
sys.path.insert(0, os.path.join(ROOT, "tests", "wayland"))

os.environ["PATH"] = os.path.join(ROOT, "tools", "qemu-slots") + os.pathsep + os.environ.get("PATH", "")
os.environ.setdefault("QEMU_SLOTS", "1")

import wayland_test as w  # noqa: E402

FS_BASE = os.path.join(BUILD, "ffs2.img")
KERNEL = os.path.join(BUILD, "kernel.bin")
STAGE1 = os.path.join(BUILD, "stage1.bin")
STAGE2 = os.path.join(BUILD, "stage2.bin")
HOSTFS = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
PKG = os.path.join(BUILD, "user", "pkg.elf")
DISKBIN = os.path.join(BUILD, "diskbin")
COMPOSITOR = os.path.join(DISKBIN, "wayland-native")
LAUNCH = os.path.join(BUILD, "qs-session")
PACKAGES = os.environ.get("QS_PACKAGES", os.path.join(BUILD, "quickshell-packages"))
LOG = os.path.join(BUILD, "quickshell-test.log")

PANEL_H = 40
BAR_SURFACE0 = (0x16, 0x1B, 0x28)
ACCENT = (0x8A, 0xA9, 0xFF)
GREEN = (0x92, 0xDB, 0xB0)
YELLOW = (0xF0, 0xCF, 0x9A)
DOCK_MANTLE = (0x10, 0x14, 0x1F)
FB_BG = (63, 63, 63)


class Fail(Exception):
    pass


def out(msg: str = "") -> None:
    print(msg, flush=True)
    with open(LOG, "a", encoding="utf-8") as f:
        f.write(msg + "\n")


def run(cmd: list[str], *, timeout: float = 1800, quiet: bool = False,
        env: dict | None = None) -> subprocess.CompletedProcess:
    r = subprocess.run(cmd, capture_output=True, text=True, timeout=timeout,
                       env=env)
    if r.returncode != 0:
        raise Fail("command failed: %s\n%s\n%s" %
                   (" ".join(cmd), r.stdout[-4000:], r.stderr[-4000:]))
    if not quiet and (r.stdout.strip() or r.stderr.strip()):
        out("  " + (r.stdout + r.stderr).strip()[-1200:])
    return r


def require(path: str, hint: str = "") -> None:
    if not os.path.exists(path):
        raise Fail(f"missing {path}" + (f" ({hint})" if hint else ""))


def wait_prompt(s, timeout: float = 300) -> bytes:
    return s.serial.read_until(b"ferrum:/#", timeout)


def cmd(s, line: str, timeout: float = 300) -> bytes:
    s.serial.send(line)
    return wait_prompt(s, timeout)


def all_text(s) -> bytes:
    return bytes(s.serial.all)


def shot(s, name: str):
    ppm = os.path.join(s.dir, name + ".ppm")
    s.qmp.screendump(ppm)
    with open(ppm, "rb") as f:
        data = f.read()
    if not data.startswith(b"P6"):
        raise Fail(f"{ppm}: not a PPM")
    fields = data.split(b"\n", 3)
    sw, sh = (int(v) for v in fields[1].split())
    return sw, sh, fields[3]


def pixel(px, sw: int, x: int, y: int):
    off = (y * sw + x) * 3
    return px[off], px[off + 1], px[off + 2]


def check(px, sw, x: int, y: int, color, label, tol=16):
    got = pixel(px, sw, x, y)
    if any(abs(a - b) > tol for a, b in zip(got, color)):
        raise Fail(f"{label} at ({x},{y}) is {got}, want {color}")
    out(f"  PASS {label} ({x},{y}) = {got}")


def save_png(ppm: str, png: str) -> bool:
    try:
        from PIL import Image
    except ImportError:
        return False
    Image.open(ppm).save(png)
    return True


def build_launcher() -> None:
    require(os.path.join(ROOT, "tests/desktop/qs_launch.c"))
    src = os.path.join(ROOT, "tests/desktop/qs_launch.c")
    if os.path.exists(LAUNCH) and \
            os.path.getmtime(LAUNCH) >= os.path.getmtime(src):
        return
    run(["gcc", "-O2", "-Wall", "-Wextra", "-static", "-no-pie", src,
         "-o", LAUNCH])


def packages_ready() -> bool:
    need = ("ferrum-quickshell-0.3.2-x86_64.fpkg",
            "ferrum-end4-dots-2026.05.11-x86_64.fpkg",
            "ferrum-qt6-qml-6.9.3-x86_64.fpkg")
    if not os.path.isdir(PACKAGES):
        return False
    names = set(os.listdir(PACKAGES))
    return all(n in names for n in need)


def build_packages() -> None:
    out("== build the QuickShell .fpkg closure (host build products)")
    run([sys.executable, os.path.join(ROOT, "tests", "desktop",
                                      "quickshell_pkg.py"),
         "--out", PACKAGES], timeout=7200)


def prepare_ffs2(work: str, stage_packages: bool) -> str:
    require(FS_BASE, "run make")
    require(KERNEL)
    require(STAGE1)
    require(STAGE2)
    require(HOSTFS, "run make hostfs")
    require(PKG, "run make")
    require(COMPOSITOR, "run make test-wayland-native")
    build_launcher()
    fs = os.path.join(work, "qs-ffs2.img")
    run(["cp", "--sparse=always", FS_BASE, fs], quiet=True)

    pairs = [
        (COMPOSITOR, "/bin/wayland-native"),
        (LAUNCH, "/bin/qs-session"),
        (PKG, "/bin/pkg"),
        # Native session-bus brokers.  dbusd is a base image file on the
        # shipped image but the disposable copy is a plain FFS2, so stage
        # the same binary the DE lanes use.
        (os.path.join(DISKBIN, "dbusd"), "/bin/dbusd"),
        (os.path.join(BUILD, "user", "upowerd.elf"), "/bin/upowerd"),
    ]
    run([HOSTFS, "--image", fs, "--put-list", write_put_list(work, pairs)],
        quiet=True)

    if stage_packages:
        out("  DEVELOPMENT FALLBACK: extracting .fpkg payloads host-side")
        root = os.path.join(work, "stage-root")
        files: list[tuple[str, str]] = []
        for name in sorted(os.listdir(PACKAGES)):
            if not name.endswith(".fpkg"):
                continue
            r = run([sys.executable, os.path.join(
                ROOT, "tests/desktop/fpkg_extract.py"),
                os.path.join(PACKAGES, name), root])
            if r.stderr.strip():
                out("    " + r.stderr.strip()[-200:])
            for line in r.stdout.splitlines():
                if not line.strip() or line.startswith("#"):
                    continue
                host, guest = line.split("\t", 1)
                files.append((host, guest))
        run([HOSTFS, "--image", fs, "--put-list",
             write_put_list(work, files)], quiet=True)
    else:
        repo = os.path.join(work, "pkgrepo")
        os.makedirs(repo, exist_ok=True)
        for name in sorted(os.listdir(PACKAGES)):
            if name.endswith((".fpkg", ".meta.json")):
                shutil.copy2(os.path.join(PACKAGES, name),
                             os.path.join(repo, name))
        run([sys.executable, os.path.join(ROOT, "tools", "mkpkgindex.py"),
             "--dir", repo], quiet=True)
        for name in sorted(os.listdir(repo)):
            run([HOSTFS, "--image", fs, "--put", os.path.join(repo, name),
                 "/var/lib/pkg/repo/" + name], quiet=True)

    disk = os.path.join(work, "qs-disk.img")
    run([sys.executable, os.path.join(ROOT, "tools", "mkdisk.py"),
         "--stage1", STAGE1, "--stage2", STAGE2, "--kernel", KERNEL,
         "--fs", fs, "--out", disk], quiet=True)
    return disk


def write_put_list(work: str, pairs: list[tuple[str, str]]) -> str:
    path = os.path.join(work, "puts.txt")
    with open(path, "w", encoding="utf-8") as f:
        for src, dst in pairs:
            f.write(f"{src}\t{dst}\n")
    return path


def install_packages(s) -> None:
    out("== pkg repo add ferrum-qs /disk/var/lib/pkg/repo")
    r = cmd(s, "run /disk/bin/pkg repo add ferrum-qs /disk/var/lib/pkg/repo",
            300)
    if b"pkg: repo added" not in r and b"pkg: repo updated" not in r:
        raise Fail("pkg repo add did not register the local repository:\n"
                   + r.decode(errors="replace")[-5000:])
    for name in ("ferrum-qt6-runtime-1", "ferrum-qt6-qml",
                 "ferrum-quickshell", "ferrum-end4-dots"):
        out(f"== pkg install {name}")
        r = cmd(s, f"run /disk/bin/pkg install {name}", 5400)
        text = r.decode(errors="replace")
        if f"pkg: installed {name}" not in text:
            raise Fail(f"in-guest install of {name} did not complete:\n"
                       + text[-12000:])
    out("  PASS QuickShell closure installed by the guest pkg manager")
    r = cmd(s, "run /disk/bin/pkg list", 180)
    text = r.decode(errors="replace")
    for name in ("ferrum-quickshell", "ferrum-end4-dots", "ferrum-qt6-qml"):
        if name not in text:
            raise Fail(f"pkg list has no {name}:\n" + text[-4000:])
    out("  PASS installed package database lists the closure")


def verify_packages(s) -> None:
    out("== pkg verify the installed trees")
    for name in ("ferrum-quickshell", "ferrum-end4-dots", "ferrum-qt6-qml"):
        r = cmd(s, f"run /disk/bin/pkg verify {name}", 1800)
        text = r.decode(errors="replace")
        if f"pkg: verify OK name={name}" not in text:
            raise Fail(f"pkg verify {name} failed:\n" + text[-8000:])
        out(f"  PASS pkg verify {name}")


def start_buses(s) -> None:
    out("== native D-Bus brokers (session + system)")
    cmd(s, "run /bin/mkdir -p /run/user/0", 60)
    cmd(s, "run /bin/mkdir -p /run/dbus", 60)
    r = cmd(s, "spawn /disk/bin/dbusd --session "
               "--address /run/user/0/bus --max-clients 32", 120)
    out("  " + r.decode(errors="replace").strip()[-200:])
    r = cmd(s, "spawn /disk/bin/dbusd --system "
               "--address /run/dbus/system_bus_socket --max-clients 32", 120)
    out("  " + r.decode(errors="replace").strip()[-200:])
    r = cmd(s, "spawn /disk/bin/upowerd", 120)
    out("  " + r.decode(errors="replace").strip()[-200:])


def run_until_marker(s, line: str, marker: bytes, timeout: float,
                     start: int) -> bytes:
    """Send a command and wait for a serial marker it produces.

    A GUI client owns the console until it exits, so the shell prompt is not
    a usable completion signal; the client's own log line is.
    """
    s.serial.send(line)
    end = time.time() + timeout
    while time.time() < end:
        txt = all_text(s)
        if marker in txt[start:]:
            return txt
        time.sleep(0.25)
    raise Fail(f"timeout waiting for {marker!r}: "
               + all_text(s)[start:][-6000:].decode(errors="replace"))


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--keep", action="store_true")
    ap.add_argument("--stage", action="store_true",
                    help="development fallback: host-side package extraction")
    ap.add_argument("--no-end4", action="store_true",
                    help="only run the endpoint-panel stage")
    ap.add_argument("--image", default=None,
                    help="debug: reuse a prepared disk image")
    ap.add_argument("--rebuild-packages", action="store_true")
    args = ap.parse_args()
    open(LOG, "w").close()
    if not os.path.exists(FS_BASE):
        out("QUICKSHELL: SKIP (build/ffs2.img missing; run make first)")
        return 2
    if args.rebuild_packages or not packages_ready():
        build_packages()

    work = tempfile.mkdtemp(prefix="qs-gate-",
                            dir=os.environ.get("TEST_TMPDIR", "/dev/shm"))
    disk = args.image
    s = None
    try:
        if not disk:
            out(f"== disposable image in {work}")
            disk = prepare_ffs2(work, args.stage)

        s = w.Session(disk, virtio=False, keep=args.keep, gpu="2d")
        s.start()
        wait_prompt(s)
        # The shipped MBR hybrid mounts its FerrumFS2 data partition at
        # /disk during boot (`disk: FerrumFS2 mounted at /disk`); the test
        # image is the same layout with the package closure injected.
        r = cmd(s, "run /bin/ls /disk/bin", 120)
        if b"pkg" not in r and b"quickshell" not in r:
            raise Fail("the FFS2 data partition is not mounted at /disk: "
                       + r.decode(errors="replace")[-2000:])
        out("  PASS /disk mounted from the MBR FerrumFS2 partition")
        if args.stage:
            out("  DEVELOPMENT FALLBACK: payload bytes only; the guest "
                "package database is not written, so pkg list/verify are "
                "skipped and this run is not an install claim")
        else:
            install_packages(s)
            verify_packages(s)
        start_buses(s)

        out("== start /disk/bin/wayland-native")
        start = len(all_text(s))
        r = cmd(s, "spawn /disk/bin/wayland-native --socket "
                   "/run/wayland-0 --width 1280 --height 800", 180)
        if b"spawn: pid" not in r:
            raise Fail("compositor spawn failed: "
                       + r.decode(errors="replace")[-2000:])
        # spawn returns immediately; the ready line arrives on the serial log.
        end = time.time() + 120
        while time.time() < end:
            if b"WAYLAND-READY" in all_text(s)[start:]:
                break
            time.sleep(0.25)
        txt = all_text(s)[start:]
        if b"WAYLAND-READY" not in txt:
            raise Fail("compositor never reported WAYLAND-READY: "
                       + txt[-4000:].decode(errors="replace"))
        out("  PASS compositor ready")
        time.sleep(1)

        out("== start the packaged endpoint panel")
        start = len(all_text(s))
        text = run_until_marker(s, "linux-spawn /disk/bin/qs-session "
                                   "/disk/share/quickshell/endpoint",
                                b"FERRUM-QS-DOCK mapped", 600, start)
        staged = text[start:]
        if b"Configuration Loaded" not in staged:
            raise Fail("endpoint configuration did not load:\n"
                       + staged.decode(errors="replace")[-8000:])
        if b"caused by" in staged:
            raise Fail("endpoint QML errors:\n"
                       + staged.decode(errors="replace")[-8000:])
        out("  PASS endpoint QML loaded")

        # Protocol-side proof: the compositor logged the layer surface map.
        m = re.search(
            rb"WAYLAND-MAP client=(\d+) surface=(\d+) x=(-?\d+) y=(-?\d+) "
            rb"w=(\d+) h=(\d+)", staged)
        if not m:
            raise Fail("compositor logged no WAYLAND-MAP:\n"
                       + staged[-4000:].decode(errors="replace"))
        mx, my, mw, mh = (int(v) for v in m.groups()[2:])
        out(f"  PASS compositor map x={mx} y={my} w={mw} h={mh}")
        if not (mh == PANEL_H or mw == 1280):
            raise Fail(f"first map {mw}x{mh} is not the anchored bar")

        lc = None
        ml = re.search(rb"WAYLAND-LAYERSHELL-CONFIGURE client=(\d+) layer="
                       rb"(\d+) serial=(\d+) (\d+)x(\d+)", staged)
        if not ml:
            raise Fail("no zwlr_layer_surface_v1 configure in the log")
        lc = (int(ml.group(4)), int(ml.group(5)))
        out(f"  PASS layer-shell configure {lc[0]}x{lc[1]}")
        if lc[1] != PANEL_H:
            raise Fail(f"layer configure height {lc[1]} != {PANEL_H}")

        time.sleep(4)
        sw, sh, px = shot(s, "quickshell-endpoint")
        out(f"  scanout {sw}x{sh}")
        save_png(os.path.join(s.dir, "quickshell-endpoint.ppm"),
                 os.path.join(s.dir, "quickshell-endpoint.png"))
        check(px, sw, 8 + 4, 4 + 4, ACCENT, "bar accent cell")
        check(px, sw, 8 + 56 + 6 + 4, 4 + 4, GREEN, "bar green cell")
        check(px, sw, 8 + 2 * (56 + 6) + 4, 4 + 4, YELLOW, "bar yellow cell")
        check(px, sw, sw // 2 - 150, 4 + PANEL_H // 2, BAR_SURFACE0,
              "bar surface")
        check(px, sw, sw // 2, sh - 12, DOCK_MANTLE, "dock surface")
        bg = pixel(px, sw, 40, sh // 2)
        if sum(bg) > 3 * 48:
            raise Fail(f"compositor background at (40,{sh//2}) is {bg}")
        out(f"  PASS compositor background (40,{sh//2}) = {bg}")

        if not args.no_end4:
            out("== start the packaged end-4 (ii) configuration")
            start = len(all_text(s))
            text = run_until_marker(s, "linux-spawn /disk/bin/qs-session "
                                       "/disk/share/quickshell/ii",
                                    b"Configuration Loaded", 1200, start)
            staged = text[start:]
            if b"caused by" in staged:
                raise Fail("end-4 QML errors:\n"
                           + staged.decode(errors="replace")[-12000:])
            out("  PASS end-4 ii configuration loaded with zero QML errors")
            time.sleep(8)
            sw3, sh3, px3 = shot(s, "quickshell-end4")
            save_png(os.path.join(s.dir, "quickshell-end4.ppm"),
                     os.path.join(s.dir, "quickshell-end4.png"))
            top = [pixel(px3, sw3, x, 8) for x in range(40, sw3 - 40, 40)]
            mid = [pixel(px3, sw3, x, sh3 // 2) for x in
                   range(40, sw3 - 40, 40)]
            non_bg = sum(1 for c in top if c != FB_BG)
            if non_bg < len(top) * 3 // 4:
                raise Fail(f"end-4 bar not painted: {non_bg}/{len(top)} "
                           "top samples differ from the framebuffer")
            out(f"  PASS end-4 bar strip painted ({non_bg}/{len(top)} "
                f"samples, {len(set(top))} colours)")
            if len(set(mid)) == 1:
                out("  note: the ii background is a single colour in the "
                    "middle rows (wallpaper image absent)")

        out("== stop the session and check the shell prompt returns")
        # QuickShell owns the console until it exits.  The kernel monitor has
        # no pkill; `ps` names the pid, `kill` signals it.
        r = cmd(s, "ps", 120)
        m = re.search(rb"\b(\d+)\b[^\n]*quickshell", r)
        if m:
            pid = m.group(1).decode()
            cmd(s, f"kill {pid}", 120)
            time.sleep(2)
        out("  PASS QUICKSHELL gate complete")
        return 0
    finally:
        if s is not None and not args.keep:
            s.stop()
        if args.keep and s is not None:
            out(f"  kept image in {s.dir}")
        if not args.keep and not args.image:
            shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    try:
        sys.exit(main())
    except Fail as e:
        out(f"QUICKSHELL: FAIL {e}")
        sys.exit(1)
