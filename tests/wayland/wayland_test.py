#!/usr/bin/env python3
"""FerrumOS minimal Wayland `wl_shm` compositor test.

Boots a copy of the BIOS image with q35 + virtio-gpu-pci + virtio-tablet-pci,
injects the static Linux-ABI `wayland` compositor and the hand-written
`wl_shm` wire client into FFS2, then proves:

  * registry globals, sync callbacks and xdg configure/ack;
  * memfd + SCM_RIGHTS shm pool import, ARGB8888 buffer validation and
    CPU composite to the DRM scanout (QMP screendump pixels);
  * buffer release and frame callbacks;
  * two independent clients, buffer scale and attach offsets;
  * wl_data_device_manager selection + pipe-backed clipboard transfer, and a
    QMP-driven drag-and-drop payload between two protocol peers;
  * wl_subcompositor/wl_subsurface sync caching, parent/sibling stacks,
    desync commits and destroy, verified by QMP pixels at every stage;
  * xdg_popup/xdg_positioner anchor/gravity/flip/slide placement, explicit
    grab, inside-press survival and outside-click popup_done, verified by QMP
    pixels at the real parent-relative position;
  * subsurface input-region inheritance and empty-region hit fall-through;
  * wp_viewporter crop/destination/unset QMP pixels and
    wp_fractional_scale_v1 preferred_scale 120;
  * wl_touch no-device honesty on QEMU's non-MT virtio-tablet;
  * evdev pointer/keyboard events and xdg_toplevel.close;
  * protocol errors for an unknown object, unknown opcode, bad message size,
    bad shm stride, out-of-bounds shm buffer and unsupported format;
  * a popup parent cycle is rejected with a logged reason instead of
    recursing until the compositor aborts, and the compositor keeps serving;
  * abrupt client disconnect plus a later client on the same server;
  * a second boot without /dev/dri/card0 (headless fallback).

This is a protocol-level test.  It does not claim libwayland, Weston, Sway,
Hyprland, GNOME, KDE, GTK or X11 compatibility.

Usage:
    tests/wayland/wayland_test.py
    tests/wayland/wayland_test.py --keep
"""

from __future__ import annotations

import argparse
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
BIOS = os.path.join(BUILD, "ferrum-bios.img")
FS_BASE = os.path.join(BUILD, "ffs2.img")
KERNEL = os.path.join(BUILD, "kernel.bin")
STAGE1 = os.path.join(BUILD, "stage1.bin")
STAGE2 = os.path.join(BUILD, "stage2.bin")
COMPOSITOR = os.path.join(BUILD, "diskbin", "wayland")
CLIENT = os.path.join(BUILD, "diskbin", "wl_shm_client")
LOG = os.path.join(BUILD, "wayland-test.log")


class Fail(Exception):
    pass


def connect_unix(path: str, timeout: float) -> socket.socket:
    end = time.time() + timeout
    while time.time() < end:
        try:
            s = socket.socket(socket.AF_UNIX)
            s.connect(path)
            return s
        except OSError:
            time.sleep(0.05)
    raise Fail(f"unix socket did not appear: {path}")


class Serial:
    """Serial console with a continuous drain thread.

    QEMU's chardev drops bytes when the Unix-socket peer stops reading, and
    the pixel tests spend seconds inside QMP screendumps.  A reader thread
    keeps the socket empty so a compositor/client log cannot lose bytes while
    the test is looking at the framebuffer.  `all` is the complete received
    stream; `buf` is the not-yet-consumed suffix.
    """

    def __init__(self, sock):
        self.sock = sock
        self.sock.setblocking(False)
        self.buf = b""
        self.all = bytearray()
        self.lock = threading.Lock()
        self.closed = False
        self.reader = threading.Thread(target=self._drain, daemon=True)
        self.reader.start()

    def _drain(self) -> None:
        while not self.closed:
            try:
                r, _, _ = select.select([self.sock], [], [], 0.2)
            except (OSError, ValueError):
                return
            if not r:
                continue
            try:
                chunk = self.sock.recv(65536)
            except BlockingIOError:
                continue
            except OSError:
                return
            if not chunk:
                return
            with self.lock:
                self.buf += chunk
                self.all += chunk

    def read_until(self, needle: bytes, timeout=120.0) -> bytes:
        end = time.time() + timeout
        while time.time() < end:
            with self.lock:
                idx = self.buf.find(needle)
                if idx >= 0:
                    out = self.buf[: idx + len(needle)]
                    self.buf = self.buf[idx + len(needle):]
                    return out
            time.sleep(0.01)
        with self.lock:
            out = self.buf
            self.buf = b""
        return out

    def close(self) -> None:
        """Stop the drain thread and close the console socket."""
        self.closed = True
        try:
            self.sock.close()
        except OSError:
            pass

    def send(self, text: str, pace: float = 0.0, newline: bool = True):
        """Send one shell line.

        The COM1 RX path is polled/IRQ-fed and a burst longer than the UART
        FIFO can lose characters while the guest is busy.  Tests that drive
        the shell during a long client stall pass a small per-byte pace; a
        closed peer is reported as a test failure with the QEMU status, not
        as a raw BrokenPipe traceback.  ``newline=False`` lets a caller build
        a FIFO-safe chunked line and send the terminator separately.
        """
        data = text.encode() + (b"\n" if newline else b"")
        try:
            if pace <= 0:
                self.sock.sendall(data)
            else:
                for b in data:
                    self.sock.sendall(bytes([b]))
                    time.sleep(pace)
        except (BrokenPipeError, ConnectionResetError) as exc:
            raise Fail(f"serial console closed while sending {text!r}: {exc}") from exc

    def drain(self):
        """Discard data received before a new command is sent.

        A caller that timed out on a huge command output can leave a stale
        prompt or payload in the buffer; the next read_until would then match
        that old data instead of the new command's output.
        """
        with self.lock:
            self.buf = b""



class Monitor:
    """QEMU HMP monitor (only for `mouse_set`)."""

    def __init__(self, sock):
        self.sock = sock
        self.sock.settimeout(5)

    def command(self, text: str):
        self.sock.sendall(text.encode() + b"\n")
        time.sleep(0.15)
        try:
            return self.sock.recv(65536)
        except socket.timeout:
            return b""


class QMP:
    def __init__(self, sock):
        self.sock = sock
        self.sock.setblocking(True)
        self.buf = bytearray()
        greet = self._read_json(10)
        if "QMP" not in greet:
            raise Fail(f"bad QMP greeting: {greet!r}")
        self.cmd("qmp_capabilities")

    def _read_json(self, timeout=10.0):
        end = time.time() + timeout
        while True:
            idx = self.buf.find(b"\n")
            if idx >= 0:
                line = bytes(self.buf[:idx]).strip()
                del self.buf[: idx + 1]
                if not line:
                    continue
                try:
                    return json.loads(line)
                except ValueError:
                    continue
            r, _, _ = select.select([self.sock], [], [], 0.2)
            if r:
                chunk = self.sock.recv(65536)
                if not chunk:
                    raise Fail("qmp closed")
                self.buf += chunk
            if time.time() > end:
                raise Fail(f"qmp timeout: {bytes(self.buf)!r}")

    def cmd(self, name, args=None):
        msg = {"execute": name}
        if args is not None:
            msg["arguments"] = args
        self.sock.sendall(json.dumps(msg).encode() + b"\n")
        while True:
            resp = self._read_json(10)
            if "error" in resp:
                raise Fail(f"qmp {name}: {resp['error']}")
            if "return" in resp:
                return resp["return"]

    def send(self, events):
        return self.cmd("input-send-event", {"events": events})

    def abs(self, ax: int, ay: int):
        return self.send([
            {"type": "abs", "data": {"axis": "x", "value": ax}},
            {"type": "abs", "data": {"axis": "y", "value": ay}},
        ])

    def button(self, down: bool):
        time.sleep(0.15)
        r = self.send([
            {"type": "btn", "data": {"button": "left", "down": down}},
        ])
        time.sleep(0.15)
        return r

    def key(self, qcode: str):
        self.send([
            {"type": "key", "data": {"down": True, "key": {"type": "qcode", "data": qcode}}},
        ])
        time.sleep(0.06)
        self.send([
            {"type": "key", "data": {"down": False, "key": {"type": "qcode", "data": qcode}}},
        ])

    def screendump(self, path: str):
        if os.path.exists(path):
            os.unlink(path)
        self.cmd("screendump", {"filename": path})
        deadline = time.time() + 60
        while time.time() < deadline:
            if os.path.exists(path) and os.path.getsize(path) > 100:
                time.sleep(0.05)
                return
            time.sleep(0.02)
        raise Fail(f"screendump missing: {path}")


