#!/usr/bin/env python3
"""Native-ABI IPC/device gate (BIOS + UEFI).

Builds a disposable FerrumFS image containing `/disk/bin/nativeabi`, boots it
with q35 + virtio-gpu-pci + virtio-tablet-pci, and runs the freestanding
native probe.  The probe exercises only `int 0x80`/native `syscall`:

  * AF_UNIX socketpair, bind/connect/listen/accept, poll;
  * SCM_RIGHTS memfd passing used through the received fd;
  * memfd create/ftruncate/fstat, two MAP_SHARED mappings and munmap;
  * /dev/input/event0 EVIOC* ioctls plus poll/read of a QMP key event;
  * /dev/dri/card0 DRM_IOCTL_VERSION/GET_CAP and a non-blocking poll;
  * /dev/ptmx -> /dev/pts/N open/ioctl/write/poll/read.

It is not a Wayland, libinput, GBM/EGL or DRM-master test; see
docs/NATIVE_IPC.md for the explicit non-claims.

Usage:
    tests/nativeabi/nativeabi_test.py
"""

from __future__ import annotations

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
PROBE = os.path.join(BUILD, "user", "nativeabi.elf")
FS_BASE = os.path.join(BUILD, "ferrumfs.img")
KERNEL = os.path.join(BUILD, "kernel.bin")
STAGE1 = os.path.join(BUILD, "stage1.bin")
STAGE2 = os.path.join(BUILD, "stage2.bin")
ESP = os.path.join(BUILD, "efi-fat.img")
OVMF_CODE = "/usr/share/edk2/x64/OVMF_CODE.4m.fd"
OVMF_VARS = "/usr/share/edk2/x64/OVMF_VARS.4m.fd"

MARKERS = [
    b"NATIVEABI-OK INT80",
    b"NATIVEABI-OK AFUNIX",
    b"NATIVEABI-OK ACCEPT",
    b"NATIVEABI-OK MEMFD",
    b"NATIVEABI-OK POLL",
    b"NATIVEABI-OK EVDEV",
    b"NATIVEABI-OK DRM",
    b"NATIVEABI-OK PTY",
    b"NATIVEABI-RESULT PASS",
]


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
        self.all = bytearray()

    def read_until(self, needle: bytes, timeout=120.0) -> bytes:
        end = time.time() + timeout
        while time.time() < end:
            idx = self.buf.find(needle)
            if idx >= 0:
                out = self.buf[: idx + len(needle)]
                self.buf = self.buf[idx + len(needle):]
                self.all += out
                return out
            r, _, _ = select.select([self.sock], [], [], 0.2)
            if r:
                chunk = self.sock.recv(65536)
                if not chunk:
                    break
                self.buf += chunk
        out = self.buf
        self.buf = b""
        self.all += out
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

    def key(self, qcode: str):
        self.cmd("input-send-event", {"events": [
            {"type": "key", "data": {"down": True,
                                     "key": {"type": "qcode", "data": qcode}}},
        ]})
        time.sleep(0.08)
        self.cmd("input-send-event", {"events": [
            {"type": "key", "data": {"down": False,
                                     "key": {"type": "qcode", "data": qcode}}},
        ]})


def build_hostfs() -> str:
    exe = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
    if os.path.exists(exe):
        return exe
    env = dict(os.environ)
    env["PATH"] = env.get("HOME", "/root") + "/.cargo/bin:" + env.get("PATH", "")
    subprocess.run(["cargo", "build", "--release"], cwd=os.path.join(ROOT, "hostfs"),
                   check=True, env=env, stdout=subprocess.DEVNULL)
    return exe


def make_image(work: str, mode: str) -> str:
    for path in (PROBE, FS_BASE, KERNEL, STAGE1, STAGE2, ESP):
        if not os.path.exists(path):
            raise Fail(f"missing build artifact {path}; run make test-nativeabi")
    fs = os.path.join(work, f"ferrumfs-{mode}.img")
    shutil.copyfile(FS_BASE, fs)
    hostfs = build_hostfs()
    subprocess.run([hostfs, "--image", fs, "--put", PROBE, "/bin/nativeabi"],
                   check=True, stdout=subprocess.DEVNULL)
    disk = os.path.join(work, f"disk-{mode}.img")
    subprocess.run(
        [sys.executable, os.path.join(ROOT, "tools", "mkdisk.py"),
         "--stage1", STAGE1, "--stage2", STAGE2, "--kernel", KERNEL,
         "--efi", ESP, "--fs", fs, "--out", disk],
        check=True, stdout=subprocess.DEVNULL,
    )
    subprocess.run(
        [sys.executable, os.path.join(ROOT, "tests", "net", "fix_layout.py"),
         "--image", disk, "--kernel", KERNEL, "--esp", ESP, "--size-mb", "512"],
        check=True, stdout=subprocess.DEVNULL,
    )
    return disk


