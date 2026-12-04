#!/bin/sh
# Full host-only FerrumFS2 test entry point (read-only core + write/COW/crash).
set -eu
here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
root=$(CDPATH= cd -- "$here/../.." && pwd)
cd "$root"
export PATH="${HOME}/.cargo/bin:${PATH}"

echo "== cargo test (ffs2 core) =="
cargo test --manifest-path ffs2/core/Cargo.toml

echo "== cargo test (crash device) =="
cargo test --manifest-path ffs2/crashdev/Cargo.toml

echo "== cargo test (writer: operations, ENOSPC, crash replay) =="
cargo test --manifest-path ffs2/writer/Cargo.toml

echo "== cargo build --release (host tools) =="
cargo build --release --manifest-path ffs2/Cargo.toml

echo "== host refcount-run index property test =="
mkdir -p build
rustc -O --edition 2021 tests/ffs2/ref_runs_test.rs -o build/ref_runs_test
./build/ref_runs_test

echo "== Python read-only probe + determinism + reader + fsck matrix =="
python3 tests/ffs2/test_ffs2.py

echo "== Python write/COW/ENOSPC/corruption/recovery suite =="
python3 tests/ffs2/test_write.py

echo "== Python bounded fsck --repair suite (dry-run, atomic replace, refusals) =="
python3 tests/ffs2/test_repair.py

echo "== Python quota tree + fallocate/punch suite =="
python3 tests/ffs2/test_quota.py

echo "== Host-only performance sanity (64 MiB + 10k files) =="
python3 tests/ffs2/perf.py
