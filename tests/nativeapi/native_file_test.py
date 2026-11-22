#!/usr/bin/env python3
"""Native file API gate: open flags, read/write/seek, fstat, ftruncate,
rmdir, chmod/chown, hard links, symlinks, readlink and O_NOFOLLOW.

Runs /bin/fsprobe on both BIOS and UEFI.  The probe is a freestanding native
ELF, so this also proves the new syscalls are reachable through `int 0x80`.
"""

from __future__ import annotations

import os
import subprocess
import sys
import tempfile

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
CASES = """run /bin/fsprobe
expect:NATIVEFS-OK
shutdown
"""


def run_one(mode: str, image: str, log: str) -> tuple[bool, str]:
    if not os.path.exists(image):
        return False, f"missing image {image}"
    with tempfile.NamedTemporaryFile("w", suffix=".txt", delete=False) as f:
        f.write(CASES)
        cases = f.name
    try:
        cmd = [
            sys.executable,
            os.path.join(ROOT, "tools", "test_qemu.py"),
            "--image",
            image,
            "--mode",
            mode,
            "--commands",
            cases,
            "--log",
            log,
        ]
        try:
            proc = subprocess.run(
                cmd, cwd=ROOT, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                text=True, timeout=300,
            )
        except subprocess.TimeoutExpired:
            return False, f"{mode}: timeout"
        out = proc.stdout or ""
        log_text = ""
        try:
            with open(log, "r", errors="replace") as lf:
                log_text = lf.read()
        except OSError:
            pass
        if proc.returncode != 0:
            return False, f"{mode}: exit {proc.returncode}\n{out[-2000:]}"
        if "NATIVEFS-OK" not in log_text:
            return False, f"{mode}: NATIVEFS-OK missing from serial log\n{out[-2000:]}"
        if "RESULT: PASS" not in out:
            return False, f"{mode}: RESULT not PASS\n{out[-2000:]}"
        return True, f"{mode}: PASS ({os.path.basename(log)})"
    finally:
        os.unlink(cases)


def main() -> int:
    failures = 0
    for mode, image in (
        ("bios", os.path.join(ROOT, "build", "ferrum-bios.img")),
        ("uefi", os.path.join(ROOT, "build", "ferrum-uefi.img")),
    ):
        log = os.path.join(ROOT, "build", f"nativeapi-{mode}.log")
        ok, msg = run_one(mode, image, log)
        print(msg)
        if not ok:
            failures += 1
        else:
            print(f"  log: {log}")
    if failures:
        print(f"NATIVEAPI: FAIL ({failures} firmware target(s))")
        return 1
    print("NATIVEAPI: PASS (BIOS + UEFI)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
