#!/usr/bin/env bash
# Build the FerrumOS minimal Wayland compositor core and its test clients.
#
# Two compositor binaries are produced from the same protocol/compositor/shm
# modules:
#   * build/diskbin/wayland        static Linux-ABI ELF (std/glibc), used by
#                                  make test-wayland and make test-libwayland;
#   * build/diskbin/wayland-native freestanding native-ABI ELF (no_std+alloc,
#                                  only int 0x80/native syscall), used by
#                                  make test-wayland-native.
# The Linux-ABI C wire client and a native Rust wire client are built too.
# No libwayland, libdrm, libinput, libxkb, GBM, EGL or GL is linked.
set -euo pipefail

cd "$(dirname "$0")/../.."
ROOT="$PWD"
OUT="$ROOT/build/diskbin"
mkdir -p "$OUT"

# Remove previous outputs first.  A killed/parallel run can leave a binary or
# a hardlinked inode behind; rustc then fails to replace it and exits non-zero
# with no diagnostic, which `set -e` turns into a silent build failure.
rm -f "$OUT/wayland" "$OUT/wayland-native" "$OUT/wl_shm_client" \
      "$OUT/wlclient-native" "$OUT/wayland.build.log" \
      "$OUT/wayland-native.build.log" "$OUT/wl_shm_client.build.log" \
      "$OUT/wlclient-native.build.log"

RUSTC="${RUSTC:-rustc}"
if ! command -v "$RUSTC" >/dev/null 2>&1; then
    echo "error: rustc not found (set PATH=\$HOME/.cargo/bin:\$PATH)" >&2
    exit 1
fi
if ! command -v gcc >/dev/null 2>&1; then
    echo "error: gcc not found (the wire client is static glibc C)" >&2
    exit 1
fi

# Link above 4 MiB: FerrumOS Linux tasks only map user images in
# [0x400000, 0x1000000), and the static Rust binary must not land at its
# default 0x200000 ET_EXEC base.
"$RUSTC" \
    --edition 2021 \
    -O \
    -C target-feature=+crt-static \
    -C relocation-model=static \
    -C linker=cc \
    -C link-arg=-fuse-ld=bfd \
    -C link-arg=-no-pie \
    -C link-arg=-Wl,-Ttext-segment=0x400000 \
    -C link-arg=-Wl,--build-id=none \
    -C strip=symbols \
    "$ROOT/user/wayland/main.rs" \
    -o "$OUT/wayland" 2>"$OUT/wayland.build.log"
# Rust emits useful warnings (unused protocol helpers) and a glibc static
# getaddrinfo note.  Surface them without failing the build.
if [ -s "$OUT/wayland.build.log" ]; then
    echo "wayland: built with warnings (full log: build/diskbin/wayland.build.log)"
fi

gcc -static -O2 -no-pie -Wall -Wextra \
    "$ROOT/tests/wayland/wl_shm_client.c" \
    -o "$OUT/wl_shm_client" 2>"$OUT/wl_shm_client.build.log"

# Native ABI binaries: no std, no libc, static ET_EXEC at the uid (1 TiB + 4 MiB)
# user base, linked with user/user.ld.  Same flags as user/build.sh.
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

"$RUSTC" "${NATIVE_COMMON[@]}" \
    "$ROOT/user/wayland/native_main.rs" \
    -o "$OUT/wayland-native" 2>"$OUT/wayland-native.build.log"
if [ -s "$OUT/wayland-native.build.log" ]; then
    echo "wayland-native: built with warnings (full log: build/diskbin/wayland-native.build.log)"
fi
"$RUSTC" "${NATIVE_COMMON[@]}" \
    "$ROOT/user/wayland/native_client.rs" \
    -o "$OUT/wlclient-native" 2>"$OUT/wlclient-native.build.log"
if [ -s "$OUT/wlclient-native.build.log" ]; then
    echo "wlclient-native: built with warnings (full log: build/diskbin/wlclient-native.build.log)"
fi
if [ -s "$OUT/wl_shm_client.build.log" ]; then
    echo "wl_shm_client: built with warnings (full log: build/diskbin/wl_shm_client.build.log)"
fi

"$ROOT/user/validate.sh" "$OUT/wayland-native"
"$ROOT/user/validate.sh" "$OUT/wlclient-native"

python3 - "$OUT/wayland" "$OUT/wl_shm_client" <<'PY'
import subprocess, sys
for path in sys.argv[1:]:
    out = subprocess.check_output(["readelf", "-lW", path], text=True)
    if "INTERP" in out:
        raise SystemExit(f"{path}: unexpected PT_INTERP (must be static)")
    loads = []
    for line in out.splitlines():
        parts = line.split()
        if parts and parts[0] == "LOAD":
            loads.append((int(parts[2], 16), int(parts[5], 16)))
    if not loads:
        raise SystemExit(f"{path}: no PT_LOAD")
    lo = min(v for v, _ in loads)
    hi = max(v + sz for v, sz in loads)
    if lo < 0x400000 or hi > 0x1000000:
        raise SystemExit(f"{path}: LOAD range {lo:#x}..{hi:#x} outside 4..16 MiB")
    print(f"validate {path}: static ET_EXEC LOAD {lo:#x}..{hi:#x} OK")
PY
