#!/usr/bin/env python3
"""FerrumOS desktop (GUI) end-to-end test.

Boots a FerrumOS image under QEMU, drives the graphical desktop through the
QEMU monitor (relative PS/2 mouse movement, HMP mouse buttons) and captures
screenshots at each step.  The terminal's scrollback is also mirrored to the
serial console with the `dump` command, which gives a textual assertion that
`run /bin/hello` really executed and its piped output was captured.

The desktop announces window/menu geometry changes on the serial console as
`[guiwin] ...` and `[guimenu] ...` lines; the test uses those to click exact
title-bar buttons and to assert maximize/restore/minimize/close results.

Usage:
    user/gui/test_gui.py                       # BIOS image, 1024x768
    user/gui/test_gui.py --mode uefi           # UEFI image, 1280x800
    user/gui/test_gui.py --image build/ferrum-bios.img --keep
"""

from __future__ import annotations

import argparse
import os
import re
import select
import shutil
import socket
import subprocess
import sys
import tempfile
import time

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
BUILD = os.path.join(ROOT, "build")

OVMF_CODE = "/usr/share/edk2/x64/OVMF_CODE.4m.fd"
OVMF_VARS = "/usr/share/edk2/x64/OVMF_VARS.4m.fd"

WHITE_CURSOR = (0xF4, 0xF7, 0xFF)  # gfx::cursor fill colour, unique on screen
TOPBAR_H = 40


class Fail(Exception):
    pass


# ---------------------------------------------------------------------------
# PPM / PNG helpers
# ---------------------------------------------------------------------------

def read_ppm(path: str):
    data = open(path, "rb").read()
    if not data.startswith(b"P6"):
        raise Fail(f"{path}: not a P6 PPM")
    pos = 2
    fields = []
    while len(fields) < 3:
        while data[pos:pos + 1].isspace():
            pos += 1
        if data[pos:pos + 1] == b"#":
            while data[pos:pos + 1] not in b"\r\n":
                pos += 1
            continue
        start = pos
        while not data[pos:pos + 1].isspace():
            pos += 1
        fields.append(int(data[start:pos]))
    pos += 1
    w, h, mx = fields
    if mx != 255:
        raise Fail(f"{path}: unsupported maxval {mx}")
    px = data[pos:]
    if len(px) != w * h * 3:
        raise Fail(f"{path}: raster {len(px)} != {w*h*3}")
    return w, h, px


def save_png(ppm: str, png: str):
    try:
        from PIL import Image
    except ImportError:
        raise Fail("Pillow is required to write PNG evidence")
    Image.open(ppm).save(png)


def pixel(px, w, x, y):
    o = (y * w + x) * 3
    return px[o], px[o + 1], px[o + 2]


def find_cursor(px, w, h):
    """Locate the mouse pointer by its unique fill colour."""
    target = bytes(WHITE_CURSOR)
    x = px.find(target)
    guard = 0
    while x >= 0:
        off = x
        if off % 3 == 0:
            i = off // 3
            return i % w, i // w
        x = px.find(target, off + 1)
        guard += 1
        if guard > 5000:
            break
    return None


def region_diff(a, b, w, h, box):
    x0, y0, x1, y1 = box
    n = 0
    for y in range(max(0, y0), min(h, y1), 2):
        for x in range(max(0, x0), min(w, x1), 2):
            o = (y * w + x) * 3
            if a[o:o + 3] != b[o:o + 3]:
                n += 1
    return n


def region_diff_dense(a, b, w, h, box):
    x0, y0, x1, y1 = box
    n = 0
    for y in range(max(0, y0), min(h, y1)):
        for x in range(max(0, x0), min(w, x1)):
            o = (y * w + x) * 3
            if a[o:o + 3] != b[o:o + 3]:
                n += 1
    return n


def accent_pixels(px, w, h, box):
    """Count amber focused-chrome pixels (the theme accent is #e8a33d)."""
    x0, y0, x1, y1 = box
    n = 0
    for y in range(max(0, y0), min(h, y1)):
        for x in range(max(0, x0), min(w, x1)):
            r, g, b = pixel(px, w, x, y)
            if r > 200 and 120 < g < 215 and b < 130:
                n += 1
    return n


def bright_pixels(px, w, h, box):
    x0, y0, x1, y1 = box
    n = 0
    for y in range(max(0, y0), min(h, y1), 2):
        for x in range(max(0, x0), min(w, x1), 2):
            r, g, b = pixel(px, w, x, y)
            if r + g + b > 380:
                n += 1
    return n


def stats(px, w, h):
    colors = set()
    warm = cool = 0
    dark = 0
    for y in range(0, h, 5):
        for x in range(0, w, 5):
            r, g, b = pixel(px, w, x, y)
            colors.add((r, g, b))
            if r > 150 and r > g + 25 and g >= b:
                warm += 1
            if b > 120 and b > r + 25:
                cool += 1
            if r + g + b < 90:
                dark += 1
    return {"colors": len(colors), "warm": warm, "cool": cool, "dark": dark}


# ---------------------------------------------------------------------------
# sockets
# ---------------------------------------------------------------------------

def connect_unix(path: str, timeout=15.0) -> socket.socket:
    deadline = time.monotonic() + timeout
    last = None
    while time.monotonic() < deadline:
        s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        try:
            s.connect(path)
            s.setblocking(False)
            return s
        except OSError as exc:
            last = exc
            s.close()
            time.sleep(0.05)
    raise Fail(f"cannot connect {path}: {last}")


