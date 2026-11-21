#!/usr/bin/env bash
# Build the FerrumOS UEFI application -> boot/uefi/BOOTX64.EFI
#
# Reproducible, dependency free: clang (x86_64-unknown-windows target),
# lld-link, llvm-objcopy.  No gnu-efi, no EDK2, no crates.
set -euo pipefail
cd "$(dirname "$0")/.."

OUT_DIR=boot/uefi
OBJ_DIR="$OUT_DIR/obj"
EFI="$OUT_DIR/BOOTX64.EFI"

CC=${CC:-clang}
LD=${LD:-lld-link}
OBJCOPY=${OBJCOPY:-llvm-objcopy}

CFLAGS=(
    --target=x86_64-unknown-windows
    -ffreestanding
    -fshort-wchar
    -fno-stack-protector
    -mno-red-zone
    -mno-stack-arg-probe
    -fno-builtin
    -fno-asynchronous-unwind-tables
    -fno-unwind-tables
    -mcmodel=large
    -O2
    -Wall -Wextra -Werror
    -nostdlib
)
LDFLAGS=(
    /subsystem:efi_application
    /entry:efi_main
    /nodefaultlib
    /machine:x64
    /nologo
    /dynamicbase
    /fixed:no
    /ignore:4210
    /ignore:4254
    /debug:none
)

mkdir -p "$OBJ_DIR"
rm -f "$OBJ_DIR"/*.o "$OBJ_DIR"/*.bin "$EFI"

echo "[build_uefi] assembling trampoline"
"$CC" --target=x86_64-unknown-linux-gnu -c -nostdlib -x assembler \
    "$OUT_DIR/trampoline.S" -o "$OBJ_DIR/trampoline.o"
"$OBJCOPY" -O binary --only-section=.text \
    "$OBJ_DIR/trampoline.o" "$OBJ_DIR/trampoline.bin"

echo "[build_uefi] embedding trampoline blob"
"$CC" --target=x86_64-unknown-windows -c -nostdlib -ffreestanding \
    -I"$OBJ_DIR" "$OUT_DIR/trampoline_blob.S" -o "$OBJ_DIR/trampoline_blob.o"

echo "[build_uefi] compiling loader.c"
"$CC" "${CFLAGS[@]}" -c "$OUT_DIR/loader.c" -o "$OBJ_DIR/loader.o"

echo "[build_uefi] linking BOOTX64.EFI"
"$LD" "${LDFLAGS[@]}" \
    /out:"$EFI" \
    "$OBJ_DIR/loader.o" "$OBJ_DIR/trampoline_blob.o"

if [ ! -f "$EFI" ]; then
    echo "[build_uefi] ERROR: link produced no output" >&2
    exit 1
fi

SIZE=$(stat -c%s "$EFI")
echo "[build_uefi] OK: $EFI ($SIZE bytes)"
file "$EFI" || true
echo "$(cd "$(dirname "$EFI")" && pwd)/$(basename "$EFI")"
