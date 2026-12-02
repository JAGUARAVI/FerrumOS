#!/usr/bin/env python3
"""Focused perf_event_open gate for FerrumOS, BIOS and UEFI.

Builds the static glibc `perf_probe.c`, injects it into a scratch FFS2 image,
builds a hybrid disk and runs only that probe under QEMU TCG in both firmware
modes.  The probe proves software counters advance/freeze/reset, read formats
and groups, inheritance, exact validation errors, CLOEXEC/exec lifetime and
that mmap is honestly EOPNOTSUPP for the counting-only subset.  On this TCG
bench CPUID leaf 0xA reports no PMU, so a hardware event must return ENOENT.

Usage: python3 tests/linux/perf_test.py [--mode bios|uefi|both]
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

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from abi_test import build_hostfs  # noqa: E402

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
BUILD = os.path.join(ROOT, "build")
BIOS = os.path.join(BUILD, "ferrum-bios.img")
FS_BASE = os.path.join(BUILD, "ffs2.img")
KERNEL = os.path.join(BUILD, "kernel.bin")
STAGE1 = os.path.join(BUILD, "stage1.bin")
STAGE2 = os.path.join(BUILD, "stage2.bin")
EFI = os.path.join(BUILD, "efi-fat.img")
SOURCE = os.path.join(ROOT, "tests", "linux", "perf_probe.c")
SOURCE_ENOSYS = os.path.join(ROOT, "tests", "linux", "enosys_probe.c")

MARKERS = (
    b"PERF-OPEN-OK", b"PERF-COUNT-OK", b"PERF-ENABLE-OK",
    b"PERF-RESET-OK", b"PERF-FORMAT-OK", b"PERF-ID-OK",
    b"PERF-FAULTS-OK", b"PERF-SWITCH-OK", b"PERF-CPU-OK",
    b"PERF-GROUP-OK", b"PERF-INHERIT-OK", b"PERF-ERROR-OK",
    b"PERF-HW-ABSENT-OK", b"PERF-HW-ABSENT-RAW-OK",
    b"PERF-MMAP-UNSUPPORTED", b"PERF-POLL-OK", b"PERF-CLOEXEC-OK",
    b"PERF-EXEC-CLOSED-OK", b"PERF-EXEC-OPEN-OK", b"PERF-OK",
)
BAD = (b"PERF-FAIL", b"PERF-FAILED")


class Qemu:
    def __init__(self, image: str, uefi: bool):
        self.dir = tempfile.mkdtemp(prefix="ferrum-perf-",
                                    dir=os.environ.get("TEST_TMPDIR") or None)
        self.sock = os.path.join(self.dir, "serial.sock")
        self.image = image
        self.uefi = uefi
        self.proc = None
        self.ser = None
        self.buf = b""

    def start(self):
        cmd = [
            "qemu-system-x86_64", "-M", "q35" if self.uefi else "pc",
            "-cpu", "max", "-m", "1024", "-nic", "none",
            "-display", "none", "-no-reboot",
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

    def read_until(self, pattern, timeout=2400):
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
        time.sleep(0.3)
        self.ser.sendall(text.encode() + b"\r")

    def stop(self):
        if self.proc and self.proc.poll() is None:
            self.proc.terminate()
            try:
                self.proc.wait(5)
            except subprocess.TimeoutExpired:
                self.proc.kill()
        shutil.rmtree(self.dir, ignore_errors=True)


def make_disk(fs: str, out: str, uefi: bool) -> None:
    cmd = [
        sys.executable, os.path.join(ROOT, "tools", "mkdisk.py"),
        "--stage1", STAGE1, "--stage2", STAGE2, "--kernel", KERNEL,
    ]
    if uefi:
        cmd += ["--efi", EFI]
    cmd += ["--fs", fs, "--out", out]
    subprocess.run(cmd, check=True, stdout=subprocess.DEVNULL)


def run_mode(mode: str, exes: dict[str, str], transcript: list[bytes],
             failures: list[str]) -> None:
    work = tempfile.mkdtemp(prefix=f"ferrum-perf-{mode}-",
                            dir=os.environ.get("TEST_TMPDIR") or None)
    try:
        fs = os.path.join(work, "ffs2.img")
        shutil.copyfile(FS_BASE, fs)
        hostfs = build_hostfs()
        for exe, guest in exes.items():
            subprocess.run([hostfs, "--image", fs, "--put", exe, guest],
                           check=True, stdout=subprocess.DEVNULL)
        disk = os.path.join(work, "disk.img")
        make_disk(fs, disk, mode == "uefi")

        q = Qemu(disk, uefi=(mode == "uefi"))
        try:
            q.start()
            boot = q.read_until(rb"ferrum:/# ", 2400)
            transcript.append(f"### {mode} boot\n".encode() + boot)
            if b"FerrumOS" not in boot:
                failures.append(f"{mode}: kernel did not boot")
                return
            q.send("linux /disk/bin/perf-probe")
            out = q.read_until(rb"ferrum:/# ", 1800)
            transcript.append(f"### {mode} perf-probe\n".encode() + out)
            for marker in MARKERS:
                if marker not in out:
                    failures.append(
                        f"{mode}: missing {marker.decode()}; got:\n"
                        + out.decode("utf-8", "replace")[-5000:])
            for marker in BAD:
                if marker in out:
                    failures.append(
                        f"{mode}: {marker.decode()} present; got:\n"
                        + out.decode("utf-8", "replace")[-5000:])
            if not re.search(rb"linux: pid \d+ exited \(0\)", out):
                failures.append(f"{mode}: probe did not exit 0")

            # The old ENOSYS classification probe must still pass after perf
            # became a live facility (it no longer asserts ENOSYS for 298).
            q.send("linux /disk/bin/enosys-probe")
            en = q.read_until(rb"ferrum:/# ", 900)
            transcript.append(f"### {mode} enosys-probe\n".encode() + en)
            if b"ENOSYS-OK" not in en:
                failures.append(
                    f"{mode}: ENOSYS-OK missing; got:\n"
                    + en.decode("utf-8", "replace")[-4000:])
            if b"ENOSYS-FAIL" in en:
                failures.append(
                    f"{mode}: ENOSYS-FAIL present; got:\n"
                    + en.decode("utf-8", "replace")[-4000:])
            if not re.search(rb"linux: pid \d+ exited \(0\)", en):
                failures.append(f"{mode}: enosys-probe did not exit 0")
        finally:
            q.stop()
    finally:
        shutil.rmtree(work, ignore_errors=True)


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--mode", choices=("bios", "uefi", "both"), default="both")
    args = ap.parse_args()
    for path in (BIOS, FS_BASE, KERNEL, STAGE1, STAGE2):
        if not os.path.exists(path):
            print(f"missing {path}; run make all")
            return 2
    if shutil.which("gcc") is None:
        print("perf gate: gcc not found")
        return 2
    work = tempfile.mkdtemp(prefix="ferrum-perf-build-")
    transcript: list[bytes] = []
    failures: list[str] = []
    try:
        exe = os.path.join(work, "perf-probe")
        subprocess.run(["gcc", "-static", "-O2", SOURCE, "-o", exe],
                       check=True)
        enosys = os.path.join(work, "enosys-probe")
        subprocess.run(["gcc", "-static", "-O2", SOURCE_ENOSYS, "-o", enosys],
                       check=True)
        exes = {exe: "/bin/perf-probe", enosys: "/bin/enosys-probe"}
        modes = ("bios", "uefi") if args.mode == "both" else (args.mode,)
        for mode in modes:
            run_mode(mode, exes, transcript, failures)
    finally:
        shutil.rmtree(work, ignore_errors=True)
        log = os.path.join(BUILD, "linux-perf.log")
        with open(log, "wb") as f:
            for part in transcript:
                f.write(part)
                if not part.endswith(b"\n"):
                    f.write(b"\n")
        print(f"perf gate log: {log}")
    if failures:
        print("PERF-GATE-FAIL")
        for f in failures:
            print(" - " + f)
        return 1
    print("PERF-GATE-PASS")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
