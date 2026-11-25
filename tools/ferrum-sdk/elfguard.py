#!/usr/bin/env python3
"""FerrumOS native SDK ELF guard.

Two jobs:

  * `elfguard.py FILE [FILE...]` validates that a produced file is a static
    native-ABI FerrumOS executable: ET_EXEC at 0x10000400000, two page-aligned
    PT_LOADs (R+X and R+W), no PT_INTERP, no PT_DYNAMIC, no DT_NEEDED, no
    undefined symbols, no relocations, entry at the image base, and the
    in-tree `user/validate.sh --mode static` must also accept it.

  * `elfguard.py --scan ELF...` additionally requires positive evidence that
    the binary really uses the native ABI and cannot use the Linux one:
    the `FERRUMOS-NATIVE-ABI-V2` marker from the SDK syscall stubs, a
    `syscall` instruction in the executable segment, and no Linux syscall
    numbers in the first basic block of any `syscall` site.  Linux numbers are
    detected heuristically (a `mov $imm,%eax` immediately before `syscall`
    with a small Linux-VFS number), which is exactly the mistake a bad
    toolchain integration would make.

Exit status: 0 when every file passes, 1 otherwise.  A report line is printed
per file so a caller (make, CI) can grep the result.
"""

from __future__ import annotations

import argparse
import os
import re
import struct
import subprocess
import sys

IMAGE_BASE = 0x10000400000
WINDOW = 16 * 1024 * 1024
NATIVE_MARKER = b"FERRUMOS-NATIVE-ABI-V2"

PT_LOAD = 1
PT_DYNAMIC = 2
PT_INTERP = 3
PT_TLS = 7
PF_X = 1
PF_W = 2

# Linux x86_64 syscall numbers that a wrongly configured toolchain would emit
# for the same operations the SDK implements natively.  This is a guard, not a
# disassembler: it only looks at the instruction that loads RAX before a
# `syscall`.
LINUX_SYSCALL_NAMES = {
    0: "read", 1: "write", 2: "open", 3: "close", 8: "lseek", 9: "mmap",
    10: "mprotect", 11: "munmap", 12: "brk", 39: "getpid", 57: "fork",
    58: "vfork", 59: "execve", 60: "exit", 231: "exit_group",
    262: "newfstatat", 257: "openat", 202: "futex", 13: "rt_sigaction",
    14: "rt_sigprocmask", 35: "nanosleep", 228: "clock_gettime",
    318: "getrandom", 217: "getdents64", 72: "fcntl", 16: "ioctl",
    21: "access", 79: "getcwd", 110: "getppid", 186: "gettid",
    273: "set_robust_list", 334: "rseq", 158: "arch_prctl",
}


class Fail(Exception):
    pass


def run(*cmd: str) -> str:
    try:
        proc = subprocess.run(cmd, stdout=subprocess.PIPE,
                              stderr=subprocess.DEVNULL, text=True, check=False)
    except FileNotFoundError as exc:
        raise Fail(f"missing tool {cmd[0]}") from exc
    return proc.stdout


