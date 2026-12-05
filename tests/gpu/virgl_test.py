#!/usr/bin/env python3
"""FerrumOS virgl 3D gate: Mesa virgl EGL/GLES2 on the virtio-gpu render node.

A fast host capability check runs first:

* QEMU must advertise ``virtio-gpu-gl-pci`` and ``egl-headless``;
* a DRM render node must be openable; and
* a disposable headless ``virtio-gpu-gl-pci`` QEMU must stay alive long enough
  to prove virglrenderer initialized.

If any of those is absent the gate prints one ``VIRGL-SKIP reason=...`` line
and exits 0; it never fabricates a pass.

The guest run boots a kernel-only BIOS image plus a 256 MiB FFS2 data disk
over virtio-blk.  That disk carries Mesa's real ``virtio_gpu_dri.so``,
libEGL/libGLESv2/libgbm and ``tests/gpu/virgl_probe.c``.  The probe creates a
virgl context/resource, compiles a GLES2 shader, draws a known quad and reads
the host-rendered pixels back through ``TRANSFER_FROM_HOST_3D``.  The gate
requires ``GL_RENDERER`` to start with ``virgl`` (the host renderer can be
llvmpipe inside virglrenderer), rejects a guest ``softpipe`` fallback and
requires the kernel submit counter to advance.
"""
from __future__ import annotations

import argparse
import glob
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
MESA = os.environ.get("FERRUM_MESA_BUILD", os.path.join(BUILD, "mesa-host"))
STAGE_MESA = os.path.join(ROOT, "tests", "gpu", "stage_mesa.py")
KERNEL = os.path.join(BUILD, "kernel.bin")
STAGE1 = os.path.join(BUILD, "stage1.bin")
STAGE2 = os.path.join(BUILD, "stage2.bin")
PROBE_SRC = os.path.join(ROOT, "tests", "gpu", "virgl_probe.c")
PROBE = os.path.join(BUILD, "diskbin", "virgl_probe")
GPU_EXEC_SRC = os.path.join(ROOT, "tests", "gpu", "gpu_exec.c")
GPU_EXEC = os.path.join(BUILD, "diskbin", "gpu_exec")
STAGE_MESA_UTILS = os.path.join(ROOT, "tests", "gpu", "stage_mesa_utils.py")
MESA_UTILS = os.path.join(BUILD, "mesa-utils")
EGL_GBM_SRC = os.path.join(ROOT, "tests", "gpu", "egl_gbm_kms.c")
EGL_GBM = os.path.join(BUILD, "diskbin", "egl_gbm")
EGL_IMAGE_SRC = os.path.join(ROOT, "tests", "gpu", "egl_image_probe.c")
EGL_IMAGE = os.path.join(BUILD, "diskbin", "egl_image_probe")
EGL_GBM_PPM = os.path.join(BUILD, "egl-gbm-qmp.ppm")
FFS2_MKFS = os.path.join(ROOT, "ffs2", "target", "release", "ffs2-mkfs")
FFS2_WRITE = os.path.join(ROOT, "ffs2", "target", "release", "ffs2-write")
MKDISK = os.path.join(ROOT, "tools", "mkdisk.py")
FFS2_IMG = os.path.join(BUILD, "virgl-ffs2.img")
BOOT_DISK = os.path.join(BUILD, "virgl-boot.img")
DATA_DISK = os.path.join(BUILD, "virgl-disk.img")
LOG = os.path.join(BUILD, "virgl-test.log")
PROMPT = b"ferrum:/# "
ANSI = re.compile(rb"\x1b\[[0-?]*[ -/]*[@-~]")


class Skip(Exception):
    pass


class Fail(Exception):
    pass


def fail(msg: str) -> "NoReturn":
    raise Fail(msg)


def skip(msg: str) -> "NoReturn":
    raise Skip(msg)


def run(cmd, **kw):
    return subprocess.run(cmd, capture_output=True, text=True, **kw)


def need(path: str, what: str) -> str:
    if not os.path.exists(path):
        fail(f"missing {what}: {path}")
    return path


# ---- host capability -------------------------------------------------------

def host_capabilities() -> dict:
    sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
    import virgl_host
    caps = virgl_host.probe(use_cache=False)
    if not caps.ok:
        skip(caps.reason)
    return {"render_node": caps.render_node, "backend": "egl-headless",
            "caps": caps}


def stage_mesa_if_needed() -> None:
    if os.path.isdir(MESA):
        return
    if os.environ.get("FERRUM_MESA_BUILD"):
        fail(f"FERRUM_MESA_BUILD={MESA} does not exist")
    r = run([sys.executable, STAGE_MESA])
    if r.returncode != 0:
        fail("Mesa staging failed:\n" + r.stdout + r.stderr)
    print("  " + r.stdout.strip())


def mesa_paths() -> dict[str, str]:
    def one(patterns, what):
        for pat in patterns:
            hits = sorted(glob.glob(os.path.join(MESA, pat)))
            if hits:
                return os.path.realpath(hits[0])
        fail(f"missing Mesa {what} under {MESA}; run tests/gpu/stage_mesa.py")
    return {
        "libEGL": one(["src/egl/libEGL.so.1", "src/egl/libEGL.so.1.*"], "libEGL"),
        "libEGL_mesa": one(["src/egl/libEGL_mesa.so.0", "src/egl/libEGL_mesa.so.0.*"], "libEGL_mesa"),
        "libGLESv2": one(["src/gles/libGLESv2.so.2", "src/gles/libGLESv2.so.2.*"], "libGLESv2"),
        "libgbm": one(["src/gbm/libgbm.so.1", "src/gbm/libgbm.so.1.*"], "libgbm"),
        "libgallium": one(["src/gallium/targets/dri/libgallium-*.so",
                           "src/gallium/targets/dri/libgallium.so"], "libgallium"),
        "virtio_gpu_dri": one(["src/gallium/targets/dri/virtio_gpu_dri.so"], "virtio_gpu_dri"),
        "swrast_dri": one(["src/gallium/targets/dri/swrast_dri.so"], "swrast_dri"),
        "dri_gbm": one(["src/gbm/backends/dri/dri_gbm.so"], "dri_gbm"),
        "llvm_stub": one(["src/gallium/targets/dri/libLLVM.so.20.1"], "LLVM stub"),
    }


