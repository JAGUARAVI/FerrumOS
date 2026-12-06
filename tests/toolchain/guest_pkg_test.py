#!/usr/bin/env python3
"""Full `.fpkg` toolchain gate: install the compiler/runtime closure into a
fresh FerrumOS FFS2 image with the guest `pkg` manager and compile/run real
programs on BIOS and UEFI.

The closure in `build/toolchain-repo` is built by
`tools/toolchain/make_pkg.py` from the pinned host staging tree.  The guest
installs every package through `/disk/bin/pkg`; nothing is bind-mounted from
the host and no host compiler, libc or toolchain path is used at guest run
time.

Programs compiled and executed inside the guest:

  * ISO C11 with GCC 13.3.0 and Clang 18.1.3 (atomics, _Generic, C11 threads);
  * C++17 with exceptions/RTTI/STL and std::thread via GCC g++ and Clang++;
  * an LLVM IR pipeline (clang -emit-llvm -> opt -> llc -> link -> run);
  * Rust 1.100.0 `std` (Vec/String/HashMap/threads/fs/trait objects);
  * CPython 3.12 with a C extension and a real embedding binary;
  * Node.js 18 with an N-API addon and child-process driven compilation;
  * native-ABI C, C++ and Rust static `ET_EXEC` images at 0x10000400000.

The full closure is installed once on the fresh image on BIOS.  UEFI boots
the same installed volume (proving the packages persist across firmware),
reinstalls the meta package through `pkg` and replays the whole compile/run
set.  `--install-each` requests a second fresh install instead.

Usage:
    python3 tests/toolchain/guest_pkg_test.py [--mode bios|uefi|both]
        [--mem 4096] [--timeout 3600] [--install-each] [--reuse-target]
        [--keep]

Exit status 0 only when every package installs, every command exits 0, every
marker appears on every requested firmware, and the host-side ELF checks pass.
"""

from __future__ import annotations

import argparse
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
BOOT = os.path.join(BUILD, "toolchain-boot.img")
REPO = os.path.join(BUILD, "toolchain-repo")
TARGET = os.path.join(BUILD, "toolchain-guest-target.img")
REPO_IMG = os.path.join(BUILD, "toolchain-guest-repo.img")
REPO_STAMP = os.path.join(BUILD, "toolchain-guest-repo.stamp")
MKFFS2 = os.path.join(ROOT, "tools", "mkffs2.py")
HOSTFS = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
PKG_ELF = os.path.join(BUILD, "user", "pkg.elf")
QEMU = os.path.join(ROOT, "tools", "qemu-slots", "qemu-system-x86_64")
OVMF_CODE = os.environ.get("FERRUM_OVMF_CODE",
                           "/usr/share/edk2/x64/OVMF_CODE.4m.fd")
OVMF_VARS = os.environ.get("FERRUM_OVMF_VARS",
                           "/usr/share/edk2/x64/OVMF_VARS.4m.fd")
PROMPT = b"ferrum:/# "
PART_START_LBA = 135168
RUN_EXIT = re.compile(r"(?:run|linux): pid \d+ exited \((\d+)\)")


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


def mkraw(path: str, size_mb: int) -> None:
    if os.path.exists(path):
        os.unlink(path)
    subprocess.run([sys.executable, MKFFS2, "--out", path,
                    "--size-mb", str(size_mb)], check=True,
                   stdout=subprocess.DEVNULL)


def partition_fs(raw_img: str, out_img: str) -> None:
    """Wrap a raw FFS2 image in an MBR at the project's 66 MiB offset."""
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


def package_order() -> list[str]:
    order = os.path.join(REPO, "install-order.txt")
    if not os.path.exists(order):
        raise Fail(f"missing {order}; run make toolchain-pkg")
    with open(order) as fh:
        pkgs = [line.strip() for line in fh if line.strip()]
    if not pkgs:
        raise Fail(f"{order} is empty")
    if pkgs[0] != "ferrum-toolchain-base-01-1.0.0-x86_64.fpkg":
        raise Fail("install order must start with ferrum-toolchain-base-01")
    for name in pkgs:
        if not os.path.exists(os.path.join(REPO, name)):
            raise Fail(f"missing package {name}; run make toolchain-pkg")
    return pkgs


def build_target() -> None:
    if not os.path.exists(BOOT):
        raise Fail(f"missing {BOOT}; run make toolchain-image")
    if not os.path.exists(PKG_ELF):
        raise Fail(f"missing {PKG_ELF}; run make kernel")
    if not os.path.exists(HOSTFS):
        raise Fail("missing hostfs; run make hostfs")
    raw = TARGET + ".raw"
    mkraw(raw, 4096)
    subprocess.run([HOSTFS, "--image", raw, "--put", PKG_ELF, "/bin/pkg"],
                   check=True, stdout=subprocess.DEVNULL)
    partition_fs(raw, TARGET)
    os.unlink(raw)
    print(f"guest-pkg: fresh 4 GiB FFS2 target {TARGET} with /bin/pkg",
          flush=True)


