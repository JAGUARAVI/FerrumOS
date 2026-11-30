#!/usr/bin/env python3
"""Build the installable FerrumOS in-guest toolchain package.

The staged tree (``build/toolchain-stage``) is the exact set of binaries and
headers that ``tools/toolchain/build_image.py`` verified: GCC 13.3.0 with PIE
front ends, Clang/LLVM/lld 18.1.3, GNU binutils, the glibc/libstdc++ sysroot,
the native-ABI musl/libc++ runtime and drivers, CPython 3.12.3, Node.js
18.19.1, and rustc 1.100.0 with its std sysroot.  This tool turns that tree
into a real ``FERRPKG2`` package and, with ``--volumes``, the two FFS2 volumes
the package gate uses: a read-only repository volume holding the ``.fpkg`` and
a fresh writable target volume for ``pkg install``.

The v1 wire format caps a package at 128 entries / 8 MiB per file / 32 MiB of
payload.  This toolchain has 5,628 files, a 199 MiB file and ~1.1 GiB of
payload, so the package is ``FERRPKG2``: the identical entry grammar with
higher ceilings (8192 entries, 256 MiB per file, 2 GiB payload).  The guest
parser in ``user/programs/pkg.rs`` accepts both magics and keeps every v1
limit for ``FERRPKG1``.

Usage:
    python3 tools/toolchain/make_pkg.py            # package only
    python3 tools/toolchain/make_pkg.py --volumes  # package + repo/target FFS2
    python3 tools/toolchain/make_pkg.py --verify   # re-verify the artifact
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import shutil
import stat
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
BUILD = os.path.join(ROOT, "build")
STAGE = os.path.join(BUILD, "toolchain-stage")
OUT = os.path.join(BUILD, "toolchain-package")
ROOT_DIR = os.path.join(OUT, "root")
CACHE = os.path.join(BUILD, "toolchain-cache")
HOSTFS = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
MKPKG = os.path.join(ROOT, "tools", "mkpkg.py")
MKFFS2 = os.path.join(ROOT, "tools", "mkffs2.py")

NAME = "ferrum-toolchain"
VERSION = "1.0.0"
ARCH = "x86_64"
PKG = os.path.join(OUT, f"{NAME}-{VERSION}-{ARCH}.fpkg")
SIDECAR = os.path.join(OUT, f"{NAME}-{VERSION}-{ARCH}.meta.json")
REPO_IMG = os.path.join(BUILD, "toolchain-pkg-repo.img")
TARGET_IMG = os.path.join(BUILD, "toolchain-pkg-target.img")
REPORT = os.path.join(BUILD, "toolchain-package-report.json")
REPO_MB = 1280
TARGET_MB = 2048

# Ubuntu's libnode externalizes these five builtin files to an absolute
# /usr/share/nodejs path.  They are small and are installed by the package at
# <root>/usr/share/nodejs; a user (and the gate) copies them to /usr/share.
NODE_BUILTINS = (
    "cjs-module-lexer/lexer.js",
    "cjs-module-lexer/dist/lexer.js",
    "undici/undici-fetch.js",
    "acorn/dist/acorn.js",
    "acorn-walk/dist/walk.js",
)

LICENSE = (
    "MIT AND Apache-2.0 WITH LLVM-exception AND LGPL-2.1-or-later AND "
    "GPL-3.0-or-later WITH GCC-exception-3.1 AND PSF-2.0"
)

README = """FerrumOS in-guest toolchain 1.0.0
=================================

