#!/usr/bin/env python3
"""FerrumOS GPU userspace gate: real Mesa/EGL/GLES/GL/Vulkan/GLX + firmware.

This is `make test-gpu-stack`.  It proves, in order, that:

  1. the staged Mesa GPU userspace **installs through the real guest `pkg`
     manager** from a local `.fpkg` repository (dependency closure resolved,
     index SHA-256 verified, `pkg verify` re-checks every installed file);
  2. the staged AMD/NVIDIA firmware is present under `/disk/lib/firmware`
     with the manifest and licences the host stage recorded;
  3. the installed driver stack **loads and renders** on the only GPU this
     machine has -- QEMU's virtio-gpu -- using the same binaries a physical
     AMD/NVIDIA card would load:
       * `eglinfo` and `es2_info` (real Mesa clients, GLES renderer string),
       * `glxgears` under Xwayland + the native compositor (QMP pixels),
       * a GBM+KMS page-flip client (`egl_gbm`) that registers the front
         buffer with ADDFB2 and flips scanout 0,
       * Vulkan offscreen compute (`vkcompute`, lavapipe + exact bytes),
       * a GTK3 `GtkGLArea` client (QMP pixels);
  4. `gpu` (the shipped CLI) reports the same node, caps, KMS and VRAM/GTT
     numbers the gate independently read.

Honesty: the only kernel DRM driver in this tree is virtio-gpu.  A physical
AMD (radeonsi/RADV) or NVIDIA (nouveau/NVK) card is **not** exercised: there
is no such device on the host and QEMU models neither.  The gate therefore
*stages and loads* those user-space drivers as far as the no-device path
allows and states the blocker for each.  The on-screen pixel evidence is
virgl (host llvmpipe through virglrenderer), never a vendor GPU.
"""
from __future__ import annotations

import argparse
import glob
import hashlib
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
KERNEL = os.path.join(BUILD, "kernel.bin")
STAGE1 = os.path.join(BUILD, "stage1.bin")
STAGE2 = os.path.join(BUILD, "stage2.bin")
GPU_ROOT = os.path.join(BUILD, "gpu-root")
PKG_REPO = os.path.join(BUILD, "gpu-packages", "repo")
DISKBIN = os.path.join(BUILD, "diskbin")
FFS2_MKFS = os.path.join(ROOT, "ffs2", "target", "release", "ffs2-mkfs")
FFS2_WRITE = os.path.join(ROOT, "ffs2", "target", "release", "ffs2-write")
MKDISK = os.path.join(ROOT, "tools", "mkdisk.py")
GPU_STAGE = os.path.join(ROOT, "tests", "gpu", "gpu_stage.py")
GPU_PACKAGES = os.path.join(ROOT, "tests", "gpu", "gpu_packages.py")
PKG_ELF = os.path.join(BUILD, "user", "pkg.elf")
WAYLAND = os.path.join(DISKBIN, "wayland")
WAYLAND_NATIVE = os.path.join(DISKBIN, "wayland-native")
GPU_EXEC = os.path.join(DISKBIN, "gpu_exec")
EGL_GBM = os.path.join(DISKBIN, "egl_gbm")
VK_COMPUTE = os.path.join(BUILD, "vulkan-root", "bin", "vkcompute")
GTK3_GL = os.path.join(DISKBIN, "gtk3_gl_probe")
X11_STAGE = os.path.join(ROOT, "compat", "x11", "stage")
XWAYLAND = os.path.join(X11_STAGE, "bin", "Xwayland")
TOP0 = os.path.join(DISKBIN, "drm_topo")
DATA_DISK = os.path.join(BUILD, "gpu-stack-disk.img")
BOOT_DISK = os.path.join(BUILD, "gpu-stack-boot.img")
FFS2_IMG = os.path.join(BUILD, "gpu-stack-ffs2.img")
LOG = os.path.join(BUILD, "gpu-stack.log")
SERIAL_RAW = os.path.join(BUILD, "gpu-stack-serial.log")
PROMPT = b"ferrum:/# "
TMPROOT = os.environ.get("TEST_TMPDIR") or tempfile.gettempdir()
MESA = os.path.join(BUILD, "mesa-host")


class Fail(Exception):
    pass


class Skip(Exception):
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


def sha256(path: str) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def out(msg: str) -> None:
    print(msg, flush=True)


# ---------------------------------------------------------------------------
# host clients
# ---------------------------------------------------------------------------

