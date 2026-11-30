#!/usr/bin/env python3
"""Loadable kernel-module end-to-end test (BIOS serial).

Builds a static Linux-ABI probe, injects it plus three ET_REL fixture objects
into a disposable FFS2 image, and boots the real kernel.  The probe calls
init_module/finit_module/delete_module, exercises a module-registered
/dev character device, checks /proc/modules and /sys/module live state, and
proves unload removes the device.  A second fixture references an unknown
kernel symbol and must be rejected with ENOENT before init runs.
"""

from __future__ import annotations

import os
import shutil
import subprocess
import sys
import tempfile

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
BUILD = os.path.join(ROOT, "build")
BIOS = os.path.join(BUILD, "ferrum-bios.img")
FS_BASE = os.path.join(BUILD, "ffs2.img")
KERNEL = os.path.join(BUILD, "kernel.bin")
STAGE1 = os.path.join(BUILD, "stage1.bin")
STAGE2 = os.path.join(BUILD, "stage2.bin")
HOSTFS = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
MODULE_DIR = os.path.join(BUILD, "modules")
PROBE_C = os.path.join(ROOT, "tests", "modules", "module_probe.c")


def run(cmd, **kw):
    return subprocess.run(cmd, capture_output=True, check=False, **kw)


def main() -> int:
    for path in (BIOS, FS_BASE, KERNEL, STAGE1, STAGE2, HOSTFS,
                 os.path.join(MODULE_DIR, "fmodtest.ko"),
                 os.path.join(MODULE_DIR, "fmodbad.ko"),
                 os.path.join(MODULE_DIR, "fmodfail.ko")):
        if not os.path.exists(path):
            print(f"modules: missing {path}; run `make test-modules` prerequisites")
            return 2

    work = tempfile.mkdtemp(prefix="ferrum-modules-",
                            dir=os.environ.get("TEST_TMPDIR") or None)
    log = os.path.join(BUILD, "modules-test.log")
    try:
        probe = os.path.join(work, "moduleprobe")
        r = run(["gcc", "-static", "-O2", "-no-pie", PROBE_C, "-o", probe])
        if r.returncode != 0:
            print(r.stderr.decode("utf-8", "replace"))
            print("modules: could not build the static probe")
            return 2

        fs = os.path.join(work, "ffs2.img")
        shutil.copyfile(FS_BASE, fs)
        for host, guest in (
            (probe, "/bin/moduleprobe"),
            (os.path.join(MODULE_DIR, "fmodtest.ko"), "/fmodtest.ko"),
            (os.path.join(MODULE_DIR, "fmodbad.ko"), "/fmodbad.ko"),
            (os.path.join(MODULE_DIR, "fmodfail.ko"), "/fmodfail.ko"),
        ):
            r = run([HOSTFS, "--image", fs, "--put", host, guest])
            if r.returncode != 0:
                print(r.stdout.decode("utf-8", "replace"))
                print(r.stderr.decode("utf-8", "replace"))
                print(f"modules: hostfs --put {guest} failed")
                return 2

        disk = os.path.join(work, "disk.img")
        r = run([
            sys.executable, os.path.join(ROOT, "tools", "mkdisk.py"),
            "--stage1", STAGE1, "--stage2", STAGE2,
            "--kernel", KERNEL, "--fs", fs, "--out", disk,
        ])
        if r.returncode != 0:
            print(r.stdout.decode("utf-8", "replace"))
            print(r.stderr.decode("utf-8", "replace"))
            print("modules: mkdisk failed")
            return 2

        cases = os.path.join(work, "cases.txt")
        with open(cases, "w", encoding="utf-8") as f:
            f.write("# Loadable module end-to-end probe; the probe prints the PASS marker.\n")
            f.write("linux /disk/bin/moduleprobe\n")
            f.write("expect:MODULES-PROBE PASS\n")
            f.write("shutdown\n")

        r = run([
            sys.executable, os.path.join(ROOT, "tools", "test_qemu.py"),
            "--image", disk, "--mode", "bios",
            "--commands", cases, "--memory", "1024",
            "--timeout", "240", "--boot-timeout", "300",
            "--log", log,
        ])
        out = (r.stdout + r.stderr).decode("utf-8", "replace")
        print(out[-4000:])
        if r.returncode != 0:
            print(f"modules: FAILED (see {log})")
            return r.returncode
        print(f"modules: PASS ({log})")
        return 0
    finally:
        shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
