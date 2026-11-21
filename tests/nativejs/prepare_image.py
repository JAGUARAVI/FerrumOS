#!/usr/bin/env python3
"""Copy the BIos/UEFI disk image and inject tests/nativejs/*.js into /disk.

FerrumFS lives in MBR partition type 0x99; hostfs only edits a raw FerrumFS
image, so extract the partition, edit it, and write it back.  This is the
same technique tests/linux/abi_test.py uses.
"""
from __future__ import annotations

import os
import shutil
import struct
import subprocess
import sys
import tempfile

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
BUILD = os.path.join(ROOT, "build")
HOSTFS = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")


def fs_partition(image: str) -> tuple[int, int]:
    with open(image, "rb") as f:
        mbr = f.read(512)
    for i in range(4):
        e = mbr[446 + 16 * i:446 + 16 * (i + 1)]
        if e[4] == 0x99:
            lba = struct.unpack("<I", e[8:12])[0]
            count = struct.unpack("<I", e[12:16])[0]
            return lba * 512, count * 512
    raise SystemExit(f"{image}: no FerrumFS partition (type 0x99)")


def prepare(src_image: str, dst_image: str, files: list[tuple[str, str]]) -> str:
    if not os.path.exists(HOSTFS):
        raise SystemExit("hostfs missing; run `make hostfs`")
    shutil.copyfile(src_image, dst_image)
    off, size = fs_partition(dst_image)
    with open(dst_image, "r+b") as disk:
        disk.seek(off)
        fs = disk.read(size)
        with tempfile.NamedTemporaryFile(suffix=".ffs", delete=False) as tmp:
            tmp.write(fs)
            tmp_path = tmp.name
        try:
            for host, guest in files:
                r = subprocess.run(
                    [HOSTFS, "--image", tmp_path, "--put", host, guest],
                    capture_output=True,
                )
                if r.returncode != 0:
                    sys.stderr.write(r.stderr.decode("utf-8", "replace"))
                    raise SystemExit(f"hostfs --put {host} {guest} failed")
            with open(tmp_path, "rb") as f:
                data = f.read()
            if len(data) < size:
                data += b"\0" * (size - len(data))
            disk.seek(off)
            disk.write(data[:size])
        finally:
            os.unlink(tmp_path)
    return dst_image


def main() -> int:
    ap_import = __import__("argparse")
    ap = ap_import.ArgumentParser()
    ap.add_argument("--image", default=os.path.join(BUILD, "ferrum-bios.img"))
    ap.add_argument("--out", default=os.path.join(BUILD, "nativejs.img"))
    ap.add_argument("scripts", nargs="*", default=None)
    args = ap.parse_args()
    scripts = args.scripts
    if not scripts:
        scripts = []
        for sub in ("nativejs", "dom"):
            d = os.path.join(ROOT, "tests", sub)
            if os.path.isdir(d):
                scripts.extend(
                    os.path.join(d, n) for n in sorted(os.listdir(d)) if n.endswith(".js")
                )
    files = [(s, "/" + os.path.basename(s)) for s in scripts]
    prepare(args.image, args.out, files)
    print(f"prepared {args.out}: " + ", ".join(g for _, g in files))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
