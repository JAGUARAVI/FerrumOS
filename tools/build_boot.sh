#!/usr/bin/env bash
# Build BIOS stage1 + stage2 -> build/stage1.bin build/stage2.bin
set -euo pipefail
cd "$(dirname "$0")/.."
mkdir -p build
CFLAGS="-c -nostdlib -ffreestanding -fno-pie -fno-stack-protector -fno-asynchronous-unwind-tables -fno-unwind-tables -m32"
gcc $CFLAGS boot/stage1.S -o build/stage1.o
ld -m elf_i386 -nostdlib -Ttext 0x7c00 build/stage1.o -o build/stage1.elf
objcopy -O binary -j .text build/stage1.elf build/stage1.bin
gcc $CFLAGS boot/stage2.S -o build/stage2.o
ld -m elf_i386 -nostdlib -Ttext 0x8000 build/stage2.o -o build/stage2.elf
objcopy -O binary -j .text build/stage2.elf build/stage2.bin
echo "stage1: $(stat -c%s build/stage1.bin) bytes"
echo "stage2: $(stat -c%s build/stage2.bin) bytes"