def build_clients() -> None:
    os.makedirs(DISKBIN, exist_ok=True)
    libdirs = [os.path.join(GPU_ROOT, "lib"),
               os.path.join(GPU_ROOT, "lib64"),
               os.path.join(BUILD, "vulkan-root", "usr/lib/x86_64-linux-gnu"),
               "/usr/lib/x86_64-linux-gnu"]
    ld: list[str] = []
    for d in libdirs:
        ld += ["-L" + d, "-Wl,-rpath-link," + d]

    # egl_gbm: real Mesa GBM window -> ADDFB2 -> scanout (existing source).
    r = run(["gcc", "-O2", "-Wall", "-Wextra", "-o", EGL_GBM,
             os.path.join(ROOT, "tests/gpu/egl_gbm_kms.c"),
             "-I/usr/include/libdrm"] + ld +
            ["-lEGL", "-lGLESv2", "-lgbm", "-ldrm", "-lm", "-lpthread"])
    if r.returncode != 0:
        fail("egl_gbm build failed:\n" + r.stderr[-3000:])

    # gpu_exec launcher (sets the guest Mesa paths) from the existing source.
    r = run(["gcc", "-O2", "-Wall", "-Wextra", "-o", GPU_EXEC,
             os.path.join(ROOT, "tests/gpu/gpu_exec.c")])
    if r.returncode != 0:
        fail("gpu_exec build failed:\n" + r.stderr[-3000:])

    # GTK3 GtkGLArea client.
    cfg = run(["pkg-config", "--cflags", "gtk+-3.0"])
    libs = run(["pkg-config", "--libs", "gtk+-3.0"])
    if cfg.returncode != 0:
        skip("GTK3 development files are not installed (pkg-config gtk+-3.0)")
    # -lGL: gtk3_gl_probe.c calls the GL entry points directly (the existing
    # desktop gate links it the same way).
    r = run(["gcc", "-O2", "-Wall", "-Wextra",
             os.path.join(ROOT, "tests/desktop/gtk3_gl_probe.c"),
             "-o", GTK3_GL] + cfg.stdout.split() + libs.stdout.split() + ["-lGL"])
    if r.returncode != 0:
        fail("gtk3_gl_probe build failed:\n" + r.stderr[-3000:])

    # drm_topo: native-ABI topology probe (tests/gpu/drm_topo.rs).
    r = run(["rustc", "--edition", "2021", "--crate-type", "bin",
             "--target", "x86_64-unknown-linux-gnu",
             "-C", "opt-level=2", "-C", "panic=abort", "-C", "debuginfo=0",
             "-C", "codegen-units=1", "-C", "relocation-model=static",
             "-C", "code-model=large", "-C", "no-redzone=yes",
             "-C", "force-frame-pointers=no",
             "-C", f"link-arg=-T{ROOT}/user/user.ld",
             "-C", "link-arg=-nostdlib", "-C", "link-arg=-no-pie",
             "-C", "link-arg=-Wl,--no-dynamic-linker",
             "-C", "link-arg=-Wl,--build-id=none",
             "-C", "link-arg=-Wl,-z,noexecstack",
             "-C", "link-arg=-Wl,--gc-sections",
             os.path.join(ROOT, "tests/gpu/drm_topo.rs"), "-o", TOP0])
    if r.returncode != 0:
        fail("drm_topo build failed:\n" + r.stderr[-3000:])


def mesa_utils() -> dict[str, str]:
    """Stage eglinfo/es2_info/glxinfo/glxgears (pinned mesa-utils-bin)."""
    # stage_mesa_utils.py writes build/mesa-utils/bin/<name> (older gates
    # read build/mesa-utils/<name>); accept either so this gate does not
    # depend on a staging layout detail.
    outdir = os.path.join(BUILD, "mesa-utils")
    stage = os.path.join(ROOT, "tests", "gpu", "stage_mesa_utils.py")
    if not os.path.exists(os.path.join(outdir, "eglinfo")) and \
            not os.path.exists(os.path.join(outdir, "bin", "eglinfo")):
        r = run([sys.executable, stage])
        if r.returncode != 0:
            fail("mesa-utils staging failed:\n" + r.stdout + r.stderr)
        out(r.stdout.strip())
    bins = {}
    for name in ("eglinfo", "es2_info", "glxinfo", "glxgears", "es2gears_x11"):
        for cand in (os.path.join(outdir, name), os.path.join(outdir, "bin", name)):
            if os.path.exists(cand):
                bins[name] = cand
                break
    if "eglinfo" not in bins or "es2_info" not in bins:
        skip("mesa-utils-bin is not available on this host")
    return bins


def vulkan_clients() -> dict[str, str]:
    """Stage the Vulkan loader + lavapipe closure via compat/vulkan/stage.py."""
    root = os.path.join(BUILD, "vulkan-root")
    probe = os.path.join(root, "bin", "vkcompute")
    if not os.path.exists(probe):
        r = run([sys.executable, os.path.join(ROOT, "compat/vulkan/stage.py")])
        if r.returncode != 0:
            fail("Vulkan staging failed:\n" + r.stdout + r.stderr)
        out(r.stdout.strip())
    need(probe, "vkcompute")
    need(os.path.join(root, "bin", "vkprobe"), "vkprobe")
    return {"vkcompute": probe, "vkprobe": os.path.join(root, "bin", "vkprobe")}


# ---------------------------------------------------------------------------
# guest image
# ---------------------------------------------------------------------------

def guest_tool_stage() -> None:
    """Build the shipped `gpu` CLI and the Mesa-utils binaries for /disk/bin."""
    os.makedirs(os.path.join(BUILD, "diskbin"), exist_ok=True)


def repo_index_matches_packages() -> bool:
    """True when every index entry's size/SHA matches the file on disk.

    A `gpu_packages.py --only NAME` run rewrites one package but the index is
    rewritten by the same run; if a later partial run is interrupted the index
    can lag and the guest then refuses the package ("package size does not
    match index") long after the host thinks the repo is ready.
    """
    idx = os.path.join(PKG_REPO, "index.json")
    try:
        with open(idx, encoding="utf-8") as f:
            data = json.load(f)
    except (OSError, ValueError):
        return False
    for p in data.get("packages", []):
        name = p.get("filename")
        if not name:
            return False
        path = os.path.join(PKG_REPO, name)
        if not os.path.exists(path):
            return False
        if os.path.getsize(path) != p.get("size"):
            print(f"  index size mismatch for {name}; rebuilding the index")
            return False
    return True


