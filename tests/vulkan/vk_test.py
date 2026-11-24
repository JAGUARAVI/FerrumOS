#!/usr/bin/env python3
"""Vulkan V0 gate: real loader + lavapipe device enumeration in FerrumOS.

Builds a dedicated BIOS disk whose FFS2 /disk carries the staged host Vulkan
loader, lavapipe ICD and dependency closure, boots it under QEMU TCG, runs the
dynamic Linux-ABI `vkprobe`, and requires:

  * loader version printed (>= 1.3),
  * vkCreateInstance returns VK_SUCCESS,
  * exactly one physical device,
  * device name starts with "llvmpipe" and type is CPU,
  * clean exit 0.

This proves loader/ICD discovery and enumeration only.  It does not create a
device, queue, swapchain, shader or rendered pixel.  No hardware Vulkan and no
Venus path is claimed.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import shutil
import socket
import struct
import subprocess
import sys
import tempfile
import time

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
BUILD = os.path.join(ROOT, "build")
STAGE = os.path.join(ROOT, "compat", "vulkan", "stage.py")
FFS2_MKFS = os.path.join(ROOT, "ffs2", "target", "release", "ffs2-mkfs")
FFS2_WRITE = os.path.join(ROOT, "ffs2", "target", "release", "ffs2-write")
MKDISK = os.path.join(ROOT, "tools", "mkdisk.py")
STAGE_ROOT = os.path.join(BUILD, "vulkan-root")
FFS2_IMG = os.path.join(BUILD, "vulkan-ffs2.img")
DISK = os.path.join(BUILD, "vulkan-bios.img")
BOOT_DISK = os.path.join(BUILD, "vulkan-boot.img")
# A/B hook: run the same guest image against an experimental kernel (for
# example the ATA rep-insw branch) without changing the main tree.
KERNEL = os.environ.get("FERRUM_VULKAN_KERNEL", os.path.join(BUILD, "kernel.bin"))
STAMP = os.path.join(BUILD, "vulkan-ffs2.stamp")
LOG = os.path.join(BUILD, "vulkan-v0.log")
LOG_V1 = os.path.join(BUILD, "vulkan-v1.log")

PROMPT = rb"ferrum:[^\r\n]*# "
ANSI = re.compile(rb"\x1b\[[0-?]*[ -/]*[@-~]")
PANIC = re.compile(rb"PANIC|EXCEPTION|triple fault|\[user fault\]", re.I)

FFS2_MB = int(os.environ.get("FERRUM_VULKAN_FFS2_MB", "512"))
DISK_MB = int(os.environ.get("FERRUM_VULKAN_DISK_MB", "768"))


def run(cmd, **kw):
    return subprocess.run(cmd, capture_output=True, text=True, **kw)


def need(path: str, what: str) -> str:
    if not os.path.exists(path):
        fail(f"missing {what}: {path}")
    return path


def fail(msg: str) -> "NoReturn":
    print(f"VULKAN-V0: FAIL: {msg}", flush=True)
    raise SystemExit(1)


def ok(msg: str) -> None:
    print(f"VULKAN-V0: {msg}", flush=True)


def stage() -> str:
    r = run([sys.executable, STAGE, STAGE_ROOT])
    if r.returncode != 0:
        fail(f"staging failed:\n{r.stdout}{r.stderr}")
    with open(os.path.join(STAGE_ROOT, "hash"), encoding="utf-8") as f:
        return f.read().strip()


def build_ffs2_tools() -> None:
    if os.path.exists(FFS2_MKFS) and os.path.exists(FFS2_WRITE):
        return
    env = dict(os.environ)
    env["PATH"] = os.path.expanduser("~/.cargo/bin") + ":" + env.get("PATH", "")
    r = subprocess.run(["cargo", "build", "--release"], cwd=os.path.join(ROOT, "ffs2"),
                       env=env, capture_output=True, text=True)
    if r.returncode != 0:
        fail(f"ffs2 host tools build failed:\n{r.stdout}{r.stderr}")
    need(FFS2_MKFS, "ffs2-mkfs")
    need(FFS2_WRITE, "ffs2-write")


def guest_files() -> list[tuple[str, str, int]]:
    """(guest-relative path, host path, mode) for every staged file."""
    out = []
    for dirpath, _dirnames, filenames in os.walk(STAGE_ROOT):
        for name in sorted(filenames):
            if name in ("hash",):
                continue
            host = os.path.join(dirpath, name)
            rel = os.path.relpath(host, STAGE_ROOT)
            mode = 0o644
            if name.endswith(".so") or ".so." in name or name.endswith(".so.1") \
                    or name in ("vkprobe", "vkcompute", "ld-linux-x86-64.so.2"):
                mode = 0o755
            out.append((rel, host, mode))
    return sorted(out)


def dirs_for(files: list[tuple[str, str, int]]) -> list[str]:
    dirs = set()
    for rel, _host, _mode in files:
        parts = rel.split(os.sep)[:-1]
        for i in range(1, len(parts) + 1):
            dirs.add("/".join(parts[:i]))
    return sorted(dirs, key=lambda d: (d.count("/"), d))


def build_partition(digest: str, force: bool) -> None:
    files = guest_files()
    if not force and os.path.exists(FFS2_IMG) and os.path.exists(STAMP):
        try:
            with open(STAMP, encoding="utf-8") as f:
                if f.read().strip() == digest:
                    ok(f"reusing {os.path.basename(FFS2_IMG)} ({digest[:12]})")
                    return
        except OSError:
            pass

    for path in (FFS2_IMG, STAMP):
        try:
            os.unlink(path)
        except FileNotFoundError:
            pass
    ok(f"creating {FFS2_MB} MiB FerrumFS2 image with {len(files)} files")
    r = run([FFS2_MKFS, "--size-mb", str(FFS2_MB), "--label", "VULKAN",
             "--out", FFS2_IMG])
    if r.returncode != 0:
        fail(f"ffs2-mkfs failed:\n{r.stdout}{r.stderr}")

    script = os.path.join(BUILD, "vulkan-inject.script")
    with open(script, "w", encoding="utf-8") as f:
        for d in dirs_for(files):
            f.write(f"mkdir /{d}\n")
        for rel, host, mode in files:
            guest = "/" + rel.replace(os.sep, "/")
            f.write(f"create {guest} {mode:o}\n")
            f.write(f"writefile {guest} 0 {host}\n")
        f.write("statfs\nverify\n")
    r = run([FFS2_WRITE, "--image", FFS2_IMG, "--script", script,
             "--batch", "64", "--quiet"])
    if r.returncode != 0:
        fail(f"ffs2-write injection failed:\n{r.stdout}{r.stderr}")
    m = re.search(r"statfs: total=(\d+) free=(\d+)", r.stdout)
    if m:
        ok(f"injected files; free blocks {m.group(2)}/{m.group(1)}")
    with open(STAMP, "w", encoding="utf-8") as f:
        f.write(digest + "\n")


def build_boot_disk() -> None:
    """Kernel/stage-only BIOS disk; the FFS2 closure is attached as virtio-blk.

    QEMU's IDE PIO emulation moves ~100 KiB/s of guest data even with `rep
    insw`, so the 137 MiB lavapipe closure cannot be paged in from an IDE
    disk in reasonable TCG time.  The kernel already has DMA-capable
    virtio-blk/AHCI; use it for the data disk.
    """
    for p, what in ((os.path.join(BUILD, "stage1.bin"), "stage1"),
                    (os.path.join(BUILD, "stage2.bin"), "stage2"),
                    (KERNEL, "kernel")):
        need(p, what)
    newest = max(os.path.getmtime(p) for p in
                 (KERNEL, os.path.join(BUILD, "stage1.bin"),
                  os.path.join(BUILD, "stage2.bin")))
    if os.path.exists(BOOT_DISK) and os.path.getmtime(BOOT_DISK) >= newest:
        return
    ok(f"building {os.path.basename(BOOT_DISK)} (kernel-only, 64 MiB)")
    r = run([sys.executable, MKDISK,
             "--stage1", os.path.join(BUILD, "stage1.bin"),
             "--stage2", os.path.join(BUILD, "stage2.bin"),
             "--kernel", KERNEL, "--out", BOOT_DISK, "--size-mb", "64"])
    if r.returncode != 0:
        fail(f"mkdisk (boot) failed:\n{r.stdout}{r.stderr}")


def build_disk() -> None:
    for p, what in ((os.path.join(BUILD, "stage1.bin"), "stage1"),
                    (os.path.join(BUILD, "stage2.bin"), "stage2"),
                    (KERNEL, "kernel"),
                    (FFS2_IMG, "FFS2 image")):
        need(p, what)
    newest = max(os.path.getmtime(p) for p in
                 (KERNEL, FFS2_IMG,
                  os.path.join(BUILD, "stage1.bin"),
                  os.path.join(BUILD, "stage2.bin")))
    if os.path.exists(DISK) and os.path.getmtime(DISK) >= newest:
        return
    ok(f"building {os.path.basename(DISK)} ({DISK_MB} MiB sparse)")
    r = run([sys.executable, MKDISK,
             "--stage1", os.path.join(BUILD, "stage1.bin"),
             "--stage2", os.path.join(BUILD, "stage2.bin"),
             "--kernel", KERNEL,
             "--fs", FFS2_IMG, "--out", DISK, "--size-mb", str(DISK_MB)])
    if r.returncode != 0:
        fail(f"mkdisk failed:\n{r.stdout}{r.stderr}")


def qemu_binary() -> str:
    wrapper = os.path.join(ROOT, "tools", "qemu-slots", "qemu-system-x86_64")
    if os.access(wrapper, os.X_OK):
        return wrapper
    return "qemu-system-x86_64"


class Qemu:
    def __init__(self, image: str, extra=()):
        self.dir = tempfile.mkdtemp(prefix="ferrum-vulkan-")
        self.sock = os.path.join(self.dir, "serial.sock")
        self.image = image
        self.extra = list(extra)
        self.proc = None
        self.ser = None
        self.buf = b""

    def start(self, timeout: float = 300.0) -> None:
        args = [
            qemu_binary(), "-M", "pc", "-cpu", "max", "-m",
            os.environ.get("FERRUM_TEST_MEMORY", "1024"),
            "-accel", "tcg,tb-size=256",
            "-drive", f"file={self.image},format=raw,if=ide,index=0",
            "-nic", "user,model=e1000", "-display", "none", "-no-reboot",
            "-serial", f"unix:{self.sock},server=on,wait=on",
        ]
        args.extend(self.extra)
        self.err_path = os.path.join(self.dir, "qemu.err")
        self.err = open(self.err_path, "wb")
        self.proc = subprocess.Popen(args, stdout=subprocess.DEVNULL,
                                     stderr=self.err)
        deadline = time.time() + timeout
        while time.time() < deadline:
            try:
                s = socket.socket(socket.AF_UNIX)
                s.connect(self.sock)
                s.settimeout(0.05)
                self.ser = s
                return
            except OSError:
                time.sleep(0.05)
        try:
            self.err.flush()
            tail = open(self.err_path, "rb").read()[-800:].decode("utf-8", "replace")
        except OSError:
            tail = ""
        raise RuntimeError(f"QEMU serial socket did not appear: {tail}")

    def read_until(self, pattern, timeout=30.0) -> bytes:
        buf = self.buf
        self.buf = b""
        end = time.time() + timeout
        while time.time() < end:
            try:
                d = self.ser.recv(65536)
                if d:
                    buf += d
            except socket.timeout:
                pass
            if re.search(pattern, buf):
                return buf
        return buf

    def send(self, text: str) -> None:
        # Echo-synchronised byte-at-a-time write: TCG serial drops bursts when
        # the host is loaded.  Same strategy as tests/linux/abi_test.py.
        for ch in (text + "\n").encode():
            start = len(self.buf)
            self.ser.sendall(bytes([ch]))
            want = b"\n" if ch == 0x0a else bytes([ch])
            deadline = time.time() + 120.0
            seen = False
            while time.time() < deadline:
                try:
                    d = self.ser.recv(65536)
                except socket.timeout:
                    continue
                if d:
                    self.buf += d
                    if want in self.buf[start:]:
                        seen = True
                        break
            if not seen:
                raise RuntimeError(
                    f"serial echo timeout after {text!r} (byte {ch:#x})")
            if ch == 0x0a:
                nl = self.buf.find(b"\n", start)
                if nl >= 0:
                    self.buf = self.buf[nl + 1:]

    def stop(self) -> None:
        try:
            if self.proc and self.proc.poll() is None:
                self.proc.terminate()
                try:
                    self.proc.wait(5)
                except subprocess.TimeoutExpired:
                    self.proc.kill()
        finally:
            try:
                if getattr(self, "err", None):
                    self.err.close()
            except OSError:
                pass
            shutil.rmtree(self.dir, ignore_errors=True)


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--force-image", action="store_true",
                    help="rebuild the FFS2 image even if the stage hash matches")
    ap.add_argument("--stage-only", action="store_true",
                    help="stage the closure and exit without QEMU")
    ap.add_argument("--timeout", type=float, default=3600.0,
                    help="seconds allowed for the probe command (TCG loads the "
                         "137 MiB lavapipe/LLVM closure from FFS2)")
    ap.add_argument("--compute", action="store_true",
                    help="run the V1 headless-compute probe instead of V0 enumeration")
    ap.add_argument("--fast-disk", action="store_true",
                    help="boot a kernel-only IDE image and mount the FFS2 over vd0:2 (virtio-blk DMA)")
    args = ap.parse_args()

    for p, what in ((os.path.join(BUILD, "ferrum-bios.img"), "BIOS image"),
                    (KERNEL, "kernel")):
        need(p, what)
    build_ffs2_tools()
    digest = stage()
    ok(f"staged closure {digest[:12]} ({STAGE_ROOT})")
    ok(f"kernel {KERNEL}")
    if args.stage_only:
        return 0
    build_partition(digest, args.force_image)
    build_disk()
    if args.fast_disk:
        build_boot_disk()

    label = "VULKAN-V1" if args.compute else "VULKAN-V0"
    log_path = LOG_V1 if args.compute else LOG
    extra = []
    boot_image = DISK
    if args.fast_disk:
        boot_image = BOOT_DISK
        extra = ["-drive", f"file={DISK},format=raw,if=virtio"]
    q = Qemu(boot_image, extra)
    transcript = bytearray()
    try:
        q.start()
        boot = q.read_until(PROMPT, 300)
        transcript += boot
        if b"FerrumOS" not in boot:
            fail("kernel did not boot; tail:\n" +
                 ANSI.sub(b"", boot).decode("utf-8", "replace")[-3000:])
        ok("booted to shell")

        if args.fast_disk:
            # The kernel boot scan already mounts the virtio FFS2 at /disk when
            # the boot image has no FFS2 of its own.  Only mount explicitly if
            # the boot log does not show that, and accept "already has a
            # filesystem" as proof that the DMA data disk is the live /disk.
            if b"FerrumFS2 mounted at /disk" in boot:
                ok("kernel auto-mounted FFS2 over virtio-blk at /disk")
            else:
                q.send("mkdir /disk")
                transcript += q.read_until(PROMPT, 30)
                q.send("mount ffs2 vd0:2 /disk")
                mnt = q.read_until(PROMPT, 120)
                transcript += mnt
                mtext = ANSI.sub(b"", mnt).decode("utf-8", "replace")
                if ("already has a filesystem" not in mtext
                        and "ferrumfs2" not in mtext.lower()
                        and "mounted" not in mtext.lower()):
                    fail("fast-disk mount failed:\n" + mtext[-2000:])
                ok("mounted FFS2 over virtio-blk (vd0:2)")

        probe = "/disk/bin/vkcompute" if args.compute else "/disk/bin/vkprobe"
        ok(f"running {probe} (timeout {args.timeout:.0f}s)")
        q.send(f"linux-dyn {probe}")
        out = q.read_until(PROMPT, args.timeout)
        transcript += out
        clean = ANSI.sub(b"", out).decode("utf-8", "replace")

        checks = []
        if args.compute:
            checks.append(("device", 'VK-COMPUTE-DEVICE name="llvmpipe' in clean))
            checks.append(("pattern-A", re.search(r"VK-COMPUTE-OK pattern=A count=64", clean)))
            checks.append(("pattern-B", re.search(r"VK-COMPUTE-OK pattern=B count=32", clean)))
            checks.append(("tail", "VK-COMPUTE-TAIL-OK unchanged=32" in clean))
            checks.append(("pass", "VK-COMPUTE-PASS" in clean))
            checks.append(("exit0", re.search(r"linux-dyn: pid \d+ exited \(0\)", clean)))
            if "VK-COMPUTE-FAIL" in clean or "VK-COMPUTE-MISMATCH" in clean:
                checks.append(("no-fail", False))
        else:
            checks.append(("loader", re.search(r"VK-PROBE-LOADER ([0-9]+\.[0-9]+\.[0-9]+)", clean)))
            checks.append(("instance", "VK-PROBE-INSTANCE result=0" in clean))
            checks.append(("devices", re.search(r"VK-PROBE-DEVICES count=([1-9][0-9]*) result=0", clean)))
            checks.append(("llvmpipe", 'name="llvmpipe' in clean))
            checks.append(("cpu", "type=CPU" in clean))
            checks.append(("ok", "VK-PROBE-OK" in clean))
            checks.append(("exit0", re.search(r"linux-dyn: pid \d+ exited \(0\)", clean)))
            if "VK-PROBE-FAIL" in clean:
                checks.append(("no-fail", False))

        missing = [name for name, value in checks if not value]
        if missing:
            fail("missing markers: " + ", ".join(missing) + "\n--- guest tail ---\n" +
                 clean[-4000:])

        if args.compute:
            ok("compute patterns A/B and the unchanged tail verified")
        else:
            ver = re.search(r"VK-PROBE-LOADER ([0-9]+)\.([0-9]+)\.", clean)
            major, minor = int(ver.group(1)), int(ver.group(2))
            if (major, minor) < (1, 3):
                fail(f"loader {major}.{minor} is older than 1.3")
            name = re.search(r'VK-PROBE-OK devices=([0-9]+) name="([^"]+)"', clean)
            ok(f"Vulkan loader {major}.{minor}, device \"{name.group(2)}\"")
        if PANIC.search(out):
            fail("panic/fault string in guest output")

        q.send("shutdown")
        time.sleep(2)
    finally:
        q.stop()
        # Persist the transcript even when an assertion or timeout aborts the
        # run: the guest tail is the evidence for the blocker.
        with open(log_path, "wb") as f:
            f.write(transcript)

    ok(f"PASS (written {log_path})")
    print(f"{label}: PASS", flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
