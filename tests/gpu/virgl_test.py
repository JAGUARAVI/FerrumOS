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
    q = shutil.which("qemu-system-x86_64")
    if not q:
        skip("qemu-system-x86_64 is not installed")
    dev = run([q, "-device", "help"])
    if "virtio-gpu-gl-pci" not in dev.stdout:
        skip("QEMU has no virtio-gpu-gl-pci device")
    disp = run([q, "-display", "help"])
    if "egl-headless" not in disp.stdout:
        skip("QEMU has no egl-headless display backend")
    nodes = sorted(glob.glob("/dev/dri/renderD*"))
    if not nodes:
        skip("no /dev/dri/renderD* render node")
    opened = None
    denied = []
    for node in nodes:
        try:
            fd = os.open(node, os.O_RDWR | os.O_CLOEXEC)
        except OSError as e:
            denied.append(f"{node}: {e.strerror}")
            continue
        os.close(fd)
        opened = node
        break
    if opened is None:
        skip("no drm render node openable: " + "; ".join(denied))
    caps = {"render_node": opened, "backend": "egl-headless"}
    probe = [q, "-M", "q35", "-m", "256", "-display", "egl-headless",
             "-device", "virtio-gpu-gl-pci", "-S", "-monitor", "none",
             "-serial", "none"]
    p = subprocess.Popen(probe, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
    time.sleep(2.0)
    if p.poll() is not None:
        err = p.stderr.read(8192).decode("utf-8", "replace").strip()
        first = err.splitlines()[0] if err else f"exit {p.returncode}"
        skip("QEMU egl-headless virtio-gpu-gl init failed: " + first)
    p.terminate()
    try:
        p.wait(5)
    except subprocess.TimeoutExpired:
        p.kill()
    return caps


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
    os.makedirs(os.path.dirname(PROBE), exist_ok=True)
    libdirs = [os.path.join(MESA, d) for d in ("src/egl", "src/gles", "src/gbm",
                                               "src/gallium/targets/dri")]
    ld = []
    for d in libdirs:
        ld += ["-L" + d, "-Wl,-rpath-link," + d]
    cmd = ["gcc", "-O2", "-Wall", "-Wextra", "-o", PROBE, PROBE_SRC,
           "-I/usr/include/libdrm"] + ld + [
        "-lEGL", "-lGLESv2", "-lgbm", "-ldrm", "-lm", "-lpthread",
    ]
    r = run(cmd)
    if r.returncode != 0:
        fail("virgl_probe build failed:\n" + r.stderr[-5000:])


def stage_tree(m: dict[str, str]) -> list[tuple[str, str, int]]:
    need(PROBE, "virgl_probe")
    files: dict[str, tuple[str, int]] = {}

    def add(guest: str, host: str, mode: int = 0o644):
        files[guest] = (os.path.realpath(host), mode)

    add("/bin/virgl_probe", PROBE, 0o755)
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


class Session:
    def __init__(self, keep=False):
        self.dir = tempfile.mkdtemp(prefix="ferrum-virgl-")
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
            qemu, "-M", "q35", "-cpu", "Haswell", "-m", "1024", "-smp", "1",
            "-display", "egl-headless", "-no-reboot", "-nic", "none",
            "-vga", "none", "-device", "virtio-gpu-gl-pci",
            "-drive", f"file={BOOT_DISK},format=raw,if=ide",
            "-drive", f"file={DATA_DISK},format=raw,if=virtio",
            "-serial", f"unix:{self.serial_path},server=on,wait=on",
            "-qmp", f"unix:{self.qmp_path},server=on,wait=off",
        ]
        self.proc = subprocess.Popen(cmd, stdout=subprocess.DEVNULL,
                                     stderr=subprocess.PIPE)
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


def run_gate(args, caps: dict) -> None:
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
        s = Session(keep=args.keep)
        s.start()
        boot = s.serial.read_until_any([PROMPT], 300)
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
    print("== FerrumOS virgl 3D gate (Mesa virgl EGL/GLES2, virtio-gpu-gl)")
    try:
        caps = host_capabilities()
        print(f"  host: QEMU {caps['backend']} on {caps['render_node']}")
        if args.stage_only:
            stage_mesa_if_needed()
            m = mesa_paths()
            build_probe()
            files = stage_tree(m)
            build_ffs2(files, force=args.force_image)
            print(f"  staged {len(files)} files into {FFS2_IMG}")
            return 0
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