def ldd_closure(paths: list[str]) -> list[tuple[str, str]]:
    libdirs = [os.path.dirname(p) for p in paths] + [
        "/usr/lib/x86_64-linux-gnu", "/lib/x86_64-linux-gnu"]
    env = dict(os.environ)
    env["LD_LIBRARY_PATH"] = ":".join(libdirs)
    deps: list[tuple[str, str]] = []
    for path in paths:
        out = subprocess.run(["ldd", path], capture_output=True, text=True,
                             env=env).stdout
        for line in out.splitlines():
            line = line.strip()
            if "=>" in line:
                name, rest = line.split("=>", 1)
                name = name.strip()
                src = rest.strip().split(" (", 1)[0].strip()
                if not src or "not found" in rest or name == "linux-vdso.so.1":
                    continue
                deps.append((name, src))
            elif line.startswith("/") and "ld-linux" in line:
                deps.append(("ld-linux-x86-64.so.2",
                             line.split(" (", 1)[0].strip()))
    return deps


def build_probe() -> None:
    need(PROBE_SRC, "virgl_probe.c")
    need(EGL_GBM_SRC, "egl_gbm_kms.c")
    need(EGL_IMAGE_SRC, "egl_image_probe.c")
    need(GPU_EXEC_SRC, "gpu_exec.c")
    os.makedirs(os.path.dirname(PROBE), exist_ok=True)
    libdirs = [os.path.join(MESA, d) for d in ("src/egl", "src/gles", "src/gbm",
                                               "src/gallium/targets/dri")]
    ld = []
    for d in libdirs:
        ld += ["-L" + d, "-Wl,-rpath-link," + d]
    r = run(["gcc", "-O2", "-Wall", "-Wextra", "-o", GPU_EXEC, GPU_EXEC_SRC])
    if r.returncode != 0:
        fail("gpu_exec build failed:\n" + r.stderr[-5000:])
    for src, out in ((PROBE_SRC, PROBE), (EGL_GBM_SRC, EGL_GBM),
                     (EGL_IMAGE_SRC, EGL_IMAGE)):
        cmd = ["gcc", "-O2", "-Wall", "-Wextra", "-o", out, src,
               "-I/usr/include/libdrm"] + ld + [
            "-lEGL", "-lGLESv2", "-lgbm", "-ldrm", "-lm", "-lpthread",
        ]
        r = run(cmd)
        if r.returncode != 0:
            fail(f"{os.path.basename(src)} build failed:\n" + r.stderr[-5000:])


def stage_mesa_utils_if_needed() -> bool:
    """Stage the real mesa-utils clients; False means this host cannot."""
    names = ("eglinfo", "es2_info", "glxinfo", "glxgears", "es2gears_x11")
    if all(os.path.exists(os.path.join(MESA_UTILS, "bin", n)) for n in names):
        return True
    r = run([sys.executable, STAGE_MESA_UTILS])
    if r.returncode != 0:
        print("  " + (r.stdout.strip().splitlines() or ["mesa-utils unavailable"])[-1])
        return False
    print("  " + r.stdout.strip())
    return True


def mesa_utils_files() -> list[tuple[str, str]]:
    if not os.path.isdir(MESA_UTILS):
        return []
    out = []
    for name in ("eglinfo", "es2_info", "glxinfo", "glxgears", "es2gears_x11"):
        p = os.path.join(MESA_UTILS, "bin", name)
        if os.path.exists(p):
            out.append((f"/bin/{name}", p))
    prov = os.path.join(MESA_UTILS, "provenance.json")
    if os.path.exists(prov):
        out.append(("/share/mesa-utils-provenance.json", prov))
    return out


def add_utils_to_stage(files: dict[str, tuple[str, int]]) -> None:
    """Attach the real clients and their dependency closure to a staged tree."""
    if not os.path.isdir(MESA_UTILS):
        return
    paths = []
    for guest, host in mesa_utils_files():
        mode = 0o755 if guest.startswith("/bin/") else 0o644
        files[guest] = (os.path.realpath(host), mode)
        paths.append(host)
    if paths:
        for name, src in ldd_closure(paths):
            if name == "ld-linux-x86-64.so.2":
                files.setdefault("/lib64/ld-linux-x86-64.so.2",
                                 (os.path.realpath(src), 0o755))
                continue
            files.setdefault("/lib/" + name,
                             (os.path.realpath(src), 0o755))


def stage_tree(m: dict[str, str]) -> list[tuple[str, str, int]]:
    need(PROBE, "virgl_probe")
    files: dict[str, tuple[str, int]] = {}

    def add(guest: str, host: str, mode: int = 0o644):
        files[guest] = (os.path.realpath(host), mode)

    add("/bin/virgl_probe", PROBE, 0o755)
    add("/bin/egl_image_probe", EGL_IMAGE, 0o755)
    add("/bin/egl_gbm", EGL_GBM, 0o755)
    add("/bin/gpu_exec", GPU_EXEC, 0o755)
    add_utils_to_stage(files)
    add("/lib/libEGL.so.1", m["libEGL"], 0o755)
    add("/lib/libEGL_mesa.so.0", m["libEGL_mesa"], 0o755)
    add("/lib/libGLESv2.so.2", m["libGLESv2"], 0o755)
    add("/lib/libgbm.so.1", m["libgbm"], 0o755)
    add("/lib/" + os.path.basename(m["libgallium"]), m["libgallium"], 0o755)
    add("/lib/dri/virtio_gpu_dri.so", m["virtio_gpu_dri"], 0o755)
    add("/lib/dri/swrast_dri.so", m["swrast_dri"], 0o755)
    add("/lib/gbm/dri_gbm.so", m["dri_gbm"], 0o755)
    add("/lib/libLLVM.so.20.1", m["llvm_stub"], 0o755)
    json_src = os.path.join(MESA, "share", "glvnd", "egl_vendor.d", "50_mesa.json")
    if os.path.exists(json_src):
        add("/share/glvnd/egl_vendor.d/50_mesa.json", json_src, 0o644)

    for name, src in ldd_closure([PROBE, m["libEGL_mesa"], m["libgallium"],
                                  m["libGLESv2"], m["libgbm"],
                                  m["virtio_gpu_dri"], m["dri_gbm"]]):
        if name == "libLLVM.so.20.1":
            add("/lib/" + name, m["llvm_stub"], 0o755)
        elif name == "ld-linux-x86-64.so.2":
            add("/lib64/ld-linux-x86-64.so.2", src, 0o755)
        else:
            add("/lib/" + name, src, 0o755)
    return [(g, h, mode) for g, (h, mode) in sorted(files.items())]


