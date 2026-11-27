#!/usr/bin/env python3
"""Focused `SECCOMP_RET_TRAP` siginfo probe (Gecko content-sandbox shape).

Builds `tests/linux/seccomp_probe.c` (its
`SECCOMP_RET_TRAP siginfo carries the filter payload` case), injects it into a
copy of the FFS2 data partition, and runs it over the Linux ABI on the BIOS
image through the repository's serial harness.

Why this exists as its own fast gate
------------------------------------
Gecko's content sandbox is Chromium's seccomp-bpf layer.  Its SIGSYS handler
(`Trap::SigSys`) refuses to run any trap handler unless the kernel supplies
`si_code == SYS_SECCOMP`, a positive `si_errno` holding the filter's 16-bit
`SECCOMP_RET_DATA` payload, and `_sifields._sigsys` with the trapping
instruction pointer, syscall number and `AUDIT_ARCH_*`.  A kernel that raises
SIGSYS without that payload makes the handler drop the trap, so every
brokered syscall -- the content process's `openat`/`fstatat` on a `file://`
document -- returns an errno Gecko cannot name, which `nsresultForErrno` maps
to bare `NS_ERROR_FAILURE` (0x80004005).  That is exactly what the Firefox
local-page gate dies with.

The older check only proved the signal *arrived*, using a plain `sa_handler`
that cannot observe a `siginfo_t`, so it passed on a kernel that never filled
the payload in.  This gate runs in about a minute instead of the 12-18 minute
Firefox run, so a kernel change can be measured directly.
"""
from __future__ import annotations

import os
import re
import shutil
import subprocess
import sys
import tempfile

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
BUILD = os.path.join(ROOT, "build")
BIOS = os.path.join(BUILD, "ferrum-bios.img")
FS_BASE = os.path.join(BUILD, "ffs2.img")
LOG = os.path.join(BUILD, "linux-seccomp-trap.log")
SERIAL = os.path.join(BUILD, "linux-seccomp-trap-serial.log")
SOURCE = os.path.join(ROOT, "tests", "linux", "seccomp_probe.c")
HOSTFS = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")

REQUIRED = [
    (rb"SECCOMP-FILTER-TRAP-PAYLOAD-OK",
     "SECCOMP_RET_TRAP did not deliver a Linux siginfo (si_errno payload, "
     "SYS_SECCOMP, call_addr/syscall/arch)"),
    (rb"SECCOMP-FILTER-TRAP-OK", "plain SECCOMP_RET_TRAP delivery regressed"),
    (rb"SECCOMP-OK", "seccomp probe reported other failures"),
]


def main() -> int:
    for path, what in ((BIOS, "BIOS image"), (FS_BASE, "FFS2 image"),
                       (HOSTFS, "hostfs binary")):
        if not os.path.exists(path):
            print(f"FAIL: {what} missing ({path}); run `make image hostfs`")
            return 2

    work = tempfile.mkdtemp(prefix="ferrum-seccomp-work-")
    probe = os.path.join(work, "seccompprobe")
    fs = os.path.join(work, "ffs2.img")
    bios = os.path.join(work, "ferrum-bios.img")
    cases = os.path.join(work, "cases.txt")
    try:
        subprocess.run(
            ["gcc", "-static", "-O2", "-no-pie", SOURCE, "-o", probe],
            check=True,
        )
        shutil.copyfile(FS_BASE, fs)
        subprocess.run([HOSTFS, "--image", fs, "--put", probe,
                        "/bin/seccompprobe"], check=True,
                       stdout=subprocess.DEVNULL)
        subprocess.run(
            [sys.executable, os.path.join(ROOT, "tools", "mkdisk.py"),
             "--stage1", os.path.join(BUILD, "stage1.bin"),
             "--stage2", os.path.join(BUILD, "stage2.bin"),
             "--kernel", os.path.join(BUILD, "kernel.bin"),
             "--fs", fs, "--out", bios],
            check=True, stdout=subprocess.DEVNULL,
        )
        with open(cases, "w") as f:
            f.write("linux /disk/bin/seccompprobe\n")
            f.write("expect:SECCOMP-(OK|FAILED)\n")
            f.write("shutdown\n")
        env = dict(os.environ)
        env.setdefault("QEMU_SLOTS", "1")
        r = subprocess.run(
            [sys.executable, os.path.join(ROOT, "tools", "test_qemu.py"),
             "--image", bios, "--mode", "bios", "--commands", cases,
             "--log", LOG, "--serial-log", SERIAL, "--timeout", "180"],
            env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
        )
        transcript = b""
        for path in (SERIAL, LOG):
            if os.path.exists(path):
                transcript += open(path, "rb").read()
        if r.returncode != 0:
            tail = (r.stdout or b"").decode("utf-8", "replace")[-2000:]
            print("RESULT: FAIL (harness)")
            print(tail)
            print(f"  log: {LOG}")
            return 1
    finally:
        shutil.rmtree(work, ignore_errors=True)

    failures = []
    for pat, why in REQUIRED:
        if not re.search(pat, transcript):
            failures.append(f"{why} (missing {pat!r})")
    if failures:
        print("RESULT: FAIL")
        for f in failures:
            print("  " + f)
        print(f"  log: {LOG}")
        return 1
    print("RESULT: PASS")
    print(f"  log: {LOG}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
