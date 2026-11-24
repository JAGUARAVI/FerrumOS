#!/usr/bin/env python3
"""Repeated-read benchmark for the RAM-derived VFS page cache (TCG only).

The same static Linux-ABI probe (`pagecache_probe.c`, `bench` mode) is run
against two kernels with the same workload and the same base FFS2 image:

  * a baseline kernel with the old fixed 8192-page (32 MiB) cache;
  * this branch, whose capacity is clamp(usable_ram_pages / 8, 8192, 32768).

`bench` creates one 96 MiB file, then reads it sequentially three times in
64 KiB `pread` calls.  Pass 1 is cold in both kernels.  With a 32 MiB cache
pass 2/3 still re-read essentially the whole file (LRU thrash on a cyclic
scan); with the runtime bound (about 127 MiB on a 1 GiB guest) the file fits
and pass 2/3 are cache hits.  Miss counters and wall time are reported for
both, never a ratio without both sides.

Usage:
  make test-pagecache-bench
  python3 tests/linux/pagecache_bench.py --expect retained
  python3 tests/linux/pagecache_bench.py --kernel /tmp/base/build/kernel.bin \
      --fs /tmp/base/build/ffs2.img --expect thrash --tag baseline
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
PROBE_SRC = ROOT / "tests" / "linux" / "pagecache_probe.c"
PROBE_NAME = "pagecache-probe"
BENCH_MIB = 96
BENCH_PASSES = 3


def run(cmd, **kw):
    print("+ " + " ".join(str(x) for x in cmd))
    return subprocess.run(cmd, **kw)


def fail(msg: str) -> None:
    print(f"pagecache_bench: ERROR: {msg}", file=sys.stderr)
    raise SystemExit(1)


def find_hostfs() -> pathlib.Path:
    for p in (
        BUILD / "hostfs",
        ROOT / "hostfs" / "target" / "release" / "hostfs",
    ):
        if p.is_file():
            return p
    fail("hostfs binary missing; run make hostfs")


def sparse_copy(src: pathlib.Path, dst: pathlib.Path) -> None:
    r = subprocess.run(
        ["cp", "--sparse=always", str(src), str(dst)],
        capture_output=True, check=False,
    )
    if r.returncode != 0:
        shutil.copyfile(src, dst)


def build_probe(work: pathlib.Path) -> pathlib.Path:
    out = work / PROBE_NAME
    cc = os.environ.get("CC", "gcc")
    r = run([cc, "-O2", "-static", "-no-pie", "-o", str(out), str(PROBE_SRC)],
            capture_output=True, text=True)
    if r.returncode != 0:
        fail(f"probe compile failed:\n{r.stdout}{r.stderr}")
    return out


def parse_bench(text: str):
    cap = None
    passes = []
    rpasses = []
    summary = {}
    rsummary = {}
    for line in text.splitlines():
        if line.startswith("PC-BENCH-CAPACITY"):
            m = re.search(r"capacity=(\d+)", line)
            if m:
                cap = int(m.group(1))
        elif line.startswith("PC-BENCH-RAND-PASS"):
            row = {}
            for key in ("pass", "ms", "reads", "hits", "misses", "readahead"):
                m = re.search(rf"\b{key}=(\d+)", line)
                if m:
                    row[key] = int(m.group(1))
            rpasses.append(row)
        elif line.startswith("PC-BENCH-PASS"):
            row = {}
            for key in ("pass", "ms", "hits", "misses", "readahead",
                        "evictions", "resident"):
                m = re.search(rf"\b{key}=(\d+)", line)
                if m:
                    row[key] = int(m.group(1))
            passes.append(row)
        elif line.startswith("PC-BENCH-RAND-SUMMARY"):
            for key in ("reads", "first_misses", "last_misses",
                        "first_readahead", "last_readahead", "first_ms",
                        "last_ms"):
                m = re.search(rf"\b{key}=(\d+)", line)
                if m:
                    rsummary[key] = int(m.group(1))
        elif line.startswith("PC-BENCH-SUMMARY"):
            for key in ("capacity", "size_mib", "first_misses", "last_misses",
                        "first_readahead", "last_readahead", "first_ms",
                        "last_ms"):
                m = re.search(rf"\b{key}=(\d+)", line)
                if m:
                    summary[key] = int(m.group(1))
    return cap, passes, rpasses, summary, rsummary


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--kernel", default=str(BUILD / "kernel.bin"))
    ap.add_argument("--fs", default=str(BUILD / "ffs2.img"))
    ap.add_argument("--memory", type=int, default=1024,
                    help="guest RAM in MiB (default 1024)")
    ap.add_argument("--size-mib", type=int, default=BENCH_MIB)
    ap.add_argument("--passes", type=int, default=BENCH_PASSES)
    ap.add_argument("--expect", choices=("none", "retained", "thrash"),
                    default="retained",
                    help="retained: last pass is a cache hit; thrash: baseline "
                         "re-reads the file; none: report only")
    ap.add_argument("--tag", default="candidate")
    ap.add_argument("--log", default=None)
    ap.add_argument("--timeout", type=int, default=1800)
    args = ap.parse_args()

    kernel = pathlib.Path(args.kernel)
    fs_src = pathlib.Path(args.fs)
    for path in (kernel, fs_src, BUILD / "stage1.bin", BUILD / "stage2.bin"):
        if not path.is_file():
            fail(f"missing {path}; run make")

    work = pathlib.Path(tempfile.mkdtemp(prefix=f"ferrum-pcbench-{args.tag}-"))
    try:
        probe = build_probe(work)
        fs = work / "ffs2.img"
        sparse_copy(fs_src, fs)
        hostfs = find_hostfs()
        r = run([str(hostfs), "--image", str(fs), "--put", str(probe),
                 "/bin/" + PROBE_NAME], capture_output=True, text=True)
        if r.returncode != 0:
            fail(f"hostfs inject failed:\n{r.stdout}{r.stderr}")

        disk = work / "disk.img"
        r = run([
            sys.executable, str(ROOT / "tools" / "mkdisk.py"),
            "--stage1", str(BUILD / "stage1.bin"),
            "--stage2", str(BUILD / "stage2.bin"),
            "--kernel", str(kernel), "--fs", str(fs), "--out", str(disk),
        ], capture_output=True, text=True)
        if r.returncode != 0:
            fail(f"mkdisk failed:\n{r.stdout}{r.stderr}")

        commands = work / "commands.txt"
        commands.write_text(
            f"linux /disk/bin/{PROBE_NAME} bench /disk "
            f"{args.size_mib} {args.passes}\n"
            "expect:PC-BENCH-OK\n"
            "shutdown\n",
            encoding="ascii",
        )
        log = pathlib.Path(args.log) if args.log else (
            work / f"{args.tag}.log")
        env = os.environ.copy()
        env["PATH"] = str(ROOT / "tools" / "qemu-slots") + ":" + env.get(
            "PATH", "")
        env.setdefault("QEMU_SLOTS", "1")
        env.setdefault("QEMU_SLOT_DIR", str(work / "qemu-slots"))
        env["TEST_TMPDIR"] = str(work)
        r = run([
            sys.executable, str(ROOT / "tools" / "test_qemu.py"),
            "--image", str(disk), "--mode", "bios",
            "--memory", str(args.memory), "--timeout", str(args.timeout),
            "--commands", str(commands), "--log", str(log),
        ], env=env, capture_output=True, text=True)
        if r.returncode != 0:
            fail(f"QEMU harness failed ({r.returncode}); log {log}")
        text = log.read_text(errors="replace")
        cap, passes, rpasses, summary, rsummary = parse_bench(text)
        if cap is None or not passes or not summary or not rpasses or not rsummary:
            tail = text[-4000:]
            fail(f"bench markers missing; log {log}\n{tail}")
        if "PC-BENCH-OK" not in text:
            tail = text[-4000:]
            fail(f"probe did not print PC-BENCH-OK; log {log}\n{tail}")

        print(f"\npagecache benchmark [{args.tag}] guest={args.memory} MiB "
              f"kernel={kernel}")
        print(f"capacity={cap} pages ({cap * 4096 / (1024 * 1024):.1f} MiB) "
              f"file={args.size_mib} MiB")
        print(f"{'pass':>4} {'ms':>8} {'MiB/s':>8} {'hits':>10} "
              f"{'misses':>8} {'readahead':>10} {'evictions':>10}")
        size_mib = args.size_mib
        for row in passes:
            ms = max(row.get("ms", 0), 1)
            print(f"{row.get('pass', 0):>4} {row.get('ms', 0):>8} "
                  f"{size_mib * 1000 / ms:>8.1f} {row.get('hits', 0):>10} "
                  f"{row.get('misses', 0):>8} {row.get('readahead', 0):>10} "
                  f"{row.get('evictions', 0):>10}")
        print(f"random 4 KiB reads (fadvise RANDOM, 96 MiB file):")
        print(f"{'pass':>4} {'ms':>8} {'reads':>8} {'hits':>10} "
              f"{'misses':>8} {'readahead':>10}")
        for row in rpasses:
            print(f"{row.get('pass', 0):>4} {row.get('ms', 0):>8} "
                  f"{row.get('reads', 0):>8} {row.get('hits', 0):>10} "
                  f"{row.get('misses', 0):>8} {row.get('readahead', 0):>10}")

        first_misses = summary["first_misses"]
        last_misses = summary["last_misses"]
        first_ra = summary.get("first_readahead", 0)
        last_ra = summary.get("last_readahead", 0)
        first_ms = summary["first_ms"]
        last_ms = summary["last_ms"]
        file_pages = args.size_mib * 1024 * 1024 // 4096
        if args.expect == "retained":
            if cap * 4096 < args.size_mib * 1024 * 1024:
                fail(f"capacity {cap} pages cannot retain the "
                     f"{args.size_mib} MiB working set")
            # Demand misses are hidden by readahead on pass 1; the honest
            # "disk fills" metric is the readahead insertion counter.  A
            # retained pass must neither re-prefetch nor demand-miss the file.
            if last_ra > max(64, file_pages // 64):
                fail(f"last pass still prefetched {last_ra} pages from disk; "
                     f"cache did not retain the file")
            if last_misses > max(64, first_misses + 64):
                fail(f"last pass demand-missed {last_misses} pages vs "
                     f"{first_misses} cold")
            if rsummary["last_misses"] > max(64, rsummary["reads"] // 16):
                fail(f"random last pass missed {rsummary['last_misses']} of "
                     f"{rsummary['reads']} reads; cache did not retain it")
            if rsummary["last_readahead"] > 64:
                fail(f"random last pass prefetched "
                     f"{rsummary['last_readahead']} pages despite RANDOM")
            print(f"PASS retained: seq first_disk_fills={first_ra} "
                  f"last_disk_fills={last_ra} first_misses={first_misses} "
                  f"last_misses={last_misses} first_ms={first_ms} "
                  f"last_ms={last_ms}")
            print(f"              rand first_misses={rsummary['first_misses']} "
                  f"last_misses={rsummary['last_misses']} "
                  f"first_ms={rsummary['first_ms']} "
                  f"last_ms={rsummary['last_ms']}")
        elif args.expect == "thrash":
            if cap * 4096 >= args.size_mib * 1024 * 1024:
                fail(f"capacity {cap} pages already holds the whole "
                     f"{args.size_mib} MiB file; not a baseline")
            if last_ra < file_pages // 2:
                fail(f"baseline last pass prefetched only {last_ra} of "
                     f"{file_pages} pages; expected a cyclic re-read")
            if rsummary["last_misses"] < rsummary["reads"] // 4:
                fail(f"baseline random last pass missed only "
                     f"{rsummary['last_misses']} of {rsummary['reads']} "
                     f"reads; expected a cache smaller than the file")
            print(f"PASS thrash baseline: seq first_disk_fills={first_ra} "
                  f"last_disk_fills={last_ra} first_misses={first_misses} "
                  f"last_misses={last_misses} first_ms={first_ms} "
                  f"last_ms={last_ms}")
            print(f"                      rand first_misses="
                  f"{rsummary['first_misses']} last_misses="
                  f"{rsummary['last_misses']} first_ms="
                  f"{rsummary['first_ms']} last_ms={rsummary['last_ms']}")
        else:
            print(f"report: seq first_disk_fills={first_ra} "
                  f"last_disk_fills={last_ra} first_misses={first_misses} "
                  f"last_misses={last_misses} first_ms={first_ms} "
                  f"last_ms={last_ms}")
            print(f"        rand first_misses={rsummary['first_misses']} "
                  f"last_misses={rsummary['last_misses']} "
                  f"first_ms={rsummary['first_ms']} "
                  f"last_ms={rsummary['last_ms']}")
        print(f"log: {log}")
        return 0
    finally:
        shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