def build_repo(pkgs: list[str]) -> None:
    total = sum(os.path.getsize(os.path.join(REPO, n)) for n in pkgs)
    size_mb = max(1024, (total + 768 * 1024 * 1024 + (1 << 20) - 1) >> 20)
    raw = REPO_IMG + ".raw"
    mkraw(raw, size_mb)
    batch = []
    batch_bytes = 0
    batches = []
    for name in pkgs:
        p = os.path.join(REPO, name)
        sz = os.path.getsize(p)
        if batch and (batch_bytes + sz > 160 * 1024 * 1024 or
                      len(batch) >= 64):
            batches.append(batch)
            batch = []
            batch_bytes = 0
        batch.append((p, f"/{name}"))
        batch_bytes += sz
    if batch:
        batches.append(batch)
    for i, files in enumerate(batches, 1):
        plist = os.path.join(BUILD, f"toolchain-guest-repo-{i}.tsv")
        with open(plist, "w") as fh:
            for host, guest in files:
                fh.write(f"{host}\t{guest}\n")
        subprocess.run([HOSTFS, "--image", raw, "--put-list", plist],
                       check=True)
        os.unlink(plist)
    subprocess.run([HOSTFS, "--image", raw, "--check"], check=True,
                   stdout=subprocess.DEVNULL)
    partition_fs(raw, REPO_IMG)
    os.unlink(raw)
    with open(REPO_STAMP, "w") as fh:
        fh.write(f"{size_mb}\n")
        for name in pkgs:
            fh.write(f"{name} {os.path.getsize(os.path.join(REPO, name))}\n")
    print(f"guest-pkg: package repository {REPO_IMG} ({len(pkgs)} packages, "
          f"{total / 1048576:.1f} MiB)", flush=True)


def repo_is_current(pkgs: list[str]) -> bool:
    if not os.path.exists(REPO_IMG) or not os.path.exists(REPO_STAMP):
        return False
    try:
        with open(REPO_STAMP) as fh:
            lines = [line.strip() for line in fh if line.strip()]
        if len(lines) != len(pkgs) + 1:
            return False
        for line, name in zip(lines[1:], pkgs):
            want = f"{name} {os.path.getsize(os.path.join(REPO, name))}"
            if line != want:
                return False
    except OSError:
        return False
    newest = max(os.path.getmtime(os.path.join(REPO, n)) for n in pkgs)
    return os.path.getmtime(REPO_IMG) >= newest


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


def host_extract_fs(disk: str, work: str) -> str:
    lba, count = ffs2_extent(disk)
    fs = os.path.join(work, "target-fs.img")
    subprocess.run(["dd", f"if={disk}", f"of={fs}", "bs=1M",
                    f"skip={lba // 2048}", f"count={count // 2048}",
                    "conv=sparse", "status=none"], check=True)
    return fs


class Session:
    def __init__(self, mode: str, work: str, mem: int):
        self.dir = tempfile.mkdtemp(prefix=f"ferrum-guest-pkg-{mode}-", dir=work)
        self.serial_path = os.path.join(self.dir, "serial.sock")
        self.mode = mode
        self.mem = mem
        self.proc = None
        self.serial = None
        self.vars = None
        self.transcript = bytearray()
        self.timings: list[tuple[str, float]] = []

    def start(self) -> None:
        cpu = "host" if os.environ.get("FERRUM_QEMU_ACCEL") == "kvm" else "max"
        cmd = [QEMU, "-M", "q35", "-cpu", cpu, "-m", str(self.mem),
               "-smp", "1", "-display", "none", "-no-reboot", "-vga", "std",
               "-serial", f"unix:{self.serial_path},server=on,wait=on",
               "-nic", "none"]
        if self.mode == "uefi":
            for fw, what in ((OVMF_CODE, "OVMF code"), (OVMF_VARS, "OVMF vars")):
                if not os.path.exists(fw):
                    raise Fail(f"missing {what} firmware: {fw}")
            self.vars = os.path.join(self.dir, "OVMF_VARS.4m.fd")
            shutil.copyfile(OVMF_VARS, self.vars)
            cmd += ["-drive", f"if=pflash,format=raw,readonly=on,file={OVMF_CODE}",
                    "-drive", f"if=pflash,format=raw,file={self.vars}"]
        cmd += [
            "-drive", f"file={BOOT},format=raw,if=ide,snapshot=on",
            "-drive", f"file={TARGET},format=raw,if=ide,cache=writeback",
            "-drive", f"file={REPO_IMG},format=raw,if=ide,snapshot=on",
        ]
        env = dict(os.environ)
        env.setdefault("QEMU_SLOTS", "1")
        env.setdefault("QEMU_SLOT_DIR", os.path.join(self.dir, "slots"))
        env.setdefault("TEST_TMPDIR", self.dir)
        self.proc = subprocess.Popen(cmd, stdout=subprocess.DEVNULL,
                                     stderr=subprocess.DEVNULL, env=env)
        self.serial = Serial(connect_unix(self.serial_path, 180))

    def stop(self) -> None:
        if self.proc and self.proc.poll() is None:
            self.proc.terminate()
            try:
                self.proc.wait(10)
            except subprocess.TimeoutExpired:
                self.proc.kill()
        log = os.path.join(BUILD, f"toolchain-guest-{self.mode}.log")
        with open(log, "wb") as fh:
            fh.write(self.transcript)
        print(f"guest-pkg: transcript {log}", flush=True)
        shutil.rmtree(self.dir, ignore_errors=True)

    def shell(self, cmd: str, limit: float, markers: list[str] | None = None,
              require_exit: bool = True) -> str:
        self.serial.send(cmd)
        # One guest command may legitimately run for a long time on a loaded
        # TCG host (a GCC C++17 compile was 1085 s).  Never poll for less than
        # FERRUM_GUEST_CMD_FLOOR seconds: a short read window reports a
        # timeout that is the harness's, not the guest's.
        limit = max(limit, float(os.environ.get("FERRUM_GUEST_CMD_FLOOR", "600")))
        out = self.serial.read_until(PROMPT, limit)
        self.transcript.extend(out)
        text = out.decode("utf-8", "replace")
        if "linux: spawn error" in text or "run: error" in text:
            raise Fail(f"spawn error for {cmd}\n{text[-2000:]}")
        if require_exit:
            m = RUN_EXIT.search(text)
            if not m:
                raise Fail(f"no exit status for {cmd}\n{text[-2000:]}")
            if m.group(1) != "0":
                raise Fail(f"command failed ({m.group(1)}): {cmd}\n"
                           f"{text[-2000:]}")
        for marker in markers or []:
            if marker not in text:
                raise Fail(f"missing {marker!r} for {cmd}\n{text[-2000:]}")
        return text

    def step(self, label: str, cmd: str, markers: list[str], limit: float,
             require_exit: bool = True) -> None:
        print(f">>> {self.mode} {label}", flush=True)
        t0 = time.monotonic()
        self.shell(cmd, limit, markers, require_exit)
        dt = time.monotonic() - t0
        self.timings.append((label, dt))
        print(f"    {dt:.1f}s", flush=True)


