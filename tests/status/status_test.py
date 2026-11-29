#!/usr/bin/env python3
"""`/bin/status` gate: live system status on BIOS and UEFI.

The command is a diagnostic, not a benchmark.  The gate checks the 0.1.3
version, native ABI line, live mount list, memory/storage/network/session/
process/audit sections, the one-line and canonical `--json` forms, and that
uname was bumped in the same build.

Usage:
  python3 tests/status/status_test.py
  python3 tests/status/status_test.py --capture [OUT.png]
"""
from __future__ import annotations

import argparse
import os
import subprocess
import sys
import tempfile

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
BUILD = os.path.join(ROOT, "build")
TEST_QEMU = os.path.join(ROOT, "tools", "test_qemu.py")

CASES = """
run /bin/uname
expect:FerrumOS 0\\.1\\.3 x86_64

run /bin/status --json
expect:"schema":"ferrum-status/1"
expect:"version":"0\\.1\\.3"
expect:"source":"syscalls"
expect:"cpu_count":[1-9]
expect:"warnings":
expect:"failures":
expect:"net":\\{
expect:"mounts":\\[
expect:"top":\\[

run /bin/status --no-color --help
expect:live report for identity
expect:disable ANSI colour
expect:neofetch-style

run /bin/status --short --no-color
expect:FerrumOS 0\\.1\\.3
expect:task

run /bin/status --fetch --no-color
expect:F E R R U M O S
expect:OS: FerrumOS 0\\.1\\.3
expect:Health:

clear
run /bin/status --no-color
expect:FERRUMOS STATUS  v0\\.1\\.3
expect:identity   FerrumOS 0\\.1\\.3 x86_64
expect:native ABI v2
expect:memory
expect:storage
expect:network
expect:session
expect:privilege
expect:processes
expect:activity
expect:health
expect:(all checks passed|warning)
expect:(ferrumfs2|serial recovery console)
"""

CAPTURE_CASES = """
clear
run /bin/status --fetch
expect:Health:
"""


def run_one(mode: str, cases_text: str = CASES, timeout: int = 900) -> bool:
    image = os.path.join(BUILD, f"ferrum-{mode}.img")
    if not os.path.exists(image):
        print(f"status: missing {image}; run make first", file=sys.stderr)
        return False
    tmp = tempfile.mkdtemp(prefix=f"ferrum-status-{mode}-",
                           dir=os.environ.get("TEST_TMPDIR") or None)
    cases = os.path.join(tmp, "cases.txt")
    with open(cases, "w") as f:
        f.write(cases_text)
    log = os.path.join(tmp, "qemu.log")
    shot = os.path.join(tmp, "status.ppm")
    cmd = [
        sys.executable, TEST_QEMU,
        "--image", image,
        "--mode", mode,
        "--commands", cases,
        "--timeout", str(timeout),
        "--boot-timeout", str(timeout),
        "--log", log,
        "--screenshot", shot,
        "--settle-quiet", "0.2",
    ]
    env = dict(os.environ)
    env["QEMU_SLOTS"] = env.get("QEMU_SLOTS", "1")
    print(f"== system status: {mode}", flush=True)
    r = subprocess.run(cmd, cwd=ROOT, env=env, check=False)
    if r.returncode != 0:
        print(f"status: {mode} FAILED (exit {r.returncode}); log: {log}",
              file=sys.stderr)
        try:
            with open(log, "r", errors="replace") as f:
                print(f.read()[-4000:], file=sys.stderr)
        except OSError:
            pass
        return False
    cap = os.environ.get("STATUS_CAPTURE")
    if mode == "bios" and cap:
        try:
            from PIL import Image
        except ImportError:
            print("status: Pillow is required for STATUS_CAPTURE", file=sys.stderr)
            return False
        Image.open(shot).save(cap)
        print(f"  wrote {cap}", flush=True)
    print(f"  PASS {mode}: status sections, JSON schema, version and ABI",
          flush=True)
    return True


def capture(path: str) -> int:
    image = os.path.join(BUILD, "ferrum-bios.img")
    if not os.path.exists(image):
        print(f"status: missing {image}; run make first", file=sys.stderr)
        return 2
    old = os.environ.get("STATUS_CAPTURE")
    os.environ["STATUS_CAPTURE"] = path
    try:
        return 0 if run_one("bios", CAPTURE_CASES) else 1
    finally:
        if old is None:
            os.environ.pop("STATUS_CAPTURE", None)
        else:
            os.environ["STATUS_CAPTURE"] = old


def main() -> int:
    ap = argparse.ArgumentParser(add_help=True)
    ap.add_argument("--capture", nargs="?", const=os.path.join(
        ROOT, "docs", "media", "system-status.png"),
        help="capture the BIOS framebuffer after `run /bin/status`")
    a = ap.parse_args()
    if a.capture:
        return capture(a.capture)
    ok = True
    for mode in ("bios", "uefi"):
        if not run_one(mode):
            ok = False
    if ok:
        print("STATUS: PASS (BIOS + UEFI; values from SYS_* syscalls)", flush=True)
        return 0
    print("STATUS: FAIL", file=sys.stderr)
    return 1


if __name__ == "__main__":
    sys.exit(main())
