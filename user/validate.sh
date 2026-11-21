#!/usr/bin/env bash
# Validate one FerrumOS user ELF: static ET_EXEC @ 0x400000, no PT_INTERP,
# no dynamic section, no undefined symbols, sane size.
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
if ! printf '%s\n' "$ph" | grep -qE '^ *LOAD '; then
    echo "    ! no LOAD segment"
    fail=1
fi
# First LOAD must cover the link address so the kernel's p_vaddr mapping lands
# the entry point exactly at USER_BASE + 0x400000.
first_load_vaddr="$(printf '%s\n' "$ph" | awk '$1=="LOAD"{print $3; exit}')"
if [ "$((first_load_vaddr))" -ne "$((0x10000400000))" ]; then
    echo "    ! first LOAD vaddr is $first_load_vaddr"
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
if [ "$size" -gt $((16 * 1024 * 1024)) ]; then
    echo "    ! size $size exceeds 16 MiB"
    fail=1
fi

if [ "$fail" -ne 0 ]; then
    echo "    ! VALIDATION FAILED: $elf" >&2
    exit 1
fi