def build_ffs2(files: list[tuple[str, str, int]], force: bool) -> None:
    for tool in (FFS2_MKFS, FFS2_WRITE):
        if not os.path.exists(tool):
            r = subprocess.run(["cargo", "build", "--release"],
                               cwd=os.path.join(ROOT, "ffs2"),
                               capture_output=True, text=True)
            if r.returncode != 0:
                fail("ffs2 host tools build failed:\n" + r.stdout + r.stderr)
    newest = max(os.path.getmtime(h) for _g, h, _m in files)
    if not force and os.path.exists(FFS2_IMG) and os.path.getmtime(FFS2_IMG) >= newest:
        return
    try:
        os.unlink(FFS2_IMG)
    except FileNotFoundError:
        pass
    r = run([FFS2_MKFS, "--size-mb", "256", "--label", "VIRGL", "--out", FFS2_IMG])
    if r.returncode != 0:
        fail("ffs2-mkfs failed:\n" + r.stdout + r.stderr)
    script = os.path.join(BUILD, "virgl-inject.script")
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
    r = run([FFS2_WRITE, "--image", FFS2_IMG, "--script", script,
             "--batch", "32", "--quiet"])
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


# ---- QEMU, serial and QMP --------------------------------------------------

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


class Xvfb:
    """Private Xvfb for the QEMU GTK UI capture path."""

    def __init__(self, width: int = 1400, height: int = 900):
        self.width = width
        self.height = height
        self.proc = None
        self.display = None
        self.tmp = None

    def start(self):
        self.tmp = tempfile.mkdtemp(prefix="ferrum-virgl-xvfb-")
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
                stdout=log, stderr=log)
            for _ in range(100):
                if os.path.exists(sock):
                    self.proc = proc
                    self.display = display
                    return display
                if proc.poll() is not None:
                    break
                time.sleep(0.05)
            proc.terminate()
        raise Skip("could not start Xvfb for the QEMU GTK capture")

    def stop(self):
        if self.proc and self.proc.poll() is None:
            self.proc.terminate()
            try:
                self.proc.wait(5)
            except subprocess.TimeoutExpired:
                self.proc.kill()
        if self.tmp:
            shutil.rmtree(self.tmp, ignore_errors=True)


class Serial:
    def __init__(self, sock):
        self.sock = sock
        self.sock.setblocking(False)
        self.buf = b""
        self.all = bytearray()
        self.lock = threading.Lock()
        self.closed = False
        threading.Thread(target=self._drain, daemon=True).start()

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
            with self.lock:
                self.buf += chunk
                self.all += chunk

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
        for ch in (text + "\n").encode():
            with self.lock:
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
                raise Fail(f"serial echo timeout after {text!r} byte {ch:#x}")

    def close(self):
        self.closed = True


class QMP:
    def __init__(self, sock):
        self.sock = sock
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
        try:
            os.unlink(path)
        except FileNotFoundError:
            pass
        self.cmd("screendump", {"filename": path})
        end = time.time() + 15
        while not os.path.exists(path):
            if time.time() > end:
                raise Fail(f"screendump missing: {path}")
            time.sleep(0.05)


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
    Image.open(ppm).save(png)
    return True


class Session:
    def __init__(self, keep=False, trace=False, trace_dest=None,
                 x11_display=None):
        self.dir = tempfile.mkdtemp(prefix="ferrum-virgl-")
        self.keep = keep
        self.trace_dest = trace_dest
        self.x11_display = x11_display
        self.serial_path = os.path.join(self.dir, "serial.sock")
        self.qmp_path = os.path.join(self.dir, "qmp.sock")
        self.trace_path = os.path.join(self.dir, "trace.log") if trace else None
        self.trace_file = os.path.join(self.dir, "trace.simple") if trace else None
        self.proc = None
        self.serial = None
        self.qmp = None

    def start(self):
        qemu = os.path.join(ROOT, "tools", "qemu-slots", "qemu-system-x86_64")
        if not os.access(qemu, os.X_OK):
            qemu = "qemu-system-x86_64"
        cmd = [
            qemu, "-M", "q35", "-cpu", "Haswell", "-m", "1024", "-smp", "1",
            "-display", "egl-headless", "-no-reboot", "-nic", "none",
            "-vga", "none", "-device", "virtio-gpu-gl-pci",
            "-drive", f"file={BOOT_DISK},format=raw,if=ide",
            "-drive", f"file={DATA_DISK},format=raw,if=virtio",
            "-serial", f"unix:{self.serial_path},server=on,wait=on",
            "-qmp", f"unix:{self.qmp_path},server=on,wait=off",
        ]
        env = dict(os.environ)
        if self.x11_display:
            # QMP cannot capture a virtio-gpu-gl scanout on egl-headless, but
            # QEMU's GTK UI blits the GL texture into its X11 window.  Running
            # the UI on Xvfb lets the gate capture what the host actually
            # displays.  This is a host UI readback, not a guest CPU copy or
            # a QMP scanout.
            cmd[cmd.index("egl-headless")] = "gtk,gl=on"
            env["DISPLAY"] = self.x11_display
            env["LIBGL_ALWAYS_SOFTWARE"] = "1"
            env["GDK_BACKEND"] = "x11"
        if self.trace_path:
            # Prove the direct virgl SET_SCANOUT independently of QMP, whose
            # 8.2 egl-headless backend refuses a GL-texture scanout ("no
            # surface").  QEMU's trace records the bound resource id.  Cover
            # both the log backend (-D) and the simpletrace file backend so
            # the gate works with either Debian QEMU build.
            cmd += ["-D", self.trace_path,
                    "-trace", f"enable=virtio_gpu_cmd_*,file={self.trace_file}"]
        self.proc = subprocess.Popen(cmd, stdout=subprocess.DEVNULL,
                                     stderr=subprocess.PIPE, env=env)
        self.serial = Serial(connect_unix(self.serial_path, 300))
        self.qmp = QMP(connect_unix(self.qmp_path, 300))

    def stop(self):
        try:
            if self.qmp:
                self.qmp.cmd("quit")
        except Exception:
            pass
        if self.proc is not None:
            try:
                self.proc.wait(10)
            except subprocess.TimeoutExpired:
                self.proc.terminate()
                try:
                    self.proc.wait(5)
                except subprocess.TimeoutExpired:
                    self.proc.kill()
        if self.trace_path:
            dest = self.trace_dest or os.path.join(BUILD, "egl-gbm-trace.log")
            for src in (self.trace_path, self.trace_file):
                try:
                    if src and os.path.getsize(src) > 0:
                        shutil.copyfile(src, dest)
                        print(f"  wrote {dest} ({os.path.getsize(dest)} bytes)")
                        break
                except OSError:
                    continue
        if self.keep:
            print(f"  kept session dir {self.dir}")
        else:
            shutil.rmtree(self.dir, ignore_errors=True)


