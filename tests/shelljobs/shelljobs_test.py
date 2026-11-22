#!/usr/bin/env python3
"""Native `/bin/sh -i` interactive job-control gate (BIOS + UEFI).

`/bin/shjobprobe` is a freestanding native (int 0x80 / native table) probe.
It allocates a PTY with O_NOCTTY, spawns `sh -i` on the slave and drives the
master like a terminal emulator:

  * prompt, `sleep 30 &`, `$!`, `jobs` -> Running
  * `fg %1`, Ctrl-Z -> stopped notification, `bg %1` -> continued/Running
  * `kill %1`, `wait %1` -> status 143, `jobs` -> job gone
  * Ctrl-C on a foreground job -> SIGINT status 130
  * `exit 7` -> shell exit status propagated to the probe

Each check prints SHJOB-OK / SHJOB-FAIL and the driver ends with
SHJOB-RESULT PASS/FAIL.  No Linux syscall number is used by the probe.
"""
from __future__ import annotations

import os
import subprocess
import sys
import tempfile

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))

CASES = """run /bin/shjobprobe
expect:SHJOB-RESULT PASS
shutdown
"""

REQUIRED = [
    ("SHJOB-OK PROMPT", "sh -i printed an interactive prompt on the PTY"),
    ("SHJOB-OK BG", "background `sleep 30 &` job was recorded and announced"),
    ("SHJOB-OK BGPID", "$! named the last background pid"),
    ("SHJOB-OK JOBS-RUNNING", "jobs reported the background job as Running"),
    ("SHJOB-OK FG", "fg %1 moved the job to the foreground"),
    ("SHJOB-OK STOPPED", "Ctrl-Z stopped the job and printed a Stopped notice"),
    ("SHJOB-OK BG-CONT", "bg %1 resumed the stopped job with SIGCONT"),
    ("SHJOB-OK JOBS-BG", "jobs reported the continued job as Running"),
    ("SHJOB-OK KILL", "kill %1 terminated the job group"),
    ("SHJOB-OK WAIT-STATUS", "wait reported the signal death as status 143"),
    ("SHJOB-OK JOBS-GONE", "the terminated job disappeared from jobs"),
    ("SHJOB-OK SIGINT", "Ctrl-C delivered SIGINT and status 130"),
    ("SHJOB-OK EXIT 7", "exit 7 propagated through SYS_WAIT_STATUS"),
    ("SHJOB-RESULT PASS", "probe summary"),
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
            "--timeout", "300",
            "--log", log,
        ]
        try:
            proc = subprocess.run(
                cmd, cwd=ROOT, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                text=True, timeout=420,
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
            return False, f"{mode}: harness exit {proc.returncode}\n{out[-2000:]}"
        if "RESULT: PASS" not in out:
            return False, f"{mode}: harness RESULT not PASS\n{out[-2000:]}"
        for bad in ("SHJOB-FAIL", "PANIC", "panic"):
            if bad in text:
                lines = [ln for ln in text.splitlines() if bad in ln]
                return False, f"{mode}: failure marker {bad}: {lines[:4]}"
        missing = [desc for marker, desc in REQUIRED if marker not in text]
        if missing:
            return False, f"{mode}: missing markers: {missing}"
        if "run: pid" not in text or "exited (0)" not in text:
            return False, f"{mode}: shjobprobe did not exit 0"
        return True, f"{mode}: PASS ({len(REQUIRED)} checks, {os.path.basename(log)})"
    finally:
        os.unlink(cases)


def main() -> int:
    failures = 0
    for mode, image in (
        ("bios", os.path.join(ROOT, "build", "ferrum-bios.img")),
        ("uefi", os.path.join(ROOT, "build", "ferrum-uefi.img")),
    ):
        log = os.path.join(ROOT, "build", f"shelljobs-{mode}.log")
        ok, msg = run_one(mode, image, log)
        print(("PASS " if ok else "FAIL ") + msg)
        if ok:
            print(f"  log: {log}")
        else:
            failures += 1
    if failures:
        print(f"SHELLJOBS: FAIL ({failures} firmware target(s))")
        return 1
    print(f"SHELLJOBS: PASS (BIOS + UEFI, {len(REQUIRED)} checks each)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
