#!/usr/bin/env python3
"""Focused eBPF subsystem gate on FerrumOS, BIOS and UEFI.

Builds ``tests/linux/bpf_probe.c`` as a static glibc binary, injects it into a
scratch FFS2 image, rebuilds the hybrid disk and runs only that probe under
QEMU TCG in both firmware modes.

The probe proves the bounded implementation in ``kernel/src/bpf.rs``:

  * array/hash map create, update, lookup, delete and get_next_key;
  * map freeze, object ids, BPF_OBJ_GET_INFO_BY_FD, close/dup/fork lifecycle;
  * a real socket-filter program loading, verifier acceptance and rejection;
  * BPF_PROG_TEST_RUN repeat/retval over a packet;
  * SO_ATTACH_BPF on a UDP socket with map-driven accept, truncation and drop
    verdicts, attachment lifetime after the program-fd close, and detach.

Usage: python3 tests/linux/bpf_test.py [--mode bios|uefi|both]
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
from abi_test import build_hostfs  # noqa: E402
from procsys_gate import (  # noqa: E402
    BIOS, EFI, FS_BASE, KERNEL, STAGE1, STAGE2, Qemu, make_disk,
)

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))

MARKERS = (
    b"BPF-MAP-ITER-OK",
    b"BPF-MAP-FREEZE-OK",
    b"BPF-MAP-OK",
    b"BPF-PROG-INFO-OK",
    b"BPF-TESTRUN-OK",
    b"BPF-VERIFIER-REJECT-OK",
    b"BPF-ATTACH-OK",
    b"BPF-TRUNC-OK",
    b"BPF-DROP-OK",
    b"BPF-ATTACH-LIFETIME-OK",
    b"BPF-DETACH-OK",
    b"BPF-FORK-OK",
    b"BPF-MAP-LIFECYCLE-OK",
    b"BPF-OK",
)


def run_mode(mode: str, probe: str, transcript: list[bytes],
             failures: list[str]) -> None:
    work = tempfile.mkdtemp(prefix=f"ferrum-bpf-{mode}-",
                            dir=os.environ.get("TEST_TMPDIR") or None)
    try:
        fs = os.path.join(work, "ffs2.img")
        shutil.copyfile(FS_BASE, fs)
        hostfs = build_hostfs()
        subprocess.run([hostfs, "--image", fs, "--put", probe, "/bin/bpf-probe"],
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

            q.send("linux /disk/bin/bpf-probe")
            out = q.read_until(rb"ferrum:/# ", 1800)
            transcript.append(f"### {mode} bpf-probe\n".encode() + out)
            text = out.decode("utf-8", "replace")
            for marker in MARKERS:
                if marker not in out:
                    failures.append(
                        f"{mode}: {marker.decode()} missing; tail:\n"
                        + text[-6000:])
            if b"BPF-FAIL" in out:
                failures.append(f"{mode}: BPF-FAIL present; tail:\n" + text[-6000:])
            if not re.search(rb"linux: pid \d+ exited \(0\)", out):
                failures.append(f"{mode}: bpf-probe did not exit 0; tail:\n"
                                + text[-6000:])
        finally:
            q.stop()
    finally:
        shutil.rmtree(work, ignore_errors=True)


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--mode", choices=("bios", "uefi", "both"), default="both")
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

    work = tempfile.mkdtemp(prefix="ferrum-bpf-build-",
                            dir=os.environ.get("TEST_TMPDIR") or None)
    failures: list[str] = []
    transcript: list[bytes] = []
    try:
        probe = os.path.join(work, "bpf-probe")
        subprocess.run(
            ["gcc", "-static", "-O2", "-no-pie", "-Wall", "-Wextra",
             os.path.join(ROOT, "tests", "linux", "bpf_probe.c"), "-o", probe],
            check=True,
        )
        modes = ("bios", "uefi") if args.mode == "both" else (args.mode,)
        for mode in modes:
            run_mode(mode, probe, transcript, failures)
    finally:
        shutil.rmtree(work, ignore_errors=True)

    print("".join(t.decode("utf-8", "replace") for t in transcript))
    if failures:
        for f in failures:
            print("BPF-GATE-FAIL:", f)
        return 1
    print("BPF-GATE-PASS")
    return 0


if __name__ == "__main__":
    sys.exit(main())
