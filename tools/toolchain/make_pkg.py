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


# ---------------------------------------------------------------------------
# standalone GCC package + single-package gate volumes
#
# The split-layer repository above keeps every v1 package under the 512-entry
# cap so the generic `pkg` manager can install it with the v1 defaults.  The
# toolchain lane also publishes two extra artifacts:
#
#   ferrum-toolchain-gcc-1.0.0-x86_64.fpkg  a standalone FERRPKG2 GCC 13.3.0
#                                           package (tc/gcc + gcc/g++ wrappers)
#   ferrum-toolchain-1.0.0-x86_64.fpkg      the whole staged tree as one
#                                           FERRPKG2 package (5,624 files,
#                                           1,175,632,108 payload bytes)
#
# `--volumes` builds the single package plus the read-only repository FFS2 and
# a fresh writable target FFS2 that `make test-toolchain-package` boots.
# ---------------------------------------------------------------------------

OUT = os.path.join(BUILD, "toolchain-package")
ROOT_DIR = os.path.join(OUT, "root")
CACHE = os.path.join(BUILD, "toolchain-cache")
HOSTFS = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
MKFFS2 = os.path.join(ROOT, "tools", "mkffs2.py")

NAME = "ferrum-toolchain"
GCC_NAME = "ferrum-toolchain-gcc"
ARCH = "x86_64"
PKG = os.path.join(OUT, f"{NAME}-{VERSION}-{ARCH}.fpkg")
SIDECAR = os.path.join(OUT, f"{NAME}-{VERSION}-{ARCH}.meta.json")
GCC_PKG = os.path.join(OUT, f"{GCC_NAME}-{VERSION}-{ARCH}.fpkg")
GCC_SIDECAR = os.path.join(OUT, f"{GCC_NAME}-{VERSION}-{ARCH}.meta.json")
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

PKG_LICENSE = (
    "MIT AND Apache-2.0 WITH LLVM-exception AND LGPL-2.1-or-later AND "
    "GPL-3.0-or-later WITH GCC-exception-3.1 AND PSF-2.0"
)

PKG_README = """FerrumOS in-guest toolchain 1.0.0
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

  linux /disk/bin/dash /disk/tc/wrap/gcc -O2 \
      -o /disk/tc/out/gcchello /disk/tc/src/hello.c
  linux /disk/tc/out/gcchello
  linux /disk/bin/dash /disk/tc/wrap/g++ -std=c++17 -O2 -pthread \
      -o /disk/tc/out/gcccxx /disk/tc/src/cxx_threads.cpp
  linux /disk/tc/out/gcccxx

Native ABI (static ET_EXEC at 0x10000400000, no interpreter, no Linux ABI):

  linux /disk/bin/dash /disk/tc/wrap/ferrum-cc -O2 \
      -o /disk/tc/out/native-hello /disk/tc/native/src/native_hello.c
  run /disk/tc/out/native-hello

The wrapper scripts use absolute /disk/... paths, so the package root must be
mounted at /disk (the default).  Every runtime library is in the guest's
default Linux LD_LIBRARY_PATH (/disk/lib:/disk/lib64:...).  No host compiler,
host libc or host dynamic loader is used at run time.
"""

PKG_CHECK_SH = """#!/disk/bin/dash
echo "ferrum-toolchain 1.0.0 (in-guest, Linux ABI + native ABI)"
/disk/tc/bin/clang --version
/disk/tc/bin/ld.lld --version
/disk/tc/gcc/bin/x86_64-pc-linux-gnu-gcc-13.3.0 --version
/disk/tc/rust/bin/rustc --version
/disk/tc/python/bin/python3.12 --version
/disk/tc/node/bin/node --version
"""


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
    write(os.path.join(ROOT_DIR, "tc", "pkg", "README.txt"), PKG_README)
    write(os.path.join(ROOT_DIR, "tc", "pkg", "check.sh"), PKG_CHECK_SH, 0o755)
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


def build_single_package(force: bool = False) -> str:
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
        "license": PKG_LICENSE,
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


