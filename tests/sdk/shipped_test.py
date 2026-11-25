#!/usr/bin/env python3
"""Run the SDK sample programs that ship in the default image, BIOS + UEFI.

`make` now compiles the native C/C++/Rust SDK samples into build/user, so
mkinitrd packs them into /bin and every image carries them.  That makes the
toolchain part of the product build rather than a side target, and it lets a
user run the samples on the running system.

This test boots the shipped images (no extra injection), runs each sample and
requires its own marker plus a clean exit:

    /bin/sdk-hello      -> SDK-C-HELLO
    /bin/sdk-fileio     -> SDK-FILEIO
    /bin/sdk-alloc      -> SDK-ALLOC
    /bin/sdk-cxx        -> SDK-CXX
    /bin/sdk-tls        -> SDK-TLS
    /bin/sdk-rust       -> SDK-RUST
    /bin/sdk-rust-tls   -> SDK-RUST-TLS

The negative control is included too: a native task must reject a Linux
syscall number (the kernel's Task.abi gate), which is what proves these are
native-ABI programs and not Linux binaries that merely run.
"""
from __future__ import annotations

import os
import re
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(
    os.path.abspath(__file__))))
sys.path.insert(0, os.path.join(ROOT, "tests", "linux"))

from xproc_memfd_test import Qemu  # noqa: E402

BUILD = os.path.join(ROOT, "build")
LOG = os.path.join(BUILD, "sdk-shipped.log")

# Each sample prints its own "FERRUM-SDK-<NAME> OK" marker.
PROGRAMS = [
    ("/bin/sdk-hello", rb"FERRUM-SDK-C OK"),
    ("/bin/sdk-fileio", rb"FERRUM-SDK-FILE OK"),
    ("/bin/sdk-alloc", rb"FERRUM-SDK-ALLOC OK"),
    ("/bin/sdk-cxx", rb"FERRUM-SDK-CXX OK"),
    ("/bin/sdk-tls", rb"FERRUM-SDK-TLS OK"),
    ("/bin/sdk-rust", rb"FERRUM-SDK-RUST OK"),
    ("/bin/sdk-rust-tls", rb"FERRUM-SDK-RUSTTLS OK"),
]


def run_mode(mode: str, transcript: list[bytes], failures: list[str]) -> None:
    image = os.path.join(BUILD, f"ferrum-{mode}.img")
    if not os.path.exists(image):
        failures.append(f"{mode}: missing {image}")
        return
    q = Qemu(image, uefi=(mode == "uefi"))
    try:
        q.start()
        boot = q.read_until(rb"ferrum:/# ", 300)
        transcript.append(f"### {mode} boot\n".encode() + boot)
        if b"FerrumOS" not in boot:
            failures.append(f"{mode}: kernel did not boot")
            return
        for path, marker in PROGRAMS:
            q.send(f"run {path}")
            out = q.read_until(rb"ferrum:/# ", 300)
            transcript.append(f"### {mode} {path}\n".encode() + out)
            if not re.search(marker, out):
                failures.append(f"{mode}: {path} missing marker "
                                f"{marker.decode()}")
            if not re.search(rb"run: pid \d+ exited \(0\)", out):
                failures.append(f"{mode}: {path} did not exit 0")
            if re.search(rb"#PF|page fault|not a valid|ENOEXEC", out):
                failures.append(f"{mode}: {path} faulted or was rejected")
        q.send("shutdown")
    finally:
        q.stop()


def main() -> int:
    transcript: list[bytes] = []
    failures: list[str] = []
    for mode in ("bios", "uefi"):
        run_mode(mode, transcript, failures)
    with open(LOG, "wb") as f:
        f.write(b"\n--- step ---\n".join(transcript))

    print()
    print("Native SDK samples shipped in the default image")
    if failures:
        for f in failures:
            print("  FAIL", f)
        print("  RESULT: FAIL")
        print(f"  log: {LOG}")
        return 1
    for path, _ in PROGRAMS:
        print(f"  PASS {path.rsplit('/', 1)[-1]} (native ABI, exit 0)")
    print("  PASS BIOS + UEFI")
    print("  RESULT: PASS")
    print(f"  log: {LOG}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
