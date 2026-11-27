#!/usr/bin/env python3
"""Focused gate: boot once and run only the SECCOMP SIGSYS ABI probe.

`make test-linux` runs the whole glibc/ld.so/mm/fs matrix, which under a
contended TCG host can exceed its timeout before it ever reaches the seccomp
probe.  This boots the same image, injects only `sigsysprobe`, runs it, and
checks the same markers `abi_test.py` checks -- it is the fast path to the
one result that matters here, not a replacement for the full suite.
"""
import os
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import time

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(
    os.path.abspath(__file__))))
sys.path.insert(0, os.path.join(ROOT, "tests", "linux"))

import abi_test  # noqa: E402

MARKERS = [
    b"SECCOMP-SIGSYS-INFO-OK",
    b"SECCOMP-SIGSYS-EMULATE-OK",
    b"SECCOMP-SIGSYS-BLOCKED-FATAL-OK",
    b"SECCOMP-SIGSYS-SIBLING-BLOCK-OK",
    b"SECCOMP-SIGSYS-IGNORED-FATAL-OK",
    b"SECCOMP-SIGSYS-REPEAT-OK",
    b"SECCOMP-SIGSYS-ZERODATA-OK",
    b"SECCOMP-SIGSYS-OK",
]


class PatientQemu(abi_test.Qemu):
    """`Qemu` with a longer per-byte serial-echo deadline.

    The shared host runs several TCG guests on 4 cores (load average ~20), so
    a starved guest can take well over the harness's 300 s to echo one byte.
    The echo-synchronised protocol is kept -- bursting a line drops characters
    through the 16550 FIFO -- only the deadline grows.
    """

    def send(self, text):

        time.sleep(0.5)
        for ch in (text + "\n").encode():
            start = len(self.buf)
            self.ser.sendall(bytes([ch]))
            want = b"\n" if ch == 0x0a else bytes([ch])
            deadline = time.time() + 900.0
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
            if ch == 0x0a:
                nl = self.buf.find(b"\n", start)
                if nl >= 0:
                    self.buf = self.buf[nl + 1:]


def main() -> int:
    work = tempfile.mkdtemp(prefix="ferrum-sigsys-")
    try:
        probe = os.path.join(work, "sigsysprobe")
        subprocess.run(
            ["gcc", "-static", "-O2", "-no-pie", "-pthread",
             os.path.join(ROOT, "tests", "linux", "seccomp_sigsys_probe.c"),
             "-o", probe],
            check=True,
        )
        image = os.path.join(work, "disk.img")
        fs = os.path.join(work, "ffs2.img")
        shutil.copyfile(abi_test.FS_BASE, fs)
        hostfs = abi_test.build_hostfs()
        subprocess.run([hostfs, "--image", fs, "--put", probe,
                        "/bin/sigsysprobe"], check=True,
                       stdout=subprocess.DEVNULL)
        # The bootable hybrid image, exactly as `abi_test.py` builds it: the
        # FFS2 partition alone has no MBR/stage1, so booting it directly lands
        # in SeaBIOS with nothing to boot.
        subprocess.run(
            [sys.executable, os.path.join(abi_test.ROOT, "tools", "mkdisk.py"),
             "--stage1", os.path.join(abi_test.BUILD, "stage1.bin"),
             "--stage2", os.path.join(abi_test.BUILD, "stage2.bin"),
             "--kernel", abi_test.KERNEL, "--fs", fs, "--out", image],
            check=True, stdout=subprocess.DEVNULL)

        q = PatientQemu(image)
        q.start()
        try:
            boot = q.read_until(rb"ferrum:/# ", 900)
            sys.stdout.write(boot.decode("utf-8", "replace"))
            sys.stdout.flush()
            if b"ferrum:/# " not in boot:
                print("FAIL guest did not reach the shell prompt")
                return 1
            q.send("linux /disk/bin/sigsysprobe")
            out = q.read_until(rb"ferrum:/# ", 300)
            sys.stdout.write(out.decode("utf-8", "replace"))
            sys.stdout.flush()
            missing = [m.decode() for m in MARKERS if m not in out]
            if missing:
                print("FAIL missing markers: " + ", ".join(missing))
                return 1
            if b"SECCOMP-SIGSYS-FAIL" in out:
                print("FAIL probe reported a failure")
                return 1
            if not re.search(rb"linux: pid \d+ exited \(0\)", out):
                print("FAIL probe did not exit 0")
                return 1
            print("PASS seccomp SIGSYS ABI (focused)")
            return 0
        finally:
            q.stop()
    finally:
        shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
