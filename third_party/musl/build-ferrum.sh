#!/usr/bin/env bash
# Build the FerrumOS native-ABI C library from the vendored musl sources.
#
# The vendored musl tree is kept byte-identical to upstream 1.2.5.  The port
# is an *overlay* applied into a scratch build directory:
#
#   ferrum/syscall_arch.h   replaces arch/x86_64/syscall_arch.h
#   ferrum/crt_arch.h       replaces arch/x86_64/crt_arch.h
#   ferrum/translate.c      the Linux-number -> native-ABI translator
#   ferrum/tls.c            static TLS from the kernel's PT_TLS block
#   ferrum/thread.c         pthread_create over SYS_THREAD_CREATE
#
# Output: tools/ferrum-sdk/build/musl/{libc.a,include/}
#
# The build is a normal musl build with CC pointing at clang for
# x86_64-unknown-none and the overlay headers first on the include path.
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$HERE/../.." && pwd)"
SRC="$ROOT/third_party/musl"
OUT="${1:-$ROOT/tools/ferrum-sdk/build/musl}"
JOBS="${JOBS:-$(nproc)}"

CC="${FERRUM_CC_MUSL:-clang}"
TARGET="x86_64-unknown-none"

# Freestanding flag set matching the SDK's other archives.  musl compiles
# itself with -ffreestanding -nostdinc and its own include/ tree; the overlay
# only supplies the arch header and the translator.
COMMON_FLAGS=(
    "--target=$TARGET"
    -mno-red-zone
    -mcmodel=large
    -fno-pic
    -fno-pie
    -fno-stack-protector
    -fno-asynchronous-unwind-tables
    -fno-unwind-tables
    -O2
    -w
)

if [ ! -f "$SRC/src/internal/syscall.h" ]; then
    echo "ferrum-musl: $SRC is not a musl tree" >&2
    exit 1
fi

# Fresh scratch tree: the overlay must be applied to a copy so repeated builds
# are deterministic and the vendored sources never drift.
WORK="$OUT/src"
rm -rf "$WORK"
mkdir -p "$OUT"
cp -a "$SRC" "$WORK"

# Drop the upstream build artifacts and the targets the port does not build.
rm -rf "$WORK"/obj "$WORK"/lib "$WORK"/config.mak "$WORK"/config.h \
       "$WORK"/tools/*.o 2>/dev/null || true

# ---- overlay -------------------------------------------------------------
cp "$SRC/ferrum/syscall_arch.h" "$WORK/arch/x86_64/syscall_arch.h"
cp "$SRC/ferrum/crt_arch.h" "$WORK/arch/x86_64/crt_arch.h"
cp "$SRC/ferrum/syscall_cp.s" "$WORK/src/thread/x86_64/syscall_cp.s"
cp "$SRC/ferrum/__set_thread_area.s" "$WORK/src/thread/x86_64/__set_thread_area.s"
cp "$SRC/ferrum/__unmapself.s" "$WORK/src/thread/x86_64/__unmapself.s"
# The port replaces musl's raw-Linux clone with SYS_THREAD_CREATE.
rm -f "$WORK/src/thread/x86_64/clone.s"
cp "$SRC/ferrum/clone.c" "$WORK/src/thread/clone.c"
# __init_tls reads PT_TLS through linker symbols (no AT_PHDR for ET_EXEC).
cp "$SRC/ferrum/init_tls.c" "$WORK/src/env/__init_tls.c"
cp "$SRC/ferrum/kstat.h" "$WORK/arch/x86_64/kstat.h" 2>/dev/null || true

# The native port's own objects.  They become part of libc.a so a single
# archive is all a program links.
FERRUM_C=""
for f in "$SRC"/ferrum/*.c; do
    case "$(basename "$f")" in
        clone.c|init_tls.c) continue ;;  # overlaid above, not extra objects
    esac
    FERRUM_C="$FERRUM_C $(basename "$f" .c)"
done

cd "$WORK"

# musl's configure runs compiler probes; give it the freestanding flags so the
# probes test the real target rather than the host.
CC="$CC" \
CFLAGS="${COMMON_FLAGS[*]}" \
LDFLAGS="-fuse-ld=lld" \
LIBCC="" \
./configure --target=x86_64-linux-gnu \
            --disable-shared \
            --prefix="$OUT/install" >"$OUT/configure.log" 2>&1 \
    || { echo "ferrum-musl: configure failed; see $OUT/configure.log" >&2; tail -20 "$OUT/configure.log" >&2; exit 1; }

# Force the arch override through config.mak: musl's CFLAGS_ALL already
# includes -Iarch/$(ARCH) etc., and we replaced that file in place, so no
# extra include path is needed.

# Reuse an already-built libc.a unless the caller asked for a clean build.
if [ ! -f lib/libc.a ] || [ "${FERRUM_MUSL_CLEAN:-0}" != "0" ]; then
    make -j"$JOBS" lib/libc.a >>"$OUT/build.log" 2>&1 \
        || { echo "ferrum-musl: build failed; tail of $OUT/build.log:" >&2; tail -40 "$OUT/build.log" >&2; exit 1; }
fi

# Add the Ferrum-specific objects to the archive.
for name in $FERRUM_C; do
    obj="obj/ferrum/$name.o"
    mkdir -p obj/ferrum
    $CC "${COMMON_FLAGS[@]}" -std=c11 \
        -D_GNU_SOURCE -D_XOPEN_SOURCE=700 \
        -Iarch/x86_64 -Iarch/generic -Iobj/src/internal -Isrc/internal \
        -Isrc/include -Iobj/include -Iinclude \
        -c "$SRC/ferrum/$name.c" -o "$obj" >>"$OUT/build.log" 2>&1 \
        || { echo "ferrum-musl: ferrum/$name.c failed" >&2; tail -30 "$OUT/build.log" >&2; exit 1; }
    ar r lib/libc.a "$obj"
done

# Install the header tree exactly as a musl install would: public headers
# from include/, generated alltypes.h/syscall.h from obj/include/, and the
# arch bits layered generic-first then x86_64 so an arch override wins.
rm -rf "$OUT/include"
mkdir -p "$OUT/include"
cp -a "$WORK"/include/. "$OUT/include/"
cp -a "$WORK"/obj/include/. "$OUT/include/"
mkdir -p "$OUT/include/bits"
cp -a "$WORK"/arch/generic/bits/. "$OUT/include/bits/"
cp -a "$WORK"/arch/x86_64/bits/. "$OUT/include/bits/"
# Templates are inputs to the generator, not installable headers.
rm -f "$OUT/include/bits/alltypes.h.in" "$OUT/include/bits/syscall.h.in"
rm -rf "$OUT/include/arch"

# musl's ldso/crt objects are not used by the native static contract; the SDK
# supplies its own crt0 that calls __libc_start_main.
cp lib/libc.a "$OUT/libc.a"
ranlib "$OUT/libc.a"

printf 'ferrum-musl: %s (%s bytes), headers in %s/include\n' \
    "$OUT/libc.a" "$(stat -c%s "$OUT/libc.a")" "$OUT"
