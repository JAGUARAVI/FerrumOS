#!/usr/bin/env python3
"""Focused /proc and /sys live-invariant gate on FerrumOS.

Builds the static glibc `procsys_gate.c` probe, injects it into a scratch
FFS2 image, rebuilds the hybrid disk and runs only that probe under QEMU TCG.
The full `abi_test.py` also runs it; this script is the fast, isolated gate
used while iterating on procfs/sysfs.

Usage: python3 tests/linux/procsys_gate.py
"""
from __future__ import annotations

import os
import re
import shutil
import subprocess
import sys
import tempfile

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from abi_test import Qemu, build_hostfs  # noqa: E402

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
BUILD = os.path.join(ROOT, "build")
BIOS = os.path.join(BUILD, "ferrum-bios.img")
FS_BASE = os.path.join(BUILD, "ffs2.img")
KERNEL = os.path.join(BUILD, "kernel.bin")
STAGE1 = os.path.join(BUILD, "stage1.bin")
STAGE2 = os.path.join(BUILD, "stage2.bin")


def main() -> int:
    for path in (BIOS, FS_BASE, KERNEL, STAGE1, STAGE2):
        if not os.path.exists(path):
            print(f"missing {path}; run make all")
            return 2
    if shutil.which("gcc") is None:
        print("gcc not found")
        return 2
    work = tempfile.mkdtemp(prefix="ferrum-procsys-", dir=os.environ.get("TEST_TMPDIR"))
    failures: list[str] = []
    transcript: list[bytes] = []
    try:
        probe = os.path.join(work, "procsysgate")
        subprocess.run(
            ["gcc", "-static", "-O2", "-no-pie",
             os.path.join(ROOT, "tests", "linux", "procsys_gate.c"),
             "-o", probe],
            check=True,
        )
        numa = os.path.join(work, "numa-probe")
        subprocess.run(
            ["gcc", "-static", "-O2", "-no-pie",
             os.path.join(ROOT, "tests", "linux", "numa_probe.c"),
             "-o", numa],
            check=True,
        )
        mountapi = os.path.join(work, "mountapi-probe")
        subprocess.run(
            ["gcc", "-static", "-O2", "-no-pie",
             os.path.join(ROOT, "tests", "linux", "mountapi_probe.c"),
             "-o", mountapi],
            check=True,
        )
        enosys = os.path.join(work, "enosys-probe")
        subprocess.run(
            ["gcc", "-static", "-O2", "-no-pie",
             os.path.join(ROOT, "tests", "linux", "enosys_probe.c"),
             "-o", enosys],
            check=True,
        )
        fs = os.path.join(work, "ffs2.img")
        shutil.copyfile(FS_BASE, fs)
        hostfs = build_hostfs()
        for host, guest in ((probe, "/bin/procsysgate"),
                            (numa, "/bin/numa-probe"),
                            (mountapi, "/bin/mountapi-probe"),
                            (enosys, "/bin/enosys-probe")):
            subprocess.run([hostfs, "--image", fs, "--put", host, guest],
                           check=True, stdout=subprocess.DEVNULL)
        disk = os.path.join(work, "disk.img")
        subprocess.run(
            [sys.executable, os.path.join(ROOT, "tools", "mkdisk.py"),
             "--stage1", STAGE1, "--stage2", STAGE2,
             "--kernel", KERNEL, "--fs", fs, "--out", disk],
            check=True, stdout=subprocess.DEVNULL,
        )
        q = Qemu(disk, extra_args=[
            "-audiodev", "none,id=snd0",
            "-device", "intel-hda",
            "-device", "hda-duplex,audiodev=snd0",
            "-device", "qemu-xhci,id=xhci",
            "-device", "usb-kbd,bus=xhci.0",
        ])
        try:
            q.start()
            boot = q.read_until(rb"ferrum:/# ", 2400)
            transcript.append(boot)
            if b"FerrumOS" not in boot:
                failures.append("kernel did not boot")
            q.send("linux /disk/bin/procsysgate")
            out = q.read_until(rb"ferrum:/# ", 1200)
            transcript.append(out)
            for marker in (
                b"PROCSYS-DIRS-OK", b"PROCSYS-STATUS-OK", b"PROCSYS-STAT-OK",
                b"PROCSYS-COMM-OK", b"PROCSYS-MAPS-OK", b"PROCSYS-SMAPS-OK",
                b"PROCSYS-LIMITS-OK", b"PROCSYS-FDINFO-OK",
                b"PROCSYS-MOUNTINFO-OK", b"PROCSYS-CGROUP-NS-OK",
                b"PROCSYS-MEMINFO-OK", b"PROCSYS-PROCSTAT-OK",
                b"PROCSYS-MISC-OK", b"PROCSYS-BLOCK-OK",
                b"PROCSYS-SYSCPU-OK", b"PROCSYS-SYSPCI-OK",
                b"PROCSYS-SYSFS-OK", b"PROCSYS-TASKEXTRA-OK",
                b"PROCSYS-IRQ-OK", b"PROCSYS-SYSCTL-OK",
                b"PROCSYS-SYSEXTRA-OK", b"PROCSYS-NEGATIVE-OK",
                b"PROCSYS-OK",
            ):
                if marker not in out:
                    failures.append(
                        "missing " + marker.decode() + "; got:\n"
                        + out.decode("utf-8", "replace")[-4000:])
            for group in ((b"PROCSYS-SYSSOUND-OK", b"PROCSYS-SYSSOUND-SKIP"),
                          (b"PROCSYS-SYSUSB-OK", b"PROCSYS-SYSUSB-SKIP")):
                if not any(marker in out for marker in group):
                    failures.append(
                        "missing " + group[0].decode() + "/"
                        + group[1].decode() + "; got:\n"
                        + out.decode("utf-8", "replace")[-4000:])
            if b"PROCSYS-FAIL" in out or b"PROCSYS-FAILED" in out:
                failures.append(
                    "probe failure:\n" + out.decode("utf-8", "replace")[-4000:])
            if not re.search(rb"linux: pid \d+ exited \(0\)", out):
                failures.append("probe did not exit 0")
            for cmd, ok, bad in (
                ("linux /disk/bin/numa-probe", b"NUMA-OK",
                 (b"NUMA-FAIL", b"NUMA-MISMATCH", b"NUMA-FAILED")),
                ("linux /disk/bin/mountapi-probe", b"MOUNTAPI-OK",
                 (b"MOUNTAPI-FAIL", b"MOUNTAPI-MISMATCH", b"MOUNTAPI-FAILED")),
                ("linux /disk/bin/enosys-probe", b"ENOSYS-OK",
                 (b"ENOSYS-FAIL", b"ENOSYS-FAILED")),
            ):
                q.send(cmd)
                out2 = q.read_until(rb"ferrum:/# ", 600)
                transcript.append(out2)
                if ok not in out2:
                    failures.append(
                        cmd + ": " + ok.decode() + " missing; got:\n"
                        + out2.decode("utf-8", "replace")[-3000:])
                for marker in bad:
                    if marker in out2:
                        failures.append(
                            cmd + ": " + marker.decode() + " present; got:\n"
                            + out2.decode("utf-8", "replace")[-3000:])
                if not re.search(rb"linux: pid \d+ exited \(0\)", out2):
                    failures.append(cmd + ": did not exit 0")
        finally:
            q.stop()
    finally:
        shutil.rmtree(work, ignore_errors=True)

    print("".join(t.decode("utf-8", "replace") for t in transcript))
    if failures:
        for f in failures:
            print("PROCSYS-GATE-FAIL:", f)
        return 1
    print("PROCSYS-GATE-PASS")
    return 0


if __name__ == "__main__":
    sys.exit(main())
