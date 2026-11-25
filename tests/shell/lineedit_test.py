#!/usr/bin/env python3
"""Native `/bin/sh -i` interactive line-editor and history gate (BIOS + UEFI).

`/bin/shlineprobe` is a freestanding native (int 0x80 / native table) probe.
It allocates PTYs with O_NOCTTY, spawns `sh -i` on each slave and drives the
master like a terminal emulator.  It covers printable insertion, left/right
arrow cursor movement, Home/End, backspace/delete, Ctrl-U/K/W/L, Up/Down
history recall with draft preservation, Ctrl-C line cancellation, Ctrl-D EOF,
`history -w`, HISTCONTROL=ignoredups, HISTFILE persistence across a second
shell, and HOME/unwritable-HISTFILE fallbacks.

Each check prints SHEDIT-OK / SHEDIT-FAIL and the driver ends with
SHEDIT-RESULT PASS/FAIL.  No Linux syscall number is used by the probe.
"""
from __future__ import annotations

import os
import subprocess
import sys
import tempfile

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))

CASES = """run /bin/shlineprobe
expect:SHEDIT-RESULT PASS
shutdown
"""

REQUIRED = [
    ("SHEDIT-OK SETSID", "probe created its own session for PTY allocation"),
    ("SHEDIT-OK PROMPT", "sh -i printed an interactive prompt on the PTY"),
    ("SHEDIT-OK LEFT-INSERT", "Left arrow moved the cursor and printable insertion applied"),
    ("SHEDIT-OK CURSOR-COL-END", "cursor column is exact at end of line"),
    ("SHEDIT-OK BACKSPACE", "Backspace deleted the previous byte"),
    ("SHEDIT-OK HOME-END", "Home/End moved to the line boundaries"),
    ("SHEDIT-OK CTRL-U", "Ctrl-U discarded the line prefix"),
    ("SHEDIT-OK CTRL-K", "Ctrl-K discarded the line suffix"),
    ("SHEDIT-OK CTRL-W", "Ctrl-W rubbed out the previous word"),
    ("SHEDIT-OK CTRL-L", "Ctrl-L emitted a clear-screen and redraw"),
    ("SHEDIT-OK UP-RECALL", "Up arrow recalled and executed the previous command"),
    ("SHEDIT-OK UP-DOWN-DRAFT", "Down arrow restored the in-progress draft"),
    ("SHEDIT-OK CTRL-C-CANCEL", "Ctrl-C abandoned the line without executing it"),
    ("SHEDIT-OK AFTER-CANCEL", "a fresh prompt accepted the next command after Ctrl-C"),
    ("SHEDIT-OK HISTORY-R", "history -c/-r reloaded the previous history file"),
    ("SHEDIT-OK HISTORY-W", "history -w rewrote the history file"),
    ("SHEDIT-OK DUP-1", "first adjacent duplicate command ran"),
    ("SHEDIT-OK DUP-2", "second adjacent duplicate command ran"),
    ("SHEDIT-OK CTRL-D-EOF", "Ctrl-D on an empty line exited with status 0"),
    ("SHEDIT-OK TERMIOS-RESTORED", "the exact saved termios was restored after exit"),
    ("SHEDIT-OK HISTFILE-CONTENT", "HISTFILE contains the expected commands"),
    ("SHEDIT-OK IGNOREDUPS-FILE", "HISTCONTROL=ignoredups kept one file copy"),
    ("SHEDIT-OK SECOND-PROMPT", "a second shell started on a new PTY"),
    ("SHEDIT-OK HISTORY-PERSIST-UP", "the second shell loaded the previous HISTFILE"),
    ("SHEDIT-OK SECOND-EXIT", "the second shell exited cleanly"),
    ("SHEDIT-OK SECOND-TERMIOS", "the second shell restored termios"),
    ("SHEDIT-OK FALLBACK-HOME", "HISTFILE unset used $HOME/.sh_history"),
    ("SHEDIT-OK HISTFILESIZE-LIMIT", "HISTSIZE/HISTFILESIZE bounded the file"),
    ("SHEDIT-OK FALLBACK-UNWRITABLE", "an unwritable HISTFILE fell back to HOME"),
    ("SHEDIT-RESULT PASS", "probe summary"),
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
                text=True, timeout=540,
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
        for bad in ("SHEDIT-FAIL", "PANIC", "panic"):
            if bad in text:
                lines = [ln for ln in text.splitlines() if bad in ln]
                return False, f"{mode}: failure marker {bad}: {lines[:4]}"
        missing = [desc for marker, desc in REQUIRED if marker not in text]
        if missing:
            return False, f"{mode}: missing markers: {missing}"
        if "run: pid" not in text or "exited (0)" not in text:
            return False, f"{mode}: shlineprobe did not exit 0"
        return True, f"{mode}: PASS ({len(REQUIRED)} checks, {os.path.basename(log)})"
    finally:
        os.unlink(cases)


def main() -> int:
    failures = 0
    for mode, image in (
        ("bios", os.path.join(ROOT, "build", "ferrum-bios.img")),
        ("uefi", os.path.join(ROOT, "build", "ferrum-uefi.img")),
    ):
        log = os.path.join(ROOT, "build", f"shelledit-{mode}.log")
        ok, msg = run_one(mode, image, log)
        print(("PASS " if ok else "FAIL ") + msg)
        if ok:
            print(f"  log: {log}")
        else:
            failures += 1
    if failures:
        print(f"SHELLEDIT: FAIL ({failures} firmware target(s))")
        return 1
    print(f"SHELLEDIT: PASS (BIOS + UEFI, {len(REQUIRED)} checks each)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
