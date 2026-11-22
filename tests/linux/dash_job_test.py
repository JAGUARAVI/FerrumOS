#!/usr/bin/env python3
"""FerrumOS interactive `dash -i` job-control test through a real PTY.

Injects a static harness (tests/linux/dash_pty_job.c), the host's dynamic
`dash` plus the in-tree ld.so/libc.so.6 and BusyBox `sleep` into a FerrumFS
copy, boots the BIOS image and runs `linux /disk/bin/dashpty`.

The harness creates a PTY, execve()s `dash -i` as the session leader and then
drives actual terminal job control:

  sleep 30 &
  jobs
  kill %1
  exit

Success requires DASH-PTY-PROMPT, DASH-PTY-JOBS-OK, DASH-PTY-KILL-OK,
DASH-PTY-EXIT status=0, DASH-PTY-RESULT PASS and `linux: pid N exited (0)`.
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
LOG = os.path.join(BUILD, "linux-dash-job.log")
SOURCE = os.path.join(ROOT, "tests", "linux", "dash_pty_job.c")


class Qemu:
    def __init__(self, image: str):
        self.dir = tempfile.mkdtemp(prefix="ferrum-dashjob-")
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

    def read_until(self, pattern, timeout=240.0):
        buf = b""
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


REQUIRED = [
    (rb"DASH-PTY-PROMPT", "interactive prompt did not appear"),
    (rb"DASH-PTY-JOBS-OK", "`jobs` did not list the background sleep job"),
    (rb"DASH-PTY-KILL-OK", "`kill %1` did not report the job as killed"),
    (rb"DASH-PTY-EXIT status=0", "dash did not exit 0"),
    (rb"DASH-PTY-CHECKS prompt=1 echo=1 jobs=1 kill=1 exit=1", "one or more checks failed"),
    (rb"DASH-PTY-RESULT PASS", "harness reported failure"),
]


def main() -> int:
    for path in (BIOS, FS_BASE, KERNEL):
        if not os.path.exists(path):
            print(f"missing {path}; run make all")
            return 2
    if shutil.which("gcc") is None:
        print("linux-dashjob: gcc not found")
        return 2
    dash = shutil.which("dash") or "/usr/bin/dash"
    busybox = "/bin/busybox"
    ld_so = os.path.realpath("/lib64/ld-linux-x86-64.so.2")
    libc = "/lib/x86_64-linux-gnu/libc.so.6"
    for p in (dash, busybox, ld_so, libc):
        if not os.path.exists(p):
            print(f"linux-dashjob: missing {p}")
            return 2

    work = tempfile.mkdtemp(prefix="ferrum-dashjob-work-")
    transcript = []
    failures = []
    try:
        harness = os.path.join(work, "dashpty")
        subprocess.run(
            ["gcc", "-static", "-O2", "-no-pie", SOURCE, "-o", harness, "-lutil"],
            check=True,
        )
        fs = os.path.join(work, "ferrumfs.img")
        shutil.copyfile(FS_BASE, fs)
        hostfs = build_hostfs()
        puts = [
            (harness, "/bin/dashpty"),
            (dash, "/bin/dash"),
            (ld_so, "/lib64/ld-linux-x86-64.so.2"),
            (libc, "/lib/libc.so.6"),
            (busybox, "/bin/sleep"),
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
            boot = q.read_until(rb"ferrum:/# ", 90)
            transcript.append(boot)
            if b"FerrumOS" not in boot:
                failures.append("kernel did not boot")

            q.send("linux /disk/bin/dashpty")
            out = q.read_until(rb"ferrum:/# ", 300)
            transcript.append(out)
            for pattern, why in REQUIRED:
                if not re.search(pattern, out):
                    failures.append(why)
            if not re.search(rb"linux: pid \d+ exited \(0\)", out):
                failures.append("dashpty did not exit 0")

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
    print("Linux interactive dash job-control test (PTY)")
    if failures:
        for f in failures:
            print("  FAIL", f)
        print("  RESULT: FAIL")
        print(f"  log: {LOG}")
        return 1
    print("  PASS dash -i prompt on a PTY")
    print("  PASS `sleep 30 &` background job + `jobs` listing")
    print("  PASS `kill %1` and job reaping")
    print("  PASS `exit` status 0")
    print("  RESULT: PASS")
    print(f"  log: {LOG}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
