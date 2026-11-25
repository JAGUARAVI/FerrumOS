#!/usr/bin/env python3
"""Compile the native SDK samples into build/user/ so the default image ships them.

`user/build.sh` owns `build/user` and `mkinitrd.py` packs every `*.elf` there
into `/bin`, so a sample written with the SDK's own drivers becomes a normal
first-class FerrumOS program.  That matters for two reasons:

  * the C/C++/Rust toolchain is exercised by the *product* build, not only by
    the host-side `make test-sdk` gate, so a regression breaks `make` instead
    of hiding behind a separate target;
  * a developer can run `sdk-hello`, `sdk-fileio`, `sdk-cxx`, `sdk-rust` and
    `sdk-tls` on the running system, which is the honest end-to-end proof that
    the emitted ELFs are native-ABI FerrumOS binaries.

Every output goes through `elfguard.py --scan`, so anything that is not a
static native ET_EXEC (an interpreter, a NEEDED entry, a Linux syscall) fails
the build here rather than at boot.
"""
from __future__ import annotations

import os
import shutil
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
SDK = os.path.join(ROOT, "tools", "ferrum-sdk")
OUT = os.path.join(ROOT, "build", "user")
GUARD = os.path.join(SDK, "elfguard.py")

# (sample source, installed program name).  The name becomes /bin/<name>, so
# keep the sdk- prefix: these are samples, not promised system utilities.
SAMPLES = [
    ("samples/hello.c", "sdk-hello"),
    ("samples/fileio.c", "sdk-fileio"),
    ("samples/alloc.c", "sdk-alloc"),
    ("samples/cxx.cpp", "sdk-cxx"),
    ("samples/tls.c", "sdk-tls"),
    ("samples/rust.rs", "sdk-rust"),
    ("samples/rust-tls.rs", "sdk-rust-tls"),
]


def driver_for(src: str) -> str:
    if src.endswith(".cpp"):
        return os.path.join(SDK, "ferrum-c++")
    if src.endswith(".rs"):
        return os.path.join(SDK, "ferrum-rustc")
    return os.path.join(SDK, "ferrum-cc")


def main() -> int:
    if not os.path.isdir(OUT):
        print(f"sdk-samples: {OUT} missing; run ./user/build.sh first",
              file=sys.stderr)
        return 2
    if not os.path.isdir(os.path.join(SDK, "sysroot")):
        print("sdk-samples: sysroot missing; run tools/ferrum-sdk/install.sh",
              file=sys.stderr)
        return 2

    built = 0
    for rel, name in SAMPLES:
        src = os.path.join(SDK, rel)
        if not os.path.isfile(src):
            print(f"sdk-samples: missing {rel}", file=sys.stderr)
            return 2
        dst = os.path.join(OUT, name + ".elf")
        r = subprocess.run([driver_for(src), src, "-o", dst],
                           capture_output=True, text=True, cwd=ROOT)
        if r.returncode != 0:
            print(f"sdk-samples: {rel} failed:\n{r.stdout}{r.stderr}",
                  file=sys.stderr)
            return 1
        # ELF guard: static native ET_EXEC, no interpreter/dynamic section,
        # every syscall inside the SDK stubs.
        g = subprocess.run([sys.executable, GUARD, "--scan", dst],
                           capture_output=True, text=True, cwd=ROOT)
        if g.returncode != 0:
            print(f"sdk-samples: {name} failed the ELF guard:\n"
                  f"{g.stdout}{g.stderr}", file=sys.stderr)
            return 1
        built += 1

    print(f"sdk-samples: {built} native programs -> {OUT} "
          f"({', '.join(n for _r, n in SAMPLES)})")
    return 0


if __name__ == "__main__":
    sys.exit(main())
