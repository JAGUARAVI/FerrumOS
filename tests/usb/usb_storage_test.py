#!/usr/bin/env python3
"""FerrumOS xHCI USB mass-storage (Bulk-Only Transport) end-to-end test.

Boots a copy of the BIOS image with a QEMU xHCI controller and one
``usb-storage`` device backed by a host FAT32 image:

    -device qemu-xhci,id=xhci
    -device usb-storage,drive=usbstick,bus=xhci.0
    -drive id=usbstick,file=...,if=none,format=raw

The guest must enumerate the device through the native xHCI driver, run
BOT/SCSI INQUIRY + TEST UNIT READY + READ CAPACITY(10), register it as
``usb0`` in the block layer, scan the MBR/GPT, mount FAT32 through the VFS,
read 8.3 and VFAT long names, create a file and a directory, and flush.

Six boot shapes are checked:
  1. whole-disk FAT32 (``mount usb0 /mnt``), including an explicit
     ``usb reset`` (BOT reset + xHCI Reset Endpoint / Set TR Dequeue) followed
     by another read;
  2. GPT-partitioned USB disk (``mount usb0:1 /mnt``);
  3. a 4 KiB-logical-sector device, which must be rejected with a clear
     message and must not appear as a block device.
  4. a raw FerrumFS image mounted through ``usb0``; the guest write is
     extracted with hostfs afterwards.
  5. a raw read-only FFS2 image mounted through ``usb0`` and cross-checked
     with the host FFS2 reader.
  6. a 2.25 TiB sparse GPT disk, which forces READ CAPACITY(16) and the
     64-bit READ(16)/WRITE(16) command path.

After each write boot, QEMU exits, then the host proves the bytes hit the
image with ``fsck.vfat -n``, ``mdir`` and ``mtype`` (and the GPT partition is
extracted first).

Evidence is written to build/usb-storage.log; per-boot QEMU stderr stays in a
temporary work directory (use --keep to preserve it).

Usage:
    python3 tests/usb/usb_storage_test.py --image build/ferrum-bios.img
    python3 tests/usb/usb_storage_test.py --keep --skip-4k
"""

from __future__ import annotations

import argparse
import os
import re
import select
import shutil
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import time
import zlib

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
QEMU = os.environ.get("QEMU", "qemu-system-x86_64")
PROMPT = r"(?m)^ferrum:.*[#$>] ?$"
ANSI_RE = re.compile(
    rb"(?:\x1b\[[0-?]*[ -/]*[@-~]"
    rb"|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)"
    rb"|\x1b[@-Z\\-_]"
    rb"|\x1b)"
)
PANIC_RE = re.compile(r"KERNEL PANIC|EXCEPTION [0-9]|triple fault", re.IGNORECASE)

FAT_MB = 64
GPT_MB = 96
BIG_MB = 2304 * 1024  # 2.25 TiB sparse image: exercises READ(16)/CAPACITY(16)
SECTOR = 512
GPT_PART_LBA = 2048
GPT_ENTRY_SECTORS = 32

HELLO = b"usb fat read ok\n"
LONG = b"usb long name ok\n"
INNER = b"usb inner ok\n"
NEW_TEXT = "usb-write-ok"
NEST_TEXT = "nested-usb-ok"


class TestError(Exception):
    pass


def strip_ansi(data: bytes | str) -> str:
    if isinstance(data, str):
        data = data.encode("utf-8", "replace")
    text = ANSI_RE.sub(b"", data)
    text = text.replace(b"\r\n", b"\n").replace(b"\r", b"\n")
    return text.decode("utf-8", "replace")


def run(cmd, **kw):
    return subprocess.run(cmd, capture_output=True, text=True, check=False, **kw)


def connect_unix(path: str, timeout: float = 30.0) -> socket.socket:
    deadline = time.monotonic() + timeout
    last = None
    while time.monotonic() < deadline:
        sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        try:
            sock.connect(path)
            sock.setblocking(False)
            return sock
        except OSError as exc:
            last = exc
            sock.close()
            time.sleep(0.05)
    raise TestError(f"cannot connect to unix socket {path}: {last}")