class Serial:
    def __init__(self, sock):
        self.sock = sock
        self.buf = bytearray()

    def read_until(self, needle: bytes, timeout=30.0) -> bytes:
        deadline = time.monotonic() + timeout
        while True:
            idx = self.buf.find(needle)
            if idx >= 0:
                out = bytes(self.buf[:idx + len(needle)])
                del self.buf[:idx + len(needle)]
                return out
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise Fail(f"serial timeout waiting for {needle!r}; tail={bytes(self.buf[-400:])!r}")
            r, _, _ = select.select([self.sock], [], [], min(0.2, remaining))
            if r:
                chunk = self.sock.recv(65536)
                if not chunk:
                    raise Fail("serial closed")
                self.buf += chunk

    def drain(self, seconds=0.3) -> bytes:
        end = time.monotonic() + seconds
        out = bytearray()
        while time.monotonic() < end:
            r, _, _ = select.select([self.sock], [], [], 0.05)
            if r:
                chunk = self.sock.recv(65536)
                if not chunk:
                    break
                out += chunk
        return bytes(out)

    def send(self, data: bytes):
        self.sock.setblocking(True)
        self.sock.sendall(data)
        self.sock.setblocking(False)


class Monitor:
    def __init__(self, sock):
        self.sock = sock
        self.buf = bytearray()
        self._read_prompt(10)

    def _read_prompt(self, timeout):
        deadline = time.monotonic() + timeout
        while True:
            if b"(qemu)" in self.buf:
                text = bytes(self.buf)
                idx = text.rindex(b"(qemu)") + 6
                self.buf.clear()
                return text[:idx]
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise Fail(f"monitor timeout: {bytes(self.buf)!r}")
            r, _, _ = select.select([self.sock], [], [], min(0.2, remaining))
            if r:
                chunk = self.sock.recv(65536)
                if not chunk:
                    raise Fail("monitor closed")
                self.buf += chunk

    def cmd(self, line: str, timeout=20.0) -> bytes:
        self.sock.setblocking(True)
        self.sock.sendall(line.encode() + b"\n")
        self.sock.setblocking(False)
        return self._read_prompt(timeout)

    def screendump(self, path: str):
        # Remove the old file first so a delayed write cannot be mistaken for
        # the new frame.
        try:
            os.unlink(path)
        except FileNotFoundError:
            pass
        self.cmd(f"screendump {path}")
        deadline = time.monotonic() + 5
        while time.monotonic() < deadline:
            if os.path.exists(path) and os.path.getsize(path) > 100:
                time.sleep(0.03)
                return
            time.sleep(0.02)
        raise Fail(f"screendump missing: {path}")

    def mouse_move(self, dx: int, dy: int):
        self.cmd(f"mouse_move {dx} {dy}")

    def mouse_button(self, mask: int):
        self.cmd(f"mouse_button {mask}")


# ---------------------------------------------------------------------------
# QEMU session
# ---------------------------------------------------------------------------

