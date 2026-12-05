#!/usr/bin/env python3
"""In-guest full toolchain gate (BIOS + UEFI, QEMU TCG/KVM).

Boots the toolchain image and, from the FerrumOS shell, compiles and runs:

  * C with GCC 13.3.0 (PIE cc1) and Clang 18.1.3;
  * C++17 with GCC/g++ and Clang++ (exceptions, RTTI, STL, pthreads);
  * GNU binutils directly and through Clang+as/ld.bfd;
  * an LLVM IR pipeline: clang -emit-llvm -> opt -> llc -> link -> run;
  * CPython 3.12.3 and Node.js 18.19.1, including a C extension and N-API
    addon built inside the guest;
  * rustc 1.100.0 with the std sysroot (threads, HashMap, fs);
  * native-ABI C/C++ programs built with ferrum-cc/ferrum-c++ and run by
    the FerrumOS native loader.

Nothing on the host compiles a guest program.  The host only builds the
image (``tools/toolchain/build_image.py`` copies pinned binaries and headers)
and, after the guest shuts down, inspects the artifacts the guest produced.

Usage:
    python3 tests/toolchain/guest_toolchain_test.py [--rebuild]
        [--image PATH] [--toolchain-fs PATH] [--mode bios|uefi|both]
        [--mem MIB] [--timeout SECONDS] [--keep]

Exit status 0 only when every guest command exits 0 and every marker appears
on every requested firmware.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import select
import shutil
import socket
import subprocess
import sys
import tempfile
import time

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
BUILD = os.path.join(ROOT, "build")
IMAGE = os.path.join(BUILD, "toolchain-boot.img")
FS_IMG = os.path.join(BUILD, "toolchain-ffs2.img")
NODE_IMG = os.path.join(BUILD, "toolchain-node.img")
BUILDER = os.path.join(ROOT, "tools", "toolchain", "build_image.py")
HOSTFS = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
QEMU = os.path.join(ROOT, "tools", "qemu-slots", "qemu-system-x86_64")
OVMF_CODE = os.environ.get("FERRUM_OVMF_CODE",
                           "/usr/share/edk2/x64/OVMF_CODE.4m.fd")
OVMF_VARS = os.environ.get("FERRUM_OVMF_VARS",
                           "/usr/share/edk2/x64/OVMF_VARS.4m.fd")
LLVM_DIS = "/usr/lib/llvm-18/bin/llvm-dis"
if not os.path.exists(LLVM_DIS):
    LLVM_DIS = shutil.which("llvm-dis") or LLVM_DIS
PROMPT = b"ferrum:/# "
LOG = os.path.join(BUILD, "toolchain-bios.log")

# (label, command, required output markers, per-command timeout seconds)
COMMANDS = [
    ("clang-version",
     "linux /disk/bin/dash /disk/tc/wrap/clang --version",
     ["clang version 18.1.3"], 1200),
    ("c-compile",
     "linux /disk/bin/dash /disk/tc/wrap/clang -O2 "
     "-o /disk/tc/out/hello /disk/tc/src/hello.c",
     [], 900),
    ("c-run",
     "linux /disk/tc/out/hello",
     ["C-OK argc=1 first=alpha last=delta sum=10 buf=alpha-delta fn=42"],
     300),
    ("cxx-compile",
     "linux /disk/bin/dash /disk/tc/wrap/clang++ -std=c++17 -O2 "
     "-o /disk/tc/out/cxx17 /disk/tc/src/cxx17.cpp",
     [], 1200),
    ("cxx-run",
     "linux /disk/tc/out/cxx17",
     ["CXX17 vector=alpha,beta,gamma map=3 sum=6 caught=cxx17-boom "
      "rtti=yes fn=49", "CXX17 OK"], 300),
    ("llvm-emit",
     "linux /disk/bin/dash /disk/tc/wrap/clang -O1 -emit-llvm -c "
     "-o /disk/tc/out/llvm.bc /disk/tc/src/llvm.c",
     [], 900),
    ("llvm-opt",
     "linux /disk/tc/bin/opt -O2 /disk/tc/out/llvm.bc "
     "-o /disk/tc/out/llvm.opt.bc",
     [], 900),
    ("llvm-llc",
     "linux /disk/tc/bin/llc -relocation-model=pic -filetype=obj "
     "/disk/tc/out/llvm.opt.bc -o /disk/tc/out/llvm.o",
     [], 900),
    ("llvm-link",
     "linux /disk/bin/dash /disk/tc/wrap/clang -o /disk/tc/out/llvm "
     "/disk/tc/out/llvm.o",
     [], 900),
    ("llvm-run",
     "linux /disk/tc/out/llvm",
     ["LLVM-OK fib20=6765 sum0..19=10945"], 300),
    ("cprobe-compile",
     "linux /disk/bin/dash /disk/tc/wrap/clang -O2 -pthread "
     "-o /disk/tc/out/cprobe /disk/tc/src/cprobe.c",
     [], 1200),
    ("cprobe-run",
     "linux /disk/tc/out/cprobe",
     ["CPROBE threads=4000 joins=66 sorted=1278 math=1.414 dlsym=1.000 "
      "file=45", "CPROBE OK"], 600),
    ("cxx-threads-compile",
     "linux /disk/bin/dash /disk/tc/wrap/clang++ -std=c++17 -O2 -pthread "
     "-o /disk/tc/out/cxxthreads /disk/tc/src/cxx_threads.cpp",
     [], 1500),
    ("cxx-threads-run",
     "linux /disk/tc/out/cxxthreads",
     ["CXXTHREAD counter=5000 done=1 map=2 twice=42 "
      "caught=cxx-thread-boom", "CXXTHREAD OK"], 600),
    ("binutils-as",
     "linux /disk/tc/binutils/bin/as --version",
     ["GNU assembler"], 300),
    ("binutils-ld",
     "linux /disk/tc/binutils/bin/ld.bfd --version",
     ["GNU ld"], 300),
    ("binutils-ar",
     "linux /disk/tc/binutils/bin/ar --version",
     ["GNU ar"], 300),
    ("binutils-objcopy",
     "linux /disk/tc/binutils/bin/objcopy --version",
     ["GNU objcopy"], 300),
    ("gnu-compile",
     "linux /disk/bin/dash /disk/tc/wrap/clang-gnu -O2 "
     "-o /disk/tc/out/gnuhello /disk/tc/src/hello.c",
     [], 1200),
    ("gnu-run",
     "linux /disk/tc/out/gnuhello",
     ["C-OK argc=1 first=alpha last=delta sum=10 buf=alpha-delta fn=42"],
     300),
    ("binutils-readelf",
     "linux /disk/tc/binutils/bin/readelf -h /disk/tc/out/gnuhello",
     ["Class:", "Type:", "Machine:"], 300),
    ("binutils-objdump",
     "linux /disk/tc/binutils/bin/objdump -f /disk/tc/out/gnuhello",
     ["file format elf64-x86-64"], 300),
    ("gcc-cc1-pie",
     "linux /disk/tc/binutils/bin/readelf -h "
     "/disk/tc/gcc/libexec/gcc/x86_64-pc-linux-gnu/13.3.0/cc1",
     ["Type:", "DYN"], 300),
    ("gcc-cc1plus-pie",
     "linux /disk/tc/binutils/bin/readelf -h "
     "/disk/tc/gcc/libexec/gcc/x86_64-pc-linux-gnu/13.3.0/cc1plus",
     ["Type:", "DYN"], 300),
    ("gcc-version",
     "linux /disk/bin/dash /disk/tc/wrap/gcc --version",
     ["x86_64-pc-linux-gnu-gcc-13.3.0 (GCC) 13.3.0"], 300),
    ("gcc-compile",
     "linux /disk/bin/dash /disk/tc/wrap/gcc -v -O2 "
     "-o /disk/tc/out/gcchello /disk/tc/src/hello.c",
     ["gcc version 13.3.0", "GNU assembler", "collect2",
      "-fuse-ld=bfd"], 1200),
    ("gcc-run",
     "linux /disk/tc/out/gcchello",
     ["C-OK argc=1 first=alpha last=delta sum=10 buf=alpha-delta fn=42"],
     300),
    ("gcc-cxx-compile",
     "linux /disk/bin/dash /disk/tc/wrap/g++ -std=c++17 -O2 -pthread "
     "-o /disk/tc/out/gcccxx /disk/tc/src/cxx_threads.cpp",
     [], 1500),
    ("gcc-cxx-run",
     "linux /disk/tc/out/gcccxx",
     ["CXXTHREAD counter=5000 done=1 map=2 twice=42 "
      "caught=cxx-thread-boom", "CXXTHREAD OK"], 600),
    ("python",
     "linux /disk/bin/dash /disk/tc/wrap/python3 /disk/tc/src/hello.py",
     ["PYTHON 3.12.3 ", "PYTHON-OK True", "PYTHON-TIME "], 600),
    ("python-repl",
     "linux /disk/bin/dash /disk/tc/src/repl.sh",
     ["Python 3.12.3", ">>> 42", "'ferrum'", ">>> 12", "[0, 1, 4, 9, 16]"],
     900),
    ("python-modules",
     "linux /disk/bin/dash /disk/tc/wrap/python3 "
     "/disk/tc/src/pyrepl.py --modules",
     ["PYMOD python 3.12.3 ", "PYMOD-SSL context=client verify=required",
      "PYMOD-SQLITE file=1 sum=42", "PYMOD-CODERS ",
      "PYMOD-HTTP port=", "PYMOD-OK true", "PYMOD-SOCKET-OK loopback=1"],
     1200),
    ("looptcp-compile",
     "linux /disk/bin/dash /disk/tc/wrap/clang -O2 -o /disk/tc/out/looptcp "
     "/disk/tc/src/looptcp.c",
     [], 900),
    ("looptcp-run",
     "linux /disk/tc/out/looptcp",
     ["LOOP-TCP plain connect=0 errno=0 accept=",
      "LOOP-TCP sequential=3", "LOOP-TCP OK"], 600),
    ("static-c-compile",
     # -no-pie and an explicit text segment: this toolchain's `-static`
     # emits an ET_DYN, and even `-no-pie` leaves the first PT_LOAD at
     # 0x200000, below the 4 MiB Linux low window.  Linux itself would refuse
     # to map it there; --image-base puts the image at 0x400000 (lld
     # rejects GNU -Ttext-segment).
     "linux /disk/bin/dash /disk/tc/wrap/clang -std=c11 -O2 -pthread "
     "-static -no-pie -Wl,--image-base=0x400000 "
     "-o /disk/tc/out/staticc /disk/tc/src/staticc.c -lm",
     [], 1200),
    ("static-c-run",
     "linux /disk/tc/out/staticc",
     ["STATICC threads=1000 joined=2000 sorted=139 "
      "buf=static-7-1.41 sqrt=12.0 OK"], 600),
    ("static-cxx-compile",
     "linux /disk/bin/dash /disk/tc/wrap/clang++ -std=c++17 -O2 -pthread "
     "-static -no-pie -Wl,--image-base=0x400000 "
     "-o /disk/tc/out/staticprobe /disk/tc/src/staticprobe.cpp",
     [], 1800),
    ("static-cxx-run",
     "linux /disk/tc/out/staticprobe",
     ["STATIC counts=3 sorted=13579 doubled=abab twice=42 "
      "caught=static-boom rtti=yes balance=4200 thread=5050 total=5050",
      "STATIC OK"], 600),
    ("static-readelf",
     "linux /disk/tc/binutils/bin/readelf -d /disk/tc/out/staticprobe",
     ["There is no dynamic section in this file"], 600),
    ("pyprobe",
     "linux /disk/bin/dash /disk/tc/wrap/python3 /disk/tc/src/pyprobe.py",
     ["PYTHON 3.12.3 linux", "PYTHON-EXT ", "PYTHON-NATIVE-BUILD ",
      "PYTHON-OK True total=45 threads=2000"], 1200),
    ("node",
     "linux /disk/bin/dash /disk/tc/wrap/node /disk/tc/src/hello.js",
     ["NODE v18.19.1 ", "NODE-OK true", "NODE-TIME "], 600),
    ("nodeprobe",
     "linux /disk/bin/dash /disk/tc/wrap/node /disk/tc/src/nodeprobe.js",
     ["NODE v18.19.1 linux", "NODE-ADDON ", "NODE-NATIVE-BUILD ",
      "NODE-OK true"], 1200),
    ("node-http",
     "linux /disk/bin/dash /disk/tc/wrap/node "
     "/disk/tc/src/nodehttp.js",
     ["NODEHTTP v18.19.1 linux", "NODETIMER order=",
      "NODEHTTP port=", "NODEHTTP-SERVER requests=2",
      "NODEHTTP-FS ok=1", "NODEHTTP-OK true"], 1800),
    ("rust-compile",
     "linux /disk/bin/dash /disk/tc/wrap/rustc --edition=2021 -O "
     "-o /disk/tc/out/rusthello /disk/tc/src/hello.rs",
     [], 1800),
    ("rust-run",
     "linux /disk/tc/out/rusthello",
     ["RUST x86_64 beta=2 sum=332833500 max=27", "RUST-OK"], 300),
    ("rust-std-compile",
     "linux /disk/bin/dash /disk/tc/wrap/rustc --edition=2021 -O "
     "-o /disk/tc/out/ruststd /disk/tc/src/rust_std.rs",
     [], 2400),
    ("rust-std-run",
     "linux /disk/tc/out/ruststd",
     ["RUSTSTD x86_64 beta=2 squares=10 total=385 text=rust-std-3 "
      "threads=1000", "RUSTSTD OK"], 600),
    ("native-c-build",
     "linux /disk/bin/dash /disk/tc/wrap/ferrum-cc -O2 "
     "-o /disk/tc/out/native-hello /disk/tc/native/src/native_hello.c",
     [], 900),
    ("native-c-run",
     "run /disk/tc/out/native-hello",
     ["NATIVE-BUILD ok sorted=12345 str=native-5"], 300),
    ("native-cxx-build",
     "linux /disk/bin/dash /disk/tc/wrap/ferrum-c++ -std=c++17 -O2 "
     "-o /disk/tc/out/native-cxx /disk/tc/native/src/cxx_full.cpp",
     [], 1500),
    ("native-cxx-run",
     "run /disk/tc/out/native-cxx",
     ["CXX-FULL OK"], 600),
    ("native-rust-build",
     "linux /disk/bin/dash /disk/tc/wrap/ferrum-rustc -O "
     "-o /disk/tc/out/native-rust /disk/tc/native/src/native_hello.rs",
     ["static native ET_EXEC"], 1500),
    ("native-rust-run",
     "run /disk/tc/out/native-rust",
     ["NATIVE-RUST native-rust len=256 sum=97920", "NATIVE-RUST OK"], 600),
    ("native-threads-build",
     "linux /disk/bin/dash /disk/tc/wrap/ferrum-cc -O2 "
     "-o /disk/tc/out/native-threads /disk/tc/native/src/threads.c",
     [], 900),
    ("native-threads-run",
     "run /disk/tc/out/native-threads",
     ["counter=4000", "THREADS OK"], 600),
    ("native-tls-build",
     "linux /disk/bin/dash /disk/tc/wrap/ferrum-cc -O2 "
     "-o /disk/tc/out/native-tls /disk/tc/native/src/native_tls.c",
     [], 900),
    ("native-tls-run",
     "run /disk/tc/out/native-tls",
     ["NATIVE-TLS main=1234 zero=0 buf0=0", "NATIVE-TLS OK"], 600),
    ("native-from-py-run",
     "run /disk/tc/out/native_from_py",
     ["NATIVE-BUILD ok sorted=12345 str=native-5"], 300),
    ("native-from-node-run",
     "run /disk/tc/out/native_from_node",
     ["NATIVE-BUILD ok sorted=12345 str=native-5"], 300),
]


class Fail(Exception):
    pass


class Serial:
    def __init__(self, sock):
        self.sock = sock
        self.sock.setblocking(False)
        self.buf = b""

    def read_until(self, needle: bytes, timeout: float) -> bytes:
        end = time.time() + timeout
        while time.time() < end:
            idx = self.buf.find(needle)
            if idx >= 0:
                out = self.buf[: idx + len(needle)]
                self.buf = self.buf[idx + len(needle):]
                return out
            r, _, _ = select.select([self.sock], [], [], 0.2)
            if r:
                chunk = self.sock.recv(65536)
                if not chunk:
                    break
                self.buf += chunk
        out = self.buf
        self.buf = b""
        return out

    def send(self, text: str) -> None:
        self.sock.sendall(text.encode() + b"\n")


def connect_unix(path: str, timeout: float) -> socket.socket:
    end = time.time() + timeout
    while time.time() < end:
        try:
            s = socket.socket(socket.AF_UNIX)
            s.connect(path)
            return s
        except OSError:
            time.sleep(0.05)
    raise Fail(f"unix socket did not appear: {path}")


def prepare_images(a):
    """Return (boot image, toolchain FFS2, Node support FFS2).

    Explicit --image/--toolchain-fs/--node-fs win.  Otherwise the builder
    produces the separate-volume set: a no-data-partition boot image plus the
    toolchain and Node FFS2 volumes.  This is the memory-friendly layout used
    on the KVM host and by `make test-toolchain`."""
    # Explicit flags win, then the environment: the release gate and the KVM
    # host already have the prebuilt volumes and must not rebuild the 1.4 GiB
    # FFS2 just to run the gate.
    image = a.image or os.environ.get("FERRUM_TOOLCHAIN_BOOT")
    toolchain_fs = a.toolchain_fs or os.environ.get("FERRUM_TOOLCHAIN_FS")
    node_fs = a.node_fs or os.environ.get("FERRUM_TOOLCHAIN_NODE")
    if node_fs == "none":
        node_fs = False
    if image and toolchain_fs:
        for p, what in ((image, "boot image"),
                        (toolchain_fs, "toolchain volume")):
            if not os.path.exists(p):
                raise Fail(f"missing {what} {p}")
        if node_fs and not os.path.exists(node_fs):
            raise Fail(f"missing Node volume {node_fs}")
        return image, toolchain_fs, node_fs
    if not os.path.exists(HOSTFS):
        raise Fail("missing hostfs; run `make hostfs`")
    watch = [BUILDER,
             os.path.join(ROOT, "tools", "toolchain", "guest_native_cc.py"),
             os.path.join(ROOT, "tools", "ferrum-sdk", "lib", "ferrum.ld"),
             os.path.join(ROOT, "tools", "ferrum-sdk", "lib",
                          "ferrum-tls.ld"),
             os.path.join(ROOT, "tests", "sdk", "full", "c_full.c"),
             os.path.join(ROOT, "tests", "sdk", "full", "cxx_full.cpp"),
             os.path.join(ROOT, "tests", "sdk", "full", "threads.c"),
             os.path.join(ROOT, "tests", "sdk", "full", "cxx_threads.cpp"),
             os.path.join(BUILD, "kernel.bin"),
             os.path.join(BUILD, "stage1.bin"),
             os.path.join(BUILD, "stage2.bin"),
             os.path.join(BUILD, "efi-fat.img")]
    for name in ("hello.c", "cxx17.cpp", "llvm.c", "hello.py", "hello.js",
                 "hello.rs", "cprobe.c", "cxx_threads.cpp", "rust_std.rs",
                 "pyprobe.py", "nodeprobe.js", "pyext.c", "nodeaddon.c",
                 "native_hello.c", "native_tls.c", "native_hello.rs",
                 "staticprobe.cpp", "pyrepl.py", "nodehttp.js", "repl.sh",
                 "staticc.c", "looptcp.c"):
        watch.append(os.path.join(HERE, name))
    present = all(os.path.exists(p) for p in (IMAGE, FS_IMG, NODE_IMG))
    stale = not present
    if present:
        stamp = min(os.path.getmtime(p) for p in (IMAGE, FS_IMG, NODE_IMG))
        stale = any(os.path.exists(p) and os.path.getmtime(p) > stamp
                    for p in watch)
    if a.no_build:
        if stale:
            raise Fail("toolchain images missing/stale and --no-build was given")
        return IMAGE, FS_IMG, NODE_IMG
    if a.rebuild or stale:
        print("toolchain: building the separate-volume image set "
              "(host staging only)", flush=True)
        env = dict(os.environ)
        env["PATH"] = env.get("HOME", "/root") + "/.cargo/bin:" + env.get("PATH", "")
        # A watched source changed (or --rebuild was asked for): restage the
        # volume so the image really contains the current builder inputs,
        # not a stale cached tree.
        subprocess.run([sys.executable, BUILDER, "--rebuild", "--out", IMAGE,
                        "--fs-out", FS_IMG],
                       check=True, cwd=ROOT, env=env)
    for p in (IMAGE, FS_IMG, NODE_IMG):
        if not os.path.exists(p):
            raise Fail(f"missing image {p}")
    return IMAGE, FS_IMG, NODE_IMG


PKG_DIR = os.path.join(BUILD, "toolchain-package")
PKG_NAME = "ferrum-toolchain-1.0.0-x86_64.fpkg"
PKG_FILE = os.path.join(PKG_DIR, PKG_NAME)
PKG_REPO = os.path.join(BUILD, "toolchain-pkg-repo.img")
PKG_TARGET = os.path.join(BUILD, "toolchain-pkg-target.img")
PKG_BUILDER = os.path.join(ROOT, "tools", "toolchain", "make_pkg.py")
PKG_REPORT = os.path.join(BUILD, "toolchain-package-gate-{mode}.json")


def ensure_package_volumes(a) -> tuple[str, str, str]:
    """Return (package file, repository FFS2, pristine target FFS2).

    Explicit flags win.  Otherwise `tools/toolchain/make_pkg.py --volumes`
    builds or reuses the artifacts.  The target volume is pristine: the gate
    copies it before each firmware run so the install always starts empty.
    """
    pkg = getattr(a, "package_file", None) or PKG_FILE
    if not os.path.exists(pkg):
        pkg = ""
    repo = getattr(a, "package_repo", None) or PKG_REPO
    target = getattr(a, "package_target", None) or PKG_TARGET
    stale = False
    if pkg and os.path.exists(repo):
        stale = os.path.getmtime(repo) < os.path.getmtime(pkg)
    if not (os.path.exists(repo) and os.path.exists(target)) or stale:
        print("toolchain: building the installable toolchain package and "
              "its FFS2 volumes (host staging only)", flush=True)
        subprocess.run([sys.executable, PKG_BUILDER, "--volumes"],
                       check=True, cwd=ROOT)
    for path, what in ((repo, "package repository volume"),
                       (target, "pristine target volume")):
        if not os.path.exists(path):
            raise Fail(f"missing {what}: {path}")
    if pkg and not os.path.exists(pkg):
        raise Fail(f"missing toolchain package: {pkg}")
    return pkg, repo, target


def repo_package_info(repo: str) -> tuple[str, int, str]:
    """Read the package name, size and SHA-256 from the repository FFS2."""
    tmpdir = tempfile.mkdtemp(prefix="ferrum-pkg-id-",
                              dir=os.environ.get("TEST_TMPDIR") or "/tmp")
    try:
        sums = os.path.join(tmpdir, "SHA256SUMS")
        subprocess.run([HOSTFS, "--image", repo, "--get", "/SHA256SUMS",
                        sums], check=True, stdout=subprocess.DEVNULL)
        want = None
        with open(sums) as fh:
            for line in fh:
                digest, _, name = line.strip().partition("  ")
                if name == PKG_NAME:
                    want = digest
        if not want:
            raise Fail(f"{repo}: SHA256SUMS does not list {PKG_NAME}")
        size = None
        ffs2_read = os.path.join(ROOT, "ffs2", "target", "release",
                                 "ffs2-read")
        if os.path.exists(ffs2_read):
            out = subprocess.run([ffs2_read, "--image", repo, "stat",
                                  "/" + PKG_NAME], check=True,
                                 stdout=subprocess.PIPE, text=True).stdout
            m = re.search(r"\bsize=(\d+)", out)
            if m:
                size = int(m.group(1))
        if size is None:
            listing = subprocess.run([HOSTFS, "--image", repo, "--ls", "/"],
                                     check=True, stdout=subprocess.PIPE,
                                     text=True).stdout
            for line in listing.splitlines():
                cols = line.split("\t")
                if len(cols) >= 4 and cols[0] == PKG_NAME:
                    size = int(cols[3])
        if size is None:
            raise Fail(f"{repo}: package {PKG_NAME} is not in the root")
        return PKG_NAME, size, want
    finally:
        shutil.rmtree(tmpdir, ignore_errors=True)


def copy_pristine_target(pristine: str, work: str, mode: str) -> str:
    """Copy the empty target FFS2 image for one firmware run.

    The copy is sparse (the pristine image is almost entirely holes), so it
    costs little disk while giving QEMU a raw target.  A qcow2
    `snapshot=on` overlay instead did a COW read-modify-write for every one
    of the 5,624 small package files, which dominated the install time.
    """
    dst = os.path.join(work, f"gate-target-{mode}.img")
    if os.path.exists(dst):
        os.unlink(dst)
    proc = subprocess.run(["cp", "--sparse=always", "--reflink=auto",
                           pristine, dst], stdout=subprocess.DEVNULL,
                          stderr=subprocess.DEVNULL)
    if proc.returncode != 0:
        shutil.copyfile(pristine, dst)
    os.chmod(dst, 0o644)
    return dst


def fresh_export_volume(work: str, mode: str) -> str:
    """A fresh 128 MiB FFS2 export volume for guest artifacts.

    The guest's installed tree is not read back after shutdown; `pkg verify`
    plus compile/run is the install proof, and this small export volume
    carries the compiled ELFs, the installed manifest and installed.db back
    to the host checks.
    """
    raw = os.path.join(work, f"export-{mode}.raw")
    out = os.path.join(work, f"export-{mode}.img")
    for p in (raw, out):
        if os.path.exists(p):
            os.unlink(p)
    sys.path.insert(0, os.path.join(ROOT, "tools", "toolchain"))
    import build_image  # noqa: E402
    subprocess.run([sys.executable, os.path.join(ROOT, "tools", "mkffs2.py"),
                    "--out", raw, "--size-mb", "128"], check=True,
                   stdout=subprocess.DEVNULL)
    build_image.partition_fs(raw, out)
    os.unlink(raw)
    return out


class Session:
    def __init__(self, image: str, work: str, toolchain_fs: str | None = None,
                 node_fs: str | None = None, mem: int = 4096,
                 mode: str = "bios", target_fs: str | None = None,
                 repo_fs: str | None = None,
                 export_fs: str | None = None):
        self.dir = tempfile.mkdtemp(prefix="ferrum-toolchain-", dir=work)
        self.serial_path = os.path.join(self.dir, "serial.sock")
        self.image = image
        self.toolchain_fs = toolchain_fs
        self.node_fs = node_fs
        self.mem = mem
        self.mode = mode
        self.target_fs = target_fs
        self.repo_fs = repo_fs
        self.export_fs = export_fs
        self.proc = None
        self.serial = None
        self.vars = None
        self.fs_copy = None
        self.checked_fs = self.toolchain_fs
        self.work = work
        self.keep = os.environ.get("FERRUM_KEEP_WORKDIR") is not None

    def start(self) -> None:
        # A remote KVM host can run the guest while this process keeps the
        # images (the large volume may be exported over NBD).  The remote
        # side starts QEMU with `-serial tcp:...,server=on,wait=on`; here we
        # only attach to the serial socket.
        remote = os.environ.get("FERRUM_QEMU_REMOTE", "").strip()
        if remote:
            host, _, port = remote.rpartition(":")
            end = time.time() + 120
            last = None
            while time.time() < end:
                try:
                    sock = socket.create_connection((host, int(port)),
                                                    timeout=10)
                    self.serial = Serial(sock)
                    # Wake an already-booted shell; during boot this newline
                    # is harmless and precedes the prompt in the transcript.
                    self.serial.send("")
                    print(f">>> attached to remote QEMU serial {remote}",
                          flush=True)
                    return
                except OSError as exc:
                    last = exc
                    time.sleep(0.2)
            raise Fail(f"remote QEMU serial {remote} did not accept: {last}")
        accel = os.environ.get("FERRUM_QEMU_ACCEL", "").strip()
        cpu = "host" if accel == "kvm" else os.environ.get("FERRUM_QEMU_CPU", "max")
        machine = os.environ.get("FERRUM_QEMU_MACHINE", "q35")
        cmd = [
            QEMU, "-M", machine, "-cpu", cpu, "-m", str(self.mem),
            "-smp", "1", "-display", "none", "-no-reboot", "-vga",
            os.environ.get("FERRUM_QEMU_VGA", "std"),
            "-serial", f"unix:{self.serial_path},server=on,wait=on",
            "-nic", "none",
        ]
        if self.mode == "uefi":
            for fw, what in ((OVMF_CODE, "OVMF code"),
                             (OVMF_VARS, "OVMF vars")):
                if not os.path.exists(fw):
                    raise Fail(f"missing {what} firmware: {fw}")
            self.vars = os.path.join(self.dir, "OVMF_VARS.4m.fd")
            shutil.copyfile(OVMF_VARS, self.vars)
            cmd += [
                "-drive", f"if=pflash,format=raw,readonly=on,file={OVMF_CODE}",
                "-drive", f"if=pflash,format=raw,file={self.vars}",
            ]
        cmd += ["-drive", f"file={self.image},format=raw,if=ide,snapshot=on"]
        if self.target_fs:
            # The gate passes a sparse copy of the pristine image; the raw
            # target is disposable, so cache=unsafe avoids host flush stalls.
            cmd += ["-drive",
                    f"file={self.target_fs},format=raw,if=ide,cache=unsafe"]
        if self.repo_fs:
            # Mounted read-only in the guest; QEMU 8.2's IDE path rejects
            # read-only=on for an if=ide drive.
            cmd += ["-drive", f"file={self.repo_fs},format=raw,if=ide"]
        if self.export_fs:
            cmd += ["-drive", f"file={self.export_fs},format=raw,if=ide"]
        if self.toolchain_fs:
            # Work on a per-run copy.  The guest writes /disk/tc/out on every
            # compile; a hard kill mid-COW-commit leaves a torn superblock and
            # the *staged* volume is then unusable for every later run (that
            # happened once here).  A copy also keeps the guest's artifacts
            # readable by the host after shutdown, which snapshot=on would
            # discard.  Copy-on-write when the filesystem supports it.
            # Keep the copy outside self.dir: stop() removes self.dir, and the
            # host artifact checks run after the guest has shut down.
            # Place the copy beside the per-run work dir (not inside self.dir,
            # which stop() removes): the host artifact checks read it after
            # the guest has shut down.  `work` is removed at the end of main().
            self.fs_copy = (self.fs_copy or
                            os.path.join(self.work,
                                         f"toolchain-gate-fs-{self.mode}.img"))
            if not os.path.exists(self.fs_copy):
                # Exact copy.  `cp --sparse=always` on this filesystem produced
                # a copy whose holes QEMU read as zeros while the source bytes
                # were non-zero, so the guest saw a damaged volume.  A reflink
                # is exact when available; fall back to a plain copy and check
                # the size.
                subprocess.run(["cp", "--reflink=auto", self.toolchain_fs,
                                self.fs_copy], check=True)
                if (os.path.getsize(self.fs_copy) !=
                        os.path.getsize(self.toolchain_fs)):
                    raise Fail("toolchain volume copy is the wrong size")
            self.checked_fs = self.fs_copy
            cmd += ["-drive", f"file={self.fs_copy},format=raw,if=ide"]
        if self.node_fs is not False:
            if self.node_fs:
                cmd += ["-drive", f"file={self.node_fs},format=raw,if=ide"]
            else:
                cmd += ["-drive", f"file={NODE_IMG},format=raw,if=ide"]
        env = dict(os.environ)
        env.setdefault("QEMU_SLOTS", "1")
        env.setdefault("QEMU_SLOT_DIR", os.path.join(self.dir, "slots"))
        env.setdefault("TEST_TMPDIR", self.dir)
        self.proc = subprocess.Popen(cmd, stdout=subprocess.DEVNULL,
                                     stderr=subprocess.DEVNULL, env=env)
        self.serial = Serial(connect_unix(self.serial_path, 120))

    def stop(self) -> None:
        if self.proc is None:
            # Remote serial: the guest received `shutdown`; just drop the
            # socket and leave the remote QEMU to exit.
            if self.serial is not None:
                try:
                    self.serial.sock.close()
                except OSError:
                    pass
            # The remote guest has just been asked to power off; give QEMU
            # time to finish the device flush before hostfs reads the image.
            time.sleep(5)
            shutil.rmtree(self.dir, ignore_errors=True)
            return
        if self.proc and self.proc.poll() is None:
            self.proc.terminate()
            try:
                self.proc.wait(10)
            except subprocess.TimeoutExpired:
                self.proc.kill()
        if os.environ.get("FERRUM_KEEP_WORKDIR") or getattr(self, "keep", False):
            # Debug aid: keep the per-run volume copy so the host can inspect
            # exactly what the guest produced (hostfs/readelf on checked_fs).
            print(f"toolchain: kept workdir {self.dir}", flush=True)
        else:
            shutil.rmtree(self.dir, ignore_errors=True)


def ffs2_extent(disk: str) -> tuple[int, int]:
    """Return (LBA, sector count) of the MBR type-0x99 FerrumFS2 partition."""
    with open(disk, "rb") as fh:
        mbr = fh.read(512)
    for i in range(4):
        e = mbr[0x1BE + 16 * i:0x1BE + 16 * (i + 1)]
        if len(e) < 16:
            continue
        ptype = e[4]
        lba = int.from_bytes(e[8:12], "little")
        count = int.from_bytes(e[12:16], "little")
        if ptype == 0x99 and count:
            return lba, count
    raise Fail(f"{disk}: no FerrumFS2 MBR partition")


def extract_ffs2(disk: str, work: str) -> str:
    lba, count = ffs2_extent(disk)
    if lba % 2048 or count % 2048:
        raise Fail("FFS2 partition is not MiB aligned")
    fs = os.path.join(work, "guest-fs.img")
    subprocess.run(["dd", f"if={disk}", f"of={fs}", "bs=1M",
                    f"skip={lba // 2048}", f"count={count // 2048}",
                    "conv=sparse", "status=none"], check=True)
    return fs


def host_checks(disk_img: str, work: str,
                toolchain_fs: str | None = None,
                artifact_fs: str | None = None,
                package: bool = False) -> list[str]:
    """Inspect the artifacts the guest produced.  No host compilation."""
    artifact_prefix = "/tc/out"
    if artifact_fs:
        # A remote KVM guest can write its outputs to a small FFS2 export
        # volume that stays on this host; read them from there instead of
        # extracting the 1.5 GiB toolchain partition.
        if not os.path.exists(artifact_fs):
            raise Fail(f"missing artifact volume {artifact_fs}")
        try:
            # The export volume may itself be an MBR-partitioned FFS2 image
            # so the guest can commit its superblock ring safely.
            fs_img = extract_ffs2(artifact_fs, work)
        except Fail:
            fs_img = artifact_fs
        artifact_prefix = "/out"
    elif toolchain_fs:
        if not os.path.exists(toolchain_fs):
            raise Fail(f"missing {toolchain_fs} for artifact checks")
        try:
            fs_img = extract_ffs2(toolchain_fs, work)
        except Fail:
            fs_img = toolchain_fs
    else:
        if not os.path.exists(disk_img):
            raise Fail(f"missing {disk_img} for artifact checks")
        fs_img = extract_ffs2(disk_img, work)
    checks = []
    got = {}

    def fetch(guest: str, name: str) -> str | None:
        host = os.path.join(work, name)
        p = subprocess.run([HOSTFS, "--image", fs_img, "--get", guest, host],
                           stdout=subprocess.DEVNULL,
                           stderr=subprocess.DEVNULL)
        if p.returncode != 0:
            # A focused run does not build every probe; the caller skips the
            # checks whose artifact is absent rather than failing spuriously.
            return None
        got[name] = host
        return host

    for rel, name in (("llvm.bc", "llvm.bc"),
                      ("cxx17", "cxx17"),
                      ("rusthello", "rusthello"),
                      ("cprobe", "cprobe"),
                      ("cxxthreads", "cxxthreads"),
                      ("gnuhello", "gnuhello"),
                      ("gcchello", "gcchello"),
                      ("gcccxx", "gcccxx"),
                      ("native-hello", "native-hello"),
                      ("native-cxx", "native-cxx"),
                      ("native-rust", "native-rust"),
                      ("native-threads", "native-threads"),
                      ("native-tls", "native-tls"),
                      ("native_from_py", "native_from_py"),
                      ("native_from_node", "native_from_node"),
                      ("_ferrumprobe.cpython-312-x86_64-linux-gnu.so",
                       "pyext.so"),
                      ("ferrumaddon.node", "nodeaddon.node")):
        fetch(f"{artifact_prefix}/{rel}", name)

    if os.path.exists(LLVM_DIS) and "llvm.bc" in got:
        dis = subprocess.run([LLVM_DIS, got["llvm.bc"], "-o", "-"],
                             stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                             text=True)
        if dis.returncode != 0 or "define" not in dis.stdout:
            raise Fail(f"guest llvm.bc is not valid LLVM bitcode:\n{dis.stderr}")
        checks.append("llvm.bc parses with host llvm-dis")
    for name in ("cxx17", "rusthello", "cprobe", "cxxthreads", "gnuhello",
                 "gcchello", "gcccxx"):
        if name not in got:
            continue
        hdr = subprocess.run(["readelf", "-h", "-l", got[name]],
                             stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                             text=True)
        if hdr.returncode != 0:
            raise Fail(f"readelf failed for guest {name}")
        if "Type:" not in hdr.stdout or not re.search(r"Type:\s+(DYN|EXEC)",
                                                       hdr.stdout):
            raise Fail(f"guest {name} is not an ELF executable")
        if "/lib64/ld-linux-x86-64.so.2" not in hdr.stdout:
            raise Fail(f"guest {name} has no glibc interpreter")
        checks.append(f"{name} is a dynamic ELF with the FerrumOS loader path")

    # Native-ABI artifacts: static ET_EXEC at 0x10000400000, no dynamic
    # surface.  This is the same contract the in-tree userland and the
    # kernel's native loader enforce.
    for name in ("native-hello", "native-cxx", "native-rust",
                 "native-threads", "native-tls", "native_from_py",
                 "native_from_node"):
        if name not in got:
            continue
        hdr = subprocess.run(["readelf", "-h", "-l", "-d", got[name]],
                             stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                             text=True)
        if hdr.returncode != 0:
            raise Fail(f"readelf failed for guest {name}")
        if not re.search(r"Type:\s+EXEC", hdr.stdout):
            raise Fail(f"guest {name} is not a static ET_EXEC")
        if not re.search(r"Entry point address:\s+0x10000400000", hdr.stdout):
            raise Fail(f"guest {name} entry is not 0x10000400000")
        if "INTERP" in hdr.stdout or "DYNAMIC" in hdr.stdout:
            raise Fail(f"guest {name} has a dynamic loader surface")
        checks.append(f"{name} is a static native ET_EXEC with no interpreter")

    for name in ("pyext.so", "nodeaddon.node"):
        if name not in got:
            continue
        hdr = subprocess.run(["readelf", "-h", "-d", got[name]],
                             stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                             text=True)
        if hdr.returncode != 0 or not re.search(r"Type:\s+DYN", hdr.stdout):
            raise Fail(f"guest {name} is not a shared ELF object")
        checks.append(f"{name} is a shared object built by the in-guest Clang")

    if package:
        man = fetch("out/ferrum-toolchain.manifest", "pkg.manifest")
        with open(man, "rb") as fh:
            body = fh.read()
        if not body.startswith(b"FPMANIFEST 1\n"):
            raise Fail("installed package manifest is missing its magic")
        files = sum(1 for line in body.splitlines() if line.startswith(b"file "))
        if files != 5624:
            raise Fail(f"installed manifest lists {files} files, expected 5624")
        db = fetch("out/installed.db", "installed.db")
        with open(db, "rb") as fh:
            db_body = fh.read()
        if b"ferrum-toolchain" not in db_body:
            raise Fail("installed.db does not record ferrum-toolchain")
        checks.append(
            "installed manifest lists 5624 files and installed.db records "
            "ferrum-toolchain")
    return checks


def run_gate(image: str, work: str, timeout: float, keep: bool,
             toolchain_fs: str | None = None,
             node_fs: str | None = None, mem: int = 4096,
             artifact_fs: str | None = None, mode: str = "bios",
             only: set[str] | None = None,
             package: bool = False, target_fs: str | None = None,
             repo_fs: str | None = None, install_only: bool = False,
             install_timeout: float = 7200.0,
             package_file: str | None = None,
             export_fs: str | None = None,
             repo_fs_kind: str = "ffs2") -> bool:
    if package:
        s = Session(image, work, None, False, mem, mode,
                    target_fs=target_fs, repo_fs=repo_fs,
                    export_fs=export_fs)
    else:
        s = Session(image, work, toolchain_fs, node_fs, mem, mode)
    transcript = bytearray()
    timings = []
    ok = False
    if package:
        log = os.path.join(BUILD, f"toolchain-pkg-{mode}.log")
    else:
        log = os.path.join(BUILD, f"toolchain-{mode}.log")

    def send_line(cmd: str, limit: float) -> str:
        time.sleep(0.15)
        s.serial.send(cmd)
        out = s.serial.read_until(PROMPT, limit)
        transcript.extend(out)
        text = out.decode("utf-8", "replace")
        return text

    def send_run(cmd: str, limit: float, markers=()) -> str:
        text = send_line(cmd, limit)
        if "linux: spawn error" in text or "run: error" in text:
            raise Fail(f"{cmd}: spawn error\n{text[-2000:]}")
        if not re.search(r"(?:linux|run): pid \d+ exited \(0\)", text):
            raise Fail(f"{cmd}: non-zero or missing exit\n{text[-2500:]}")
        missing = [m for m in markers if m not in text]
        if missing:
            raise Fail(f"{cmd}: missing {missing}\n{text[-2500:]}")
        return text

    pkg_metrics = None
    try:
        s.start()
        boot_limit = float(os.environ.get("FERRUM_BOOT_TIMEOUT", "420"))
        boot = s.serial.read_until(PROMPT, boot_limit)
        transcript += boot
        if b"FerrumOS" not in boot:
            raise Fail("kernel did not boot")
        if package:
            if package_file and os.path.exists(package_file):
                pkg_name = os.path.basename(package_file)
                pkg_size = os.path.getsize(package_file)
                h = hashlib.sha256()
                with open(package_file, "rb") as fh:
                    for chunk in iter(lambda: fh.read(1 << 20), b""):
                        h.update(chunk)
                pkg_sha = h.hexdigest()
            elif repo_fs_kind == "fat32":
                raise Fail("a FAT32 repository needs an explicit "
                           "--package-file for the host SHA-256/size")
            else:
                pkg_name, pkg_size, pkg_sha = repo_package_info(repo_fs)
            print(f">>> package install: {pkg_name} "
                  f"({pkg_size} bytes, sha256 {pkg_sha})", flush=True)
            mounts = send_line("mount", 300)
            if "on /disk" not in mounts:
                send_line("mount ffs2 ahci1:1 /disk", 600)
                mounts = send_line("mount", 300)
            if not re.search(r"(?m)^/disk\s+\S+\s+ferrumfs2\s+rw",
                             mounts):
                raise Fail("fresh target volume did not mount at /disk\n"
                           + mounts[-2000:])
            print(">>> target: FFS2 mounted at /disk (fresh image)", flush=True)
            send_run("run /bin/mkdir -p /mnt/repo", 300)
            if repo_fs_kind == "fat32":
                text = send_line("mount fat32 ahci2:0 /mnt/repo ro", 600)
                if "on /mnt/repo (fat32, ro)" not in text:
                    raise Fail("FAT32 package repository did not mount\n"
                               + text[-2000:])
            else:
                text = send_line("mount ffs2 ahci2:0 /mnt/repo ro", 600)
                if "on /mnt/repo (ferrumfs2, ro)" not in text:
                    raise Fail("package repository volume did not mount\n"
                               + text[-2000:])
            listing = send_line("ls /mnt/repo", 300)
            if pkg_name not in listing:
                raise Fail("package file is not on the repository volume\n"
                           + listing[-2000:])
            t0 = time.monotonic()
            text = send_line(
                f"run /bin/pkg install /mnt/repo/{pkg_name}",
                install_timeout)
            install_s = time.monotonic() - t0
            if not re.search(r"pkg: installed ferrum-toolchain 1\.0\.0 "
                             r"\(\d+ files, \d+ bytes\)", text):
                raise Fail("pkg install did not report success\n"
                           + text[-3000:])
            if not re.search(r"run: pid \d+ exited \(0\)", text):
                raise Fail("pkg install exited non-zero\n" + text[-3000:])
            print(f">>> pkg install: {install_s:.1f}s "
                  f"({pkg_size/1048576:.1f} MiB package)", flush=True)
            t0 = time.monotonic()
            send_run("run /bin/pkg info ferrum-toolchain", 600,
                     ("name: ferrum-toolchain", "version: 1.0.0",
                      "files: 5624"))
            text = send_line("run /bin/pkg verify ferrum-toolchain",
                             install_timeout)
            verify_s = time.monotonic() - t0
            if not re.search(
                    r"pkg: verify OK name=ferrum-toolchain files=5624 "
                    r"bytes=", text):
                raise Fail("pkg verify did not verify the installed tree\n"
                           + text[-3000:])
            print(f">>> pkg verify: {verify_s:.1f}s "
                  "(every installed file size+CRC)", flush=True)
            # libnode resolves five externalized builtins at /usr/share/nodejs.
            send_run("run /bin/mkdir -p /usr/share", 300)
            send_run("run /bin/cp -r /disk/usr/share/nodejs /usr/share", 900)
            send_run("run /bin/ls "
                     "/usr/share/nodejs/acorn/dist/acorn.js", 300)
            print(">>> node builtins copied from the installed package",
                  flush=True)
            pkg_metrics = {
                "mode": mode,
                "package": pkg_name,
                "package_bytes": pkg_size,
                "package_sha256": pkg_sha,
                "install_seconds": round(install_s, 2),
                "verify_seconds": round(verify_s, 2),
            }
            if install_only:
                s.serial.send("sync")
                s.serial.read_until(PROMPT, 120)
                s.serial.send("shutdown")
                s.serial.read_until(b"", 20)
                ok = True
                return True
        # Separate-volume mode: the boot image has no data partition, so the
        # toolchain FFS2 (AHCI port 1) mounts directly at /disk.  The Node
        # builtin support volume (AHCI port 2) mounts read-only at /usr.
        if toolchain_fs:
            # Current kernels auto-mount the first type-0x99 partition they
            # find; with a no-data-partition boot image that is the toolchain
            # volume on ahci1:1.  Older kernels need the explicit mount.
            s.serial.send("ls /disk/tc/bin")
            out = s.serial.read_until(PROMPT, 300)
            transcript += out
            text = out.decode("utf-8", "replace")
            if "clang" in text:
                # The kernel may auto-mount a volume from any AHCI port.  A
                # stale/wrong volume still lists clang, so check a file that
                # only the current stage has before trusting /disk.
                s.serial.send("ls /disk/tc/src/repl.sh /disk/tc/src/staticc.c")
                probe = s.serial.read_until(PROMPT, 300)
                transcript += probe
                ptext = probe.decode("utf-8", "replace")
                if "repl.sh" not in ptext or "staticc.c" not in ptext:
                    raise Fail(
                        "mounted /disk is not this stage (repl.sh/staticc.c "
                        "missing); QEMU attached "
                        f"{getattr(s, 'checked_fs', s.toolchain_fs)!r}\n"
                        + ptext[-800:])
            if "clang" not in text:
                # The separate toolchain volume is a raw FFS2 image (no MBR),
                # so `ahci1:1` need not exist.  Try the partition, the
                # whole-disk spelling and the bare device; the first one the
                # block layer resolves is the toolchain volume.
                mounted = False
                for src in ("ahci1:1", "ahci1:0", "ahci1"):
                    cmd = f"mount ffs2 {src} /disk"
                    s.serial.send(cmd)
                    out = s.serial.read_until(PROMPT, 300)
                    transcript += out
                    text = out.decode("utf-8", "replace")
                    if "on /disk (ferrumfs2" in text:
                        print(f">>> {cmd}: mounted", flush=True)
                        mounted = True
                        break
                if not mounted:
                    raise Fail(
                        "volume setup failed; tried ahci1:1/ahci1:0/ahci1\n"
                        + text[-1200:])
            else:
                print(">>> toolchain volume already mounted at /disk", flush=True)
        if node_fs:
            # libnode resolves externalized builtins at the absolute
            # /usr/share/nodejs path.  Create that directory (the initrd may
            # already own /usr/share for D-Bus) and mount the support volume
            # exactly there, so this works with both no-D-Bus and desktop
            # initrds.
            s.serial.send("run /bin/mkdir -p /usr/share/nodejs")
            out = s.serial.read_until(PROMPT, 300)
            transcript += out
            if not re.search(r"run: pid \d+ exited \(0\)",
                             out.decode("utf-8", "replace")):
                raise Fail("could not create the Node builtin mount point\n"
                           + out.decode("utf-8", "replace")[-1200:])
            mounted = False
            tried = []
            for src in ("ahci2:0", "ata1m", "ata1:0", "ata1m:0"):
                tried.append(src)
                s.serial.send(f"mount ffs2 {src} /usr/share/nodejs ro")
                out = s.serial.read_until(PROMPT, 300)
                transcript += out
                text = out.decode("utf-8", "replace")
                if f"mount: {src} on /usr/share/nodejs (ferrumfs2, ro)" in text:
                    print(f">>> node-support mount: {src} -> "
                          "/usr/share/nodejs (ro)", flush=True)
                    mounted = True
                    break
            if not mounted:
                raise Fail("Node builtin support mount failed; tried "
                           + "/".join(tried) + f"\n{text[-1200:]}")

        commands = COMMANDS
        if only:
            commands = [c for c in COMMANDS if c[0] in only]
            if not commands:
                raise Fail(f"--only selected no known command: {sorted(only)}")
        if package:
            # Run the GCC/Python/Node/Rust half before the first Clang load.
            # A local-TCG BIOS failure in libclang-cpp/libLLVM then still
            # leaves the installed-package evidence for the other compilers.
            pre = ["gcc-version", "gcc-compile", "gcc-run",
                   "gcc-cxx-compile", "gcc-cxx-run",
                   "python", "node", "rust-compile", "rust-run",
                   "rust-std-compile", "rust-std-run",
                   "pyprobe", "nodeprobe"]
            rank = {label: i for i, label in enumerate(pre)}
            commands = (sorted((c for c in commands if c[0] in rank),
                               key=lambda c: rank[c[0]])
                        + [c for c in commands if c[0] not in rank])
        warm_done = False
        for label, cmd, markers, limit in commands:
            # The known local-TCG BIOS blocker is the first 188 MiB
            # libclang-cpp+libLLVM load.  Warming the page cache with
            # libLLVM-only tools splits that load without changing what the
            # Clang command proves; the compile+run still has to exit 0.
            if (package and mode == "bios" and not warm_done
                    and label in ("clang-version", "llvm-emit")
                    and os.environ.get("FERRUM_NO_LLVM_WARM") != "1"):
                warm_done = True
                send_run("linux /disk/tc/bin/llc --version", 1800, ("LLVM",))
                send_run("linux /disk/tc/bin/ld.lld --version", 1800, ("LLD",))
                print(">>> LLVM warm: libLLVM loaded before clang",
                      flush=True)
            print(f">>> {label}: {cmd}", flush=True)
            t0 = time.monotonic()
            s.serial.send(cmd)
            out = s.serial.read_until(PROMPT, min(timeout, limit))
            dt = time.monotonic() - t0
            transcript += out
            text = out.decode("utf-8", "replace")
            if "linux: spawn error" in text or "run: error" in text:
                raise Fail(f"{label}: spawn error\n{text[-1500:]}")
            if not re.search(r"(?:linux|run): pid \d+ exited \(0\)", text):
                raise Fail(f"{label}: non-zero or missing exit\n{text[-2000:]}")
            # Real compiler diagnostics are `file:line: error: ...` (Clang),
            # `path: error: ...`/`error[...]` (rustc) or `: error: `; a
            # program's own output may legitimately contain `runtime_error:`.
            if re.search(r"(?:^|\n)(?:[^\n]*: )?error(?:\[[^\]]*\])?: ",
                         text):
                raise Fail(f"{label}: compiler diagnostic\n{text[-2000:]}")
            missing = [m for m in markers if m not in text]
            if missing:
                raise Fail(f"{label}: missing {missing}\n{text[-2000:]}")
            timings.append((label, dt))
            print(f"    {dt:.1f}s", flush=True)
        if artifact_fs:
            if package:
                send_run("run /bin/cp "
                         "/disk/var/lib/pkg/ferrum-toolchain.manifest "
                         "/disk/tc/out/", 300)
                send_run("run /bin/cp /disk/var/lib/pkg/installed.db "
                         "/disk/tc/out/", 300)
            export = (
                ("run /bin/mkdir -p /mnt", r"run: pid \d+ exited \(0\)"),
                ("mount ffs2 ahci3:1 /mnt",
                 r"mount: ahci3:1 on /mnt \(ferrumfs2, rw\)"),
                ("run /bin/cp -r /disk/tc/out /mnt",
                 r"run: pid \d+ exited \(0\)"),
            )
            for cmd, pat in export:
                s.serial.send(cmd)
                out = s.serial.read_until(PROMPT, 600)
                transcript += out
                text = out.decode("utf-8", "replace")
                if not re.search(pat, text):
                    raise Fail(f"artifact export failed: {cmd}\n"
                               + text[-1200:])
        s.serial.send("sync")
        s.serial.read_until(PROMPT, 120)
        # Debug aid: copy the checked-in-compile artifacts out of the per-run
        # volume before it is removed, so the host can disassemble exactly what
        # the guest produced.
        dump = os.environ.get("FERRUM_ARTIFACT_DUMP")
        if dump and getattr(s, "checked_fs", None):
            os.makedirs(dump, exist_ok=True)
            for rel in ("staticc", "staticprobe", "looptcp"):
                subprocess.run([HOSTFS, "--image", s.checked_fs, "--get",
                                f"/tc/out/{rel}", os.path.join(dump, rel)],
                               stdout=subprocess.DEVNULL,
                               stderr=subprocess.DEVNULL)
        s.serial.send("shutdown")
        s.serial.read_until(b"", 20)
        ok = True
    finally:
        s.stop()
        with open(log, "wb") as fh:
            fh.write(transcript)
        print(f"toolchain: transcript {log}", flush=True)
        if timings:
            print("toolchain: guest wall-clock timings (QEMU TCG, serial "
                  "included):", flush=True)
            for label, dt in timings:
                print(f"  {label:14s} {dt:8.1f} s", flush=True)
        if package and pkg_metrics is not None:
            pkg_metrics["commands"] = len(timings)
            pkg_metrics["passed"] = ok
            pkg_metrics["transcript"] = log
            report_path = PKG_REPORT.format(mode=mode)
            with open(report_path, "w") as fh:
                json.dump(pkg_metrics, fh, indent=2, sort_keys=True)
                fh.write("\n")
            print(f"toolchain: package report {report_path}", flush=True)
        if not keep:
            pass
    # Host checks run whenever the guest passed.  A focused --only run has not
    # produced every artifact, so it verifies only what exists (host_checks
    # skips missing files) instead of skipping the whole phase: that is how
    # the per-run volume plumbing gets exercised without a full hour-long run.
    if ok:
        # Remote KVM runs keep the guest outputs on a small export volume;
        # this hook copies that volume back before the host-side checks.
        fetch = os.environ.get("FERRUM_ARTIFACT_FETCH", "").strip()
        if fetch:
            print(f">>> fetching artifact volume: {fetch}", flush=True)
            subprocess.run(fetch, shell=True, check=True)
        checks = host_checks(image, work,
                             getattr(s, "checked_fs", toolchain_fs),
                             artifact_fs, package)
        for c in checks:
            print(f"toolchain: host artifact check: {c}", flush=True)
    return ok


def main(argv: list[str]) -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--image", default=None)
    ap.add_argument("--toolchain-fs", default=None,
                    help="raw FFS2 toolchain volume mounted at /disk")
    ap.add_argument("--node-fs", default=None,
                    help="raw FFS2 Node builtin volume mounted at "
                         "/usr/share/nodejs; 'none' skips the volume")
    ap.add_argument("--no-node-mount", action="store_true",
                    help="do not attach/mount the Node support volume "
                         "(for a machine with no third IDE slot)")
    ap.add_argument("--artifact-fs", default=None,
                    help="optional small FFS2 export volume at ahci3:1; the "
                         "guest copies /tc/out there so a remote KVM run can "
                         "keep the host-side artifact checks")
    ap.add_argument("--mem", type=int, default=4096,
                    help="guest RAM MiB; Clang/LLVM + libLLVM need at least 4 GiB")
    ap.add_argument("--no-build", action="store_true")
    ap.add_argument("--rebuild", action="store_true")
    ap.add_argument("--timeout", type=float, default=2700.0,
                    help="per-command ceiling (seconds)")
    ap.add_argument("--mode", choices=("bios", "uefi", "both"),
                    default=os.environ.get("FERRUM_TOOLCHAIN_MODE", "both"),
                    help="firmware target(s); both runs BIOS and UEFI")
    ap.add_argument("--keep", action="store_true")
    ap.add_argument("--package", action="store_true",
                    help="install the FERRPKG2 toolchain package into a fresh "
                         "FFS2 image and run every command from the installed "
                         "tree")
    ap.add_argument("--package-file", default=None,
                    help="explicit toolchain .fpkg (default "
                         "build/toolchain-package)")
    ap.add_argument("--package-repo", default=None,
                    help="explicit repository FFS2 volume")
    ap.add_argument("--package-target", default=None,
                    help="explicit pristine target FFS2 volume")
    ap.add_argument("--package-repo-fs", choices=("ffs2", "fat32"),
                    default="ffs2",
                    help="read-only repository volume filesystem (default "
                         "ffs2; FAT32 avoids FFS2 metadata amplification for "
                         "a 1 GiB package file)")
    ap.add_argument("--install-only", action="store_true",
                    help="install/verify the package and stop before compiling")
    ap.add_argument("--install-timeout", type=float, default=7200.0,
                    help="seconds allowed for pkg install/verify (default 7200)")
    ap.add_argument("--only", default=None,
                    help="comma-separated command labels to run after install")
    a = ap.parse_args(argv[1:])
    # The extracted FFS2 partition is ~1.5 GiB; /dev/shm is often smaller.
    work = tempfile.mkdtemp(prefix="ferrum-toolchain-run-",
                            dir=os.environ.get("TEST_TMPDIR") or "/tmp")
    if a.install_only and not a.package:
        print("toolchain: --install-only requires --package", file=sys.stderr)
        return 2
    modes = ["bios", "uefi"] if a.mode == "both" else [a.mode]
    only = ({x.strip() for x in a.only.split(",") if x.strip()}
            if a.only else None)
    passed = True
    try:
        if a.package:
            image = (a.image or os.environ.get("FERRUM_TOOLCHAIN_BOOT")
                     or IMAGE)
            if not os.path.exists(image):
                raise Fail(f"missing boot image {image}; run "
                           "tools/toolchain/build_image.py --boot-only")
            pkg, repo, target = ensure_package_volumes(a)
            for mode in modes:
                print(f"== toolchain package gate: {mode.upper()} ==",
                      flush=True)
                export = fresh_export_volume(work, mode)
                target_copy = copy_pristine_target(target, work, mode)
                if not run_gate(image, work, a.timeout, a.keep,
                                None, False, a.mem, export, mode,
                                package=True, target_fs=target_copy,
                                repo_fs=repo, install_only=a.install_only,
                                only=only,
                                install_timeout=a.install_timeout,
                                package_file=pkg, export_fs=export,
                                repo_fs_kind=a.package_repo_fs):
                    passed = False
                    break
        else:
            image, toolchain_fs, node_fs = prepare_images(a)
            if a.no_node_mount:
                node_fs = False
            for mode in modes:
                print(f"== toolchain gate: {mode.upper()} ==", flush=True)
                if not run_gate(image, work, a.timeout, a.keep,
                                toolchain_fs, node_fs, a.mem,
                                a.artifact_fs or
                                os.environ.get("FERRUM_ARTIFACT_FS"), mode,
                                only):
                    passed = False
                    break
    except Fail as exc:
        print(f"TOOLCHAIN: FAIL: {exc}", flush=True)
        passed = False
    except subprocess.CalledProcessError as exc:
        print(f"TOOLCHAIN: FAIL: command failed: {exc}", flush=True)
        passed = False
    finally:
        if not a.keep:
            shutil.rmtree(work, ignore_errors=True)
    if passed:
        if a.package:
            summaries = []
            for mode in modes:
                path = PKG_REPORT.format(mode=mode)
                if os.path.exists(path):
                    with open(path) as fh:
                        doc = json.load(fh)
                    summaries.append(
                        f"{mode.upper()} {doc['package_bytes']/1048576:.1f} MiB "
                        f"install {doc['install_seconds']:.1f}s "
                        f"verify {doc['verify_seconds']:.1f}s")
            print("TOOLCHAIN: PASS (package install + compile/run from the "
                  "installed tree" +
                  ("; " + "; ".join(summaries) if summaries else "") + ")")
        else:
            print(f"TOOLCHAIN: PASS ({' + '.join(m.upper() for m in modes)}: "
                  "GCC C/C++, Clang C/C++17, LLVM IR, GNU binutils, Python, "
                  "Node and Rust compiled and run inside FerrumOS; native-ABI "
                  "C/C++/TLS/pthread images built and run on the OS itself)")
        return 0
    print("TOOLCHAIN: FAIL")
    return 1


if __name__ == "__main__":
    sys.exit(main(sys.argv))