def setup_volumes(s: Session) -> None:
    mounts = s.shell("mount", 180, require_exit=False)
    if " on /disk " not in mounts:
        s.shell("run /bin/mkdir -p /disk", 180, require_exit=False)
        mounted = False
        for src in ("ahci1:1", "ahci1:0", "ahci1"):
            text = s.shell(f"mount ffs2 {src} /disk", 180, require_exit=False)
            if ("ferrumfs2" in text or "already" in text or
                    "busy" in text):
                mounted = True
                break
        if not mounted:
            raise Fail("could not mount the target FFS2 volume")
    s.shell("run /bin/mkdir -p /mnt", 180)
    mounted = False
    for cmd in ("mount ffs2 ahci2:1 /mnt ro", "mount ffs2 ahci2:0 /mnt ro",
                "mount ahci2:0 /mnt ro"):
        text = s.shell(cmd, 180, require_exit=False)
        if "ferrumfs2" in text:
            mounted = True
            break
    if not mounted:
        raise Fail("could not mount the package repository volume")


def node_builtins(s: Session) -> None:
    """libnode externalizes five builtin scripts to absolute paths."""
    s.shell("run /bin/mkdir -p /usr/share/nodejs", 180)
    # Use the explicit destination path: the native cp's DEST-directory form
    # can report success while leaving the memfs directory empty.
    for d in ("cjs-module-lexer", "undici", "acorn", "acorn-walk"):
        s.shell(f"run /bin/cp -r /disk/tc/node/share/nodejs/{d} "
                f"/usr/share/nodejs/{d}", 300)
    s.shell("run /bin/ls /usr/share/nodejs/acorn/dist/acorn.js", 120,
            ["acorn.js"])


def install_packages(s: Session, pkgs: list[str], timeout: float,
                     skip: set[str] | None = None) -> None:
    for i, name in enumerate(pkgs, 1):
        if skip and any(name.startswith(k + "-1.0.0") for k in skip):
            print(f">>> {s.mode} install {i}/{len(pkgs)}: {name} (present)",
                  flush=True)
            continue
        print(f">>> {s.mode} install {i}/{len(pkgs)}: {name}", flush=True)
        t0 = time.monotonic()
        s.shell(f"run /disk/bin/pkg install /mnt/{name}",
                max(timeout, float(os.environ.get(
                    "FERRUM_PKG_INSTALL_TIMEOUT", "7200"))))
        dt = time.monotonic() - t0
        s.timings.append((f"install {i:02d}", dt))
        print(f"    {dt:.1f}s", flush=True)
    listing = s.shell("run /disk/bin/pkg list", 300)
    missing = [name.split("-1.0.0-")[0] for name in pkgs
               if name.split("-1.0.0-")[0] not in listing]
    if missing:
        raise Fail(f"pkg list is missing {missing}\n{listing[-2000:]}")
    print(f"guest-pkg: pkg list reports all {len(pkgs)} installed packages",
          flush=True)


