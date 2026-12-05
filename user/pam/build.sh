#!/usr/bin/env bash
# Build the native libpam-compatible stack:
#
#   build/pam/libpam.so.0          client-facing PAM API
#   build/pam/libpam_unix.so       shadow/Argon2id module
#   build/pam/libpam_permit.so     unconditional success
#   build/pam/libpam_deny.so       unconditional failure
#   build/pam/libpam_limits.so     limits.conf parser -> PAM environment
#   build/pam/libpam_env.so        /etc/environment + pam_env.conf
#   build/pam/libpam_nologin.so    /etc/nologin policy
#   build/pam/libpam_systemd.so    logind + kernel session registration
#   build/pam/libpam_loginuid.so   immutable kernel login identity
#   build/pam/libpam_securetty.so  root TTY policy
#   build/pam/libpam_motd.so       message-of-the-day
#   build/pam/libpam_mail.so       mail spool + MAIL environment
#   build/pam/libpam_umask.so      real kernel umask
#   build/pam/libpam_faillock.so   bounded failure lockout
#   build/pam/libpam_pwquality.so  password quality checks
#   build/pam/libpam_keyinit.so    honest no-keyring session marker
#   build/pam/libpam_gnome_keyring.so  honest no-secret-service marker
#   build/pam/libpam_access.so     access.conf policy
#   build/pam/libpam_time.so       time.conf policy
#   build/pam/libpam_group.so      group.conf supplementary groups
#   build/pam/libpam_faildelay.so  real failed-auth delay
#   build/pam/libpam_mkhomedir.so  create the account home directory
#   build/pam/pamtest              real dynamically linked C PAM client
#   build/pam/pam-auth             PAM worker for the static login/su/passwd
#
# No dlopen: modules are separate ET_DYN objects linked as DT_NEEDED
# dependencies of libpam and selected through /etc/pam.d.  The native loader
# (/bin/ld-ferrum) maps all of them at spawn time.
set -euo pipefail

cd "$(dirname "$0")/../.."
ROOT="$PWD"
OUT="$ROOT/build/pam"
LD="$ROOT/user/native_ld/lib.ld"
VALIDATE="$ROOT/user/validate.sh"
RUSTC="${RUSTC:-rustc}"
TARGET="x86_64-unknown-linux-gnu"

mkdir -p "$OUT"

COMMON=(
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
    -C link-arg=-Wl,-z,lazy
    -C link-arg=-T"$LD"
)

build_dso() {
    local name="$1" src="$2"
    echo "  pam: $name"
    "$RUSTC" "${COMMON[@]}" --crate-type cdylib \
        -C link-arg=-Wl,-soname,"$name" \
        -o "$OUT/$name" "$src" 2>"$OUT/$name.build.log"
    if [ -s "$OUT/$name.build.log" ]; then
        echo "    (warnings: $OUT/$name.build.log)"
    fi
    FERRUM_MAX_ELF_SIZE=$((2 * 1024 * 1024)) "$VALIDATE" --mode dso "$OUT/$name"
}

build_dso libpam_unix.so "$ROOT/user/pam/modules/unix.rs"
build_dso libpam_permit.so "$ROOT/user/pam/modules/permit.rs"
build_dso libpam_deny.so "$ROOT/user/pam/modules/deny.rs"
build_dso libpam_limits.so "$ROOT/user/pam/modules/limits.rs"
build_dso libpam_env.so "$ROOT/user/pam/modules/env.rs"
build_dso libpam_nologin.so "$ROOT/user/pam/modules/nologin.rs"
build_dso libpam_systemd.so "$ROOT/user/pam/modules/systemd.rs"
build_dso libpam_loginuid.so "$ROOT/user/pam/modules/loginuid.rs"
build_dso libpam_securetty.so "$ROOT/user/pam/modules/securetty.rs"
build_dso libpam_motd.so "$ROOT/user/pam/modules/motd.rs"
build_dso libpam_mail.so "$ROOT/user/pam/modules/mail.rs"
build_dso libpam_umask.so "$ROOT/user/pam/modules/umask.rs"
build_dso libpam_faillock.so "$ROOT/user/pam/modules/faillock.rs"
build_dso libpam_pwquality.so "$ROOT/user/pam/modules/pwquality.rs"
build_dso libpam_keyinit.so "$ROOT/user/pam/modules/keyinit.rs"
build_dso libpam_gnome_keyring.so "$ROOT/user/pam/modules/gnome_keyring.rs"
build_dso libpam_access.so "$ROOT/user/pam/modules/access.rs"
build_dso libpam_time.so "$ROOT/user/pam/modules/time.rs"
build_dso libpam_group.so "$ROOT/user/pam/modules/group.rs"
build_dso libpam_faildelay.so "$ROOT/user/pam/modules/faildelay.rs"
build_dso libpam_mkhomedir.so "$ROOT/user/pam/modules/mkhomedir.rs"

