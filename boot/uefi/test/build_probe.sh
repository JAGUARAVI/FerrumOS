#!/usr/bin/env bash
# Build boot/uefi/test/probe.bin: a self-checking kernel for the UEFI loader.
set -euo pipefail
cd "$(dirname "$0")"
mkdir -p obj
OUT=../../../build/uefi-probe.bin

CC=${CC:-clang}

"$CC" -c -nostdlib -ffreestanding -fno-pie -m64 -mno-red-zone \
    -O2 -Wall -Wextra -Werror -fno-builtin -fno-stack-protector \
    probe_entry.S -o obj/probe_entry.o
"$CC" -c -nostdlib -ffreestanding -fno-pie -m64 -mno-red-zone \
    -O2 -Wall -Wextra -Werror -fno-builtin -fno-stack-protector \
    -fno-asynchronous-unwind-tables -fno-unwind-tables \
    probe.c -o obj/probe.o
ld -nostdlib -T probe.ld -o obj/probe.elf obj/probe_entry.o obj/probe.o
objcopy -O binary obj/probe.elf "$OUT"
echo "built $OUT ($(stat -c%s "$OUT") bytes)"