def run_gate(args, caps: dict) -> None:
    stage_mesa_if_needed()
    stage_mesa_utils_if_needed()
    m = mesa_paths()
    build_probe()
    files = stage_tree(m)
    build_ffs2(files, force=args.force_image)
    build_disks()
    print(f"  staged {len(files)} files into {FFS2_IMG}; backend={caps['backend']} node={caps['render_node']}")
    s = None
    transcript: list[bytes] = []
    try:
        s = Session(keep=args.keep)
        s.start()
        boot = s.serial.read_until_any([PROMPT], 600)
        transcript.append(boot)
        text = ANSI.sub(b"", boot).decode("utf-8", "replace")
        if "FerrumOS" not in text:
            fail("kernel did not boot; tail:\n" + text[-3000:])
        if "virtio-gpu" not in text:
            fail("boot log has no virtio-gpu lines:\n" + text[-3000:])
        print("  booted; /disk mounted over virtio-blk")
        s.serial.send("linux-dyn /disk/bin/virgl_probe")
        out = s.serial.read_until_any([b"VIRGL-PROBE-PASS", b"VIRGL-PROBE-FAIL",
                                       PROMPT], 1200)
        if b"VIRGL-PROBE-PASS" not in out and b"VIRGL-PROBE-FAIL" not in out:
            fail("virgl_probe produced no result marker; tail:\n" +
                 ANSI.sub(b"", out).decode("utf-8", "replace")[-8000:])
        if PROMPT not in out:
            out += s.serial.read_until_any([PROMPT], 30)
        transcript.append(out)
        clean = ANSI.sub(b"", out).decode("utf-8", "replace")
        checks = [
            ("drm-name", "VIRGL-DRM name=virtio_gpu" in clean and "major=0" in clean),
            ("3d-features", "VIRGL-GETPARAM 3D_FEATURES=1" in clean),
            ("capset-ids", re.search(r"VIRGL-GETPARAM CAPSET_IDS=0x[0-9a-f]+", clean) is not None),
            ("context-init", "VIRGL-GETPARAM CONTEXT_INIT=1" in clean),
            ("libdrm-device", "VIRGL-SYSFS drmGetDevice2=0" in clean),
            ("libdrm-nodes", "VIRGL-SYSFS dev[0] bustype=0 nodes=0x5" in clean),
            ("raw-resource", "VIRGL-RAW-RESOURCE handle=" in clean),
            ("raw-wait", "VIRGL-RAW-WAIT OK" in clean),
            ("egl", "VIRGL-EGL platform=gbm" in clean),
            ("surface", "VIRGL-EGL-SURFACE gbm-window" in clean or
                        "VIRGL-EGL-SURFACE pbuffer" in clean),
            ("renderer", "renderer=virgl" in clean),
            ("not-softpipe", "softpipe" not in clean),
            ("pixels", all(f"VIRGL-PIXEL x={x} y={y}" in line and " OK" in line
                           for x, y, line in [
                               (20, 20, next((l for l in clean.splitlines()
                                              if "VIRGL-PIXEL x=20 y=20" in l), "")),
                               (300, 20, next((l for l in clean.splitlines()
                                               if "VIRGL-PIXEL x=300 y=20" in l), "")),
                               (20, 220, next((l for l in clean.splitlines()
                                               if "VIRGL-PIXEL x=20 y=220" in l), "")),
                               (300, 220, next((l for l in clean.splitlines()
                                                if "VIRGL-PIXEL x=300 y=220" in l), "")),
                               (160, 120, next((l for l in clean.splitlines()
                                                if "VIRGL-PIXEL x=160 y=120" in l), "")),
                           ])),
            ("submit-counter", "VIRGL-GPU-INFO after" in clean),
            ("pass", "VIRGL-PROBE-PASS" in clean),
        ]
        missing = [name for name, ok in checks if not ok]
        if missing:
            fail("missing/incorrect markers: " + ", ".join(missing) +
                 "\n--- guest tail ---\n" + clean[-10000:])
        before = re.search(r"VIRGL-GPU-INFO before .*fences=(\d+)", clean)
        after = re.search(r"VIRGL-GPU-INFO after .*fences=(\d+)", clean)
        if not before or not after or int(after.group(1)) <= int(before.group(1)):
            fail("GPU submit counter did not advance (no host execbuffer):\n" +
                 clean[-8000:])
        print("  PASS Mesa virgl renderer, shader draw and host readback")
        print(f"  submit counter {before.group(1)} -> {after.group(1)}")

        # A real Mesa client, not a repository probe: eglinfo enumerates the
        # EGL devices/configs and prints the renderer strings.  It must select
        # the host virgl device, not a guest llvmpipe/softpipe fallback.
        if os.path.isdir(MESA_UTILS):
            s.serial.send("linux-dyn /disk/bin/gpu_exec "
                          "EGL_PLATFORM=surfaceless -- /disk/bin/eglinfo -B")
            eout = s.serial.read_until_any([PROMPT], 900)
            transcript.append(eout)
            eclean = ANSI.sub(b"", eout).decode("utf-8", "replace")
            if "GPU-EXEC program=/disk/bin/eglinfo" not in eclean:
                fail("gpu_exec did not start eglinfo; tail:\n" + eclean[-6000:])
            if "Surfaceless platform:" not in eclean:
                fail("eglinfo did not reach the surfaceless platform:\n" +
                     eclean[-8000:])
            if "OpenGL ES profile renderer: virgl" not in eclean:
                fail("eglinfo did not select the virgl GLES renderer:\n" +
                     eclean[-8000:])
            if "OpenGL core profile renderer: virgl" not in eclean:
                fail("eglinfo did not select the virgl GL renderer:\n" +
                     eclean[-8000:])
            for bad in ("renderer: llvmpipe", "renderer: softpipe"):
                if bad in eclean:
                    fail(f"eglinfo selected a software guest renderer ({bad})")
            print("  PASS real eglinfo client: EGL 1.5 surfaceless, virgl "
                  "GL/GLES renderer")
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


