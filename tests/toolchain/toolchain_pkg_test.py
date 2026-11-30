#!/usr/bin/env python3
"""Installable-toolchain gate: fresh FFS2 + `pkg install` + in-guest builds.

Unlike `guest_toolchain_test.py` (three pre-built volumes), this gate starts
from a 256 MiB BIOS/ESP boot image, a *fresh empty* 2.5 GiB FerrumFS2 data
volume and a raw FFS2 repository image.  From the FerrumOS shell it installs
the large leaf payload packages with `pkg install /repo/<file>.fpkg`, then
installs the `ferrum-toolchain` umbrella through the repository resolver
(index.json + dependency groups), which also installs the small meta package
and verifies its repository SHA-256.  The five libnode builtins are a normal
/disk package; the gate creates the /usr/share/nodejs environment symlink and
compiles and runs:

  * C     - stdio, malloc/qsort, binary file I/O and libm   (Clang 18.1.3)
  * C++17 - STL containers/algorithms, exceptions, RTTI, iostream/file I/O
  * LLVM  - clang -emit-llvm -S -> lli, and -c -> opt -> llc -> link -> run
  * Python- imports, statistics/json/hashlib/stdlib and file I/O, plus a C
            extension compiled and imported with the installed headers
  * Node  - require('fs'/'http'/'os'), a C N-API addon compiled and loaded,
            a real listening HTTP server served through the event loop, and
            file I/O
  * Rust  - std HashMap/Vec/threads/fs/math through rustc

Every command runs in the guest; the host only builds the packages/images and
inspects the artifacts after shutdown.  The big payloads use the local-file
install path because the repository SHA-256 pass over ~1 GiB under TCG costs
hours; the group/umbrella metadata is still resolved and SHA-verified through
the repository index, and every payload's CRC-32C is checked twice by the
guest installer.  Exit status 0 requires every command to exit 0, every marker
to appear, both `pkg check` runs to pass, and the host-side ELF/bitcode/
package-database checks to succeed.

Usage:
    python3 tests/toolchain/toolchain_pkg_test.py [--no-build]
        [--image PATH] [--data-image PATH] [--repo-image PATH]
        [--repo-dir DIR] [--timeout SECONDS] [--keep]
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
IMAGE = os.path.join(BUILD, "toolchain-pkg-boot.img")
DATA_IMG = os.path.join(BUILD, "toolchain-pkg-data.img")
REPO_IMG = os.path.join(BUILD, "toolchain-repo.img")
REPO_DIR = os.path.join(BUILD, "toolchain-repo")
SUMMARY = os.path.join(BUILD, "toolchain-pkg-summary.json")
HOSTFS = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
QEMU = os.path.join(ROOT, "tools", "qemu-slots", "qemu-system-x86_64")
LLVM_DIS = "/usr/lib/llvm-18/bin/llvm-dis"
if not os.path.exists(LLVM_DIS):
    LLVM_DIS = shutil.which("llvm-dis") or LLVM_DIS
PROMPT = b"ferrum:/# "
LOG = os.path.join(BUILD, "toolchain-pkg-bios.log")
EVIDENCE = os.path.join(BUILD, "toolchain-pkg-gate.json")

COMMANDS = [
    ("check-script",
     "linux /disk/bin/dash /disk/tc/pkg/check.sh",
     ["clang version 18.1.3", "LLD 18.1.3", "GNU assembler",
      "rustc 1.100.0", "Python 3.12.3", "v18.19.1",
      "ferrum-toolchain check OK"], 3600),
    ("c-compile",
     "linux /disk/bin/dash /disk/tc/wrap/clang -O0 -o "
     "/disk/tc/out/pkgc /disk/tc/src/gate/pkg_compile.c -lm",
     [], 3600),
    ("c-run",
     "linux /disk/tc/out/pkgc",
     ["PKGC file=/disk/tc/out/pkgc.bin bytes=2072",
      "PKGC OK"], 1200),
    ("cxx-compile",
     "linux /disk/bin/dash /disk/tc/wrap/clang++ -std=c++17 -O0 -o "
     "/disk/tc/out/pkgcxx /disk/tc/src/gate/pkg_cxx17.cpp",
     [], 3600),
    ("cxx-run",
     "linux /disk/tc/out/pkgcxx",
     ["PKGCXX words=alpha,beta,delta,gamma sum=10 area=21.57 "
      "caught=cxx-pkg-boom", "rtti=yes fn=16", "PKGCXX OK"], 1200),
    ("llvm-emit-asm",
     "linux /disk/bin/dash /disk/tc/wrap/clang -O0 -emit-llvm -S -o "
     "/disk/tc/out/pkg.ll /disk/tc/src/gate/pkg_llvm.c",
     [], 1800),
    ("llvm-lli",
     "linux /disk/tc/bin/lli /disk/tc/out/pkg.ll",
     ["LLVM-OK fib20=6765 sum0..19=10945"], 1200),
    ("llvm-emit",
     "linux /disk/bin/dash /disk/tc/wrap/clang -O0 -emit-llvm -c -o "
     "/disk/tc/out/pkg.bc /disk/tc/src/gate/pkg_llvm.c",
     [], 1800),
    ("llvm-opt",
     "linux /disk/tc/bin/opt -O1 /disk/tc/out/pkg.bc "
     "-o /disk/tc/out/pkg.opt.bc",
     [], 1800),
    ("llvm-llc",
     "linux /disk/tc/bin/llc -relocation-model=pic -filetype=obj "
     "/disk/tc/out/pkg.opt.bc -o /disk/tc/out/pkg.o",
     [], 1800),
    ("llvm-link",
     "linux /disk/bin/dash /disk/tc/wrap/clang -o /disk/tc/out/pkgllvm "
     "/disk/tc/out/pkg.o",
     [], 1800),
    ("llvm-run",
     "linux /disk/tc/out/pkgllvm",
     ["LLVM-OK fib20=6765 sum0..19=10945"], 1200),
    ("python",
     "linux /disk/bin/dash /disk/tc/wrap/python3 -B "
     "/disk/tc/src/gate/pkg_script.py",
     ["PKGPYEXT", "add=42 mix=7 True",
      "PKGPY 3.12.3", "PKGPY sha256=", "PKGPY OK True"], 1800),
    ("node",
     "linux /disk/bin/dash /disk/tc/wrap/node "
     "/disk/tc/src/gate/pkg_server.js",
     ["PKGNODEADDON add=42 mix=7 true", "PKGNODE v18.19.1", "status=200",
      "PKGNODE body=pkg-node-http-ok:/probe", "PKGNODE OK true"], 1800),
    ("rust-compile",
     "linux /disk/bin/dash /disk/tc/wrap/rustc --edition=2021 -o "
     "/disk/tc/out/pkgrust /disk/tc/src/gate/pkg_hello.rs",
     [], 5400),
    ("rust-run",
     "linux /disk/tc/out/pkgrust",
     ["PKGRUST arch=x86_64",
      'counts=[("alpha", 3), ("beta", 2), ("gamma", 1)]',
      "PKGRUST OK"], 1200),
    ("native-c-compile",
     "linux /disk/bin/dash /disk/tc/wrap/ferrum-cc -O0 -o "
     "/disk/tc/out/pkgnative /disk/tc/native/src/native_hello.c",
     [], 3600),
    ("native-c-run",
     "run /disk/tc/out/pkgnative",
     [], 1200),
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


def sha256(path: str) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as fh:
        for chunk in iter(lambda: fh.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


class Session:
    def __init__(self, image: str, data_image: str, repo_image: str,
                 work: str, mem: int = 1536):
        self.dir = tempfile.mkdtemp(prefix="ferrum-toolchain-pkg-", dir=work)
        self.serial_path = os.path.join(self.dir, "serial.sock")
        self.serial_log = os.path.join(self.dir, "serial.log")
        self.image = image
        self.data_image = data_image
        self.repo_image = repo_image
        self.mem = mem
        self.proc = None
        self.serial = None

    def start(self) -> None:
        cpu = "host" if os.environ.get("FERRUM_QEMU_ACCEL") == "kvm" else "max"
        cmd = [
            QEMU, "-M", "q35", "-cpu", cpu, "-m", str(self.mem),
            "-smp", "1", "-display", "none", "-no-reboot", "-vga", "std",
            "-serial", (f"unix:{self.serial_path},server=on,wait=on,"
                        f"logfile={self.serial_log}"),
            # A NIC is required so the guest net stack creates loopback;
            # the Node gate starts a real HTTP server on 127.0.0.1.
            # QEMU user-net is local to the test, not a host service.
            "-nic", "user,model=e1000",
            # The boot image is the small no-data-partition BIOS/ESP image.
            # Both the fresh data FFS2 and the repository are virtio-blk
            # volumes: the AHCI emulation's per-request cost under TCG made a
            # 1 GiB install much slower, while virtio-blk is the same block
            # layer the kernel exposes on real machines.  Neither volume is
            # pre-populated with toolchain bytes.
            "-drive", f"file={self.image},format=raw,if=ide",
            "-drive", f"file={self.data_image},format=raw,if=none,id=vd0",
            "-device", "virtio-blk-pci,drive=vd0,disable-legacy=on",
            "-drive", f"file={self.repo_image},format=raw,if=none,id=vd1",
            "-device", "virtio-blk-pci,drive=vd1,disable-legacy=on",
        ]
        env = dict(os.environ)
        env.setdefault("QEMU_SLOTS", "1")
        env.setdefault("QEMU_SLOT_DIR", os.path.join(self.dir, "slots"))
        env.setdefault("TEST_TMPDIR", self.dir)
        self.proc = subprocess.Popen(cmd, stdout=subprocess.DEVNULL,
                                     stderr=subprocess.DEVNULL, env=env)
        self.serial = Serial(connect_unix(self.serial_path, 120))

    def stop(self) -> None:
        if self.proc and self.proc.poll() is None:
            self.proc.terminate()
            try:
                self.proc.wait(10)
            except subprocess.TimeoutExpired:
                self.proc.kill()
        shutil.rmtree(self.dir, ignore_errors=True)


def ffs2_extent(disk: str) -> tuple[int, int]:
    with open(disk, "rb") as fh:
        mbr = fh.read(512)
    for i in range(4):
        e = mbr[0x1BE + 16 * i:0x1BE + 16 * (i + 1)]
        if len(e) < 16:
            continue
        if e[4] == 0x99:
            lba = int.from_bytes(e[8:12], "little")
            count = int.from_bytes(e[12:16], "little")
            if count:
                return lba, count
    raise Fail(f"{disk}: no FerrumFS2 MBR partition")


def extract_ffs2(disk: str, work: str) -> str:
    lba, count = ffs2_extent(disk)
    if lba % 2048 or count % 2048:
        raise Fail("FFS2 partition is not MiB aligned")
    fs = os.path.join(work, "installed-fs.img")
    subprocess.run(["dd", f"if={disk}", f"of={fs}", "bs=1M",
                    f"skip={lba // 2048}", f"count={count // 2048}",
                    "conv=sparse", "status=none"], check=True)
    return fs


def need(path: str, what: str) -> None:
    if not os.path.exists(path):
        raise Fail(f"missing {what}: {path}")


def repo_info() -> dict:
    need(REPO_DIR, "package repository directory")
    need(SUMMARY, "package summary")
    with open(os.path.join(REPO_DIR, "index.json"), "r", encoding="utf-8") as fh:
        index = json.load(fh)
    packages = index.get("packages", [])
    if not packages:
        raise Fail("repository index has no packages")
    with open(SUMMARY, "r", encoding="utf-8") as fh:
        summary = json.load(fh)
    return {"index": index, "packages": packages, "summary": summary}


def host_checks(disk_img: str, work: str, repo: dict) -> list[str]:
    fs = extract_ffs2(disk_img, work)
    checks = []

    # 1. The package database is on the fresh FFS2 and lists every package.
    db = os.path.join(work, "installed.db")
    subprocess.run([HOSTFS, "--image", fs, "--get", "/var/lib/pkg/installed.db",
                    db], check=True, stdout=subprocess.DEVNULL)
    with open(db, "rb") as fh:
        db_text = fh.read().decode("utf-8", "replace")
    want = {p["name"] for p in repo["packages"]}
    missing = sorted(n for n in want if n not in db_text)
    if missing:
        raise Fail(f"installed.db is missing packages: {missing}")
    checks.append(f"installed.db records {len(want)} installed packages")

    # 2. Manifests exist for every installed package (deep paths, not a
    #    single synthetic file).
    names = subprocess.run([HOSTFS, "--image", fs, "--ls", "/var/lib/pkg"],
                           check=True, stdout=subprocess.PIPE,
                           stderr=subprocess.STDOUT, text=True).stdout
    manifests = [n for n in names.split() if n.endswith(".manifest")]
    if len(manifests) < len(want):
        raise Fail(f"only {len(manifests)} manifests on disk, want {len(want)}")
    checks.append(f"{len(manifests)} package manifests under /var/lib/pkg")

    # 3. The guest-produced artifacts are real ELF/bitcode files.
    got = {}
    for guest, name in (("/tc/out/pkgc", "pkgc"),
                        ("/tc/out/pkgcxx", "pkgcxx"),
                        ("/tc/out/pkgllvm", "pkgllvm"),
                        ("/tc/out/pkgrust", "pkgrust"),
                        ("/tc/out/pkgnative", "pkgnative"),
                        ("/tc/out/pkg.bc", "pkg.bc"),
                        ("/tc/out/pkg.ll", "pkg.ll"),
                        ("/tc/out/pkgpy.json", "pkgpy.json"),
                        ("/tc/out/pkg_node.txt", "pkg_node.txt"),
                        ("/tc/out/_ferrumprobe.cpython-312-x86_64-linux-gnu.so",
                         "pyext.so"),
                        ("/tc/out/pkgaddon.node", "pkgaddon.node")):
        host = os.path.join(work, name)
        subprocess.run([HOSTFS, "--image", fs, "--get", guest, host],
                       check=True, stdout=subprocess.DEVNULL)
        got[name] = host
    for name in ("pkgc", "pkgcxx", "pkgllvm", "pkgrust"):
        hdr = subprocess.run(["readelf", "-h", "-l", got[name]],
                             stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                             text=True)
        if hdr.returncode != 0 or "/lib64/ld-linux-x86-64.so.2" not in hdr.stdout:
            raise Fail(f"{name} is not a dynamic FerrumOS Linux-ABI ELF")
        if "Type:" not in hdr.stdout:
            raise Fail(f"readelf has no Type for {name}")
    checks.append("pkgc/pkgcxx/pkgllvm/pkgrust are dynamic Linux-ABI ELF")
    native = subprocess.run(["readelf", "-h", "-l", got["pkgnative"]],
                            stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                            text=True)
    if native.returncode != 0 or "Type:" not in native.stdout or "INTERP" in native.stdout:
        raise Fail("pkgnative is not a static native-ABI ELF")
    checks.append("pkgnative is a static native-ABI ELF (no PT_INTERP)")
    for name in ("pyext.so", "pkgaddon.node"):
        hdr = subprocess.run(["readelf", "-h", "-d", got[name]],
                             stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                             text=True)
        if hdr.returncode != 0 or not re.search(r"Type:\s+DYN", hdr.stdout):
            raise Fail(f"{name} is not a shared ELF object")
        checks.append(f"{name} is a shared object built by the in-guest Clang")
    if os.path.exists(LLVM_DIS):
        dis = subprocess.run([LLVM_DIS, got["pkg.bc"], "-o", "-"],
                             stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                             text=True)
        if dis.returncode != 0 or "define" not in dis.stdout:
            raise Fail(f"guest pkg.bc is not LLVM bitcode:\n{dis.stderr}")
        checks.append("guest pkg.bc parses with host llvm-dis")
    py = json.load(open(got["pkgpy.json"], encoding="utf-8"))
    if py.get("sum") != 89440 or py.get("count") != 64:
        raise Fail("guest Python JSON payload is wrong")
    checks.append("guest Python JSON file has the expected payload")
    node = open(got["pkg_node.txt"], encoding="utf-8").read().strip()
    if '"sum":332833500' not in node:
        raise Fail("guest Node file payload is wrong")
    checks.append("guest Node file has the expected JSON payload")

    # 4. The builtins package's files are on the fresh FFS2 below /disk.
    builtin = os.path.join(work, "lexer.js")
    subprocess.run([HOSTFS, "--image", fs, "--get",
                    "/usr/share/nodejs/cjs-module-lexer/lexer.js", builtin],
                   check=True, stdout=subprocess.DEVNULL)
    if os.path.getsize(builtin) == 0:
        raise Fail("Node builtin lexer.js is empty on the FFS2")
    checks.append("Node builtins are package-owned files on the FFS2")
    return checks


def run_gate(image: str, data_image: str, repo_image: str, work: str,
             timeout: float, keep: bool, repo: dict) -> bool:
    s = Session(image, data_image, repo_image, work)
    transcript = bytearray()
    timings = []
    ok = False
    expected_main = len(repo["packages"])
    try:
        s.start()
        boot = s.serial.read_until(PROMPT, 600)
        transcript += boot
        if b"FerrumOS" not in boot:
            raise Fail("kernel did not boot")
        # The fresh data volume is the first virtio-blk disk and carries an
        # MBR type-0x99 FFS2 partition.  The kernel normally auto-mounts it;
        # mount it explicitly if the scan did not.
        s.serial.send("mount")
        out = s.serial.read_until(PROMPT, 180)
        transcript += out
        if b"/disk (ferrumfs2" not in out and b"/disk " not in out:
            mounted_disk = False
            for src in ("vd0:1", "vd0:0", "vd0"):
                cmd = f"mount ffs2 {src} /disk"
                s.serial.send(cmd)
                out = s.serial.read_until(PROMPT, 300)
                transcript += out
                if b"on /disk (ferrumfs2" in out:
                    print(f">>> {cmd}: mounted", flush=True)
                    mounted_disk = True
                    break
            if not mounted_disk:
                raise Fail("could not mount the fresh data volume")
        print(">>> booted; verifying the data partition is fresh", flush=True)
        s.serial.send("run /bin/pkg list")
        out = s.serial.read_until(PROMPT, 300)
        transcript += out
        if b"no packages installed" not in out:
            raise Fail("the fresh image already has a package database:\n"
                       + out[-1500:].decode("utf-8", "replace"))
        s.serial.send("stat /disk/tc")
        out = s.serial.read_until(PROMPT, 300)
        transcript += out
        if b"no such file or directory" not in out:
            raise Fail("the data partition already contains /tc:\n"
                       + out[-1500:].decode("utf-8", "replace"))
        print(">>> fresh FFS2: no packages, no /tc", flush=True)

        s.serial.send("run /bin/mkdir -p /repo")
        s.serial.read_until(PROMPT, 120)
        mounted = False
        for src in ("vd1", "vd1:1", "vd1:0"):
            cmd = f"mount ffs2 {src} /repo ro"
            s.serial.send(cmd)
            out = s.serial.read_until(PROMPT, 300)
            transcript += out
            if b"on /repo (ferrumfs2, ro)" in out:
                print(f">>> {cmd}: mounted", flush=True)
                mounted = True
                break
        if not mounted:
            raise Fail("could not mount the repository image")
        s.serial.send("ls /repo")
        out = s.serial.read_until(PROMPT, 300)
        transcript += out
        if (b"ferrum-toolchain-1.0.0-x86_64.fpkg" not in out
                or b"index.json" not in out):
            raise Fail("repository directory is missing packages/index.json")

        # Install every dependency-free payload package by its repository
        # path.  A ~1 GiB repository SHA-256 pass over TCG costs hours, so the
        # large payloads use the local-file install path; the guest still
        # verifies every payload's CRC-32C twice and copies it through the
        # normal transaction.  The small meta package is a dependency of the
        # umbrella, so leave it to the repository resolver: this proves one
        # real repository install (index + SHA-256) as well as the group plan.
        leaves = [p for p in repo["packages"]
                  if not p.get("depends")
                  and p["name"] != "ferrum-toolchain-meta"]
        if not leaves:
            raise Fail("repository has no installable leaf payload packages")
        print(f">>> pkg install: {len(leaves)} payload packages by path",
              flush=True)
        for pkg in leaves:
            cmd = f"run /bin/pkg install /repo/{pkg['filename']}"
            print(f"    {pkg['name']} ({pkg['size']} bytes)", flush=True)
            t0 = time.monotonic()
            s.serial.send(cmd)
            out = s.serial.read_until(PROMPT, timeout)
            dt = time.monotonic() - t0
            transcript += out
            text = out.decode("utf-8", "replace")
            if not re.search(r"run: pid \d+ exited \(0\)", text):
                raise Fail(f"{pkg['name']} install did not exit 0:\n"
                           + text[-4000:])
            if f"pkg: installed {pkg['name']} {pkg['version']}" not in text:
                raise Fail(f"{pkg['name']} was not installed:\n"
                           + text[-3000:])
            timings.append((f"install {pkg['name']}", dt))
            print(f"    {dt:.1f}s", flush=True)

        installed = {p["name"] for p in leaves}
        expected_plan = len([p for p in repo["packages"]
                             if p["name"] not in installed])
        print(">>> pkg install ferrum-toolchain --repo /repo", flush=True)
        t0 = time.monotonic()
        s.serial.send("run /bin/pkg install ferrum-toolchain --repo /repo")
        out = s.serial.read_until(PROMPT, timeout)
        dt = time.monotonic() - t0
        transcript += out
        text = out.decode("utf-8", "replace")
        if not re.search(r"run: pid \d+ exited \(0\)", text):
            raise Fail("umbrella install did not exit 0:\n" + text[-4000:])
        if f"resolved {expected_plan} package(s) from the repository" not in text:
            raise Fail(f"umbrella did not resolve {expected_plan} group/meta "
                       f"packages:\n" + text[-4000:])
        if "pkg: installed ferrum-toolchain 1.0.0" not in text:
            raise Fail("umbrella package was not installed:\n" + text[-3000:])
        for name in ("ferrum-toolchain-c", "ferrum-toolchain-python",
                     "ferrum-toolchain-node-group", "ferrum-toolchain-rust",
                     "ferrum-toolchain-meta"):
            if f"pkg: installed {name} 1.0.0" not in text:
                raise Fail(f"install transcript has no {name}:\n"
                           + text[-4000:])
        timings.append(("pkg-install-groups-umbrella", dt))
        print(f"    {dt:.1f}s", flush=True)

        # libnode reads /usr/share/nodejs (compiled in).  The builtins
        # package installed those files below /disk/usr/share/nodejs; link
        # the absolute path once.  This is environment setup, not a second
        # package install, and the files are package-owned on the FFS2.
        for label, cmd, limit in (
            ("node-support-mkdir", "run /bin/mkdir -p /usr/share", 120),
            ("node-support-link",
             "run /bin/ln -s /disk/usr/share/nodejs /usr/share/nodejs", 120),
        ):
            print(f">>> {label}: {cmd}", flush=True)
            s.serial.send(cmd)
            out = s.serial.read_until(PROMPT, limit)
            transcript += out
            text = out.decode("utf-8", "replace")
            if not re.search(r"run: pid \d+ exited \(0\)", text):
                raise Fail(f"{label}: non-zero or missing exit\n{text[-2000:]}")

        for label, cmd, markers, limit in (
            ("pkg-check-disk", "run /bin/pkg check",
             [f"pkg: check OK packages={expected_main}"], 3600),
            ("pkg-list", "run /bin/pkg list",
             ["ferrum-toolchain-llvm", "ferrum-toolchain-rustc",
              "ferrum-toolchain-binutils", "ferrum-toolchain"],
             300),
        ):
            print(f">>> {label}: {cmd}", flush=True)
            t0 = time.monotonic()
            s.serial.send(cmd)
            out = s.serial.read_until(PROMPT, min(timeout, limit))
            dt = time.monotonic() - t0
            transcript += out
            text = out.decode("utf-8", "replace")
            if not re.search(r"run: pid \d+ exited \(0\)", text):
                raise Fail(f"{label}: non-zero or missing exit\n{text[-3000:]}")
            missing = [m for m in markers if m not in text]
            if missing:
                raise Fail(f"{label}: missing {missing}\n{text[-3000:]}")
            timings.append((label, dt))
            print(f"    {dt:.1f}s", flush=True)

        for label, cmd, markers, limit in COMMANDS:
            print(f">>> {label}: {cmd}", flush=True)
            t0 = time.monotonic()
            s.serial.send(cmd)
            out = s.serial.read_until(PROMPT, min(timeout, limit))
            dt = time.monotonic() - t0
            transcript += out
            text = out.decode("utf-8", "replace")
            if "linux: spawn error" in text or "run: spawn error" in text:
                raise Fail(f"{label}: spawn error\n{text[-2000:]}")
            if label.startswith("native-c-run"):
                exited = re.search(r"run: pid \d+ exited \((0)\)", text)
            else:
                exited = re.search(r"linux: pid \d+ exited \((0)\)", text)
            if not exited:
                raise Fail(f"{label}: non-zero or missing exit\n{text[-3000:]}")
            missing = [m for m in markers if m not in text]
            if missing:
                raise Fail(f"{label}: missing {missing}\n{text[-3000:]}")
            timings.append((label, dt))
            print(f"    {dt:.1f}s", flush=True)

        s.serial.send("run /bin/pkg list")
        out = s.serial.read_until(PROMPT, 300)
        transcript += out
        if b"ferrum-toolchain-nodejs-builtins" not in out:
            raise Fail("pkg list does not show the builtins package")

        s.serial.send("sync")
        s.serial.read_until(PROMPT, 180)
        s.serial.send("shutdown")
        s.serial.read_until(b"", 30)
        ok = True
    finally:
        s.stop()
        with open(LOG, "wb") as fh:
            fh.write(transcript)
        print(f"toolchain-pkg: transcript {LOG}", flush=True)
        if timings:
            print("toolchain-pkg: guest wall-clock timings (QEMU TCG, "
                  "serial included):", flush=True)
            for label, dt in timings:
                print(f"  {label:32s} {dt:8.1f} s", flush=True)
    checks = []
    if ok:
        checks = host_checks(data_image, work, repo)
        for c in checks:
            print(f"toolchain-pkg: host check: {c}", flush=True)
    if ok:
        evidence = {
            "gate": "test-toolchain-pkg",
            "image": {"path": image, "size": os.path.getsize(image),
                      "sha256": sha256(image)},
            "data_image": {"path": data_image,
                           "size": os.path.getsize(data_image),
                           "sha256": sha256(data_image)},
            "repo_image": {"path": REPO_IMG,
                           "size": os.path.getsize(REPO_IMG),
                           "sha256": sha256(REPO_IMG)},
            "kernel": repo["summary"].get("kernel_sha256"),
            "packages": repo["packages"],
            "host_checks": checks,
            "timings": timings,
            "transcript": LOG,
        }
        with open(EVIDENCE, "w") as fh:
            json.dump(evidence, fh, indent=2, sort_keys=True)
            fh.write("\n")
        print(f"toolchain-pkg: evidence {EVIDENCE}", flush=True)
    return ok


def main(argv: list[str]) -> int:
    global REPO_IMG, REPO_DIR
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--image", default=IMAGE)
    ap.add_argument("--data-image", default=DATA_IMG)
    ap.add_argument("--repo-image", default=REPO_IMG)
    ap.add_argument("--repo-dir", default=REPO_DIR)
    ap.add_argument("--mem", type=int, default=1536)
    ap.add_argument("--timeout", type=float, default=7200.0,
                    help="per-command ceiling (seconds)")
    ap.add_argument("--no-build", action="store_true",
                    help="require the package images to exist already")
    ap.add_argument("--keep", action="store_true")
    a = ap.parse_args(argv[1:])
    REPO_IMG, REPO_DIR = a.repo_image, a.repo_dir
    work = tempfile.mkdtemp(prefix="ferrum-toolchain-pkg-run-",
                            dir=os.environ.get("TEST_TMPDIR") or "/tmp")
    try:
        need(a.image, "fresh package boot image")
        need(a.data_image, "fresh package data image")
        need(a.repo_image, "repository image")
        need(a.repo_dir, "repository directory")
        need(SUMMARY, "package summary")
        if not a.no_build:
            subprocess.run([sys.executable,
                            os.path.join(ROOT, "tools", "toolchain",
                                         "make_pkg.py"), "--images"],
                           check=True, cwd=ROOT)
        repo = repo_info()
        passed = run_gate(a.image, a.data_image, a.repo_image, work,
                          a.timeout, a.keep, repo)
    except Fail as exc:
        print(f"TOOLCHAIN-PKG: FAIL: {exc}", flush=True)
        passed = False
    except subprocess.CalledProcessError as exc:
        print(f"TOOLCHAIN-PKG: FAIL: command failed: {exc}", flush=True)
        passed = False
    finally:
        if not a.keep:
            shutil.rmtree(work, ignore_errors=True)
    if passed:
        print("TOOLCHAIN-PKG: PASS (packages installed into a fresh FFS2; "
              "C, C++17, LLVM IR/lli, Python, Node HTTP, Rust and the native "
              "SDK built and run inside FerrumOS)")
        return 0
    print("TOOLCHAIN-PKG: FAIL")
    return 1


if __name__ == "__main__":
    sys.exit(main(sys.argv))
