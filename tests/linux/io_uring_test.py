#!/usr/bin/env python3
"""End-to-end raw Linux io_uring test for FerrumOS.

Builds ``tests/linux/io_uring_probe.c`` as a static glibc binary, injects it
into a copy of the FFS2 image, boots the BIOS image under QEMU (TCG) and runs
``linux /disk/bin/io-uring-probe``.  The probe uses only the three io_uring
syscalls and the ABI structs (no liburing).

Required markers:

    URING-SETUP-OK
    URING-NOP-OK / URING-ORDER-OK
    URING-WRITEV-OK / URING-READV-OK / URING-FSYNC-OK
    URING-POLL-OK
    URING-FILES-OK / URING-BUFFERS-OK
    URING-ERROR-OK / URING-THREAD-OK / URING-CLOSE-OK
    URING-EXTARG-OK / URING-FILES-UPDATE-OK / URING-POLL-REMOVE-OK
    URING-OK

and ``linux: pid N exited (0)``.
"""
from __future__ import annotations

import os
import re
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
LOG = os.path.join(BUILD, "linux-io_uring.log")
SOURCE = os.path.join(ROOT, "tests", "linux", "io_uring_probe.c")
MARKERS = (
    b"URING-SETUP-OK", b"URING-NOP-OK", b"URING-ORDER-OK",
    b"URING-WRITEV-OK", b"URING-READV-OK", b"URING-FSYNC-OK",
    b"URING-POLL-OK", b"URING-FILES-OK", b"URING-BUFFERS-OK",
    b"URING-ERROR-OK", b"URING-THREAD-OK", b"URING-EXEC-OK", b"URING-CLOSE-OK",
    b"URING-EXTARG-OK", b"URING-FILES-UPDATE-OK", b"URING-POLL-REMOVE-OK",
    b"URING-OK",
)


