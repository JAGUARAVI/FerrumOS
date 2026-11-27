#!/usr/bin/env bash
# Build the vendored, no_std rustls transport for FerrumOS.
#
# Output (consumed by user/build.sh):
#   build/tls/libferrum_tls.rlib    rustls client transport
#   build/tls/libferrum_heap.rlib   brk-backed global allocator
#   build/tls/deps/*.rlib, *.so     all transitive Rust rlibs + proc macros
#
# The target is x86_64-unknown-linux-gnu because FerrumOS user binaries are
# freestanding static ELF64 with the SysV ABI.  Every crate here is no_std;
# getrandom 0.4 is compiled with its "custom" backend so its entry point is
# ferrum-tls' __getrandom_v03_custom (SYS_RANDOM), not libc.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")" && pwd)"
OUT="$ROOT/../../build/tls"
export PATH="$HOME/.cargo/bin:$PATH"
export CARGO_TARGET_DIR="$ROOT/target"
cd "$ROOT"

cargo build --locked --offline --release \
    -p ferrum-tls -p ferrum-heap \
    --target x86_64-unknown-linux-gnu

rm -rf "$OUT"
mkdir -p "$OUT/deps"
# `-L` follows a symlinked `target/`: GNU find does not descend into a start
# point that is itself a symlink, and this tree points every `target/` at
# /dev/shm to keep the nearly-full root filesystem out of the build.  Without
# -L only the `.so` files (copied by the rules below) land in deps and the
# browser fails to link `ferrum_tls`.
find -L "$CARGO_TARGET_DIR" -name '*.rlib' \
    -exec cp -n {} "$OUT/deps/" \;
find "$CARGO_TARGET_DIR" -path '*/build/*/out/*.so' \
    -exec cp -n {} "$OUT/deps/" \;
cp -n "$CARGO_TARGET_DIR/release/deps/"*.so "$OUT/deps/" 2>/dev/null || true
cp -n "$CARGO_TARGET_DIR/x86_64-unknown-linux-gnu/release/deps/"*.so "$OUT/deps/" 2>/dev/null || true
cp "$CARGO_TARGET_DIR/x86_64-unknown-linux-gnu/release/libferrum_tls.rlib" "$OUT/"
cp "$CARGO_TARGET_DIR/x86_64-unknown-linux-gnu/release/libferrum_heap.rlib" "$OUT/"

printf '      tls: %s bytes (rustls transport), %s rlibs staged\n' \
    "$(stat -c%s "$OUT/libferrum_tls.rlib")" "$(ls "$OUT/deps" | wc -l)"