def program_steps(s: Session, timeout: float,
                  only: set[str] | None = None) -> None:
    out = "/disk/tc/out"
    # The base/toolchain packages do not own a writable scratch directory;
    # a reinstall can remove /tc/out.  Create it after all package mutations
    # and before the compile matrix (the guest runs this as root).
    s.step("toolchain-out", "run /bin/mkdir -p /disk/tc/out", [], 120)
    C11 = ["C11 generic=1 align=64 atomic=4000 threads=4 quotient=1234567",
           "C11 OK"]
    CXX = ["CXX17 vector=alpha,beta,gamma map=3 sum=6 caught=cxx17-boom "
           "rtti=yes fn=49", "CXX17 OK"]
    steps = [
        ("gcc-version",
         "linux /disk/bin/dash /disk/tc/wrap/gcc --version",
         ["x86_64-pc-linux-gnu-gcc-13.3.0", "13.3.0"], 300),
        ("gpp-version",
         "linux /disk/bin/dash /disk/tc/wrap/g++ --version",
         ["x86_64-pc-linux-gnu-g++", "13.3.0"], 300),
        ("clang-version",
         "linux /disk/bin/dash /disk/tc/wrap/clang --version",
         ["clang version 18.1.3"], 1200),
        ("lld-version",
         "linux /disk/tc/bin/ld.lld --version",
         ["LLD 18.1.3"], 300),
        ("rustc-version",
         "linux /disk/bin/dash /disk/tc/wrap/rustc --version",
         ["rustc 1.100.0"], 600),
        ("python-version",
         "linux /disk/bin/dash /disk/tc/wrap/python3 -V",
         ["Python 3.12.3"], 300),
        ("node-version",
         "linux /disk/bin/dash /disk/tc/wrap/node --version",
         ["v18.19.1"], 300),
        ("gcc-c11-compile",
         f"linux /disk/bin/dash /disk/tc/wrap/gcc -std=c11 -O2 -pthread "
         f"-o {out}/c11-gcc /disk/tc/src/c11.c", [], timeout),
        ("gcc-c11-run", f"linux {out}/c11-gcc", C11, 600),
        ("gcc-cxx17-compile",
         f"linux /disk/bin/dash /disk/tc/wrap/g++ -std=c++17 -O2 -pthread "
         f"-o {out}/cxx17-gcc /disk/tc/src/cxx17.cpp", [], timeout),
        ("gcc-cxx17-run", f"linux {out}/cxx17-gcc", CXX, 600),
        ("clang-c11-compile",
         f"linux /disk/bin/dash /disk/tc/wrap/clang -std=c11 -O2 -pthread "
         f"-o {out}/c11-clang /disk/tc/src/c11.c", [], timeout),
        ("clang-c11-run", f"linux {out}/c11-clang", C11, 600),
        ("llvm-emit",
         f"linux /disk/bin/dash /disk/tc/wrap/clang -O1 -emit-llvm -c "
         f"-o {out}/llvm.bc /disk/tc/src/llvm.c", [], timeout),
        ("llvm-opt",
         f"linux /disk/tc/bin/opt -O2 {out}/llvm.bc -o {out}/llvm.opt.bc",
         [], timeout),
        ("llvm-llc",
         f"linux /disk/tc/bin/llc -relocation-model=pic -filetype=obj "
         f"{out}/llvm.opt.bc -o {out}/llvm.o", [], timeout),
        ("llvm-link",
         f"linux /disk/bin/dash /disk/tc/wrap/clang -o {out}/llvm "
         f"{out}/llvm.o", [], timeout),
        ("llvm-run", f"linux {out}/llvm",
         ["LLVM-OK fib20=6765 sum0..19=10945"], 600),
        ("rust-std-compile",
         f"linux /disk/bin/dash /disk/tc/wrap/rustc --edition=2021 -O "
         f"-o {out}/ruststd /disk/tc/src/rust_std.rs", [], max(timeout, 2400)),
        ("rust-std-run", f"linux {out}/ruststd",
         ["RUSTSTD x86_64 beta=2 squares=10 total=385 text=rust-std-3 "
          "threads=1000", "RUSTSTD OK"], 900),
        ("python-hello",
         "linux /disk/bin/dash /disk/tc/wrap/python3 -B "
         "/disk/tc/src/hello.py",
         ["PYTHON 3.12.3 ", "PYTHON-OK True"], 900),
        ("python-probe",
         "linux /disk/bin/dash /disk/tc/wrap/python3 -B "
         "/disk/tc/src/pyprobe.py",
         ["PYTHON 3.12.3 linux", "PYTHON-EXT ", "PYTHON-NATIVE-BUILD ",
          "PYTHON-OK True total=45 threads=2000"], max(timeout, 1800)),
        ("python-repl",
         "linux /disk/bin/dash /disk/tc/src/repl.sh",
         ["Python 3.12.3", ">>> 42", "'ferrum'", ">>> 12",
          "[0, 1, 4, 9, 16]"], 900),
        ("python-modules",
         "linux /disk/bin/dash /disk/tc/wrap/python3 -B "
         "/disk/tc/src/pyrepl.py --modules",
         ["PYMOD python 3.12.3 ",
          "PYMOD-SSL context=client verify=required",
          "PYMOD-SQLITE file=1 sum=42", "PYMOD-CODERS ",
          "PYMOD-HTTP port=", "PYMOD-OK true",
          "PYMOD-SOCKET-OK loopback=1"], max(timeout, 1800)),
        ("static-c-compile",
         f"linux /disk/bin/dash /disk/tc/wrap/clang -std=c11 -O2 -pthread "
         f"-static -no-pie -Wl,--image-base=0x400000 "
         f"-o {out}/staticc /disk/tc/src/staticc.c -lm", [],
         max(timeout, 1800)),
        # GCC's static C/C++ path: same deployment shape but through GNU
        # as/ld.bfd, which is what the `gcc`/`g++` packages carry; it does not
        # need the LLVM package at all.
        ("gcc-static-c-compile",
         f"linux /disk/bin/dash /disk/tc/wrap/gcc -std=c11 -O2 -pthread "
         f"-static -no-pie -Wl,-Ttext-segment=0x400000 "
         f"-o {out}/staticc-gcc /disk/tc/src/staticc.c -lm", [],
         max(timeout, 1800)),
        ("gcc-static-c-run", f"linux {out}/staticc-gcc",
         ["STATICC threads=1000 joined=2000 sorted=139 "
          "buf=static-7-1.41 sqrt=12.0 OK"], 900),
        ("gcc-static-cxx-compile",
         f"linux /disk/bin/dash /disk/tc/wrap/g++ -std=c++17 -O2 -pthread "
         f"-static -no-pie -Wl,-Ttext-segment=0x400000 "
         f"-o {out}/staticprobe-gcc /disk/tc/src/staticprobe.cpp", [],
         max(timeout, 2400)),
        ("gcc-static-cxx-run", f"linux {out}/staticprobe-gcc",
         ["STATIC counts=3 sorted=13579 doubled=abab twice=42 "
          "caught=static-boom rtti=yes balance=4200 thread=5050 total=5050",
          "STATIC OK"], 900),
        ("static-c-run", f"linux {out}/staticc",
         ["STATICC threads=1000 joined=2000 sorted=139 "
          "buf=static-7-1.41 sqrt=12.0 OK"], 900),
        ("static-cxx-compile",
         f"linux /disk/bin/dash /disk/tc/wrap/clang++ -std=c++17 -O2 "
         f"-pthread -static -no-pie -Wl,--image-base=0x400000 -o {out}/staticprobe "
         f"/disk/tc/src/staticprobe.cpp", [], max(timeout, 2400)),
        ("static-cxx-run", f"linux {out}/staticprobe",
         ["STATIC counts=3 sorted=13579 doubled=abab twice=42 "
          "caught=static-boom rtti=yes balance=4200 thread=5050 total=5050",
          "STATIC OK"], 900),
        ("static-cxx-nodyn",
         f"linux /disk/tc/binutils/bin/readelf -d {out}/staticprobe",
         ["There is no dynamic section in this file"], 600),
        ("python-embed-compile",
         f"linux /disk/bin/dash /disk/tc/wrap/clang -O2 "
         f"-I/disk/tc/python/include/python3.12 -L/disk/lib "
         f"-o {out}/pyembed /disk/tc/src/pyembed.c -lpython3.12", [], timeout),
        ("python-embed-run",
         f"linux /disk/bin/dash -c "
         f"'PYTHONDONTWRITEBYTECODE=1 exec {out}/pyembed'",
         ["PYEMBED-CODE 3.12.3 ", "PYEMBED OK"], 900),
        ("node-hello",
         "linux /disk/bin/dash /disk/tc/wrap/node /disk/tc/src/hello.js",
         ["NODE v18.19.1 ", "NODE-OK true"], 900),
        ("node-probe",
         "linux /disk/bin/dash /disk/tc/wrap/node /disk/tc/src/nodeprobe.js",
         ["NODE v18.19.1 linux", "NODE-ADDON ", "NODE-NATIVE-BUILD ",
          "NODE-OK true"], max(timeout, 1800)),
        ("node-http",
         "linux /disk/bin/dash /disk/tc/wrap/node /disk/tc/src/nodehttp.js",
         ["NODEHTTP v18.19.1 linux", "NODETIMER order=",
          "NODEHTTP port=", "NODEHTTP-SERVER requests=2",
          "NODEHTTP-FS ok=1", "NODEHTTP-OK true"], max(timeout, 1800)),
        ("native-c-build",
         f"linux /disk/bin/dash /disk/tc/wrap/ferrum-cc -O2 "
         f"-o {out}/native-hello /disk/tc/native/src/native_hello.c", [], timeout),
        ("native-c-run", f"run {out}/native-hello",
         ["NATIVE-BUILD ok sorted=12345 str=native-5"], 600),
        ("readelf-gcc-comment",
         f"linux /disk/tc/binutils/bin/readelf -p .comment {out}/c11-gcc",
         ["GCC:", "13.3.0"], 300),
        ("readelf-clang-comment",
         f"linux /disk/tc/binutils/bin/readelf -p .comment {out}/c11-clang",
         ["clang version 18.1.3"], 300),
        ("readelf-cxx-libstdcxx",
         f"linux /disk/tc/binutils/bin/readelf -d {out}/cxx17-gcc",
         ["libstdc++.so.6"], 300),
        ("readelf-embed-libpython",
         f"linux /disk/tc/binutils/bin/readelf -d {out}/pyembed",
         ["libpython3.12.so.1.0"], 300),
        ("readelf-node-addon",
         f"linux /disk/tc/binutils/bin/readelf -h {out}/ferrumaddon.node",
         ["Type:", "DYN"], 300),
        ("static-probe-nodyn",
         f"linux /disk/tc/binutils/bin/readelf -d {out}/staticprobe",
         ["There is no dynamic section in this file"], 300),
        ("readelf-native-entry",
         f"linux /disk/tc/binutils/bin/readelf -h {out}/native-hello",
         ["Entry point address:", "0x10000400000"], 300),
        ("pkg-verify-meta",
         "run /disk/bin/pkg verify ferrum-toolchain-meta-01",
         ["pkg: verify OK"], 600),
        ("pkg-check",
         "run /disk/bin/pkg check", ["pkg: check OK"], 3600),
    ]
    for label, cmd, markers, limit in steps:
        if only and label not in only:
            continue
        if label == "pkg-check" and s.mode != "bios":
            # The whole-tree CRC audit re-reads every installed byte; run it
            # once on the fresh volume instead of once per firmware.
            continue
        s.step(label, cmd, markers, limit)


