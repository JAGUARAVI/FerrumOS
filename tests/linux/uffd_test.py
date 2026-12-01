#!/usr/bin/env python3
"""Two-thread userfaultfd missing-mode test (BIOS + UEFI).

Builds `tests/linux/uffd_probe.c` as a static glibc binary, injects it into a
scratch FFS2 image as `/bin/uffdprobe`, and runs it under the real Linux ABI on
both firmware paths.

The probe is the evidence for the kernel implementation: a handler thread
receives `UFFD_EVENT_PAGEFAULT` records from a faulting thread and resolves
them with `UFFDIO_COPY` and `UFFDIO_ZEROPAGE`; a SIGUSR1 handler interrupts a
blocked fault before it is resolved; a forked child must see an ordinary
demand-zero page (registrations are per-mm); `UFFDIO_UNREGISTER` restores
demand paging; and the negative matrix covers EINVAL/EAGAIN/EEXIST/EBUSY/
ENOTTY.  A pass requires every marker, no `UFFD-FAIL`, and exit 0.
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
LOG = os.path.join(BUILD, "linux-uffd.log")
SOURCE = os.path.join(ROOT, "tests", "linux", "uffd_probe.c")

REQUIRED = [
    (rb"UFFD-OK create", "userfaultfd(O_CLOEXEC|O_NONBLOCK) did not return a fd"),
    (rb"UFFD-OK api-feature-thread-id", "THREAD_ID feature negotiation"),
    (rb"UFFD-OK read-eagain", "empty O_NONBLOCK read did not return EAGAIN"),
    (rb"UFFD-OK register", "UFFDIO_REGISTER of the private anon range"),
    (rb"UFFD-OK register-file", "file-backed range was not rejected"),
    (rb"UFFD-OK register-shared", "MAP_SHARED range was not rejected"),
    (rb"UFFD-OK register-hole", "range with a hole was not rejected"),
    (rb"UFFD-OK register-busy", "a second userfaultfd owner was not EBUSY"),
    (rb"UFFD-OK handler-copy-page0", "UFFDIO_COPY did not resolve the read fault"),
    (rb"UFFD-OK handler-zeropage-page1", "UFFDIO_ZEROPAGE did not resolve the write fault"),
    (rb"UFFD-OK handler-write-flag", "write fault did not carry UFFD_PAGEFAULT_FLAG_WRITE"),
    (rb"UFFD-OK handler-thread-id", "THREAD_ID ptid was not the faulting tid"),
    (rb"UFFD-OK handler-signal-page3", "SIGUSR1-interrupted fault was not resolved"),
    (rb"UFFD-OK handler-mremap-copy", "registration did not follow mremap"),
    (rb"UFFD-OK handler-wake-ioctl", "UFFDIO_WAKE failed"),
    (rb"UFFD-OK handler-wake-copy",
     "the retried fault after UFFDIO_WAKE was not re-notified and resolved"),
    (rb"UFFD-OK fork-child-not-intercepted",
     "a forked child inherited the registration"),
    (rb"UFFD-OK fork-parent-cow",
     "a child write changed the parent's UFFDIO_COPY page"),
    (rb"UFFD-OK unregister-demand-zero",
     "UFFDIO_UNREGISTER did not restore demand paging"),
    (rb"UFFD-OK copy-eexist", "COPY to a present page was not EEXIST"),
    (rb"UFFD-OK copy-unregistered", "COPY to an unregistered page was not EINVAL"),
    (rb"UFFD-OK unknown-ioctl", "unknown ioctl was not ENOTTY"),
    (rb"UFFD RESULT PASS", "probe did not pass"),
]


class Qemu:
    def __init__(self, image: str, uefi: bool = False):
        self.dir = tempfile.mkdtemp(prefix="ferrum-uffd-",
                                    dir=os.environ.get("TEST_TMPDIR") or None)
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
        deadline = time.time() + 60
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
            deadline = time.time() + 300.0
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


def run_mode(mode: str, exe: str, transcript: list[bytes],
             failures: list[str]) -> None:
    work = tempfile.mkdtemp(prefix=f"ferrum-uffd-{mode}-",
                            dir=os.environ.get("TEST_TMPDIR") or None)
    try:
        fs = os.path.join(work, "ffs2.img")
        subprocess.run(["cp", "--sparse=always", "--reflink=auto", FS_BASE, fs],
                       check=True)
        subprocess.run([build_hostfs(), "--image", fs,
                        "--put", exe, "/bin/uffdprobe"],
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

            out = b""
            try:
                q.send("linux /disk/bin/uffdprobe")
                out = q.read_until(rb"ferrum:/# ", 300)
            except RuntimeError as e:
                failures.append(f"{mode}: serial harness error: {e}")
            transcript.append(f"### {mode} uffd\n".encode() + out)
            for pattern, why in REQUIRED:
                if not re.search(pattern, out):
                    failures.append(f"{mode}: {why}")
            for line in out.splitlines():
                if b"UFFD-FAIL" in line:
                    failures.append(f"{mode}: " +
                                    line.decode("utf-8", "replace"))
            if not re.search(rb"linux: pid \d+ exited \(0\)", out):
                failures.append(f"{mode}: uffdprobe did not exit 0")
            try:
                q.send("shutdown")
            except RuntimeError:
                # The guest may already be dead after a failed probe; the
                # forced stop below still tears it down.
                pass
            time.sleep(1)
        finally:
            q.stop()
    finally:
        shutil.rmtree(work, ignore_errors=True)


def main() -> int:
    for path in (BIOS, UEFI, FS_BASE, KERNEL,
                 os.path.join(BUILD, "stage1.bin"),
                 os.path.join(BUILD, "stage2.bin"),
                 os.path.join(BUILD, "efi-fat.img")):
        if not os.path.exists(path):
            print(f"missing {path}; run make all")
            return 2
    if shutil.which("gcc") is None:
        print("linux-uffd: gcc not found")
        return 2

    work = tempfile.mkdtemp(prefix="ferrum-uffd-build-",
                            dir=os.environ.get("TEST_TMPDIR") or None)
    transcript: list[bytes] = []
    failures: list[str] = []
    try:
        exe = os.path.join(work, "uffdprobe")
        subprocess.run(["gcc", "-O2", "-static", "-no-pie", "-Wall",
                        "-Wextra", SOURCE, "-o", exe, "-lpthread"],
                       check=True)
        modes = os.environ.get("UFFD_MODES", "bios,uefi").split(",")
        for mode in [m.strip() for m in modes if m.strip()]:
            run_mode(mode, exe, transcript, failures)
    finally:
        with open(LOG, "wb") as f:
            f.write(b"\n--- step ---\n".join(transcript))
        shutil.rmtree(work, ignore_errors=True)

    print()
    print("userfaultfd missing-mode test")
    if failures:
        for f in failures:
            print("  FAIL", f)
        print("  RESULT: FAIL")
        print(f"  log: {LOG}")
        return 1
    print("  PASS descriptor + UFFDIO_API feature negotiation (BIOS+UEFI)")
    print("  PASS handler thread: UFFDIO_COPY / UFFDIO_ZEROPAGE resume the faulting thread")
    print("  PASS write-fault flag and THREAD_ID ptid")
    print("  PASS signal interruption of a blocked fault")
    print("  PASS mremap moves the registration; fork does not inherit it")
    print("  PASS unregister restores demand paging")
    print("  PASS negative matrix (EINVAL/EAGAIN/EEXIST/EBUSY/ENOTTY)")
    print("  RESULT: PASS")
    print(f"  log: {LOG}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
