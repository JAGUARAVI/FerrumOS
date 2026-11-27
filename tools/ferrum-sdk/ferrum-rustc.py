#!/usr/bin/env python3
"""FerrumOS SDK Rust driver: ferrum-rustc.

Compiles one Rust program crate against the SDK's `ferrum` crate and links it
into the same static native-ABI ELF the C and C++ drivers produce:

  * custom target `x86_64-ferrum.json` (panic=abort, no red zone, no PIC,
    no dynamic linking);
  * `core` + `alloc` compiled for that target from the Rust `rust-src`
    component into a local sysroot (there is no prebuilt `core` for a custom
    target, so the driver builds the sysroot once and caches it);
  * the C crt0, `libferrumc.a` and the compiler builtins archive;
  * `elfguard.py --scan` plus `user/validate.sh --mode static` afterwards.

Honesty rules that shape the code below:
  * `RUSTC_BOOTSTRAP=1` is required because building `core`/`alloc` for a
    custom target (`-Z build-std`) and reading a JSON target spec are unstable
    features on stable rustc.  The driver sets it *only for the sysroot build
    and the program compile*, and prints the rustc version it used.
  * `-Zjson-target-spec` is required by *cargo* when `--target` is a `.json`
    path (rustc's own `--target <json>` only needs `-Zunstable-options`), so
    it is passed to the `cargo build-std` invocation and nowhere else.
  * The sysroot builds `core`, `alloc` and `compiler_builtins` for the
    `x86_64-ferrum` target.  `std` is **not** built: the target spec is
    `os: none` with `metadata.std: false`, so Rust's `std` has no platform
    layer to compile against.  A `std` port needs a FerrumOS `sys` module
    (threads, fs, time, net) and is tracked as open work, not claimed here.
"""

from __future__ import annotations

import argparse
import os
import shutil
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
RUST = os.path.join(HERE, "rust")
TARGET_JSON = os.path.join(RUST, "x86_64-ferrum.json")
BUILD = os.path.join(HERE, "build")
SYSROOT = os.path.join(BUILD, "rust-sysroot")
DEFAULT_SDK_SYSROOT = os.path.join(HERE, "sysroot")
TARGET_NAME = "x86_64-ferrum"

CRATE = os.path.join(RUST, "ferrum")


def say(msg: str) -> None:
    print(f"ferrum-rustc: {msg}", file=sys.stderr)


def die(msg: str, code: int = 1) -> None:
    say(msg)
    raise SystemExit(code)


def run(cmd: list[str], what: str, env: dict | None = None,
        quiet: bool = False, cwd: str | None = None) -> subprocess.CompletedProcess:
    proc = subprocess.run(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                          text=True, env=env, cwd=cwd)
    if proc.returncode != 0:
        if not quiet:
            sys.stderr.write(proc.stdout)
            sys.stderr.write(proc.stderr)
        die(f"{what} failed (exit {proc.returncode})")
    return proc


def rustc_version(rustc: str) -> str:
    return run([rustc, "--version"], "rustc --version").stdout.strip()


def ensure_rust_src(rustc: str) -> str:
    """Return the sysroot's `library` directory, or explain how to get it."""
    sysroot = run([rustc, "--print", "sysroot"], "rustc --print sysroot").stdout.strip()
    lib_src = os.path.join(sysroot, "lib", "rustlib", "src", "rust", "library")
    if not os.path.isdir(lib_src):
        die("the Rust `rust-src` component is missing.\n"
            "       This SDK builds `core`/`alloc` for its custom target, which\n"
            "       needs the standard-library sources.  Install them with:\n"
            "           rustup component add rust-src\n"
            f"       (looked for {lib_src})")
    return lib_src