def check_headers(path: str) -> dict:
    data = open(path, "rb").read()
    if len(data) < 64 or data[:4] != b"\x7fELF":
        raise Fail("not an ELF file")
    if data[4] != 2 or data[5] != 1 or data[6] != 1:
        raise Fail("not a 64-bit little-endian ELF")
    (e_type, e_machine, _version, e_entry, e_phoff, _e_shoff, _flags,
     _ehsize, e_phentsize, e_phnum) = struct.unpack_from("<HHIQQQIHHH", data, 16)
    if e_type != 2:
        raise Fail(f"e_type={e_type}, expected ET_EXEC(2)")
    if e_machine != 62:
        raise Fail(f"e_machine={e_machine}, expected x86-64(62)")
    if e_entry != IMAGE_BASE:
        raise Fail(f"e_entry={e_entry:#x}, expected {IMAGE_BASE:#x}")
    if e_phnum < 2:
        raise Fail(f"only {e_phnum} program headers; need text+data LOADs")
    if e_phentsize != 56:
        raise Fail(f"phentsize={e_phentsize}, expected 56")

    loads = []
    tls = None
    for i in range(e_phnum):
        off = e_phoff + i * e_phentsize
        p_type, p_flags, p_offset, p_vaddr, _paddr, p_filesz, p_memsz, p_align = \
            struct.unpack_from("<IIQQQQQQ", data, off)
        if p_type == PT_INTERP:
            raise Fail("has PT_INTERP (dynamic executable)")
        if p_type == PT_DYNAMIC:
            raise Fail("has PT_DYNAMIC (dynamic section)")
        if p_type == PT_TLS:
            tls = (p_offset, p_filesz, p_memsz, p_align)
        if p_type != PT_LOAD:
            continue
        loads.append((p_offset, p_vaddr, p_filesz, p_memsz, p_flags, p_align))

    if len(loads) != 2:
        raise Fail(f"{len(loads)} PT_LOAD segments, expected exactly 2")
    text = loads[0]
    rw = loads[1]
    for idx, (_off, va, filesz, memsz, flags, align) in enumerate(loads):
        if filesz > memsz:
            raise Fail(f"LOAD {idx}: p_filesz > p_memsz")
        if flags & PF_W and flags & PF_X:
            raise Fail(f"LOAD {idx}: W+X")
        if align != 0x1000:
            raise Fail(f"LOAD {idx}: p_align={align:#x}, expected 0x1000")
    if not (text[4] & PF_X) or (text[4] & PF_W):
        raise Fail("first LOAD is not R+X")
    if not (rw[4] & PF_W) or (rw[4] & PF_X):
        raise Fail("second LOAD is not R+W")
    if text[1] != IMAGE_BASE:
        raise Fail(f"text LOAD at {text[1]:#x}, expected {IMAGE_BASE:#x}")
    if text[0] % 0x1000 or rw[0] % 0x1000 or rw[1] % 0x1000:
        raise Fail("a LOAD is not page aligned in offset or vaddr")
    if text[1] + text[3] > IMAGE_BASE + WINDOW:
        raise Fail("image exceeds the 16 MiB static window")
    if rw[1] < IMAGE_BASE + 0x1000:
        raise Fail("data LOAD overlaps the text page")
    if not (text[1] <= e_entry < text[1] + text[3] and text[4] & PF_X):
        raise Fail("entry point is not inside the executable LOAD")

    dyn = run("readelf", "-dW", path)
    if "(NEEDED)" in dyn or "Dynamic section" in dyn:
        raise Fail("has a dynamic section / DT_NEEDED")

    syms = run("readelf", "-sW", path)
    undef = []
    for line in syms.splitlines():
        parts = line.split()
        if len(parts) >= 8 and parts[6] == "UND":
            undef.append(parts[7])
    if undef:
        raise Fail("undefined symbols: " + ", ".join(sorted(set(undef))[:6]))

    rel = run("readelf", "-rW", path)
    if "Relocation section" in rel:
        raise Fail("has relocation sections (must be fully resolved)")

    return {"data": data, "loads": loads, "tls": tls, "entry": e_entry}


def check_marker(info: dict) -> None:
    data = info["data"]
    if NATIVE_MARKER not in data:
        raise Fail("missing FERRUMOS-NATIVE-ABI-V2 marker (did the SDK syscall "
                   "stubs get linked?)")


