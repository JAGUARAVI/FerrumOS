#!/usr/bin/env python3
"""FerrumOS dynamic-PIE execve + dash shell gate.

Injects the host `/usr/bin/dash` (PIE, PT_INTERP), the in-tree glibc
ld-linux-x86-64.so.2 and libc.so.6, plus static BusyBox applet copies into a
FerrumFS image.  A static launcher (tests/linux/exec_dash.c) is the only task
started by the FerrumOS shell; it execve()s dash, so the kernel must:

  * load a PIE ET_DYN main image through PT_INTERP at the low window,
  * map ld.so at 0x600000 and set AT_BASE/AT_PHDR/AT_ENTRY,
  * preserve fds and pass argv/envp (with LD_LIBRARY_PATH) to ld.so,
  * support dash's fork/pipe/dup2/wait/signal traffic.

Expected serial markers: DASH-START, "hi", DASH-PIPE-OK,
DASH-REDIR-DATA, DASH-EXTERNAL-OK and `linux: pid N exited (0)`.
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
LOG = os.path.join(BUILD, "linux-dash.log")


class Qemu:
    def __init__(self, image: str):
        self.dir = tempfile.mkdtemp(prefix="ferrum-dash-")
        self.sock = os.path.join(self.dir, "serial.sock")
        self.image = image
        self.proc = None
        self.ser = None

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

    def read_until(self, pattern, timeout=600.0):
        buf = b""
        end = time.time() + timeout
        while time.time() < end:
            try:
                d = self.ser.recv(65536)
                if d:
                    buf += d
                    if os.environ.get("FERRUM_STREAM") == "1":
                        sys.stdout.write(d.decode("utf-8", "replace"))
                        sys.stdout.flush()
            except socket.timeout:
                pass
            if re.search(pattern, buf):
                return buf
        return buf

    def send(self, text):
        self.ser.sendall(text.encode() + b"\n")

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
        print("linux-dash: gcc not found")
        return 2
    dash = shutil.which("dash") or "/usr/bin/dash"
    busybox = "/bin/busybox"
    ld_so = os.path.realpath("/lib64/ld-linux-x86-64.so.2")
    libc = "/lib/x86_64-linux-gnu/libc.so.6"
    for p in (dash, busybox, ld_so, libc):
        if not os.path.exists(p):
            print(f"linux-dash: missing {p}")
            return 2

    work = tempfile.mkdtemp(prefix="ferrum-dash-work-")
    transcript = []
    failures = []
    try:
        launcher = os.path.join(work, "exec-dash")
        subprocess.run(
            ["gcc", "-static", "-O2", "-no-pie",
             os.path.join(ROOT, "tests", "linux", "exec_dash.c"), "-o", launcher],
            check=True,
        )
        fs = os.path.join(work, "ferrumfs.img")
        shutil.copyfile(FS_BASE, fs)
        hostfs = build_hostfs()
        puts = [
            (launcher, "/bin/exec-dash"),
            (dash, "/bin/dash"),
            (ld_so, "/lib64/ld-linux-x86-64.so.2"),
            (libc, "/lib/libc.so.6"),
            (busybox, "/bin/busybox"),
            (busybox, "/bin/cat"),
            (busybox, "/bin/echo"),
            (busybox, "/bin/true"),
            (os.environ.get("DASH_SCRIPT",
                            os.path.join(ROOT, "tests", "linux", "dash.sh")),
             "/dash.sh"),
        ]
        for host, guest in puts:
            subprocess.run([hostfs, "--image", fs, "--put", host, guest],
                           check=True, stdout=subprocess.DEVNULL)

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
            boot = q.read_until(rb"ferrum:/# ", 120)
            transcript.append(boot)
            if b"FerrumOS" not in boot:
                failures.append("kernel did not boot")

            q.send("linux /disk/bin/exec-dash")
            out = q.read_until(rb"ferrum:/# ", 900)
            transcript.append(out)
            for marker in (b"DASH-START", b"DASH-PIPE-OK", b"DASH-REDIR-DATA",
                           b"DASH-EXTERNAL-OK"):
                if marker not in out:
                    failures.append(f"dash gate missing {marker.decode()}")
            if b"\r\nhi" not in out and b"\nhi" not in out:
                failures.append("dash pipeline did not produce 'hi'")
            if not re.search(rb"linux: pid \d+ exited \(0\)", out):
                failures.append("dash launcher did not exit 0")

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
    print("Linux dash / dynamic execve test")
    if failures:
        for f in failures:
            print("  FAIL", f)
        print("  RESULT: FAIL")
        print(f"  log: {LOG}")
        return 1
    print("  PASS static launcher execve()s PIE dash via in-tree ld.so")
    print("  PASS dash pipeline, redirection and external BusyBox applet")
    print("  PASS dash exits 0")
    print("  RESULT: PASS")
    print(f"  log: {LOG}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
