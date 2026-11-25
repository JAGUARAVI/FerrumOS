#!/usr/bin/env python3
"""Firefox content-process prerequisite test (BIOS).

Builds tests/linux/firefox_prereq.c as a static glibc binary, injects it into a
scratch FFS2 image as /bin/firefox-prereq, and runs it in the guest.

The multi-process Firefox content process starts all its worker threads and
parses the document but never creates a wl_surface, so it never renders.  This
probe checks the kernel-visible prerequisites that a content-process
renderer/compositor startup depends on: a usable sched_getaffinity mask,
/proc/cpuinfo with CPU flags, and a framebuffer-sized sealed memfd with two
coherent MAP_SHARED views (Gecko's ipc::SharedMemory).
"""
from __future__ import annotations

import os
import re
import shutil
import subprocess
import sys
import tempfile

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

from xproc_memfd_test import Qemu, build_hostfs, make_disk  # noqa: E402

BUILD = os.path.join(ROOT, "build")
FS_BASE = os.path.join(BUILD, "ffs2.img")
KERNEL = os.path.join(BUILD, "kernel.bin")
LOG = os.path.join(BUILD, "linux-firefox-prereq.log")
SOURCE = os.path.join(ROOT, "tests", "linux", "firefox_prereq.c")

REQUIRED = [
    (rb"FBOK-OK AFFINITY", "sched_getaffinity(0) failed or returned an empty mask"),
    (rb"FBOK-OK CPUINFO", "/proc/cpuinfo unreadable or missing CPU flags"),
    (rb"FBOK-OK SHM-FB", "framebuffer-sized memfd with two coherent views"),
    (rb"FBOK-OK SEAL-WRITE", "F_SEAL_WRITE on a framebuffer-sized memfd"),
    (rb"FBOK-OK SHM-FB-PAIR", "a second framebuffer-sized memfd"),
    (rb"FBOK-OK SEAL-WRITE-PAIR", "F_SEAL_WRITE on the second memfd"),
    (rb"FBOK: PASS", "probe did not pass"),
]


def main() -> int:
    for path in (FS_BASE, KERNEL, os.path.join(BUILD, "stage1.bin"),
                 os.path.join(BUILD, "stage2.bin")):
        if not os.path.exists(path):
            print(f"missing {path}; run make all")
            return 2
    if shutil.which("gcc") is None:
        print("linux-firefox-prereq: gcc not found")
        return 2

    work = tempfile.mkdtemp(prefix="ferrum-fbprereq-")
    transcript = []
    failures: list[str] = []
    try:
        exe = os.path.join(work, "firefox-prereq")
        subprocess.run(["gcc", "-static", "-O2", SOURCE, "-o", exe], check=True)

        fs = os.path.join(work, "ffs2.img")
        shutil.copyfile(FS_BASE, fs)
        subprocess.run([build_hostfs(), "--image", fs,
                        "--put", exe, "/bin/firefox-prereq"],
                       check=True, stdout=subprocess.DEVNULL)
        disk = os.path.join(work, "bios.img")
        make_disk(fs, disk, False)

        q = Qemu(disk, uefi=False)
        try:
            q.start()
            boot = q.read_until(rb"ferrum:/# ", 300)
            transcript.append(b"### boot\n" + boot)
            if b"FerrumOS" not in boot:
                failures.append("kernel did not boot")
                return _finish(transcript, failures)
            q.send("linux /disk/bin/firefox-prereq")
            out = q.read_until(rb"ferrum:/# ", 300)
            transcript.append(b"### firefox-prereq\n" + out)
            for pattern, why in REQUIRED:
                if not re.search(pattern, out):
                    failures.append(why)
            for line in out.splitlines():
                if b"FBOK-FAIL" in line:
                    failures.append(line.decode("utf-8", "replace"))
            if not re.search(rb"linux: pid \d+ exited \(0\)", out):
                failures.append("probe did not exit 0")
            q.send("shutdown")
        finally:
            q.stop()
    finally:
        with open(LOG, "wb") as f:
            f.write(b"\n--- step ---\n".join(transcript))
        shutil.rmtree(work, ignore_errors=True)

    return _finish(transcript, failures)


def _finish(transcript, failures) -> int:
    for t in transcript:
        sys.stdout.write(t.decode("utf-8", "replace"))
    print()
    print("Firefox content-process prerequisites")
    if failures:
        for f in failures:
            print("  FAIL", f)
        print("  RESULT: FAIL")
        print(f"  log: {LOG}")
        return 1
    print("  PASS sched_getaffinity mask")
    print("  PASS /proc/cpuinfo CPU flags")
    print("  PASS framebuffer-sized memfd, two coherent MAP_SHARED views")
    print("  PASS F_SEAL_WRITE with a live read-only view (Gecko Freeze)")
    print("  PASS independent sealed sibling buffers")
    print("  RESULT: PASS")
    print(f"  log: {LOG}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
