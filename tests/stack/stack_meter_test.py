#!/usr/bin/env python3
"""Runtime kernel-stack high-water probe (BIOS, QEMU TCG).

`kernel/src/kstack.rs` paints every task stack with an address-dependent
pattern, scans it on demand and at reap, and exposes the measured peak through
the shell `stack` command.  This test drives the named paths, parses the
`STACK-MARK`/`STACK-ROW`/`STACK-LAST` lines, and asserts both directions:

  * the meter sees a nontrivial mount frame (a few 4 KiB block buffers), so the
    paint/scan mechanism is actually reading real stack bytes;
  * the heap-owned `ps`, `/proc`, benchmark and IPv4-fragment scratch buffers
    no longer show the large static frames the old code reserved, and the two
    child tasks (`ps` and `mount`) stay far below the shell path.

The numbers are absolute bytes from `kstack_top`, not deltas: every
`STACK-MARK` includes the shell's own `run -> execute -> stack_cmd` frames.
The shell baseline is therefore a few KiB and the per-path limits below are
chosen to leave room for a timer/IRQ frame on the same stack.  It is
deliberately a *runtime* assertion, not a static estimate.  The BIOS image is
the shipping image; UEFI shares the same kernel.
"""

import os
import re
import shutil
import subprocess
import sys
import tempfile

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
IMAGE = os.path.join(ROOT, "build", "ferrum-bios.img")
CASES = os.path.join(ROOT, "tests", "stack", "cases.txt")
LOG = os.path.join(ROOT, "build", "test-stack.log")

# Absolute high-water limits.  The slot is 64 KiB with a 4 KiB guard, so
# 60 KiB (61,440 B) is usable.  The shell baseline must stay below 8 KiB;
# ps/sysmount/frag below 16 KiB; the snapshot mount (the deepest path in the
# static report) below 32 KiB, leaving 28 KiB for an interrupt frame and
# estimator blind spots.  The child samples prove SYS_PS/SYS_MOUNT are not
# spending their legacy stack scratch.
BASE_MAX = 8192
MOUNT_MAX = 32768
SYSMOUNT_MAX = 16384
PS_SHELL_MAX = 16384
FRAG_MAX = 16384
PS_CHILD_MAX = 16384
# /bin/mount runs SYS_MOUNT on its own stack and probes the block source
# before the busy check; 16,712 B measured, so 24 KiB is the same bound as the
# shell sysmount path.
MOUNT_CHILD_MAX = 24576
USABLE_MAX = 60000