# libpam itself: references every descriptor, so the linker records the six
# module DSOs as DT_NEEDED.  The native loader recursively loads them.
MODULE_DEPS=(
    -C link-arg=-L"$OUT"
    -C link-arg=-l:libpam_unix.so
    -C link-arg=-l:libpam_permit.so
    -C link-arg=-l:libpam_deny.so
    -C link-arg=-l:libpam_limits.so
    -C link-arg=-l:libpam_env.so
    -C link-arg=-l:libpam_nologin.so
    -C link-arg=-l:libpam_systemd.so
    -C link-arg=-l:libpam_loginuid.so
    -C link-arg=-l:libpam_securetty.so
    -C link-arg=-l:libpam_motd.so
    -C link-arg=-l:libpam_mail.so
    -C link-arg=-l:libpam_umask.so
    -C link-arg=-l:libpam_faillock.so
    -C link-arg=-l:libpam_pwquality.so
    -C link-arg=-l:libpam_keyinit.so
    -C link-arg=-l:libpam_gnome_keyring.so
    -C link-arg=-l:libpam_access.so
    -C link-arg=-l:libpam_time.so
    -C link-arg=-l:libpam_group.so
    -C link-arg=-l:libpam_faildelay.so
    -C link-arg=-l:libpam_mkhomedir.so
)
echo "  pam: libpam.so.0"
"$RUSTC" "${COMMON[@]}" "${MODULE_DEPS[@]}" --crate-type cdylib \
    -C link-arg=-Wl,-soname,libpam.so.0 \
    -o "$OUT/libpam.so.0" "$ROOT/user/pam/lib.rs" 2>"$OUT/libpam.so.0.build.log"
if [ -s "$OUT/libpam.so.0.build.log" ]; then
    echo "    (warnings: $OUT/libpam.so.0.build.log)"
fi
FERRUM_MAX_ELF_SIZE=$((2 * 1024 * 1024)) "$VALIDATE" --mode dso "$OUT/libpam.so.0"

# A real C client linked against the DSO.  It uses the native ABI only:
# _start, syscall write, no libc.  The PAM API is the ABI under test.
CC="${CC:-gcc}"
if ! command -v "$CC" >/dev/null 2>&1; then
    echo "error: $CC not found (needed for the native PAM client)" >&2
    exit 1
fi
"$CC" -O2 -fPIC -fno-stack-protector -fno-builtin -ffreestanding -nostdlib \
    -Wl,-pie -Wl,-T"$ROOT/user/native_ld/pie.ld" \
    -Wl,--dynamic-linker=/bin/ld-ferrum \
    -Wl,--hash-style=both -Wl,--build-id=none -Wl,-z,noexecstack \
    -Wl,--allow-shlib-undefined -Wl,-rpath-link,"$OUT" \
    -I"$ROOT/user/pam/include" \
    "$ROOT/tests/pam/pam_client.c" \
    -L"$OUT" -l:libpam.so.0 \
    -o "$OUT/pamtest" 2>"$OUT/pamtest.build.log"
if [ -s "$OUT/pamtest.build.log" ]; then
    echo "  pamtest warnings:"
    sed 's/^/    /' "$OUT/pamtest.build.log"
fi
"$VALIDATE" --mode interp "$OUT/pamtest"
readelf -dW "$OUT/pamtest" | grep -q 'NEEDED.*libpam.so.0'
readelf -dW "$OUT/libpam.so.0" | grep -q 'NEEDED.*libpam_unix.so'
readelf -dW "$OUT/libpam.so.0" | grep -q 'NEEDED.*libpam_nologin.so'
readelf -dW "$OUT/libpam.so.0" | grep -q 'NEEDED.*libpam_keyinit.so'
readelf -dW "$OUT/libpam.so.0" | grep -q 'NEEDED.*libpam_gnome_keyring.so'
# The native login tools are static images: they cannot link libpam, so they
# spawn this dynamic worker for authentication/account/password policy while
# keeping their own credential transition.  It is the same shape as dm-auth.
echo "  pam: pam-auth (PAM worker for login/su/passwd)"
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
    -C link-arg=-L"$OUT" \
    -C link-arg=-l:libpam.so.0 \
    -C link-arg=-Wl,--allow-shlib-undefined \
    -C link-arg=-Wl,-rpath-link,"$OUT" \
    "$ROOT/user/pam/auth_worker.rs" -o "$OUT/pam-auth" 2>"$OUT/pam-auth.build.log"
[ -s "$OUT/pam-auth.build.log" ] && echo "    (warnings: $OUT/pam-auth.build.log)"
FERRUM_MAX_ELF_SIZE=$((2 * 1024 * 1024)) "$VALIDATE" --mode interp "$OUT/pam-auth"
readelf -dW "$OUT/pam-auth" | grep -q 'NEEDED.*libpam.so.0'

echo "pam: libpam.so.0 + 16 modules + pamtest + pam-auth OK -> $OUT"
