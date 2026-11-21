#!/bin/sh
# Build and run the std host tests for kernel/src/linux_abi/.
# No QEMU, no VM: the "address space" is a Vec-backed mock.
set -eu

HERE=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
ROOT=$(CDPATH= cd -- "$HERE/.." && pwd)
export PATH="$HOME/.cargo/bin:$PATH"
ART="$HERE/artifacts"
mkdir -p "$ART"

echo "== rustc =="
rustc --version

echo "== build =="
rustc --edition 2021 --test "$HERE/hosttest.rs" -o "$ART/hosttest"

echo "== run =="
"$ART/hosttest" --nocapture | tee "$ART/hosttest.log"
