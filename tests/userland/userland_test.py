#!/usr/bin/env python3
"""Native basic userland + nano-like editor gate (BIOS and UEFI).

`/bin/userprobe` exercises the real cp/mv/rm/mkdir/rmdir/touch/find/which/less
binaries through spawn_ex and a real PTY (file paging and piped stdin whose
keys come from /dev/tty).  `/bin/editprobe` drives `/bin/edit` through PTYs:
open/insert/save/quit, unsaved-exit cancel and discard, unnamed save-as,
mark/selection with reverse video, undo/redo, regex-lite search, replace,
go-to-line, insert-file, save-as, indent, justify, cut/paste, scrolling, help,
directory/save errors, non-tty refusal and exact termios restoration.

The serial console itself is not used for TUI input: the native shell console
is not a termios terminal.  The probes are the terminal emulator, so a pass
means bytes were actually sent through a PTY line discipline.
"""
from __future__ import annotations

import os
import subprocess
import sys
import tempfile

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))

CASES = """run /bin/userprobe
expect:USERLAND-RESULT PASS
run /bin/editprobe
expect:EDIT-RESULT PASS
run /bin/mkdir -p /tmp/lsgate
run /bin/touch /tmp/lsgate/keeper.txt
run /bin/sh -c 'cd /tmp/lsgate; echo LSBEGIN; ls; echo LSBAREEND; echo LSSTATUS=$?'
expect:LSSTATUS=0
run /bin/sh -c 'cd /tmp/lsgate; echo LSDOTBEGIN; ls .; echo LSDOTEND; echo LSDOTSTATUS=$?'
expect:LSDOTSTATUS=0
run /bin/sh -c 'ls /disk; echo LSDISK=$?'
expect:hello\\.txt
expect:LSDISK=0
run /bin/sh -c 'ls /nonexistent-ls-gate; echo LSMISS=$?'
expect:no such file or directory
expect:LSMISS=1
run /bin/sh -c 'touch /tmp/chowngate && /bin/chown ferrum:ferrum /tmp/chowngate; echo CHOWNAME=$?'
expect:CHOWNAME=0
run /bin/stat /tmp/chowngate
expect:uid=1000 gid=1000
run /bin/sh -c 'touch /tmp/chowngate2 && /bin/chown 1234:5678 /tmp/chowngate2; echo CHOWNNUM=$?'
expect:CHOWNNUM=0
run /bin/stat /tmp/chowngate2
expect:uid=1234 gid=5678
run /bin/sh -c '/bin/chown nosuchuser /tmp/chowngate; echo CHOWNMISS=$?'
expect:CHOWNMISS=2
shutdown
"""

# A bare `ls` (no operand) must list the shell's cwd, exactly like `ls .`, and
# must not print a lookup error.  The native VFS takes absolute paths, so `ls`
# joins a relative operand against the exported `PWD`; this gate caught the
# regression where the default "." was passed to stat/readdir unchanged.
LS_ERROR_TEXT = ("no such file", "cannot open directory")

