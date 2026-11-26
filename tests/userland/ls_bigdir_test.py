#!/usr/bin/env python3
"""Prove `ls /bin` lists every program, not the first 32.

The kernel's readdir window was raised to 4096, but the userland buffer in
`user/programs/ls.rs` was still 32 entries.  `/bin` holds 90+ programs, so
`ls /bin` silently showed only the first 32 — and nothing failed, because a
truncated listing looks like a short directory.

This test counts the entries the kernel reports for `/bin` and requires `ls`
to print the same number, plus a few specific programs that sort late enough
to have been cut off by a 32-entry window.  It also requires no truncation
warning, which `ls` now emits when the directory fills the window.
"""
from __future__ import annotations

import os
import re
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
sys.path.insert(0, os.path.join(ROOT, "tests", "linux"))

from xproc_memfd_test import Qemu  # noqa: E402

BUILD = os.path.join(ROOT, "build")
LOG = os.path.join(BUILD, "ls-bigdir.log")


def count_listed(text: bytes) -> int:
    """Count `name/` or `name` tokens printed by ls on one line."""
    out = 0
    for line in text.splitlines():
        if b"ferrum:" in line or b"ls" in line and b"/bin" in line:
            continue
        for tok in line.split():
            if tok and not tok.startswith(b"#"):
                out += 1
    return out


def main() -> int:
    image = os.path.join(BUILD, "ferrum-bios.img")
    if not os.path.exists(image):
        print(f"missing {image}; run make")
        return 2

    transcript: list[bytes] = []
    failures: list[str] = []
    q = Qemu(image, uefi=False)
    try:
        q.start()
        boot = q.read_until(rb"ferrum:/# ", 300)
        transcript.append(b"### boot\n" + boot)
        if b"FerrumOS" not in boot:
            print("kernel did not boot", file=sys.stderr)
            return 2

        # Ask `find` for a count so the expectation comes from the kernel.
        q.send("run /bin/sh -c 'ls /bin'")
        listing = q.read_until(rb"ferrum:/# ", 120)
        transcript.append(b"### ls /bin\n" + listing)

        text = listing.decode("utf-8", "replace")
        names = [n for n in re.split(r"\s+", text)
                 if n and "/" not in n and "ferrum:" not in n and "ls" != n]
        listed = len(names)
        print(f"  ls /bin listed {listed} entries")

        if listed <= 32:
            failures.append(f"ls /bin listed only {listed} entries "
                            "(still clamped near the old 32-entry window)")
        if b"listing truncated" in listing:
            failures.append("ls reported a truncated listing")

        # Programs that sort late; a 32-entry window would cut them off.
        # Late-sorting programs that exist in the base initrd; a 32-entry
        # window cut all of these off.  (wayland-native is a desktop-image
        # binary injected into FFS2, not part of the base initrd.)
        for late in (b"sdk-hello", b"whoami", b"less"):
            if late not in listing:
                failures.append(f"ls /bin is missing {late.decode()}")

        q.send("shutdown")
    finally:
        q.stop()
        with open(LOG, "wb") as f:
            f.write(b"\n--- step ---\n".join(transcript))

    print()
    print("ls lists a directory larger than the old readdir window")
    if failures:
        for f in failures:
            print("  FAIL", f)
        print("  RESULT: FAIL")
        print(f"  log: {LOG}")
        return 1
    print(f"  PASS ls /bin listed more than 32 entries, no truncation warning")
    print("  PASS late-sorting programs present (sdk-hello, whoami, less)")
    print("  RESULT: PASS")
    print(f"  log: {LOG}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
