#!/usr/bin/env python3
"""End-to-end pthread test for the FerrumOS Linux x86_64 ABI.

Builds a static glibc binary from tests/linux/pthreads.c, injects it into a
copy of the FerrumFS image, boots the BIOS disk image under QEMU (TCG) and
runs `linux /disk/bin/pthreads`.  The program creates four threads that share
an address space and fds through clone(2), synchronise with a pthread
mutex/condvar (futex), atomically increment a counter 10000 times each, and
join.  Success requires:

    THREADS-GATE 4
    THREADS-OK 40000
    CONDVAR-OK 4

and `linux: pid N exited (0)`.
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
FS_BASE = os.path.join(BUILD, "ferrumfs.img")
KERNEL = os.path.join(BUILD, "kernel.bin")
LOG = os.path.join(BUILD, "linux-threads.log")
SOURCE = os.path.join(ROOT, "tests", "linux", "pthreads.c")


class Qemu:
    def __init__(self, image: str):
        self.dir = tempfile.mkdtemp(prefix="ferrum-threads-")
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

    def read_until(self, pattern, timeout=120.0):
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
        # Echo-synchronised input: a starved TCG guest drops a burst that
        # overruns the 16550 FIFO.  Wait for each byte's echo before the next.
        for ch in (text + "\n").encode():
            start = len(self.buf)
            self.ser.sendall(bytes([ch]))
            want = b"\n" if ch == 0x0a else bytes([ch])
            deadline = time.time() + 60.0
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
        print("linux-threads: gcc not found")
        return 2

    work = tempfile.mkdtemp(prefix="ferrum-threads-work-")
    transcript = []
    failures = []
    try:
        exe = os.path.join(work, "pthreads")
        subprocess.run(
            ["gcc", "-static", "-O2", "-pthread", SOURCE, "-o", exe],
            check=True,
        )

        fs = os.path.join(work, "ferrumfs.img")
        shutil.copyfile(FS_BASE, fs)
        hostfs = build_hostfs()
        subprocess.run(
            [hostfs, "--image", fs, "--put", exe, "/bin/pthreads"],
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

            q.send("linux /disk/bin/pthreads")
            out = q.read_until(rb"ferrum:/# ", 180)
            transcript.append(out)
            if b"THREADS-GATE 4" not in out:
                failures.append("thread gate did not complete")
            if not re.search(rb"TID-OK pid=\d+ tids=\d+,\d+,\d+,\d+", out):
                failures.append("thread TIDs missing or not distinct from pid")
            if b"THREADS-OK 40000" not in out:
                failures.append("atomic counter total is not 40000")
            if b"TLS-OK" not in out:
                failures.append("per-thread FS base/TLS did not survive switches")
            if b"CONDVAR-OK 4" not in out:
                failures.append("condvar round did not complete")
            if b"TIMEDWAIT-OK" not in out:
                failures.append("condvar timed wait did not return ETIMEDOUT")
            if not re.search(rb"linux: pid \d+ exited \(0\)", out):
                failures.append("pthreads process did not exit 0")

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
    print("Linux pthread test")
    if failures:
        for f in failures:
            print("  FAIL", f)
        print("  RESULT: FAIL")
        print(f"  log: {LOG}")
        return 1
    print("  PASS clone(2) with CLONE_VM|CLONE_FILES|CLONE_THREAD|CLONE_SETTLS")
    print("  PASS distinct per-thread TIDs and shared pid (gettid)")
    print("  PASS per-thread FS base/TLS restored across context switches")
    print("  PASS pthread mutex/condvar (futex wait/wake/broadcast)")
    print("  PASS absolute futex timeout (pthread_cond_timedwait)")
    print("  PASS 4 threads x 10000 atomic increments joined (40000)")
    print("  PASS pthreads exited 0")
    print("  RESULT: PASS")
    print(f"  log: {LOG}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
