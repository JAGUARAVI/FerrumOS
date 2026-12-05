#!/usr/bin/env python3
"""Build the FerrumOS in-guest toolchain image (host-side staging only).

The image contains pinned, self-contained compilers and runtimes that execute
*inside* FerrumOS through its Linux ABI:

  * Clang/LLVM/lld 18.1.3 with libstdc++ 13 headers and a glibc 2.39 sysroot;
  * CPython 3.12.3 (Ubuntu 24.04) with its standard library;
  * Node.js 18.19.1 (Ubuntu package, libnode split) with ICU/OpenSSL;
  * rustc 1.100.0 with the x86_64-unknown-linux-gnu std sysroot.

Every runtime library lives in the guest's default ``LD_LIBRARY_PATH``
(``/disk/lib``) and the glibc loader is at ``/disk/lib64``; the FerrumOS Linux
ABI rewrites the ELF interpreter path to that location.  Wrapper scripts live
in ``/disk/tc/wrap`` and are run through ``/disk/bin/dash`` because the
kernel's ``linux`` shell command takes an ELF image directly.

No guest program is compiled here.  This script only copies host binaries and
headers, verifies their versions, records a SHA-256 manifest, and writes a
FerrumFS2 + hybrid BIOS disk.  ``tests/toolchain/guest_toolchain_test.py``
compiles and runs everything from the guest shell.

Usage:
    python3 tools/toolchain/build_image.py [--rebuild] [--stage-only]
        [--out build/toolchain-bios.img] [--fs-out build/toolchain-ffs2.img]
        [--size-mb 1536]

The Node.js .debs are cached under ``build/toolchain-cache``.  If they are
missing the script downloads the pinned Ubuntu package with ``apt-get
download`` (host network is a build-time dependency, never a guest one).
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
BUILD = os.path.join(ROOT, "build")
STAGE = os.path.join(BUILD, "toolchain-stage")
CACHE = os.path.join(BUILD, "toolchain-cache")
DEFAULT_OUT = os.path.join(BUILD, "toolchain-boot.img")
DEFAULT_FS = os.path.join(BUILD, "toolchain-ffs2.img")
NODE_SUPPORT = os.path.join(BUILD, "toolchain-node.img")

LLVM_PREFIX = "/usr/lib/llvm-18"
LLVM_VERSION = "18.1.3"
PYTHON = "/usr/bin/python3.12"
PYTHON_VERSION = "3.12.3"
NODE_VERSION = "18.19.1"
RUST_VERSION = "1.100.0"

SDK_BUILD = os.path.join(ROOT, "tools", "ferrum-sdk", "build")
SDK_LLVM = os.path.join(ROOT, "third_party", "llvm")
SDK_MUSL_CRT = os.path.join(ROOT, "third_party", "musl", "ferrum", "crt0.S")

# Host-PIE GCC 13.3.0 install tree (tools/toolchain/build_gcc.sh).  Its
# cc1/cc1plus are ET_DYN, so the Linux loader can place them in the high
# arena; the distro front ends are 30-36 MiB non-PIE main images and do not
# fit the 4..16 MiB window.
GCC_PIE = os.path.join(BUILD, "gcc-pie", "root", "disk", "tc", "gcc")

HOSTFS = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
MKFFS2 = os.path.join(ROOT, "tools", "mkffs2.py")
MKDISK = os.path.join(ROOT, "tools", "mkdisk.py")
FIXLAYOUT = os.path.join(ROOT, "tests", "net", "fix_layout.py")

# GNU binutils (assembler, linker and binary utilities).  The GCC C/C++
# front ends (cc1/cc1plus) cannot run through the FerrumOS Linux ABI: each is
# a 30+ MiB static main image, and the Linux low window caps a main ET_EXEC
# at 12 MiB.  Clang/LLVM is the C/C++ compiler; GNU as/ld are staged so
# Clang can also drive the real GNU assembler/linker (`-no-integrated-as`,
# `--ld-path=.../ld.bfd`) and so the classic binary utilities work in guest.
BINUTILS_BINARIES = (
    "as", "ld", "ld.bfd", "ar", "nm", "objcopy", "objdump", "readelf",
    "strip", "ranlib", "addr2line", "size", "strings", "elfedit", "c++filt",
)
GNU_RUNTIME_LIBS = (
    "libbfd-2.42-system.so", "libopcodes-2.42-system.so",
    "libsframe.so.1", "libctf.so.0", "libctf-nobfd.so.0",
    "libjansson.so.4",
    # The host-PIE GCC front ends link these directly.
    "libgmp.so.10", "libmpfr.so.6", "libmpc.so.3",
)

# Runtime libraries required by the staged binaries.  They are copied into
# /disk/lib under the exact SONAME each DT_NEEDED entry names.
GLIBC_LIBS = [
    "libc.so.6", "libm.so.6", "libdl.so.2", "librt.so.1", "libpthread.so.0",
    "libresolv.so.2", "libutil.so.1",
]
COMMON_LIBS = [
    "libstdc++.so.6", "libgcc_s.so.1", "libz.so.1", "libzstd.so.1",
    "libtinfo.so.6", "libxml2.so.2", "libffi.so.8", "libedit.so.2",
    "libbsd.so.0", "libmd.so.0", "liblzma.so.5", "libicuuc.so.74",
    "libicui18n.so.74", "libicudata.so.74", "libbrotlidec.so.1",
    "libbrotlienc.so.1", "libbrotlicommon.so.1", "libnghttp2.so.14",
    "libssl.so.3", "libcrypto.so.3", "libuv.so.1", "libcares.so.2",
    "libexpat.so.1", "libbz2.so.1.0", "libsqlite3.so.0", "libreadline.so.8",
    "libncursesw.so.6", "libuuid.so.1", "libcrypt.so.1", "libatomic.so.1",
    "libmvec.so.1",
]
# Extra Python extension-module dependencies (only needed by lib-dynload).
PY_LIBS = ["libncurses.so.6"]

# Clang builtin headers that are not needed for an x86_64 host build.  Keeping
# the rest of the resource directory would add tens of MiB of ARM/RISC-V/GPU
# headers to the image.
CLANG_HEADER_DROP = (
    "arm", "aarch64", "riscv", "hexagon", "wasm", "s390", "msa", "altivec",
    "vecintrin", "lsx", "lasx", "velintrin", "mips", "nvptx", "amdgcn",
    "bpf", "sparc", "loongarch", "powerpc", "ppc", "opencl", "ISO_Fortran",
    "fmaintrin", "fma4", "xop", "tbm", "lwp", "keylocker", "sgx", "hvx",
    "openmp_wrappers", "ppc_wrappers", "cuda_wrappers", "sanitizer",
    "fuzzer", "xray", "profile", "llvm_libc_wrappers",
)


def run(cmd, **kw):
    print("+ " + " ".join(cmd), flush=True)
    subprocess.run(cmd, check=True, **kw)


def out(cmd):
    return subprocess.run(cmd, check=True, stdout=subprocess.PIPE,
                          stderr=subprocess.STDOUT, text=True).stdout


def sha256(path):
    h = hashlib.sha256()
    with open(path, "rb") as fh:
        for chunk in iter(lambda: fh.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def need(path, what):
    if not os.path.exists(path):
        raise SystemExit(f"toolchain: missing {what}: {path}")


def check_versions():
    cc = out([os.path.join(LLVM_PREFIX, "bin", "clang"), "--version"])
    if LLVM_VERSION not in cc:
        raise SystemExit(f"toolchain: need Clang {LLVM_VERSION}, got:\n{cc}")
    py = out([PYTHON, "--version"]).strip()
    if PYTHON_VERSION not in py:
        raise SystemExit(f"toolchain: need Python {PYTHON_VERSION}, got {py}")
    rs = out(["rustc", "--version"]).strip()
    if RUST_VERSION not in rs:
        raise SystemExit(f"toolchain: need rustc {RUST_VERSION}, got {rs}")
    print(f"toolchain: host versions OK: clang {LLVM_VERSION}, "
          f"python {PYTHON_VERSION}, {rs}")


def copy(src, dst, mode=0o644):
    src = os.path.realpath(src)
    need(src, "staged file")
    os.makedirs(os.path.dirname(dst), exist_ok=True)
    shutil.copyfile(src, dst)
    os.chmod(dst, mode)
    return dst


def copy_tree(src, dst, mode=0o644, skip=None):
    src = os.path.realpath(src)
    need(src, "staged directory")
    count = 0
    for dp, dirs, files in os.walk(src):
        dirs[:] = sorted(d for d in dirs if not (skip and skip(d)))
        rel = os.path.relpath(dp, src)
        target = dst if rel == "." else os.path.join(dst, rel)
        os.makedirs(target, exist_ok=True)
        for name in sorted(files):
            if skip and skip(name):
                continue
            s = os.path.join(dp, name)
            if not os.path.isfile(os.path.realpath(s)):
                # Broken symlink in a host include tree: no guest payload.
                continue
            copy(s, os.path.join(target, name), mode)
            count += 1
    return count


def stage_binutils(stage):
    """Stage GNU binutils (as/ld/ar/nm/objcopy/objdump/readelf/strip/...)."""
    dst = os.path.join(stage, "tc", "binutils", "bin")
    staged = 0
    for name in BINUTILS_BINARIES:
        candidates = (
            os.path.join("/usr/bin", "x86_64-linux-gnu-" + name),
            os.path.join("/usr/bin", name),
        )
        for src in candidates:
            if os.path.exists(src):
                copy(src, os.path.join(dst, name), 0o755)
                staged += 1
                break
        else:
            raise SystemExit(f"toolchain: missing binutils program {name}")
    # `ld` and `ld.bfd` are normally the same binary; keep both names so
    # clang --ld-path and bare `ld` invocations work.
    return staged


def stage_native_sdk(stage):
    """Stage the full native-ABI C/C++ runtime and the in-guest driver.

    The archives are the host-built musl 1.2.5 and libc++ 18 runtime from
    ``make sdk-musl``.  They are *libraries*, not compilers: the in-guest
    Clang compiles the guest sources, and the guest driver links them with
    the SDK linker script at 0x10000400000.  This is what lets the guest
    build a native-ABI program instead of only a Linux-ABI one.
    """
    musl = os.path.join(SDK_BUILD, "musl")
    cxx = os.path.join(SDK_BUILD, "cxx")
    for path, what in ((os.path.join(musl, "libc.a"), "musl libc.a"),
                       (os.path.join(cxx, "libc++.a"), "libc++.a"),
                       (os.path.join(cxx, "libc++abi.a"), "libc++abi.a"),
                       (os.path.join(cxx, "libunwind.a"), "libunwind.a"),
                       (os.path.join(musl, "include"), "musl headers"),
                       (os.path.join(SDK_LLVM, "libcxx", "include"),
                        "libc++ headers"),
                       (os.path.join(cxx, "include"), "libc++ config"),
                       (SDK_MUSL_CRT, "native crt0.S")):
        need(path, what)

    native = os.path.join(stage, "tc", "native")
    copy_tree(os.path.join(musl, "include"),
              os.path.join(native, "include"), 0o644)
    copy_tree(os.path.join(SDK_LLVM, "libcxx", "include"),
              os.path.join(native, "libcxx", "include"), 0o644,
              skip=lambda n: n in ("CMakeLists.txt",))
    copy_tree(os.path.join(cxx, "include"),
              os.path.join(native, "cxx", "include"), 0o644)
    lib = os.path.join(native, "lib")
    for name in ("libc.a", "libc++.a", "libc++abi.a", "libunwind.a"):
        src = os.path.join(musl if name == "libc.a" else cxx, name)
        copy(src, os.path.join(lib, name), 0o644)
    copy(os.path.join(ROOT, "tools", "ferrum-sdk", "lib", "ferrum.ld"),
         os.path.join(lib, "ferrum.ld"), 0o644)
    copy(os.path.join(ROOT, "tools", "ferrum-sdk", "lib", "ferrum-tls.ld"),
         os.path.join(lib, "ferrum-tls.ld"), 0o644)
    copy(SDK_MUSL_CRT, os.path.join(native, "crt0.S"), 0o644)
    copy(os.path.join(ROOT, "tools", "toolchain", "guest_native_cc.py"),
         os.path.join(native, "guest_native_cc.py"), 0o644)

    # Nontrivial native programs compiled *inside* the guest by the gate.
    for name in ("c_full.c", "cxx_full.cpp", "threads.c", "cxx_threads.cpp"):
        copy(os.path.join(ROOT, "tests", "sdk", "full", name),
             os.path.join(native, "src", name), 0o644)
    for name in ("native_hello.c", "native_tls.c", "native_hello.rs"):
        copy(os.path.join(ROOT, "tests", "toolchain", name),
             os.path.join(native, "src", name), 0o644)

    # Native Rust SDK.  `core`/`alloc` for the custom x86_64-ferrum target
    # need cargo + rust-src, which are host-only; the SDK build has already
    # produced the target sysroot, the `ferrum` rlib and the crt0 object.
    # They are libraries, exactly like the musl/libc++ archives above: the
    # guest rustc compiles the program and links the staged artifacts.
    rust_build = os.path.join(ROOT, "tools", "ferrum-sdk", "build")
    rust_target = os.path.join(ROOT, "tools", "ferrum-sdk", "rust")
    for path, what in (
            (os.path.join(rust_build, "rust-sysroot"), "native Rust target sysroot"),
            (os.path.join(rust_build, "libferrum.rlib"), "ferrum Rust crate rlib"),
            (os.path.join(rust_build, "crt0-rust.o"), "native Rust crt0 object"),
            (os.path.join(ROOT, "tools", "ferrum-sdk", "sysroot", "lib",
                          "libferrumc.a"), "native syscall C archive"),
            (os.path.join(rust_target, "x86_64-ferrum.json"),
             "x86_64-ferrum target spec")):
        need(path, what)
    nroot = os.path.join(native, "rust")
    copy_tree_exec(os.path.join(rust_build, "rust-sysroot"),
                   os.path.join(nroot, "sysroot"))
    copy(os.path.join(rust_target, "x86_64-ferrum.json"),
         os.path.join(nroot, "x86_64-ferrum.json"), 0o644)
    copy(os.path.join(rust_build, "libferrum.rlib"),
         os.path.join(nroot, "libferrum.rlib"), 0o644)
    copy(os.path.join(rust_build, "crt0-rust.o"),
         os.path.join(nroot, "crt0-rust.o"), 0o644)
    copy(os.path.join(ROOT, "tools", "ferrum-sdk", "sysroot", "lib",
                      "libferrumc.a"),
         os.path.join(native, "lib", "libferrumc.a"), 0o644)
    copy(os.path.join(ROOT, "tools", "ferrum-sdk", "samples", "rust.rs"),
         os.path.join(native, "src", "rust_sdk.rs"), 0o644)
    copy(os.path.join(ROOT, "tools", "toolchain", "guest_native_rust.py"),
         os.path.join(native, "guest_native_rust.py"), 0o644)


def copy_tree_exec(src, dst):
    """Copy a tree preserving each file's mode (compiler executables)."""
    src = os.path.realpath(src)
    need(src, "staged executable tree")
    count = 0
    for dp, _dirs, files in os.walk(src):
        rel = os.path.relpath(dp, src)
        target = dst if rel == "." else os.path.join(dst, rel)
        os.makedirs(target, exist_ok=True)
        for name in sorted(files):
            s = os.path.join(dp, name)
            d = os.path.join(target, name)
            if not os.path.isfile(os.path.realpath(s)):
                continue
            shutil.copyfile(os.path.realpath(s), d)
            os.chmod(d, os.stat(os.path.realpath(s)).st_mode & 0o7777)
            count += 1
    return count


