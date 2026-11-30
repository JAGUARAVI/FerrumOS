#!/usr/bin/env python3
"""Focused syscall-next gate on FerrumOS, BIOS and UEFI.

Builds the static glibc `syscall_next_probe.c`, `fanotify_probe.c` and
`enosys_probe.c`, injects them into a scratch FFS2 copy, attaches a second FFS2
volume as `ata1s` for the fsopen/fsmount path, and runs all three under QEMU TCG
in both firmware modes.

Usage: python3 tests/linux/syscall_next_test.py [--mode bios|uefi|both]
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
from abi_test import build_hostfs, build_ffs2_mkfs  # noqa: E402
from procsys_gate import (  # noqa: E402
    BIOS, EFI, FS_BASE, KERNEL, STAGE1, STAGE2, Qemu, make_disk,
)

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))


def run_mode(mode: str, probes: dict[str, str], transcript: list[bytes],
             failures: list[str]) -> None:
    work = tempfile.mkdtemp(prefix=f"ferrum-syscall-next-{mode}-",
                            dir=os.environ.get("TEST_TMPDIR") or None)
    try:
        fs = os.path.join(work, "ffs2.img")
        shutil.copyfile(FS_BASE, fs)
        hostfs = build_hostfs()
        for host, guest in probes.items():
            subprocess.run([hostfs, "--image", fs, "--put", host, guest],
                           check=True, stdout=subprocess.DEVNULL)

        # A private, writable FFS2 volume for fsopen/fsconfig/fsmount.
        scratch = os.path.join(work, "snext-scratch.img")
        subprocess.run(
            [build_ffs2_mkfs(), "--size-mb", "64", "--label", "SNEXT",
             "--out", scratch],
            check=True, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE,
        )

        disk = os.path.join(work, "disk.img")
        make_disk(fs, disk, mode == "uefi")

        q = Qemu(disk, uefi=(mode == "uefi"), extra_drives=[(1, scratch)])
        try:
            q.start()
            boot = q.read_until(rb"ferrum:/# ", 2400)
            transcript.append(f"### {mode} boot\n".encode() + boot)
            if b"FerrumOS" not in boot:
                failures.append(f"{mode}: kernel did not boot")
                return

            commands = (
                ("linux /disk/bin/syscall-next-probe", b"SYSCALL-NEXT-OK",
                 (b"SYSCALL-NEXT-FAIL", b"SYSCALL-NEXT-FAILED")),
                ("linux /disk/bin/fanotify-probe", b"FANOTIFY-OK",
                 (b"FANOTIFY-FAIL",)),
                ("linux /disk/bin/enosys-probe", b"ENOSYS-OK",
                 (b"ENOSYS-FAIL", b"ENOSYS-FAILED")),
            )
            for cmd, ok, bad in commands:
                q.send(cmd)
                out = q.read_until(rb"ferrum:/# ", 1800)
                transcript.append(f"### {mode} {cmd}\n".encode() + out)
                if ok not in out:
                    failures.append(
                        f"{mode} {cmd}: {ok.decode()} missing; got:\n"
                        + out.decode("utf-8", "replace")[-6000:])
                for marker in bad:
                    if marker in out:
                        failures.append(
                            f"{mode} {cmd}: {marker.decode()} present; got:\n"
                            + out.decode("utf-8", "replace")[-6000:])
                if not re.search(rb"linux: pid \d+ exited \(0\)", out):
                    failures.append(f"{mode} {cmd}: did not exit 0")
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

    work = tempfile.mkdtemp(prefix="ferrum-syscall-next-build-",
                            dir=os.environ.get("TEST_TMPDIR") or None)
    failures: list[str] = []
    transcript: list[bytes] = []
    try:
        probes: dict[str, str] = {}
        for src, name in (
            ("syscall_next_probe.c", "syscall-next-probe"),
            ("fanotify_probe.c", "fanotify-probe"),
            ("enosys_probe.c", "enosys-probe"),
        ):
            exe = os.path.join(work, name)
            subprocess.run(
                ["gcc", "-static", "-O2", "-no-pie",
                 os.path.join(ROOT, "tests", "linux", src), "-o", exe],
                check=True,
            )
            probes[exe] = "/bin/" + name

        modes = ("bios", "uefi") if args.mode == "both" else (args.mode,)
        for mode in modes:
            run_mode(mode, probes, transcript, failures)
    finally:
        shutil.rmtree(work, ignore_errors=True)

    print("".join(t.decode("utf-8", "replace") for t in transcript))
    if failures:
        for f in failures:
            print("SYSCALL-NEXT-GATE-FAIL:", f)
        return 1
    print("SYSCALL-NEXT-GATE-PASS")
    return 0


if __name__ == "__main__":
    sys.exit(main())
