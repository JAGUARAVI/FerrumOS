#!/usr/bin/env python3
"""Native webview component gate (BIOS, q35, virtio-gpu, QMP).

Boots a disposable FFS2 image with the native compositor and the
Boa-linked `/bin/webview`, then drives one real xdg_toplevel through:

  * `file://` HTML/CSS/JS and a local HTTP fixture served through slirp;
  * QMP pixels for the rendered page, colour blocks and error page;
  * wl_pointer clicks and wl_keyboard typing/scrolling, with real DOM events;
  * the native kernel text clipboard (Ctrl+A/C/V), checked again by
    `/bin/clipread` after the view exits;
  * a bounded JS<->native bridge in both directions
    (`ferrumOnNative` / `ferrum.postMessage`);
  * link navigation and Backspace history, including a missing-file error;
  * F11 xdg configure/ack resize and the compositor's Escape close policy.

This is one embeddable view, not a second browser engine and not a
WebKit/Chromium/Electron parity claim.  The page is real HTML/CSS/JS and every
pixel expectation comes from a QMP screendump.

Usage: tests/webview/webview_test.py [--keep]
"""

from __future__ import annotations

import argparse
import hashlib
import http.server
import os
import re
import shutil
import subprocess
import sys
import tempfile
import threading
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
WEBVIEW = os.path.join(BUILD, "diskbin", "webview")
SITE = os.path.join(ROOT, "tests", "webview", "site")
HTTP_SITE = os.path.join(ROOT, "tests", "webview", "http")
LOG = os.path.join(BUILD, "webview-test.log")


def fail(msg: str) -> None:
    raise w.Fail(msg)


def workdir() -> str:
    base = os.environ.get("TEST_TMPDIR") or "/tmp"
    os.makedirs(base, exist_ok=True)
    return tempfile.mkdtemp(prefix="ferrum-webview-", dir=base)


def start_http_server():
    class Handler(http.server.SimpleHTTPRequestHandler):
        def __init__(self, *args, **kwargs):
            super().__init__(*args, directory=HTTP_SITE, **kwargs)

        def log_message(self, *args):
            pass

    for port in range(8000, 8020):
        try:
            srv = http.server.ThreadingHTTPServer(("127.0.0.2", port), Handler)
        except OSError:
            continue
        threading.Thread(target=srv.serve_forever, daemon=True).start()
        return srv, port
    fail("no free HTTP port on 127.0.0.2:8000..8019")


def check_abi() -> None:
    size = os.path.getsize(WEBVIEW)
    if size > 6 * 1024 * 1024:
        fail(f"webview is {size} bytes, above the 6 MiB native cap")
    r = subprocess.run(["readelf", "-h", "-l", "-d", WEBVIEW],
                       capture_output=True, text=True)
    if r.returncode != 0:
        fail(f"readelf failed on {WEBVIEW}: {r.stderr}")
    if "Type:" not in r.stdout or "EXEC" not in r.stdout:
        fail("webview is not a static ET_EXEC")
    if "INTERP" in r.stdout:
        fail("webview has a PT_INTERP")
    if "There is no dynamic section" not in r.stdout:
        fail("webview has a dynamic section")
    print(f"  ABI: static ET_EXEC {size} bytes, no interp/dynamic")


def make_disk(work: str, http_port: int) -> str:
    for path in (FS_BASE, KERNEL, STAGE1, STAGE2, COMPOSITOR, WEBVIEW):
        if not os.path.exists(path):
            fail(f"missing build artifact {path}; run make test-webview")
    fs = os.path.join(work, "ffs2.img")
    shutil.copyfile(FS_BASE, fs)
    hostfs = w.build_hostfs()

    def put(src: str, dst: str) -> None:
        r = subprocess.run([hostfs, "--image", fs, "--put", src, dst],
                           capture_output=True, text=True)
        if r.returncode != 0:
            fail(f"hostfs put {src} {dst}: {r.stdout}{r.stderr}")

    put(COMPOSITOR, "/bin/wayland-native")
    put(WEBVIEW, "/bin/webview")
    with open(os.path.join(SITE, "index.html"), "r", encoding="utf-8") as f:
        index = f.read().replace("__HTTP_URL__", f"http://10.0.2.2:{http_port}/")
    index_path = os.path.join(work, "index.html")
    with open(index_path, "w", encoding="utf-8") as f:
        f.write(index)
    put(index_path, "/webview/index.html")
    put(os.path.join(SITE, "next.html"), "/webview/next.html")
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


