#!/bin/sh
# Run every host-side check for the Linux ABI foundation.
# Deliberately excludes QEMU/VM execution: this is build/host evidence only.
set -eu

HERE=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)

echo "######## 1. no_std compile for x86_64-unknown-none ########"
"$HERE/check-no-std.sh"

echo
echo "######## 2. host unit tests ########"
"$HERE/run-hosttest.sh"

echo
echo "######## 3. static Linux ELF fixture ########"
"$HERE/build-fixture.sh"

echo
echo "######## 4. kernel low-memory layout ########"
python3 "$HERE/kernel_layout_check.py" --json "$HERE/artifacts/kernel-layout.json" \
    | tee "$HERE/artifacts/kernel-layout-check.log"

echo
echo "######## 5. Firefox dependency evidence (host tarball) ########"
if [ -d /tmp/opencode/firefox/firefox ]; then
    python3 "$HERE/firefox_deps.py" --json "$HERE/artifacts/firefox-deps.json" \
        /tmp/opencode/firefox/firefox > "$HERE/artifacts/firefox-deps.out"
    echo "wrote $HERE/artifacts/firefox-deps.json"
else
    echo "skip: /tmp/opencode/firefox/firefox not present"
fi