USERLAND_REQUIRED = [
    ("USERLAND-OK SETSID", "probe created its own session"),
    ("USERLAND-OK MKDIR", "mkdir creates a directory"),
    ("USERLAND-OK MKDIR-EXISTS", "mkdir without -p rejects an existing directory"),
    ("USERLAND-OK MKDIR-P", "mkdir -p creates nested parents"),
    ("USERLAND-OK MKDIR-PARENT-MISSING", "mkdir without -p rejects missing parents"),
    ("USERLAND-OK TOUCH-CREATE", "touch creates a file"),
    ("USERLAND-OK TOUCH-PRESERVE", "touch preserves existing contents"),
    ("USERLAND-OK CP-FILE", "cp copies file bytes"),
    ("USERLAND-OK CP-DIR-DEST", "cp into a directory uses the source basename"),
    ("USERLAND-OK CP-DIR-NO-R", "cp refuses a directory without -r"),
    ("USERLAND-OK CP-RECURSIVE", "cp -r copies a tree"),
    ("USERLAND-OK CP-NO-SYMLINK", "cp refuses to follow a symlink source"),
    ("USERLAND-OK CP-INTO-SELF", "cp refuses copying a directory into itself"),
    ("USERLAND-OK MV-RENAME", "mv renames a file"),
    ("USERLAND-OK MV-CROSS-DIR", "mv uses the checked copy+unlink fallback"),
    ("USERLAND-OK FIND-NAME", "find matches a basename glob"),
    ("USERLAND-OK FIND-DEPTH", "find honors -maxdepth"),
    ("USERLAND-OK WHICH", "which resolves a PATH command"),
    ("USERLAND-OK WHICH-MISSING", "which returns 1 for a missing command"),
    ("USERLAND-OK RMDIR-NONEMPTY", "rmdir refuses a non-empty directory"),
    ("USERLAND-OK RM-DIR-NEEDS-R", "rm refuses a directory without -r"),
    ("USERLAND-OK RM-RECURSIVE", "rm -r removes a tree"),
    ("USERLAND-OK RM-FILE", "rm removes a file"),
    ("USERLAND-OK RM-MISSING", "rm reports a missing path with status 1"),
    ("USERLAND-OK RM-FORCE-MISSING", "rm -f ignores a missing path"),
    ("USERLAND-OK RM-SYMLINK", "rm removes the link, not its target"),
    ("USERLAND-OK RMDIR", "rmdir removes an empty directory"),
    ("USERLAND-OK RMDIR-MISSING", "rmdir reports a missing directory"),
    ("USERLAND-OK LESS-ERROR", "less reports a missing file with status 1"),
    ("USERLAND-OK LESS-FILE", "less pages a file and restores termios"),
    ("USERLAND-OK LESS-STDIN", "less pages piped stdin using /dev/tty keys"),
    ("USERLAND-RESULT PASS", "userprobe summary"),
]

EDIT_REQUIRED = [
    ("EDIT-OK SETSID", "editor probe created its own session"),
    ("EDIT-OK SAVE-QUIT", "edit inserts, moves, saves with ^O and exits with ^X"),
    ("EDIT-OK UNSAVED-CANCEL", "unsaved-exit prompt can return to the editor"),
    ("EDIT-OK UNSAVED-DISCARD", "unsaved-exit prompt can discard and restore termios"),
    ("EDIT-OK UNNAMED-SAVE", "unnamed buffer save-as path"),
    ("EDIT-OK SEARCH-CUT-PASTE", "^W search, ^K cut and ^U paste round-trip"),
    ("EDIT-OK CTRL-L-REDRAW", "^L clears and redraws the screen"),
    ("EDIT-OK SCROLL", "PgDn scrolls a file larger than the screen"),
    ("EDIT-OK HELP", "^G help screen and return"),
    ("EDIT-OK SELECTION", "marked selection is highlighted and cut by ^K"),
    ("EDIT-OK SELECTION-HIGHLIGHT", "selected bytes are rendered in reverse video"),
    ("EDIT-OK MOUSE-ENABLE", "edit enables 1000/1002/1006 mouse reporting"),
    ("EDIT-OK MOUSE-SELECT-HIGHLIGHT", "an SGR press/drag/release highlights the dragged span"),
    ("EDIT-OK MOUSE-SELECT-REPORT", "the mouse selection reports its byte span"),
    ("EDIT-OK MOUSE-SELECT-CLAMP", "a drag past the grid clamps to the buffer edge"),
    ("EDIT-OK MOUSE-DISABLE", "edit disables mouse reporting on exit"),
    ("EDIT-OK UNDO-REDO", "M-U undo and M-E redo round-trip grouped typing"),
    ("EDIT-OK REGEX-SEARCH", "regex-lite search positions the cursor at a match"),
    ("EDIT-OK REPLACE", "^\\ replace-all rewrites every occurrence"),
    ("EDIT-OK GOTO", "^_ go-to-line and column"),
    ("EDIT-OK INSERT-FILE", "^R inserts a file at the cursor"),
    ("EDIT-OK SAVE-AS", "M-S writes to a new name"),
    ("EDIT-OK INDENT", "M-} indents the current line"),
    ("EDIT-OK JUSTIFY", "^J reflows a paragraph"),
    ("EDIT-OK SIGNAL-RESTORE", "SIGTERM restores termios and exits 143"),
    ("EDIT-OK SAVE-ERROR", "unwritable save path shows a clear error"),
    ("EDIT-OK OPEN-DIRECTORY", "opening a directory fails with status 2"),
    ("EDIT-OK NON-TTY", "a non-terminal stdin is refused with status 2"),
    ("EDIT-RESULT PASS", "editprobe summary"),
]


