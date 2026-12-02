#!/usr/bin/env python3
"""Linux ABI matrix gate: exact dispatch counts + probe coverage, BIOS and UEFI.

This gate is the measured contract behind `docs/LINUX_ABI.md` section 12:

  * `tests/linux/syscall-matrix.tsv` must report exactly 386 table entries,
    368 live dispatch arms and 18 dispatch-ENOSYS numbers;
  * every live row must have a direct probe reference (no `-` probe column);
  * the 18 ENOSYS rows must be exactly the upstream x86_64
    `sys_ni_syscall`/config-out set (uprobe/uretprobe are the CONFIG_UPROBES=n
    answer; the 6.1-era table this kernel reports has neither number);
  * `tests/linux/abi_matrix_probe.c` must exercise every formerly unprobed live
    call and print `ABI-MATRIX-OK` on both firmware modes;
  * `tests/linux/enosys_probe.c` must print `ENOSYS-OK` on both modes.

Usage: python3 tests/linux/abi_matrix_test.py [--mode bios|uefi|both]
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
MATRIX = os.path.join(ROOT, "tests", "linux", "syscall-matrix.tsv")

EXPECTED_TABLE = 386
EXPECTED_LIVE = 368
EXPECTED_ENOSYS = 18
EXPECTED_PROBED = 386

# The exact 18 numbers whose *dispatch* is ENOSYS.  Keep this list sorted by
# number and explain any change in docs/LINUX_ABI.md section 12.
ENOSYS_ROWS = {
    134: "uselib",
    156: "_sysctl",
    174: "create_module",
    177: "get_kernel_syms",
    178: "query_module",
    180: "nfsservctl",
    181: "getpmsg",
    182: "putpmsg",
    183: "afs_syscall",
    184: "tuxcall",
    185: "security",
    205: "set_thread_area",
    211: "get_thread_area",
    214: "epoll_ctl_old",
    215: "epoll_wait_old",
    236: "vserver",
    335: "uretprobe",
    336: "uprobe",
}

GROUPS = (
    b"ABIMAT-GROUP-OK files",
    b"ABIMAT-GROUP-OK process",
    b"ABIMAT-GROUP-OK time",
    b"ABIMAT-GROUP-OK sockets",
    b"ABIMAT-GROUP-OK ipc",
    b"ABIMAT-GROUP-OK fs_at",
    b"ABIMAT-GROUP-OK poll",
    b"ABIMAT-GROUP-OK exec",
)


def check_matrix() -> list[str]:
    failures: list[str] = []
    text = open(MATRIX, encoding="utf-8").read()
    summary = re.search(
        r"^# summary: (\d+) table entries, (\d+) live, (\d+) ENOSYS, "
        r"(\d+) with a direct probe reference",
        text, re.MULTILINE)
    if summary is None:
        return ["syscall matrix has no summary line"]
    table, live, enosys, probed = (int(x) for x in summary.groups())
    if table != EXPECTED_TABLE:
        failures.append(f"matrix table entries {table} != {EXPECTED_TABLE}")
    if live != EXPECTED_LIVE:
        failures.append(f"matrix live arms {live} != {EXPECTED_LIVE}")
    if enosys != EXPECTED_ENOSYS:
        failures.append(f"matrix ENOSYS rows {enosys} != {EXPECTED_ENOSYS}")
    if probed != EXPECTED_PROBED:
        failures.append(
            f"matrix direct-probe coverage {probed} != {EXPECTED_PROBED} rows")

    rows = []
    for line in text.splitlines():
        if not line or line.startswith("#"):
            continue
        parts = line.split("\t")
        if len(parts) < 7:
            failures.append(f"malformed matrix row: {line[:80]}")
            continue
        rows.append(parts)
    genosys = {}
    for parts in rows:
        nr, name, _nargs, dispatch, _handler, probe = parts[:6]
        if dispatch == "ENOSYS":
            genosys[int(nr)] = name
            if probe == "-":
                failures.append(f"ENOSYS row {nr} {name} has no probe")
        elif probe == "-":
            failures.append(f"live row {nr} {name} has no direct probe")
    if genosys != ENOSYS_ROWS:
        failures.append(
            "ENOSYS set mismatch: "
            f"matrix={sorted(genosys.items())} expected={sorted(ENOSYS_ROWS.items())}")
    return failures


def build_probe(work: str) -> str:
    exe = os.path.join(work, "abi-matrix-probe")
    subprocess.run(
        ["gcc", "-static", "-O2", "-no-pie", "-Wall", "-Wextra",
         os.path.join(ROOT, "tests", "linux", "abi_matrix_probe.c"),
         "-o", exe],
        check=True,
    )
    return exe


def run_mode(mode: str, probes: dict[str, str], transcript: list[bytes],
             failures: list[str]) -> None:
    work = tempfile.mkdtemp(prefix=f"ferrum-abi-matrix-{mode}-",
                            dir=os.environ.get("TEST_TMPDIR") or None)
    try:
        fs = os.path.join(work, "ffs2.img")
        shutil.copyfile(FS_BASE, fs)
        hostfs = build_hostfs()
        for host, guest in probes.items():
            subprocess.run([hostfs, "--image", fs, "--put", host, guest],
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

            commands = (
                ("linux /disk/bin/abi-matrix-probe", b"ABI-MATRIX-OK",
                 (b"ABI-MATRIX-FAIL", b"ABI-MATRIX-FAILED",
                  b"ABI-MATRIX-TIMEOUT")),
                ("linux /disk/bin/enosys-probe", b"ENOSYS-OK",
                 (b"ENOSYS-FAIL", b"ENOSYS-FAILED")),
            )
            for cmd, ok, bad in commands:
                q.send(cmd)
                out = q.read_until(rb"ferrum:/# ", 1800)
                transcript.append(f"### {mode} {cmd}\n".encode() + out)
                if cmd.endswith("abi-matrix-probe"):
                    for marker in GROUPS:
                        if marker not in out:
                            failures.append(
                                f"{mode} {cmd}: missing {marker.decode()}")
                    if b"ABI-MATRIX-EXEC-OK" not in out:
                        failures.append(
                            f"{mode} {cmd}: execveat child marker missing")
                if ok not in out:
                    failures.append(
                        f"{mode} {cmd}: {ok.decode()} missing; got:\n"
                        + out.decode("utf-8", "replace")[-8000:])
                for marker in bad:
                    if marker in out:
                        failures.append(
                            f"{mode} {cmd}: {marker.decode()} present; got:\n"
                            + out.decode("utf-8", "replace")[-8000:])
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

    failures = check_matrix()
    check = subprocess.run(
        [sys.executable, os.path.join(ROOT, "tests", "linux",
                                      "syscall_matrix.py"), "--check"],
        text=True, capture_output=True)
    if check.returncode != 0:
        failures.append("syscall_matrix.py --check failed: " +
                        (check.stdout + check.stderr).strip())
    if failures:
        for f in failures:
            print("ABI-MATRIX-GATE-FAIL:", f)
        return 1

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

    build = tempfile.mkdtemp(prefix="ferrum-abi-matrix-build-",
                             dir=os.environ.get("TEST_TMPDIR") or None)
    transcript: list[bytes] = []
    try:
        probes = {
            build_probe(build): "/bin/abi-matrix-probe",
        }
        enosys = os.path.join(build, "enosys-probe")
        subprocess.run(
            ["gcc", "-static", "-O2", "-no-pie",
             os.path.join(ROOT, "tests", "linux", "enosys_probe.c"),
             "-o", enosys],
            check=True,
        )
        probes[enosys] = "/bin/enosys-probe"

        modes = ("bios", "uefi") if args.mode == "both" else (args.mode,)
        for mode in modes:
            run_mode(mode, probes, transcript, failures)
    finally:
        shutil.rmtree(build, ignore_errors=True)

    print("".join(t.decode("utf-8", "replace") for t in transcript))
    if failures:
        for f in failures:
            print("ABI-MATRIX-GATE-FAIL:", f)
        return 1
    print("ABI-MATRIX-GATE-PASS")
    return 0


if __name__ == "__main__":
    sys.exit(main())
