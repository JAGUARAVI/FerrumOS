#!/usr/bin/env bash
# End-to-end UEFI boot test.
#
#  1. build the stub kernel        (build/stub.bin)
#  2. build the UEFI application   (boot/uefi/BOOTX64.EFI)
#  3. make a 64 MiB FAT32 ESP with /EFI/BOOT/BOOTX64.EFI + /kernel.bin
#  4. boot it under OVMF in QEMU with serial logging
#  5. assert the kernel's magic line appears in the serial log
#
# Modes:
#   default     boot build/stub.bin, expect "STUB magic OK" + "STUB-HALT"
#   --probe     boot the self-checking verifier from test/probe.c and require
#               "PROBE RESULT: PASS" (validates every BootInfo field, CR3,
#               page tables, memory map, framebuffer and ABI flags)
#
# Usage: boot/uefi/test/test_uefi.sh [--probe] [--no-build] [--timeout SECS]
set -euo pipefail
cd "$(dirname "$0")/../../.."

BUILD=build
ESP="$BUILD/uefi-esp.img"
SERIAL="$BUILD/uefi-serial.log"
VARS="$BUILD/OVMF_VARS.test.fd"
TIMEOUT=45
DO_BUILD=1
MODE=stub

while [ $# -gt 0 ]; do
    case "$1" in
        --probe)    MODE=probe ;;
        --no-build) DO_BUILD=0 ;;
        --timeout)  TIMEOUT="$2"; shift ;;
        *) echo "unknown argument: $1" >&2; exit 2 ;;
    esac
    shift
done

mkdir -p "$BUILD"

if [ "$DO_BUILD" = 1 ]; then
    bash tools/build_uefi.sh
    if [ "$MODE" = probe ]; then
        bash boot/uefi/test/build_probe.sh
    else
        # The shipped stub linker script still targets the old 1 MiB base.
        # Generate a 16 MiB variant in build/ so this loader test follows the
        # Boot ABI without editing boot/stub (owned by the boot workstream).
        sed 's/= 0x100000;/= 0x1000000;/' boot/stub/stub.ld > "$BUILD/stub-16m.ld"
        ${CC:-gcc} -c -nostdlib -ffreestanding -fno-pie -m64 -mno-red-zone \
            boot/stub/stub.S -o "$BUILD/stub.o"
        ld -nostdlib -T "$BUILD/stub-16m.ld" -o "$BUILD/stub.elf" "$BUILD/stub.o"
        objcopy -O binary "$BUILD/stub.elf" "$BUILD/stub.bin"
        # The flat handoff has no BSS metadata; the shipped stub relies on the
        # loader zeroing the tail of its window.  Pad across the first .bss page
        # so both the direct and staged loader paths see zeroed BSS.
        python3 - "$BUILD/stub.bin" <<'PY'
import os, sys
p = sys.argv[1]
n = os.path.getsize(p)
pad = (-n) % 4096 + 4096
with open(p, "ab") as f:
    f.write(b"\0" * pad)
PY
        echo "[test_uefi] built $BUILD/stub.bin ($(stat -c%s "$BUILD/stub.bin") bytes at 16 MiB)"
    fi
fi

if [ "$MODE" = probe ]; then
    KERNEL="$BUILD/uefi-probe.bin"
    SERIAL="$BUILD/uefi-probe-serial.log"
else
    KERNEL="$BUILD/stub.bin"
    SERIAL="$BUILD/uefi-serial.log"
fi
[ -f "$KERNEL" ] || { echo "[test_uefi] missing $KERNEL (drop --no-build)" >&2; exit 1; }

# ---- FAT32 ESP -----------------------------------------------------------
# 64 MiB FAT32 "superfloppy": no partition table, which OVMF mounts directly.
rm -f "$ESP"
dd if=/dev/zero of="$ESP" bs=1M count=64 status=none
mformat -i "$ESP" -F -v FERRUMESP -h 32 -s 32 ::
mmd -i "$ESP" ::/EFI ::/EFI/BOOT
mcopy -i "$ESP" boot/uefi/BOOTX64.EFI ::/EFI/BOOT/BOOTX64.EFI
mcopy -i "$ESP" "$KERNEL" ::/kernel.bin
echo "[test_uefi] ESP: $ESP ($(basename "$KERNEL") as /kernel.bin)"
mdir -i "$ESP" -/ :: | sed 's/^/[test_uefi]   /'

# ---- OVMF vars (a writable copy per boot) --------------------------------
cp /usr/share/edk2/x64/OVMF_VARS.4m.fd "$VARS"

rm -f "$SERIAL"
echo "[test_uefi] booting QEMU/OVMF, serial -> $SERIAL"
set +e
timeout "$TIMEOUT" qemu-system-x86_64 \
    -M q35 \
    -m 512 \
    -vga std \
    -drive if=pflash,format=raw,readonly=on,file=/usr/share/edk2/x64/OVMF_CODE.4m.fd \
    -drive if=pflash,format=raw,file="$VARS" \
    -drive file="$ESP",format=raw,if=ide \
    -display none \
    -serial "file:$SERIAL" \
    -net none \
    -no-reboot
RC=$?
set -e
# timeout(1) exits 124 when the kernel halts as designed; anything else is a
# real QEMU failure unless the guest powered off cleanly.
if [ "$RC" != 0 ] && [ "$RC" != 124 ]; then
    echo "[test_uefi] qemu exited with $RC" >&2
fi

echo "[test_uefi] ---- serial log ----"
cat "$SERIAL" 2>/dev/null || true
echo "[test_uefi] -------------------"

ok=1
if [ "$MODE" = probe ]; then
    if grep -q "PROBE RESULT: PASS" "$SERIAL"; then :; else ok=0; fi
    grep -q "PROBE-HALT" "$SERIAL" || ok=0
    grep -q "PROBE FAIL" "$SERIAL" && ok=0
else
    # The stub prints "STUB bootinfo=0x<magic>" then "STUB magic OK".  Accept
    # the one-line phrasing too so a stub format change does not mask success.
    if grep -q "STUB magic 534f4d5552524546 OK" "$SERIAL"; then
        :
    elif grep -q "STUB magic OK" "$SERIAL" && grep -qi "STUB bootinfo=0x534f4d5552524546" "$SERIAL"; then
        :
    else
        ok=0
    fi
    grep -q "STUB-HALT" "$SERIAL" || ok=0
fi

if [ "$ok" = 1 ]; then
    echo "[test_uefi] PASS: $MODE kernel reached from BOOTX64.EFI"
else
    echo "[test_uefi] FAIL: expected $MODE output missing" >&2
    exit 1
fi