def stage_gcc(stage):
    """Stage the host-PIE GCC 13.3.0 install tree and the gcc/g++ wrappers.

    The driver is configured with --prefix=/disk/tc/gcc, so it finds its own
    cc1/cc1plus/collect2 under /disk/tc/gcc/libexec and libgcc/headers under
    /disk/tc/gcc/lib.  The wrapper adds the glibc/libstdc++ sysroot and the
    GNU binutils directory (as/ld.bfd).
    """
    need(GCC_PIE, "host-PIE GCC install (run tools/toolchain/build_gcc.sh)")
    cc1s = []
    for dp, _dirs, files in os.walk(os.path.join(GCC_PIE, "libexec")):
        for name in files:
            if name in ("cc1", "cc1plus"):
                cc1s.append(os.path.join(dp, name))
    if len(cc1s) < 2:
        raise SystemExit("toolchain: host-PIE GCC is missing cc1/cc1plus")
    for cc1 in cc1s:
        hdr = out(["readelf", "-h", cc1])
        if not re.search(r"Type:\s+DYN", hdr):
            raise SystemExit(
                f"toolchain: {cc1} is not ET_DYN; rebuild GCC with "
                "--enable-host-pie (tools/toolchain/build_gcc.sh)")
    dest = os.path.join(stage, "tc", "gcc")
    n = copy_tree_exec(GCC_PIE, dest)
    print(f"toolchain: staged host-PIE GCC ({n} files)", flush=True)


