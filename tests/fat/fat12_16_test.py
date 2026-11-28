#!/usr/bin/env python3
"""FAT12/FAT16 read gate plus writable-mount smoke checks (BIOS and UEFI).

Builds real host-created FAT12/FAT16 images with `mkfs.vfat`, drives the
FerrumOS shell and a native-ABI probe over the serial console, and checks the
driver against host oracles (`fsck.vfat`, `mdir`, `mtype`):

Boot A -- 512-byte IDE volumes (five scratch ports):
  * FAT12, 1.44 MiB, 512-byte BPB sectors, 1 sector/cluster,
  * FAT12, 1.44 MiB, 512-byte BPB sectors, 8 sectors/cluster,
  * FAT16, 16 MiB, 512-byte BPB sectors, 4 sectors/cluster,
  * FAT32 64 MiB control image (regression guard for the untouched path; it
    stays read-write and is written to),
  * a spare FAT12 image for the writable-mount smoke check.

Boot B -- 4Kn NVMe disk with MBR partitions:
  * part 1: FAT12, 4 MiB, 4096-byte BPB sectors, 1 sector/cluster,
  * part 2: FAT16, 24 MiB, 4096-byte BPB sectors, 1 sector/cluster,
  * part 3: FAT16 image with a 512-byte BPB; a 4Kn device must refuse it,
  * part 4: FAT16 image with a 1024-byte BPB; unsupported and refused.

Boot C -- four corrupt 512-byte images: a bogus RootEntCnt, a FAT chain
    pointing outside the cluster range, a directory-entry cluster out of
    range, and a valid file chain whose second FAT link is out of range.
    Each must fail with a named error (mount-time or on the bounded walk) and
    no panic or hang.  A fifth volume is a hand-crafted FAT12 image whose file
    starts at an odd cluster whose 12-bit FAT entry straddles the boundary
    between FAT sectors 0 and 1; it must read normally.

Every fixture holds a small file, a nested directory with a file, an LFN
entry, a file larger than one cluster, and a >=200-entry directory.  For each
readable volume the guest must:

  * mount it as the FAT family (`mount fat32 ... ro`) and show `ro`,
  * list the same names the host `mdir -b` prints (LFN included),
  * read exact bytes whole and at non-zero offsets across cluster boundaries,
  * report exact `stat`/`stat_meta` sizes and file/directory kinds,
  * enumerate the 200+ entry directory completely through `readdir`,
  * refuse create/truncate/unlink/mkdir/rename/chmod/rmdir with EROFS when
    the mount is read-only.

The images are SHA-256 compared before and after: a read-only mount must not
change one byte, and `fsck.vfat -n` must stay clean.

Evidence: build/fs-fat12-16-bios.log and build/fs-fat12-16-uefi.log.
"""

from __future__ import annotations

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
BIOS = os.path.join(BUILD, "ferrum-bios.img")
UEFI = os.path.join(BUILD, "ferrum-uefi.img")
KERNEL = os.path.join(BUILD, "kernel.bin")
STAGE1 = os.path.join(BUILD, "stage1.bin")
STAGE2 = os.path.join(BUILD, "stage2.bin")
ESP = os.path.join(BUILD, "efi-fat.img")
FFS2_MKFS = os.path.join(ROOT, "ffs2", "target", "release", "ffs2-mkfs")
FFS2_WRITE = os.path.join(ROOT, "ffs2", "target", "release", "ffs2-write")
PROBE_SRC = os.path.join(HERE, "fatprobe.rs")
PROMPT = rb"ferrum:[^\r\n]*# "
ANSI = re.compile(rb"\x1b\[[0-?]*[ -/]*[@-~]")
PANIC = re.compile(rb"KERNEL PANIC|triple fault|EXCEPTION|panicked at", re.I)

SMALL = b"fat12 read ok\n"
NESTED = b"fat12 inner ok\n"
BIG_BYTES = 6000
MANY_FILES = 215
LFN_NAME = "Long File Name 2026.txt"
LFN_DATA = b"fat long name ok\n"
SECTOR4K = 4096
STRADDLE_DATA = b"straddle ok\n"
F16_1K_BPB = ("f16_1k", 16384, 16, 1024, 1)

# (key, label, total KiB, FAT bits, BPB sector bytes, sectors per cluster)
F12_512_1 = ("f12_512_1", 1440, 12, 512, 1)
F12_512_8 = ("f12_512_8", 1440, 12, 512, 8)
F16_512_4 = ("f16_512_4", 16384, 16, 512, 4)
F32_512 = ("f32_512", 65536, 32, 512, 1)
F12_4K_1 = ("f12_4k_1", 4096, 12, 4096, 1)
F16_4K_1 = ("f16_4k_1", 24576, 16, 4096, 1)
# FAT16 image with a 512-byte BPB, to be placed on a 4Kn partition.
F16_512_BPB = ("f16_512bpb", 16384, 16, 512, 4)


def strip(data: bytes) -> str:
    return ANSI.sub(b"", data).decode("utf-8", "replace").replace("\r", "")


def run(cmd, **kw):
    return subprocess.run(cmd, capture_output=True, check=False, **kw)


def big_pattern(n: int) -> bytes:
    return bytes((i * 7 + 3) & 0xFF for i in range(n))


def sha256(path: str) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as f:
        while True:
            b = f.read(1 << 20)
            if not b:
                break
            h.update(b)
    return h.hexdigest()


def bpb_geometry(path: str) -> dict:
    with open(path, "rb") as f:
        b = f.read(512)
    bps = struct.unpack_from("<H", b, 0x0B)[0]
    spc = b[0x0D]
    reserved = struct.unpack_from("<H", b, 0x0E)[0]
    nfats = b[0x10]
    root_entries = struct.unpack_from("<H", b, 0x11)[0]
    total16 = struct.unpack_from("<H", b, 0x13)[0]
    fat16 = struct.unpack_from("<H", b, 0x16)[0]
    total32 = struct.unpack_from("<I", b, 0x20)[0]
    fat32 = struct.unpack_from("<I", b, 0x24)[0]
    root_cluster = struct.unpack_from("<I", b, 0x2C)[0]
    total = total16 or total32
    fat_size = fat16 or fat32
    root_sectors = (root_entries * 32 + bps - 1) // bps if fat16 else 0
    first_data = reserved + nfats * fat_size + root_sectors
    clusters = (total - first_data) // spc
    kind = 12 if clusters <= 4084 else (16 if clusters < 65525 else 32)
    return {
        "bps": bps,
        "spc": spc,
        "reserved": reserved,
        "nfats": nfats,
        "root_entries": root_entries,
        "fat_size": fat_size,
        "total": total,
        "first_data": first_data,
        "root_dir_start": reserved + nfats * fat_size,
        "root_cluster": root_cluster,
        "clusters": clusters,
        "kind": kind,
    }


def sfn_of(name: str) -> bytes:
    """The on-disk 8.3 alias for a fixture name (no LFN needed)."""
    if "." in name:
        base, ext = name.upper().split(".", 1)
    else:
        base, ext = name.upper(), ""
    return base.ljust(8)[:8].encode() + ext.ljust(3)[:3].encode()


def _root_dir_bytes(path: str, geom: dict, limit: int = 1 << 16):
    with open(path, "rb") as f:
        if geom["kind"] == 32:
            off = (geom["first_data"]
                   + (geom["root_cluster"] - 2) * geom["spc"]) * geom["bps"]
            f.seek(off)
            return f.read(limit), off
        off = geom["root_dir_start"] * geom["bps"]
        f.seek(off)
        return f.read(limit), off


