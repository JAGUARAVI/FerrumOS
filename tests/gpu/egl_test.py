#!/usr/bin/env python3
"""FerrumOS GPU/EGL gate: render node + GBM + Mesa softpipe EGL/GLES2.

This is the `make test-egl` harness.  It builds two Linux-ABI dynamic
clients against a minimal, LLVM-disabled Mesa 25.2.8 (softpipe) built for the
FerrumOS guest prefix `/disk`:

  * ``egl_probe`` -- DRM render-node identity (VERSION/GET_CAP/
    VIRTGPU_GETPARAM/VIRTGPU_GET_CAPS), Ferrum GEM + PRIME round trip, GBM
    linear BO + PRIME export, an EGL surfaceless/GLES2 shader render with a
    known quadrant pattern, and a KMS dumb-buffer presentation for QMP.
  * ``egl-wl-client`` -- the same EGL render read back into a wl_shm memfd
    and committed to the in-tree Wayland compositor, proving on-screen
    presentation through the compositor (the compositor has no dmabuf
    import, so this is explicitly the EGL-readback + shm path).

The harness stages a 256 MiB FFS2 data disk over virtio-blk (DMA) and boots
a kernel-only IDE image, because loading Mesa over QEMU's IDE PIO is far too
slow under TCG.  It captures the serial transcript, PPMs and QMP PNGs, and
fails on a missing marker or a wrong pixel.

This proves a *software* EGL/GLES stack through the FerrumOS Linux ABI.  It
does not claim virgl 3D, hardware GPU acceleration, GBM window-system
integration, dmabuf Wayland presentation or a Vulkan runtime.
"""
from __future__ import annotations

import argparse
import json
import os
import re
import select
import shutil
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
BUILD = os.path.join(ROOT, "build")
MESA = os.environ.get("FERRUM_MESA_BUILD", os.path.join(BUILD, "mesa-host"))
MESA_SRC = os.environ.get("FERRUM_MESA_SRC", os.path.join(BUILD, "mesa-25.2.8"))
STAGE_MESA = os.path.join(ROOT, "tests", "gpu", "stage_mesa.py")
KERNEL = os.path.join(BUILD, "kernel.bin")
STAGE1 = os.path.join(BUILD, "stage1.bin")
STAGE2 = os.path.join(BUILD, "stage2.bin")
PROBE_SRC = os.path.join(ROOT, "tests", "gpu", "egl_probe.c")
WL_SRC = os.path.join(ROOT, "tests", "gpu", "egl_wl_client.c")
WL_XDG = os.path.join(ROOT, "tests", "wayland", "libwayland")
FFS2_MKFS = os.path.join(ROOT, "ffs2", "target", "release", "ffs2-mkfs")
FFS2_WRITE = os.path.join(ROOT, "ffs2", "target", "release", "ffs2-write")
MKDISK = os.path.join(ROOT, "tools", "mkdisk.py")
COMPOSITOR = os.path.join(BUILD, "diskbin", "wayland")
PROBE = os.path.join(BUILD, "diskbin", "egl_probe")
WL_CLIENT = os.path.join(BUILD, "diskbin", "egl-wl-client")
FFS2_IMG = os.path.join(BUILD, "egl-ffs2.img")
DATA_DISK = os.path.join(BUILD, "egl-disk.img")
BOOT_DISK = os.path.join(BUILD, "egl-boot.img")
LOG = os.path.join(BUILD, "egl-test.log")
QMP_PPM = os.path.join(BUILD, "egl-qmp.ppm")
WL_PPM = os.path.join(BUILD, "egl-wl.ppm")

ANSI = re.compile(rb"\x1b\[[0-?]*[ -/]*[@-~]")
PROMPT = b"ferrum:/# "


class Fail(Exception):
    pass


def fail(msg: str) -> "NoReturn":
    raise Fail(msg)


def run(cmd, **kw):
    return subprocess.run(cmd, capture_output=True, text=True, **kw)


