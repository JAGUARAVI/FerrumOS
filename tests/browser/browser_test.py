#!/usr/bin/env python3
"""FerrumOS browser end-to-end test (serial + QEMU monitor).

Boots a *copy* of the BIOS image under QEMU/TCG, types into the browser over
the serial mirror (no KVM, no sendkey latency), clicks real links with the
virtio-tablet absolute pointer (falling back to the PS/2 relative path when
no tablet is present), and captures PNG evidence in build/.

Checks:
  * /bin/browser about:ferrum renders the built-in page (colour/text/scroll)
  * clicking the /etc/motd anchor navigates to file:///etc/motd
  * the Back toolbar button returns to about:ferrum
  * PageDown scrolls the viewport
  * https:// to a reserved .invalid name fails cleanly (no panic, no fallback);
    the full certificate/TLS matrix lives in tests/browser/tls_test.py
  * http://10.0.2.2:8000/ fetches a local styled page whose title is
    BROWSER-HTTP-OK and whose green accent bar appears in the screenshot
  * Ctrl+Q exits with status 0 and the shell prompt returns

Usage:
    tests/browser/browser_test.py
    tests/browser/browser_test.py --image build/ferrum-bios.img --keep
"""

from __future__ import annotations

import argparse
import functools
import http.server
import json
import os
import re
import select
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
BUILD = os.path.join(ROOT, "build")
SITE = os.path.join(ROOT, "tests", "browser", "site")

CURSOR_FILLS = [(0xF4, 0xF7, 0xFF), (0xFF, 0xFF, 0xFF)]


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