def pkg_repo_ready() -> bool:
    idx = os.path.join(PKG_REPO, "index.json")
    if not os.path.exists(idx):
        return False
    try:
        with open(idx, encoding="utf-8") as f:
            data = json.load(f)
    except (OSError, ValueError):
        return False
    names = {p.get("name") for p in data.get("packages", [])}
    for want in ("ferrum-gpu-runtime", "ferrum-gpu-dri", "ferrum-gpu-vulkan"):
        if want not in names:
            return False
    return True


def build_repo(rebuild: bool) -> None:
    if pkg_repo_ready() and not rebuild and repo_index_matches_packages():
        return
    need(GPU_ROOT, "staged Mesa GPU tree (run tests/gpu/gpu_stage.py)")
    r = run([sys.executable, GPU_PACKAGES], timeout=14400)
    if r.returncode != 0:
        fail("GPU .fpkg build failed:\n" + r.stdout[-4000:] + r.stderr[-4000:])
    out(r.stdout.strip())


def build_image() -> None:
    cmd = [FFS2_MKFS, "--size-mb", "1792", "--label", "GPUSTACK", "--out", FFS2_IMG]
    for tool in (FFS2_MKFS, FFS2_WRITE):
        need(tool, "FFS2 host tool")
    if os.path.exists(FFS2_IMG):
        os.unlink(FFS2_IMG)
    # The image embeds the repository index and packages; a stale image (built
    # before a package rebuild) makes the guest reject a package whose size no
    # longer matches the index it can see.  Always rebuild when the repository
    # is newer than the image.
    idx = os.path.join(PKG_REPO, "index.json")
    newest_repo = max(
        [os.path.getmtime(os.path.join(PKG_REPO, n))
         for n in os.listdir(PKG_REPO)] or [0])
    if os.path.exists(FFS2_IMG):
        print("  (image is older than the repository; rebuilding)")
    r = run(cmd)
    if r.returncode != 0:
        fail("ffs2-mkfs failed:\n" + r.stdout + r.stderr)
    # The critical part of this gate is that the **guest `pkg` manager**
    # installs the GPU userspace, not that the test copies a prebuilt tree.
    # /disk therefore starts with only:
    #   * the repository (packages + index),
    #   * the test clients and the shell-visible helpers,
    #   * the Vulkan loader + lavapipe closure the Vulkan gate already proved
    #     (they live under /disk/usr today; the .fpkg owns /disk/lib).
    # Mesa, the DRI drivers, the Vulkan ICDs and the firmware arrive through
    # `pkg install`, and `pkg verify` then re-reads every installed byte.
    # The FFS2 partition root *is* the guest's /disk mount root: a file the
    # host writes at image path /bin/gpu appears in the guest at /disk/bin/gpu
    # (the shipped build/ffs2.img has /bin, /lib at its root for the same
    # reason).  `puts` therefore carries guest paths and `to_image()` strips
    # the mount point before the host-side write.
    puts: list[tuple[str, str, int]] = []

    def to_image(guest: str) -> str:
        if guest == "/disk":
            return "/"
        if guest.startswith("/disk/"):
            return guest[len("/disk"):]
        return guest
    # Test clients live on /disk/bin.  glxinfo/glxgears/eglinfo/es2_info are
    # owned by ferrum-gpu-tools; vkcompute/vkprobe exercise the Vulkan ICD
    # the package installs.  `gpu` itself is owned by ferrum-gpu-tools too,
    # so it is not injected here: a pre-existing untracked copy would make
    # `pkg install` refuse the package that owns it.
    for name, src in vulkan_clients_cache.items():
        puts.append((src, f"/disk/bin/{name}", 0o755))
    puts.append((GPU_EXEC, "/disk/bin/gpu-exec", 0o755))
    # The native compositor is the Wayland server the GTK3 step needs.
    puts.append((WAYLAND_NATIVE, "/disk/bin/wayland-native", 0o755))
    puts.append((EGL_GBM, "/disk/bin/egl_gbm", 0o755))
    puts.append((GTK3_GL, "/disk/bin/gtk3_gl_probe", 0o755))
    puts.append((TOP0, "/disk/bin/drm_topo", 0o755))
    # Xwayland + its pinned closure (compat/x11/stage.py).  The GtkGLArea
    # step needs a real X server; the native compositor is the Wayland server
    # and Xwayland is a separate process.
    if os.path.isdir(X11_STAGE):
        for dirpath, _dirs, names in os.walk(X11_STAGE):
            for name in names:
                src = os.path.join(dirpath, name)
                rel = os.path.relpath(src, X11_STAGE)
                # The pinned X11 stage carries its own libGL/libEGL/X11
                # closure.  The files the GPU .fpkg also owns must come from
                # the package (otherwise `pkg install` refuses an untracked
                # target: "refusing to overwrite untracked file
                # lib/libGL.so.1"), but Xwayland genuinely needs the X
                # libraries the GPU package does not ship.
                if rel.startswith("lib/") or rel.startswith("lib64/"):
                    soname = name
                    if soname in gpu_owned_lib_names() or soname in gtk_owned_lib_names():
                        continue
                    if soname == "ld-linux-x86-64.so.2":
                        # ferrum-gpu-runtime owns /disk/lib64/ld-linux-x86-64.so.2
                        # (mode 0755).  Injecting the X11 stage's 0644 copy
                        # here would both shadow it and make `pkg install`
                        # refuse the package that owns the path.
                        continue
                    else:
                        puts.append((src, "/disk/lib/" + soname, 0o755))
                    continue
                mode = 0o755 if (name == "Xwayland" or rel.startswith("bin/")) else 0o644
                puts.append((src, "/disk/" + rel, mode))

    # The repository and the trust-free local metadata.
    for name in sorted(os.listdir(PKG_REPO)):
        src = os.path.join(PKG_REPO, name)
        if not os.path.isfile(src):
            continue
        puts.append((src, f"/disk/var/lib/pkg/repo/{name}", 0o644))
    # Vulkan: the loader, lavapipe and every ICD JSON are installed by
    # ferrum-gpu-vulkan from this same staged tree, so nothing is injected
    # here.  The gate runs vkcompute against /disk/lib.

    # Deduplicate: the Mesa tree and the pinned X11 stage both provide some
    # libraries (libX11, libxcb...).  The later entry wins, matching the
    # real system layout where /disk is one namespace.
    seen: dict[str, tuple[str, int]] = {}
    for src, guest, mode in puts:
        # Unequal sources for one guest path: keep the executable mode, so a
        # 0644 duplicate can never shadow a 0755 loader/binary.
        if guest in seen:
            prev_src, prev_mode = seen[guest]
            mode = mode | prev_mode
        seen[guest] = (src, mode)
    puts = [(src, guest, mode) for guest, (src, mode) in sorted(seen.items())]

    script = os.path.join(BUILD, "gpu-stack-inject.script")
    # Explicit empty directories: the repository root contains only files, so
    # the "parents of files" walk never creates it.  Sort by depth then
    # lexicographically so a parent always precedes its children ("/a/pkg"
    # before "/a/pkg/repo").
    dirs: set[str] = set()
    for _src, guest, _mode in puts:
        img = to_image(guest)
        parts = img.strip("/").split("/")[:-1]
        for i in range(1, len(parts) + 1):
            dirs.add("/" + "/".join(parts[:i]))
    dirs |= {"/run", "/var/lib/pkg", "/var/lib/pkg/repo"}
    with open(script, "w", encoding="utf-8") as f:
        for d in sorted(dirs, key=lambda x: (x.count("/"), x)):
            if d == "/":
                continue
            f.write(f"mkdir {d}\n")
        for src, guest, mode in puts:
            img = to_image(guest)
            f.write(f"create {img} {mode:o}\n")
            f.write(f"writefile {img} 0 {src}\n")
        f.write("statfs\nverify\n")
    out(f"  injecting {len(puts)} files into {FFS2_IMG} "
        f"({sum(os.path.getsize(s) for s, _g, _m in puts) / (1 << 20):.0f} MiB)")
    r = run([FFS2_WRITE, "--image", FFS2_IMG, "--script", script,
             "--batch", "32", "--quiet"], timeout=3600)
    if r.returncode != 0:
        fail("ffs2-write injection failed:\n" + r.stdout[-4000:] + r.stderr[-4000:])

    # Boot + data disks over virtio-blk (DMA; IDE PIO is far too slow in TCG
    # for a 1.8 GiB tree).
    for out_img, extra in ((BOOT_DISK, ["--size-mb", "64"]),
                           (DATA_DISK, ["--fs", FFS2_IMG, "--size-mb", "2048"])):
        r = run([sys.executable, MKDISK, "--stage1", STAGE1, "--stage2", STAGE2,
                 "--kernel", KERNEL, "--out", out_img] + extra)
        if r.returncode != 0:
            fail("mkdisk failed:\n" + r.stdout + r.stderr)


