#!/usr/bin/env python3
"""`/bin/htop` and `/bin/flex` gate on BIOS and UEFI.

The serial console is not a termios terminal, so the real screen programs are
driven through a native PTY probe (`/bin/tuiprobe`): it spawns each program,
waits for its first frame, sends real keys, checks `q` exits 0, and checks the
exact initial termios was restored.  That is the same terminal path a desktop
terminal or an external PTY uses.

Usage: python3 tests/tui/tui_test.py
"""
from __future__ import annotations

import os
import subprocess
import sys
import tempfile

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
BUILD = os.path.join(ROOT, "build")
TEST_QEMU = os.path.join(ROOT, "tools", "test_qemu.py")

CASES = """
run /bin/tuiprobe
expect:TUI-OK HTOP-READY
expect:TUI-OK HTOP-TABLE
expect:TUI-OK HTOP-SCHED
expect:TUI-OK HTOP-QUIT
expect:TUI-OK FLEX-READY
expect:TUI-OK FLEX-ART
expect:TUI-OK FLEX-PANEL
expect:TUI-OK FLEX-QUIT
expect:TUI-RESULT PASS
"""


def run_one(mode: str, timeout: int = 900) -> bool:
    image = os.path.join(BUILD, f"ferrum-{mode}.img")
    if not os.path.exists(image):
        print(f"tui: missing {image}; run make first", file=sys.stderr)
        return False
    tmp = tempfile.mkdtemp(prefix=f"ferrum-tui-{mode}-",
                           dir=os.environ.get("TEST_TMPDIR") or None)
    cases = os.path.join(tmp, "cases.txt")
    with open(cases, "w") as f:
        f.write(CASES)
    log = os.path.join(tmp, "qemu.log")
    shot = os.path.join(tmp, "tui.ppm")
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
    print(f"== TUI: {mode}", flush=True)
    r = subprocess.run(cmd, cwd=ROOT, env=env, check=False)
    if r.returncode != 0:
        print(f"tui: {mode} FAILED (exit {r.returncode}); log: {log}",
              file=sys.stderr)
        try:
            with open(log, "r", errors="replace") as f:
                print(f.read()[-5000:], file=sys.stderr)
        except OSError:
            pass
        return False
    print(f"  PASS {mode}: htop/flex PTY, keys, termios restore", flush=True)
    return True


def main() -> int:
    ok = True
    for mode in ("bios", "uefi"):
        if not run_one(mode):
            ok = False
    if ok:
        print("TUI: PASS (BIOS + UEFI; htop + flex through real PTYs)", flush=True)
        return 0
    print("TUI: FAIL", file=sys.stderr)
    return 1


if __name__ == "__main__":
    sys.exit(main())
