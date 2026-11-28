#!/usr/bin/env python3
"""Build the installable `.fpkg` layer for the in-guest toolchain.

The v1 FerrumOS package format caps an entry at 8 MiB and a package payload
at 32 MiB (docs/PACKAGING.md).  LLVM's libLLVM/libclang-cpp, libnode and the
rustc driver are larger than that, so they are shipped in the toolchain image
as the base layer.  The packages below carry everything that fits and are
real, verifiable v1 artifacts:

  ferrum-toolchain-drivers   Clang/LLVM/lld drivers, builtin headers, wrappers
  ferrum-toolchain-sysroot   glibc headers, crt objects and linker libraries
  ferrum-toolchain-cxx       libstdc++ 13 headers
  ferrum-toolchain-meta      README, manifest, licenses, check script

`pkg install` from the guest installs them under /disk (use --force when
installing the driver package over the identical base-image files).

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
LICENSE = ("MIT AND Apache-2.0 AND LGPL-2.1-or-later AND "
           "GPL-3.0-or-later WITH GCC-exception-3.1 AND PSF-2.0")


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
    # Keep the manifest outside the payload root; mkpkg walks the root.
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
    print(f"toolchain: {out} ({os.path.getsize(out)} bytes)")
    return out


def stage_drivers(root):
    src = os.path.join(STAGE, "tc")
    if not os.path.isdir(src):
        raise SystemExit(f"toolchain: missing {src}; run "
                         "tools/toolchain/build_image.py --stage-only")
    for name in ("clang", "clang++", "ld.lld", "opt", "llc", "lli",
                 "llvm-as", "llvm-dis", "llvm-link", "llvm-ar", "llvm-nm",
                 "llvm-readelf"):
        copy_file(os.path.join(src, "bin", name),
                  os.path.join(root, "tc", "bin", name), 0o755)
    # Only the compiler-rt builtins/crt objects; the builtin include tree is
    # 160 files and the v1 package format caps a package at 128 entries.  The
    # headers stay in the base image.
    copy_tree(os.path.join(src, "lib", "clang", "18", "lib"),
              os.path.join(root, "tc", "lib", "clang", "18", "lib"))
    copy_tree(os.path.join(src, "wrap"), os.path.join(root, "tc", "wrap"))
    copy_file(os.path.join(src, "README.txt"),
              os.path.join(root, "tc", "README.txt"))


def stage_sysroot(root):
    src = os.path.join(STAGE, "tc", "sysroot")
    inc = os.path.join(src, "usr", "include")
    dst = os.path.join(root, "tc", "sysroot", "usr", "include")
    for name in sorted(os.listdir(inc)):
        p = os.path.join(inc, name)
        if os.path.isfile(p) and name.endswith(".h"):
            copy_file(p, os.path.join(dst, name))
    for sub in ("sys", "net", "netinet", "arpa", "rpc", "linux",
                "asm-generic", "x86_64-linux-gnu"):
        p = os.path.join(inc, sub)
        if os.path.isdir(p):
            copy_tree(p, os.path.join(dst, sub))
    # The multiarch tree includes c++/13; the C++ package owns that subtree.
    cxx = os.path.join(dst, "x86_64-linux-gnu", "c++")
    if os.path.isdir(cxx):
        shutil.rmtree(cxx)
    # Only the linker-visible objects and libraries.  Runtime libraries
    # (ICU, libxml2, zstd, ...) live in /disk/lib, not in the -l search path.
    linker = ("Scrt1.o", "crt1.o", "crti.o", "crtn.o",
              "crtbeginS.o", "crtendS.o", "crtbegin.o", "crtend.o",
              "libgcc.a", "libgcc_eh.a", "libc.so.6", "libc.so",
              "libm.so.6", "libm.so", "libstdc++.so.6", "libstdc++.so",
              "libgcc_s.so.1", "libgcc_s.so", "libdl.so.2", "librt.so.1",
              "libpthread.so.0")
    for name in linker:
        p = os.path.join(src, "usr", "lib", name)
        if os.path.exists(p):
            copy_file(p, os.path.join(root, "tc", "sysroot", "usr", "lib",
                                      name))


def stage_cxx(root):
    src = os.path.join(STAGE, "tc", "sysroot", "usr", "include")
    copy_tree(os.path.join(src, "c++", "13"),
              os.path.join(root, "tc", "sysroot", "usr", "include", "c++", "13"))
    m = os.path.join(src, "x86_64-linux-gnu", "c++", "13")
    if os.path.isdir(m):
        copy_tree(m, os.path.join(root, "tc", "sysroot", "usr", "include",
                                  "x86_64-linux-gnu", "c++", "13"))


def stage_meta(root):
    src = os.path.join(STAGE, "tc")
    copy_file(os.path.join(src, "manifest.json"),
              os.path.join(root, "tc", "pkg", "manifest.json"))
    copy_tree(os.path.join(src, "licenses"),
              os.path.join(root, "tc", "pkg", "licenses"))
    copy_file(os.path.join(src, "README.txt"),
              os.path.join(root, "tc", "pkg", "README.txt"))
    with open(os.path.join(root, "tc", "pkg", "check.sh"), "w") as fh:
        fh.write(
            "#!/disk/bin/dash\n"
            "echo 'ferrum-toolchain 1.0.0 (Linux ABI, in-guest)'\n"
            "/disk/tc/bin/clang --version\n"
            "/disk/tc/bin/ld.lld --version\n"
            "/disk/tc/rust/bin/rustc --version\n"
            "/disk/tc/python/bin/python3.12 --version\n"
            "/disk/tc/node/bin/node --version\n")
    os.chmod(os.path.join(root, "tc", "pkg", "check.sh"), 0o755)


def main(argv):
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--repo", default=DEFAULT_REPO)
    a = ap.parse_args(argv[1:])
    os.makedirs(a.repo, exist_ok=True)
    work = os.path.join(BUILD, "toolchain-pkg-roots")
    if os.path.isdir(work):
        shutil.rmtree(work)

    pkgs = []
    r = os.path.join(work, "drivers")
    stage_drivers(r)
    pkgs.append(package(r, "ferrum-toolchain-drivers",
                        "Clang 18.1.3, LLVM tools, lld and the guest wrappers"))
    r = os.path.join(work, "meta")
    stage_meta(r)
    pkgs.append(package(r, "ferrum-toolchain-meta",
                        "FerrumOS in-guest toolchain manifest, licenses and "
                        "check script",
                        depends=["ferrum-toolchain-drivers"]))
    with open(os.path.join(a.repo, "SHA256SUMS"), "w") as fh:
        for p in sorted(pkgs):
            h = hashlib.sha256(open(p, "rb").read()).hexdigest()
            fh.write(f"{h}  {os.path.basename(p)}\n")
    with open(os.path.join(a.repo, "README.txt"), "w") as fh:
        fh.write(
            "FerrumOS in-guest toolchain packages (v1 .fpkg)\n"
            "================================================\n\n"
            "Install from the FerrumOS shell:\n\n"
            "  run /bin/pkg install /disk/toolchain-repo/"
            "ferrum-toolchain-drivers-1.0.0-x86_64.fpkg --force\n"
            "  run /bin/pkg install /disk/toolchain-repo/"
            "ferrum-toolchain-meta-1.0.0-x86_64.fpkg\n"
            "  run /bin/pkg check\n\n"
            "The v1 format caps a package at 128 entries, one entry at 8 MiB\n"
            "and a payload at 32 MiB.  libLLVM (118 MiB), libclang-cpp\n"
            "(62 MiB), libnode (46 MiB), librustc_driver (157 MiB), Rust's\n"
            "LLVM (199 MiB) and the Rust std rlibs (161 MiB) exceed the size\n"
            "caps; the glibc/C++ header trees exceed the 128-entry cap.\n"
            "Those layers are part of the base toolchain image (/disk/lib,\n"
            "/disk/tc/sysroot and /disk/tc/rust).  These packages install the\n"
            "driver and metadata layers; they do not pretend to carry the\n"
            "large or many-file base payloads.\n")
    print(f"toolchain: repo {a.repo}")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
