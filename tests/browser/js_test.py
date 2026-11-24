#!/usr/bin/env python3
"""FerrumOS browser JavaScript end-to-end test.

Boots a *copy* of build/ferrum-bios.img under QEMU/TCG, injects
tests/browser/site/js.html into a copy of the FFS2 partition with
hostfs --put, and opens file:///disk/js.html in /bin/browser.

The page's inline script computes values, uses document.write() for visible
text and sets document.title = "JS-OK <checksum>".  The serial [browser] line
carries the title, and a framebuffer screenshot proves the injected text is
really painted.

Usage:
    python3 tests/browser/js_test.py
    python3 tests/browser/js_test.py --image build/ferrum-bios.img --keep
"""

from __future__ import annotations

import argparse
import os
import re
import select
import shutil
import socket
import struct
import subprocess
import sys
import tempfile
import time

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
BUILD = os.path.join(ROOT, "build")
SITE = os.path.join(ROOT, "tests", "browser", "site")
FS_TYPE = 0x99
EXPECTED_TITLE = b"JS-OK 42353"


class Fail(Exception):
    pass


# ---------------------------------------------------------------------------
# PPM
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
        raise Fail(f"{path}: raster {len(px)} != {w * h * 3}")
    return w, h, px


def pixel(px, w, x, y):
    o = (y * w + x) * 3
    return px[o], px[o + 1], px[o + 2]


def viewport_stats(px, w, h, box):
    x0, y0, x1, y1 = box
    bright = green = textish = 0
    for y in range(max(0, y0), min(h, y1), 2):
        for x in range(max(0, x0), min(w, x1), 2):
            r, g, b = pixel(px, w, x, y)
            if r + g + b > 560:
                bright += 1
            # script output uses .ok { color:#9ef0b4 }
            if abs(r - 0x9E) <= 34 and abs(g - 0xF0) <= 34 and abs(b - 0xB4) <= 34:
                green += 1
            if r + g + b > 360:
                textish += 1
    return bright, green, textish


# ---------------------------------------------------------------------------
# serial / monitor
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

    def read_until(self, needle: bytes, timeout=900.0) -> bytes:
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

    def send(self, data: bytes):
        self.sock.setblocking(True)
        self.sock.sendall(data)
        self.sock.setblocking(False)

    def type_text(self, data: bytes, delay=0.012):
        # The 16550 FIFO/driver drops bursts; send one byte at a time.
        for b in data:
            self.send(bytes([b]))
            time.sleep(delay)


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
        self.cmd(f"screendump {path}")
        deadline = time.monotonic() + 10
        while time.monotonic() < deadline:
            if os.path.exists(path) and os.path.getsize(path) > 100:
                time.sleep(0.05)
                return
            time.sleep(0.02)
        raise Fail(f"screendump missing: {path}")


def build_hostfs() -> str:
    exe = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
    if os.path.exists(exe):
        return exe
    env = dict(os.environ)
    env["PATH"] = env.get("HOME", "/root") + "/.cargo/bin:" + env.get("PATH", "")
    subprocess.run(["cargo", "build", "--release"], cwd=os.path.join(ROOT, "hostfs"),
                   check=True, env=env, stdout=subprocess.DEVNULL)
    if not os.path.exists(exe):
        raise Fail("hostfs build did not produce hostfs/target/release/hostfs")
    return exe


def find_fs_partition(disk: bytes):
    if len(disk) < 512 or disk[510:512] != b"\x55\xaa":
        raise Fail("not an MBR disk image")
    for i in range(4):
        off = 446 + 16 * i
        if disk[off + 4] == FS_TYPE:
            lba, sectors = struct.unpack_from("<II", disk, off + 8)
            if lba and sectors:
                return lba, sectors
    raise Fail("no FFS2 (type 0x99) partition in the BIOS image")


