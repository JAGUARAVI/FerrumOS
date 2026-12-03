#!/usr/bin/env bash
# Seed a fresh FerrumOS worktree with expensive prebuilt artifacts.
#
# Every worker worktree otherwise rebuilds Boa (~2-3 min), rustls/TLS (~1 min)
# and the FFS2 host tools (~1 min) before it can run a single test.  These
# artifacts are branch-independent enough to copy; the kernel and userland
# binaries are not, so they are rebuilt from the worktree's own sources.
#
# Usage:
#   tools/worktree-seed.sh $HOME/ferrum-worktrees/newbranch
#   tools/worktree-seed.sh $HOME/ferrum-worktrees/newbranch --images
#
# --images also copies the current base images.  Only use it when the branch
# does not change the kernel, loaders or userland: make sees a copied image as
# newer than an older kernel and may skip rebuilding it.
set -euo pipefail

DEST=${1:?usage: tools/worktree-seed.sh DEST [--images]}
HERE=$(cd "$(dirname "$0")/.." && pwd)
SRC=${SRC:-$HERE}
IMAGES=0
[ "${2:-}" = "--images" ] && IMAGES=1

[ -d "$DEST" ] || { echo "seed: $DEST does not exist" >&2; exit 1; }

copy_tree() {
    local rel=$1
    [ -e "$SRC/$rel" ] || return 0
    mkdir -p "$DEST/$(dirname "$rel")"
    rm -rf "$DEST/$rel"
    cp -a --reflink=auto "$SRC/$rel" "$DEST/$rel" 2>/dev/null \
        || cp -a "$SRC/$rel" "$DEST/$rel"
    # A worktree checkout stamps every source file with the current time, so
    # Make would treat the copied artifact as stale and rebuild Boa/TLS/FFS2
    # (minutes per worker).  Stamp the artifacts after the sources.
    find "$DEST/$rel" -exec touch {} + 2>/dev/null || true
    echo "seed: $rel"
}

# Expensive, branch-shaped-but-reusable dependencies.
copy_tree build/boa
copy_tree build/tls
# build/diskbin is branch-shaped userland staging (pkg, browser, js, ...).
# Copying it and touching it after the checkout makes Make treat another
# branch's programs as current; the package manager then misses its own
# batching or the browser misses a fix.  user/build.sh rebuilds it from this
# worktree's sources.
copy_tree ffs2/target
copy_tree hostfs/target
# The copied host tools may predate this worktree's FFS2/fsck sources.  Touch
# the sources after the artifacts so cargo revalidates them; a stale fsck
# binary once reported a clean canonical image as corrupt after a 90-minute
# GNOME install.
[ -d "$DEST/ffs2" ] && find "$DEST/ffs2" -path '*/src/*.rs' -exec touch {} + 2>/dev/null || true
[ -d "$DEST/hostfs" ] && find "$DEST/hostfs/src" -name '*.rs' -exec touch {} + 2>/dev/null || true
# `make` builds the native SDK samples into the userland stage, so a fresh
# worktree without the SDK sysroot dies at [2/7] with
# "sdk-samples: sysroot missing".  The sysroot is small; the build tree holds
# the musl/libc++/Rust archives and saves a multi-minute rebuild.
copy_tree tools/ferrum-sdk/sysroot
copy_tree tools/ferrum-sdk/build

if [ "$IMAGES" = 1 ]; then
    for rel in build/ffs2.img build/ferrum-bios.img build/ferrum-uefi.img build/efi-fat.img; do
        copy_tree "$rel"
    done
    echo "seed: images copied; rebuild if this branch changes the kernel/userland"
fi

echo "seed: done ($DEST from $SRC)"
