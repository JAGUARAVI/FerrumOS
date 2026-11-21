#!/usr/bin/env python3
"""Check whether the built FerrumOS kernel fits below 4 MiB after the PMM
bitmap cap is reduced from 64 GiB to 16 GiB.

This reads the *actual* built kernel ELF (`nm -nS`), not a hand-copied number.
It reports the current layout (which will overlap 4 MiB) and the projected
layout after removing 1.5 MiB of bitmap, plus whether the physical 4..16 MiB
hole is already reserved in `kernel/src/pmm.rs`.

Usage:
    python3 compat/kernel_layout_check.py
    python3 compat/kernel_layout_check.py --json compat/artifacts/kernel-layout.json
"""

from __future__ import annotations

import argparse
import json
import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
DEFAULT_KERNEL = ROOT / "kernel/target/x86_64-unknown-none/release/ferrum-kernel"
PMM_RS = ROOT / "kernel/src/pmm.rs"
VMM_RS = ROOT / "kernel/src/vmm.rs"
LINKER_LD = ROOT / "kernel/linker.ld"

FOUR_MIB = 0x0040_0000
WINDOW_END = 0x0100_0000
OLD_CAP = 64 * 1024 * 1024 * 1024
NEW_CAP = 16 * 1024 * 1024 * 1024
BITMAP_16G = (NEW_CAP // 4096 // 64) * 8
BITMAP_8G = (8 * 1024 * 1024 * 1024 // 4096 // 64) * 8
PDS_16G = 16 * 4096
PDS_8G = 8 * 4096


def nm(path: Path) -> dict[str, tuple[int, int, str]]:
    out = subprocess.check_output(["nm", "-nS", str(path)], text=True)
    syms: dict[str, tuple[int, int, str]] = {}
    for line in out.splitlines():
        p = line.split()
        if len(p) == 4:
            addr, size, typ, name = p
            syms[name] = (int(addr, 16), int(size, 16), typ)
        elif len(p) == 3:
            addr, typ, name = p
            syms[name] = (int(addr, 16), 0, typ)
    return syms


def find(syms: dict[str, tuple[int, int, str]], suffix: str):
    for name, val in syms.items():
        if name == suffix or name.endswith(suffix):
            return name, val
    return None, None


def source_cap() -> tuple[int, str]:
    text = PMM_RS.read_text()
    m = re.search(r"pub const MAX_PHYS:\s*u64\s*=\s*([^;]+);", text)
    expr = m.group(1).strip() if m else ""
    val = None
    try:
        # The kernel expression is simple integer arithmetic.
        val = int(eval(expr, {"__builtins__": {}}, {}))
    except Exception:
        pass
    return (val if val is not None else 0), expr


def reserved_hole_present() -> bool:
    text = PMM_RS.read_text()
    # Accept any call that covers the window, not just a literal constant.
    patterns = [
        r"reserve_range\s*\(\s*0x0*40_0000\s*,\s*0x0*100_0000",
        r"reserve_range\s*\(\s*0x0040_0000\s*,\s*0x0100_0000",
        r"pmm_hole\s*\(",
    ]
    return any(re.search(p, text) for p in patterns)


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--kernel", type=Path, default=DEFAULT_KERNEL)
    ap.add_argument("--json", type=Path)
    args = ap.parse_args()

    if not args.kernel.exists():
        print(f"kernel ELF not found: {args.kernel}", file=sys.stderr)
        print("run `make kernel` (or cargo build) first", file=sys.stderr)
        return 2

    syms = nm(args.kernel)
    names = {}
    for want in ["__kernel_start", "__bss_start", "__bss_end", "__kernel_end", "__stack_top"]:
        name, val = find(syms, want)
        if val is None:
            print(f"missing symbol {want}", file=sys.stderr)
            return 2
        names[want] = val

    bitmap_name, bitmap = find(syms, "pmm6BITMAP")
    if bitmap is None:
        # Fall back to any symbol called BITMAP.
        bitmap_name, bitmap = find(syms, "BITMAP")
    if bitmap is None:
        print("missing PMM BITMAP symbol", file=sys.stderr)
        return 2

    pds_name, pds = find(syms, "vmm3PDS")
    pds_size = pds[1] if pds is not None else 0
    pds_16g = PDS_16G
    pds_savings = max(0, pds_size - pds_16g) if pds_size else 0
    pds8_savings = max(0, pds_size - PDS_8G) if pds_size else 0

    bss_end = names["__bss_end"][0]
    stack_top = names["__stack_top"][0]
    kernel_end = names["__kernel_end"][0]
    bitmap_addr, bitmap_size, _ = bitmap
    cap, cap_expr = source_cap()
    # If the lead has already applied the 16 GiB (or smaller) cap, the
    # current layout is the projected layout; do not subtract the saving
    # twice.
    if cap and cap <= NEW_CAP:
        delta = 0
    else:
        delta = bitmap_size - BITMAP_16G
    if delta < 0:
        print("bitmap is already smaller than the 16 GiB version", file=sys.stderr)
        return 2

    projected_bss_end = bss_end - delta
    projected_stack_top = stack_top - delta
    projected_kernel_end = kernel_end - delta
    pds_bss_end = projected_bss_end - pds_savings
    pds_stack_top = projected_stack_top - pds_savings
    pds_kernel_end = projected_kernel_end - pds_savings
    delta8 = max(0, bitmap_size - BITMAP_8G)
    b8_bss_end = bss_end - delta8
    b8_stack_top = stack_top - delta8
    b8_kernel_end = kernel_end - delta8
    b8pds_bss_end = b8_bss_end - pds8_savings
    b8pds_stack_top = b8_stack_top - pds8_savings
    b8pds_kernel_end = b8_kernel_end - pds8_savings
    hole = reserved_hole_present()

    report = {
        "kernel": str(args.kernel),
        "pmm_max_phys_expr": cap_expr,
        "pmm_max_phys": cap,
        "bitmap_symbol": bitmap_name,
        "bitmap_addr": bitmap_addr,
        "bitmap_size": bitmap_size,
        "bitmap_16g_size": BITMAP_16G,
        "bitmap_savings": delta,
        "current": {
            "kernel_start": names["__kernel_start"][0],
            "bss_end": bss_end,
            "kernel_end": kernel_end,
            "stack_top": stack_top,
            "fits_below_4m": kernel_end <= FOUR_MIB and stack_top <= FOUR_MIB,
        },
        "projected_16g": {
            "bss_end": projected_bss_end,
            "kernel_end": projected_kernel_end,
            "stack_top": projected_stack_top,
            "fits_below_4m": projected_kernel_end <= FOUR_MIB and projected_stack_top <= FOUR_MIB,
            "spare_below_4m": FOUR_MIB - projected_stack_top,
        },
        "pds_symbol": pds_name,
        "pds_size": pds_size,
        "projected_16g_shrunk_pds": {
            "pds_16g_size": pds_16g,
            "pds_savings": pds_savings,
            "bss_end": pds_bss_end,
            "kernel_end": pds_kernel_end,
            "stack_top": pds_stack_top,
            "fits_below_4m": pds_kernel_end <= FOUR_MIB and pds_stack_top <= FOUR_MIB,
            "spare_below_4m": FOUR_MIB - pds_stack_top,
        },
        "projected_8g": {
            "bitmap_size": BITMAP_8G,
            "bss_end": b8_bss_end,
            "kernel_end": b8_kernel_end,
            "stack_top": b8_stack_top,
            "fits_below_4m": b8_kernel_end <= FOUR_MIB and b8_stack_top <= FOUR_MIB,
            "spare_below_4m": FOUR_MIB - b8_stack_top,
        },
        "projected_8g_shrunk_pds": {
            "pds_8g_size": PDS_8G,
            "pds_savings": pds8_savings,
            "bss_end": b8pds_bss_end,
            "kernel_end": b8pds_kernel_end,
            "stack_top": b8pds_stack_top,
            "fits_below_4m": b8pds_kernel_end <= FOUR_MIB and b8pds_stack_top <= FOUR_MIB,
            "spare_below_4m": FOUR_MIB - b8pds_stack_top,
        },
        "physical_hole_4_16m_reserved_in_pmm": hole,
        "four_mib": FOUR_MIB,
        "window_end": WINDOW_END,
    }

    print("FerrumOS low-memory layout check")
    print("  kernel ELF:                  ", args.kernel)
    print(f"  PMM MAX_PHYS:                 {cap/1024/1024/1024:.0f} GiB ({cap_expr})")
    print(f"  BITMAP:                       {bitmap_size/1024:.0f} KiB at {bitmap_addr:#x}")
    print(f"  current __bss_end:            {bss_end:#x}  (4 MiB - {FOUR_MIB - bss_end:+#x})")
    print(f"  current __stack_top:          {stack_top:#x}")
    print(f"  current fits below 4 MiB:     {report['current']['fits_below_4m']}")
    print(f"  projected 16 GiB __bss_end:   {projected_bss_end:#x}")
    print(f"  projected 16 GiB stack top:   {projected_stack_top:#x}")
    applied = bool(cap) and cap <= NEW_CAP
    if applied:
        print(
            f"  applied layout fits:          {report['projected_16g']['fits_below_4m']}  "
            f"(stack {projected_stack_top:#x}, spare {report['projected_16g']['spare_below_4m']/1024:.0f} KiB)"
        )
    else:
        print(f"  16 GiB bitmap fits:           {report['projected_16g']['fits_below_4m']}  (stack {projected_stack_top:#x}, spare {report['projected_16g']['spare_below_4m']/1024:.0f} KiB)")
    if pds_size:
        pds_gib = pds_size // 4096
        print(f"  vmm PDS:                      {pds_size/1024:.0f} KiB ({pds_gib} GiB identity map)")
        print(f"  16 GiB bitmap + 16 GiB PDS:   {report['projected_16g_shrunk_pds']['fits_below_4m']}  (stack {pds_stack_top:#x}, spare {report['projected_16g_shrunk_pds']['spare_below_4m']/1024:.0f} KiB)")
    print(f"  8 GiB bitmap fits:            {report['projected_8g']['fits_below_4m']}  (stack {b8_stack_top:#x}, spare {report['projected_8g']['spare_below_4m']/1024:.0f} KiB)")
    if pds_size:
        print(f"  8 GiB bitmap + 8 GiB PDS:     {report['projected_8g_shrunk_pds']['fits_below_4m']}  (stack {b8pds_stack_top:#x}, spare {report['projected_8g_shrunk_pds']['spare_below_4m']/1024:.0f} KiB)")
    print(f"  4..16 MiB reserved in pmm.rs: {hole}")

    if args.json:
        args.json.parent.mkdir(parents=True, exist_ok=True)
        args.json.write_text(json.dumps(report, indent=2) + "\n")
        print(f"  JSON:                         {args.json}")

    any_fit = any(
        report[k]["fits_below_4m"]
        for k in [
            "projected_16g",
            "projected_16g_shrunk_pds",
            "projected_8g",
            "projected_8g_shrunk_pds",
        ]
    )
    if not any_fit:
        print("FAIL: no bitmap/PDS scenario fits below 4 MiB", file=sys.stderr)
        return 1
    if not report["projected_16g"]["fits_below_4m"]:
        print(
            "WARNING: the 16 GiB bitmap alone no longer fits below 4 MiB; use "
            "8 GiB (or shrink vmm::PDS, or move static arrays to the heap)",
            file=sys.stderr,
        )
    elif report["projected_16g"]["spare_below_4m"] < 256 * 1024:
        print(
            "WARNING: less than 256 KiB spare below 4 MiB; consider shrinking "
            "vmm::PDS to 16 GiB (saves 192 KiB) or moving static arrays to the heap",
            file=sys.stderr,
        )
    if not hole:
        print("NOTE: 4..16 MiB is not reserved yet; the lead's integration must add pmm::reserve(0x400000, 0x1000000)", file=sys.stderr)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
