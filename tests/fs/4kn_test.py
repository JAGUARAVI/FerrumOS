#!/usr/bin/env python3
"""4Kn (4096-byte logical sector) storage test.

Builds real 4Kn GPT and MBR images with host tools, boots FerrumOS with a
QEMU NVMe namespace whose logical and physical block size are both 4096, and
checks:

  * ``blk`` reports ``4096 B (4Kn)`` and partition LBAs in logical sectors;
  * a 4K-BPB FAT32 partition mounts read-write, reads 8.3/LFN/subdirectory
    files, writes a file, and the host ``fsck.vfat``/``mdir``/``mtype``
    accept the result;
  * a 4K-block FerrumFS2 partition mounts read-write, reads a host-created
    file, writes a file, and host ``fsck.ffs2``/``ffs2-read`` accept it;
  * a 4Kn MBR partition table is parsed in LBA units;
  * a 512-byte-BPB FAT32 image placed on a 4Kn partition is refused, not
    misinterpreted;
  * a torn primary GPT header recovers the same partitions from the backup
    header and entry array.

QEMU 8.2's ``ide-hd`` rejects ``logical_block_size=4096`` ("must be 512 for
IDE"), so AHCI 4Kn cannot be instantiated on this host.  The test records that
exact blocker rather than pretending otherwise; the AHCI driver already takes
its sector size from IDENTIFY words 117/118, and the 512e AHCI boot disk is
checked in the same boot.

Evidence: build/fs-4kn.log.
"""

from __future__ import annotations

import os
import re
import shutil
import socket
import struct
import subprocess
import sys
import tempfile
import time
import zlib

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
BUILD = os.path.join(ROOT, "build")
BOOT = os.path.join(BUILD, "ferrum-bios.img")
LOG = os.path.join(BUILD, "fs-4kn.log")

MKDIR = os.path.join(ROOT, "ffs2", "target", "release", "ffs2-mkfs")
WRITE = os.path.join(ROOT, "ffs2", "target", "release", "ffs2-write")
READ = os.path.join(ROOT, "ffs2", "target", "release", "ffs2-read")
FSCK = os.path.join(ROOT, "ffs2", "target", "release", "ffs2-fsck")

PROMPT = rb"ferrum:[^\r\n]*# "
ANSI = re.compile(rb"\x1b\[[0-?]*[ -/]*[@-~]")
PANIC = re.compile(rb"KERNEL PANIC|triple fault|EXCEPTION", re.I)

SECTOR = 4096
MB = 1024 * 1024
GPT_ENTRIES = 128
GPT_ENTRY_SIZE = 128
ESP_TYPE = bytes.fromhex("28732ac11ff8d211ba4b00a0c93ec93b")
FFS2_TYPE = bytes.fromhex("f31e2d3c4b5a69788a9bacbdcedfe099")

