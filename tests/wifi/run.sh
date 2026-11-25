#!/bin/sh
# Host-only WiFi tests.  No QEMU and no AR9271 hardware are involved.
set -eu
ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/../.." && pwd)
cd "$ROOT"
mkdir -p build
rustc --edition 2021 --test tests/wifi/wifi_proto_test.rs -o build/wifi-proto-test
./build/wifi-proto-test
python3 tests/wifi/firmware_test.py