def build_core_sysroot(rustc: str, cargo: str, lib_src: str) -> None:
    """Build core+alloc+compiler_builtins for x86_64-ferrum into SYSROOT.

    The build is a tiny throwaway crate compiled with `-Z build-std`; the
    rlibs land in the cargo target dir and are copied into the sysroot layout
    rustc expects (`lib/rustlib/<target>/lib`).
    """
    stamp = os.path.join(SYSROOT, ".stamp")
    if os.path.exists(stamp):
        with open(stamp, encoding="utf-8") as fh:
            old = fh.read().strip()
        if old == rustc_version(rustc) and os.path.exists(TARGET_JSON):
            return

    work = os.path.join(BUILD, "rust-core-build")
    shutil.rmtree(work, ignore_errors=True)
    os.makedirs(os.path.join(work, "src"), exist_ok=True)
    with open(os.path.join(work, "Cargo.toml"), "w", encoding="utf-8") as fh:
        fh.write(
            "[package]\n"
            "name = \"ferrum-core-stage\"\n"
            "version = \"0.0.0\"\n"
            "edition = \"2021\"\n"
            "[lib]\n"
            "path = \"src/lib.rs\"\n"
            "crate-type = [\"rlib\"]\n"
            "[workspace]\n"
        )
    with open(os.path.join(work, "src", "lib.rs"), "w", encoding="utf-8") as fh:
        fh.write("#![no_std]\npub fn stage() -> u32 { 0 }\n")

    env = dict(os.environ)
    env["RUSTC_BOOTSTRAP"] = "1"
    env["CARGO_TARGET_DIR"] = os.path.join(work, "target")
    say("building core/alloc for x86_64-ferrum (first run only)")
    run([
        cargo, "build", "--release", "--offline",
        "-Z", "build-std=core,alloc",
        "-Z", "build-std-features=",
        # Cargo (unlike rustc) refuses a `.json` --target unless this flag is
        # present; rustc's own `--target <json>` path needs only
        # `-Zunstable-options`.
        "-Zjson-target-spec",
        "--target", TARGET_JSON,
    ], "cargo build-std", env=env, quiet=False, cwd=work)

    out = os.path.join(env["CARGO_TARGET_DIR"], TARGET_NAME, "release")
    wanted = ("libcore-", "liballoc-", "libcompiler_builtins-")
    libdir = os.path.join(SYSROOT, "lib", "rustlib", TARGET_NAME, "lib")
    shutil.rmtree(SYSROOT, ignore_errors=True)
    os.makedirs(libdir, exist_ok=True)
    found = 0
    for root, _dirs, files in os.walk(out):
        for name in files:
            if name.endswith(".rlib") and name.startswith(wanted):
                shutil.copyfile(os.path.join(root, name),
                                os.path.join(libdir, name))
                found += 1
    if found < 3:
        die(f"build-std produced {found} rlibs, expected core/alloc/compiler_builtins")
    with open(stamp, "w", encoding="utf-8") as fh:
        fh.write(rustc_version(rustc) + "\n")


def build_ferrum_crate(rustc: str, opt: str) -> str:
    """Compile the `ferrum` crate into an rlib and return its path."""
    libdir = os.path.join(SYSROOT, "lib", "rustlib", TARGET_NAME, "lib")
    rlib = os.path.join(BUILD, "libferrum.rlib")
    os.makedirs(os.path.join(BUILD, "ferrum-deps"), exist_ok=True)
    env = dict(os.environ)
    env["RUSTC_BOOTSTRAP"] = "1"
    run([
        rustc, "--edition", "2021",
        "--target", TARGET_JSON,
        "-Z", "unstable-options",
        "--sysroot", SYSROOT,
        "--crate-name", "ferrum",
        "--crate-type", "rlib",
        "-C", f"opt-level={opt}",
        "-C", "panic=abort",
        "-C", "debuginfo=0",
        "-C", "relocation-model=static",
        "-C", "code-model=large",
        "-C", "no-redzone=yes",
        "-C", "embed-bitcode=no",
        "-o", rlib,
        os.path.join(CRATE, "src", "lib.rs"),
    ], "compile ferrum crate", env=env)
    if not os.path.exists(rlib):
        die("ferrum crate did not produce an rlib")
    return rlib


def crate_name_for(path: str, src_text: str) -> str:
    # rustc requires a valid crate name; the file stem is the natural choice.
    stem = os.path.splitext(os.path.basename(path))[0]
    name = "".join(c if c.isalnum() or c == "_" else "_" for c in stem)
    if not name or name[0].isdigit():
        name = "prog_" + name
    return name


