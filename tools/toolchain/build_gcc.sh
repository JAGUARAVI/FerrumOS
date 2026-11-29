#!/bin/sh
# Build GCC 13.3.0 with position-independent host executables so cc1 and
# cc1plus can be mapped above 4 GiB by the FerrumOS Linux loader.
#
# The distro cc1 is a non-PIE ET_EXEC whose PT_LOADs span 0x400000..0x22e0000
# (34.8 MiB); FerrumOS's low main-image window is 4..16 MiB.  GCC 13.3
# predates `--enable-host-pie`, so this script patches the generated host
# link flags to make the compiler executables ET_DYN; ld.so then places them
# in the high arena like Clang's libLLVM.
#
# Output: build/gcc-pie/root/disk/tc/gcc, installed with prefix /disk/tc/gcc
# so the in-guest driver resolves cc1/cc1plus/libgcc/headers itself.
set -eu
ROOT=$(cd "$(dirname "$0")/../.." && pwd)
CACHE="$ROOT/build/toolchain-cache"
TARBALL="$CACHE/gcc-13.3.0.tar.xz"
SRC="$ROOT/build/gcc-src/gcc-13.3.0"
BUILD="$ROOT/build/gcc-pie/build"
DEST="$ROOT/build/gcc-pie/root"
PREFIX=/disk/tc/gcc
JOBS=${JOBS:-4}

# A reused install tree may carry binutils' overstated
# `baseline|v2|v3|v4` ISA-needed note (the code is baseline).  Replace the
# note data in place; unlike objcopy, this does not remove the PT_GNU_PROPERTY
# segment or otherwise change the ELF layout the kernel loader validates.
patch_isa_note() {
    [ -f "$1" ] || return 0
    python3 - "$1" <<'PY'
import sys
p = sys.argv[1]
try:
    data = open(p, "rb").read()
except OSError:
    sys.exit(0)
old = bytes.fromhex("028000c0040000000f000000")
new = bytes.fromhex("028000c00400000003000000")
if old in data:
    with open(p, "wb") as fh:
        fh.write(data.replace(old, new, 1))
PY
}

# A verified install tree can come from the KVM host (the front ends cannot
# be built on every small workstation); reuse it instead of rebuilding.
GCC_BIN="$DEST$PREFIX/bin/x86_64-pc-linux-gnu-gcc-13.3.0"
CC1="$DEST$PREFIX/libexec/gcc/x86_64-pc-linux-gnu/13.3.0/cc1"
CC1PLUS="$DEST$PREFIX/libexec/gcc/x86_64-pc-linux-gnu/13.3.0/cc1plus"
if [ -x "$GCC_BIN" ] && [ -f "$CC1" ] && [ -f "$CC1PLUS" ] &&
   readelf -h "$CC1" | grep -q 'Type:.*DYN' &&
   readelf -h "$CC1PLUS" | grep -q 'Type:.*DYN'; then
    # A build made with fixincludes enabled can install a generated
    # include-fixed/pthread.h whose PTHREAD_COND_INITIALIZER no longer
    # matches the sysroot glibc type.  The guest compiles against the
    # sysroot, so drop the generated fixed headers when reusing a tree.
    rm -rf "$DEST$PREFIX"/lib/gcc/*/*/include-fixed
    patch_isa_note "$GCC_BIN"
    patch_isa_note "$CC1"
    patch_isa_note "$CC1PLUS"
    echo "gcc: reusing PIE install $DEST$PREFIX"
    exit 0
fi

# Prefer the GCC 13 host package used for the tested build when present;
# the libcody patch also lets a newer host compiler build the sources.
if [ -z "${CC+x}" ] && command -v gcc-13 >/dev/null 2>&1; then CC=gcc-13; fi
if [ -z "${CXX+x}" ] && command -v g++-13 >/dev/null 2>&1; then CXX=g++-13; fi
export CC CXX

