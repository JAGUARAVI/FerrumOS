#!/usr/bin/env python3
"""Keep the hybrid disk layout valid when the kernel outgrows its slot.

`tools/mkdisk.py` writes the kernel at LBA 128, the FAT32 ESP at LBA 2048 and
the data partition (FerrumFS2 by default) at LBA 135168.  The gap between LBA 128 and the ESP is
983,040 bytes; embedding the initrd means the kernel can grow past that, so
the ESP bytes would overwrite the kernel tail and the BIOS loader would read
filesystem sectors as code.

This helper rewrites both payloads after mkdisk and, only when necessary,
moves the ESP to the next 1 MiB boundary past the kernel and updates the MBR
partition entry (LBA + CHS). UEFI firmware finds the ESP through that entry;
the BIOS loader only uses the stage2 kernel header, which is unchanged.

The data partition is discovered from its MBR entry (type 0x99), never
assumed to be at a fixed LBA.  If the ESP cannot fit in front of it, the
kernel is relocated after all partitions instead.

Payload copies are sparse: all-zero chunks are skipped with seek(), so the
512 MiB raw images stay small on disk.  Only the first sector, the kernel, the
ESP contents and (when moved) the partition entry are ever written.

Usage:
    python3 tests/net/fix_layout.py --image build/ferrum-bios.img \
        --kernel build/kernel.bin --esp build/efi-fat.img --size-mb 512
"""

from __future__ import annotations

import argparse
import os
import struct
import sys

SECTOR = 512
KERNEL_LBA = 128
DEFAULT_ESP_LBA = 2048
ESP_TYPE = 0xEF
FS_TYPE = 0x99
COPY_CHUNK = 1024 * 1024


