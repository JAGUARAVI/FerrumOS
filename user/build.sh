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
# The shipping browser is the Boa-linked build in user/browser/main.rs.  It is
# not a user/programs/*.rs crate because the vendored Boa `std` shim owns the
# panic handler and global allocator.  The PMM keeps its metadata outside the
# kernel image/64 MiB window, so the full image fits in the embedded initrd.
programs+=("browser")
# The webview is an app component on /disk/bin, not part of the embedded
# initrd: it links the same Boa/TLS engine as the browser and would push the
# initrd past its 16 MiB raw cap if packed twice.
programs+=("webview")

status=0
for name in "${programs[@]}"; do
    src="$PROG_DIR/$name.rs"
    if [ "$name" = "browser" ]; then
        src="$ROOT/user/browser/main.rs"
    elif [ "$name" = "webview" ]; then
        src="$ROOT/user/webview/main.rs"
    fi
    elf="$OUT/$name.elf"
    if [ "$name" = "webview" ]; then
        # App components are staged on FFS2, not in the embedded initrd.
        elf="$ROOT/build/diskbin/webview"
    fi
    extra=()
    if [ "$name" = "browser" ] || [ "$name" = "webview" ]; then
        # HTTPS links the vendored no_std rustls transport and its pure-Rust
        # RustCrypto provider.  build/tls is staged by third_party/tls/build.sh
        # (the Makefile builds it before the userland).  Page JavaScript links
        # the vendored no_std Boa engine; its `std` shim owns the
        # panic/global-allocator lang items and forwards allocation to
        # user/js/heap.rs, so ferrum_heap is not linked here.
        tls="$ROOT/build/tls"
        if [ ! -f "$tls/libferrum_tls.rlib" ] || [ ! -f "$tls/libferrum_heap.rlib" ]; then
            echo "BUILD FAILED: build/tls missing (run third_party/tls/build.sh)" >&2
            status=1
            continue
        fi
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
        if [ "$name" = "webview" ]; then
            extra+=(--cfg ferrum_webview)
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
            --cfg ferrum_std_program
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

    if [ "$name" = "js" ]; then
        validate_env=(FERRUM_MAX_ELF_SIZE=$((12 * 1024 * 1024)))
    elif [ "$name" = "browser" ] || [ "$name" = "webview" ]; then
        # The Boa-linked programs are ~5.7 MiB; keep the native-image guard.
        validate_env=(FERRUM_MAX_ELF_SIZE=$((6 * 1024 * 1024)))
    else
        validate_env=()
    fi
    if ! env "${validate_env[@]}" "$ROOT/user/validate.sh" "$elf"; then
        # A validation failure must name its iteration: the P0 stack branch
        # once ended with a bare "user build: FAILED" after concurrent builds
        # removed an ELF between `rustc` and `validate.sh`, and the missing
        # program was not identifiable from the log.
        echo "  VALIDATION FAILED: $name ($elf)" >&2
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