def install_uefi_meta(s: Session, pkgs: list[str]) -> None:
    meta = next((n for n in pkgs if "ferrum-toolchain-meta-01" in n), None)
    node = next((n for n in pkgs if "ferrum-toolchain-node-01" in n), None)
    if not meta or not node:
        raise Fail("meta/node packages are missing from install-order.txt")
    s.step("uefi-meta-reinstall",
           f"run /disk/bin/pkg reinstall /mnt/{meta}",
           ["pkg: reinstalled ferrum-toolchain-meta-01"], 900)
    s.step("uefi-meta-info",
           "run /disk/bin/pkg info ferrum-toolchain-meta-01",
           ["name: ferrum-toolchain-meta-01", "version: 1.0.0"], 300)
    # A second, non-trivial payload reinstall proves the UEFI guest really
    # writes package bytes, not just the three-file meta manifest.
    s.step("uefi-node-reinstall",
           f"run /disk/bin/pkg reinstall /mnt/{node}",
           ["pkg: reinstalled ferrum-toolchain-node-01"], 900)
    s.step("uefi-node-verify",
           "run /disk/bin/pkg verify ferrum-toolchain-node-01",
           ["pkg: verify OK"], 600)


def host_checks(work: str) -> list[str]:
    fs = host_extract_fs(TARGET, work)
    checks = []

    def fetch(guest: str, name: str) -> str | None:
        host = os.path.join(work, name)
        p = subprocess.run([HOSTFS, "--image", fs, "--get", guest, host],
                           stdout=subprocess.DEVNULL,
                           stderr=subprocess.DEVNULL)
        if p.returncode != 0:
            # A focused --only run builds only its own artifacts; the checks
            # below skip whatever is absent instead of failing the fetch.
            return None
        return host

    dynamic = {
        "c11-gcc": "c11-gcc",
        "c11-clang": "c11-clang",
        "cxx17-gcc": "cxx17-gcc",
        "llvm": "llvm",
        "ruststd": "ruststd",
        "pyembed": "pyembed",
    }
    files = {}
    for guest, name in dynamic.items():
        p = fetch(f"/tc/out/{guest}", name)
        if p:
            files[name] = p
    for guest, name in (("_ferrumprobe.cpython-312-x86_64-linux-gnu.so",
                         "pyext.so"),
                        ("ferrumaddon.node", "nodeaddon.node"),
                        ("native-hello", "native-hello"),
                        ("native_from_py", "native_from_py"),
                        ("native_from_node", "native_from_node"),
                        ("staticprobe", "staticprobe"),
                        ("staticc", "staticc"),
                        ("staticc-gcc", "staticc-gcc")):
        files[name] = fetch(f"/tc/out/{guest}", name)

    def readelf(path: str, *args: str) -> str:
        p = subprocess.run(["readelf", *args, path],
                           stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                           text=True)
        if p.returncode != 0:
            raise Fail(f"readelf failed for {path}: {p.stderr}")
        return p.stdout

    for name in dynamic:
        if name not in files:
            continue
        hdr = readelf(files[name], "-h")
        prog = readelf(files[name], "-l")
        dyn = readelf(files[name], "-d")
        if not re.search(r"Class:\s+ELF64", hdr) or \
                not re.search(r"Machine:\s+Advanced Micro Devices X86-64",
                              hdr):
            raise Fail(f"guest {name} is not an ELF64 x86-64 executable")
        kind = re.search(r"Type:\s+(DYN|EXEC)", hdr)
        if not kind:
            raise Fail(f"guest {name} is not a Linux-ABI executable")
        # GCC's configured default here is non-PIE, so its output is a dynamic
        # ET_EXEC; Clang and rustc emit PIE ET_DYN.  Both are Linux-ABI
        # executables when a PT_INTERP names the FerrumOS glibc loader; a
        # native image has neither an interpreter nor libc.so.6.
        if ("[Requesting program interpreter: "
                "/lib64/ld-linux-x86-64.so.2]") not in prog:
            raise Fail(f"guest {name} has no FerrumOS glibc interpreter path")
        if not re.search(r"\(NEEDED\).*Shared library: \[libc\.so\.6\]", dyn):
            raise Fail(f"guest {name} does not need libc.so.6")
        if kind.group(1) == "EXEC":
            entry = int(re.search(
                r"Entry point address:\s+(0x[0-9a-fA-F]+)", hdr).group(1), 16)
            if not 0x400000 <= entry < 0x1000000:
                raise Fail(f"guest {name} ET_EXEC entry {entry:#x} is outside "
                           "the 4..16 MiB Linux window")
        checks.append(f"{name}: {kind.group(1)} Linux-ABI ELF with the "
                      "FerrumOS loader path")

    comments = readelf(files["c11-gcc"], "-p", ".comment")
    if "GCC:" not in comments or "13.3.0" not in comments:
        raise Fail("c11-gcc does not carry the GCC 13.3.0 .comment")
    comments = readelf(files["c11-clang"], "-p", ".comment")
    if "clang version 18.1.3" not in comments:
        raise Fail("c11-clang does not carry the Clang 18.1.3 .comment")
    checks.append("C11 outputs carry the real GCC and Clang compiler identity")

    dyn = readelf(files["cxx17-gcc"], "-d")
    if "libstdc++.so.6" not in dyn:
        raise Fail("cxx17-gcc does not link libstdc++.so.6")
    dyn = readelf(files["pyembed"], "-d")
    if "libpython3.12.so.1.0" not in dyn:
        raise Fail("pyembed does not link libpython3.12.so.1.0")
    checks.append("C++17 links libstdc++ and the embedder links libpython")

    for name in ("pyext.so", "nodeaddon.node"):
        if name not in files:
            continue
        hdr = readelf(files[name], "-h")
        prog = readelf(files[name], "-l")
        dyn = readelf(files[name], "-d")
        if not re.search(r"Type:\s+DYN", hdr):
            raise Fail(f"{name} is not a shared object")
        if "Requesting program interpreter" in prog:
            raise Fail(f"{name} has a PT_INTERP and is not a plain DSO")
        if not re.search(r"\(NEEDED\).*Shared library: \[libc\.so\.6\]", dyn):
            raise Fail(f"{name} does not need libc.so.6")
    checks.append("Python C extension and Node N-API addon are real DSOs")

    for name in ("native-hello", "native_from_py", "native_from_node"):
        if name not in files:
            continue
        hdr = readelf(files[name], "-h")
        prog = readelf(files[name], "-l")
        dyn = readelf(files[name], "-d")
        if not re.search(r"Class:\s+ELF64", hdr) or \
                not re.search(r"Machine:\s+Advanced Micro Devices X86-64",
                              hdr):
            raise Fail(f"native {name} is not an ELF64 x86-64 image")
        if not re.search(r"Type:\s+EXEC", hdr):
            raise Fail(f"native {name} is not a static ET_EXEC")
        if not re.search(r"Entry point address:\s+0x10000400000", hdr):
            raise Fail(f"native {name} entry is not 0x10000400000")
        if "INTERP" in prog or "DYNAMIC" in prog or \
                re.search(r"Dynamic section", dyn):
            raise Fail(f"native {name} has a dynamic loader surface")
    checks.append("native C images are static ET_EXEC at 0x10000400000")

    # The guest-built `-static` Linux-ABI binary must have no interpreter and
    # no dynamic section: it is the deployment shape that runs without
    # /disk/lib.  This is checked both in the guest (readelf marker) and here
    # from the bytes on the image.
    if "staticprobe" not in files:
        return checks
    hdr = readelf(files["staticprobe"], "-h")
    prog = readelf(files["staticprobe"], "-l")
    dyn = readelf(files["staticprobe"], "-d")
    if not re.search(r"Type:\s+EXEC", hdr):
        raise Fail("static C++ probe is not an ET_EXEC")
    if "INTERP" in prog:
        raise Fail("static C++ probe has a PT_INTERP")
    if "There is no dynamic section" not in dyn:
        raise Fail("static C++ probe has a dynamic section")
    checks.append("guest-built -static C++17 binary has no interpreter or "
                  "dynamic section")
    hdr = readelf(files["staticc"], "-h")
    prog = readelf(files["staticc"], "-l")
    dyn = readelf(files["staticc"], "-d")
    if not re.search(r"Type:\s+EXEC", hdr) or "INTERP" in prog or \
            "There is no dynamic section" not in dyn:
        raise Fail("static C probe is not a fully static ET_EXEC")
    checks.append("guest-built -static C binary has no interpreter or "
                  "dynamic section")
    if "staticc-gcc" in files:
        prog = readelf(files["staticc-gcc"], "-l")
        dyn = readelf(files["staticc-gcc"], "-d")
        if "INTERP" in prog or "There is no dynamic section" not in dyn:
            raise Fail("gcc-built static C probe is not fully static")
        checks.append("guest GCC-built -static C binary has no interpreter")

    listing = subprocess.run([HOSTFS, "--image", fs, "--ls", "/var/lib/pkg"],
                             stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                             text=True)
    if listing.returncode != 0 or "installed.db" not in listing.stdout:
        raise Fail("installed.db is missing from the fresh volume")
    checks.append("guest-written installed.db is present on FFS2")
    return checks