def build_gcc_package(force: bool = False) -> str:
    """Build the standalone GCC 13.3.0 FERRPKG2 package."""
    need(os.path.join(STAGE, "tc", "gcc"), "staged host-PIE GCC")
    os.makedirs(OUT, exist_ok=True)
    if (not force and os.path.exists(GCC_PKG) and os.path.exists(GCC_SIDECAR)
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
        s = os.path.join(ROOT, "tests", "toolchain", name)
        need(s, f"GCC package source {name}")
        shutil.copyfile(s, os.path.join(src_dir, dst))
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
    if os.path.exists(REPO_IMG):
        os.unlink(REPO_IMG)
    raw = os.path.join(BUILD, "toolchain-pkg-repo.raw")
    if os.path.exists(raw):
        os.unlink(raw)
    run([sys.executable, MKFFS2, "--out", raw, "--size-mb", str(REPO_MB)])
    work = os.path.join(BUILD, "toolchain-repo-stage")
    if os.path.isdir(work):
        shutil.rmtree(work)
    os.makedirs(work)
    shutil.copyfile(PKG, os.path.join(work, os.path.basename(PKG)))
    shutil.copyfile(SIDECAR, os.path.join(work, os.path.basename(SIDECAR)))
    with open(os.path.join(work, "SHA256SUMS"), "w") as fh:
        fh.write(f"{sha256_file(PKG)}  {os.path.basename(PKG)}\n")
    for name in sorted(os.listdir(work)):
        p = os.path.join(work, name)
        if os.path.isfile(p):
            run([HOSTFS, "--image", raw, "--put", p, "/" + name])
    run(["cp", raw, REPO_IMG])
    os.unlink(raw)
    shutil.rmtree(work, ignore_errors=True)
    return REPO_IMG


def build_target_volume(force: bool = False) -> str:
    """A fresh 2 GiB FFS2 target with the MBR partition table the kernel scans."""
    stamp = os.path.getmtime(__file__)
    if (not force and os.path.exists(TARGET_IMG)
            and os.path.getmtime(TARGET_IMG) >= stamp):
        print(f"toolchain-pkg: reusing {TARGET_IMG}", flush=True)
        return TARGET_IMG
    if os.path.exists(TARGET_IMG):
        os.unlink(TARGET_IMG)
    raw = os.path.join(BUILD, "toolchain-pkg-target.raw")
    if os.path.exists(raw):
        os.unlink(raw)
    run([sys.executable, MKFFS2, "--out", raw, "--size-mb", str(TARGET_MB)])
    if os.path.exists(TARGET_IMG):
        os.unlink(TARGET_IMG)
    sys.path.insert(0, os.path.join(ROOT, "tools", "toolchain"))
    import build_image  # noqa: E402
    build_image.partition_fs(raw, TARGET_IMG)
    os.unlink(raw)
    return TARGET_IMG


def write_report(root_stats: dict) -> None:
    report = {
        "package": PKG,
        "package_bytes": os.path.getsize(PKG),
        "package_sha256": sha256_file(PKG),
        # `--single` builds only the combined package; `--volumes` also builds
        # the standalone GCC package and the two FFS2 volumes.
        "gcc_package": GCC_PKG if os.path.exists(GCC_PKG) else None,
        "gcc_package_bytes": os.path.getsize(GCC_PKG)
        if os.path.exists(GCC_PKG) else None,
        "repository_image": REPO_IMG if os.path.exists(REPO_IMG) else None,
        "repository_image_bytes": os.path.getsize(REPO_IMG)
        if os.path.exists(REPO_IMG) else None,
        "target_image": TARGET_IMG if os.path.exists(TARGET_IMG) else None,
        "target_image_bytes": os.path.getsize(TARGET_IMG)
        if os.path.exists(TARGET_IMG) else None,
        "staged": root_stats,
    }
    with open(REPORT, "w") as fh:
        json.dump(report, fh, indent=2, sort_keys=True)
        fh.write("\n")
    print(f"toolchain-pkg: report {REPORT}", flush=True)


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
    ap.add_argument("--force", action="store_true",
                    help="rebuild artifacts even when the stamps look fresh")
    ap.add_argument("--gcc-only", action="store_true",
                    help="build only the standalone GCC 13.3.0 package "
                         "(coexists with the split repository)")
    ap.add_argument("--single", action="store_true",
                    help="build the whole staged tree as one FERRPKG2 package "
                         "(no split layers)")
    ap.add_argument("--volumes", action="store_true",
                    help="also build the single package plus the repository "
                         "and fresh target FFS2 volumes the package gate uses")
    ap.add_argument("--verify", action="store_true",
                    help="only re-verify the existing package")
    a = ap.parse_args(argv[1:])
    if a.verify:
        os.makedirs(OUT, exist_ok=True)
        need(PKG, "toolchain package")
        run([sys.executable, MKPKG, "--verify", PKG, "--sidecar", SIDECAR])
        print(f"toolchain-pkg: {PKG} verifies", flush=True)
        return 0
    if a.gcc_only:
        build_gcc_package(a.force)
        return 0
    if a.volumes:
        need(os.path.join(STAGE, "tc", "manifest.json"),
             "staged toolchain (run `make toolchain-image` first)")
        reuse = (not a.force and os.path.exists(PKG)
                 and os.path.exists(SIDECAR)
                 and os.path.getmtime(PKG)
                 >= os.path.getmtime(os.path.join(STAGE, "tc",
                                                  "manifest.json"))
                 and os.path.getmtime(PKG) >= os.path.getmtime(__file__))
        stats = {"reused": True} if reuse else assemble_root()
        build_single_package(a.force)
        build_gcc_package(a.force)
        build_repo_volume(a.force)
        build_target_volume(a.force)
        write_report(stats)
        return 0
    if a.single:
        need(os.path.join(STAGE, "tc", "manifest.json"),
             "staged toolchain (run `make toolchain-image` first)")
        reuse = (not a.force and os.path.exists(PKG)
                 and os.path.exists(SIDECAR)
                 and os.path.getmtime(PKG)
                 >= os.path.getmtime(os.path.join(STAGE, "tc",
                                                  "manifest.json")))
        stats = {"reused": True} if reuse else assemble_root()
        build_single_package(a.force)
        write_report(stats)
        return 0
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
