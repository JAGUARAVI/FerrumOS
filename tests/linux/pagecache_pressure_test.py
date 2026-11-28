#!/usr/bin/env python3
"""Focused reproducer: a full page cache made of clean mapped file pages.

The VFS page cache cannot evict a page while a user PTE maps it.  Before
reverse-map reclaim, faulting one more page (or a fresh MAP_SHARED page) when
the cache was full of mapped clean pages returned SIGSEGV from
`fault_in_page`.  This test boots a small guest, fills the cache with mapped
pages from a file larger than the cache, and then touches both the first page
past the capacity and a new MAP_SHARED page.

`tests/linux/pagecache_pressure.c` is the probe; it prints
`PC-PRESSURE-OK` only if both faults complete and the markers re-read
correctly after reclaimed pages are re-faulted.

Usage:
    make test-pagecache-pressure
    python3 tests/linux/pagecache_pressure_test.py --memory 512 --timeout 900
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
PROBE_SRC = ROOT / "tests" / "linux" / "pagecache_pressure.c"
PROBE_NAME = "pagecache-pressure"
FS_MB = 384
DISK_MB = 512


def run(cmd, **kw):
    print("+ " + " ".join(str(x) for x in cmd))
    return subprocess.run(cmd, **kw)


def fail(msg: str) -> None:
    print(f"pagecache_pressure: ERROR: {msg}", file=sys.stderr)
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
    ap.add_argument("--memory", type=int, default=512,
                    help="guest RAM in MiB (512 => 64 MiB cache)")
    ap.add_argument("--timeout", type=int, default=900)
    ap.add_argument("--log", default=None)
    args = ap.parse_args()

    kernel = pathlib.Path(args.kernel)
    for path in (kernel, BUILD / "stage1.bin", BUILD / "stage2.bin"):
        if not path.is_file():
            fail(f"missing {path}; run make kernel bios")
    hostfs = find_tool(BUILD / "hostfs",
                       ROOT / "hostfs" / "target" / "release" / "hostfs")
    mkfs = find_tool(BUILD / "ffs2-mkfs",
                     ROOT / "ffs2" / "target" / "release" / "ffs2-mkfs")
    mkdisk = ROOT / "tools" / "mkdisk.py"
    if not mkdisk.is_file():
        fail(f"missing {mkdisk}")

    work = pathlib.Path(tempfile.mkdtemp(prefix="ferrum-pcpressure-"))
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
            "expect:PC-PRESSURE-OK\n"
            "shutdown\n",
            encoding="ascii",
        )
        log = pathlib.Path(args.log) if args.log else (work / "pressure.log")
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
            fail(f"QEMU harness failed ({r.returncode}); log {log}")
        text = log.read_text(errors="replace")
        if "PC-PRESSURE-OK" not in text:
            tail = text[-6000:]
            fail(f"probe did not print PC-PRESSURE-OK; log {log}\n{tail}")
        m = re.search(r"PC-PRESSURE-OK capacity=(\d+) touched=(\d+) "
                      r"evictions=(\d+) mapped_refs=(\d+) resident=(\d+)",
                      text)
        if not m:
            fail(f"malformed PC-PRESSURE-OK; log {log}")
        print(f"pagecache_pressure: PASS capacity={m.group(1)} "
              f"touched={m.group(2)} evictions={m.group(3)} "
              f"mapped_refs={m.group(4)} resident={m.group(5)}")
        return 0
    finally:
        shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