def chs(lba: int) -> bytes:
    heads, spt = 255, 63
    c = lba // (heads * spt)
    h = (lba // spt) % heads
    s = (lba % spt) + 1
    return bytes([h, s | ((c >> 2) & 0xC0), c & 0xFF])


def write_sparse(fh, src_path: str, offset: int, limit: int) -> int:
    """Copy `src_path` to `fh` at `offset`, skipping all-zero chunks.

    `fh` must be positioned or seekable.  The destination keeps holes for the
    skipped ranges because only non-zero chunks are written.
    """
    pos = 0
    with open(src_path, "rb") as src:
        while True:
            chunk = src.read(COPY_CHUNK)
            if not chunk:
                break
            if pos + len(chunk) > limit:
                raise SystemExit(
                    f"{src_path} is {os.path.getsize(src_path)} bytes, does not "
                    f"fit its {limit}-byte slot"
                )
            if any(chunk):
                fh.seek(offset + pos)
                fh.write(chunk)
            pos += len(chunk)
    return pos


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--image", required=True)
    ap.add_argument("--kernel", required=True)
    ap.add_argument("--esp", required=True)
    ap.add_argument("--size-mb", type=int, default=512)
    args = ap.parse_args()

    total_sectors = os.path.getsize(args.image) // SECTOR
    if total_sectors * SECTOR != os.path.getsize(args.image):
        raise SystemExit("image size is not a whole number of sectors")
    if args.size_mb * 1024 * 1024 // SECTOR != total_sectors:
        raise SystemExit(
            f"image is {total_sectors} sectors, --size-mb {args.size_mb} expects "
            f"{args.size_mb * 1024 * 1024 // SECTOR}"
        )
    ksec = (os.path.getsize(args.kernel) + SECTOR - 1) // SECTOR
    if ksec == 0 or os.path.getsize(args.esp) == 0:
        raise SystemExit("empty kernel or ESP")

    with open(args.image, "r+b") as fh:
        fh.seek(0)
        mbr = fh.read(SECTOR)
        if len(mbr) != SECTOR:
            raise SystemExit("truncated MBR")

        # Find the FerrumFS partition, if the image has one. The ESP must stop
        # before it.
        fs_lba = None
        fs_end = 0
        for i in range(4):
            off = 446 + 16 * i
            plba, plen = struct.unpack_from("<II", mbr, off + 8)
            if mbr[off + 4] == FS_TYPE:
                fs_lba = plba
            if plba != 0:
                fs_end = max(fs_end, plba + plen)
        if fs_end > total_sectors:
            raise SystemExit(
                f"partition table ends at LBA {fs_end}, past image end {total_sectors}"
            )

        kend = KERNEL_LBA + ksec
        esp_lba = DEFAULT_ESP_LBA
        if kend + 8 > esp_lba:
            # Next 1 MiB boundary; leaves the kernel comfortably clear.
            esp_lba = ((kend + 2047) // 2048) * 2048
            if esp_lba < DEFAULT_ESP_LBA:
                esp_lba = DEFAULT_ESP_LBA

        if fs_lba is not None:
            esp_len = fs_lba - esp_lba
        else:
            esp_len = total_sectors - esp_lba

        if esp_len <= 0 or os.path.getsize(args.esp) > esp_len * SECTOR:
            # Not enough room between the kernel and the next partition for the
            # ESP. Keep the ESP where mkdisk put it and move the kernel after
            # all partitions instead; the BIOS loader follows the stage2
            # header LBA.
            kernel_lba = DEFAULT_ESP_LBA
            kernel_lba = max(
                kernel_lba + (os.path.getsize(args.esp) + SECTOR - 1) // SECTOR,
                fs_end,
            )
            kernel_lba = ((kernel_lba + 2047) // 2048) * 2048
            kend = kernel_lba + ksec
            if kend > total_sectors:
                raise SystemExit("kernel does not fit in the image")
            write_sparse(
                fh, args.kernel, kernel_lba * SECTOR, (total_sectors - kernel_lba) * SECTOR
            )
            if esp_lba != DEFAULT_ESP_LBA:
                write_sparse(
                    fh,
                    args.esp,
                    DEFAULT_ESP_LBA * SECTOR,
                    (fs_lba - DEFAULT_ESP_LBA) * SECTOR
                    if fs_lba is not None
                    else (total_sectors - DEFAULT_ESP_LBA) * SECTOR,
                )
            # Patch the stage2 kernel header (stage2 starts at LBA 1).
            hdr = struct.pack(
                "<8I", 0x4E52454B, kernel_lba, ksec, 0x01000000, 0, 0, 0, 0
            )
            fh.seek(SECTOR + 0x1F00)
            fh.write(hdr)
            fh.flush()
            os.fsync(fh.fileno())
            print(
                f"layout: kernel relocated to LBA {kernel_lba} (+{ksec} sectors), "
                f"ESP LBA {DEFAULT_ESP_LBA}"
            )
            return 0

        if kend > esp_lba:
            raise SystemExit("kernel still overlaps the ESP")
        if fs_lba is not None and esp_lba + esp_len > fs_lba:
            raise SystemExit("ESP extent crosses the data partition")

        # Rewrite payloads: mkdisk may have written the ESP over the kernel
        # tail.  Sparse writes keep the zero-filled tail as holes.
        write_sparse(
            fh, args.kernel, KERNEL_LBA * SECTOR, (total_sectors - KERNEL_LBA) * SECTOR
        )
        write_sparse(
            fh, args.esp, esp_lba * SECTOR, (total_sectors - esp_lba) * SECTOR
        )

        # Partition 1: bootable EFI System Partition at the computed LBA.
        entry = (
            bytes([0x80])
            + chs(esp_lba)
            + bytes([ESP_TYPE])
            + chs(esp_lba + esp_len - 1)
            + struct.pack("<II", esp_lba, esp_len)
        )
        fh.seek(446)
        fh.write(entry)
        fh.seek(510)
        fh.write(b"\x55\xaa")
        fh.flush()
        os.fsync(fh.fileno())
        print(
            f"layout: kernel LBA {KERNEL_LBA} +{kend - KERNEL_LBA} sectors, "
            f"ESP LBA {esp_lba} ({esp_len} sectors)"
        )
    return 0


if __name__ == "__main__":
    sys.exit(main())