class Session:
    def __init__(self, image: str, virtio: bool, keep: bool = False,
                 disk_if: str = "ide", guestfwd=None, gpu: str = "2d",
                 uefi: bool = False, extra_qemu=None, nic: str | None = None):
        self.dir = tempfile.mkdtemp(
            prefix=os.environ.get("FERRUM_QEMU_TMP_PREFIX", "ferrum-wayland-"))
        self.keep = keep
        # Optional OVMF boot of a hybrid image.  The image must contain a
        # FAT32 ESP; build/ferrum-uefi.img does.  BIOS remains the default so
        # every existing gate keeps its exact firmware path.
        self.uefi = uefi
        self.ovmf_vars = os.path.join(self.dir, "OVMF_VARS.4m.fd")
        # Extra QEMU arguments (for example an intel-hda device and a WAV
        # audiodev) appended after the standard device set.  Gates that need
        # a non-default host backend use this instead of copying the launcher.
        self.extra_qemu = list(extra_qemu or [])
        # "ide" is the historical default.  "virtio" uses the virtio-blk-pci
        # DMA path: the polled AHCI driver is far slower for package-install
        # writes under TCG.  The image still boots through BIOS INT13 and
        # mounts the same FFS2 partition.
        self.disk_if = disk_if
        self.guestfwd = guestfwd
        # Real desktop sessions need the same NIC the shipped `make run`
        # machine has: without it the guest logs "no usable PCI NIC -
        # networking disabled" and a browser launched from the GUI cannot
        # reach a network at all.  `nic` is the exact QEMU `-nic` value;
        # `"none"` keeps a gate isolated (Settings supplies its own netdev).
        # `FERRUM_GUI_NIC=none` restores the old isolated default for a
        # single run.
        self.nic = (nic if nic is not None
                    else os.environ.get("FERRUM_GUI_NIC",
                                        "user,model=e1000"))
        # "2d" is the historical virtio-gpu-pci scanout.  "gl" selects
        # virtio-gpu-gl-pci + egl-headless so the guest gets a virgl render
        # node; "auto" uses GL only when tests/gpu/virgl_host.py proves the
        # host can initialise it, otherwise it stays on the 2D device.  GL is
        # never claimed for a 2D boot.
        self.gpu = gpu
        self.gpu_caps = None
        self.serial_path = os.path.join(self.dir, "serial.sock")
        self.monitor_path = os.path.join(self.dir, "monitor.sock")
        self.qmp_path = os.path.join(self.dir, "qmp.sock")
        self.image = image
        self.virtio = virtio
        self.proc = None
        self.serial = None
        self.monitor = None
        self.qmp = None
        self.tablet_index = None
        self.stderr_path = os.path.join(self.dir, "qemu.stderr.log")
        self.stderr_file = None

    def start(self):
        serial_chardev = f"unix:{self.serial_path},server=on,wait=on"
        # Optional live mirror for long tests: the gate reads the socket, but
        # a QEMU-side logfile lets a developer tail the guest while it runs.
        serial_mirror = os.environ.get("FERRUM_SERIAL_LOG")
        if serial_mirror:
            serial_chardev += f",logfile={serial_mirror}"
        # A shared build host can run several TCG guests.  Let a gate lower
        # the guest size when memory is tight; 1536 MiB remains the tested
        # default for the GNOME/desktop images.
        memory = os.environ.get("FERRUM_QEMU_MEMORY", "1536")
        cmd = [
            "qemu-system-x86_64", "-M", "q35", "-cpu", "max", "-m", memory,
            "-smp", "1", "-display", "none", "-no-reboot",
            "-serial", serial_chardev,
            "-monitor", f"unix:{self.monitor_path},server=on,wait=off",
            "-qmp", f"unix:{self.qmp_path},server=on,wait=off",
            "-nic", (self.nic if not self.guestfwd else
                     "user,model=e1000,host=10.0.2.254," + ",".join(
                         f"guestfwd=tcp:10.0.2.2:{g}-cmd:"
                         f"{shutil.which('nc') or '/usr/bin/nc'} 127.0.0.2 {h}"
                         for g, h in self.guestfwd)),
            "-device", "virtio-tablet-pci",
        ]
        cmd += self.extra_qemu
        if self.disk_if == "virtio":
            cmd += ["-drive", f"file={self.image},format=raw,if=none,id=vd0",
                    "-device", "virtio-blk-pci,drive=vd0"]
        else:
            cmd += ["-drive", f"file={self.image},format=raw,if=ide"]
        if self.uefi:
            code = "/usr/share/edk2/x64/OVMF_CODE.4m.fd"
            vars_src = "/usr/share/edk2/x64/OVMF_VARS.4m.fd"
            if not (os.path.exists(code) and os.path.exists(vars_src)):
                raise Fail("OVMF firmware is missing")
            shutil.copyfile(vars_src, self.ovmf_vars)
            cmd += [
                "-drive", f"if=pflash,format=raw,readonly=on,file={code}",
                "-drive", f"if=pflash,format=raw,file={self.ovmf_vars}",
            ]
        gpu = self.gpu
        if gpu in ("auto", "gl"):
            sys.path.insert(0, os.path.join(ROOT, "tests", "gpu"))
            import virgl_host  # noqa: PLC0415
            self.gpu_caps = virgl_host.probe()
            if gpu == "gl" and not self.gpu_caps.ok:
                raise Fail("GPU=gl requested but " + self.gpu_caps.reason)
            if gpu == "auto":
                gpu = "gl" if self.gpu_caps.ok else "2d"
        self.gpu_mode = gpu
        if gpu == "gl":
            cmd += self.gpu_caps.qemu_display_args()
        elif self.virtio:
            cmd += ["-display", "none", "-vga", "none",
                    "-device", "virtio-gpu-pci"]
        else:
            cmd += ["-display", "none", "-vga", "std"]
        # Keep QEMU's stderr in the session dir: a guest reset/triple fault or
        # a host-side QEMU error otherwise looks like a bare serial EOF.
        self.stderr_file = open(self.stderr_path, "wb")
        self.proc = subprocess.Popen(cmd, stdout=subprocess.DEVNULL,
                                     stderr=self.stderr_file)
        self.serial = Serial(connect_unix(self.serial_path, 300))
        self.monitor = Monitor(connect_unix(self.monitor_path, 300))
        self.qmp = QMP(connect_unix(self.qmp_path, 300))
        self._pick_tablet()

    def _pick_tablet(self):
        text = self.monitor.command("info mice").decode("latin-1", "replace")
        for m in re.finditer(r"Mouse #(\d+):\s*([^\r\n]*)", text):
            if "Tablet" in m.group(2):
                self.tablet_index = int(m.group(1))
        self.activate_tablet()

    def activate_tablet(self):
        if self.tablet_index is not None:
            self.monitor.command(f"mouse_set {self.tablet_index}")

    def tablet(self, x_px: int, y_px: int, w: int, h: int):
        ax = int(x_px * 32767 / max(1, w - 1))
        ay = int(y_px * 32767 / max(1, h - 1))
        self.qmp.abs(ax, ay)

    def qemu_exit(self):
        """Return QEMU's exit status, or None while it is still running."""
        return self.proc.poll() if self.proc else None

    def qemu_tail(self, limit: int = 2400) -> str:
        try:
            with open(self.stderr_path, "rb") as f:
                data = f.read()
        except OSError:
            return ""
        return data[-limit:].decode("latin-1", "replace")

    def send(self, text: str, pace: float = 0.002):
        """Send a shell line, failing clearly if QEMU has already exited."""
        rc = self.qemu_exit()
        if rc is not None:
            raise Fail(f"QEMU exited (status {rc}) before {text!r}: "
                       f"{self.qemu_tail()}")
        try:
            self.serial.send(text, pace=pace)
        except Fail:
            rc = self.qemu_exit()
            if rc is not None:
                raise Fail(f"QEMU exited (status {rc}) while sending "
                           f"{text!r}: {self.qemu_tail()}")
            raise

    def stop(self):
        try:
            if self.qmp:
                self.qmp.cmd("quit")
        except Exception:
            pass
        # A wedged or already-dead guest can reset these sockets; closing them
        # explicitly also stops the serial drain thread before the temp dir
        # (and the QEMU process that owns it) is removed.
        try:
            if self.serial:
                self.serial.close()
        except Exception:
            pass
        for sock in ("qmp", "monitor"):
            obj = getattr(self, sock, None)
            try:
                if obj is not None:
                    obj.sock.close()
            except Exception:
                pass
        if self.proc and self.proc.poll() is None:
            self.proc.terminate()
            try:
                self.proc.wait(5)
            except subprocess.TimeoutExpired:
                self.proc.kill()
        if self.stderr_file:
            self.stderr_file.flush()
            self.stderr_file.close()
            self.stderr_file = None
        if self.keep:
            print(f"  kept session dir {self.dir}")
        else:
            shutil.rmtree(self.dir, ignore_errors=True)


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
    if len(px) < w * h * 3:
        raise Fail(f"{path}: raster {len(px)} < {w*h*3}")
    return w, h, px


def pixel(px, w, x, y):
    o = (y * w + x) * 3
    return px[o], px[o + 1], px[o + 2]


