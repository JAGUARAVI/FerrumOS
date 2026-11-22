#!/bin/sh
# Fetch the pinned Blitz source used by the FerrumOS prototype.
#
# The checkout lives in build/blitz-upstream (gitignored) and is shared by the
# host reference renderer and the Linux-ABI shared object.  BLITZ_SRC=/path
# links an existing checkout at that location instead of fetching.
set -eu

HERE=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
ROOT=$(CDPATH= cd -- "$HERE/../.." && pwd)
PIN="$HERE/PIN"
DEST="$ROOT/build/blitz-upstream"

# An existing developer checkout can be linked instead of cloned.  The Cargo
# path dependencies always use build/blitz-upstream.
if [ -n "${BLITZ_SRC:-}" ] && [ "$BLITZ_SRC" != "$DEST" ]; then
    if [ ! -d "$BLITZ_SRC/.git" ]; then
        echo "blitz-fetch: BLITZ_SRC=$BLITZ_SRC is not a git checkout" >&2
        exit 2
    fi
    rm -rf "$DEST"
    mkdir -p "$(dirname "$DEST")"
    ln -s "$BLITZ_SRC" "$DEST"
    echo "blitz-fetch: $DEST -> $BLITZ_SRC"
    exit 0
fi

repo=$(sed -n 's/^repo=//p' "$PIN")
commit=$(sed -n 's/^commit=//p' "$PIN")
if [ -z "$repo" ] || [ -z "$commit" ]; then
    echo "blitz-fetch: malformed $PIN" >&2
    exit 2
fi

if [ -d "$DEST/.git" ]; then
    head=$(git -C "$DEST" rev-parse HEAD 2>/dev/null || true)
    if [ "$head" = "$commit" ]; then
        echo "blitz-fetch: $DEST already at $commit"
        exit 0
    fi
fi

echo "blitz-fetch: fetching $repo @ $commit into $DEST"
rm -rf "$DEST"
mkdir -p "$(dirname "$DEST")"
if ! git init -q "$DEST" 2>/dev/null; then
    echo "blitz-fetch: git init failed" >&2
    exit 1
fi
git -C "$DEST" remote add origin "$repo"
if ! git -C "$DEST" fetch --depth 1 origin "$commit"; then
    echo "blitz-fetch: network fetch failed; Blitz is pinned but not vendored." >&2
    echo "blitz-fetch: connect once, or set BLITZ_SRC to an existing checkout." >&2
    exit 1
fi
git -C "$DEST" -c advice.detachedHead=false checkout -q FETCH_HEAD

head=$(git -C "$DEST" rev-parse HEAD 2>/dev/null || true)
if [ "$head" != "$commit" ]; then
    echo "blitz-fetch: HEAD $head != pinned $commit" >&2
    exit 1
fi
echo "blitz-fetch: ready $DEST @ $commit"
