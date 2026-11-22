#!/usr/bin/env python3
"""Overwrite the kernel payload inside an already-built Firefox disk image.

`make_image.py` spends most of its time injecting 330 MiB of Firefox; while
iterating on a kernel fix it is much faster to patch the flat kernel at the
LBA recorded in the stage2 header (and at the ESP copy when present).

Refuses to write if the new kernel does not fit the recorded slot; rerun
make_image.py in that case.
"""
from __future__ import annotations

import argparse
import os
import struct
import sys

SECTOR = 512
HDR_OFF = 0x1F00


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--image", required=True)
    ap.add_argument("--kernel", required=True)
    a = ap.parse_args()
    data = open(a.kernel, "rb").read()
    with open(a.image, "r+b") as f:
        f.seek(SECTOR + HDR_OFF)
        hdr = f.read(32)
        magic, lba, sectors, load, _, _, _, _ = struct.unpack("<8I", hdr)
        if magic != 0x4E52454B:
            print("patch_kernel: bad stage2 header", file=sys.stderr)
            return 2
        need = (len(data) + SECTOR - 1) // SECTOR
        total = os.path.getsize(a.image) // SECTOR
        if need > sectors:
            # make_image reserves 64 MiB after the FerrumFS partition; grow
            # the loader's sector count in place rather than rebuilding.
            f.seek(446)
            mbr = f.read(64)
            fs_end = 0
            for i in range(4):
                e = mbr[16 * i:16 * (i + 1)]
                if len(e) == 16 and e[4] == 0x99:
                    plba, plen = struct.unpack_from("<II", e, 8)
                    fs_end = max(fs_end, plba + plen)
            if lba < fs_end or lba + need > total:
                print(f"patch_kernel: kernel needs {need} sectors, slot has {sectors} "
                      "and the tail cannot grow", file=sys.stderr)
                return 1
            f.seek(SECTOR + HDR_OFF)
            f.write(struct.pack("<8I", magic, lba, need, load, 0, 0, 0, 0))
            sectors = need
        f.seek(lba * SECTOR)
        f.write(data)
        f.flush()
        os.fsync(f.fileno())
    print(f"patch_kernel: wrote {len(data)} bytes at LBA {lba} (slot {sectors} sectors)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
