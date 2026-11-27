#!/usr/bin/env python3
"""Thread-directed `SECCOMP_RET_TRAP` delivery (Gecko content-sandbox shape).

Linux delivers a `SECCOMP_RET_TRAP` verdict with
`force_sig_info_to_task(..., current, HANDLER_CURRENT)`, i.e. with
`PIDTYPE_PID`: the signal belongs to the **thread that executed the trapped
syscall**, not to the thread group.  This gate builds
`tests/linux/seccomp_thread_probe.c`, injects it into a copy of the FFS2 data
partition and runs it over the Linux ABI on the BIOS image.

Why this exists separately from `seccomp_trap_test.py`
------------------------------------------------------
A kernel that queues the trap on the *group leader* still passes every
single-threaded test, because the leader and the trapping thread are the same
task.  With threads it fails in three observable ways:

  * the handler can run on a sibling, with a `siginfo` describing another
    thread's `REG_RIP`/`REG_RAX`;
  * a trap whose trapping thread never returns through the syscall-return path
    is stranded in the group's pending set forever -- the `pending=0x40000000`
    (SIGSYS) state observed in a live Firefox run;
  * a process-wide `sigpending()` reports a signal no thread can take.

The probe asserts the real contract: the handler runs on the trapping thread,
the handler's `REG_RAX` rewrite is the trapped call's result, the leader's
`sigpending()` is clean afterwards, and two concurrent workers each receive
their own trap.  It passes on real Linux (host oracle) and must pass here.

`make test-seccomp-thread` runs it; it takes about a minute.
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
LOG = os.path.join(BUILD, "linux-seccomp-thread.log")
SERIAL = os.path.join(BUILD, "linux-seccomp-thread-serial.log")
SOURCE = os.path.join(ROOT, "tests", "linux", "seccomp_thread_probe.c")
HOSTFS = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")

REQUIRED = [
    (rb"SECCOMP-THREAD-DIRECTED-OK",
     "the trap was not delivered to the trapping thread"),
    (rb"SECCOMP-THREAD-PENDING-CLEAN-OK",
     "SIGSYS leaked into the thread group's pending set"),
    (rb"SECCOMP-THREAD-CONCURRENT-OK",
     "two concurrent trapping threads did not each receive their own trap"),
    (rb"SECCOMP-THREAD-OK", "probe reported other failures"),
]


def main() -> int:
    for path, what in ((BIOS, "BIOS image"), (FS_BASE, "FFS2 image"),
                       (HOSTFS, "hostfs binary")):
        if not os.path.exists(path):
            print(f"FAIL: {what} missing ({path}); run `make image hostfs`")
            return 2

    work = tempfile.mkdtemp(prefix="ferrum-seccomp-thread-")
    probe = os.path.join(work, "seccompthread")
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
                        "/bin/seccompthread"], check=True,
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
            f.write("linux /disk/bin/seccompthread\n")
            f.write("expect:SECCOMP-THREAD-(OK|FAIL)\n")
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
