#!/usr/bin/env python3
"""Paired native-only A/B for the ABI lane.

Boots two kernels with the *same* probe binary and the same fixture, runs the
native workload set in each, and repeats the pair `--rounds` times.  The
alternating order means a host slowdown hits both sides of a pair, so the
per-pair native delta (before/after, same workload) is the measurement.  The
Linux column is intentionally absent: this harness answers "did the native
kernel get faster", while `bench2.py` answers "is native faster than Linux"
inside one boot.

Usage:
  python3 tests/perf/paired_ab.py --before /tmp/kernel-before.bin \
      --after build/kernel.bin --rounds 3 --tag abi-lane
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
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from run_bench import BIOS, BUILD, FS_BASE, PROMPT, Qemu  # noqa: E402
import bench2  # noqa: E402

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
TSC_RE = re.compile(rb"TSC (\d+)\.(\d{3}) GHz")


def run_native(work: str, kernel: str, native: str, timeout: float):
    fs = os.path.join(work, "ffs2.img")
    shutil.copyfile(FS_BASE, fs)
    subprocess.run(["hostfs/target/release/hostfs", "--image", fs,
                    "--put", native, "/bin/abibench2"],
                   check=True, stdout=subprocess.DEVNULL)
    disk = os.path.join(work, "disk.img")
    subprocess.run(
        [sys.executable, os.path.join(ROOT, "tools", "mkdisk.py"),
         "--stage1", os.path.join(BUILD, "stage1.bin"),
         "--stage2", os.path.join(BUILD, "stage2.bin"),
         "--kernel", kernel, "--fs", fs, "--out", disk],
        check=True, stdout=subprocess.DEVNULL)
    q = Qemu(disk)
    try:
        q.start()
        boot = q.read_until(PROMPT, 420)
        if b"FerrumOS" not in boot:
            raise RuntimeError("no boot prompt")
        q.send("run /disk/bin/abibench2 all")
        out = q.read_until(PROMPT, timeout)
        if b"NATIVE2-BENCH done" not in out:
            raise RuntimeError("probe did not finish\n"
                               + out.decode("utf-8", "replace")[-2000:])
        q.send("shutdown")
        time.sleep(1)
        return bench2.parse_rows(out)
    finally:
        q.stop()


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--before", required=True)
    ap.add_argument("--after", default=os.path.join(BUILD, "kernel.bin"))
    ap.add_argument("--rounds", type=int, default=3)
    ap.add_argument("--timeout", type=float, default=900.0)
    ap.add_argument("--tag", default="paired")
    args = ap.parse_args()

    outdir = os.path.join(ROOT, "tests", "perf", "results", args.tag)
    os.makedirs(outdir, exist_ok=True)
    work = tempfile.mkdtemp(prefix="ferrum-paired-build-")
    native = os.path.join(work, "abibench2")
    bench2.build_native(native)

    pairs = []
    for r in range(1, args.rounds + 1):
        # Alternate the order so neither side always runs on the "warm" slot.
        order = [("before", args.before), ("after", args.after)]
        if r % 2 == 0:
            order.reverse()
        got = {}
        for label, kern in order:
            w = tempfile.mkdtemp(prefix=f"ferrum-paired-{label}-")
            try:
                got[label] = run_native(w, kern, native, args.timeout)
            finally:
                shutil.rmtree(w, ignore_errors=True)
        pairs.append(got)
        print(f"round {r}/{args.rounds}: "
              f"{len(got['before'])} before rows, {len(got['after'])} after rows")

    names = sorted({k.split("/", 1)[1] for p in pairs for k in p["before"]})
    table = {}
    for n in names:
        bvals = [p["before"][f"NATIVE/{n}"]["total"] / p["before"][f"NATIVE/{n}"]["n"]
                 for p in pairs if f"NATIVE/{n}" in p["before"]]
        avals = [p["after"][f"NATIVE/{n}"]["total"] / p["after"][f"NATIVE/{n}"]["n"]
                 for p in pairs if f"NATIVE/{n}" in p["after"]]
        if not bvals or not avals:
            continue
        table[n] = {
            "before": bvals, "after": avals,
            "before_median": statistics.median(bvals),
            "after_median": statistics.median(avals),
        }

    md = [f"# Paired native A/B: {args.tag}", "",
          f"- {len(pairs)} paired boots, alternating order",
          "- cycles/op are guest TSC ticks under QEMU TCG; the per-pair delta",
          "  is the measurement because both kernels run in the same session.",
          "", "| workload | before cyc/op | after cyc/op | before/after |",
          "|---|---:|---:|---:|"]
    summary = {}
    for n in names:
        if n not in table:
            continue
        t = table[n]
        ratio = t["before_median"] / t["after_median"]
        summary[n] = ratio
        md.append(f"| {n} | {t['before_median']:.0f} | "
                  f"{t['after_median']:.0f} | {ratio:.2f}x |")
    text = "\n".join(md) + "\n"
    with open(os.path.join(outdir, "summary.md"), "w") as f:
        f.write(text)
    with open(os.path.join(outdir, "summary.json"), "w") as f:
        json.dump({"tag": args.tag, "pairs": pairs, "medians": table,
                   "ratios": summary}, f, indent=2)
    print()
    print(text)
    shutil.rmtree(work, ignore_errors=True)
    return 0


if __name__ == "__main__":
    sys.exit(main())
