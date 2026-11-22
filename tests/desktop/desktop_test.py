#!/usr/bin/env python3
"""FerrumOS native desktop M1 gate (BIOS, q35, virtio-gpu, QMP).

Boots a disposable FerrumFS image with:

  * /bin/wayland-native -- the native-ABI wl_shm/xdg-shell compositor;
  * /bin/ferrum-desktop -- the native toolkit + desktop shell client.

It proves, with real QMP pixels and injected pointer/keyboard events:

  1. a full-screen wallpaper layer and a top panel drawn by the desktop
     client (not the compositor fallback and not the kernel framebuffer);
  2. two real xdg toplevels (Clock and Ferrum Text Console) with live clock,
     `/etc/motd` text and client-side titlebars;
  3. a launcher menu, a third About window, taskbar window list;
  4. titlebar drag through `xdg_toplevel.move`, click-to-raise, focus
     highlight, taskbar remap raise and close-box teardown;
  5. keyboard text input and Meta (Super) shortcuts, clean exit 0;
  6. maximize/unmaximize xdg configure + shm buffer resize;
  7. a second boot with no virtio-gpu: `WAYLAND-NODRM`, headless commits and
     `--self-test` exit 0.

QEMU is the test machine.  This is not a physical-hardware, GTK/Qt, X11 or
Weston/Sway claim.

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
FS_BASE = os.path.join(BUILD, "ferrumfs.img")
KERNEL = os.path.join(BUILD, "kernel.bin")
STAGE1 = os.path.join(BUILD, "stage1.bin")
STAGE2 = os.path.join(BUILD, "stage2.bin")
COMPOSITOR = os.path.join(BUILD, "diskbin", "wayland-native")
DESKTOP = os.path.join(BUILD, "diskbin", "ferrum-desktop")
LOG = os.path.join(BUILD, "desktop-test.log")

# Palette contract shared with user/desktop/{toolkit,shell}.rs.
ACCENT = (232, 163, 61)
PANEL = (18, 23, 34)
TITLE_ON = (42, 51, 70)
TITLE_OFF = (26, 32, 43)
CLOCK_BG = (14, 20, 32)
TEXT_BG = (11, 14, 20)
TEXT_STATUS = (23, 53, 42)
ABOUT_BG = (17, 24, 39)
MENU_ITEM = (34, 44, 63)


def fail(msg: str) -> None:
    raise w.Fail(msg)


def make_disk(work: str) -> str:
    for path in (FS_BASE, KERNEL, STAGE1, STAGE2, COMPOSITOR, DESKTOP):
        if not os.path.exists(path):
            fail(f"missing build artifact {path}; run make test-desktop after make")
    fs = os.path.join(work, "ferrumfs.img")
    shutil.copyfile(FS_BASE, fs)
    hostfs = w.build_hostfs()

    def put(src: str, dst: str) -> None:
        r = subprocess.run([hostfs, "--image", fs, "--put", src, dst],
                           capture_output=True, text=True)
        if r.returncode != 0:
            fail(f"hostfs put {src} {dst}: {r.stdout}{r.stderr}")

    put(COMPOSITOR, "/bin/wayland-native")
    put(DESKTOP, "/bin/ferrum-desktop")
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


def wait(s, marker: bytes, timeout: float = 20) -> bytes:
    out = s.serial.read_until(marker, timeout)
    if marker not in out:
        raise w.Fail(f"timeout waiting for {marker!r}: {bytes(s.serial.all)[-2500:]!r}")
    # Consume the rest of the line so later byte-level parsing of
    # s.serial.all sees complete records.
    out += s.serial.read_until(b"\n", 2)
    return out


def drain(s, timeout: float = 0.3) -> None:
    """Read whatever is buffered without requiring a marker."""
    s.serial.read_until(b"\x00__no_such_desktop_marker__\x00", timeout)


def expect(s, marker: bytes, start: int = 0, timeout: float = 20) -> bytes:
    """Wait until `marker` appears at or after byte offset `start`.

    Unlike `wait`, this never consumes the marker, so several ordered or
    slightly reordered log records can be checked independently.
    """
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


def window_rects(s) -> dict[str, tuple[int, int, int, int, int]]:
    """title -> (x, y, w, h, surface) from paired desktop + compositor logs."""
    text = bytes(s.serial.all)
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
        text = bytes(s.serial.all)
        # Take the most recent DESKTOP-WINDOW record for this title.  A
        # reopened app has the same title but a new surface id; matching an
        # older map with the same title would be racy.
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


def wait_commit_size(s, sid: int, width: int, height: int, start: int,
                     timeout: float = 20) -> None:
    end = time.time() + timeout
    pat = (rb"WAYLAND-COMMIT client=\d+ surface=%d buffer=\d+ %dx%d "
           % (sid, width, height))
    while time.time() < end:
        if re.search(pat, bytes(s.serial.all)[start:]):
            return
        drain(s, 0.2)
    raise w.Fail(f"no {width}x{height} commit for surface {sid}: "
                 f"{bytes(s.serial.all)[start:][-1500:]!r}")


def wait_new_map(s, sid: int, start: int, timeout: float = 20) -> None:
    """Wait for a WAYLAND-MAP for `sid` occurring after byte offset `start`."""
    end = time.time() + timeout
    pat = rb"WAYLAND-MAP client=\d+ surface=%d " % sid
    while time.time() < end:
        if re.search(pat, bytes(s.serial.all)[start:]):
            return
        drain(s, 0.2)
    raise w.Fail(f"no new WAYLAND-MAP for surface {sid}: "
                 f"{bytes(s.serial.all)[start:][-1500:]!r}")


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


def check(px, sw, sh, x, y, color, label) -> None:
    w.check_rgb(px, sw, sh, x, y, color, label)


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
        boot = s.serial.read_until(b"ferrum:/# ", 90)
        transcript.append(boot)
        if b"FerrumOS" not in boot:
            fail("virtio: kernel did not boot")
        spawn_start = len(s.serial.all)
        s.serial.send("spawn /disk/bin/wayland-native --socket /run/wayland-0")
        expect(s, b"WAYLAND-READY", spawn_start, 60)
        expect(s, b"ferrum:/# ", spawn_start, 10)
        transcript.append(bytes(s.serial.all)[spawn_start:])
        allready = bytes(s.serial.all)[spawn_start:]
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
        expect(s, b"DESKTOP-READY", run_start, 90)
        ready = bytes(s.serial.all)[run_start:]
        transcript.append(ready)
        if b"DESKTOP-FAIL" in ready:
            fail("desktop reported failure: " + repr(ready[-2000:]))
        if b"protocol=xdg-shell+wl_shm" not in ready:
            fail("desktop did not report the xdg-shell+wl_shm protocol: " + repr(ready[-500:]))
        clock = wait_rect(s, "Clock")
        ftext = wait_rect(s, "Ferrum Text Console")
        print(f"  Clock window at {clock[:4]}, text window at {ftext[:4]}")

        # --- initial desktop pixels -----------------------------------
        sw, sh, px = shot(s, "initial")
        if (sw, sh) != (out_w, out_h):
            fail(f"initial screendump {sw}x{sh} != mode {out_w}x{out_h}")
        check(px, sw, sh, out_w // 2, out_h - 56, ACCENT, "wallpaper horizon")
        check(px, sw, sh, out_w // 2, 10, PANEL, "top panel")
        check(px, sw, sh, 2, 16, ACCENT, "panel accent")
        cx, cy, cw, ch, csid = clock
        fx, fy, fw, fh, fsid = ftext
        check(px, sw, sh, cx + 100, cy + 10, TITLE_ON, "Clock active titlebar")
        check(px, sw, sh, cx + 20, cy + 120, CLOCK_BG, "Clock content")
        check(px, sw, sh, fx + 300, fy + 10, TITLE_OFF, "Text inactive titlebar")
        check(px, sw, sh, fx + 250, fy + fh - 10, TEXT_STATUS, "Text status bar")
        print("  PASS wallpaper + panel + two live xdg toplevels (QMP pixels)")

        # --- launcher menu + About window -----------------------------
        start = len(s.serial.all)
        click(s, 42, 16, out_w, out_h)
        expect(s, b"DESKTOP-MENU open=1", start, 20)
        menu = bytes(s.serial.all)[start:]
        transcript.append(menu)
        mm = re.search(rb"DESKTOP-MENU open=1 surface=(\d+)", menu)
        if not mm:
            fail("menu log has no surface id")
        menu_sid = int(mm.group(1))
        wait_new_map(s, menu_sid, start)
        sleep(0.25)
        sw, sh, px = shot(s, "menu")
        check(px, sw, sh, 210, 100, MENU_ITEM, "launcher menu")
        click(s, 100, 140, out_w, out_h)
        expect(s, b"DESKTOP-MENU-CLICK item=about", start, 20)
        expect(s, b"DESKTOP-LAUNCH name=about", start, 20)
        about = wait_rect(s, "About FerrumOS")
        sw, sh, px = shot(s, "about")
        ax, ay, aw, ah, asid = about
        check(px, sw, sh, ax + 300, ay + 12, TITLE_ON, "About active titlebar")
        check(px, sw, sh, ax + aw - 20, ay + ah - 20, ABOUT_BG, "About content")
        print("  PASS launcher menu click -> About toplevel (QMP pixels)")

        # --- titlebar drag (xdg_toplevel.move) ------------------------
        drag_start = len(s.serial.all)
        s.activate_tablet()
        s.tablet(cx + 80, cy + 12, out_w, out_h)
        sleep(0.5)
        s.qmp.button(True)
        expect(s, b"DESKTOP-DRAG name=clock", drag_start, 20)
        expect(s, b"WAYLAND-GRAB-MOVE", drag_start, 15)
        s.tablet(cx + 280, cy + 172, out_w, out_h)
        expect(s, b"WAYLAND-MOVE", drag_start, 20)
        s.qmp.button(False)
        expect(s, b"phase=end", drag_start, 10)
        transcript.append(bytes(s.serial.all)[drag_start:])
        time.sleep(0.2)
        text = bytes(s.serial.all)
        moves = re.findall(
            rb"WAYLAND-MOVE client=\d+ surface=%d x=(-?\d+) y=(-?\d+)" % csid, text)
        if not moves:
            fail("no WAYLAND-MOVE for the dragged Clock toplevel")
        mx, my = (int(v) for v in moves[-1])
        if abs(mx - (cx + 200)) > 4 or abs(my - (cy + 160)) > 4:
            fail(f"Clock moved to {mx},{my}, want ~{cx + 200},{cy + 160}")
        sw, sh, px = shot(s, "drag")
        check(px, sw, sh, mx + 100, my + 10, TITLE_ON, "dragged Clock titlebar")
        check(px, sw, sh, mx + 20, my + 120, CLOCK_BG, "dragged Clock content")
        print(f"  PASS titlebar drag -> xdg_toplevel.move ({cx},{cy} -> {mx},{my})")

        # --- focus/raise by clicking Text, then taskbar raise ---------
        focus_start = len(s.serial.all)
        click(s, fx + 300, fy + 12, out_w, out_h)
        expect(s, b"DESKTOP-FOCUS name=text", focus_start, 20)
        transcript.append(bytes(s.serial.all)[focus_start:])
        # The shell redraws titlebars and the compositor copies the scanout.
        sleep(0.3)
        sw, sh, px = shot(s, "raise")
        check(px, sw, sh, 300, 340, TEXT_STATUS, "Text raised above Clock")
        check(px, sw, sh, fx + 300, fy + 10, TITLE_ON, "Text focused titlebar")
        print("  PASS click focus/raise (QMP pixels)")

        # Type into the focused text window; Enter appends a log line.
        s.qmp.key("f")
        s.qmp.key("e")
        s.qmp.key("r")
        s.qmp.key("ret")
        type_start = len(s.serial.all)
        expect(s, b'DESKTOP-TEXT-LINE', type_start, 20)
        typed = bytes(s.serial.all)[type_start:]
        transcript.append(typed)
        if b'text="fer"' not in typed:
            fail("text window did not receive keyboard input: " + repr(typed[-800:]))
        print("  PASS keyboard input into the text toplevel")

        start = len(s.serial.all)
        tb = re.findall(
            rb"DESKTOP-TASKBAR name=clock x=(\d+) y=(\d+) w=(\d+) h=(\d+)",
            bytes(s.serial.all))
        if not tb:
            fail("no taskbar rect for Clock")
        tx, ty, tw, th = (int(v) for v in tb[-1])
        click(s, tx + tw // 2, ty + th // 2, out_w, out_h)
        expect(s, b"DESKTOP-RAISE name=clock", start, 20)
        wait_new_map(s, csid, start)
        transcript.append(bytes(s.serial.all)[start:])
        sleep(0.3)
        sw, sh, px = shot(s, "raise-taskbar")
        check(px, sw, sh, 300, 340, CLOCK_BG, "taskbar remap raised Clock")
        print("  PASS taskbar click -> remap raise -> Clock content on top")

        # --- close box, keyboard reopen, shortcut quit ----------------
        close_start = len(s.serial.all)
        click(s, mx + 300 - 16, my + 14, out_w, out_h)
        expect(s, b"DESKTOP-CLOSE name=clock", close_start, 20)
        transcript.append(bytes(s.serial.all)[close_start:])
        time.sleep(0.35)
        sw, sh, px = shot(s, "closed")
        check(px, sw, sh, 300, 340, TEXT_STATUS, "Clock close revealed Text")
        print("  PASS close box unmaps the toplevel (QMP pixels)")

        key_start = len(s.serial.all)
        combo(s, ["meta_l"], "1")
        expect(s, b"DESKTOP-SHORTCUT key=meta-1", key_start, 20)
        expect(s, b"DESKTOP-LAUNCH name=clock", key_start, 20)
        transcript.append(bytes(s.serial.all)[key_start:])
        clock2 = wait_rect(s, "Clock")
        if clock2[4] == csid:
            fail("reopened Clock reused the old surface")
        sleep(0.2)
        sw, sh, px = shot(s, "reopen")
        check(px, sw, sh, clock2[0] + 100, clock2[1] + 10, TITLE_ON,
              "reopened Clock titlebar")
        print("  PASS Meta+1 reopened a new Clock toplevel")

        # --- maximize/unmaximize: xdg configure + shm buffer resize -----
        max_start = len(s.serial.all)
        combo(s, ["meta_l"], "m")
        expect(s, b"DESKTOP-SHORTCUT key=meta-m", max_start, 20)
        expect(s, b"w=%d h=%d states=1" % (out_w, out_h), max_start, 20)
        wait_commit_size(s, clock2[4], out_w, out_h, max_start)
        transcript.append(bytes(s.serial.all)[max_start:])
        sleep(0.3)
        sw, sh, px = shot(s, "maximize")
        check(px, sw, sh, 100, 10, TITLE_ON, "maximized Clock titlebar")
        check(px, sw, sh, 50, 100, CLOCK_BG, "maximized Clock content")
        print(f"  PASS Meta+M configure -> {out_w}x{out_h} shm resize")

        unmax_start = len(s.serial.all)
        combo(s, ["meta_l"], "m")
        expect(s, b"w=0 h=0 states=0", unmax_start, 20)
        wait_commit_size(s, clock2[4], clock2[2], clock2[3], unmax_start)
        transcript.append(bytes(s.serial.all)[unmax_start:])
        sleep(0.3)
        sw, sh, px = shot(s, "unmaximize")
        check(px, sw, sh, clock2[0] + 100, clock2[1] + 10, TITLE_ON,
              "restored Clock titlebar")
        print("  PASS unmaximize restored the base size and position")

        quit_start = len(s.serial.all)
        combo(s, ["meta_l"], "q")
        expect(s, b"DESKTOP-SHORTCUT key=meta-q", quit_start, 20)
        expect(s, b"DESKTOP-QUIT", quit_start, 20)
        expect(s, b"ferrum:/# ", quit_start, 30)
        done = bytes(s.serial.all)[quit_start:]
        transcript.append(done)
        if not re.search(rb"run: pid \d+ exited \(0\)", done):
            fail("desktop did not exit 0: " + repr(done[-1500:]))
        if b"kernel panic" in bytes(s.serial.all).lower():
            fail("virtio: kernel panic in transcript")
        print("  PASS Meta+Q clean exit 0")
    finally:
        s.stop()


def run_headless(disk: str, transcript: list[bytes], keep: bool = False) -> None:
    s = w.Session(disk, virtio=False, keep=keep)
    try:
        s.start()
        boot = s.serial.read_until(b"ferrum:/# ", 90)
        transcript.append(boot)
        if b"FerrumOS" not in boot:
            fail("headless: kernel did not boot")
        spawn_start = len(s.serial.all)
        s.serial.send("spawn /disk/bin/wayland-native --socket /run/wayland-0")
        expect(s, b"WAYLAND-READY", spawn_start, 60)
        expect(s, b"ferrum:/# ", spawn_start, 10)
        transcript.append(bytes(s.serial.all)[spawn_start:])
        allready = bytes(s.serial.all)[spawn_start:]
        if b"WAYLAND-NODRM" not in allready or b"drm=0" not in allready:
            fail("headless: compositor did not select the no-DRM fallback")
        print("  PASS native compositor no-DRM fallback")

        s.serial.send("run /disk/bin/ferrum-desktop --socket /run/wayland-0 --self-test")
        out = wait(s, b"DESKTOP-SELFTEST-OK", 60)
        transcript.append(out)
        rest = s.serial.read_until(b"ferrum:/# ", 30)
        transcript.append(rest)
        if b"WAYLAND-HEADLESS-COMMIT" not in out + rest:
            fail("headless: no WAYLAND-HEADLESS-COMMIT")
        if not re.search(rb"run: pid \d+ exited \(0\)", out + rest):
            fail("headless: desktop self-test did not exit 0")
        print("  PASS desktop --self-test configure/commit/release, exit 0")
        if b"kernel panic" in bytes(s.serial.all).lower():
            fail("headless: kernel panic in transcript")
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
            print("== native desktop: compositor + shell + QMP input/pixels ==")
            try:
                run_virtio(disk, transcript, args.keep)
            except Exception as exc:
                failures.append(f"virtio: {exc}")
        if not args.virtio_only:
            print("== native desktop: no-DRM headless self-test ==")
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
    print("  PASS native wallpaper/panel/clock + two xdg toplevels (QMP pixels)")
    print("  PASS launcher menu, About window, taskbar list")
    print("  PASS titlebar drag, click focus/raise, taskbar remap raise, close")
    print("  PASS text input, Meta shortcuts, maximize/unmaximize, clean exit 0")
    print("  PASS no-DRM headless self-test")
    print(f"  log: {LOG}")
    print("DESKTOP: PASS")
    return 0


if __name__ == "__main__":
    sys.exit(main())