def inject_page(disk_path: str, host_pages, work: str):
    """Replace the FFS2 partition payload with a copy containing the pages."""
    fs_base = os.path.join(BUILD, "ffs2.img")
    if not os.path.exists(fs_base):
        raise Fail(f"missing {fs_base}; run make")
    hostfs = build_hostfs()
    fs = os.path.join(work, "ferrumfs-js.img")
    shutil.copyfile(fs_base, fs)
    for host_page in host_pages:
        subprocess.run([hostfs, "--image", fs, "--put", host_page,
                        "/" + os.path.basename(host_page)],
                       check=True, stdout=subprocess.DEVNULL)
    disk = bytearray(open(disk_path, "rb").read())
    lba, sectors = find_fs_partition(disk)
    payload = open(fs, "rb").read()
    if len(payload) > sectors * 512:
        raise Fail(f"FFS2 payload {len(payload)} > partition {sectors * 512}")
    off = lba * 512
    disk[off:off + len(payload)] = payload
    out = os.path.join(work, "disk.img")
    with open(out, "wb") as f:
        f.write(disk)
    return out, lba


class Session:
    def __init__(self, args):
        self.args = args
        self.dir = tempfile.mkdtemp(prefix="ferrum-js-")
        self.serial_path = os.path.join(self.dir, "serial.sock")
        self.monitor_path = os.path.join(self.dir, "monitor.sock")
        self.shot = os.path.join(self.dir, "shot.ppm")
        self.proc = None
        self.serial = None
        self.monitor = None
        self.log = None

    def start(self, disk: str):
        a = self.args
        cmd = [
            # i440fx: the ATA PIO driver finds the FFS2 partition here.
            # (q35 may not expose the legacy primary IDE drive.)
            a.qemu, "-M", "pc", "-cpu", "max", "-m", "1024", "-smp", "1",
            "-display", "none", "-no-reboot",
            "-serial", f"unix:{self.serial_path},server=on,wait=on",
            "-monitor", f"unix:{self.monitor_path},server=on,wait=off",
            "-rtc", "base=localtime",
            "-vga", "std",
            "-device", "virtio-tablet-pci",
            "-nic", "none",
            "-drive", f"file={disk},format=raw,if=ide",
        ]
        if a.kvm:
            cmd.append("-enable-kvm")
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


def save_png(ppm: str, png: str):
    try:
        from PIL import Image
    except ImportError:
        return False
    try:
        Image.open(ppm).save(png)
        return True
    except Exception:
        return False


