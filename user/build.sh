#!/usr/bin/env bash
# Build all FerrumOS user programs -> build/user/<name>.elf
#
# Freestanding Rust: no std, no libc, no dynamic linker, no rustup.  Every
# artifact is validated before the script reports success.
set -euo pipefail

cd "$(dirname "$0")/.."
ROOT="$PWD"
OUT="$ROOT/build/user"
PROG_DIR="$ROOT/user/programs"
LD="$ROOT/user/user.ld"
TARGET="x86_64-unknown-linux-gnu"
RUSTC="${RUSTC:-rustc}"

mkdir -p "$OUT"

if [ ! -f "$LD" ]; then
    echo "error: missing linker script $LD" >&2
    exit 1
fi

# Keep artifacts byte-reproducible: no build id, no path-dependent metadata.
COMMON=(
    --edition 2021
    --crate-type bin
    --target "$TARGET"
    -C opt-level=2
    -C panic=abort
    -C debuginfo=0
    -C strip=debuginfo
    -C codegen-units=1
    -C relocation-model=static
    -C code-model=large
    -C no-redzone=yes
    -C force-frame-pointers=no
    -C link-arg=-T"$LD"
    -C link-arg=-nostdlib
    -C link-arg=-no-pie
    -C link-arg=-Wl,--no-dynamic-linker
    -C link-arg=-Wl,--build-id=none
    -C link-arg=-Wl,-z,noexecstack
    -C link-arg=-Wl,--gc-sections
)

programs=()
for src in "$PROG_DIR"/*.rs; do
    [ -e "$src" ] || continue
    programs+=("$(basename "$src" .rs)")
done

if [ "${#programs[@]}" -eq 0 ]; then
    echo "error: no programs in $PROG_DIR" >&2
    exit 1
fi

# Stable ordering so the build (and thus the initrd) is reproducible.
mapfile -t programs < <(printf '%s\n' "${programs[@]}" | LC_ALL=C sort)

status=0
for name in "${programs[@]}"; do
    src="$PROG_DIR/$name.rs"
    elf="$OUT/$name.elf"
    printf '  %-8s ' "$name"
    if ! "$RUSTC" "${COMMON[@]}" -o "$elf" "$src" 2>"$OUT/$name.build.log"; then
        echo "BUILD FAILED"
        sed 's/^/    /' "$OUT/$name.build.log" >&2
        status=1
        continue
    fi

    # Non-fatal rustc warnings are still worth surfacing once.
    if [ -s "$OUT/$name.build.log" ]; then
        echo "built (with warnings)"
        sed 's/^/    /' "$OUT/$name.build.log" >&2
    else
        echo "built"
    fi
    rm -f "$OUT/$name.build.log"

    if ! "$ROOT/user/validate.sh" "$elf"; then
        # Never leave an unvalidated binary where mkinitrd would pack it.
        rm -f "$elf"
        status=1
    fi
done

if [ "$status" -ne 0 ]; then
    echo "user build: FAILED" >&2
    exit 1
fi

echo "user build: ${#programs[@]} programs OK -> $OUT"