This package installs under /disk (the package manager's default root):

  /disk/lib, /disk/lib64     glibc, libstdc++, ICU, OpenSSL, LLVM runtimes
  /disk/bin/dash             shell used by the wrappers
  /disk/tc/bin               clang, clang++, ld.lld, opt, llc, llvm-*
  /disk/tc/binutils/bin      as, ld.bfd, ar, objcopy, objdump, readelf, ...
  /disk/tc/gcc               GCC 13.3.0 with PIE cc1/cc1plus
  /disk/tc/sysroot           glibc 2.39 and libstdc++ 13 headers/libs
  /disk/tc/native            musl 1.2.5 + libc++ 18 native-ABI runtime
  /disk/tc/python            CPython 3.12.3 + stdlib
  /disk/tc/node              Node.js 18.19.1
  /disk/tc/rust              rustc 1.100.0 + std
  /disk/tc/wrap              clang/gcc/rustc/python3/node/ferrum-cc drivers
  /disk/usr/share/nodejs     libnode's externalized builtin JS files

Install from the FerrumOS shell (the package file is on a mounted volume):

  run /bin/pkg install /mnt/repo/ferrum-toolchain-1.0.0-x86_64.fpkg
  run /bin/pkg info ferrum-toolchain
  run /bin/pkg verify ferrum-toolchain

libnode resolves five builtin JS files at the absolute /usr/share/nodejs
path.  Copy the packaged copies there once per boot:

  run /bin/cp -r /disk/usr/share/nodejs /usr/share/

Then compile and run (the `linux` shell command enters the Linux ABI; the
wrappers are dash scripts because the kernel takes an ELF image directly):

  linux /disk/bin/dash /disk/tc/wrap/clang -O2 -o /disk/tc/out/hello /disk/tc/src/hello.c
  linux /disk/tc/out/hello

  linux /disk/bin/dash /disk/tc/wrap/clang++ -std=c++17 -O2 \
      -o /disk/tc/out/cxx17 /disk/tc/src/cxx17.cpp
  linux /disk/tc/out/cxx17

  linux /disk/bin/dash /disk/tc/wrap/gcc -O2 \
      -o /disk/tc/out/gcchello /disk/tc/src/hello.c
  linux /disk/tc/out/gcchello
  linux /disk/bin/dash /disk/tc/wrap/g++ -std=c++17 -O2 -pthread \
      -o /disk/tc/out/gcccxx /disk/tc/src/cxx_threads.cpp
  linux /disk/tc/out/gcccxx

  linux /disk/bin/dash /disk/tc/wrap/clang -O1 -emit-llvm -c \
      -o /disk/tc/out/llvm.bc /disk/tc/src/llvm.c
  linux /disk/tc/bin/opt -O2 /disk/tc/out/llvm.bc -o /disk/tc/out/llvm.opt.bc
  linux /disk/tc/bin/llc -relocation-model=pic -filetype=obj \
      /disk/tc/out/llvm.opt.bc -o /disk/tc/out/llvm.o
  linux /disk/bin/dash /disk/tc/wrap/clang -o /disk/tc/out/llvm /disk/tc/out/llvm.o
  linux /disk/tc/out/llvm

  linux /disk/bin/dash /disk/tc/wrap/rustc --edition=2021 -O \
      -o /disk/tc/out/rusthello /disk/tc/src/hello.rs
  linux /disk/tc/out/rusthello

  linux /disk/bin/dash /disk/tc/wrap/python3 /disk/tc/src/hello.py
  linux /disk/bin/dash /disk/tc/wrap/node /disk/tc/src/hello.js

Native ABI (static ET_EXEC at 0x10000400000, no interpreter, no Linux ABI):

  linux /disk/bin/dash /disk/tc/wrap/ferrum-cc -O2 \
      -o /disk/tc/out/native-hello /disk/tc/native/src/native_hello.c
  run /disk/tc/out/native-hello

The wrapper scripts use absolute /disk/... paths, so the package root must be
mounted at /disk (the default).  Every runtime library is in the guest's
default Linux LD_LIBRARY_PATH (/disk/lib:/disk/lib64:...).  No host compiler,
host libc or host dynamic loader is used at run time.
"""

CHECK_SH = """#!/disk/bin/dash
echo "ferrum-toolchain 1.0.0 (in-guest, Linux ABI + native ABI)"
/disk/tc/bin/clang --version
/disk/tc/bin/ld.lld --version
/disk/tc/gcc/bin/x86_64-pc-linux-gnu-gcc-13.3.0 --version
/disk/tc/rust/bin/rustc --version
/disk/tc/python/bin/python3.12 --version
/disk/tc/node/bin/node --version
"""


def run(cmd, **kw):
    print("+ " + " ".join(cmd), flush=True)
    subprocess.run(cmd, check=True, **kw)


def sha256_file(path: str) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as fh:
        for chunk in iter(lambda: fh.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def need(path: str, what: str) -> None:
    if not os.path.exists(path):
        raise SystemExit(f"toolchain-pkg: missing {what}: {path}")


def write(path: str, text: str, mode: int = 0o644) -> None:
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w") as fh:
        fh.write(text)
    os.chmod(path, mode)


def link_tree(src: str, dst: str) -> int:
    """Hard-link the staged tree so packaging does not duplicate 1.1 GiB."""
    count = 0
    for dp, dirs, files in os.walk(src):
        dirs.sort()
        rel = os.path.relpath(dp, src)
        target = dst if rel == "." else os.path.join(dst, rel)
        os.makedirs(target, exist_ok=True)
        for name in sorted(files):
            s = os.path.join(dp, name)
            d = os.path.join(target, name)
            if os.path.lexists(d):
                os.unlink(d)
            try:
                os.link(s, d)
            except OSError:
                shutil.copy2(s, d)
            count += 1
    return count


def assemble_root() -> dict:
    need(os.path.join(STAGE, "tc", "manifest.json"),
         "staged toolchain (run `make toolchain-image` first)")
    if os.path.isdir(ROOT_DIR):
        shutil.rmtree(ROOT_DIR)
    os.makedirs(ROOT_DIR)
    staged = link_tree(STAGE, ROOT_DIR)
    # The stage manifest was generated before the GCC cleanup pass and lists
    # files that no longer exist.  The package sidecar and the installed
    # /var/lib/pkg manifest are the authoritative per-file records, so do not
    # ship a stale copy.
    stale_manifest = os.path.join(ROOT_DIR, "tc", "manifest.json")
    if os.path.lexists(stale_manifest):
        os.unlink(stale_manifest)
    write(os.path.join(ROOT_DIR, "tc", "pkg", "README.txt"), README)
    write(os.path.join(ROOT_DIR, "tc", "pkg", "check.sh"), CHECK_SH, 0o755)
    node_src = os.path.join(CACHE, "node-root", "usr", "share", "nodejs")
    added = 0
    for rel in NODE_BUILTINS:
        s = os.path.join(node_src, rel)
        need(s, f"Node externalized builtin {rel}")
        d = os.path.join(ROOT_DIR, "usr", "share", "nodejs", rel)
        os.makedirs(os.path.dirname(d), exist_ok=True)
        shutil.copyfile(s, d)
        os.chmod(d, 0o644)
        added += 1
    # The v1/v2 wire formats cannot encode an empty directory.  Add a small
    # keep file so `pkg install` creates the directory (GCC's include search
    # names tc/gcc/include even when the host GCC left it empty).
    empty = 0
    for dp, dirs, files in os.walk(ROOT_DIR):
        if not dirs and not files:
            with open(os.path.join(dp, ".keep"), "w") as fh:
                fh.write("ferrum-toolchain: keep empty directory\n")
            os.chmod(os.path.join(dp, ".keep"), 0o644)
            empty += 1
    print(f"toolchain-pkg: root {ROOT_DIR} ({staged} staged files + "
          f"{added} Node builtins + package docs + {empty} keep files)",
          flush=True)
    return {"staged_files": staged, "node_builtins": added,
            "keep_files": empty}


def build_package(force: bool = False) -> str:
    os.makedirs(OUT, exist_ok=True)
    stamp = os.path.join(STAGE, "tc", "manifest.json")
    if (not force and os.path.exists(PKG) and os.path.exists(SIDECAR)
            and os.path.getmtime(PKG) >= os.path.getmtime(stamp)
            and os.path.getmtime(PKG) >= os.path.getmtime(__file__)):
        print(f"toolchain-pkg: reusing {PKG}", flush=True)
        return PKG
    meta = {
        "name": NAME,
        "version": VERSION,
        "description": ("In-guest GCC/Clang/LLVM, GNU binutils, Rust, "
                        "CPython and Node (Linux ABI) plus the native-ABI "
                        "musl/libc++ runtime and drivers"),
        "license": LICENSE,
        "maintainer": "FerrumOS toolchain <toolchain@ferrum.local>",
        "arch": ARCH,
        "depends": [],
        "provides": ["cc", "c++", "rustc", "python3", "node"],
        "scripts": None,
        "signature": None,
    }
    manifest = os.path.join(OUT, "package.json")
    with open(manifest, "w") as fh:
        json.dump(meta, fh, indent=2, sort_keys=True)
        fh.write("\n")
    run([sys.executable, MKPKG, "--format", "2", "--root", ROOT_DIR,
         "--manifest", manifest, "--out", PKG, "--sidecar", SIDECAR])
    run([sys.executable, MKPKG, "--verify", PKG, "--sidecar", SIDECAR])
    print(f"toolchain-pkg: {PKG} ({os.path.getsize(PKG)} bytes, "
          f"{os.path.getsize(PKG)/1048576:.1f} MiB, "
          f"sha256 {sha256_file(PKG)})", flush=True)
    return PKG


GCC_NAME = "ferrum-toolchain-gcc"
GCC_PKG = os.path.join(OUT, f"{GCC_NAME}-{VERSION}-{ARCH}.fpkg")
GCC_SIDECAR = os.path.join(OUT, f"{GCC_NAME}-{VERSION}-{ARCH}.meta.json")


def build_gcc_package(force: bool = False) -> str:
    """Build the standalone GCC 13.3.0 package.

    This is the integration unit for a split-package toolchain: it adds
    ``tc/gcc`` and the ``gcc``/``g++`` wrappers to an installed base that
    already provides ``tc/sysroot``, ``tc/binutils`` and the runtime libs
    (the runtimes lane's ``ferrum-toolchain-c`` group).  The one-package
    ``ferrum-toolchain`` below remains the self-contained fallback.
    """
    need(os.path.join(STAGE, "tc", "gcc"), "staged host-PIE GCC")
    if (not force and os.path.exists(GCC_PKG)
            and os.path.getmtime(GCC_PKG)
            >= os.path.getmtime(os.path.join(STAGE, "tc", "gcc"))
            and os.path.getmtime(GCC_PKG) >= os.path.getmtime(__file__)):
        print(f"toolchain-pkg: reusing {GCC_PKG}", flush=True)
        return GCC_PKG
    root = os.path.join(OUT, "root-gcc")
    if os.path.isdir(root):
        shutil.rmtree(root)
    os.makedirs(root)
    link_tree(os.path.join(STAGE, "tc", "gcc"),
              os.path.join(root, "tc", "gcc"))
    os.makedirs(os.path.join(root, "tc", "wrap"), exist_ok=True)
    for name in ("gcc", "g++"):
        src = os.path.join(STAGE, "tc", "wrap", name)
        need(src, f"GCC wrapper {name}")
        shutil.copyfile(src, os.path.join(root, "tc", "wrap", name))
        os.chmod(os.path.join(root, "tc", "wrap", name), 0o755)
    write(os.path.join(root, "tc", "pkg", "gcc", "README.txt"),
          "FerrumOS GCC 13.3.0 package\n"
          "===========================\n\n"
          "Adds tc/gcc and the gcc/g++ wrappers to an installed toolchain\n"
          "base.  The wrappers use /disk/tc/sysroot and /disk/tc/binutils,\n"
          "provided by the base/runtime packages.\n")
    src_dir = os.path.join(root, "tc", "src", "gcc")
    os.makedirs(src_dir, exist_ok=True)
    for name, dst in (("hello.c", "hello.c"),
                      ("cxx_threads.cpp", "cxx_threads.cpp")):
        shutil.copyfile(os.path.join(ROOT, "tests", "toolchain", name),
                        os.path.join(src_dir, dst))
        os.chmod(os.path.join(src_dir, dst), 0o644)
    for dp, dirs, files in os.walk(root):
        if not dirs and not files:
            with open(os.path.join(dp, ".keep"), "w") as fh:
                fh.write("ferrum-toolchain-gcc: keep empty directory\n")
    meta = {
        "name": GCC_NAME,
        "version": VERSION,
        "description": ("GCC 13.3.0 with PIE cc1/cc1plus and guest gcc/g++ "
                        "wrappers"),
        "license": "GPL-3.0-or-later WITH GCC-exception-3.1 AND MIT",
        "maintainer": "FerrumOS toolchain <toolchain@ferrum.local>",
        "arch": ARCH,
        "depends": [],
        "provides": ["cc", "c++"],
        "scripts": None,
        "signature": None,
    }
    manifest = os.path.join(OUT, "gcc-package.json")
    with open(manifest, "w") as fh:
        json.dump(meta, fh, indent=2, sort_keys=True)
        fh.write("\n")
    run([sys.executable, MKPKG, "--format", "2", "--root", root,
         "--manifest", manifest, "--out", GCC_PKG,
         "--sidecar", GCC_SIDECAR])
    run([sys.executable, MKPKG, "--verify", GCC_PKG,
         "--sidecar", GCC_SIDECAR])
    print(f"toolchain-pkg: {GCC_PKG} ({os.path.getsize(GCC_PKG)} bytes, "
          f"{os.path.getsize(GCC_PKG)/1048576:.1f} MiB, "
          f"sha256 {sha256_file(GCC_PKG)})", flush=True)
    return GCC_PKG


def build_repo_volume(force: bool = False) -> str:
    need(HOSTFS, "hostfs (run `make hostfs`)")
    stamp = max(os.path.getmtime(PKG), os.path.getmtime(SIDECAR))
    if (not force and os.path.exists(REPO_IMG)
            and os.path.getmtime(REPO_IMG) >= stamp):
        print(f"toolchain-pkg: reusing {REPO_IMG}", flush=True)
        return REPO_IMG
    raw = REPO_IMG + ".raw"
    if os.path.exists(raw):
        os.unlink(raw)
    run([sys.executable, MKFFS2, "--out", raw, "--size-mb", str(REPO_MB)],
        stdout=subprocess.DEVNULL)
    readme = os.path.join(OUT, "README.txt")
    write(readme, README)
    sums = os.path.join(OUT, "SHA256SUMS")
    with open(sums, "w") as fh:
        fh.write(f"{sha256_file(PKG)}  {os.path.basename(PKG)}\n")
    pairs = [
        (PKG, f"/{os.path.basename(PKG)}"),
        (SIDECAR, f"/{os.path.basename(SIDECAR)}"),
        (readme, "/README.txt"),
        (sums, "/SHA256SUMS"),
    ]
    import tempfile
    with tempfile.NamedTemporaryFile("w", suffix=".tsv", delete=False) as fh:
        for h, g in pairs:
            fh.write(f"{h}\t{g}\n")
        plist = fh.name
    try:
        run([HOSTFS, "--image", raw, "--put-list", plist],
            stdout=subprocess.DEVNULL)
    finally:
        os.unlink(plist)
    run([HOSTFS, "--image", raw, "--check"], stdout=subprocess.DEVNULL)
    os.replace(raw, REPO_IMG)
    print(f"toolchain-pkg: repository volume {REPO_IMG} "
          f"({os.path.getsize(REPO_IMG)/1048576:.1f} MiB)", flush=True)
    return REPO_IMG


def build_target_volume(force: bool = False) -> str:
    """A fresh, writable 2 GiB FFS2 image with an MBR type-0x99 partition.

    The kernel auto-mounts the first type-0x99 partition at /disk.  The
    partition offset keeps the FFS2 superblock ring off LBA 0, which the ATA
    write guard protects on the boot disk.
    """
    sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
    import build_image  # noqa: E402

    if not force and os.path.exists(TARGET_IMG):
        print(f"toolchain-pkg: reusing {TARGET_IMG}", flush=True)
        return TARGET_IMG
    raw = TARGET_IMG + ".raw"
    if os.path.exists(raw):
        os.unlink(raw)
    run([sys.executable, MKFFS2, "--out", raw, "--size-mb", str(TARGET_MB)],
        stdout=subprocess.DEVNULL)
    build_image.partition_fs(raw, TARGET_IMG)
    os.unlink(raw)
    print(f"toolchain-pkg: fresh target volume {TARGET_IMG} "
          f"({os.path.getsize(TARGET_IMG)/1048576:.1f} MiB apparent)", flush=True)
    return TARGET_IMG


def write_report(root_stats: dict) -> None:
    side = json.load(open(SIDECAR))
    report = {
        "package": os.path.basename(PKG),
        "package_bytes": os.path.getsize(PKG),
        "package_sha256": sha256_file(PKG),
        "format": side.get("package_format"),
        "installed_bytes": side.get("installed_size"),
        "files": len(side.get("files", [])),
        "directories": len(side.get("directories", [])),
        "license": side.get("license"),
        "depends": side.get("depends"),
        "provides": side.get("provides"),
        "repo_image_bytes": os.path.getsize(REPO_IMG)
        if os.path.exists(REPO_IMG) else None,
        "target_image_bytes": os.path.getsize(TARGET_IMG)
        if os.path.exists(TARGET_IMG) else None,
        "staged": root_stats,
    }
    with open(REPORT, "w") as fh:
        json.dump(report, fh, indent=2, sort_keys=True)
        fh.write("\n")
    print(f"toolchain-pkg: report {REPORT}", flush=True)


def main(argv):
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--volumes", action="store_true",
                    help="also build the repository and fresh target FFS2 "
                         "volumes used by the package gate")
    ap.add_argument("--force", action="store_true")
    ap.add_argument("--gcc-only", action="store_true",
                    help="build only the standalone GCC package (coexists "
                         "with a split runtime toolchain)")
    ap.add_argument("--verify", action="store_true",
                    help="only re-verify the existing package")
    a = ap.parse_args(argv[1:])
    os.makedirs(OUT, exist_ok=True)
    if a.verify:
        need(PKG, "toolchain package")
        run([sys.executable, MKPKG, "--verify", PKG, "--sidecar", SIDECAR])
        print(f"toolchain-pkg: {PKG} verifies", flush=True)
        return 0
    if a.gcc_only:
        build_gcc_package(a.force)
        return 0
    need(os.path.join(STAGE, "tc", "manifest.json"),
         "staged toolchain (run `make toolchain-image` first)")
    reuse = (not a.force and os.path.exists(PKG) and os.path.exists(SIDECAR)
             and os.path.getmtime(PKG)
             >= os.path.getmtime(os.path.join(STAGE, "tc", "manifest.json"))
             and os.path.getmtime(PKG) >= os.path.getmtime(__file__))
    stats = {"reused": True} if reuse else assemble_root()
    build_package(a.force)
    if a.volumes:
        build_repo_volume(a.force)
        build_target_volume(a.force)
    write_report(stats)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