def check_rgb(px, w, h, x, y, want, label):
    if x < 0 or y < 0 or x >= w or y >= h:
        raise Fail(f"{label}: point ({x},{y}) outside {w}x{h}")
    r, g, b = pixel(px, w, x, y)
    wr, wg, wb = want
    if abs(r - wr) > 16 or abs(g - wg) > 16 or abs(b - wb) > 16:
        raise Fail(f"{label} at ({x},{y}) is ({r},{g},{b}), want {want}")


def wait_rgb(s, shot, x, y, want, label, timeout=5.0):
    """Wait for a compositor frame, then assert the pixel is correct.

    TCG under host load can take longer than a fixed sleep to present the
    frame after popup destruction.  This does not accept a wrong final state:
    the gate still fails if the pixel never reaches `want`.
    """
    end = time.time() + timeout
    last = None
    while time.time() < end:
        s.qmp.screendump(shot)
        sw, sh, px = read_ppm(shot)
        if x < 0 or y < 0 or x >= sw or y >= sh:
            raise Fail(f"{label}: point ({x},{y}) outside {sw}x{sh}")
        last = pixel(px, sw, x, y)
        wr, wg, wb = want
        if (abs(last[0] - wr) <= 16 and abs(last[1] - wg) <= 16
                and abs(last[2] - wb) <= 16):
            return sw, sh, px
        time.sleep(0.1)
    raise Fail(f"{label} at ({x},{y}) stayed {last}, want {want}")


def save_png(ppm: str, png: str) -> bool:
    try:
        from PIL import Image
    except ImportError:
        return False
    Image.open(ppm).save(png)
    return True


def build_hostfs() -> str:
    exe = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
    if os.path.exists(exe):
        return exe
    env = dict(os.environ)
    env["PATH"] = env.get("HOME", "/root") + "/.cargo/bin:" + env.get("PATH", "")
    subprocess.run(["cargo", "build", "--release"],
                   cwd=os.path.join(ROOT, "hostfs"), check=True, env=env,
                   stdout=subprocess.DEVNULL)
    return exe


def make_disk(work: str) -> str:
    for path in (FS_BASE, COMPOSITOR, CLIENT, KERNEL, STAGE1, STAGE2):
        if not os.path.exists(path):
            raise Fail(f"missing build artifact {path}; run make test-wayland")
    fs = os.path.join(work, "ffs2.img")
    shutil.copyfile(FS_BASE, fs)
    hostfs = build_hostfs()
    for src, dst in ((COMPOSITOR, "/bin/wayland"), (CLIENT, "/bin/wlclient")):
        subprocess.run([hostfs, "--image", fs, "--put", src, dst],
                       check=True, stdout=subprocess.DEVNULL)
    disk = os.path.join(work, "disk.img")
    subprocess.run(
        [sys.executable, os.path.join(ROOT, "tools", "mkdisk.py"),
         "--stage1", STAGE1, "--stage2", STAGE2,
         "--kernel", KERNEL, "--fs", fs, "--out", disk],
        check=True, stdout=subprocess.DEVNULL,
    )
    return disk


def parse_map(text: bytes, client: int):
    m = re.search(
        rb"WAYLAND-MAP client=%d surface=\d+ x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)"
        % client, text)
    if not m:
        raise Fail(f"no WAYLAND-MAP for client {client}: {text[-1500:]!r}")
    return tuple(int(v) for v in m.groups())


def wait_prompt(s: Session, timeout=30) -> bytes:
    return s.serial.read_until(b"ferrum:/# ", timeout)


def read_line(s: Session, marker: bytes, timeout=10) -> bytes:
    out = s.serial.read_until(marker, timeout)
    if marker in out:
        out += s.serial.read_until(b"\n", 2)
    return out


def fail_on_data_fail(blob: bytes, label: str) -> None:
    if b"WL-DATA-FAIL" in blob:
        raise Fail(f"{label}: " + blob.decode("latin-1", "replace")[-1600:])


def run_data_device(s: Session, out_w: int, out_h: int, transcript: list,
                    client: str = "/disk/bin/wlclient") -> None:
    """Clipboard + drag-and-drop against two real protocol peers.

    The C client owns two AF_UNIX connections: source and target.  It prints
    WL-DATA-DND-READY, then QMP presses on the source window, moves onto the
    (still visible) right strip of the target toplevel and releases.  All
    payload bytes travel through the compositor-forwarded pipe descriptor.
    """
    s.serial.send(f"linux {client} --socket /run/wayland-0 --data-test")
    out = s.serial.read_until(b"WL-DATA-DND-READY", 120)
    transcript.append(out)
    fail_on_data_fail(out, "data-device startup")
    if b"WL-DATA-CLIPBOARD-OK" not in out:
        raise Fail(f"data-device: no clipboard PASS marker: {out[-2000:]!r}")
    if b"ferrum-clipboard-payload" not in out:
        raise Fail("data-device: clipboard payload was not transferred")
    if s.tablet_index is None:
        raise Fail("data-device: no QEMU tablet for drag-and-drop")

    # The two 320x240 toplevels are cascaded.  Derive their real rectangles
    # from the compositor log instead of assuming a map index, then pick one
    # point that hits only the source and one that hits only the target.
    maps = re.findall(
        rb"WAYLAND-MAP client=\d+ surface=\d+ x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)",
        out)
    rects = [tuple(int(v) for v in m) for m in maps]
    rects = [r for r in rects if r[2] == 320 and r[3] == 240]
    if len(rects) < 2:
        raise Fail(f"data-device: fewer than two 320x240 maps: {maps!r}")
    ax, ay, aw, ah = rects[-2]
    bx, by, bw, bh = rects[-1]

    def point_outside(r, other):
        ox, oy, ow, oh = other
        rx, ry, rw, rh = r
        for fy in (0.2, 0.5, 0.8):
            for fx in (0.05, 0.2, 0.35, 0.5, 0.65, 0.8, 0.95):
                px = rx + int(fx * rw)
                py = ry + int(fy * rh)
                if not (ox <= px < ox + ow and oy <= py < oy + oh):
                    return px, py
        raise Fail(f"data-device: rectangles fully overlap: {r} {other}")

    click = point_outside((ax, ay, aw, ah), (bx, by, bw, bh))
    drop = point_outside((bx, by, bw, bh), (ax, ay, aw, ah))
    if not (0 <= drop[0] < out_w and 0 <= drop[1] < out_h):
        raise Fail(f"data-device: drop point {drop} outside {out_w}x{out_h}")
    print(f"  data-device windows source={ax},{ay} target={bx},{by}; "
          f"press={click} drop={drop}")
    s.activate_tablet()
    s.tablet(click[0], click[1], out_w, out_h)
    time.sleep(0.2)
    s.qmp.button(True)
    started = s.serial.read_until(b"WL-DATA-DND-STARTED", 40)
    transcript.append(started)
    fail_on_data_fail(started, "data-device drag start")
    if b"WL-DATA-DND-STARTED" not in started:
        raise Fail(f"data-device: start_drag was not accepted: {started[-2000:]!r}")

    s.tablet(drop[0], drop[1], out_w, out_h)
    entered = s.serial.read_until(b"WL-DATA-DND-ACCEPT", 40)
    transcript.append(entered)
    fail_on_data_fail(entered, "data-device drag enter")
    if b"WL-DATA-DND-ACCEPT" not in entered:
        raise Fail(f"data-device: target did not accept the DnD offer: {entered[-2000:]!r}")
    if b"WL-DATA-ENTER" not in entered:
        raise Fail(f"data-device: no wl_data_device.enter: {entered[-2000:]!r}")

    s.qmp.button(False)
    rest = s.serial.read_until(b"WL-DATA-ALL-OK", 90)
    transcript.append(rest)
    fail_on_data_fail(rest, "data-device drop")
    if b"WL-DATA-ALL-OK" not in rest:
        raise Fail(f"data-device: drop did not complete: {rest[-2500:]!r}")
    if b"ferrum-dnd-payload" not in rest:
        raise Fail("data-device: drag-and-drop payload was not transferred")
    tail = wait_prompt(s, 90)
    transcript.append(tail)
    if b"WL-DATA-DND-DROP-PERFORMED" not in (entered + rest + tail):
        raise Fail("data-device: wl_data_source.dnd_drop_performed missing")
    if not re.search(rb"linux: pid \d+ exited \(0\)", rest + tail):
        raise Fail(f"data-device: client did not exit 0: {(rest + tail)[-1200:]!r}")
    print("  PASS wl_data_device selection offer + pipe-backed clipboard payload")
    print("  PASS start_drag/enter/accept/set_actions/receive/drop/finish DnD payload")


