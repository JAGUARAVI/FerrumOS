#!/usr/bin/env python3
"""Per-thread blocked signal mask (`rt_sigprocmask`) on the Linux ABI.

Linux keeps `blocked` in `task_struct`, not in the thread-group signal state:
`pthread_sigmask` changes only the calling thread.  This matters for seccomp
because a `SECCOMP_RET_TRAP` SIGSYS blocked in the *trapping thread* is reset
to `SIG_DFL` by `force_sig_info` and is fatal, while a SIGSYS blocked only in
a sibling must leave the trapping thread's handler working.  A group-wide mask
makes the second case fatal too -- the blank Firefox local page.

`tests/linux/sigmask_probe.c` reproduces that shape without Firefox:
the worker blocks SIGSYS, the main thread installs a TRAP filter and calls
`getppid`; the handler must run and its `REG_RAX` rewrite must take effect.

`make test-linux-sigmask` runs it on BIOS.  The same probe is also injected
and checked by `make test-linux` (`abi_test.py`).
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
LOG = os.path.join(BUILD, "linux-sigmask.log")
SERIAL = os.path.join(BUILD, "linux-sigmask-serial.log")
SOURCE = os.path.join(ROOT, "tests", "linux", "sigmask_probe.c")
HOSTFS = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")

REQUIRED = [
    (rb"SIGMASK-CONTROL-OK",
     "the control trap (no worker block) did not reach the handler"),
    (rb"SIGMASK-THREAD-BLOCK-OK",
     "a worker's SIGSYS block disarmed the main thread's handler"),
    (rb"SIGMASK-OK", "probe reported other failures"),
]


def main() -> int:
    for path, what in ((BIOS, "BIOS image"), (FS_BASE, "FFS2 image"),
                       (HOSTFS, "hostfs binary")):
        if not os.path.exists(path):
            print(f"FAIL: {what} missing ({path}); run `make image hostfs`")
            return 2

    work = tempfile.mkdtemp(prefix="ferrum-sigmask-")
    probe = os.path.join(work, "sigmaskprobe")
    fs = os.path.join(work, "ffs2.img")
    bios = os.path.join(work, "ferrum-bios.img")
    cases = os.path.join(work, "cases.txt")
    try:
        subprocess.run(
            ["gcc", "-static", "-O2", "-no-pie", "-pthread", SOURCE, "-o", probe],
            check=True,
        )
        shutil.copyfile(FS_BASE, fs)
        subprocess.run([HOSTFS, "--image", fs, "--put", probe,
                        "/bin/sigmaskprobe"], check=True,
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
            f.write("linux /disk/bin/sigmaskprobe\n")
            f.write("expect:SIGMASK-(OK|FAIL)\n")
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
    if re.search(rb"linux: pid \d+ exited \(0\)", transcript) is None:
        failures.append("probe did not exit 0")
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
