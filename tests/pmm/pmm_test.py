#!/usr/bin/env python3
"""Buddy-allocator gate: boot BIOS, run the PMM self-test and benchmark.

The in-kernel `pmmselftest` command exercises every buddy order (skipping
orders a guest cannot satisfy), contiguous and aligned allocation,
`alloc_page_below/above`, reservation refusal, cache draining and final free
accounting.  This driver turns those lines into a pass/fail gate and keeps the
serial log under build/.

Usage:
    python3 tests/pmm/pmm_test.py [--image build/ferrum-bios.img]
"""

from __future__ import annotations

import argparse
import os
import pathlib
import re
import subprocess
import sys
import tempfile

ROOT = pathlib.Path(__file__).resolve().parents[2]


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--image", default=str(ROOT / "build/ferrum-bios.img"))
    ap.add_argument("--log", default=str(ROOT / "build/pmm-test.log"))
    ap.add_argument("--timeout", type=int, default=900)
    args = ap.parse_args()

    image = pathlib.Path(args.image)
    if not image.exists():
        print(f"error: image not found: {image}; run make first", file=sys.stderr)
        return 2

    with tempfile.NamedTemporaryFile("w", suffix=".txt", delete=False) as tf:
        tf.write(
            "mem\n"
            "pmmselftest\n"
            "pmmbench 3\n"
            "shutdown\n"
        )
        commands = tf.name

    env = dict(os.environ)
    slots = str(ROOT / "tools" / "qemu-slots")
    env["PATH"] = slots + os.pathsep + env.get("PATH", "")
    env.setdefault("QEMU_SLOT_DIR", "/tmp/ferrum-buddy-qemu-slots")
    env.setdefault("QEMU_SLOTS", "1")
    env.setdefault("TEST_TMPDIR", "/dev/shm")
    try:
        cp = subprocess.run(
            [
                sys.executable,
                str(ROOT / "tools" / "test_qemu.py"),
                "--image",
                str(image),
                "--commands",
                commands,
                "--log",
                args.log,
                "--timeout",
                str(args.timeout),
            ],
            cwd=ROOT,
            env=env,
        )
    finally:
        pathlib.Path(commands).unlink(missing_ok=True)
    if cp.returncode != 0:
        print(f"error: serial harness failed ({cp.returncode}); see {args.log}",
              file=sys.stderr)
        return 1

    text = pathlib.Path(args.log).read_text(errors="replace")
    failures: list[str] = []
    if not re.search(r"pmmselftest: PASS", text):
        failures.append("pmmselftest did not PASS")
    m = re.search(r"pmmselftest: (\d+) checks, (\d+) failed, (\d+) skipped", text)
    checks = 0
    skipped = 0
    if not m:
        failures.append("missing self-test summary")
    else:
        checks = int(m.group(1))
        if int(m.group(2)) != 0:
            failures.append(f"{m.group(2)} self-test check(s) failed")
        skipped = int(m.group(3))
        if checks < 15:
            failures.append(f"only {checks} self-test checks ran")
    for row in ("alloc_free", "alloc_batch", "contig4m", "contig64m"):
        pat = rf"PMMBENCH {row} ops=(\d+) cycles=(\d+) cpo100=(\d+)"
        mm = re.search(pat, text)
        if not mm:
            failures.append(f"missing PMMBENCH {row} row")
        elif int(mm.group(1)) == 0 or int(mm.group(2)) == 0:
            failures.append(f"PMMBENCH {row} did not run")
    if "pmm: metadata " not in text:
        failures.append("mem did not report allocator metadata")
    if "pmm: refused free" in text or "pmm: double free" in text:
        failures.append("unexpected allocator fault during benchmark")

    if failures:
        print("FAIL: " + "; ".join(failures), file=sys.stderr)
        return 1
    print(f"PASS: PMM buddy self-test ({checks} checks, {skipped} skipped)")
    for line in text.splitlines():
        if line.startswith("PMMBENCH"):
            print("  " + line)
    return 0


if __name__ == "__main__":
    sys.exit(main())