def stage_language_headers(stage, node_root):
    """Stage CPython and Node headers for in-guest native extension builds."""
    copy_tree("/usr/include/python3.12",
              os.path.join(stage, "tc", "python", "include", "python3.12"),
              0o644)
    node_inc = os.path.join(node_root, "usr", "include", "node")
    need(node_inc, "Node N-API headers (libnode-dev)")
    copy_tree(node_inc, os.path.join(stage, "tc", "node", "include", "node"),
              0o644)


def stage_node_debs():
    """Return extracted Node.js and libnode paths, downloading the pinned
    Ubuntu debs once into build/toolchain-cache."""
    os.makedirs(CACHE, exist_ok=True)
    import glob
    names = ("nodejs", "libnode109", "libcares2", "node-cjs-module-lexer",
             "node-undici", "node-acorn", "libnode-dev")
    for name in names:
        if not glob.glob(os.path.join(CACHE, name + "_*.deb")):
            print(f"toolchain: downloading {name}", flush=True)
            run(["apt-get", "download", name], cwd=CACHE)
    root = os.path.join(CACHE, "node-root")
    if not os.path.isdir(root):
        os.makedirs(root, exist_ok=True)
        for name in names:
            for fname in glob.glob(os.path.join(CACHE, name + "_*.deb")):
                run(["dpkg-deb", "-x", fname, root])
    node = os.path.join(root, "usr", "bin", "node")
    libnode = os.path.join(root, "usr", "lib", "x86_64-linux-gnu",
                           "libnode.so.109")
    need(node, "extracted Node.js")
    need(libnode, "extracted libnode")
    env = dict(os.environ)
    env["LD_LIBRARY_PATH"] = os.path.join(
        root, "usr", "lib", "x86_64-linux-gnu")
    ver = subprocess.run([node, "--version"], check=True, env=env,
                         stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                         text=True).stdout.strip()
    if ver != "v" + NODE_VERSION:
        raise SystemExit(f"toolchain: need Node v{NODE_VERSION}, got {ver}")
    return root, node, libnode


