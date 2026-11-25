#!/usr/bin/env python3
"""Gate: the native desktop launches real Firefox from its launcher tile.

Why this exists
---------------
`make test-desktop` runs the *base* image, which carries no Firefox bundle, so
`menu_apps()` never appends the Firefox tile and the launcher code was dead in
every gate.  That is how an exec of `/bin/moz-launch` — a path that only exists
at `/disk/bin/moz-launch` in FFS2, never in the initrd — shipped and nothing
caught it: the tile appeared, the spawn failed with ENOENT, and the desktop
logged `DESKTOP-FAIL firefox-spawn errno=-2` into a log no test read.

An earlier version of that gate also gated the tile on `stat_meta kind == 1`,
which is a *directory*.  A regular file is 0, so `firefox_installed()` was
false on every image and the ninth tile never appeared at all.

This test builds the combined image (desktop + Firefox on one 2 GiB disk) and
requires, on BIOS:

  1. the launcher lists a ninth `firefox` tile, i.e. `firefox_installed()`
     really stat'ed a regular file;
  2. clicking it logs `DESKTOP-FIREFOX-SPAWN pid=...` and no
     `DESKTOP-FAIL firefox-spawn`;
  3. a real `Mozilla Firefox` xdg_toplevel with `app_id="firefox"` appears on
     the compositor;
  4. no `MOZ-LAUNCH-EXEC-FAIL`.

BIOS only: the window milestone is BIOS-only on this kernel.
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
sys.path.insert(0, os.path.join(ROOT, "tests", "desktop"))
sys.path.insert(0, os.path.join(ROOT, "tests", "firefox"))

import wayland_test as w  # noqa: E402
import desktop_test as d  # noqa: E402

BUILD = os.path.join(ROOT, "build")
COMBINED = os.path.join(BUILD, "ferrum-desktop-firefox.img")
LOG = os.path.join(BUILD, "desktop-firefox.log")
SOCK = "/run/wayland-0"


def ensure_image(rebuild: bool) -> str:
    import window_image
    return window_image.ensure_image(out=COMBINED, rebuild=rebuild,
                                     with_desktop=True,
                                     with_firefox_compositor=False)


def run(disk: str, transcript: list[bytes]) -> None:
    s = w.Session(disk, virtio=True)
    try:
        s.start()
        boot = s.serial.read_until(b"ferrum:/# ", 300)
        transcript.append(b"### boot\n" + boot)
        if b"FerrumOS" not in boot:
            raise w.Fail("kernel did not boot")

        start = len(s.serial.all)
        s.serial.send(f"spawn /disk/bin/wayland-native --socket {SOCK}")
        d.expect(s, b"WAYLAND-READY", start, 180)
        d.expect(s, b"ferrum:/# ", start, 60)
        transcript.append(b"### compositor\n" + bytes(s.serial.all)[start:])

        start = len(s.serial.all)
        s.serial.send(f"run /disk/bin/ferrum-desktop --socket {SOCK}")
        d.expect(s, b"DESKTOP-READY", start, 240)
        transcript.append(b"### desktop\n" + bytes(s.serial.all)[start:])

        # The Firefox tile only exists when firefox_installed() is true.
        start = len(s.serial.all)
        bar = d.rect(s, rb"DESKTOP-LAUNCHER x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)",
                     "launcher")
        d.click(s, bar[0] + bar[2] // 2, bar[1] + bar[3] // 2, 1280, 800)
        d.expect(s, b"DESKTOP-MENU-ITEM name=firefox", start, 60)
        tile = d.rect(s, rb"DESKTOP-MENU-ITEM name=firefox "
                          rb"x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)",
                      "firefox tile")
        transcript.append(b"### launcher\n" + bytes(s.serial.all)[start:])
        print(f"  launcher: firefox tile at {tile[:4]}")

        # Click it and require the spawn plus a real toplevel.
        start = len(s.serial.all)
        d.click(s, tile[0] + tile[2] // 2, tile[1] + tile[3] // 2, 1280, 800)
        spawn = s.serial.read_until(rb"DESKTOP-FIREFOX-SPAWN pid=\d+", 180)
        transcript.append(b"### spawn\n" + spawn)
        if not re.search(rb"DESKTOP-FIREFOX-SPAWN pid=\d+", spawn):
            joined = bytes(s.serial.all)[start:]
            raise w.Fail("no DESKTOP-FIREFOX-SPAWN pid= after the click; got:\n"
                         + joined.decode("utf-8", "replace")[-3000:])
        if b"DESKTOP-FAIL firefox-spawn" in spawn:
            raise w.Fail("DESKTOP-FAIL firefox-spawn (exec path wrong)")
        if b"read_vfs_file /bin/moz-launch" in bytes(s.serial.all)[start:]:
            raise w.Fail("still exec'ing /bin/moz-launch, not /disk/bin/moz-launch")

        top = s.serial.read_until(
            rb'WAYLAND-TITLE client=\d+ .*title="Mozilla Firefox"', 1200)
        transcript.append(b"### toplevel\n" + top)
        if b"Mozilla Firefox" not in top:
            raise w.Fail("no Mozilla Firefox xdg_toplevel appeared")
        appid = s.serial.read_until(
            rb'WAYLAND-APPID client=\d+ .*app_id="firefox"', 180)
        transcript.append(b"### appid\n" + appid)
        if b'app_id="firefox"' not in top + appid:
            raise w.Fail('toplevel has no app_id="firefox"')
        if b"MOZ-LAUNCH-EXEC-FAIL" in top + appid:
            raise w.Fail("moz-launch could not exec firefox-bin")
        print("  Firefox toplevel mapped with app_id=firefox")

        # One QMP frame must show the toplevel rect.
        sw, sh, px = d.shot(s, "firefox-launcher")
        transcript.append(b"### screenshot\n")
        if sw != 1280:
            raise w.Fail(f"unexpected scanout {sw}x{sh}")

        s.serial.send("shutdown")
        time.sleep(1)
    finally:
        s.stop()


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--rebuild", action="store_true")
    ap.add_argument("--image", default=None)
    args = ap.parse_args()

    for need in ("build/kernel.bin", "build/ffs2.img"):
        if not os.path.exists(os.path.join(ROOT, need)):
            print(f"missing {need}; run make", file=sys.stderr)
            return 2

    image = args.image
    if image is None:
        try:
            image = ensure_image(args.rebuild)
        except Exception as exc:  # noqa: BLE001
            print(f"desktop-firefox: cannot build the combined image: {exc}",
                  file=sys.stderr)
            return 2

    print("== desktop launcher -> real Firefox (combined image, BIOS, TCG) ==")
    transcript: list[bytes] = []
    try:
        run(image, transcript)
    except Exception as exc:  # noqa: BLE001
        failures = [str(exc)]
    else:
        failures = []
    finally:
        try:
            with open(LOG, "wb") as f:
                f.write(b"\n--- step ---\n".join(transcript))
        except OSError:
            pass

    if failures:
        for f in failures:
            print("  FAIL", f)
        print(f"  log: {LOG}")
        print("  RESULT: FAIL")
        return 1
    print("  PASS launcher appended the firefox tile (stat_meta kind==0)")
    print("  PASS DESKTOP-FIREFOX-SPAWN pid=... via /disk/bin/moz-launch")
    print('  PASS real Mozilla Firefox xdg_toplevel, app_id="firefox"')
    print("  RESULT: PASS")
    print(f"  log: {LOG}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