class Serial:
    def __init__(self, sock: socket.socket):
        self.sock = sock
        self.buf = bytearray()
        self.eof = False

    def pump(self, timeout: float) -> bool:
        if self.eof:
            return False
        try:
            readable, _, _ = select.select([self.sock], [], [], timeout)
        except (OSError, ValueError):
            self.eof = True
            return False
        if not readable:
            return False
        try:
            data = self.sock.recv(65536)
        except (BlockingIOError, OSError):
            return False
        if not data:
            self.eof = True
            return False
        self.buf.extend(data)
        return True

    def text(self) -> str:
        return strip_ansi(bytes(self.buf))

    def wait_for(self, pattern: str, timeout: float, start: int = 0):
        regex = re.compile(pattern)
        deadline = time.monotonic() + timeout
        while True:
            text = self.text()
            match = regex.search(text, start)
            if match:
                return match, text
            if time.monotonic() >= deadline:
                return None, text
            if not self.pump(min(0.2, max(0.01, deadline - time.monotonic()))):
                if self.eof:
                    return None, text
                time.sleep(0.01)

    def send(self, line: str) -> None:
        self.sock.sendall(line.encode("utf-8", "replace") + b"\r")

    def run(self, line: str, timeout: float = 180.0) -> str:
        start = len(self.text())
        self.send(line)
        match, full = self.wait_for(PROMPT, timeout, start)
        if match is None:
            raise TestError(f"timeout waiting for prompt after {line!r}")
        return full[start:match.start()]


