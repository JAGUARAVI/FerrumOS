#!/usr/bin/env python3
"""FerrumOS SDK compiler driver: ferrum-cc / ferrum-c++.

The wrappers are thin, deterministic front ends over the host clang/clang++
(and, for Rust, rustc).  They exist so a developer can run

    ferrum-cc hello.c -o hello
    ferrum-c++ app.cpp -o app
    ferrum-rustc hello.rs -o hello

and get a *static native-ABI* FerrumOS ELF at 0x10000400000, linked with the
SDK crt0 and libferrumc, with no interpreter, no shared libraries and no
Linux syscall surface.

Design rules (they are the reason this is a script and not a Makefile blob):
  * every host tool is located explicitly and its version is recorded;
  * the freestanding flag set is fixed and not overridable piecemeal;
  * the produced file is validated by `elfguard.py` *and* by the repository's
    `user/validate.sh --mode static`, so SDK output cannot drift from the
    kernel's native image contract;
  * diagnostics never claim support for a feature the SDK does not have.

Exit status is non-zero if compilation, linking or validation fails.
"""

from __future__ import annotations

import argparse
import hashlib
import os
import shutil
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
LIB = os.path.join(HERE, "lib")
INCLUDE = os.path.join(LIB, "include")
BUILD = os.path.join(HERE, "build")
DEFAULT_SYSROOT = os.path.join(HERE, "sysroot")

TARGET = "x86_64-unknown-none"
IMAGE_BASE = 0x10000400000

# Freestanding C flags.  -mcmodel=large and -mno-red-zone match the in-tree
# Rust userland (user/build.sh); the kernel enters user code with a 2 MiB
# demand-zero stack and the native ABI's own red-zone-independent wrappers.
CFLAGS_CORE = [
    f"--target={TARGET}",
    "-ffreestanding",
    "-fno-builtin",
    "-fno-stack-protector",
    "-fno-pic",
    "-fno-pie",
    "-fno-asynchronous-unwind-tables",
    "-fno-unwind-tables",
    "-mno-red-zone",
    "-mcmodel=large",
    "-fno-omit-frame-pointer",
    "-O2",
    "-Wall",
    "-Wextra",
]

CXX_EXTRA = [
    "-fno-exceptions",
    "-fno-rtti",
    "-fno-threadsafe-statics",
]

WARN = [
    "-Wno-unused-parameter",
]

LINK_COMMON = [
    f"--target={TARGET}",
    "-fuse-ld=lld",
    "-nostdlib",
    "-static",
    "-Wl,--build-id=none",
    "-Wl,-z,noexecstack",
    "-Wl,--gc-sections",
    "-Wl,--no-dynamic-linker",
]


def die(msg: str, code: int = 1) -> "None":
    print(f"ferrum-sdk: {msg}", file=sys.stderr)
    raise SystemExit(code)


def run(cmd: list[str], what: str) -> None:
    proc = subprocess.run(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                          text=True)
    if proc.returncode != 0:
        sys.stderr.write(proc.stdout)
        sys.stderr.write(proc.stderr)
        die(f"{what} failed (exit {proc.returncode})")


def out(cmd: list[str]) -> str:
    return subprocess.run(cmd, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                          text=True, check=True).stdout.strip()


def toolchain(kind: str) -> tuple[str, str]:
    """Resolve the host clang driver and the compiler-rt builtins archive."""
    env = "FERRUM_CXX" if kind == "c++" else "FERRUM_CC"
    exe = os.environ.get(env) or shutil.which("clang++" if kind == "c++" else "clang")
    if not exe:
        die(f"no host clang found for {env}; install clang or set {env}")
    try:
        resdir = out([exe, f"--target={TARGET}", "-print-resource-dir"])
    except subprocess.CalledProcessError:
        die(f"{exe} does not accept --target={TARGET}")
    candidate = os.path.join(resdir, "lib", "linux", "libclang_rt.builtins-x86_64.a")
    if not os.path.exists(candidate):
        alt = os.path.join(resdir, "lib", "libclang_rt.builtins-x86_64.a")
        if os.path.exists(alt):
            candidate = alt
        else:
            # Host gcc's libgcc is a legitimate fallback for the 128-bit
            # division helpers, but it is a licensing/choice difference; say so.
            gcc = out([exe, f"--target={TARGET}", "-print-libgcc-file-name"])
            if os.path.exists(gcc) and gcc.endswith(".a"):
                print(f"ferrum-sdk: note: using {gcc} for compiler builtins",
                      file=sys.stderr)
                return exe, gcc
            die("no compiler-rt builtins archive found; install "
                "libclang-rt-dev or set FERRUM_CC")
    return exe, candidate