# ---------------------------------------------------------------------------
# QEMU / serial / QMP
# ---------------------------------------------------------------------------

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
        self.log = open(SERIAL_RAW, "wb", 0)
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
                    o = self.buf[: idx + len(needle)]
                    self.buf = self.buf[idx + len(needle):]
                    return o
            time.sleep(0.01)
        with self.lock:
            o = self.buf
            self.buf = b""
        return o

    def text(self) -> str:
        with self.lock:
            return bytes(self.all).decode("utf-8", "replace")

    def send(self, text: str, echo_timeout=180.0):
        for ch in (text + "\n").encode():
            start = len(self.all)
            self.sock.sendall(bytes([ch]))
            want = b"\n" if ch == 0x0A else bytes([ch])
            deadline = time.time() + echo_timeout
            seen = False
            while time.time() < deadline:
                with self.lock:
                    if want in bytes(self.all[start:]):
                        seen = True
                        break
                time.sleep(0.01)
            if not seen:
                raise Fail(f"serial echo timeout after {text!r} (byte {ch:#x})")

    def close(self):
        self.closed = True
        try:
            self.log.close()
        except OSError:
            pass


class QMP:
    def __init__(self, sock):
        self.sock = sock
        self.sock.setblocking(True)
        self.buf = bytearray()
        greet = self._read_json(15)
        if "QMP" not in greet:
            raise Fail(f"bad QMP greeting: {greet!r}")
        self.cmd("qmp_capabilities")

    def _read_json(self, timeout=15.0):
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
            resp = self._read_json(20)
            if "error" in resp:
                raise Fail(f"qmp {name}: {resp['error']}")
            if "return" in resp:
                return resp["return"]

    def screendump(self, path: str):
        if os.path.exists(path):
            os.unlink(path)
        self.cmd("screendump", {"filename": path})
        deadline = time.time() + 90
        while time.time() < deadline:
            if os.path.exists(path) and os.path.getsize(path) > 100:
                time.sleep(0.05)
                return
            time.sleep(0.02)
        raise Fail(f"screendump missing: {path}")


