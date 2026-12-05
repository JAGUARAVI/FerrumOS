#!/usr/bin/env python3
"""FerrumOS DRM/KMS M1 end-to-end test.

Boots a *copy* of the BIOS disk image with

    -vga none -device virtio-gpu-pci

injects the static glibc `/disk/bin/drmprobe`, and drives it over the serial
console.  The probe uses raw Linux DRM ioctls (no libdrm), creates a dumb
buffer at the connector mode, maps it through `/dev/dri/card0`, paints four
coloured quadrants plus a magenta centre, and commits it with
DIRTYFB/PAGE_FLIP.  The harness captures the QEMU QMP ``screendump`` while the
pattern is on scanout 0 and checks the pixels.

A second boot without virtio-gpu (normal VBE console) proves:
  * `/dev/dri/card0` is absent and open() returns ENOENT;
  * the native VBE console still renders text.

Success requires every serial marker, `DRM-OK`, exit status 0, a matching
screenshot size, and the expected quadrant colours.

Usage:
    tests/drm/drm_test.py
    tests/drm/drm_test.py --keep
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
import time

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
BUILD = os.path.join(ROOT, "build")
BIOS = os.path.join(BUILD, "ferrum-bios.img")
FS_BASE = os.path.join(BUILD, "ffs2.img")
KERNEL = os.path.join(BUILD, "kernel.bin")
LOG = os.path.join(BUILD, "drm-test.log")
SOURCE = os.path.join(ROOT, "tests", "drm", "drm_probe.c")
AUTH_SOURCE = os.path.join(ROOT, "tests", "drm", "drm_auth_probe.c")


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
    def __init__(self, sock):
        self.sock = sock
        self.sock.setblocking(False)
        self.buf = b""

    def read_until(self, needle: bytes, timeout=120.0) -> bytes:
        end = time.time() + timeout
        while time.time() < end:
            idx = self.buf.find(needle)
            if idx >= 0:
                out = self.buf[: idx + len(needle)]
                self.buf = self.buf[idx + len(needle):]
                return out
            r, _, _ = select.select([self.sock], [], [], 0.2)
            if r:
                chunk = self.sock.recv(65536)
                if not chunk:
                    break
                self.buf += chunk
        out = self.buf
        self.buf = b""
        return out

    def send(self, text: str):
        self.sock.sendall(text.encode() + b"\n")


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

    def screendump(self, path: str):
        self.cmd("screendump", {"filename": path})
        deadline = time.time() + 10
        while time.time() < deadline:
            if os.path.exists(path) and os.path.getsize(path) > 100:
                time.sleep(0.05)
                return
            time.sleep(0.02)
        raise Fail(f"screendump missing: {path}")


class Session:
    def __init__(self, image: str, virtio: bool):
        self.dir = tempfile.mkdtemp(prefix="ferrum-drm-")
        self.serial_path = os.path.join(self.dir, "serial.sock")
        self.qmp_path = os.path.join(self.dir, "qmp.sock")
        self.image = image
        self.virtio = virtio
        self.proc = None
        self.serial = None
        self.qmp = None

    def start(self):
        cmd = [
            "qemu-system-x86_64", "-M", "q35", "-cpu", "max", "-m", "1024",
            "-smp", "1", "-display", "none", "-no-reboot",
            "-serial", f"unix:{self.serial_path},server=on,wait=on",
            "-qmp", f"unix:{self.qmp_path},server=on,wait=off",
            "-nic", "none",
            "-drive", f"file={self.image},format=raw,if=ide",
        ]
        if self.virtio:
            cmd += ["-vga", "none", "-device", "virtio-gpu-pci"]
        else:
            cmd += ["-vga", "std"]
        self.proc = subprocess.Popen(cmd, stdout=subprocess.DEVNULL,
                                     stderr=subprocess.DEVNULL)
        self.serial = Serial(connect_unix(self.serial_path, 30))
        self.qmp = QMP(connect_unix(self.qmp_path, 5))

    def stop(self):
        try:
            if self.qmp:
                self.qmp.cmd("quit")
        except Exception:
            pass
        if self.proc and self.proc.poll() is None:
            self.proc.terminate()
            try:
                self.proc.wait(5)
            except subprocess.TimeoutExpired:
                self.proc.kill()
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
    r, g, b = pixel(px, w, x, y)
    wr, wg, wb = want
    if abs(r - wr) > 16 or abs(g - wg) > 16 or abs(b - wb) > 16:
        raise Fail(f"{label} at ({x},{y}) is ({r},{g},{b}), want {want}")


def save_png(ppm: str, png: str) -> bool:
    try:
        from PIL import Image
    except ImportError:
        return False
    Image.open(ppm).save(png)
    return True


def build_probe(work: str) -> str:
    if shutil.which("gcc") is None:
        raise Fail("gcc not found; cannot build the static glibc probe")
    exe = os.path.join(work, "drmprobe")
    subprocess.run(
        ["gcc", "-static", "-O2", "-no-pie", "-Wall", "-Wextra",
         SOURCE, "-o", exe],
        check=True,
    )
    return exe


def build_auth_probe(work: str) -> str:
    if shutil.which("gcc") is None:
        raise Fail("gcc not found; cannot build the static glibc probe")
    exe = os.path.join(work, "drmauthprobe")
    subprocess.run(
        ["gcc", "-static", "-O2", "-no-pie", "-Wall", "-Wextra",
         AUTH_SOURCE, "-o", exe],
        check=True,
    )
    return exe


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


def make_disk(work: str, probe: str, auth_probe: str) -> str:
    fs = os.path.join(work, "ffs2.img")
    shutil.copyfile(FS_BASE, fs)
    hostfs = build_hostfs()
    subprocess.run([hostfs, "--image", fs,
                    "--put", probe, "/bin/drmprobe",
                    "--put", auth_probe, "/bin/drmauthprobe"],
                   check=True, stdout=subprocess.DEVNULL)
    disk = os.path.join(work, "disk.img")
    subprocess.run(
        [sys.executable, os.path.join(ROOT, "tools", "mkdisk.py"),
         "--stage1", os.path.join(BUILD, "stage1.bin"),
         "--stage2", os.path.join(BUILD, "stage2.bin"),
         "--kernel", KERNEL, "--fs", fs, "--out", disk],
        check=True, stdout=subprocess.DEVNULL,
    )
    return disk


def run_virtio(disk: str, transcript: list, keep: bool) -> list:
    failures: list[str] = []
    s = Session(disk, virtio=True)
    shot = os.path.join(BUILD, "drm-virtio.ppm")
    try:
        s.start()
        boot = s.serial.read_until(b"ferrum:/# ", 90)
        transcript.append(boot)
        if b"FerrumOS" not in boot:
            failures.append("virtio: kernel did not boot")
        if b"virtio-gpu: KMS card0" not in boot:
            failures.append("virtio: boot log has no virtio-gpu KMS line")
        s.serial.send("linux /disk/bin/drmprobe")
        out = s.serial.read_until(b"DRM-FLIP-OK", 120)
        transcript.append(out)
        m = re.search(rb"DRM-MODE (\d+)x(\d+)", out)
        if not m:
            failures.append("virtio: probe did not report DRM-MODE")
            mode = None
        else:
            mode = (int(m.group(1)), int(m.group(2)))
        if b"DRM-OK" in out or b"DRM-FAIL" in out or b"DRM-RESULT" in out:
            failures.append("virtio: probe failed before the flip")
        for marker in (b"DRM-DUMB", b"DRM-MMAP-OK", b"DRM-SETCRTC-OK"):
            if marker not in out:
                failures.append(f"virtio: missing {marker.decode()} marker")
        if mode is not None:
            s.qmp.screendump(shot)
            if not os.path.exists(shot):
                failures.append("virtio: QMP screendump missing")
            else:
                w, h, px = read_ppm(shot)
                print(f"  screendump {w}x{h}, connector {mode[0]}x{mode[1]}")
                if (w, h) != mode:
                    failures.append(
                        f"virtio: screendump {w}x{h} != mode {mode[0]}x{mode[1]}")
                else:
                    try:
                        check_rgb(px, w, h, w // 4, h // 4, (255, 0, 0),
                                  "top-left quadrant")
                        check_rgb(px, w, h, 3 * w // 4, h // 4, (0, 255, 0),
                                  "top-right quadrant")
                        check_rgb(px, w, h, w // 4, 3 * h // 4, (0, 0, 255),
                                  "bottom-left quadrant")
                        check_rgb(px, w, h, 3 * w // 4, 3 * h // 4,
                                  (255, 255, 255), "bottom-right quadrant")
                        check_rgb(px, w, h, w // 2, h // 2, (255, 0, 255),
                                  "centre marker")
                    except Fail as exc:
                        failures.append(f"virtio: {exc}")
                png = os.path.join(BUILD, "drm-virtio.png")
                if save_png(shot, png):
                    print(f"  wrote {png}")
                else:
                    print("  note: Pillow missing, keeping PPM only")
        end = s.serial.read_until(b"ferrum:/# ", 60)
        transcript.append(end)
        if b"DRM-OK" not in out + end:
            failures.append("virtio: no DRM-OK marker")
        if b"DRM-FAIL" in out + end or b"DRM-RESULT" in out + end:
            failures.append("virtio: probe reported a failure")
        if not re.search(rb"linux: pid \d+ exited \(0\)", out + end):
            failures.append("virtio: probe did not exit 0")

        s.serial.send("linux /disk/bin/drmauthprobe")
        auth = s.serial.read_until(b"ferrum:/# ", 150)
        transcript.append(auth)
        for marker in (b"DRM-MASTER-RENDER-OK", b"DRM-MASTER-CAPS-OK",
                       b"DRM-MASTER-UNIQUE-OK", b"DRM-MASTER-MAGIC-OK",
                       b"DRM-MASTER-AUTH-OK", b"DRM-MASTER-GATE-OK",
                       b"DRM-MASTER-PLANE-OK", b"DRM-MASTER-PROPERTY-OK",
                       b"DRM-MASTER-OBJPROPS-OK",
                       b"DRM-MASTER-CHILD-CONFLICT-OK",
                       b"DRM-MASTER-CHILD-DEATH-OK",
                       b"DRM-MASTER-LIFETIME-OK", b"DRM-MASTER-OK"):
            if marker not in auth:
                failures.append(f"virtio: missing {marker.decode()} marker")
        if b"DRM-MASTER-FAIL" in auth or b"DRM-MASTER-RESULT" in auth:
            failures.append("virtio: master/auth probe reported a failure")
        if not re.search(rb"linux: pid \d+ exited \(0\)", auth):
            failures.append("virtio: master/auth probe did not exit 0")
        s.qmp.cmd("quit")
    except Exception as exc:
        failures.append(f"virtio: {exc}")
    finally:
        s.stop()
    return failures


def run_fallback(disk: str, transcript: list) -> list:
    failures: list[str] = []
    s = Session(disk, virtio=False)
    shot = os.path.join(BUILD, "drm-fallback.ppm")
    try:
        s.start()
        boot = s.serial.read_until(b"ferrum:/# ", 90)
        transcript.append(boot)
        if b"virtio-gpu" in boot:
            failures.append("fallback: virtio-gpu log line without the device")
        s.serial.send("linux /disk/bin/drmprobe --absent")
        out = s.serial.read_until(b"DRM-ABSENT-OK", 45)
        transcript.append(out)
        if b"DRM-ABSENT-OK" not in out:
            failures.append("fallback: probe did not report absent card0")
        end = s.serial.read_until(b"ferrum:/# ", 45)
        transcript.append(end)
        if not re.search(rb"linux: pid \d+ exited \(0\)", out + end):
            failures.append("fallback: probe did not exit 0")
        # The native VBE console path must still draw text without virtio-gpu.
        s.qmp.screendump(shot)
        w, h, px = read_ppm(shot)
        bright = 0
        for y in range(0, h, 4):
            for x in range(0, w, 4):
                r, g, b = pixel(px, w, x, y)
                if r + g + b > 300:
                    bright += 1
        print(f"  fallback screendump {w}x{h}, bright samples={bright}")
        if bright < 50:
            failures.append("fallback: VBE console screenshot looks blank")
        if save_png(shot, os.path.join(BUILD, "drm-fallback.png")):
            print(f"  wrote {os.path.join(BUILD, 'drm-fallback.png')}")
        s.qmp.cmd("quit")
    except Exception as exc:
        failures.append(f"fallback: {exc}")
    finally:
        s.stop()
    return failures


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--keep", action="store_true",
                    help="keep the temporary FFS2/disk image")
    args = ap.parse_args()
    for path in (BIOS, FS_BASE, KERNEL):
        if not os.path.exists(path):
            print(f"missing {path}; run make all")
            return 2

    work = tempfile.mkdtemp(prefix="ferrum-drm-work-")
    transcript: list[bytes] = []
    failures: list[str] = []
    try:
        probe = build_probe(work)
        auth_probe = build_auth_probe(work)
        disk = make_disk(work, probe, auth_probe)
        failures += run_virtio(disk, transcript, args.keep)
        failures += run_fallback(disk, transcript)
        if args.keep:
            print(f"  kept work dir {work}")
    except subprocess.CalledProcessError as exc:
        failures.append(f"build/inject failed: {exc}")
    except Fail as exc:
        failures.append(str(exc))
    finally:
        with open(LOG, "wb") as fh:
            fh.write(b"\n--- step ---\n".join(transcript))
        if not args.keep:
            shutil.rmtree(work, ignore_errors=True)

    for t in transcript:
        sys.stdout.write(t.decode("utf-8", "replace"))
    print()
    print("DRM/KMS M1 test")
    if failures:
        for f in failures:
            print("  FAIL", f)
        print("  RESULT: FAIL")
        print(f"  log: {LOG}")
        return 1
    print("  PASS /dev/dri/card0 exists with virtio-gpu-pci (char 226:0)")
    print("  PASS DRM_IOCTL_VERSION / GET_CAP(DUMB_BUFFER) / unknown cap EINVAL")
    print("  PASS GET_CAP honest zero for vblank/atomic/modifier/timeline caps")
    print("  PASS GET_UNIQUE bounded copy and short-buffer length reporting")
    print("  PASS GET_MAGIC distinct per open; AUTH_MAGIC master-only and real")
    print("  PASS SET_MASTER exclusive; conflict EACCES; DROP_MASTER EINVAL")
    print("  PASS master released on close and on process death (fork child)")
    print("  PASS non-master DIRTYFB/SETCRTC/PAGE_FLIP EACCES while master held")
    print("  PASS render node master/auth/KMS/planes/properties EACCES")
    print("  PASS SET_CLIENT_CAP UNIVERSAL_PLANES; ATOMIC/STEREO/ASPECT EOPNOTSUPP")
    print("  PASS GETPLANERESOURCES/GETPLANE one XRGB8888 primary plane")
    print("  PASS GETPROPERTY/OBJ_GETPROPERTIES immutable plane type; no blobs")
    print("  PASS MODE_GETRESOURCES / GETCONNECTOR / GETCRTC / GETENCODER")
    print("  PASS CREATE_DUMB rejects flags/bpp/zero/oversized with EINVAL")
    print("  PASS MAP_DUMB offset, MAP_SHARED mmap, paint, SETCRTC + DIRTYFB")
    print("  PASS QMP screendump matches the four quadrants and centre marker")
    print("  PASS PAGE_FLIP flags=EVENT queues a readable flip-complete event; synchronous flip accepted")
    print("  PASS DESTROY_DUMB and second destroy ENOENT")
    print("  PASS no virtio-gpu: card0 ENOENT and VBE console still renders")
    print("  RESULT: PASS")
    print(f"  log: {LOG}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