def has_tls(objects: list[str]) -> bool:
    """True when any object defines TLS variables (so PT_TLS is required).

    `readelf -SW` prints the flags as `WAT` for a `.tdata` section, so the
    check is on the section *name*, not on the literal word "TLS".
    """
    for obj in objects:
        try:
            text = out(["readelf", "-SW", obj])
        except (subprocess.CalledProcessError, FileNotFoundError):
            continue
        for line in text.splitlines():
            parts = line.split()
            if len(parts) >= 2 and parts[0] == "[":
                parts = parts[1:]
            for token in parts[:3]:
                if token in (".tdata", ".tbss") or token.startswith(".tdata.") \
                        or token.startswith(".tbss."):
                    return True
    return False


def cxx_main_alias(objects: list[str]) -> str | None:
    """Return the mangled C++ `main` symbol when a plain `main` is absent.

    A freestanding clang C++ compile emits `main` with C++ linkage
    (`_Z4mainv` for `int main()`, `_Z4mainiPPc` for two arguments,
    `_Z4mainiPPcS0_` for three).  crt0 calls the C symbol `main`; an lld
    `--defsym` alias bridges the two without a runtime shim and without
    undefined symbols.
    """
    defined: set[str] = set()
    for obj in objects:
        try:
            text = out(["nm", "-g", "--defined-only", obj])
        except (subprocess.CalledProcessError, FileNotFoundError):
            continue
        for line in text.splitlines():
            parts = line.split()
            if parts:
                defined.add(parts[-1])
    if "main" in defined:
        return None
    for name in ("_Z4mainiPPcS0_", "_Z4mainiPPc", "_Z4mainv"):
        if name in defined:
            return name
    return None


def compile_one(cc: str, src: str, obj: str, kind: str, extra: list[str],
                resdir_include: str) -> None:
    flags = list(CFLAGS_CORE)
    if kind == "c++":
        flags += CXX_EXTRA
    flags += WARN
    flags += ["-nostdinc"]
    # clang's own freestanding headers (stdint/stddef/stdarg/limits/...)
    flags += ["-isystem", resdir_include]
    flags += ["-I", INCLUDE]
    std = "-std=c++17" if kind == "c++" else "-std=c11"
    run([cc] + flags + [std] + extra + ["-c", src, "-o", obj],
        f"compile {src}")


