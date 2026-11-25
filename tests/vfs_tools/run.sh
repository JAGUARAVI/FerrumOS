#!/usr/bin/env bash
# Reproducible chmod/chown/ln/stat test on a disposable BIOS image.
set -euo pipefail
cd "$(dirname "$0")/../.."
ROOT="$PWD"
export PATH="$HOME/.cargo/bin:/usr/sbin:$PATH"
test -f build/ferrum-bios.img || { echo "run make first" >&2; exit 2; }
img="$(mktemp --tmpdir ferrum-vfs-tools-XXXXXX.img)"
trap 'rm -f "$img"' EXIT
cp --sparse=always build/ferrum-bios.img "$img"
QEMU_SLOTS=1 QEMU_SLOT_DIR=/tmp/ferrum-vfs-tools-slots TEST_TMPDIR=/tmp \
  python3 tools/test_qemu.py --mode bios --image "$img" \
  --commands tests/vfs_tools/cases.txt --log build/vfs-tools.log
