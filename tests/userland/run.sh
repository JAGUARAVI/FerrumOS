#!/usr/bin/env bash
# Native basic-userland and editor gate.
#
# Boots the BIOS and UEFI images and runs two freestanding native probes:
#   /bin/userprobe  - cp/mv/rm/mkdir/rmdir/touch/find/which/less, including a
#                     PTY-driven file pager and a piped-stdin pager session
#   /bin/editprobe  - drives /bin/edit through real PTYs: save/quit, unsaved
#                     confirmation, unnamed save-as, search/cut/paste,
#                     scrolling, help, error paths and termios restoration
#
# Usage: tests/userland/run.sh [bios|uefi]
set -euo pipefail
cd "$(dirname "$0")/../.."
exec python3 tests/userland/userland_test.py "$@"
