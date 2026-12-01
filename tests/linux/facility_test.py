#!/usr/bin/env python3
"""Facility gate: pkeys, Landlock, memfd_secret and LSM attributes.

Builds the static `facility_probe.c`, injects it into a scratch FFS2 image,
rebuilds the hybrid disk and runs it on BIOS and/or UEFI.  Each facility has a
required marker, so a probe that skips a facility that this CPU/QEMU supports
does not pass the gate.

Usage: python3 tests/linux/facility_test.py [--mode bios|uefi|both]
                                            [--only pkey|secretmem|lsm|landlock|all]
"""
from __future__ import annotations

import argparse
import os
import re
import shutil
import subprocess
import sys
import tempfile

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from abi_test import build_hostfs
from procsys_gate import Qemu, make_disk, BIOS, EFI, FS_BASE, KERNEL, STAGE1, STAGE2

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))

GROUPS = {
    "pkey": ("PKEY-OK", "PKEY-EXEC-OK"),
    "secretmem": ("SECRETMEM-OK", "SECRET-EXEC-OK"),
    "lsm": ("LSM-OK",),
    "landlock": ("LANDLOCK-OK", "LANDLOCK-EXEC-OK"),
}
BAD = (b"FACILITY-FAIL", b"FACILITY-FAILED", b"PKEY-BAD", b"SECRETMEM-BAD",
       b"LSM-BAD", b"LANDLOCK-BAD", b"PKEY-FAIL", b"SECRETMEM-FAIL",
       b"LANDLOCK-FAIL")


def run_mode(mode: str, groups: list[str], transcript: list[bytes],
             failures: list[str]) -> None:
    work = tempfile.mkdtemp(prefix=f"ferrum-facility-{mode}-",
                            dir=os.environ.get("TEST_TMPDIR") or None)
    try:
        exe = os.path.join(work, "facility-probe")
        subprocess.run(
            ["gcc", "-static", "-O2", "-no-pie",
             os.path.join(ROOT, "tests", "linux", "facility_probe.c"),
             "-o", exe],
            check=True,
        )
        fs = os.path.join(work, "ffs2.img")
        shutil.copyfile(FS_BASE, fs)
        hostfs = build_hostfs()
        subprocess.run([hostfs, "--image", fs, "--put", exe,
                        "/bin/facility-probe"],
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
            q.send("linux /disk/bin/facility-probe")
            out = q.read_until(rb"ferrum:/# ", 1200)
            transcript.append(f"### {mode} facility-probe\n".encode() + out)
            text = out.decode("utf-8", "replace")
            for group in groups:
                for marker in GROUPS[group]:
                    if marker.encode() not in out:
                        failures.append(
                            f"{mode} {group}: missing {marker}; got:\n"
                            + text[-4000:])
            for marker in BAD:
                if marker in out:
                    failures.append(
                        f"{mode}: failure marker {marker.decode()!r}; got:\n"
                        + text[-4000:])
            if not re.search(rb"linux: pid \d+ exited \(0\)", out):
                failures.append(f"{mode}: probe did not exit 0; got:\n"
                                + text[-3000:])
        finally:
            q.stop()
    finally:
        shutil.rmtree(work, ignore_errors=True)


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--mode", choices=("bios", "uefi", "both"), default="both")
    ap.add_argument("--only", choices=tuple(GROUPS) + ("all",), default="all")
    args = ap.parse_args()

    for path in (BIOS, FS_BASE, KERNEL, STAGE1, STAGE2):
        if not os.path.exists(path):
            print(f"missing {path}; run make all")
            return 2
    if args.mode in ("uefi", "both") and not os.path.exists(EFI):
        print(f"missing {EFI}; run make all")
        return 2
    if shutil.which("gcc") is None:
        print("gcc not found")
        return 2

    groups = list(GROUPS) if args.only == "all" else [args.only]
    failures: list[str] = []
    transcript: list[bytes] = []
    modes = ("bios", "uefi") if args.mode == "both" else (args.mode,)
    for mode in modes:
        run_mode(mode, groups, transcript, failures)

    print("".join(t.decode("utf-8", "replace") for t in transcript))
    if failures:
        for f in failures:
            print("FACILITY-GATE-FAIL:", f)
        return 1
    print("FACILITY-GATE-PASS", " ".join(groups))
    return 0


if __name__ == "__main__":
    sys.exit(main())
