#!/usr/bin/env bash
# Build the bounded in-tree libpulse.so.0 / libpulse-simple.so.0 subset.
# These are Linux-ABI DSOs (glibc, no libpulse dependency) used by
# tests/pulse/ferrum_pulse_probe.c; the QEMU gate also runs the host's real
# libpulse.so.0 as the full-ABI compatibility oracle.
set -euo pipefail
cd "$(dirname "$0")/../.."
OUT=${1:-build/pulse-client}
mkdir -p "$OUT"
CFLAGS=(-O2 -fPIC -Wall -Wextra -Iuser/pulse-client -Wl,--hash-style=sysv)
gcc "${CFLAGS[@]}" -shared -Wl,-soname,libpulse.so.0 \
    -o "$OUT/libpulse.so.0" user/pulse-client/wire.c user/pulse-client/pulse.c -lc
gcc "${CFLAGS[@]}" -shared -Wl,-soname,libpulse-simple.so.0 \
    -o "$OUT/libpulse-simple.so.0" user/pulse-client/wire.c user/pulse-client/simple.c -lc
echo "pulse-client: $OUT/libpulse.so.0 $OUT/libpulse-simple.so.0"
