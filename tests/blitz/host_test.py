#!/usr/bin/env python3
"""Host reference test for the pinned Blitz HTML/CSS renderer.

Builds the prototype with Cargo, renders tests/blitz/fixture.html to an RGB PPM,
checks layout/paint/content pixels and writes a PNG under build/blitz/.
"""
from __future__ import annotations

import os
import subprocess
import sys

from blitz_common import (
    BUILD,
    FIXTURE,
    build_proto,
    check_fixture,
    read_ppm,
    write_png,
)


def main() -> int:
    _, host, so = build_proto()
    out_dir = os.path.join(BUILD, "blitz")
    os.makedirs(out_dir, exist_ok=True)
    ppm = os.path.join(out_dir, "reference.ppm")

    print("Blitz host reference render")
    print(f"  host renderer: {host}")
    print(f"  shared object: {so} ({os.path.getsize(so)} bytes)")
    print(f"  fixture: {FIXTURE}")
    subprocess.run([host, FIXTURE, ppm, "640", "480"], check=True)

    failures = check_fixture(ppm, "host")
    width, height, pixels = read_ppm(ppm)
    png = os.path.join(out_dir, "reference.png")
    write_png(png, width, height, pixels)
    print(f"  evidence PNG: {png} ({os.path.getsize(png)} bytes)")

    if failures:
        for failure in failures:
            print("  FAIL", failure)
        print("  RESULT: FAIL")
        return 1
    print("  PASS host Blitz parses HTML, resolves CSS, lays out flexbox and paints text")
    print("  PASS 640x480 RGB PPM with deterministic solid-region pixel checks")
    print("  PASS PNG evidence written under build/blitz/")
    print("  RESULT: PASS")
    return 0


if __name__ == "__main__":
    sys.exit(main())