def find_cursor(px, w, h, expect=None):
    pts = []
    for fill in CURSOR_FILLS:
        target = bytes(fill)
        x = px.find(target)
        guard = 0
        while x >= 0:
            if x % 3 == 0:
                i = x // 3
                pts.append((i % w, i // w))
            x = px.find(target, x + 1)
            guard += 1
            if guard > 12000:
                break
    if not pts:
        return None
    # Cluster pixels; the 12x19 arrow is the only sizeable cluster of the
    # cursor fill colour (page text uses distinct theme colours).
    clusters = []
    for p in pts:
        placed = False
        for c in clusters:
            if abs(p[0] - c[0]) <= 14 and abs(p[1] - c[1]) <= 20:
                c[2] += 1
                c[0] = min(c[0], p[0])
                c[1] = min(c[1], p[1])
                placed = True
                break
        if not placed:
            clusters.append([p[0], p[1], 1])
    clusters = [c for c in clusters if c[2] >= 8]
    if not clusters:
        clusters = [[p[0], p[1], 1] for p in pts]
    if expect is not None:
        ex, ey = expect
        best = min(clusters, key=lambda c: (c[0] - ex) ** 2 + (c[1] - ey) ** 2)
    else:
        best = max(clusters, key=lambda c: c[2])
    return best[0], best[1]


def stats(px, w, h):
    colors = set()
    warm = cool = green = bright = dark = 0
    for y in range(0, h, 4):
        for x in range(0, w, 4):
            r, g, b = pixel(px, w, x, y)
            colors.add((r, g, b))
            if r > 150 and r > g + 25 and g >= b:
                warm += 1
            if b > 120 and b > r + 25:
                cool += 1
            if g > 130 and g > r + 45 and g > b + 25:
                green += 1
            if r + g + b > 560:
                bright += 1
            if r + g + b < 100:
                dark += 1
    return {
        "colors": len(colors),
        "warm": warm,
        "cool": cool,
        "green": green,
        "bright": bright,
        "dark": dark,
    }


def region_diff(a, b, w, h, box):
    x0, y0, x1, y1 = box
    n = 0
    for y in range(max(0, y0), min(h, y1), 2):
        for x in range(max(0, x0), min(w, x1), 2):
            o = (y * w + x) * 3
            if a[o:o + 3] != b[o:o + 3]:
                n += 1
    return n


def count_near(px, w, h, rgb, tol=24, step=2):
    tr, tg, tb = rgb
    n = 0
    for y in range(0, h, step):
        for x in range(0, w, step):
            r, g, b = pixel(px, w, x, y)
            if abs(r - tr) <= tol and abs(g - tg) <= tol and abs(b - tb) <= tol:
                n += 1
    return n


# ---------------------------------------------------------------------------
# sockets
# ---------------------------------------------------------------------------

def connect_unix(path: str, timeout=30.0) -> socket.socket:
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
        self.transcript = bytearray()

    def read_until(self, needle: bytes, timeout=120.0) -> bytes:
        deadline = time.monotonic() + timeout
        while True:
            idx = self.buf.find(needle)
            if idx >= 0:
                out = bytes(self.buf[:idx + len(needle)])
                del self.buf[:idx + len(needle)]
                self.transcript += out
                return out
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                tail = bytes(self.buf[-600:])
                raise Fail(f"serial timeout waiting for {needle!r}; tail={tail!r}")
            r, _, _ = select.select([self.sock], [], [], min(0.2, remaining))
            if r:
                chunk = self.sock.recv(65536)
                if not chunk:
                    raise Fail("serial closed")
                self.buf += chunk

    def drain(self, seconds=0.4) -> bytes:
        end = time.monotonic() + seconds
        out = bytearray()
        while time.monotonic() < end:
            r, _, _ = select.select([self.sock], [], [], 0.05)
            if r:
                chunk = self.sock.recv(65536)
                if not chunk:
                    break
                out += chunk
        self.transcript += out
        return bytes(out)

    def send(self, data: bytes):
        self.sock.setblocking(True)
        self.sock.sendall(data)
        self.sock.setblocking(False)

    def type_text(self, data: bytes, delay=0.04):
        """Send one byte at a time: the 16550 FIFO/driver drops bursts."""
        for b in data:
            self.send(bytes([b]))
            time.sleep(delay)


class Monitor:
    """HMP monitor.  Used for screenshots, keys and the relative mouse path."""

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
        self.cmd(f"screendump {path}")
        deadline = time.monotonic() + 8
        while time.monotonic() < deadline:
            if os.path.exists(path) and os.path.getsize(path) > 100:
                time.sleep(0.05)
                return
            time.sleep(0.02)
        raise Fail(f"screendump missing: {path}")

    def mouse_move(self, dx: int, dy: int):
        self.cmd(f"mouse_move {dx} {dy}")

    def mouse_button(self, mask: int):
        self.cmd(f"mouse_button {mask}")

    def key(self, name: str):
        self.cmd(f"sendkey {name}")


class QMP:
    """QMP monitor, used for ``input-send-event`` absolute pointer events.

    QEMU 8.2's HMP has no ``input-send-event`` command (it is QMP-only), so
    the test opens a second monitor socket with ``-qmp``.  The wire format is
    the QAPI ``InputEvent`` union:

        {"type": "abs", "data": {"axis": "x", "value": 0..32767}}
        {"type": "abs", "data": {"axis": "y", "value": 0..32767}}
        {"type": "btn", "data": {"button": "left", "down": true}}

    A ``device``/``head`` argument selects a QemuConsole, not an input
    device; leaving it out lets QEMU route each event to the handler that
    accepts that event kind (ABS only reaches the tablet).
    """

    def __init__(self, sock):
        self.sock = sock
        self.buf = bytearray()
        greeting = self._read_json(10)
        if "QMP" not in greeting:
            raise Fail(f"unexpected QMP greeting: {greeting!r}")
        self.cmd("qmp_capabilities")

    def _read_json(self, timeout=20.0):
        deadline = time.monotonic() + timeout
        while True:
            idx = self.buf.find(b"\n")
            if idx >= 0:
                line = bytes(self.buf[:idx]).strip()
                del self.buf[:idx + 1]
                if not line:
                    continue
                try:
                    return json.loads(line)
                except ValueError:
                    continue
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise Fail(f"qmp timeout: {bytes(self.buf)!r}")
            r, _, _ = select.select([self.sock], [], [], min(0.2, remaining))
            if r:
                chunk = self.sock.recv(65536)
                if not chunk:
                    raise Fail("qmp closed")
                self.buf += chunk

    def cmd(self, name: str, args=None):
        msg = {"execute": name}
        if args is not None:
            msg["arguments"] = args
        self.sock.setblocking(True)
        self.sock.sendall(json.dumps(msg).encode() + b"\n")
        self.sock.setblocking(False)
        while True:
            resp = self._read_json(20)
            if "error" in resp:
                raise Fail(f"qmp {name}: {resp['error']}")
            if "return" in resp:
                return resp["return"]
            # async event (SHUTDOWN, RESET, ...): keep reading

    def send_events(self, events):
        return self.cmd("input-send-event", {"events": events})


# ---------------------------------------------------------------------------
# HTTP fixture
# ---------------------------------------------------------------------------

class FixtureHandler(http.server.SimpleHTTPRequestHandler):
    def __init__(self, *args, **kwargs):
        super().__init__(*args, directory=SITE, **kwargs)

    def log_message(self, *args):
        pass

    def do_GET(self):
        if self.path.split("?")[0] == "/redir":
            self.send_response(302)
            self.send_header("Location", "/index.html")
            self.end_headers()
            return
        super().do_GET()


def start_http_server(port: int, bind="127.0.0.2"):
    handler = FixtureHandler
    srv = http.server.ThreadingHTTPServer((bind, port), handler)
    th = threading.Thread(target=srv.serve_forever, daemon=True)
    th.start()
    return srv


# ---------------------------------------------------------------------------
# QEMU session
# ---------------------------------------------------------------------------

class Session:
    def __init__(self, args, machine="q35", disk=None, guestfwd=None):
        self.args = args
        self.machine = machine
        self.disk = disk
        # Optional list of (guest_port, host_port) slirp guestfwd rules;
        # defaults to the single HTTP fixture port used by browser_test.py.
        self.guestfwd = guestfwd
        self.dir = tempfile.mkdtemp(prefix="ferrum-browser-")
        self.serial_path = os.path.join(self.dir, "serial.sock")
        self.monitor_path = os.path.join(self.dir, "monitor.sock")
        self.qmp_path = os.path.join(self.dir, "qmp.sock")
        self.shot = os.path.join(self.dir, "shot.ppm")
        self.proc = None
        self.serial = None
        self.monitor = None
        self.qmp = None
        self.log = None
        self.tablet_index = None

    def start(self):
        a = self.args
        image = os.path.abspath(self.disk or a.image)
        if not os.path.exists(image):
            raise Fail(f"image not found: {image}")
        image_copy = os.path.join(self.dir, "disk.img")
        shutil.copyfile(image, image_copy)
        cmd = [
            a.qemu, "-M", self.machine, "-cpu", "max", "-m", "1024", "-smp", "1",
            "-display", "none", "-no-reboot",
            "-serial", f"unix:{self.serial_path},server=on,wait=on",
            "-monitor", f"unix:{self.monitor_path},server=on,wait=off",
            # HMP lacks input-send-event in QEMU 8.2; QMP has it.
            "-qmp", f"unix:{self.qmp_path},server=on,wait=off",
            "-rtc", "base=localtime",
            "-vga", "std",
            "-device", "virtio-tablet-pci",
        ]
        if a.kvm:
            cmd.append("-enable-kvm")
        if a.net:
            # Fixtures listen on 127.0.0.2; slirp guestfwd maps each selected
            # guest-visible port to the corresponding host server.  Tests that
            # need several TLS endpoints pass an explicit list.
            nc = shutil.which("nc") or "/usr/bin/nc"
            rules = self.guestfwd
            if rules is None:
                rules = [(a.http_port, a.http_port)]
            # -N shuts the socket down as soon as its stdin reaches EOF, so
            # QEMU releases the guestfwd chardev promptly under TCG load.
            if rules:
                fw = ",".join(
                    f"guestfwd=tcp:10.0.2.2:{g}-cmd:{nc} 127.0.0.2 {h}"
                    for g, h in rules
                )
                nic = f"user,model=e1000,host=10.0.2.254,{fw}"
            else:
                nic = "user,model=e1000,host=10.0.2.254"
            cmd += ["-nic", nic]
        else:
            cmd += ["-nic", "none"]
        cmd += ["-drive", f"file={image_copy},format=raw,if=ide"]
        self.log = open(os.path.join(self.dir, "qemu.log"), "wb")
        self.proc = subprocess.Popen(cmd, stdout=self.log, stderr=subprocess.STDOUT)
        self.serial = Serial(connect_unix(self.serial_path, 30))
        last = None
        for _ in range(60):
            if self.proc.poll() is not None:
                self.log.flush()
                tail = open(self.log.name, "rb").read().decode("utf-8", "replace")
                raise Fail(f"qemu exited early:\n{tail[-2000:]}")
            try:
                self.monitor = Monitor(connect_unix(self.monitor_path, 5))
                last = None
                break
            except (Fail, OSError, ConnectionResetError) as exc:
                last = exc
                time.sleep(0.25)
        if last is not None:
            raise Fail(f"monitor unavailable: {last}")
        self.qmp = QMP(connect_unix(self.qmp_path, 5))
        self._detect_tablet()

    def _detect_tablet(self):
        """Pick the absolute path when QEMU exposes a virtio tablet.

        ``info mice`` prints e.g. ``* Mouse #3: QEMU Virtio Tablet
        (absolute)``.  Activate that handler explicitly: QEMU routes a
        button event to the first handler whose mask contains BTN, and
        activation puts the tablet ahead of the legacy PS/2 mouse.
        """
        text = self.monitor.cmd("info mice").decode("latin-1", "replace")
        m = re.search(r"Mouse #(\d+):[^\r\n]*Virtio Tablet", text)
        if m:
            self.tablet_index = int(m.group(1))
            self.monitor.cmd(f"mouse_set {self.tablet_index}")

    def abs_xy(self, px: int, py: int, w: int, h: int):
        """Scale framebuffer pixels to the virtio absolute 0..32767 range."""
        ax = int(round(px * 32767.0 / max(1, w - 1)))
        ay = int(round(py * 32767.0 / max(1, h - 1)))
        return max(0, min(32767, ax)), max(0, min(32767, ay))

    def aim_abs(self, px: int, py: int, w: int, h: int):
        ax, ay = self.abs_xy(px, py, w, h)
        self.qmp.send_events([
            {"type": "abs", "data": {"axis": "x", "value": ax}},
            {"type": "abs", "data": {"axis": "y", "value": ay}},
        ])
        return ax, ay

    def click_abs(self, px: int, py: int, w: int, h: int):
        """Move the virtio tablet and click with explicit BTN_LEFT down/up."""
        ax, ay = self.abs_xy(px, py, w, h)
        pos = [
            {"type": "abs", "data": {"axis": "x", "value": ax}},
            {"type": "abs", "data": {"axis": "y", "value": ay}},
        ]
        self.qmp.send_events(pos)
        time.sleep(0.12)
        self.qmp.send_events(pos + [
            {"type": "btn", "data": {"button": "left", "down": True}},
        ])
        time.sleep(0.10)
        self.qmp.send_events(pos + [
            {"type": "btn", "data": {"button": "left", "down": False}},
        ])
        return ax, ay

    def read_line_after(self, needle: bytes, timeout=120.0) -> bytes:
        pre = self.serial.read_until(needle, timeout)
        line = self.serial.read_until(b"\n", timeout)
        return pre + line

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

    def screenshot(self, name: str, settle=1.2):
        time.sleep(settle)
        self.monitor.screendump(self.shot)
        ppm = os.path.join(BUILD, name + ".ppm")
        png = os.path.join(BUILD, name + ".png")
        shutil.copyfile(self.shot, ppm)
        save_png(ppm, png)
        w, h, px = read_ppm(ppm)
        return png, w, h, px


# ---------------------------------------------------------------------------
# input helpers
# ---------------------------------------------------------------------------

class Driver:
    def __init__(self, sess: Session, note=print):
        self.s = sess
        self.note = note
        self.w = 0
        self.h = 0
        self.px = b""
        self.expect = None

    def refresh(self, name="probe"):
        png, w, h, px = self.s.screenshot(name, settle=0.35)
        self.w, self.h, self.px = w, h, px
        return px

    def cursor(self):
        if self.expect is None:
            self.expect = (self.w // 2, self.h // 2)
        pos = find_cursor(self.px, self.w, self.h, self.expect)
        if pos is None:
            raise Fail("mouse pointer not found in screenshot")
        self.expect = pos
        return pos

    def move_to(self, x: int, y: int, attempts=24):
        for _ in range(attempts):
            cx, cy = self.cursor()
            dx, dy = x - cx, y - cy
            if abs(dx) <= 2 and abs(dy) <= 2:
                return
            while dx or dy:
                sx = max(-6, min(6, dx))
                sy = max(-6, min(6, dy))
                self.s.monitor.mouse_move(sx, sy)
                dx -= sx
                dy -= sy
                self.expect = (self.expect[0] + sx, self.expect[1] + sy)
                time.sleep(0.03)
            time.sleep(0.25)
            last = None
            for _ in range(10):
                self.refresh("probe")
                pos = self.cursor()
                if pos == last:
                    break
                last = pos
                time.sleep(0.08)
        cx, cy = self.cursor()
        if abs(cx - x) > 10 or abs(cy - y) > 10:
            raise Fail(f"pointer did not reach ({x},{y}); at ({cx},{cy})")

    def move_abs(self, x: int, y: int):
        """Aim the tablet and prove the drawn cursor really moved there."""
        ax, ay = self.s.aim_abs(x, y, self.w, self.h)
        time.sleep(0.30)
        pos = None
        for _ in range(8):
            self.refresh("probe-abs")
            pos = find_cursor(self.px, self.w, self.h, expect=(x, y))
            if pos is not None and abs(pos[0] - x) <= 10 and abs(pos[1] - y) <= 10:
                self.expect = pos
                self.note(f"  cursor landed at {pos[0]},{pos[1]} (abs aim {ax},{ay})")
                return pos
            time.sleep(0.12)
        if pos is None:
            raise Fail(f"absolute pointer not found for ({x},{y})")
        raise Fail(f"absolute pointer did not reach ({x},{y}); at ({pos[0]},{pos[1]})")

    def click(self, x: int, y: int):
        """Click at a framebuffer pixel; returns the [browser] navigation line.

        With a virtio tablet the click is an absolute ``input-send-event``
        (this path waits for the navigation and therefore returns the serial
        line).  Without one it falls back to the legacy relative PS/2 path
        and returns None, leaving the wait to the caller.
        """
        if self.s.tablet_index is not None:
            ax, ay = self.s.abs_xy(x, y, self.w, self.h)
            self.note(f"  clicking {x},{y} (virtio-tablet abs {ax},{ay})")
            self.move_abs(x, y)
            self.s.click_abs(x, y, self.w, self.h)
            time.sleep(0.20)
            return self.s.read_line_after(b"[browser] ", 60)
        self.note(f"  clicking {x},{y} (relative PS/2)")
        self.move_to(x, y)
        self.s.monitor.mouse_button(1)
        time.sleep(0.10)
        self.s.monitor.mouse_button(0)
        time.sleep(0.35)
        return None


# ---------------------------------------------------------------------------
# test
# ---------------------------------------------------------------------------

def run(args) -> int:
    os.makedirs(BUILD, exist_ok=True)
    log = []
    shots = []
    failures = []
    server = None
    if args.net:
        # 127.0.0.1:8000 is often occupied on shared hosts; bind the fixture
        # to 127.0.0.2 and fall forward through nearby ports.  Set the chosen
        # port before constructing Session because it builds the QEMU
        # guestfwd rule.
        if args.http_port:
            ports = [args.http_port] + [p for p in range(8000, 8020) if p != args.http_port]
        else:
            ports = list(range(8000, 8020))
        for port in ports:
            try:
                server = start_http_server(port)
                args.http_port = port
                break
            except OSError:
                continue
        if server is None:
            print("browser-test: no free HTTP port on 127.0.0.2:8000..8019")
            return 1
    sess = Session(args)

    def note(msg):
        print(msg, flush=True)
        log.append(msg)

    def check(cond, msg):
        if cond:
            note(f"  PASS  {msg}")
        else:
            note(f"  FAIL  {msg}")
            failures.append(msg)

    def write_logs():
        try:
            text = "\n".join(log) + "\n"
            if sess.serial:
                text += "\n--- serial transcript ---\n"
                text += bytes(sess.serial.transcript).decode("latin-1", "replace")
            mode = "net" if args.net else "offline"
            for name in ("browser-test.log", f"browser-test-{mode}.log"):
                with open(os.path.join(BUILD, name), "w") as f:
                    f.write(text)
            note(f"log: {os.path.join(BUILD, 'browser-test.log')}")
        except Exception:
            pass

    def read_line_after(needle: bytes, timeout=120.0) -> bytes:
        return sess.read_line_after(needle, timeout)

    try:
        if args.net:
            note(f"http fixture on 127.0.0.2:{args.http_port} (site {SITE})")
            note(f"  slirp guestfwd keeps guest URL http://10.0.2.2:{args.http_port}/")
        note(f"booting {args.image} (BIOS, TCG, net={args.net})")
        sess.start()
        note(f"  serial: {sess.serial_path}")
        note(f"  monitor: {sess.monitor_path}")
        if sess.tablet_index is not None:
            note(f"  pointer: virtio-tablet abs (mouse #{sess.tablet_index}, no grab)")
        else:
            note("  pointer: relative PS/2 (mouse_move/mouse_button fallback)")
        boot = sess.serial.read_until(b"ferrum:/#", timeout=args.timeout)
        note("boot prompt seen")
        if b"KERNEL PANIC" in boot:
            raise Fail("kernel panic during boot")

        # --- about:ferrum --------------------------------------------------
        sess.serial.type_text(b"run /bin/browser about:ferrum\n", delay=0.012)
        load = read_line_after(b"[browser] ", timeout=args.timeout)
        note("browser log: " + load.decode("latin-1", "replace").strip())
        check(b"status=about" in load, "about:ferrum loaded")
        check(b"title=FerrumOS Browser" in load, "page <title> parsed")
        geom = read_line_after(b"[browsergeom] ", timeout=30)
        note("geometry: " + geom.decode("latin-1", "replace").strip())
        m = re.search(rb"\[browsergeom\] (\d+)x(\d+) viewport@(\d+),(\d+),(\d+),(\d+)", geom)
        if not m:
            raise Fail(f"browser geometry missing: {geom!r}")
        fw, fh, vx, vy, vw, vh = (int(v) for v in m.groups())
        note(f"framebuffer {fw}x{fh}, viewport {vw}x{vh} at {vx},{vy}")
        d = Driver(sess, note)

        png, w, h, px = sess.screenshot("browser-about", settle=2.0)
        shots.append(png)
        d.w, d.h, d.px = w, h, px
        st = stats(px, w, h)
        note(f"  screenshot {png}  {w}x{h} colors={st['colors']} warm={st['warm']} cool={st['cool']} bright={st['bright']} dark={st['dark']}")
        check((w, h) == (fw, fh), "screenshot matches reported framebuffer size")
        check(st["colors"] > 35, "about page is richly coloured")
        check(st["warm"] > 40, "amber accents present")
        check(st["cool"] > 20, "blue/cyan links or chips present")
        check(st["bright"] > 300, "bright text rendered in the viewport")
        check(st["dark"] > 600, "dark browser/page background present")
        # toolbar logo is amber, URL field is visible, status bar dark
        logo = count_near(px, w, h, (0xF7, 0xC4, 0x6B), tol=40)
        note(f"  amber logo pixels={logo}")
        check(logo > 20, "toolbar brand mark drawn")
        # page heading region should contain large text
        big_bright = 0
        for yy in range(vy + 20, min(h, vy + 150), 2):
            for xx in range(40, min(w - 20, 1000), 2):
                r, g, b = pixel(px, w, xx, yy)
                if r + g + b > 500:
                    big_bright += 1
        note(f"  heading bright pixels={big_bright}")
        check(big_bright > 300, "large heading text visible")

        # --- click the /etc/motd anchor ------------------------------------
        links = re.findall(
            rb"\[browserlink\] (\d+) (-?\d+) (-?\d+) (\d+) (\d+) href=([^\r\n]+)",
            bytes(sess.serial.transcript),
        )
        note(f"  anchors reported: {len(links)}")
        motd = next((l for l in links if l[5].strip() == b"file:///etc/motd"), None)
        check(motd is not None, "about page exposes a file:///etc/motd anchor")
        if motd is None:
            raise Fail("motd link missing")
        ix, iy, iw, ih = (int(v) for v in motd[1:5])
        target_x = ix + iw // 2
        target_y = vy + iy + ih // 2
        check(0 <= ix < vw and 0 <= iy < vh and ix + iw <= vw and iy + ih <= vh,
              "motd anchor is inside the rendered viewport")
        note(f"  clicking motd anchor at {target_x},{target_y}")
        # The about page has been drawn (browser-about.png) before this click.
        load = d.click(target_x, target_y)
        if load is None:
            load = read_line_after(b"[browser] ", timeout=60)
        note("browser log: " + load.decode("latin-1", "replace").strip())
        check(b"url=file:///etc/motd" in load, "anchor click navigated to file:///etc/motd")
        check(b"status=file" in load and b"title=motd" in load, "VFS file read and rendered")
        png, w, h, px = sess.screenshot("browser-file", settle=2.0)
        shots.append(png)
        st = stats(px, w, h)
        note(f"  screenshot {png}  colors={st['colors']} bright={st['bright']}")
        check(st["bright"] > 120, "file page text visible")
        diff = region_diff(d.px, px, w, h, (vx, vy, vx + vw, vy + vh))
        note(f"  viewport changed pixels vs about={diff}")
        check(diff > 1000, "file page replaced the about page")
        d.px = px
        d.w, d.h = w, h

        # --- Back toolbar button -------------------------------------------
        load = d.click(46 + 15, 8 + 15)
        if load is None:
            load = read_line_after(b"[browser] ", timeout=60)
        note("browser log after Back: " + load.decode("latin-1", "replace").strip())
        check(b"status=about" in load, "Back toolbar button returns to about:ferrum")
        time.sleep(1.0)

        # --- scrolling ------------------------------------------------------
        before = sess.screenshot("browser-scroll-before", settle=1.0)[3]
        sess.monitor.key("pgdn")
        time.sleep(1.8)
        png, w, h, after = sess.screenshot("browser-scroll-after", settle=1.0)
        shots.append(png)
        diff = region_diff(before, after, w, h, (vx, vy, vx + vw, vy + vh))
        note(f"  scroll changed pixels={diff}")
        check(diff > 800, "PageDown scrolls the page")
        sess.monitor.key("home")
        time.sleep(0.8)

        # --- HTTPS resolution failure (no panic, no fallback) --------------
        if args.net:
            sess.serial.type_text(b"\x0c", delay=0.15)
            time.sleep(0.2)
            sess.serial.type_text(b"https://does-not-exist.invalid/\n", delay=0.80)
            load = read_line_after(b"[browser] ", timeout=120)
            note("browser log: " + load.decode("latin-1", "replace").strip())
            check(b"status=error" in load, "unresolvable https:// fails cleanly")
            check(b"title=Network error" in load,
                  "unresolvable https:// shows the network error page")
            png, w, h, px = sess.screenshot("browser-tls", settle=1.5)
            shots.append(png)
            st = stats(px, w, h)
            note(f"  screenshot {png} colors={st['colors']} bright={st['bright']}")
            check(st["bright"] > 100, "network error page text visible")
        else:
            note("  HTTPS failure check disabled (--no-net)")

        # --- HTTP -----------------------------------------------------------
        if args.net:
            sess.serial.type_text(b"\x0c", delay=0.15)
            time.sleep(0.2)
            sess.serial.type_text(
                f"http://10.0.2.2:{args.http_port}/\n".encode(), delay=0.80)
            load = read_line_after(b"[browser] ", timeout=120)
            note("browser log: " + load.decode("latin-1", "replace").strip())
            check(b"status=200" in load, "HTTP server answered 200")
            check(b"title=BROWSER-HTTP-OK" in load, "served page title BROWSER-HTTP-OK parsed")
            png, w, h, px = sess.screenshot("browser-http", settle=2.0)
            shots.append(png)
            st = stats(px, w, h)
            note(f"  screenshot {png} colors={st['colors']} green={st['green']} bright={st['bright']}")
            check(st["green"] > 300, "green HTTP fixture accent bar visible")
            check(st["bright"] > 250, "HTTP page body text visible")
            check(st["colors"] > 35, "HTTP page is richly coloured")
            green = count_near(px, w, h, (0x2F, 0xBF, 0x71), tol=28)
            note(f"  exact green accent pixels={green}")
            check(green > 400, "served page green bar/card border rendered")
        else:
            note("  HTTP checks disabled (--no-net)")

        # --- Ctrl+Q ---------------------------------------------------------
        sess.serial.send(b"\x11")
        tail = sess.serial.read_until(b"ferrum:/#", timeout=30)
        note("serial after Ctrl+Q: " + tail.decode("latin-1", "replace").strip().splitlines()[-1])
        check(b"run: pid" in tail and b"exited (0)" in tail, "Ctrl+Q exited the browser with status 0")
        png, w, h, px = sess.screenshot("browser-shell", settle=0.8)
        shots.append(png)
        note(f"shell screenshot {png}")

    except Fail as exc:
        note(f"FAILED: {exc}")
        failures.append(str(exc))
    except Exception as exc:  # noqa: BLE001
        note(f"FAILED: {type(exc).__name__}: {exc}")
        failures.append(str(exc))
    finally:
        if server:
            server.shutdown()
            server.server_close()
        try:
            if sess.serial:
                sess.serial.drain(0.3)
        except Exception:
            pass
        sess.stop()
        write_logs()
        if not args.keep:
            shutil.rmtree(sess.dir, ignore_errors=True)
        else:
            note(f"kept temp dir: {sess.dir}")

    note("")
    note("screenshots:")
    for s in shots:
        note(f"  {s}")
    note("")
    if failures:
        note(f"RESULT: FAIL ({len(failures)} checks)")
        for f in failures:
            note(f"  - {f}")
        write_logs()
        return 1
    note("RESULT: PASS")
    write_logs()
    return 0


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__,
                                 formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--image", default=os.path.join(BUILD, "ferrum-bios.img"))
    ap.add_argument("--qemu", default="qemu-system-x86_64")
    ap.add_argument("--timeout", type=float, default=180.0)
    ap.add_argument("--http-port", type=int, default=0,
                    help="host fixture port (0 = auto-select from 8000..8019)")
    ap.add_argument("--no-net", action="store_true", help="offline run: boot with -nic none")
    ap.add_argument("--no-kvm", action="store_true")
    ap.add_argument("--keep", action="store_true", help="keep the temp dir")
    args = ap.parse_args()
    args.net = not args.no_net
    if args.no_kvm:
        args.kvm = False
    else:
        args.kvm = os.path.exists("/dev/kvm")
    return run(args)


if __name__ == "__main__":
    sys.exit(main())
