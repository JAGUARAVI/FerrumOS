#!/usr/bin/env bash
# Rebuild the desktop and every boot artifact it needs.
#
# Order matters: the initrd is linked *into* the kernel image, so the kernel
# must be rebuilt after mkinitrd.py in order for /bin/desktop to be current.
set -euo pipefail
cd "$(dirname "$0")/../.."

echo "[1/6] user programs"
./user/build.sh

echo "[2/6] initrd"
python3 tools/mkinitrd.py

echo "[3/6] kernel"
(cd kernel && cargo build --release)

echo "[4/6] kernel.bin"
objcopy -O binary kernel/target/x86_64-unknown-none/release/ferrum-kernel build/kernel.bin
stat -c '  %n %s bytes' build/kernel.bin

echo "[5/6] BIOS image"
python3 tools/mkdisk.py \
    --stage1 build/stage1.bin --stage2 build/stage2.bin \
    --kernel build/kernel.bin --out build/ferrum-bios.img

echo "[6/6] UEFI image"
if [ ! -f build/efi-fat.img ]; then
    echo "  build/efi-fat.img missing: creating ESP with mtools" >&2
    rm -f build/efi-fat.img
    mkfs.vfat -F 32 -n FERRUM -C build/efi-fat.img 65536 >/dev/null
    mmd -i build/efi-fat.img ::/EFI ::/EFI/BOOT
    mcopy -i build/efi-fat.img boot/uefi/BOOTX64.EFI ::/EFI/BOOT/BOOTX64.EFI
fi
mcopy -o -i build/efi-fat.img build/kernel.bin ::/kernel.bin
python3 tools/mkdisk.py \
    --stage1 build/stage1.bin --stage2 build/stage2.bin \
    --kernel build/kernel.bin --efi build/efi-fat.img \
    --out build/ferrum-uefi.img

echo "done: build/ferrum-bios.img build/ferrum-uefi.img"
