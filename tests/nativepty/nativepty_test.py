#!/usr/bin/env python3
"""Native controlling-terminal / termios / job-control gate.

Boots the BIOS and UEFI images and runs `/bin/ptyprobe`, a freestanding
native (int 0x80 / syscall) program.  It opens /dev/ptmx, allocates a slave,
calls setsid/TIOCSCTTY, exercises the termios and winsize ioctls, TIOCNOTTY,
SIGPROCMASK, then spawns /bin/ptykid with the slave as fd 0/1/2 and drives
Ctrl-C / Ctrl-Z / SIGCONT / master-close through the PTY.

Only native syscalls 58..67 are used; no Linux `syscall` number appears in the
probe.  Every check prints a `NATIVEPTY-OK`/`NATIVEPTY-FAIL` line and the
driver finishes with `NATIVEPTY-RESULT PASS` on success.
"""
from __future__ import annotations

import os
import subprocess
import sys
import tempfile

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))

CASES = """run /bin/ptyprobe
expect:NATIVEPTY-RESULT PASS
shutdown
"""

# (literal marker, description).  All must appear in the serial log.
REQUIRED = [
    ("NATIVEPTY-OK INT80", "legacy int 0x80 entry dispatches the native table"),
    ("NATIVEPTY-OK DEVTTY-ENXIO", "no controlling terminal before TIOCSCTTY"),
    ("NATIVEPTY-OK NONTTY-ENOTTY", "non-tty ioctl returns ENOTTY"),
    ("NATIVEPTY-OK SETSID", "native setsid created a new session"),
    ("NATIVEPTY-OK PTMX", "TIOCGPTN + TIOCSPTLCK on /dev/ptmx"),
    ("NATIVEPTY-OK SLAVE", "/dev/pts/N open"),
    ("NATIVEPTY-OK WINSZ 40x100", "TIOCSWINSZ/TIOCGWINSZ"),
    ("NATIVEPTY-OK CTTY", "TIOCSCTTY + TIOCGPGRP"),
    ("NATIVEPTY-OK TERMIOS", "TCGETS/TCSETS"),
    ("NATIVEPTY-OK DEVTTY", "/dev/tty resolves to the session terminal"),
    ("NATIVEPTY-OK NOTTY", "TIOCNOTTY + SIGHUP + reacquire"),
    ("NATIVEPTY-OK SIGMASK", "SIGPROCMASK blocks and then delivers SIGUSR1"),
    ("NATIVEPTY-OK SPAWN", "native child spawned with the slave on 0/1/2"),
    ("NATIVEPTY-OK FOREGROUND", "TIOCSPGRP moved the child group to the foreground"),
    ("NATIVEPTY-CHILD-INTR ret=-7", "Ctrl-C made the slave read return EINTR"),
    ("NATIVEPTY-OK CHILD-SIGINT", "child SIGINT handler ran"),
    ("NATIVEPTY-CHILD-TSTP ret=-7", "caught Ctrl-Z SIGTSTP handler + EINTR"),
    ("NATIVEPTY-OK CHILD-TSTP", "child SIGTSTP handler ran"),
    ("NATIVEPTY-OK STOPCONT", "default stop (WUNTRACED) and SIGCONT (WCONTINUED)"),
    ("NATIVEPTY-CHILD-GOT", "post-continue slave read succeeded"),
    ("NATIVEPTY-OK CHILD-GOT", "child read the foreground byte"),
    ("NATIVEPTY-OK HUP child_status=0x2a00 exit=42",
     "master close: SIGHUP handler + EIO, child exit 42"),
    ("NATIVEPTY-OK SIGTERM", "fatal default SIGTERM encoded as WIFSIGNALED"),
    ("NATIVEPTY-RESULT PASS", "probe summary"),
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
            "--log", log,
        ]
        try:
            proc = subprocess.run(
                cmd, cwd=ROOT, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                text=True, timeout=300,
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
        if "NATIVEPTY-FAIL" in text:
            bad = [ln for ln in text.splitlines() if "NATIVEPTY-FAIL" in ln]
            return False, f"{mode}: probe failures: {bad[:4]}"
        missing = [desc for marker, desc in REQUIRED if marker not in text]
        if missing:
            return False, f"{mode}: missing markers: {missing}"
        if "run: pid" not in text or "exited (0)" not in text:
            return False, f"{mode}: ptyprobe did not exit 0"
        return True, f"{mode}: PASS ({len(REQUIRED)} checks, {os.path.basename(log)})"
    finally:
        os.unlink(cases)


def main() -> int:
    failures = 0
    for mode, image in (
        ("bios", os.path.join(ROOT, "build", "ferrum-bios.img")),
        ("uefi", os.path.join(ROOT, "build", "ferrum-uefi.img")),
    ):
        log = os.path.join(ROOT, "build", f"nativepty-{mode}.log")
        ok, msg = run_one(mode, image, log)
        print(("PASS " if ok else "FAIL ") + msg)
        if ok:
            print(f"  log: {log}")
        else:
            failures += 1
    if failures:
        print(f"NATIVEPTY: FAIL ({failures} firmware target(s))")
        return 1
    print(f"NATIVEPTY: PASS (BIOS + UEFI, {len(REQUIRED)} checks each)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