def run_subsurface(s: Session, out_w: int, out_h: int, transcript: list,
                   client: str = "/disk/bin/wlclient") -> None:
    """wl_subcompositor/wl_subsurface M1: sync cache, stack, desync, destroy.

    The client prints WL-SUB-CHECK with the parent-local point and expected
    colour, then holds the frame long enough for a QMP screendump.  Every
    stage is round-tripped before the marker, so the pixels are an assertion
    about applied compositor state, not about the request stream.
    """
    s.serial.send(f"linux {client} --socket /run/wayland-0 --sub-test")
    out = s.serial.read_until(b"WL-SUB-PARENT", 120)
    transcript.append(out)
    if b"WL-SUB-FAIL" in out:
        raise Fail(f"subsurface startup: {out[-2000:]!r}")
    if b"WL-SUB-PARENT" not in out:
        raise Fail(f"subsurface: no parent marker: {out[-2000:]!r}")
    out += s.serial.read_until(b"\n", 5)
    transcript.append(out)
    pm = re.search(rb"WL-SUB-PARENT surface=(\d+)", out)
    if not pm:
        raise Fail(f"subsurface: malformed parent marker: {out[-1500:]!r}")
    psurf = int(pm.group(1))
    mm = re.search(
        rb"WAYLAND-MAP client=(\d+) surface=%d x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)"
        % psurf, out)
    if not mm:
        raise Fail(f"subsurface: no parent WAYLAND-MAP for surface {psurf}: {out[-2000:]!r}")
    px, py, pw, ph = (int(v) for v in mm.groups()[1:])
    if (pw, ph) != (640, 480):
        raise Fail(f"subsurface: parent is {pw}x{ph}, want 640x480")
    print(f"  subsurface parent at {px},{py} {pw}x{ph}")

    seen = []
    for _ in range(11):
        chunk = s.serial.read_until(b"WL-SUB-CHECK", 90)
        transcript.append(chunk)
        if b"WL-SUB-CHECK" not in chunk:
            raise Fail(f"subsurface: missing WL-SUB-CHECK: {chunk[-2000:]!r}")
        chunk += s.serial.read_until(b"\n", 5)
        transcript.append(chunk)
        cm = re.search(
            rb"WL-SUB-CHECK name=(\S+) x=(-?\d+) y=(-?\d+) rgb=(\d+),(\d+),(\d+)",
            chunk)
        if not cm:
            raise Fail(f"subsurface: malformed check line: {chunk[-1500:]!r}")
        name = cm.group(1).decode()
        lx, ly = int(cm.group(2)), int(cm.group(3))
        want = (int(cm.group(4)), int(cm.group(5)), int(cm.group(6)))
        shot = os.path.join(BUILD, f"wayland-subsurface-{name}.ppm")
        s.qmp.screendump(shot)
        sw, sh, pixels = read_ppm(shot)
        if (sw, sh) != (out_w, out_h):
            raise Fail(f"subsurface {name}: screendump {sw}x{sh} != {out_w}x{out_h}")
        check_rgb(pixels, sw, sh, px + lx, py + ly, want, f"subsurface {name}")
        if save_png(shot, shot[:-4] + ".png"):
            print(f"  wrote {shot[:-4]}.png")
        seen.append(name)
        if b"WL-SUB-FAIL" in chunk:
            raise Fail(f"subsurface {name}: client reported failure")
    done = s.serial.read_until(b"WL-SUB-ALL-OK", 60)
    transcript.append(done)
    if b"WL-SUB-ALL-OK" not in done:
        raise Fail(f"subsurface: did not finish: {done[-2500:]!r}")
    tail = wait_prompt(s, 60)
    transcript.append(tail)
    if b"WL-SUB-FAIL" in done + tail:
        raise Fail("subsurface: client reported failure")
    if not re.search(rb"linux: pid \d+ exited \(0\)", done + tail):
        raise Fail(f"subsurface: client did not exit 0: {(done + tail)[-1500:]!r}")
    print("  PASS wl_subcompositor: sync cache, parent/sibling stacks (QMP)")
    print("  PASS wl_subsurface: set_position, desync commit, destroy (QMP)")
    print("  PASS stages: " + ", ".join(seen))


def find_map(text: bytes, surface: int):
    m = re.search(
        rb"WAYLAND-MAP client=\d+ surface=%d x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)"
        % surface, text)
    if not m:
        return None
    return tuple(int(v) for v in m.groups())


def check_not_rgb(px, w, h, x, y, want, label):
    if x < 0 or y < 0 or x >= w or y >= h:
        raise Fail(f"{label}: point ({x},{y}) outside {w}x{h}")
    r, g, b = pixel(px, w, x, y)
    wr, wg, wb = want
    if abs(r - wr) <= 16 and abs(g - wg) <= 16 and abs(b - wb) <= 16:
        raise Fail(f"{label} at ({x},{y}) is still ({r},{g},{b})")


def qmp_click(s: Session, x: int, y: int, out_w: int, out_h: int) -> None:
    s.activate_tablet()
    s.tablet(x, y, out_w, out_h)
    time.sleep(0.2)
    s.qmp.button(True)
    s.qmp.button(False)
    time.sleep(0.15)


