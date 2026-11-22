#!/usr/bin/env bash
# Build the native FerrumOS desktop shell (freestanding, native ABI only).
#
# The toolkit reuses the native Wayland wire encoder, the native allocator and
# the native syscall backend from user/wayland/, but the shell is its own
# binary: no libc, no libwayland, no Linux ABI, no DRM/FB access.
set -euo pipefail

cd "$(dirname "$0")/../.."
ROOT="$PWD"
OUT="$ROOT/build/diskbin"
mkdir -p "$OUT"

RUSTC="${RUSTC:-rustc}"
if ! command -v "$RUSTC" >/dev/null 2>&1; then
    echo "error: rustc not found (set PATH=\$HOME/.cargo/bin:\$PATH)" >&2
    exit 1
fi

NATIVE_COMMON=(
    --edition 2021
    --crate-type bin
    --target x86_64-unknown-linux-gnu
    -C opt-level=2
    -C panic=abort
    -C debuginfo=0
    -C strip=debuginfo
    -C codegen-units=1
    -C relocation-model=static
    -C code-model=large
    -C no-redzone=yes
    -C force-frame-pointers=no
    -C link-arg=-T"$ROOT/user/user.ld"
    -C link-arg=-nostdlib
    -C link-arg=-no-pie
    -C link-arg=-Wl,--no-dynamic-linker
    -C link-arg=-Wl,--build-id=none
    -C link-arg=-Wl,-z,noexecstack
    -C link-arg=-Wl,--gc-sections
)

"$RUSTC" "${NATIVE_COMMON[@]}" \
    "$ROOT/user/desktop/main.rs" \
    -o "$OUT/ferrum-desktop" 2>"$OUT/ferrum-desktop.build.log"
if [ -s "$OUT/ferrum-desktop.build.log" ]; then
    echo "ferrum-desktop: built with warnings (full log: build/diskbin/ferrum-desktop.build.log)"
fi

"$ROOT/user/validate.sh" "$OUT/ferrum-desktop"
echo "ferrum-desktop: $(stat -c %s "$OUT/ferrum-desktop") bytes"
