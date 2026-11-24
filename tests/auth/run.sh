#!/bin/sh
# Host-only tests for user/auth.  No QEMU, no kernel, no libc in the guest
# modules: this compiles the same core-only sources under a std test harness
# and exercises real fsync+rename on the host.
set -eu
here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
root=$(CDPATH= cd -- "$here/../.." && pwd)
cd "$root"
export PATH="${HOME}/.cargo/bin:${PATH}"
mkdir -p build
rustc --edition 2021 -O tests/auth/host_test.rs -o build/auth_host_test
exec ./build/auth_host_test
