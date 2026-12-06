#!/usr/bin/env bash
# Build the pinned Hyprland 0.42 + Aquamarine 0.2 runtime for the FerrumOS
# session gate.
#
# Versions are pinned.  The three patches are the FerrumOS port layer:
#   * aquamarine: accept libinput 1.25, bind the parent's real protocol
#     versions, make linux-dmabuf optional, add a wl_shm output allocator,
#     present wl_shm buffers, defer attach until xdg configure and drive the
#     nested output from a timerfd frame queue;
#   * Hyprland: use the virtio-gpu render node for EGL when present, allow a
#     surfaceless EGL fallback, load dmabuf/native-fence entry points
#     optionally, read the output FBO back into a wl_shm buffer, and offer
#     HYPRLAND_FORCE_WAYLAND_BACKEND for the nested compositor test;
#   * hyprcursor: drop librsvg/SVG so the guest closure does not pull in
#     libicudata; the Xcursor fallback remains.
#
# This is a source build against Ubuntu 24.04 host libraries and Mesa.  It
# produces build/hyprland-root; the .fpkg packaging then maps that prefix
# into /disk.  No network is used by the gate; this script is the explicit
# acquisition/build step (like `make x11-artifacts`).
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../../.." && pwd)
SRC=${HYPRLAND_SRC:-"$ROOT/build/hyprland-src"}
PREFIX=${HYPRLAND_PREFIX:-"$ROOT/build/hyprland-root"}
JOBS=${JOBS:-$(nproc)}
STAMP="$PREFIX/.ferrum-hyprland-stamp"
PATCHES="$ROOT/tests/desktop/hyprland/patches"

