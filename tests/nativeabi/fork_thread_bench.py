#!/usr/bin/env python3
"""Matched native-vs-Linux fork/thread benchmark.

Boots one image with three programs and the same explicit workload:

  /bin/forkprobe          native SYS_FORK, 4 MiB COW + 8 MiB teardown
  /bin/threadprobe        native thread create/join, 16 threads x 3 rounds
  /disk/bin/forkbench-linux  static glibc fork/pthread, same bytes/counts

The image is built from build/ffs2.img with hostfs, so both sides run on the
same kernel, same disk and same QEMU invocation.  Results are medians over
--runs boots, normalised to ns per iteration/thread.  No speed claim is made
unless the compared workload is identical (same bytes, iteration count and
thread count).

Usage:
  python3 tests/nativeabi/fork_thread_bench.py --runs 3 --tag tcg-baseline
"""
from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import statistics
import subprocess
import sys
import tempfile

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
BUILD = os.path.join(ROOT, "build")
FS_BASE = os.path.join(BUILD, "ffs2.img")
KERNEL = os.path.join(BUILD, "kernel.bin")
STAGE1 = os.path.join(BUILD, "stage1.bin")
STAGE2 = os.path.join(BUILD, "stage2.bin")
BIOS = os.path.join(BUILD, "ferrum-bios.img")

FORK_ITERS = 6
TEARDOWN_ITERS = 6
THREADS = 16
ROUNDS = 3


class Fail(Exception):
    pass


def hostfs() -> str:
    exe = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
    if not os.path.exists(exe):
        env = dict(os.environ)
        env["PATH"] = env.get("HOME", "/root") + "/.cargo/bin:" + env.get("PATH", "")
        subprocess.run(["cargo", "build", "--release"],
                       cwd=os.path.join(ROOT, "hostfs"), check=True, env=env,
                       stdout=subprocess.DEVNULL)
    return exe


def make_disk(work: str) -> str:
    for p in (FS_BASE, KERNEL, STAGE1, STAGE2):
        if not os.path.exists(p):
            raise Fail(f"missing {p}; run make")
    fs = os.path.join(work, "ffs2.img")
    shutil.copyfile(FS_BASE, fs)
    src = os.path.join(ROOT, "tests", "nativeabi", "forkbench_linux.c")
    exe = os.path.join(work, "forkbench-linux")
    subprocess.run(["gcc", "-O2", "-static", "-pthread", src, "-o", exe],
                   check=True)
    subprocess.run([hostfs(), "--image", fs, "--put", exe,
                    "/bin/forkbench-linux"], check=True,
                   stdout=subprocess.DEVNULL)
    disk = os.path.join(work, "disk.img")
    subprocess.run([sys.executable, os.path.join(ROOT, "tools", "mkdisk.py"),
                    "--stage1", STAGE1, "--stage2", STAGE2,
                    "--kernel", KERNEL, "--fs", fs, "--out", disk],
                   check=True, stdout=subprocess.DEVNULL)
    subprocess.run([sys.executable, os.path.join(ROOT, "tests", "net",
                                                 "fix_layout.py"),
                    "--image", disk, "--kernel", KERNEL,
                    "--esp", os.path.join(BUILD, "efi-fat.img"),
                    "--size-mb", "512"], check=True, stdout=subprocess.DEVNULL)
    return disk


def run_round(disk: str, work: str, run_idx: int, timeout: float,
              samples: int) -> bytes:
    cmds = os.path.join(work, f"cmds-{run_idx}.txt")
    with open(cmds, "w", encoding="ascii") as f:
        for sample in range(samples):
            native = (sample + run_idx) % 2 == 0
            if native:
                f.write("run /bin/forkprobe\nexpect:NATIVEFORK-RESULT PASS\n")
                f.write("linux /disk/bin/forkbench-linux\nexpect:LINUXFORK-RESULT PASS\n")
            else:
                f.write("linux /disk/bin/forkbench-linux\nexpect:LINUXFORK-RESULT PASS\n")
                f.write("run /bin/forkprobe\nexpect:NATIVEFORK-RESULT PASS\n")
        f.write("run /bin/threadprobe\nexpect:NATIVETHREAD-RESULT PASS\n")
        f.write("shutdown\n")
    log = os.path.join(work, f"run-{run_idx}.log")
    env = dict(os.environ)
    env["PATH"] = os.path.join(ROOT, "tools", "qemu-slots") + ":" + env.get("PATH", "")
    env.setdefault("QEMU_SLOTS", "1")
    env.setdefault("QEMU_SLOT_DIR", os.path.join(work, "slots"))
    env.setdefault("TEST_TMPDIR", work)
    r = subprocess.run(
        [sys.executable, os.path.join(ROOT, "tools", "test_qemu.py"),
         "--image", disk, "--mode", "bios", "--timeout", str(timeout),
         "--commands", cmds, "--log", log],
        env=env, capture_output=True, text=True)
    if r.returncode != 0 or not os.path.exists(log):
        raise Fail(f"run {run_idx}: harness failed ({r.returncode})\n"
                   + (r.stdout or "")[-2000:])
    with open(log, "rb") as f:
        text = f.read()
    for marker in (b"NATIVEFORK-RESULT PASS", b"NATIVETHREAD-RESULT PASS",
                   b"LINUXFORK-RESULT PASS"):
        if marker not in text:
            raise Fail(f"run {run_idx}: missing {marker!r}\n"
                       + text.decode("utf-8", "replace")[-3000:])
    return text