class Session:
    def __init__(self, args):
        self.args = args
        self.dir = tempfile.mkdtemp(prefix="ferrum-gui-")
        self.serial_path = os.path.join(self.dir, "serial.sock")
        self.monitor_path = os.path.join(self.dir, "monitor.sock")
        self.shot = os.path.join(self.dir, "shot.ppm")
        self.proc = None
        self.serial = None
        self.monitor = None
        self.log = None

    def start(self):
        a = self.args
        image = os.path.abspath(a.image)
        if not os.path.exists(image):
            raise Fail(f"image not found: {image}")
        cmd = [
            a.qemu, "-M", "q35", "-cpu", "max", "-m", "1024", "-smp", "1",
            "-display", "none", "-no-reboot",
            "-serial", f"unix:{self.serial_path},server=on,wait=on",
            "-monitor", f"unix:{self.monitor_path},server=on,wait=off",
            "-rtc", "base=localtime",
        ]
        if a.kvm:
            cmd.append("-enable-kvm")
        if a.mode == "uefi":
            for f in (OVMF_CODE, OVMF_VARS):
                if not os.path.exists(f):
                    raise Fail(f"OVMF firmware missing: {f}")
            vars_copy = os.path.join(self.dir, "OVMF_VARS.fd")
            shutil.copyfile(OVMF_VARS, vars_copy)
            cmd += [
                "-drive", f"if=pflash,format=raw,readonly=on,file={OVMF_CODE}",
                "-drive", f"if=pflash,format=raw,file={vars_copy}",
                "-drive", f"file={image},format=raw,if=ide",
            ]
        else:
            # PS/2 relative pointer only.  This kernel's virtio-tablet driver
            # still scales ABS coordinates by the text-console grid, so the
            # tablet can only address the top-left 128x48 pixels; use the
            # relative path until that kernel bug is fixed.
            cmd += ["-vga", "std", "-drive", f"file={image},format=raw,if=ide"]
        self.log = open(os.path.join(self.dir, "qemu.log"), "wb")
        self.proc = subprocess.Popen(cmd, stdout=self.log, stderr=subprocess.STDOUT)
        self.serial = Serial(connect_unix(self.serial_path, 20))
        last = None
        for _ in range(40):
            if self.proc.poll() is not None:
                self.log.flush()
                tail = open(self.log.name, "rb").read().decode("utf-8", "replace")
                raise Fail(f"qemu exited early:\n{tail}")
            try:
                self.monitor = Monitor(connect_unix(self.monitor_path, 5))
                last = None
                break
            except (Fail, OSError, ConnectionResetError) as exc:
                last = exc
                time.sleep(0.25)
        if last is not None:
            raise Fail(f"monitor unavailable: {last}")

    def stop(self):
        try:
            if self.monitor:
                self.monitor.cmd("quit", timeout=3)
        except Exception:
            pass
        if self.proc and self.proc.poll() is None:
            self.proc.terminate()
            try:
                self.proc.wait(5)
            except subprocess.TimeoutExpired:
                self.proc.kill()

    def screenshot(self, name: str):
        self.monitor.screendump(self.shot)
        name = f"{name}-{self.args.mode}"
        ppm = os.path.join(BUILD, name + ".ppm")
        png = os.path.join(BUILD, name + ".png")
        if os.path.abspath(self.shot) != os.path.abspath(ppm):
            shutil.copyfile(self.shot, ppm)
        save_png(ppm, png)
        w, h, px = read_ppm(ppm)
        return png, w, h, px

    def screenshot_stable(self, name: str, attempts=10):
        """Capture after the compositor has stopped blitting a torn frame.

        screendump can observe the live framebuffer halfway through the
        desktop's row-by-row blit, which looks like a frame without a cursor
        (or with kernel console diagnostics still overlaid).  Take repeated
        captures until two consecutive frames agree and the pointer is
        present; the named file is overwritten each time so the last one is
        the evidence.
        """
        png = w = h = None
        px = None
        last = None
        for _ in range(attempts):
            png, w, h, px = self.screenshot(name)
            if find_cursor(px, w, h) is None:
                last = None
                time.sleep(0.25)
                continue
            if last is not None:
                diff = region_diff(last, px, w, h, (0, 0, w, h))
                if diff < 2500:
                    return png, w, h, px
            last = px
            time.sleep(0.30)
        return png, w, h, px

    def read_event(self, marker: bytes, timeout=30.0) -> str:
        """Wait for a desktop event line starting with `marker`."""
        data = self.serial.read_until(marker, timeout)
        data += self.serial.read_until(b"\n", timeout)
        return data.decode("latin-1", "replace")

    def query_cursor(self, timeout=6.0):
        """Read the settled pointer position via the middle-button probe.

        The probe is a real PS/2 button packet, so it is ordered after every
        preceding mouse_move.  That makes it a reliable barrier under TCG,
        unlike a screenshot that may show a previous compositor frame.  The
        press is held long enough that the PS/2 poll timer cannot coalesce it
        with the release, and it is retried if the guest was busy.
        """
        last = None
        for _ in range(4):
            self.monitor.mouse_button(2)  # QEMU HMP middle button
            time.sleep(0.25)
            self.monitor.mouse_button(0)
            try:
                line = self.read_event(b"[guicursor]", timeout)
            except Fail as exc:
                last = exc
                time.sleep(0.15)
                continue
            m = re.search(r"x=(-?\d+) y=(-?\d+)", line)
            if not m:
                raise Fail(f"cursor probe malformed: {line!r}")
            return int(m.group(1)), int(m.group(2))
        raise Fail(f"cursor probe got no response: {last}")


# ---------------------------------------------------------------------------
# input helpers
# ---------------------------------------------------------------------------

KEYNAMES = {
    " ": "spc", "/": "slash", ".": "dot", "-": "minus", "=": "equal",
    ",": "comma", ";": "semicolon", "'": "apostrophe", "\\": "backslash",
    "[": "bracket_left", "]": "bracket_right", "`": "grave_accent",
    ":": "shift-semicolon", "_": "shift-minus", "?": "shift-slash",
    "!": "shift-1", "*": "shift-8",
}


def key_sequence(text: str):
    out = []
    for ch in text:
        if ch in KEYNAMES:
            out.append(KEYNAMES[ch])
        elif ch.isalpha():
            out.append(ch.lower() if ch.islower() else "shift-" + ch.lower())
        elif ch.isdigit():
            out.append(ch)
        elif ch == "\n":
            out.append("ret")
        else:
            raise Fail(f"no key mapping for {ch!r}")
    return out