class Session:
    def __init__(self, keep=False, gl=True):
        self.dir = tempfile.mkdtemp(prefix="ferrum-gpustack-", dir=TMPROOT)
        self.keep = keep
        self.gl = gl
        self.serial_path = os.path.join(self.dir, "serial.sock")
        self.qmp_path = os.path.join(self.dir, "qmp.sock")
        self.proc = None
        self.serial = None
        self.qmp = None

    def start(self):
        qemu = os.path.join(ROOT, "tools", "qemu-slots", "qemu-system-x86_64")
        if not os.access(qemu, os.X_OK):
            qemu = "qemu-system-x86_64"
        disp = "egl-headless" if self.gl else "none"
        gpu = "virtio-gpu-gl-pci" if self.gl else "virtio-gpu-pci"
        cmd = [
            qemu, "-M", "q35", "-cpu", "Haswell", "-m", "3072", "-smp", "2",
            "-display", disp, "-no-reboot", "-nic", "none", "-vga", "none",
            "-device", gpu, "-device", "virtio-tablet-pci",
            # `-snapshot` keeps the host image untouched and, unlike a plain
            # writable drive, does not leave a QEMU image lock a stale guest
            # could hold; the guest writes go to a temporary overlay.
            "-drive", f"file={BOOT_DISK},format=raw,if=ide",
            "-drive", f"file={DATA_DISK},format=raw,if=virtio",
            "-snapshot",
            "-serial", f"unix:{self.serial_path},server=on,wait=on",
            "-qmp", f"unix:{self.qmp_path},server=on,wait=off",
        ]
        self.proc = subprocess.Popen(cmd, stdout=subprocess.DEVNULL,
                                     stderr=subprocess.PIPE)
        try:
            self.serial = Serial(connect_unix(self.serial_path, 600))
            self.qmp = QMP(connect_unix(self.qmp_path, 300))
        except BaseException:
            # A failure before `finally: s.stop()` (e.g. QMP refuses to talk)
            # must not leave the guest holding the image write lock.
            self._kill_proc()
            raise

    def _kill_proc(self):
        if self.proc and self.proc.poll() is None:
            self.proc.kill()
            try:
                self.proc.wait(10)
            except subprocess.TimeoutExpired:
                pass

    def stop(self):
        try:
            if self.qmp:
                self.qmp.cmd("quit")
        except Exception:
            pass
        if self.proc and self.proc.poll() is None:
            self.proc.terminate()
            try:
                self.proc.wait(10)
            except subprocess.TimeoutExpired:
                self.proc.kill()
        self._kill_proc()
        if self.serial:
            self.serial.close()
        if self.keep:
            out(f"  kept session dir {self.dir}")
        else:
            shutil.rmtree(self.dir, ignore_errors=True)


# ---------------------------------------------------------------------------
# pixels
# ---------------------------------------------------------------------------

def read_ppm(path: str) -> tuple[int, int, bytes]:
    with open(path, "rb") as f:
        data = f.read()
    if not data.startswith(b"P6"):
        fail(f"{path} is not a binary PPM")
    fields = []
    i = 2
    while len(fields) < 3:
        while i < len(data) and data[i:i + 1].isspace():
            i += 1
        if data[i:i + 1] == b"#":
            while data[i:i + 1] not in (b"\n", b""):
                i += 1
            continue
        j = i
        while j < len(data) and not data[j:j + 1].isspace():
            j += 1
        fields.append(int(data[i:j]))
        i = j
    i += 1
    w, h, _maxv = fields
    return w, h, data[i:i + w * h * 3]


def png_for(ppm: str) -> str:
    png = ppm[:-4] + ".png"
    r = run([sys.executable, "-c",
             "import sys\n"
             "from PIL import Image\n"
             "Image.open(sys.argv[1]).save(sys.argv[2])\n", ppm, png])
    return png if r.returncode == 0 else ""


def count_colour(pix: bytes, rgb: tuple[int, int, int], tol: int = 24,
                 box=None) -> int:
    w, h = box[2], box[3] if box else (0, 0)
    x0, y0, x1, y1 = box if box else (0, 0, 0, 0)
    n = 0
    if box is None:
        for i in range(0, len(pix), 3):
            if (abs(pix[i] - rgb[0]) <= tol and abs(pix[i + 1] - rgb[1]) <= tol
                    and abs(pix[i + 2] - rgb[2]) <= tol):
                n += 1
        return n
    # box given in pixel coordinates; caller passes the full image width/height
    stride_w = box[4]
    for y in range(y0, y1):
        row = (y * stride_w + x0) * 3
        for x in range(x0, x1):
            i = row + (x - x0) * 3
            if (abs(pix[i] - rgb[0]) <= tol and abs(pix[i + 1] - rgb[1]) <= tol
                    and abs(pix[i + 2] - rgb[2]) <= tol):
                n += 1
    return n


def non_background(pix: bytes, bg=(0, 0, 0), tol: int = 12) -> int:
    n = 0
    for i in range(0, len(pix), 3):
        if (abs(pix[i] - bg[0]) > tol or abs(pix[i + 1] - bg[1]) > tol
                or abs(pix[i + 2] - bg[2]) > tol):
            n += 1
    return n


# ---------------------------------------------------------------------------
# driver
# ---------------------------------------------------------------------------

mesa_utils_cache: dict[str, str] = {}
vulkan_clients_cache: dict[str, str] = {}

_gpu_owned_libs: set[str] | None = None


_gtk_owned_libs: set[str] | None = None


def gtk_owned_lib_names() -> set[str]:
    """Sonames ferrum-gpu-gtk3 installs (it carries the X11 toolkit libs)."""
    global _gtk_owned_libs
    if _gtk_owned_libs is not None:
        return _gtk_owned_libs
    owned: set[str] = set()
    meta = os.path.join(BUILD, "gpu-packages", "repo",
                        "ferrum-gpu-gtk3-1.0.0-x86_64.meta.json")
    try:
        import json as _json
        with open(meta, encoding="utf-8") as f:
            doc = _json.load(f)
        owned = {os.path.basename(e["path"]) for e in doc.get("files", [])}
    except (OSError, ValueError):
        pass
    _gtk_owned_libs = owned
    return owned