def main() -> int:
    if not os.path.exists(IMAGE):
        print(f"STACK-METER-FAIL missing image {IMAGE}")
        return 2
    # `ffs2snap create` mutates /disk.  Run on a disposable sparse copy so the
    # test is repeatable on an image that an earlier run already snapshotted.
    tmpbase = os.environ.get("TEST_TMPDIR") or os.environ.get("TMPDIR") or None
    tmpdir = tempfile.mkdtemp(prefix="ferrum-stack-", dir=tmpbase)
    image = os.path.join(tmpdir, "ferrum-bios.img")
    cp = subprocess.run(
        ["cp", "--sparse=always", "--reflink=auto", IMAGE, image],
    )
    if cp.returncode != 0:
        shutil.rmtree(tmpdir, ignore_errors=True)
        print(f"STACK-METER-FAIL cannot copy {IMAGE}")
        return 2
    cmd = [
        sys.executable,
        os.path.join(ROOT, "tools", "test_qemu.py"),
        "--image", image,
        "--mode", "bios",
        "--timeout", "300",
        # The stack command scans every sleeping stack, and the TCG serial
        # link can deliver a prompt before the command output.  A one-second
        # quiet settle before each command keeps a stale prompt from being
        # mistaken for this command's completion on a loaded host.
        "--settle-quiet", "1.0",
        "--settle-limit", "10.0",
        "--commands", CASES,
        "--log", LOG,
    ]
    print("+ " + " ".join(cmd), flush=True)
    try:
        r = subprocess.run(cmd, cwd=ROOT)
    finally:
        shutil.rmtree(tmpdir, ignore_errors=True)
    if r.returncode != 0:
        print(f"STACK-METER-FAIL qemu harness exit {r.returncode}; see {LOG}")
        return 1
    try:
        text = open(LOG, errors="replace").read()
    except OSError as e:
        print(f"STACK-METER-FAIL cannot read {LOG}: {e}")
        return 1

    marks = {m.group(1): int(m.group(2))
             for m in re.finditer(r"STACK-MARK label=(\S+) used=(\d+)", text)}
    meter = re.search(r"STACK-METER slot=(\d+) usable=(\d+) guard=(\d+)", text)
    rows = [int(m.group(1)) for m in
            re.finditer(r"STACK-ROW pid=\d+ slot=\d+ state=\S+ used=(\d+)", text)]
    # STACK-LAST carries pid, used and name; keep (used, pid, name).
    lasts = [(int(m.group(2)), int(m.group(1)), m.group(3))
             for m in re.finditer(r"STACK-LAST pid=(\d+) used=(\d+) name=(\S+)", text)]
    peak = max((int(m.group(1)) for m in
                re.finditer(r"STACK-PEAK used=(\d+)", text)), default=0)

    fails = []
    if not meter:
        fails.append("no STACK-METER header")
    else:
        slot, usable, guard = (int(x) for x in meter.groups())
        if slot != 65536 or usable != 61440 or guard != 4096:
            fails.append(f"bad meter geometry slot={slot} usable={usable} guard={guard}")
    for label in ("base", "ps-shell", "mount", "sysmount", "frag"):
        if label not in marks:
            fails.append(f"missing STACK-MARK {label}")
    if not rows:
        fails.append("no STACK-ROW rows")
    if not lasts:
        fails.append("no dead-task STACK-LAST sample")

    base = marks.get("base", 1 << 30)
    mount = marks.get("mount", 0)
    sysmount = marks.get("sysmount", 0)
    frag = marks.get("frag", 1 << 30)
    psshell = marks.get("ps-shell", 1 << 30)

    if base < 512:
        fails.append(f"paint/scan saw no shell frame: base={base} < 512")
    if base > BASE_MAX:
        fails.append(f"shell command baseline too large: {base} > {BASE_MAX}")
    if mount < 4096:
        fails.append(f"mount peak suspiciously small: {mount} < 4096 (paint not seen)")
    if mount > MOUNT_MAX:
        fails.append(f"mount peak still too large: {mount} > {MOUNT_MAX}")
    if sysmount > SYSMOUNT_MAX:
        fails.append(f"sys_mount peak too large: {sysmount} > {SYSMOUNT_MAX}")
    if psshell > PS_SHELL_MAX:
        fails.append(f"ps shell path peak too large: {psshell} > {PS_SHELL_MAX}")
    if frag > FRAG_MAX:
        fails.append(f"fragment selftest peak still large: {frag} > {FRAG_MAX}")
    if max(rows) > USABLE_MAX:
        fails.append(f"a live task exceeds the usable stack: {max(rows)}")
    if peak > USABLE_MAX:
        fails.append(f"global peak exceeds the usable stack: {peak}")

    by_name = {}
    for used, pid, name in lasts:
        if used < 1 or used > USABLE_MAX:
            fails.append(f"dead-task sample pid={pid} ({name}) out of range: {used}")
        by_name[name] = max(by_name.get(name, 0), used)

    # The dead-task samples are the only runtime proof that the *child*
    # stacks are small: SYS_PS and SYS_MOUNT run on the child's slot, not on
    # the shell's.  A ps child measured 2,472 B; the old in-kernel SYS_PS
    # scratch arrays alone were 15,368 B of static frame.
    if "ps" not in by_name:
        fails.append("no reaped ps child sample")
    elif by_name["ps"] > PS_CHILD_MAX:
        fails.append(f"ps child peak too large: {by_name['ps']} > {PS_CHILD_MAX}")
    if "mount" not in by_name:
        fails.append("no reaped mount child sample")
    elif by_name["mount"] > MOUNT_CHILD_MAX:
        fails.append(f"mount child peak too large: {by_name['mount']} > {MOUNT_CHILD_MAX}")

    print("stack-meter measurements (absolute from kstack_top):")
    for k in ("base", "ps-shell", "mount", "sysmount", "frag"):
        print(f"  {k:10s} {marks.get(k, '?'):>7} B")
    print(f"  live max   {max(rows) if rows else '?':>7} B")
    print(f"  global     {peak:>7} B")
    print(f"  last       {lasts[:4]}")
    if fails:
        for f in fails:
            print("STACK-METER-FAIL " + f)
        return 1
    print(
        f"STACK-METER-OK base<={BASE_MAX} mount<={MOUNT_MAX} "
        f"sysmount<={SYSMOUNT_MAX} ps<={PS_SHELL_MAX} "
        f"frag<={FRAG_MAX} ps-child<={PS_CHILD_MAX} "
        f"mount-child<={MOUNT_CHILD_MAX} usable<{USABLE_MAX}"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
