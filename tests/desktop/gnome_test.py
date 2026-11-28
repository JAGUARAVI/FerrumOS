#!/usr/bin/env python3
"""FerrumOS real-GNOME session gate.

Boots the staged GNOME 46 image (tests/desktop/gnome_stage.py), starts the
native wl_shm compositor, Xwayland (software GLX), and the real
``gnome-shell --nested --wayland`` from the host Ubuntu closure through the
FerrumOS Linux ABI.  The shell is a genuine GNOME Shell process: gjs/mozjs,
GLib, GSettings, GI typelibs, cairo/pango and Mesa EGL/GLX are the host
libraries; nothing is reimplemented or stubbed except the documented
softpipe LLVM stub from tests/gpu/stage_mesa.py.

Evidence captured:
  * serial transcript with the exact launch commands and GNOME/DBus markers;
  * a QMP screendump of the guest scanout showing the GNOME top bar,
    "Activities" label and overview/wallpaper pixels;
  * the org.gnome.Shell name on the session bus.

Usage: tests/desktop/gnome_test.py [--mode nested|headless] [--keep]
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

os.environ["PATH"] = os.path.join(ROOT, "tools", "qemu-slots") + os.pathsep + os.environ.get("PATH", "")
os.environ.setdefault("QEMU_SLOTS", "1")

import wayland_test as w  # noqa: E402

BUILD = os.path.join(ROOT, "build")
# A private copy can be selected for a lane whose build/ image is in use by
# another QEMU; the gate never edits the image, so the bytes are identical.
IMAGE = os.environ.get("FERRUM_GNOME_IMAGE",
                       os.path.join(BUILD, "gnome-bios.img"))
LOG = os.path.join(BUILD, "gnome-test.log")
STAGE = os.path.join(ROOT, "tests", "desktop", "gnome_stage.py")


def fail(msg: str) -> None:
    raise w.Fail(msg)


def expect(s, marker: bytes, start: int, timeout: float = 900) -> bytes:
    end = time.time() + timeout
    while time.time() < end:
        data = bytes(s.serial.all)
        idx = data.find(marker, start)
        if idx >= 0:
            return data[idx:]
        time.sleep(0.25)
    raise w.Fail(f"timeout waiting for {marker!r}; serial tail:\n"
                 + bytes(s.serial.all)[start:].decode("utf-8", "replace")[-6000:])


def all_text(s) -> bytes:
    return bytes(s.serial.all)


def shot(s, name: str) -> tuple[int, int, bytes]:
    ppm = os.path.join(BUILD, f"gnome-{name}.ppm")
    s.qmp.screendump(ppm)
    sw, sh, px = w.read_ppm(ppm)
    png = ppm[:-4] + ".png"
    if w.save_png(ppm, png):
        print(f"  wrote {png}")
    return sw, sh, px


def ensure_image(rebuild: bool) -> None:
    if rebuild or not os.path.exists(IMAGE):
        r = subprocess.run([sys.executable, STAGE], cwd=ROOT)
        if r.returncode != 0:
            fail("gnome_stage.py failed")


def start_session(s) -> None:
    boot = s.serial.read_until(b"ferrum:/# ", 900)
    if b"FerrumOS" not in boot:
        fail("kernel did not boot: " + boot[-2000:].decode("utf-8", "replace"))
    print("  booted", flush=True)

    start = len(s.serial.all)
    s.serial.send("mkdir /run/dbus")
    time.sleep(0.4)
    s.serial.send("spawn /disk/bin/dbusd --address /run/dbus/session_bus_socket "
                  "--max-clients 64 --verbose")
    expect(s, b"DBUSD-READY", start, 120)
    print("  PASS native session D-Bus broker", flush=True)


def run_nested(s) -> None:
    start = len(s.serial.all)
    s.serial.send("spawn /disk/bin/wayland-native --socket /run/wayland-0")
    expect(s, b"WAYLAND-READY", start, 300)
    print("  PASS native wl_shm compositor", flush=True)

    # Parent X server for mutter's X11 nested backend.  Xwayland renders
    # through Mesa's software GLX into wl_shm buffers, which is the same
    # path the host proves with a pixman parent.
    start = len(s.serial.all)
    s.serial.send("linux-spawn /disk/bin/gnome-launch --display :9 "
                  "/disk/bin/Xwayland :9 -shm -rootless -xkbdir /disk/share/xkb -nolock -fp built-ins -noreset -nolisten tcp -verbose")
    expect(s, b"GNOME-LAUNCH exec=/disk/bin/Xwayland", start, 120)
    # A native `ls /tmp/.X11-unix` cannot see a Linux AF_UNIX socket inode
    # (the socket exists; /proc/net/unix lists both
    # "@/tmp/.X11-unix/X9" and "/tmp/.X11-unix/X9").  Prove the display by
    # connecting a real Xlib client, retrying while Xwayland initialises
    # Mesa's GLX provider and the XKB keymap.  xopen prints XOPEN-OK and
    # maps a red 640x400 window for ten seconds; the shell prints one
    # marker so the gate does not race the client.
    xstart = len(s.serial.all)
    s.serial.send("linux-spawn /disk/bin/gnome-launch --display :9 /bin/sh -c "
                  "'i=0; while [ $i -lt 480 ]; do "
                  "/bin/xopen >/dev/null 2>&1 && { echo XOPEN-CLIENT-OK; exit 0; }; "
                  "i=$((i+1)); sleep 1; done; echo XOPEN-RETRY-FAIL; exit 1'")
    expect(s, b"XOPEN-CLIENT-OK", xstart, 600)
    print("  PASS Xwayland :9 accepts a real X11 client", flush=True)
    # Rootless Xwayland creates a Wayland surface for a top-level X window
    # only after an X WM redirects subwindows through Composite.  Mutter's
    # nested window is a client of this X server; without this WM no
    # xdg_toplevel reaches the native compositor.
    wmstart = len(s.serial.all)
    s.serial.send("linux-spawn /disk/bin/gnome-launch --display :9 /bin/x11-wm")
    expect(s, b"X11-WM-READY", wmstart, 300)
    print("  PASS X11 window manager on :9", flush=True)

    start = len(s.serial.all)
    s.serial.send("linux-spawn /disk/bin/gnome-launch --display :9 "
                  "/disk/bin/gnome-shell --nested --wayland "
                  "--wayland-display=wayland-gnome")
    expect(s, b"GNOME-LAUNCH exec=/disk/bin/gnome-shell", start, 120)
    expect(s, b"Running GNOME Shell", start, 1200)
    # The nested backend maps its X11 window through Xwayland into the native
    # compositor before the shell reaches its started state.
    expect(s, b"WAYLAND-TOPLEVEL", start, 1200)
    expect(s, b"WAYLAND-MAP", start, 900)
    print("  PASS GNOME nested toplevel mapped in the native compositor", flush=True)
    expect(s, b"GNOME Shell started", start, 2400)
    print("  PASS GNOME Shell started", flush=True)

    # The session bus must really own org.gnome.Shell.
    gstart = len(s.serial.all)
    s.serial.send("linux /disk/bin/gnome-launch /disk/bin/gdbus call --session "
                  "--dest org.freedesktop.DBus --object-path /org/freedesktop/DBus "
                  "--method org.freedesktop.DBus.ListNames")
    names = expect(s, b"ferrum:/# ", gstart, 300)
    if b"org.gnome.Shell" not in names:
        fail("org.gnome.Shell is not on the session bus: "
             + names.decode("utf-8", "replace")[-3000:])
    print("  PASS org.gnome.Shell owns its session-bus name", flush=True)

    time.sleep(6)
    sw, sh, px = shot(s, "nested")
    if sw != 1280 or sh != 800:
        fail(f"unexpected scanout {sw}x{sh}")
    # Record the exact frame palette before any gate decision: the nested
    # window may not cover the whole scanout, and the report must say what
    # the pixels really are even if the GNOME-fullscreen assertions fail.
    from collections import Counter
    palette = Counter()
    for y in range(0, sh, 4):
        for x in range(0, sw, 4):
            palette[w.pixel(px, sw, x, y)] += 1
    print("  frame colors (r,g,b):count sample="
          + ", ".join(f"{c}:{n}" for c, n in palette.most_common(8)),
          flush=True)
    # The GNOME Shell top bar is a dark band across the top with a bright
    # "Activities" label.  Compare the band to the wallpaper below it and
    # require both dark-bar and bright-label pixels in the left third.
    bar_dark = 0
    label = 0
    for y in range(0, 26):
        for x in range(0, 400):
            r, g, b = w.pixel(px, sw, x, y)
            if r < 40 and g < 40 and b < 48:
                bar_dark += 1
            if r > 200 and g > 200 and b > 200:
                label += 1
    below = 0
    for y in range(120, 220):
        for x in range(0, 400):
            r, g, b = w.pixel(px, sw, x, y)
            if r > 60 or g > 60 or b > 60:
                below += 1
    if bar_dark < 1000:
        fail(f"no dark GNOME top bar in the first 26 rows ({bar_dark} pixels)")
    if label < 40:
        fail(f"no bright Activities text in the top-left ({label} pixels)")
    if below < 1000:
        fail("wallpaper area below the bar is uniformly dark; no GNOME render")
    print(f"  PASS QMP GNOME pixels: top-bar-dark={bar_dark} "
          f"label-bright={label} wallpaper={below}", flush=True)


def run_headless(s) -> None:
    start = len(s.serial.all)
    s.serial.send("linux-spawn /disk/bin/gnome-launch "
                  "/disk/bin/gnome-shell --headless --virtual-monitor 1280x800 "
                  "--wayland-display=wayland-gnome")
    expect(s, b"GNOME-LAUNCH exec=/disk/bin/gnome-shell", start, 120)
    expect(s, b"Running GNOME Shell", start, 600)
    expect(s, b"Added virtual monitor", start, 600)
    expect(s, b"GNOME Shell started", start, 1200)
    print("  PASS headless GNOME Shell started", flush=True)


def run(work: str, mode: str, keep: bool) -> tuple[bool, str, bytes]:
    s = w.Session(IMAGE, virtio=True, keep=keep)
    transcript = bytearray()
    ok = False
    why = ""
    try:
        s.start()
        start_session(s)
        if mode == "nested":
            run_nested(s)
        else:
            run_headless(s)
        transcript += all_text(s)
        ok = True
    except Exception as exc:  # noqa: BLE001 - report the exact failure
        why = str(exc)
        transcript += all_text(s) if s.serial else b""
        # Capture the frame at the point of failure: a blocked shell or an
        # unmapped toplevel must still produce a factual screendump.
        try:
            if s.qmp:
                sw, sh, px = shot(s, "failure")
                print(f"  failure scanout {sw}x{sh}", flush=True)
        except Exception as shot_exc:  # noqa: BLE001
            print(f"  failure screendump unavailable: {shot_exc}", flush=True)
    finally:
        try:
            if s.serial:
                s.serial.send("shutdown")
                time.sleep(1)
        except OSError:
            pass
        s.stop()
    return ok, why, bytes(transcript)


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--mode", choices=("nested", "headless"), default="nested")
    ap.add_argument("--keep", action="store_true")
    ap.add_argument("--rebuild", action="store_true")
    args = ap.parse_args()
    ensure_image(args.rebuild)
    work = tempfile.mkdtemp(prefix="ferrum-gnome-")
    try:
        ok, why, transcript = run(work, args.mode, args.keep)
        with open(LOG, "wb") as f:
            f.write(transcript)
        if not ok:
            print(f"GNOME: FAIL ({why})", flush=True)
            print(f"  serial: {LOG}", flush=True)
            print(transcript.decode("utf-8", "replace")[-6000:], flush=True)
            return 1
        print(f"GNOME: PASS ({args.mode}; {LOG})", flush=True)
        return 0
    finally:
        shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