def need(path: str, what: str) -> str:
    if not os.path.exists(path):
        fail(f"missing {what}: {path}")
    return path


# ---- staging ---------------------------------------------------------------

def mesa_lib_dirs() -> list[str]:
    return [
        os.path.join(MESA, "src", "egl"),
        os.path.join(MESA, "src", "gles"),
        os.path.join(MESA, "src", "gbm"),
        os.path.join(MESA, "src", "gallium", "targets", "dri"),
        os.path.join(MESA, "src", "gallium", "targets", "dril"),
        "/usr/lib/x86_64-linux-gnu",
        "/lib/x86_64-linux-gnu",
    ]


def find_one(patterns: list[str], what: str) -> str:
    import glob
    for pat in patterns:
        hits = sorted(glob.glob(os.path.join(MESA, pat)))
        if hits:
            return hits[0]
    fail(f"missing Mesa {what} under {MESA}; run tools/build-mesa-soft.sh")
    raise AssertionError


def build_clients() -> None:
    os.makedirs(os.path.dirname(PROBE), exist_ok=True)
    libdirs = mesa_lib_dirs()
    inc = ["-I" + os.path.join(WL_XDG), "-I/usr/include/libdrm"]
    ld = []
    for d in libdirs:
        ld += ["-L" + d, "-Wl,-rpath-link," + d]
    cmd = ["gcc", "-O2", "-Wall", "-Wextra", "-o", PROBE, PROBE_SRC,
           "-I/usr/include/libdrm"] + ld + [
        "-lEGL", "-lGLESv2", "-lgbm", "-ldrm", "-lm", "-lpthread",
    ]
    r = run(cmd)
    if r.returncode != 0:
        fail("egl_probe build failed:\n" + r.stderr[-4000:])
    cmd = ["gcc", "-O2", "-Wall", "-Wextra", "-o", WL_CLIENT, WL_SRC,
           os.path.join(WL_XDG, "xdg-shell-protocol.c")] + inc + ld + [
        "-lEGL", "-lGLESv2", "-lwayland-client", "-lm", "-lpthread",
    ]
    r = run(cmd)
    if r.returncode != 0:
        fail("egl-wl-client build failed:\n" + r.stderr[-4000:])


def ldd_closure(path: str, extra_libdirs: list[str]) -> list[tuple[str, str]]:
    env = dict(os.environ)
    env["LD_LIBRARY_PATH"] = ":".join(extra_libdirs + [env.get("LD_LIBRARY_PATH", "")])
    out = subprocess.run(["ldd", path], capture_output=True, text=True, env=env).stdout
    deps: list[tuple[str, str]] = []
    for line in out.splitlines():
        line = line.strip()
        if "=>" in line:
            name, rest = line.split("=>", 1)
            name = name.strip()
            src = rest.strip().split(" (", 1)[0].strip()
            if name == "linux-vdso.so.1" or not src or "not found" in rest:
                continue
            deps.append((name, src))
        elif line.startswith("/") and "ld-linux" in line:
            src = line.split(" (", 1)[0].strip()
            deps.append(("ld-linux-x86-64.so.2", src))
    return deps


