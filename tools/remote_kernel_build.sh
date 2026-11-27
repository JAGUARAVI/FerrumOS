#!/usr/bin/env bash
# Build the FerrumOS kernel on a remote host and copy build/kernel.bin back.
#
# The local machine has no KVM and is often loaded; a 16-core KVM host builds
# an incremental kernel in well under a minute once its target directory is
# warm.  The remote tree is a plain source copy (not a git checkout) under
# $FERRUM_KERNEL_WORK; only kernel sources and the two include_bytes inputs
# are synced, so the remote target/ cache survives between builds.
#
#   tools/remote_kernel_build.sh            # default jaguar host
#   FERRUM_KERNEL_HOST=user@host tools/remote_kernel_build.sh
#
# After it returns, `make image` sees build/kernel.bin newer than the kernel
# sources and only rebuilds the loaders/images.
set -euo pipefail

HOST="${FERRUM_KERNEL_HOST:-jaguar@100.116.115.73}"
WORK="${FERRUM_KERNEL_WORK:-/tmp/ferrum-jaguar}"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"

if [ ! -f "$ROOT/build/initrd.img" ]; then
    echo "remote-kernel: build/initrd.img is missing; run make first" >&2
    exit 1
fi

echo "remote-kernel: syncing sources to $HOST:$WORK"
rsync -az \
    "$ROOT/kernel/src" "$ROOT/kernel/Cargo.toml" "$ROOT/kernel/Cargo.lock" \
    "$ROOT/kernel/linker.ld" "$ROOT/kernel/.cargo" "$ROOT/kernel/ffs2_core" \
    "$HOST:$WORK/kernel/"
rsync -az --sparse "$ROOT/build/initrd.img" "$HOST:$WORK/build/"
rsync -az --sparse "$ROOT/compat/artifacts/linux-hello" \
    "$HOST:$WORK/compat/artifacts/"

echo "remote-kernel: building on $HOST"
ssh -o BatchMode=yes "$HOST" \
    "cd '$WORK/kernel' && cargo build --release && objcopy -O binary target/x86_64-unknown-none/release/ferrum-kernel '$WORK/build/kernel.bin'"

echo "remote-kernel: fetching build/kernel.bin"
rsync -az --sparse "$HOST:$WORK/build/kernel.bin" "$ROOT/build/kernel.bin"
printf 'remote-kernel: %s bytes\n' "$(stat -c%s "$ROOT/build/kernel.bin")"
