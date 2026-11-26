#!/usr/bin/env python3
"""Focused AF_UNIX + epoll edge-trigger wakeup probe (Gecko IPC shape).

Builds tests/linux/ipc_et_probe.c as a static glibc binary, injects it into a
copy of the FFS2 image, boots the BIOS disk image under QEMU TCG and runs
`linux /disk/bin/ipcetprobe`.  It exists because Firefox's IPC channel
registers its transport with `EPOLLIN|EPOLLRDHUP|EPOLLET` and the local-page
e10s stall is indistinguishable from a missed edge wakeup.

This is a diagnostic/focused gate: it must not replace `make test-linux-xproc`
(the real cross-process memfd+SCM_RIGHTS proof), but it runs in ~1 minute so a
kernel change can be measured without a 10-15 minute Firefox run.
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
LOG = os.path.join(BUILD, "linux-ipc-et.log")
SOURCE = os.path.join(ROOT, "tests", "linux", "ipc_et_probe.c")

REQUIRED = [
    (rb"ET-OK ET-EPOLL-CREATE", "epoll_create1 failed"),
    (rb"ET-OK ET-ADD", "epoll_ctl(ADD) with EPOLLIN|EPOLLRDHUP|EPOLLET failed"),
    (rb"ET-OK ET-LEVEL-EMPTY", "an idle ET source reported readiness"),
    (rb"ET-OK ET-ADD-WAKE", "the first write did not wake an EPOLLET watcher"),
    (rb"ET-OK ET-ADD-WAKE-NO-RDHUP", "EPOLLRDHUP set while the peer is open"),
    (rb"ET-OK ET-NO-SPIN", "an undrained ET source re-reported without a new edge"),
    (rb"ET-OK ET-DRAIN-REARM", "a drain + new write did not produce a new edge"),
    (rb"ET-OK ET-SEQPACKET-BOUNDARY", "SOCK_SEQPACKET message boundary lost"),
    (rb"ET-OK ET-PEER-CLOSE-RDHUP", "peer close did not report EPOLLRDHUP"),
    (rb"ET-OK ET-BLOCK-TO-WAKE", "a blocked epoll_wait was not woken by a writer"),
    (rb"ET-OK ET-RECV-UNBLOCKS", "a blocked recv was not woken by a writer"),
    (rb"ET-RESULT PASS", "probe reported failures"),
]


class Qemu:
    def __init__(self, image: str):
        self.dir = tempfile.mkdtemp(prefix="ferrum-ipcet-")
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
                raise RuntimeError(f"serial echo timeout after {text!r}")
        self.buf = b""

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


def build_probe() -> str:
    exe = os.path.join(BUILD, "diskbin", "ipcetprobe")
    if (os.path.exists(exe)
            and os.path.getmtime(exe) >= os.path.getmtime(SOURCE)):
        return exe
    os.makedirs(os.path.dirname(exe), exist_ok=True)
    subprocess.run(["gcc", "-O1", "-static", "-pthread", "-no-pie", SOURCE,
                    "-o", exe], check=True)
    return exe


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
            print(f"ipc-et: missing {path}; run make", file=sys.stderr)
            return 2
    probe = build_probe()
    hostfs = build_hostfs()
    work = tempfile.mkdtemp(prefix="ferrum-ipcet-img-")
    fs = os.path.join(work, "ffs2.img")
    subprocess.run(["cp", "--sparse=always", "--reflink=auto", FS_BASE, fs],
                   check=True)
    subprocess.run([hostfs, "--image", fs, "--put", probe,
                    "/bin/ipcetprobe"], check=True,
                   stdout=subprocess.DEVNULL)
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
    log = bytearray()
    try:
        q.start()
        boot = q.read_until(rb"ferrum:.*[#$>] ?$", 300)
        log += boot
        if b"FerrumOS" not in boot:
            print("ipc-et: no guest banner", file=sys.stderr)
            print(boot.decode("utf-8", "replace")[-4000:])
            return 2
        q.send("linux /disk/bin/ipcetprobe")
        out = q.read_until(rb"ferrum:/# ", 180)
        log += out
        q.send("shutdown")
        time.sleep(1)
    finally:
        q.stop()
        shutil.rmtree(work, ignore_errors=True)
    with open(LOG, "wb") as f:
        f.write(log)
    text = log.decode("utf-8", "replace")
    missing = [why for pat, why in REQUIRED if not re.search(pat, log)]
    fails = re.findall(r"ET-FAIL [^\n]*", text)
    print(f"ipc-et: log {LOG}")
    if fails:
        for line in fails:
            print("  " + line)
    if missing:
        for why in missing:
            print(f"  MISSING: {why}")
        print("RESULT: FAIL")
        return 1
    print("RESULT: PASS")
    return 0


if __name__ == "__main__":
    sys.exit(main())
