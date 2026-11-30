#!/usr/bin/env python3
"""Pinned intrusive wait-queue gate (BIOS + UEFI, Linux ABI + kernel selftest).

Builds `tests/perf/ipc_waitq.c` as a static glibc probe, injects it into a
scratch FFS2 image, rebuilds the hybrid disk and boots both firmware modes.

Checks:

  * `waitqtest` - kernel queue mechanics: FIFO, middle/head/tail removal,
    duplicate task slots across queues, batch drain and waiter accounting.
  * `waitqprobe gate` - real blocking behaviour: reader wake, multi-waiter
    wake, signal cancellation + reuse, write-before-read lost-wakeup boundary,
    EOF wake, blocked-writer wake (socket + PTY), PTY multi-waiter wake, a
    blocked `accept`, an epoll wait on a listener woken by a later connection,
    and an edge-triggered listener refilled before the next poll.

No timing claim is made here; `tests/perf/ipc_waitq_bench.py` does the
same-boot before/after measurement.
"""
from __future__ import annotations

import argparse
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
STAGE1 = os.path.join(BUILD, "stage1.bin")
STAGE2 = os.path.join(BUILD, "stage2.bin")
EFI = os.path.join(BUILD, "efi-fat.img")
SOURCE = os.path.join(ROOT, "tests", "perf", "ipc_waitq.c")
LOG = os.path.join(BUILD, "waitq.log")

# `waitqtest` prints WAITQ-RESULT before this gate runs and is asserted
# separately; these markers must all appear in the `waitqprobe gate` output.
REQUIRED = (
    b"IPCWAIT-OK GATE READER-WAKE",
    b"IPCWAIT-OK GATE MULTI-WAKE",
    b"IPCWAIT-OK GATE CANCEL-EINTR",
    b"IPCWAIT-OK GATE CANCEL-REUSE-WAKE",
    b"IPCWAIT-OK GATE LOST-WAKE",
    b"IPCWAIT-OK GATE EOF-WAKE",
    b"IPCWAIT-OK GATE WRITER-WAKE",
    b"IPCWAIT-OK GATE PTY-READ-WAKE",
    b"IPCWAIT-OK GATE PTY-MULTI-WAKE",
    b"IPCWAIT-OK GATE PTY-WRITER-WAKE",
    b"IPCWAIT-OK GATE ACCEPT-WAKE",
    b"IPCWAIT-OK GATE ACCEPT-EPOLL-WAKE",
    b"IPCWAIT-OK GATE ACCEPT-EPOLL-ET-REFILL",
    b"IPCWAIT-OK GATE PTY-CANCEL-WAKE",
    b"IPCWAIT-RESULT PASS failures=0",
)


