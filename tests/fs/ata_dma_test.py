#!/usr/bin/env python3
"""ATA bus-master DMA A/B test: identical FFS2 workload through PIO and DMA.

The normal kernel uses ATA bus-master DMA for the legacy IDE disk and falls
back to the validated PIO path on any DMA error.  This test boots the same
filesystem image and the same static Linux-ABI probe twice:

  * a default kernel, whose boot log must say DMA is enabled;
  * a kernel rebuilt with ``FERRUM_ATA_FORCE_PIO=1``, whose boot log must say
    the DMA path is disabled at build time.

Each boot reads a host-generated 64 MiB deterministic file (cold page cache)
and then overwrites it with a different deterministic seed.  The probe checks
every byte of the read against the pattern, prints FNV-1a and wall-clock
timings, and the host independently checks every resulting image with
``fsck.ffs2`` and ``ffs2-read``.  A clean pass therefore proves:

  * DMA and PIO return byte-identical data (per-byte guest check + host sha256);
  * DMA reads/writes really happened (first-transfer boot markers);
  * the measured PIO-vs-DMA ratio, printed with every sample.

This is QEMU/TCG evidence on the i440fx PIIX3 IDE model.  It is not physical
hardware, AHCI, MSI, NCQ or UDMA-mode-negotiation evidence.

``--lba48`` additionally moves the same filesystem above the LBA28 limit on a
sparse 128 GiB disk, and ``--fallback`` builds a third kernel with
``FERRUM_ATA_DMA_FAIL_ONCE=1`` to exercise abort/reset/PIO recovery.  Both are
opt-in; the committed measured session ran only the core DMA-vs-PIO A/B.

Usage (from the repository root):
    PATH=$PWD/tools/qemu-slots:$PATH QEMU_SLOTS=1 \
    QEMU_SLOT_DIR=/tmp/ferrum-qemu-slots-atadma \
        python3 tests/fs/ata_dma_test.py

The PIO kernel is built once into ``build/ata-dma-pio-target`` and cached.
Pass ``--pio-kernel PATH`` to reuse a previously built one.
"""

from __future__ import annotations

import argparse
import hashlib
import os
import re
import shutil
import socket
import struct
import subprocess
import sys
import tempfile
import time

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
BUILD = os.path.join(ROOT, "build")
BOOT = os.path.join(BUILD, "ferrum-bios.img")
KERNEL = os.path.join(BUILD, "kernel.bin")
STAGE1 = os.path.join(BUILD, "stage1.bin")
STAGE2 = os.path.join(BUILD, "stage2.bin")
ESP = os.path.join(BUILD, "efi-fat.img")
LOG = os.path.join(BUILD, "fs-ata-dma.log")
ATA_RS = os.path.join(ROOT, "kernel", "src", "ata.rs")
PIO_TARGET = os.path.join(BUILD, "ata-dma-pio-target")
PIO_KERNEL = os.path.join(BUILD, "ata-dma-kernel-pio.bin")
FALLBACK_KERNEL = os.path.join(BUILD, "ata-dma-kernel-fallback.bin")

FFS2_WRITE = os.path.join(ROOT, "ffs2", "target", "release", "ffs2-write")
FFS2_READ = os.path.join(ROOT, "ffs2", "target", "release", "ffs2-read")
FSCK = os.path.join(ROOT, "ffs2", "target", "release", "ffs2-fsck")
MKFFS2 = os.path.join(ROOT, "tools", "mkffs2.py")

PROMPT = rb"ferrum:[^\r\n]*# "
ANSI = re.compile(rb"\x1b\[[0-?]*[ -/]*[@-~]")
PANIC = re.compile(rb"PANIC|EXCEPTION|triple fault", re.I)
MISMATCH = re.compile(rb"ATADMA MISMATCH")

READ_SEED = 90
WRITE_SEED = 91
CHUNK = 1024 * 1024
# 128 GiB in 512-byte sectors: the first partition sector is above the LBA28
# limit, so every FFS2 access after the MBR parse needs an LBA48 task file.
HIGH_LBA = 0x1000_0000
LOG_LINES: list[str] = []


def strip(data: bytes) -> str:
    return ANSI.sub(b"", data).decode("utf-8", "replace").replace("\r", "")


def run(cmd, **kw):
    return subprocess.run(cmd, capture_output=True, text=True, check=False, **kw)


def log(msg: str) -> None:
    print(msg, flush=True)
    LOG_LINES.append(msg)