class Session:
    def __init__(self, image: str, mode: str, work: str):
        self.dir = tempfile.mkdtemp(prefix=f"ferrum-nativeabi-{mode}-", dir=work)
        self.serial_path = os.path.join(self.dir, "serial.sock")
        self.qmp_path = os.path.join(self.dir, "qmp.sock")
        self.image = image
        self.mode = mode
        self.proc = None
        self.serial = None
        self.qmp = None

    def start(self):
        cmd = [
            "qemu-system-x86_64", "-M", "q35", "-cpu", "max", "-m", "1024",
            "-smp", "1", "-display", "none", "-no-reboot",
            "-vga", "std",
            "-serial", f"unix:{self.serial_path},server=on,wait=on",
            "-qmp", f"unix:{self.qmp_path},server=on,wait=off",
            "-nic", "none",
            "-device", "virtio-gpu-pci",
            "-device", "virtio-tablet-pci",
        ]
        if self.mode == "uefi":
            if not os.path.exists(OVMF_CODE) or not os.path.exists(OVMF_VARS):
                raise Fail("OVMF firmware missing")
            self.vars = os.path.join(self.dir, "OVMF_VARS.4m.fd")
            shutil.copyfile(OVMF_VARS, self.vars)
            cmd += [
                "-drive", f"if=pflash,format=raw,readonly=on,file={OVMF_CODE}",
                "-drive", f"if=pflash,format=raw,file={self.vars}",
            ]
        cmd += ["-drive", f"file={self.image},format=raw,if=ide"]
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


def run_one(mode: str, work: str) -> tuple[bool, str]:
    s = None
    log = os.path.join(BUILD, f"nativeabi-{mode}.log")
    try:
        image = make_image(work, mode)
        s = Session(image, mode, work)
        s.start()
        boot = s.serial.read_until(b"ferrum:/# ", 180)
        if b"FerrumOS" not in boot:
            return False, f"{mode}: kernel did not boot"
        s.serial.send("run /disk/bin/nativeabi")
        out = s.serial.read_until(b"NATIVEABI-WAIT-KEY", 240)
        if b"NATIVEABI-WAIT-KEY" not in out:
            return False, f"{mode}: probe did not reach the evdev wait:\n{out[-3000:]!r}"
        s.qmp.key("a")
        out = s.serial.read_until(b"NATIVEABI-RESULT PASS", 180)
        tail = out + s.serial.read_until(b"ferrum:/# ", 120)
        text = bytes(s.serial.all)
        if b"NATIVEABI-FAIL" in text:
            return False, f"{mode}: probe reported a failure:\n{tail[-3000:]!r}"
        for m in MARKERS:
            if m not in text:
                return False, f"{mode}: missing marker {m!r}\n{tail[-3000:]!r}"
        if not re.search(rb"run: pid \d+ exited \(0\)", text):
            return False, f"{mode}: probe did not exit 0\n{tail[-3000:]!r}"
        return True, f"{mode}: PASS ({os.path.basename(log)})"
    except Fail as exc:
        return False, f"{mode}: {exc}"
    finally:
        if s:
            if s.serial is not None:
                try:
                    with open(log, "wb") as lf:
                        lf.write(bytes(s.serial.all))
                except OSError:
                    pass
            s.stop()


def main() -> int:
    work = tempfile.mkdtemp(prefix="ferrum-nativeabi-work-")
    failures = 0
    try:
        modes = [m.strip() for m in
                 os.environ.get("NATIVEABI_MODES", "bios,uefi").split(",")
                 if m.strip()]
        for mode in modes:
            ok, msg = run_one(mode, work)
            print(msg)
            if not ok:
                failures += 1
    finally:
        shutil.rmtree(work, ignore_errors=True)
    if failures:
        print(f"NATIVEABI: FAIL ({failures} firmware target(s))")
        return 1
    print(f"NATIVEABI: PASS ({' + '.join(m.upper() for m in modes)})")
    return 0


if __name__ == "__main__":
    sys.exit(main())
