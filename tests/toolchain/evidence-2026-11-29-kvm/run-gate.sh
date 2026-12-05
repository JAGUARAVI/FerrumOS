#!/bin/bash
set -e
cd /tmp/ferrum-tc-run
rm -rf toolchain
mkdir toolchain
tar xJf toolchain.tar.xz -C .
mkdir -p /tmp/tc-gate
export FERRUM_QEMU_ACCEL=kvm
export QEMU_SLOTS=1
export QEMU_SLOT_DIR=/tmp/tc-gate/slots
export TMPDIR=/tmp/tc-gate
exec python3 -u tests/toolchain/guest_toolchain_test.py --image toolchain/boot.img --toolchain-fs toolchain/ffs2.img --node-fs toolchain/node.img --timeout 1800
