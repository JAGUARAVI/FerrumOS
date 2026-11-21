#!/bin/sh
# Build and inspect the tiny static Linux x86_64 ELF fixture.
#
# Host-side only: as/ld produce the file, readelf parses it, and the *host*
# Linux kernel executes it as a validity check.  Nothing here boots FerrumOS
# or uses a VM/QEMU.
set -eu

HERE=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
ROOT=$(CDPATH= cd -- "$HERE/.." && pwd)
ART="$HERE/artifacts"
mkdir -p "$ART"

AS=${AS:-as}
LD=${LD:-ld}
READELF=${READELF:-readelf}
FILE=${FILE:-file}

echo "== assembling =="
"$AS" --64 -o "$ART/linux_hello.o" "$HERE/linux_hello.S"

echo "== linking at 0x400000 =="
"$LD" -nostdlib -static -no-pie -T "$HERE/linux_hello.ld" \
    -o "$ART/linux-hello" "$ART/linux_hello.o"

echo "== file =="
"$FILE" "$ART/linux-hello"

echo "== ELF header =="
"$READELF" -h "$ART/linux-hello"

echo "== program headers =="
"$READELF" -lW "$ART/linux-hello" | tee "$ART/fixture-readelf.txt"

echo "== symbols =="
nm -n "$ART/linux-hello" | tee "$ART/fixture-nm.txt"

echo "== dynamic section (must be absent) =="
if "$READELF" -d "$ART/linux-hello" 2>&1 | grep -q 'There is no dynamic section'; then
    echo "no dynamic section: OK"
else
    echo "unexpected dynamic section" >&2
    exit 1
fi

echo "== host execution (validity check, not FerrumOS) =="
set +e
OUT=$("$ART/linux-hello" 2>&1)
RC=$?
set -e
printf '%s\n' "$OUT"
echo "host exit status: $RC"
[ "$RC" -eq 0 ] || { echo "fixture exited nonzero" >&2; exit 1; }
printf '%s\n' "$OUT" | grep -q 'static Linux ELF at 0x400000' || {
    echo "expected message missing" >&2
    exit 1
}

# Extract the load addresses so the test/docs can quote them.
echo "== load ranges =="
"$READELF" -lW "$ART/linux-hello" | awk '/^  LOAD/ {print "LOAD off=" $2 " vaddr=" $3 " filesz=" $5 " memsz=" $6 " flags=" $7}'

echo "fixture build: OK ($ART/linux-hello)"