def wait(s, marker: bytes, timeout: float = 120) -> bytes:
    out = s.serial.read_until(marker, timeout)
    if marker not in out:
        raise w.Fail(f"timeout waiting for {marker!r}: "
                     f"{bytes(s.serial.all)[-3000:]!r}")
    out += s.serial.read_until(b"\n", 2)
    return out


def expect(s, marker: bytes, start: int = 0, timeout: float = 120) -> bytes:
    end = time.time() + timeout
    while time.time() < end:
        data = bytes(s.serial.all)
        if data.find(marker, start) >= 0:
            return data[start:]
        s.serial.read_until(b"\x00__no_such_webview_marker__\x00", 0.2)
    raise w.Fail(f"timeout waiting for {marker!r}: "
                 f"{bytes(s.serial.all)[start:][-3000:]!r}")


def expect_line(s, marker: bytes, start: int = 0, timeout: float = 120) -> bytes:
    """Wait for a marker and at least the rest of that serial line."""
    end = time.time() + timeout
    while time.time() < end:
        data = bytes(s.serial.all)
        idx = data.find(marker, start)
        if idx >= 0:
            nl = data.find(b"\n", idx)
            if nl >= 0:
                return data[start:nl + 1]
        s.serial.read_until(b"\x00__no_such_webview_marker__\x00", 0.2)
    raise w.Fail(f"timeout waiting for a complete {marker!r} line: "
                 f"{bytes(s.serial.all)[start:][-3000:]!r}")


def latest(s, pattern: bytes, what: str):
    found = None
    for found in re.finditer(pattern, bytes(s.serial.all)):
        pass
    if found is None:
        raise w.Fail(f"no {what} record")
    return found


def target_rect(s, tag: bytes, href: bytes | None = None):
    pattern = rb"\[webview\] target tag=" + tag + rb" x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)"
    if href is not None:
        pattern += rb" href=" + href
    pattern += rb"[^\r\n]*"
    m = None
    for m in re.finditer(pattern, bytes(s.serial.all)):
        pass
    if m is None:
        raise w.Fail(f"no target tag={tag.decode()} href={href!r}")
    return tuple(int(v) for v in m.groups())


def map_rect(s, surface: int):
    end = time.time() + 60
    while time.time() < end:
        m = None
        for m in re.finditer(
            rb"WAYLAND-MAP client=\d+ surface=%d x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)"
            % surface,
            bytes(s.serial.all),
        ):
            pass
        if m is not None:
            return tuple(int(v) for v in m.groups())
        s.serial.read_until(b"\x00__no_such_webview_marker__\x00", 0.2)
    raise w.Fail(f"no WAYLAND-MAP for surface {surface}")


def click(s, wx: int, wy: int, x: int, y: int, out_w: int, out_h: int) -> None:
    s.activate_tablet()
    s.tablet(wx + x, wy + y, out_w, out_h)
    time.sleep(0.45)
    s.qmp.button(True)
    s.qmp.button(False)
    time.sleep(0.45)


def key_down(s, qcode: str) -> None:
    s.qmp.send([{"type": "key", "data": {"down": True,
                "key": {"type": "qcode", "data": qcode}}}])


def key_up(s, qcode: str) -> None:
    s.qmp.send([{"type": "key", "data": {"down": False,
                "key": {"type": "qcode", "data": qcode}}}])


def combo(s, mods: list[str], key: str) -> None:
    for m in mods:
        key_down(s, m)
        time.sleep(0.12)
    key_down(s, key)
    time.sleep(0.10)
    key_up(s, key)
    time.sleep(0.10)
    for m in reversed(mods):
        key_up(s, m)
        time.sleep(0.12)


def count_near(px, width, height, box, rgb, tol=8):
    x0, y0, x1, y1 = box
    tr, tg, tb = rgb
    n = 0
    for y in range(max(0, y0), min(height, y1), 2):
        for x in range(max(0, x0), min(width, x1), 2):
            r, g, b = w.pixel(px, width, x, y)
            if abs(r - tr) <= tol and abs(g - tg) <= tol and abs(b - tb) <= tol:
                n += 1
    return n