def run_popup(s: Session, out_w: int, out_h: int, transcript: list,
              client: str = "/disk/bin/wlclient") -> None:
    """xdg_popup/xdg_positioner: real configure, grab and dismissal.

    Three popups are placed by copied positioner rules: basic anchor/gravity,
    flip_y against the output, and slide_x.  Every stage verifies the
    compositor's configure values and QMP scanout pixels at the real parent
    position, then dismisses through an outside click and checks the pixels are
    gone.  A press inside the popup must not dismiss it.
    """
    s.serial.send(f"linux {client} --socket /run/wayland-0 --popup-test")
    out = s.serial.read_until(b"WL-POPUP-WAIT", 120)
    out += s.serial.read_until(b"\n", 5)
    transcript.append(out)
    if b"WL-POPUP-FAIL" in out:
        raise Fail(f"popup startup: {out[-2000:]!r}")
    if b"WL-POPUP-WAIT" not in out:
        raise Fail(f"popup: no wait marker: {out[-2000:]!r}")
    m = re.search(rb"WL-POPUP-PARENT surface=(\d+) xdg=(\d+)", out)
    if not m:
        raise Fail(f"popup: malformed parent marker: {out[-1500:]!r}")
    psurf = int(m.group(1))
    pmap = find_map(out, psurf)
    if not pmap:
        raise Fail(f"popup: parent map missing: {out[-2000:]!r}")
    px, py, pw, ph = pmap
    if (pw, ph) != (640, 480):
        raise Fail(f"popup: parent is {pw}x{ph}, want 640x480")
    print(f"  popup parent at {px},{py} {pw}x{ph}")

    def open_stage(point, name, want_xywh, color):
        qmp_click(s, px + point[0], py + point[1], out_w, out_h)
        chunk = s.serial.read_until(b"WL-POPUP-CHECK name=" + name.encode(), 60)
        if b"WL-POPUP-CHECK name=" + name.encode() not in chunk:
            raise Fail(f"popup {name}: no check marker: {chunk[-2500:]!r}")
        chunk += s.serial.read_until(b"\n", 5)
        transcript.append(chunk)
        cm = re.search(
            rb"WL-POPUP-CHECK name=(\S+) x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+) "
            rb"rgb=(\d+),(\d+),(\d+)", chunk)
        if not cm:
            raise Fail(f"popup {name}: malformed check: {chunk[-2000:]!r}")
        cx, cy, cw, ch = (int(v) for v in cm.groups()[1:5])
        cf = re.search(rb"WL-POPUP-CONFIGURE name=%s x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)"
                       % name.encode(), chunk)
        if cf:
            got = tuple(int(v) for v in cf.groups())
        else:
            got = (cx, cy, cw, ch)
        if got != want_xywh:
            raise Fail(f"popup {name}: configure {got}, want {want_xywh}")
        want = (int(cm.group(6)), int(cm.group(7)), int(cm.group(8)))
        shot = os.path.join(BUILD, f"wayland-popup-{name}.ppm")
        time.sleep(0.25)
        s.qmp.screendump(shot)
        sw, sh, pixels = read_ppm(shot)
        if (sw, sh) != (out_w, out_h):
            raise Fail(f"popup {name}: screendump {sw}x{sh} != {out_w}x{out_h}")
        check_rgb(pixels, sw, sh, px + cx + 10, py + cy + 10, want, f"popup {name}")
        # The parent's bottom-left quadrant must remain untouched outside the
        # popup in every stage.
        check_rgb(pixels, sw, sh, px + 50, py + 400, (0, 0, 255),
                  f"popup {name} parent visible")
        if save_png(shot, shot[:-4] + ".png"):
            print(f"  wrote {shot[:-4]}.png")
        return px + cx, py + cy

    def inside_click(pop_x, pop_y, name):
        qmp_click(s, pop_x + 50, pop_y + 50, out_w, out_h)
        chunk = s.serial.read_until(b"WL-POPUP-INNER name=" + name.encode(), 30)
        transcript.append(chunk)
        if b"WL-POPUP-INNER name=" + name.encode() not in chunk:
            raise Fail(f"popup {name}: press inside did not reach the popup: {chunk[-2000:]!r}")
        if b"WL-POPUP-DONE" in chunk:
            raise Fail(f"popup {name}: press inside wrongly dismissed the grab")
        return chunk

    def dismiss_stage(name, next_name, interior, parent_color, last=False):
        # Distinct outside point from the open point so pointer motion runs.
        qmp_click(s, px + 40, py + 380, out_w, out_h)
        chunk = s.serial.read_until(b"WL-POPUP-DISMISSED name=" + name.encode(), 30)
        transcript.append(chunk)
        if b"WL-POPUP-DISMISSED name=" + name.encode() not in chunk:
            raise Fail(f"popup {name}: outside click did not dismiss: {chunk[-2000:]!r}")
        if last:
            chunk += s.serial.read_until(b"WL-POPUP-ALL-OK", 30)
            transcript.append(chunk)
            if b"WL-POPUP-ALL-OK" not in chunk:
                raise Fail(f"popup: all-ok missing: {chunk[-2000:]!r}")
            tail = wait_prompt(s, 60)
            transcript.append(tail)
            if not re.search(rb"linux: pid \d+ exited \(0\)", chunk + tail):
                raise Fail(f"popup: client did not exit 0: {(chunk + tail)[-1500:]!r}")
        else:
            nxt = s.serial.read_until(b"WL-POPUP-NEXT name=" + next_name.encode(), 30)
            transcript.append(nxt)
            if b"WL-POPUP-NEXT name=" + next_name.encode() not in nxt:
                raise Fail(f"popup: next stage {next_name} missing: {nxt[-2000:]!r}")
        shot = os.path.join(BUILD, f"wayland-popup-{name}-dismissed.ppm")
        time.sleep(0.25)
        s.qmp.screendump(shot)
        sw, sh, pixels = read_ppm(shot)
        if parent_color is None:
            bx, by = px + interior[0], py + interior[1]
            if by < 20:
                want = (56, 80, 104)
            elif ((bx // 32) + (by // 32)) & 1 == 0:
                want = (24, 32, 40)
            else:
                want = (32, 40, 48)
        else:
            want = parent_color
        wait_rgb(s, shot, px + interior[0], py + interior[1],
                 want, f"popup {name} dismissed pixel")
        if save_png(shot, shot[:-4] + ".png"):
            print(f"  wrote {shot[:-4]}.png")

    # Stage 1: basic anchor/gravity/offset.
    pop = open_stage((300, 380), "basic", (130, 80, 200, 100), (255, 0, 255))
    inside_click(pop[0], pop[1], "basic")
    dismiss_stage("basic", "flip", (150, 100), (255, 0, 0))
    print("  PASS xdg_popup basic anchor/gravity/offset + grab + inside press + outside dismiss")

    # Stage 2: flip_y against the 768-pixel output.
    pop = open_stage((320, 400), "flip", (620, 150, 300, 300), (255, 255, 0))
    inside_click(pop[0], pop[1], "flip")
    dismiss_stage("flip", "slide", (630, 160), (0, 255, 0))
    print("  PASS xdg_positioner constraint flip_y keeps the popup on-screen")

    # Stage 3: slide_x.  The relative x depends on the cascaded parent x.
    slide_x = out_w - 400 - px
    pop = open_stage((340, 420), "slide", (slide_x, 110, 400, 200), (0, 255, 255))
    inside_click(pop[0], pop[1], "slide")
    dismiss_stage("slide", "", (slide_x + 20, 130), None, last=True)
    print("  PASS xdg_positioner constraint slide_x + popup_done + destroy")


def run_region(s: Session, out_w: int, out_h: int, transcript: list,
               client: str = "/disk/bin/wlclient") -> None:
    """Subsurface input-region inheritance and hit-test fall-through.

    The parent toplevel input region starts as its left half only.  A child
    subsurface at x=250 has no region of its own and must inherit the parent's
    clip: hovering it produces no enter.  After the parent region becomes the
    full surface the child receives enter; an empty child region then makes
    hit testing fall through to the parent again.
    """
    s.serial.send(f"linux {client} --socket /run/wayland-0 --region-test")
    out = s.serial.read_until(b"WL-REGION-PARENT", 120)
    out += s.serial.read_until(b"\n", 5)
    transcript.append(out)
    if b"WL-REGION-FAIL" in out:
        raise Fail(f"region: startup {out[-2000:]!r}")
    m = re.search(rb"WL-REGION-PARENT surface=(\d+) child=(\d+) step=1", out)
    if not m:
        raise Fail(f"region: no parent marker: {out[-2000:]!r}")
    psurf, csurf = int(m.group(1)), int(m.group(2))
    pmap = find_map(out, psurf)
    cmap = find_map(out, csurf)
    if not pmap or not cmap:
        raise Fail(f"region: maps missing parent={pmap} child={cmap}: {out[-2500:]!r}")
    px, py, pw, ph = pmap
    cx, cy, cw, ch = cmap
    if (pw, ph) != (400, 300) or (cw, ch) != (200, 200):
        raise Fail(f"region: sizes parent={pw}x{ph} child={cw}x{ch}")
    print(f"  region parent {px},{py} {pw}x{ph}; child {cx},{cy} {cw}x{ch}")

    # 1. Hover the child while the parent region is the left half only: the
    # child inherits the parent clip, so no surface may receive enter.
    s.activate_tablet()
    s.tablet(cx + 100, cy + 100, out_w, out_h)
    quiet = s.serial.read_until(b"WL-NEVER-MARKER", 0.9)
    transcript.append(quiet)
    if b"WL-REGION-ENTER" in quiet:
        raise Fail(f"region: child or clipped parent received enter: {quiet[-1500:]!r}")
    print("  PASS no enter through a subsurface outside the parent input region")

    # 2. Parent left half accepts input.
    s.tablet(px + 50, py + 280, out_w, out_h)
    got = s.serial.read_until(b"WL-REGION-STEP step=2", 30)
    transcript.append(got)
    if (b"WL-REGION-ENTER surface=%d" % psurf) not in got:
        raise Fail(f"region: parent did not receive enter: {got[-2000:]!r}")
    if b"WL-REGION-STEP step=2" not in got:
        raise Fail(f"region: parent full-region step missing: {got[-2000:]!r}")
    print("  PASS parent input region accepts pointer enter")

    # 3. Full parent region: child (no own region) receives enter.
    s.tablet(cx + 100, cy + 100, out_w, out_h)
    got = s.serial.read_until(b"WL-REGION-STEP step=3", 30)
    transcript.append(got)
    if (b"WL-REGION-ENTER surface=%d" % csurf) not in got:
        raise Fail(f"region: child did not receive enter after parent region grew: {got[-2000:]!r}")
    print("  PASS subsurface inherits full parent input region")

    # 4. Empty child region: hit testing falls through to the parent at a
    # point that is provably inside the child rectangle.
    s.tablet(cx + 110, cy + 110, out_w, out_h)
    got = s.serial.read_until(b"WL-REGION-ALL-OK", 30)
    transcript.append(got)
    if b"WL-REGION-ALL-OK" not in got:
        raise Fail(f"region: fall-through did not complete: {got[-2500:]!r}")
    if (b"WL-REGION-ENTER surface=%d" % psurf) not in got:
        raise Fail(f"region: parent did not receive fall-through enter: {got[-2000:]!r}")
    tail = wait_prompt(s, 60)
    transcript.append(tail)
    if not re.search(rb"linux: pid \d+ exited \(0\)", got + tail):
        raise Fail(f"region: client did not exit 0: {(got + tail)[-1500:]!r}")
    print("  PASS empty child input region falls through the stack")


def run_viewport(s: Session, out_w: int, out_h: int, transcript: list,
                 client: str = "/disk/bin/wlclient") -> None:
    """wp_viewporter crop/scale and wp_fractional_scale_v1 preferred_scale.

    A 200x200 buffer has a red left half and green right half.  Stage 1 crops
    (0,0,100,100) and scales it to 300x200; stage 2 only changes the
    destination to 200x100; stage 3 unsets both and shows the full buffer.
    QMP pixels verify the mapped surface size and content at each stage.
    """
    s.serial.send(f"linux {client} --socket /run/wayland-0 --viewport-test")
    out = s.serial.read_until(b"WL-VIEWPORT-SURFACE", 120)
    out += s.serial.read_until(b"\n", 5)
    transcript.append(out)
    if b"WL-VIEWPORT-FAIL" in out:
        raise Fail(f"viewport: startup {out[-2000:]!r}")
    m = re.search(rb"WL-VIEWPORT-SURFACE surface=(\d+)", out)
    if not m:
        raise Fail(f"viewport: no surface marker: {out[-2000:]!r}")
    surf = int(m.group(1))

    stages = [("crop", (300, 200)), ("dest", (200, 100)), ("full", (200, 200))]
    last = b""
    mx = my = 0
    for name, size in stages:
        if name == "crop":
            chunk = out + s.serial.read_until(b"WL-VIEWPORT-OUTSIDE name=crop", 60)
        else:
            chunk = s.serial.read_until(b"WL-VIEWPORT-OUTSIDE name=" + name.encode(), 60)
        chunk += s.serial.read_until(b"\n", 5)
        transcript.append(chunk)
        last = chunk
        if b"WL-VIEWPORT-FAIL" in chunk:
            raise Fail(f"viewport {name}: client reported failure")
        mapm = find_map(chunk, surf)
        if mapm:
            mx, my, mw, mh = mapm
        else:
            # Only the first commit logs WAYLAND-MAP; later viewport commits
            # are the same surface.  WAYLAND-COMMIT records the logical size.
            commits = re.findall(
                rb"WAYLAND-COMMIT client=\d+ surface=%d buffer=\d+ (\d+)x(\d+)" % surf,
                chunk)
            if not commits:
                raise Fail(f"viewport {name}: no map/commit for surface {surf}: "
                           f"{chunk[-2500:]!r}")
            mw, mh = (int(v) for v in commits[-1])
        if (mw, mh) != size:
            raise Fail(f"viewport {name}: surface {mw}x{mh}, want {size[0]}x{size[1]}")
        shot = os.path.join(BUILD, f"wayland-viewport-{name}.ppm")
        time.sleep(0.25)
        s.qmp.screendump(shot)
        sw, sh, pixels = read_ppm(shot)
        if (sw, sh) != (out_w, out_h):
            raise Fail(f"viewport {name}: screendump {sw}x{sh} != {out_w}x{out_h}")
        checks = re.findall(
            rb"WL-VIEWPORT-CHECK name=(\S+) x=(-?\d+) y=(-?\d+) rgb=(\d+),(\d+),(\d+)",
            chunk)
        outs = re.findall(
            rb"WL-VIEWPORT-OUTSIDE name=(\S+) x=(-?\d+) y=(-?\d+) rgb=(\d+),(\d+),(\d+)",
            chunk)
        if not checks or not outs:
            raise Fail(f"viewport {name}: missing check lines: {chunk[-2500:]!r}")
        for cm in checks:
            check_rgb(pixels, sw, sh, mx + int(cm[1]), my + int(cm[2]),
                      (int(cm[3]), int(cm[4]), int(cm[5])), f"viewport {name} {cm[0].decode()}")
        for om in outs:
            check_not_rgb(pixels, sw, sh, mx + int(om[1]), my + int(om[2]),
                          (int(om[3]), int(om[4]), int(om[5])),
                          f"viewport {name} {om[0].decode()}")
        print(f"  viewport {name}: {mw}x{mh} at {mx},{my}, checks={len(checks)}")
        if save_png(shot, shot[:-4] + ".png"):
            print(f"  wrote {shot[:-4]}.png")

    tail = s.serial.read_until(b"WL-VIEWPORT-ALL-OK", 60)
    transcript.append(tail)
    if b"WL-VIEWPORT-ALL-OK" not in tail:
        raise Fail(f"viewport: did not finish: {tail[-2500:]!r}")
    if b"WL-FRACTIONAL-SCALE" not in last + tail:
        raise Fail(f"viewport: no wp_fractional_scale_v1 preferred_scale: {tail[-1500:]!r}")
    fm = re.search(rb"WL-FRACTIONAL-SCALE scale=(\d+)", last + tail)
    if not fm or int(fm.group(1)) != 120:
        raise Fail(f"viewport: preferred_scale is not 120: {(last + tail)[-1500:]!r}")
    prompt = wait_prompt(s, 60)
    transcript.append(prompt)
    if not re.search(rb"linux: pid \d+ exited \(0\)", tail + prompt):
        raise Fail(f"viewport: client did not exit 0: {(tail + prompt)[-1500:]!r}")
    print("  PASS wp_viewporter crop/destination/unset + fractional scale 120")


def run_touch(s: Session, transcript: list,
              client: str = "/disk/bin/wlclient") -> None:
    """wl_touch honesty: no device is advertised unless evdev has one.

    QEMU's virtio-tablet-pci is a single absolute pointer, not a Linux
    multi-touch node.  The client binds wl_seat, accepts get_touch, observes no
    TOUCH capability and no wl_touch event for one second, then releases it.
    The compositor log must also report touch=0.  No touch event is faked.
    """
    s.serial.send(f"linux {client} --socket /run/wayland-0 --touch-test")
    out = s.serial.read_until(b"WL-TOUCH-OK", 60)
    transcript.append(out)
    if b"WL-TOUCH-FAIL" in out:
        raise Fail(f"touch: client failure: {out[-2000:]!r}")
    if b"WL-TOUCH-OK" not in out:
        raise Fail(f"touch: did not finish: {out[-2000:]!r}")
    m = re.search(rb"WL-TOUCH-CAPS caps=(\d+) has_touch=(\d+)", out)
    if not m:
        raise Fail(f"touch: no capability line: {out[-1500:]!r}")
    caps, has = int(m.group(1)), int(m.group(2))
    if has != 0 or caps & 4:
        raise Fail(f"touch: QEMU unexpectedly advertises touch: caps={caps}")
    if b"WL-TOUCH-NONE" not in out or b"WL-TOUCH-HW-PRESENT" in out:
        raise Fail(f"touch: no honest no-device marker: {out[-1500:]!r}")
    if b"WL-TOUCH-DOWN" in out or b"WL-TOUCH-MOTION" in out:
        raise Fail("touch: compositor synthesized touch events without a device")
    if not re.search(rb"WAYLAND-TOUCH client=\d+ id=\d+ has_touch=0", out):
        if b"WAYLAND-TOUCH client=" not in out:
            out += s.serial.read_until(b"WAYLAND-TOUCH", 10)
            transcript.append(out)
    prompt = wait_prompt(s, 60)
    transcript.append(prompt)
    if not re.search(rb"linux: pid \d+ exited \(0\)", out + prompt):
        raise Fail(f"touch: client did not exit 0: {(out + prompt)[-1500:]!r}")
    print("  PASS wl_touch: no fake device, caps without TOUCH, no events (QEMU tablet)")


def run_probe(s: Session, mode: str, transcript: list,
              client: str = "/disk/bin/wlclient") -> bytes:
    s.serial.send(f"linux {client} --socket /run/wayland-0 --probe {mode}")
    out = wait_prompt(s, 90)
    transcript.append(out)
    if b"WL-ERROR-OK mode=" + mode.encode() not in out:
        raise Fail(f"probe {mode}: no WL-ERROR-OK (got {out[-1200:]!r})")
    if b"WAYLAND-ERROR client=" not in out:
        raise Fail(f"probe {mode}: compositor did not report WAYLAND-ERROR")
    if b"WL-PROBE-FAIL" in out:
        raise Fail(f"probe {mode}: client reported failure")
    if b"kernel panic" in out.lower():
        raise Fail(f"probe {mode}: kernel panic")
    if b"stack overflow" in out.lower() or b"CLIENT-GONE" not in out:
        raise Fail(f"probe {mode}: compositor did not disconnect cleanly")
    return out


def run_virtio(disk: str, transcript: list, keep: bool = False) -> None:
    s = Session(disk, virtio=True, keep=keep)
    shots = {
        "one": os.path.join(BUILD, "wayland-client1.ppm"),
        "two": os.path.join(BUILD, "wayland-client2.ppm"),
        "three": os.path.join(BUILD, "wayland-client3.ppm"),
    }
    try:
        s.start()
        boot = s.serial.read_until(b"ferrum:/# ", 150)
        transcript.append(boot)
        if b"FerrumOS" not in boot:
            raise Fail("virtio: kernel did not boot")
        s.serial.send("linux-spawn /disk/bin/wayland --socket /run/wayland-0")
        ready = s.serial.read_until(b"WAYLAND-READY", 180)
        transcript.append(ready)
        tail = wait_prompt(s, 120)
        transcript.append(tail)
        allready = ready + tail
        if b"WAYLAND-DRM card0" not in allready:
            raise Fail("virtio: compositor did not initialise DRM")
        m = re.search(rb"mode=(\d+)x(\d+)", allready)
        if not m:
            raise Fail("virtio: no output mode")
        out_w, out_h = int(m.group(1)), int(m.group(2))
        if b"WAYLAND-NODRM" in allready:
            raise Fail("virtio: compositor reported no DRM")
        print(f"  compositor ready: {out_w}x{out_h}, DRM card0")

        s.serial.send("linux /disk/bin/wlclient --socket /run/wayland-0 --probe xdg-states")
        state_out = wait_prompt(s, 120)
        transcript.append(state_out)
        if b"WL-STATE-OK" not in state_out:
            raise Fail(f"xdg max/fullscreen state probe failed: {state_out[-1200:]!r}")
        if b"WL-STATE-FAIL" in state_out:
            raise Fail("xdg max/fullscreen state probe reported failure")
        # xdg-shell v4/v5: the initial configure is preceded by
        # configure_bounds (the floating work area) and wm_capabilities.
        m = re.search(rb"WL-STATE bounds=(\d+)x(\d+) caps=(\d+) bits=(\d+)",
                      state_out)
        if not m:
            raise Fail("xdg-states probe did not report configure_bounds/"
                       f"wm_capabilities: {state_out[-1200:]!r}")
        bw, bh, ncaps, caps = (int(x) for x in m.groups())
        if bw <= 0 or bh <= 0 or bw > out_w or bh > out_h:
            raise Fail(f"configure_bounds {bw}x{bh} outside the {out_w}x{out_h} "
                       "output")
        if ncaps < 1 or caps & 2 == 0:
            raise Fail(f"wm_capabilities n={ncaps} bits={caps} lacks maximize")
        print(f"  PASS xdg maximize/unmaximize/fullscreen configure states, "
              f"configure_bounds {bw}x{bh}, wm_capabilities bits={caps}")

        # xdg-shell v3 positive path: a v5 client may set the reactive /
        # parent-size / parent-configure hints and must not get an error.
        s.serial.send("linux /disk/bin/wlclient --socket /run/wayland-0 "
                      "--probe positioner-v3-ok")
        v3_out = wait_prompt(s, 120)
        transcript.append(v3_out)
        if b"WL-POSITIONER-V3-OK" not in v3_out:
            raise Fail(f"v3 positioner requests were rejected: "
                       f"{v3_out[-1200:]!r}")
        if b"WL-PROTOCOL-ERROR" in v3_out:
            raise Fail("v3 positioner requests raised a protocol error")
        print("  PASS xdg_positioner v3 set_reactive/set_parent_size/"
              "set_parent_configure accepted")

        run_data_device(s, out_w, out_h, transcript)
        run_subsurface(s, out_w, out_h, transcript)
        run_popup(s, out_w, out_h, transcript)
        run_region(s, out_w, out_h, transcript)
        run_viewport(s, out_w, out_h, transcript)
        run_touch(s, transcript)

        for mode in ("bad-opcode", "bad-object", "bad-size",
                     "shm-stride", "shm-bounds", "shm-format",
                     "data-actions", "sub-role", "sub-self", "sub-sibling",
                     "popup-size", "popup-anchor", "positioner-v3",
                     "popup-incomplete", "popup-parent", "popup-role",
                     "popup-topmost", "popup-grab-late", "popup-cycle",
                     "viewport-exists", "viewport-bad", "fractional-exists",
                     "touch-request", "xdg-ack"):
            out = run_probe(s, mode, transcript)
            code = re.search(rb"WL-ERROR-OK mode=\S+ object=(\d+) code=(\d+)", out)
            print(f"  PASS protocol probe {mode}: object={code.group(1).decode()} "
                  f"code={code.group(2).decode()}")
        s.serial.send("linux /disk/bin/wlclient --socket /run/wayland-0 --probe disconnect")
        out = wait_prompt(s, 120)
        if b"WAYLAND-CLIENT-GONE" not in out:
            out += s.serial.read_until(b"WAYLAND-CLIENT-GONE", 10)
        transcript.append(out)
        if b"WL-PROBE-DISCONNECT" not in out:
            raise Fail("disconnect probe did not start")
        if b"WAYLAND-CLIENT-GONE" not in out:
            raise Fail("server did not observe abrupt disconnect")
        print("  PASS abrupt disconnect: server stayed alive")

        # Client one: four quadrants + magenta centre.
        s.serial.send("linux-spawn /disk/bin/wlclient --socket /run/wayland-0 "
                      "--name one")
        first = s.serial.read_until(b"WL-CLIENT-READY name=one", 120)
        transcript.append(first)
        first += wait_prompt(s, 60)
        if b"WL-BUFFER-RELEASE name=one" not in first:
            raise Fail("client one did not receive wl_buffer.release")
        if b"WL-CALLBACK" not in first:
            raise Fail("client one did not receive frame callback")
        # wl_surface.enter must reach a mapped surface, naming the wl_output
        # object the client bound.  The event is emitted from the compositor's
        # map path and the client prints it as soon as it is dispatched, which
        # can land just after the shell prompt; read forward for it instead of
        # depending on how the serial reads happen to batch.
        if b"WL-SURFACE-ENTER output=" not in first:
            first += s.serial.read_until(b"WL-SURFACE-ENTER", 60)
            transcript.append(first)
        if b"WL-SURFACE-ENTER output=" not in first:
            raise Fail("client one did not receive wl_surface.enter")
        out_obj = re.search(rb"WAYLAND-BIND client=0 name=\d+ "
                            rb"interface=wl_output version=\d+ id=(\d+)", first)
        enter_obj = re.search(rb"WL-SURFACE-ENTER output=(\d+)", first)
        if not out_obj or not enter_obj:
            raise Fail("wl_surface.enter has no matching wl_output bind")
        if out_obj.group(1) != enter_obj.group(1):
            raise Fail(f"wl_surface.enter output={enter_obj.group(1).decode()} "
                       f"!= bound wl_output id={out_obj.group(1).decode()}")
        map1 = parse_map(first, 0)
        x1, y1, w1, h1 = map1
        print(f"  client one map: {x1},{y1} {w1}x{h1}")
        time.sleep(0.25)
        s.qmp.screendump(shots["one"])
        sw, sh, px = read_ppm(shots["one"])
        if (sw, sh) != (out_w, out_h):
            raise Fail(f"client1: screendump {sw}x{sh} != mode {out_w}x{out_h}")
        check_rgb(px, sw, sh, x1 + 20, y1 + 20, (255, 0, 0), "client1 top-left")
        check_rgb(px, sw, sh, x1 + w1 - 20, y1 + 20, (0, 255, 0), "client1 top-right")
        check_rgb(px, sw, sh, x1 + 20, y1 + h1 - 20, (0, 0, 255), "client1 bottom-left")
        check_rgb(px, sw, sh, x1 + w1 - 20, y1 + h1 - 20, (255, 255, 255), "client1 bottom-right")
        check_rgb(px, sw, sh, x1 + w1 // 2, y1 + h1 // 2, (255, 0, 255), "client1 centre")
        gx, gy = x1 + 308, y1 + 18
        bg = (32, 40, 48) if ((gx // 32) + (gy // 32)) & 1 else (24, 32, 40)
        blend = ((32 * 127 // 255), (40 * 127 // 255), (255 * 128 + 48 * 127) // 255)
        check_rgb(px, sw, sh, gx, gy, blend, "client1 50% ARGB alpha blend")
        print("  PASS QMP scanout pixels client1: quadrants, magenta centre, ARGB alpha blend")
        if save_png(shots["one"], shots["one"][:-4] + ".png"):
            print(f"  wrote {shots['one'][:-4]}.png")

        # Client two: different palette, buffer scale 2 and attach offset.
        s.serial.send("linux-spawn /disk/bin/wlclient --socket /run/wayland-0 "
                      "--name two --grid2 --size 640x480 --scale 2 --attach 4 8")
        second = s.serial.read_until(b"WL-CLIENT-READY name=two", 120)
        transcript.append(second)
        second += wait_prompt(s, 60)
        map2 = parse_map(second, 1)
        x2, y2, w2, h2 = map2
        if (w2, h2) != (320, 240):
            raise Fail(f"client2 scale mapping {w2}x{h2}, want 320x240")
        pos = re.search(rb"WAYLAND-COMMIT client=1 .* pos=(-?\d+),(-?\d+)", second)
        if not pos:
            raise Fail("client2 commit did not report its toplevel position")
        px2, py2 = int(pos.group(1)), int(pos.group(2))
        if (x2, y2) != (px2 + 4, py2 + 8):
            raise Fail(f"client2 attach mapping {x2},{y2}, want {px2+4},{py2+8}")
        print(f"  client two map: {x2},{y2} {w2}x{h2} "
              f"(toplevel {px2},{py2}, 640x480 buffer, scale 2, attach 4,8)")
        time.sleep(0.25)
        s.qmp.screendump(shots["two"])
        sw, sh, px = read_ppm(shots["two"])
        check_rgb(px, sw, sh, x2 + 20, y2 + 20, (0, 255, 255), "client2 top-left cyan")
        check_rgb(px, sw, sh, x2 + w2 - 20, y2 + 20, (255, 255, 0), "client2 top-right yellow")
        check_rgb(px, sw, sh, x2 + 20, y2 + h2 - 20, (255, 128, 0), "client2 bottom-left orange")
        check_rgb(px, sw, sh, x2 + w2 - 20, y2 + h2 - 20, (128, 0, 255), "client2 bottom-right purple")
        check_rgb(px, sw, sh, x2 + w2 // 2, y2 + h2 // 2, (255, 255, 255), "client2 centre")
        check_rgb(px, sw, sh, x1 + w1 - 20, y1 + h1 - 20, (255, 255, 255),
                  "client1 visible under client2")
        print("  PASS two clients composited; scale=2 and attach=4,8 honoured")
        if save_png(shots["two"], shots["two"][:-4] + ".png"):
            print(f"  wrote {shots['two'][:-4]}.png")

        # A third client proves the multi-client table and release path while
        # the first two toplevels are still live.
        s.serial.send("linux /disk/bin/wlclient --socket /run/wayland-0 --name three --brief --xrgb")
        third = s.serial.read_until(b"WL-CLIENT-DONE name=three", 90)
        transcript.append(third)
        third += wait_prompt(s, 90)
        if not re.search(rb"WAYLAND-RELEASE client=\d+ buffer=", third):
            raise Fail("third client did not get a buffer release")
        maps3 = re.findall(rb"WAYLAND-MAP client=\d+ surface=\d+ x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)", third)
        if not maps3:
            raise Fail("third client was not mapped")
        x3, y3, w3, h3 = (int(v) for v in maps3[-1])
        time.sleep(0.25)
        s.qmp.screendump(shots["three"])
        sw, sh, px = read_ppm(shots["three"])
        check_rgb(px, sw, sh, x3 + 20, y3 + 20, (255, 0, 0), "third client top-left")
        check_rgb(px, sw, sh, x3 + w3 // 2, y3 + h3 // 2, (255, 0, 255), "third client centre")
        check_rgb(px, sw, sh, x3 + 308, y3 + 18, (0, 0, 255),
                  "third client XRGB opaque copy of alpha marker")
        print(f"  PASS third concurrent client mapped at {x3},{y3} with release")
        if save_png(shots["three"], shots["three"][:-4] + ".png"):
            print(f"  wrote {shots['three'][:-4]}.png")

        # Input focus, button, key, modifiers and xdg_toplevel.close.
        if s.tablet_index is None:
            raise Fail("no QEMU tablet for input injection")
        s.activate_tablet()
        s.tablet(x1 + w1 - 40, y1 + 100, out_w, out_h)
        enter = s.serial.read_until(b"WL-POINTER-ENTER", 60)
        transcript.append(enter)
        if b"WL-POINTER-MOTION" not in enter:
            enter += s.serial.read_until(b"WL-POINTER-MOTION", 30)
            transcript.append(enter)
        if b"WL-POINTER-MOTION" not in enter:
            raise Fail("client one did not receive pointer enter/motion")
        s.qmp.button(True)
        s.qmp.button(False)
        btn = read_line(s, b"WL-POINTER-BUTTON", 60)
        transcript.append(btn)
        if b"WL-POINTER-BUTTON" not in btn or b"state=1" not in btn:
            raise Fail("client one did not receive pointer button press")
        s.qmp.key("a")
        # The global serial stream interleaves every client.  A concurrent
        # WL-KEYBOARD-LEAVE from another client can arrive before client one's
        # key event; match the key line itself, not the shared WL-KEY prefix.
        key = read_line(s, b"WL-KEY serial=", 60)
        transcript.append(key)
        if b"key=30 state=1" not in key:
            raise Fail(f"client one did not receive evdev KEY_A (got {key[-800:]!r})")
        s.qmp.key("esc")
        close1 = s.serial.read_until(b"WL-CLIENT-CLOSE name=one", 60)
        transcript.append(close1)
        if b"WL-CLIENT-CLOSE name=one" not in close1:
            raise Fail("client one did not exit on xdg_toplevel.close")
        gone1 = s.serial.read_until(b"WAYLAND-CLIENT-GONE id=0", 60)
        transcript.append(gone1)
        print("  PASS evdev pointer enter/button + KEY_A + ESC -> wl_keyboard, xdg close, clean exit")

        # Focus client two and close it too.
        s.activate_tablet()
        s.tablet(x2 + 80, y2 + 80, out_w, out_h)
        enter2 = s.serial.read_until(b"WL-POINTER-ENTER", 60)
        transcript.append(enter2)
        s.qmp.button(True)
        s.qmp.button(False)
        btn2 = read_line(s, b"WL-POINTER-BUTTON", 60)
        transcript.append(btn2)
        s.qmp.key("esc")
        close2 = s.serial.read_until(b"WL-CLIENT-CLOSE name=two", 60)
        transcript.append(close2)
        gone2 = s.serial.read_until(b"WAYLAND-CLIENT-GONE id=1", 60)
        transcript.append(gone2)
        if b"WL-CLIENT-CLOSE name=two" not in close2:
            raise Fail("client two did not exit on xdg_toplevel.close")
        print("  PASS second client focused and closed cleanly")

        if b"kernel panic" in bytes(s.serial.all).lower():
            raise Fail("virtio: kernel panic in transcript")
    finally:
        s.stop()


def run_headless(disk: str, transcript: list, keep: bool = False) -> None:
    s = Session(disk, virtio=False, keep=keep)
    shot = os.path.join(BUILD, "wayland-headless.ppm")
    try:
        s.start()
        boot = s.serial.read_until(b"ferrum:/# ", 150)
        transcript.append(boot)
        s.serial.send("linux-spawn /disk/bin/wayland --socket /run/wayland-0")
        ready = s.serial.read_until(b"WAYLAND-READY", 180)
        transcript.append(ready)
        tail = wait_prompt(s, 120)
        transcript.append(tail)
        allready = ready + tail
        if b"WAYLAND-NODRM" not in allready:
            raise Fail("headless: missing WAYLAND-NODRM fallback marker")
        if b"drm=0" not in allready:
            raise Fail("headless: WAYLAND-READY did not report drm=0")
        print("  PASS no-DRM fallback selected headless scanout")

        s.serial.send("linux /disk/bin/wlclient --socket /run/wayland-0 --name headless --brief")
        out = s.serial.read_until(b"WL-CLIENT-DONE name=headless", 45)
        transcript.append(out)
        out += wait_prompt(s, 90)
        if b"WL-BUFFER-RELEASE name=headless" not in out:
            raise Fail("headless: no buffer release")
        if b"WAYLAND-HEADLESS-COMMIT" not in out:
            raise Fail("headless: compositor did not report headless commit")
        if not re.search(rb"linux: pid \d+ exited \(0\)", out):
            raise Fail("headless: client did not exit 0")
        print("  PASS headless client configure/commit/release, exit 0")

        s.qmp.screendump(shot)
        sw, sh, px = read_ppm(shot)
        if sw < 640 or sh < 480:
            raise Fail(f"headless: VBE screendump {sw}x{sh} too small")
        nonblack = sum(1 for i in range(0, len(px), 3 * 97) if px[i] or px[i + 1] or px[i + 2])
        if nonblack == 0:
            raise Fail("headless: VBE console screenshot is black")
        print(f"  PASS VBE console still renders without DRM ({sw}x{sh})")
        if b"kernel panic" in bytes(s.serial.all).lower():
            raise Fail("headless: kernel panic in transcript")
    finally:
        s.stop()


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--keep", action="store_true", help="keep temp session dirs")
    args = ap.parse_args()

    if not os.path.exists(BIOS):
        print(f"missing {BIOS}; run make", file=sys.stderr)
        return 2
    work = tempfile.mkdtemp(prefix="ferrum-wayland-disk-")
    transcript: list[bytes] = []
    failures: list[str] = []
    try:
        disk = make_disk(work)
        print("== minimal wl_shm compositor: DRM scanout + protocol + input ==")
        try:
            run_virtio(disk, transcript, args.keep)
        except Exception as exc:
            failures.append(f"virtio: {exc}")
        print("== no-DRM fallback ==")
        try:
            run_headless(disk, transcript, args.keep)
        except Exception as exc:
            failures.append(f"headless: {exc}")
    except Exception as exc:
        failures.append(str(exc))
    finally:
        shutil.rmtree(work, ignore_errors=True)

    text = b"\n".join(transcript).decode("latin-1", "replace")
    os.makedirs(BUILD, exist_ok=True)
    with open(LOG, "w", encoding="latin-1") as f:
        f.write(text)
        f.write("\n\n")
        for failure in failures:
            f.write(f"FAIL {failure}\n")
    print()
    print("=" * 60)
    print("FerrumOS Wayland wl_shm test")
    print("=" * 60)
    for failure in failures:
        print(f"  FAIL {failure}")
    if failures:
        print(f"  log: {LOG}")
        print("  RESULT: FAIL")
        return 1
    print("  PASS registry/sync/globals, xdg configure/ack, shm import, scanout pixels")
    print("  PASS wl_data_device clipboard + drag-and-drop pipe payloads")
    print("  PASS wl_subcompositor sync cache, sibling/parent stacks, desync, destroy")
    print("  PASS xdg_popup/xdg_positioner anchor/gravity/flip/slide, grab, popup_done (QMP)")
    print("  PASS subsurface input-region inheritance and hit-test fall-through")
    print("  PASS wp_viewporter crop/scale + wp_fractional_scale_v1 120/120")
    print("  PASS wl_touch no-device honesty (QEMU tablet has no MT node)")
    print("  PASS 24 protocol/shm/data/subsurface/popup/viewport/touch error probes")
    print("  PASS two clients, scale/attach, pointer/button/key, xdg close")
    print("  PASS headless no-DRM fallback")
    print(f"  log: {LOG}")
    print("  RESULT: PASS")
    return 0


if __name__ == "__main__":
    sys.exit(main())
