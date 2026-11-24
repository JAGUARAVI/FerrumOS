#!/usr/bin/env bash
# Build the native dynamic-linking pieces.
#
#   build/diskbin? no: build/user/ld-ferrum.elf     static native loader
#   build/nativedyn/libferrumdemo.so                native shared library
#   build/nativedyn/statichello.elf                 static ET_EXEC baseline
#   build/nativedyn/piehello.elf                    static-PIE (kernel reloc)
#   build/nativedyn/dynhello.elf                    dynamic executable
#
# The loader goes to build/user so the normal initrd packer installs it at
# /bin/ld-ferrum.  The probes and the shared object live outside build/user on
# purpose: mkinitrd only accepts static ET_EXEC images, and tests inject these
# files into the FFS2 data image with hostfs.
set -euo pipefail

cd "$(dirname "$0")/../.."
ROOT="$PWD"
DIR="$ROOT/user/native_ld"
OUT="$ROOT/build/nativedyn"
USER_LD="$ROOT/user/user.ld"
VALIDATE="$ROOT/user/validate.sh"
RUSTC="${RUSTC:-rustc}"
TARGET="x86_64-unknown-linux-gnu"

mkdir -p "$OUT" "$ROOT/build/user"

fail=0
run_build() {
    local what="$1"; shift
    printf '  %-16s ' "$what"
    if "$@" 2>"$OUT/$what.log"; then
        echo "built"
        rm -f "$OUT/$what.log"
    else
        echo "BUILD FAILED"
        sed 's/^/    /' "$OUT/$what.log" >&2
        fail=1
    fi
}

static_common=(
    --edition 2021
    --target "$TARGET"
    -C opt-level=2
    -C panic=abort
    -C debuginfo=0
    -C strip=debuginfo
    -C codegen-units=1
    -C relocation-model=static
    -C code-model=large
    -C no-redzone=yes
    -C link-arg=-nostdlib
    -C link-arg=-no-pie
    -C link-arg=-Wl,--build-id=none
    -C link-arg=-Wl,-z,noexecstack
    -C link-arg=-Wl,--gc-sections
)

pie_common=(
    --edition 2021
    --target "$TARGET"
    -C opt-level=2
    -C panic=abort
    -C debuginfo=0
    -C strip=debuginfo
    -C codegen-units=1
    -C relocation-model=pic
    -C code-model=large
    -C no-redzone=yes
    -C link-arg=-nostdlib
    -C link-arg=-Wl,--build-id=none
    -C link-arg=-Wl,-z,noexecstack
    -C link-arg=-Wl,--gc-sections
    -C link-arg=-Wl,--hash-style=both
)

dso_common=(
    "${pie_common[@]}"
    -C link-arg=-Wl,-z,lazy
)

# 1. The loader is a normal static native program at the historical base.
run_build ld-ferrum "$RUSTC" "${static_common[@]}" \
    --crate-type bin \
    -C link-arg=-T"$USER_LD" \
    -o "$ROOT/build/user/ld-ferrum.elf" "$DIR/ld.rs"

# 2. Shared library: ET_DYN at 0, two page-aligned LOADs, SysV hash.
run_build libferrumdemo "$RUSTC" "${dso_common[@]}" \
    --crate-type cdylib \
    -C link-arg=-T"$DIR/lib.ld" \
    -C link-arg=-Wl,-soname,libferrumdemo.so \
    -o "$OUT/libferrumdemo.so" "$DIR/lib.rs"

# 3. Static ET_EXEC baseline (uses user/user.ld, including PT_TLS).
run_build statichello "$RUSTC" "${static_common[@]}" \
    --crate-type bin \
    -C link-arg=-T"$USER_LD" \
    -o "$OUT/statichello.elf" "$DIR/probe_static.rs"

# 4. Static-PIE: ET_DYN at 0, no interpreter, kernel relocates it.
run_build piehello "$RUSTC" "${pie_common[@]}" \
    --crate-type bin \
    -C link-arg=-pie \
    -C link-arg=-T"$DIR/pie_static.ld" \
    -o "$OUT/piehello.elf" "$DIR/probe_pie.rs"

# 5. Dynamic executable: ET_DYN at 0 with PT_INTERP and DT_NEEDED.
if [ -f "$OUT/libferrumdemo.so" ]; then
    run_build dynhello "$RUSTC" "${pie_common[@]}" \
        --crate-type bin \
        -C link-arg=-pie \
        -C link-arg=-T"$DIR/pie.ld" \
        -C link-arg=-Wl,--dynamic-linker=/bin/ld-ferrum \
        -C link-arg=-Wl,-z,lazy \
        -C link-arg=-Wl,--export-dynamic-symbol=dyn_probe_callback \
        -C link-arg=-L"$OUT" \
        -C link-arg=-l:libferrumdemo.so \
        -o "$OUT/dynhello.elf" "$DIR/probe_dyn.rs"
else
    echo "  dynhello         SKIPPED (no shared library)"
    fail=1
fi

# 6. Validate every artifact with its own policy.  A failed validation removes
#    the artifact so a stale binary can never be used by a test.
check() {
    local mode="$1" file="$2" cap="${3:-1048576}"
    printf '  %-16s ' "validate $(basename "$file")"
    if FERRUM_MAX_ELF_SIZE="$cap" "$VALIDATE" --mode "$mode" "$file"; then
        :
    else
        rm -f "$file"
        fail=1
    fi
}
[ -f "$ROOT/build/user/ld-ferrum.elf" ] && check static "$ROOT/build/user/ld-ferrum.elf"
[ -f "$OUT/libferrumdemo.so" ] && check dso "$OUT/libferrumdemo.so" 4194304
[ -f "$OUT/statichello.elf" ] && check static "$OUT/statichello.elf" 2097152
[ -f "$OUT/piehello.elf" ] && check pie "$OUT/piehello.elf" 2097152
[ -f "$OUT/dynhello.elf" ] && check interp "$OUT/dynhello.elf" 2097152

if [ "$fail" -ne 0 ]; then
    echo "native_ld build: FAILED" >&2
    exit 1
fi
echo "native_ld build: loader + shared library + 3 probes OK -> $OUT"
