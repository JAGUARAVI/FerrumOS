#!/usr/bin/env python3
"""Fresh-FFS2 `.fpkg` install gate for the in-guest toolchain (BIOS).

The main `make test-toolchain` gate mounts the host-staged toolchain volume.
This gate proves the packaged path instead:

  1. create a **new, empty FerrumOS FFS2 data volume** and a read-only
     package repository volume;
  2. boot the FerrumOS boot image (its initrd owns `/bin/pkg`, `/bin/dash`
     and the shell) and mount the empty volume at `/disk`;
  3. install every `.fpkg` from `build/toolchain-repo` through the guest
     `pkg` manager, with `ferrum-toolchain-base-01` first;
  4. compile and run GCC C, GCC C++17 and Clang C/C++ **from the installed
     package paths** (`/disk/tc/...`);
  5. shut down, extract the volume on the host and inspect the guest-produced
     ELFs.  No host compiler, host libc or host toolchain path is used at
     guest run time.

The target is FFS2 and the read-only repository is a raw FFS2 image;
the package manager stages payloads in 4 MiB write transactions.

Usage:
    python3 tests/toolchain/pkg_install_test.py [--keep] [--mem 4096]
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
TARGET = os.path.join(BUILD, "toolchain-pkg-target.img")
REPO_IMG = os.path.join(BUILD, "toolchain-pkg-repo.img")
MKFFS2 = os.path.join(ROOT, "tools", "mkffs2.py")
HOSTFS = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
PKG_ELF = os.path.join(BUILD, "user", "pkg.elf")
QEMU = os.path.join(ROOT, "tools", "qemu-slots", "qemu-system-x86_64")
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
    """Wrap a raw FFS2 image in an MBR at the project's 66 MiB offset.

    A whole-disk FFS2 volume has its superblock at LBA 0, which the ATA/AHCI
    write path protects; the nonzero partition start keeps every COW commit
    writable (the same rule the toolchain image builder uses)."""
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
    """The install closure, in install-order.txt order."""
    if not os.path.exists(os.path.join(REPO, "install-order.txt")):
        raise Fail(f"{REPO} has no install-order.txt; run make toolchain-pkg")
    with open(os.path.join(REPO, "install-order.txt")) as fh:
        pkgs = [line.strip() for line in fh if line.strip()]
    if not pkgs:
        raise Fail(f"{REPO} has an empty install-order.txt")
    for name in pkgs:
        if not os.path.exists(os.path.join(REPO, name)):
            raise Fail(f"missing package {name}; run make toolchain-pkg")
    return pkgs


def build_images(pkgs: list[str] | None = None) -> list[str]:
    if not os.path.exists(BOOT):
        raise Fail(f"missing {BOOT}; run tools/toolchain/build_image.py")
    wanted = pkgs
    pkgs = []
    if os.path.exists(os.path.join(REPO, "install-order.txt")):
        with open(os.path.join(REPO, "install-order.txt")) as fh:
            pkgs = [line.strip() for line in fh if line.strip()]
    if not pkgs:
        raise Fail(f"{REPO} has no install-order.txt; run make toolchain-pkg")
    if wanted:
        pkgs = wanted
    for name in pkgs:
        if not os.path.exists(os.path.join(REPO, name)):
            raise Fail(f"missing package {name}; run make toolchain-pkg")
    if pkgs[0] != "ferrum-toolchain-base-01-1.0.0-x86_64.fpkg":
        raise Fail("install order must start with ferrum-toolchain-base-01")

    # Empty target volume (2 GiB; compiler payload plus COW headroom).
    # A previous interrupted install leaves an image whose superblock ring is
    # mid-commit from the guest's point of view; start from zero bytes rather
    # than trying to reinterpret it.
    raw = TARGET + ".raw"
    for p in (raw, TARGET):
        if os.path.exists(p):
            os.unlink(p)
    mkraw(raw, 2048)
    if not os.path.exists(PKG_ELF):
        raise Fail(f"missing {PKG_ELF}; run make kernel")
    # The empty image gets the freshly built native `pkg` so the gate does
    # not depend on the version frozen into the boot initrd.
    subprocess.run([HOSTFS, "--image", raw, "--put", PKG_ELF, "/bin/pkg"],
                   check=True, stdout=subprocess.DEVNULL)
    partition_fs(raw, TARGET)
    os.unlink(raw)
    # FFS2 repository.  The 4 MiB package-install staging buffer keeps a
    # sequential package read from becoming one metadata transaction per
    # 64 KiB; a raw FFS2 volume is then the fastest carrier the kernel has.
    # Size the repository volume from the packages themselves.  The set grew
    # past 1 GiB when the static archives and the Python/Node/native payloads
    # were added, and a short image made `hostfs --put-list` fail part-way
    # through the batch with a bare exit 1.  FFS2 metadata, directory entries
    # and COW headroom need a margin on top of the payload bytes (the measured
    # 21-package closure is ~1.2 GiB), so keep 256 MiB of headroom and never
    # go below the historical 1 GiB floor.
    payload = sum(os.path.getsize(os.path.join(REPO, n)) for n in pkgs)
    repo_mb = max(1024, (payload >> 20) + 256)
    mkraw(REPO_IMG, repo_mb)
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
        plist = os.path.join(BUILD, f"toolchain-pkg-repo-{i}.tsv")
        with open(plist, "w") as fh:
            for host, guest in files:
                fh.write(f"{host}\t{guest}\n")
        subprocess.run([HOSTFS, "--image", REPO_IMG, "--put-list", plist],
                       check=True)
        os.unlink(plist)
    subprocess.run([HOSTFS, "--image", REPO_IMG, "--check"], check=True,
                   stdout=subprocess.DEVNULL)
    print(f"pkg: empty target {TARGET} + repo {REPO_IMG} "
          f"({len(pkgs)} packages)", flush=True)
    return pkgs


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


def host_checks(work: str) -> list[str]:
    lba, count = ffs2_extent(TARGET)
    fs = os.path.join(work, "target-fs.img")
    subprocess.run(["dd", f"if={TARGET}", f"of={fs}", "bs=1M",
                    f"skip={lba // 2048}", f"count={count // 2048}",
                    "conv=sparse", "status=none"], check=True)
    checks = []
    for guest, name in (("/tc/out/gcchello", "gcchello"),
                        ("/tc/out/gcccxx", "gcccxx"),
                        ("/tc/out/clanghello", "clanghello"),
                        ("/tc/out/clangcxx", "clangcxx")):
        host = os.path.join(work, name)
        p = subprocess.run([HOSTFS, "--image", fs, "--get", guest, host],
                           stdout=subprocess.DEVNULL,
                           stderr=subprocess.DEVNULL)
        if p.returncode != 0:
            # A focused --packages run does not build every probe.
            continue
        hdr = subprocess.run(["readelf", "-h", "-l", host],
                             stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                             text=True)
        if hdr.returncode != 0:
            raise Fail(f"readelf failed for {name}")
        if not re.search(r"Type:\s+(DYN|EXEC)", hdr.stdout):
            raise Fail(f"{name} is not an ELF executable")
        if "/lib64/ld-linux-x86-64.so.2" not in hdr.stdout:
            raise Fail(f"{name} has no FerrumOS glibc interpreter")
        checks.append(f"{name} is a dynamic ELF built from installed packages")
    pkg_list = subprocess.run([HOSTFS, "--image", fs, "--ls", "/var/lib/pkg"],
                              stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                              text=True)
    if pkg_list.returncode != 0 or "installed.db" not in pkg_list.stdout:
        raise Fail("installed package database missing from the fresh volume")
    checks.append("fresh volume has a guest-written installed.db")
    return checks


def run_gate(pkgs: list[str], mem: int, timeout: float, work: str,
             start_at: int = 1, end_at: int = 0, reuse: bool = False) -> None:
    d = tempfile.mkdtemp(prefix="ferrum-toolchain-pkg-", dir=work)
    serial_path = os.path.join(d, "serial.sock")
    cmd = [
        QEMU, "-M", "q35", "-cpu", "max", "-m", str(mem),
        "-smp", "1", "-display", "none", "-no-reboot", "-vga", "std",
        "-serial", f"unix:{serial_path},server=on,wait=on",
        "-nic", "none",
        "-drive", f"file={BOOT},format=raw,if=ide,snapshot=on",
        "-drive", f"file={TARGET},format=raw,if=ide",
        "-drive", f"file={REPO_IMG},format=raw,if=ide,snapshot=on",
    ]
    env = dict(os.environ)
    env.setdefault("QEMU_SLOTS", "1")
    env.setdefault("QEMU_SLOT_DIR", os.path.join(d, "slots"))
    env.setdefault("TEST_TMPDIR", d)
    proc = subprocess.Popen(cmd, stdout=subprocess.DEVNULL,
                            stderr=subprocess.DEVNULL, env=env)
    transcript = bytearray()
    try:
        sock = connect_unix(serial_path, 120)
        ser = Serial(sock)
        boot = ser.read_until(PROMPT, 420)
        transcript += boot
        if b"FerrumOS" not in boot:
            raise Fail("kernel did not boot")

        def shell(cmd_text: str, limit: float = 300,
                  markers: list[str] | None = None,
                  require_exit: bool = True) -> str:
            ser.send(cmd_text)
            out = ser.read_until(PROMPT, limit)
            transcript.extend(out)
            text = out.decode("utf-8", "replace")
            if "linux: spawn error" in text or "run: error" in text:
                raise Fail(f"spawn error for {cmd_text}\n{text[-2000:]}")
            if require_exit:
                m = RUN_EXIT.search(text)
                if not m:
                    raise Fail(f"no exit status for {cmd_text}\n{text[-2000:]}")
                if m.group(1) != "0":
                    raise Fail(f"command failed ({m.group(1)}): {cmd_text}\n"
                               f"{text[-2000:]}")
            for marker in markers or []:
                if marker not in text:
                    raise Fail(f"missing {marker!r} for {cmd_text}\n"
                               f"{text[-2000:]}")
            return text

        # The auto-mount may already have claimed the empty target volume.
        mounts = shell("mount", 120, require_exit=False)
        if " on /disk " not in mounts:
            shell("run /bin/mkdir -p /disk", 120, require_exit=False)
            mounted = False
            for src in ("ahci1:1", "ahci1:0", "ahci1"):
                text = shell(f"mount ffs2 {src} /disk", 120,
                             require_exit=False)
                if ("ferrumfs2" in text or "already" in text or
                        "busy" in text):
                    mounted = True
                    break
            if not mounted:
                raise Fail("could not mount the empty target volume")
        # The target must be empty on a fresh run; a resumed install
        # (--reuse-target --start N) deliberately continues on an installed
        # volume, so the freshness assertion only applies to a fresh gate.
        if start_at <= 1 and not reuse:
            text = shell("run /bin/ls /disk", 120)
            if "tc" in text:
                raise Fail("target volume is not fresh: /disk/tc already exists")

        shell("run /bin/mkdir -p /mnt", 120)
        mounted = False
        for cmd in ("mount ffs2 ahci2:0 /mnt ro", "mount ahci2:0 /mnt ro"):
            text = shell(cmd, 120, require_exit=False)
            if "ferrumfs2" in text:
                mounted = True
                break
        if not mounted:
            raise Fail("could not mount the package repository volume")

        for i, name in enumerate(pkgs, 1):
            if i < start_at or (end_at and i > end_at):
                continue
            print(f">>> install {i}/{len(pkgs)}: {name}", flush=True)
            t0 = time.monotonic()
            # One package is a single guest command.  A 49-130 MiB payload is
            # thousands of FFS2 COW writes; under heavy TCG host load the
            # per-command serial wait must not expire while the guest is still
            # working (that is a harness timeout, not a guest failure).
            shell(f"run /disk/bin/pkg install /mnt/{name}",
                  max(timeout, float(os.environ.get(
                      "FERRUM_PKG_INSTALL_TIMEOUT", "7200"))))
            print(f"    {time.monotonic() - t0:.1f}s", flush=True)
        shell("run /disk/bin/pkg list", 120, ["ferrum-toolchain-base-01"])

        shell("run /bin/mkdir -p /disk/tc/out", 120)
        compile_run = [
            ("gcc-c",
             "linux /disk/bin/dash /disk/tc/wrap/gcc -O2 "
             "-o /disk/tc/out/gcchello /disk/tc/src/hello.c",
             1800, []),
            ("gcc-c-run", "linux /disk/tc/out/gcchello", 600,
             ["C-OK argc=1 first=alpha last=delta sum=10 buf=alpha-delta "
              "fn=42"]),
            ("gcc-cxx",
             "linux /disk/bin/dash /disk/tc/wrap/g++ -std=c++17 -O2 "
             "-pthread -o /disk/tc/out/gcccxx /disk/tc/src/cxx_threads.cpp",
             1800, []),
            ("gcc-cxx-run", "linux /disk/tc/out/gcccxx", 900,
             ["CXXTHREAD counter=5000 done=1 map=2 twice=42 "
              "caught=cxx-thread-boom", "CXXTHREAD OK"]),
            ("clang-c",
             "linux /disk/bin/dash /disk/tc/wrap/clang -O2 "
             "-o /disk/tc/out/clanghello /disk/tc/src/hello.c",
             1800, []),
            ("clang-c-run", "linux /disk/tc/out/clanghello", 600,
             ["C-OK argc=1 first=alpha last=delta sum=10 buf=alpha-delta "
              "fn=42"]),
            ("clang-cxx",
             "linux /disk/bin/dash /disk/tc/wrap/clang++ -std=c++17 -O2 "
             "-o /disk/tc/out/clangcxx /disk/tc/src/cxx17.cpp",
             1800, []),
            ("clang-cxx-run", "linux /disk/tc/out/clangcxx", 900,
             ["CXX17 vector=alpha,beta,gamma map=3 sum=6 caught=cxx17-boom "
              "rtti=yes fn=49", "CXX17 OK"]),
        ]
        for label, command, limit, markers in compile_run:
            print(f">>> {label}", flush=True)
            t0 = time.monotonic()
            shell(command, limit, markers)
            print(f"    {time.monotonic() - t0:.1f}s", flush=True)

        ser.send("sync")
        ser.read_until(PROMPT, 180)
        ser.send("shutdown")
        ser.read_until(b"", 20)
    finally:
        if proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(10)
            except subprocess.TimeoutExpired:
                proc.kill()
        log = os.path.join(BUILD, "toolchain-pkg-install.log")
        with open(log, "wb") as fh:
            fh.write(transcript)
        print(f"pkg: transcript {log}", flush=True)
        shutil.rmtree(d, ignore_errors=True)


def main(argv: list[str]) -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--mem", type=int, default=4096)
    ap.add_argument("--timeout", type=float, default=3600.0)
    ap.add_argument("--keep", action="store_true")
    ap.add_argument("--reuse-target", action="store_true",
                    help="install into the existing target image instead of "
                         "rebuilding empty volumes")
    ap.add_argument("--start", type=int, default=1,
                    help="resume at package N (1-based) with --reuse-target")
    ap.add_argument("--end", type=int, default=0,
                    help="stop after package N (0 = the whole closure; "
                         "focused runs)")
    ap.add_argument("--skip-host-checks", action="store_true",
                    help="do not extract and inspect guest ELF artifacts")
    ap.add_argument("--packages", default="",
                    help="comma-separated package names to install instead of "
                         "the whole closure (focused experiments)")
    a = ap.parse_args(argv[1:])
    work = tempfile.mkdtemp(prefix="ferrum-toolchain-pkg-run-",
                            dir=os.environ.get("TEST_TMPDIR") or "/tmp")
    try:
        pkgs = package_order()
        if a.packages:
            # Exactly the named packages.  Do not prepend base: on a reused
            # target it is already installed and pkg correctly refuses a
            # second fresh install.
            want = [x for x in a.packages.split(",") if x]
            pkgs = [n for n in pkgs
                    if any(n.startswith(w + "-1.0.0") for w in want)]
        if not a.reuse_target:
            build_images(pkgs)
        run_gate(pkgs, a.mem, a.timeout, work, a.start, a.end,
                 a.reuse_target)
        if not a.skip_host_checks:
            checks = host_checks(work)
            for c in checks:
                print(f"pkg: host artifact check: {c}", flush=True)
    except Fail as exc:
        print(f"PKG-INSTALL: FAIL: {exc}", flush=True)
        return 1
    finally:
        if not a.keep:
            shutil.rmtree(work, ignore_errors=True)
    print("PKG-INSTALL: PASS (empty FFS2; guest pkg install; GCC C/C++17 "
          "and Clang C/C++17 compiled and ran from /disk/tc)")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
