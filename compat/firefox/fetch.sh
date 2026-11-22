#!/bin/sh
# Fetch and verify the pinned Firefox Linux x86_64 bundle.
#
# The 87 MiB tarball is not committed.  This script downloads it on demand,
# checks the pinned SHA-256, and extracts it under compat/firefox/cache/.
# Set FIREFOX_TARBALL to reuse an already-downloaded archive.
#
# Usage:
#   compat/firefox/fetch.sh [--force]
#
# Outputs:
#   compat/firefox/cache/firefox-160.0.1.tar.xz
#   compat/firefox/cache/firefox/            (the contents of the tarball's
#                                             top-level "firefox/" directory)
set -eu

VERSION=160.0.1
SHA256=844d8a77aa4672a08ded949b6206f84d91bb82f6637c090fd58c3126e9d44119
URL="https://archive.mozilla.org/pub/firefox/releases/${VERSION}/linux-x86_64/en-US/firefox-${VERSION}.tar.xz"
TARBALL="firefox-${VERSION}.tar.xz"

HERE=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
CACHE="$HERE/cache"
DEST="$CACHE/firefox"
FORCE=0
[ "${1:-}" = "--force" ] && FORCE=1

mkdir -p "$CACHE"

if [ ! -f "$CACHE/$TARBALL" ]; then
    if [ -n "${FIREFOX_TARBALL:-}" ] && [ -f "$FIREFOX_TARBALL" ]; then
        cp "$FIREFOX_TARBALL" "$CACHE/$TARBALL"
    else
        echo "fetch: downloading $URL"
        curl -fL --retry 3 --connect-timeout 30 -o "$CACHE/$TARBALL.part" "$URL"
        mv "$CACHE/$TARBALL.part" "$CACHE/$TARBALL"
    fi
fi

echo "$SHA256  $CACHE/$TARBALL" | sha256sum -c - >/dev/null
echo "fetch: $TARBALL sha256 OK"

if [ "$FORCE" = 1 ] || [ ! -x "$DEST/firefox-bin" ]; then
    rm -rf "$DEST" "$CACHE/extract"
    mkdir -p "$CACHE/extract"
    tar -C "$CACHE/extract" -xf "$CACHE/$TARBALL"
    mv "$CACHE/extract/firefox" "$DEST"
    rmdir "$CACHE/extract"
fi

"$DEST/firefox-bin" --version >/dev/null 2>&1 || true
printf '%s\n' "fetch: bundle at $DEST"
du -sh "$DEST" | sed 's/^/fetch: extracted /'