class Qemu:
    def __init__(self, image: str, uefi: bool):
        self.dir = tempfile.mkdtemp(prefix="ferrum-waitq-")
        self.sock = os.path.join(self.dir, "serial.sock")
        self.image = image
        self.uefi = uefi
        self.proc = None
        self.ser = None
        self.buf = b""

    def start(self):
        cmd = [
            "qemu-system-x86_64", "-M", "q35" if self.uefi else "pc",
            "-cpu", "max", "-m", "1024", "-nic", "none", "-display", "none",
            "-no-reboot",
            "-serial", f"unix:{self.sock},server=on,wait=on",
        ]
        if self.uefi:
            ovmf_code = "/usr/share/edk2/x64/OVMF_CODE.4m.fd"
            ovmf_vars = "/usr/share/edk2/x64/OVMF_VARS.4m.fd"
            vars_copy = os.path.join(self.dir, "OVMF_VARS.fd")
            shutil.copyfile(ovmf_vars, vars_copy)
            cmd += [
                "-drive", f"if=pflash,format=raw,unit=0,readonly=on,"
                          f"file={ovmf_code}",
                "-drive", f"if=pflash,format=raw,unit=1,file={vars_copy}",
            ]
        cmd += ["-drive", f"file={self.image},format=raw,if=ide,index=0"]
        self.proc = subprocess.Popen(
            cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        deadline = time.time() + 300
        while time.time() < deadline:
            try:
                s = socket.socket(socket.AF_UNIX)
                s.connect(self.sock)
                s.settimeout(0.05)
                self.ser = s
                return
            except OSError:
                time.sleep(0.05)
        self.stop()
        raise RuntimeError("QEMU serial socket did not appear")

    def read_until(self, pattern, timeout=600):
        buf = self.buf
        self.buf = b""
        end = time.time() + timeout
        while time.time() < end:
            if self.proc.poll() is not None:
                break
            try:
                d = self.ser.recv(65536)
            except socket.timeout:
                d = b""
            if d:
                buf += d
            if re.search(pattern, buf):
                return buf
        return buf

    def send(self, text: str):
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
        # Keep any bytes that arrived after the final echoed newline.  The
        # command starts executing immediately and can print its first lines
        # in the same serial burst; discarding them made the selftest look
        # truncated even though it passed.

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


def make_disk(fs: str, out: str, uefi: bool) -> None:
    cmd = [
        sys.executable, os.path.join(ROOT, "tools", "mkdisk.py"),
        "--stage1", STAGE1, "--stage2", STAGE2, "--kernel", KERNEL,
    ]
    if uefi:
        cmd += ["--efi", EFI]
    cmd += ["--fs", fs, "--out", out]
    subprocess.run(cmd, check=True, stdout=subprocess.DEVNULL)


def run_mode(mode: str, probe: str, transcript: list[bytes],
             failures: list[str]) -> None:
    work = tempfile.mkdtemp(prefix=f"ferrum-waitq-{mode}-",
                            dir=os.environ.get("TEST_TMPDIR") or None)
    try:
        fs = os.path.join(work, "ffs2.img")
        shutil.copyfile(FS_BASE, fs)
        subprocess.run([build_hostfs(), "--image", fs, "--put", probe,
                        "/bin/waitqprobe"], check=True,
                       stdout=subprocess.DEVNULL)
        disk = os.path.join(work, "disk.img")
        make_disk(fs, disk, mode == "uefi")
        q = Qemu(disk, mode == "uefi")
        try:
            q.start()
            boot = q.read_until(rb"ferrum:/# ", 2400)
            transcript.append(f"### {mode} boot\n".encode() + boot)
            if b"FerrumOS" not in boot:
                failures.append(f"{mode}: kernel did not boot")
                return

            q.send("waitqtest")
            out = q.read_until(rb"ferrum:/# ", 120)
            if b"WAITQ-RESULT failures=0" not in out:
                # The shell may print its next prompt before the final serial
                # line is drained.  Read one more prompt without weakening
                # the marker requirement.
                out += q.read_until(rb"ferrum:/# ", 30)
            transcript.append(f"### {mode} waitqtest\n".encode() + out)
            if b"WAITQ-RESULT failures=0" not in out:
                failures.append(f"{mode} waitqtest failed:\n"
                                + out.decode("utf-8", "replace")[-4000:])
            if b"WAITQ-FAIL" in out:
                failures.append(f"{mode} waitqtest reported failures")

            q.send("waitmode pty waitq")
            q.read_until(rb"ferrum:/# ", 30)
            q.send("waitmode unix waitq")
            q.read_until(rb"ferrum:/# ", 30)
            q.send("linux /disk/bin/waitqprobe gate")
            out = q.read_until(rb"ferrum:/# ", 600)
            transcript.append(f"### {mode} gate\n".encode() + out)
            for marker in REQUIRED:
                if marker not in out:
                    failures.append(f"{mode} gate missing {marker.decode()}")
            if b"IPCWAIT-FAIL" in out:
                bad = [ln for ln in out.splitlines() if b"IPCWAIT-FAIL" in ln]
                failures.append(f"{mode} gate failures: {bad[:4]}")
            if not re.search(rb"linux: pid \d+ exited \(0\)", out):
                failures.append(f"{mode} gate process did not exit 0")
            q.send("shutdown")
            time.sleep(1)
        finally:
            q.stop()
    finally:
        shutil.rmtree(work, ignore_errors=True)


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--mode", choices=("bios", "uefi", "both"), default="both")
    a = ap.parse_args()
    for path in (BIOS, FS_BASE, KERNEL, STAGE1, STAGE2):
        if not os.path.exists(path):
            print(f"missing {path}; run make all")
            return 2
    if a.mode in ("uefi", "both") and not os.path.exists(EFI):
        print(f"missing {EFI}; run make all")
        return 2
    if shutil.which("gcc") is None:
        print("waitq: gcc not found")
        return 2

    work = tempfile.mkdtemp(prefix="ferrum-waitq-build-",
                            dir=os.environ.get("TEST_TMPDIR") or None)
    try:
        probe = os.path.join(work, "waitqprobe")
        subprocess.run(["gcc", "-static", "-O2", "-no-pie", SOURCE, "-o", probe],
                       check=True)
        failures: list[str] = []
        transcript: list[bytes] = []
        modes = ("bios", "uefi") if a.mode == "both" else (a.mode,)
        for mode in modes:
            run_mode(mode, probe, transcript, failures)
        with open(LOG, "wb") as f:
            f.write(b"\n--- step ---\n".join(transcript))
    finally:
        shutil.rmtree(work, ignore_errors=True)

    if failures:
        for f in failures:
            print("WAITQ-GATE-FAIL:", f)
        print(f"WAITQ: FAIL (log {LOG})")
        return 1
    print(f"WAITQ: PASS (BIOS + UEFI, queue selftest + wake/cancel gate; log {LOG})")
    return 0


if __name__ == "__main__":
    sys.exit(main())
