#!/bin/sh
# Reproduce the host-side Firefox evidence used in FIREFOX_FEASIBILITY.md.
#
# HOST ONLY: this runs the Linux Firefox build on the machine you are using
# for development.  It says nothing about FerrumOS and does not use a VM.
# The browser is not expected to start on FerrumOS here; that is the point of
# the feasibility report.
set -eu

HERE=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
BUNDLE=${1:-/tmp/opencode/firefox/firefox}
ART="$HERE/artifacts"
mkdir -p "$ART"

[ -x "$BUNDLE/firefox" ] || {
    echo "usage: $0 /path/to/extracted/firefox" >&2
    echo "download: https://download.mozilla.org/?product=firefox-latest-ssl&os=linux64" >&2
    exit 2
}

echo "== version =="
"$BUNDLE/firefox" --version 2>&1 | tee "$ART/firefox-version.txt"

echo "== ELF headers =="
readelf -lW "$BUNDLE/firefox-bin" > "$ART/firefox-bin-program-headers.txt"
readelf -lW "$BUNDLE/libxul.so" > "$ART/libxul-program-headers.txt"

echo "== NEEDED =="
readelf -dW "$BUNDLE/libxul.so" | grep NEEDED > "$ART/libxul-needed.txt"

echo "== ldd closure =="
LD_LIBRARY_PATH="$BUNDLE${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}" \
    ldd "$BUNDLE/libxul.so" > "$ART/firefox-libxul-ldd.txt" 2>&1

if command -v strace >/dev/null 2>&1; then
    echo "== strace count (headless startup) =="
    timeout 60 strace -f -c -o "$ART/firefox-headless-strace-c.txt" \
        env MOZ_HEADLESS=1 "$BUNDLE/firefox" --headless \
        --screenshot "$ART/firefox-headless.png" about:blank \
        >"$ART/firefox-headless.log" 2>&1 || true
    awk 'NR>2 && $NF ~ /^[a-z0-9_]+$/ && $NF != "total" && $1 != "------" {print $NF}' \
        "$ART/firefox-headless-strace-c.txt" | sort -u \
        > "$ART/firefox-headless-syscalls.txt"
else
    echo "strace not installed; skipping syscall count"
fi

echo "== dependency report =="
python3 "$HERE/firefox_deps.py" --json "$ART/firefox-deps.json" "$BUNDLE" \
    >"$ART/firefox-deps.out"

echo "wrote evidence to $ART"