def stage_tree() -> list[tuple[str, str, int]]:
    """[(guest-relative path, host path, mode)] for the guest FFS2 image."""
    libdirs = mesa_lib_dirs()
    libegl = find_one(["src/egl/libEGL.so.1*", "src/egl/libEGL.so.1"], "libEGL")
    libgles = find_one(["src/gles/libGLESv2.so.2*", "src/gles/libGLESv2.so.2"], "libGLESv2")
    libgbm = find_one(["src/gbm/libgbm.so.1*", "src/gbm/libgbm.so.1"], "libgbm")
    libgallium = find_one(["src/gallium/targets/dri/libgallium-*.so", "src/gallium/targets/dri/libgallium.so"], "libgallium")
    swrast = find_one(["src/gallium/targets/dri/swrast_dri.so"], "swrast_dri")
    kms = find_one(["src/gallium/targets/dri/kms_swrast_dri.so"], "kms_swrast_dri")
    gbm_backend = find_one(["src/gbm/backends/dri/dri_gbm.so"], "dri_gbm")
    need(PROBE, "egl_probe")
    need(WL_CLIENT, "egl-wl-client")
    need(COMPOSITOR, "wayland compositor")

    files: dict[str, tuple[str, int]] = {}

    def add(guest: str, host: str, mode: int = 0o644):
        files[guest] = (os.path.realpath(host), mode)

    add("/bin/egl_probe", PROBE, 0o755)
    add("/bin/egl-wl-client", WL_CLIENT, 0o755)
    add("/bin/wayland", COMPOSITOR, 0o755)
    add("/lib/libEGL.so.1", libegl, 0o755)
    add("/lib/libGLESv2.so.2", libgles, 0o755)
    add("/lib/libgbm.so.1", libgbm, 0o755)
    # glvnd builds split the Mesa vendor library out; the in-tree minimal
    # build with -Dglvnd=false does not have it.
    vendor_lib = os.path.join(MESA, "src", "egl", "libEGL_mesa.so.0")
    vendor_json = os.path.join(MESA, "share", "glvnd", "egl_vendor.d", "50_mesa.json")
    if os.path.exists(vendor_lib):
        add("/lib/libEGL_mesa.so.0", vendor_lib, 0o755)
    if os.path.exists(vendor_json):
        add("/share/glvnd/egl_vendor.d/50_mesa.json", vendor_json, 0o644)
    add("/lib/" + os.path.basename(os.path.realpath(libgallium)), libgallium, 0o755)
    add("/lib/dri/swrast_dri.so", swrast, 0o755)
    add("/lib/dri/kms_swrast_dri.so", kms, 0o755)
    add("/lib/gbm/dri_gbm.so", gbm_backend, 0o755)

    closure_paths = [PROBE, WL_CLIENT, libegl, libgles, libgbm, libgallium, swrast,
                     gbm_backend]
    if os.path.exists(vendor_lib):
        closure_paths.append(vendor_lib)
    for path in closure_paths:
        for name, src in ldd_closure(path, libdirs):
            if name == "ld-linux-x86-64.so.2":
                add("/lib64/ld-linux-x86-64.so.2", src, 0o755)
            else:
                add("/lib/" + name, src, 0o755)
    return [(g, h, m) for g, (h, m) in sorted(files.items())]


def build_ffs2(files: list[tuple[str, str, int]], force: bool) -> None:
    for tool in (FFS2_MKFS, FFS2_WRITE):
        if not os.path.exists(tool):
            r = subprocess.run(["cargo", "build", "--release"], cwd=os.path.join(ROOT, "ffs2"),
                               capture_output=True, text=True)
            if r.returncode != 0:
                fail("ffs2 host tools build failed:\n" + r.stdout + r.stderr)
    if force:
        for p in (FFS2_IMG, DATA_DISK, BOOT_DISK):
            try:
                os.unlink(p)
            except FileNotFoundError:
                pass
    newest = max(os.path.getmtime(h) for _g, h, _m in files)
    if os.path.exists(FFS2_IMG) and os.path.getmtime(FFS2_IMG) >= newest:
        return
    try:
        os.unlink(FFS2_IMG)
    except FileNotFoundError:
        pass
    r = run([FFS2_MKFS, "--size-mb", "256", "--label", "EGLTEST", "--out", FFS2_IMG])
    if r.returncode != 0:
        fail("ffs2-mkfs failed:\n" + r.stdout + r.stderr)
    script = os.path.join(BUILD, "egl-inject.script")
    dirs = set()
    for guest, _host, _mode in files:
        parts = guest.strip("/").split("/")[:-1]
        for i in range(1, len(parts) + 1):
            dirs.add("/".join(parts[:i]))
    with open(script, "w", encoding="utf-8") as f:
        for d in sorted(dirs, key=lambda x: (x.count("/"), x)):
            f.write(f"mkdir /{d}\n")
        for guest, host, mode in files:
            f.write(f"create {guest} {mode:o}\n")
            f.write(f"writefile {guest} 0 {host}\n")
        f.write("statfs\nverify\n")
    r = run([FFS2_WRITE, "--image", FFS2_IMG, "--script", script, "--batch", "32",
             "--quiet"])
    if r.returncode != 0:
        fail("ffs2-write injection failed:\n" + r.stdout + r.stderr)


