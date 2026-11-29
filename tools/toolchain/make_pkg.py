#!/usr/bin/env python3
"""Build the installable FerrumOS `.fpkg` set for the in-guest toolchain.

The v1 wire grammar is unchanged but the alpha.2 resource bounds are larger
than the original demo caps: 512 entries, 256 MiB per entry, 512 MiB payload
and a 640 MiB package file (`user/programs/pkg.rs`, `tools/mkpkg.py`).  The
toolchain is therefore shipped as real packages, not as a pre-built volume
that `pkg` cannot reproduce:

  ferrum-toolchain-libs-NN    glibc/runtime shared libraries, dash, ld.so
  ferrum-toolchain-llvm       clang/clang++/opt/llc/lli/lld and resource dir
  ferrum-toolchain-binutils   GNU as/ld.bfd/ar/nm/objcopy/...
  ferrum-toolchain-native-NN  native-ABI musl/libc++ runtime + ferrum-cc
  ferrum-toolchain-sysroot-NN glibc headers, crt objects and linker stubs
  ferrum-toolchain-python-runtime-NN
                              CPython 3.12.3 and its standard library
  ferrum-toolchain-node       Node.js 18.19.1 driver and libnode
  ferrum-toolchain-rustc      rustc 1.100.0 and the std sysroot
  ferrum-toolchain-meta       manifest, licenses and post-install check
  ferrum-toolchain-c          group: libs + llvm + binutils + native + sysroot
  ferrum-toolchain-python     group: libs + python
  ferrum-toolchain-node-group group: libs + node
  ferrum-toolchain-rust       group: libs + rust
  ferrum-toolchain            umbrella: the four groups + meta
  ferrum-toolchain-nodejs-builtins
                              the five libnode externalized builtins.  libnode
                              looks them up at /usr/share/nodejs; they install
                              below /disk and the environment links
                              /usr/share/nodejs to that directory

`pkg install ferrum-toolchain --repo /repo` resolves the umbrella's
dependencies (the guest resolver plans up to 32 packages) and installs them
into the fresh FFS2 mounted at /disk.  The Node builtins install under
/disk/usr/share/nodejs; the runtime links /usr/share/nodejs to that path.

Every package gets a v2 metadata sidecar; the repository gets a deterministic
index.json, SHA256SUMS and README.txt.  `--images` additionally writes:

  build/toolchain-repo.img    raw FFS2 holding the repository (read-only)
  build/toolchain-pkg-data.img
                              *fresh empty* 2.5 GiB FFS2 data volume (MBR
                              partition at LBA 135168); no toolchain bytes
  build/toolchain-pkg-boot.img
                              BIOS+ESP boot image with no data partition

Usage:
    python3 tools/toolchain/make_pkg.py [--repo DIR] [--images]
        [--images-only] [--no-fast-check]
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import shutil
import subprocess
import sys
import tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
BUILD = os.path.join(ROOT, "build")
STAGE = os.path.join(BUILD, "toolchain-stage")
NODE_ROOT = os.path.join(BUILD, "toolchain-node-root")
DEFAULT_REPO = os.path.join(BUILD, "toolchain-repo")
MKPKG = os.path.join(ROOT, "tools", "mkpkg.py")
MKPKGINDEX = os.path.join(ROOT, "tools", "mkpkgindex.py")
HOSTFS = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
MKFFS2 = os.path.join(ROOT, "tools", "mkffs2.py")
MKDISK = os.path.join(ROOT, "tools", "mkdisk.py")
FIXLAYOUT = os.path.join(ROOT, "tests", "net", "fix_layout.py")
REPO_IMG = os.path.join(BUILD, "toolchain-repo.img")
PKG_BOOT = os.path.join(BUILD, "toolchain-pkg-boot.img")
PKG_DATA = os.path.join(BUILD, "toolchain-pkg-data.img")
DATA_MB = 2560

VERSION = "1.0.0"
LICENSE = ("MIT AND Apache-2.0 WITH LLVM-exception AND LGPL-2.1-or-later "
           "AND GPL-3.0-or-later WITH GCC-exception-3.1 AND PSF-2.0 "
           "AND BSD-3-Clause")
MAINTAINER = "FerrumOS toolchain <toolchain@ferrum.local>"

# Keep packages comfortably below the format limits and below a single
# package-build process's memory budget.  A 208 MiB Rust libLLVM is the
# largest single file.
CHUNK_BYTES = 224 * 1024 * 1024
CHUNK_FILES = 512

# Python's test suite, IDLE/tkinter demo trees and the static libpython
# archives are not needed to run scripts and would add ~40 MiB and ~150
# files.  The extension modules in lib-dynload stay.
PYTHON_DROP = (
    "tc/python/lib/python3.12/test/",
    "tc/python/lib/python3.12/idlelib/",
    "tc/python/lib/python3.12/tkinter/",
    "tc/python/lib/python3.12/turtledemo/",
    "tc/python/lib/python3.12/ensurepip/",
    "tc/python/lib/python3.12/config-3.12-x86_64-linux-gnu/",
)


def run(cmd, **kw):
    print("+ " + " ".join(str(c) for c in cmd), flush=True)
    subprocess.run(cmd, check=True, **kw)


def sha256(path):
    h = hashlib.sha256()
    with open(path, "rb") as fh:
        for chunk in iter(lambda: fh.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


class File:
    __slots__ = ("src", "rel", "size")

    def __init__(self, src, rel, size):
        self.src = src
        self.rel = rel
        self.size = size


class Part:
    def __init__(self, name, description, files, deps=None):
        self.name = name
        self.description = description
        self.files = files
        self.deps = deps or []
        self.size = sum(f.size for f in files)

    @property
    def root(self):
        return os.path.join(BUILD, "toolchain-pkg-roots", self.name)


def walk(base: str, prefix: str = "") -> list[File]:
    out = []
    for dp, _dirs, files in os.walk(base):
        for name in sorted(files):
            src = os.path.join(dp, name)
            if not os.path.isfile(src):
                continue
            rel = os.path.relpath(src, base).replace(os.sep, "/")
            if prefix:
                rel = prefix + "/" + rel
            if any(rel.startswith(p) for p in PYTHON_DROP):
                continue
            out.append(File(src, rel, os.path.getsize(src)))
    return out


def chunk(files: list[File], prefix: str, description: str) -> list[Part]:
    files = sorted(files, key=lambda f: f.rel.encode())
    bins: list[list[File]] = []
    cur: list[File] = []
    cur_bytes = 0
    for f in files:
        if cur and (cur_bytes + f.size > CHUNK_BYTES or len(cur) >= CHUNK_FILES):
            bins.append(cur)
            cur, cur_bytes = [], 0
        if f.size > CHUNK_BYTES and not cur:
            bins.append([f])
            continue
        cur.append(f)
        cur_bytes += f.size
    if cur:
        bins.append(cur)
    if not bins:
        raise SystemExit(f"toolchain: no files for {prefix}")
    parts = []
    width = 2
    for i, files in enumerate(bins, 1):
        name = f"{prefix}-{i:0{width}d}" if len(bins) > 1 else prefix
        parts.append(Part(name, description, files))
        print(f"  {name:34s} {len(files):4d} files "
              f"{sum(f.size for f in files)/1048576:7.1f} MiB", flush=True)
    return parts


def marker(title: str, text: str) -> File:
    d = tempfile.mkdtemp(prefix="ferrum-toolchain-marker-")
    p = os.path.join(d, "marker.txt")
    with open(p, "w") as fh:
        fh.write(title + "\n" + "=" * len(title) + "\n\n" + text + "\n")
    return File(p, "tc/pkg/groups/" + title.lower().replace(" ", "-") +
                ".txt", os.path.getsize(p))


def build_parts() -> tuple[list[Part], list[Part]]:
    if not os.path.isdir(STAGE):
        raise SystemExit(
            f"toolchain: missing {STAGE}; run "
            "`python3 tools/toolchain/build_image.py --stage-only` first")
    if not os.path.isdir(NODE_ROOT):
        raise SystemExit(
            f"toolchain: missing {NODE_ROOT}; restage with build_image.py")

    print("toolchain: grouping the staged tree into packages", flush=True)
    lib_files = []
    for sub in ("bin/dash", "lib64"):
        p = os.path.join(STAGE, sub)
        if os.path.isfile(p):
            lib_files.append(File(p, sub, os.path.getsize(p)))
        elif os.path.isdir(p):
            lib_files += walk(p, sub)
    lib_files += walk(os.path.join(STAGE, "lib"), "lib")
    libs = chunk(lib_files, "ferrum-toolchain-libs",
                 "glibc and runtime shared libraries, dash and ld.so")

    llvm_files = []
    for sub in ("tc/bin", "tc/lib", "tc/wrap", "tc/src", "tc/out"):
        p = os.path.join(STAGE, sub)
        if os.path.isdir(p):
            llvm_files += walk(p, sub)
    llvm_files.append(File(os.path.join(STAGE, "tc", "README.txt"),
                           "tc/README.txt",
                           os.path.getsize(os.path.join(STAGE, "tc",
                                                        "README.txt"))))
    llvm = Part("ferrum-toolchain-llvm",
                "Clang 18.1.3, LLVM tools, lld, builtin headers and wrappers",
                llvm_files)

    binutils = Part("ferrum-toolchain-binutils",
                    "GNU binutils 2.42 (as, ld.bfd, ar, nm, objcopy, ...)",
                    walk(os.path.join(STAGE, "tc", "binutils"),
                         "tc/binutils"))

    native = chunk(walk(os.path.join(STAGE, "tc", "native"), "tc/native"),
                   "ferrum-toolchain-native",
                   "native-ABI musl/libc++ runtime, headers and ferrum-cc")

    sysroot = chunk(walk(os.path.join(STAGE, "tc", "sysroot"), "tc/sysroot"),
                    "ferrum-toolchain-sysroot",
                    "glibc 2.39 and libstdc++ 13 headers, crt objects and "
                    "linker stubs")

    python = chunk(walk(os.path.join(STAGE, "tc", "python"), "tc/python"),
                   "ferrum-toolchain-python-runtime",
                   "CPython 3.12.3 and its standard library")

    node = Part("ferrum-toolchain-node",
                "Node.js 18.19.1 driver",
                walk(os.path.join(STAGE, "tc", "node"), "tc/node"))
    rust = Part("ferrum-toolchain-rustc",
                "rustc 1.100.0 and the x86_64-unknown-linux-gnu std sysroot",
                walk(os.path.join(STAGE, "tc", "rust"), "tc/rust"))

    meta_files = walk(os.path.join(STAGE, "tc", "licenses"), "tc/licenses")
    meta_files.append(File(os.path.join(STAGE, "tc", "manifest.json"),
                           "tc/pkg/manifest.json",
                           os.path.getsize(os.path.join(STAGE, "tc",
                                                        "manifest.json"))))
    gate = tempfile.mkdtemp(prefix="ferrum-toolchain-meta-")
    readme = os.path.join(gate, "README.txt")
    checks = os.path.join(gate, "check.sh")
    with open(readme, "w") as fh:
        fh.write(
            "FerrumOS in-guest toolchain (installed as .fpkg packages)\n"
            "==========================================================\n\n"
            "Run the wrappers through the Linux ABI from the FerrumOS shell:\n\n"
            "  linux /disk/bin/dash /disk/tc/wrap/clang --version\n"
            "  linux /disk/bin/dash /disk/tc/wrap/clang -O2 /disk/tc/src/hello.c -o /disk/tc/out/hello\n"
            "  linux /disk/tc/out/hello\n"
            "  linux /disk/bin/dash /disk/tc/wrap/clang++ -std=c++17 /disk/tc/src/cxx17.cpp -o /disk/tc/out/cxx17\n"
            "  linux /disk/tc/out/cxx17\n"
            "  linux /disk/bin/dash /disk/tc/wrap/python3 /disk/tc/src/hello.py\n"
            "  linux /disk/bin/dash /disk/tc/wrap/node /disk/tc/src/hello.js\n"
            "  linux /disk/bin/dash /disk/tc/wrap/rustc /disk/tc/src/hello.rs -o /disk/tc/out/rusthello\n"
            "  linux /disk/tc/out/rusthello\n"
            "  linux /disk/bin/dash /disk/tc/wrap/ferrum-cc /disk/tc/native/src/native_hello.c -o /disk/tc/out/native-hello\n"
            "  run /disk/tc/out/native-hello\n\n"
            "Node.js externalized builtins are installed by the separate\n"
            "ferrum-toolchain-nodejs-builtins package under /disk.  libnode\n"
            "looks them up at /usr/share/nodejs, so create the environment\n"
            "link once:\n\n"
            "  run /bin/mkdir -p /usr/share\n"
            "  run /bin/ln -s /disk/usr/share/nodejs /usr/share/nodejs\n\n"
            "Post-install check:\n"
            "  linux /disk/bin/dash /disk/tc/pkg/check.sh\n")
    with open(checks, "w") as fh:
        fh.write(
            "#!/disk/bin/dash\n"
            "set -e\n"
            "echo 'ferrum-toolchain 1.0.0 (Linux ABI, installed packages)'\n"
            "/disk/tc/bin/clang --version\n"
            "/disk/tc/bin/ld.lld --version\n"
            "/disk/tc/binutils/bin/as --version\n"
            "/disk/tc/rust/bin/rustc --version\n"
            "/disk/tc/python/bin/python3.12 --version\n"
            "/disk/tc/node/bin/node --version\n"
            "echo 'ferrum-toolchain check OK'\n")
    os.chmod(checks, 0o755)
    meta_files.append(File(readme, "tc/pkg/README.txt",
                           os.path.getsize(readme)))
    meta_files.append(File(checks, "tc/pkg/check.sh",
                           os.path.getsize(checks)))
    meta = Part("ferrum-toolchain-meta",
                "toolchain manifest, licenses and post-install check", meta_files)

    builtins = Part(
        "ferrum-toolchain-nodejs-builtins",
        "five libnode externalized builtins below /usr/share/nodejs",
        walk(NODE_ROOT))

    parts = libs + [llvm, binutils] + native + sysroot + python + [node, rust, meta]
    groups = []
    c_deps = ([p.name for p in libs + native + sysroot]
              + [llvm.name, binutils.name])
    if len(c_deps) > 16:
        raise SystemExit("toolchain: C group exceeds 16 dependencies")
    groups.append(Part("ferrum-toolchain-c",
                       "Clang/LLVM/lld, GNU binutils, the native C/C++ runtime "
                       "and the glibc/libstdc++ sysroot",
                       [marker("C toolchain group",
                               "Installs ferrum-toolchain-llvm, binutils, the "
                               "native runtime, the runtime\nlibraries and the "
                               "C/C++ sysroot.")],
                       c_deps))
    p_deps = [p.name for p in libs + python]
    groups.append(Part("ferrum-toolchain-python",
                       "CPython 3.12 and its runtime libraries",
                       [marker("Python runtime group",
                               "Installs the CPython packages and runtime "
                               "libraries.")], p_deps))
    n_deps = [p.name for p in libs] + [node.name]
    groups.append(Part("ferrum-toolchain-node-group",
                       "Node.js 18 and its runtime libraries",
                       [marker("Node runtime group",
                               "Installs Node.js, libnode and runtime "
                               "libraries.  Install\n"
                               "ferrum-toolchain-nodejs-builtins separately, "
                               "then link /usr/share/nodejs.")], n_deps))
    r_deps = [p.name for p in libs] + [rust.name]
    groups.append(Part("ferrum-toolchain-rust",
                       "rustc 1.100 and its runtime libraries",
                       [marker("Rust runtime group",
                               "Installs rustc, the std sysroot and runtime "
                               "libraries.")], r_deps))
    umbrella = Part(
        "ferrum-toolchain",
        "complete in-guest Clang/LLVM, GNU binutils, native SDK, CPython, "
        "Node.js and rustc toolchain",
        [marker("FerrumOS in-guest toolchain",
                "Meta package: depends on the C toolchain, Python, Node and "
                "Rust groups plus\nthe manifest/license package.  Install the "
                "Node builtins separately and link /usr/share/nodejs.")],
        [p.name for p in groups] + [meta.name])
    total = len(parts) + len(groups) + 1
    if total > 32:
        raise SystemExit(f"toolchain: {total} packages exceeds the resolver's "
                         "32-package plan")
    return parts + groups + [umbrella], [builtins]


def stage_part(part: Part) -> None:
    root = part.root
    if os.path.isdir(root):
        shutil.rmtree(root)
    for f in part.files:
        dst = os.path.join(root, f.rel)
        os.makedirs(os.path.dirname(dst), exist_ok=True)
        try:
            os.link(f.src, dst)
        except OSError:
            shutil.copyfile(f.src, dst)
        os.chmod(dst, os.stat(f.src).st_mode & 0o7777)


def build_package(part: Part, repo: str) -> str:
    stage_part(part)
    mdir = os.path.join(BUILD, "toolchain-pkg-manifests")
    os.makedirs(mdir, exist_ok=True)
    manifest = {
        "name": part.name,
        "version": VERSION,
        "description": part.description,
        "license": LICENSE,
        "maintainer": MAINTAINER,
        "arch": "x86_64",
        "depends": part.deps,
        "scripts": None,
        "signature": None,
    }
    mpath = os.path.join(mdir, part.name + ".json")
    with open(mpath, "w") as fh:
        json.dump(manifest, fh, indent=2, sort_keys=True)
        fh.write("\n")
    out = os.path.join(repo, f"{part.name}-{VERSION}-x86_64.fpkg")
    run([sys.executable, MKPKG, "--root", part.root,
         "--manifest", mpath, "--out", out])
    run([sys.executable, MKPKG, "--verify", out])
    shutil.rmtree(part.root, ignore_errors=True)
    print(f"toolchain: {os.path.basename(out)} "
          f"{os.path.getsize(out)/1048576:.1f} MiB", flush=True)
    return out


def build_repo(repo: str) -> list[str]:
    if os.path.isdir(repo):
        shutil.rmtree(repo)
    os.makedirs(repo)
    parts, root_parts = build_parts()
    outputs = [build_package(p, repo) for p in parts]
    root_outputs = [build_package(p, repo) for p in root_parts]
    run([sys.executable, MKPKGINDEX, "--dir", repo, "--strict",
         "--require-canonical"])
    with open(os.path.join(repo, "SHA256SUMS"), "w") as fh:
        for p in outputs + root_outputs:
            fh.write(f"{sha256(p)}  {os.path.basename(p)}\n")
    with open(os.path.join(repo, "README.txt"), "w") as fh:
        fh.write(
            "FerrumOS in-guest toolchain repository\n"
            "======================================\n\n"
            "Every runtime is a real .fpkg package; the fresh data volume\n"
            "contains no toolchain bytes before installation.\n\n"
            "  mount ffs2 vd1 /repo ro\n"
            "  run /bin/pkg install /repo/<payload>.fpkg   (dependency leaves)\n"
            "  run /bin/pkg install ferrum-toolchain --repo /repo\n"
            "  run /bin/pkg install ferrum-toolchain-nodejs-builtins "
            "--repo /repo\n"
            "  run /bin/mkdir -p /usr/share\n"
            "  run /bin/ln -s /disk/usr/share/nodejs /usr/share/nodejs\n"
            "  run /bin/pkg check\n"
            "  linux /disk/bin/dash /disk/tc/pkg/check.sh\n\n"
            "`pkg install ferrum-toolchain --repo /repo` resolves the C,\n"
            "Python, Node and Rust groups, which in turn resolve the runtime\n"
            "library, sysroot, native-runtime and Rust payload packages.\n"
            "libnode reads /usr/share/nodejs, so after installing the five\n"
            "externalized builtins create the environment link:\n"
            "  mkdir -p /usr/share && ln -s /disk/usr/share/nodejs "
            "/usr/share/nodejs\n")
    print(f"toolchain: repository {repo}", flush=True)
    return outputs + root_outputs


def partition_fs(raw_img, out_img):
    """Same MBR layout the kernel's data-partition auto-mount expects."""
    part_lba = 135168
    ss = 512
    sectors = os.path.getsize(raw_img) // ss
    total = (part_lba + sectors) * ss

    def chs(lba):
        heads, spt = 255, 63
        c = lba // (heads * spt)
        h = (lba // spt) % heads
        s = (lba % spt) + 1
        return bytes([h, s | ((c >> 2) & 0xC0), c & 0xFF])

    mbr = bytearray(512)
    e = 0x1BE
    mbr[e + 1:e + 4] = chs(part_lba)
    mbr[e + 4] = 0x99
    mbr[e + 5:e + 8] = chs(part_lba + sectors - 1)
    mbr[e + 8:e + 12] = part_lba.to_bytes(4, "little")
    mbr[e + 12:e + 16] = sectors.to_bytes(4, "little")
    mbr[510:512] = b"\x55\xaa"
    if os.path.exists(out_img):
        os.unlink(out_img)
    with open(out_img, "wb") as dst, open(raw_img, "rb") as src:
        dst.truncate(total)
        dst.write(mbr)
        dst.seek(part_lba * ss)
        while True:
            data = src.read(1 << 20)
            if not data:
                break
            if any(data):
                dst.write(data)
            else:
                dst.seek(len(data), 1)
    print(f"toolchain: partitioned volume {out_img} "
          f"({total/1048576:.1f} MiB, partition at LBA {part_lba})", flush=True)


def build_repo_image(repo: str) -> None:
    need = sum(os.path.getsize(os.path.join(repo, n))
               for n in os.listdir(repo)
               if n.endswith(".fpkg"))
    size_mb = max(512, (need // 1048576) + 160)
    raw = REPO_IMG + ".raw"
    if os.path.exists(raw):
        os.unlink(raw)
    run([sys.executable, MKFFS2, "--out", raw, "--size-mb", str(size_mb)],
        stdout=subprocess.DEVNULL)
    names = sorted(os.listdir(repo))
    batch, batch_bytes = [], 0

    def flush(items):
        plist = tempfile.NamedTemporaryFile("w", suffix=".tsv",
                                            delete=False)
        try:
            for p, guest in items:
                plist.write(f"{p}\t{guest}\n")
            plist.close()
            run([HOSTFS, "--image", raw, "--put-list", plist.name],
                stdout=subprocess.DEVNULL)
        finally:
            os.unlink(plist.name)

    for name in names:
        p = os.path.join(repo, name)
        if not os.path.isfile(p):
            continue
        sz = os.path.getsize(p)
        if batch and batch_bytes + sz > 160 * 1024 * 1024:
            flush(batch)
            batch, batch_bytes = [], 0
        batch.append((p, f"/{name}"))
        batch_bytes += sz
    if batch:
        flush(batch)
    run([HOSTFS, "--image", raw, "--check"], stdout=subprocess.DEVNULL)
    partition_fs(raw, REPO_IMG)
    os.unlink(raw)


def build_fresh_storage() -> None:
    for name, what in (("stage1.bin", "BIOS stage1"),
                       ("stage2.bin", "BIOS stage2"),
                       ("kernel.bin", "kernel"),
                       ("efi-fat.img", "ESP")):
        p = os.path.join(BUILD, name)
        if not os.path.exists(p):
            raise SystemExit(f"toolchain: missing {what} {p}")
    data = PKG_DATA + ".raw"
    if os.path.exists(data):
        os.unlink(data)
    run([sys.executable, MKFFS2, "--out", data, "--size-mb", str(DATA_MB)],
        stdout=subprocess.DEVNULL)
    # A nonzero partition start keeps the FFS2 superblock writable on a
    # whole-disk image (LBA 0 is the protected MBR).
    partition_fs(data, PKG_DATA)
    os.unlink(data)
    run([sys.executable, MKDISK,
         "--stage1", os.path.join(BUILD, "stage1.bin"),
         "--stage2", os.path.join(BUILD, "stage2.bin"),
         "--kernel", os.path.join(BUILD, "kernel.bin"),
         "--efi", os.path.join(BUILD, "efi-fat.img"),
         "--out", PKG_BOOT, "--size-mb", "256"], stdout=subprocess.DEVNULL)
    run([sys.executable, FIXLAYOUT, "--image", PKG_BOOT,
         "--kernel", os.path.join(BUILD, "kernel.bin"),
         "--esp", os.path.join(BUILD, "efi-fat.img"),
         "--size-mb", "256"], stdout=subprocess.DEVNULL)
    for img, label in ((PKG_BOOT, "boot"), (PKG_DATA, "fresh data")):
        print(f"toolchain: {label} image {img} "
              f"({os.path.getsize(img)/1048576:.1f} MiB apparent, "
              f"{os.stat(img).st_blocks*512/1048576:.1f} MiB on disk)",
              flush=True)


def summary(outputs: list[str]) -> None:
    data = {
        "version": VERSION,
        "packages": [
            {"name": os.path.basename(p),
             "size": os.path.getsize(p),
             "sha256": sha256(p)}
            for p in sorted(outputs)
        ],
        "kernel_sha256": sha256(os.path.join(BUILD, "kernel.bin")),
        "kernel_size": os.path.getsize(os.path.join(BUILD, "kernel.bin")),
    }
    for img in (REPO_IMG, PKG_BOOT, PKG_DATA):
        if os.path.exists(img):
            data[os.path.basename(img)] = {
                "size": os.path.getsize(img),
                "sha256": sha256(img),
            }
    path = os.path.join(BUILD, "toolchain-pkg-summary.json")
    with open(path, "w") as fh:
        json.dump(data, fh, indent=2, sort_keys=True)
        fh.write("\n")
    print(f"toolchain: summary {path}", flush=True)


def main(argv):
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--repo", default=DEFAULT_REPO)
    ap.add_argument("--images", action="store_true",
                    help="also build the repository and fresh storage images")
    ap.add_argument("--images-only", action="store_true",
                    help="keep the existing packages/index and rebuild the "
                         "repository and fresh storage images")
    ap.add_argument("--no-fast-check", action="store_true")
    a = ap.parse_args(argv[1:])
    if not a.no_fast_check:
        sys.path.insert(0, os.path.join(ROOT, "tools"))
        import crc32c_fast
        crc32c_fast.require_fast()
    if a.images_only:
        outputs = [os.path.join(a.repo, n) for n in sorted(os.listdir(a.repo))
                   if n.endswith(".fpkg")]
        if not outputs:
            raise SystemExit(f"toolchain: no packages in {a.repo}")
        print(f"toolchain: reusing {len(outputs)} packages in {a.repo}",
              flush=True)
    else:
        outputs = build_repo(a.repo)
    if a.images:
        for tool, what in ((HOSTFS, "hostfs (run make hostfs)"),
                           (MKFFS2, "mkffs2"), (MKDISK, "mkdisk"),
                           (FIXLAYOUT, "fix_layout")):
            if not os.path.exists(tool):
                raise SystemExit(f"toolchain: missing {what}: {tool}")
        build_repo_image(a.repo)
        build_fresh_storage()
    summary(outputs)
    print(f"toolchain: {len(outputs)} packages in {a.repo}", flush=True)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
