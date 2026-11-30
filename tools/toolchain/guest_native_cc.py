#!/usr/bin/env python3
"""In-guest native-ABI C/C++ driver (runs inside FerrumOS).

This is the compiler-facing half of the in-guest toolchain volume: it takes
C, C++ or assembly sources and produces a static native-ABI FerrumOS
executable at ``0x10000400000`` using the Clang 18 in ``/disk/tc/bin`` and
the musl 1.2.5 + libc++ 18 runtime staged under ``/disk/tc/native``.  No
Linux ABI, dynamic loader, PT_INTERP or host compiler is involved in the
produced image.

Usage from the FerrumOS shell (through the Linux-ABI dash):

    linux /disk/bin/dash /disk/tc/wrap/ferrum-cc hello.c -o /disk/tc/out/hello
    run /disk/tc/out/hello

Ordinary compiler flags are passed through to Clang.  The driver owns the
native contract: it always compiles freestanding/large-code-model/non-PIE,
selects the SDK linker script (with PT_TLS when a translation unit defines
TLS), links the musl and libc++ archives in a group, and validates the
resulting ELF before returning success.
"""

from __future__ import annotations

import os
import struct
import subprocess
import sys

TC = os.environ.get("FERRUM_TC_ROOT", "/disk/tc")
NATIVE = os.environ.get("FERRUM_NATIVE_ROOT",
                        os.path.join(TC, "native"))
OUT = os.path.join(TC, "out")
CLANG = os.path.join(TC, "bin", "clang")
BUILTINS = os.path.join(TC, "lib", "clang", "18", "lib", "linux",
                        "libclang_rt.builtins-x86_64.a")
TARGET = "x86_64-unknown-none"
IMAGE_BASE = 0x10000400000

BASE = [
    f"--target={TARGET}",
    "-ffreestanding",
    "-fno-builtin",
    "-fno-stack-protector",
    "-fno-pic",
    "-fno-pie",
    "-mno-red-zone",
    "-mcmodel=large",
    "-fno-omit-frame-pointer",
    "-pthread",
    "-O2",
    "-D_GNU_SOURCE",
]
CXX = [
    "-nostdinc++",
    "-D_LIBCPP_HAS_MUSL_LIBC",
    "-isystem", os.path.join(NATIVE, "cxx", "include"),
    "-isystem", os.path.join(NATIVE, "libcxx", "include"),
    "-isystem", os.path.join(NATIVE, "include"),
    "-fexceptions",
    "-frtti",
]
# Link directly with ld.lld.  Clang's driver treats
# `--target=x86_64-unknown-none` as a bare-metal target and delegates the
# link to a host `gcc`, which does not exist in the guest; invoking ld.lld
# with the SDK script is both simpler and exact.
LD_LLD = os.path.join(TC, "bin", "ld.lld")

# Flags that make no sense for a static native image (they would either
# produce a dynamic object or re-enable a host startup path).  Reject them
# loudly rather than silently producing a non-native ELF.
REJECT = (
    "-shared", "-dynamic", "-fpic", "-fPIC", "-fpie", "-fPIE",
    "-static-libgcc", "-static-libstdc++", "-rdynamic",
)


class Fail(Exception):
    pass


def run(cmd: list[str], what: str) -> None:
    # Do not capture stdout/stderr: CPython's text-mode communicate() path
    # over a captured pipe is not reliable on the current FerrumOS Linux ABI
    # (BufferedReader.read() can yield None).  Inheriting the serial console
    # keeps the compiler diagnostics visible and the exit status exact.
    proc = subprocess.run(cmd)
    if proc.returncode != 0:
        raise Fail(f"{what} failed (exit {proc.returncode})")


def crt0() -> str:
    obj = os.path.join(OUT, "crt0-native.o")
    src = os.path.join(NATIVE, "crt0.S")
    if (not os.path.exists(obj) or
            (os.path.exists(src) and os.path.getmtime(src) > os.path.getmtime(obj))):
        os.makedirs(OUT, exist_ok=True)
        run([CLANG, f"--target={TARGET}", "-ffreestanding", "-fno-builtin",
             "-fno-stack-protector", "-fno-pic", "-fno-pie", "-mno-red-zone",
             "-mcmodel=large", "-O2", "-c", src, "-o", obj], "assemble crt0.S")
    return obj