def build_disks() -> None:
    for p, what in ((KERNEL, "kernel"), (STAGE1, "stage1"), (STAGE2, "stage2")):
        need(p, what)
    newest = max(os.path.getmtime(p) for p in (KERNEL, STAGE1, STAGE2))
    if not (os.path.exists(BOOT_DISK) and os.path.getmtime(BOOT_DISK) >= newest):
        r = run([sys.executable, MKDISK, "--stage1", STAGE1, "--stage2", STAGE2,
                 "--kernel", KERNEL, "--out", BOOT_DISK, "--size-mb", "64"])
        if r.returncode != 0:
            fail("mkdisk boot failed:\n" + r.stdout + r.stderr)
    if not (os.path.exists(DATA_DISK) and os.path.getmtime(DATA_DISK) >=
            max(newest, os.path.getmtime(FFS2_IMG))):
        r = run([sys.executable, MKDISK, "--stage1", STAGE1, "--stage2", STAGE2,
                 "--kernel", KERNEL, "--fs", FFS2_IMG, "--out", DATA_DISK,
                 "--size-mb", "384"])
        if r.returncode != 0:
            fail("mkdisk data failed:\n" + r.stdout + r.stderr)


# ---- QEMU / serial / QMP ---------------------------------------------------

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
        self.all = bytearray()
        self.lock = threading.Lock()
        self.closed = False
        self.log = open(os.path.join(BUILD, "egl-serial.log"), "wb", 0)
        self.reader = threading.Thread(target=self._drain, daemon=True)
        self.reader.start()

    def _drain(self):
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
            self.log.write(chunk)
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

    def close(self):
        self.closed = True
        try:
            self.log.close()
        except OSError:
            pass

    def read_until_any(self, needles, timeout=120.0) -> bytes:
        end = time.time() + timeout
        while time.time() < end:
            with self.lock:
                for needle in needles:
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

    def send(self, text: str):
        # Echo-synchronised byte-at-a-time write: TCG serial drops bursts when
        # the host is loaded.
        for ch in (text + "\n").encode():
            start = len(self.all)
            self.sock.sendall(bytes([ch]))
            want = b"\n" if ch == 0x0A else bytes([ch])
            deadline = time.time() + 120.0
            seen = False
            while time.time() < deadline:
                with self.lock:
                    if want in bytes(self.all[start:]):
                        seen = True
                        break
                time.sleep(0.01)
            if not seen:
                raise Fail(f"serial echo timeout after {text!r} (byte {ch:#x})")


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
    def __init__(self, keep=False):
        self.dir = tempfile.mkdtemp(prefix="ferrum-egl-")
        self.keep = keep
        self.serial_path = os.path.join(self.dir, "serial.sock")
        self.qmp_path = os.path.join(self.dir, "qmp.sock")
        self.proc = None
        self.serial = None
        self.qmp = None

    def start(self):
        qemu = os.path.join(ROOT, "tools", "qemu-slots", "qemu-system-x86_64")
        if not os.access(qemu, os.X_OK):
            qemu = "qemu-system-x86_64"
        cmd = [
            qemu, "-M", "q35", "-cpu", "Haswell", "-m", "1536", "-smp", "1",
            "-display", "none", "-no-reboot", "-nic", "none", "-vga", "none",
            "-device", "virtio-gpu-pci", "-device", "virtio-tablet-pci",
            "-drive", f"file={BOOT_DISK},format=raw,if=ide",
            "-drive", f"file={DATA_DISK},format=raw,if=virtio",
            "-serial", f"unix:{self.serial_path},server=on,wait=on",
            "-qmp", f"unix:{self.qmp_path},server=on,wait=off",
        ]
        self.proc = subprocess.Popen(cmd, stdout=subprocess.DEVNULL,
                                     stderr=subprocess.DEVNULL)
        self.serial = Serial(connect_unix(self.serial_path, 300))
        self.qmp = QMP(connect_unix(self.qmp_path, 300))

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
        if self.keep:
            print(f"  kept session dir {self.dir}")
        else:
            shutil.rmtree(self.dir, ignore_errors=True)


