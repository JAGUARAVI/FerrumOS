#!/usr/bin/env python3
"""Build the installable `.fpkg` layers for the in-guest toolchain.

The v1 wire format caps a package at 512 entries and one entry at 256 MiB
(`tools/mkpkg.py`); a compiler tree and its headers exceed the entry count,
not the byte ceiling.  The packages therefore split by file count while
keeping each payload self-contained:

  ferrum-toolchain-base-01       loaders, C/C++ runtime libraries, dash,
                                 GNU binutils, wrappers and probe sources
  ferrum-toolchain-sysroot-NN    `/disk/tc/sysroot` (C/C++ headers, crt,
                                 linker-visible libraries)
  ferrum-toolchain-gcc-NN        `/disk/tc/gcc` (GCC 13.3.0, PIE cc1/cc1plus)
  ferrum-toolchain-clang-NN      Clang/LLVM/lld drivers
  ferrum-toolchain-clangrt-NN    Clang builtin headers and compiler-rt
  ferrum-toolchain-llvm-NN       `libLLVM`/`libclang-cpp` in `/lib`
  ferrum-toolchain-rust-NN       rustc + host LLVM/driver + std sysroot
  ferrum-toolchain-python-NN     CPython 3.12 interpreter, stdlib and headers
  ferrum-toolchain-node-NN       Node.js 18 binary, N-API headers and builtins
  ferrum-toolchain-native-NN     native-ABI musl/libc++ headers, archives and
                                 the ferrum-cc/ferrum-c++/ferrum-rustc runtime
  ferrum-toolchain-meta-01       manifest, licenses and the check script

Every package except `base` and `meta` depends on `ferrum-toolchain-base`.
Nothing here refers to the host: the payloads are guest paths, and the guest
installer never runs a host command.

Usage:
    python3 tools/toolchain/make_pkg.py [--repo build/toolchain-repo]
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import shutil
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
BUILD = os.path.join(ROOT, "build")
STAGE = os.path.join(BUILD, "toolchain-stage")
MKPKG = os.path.join(ROOT, "tools", "mkpkg.py")
DEFAULT_REPO = os.path.join(BUILD, "toolchain-repo")

VERSION = "1.0.0"
BASE = "ferrum-toolchain-base-01"
LICENSE = ("MIT AND Apache-2.0 AND LGPL-2.1-or-later AND "
           "GPL-3.0-or-later WITH GCC-exception-3.1 AND PSF-2.0")
MAX_FILES = 400  # v1 entry cap is 512; keep headroom for directories/metadata


def run(cmd):
    print("+ " + " ".join(cmd), flush=True)
    subprocess.run(cmd, check=True)


def copy_file(src, dst, mode=0o644):
    os.makedirs(os.path.dirname(dst), exist_ok=True)
    shutil.copyfile(src, dst)
    os.chmod(dst, mode)


def copy_tree(src, dst):
    for dp, _dirs, files in os.walk(src):
        for name in files:
            s = os.path.join(dp, name)
            if not os.path.isfile(s):
                continue
            rel = os.path.relpath(s, src)
            copy_file(s, os.path.join(dst, rel), os.stat(s).st_mode & 0o7777)


def package(root, name, description, depends=None, out_dir=DEFAULT_REPO):
    manifest = {
        "name": name,
        "version": VERSION,
        "description": description,
        "license": LICENSE,
        "maintainer": "FerrumOS toolchain <toolchain@ferrum.local>",
        "arch": "x86_64",
        "depends": depends or [],
        "scripts": None,
        "signature": None,
    }
    mdir = os.path.join(BUILD, "toolchain-pkg-manifests")
    os.makedirs(mdir, exist_ok=True)
    mpath = os.path.join(mdir, name + ".json")
    with open(mpath, "w") as fh:
        json.dump(manifest, fh, indent=2, sort_keys=True)
        fh.write("\n")
    out = os.path.join(out_dir, f"{name}-{VERSION}-x86_64.fpkg")
    run([sys.executable, MKPKG, "--root", root, "--manifest", mpath,
         "--out", out])
    run([sys.executable, MKPKG, "--verify", out])
    print(f"toolchain: {out} ({os.path.getsize(out)} bytes)", flush=True)
    return out


def collect_tree(src, prefix, mode=None):
    """Return (host_path, guest_rel, mode) for every regular file."""
    entries = []
    for dp, dirs, files in os.walk(src):
        # CPython's host bytecode cache is not portable: the .pyc records the
        # host source path/mtime and a guest import can rewrite it, turning a
        # valid package into a `pkg check` size mismatch.  The guest can
        # regenerate bytecode as needed, so no package owns __pycache__.
        dirs[:] = sorted(d for d in dirs if d != "__pycache__")
        for name in sorted(files):
            p = os.path.join(dp, name)
            if not os.path.isfile(p):
                continue
            rel = os.path.relpath(p, src).replace(os.sep, "/")
            m = mode if mode is not None else os.stat(p).st_mode & 0o7777
            entries.append((p, f"{prefix}/{rel}", m))
    entries.sort(key=lambda e: e[1])
    return entries


def split(entries, per=MAX_FILES):
    for i in range(0, len(entries), per):
        yield entries[i:i + per]


def emit_group(work, group, entries, desc, depends=None):
    """Split one guest tree into <=100-entry packages and build each."""
    out = []
    for i, chunk in enumerate(split(entries), 1):
        name = f"ferrum-toolchain-{group}-{i:02d}"
        root = os.path.join(work, name)
        shutil.rmtree(root, ignore_errors=True)
        for host, rel, mode in chunk:
            dest = os.path.join(root, rel)
            os.makedirs(os.path.dirname(dest), exist_ok=True)
            shutil.copyfile(host, dest)
            os.chmod(dest, mode)
        out.append(package(root, name, f"{desc} (part {i})",
                           depends=depends))
    return out


def stage_base(work, repo):
    """Runtime, loader, dash, binutils and wrappers needed by every layer."""
    entries = []
    stage = STAGE
    for rel in ("bin/dash", "lib64/ld-linux-x86-64.so.2"):
        entries.append((os.path.join(stage, rel), rel,
                        os.stat(os.path.join(stage, rel)).st_mode & 0o7777))
    for dp, _dirs, files in os.walk(os.path.join(stage, "lib")):
        for name in sorted(files):
            if name in ("libLLVM.so.18.1", "libclang-cpp.so.18.1"):
                # The optional llvm package owns these; keeping one owner
                # avoids a cross-package path conflict at install time.
                continue
            if (name.startswith(("libLLVM.so.23.1-rust-", "librustc_driver-",
                                 "libstd-"))):
                # Rust's driver/LLVM exceed the v1 entry byte cap and are
                # base-image content, not part of the C/C++ package set.
                continue
            p = os.path.join(dp, name)
            rel = os.path.relpath(p, stage).replace(os.sep, "/")
            entries.append((p, rel, 0o644))
    for dp, _dirs, files in os.walk(os.path.join(stage, "tc", "binutils")):
        for name in sorted(files):
            p = os.path.join(dp, name)
            rel = os.path.relpath(p, stage).replace(os.sep, "/")
            entries.append((p, rel, 0o755))
    for dp, _dirs, files in os.walk(os.path.join(stage, "tc", "wrap")):
        for name in sorted(files):
            p = os.path.join(dp, name)
            rel = os.path.relpath(p, stage).replace(os.sep, "/")
            entries.append((p, rel, os.stat(p).st_mode & 0o7777))
    for name in ("hello.c", "c11.c", "cxx17.cpp", "cxx_threads.cpp", "llvm.c",
                 "hello.py", "hello.js", "hello.rs", "rust_std.rs",
                 "pyprobe.py", "pyembed.c", "nodeprobe.js", "pyext.c",
                 "nodeaddon.c", "native_hello.c", "native_tls.c",
                 "staticprobe.cpp", "pyrepl.py", "nodehttp.js", "repl.sh",
                 "staticc.c", "looptcp.c"):
        p = os.path.join(stage, "tc", "src", name)
        mode = 0o755 if name.endswith(".sh") else 0o644
        entries.append((p, f"tc/src/{name}", mode))
    entries.sort(key=lambda e: e[1])
    if len(entries) > 500:
        raise SystemExit(f"toolchain: base package has {len(entries)} files "
                         "(v1 entry cap is 512)")
    root = os.path.join(work, "base")
    shutil.rmtree(root, ignore_errors=True)
    for host, rel, mode in entries:
        dest = os.path.join(root, rel)
        os.makedirs(os.path.dirname(dest), exist_ok=True)
        shutil.copyfile(host, dest)
        os.chmod(dest, mode)
    return [package(root, BASE,
                    "FerrumOS toolchain base: loader, C/C++ runtime, "
                    "binutils, dash and wrappers")]


def stage_meta(work, repo):
    src = os.path.join(STAGE, "tc")
    root = os.path.join(work, "meta")
    shutil.rmtree(root, ignore_errors=True)
    copy_file(os.path.join(src, "manifest.json"),
              os.path.join(root, "tc", "pkg", "manifest.json"))
    copy_tree(os.path.join(src, "licenses"),
              os.path.join(root, "tc", "pkg", "licenses"))
    copy_file(os.path.join(src, "README.txt"),
              os.path.join(root, "tc", "pkg", "README.txt"))
    with open(os.path.join(root, "tc", "pkg", "check.sh"), "w") as fh:
        fh.write(
            "#!/disk/bin/dash\n"
            "echo 'ferrum-toolchain 1.0.0 (Linux ABI + native ABI, in-guest)'\n"
            "/disk/tc/bin/clang --version\n"
            "/disk/tc/bin/ld.lld --version\n"
            "/disk/tc/gcc/bin/x86_64-pc-linux-gnu-gcc-13.3.0 --version\n"
            "/disk/tc/rust/bin/rustc --version\n"
            "PYTHONHOME=/disk/tc/python /disk/tc/python/bin/python3.12 -V\n"
            "/disk/tc/node/bin/node --version\n")
    os.chmod(os.path.join(root, "tc", "pkg", "check.sh"), 0o755)
    return [package(root, "ferrum-toolchain-meta-01",
                    "FerrumOS in-guest toolchain manifest, licenses and "
                    "check script", depends=[BASE])]


def main(argv):
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--repo", default=DEFAULT_REPO)
    a = ap.parse_args(argv[1:])
    if not os.path.isdir(STAGE):
        raise SystemExit(f"toolchain: missing {STAGE}; run "
                         "tools/toolchain/build_image.py --stage-only")
    os.makedirs(a.repo, exist_ok=True)
    work = os.path.join(BUILD, "toolchain-pkg-roots")
    shutil.rmtree(work, ignore_errors=True)
    os.makedirs(work)
    for name in os.listdir(a.repo):
        if name.endswith((".fpkg", ".meta.json")):
            os.unlink(os.path.join(a.repo, name))

    pkgs = []
    pkgs += stage_base(work, a.repo)

    # The compiler-facing trees.  `sysroot` is shared by GCC and Clang; the
    # two compiler groups only carry their own binaries, libraries and
    # builtin headers.
    for group, tree, desc in (
            ("sysroot", ("tc", "sysroot"), "glibc headers, crt objects and "
                                          "linker libraries"),
            ("gcc", ("tc", "gcc"), "GCC 13.3.0 with PIE cc1/cc1plus"),
            ("clang", ("tc", "bin"), "Clang/LLVM/lld drivers"),
            ("clangrt", ("tc", "lib", "clang"), "Clang builtin headers and "
                                                "compiler-rt builtins"),
            ("python", ("tc", "python"), "CPython 3.12 interpreter, stdlib "
                                         "and C API headers"),
            ("node", ("tc", "node"), "Node.js 18 binary, N-API headers and "
                                     "externalized builtin scripts"),
            ("native", ("tc", "native"), "native-ABI musl/libc++ headers, "
                                         "archives and driver runtime")):
        src = os.path.join(STAGE, *tree)
        if not os.path.isdir(src):
            raise SystemExit(f"toolchain: missing {src}")
        entries = collect_tree(src, "/".join(tree))
        pkgs += emit_group(work, group, entries, desc, depends=[BASE])
    # libLLVM and libclang-cpp are needed by the Clang drivers but live in
    # /disk/lib, so they get their own split group rather than the base.
    llvm_libs = []
    for name in ("libLLVM.so.18.1", "libclang-cpp.so.18.1"):
        p = os.path.join(STAGE, "lib", name)
        if not os.path.exists(p):
            raise SystemExit(f"toolchain: missing {p}")
        llvm_libs.append((p, f"lib/{name}", 0o644))
    pkgs += emit_group(work, "llvm", llvm_libs,
                       "LLVM shared libraries for Clang", depends=[BASE])
    # Rust carries the driver (a 164 MiB DSO), its private LLVM (208 MiB) and
    # the x86_64-unknown-linux-gnu std sysroot.  Those libraries live in
    # /disk/lib next to the C/C++ runtime, exactly where the guest rustc and
    # the dynamic loader find DT_NEEDED names.  The v1 256 MiB per-entry cap
    # is why this stays a v1 package: the Rust LLVM is 208 MiB.
    rust_entries = collect_tree(os.path.join(STAGE, "tc", "rust"), "tc/rust")
    for name in sorted(os.listdir(os.path.join(STAGE, "lib"))):
        if name.startswith(("librustc_driver-", "libLLVM.so.23.1-rust-",
                            "libstd-")):
            p = os.path.join(STAGE, "lib", name)
            if os.path.isfile(p):
                rust_entries.append((p, f"lib/{name}", 0o644))
    rust_entries.sort(key=lambda e: e[1])
    pkgs += emit_group(work, "rust", rust_entries,
                       "rustc 1.100 with std, driver and LLVM", depends=[BASE])
    pkgs += stage_meta(work, a.repo)

    with open(os.path.join(a.repo, "SHA256SUMS"), "w") as fh:
        for p in sorted(pkgs):
            h = hashlib.sha256(open(p, "rb").read()).hexdigest()
            fh.write(f"{h}  {os.path.basename(p)}\n")
    order = [os.path.basename(p) for p in pkgs]
    with open(os.path.join(a.repo, "install-order.txt"), "w") as fh:
        fh.write("\n".join(order) + "\n")
    with open(os.path.join(a.repo, "README.txt"), "w") as fh:
        fh.write(
            "FerrumOS in-guest toolchain packages (v1 .fpkg)\n"
            "================================================\n\n"
            "The repository is a self-contained local install set.  Mount it\n"
            "inside the guest, then install in this order:\n\n")
        for name in order:
            fh.write(f"  run /bin/pkg install /mnt/{name}\n")
        fh.write(
            "\n`ferrum-toolchain-base-01` must be installed first; every\n"
            "compiler package declares it as a dependency.  The remaining\n"
            "parts are independent.  All payload paths are under the package\n"
            "root (/disk by default); no host path or host command is used.\n")
    print(f"toolchain: repo {a.repo} ({len(pkgs)} packages)", flush=True)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
