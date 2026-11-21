#!/usr/bin/env bash
# Build the bootloader test stub -> build/stub.bin
set -euo pipefail
cd "$(dirname "$0")/.."
mkdir -p build
gcc -c -nostdlib -ffreestanding -fno-pie -m64 -mno-red-zone \
    boot/stub/stub.S -o build/stub.o
ld -nostdlib -T boot/stub/stub.ld -o build/stub.elf build/stub.o
objcopy -O binary build/stub.elf build/stub.bin
echo "built build/stub.bin ($(stat -c%s build/stub.bin) bytes)"