def run_egl_image_gate(args, caps: dict) -> None:
    """EGLImage <-> dma-buf export/import, multiple contexts, swap damage.

    This is the EGL surface a real GTK/WebKit client depends on:
    EGL_MESA_image_dma_buf_export of a render target, EGL_EXT_image_dma_buf_import
    of the exported fd, glEGLImageTargetTexture2DOES, a CPU map of the same
    dma-buf (freshness), two contexts switched across two surfaces, and
    eglSwapBuffersWithDamageKHR on the GBM window.
    """
    stage_mesa_if_needed()
    stage_mesa_utils_if_needed()
    m = mesa_paths()
    build_probe()
    files = stage_tree(m)
    build_ffs2(files, force=args.force_image)
    build_disks()
    print(f"  staged {len(files)} files into {FFS2_IMG}; backend={caps['backend']} node={caps['render_node']}")
    s = None
    transcript: list[bytes] = []
    try:
        s = Session(keep=args.keep)
        s.start()
        boot = s.serial.read_until_any([PROMPT], 600)
        transcript.append(boot)
        text = ANSI.sub(b"", boot).decode("utf-8", "replace")
        if "FerrumOS" not in text:
            fail("kernel did not boot; tail:\n" + text[-3000:])
        if "virtio-gpu" not in text:
            fail("boot log has no virtio-gpu lines:\n" + text[-3000:])
        print("  booted; /disk mounted over virtio-blk")
        s.serial.send("linux-dyn /disk/bin/egl_image_probe --gbm")
        out = s.serial.read_until_any([b"EGLIMG-PASS\n", b"EGLIMG-FAIL\n",
                                       PROMPT], 1800)
        if PROMPT not in out:
            out += s.serial.read_until_any([PROMPT], 30)
        transcript.append(out)
        clean = ANSI.sub(b"", out).decode("utf-8", "replace")
        if "EGLIMG-DONE failures=0" not in clean and \
                "EGLIMG-PASS" not in clean:
            fail("egl_image_probe produced no result marker; tail:\n" +
                 clean[-12000:])
        checks = [
            ("start", "EGLIMG-START" in clean),
            ("surfaceless-init", "EGLIMG-SURFACELESS version=" in clean),
            ("ext-image-base", "EGLIMG-EXT EGL_KHR_image_base present" in clean),
            ("ext-texture-2d",
             "EGLIMG-EXT EGL_KHR_gl_texture_2D_image present" in clean),
            ("ext-export",
             "EGLIMG-EXT EGL_MESA_image_dma_buf_export present" in clean),
            ("ext-import",
             "EGLIMG-EXT EGL_EXT_image_dma_buf_import present" in clean),
            ("create-from-texture", "EGLIMG-CREATE-FROM-TEXTURE OK" in clean),
            ("export-dmabuf", "EGLIMG-EXPORT-DMABUF OK" in clean),
            ("import-dmabuf", "EGLIMG-IMPORT-DMABUF OK" in clean),
            ("dmabuf-fresh", ("EGLIMG-DMABUF-MMAP-FRESH-RGBA OK" in clean or
                              "EGLIMG-DMABUF-MMAP-FRESH-BGRA OK" in clean)),
            ("image-target-texture",
             "EGLIMG-IMAGE-TARGET-TEXTURE OK" in clean),
            ("multi-context", "EGLIMG-MULTI-CONTEXT-MAKECURRENT OK" in clean),
            ("context-isolation", "EGLIMG-CONTEXT-ISOLATION OK" in clean),
            ("fbo-pixels", all(f"EGLIMG-PIXEL FBO x={x} y={y}" in l and
                               " OK" in l
                               for x, y, l in [
                                   (20, 20, next((l for l in clean.splitlines()
                                                  if "EGLIMG-PIXEL FBO x=20 y=20"
                                                  in l), "")),
                                   (236, 20, next((l for l in clean.splitlines()
                                                   if "EGLIMG-PIXEL FBO x=236 y=20"
                                                   in l), "")),
                                   (20, 236, next((l for l in clean.splitlines()
                                                   if "EGLIMG-PIXEL FBO x=20 y=236"
                                                   in l), "")),
                                   (236, 236, next((l for l in clean.splitlines()
                                                    if "EGLIMG-PIXEL FBO x=236 y=236"
                                                    in l), "")),
                                   (128, 128, next((l for l in clean.splitlines()
                                                    if "EGLIMG-PIXEL FBO x=128 y=128"
                                                    in l), "")),
                               ])),
            ("sampled-pixels",
             "EGLIMG-PIXEL SAMPLED x=20 y=20" in clean and
             "EGLIMG-SAMPLE-READBACK done=1" in clean),
            ("after-context-switch",
             "EGLIMG-PIXEL AFTER-CONTEXT-SWITCH x=128 y=128" in clean),
            # A compositor must observe each new frame, not the first one.
            ("dmabuf-frame2-fresh", "EGLIMG-DMABUF-FRAME2-FRESH OK" in clean),
            ("gles3-version", "EGLIMG-GLES3-VERSION" in clean),
            # GLES3 is advertised by this Mesa build; require the entry
            # points and the instanced draw to work when it is present.
            ("gles3-entries", ("EGLIMG-GLES3-ENTRIES OK" in clean or
                               "EGLIMG-GLES3-ABSENT" in clean)),
            ("gles3-draw", ("EGLIMG-GLES3-DRAW OK" in clean or
                            "EGLIMG-GLES3-ABSENT" in clean)),
            # The instanced draw must change the pixel away from the clear
            # colour; this proves the draw ran, not just that the FBO cleared.
            ("gles3-drawn", ("EGLIMG-GLES3-DRAWN-PIXEL OK" in clean or
                             "EGLIMG-GLES3-ABSENT" in clean)),
            ("gbm-egl", "EGLIMG-GBM-EGL version=" in clean),
            ("gbm-window", "EGLIMG-GBM-WINDOW-SURFACE OK" in clean),
            ("gbm-swap-interval",
             ("EGLIMG-GBM-SWAP-INTERVAL-1 OK" in clean or
              "EGLIMG-GBM-SWAP-INTERVAL-REJECTED" in clean)),
            # The GBM platform may not implement swap-interval at all; the
            # gate accepts either a working interval 1 or an explicitly
            # recorded rejection, and requires the range query to be answered
            # or recorded absent by name.
            ("gbm-swap-interval-range",
             ("EGLIMG-GBM-MAX-SWAP-INTERVAL present" in clean or
              "EGLIMG-GBM-MAX-SWAP-INTERVAL absent" in clean)),
            ("gbm-swap-interval-recorded",
             ("EGLIMG-GBM-SWAP-INTERVAL-SUPPORTED" in clean or
              "EGLIMG-GBM-SWAP-INTERVAL-UNSUPPORTED" in clean)),
            ("gbm-swap", "EGLIMG-GBM-SWAP OK" in clean),
            ("gbm-front-pixels", "EGLIMG-GBM-FRONT-PIXELS OK" in clean),
            ("result", "EGLIMG-PASS" in clean and
             "EGLIMG-DONE failures=0" in clean),
        ]
        missing = [name for name, ok in checks if not ok]
        if missing:
            fail("missing/incorrect markers: " + ", ".join(missing) +
                 "\n--- guest tail ---\n" + clean[-14000:])
        # Renderer transparency: this gate must never hide a guest software
        # fallback.  It reports whichever renderer actually ran.
        mr = re.search(r"EGLIMG-GL vendor=(\S+) renderer=([^\n]*) version=",
                       clean)
        if not mr:
            fail("no EGL-GL renderer line")
        renderer = mr.group(2).strip()
        print(f"  guest EGL renderer: {renderer}")
        if "virgl" in renderer:
            print("  PASS EGLImage/dma-buf round trip on the virgl renderer")
        elif "softpipe" in renderer:
            print("  PASS EGLImage/dma-buf round trip on softpipe "
                  "(software guest renderer; NOT a virgl pass)")
        else:
            print(f"  PASS EGLImage/dma-buf round trip (renderer={renderer})")
        if args.require_virgl and "virgl" not in renderer:
            fail(f"--require-virgl but the guest renderer is {renderer!r}")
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