def run(args) -> int:
    os.makedirs(BUILD, exist_ok=True)
    log = []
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

    def write_logs(sess=None):
        try:
            text = "\n".join(log) + "\n"
            if sess is not None and sess.serial:
                text += "\n--- serial transcript ---\n"
                text += bytes(sess.serial.transcript).decode("latin-1", "replace")
            path = os.path.join(BUILD, "browser-js.log")
            with open(path, "w") as f:
                f.write(text)
            note(f"log: {path}")
        except Exception:
            pass

    page = os.path.join(SITE, args.page)
    page_name = os.path.basename(page)
    extras = [os.path.join(SITE, p) for p in args.extra]
    if not os.path.exists(page):
        print(f"missing test page: {page}", file=sys.stderr)
        return 2
    for extra in extras:
        if not os.path.exists(extra):
            print(f"missing test script: {extra}", file=sys.stderr)
            return 2
    if not os.path.exists(args.image):
        print(f"missing image: {args.image}; run make", file=sys.stderr)
        return 2

    sess = Session(args)
    try:
        note(f"injecting {page} and {len(extras)} companion file(s)")
        disk, fs_lba = inject_page(os.path.abspath(args.image),
                                   [page] + extras, sess.dir)
        note(f"  disk: {disk} (FFS2 at LBA {fs_lba})")
        note(f"booting {args.image} (BIOS, TCG, no network)")
        sess.start(disk)

        boot = sess.serial.read_until(b"ferrum:/#", timeout=args.timeout)
        note("boot prompt seen")
        if b"KERNEL PANIC" in boot:
            raise Fail("kernel panic during boot")

        expected_title = args.title.encode()
        sess.serial.type_text(f"run /bin/browser file:///disk/{page_name}\n".encode())
        load = sess.serial.read_until(b"[browser] ", timeout=args.timeout)
        load += sess.serial.read_until(b"\n", timeout=60)
        line = load.decode("latin-1", "replace").strip()
        note("browser log: " + line)
        check(b"url=file:///disk/" + page_name.encode() in load,
              f"{page_name} loaded from the FFS2 partition")
        check(b"status=file" in load, "page rendered as a local file")
        check(b"title=" + expected_title in load,
              f"document.title produced {expected_title.decode()}")

        jsline = sess.serial.read_until(b"[browserjs] ", timeout=60)
        jsline += sess.serial.read_until(b"\n", timeout=60)
        note("engine log: " + jsline.decode("latin-1", "replace").strip())
        check(b"errors=0" in jsline, "interpreter reported no errors")
        check(b"writes=" + str(args.writes).encode() in jsline,
              f"{args.writes} document.write() calls executed")
        check(b"title_override=yes" in jsline, "document.title override recorded")

        geom = sess.serial.read_until(b"[browsergeom] ", timeout=60)
        geom += sess.serial.read_until(b"\n", timeout=60)
        note("geometry: " + geom.decode("latin-1", "replace").strip())
        m = re.search(rb"\[browsergeom\] (\d+)x(\d+) viewport@(\d+),(\d+),(\d+),(\d+)", geom)
        if not m:
            raise Fail(f"browser geometry missing: {geom!r}")
        fw, fh, vx, vy, vw, vh = (int(v) for v in m.groups())
        note(f"framebuffer {fw}x{fh}, viewport {vw}x{vh} at {vx},{vy}")

        time.sleep(2.5)
        sess.monitor.screendump(sess.shot)
        ppm = os.path.join(BUILD, "browser-js.ppm")
        png = os.path.join(BUILD, "browser-js.png")
        shutil.copyfile(sess.shot, ppm)
        if save_png(ppm, png):
            note(f"  screenshot {png}")
        else:
            note(f"  screenshot {ppm} (Pillow unavailable; PNG not written)")
        w, h, px = read_ppm(ppm)
        check((w, h) == (fw, fh), "screenshot matches reported framebuffer size")
        bright, green, textish = viewport_stats(px, w, h, (vx, vy, vx + vw, vy + vh))
        note(f"  viewport pixels: bright={bright} green={green} textish={textish}")
        check(bright > 250, "bright text rendered in the viewport")
        check(green > 50, "script-generated green JS-COUNT / JS-SUM text visible")
        check(textish > 600, "page contains substantial visible text")

        sess.serial.send(b"\x11")
        tail = sess.serial.read_until(b"ferrum:/#", timeout=60)
        note("serial after Ctrl+Q: " + tail.decode("latin-1", "replace").strip().splitlines()[-1])
        check(b"run: pid" in tail and b"exited (0)" in tail,
              "Ctrl+Q exited the browser with status 0")
    except Fail as exc:
        note(f"FAILED: {exc}")
        failures.append(str(exc))
    except Exception as exc:  # noqa: BLE001
        note(f"FAILED: {type(exc).__name__}: {exc}")
        failures.append(str(exc))
    finally:
        sess.stop()
        write_logs(sess)
        if not args.keep:
            shutil.rmtree(sess.dir, ignore_errors=True)
        else:
            note(f"kept temp dir: {sess.dir}")

    note("")
    if failures:
        note(f"RESULT: FAIL ({len(failures)} checks)")
        for f in failures:
            note(f"  - {f}")
        write_logs(sess)
        return 1
    note("RESULT: PASS")
    write_logs(sess)
    return 0


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__,
                                 formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--image", default=os.path.join(BUILD, "ferrum-bios.img"))
    ap.add_argument("--qemu", default="qemu-system-x86_64")
    ap.add_argument("--timeout", type=float, default=900.0)
    ap.add_argument("--no-kvm", action="store_true")
    ap.add_argument("--keep", action="store_true", help="keep the temp dir")
    ap.add_argument("--page", default="js.html",
                    help="page under tests/browser/site to load")
    ap.add_argument("--title", default="JS-OK 42353",
                    help="expected document.title")
    ap.add_argument("--writes", type=int, default=3,
                    help="expected document.write() count")
    ap.add_argument("--extra", action="append", default=[],
                    help="companion site file to inject (repeatable)")
    args = ap.parse_args()
    if args.no_kvm:
        args.kvm = False
    else:
        args.kvm = os.path.exists("/dev/kvm")
    return run(args)


if __name__ == "__main__":
    sys.exit(main())