# ---- pixels ----------------------------------------------------------------

def read_ppm(path: str):
    data = open(path, "rb").read()
    if not data.startswith(b"P6"):
        fail(f"{path}: not a P6 PPM")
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
        fail(f"{path}: unsupported maxval {mx}")
    px = data[pos:pos + w * h * 3]
    if len(px) != w * h * 3:
        fail(f"{path}: truncated pixel data")
    return w, h, px


def pixel(px, w, x, y):
    o = (y * w + x) * 3
    return px[o], px[o + 1], px[o + 2]


def check_rgb(px, w, h, x, y, want, tag):
    if not (0 <= x < w and 0 <= y < h):
        fail(f"{tag}: pixel ({x},{y}) outside {w}x{h}")
    got = pixel(px, w, x, y)
    if got != want:
        fail(f"{tag}: pixel ({x},{y}) = {got}, want {want}")
    print(f"  PASS {tag} ({x},{y}) = {got}")


def save_png(ppm: str, png: str) -> bool:
    try:
        from PIL import Image
    except ImportError:
        return False
    img = Image.open(ppm)
    img.save(png)
    return True


# ---- run -------------------------------------------------------------------

def run_gate(keep: bool) -> None:
    if not os.path.isdir(MESA):
        if os.environ.get("FERRUM_MESA_BUILD"):
            fail(f"FERRUM_MESA_BUILD={MESA} does not exist")
        r = run([sys.executable, STAGE_MESA])
        if r.returncode != 0:
            fail("Mesa staging failed:\n" + r.stdout + r.stderr)
        print("  " + r.stdout.strip())
    build_clients()
    files = stage_tree()
    build_ffs2(files, force=os.environ.get("FERRUM_EGL_FORCE_IMAGE") == "1")
    build_disks()
    s = None
    transcript: list[bytes] = []
    try:
        s = Session(keep=keep)
        s.start()
        boot = s.serial.read_until(PROMPT, 300)
        transcript.append(boot)
        if b"FerrumOS" not in boot:
            fail("kernel did not boot; tail:\n" + ANSI.sub(b"", boot).decode("utf-8", "replace")[-3000:])
        if b"FerrumFS2 mounted at /disk" not in boot and b"persistent FFS2 attached at /disk" not in boot:
            fail("FFS2 data disk was not mounted at /disk:\n" +
                 ANSI.sub(b"", boot).decode("utf-8", "replace")[-2000:])
        print("  booted, /disk mounted over virtio-blk")

        s.serial.send("linux-dyn /disk/bin/egl_probe")
        out = s.serial.read_until_any(
            [b"EGL-PROBE-PASS", b"EGL-PROBE-FAIL", PROMPT], 900)
        if b"EGL-PROBE-PASS" not in out and b"EGL-PROBE-FAIL" not in out:
            fail("egl_probe produced no result marker; tail:\n" +
                 ANSI.sub(b"", out).decode("utf-8", "replace")[-4000:])
        if PROMPT not in out:
            out += s.serial.read_until(PROMPT, 30)
        transcript.append(out)
        clean = ANSI.sub(b"", out).decode("utf-8", "replace")
        checks = [
            ("render-node", "EGL-PROBE-DRM name=virtio_gpu" in clean or "EGL-PROBE-DRM" in clean),
            ("virtgpu-getparam", "EGL-PROBE-VIRTGPU-3D-FEATURES" in clean),
            ("egl-init", "EGL-PROBE-EGL version=1.5" in clean or "EGL-PROBE-EGL version=1.4" in clean),
            ("softpipe", "renderer=softpipe" in clean),
            ("gles2", "OpenGL ES" in clean),
            ("pixel-TL", "EGL-PROBE-SURFACELESS-PIXEL x=20 y=20" in clean and " OK" in clean),
            ("pixel-BR", "EGL-PROBE-SURFACELESS-PIXEL x=300 y=220" in clean),
            ("gbm-bo", "EGL-PROBE-GBM-BO map=OK" in clean),
            ("kms-present", "EGL-PROBE-KMS-PRESENT" in clean),
            ("pass", "EGL-PROBE-PASS" in clean),
        ]
        missing = [name for name, ok in checks if not ok]
        if missing:
            fail("missing markers: " + ", ".join(missing) + "\n--- guest tail ---\n" +
                 clean[-6000:])
        print("  PASS EGL/GLES2 offscreen render and GBM/KMS markers")
        m = re.search(r"EGL-PROBE-KMS-PRESENT w=(\d+) h=(\d+) x=(-?\d+) y=(-?\d+)", clean)
        if not m:
            fail("no KMS presentation geometry")
        sw, sh, sx, sy = map(int, m.groups())
        time.sleep(0.5)
        s.qmp.screendump(QMP_PPM)
        w, h, px = read_ppm(QMP_PPM)
        print(f"  QMP screendump {w}x{h}, KMS surface {sw}x{sh} at {sx},{sy}")
        if (w, h) != (sw, sh):
            fail(f"QMP {w}x{h} != KMS mode {sw}x{sh}")
        # EGL readback row 0 is the GL bottom row; kms_present flips it, so
        # the screen top-left is the shader's top-left (blue).
        check_rgb(px, w, h, sx + 20, sy + 20, (0, 0, 255), "KMS TL blue")
        check_rgb(px, w, h, sx + 300, sy + 20, (255, 255, 255), "KMS TR white")
        check_rgb(px, w, h, sx + 20, sy + 220, (255, 0, 0), "KMS BL red")
        check_rgb(px, w, h, sx + 300, sy + 220, (0, 255, 0), "KMS BR green")
        check_rgb(px, w, h, sx + 160, sy + 120, (255, 0, 255), "KMS centre magenta")
        if save_png(QMP_PPM, QMP_PPM[:-4] + ".png"):
            print(f"  wrote {QMP_PPM[:-4]}.png")

        # Wayland presentation through the in-tree compositor.
        s.serial.send("linux-spawn /disk/bin/wayland --socket /run/wayland-0")
        ready = s.serial.read_until(b"WAYLAND-READY", 120)
        transcript.append(ready)
        if b"WAYLAND-READY" not in ready or b"WAYLAND-DRM card0" not in ready:
            fail("compositor did not initialise card0:\n" +
                 ANSI.sub(b"", ready).decode("utf-8", "replace")[-3000:])
        mm = re.search(rb"mode=(\d+)x(\d+)", ready)
        if not mm:
            fail("compositor did not report a mode")
        ow, oh = int(mm.group(1)), int(mm.group(2))
        print(f"  compositor ready {ow}x{oh} on card0")

        s.serial.send("linux-dyn /disk/bin/egl-wl-client")
        # The client loads the Mesa software DSO over FFS2 under TCG; the
        # probe allows 900 s for the same closure, so do not cut the client
        # short at the old 300 s (a loaded host made a healthy client miss
        # that window).
        wl = s.serial.read_until_any([b"EGL-WL-PRESENT", b"EGL-WL-FAIL", PROMPT], 900)
        transcript.append(wl)
        if b"EGL-WL-PRESENT" not in wl:
            fail("EGL Wayland client did not present:\n" +
                 ANSI.sub(b"", wl).decode("utf-8", "replace")[-3000:])
        if b"EGL-WL-CRASH" in wl:
            fail("EGL Wayland client crashed:\n" +
                 ANSI.sub(b"", wl).decode("utf-8", "replace")[-3000:])
        # With the guest exposing the virtio-gpu PCI node, an unforced
        # surfaceless client first tries the virgl driver (no 3D features)
        # and only then the software screen.  The client forces software, so
        # its first screen must succeed; a libEGL warning here means the
        # driver selection regressed and the slow fallback came back.
        if b"libEGL warning" in wl:
            fail("EGL Wayland client fell back through a failing driver:\n" +
                 ANSI.sub(b"", wl).decode("utf-8", "replace")[-3000:])
        if b"EGL-WL-STAGE post-initialize" not in wl:
            fail("EGL Wayland client did not log a first-try EGL screen:\n" +
                 ANSI.sub(b"", wl).decode("utf-8", "replace")[-3000:])
        # The compositor's WAYLAND-MAP may arrive before or after the client
        # marker; drain until both are present.
        if b"WAYLAND-MAP" not in wl:
            wl += s.serial.read_until(b"WAYLAND-MAP", 30)
        wl += s.serial.read_until(b"\n", 10)
        transcript.append(wl)
        text = ANSI.sub(b"", wl).decode("utf-8", "replace")
        if "renderer=softpipe" not in text and "renderer=softpipe" not in clean:
            fail("EGL Wayland client did not use softpipe:\n" + text[-3000:])
        mm = re.search(r"WAYLAND-MAP client=\d+ surface=\d+ x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)", text)
        if not mm:
            fail("no complete WAYLAND-MAP line:\n" + text[-4000:])
        x, y, cw, ch = map(int, mm.groups())
        print(f"  EGL Wayland surface {x},{y} {cw}x{ch}")
        time.sleep(0.5)
        s.qmp.screendump(WL_PPM)
        w, h, px = read_ppm(WL_PPM)
        if (w, h) != (ow, oh):
            fail(f"QMP {w}x{h} != compositor mode {ow}x{oh}")
        check_rgb(px, w, h, x + 20, y + 20, (0, 0, 255), "WL TL blue")
        check_rgb(px, w, h, x + cw - 20, y + 20, (255, 255, 255), "WL TR white")
        check_rgb(px, w, h, x + 20, y + ch - 20, (255, 0, 0), "WL BL red")
        check_rgb(px, w, h, x + cw - 20, y + ch - 20, (0, 255, 0), "WL BR green")
        check_rgb(px, w, h, x + cw // 2, y + ch // 2, (255, 0, 255), "WL centre magenta")
        if save_png(WL_PPM, WL_PPM[:-4] + ".png"):
            print(f"  wrote {WL_PPM[:-4]}.png")
        tail = s.serial.read_until(b"EGL-WL-DONE", 30)
        transcript.append(tail)
        print("  PASS EGL readback -> wl_shm -> compositor scanout")
    finally:
        if s is not None:
            if s.serial:
                s.serial.close()
            s.stop()
        try:
            with open(LOG, "wb") as f:
                for part in transcript:
                    f.write(part)
        except OSError:
            pass


def main() -> int:
    try:
        sys.stdout.reconfigure(line_buffering=True)
    except AttributeError:
        pass
    ap = argparse.ArgumentParser()
    ap.add_argument("--keep", action="store_true")
    ap.add_argument("--stage-only", action="store_true")
    ap.add_argument("--force-image", action="store_true")
    args = ap.parse_args()
    if args.force_image:
        os.environ["FERRUM_EGL_FORCE_IMAGE"] = "1"
    print("== FerrumOS EGL/GLES/GBM render-node gate (BIOS, TCG, virtio-gpu)")
    try:
        if args.stage_only:
            build_clients()
            files = stage_tree()
            build_ffs2(files, force=args.force_image)
            print(f"  staged {len(files)} files into {FFS2_IMG}")
            return 0
        run_gate(args.keep)
    except Fail as e:
        print(f"  FAIL {e}")
        print(f"  log: {LOG}")
        return 1
    print("  RESULT: PASS")
    print(f"  log: {LOG}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