def _between(text: str, start: str, end: str) -> str | None:
    """Return the log lines strictly between two marker lines, or None.

    The serial transcript echoes the typed command (which also contains the
    marker text) and the harness log repeats it in its `### [n/m]` header, so
    the markers must match a whole output line, not a substring.
    """
    lines = text.splitlines()
    begin = None
    for i, line in enumerate(lines):
        if line.strip() != start:
            continue
        begin = i + 1
        break
    if begin is None:
        return None
    for j in range(begin, len(lines)):
        if lines[j].strip() == end:
            return "\n".join(lines[begin:j])
    return None


def check_bare_ls(text: str) -> str | None:
    """A bare `ls` and `ls .` must list the cwd, with no lookup error.

    The `ls` cases print LSBEGIN/…END markers so this checks only the ls
    output, not the surrounding shell commands.  A regression that passed the
    literal "." (or an empty operand) to the absolute-path kernel syscalls
    printed "ls: .: no such file or directory" inside that region.
    """
    regions = (
        ("bare", _between(text, "LSBEGIN", "LSBAREEND")),
        ("dot", _between(text, "LSDOTBEGIN", "LSDOTEND")),
    )
    listings = {}
    for label, region in regions:
        if region is None:
            return f"bare-ls: {label} output markers missing from the log"
        if "keeper.txt" not in region:
            return f"bare-ls: {label} did not list keeper.txt in the cwd"
        for bad in LS_ERROR_TEXT:
            if bad in region:
                return f"bare-ls: {label} printed {bad!r}: {region.strip()!r}"
        listings[label] = region.strip()
    if listings["bare"] != listings["dot"]:
        return (
            "bare-ls: `ls` and `ls .` disagree: "
            f"{listings['bare']!r} != {listings['dot']!r}"
        )
    # An explicit absolute path must keep working unchanged.
    if "hello.txt" not in text:
        return "bare-ls: `ls /disk` did not list hello.txt"
    if "LSMISS=1" not in text:
        return "bare-ls: `ls` of a missing path did not exit 1"
    return None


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
        for bad in ("USERLAND-FAIL", "EDIT-FAIL", "PANIC", "panic"):
            if bad in text:
                lines = [ln for ln in text.splitlines() if bad in ln]
                return False, f"{mode}: failure marker {bad}: {lines[:6]}"
        for prefix, required in (
            ("USERLAND", USERLAND_REQUIRED),
            ("EDIT", EDIT_REQUIRED),
        ):
            missing = [desc for m, desc in required if m not in text]
            if missing:
                return False, f"{mode}: missing {prefix} markers: {missing}"
        if text.count("run: pid") < 2:
            return False, f"{mode}: probes did not both spawn"
        if text.count("exited (0)") < 2:
            return False, f"{mode}: probes did not both exit 0"
        problem = check_bare_ls(text)
        if problem:
            return False, f"{mode}: {problem}"
        return True, (
            f"{mode}: PASS ({len(USERLAND_REQUIRED)}+{len(EDIT_REQUIRED)} checks "
            f"+ bare-ls, {os.path.basename(log)})"
        )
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
        log = os.path.join(ROOT, "build", f"userland-{mode}.log")
        ok, msg = run_one(mode, image, log)
        print(("PASS " if ok else "FAIL ") + msg)
        if ok:
            print(f"  log: {log}")
        else:
            failures += 1
    if failures:
        print(f"USERLAND: FAIL ({failures} firmware target(s))")
        return 1
    print(f"USERLAND: PASS ({len(modes)} firmware target(s))")
    return 0


if __name__ == "__main__":
    sys.exit(main())
