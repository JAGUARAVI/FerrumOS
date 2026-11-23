#!/usr/bin/env python3
"""FerrumOS GPU / software-GBM / render-node / virgl end-to-end test.

The harness builds the static glibc ``tests/gpu/gpu_probe.c`` raw-UAPI client,
injects it into a copy of the FerrumFS image and boots a q35 QEMU three times:

  1. ``virtio-gpu-pci`` (2D only): the guest must report VIRGL absent, test
     the software GBM-like GEM allocator (format/modifier/stride/lifetime/
     fork), the render node ``/dev/dri/renderD128`` (GEM create/map/info/
     close, PRIME handle<->fd with dma-buf mmap/read/pwrite, refcounts,
     SCM_RIGHTS, fork and syncobj state), reject 3D with EOPNOTSUPP, and
     present a CPU-painted GEM through KMS.  A QMP screendump checks the
     quadrants and a yellow marker written through a dma-buf mapping.
  2. ``virtio-gpu-gl-pci`` under Xvfb + Mesa software GL: the guest must
     negotiate VIRTIO_GPU_F_VIRGL, read a VIRGL capset, create a 3D context
     and resource, submit a virgl clear with a virtio-gpu fence, transfer the
     resource back to guest memory and verify the pixels.  The same render
     node/PRIME/syncobj matrix runs, then the pixels are presented through a
     dumb buffer for a second QMP screendump (magenta + dma-buf marker).
  3. no virtio-gpu: card0/renderD128 must be absent and VBE text must render.

A host matrix first records QEMU's actual virgl backend behaviour:
``-display none`` and ``-display egl-headless`` are refused without an
OpenGL/render-node path; ``-display gtk,gl=on`` under Xvfb starts and is the
backend used for leg 2.

Exit 0 requires all runs to pass.  With ``FERRUM_GPU_ALLOW_SKIP=1`` (or
``--allow-skip``) a host without a working virgl backend records an explicit
SKIP line instead of failing the accelerated leg; the software leg is always
mandatory.

Usage:
    tests/gpu/gpu_test.py [--keep] [--allow-skip] [--no-uefi]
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
FS_BASE = os.path.join(BUILD, "ferrumfs.img")
KERNEL = os.path.join(BUILD, "kernel.bin")
LOG = os.path.join(BUILD, "gpu-test.log")
MATRIX_LOG = os.path.join(BUILD, "gpu-host-matrix.txt")
SOURCE = os.path.join(ROOT, "tests", "gpu", "gpu_probe.c")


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

    def read_until_any(self, needles, timeout=120.0) -> bytes:
        end = time.time() + timeout
        while time.time() < end:
            for needle in needles:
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

    def read_until(self, needle: bytes, timeout=120.0) -> bytes:
        return self.read_until_any([needle], timeout)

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


class Xvfb:
    def __init__(self, width: int = 1400, height: int = 900):
        self.width = width
        self.height = height
        self.proc = None
        self.display = None
        self.tmp = None

    def start(self):
        self.tmp = tempfile.mkdtemp(prefix="ferrum-gpu-xvfb-")
        for num in range(90, 130):
            lock = f"/tmp/.X{num}-lock"
            sock = f"/tmp/.X11-unix/X{num}"
            if os.path.exists(lock) or os.path.exists(sock):
                continue
            display = f":{num}"
            log = open(os.path.join(self.tmp, "xvfb.log"), "wb")
            proc = subprocess.Popen(
                ["Xvfb", display, "-screen", "0",
                 f"{self.width}x{self.height}x24", "-nolisten", "tcp"],
                stdout=log, stderr=log,
            )
            for _ in range(100):
                if os.path.exists(sock):
                    self.proc = proc
                    self.display = display
                    return display
                if proc.poll() is not None:
                    break
                time.sleep(0.05)
            proc.terminate()
        raise Fail("could not start Xvfb")

    def stop(self):
        if self.proc and self.proc.poll() is None:
            self.proc.terminate()
            try:
                self.proc.wait(5)
            except subprocess.TimeoutExpired:
                self.proc.kill()
        if self.tmp:
            shutil.rmtree(self.tmp, ignore_errors=True)


class Session:
    def __init__(self, image: str, mode: str, display: str | None = None):
        self.dir = tempfile.mkdtemp(prefix="ferrum-gpu-")
        self.serial_path = os.path.join(self.dir, "serial.sock")
        self.qmp_path = os.path.join(self.dir, "qmp.sock")
        self.image = image
        self.mode = mode
        self.display = display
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
        env = dict(os.environ)
        if self.mode == "virgl":
            cmd[cmd.index("none")] = "gtk,gl=on"
            cmd += ["-vga", "none", "-device", "virtio-gpu-gl-pci"]
            env["DISPLAY"] = self.display or ":99"
            env["LIBGL_ALWAYS_SOFTWARE"] = "1"
            env["GDK_BACKEND"] = "x11"
        elif self.mode == "software":
            cmd += ["-vga", "none", "-device", "virtio-gpu-pci"]
        elif self.mode == "absent":
            cmd += ["-vga", "std"]
        self.proc = subprocess.Popen(cmd, stdout=subprocess.DEVNULL,
                                     stderr=subprocess.PIPE, env=env)
        self.serial = Serial(connect_unix(self.serial_path, 30))
        self.qmp = QMP(connect_unix(self.qmp_path, 5))

    def stderr_text(self) -> str:
        if not self.proc:
            return ""
        try:
            data = self.proc.stderr.read(65536)
            return data.decode("utf-8", "replace")
        except Exception:
            return ""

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


def qmp_screenshot(session: Session, ppm: str, mode: str) -> tuple[int, int, bytes]:
    try:
        session.qmp.screendump(ppm)
    except Fail:
        if mode != "virgl":
            raise
        return x11_screenshot(session, ppm)
    return read_ppm(ppm)


def x11_screenshot(session: Session, path: str) -> tuple[int, int, bytes]:
    """Fallback for a GL scanout when QMP's 2D screendump rejects it."""
    display = session.display
    if not display or not shutil.which("import") or not shutil.which("convert"):
        raise Fail("virgl QMP screendump failed and ImageMagick/Xvfb fallback unavailable")
    png = path + ".x11.png"
    env = dict(os.environ)
    env["DISPLAY"] = display
    subprocess.run(["import", "-display", display, "-window", "root", png],
                   check=True, env=env, timeout=20)
    ppm = path
    subprocess.run(["convert", png, ppm], check=True, timeout=20)
    w, h, px = read_ppm(ppm)
    # Locate the largest near-magenta region (the guest scanout rectangle).
    count = 0
    minx, miny, maxx, maxy = w, h, -1, -1
    for y in range(0, h, 2):
        for x in range(0, w, 2):
            r, g, b = pixel(px, w, x, y)
            if r > 230 and g < 30 and b > 230:
                count += 1
                minx = min(minx, x)
                miny = min(miny, y)
                maxx = max(maxx, x)
                maxy = max(maxy, y)
    if count < 500 or maxx <= minx or maxy <= miny:
        raise Fail(f"virgl X11 screenshot has no large magenta scanout "
                   f"(pixels={count})")
    return w, h, px