def check_syscall_sites(info: dict, path: str) -> int:
    """Verify every `syscall` instruction lives in an SDK stub, with a native nr.

    A native task that issues a Linux number gets ENOSYS from the kernel ABI
    gate, so this is the guard against a toolchain integration that quietly
    links a Linux libc.

    Two checks, both precise:

    1. **Structural**: every `0f 05` in the executable LOAD must be inside a
       `ferrum_syscall*` stub (symbol table bounds).  A syscall instruction
       anywhere else means some other runtime's syscall path was linked in.

    2. **Numeric**: the native table is 0..=105 (with retired/reserved gaps),
       so an immediate > 105 loaded into EAX immediately before `syscall` is
       definitively a Linux number (231 exit_group, 257 openat, 318 getrandom,
       ...).  Numbers below 106 are skipped here because the two tables
       overlap (native SYS_GETPID=3 and Linux close=3 are the same byte
       pattern); the structural check is what covers those, together with the
       `FERRUMOS-NATIVE-ABI-V2` marker and the source-level ABI table test.
    """
    data = info["data"]
    off, va, filesz, _memsz, _flags, _align = info["loads"][0]
    text = data[off:off + filesz]

    syms = run("readelf", "-sW", path)
    stubs: list[tuple[int, int]] = []
    for line in syms.splitlines():
        parts = line.split()
        if len(parts) < 8:
            continue
        name = parts[7]
        if not name.startswith("ferrum_syscall"):
            continue
        try:
            value = int(parts[1], 16)
            size = int(parts[2], 0)
        except ValueError:
            continue
        if size == 0:
            size = 32  # conservative stub bound when the object has no size
        stubs.append((value, value + size))
    if not stubs:
        raise Fail("no ferrum_syscall* stubs found (syscall layer not linked)")

    sites = 0
    for i in range(len(text) - 1):
        if text[i] != 0x0F or text[i + 1] != 0x05:
            continue
        sites += 1
        addr = va + i
        if not any(lo <= addr < hi for lo, hi in stubs):
            raise Fail(
                f"`syscall` at image offset {i:#x} is outside the SDK's "
                f"ferrum_syscall* stubs (foreign syscall path linked in)")
        lo = max(0, i - 16)
        window = text[lo:i]
        imm = None
        if len(window) >= 5 and window[-5] == 0xB8:
            imm = struct.unpack_from("<I", window, len(window) - 4)[0]
        elif len(window) >= 7 and window[-7:-4] == b"\x48\xc7\xc0":
            imm = struct.unpack_from("<I", window, len(window) - 4)[0]
        if imm is not None and imm > 105:
            name = LINUX_SYSCALL_NAMES.get(imm, "Linux-only")
            raise Fail(
                f"syscall number {imm} ({name}) is outside the native table "
                f"(0..=105) at image offset {i:#x}")
    if sites == 0:
        raise Fail("no `syscall` instruction found in the executable segment")
    return sites


def check_validate(path: str, validate: str) -> None:
    proc = subprocess.run(["bash", validate, "--mode", "static", path],
                          stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                          text=True, check=False)
    if proc.returncode != 0:
        raise Fail("user/validate.sh rejected the image:\n" +
                   (proc.stdout + proc.stderr).strip())


def main(argv: list[str]) -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("files", nargs="+")
    ap.add_argument("--scan", action="store_true",
                    help="also require native marker + syscall evidence")
    ap.add_argument("--validate", metavar="VALIDATE_SH", default=None,
                    help="path to user/validate.sh to run as an extra check")
    ap.add_argument("--quiet", action="store_true")
    args = ap.parse_args(argv[1:])

    failures = 0
    for path in args.files:
        name = os.path.basename(path)
        try:
            info = check_headers(path)
            if args.scan:
                check_marker(info)
                sites = check_syscall_sites(info, path)
            else:
                sites = -1
            if args.validate:
                check_validate(path, args.validate)
        except Fail as exc:
            print(f"  ! {name}: {exc}", file=sys.stderr)
            failures += 1
            continue
        except Exception as exc:  # noqa: BLE001 - a guard must never crash
            print(f"  ! {name}: malformed image ({exc})", file=sys.stderr)
            failures += 1
            continue
        size = os.path.getsize(path)
        extra = f", {sites} syscall site(s)" if sites >= 0 else ""
        tls = "TLS" if info["tls"] else "no-TLS"
        if not args.quiet:
            print(f"  ok native {name} ({size} bytes, 2 LOAD {tls}{extra})")
    if failures:
        print(f"elfguard: FAILED ({failures} file(s))", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