class Driver:
    def __init__(self, sess: Session, log):
        self.s = sess
        self.log = log
        self.w = 0
        self.h = 0
        self.px = b""

    def refresh(self, name="probe"):
        png, w, h, px = self.s.screenshot_stable(name, attempts=4)
        self.w, self.h, self.px = w, h, px
        return px

    def cursor(self):
        for _ in range(6):
            pos = find_cursor(self.px, self.w, self.h)
            if pos is not None:
                return pos
            time.sleep(0.15)
            self.refresh("probe")
        raise Fail("mouse pointer not found in screenshot")

    def wait_region_change(self, prev, box, threshold, timeout=10.0):
        """Wait until a screen region differs from `prev` in two frames."""
        deadline = time.monotonic() + timeout
        diff = 0
        hits = 0
        while time.monotonic() < deadline:
            self.refresh("probe")
            diff = region_diff(prev, self.px, self.w, self.h, box)
            if diff > threshold:
                hits += 1
                if hits >= 2:
                    return diff
            else:
                hits = 0
            time.sleep(0.3)
        return diff

    def move_to(self, x: int, y: int, attempts=8):
        # PS/2 relative movement under TCG is lossy.  Send a bounded burst,
        # then use the middle-button cursor probe (same mouse stream, so it is
        # ordered after the burst) instead of a screenshot that may still show
        # an old compositor frame.  Correct from the reported position.
        last = (0, 0)
        for _ in range(attempts):
            cx, cy = self.s.query_cursor()
            last = (cx, cy)
            dx, dy = x - cx, y - cy
            if abs(dx) <= 1 and abs(dy) <= 1:
                return
            self._send_delta(dx, dy, 120)
        raise Fail(f"pointer did not reach ({x},{y}); at {last}")

    def _send_delta(self, dx: int, dy: int, step: int):
        xs = []
        while dx:
            v = max(-step, min(step, dx))
            xs.append(v)
            dx -= v
        ys = []
        while dy:
            v = max(-step, min(step, dy))
            ys.append(v)
            dy -= v
        for i in range(max(len(xs), len(ys))):
            sx = xs[i] if i < len(xs) else 0
            sy = ys[i] if i < len(ys) else 0
            self.s.monitor.mouse_move(sx, sy)

    def click(self, x: int, y: int):
        self.move_to(x, y)
        self.s.monitor.mouse_button(1)
        time.sleep(0.25)
        self.s.monitor.mouse_button(0)
        time.sleep(0.40)

    def right_click(self, x: int, y: int):
        self.move_to(x, y)
        self.s.monitor.mouse_button(4)  # QEMU HMP: 1=L, 2=M, 4=R
        time.sleep(0.20)
        self.s.monitor.mouse_button(0)
        time.sleep(0.40)

    def drag(self, x: int, y: int, dx: int, dy: int, settle=0.45):
        self.move_to(x, y)
        time.sleep(0.10)
        self.s.monitor.mouse_button(1)
        time.sleep(0.20)
        steps = max(1, (abs(dx) + abs(dy) + 7) // 8)
        for _ in range(steps):
            sx = max(-10, min(10, dx))
            sy = max(-10, min(10, dy))
            self.s.monitor.mouse_move(sx, sy)
            dx -= sx
            dy -= sy
            time.sleep(0.06)
        time.sleep(0.35)
        self.s.monitor.mouse_button(0)
        time.sleep(settle)

    def keys(self, text: str, delay=0.02):
        # The kernel mirrors COM1 input into the GUI event queue, which is far
        # faster and more reliable than QEMU HMP sendkey under TCG.  Keep a
        # tiny pause so the desktop can render the final state.
        self.s.serial.send(text.encode())
        time.sleep(max(0.15, delay * len(text) + 0.10))

    def key_bytes(self, data: bytes, settle=0.35):
        self.s.serial.send(data)
        time.sleep(settle)

    def hotkey(self, combo: str):
        self.s.monitor.cmd(f"sendkey {combo}")
        time.sleep(0.2)


# ---------------------------------------------------------------------------
# geometry helpers
# ---------------------------------------------------------------------------

def parse_rect(text, key):
    m = re.search(r"\b" + re.escape(key) + r"@(-?\d+),(-?\d+),(\d+),(\d+)", text)
    if not m:
        raise Fail(f"geometry token {key}@ missing from {text[-500:]!r}")
    return tuple(int(v) for v in m.groups())


def parse_scalar(text, key):
    m = re.search(r"\b" + re.escape(key) + r"=(-?\d+)", text)
    if not m:
        raise Fail(f"geometry token {key} missing from {text[-500:]!r}")
    return int(m.group(1))


def parse_event_geom(line):
    m = re.search(r"x=(-?\d+) y=(-?\d+) w=(-?\d+) h=(-?\d+)", line)
    if not m:
        raise Fail(f"event geometry missing: {line!r}")
    return tuple(int(v) for v in m.groups())


def parse_menu(line):
    m = re.search(
        r"x=(-?\d+) y=(-?\d+) w=(-?\d+) h=(-?\d+) head=(-?\d+) item=(-?\d+)",
        line,
    )
    if not m:
        raise Fail(f"menu geometry missing: {line!r}")
    return tuple(int(v) for v in m.groups())


# ---------------------------------------------------------------------------
# test
# ---------------------------------------------------------------------------

def run(args) -> int:
    os.makedirs(BUILD, exist_ok=True)
    log = []
    shots = []
    failures = []

    def note(msg):
        print(msg, flush=True)
        log.append(msg)

    def check(cond, msg):
        if cond:
            note(f"  PASS  {msg}")
        else:
            note(f"  FAIL  {msg}")
            failures.append(msg)

    def shot(name):
        png, w, h, px = sess.screenshot_stable(name)
        shots.append(png)
        d.w, d.h, d.px = w, h, px
        note(f"  screenshot {png}  {w}x{h}")
        return px

    def wait_region(before, box, threshold, timeout=12):
        return d.wait_region_change(before, box, threshold, timeout)

    def wait_accent(box, minimum, timeout=12):
        deadline = time.monotonic() + timeout
        n = 0
        while time.monotonic() < deadline:
            d.refresh("probe")
            n = accent_pixels(d.px, d.w, d.h, box)
            if n >= minimum:
                return n
            time.sleep(0.35)
        return n

    def wait_task_entry(before, box, timeout=12):
        deadline = time.monotonic() + timeout
        prev = session_region(before, expect_w, *box)
        while time.monotonic() < deadline:
            d.refresh("probe")
            cur = session_region(d.px, expect_w, *box)
            if cur != prev:
                return True
            time.sleep(0.35)
        return False

    sess = Session(args)
    try:
        note(f"booting {args.image} ({args.mode}, kvm={args.kvm})")
        sess.start()
        note(f"  serial: {sess.serial_path}")
        note(f"  monitor: {sess.monitor_path}")

        sess.serial.read_until(b"ferrum:/#", timeout=args.timeout)
        note("boot prompt seen")

        sess.serial.send(b"gui\n")
        boot = sess.serial.read_until(b"[guigeom]", timeout=args.timeout)
        boot += sess.serial.read_until(b"\n", timeout=args.timeout)
        boot = boot.decode("latin-1")
        m = re.search(r"\[guigeom\] (\d+)x(\d+)", boot)
        if not m:
            raise Fail(f"desktop geometry line missing: {boot[-400:]!r}")
        expect_w, expect_h = int(m.group(1)), int(m.group(2))
        tx, ty, tw, th = parse_rect(boot, "terminal")
        fx, fy, fw, fh = parse_rect(boot, "files")
        dock_x, dock_y, dock_w, dock_h = parse_rect(boot, "dock")
        lax, lay, law, lah = parse_rect(boot, "launch")
        task_x, task_y, task_w, task_h = parse_rect(boot, "tasks")
        task_pitch = parse_scalar(boot, "pitch")
        exit_x, exit_y, exit_w, exit_h = parse_rect(boot, "exit")
        ws_x, ws_y, ws_w, ws_h = parse_rect(boot, "ws")
        ws_pitch = parse_scalar(boot, "wspitch")
        close_off, max_off, min_off, btn_y, btn_s = (
            int(v) for v in re.search(
                r"chrome@(\d+),(\d+),(\d+),(\d+),(\d+)", boot
            ).groups()
        )
        grip = parse_scalar(boot, "grip")
        note(f"desktop reports {expect_w}x{expect_h}")
        note(f"terminal@{tx},{ty} {tw}x{th}  files@{fx},{fy} {fw}x{fh}")
        note(f"taskbar@{dock_x},{dock_y} {dock_w}x{dock_h}  apps@{lax},{lay},{law}x{lah}")
        note(f"window chrome close=w-{close_off} max=w-{max_off} min=w-{min_off} y+{btn_y} size={btn_s}")
        time.sleep(0.8)

        d = Driver(sess, log)
        px = shot("gui-01-desktop")
        st = stats(px, expect_w, expect_h)
        note(f"  colours={st['colors']} warm={st['warm']} dark={st['dark']}")
        check((d.w, d.h) == (expect_w, expect_h), "screenshot matches reported framebuffer size")
        check(st["colors"] > 200, "desktop is richly coloured (not a flat rectangle)")
        check(st["warm"] > 25, "amber accent present (theme colours correct)")
        check(st["dark"] > 150, "dark wallpaper present")

        top = pixel(px, expect_w, 6, 60)
        bottom = pixel(px, expect_w, 6, expect_h - 90)
        check(sum(top) != sum(bottom), f"wallpaper has a gradient ({top} -> {bottom})")

        # Top bar and taskbar are visibly distinct surfaces.
        topbar_col = pixel(px, expect_w, 3, 5)
        task_col = pixel(px, expect_w, exit_x - 40, dock_y + dock_h // 2)
        check(sum(topbar_col) < 160, f"top bar surface is drawn ({topbar_col})")
        check(sum(task_col) < 200, f"taskbar surface is drawn ({task_col})")
        check(accent_pixels(px, expect_w, expect_h, (tx, ty, tx + tw, ty + 30)) > 25,
              "focused Terminal title bar carries the amber accent")
        inactive_files = accent_pixels(px, expect_w, expect_h, (fx, fy, fx + fw, fy + 30))
        check(inactive_files < 20, f"inactive Files title bar is muted ({inactive_files} accent px)")

        # The clock really ticks, and the date is part of the live clock chip.
        clock_box = (expect_w - 112, 0, expect_w, TOPBAR_H)
        before_clock = d.px
        clock_diff = 0
        clock_png = None
        for _ in range(5):
            time.sleep(0.9)
            clock_png, _, _, clock_px = sess.screenshot("gui-02-clock")
            clock_diff = region_diff_dense(before_clock, clock_px, expect_w, expect_h, clock_box)
            if clock_diff > 15:
                break
        shots.append(clock_png)
        note(f"  clock chip changed pixels={clock_diff}")
        check(clock_diff > 15, "top-bar clock is live")
        check(bright_pixels(d.px, expect_w, expect_h, clock_box) > 60,
              "clock + date text rendered in the top bar")

        # --- terminal: help, run a child process, mirror scrollback --------
        d.click(tx + tw // 2, ty + 60)
        time.sleep(0.2)
        d.refresh("gui-03-terminal-focus")
        before = d.px
        d.keys("help\n")
        diff = d.wait_region_change(before, (tx, ty, tx + tw, ty + th), 400, timeout=10)
        px = shot("gui-04-help")
        note(f"  terminal changed pixels={diff}")
        check(diff > 400, "'help' output appears in the terminal")

        d.refresh("probe")
        before = d.px
        d.keys("touch /gui-rename\n")
        d.keys("run /bin/hello\n")
        diff = d.wait_region_change(before, (tx, ty, tx + tw, ty + th), 400, timeout=12)
        px = shot("gui-05-run-hello")
        note(f"  terminal changed pixels={diff}")
        check(diff > 400, "run /bin/hello output appears in the terminal")

        before = d.px
        d.keys("touch /tmp/gui-mv\n")
        d.keys("mv /tmp/gui-mv /tmp/gui-mv2\n")
        d.keys("mkdir /tmp/guidir\n")
        d.keys("ls /tmp\n")
        d.keys("rm /tmp/gui-mv2\n")
        d.keys("rm /tmp/guidir\n")
        diff = d.wait_region_change(before, (tx, ty, tx + tw, ty + th), 400, timeout=15)
        shot("gui-05b-terminal-fs")
        note(f"  terminal filesystem commands changed pixels={diff}")
        check(diff > 400, "GUI terminal touch/mv/mkdir/rm produced output")

        d.keys("dump\n")
        dumped = sess.serial.read_until(b"scrollback mirrored", timeout=30).decode("latin-1", "replace")
        check("help" in dumped, "terminal transcript reached serial (prompt)")
        check("Commands" in dumped and "cat <file>" in dumped, "help text captured end-to-end")
        check("hello from userland" in dumped, "run /bin/hello output captured through the pipe")
        check("hello: done" in dumped, "child process exit observed")
        check("mv: /tmp/gui-mv -> /tmp/gui-mv2" in dumped,
              "GUI terminal mv used SYS_RENAME")
        check("mkdir: /tmp/guidir" in dumped,
              "GUI terminal mkdir created a directory")
        check("rm: /tmp/gui-mv2" in dumped and "rm: /tmp/guidir" in dumped,
              "GUI terminal rm removed a file and an empty directory")

        # --- taskbar: focus the background window ---------------------------
        before = d.px
        d.click(task_x + task_pitch + task_w // 2, task_y + 5)
        line = sess.read_event(b"[guiwin] focus files")
        note(f"  event: {line.strip()}")
        check("focus files" in line, "taskbar entry raises the background Files window")
        wait_accent((fx, fy, fx + fw, fy + 30), 25)
        px = shot("gui-06-taskbar-focus")
        files_accent = accent_pixels(px, expect_w, expect_h, (fx, fy, fx + fw, fy + 30))
        term_accent = accent_pixels(px, expect_w, expect_h, (tx, ty, tx + tw, ty + 30))
        note(f"  accent px terminal={term_accent} files={files_accent}")
        check(files_accent > 25, "Files window now has the focused amber chrome")
        check(term_accent < files_accent, "Terminal window is now inactive (muted chrome)")

        # --- maximize / restore --------------------------------------------
        before = d.px
        d.click(fx + fw - max_off, fy + btn_y)
        line = sess.read_event(b"[guiwin] max files")
        note(f"  event: {line.strip()}")
        mx, my, mw, mh = parse_event_geom(line)
        check((mx, my, mw, mh) == (0, TOPBAR_H, expect_w, dock_y - TOPBAR_H),
              f"maximize snaps Files to the work area ({mx},{my} {mw}x{mh})")
        diff = wait_region(before, (0, TOPBAR_H, expect_w, dock_y), 20000)
        px = shot("gui-07-files-maximized")
        note(f"  work-area changed pixels={diff}")
        check(diff > 20000, "maximize visibly repaints the work area")
        check(accent_pixels(px, expect_w, expect_h, (0, TOPBAR_H, expect_w, TOPBAR_H + 30)) > 60,
              "maximized title bar spans the screen")
        max_geom = (mx, my, mw, mh)

        before = px
        d.click(max_geom[0] + max_geom[2] - max_off, max_geom[1] + btn_y)
        line = sess.read_event(b"[guiwin] unmax files")
        note(f"  event: {line.strip()}")
        ux, uy, uw, uh = parse_event_geom(line)
        check((ux, uy, uw, uh) == (fx, fy, fw, fh),
              f"maximize button restores the saved geometry ({ux},{uy} {uw}x{uh})")
        diff = wait_region(before, (0, TOPBAR_H, expect_w, dock_y), 4000)
        px = shot("gui-08-files-restored")
        note(f"  restore changed pixels={diff}")
        check(diff > 4000, "restore visibly changes the work area")
        check(accent_pixels(px, expect_w, expect_h, (fx, fy, fx + fw, fy + 30)) > 25,
              "restored Files window is focused")

        # --- minimize / restore from taskbar --------------------------------
        before = px
        d.click(fx + fw - min_off, fy + btn_y)
        line = sess.read_event(b"[guiwin] min files")
        note(f"  event: {line.strip()}")
        diff = wait_region(before, (fx, fy, fx + fw, fy + fh), 1500)
        px = shot("gui-09-files-minimized")
        note(f"  Files area changed pixels={diff}")
        check(diff > 1500, "minimize removes the Files window from the desktop")
        check(accent_pixels(px, expect_w, expect_h, (tx, ty, tx + tw, ty + 30)) > 20,
              "focus falls back to the Terminal window")
        changed = wait_task_entry(before, (task_x + task_pitch, task_y, task_w, task_h))
        px = shot("gui-09b-taskbar-minimized")
        check(changed, "taskbar entry reflects the minimized state")

        before = px
        d.click(task_x + task_pitch + task_w // 2, task_y + 5)
        line = sess.read_event(b"[guiwin] unmin files")
        note(f"  event: {line.strip()}")
        ux, uy, uw, uh = parse_event_geom(line)
        check((ux, uy, uw, uh) == (fx, fy, fw, fh),
              f"taskbar restores the minimized window ({ux},{uy} {uw}x{uh})")
        diff = wait_region(before, (fx, fy, fx + fw, fy + fh), 1500)
        wait_accent((fx, fy, fx + fw, fy + 30), 25)
        px = shot("gui-10-files-unminimized")
        note(f"  Files area changed pixels={diff}")
        check(diff > 1500, "restored Files window is painted again")
        check(accent_pixels(px, expect_w, expect_h, (fx, fy, fx + fw, fy + 30)) > 25,
              "restored Files window regains focus")

        # --- launcher menu: open Monitor, then About ------------------------
        before = d.px
        d.click(lax + law // 2, lay + 5)
        line = sess.read_event(b"[guimenu] launch")
        note(f"  event: {line.strip()}")
        menx, meny, menw, menh, mhead, mitem = parse_menu(line)
        check(meny + menh <= dock_y, "app menu opens above the taskbar")
        diff = wait_region(before, (menx, meny, menx + menw, meny + menh), 500)
        px = shot("gui-11-apps-menu")
        note(f"  menu changed pixels={diff}")
        check(diff > 500, "app menu is drawn with its four applications")

        before = px
        d.click(menx + menw // 2, meny + mhead + 2 * mitem + mitem // 2)
        line = sess.read_event(b"[guiwin] open monitor")
        note(f"  event: {line.strip()}")
        monx, mony, monw, monh = parse_event_geom(line)
        diff = wait_region(before, (monx, mony, monx + monw, mony + monh), 1000)
        px = shot("gui-12-monitor")
        monitor_px = px
        note(f"  Monitor window changed pixels={diff}")
        check(diff > 1000, "launcher opened the Monitor application")
        check(accent_pixels(px, expect_w, expect_h, (monx, mony, monx + monw, mony + 30)) > 25,
              "Monitor is focused after launching")
        # close Monitor through its title-bar close button
        d.click(monx + monw - close_off, mony + btn_y)
        line = sess.read_event(b"[guiwin] close monitor")
        note(f"  event: {line.strip()}")
        diff = wait_region(monitor_px, (monx, mony, monx + monw, mony + monh), 1000)
        px = shot("gui-13-monitor-closed")
        check(diff > 1000, "Monitor closed from its title bar")

        # About via the same launcher menu.
        before = d.px
        d.click(lax + law // 2, lay + 5)
        line = sess.read_event(b"[guimenu] launch")
        d.click(menx + menw // 2, meny + mhead + 3 * mitem + mitem // 2)
        line = sess.read_event(b"[guiwin] open about")
        note(f"  event: {line.strip()}")
        ax, ay, aw, ah = parse_event_geom(line)
        diff = wait_region(before, (ax, ay, ax + aw, ay + ah), 1000)
        px = shot("gui-14-about")
        note(f"  About window changed pixels={diff}")
        check(diff > 1000, "launcher opened the About application")
        check(bright_pixels(px, expect_w, expect_h, (ax, ay, ax + aw, ay + ah)) > 150,
              "About application renders its content")
        before = px
        d.click(ax + aw - close_off, ay + btn_y)
        line = sess.read_event(b"[guiwin] close about")
        note(f"  event: {line.strip()}")
        wait_region(before, (ax, ay, ax + aw, ay + ah), 1000)
        px = shot("gui-15-about-closed")

        # --- workspaces -----------------------------------------------------
        d.refresh("probe")
        before = d.px
        d.click(ws_x + ws_pitch + ws_w // 2, ws_y + ws_h // 2)
        line = sess.read_event(b"[guiwin] ws 1")
        note(f"  event: {line.strip()}")
        diff = wait_region(before, (0, TOPBAR_H, expect_w, dock_y), 8000)
        px = shot("gui-16-workspace-2")
        note(f"  empty workspace changed pixels={diff}")
        check(diff > 8000, "switching to workspace 2 hides the open windows")
        check(accent_pixels(px, expect_w, expect_h, (ws_x + ws_pitch, ws_y, ws_x + ws_pitch + ws_w, ws_y + ws_h)) > 20,
              "workspace 2 chip is highlighted")

        before = px
        d.click(ws_x + ws_w // 2, ws_y + ws_h // 2)
        line = sess.read_event(b"[guiwin] ws 0")
        note(f"  event: {line.strip()}")
        diff = wait_region(before, (0, TOPBAR_H, expect_w, dock_y), 8000)
        px = shot("gui-17-workspace-1")
        note(f"  restored workspace changed pixels={diff}")
        check(diff > 8000, "switching back to workspace 1 restores the windows")

        # --- desktop context menu via right click ---------------------------
        ctx_x, ctx_y = expect_w // 2, dock_y - 90
        pre_menu = d.px
        menu_line = None
        for attempt in range(3):
            d.right_click(ctx_x, ctx_y)
            try:
                menu_line = sess.read_event(b"[guimenu] desktop", timeout=8)
                break
            except Fail:
                note(f"  right-click attempt {attempt + 1} produced no menu; retrying")
        if menu_line is None:
            raise Fail("desktop context menu did not open")
        note(f"  event: {menu_line.strip()}")
        cmx, cmy, cmw, cmh, _, _ = parse_menu(menu_line)
        diff = wait_region(pre_menu, (cmx, cmy, cmx + cmw, cmy + cmh), 500)
        px = shot("gui-18-desktop-menu")
        menu_px = px
        check(diff > 500, "right-click opens the desktop context menu")
        d.key_bytes(b"\x1b")
        diff = wait_region(menu_px, (cmx, cmy, cmx + cmw, cmy + cmh), 300)
        px = shot("gui-19-desktop-menu-closed")
        check(diff > 300, "Escape dismisses the desktop menu")
        check(accent_pixels(px, expect_w, expect_h, (fx, fy, fx + fw, fy + 30)) > 25,
              "dismissing the menu leaves the focused window open")

        # --- drag and resize the Files window -------------------------------
        before = d.px
        # QEMU HMP mouse_move uses the PS/2 "positive up" convention, which
        # the desktop converts to screen coordinates: +dy moves down.
        d.drag(fx + fw // 2, fy + 12, -64, 40)
        line = sess.read_event(b"[guiwin] move files")
        note(f"  event: {line.strip()}")
        nx, ny, nw, nh = parse_event_geom(line)
        check(nx < fx and ny > fy and (nw, nh) == (fw, fh),
              f"title-bar drag moves the window ({nx},{ny})")
        diff = wait_region(before, (0, TOPBAR_H, expect_w, dock_y), 2000)
        px = shot("gui-20-drag")
        check(diff > 2000, "drag visibly moved the Files window")
        fx, fy = nx, ny

        before = px
        d.drag(fx + fw - 7, fy + fh - 7, 70, 46)
        line = sess.read_event(b"[guiwin] resize files")
        note(f"  event: {line.strip()}")
        nx, ny, nw, nh = parse_event_geom(line)
        check(nw > fw and nh > fh and (nx, ny) == (fx, fy),
              f"bottom-right grip resizes the window ({nw}x{nh})")
        diff = wait_region(before, (fx, fy, fx + nw, fy + nh), 2000)
        px = shot("gui-21-resize")
        check(diff > 2000, "resize visibly changed the window")
        fw, fh = nw, nh

        # --- Files application still works after moving/resizing -----------
        def row_y(i):
            return fy + 30 + 2 + 34 + 6 + 24 * i + 10

        sess.serial.drain(0.2)
        before = d.px
        # Root directories sort as bin, dev, disk, esp, etc, mnt, tmp ...
        # (the old row 2 was /etc before /disk and /esp were added).
        d.click(fx + 80, row_y(4))  # /etc at the current root listing
        diff = d.wait_region_change(before, (fx, fy, fx + fw, fy + fh), 200, timeout=10)
        px = shot("gui-22-files-etc")
        note(f"  /etc listing changed pixels={diff}")
        check(diff > 200, "Files navigated into /etc")
        before = px
        d.click(fx + 80, row_y(1))  # /etc/motd
        preview_line = sess.serial.read_until(b"[gui] preview", timeout=20)
        preview_line += sess.serial.read_until(b"\n", timeout=10)
        preview_msg = preview_line.decode("latin-1", "replace")
        wait_region(before, (fx, fy, fx + fw, fy + fh), 200)
        px = shot("gui-23-file-preview")
        note(f"  serial preview line: {preview_msg.strip()!r}")
        check("preview /etc/" in preview_msg, "Files opened and read a text file")
        check(bright_pixels(px, expect_w, expect_h,
                            (fx + 16, fy + 70, fx + fw - 20, fy + fh - 60)) > 150,
              "file contents rendered in the preview pane")

        # Back to the directory listing.
        before = px
        d.click(fx + 40, fy + 30 + 2 + 15)
        wait_region(before, (fx, fy, fx + fw, fy + fh), 200)
        px = shot("gui-24-files-back")

        # --- Ctrl+Q closes the focused window -------------------------------
        before = d.px
        d.key_bytes(b"\x11")
        line = sess.read_event(b"[guiwin] close files")
        note(f"  event: {line.strip()}")
        diff = wait_region(before, (fx, fy, fx + fw, fy + fh), 1500)
        px = shot("gui-25-ctrlq-closed-files")
        check(diff > 1500, "Ctrl+Q closes the focused Files window")

        # Close the Terminal with its title-bar close button.
        before = d.px
        d.click(tx + tw - close_off, ty + btn_y)
        line = sess.read_event(b"[guiwin] close terminal")
        note(f"  event: {line.strip()}")
        diff = wait_region(before, (tx, ty, tx + tw, ty + th), 1500)
        px = shot("gui-26-terminal-closed")
        check(diff > 1500, "title-bar close button closes the Terminal")

        # --- Ctrl+Q with no windows leaves the desktop ----------------------
        d.key_bytes(b"\x11")
        tail = sess.serial.read_until(b"ferrum:/#", timeout=args.timeout).decode("latin-1", "replace")
        note("serial after Ctrl+Q: " + (tail.strip().splitlines()[-1] if tail.strip() else "<empty>"))
        check("desktop exited (0)" in tail, "Ctrl+Q with no windows exits the desktop cleanly")
        px = shot("gui-27-shell")

        note("")
        note("screenshots:")
        for s in shots:
            note(f"  {s}")

    except Fail as exc:
        note(f"FAILED: {exc}")
        failures.append(str(exc))
        try:
            png, _, _, _ = sess.screenshot("gui-failure")
            shots.append(png)
            note(f"  failure screenshot {png}")
        except Exception:
            pass
    finally:
        try:
            note("qemu log: " + (sess.log.name if hasattr(sess, "log") else "?"))
        except Exception:
            pass
        sess.stop()
        if not args.keep:
            shutil.rmtree(sess.dir, ignore_errors=True)

    note("")
    if failures:
        note(f"RESULT: FAIL ({len(failures)} checks)")
        for f in failures:
            note(f"  - {f}")
        return 1
    note("RESULT: PASS")
    return 0


def session_region(px, w, x, y, rw, rh):
    """Copy a screen region for cheap before/after equality checks."""
    out = bytearray()
    for yy in range(max(0, y), min(y + rh, len(px) // (w * 3))):
        o = (yy * w + x) * 3
        out += px[o:o + rw * 3]
    return bytes(out)


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__,
                                 formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--image", default=os.path.join(BUILD, "ferrum-bios.img"))
    ap.add_argument("--mode", choices=["bios", "uefi"], default="bios")
    ap.add_argument("--qemu", default="qemu-system-x86_64")
    ap.add_argument("--timeout", type=float, default=180.0)
    ap.add_argument("--no-kvm", action="store_true")
    ap.add_argument("--keep", action="store_true", help="keep the temp dir")
    args = ap.parse_args()
    if args.no_kvm:
        args.kvm = False
    else:
        args.kvm = os.path.exists("/dev/kvm")
    if args.mode == "uefi" and args.image.endswith("ferrum-bios.img"):
        args.image = os.path.join(BUILD, "ferrum-uefi.img")
    return run(args)


if __name__ == "__main__":
    sys.exit(main())