class Qemu:
    def __init__(self, image: str):
        self.dir = tempfile.mkdtemp(prefix="ferrum-uring-")
        self.sock = os.path.join(self.dir, "serial.sock")
        self.image = image
        self.proc = None
        self.ser = None
        self.buf = b""

    def start(self):
        self.proc = subprocess.Popen(
            [
                "qemu-system-x86_64", "-M", "pc", "-cpu", "max", "-m", "1024",
                "-drive", f"file={self.image},format=raw,if=ide",
                "-nic", "none", "-display", "none", "-no-reboot",
                "-serial", f"unix:{self.sock},server=on,wait=on",
            ],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        deadline = time.time() + 30
        while time.time() < deadline:
            try:
                s = socket.socket(socket.AF_UNIX)
                s.connect(self.sock)
                s.settimeout(0.05)
                self.ser = s
                return
            except OSError:
                time.sleep(0.05)
        raise RuntimeError("QEMU serial socket did not appear")

    def read_until(self, pattern, timeout=180.0):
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

    def send(self, text):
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
                raise RuntimeError(f"serial echo timeout after {text!r} ({ch:#x})")
            if ch == 0x0a:
                nl = self.buf.find(b"\n", start)
                if nl >= 0:
                    self.buf = self.buf[nl + 1:]

    def stop(self):
        try:
            if self.proc and self.proc.poll() is None:
                self.proc.terminate()
                try:
                    self.proc.wait(5)
                except subprocess.TimeoutExpired:
                    self.proc.kill()
        finally:
            shutil.rmtree(self.dir, ignore_errors=True)


def build_hostfs() -> str:
    exe = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
    if os.path.exists(exe):
        return exe
    env = dict(os.environ)
    env["PATH"] = env.get("HOME", "/root") + "/.cargo/bin:" + env.get("PATH", "")
    subprocess.run(["cargo", "build", "--release"], cwd=os.path.join(ROOT, "hostfs"),
                   check=True, env=env, stdout=subprocess.DEVNULL)
    return exe


def main() -> int:
    for path in (BIOS, FS_BASE, KERNEL):
        if not os.path.exists(path):
            print(f"missing {path}; run make all")
            return 2
    if shutil.which("gcc") is None:
        print("linux-io_uring: gcc not found")
        return 2

    work = tempfile.mkdtemp(prefix="ferrum-uring-work-")
    transcript = []
    failures = []
    try:
        exe = os.path.join(work, "io-uring-probe")
        subprocess.run(
            ["gcc", "-static", "-O2", "-pthread", SOURCE, "-o", exe],
            check=True,
        )

        fs = os.path.join(work, "ffs2.img")
        shutil.copyfile(FS_BASE, fs)
        hostfs = build_hostfs()
        subprocess.run(
            [hostfs, "--image", fs, "--put", exe, "/bin/io-uring-probe"],
            check=True, stdout=subprocess.DEVNULL,
        )

        disk = os.path.join(work, "disk.img")
        subprocess.run(
            [
                sys.executable, os.path.join(ROOT, "tools", "mkdisk.py"),
                "--stage1", os.path.join(BUILD, "stage1.bin"),
                "--stage2", os.path.join(BUILD, "stage2.bin"),
                "--kernel", KERNEL, "--fs", fs, "--out", disk,
            ],
            check=True, stdout=subprocess.DEVNULL,
        )

        q = Qemu(disk)
        try:
            q.start()
            boot = q.read_until(rb"ferrum:/# ", 180)
            transcript.append(boot)
            if b"FerrumOS" not in boot:
                failures.append("kernel did not boot")

            q.send("linux /disk/bin/io-uring-probe")
            out = q.read_until(rb"ferrum:/# ", 240)
            transcript.append(out)
            for marker in MARKERS:
                if marker not in out:
                    failures.append("missing " + marker.decode())
            if b"URING-FAIL" in out or b"URING-FAILED" in out:
                failures.append("probe reported a failure")
            if not re.search(rb"linux: pid \d+ exited \(0\)", out):
                failures.append("io_uring probe did not exit 0")

            q.send("shutdown")
            time.sleep(1)
        finally:
            q.stop()
    finally:
        with open(LOG, "wb") as f:
            f.write(b"\n--- step ---\n".join(transcript))
        shutil.rmtree(work, ignore_errors=True)

    for t in transcript:
        sys.stdout.write(t.decode("utf-8", "replace"))
    print()
    print("Linux io_uring test")
    if failures:
        for f in failures:
            print("  FAIL", f)
        print("  RESULT: FAIL")
        print(f"  log: {LOG}")
        return 1
    print("  PASS io_uring_setup 2..4096 entries, SINGLE_MMAP SQ/CQ ring + SQE map, SQPOLL/IOPOLL rejection")
    print("  PASS NOP CQE user_data/result ordering")
    print("  PASS WRITEV/READV real file data at current and explicit offsets")
    print("  PASS FSYNC (IORING_FSYNC_DATASYNC)")
    print("  PASS POLL_ADD readiness and invalid-fd CQE")
    print("  PASS registered files survive close(fd); registered READ_FIXED buffer")
    print("  PASS malformed opcode/flags/fd and enter/register error paths")
    print("  PASS two threads sharing one ring fd submit 16 SQEs")
    print("  PASS fork-shared ring; exec closes the CLOEXEC ring fd and frees its slot")
    print("  PASS 20 setup/close cycles (bounded ring-slot teardown)")
    print("  PASS IORING_ENTER_EXT_ARG relative deadline (-ETIME), nsec carry, "
          "argsz/sigmask validation and temporary sigmask masking an interrupt")
    print("  PASS IORING_REGISTER_FILES_UPDATE/_UPDATE2 in-place slots, -2 skip, "
          "-1 clear, partial count and ENXIO on an unregistered ring")
    print("  PASS IORING_OP_POLL_REMOVE cancel by user_data (-ECANCELED), "
          "ENOENT miss and rejected poll updates")
    print("  PASS io_uring probe exited 0")
    print("  RESULT: PASS")
    print(f"  log: {LOG}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
