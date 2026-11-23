#!/usr/bin/env python3
"""Build the FerrumOS hybrid MBR disk image.

Layout: LBA 0 MBR, LBA 1..64 stage2, LBA 128.. kernel flat binary,
LBA 2048.. FAT32 ESP (type 0xEF, bootable), LBA 135168.. data partition
(type 0x99, FerrumFS2 only).
`tests/net/fix_layout.py` may move the ESP (and, only if it cannot fit, the
kernel) after this tool runs; it discovers the data partition from the MBR
and never assumes these values.

Payloads are copied sparsely: long runs of zero bytes stay holes in the
output file, so a 512 MiB image with a 384 MiB FFS2 partition costs only
the metadata plus the ESP's actual contents on disk.
"""
import argparse
import os
import struct
import sys

SECTOR = 512
STAGE2_SECTORS = 64
KERNEL_LBA = 128
ESP_LBA = 2048
FS_LBA = 135168  # 66 MiB, leaving a 65 MiB ESP slot at LBA 2048
HDR_OFF = 0x1F00
COPY_CHUNK = 1024 * 1024


def chs(lba: int) -> bytes:
    heads, spt = 255, 63
    c = lba // (heads * spt)
    h = (lba // spt) % heads
    s = (lba % spt) + 1
    return bytes([h, s | ((c >> 2) & 0xC0), c & 0xFF])


def write_sparse(f, path: str, offset: int, limit: int | None = None) -> int:
    """Copy `path` to `f` at `offset`, seeking over all-zero chunks.

    The destination is created with truncate()/seek(), so skipped ranges are
    holes on filesystems that support sparse files.  Returns bytes copied
    (including skipped zeroes).
    """
    pos = 0
    with open(path, "rb") as src:
        while True:
            chunk = src.read(COPY_CHUNK)
            if not chunk:
                break
            if limit is not None and pos + len(chunk) > limit:
                raise SystemExit(
                    f"{path} is {os.path.getsize(path)} bytes, does not fit its "
                    f"{limit}-byte slot"
                )
            if any(chunk):
                f.seek(offset + pos)
                f.write(chunk)
            pos += len(chunk)
    return pos


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--stage1", required=True)
    ap.add_argument("--stage2", required=True)
    ap.add_argument("--kernel", required=True)
    ap.add_argument("--efi", default=None, help="FAT32 ESP image")
    ap.add_argument("--fs", default=None, help="filesystem image for partition 2")
    ap.add_argument("--out", required=True)
    ap.add_argument("--size-mb", type=int, default=512)
    a = ap.parse_args()

    stage1 = bytearray(open(a.stage1, "rb").read())
    stage2 = bytearray(open(a.stage2, "rb").read())
    kernel = open(a.kernel, "rb").read()

    if len(stage1) != SECTOR:
        raise SystemExit(f"stage1 must be 512 bytes, got {len(stage1)}")
    if len(stage2) > STAGE2_SECTORS * SECTOR:
        raise SystemExit(f"stage2 too large: {len(stage2)}")
    if len(kernel) == 0:
        raise SystemExit("kernel is empty")
    if len(kernel) > 64 * 1024 * 1024:
        raise SystemExit("kernel exceeds 64 MiB reservation")
    if len(stage2) < HDR_OFF:
        stage2.extend(b"\0" * (HDR_OFF - len(stage2)))

    ksectors = (len(kernel) + SECTOR - 1) // SECTOR
    hdr = struct.pack("<8I", 0x4E52454B, KERNEL_LBA, ksectors, 0x01000000, 0, 0, 0, 0)
    stage2[HDR_OFF:HDR_OFF + len(hdr)] = hdr

    total_sectors = a.size_mb * 1024 * 1024 // SECTOR
    fs_size = os.path.getsize(a.fs) if a.fs else 0
    if fs_size:
        with open(a.fs, "rb") as f:
            magic = f.read(8)
        if magic != b"FFS2\r\n\0\0":
            raise SystemExit(
                f"{a.fs}: data partition must be FerrumFS2 (magic {magic!r}); "
                "no other on-disk data format is accepted")
    fs_lba = FS_LBA
    fs_sectors = (fs_size + SECTOR - 1) // SECTOR
    if fs_size:
        esp_sectors = fs_lba - ESP_LBA
        if fs_lba >= total_sectors:
            raise SystemExit(
                f"FFS2 LBA {fs_lba} is past the {total_sectors}-sector image"
            )
        if fs_sectors > total_sectors - fs_lba:
            raise SystemExit(
                f"FS image is {fs_sectors} sectors, only "
                f"{total_sectors - fs_lba} fit after LBA {fs_lba}"
            )
        if fs_sectors * SECTOR != fs_size:
            raise SystemExit("FS image is not a whole number of sectors")
    else:
        esp_sectors = total_sectors - ESP_LBA
    # MBR partition entry at 0x1BE
    entry = bytes([0x80]) + chs(ESP_LBA) + bytes([0xEF]) + chs(ESP_LBA + esp_sectors - 1)
    entry += struct.pack("<II", ESP_LBA, esp_sectors)
    assert len(entry) == 16
    stage1[446:462] = entry
    if fs_size:
        rentry = bytes([0x00]) + chs(fs_lba) + bytes([0x99]) + chs(fs_lba + fs_sectors - 1)
        rentry += struct.pack("<II", fs_lba, fs_sectors)
        assert len(rentry) == 16
        stage1[462:478] = rentry
    stage1[440:444] = struct.pack("<I", 0x46_45_52_52)  # disk signature "FERR"
    stage1[510:512] = b"\x55\xaa"

    with open(a.out, "wb") as f:
        # Sparse allocation: truncate first, then seek to each payload.
        f.truncate(total_sectors * SECTOR)
        f.seek(0)
        f.write(stage1)
        f.seek(SECTOR)
        f.write(stage2)
        f.seek(KERNEL_LBA * SECTOR)
        f.write(kernel)
        if a.efi:
            write_sparse(f, a.efi, ESP_LBA * SECTOR, esp_sectors * SECTOR)
        if fs_size:
            write_sparse(f, a.fs, fs_lba * SECTOR, fs_sectors * SECTOR)

    print(f"wrote {a.out}: {total_sectors*SECTOR//1024//1024} MiB, "
          f"kernel {len(kernel)} bytes / {ksectors} sectors, "
          f"ESP {esp_sectors} sectors, efi={'yes' if a.efi else 'no'}, "
          f"fs={'yes' if fs_size else 'no'}"
          + (f" (LBA {fs_lba}, {fs_sectors} sectors)" if fs_size else ""))
    return 0


if __name__ == "__main__":
    sys.exit(main())