def run_egl_gbm_gate(args, caps: dict) -> None:
    stage_mesa_if_needed()
    m = mesa_paths()
    build_probe()
    files = stage_tree(m)
    build_ffs2(files, force=args.force_image)
    build_disks()
    print(f"  staged {len(files)} files into {FFS2_IMG}; backend={caps['backend']} node={caps['render_node']}")
    s = None
    transcript: list[bytes] = []
    try:
        s = Session(keep=args.keep, trace=True)
        s.start()
        boot = s.serial.read_until_any([PROMPT], 600)
        transcript.append(boot)
        text = ANSI.sub(b"", boot).decode("utf-8", "replace")
        if "FerrumOS" not in text:
            fail("kernel did not boot; tail:\n" + text[-3000:])
        if "virtio-gpu" not in text:
            fail("boot log has no virtio-gpu lines:\n" + text[-3000:])
        print("  booted; /disk mounted over virtio-blk")
        s.serial.send("linux-dyn /disk/bin/egl_gbm")
        out = s.serial.read_until_any([b"EGL-GBM-KMS-PRESENT", b"EGL-GBM-FAILED",
                                       PROMPT], 1800)
        transcript.append(out)
        clean = ANSI.sub(b"", out).decode("utf-8", "replace")
        if b"EGL-GBM-KMS-PRESENT" not in out:
            fail("egl_gbm did not bind the EGL/GBM front buffer to KMS; tail:\n" +
                 clean[-10000:])
        # QEMU 8.2 egl-headless cannot screendump a virtio-gpu-gl scanout:
        # the virgl SET_SCANOUT path always leaves the console in
        # SCANOUT_TEXTURE, and qemu_console_surface() returns NULL.  Record
        # the exact host error instead of claiming QMP pixels.
        qmp_error = None
        time.sleep(0.5)
        try:
            s.qmp.screendump(EGL_GBM_PPM)
        except Fail as e:
            qmp_error = str(e)
            print(f"  QMP unavailable for the direct virgl scanout: {qmp_error}")
        # Wait for the post-hold counter/capture marker.  PASS is optional:
        # resource teardown after the hold is not part of the scanout proof.
        out += s.serial.read_until_any([b"EGL-GBM-HOLD-DONE",
                                        b"EGL-GBM-PASS", b"EGL-GBM-FAILED",
                                        PROMPT], 240)
        transcript.append(out)
        clean += ANSI.sub(b"", out).decode("utf-8", "replace")
        checks = [
            ("surface", "EGL-GBM-SURFACE window" in clean),
            ("renderer", "renderer=virgl" in clean),
            ("not-softpipe", "softpipe" not in clean),
            ("readback-pixels", all(marker in clean for marker in (
                "EGL-GBM-PIXEL-BL-RED", "EGL-GBM-PIXEL-BR-GREEN",
                "EGL-GBM-PIXEL-TL-BLUE", "EGL-GBM-PIXEL-TR-WHITE",
                "EGL-GBM-PIXEL-CENTRE"))),
            ("front-buffer", "EGL-GBM-FRONT handle=" in clean and
             "EGL-GBM-FRONT-MATCH layout=" in clean),
            ("getfb", "EGL-GBM-GETFB fb=" in clean),
            ("addfb2", "EGL-GBM-ADDFB2 fb=" in clean),
            ("getcrtc-fb", "EGL-GBM-GETCRTC fb=" in clean),
            ("getplane-fb", "EGL-GBM-GETPLANE plane=" in clean),
            ("direct-scanout", "EGL-GBM-DIRECT-SCANOUT fb=" in clean),
            ("kms-present", "EGL-GBM-KMS-PRESENT" in clean),
            ("after-counter", "EGL-GBM-GPU-INFO after fences=" in clean),
        ]
        missing = [name for name, ok in checks if not ok]
        if missing:
            fail("missing/incorrect markers: " + ", ".join(missing) +
                 "\n--- guest tail ---\n" + clean[-12000:])
        g = re.search(r"EGL-GBM-GETFB fb=(\d+) handle=(\d+) (\d+)x(\d+) "
                      r"pitch=(\d+) bpp=(\d+) depth=(\d+)", clean)
        if not g:
            fail("GETFB did not return a full framebuffer description")
        fb_id, fb_handle, fb_w, fb_h, fb_pitch, fb_bpp, fb_depth = \
            (int(x) for x in g.groups())
        disp = re.search(r"EGL-GBM-GPU-INFO display=(\d+)x(\d+)", clean)
        if not disp:
            fail("no display geometry in the GPU info line")
        dw, dh = int(disp.group(1)), int(disp.group(2))
        if (fb_w, fb_h, fb_bpp, fb_depth) != (dw, dh, 32, 24):
            fail(f"GETFB geometry {fb_w}x{fb_h} bpp={fb_bpp} depth={fb_depth}, "
                 f"want {dw}x{dh} bpp=32 depth=24")
        crtc = re.search(r"EGL-GBM-GETCRTC fb=(\d+) want=(\d+)", clean)
        if not crtc or crtc.group(1) != crtc.group(2) or int(crtc.group(1)) != fb_id:
            fail(f"GETCRTC fb id mismatch: {crtc.group(0) if crtc else 'missing'} "
                 f"(ADDFB2 fb={fb_id})")
        plane = re.search(r"EGL-GBM-GETPLANE plane=\d+ crtc=\d+ fb=(\d+) want=(\d+)",
                          clean)
        if not plane or plane.group(1) != plane.group(2) or int(plane.group(1)) != fb_id:
            fail(f"GETPLANE fb id mismatch: {plane.group(0) if plane else 'missing'} "
                 f"(ADDFB2 fb={fb_id})")
        before = re.search(r"EGL-GBM-GPU-INFO display=.*fences=(\d+)", clean)
        after = re.search(r"EGL-GBM-GPU-INFO after fences=(\d+)", clean)
        if not before or not after or int(after.group(1)) <= int(before.group(1)):
            fail("GPU submit counter did not advance (no host execbuffer):\n" +
                 clean[-8000:])
        mres = re.search(r"EGL-GBM-KMS-PRESENT w=(\d+) h=(\d+)", clean)
        if not mres:
            fail("no KMS presentation geometry")
        sw, sh = map(int, mres.groups())
        if (dw, dh) != (sw, sh):
            fail(f"GETFB display {dw}x{dh} != KMS mode {sw}x{sh}")
        # The QMP pixel check belongs to the 2D softpipe gate (`make test-egl`);
        # for this GL scanout the host reports no 2D surface.
        if qmp_error is None:
            print("  QMP unexpectedly captured a GL scanout; verifying pixels")
            w, h, px = read_ppm(EGL_GBM_PPM)
            tl = pixel(px, w, 20, 20)
            if tl != (0, 0, 255):
                fail(f"QMP direct-scanout top-left {tl}, want blue")
        # Stop QEMU so the trace backend flushes, then prove the direct virgl
        # resource id was the one QEMU bound to scanout 0 and flushed.  This
        # is the direct-scanout evidence QMP cannot provide for a GL texture
        # on QEMU 8.2.
        if s.serial:
            s.serial.close()
        s.stop()
        s = None
        trace_file = os.path.join(BUILD, "egl-gbm-trace.log")
        res = re.search(r"EGL-GBM-RESOURCE handle=\d+ res=(\d+)", clean)
        if not res:
            fail("guest did not report the virgl host resource id")
        res_id = int(res.group(1))
        try:
            tlines = open(trace_file, encoding="utf-8",
                          errors="replace").read().splitlines()
        except OSError:
            fail(f"QEMU trace file missing: {trace_file}")
        scans = [l for l in tlines if "virtio_gpu_cmd_set_scanout" in l
                 and "blob" not in l]
        flushes = [l for l in tlines if "virtio_gpu_cmd_res_flush" in l]
        print(f"  QEMU trace {len(tlines)} events, {len(scans)} set_scanout, "
              f"{len(flushes)} res_flush")
        for l in scans[:4]:
            print(f"    {l}")
        needle_hex = f"0x{res_id:x}"
        if not any(needle_hex in l or str(res_id) in l for l in scans):
            fail(f"QEMU trace has no SET_SCANOUT for virgl resource {res_id}; "
                 "direct scanout not proven")
        if not any(needle_hex in l or str(res_id) in l for l in flushes):
            fail(f"QEMU trace has no RESOURCE_FLUSH for virgl resource {res_id}")
        print(f"  PASS QEMU bound virgl resource {res_id} to scanout 0 and flushed it")
        if qmp_error is not None:
            print("  QMP direct-scanout capture unavailable on this QEMU "
                  "(no 2D surface for SCANOUT_TEXTURE)")
        print("  PASS Mesa virgl EGL/GBM window -> ADDFB2 -> direct virgl scanout")
        print(f"  submit counter {before.group(1)} -> {after.group(1)}")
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