def pattern_sha256(size: int, seed: int) -> str:
    """SHA-256 of byte[i] = (i*31 + seed) & 0xff (256-byte period)."""
    period = bytes(((i * 31 + seed) & 0xFF) for i in range(256))
    chunk = period * (CHUNK // 256)
    h = hashlib.sha256()
    left = size
    while left:
        n = min(len(chunk), left)
        h.update(chunk[:n])
        left -= n
    return h.hexdigest()


def fs_partition(image: str) -> tuple[int, int]:
    with open(image, "rb") as f:
        mbr = f.read(512)
    if len(mbr) != 512 or mbr[510:512] != b"\x55\xaa":
        raise RuntimeError(f"{image}: bad MBR")
    for i in range(4):
        off = 446 + 16 * i
        if mbr[off + 4] == 0x99:
            lba, sectors = struct.unpack_from("<II", mbr, off + 8)
            return lba, sectors
    raise RuntimeError(f"{image}: no type-0x99 data partition")


def extract_fs(image: str, out: str) -> None:
    lba, sectors = fs_partition(image)
    total = sectors * 512
    with open(image, "rb") as fin, open(out, "wb") as fout:
        fin.seek(lba * 512)
        remaining = total
        while remaining:
            chunk = fin.read(min(CHUNK, remaining))
            if not chunk:
                raise RuntimeError("short read while extracting FFS2")
            if any(chunk):
                fout.write(chunk)
            else:
                fout.seek(len(chunk), os.SEEK_CUR)
            remaining -= len(chunk)
        fout.truncate(total)


def build_disk(kernel: str, fs_image: str, out: str) -> None:
    for path in (kernel, STAGE1, STAGE2, ESP):
        if not os.path.exists(path):
            raise RuntimeError(f"missing {path}; run `make` first")
    r = run([
        sys.executable, os.path.join(ROOT, "tools", "mkdisk.py"),
        "--stage1", STAGE1, "--stage2", STAGE2, "--kernel", kernel,
        "--efi", ESP, "--fs", fs_image, "--out", out, "--size-mb", "512",
    ])
    if r.returncode != 0:
        raise RuntimeError(f"mkdisk failed:\n{r.stdout}{r.stderr}")
    r = run([
        sys.executable, os.path.join(ROOT, "tests", "net", "fix_layout.py"),
        "--image", out, "--kernel", kernel, "--esp", ESP, "--size-mb", "512",
    ])
    if r.returncode != 0:
        raise RuntimeError(f"fix_layout failed:\n{r.stdout}{r.stderr}")


def copy_sparse(src, dst, offset: int, size: int) -> None:
    """Copy `size` bytes from src to dst at offset, preserving holes."""
    src.seek(0)
    dst.seek(offset)
    left = size
    while left:
        chunk = src.read(min(CHUNK, left))
        if not chunk:
            raise RuntimeError("short read while copying image")
        if any(chunk):
            dst.write(chunk)
        else:
            dst.seek(len(chunk), os.SEEK_CUR)
        left -= len(chunk)


def build_high_lba_disk(kernel: str, fs_image: str, work: str, out: str) -> None:
    """Place the same FFS2 image above LBA28 so the driver must use LBA48."""
    base = os.path.join(work, "lba48-base.img")
    build_disk(kernel, fs_image, base)
    fs_lba, fs_sectors = fs_partition(base)
    if fs_lba >= HIGH_LBA:
        raise RuntimeError("base image data partition is unexpectedly high")
    base_size = os.path.getsize(base)
    total = (HIGH_LBA + fs_sectors) * 512
    with open(base, "rb") as src, open(out, "wb") as dst:
        copy_sparse(src, dst, 0, base_size)
    with open(out, "r+b") as dst:
        dst.truncate(total)
        with open(fs_image, "rb") as src:
            copy_sparse(src, dst, HIGH_LBA * 512, os.path.getsize(fs_image))
        dst.seek(0)
        mbr = bytearray(dst.read(512))
        for i in range(4):
            off = 446 + 16 * i
            if mbr[off + 4] == 0x99:
                # CHS cannot represent 128 GiB; saturate it, keep the LBA
                # fields authoritative (FerrumOS only reads those).
                mbr[off + 1:off + 4] = b"\xfe\xff\xff"
                mbr[off + 5:off + 8] = b"\xfe\xff\xff"
                struct.pack_into("<I", mbr, off + 8, HIGH_LBA)
                struct.pack_into("<I", mbr, off + 12, fs_sectors)
                break
        else:
            raise RuntimeError("base image has no 0x99 partition to move")
        dst.seek(0)
        dst.write(mbr)
        # Keep the original low copy out of the way; the MBR no longer
        # references it, so it is harmless sparse scratch data.
    if fs_partition(out) != (HIGH_LBA, fs_sectors):
        raise RuntimeError("high-LBA MBR patch did not take")
    log(f"build: high-LBA disk {total // (1 << 30)} GiB, FFS2 at LBA {HIGH_LBA} "
        f"({fs_sectors} sectors)")


def build_probe(work: str) -> str:
    gcc = shutil.which("gcc")
    if not gcc:
        raise RuntimeError("gcc not found (needed for the static Linux probe)")
    out = os.path.join(work, "atadma")
    r = run([
        gcc, "-static", "-O2", "-no-pie",
        os.path.join(HERE, "ata_dma.c"), "-o", out,
    ])
    if r.returncode != 0:
        raise RuntimeError(f"gcc failed:\n{r.stdout}{r.stderr}")
    return out


def build_alt_kernel(env_extra: dict[str, str], out_bin: str) -> str:
    """Build the same source with a test-only compile-time knob and save the
    flat binary.  Deps are cached in PIO_TARGET; touching ata.rs forces the
    kernel crate to rebuild when only the env knob changed."""
    env = dict(os.environ)
    env["PATH"] = os.path.expanduser("~/.cargo/bin") + os.pathsep + env.get("PATH", "")
    env.pop("FERRUM_ATA_FORCE_PIO", None)
    env.pop("FERRUM_ATA_DMA_FAIL_ONCE", None)
    env.update(env_extra)
    env["CARGO_TARGET_DIR"] = PIO_TARGET
    try:
        st = os.stat(ATA_RS)
    except OSError:
        st = None
    r = None
    try:
        if st is not None:
            os.utime(ATA_RS, None)
        r = run(["cargo", "build", "--release"],
                cwd=os.path.join(ROOT, "kernel"), env=env)
    finally:
        # Do not leave the shared source newer than build/kernel.bin: the
        # only reason for the touch was to invalidate this alternate target's
        # kernel fingerprint when the compile-time knob changed.
        if st is not None:
            try:
                os.utime(ATA_RS, (st.st_atime, st.st_mtime))
            except OSError:
                pass
    if r is None:
        raise RuntimeError(f"alternate kernel build {env_extra} did not run")
    if r.returncode != 0:
        raise RuntimeError(
            f"alternate kernel build {env_extra} failed:\n"
            f"{r.stdout[-4000:]}{r.stderr[-4000:]}")
    elf = os.path.join(PIO_TARGET, "x86_64-unknown-none", "release", "ferrum-kernel")
    if not os.path.exists(elf):
        raise RuntimeError(f"alternate kernel ELF missing: {elf}")
    r = run(["objcopy", "-O", "binary", elf, out_bin])
    if r.returncode != 0:
        raise RuntimeError(f"objcopy failed:\n{r.stdout}{r.stderr}")
    return out_bin


def build_pio_kernel() -> str:
    """Build a default-source kernel with the DMA path compiled out."""
    return build_alt_kernel({"FERRUM_ATA_FORCE_PIO": "1"}, PIO_KERNEL)


def build_fallback_kernel() -> str:
    """Build a kernel that injects one DMA timeout to exercise the fallback."""
    return build_alt_kernel({"FERRUM_ATA_DMA_FAIL_ONCE": "1"}, FALLBACK_KERNEL)


def make_pristine_fs(work: str, probe: str, file_bytes: int) -> str:
    fs = os.path.join(work, "pristine.img")
    r = run([sys.executable, MKFFS2, "--out", fs, "--size-mb", "192",
             "--label", "ATAAB", "--put", probe, "/bin/atadma"])
    if r.returncode != 0:
        raise RuntimeError(f"mkffs2 failed:\n{r.stdout}{r.stderr}")
    script = f"create /bench.bin 0644\nwrite /bench.bin 0 {file_bytes} {READ_SEED}\n"
    r = run([FFS2_WRITE, "--image", fs, "--quiet"], input=script)
    if r.returncode != 0:
        raise RuntimeError(f"ffs2-write failed:\n{r.stdout}{r.stderr}")
    st = run([FFS2_READ, "--image", fs, "stat", "/bench.bin"])
    if st.returncode != 0 or f"size={file_bytes}" not in st.stdout:
        raise RuntimeError(f"host bench file stat mismatch:\n{st.stdout}{st.stderr}")
    want = pattern_sha256(file_bytes, READ_SEED)
    got = ffs2_sha(fs, "/bench.bin")
    if got != want:
        raise RuntimeError(f"host bench file sha {got} != {want}")
    fsck_clean(fs)
    log(f"host: pristine FFS2 {os.path.getsize(fs) // 1048576} MiB, "
        f"/bench.bin {file_bytes // 1048576} MiB sha256={want}")
    return fs


def ffs2_sha(image: str, path: str) -> str:
    p = subprocess.Popen([FFS2_READ, "--image", image, "cat", path],
                         stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    h = hashlib.sha256()
    assert p.stdout is not None
    while True:
        b = p.stdout.read(CHUNK)
        if not b:
            break
        h.update(b)
    err = p.stderr.read().decode("utf-8", "replace") if p.stderr else ""
    if p.wait() != 0:
        raise RuntimeError(f"ffs2-read cat {path} failed: {err}")
    return h.hexdigest()


def fsck_clean(image: str) -> str:
    r = run([FSCK, "--check", "--image", image])
    text = r.stdout + r.stderr
    if r.returncode != 0 or "clean" not in text:
        raise RuntimeError(f"fsck.ffs2 not clean:\n{text}")
    line = text.strip().splitlines()[-1]
    return line


class Qemu:
    def __init__(self, image: str):
        self.dir = tempfile.mkdtemp(prefix="ferrum-atadma-")
        self.sock = os.path.join(self.dir, "serial.sock")
        qemu = shutil.which("qemu-system-x86_64")
        if not qemu:
            raise RuntimeError("qemu-system-x86_64 not found")
        self.cmd = [
            qemu, "-M", "pc", "-cpu", "max", "-m", "1024",
            "-drive", f"file={image},format=raw,if=ide,index=0",
            "-nic", "none", "-display", "none", "-no-reboot",
            "-serial", f"unix:{self.sock},server=on,wait=on",
        ]
        self.proc = None
        self.ser = None
        self.buf = b""
        self.transcript = b""

    def start(self):
        self.proc = subprocess.Popen(self.cmd, stdout=subprocess.DEVNULL,
                                     stderr=subprocess.DEVNULL)
        deadline = time.time() + 60
        while time.time() < deadline:
            try:
                s = socket.socket(socket.AF_UNIX)
                s.connect(self.sock)
                s.settimeout(0.05)
                self.ser = s
                return
            except OSError:
                if self.proc.poll() is not None:
                    break
                time.sleep(0.05)
        raise RuntimeError("cannot connect to the QEMU serial socket")

    def _pump(self):
        try:
            data = self.ser.recv(1024 * 1024)
            if data:
                self.buf += data
                self.transcript += data
        except socket.timeout:
            pass

    def read_until(self, pattern: bytes, timeout: float) -> bytes:
        end = time.time() + timeout
        while time.time() < end:
            m = re.search(pattern, self.buf)
            if m:
                out = self.buf[: m.end()]
                self.buf = self.buf[m.end():]
                return out
            self._pump()
        return b""

    def send(self, text: str, timeout: float = 600) -> str:
        self.ser.sendall(text.encode() + b"\n")
        return strip(self.read_until(PROMPT, timeout))

    def shutdown(self):
        try:
            self.ser.sendall(b"shutdown\n")
        except OSError:
            pass
        if self.proc:
            try:
                self.proc.wait(30)
            except subprocess.TimeoutExpired:
                self.proc.kill()
                self.proc.wait(10)

    def stop(self):
        try:
            if self.proc and self.proc.poll() is None:
                self.proc.kill()
                self.proc.wait(10)
        finally:
            if self.ser:
                self.ser.close()
            shutil.rmtree(self.dir, ignore_errors=True)


def parse_read(out: str) -> list[dict]:
    rows = []
    for m in re.finditer(
            r"ATADMA READ pass=(\d+) bytes=(\d+) ns=(\d+) mib_s=([0-9.]+) "
            r"fnv=([0-9a-f]{16})", out):
        rows.append({
            "pass": int(m.group(1)),
            "bytes": int(m.group(2)),
            "ns": int(m.group(3)),
            "mib_s": float(m.group(4)),
            "fnv": m.group(5),
        })
    return rows


def parse_write(out: str) -> dict | None:
    m = re.search(
        r"ATADMA WRITE bytes=(\d+) ns=(\d+) mib_s=([0-9.]+) fnv=([0-9a-f]{16})",
        out)
    if not m:
        return None
    return {
        "bytes": int(m.group(1)),
        "ns": int(m.group(2)),
        "mib_s": float(m.group(3)),
        "fnv": m.group(4),
    }


def run_lba48(kernel: str, pristine: str, work: str, file_bytes: int) -> dict:
    """Boot the same FFS2 image at 128 GiB and prove LBA48 DMA read/write."""
    disk = os.path.join(work, "lba48.img")
    build_high_lba_disk(kernel, pristine, work, disk)
    q = Qemu(disk)
    try:
        q.start()
        boot = strip(q.read_until(PROMPT, 360))
        if not boot:
            raise RuntimeError("lba48: no boot prompt")
        if "disk: FerrumFS2 mounted at /disk" not in boot:
            raise RuntimeError(f"lba48: /disk not mounted:\n{boot[-1200:]}")
        if PANIC.search(q.transcript):
            raise RuntimeError("lba48: panic in boot transcript")

        read_out = q.send(
            f"linux /disk/bin/atadma read /disk/bench.bin {READ_SEED} 1",
            timeout=900)
        if MISMATCH.search(read_out.encode("utf-8", "replace")):
            raise RuntimeError(f"lba48: data mismatch:\n{read_out[-800:]}")
        if "exited (0)" not in read_out:
            raise RuntimeError(f"lba48: read probe failed:\n{read_out[-800:]}")
        reads = parse_read(read_out)
        if not reads:
            raise RuntimeError(f"lba48: no read marker:\n{read_out[-800:]}")
        if "first LBA48 DMA read ok" not in boot + read_out:
            raise RuntimeError(
                "lba48: no LBA48 DMA read marker; the high partition may have "
                f"used PIO or a 28-bit path:\n{(boot + read_out)[-1200:]}")

        write_out = q.send(
            f"linux /disk/bin/atadma write /disk/bench.bin {file_bytes} {WRITE_SEED}",
            timeout=1800)
        if "exited (0)" not in write_out:
            raise RuntimeError(f"lba48: write probe failed:\n{write_out[-800:]}")
        write = parse_write(write_out)
        if write is None:
            raise RuntimeError(f"lba48: no write marker:\n{write_out[-800:]}")
        if "first LBA48 DMA write ok" not in write_out:
            raise RuntimeError(
                f"lba48: no LBA48 DMA write marker:\n{write_out[-800:]}")
        q.send("sync", 180)
        text = strip(q.transcript)
        for bad in ("dma read lba=", "dma write lba=", "dma flush lba=",
                    "DMA failed"):
            if bad in text:
                raise RuntimeError(
                    f"lba48: DMA fallback/error marker {bad!r} in transcript")
        q.shutdown()
    finally:
        q.stop()

    raw = os.path.join(work, "lba48-fs.img")
    extract_fs(disk, raw)
    fsck = fsck_clean(raw)
    want = pattern_sha256(file_bytes, WRITE_SEED)
    got = ffs2_sha(raw, "/bench.bin")
    if got != want:
        raise RuntimeError(f"lba48: post-write sha {got} != {want}")
    log(f"lba48: read {reads[0]['ns']} ns ({reads[0]['mib_s']:.2f} MiB/s) "
        f"fnv={reads[0]['fnv']}; write {write['ns']} ns "
        f"({write['mib_s']:.2f} MiB/s) fnv={write['fnv']}; sha={got[:16]}...; {fsck}")
    return {"read_fnv": reads[0]["fnv"], "sha": got, "fsck": fsck}


def run_fallback(kernel: str, pristine: str, work: str, file_bytes: int) -> dict:
    """Boot a kernel that injects one DMA timeout; prove reset+PIO fallback."""
    disk = os.path.join(work, "fallback.img")
    build_disk(kernel, pristine, disk)
    q = Qemu(disk)
    try:
        q.start()
        boot = strip(q.read_until(PROMPT, 300))
        if not boot:
            raise RuntimeError("fallback: no boot prompt")
        if "disk: FerrumFS2 mounted at /disk" not in boot:
            raise RuntimeError(f"fallback: /disk not mounted:\n{boot[-1200:]}")
        if PANIC.search(q.transcript):
            raise RuntimeError("fallback: panic in boot transcript")
        if "bus-master DMA enabled" not in boot:
            raise RuntimeError("fallback: DMA was not enabled")
        if "dma read lba=0" not in boot or "error=Timeout" not in boot:
            raise RuntimeError(
                f"fallback: injected DMA timeout marker missing:\n{boot[-1200:]}")
        if "first DMA read ok" not in boot:
            raise RuntimeError(
                "fallback: no successful DMA read after the injected failure")
        if "DMA failed 3 times" in boot:
            raise RuntimeError("fallback: one injection disabled DMA entirely")

        read_out = q.send(
            f"linux /disk/bin/atadma read /disk/bench.bin {READ_SEED} 1",
            timeout=900)
        if MISMATCH.search(read_out.encode("utf-8", "replace")):
            raise RuntimeError(f"fallback: data mismatch:\n{read_out[-800:]}")
        if "exited (0)" not in read_out:
            raise RuntimeError(f"fallback: probe failed:\n{read_out[-800:]}")
        reads = parse_read(read_out)
        if not reads:
            raise RuntimeError(f"fallback: no read marker:\n{read_out[-800:]}")
        q.send("sync", 120)
        q.shutdown()
    finally:
        q.stop()

    raw = os.path.join(work, "fallback-fs.img")
    extract_fs(disk, raw)
    fsck = fsck_clean(raw)
    want = pattern_sha256(file_bytes, READ_SEED)
    got = ffs2_sha(raw, "/bench.bin")
    if got != want:
        raise RuntimeError(f"fallback: read-only boot changed data {got} != {want}")
    log(f"fallback: injected timeout -> PIO read -> DMA resumed; "
        f"read {reads[0]['ns']} ns fnv={reads[0]['fnv']}; sha={got[:16]}...; {fsck}")
    return {"read_fnv": reads[0]["fnv"], "sha": got, "fsck": fsck}


def median(values: list[int]) -> int:
    s = sorted(values)
    n = len(s)
    if n == 0:
        raise ValueError("empty median")
    return s[n // 2] if n % 2 else (s[n // 2 - 1] + s[n // 2]) // 2


def run_mode(mode: str, kernel: str, pristine: str, work: str, rnd: int,
             file_bytes: int) -> dict:
    disk = os.path.join(work, f"{mode}-{rnd}.img")
    build_disk(kernel, pristine, disk)
    q = Qemu(disk)
    try:
        q.start()
        boot = strip(q.read_until(PROMPT, 300))
        if not boot:
            raise RuntimeError(f"{mode} {rnd}: no boot prompt")
        if "disk: FerrumFS2 mounted at /disk" not in boot:
            raise RuntimeError(f"{mode} {rnd}: /disk not mounted:\n{boot[-1200:]}")
        if PANIC.search(q.transcript):
            raise RuntimeError(f"{mode} {rnd}: panic in boot transcript")
        if mode == "dma":
            if "DMA enabled" not in boot:
                raise RuntimeError(f"{mode} {rnd}: DMA was not enabled at boot")
            if "first DMA read" not in boot:
                raise RuntimeError(f"{mode} {rnd}: no first DMA read marker")
        else:
            if "DMA disabled" not in boot and "PIO only" not in boot:
                raise RuntimeError(f"{mode} {rnd}: PIO-only kernel did not say so")

        read_out = q.send(
            f"linux /disk/bin/atadma read /disk/bench.bin {READ_SEED} 2",
            timeout=900)
        if MISMATCH.search(read_out.encode("utf-8", "replace")):
            raise RuntimeError(f"{mode} {rnd}: data mismatch:\n{read_out[-800:]}")
        if f"linux: pid" not in read_out or "exited (0)" not in read_out:
            raise RuntimeError(f"{mode} {rnd}: probe did not exit 0:\n{read_out[-800:]}")
        reads = parse_read(read_out)
        if not reads or reads[0]["pass"] != 1:
            raise RuntimeError(f"{mode} {rnd}: no pass-1 read marker:\n{read_out[-800:]}")
        if reads[0]["bytes"] != file_bytes:
            raise RuntimeError(f"{mode} {rnd}: read {reads[0]['bytes']} bytes")

        write_out = q.send(
            f"linux /disk/bin/atadma write /disk/bench.bin {file_bytes} {WRITE_SEED}",
            timeout=1800)
        if f"linux: pid" not in write_out or "exited (0)" not in write_out:
            raise RuntimeError(f"{mode} {rnd}: write probe did not exit 0:\n{write_out[-800:]}")
        write = parse_write(write_out)
        if write is None or write["bytes"] != file_bytes:
            raise RuntimeError(f"{mode} {rnd}: no write marker:\n{write_out[-800:]}")
        if mode == "dma" and "first DMA write ok" not in write_out:
            raise RuntimeError(f"{mode} {rnd}: no first DMA write marker")

        q.send("sync", 180)
        text = strip(q.transcript)
        for bad in ("dma read lba=", "dma write lba=", "dma flush lba=",
                    "DMA failed"):
            if bad in text:
                raise RuntimeError(
                    f"{mode} {rnd}: DMA fallback/error marker {bad!r} in transcript")
        q.shutdown()
    finally:
        q.stop()

    raw = os.path.join(work, f"{mode}-{rnd}-fs.img")
    extract_fs(disk, raw)
    fsck = fsck_clean(raw)
    want = pattern_sha256(file_bytes, WRITE_SEED)
    got = ffs2_sha(raw, "/bench.bin")
    if got != want:
        raise RuntimeError(f"{mode} {rnd}: post-write sha {got} != {want}")
    st = run([FFS2_READ, "--image", raw, "stat", "/bench.bin"])
    if st.returncode != 0 or f"size={file_bytes}" not in st.stdout:
        raise RuntimeError(f"{mode} {rnd}: post-write stat mismatch:\n{st.stdout}")

    result = {
        "mode": mode,
        "round": rnd,
        "read_ns": reads[0]["ns"],
        "read_mib_s": reads[0]["mib_s"],
        "read_fnv": reads[0]["fnv"],
        "read2_ns": reads[1]["ns"] if len(reads) > 1 else None,
        "write_ns": write["ns"],
        "write_mib_s": write["mib_s"],
        "write_fnv": write["fnv"],
        "sha": got,
        "fsck": fsck,
    }
    log(f"{mode} r{rnd}: read {result['read_ns']} ns ({result['read_mib_s']:.2f} MiB/s) "
        f"fnv={result['read_fnv']}; write {result['write_ns']} ns "
        f"({result['write_mib_s']:.2f} MiB/s) fnv={result['write_fnv']}; "
        f"sha={got[:16]}...; {fsck}")
    return result


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--rounds", type=int, default=2)
    ap.add_argument("--file-mb", type=int, default=64)
    ap.add_argument("--pio-kernel", default=None,
                    help="reuse an already built FERRUM_ATA_FORCE_PIO kernel")
    ap.add_argument("--fallback-kernel", default=None,
                    help="reuse an already built FERRUM_ATA_DMA_FAIL_ONCE kernel")
    ap.add_argument("--lba48", action="store_true",
                    help="also run the 128 GiB high-LBA partition phase "
                         "(not part of the core measured A/B)")
    ap.add_argument("--fallback", action="store_true",
                    help="also build/boot the injected-timeout PIO-fallback "
                         "variant (extra kernel build)")
    ap.add_argument("--keep", action="store_true")
    a = ap.parse_args()
    file_bytes = a.file_mb * 1024 * 1024

    for path in (BOOT, KERNEL, STAGE1, STAGE2, ESP, FFS2_WRITE, FFS2_READ, FSCK):
        if not os.path.exists(path):
            print(f"missing {path}; run `make` and `make ffs2-tools`")
            return 2

    work = tempfile.mkdtemp(prefix="ferrum-atadma-work-")
    failures: list[str] = []
    results: list[dict] = []
    try:
        probe = build_probe(work)
        pristine = make_pristine_fs(work, probe, file_bytes)
        if a.pio_kernel:
            pio_kernel = a.pio_kernel
            if not os.path.exists(pio_kernel):
                raise RuntimeError(f"--pio-kernel {pio_kernel} does not exist")
        else:
            log("build: PIO-only kernel (FERRUM_ATA_FORCE_PIO=1) ...")
            pio_kernel = build_pio_kernel()
        if a.fallback or a.fallback_kernel:
            if a.fallback_kernel:
                fallback_kernel = a.fallback_kernel
                if not os.path.exists(fallback_kernel):
                    raise RuntimeError(
                        f"--fallback-kernel {fallback_kernel} does not exist")
            else:
                log("build: fallback kernel (FERRUM_ATA_DMA_FAIL_ONCE=1) ...")
                fallback_kernel = build_fallback_kernel()
        else:
            fallback_kernel = None
        log(f"build: DMA kernel {KERNEL}, PIO kernel {pio_kernel}, "
            f"fallback kernel {fallback_kernel}")

        for rnd in range(1, a.rounds + 1):
            for mode, kernel in (("dma", KERNEL), ("pio", pio_kernel)):
                try:
                    results.append(run_mode(mode, kernel, pristine, work, rnd,
                                            file_bytes))
                except Exception as e:  # report every failed boot, keep going
                    failures.append(f"{mode} r{rnd}: {e}")
                    log(f"FAIL {mode} r{rnd}: {e}")

        dma = [r for r in results if r["mode"] == "dma"]
        pio = [r for r in results if r["mode"] == "pio"]
        if dma and pio:
            # Every mode must have produced the same FNV and host sha.
            fns = {r["read_fnv"] for r in dma + pio}
            shas = {r["sha"] for r in dma + pio}
            wfns = {r["write_fnv"] for r in dma + pio}
            if len(fns) != 1:
                failures.append(f"read FNV differs across modes: {sorted(fns)}")
            if len(shas) != 1:
                failures.append(f"post-write sha differs across modes: {sorted(shas)}")
            if len(wfns) != 1:
                failures.append(f"write FNV differs across modes: {sorted(wfns)}")

            dma_r = median([r["read_ns"] for r in dma])
            pio_r = median([r["read_ns"] for r in pio])
            dma_w = median([r["write_ns"] for r in dma])
            pio_w = median([r["write_ns"] for r in pio])
            read_speedup = pio_r / dma_r if dma_r else 0.0
            write_speedup = pio_w / dma_w if dma_w else 0.0
            log(f"SUMMARY read  dma={dma_r} ns pio={pio_r} ns "
                f"speedup={read_speedup:.2f}x")
            log(f"SUMMARY write dma={dma_w} ns pio={pio_w} ns "
                f"speedup={write_speedup:.2f}x")
            log(f"SUMMARY identical read_fnv={dma[0]['read_fnv']} "
                f"write_fnv={dma[0]['write_fnv']} sha256={dma[0]['sha']}")
            # The cold-read workload is bounded by 4 KiB FFS2/VFS work and one
            # ATA command per block; two runs on this loaded TCG host measured
            # 1.00x and 1.16x, so a hard read-speedup floor would be noise.
            # Gate only against a real regression and print the exact ratio.
            if read_speedup < 0.95:
                failures.append(
                    f"DMA read is >5% slower than PIO ({read_speedup:.2f}x)")
            elif read_speedup < 1.10:
                log(f"NOTE: DMA read gain {read_speedup:.2f}x is below 1.10x "
                    "(end-to-end 4 KiB/VFS-bound; informational)")
            if write_speedup < 0.95:
                failures.append(
                    f"DMA write is >5% slower than PIO ({write_speedup:.2f}x)")
            elif write_speedup < 1.10:
                log(f"NOTE: DMA write gain {write_speedup:.2f}x is below 1.10x "
                    "(informational)")
        else:
            failures.append("missing DMA or PIO results")

        if a.lba48:
            try:
                lba48 = run_lba48(KERNEL, pristine, work, file_bytes)
                if results:
                    if lba48["read_fnv"] != results[0]["read_fnv"]:
                        failures.append(
                            "LBA48 read FNV differs from the LBA28 run")
                    if lba48["sha"] != results[0]["sha"]:
                        failures.append(
                            "LBA48 post-write sha differs from the LBA28 run")
            except Exception as e:
                failures.append(f"lba48: {e}")
                log(f"FAIL lba48: {e}")
        else:
            log("lba48: skipped (enable with --lba48)")

        if fallback_kernel is not None:
            try:
                fb = run_fallback(fallback_kernel, pristine, work, file_bytes)
                if results and fb["read_fnv"] != results[0]["read_fnv"]:
                    failures.append(
                        "fallback read FNV differs from the normal DMA run")
            except Exception as e:
                failures.append(f"fallback: {e}")
                log(f"FAIL fallback: {e}")
        else:
            log("fallback: skipped (enable with --fallback)")

        os.makedirs(BUILD, exist_ok=True)
        with open(LOG, "w", encoding="utf-8") as f:
            f.write("\n".join(LOG_LINES) + "\n")
        if failures:
            for f in failures:
                log(f"FAILURE: {f}")
            log(f"evidence: {LOG}")
            return 1
        log(f"PASS: ATA DMA matches PIO bytes and stays within the "
            f"regression bound; evidence: {LOG}")
        return 0
    finally:
        if not a.keep:
            shutil.rmtree(work, ignore_errors=True)
        else:
            print(f"kept work dir {work}")


if __name__ == "__main__":
    sys.exit(main())
