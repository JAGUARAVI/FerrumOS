#!/usr/bin/env python3
"""Copy a FerrumOS disk image and inject host files into /disk.

The data partition is MBR type 0x99 and carries FerrumFS2.  The partition
bytes are extracted, edited with the FFS2 host tool (`hostfs`), and written
back.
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
FFS2_MAGIC = b"FFS2\r\n\x00\x00"


def fs_partition(image: str) -> tuple[int, int]:
    with open(image, "rb") as f:
        mbr = f.read(512)
    for i in range(4):
        e = mbr[446 + 16 * i:446 + 16 * (i + 1)]
        if e[4] == 0x99:
            lba = struct.unpack("<I", e[8:12])[0]
            count = struct.unpack("<I", e[12:16])[0]
            return lba * 512, count * 512
    raise SystemExit(f"{image}: no data partition (type 0x99)")


def check_partition(image: str) -> None:
    off, _ = fs_partition(image)
    with open(image, "rb") as f:
        f.seek(off)
        magic = f.read(8)
    if magic != FFS2_MAGIC:
        raise SystemExit(f"{image}: partition 2 is not FerrumFS2 (magic {magic!r})")


def ensure_tools() -> None:
    if os.path.exists(HOSTFS):
        return
    env = dict(os.environ)
    env["PATH"] = env.get("HOME", "/root") + "/.cargo/bin:" + env.get("PATH", "")
    subprocess.run(["cargo", "build", "--release"],
                   cwd=os.path.join(ROOT, "hostfs"), check=True, env=env,
                   stdout=subprocess.DEVNULL)


def put_files(image: str, files: list[tuple[str, str]]) -> None:
    """Inject `(host, guest)` pairs into the type-0x99 partition in place."""
    check_partition(image)
    ensure_tools()
    off, size = fs_partition(image)
    with open(image, "r+b") as disk:
        disk.seek(off)
        fs = disk.read(size)
        with tempfile.NamedTemporaryFile(suffix=".ffs", delete=False) as tmp:
            tmp.write(fs)
            tmp_path = tmp.name
        list_path = tmp_path + ".puts"
        try:
            with open(list_path, "w") as f:
                for host, guest in files:
                    f.write(f"{host}\t{guest}\n")
            r = subprocess.run(
                [HOSTFS, "--image", tmp_path, "--put-list", list_path],
                capture_output=True, text=True,
            )
            if r.returncode != 0:
                raise SystemExit(
                    f"hostfs --put-list failed: {r.stdout}{r.stderr}")
            with open(tmp_path, "rb") as f:
                data = f.read()
            if len(data) < size:
                data += b"\0" * (size - len(data))
            if len(data) > size:
                raise SystemExit(
                    f"edited filesystem {len(data)} > partition {size} bytes")
            disk.seek(off)
            disk.write(data)
        finally:
            for p in (tmp_path, list_path):
                try:
                    os.unlink(p)
                except OSError:
                    pass


def prepare(src_image: str, dst_image: str, files: list[tuple[str, str]]) -> str:
    shutil.copyfile(src_image, dst_image)
    put_files(dst_image, files)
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
