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
BASE="${X11_DEB_BASE:-http://archive.ubuntu.com/ubuntu/pool}"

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

# Ubuntu 24.04 (noble) amd64 pins: <pool component> <pool directory> <file>
# <sha256>.  The pool directory is the *source* package name, which is not
# always the binary package name: xkb-data is published under
# x/xkeyboard-config, mesa-utils under m/mesa-demos and xterm under the
# universe component.  These are the exact files the gates were tested with;
# changing a hash requires re-running the gate.
PACKAGES=$(cat <<'EOF'
main x/xwayland xwayland_24.1.6-1_amd64.deb fb8630653242ed3bf28b2659aa74cdbc54071baf2de7ffc85b298e0035f8d424
main x/x11-apps x11-apps_7.7+11build3_amd64.deb e81cbe75a3e46797bba360205d0ecb45809959c0137b52fda47d321fc556149b
main libx/libxcvt libxcvt0_0.1.2-1build1_amd64.deb 73215b31e1585e042aa2b9dc97cf4dfcfc6287fb0f6eca8bcab0b1f30a51c8e7
main libx/libxcb libxcb-damage0_1.15-1ubuntu2_amd64.deb d028756c2a2059c7f034c5e39a4a121c3664ddd39ff69feca04d99329bcbdf7f
main x/x11-xkb-utils x11-xkb-utils_7.7+8build2_amd64.deb 69df4191e165f8b89d067f6234fcce89a4923d27d1e66dd92e6d63d6da93cdb0
main x/xkeyboard-config xkb-data_2.41-2ubuntu1.1_all.deb e99f2a0b4c56cdf35dec489e56b6a8418826cab8ce6306ec6d0bd98e2cd0014a
main d/dash dash_0.5.12-6ubuntu5_amd64.deb e97728d8deaa51300255f0572bbd68b9549e0894a184c056dc420fc4e0ba0781
main x/x11-utils x11-utils_7.7+6build2_amd64.deb ffcc681f98ad4bd1857456f09c5464b5bdcb95a1162582899b2d93abaf361c74
main x/x11-xserver-utils x11-xserver-utils_7.7+10build2_amd64.deb ed933dc434b230239073640278f6eada663e6321e831f1f487743f8bf0558356
main x/xinput xinput_1.6.4-1build1_amd64.deb 9bdea92f6f257982a7c0c06fa0b2b40e15ab53350445bb830e7991f65a2a2512
universe x/xterm xterm_390-1ubuntu3_amd64.deb 3541b6956d6c4be71db7b66ec91985bd5eb128fb130e806f1c879f9d94a97c72
universe m/mesa-demos mesa-utils-bin_9.0.0-2_amd64.deb d64539eb18416708948d7857506946a024637e4c6147d91a28a42868e038cb00
main x/xbitmaps xbitmaps_1.1.1-2.2_all.deb be00b7ea28e33a6e8342ddc0608dd32d9c255a329b57fb7589c650fecd5fe58c
main x/xfonts-base xfonts-base_1.0.5+nmu1_all.deb 5fbb9f9e954cdde7a5c1b1c3b6c1fe3b4bf4a3aedc952b7b9745afe5dd9dc1eb
EOF
)

while read -r component dir name sha; do
    [ -n "$component" ] || continue
    fetch "$BASE/$component/$dir" "$name" "$sha"
done <<< "$PACKAGES"

rm -rf "$CACHE/root"
mkdir -p "$CACHE/root"
while read -r component dir name sha; do
    [ -n "$component" ] || continue
    dpkg-deb -x "$CACHE/$name" "$CACHE/root"
done <<< "$PACKAGES"
echo "fetch: verified and extracted 14 pinned packages into $CACHE/root"
echo "fetch: next: python3 compat/x11/stage.py"
