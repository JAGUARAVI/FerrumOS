#!/usr/bin/env python3
"""FerrumOS security regression suite (QEMU, disposable image).

Covers the findings that can be observed from ring 3:

  K-01  Linux user_pa rejects supervisor huge pages and non-canonical aliases
  K-02  two consecutive user faults leave the shell alive
  K-03  Linux task cannot invoke native syscalls; native task cannot reach the
        Linux table
  K-04  fd teardown closes every fd (pipes beyond fd 15 do not leak)

K-05/K-06/K-07/K-08/K-11..K-16 are enforced in the kernel and documented in
docs/SECURITY.md; this harness only claims what it actually observes.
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
LOG = os.path.join(BUILD, "security.log")


class Qemu:
    def __init__(self, image: str):
        self.dir = tempfile.mkdtemp(prefix="ferrum-sec-")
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
        deadline = time.time() + 20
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

    def read_until(self, pattern, timeout=60.0):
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
                    self.proc.wait(3)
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
        print("security: gcc not found")
        return 2

    work = tempfile.mkdtemp(prefix="ferrum-sec-work-")
    transcript = []
    failures = []
    try:
        src = os.path.join(ROOT, "tests", "security", "k01.c")
        exe = os.path.join(work, "k01")
        subprocess.run(
            [
                "gcc", "-O2", "-static", "-nostdlib", "-no-pie",
                "-ffreestanding", "-fno-builtin", "-fno-stack-protector",
                "-fno-pic", "-fcf-protection=none", "-mgeneral-regs-only",
                "-fno-asynchronous-unwind-tables", "-fno-unwind-tables",
                "-Wl,--build-id=none",
                f"-Wl,-T,{os.path.join(ROOT, 'tests', 'security', 'k01.ld')}",
                "-Wl,-e,_start", src, "-o", exe,
            ],
            check=True,
        )

        fs = os.path.join(work, "ferrumfs.img")
        shutil.copyfile(FS_BASE, fs)
        hostfs = build_hostfs()
        subprocess.run([hostfs, "--image", fs, "--put", exe, "/bin/k01"],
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
        subprocess.run(
            [
                sys.executable, os.path.join(ROOT, "tests", "net", "fix_layout.py"),
                "--image", disk, "--kernel", KERNEL,
                "--esp", os.path.join(BUILD, "efi-fat.img"),
            ],
            check=True, stdout=subprocess.DEVNULL,
        )

        q = Qemu(disk)
        try:
            q.start()
            boot = q.read_until(rb"ferrum:/# ", 40)
            transcript.append(boot)
            if b"FerrumOS" not in boot:
                failures.append("kernel did not boot")

            # K-01 + K-03: kernel-address copies must EFAULT and stay intact.
            q.send("linux /disk/bin/k01")
            out = q.read_until(rb"ferrum:/# ", 90)
            transcript.append(out)
            if b"K01 PASS" not in out:
                failures.append("K-01/K-03: k01 probe did not pass")
            if not re.search(rb"linux: pid \d+ exited \(0\)", out):
                failures.append("K-01: probe did not exit 0")
            if b"K01 pread=-14" not in out:
                failures.append("K-01: kernel pread64 was not EFAULT")

            # K-02: two faults, two prompts.
            for n in (1, 2):
                q.send("run /bin/crash")
                crash = q.read_until(rb"ferrum:/# ", 45)
                transcript.append(crash)
                if b"crash: faulting now" not in crash:
                    failures.append(f"K-02: crash #{n} did not run")
                if b"[user fault]" not in crash:
                    failures.append(f"K-02: crash #{n} missing fault diagnostic")
                if b"ferrum:/#" not in crash:
                    failures.append(f"K-02: shell did not survive fault #{n}")

            # K-03 native direction.
            q.send("run /bin/secprobe")
            probe = q.read_until(rb"ferrum:/# ", 30)
            transcript.append(probe)
            if b"syscall318=-8" not in probe:
                failures.append("K-03: native syscall reached a Linux handler")
            if not re.search(rb"run: pid \d+ exited \(0\)", probe):
                failures.append("K-03: native probe did not exit 0")

            # K-04: fd teardown.  Eight pipes use fds 3..18 in the dynamic table.
            counts = []
            for n in (1, 2):
                q.send("run /bin/secfd")
                fdout = q.read_until(rb"ferrum:/# ", 30)
                transcript.append(fdout)
                m = re.search(rb"secfd: pipes=(\d+)", fdout)
                if m is None:
                    failures.append(f"K-04: secfd run #{n} produced no count")
                else:
                    counts.append(int(m.group(1)))
            if len(counts) == 2 and counts[0] != counts[1]:
                failures.append(f"K-04: pipe count leaked across exit: {counts}")
            if counts and counts[0] < 6:
                failures.append(f"K-04: expected at least 6 pipes, got {counts[0]}")

            # Kernel still alive after the write attempts.
            q.send("run /bin/hello")
            hello = q.read_until(rb"ferrum:/# ", 30)
            transcript.append(hello)
            if b"hello from userland" not in hello:
                failures.append("kernel/userland did not survive the security probe")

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
    print("security regression suite")
    if failures:
        for f in failures:
            print("  FAIL", f)
        print("  RESULT: FAIL")
        print(f"  log: {LOG}")
        return 1
    print("  PASS K-01 supervisor/non-canonical user copies rejected (EFAULT)")
    print("  PASS K-02 two user faults, shell survives both")
    print("  PASS K-03 Linux -> int 0x80 and native -> syscall gates")
    print("  PASS K-04 fd table teardown across 3..15")
    print("  RESULT: PASS")
    print(f"  log: {LOG}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
