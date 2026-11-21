#!/bin/sh
# Compile kernel/src/linux_abi/ for the real kernel target as a no_std library.
# This is a compile-only check; it does not link a kernel or touch FerrumOS's
# Cargo.toml (the module is intentionally not wired in yet).
set -eu

HERE=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
ROOT=$(CDPATH= cd -- "$HERE/.." && pwd)
export PATH="$HOME/.cargo/bin:$PATH"
ART="$HERE/artifacts"
mkdir -p "$ART"

echo "== rustc --target x86_64-unknown-none =="
rustc --edition 2021 --crate-type lib --target x86_64-unknown-none \
    -C panic=abort -C opt-level=2 \
    -o "$ART/liblinux_abi_check.rlib" \
    "$HERE/no_std_check.rs"

echo "no_std compile: OK ($ART/liblinux_abi_check.rlib)"
rustc --version