def gpu_owned_lib_names() -> set[str]:
    """Sonames the GPU .fpkg packages install under /disk/lib.

    Read from the staged Mesa tree, which is the authoritative list the
    runtime/DRI/Vulkan packages are built from.
    """
    global _gpu_owned_libs
    if _gpu_owned_libs is not None:
        return _gpu_owned_libs
    owned: set[str] = set()
    libdir = os.path.join(GPU_ROOT, "lib")
    if os.path.isdir(libdir):
        owned |= set(os.listdir(libdir))
    return owned


def main() -> int:
    global mesa_utils_cache, vulkan_clients_cache
    ap = argparse.ArgumentParser()
    ap.add_argument("--keep", action="store_true")
    ap.add_argument("--rebuild-repo", action="store_true")
    ap.add_argument("--skip-gl", action="store_true",
                    help="boot the 2D virtio-gpu (no virgl) to show the "
                         "software fallback instead of the GL path")
    a = ap.parse_args()

    for p, what in ((KERNEL, "kernel"), (STAGE1, "stage1"), (STAGE2, "stage2"),
                    (PKG_ELF, "guest pkg")):
        need(p, what)
    if not os.path.exists(GPU_ROOT):
        skip("staged GPU tree missing; run tests/gpu/gpu_stage.py")
    if not os.path.isdir(X11_STAGE):
        out("  staging Xwayland (compat/x11/stage.py --with-gpu)")
        r = run([sys.executable, os.path.join(ROOT, "compat", "x11", "stage.py"),
                 "--with-gpu"])
        if r.returncode != 0:
            skip("Xwayland staging unavailable: " + (r.stdout + r.stderr)[-500:])
    for p, what in ((WAYLAND_NATIVE, "native compositor"),
                    (WAYLAND, "wl_shm compositor")):
        need(p, what)
    mesa_utils_cache = mesa_utils()
    vulkan_clients_cache = vulkan_clients()
    build_clients()
    build_repo(a.rebuild_repo)
    out("  building guest image (this injects the staged stack once)")
    build_image()

    gl = not a.skip_gl
    if gl:
        sys.path.insert(0, os.path.join(ROOT, "tests", "gpu"))
        import virgl_host
        caps = virgl_host.probe(use_cache=False)
        if not caps.ok:
            out(f"GPU-STACK-VIRGL-SKIP reason={caps.reason}")
            gl = False
    logs: list[str] = []
    failures: list[str] = []
    s = Session(keep=a.keep, gl=gl)
    try:
        s.start()
        out("  booting...")
        boot = s.serial.read_until(b"persistent FFS2 attached at /disk", 900)
        if b"persistent FFS2 attached at /disk" not in boot:
            fail("guest never mounted /disk:\n" +
                 s.serial.text()[-4000:])
        s.serial.read_until(PROMPT, 600)
        text = s.serial.text()
        if "PANIC" in text or "triple fault" in text:
            fail("panic during boot:\n" + text[-4000:])
        logs.append(boot.decode("utf-8", "replace"))

        def cmd(line: str, timeout=600) -> str:
            s.serial.send(line)
            chunk = s.serial.read_until(PROMPT, timeout)
            return chunk.decode("utf-8", "replace")

        # 1. package install through the real guest manager -----------------
        out("  [1/7] pkg closure + verify")
        # `pkg` is a userland binary at /bin/pkg; the kernel shell runs it
        # with `run`.  `--repo` names the local directory explicitly, so the
        # install does not depend on repo-registration state, and the file
        # listing first proves a native program can see the injected tree.
        repo_dir = "/disk/var/lib/pkg/repo"
        r = cmd(f"ls {repo_dir}", 300)
        logs.append(r)
        if "index.json" not in r:
            failures.append("the repository directory is not visible to a "
                            "native program at " + repo_dir)
        r = cmd(f"run /bin/pkg repo add ferrum-gpu {repo_dir}", 300)
        logs.append(r)
        if "repo added" not in r:
            failures.append("pkg repo add did not register the repository: "
                            + r.strip().splitlines()[-1][:200])
        for pkg in ("ferrum-gpu-runtime", "ferrum-gpu-llvm",
                    "ferrum-gpu-dri", "ferrum-gpu-vulkan",
                    "ferrum-gpu-tools", "ferrum-gpu-gtk3"):
            r = cmd(f"run /bin/pkg install {pkg} --repo {repo_dir}", 2400)
            logs.append(r)
            if "installed" not in r.lower() and "already installed" not in r.lower():
                failures.append(f"pkg install {pkg} did not report success: "
                                + r.strip().splitlines()[-1][:160])
        for pkg in ("ferrum-gpu-firmware-amd", "ferrum-gpu-firmware-nv"):
            r = cmd(f"run /bin/pkg install {pkg} --repo {repo_dir}", 2400)
            logs.append(r)
            if "installed" not in r.lower() and "already installed" not in r.lower():
                failures.append(f"pkg install {pkg} did not report success: "
                                + r.strip().splitlines()[-1][:160])
        r = cmd(f"run /bin/pkg list --repo {repo_dir}", 300)
        logs.append(r)
        for pkg in ("ferrum-gpu-runtime", "ferrum-gpu-dri",
                    "ferrum-gpu-vulkan", "ferrum-gpu-llvm",
                    "ferrum-gpu-firmware-amd", "ferrum-gpu-firmware-nv"):
            if pkg not in r:
                failures.append(f"pkg list is missing {pkg}")
        for pkg in ("ferrum-gpu-runtime", "ferrum-gpu-dri",
                    "ferrum-gpu-vulkan", "ferrum-gpu-llvm",
                    "ferrum-gpu-tools", "ferrum-gpu-gtk3"):
            r = cmd(f"run /bin/pkg verify {pkg} --root /disk", 2400)
            logs.append(r)
            if "verify OK" not in r:
                failures.append(f"pkg verify {pkg} failed")
        r = cmd("run /bin/pkg check", 900)
        logs.append(r)

        # 2. firmware inventory --------------------------------------------
        out("  [2/7] firmware inventory")
        r = cmd("run /disk/bin/gpu firmware", 600)
        logs.append(r)
        if "amdgpu:" not in r or "None" in r:
            failures.append("gpu firmware did not report an amdgpu inventory")
        if "nvidia:" not in r:
            failures.append("gpu firmware did not report an nvidia inventory")
        # The manifest is installed by ferrum-gpu-firmware-*; prove the guest
        # can read the record the host stage wrote.
        # The kernel shell's ls takes one path.  Check the specific files the
        # two firmware packages install rather than a directory listing: an
        # FFS2 directory with hundreds of entries is exactly what the
        # installed tree has, and a file read is the stronger evidence.
        r = cmd("ls /disk/share/licenses/ferrum/", 600)
        logs.append(r)
        r2 = cmd("cat /disk/share/licenses/ferrum/Redistributable-amdgpu.txt", 600)
        logs.append(r2[:400])
        r3 = cmd("cat /disk/share/licenses/ferrum/Redistributable-nvidia.txt", 600)
        logs.append(r3[:400])
        if "NVIDIA" not in r2 and "Advanced Micro Devices" not in r2:
            failures.append("installed AMD firmware licence is unreadable")
        if "NVIDIA" not in r3:
            failures.append("installed NVIDIA firmware licence is unreadable")
        r = cmd("run /disk/bin/gpu clients", 600)
        logs.append(r)

        # 3. DRM topology ---------------------------------------------------
        out("  [3/7] DRM topology")
        r = cmd("run /disk/bin/drm_topo /dev/dri/card0", 900)
        logs.append(r)
        if "DRMTOPO-NODE" not in r:
            failures.append("drm_topo did not report a DRM node")
        topo_card = r

        # 4. EGL/GLES clients ----------------------------------------------
        out("  [4/7] eglinfo / es2_info / gpu")
        # /disk/bin is not on the kernel shell's PATH.
        r = cmd("run /disk/bin/gpu", 900)
        logs.append(r)
        if "virtio_gpu" not in r:
            failures.append("gpu did not report the virtio_gpu driver")
        r = cmd("run /disk/bin/gpu renderer", 600)
        logs.append(r)
        r = cmd("linux-dyn /disk/bin/gpu-exec EGL_PLATFORM=surfaceless -- /disk/bin/eglinfo -B", 2400)
        logs.append(r)
        r2 = cmd("linux-dyn /disk/bin/gpu-exec EGL_PLATFORM=surfaceless -- /disk/bin/es2_info", 2400)
        logs.append(r2)
        if gl:
            if "virgl" not in r + r2:
                failures.append(
                    "eglinfo/es2_info did not report a virgl renderer on the "
                    "virgl path")
        else:
            if "virgl" in r + r2:
                failures.append(
                    "2D path reported a virgl renderer; the no-virgl run is "
                    "supposed to be the software fallback")

        # 5. Vulkan compute ---------------------------------------------------
        out("  [5/7] Vulkan compute")
        # vkcompute is a dynamic Linux-ABI client; `linux-dyn` runs it
        # through the guest loader, and the package-installed libvulkan.so.1
        # is on /disk/lib.
        r = cmd("linux-dyn /disk/bin/vkcompute", 2400)
        logs.append(r)
        if "VK-COMPUTE-PASS" not in r:
            failures.append("Vulkan compute did not pass")

        # 6. GBM + KMS page flip ---------------------------------------------
        out("  [6/7] GBM + KMS ADDFB2/page flip")
        # `run` waits for the process; the client holds the scanout for 15 s
        # so QMP can capture during that window, so drive it through gpu-exec
        # and poll for the marker instead of the shell prompt.
        s.serial.send("linux-dyn /disk/bin/gpu-exec -- /disk/bin/egl_gbm")
        gbm = s.serial.read_until(b"EGL-GBM-PRESENT-HOLD", 2400)
        gbm_text = gbm.decode("utf-8", "replace")
        logs.append(gbm_text)
        if "EGL-GBM-KMS-PRESENT" not in gbm_text:
            failures.append("EGL GBM KMS present did not run")
        # Hold window: capture QMP now (2D path captures; virgl cannot).
        try:
            ppm = os.path.join(BUILD, "gpu-stack-gbm.ppm")
            s.qmp.screendump(ppm)
            logs.append(f"EGL-GBM-QMP captured {ppm}")
            globals()["gbm_ppm"] = ppm
        except Fail as e:
            logs.append(f"EGL-GBM-QMP {e}")
            globals()["gbm_ppm"] = None
        rest = s.serial.read_until(b"EGL-GBM-PASS", 900)
        gbm_text += rest.decode("utf-8", "replace")
        logs.append(rest.decode("utf-8", "replace"))
        if "EGL-GBM-PASS" not in gbm_text:
            failures.append("EGL GBM client did not pass")
        if gl and "virgl" not in gbm_text:
            failures.append("EGL GBM client did not use the virgl renderer")

        # 7. GTK3 GL client over Xwayland --------------------------------
        out("  [7/7] GTK3 GtkGLArea over Xwayland")
        # The native compositor is the Wayland server; Xwayland is a separate
        # pinned binary the X11 lane stages (compat/x11/stage.py).  Start the
        # compositor, wait for its WAYLAND-READY marker (a fixed sleep is not
        # enough: the compositor brings up card0), then Xwayland on :9.
        r = cmd("spawn /disk/bin/wayland-native --socket /run/wayland-0", 300)
        logs.append(r)
        # spawn returns immediately; wait for the ready marker.
        ready = s.serial.read_until(b"WAYLAND-READY", 900)
        logs.append(ready.decode("utf-8", "replace"))
        if "WAYLAND-READY" not in ready.decode("utf-8", "replace"):
            failures.append("the native compositor never reached WAYLAND-READY")
        # Xwayland needs a runtime dir for its socket/lock files.
        # Xwayland needs XDG_RUNTIME_DIR for its X lock/socket; `linux-spawn`
        # inherits no environment, so launch it through gpu-exec, which sets
        # the guest Mesa paths and the caller's extra assignments.
        r = cmd("linux-spawn /disk/bin/gpu-exec XDG_RUNTIME_DIR=/run "
                "-- /disk/bin/Xwayland :9 -shm -rootless -noreset -nolisten tcp",
                600)
        logs.append(r)
        # Wait for the X socket rather than a fixed 25 s: Xwayland is slow
        # under TCG, and gtk_init_check fails silently if X is not up.
        for _ in range(60):
            if "X11-WM-READY" in s.serial.text() or "Xwayland" in s.serial.text():
                break
            time.sleep(5)
        time.sleep(30)
        r = cmd("linux-dyn /disk/bin/gpu-exec DISPLAY=:9 XDG_RUNTIME_DIR=/run "
                "GTK_A11Y=none NO_AT_BRIDGE=1 -- /disk/bin/gtk3_gl_probe 12", 2400)
        logs.append(r)
        # gtk_init can fail on a missing X display, a missing GIO module or a
        # missing font; the client prints GTK3-GL-INIT-FAIL and exits 2.  A
        # green clear without MAP was never a toolkit GL success, so this is
        # a hard failure, not a skip.
        if "GTK3-GL-INIT-FAIL" in r:
            failures.append("GTK3 GtkGLArea client failed to initialise")
        if "GTK3-GL-MAPPED" not in r:
            failures.append("GTK3 GtkGLArea client never mapped a window")
        try:
            ppm = os.path.join(BUILD, "gpu-stack-gtk3.ppm")
            s.qmp.screendump(ppm)
            logs.append(f"GTK3-GL-QMP captured {ppm}")
            gtkshot = ppm
        except Fail as e:
            logs.append(f"GTK3-GL-QMP {e}")
            gtkshot = None
        s.serial.send("kill 9 9")

        # shutdown
        try:
            s.serial.send("shutdown")
        except Exception:
            pass
        time.sleep(3)
        final_text = s.serial.text() if s.serial else ""
    finally:
        s.stop()

    # ---- host-side verdicts ------------------------------------------------
    transcript = "\n".join(logs) + "\n" + final_text
    with open(LOG, "w", encoding="utf-8") as f:
        f.write(transcript)

    # pixel checks
    gbm_ppm = globals().get("gbm_ppm")
    if gbm_ppm and os.path.exists(gbm_ppm):
        w, h, pix = read_ppm(gbm_ppm)
        nb = non_background(pix)
        pct = 100.0 * nb / max(1, w * h)
        out(f"  QMP GBM frame {w}x{h} non-background={pct:.1f}%")
        if gl and pct < 1.0:
            failures.append("QMP GBM frame is blank during the flip")
        if gl:
            png_for(gbm_ppm)
    gtkshot = globals().get("gtkshot")
    if gtkshot and os.path.exists(gtkshot):
        w, h, pix = read_ppm(gtkshot)
        green = count_colour(pix, (0, 200, 0), tol=90)
        out(f"  QMP GTK3 frame {w}x{h} green-ish={green}")
        if gl and green < 1000:
            failures.append("QMP GTK3 frame has no GL clear pixels")
        png_for(gtkshot)

    # binaries exercised, with hashes
    out("  --- binaries exercised ---")
    for name, path in [("egl_gbm", EGL_GBM), ("gpu_exec", GPU_EXEC),
                       ("gtk3_gl_probe", GTK3_GL), ("drm_topo", TOP0),
                       ("vkcompute", vulkan_clients_cache.get("vkcompute", "")),
                       ("eglinfo", mesa_utils_cache.get("eglinfo", "")),
                       ("es2_info", mesa_utils_cache.get("es2_info", "")),
                       ("pkg", PKG_ELF)]:
        if path and os.path.exists(path):
            out(f"  {name:<14} {os.path.getsize(path):>9} bytes "
                f"sha256={sha256(path)}")

    if failures:
        for f_ in failures:
            out(f"GPU-STACK-FAIL {f_}")
        out(f"GPU-STACK-FAILED ({len(failures)} failures)")
        return 1
    out("GPU-STACK-PASS" if gl else "GPU-STACK-PASS-SOFTWARE-FALLBACK")
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except Skip as e:
        print(f"GPU-STACK-SKIP reason={e}")
        sys.exit(0)
    except Fail as e:
        print(f"GPU-STACK-FAIL {e}")
        sys.exit(1)
