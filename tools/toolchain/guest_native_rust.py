#!/usr/bin/env python3
"""In-guest native-ABI Rust driver (runs inside FerrumOS).

Rust programs built by the SDK target ``x86_64-ferrum`` use the native
syscall ABI, just like ``ferrum-cc`` / ``ferrum-c++``: the result is a static
``ET_EXEC`` at ``0x10000400000`` with no interpreter, no dynamic segment and
no Linux syscall path.

``cargo -Z build-std`` needs the ``rust-src`` component and a registry, which
are host-only.  The target ``core``/``alloc``/``compiler_builtins`` rlibs are
therefore produced once by the host SDK build and staged as libraries under
``/disk/tc/native/rust``.  This driver only invokes the guest ``rustc`` and
the guest ``ld.lld``; it does not need cargo, rust-src or a host compiler.

Usage from the FerrumOS shell (through the Linux-ABI dash):

    linux /disk/bin/dash /disk/tc/wrap/ferrum-rustc -O \\
        -o /disk/tc/out/native-rust /disk/tc/native/src/native_hello.rs
    run /disk/tc/out/native-rust
"""

from __future__ import annotations

import os
import struct
import subprocess
import sys

TC = os.environ.get("FERRUM_TC_ROOT", "/disk/tc")
NATIVE = os.path.join(TC, "native")
RUST = os.path.join(NATIVE, "rust")
RUSTC = os.path.join(TC, "rust", "bin", "rustc")
LD_LLD = os.path.join(TC, "bin", "ld.lld")
OUT = os.path.join(TC, "out")
TARGET = os.path.join(RUST, "x86_64-ferrum.json")
SYSROOT = os.path.join(RUST, "sysroot")
FERRUM_RLIB = os.path.join(RUST, "libferrum.rlib")
CRT0 = os.path.join(RUST, "crt0-rust.o")
BUILTINS = os.path.join(TC, "lib", "clang", "18", "lib", "linux",
                        "libclang_rt.builtins-x86_64.a")
LIBC = os.path.join(NATIVE, "lib", "libferrumc.a")
SCRIPT = os.path.join(NATIVE, "lib", "ferrum.ld")
IMAGE_BASE = 0x10000400000


class Fail(Exception):
    pass


def need(path: str, what: str) -> None:
    if not os.path.exists(path):
        raise Fail(f"missing {what}: {path}")


def run(cmd: list[str], what: str, env: dict | None = None) -> None:
    # Inherit stdio: CPython pipe capture is unreliable on the current Linux
    # ABI (BufferedReader.read() can return None).
    proc = subprocess.run(cmd, env=env)
    if proc.returncode != 0:
        raise Fail(f"{what} failed (exit {proc.returncode})")


def check_elf(path: str) -> None:
    with open(path, "rb") as fh:
        data = fh.read(64)
    if len(data) < 64 or data[:4] != b"\x7fELF" or data[4] != 2:
        raise Fail(f"{path}: not an ELF64 image")
    e_type, e_machine, _ver, e_entry, e_phoff, _shoff, _flags, _ehsize, \
        e_phentsize, e_phnum, _shentsize, _shnum, _shstrndx = \
        struct.unpack_from("<HHIQQQIHHHHHH", data, 16)
    if e_type != 2 or e_machine != 62:
        raise Fail(f"{path}: not a static ET_EXEC x86_64 image")
    if e_entry != IMAGE_BASE:
        raise Fail(f"{path}: entry {e_entry:#x} is not {IMAGE_BASE:#x}")
    # Read program headers; reject any dynamic/interpreter surface.
    with open(path, "rb") as fh:
        fh.seek(e_phoff)
        phdrs = fh.read(e_phnum * e_phentsize)
    for i in range(e_phnum):
        off = i * e_phentsize
        p_type = struct.unpack_from("<I", phdrs, off)[0]
        if p_type in (2, 3):
            raise Fail(f"{path}: PT_INTERP/PT_DYNAMIC present")


def main(argv: list[str]) -> int:
    args = list(argv[1:])
    output = None
    opt = "2"
    extra: list[str] = []
    inputs: list[str] = []
    i = 0
    while i < len(args):
        a = args[i]
        if a in ("-o", "--output"):
            i += 1
            if i >= len(args):
                raise Fail("-o requires a path")
            output = args[i]
        elif a in ("-O",):
            opt = "2"
        elif a.startswith("-C"):
            if a == "-C":
                i += 1
                if i < len(args):
                    extra.append(args[i])
            else:
                extra.append(a[2:])
        elif a == "-g":
            extra.append("debuginfo=1")
        elif a in ("--version", "-V"):
            run([RUSTC, "--version"], "rustc --version")
            return 0
        elif a.startswith("-"):
            raise Fail(f"unsupported flag {a}")
        else:
            inputs.append(a)
        i += 1
    if output is None:
        raise Fail("-o is required")
    if len(inputs) != 1:
        raise Fail("exactly one .rs input is required")
    for path, what in ((RUSTC, "guest rustc"), (LD_LLD, "ld.lld"),
                       (TARGET, "x86_64-ferrum target"), (SYSROOT, "target sysroot"),
                       (FERRUM_RLIB, "ferrum rlib"), (CRT0, "crt0-rust.o"),
                       (BUILTINS, "compiler-rt builtins"), (LIBC, "libferrumc.a"),
                       (SCRIPT, "ferrum.ld")):
        need(path, what)
    os.makedirs(OUT, exist_ok=True)

    env = dict(os.environ)
    env["RUSTC_BOOTSTRAP"] = "1"
    cmd = [
        RUSTC, "--edition", "2021",
        "--target", TARGET,
        "-Z", "unstable-options",
        "--sysroot", SYSROOT,
        "--crate-name", "ferrum_program",
        "--crate-type", "bin",
        "--extern", f"ferrum={FERRUM_RLIB}",
        "-L", f"dependency={RUST}",
        "-C", f"opt-level={opt}",
        "-C", "panic=abort",
        "-C", "relocation-model=static",
        "-C", "code-model=large",
        "-C", "no-redzone=yes",
        "-C", "embed-bitcode=no",
        "-C", "codegen-units=1",
        "-C", f"linker={LD_LLD}",
        "-C", f"link-arg=-T{SCRIPT}",
        "-C", "link-arg=-nostdlib",
        "-C", "link-arg=--build-id=none",
        "-C", "link-arg=-static",
        "-C", "link-arg=-znoexecstack",
        "-C", f"link-arg={CRT0}",
        "-C", f"link-arg={BUILTINS}",
        "-C", f"link-arg={LIBC}",
    ]
    for flag in extra:
        cmd += ["-C", flag]
    cmd += ["-o", output, inputs[0]]
    run(cmd, "rustc link", env)
    os.chmod(output, 0o755)
    check_elf(output)
    print(f"ferrum-rustc: {output} static native ET_EXEC "
          f"entry={IMAGE_BASE:#x}")
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main(sys.argv))
    except Fail as exc:
        print(f"ferrum-rustc: {exc}", file=sys.stderr)
        sys.exit(1)