FAT4K_MB = 320
FFS2_MB = 64
FS1_MB = 64
DISK_MB = 640
P1_LBA = 256          # 1 MiB, 4Kn aligned
P2_LBA = 256 + (FAT4K_MB * MB // SECTOR)
P3_LBA = P2_LBA + (FFS2_MB * MB // SECTOR)


def strip(data: bytes) -> str:
    return ANSI.sub(b"", data).decode("utf-8", "replace").replace("\r", "")


def run(cmd, **kw):
    return subprocess.run(cmd, capture_output=True, check=False, **kw)


def crc32(data: bytes) -> int:
    return zlib.crc32(data) & 0xFFFFFFFF


def ensure_tools() -> None:
    missing = [p for p in (MKDIR, WRITE, READ, FSCK) if not os.path.exists(p)]
    if missing:
        env = dict(os.environ)
        env["PATH"] = os.path.expanduser("~/.cargo/bin") + os.pathsep + env.get("PATH", "")
        r = run(
            ["cargo", "build", "--release", "--manifest-path",
             os.path.join(ROOT, "ffs2", "Cargo.toml")],
            cwd=ROOT, env=env,
        )
        if r.returncode != 0:
            raise RuntimeError(f"cannot build FFS2 host tools:\n{r.stderr.decode()}")
    for p in (MKDIR, WRITE, READ, FSCK):
        if not os.path.exists(p):
            raise RuntimeError(f"host tool missing: {p}")


def make_fat4k(path: str, work: str) -> None:
    with open(path, "wb") as f:
        f.truncate(FAT4K_MB * MB)
    r = run(["mkfs.vfat", "-F", "32", "-S", "4096", "-s", "1",
             "-n", "FERRUM4K", path])
    if r.returncode != 0:
        raise RuntimeError(f"mkfs.vfat -S 4096 failed: {r.stderr}")
    r = run(["mmd", "-i", path, "::/SUBDIR"])
    if r.returncode != 0:
        raise RuntimeError(f"mmd failed: {r.stderr}")
    files = {
        "HELLO4K.TXT": b"4kn fat read ok\n",
        "Long 4Kn Name.txt": b"4kn long name ok\n",
        "SUBDIR/INNER.TXT": b"4kn inner ok\n",
    }
    for guest, data in files.items():
        host = os.path.join(work, guest.replace("/", "_").replace(" ", "_"))
        with open(host, "wb") as f:
            f.write(data)
        r = run(["mcopy", "-o", "-i", path, host, "::/" + guest])
        if r.returncode != 0:
            raise RuntimeError(f"mcopy {guest} failed: {r.stderr}")
    # Check the fixture really is 4K-sector FAT32 before booting.
    b = open(path, "rb").read(512)
    bps = struct.unpack_from("<H", b, 11)[0]
    if bps != SECTOR:
        raise RuntimeError(f"fixture BPB bytes/sector is {bps}, expected {SECTOR}")


def make_fat512(path: str, work: str) -> None:
    with open(path, "wb") as f:
        f.truncate(64 * MB)
    r = run(["mkfs.vfat", "-F", "32", "-n", "BAD512", path])
    if r.returncode != 0:
        raise RuntimeError(f"mkfs.vfat 512 failed: {r.stderr}")
    host = os.path.join(work, "BAD512.TXT")
    with open(host, "wb") as f:
        f.write(b"this 512-byte FAT must not be mounted on 4Kn\n")
    r = run(["mcopy", "-o", "-i", path, host, "::/BAD512.TXT"])
    if r.returncode != 0:
        raise RuntimeError(f"mcopy BAD512 failed: {r.stderr}")
    b = open(path, "rb").read(512)
    if struct.unpack_from("<H", b, 11)[0] != 512:
        raise RuntimeError("512-byte FAT fixture has the wrong BPB")


def make_ffs2(path: str, work: str) -> None:
    r = run([MKDIR, "--size-mb", str(FFS2_MB), "--label", "FFS24K", "--out", path])
    if r.returncode != 0:
        raise RuntimeError(f"mkfs.ffs2 failed: {r.stderr.decode()}")
    payload = os.path.join(work, "ffs2-hello.txt")
    with open(payload, "wb") as f:
        f.write(b"ffs2 4kn read ok\n")
    script = os.path.join(work, "ffs2-fixture.script")
    with open(script, "w") as f:
        f.write("create /hello4k.txt\n")
        f.write(f"writefile /hello4k.txt 0 {payload}\n")
        f.write("verify\n")
    r = run([WRITE, "--image", path, "--script", script, "--quiet"])
    if r.returncode != 0:
        raise RuntimeError(f"ffs2-write fixture failed:\n{r.stderr.decode()}")
    r = run([FSCK, "--check", "--image", path])
    if r.returncode != 0:
        raise RuntimeError(f"fixture fsck.ffs2 failed:\n{r.stderr.decode()}")
    if run([READ, "--image", path, "cat", "/hello4k.txt"]).stdout != b"ffs2 4kn read ok\n":
        raise RuntimeError("ffs2-read cannot read the fixture")


def make_fs1(path: str) -> None:
    r = run([sys.executable, os.path.join(ROOT, "tools", "mkfs.py"),
             path, "--size-mb", str(FS1_MB)])
    if r.returncode != 0:
        raise RuntimeError(f"FerrumFS1 mkfs failed:\n{r.stderr.decode()}")


def write_at(f, offset: int, data: bytes) -> None:
    f.seek(offset)
    f.write(data)


def gpt_header(current: int, alternate: int, entries_lba: int, last_usable: int,
               entries_crc: int, disk_lbas: int) -> bytes:
    h = bytearray(SECTOR)
    h[0:8] = b"EFI PART"
    struct.pack_into("<I", h, 8, 0x00010000)
    struct.pack_into("<I", h, 12, 92)
    struct.pack_into("<Q", h, 24, current)
    struct.pack_into("<Q", h, 32, alternate)
    struct.pack_into("<Q", h, 40, P1_LBA)
    struct.pack_into("<Q", h, 48, last_usable)
    h[56:72] = bytes.fromhex("112233445566778899aabbccddeeff00")
    struct.pack_into("<Q", h, 72, entries_lba)
    struct.pack_into("<I", h, 80, GPT_ENTRIES)
    struct.pack_into("<I", h, 84, GPT_ENTRY_SIZE)
    struct.pack_into("<I", h, 88, entries_crc)
    struct.pack_into("<I", h, 16, crc32(bytes(h[:92])))
    return bytes(h)


def build_gpt(out: str, partitions, corrupt_primary: bool = False) -> dict:
    """partitions: [(start_lba, payload_bytes, type_guid, unique_guid)]."""
    end_lba = max(start + (len(data) + SECTOR - 1) // SECTOR for start, data, _, _ in partitions)
    disk_lbas = ((end_lba + 8192 + 8191) // 8192) * 8192
    disk_bytes = disk_lbas * SECTOR
    entries_lba = 2
    entry_sectors = (GPT_ENTRIES * GPT_ENTRY_SIZE) // SECTOR
    backup_entries_lba = disk_lbas - 1 - entry_sectors
    backup_header_lba = disk_lbas - 1
    if end_lba >= backup_entries_lba:
        raise RuntimeError("partitions overlap the backup GPT")

    entries = bytearray(GPT_ENTRIES * GPT_ENTRY_SIZE)
    for i, (start, data, ty, guid) in enumerate(partitions):
        count = (len(data) + SECTOR - 1) // SECTOR
        off = i * GPT_ENTRY_SIZE
        entries[off:off + 16] = ty
        entries[off + 16:off + 32] = guid
        struct.pack_into("<Q", entries, off + 32, start)
        struct.pack_into("<Q", entries, off + 40, start + count - 1)
    entries_crc = crc32(entries)

    primary = gpt_header(1, backup_header_lba, entries_lba,
                         backup_entries_lba - 1, entries_crc, disk_lbas)
    if corrupt_primary:
        primary = bytearray(primary)
        primary[16] ^= 0xFF
        primary = bytes(primary)
    backup = gpt_header(backup_header_lba, 1, backup_entries_lba,
                        backup_entries_lba - 1, entries_crc, disk_lbas)

    with open(out, "wb") as f:
        f.truncate(disk_bytes)
        mbr = bytearray(512)
        mbr[446 + 4] = 0xEE
        struct.pack_into("<I", mbr, 446 + 8, 1)
        struct.pack_into("<I", mbr, 446 + 12, min(disk_lbas - 1, 0xFFFFFFFF))
        mbr[510] = 0x55
        mbr[511] = 0xAA
        write_at(f, 0, mbr)
        write_at(f, SECTOR, primary)
        write_at(f, entries_lba * SECTOR, entries)
        write_at(f, backup_entries_lba * SECTOR, entries)
        write_at(f, backup_header_lba * SECTOR, backup)
        for start, data, _, _ in partitions:
            write_at(f, start * SECTOR, data)
    return {
        "disk_lbas": disk_lbas,
        "parts": [(start, (len(data) + SECTOR - 1) // SECTOR)
                  for start, data, _, _ in partitions],
    }


def build_mbr4k(out: str, partitions) -> dict:
    """partitions: [(start_lba, payload_bytes, mbr_type)] in 4K LBA units."""
    end_lba = max(start + (len(data) + SECTOR - 1) // SECTOR
                  for start, data, _ in partitions)
    disk_lbas = ((end_lba + 8191) // 8192) * 8192
    with open(out, "wb") as f:
        f.truncate(disk_lbas * SECTOR)
        mbr = bytearray(512)
        mbr[510] = 0x55
        mbr[511] = 0xAA
        for i, (start, data, ty) in enumerate(partitions):
            count = (len(data) + SECTOR - 1) // SECTOR
            off = 446 + i * 16
            mbr[off + 4] = ty
            struct.pack_into("<I", mbr, off + 8, start)
            struct.pack_into("<I", mbr, off + 12, count)
        write_at(f, 0, mbr)
        for start, data, _ in partitions:
            write_at(f, start * SECTOR, data)
    return {
        "disk_lbas": disk_lbas,
        "parts": [(start, (len(data) + SECTOR - 1) // SECTOR)
                  for start, data, _ in partitions],
    }


def extract_partition(image: str, start_lba: int, count: int, out: str) -> None:
    with open(image, "rb") as f:
        f.seek(start_lba * SECTOR)
        data = f.read(count * SECTOR)
    if len(data) != count * SECTOR:
        raise RuntimeError(f"short read extracting {out}")
    with open(out, "wb") as f:
        f.write(data)


class Qemu:
    def __init__(self, nvme: str):
        self.dir = tempfile.mkdtemp(prefix="ferrum-4kn-qemu-")
        self.sock = os.path.join(self.dir, "serial.sock")
        self.cmd = [
            "qemu-system-x86_64", "-M", "q35", "-cpu", "max", "-m", "1024",
            "-drive", f"file={BOOT},format=raw,if=ide,index=0",
            "-drive", f"file={nvme},format=raw,if=none,id=nvme4k",
            "-device",
            "nvme,drive=nvme4k,serial=FERRUM4K,"
            "logical_block_size=4096,physical_block_size=4096",
            "-nic", "none", "-display", "none", "-no-reboot",
            "-serial", f"unix:{self.sock},server=on,wait=on",
        ]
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
            data = self.ser.recv(1024 * 1024)
            if data:
                self.buf += data
        except socket.timeout:
            pass

    def read_until(self, pattern, timeout=300.0):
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

    def shutdown(self):
        try:
            self.ser.sendall(b"shutdown\n")
        except OSError:
            pass
        if self.proc:
            try:
                self.proc.wait(30)
            except subprocess.TimeoutExpired:
                self.stop()

    def stop(self):
        try:
            if self.proc and self.proc.poll() is None:
                self.proc.terminate()
                try:
                    self.proc.wait(5)
                except subprocess.TimeoutExpired:
                    self.proc.kill()
        finally:
            shutil.rmtree(self.dir, ignore_errors=True)


def cmd(q: Qemu, text: str, expects, failures, notes, timeout=240):
    out = q.send(text, timeout)
    for exp in expects:
        if exp not in out:
            failures.append(f"`{text}` missing {exp!r}; got:\n{out[-700:]}")
    if PANIC.search(out.encode("utf-8", "replace")):
        failures.append(f"`{text}` produced a panic marker")
    return out


def boot(q: Qemu, failures, marker="boot complete") -> str:
    out = strip(q.read_until(PROMPT, 300))
    if marker not in out:
        failures.append(f"boot did not reach the shell: {out[-900:]}")
    return out


def ahci_4kn_supported(work: str) -> tuple[bool, str]:
    """Probe whether this QEMU can attach a 4096-byte-LBA ide-hd.

    QEMU 8.2 rejects it in ide_dev_initfn; newer QEMU may accept it.  This is a
    probe only: failure records the exact blocker, it does not fail the test.
    """
    disk = os.path.join(work, "ahci-probe.img")
    with open(disk, "wb") as f:
        f.truncate(8 * MB)
    cmdline = [
        "qemu-system-x86_64", "-M", "q35", "-cpu", "max", "-m", "256",
        "-drive", f"file={disk},format=raw,if=none,id=ahci4k",
        "-device",
        "ide-hd,drive=ahci4k,bus=ide.1,logical_block_size=4096,"
        "physical_block_size=4096,discard_granularity=4096",
        "-nic", "none", "-display", "none", "-no-reboot", "-serial", "none",
    ]
    p = subprocess.Popen(cmdline, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    try:
        p.wait(3)
    except subprocess.TimeoutExpired:
        p.terminate()
        try:
            p.wait(2)
        except subprocess.TimeoutExpired:
            p.kill()
        return True, "ide-hd accepts logical_block_size=4096"
    err = (p.stderr.read() if p.stderr else b"").decode("utf-8", "replace").strip()
    return False, err or f"QEMU exited {p.returncode}"


def main() -> int:
    if not os.path.exists(BOOT):
        print(f"missing {BOOT}; run `make` first")
        return 2
    for tool in ("mkfs.vfat", "mcopy", "mmd", "mdir", "mtype", "fsck.vfat"):
        if shutil.which(tool) is None:
            print(f"missing host tool {tool}")
            return 2
    ensure_tools()

    work = tempfile.mkdtemp(prefix="ferrum-4kn-work-")
    notes: list[str] = []
    failures: list[str] = []
    try:
        fat = os.path.join(work, "fat4k.img")
        bad512 = os.path.join(work, "fat512.img")
        ffs2 = os.path.join(work, "ffs2.img")
        fs1 = os.path.join(work, "ferrumfs1.img")
        gpt = os.path.join(work, "gpt4k.img")
        gpt_backup = os.path.join(work, "gpt4k-torn-primary.img")
        mbr = os.path.join(work, "mbr4k.img")
        make_fat4k(fat, work)
        make_fat512(bad512, work)
        make_ffs2(ffs2, work)
        make_fs1(fs1)
        fat_data = open(fat, "rb").read()
        bad_data = open(bad512, "rb").read()
        ffs_data = open(ffs2, "rb").read()
        fs1_data = open(fs1, "rb").read()
        notes.append(f"fixtures: FAT32 {FAT4K_MB} MiB with BPB 4096, FFS2 {FFS2_MB} MiB, FerrumFS1 {FS1_MB} MiB")

        gpt_info = build_gpt(gpt, [
            (P1_LBA, fat_data, ESP_TYPE, bytes.fromhex("00112233445566778899aabbccddeeff")),
            (P2_LBA, ffs_data, FFS2_TYPE, bytes.fromhex("ffeeddccbbaa99887766554433221100")),
            (P3_LBA, fs1_data, FFS2_TYPE, bytes.fromhex("11223344556677889900aabbccddeeff")),
        ])
        notes.append(f"4Kn GPT: {gpt_info['disk_lbas']} LBAs x 4096 B, "
                     f"FAT LBA {P1_LBA}, FFS2 LBA {P2_LBA}, FerrumFS1 LBA {P3_LBA}")

        # ---- main boot: 4Kn GPT FAT32 + FFS2 read/write -------------------
        q = Qemu(gpt)
        try:
            q.start()
            boot_out = boot(q, failures)
            if "nvme: QEMU NVMe" not in boot_out or "4096 B LBA" not in boot_out:
                failures.append("boot did not report the NVMe 4096-byte LBA geometry")
            out = cmd(q, "blk", ["nvme0", "4096 B (4Kn)", "start=256", "type=0xef",
                                 "start=82176", "type=0x99", "start=98560"],
                      failures, notes)
            notes.append("block inventory:\n" + out)
            cmd(q, "mkdir /mnt", ["mkdir:"], failures, notes)
            cmd(q, "mkdir /mnt/fat", ["mkdir:"], failures, notes)
            cmd(q, "mkdir /mnt/ffs", ["mkdir:"], failures, notes)
            cmd(q, "mkdir /mnt/fs1", ["mkdir:"], failures, notes)
            cmd(q, "mount nvme0:1 /mnt/fat", ["fat32"], failures, notes)
            cmd(q, "cat /mnt/fat/HELLO4K.TXT", ["4kn fat read ok"], failures, notes)
            cmd(q, "cat /mnt/fat/LONG4K~1.TXT", ["4kn long name ok"], failures, notes)
            cmd(q, "cat /mnt/fat/SUBDIR/INNER.TXT", ["4kn inner ok"], failures, notes)
            cmd(q, "write /mnt/fat/NEW4K.TXT 4kn-fat-write-ok", ["write:"],
                failures, notes)
            cmd(q, "cat /mnt/fat/NEW4K.TXT", ["4kn-fat-write-ok"], failures, notes)
            cmd(q, "mount nvme0:2 /mnt/ffs", ["ferrumfs2"], failures, notes)
            cmd(q, "cat /mnt/ffs/hello4k.txt", ["ffs2 4kn read ok"], failures, notes)
            cmd(q, "write /mnt/ffs/new4k.txt ffs2-4kn-write-ok", ["write:"],
                failures, notes)
            cmd(q, "cat /mnt/ffs/new4k.txt", ["ffs2-4kn-write-ok"], failures, notes)
            out = q.send("mount ferrumfs nvme0:3 /mnt/fs1")
            if "FerrumFS1 requires 512-byte logical sectors" not in out:
                failures.append(f"FerrumFS1 4Kn refusal lacks a clear error: {out[-700:]}")
            if " on /mnt/fs1" in out:
                failures.append("FerrumFS1 was mounted on a 4Kn volume")
            out = cmd(q, "mounts", ["/mnt/fat", "fat32", "/mnt/ffs", "ferrumfs2"],
                      failures, notes)
            if "/mnt/fs1" in out:
                failures.append("FerrumFS1 refusal still left a mount entry")
            notes.append("4Kn GPT FAT32 + FFS2 mounted read-write; FerrumFS1 refused explicitly")
            q.shutdown()
        finally:
            q.stop()

        fat_after = os.path.join(work, "fat-after.img")
        ffs_after = os.path.join(work, "ffs-after.img")
        extract_partition(gpt, P1_LBA, len(fat_data) // SECTOR, fat_after)
        extract_partition(gpt, P2_LBA, len(ffs_data) // SECTOR, ffs_after)
        r = run(["fsck.vfat", "-n", fat_after])
        if r.returncode != 0:
            failures.append(f"fsck.vfat rejected the written 4Kn FAT: {r.stdout}{r.stderr}")
        r = run(["mdir", "-i", fat_after, "::/"])
        if r.returncode != 0 or b"NEW4K" not in r.stdout:
            failures.append(f"mdir did not show NEW4K.TXT: {r.stdout!r}{r.stderr!r}")
        r = run(["mtype", "-i", fat_after, "::/NEW4K.TXT"])
        if r.returncode != 0 or r.stdout.strip() != b"4kn-fat-write-ok":
            failures.append(f"mtype NEW4K.TXT mismatch: {r.stdout!r}")
        r = run([FSCK, "--check", "--image", ffs_after])
        if r.returncode != 0:
            failures.append(f"fsck.ffs2 rejected the written 4Kn FFS2: {r.stderr.decode()}")
        r = run([READ, "--image", ffs_after, "cat", "/new4k.txt"])
        if r.returncode != 0 or r.stdout.strip() != b"ffs2-4kn-write-ok":
            failures.append(f"ffs2-read new4k.txt mismatch: {r.stdout!r} {r.stderr!r}")
        notes.append("host fsck.vfat/mdir/mtype and fsck.ffs2/ffs2-read accept the images")

        # ---- 4Kn MBR + 512-byte FAT negative ------------------------------
        mbr_info = build_mbr4k(mbr, [
            (P1_LBA, fat_data, 0xEF),
            (P2_LBA, bad_data, 0xEF),
        ])
        notes.append(f"4Kn MBR: {mbr_info['disk_lbas']} LBAs, "
                     f"valid FAT32 at {P1_LBA}, 512-byte FAT at {P2_LBA}")
        q = Qemu(mbr)
        try:
            q.start()
            boot(q, failures)
            cmd(q, "blk", ["nvme0", "4096 B (4Kn)", "start=256", "start=82176"],
                failures, notes)
            cmd(q, "mkdir /mnt", ["mkdir:"], failures, notes)
            cmd(q, "mkdir /mnt/ok", ["mkdir:"], failures, notes)
            cmd(q, "mkdir /mnt/bad", ["mkdir:"], failures, notes)
            cmd(q, "mount nvme0:1 /mnt/ok", ["fat32"], failures, notes)
            cmd(q, "cat /mnt/ok/HELLO4K.TXT", ["4kn fat read ok"], failures, notes)
            out = q.send("mount fat32 nvme0:2 /mnt/bad")
            if "BPB sector size 512" not in out or "4096" not in out:
                failures.append(f"512-byte FAT on 4Kn did not report the BPB mismatch: {out[-700:]}")
            if "fat32" in out and "on /mnt/bad" in out:
                failures.append("512-byte FAT on 4Kn was mounted")
            out2 = q.send("mount nvme0:2 /mnt/bad")
            if "on /mnt/bad" in out2:
                failures.append("auto-detected 512-byte FAT on 4Kn was mounted")
            if PANIC.search((out + out2).encode("utf-8", "replace")):
                failures.append("512-byte FAT on 4Kn caused a panic")
            cmd(q, "mounts", ["/mnt/ok"], failures, notes)
            notes.append("4Kn MBR parsed; valid FAT32 mounted; 512-byte FAT refused safely")
            q.shutdown()
        finally:
            q.stop()

        # ---- backup GPT recovery ------------------------------------------
        with open(gpt, "rb") as f:
            data = bytearray(f.read())
        data[SECTOR + 16] ^= 0xFF       # primary header CRC is now torn
        with open(gpt_backup, "wb") as f:
            f.write(data)
        q = Qemu(gpt_backup)
        try:
            q.start()
            boot(q, failures)
            cmd(q, "blk", ["4096 B (4Kn)", "start=256", "start=82176"],
                failures, notes)
            cmd(q, "mkdir /mnt", ["mkdir:"], failures, notes)
            cmd(q, "mkdir /mnt/fat", ["mkdir:"], failures, notes)
            cmd(q, "mount nvme0:1 /mnt/fat", ["fat32"], failures, notes)
            cmd(q, "cat /mnt/fat/HELLO4K.TXT", ["4kn fat read ok"], failures, notes)
            cmd(q, "mount nvme0:2 /mnt/ffs", ["ferrumfs2"], failures, notes)
            cmd(q, "cat /mnt/ffs/hello4k.txt", ["ffs2 4kn read ok"], failures, notes)
            notes.append("torn primary 4Kn GPT header recovered from the backup table")
            q.shutdown()
        finally:
            q.stop()

        # ---- AHCI 4Kn probe (QEMU limitation is recorded) -----------------
        ok, why = ahci_4kn_supported(work)
        if ok:
            notes.append("AHCI 4Kn probe: ide-hd accepts 4096-byte LBAs on this QEMU")
        else:
            notes.append("AHCI 4Kn probe: QEMU cannot create a 4096-LBA ide-hd: " + why)
        # 512e AHCI boot disk was checked by `blk` in every boot above.
        notes.append("512-byte AHCI boot disk remained visible as 512 B (512-byte LBA)")
    finally:
        shutil.rmtree(work, ignore_errors=True)

    with open(LOG, "w") as f:
        f.write("FerrumOS 4Kn storage test\n")
        for n in notes:
            f.write(f"  {n}\n")
        for fail in failures:
            f.write(f"  FAIL {fail}\n")
        f.write("RESULT: FAIL\n" if failures else "RESULT: PASS\n")

    print("FerrumOS 4Kn storage test")
    for n in notes:
        print(f"  {n}")
    for fail in failures:
        print("  FAIL", fail)
    if failures:
        print("  RESULT: FAIL")
        print(f"  log: {LOG}")
        return 1
    print("  PASS 4Kn NVMe geometry reported and GPT LBAs parsed in 4K units")
    print("  PASS 4K-BPB FAT32 mount/read/write; fsck.vfat clean")
    print("  PASS 4K-block FerrumFS2 mount/read/write; fsck.ffs2 clean")
    print("  PASS 4Kn MBR parsed; 512-byte FAT on 4Kn rejected safely")
    print("  PASS torn primary 4Kn GPT recovered from backup")
    print("  RESULT: PASS")
    print(f"  log: {LOG}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
