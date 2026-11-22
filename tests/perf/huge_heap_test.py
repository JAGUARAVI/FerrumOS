#!/usr/bin/env python3
"""Boot FerrumOS, run the in-kernel huge-page heap benchmark, and assert.

This is the regression driver for O6 (2 MiB pages for large heap
allocations).  It checks both the measured benchmark and the correctness
paths: 4 MiB/64 MiB aligned allocations, the 4 KiB alias control mapping,
fragmentation/reuse, forced legacy fallback and a clean ENOMEM.

Usage:
    python3 tests/perf/huge_heap_test.py [--image build/ferrum-bios.img]
            [--log build/perf-huge.log] [--timeout 1800]
"""

import argparse
import pathlib
import re
import subprocess
import sys
import tempfile

ROOT = pathlib.Path(__file__).resolve().parents[2]

REQUIRED = [
    (r"bench: huge-page heap \(threshold 2 MiB", "huge heap section"),
    (r"bench:   4 MiB x\d+: alloc", "4 MiB benchmark"),
    (r"bench:   64 MiB x\d+: alloc", "64 MiB benchmark"),
    (r"bench:     huge 2 MiB: copy", "huge copy line"),
    (r"bench:     4 KiB alias:", "4 KiB control line"),
    (r"bench:     alias/huge paired ratio:", "paired ratios"),
    (r"bench:   64 MiB huge allocation under fragmentation: OK", "fragmented 64 MiB alloc"),
    (r"bench:   small-block contents after free/reuse: OK", "fragmentation contents"),
    (r"bench:   64 MiB re-allocation after free: OK", "re-use"),
    (r"bench:   impossible request \(\d+ MiB\): clean ENOMEM", "clean ENOMEM"),
    (r"bench:   forced 4 KiB fallback for 4 MiB: OK", "forced fallback"),
    (r"bench: huge-page checks: PASS", "overall PASS"),
]


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--image", default=str(ROOT / "build/ferrum-bios.img"))
    ap.add_argument("--log", default=str(ROOT / "build/perf-huge.log"))
    ap.add_argument("--timeout", type=int, default=1800)
    args = ap.parse_args()

    image = pathlib.Path(args.image)
    log = pathlib.Path(args.log)
    if not image.exists():
        print(f"error: image not found: {image}", file=sys.stderr)
        return 2

    with tempfile.NamedTemporaryFile("w", suffix=".txt", delete=False) as tf:
        tf.write("bench\nshutdown\n")
        commands = tf.name
    try:
        cp = subprocess.run(
            [
                sys.executable,
                str(ROOT / "tools/test_qemu.py"),
                "--image",
                str(image),
                "--commands",
                commands,
                "--log",
                str(log),
                "--timeout",
                str(args.timeout),
            ],
            cwd=ROOT,
        )
    finally:
        pathlib.Path(commands).unlink(missing_ok=True)
    if cp.returncode != 0:
        print(f"error: QEMU harness failed ({cp.returncode}); see {log}", file=sys.stderr)
        return 1

    text = log.read_text(errors="replace")
    missing = [desc for pattern, desc in REQUIRED if not re.search(pattern, text)]
    if missing:
        print("FAIL: missing benchmark evidence: " + ", ".join(missing), file=sys.stderr)
        return 1

    print("PASS: huge-page heap benchmark and fallback paths")
    for line in text.splitlines():
        if line.startswith("bench:") or line.startswith("bench:   "):
            print("  " + line)
    return 0


if __name__ == "__main__":
    sys.exit(main())