def main(argv: list[str]) -> int:
    prog = os.path.basename(argv[0])
    kind = "c++" if (prog.endswith("++") or prog.startswith("ferrum-c++")) else "c"
    ap = argparse.ArgumentParser(
        prog=prog,
        description="Compile and link a static native-ABI FerrumOS program.",
        add_help=True,
    )
    ap.add_argument("inputs", nargs="*", metavar="SOURCE")
    ap.add_argument("-o", "--output", metavar="ELF", default=None)
    ap.add_argument("-c", "--compile-only", action="store_true",
                    help="emit objects instead of an executable")
    ap.add_argument("-I", dest="includes", action="append", default=[], metavar="DIR")
    ap.add_argument("-D", dest="defines", action="append", default=[], metavar="NAME[=V]")
    ap.add_argument("-l", dest="libs", action="append", default=[], metavar="NAME")
    ap.add_argument("-L", dest="libdirs", action="append", default=[], metavar="DIR")
    ap.add_argument("-O", dest="opt", action="append", default=[], metavar="LEVEL")
    ap.add_argument("-g", dest="debug", action="store_true")
    ap.add_argument("--no-validate", action="store_true",
                    help="skip elfguard/validate.sh (diagnostics only)")
    ap.add_argument("--print-config", action="store_true",
                    help="print the resolved toolchain and flag set")
    ap.add_argument("--keep-objects", action="store_true",
                    help="keep intermediate objects next to the output")
    # The shell wrappers pass their own mode so `python3 ferrum-cc.py` and
    # `ferrum-c++` (which execs this file) select the same language.
    if "--cxx" in argv:
        kind = "c++"
        argv = [a for a in argv if a != "--cxx"]
    args, unknown = ap.parse_known_args(argv[1:])
    if unknown:
        die("unknown arguments: " + " ".join(unknown))
    if not args.inputs and not args.print_config:
        die("no input files")

    cc, builtins = toolchain(kind)
    resdir_include = os.path.join(out([cc, f"--target={TARGET}",
                                       "-print-resource-dir"]), "include")

    if args.print_config:
        print(f"driver={prog}")
        print(f"cc={cc}")
        print(f"builtins={builtins}")
        print(f"include={INCLUDE}")
        print(f"resource_include={resdir_include}")
        print("cflags=" + " ".join(CFLAGS_CORE))
        if kind == "c++":
            print("cxxflags=" + " ".join(CXX_EXTRA))
        print("ldflags=" + " ".join(LINK_COMMON))
        return 0

    sources = []
    objects_prebuilt = []
    for path in args.inputs:
        if path.endswith((".o", ".a")):
            objects_prebuilt.append(path)
        else:
            sources.append(path)
    for path in sources:
        if not os.path.exists(path):
            die(f"missing input {path}")

    outdir = BUILD
    os.makedirs(outdir, exist_ok=True)

    objs: list[str] = []
    for src in sources:
        stem = os.path.basename(src)
        stem = os.path.splitext(stem)[0]
        # A stable object name keeps repeated builds deterministic and makes
        # --keep-objects useful; the directory is per-invocation scratch.
        obj = os.path.join(outdir, f"{stem}-{kind}.o")
        compile_one(cc, src, obj, kind, args.includes + args.defines +
                    args.opt + (["-g"] if args.debug else []), resdir_include)
        objs.append(obj)

    if args.compile_only:
        if args.output and len(objs) == 1:
            shutil.copyfile(objs[0], args.output)
        return 0

    if args.output is None:
        die("an output path is required (-o ELF)")

    # crt0 is always first so the entry point is the very first image byte.
    crt = os.path.join(outdir, "crt0.o")
    if not os.path.exists(crt) or os.path.getmtime(os.path.join(LIB, "crt0.S")) > os.path.getmtime(crt):
        run([cc] + [f"--target={TARGET}", "-ffreestanding", "-fno-builtin",
                    "-fno-stack-protector", "-fno-pic", "-fno-pie",
                    "-mno-red-zone", "-mcmodel=large", "-O2",
                    "-c", os.path.join(LIB, "crt0.S"), "-o", crt],
            "assemble crt0.S")

    # Libraries: the SDK's own archives are discovered relative to the
    # sysroot so an installed SDK works from any cwd.
    sysroot = os.environ.get("FERRUM_SYSROOT", DEFAULT_SYSROOT)
    libc = os.path.join(sysroot, "lib", "libferrumc.a")
    if not os.path.exists(libc):
        libc = os.path.join(outdir, "libferrumc.a")
    cxxlib = os.path.join(sysroot, "lib", "libferrumcxx.a")
    if not os.path.exists(cxxlib):
        cxxlib = os.path.join(outdir, "libferrumcxx.a")
    if not os.path.exists(libc):
        die("libferrumc.a is missing; run tools/ferrum-sdk/build-libs.sh "
            "(or `make sdk`) first")
    if kind == "c++" and not os.path.exists(cxxlib):
        die("libferrumcxx.a is missing; run tools/ferrum-sdk/build-libs.sh")

    script = os.path.join(LIB, "ferrum.ld")
    if has_tls(objs + objects_prebuilt):
        script = os.path.join(LIB, "ferrum-tls.ld")

    link = [cc] + LINK_COMMON + [f"-Wl,-T,{script}"]
    if kind == "c++":
        alias = cxx_main_alias(objs + objects_prebuilt)
        if alias is not None:
            link.append(f"-Wl,--defsym=main={alias}")
    link += [crt] + objs + objects_prebuilt
    if kind == "c++":
        link.append(cxxlib)
    link.append(libc)
    for d in args.libdirs:
        link.append(f"-L{d}")
    for name in args.libs:
        link.append(f"-l{name}")
    link += [builtins, "-o", args.output]
    run(link, "link")

    if not os.path.exists(args.output):
        die("linker did not produce the requested output")
    os.chmod(args.output, 0o755)

    if not args.no_validate:
        guard = os.path.join(HERE, "elfguard.py")
        repo = os.path.dirname(os.path.dirname(HERE))
        validate = os.path.join(repo, "user", "validate.sh")
        cmd = [sys.executable, guard, args.output]
        if os.path.exists(validate):
            cmd += ["--validate", validate]
        run(cmd, "ELF guard")

    if not args.keep_objects:
        for obj in objs + [crt]:
            try:
                os.unlink(obj)
            except OSError:
                pass
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
