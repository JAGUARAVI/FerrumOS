#!/usr/bin/env python3
"""Focused FerrumOS security ABI probe (setfsuid, capabilities, keyrings).

Boots the BIOS image with ``tests/linux/sec_probe.c`` injected as
``/disk/bin/secprobe`` and requires every ``SEC-*`` marker plus a clean exit.
This is the fast loop for the probe that ``tests/linux/abi_test.py`` also runs
as part of ``make test-linux``; it does not replace the full ABI suite.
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
LOG = os.path.join(BUILD, "secabi.log")

MARKERS = (
    b"SEC-FSUID-OK",
    b"SEC-CAP-OK",
    b"SEC-CAP-EXEC-CHILD-OK",
    b"SEC-CAP-EXEC-OK",
    b"SEC-KEY-OK",
    b"SEC-KEY-QUOTA-OK",
    b"SEC-ABSENT-OK",
    b"SEC-SECCOMP-OK",
    b"SEC-PROBE-OK",
)


class Qemu:
    def __init__(self, image: str, extra=()):
        self.dir = tempfile.mkdtemp(prefix="ferrum-secabi-")
        self.sock = os.path.join(self.dir, "serial.sock")
        self.image = image
        self.extra = list(extra)
        self.proc = None
        self.ser = None
        self.buf = b""

    def start(self):
        args = [
            "qemu-system-x86_64", "-M", "pc", "-cpu", "max", "-m",
            os.environ.get("FERRUM_TEST_MEMORY", "1024"),
            "-drive", f"file={self.image},format=raw,if=ide,index=0",
            "-nic", "none", "-display", "none", "-no-reboot",
            "-serial", f"unix:{self.sock},server=on,wait=on",
        ]
        for index, path in self.extra:
            args.extend(["-drive", f"file={path},format=raw,if=ide,index={index}"])
        self.proc = subprocess.Popen(
            args,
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

    def read_until(self, pattern, timeout=300.0):
        buf = self.buf
        self.buf = b""
        end = time.time() + timeout
        while time.time() < end:
            try:
                d = self.ser.recv(65536)
                if d:
                    buf += d
                elif self.proc.poll() is not None:
                    break
            except socket.timeout:
                pass
            except OSError:
                break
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
                raise RuntimeError(f"serial echo timeout after {text!r}")
            if ch == 0x0a:
                nl = self.buf.find(b"\n", start)
                if nl >= 0:
                    self.buf = self.buf[nl + 1:]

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
    work = tempfile.mkdtemp(prefix="ferrum-secabi-work-")
    transcript = []
    failures = []
    q = None
    try:
        src = os.environ.get("SECABI_PROBE_SRC", os.path.join(ROOT, "tests", "linux", "sec_probe.c"))
        guest = os.environ.get("SECABI_GUEST_PATH", "/bin/secprobe")
        probe = os.path.join(work, "probe")
        subprocess.run(
            ["gcc", "-static", "-O2", "-no-pie", "-pthread", "-Wall", src, "-o", probe],
            check=True,
        )
        fs = os.path.join(work, "ferrumfs.img")
        shutil.copyfile(FS_BASE, fs)
        hostfs = build_hostfs()
        subprocess.run([hostfs, "--image", fs, "--put", probe, guest],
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
        extra = []
        ffs2 = None
        if os.environ.get("SECABI_FFS2"):
            mkfs = os.path.join(ROOT, "build", "ffs2", "target", "release", "ffs2-mkfs")
            if not os.path.exists(mkfs):
                mkfs = os.path.join(ROOT, "ffs2", "target", "release", "ffs2-mkfs")
            ffs2 = os.path.join(work, "pcache.img")
            subprocess.run([mkfs, "--size-mb", "128", "--label", "PCACHE", "--out", ffs2],
                           check=True, stdout=subprocess.DEVNULL)
            extra.append((1, ffs2))
        q = Qemu(disk, extra)
        q.start()
        boot = q.read_until(rb"ferrum:/# ", 240)
        transcript.append(boot)
        if b"FerrumOS" not in boot:
            failures.append("kernel did not boot")
        if ffs2 is not None:
            q.send("mkdir /mnt")
            q.read_until(rb"ferrum:/# ", 60)
            q.send("mount ffs2 ata0s /mnt/pc")
            mnt = q.read_until(rb"ferrum:/# ", 120)
            transcript.append(mnt)
            if b"ferrumfs2" not in mnt:
                failures.append("FFS2 pagecache volume did not mount")
        cmd = os.environ.get("SECABI_CMD", "linux " + guest.replace("/bin/", "/disk/bin/"))
        args = os.environ.get("SECABI_ARGS")
        if args:
            cmd += " " + args
        q.send(cmd)
        out = q.read_until(rb"ferrum:/# ", int(os.environ.get("SECABI_TIMEOUT", "300")))
        transcript.append(out)
        default_cmd = "linux " + guest.replace("/bin/", "/disk/bin/")
        for marker in MARKERS if cmd == default_cmd else ():
            if marker not in out:
                failures.append("security probe: " + marker.decode() + " missing")
        if cmd == default_cmd:
            if b"SEC-FAIL" in out or b"SEC-PROBE-FAILED" in out:
                failures.append("security probe reported a failure")
            if not re.search(rb"linux: pid \d+ exited \(0\)", out):
                failures.append("security probe did not exit 0")
        q.send("shutdown")
        time.sleep(1)
    finally:
        if q is not None:
            q.stop()
        with open(LOG, "wb") as f:
            f.write(b"\n--- step ---\n".join(transcript))
        shutil.rmtree(work, ignore_errors=True)

    for t in transcript:
        sys.stdout.write(t.decode("utf-8", "replace"))
    print()
    print("Security ABI probe")
    if failures:
        for f in failures:
            print("  FAIL", f)
        print("  RESULT: FAIL")
        print(f"  log: {LOG}")
        return 1
    print("  PASS setfsuid/setfsgid: per-thread VFS identity, return-value rules, CAP gate")
    print("  PASS capabilities: capget/capset v1-v3, transition rules, bounding/ambient, fork/exec")
    print("  PASS keyrings: user/keyring types, permissions, quota, revoke/invalidate, cleanup")
    print("  PASS absent facilities return ENOSYS/EOPNOTSUPP, never a fake success")
    print("  PASS seccomp TSYNC group install and diverged-TID return")
    print("  RESULT: PASS")
    print(f"  log: {LOG}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
