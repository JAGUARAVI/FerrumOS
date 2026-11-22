#!/usr/bin/env python3
"""Drive the in-kernel console benchmark and check the fast path wins.

The kernel's `bench` command runs both console renderers on the same boot:
the pre-optimisation pixel-by-pixel path and the row-mask/dirty-row path.
This script boots the image through ``tools/test_qemu.py`` with a long
timeout (the legacy reference path is intentionally slow under TCG), parses
the median cycle counts, and fails if the fast path stops winning on text
output or scrolling.

It is opt-in (about six minutes on a shared TCG host, because the legacy
reference path is deliberately slow) and is not part of ``make test``.

Usage:
    python3 tests/console/console_test.py
    python3 tests/console/console_test.py --mode uefi --image build/ferrum-uefi.img
    python3 tests/console/console_test.py --timeout 1200 --log build/console.log
"""

from __future__ import annotations

import argparse
import os
import re
import subprocess
import sys
import tempfile

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
DEFAULT_IMAGE = os.path.join(ROOT, "build", "ferrum-bios.img")

ROW_RE = re.compile(
    r"^\s+(print 16 KiB|1000 lines/17 KB|clear x10|scroll x1000 line|scroll x1000)\s+"
    r"legacy\s+(\d+) cyc\s*/\s*(\d+) ns\s+"
    r"fast\s+(\d+) cyc\s*/\s*(\d+) ns\s+"
    r"(\d+)\.(\d+)x faster",
    re.MULTILINE,
)

# A conservative lower bound: the measured ratios are far larger, but the
# host is shared and TCG timing is noisy.
MIN_RATIO = {
    "print 16 KiB": 2.0,
    "1000 lines/17 KB": 10.0,
    "scroll x1000": 10.0,
    "scroll x1000 line": 1.0,
}


def run_harness(image: str, mode: str, timeout: int, log: str, qemu: str) -> int:
    with tempfile.NamedTemporaryFile("w", suffix=".txt", delete=False) as fh:
        fh.write("bench\nshutdown\n")
        cases = fh.name
    cmd = [
        sys.executable,
        os.path.join(ROOT, "tools", "test_qemu.py"),
        "--image", image,
        "--mode", mode,
        "--commands", cases,
        "--timeout", str(timeout),
        "--log", log,
        "--qemu", qemu,
    ]
    try:
        proc = subprocess.run(cmd, cwd=ROOT)
        return proc.returncode
    finally:
        try:
            os.unlink(cases)
        except OSError:
            pass


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--image", default=DEFAULT_IMAGE)
    ap.add_argument("--mode", choices=("bios", "uefi"), default="bios")
    ap.add_argument("--timeout", type=int, default=900,
                    help="per-step harness timeout (default: 900 s, TCG)")
    ap.add_argument("--log", default=os.path.join(ROOT, "build", "console-bench.log"))
    ap.add_argument("--qemu", default=os.environ.get("QEMU", "qemu-system-x86_64"))
    args = ap.parse_args()

    image = os.path.abspath(args.image)
    log = os.path.abspath(args.log)
    if not os.path.exists(image):
        print(f"error: image not found: {image}", file=sys.stderr)
        return 2

    os.makedirs(os.path.dirname(log), exist_ok=True)
    rc = run_harness(image, args.mode, args.timeout, log, args.qemu)
    if rc != 0:
        print(f"error: harness failed (exit {rc}); see {log}", file=sys.stderr)
        return 1

    try:
        with open(log, "r", errors="replace") as fh:
            text = fh.read()
    except OSError as exc:
        print(f"error: cannot read {log}: {exc}", file=sys.stderr)
        return 1

    rows = {}
    for m in ROW_RE.finditer(text):
        name = m.group(1)
        rows[name] = {
            "legacy_cyc": int(m.group(2)),
            "legacy_ns": int(m.group(3)),
            "fast_cyc": int(m.group(4)),
            "fast_ns": int(m.group(5)),
        }

    expected = ["print 16 KiB", "1000 lines/17 KB", "clear x10",
                "scroll x1000", "scroll x1000 line"]
    missing = [name for name in expected if name not in rows]
    if missing:
        print("error: console benchmark rows missing: " + ", ".join(missing),
              file=sys.stderr)
        print(f"see {log}", file=sys.stderr)
        return 1

    print("console benchmark (medians from the same boot):")
    ok = True
    for name in expected:
        r = rows[name]
        ratio = r["legacy_cyc"] / max(1, r["fast_cyc"])
        print(
            f"  {name:<18} legacy {r['legacy_ns']/1e6:10.3f} ms   "
            f"fast {r['fast_ns']/1e6:10.3f} ms   {ratio:7.1f}x"
        )
        floor = MIN_RATIO.get(name)
        if floor is not None and ratio < floor:
            print(
                f"    FAIL: expected at least {floor:.1f}x faster, got {ratio:.1f}x",
                file=sys.stderr,
            )
            ok = False

    print("console benchmark: " + ("PASS" if ok else "FAIL"))
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