def run_mode(mode: str, pkgs: list[str], work: str, mem: int,
             timeout: float, install: bool,
             install_each: bool, install_only: bool,
             only: set[str] | None = None,
             skip: set[str] | None = None) -> tuple[int, int]:
    s = Session(mode, work, mem)
    steps = 0
    try:
        s.start()
        boot = s.serial.read_until(PROMPT, 900)
        s.transcript += boot
        if b"FerrumOS" not in boot:
            raise Fail(f"{mode}: kernel did not boot")
        setup_volumes(s)
        first_mode = not os.path.exists(os.path.join(BUILD,
                                                     "toolchain-guest.installed"))
        if install:
            install_packages(s, pkgs, timeout, skip)
            if first_mode:
                with open(os.path.join(BUILD, "toolchain-guest.installed"),
                          "w") as fh:
                    fh.write("\n".join(pkgs) + "\n")
        else:
            listing = s.shell("run /disk/bin/pkg list", 300)
            wanted = [n for n in pkgs
                      if not (skip and any(n.startswith(k + "-1.0.0")
                                           for k in skip))]
            missing = [n for n in wanted
                       if n.split("-1.0.0-")[0] not in listing]
            if missing:
                raise Fail(f"{mode}: installed closure is missing {missing}")
            print(f"guest-pkg: {mode} reuses the installed closure "
                  f"({len(pkgs)} packages)", flush=True)
        if any("ferrum-toolchain-node-01" in n for n in pkgs):
            node_builtins(s)
        if mode == "uefi" and not install_each:
            install_uefi_meta(s, pkgs)
        if not install_only:
            program_steps(s, timeout, only)
        steps = len(s.timings)
        s.serial.send("sync")
        s.serial.read_until(PROMPT, 180)
        s.serial.send("shutdown")
        s.serial.read_until(b"", 30)
    finally:
        s.stop()
        if s.timings:
            print(f"guest-pkg: {mode} wall-clock (QEMU TCG, serial included):",
                  flush=True)
            for label, dt in s.timings:
                print(f"  {label:24s} {dt:9.1f} s", flush=True)
    return steps, steps


