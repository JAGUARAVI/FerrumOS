#!/usr/bin/env python3
"""Native browser as a real Wayland desktop toplevel (BIOS, q35, QMP).

Boots a disposable FFS2 image with the native compositor and the Ferrum
Nocturne desktop shell; the embedded initrd supplies `/bin/browser`.  The
shell's launcher starts the Boa-linked browser as an external xdg_toplevel on
the same compositor; this gate proves:

  * `DESKTOP-BROWSER-SPAWN` + `BROWSER-WAYLAND-READY` with app_id
    `ferrum.browser`, an xdg configure/ack and a mapped 960x640 wl_shm buffer;
  * real QMP pixels for the browser UI (toolbar/page/status) inside the
    compositor's `WAYLAND-MAP` rectangle, not a kernel-console frame;
  * wl_pointer button and wl_pointer.axis/wheel input, wl_keyboard F11 ->
    xdg_toplevel.set_maximized -> 1280x800 configure -> 960x640 restore;
  * keyboard PageDown scroll changes the rendered page;
  * Esc -> compositor xdg_toplevel.close -> browser exit 0 and the desktop
    reaps the child (`DESKTOP-BROWSER-EXIT status=0 exited=1`).

No Firefox/Blitz/GTK/WebKit/ld.so/Linux ABI is involved.  The output is CPU
software composition; this is not physical-hardware, GPU or parity evidence.
"""

from __future__ import annotations

import argparse
import hashlib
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
import wayland_test as w  # noqa: E402
import desktop_test as dt  # noqa: E402

BUILD = os.path.join(ROOT, "build")
FS_BASE = os.path.join(BUILD, "ffs2.img")
KERNEL = os.path.join(BUILD, "kernel.bin")
STAGE1 = os.path.join(BUILD, "stage1.bin")
STAGE2 = os.path.join(BUILD, "stage2.bin")
COMPOSITOR = os.path.join(BUILD, "diskbin", "wayland-native")
DESKTOP = os.path.join(BUILD, "diskbin", "ferrum-desktop")
LOG = os.path.join(BUILD, "browser-desktop-test.log")

TOOL_TOP = (0x17, 0x1E, 0x2A)
PAGE_BG = (0x0D, 0x11, 0x17)
AMBER = (0xE8, 0xA3, 0x3D)
STATUS_BG = (0x0B, 0x10, 0x19)


def make_disk(work: str) -> str:
    for path in (FS_BASE, KERNEL, STAGE1, STAGE2, COMPOSITOR, DESKTOP):
        if not os.path.exists(path):
            dt.fail(f"missing build artifact {path}; run make")
    fs = os.path.join(work, "ffs2.img")
    shutil.copyfile(FS_BASE, fs)
    hostfs = w.build_hostfs()

    def put(src: str, dst: str) -> None:
        r = subprocess.run([hostfs, "--image", fs, "--put", src, dst],
                           capture_output=True, text=True)
        if r.returncode != 0:
            dt.fail(f"hostfs put {src} {dst}: {r.stdout}{r.stderr}")

    put(COMPOSITOR, "/bin/wayland-native")
    put(DESKTOP, "/bin/ferrum-desktop")
    # /bin/browser comes from the embedded initrd, so this gate also proves
    # the Boa browser really fits in the kernel's initrd.
    disk = os.path.join(work, "disk.img")
    r = subprocess.run(
        [sys.executable, os.path.join(ROOT, "tools", "mkdisk.py"),
         "--stage1", STAGE1, "--stage2", STAGE2,
         "--kernel", KERNEL, "--fs", fs, "--out", disk],
        capture_output=True, text=True,
    )
    if r.returncode != 0:
        dt.fail("mkdisk failed:\n" + r.stdout + r.stderr)
    return disk


def sha256(path: str) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def region_diff(a, b, width, height, box):
    x0, y0, x1, y1 = box
    n = 0
    for y in range(max(0, y0), min(height, y1), 3):
        for x in range(max(0, x0), min(width, x1), 3):
            o = (y * width + x) * 3
            if a[o:o + 3] != b[o:o + 3]:
                n += 1
    return n


def non_bg(px, width, height, box, bg, tol=28):
    x0, y0, x1, y1 = box
    n = 0
    for y in range(max(0, y0), min(height, y1), 2):
        for x in range(max(0, x0), min(width, x1), 2):
            r, g, b = w.pixel(px, width, x, y)
            if abs(r - bg[0]) > tol or abs(g - bg[1]) > tol or abs(b - bg[2]) > tol:
                n += 1
    return n


