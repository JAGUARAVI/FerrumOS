#!/bin/sh
# Thin wrapper so docs and tests can call the stager by its stable name.
set -e
exec python3 "$(dirname "$0")/stage.py" "$@"
