#!/usr/bin/env python3
"""Cross-process SCM_RIGHTS probe for the FerrumOS Linux ABI.

Builds tests/linux/xproc_scm.c as a static glibc binary, injects it into a
copy of build/ffs2.img, boots a BIOS disk and runs:

    linux /disk/bin/xproc-scm

PASS requires `XPROC-SCM-OK`, `XPROC-SCM-ALL-OK`, failures=0 and a clean
`linux: pid N exited (0)`.  This is the parent-to-forked-child fd-passing
shape AudioIPC uses; `tests/linux/ipc.c` only covers CLONE_FILES threads.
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
SOURCE = os.path.join(ROOT, "tests", "linux", "xproc_scm.c")
LOG = os.path.join(BUILD, "linux-xproc-scm.log")


class Qemu:
    def __init__(self, image: str):
        self.dir = tempfile.mkdtemp(prefix="ferrum-xproc-")
        self.sock = os.path.join(self.dir, "serial.sock")
        self.image = image
        self.proc = None
        self.ser = None
        self.buf = b""

    def start(self):
        self.proc = subprocess.Popen(
            [
                os.path.join(ROOT, "tools", "qemu-slots",
                             "qemu-system-x86_64"),
                "-M", "pc", "-cpu", "max", "-m", "1024",
                "-drive", f"file={self.image},format=raw,if=ide",
                "-nic", "none", "-display", "none", "-no-reboot",
                "-serial", f"unix:{self.sock},server=on,wait=on",
            ],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            env={**os.environ, "QEMU_SLOTS": "1"},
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
                if self.proc.poll() is not None:
                    raise RuntimeError("QEMU exited before the serial socket")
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

    def send(self, text: str):
        for b in text.encode() + b"\n":
            self.ser.sendall(bytes([b]))
            time.sleep(0.001)

    def stop(self):
        if self.proc is not None and self.proc.poll() is None:
            self.proc.terminate()
            try:
                self.proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                self.proc.kill()
        try:
            self.ser.close()
        except Exception:
            pass
        shutil.rmtree(self.dir, ignore_errors=True)


def build_hostfs() -> str:
    exe = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
    if os.path.exists(exe):
        return exe
    subprocess.run(["cargo", "build", "--release"], cwd=os.path.join(ROOT, "hostfs"),
                   check=True, stdout=subprocess.DEVNULL)
    return exe


def main() -> int:
    for path in (BIOS, FS_BASE, KERNEL):
        if not os.path.exists(path):
            print(f"xproc-scm: missing {path}; run make all")
            return 2
    if shutil.which("gcc") is None:
        print("xproc-scm: gcc not found")
        return 2
    work = tempfile.mkdtemp(prefix="ferrum-xproc-work-")
    transcript = []
    try:
        exe = os.path.join(work, "xproc-scm")
        subprocess.run(
            ["gcc", "-static", "-O2", "-no-pie", SOURCE, "-o", exe],
            check=True)
        fs = os.path.join(work, "ffs2.img")
        shutil.copyfile(FS_BASE, fs)
        subprocess.run([build_hostfs(), "--image", fs, "--put", exe,
                        "/bin/xproc-scm"], check=True,
                       stdout=subprocess.DEVNULL)
        disk = os.path.join(work, "disk.img")
        subprocess.run(
            [
                sys.executable, os.path.join(ROOT, "tools", "mkdisk.py"),
                "--stage1", os.path.join(BUILD, "stage1.bin"),
                "--stage2", os.path.join(BUILD, "stage2.bin"),
                "--kernel", KERNEL, "--fs", fs, "--out", disk,
            ],
            check=True, stdout=subprocess.DEVNULL)
        q = Qemu(disk)
        try:
            q.start()
            boot = q.read_until(rb"ferrum:/# ", 180)
            transcript.append(boot)
            if b"FerrumOS" not in boot:
                print("xproc-scm: kernel did not boot")
                return 1
            q.send("linux /disk/bin/xproc-scm")
            out = q.read_until(rb"ferrum:/# ", 300)
            transcript.append(out)
        finally:
            q.stop()
        text = b"".join(transcript).decode("utf-8", "replace")
        with open(LOG, "w", encoding="utf-8") as f:
            f.write(text)
        if "XPROC-SCM-FAIL" in text:
            line = next(l for l in text.splitlines() if "XPROC-SCM-FAIL" in l)
            print(f"xproc-scm: FAIL {line}")
            print(f"serial: {LOG}")
            return 1
        if "XPROC-SCM-OK" not in text or "XPROC-SCM-ALL-OK" not in text:
            print("xproc-scm: FAIL marker missing")
            print(f"serial: {LOG}")
            return 1
        if not re.search(r"linux: pid \d+ exited \(0\)", text):
            print("xproc-scm: FAIL no clean exit")
            print(f"serial: {LOG}")
            return 1
        print("xproc-scm: PASS parent-to-forked-child SCM_RIGHTS socket fd")
        print(f"serial: {LOG}")
        return 0
    finally:
        shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
