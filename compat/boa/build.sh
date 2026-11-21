#!/bin/sh
# Build the static, non-PIE Boa runtime used by tests/javascript/boa_test.py.
#
# FerrumOS maps static Linux images in its 4..16 MiB low window, so the link
# base must be 0x400000.  FerrumFS (this tree) caps a file at 4,243,456 bytes,
# which needs the size-oriented std build and panic=immediate-abort.
set -eu
cd "$(dirname "$0")"

export PATH="${HOME}/.cargo/bin:/usr/sbin:${PATH}"

target=x86_64-unknown-linux-gnu
out="target/${target}/release/boa-js"
limit=4243456

if ! rustc --print sysroot >/dev/null 2>&1; then
    echo "build.sh: rustc not found (put ~/.cargo/bin on PATH)" >&2
    exit 1
fi
sysroot=$(rustc --print sysroot)
if [ ! -f "${sysroot}/lib/rustlib/src/rust/library/std/src/lib.rs" ]; then
    echo "build.sh: rust-src is missing; run: rustup component add rust-src" >&2
    exit 1
fi

# RUSTC_BOOTSTRAP is deliberate: panic-immediate-abort and build-std are still
# unstable in Cargo 1.100.  This only affects this Cargo project.
RUSTC_BOOTSTRAP=1 cargo -Zunstable-options build --release \
    --target "${target}" \
    -Z build-std=std,panic_abort

size=$(stat -c '%s' "${out}")
echo "boa-js: ${size} bytes"
file "${out}"
if [ "${size}" -gt "${limit}" ]; then
    echo "build.sh: ${size} bytes exceeds the FerrumFS limit ${limit}" >&2
    exit 1
fi
"${out}" -e '1+2'
