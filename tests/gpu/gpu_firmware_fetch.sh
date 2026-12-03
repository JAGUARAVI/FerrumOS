#!/usr/bin/env bash
# Pinned download of the redistributable GPU firmware .debs for FerrumOS.
#
# This is the explicit acquisition step for tests/gpu/gpu_firmware_stage.py.
# Nothing is downloaded during a test run: this script fetches the exact
# Ubuntu 24.04 (noble) packages into build/gpu-firmware-deb/ and verifies
# their SHA-256 before anything is staged.  The hashes below are the files
# this lane staged (`sha256sum` of the downloaded .deb); changing them
# requires re-running `make test-gpu-stack`.
#
# Ubuntu publishes each split linux-firmware package in its own pool
# directory (linux-firmware-amd-graphics/, linux-firmware-nvidia-graphics/),
# not under linux-firmware/.  A 403/404 from a mirror is a URL error, not a
# missing package.
#
# The .debs and the staged blobs are build artifacts and stay gitignored
# (build/ is), so the repository carries provenance, not 270 MiB of firmware.
set -euo pipefail

cd "$(dirname "$0")/../.."
ROOT="$PWD"
CACHE="$ROOT/build/gpu-firmware-deb"
BASE="${GPU_FIRMWARE_DEB_BASE:-http://archive.ubuntu.com/ubuntu/pool/main}"

mkdir -p "$CACHE"
cd "$CACHE"

fetch() {
    local dir=$1 name=$2 sha=$3
    if [ -f "$name" ] && echo "$sha  $name" | sha256sum -c --status; then
        echo "firmware-fetch: $name (cached)"
        return
    fi
    echo "firmware-fetch: $name"
    curl -fL --retry 4 --retry-delay 2 -o "$name.part" "$BASE/$dir/$name"
    echo "$sha  $name.part" | sha256sum -c -
    mv "$name.part" "$name"
}

# <pool dir> <file> <sha256>
PACKAGES=$(cat <<'EOF'
linux-firmware-amd-graphics linux-firmware-amd-graphics_20240318.git3b128b60-0ubuntu3.5_all.deb f58ae1f89d3f50873ffe2a231f5cb73e855600d29eea961ff37e37ff6fa83a91
linux-firmware-nvidia-graphics linux-firmware-nvidia-graphics_20240318.git3b128b60-0ubuntu3.1_all.deb 255fba3008630bcefee8d87931f6b55b36752a1d5c37a7f793ea76a4121190ae
EOF
)

while read -r dir name sha; do
    [ -n "${name:-}" ] || continue
    fetch "$dir" "$name" "$sha"
done <<< "$PACKAGES"

echo "firmware-fetch: verified $(ls -1 ./*.deb | wc -l) packages in $CACHE"