class Qemu:
    def __init__(self, image: str, workdir: str, tag: str, disk: str | None,
                 logical_block_size: int = 0):
        self.image = image
        self.workdir = workdir
        self.tag = tag
        self.disk = disk
        self.logical_block_size = logical_block_size
        self.proc: subprocess.Popen | None = None
        self.serial: Serial | None = None
        self.monitor: socket.socket | None = None
        self.qemu_log_path = os.path.join(workdir, f"qemu-{tag}.log")
        self.qemu_fh = None
        self.monitor_buf = b""

    def __enter__(self):
        serial_path = os.path.join(self.workdir, f"serial-{self.tag}.sock")
        monitor_path = os.path.join(self.workdir, f"monitor-{self.tag}.sock")
        for stale in (serial_path, monitor_path):
            try:
                os.unlink(stale)
            except FileNotFoundError:
                pass
        cmd = [
            QEMU, "-M", "q35", "-cpu", "max", "-m", "1024", "-smp", "1",
            "-display", "none", "-no-reboot",
            "-nic", "user,model=e1000", "-vga", "std",
            "-serial", f"unix:{serial_path},server=on,wait=on",
            "-monitor", f"unix:{monitor_path},server=on,wait=off",
        ]
        if self.disk is not None:
            cmd += ["-device", "qemu-xhci,id=xhci"]
            if self.logical_block_size:
                # QEMU 8.2's usb-storage creates its internal scsi-hd with a
                # hard-coded 512-byte block size.  usb-bot exposes the SCSI
                # bus directly, so a 4Kn scsi-hd can be attached for the
                # rejection test.
                cmd += [
                    "-device", "usb-bot,bus=xhci.0,id=usbbot",
                    "-device",
                    (
                        f"scsi-hd,bus=usbbot.0,drive=usbstick,"
                        f"logical_block_size={self.logical_block_size},"
                        f"physical_block_size={self.logical_block_size}"
                    ),
                    "-drive", f"id=usbstick,file={self.disk},if=none,format=raw",
                ]
            else:
                cmd += [
                    "-device", "usb-storage,drive=usbstick,bus=xhci.0,serial=FERRUMUSBTEST",
                    "-drive", f"id=usbstick,file={self.disk},if=none,format=raw",
                ]
        cmd += ["-drive", f"file={self.image},format=raw,if=ide"]
        self.qemu_fh = open(self.qemu_log_path, "wb")
        self.proc = subprocess.Popen(
            cmd, stdin=subprocess.DEVNULL, stdout=self.qemu_fh,
            stderr=subprocess.STDOUT, start_new_session=True,
        )
        try:
            self.serial = Serial(connect_unix(serial_path, 30.0))
            self.monitor = connect_unix(monitor_path, 30.0)
        except TestError:
            err = ""
            try:
                with open(self.qemu_log_path, "r", errors="replace") as fh:
                    err = fh.read()[-3000:]
            except OSError:
                pass
            raise TestError(f"QEMU did not open its sockets; stderr:\n{err}")
        return self

    def __exit__(self, exc_type, exc, tb):
        if self.proc is not None:
            deadline = time.monotonic() + 8.0
            while time.monotonic() < deadline and self.proc.poll() is None:
                time.sleep(0.1)
            if self.proc.poll() is None:
                try:
                    self.monitor and self.monitor.sendall(b"quit\n")
                except OSError:
                    pass
                time.sleep(0.5)
            if self.proc.poll() is None:
                try:
                    os.killpg(self.proc.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
            try:
                self.proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                pass
        if self.qemu_fh is not None:
            self.qemu_fh.close()
        if self.monitor is not None:
            self.monitor.close()
        if self.serial is not None:
            self.serial.sock.close()

    def boot(self, timeout: float) -> str:
        assert self.serial is not None
        match, text = self.serial.wait_for(PROMPT, timeout)
        if match is None:
            raise TestError(
                f"boot prompt timeout after {timeout:.0f}s; tail:\n{text[-4000:]}"
            )
        panic = PANIC_RE.search(text)
        if panic:
            raise TestError(f"panic during boot: {panic.group(0)}")
        return text[:match.end()]

    def shutdown(self) -> None:
        if self.serial is None:
            return
        try:
            self.serial.send("shutdown")
        except OSError:
            pass
        deadline = time.monotonic() + 10.0
        while time.monotonic() < deadline and self.proc and self.proc.poll() is None:
            time.sleep(0.1)


def make_fat(path: str, workdir: str) -> None:
    if os.path.exists(path):
        os.unlink(path)
    with open(path, "wb") as f:
        f.truncate(FAT_MB * 1024 * 1024)
    r = run(["mkfs.vfat", "-F", "32", "-n", "USBFAT", path])
    if r.returncode != 0:
        raise TestError(f"mkfs.vfat failed: {r.stderr}")
    r = run(["mmd", "-i", path, "::/SUBDIR"])
    if r.returncode != 0:
        raise TestError(f"mmd failed: {r.stderr}")
    files = {
        "HELLO.TXT": HELLO,
        "Long USB Name.txt": LONG,
        "SUBDIR/INNER.TXT": INNER,
    }
    for guest, data in files.items():
        host = os.path.join(workdir, "seed-" + guest.replace("/", "_").replace(" ", "_"))
        with open(host, "wb") as f:
            f.write(data)
        r = run(["mcopy", "-o", "-i", path, host, "::/" + guest])
        if r.returncode != 0:
            raise TestError(f"mcopy {guest} failed: {r.stderr}")


def crc32(data: bytes) -> int:
    return zlib.crc32(data) & 0xFFFFFFFF


def make_gpt(fat: str, out: str, disk_mb: int = GPT_MB) -> None:
    """Wrap an existing FAT image in a GPT disk at LBA 2048.

    The disk is written sparse (seek/truncate), so a >2 TiB USB image costs
    only the GPT sectors plus the FAT payload on the host.
    """
    disk_sectors = disk_mb * 1024 * 1024 // SECTOR
    fat_sectors = os.path.getsize(fat) // SECTOR
    if GPT_PART_LBA + fat_sectors + GPT_ENTRY_SECTORS + 2 >= disk_sectors:
        raise TestError("FAT image does not fit in the GPT test disk")
    esp_type = bytes.fromhex("28732ac11ff8d211ba4b00a0c93ec93b")
    disk_guid = bytes.fromhex("112233445566778899aabbccddeeff00")
    part_guid = bytes.fromhex("00112233445566778899aabbccddeeff")
    entries = bytearray(128 * 128)
    entries[0:16] = esp_type
    entries[16:32] = part_guid
    struct.pack_into("<Q", entries, 32, GPT_PART_LBA)
    struct.pack_into("<Q", entries, 40, GPT_PART_LBA + fat_sectors - 1)
    name = "FERRUM USB".encode("utf-16le")
    entries[56:56 + len(name)] = name
    entries_crc = crc32(entries)

    def header(current: int, backup: int, entries_lba: int) -> bytes:
        h = bytearray(SECTOR)
        h[0:8] = b"EFI PART"
        struct.pack_into("<I", h, 8, 0x00010000)
        struct.pack_into("<I", h, 12, 92)
        struct.pack_into("<I", h, 16, 0)
        struct.pack_into("<Q", h, 24, current)
        struct.pack_into("<Q", h, 32, backup)
        struct.pack_into("<Q", h, 40, 34)
        struct.pack_into("<Q", h, 48, disk_sectors - 34)
        h[56:72] = disk_guid
        struct.pack_into("<Q", h, 72, entries_lba)
        struct.pack_into("<I", h, 80, 128)
        struct.pack_into("<I", h, 84, 128)
        struct.pack_into("<I", h, 88, entries_crc)
        struct.pack_into("<I", h, 16, crc32(bytes(h[:92])))
        return bytes(h)

    primary_entries = 2
    backup_entries = disk_sectors - 1 - GPT_ENTRY_SECTORS
    backup = disk_sectors - 1
    mbr = bytearray(SECTOR)
    mbr[446 + 4] = 0xEE
    struct.pack_into("<I", mbr, 446 + 8, 1)
    struct.pack_into("<I", mbr, 446 + 12, min(disk_sectors - 1, 0xFFFFFFFF))
    mbr[510] = 0x55
    mbr[511] = 0xAA
    with open(fat, "rb") as f:
        fat_data = f.read()
    with open(out, "wb") as f:
        f.truncate(disk_sectors * SECTOR)
        f.seek(0)
        f.write(mbr)
        f.seek(SECTOR)
        f.write(header(1, backup, primary_entries))
        f.seek(primary_entries * SECTOR)
        f.write(entries)
        f.seek(GPT_PART_LBA * SECTOR)
        f.write(fat_data)
        f.seek(backup_entries * SECTOR)
        f.write(entries)
        f.seek(backup * SECTOR)
        f.write(header(backup, 1, backup_entries))


def expect(out: str, needle: str, label: str, failures: list[str]) -> None:
    if needle not in out:
        failures.append(f"{label}: missing {needle!r}")


def cmd_ok(serial: Serial, command: str, needles: list[str],
           failures: list[str], transcript: list[str], timeout: float = 180.0) -> str:
    out = serial.run(command, timeout)
    transcript.append(f"\n### command: {command}\n{out}")
    for needle in needles:
        expect(out, needle, f"command {command!r}", failures)
    return out


def boot_with(image: str, workdir: str, tag: str, disk: str | None,
              block_size: int, timeout: float, transcript: list[str]) -> Qemu:
    q = Qemu(image, workdir, tag, disk, block_size)
    try:
        q.__enter__()
        text = q.boot(timeout)
    except Exception as exc:
        tail = q.serial.text() if q.serial is not None else "<no serial>"
        transcript.append(f"### {tag}: boot failed\n{tail[-6000:]}\n### error: {exc}")
        q.__exit__(None, None, None)
        raise
    transcript.append(f"### {tag}: boot log\n{text}")
    return q


def test_whole_disk(args, workdir: str, fat: str, transcript: list[str],
                    failures: list[str]) -> None:
    q = boot_with(args.image, workdir, "whole", fat, 0, args.boot_timeout, transcript)
    try:
        assert q.serial is not None
        s = q.serial
        expect(s.text(), "usb: mass storage ready", "whole-disk boot", failures)
        expect(s.text(), "usb0:", "whole-disk boot", failures)
        out = cmd_ok(s, "usb", ["usb0:", "BOT", "512"], failures, transcript)
        if not re.search(r"usb0:\s+.*\b131072\b", out):
            failures.append("whole-disk `usb`: capacity is not 131072 sectors")
        out = cmd_ok(s, "blk", ["usb0", "131072", "usb0:0"], failures, transcript)
        if "usb0" not in out:
            failures.append("whole-disk `blk`: usb0 is missing")
        cmd_ok(s, "mkdir /mnt", ["mkdir:"], failures, transcript)
        cmd_ok(s, "mount usb0 /mnt", ["mount:", "fat32"], failures, transcript)
        out = cmd_ok(s, "mounts", ["usb0", "/mnt", "fat32"], failures, transcript)
        cmd_ok(s, "ls /mnt", ["HELLO.TXT", "Long USB Name.txt", "SUBDIR/"],
               failures, transcript)
        cmd_ok(s, "cat /mnt/HELLO.TXT", ["usb fat read ok"], failures, transcript)
        cmd_ok(s, "cat \"/mnt/Long USB Name.txt\"", ["usb long name ok"],
               failures, transcript)
        cmd_ok(s, "cat /mnt/SUBDIR/INNER.TXT", ["usb inner ok"], failures, transcript)
        cmd_ok(s, f"write /mnt/USBNEW.TXT {NEW_TEXT}", ["write:"], failures, transcript)
        cmd_ok(s, "mkdir /mnt/USBDIR", ["mkdir:"], failures, transcript)
        cmd_ok(s, f"write /mnt/USBDIR/NEST.TXT {NEST_TEXT}", ["write:"],
               failures, transcript)
        cmd_ok(s, "cat /mnt/USBNEW.TXT", [NEW_TEXT], failures, transcript)
        cmd_ok(s, "cat /mnt/USBDIR/NEST.TXT", [NEST_TEXT], failures, transcript)
        # Exercise BOT reset + Reset Endpoint/Set TR Dequeue, then prove the
        # device still serves reads.
        cmd_ok(s, "usb reset", ["usb0:", "reset complete"], failures, transcript)
        cmd_ok(s, "cat /mnt/HELLO.TXT", ["usb fat read ok"], failures, transcript)
        # The mount root is non-empty, so umount must report EBUSY; the data
        # is already synced by each FAT write, and QEMU exits after shutdown.
        cmd_ok(s, "umount /mnt", ["EBUSY"], failures, transcript)
        q.shutdown()
    finally:
        q.__exit__(None, None, None)


def test_gpt(args, workdir: str, gpt: str, transcript: list[str],
             failures: list[str]) -> str:
    q = boot_with(args.image, workdir, "gpt", gpt, 0, args.boot_timeout, transcript)
    try:
        assert q.serial is not None
        s = q.serial
        out = cmd_ok(s, "blk", ["usb0", "usb0:1"], failures, transcript)
        if not re.search(r"usb0:1\s+start=2048", out):
            failures.append("GPT `blk`: usb0:1 does not start at LBA 2048")
        cmd_ok(s, "mkdir /mnt", ["mkdir:"], failures, transcript)
        cmd_ok(s, "mount usb0:1 /mnt", ["mount:", "fat32"], failures, transcript)
        cmd_ok(s, "cat /mnt/HELLO.TXT", ["usb fat read ok"], failures, transcript)
        cmd_ok(s, "cat \"/mnt/Long USB Name.txt\"", ["usb long name ok"],
               failures, transcript)
        cmd_ok(s, "write /mnt/GPTUSB.TXT gpt-usb-ok", ["write:"], failures, transcript)
        cmd_ok(s, "cat /mnt/GPTUSB.TXT", ["gpt-usb-ok"], failures, transcript)
        cmd_ok(s, "umount /mnt", ["EBUSY"], failures, transcript)
        q.shutdown()
    finally:
        q.__exit__(None, None, None)
    after = os.path.join(workdir, "gpt-fat-after.img")
    with open(gpt, "rb") as f:
        f.seek(GPT_PART_LBA * SECTOR)
        data = f.read(FAT_MB * 1024 * 1024)
    with open(after, "wb") as f:
        f.write(data)
    return after


def test_big(args, workdir: str, fat: str, transcript: list[str],
             failures: list[str]) -> str:
    """2.25 TiB sparse GPT disk: the device reports >2^32 sectors, so the
    driver must use READ CAPACITY(16) and READ(16)/WRITE(16)."""
    big = os.path.join(workdir, "big.img")
    make_gpt(fat, big, BIG_MB)
    transcript.append(
        f"\n### big: sparse image bytes={os.path.getsize(big)} host_blocks={os.stat(big).st_blocks}"
    )
    q = boot_with(args.image, workdir, "big", big, 0, args.boot_timeout, transcript)
    try:
        assert q.serial is not None
        s = q.serial
        text = s.text()
        expect(text, "64-bit LBA", "big boot", failures)
        if not re.search(r"usb0:\s+.*\b4831838208\b.*64-bit LBA", text):
            failures.append("big boot: 2.25 TiB capacity / 64-bit LBA not reported")
        out = cmd_ok(s, "blk", ["usb0", "4831838208", "usb0:1"], failures, transcript)
        if not re.search(r"usb0:1\s+start=2048", out):
            failures.append("big `blk`: usb0:1 does not start at LBA 2048")
        cmd_ok(s, "mkdir /mnt", ["mkdir:"], failures, transcript)
        cmd_ok(s, "mount usb0:1 /mnt", ["mount:", "fat32"], failures, transcript)
        cmd_ok(s, "cat /mnt/HELLO.TXT", ["usb fat read ok"], failures, transcript)
        cmd_ok(s, "write /mnt/BIGUSB.TXT big-usb-ok", ["write:"], failures, transcript)
        cmd_ok(s, "cat /mnt/BIGUSB.TXT", ["big-usb-ok"], failures, transcript)
        q.shutdown()
    finally:
        q.__exit__(None, None, None)
    after = os.path.join(workdir, "big-fat-after.img")
    with open(big, "rb") as f:
        f.seek(GPT_PART_LBA * SECTOR)
        data = f.read(FAT_MB * 1024 * 1024)
    with open(after, "wb") as f:
        f.write(data)
    return after


def test_ferrumfs(args, workdir: str, transcript: list[str],
                  failures: list[str]) -> str:
    """Mount a raw FerrumFS image through the USB block path and prove a
    guest write with the hostfs tool (which embeds the kernel FerrumFS code)."""
    fs = os.path.join(workdir, "ferrumfs-usb.img")
    shutil.copyfile(args.fs_image, fs)
    q = boot_with(args.image, workdir, "ferrumfs", fs, 0, args.boot_timeout, transcript)
    try:
        assert q.serial is not None
        s = q.serial
        cmd_ok(s, "blk", ["usb0", "usb0:0"], failures, transcript)
        cmd_ok(s, "mkdir /mnt", ["mkdir:"], failures, transcript)
        cmd_ok(s, "mount ferrumfs usb0 /mnt", ["mount:", "ferrumfs"], failures, transcript)
        out = cmd_ok(s, "stat /mnt/bin/js", ["type=file"], failures, transcript)
        if not re.search(r"size=3\d{6}\b", out):
            failures.append("ferrumfs: /bin/js size not reported by stat")
        cmd_ok(s, "write /mnt/USBFS.TXT ferrumfs-usb-ok", ["write:"], failures, transcript)
        cmd_ok(s, "cat /mnt/USBFS.TXT", ["ferrumfs-usb-ok"], failures, transcript)
        q.shutdown()
    finally:
        q.__exit__(None, None, None)
    out = os.path.join(workdir, "USBFS.TXT")
    got = run([args.hostfs, "--image", fs, "--get", "/USBFS.TXT", out])
    transcript.append(f"\n### ferrumfs: hostfs --get rc={got.returncode}\n{got.stdout}{got.stderr}")
    if got.returncode != 0:
        failures.append(f"ferrumfs: hostfs --get failed: {got.stderr}")
    else:
        with open(out, "rb") as f:
            data = f.read()
        transcript.append(f"### ferrumfs: extracted {data!r}")
        if data != b"ferrumfs-usb-ok\n":
            failures.append(f"ferrumfs: hostfs content mismatch: {data!r}")
    return fs


def test_ffs2(args, workdir: str, transcript: list[str],
              failures: list[str]) -> None:
    """Build a 64 MiB FFS2 image on the host and mount it read-only through
    the USB block path, then cross-check the bytes with the host FFS2 reader."""
    img = os.path.join(workdir, "ffs2-usb.img")
    seed = os.path.join(workdir, "ffs2-seed.txt")
    payload = "ffs2 usb read ok\n"
    with open(seed, "w") as f:
        f.write(payload)
    script = os.path.join(workdir, "ffs2.script")
    with open(script, "w") as f:
        f.write(f"create /HELLO.TXT\nwritefile /HELLO.TXT 0 {seed}\nverify\n")
    r = run([args.ffs2_mkfs, "--size-mb", "64", "--label", "USBFFS2", "--out", img])
    transcript.append(f"\n### ffs2: mkfs rc={r.returncode}\n{r.stdout}{r.stderr}")
    if r.returncode != 0:
        raise TestError(f"ffs2-mkfs failed: {r.stderr}")
    r = run([args.ffs2_write, "--image", img, "--script", script, "--quiet"])
    transcript.append(f"\n### ffs2: write rc={r.returncode}\n{r.stdout}{r.stderr}")
    if r.returncode != 0:
        raise TestError(f"ffs2-write failed: {r.stderr}")

    q = boot_with(args.image, workdir, "ffs2", img, 0, args.boot_timeout, transcript)
    try:
        assert q.serial is not None
        s = q.serial
        cmd_ok(s, "blk", ["usb0", "usb0:0"], failures, transcript)
        cmd_ok(s, "mkdir /mnt", ["mkdir:"], failures, transcript)
        out = cmd_ok(s, "mount ffs2 usb0 /mnt ro", ["mount:", "ferrumfs2"],
                     failures, transcript)
        if ", ro" not in out:
            failures.append("ffs2: mount did not report read-only")
        cmd_ok(s, "cat /mnt/HELLO.TXT", ["ffs2 usb read ok"], failures, transcript)
        q.shutdown()
    finally:
        q.__exit__(None, None, None)

    r = run([args.ffs2_read, "--image", img, "cat", "/HELLO.TXT"])
    transcript.append(f"\n### ffs2: host read rc={r.returncode}\n{r.stdout}{r.stderr}")
    if r.returncode != 0 or r.stdout != payload:
        failures.append(f"ffs2: host reader mismatch: {r.stdout!r}")


def test_4k(args, workdir: str, fat: str, transcript: list[str],
            failures: list[str]) -> None:
    q = boot_with(args.image, workdir, "4k", fat, 4096, args.boot_timeout, transcript)
    try:
        assert q.serial is not None
        s = q.serial
        text = s.text()
        if "unsupported logical block size 4096" not in text:
            failures.append("4Kn boot did not report 'unsupported logical block size 4096'")
        if re.search(r"usb: mass storage ready", text):
            failures.append("4Kn device was reported as ready")
        out = cmd_ok(s, "blk", [], failures, transcript)
        if re.search(r"(?m)^\s*usb\d+\s", out):
            failures.append("4Kn device appeared as a block device")
        if PANIC_RE.search(s.text()):
            failures.append("4Kn boot panicked")
        q.shutdown()
    finally:
        q.__exit__(None, None, None)


def host_check_fat(path: str, label: str, transcript: list[str],
                   failures: list[str], expect_new: bool = True) -> None:
    fsck = run(["fsck.vfat", "-n", path])
    transcript.append(
        f"\n### {label}: fsck.vfat -n rc={fsck.returncode}\n{fsck.stdout}{fsck.stderr}"
    )
    if fsck.returncode != 0:
        failures.append(f"{label}: fsck.vfat failed: {fsck.stdout}{fsck.stderr}")
    md = run(["mdir", "-i", path, "::/"])
    transcript.append(f"\n### {label}: mdir\n{md.stdout}{md.stderr}")
    if md.returncode != 0:
        failures.append(f"{label}: mdir failed: {md.stderr}")
    for guest in ("::/HELLO.TXT", "::/SUBDIR", "::/Long USB Name.txt"):
        one = run(["mdir", "-i", path, guest])
        transcript.append(f"\n### {label}: mdir {guest} rc={one.returncode}\n{one.stdout}{one.stderr}")
        if one.returncode != 0:
            failures.append(f"{label}: mdir {guest} failed: {one.stderr}")
    if expect_new:
        for guest in ("::/USBNEW.TXT", "::/USBDIR"):
            one = run(["mdir", "-i", path, guest])
            transcript.append(
                f"\n### {label}: mdir {guest} rc={one.returncode}\n{one.stdout}{one.stderr}"
            )
            if one.returncode != 0:
                failures.append(f"{label}: mdir {guest} (guest-created) failed: {one.stderr}")
        for guest, text in (("::/USBNEW.TXT", NEW_TEXT), ("::/USBDIR/NEST.TXT", NEST_TEXT)):
            mt = run(["mtype", "-i", path, guest])
            transcript.append(f"\n### {label}: mtype {guest}\n{mt.stdout}{mt.stderr}")
            if mt.returncode != 0 or mt.stdout != text + "\n":
                failures.append(f"{label}: mtype {guest} mismatch: {mt.stdout!r}")


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(
        description=__doc__,
        formatter_class=argparse.RawDescriptionHelpFormatter,
    )
    parser.add_argument("--image", default=os.path.join(ROOT, "build", "ferrum-bios.img"))
    parser.add_argument("--log", default=None)
    parser.add_argument("--fs-image", default=os.path.join(ROOT, "build", "ferrumfs.img"),
                        help="raw FerrumFS image attached as a second USB disk")
    parser.add_argument("--hostfs", default=os.path.join(ROOT, "hostfs", "target",
                                                         "release", "hostfs"))
    parser.add_argument("--ffs2-mkfs", default=os.path.join(ROOT, "ffs2", "target",
                                                            "release", "ffs2-mkfs"))
    parser.add_argument("--ffs2-write", default=os.path.join(ROOT, "ffs2", "target",
                                                             "release", "ffs2-write"))
    parser.add_argument("--ffs2-read", default=os.path.join(ROOT, "ffs2", "target",
                                                            "release", "ffs2-read"))
    parser.add_argument("--boot-timeout", type=float, default=300.0)
    parser.add_argument("--skip-4k", action="store_true", help="skip the 4Kn rejection boot")
    parser.add_argument("--skip-big", action="store_true",
                        help="skip the >2 TiB READ(16)/CAPACITY(16) boot")
    parser.add_argument("--skip-ferrumfs", action="store_true",
                        help="skip the raw FerrumFS over USB boot")
    parser.add_argument("--skip-ffs2", action="store_true",
                        help="skip the read-only FFS2 over USB boot")
    parser.add_argument("--keep", action="store_true", help="keep the temporary workdir")
    args = parser.parse_args(argv)

    log_path = args.log or os.path.join(ROOT, "build", "usb-storage.log")
    os.makedirs(os.path.dirname(os.path.abspath(log_path)) or ".", exist_ok=True)
    if not os.path.exists(args.image):
        print(f"usb_storage_test: image not found: {args.image}", file=sys.stderr)
        return 2
    for tool in ("qemu-system-x86_64", "mkfs.vfat", "mcopy", "mmd", "mdir",
                 "mtype", "fsck.vfat"):
        if shutil.which(tool) is None:
            print(f"usb_storage_test: required host tool missing: {tool}", file=sys.stderr)
            return 2

    workdir = tempfile.mkdtemp(prefix="ferrum-usb-storage-")
    transcript: list[str] = ["### arguments: " + " ".join(sys.argv)]
    failures: list[str] = []
    notes: list[str] = []
    try:
        fat = os.path.join(workdir, "fat.img")
        make_fat(fat, workdir)
        notes.append(f"host FAT32 image: {FAT_MB} MiB, fsck after writes")
        print("usb_storage_test: built 64 MiB FAT32 USB image")

        test_whole_disk(args, workdir, fat, transcript, failures)
        print("usb_storage_test: whole-disk boot finished")
        host_check_fat(fat, "whole disk", transcript, failures)

        gpt = os.path.join(workdir, "gpt.img")
        make_gpt(fat, gpt)
        gpt_fat = test_gpt(args, workdir, gpt, transcript, failures)
        print("usb_storage_test: GPT boot finished")
        host_check_fat(gpt_fat, "GPT partition 1", transcript, failures,
                       expect_new=False)
        md = run(["mtype", "-i", gpt_fat, "::/GPTUSB.TXT"])
        transcript.append(f"\n### GPT: mtype ::/GPTUSB.TXT\n{md.stdout}{md.stderr}")
        if md.returncode != 0 or md.stdout != "gpt-usb-ok\n":
            failures.append(f"GPT: mtype GPTUSB.TXT mismatch: {md.stdout!r}")

        if not args.skip_4k:
            test_4k(args, workdir, fat, transcript, failures)
            print("usb_storage_test: 4Kn rejection boot finished")

        if not args.skip_ferrumfs:
            if not os.path.exists(args.fs_image):
                raise TestError(f"FerrumFS image not found: {args.fs_image}")
            if not os.path.exists(args.hostfs):
                raise TestError(f"hostfs binary not found: {args.hostfs}")
            test_ferrumfs(args, workdir, transcript, failures)
            print("usb_storage_test: FerrumFS over USB boot finished")

        if not args.skip_ffs2:
            for tool in (args.ffs2_mkfs, args.ffs2_write, args.ffs2_read):
                if not os.path.exists(tool):
                    raise TestError(f"FFS2 host tool not found: {tool}")
            test_ffs2(args, workdir, transcript, failures)
            print("usb_storage_test: FFS2 over USB boot finished")

        if not args.skip_big:
            big_fat = test_big(args, workdir, fat, transcript, failures)
            print("usb_storage_test: 2.25 TiB READ(16) boot finished")
            host_check_fat(big_fat, "2.25 TiB partition 1", transcript, failures,
                           expect_new=False)
            mt = run(["mtype", "-i", big_fat, "::/BIGUSB.TXT"])
            transcript.append(f"\n### big: mtype ::/BIGUSB.TXT\n{mt.stdout}{mt.stderr}")
            if mt.returncode != 0 or mt.stdout != "big-usb-ok\n":
                failures.append(f"big: mtype BIGUSB.TXT mismatch: {mt.stdout!r}")
    except (TestError, OSError) as exc:
        failures.append(str(exc))
    finally:
        try:
            with open(log_path, "w", encoding="utf-8") as fh:
                fh.write("\n".join(transcript) + "\n")
                for note in notes:
                    fh.write(f"\n### note: {note}\n")
                for failure in failures:
                    fh.write(f"\n### FAIL: {failure}\n")
        except OSError as exc:
            print(f"usb_storage_test: cannot write log: {exc}", file=sys.stderr)
        if args.keep:
            print(f"usb_storage_test: workdir {workdir}")
        else:
            shutil.rmtree(workdir, ignore_errors=True)

    print()
    if failures:
        for failure in failures:
            print(f"usb_storage_test: FAIL: {failure}")
        print(f"usb_storage_test: log {log_path}")
        return 1
    print("usb_storage_test: PASS")
    print("  PASS xHCI BOT enumeration, capacity/512-byte sector report")
    print("  PASS FAT32 whole-disk mount, 8.3 + LFN reads, file/dir writes")
    print("  PASS usb reset (BOT reset + xHCI endpoint recovery), read after reset")
    print("  PASS GPT usb0:1 mount, read/write, fsck.vfat clean")
    if not args.skip_ferrumfs:
        print("  PASS raw FerrumFS usb0 mount, stat/read/write, hostfs extraction")
    if not args.skip_ffs2:
        print("  PASS read-only FFS2 usb0 mount and host-reader cross-check")
    if not args.skip_4k:
        print("  PASS 4Kn logical-block-size rejection without a block device")
    if not args.skip_big:
        print("  PASS 2.25 TiB READ CAPACITY(16), 64-bit LBA, READ(16)/WRITE(16)")
    print(f"usb_storage_test: log {log_path}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
