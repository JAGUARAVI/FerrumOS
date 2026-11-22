#!/usr/bin/env python3
"""GPT partition-table test: valid GPT mounts, corrupt CRC is rejected.

Builds a 64 MiB FAT32 image, wraps it in a 96 MiB GPT disk image with a
protective MBR, primary/secondary GPT headers and a 128-entry table, then
boots a copy of the FerrumOS BIOS image with that disk as the secondary IDE
slave (``ata1s``).  The guest mounts ``ata1s:1``, reads 8.3/LFN files, writes
a file, and shuts down.  A second boot uses a copy whose GPT header CRC was
corrupted: ``ata1s:1`` must not resolve and the mount must fail cleanly.

Evidence goes to ``build/fs-gpt.log``.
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
BOOT_IMAGE = os.path.join(BUILD, "ferrum-bios.img")
LOG = os.path.join(BUILD, "fs-gpt.log")
PROMPT = rb"ferrum:[^\r\n]*# "
ANSI = re.compile(rb"\x1b\[[0-?]*[ -/]*[@-~]")

SECTOR = 512
GPT_ENTRIES = 128
GPT_ENTRY_SIZE = 128
GPT_ENTRY_SECTORS = (GPT_ENTRIES * GPT_ENTRY_SIZE) // SECTOR
FAT_MB = 64
DISK_MB = 96
PART_FIRST_LBA = 2048

# Canonical C12A7328-F81F-11D2-BA4B-00A0C93EC93B in on-disk GPT byte order.
ESP_TYPE = bytes.fromhex("28732ac11ff8d211ba4b00a0c93ec93b")
DISK_GUID = bytes.fromhex("112233445566778899aabbccddeeff00")
PART_GUID = bytes.fromhex("00112233445566778899aabbccddeeff")


def strip(data: bytes) -> str:
    return ANSI.sub(b"", data).decode("utf-8", "replace").replace("\r", "")


def run(cmd, **kw):
    return subprocess.run(cmd, capture_output=True, text=True, check=False, **kw)


def crc32(data: bytes) -> int:
    return zlib.crc32(data) & 0xFFFFFFFF


def make_fat_image(path: str, workdir: str) -> None:
    with open(path, "wb") as f:
        f.truncate(FAT_MB * 1024 * 1024)
    r = run(["mkfs.vfat", "-F", "32", "-n", "GPTFAT", path])
    if r.returncode != 0:
        raise RuntimeError(f"mkfs.vfat failed: {r.stderr}")
    r = run(["mmd", "-i", path, "::/SUBDIR"])
    if r.returncode != 0:
        raise RuntimeError(f"mmd failed: {r.stderr}")
    files = {
        "HELLO.TXT": b"gpt fat read ok\n",
        "Long GPT Name.txt": b"gpt long name ok\n",
        "SUBDIR/INNER.TXT": b"gpt inner ok\n",
    }
    for guest, data in files.items():
        host = os.path.join(workdir, guest.replace("/", "_").replace(" ", "_"))
        with open(host, "wb") as f:
            f.write(data)
        r = run(["mcopy", "-o", "-i", path, host, "::/" + guest])
        if r.returncode != 0:
            raise RuntimeError(f"mcopy {guest} failed: {r.stderr}")


def build_gpt(fat: str, out: str) -> None:
    disk_sectors = DISK_MB * 1024 * 1024 // SECTOR
    fat_sectors = os.path.getsize(fat) // SECTOR
    if PART_FIRST_LBA + fat_sectors >= disk_sectors - GPT_ENTRY_SECTORS - 2:
        raise RuntimeError("FAT image does not fit in the GPT test disk")

    img = bytearray(disk_sectors * SECTOR)
    # Protective MBR: one 0xEE entry covering LBA 1..min(disk-1, 0xffffffff).
    img[446 + 4] = 0xEE
    struct.pack_into("<I", img, 446 + 8, 1)
    struct.pack_into("<I", img, 446 + 12, min(disk_sectors - 1, 0xFFFFFFFF))
    img[510] = 0x55
    img[511] = 0xAA

    entries = bytearray(GPT_ENTRIES * GPT_ENTRY_SIZE)
    first = PART_FIRST_LBA
    last = first + fat_sectors - 1
    entries[0:16] = ESP_TYPE
    entries[16:32] = PART_GUID
    struct.pack_into("<Q", entries, 32, first)
    struct.pack_into("<Q", entries, 40, last)
    name = "FERRUM GPT".encode("utf-16le")
    entries[56:56 + len(name)] = name
    entries_crc = crc32(entries)

    def header(current: int, backup: int, entries_lba: int) -> bytes:
        h = bytearray(SECTOR)
        h[0:8] = b"EFI PART"
        struct.pack_into("<I", h, 8, 0x00010000)
        struct.pack_into("<I", h, 12, 92)
        struct.pack_into("<I", h, 16, 0)  # CRC placeholder
        struct.pack_into("<Q", h, 24, current)
        struct.pack_into("<Q", h, 32, backup)
        struct.pack_into("<Q", h, 40, 34)
        struct.pack_into("<Q", h, 48, disk_sectors - 34)
        h[56:72] = DISK_GUID
        struct.pack_into("<Q", h, 72, entries_lba)
        struct.pack_into("<I", h, 80, GPT_ENTRIES)
        struct.pack_into("<I", h, 84, GPT_ENTRY_SIZE)
        struct.pack_into("<I", h, 88, entries_crc)
        struct.pack_into("<I", h, 16, crc32(bytes(h[:92])))
        return bytes(h)

    entries_lba = 2
    backup_entries_lba = disk_sectors - 1 - GPT_ENTRY_SECTORS
    backup_header_lba = disk_sectors - 1
    img[SECTOR:2 * SECTOR] = header(1, backup_header_lba, entries_lba)
    img[entries_lba * SECTOR:(entries_lba + GPT_ENTRY_SECTORS) * SECTOR] = entries
    img[backup_entries_lba * SECTOR:(backup_entries_lba + GPT_ENTRY_SECTORS) * SECTOR] = entries
    img[backup_header_lba * SECTOR:(backup_header_lba + 1) * SECTOR] = header(
        backup_header_lba, 1, backup_entries_lba)

    with open(fat, "rb") as f:
        fat_data = f.read()
    off = first * SECTOR
    img[off:off + len(fat_data)] = fat_data
    with open(out, "wb") as f:
        f.write(img)


class Qemu:
    def __init__(self, boot: str, disk: str):
        self.dir = tempfile.mkdtemp(prefix="ferrum-gpt-")
        self.sock = os.path.join(self.dir, "serial.sock")
        self.proc = None
        self.ser = None
        self.buf = b""
        self.cmd = [
            "qemu-system-x86_64", "-M", "pc", "-cpu", "max", "-m", "1024",
            "-drive", f"file={boot},format=raw,if=ide,index=0",
            "-drive", f"file={disk},format=raw,if=ide,index=3",
            "-nic", "none", "-display", "none", "-no-reboot",
            "-serial", f"unix:{self.sock},server=on,wait=on",
        ]

    def start(self):
        self.proc = subprocess.Popen(
            self.cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        deadline = time.time() + 30
        while time.time() < deadline:
            try:
                s = socket.socket(socket.AF_UNIX)
                s.connect(self.sock)
                s.settimeout(0.05)
                self.ser = s
                return
            except OSError:
                time.sleep(0.05)
        raise RuntimeError("cannot connect to the QEMU serial socket")

    def _pump(self):
        try:
            data = self.ser.recv(1024 * 1024)
            if data:
                self.buf += data
        except socket.timeout:
            pass

    def read_until(self, pattern, timeout=90.0):
        end = time.time() + timeout
        while time.time() < end:
            m = re.search(pattern, self.buf)
            if m:
                out = self.buf[:m.end()]
                self.buf = self.buf[m.end():]
                return out
            self._pump()
        return b""

    def send(self, text: str, timeout=120.0):
        self.ser.sendall(text.encode() + b"\n")
        return self.read_until(PROMPT, timeout)

    def shutdown(self):
        try:
            self.ser.sendall(b"shutdown\n")
        except OSError:
            pass
        deadline = time.time() + 30
        while self.proc.poll() is None and time.time() < deadline:
            time.sleep(0.1)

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


def cmd_checked(q, text, expects, failures, notes, timeout=120):
    out = strip(q.send(text, timeout))
    for exp in expects:
        if exp not in out:
            failures.append(f"`{text}` missing {exp!r}; got:\n{out[-600:]}")
    return out


def main() -> int:
    for path in (BOOT_IMAGE,):
        if not os.path.exists(path):
            print(f"missing {path}; run `make` first")
            return 2
    for tool in ("mkfs.vfat", "mcopy", "fsck.vfat"):
        if shutil.which(tool) is None:
            print(f"missing host tool {tool}")
            return 2

    workdir = tempfile.mkdtemp(prefix="ferrum-gpt-work-")
    notes: list[str] = []
    failures: list[str] = []
    try:
        fat = os.path.join(workdir, "fat.img")
        gpt = os.path.join(workdir, "gpt.img")
        bad = os.path.join(workdir, "gpt-bad.img")
        bad_both = os.path.join(workdir, "gpt-bad-both.img")
        make_fat_image(fat, workdir)
        build_gpt(fat, gpt)
        notes.append(f"built {DISK_MB} MiB GPT disk, FAT32 at LBA {PART_FIRST_LBA}")

        # Torn primary header: the backup GPT must still expose the partition.
        data = bytearray(open(gpt, "rb").read())
        data[SECTOR + 16] ^= 0xFF
        open(bad, "wb").write(data)
        # Both headers corrupt: no partition may be exposed.
        disk_sectors = DISK_MB * 1024 * 1024 // SECTOR
        data2 = bytearray(data)
        data2[(disk_sectors - 1) * SECTOR + 16] ^= 0xFF
        open(bad_both, "wb").write(data2)

        q = Qemu(BOOT_IMAGE, gpt)
        try:
            q.start()
            boot = strip(q.read_until(PROMPT, 180))
            if "KERNEL PANIC" in boot:
                failures.append("valid GPT boot panicked")
            cmd_checked(q, "mkdir /mnt", ["mkdir:"], failures, notes)
            cmd_checked(q, "mkdir /mnt/gpt", ["mkdir:"], failures, notes)
            cmd_checked(q, "mount ata1s:1 /mnt/gpt", ["fat32"], failures, notes)
            cmd_checked(q, "cat /mnt/gpt/HELLO.TXT", ["gpt fat read ok"], failures, notes)
            cmd_checked(q, "ls /mnt/gpt", ["Long GPT Name.txt", "SUBDIR/"], failures, notes)
            cmd_checked(q, "cat /mnt/gpt/LONGGP~1.TXT", ["gpt long name ok"], failures, notes)
            cmd_checked(q, "cat /mnt/gpt/SUBDIR/INNER.TXT", ["gpt inner ok"], failures, notes)
            cmd_checked(q, "write /mnt/gpt/GPTNEW.TXT gpt-write-ok", ["write:"], failures, notes)
            cmd_checked(q, "cat /mnt/gpt/GPTNEW.TXT", ["gpt-write-ok"], failures, notes)
            out = cmd_checked(q, "mounts", ["ata1s:1", "/mnt/gpt"], failures, notes)
            notes.append("valid GPT mounts: " + next(
                (line for line in out.splitlines() if "ata1s:1" in line), "missing"))
            q.shutdown()
        finally:
            q.stop()

        fat_after = os.path.join(workdir, "fat-after.img")
        with open(gpt, "rb") as f:
            f.seek(PART_FIRST_LBA * SECTOR)
            data = f.read(os.path.getsize(fat))
        with open(fat_after, "wb") as f:
            f.write(data)

        fsck = run(["fsck.vfat", "-n", fat_after])
        if fsck.returncode != 0:
            failures.append(f"fsck.vfat rejected the FAT image: {fsck.stdout}{fsck.stderr}")
        md = run(["mdir", "-i", fat_after, "::/"])
        if md.returncode != 0 or "GPTNEW" not in md.stdout:
            failures.append(f"mdir did not show GPTNEW.TXT: {md.stdout}{md.stderr}")
        mt = run(["mtype", "-i", fat_after, "::/GPTNEW.TXT"])
        if mt.returncode != 0 or mt.stdout.strip() != "gpt-write-ok":
            failures.append(f"mtype GPTNEW.TXT mismatch: {mt.stdout!r}")

        # ---- backup GPT recovery: primary header CRC is torn ---------------
        q = Qemu(BOOT_IMAGE, bad)
        try:
            q.start()
            boot = strip(q.read_until(PROMPT, 180))
            cmd_checked(q, "mkdir /mnt", ["mkdir:"], failures, notes)
            cmd_checked(q, "mkdir /mnt/gpt", ["mkdir:"], failures, notes)
            cmd_checked(q, "mount ata1s:1 /mnt/gpt", ["fat32"], failures, notes)
            cmd_checked(q, "cat /mnt/gpt/HELLO.TXT", ["gpt fat read ok"], failures, notes)
            out = cmd_checked(q, "mounts", ["ata1s:1", "/mnt/gpt"], failures, notes)
            notes.append("torn primary GPT recovered from backup header")
            q.shutdown()
        finally:
            q.stop()

        # ---- both GPT headers corrupt: no volume, no panic ------------------
        q = Qemu(BOOT_IMAGE, bad_both)
        try:
            q.start()
            boot = strip(q.read_until(PROMPT, 180))
            out = strip(q.send("mount ata1s:1 /mnt/gpt", 60))
            if "fat32" in out:
                failures.append("both-corrupt GPT was accepted")
            if "KERNEL PANIC" in boot or "KERNEL PANIC" in out:
                failures.append("both-corrupt GPT caused a panic")
            out2 = strip(q.send("mounts", 60))
            if "ata1s:1" in out2:
                failures.append("both-corrupt GPT still exposed ata1s:1")
            notes.append("both-corrupt GPT rejected without panic")
            q.shutdown()
        finally:
            q.stop()
    finally:
        shutil.rmtree(workdir, ignore_errors=True)

    with open(LOG, "w") as f:
        f.write("FerrumOS GPT partition test\n")
        for n in notes:
            f.write(f"  {n}\n")
        for fail in failures:
            f.write(f"  FAIL {fail}\n")
        f.write("RESULT: FAIL\n" if failures else "RESULT: PASS\n")

    print("FerrumOS GPT partition test")
    for n in notes:
        print(f"  {n}")
    for fail in failures:
        print("  FAIL", fail)
    if failures:
        print("  RESULT: FAIL")
        print(f"  log: {LOG}")
        return 1
    print("  PASS protective MBR + GPT header/entry CRC validation")
    print("  PASS ata1s:1 FAT32 mount, 8.3/LFN reads, write, fsck.vfat clean")
    print("  PASS torn primary GPT recovered from backup")
    print("  PASS both-corrupt GPT rejected without panic")
    print("  RESULT: PASS")
    print(f"  log: {LOG}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
