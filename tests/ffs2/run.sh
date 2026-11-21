#!/bin/sh
# Full host-only FerrumFS2 test entry point.
set -eu
here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
root=$(CDPATH= cd -- "$here/../.." && pwd)
cd "$root"
export PATH="${HOME}/.cargo/bin:${PATH}"

echo "== cargo test (ffs2 core) =="
cargo test --manifest-path ffs2/core/Cargo.toml

echo "== cargo build --release (host tools) =="
cargo build --release --manifest-path ffs2/Cargo.toml

echo "== Python independent probe + determinism + reader + fsck matrix =="
python3 tests/ffs2/test_ffs2.py