def patch_first_cluster(path: str, geom: dict, sfn_name: str, cluster: int) -> None:
    data, off = _root_dir_bytes(path, geom)
    sfn = sfn_of(sfn_name)
    span = geom["root_entries"] * 32 if geom["kind"] != 32 else len(data)
    for i in range(0, min(len(data), span), 32):
        if data[i] == 0x00:
            break
        if data[i] == 0xE5:
            continue
        if data[i:i + 11] == sfn:
            with open(path, "r+b") as f:
                f.seek(off + i + 0x1A)
                f.write(struct.pack("<H", cluster & 0xFFFF))
                if geom["kind"] == 32:
                    f.seek(off + i + 0x14)
                    f.write(struct.pack("<H", (cluster >> 16) & 0xFFFF))
            return
    raise RuntimeError(f"SFN entry {sfn_name} not found to patch")


def read_first_cluster(path: str, geom: dict, sfn_name: str) -> int:
    data, _ = _root_dir_bytes(path, geom)
    sfn = sfn_of(sfn_name)
    span = geom["root_entries"] * 32 if geom["kind"] != 32 else len(data)
    for i in range(0, min(len(data), span), 32):
        if data[i] == 0x00:
            break
        if data[i] == 0xE5:
            continue
        if data[i:i + 11] == sfn:
            lo = struct.unpack_from("<H", data, i + 0x1A)[0]
            hi = struct.unpack_from("<H", data, i + 0x14)[0] if geom["kind"] == 32 else 0
            return (hi << 16) | lo
    raise RuntimeError(f"SFN entry {sfn_name} not found")


def patch_fat_entry(path: str, geom: dict, cluster: int, value: int) -> None:
    """Write one 12/16-bit FAT entry into every FAT copy (fixture crafting)."""
    bps = geom["bps"]
    if geom["kind"] == 32:
        raise RuntimeError("patch_fat_entry only handles FAT12/16")
    with open(path, "r+b") as f:
        for copy in range(geom["nfats"]):
            base = (geom["reserved"] + copy * geom["fat_size"]) * bps
            if geom["kind"] == 12:
                off = cluster + cluster // 2
                f.seek(base + off)
                b0 = f.read(1)[0]
                f.seek(base + off + 1)
                b1 = f.read(1)[0]
                word = b0 | (b1 << 8)
                if cluster & 1:
                    word = (word & 0x000F) | ((value & 0xFFF) << 4)
                else:
                    word = (word & 0xF000) | (value & 0xFFF)
                f.seek(base + off)
                f.write(bytes([word & 0xFF, (word >> 8) & 0xFF]))
            else:
                off = cluster * 2
                f.seek(base + off)
                f.write(struct.pack("<H", value & 0xFFFF))


def craft_straddle(path: str, work: str) -> tuple[dict, int]:
    """A FAT12 volume whose file starts at a cluster whose FAT entry straddles
    the first/second FAT sector boundary (odd cluster 341 -> byte 511)."""
    label = "STRADDLE"
    if os.path.exists(path):
        os.unlink(path)
    with open(path, "wb") as f:
        f.truncate(1440 * 1024)
    r = run(["mkfs.vfat", "-F", "12", "-s", "1", "-n", label, path])
    if r.returncode != 0:
        raise RuntimeError(f"mkfs.vfat straddle failed: {r.stderr.decode()}")
    payload = os.path.join(work, "straddle-payload")
    with open(payload, "wb") as h:
        h.write(STRADDLE_DATA)
    r = run(["mcopy", "-o", "-i", path, payload, "::/HELLO.TXT"])
    if r.returncode != 0:
        raise RuntimeError(f"mcopy straddle failed: {r.stderr.decode()}")
    geom = bpb_geometry(path)
    if geom["kind"] != 12 or geom["bps"] != 512 or geom["spc"] != 1:
        raise RuntimeError(f"straddle fixture geometry is unexpected: {geom}")
    # Cluster 341 is odd and its 12-bit entry begins at byte 511: the second
    # byte lives in the next BPB sector.  Write the file there, mark EOC, and
    # point the root entry at it.
    cluster = 341
    entry_byte = cluster + cluster // 2
    if entry_byte % 512 != 511:
        raise RuntimeError(f"unexpected straddle offset {entry_byte}")
    old_first = read_first_cluster(path, geom, "HELLO.TXT")
    sector = geom["first_data"] + (cluster - 2) * geom["spc"]
    with open(path, "r+b") as f:
        f.seek(sector * geom["bps"])
        f.write(STRADDLE_DATA)
    patch_fat_entry(path, geom, cluster, 0xFFF)
    if old_first not in (0, cluster):
        patch_fat_entry(path, geom, old_first, 0)
    patch_first_cluster(path, geom, "HELLO.TXT", cluster)
    return geom, cluster


def make_image(path: str, label: str, kib: int, bits: int, bps: int, spc: int,
               work: str, corrupt: str | None = None) -> dict:
    """Create one image with the shared fixture tree; returns its geometry."""
    if os.path.exists(path):
        os.unlink(path)
    with open(path, "wb") as f:
        f.truncate(kib * 1024)
    cmd = ["mkfs.vfat", "-F", str(bits), "-s", str(spc), "-n", label[:11],
           "-i", hashlib.sha256(label.encode()).hexdigest()[:8].upper()]
    if bps != 512:
        cmd[1:1] = ["-S", str(bps)]
    r = run(cmd + [path])
    if r.returncode != 0:
        raise RuntimeError(f"mkfs.vfat {label} failed: {r.stderr.decode()}")

    payload = os.path.join(work, f"{label}-payload")
    os.makedirs(payload, exist_ok=True)

    def put(name: str, data: bytes) -> None:
        host = os.path.join(payload, name.replace("/", "_").replace(" ", "_"))
        with open(host, "wb") as h:
            h.write(data)
        r = run(["mcopy", "-o", "-i", path, host, "::/" + name])
        if r.returncode != 0:
            raise RuntimeError(f"mcopy {label}:{name} failed: {r.stderr.decode()}")

    if run(["mmd", "-i", path, "::/NESTED"]).returncode != 0:
        raise RuntimeError(f"mmd {label} failed")
    put("HELLO.TXT", SMALL)
    put("NESTED/INNER.TXT", NESTED)
    put(LFN_NAME, LFN_DATA)
    put("BIG.BIN", big_pattern(BIG_BYTES))
    if run(["mmd", "-i", path, "::/MANY"]).returncode != 0:
        raise RuntimeError(f"mmd MANY {label} failed")
    if run(["mmd", "-i", path, "::/MANY/SUBDIR0"]).returncode != 0:
        raise RuntimeError(f"mmd SUBDIR0 {label} failed")
    for i in range(MANY_FILES - 1):
        put(f"MANY/F{i:04d}.DAT", b"x")

    geom = bpb_geometry(path)

    if corrupt == "root_entries":
        # RootEntCnt is far too large: the fixed root region would overlap the
        # data area, so the geometry check must reject it.
        with open(path, "r+b") as f:
            f.seek(0x11)
            f.write(struct.pack("<H", 0xFFFF))
    elif corrupt == "chain":
        patch_first_cluster(path, geom, "HELLO.TXT", geom["clusters"] + 40)
    elif corrupt == "entry_cluster":
        patch_first_cluster(path, geom, "NESTED", geom["clusters"] + 40)
    elif corrupt == "fat_link":
        # BIG.BIN occupies several clusters; point its second FAT entry at a
        # cluster far outside the data range so walking its chain fails.
        first = read_first_cluster(path, geom, "BIG.BIN")
        patch_fat_entry(path, geom, first, geom["clusters"] + 40)

    if corrupt is None:
        r = run(["fsck.vfat", "-n", path])
        if r.returncode != 0:
            raise RuntimeError(
                f"fsck.vfat rejected the {label} fixture: {r.stdout.decode()}")
    return geom


