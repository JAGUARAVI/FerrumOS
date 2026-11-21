#!/usr/bin/env python3
"""Compare two sets of run_bench.py runs pair by pair.

Usage:
  python3 tests/perf/compare.py tests/perf/results/ab-base \
                                  tests/perf/results/ab-opt --label opt

Each directory must contain run1.log, run2.log, ... from the same number of
boots.  Runs are paired by index; the per-pair ratio of cycles/op cancels most
of the host-load drift that affects whole boots.

Native workloads are unchanged by Linux ABI patches, so their ratio is a
control: a control far from 1.00 means the pair was noisy (or the native
kernel code changed).
"""
from __future__ import annotations

import argparse
import json
import os
import re
import statistics
import sys

LINE_RE = re.compile(
    rb"^(NATIVE|LINUX) (\S+) n=(\d+) total=(\d+) cpo100=(\d+)\s*$", re.M
)


def load(d: str) -> dict[int, dict[str, float]]:
    runs = {}
    i = 1
    while True:
        p = os.path.join(d, f"run{i}.log")
        if not os.path.exists(p):
            break
        rows = {}
        with open(p, "rb") as f:
            for m in LINE_RE.finditer(f.read()):
                key = f"{m.group(1).decode()}/{m.group(2).decode()}"
                rows[key] = int(m.group(4)) / int(m.group(3))
        runs[i] = rows
        i += 1
    return runs


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("baseline")
    ap.add_argument("optimized")
    ap.add_argument("--label", default="opt")
    ap.add_argument("--out", default=None)
    args = ap.parse_args()

    base = load(args.baseline)
    opt = load(args.optimized)
    n = min(len(base), len(opt))
    if n == 0:
        print("no runs found")
        return 1
    keys = sorted(set.intersection(*(set(base[i]) for i in range(1, n + 1)),
                                   *(set(opt[i]) for i in range(1, n + 1))))

    rows = []
    for k in keys:
        b = [base[i][k] for i in range(1, n + 1)]
        o = [opt[i][k] for i in range(1, n + 1)]
        ratios = [o[j] / b[j] for j in range(n)]
        rows.append((k, statistics.median(b), statistics.median(o),
                     statistics.median(ratios), min(ratios), max(ratios)))

    md = [f"# A/B comparison: baseline vs {args.label}", ""]
    md.append(f"- paired boots: {n}")
    md.append("- values are guest TSC cycles/op; ratio = optimized/baseline")
    md.append("- native rows are a control (kernel native path unchanged)")
    md.append("")
    md.append("| workload | base cyc/op | opt cyc/op | median ratio | "
              "min..max ratio |")
    md.append("|---|---:|---:|---:|---:|")
    for k, b, o, r, lo, hi in rows:
        md.append(f"| {k} | {b:.1f} | {o:.1f} | {r:.3f} | {lo:.3f}..{hi:.3f} |")
    text = "\n".join(md) + "\n"
    print(text)
    if args.out:
        with open(os.path.join(args.out, "comparison.md"), "w") as f:
            f.write(text)
        with open(os.path.join(args.out, "comparison.json"), "w") as f:
            json.dump({k: {"base": b, "opt": o, "ratio": r,
                           "min": lo, "max": hi}
                       for k, b, o, r, lo, hi in rows}, f, indent=2)
    return 0


if __name__ == "__main__":
    sys.exit(main())
