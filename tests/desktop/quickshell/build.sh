#!/usr/bin/env bash
# Build the pinned Qt 6.9.3 + QuickShell 0.3.2 host products the FerrumOS
# QuickShell/end-4 closure packages.
#
# This is an explicit acquisition/build step (like `make hyprland-stage` and
# `make x11-artifacts`); the gate never downloads anything.  Outputs:
#
#   $FERRUM_QT_PREFIX        aqt Qt 6.9.3 desktop tree (default
#                            /tmp/opencode/Qt/6.9.3/gcc_64)
#   $FERRUM_QUICKSHELL_BUILD cmake/ninja build of QuickShell 0.3.2 with the
#                            Wayland, layer-shell, session-lock, screencopy,
#                            Hyprland, Bluetooth, Network, Polkit, PAM,
#                            UPower and MPRIS features the end-4 tree imports
#
# QuickShell 0.3.2 must be built against the exact Qt release it runs on
# (it uses private Qt APIs); do not mix a 6.8-built binary with 6.9 libs.
#
# Dependencies (Ubuntu 24.04):
#   build-essential cmake ninja-build pkg-config clang lld
#   libwayland-dev wayland-protocols libdrm-dev libgbm-dev libxcb1-dev
#   libxkbcommon-dev libpipewire-0.3-dev libpam0g-dev libpolkit-agent-1-dev
#   libpolkit-gobject-1-dev libglib2.0-dev libcli11-dev
#
# Usage: tests/desktop/quickshell/build.sh [--clean]
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../../.." && pwd)
QT_PREFIX=${FERRUM_QT_PREFIX:-/tmp/opencode/Qt/6.9.3/gcc_64}
QS_SRC=${FERRUM_QUICKSHELL_SRC:-$ROOT/build/quickshell-src}
QS_BUILD=${FERRUM_QUICKSHELL_BUILD:-$ROOT/build/qsbuild69}
QT_VERSION=6.9.3
QT_ARCH=linux_gcc_64
QS_TAG=v0.3.2
JOBS=${JOBS:-$(nproc)}

clean=0
[ "${1:-}" = "--clean" ] && clean=1

clone() {
    local url=$1 tag=$2 dir=$3
    if [ ! -d "$dir/.git" ]; then
        git clone --depth 1 --branch "$tag" "$url" "$dir"
    fi
}

# --- Qt ---------------------------------------------------------------------
if [ ! -f "$QT_PREFIX/lib/libQt6Core.so.6" ] || [ "$clean" = 1 ]; then
    echo "quickshell-build: installing Qt $QT_VERSION via aqtinstall"
    venv=${AQT_VENV:-/tmp/opencode/aqtenv}
    [ -x "$venv/bin/aqt" ] || python3 -m venv "$venv" && \
        "$venv/bin/pip" -q install aqtinstall
    "$venv/bin/aqt" install-qt linux desktop "$QT_VERSION" "$QT_ARCH" \
        -m qtshadertools qt5compat qtpositioning qtimageformats \
        --outputdir "$(dirname "$QT_PREFIX")/.."
fi

# --- QuickShell -------------------------------------------------------------
clone https://github.com/quickshell-mirror/quickshell.git "$QS_TAG" "$QS_SRC"

if [ "$clean" = 1 ]; then
    rm -rf "$QS_BUILD"
fi
# A build dir configured against a different source tree makes cmake refuse to
# reconfigure ("source ... does not match the source ... used to generate
# cache").  The usual cause is a relocated checkout or a FERRUM_QUICKSHELL_SRC
# override, so detect it and rebuild the cache instead of failing.
if [ -f "$QS_BUILD/CMakeCache.txt" ]; then
    cached=$(sed -n 's/^CMAKE_HOME_DIRECTORY:INTERNAL=//p' "$QS_BUILD/CMakeCache.txt")
    if [ -n "$cached" ] && [ "$cached" != "$QS_SRC" ]; then
        echo "quickshell-build: build cache points at $cached, rebuilding for $QS_SRC"
        rm -rf "$QS_BUILD"
    fi
fi
mkdir -p "$QS_BUILD"

export PATH="$QT_PREFIX/bin:$PATH"
export CMAKE_PREFIX_PATH="$QT_PREFIX"
cmake -S "$QS_SRC" -B "$QS_BUILD" -GNinja \
    -DCMAKE_BUILD_TYPE=Release \
    -DDISTRIBUTOR="FerrumOS" \
    -DCRASH_HANDLER=OFF \
    -DHYPRLAND=ON \
    -DSCREENCOPY=ON \
    -DWAYLAND_SESSION_LOCK=ON \
    -DBLUETOOTH=ON \
    -DNETWORK=ON \
    -DSERVICE_POLKIT=ON \
    -DWAYLAND_TOPLEVEL_MANAGEMENT=ON
cmake --build "$QS_BUILD" -j"$JOBS"

"$QS_BUILD/src/quickshell" --version