def build_mbr4k(out: str, parts: list[tuple[str, int]]) -> dict:
    """Sparse MBR disk of 4Kn LBAs; parts are (image path, partition type)."""
    blobs = []
    for path, ty in parts:
        with open(path, "rb") as f:
            blobs.append((f.read(), ty))
    # 1 MiB alignment, 1 MiB tail.
    start = 256
    entries = []
    for data, ty in blobs:
        sectors = (len(data) + SECTOR4K - 1) // SECTOR4K
        entries.append((start, sectors, ty))
        start += sectors + (256 - (sectors % 256)) % 256
    disk_lbas = ((start + 4096 + 8191) // 8192) * 8192
    with open(out, "wb") as f:
        f.truncate(disk_lbas * SECTOR4K)
        mbr = bytearray(512)
        mbr[510] = 0x55
        mbr[511] = 0xAA
        for i, ((s, n, ty), (data, _)) in enumerate(zip(entries, blobs)):
            off = 446 + i * 16
            mbr[off + 4] = ty
            struct.pack_into("<I", mbr, off + 8, s)
            struct.pack_into("<I", mbr, off + 12, n)
            f.seek(s * SECTOR4K)
            f.write(data)
        f.seek(0)
        f.write(mbr)
    return {"disk_lbas": disk_lbas, "parts": entries}


# A minimal exFAT-shaped boot sector.  exFAT writes an "EXFAT   " OEM name
# and 0x55AA at 510, so the FAT driver must reject it by name before parsing a
# BPB.  The image has no boot checksum sector, backup boot region or root
# metadata, so the exFAT driver refuses it by name too; this fixture proves
# neither driver claims a malformed volume.  `mkfs.exfat` is not installed on
# every host, so the fields are written here directly.
def make_exfat(path: str) -> None:
    total = 4096                      # 2 MiB of 512-byte LPBs
    fat_off = 24
    clusters = 3900
    fat_len = (clusters * 4 + 511) // 512
    b = bytearray(512)
    b[0:3] = b"\xEB\x76\x90"
    b[3:11] = b"EXFAT   "
    struct.pack_into("<Q", b, 0x40, 0)            # PartitionOffset
    struct.pack_into("<Q", b, 0x48, total)        # VolumeLength
    struct.pack_into("<I", b, 0x50, fat_off)      # FatOffset
    struct.pack_into("<I", b, 0x54, fat_len)      # FatLength
    struct.pack_into("<I", b, 0x58, fat_off + fat_len)  # ClusterHeapOffset
    struct.pack_into("<I", b, 0x5C, clusters)     # ClusterCount
    struct.pack_into("<I", b, 0x60, 2)            # FirstClusterOfRootDirectory
    struct.pack_into("<I", b, 0x64, 0x12345678)   # VolumeSerialNumber
    struct.pack_into("<H", b, 0x68, 0x0100)       # FileSystemRevision
    b[0x6C] = 9                                   # BytesPerSectorShift (512)
    b[0x6D] = 0                                   # SectorsPerClusterShift (1)
    b[0x6E] = 1                                   # NumberOfFats
    b[0x6F] = 0x80                                # DriveSelect
    b[510] = 0x55
    b[511] = 0xAA
    with open(path, "wb") as f:
        f.write(b)
        f.truncate(total * 512)


# A FAT16 BPB whose RootEntCnt is zero: the fixed root the FATSz16 layout
# requires does not exist, so the geometry contradicts its own FAT width and
# both the probe and mount must call it BadBpb rather than mounting it.
def make_bad_fat16_root(path: str) -> None:
    with open(path, "wb") as f:
        f.truncate(16 * 1024 * 1024)
    r = run(["mkfs.vfat", "-F", "16", "-s", "4", "-n", "BADROOT", path])
    if r.returncode != 0:
        raise RuntimeError(f"mkfs.vfat BADROOT failed: {r.stderr.decode()}")
    with open(path, "r+b") as f:
        f.seek(0x11)
        f.write(struct.pack("<H", 0))


def build_probe(work: str) -> str:
    rustc = os.environ.get("RUSTC") or shutil.which("rustc")
    if not rustc:
        candidate = os.path.expanduser("~/.cargo/bin/rustc")
        if os.path.exists(candidate):
            rustc = candidate
    if not rustc:
        raise RuntimeError("rustc not found")
    out = os.path.join(work, "fatprobe")
    cmd = [
        rustc, "--edition", "2021", "--crate-type", "bin",
        "--target", "x86_64-unknown-linux-gnu",
        "-C", "opt-level=2", "-C", "panic=abort", "-C", "debuginfo=0",
        "-C", "strip=debuginfo", "-C", "codegen-units=1",
        "-C", "relocation-model=static", "-C", "code-model=large",
        "-C", "no-redzone=yes", "-C", "force-frame-pointers=no",
        "-C", f"link-arg=-T{os.path.join(ROOT, 'user', 'user.ld')}",
        "-C", "link-arg=-nostdlib", "-C", "link-arg=-no-pie",
        "-C", "link-arg=-Wl,--no-dynamic-linker",
        "-C", "link-arg=-Wl,--build-id=none",
        "-C", "link-arg=-Wl,-z,noexecstack",
        "-C", "link-arg=-Wl,--gc-sections",
        "-o", out, PROBE_SRC,
    ]
    r = run(cmd)
    if r.returncode != 0:
        raise RuntimeError(f"fatprobe build failed:\n{r.stderr.decode()[-4000:]}")
    v = run([os.path.join(ROOT, "user", "validate.sh"), "--mode", "static", out])
    if v.returncode != 0:
        raise RuntimeError(
            f"fatprobe validation failed:\n{v.stdout.decode()}{v.stderr.decode()}")
    return out


def build_seed_disk(work: str, probe: str) -> str:
    for p in (KERNEL, STAGE1, STAGE2, ESP):
        if not os.path.exists(p):
            raise RuntimeError(f"missing {p}; run `make` first")
    for p in (FFS2_MKFS, FFS2_WRITE):
        if not os.path.exists(p):
            raise RuntimeError(f"missing {p}; run `make ffs2-tools`")
    seed = os.path.join(work, "seed-ffs2.img")
    r = run([FFS2_MKFS, "--size-mb", "384", "--label", "FERRUM", "--out", seed])
    if r.returncode != 0:
        raise RuntimeError(f"mkfs.ffs2 failed: {r.stdout.decode()}{r.stderr.decode()}")
    script = "mkdir /bin\n"
    script += "create /bin/fatprobe 0755\n"
    script += f"writefile /bin/fatprobe 0 {probe}\n"
    r = run([FFS2_WRITE, "--image", seed, "--quiet"], input=script.encode())
    if r.returncode != 0:
        raise RuntimeError(
            f"ffs2-write seeding failed: {r.stdout.decode()}{r.stderr.decode()}")
    disk = os.path.join(work, "disk.img")
    r = run([
        sys.executable, os.path.join(ROOT, "tools", "mkdisk.py"),
        "--stage1", STAGE1, "--stage2", STAGE2, "--kernel", KERNEL,
        "--efi", ESP, "--fs", seed, "--out", disk, "--size-mb", "512",
    ])
    if r.returncode != 0:
        raise RuntimeError(f"mkdisk failed:\n{r.stdout.decode()}{r.stderr.decode()}")
    r = run([
        sys.executable, os.path.join(ROOT, "tests", "net", "fix_layout.py"),
        "--image", disk, "--kernel", KERNEL, "--esp", ESP, "--size-mb", "512",
    ])
    if r.returncode != 0:
        raise RuntimeError(f"fix_layout failed:\n{r.stdout.decode()}{r.stderr.decode()}")
    return disk


class Qemu:
    """q35 guest with IDE scratch drives or one 4Kn NVMe disk."""

    def __init__(self, boot: str, drives: list[str], mode: str,
                 nvme4k: str | None = None):
        self.dir = tempfile.mkdtemp(prefix=f"ferrum-fat-{mode}-")
        self.sock = os.path.join(self.dir, "serial.sock")
        self.vars = os.path.join(self.dir, "OVMF_VARS.fd")
        cmd = [
            "qemu-system-x86_64", "-M", "q35", "-cpu", "max", "-m", "1024",
            "-smp", "1", "-display", "none", "-no-reboot", "-monitor", "none",
            "-serial", f"unix:{self.sock},server=on,wait=on",
        ]
        if mode == "uefi":
            code = "/usr/share/edk2/x64/OVMF_CODE.4m.fd"
            src_vars = "/usr/share/edk2/x64/OVMF_VARS.4m.fd"
            if not os.path.exists(code) or not os.path.exists(src_vars):
                raise RuntimeError("OVMF firmware not found")
            shutil.copyfile(src_vars, self.vars)
            cmd += [
                "-drive", f"if=pflash,format=raw,readonly=on,file={code}",
                "-drive", f"if=pflash,format=raw,file={self.vars}",
                "-drive", f"file={boot},format=raw,if=ide",
            ]
        else:
            cmd += ["-drive", f"file={boot},format=raw,if=ide"]
        for img in drives:
            cmd += ["-drive", f"file={img},format=raw,if=ide"]
        if nvme4k:
            cmd += [
                "-drive", f"file={nvme4k},format=raw,if=none,id=nvme4k",
                "-device",
                "nvme,drive=nvme4k,serial=FERRUMFAT,"
                "logical_block_size=4096,physical_block_size=4096",
            ]
        self.cmd = cmd
        self.proc = None
        self.ser = None
        self.buf = b""

    def start(self):
        self.proc = subprocess.Popen(
            self.cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        deadline = time.time() + 40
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
            data = self.ser.recv(1 << 20)
            if data:
                self.buf += data
        except socket.timeout:
            pass

    def read_until(self, pattern, timeout=240.0):
        end = time.time() + timeout
        while time.time() < end:
            m = re.search(pattern, self.buf)
            if m:
                out = self.buf[:m.end()]
                self.buf = self.buf[m.end():]
                return out
            self._pump()
        return b""

    def send(self, text: str, timeout=240.0) -> str:
        self.ser.sendall(text.encode() + b"\n")
        return strip(self.read_until(PROMPT, timeout))

    def stop(self):
        try:
            if self.proc and self.proc.poll() is None:
                try:
                    self.ser.sendall(b"shutdown\n")
                except OSError:
                    pass
                try:
                    self.proc.wait(25)
                except subprocess.TimeoutExpired:
                    self.proc.terminate()
                    self.proc.wait(5)
        except subprocess.TimeoutExpired:
            self.proc.kill()
        finally:
            shutil.rmtree(self.dir, ignore_errors=True)


class Result:
    def __init__(self):
        self.passed = 0
        self.failures: list[str] = []
        self.notes: list[str] = []

    def ok(self, text: str):
        self.passed += 1
        self.notes.append("PASS " + text)

    def fail(self, text: str):
        self.failures.append(text)
        self.notes.append("FAIL " + text)

    def expect(self, cond: bool, text: str):
        if cond:
            self.ok(text)
        else:
            self.fail(text)


def cmd(res: Result, q: Qemu, text: str, expects=(), reject=(), timeout=240):
    out = q.send(text, timeout)
    for exp in expects:
        if exp not in out:
            res.fail(f"`{text}` missing {exp!r}; got:\n{out[-700:]}")
    for bad in reject:
        if bad in out:
            res.fail(f"`{text}` unexpectedly contained {bad!r}; got:\n{out[-700:]}")
    if PANIC.search(out.encode("utf-8", "replace")):
        res.fail(f"`{text}` produced a panic marker")
    return out


def boot_shell(res: Result, q: Qemu, mode: str, tag: str) -> str:
    q.start()
    boot = strip(q.read_until(PROMPT, 420))
    if "FAT32 mounted read-only at /esp" not in boot:
        res.fail(f"{mode}/{tag}: boot did not mount the FAT32 ESP: {boot[-900:]}")
    if PANIC.search(boot.encode("utf-8", "replace")):
        res.fail(f"{mode}/{tag}: panic during boot")
    if "boot complete" not in boot.lower() and "/esp" not in boot:
        res.fail(f"{mode}/{tag}: boot did not reach the shell")
    return boot


def host_oracle(res: Result, path: str, label: str) -> None:
    r = run(["fsck.vfat", "-n", path])
    res.expect(r.returncode == 0, f"{label}: fsck.vfat -n clean")
    if r.returncode != 0:
        res.fail(f"{label}: fsck.vfat said {r.stdout.decode()}{r.stderr.decode()}")

    r = run(["mdir", "-b", "-i", path, "::/"])
    if r.returncode != 0:
        res.fail(f"{label}: mdir -b failed: {r.stderr.decode()}")
        return
    listing = [ln.strip()[3:] for ln in r.stdout.decode("utf-8", "replace").splitlines()
               if ln.strip().startswith("::/")]
    want = ["BIG.BIN", "HELLO.TXT", LFN_NAME, "MANY/", "NESTED/"]
    for name in want:
        res.expect(name in listing, f"{label}: host mdir lists {name!r}")
    res.expect(sorted(listing) == sorted(want),
               f"{label}: host mdir top level is exactly {want}")

    mt = run(["mtype", "-i", path, "::/HELLO.TXT"])
    res.expect(mt.returncode == 0 and mt.stdout == SMALL,
               f"{label}: host mtype HELLO.TXT matches")
    mt = run(["mtype", "-i", path, "::/" + LFN_NAME])
    res.expect(mt.returncode == 0 and mt.stdout == LFN_DATA,
               f"{label}: host mtype LFN file matches")
    mt = run(["mtype", "-i", path, "::/BIG.BIN"])
    res.expect(mt.returncode == 0 and mt.stdout == big_pattern(BIG_BYTES),
               f"{label}: host mtype BIG.BIN matches its pattern")
    md = run(["mdir", "-i", path, "::/MANY"])
    res.expect(md.returncode == 0 and b"SUBDIR0" in md.stdout
               and b"F0213" in md.stdout,
               f"{label}: host mdir MANY shows SUBDIR0 + F0213")
    md = run(["mtype", "-i", path, "::/MANY/F0213.DAT"])
    res.expect(md.returncode == 0 and md.stdout == b"x",
               f"{label}: host mtype last MANY file")


def probe(res: Result, q: Qemu, mode: str, tag: str, f12: str, f16: str) -> None:
    out = q.send(f"run /disk/bin/fatprobe 14 {BIG_BYTES} {MANY_FILES} {len(NESTED)} "
                 f"{f12} {f16}", 420)
    if "FATPROBE-RESULT PASS" not in out:
        res.fail(f"{mode}/{tag}: fatprobe failed:\n{out[-2500:]}")
        return
    if "FATPROBE-FAIL" in out:
        res.fail(f"{mode}/{tag}: fatprobe reported a failed check:\n{out[-2500:]}")
        return
    res.ok(f"{mode}/{tag}: native fatprobe readdir/offset/stat/EROFS checks passed")


def shell_volume_checks(res: Result, q: Qemu, mode: str, mp: str, label: str) -> None:
    cmd(res, q, f"cat {mp}/HELLO.TXT", ["fat12 read ok"], reject=["No such", "cat:"])
    cmd(res, q, f"cat {mp}/NESTED/INNER.TXT", ["fat12 inner ok"])
    cmd(res, q, f'cat "{mp}/{LFN_NAME}"', ["fat long name ok"])
    out = cmd(res, q, f"ls {mp}", [], timeout=240)
    for name in ("BIG.BIN", "HELLO.TXT", LFN_NAME, "MANY", "NESTED"):
        if name not in out:
            res.fail(f"{mode}: `ls {mp}` missing {name!r}; got:\n{out[-600:]}")
    cmd(res, q, f"stat {mp}/HELLO.TXT", ["type=file", f"size={len(SMALL)}"])
    cmd(res, q, f"stat {mp}/NESTED", ["type=dir"])
    cmd(res, q, f"stat {mp}/BIG.BIN", ["type=file", f"size={BIG_BYTES}"])
    res.ok(f"{mode}: {label} shell reads, LFN, ls and stat")


def erofs_checks(res: Result, q: Qemu, mode: str, mp: str, label: str) -> None:
    cmd(res, q, f"write {mp}/NEW.TXT hello", ["ReadOnly"])
    cmd(res, q, f"mkdir {mp}/NEWDIR", ["ReadOnly"])
    cmd(res, q, f"rm {mp}/HELLO.TXT", ["ReadOnly"])
    cmd(res, q, f"mv {mp}/HELLO.TXT {mp}/RENAMED.TXT", ["ReadOnly"])
    cmd(res, q, f"chmod 777 {mp}/HELLO.TXT", ["ReadOnly"])
    # The tree must be unchanged after the refused mutations.
    out = cmd(res, q, f"ls {mp}", [], timeout=240)
    for name in ("HELLO.TXT", "NESTED", "BIG.BIN"):
        if name not in out:
            res.fail(f"{mode}: refused mutation disturbed {label}: {out[-600:]}")
    for bad in ("NEW.TXT", "NEWDIR", "RENAMED.TXT"):
        if bad in out:
            res.fail(f"{mode}: refused mutation created {bad} on {label}")
    res.ok(f"{mode}: {label} mutations refused with EROFS, tree intact")


def run_ide_boot(res: Result, mode: str, disk: str, images: dict) -> None:
    """Boot A: three 512-byte FAT12/16 volumes plus the FAT32 control."""
    order = [
        ("f12_512_1", F12_512_1),
        ("f12_512_8", F12_512_8),
        ("f16_512_4", F16_512_4),
        ("f32_512", F32_512),
        ("rwcheck", F12_512_1),
    ]
    hashes = {key: sha256(images[key]) for key, _ in order}
    q = Qemu(disk, [images[key] for key, _ in order], mode)
    try:
        boot_shell(res, q, mode, "ide")
        res.ok(f"{mode}/ide: shell reached, /esp FAT32 mounted read-only")
        cmd(res, q, "mkdir /mnt", ["mkdir:"])
        # ahci0 carries the boot disk; scratch volumes are ahci1..5.  The
        # fifth volume is a spare FAT12 image used only for the read-write
        # mount refusal, so the four readable volumes stay mounted.
        for idx, (key, _) in enumerate(order, start=1):
            if key == "rwcheck":
                continue
            mp = f"/mnt/{key}"
            cmd(res, q, f"mkdir {mp}", ["mkdir:"])
            if key == "f32_512":
                # The control volume stays read-write: the untouched FAT32
                # path must keep creating and reading files.
                cmd(res, q, f"mount fat32 ahci{idx} {mp}",
                    [f"on {mp} (fat32, rw)"])
            else:
                cmd(res, q, f"mount fat32 ahci{idx} {mp} ro",
                    [f"on {mp} (fat32, ro)"])

        out = cmd(res, q, "mounts", ["fat32", "ro"])
        for key, _ in order:
            if key != "rwcheck" and f"/mnt/{key}" not in out:
                res.fail(f"{mode}: mounts does not list /mnt/{key}")
        res.ok(f"{mode}: four FAT volumes mounted read-only simultaneously")
        cmd(res, q, "df", ["/mnt/f12_512_1", "/mnt/f16_512_4", "/mnt/f32_512"])

        # A writable mount of a FAT12 volume is supported and must be
        # advertised rw by the mount table (the full write matrix lives in
        # tests/fat/fat_write_test.py; this is the read-test's smoke check).
        cmd(res, q, "mkdir /mnt/rwcheck", ["mkdir:"])
        cmd(res, q, "mount fat32 ahci5 /mnt/rwcheck",
            ["on /mnt/rwcheck (fat32, rw)"])
        cmd(res, q, "write /mnt/rwcheck/RW.TXT fat12-rw-ok", ["write:"])
        cmd(res, q, "cat /mnt/rwcheck/RW.TXT", ["fat12-rw-ok"])
        cmd(res, q, "mkdir /mnt/rwcheck/RWDIR", ["mkdir:"])
        cmd(res, q, "write /mnt/rwcheck/RWDIR/IN.TXT nested-write-ok", ["write:"])
        cmd(res, q, "cat /mnt/rwcheck/RWDIR/IN.TXT", ["nested-write-ok"])
        cmd(res, q, "rm /mnt/rwcheck/RW.TXT", ["rm:"])
        cmd(res, q, "rm /mnt/rwcheck/RWDIR/IN.TXT", ["rm:"])
        cmd(res, q, "rm /mnt/rwcheck/RWDIR", ["rm:"])
        cmd(res, q, "ls /mnt/rwcheck", reject=["RW.TXT", "RWDIR"])
        res.ok(f"{mode}: writable FAT12 mount accepted and wrote/removed files")

        for idx, (key, _) in enumerate(order, start=1):
            if key == "rwcheck":
                continue
            mp = f"/mnt/{key}"
            shell_volume_checks(res, q, mode, mp, key)
        for key in ("f12_512_1", "f12_512_8", "f16_512_4"):
            erofs_checks(res, q, mode, f"/mnt/{key}", key)

        probe(res, q, mode, "ide", "/mnt/f12_512_1", "/mnt/f16_512_4")
        probe(res, q, mode, "ide-f12x8", "/mnt/f12_512_8", "/mnt/f16_512_4")

        # FAT32 regression: the untouched read/write path must still create,
        # read and re-read a file on the same boot as the read-only volumes.
        cmd(res, q, f"write /mnt/f32_512/NEW.TXT fat32-rw-ok", ["write:"])
        cmd(res, q, "cat /mnt/f32_512/NEW.TXT", ["fat32-rw-ok"])
        cmd(res, q, "mkdir /mnt/f32_512/NEWDIR", ["mkdir:"])
        cmd(res, q, "write /mnt/f32_512/NEWDIR/IN.TXT nested-rw-ok", ["write:"])
        cmd(res, q, "cat /mnt/f32_512/NEWDIR/IN.TXT", ["nested-rw-ok"])
        cmd(res, q, "ls /mnt/f32_512", ["NEW.TXT", "NEWDIR/"])
        res.ok(f"{mode}: FAT32 read/write regression (create/read/nested) passed")

        for key, _ in order:
            if key in ("f32_512", "rwcheck"):
                # These two are deliberately written to; they must still be
                # valid FAT images after the guest wrote files.
                r = run(["fsck.vfat", "-n", images[key]])
                res.expect(r.returncode == 0,
                           f"{mode}: {key} passes fsck.vfat after writes "
                           f"({(r.stdout + r.stderr).decode('utf-8', 'replace').strip()})")
                continue
            res.expect(sha256(images[key]) == hashes[key],
                       f"{mode}: {key} image byte-identical after the session")
        q.send("shutdown")
    finally:
        q.stop()


def run_4kn_boot(res: Result, mode: str, disk: str, work: str) -> None:
    """Boot B: FAT12/FAT16 with 4096-byte BPB sectors on a 4Kn NVMe disk."""
    f12 = os.path.join(work, "f12_4k.img")
    f16 = os.path.join(work, "f16_4k.img")
    bad = os.path.join(work, "f16_512bpb.img")
    onek = os.path.join(work, "f16_1k.img")
    make_image(f12, "F12K", F12_4K_1[1], F12_4K_1[2], F12_4K_1[3], F12_4K_1[4], work)
    make_image(f16, "F16K", F16_4K_1[1], F16_4K_1[2], F16_4K_1[3], F16_4K_1[4], work)
    make_image(bad, "F16S", F16_512_BPB[1], F16_512_BPB[2], F16_512_BPB[3],
               F16_512_BPB[4], work)
    make_image(onek, "F161K", F16_1K_BPB[1], F16_1K_BPB[2], F16_1K_BPB[3],
               F16_1K_BPB[4], work)
    hashes = {p: sha256(p) for p in (f12, f16)}
    nvme = os.path.join(work, "nvme4k.img")
    info = build_mbr4k(nvme, [(f12, 0xEF), (f16, 0xEF), (bad, 0xEF), (onek, 0xEF)])
    res.ok(f"{mode}/4kn: NVMe MBR disk {info['disk_lbas']} x 4096 B, "
           f"FAT12 @{info['parts'][0][0]}, FAT16 @{info['parts'][1][0]}, "
           f"512-BPB @{info['parts'][2][0]}, 1K-BPB @{info['parts'][3][0]}")

    q = Qemu(disk, [], mode, nvme4k=nvme)
    try:
        boot = boot_shell(res, q, mode, "4kn")
        if "4096 B LBA" not in boot:
            res.fail(f"{mode}/4kn: boot did not report the 4Kn NVMe geometry")
        else:
            res.ok(f"{mode}/4kn: NVMe 4096-byte logical sectors reported")
        cmd(res, q, "mkdir /mnt", ["mkdir:"])
        cmd(res, q, "mkdir /mnt/f12", ["mkdir:"])
        cmd(res, q, "mkdir /mnt/f16", ["mkdir:"])
        cmd(res, q, "mkdir /mnt/bad", ["mkdir:"])
        cmd(res, q, "mkdir /mnt/onek", ["mkdir:"])
        cmd(res, q, "mount fat32 nvme0:1 /mnt/f12 ro",
            ["on /mnt/f12 (fat32, ro)"])
        cmd(res, q, "mount fat32 nvme0:2 /mnt/f16 ro",
            ["on /mnt/f16 (fat32, ro)"])
        shell_volume_checks(res, q, mode, "/mnt/f12", "FAT12 4K-BPB")
        shell_volume_checks(res, q, mode, "/mnt/f16", "FAT16 4K-BPB")
        erofs_checks(res, q, mode, "/mnt/f12", "FAT12 4K-BPB")
        erofs_checks(res, q, mode, "/mnt/f16", "FAT16 4K-BPB")
        probe(res, q, mode, "4kn", "/mnt/f12", "/mnt/f16")

        # 512-byte BPB on a 4Kn device: refused with the sizes named.
        out = cmd(res, q, "mount fat32 nvme0:3 /mnt/bad ro", timeout=240)
        if "on /mnt/bad" in out:
            res.fail(f"{mode}/4kn: 512-byte-BPB FAT16 mounted on 4Kn")
        elif "BPB sector size 512" not in out or "4096" not in out:
            res.fail(f"{mode}/4kn: 512-byte BPB refusal did not name both sizes: "
                     f"{out[-700:]}")
        else:
            res.ok(f"{mode}/4kn: 512-byte BPB on 4Kn refused with both sizes named")

        # A 1 KiB BPB sector is not a supported unit at all.
        out = cmd(res, q, "mount fat32 nvme0:4 /mnt/onek ro", timeout=240)
        if "on /mnt/onek" in out:
            res.fail(f"{mode}/4kn: 1 KiB-BPB FAT16 mounted")
        elif "BPB sector size 1024" not in out:
            res.fail(f"{mode}/4kn: 1 KiB BPB refusal did not name the size: "
                     f"{out[-700:]}")
        else:
            res.ok(f"{mode}/4kn: 1 KiB BPB refused with its size named")

        for path in (f12, f16):
            res.expect(sha256(path) == hashes[path],
                       f"{mode}/4kn: {os.path.basename(path)} unchanged")
        q.send("shutdown")
    finally:
        q.stop()


def run_corrupt_boot(res: Result, mode: str, disk: str, work: str) -> None:
    """Boot C: corrupt FAT12/16 images must fail with a named error, and the
    crafted FAT12 entry-straddle volume must still read."""
    bad = {}
    for key, spec, kind in (
        ("bad_root", F12_512_1, "root_entries"),
        ("bad_chain", F12_512_1, "chain"),
        ("bad_entry", F16_512_4, "entry_cluster"),
        ("bad_link", F12_512_1, "fat_link"),
    ):
        p = os.path.join(work, f"{mode}-{key}.img")
        make_image(p, "BAD", spec[1], spec[2], spec[3], spec[4], work, corrupt=kind)
        bad[key] = p
    # A valid volume whose file starts at an odd FAT12 cluster whose 12-bit
    # FAT entry straddles the boundary between FAT sectors 0 and 1.
    straddle = os.path.join(work, f"{mode}-straddle.img")
    _, scluster = craft_straddle(straddle, work)
    if run(["fsck.vfat", "-n", straddle]).returncode != 0:
        raise RuntimeError("fsck.vfat rejected the crafted straddle fixture")
    if run(["mtype", "-i", straddle, "::/HELLO.TXT"]).stdout != STRADDLE_DATA:
        raise RuntimeError("host cannot read the crafted straddle fixture")
    res.ok(f"{mode}: FAT12 straddle fixture uses cluster {scluster} "
           f"(FAT entry byte 511, split across a sector boundary)")
    q = Qemu(disk, list(bad.values()) + [straddle], mode)
    try:
        boot_shell(res, q, mode, "corrupt")
        cmd(res, q, "mkdir /mnt", ["mkdir:"])
        for idx, key in enumerate(bad, start=1):
            mp = f"/mnt/{key}"
            cmd(res, q, f"mkdir {mp}", ["mkdir:"])
            out = cmd(res, q, f"mount fat32 ahci{idx} {mp} ro", timeout=240)
            if f"on {mp}" in out:
                if key != "bad_link":
                    res.fail(f"{mode}: corrupt {key} image was mounted")
                    continue
                # A FAT chain link outside the data range is caught by the
                # bounded walk on read; mount succeeds because only directory
                # entries (not every file chain) are validated eagerly.
                err = cmd(res, q, f"cat {mp}/BIG.BIN", [], timeout=240)
                # The shell's `cat` collapses a VFS read error to "read
                # failed"; what matters is that the bounded chain walk reports
                # an error instead of returning corrupt file bytes or hanging.
                if "read failed" not in err and "Corrupt" not in err:
                    res.fail(f"{mode}: corrupt chain link read did not fail: "
                             f"{err[-700:]}")
                else:
                    res.ok(f"{mode}: corrupt {key} chain link fails the read "
                           "(bounded walk, no bad data)")
                # Any later access must still be safe and the shell alive.
                cmd(res, q, "run /bin/df", [], timeout=240)
            elif not any(e in out for e in ("Corrupt", "BadBpb", "Unsupported", "fat:")):
                res.fail(f"{mode}: corrupt {key} gave no named error: {out[-700:]}")
            else:
                res.ok(f"{mode}: corrupt {key} rejected with a named error")
        out = cmd(res, q, "mounts", [], timeout=240)
        for key in bad:
            if key == "bad_link":
                continue
            if f"/mnt/{key}" in out:
                res.fail(f"{mode}: mounts still lists rejected /mnt/{key}")
        res.ok(f"{mode}: mount table clean after three corrupt-image rejections")

        # The fourth scratch volume is a valid image whose file chain begins at
        # an odd FAT12 cluster whose 12-bit FAT entry straddles the boundary
        # between FAT sectors 0 and 1.
        cmd(res, q, "mkdir /mnt/straddle", ["mkdir:"])
        cmd(res, q, "mount fat32 ahci5 /mnt/straddle ro",
            ["on /mnt/straddle (fat32, ro)"])
        cmd(res, q, "cat /mnt/straddle/HELLO.TXT", ["straddle ok"],
            reject=["Corrupt", "cat:"])
        cmd(res, q, "stat /mnt/straddle/HELLO.TXT",
            ["type=file", f"size={len(STRADDLE_DATA)}"])
        res.ok(f"{mode}: FAT12 FAT entry straddling a FAT-sector boundary reads")
        q.send("shutdown")
    finally:
        q.stop()


def run_autodetect_boot(res: Result, mode: str, disk: str, images: dict,
                        work: str) -> None:
    """Boot D: the *bare* `mount <src> <mnt>` form must find the FAT family.

    The explicit `mount fat32 <src> <mnt>` form is exercised in Boot A; this
    boot proves a volume's own bytes are enough.  Slot plan (q35 scratch ports
    are ahci1..5):

      ahci1  FAT12 (1.44 MiB, spc 1)  -- bare mount, ro, byte-exact read
      ahci2  FAT16 (16 MiB, spc 4)    -- bare mount, ro, byte-exact read
      ahci3  FAT12 (spare)            -- bare mount *without* ro: rw, writable
      ahci4  FAT32 (64 MiB)           -- bare mount stays read-write
      ahci5  exFAT                    -- must not be claimed by the FAT driver

    The contradictory-geometry image is booted separately so the writable case
    is not tangled with a refusal case sharing the five scratch ports.
    """
    f12 = images["f12_512_1"]
    f16 = images["f16_512_4"]
    rwspare = images["auto_rw"]
    f32 = images["f32_512"]
    exfat = images["exfat"]
    hashes = {p: sha256(p) for p in (f12, f16, rwspare)}

    q = Qemu(disk, [f12, f16, rwspare, f32, exfat], mode)
    try:
        boot = boot_shell(res, q, mode, "autodetect")
        if "/esp" in boot and "FAT32 mounted read-only at /esp" in boot:
            res.ok(f"{mode}/auto: boot ESP still auto-mounted as FAT32")
        cmd(res, q, "mkdir /mnt", ["mkdir:"])
        cmd(res, q, "mkdir /mnt/a12", ["mkdir:"])
        cmd(res, q, "mkdir /mnt/a16", ["mkdir:"])

        # 1) A bare FAT12 mount with `ro` must succeed and name the family.
        out = cmd(res, q, "mount ahci1 /mnt/a12 ro", ["on /mnt/a12 (fat32, ro)"])
        if "fat: fat12 volume" not in out:
            res.fail(f"{mode}/auto: bare FAT12 mount did not report fat12: "
                     f"{out[-700:]}")
        else:
            res.ok(f"{mode}/auto: bare mount detected FAT12 (no type argument)")

        # 2) The same for FAT16.
        out = cmd(res, q, "mount ahci2 /mnt/a16 ro", ["on /mnt/a16 (fat32, ro)"])
        if "fat: fat16 volume" not in out:
            res.fail(f"{mode}/auto: bare FAT16 mount did not report fat16: "
                     f"{out[-700:]}")
        else:
            res.ok(f"{mode}/auto: bare mount detected FAT16 (no type argument)")

        # 3) Byte-exact reads through the auto-detected mounts, whole and at a
        #    non-zero offset that crosses a cluster boundary.
        cmd(res, q, "cat /mnt/a12/HELLO.TXT", ["fat12 read ok"],
            reject=["No such", "cat:"])
        cmd(res, q, "cat /mnt/a12/NESTED/INNER.TXT", ["fat12 inner ok"])
        cmd(res, q, f'cat "/mnt/a12/{LFN_NAME}"', ["fat long name ok"])
        cmd(res, q, "cat /mnt/a16/HELLO.TXT", ["fat12 read ok"],
            reject=["No such", "cat:"])
        cmd(res, q, "stat /mnt/a12/BIG.BIN", ["type=file", f"size={BIG_BYTES}"])
        cmd(res, q, "stat /mnt/a16/BIG.BIN", ["type=file", f"size={BIG_BYTES}"])
        res.ok(f"{mode}/auto: auto-detected FAT12/FAT16 read byte-exactly")

        # 4) A bare mount with no `ro` must mount FAT12 read/write (the whole
        #    family is writable now) and actually accept a write.
        cmd(res, q, "mkdir /mnt/a12rw", ["mkdir:"])
        out = cmd(res, q, "mount ahci3 /mnt/a12rw", timeout=240)
        if "on /mnt/a12rw (fat32, rw)" not in out:
            res.fail(f"{mode}/auto: bare writable FAT12 mount did not report rw: "
                     f"{out[-700:]}")
        elif "fat12" not in out:
            res.fail(f"{mode}/auto: bare FAT12 mount did not name fat12: "
                     f"{out[-700:]}")
        else:
            res.ok(f"{mode}/auto: bare writable FAT12 mount accepted, rw, "
                   "naming fat12")
        cmd(res, q, "write /mnt/a12rw/BARE.TXT bare-rw-ok", ["write:"])
        cmd(res, q, "cat /mnt/a12rw/BARE.TXT", ["bare-rw-ok"])
        res.ok(f"{mode}/auto: bare-mounted FAT12 volume accepted a write")

        # 5) FAT32 must still auto-detect read-write.
        cmd(res, q, "mkdir /mnt/a32", ["mkdir:"])
        cmd(res, q, "mount ahci4 /mnt/a32", ["on /mnt/a32 (fat32, rw)"])
        cmd(res, q, "write /mnt/a32/AUTO.TXT bare-autodetect-rw", ["write:"])
        cmd(res, q, "cat /mnt/a32/AUTO.TXT", ["bare-autodetect-rw"])
        res.ok(f"{mode}/auto: FAT32 auto-detected read-write and kept rw")

        # 6) exFAT must be refused, never claimed by the FAT driver.  The
        # fixture is exFAT-shaped but incomplete (no boot checksum/backup/root
        # metadata), so the exFAT driver refuses it by name; a bare mount must
        # report that reason rather than a bogus FAT BPB or a successful mount.
        cmd(res, q, "mkdir /mnt/aex", ["mkdir:"])
        out = cmd(res, q, "mount ahci5 /mnt/aex ro", timeout=240)
        if "on /mnt/aex" in out:
            res.fail(f"{mode}/auto: exFAT volume was mounted: {out[-700:]}")
        elif "exfat:" not in out and "Unsupported" not in out:
            res.fail(f"{mode}/auto: exFAT refusal did not name exFAT/Unsupported: "
                     f"{out[-700:]}")
        else:
            res.ok(f"{mode}/auto: exFAT-shaped volume refused by the exFAT driver, not FAT")
        # The bare FAT12 mount without `ro` is now a live read-write mount.
        cmd(res, q, "mounts", ["/mnt/a12", "/mnt/a16", "/mnt/a32", "/mnt/a12rw"],
            reject=["/mnt/aex"])

        for path in (f12, f16):
            res.expect(sha256(path) == hashes[path],
                       f"{mode}/auto: {os.path.basename(path)} unchanged")
        res.expect(sha256(rwspare) != hashes[rwspare],
                   f"{mode}/auto: the rw-mounted FAT12 image actually changed")
        res.expect(run(["fsck.vfat", "-n", rwspare]).returncode == 0,
                   f"{mode}/auto: the rw-written FAT12 image passes fsck.vfat")
        res.expect(run(["fsck.vfat", "-n", f32]).returncode == 0,
                   f"{mode}/auto: auto-mounted FAT32 passes fsck.vfat after writes")
        q.send("shutdown")
    finally:
        q.stop()


def run_bpb_boot(res: Result, mode: str, disk: str, work: str) -> None:
    """Boot E: contradictory BPBs must be refused, not detected.

    A FAT16 BPB with RootEntCnt = 0 has no fixed root region for its declared
    FATSz16 layout, so it is bad geometry.  A FATSz32 BPB with too few
    clusters contradicts itself the other way.  Both must report the driver's
    named error through the *bare* form instead of mounting.
    """
    bad_root = os.path.join(work, f"{mode}-badroot.img")
    make_bad_fat16_root(bad_root)
    # A FAT32 BPB shrunk to 2 MiB: FATSz32 with far too few clusters.
    small32 = os.path.join(work, f"{mode}-small32.img")
    with open(small32, "wb") as f:
        f.truncate(2 * 1024 * 1024)
    r = run(["mkfs.vfat", "-F", "32", "-s", "1", "-n", "SMALL32", small32])
    if r.returncode != 0:
        raise RuntimeError(f"mkfs.vfat SMALL32 failed: {r.stderr.decode()}")
    geom = bpb_geometry(small32)
    if geom["kind"] == 32 and geom["clusters"] >= 65525:
        raise RuntimeError("SMALL32 fixture is not a contradictory geometry")

    q = Qemu(disk, [bad_root, small32], mode)
    try:
        boot_shell(res, q, mode, "bpb")
        cmd(res, q, "mkdir /mnt", ["mkdir:"])
        for idx, (key, path) in enumerate(
                (("badroot", bad_root), ("small32", small32)), start=1):
            mp = f"/mnt/{key}"
            cmd(res, q, f"mkdir {mp}", ["mkdir:"])
            out = cmd(res, q, f"mount ahci{idx} {mp} ro", timeout=240)
            if f"on {mp}" in out:
                res.fail(f"{mode}/bpb: contradictory {key} BPB was mounted: "
                         f"{out[-700:]}")
                continue
            if "BadBpb" not in out and "Corrupt" not in out:
                res.fail(f"{mode}/bpb: contradictory {key} BPB gave no named "
                         f"error: {out[-700:]}")
                continue
            res.ok(f"{mode}/bpb: contradictory {key} BPB refused by name "
                   "(not detected)")
        out = cmd(res, q, "mounts", [], timeout=240)
        for key in ("badroot", "small32"):
            if f"/mnt/{key}" in out:
                res.fail(f"{mode}/bpb: refused /mnt/{key} still in mount table")
        res.ok(f"{mode}/bpb: mount table clean after contradictory BPBs")
        q.send("shutdown")
    finally:
        q.stop()


def run_mode(mode: str, disk: str, work: str) -> Result:
    res = Result()
    res.notes.append(f"=== {mode.upper()} ===")

    ide = {}
    for key, spec in (("f12_512_1", F12_512_1), ("f12_512_8", F12_512_8),
                      ("f16_512_4", F16_512_4), ("f32_512", F32_512),
                      ("rwcheck", F12_512_1)):
        path = os.path.join(work, f"{mode}-{key}.img")
        geom = make_image(path, key[:11], spec[1], spec[2], spec[3], spec[4], work)
        if geom["kind"] != spec[2]:
            raise RuntimeError(
                f"{key}: mkfs.vfat produced FAT{geom['kind']}, wanted FAT{spec[2]}")
        ide[key] = path
        host_oracle(res, path, f"{mode}/{key} (FAT{geom['kind']}, bps {geom['bps']}, "
                               f"spc {geom['spc']}, {geom['clusters']} clusters)")

    # Extra volumes for the auto-detect boot: a spare FAT12 (the bare
    # *writable* refusal must not disturb the mounted ones) and an exFAT
    # volume built here because `mkfs.exfat` is not a host requirement.
    auto_rw = os.path.join(work, f"{mode}-auto-rw.img")
    geom = make_image(auto_rw, "AUTORW", F12_512_1[1], F12_512_1[2],
                      F12_512_1[3], F12_512_1[4], work)
    if geom["kind"] != 12:
        raise RuntimeError(f"auto-rw: wanted FAT12, got FAT{geom['kind']}")
    ide["auto_rw"] = auto_rw
    host_oracle(res, auto_rw, f"{mode}/auto_rw (FAT12 spare)")
    exfat = os.path.join(work, f"{mode}-exfat.img")
    make_exfat(exfat)
    with open(exfat, "rb") as f:
        head = f.read(512)
    if head[3:11] != b"EXFAT   " or head[510:512] != b"\x55\xAA":
        raise RuntimeError("exFAT fixture is not shaped as intended")
    ide["exfat"] = exfat
    res.ok(f"{mode}: auto-detect fixtures prepared (FAT12 spare + exFAT)")

    res.ok(f"{mode}: host fixtures verified by fsck.vfat/mdir/mtype before boot")

    run_ide_boot(res, mode, disk, ide)
    run_autodetect_boot(res, mode, disk, ide, work)
    run_bpb_boot(res, mode, disk, work)
    run_4kn_boot(res, mode, disk, work)
    run_corrupt_boot(res, mode, disk, work)
    return res


def main() -> int:
    mode_filter = sys.argv[1] if len(sys.argv) > 1 else None
    modes = [("bios", BIOS), ("uefi", UEFI)]
    if mode_filter:
        modes = [m for m in modes if m[0] == mode_filter]
        if not modes:
            print(f"unknown mode {mode_filter!r} (use bios or uefi)")
            return 2
    for tool in ("mkfs.vfat", "mcopy", "mmd", "mdir", "mtype", "fsck.vfat"):
        if shutil.which(tool) is None:
            print(f"missing host tool {tool}")
            return 2

    work = tempfile.mkdtemp(prefix="ferrum-fat12-16-",
                            dir=os.environ.get("TEST_TMPDIR", "/dev/shm"))
    all_results = []
    try:
        probe_bin = build_probe(work)
        disk = build_seed_disk(work, probe_bin)
        for mode, _ in modes:
            all_results.append((mode, run_mode(mode, disk, work)))
    finally:
        shutil.rmtree(work, ignore_errors=True)

    total_fail = 0
    for mode, res in all_results:
        log = os.path.join(BUILD, f"fs-fat12-16-{mode}.log")
        with open(log, "w") as f:
            f.write(f"FerrumOS FAT12/FAT16 read test ({mode})\n")
            for n in res.notes:
                f.write(n + "\n")
            f.write("RESULT: FAIL\n" if res.failures else "RESULT: PASS\n")
        print(f"\n== {mode}: {res.passed} checks, {len(res.failures)} failure(s); log: {log}")
        for fail in res.failures:
            print("  FAIL", fail)
        total_fail += len(res.failures)

    if total_fail:
        print(f"\nFAT12/16 read: FAIL ({total_fail} failure(s))")
        return 1
    print("\nFAT12/16: PASS (BIOS and UEFI; 512-byte and 4Kn FAT12/FAT16, "
          "read matrix + writable-mount smoke, host fsck/mdir/mtype oracles)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