mkdir -p "$CACHE" "$ROOT/build/gcc-src"
if [ ! -d "$SRC" ]; then
    if [ ! -f "$TARBALL" ]; then
        echo "gcc: downloading gcc-13.3.0.tar.xz"
        curl -sSL -o "$TARBALL" \
            https://ftp.gnu.org/gnu/gcc/gcc-13.3.0/gcc-13.3.0.tar.xz
    fi
    tar -xf "$TARBALL" -C "$ROOT/build/gcc-src"
fi

cd "$SRC"
./contrib/download_prerequisites
# GCC 13.3's libcody writes u8"" literals where S2C(const char*) is wanted;
# host compilers with C++20 char8_t (GCC 14+) reject them.  GCC upstream
# changed these literals to plain char in the next release.
sed -i 's/u8"/"/g' libcody/*.cc libcody/*.hh
mkdir -p "$BUILD"
cd "$BUILD"
if [ ! -f Makefile ]; then
    # The Ubuntu static libstdc++/libgcc inputs can make binutils 2.42 emit a
    # `baseline|v2|v3|v4` ISA-needed note even though these host tools contain
    # no AVX instructions.  `-z x86-64-v2` keeps the front ends runnable on a
    # v2 CPU instead of letting glibc reject them with "CPU ISA level is lower
    # than required".
    CFLAGS="-O2 -g0 -march=x86-64 -mtune=generic" \
    CXXFLAGS="-O2 -g0 -march=x86-64 -mtune=generic" \
    LDFLAGS="-Wl,-z,x86-64-v2" \
    "$SRC/configure" \
        --prefix="$PREFIX" \
        --build=x86_64-pc-linux-gnu \
        --host=x86_64-pc-linux-gnu \
        --target=x86_64-pc-linux-gnu \
        --enable-languages=c,c++ \
        --disable-bootstrap \
        --disable-multilib \
        --disable-libsanitizer \
        --disable-libssp \
        --disable-libgomp \
        --disable-libatomic \
        --disable-libquadmath \
        --disable-libvtv \
        --disable-lto \
        --disable-plugin \
        --disable-fixincludes \
        --without-isl \
        --disable-werror
fi
# GCC 13.3 has no --enable-host-pie; gcc/Makefile hardcodes -fno-PIE and
# -no-pie because PCH dislikes PIE.  We do not use PCH in the guest, so
# compile the host front ends as PIE and link them with -pie.  FerrumOS's
# loader can then map ET_DYN cc1/cc1plus in the high arena.  The top-level
# configure leaves subdirectory Makefiles to `make`, so generate gcc/Makefile
# explicitly before patching it (all-gcc would otherwise build the front
# ends once without PIE).
if [ ! -f gcc/Makefile ]; then
    make configure-gcc >/dev/null
fi
sed -i 's/^NO_PIE_CFLAGS = .*/NO_PIE_CFLAGS = -fPIE/; s/^NO_PIE_FLAG = .*/NO_PIE_FLAG = -pie/' \
    "$BUILD/gcc/Makefile"
make -j"$JOBS" all-gcc all-target-libgcc

# The whole point: both front ends must be PIE, not fixed 0x400000 ET_EXEC.
for f in gcc/cc1 gcc/cc1plus; do
    if ! readelf -h "$f" | grep -q 'Type:.*DYN'; then
        echo "gcc: $f is not a PIE (ET_DYN); --enable-host-pie failed" >&2
        file "$f" >&2
        exit 1
    fi
done

rm -rf "$DEST"
mkdir -p "$DEST"
make install-gcc install-target-libgcc DESTDIR="$DEST"
rm -rf "$DEST$PREFIX"/lib/gcc/*/*/include-fixed
for f in "$DEST$PREFIX"/bin/* "$DEST$PREFIX"/libexec/gcc/*/*/cc1 \
         "$DEST$PREFIX"/libexec/gcc/*/*/cc1plus; do
    patch_isa_note "$f"
done
echo "gcc: installed $DEST$PREFIX"
