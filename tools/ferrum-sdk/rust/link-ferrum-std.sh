#!/usr/bin/env bash
# Linker wrapper for Rust `std` programs built for the FerrumOS native ABI.
#
# rustc/cargo invoke this in place of the linker and pass raw lld arguments
# (the target's linker-flavor is gnu-lld).  The std rlibs are ordinary ar
# archives, so ld.lld can link them; what they lack is a startup object and a
# C library.  This wrapper adds the SDK's crt0 (the musl port's), musl libc.a
# and the compiler builtins, and drops the Linux-only pieces rustc passes for
# a `target_os = "linux", target_env = "musl"` target.
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
SDK="$(cd "$HERE/.." && pwd)"
ROOT="$(cd "$SDK/../.." && pwd)"
MUSL="$SDK/build/musl"
OUT="${FERRUM_RUST_STD_OUT:-$SDK/build/rust-std}"
CRT0="$OUT/crt0.o"
CC="${FERRUM_CC:-clang}"
TARGET="x86_64-unknown-none"

if [ ! -f "$MUSL/libc.a" ]; then
    echo "ferrum-rust-std: $MUSL/libc.a missing; run 'make sdk-musl'" >&2
    exit 1
fi
mkdir -p "$OUT"
if [ ! -f "$CRT0" ]; then
    "$CC" "--target=$TARGET" -c "$ROOT/third_party/musl/ferrum/crt0.S" -o "$CRT0"
fi

LDLLD="$("$CC" "--target=$TARGET" -print-prog-name=ld.lld)"
if [ ! -x "$LDLLD" ]; then
    LDLLD="$(command -v ld.lld || true)"
fi
if [ -z "$LDLLD" ] || [ ! -x "$LDLLD" ]; then
    echo "ferrum-rust-std: no ld.lld found" >&2
    exit 1
fi

# std's backtrace pulls _Unwind_* even with panic=abort.  The SDK's
# libunwind is built for this static image (bare-metal .eh_frame lookup).
UNWIND="$SDK/build/cxx/libunwind.a"
[ -f "$UNWIND" ] || UNWIND=""
CXXABI="$SDK/build/cxx/libc++abi.a"
[ -f "$CXXABI" ] || CXXABI=""
SUPPORT="$OUT/rust_std_support.o"
if [ ! -f "$SUPPORT" ]; then
    "$CC"++ "--target=$TARGET" -ffreestanding -fno-builtin -fno-stack-protector \
        -fno-pic -fno-pie -mno-red-zone -mcmodel=large -O2 -fno-exceptions -fno-rtti \
        -nostdinc++ -isystem "$SDK/build/cxx/include" -isystem "$ROOT/third_party/llvm/libcxx/include" -isystem "$SDK/build/musl/include" \
        -c "$HERE/rust_std_support.cpp" -o "$SUPPORT"
fi

RESDIR="$("$CC" "--target=$TARGET" -print-resource-dir)"
BUILTINS="$RESDIR/lib/linux/libclang_rt.builtins-x86_64.a"
[ -f "$BUILTINS" ] || BUILTINS="$RESDIR/lib/libclang_rt.builtins-x86_64.a"

args=()
skip=0
for a in "$@"; do
    if [ "$skip" = 1 ]; then skip=0; continue; fi
    case "$a" in
        -flavor) skip=1; continue ;;
        # Linux-only libraries: musl's libc.a already has all of them.
        -lgcc_s|-lunwind|-lc|-lutil|-lrt|-lpthread|-ldl|-lm|-lgcc)
            continue ;;
        -Wl,--as-needed|-Wl,-Bdynamic|-Wl,--no-as-needed)
            continue ;;
        *) args+=("$a") ;;
    esac
done

exec "$LDLLD" -m elf_x86_64 \
    -T "$SDK/lib/ferrum-tls.ld" --build-id=none -z noexecstack \
    "$CRT0" "${args[@]}" \
    --start-group "$MUSL/libc.a" "$UNWIND" "$CXXABI" "$SUPPORT" --end-group \
    "$BUILTINS"
