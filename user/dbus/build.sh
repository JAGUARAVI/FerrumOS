#!/usr/bin/env bash
# Build the FerrumOS native D-Bus M1 broker, CLI, demo service and selftest.
#
# Freestanding native ABI only: no std, no libc, no Linux ABI.  Outputs land in
# build/diskbin/ and are injected into FerrumFS by tests/dbus/dbus_test.py.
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

build() {
    local name="$1"
    local src="$2"
    printf '  %-12s ' "$name"
    if ! "$RUSTC" "${NATIVE_COMMON[@]}" "$src" -o "$OUT/$name" \
            2>"$OUT/$name.build.log"; then
        echo "BUILD FAILED"
        sed 's/^/    /' "$OUT/$name.build.log" >&2
        exit 1
    fi
    if [ -s "$OUT/$name.build.log" ]; then
        echo "built (with warnings)"
        sed 's/^/    /' "$OUT/$name.build.log" >&2
    else
        echo "built"
        rm -f "$OUT/$name.build.log"
    fi
    "$ROOT/user/validate.sh" "$OUT/$name"
}

build dbusd "$ROOT/user/dbus/dbusd.rs"
build dbus "$ROOT/user/dbus/dbus.rs"
build dbus-demo "$ROOT/user/dbus/dbus-demo.rs"
if [ -f "$ROOT/user/dbus/dbus-test-service.rs" ]; then
    build dbus-test-service "$ROOT/user/dbus/dbus-test-service.rs"
fi
if [ -f "$ROOT/user/dbus/dbus-selftest.rs" ]; then
    build dbus-selftest "$ROOT/user/dbus/dbus-selftest.rs"
fi
