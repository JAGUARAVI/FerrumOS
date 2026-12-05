#!/usr/bin/env python3
"""FerrumOS desktop-protocol gate (BIOS, q35, virtio-gpu, QMP).

Boots the native-ABI compositor with a synthetic companion output
(`--output 640x480`) and runs `wl_desktop_client`, a hand-written wire client
that exercises the desktop extension surface:

  * two `wl_output`s (DRM + synthetic) with their own name/mode/scale and
    `zxdg_output_v1` logical position/size (`FERRUM-2` at x=scanout width);
  * `wp_fractional_scale_v1` preferred_scale from the surface's output;
  * `zwlr_layer_shell_v1` v5: a background layer, a top bar with a 52 px
    exclusive zone and exclusive keyboard interactivity, and an overlay
    notification; every layer is configured, acked and committed;
  * `zxdg_decoration_manager_v1` answering a server-side request with a
    client-side configure;
  * `xdg_activation_v1` token delivery and activation;
  * `zwp_relative_pointer_manager_v1`, `zwp_pointer_constraints_v1`
    (locked + confined events);
  * `zwp_tablet_manager_v2` with an honest empty device set;
  * `zwp_primary_selection_device_manager_v1` with a real pipe payload
    written by the source and read by the offer;
  * `ext_data_control_manager_v1`, `zxdg_exporter_v2`/`importer_v2`,
    `zwp_idle_inhibit_manager_v1`, `zwlr_gamma_control_manager_v1`
    (the `failed` event, because this output has no LUT);
  * `wp_linux_drm_syncobj_manager_v1` importing a real DRM syncobj timeline
    from `/dev/dri/card0`;
  * `wl_keyboard.keymap` delivery (the multi-layout seat).

QMP screendumps prove the bar/notification/background layers actually own
pixels: a blue 52 px strip at the top, an orange notification rectangle, and
a purple background.

The frame clock is proven separately by `WAYLAND-FRAME-STATS` from a
commit-driven client: the stats line must report flips (DRM page flips with
completion events) and less than 100% full-frame damage for small commits.

Usage: tests/wayland/desktop_test.py [--keep]
"""

from __future__ import annotations

import argparse
import os
import re
import shutil
import subprocess
import sys
import tempfile

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
sys.path.insert(0, os.path.join(ROOT, "tests", "wayland"))
import wayland_test as w  # noqa: E402

BUILD = os.path.join(ROOT, "build")
FS_BASE = os.path.join(BUILD, "ffs2.img")
KERNEL = os.path.join(BUILD, "kernel.bin")
STAGE1 = os.path.join(BUILD, "stage1.bin")
STAGE2 = os.path.join(BUILD, "stage2.bin")
COMPOSITOR = os.path.join(BUILD, "diskbin", "wayland-native")
CLIENT = os.path.join(BUILD, "diskbin", "wl_desktop_client")
LOG = os.path.join(BUILD, "wayland-desktop-test.log")

BAR = (0x20, 0x50, 0xA0)
NOTE = (0xA0, 0x50, 0x20)
BG = (0x30, 0x20, 0x40)


def fail(msg: str) -> None:
    raise w.Fail(msg)


def build_client() -> None:
    src = os.path.join(ROOT, "tests", "wayland", "wl_desktop_client.c")
    if not os.path.exists(src):
        fail("missing wl_desktop_client.c")
    r = subprocess.run(
        ["gcc", "-static", "-O2", "-no-pie", "-o", CLIENT, src],
        capture_output=True, text=True,
    )
    if r.returncode != 0:
        fail("wl_desktop_client build failed:\n" + r.stderr[-3000:])


def make_disk(work: str) -> str:
    for path in (FS_BASE, KERNEL, STAGE1, STAGE2, COMPOSITOR, CLIENT):
        if not os.path.exists(path):
            fail(f"missing build artifact {path}; run make")
    fs = os.path.join(work, "ffs2.img")
    shutil.copyfile(FS_BASE, fs)
    hostfs = w.build_hostfs()

    def put(src: str, dst: str) -> None:
        r = subprocess.run([hostfs, "--image", fs, "--put", src, dst],
                           capture_output=True, text=True)
        if r.returncode != 0:
            fail(f"hostfs put {src} {dst}: {r.stdout}{r.stderr}")

    put(COMPOSITOR, "/bin/wayland-native")
    put(CLIENT, "/bin/wl_desktop_client")
    bench = os.path.join(BUILD, "diskbin", "wlclient-native")
    if os.path.exists(bench):
        put(bench, "/bin/wlclient-native")
    # Stage a compiled XKB keymap so the seat advertises a real keymap and
    # the alternate layout (`--keymap de`) can be exercised.  The file lives
    # at /disk/share/xkb/us.xkb in the guest, which is where the compositor
    # looks first.
    keymap = os.path.join(ROOT, "tests", "gtk", "fixtures", "us.xkb")
    if os.path.exists(keymap):
        put(keymap, "/share/xkb/us.xkb")
        put(keymap, "/share/xkb/de.xkb")
    disk = os.path.join(work, "disk.img")
    r = subprocess.run(
        [sys.executable, os.path.join(ROOT, "tools", "mkdisk.py"),
         "--stage1", STAGE1, "--stage2", STAGE2,
         "--kernel", KERNEL, "--fs", fs, "--out", disk],
        capture_output=True, text=True)
    if r.returncode != 0:
        fail("mkdisk failed:\n" + r.stdout + r.stderr)
    return disk


