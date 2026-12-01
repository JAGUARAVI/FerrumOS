#!/usr/bin/env bash
# Fetch and verify the pinned Xwayland/X11 M1 host packages.
#
# The guest runs the real Ubuntu 24.04 x86_64 Xwayland 24.1.6 binary through
# the FerrumOS Linux ABI, plus xeyes and the two small runtime libraries that
# are not installed on every host (libxcvt, libxcb-damage).  Nothing is
# fetched during a test run: this script is the explicit, pinned acquisition
# step.  It writes:
#
#   compat/x11/cache/*.deb    downloaded packages (gitignored)
#   compat/x11/cache/root/    dpkg-deb extraction (gitignored)
#
# Then run:  python3 compat/x11/stage.py
#
# Provenance and licenses are recorded in compat/x11/README.md.
set -euo pipefail

cd "$(dirname "$0")/../.."
ROOT="$PWD"
CACHE="$ROOT/compat/x11/cache"
BASE="${X11_DEB_BASE:-http://archive.ubuntu.com/ubuntu/pool/main}"

mkdir -p "$CACHE"
cd "$CACHE"

fetch() {
    local url=$1 name=$2 sha=$3
    if [ -f "$name" ] && echo "$sha  $name" | sha256sum -c --status; then
        echo "fetch: $name (cached)"
        return
    fi
    echo "fetch: $name"
    curl -fL --retry 4 --retry-delay 2 -o "$name.part" "$url/$name"
    echo "$sha  $name.part" | sha256sum -c -
    mv "$name.part" "$name"
}

# Ubuntu 24.04 (noble) amd64.  These are the exact files the M1 gate was
# tested with; changing a hash requires re-running the gate.
fetch "$BASE/x/xwayland" \
    "xwayland_24.1.6-1_amd64.deb" \
    "fb8630653242ed3bf28b2659aa74cdbc54071baf2de7ffc85b298e0035f8d424"
fetch "$BASE/x/x11-apps" \
    "x11-apps_7.7+11build3_amd64.deb" \
    "e81cbe75a3e46797bba360205d0ecb45809959c0137b52fda47d321fc556149b"
fetch "$BASE/libx/libxcvt" \
    "libxcvt0_0.1.2-1build1_amd64.deb" \
    "73215b31e1585e042aa2b9dc97cf4dfcfc6287fb0f6eca8bcab0b1f30a51c8e7"
fetch "$BASE/libx/libxcb" \
    "libxcb-damage0_1.15-1ubuntu2_amd64.deb" \
    "d028756c2a2059c7f034c5e39a4a121c3664ddd39ff69feca04d99329bcbdf7f"
fetch "$BASE/x/x11-xkb-utils" \
    "x11-xkb-utils_7.7+8build2_amd64.deb" \
    "69df4191e165f8b89d067f6234fcce89a4923d27d1e66dd92e6d63d6da93cdb0"
fetch "$BASE/x/xkeyboard-config" \
    "xkb-data_2.41-2ubuntu1.1_all.deb" \
    "e99f2a0b4c56cdf35dec489e56b6a8418826cab8ce6306ec6d0bd98e2cd0014a"
fetch "$BASE/d/dash" \
    "dash_0.5.12-6ubuntu5_amd64.deb" \
    "e97728d8deaa51300255f0572bbd68b9549e0894a184c056dc420fc4e0ba0781"

rm -rf "$CACHE/root"
mkdir -p "$CACHE/root"
for deb in xwayland_24.1.6-1_amd64.deb \
           x11-apps_7.7+11build3_amd64.deb \
           libxcvt0_0.1.2-1build1_amd64.deb \
           libxcb-damage0_1.15-1ubuntu2_amd64.deb \
           x11-xkb-utils_7.7+8build2_amd64.deb \
           xkb-data_2.41-2ubuntu1.1_all.deb \
           dash_0.5.12-6ubuntu5_amd64.deb; do
    dpkg-deb -x "$CACHE/$deb" "$CACHE/root"
done
echo "fetch: extracted $CACHE/root"
echo "fetch: next: python3 compat/x11/stage.py"
