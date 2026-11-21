#!/usr/bin/env bash
# Smoke-test every user program against the emulated kernel ABI.
#
#   ./user/tests/smoke.sh
#
# Requires the harness in this directory (ptrace-based) and a built initrd.
set -uo pipefail

cd "$(dirname "$0")/../.."
HARNESS="user/tests/run_user_elf.py"
INITRD="build/initrd.img"

if [ ! -f "$INITRD" ]; then
    echo "error: $INITRD missing; run user/build.sh && python3 tools/mkinitrd.py" >&2
    exit 1
fi

pass=0
fail=0

check() {
    local name="$1" want_rc="$2" want_out="$3"
    shift 3
    local out rc
    out="$(timeout 120 python3 "$HARNESS" --initrd "$INITRD" --name "/bin/$name" "$@" 2>/dev/null)"
    rc=$?
    if [ "$rc" -ne "$want_rc" ]; then
        echo "  $name: FAIL (exit $rc, want $want_rc)"
        printf '%s\n' "$out" | sed 's/^/      /'
        fail=$((fail + 1))
        return
    fi
    if [ -n "$want_out" ] && ! printf '%s' "$out" | grep -qF -- "$want_out"; then
        echo "  $name: FAIL (missing output: $want_out)"
        printf '%s\n' "$out" | sed 's/^/      /'
        fail=$((fail + 1))
        return
    fi
    echo "  $name: ok"
    pass=$((pass + 1))
}

echo "user smoke tests"
check hello   0 "hello from userland, pid="
check hello   0 "hello: done" alpha beta
check bench   0 "BENCH OK"
check files   0 "files: done"
check crash   1 "crash: faulting now"

# spin never exits: require two ticks within a short window, then kill it.
out="$(timeout 5 python3 "$HARNESS" --initrd "$INITRD" --name /bin/spin 2>/dev/null | head -2)"
if printf '%s' "$out" | grep -q "spin: pid=" && [ "$(printf '%s\n' "$out" | grep -c 'tick=')" -ge 2 ]; then
    echo "  spin: ok (never exits)"
    pass=$((pass + 1))
else
    echo "  spin: FAIL"
    printf '%s\n' "$out" | sed 's/^/      /'
    fail=$((fail + 1))
fi

echo "smoke: $pass passed, $fail failed"
[ "$fail" -eq 0 ]
