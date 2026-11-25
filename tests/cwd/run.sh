#!/usr/bin/env bash
# Native per-task working-directory gate.  Boots the BIOS and UEFI images and
# runs /bin/cwdprobe (chdir/getcwd, relative paths, cwd inheritance, the native
# tools and a PTY sh -i).
#
# Usage: tests/cwd/run.sh [bios|uefi]
set -euo pipefail
cd "$(dirname "$0")/../.."
exec python3 tests/cwd/cwd_test.py "$@"
