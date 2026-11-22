#!/usr/bin/env python3
"""Host unit test for the exact HTTP/2 + HPACK source used by the browser.

Compiles user/browser/http2.rs and the generated RFC 7541 table with
`rustc --test` through tests/browser/http2/unit_runner.rs, then runs the
tests.  This is the fast gate before the QEMU HTTP/2 matrix.
"""

from __future__ import annotations

import os
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.dirname(
    os.path.abspath(__file__)))))
BUILD = os.path.join(ROOT, "build")
RUNNER = os.path.join(ROOT, "tests", "browser", "http2", "unit_runner.rs")


def main() -> int:
    os.makedirs(BUILD, exist_ok=True)
    out = os.path.join(BUILD, "hpack-unit")
    r = subprocess.run(
        ["rustc", "--edition", "2021", "--test", "-o", out, RUNNER],
        cwd=ROOT, capture_output=True, text=True)
    if r.returncode != 0:
        print(r.stderr[-4000:], file=sys.stderr)
        print("RESULT: FAIL (unit build)")
        return 1
    r = subprocess.run([out], capture_output=True, text=True)
    sys.stdout.write(r.stdout)
    sys.stderr.write(r.stderr)
    if r.returncode != 0:
        print("RESULT: FAIL (hpack/framing unit tests)")
        return 1
    passed = sum(1 for line in r.stdout.splitlines() if line.startswith("test ")
                 and line.endswith("... ok"))
    print(f"RESULT: PASS ({passed} HTTP/2/HPACK unit tests)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