def run_egl_gbm_x11_gate(args, caps: dict) -> None:
    """Second EGL/GBM run: capture what QEMU's GTK UI actually displays.

    The egl-headless backend cannot QMP-screendump a GL texture.  QEMU's GTK
    UI blits the same host virgl texture into its X11 window, so an Xvfb root
    capture is a host-presentation readback.  It proves visible pixels for
    the direct scanout without pretending this is QMP or a guest CPU copy.
    """
    stage_mesa_if_needed()
    m = mesa_paths()
    build_probe()
    files = stage_tree(m)
    build_ffs2(files, force=args.force_image)
    build_disks()
    if not (shutil.which("Xvfb") and shutil.which("import")
            and shutil.which("convert")):
        skip("Xvfb/ImageMagick unavailable for the QEMU GTK capture")
    xvfb = Xvfb()
    xvfb.start()
    print(f"  Xvfb {xvfb.display} for QEMU -display gtk,gl=on")
    s = None
    transcript: list[bytes] = []
    try:
        s = Session(keep=args.keep, x11_display=xvfb.display)
        s.start()
        boot = s.serial.read_until_any([PROMPT], 600)
        transcript.append(boot)
        text = ANSI.sub(b"", boot).decode("utf-8", "replace")
        if "FerrumOS" not in text:
            fail("kernel did not boot; tail:\n" + text[-3000:])
        print("  booted; /disk mounted over virtio-blk (gtk,gl=on UI)")
        s.serial.send("linux-dyn /disk/bin/egl_gbm")
        out = s.serial.read_until_any([b"EGL-GBM-PRESENT-HOLD",
                                        b"EGL-GBM-FAILED", PROMPT], 1800)
        transcript.append(out)
        clean = ANSI.sub(b"", out).decode("utf-8", "replace")
        if b"EGL-GBM-PRESENT-HOLD" not in out:
            fail("egl_gbm did not hold the direct scanout; tail:\n" +
                 clean[-10000:])
        time.sleep(2)
        ppm = os.path.join(BUILD, "egl-gbm-x11.ppm")
        png = os.path.join(BUILD, "egl-gbm-x11.png")
        r = subprocess.run(["import", "-display", xvfb.display,
                            "-window", "root", png],
                           capture_output=True, text=True, timeout=30)
        if r.returncode != 0:
            fail("X11 root capture failed: " + (r.stderr or r.stdout)[-2000:])
        r = subprocess.run(["convert", png, ppm],
                           capture_output=True, text=True, timeout=30)
        if r.returncode != 0:
            fail("convert to PPM failed: " + (r.stderr or r.stdout)[-2000:])
        sw, sh, px = read_ppm(ppm)
        # Count the exact EGL-GBM shader colours anywhere in the QEMU window.
        want = {
            "blue": (0, 0, 255),
            "white": (255, 255, 255),
            "red": (255, 0, 0),
            "green": (0, 255, 0),
            "magenta": (255, 0, 255),
        }
        counts = {k: 0 for k in want}
        for y in range(0, sh, 2):
            for x in range(0, sw, 2):
                r_, g_, b_ = pixel(px, sw, x, y)
                for k, (wr, wg, wb) in want.items():
                    if abs(r_ - wr) <= 16 and abs(g_ - wg) <= 16 \
                            and abs(b_ - wb) <= 16:
                        counts[k] += 1
                        break
        print("  X11 capture " + " ".join(f"{k}={v}" for k, v in counts.items()))
        missing = [k for k, v in counts.items() if v < 500]
        if missing:
            fail("QEMU GTK window is missing scanout colours: "
                 + ", ".join(missing) + f" (capture {sw}x{sh})")
        # Record the QMP limitation for the same live GL scanout.
        try:
            qmp_ppm = os.path.join(BUILD, "egl-gbm-x11-qmp.ppm")
            s.qmp.screendump(qmp_ppm)
            print("  QMP unexpectedly captured this GL scanout")
        except Fail as e:
            print(f"  QMP still unavailable for the GL scanout: {e}")
        out += s.serial.read_until_any([b"EGL-GBM-HOLD-DONE",
                                        b"EGL-GBM-PASS", b"EGL-GBM-FAILED",
                                        PROMPT], 240)
        transcript.append(out)
        clean = ANSI.sub(b"", out).decode("utf-8", "replace")
        if "EGL-GBM-PASS" not in clean:
            fail("egl_gbm did not finish PASS; tail:\n" + clean[-10000:])
        print("  PASS direct virgl scanout is visible in QEMU's GTK window "
              "(host X11 readback, not QMP)")
    finally:
        if s is not None:
            if s.serial:
                s.serial.close()
            s.stop()
        xvfb.stop()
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
    ap.add_argument("--egl-gbm", action="store_true",
                    help="run the EGL/GBM window -> ADDFB2 -> KMS gate")
    ap.add_argument("--egl-image", action="store_true",
                    help="run the EGLImage <-> dma-buf import/export, "
                         "multi-context and swap-damage gate")
    ap.add_argument("--require-virgl", action="store_true",
                    help="with --egl-image, fail unless the guest renderer "
                         "is virgl (never accept a softpipe fallback)")
    ap.add_argument("--egl-gbm-x11", action="store_true",
                    help="run the EGL/GBM direct scanout under QEMU gtk,gl=on "
                         "and capture the QEMU UI window through Xvfb")
    args = ap.parse_args()
    title = ("== FerrumOS EGL/GBM KMS gate (Mesa virgl window, virtio-gpu-gl)"
             if args.egl_gbm else
             "== FerrumOS virgl 3D gate (Mesa virgl EGL/GLES2, virtio-gpu-gl)")
    print(title)
    try:
        caps = host_capabilities()
        print(f"  host: QEMU {caps['backend']} on {caps['render_node']}")
        if args.stage_only:
            stage_mesa_if_needed()
            stage_mesa_utils_if_needed()
            m = mesa_paths()
            build_probe()
            files = stage_tree(m)
            build_ffs2(files, force=args.force_image)
            print(f"  staged {len(files)} files into {FFS2_IMG}")
            return 0
        if args.egl_gbm:
            run_egl_gbm_gate(args, caps)
        elif args.egl_gbm_x11:
            run_egl_gbm_x11_gate(args, caps)
        elif args.egl_image:
            run_egl_image_gate(args, caps)
        else:
            run_gate(args, caps)
    except Skip as e:
        print(f"  VIRGL-SKIP reason={e}")
        print("  RESULT: SKIP (host has no working virgl/EGL backend)")
        return 0
    except Fail as e:
        print(f"  FAIL {e}")
        print(f"  log: {LOG}")
        return 1
    print("  RESULT: PASS")
    print(f"  log: {LOG}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