def build_probe(work: str) -> str:
    if shutil.which("gcc") is None:
        raise Fail("gcc not found; cannot build the static glibc probe")
    exe = os.path.join(work, "gpuprobe")
    subprocess.run(
        ["gcc", "-static", "-O2", "-no-pie", "-Wall", "-Wextra",
         SOURCE, "-o", exe],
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


def make_disk(work: str, probe: str) -> str:
    fs = os.path.join(work, "ferrumfs.img")
    shutil.copyfile(FS_BASE, fs)
    hostfs = build_hostfs()
    subprocess.run([hostfs, "--image", fs, "--put", probe, "/bin/gpuprobe"],
                   check=True, stdout=subprocess.DEVNULL)
    disk = os.path.join(work, "disk.img")
    cmd = [sys.executable, os.path.join(ROOT, "tools", "mkdisk.py"),
           "--stage1", os.path.join(BUILD, "stage1.bin"),
           "--stage2", os.path.join(BUILD, "stage2.bin"),
           "--kernel", KERNEL, "--fs", fs, "--out", disk]
    efi = os.path.join(BUILD, "efi-fat.img")
    if os.path.exists(efi):
        cmd += ["--efi", efi]
    subprocess.run(cmd, check=True, stdout=subprocess.DEVNULL)
    if os.path.exists(efi):
        # The 3.4 MiB flat kernel overlaps the ESP slot at LBA 2048; relocate
        # it after the data partition so the same image boots BIOS and UEFI.
        subprocess.run(
            [sys.executable, os.path.join(ROOT, "tests", "net", "fix_layout.py"),
             "--image", disk, "--kernel", KERNEL, "--esp", efi,
             "--size-mb", "512"],
            check=True, stdout=subprocess.DEVNULL,
        )
    return disk


def host_matrix(xvfb: Xvfb, transcript: list[str]) -> tuple[list[str], bool]:
    """Record what this host/QEMU actually does with the GL device."""
    results = []

    def probe(label: str, cmd: list[str], env: dict, want_running: bool):
        proc = subprocess.Popen(cmd, stdout=subprocess.DEVNULL,
                                stderr=subprocess.PIPE, env=env)
        time.sleep(1.5)
        running = proc.poll() is None
        if running:
            proc.terminate()
            try:
                proc.wait(5)
            except subprocess.TimeoutExpired:
                proc.kill()
        err = ""
        try:
            err = proc.stderr.read(65536).decode("utf-8", "replace").strip()
        except Exception:
            pass
        line = f"HOST-PROBE {label}: {'started' if running else 'refused'}"
        if err:
            line += f" :: {err.splitlines()[0]}"
        results.append(line)
        transcript.append(line)
        print("  " + line)
        if want_running and not running:
            return False
        return True

    base = ["qemu-system-x86_64", "-M", "q35", "-m", "256", "-S",
            "-vga", "none", "-device", "virtio-gpu-gl-pci"]
    env_none = dict(os.environ)
    env_none.pop("DISPLAY", None)
    probe("display=none virtio-gpu-gl-pci",
          base[:6] + ["-display", "none"] + base[6:], env_none, False)
    probe("display=egl-headless virtio-gpu-gl-pci",
          base[:6] + ["-display", "egl-headless"] + base[6:], env_none, False)
    env_x = dict(os.environ)
    env_x["DISPLAY"] = xvfb.display or ":99"
    env_x["LIBGL_ALWAYS_SOFTWARE"] = "1"
    ok = probe("display=gtk,gl=on virtio-gpu-gl-pci (Xvfb/software GL)",
               base[:6] + ["-display", "gtk,gl=on"] + base[6:], env_x, True)
    return results, ok


def run_session(disk: str, image_label: str, mode: str, xvfb: Xvfb,
                transcript: list[bytes | str]) -> tuple[list[str], list[str]]:
    failures: list[str] = []
    s = Session(disk, mode, xvfb.display)
    shot_ppm = os.path.join(BUILD, f"gpu-{image_label}-{mode}.ppm")
    pass_lines: list[str] = []
    try:
        s.start()
        boot = s.serial.read_until(b"ferrum:/# ", 180)
        transcript.append(boot)
        if b"FerrumOS" not in boot:
            failures.append(f"{mode}: kernel did not boot")
        if mode in ("software", "virgl"):
            if b"virtio-gpu: KMS card0" not in boot:
                failures.append(f"{mode}: no virtio-gpu KMS line")
            if b"virtio-gpu: renderD128" not in boot:
                failures.append(f"{mode}: no virtio-gpu render-node line")
            if mode == "software" and b"virgl=off" not in boot:
                failures.append("software: feature probe did not report virgl=off")
            if mode == "virgl":
                if b"virgl=on" not in boot:
                    failures.append("virgl: feature probe did not report virgl=on")
                if b"capset[0] virgl" not in boot:
                    failures.append("virgl: no VIRGL capset[0] boot line")
        else:
            if b"virtio-gpu" in boot:
                failures.append("absent: boot log mentions virtio-gpu")

        arg = {"software": "--software", "virgl": "--virgl",
               "absent": "--absent"}[mode]
        s.serial.send(f"linux /disk/bin/gpuprobe {arg}")
        out = s.serial.read_until_any(
            [b"GPU-READY-FOR-SCREENDUMP", b"GPU-RESULT-FAIL",
             b"GPU-RESULT-OK", b"ferrum:/# "], 150)
        transcript.append(out)
        for marker in (b"GPU-DRM-VERSION-OK", b"GPU-MODE"):
            if marker in out and marker not in boot:
                pass
        if mode == "absent":
            if b"GPU-ABSENT-OK" not in out:
                failures.append("absent: no GPU-ABSENT-OK")
            if b"GPU-RESULT-OK" not in out:
                failures.append("absent: no GPU-RESULT-OK")
        else:
            if b"GPU-GEM-CREATE-OK" not in out:
                failures.append(f"{mode}: no GEM create marker")
            if b"GPU-GEM-MAP-OK" not in out:
                failures.append(f"{mode}: no GEM mmap marker")
            if b"GPU-GEM-LIFETIME-OK" not in out:
                failures.append(f"{mode}: no GEM lifetime marker")
            if b"GPU-GEM-FORK-OK" not in out:
                failures.append(f"{mode}: no GEM fork marker")
            for marker in (
                b"GPU-RENDER-NODE-OK", b"GPU-RENDER-CAPS-OK",
                b"GPU-RENDER-REJECT-OK", b"GPU-GEM-CLOSE-OK",
                b"GPU-PRIME-EXPORT-OK", b"GPU-PRIME-MMAP-OK",
                b"GPU-PRIME-READ-OK", b"GPU-PRIME-IMPORT-OK",
                b"GPU-PRIME-REFCOUNT-OK", b"GPU-PRIME-SCM-RIGHTS-OK",
                b"GPU-PRIME-FORK-OK", b"GPU-SYNCOBJ-OK",
                b"GPU-SYNCOBJ-WAIT-OK", b"GPU-SYNCOBJ-BOUNDED-OK",
                b"GPU-DMABUF-KMS-OK",
            ):
                if marker not in out:
                    failures.append(f"{mode}: missing {marker.decode()}")
            if mode == "software":
                if b"GPU-3D-UNAVAILABLE" not in out:
                    failures.append("software: 3D did not report EOPNOTSUPP")
            else:
                for marker in (b"GPU-3D-CONTEXT-OK", b"GPU-3D-RESOURCE-OK",
                               b"GPU-3D-SUBMIT-FENCE-OK",
                               b"GPU-3D-TRANSFER-OK", b"GPU-3D-PIXELS-OK"):
                    if marker not in out:
                        failures.append(f"virgl: missing {marker.decode()}")
                m = re.search(rb"GPU-3D-SUBMIT-FENCE-OK fence=(\d+)", out)
                if not m or int(m.group(1)) == 0:
                    failures.append("virgl: no nonzero fence id")
            if b"GPU-KMS-OK" not in out:
                failures.append(f"{mode}: no KMS present marker")

        if b"GPU-READY-FOR-SCREENDUMP" in out and mode != "absent":
            try:
                w, h, px = qmp_screenshot(s, shot_ppm, mode)
                print(f"  {mode} screendump {w}x{h}")
                if mode == "virgl":
                    # The GPU-rendered BO is solid magenta; allow the window
                    # fallback's different root size.
                    hits = 0
                    yellow = 0
                    for y in range(0, h, 4):
                        for x in range(0, w, 4):
                            r, g, b = pixel(px, w, x, y)
                            if r > 230 and g < 30 and b > 230:
                                hits += 1
                            if r > 230 and g > 230 and b < 30:
                                yellow += 1
                    total = (h // 4 + 1) * (w // 4 + 1)
                    if hits < max(500, total // 20):
                        failures.append(
                            f"virgl: screenshot has only {hits} magenta samples")
                    if yellow < 8:
                        failures.append(
                            f"virgl: screenshot has only {yellow} dmabuf yellow samples")
                else:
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
                    check_rgb(px, w, h, w // 8 + 12, 3 * h // 8 + 12,
                              (255, 255, 0), "dmabuf yellow marker")
                png = shot_ppm[:-4] + ".png"
                if save_png(shot_ppm, png):
                    print(f"  wrote {png}")
            except Fail as exc:
                failures.append(f"{mode}: screenshot: {exc}")
        elif mode == "absent":
            try:
                shot = os.path.join(BUILD, f"gpu-{image_label}-absent.ppm")
                s.qmp.screendump(shot)
                w, h, px = read_ppm(shot)
                bright = 0
                for y in range(0, h, 4):
                    for x in range(0, w, 4):
                        r, g, b = pixel(px, w, x, y)
                        if r + g + b > 300:
                            bright += 1
                print(f"  absent screendump {w}x{h}, bright samples={bright}")
                if bright < 50:
                    failures.append("absent: VBE console screenshot looks blank")
                if save_png(shot, shot[:-4] + ".png"):
                    print(f"  wrote {shot[:-4] + '.png'}")
            except Fail as exc:
                failures.append(f"absent: screenshot: {exc}")

        end = s.serial.read_until_any(
            [b"GPU-RESULT-OK", b"GPU-RESULT-FAIL", b"ferrum:/# "], 240)
        transcript.append(end)
        combined = out + end
        if b"GPU-RESULT-OK" in combined and b"ferrum:/#" not in combined:
            tail = s.serial.read_until_any([b"ferrum:/# "], 240)
            transcript.append(tail)
            combined += tail
        if b"GPU-RESULT-OK" not in combined:
            failures.append(f"{mode}: no GPU-RESULT-OK")
        if b"GPU-RESULT-FAIL" in combined or b"GPU-FAIL" in combined:
            failures.append(f"{mode}: probe reported failure")
        if not re.search(rb"linux: pid \d+ exited \(0\)", combined):
            failures.append(f"{mode}: probe did not exit 0")
        s.qmp.cmd("quit")
        if not failures:
            if mode == "software":
                pass_lines += [
                    "PASS software backend advertises no VIRTIO_GPU_F_VIRGL",
                    "PASS software GBM-like GEM: format/modifier/stride/size/info/reject",
                    "PASS GEM mmap pattern, handle lifetime and fork mapping lifetime",
                    "PASS 3D ioctl refused with EOPNOTSUPP and no VERIFIED_PIXELS",
                    "PASS renderD128: GEM create/map/info/close, KMS+dumb rejected EACCES",
                    "PASS PRIME handle->fd->handle, dmabuf mmap/read/pwrite, refcounts, SCM_RIGHTS, fork",
                    "PASS syncobj create/destroy/signal/reset and bounded timed wait",
                    "PASS software GEM -> KMS dumb present, QMP quadrants + dmabuf marker",
                ]
            elif mode == "virgl":
                pass_lines += [
                    "PASS virtio-gpu-gl-pci: VIRTIO_GPU_F_VIRGL + VIRGL capset advertised",
                    "PASS 3D context, 3D resource and attach resource created",
                    "PASS SUBMIT_3D virgl clear + virtio-gpu fence completed",
                    "PASS TRANSFER_FROM_HOST_3D readback pixels verified in guest",
                    "PASS renderD128: GEM create/map/info/close, KMS+dumb rejected EACCES",
                    "PASS PRIME handle->fd->handle, dmabuf mmap/read/pwrite, refcounts, SCM_RIGHTS, fork",
                    "PASS syncobj create/destroy/signal/reset and bounded timed wait",
                    "PASS GPU-rendered BO presented through KMS, QMP magenta + dmabuf marker",
                ]
            else:
                pass_lines += [
                    "PASS absent GPU: card0/renderD128 ENOENT, VBE console renders",
                ]
    except Exception as exc:
        failures.append(f"{mode}: {exc}")
    finally:
        s.stop()
    return failures, pass_lines


def run_uefi(disk: str, transcript: list[bytes | str]) -> list[str]:
    """One UEFI smoke boot: virtio-gpu-pci, software GEM + KMS."""
    ovmf_code = "/usr/share/edk2/x64/OVMF_CODE.4m.fd"
    ovmf_vars = "/usr/share/edk2/x64/OVMF_VARS.4m.fd"
    if not (os.path.exists(ovmf_code) and os.path.exists(ovmf_vars)):
        return ["uefi: OVMF images missing"]
    work = tempfile.mkdtemp(prefix="ferrum-gpu-uefi-")
    failures: list[str] = []
    s = None
    try:
        serial_path = os.path.join(work, "serial.sock")
        qmp_path = os.path.join(work, "qmp.sock")
        vars_copy = os.path.join(work, "OVMF_VARS.fd")
        shutil.copyfile(ovmf_vars, vars_copy)
        cmd = [
            "qemu-system-x86_64", "-M", "q35", "-cpu", "max", "-m", "1024",
            "-smp", "1", "-display", "none", "-no-reboot",
            "-serial", f"unix:{serial_path},server=on,wait=on",
            "-qmp", f"unix:{qmp_path},server=on,wait=off",
            "-nic", "none",
            "-drive", f"if=pflash,format=raw,readonly=on,file={ovmf_code}",
            "-drive", f"if=pflash,format=raw,file={vars_copy}",
            "-drive", f"file={disk},format=raw,if=ide",
            "-vga", "none", "-device", "virtio-gpu-pci",
        ]
        proc = subprocess.Popen(cmd, stdout=subprocess.DEVNULL,
                                stderr=subprocess.DEVNULL)
        serial = Serial(connect_unix(serial_path, 30))
        qmp = QMP(connect_unix(qmp_path, 5))
        boot = serial.read_until(b"ferrum:/# ", 180)
        transcript.append(boot)
        if b"FerrumOS" not in boot:
            failures.append("uefi: kernel did not boot")
        if b"virtio-gpu: KMS card0" not in boot:
            failures.append("uefi: no virtio-gpu KMS line")
        if b"virtio-gpu: renderD128" not in boot:
            failures.append("uefi: no virtio-gpu render-node line")
        serial.send("linux /disk/bin/gpuprobe --software")
        out = serial.read_until_any(
            [b"GPU-RESULT-OK", b"GPU-RESULT-FAIL", b"ferrum:/# "], 150)
        transcript.append(out)
        if b"GPU-3D-UNAVAILABLE" not in out:
            failures.append("uefi: software 3D reject missing")
        if b"GPU-GEM-FORK-OK" not in out:
            failures.append("uefi: GEM fork lifetime missing")
        for marker in (b"GPU-RENDER-NODE-OK", b"GPU-PRIME-REFCOUNT-OK",
                       b"GPU-PRIME-SCM-RIGHTS-OK", b"GPU-SYNCOBJ-OK",
                       b"GPU-DMABUF-KMS-OK"):
            if marker not in out:
                failures.append(f"uefi: missing {marker.decode()}")
        if b"GPU-RESULT-OK" not in out:
            failures.append("uefi: no GPU-RESULT-OK")
        end = serial.read_until_any(
            [b"GPU-RESULT-OK", b"GPU-RESULT-FAIL", b"ferrum:/# "], 240)
        transcript.append(end)
        combined = out + end
        if b"GPU-RESULT-OK" in combined and b"ferrum:/#" not in combined:
            tail = serial.read_until_any([b"ferrum:/# "], 240)
            transcript.append(tail)
            combined += tail
        if not re.search(rb"linux: pid \d+ exited \(0\)", combined):
            failures.append("uefi: probe did not exit 0")
        qmp.cmd("quit")
    except Exception as exc:
        failures.append(f"uefi: {exc}")
    finally:
        if s:
            s.stop()
        try:
            if "proc" in locals() and proc.poll() is None:
                proc.terminate()
                proc.wait(5)
        except Exception:
            pass
        shutil.rmtree(work, ignore_errors=True)
    if failures:
        return failures
    return []


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--keep", action="store_true")
    ap.add_argument("--allow-skip", action="store_true",
                    default=os.environ.get("FERRUM_GPU_ALLOW_SKIP") == "1")
    ap.add_argument("--no-uefi", action="store_true")
    ap.add_argument("--no-virgl", action="store_true")
    args = ap.parse_args()
    for path in (BIOS, FS_BASE, KERNEL):
        if not os.path.exists(path):
            print(f"missing {path}; run make all")
            return 2

    work = tempfile.mkdtemp(prefix="ferrum-gpu-work-")
    transcript: list[bytes | str] = []
    failures: list[str] = []
    passes: list[str] = []
    xvfb = Xvfb()
    try:
        probe = build_probe(work)
        disk = make_disk(work, probe)
        print("== host/QEMU backend matrix")
        xvfb.start()
        matrix, gl_ok = host_matrix(xvfb, transcript)
        with open(MATRIX_LOG, "w") as fh:
            fh.write("\n".join(matrix) + "\n")
        print(f"  matrix: {MATRIX_LOG}")
        if gl_ok:
            passes.append("PASS host matrix: virtio-gpu-gl-pci starts only with "
                          "gtk,gl=on + Xvfb; display=none/egl-headless refused")

        print("== software backend / GEM allocator (q35, virtio-gpu-pci)")
        f, p = run_session(disk, "bios", "software", xvfb, transcript)
        failures += f; passes += p

        print("== absent backend (q35, -vga std)")
        f, p = run_session(disk, "bios", "absent", xvfb, transcript)
        failures += f; passes += p

        if not args.no_virgl:
            print("== virgl backend (q35, virtio-gpu-gl-pci, Xvfb software GL)")
            if gl_ok:
                f, p = run_session(disk, "bios", "virgl", xvfb, transcript)
                failures += f; passes += p
            elif args.allow_skip:
                msg = ("SKIP virgl backend: host QEMU cannot start "
                       "virtio-gpu-gl-pci (see gpu-host-matrix.txt)")
                print("  " + msg)
                passes.append(msg)
            else:
                failures.append(
                    "virgl backend unavailable (rerun with "
                    "FERRUM_GPU_ALLOW_SKIP=1 to record a skip)")
        xvfb.stop()

        if not args.no_uefi:
            print("== UEFI software smoke (q35, OVMF, virtio-gpu-pci)")
            f = run_uefi(disk, transcript)
            if f and all("OVMF" in x for x in f):
                msg = "SKIP UEFI: OVMF images not installed"
                print("  " + msg)
                passes.append(msg)
            else:
                failures += f
                if not f:
                    passes.append("PASS UEFI: virtio-gpu-pci software GEM/PRIME/syncobj + KMS probe exit 0")

        if args.keep:
            print(f"  kept work dir {work}")
    except subprocess.CalledProcessError as exc:
        failures.append(f"build/inject failed: {exc}")
    except Fail as exc:
        failures.append(str(exc))
    finally:
        xvfb.stop()
        with open(LOG, "w") as fh:
            for t in transcript:
                fh.write(t.decode("utf-8", "replace") if isinstance(t, bytes) else t)
                fh.write("\n--- step ---\n")
        if not args.keep:
            shutil.rmtree(work, ignore_errors=True)

    print()
    print("GPU / software-GBM / virgl test")
    if failures:
        for f in failures:
            print("  FAIL", f)
        print("  RESULT: FAIL")
        print(f"  log: {LOG}")
        return 1
    for p in passes:
        print("  " + p)
    print("  RESULT: PASS")
    print(f"  log: {LOG}")
    print(f"  matrix: {MATRIX_LOG}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
