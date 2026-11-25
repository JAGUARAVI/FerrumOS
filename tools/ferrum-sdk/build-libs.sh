#!/usr/bin/env bash
# Build the FerrumOS native SDK libraries (libferrumc.a + libferrumcxx.a).
#
# Host tools only: clang/clang++ (freestanding, x86_64-unknown-none) and ar.
# Output lives under tools/ferrum-sdk/build/<target>/ and is .gitignored; the
# install step copies it to sysroot/lib.
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
OUT="${1:-$HERE/build}"
CC="${FERRUM_CC:-clang}"
CXX="${FERRUM_CXX:-clang++}"
AR="${FERRUM_AR:-ar}"

TARGET="x86_64-unknown-none"
RESDIR="$("$CC" --target=$TARGET -print-resource-dir)"
COMMON=(
    --target=$TARGET
    -ffreestanding
    -fno-builtin
    -fno-stack-protector
    -fno-pic
    -fno-pie
    -mno-red-zone
    -mcmodel=large
    -O2
    -Wall
    -Wextra
    -Wno-unused-parameter
    -nostdinc
    -isystem "$RESDIR/include"
    -I "$HERE/lib/include"
)

mkdir -p "$OUT/obj"

c_objs=()
for src in "$HERE"/lib/src/*.c; do
    obj="$OUT/obj/$(basename "$src" .c).o"
    "$CC" "${COMMON[@]}" -std=c11 -c "$src" -o "$obj"
    c_objs+=("$obj")
done

asm_objs=()
for src in "$HERE"/lib/src/*.S; do
    obj="$OUT/obj/$(basename "$src" .S).o"
    "$CC" "${COMMON[@]}" -c "$src" -o "$obj"
    asm_objs+=("$obj")
done

rm -f "$OUT/libferrumc.a"
"$AR" rcs "$OUT/libferrumc.a" "${c_objs[@]}" "${asm_objs[@]}"

# C++ runtime is a separate archive so C programs never link it by accident.
cxx_objs=()
for src in "$HERE"/lib/src/*.cpp; do
    obj="$OUT/obj/$(basename "$src" .cpp).o"
    "$CXX" "${COMMON[@]}" -std=c++17 -fno-exceptions -fno-rtti \
        -fno-threadsafe-statics -c "$src" -o "$obj"
    cxx_objs+=("$obj")
done
rm -f "$OUT/libferrumcxx.a"
"$AR" rcs "$OUT/libferrumcxx.a" "${cxx_objs[@]}"

printf 'sdk libs: %s (%s bytes), %s (%s bytes)\n' \
    "$OUT/libferrumc.a" "$(stat -c%s "$OUT/libferrumc.a")" \
    "$OUT/libferrumcxx.a" "$(stat -c%s "$OUT/libferrumcxx.a")"