def elf_info(path: str) -> dict:
    """Read the ELF64 header and section names; no external tools."""
    with open(path, "rb") as fh:
        data = fh.read()
    if len(data) < 64 or data[:4] != b"\x7fELF" or data[4] != 2:
        raise Fail(f"{path}: not an ELF64 image")
    (e_type, e_machine, _ver, e_entry, e_phoff, e_shoff, _flags,
     _ehsize, e_phentsize, e_phnum, e_shentsize, e_shnum,
     e_shstrndx) = struct.unpack_from("<HHIQQQIHHHHHH", data, 16)
    sections = []
    if e_shoff and e_shnum:
        hdrs = []
        for i in range(e_shnum):
            off = e_shoff + i * e_shentsize
            sh_name, sh_type, _flags2, _addr, sh_offset, sh_size = \
                struct.unpack_from("<IIQQQQ", data, off)
            hdrs.append((sh_name, sh_type, sh_offset, sh_size))
        str_off, str_size = hdrs[e_shstrndx][2], hdrs[e_shstrndx][3]
        strtab = data[str_off:str_off + str_size]
        for name_off, sh_type, _off, _size in hdrs:
            end = strtab.find(b"\0", name_off)
            name = strtab[name_off:end if end >= 0 else None].decode(
                "ascii", "replace")
            sections.append((name, sh_type))
    return {"type": e_type, "machine": e_machine, "entry": e_entry,
            "phoff": e_phoff, "phnum": e_phnum, "phentsize": e_phentsize,
            "sections": sections, "size": len(data)}


def has_tls(paths: list[str]) -> bool:
    for path in paths:
        try:
            info = elf_info(path)
        except (Fail, OSError, struct.error):
            continue
        for name, _ty in info["sections"]:
            if name in (".tdata", ".tbss") or name.startswith((".tdata.",
                                                               ".tbss.")):
                return True
    return False


def elf_shape(path: str, objects: list[str]) -> None:
    """Reject a produced image that is not the static native-ABI shape."""
    info = elf_info(path)
    with open(path, "rb") as fh:
        data = fh.read()
    if info["type"] != 2 or info["machine"] != 62:
        raise Fail(f"{path}: not a static ET_EXEC x86_64 image")
    if info["entry"] != IMAGE_BASE:
        raise Fail(f"{path}: entry {info['entry']:#x} is not {IMAGE_BASE:#x}")
    tls = has_tls(objects)
    have_tls = False
    for i in range(info["phnum"]):
        off = info["phoff"] + i * info["phentsize"]
        p_type, _p_flags, _p_off, _p_vaddr, _p_paddr, _p_filesz, \
            _p_memsz, _p_align = struct.unpack_from("<IIQQQQQQ", data, off)
        if p_type in (2, 3):
            raise Fail(f"{path}: PT_INTERP/PT_DYNAMIC present")
        if p_type == 7:
            have_tls = True
    if tls and not have_tls:
        raise Fail(f"{path}: TLS objects but no PT_TLS header")
    if data[4] != 2:
        raise Fail(f"{path}: not ELF64")


