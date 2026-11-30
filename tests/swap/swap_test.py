#!/usr/bin/env python3
"""FerrumOS swap gate.

Builds a static Linux-ABI probe, creates a fresh FFS2 image, injects the probe
and boots a deliberately small guest (default 320 MiB).  The probe allocates
more anonymous memory than that guest has RAM, verifies every byte after
swap-in, checks the second-process disclosure boundary, and swaps off.

Usage:
    make test-swap
    python3 tests/swap/swap_test.py --memory 320 --timeout 1800
"""
from __future__ import annotations

import argparse
import os
import pathlib
import re
import shutil
import subprocess
import sys
import tempfile

ROOT = pathlib.Path(__file__).resolve().parents[2]
BUILD = ROOT / "build"
PROBE_SRC = ROOT / "tests" / "swap" / "swap_probe.c"
PROBE_NAME = "swap-probe"
FS_MB = 384
DISK_MB = 512


def run(cmd, **kw):
    print("+ " + " ".join(str(x) for x in cmd))
    return subprocess.run(cmd, **kw)


def fail(msg: str) -> None:
    print(f"swap_test: ERROR: {msg}", file=sys.stderr)
    raise SystemExit(1)


def find_tool(*candidates: pathlib.Path) -> pathlib.Path:
    for p in candidates:
        if p.is_file():
            return p
    fail("missing tool: " + ", ".join(str(p) for p in candidates))


def build_probe(work: pathlib.Path) -> pathlib.Path:
    out = work / PROBE_NAME
    cc = os.environ.get("CC", "gcc")
    r = run([cc, "-O2", "-static", "-no-pie", "-Wall", "-Wextra",
             "-o", str(out), str(PROBE_SRC)],
            capture_output=True, text=True)
    if r.returncode != 0:
        fail(f"probe compile failed:\n{r.stdout}{r.stderr}")
    return out


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--kernel", default=str(BUILD / "kernel.bin"))
    ap.add_argument("--memory", type=int, default=320,
                    help="guest RAM in MiB (probe allocates RAM+64 MiB)")
    ap.add_argument("--timeout", type=int, default=2400)
    ap.add_argument("--log", default=None)
    args = ap.parse_args()

    kernel = pathlib.Path(args.kernel)
    for path in (kernel, BUILD / "stage1.bin", BUILD / "stage2.bin"):
        if not path.is_file():
            fail(f"missing {path}; run make all")
    hostfs = find_tool(BUILD / "hostfs",
                       ROOT / "hostfs" / "target" / "release" / "hostfs")
    mkfs = find_tool(BUILD / "ffs2-mkfs",
                     ROOT / "ffs2" / "target" / "release" / "ffs2-mkfs")
    mkdisk = ROOT / "tools" / "mkdisk.py"
    if not mkdisk.is_file():
        fail(f"missing {mkdisk}")

    work = pathlib.Path(tempfile.mkdtemp(prefix="ferrum-swap-"))
    try:
        probe = build_probe(work)
        fs = work / "ffs2.img"
        r = run([str(mkfs), "--size-mb", str(FS_MB), "--label", "FERRUM",
                 "--out", str(fs)], capture_output=True, text=True)
        if r.returncode != 0:
            fail(f"ffs2-mkfs failed:\n{r.stdout}{r.stderr}")
        r = run([str(hostfs), "--image", str(fs), "--put", str(probe),
                 "/bin/" + PROBE_NAME], capture_output=True, text=True)
        if r.returncode != 0:
            fail(f"hostfs inject failed:\n{r.stdout}{r.stderr}")

        disk = work / "disk.img"
        r = run([sys.executable, str(mkdisk),
                 "--stage1", str(BUILD / "stage1.bin"),
                 "--stage2", str(BUILD / "stage2.bin"),
                 "--kernel", str(kernel), "--fs", str(fs),
                 "--out", str(disk), "--size-mb", str(DISK_MB)],
                capture_output=True, text=True)
        if r.returncode != 0:
            fail(f"mkdisk failed:\n{r.stdout}{r.stderr}")

        commands = work / "commands.txt"
        commands.write_text(
            f"linux /disk/bin/{PROBE_NAME}\n"
            "expect:SWAP-ALL-OK\n"
            "shutdown\n",
            encoding="ascii",
        )
        log = pathlib.Path(args.log) if args.log else (BUILD / "swap-test.log")
        env = os.environ.copy()
        env["PATH"] = str(ROOT / "tools" / "qemu-slots") + ":" + env.get(
            "PATH", "")
        env.setdefault("QEMU_SLOTS", "1")
        env.setdefault("QEMU_SLOT_DIR", str(work / "qemu-slots"))
        env["TEST_TMPDIR"] = str(work)
        r = run([sys.executable, str(ROOT / "tools" / "test_qemu.py"),
                 "--image", str(disk), "--mode", "bios",
                 "--memory", str(args.memory), "--timeout", str(args.timeout),
                 "--commands", str(commands), "--log", str(log)],
                env=env, capture_output=True, text=True)
        if r.returncode != 0:
            tail = ""
            if log.is_file():
                tail = log.read_text(errors="replace")[-6000:]
            fail(f"QEMU harness failed ({r.returncode}); log {log}\n{tail}")
        text = log.read_text(errors="replace")
        if "SWAP-ALL-OK" not in text:
            tail = text[-8000:]
            fail(f"probe did not print SWAP-ALL-OK; log {log}\n{tail}")
        if "SWAP-FAIL" in text or "SWAP-CORRUPT" in text:
            fail(f"probe reported a failure; log {log}")
        m = re.search(r"SWAP-ALL-OK pages=(\d+) swap_mb=(\d+)", text)
        if not m:
            fail(f"malformed SWAP-ALL-OK; log {log}")
        for key in ("SWAP-PAGEOUT", "SWAP-PRESSURE", "SWAP-PREOFF",
                    "SWAP-STATS"):
            if key not in text:
                fail(f"missing {key} evidence; log {log}")
        print(f"swap_test: PASS pages={m.group(1)} swap_mb={m.group(2)} "
              f"log={log}")
        return 0
    finally:
        shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
