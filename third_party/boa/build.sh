#!/usr/bin/env bash
# Build the vendored, no_std Boa engine for FerrumOS.
#
# Output (consumed by user/build.sh):
#   build/boa/libboa_engine.rlib   final engine rlib
#   build/boa/deps/*.rlib, *.so    all transitive Rust rlibs + proc macros
#   build/boa/std.rlib             path of the FerrumOS `std` shim rlib
#
# The target is x86_64-unknown-linux-gnu because FerrumOS user binaries are
# freestanding ELF64 (same ABI as Linux userland) linked with -nostdlib.  A
# crate literally named `std` shadows the sysroot std for every dependency,
# so Boa's original `std::` source keeps compiling unchanged.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")" && pwd)"
OUT="$ROOT/../../build/boa"
export PATH="$HOME/.cargo/bin:$PATH"
export CARGO_TARGET_DIR="$ROOT/target"
cd "$ROOT"

cargo build --locked --offline --release \
    -p boa_engine \
    --target x86_64-unknown-linux-gnu \
    --no-default-features

rm -rf "$OUT"
mkdir -p "$OUT/deps"
find "$CARGO_TARGET_DIR/x86_64-unknown-linux-gnu/release" -name '*.rlib' \
    -exec cp -n {} "$OUT/deps/" \;
find -L "$CARGO_TARGET_DIR" -path '*/build/*/out/*.so' \
    -exec cp -n {} "$OUT/deps/" \;
# Proc-macro crates are host dylibs, not target rlibs; rustc needs them on
# -L dependency when compiling the final freestanding JS runtime.
cp -n "$CARGO_TARGET_DIR/release/deps/"*.so "$OUT/deps/" 2>/dev/null || true
cp -n "$CARGO_TARGET_DIR/x86_64-unknown-linux-gnu/release/deps/"*.so "$OUT/deps/" 2>/dev/null || true
cp "$CARGO_TARGET_DIR/x86_64-unknown-linux-gnu/release/libboa_engine.rlib" "$OUT/"
ls "$OUT"/deps/libstd-*.rlib | head -1 > "$OUT/std.rlib"

printf '      boa: %s bytes (engine rlib), %s rlibs staged\n' \
    "$(stat -c%s "$OUT/libboa_engine.rlib")" "$(ls "$OUT/deps" | wc -l)"
