#!/usr/bin/env python3
"""Host-side ELF load-policy preflight for FerrumOS Linux tasks.

This is deliberately a *host* check: the live kernel rejects an oversized
image before userspace starts, and recording that fact must not need a boot.
The rules mirror the current kernel:

  * ``linux::read_vfs_file`` refuses any exec image larger than 128 MiB
    (``MAX_EXEC_IMAGE``), before the ELF header is validated;
  * an ``ET_EXEC`` (or a static PIE routed through the low path) is mapped by
    ``linux::load_segment_at(..., low=true)`` and every PT_LOAD must lie in
    the private 4..16 MiB user window;
  * a PIE whose relative span does not fit the low window is placed in the
    4 TiB high arena, which is supported;
  * the only accepted PT_INTERP is the glibc loader path rewritten to
    ``/disk/lib64/ld-linux-x86-64.so.2``; a musl interpreter is rejected.

The output is JSON so the gate can attach it to its result manifest.  A
non-zero exit is *not* an error: it means at least one supplied binary is
BLOCKED, which is the finding this check exists to report.
"""
from __future__ import annotations

import argparse
import json
import os
import struct
import sys

MAX_EXEC_IMAGE = 128 * 1024 * 1024
LOW_START = 0x0040_0000
LOW_END = 0x0100_0000
LOW_FIT_MAX = 0x00DF_F000  # BRK_LIMIT: LOW_START + load_max must be <= this
HIGH_START = 0x0000_4000_0000_0000
KERNEL_BASE = 0x0100_0000
# The linked kernel's BSS/stack are identity-mapped by the Linux PML4 below
# this bound (docs/MEMORY.md, AGENTS.md: __stack_top 0x223b000 today).  Keep a
# conservative bound so a re-measured kernel cannot silently invalidate it.
KERNEL_END_CONSERVATIVE = 0x0240_0000  # 36 MiB

PT_LOAD = 1
PT_INTERP = 3
ET_EXEC = 2
ET_DYN = 3


class ElfError(Exception):
    pass


def parse_elf(path: str) -> dict:
    with open(path, "rb") as fh:
        head = fh.read(64)
        if len(head) < 64 or head[:4] != b"\x7fELF" or head[4] != 2 or head[5] != 1:
            raise ElfError("not a little-endian ELF64 file")
        e_type, = struct.unpack_from("<H", head, 16)
        e_machine, = struct.unpack_from("<H", head, 18)
        e_entry, = struct.unpack_from("<Q", head, 24)
        e_phoff, = struct.unpack_from("<Q", head, 32)
        e_phentsize, e_phnum = struct.unpack_from("<HH", head, 54)
        if e_machine != 62:
            raise ElfError(f"not x86_64 (e_machine={e_machine})")
        if e_phentsize != 56 or e_phnum == 0 or e_phnum > 512:
            raise ElfError(f"bad program-header table ({e_phnum} x {e_phentsize})")
        fh.seek(e_phoff)
        table = fh.read(e_phentsize * e_phnum)
        if len(table) != e_phentsize * e_phnum:
            raise ElfError("truncated program-header table")
    loads = []
    interp = None
    for i in range(e_phnum):
        p = table[i * 56:(i + 1) * 56]
        p_type, p_flags, p_offset, p_vaddr, _, p_filesz, p_memsz, p_align = \
            struct.unpack("<IIQQQQQQ", p)
        if p_type == PT_LOAD:
            loads.append({
                "vaddr": p_vaddr,
                "end": p_vaddr + p_memsz,
                "filesz": p_filesz,
                "memsz": p_memsz,
                "flags": p_flags,
            })
        elif p_type == PT_INTERP:
            with open(path, "rb") as fh:
                fh.seek(p_offset)
                raw = fh.read(p_filesz)
            interp = raw.split(b"\0", 1)[0].decode("ascii", "replace")
    if not loads:
        raise ElfError("no PT_LOAD")
    return {
        "type": e_type,
        "entry": e_entry,
        "interp": interp,
        "loads": loads,
        "span_start": min(x["vaddr"] for x in loads),
        "span_end": max(x["end"] for x in loads),
    }


def classify(path: str) -> dict:
    out = {
        "path": path,
        "name": os.path.basename(path),
        "file_size": os.path.getsize(path),
        "verdict": "UNKNOWN",
        "reasons": [],
    }
    try:
        elf = parse_elf(path)
    except (OSError, ElfError) as exc:
        out.update(verdict="NOT-ELF", reasons=[str(exc)])
        return out
    out.update({
        "elf_type": "ET_EXEC" if elf["type"] == ET_EXEC else
                    "ET_DYN" if elf["type"] == ET_DYN else f"type-{elf['type']}",
        "entry": elf["entry"],
        "interp": elf["interp"],
        "span_start": elf["span_start"],
        "span_end": elf["span_end"],
        "span": elf["span_end"] - elf["span_start"],
        "loads": elf["loads"],
    })
    reasons = []
    if out["file_size"] > MAX_EXEC_IMAGE:
        reasons.append(
            f"file is {out['file_size']} bytes > MAX_EXEC_IMAGE "
            f"{MAX_EXEC_IMAGE} (linux::read_vfs_file returns ENOEXEC)")
    if elf["type"] == ET_EXEC:
        for i, seg in enumerate(elf["loads"]):
            if seg["vaddr"] < LOW_START or seg["end"] > LOW_END:
                reasons.append(
                    f"ET_EXEC PT_LOAD[{i}] {seg['vaddr']:#x}..{seg['end']:#x} "
                    f"is outside the 4..16 MiB low window")
                break
        if elf["span_end"] > KERNEL_BASE:
            reasons.append(
                f"image span reaches {elf['span_end']:#x}, overlapping the "
                f"kernel identity map at {KERNEL_BASE:#x}..{KERNEL_END_CONSERVATIVE:#x}")
    elif elf["type"] == ET_DYN:
        if out["span"] > LOW_FIT_MAX - LOW_START:
            out["placement"] = "high-arena"
        else:
            out["placement"] = "low-window"
    else:
        reasons.append("not ET_EXEC or ET_DYN")
    if elf["interp"] is not None and elf["interp"] not in (
            "/lib64/ld-linux-x86-64.so.2", "/disk/lib64/ld-linux-x86-64.so.2"):
        reasons.append(
            f"PT_INTERP {elf['interp']!r} is not the supported glibc loader "
            "(musl interpreters are rejected)")
    if reasons:
        out["verdict"] = "BLOCKED"
        out["reasons"] = reasons
    else:
        out["verdict"] = "OK"
    return out


def main(argv=None) -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("files", nargs="+")
    ap.add_argument("--json", default=None, help="write the report JSON here")
    args = ap.parse_args(argv)
    report = [classify(p) for p in args.files]
    text = json.dumps(report, indent=2)
    if args.json:
        with open(args.json, "w") as fh:
            fh.write(text + "\n")
    print(text)
    return 0 if all(r["verdict"] != "BLOCKED" for r in report) else 1


if __name__ == "__main__":
    sys.exit(main())