def parse(text: bytes) -> dict[str, list[int]]:
    rows: dict[str, list[int]] = {}
    def grab(pattern: bytes, key: str):
        for m in re.finditer(pattern, text):
            rows.setdefault(key, []).append(int(m.group(1)))
    grab(rb"NATIVEFORK-METRIC fork_cow_ns=(\d+)", "native_fork_cow_total")
    grab(rb"NATIVEFORK-METRIC .*?teardown_ns=(\d+)", "native_teardown_total")
    grab(rb"NATIVEFORK-METRIC .*?fork_empty_ns=(\d+)", "native_fork_empty_total")
    grab(rb"NATIVETHREAD-METRIC create_join_ns=(\d+)", "native_thread_total")
    grab(rb"LINUXFORK fork_cow_ns=(\d+)", "linux_fork_cow_total")
    grab(rb"LINUXFORK teardown_ns=(\d+)", "linux_teardown_total")
    grab(rb"LINUXFORK fork_empty_ns=(\d+)", "linux_fork_empty_total")
    grab(rb"LINUXTHREAD create_join_ns=(\d+)", "linux_thread_total")
    return rows


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--runs", type=int, default=3)
    ap.add_argument("--samples", type=int, default=2)
    ap.add_argument("--timeout", type=float, default=360.0)
    ap.add_argument("--tag", default="tcg")
    ap.add_argument("--out", default=None)
    args = ap.parse_args()
    work = tempfile.mkdtemp(prefix="ferrum-forkbench-",
                            dir=os.environ.get("TEST_TMPDIR") or None)
    try:
        disk = make_disk(work)
        per_run = []
        for i in range(args.runs):
            text = run_round(disk, work, i + 1, args.timeout, max(1, args.samples))
            rows = parse(text)
            # Median across the alternating samples inside one boot, so native
            # and Linux see the same host conditions.
            rows = {k: [int(statistics.median(v))] for k, v in rows.items()}
            per_run.append(rows)
            native_fork = statistics.median(rows["native_fork_cow_total"]) / FORK_ITERS
            linux_fork = statistics.median(rows["linux_fork_cow_total"]) / FORK_ITERS
            native_thr = statistics.median(rows["native_thread_total"]) / THREADS
            linux_thr = statistics.median(rows["linux_thread_total"]) / THREADS
            print(f"run {i+1}: fork_cow native={native_fork/1e6:.2f}ms "
                  f"linux={linux_fork/1e6:.2f}ms | thread native={native_thr/1e3:.1f}us "
                  f"linux={linux_thr/1e3:.1f}us")
        keys = ("native_fork_cow_total", "native_teardown_total",
                "native_fork_empty_total", "native_thread_total",
                "linux_fork_cow_total", "linux_teardown_total",
                "linux_fork_empty_total", "linux_thread_total")
        med = {}
        for k in keys:
            vals = [statistics.median(r[k]) for r in per_run if k in r]
            if len(vals) != len(per_run):
                raise Fail(f"metric {k} missing in at least one run")
            med[k] = statistics.median(vals)
        norm = {
            "fork_empty": (med["native_fork_empty_total"] / FORK_ITERS,
                           med["linux_fork_empty_total"] / FORK_ITERS),
            "fork_cow": (med["native_fork_cow_total"] / FORK_ITERS,
                         med["linux_fork_cow_total"] / FORK_ITERS),
            "teardown": (med["native_teardown_total"] / TEARDOWN_ITERS,
                         med["linux_teardown_total"] / TEARDOWN_ITERS),
            "thread_create_join": (med["native_thread_total"] / THREADS,
                                   med["linux_thread_total"] / THREADS),
        }
        print()
        print("matched workload (median per boot; native vs Linux):")
        print("| workload | native | linux | native/linux |")
        print("|---|---:|---:|---:|")
        out = {"tag": args.tag, "runs": args.runs, "metrics": {}}
        for name, (nv, lx) in norm.items():
            print(f"| {name} | {nv/1e6:.3f} ms | {lx/1e6:.3f} ms | {nv/lx:.3f} |")
            out["metrics"][name] = {"native_ns": nv, "linux_ns": lx,
                                    "ratio": nv / lx}
        out["raw"] = med
        print()
        print("Workload: 4 MiB COW touch+wait, 8 MiB child teardown+wait, "
              "16 noop thread create+join.  QEMU TCG only.")
        if args.out:
            os.makedirs(args.out, exist_ok=True)
            with open(os.path.join(args.out, "summary.json"), "w") as f:
                json.dump(out, f, indent=2)
            print(f"wrote {os.path.join(args.out, 'summary.json')}")
        return 0
    except Fail as exc:
        print(f"FORKBENCH: FAIL {exc}")
        return 1
    finally:
        if os.environ.get("FORKBENCH_KEEP") != "1":
            shutil.rmtree(work, ignore_errors=True)
        else:
            print(f"work: {work}")


if __name__ == "__main__":
    sys.exit(main())