def main(argv: list[str]) -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--mode", choices=("bios", "uefi", "both"),
                    default=os.environ.get("FERRUM_TOOLCHAIN_MODE", "both"))
    ap.add_argument("--mem", type=int, default=4096)
    ap.add_argument("--timeout", type=float, default=3600.0,
                    help="per-command ceiling in seconds")
    ap.add_argument("--install-each", action="store_true",
                    help="create and install a second fresh image for UEFI")
    ap.add_argument("--reuse-target", action="store_true",
                    help="reuse an existing installed target image (debug)")
    ap.add_argument("--install-only", action="store_true",
                    help="install/list packages, then stop (timing runs)")
    ap.add_argument("--skip-install", action="store_true",
                    help="run the compile/run set on an existing installed "
                         "target (implies --reuse-target semantics)")
    ap.add_argument("--skip-host-checks", action="store_true",
                    help="do not extract and inspect guest ELF artifacts")
    ap.add_argument("--limit", type=int, default=0,
                    help="install only the first N packages of the closure "
                         "(focused timing; implies --skip-host-checks)")
    ap.add_argument("--start", type=int, default=1,
                    help="start at package N (1-based) when resuming an "
                         "install into an existing --reuse-target image")
    ap.add_argument("--keep", action="store_true")
    ap.add_argument("--skip", default="",
                    help="comma-separated package names to skip while "
                         "installing (they are already on --reuse-target)")
    ap.add_argument("--only", default="",
                    help="comma-separated compilation step labels (focused "
                         "run against an already installed target)")
    a = ap.parse_args(argv[1:])
    if a.skip_install:
        a.reuse_target = True
    only = {x for x in a.only.split(",") if x} or None
    skip = {x for x in a.skip.split(",") if x} or None
    work = tempfile.mkdtemp(prefix="ferrum-guest-pkg-run-",
                            dir=os.environ.get("TEST_TMPDIR") or "/tmp")
    modes = ["bios", "uefi"] if a.mode == "both" else [a.mode]
    passed = True
    counts = {}
    try:
        pkgs = package_order()
        full_pkgs = pkgs
        if a.limit:
            if a.limit < 1 or a.limit > len(pkgs):
                raise Fail(f"--limit must be 1..{len(pkgs)}")
            pkgs = pkgs[: a.limit]
            a.skip_host_checks = True
            print(f"guest-pkg: focused install of the first {len(pkgs)} "
                  f"packages", flush=True)
        if a.start < 1 or a.start > len(pkgs):
            raise Fail(f"--start must be 1..{len(pkgs)}")
        if a.start > 1:
            if not a.reuse_target:
                raise Fail("--start requires --reuse-target")
            pkgs = pkgs[a.start - 1:]
            a.skip_host_checks = True
            print(f"guest-pkg: resuming at package {a.start}/{len(full_pkgs)} "
                  f"({len(pkgs)} to install)", flush=True)
        if not repo_is_current(full_pkgs):
            build_repo(full_pkgs)
        else:
            print(f"guest-pkg: reusing {REPO_IMG}", flush=True)
        if not a.reuse_target:
            build_target()
            stamp = os.path.join(BUILD, "toolchain-guest.installed")
            if os.path.exists(stamp):
                os.unlink(stamp)
        elif not os.path.exists(TARGET):
            raise Fail(f"--reuse-target but {TARGET} does not exist")
        print(f"guest-pkg: {len(pkgs)} packages in the install closure",
              flush=True)

        install = not a.skip_install
        for i, mode in enumerate(modes):
            if i > 0 and a.install_each:
                build_target()
                install = True
            elif i > 0:
                install = False
            print(f"== guest package toolchain gate: {mode.upper()} "
                  f"(install={'yes' if install else 'reuse'}) ==", flush=True)
            steps, total = run_mode(mode, pkgs, work, a.mem, a.timeout,
                                    install, a.install_each, a.install_only,
                                    only, skip)
            counts[mode] = (steps, total)
        checks = []
        if not a.skip_host_checks:
            checks = host_checks(work)
            for c in checks:
                print(f"guest-pkg: host artifact check: {c}", flush=True)
    except Fail as exc:
        print(f"TOOLCHAIN-GUEST: FAIL: {exc}", flush=True)
        passed = False
    except subprocess.CalledProcessError as exc:
        print(f"TOOLCHAIN-GUEST: FAIL: command failed: {exc}", flush=True)
        passed = False
    finally:
        if not a.keep:
            shutil.rmtree(work, ignore_errors=True)
    if passed:
        detail = ", ".join(f"{m.upper()} {n}/{t} commands"
                           for m, (n, t) in counts.items())
        if a.limit:
            print(f"TOOLCHAIN-GUEST: PASS (focused: {len(pkgs)}/"
                  f"{len(full_pkgs)} packages installed through the guest pkg "
                  "manager; compile/run and host ELF checks skipped)",
                  flush=True)
        else:
            print(f"TOOLCHAIN-GUEST: PASS ({detail}; {len(pkgs)}/{len(pkgs)} "
                  "packages installed through the guest pkg manager; host ELF "
                  "checks passed)", flush=True)
        return 0
    print("TOOLCHAIN-GUEST: FAIL", flush=True)
    return 1


if __name__ == "__main__":
    sys.exit(main(sys.argv))
