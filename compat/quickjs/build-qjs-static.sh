#!/bin/sh
# Build a statically linked QuickJS 2024-01-13 `qjs` for the FerrumOS Linux
# ABI.  The tarball is downloaded on demand, verified against a pinned
# SHA-256, and never committed; the extracted tree and build products live in
# compat/quickjs/{qjs-src,build}/ (both git-ignored).
#
# Usage:  ./build-qjs-static.sh [--force]
# Env:    QJS_OUT     output path           (default compat/quickjs/build/qjs)
#         QJS_CACHE   tarball path          (default compat/quickjs/download/...)
#         QJS_CC      host C compiler       (default gcc)
#
# The result is a conventional static glibc ELF.  FerrumOS runs it through
# its Linux x86_64 ABI (`linux /disk/bin/qjs SCRIPT`), not through a Linux
# kernel or VM.
set -eu

VERSION=2024-01-13
URL="https://bellard.org/quickjs/quickjs-$VERSION.tar.xz"
SHA256=3c4bf8f895bfa54beb486c8d1218112771ecfc5ac3be1036851ef41568212e03

HERE=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
SRC="$HERE/qjs-src"
OUT=${QJS_OUT:-"$HERE/build/qjs"}
CACHE=${QJS_CACHE:-"$HERE/download/quickjs-$VERSION.tar.xz"}
CC=${QJS_CC:-gcc}

FORCE=0
if [ "${1:-}" = "--force" ]; then
    FORCE=1
fi

if [ "$FORCE" = 0 ] && [ -x "$OUT" ]; then
    echo "quickjs: $OUT already exists (use --force to rebuild)"
    "$OUT" -e 'print(1+2)'
    exit 0
fi

need() {
    command -v "$1" >/dev/null 2>&1 || {
        echo "quickjs: missing host tool: $1" >&2
        exit 2
    }
}
need curl
need tar
need sha256sum
need "$CC"
need strip

mkdir -p "$HERE/download" "$HERE/build"

if [ ! -f "$CACHE" ]; then
    echo "quickjs: downloading $URL"
    tmp="$CACHE.part"
    rm -f "$tmp"
    curl -fL --retry 3 -o "$tmp" "$URL"
    mv "$tmp" "$CACHE"
fi

echo "$SHA256  $CACHE" | sha256sum -c - >/dev/null
echo "quickjs: tarball sha256 OK"

# Re-extract from the verified tarball when the tree or generated files are
# missing.  A stale hand-edited tree is not supported; --force resets it.
if [ "$FORCE" = 1 ] || [ ! -f "$SRC/quickjs.c" ]; then
    rm -rf "$SRC" "$HERE/quickjs-$VERSION"
    tar -xf "$CACHE" -C "$HERE"
    mv "$HERE/quickjs-$VERSION" "$SRC"
fi

CFLAGS="-O2 -g0 -fwrapv -funsigned-char -w -D_GNU_SOURCE \
-DCONFIG_VERSION=\"$VERSION\" -DCONFIG_BIGNUM"
LDLIBS="-lm -ldl -lpthread"

echo "quickjs: building qjsc (bytecode compiler used for the REPL/qjscalc blobs)"
# qjs.c needs pre-generated repl.c/qjscalc.c.  Build a throwaway qjsc first.
# shellcheck disable=SC2086
"$CC" $CFLAGS -DCONFIG_CC=\"$CC\" -DCONFIG_PREFIX=\"/usr/local\" -I"$SRC" \
    -o "$HERE/build/qjsc" \
    "$SRC/qjsc.c" "$SRC/quickjs.c" "$SRC/libregexp.c" "$SRC/libunicode.c" \
    "$SRC/cutils.c" "$SRC/quickjs-libc.c" "$SRC/libbf.c" $LDLIBS

"$HERE/build/qjsc" -c -o "$SRC/repl.c" -m "$SRC/repl.js"
"$HERE/build/qjsc" -fbignum -c -o "$SRC/qjscalc.c" "$SRC/qjscalc.js"

echo "quickjs: compiling static qjs"
# shellcheck disable=SC2086
"$CC" -static $CFLAGS -I"$SRC" -o "$OUT.tmp" \
    "$SRC/qjs.c" "$SRC/repl.c" \
    "$SRC/quickjs.c" "$SRC/libregexp.c" "$SRC/libunicode.c" \
    "$SRC/cutils.c" "$SRC/quickjs-libc.c" "$SRC/libbf.c" "$SRC/qjscalc.c" \
    $LDLIBS

strip "$OUT.tmp"
mv "$OUT.tmp" "$OUT"
rm -f "$HERE/build/qjsc"

echo -n "quickjs: built $OUT  "
ls -l "$OUT" | awk '{print $5 " bytes"}'
file "$OUT" || true
"$OUT" -e 'class A{constructor(x){this.x=x} f(){return this.x*2}} print(new A(21).f())'
