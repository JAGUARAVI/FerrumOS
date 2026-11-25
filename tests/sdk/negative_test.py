#!/usr/bin/env python3
"""Negative controls for the SDK ELF guard.

A guard that never fails is not evidence.  This script builds deliberately
wrong images and asserts `elfguard.py` rejects each one, plus the positive
control that an unmodified sample passes:

  1. ET_DYN instead of ET_EXEC            -> "e_type"
  2. entry point moved off the image base -> "e_entry"
  3. PT_INTERP injected                    -> "PT_INTERP"
  4. a W+X segment (flags 7)               -> "W+X"
  5. two LOADs collapsed to one            -> "PT_LOAD segments"
  6. native marker stripped                -> "marker"
  7. syscall instruction moved outside the SDK stubs (patched in place)

Each case writes a copy into a temp dir, runs the guard, and requires both a
non-zero exit and a diagnostic mention of the expected reason.  No QEMU.
"""

from __future__ import annotations

import os
import re
import shutil
import struct
import subprocess
import sys
import tempfile

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
SDK = os.path.join(ROOT, "tools", "ferrum-sdk")
GUARD = os.path.join(SDK, "elfguard.py")
VALIDATE = os.path.join(ROOT, "user", "validate.sh")
GOOD = os.path.join(ROOT, "build", "sdk", "hello")


class Fail(Exception):
    pass


def guard(path: str, scan: bool = True) -> tuple[int, str]:
    cmd = [sys.executable, GUARD, path]
    if scan:
        cmd.append("--scan")
    cmd += ["--validate", VALIDATE]
    proc = subprocess.run(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                          text=True, check=False)
    return proc.returncode, proc.stdout + proc.stderr


def patch(data: bytearray, offset: int, blob: bytes) -> bytearray:
    data[offset:offset + len(blob)] = blob
    return data


def main() -> int:
    if not os.path.exists(GOOD):
        print(f"FAIL: {GOOD} missing; run `make test-sdk` first", file=sys.stderr)
        return 1
    base = bytearray(open(GOOD, "rb").read())
    phoff = struct.unpack_from("<Q", base, 32)[0]
    phnum = struct.unpack_from("<H", base, 56)[0]

    work = tempfile.mkdtemp(prefix="ferrum-sdk-negative-")
    cases: list[tuple[str, bytearray, str]] = []

    rc, out = guard(GOOD)
    if rc != 0:
        print(f"FAIL: positive control rejected:\n{out}", file=sys.stderr)
        return 1
    print("PASS positive control accepted")

    # 1. ET_DYN
    d = bytearray(base)
    struct.pack_into("<H", d, 16, 3)
    cases.append(("et_dyn", d, "e_type"))

    # 2. entry point off base
    d = bytearray(base)
    struct.pack_into("<Q", d, 24, 0x10000410000)
    cases.append(("bad_entry", d, "e_entry"))

    # 3. PT_INTERP injected into the first PT_LOAD's phdr: retype it and add
    #    a plausible interp path inside the existing rodata.
    d = bytearray(base)
    struct.pack_into("<I", d, phoff, 3)  # first phdr becomes PT_INTERP
    struct.pack_into("<Q", d, phoff + 8, 0x1000)
    struct.pack_into("<Q", d, phoff + 16, 0x10000400000)
    struct.pack_into("<Q", d, phoff + 32, 12)
    struct.pack_into("<Q", d, phoff + 40, 12)
    cases.append(("interp", d, "PT_INTERP"))

    # 4. W+X: set PF_W on the text segment.
    d = bytearray(base)
    struct.pack_into("<I", d, phoff + 4, 7)
    cases.append(("wx", d, "W+X"))

    # 5. one LOAD: retype the second PT_LOAD header as PT_NULL.
    d = bytearray(base)
    second = phoff + 56 if phnum > 1 else phoff
    struct.pack_into("<I", d, second, 0)
    cases.append(("one_load", d, "PT_LOAD"))

    # 6. strip the marker string (replace its bytes with 'X').
    d = bytearray(base)
    marker = b"FERRUMOS-NATIVE-ABI-V2"
    idx = d.find(marker)
    if idx < 0:
        print("FAIL: marker not found in the positive control", file=sys.stderr)
        return 1
    d[idx:idx + len(marker)] = b"X" * len(marker)
    cases.append(("no_marker", d, "marker"))

    failures = 0
    try:
        for name, data, needle in cases:
            path = os.path.join(work, name)
            with open(path, "wb") as fh:
                fh.write(data)
            os.chmod(path, 0o755)
            rc, out = guard(path)
            if rc == 0:
                print(f"FAIL negative {name}: guard accepted a bad image")
                failures += 1
                continue
            if needle not in out:
                print(f"FAIL negative {name}: accepted rejection but diagnosis "
                      f"did not mention {needle!r}:\n{out}")
                failures += 1
                continue
            print(f"PASS negative {name}: rejected ({needle})")

        # 7. Move a `syscall` instruction outside the stub range.
        d = bytearray(base)
        text_off = struct.unpack_from("<Q", d, phoff + 8)[0]
        text_filesz = struct.unpack_from("<Q", d, phoff + 32)[0]
        seg = d[text_off:text_off + text_filesz]
        site = seg.find(b"\x0f\x05")
        if site < 0:
            print("FAIL: no syscall instruction to move", file=sys.stderr)
            failures += 1
        else:
            # Copy the two bytes to the end of the text segment (zero padding)
            # and overwrite the original with a nop slide.
            d[text_off + site:text_off + site + 2] = b"\x90\x90"
            tail = text_off + text_filesz - 2
            d[tail:tail + 2] = b"\x0f\x05"
            path = os.path.join(work, "foreign_syscall")
            with open(path, "wb") as fh:
                fh.write(d)
            os.chmod(path, 0o755)
            rc, out = guard(path)
            if rc == 0:
                print("FAIL negative foreign_syscall: guard accepted it")
                failures += 1
            elif "outside the SDK" not in out and "syscall" not in out:
                print(f"FAIL negative foreign_syscall: wrong diagnosis:\n{out}")
                failures += 1
            else:
                print("PASS negative foreign_syscall: rejected (syscall site)")
    finally:
        shutil.rmtree(work, ignore_errors=True)

    if failures:
        print(f"GUARD NEGATIVE: FAIL ({failures} case(s))")
        return 1
    print("GUARD NEGATIVE: PASS (7 rejected, 1 accepted)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
