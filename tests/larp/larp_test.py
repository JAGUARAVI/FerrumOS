#!/usr/bin/env python3
"""`/bin/larp` gate: the honest LARP report on BIOS and UEFI.

The report is a joke, but its numbers are not: the test checks the v0.1.3
version string, the native ABI line, the live mount list, the session state
and the machine-readable `--json` form.  It also proves `uname` was bumped in
the same build, so the report cannot claim a release the kernel does not
report.

Usage:
  python3 tests/larp/larp_test.py
  python3 tests/larp/larp_test.py --capture [OUT.png]   # media capture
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

run /bin/larp --json
expect:"schema":"ferrum-larp/1"
expect:"version":"0\\.1\\.3"
expect:"fabricated_metrics":0
expect:"cpu_count":[1-9]
expect:"mounts":\\[

run /bin/larp --help
expect:deterministic report
expect:No fabricated benchmarks

clear
run /bin/larp
expect:L A R P   R E P O R T   v0\\.1\\.3
expect:native ABI \\.+ v2 syscall
expect:fabricated metrics \\.+ 0
expect:CERTIFIED NON-LARP
expect:(ferrumfs2|recovery console)
"""


def run_one(mode: str, timeout: int = 900) -> bool:
    image = os.path.join(BUILD, f"ferrum-{mode}.img")
    if not os.path.exists(image):
        print(f"larp: missing {image}; run make first", file=sys.stderr)
        return False
    tmp = tempfile.mkdtemp(prefix=f"ferrum-larp-{mode}-",
                           dir=os.environ.get("TEST_TMPDIR") or None)
    cases = os.path.join(tmp, "cases.txt")
    with open(cases, "w") as f:
        f.write(CASES)
    log = os.path.join(tmp, "qemu.log")
    shot = os.path.join(tmp, "larp.ppm")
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
    print(f"== larp report: {mode}", flush=True)
    r = subprocess.run(cmd, cwd=ROOT, env=env, check=False)
    if r.returncode != 0:
        print(f"larp: {mode} FAILED (exit {r.returncode}); log: {log}",
              file=sys.stderr)
        try:
            with open(log, "r", errors="replace") as f:
                tail = f.read()[-4000:]
            print(tail, file=sys.stderr)
        except OSError:
            pass
        return False
    cap = os.environ.get("LARP_CAPTURE")
    if mode == "bios" and cap:
        try:
            from PIL import Image
        except ImportError:
            print("larp: Pillow is required for LARP_CAPTURE", file=sys.stderr)
            return False
        Image.open(shot).save(cap)
        print(f"  wrote {cap}", flush=True)
    print(f"  PASS {mode}: live facts, JSON schema, version and ABI", flush=True)
    return True


def capture(path: str) -> int:
    """Run `larp` on BIOS and save the QMP framebuffer as a PNG."""
    image = os.path.join(BUILD, "ferrum-bios.img")
    if not os.path.exists(image):
        print(f"larp: missing {image}; run make first", file=sys.stderr)
        return 2
    tmp = tempfile.mkdtemp(prefix="ferrum-larp-shot-",
                           dir=os.environ.get("TEST_TMPDIR") or None)
    cases = os.path.join(tmp, "case.txt")
    with open(cases, "w") as f:
        f.write("clear\nrun /bin/larp\nexpect:CERTIFIED NON-LARP\n")
    ppm = os.path.join(tmp, "larp.ppm")
    log = os.path.join(tmp, "qemu.log")
    cmd = [
        sys.executable, TEST_QEMU,
        "--image", image, "--mode", "bios",
        "--commands", cases, "--timeout", "900", "--boot-timeout", "900",
        "--log", log, "--screenshot", ppm,
        "--settle-quiet", "0.3",
    ]
    env = dict(os.environ)
    env["QEMU_SLOTS"] = env.get("QEMU_SLOTS", "1")
    r = subprocess.run(cmd, cwd=ROOT, env=env, check=False)
    if r.returncode != 0 or not os.path.exists(ppm):
        print(f"larp: capture failed (exit {r.returncode}); log: {log}",
              file=sys.stderr)
        return 1
    try:
        from PIL import Image
    except ImportError:
        print("larp: Pillow is required for --capture (pip install Pillow)",
              file=sys.stderr)
        return 2
    Image.open(ppm).save(path)
    print(f"larp: wrote {path}", flush=True)
    return 0


def main() -> int:
    ap = argparse.ArgumentParser(add_help=True)
    ap.add_argument("--capture", nargs="?", const=os.path.join(
        ROOT, "docs", "media", "larp-console.png"),
        help="capture the BIOS framebuffer after `run /bin/larp`")
    a = ap.parse_args()
    if a.capture:
        return capture(a.capture)
    ok = True
    for mode in ("bios", "uefi"):
        if not run_one(mode):
            ok = False
    if ok:
        print("LARP: PASS (BIOS + UEFI; 0 fabricated metrics)", flush=True)
        return 0
    print("LARP: FAIL", file=sys.stderr)
    return 1


if __name__ == "__main__":
    sys.exit(main())