mkdir -p "$SRC" "$PREFIX"
# The stamp records the patch set: a changed FerrumOS port patch (for example
# the Aquamarine v3 dmabuf fix) must rebuild, not silently reuse a prefix
# built from the old patch.  Otherwise a tree with an old prefix runs the
# previous client which aborts on the v3 server.
PATCH_HASH_FILE="$PREFIX/.ferrum-hyprland-patches.sha256"
patch_hash() {
    cat "$PATCHES"/*.patch | sha256sum | cut -d' ' -f1
}
if [ -f "$STAMP" ] && [ -x "$PREFIX/bin/Hyprland" ] &&
   [ -f "$PATCH_HASH_FILE" ] &&
   [ "$(cat "$PATCH_HASH_FILE")" = "$(patch_hash)" ]; then
    echo "hyprland-build: reusing $PREFIX"
    exit 0
fi

git_clone() {
    local url=$1 tag=$2 dir=$3
    if [ ! -d "$SRC/$dir/.git" ]; then
        git clone --depth 1 --branch "$tag" "$url" "$SRC/$dir"
    fi
}

git_clone_commit() {
    local url=$1 commit=$2 dir=$3
    if [ ! -d "$SRC/$dir/.git" ]; then
        mkdir -p "$SRC/$dir"
        git -C "$SRC/$dir" init -q
        git -C "$SRC/$dir" remote add origin "$url"
        git -C "$SRC/$dir" fetch -q --depth 1 origin "$commit"
        git -C "$SRC/$dir" checkout -q FETCH_HEAD
    fi
}

# Two scanner generations: Hyprland 0.42 generates server protocols with the
# 0.3 API; Aquamarine 0.2 needs the 0.4 client generator.
git_clone https://github.com/hyprwm/hyprwayland-scanner.git v0.3.9 hyprwayland-scanner-0.3.9
git_clone https://github.com/hyprwm/hyprwayland-scanner.git v0.4.6 hyprwayland-scanner-0.4.6

# A build directory left by an older source layout has a CMakeCache pointing
# at a different source tree; CMake refuses to reuse it.  Drop only that
# directory when the recorded source does not match, so a fresh checkout and a
# hand-built tree both converge.
configure_cmake() {
    local src=$1 build=$2
    shift 2
    if [ -f "$build/CMakeCache.txt" ]; then
        local cached
        cached=$(sed -n 's/^CMAKE_HOME_DIRECTORY:INTERNAL=//p' "$build/CMakeCache.txt")
        if [ "$cached" != "$(cd "$src" && pwd)" ]; then
            rm -rf "$build"
        fi
    fi
    cmake -S "$src" -B "$build" "$@"
}
# 0.4.6 forgot <format> in main.cpp with GCC 13's headers.
grep -q '#include <format>' "$SRC/hyprwayland-scanner-0.4.6/src/main.cpp" || \
    sed -i 's/#include <filesystem>/#include <filesystem>\n#include <format>/' \
        "$SRC/hyprwayland-scanner-0.4.6/src/main.cpp"

for s in 39 46; do
    configure_cmake \
        "$SRC/hyprwayland-scanner-0.$([ "$s" = 39 ] && echo 3.9 || echo 4.6)" \
        "$SRC/build-scanner$s" -DCMAKE_BUILD_TYPE=Release \
        -DCMAKE_INSTALL_PREFIX="$SRC/scanner$s" >/dev/null
    cmake --build "$SRC/build-scanner$s" -j"$JOBS" >/dev/null
    cmake --install "$SRC/build-scanner$s" >/dev/null
done

export PKG_CONFIG_PATH="$SRC/scanner39/lib/pkgconfig:$SRC/scanner39/share/pkgconfig:$PREFIX/lib/pkgconfig:$PREFIX/share/pkgconfig${PKG_CONFIG_PATH:+:$PKG_CONFIG_PATH}"

build_cmake() {
    local dir=$1
    rm -rf "$SRC/build-$dir"
    cmake -S "$SRC/$dir" -B "$SRC/build-$dir" -DCMAKE_BUILD_TYPE=Release \
        -DCMAKE_INSTALL_PREFIX="$PREFIX" >/dev/null
    cmake --build "$SRC/build-$dir" -j"$JOBS" >/dev/null
    cmake --install "$SRC/build-$dir" >/dev/null
}

git_clone https://github.com/hyprwm/hyprutils.git v0.2.6 hyprutils-0.2.6
git_clone https://github.com/hyprwm/hyprlang.git v0.5.3 hyprlang-0.5.3
git_clone https://github.com/hyprwm/hyprcursor.git v0.1.9 hyprcursor-0.1.9
build_cmake hyprutils-0.2.6
build_cmake hyprlang-0.5.3
git -C "$SRC/hyprcursor-0.1.9" reset --hard -q HEAD
git -C "$SRC/hyprcursor-0.1.9" clean -fdq
git -C "$SRC/hyprcursor-0.1.9" apply "$PATCHES/hyprcursor-0.1.9-ferrum-no-svg.patch"
build_cmake hyprcursor-0.1.9

git_clone_commit https://github.com/hyprwm/hyprland-protocols.git \
    e06482e0e611130cd1929f75e8c1cf679e57d161 hyprland-protocols
rm -rf "$SRC/build-hlproto"
meson setup "$SRC/build-hlproto" "$SRC/hyprland-protocols" \
    --prefix="$PREFIX" >/dev/null
meson install -C "$SRC/build-hlproto" >/dev/null

git_clone https://github.com/hyprwm/aquamarine.git v0.2.0 aquamarine-0.2.0
git -C "$SRC/aquamarine-0.2.0" reset --hard -q HEAD
git -C "$SRC/aquamarine-0.2.0" clean -fdq
git -C "$SRC/aquamarine-0.2.0" apply "$PATCHES/aquamarine-0.2.0-ferrum-wl-shm.patch"
# Aquamarine's 0.4 scanner is installed in its own prefix.
PATH="$SRC/scanner46/bin:$PATH" configure_cmake "$SRC/aquamarine-0.2.0" \
    "$SRC/build-aquamarine" -DCMAKE_BUILD_TYPE=Release \
    -DCMAKE_INSTALL_PREFIX="$PREFIX" \
    -DCMAKE_PREFIX_PATH="$SRC/scanner46" >/dev/null
PATH="$SRC/scanner46/bin:$PATH" cmake --build "$SRC/build-aquamarine" -j"$JOBS" >/dev/null
PATH="$SRC/scanner46/bin:$PATH" cmake --install "$SRC/build-aquamarine" >/dev/null

git_clone https://github.com/hyprwm/Hyprland.git v0.42.0 Hyprland-0.42.0
git -C "$SRC/Hyprland-0.42.0" reset --hard -q HEAD
git -C "$SRC/Hyprland-0.42.0" clean -fdq
git -C "$SRC/Hyprland-0.42.0" apply "$PATCHES/hyprland-0.42.0-ferrum-software-renderer.patch"
if [ ! -d "$SRC/Hyprland-0.42.0/subprojects/udis86/.git" ]; then
    git_clone_commit https://github.com/canihavesomecoffee/udis86.git \
        5336633af70f3917760a6d441ff02d93477b0c86 Hyprland-0.42.0/subprojects/udis86
fi

rm -rf "$SRC/build-hyprland"
PATH="$SRC/scanner39/bin:$PATH" meson setup "$SRC/build-hyprland" \
    "$SRC/Hyprland-0.42.0" --prefix="$PREFIX" \
    -Dxwayland=disabled -Dsystemd=disabled -Dlegacy_renderer=disabled \
    -Doptimization=s -Db_lto=true -Dstrip=true >/dev/null
PATH="$SRC/scanner39/bin:$PATH" ninja -C "$SRC/build-hyprland" -j"$JOBS" >/dev/null
PATH="$SRC/scanner39/bin:$PATH" ninja -C "$SRC/build-hyprland" install >/dev/null

# Strip the release binary; the distro libraries are already stripped.
strip --strip-unneeded "$PREFIX/bin/Hyprland" "$PREFIX/bin/hyprctl" 2>/dev/null || true
for f in "$PREFIX"/lib/libaquamarine.so.* "$PREFIX"/lib/libhypr*.so.*; do
    [ -f "$f" ] && strip --strip-unneeded "$f" 2>/dev/null || true
done

python3 "$ROOT/tests/gpu/stage_mesa.py" >/dev/null
{
    echo "Hyprland 0.42.0 (git tag v0.42.0)"
    echo "Aquamarine 0.2.0 (git tag v0.2.0) + FerrumOS wl_shm patch"
    echo "hyprutils 0.2.6, hyprlang 0.5.3, hyprcursor 0.1.9"
    echo "hyprwayland-scanner 0.3.9 (server), 0.4.6 (Aquamarine client)"
    echo "hyprland-protocols e06482e0e611130cd1929f75e8c1cf679e57d161"
    echo "udis86 5336633af70f3917760a6d441ff02d93477b0c86"
    echo "Mesa: see build/mesa-host/provenance.json"
} > "$PREFIX/provenance.txt"
patch_hash > "$PATCH_HASH_FILE"
touch "$STAMP"

echo "hyprland-build: prefix $PREFIX"