def stage_tree():
    print(f"toolchain: staging into {STAGE}", flush=True)
    if os.path.isdir(STAGE):
        shutil.rmtree(STAGE)
    os.makedirs(STAGE)

    # ---- guest shell used by the wrappers --------------------------------
    copy("/usr/bin/dash", os.path.join(STAGE, "bin", "dash"), 0o755)

    # ---- Clang / LLVM / lld ----------------------------------------------
    bin_dir = os.path.join(STAGE, "tc", "bin")
    for name in ("clang", "ld.lld", "opt", "llc", "lli", "llvm-as",
                 "llvm-dis", "llvm-link", "llvm-ar", "llvm-nm",
                 "llvm-readelf"):
        copy(os.path.join(LLVM_PREFIX, "bin", name),
             os.path.join(bin_dir, name), 0o755)
    # A separate copy, not a symlink: the clang driver selects C++ mode from
    # argv[0]'s basename and FerrumFS2 has no symlinks in this staging path.
    copy(os.path.join(LLVM_PREFIX, "bin", "clang"),
         os.path.join(bin_dir, "clang++"), 0o755)

    res = os.path.join(STAGE, "tc", "lib", "clang", "18")
    copy_tree(os.path.join(LLVM_PREFIX, "lib", "clang", "18", "include"),
              os.path.join(res, "include"), 0o644,
              skip=lambda n: n.startswith(CLANG_HEADER_DROP))
    linux_rt = os.path.join(LLVM_PREFIX, "lib", "clang", "18", "lib", "linux")
    os.makedirs(os.path.join(res, "lib", "linux"), exist_ok=True)
    for name in ("libclang_rt.builtins-x86_64.a",
                 "clang_rt.crtbegin-x86_64.o",
                 "clang_rt.crtend-x86_64.o"):
        copy(os.path.join(linux_rt, name),
             os.path.join(res, "lib", "linux", name), 0o644)

    # ---- GNU binutils, host-PIE GCC and the native-ABI runtime -----------
    stage_binutils(STAGE)
    stage_gcc(STAGE)
    stage_native_sdk(STAGE)

    # ---- runtime libraries (default LD_LIBRARY_PATH = /disk/lib) ---------
    lib_dir = os.path.join(STAGE, "lib")
    lib_sources = {}
    for name in GLIBC_LIBS + COMMON_LIBS + PY_LIBS:
        for base in ("/lib/x86_64-linux-gnu", "/usr/lib/x86_64-linux-gnu",
                     "/lib", "/usr/lib"):
            p = os.path.join(base, name)
            if os.path.exists(p):
                lib_sources[name] = p
                break
        else:
            if name in ("libcares.so.2",):
                # Supplied by the extracted libcares2 package below.
                continue
            raise SystemExit(f"toolchain: missing host library {name}")
    for name in GNU_RUNTIME_LIBS:
        for base in ("/usr/lib/x86_64-linux-gnu", "/lib/x86_64-linux-gnu",
                     "/usr/lib", "/lib"):
            p = os.path.join(base, name)
            if os.path.exists(p):
                lib_sources[name] = p
                break
        else:
            raise SystemExit(f"toolchain: missing GNU binutils library {name}")
    for name, src in lib_sources.items():
        copy(src, os.path.join(lib_dir, name), 0o644)
    # LLVM's shared libraries use the SONAME names in DT_NEEDED.
    copy(os.path.join(LLVM_PREFIX, "lib", "libLLVM.so.1"),
         os.path.join(lib_dir, "libLLVM.so.18.1"), 0o644)
    copy(os.path.join(LLVM_PREFIX, "lib", "libclang-cpp.so.18.1"),
         os.path.join(lib_dir, "libclang-cpp.so.18.1"), 0o644)

    # ---- C / C++ sysroot --------------------------------------------------
    sysroot = os.path.join(STAGE, "tc", "sysroot")
    inc = os.path.join(sysroot, "usr", "include")
    os.makedirs(inc, exist_ok=True)
    for name in sorted(os.listdir("/usr/include")):
        p = os.path.join("/usr/include", name)
        if os.path.isfile(p) and name.endswith(".h"):
            copy(p, os.path.join(inc, name), 0o644)
    for sub in ("sys", "net", "netinet", "arpa", "rpc", "linux",
                "asm-generic", "x86_64-linux-gnu"):
        p = os.path.join("/usr/include", sub)
        if os.path.isdir(p):
            copy_tree(p, os.path.join(inc, sub), 0o644)
    cxx = "/usr/include/c++/13"
    if not os.path.isdir(cxx):
        raise SystemExit(f"toolchain: missing C++ headers {cxx}")
    copy_tree(cxx, os.path.join(inc, "c++", "13"), 0o644)

    slib = os.path.join(sysroot, "usr", "lib")
    os.makedirs(slib, exist_ok=True)
    for name in ("Scrt1.o", "crt1.o", "crti.o", "crtn.o"):
        copy(os.path.join("/usr/lib/x86_64-linux-gnu", name),
             os.path.join(slib, name), 0o644)
    gcc_dir = "/usr/lib/gcc/x86_64-linux-gnu/13"
    for name in ("crtbeginS.o", "crtendS.o", "crtbegin.o", "crtend.o",
                 "crtbeginT.o", "libgcc.a", "libgcc_eh.a"):
        copy(os.path.join(gcc_dir, name), os.path.join(slib, name), 0o644)
    # Fully static deployment.  `-static` takes a different start/end object
    # (crtbeginT.o) and every default library has to exist as an archive:
    # a guest-built binary must not silently fall back to a DSO, and a system
    # image without /disk/lib must still run it.  libstdc++.a lives in the
    # GCC tree; libc/libm/libpthread/libdl/librt/libutil/libc_nonshared and
    # libresolv/libmvec come from glibc.  They add ~13 MiB.
    # On Ubuntu 24.04 libm.a is a GNU ld script that GROUPs the real
    # libm-2.39.a and libmvec.a; staging only the script leaves every
    # static math link undefined.  libpthread.a is an empty archive (glibc
    # merged pthreads into libc).  Stage the real archive under both names
    # and keep the glibc script out of the guest sysroot.
    STATIC_ARCHIVES = {
        gcc_dir: ("libstdc++.a", "libsupc++.a", "crtbeginT.o"),
        "/usr/lib/x86_64-linux-gnu": (
            "libm-2.39.a", "libc.a", "libdl.a", "librt.a",
            "libutil.a", "libc_nonshared.a", "libresolv.a", "libmvec.a",
            "libcrypt.a"),
    }
    for base, names in STATIC_ARCHIVES.items():
        for name in names:
            p = os.path.join(base, name)
            if not os.path.exists(p):
                raise SystemExit(
                    f"toolchain: missing static archive {p} "
                    "(install libc6-dev/libstdc++-13-dev)")
            copy(p, os.path.join(slib, name), 0o644)
    # `-lm` / `-lpthread` must resolve to a real archive in the guest.
    copy(os.path.join("/usr/lib/x86_64-linux-gnu", "libm-2.39.a"),
         os.path.join(slib, "libm.a"), 0o644)
    copy(os.path.join("/usr/lib/x86_64-linux-gnu", "libpthread.a"),
         os.path.join(slib, "libpthread.a"), 0o644)
    # Linker-visible names.  The real libraries are copied again under the
    # unversioned -l names because hostfs has no symlinks.
    for real, link in (("libc.so.6", "libc.so"), ("libm.so.6", "libm.so"),
                       ("libstdc++.so.6", "libstdc++.so"),
                       ("libgcc_s.so.1", "libgcc_s.so"),
                       ("libdl.so.2", "libdl.so"),
                       ("librt.so.1", "librt.so"),
                       ("libpthread.so.0", "libpthread.so"),
                       ("libutil.so.1", "libutil.so")):
        copy(lib_sources[real], os.path.join(slib, link), 0o644)
    for name in GLIBC_LIBS + COMMON_LIBS:
        if name in lib_sources:
            copy(lib_sources[name], os.path.join(slib, name), 0o644)

    # ---- CPython 3.12 -----------------------------------------------------
    pyroot = os.path.join(STAGE, "tc", "python")
    copy(PYTHON, os.path.join(pyroot, "bin", "python3.12"), 0o755)
    copy("/usr/lib/x86_64-linux-gnu/libpython3.12.so.1.0",
         os.path.join(lib_dir, "libpython3.12.so.1.0"), 0o644)
    # The CPython embedding gate links -lpython3.12; the guest has the
    # versioned DSO in /disk/lib, so the sysroot carries the linker name.
    # This copy must come after the DSO is staged above.
    copy(os.path.join(lib_dir, "libpython3.12.so.1.0"),
         os.path.join(slib, "libpython3.12.so"), 0o644)
    copy_tree("/usr/lib/python3.12",
              os.path.join(pyroot, "lib", "python3.12"), 0o644)

    # ---- Node.js 18 -------------------------------------------------------
    node_root, node_bin, libnode = stage_node_debs()
    noderoot = os.path.join(STAGE, "tc", "node")
    copy(node_bin, os.path.join(noderoot, "bin", "node"), 0o755)
    copy(libnode, os.path.join(lib_dir, "libnode.so.109"), 0o644)
    stage_language_headers(STAGE, node_root)
    # Ubuntu's libnode externalizes five builtin JS files to the absolute
    # /usr/share/nodejs path.  Carry them inside the installable Node tree so
    # the package closure is self-contained; the guest copies them to that
    # path (libnode has no NODE_PATH-style override for builtins).
    for rel in NODE_BUILTINS:
        copy(os.path.join(node_root, "usr", "share", "nodejs", rel),
             os.path.join(noderoot, "share", "nodejs", rel), 0o644)
    # Keep their copyright files with the other third-party licenses.
    for pkg, dst in (("node-cjs-module-lexer", "node-cjs-module-lexer.txt"),
                     ("node-undici", "node-undici.txt"),
                     ("node-acorn", "node-acorn.txt")):
        p = os.path.join(node_root, "usr", "share", "doc", pkg, "copyright")
        if os.path.exists(p):
            copy(p, os.path.join(STAGE, "tc", "licenses", dst), 0o644)
    cares = os.path.join(node_root, "usr", "lib", "x86_64-linux-gnu",
                         "libcares.so.2")
    if os.path.exists(cares):
        copy(cares, os.path.join(lib_dir, "libcares.so.2"), 0o644)
    else:
        raise SystemExit("toolchain: libcares2 did not provide libcares.so.2")

    # ---- rustc 1.100 + std sysroot ---------------------------------------
    sysroot_rust = out(["rustc", "--print", "sysroot"]).strip()
    rroot = os.path.join(STAGE, "tc", "rust")
    copy(os.path.join(sysroot_rust, "bin", "rustc"),
         os.path.join(rroot, "bin", "rustc"), 0o755)
    rustlib = os.path.join(rroot, "lib", "rustlib")
    copy_tree(os.path.join(sysroot_rust, "lib", "rustlib",
                           "x86_64-unknown-linux-gnu", "lib"),
              os.path.join(rustlib, "x86_64-unknown-linux-gnu", "lib"),
              0o644)
    for sub in ("etc", "components", "manifest-cargo", "manifest-clippy",
                "manifest-rust-docs", "manifest-rust-std-x86_64-unknown-linux-gnu",
                "manifest-rustc", "manifest-rustfmt", "rust-installer-version"):
        p = os.path.join(sysroot_rust, "lib", "rustlib", sub)
        if os.path.isfile(p):
            copy(p, os.path.join(rustlib, sub), 0o644)
        elif os.path.isdir(p):
            copy_tree(p, os.path.join(rustlib, sub), 0o644)
    for name in os.listdir(os.path.join(sysroot_rust, "lib")):
        if name.startswith(("librustc_driver-", "libLLVM.so.23.1-rust-",
                            "libstd-")):
            p = os.path.join(sysroot_rust, "lib", name)
            if os.path.isfile(p) and not os.path.islink(p):
                copy(p, os.path.join(lib_dir, name), 0o644)
            elif os.path.islink(p):
                copy(p, os.path.join(lib_dir, name), 0o644)

    # ---- glibc dynamic loader at the path the kernel rewrites ------------
    copy("/lib64/ld-linux-x86-64.so.2",
         os.path.join(STAGE, "lib64", "ld-linux-x86-64.so.2"), 0o755)

    # ---- wrappers, sources, licenses -------------------------------------
    wrap = os.path.join(STAGE, "tc", "wrap")
    os.makedirs(wrap, exist_ok=True)
    common_c = (
        'S=/disk/tc/sysroot\n'
        'exec /disk/tc/bin/{bin} --sysroot="$S" \\\n'
        '  -B/disk/tc/binutils/bin \\\n'
        '  -Wno-unused-command-line-argument \\\n'
        '  -fuse-ld=lld --ld-path=/disk/tc/bin/ld.lld "$@"\n'
    )
    common_cxx = (
        'S=/disk/tc/sysroot\n'
        'exec /disk/tc/bin/{bin} --sysroot="$S" \\\n'
        '  -isystem "$S/usr/include/c++/13" \\\n'
        '  -isystem "$S/usr/include/x86_64-linux-gnu/c++/13" \\\n'
        '  -isystem "$S/usr/include/x86_64-linux-gnu" \\\n'
        '  -B/disk/tc/binutils/bin \\\n'
        '  -Wno-unused-command-line-argument \\\n'
        '  -fuse-ld=lld --ld-path=/disk/tc/bin/ld.lld "$@"\n'
    )
    for name, real in (("clang", "clang"), ("clang++", "clang++"),
                       ("cc", "clang")):
        p = os.path.join(wrap, name)
        with open(p, "w") as fh:
            fh.write("#!/disk/bin/dash\n" +
                     (common_cxx if name.endswith("++") else common_c)
                     .format(bin=real))
        os.chmod(p, 0o755)
    for name, body in (
        ("rustc", '#!/disk/bin/dash\n'
                  'TMPDIR=/disk/tc/out\n'
                  'export TMPDIR\n'
                  'exec /disk/tc/rust/bin/rustc --sysroot /disk/tc/rust '
                  '-C linker=/disk/tc/wrap/cc -C link-self-contained=no "$@"\n'),
        ("python3", '#!/disk/bin/dash\n'
                    'PYTHONHOME=/disk/tc/python\n'
                    'export PYTHONHOME\n'
                    'exec /disk/tc/python/bin/python3.12 "$@"\n'),
        ("node", '#!/disk/bin/dash\n'
                 'exec /disk/tc/node/bin/node "$@"\n'),
        # Clang driving the real GNU assembler and BFD linker.  The default
        # wrapper uses ld.lld and Clang's integrated assembler; this one is
        # the GNU-binutils proof for the gate and for build systems that
        # require `-no-integrated-as`/`-fuse-ld=bfd`.
        ("clang-gnu", '#!/disk/bin/dash\n'
                      'S=/disk/tc/sysroot\n'
                      'exec /disk/tc/bin/clang --sysroot="$S" \\\n'
                      '  -B/disk/tc/binutils/bin -fuse-ld=bfd \\\n'
                      '  -no-integrated-as "$@"\n'),
        ("ferrum-cc", '#!/disk/bin/dash\n'
                      'exec /disk/tc/wrap/python3 '
                      '/disk/tc/native/guest_native_cc.py "$@"\n'),
        ("ferrum-c++", '#!/disk/bin/dash\n'
                       'exec /disk/tc/wrap/python3 '
                       '/disk/tc/native/guest_native_cc.py --cxx "$@"\n'),
        ("ferrum-rustc", '#!/disk/bin/dash\n'
                         'exec /disk/tc/wrap/python3 '
                         '/disk/tc/native/guest_native_rust.py "$@"\n'),
        # Host-PIE GCC 13.3.0.  cc1/cc1plus are ET_DYN; the driver is
        # configured for /disk/tc/gcc and finds its own libexec/lib tree.
        # -B adds the GNU assembler and BFD linker.
        ("gcc", '#!/disk/bin/dash\n'
                'S=/disk/tc/sysroot\n'
                'exec /disk/tc/gcc/bin/x86_64-pc-linux-gnu-gcc-13.3.0 '
                '--sysroot="$S" \\\n'
                '  -B/disk/tc/binutils/bin -fuse-ld=bfd "$@"\n'),
        ("g++", '#!/disk/bin/dash\n'
                'S=/disk/tc/sysroot\n'
                'exec /disk/tc/gcc/bin/x86_64-pc-linux-gnu-g++ '
                '--sysroot="$S" \\\n'
                '  -isystem "$S/usr/include/c++/13" \\\n'
                '  -isystem "$S/usr/include/x86_64-linux-gnu/c++/13" \\\n'
                '  -isystem "$S/usr/include/x86_64-linux-gnu" \\\n'
                '  -B/disk/tc/binutils/bin -fuse-ld=bfd "$@"\n'),
    ):
        p = os.path.join(wrap, name)
        with open(p, "w") as fh:
            fh.write(body)
        os.chmod(p, 0o755)

    src = os.path.join(STAGE, "tc", "src")
    for name in ("hello.c", "c11.c", "cxx17.cpp", "llvm.c", "hello.py",
                 "hello.js", "hello.rs", "cprobe.c", "cxx_threads.cpp",
                 "rust_std.rs", "pyprobe.py", "pyembed.c", "nodeprobe.js",
                 "pyext.c", "nodeaddon.c", "native_hello.c", "native_tls.c",
                 "staticprobe.cpp", "pyrepl.py", "nodehttp.js",
                 "staticc.c", "looptcp.c"):
        copy(os.path.join(ROOT, "tests", "toolchain", name),
             os.path.join(src, name), 0o644)
    copy(os.path.join(ROOT, "tests", "toolchain", "repl.sh"),
         os.path.join(src, "repl.sh"), 0o755)
    outdir = os.path.join(STAGE, "tc", "out")
    os.makedirs(outdir, exist_ok=True)
    with open(os.path.join(outdir, ".keep"), "w") as fh:
        fh.write("guest compiler output directory\n")

    lic = os.path.join(STAGE, "tc", "licenses")
    os.makedirs(lic, exist_ok=True)
    license_files = {
        "LLVM-clang-lld.txt": "/usr/share/doc/clang-18/copyright",
        "LLVM.txt": "/usr/share/doc/llvm-18/copyright",
        "libstdc++-libgcc.txt": "/usr/share/doc/libstdc++6/copyright",
        "glibc.txt": "/usr/share/doc/libc6/copyright",
        "python.txt": "/usr/share/doc/python3.12/copyright",
        "node.txt": "/usr/share/doc/nodejs/copyright",
        "libnode.txt": "/usr/share/doc/libnode109/copyright",
        "dash.txt": "/usr/share/doc/dash/copyright",
        "zlib.txt": "/usr/share/doc/zlib1g/copyright",
        "zstd.txt": "/usr/share/doc/libzstd1/copyright",
        "icu.txt": "/usr/share/doc/libicu74/copyright",
        "openssl.txt": "/usr/share/doc/libssl3/copyright",
        "libxml2.txt": "/usr/share/doc/libxml2/copyright",
        "brotli.txt": "/usr/share/doc/libbrotli1/copyright",
        "c-ares.txt": "/usr/share/doc/libcares2/copyright",
        "binutils.txt": "/usr/share/doc/binutils/copyright",
        "musl.txt": os.path.join(ROOT, "third_party", "musl", "COPYRIGHT"),
        "libcxx.txt": os.path.join(ROOT, "third_party", "llvm", "libcxx",
                                   "LICENSE.TXT"),
    }
    rust_copyright = os.path.join(sysroot_rust, "share", "doc", "rust",
                                  "COPYRIGHT")
    if os.path.exists(rust_copyright):
        license_files["rust.txt"] = rust_copyright
    for dst, srcp in license_files.items():
        if os.path.exists(srcp):
            copy(srcp, os.path.join(lic, dst), 0o644)
    with open(os.path.join(lic, "README.txt"), "w") as fh:
        fh.write(
            "FerrumOS in-guest toolchain third-party licenses\n"
            "================================================\n\n"
            f"Clang/LLVM/lld {LLVM_VERSION}: Apache-2.0 WITH LLVM-exception\n"
            "glibc 2.39: LGPL-2.1-or-later\n"
            "libstdc++/libgcc 13.3.0: GPL-3.0-or-later WITH GCC-exception\n"
            "GNU binutils 2.42: GPL-3.0-or-later\n"
            "musl 1.2.5 (native runtime): MIT\n"
            "libc++/libc++abi/libunwind 18.1.3: Apache-2.0 WITH "
            "LLVM-exception\n"
            f"CPython {PYTHON_VERSION}: PSF-2.0\n"
            f"Node.js {NODE_VERSION}: MIT (bundled dependencies have their\n"
            "  own licenses; see the Debian copyright files)\n"
            f"rustc {RUST_VERSION}: MIT OR Apache-2.0\n"
            "dash: BSD-3-Clause\n\n"
            "The files in this directory are the Debian/Ubuntu copyright\n"
            "files for the exact binaries staged in this image.  The\n"
            "FerrumOS glue (wrappers, build script, tests) is MIT, like the\n"
            "rest of this repository.\n")
    with open(os.path.join(STAGE, "tc", "README.txt"), "w") as fh:
        fh.write(
            "FerrumOS in-guest toolchain\n"
            "===========================\n\n"
            "Run the wrappers through the Linux ABI from the FerrumOS shell:\n\n"
            "  linux /disk/bin/dash /disk/tc/wrap/clang --version\n"
            "  linux /disk/bin/dash /disk/tc/wrap/clang /disk/tc/src/hello.c -o /disk/tc/out/hello\n"
            "  linux /disk/tc/out/hello\n\n"
            "  linux /disk/bin/dash /disk/tc/wrap/clang++ -std=c++17 /disk/tc/src/cxx17.cpp -o /disk/tc/out/cxx17\n"
            "  linux /disk/tc/out/cxx17\n\n"
            "  linux /disk/bin/dash /disk/tc/wrap/rustc /disk/tc/src/hello.rs -o /disk/tc/out/rusthello\n"
            "  linux /disk/tc/out/rusthello\n\n"
            "  linux /disk/bin/dash /disk/tc/wrap/python3 /disk/tc/src/hello.py\n"
            "  linux /disk/bin/dash /disk/tc/wrap/node /disk/tc/src/hello.js\n\n"
            "Node's externalized builtins live on the support volume:\n\n"
            "  run /bin/mkdir -p /usr/share/nodejs\n"
            "  mount ffs2 ahci2:0 /usr/share/nodejs ro\n\n"
            "Compile a native-ABI program (static ELF at 0x10000400000, no\n"
            "Linux ABI, no interpreter):\n\n"
            "  linux /disk/bin/dash /disk/tc/wrap/ferrum-cc /disk/tc/src/native_hello.c -o /disk/tc/out/native-hello\n"
            "  run /disk/tc/out/native-hello\n\n"
            "  linux /disk/bin/dash /disk/tc/wrap/ferrum-c++ -O2 /disk/tc/native/src/cxx_full.cpp -o /disk/tc/out/native-cxx\n"
            "  run /disk/tc/out/native-cxx\n\n"
            "GNU binutils (as, ld.bfd, ar, nm, objcopy, objdump, readelf,\n"
            "strip, ranlib) are in /disk/tc/binutils/bin.  The clang-gnu\n"
            "wrapper drives the real assembler and BFD linker:\n\n"
            "  linux /disk/bin/dash /disk/tc/wrap/clang-gnu -O2 \\\n"
            "      -o /disk/tc/out/gnuhello /disk/tc/src/hello.c\n\n"
            "GCC 13.3.0 is in /disk/tc/gcc.  Its cc1/cc1plus are PIE\n"
            "(ET_DYN) so they load above 4 GiB instead of in the 4..16 MiB\n"
            "main-image window:\n\n"
            "  linux /disk/bin/dash /disk/tc/wrap/gcc -O2 \\\n"
            "      -o /disk/tc/out/gcchello /disk/tc/src/hello.c\n"
            "  linux /disk/tc/out/gcchello\n"
            "  linux /disk/bin/dash /disk/tc/wrap/g++ -std=c++17 -O2 \\\n"
            "      -pthread -o /disk/tc/out/gcccxx /disk/tc/src/cxx_threads.cpp\n\n"
            "LLVM IR:\n"
            "  linux /disk/bin/dash /disk/tc/wrap/clang -emit-llvm -c /disk/tc/src/llvm.c -o /disk/tc/out/llvm.bc\n"
            "  linux /disk/tc/bin/opt -O2 /disk/tc/out/llvm.bc -o /disk/tc/out/llvm.opt.bc\n"
            "  linux /disk/tc/bin/llc -filetype=obj /disk/tc/out/llvm.opt.bc -o /disk/tc/out/llvm.o\n"
            "  linux /disk/bin/dash /disk/tc/wrap/clang /disk/tc/out/llvm.o -o /disk/tc/out/llvm\n"
            "  linux /disk/tc/out/llvm\n\n"
            "The guest's default LD_LIBRARY_PATH (/disk/lib:/disk/lib64:\n"
            "/disk/usr/lib/x86_64-linux-gnu) supplies every shared library.\n"
            "No host compiler or host libc is used at run time.\n")

    # ---- manifest ---------------------------------------------------------
    entries = []
    for dp, _dirs, files in os.walk(STAGE):
        for name in sorted(files):
            p = os.path.join(dp, name)
            rel = "/" + os.path.relpath(p, STAGE)
            entries.append({
                "path": rel,
                "size": os.path.getsize(p),
                "mode": oct(os.stat(p).st_mode & 0o7777),
                "sha256": sha256(p),
            })
    entries.sort(key=lambda e: e["path"])
    manifest = {
        "format": "ferrum-toolchain-1",
        "target": "x86_64 FerrumOS Linux ABI + native ABI",
        "machine": "qemu -M q35 (BIOS; TCG or KVM)",
        "versions": {
            "clang": LLVM_VERSION,
            "python": PYTHON_VERSION,
            "node": NODE_VERSION,
            "rustc": RUST_VERSION,
            "glibc": "2.39",
            "libstdc++": "13.3.0",
            "binutils": "2.42",
            "native_runtime": "musl 1.2.5 + libc++ 18.1.3",
        },
        "files": entries,
        "total_bytes": sum(e["size"] for e in entries),
    }
    with open(os.path.join(STAGE, "tc", "manifest.json"), "w") as fh:
        json.dump(manifest, fh, indent=2, sort_keys=True)
        fh.write("\n")
    print(f"toolchain: staged {len(entries)} files, "
          f"{manifest['total_bytes']/1048576:.1f} MiB", flush=True)
    return manifest


