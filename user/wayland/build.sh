#!/usr/bin/env bash
# Build the FerrumOS minimal Wayland compositor core and its wire test client.
#
# Both binaries are Linux-ABI static ELFs, not native FerrumOS ABI: the native
# int 0x80 table has AF_INET only and no memfd/SCM_RIGHTS/DRM/evdev ioctls.
# The Linux ABI has all of them and is covered by make test-linux,
# make test-evdev and make test-drm.  No libwayland, libdrm, libinput, libxkb,
# GBM, EGL or GL is linked.  The compositor uses Rust std (static glibc).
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
if [ -s "$OUT/wl_shm_client.build.log" ]; then
    echo "wl_shm_client: built with warnings (full log: build/diskbin/wl_shm_client.build.log)"
fi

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
