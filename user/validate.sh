#!/usr/bin/env bash
# Validate one FerrumOS user ELF: static ET_EXEC @ 0x400000, no PT_INTERP,
# no dynamic section, no undefined symbols, sane size, and per-segment W^X.
set -euo pipefail

elf="${1:?usage: validate.sh <elf>}"
fail=0

hdr="$(readelf -hW "$elf")"
case "$hdr" in
    *"Type:"*"EXEC"*) ;;
    *) echo "    ! not ET_EXEC"; fail=1 ;;
esac
case "$hdr" in
    *"Machine:"*"X86-64"*) ;;
    *) echo "    ! not x86-64"; fail=1 ;;
esac
entry="$(printf '%s\n' "$hdr" | sed -n 's/^ *Entry point address: *//p')"
if [ "$((entry))" -ne "$((0x10000400000))" ]; then
    echo "    ! entry point is $entry, expected 0x10000400000"
    fail=1
fi

ph="$(readelf -lW "$elf")"
if printf '%s\n' "$ph" | grep -qE '^ *(INTERP|DYNAMIC) '; then
    echo "    ! unexpected INTERP/DYNAMIC segment"
    fail=1
fi

# Segment policy: every LOAD is inside the user window and page aligned, the
# first LOAD starts at the link address, no page is both writable and
# executable, and the entry point lies in an executable LOAD.
segcheck="$(printf '%s\n' "$ph" | python3 -c '
import sys
entry = int(sys.argv[1], 0)
low = 0x10000400000
high = 0x10000400000 + 64 * 1024 * 1024
loads = []
for line in sys.stdin:
    t = line.split()
    if not t or t[0] != "LOAD":
        continue
    off, vaddr, paddr, filesz, memsz = t[1:6]
    rest = t[6:]
    align = rest[-1]
    flags = "".join(rest[:-1])
    loads.append((int(vaddr, 0), int(memsz, 0), flags, int(align, 0)))
errs = []
if not loads:
    errs.append("no LOAD segment")
if loads and loads[0][0] != low:
    errs.append("first LOAD vaddr is %#x" % loads[0][0])
if len(loads) > 8:
    errs.append("too many LOAD segments: %d" % len(loads))
for va, sz, fl, al in loads:
    if va < low or va + sz > high:
        errs.append("LOAD %#x outside user window" % va)
    if al and va % al != 0:
        errs.append("LOAD %#x not congruent to align %#x" % (va, al))
    if "W" in fl and "E" in fl:
        errs.append("W+X LOAD at %#x" % va)
if not any(va <= entry < va + sz and "E" in fl for va, sz, fl, al in loads):
    errs.append("entry %#x not inside an executable LOAD" % entry)
print("; ".join(errs))
' "$((entry))")"
if [ -n "$segcheck" ]; then
    printf '    ! %s\n' "$segcheck"
    fail=1
fi

if readelf -dW "$elf" >/dev/null 2>&1; then
    if readelf -dW "$elf" 2>/dev/null | grep -q 'NEEDED'; then
        echo "    ! has DT_NEEDED"
        fail=1
    fi
fi

undef="$(readelf -sW "$elf" | awk '$7=="UND" && $8!="" {print $8}' | sort -u)"
if [ -n "$undef" ]; then
    echo "    ! undefined symbols:"
    printf '%s\n' "$undef" | sed 's/^/        /'
    fail=1
fi

# The ELF header entry (checked above) is authoritative; LTO images are
# stripped and may not carry a .symtab.
size=$(stat -c%s "$elf")
max_size="${FERRUM_MAX_ELF_SIZE:-$((1024 * 1024))}"
if [ "$size" -gt "$max_size" ]; then
    echo "    ! size $size exceeds the configured limit $max_size"
    fail=1
fi

if [ "$fail" -ne 0 ]; then
    echo "    ! VALIDATION FAILED: $elf" >&2
    exit 1
fi