def main(argv: list[str]) -> int:
    prog = os.path.basename(argv[0])
    args = list(argv[1:])
    if "--version" in args:
        os.execv(CLANG, [CLANG, "--version"])
    cxx = prog.endswith("++") or "--cxx" in args
    args = [a for a in args if a != "--cxx"]

    output = None
    compile_only = False
    includes: list[str] = []
    defines: list[str] = []
    libdirs: list[str] = []
    libs: list[str] = []
    opt: list[str] = []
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
        elif a == "-c":
            compile_only = True
        elif a.startswith("-I"):
            if a == "-I":
                i += 1
                includes.append(args[i] if i < len(args) else "")
            else:
                includes.append(a[2:])
        elif a.startswith("-D"):
            if a == "-D":
                i += 1
                defines.append(args[i] if i < len(args) else "")
            else:
                defines.append(a[2:])
        elif a.startswith("-L"):
            if a == "-L":
                i += 1
                libdirs.append(args[i] if i < len(args) else "")
            else:
                libdirs.append(a[2:])
        elif a.startswith("-l"):
            libs.append(a[2:] if a != "-l" else args[i + 1])
            if a == "-l":
                i += 1
        elif a in REJECT or any(a.startswith(r + "=") for r in REJECT):
            raise Fail(f"{a} is incompatible with the static native ABI")
        elif a.startswith("-O"):
            opt.append(a)
        elif a in ("-g", "-g1", "-g2", "-g3", "-ggdb"):
            extra.append(a)
        elif a.startswith("-std="):
            extra.append(a)
        elif a in ("-pthread", "-Werror", "-Wall", "-Wextra", "-Wpedantic",
                   "-Wno-unused-parameter", "-fno-strict-aliasing",
                   "-fwrapv", "-fno-common"):
            extra.append(a)
        elif a.startswith("-W") and not a.startswith("-Wl,"):
            extra.append(a)
        elif a.startswith("-f") and not a.startswith("-fuse-ld"):
            extra.append(a)
        elif a.startswith("-m") and not a.startswith("-mcmodel"):
            extra.append(a)
        elif a.startswith("-"):
            extra.append(a)
        else:
            inputs.append(a)
        i += 1

    if not os.path.exists(CLANG):
        raise Fail(f"missing in-guest clang: {CLANG}")
    if not os.path.exists(BUILTINS):
        raise Fail(f"missing compiler-rt builtins: {BUILTINS}")
    os.makedirs(OUT, exist_ok=True)

    flags = list(BASE) + includes + defines + opt + extra
    objects: list[str] = []
    sources: list[str] = []
    for path in inputs:
        if path.endswith((".o", ".a")):
            objects.append(path)
        else:
            sources.append(path)
    if not sources and not objects:
        raise Fail("no input files")

    cxx = cxx or any(s.endswith((".cpp", ".cc", ".cxx", ".C")) for s in sources)
    if cxx:
        flags += CXX
    else:
        flags += ["-nostdinc", "-isystem", os.path.join(NATIVE, "include")]

    for src in sources:
        if not os.path.exists(src):
            raise Fail(f"missing input {src}")
        stem = os.path.splitext(os.path.basename(src))[0]
        obj = os.path.join(OUT, f"{stem}-native.o")
        cmd = [CLANG] + flags
        if src.endswith((".s", ".S")):
            cmd += ["-c", src, "-o", obj]
        else:
            cmd += ["-c", src, "-o", obj]
        run(cmd, f"compile {src}")
        objects.append(obj)

    if compile_only:
        if output and len(objects) == 1:
            with open(objects[0], "rb") as src, open(output, "wb") as dst:
                dst.write(src.read())
        return 0

    if not output:
        raise Fail("an output path is required (-o ELF)")

    if not os.path.exists(LD_LLD):
        raise Fail(f"missing in-guest ld.lld: {LD_LLD}")
    script = "ferrum-tls.ld" if (cxx or has_tls(objects)) else "ferrum.ld"
    cmd = [LD_LLD, "-static", "-z", "noexecstack", "--build-id=none",
           "--defsym=_DYNAMIC=0",
           "--script=" + os.path.join(NATIVE, "lib", script), crt0()]
    cmd += objects
    for d in libdirs:
        cmd.append(f"-L{d}")
    for name in libs:
        cmd.append(f"-l{name}")
    group = []
    if cxx:
        group += [os.path.join(NATIVE, "lib", "libc++.a"),
                  os.path.join(NATIVE, "lib", "libc++abi.a"),
                  os.path.join(NATIVE, "lib", "libunwind.a")]
    group.append(os.path.join(NATIVE, "lib", "libc.a"))
    cmd += ["--start-group"] + group + ["--end-group", BUILTINS,
                                        "-o", output]
    run(cmd, "link")
    os.chmod(output, 0o755)
    elf_shape(output, objects)
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main(sys.argv))
    except Fail as exc:
        print(f"ferrum-cc: {exc}", file=sys.stderr)
        sys.exit(1)
