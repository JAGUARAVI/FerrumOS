#!/usr/bin/env bash
# Build the in-guest C compiler and its sysroot.
#
# The compiler is TinyCC, a small, self-contained C compiler whose linker is
# part of the same binary.  It is built *for* the native ABI and links against
# the musl port, so the resulting `/disk/bin/tcc` runs inside FerrumOS and
# compiles a C program into a static native ELF with no host toolchain in the
# path:
#
#     ferrum:/# run /disk/bin/tcc /disk/hello.c -o /disk/hello
#     ferrum:/# run /disk/hello
#
# The vendored tree (third_party/tinycc) stays pristine.  This script copies
# it to a scratch directory and applies the two target edits:
#
#   1. x86_64-link.c: ELF_START_ADDR is the native image base
#      0x10000400000 instead of Linux's 0x400000.
#   2. libtcc.c: tcc_new() defaults to static linking, because this runtime
#      has no dynamic loader for a musl-built image.
#
# Output:
#   tools/ferrum-sdk/build/tcc/tcc        the guest compiler (native ELF)
#   tools/ferrum-sdk/build/tcc/sysroot/   crt1.o, crti.o, crtn.o, libc.a,
#                                         libtcc1.a, include/
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
SDK="$(cd "$HERE/.." && pwd)"
ROOT="$(cd "$SDK/../.." && pwd)"
SRC="$ROOT/third_party/tinycc"
MUSL="$SDK/build/musl"
OUT="${1:-$SDK/build/tcc}"
WORK="$OUT/src"
TARGET="x86_64-unknown-none"
CC="${FERRUM_CC:-clang}"
JOBS="${JOBS:-$(nproc)}"

if [ ! -f "$SRC/tcc.c" ]; then
    echo "ferrum-tcc: $SRC is not a TinyCC tree" >&2
    exit 1
fi

# The runtime is the musl port; build it first when it is not there yet.
if [ ! -f "$MUSL/libc.a" ] || [ ! -d "$MUSL/include" ]; then
    echo "ferrum-tcc: building the musl runtime first"
    "$ROOT/third_party/musl/build-ferrum.sh"
fi

rm -rf "$WORK"
mkdir -p "$OUT"
cp -a "$SRC" "$WORK"
cp "$HERE/config.h" "$WORK/config.h"

# ---- target edits --------------------------------------------------------
python3 - "$WORK" <<'PY'
import sys, pathlib
work = pathlib.Path(sys.argv[1])

p = work / "x86_64-link.c"
s = p.read_text()
if "#define ELF_START_ADDR 0x10000400000" not in s:
    s = s.replace("#define ELF_START_ADDR 0x400000",
                  "#define ELF_START_ADDR 0x10000400000")
    p.write_text(s)

p = work / "libtcc.c"
s = p.read_text()
needle = "    s->unwind_tables = 1;\n"
add = ("#ifdef CONFIG_TCC_STATIC_DEFAULT\n"
       "    /* FerrumOS: no dynamic loader for this runtime. */\n"
       "    s->static_link = 1;\n"
       "#endif\n")
if "CONFIG_TCC_STATIC_DEFAULT" not in s:
    s = s.replace(needle, needle + add, 1)
    p.write_text(s)
PY

# ---- tcc's predefined macros as C strings --------------------------------
# c2str is a build-time host tool (it only turns include/tccdefs.h into a C
# string literal); nothing about the produced compiler is host-dependent.
"$CC" -DC2STR "$WORK/conftest.c" -o "$OUT/c2str"
"$OUT/c2str" "$WORK/include/tccdefs.h" "$WORK/tccdefs_.h"

# ---- compile tcc for the native ABI -------------------------------------
CFLAGS=(
    "--target=$TARGET"
    -ffreestanding -fno-builtin -fno-stack-protector
    -fno-pic -fno-pie -mno-red-zone -mcmodel=large
    -O2 -w -D_GNU_SOURCE -DONE_SOURCE=0 -DTCC_TARGET_X86_64
    -I"$WORK" -nostdinc -isystem "$MUSL/include"
)
# tcc.c includes tcctools.c itself, so tcctools.c is not a separate object.
SOURCES="tcc.c libtcc.c tccpp.c tccgen.c tccdbg.c tccelf.c tccasm.c tccrun.c
         x86_64-gen.c x86_64-link.c i386-asm.c"
OBJECTS=()
for f in $SOURCES; do
    o="$OUT/$(basename "$f" .c).o"
    "$CC" "${CFLAGS[@]}" -c "$WORK/$f" -o "$o"
    OBJECTS+=("$o")
done

# ---- startup object for the compiler itself ------------------------------
"$CC" "--target=$TARGET" -c "$ROOT/third_party/musl/ferrum/crt0.S" \
    -o "$OUT/crt0.o"

RESDIR="$("$CC" "--target=$TARGET" -print-resource-dir)"
BUILTINS="$RESDIR/lib/linux/libclang_rt.builtins-x86_64.a"
[ -f "$BUILTINS" ] || BUILTINS="$RESDIR/lib/libclang_rt.builtins-x86_64.a"

"$CC" "--target=$TARGET" -fuse-ld=lld -nostdlib -static \
    -Wl,-T,"$SDK/lib/ferrum.ld" -Wl,--build-id=none -Wl,-z,noexecstack \
    "$OUT/crt0.o" "${OBJECTS[@]}" \
    -Wl,--start-group "$MUSL/libc.a" -Wl,--end-group \
    "$BUILTINS" -o "$OUT/tcc"

# ---- the sysroot a compiled program links against ------------------------
SYS="$OUT/sysroot"
rm -rf "$SYS"
mkdir -p "$SYS"
cp "$OUT/crt0.o" "$SYS/crt1.o"
: > "$OUT/empty.c"
"$CC" -c "$OUT/empty.c" -o "$SYS/crti.o"
cp "$SYS/crti.o" "$SYS/crtn.o"
cp "$MUSL/libc.a" "$SYS/libc.a"
cp -a "$MUSL/include" "$SYS/include"
"$CC" "${CFLAGS[@]}" -c "$WORK/lib/libtcc1.c" -o "$OUT/libtcc1.o"
ar rcs "$SYS/libtcc1.a" "$OUT/libtcc1.o"

printf 'ferrum-tcc: %s (%s bytes), sysroot in %s\n' \
    "$OUT/tcc" "$(stat -c %s "$OUT/tcc")" "$SYS"
