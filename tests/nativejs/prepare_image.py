#!/usr/bin/env python3
"""Copy a FerrumOS disk image and inject host files into /disk.

The data partition is MBR type 0x99.  It may be FerrumFS1 (`build/ferrumfs.img`
fixture, hostfs) or FerrumFS2 (the default `build/ffs2.img`).  The partition
bytes are extracted, edited with the matching host tool, and written back.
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
FFS2_WRITE = os.path.join(ROOT, "ffs2", "target", "release", "ffs2-write")
FFS2_READ = os.path.join(ROOT, "ffs2", "target", "release", "ffs2-read")
FFS2_MAGIC = b"FFS2\r\n\x00\x00"
FFS1_MAGIC = b"FERRFS01"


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


def partition_kind(image: str) -> str:
    off, _ = fs_partition(image)
    with open(image, "rb") as f:
        f.seek(off)
        magic = f.read(8)
    if magic == FFS2_MAGIC:
        return "ffs2"
    if magic == FFS1_MAGIC:
        return "ferrumfs1"
    raise SystemExit(f"{image}: partition 2 is neither FFS2 nor FerrumFS1")


def ensure_tools(kind: str) -> None:
    if kind == "ferrumfs1":
        if not os.path.exists(HOSTFS):
            env = dict(os.environ)
            env["PATH"] = env.get("HOME", "/root") + "/.cargo/bin:" + env.get("PATH", "")
            subprocess.run(["cargo", "build", "--release"],
                           cwd=os.path.join(ROOT, "hostfs"), check=True, env=env,
                           stdout=subprocess.DEVNULL)
        return
    if not (os.path.exists(FFS2_WRITE) and os.path.exists(FFS2_READ)):
        env = dict(os.environ)
        env["PATH"] = env.get("HOME", "/root") + "/.cargo/bin:" + env.get("PATH", "")
        subprocess.run(["cargo", "build", "--release",
                        "--manifest-path", os.path.join(ROOT, "ffs2", "Cargo.toml")],
                       check=True, env=env, stdout=subprocess.DEVNULL)


def _ffs2_script(
    files: list[tuple[str, str]],
    existing_dirs: set[str],
    existing_files: set[str],
) -> str:
    lines: list[str] = []
    made: set[str] = set()
    for host, guest in files:
        parts = [p for p in guest.split("/") if p]
        path = ""
        for comp in parts[:-1]:
            path += "/" + comp
            if path not in made and path not in existing_dirs:
                lines.append(f"mkdir {path}")
            made.add(path)
        # The default image already has /bin (with js), so callers may inject
        # into existing directories.  Existing files are truncated first.
        if guest in existing_files:
            lines.append(f"truncate {guest} 0")
        else:
            lines.append(f"create {guest} 0755")
        lines.append(f"writefile {guest} 0 {host}")
    return "\n".join(lines) + "\n"


def put_files(image: str, files: list[tuple[str, str]]) -> None:
    """Inject `(host, guest)` pairs into the type-0x99 partition in place."""
    kind = partition_kind(image)
    ensure_tools(kind)
    off, size = fs_partition(image)
    with open(image, "r+b") as disk:
        disk.seek(off)
        fs = disk.read(size)
        with tempfile.NamedTemporaryFile(suffix=".ffs", delete=False) as tmp:
            tmp.write(fs)
            tmp_path = tmp.name
        try:
            if kind == "ferrumfs1":
                for host, guest in files:
                    r = subprocess.run(
                        [HOSTFS, "--image", tmp_path, "--put", host, guest],
                        capture_output=True,
                    )
                    if r.returncode != 0:
                        raise SystemExit(
                            f"hostfs --put {host} {guest} failed: "
                            + r.stderr.decode("utf-8", "replace"))
            else:
                existing_dirs: set[str] = set()
                existing_files: set[str] = set()
                for _, guest in files:
                    parts = [p for p in guest.split("/") if p]
                    path = ""
                    for comp in parts[:-1]:
                        path += "/" + comp
                        check = subprocess.run(
                            [FFS2_READ, "--image", tmp_path, "stat", path],
                            capture_output=True,
                        )
                        if check.returncode == 0:
                            existing_dirs.add(path)
                    check = subprocess.run(
                        [FFS2_READ, "--image", tmp_path, "stat", guest],
                        capture_output=True,
                    )
                    if check.returncode == 0:
                        existing_files.add(guest)
                r = subprocess.run(
                    [FFS2_WRITE, "--image", tmp_path, "--quiet"],
                    input=_ffs2_script(files, existing_dirs, existing_files),
                    text=True, capture_output=True,
                )
                if r.returncode != 0:
                    raise SystemExit(
                        f"ffs2-write failed: {r.stdout}{r.stderr}")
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
            os.unlink(tmp_path)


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
