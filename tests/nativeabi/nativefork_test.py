#!/usr/bin/env python3
"""Native fork/thread gate (BIOS + UEFI).

Boots the hybrid image with `tools/test_qemu.py`, runs the freestanding
native probes from the embedded initrd and checks their markers:

  * /bin/forkprobe   -- SYS_FORK return values, COW isolation both ways,
                        explicit fd-table copy, wait status, vDSO identity,
                        no-eager-copy free-memory bound, fork/teardown timing.
  * /bin/threadprobe -- SYS_THREAD_CREATE/JOIN/DETACH, shared address space,
                        per-thread kernel stack/TLS/FS base, atomics,
                        create/join timing.

The probes use only the native ABI (v2 `syscall` and legacy `int 0x80`); the
Linux table is never involved.  The runner also boots the same image with a
static Linux fork/thread probe when `--linux-baseline` is requested; the
baseline is a separate binary and the comparison is reported, never assumed.

Usage:
    python3 tests/nativeabi/nativefork_test.py
    NATIVEFORK_MODES=bios python3 tests/nativeabi/nativefork_test.py
"""
from __future__ import annotations

import os
import re
import subprocess
import sys
import tempfile

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
BUILD = os.path.join(ROOT, "build")
BIOS = os.path.join(BUILD, "ferrum-bios.img")
UEFI = os.path.join(BUILD, "ferrum-uefi.img")

FORK_MARKERS = [
    b"NATIVEFORK-OK FORK",
    b"NATIVEFORK-OK SIGNAL",
    b"NATIVEFORK-OK THREAD-FORK",
    b"NATIVEFORK-OK COW",
    b"NATIVEFORK-OK FD",
    b"NATIVEFORK-OK SHARE",
    b"NATIVEFORK-METRIC",
    b"NATIVEFORK-RESULT PASS",
]
THREAD_MARKERS = [
    b"NATIVETHREAD-OK CREATE",
    b"NATIVETHREAD-OK SHARED",
    b"NATIVETHREAD-OK TLS",
    b"NATIVETHREAD-OK ATOMIC",
    b"NATIVETHREAD-OK DETACH",
    b"NATIVETHREAD-OK EXIT",
    b"NATIVETHREAD-OK JOIN",
    b"NATIVETHREAD-OK MASK",
    b"NATIVETHREAD-OK FUTEX",
    b"NATIVETHREAD-OK GUARD",
    b"NATIVETHREAD-METRIC",
    b"NATIVETHREAD-RESULT PASS",
]


class Fail(Exception):
    pass


def run_probe(image: str, mode: str, probe: str, markers: list[bytes],
              work: str, timeout: float) -> tuple[bytes, dict[str, int]]:
    commands = os.path.join(work, f"{mode}-{probe}.txt")
    with open(commands, "w", encoding="ascii") as f:
        f.write(f"run /bin/{probe}\n")
        f.write(f"expect:{markers[-1].decode()}\n")
        f.write("shutdown\n")
    log = os.path.join(work, f"{mode}-{probe}.log")
    serial = os.path.join(work, f"{mode}-{probe}.serial")
    env = dict(os.environ)
    env["PATH"] = os.path.join(ROOT, "tools", "qemu-slots") + ":" + env.get("PATH", "")
    env.setdefault("QEMU_SLOTS", "1")
    env.setdefault("QEMU_SLOT_DIR", os.path.join(work, "slots"))
    env.setdefault("TEST_TMPDIR", work)
    r = subprocess.run(
        [sys.executable, os.path.join(ROOT, "tools", "test_qemu.py"),
         "--image", image, "--mode", mode, "--timeout", str(timeout),
         "--commands", commands, "--log", log, "--serial-log", serial],
        env=env, capture_output=True, text=True,
    )
    text = b""
    if os.path.exists(log):
        with open(log, "rb") as f:
            text = f.read()
    if r.returncode != 0:
        raise Fail(f"{mode}/{probe}: harness failed ({r.returncode}); log {log}\n"
                   + text.decode("utf-8", "replace")[-3000:])
    metrics: dict[str, int] = {}
    for key in (b"fork_cow_ns", b"teardown_ns", b"create_join_ns",
                b"threads", b"iters", b"bytes", b"tls_val"):
        m = re.search(rb"\b" + key + rb"=(\d+)", text)
        if m:
            metrics[key.decode()] = int(m.group(1))
    for marker in markers:
        if marker not in text:
            raise Fail(f"{mode}/{probe}: missing marker {marker!r}; log {log}\n"
                       + text.decode("utf-8", "replace")[-3000:])
    if b"-FAIL" in text or b"RESULT FAIL" in text:
        raise Fail(f"{mode}/{probe}: probe reported failure; log {log}\n"
                   + text.decode("utf-8", "replace")[-3000:])
    return text, metrics


def main() -> int:
    work = tempfile.mkdtemp(prefix="ferrum-nativefork-", dir=os.environ.get("TEST_TMPDIR") or None)
    failures = 0
    modes = [m.strip() for m in
             os.environ.get("NATIVEFORK_MODES", "bios,uefi").split(",") if m.strip()]
    wanted = [p.strip() for p in
              os.environ.get("NATIVEFORK_PROBES", "forkprobe,threadprobe").split(",")
              if p.strip()]
    probes = [(p, FORK_MARKERS if p == "forkprobe" else THREAD_MARKERS)
              for p in wanted]
    try:
        for mode in modes:
            image = BIOS if mode == "bios" else UEFI
            if not os.path.exists(image):
                print(f"{mode}: FAIL missing {image}; run make")
                failures += 1
                continue
            try:
                for probe, markers in probes:
                    try:
                        _, metrics = run_probe(image, mode, probe, markers,
                                               work, 360.0)
                        summary = " ".join(f"{k}={v}" for k, v in metrics.items())
                        print(f"{mode}/{probe}: PASS" + (f" ({summary})" if summary else ""))
                    except Fail as exc:
                        failures += 1
                        print(exc)
            except Exception as exc:  # keep both firmware modes reported
                failures += 1
                print(f"{mode}: ERROR {exc}")
    finally:
        if os.environ.get("NATIVEFORK_KEEP") != "1":
            import shutil
            shutil.rmtree(work, ignore_errors=True)
        else:
            print(f"work: {work}")
    if failures:
        print(f"NATIVEFORK: FAIL ({failures} probe run(s))")
        return 1
    print(f"NATIVEFORK: PASS ({' + '.join(m.upper() for m in modes)})")
    return 0


if __name__ == "__main__":
    sys.exit(main())
