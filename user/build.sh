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

mkdir -p "$OUT" "$ROOT/build/diskbin"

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
# The embedded-browser build stays compact for the initrd; the Boa build is
# staged on FerrumFS because the combined image would push the kernel past
# the PMM metadata window at 32 MiB.
programs+=("browser-boa")

status=0
for name in "${programs[@]}"; do
    src="$PROG_DIR/$name.rs"
    if [ "$name" = "browser-boa" ]; then
        # Boa-linked browser variant: same engine as /bin/browser, staged on
        # FerrumFS as /disk/bin/browser-boa.
        src="$ROOT/user/browser/main.rs"
    fi
    elf="$OUT/$name.elf"
    if [ "$name" = "browser-boa" ]; then
        elf="$ROOT/build/diskbin/browser-boa"
    fi
    extra=()
    if [ "$name" = "browser" ] || [ "$name" = "browser-boa" ]; then
        # HTTPS links the vendored no_std rustls transport and its pure-Rust
        # RustCrypto provider.  build/tls is staged by third_party/tls/build.sh
        # (the Makefile builds it before the userland).
        tls="$ROOT/build/tls"
        if [ ! -f "$tls/libferrum_tls.rlib" ] || [ ! -f "$tls/libferrum_heap.rlib" ]; then
            echo "BUILD FAILED: build/tls missing (run third_party/tls/build.sh)" >&2
            status=1
            continue
        fi
        if [ "$name" = "browser-boa" ]; then
            # Page JavaScript links the vendored no_std Boa engine.  The
            # engine's `std` shim owns panic/global-allocator lang items and
            # forwards allocation to user/js/heap.rs, so ferrum_heap is not
            # linked here.
            boa="$ROOT/build/boa"
            std_rlib="$(ls "$boa"/deps/libstd-*.rlib 2>/dev/null | head -1)"
            if [ ! -f "$boa/libboa_engine.rlib" ] || [ -z "$std_rlib" ]; then
                echo "BUILD FAILED: build/boa missing (run third_party/boa/build.sh)" >&2
                status=1
                continue
            fi
            extra=(
                --cfg ferrum_https
                --cfg ferrum_boa_host
                --extern boa_engine="$boa/libboa_engine.rlib"
                --extern std="$std_rlib"
                --extern ferrum_tls="$tls/libferrum_tls.rlib"
                -L dependency="$boa/deps"
                -L dependency="$tls/deps"
                -C opt-level=z
                -C strip=symbols
            )
        else
            # Compact initrd browser: own ES5-subset interpreter, rustls.
            extra=(
                --cfg ferrum_https
                --extern ferrum_tls="$tls/libferrum_tls.rlib"
                --extern ferrum_heap="$tls/libferrum_heap.rlib"
                -L dependency="$tls/deps"
            )
        fi
    fi
    if [ "$name" = "js" ]; then
        # The JS runtime is too large for the embedded initrd, so it lives on
        # FerrumFS at /disk/bin/js.  It links the vendored no_std Boa engine.
        boa="$ROOT/build/boa"
        if [ ! -f "$boa/libboa_engine.rlib" ] || [ ! -f "$boa/std.rlib" ]; then
            echo "BUILD FAILED: build/boa missing (run third_party/boa/build.sh)" >&2
            status=1
            continue
        fi
        mkdir -p "$ROOT/build/diskbin"
        elf="$ROOT/build/diskbin/js"
        extra=(
            --extern boa_engine="$boa/libboa_engine.rlib"
            --extern std="$(cat "$boa/std.rlib")"
            -L dependency="$boa/deps"
            -C opt-level=z
            -C panic=abort
            -C strip=symbols
        )
    fi
    printf '  %-8s ' "$name"
    if ! "$RUSTC" "${COMMON[@]}" "${extra[@]}" -o "$elf" "$src" 2>"$OUT/$name.build.log"; then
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

    if [ "$name" = "js" ] || [ "$name" = "browser-boa" ]; then
        validate_env=(FERRUM_MAX_ELF_SIZE=$((12 * 1024 * 1024)))
    elif [ "$name" = "browser" ]; then
        validate_env=(FERRUM_MAX_ELF_SIZE=$((6 * 1024 * 1024)))
    else
        validate_env=()
    fi
    if ! env "${validate_env[@]}" "$ROOT/user/validate.sh" "$elf"; then
        # Never leave an unvalidated binary where mkinitrd would pack it.
        rm -f "$elf"
        status=1
    fi
done

if [ "$status" -ne 0 ]; then
    echo "user build: FAILED" >&2
    exit 1
fi

# Native dynamic-linking artifacts: /bin/ld-ferrum (static loader) plus the
# shared library and the three dynamic/static-PIE probe images.  The loader is
# installed in the initrd like any other program; the DSO and probes are
# injected into FFS2 by tests/nativeabi/nativedyn_test.py.
if ! "$ROOT/user/native_ld/build.sh"; then
    echo "user build: FAILED (native_ld)" >&2
    exit 1
fi

echo "user build: ${#programs[@]} programs OK -> $OUT"