PART_START_LBA = 135168  # 66 MiB, the project's data-partition offset


def partition_fs(raw_img, out_img):
    """Wrap a raw FerrumFS2 image in an MBR disk with the FS at LBA 135168.

    A whole-disk FFS2 volume puts its superblock at LBA 0; the ATA/AHCI write
    path refuses LBA 0 (it protects the boot MBR), so every FFS2 commit on a
    whole-disk toolchain volume failed with EIO.  A nonzero partition start
    keeps the superblock writable."""
    ss = 512
    sectors = os.path.getsize(raw_img) // ss
    total = (PART_START_LBA + sectors) * ss

    def chs(lba):
        heads, spt = 255, 63
        c = lba // (heads * spt)
        h = (lba // spt) % heads
        s = (lba % spt) + 1
        return bytes([h, s | ((c >> 2) & 0xC0), c & 0xFF])

    mbr = bytearray(512)
    e = 0x1BE
    mbr[e] = 0
    mbr[e + 1:e + 4] = chs(PART_START_LBA)
    mbr[e + 4] = 0x99
    mbr[e + 5:e + 8] = chs(PART_START_LBA + sectors - 1)
    mbr[e + 8:e + 12] = PART_START_LBA.to_bytes(4, "little")
    mbr[e + 12:e + 16] = sectors.to_bytes(4, "little")
    mbr[510:512] = b"\x55\xaa"
    if os.path.exists(out_img):
        os.unlink(out_img)
    with open(out_img, "wb") as dst, open(raw_img, "rb") as src:
        dst.truncate(total)
        dst.write(mbr)
        dst.seek(PART_START_LBA * ss)
        while True:
            chunk = src.read(1 << 20)
            if not chunk:
                break
            if any(chunk):
                dst.write(chunk)
            else:
                dst.seek(len(chunk), 1)
    print(f"toolchain: partitioned data volume {out_img} "
          f"({total/1048576:.1f} MiB, partition 1 at LBA {PART_START_LBA})",
          flush=True)


def build_ffs2(out_img, size_mb):
    raw = out_img + ".raw"
    if os.path.exists(raw):
        os.unlink(raw)
    run([sys.executable, MKFFS2, "--out", raw, "--size-mb", str(size_mb)],
        stdout=subprocess.DEVNULL)
    need(HOSTFS, "hostfs (run make hostfs)")
    # Batch by bytes and file count: one hostfs transaction per batch keeps
    # the host tool's memory bounded and gives a recoverable commit point.
    batch = []
    batch_bytes = 0
    batches = []
    for dp, _dirs, files in os.walk(STAGE):
        for name in sorted(files):
            p = os.path.join(dp, name)
            rel = "/" + os.path.relpath(p, STAGE)
            sz = os.path.getsize(p)
            if batch and (batch_bytes + sz > 160 * 1024 * 1024 or
                          len(batch) >= 700):
                batches.append(batch)
                batch = []
                batch_bytes = 0
            batch.append((p, rel))
            batch_bytes += sz
    if batch:
        batches.append(batch)
    for i, b in enumerate(batches, 1):
        with tempfile.NamedTemporaryFile("w", suffix=".tsv",
                                         delete=False) as fh:
            for h, g in b:
                fh.write(f"{h}\t{g}\n")
            plist = fh.name
        print(f"toolchain: hostfs batch {i}/{len(batches)} "
              f"({sum(os.path.getsize(h) for h, _ in b)/1048576:.1f} MiB)",
              flush=True)
        run([HOSTFS, "--image", raw, "--put-list", plist],
            stdout=subprocess.DEVNULL)
        os.unlink(plist)
    run([HOSTFS, "--image", raw, "--check"], stdout=subprocess.DEVNULL)
    # Ship the raw FFS2 image, not an MBR-partitioned wrapper.  The kernel
    # mounts either shape (`mount ffs2 ahci1:0`), but the host tools in this
    # repo (`fsck.ffs2`, `hostfs`, and so every host artifact check) read a
    # raw FFS2 image only; a partitioned volume could not be verified on the
    # host at all.  The volume is generated output, never committed.
    if os.path.exists(out_img):
        os.unlink(out_img)
    if os.path.exists(raw):
        os.replace(raw, out_img)


NODE_BUILTINS = (
    "cjs-module-lexer/lexer.js",
    "cjs-module-lexer/dist/lexer.js",
    "undici/undici-fetch.js",
    "acorn/dist/acorn.js",
    "acorn-walk/dist/walk.js",
)


def build_node_support(out_img):
    """Ubuntu libnode externalizes five builtin JS files to an absolute
    /usr/share/nodejs path.  FerrumOS mounts this tiny FFS2 image at
    /usr/share/nodejs, a directory the guest creates at boot.  Mounting at
    the exact directory (rather than over /usr) works with any initrd,
    including the desktop one that owns /usr/share/dbus-1."""
    root = os.path.join(CACHE, "node-root", "usr", "share", "nodejs")
    pairs = []
    for rel in NODE_BUILTINS:
        src = os.path.join(root, rel)
        need(src, f"Node builtin {rel}")
        pairs.append((src, "/" + rel))
    if os.path.exists(out_img):
        os.unlink(out_img)
    run([sys.executable, MKFFS2, "--out", out_img, "--size-mb", "16"],
        stdout=subprocess.DEVNULL)
    with tempfile.NamedTemporaryFile("w", suffix=".tsv", delete=False) as fh:
        for h, g in pairs:
            fh.write(f"{h}\t{g}\n")
        plist = fh.name
    run([HOSTFS, "--image", out_img, "--put-list", plist],
        stdout=subprocess.DEVNULL)
    os.unlink(plist)
    run([HOSTFS, "--image", out_img, "--check"], stdout=subprocess.DEVNULL)
    print(f"toolchain: Node builtin support disk {out_img}", flush=True)


def build_boot_image(out_img, size_mb=256):
    """A BIOS boot image with the kernel and ESP but *no* data partition.

    The guest mounts the toolchain FFS2 at /disk from a second AHCI port.
    This avoids copying the 1.4 GiB toolchain volume into a hybrid disk and
    keeps the boot image small enough for a RAM-backed /tmp."""
    for name, what in (("stage1.bin", "BIOS stage1"),
                       ("stage2.bin", "BIOS stage2"),
                       ("kernel.bin", "kernel"),
                       ("efi-fat.img", "ESP")):
        need(os.path.join(BUILD, name), what)
    if os.path.exists(out_img):
        os.unlink(out_img)
    run([sys.executable, MKDISK,
         "--stage1", os.path.join(BUILD, "stage1.bin"),
         "--stage2", os.path.join(BUILD, "stage2.bin"),
         "--kernel", os.path.join(BUILD, "kernel.bin"),
         "--efi", os.path.join(BUILD, "efi-fat.img"),
         "--out", out_img, "--size-mb", str(size_mb)],
        stdout=subprocess.DEVNULL)
    run([sys.executable, FIXLAYOUT, "--image", out_img,
         "--kernel", os.path.join(BUILD, "kernel.bin"),
         "--esp", os.path.join(BUILD, "efi-fat.img"),
         "--size-mb", str(size_mb)], stdout=subprocess.DEVNULL)
    print(f"toolchain: boot image {out_img}", flush=True)


def build_disk(fs_img, out_img, size_mb):
    for name, what in (("stage1.bin", "BIOS stage1"),
                       ("stage2.bin", "BIOS stage2"),
                       ("kernel.bin", "kernel"),
                       ("efi-fat.img", "ESP")):
        need(os.path.join(BUILD, name), what)
    if os.path.exists(out_img):
        os.unlink(out_img)
    run([sys.executable, MKDISK,
         "--stage1", os.path.join(BUILD, "stage1.bin"),
         "--stage2", os.path.join(BUILD, "stage2.bin"),
         "--kernel", os.path.join(BUILD, "kernel.bin"),
         "--efi", os.path.join(BUILD, "efi-fat.img"),
         "--fs", fs_img, "--out", out_img, "--size-mb", str(size_mb)],
        stdout=subprocess.DEVNULL)
    run([sys.executable, FIXLAYOUT, "--image", out_img,
         "--kernel", os.path.join(BUILD, "kernel.bin"),
         "--esp", os.path.join(BUILD, "efi-fat.img"),
         "--size-mb", str(size_mb)], stdout=subprocess.DEVNULL)


def main(argv):
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--out", default=DEFAULT_OUT)
    ap.add_argument("--fs-out", default=DEFAULT_FS)
    ap.add_argument("--size-mb", type=int, default=1536,
                    help="FFS2 partition size (the hybrid image adds 256 MiB)")
    ap.add_argument("--stage-only", action="store_true")
    ap.add_argument("--fs-only", action="store_true",
                    help="build only the FFS2 image (for a remote disk build)")
    ap.add_argument("--boot-only", action="store_true",
                    help="build only the boot image from the existing kernel "
                         "and ESP (used by the package gate; does not touch "
                         "the staged tree or the FFS2 volume)")
    ap.add_argument("--hybrid", action="store_true",
                    help="also build the old single-image hybrid disk")
    ap.add_argument("--reuse-stage", action="store_true",
                    help="use build/toolchain-stage without host version checks")
    ap.add_argument("--rebuild", action="store_true",
                    help="restage even if build/toolchain-stage exists")
    a = ap.parse_args(argv[1:])
    os.makedirs(BUILD, exist_ok=True)
    if not a.reuse_stage:
        check_versions()
    stamp = os.path.join(STAGE, "tc", "manifest.json")
    # The stamp must be the dependency set, not just this file: a builder edit
    # is one input, but the staged sources (tests/toolchain/*) and the SDK
    # archives change too, and a stale stage silently shipped an old tree once.
    watched = [__file__]
    for extra in ("tests/toolchain", "tools/ferrum-sdk/lib",
                  "tools/ferrum-sdk/tcc"):
        d = os.path.join(ROOT, extra)
        if os.path.isdir(d):
            for dp, _dirs, files in os.walk(d):
                for name in files:
                    watched.append(os.path.join(dp, name))
    newest = max((os.path.getmtime(p) for p in watched
                  if os.path.exists(p)), default=0)
    stale_stage = (os.path.exists(stamp) and
                   newest > os.path.getmtime(stamp))
    if not a.reuse_stage and (a.rebuild or not os.path.exists(stamp)
                              or stale_stage):
        if stale_stage:
            print("toolchain: builder is newer than the staged tree; "
                  "restaging", flush=True)
        stage_tree()
    elif not os.path.exists(stamp):
        raise SystemExit(f"toolchain: missing {stamp}")
    else:
        print(f"toolchain: reusing {STAGE} (pass --rebuild to restage)")
    if a.stage_only:
        return 0
    if a.boot_only:
        build_boot_image(a.out)
        return 0
    build_ffs2(a.fs_out, a.size_mb)
    if a.fs_only:
        return 0
    build_node_support(NODE_SUPPORT)
    build_boot_image(a.out)
    if a.hybrid:
        build_disk(a.fs_out, os.path.join(BUILD, "toolchain-bios.img"),
                   a.size_mb + 256)
    print(f"toolchain: image {a.out} "
          f"({os.path.getsize(a.out)/1048576:.1f} MiB apparent, "
          f"{os.stat(a.out).st_blocks*512/1048576:.1f} MiB on disk)")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