def run(disk: str, keep: bool = False) -> None:
    s = w.Session(disk, virtio=True, keep=keep)
    transcript: list[bytes] = []
    try:
        s.start()
        boot = s.serial.read_until(b"ferrum:/# ", 180)
        transcript.append(boot)
        if b"KERNEL PANIC" in boot:
            dt.fail("kernel panic during boot")
        spawn_start = len(s.serial.all)
        s.serial.send("spawn /disk/bin/wayland-native --socket /run/wayland-0")
        dt.expect(s, b"WAYLAND-READY", spawn_start, 180)
        dt.expect(s, b"ferrum:/# ", spawn_start, 60)
        allready = bytes(s.serial.all)[spawn_start:]
        m = re.search(rb"mode=(\d+)x(\d+)", allready)
        if not m:
            dt.fail("compositor did not report an output mode")
        out_w, out_h = int(m.group(1)), int(m.group(2))
        transcript.append(allready)
        print(f"  native compositor output {out_w}x{out_h}")

        run_start = len(s.serial.all)
        s.serial.send("run /disk/bin/ferrum-desktop --socket /run/wayland-0")
        dt.expect(s, b"DESKTOP-READY", run_start, 180)
        dt.expect(s, b"DESKTOP-FOCUS-FLUSH name=clock", run_start, 30)
        transcript.append(bytes(s.serial.all)[run_start:])

        launcher = dt.rect(s, rb"DESKTOP-LAUNCHER x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)",
                           "launcher")
        menu_start = len(s.serial.all)
        dt.click(s, launcher[0] + launcher[2] // 2, launcher[1] + launcher[3] // 2,
                 out_w, out_h)
        dt.expect(s, b"DESKTOP-MENU open=1", menu_start, 60)
        time.sleep(1.0)  # let the software-composed menu reach the scanout
        item = dt.rect(s, rb"DESKTOP-MENU-ITEM name=browser x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)",
                       "browser launcher item")
        print(f"  launcher Browser tile {item}")
        shot = os.path.join(BUILD, "browser-desktop-menu.ppm")
        s.qmp.screendump(shot)
        sw, sh, px = w.read_ppm(shot)
        w.save_png(shot, shot[:-4] + ".png")
        dt.check(px, sw, sh, item[0] + 10, item[1] + item[3] // 2,
                 (0x1D, 0x24, 0x36), "browser launcher tile")

        browser_start = len(s.serial.all)
        dt.click(s, item[0] + item[2] // 2, item[1] + item[3] // 2,
                 out_w, out_h)
        dt.expect(s, b"DESKTOP-MENU-CLICK item=browser", browser_start, 60)
        dt.expect(s, b"DESKTOP-BROWSER-SPAWN", browser_start, 60)
        ready = dt.expect(s, b"BROWSER-WAYLAND-READY", browser_start, 180)
        transcript.append(ready)
        mm = re.search(
            rb"ready first-commit (\d+)x(\d+) surface=(\d+) app_id=ferrum\.browser",
            bytes(s.serial.all)[browser_start:])
        if not mm:
            dt.fail("no browser ready line with surface/app_id")
        bw, bh, sid = (int(v) for v in mm.groups())
        print(f"  browser toplevel surface={sid} {bw}x{bh} app_id=ferrum.browser")
        dt.expect(s, b"WAYLAND-ACK", browser_start, 60)
        pat = (rb"WAYLAND-MAP client=\d+ surface=%d x=(-?\d+) y=(-?\d+) "
               rb"w=(\d+) h=(\d+)") % sid
        mm = None
        end = time.time() + 30
        while time.time() < end:
            found = re.findall(pat, bytes(s.serial.all))
            if found:
                mm = found[-1]
                break
            dt.drain(s, 0.2)
        if mm is None:
            dt.fail(f"no WAYLAND-MAP for browser surface {sid}: "
                    f"{bytes(s.serial.all)[-1800:]!r}")
        bx, by, mw, mh = (int(v) for v in mm)
        print(f"  mapped at {bx},{by} {mw}x{mh}")
        if (mw, mh) != (bw, bh):
            dt.fail(f"mapped size {mw}x{mh} != configured {bw}x{bh}")
        if bx < 0 or by < 0 or bx + mw > out_w or by + mh > out_h:
            dt.fail("browser toplevel is outside the compositor output")

        time.sleep(1.0)
        shot = os.path.join(BUILD, "browser-desktop.ppm")
        s.qmp.screendump(shot)
        sw, sh, px = w.read_ppm(shot)
        w.save_png(shot, shot[:-4] + ".png")
        transcript.append(f"browser-desktop.ppm sha256={sha256(shot)}\n".encode())
        if (sw, sh) != (out_w, out_h):
            dt.fail(f"screendump {sw}x{sh} != output {out_w}x{out_h}")
        dt.check(px, sw, sh, bx + 30, by + 4, TOOL_TOP, "browser toolbar")
        dt.check(px, sw, sh, bx + mw - 64, by + 23, AMBER, "browser mode chip dot")
        dt.check(px, sw, sh, bx + 20, by + 90, PAGE_BG, "browser page background")
        dt.check(px, sw, sh, bx + 30, by + mh - 10, STATUS_BG, "browser status bar")
        painted = non_bg(px, sw, sh, (bx, by, bx + mw, by + mh), PAGE_BG)
        if painted < 1000:
            dt.fail(f"browser window has only {painted} non-page pixels")
        print(f"  PASS browser xdg_toplevel mapped with real UI pixels ({painted}+)")

        # Pointer button through wl_seat -> wl_pointer.
        ptr_start = len(s.serial.all)
        dt.click(s, bx + mw // 2, by + mh // 2, out_w, out_h)
        dt.expect(s, b"[browserwl] pointer button=272 state=1", ptr_start, 30)
        print("  PASS wl_pointer button reached the browser")

        # Wheel/axis through the PS/2 relative pointer: HMP mouse_move dz.
        scroll_start = len(s.serial.all)
        s.monitor.command("mouse_move 0 0 -1")
        time.sleep(0.5)
        dt.expect(s, b"[browserwl] scroll dy=", scroll_start, 30)
        print("  PASS wl_pointer.axis/wheel scroll reached the browser")

        # Keyboard F11 -> xdg_toplevel.set_maximized -> configure/ack/resize.
        resize_start = len(s.serial.all)
        s.qmp.key("f11")
        dt.expect(s, b"[browserwl] resize=1280x800", resize_start, 60)
        dt.expect(s, b"WAYLAND-CONFIGURE", resize_start, 10)
        time.sleep(1.0)
        shot = os.path.join(BUILD, "browser-desktop-max.ppm")
        s.qmp.screendump(shot)
        sw, sh, px = w.read_ppm(shot)
        w.save_png(shot, shot[:-4] + ".png")
        transcript.append(f"browser-desktop-max.ppm sha256={sha256(shot)}\n".encode())
        if (sw, sh) != (out_w, out_h):
            dt.fail("maximized screendump is not the full output")
        dt.check(px, sw, sh, 30, 4, TOOL_TOP, "maximized browser toolbar")
        dt.check(px, sw, sh, 20, 90, PAGE_BG, "maximized browser page")
        # The frame must be relaid out at the configured size, not drawn at the
        # old 960x640 logical size inside a 1280x800 surface.  Check the far
        # edge of the toolbar, page and status bar; the stale-size bug left
        # uninitialised columns there.
        dt.check(px, sw, sh, out_w - 80, 4, TOOL_TOP,
                 "maximized toolbar reaches the right edge")
        dt.check(px, sw, sh, out_w - 80, 90, PAGE_BG,
                 "maximized page reaches the right edge")
        dt.check(px, sw, sh, out_w - 80, out_h - 10, STATUS_BG,
                 "maximized status bar reaches the right edge")
        print("  PASS F11 maximize -> 1280x800 configure/ack/resize (QMP pixels)")

        restore_start = len(s.serial.all)
        s.qmp.key("f11")
        dt.expect(s, b"[browserwl] resize=960x640", restore_start, 60)
        time.sleep(1.0)
        shot = os.path.join(BUILD, "browser-desktop-restore.ppm")
        s.qmp.screendump(shot)
        sw, sh, px2 = w.read_ppm(shot)
        w.save_png(shot, shot[:-4] + ".png")
        transcript.append(f"browser-desktop-restore.ppm sha256={sha256(shot)}\n".encode())
        if px2 == px:
            dt.fail("restore did not change the framebuffer")
        print("  PASS F11 restore -> 960x640 floating size")

        # Keyboard PageDown scrolls the page: the viewport pixels must move.
        before = px2
        key_start = len(s.serial.all)
        for _ in range(2):
            s.qmp.key("pgdn")
            time.sleep(0.45)
        time.sleep(0.6)
        shot = os.path.join(BUILD, "browser-desktop-scroll.ppm")
        s.qmp.screendump(shot)
        sw, sh, after = w.read_ppm(shot)
        w.save_png(shot, shot[:-4] + ".png")
        transcript.append(f"browser-desktop-scroll.ppm sha256={sha256(shot)}\n".encode())
        diff = region_diff(before, after, sw, sh, (bx + 20, by + 90, bx + mw - 20, by + mh - 40))
        if diff < 80:
            dt.fail(f"PageDown did not visibly scroll the page (diff={diff})")
        print(f"  PASS keyboard PageDown scrolls the page ({diff} changed samples)")

        # --- key translation: every letter must arrive as itself ---------
        # Regression: `translate_key` treated the z-row as contiguous evdev
        # codes, so x/c/v/b/n/m became {,|,},~,DEL,0x80.  Type the alphabet into
        # the focused URL bar (Ctrl+L) and require the browser's own evdev->
        # character log to equal the typed text, which proves the whole path
        # compositor -> wl_keyboard.key -> translate_key.
        letters = "qwertyuiopasdfghjklzxcvbnm"
        key_text_start = len(s.serial.all)
        dt.combo(s, ["ctrl"], "l")
        time.sleep(0.4)
        codes = {}
        for ch in letters:
            s.qmp.key(ch)
            time.sleep(0.22)
        time.sleep(0.6)
        log = bytes(s.serial.all)[key_text_start:].decode("latin-1", "replace")
        transcript.append(bytes(s.serial.all)[key_text_start:])
        for m in re.finditer(r"\[browserwl\] key evdev=(\d+) code=(\d+) mods=", log):
            codes[int(m.group(2))] = True
        expected = {ord(c) for c in letters}
        missing = sorted(chr(c) for c in expected if c not in codes)
        if missing:
            dt.fail(f"letters missing from the browser key log: {missing}; "
                    f"got {sorted(chr(c) for c in codes)}")
        # The compositor's own record proves the wire value is raw evdev: `a`
        # is 30 and `q` is 16, not 38/24 as the +8 hypothesis would require.
        comp = bytes(s.serial.all).decode("latin-1", "replace")
        for name, code in (("a", 30), ("q", 16), ("z", 44), ("m", 50)):
            pat = rb"WAYLAND-INPUT key client=\d+ code=%d state=1" % code
            if not re.search(pat, bytes(s.serial.all)):
                dt.fail(f"compositor never sent evdev {code} for {name!r}")
        print(f"  PASS wl_keyboard.key is raw evdev (a=30 z=44) and all 26 "
              f"letters translate to themselves")

        # Esc is the compositor's close policy for the focused toplevel.
        close_start = len(s.serial.all)
        s.qmp.key("esc")
        dt.expect(s, b"[browserwl] close=request", close_start, 30)
        dt.expect(s, b"WAYLAND-CLIENT-GONE", close_start, 30)
        dt.expect(s, b"DESKTOP-BROWSER-EXIT pid=", close_start, 60)
        text = bytes(s.serial.all)[close_start:].decode("latin-1", "replace")
        if "DESKTOP-BROWSER-EXIT" not in text or "exited=1" not in text:
            dt.fail(f"browser did not exit cleanly: {text[-1200:]!r}")
        if "status=0" not in re.search(r"DESKTOP-BROWSER-EXIT[^\r\n]*", text).group(0):
            dt.fail("browser exit status is not 0")
        transcript.append(bytes(s.serial.all)[close_start:])
        print("  PASS xdg_toplevel.close -> browser exit 0 -> desktop reap")

        s.qmp.key("esc")
        time.sleep(1.0)
        quit_start = len(s.serial.all)
        dt.combo(s, ["meta_l"], "q")
        dt.expect(s, b"DESKTOP-QUIT", quit_start, 30)
        transcript.append(bytes(s.serial.all)[quit_start:])
        print("  PASS desktop clean exit after browser close")
    finally:
        s.stop()
        try:
            with open(LOG, "wb") as f:
                for part in transcript:
                    f.write(part)
        except OSError:
            pass


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--keep", action="store_true")
    args = ap.parse_args()
    if not os.path.exists(os.path.join(BUILD, "ferrum-bios.img")):
        print("missing build/ferrum-bios.img; run make", file=sys.stderr)
        return 2
    work = tempfile.mkdtemp(prefix="ferrum-browser-desktop-")
    try:
        disk = make_disk(work)
        print("== native browser as a Wayland desktop toplevel ==")
        run(disk, args.keep)
    except Exception as exc:
        print(f"  FAIL {exc}")
        print(f"  log: {LOG}")
        print("BROWSER-DESKTOP: FAIL")
        return 1
    finally:
        shutil.rmtree(work, ignore_errors=True)
    print("  log: " + LOG)
    print("BROWSER-DESKTOP: PASS")
    return 0


if __name__ == "__main__":
    sys.exit(main())