def main(argv: list[str]) -> int:
    ap = argparse.ArgumentParser(
        prog="ferrum-rustc",
        description="Build a static native-ABI FerrumOS Rust program "
                    "(no_std + alloc, the ferrum crate, native syscalls only).",
    )
    ap.add_argument("input", help="program .rs file")
    ap.add_argument("-o", "--output", required=True, metavar="ELF")
    ap.add_argument("-C", dest="codegen", action="append", default=[],
                    metavar="FLAG", help="extra rustc -C flag")
    ap.add_argument("-O", dest="opt", action="store_const", const="2", default=None,
                    help="optimise (default: 2)")
    ap.add_argument("-g", dest="debug", action="store_true")
    ap.add_argument("--no-validate", action="store_true")
    ap.add_argument("--print-config", action="store_true")
    ap.add_argument("--rebuild-sysroot", action="store_true")
    args = ap.parse_args(argv[1:])

    rustc = os.environ.get("FERRUM_RUSTC") or shutil.which("rustc")
    cargo = os.environ.get("FERRUM_CARGO") or shutil.which("cargo")
    if not rustc:
        die("no rustc on PATH (set FERRUM_RUSTC)")
    if not cargo:
        die("no cargo on PATH (set FERRUM_CARGO)")
    if not os.path.exists(args.input):
        die(f"missing input {args.input}")

    opt = args.opt or "2"
    sdk_sysroot = os.environ.get("FERRUM_SYSROOT", DEFAULT_SDK_SYSROOT)
    libc = os.path.join(sdk_sysroot, "lib", "libferrumc.a")
    if not os.path.exists(libc):
        libc = os.path.join(HERE, "build", "libferrumc.a")
    if not os.path.exists(libc):
        die("libferrumc.a is missing; run tools/ferrum-sdk/install.sh "
            "(or `make sdk`) first")

    cc = os.environ.get("FERRUM_CC") or shutil.which("clang")
    if not cc:
        die("no clang for the crt0/builtins objects (set FERRUM_CC)")
    resdir = run([cc, "--target=x86_64-unknown-none", "-print-resource-dir"],
                 "clang -print-resource-dir").stdout.strip()
    builtins = None
    for cand in (
        os.path.join(resdir, "lib", "linux", "libclang_rt.builtins-x86_64.a"),
        os.path.join(resdir, "lib", "libclang_rt.builtins-x86_64.a"),
    ):
        if os.path.exists(cand):
            builtins = cand
            break
    if builtins is None:
        die("compiler-rt builtins archive not found (install libclang-rt-dev)")

    if args.print_config:
        print(f"rustc={rustc}")
        print(f"cargo={cargo}")
        print(f"version={rustc_version(rustc)}")
        print(f"target={TARGET_JSON}")
        print(f"sysroot={SYSROOT}")
        print(f"libc={libc}")
        print(f"builtins={builtins}")
        print(f"crate={CRATE}")
        return 0

    if args.rebuild_sysroot:
        shutil.rmtree(SYSROOT, ignore_errors=True)
    lib_src = ensure_rust_src(rustc)
    build_core_sysroot(rustc, cargo, lib_src)

    os.makedirs(BUILD, exist_ok=True)
    ferrum_rlib = build_ferrum_crate(rustc, opt)

    # crt0: same object the C path uses, so the startup contract is one file.
    crt = os.path.join(BUILD, "crt0-rust.o")
    run([
        cc, "--target=x86_64-unknown-none", "-ffreestanding", "-fno-builtin",
        "-fno-stack-protector", "-fno-pic", "-fno-pie", "-mno-red-zone",
        "-mcmodel=large", "-O2", "-c",
        os.path.join(HERE, "lib", "crt0.S"), "-o", crt,
    ], "assemble crt0.S")

    # Let rustc own the final link: it supplies the language-item shims
    # (`__rustc::rust_begin_unwind`, `__rust_alloc_error_handler`, ...) that
    # `core`/`alloc` expect, and it knows the rlib dependency order.  The
    # linker script, crt0 and C archives are passed as `link-arg`s, so the
    # produced file is byte-for-byte the same shape the C/C++ driver emits.
    name = crate_name_for(args.input, "")
    env = dict(os.environ)
    env["RUSTC_BOOTSTRAP"] = "1"
    codegen = ["-C", f"opt-level={opt}", "-C", "panic=abort",
               "-C", "debuginfo=" + ("1" if args.debug else "0"),
               "-C", "relocation-model=static", "-C", "code-model=large",
               "-C", "no-redzone=yes", "-C", "embed-bitcode=no",
               "-C", "force-frame-pointers=no", "-C", "codegen-units=1"]
    for extra in args.codegen:
        codegen += ["-C", extra]

    # TLS detection: compile once to an object to inspect its sections, then
    # link.  `--emit=obj` is cheap relative to the link and makes the script
    # choice the same rule the C driver uses.
    probe = os.path.join(BUILD, f"{name}-rust.o")
    compile_cmd = [
        rustc, "--edition", "2021",
        "--target", TARGET_JSON,
        "-Z", "unstable-options",
        "--sysroot", SYSROOT,
        "--crate-name", name,
        "--crate-type", "bin",
        "--extern", f"ferrum={ferrum_rlib}",
        "-L", f"dependency={os.path.dirname(ferrum_rlib)}",
    ] + codegen + ["--emit=obj", "-o", probe, args.input]
    run(compile_cmd, "compile probe", env=env)
    script = os.path.join(HERE, "lib", "ferrum-tls.ld")
    try:
        secs = run(["readelf", "-SW", probe], "readelf -SW").stdout
    except SystemExit:
        secs = ""
    if not any(tok in secs for tok in (".tdata", ".tbss")):
        script = os.path.join(HERE, "lib", "ferrum.ld")

    link = [
        rustc, "--edition", "2021",
        "--target", TARGET_JSON,
        "-Z", "unstable-options",
        "--sysroot", SYSROOT,
        "--crate-name", name,
        "--crate-type", "bin",
        "--extern", f"ferrum={ferrum_rlib}",
        "-L", f"dependency={os.path.dirname(ferrum_rlib)}",
    ] + codegen + [
        "-C", f"link-arg=-T{script}",
        "-C", "link-arg=-nostdlib",
        "-C", "link-arg=--build-id=none",
        "-C", "link-arg=-static",
        "-C", "link-arg=-znoexecstack",
        "-C", f"link-arg={crt}",
        "-C", f"link-arg={builtins}",
        "-C", f"link-arg={libc}",
        "-o", args.output, args.input,
    ]
    run(link, "link", env=env)
    os.chmod(args.output, 0o755)

    if not args.no_validate:
        guard = os.path.join(HERE, "elfguard.py")
        repo = os.path.dirname(os.path.dirname(HERE))
        validate = os.path.join(repo, "user", "validate.sh")
        gcmd = [sys.executable, guard, args.output, "--scan"]
        if os.path.exists(validate):
            gcmd += ["--validate", validate]
        run(gcmd, "ELF guard")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