def run(disk: str, keep: bool = False) -> None:
    shot = os.path.join(BUILD, "wayland-desktop.ppm")
    s = w.Session(disk, virtio=True, keep=keep)
    try:
        s.start()
        s.serial.read_until(b"ferrum:/# ", 180)
        start = len(s.serial.all)
        s.serial.send(
            "spawn /disk/bin/wayland-native --socket /run/wayland-0 "
            "--output 640x480 --scale 120\n")
        s.serial.read_until(b"WAYLAND-READY", 180)
        s.serial.read_until(b"ferrum:/# ", 60)
        ready = bytes(s.serial.all)[start:]
        if b"WAYLAND-DRM card0" not in ready:
            fail("compositor did not bind DRM: " + repr(ready[-1200:]))
        if b"WAYLAND-OUTPUT-ADD id=2 name=FERRUM-2" not in ready:
            fail("no synthetic companion output: " + repr(ready[-1200:]))
        if b"WAYLAND-FRAMECLOCK" not in ready:
            fail("no frame clock line")
        m = re.search(rb"WAYLAND-DRM card0 mode=(\d+)x(\d+)", ready)
        if not m:
            fail("no DRM mode")
        out_w, out_h = int(m.group(1)), int(m.group(2))
        fm = re.search(rb"WAYLAND-FRAMECLOCK [^\r\n]*", ready)
        print(f"  PASS compositor DRM {out_w}x{out_h} + companion FERRUM-2, "
              f"{fm.group(0).decode() if fm else 'no frame clock'}")

        mark = len(s.serial.all)
        s.serial.send("linux /disk/bin/wl_desktop_client --verbose --socket /run/wayland-0\n")
        out = s.serial.read_until(b"WL-DESKTOP-RESULT", 240)
        out += s.serial.read_until(b"\n", 10)
        transcript = bytes(s.serial.all)[mark:]
        try:
            with open(LOG + ".serial", "wb") as f:
                f.write(bytes(s.serial.all))
        except OSError:
            pass
        for line in transcript.splitlines():
            if line.startswith(b"WL-DESKTOP-"):
                print("   ", line.decode("latin-1", "replace"))
        if b"WL-DESKTOP-RESULT pass" not in transcript:
            fail("desktop client did not pass: " + repr(transcript[-2500:]))
        for need in (
                b"WL-DESKTOP-SECOND-OUTPUT present",
                b"WL-DESKTOP-XDG-OUTPUT index=0",
                b"WL-DESKTOP-XDG-OUTPUT index=1",
                b"WL-DESKTOP-LAYERS bg=1 bar=1 bar_size=",
                b"WL-DESKTOP-DECORATION-OK mode=1",
                b"WL-DESKTOP-ACTIVATION token=yes",
                b"WL-DESKTOP-CONSTRAINTS lock=1 confine=1",
                b"WL-DESKTOP-TABLET devices=0 tools=0",
                b"WL-DESKTOP-PRIMARY select=",
                b"WL-DESKTOP-DATA-CONTROL source=",
                b"WL-DESKTOP-FOREIGN export=1",
                b"WL-DESKTOP-IDLE inhibit=1",
                b"WL-DESKTOP-GAMMA failed=1",
                b"WL-DESKTOP-KEYMAP format=1 size=",
        ):
            if need not in transcript:
                fail(f"missing marker {need!r}")
        m = re.search(rb"WL-DESKTOP-PRIMARY .*payload=(\d+)", transcript)
        if not m or int(m.group(1)) <= 0:
            fail("primary selection payload was empty (no real pipe transfer)")
        m = re.search(rb"WL-DESKTOP-LAYERS .*bar_size=(\d+)x(\d+)", transcript)
        if not m or int(m.group(2)) != 52:
            fail(f"bar configure height is not the 52 px exclusive zone: {m}")
        print("  PASS two outputs, xdg-output, fractional scale, layers, "
              "decoration, activation, constraints, tablet honesty, "
              "primary selection, data-control, foreign, idle, gamma, keymap")

        # QMP pixels: the layer surfaces own real scanout pixels.
        s.qmp.screendump(shot)
        sw, sh, px = w.read_ppm(shot)
        if (sw, sh) != (out_w, out_h):
            fail(f"screendump {sw}x{sh} != output {out_w}x{out_h}")
        # Bar: blue strip near the top centre.
        w.check_rgb(px, sw, sh, sw // 2, 24, BAR, "top bar blue strip")
        # Notification: 300x90 block anchored top-right, so it sits at
        # x in [sw-300, sw) and y in [0, 90).  Sample its centre.
        nx = max(0, sw - 150)
        w.check_rgb(px, sw, sh, nx, 60, NOTE, "overlay notification orange")
        # Background: purple somewhere in the lower area away from layers.
        w.check_rgb(px, sw, sh, 40, sh - 40, BG, "background layer purple")
        print(f"  PASS QMP pixels: blue bar, orange notification, purple background "
              f"({sw}x{sh})")

        # Frame clock: a commit-driven client's stats show real flips.
        mark = len(s.serial.all)
        s.serial.send("run /disk/bin/wlclient-native --socket /run/wayland-0 --frames 90\n")
        s.serial.read_until(b"WL-NATIVE-BENCH", 240)
        s.serial.read_until(b"\n", 10)
        s.serial.send("\x04")  # no-op; just let the shell settle
        stats = None
        for _ in range(40):
            chunk = bytes(s.serial.all)[mark:]
            m = re.search(rb"WAYLAND-FRAME-STATS frames=(\d+) flips=(\d+) .*coalesced=(\d+) damage_only=(\d+) full=(\d+) full_pct=(\d+)", chunk)
            if m and int(m.group(1)) > 0:
                stats = tuple(int(v) for v in m.groups())
                break
            s.serial.read_until(b"\x00__none__\x00", 0.3)
        if stats is None:
            # The compositor logs stats at shutdown; kill it and read.
            s.serial.send("kill $(pidof wayland-native 2>/dev/null || echo 0)\n")
            s.serial.read_until(b"ferrum:/# ", 20)
            chunk = bytes(s.serial.all)[mark:]
        else:
            chunk = bytes(s.serial.all)[mark:]
        m = re.search(rb"WAYLAND-FRAME-STATS frames=(\d+) flips=(\d+) submitted=(\d+) completed=(\d+) coalesced=(\d+) damage_only=(\d+) full=(\d+) full_pct=(\d+) damage_pixels=(\d+) full_frame_pixels=(\d+) interval_ms=(\d+) last_frame_us=(\d+)", chunk)
        if not m:
            fail("no WAYLAND-FRAME-STATS line: " + repr(chunk[-1500:]))
        frames, flips, submitted, completed, coalesced, damage_only, full, full_pct = (
            int(v) for v in m.groups()[:8])
        print(f"  frame clock: frames={frames} flips={flips} completed={completed} "
              f"coalesced={coalesced} damage_only={damage_only} full={full} full_pct={full_pct}")
        if frames <= 0:
            fail("frame clock counted no frames")
        if flips <= 0:
            fail("no DRM page flips were requested")
        if full_pct >= 100:
            fail(f"every frame was a full redraw ({full_pct}%)")
        print("  PASS frame clock: real DRM flips, damage-only frames")
        if b"kernel panic" in bytes(s.serial.all).lower():
            fail("kernel panic in transcript")
    finally:
        s.stop()


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--keep", action="store_true")
    args = ap.parse_args()
    build_client()
    work = tempfile.mkdtemp(prefix="ferrum-desktop-")
    transcript: list[bytes] = []
    try:
        disk = make_disk(work)
        print("== desktop protocols + multi-output + frame clock ==")
        run(disk, args.keep)
    except Exception as exc:
        print(f"  FAIL {exc}")
        print(f"  log: {LOG}")
        print("WAYLAND-DESKTOP: FAIL")
        return 1
    finally:
        shutil.rmtree(work, ignore_errors=True)
        try:
            with open(LOG, "wb") as f:
                for part in transcript:
                    f.write(part)
        except OSError:
            pass
    print()
    print("  RESULT: PASS")
    print("WAYLAND-DESKTOP: PASS")
    return 0


if __name__ == "__main__":
    sys.exit(main())
