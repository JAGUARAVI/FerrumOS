#!/usr/bin/env python3
"""Cross-process MAP_SHARED memfd coherence (BIOS + UEFI).

Why this exists: `tests/linux/ipc.c` maps one memfd twice *inside one
process* -- both views are resolved by the same `memfd::page_for()` lookup, so
they agree even if the kernel gave a different physical page to each address
space.  `tests/linux/xproc_memfd.c` uses two real processes but each side maps
only after the other has finished writing.

The compositor case is the opposite: the UI process creates the buffer and
keeps its mapping live while a content process writes it.  A private-copy
`mmap(MAP_SHARED)` produces a blank window with no error anywhere.  This test
builds `tests/linux/shm_xproc.c` and runs it as `/bin/shmx` on BIOS and UEFI.

Required markers (each is a real cross-process page-coherence assertion):

    SHMX-OK T1-SEE-PARENT           child reads the parent's pages
    SHMX-OK T1-SEE-CHILD            parent re-reads its *pre-fork* mapping
                                    and sees the child's overwrite
    SHMX-OK T2-OLD-RANGE-SEE-PARENT child that mapped before the grow
    SHMX-OK T2-SEE-POST-GROW-WRITE  sees the writer's post-grow bytes
    SHMX-OK T3-MAP-BEFORE-WRITE-IS-ZERO  a fresh shared map reads zeros
    SHMX-OK T3-SEE-PARENT-LATER     child's earlier mapping sees the parent's
                                    later write
    SHMX-OK T4-PARENT-SAW-CHILD     pre-faulted pages are not COW-copied by
                                    fork
    SHMX: PASS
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
UEFI = os.path.join(BUILD, "ferrum-uefi.img")
FS_BASE = os.path.join(BUILD, "ffs2.img")
KERNEL = os.path.join(BUILD, "kernel.bin")
LOG = os.path.join(BUILD, "linux-shm-xproc.log")
SOURCE = os.path.join(ROOT, "tests", "linux", "shm_xproc.c")

REQUIRED = [
    (rb"SHMX-OK T1-SEE-PARENT",
     "child did not see the parent's MAP_SHARED pages"),
    (rb"SHMX-OK T1-SEE-CHILD",
     "parent's pre-fork mapping did not see the child's write "
     "(MAP_SHARED memfd pages are per-process copies?)"),
    (rb"SHMX-OK T1-CHILD-EXIT", "T1 child did not exit 0"),
    (rb"SHMX-OK T2-OLD-RANGE-SEE-PARENT",
     "child that mapped before the grow did not see the parent's fill"),
    (rb"SHMX-OK T2-GROW", "ftruncate grow failed while a mapping existed"),
    (rb"SHMX-OK T2-SEE-POST-GROW-WRITE",
     "a mapping made before ftruncate did not see the post-grow write"),
    (rb"SHMX-OK T2-CHILD-EXIT", "T2 child did not exit 0"),
    (rb"SHMX-OK T3-MAP-BEFORE-WRITE-IS-ZERO",
     "a fresh MAP_SHARED view of a hole memfd is not zero"),
    (rb"SHMX-OK T3-SEE-PARENT-LATER",
     "child's existing mapping did not see the parent's later write"),
    (rb"SHMX-OK T3-CHILD-EXIT", "T3 child did not exit 0"),
    (rb"SHMX-OK T4-PARENT-PREFILL", "parent pre-fill failed"),
    (rb"SHMX-OK T4-CHILD-SEE-PARENT",
     "child did not see the parent's pre-faulted pages"),
    (rb"SHMX-OK T4-PARENT-SAW-CHILD",
     "parent did not see the child's rewrite of pre-faulted pages "
     "(fork COW-copied a SHARED memfd page)"),
    (rb"SHMX-OK T4-CHILD-EXIT", "T4 child did not exit 0"),
    (rb"SHMX: PASS", "probe did not pass"),
]


class Qemu:
    def __init__(self, image: str, uefi: bool = False):
        self.dir = tempfile.mkdtemp(prefix="ferrum-shmx-")
        self.sock = os.path.join(self.dir, "serial.sock")
        self.image = image
        self.uefi = uefi
        self.proc = None
        self.ser = None
        self.buf = b""

    def start(self):
        cmd = [
            "qemu-system-x86_64", "-M", "q35", "-cpu", "max", "-m", "1024",
            "-nic", "none", "-display", "none", "-no-reboot",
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
                "-drive", f"file={self.image},format=raw,if=ide",
            ]
        else:
            cmd += ["-drive", f"file={self.image},format=raw,if=ide"]
        self.proc = subprocess.Popen(
            cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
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
        # overruns the 16550 FIFO.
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
    subprocess.run(["make", "-s", "hostfs"], cwd=ROOT, check=True,
                   stdout=subprocess.DEVNULL)
    return exe


def make_disk(fs: str, out: str, uefi: bool) -> None:
    cmd = [
        sys.executable, os.path.join(ROOT, "tools", "mkdisk.py"),
        "--stage1", os.path.join(BUILD, "stage1.bin"),
        "--stage2", os.path.join(BUILD, "stage2.bin"),
        "--kernel", KERNEL,
    ]
    if uefi:
        cmd += ["--efi", os.path.join(BUILD, "efi-fat.img")]
    cmd += ["--fs", fs, "--out", out]
    subprocess.run(cmd, check=True, stdout=subprocess.DEVNULL)


def run_mode(mode: str, exe: str, transcript: list, failures: list) -> None:
    work = tempfile.mkdtemp(prefix=f"ferrum-shmx-{mode}-",
                            dir=os.environ.get("TEST_TMPDIR") or None)
    try:
        fs = os.path.join(work, "ffs2.img")
        shutil.copyfile(FS_BASE, fs)
        subprocess.run([build_hostfs(), "--image", fs,
                        "--put", exe, "/bin/shmx"],
                       check=True, stdout=subprocess.DEVNULL)
        disk = os.path.join(work, f"{mode}.img")
        make_disk(fs, disk, mode == "uefi")

        q = Qemu(disk, uefi=(mode == "uefi"))
        try:
            q.start()
            boot = q.read_until(rb"ferrum:/# ", 300)
            transcript.append(f"### {mode} boot\n".encode() + boot)
            if b"FerrumOS" not in boot:
                failures.append(f"{mode}: kernel did not boot")
                return

            q.send("linux /disk/bin/shmx")
            out = q.read_until(rb"ferrum:/# ", 300)
            transcript.append(f"### {mode} shmx\n".encode() + out)
            for pattern, why in REQUIRED:
                if not re.search(pattern, out):
                    failures.append(f"{mode}: {why}")
            for line in out.splitlines():
                if b"SHMX-FAIL" in line:
                    failures.append(f"{mode}: " +
                                    line.decode("utf-8", "replace"))
            if not re.search(rb"linux: pid \d+ exited \(0\)", out):
                failures.append(f"{mode}: shmx did not exit 0")
            q.send("shutdown")
            time.sleep(1)
        finally:
            q.stop()
    finally:
        shutil.rmtree(work, ignore_errors=True)


def main() -> int:
    for path in (FS_BASE, KERNEL, os.path.join(BUILD, "stage1.bin"),
                 os.path.join(BUILD, "stage2.bin")):
        if not os.path.exists(path):
            print(f"missing {path}; run make all")
            return 2
    if shutil.which("gcc") is None:
        print("linux-shm-xproc: gcc not found")
        return 2

    modes = ["bios"]
    if "--bios-only" not in sys.argv:
        modes.append("uefi")

    work = tempfile.mkdtemp(prefix="ferrum-shmx-build-")
    transcript: list = []
    failures: list = []
    try:
        exe = os.path.join(work, "shmx")
        subprocess.run(["gcc", "-static", "-O2", SOURCE, "-o", exe],
                       check=True)
        for mode in modes:
            run_mode(mode, exe, transcript, failures)
    finally:
        with open(LOG, "wb") as f:
            f.write(b"\n--- step ---\n".join(transcript))
        shutil.rmtree(work, ignore_errors=True)

    print()
    print("Cross-process MAP_SHARED memfd coherence test")
    if failures:
        for f in failures:
            print("  FAIL", f)
        print("  RESULT: FAIL")
        print(f"  log: {LOG}")
        return 1
    print("  PASS T1 inherited memfd: child sees parent, parent sees child")
    print("  PASS T2 mapping made before ftruncate sees the post-grow write")
    print("  PASS T3 child mapping sees a later write by the parent")
    print("  PASS T4 pre-faulted pages are shared, not COW-copied by fork")
    print("  RESULT: PASS")
    print(f"  log: {LOG}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
