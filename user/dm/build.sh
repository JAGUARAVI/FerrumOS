#!/usr/bin/env bash
# Build the FerrumOS display manager pieces:
#
#   build/diskbin/greeter         static native Wayland greeter client
#   build/diskbin/ferrum-session  static native session launcher
#   build/diskbin/dm              dynamic native PAM/logind display manager
#
# The greeter and session launcher are static ET_EXEC at the native user base;
# dm is ET_DYN + PT_INTERP=/bin/ld-ferrum because it links libpam.so.0.  The
# compositor and desktop are built by their own scripts.
set -euo pipefail

cd "$(dirname "$0")/../.."
ROOT="$PWD"
OUT="$ROOT/build/diskbin"
PAM="$ROOT/build/pam"
VALIDATE="$ROOT/user/validate.sh"
RUSTC="${RUSTC:-rustc}"
TARGET="x86_64-unknown-linux-gnu"
mkdir -p "$OUT"

STATIC=(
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
    -C link-arg=-T"$ROOT/user/user.ld"
    -C link-arg=-nostdlib
    -C link-arg=-no-pie
    -C link-arg=-Wl,--no-dynamic-linker
    -C link-arg=-Wl,--build-id=none
    -C link-arg=-Wl,-z,noexecstack
    -C link-arg=-Wl,--gc-sections
)

echo "  dm: greeter"
"$RUSTC" "${STATIC[@]}" "$ROOT/user/dm/greeter.rs" -o "$OUT/greeter" \
    2>"$OUT/greeter.build.log"
[ -s "$OUT/greeter.build.log" ] && echo "    (warnings: $OUT/greeter.build.log)"
FERRUM_MAX_ELF_SIZE=$((2 * 1024 * 1024)) "$VALIDATE" "$OUT/greeter"

echo "  dm: ferrum-session"
"$RUSTC" "${STATIC[@]}" "$ROOT/user/dm/session.rs" -o "$OUT/ferrum-session" \
    2>"$OUT/ferrum-session.build.log"
[ -s "$OUT/ferrum-session.build.log" ] && echo "    (warnings: $OUT/ferrum-session.build.log)"
FERRUM_MAX_ELF_SIZE=$((2 * 1024 * 1024)) "$VALIDATE" "$OUT/ferrum-session"

echo "  dm: dm-auth (dynamic libpam session worker)"
"$RUSTC" \
    --edition 2021 \
    --crate-type bin \
    --target "$TARGET" \
    -C opt-level=2 \
    -C panic=abort \
    -C debuginfo=0 \
    -C strip=debuginfo \
    -C codegen-units=1 \
    -C relocation-model=pic \
    -C code-model=large \
    -C no-redzone=yes \
    -C link-arg=-nostdlib \
    -C link-arg=-Wl,--build-id=none \
    -C link-arg=-Wl,-z,noexecstack \
    -C link-arg=-Wl,--gc-sections \
    -C link-arg=-Wl,--hash-style=both \
    -C link-arg=-Wl,-z,lazy \
    -C link-arg=-pie \
    -C link-arg=-T"$ROOT/user/native_ld/pie.ld" \
    -C link-arg=-Wl,--dynamic-linker=/bin/ld-ferrum \
    -C link-arg=-L"$PAM" \
    -C link-arg=-l:libpam.so.0 \
    -C link-arg=-Wl,--allow-shlib-undefined \
    -C link-arg=-Wl,-rpath-link,"$PAM" \
    "$ROOT/user/dm/auth.rs" -o "$OUT/dm-auth" 2>"$OUT/dm-auth.build.log"
[ -s "$OUT/dm-auth.build.log" ] && echo "    (warnings: $OUT/dm-auth.build.log)"
FERRUM_MAX_ELF_SIZE=$((2 * 1024 * 1024)) "$VALIDATE" --mode interp "$OUT/dm-auth"
readelf -dW "$OUT/dm-auth" | grep -q 'NEEDED.*libpam.so.0'

echo "  dm: dm (static manager)"
"$RUSTC" "${STATIC[@]}" "$ROOT/user/dm/dm.rs" -o "$OUT/dm" \
    2>"$OUT/dm.build.log"
[ -s "$OUT/dm.build.log" ] && echo "    (warnings: $OUT/dm.build.log)"
FERRUM_MAX_ELF_SIZE=$((2 * 1024 * 1024)) "$VALIDATE" "$OUT/dm"

echo "  sddm: sddm (static SDDM-compatible manager)"
"$RUSTC" "${STATIC[@]}" "$ROOT/user/dm/sddm.rs" -o "$OUT/sddm" \
    2>"$OUT/sddm.build.log"
[ -s "$OUT/sddm.build.log" ] && echo "    (warnings: $OUT/sddm.build.log)"
FERRUM_MAX_ELF_SIZE=$((2 * 1024 * 1024)) "$VALIDATE" "$OUT/sddm"

echo "  sddm: sddm-greeter (Breeze-shaped theme client)"
"$RUSTC" "${STATIC[@]}" "$ROOT/user/dm/sddm_greeter.rs" -o "$OUT/sddm-greeter" \
    2>"$OUT/sddm-greeter.build.log"
[ -s "$OUT/sddm-greeter.build.log" ] && echo "    (warnings: $OUT/sddm-greeter.build.log)"
FERRUM_MAX_ELF_SIZE=$((2 * 1024 * 1024)) "$VALIDATE" "$OUT/sddm-greeter"

echo "  gdm: gdm (static GDM-shaped manager)"
"$RUSTC" "${STATIC[@]}" "$ROOT/user/dm/gdm.rs" -o "$OUT/gdm" \
    2>"$OUT/gdm.build.log"
[ -s "$OUT/gdm.build.log" ] && echo "    (warnings: $OUT/gdm.build.log)"
FERRUM_MAX_ELF_SIZE=$((2 * 1024 * 1024)) "$VALIDATE" "$OUT/gdm"

echo "  gdm: gdm-greeter (GDM-shaped theme client)"
"$RUSTC" "${STATIC[@]}" "$ROOT/user/dm/gdm_greeter.rs" -o "$OUT/gdm-greeter" \
    2>"$OUT/gdm-greeter.build.log"
[ -s "$OUT/gdm-greeter.build.log" ] && echo "    (warnings: $OUT/gdm-greeter.build.log)"
FERRUM_MAX_ELF_SIZE=$((2 * 1024 * 1024)) "$VALIDATE" "$OUT/gdm-greeter"

echo "dm: greeter + ferrum-session + dm-auth + dm + sddm + sddm-greeter + gdm + gdm-greeter OK -> $OUT"