def non_bg(px, width, height, box, bg, tol=24):
    x0, y0, x1, y1 = box
    n = 0
    for y in range(max(0, y0), min(height, y1), 2):
        for x in range(max(0, x0), min(width, x1), 2):
            r, g, b = w.pixel(px, width, x, y)
            if abs(r - bg[0]) > tol or abs(g - bg[1]) > tol or abs(b - bg[2]) > tol:
                n += 1
    return n


def region_diff(a, b, width, height, box, step=2):
    x0, y0, x1, y1 = box
    n = 0
    for y in range(max(0, y0), min(height, y1), step):
        for x in range(max(0, x0), min(width, x1), step):
            o = (y * width + x) * 3
            if a[o:o + 3] != b[o:o + 3]:
                n += 1
    return n


def run(disk: str, port: int, keep: bool = False) -> None:
    s = w.Session(disk, virtio=True, keep=keep, guestfwd=[(port, port)])
    transcript: list[bytes] = []
    try:
        s.start()
        boot = s.serial.read_until(b"ferrum:/# ", 300)
        transcript.append(boot)
        if b"KERNEL PANIC" in boot:
            fail("kernel panic during boot")
        if b"FerrumOS" not in boot:
            fail("kernel did not boot")

        spawn_start = len(s.serial.all)
        s.serial.send("spawn /disk/bin/wayland-native --socket /run/wayland-0")
        ready = expect(s, b"WAYLAND-READY", spawn_start, 240)
        transcript.append(ready)
        prompt = s.serial.read_until(b"ferrum:/# ", 60)
        transcript.append(prompt)
        mode = re.search(rb"mode=(\d+)x(\d+)", ready + prompt)
        if not mode:
            fail("compositor did not report an output mode")
        out_w, out_h = int(mode.group(1)), int(mode.group(2))
        print(f"  compositor {out_w}x{out_h}")

        view_start = len(s.serial.all)
        s.serial.send("run /disk/bin/webview --socket /run/wayland-0 file:///disk/webview/index.html")
        vready = expect(s, b"WEBVIEW-WAYLAND-READY", view_start, 300)
        transcript.append(vready)
        m = re.search(
            rb"ready first-commit (\d+)x(\d+) surface=(\d+) app_id=ferrum\.webview",
            bytes(s.serial.all)[view_start:])
        if not m:
            fail("no webview ready line with surface/app_id")
        vw, vh, sid = int(m.group(1)), int(m.group(2)), int(m.group(3))
        if (vw, vh) != (960, 640):
            fail(f"webview surface {vw}x{vh}, want 960x640")
        expect(s, b"WAYLAND-ACK", view_start, 60)
        wx, wy, mw, mh = map_rect(s, sid)
        if (mw, mh) != (vw, vh):
            fail(f"mapped {mw}x{mh} != configured {vw}x{vh}")
        print(f"  webview surface={sid} mapped {wx},{wy} {mw}x{mh}")

        load = expect_line(s, b"[webview] load ok", view_start, 120)
        transcript.append(load)
        if b"title=WEBVIEW-M1" not in load:
            fail(f"file page title missing: {load[-1500:]!r}")
        expect(s, b"bridge native->js msg=hello-from-native", view_start, 120)
        expect(s, b"[jslog] native:hello-from-native", view_start, 120)
        print("  PASS file:// HTML/CSS/JS loaded; native->JS bridge delivered")

        # Wait for the first frame and inspect real QMP pixels.
        time.sleep(1.2)
        shot = os.path.join(BUILD, "webview-index.ppm")
        s.qmp.screendump(shot)
        sw, sh, px = w.read_ppm(shot)
        if (sw, sh) != (out_w, out_h):
            fail(f"screendump {sw}x{sh} != output {out_w}x{out_h}")
        w.save_png(shot, shot[:-4] + ".png")
        transcript.append(f"webview-index.ppm sha256={hashlib.sha256(open(shot, 'rb').read()).hexdigest()}\n".encode())
        box = (wx, wy, wx + mw, wy + mh)
        w.check_rgb(px, sw, sh, wx + 40, wy + 12, (0x1D, 0x4E, 0xD8), "blue hero")
        w.check_rgb(px, sw, sh, wx + 4, wy + 4, (0xFF, 0xFF, 0xFF),
                    "chrome-less white page corner")
        for name, rgb in (("red", (0xD0, 0x20, 0x20)),
                          ("green", (0x20, 0xA0, 0x40)),
                          ("blue", (0x20, 0x40, 0xD0))):
            n = count_near(px, sw, sh, box, rgb)
            if n < 1200:
                fail(f"{name} block only {n} pixels")
        painted = non_bg(px, sw, sh, box, (0xFF, 0xFF, 0xFF))
        if painted < 3000:
            fail(f"page has only {painted} non-white samples")
        print(f"  PASS QMP pixels: hero, RGB blocks, {painted}+ page samples, no chrome")

        inputs = []
        for m in re.finditer(
            rb"\[webview\] target tag=input x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)",
            bytes(s.serial.all),
        ):
            inputs.append(tuple(int(v) for v in m.groups()))
        if len(inputs) < 2:
            fail(f"expected two input targets, got {inputs!r}")
        field, field2 = inputs[0], inputs[1]

        bridge = target_rect(s, b"button")
        # Focus the first input and type two real keys through wl_keyboard.
        click(s, wx, wy, field[0] + field[2] // 2, field[1] + field[3] // 2,
              out_w, out_h)
        for ch in ("x", "y"):
            s.qmp.key(ch)
            time.sleep(0.25)
        typed = expect_line(s, b"bridge js->native msg=TYPE:clipboard-seedxy",
                            view_start, 120)
        transcript.append(typed)
        print("  PASS wl_pointer focus + wl_keyboard typing -> DOM input event")

        # Ctrl+A, Ctrl+C: the host copies the focused value to the kernel
        # clipboard; focus the empty second input and Ctrl+V pastes it.  The
        # page's input listener reports the exact result through the bridge.
        copy_start = len(s.serial.all)
        combo(s, ["ctrl"], "a")
        combo(s, ["ctrl"], "c")
        copied = expect_line(s, b"[webview] clipboard copy", copy_start, 120)
        transcript.append(copied)
        if b"source=input bytes=16 text=clipboard-seedxy" not in copied:
            fail(f"copy did not carry the typed value: {copied[-1200:]!r}")
        click(s, wx, wy, field2[0] + field2[2] // 2, field2[1] + field2[3] // 2,
              out_w, out_h)
        paste_start = len(s.serial.all)
        combo(s, ["ctrl"], "v")
        paste = expect_line(s, b"[webview] clipboard paste", paste_start, 120)
        transcript.append(paste)
        if b"bytes=16 text=clipboard-seedxy" not in paste:
            fail(f"paste bytes wrong: {paste[-1200:]!r}")
        pasted = expect_line(s, b"bridge js->native msg=PASTE:clipboard-seedxy",
                             paste_start, 120)
        transcript.append(pasted)
        print("  PASS kernel text clipboard: copy 16 bytes + paste -> DOM input event")

        # JS->native click and a real style mutation (green state block).
        before_shot = os.path.join(BUILD, "webview-before-bridge.ppm")
        s.qmp.screendump(before_shot)
        bsw, bsh, before = w.read_ppm(before_shot)
        bridge_start = len(s.serial.all)
        click(s, wx, wy, bridge[0] + bridge[2] // 2, bridge[1] + bridge[3] // 2,
              out_w, out_h)
        bridged = expect_line(s, b"bridge js->native msg=BRIDGE-JS-TO-NATIVE",
                              bridge_start, 120)
        transcript.append(bridged)
        time.sleep(0.8)
        after_shot = os.path.join(BUILD, "webview-bridge.ppm")
        s.qmp.screendump(after_shot)
        asw, ash, after = w.read_ppm(after_shot)
        w.save_png(after_shot, after_shot[:-4] + ".png")
        green_before = count_near(before, bsw, bsh, box, (0x16, 0xA3, 0x4A))
        green_after = count_near(after, asw, ash, box, (0x16, 0xA3, 0x4A))
        if green_after < green_before + 200:
            fail(f"JS style/click did not grow green state pixels "
                 f"({green_before} -> {green_after})")
        print(f"  PASS JS->native bridge + click/style repaint "
              f"(green {green_before} -> {green_after})")

        # --- local HTTP ----------------------------------------------------
        http_target = target_rect(s, b"a", f"http://10.0.2.2:{port}/".encode())
        http_start = len(s.serial.all)
        click(s, wx, wy, http_target[0] + http_target[2] // 2,
              http_target[1] + http_target[3] // 2, out_w, out_h)
        http_load = expect_line(s, b"[webview] load ok kind=http status=200", http_start, 180)
        transcript.append(http_load)
        if b"title=WEBVIEW-HTTP" not in http_load:
            fail(f"HTTP title missing: {http_load[-1500:]!r}")
        time.sleep(0.8)
        http_shot = os.path.join(BUILD, "webview-http.ppm")
        s.qmp.screendump(http_shot)
        hsw, hsh, hpx = w.read_ppm(http_shot)
        w.save_png(http_shot, http_shot[:-4] + ".png")
        if count_near(hpx, hsw, hsh, box, (0xEA, 0x58, 0x0C)) < 1000:
            fail("HTTP page orange hero not painted")
        if count_near(hpx, hsw, hsh, box, (0x0F, 0x76, 0x6E)) < 1000:
            fail("HTTP page teal bar not painted")
        print("  PASS local HTTP status=200 page + QMP pixels")

        back_start = len(s.serial.all)
        s.qmp.key("backspace")
        expect(s, b"[webview] back", back_start, 120)
        expect(s, b"title=WEBVIEW-M1", back_start, 120)
        print("  PASS Backspace history returns to the file page")

        # --- navigation to a second local file ----------------------------
        next_target = target_rect(s, b"a", b"next.html")
        next_start = len(s.serial.all)
        click(s, wx, wy, next_target[0] + next_target[2] // 2,
              next_target[1] + next_target[3] // 2, out_w, out_h)
        next_load = expect_line(s, b"[webview] load ok kind=file", next_start, 120)
        transcript.append(next_load)
        if b"title=WEBVIEW-NEXT" not in next_load:
            fail(f"next page title missing: {next_load[-1500:]!r}")
        time.sleep(0.7)
        next_shot = os.path.join(BUILD, "webview-next.ppm")
        s.qmp.screendump(next_shot)
        nsw, nsh, npx = w.read_ppm(next_shot)
        w.save_png(next_shot, next_shot[:-4] + ".png")
        if count_near(npx, nsw, nsh, box, (0x7E, 0x22, 0xCE)) < 800:
            fail("next page purple hero not painted")
        back2 = len(s.serial.all)
        s.qmp.key("backspace")
        expect(s, b"[webview] back", back2, 120)
        expect(s, b"title=WEBVIEW-M1", back2, 120)
        print("  PASS anchor navigation + back across two local files")

        # --- missing file error page --------------------------------------
        broken_target = target_rect(s, b"a", b"/disk/webview/missing.html")
        err_start = len(s.serial.all)
        click(s, wx, wy, broken_target[0] + broken_target[2] // 2,
              broken_target[1] + broken_target[3] // 2, out_w, out_h)
        err = expect_line(s, b"[webview] load error kind=file title=File not found",
                          err_start, 120)
        transcript.append(err)
        time.sleep(0.8)
        err_shot = os.path.join(BUILD, "webview-error.ppm")
        s.qmp.screendump(err_shot)
        esw, esh, epx = w.read_ppm(err_shot)
        w.save_png(err_shot, err_shot[:-4] + ".png")
        if count_near(epx, esw, esh, box, (0x0D, 0x11, 0x17)) < 3000:
            fail("error page dark background is not painted")
        if non_bg(epx, esw, esh, box, (0x0D, 0x11, 0x17)) < 400:
            fail("error page has too little text/graphics")
        back3 = len(s.serial.all)
        s.qmp.key("backspace")
        expect(s, b"[webview] back", back3, 120)
        expect(s, b"title=WEBVIEW-M1", back3, 120)
        print("  PASS missing file renders a real error page and Backspace recovers")

        # --- resize --------------------------------------------------------
        # The error-page back load leaves the view at scroll 0, so the hero
        # is on screen at both the floating and maximized sizes.
        resize_start = len(s.serial.all)
        s.qmp.key("f11")
        expect(s, b"[webviewwl] resize=1280x800", resize_start, 120)
        expect(s, b"WAYLAND-CONFIGURE", resize_start, 15)
        deadline = time.time() + 30
        mpx = None
        msw = msh = 0
        while time.time() < deadline:
            max_shot = os.path.join(BUILD, "webview-max.ppm")
            s.qmp.screendump(max_shot)
            msw, msh, mpx = w.read_ppm(max_shot)
            if (msw, msh) == (out_w, out_h):
                r, g, b = w.pixel(mpx, msw, 140, 20)
                rr, gg, bb = w.pixel(mpx, msw, out_w - 20, 300)
                if (r, g, b) == (0x1D, 0x4E, 0xD8) and (rr, gg, bb) == (0xFF, 0xFF, 0xFF):
                    break
            time.sleep(0.6)
        w.save_png(max_shot, max_shot[:-4] + ".png")
        if (msw, msh) != (out_w, out_h):
            fail("maximized screendump is not the full output")
        w.check_rgb(mpx, msw, msh, 140, 20, (0x1D, 0x4E, 0xD8),
                    "maximized hero")
        w.check_rgb(mpx, msw, msh, out_w - 20, 300, (0xFF, 0xFF, 0xFF),
                    "maximized page reaches the right edge")
        restore = len(s.serial.all)
        s.qmp.key("f11")
        expect(s, b"[webviewwl] resize=960x640", restore, 120)
        print("  PASS F11 xdg configure/ack resize -> 1280x800 -> 960x640")

        # --- wheel scroll --------------------------------------------------
        scroll_shot = os.path.join(BUILD, "webview-scroll-before.ppm")
        s.qmp.screendump(scroll_shot)
        ssw, ssh, spx_before = w.read_ppm(scroll_shot)
        scroll_start = len(s.serial.all)
        s.monitor.command("mouse_move 0 0 -1")
        time.sleep(0.8)
        scrolled = expect_line(s, b"[webview] scroll=", scroll_start, 120)
        transcript.append(scrolled)
        deadline = time.time() + 20
        diff = 0
        spx_after = spx_before
        after_shot = os.path.join(BUILD, "webview-scroll-after.ppm")
        while time.time() < deadline:
            s.qmp.screendump(after_shot)
            asw, ash, spx_after = w.read_ppm(after_shot)
            diff = region_diff(spx_before, spx_after, ssw, ssh, box)
            if diff >= 80:
                break
            time.sleep(0.6)
        w.save_png(after_shot, after_shot[:-4] + ".png")
        if diff < 80:
            fail(f"wheel scroll did not change pixels (diff={diff})")
        print(f"  PASS wl_pointer wheel scroll ({diff} changed samples)")

        # --- close and verify the clipboard outlives the view -------------
        close_start = len(s.serial.all)
        s.qmp.key("esc")
        expect(s, b"[webviewwl] close=request", close_start, 120)
        expect(s, b"[webview] exit status=0", close_start, 120)
        expect(s, b"ferrum:/# ", close_start, 240)
        tail = bytes(s.serial.all)[close_start:]
        transcript.append(tail)
        if not re.search(rb"run: pid \d+ exited \(0\)", tail):
            fail(f"webview did not exit 0: {tail[-1500:]!r}")
        print("  PASS Escape/xdg close -> webview exit 0 -> shell returns")

        clip_start = len(s.serial.all)
        s.serial.send("run /bin/clipread")
        clip = expect_line(s, b"CLIPREAD-END", clip_start, 120)
        transcript.append(clip)
        if b"CLIPREAD-BEGIN len=16" not in clip or b"clipboard-seedxy" not in clip:
            fail(f"kernel clipboard lost the copied value: {clip[-1500:]!r}")
        print("  PASS /bin/clipread reads the copied text after the view exits")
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
    try:
        check_abi()
    except Exception as exc:
        print(f"  FAIL {exc}")
        return 1
    work = workdir()
    server = None
    try:
        server, port = start_http_server()
        print("== native webview component ==")
        disk = make_disk(work, port)
        run(disk, port, args.keep)
    except Exception as exc:
        print(f"  FAIL {exc}")
        print(f"  log: {LOG}")
        return 1
    finally:
        if server:
            server.shutdown()
            server.server_close()
        if not args.keep:
            shutil.rmtree(work, ignore_errors=True)
        else:
            print(f"  kept work dir {work}")
    print("  PASS make test-webview")
    return 0


if __name__ == "__main__":
    sys.exit(main())
