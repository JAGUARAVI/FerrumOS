#!/usr/bin/env python3
"""Native per-task working-directory gate (BIOS and UEFI).

The native ABI had no cwd: `vfs::resolve_walk` rejected any path that did not
start with `/`, so every tool failed on a relative operand while the native
shell kept only a logical `PWD` string.  `/bin/cwdprobe` proves the kernel-side
fix end to end:

  * `SYS_CHDIR` (106) / `SYS_GETCWD` (107) exist and behave;
  * `getcwd` reports `/` for a fresh native task;
  * `.`, `..` and `..` at `/` resolve; an over-long relative path is rejected
    rather than truncated; a short `getcwd` buffer is `ERANGE`;
  * a failed `chdir` (ENOTDIR / ENOENT) leaves the cwd unchanged;
  * `fork` and `spawn` children inherit the cwd from the kernel;
  * `/bin/cat`, `/bin/grep`, `/bin/wc`, `/bin/du`, `/bin/find` and `/bin/stat`
    accept relative operands;
  * a real PTY `sh -i` drives the user report end to end: `cd /disk`, a bare
    `pwd`, `cat hello.txt`, `cd sub` + `cd ..`, `cd` to a missing path (which
    must leave the cwd alone) and a bare `cd` to `$HOME`.

Usage: tests/cwd/run.sh [bios|uefi]
"""
from __future__ import annotations

import os
import subprocess
import sys
import tempfile

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))

CASES = """run /bin/cwdprobe
expect:CWD-RESULT PASS
shutdown
"""

# One required marker per behaviour.  A pass means the probe printed exactly
# that line; the probe prints CWD-FAIL for a failed check.
REQUIRED = [
    ("CWD-OK GETCWD-STARTUP", "a fresh native task reports / from getcwd"),
    ("CWD-OK CHDIR-ABSOLUTE", "chdir + a relative stat address the new cwd"),
    ("CWD-OK DOTDOT", "cd sub; cd .. returns to the parent"),
    ("CWD-OK DOT", "a bare . resolves to the current directory"),
    ("CWD-OK ROOT-DOTDOT", ".. at / stays at /"),
    ("CWD-OK OVERLONG-RELATIVE", "an over-long relative path is rejected"),
    ("CWD-OK GETCWD-ERANGE", "a short getcwd buffer is ERANGE, not truncated"),
    ("CWD-OK CHDIR-ERROR-KEEPS-CWD", "a failed chdir leaves the cwd unchanged"),
    ("CWD-OK FORK-INHERITS", "a forked child inherits the cwd"),
    ("CWD-OK SPAWN-INHERITS", "a spawned child inherits the cwd"),
    ("CWD-OK CAT-RELATIVE", "cat reads a relative operand"),
    ("CWD-OK GREP-RELATIVE", "grep matches a relative operand"),
    ("CWD-OK WC-RELATIVE", "wc counts a relative operand"),
    ("CWD-OK DU-RELATIVE", "du sizes a relative operand"),
    ("CWD-OK STAT-RELATIVE", "stat resolves a relative operand"),
    ("CWD-OK FIND-RELATIVE", "find walks a relative start directory"),
    ("CWD-OK PTY-SHELL-INHERIT", "a PTY sh -i: cd, relative cat, cd .., failed cd, HOME"),
    ("CWD-RESULT PASS", "probe summary"),
]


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
            "--image", image,
            "--mode", mode,
            "--commands", cases,
            "--timeout", "420",
            "--log", log,
        ]
        try:
            proc = subprocess.run(
                cmd, cwd=ROOT, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                text=True, timeout=1200,
            )
        except subprocess.TimeoutExpired:
            return False, f"{mode}: timeout"
        out = proc.stdout or ""
        try:
            with open(log, "r", errors="replace") as lf:
                text = lf.read()
        except OSError:
            text = ""
        if proc.returncode != 0:
            return False, f"{mode}: harness exit {proc.returncode}\n{out[-3000:]}"
        if "RESULT: PASS" not in out:
            return False, f"{mode}: harness RESULT not PASS\n{out[-3000:]}"
        for bad in ("CWD-FAIL", "PANIC", "panic"):
            if bad in text:
                lines = [ln for ln in text.splitlines() if bad in ln]
                return False, f"{mode}: failure marker {bad}: {lines[:8]}"
        missing = [desc for m, desc in REQUIRED if m not in text]
        if missing:
            return False, f"{mode}: missing markers: {missing}"
        return True, f"{mode}: PASS ({len(REQUIRED)} markers, {os.path.basename(log)})"
    finally:
        os.unlink(cases)


def main() -> int:
    only = sys.argv[1] if len(sys.argv) > 1 else None
    modes = [
        ("bios", os.path.join(ROOT, "build", "ferrum-bios.img")),
        ("uefi", os.path.join(ROOT, "build", "ferrum-uefi.img")),
    ]
    if only:
        modes = [m for m in modes if m[0] == only]
        if not modes:
            print(f"unknown mode {only!r} (use bios or uefi)")
            return 2
    failures = 0
    for mode, image in modes:
        log = os.path.join(ROOT, "build", f"cwd-{mode}.log")
        ok, msg = run_one(mode, image, log)
        print(("PASS " if ok else "FAIL ") + msg)
        if ok:
            print(f"  log: {log}")
        else:
            failures += 1
    if failures:
        print(f"CWD: FAIL ({failures} firmware target(s))")
        return 1
    print(f"CWD: PASS ({len(modes)} firmware target(s))")
    return 0


if __name__ == "__main__":
    sys.exit(main())
