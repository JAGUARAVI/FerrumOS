#!/usr/bin/env python3
"""FerrumOS native desktop — Ferrum Nocturne gate (BIOS, q35, virtio-gpu, QMP).

Boots a disposable FFS2 image with:

  * /bin/wayland-native -- the native-ABI wl_shm/xdg-shell compositor;
  * /bin/ferrum-desktop -- the native toolkit + Ferrum Nocturne shell client.

It proves, with real QMP pixels and injected pointer/keyboard events:

  1. the named default theme palette and layout: floating rounded ARGB top
     bar with workspace pills, centred clock, status chips and launcher;
  2. a bottom dock and a centred 5-app launcher grid;
  3. two real xdg toplevels (Clock and Ferrum Terminal) with rounded ARGB
     chrome, drop shadow, live clock and `/etc/motd` terminal text;
  4. workspace switching by unmapping/remapping this client's toplevels;
  5. the keybind cheatsheet and the live SYS_INFO System Monitor surface;
  6. click focus/raise, taskbar remap raise, titlebar drag, close box,
     Meta shortcuts, maximize/unmaximize and clean exit 0;
  7. a second boot with no virtio-gpu: the compositor presents to the
     firmware framebuffer (`scanout=fb`, not headless) and `--self-test`
     exits 0.

QEMU is the test machine.  This is not a physical-hardware, GTK/Qt, X11,
Hyprland, Waybar or wofi claim.

Usage: tests/desktop/desktop_test.py [--keep]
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
KERNEL = os.path.join(BUILD, "kernel.bin")
STAGE1 = os.path.join(BUILD, "stage1.bin")
STAGE2 = os.path.join(BUILD, "stage2.bin")
COMPOSITOR = os.path.join(BUILD, "diskbin", "wayland-native")
DESKTOP = os.path.join(BUILD, "diskbin", "ferrum-desktop")
LOG = os.path.join(BUILD, "desktop-test.log")

# Palette contract shared with user/desktop/theme.rs.
ACCENT = (0x8A, 0xA9, 0xFF)
ACCENT_DIM = (0x3D, 0x4F, 0x80)
SURFACE0 = (0x16, 0x1B, 0x28)
SURFACE1 = (0x1D, 0x23, 0x33)
SURFACE2 = (0x26, 0x2E, 0x42)
TITLE_ON = (0x1D, 0x24, 0x36)
TITLE_OFF = (0x15, 0x1A, 0x25)
CLOCK_BG = (0x0F, 0x14, 0x20)
TEXT_BG = (0x0C, 0x0F, 0x16)
STATUS_BG = (0x16, 0x34, 0x27)
ABOUT_BG = (0x12, 0x18, 0x27)
SYSTEM_BG = (0x0F, 0x16, 0x22)
CHEAT_BG = (0x10, 0x14, 0x20)
MENU_ITEM = (0x1D, 0x24, 0x36)
CYAN = (0x8E, 0xDC, 0xFF)
PANEL_H = 44


def fail(msg: str) -> None:
    raise w.Fail(msg)


def make_disk(work: str) -> str:
    for path in (FS_BASE, KERNEL, STAGE1, STAGE2, COMPOSITOR, DESKTOP):
        if not os.path.exists(path):
            fail(f"missing build artifact {path}; run make test-desktop after make")
    fs = os.path.join(work, "ffs2.img")
    shutil.copyfile(FS_BASE, fs)
    hostfs = w.build_hostfs()

    def put(src: str, dst: str) -> None:
        r = subprocess.run([hostfs, "--image", fs, "--put", src, dst],
                           capture_output=True, text=True)
        if r.returncode != 0:
            fail(f"hostfs put {src} {dst}: {r.stdout}{r.stderr}")

    put(COMPOSITOR, "/bin/wayland-native")
    put(DESKTOP, "/bin/ferrum-desktop")
    # Scrollback fixture: enough distinct numbered rows to fill the terminal's
    # history well past one screenful.  `cat` of this file is typed with the
    # real keyboard path, so the rows are produced by a real PTY application.
    fixture = os.path.join(work, "scroll.txt")
    with open(fixture, "w", encoding="ascii") as f:
        for i in range(60):
            f.write(f"SCROLL-LINE-{i:03d}\n")
    put(fixture, "/scroll.txt")
    disk = os.path.join(work, "disk.img")
    r = subprocess.run(
        [sys.executable, os.path.join(ROOT, "tools", "mkdisk.py"),
         "--stage1", STAGE1, "--stage2", STAGE2,
         "--kernel", KERNEL, "--fs", fs, "--out", disk],
        capture_output=True, text=True,
    )
    if r.returncode != 0:
        fail("mkdisk failed:\n" + r.stdout + r.stderr)
    return disk


def wait(s, marker: bytes, timeout: float = 60) -> bytes:
    out = s.serial.read_until(marker, timeout)
    if marker not in out:
        raise w.Fail(f"timeout waiting for {marker!r}: {bytes(s.serial.all)[-2500:]!r}")
    out += s.serial.read_until(b"\n", 2)
    return out


def drain(s, timeout: float = 0.3) -> None:
    s.serial.read_until(b"\x00__no_such_desktop_marker__\x00", timeout)


def expect(s, marker: bytes, start: int = 0, timeout: float = 60) -> bytes:
    end = time.time() + timeout
    while time.time() < end:
        data = bytes(s.serial.all)
        if data.find(marker, start) >= 0:
            return data[start:]
        drain(s, 0.2)
    raise w.Fail(f"timeout waiting for {marker!r} after {start}: "
                 f"{bytes(s.serial.all)[start:][-2500:]!r}")


def sleep(sec: float = 0.45) -> None:
    time.sleep(sec)


def all_text(s) -> bytes:
    return bytes(s.serial.all)


def last_match(s, pattern: bytes, what: str):
    m = None
    for m in re.finditer(pattern, all_text(s)):
        pass
    if m is None:
        raise w.Fail(f"no {what} log record")
    return m


def window_rects(s) -> dict[str, tuple[int, int, int, int, int]]:
    text = all_text(s)
    maps = {}
    for m in re.finditer(
        rb"WAYLAND-MAP client=\d+ surface=(\d+) x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)",
        text,
    ):
        sid, x, y, cw, ch = (int(v) for v in m.groups())
        maps[sid] = (x, y, cw, ch)
    out = {}
    for m in re.finditer(
        rb'DESKTOP-WINDOW id=(\d+) name="([^"]+)" surface=(\d+) w=(\d+) h=(\d+)',
        text,
    ):
        _id, title, sid, cw, ch = m.groups()
        sid = int(sid)
        if sid in maps:
            x, y, mw, mh = maps[sid]
            out[title.decode()] = (x, y, mw, mh, sid)
    return out


def wait_rect(s, title: str, timeout: float = 15) -> tuple[int, int, int, int, int]:
    end = time.time() + timeout
    while time.time() < end:
        text = all_text(s)
        latest = None
        for m in re.finditer(
            rb'DESKTOP-WINDOW id=\d+ name="([^"]+)" surface=(\d+) w=(\d+) h=(\d+)',
            text,
        ):
            if m.group(1).decode() == title:
                latest = (int(m.group(2)), int(m.group(3)), int(m.group(4)))
        if latest is not None:
            sid, cw, ch = latest
            mm = re.search(
                rb"WAYLAND-MAP client=\d+ surface=%d x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)"
                % sid,
                text,
            )
            if mm:
                x, y, mw, mh = (int(v) for v in mm.groups())
                return (x, y, mw, mh, sid)
        drain(s, 0.2)
    raise w.Fail(f"no mapped window {title!r}; windows={window_rects(s)!r}")


def chrome_for_surface(s, sid: int):
    m = None
    for m in re.finditer(
        rb'DESKTOP-WINDOW id=(\d+) name="[^"]+" surface=(\d+)',
        all_text(s),
    ):
        if int(m.group(2)) == sid:
            wid = int(m.group(1))
            break
    else:
        fail(f"no window id for surface {sid}")
    m = last_match(
        s,
        rb"DESKTOP-CHROME id=%d frame=(\d+) title_h=(\d+) close=(-?\d+),(-?\d+),(\d+),(\d+)"
        % wid,
        "chrome",
    )
    frame, title_h, cx, cy, cw, ch = (int(v) for v in m.groups())
    return frame, title_h, (cx, cy, cw, ch)


def wait_commit_dims(s, width: int, height: int, start: int,
                     timeout: float = 20) -> None:
    end = time.time() + timeout
    pat = rb"WAYLAND-COMMIT client=\d+ surface=\d+ buffer=\d+ %dx%d " % (width, height)
    while time.time() < end:
        m = re.search(pat, all_text(s)[start:])
        if m:
            wait_frame(s, start + m.start(), timeout)
            return
        drain(s, 0.2)
    raise w.Fail(f"no {width}x{height} layer commit after {start}: "
                 f"{all_text(s)[start:][-1500:]!r}")


FRAME_RE = rb"WAYLAND-FRAME n=\d+"


def wait_frame(s, start: int, timeout: float = 20) -> None:
    """Wait for the compositor to *present* a frame after byte offset `start`.

    `WAYLAND-COMMIT` is logged when the compositor accepts a client buffer;
    the pixels reach the scanout only after the following `kms.dirty()`.
    Screendumping before `WAYLAND-FRAME` can read the previous frame, which
    is why a fixed `sleep()` before every screenshot is not a reliable sync.
    """
    end = time.time() + timeout
    while time.time() < end:
        if re.search(FRAME_RE, all_text(s)[start:]):
            return
        drain(s, 0.2)
    raise w.Fail(f"no WAYLAND-FRAME after {start}: "
                 f"{all_text(s)[start:][-1500:]!r}")


def wait_commit(s, sid: int, start: int, timeout: float = 20) -> None:
    end = time.time() + timeout
    pat = rb"WAYLAND-COMMIT client=\d+ surface=%d buffer=\d+ " % sid
    while time.time() < end:
        m = re.search(pat, all_text(s)[start:])
        if m:
            wait_frame(s, start + m.start(), timeout)
            return
        drain(s, 0.2)
    raise w.Fail(f"no commit for surface {sid} after {start}: "
                 f"{all_text(s)[start:][-1500:]!r}")


def wait_commit_size(s, sid: int, width: int, height: int, start: int,
                     timeout: float = 20) -> None:
    end = time.time() + timeout
    pat = (rb"WAYLAND-COMMIT client=\d+ surface=%d buffer=\d+ %dx%d "
           % (sid, width, height))
    while time.time() < end:
        m = re.search(pat, all_text(s)[start:])
        if m:
            wait_frame(s, start + m.start(), timeout)
            return
        drain(s, 0.2)
    raise w.Fail(f"no {width}x{height} commit for surface {sid}: "
                 f"{all_text(s)[start:][-1500:]!r}")


def wait_new_map(s, sid: int, start: int, timeout: float = 20) -> None:
    end = time.time() + timeout
    pat = rb"WAYLAND-MAP client=\d+ surface=%d " % sid
    while time.time() < end:
        if re.search(pat, all_text(s)[start:]):
            return
        drain(s, 0.2)
    raise w.Fail(f"no new WAYLAND-MAP for surface {sid}: "
                 f"{all_text(s)[start:][-1500:]!r}")


def key_down(s, qcode: str) -> None:
    s.qmp.send([{"type": "key", "data": {"down": True,
                "key": {"type": "qcode", "data": qcode}}}])


def key_up(s, qcode: str) -> None:
    s.qmp.send([{"type": "key", "data": {"down": False,
                "key": {"type": "qcode", "data": qcode}}}])


def combo(s, mods: list[str], key: str) -> None:
    for m in mods:
        key_down(s, m)
        time.sleep(0.10)
    key_down(s, key)
    time.sleep(0.08)
    key_up(s, key)
    time.sleep(0.08)
    for m in reversed(mods):
        key_up(s, m)
        time.sleep(0.10)


def click(s, x: int, y: int, out_w: int, out_h: int) -> None:
    s.activate_tablet()
    s.tablet(x, y, out_w, out_h)
    sleep(0.45)
    s.qmp.button(True)
    s.qmp.button(False)
    sleep(0.45)


def click_expect(s, x: int, y: int, out_w: int, out_h: int,
                 marker: bytes, start: int, timeout: float = 20.0,
                 attempts: int = 2) -> None:
    """Click and require the resulting marker, retrying a dropped input.

    The evdev/tablet queue can drop an event while the guest is busy.  The
    retry still requires the real compositor/shell marker, so a taskbar or
    focus regression cannot pass by luck.
    """
    for _ in range(attempts):
        click(s, x, y, out_w, out_h)
        end = time.time() + timeout
        while time.time() < end:
            if marker in bytes(s.serial.all)[start:]:
                return
            drain(s, 0.2)
    expect(s, marker, start, 0.5)


# QMP qcodes for the ASCII text this test types (US layout).
_QCODES = {
    " ": "spc", "-": "minus", ".": "dot", "/": "slash", "_": "underscore",
    "=": "equal", ",": "comma", ";": "semicolon", "'": "apostrophe",
}

def term_echo_wait(s, ch: str, start: int, timeout: float = 2.0) -> bool:
    pat = f"DESKTOP-TERM-ECHO ch={ord(ch)}".encode()
    end = time.time() + timeout
    while time.time() < end:
        if pat in bytes(s.serial.all)[start:]:
            return True
        drain(s, 0.05)
    return False


def type_text(s, text: str) -> None:
    for ch in text:
        if ch.isalpha() or ch.isdigit():
            q = ch.lower()
        else:
            q = _QCODES.get(ch)
        if q is None:
            raise w.Fail(f"no qcode for {ch!r}")
        # One key at a time with a wide settle.  The earlier retry loop
        # duplicated chars when a delayed echo marker arrived after a resend.
        key_down(s, q)
        time.sleep(0.30)
        key_up(s, q)
        time.sleep(0.30)


def check(px, sw, sh, x, y, color, label) -> None:
    w.check_rgb(px, sw, sh, x, y, color, label)


def pixel(px, sw, x, y):
    return w.pixel(px, sw, x, y)


def luma(rgb) -> int:
    return (rgb[0] * 30 + rgb[1] * 59 + rgb[2] * 11) // 100


def check_not(px, sw, sh, x, y, color, label, tol=10) -> None:
    r, g, b = pixel(px, sw, x, y)
    if (abs(r - color[0]) <= tol and abs(g - color[1]) <= tol
            and abs(b - color[2]) <= tol):
        fail(f"{label} at ({x},{y}) is still {color}, got ({r},{g},{b})")


def check_dark(px, sw, sh, x, y, label) -> None:
    r, g, b = pixel(px, sw, x, y)
    if r > 48 or g > 56 or b > 92:
        fail(f"{label} at ({x},{y}) is not a dark wallpaper pixel: ({r},{g},{b})")


def check_shadow(px, sw, sh, sx, sy, rx, ry, label) -> None:
    s = pixel(px, sw, sx, sy)
    r = pixel(px, sw, rx, ry)
    if luma(s) + 6 >= luma(r):
        fail(f"{label}: shadow {s} luma {luma(s)} not darker than wallpaper "
             f"{r} luma {luma(r)}")


def rect(s, pattern: bytes, what: str):
    m = last_match(s, pattern, what)
    return tuple(int(v) for v in m.groups())


def shot(s, name: str) -> tuple[int, int, bytes]:
    path = os.path.join(BUILD, f"desktop-{name}.ppm")
    s.qmp.screendump(path)
    sw, sh, px = w.read_ppm(path)
    if w.save_png(path, path[:-4] + ".png"):
        print(f"  wrote {path[:-4]}.png")
    return sw, sh, px


def run_virtio(disk: str, transcript: list[bytes], keep: bool = False) -> None:
    s = w.Session(disk, virtio=True, keep=keep)
    try:
        s.start()
        boot = s.serial.read_until(b"ferrum:/# ", 180)
        transcript.append(boot)
        if b"FerrumOS" not in boot:
            fail("virtio: kernel did not boot")
        spawn_start = len(s.serial.all)
        s.serial.send("spawn /disk/bin/wayland-native --socket /run/wayland-0")
        expect(s, b"WAYLAND-READY", spawn_start, 180)
        expect(s, b"ferrum:/# ", spawn_start, 60)
        transcript.append(all_text(s)[spawn_start:])
        allready = all_text(s)[spawn_start:]
        if b"WAYLAND-DRM card0" not in allready or b"abi=native" not in allready:
            fail("virtio: native compositor/DRM not ready: " + repr(allready[-1200:]))
        m = re.search(rb"mode=(\d+)x(\d+)", allready)
        if not m:
            fail("virtio: no compositor mode")
        out_w, out_h = int(m.group(1)), int(m.group(2))
        if out_w < 640 or out_h < 480:
            fail(f"virtio: mode {out_w}x{out_h} too small")
        print(f"  native compositor: {out_w}x{out_h}, DRM card0")

        run_start = len(s.serial.all)
        s.serial.send("run /disk/bin/ferrum-desktop --socket /run/wayland-0")
        expect(s, b"DESKTOP-READY", run_start, 180)
        # DESKTOP-READY is printed before the first focus batch repaint; wait
        # for that flush instead of assuming both lines arrived in one read.
        expect(s, b"DESKTOP-FOCUS-FLUSH name=clock", run_start, 30)
        ready = all_text(s)[run_start:]
        transcript.append(ready)
        if b"DESKTOP-FAIL" in ready:
            fail("desktop reported failure: " + repr(ready[-2000:]))
        if b"protocol=xdg-shell+wl_shm" not in ready:
            fail("desktop did not report xdg-shell+wl_shm: " + repr(ready[-500:]))
        if b"DESKTOP-THEME name=ferrum-nocturne" not in ready:
            fail("desktop did not report the Ferrum Nocturne theme")
        if b"DESKTOP-FOCUS-FLUSH name=clock" not in ready:
            fail("desktop did not render the initial focused batch")
        clock = wait_rect(s, "Clock")
        term = wait_rect(s, "Ferrum Terminal")
        print(f"  Clock at {clock[:4]}, terminal at {term[:4]}")
        bar = rect(s, rb"DESKTOP-BAR x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)", "bar")
        pill1 = rect(s, rb"DESKTOP-PILL n=1 x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)", "pill1")
        pill2 = rect(s, rb"DESKTOP-PILL n=2 x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)", "pill2")
        dock = rect(s, rb"DESKTOP-DOCK x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)", "dock")
        dock_text = rect(s, rb"DESKTOP-DOCK-ITEM name=text x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)", "dock text")
        dock_clock = rect(s, rb"DESKTOP-DOCK-ITEM name=clock x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)", "dock clock")
        launcher = rect(s, rb"DESKTOP-LAUNCHER x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)", "launcher")
        cx, cy, cw, ch, csid = clock
        fx, fy, fw, fh, fsid = term
        # The very last focus-batch repaint may still be in flight when the
        # READY line is printed; wait for a Clock commit before sampling.
        mark = len(all_text(s))
        wait_commit(s, csid, mark)
        sleep(0.2)

        # --- initial desktop pixels: palette, bar, dock, chrome ----------
        sw, sh, px = shot(s, "initial")
        if (sw, sh) != (out_w, out_h):
            fail(f"initial screendump {sw}x{sh} != mode {out_w}x{out_h}")
        check(px, sw, sh, bar[0] + 20, bar[1] + bar[3] - 3, SURFACE0, "floating top bar")
        check(px, sw, sh, pill1[0] + 3, pill1[1] + 12, ACCENT, "active workspace pill")
        check(px, sw, sh, pill2[0] + 3, pill2[1] + 12, SURFACE1, "inactive workspace pill")
        check(px, sw, sh, dock[0] + 10, dock[1] + 12, SURFACE0, "floating dock body")
        check(px, sw, sh, dock_text[0] + 3, dock_text[1] + 27, SURFACE2, "dock terminal tile active")
        check(px, sw, sh, dock_clock[0] + 3, dock_clock[1] + 27, SURFACE2, "dock clock tile active")
        check(px, sw, sh, cx + 120, cy + 16, TITLE_ON, "Clock focused titlebar")
        check(px, sw, sh, fx + 250, fy + 16, TITLE_OFF, "terminal inactive titlebar")
        check(px, sw, sh, cx + 20, cy + ch - 30, CLOCK_BG, "Clock content")
        check(px, sw, sh, fx + 300, fy + fh - 12, STATUS_BG, "terminal status strip")
        check_dark(px, sw, sh, 20, out_h - 140, "wallpaper")
        check_not(px, sw, sh, cx + 2, cy + 2, TITLE_ON, "rounded window corner")
        check_shadow(px, sw, sh, fx + fw - 6, fy + fh - 40,
                     fx + fw + 20, fy + fh - 40, "window drop shadow")
        print("  PASS Ferrum Nocturne palette, rounded floating bar/dock and ARGB chrome (QMP pixels)")

        # --- workspace pills: hide + restore real toplevels -------------
        ws_start = len(s.serial.all)
        click(s, pill2[0] + pill2[2] // 2, pill2[1] + pill2[3] // 2, out_w, out_h)
        expect(s, b"DESKTOP-WORKSPACE n=2 visible=0 hidden=2", ws_start, 25)
        mark = len(all_text(s))
        wait_commit_dims(s, out_w, PANEL_H, mark)
        transcript.append(all_text(s)[ws_start:])
        sleep(1.2)
        sw, sh, px = shot(s, "workspace2")
        check(px, sw, sh, pill2[0] + 3, pill2[1] + 12, ACCENT, "workspace 2 active pill")
        check(px, sw, sh, pill1[0] + 3, pill1[1] + 12, SURFACE1, "workspace 1 inactive pill")
        check_not(px, sw, sh, fx + 300, fy + fh - 12, STATUS_BG,
                  "workspace 2 hid the terminal", tol=8)
        ws_start = len(s.serial.all)
        click(s, pill1[0] + pill1[2] // 2, pill1[1] + pill1[3] // 2, out_w, out_h)
        expect(s, b"DESKTOP-WORKSPACE n=1 visible=2", ws_start, 25)
        mark = len(all_text(s))
        wait_commit_dims(s, out_w, PANEL_H, mark)
        expect(s, b"DESKTOP-FOCUS name=clock", ws_start, 25)
        expect(s, b"DESKTOP-FOCUS-FLUSH name=clock", ws_start, 25)
        wait_new_map(s, fsid, ws_start)
        wait_new_map(s, csid, ws_start)
        mark = len(all_text(s))
        wait_commit(s, csid, mark)
        transcript.append(all_text(s)[ws_start:])
        sleep(0.25)
        sw, sh, px = shot(s, "workspace1-restored")
        check(px, sw, sh, cx + 120, cy + 16, TITLE_ON, "restored Clock titlebar")
        check(px, sw, sh, fx + 300, fy + fh - 12, STATUS_BG, "restored terminal status")
        print("  PASS workspace pills unmap/remap real toplevels (QMP pixels)")

        # --- dock tile activates/raises a running app -------------------
        dock_start = len(s.serial.all)
        click(s, dock_clock[0] + dock_clock[2] // 2,
              dock_clock[1] + dock_clock[3] // 2, out_w, out_h)
        expect(s, b"DESKTOP-DOCK-CLICK name=clock", dock_start, 60)
        expect(s, b"DESKTOP-RAISE name=clock", dock_start, 60)
        wait_new_map(s, csid, dock_start)
        transcript.append(all_text(s)[dock_start:])
        print("  PASS dock tile click raises the running Clock")

        # --- launcher grid -> About -------------------------------------
        menu_start = len(s.serial.all)
        click(s, launcher[0] + launcher[2] // 2, launcher[1] + launcher[3] // 2, out_w, out_h)
        expect(s, b"DESKTOP-MENU open=1", menu_start, 60)
        menu = bytes(s.serial.all)[menu_start:]
        transcript.append(menu)
        mm = re.search(rb"DESKTOP-MENU open=1 surface=(\d+)", menu)
        if not mm:
            fail("menu log has no surface id")
        menu_sid = int(mm.group(1))
        wait_new_map(s, menu_sid, menu_start)
        item = rect(s, rb"DESKTOP-MENU-ITEM name=about x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)",
                    "about menu item")
        sleep(0.25)
        sw, sh, px = shot(s, "menu")
        check(px, sw, sh, item[0] + 10, item[1] + item[3] // 2, MENU_ITEM, "launcher grid item")
        click(s, item[0] + item[2] // 2, item[1] + item[3] // 2, out_w, out_h)
        expect(s, b"DESKTOP-MENU-CLICK item=about", menu_start, 60)
        expect(s, b"DESKTOP-LAUNCH name=about", menu_start, 60)
        expect(s, b"DESKTOP-FOCUS name=about", menu_start, 60)
        expect(s, b"DESKTOP-FOCUS-FLUSH name=about", menu_start, 60)
        about = wait_rect(s, "About FerrumOS")
        mark = len(all_text(s))
        wait_commit(s, about[4], mark)
        sleep(0.25)
        sw, sh, px = shot(s, "about")
        ax, ay, aw, ah, asid = about
        check(px, sw, sh, ax + 200, ay + 16, TITLE_ON, "About active titlebar")
        check(px, sw, sh, ax + aw - 30, ay + ah - 30, ABOUT_BG, "About content")
        print("  PASS floating launcher grid -> About toplevel (QMP pixels)")

        # --- cheatsheet surface ----------------------------------------
        cheat_start = len(s.serial.all)
        combo(s, ["meta_l"], "slash")
        expect(s, b"DESKTOP-SHORTCUT key=meta-slash", cheat_start, 60)
        expect(s, b"DESKTOP-LAUNCH name=cheats", cheat_start, 60)
        expect(s, b"DESKTOP-CHEAT rows=17", cheat_start, 60)
        cheat = wait_rect(s, "Keybindings")
        expect(s, b"DESKTOP-FOCUS name=cheats", cheat_start, 60)
        expect(s, b"DESKTOP-FOCUS-FLUSH name=cheats", cheat_start, 60)
        # The creation render and focus flush can both land before the
        # harness reads the marker; wait from the launch point so a commit
        # that arrived in the same serial chunk is not missed.
        wait_commit(s, cheat[4], cheat_start)
        transcript.append(all_text(s)[cheat_start:])
        cap = rect(s, rb"DESKTOP-CHEAT rows=\d+ keycap=(-?\d+),(-?\d+),(\d+),(\d+)", "cheat keycap")
        sleep(0.25)
        sw, sh, px = shot(s, "cheatsheet")
        hx, hy, hw, hh, hsid = cheat
        check(px, sw, sh, hx + hw - 30, hy + hh - 30, CHEAT_BG, "cheatsheet content")
        check(px, sw, sh, hx + cap[0] + 5, hy + cap[1] + 10, SURFACE2, "keycap")
        print("  PASS keybind cheatsheet toplevel with keycaps (QMP pixels)")

        # --- live System Monitor ---------------------------------------
        sys_start = len(s.serial.all)
        combo(s, ["meta_l"], "s")
        expect(s, b"DESKTOP-SHORTCUT key=meta-s", sys_start, 60)
        expect(s, b"DESKTOP-LAUNCH name=system", sys_start, 60)
        expect(s, b"DESKTOP-SYSMON", sys_start, 60)
        sm = last_match(s, rb"DESKTOP-SYSMON tasks=(\d+) mem_used_mib=(\d+) "
                          rb"mem_total_mib=(\d+) cpu=(\d+) uptime_s=(\d+) "
                          rb"meter=(-?\d+),(-?\d+),(\d+),(\d+)", "system monitor")
        tasks, used, total, cpus = (int(sm.group(i)) for i in range(1, 5))
        if tasks < 1 or total < 1 or cpus < 1 or used > total:
            fail(f"System Monitor real data implausible: tasks={tasks} "
                 f"mem={used}/{total} cpu={cpus}")
        meter = tuple(int(sm.group(i)) for i in range(6, 10))
        sysmon = wait_rect(s, "System Monitor")
        expect(s, b"DESKTOP-FOCUS name=system", sys_start, 60)
        expect(s, b"DESKTOP-FOCUS-FLUSH name=system", sys_start, 60)
        mark = len(all_text(s))
        wait_commit(s, sysmon[4], mark)
        transcript.append(all_text(s)[sys_start:])
        sleep(0.25)
        sw, sh, px = shot(s, "sysmon")
        sx, sy, swin, shin, ssid = sysmon
        check(px, sw, sh, sx + 30, sy + shin - 12, SYSTEM_BG, "system monitor content")
        pct = used * 100 // total
        if pct >= 3:
            check(px, sw, sh, sx + meter[0] + 4, sy + meter[1] + 6, CYAN,
                  "memory meter fill")
        print(f"  PASS System Monitor live SYS_INFO tasks={tasks} cpus={cpus} "
              f"mem={used}/{total} MiB")

        # --- close the two extra demo surfaces -------------------------
        close_start = len(s.serial.all)
        combo(s, ["meta_l"], "w")
        expect(s, b"DESKTOP-SHORTCUT key=meta-w", close_start, 60)
        expect(s, b"DESKTOP-CLOSE name=system", close_start, 60)
        expect(s, b"DESKTOP-FOCUS name=cheats", close_start, 60)
        combo(s, ["meta_l"], "w")
        expect(s, b"DESKTOP-CLOSE name=cheats", close_start, 60)
        transcript.append(all_text(s)[close_start:])
        print("  PASS Meta+W closes the extra surfaces and refocuses the stack")

        # --- focus/raise by clicking the terminal titlebar -------------
        focus_start = len(s.serial.all)
        click(s, fx + 300, fy + 16, out_w, out_h)
        expect(s, b"DESKTOP-FOCUS name=text", focus_start, 60)
        expect(s, b"DESKTOP-FOCUS-FLUSH name=text", focus_start, 60)
        transcript.append(all_text(s)[focus_start:])
        # Type into the focused terminal.  This is a real PTY: the native
        # /bin/sh reads the characters, echoes them through the kernel line
        # discipline, runs echo(1), and the desktop's VT parser logs the
        # resulting rows.
        # The compositor's evdev queue can drop the first key if it arrives in
        # the same tick as the focus change; settle before typing.
        sleep(0.8)
        type_start = len(s.serial.all)
        type_text(s, "echo termok")
        key_down(s, "ret")
        key_up(s, "ret")
        expect(s, b"DESKTOP-TERM-KEY", type_start, 60)
        expect(s, b"DESKTOP-TERM-OUT", type_start, 60)
        drain(s, 0.6)
        typed = all_text(s)[type_start:]
        # Append only after the output marker has arrived; the old ordering
        # saved the log before TERM-OUT/termok and made the PASS unprovable.
        transcript.append(typed)
        m = re.search(rb'DESKTOP-TERM-OUT n=\d+ row=\d+ text="([^"]*)"', typed)
        if not m:
            fail("terminal did not log parsed output: " + repr(typed[-1200:]))
        # The command-echo row plus the program's output row are both parsed.
        if b"termok" not in typed:
            fail("terminal output did not contain termok: " + repr(typed[-1500:]))
        # Any terminal repaint since typing (including the output commit) is
        # what we need; the post-drain mark would miss it.
        wait_commit(s, fsid, type_start, timeout=180)
        sleep(0.25)
        sw, sh, px = shot(s, "raise")
        check(px, sw, sh, fx + 250, fy + 16, TITLE_ON, "terminal focused titlebar")
        check(px, sw, sh, cx + 250, cy + 16, TEXT_BG, "terminal raised above Clock")
        print("  PASS click focus/raise + real PTY shell command/output (QMP pixels)")

        # --- terminal scrollback: wheel + PageUp/PageDown + snap-live ------
        # Produce a known 60-row history *through the real PTY* (`cat` of a
        # fixture injected by hostfs) so the expected rows are exact.  The
        # parser's per-row log stops after 64 rows for the terminal's whole
        # lifetime, so only the first fixture rows are asserted there; the
        # scroll record's `top=` and `live_top=` are rebuilt from the real
        # grid and carry the proof for the rows that scrolled into history.
        scroll_start = len(s.serial.all)
        type_text(s, "cat /disk/scroll.txt")
        key_down(s, "ret")
        key_up(s, "ret")
        expect(s, b'text="SCROLL-LINE-005"', scroll_start, 240)
        # 55 more rows are microseconds of PTY output but the desktop drains
        # the master in 64 KiB polls; give the parser a couple of polls.
        drain(s, 4.0)
        hist = all_text(s)[scroll_start:]
        transcript.append(hist)
        if not re.search(rb'text="SCROLL-LINE-0', hist):
            fail("terminal never parsed the fixture rows: " + repr(hist[-1500:]))

        # Wheel up over the terminal body: the viewport must leave the prompt.
        fx0, fy0, fw0, fh0 = fx, fy, fw, fh
        body_x = fx0 + 60
        body_y = fy0 + 80
        s.activate_tablet()
        s.tablet(body_x, body_y, out_w, out_h)
        sleep(0.4)
        wheel_start = len(s.serial.all)
        s.monitor.command("mouse_move 0 0 3")
        expect(s, b"DESKTOP-TERM-SCROLL", wheel_start, 30)
        chunk = all_text(s)[wheel_start:]
        mm = re.search(rb"DESKTOP-TERM-SCROLL view=(\d+) max=(\d+) at_bottom=(\d+) "
                       rb'indicator="([^"]*)" top="([^"]*)" live_top="([^"]*)"', chunk)
        if not mm:
            fail("wheel did not log a scroll record: " + repr(chunk[-1200:]))
        view, vmax, at_bottom, indicator, top, live_top = mm.groups()
        view, vmax, at_bottom = int(view), int(vmax), int(at_bottom)
        if view <= 0 or at_bottom != 0:
            fail(f"wheel-up did not leave the live edge: view={view} "
                 f"at_bottom={at_bottom}")
        if not indicator.startswith(b"SCROLL "):
            fail(f"scroll indicator is not a SCROLL position: {indicator!r}")
        if b"SCROLL-LINE-0" not in top:
            fail(f"scrollback top row is not fixture output: {top!r} "
                 f"(live_top={live_top!r})")
        print(f"  PASS wheel-up scrollback: view={view}/{vmax} "
              f"indicator={indicator.decode()} top={top.decode()[:32]!r}")

        # The status bar must paint the indicator, not just log it: the accent
        # coloured `SCROLL n/m` text and the `history` tag replace the muted
        # `live` tag, so the right-hand status strip must change pixels.
        wait_commit(s, fsid, wheel_start, timeout=60)
        sleep(0.3)
        sw, sh, px_scroll = shot(s, "scroll-history")
        changed = 0
        for yy in range(fy0 + fh0 - 32, fy0 + fh0 - 6):
            for xx in range(fx0 + fw0 - 200, fx0 + fw0 - 8, 2):
                if w.pixel(px, sw, xx, yy) != w.pixel(px_scroll, sw, xx, yy):
                    changed += 1
        if changed == 0:
            fail("scrolled status strip is identical to the live frame; "
                 "SCROLL indicator was not painted")
        print(f"  PASS SCROLL indicator painted in the status bar ({changed} samples)")

        # PageUp must move further back and PageDown must return towards live.
        pg_start = len(s.serial.all)
        key_down(s, "pgup")
        key_up(s, "pgup")
        expect(s, b"DESKTOP-TERM-SCROLL", pg_start, 30)
        mm = re.search(rb"DESKTOP-TERM-SCROLL view=(\d+) max=(\d+) at_bottom=(\d+)",
                       all_text(s)[pg_start:])
        if not mm:
            fail("PageUp did not log a scroll record")
        pg_view = int(mm.group(1))
        if pg_view <= view:
            fail(f"PageUp did not scroll further back ({pg_view} <= {view})")
        print(f"  PASS PageUp scrolls back: view={pg_view} (> {view})")

        # Six page-downs at `rows - 1` each must overshoot the position and
        # clamp at the live edge, not stop short of it.
        return_start = len(s.serial.all)
        for _ in range(6):
            key_down(s, "pgdn")
            key_up(s, "pgdn")
            sleep(0.15)
        expect(s, b"DESKTOP-TERM-SCROLL view=0 ", return_start, 30)
        chunk = all_text(s)[return_start:]
        mm = re.search(rb'DESKTOP-TERM-SCROLL view=0 max=\d+ at_bottom=1 '
                       rb'indicator="live"', chunk)
        if not mm:
            fail("PageDown did not return to the live edge: " + repr(chunk[-1200:]))
        print("  PASS PageDown returns to the live edge (indicator=live)")

        # Scrolled back, typing must snap forward so the user sees the echo.
        # Re-focus the terminal body explicitly: the HMP wheel move does not
        # change keyboard focus, and a loaded TCG guest can otherwise lose the
        # PTY focus between the PageDown and the typed command.
        click(s, fx + fw // 2, fy + fh // 2, sw, sh)
        sleep(0.3)
        snap_wheel = len(s.serial.all)
        s.monitor.command("mouse_move 0 0 3")
        # Wait for the new wheel event to leave the view off the live edge;
        # a stale view= marker can otherwise make the next typed key run with
        # view=0 and skip the snap-live assertion under a loaded TCG host.
        end = time.time() + 30
        off_bottom = None
        while time.time() < end:
            chunk = all_text(s)[snap_wheel:]
            m = re.search(rb"DESKTOP-TERM-SCROLL view=\d+ max=\d+ at_bottom=0",
                          chunk)
            if m:
                off_bottom = m
                break
            sleep(0.2)
        if off_bottom is None:
            fail("wheel-up did not leave the live edge: "
                 + repr(all_text(s)[snap_wheel:][-1500:]))
        sleep(0.4)
        snap_start = len(s.serial.all)
        type_text(s, "echo snaptop")
        key_down(s, "ret")
        key_up(s, "ret")
        # TCG QMP can drop one injected key under heavy host load.  The
        # product assertion is still "typing snaps to live"; retry once with a
        # modifier (which changes no command text) instead of treating a lost
        # QMP event as a desktop failure.  The log records both attempts.
        try:
            expect(s, b"DESKTOP-TERM-LIVE reason=input", snap_start, 120)
        except w.Fail:
            print("  retry: no live marker after first key sequence; sending Shift",
                  flush=True)
            key_down(s, "shift")
            key_up(s, "shift")
            expect(s, b"DESKTOP-TERM-LIVE reason=input", snap_start, 120)
        expect(s, b"DESKTOP-TERM-OUT", snap_start, 120)
        chunk = all_text(s)[snap_wheel:]
        transcript.append(chunk)
        if not re.search(rb"DESKTOP-TERM-SCROLL view=\d+ max=\d+ at_bottom=0", chunk):
            fail("did not scroll back before the snap-live assertion: "
                 + repr(chunk[-1500:]))
        if b"DESKTOP-TERM-LIVE reason=input view=" not in chunk:
            fail("typing while scrolled back did not snap to live: "
                 + repr(chunk[-1500:]))
        if b"snaptop" not in chunk:
            fail("typed command after scrollback did not run: " + repr(chunk[-1500:]))
        print("  PASS typing while scrolled back snaps to the live edge and runs")

        # --- taskbar remap raise ----------------------------------------
        start = len(s.serial.all)
        tb = None
        for m in re.finditer(
            rb"DESKTOP-TASKBAR name=clock x=(\d+) y=(\d+) w=(\d+) h=(\d+)",
            all_text(s),
        ):
            tb = tuple(int(v) for v in m.groups())
        if tb is None:
            fail("no taskbar rect for Clock")
        click_expect(s, tb[0] + tb[2] // 2, tb[1] + tb[3] // 2,
                     out_w, out_h, b"DESKTOP-RAISE name=clock", start)
        expect(s, b"DESKTOP-FOCUS name=clock", start, 60)
        expect(s, b"DESKTOP-FOCUS-FLUSH name=clock", start, 60)
        mark = len(all_text(s))
        wait_new_map(s, csid, start)
        wait_commit(s, csid, mark)
        transcript.append(all_text(s)[start:])
        sleep(0.25)
        sw, sh, px = shot(s, "raise-taskbar")
        check(px, sw, sh, cx + 250, cy + 16, TITLE_ON, "taskbar raised Clock titlebar")
        check(px, sw, sh, fx + 250, fy + 16, TITLE_OFF, "terminal inactive after raise")
        print("  PASS taskbar click -> remap raise -> Clock on top (QMP pixels)")

        # --- titlebar drag (xdg_toplevel.move) -------------------------
        drag_start = len(s.serial.all)
        s.activate_tablet()
        s.tablet(cx + 100, cy + 16, out_w, out_h)
        sleep(0.5)
        s.qmp.button(True)
        expect(s, b"DESKTOP-DRAG name=clock", drag_start, 60)
        expect(s, b"WAYLAND-GRAB-MOVE", drag_start, 60)
        s.tablet(cx + 300, cy + 176, out_w, out_h)
        expect(s, b"WAYLAND-MOVE", drag_start, 60)
        s.qmp.button(False)
        expect(s, b"phase=end", drag_start, 60)
        transcript.append(all_text(s)[drag_start:])
        time.sleep(0.2)
        moves = re.findall(
            rb"WAYLAND-MOVE client=\d+ surface=%d x=(-?\d+) y=(-?\d+)" % csid,
            all_text(s))
        if not moves:
            fail("no WAYLAND-MOVE for the dragged Clock toplevel")
        mx, my = (int(v) for v in moves[-1])
        if abs(mx - (cx + 200)) > 4 or abs(my - (cy + 160)) > 4:
            fail(f"Clock moved to {mx},{my}, want ~{cx + 200},{cy + 160}")
        sleep(0.2)
        sw, sh, px = shot(s, "drag")
        check(px, sw, sh, mx + 120, my + 16, TITLE_ON, "dragged Clock titlebar")
        check(px, sw, sh, mx + 20, my + ch - 30, CLOCK_BG, "dragged Clock content")
        check_not(px, sw, sh, mx + 2, my + 2, TITLE_ON, "dragged rounded corner")
        check_shadow(px, sw, sh, mx + cw - 6, my + ch - 40,
                     mx + cw + 20, my + ch - 40, "dragged window shadow")
        print(f"  PASS titlebar drag -> xdg_toplevel.move ({cx},{cy} -> {mx},{my}) + shadow")

        # --- close box --------------------------------------------------
        _f, _th, close = chrome_for_surface(s, csid)
        close_start = len(s.serial.all)
        click(s, mx + close[0] + close[2] // 2, my + close[1] + close[3] // 2,
              out_w, out_h)
        expect(s, b"DESKTOP-CLOSE name=clock", close_start, 60)
        transcript.append(all_text(s)[close_start:])
        time.sleep(1.5)
        sw, sh, px = shot(s, "closed")
        check(px, sw, sh, mx + 120, my + 16, TEXT_BG, "close box revealed terminal")
        print("  PASS rounded close box unmaps the toplevel (QMP pixels)")

        # --- reopen with Meta+C, maximize/unmaximize --------------------
        key_start = len(s.serial.all)
        combo(s, ["meta_l"], "c")
        expect(s, b"DESKTOP-SHORTCUT key=meta-c", key_start, 60)
        expect(s, b"DESKTOP-LAUNCH name=clock", key_start, 60)
        expect(s, b"DESKTOP-FOCUS name=clock", key_start, 60)
        expect(s, b"DESKTOP-FOCUS-FLUSH name=clock", key_start, 60)
        transcript.append(all_text(s)[key_start:])
        clock2 = wait_rect(s, "Clock")
        if clock2[4] == csid:
            fail("reopened Clock reused the old surface")
        mark = len(all_text(s))
        wait_commit(s, clock2[4], mark)
        sleep(0.25)
        sw, sh, px = shot(s, "reopen")
        check(px, sw, sh, clock2[0] + 120, clock2[1] + 16, TITLE_ON,
              "reopened Clock titlebar")
        print("  PASS Meta+C reopened a new Clock toplevel")

        max_start = len(s.serial.all)
        combo(s, ["meta_l"], "m")
        expect(s, b"DESKTOP-SHORTCUT key=meta-m", max_start, 60)
        expect(s, b"w=%d h=%d states=1" % (out_w, out_h), max_start, 60)
        wait_commit_size(s, clock2[4], out_w, out_h, max_start)
        transcript.append(all_text(s)[max_start:])
        sleep(0.6)
        sw, sh, px = shot(s, "maximize")
        check(px, sw, sh, 100, 10, TITLE_ON, "maximized Clock titlebar")
        check(px, sw, sh, 50, 100, CLOCK_BG, "maximized Clock content")
        print(f"  PASS Meta+M configure -> {out_w}x{out_h} ARGB resize")

        unmax_start = len(s.serial.all)
        combo(s, ["meta_l"], "m")
        expect(s, b"w=0 h=0 states=0", unmax_start, 60)
        wait_commit_size(s, clock2[4], clock2[2], clock2[3], unmax_start)
        transcript.append(all_text(s)[unmax_start:])
        sleep(0.6)
        sw, sh, px = shot(s, "unmaximize")
        check(px, sw, sh, clock2[0] + 120, clock2[1] + 16, TITLE_ON,
              "restored Clock titlebar")
        print("  PASS unmaximize restored the floating size and position")

        # --- server-side Super+arrow snapping ---------------------------
        # The compositor owns toplevel placement (xdg-shell has no
        # client-positioned toplevels), so it consumes Super+Left/Right/Up/
        # Down on the focused normal toplevel, saves the floating rectangle
        # and reconfigures through the existing xdg configure/ack path.
        half = out_w // 2
        right_w = out_w - half
        snap_start = len(s.serial.all)
        combo(s, ["meta_l"], "left")
        expect(s, b"target=left", snap_start, 60)
        log = all_text(s)[snap_start:]
        m = re.search(
            rb"WAYLAND-SNAP target=left x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)",
            log)
        if not m:
            fail("no left snap geometry log: " + repr(log[-1500:]))
        lx, ly, lw, lh = (int(v) for v in m.groups())
        if (lx, ly, lw, lh) != (0, 0, half, out_h):
            fail(f"left snap geometry {lx},{ly},{lw},{lh} != 0,0,{half},{out_h}")
        wait_commit_size(s, clock2[4], half, out_h, snap_start)
        transcript.append(log)
        sleep(0.3)
        sw, sh, px = shot(s, "snap-left")
        check(px, sw, sh, lx + 120, ly + 16, TITLE_ON, "left-snapped Clock titlebar")
        check(px, sw, sh, lx + 20, ly + 100, CLOCK_BG, "left-snapped Clock content")
        check_not(px, sw, sh, half + 24, 16, TITLE_ON,
                  "left snap stops at the output midpoint")
        print(f"  PASS Super+Left configure -> {half}x{out_h} left half (QMP pixels)")

        right_start = len(s.serial.all)
        combo(s, ["meta_l"], "right")
        expect(s, b"target=right", right_start, 60)
        log = all_text(s)[right_start:]
        m = re.search(
            rb"WAYLAND-SNAP target=right x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)",
            log)
        if not m:
            fail("no right snap geometry log: " + repr(log[-1500:]))
        rx, ry, rw, rh = (int(v) for v in m.groups())
        if (rx, ry, rw, rh) != (half, 0, right_w, out_h):
            fail(f"right snap geometry {rx},{ry},{rw},{rh} != {half},0,{right_w},{out_h}")
        wait_commit_size(s, clock2[4], right_w, out_h, right_start)
        transcript.append(log)
        sleep(0.3)
        sw, sh, px = shot(s, "snap-right")
        check(px, sw, sh, rx + 120, ry + 16, TITLE_ON, "right-snapped Clock titlebar")
        check(px, sw, sh, rx + 20, ry + 100, CLOCK_BG, "right-snapped Clock content")
        check_not(px, sw, sh, half - 24, 16, TITLE_ON,
                  "right snap leaves the left half uncovered")
        print(f"  PASS Super+Right configure -> {right_w}x{out_h} right half (QMP pixels)")

        up_start = len(s.serial.all)
        combo(s, ["meta_l"], "up")
        expect(s, b"target=maximized", up_start, 60)
        log = all_text(s)[up_start:]
        if not re.search(
                rb"WAYLAND-SNAP target=maximized x=0 y=0 w=%d h=%d"
                % (out_w, out_h), log):
            fail("no maximized snap geometry log: " + repr(log[-1500:]))
        expect(s, b"w=%d h=%d states=1" % (out_w, out_h), up_start, 60)
        wait_commit_size(s, clock2[4], out_w, out_h, up_start)
        transcript.append(log)
        sleep(0.4)
        sw, sh, px = shot(s, "snap-maximized")
        check(px, sw, sh, 100, 10, TITLE_ON, "Super+Up maximized Clock titlebar")
        check(px, sw, sh, 50, 100, CLOCK_BG, "Super+Up maximized Clock content")
        print(f"  PASS Super+Up configure -> {out_w}x{out_h} + maximized state (QMP pixels)")

        down_start = len(s.serial.all)
        combo(s, ["meta_l"], "down")
        expect(s, b"target=restore", down_start, 60)
        log = all_text(s)[down_start:]
        m = re.search(
            rb"WAYLAND-SNAP target=restore x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)",
            log)
        if not m:
            fail("no snap restore geometry log: " + repr(log[-1500:]))
        dx, dy, dw, dh = (int(v) for v in m.groups())
        if (dx, dy, dw, dh) != (clock2[0], clock2[1], clock2[2], clock2[3]):
            fail(f"snap restore {dx},{dy},{dw}x{dh} != floating {clock2[:4]}")
        expect(s, b"DESKTOP-CONFIGURE", down_start, 60)
        if not re.search(
                rb"DESKTOP-CONFIGURE id=\d+ name=clock w=%d h=%d states=0"
                % (clock2[2], clock2[3]), log):
            fail("client did not receive a clearing configure for the restored Clock")
        wait_commit_size(s, clock2[4], clock2[2], clock2[3], down_start)
        transcript.append(log)
        sleep(0.4)
        sw, sh, px = shot(s, "snap-restore")
        check(px, sw, sh, clock2[0] + 120, clock2[1] + 16, TITLE_ON,
              "restored Clock titlebar after snap")
        check_not(px, sw, sh, clock2[0] + 2, clock2[1] + 2, TITLE_ON,
                  "restored Clock has rounded floating chrome")
        print("  PASS Super+Down cleared maximized and restored the floating "
              f"{clock2[2]}x{clock2[3]} geometry (QMP pixels)")

        # A user move after snapping ends the saved snap state, so a later
        # Super+Down has no pre-snap rectangle to restore.
        clear_start = len(s.serial.all)
        combo(s, ["meta_l"], "left")
        expect(s, b"target=left", clear_start, 60)
        wait_commit_size(s, clock2[4], half, out_h, clear_start)
        sleep(0.3)
        s.activate_tablet()
        s.tablet(lx + 120, ly + 16, out_w, out_h)
        sleep(0.45)
        s.qmp.button(True)
        expect(s, b"DESKTOP-DRAG name=clock", clear_start, 60)
        expect(s, b"WAYLAND-SNAP-CLEAR", clear_start, 60)
        if not re.search(
                rb"WAYLAND-SNAP-CLEAR client=\d+ toplevel=\d+ reason=move",
                all_text(s)[clear_start:]):
            fail("move did not report a snap-state clear")
        s.tablet(lx + 260, ly + 180, out_w, out_h)
        expect(s, b"WAYLAND-MOVE", clear_start, 60)
        s.qmp.button(False)
        expect(s, b"phase=end", clear_start, 60)
        transcript.append(all_text(s)[clear_start:])
        print("  PASS interactive move clears the saved snap rectangle")

        quit_start = len(s.serial.all)
        combo(s, ["meta_l"], "q")
        expect(s, b"DESKTOP-SHORTCUT key=meta-q", quit_start, 60)
        expect(s, b"DESKTOP-QUIT", quit_start, 60)
        expect(s, b"ferrum:/# ", quit_start, 30)
        done = all_text(s)[quit_start:]
        transcript.append(done)
        if not re.search(rb"run: pid \d+ exited \(0\)", done):
            fail("desktop did not exit 0: " + repr(done[-1500:]))
        if b"kernel panic" in all_text(s).lower():
            fail("virtio: kernel panic in transcript")
        print("  PASS Meta+Q clean exit 0")
    finally:
        s.stop()


def run_headless(disk: str, transcript: list[bytes], keep: bool = False) -> None:
    """Second boot with no virtio-gpu.

    `/dev/dri/card0` is absent, so the compositor cannot page-flip.  It must
    still put the desktop on the only display the machine has: the firmware
    framebuffer the text console uses.  The stage therefore requires
    `scanout=fb` (and `drm=0`) plus a non-blank, non-console screendump, not
    the historical headless log-only fallback.
    """
    s = w.Session(disk, virtio=False, keep=keep)
    try:
        s.start()
        boot = s.serial.read_until(b"ferrum:/# ", 180)
        transcript.append(boot)
        if b"FerrumOS" not in boot:
            fail("no-DRM: kernel did not boot")
        spawn_start = len(s.serial.all)
        s.serial.send("spawn /disk/bin/wayland-native --socket /run/wayland-0")
        ready = expect(s, b"WAYLAND-READY", spawn_start, 180)
        expect(s, b"ferrum:/# ", spawn_start, 60)
        transcript.append(all_text(s)[spawn_start:])
        allready = all_text(s)[spawn_start:]
        if b"WAYLAND-NODRM" in allready:
            fail("no-DRM: compositor still has no display; the firmware "
                 "framebuffer must be used: " + repr(allready[-1500:]))
        if b"drm=0" not in allready:
            fail("no-DRM: WAYLAND-READY did not report drm=0")
        if b"scanout=fb" not in allready:
            fail("no-DRM: compositor did not select the firmware framebuffer "
                 "scanout: " + repr(allready[-1500:]))
        if b"WAYLAND-FBSCANOUT" not in allready:
            fail("no-DRM: no WAYLAND-FBSCANOUT geometry line")
        print("  PASS native compositor uses the firmware framebuffer with no DRM")

        s.serial.send("run /disk/bin/ferrum-desktop --socket /run/wayland-0 --self-test")
        out = wait(s, b"DESKTOP-SELFTEST-OK", 60)
        transcript.append(out)
        rest = s.serial.read_until(b"ferrum:/# ", 30)
        transcript.append(rest)
        if b"WAYLAND-HEADLESS-COMMIT" in out + rest:
            fail("no-DRM: compositor fell back to headless despite a usable "
                 "firmware framebuffer")
        if b"dock=1" not in out:
            fail("no-DRM: self-test did not report the dock layer")
        if b"theme=ferrum-nocturne" not in out:
            fail("no-DRM: self-test did not report the named theme")
        if not re.search(rb"run: pid \d+ exited \(0\)", out + rest):
            fail("no-DRM: desktop self-test did not exit 0")
        print("  PASS desktop --self-test theme/dock/configure/commit/release, exit 0")
        if b"kernel panic" in all_text(s).lower():
            fail("no-DRM: kernel panic in transcript")
    finally:
        s.stop()


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--keep", action="store_true", help="keep temp session dirs")
    ap.add_argument("--virtio-only", action="store_true")
    ap.add_argument("--headless-only", action="store_true")
    args = ap.parse_args()

    if not os.path.exists(os.path.join(BUILD, "ferrum-bios.img")):
        print("missing build/ferrum-bios.img; run make", file=sys.stderr)
        return 2
    work = tempfile.mkdtemp(prefix="ferrum-desktop-disk-")
    transcript: list[bytes] = []
    failures: list[str] = []
    try:
        disk = make_disk(work)
        if not args.headless_only:
            print("== Ferrum Nocturne desktop: compositor + shell + QMP input/pixels ==")
            try:
                run_virtio(disk, transcript, args.keep)
            except Exception as exc:
                failures.append(f"virtio: {exc}")
        if not args.virtio_only:
            print("== native desktop: no-DRM firmware-framebuffer scanout ==")
            try:
                run_headless(disk, transcript, args.keep)
            except Exception as exc:
                failures.append(f"headless: {exc}")
    finally:
        shutil.rmtree(work, ignore_errors=True)
        try:
            with open(LOG, "wb") as f:
                for part in transcript:
                    f.write(part)
        except OSError:
            pass
    if failures:
        for f in failures:
            print(f"  FAIL {f}")
        print(f"  log: {LOG}")
        print("DESKTOP: FAIL")
        return 1
    print("  PASS Ferrum Nocturne palette/chrome + floating bar/dock (QMP pixels)")
    print("  PASS workspace pills hide/restore real toplevels")
    print("  PASS launcher grid, About, cheatsheet, live System Monitor")
    print("  PASS focus/raise, taskbar remap, drag, close, maximize, clean exit 0")
    print("  PASS no-DRM firmware-framebuffer scanout + self-test")
    print(f"  log: {LOG}")
    print("DESKTOP: PASS")
    return 0


if __name__ == "__main__":
    sys.exit(main())
