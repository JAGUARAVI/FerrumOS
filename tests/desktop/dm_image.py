#!/usr/bin/env python3
"""Build a disposable BIOS disk image from the sparse FFS2 partition.

The old DM gates copied the whole 512 MiB hybrid image and rewrote the 384 MiB
FFS2 partition through Python, which allocates every hole and fills a small
host disk.  `mkdisk.py` writes payloads sparsely, and `hostfs --put-list`
edits the FFS2 image in one transaction.  This is the same path the DE gate
uses, with a sparse FFS2 copy.
"""

from __future__ import annotations

import os
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
BUILD = os.path.join(ROOT, "build")
FS_BASE = os.path.join(BUILD, "ffs2.img")
KERNEL = os.path.join(BUILD, "kernel.bin")
STAGE1 = os.path.join(BUILD, "stage1.bin")
STAGE2 = os.path.join(BUILD, "stage2.bin")
HOSTFS = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")


def require(path: str) -> None:
    if not os.path.exists(path):
        raise SystemExit(f"missing {path}; run make")


def build_disk(work: str, files: list[tuple[str, str]]) -> str:
    for p in (FS_BASE, KERNEL, STAGE1, STAGE2, HOSTFS):
        require(p)
    fs = os.path.join(work, "ffs2.img")
    r = subprocess.run(["cp", "--sparse=always", FS_BASE, fs],
                       capture_output=True, text=True)
    if r.returncode != 0:
        raise SystemExit(f"cp --sparse=always failed: {r.stderr}")
    list_path = os.path.join(work, "puts.txt")
    with open(list_path, "w", encoding="utf-8") as f:
        for host, guest in files:
            if "\t" in host or "\n" in host or "\t" in guest or "\n" in guest:
                raise SystemExit(f"bad put path: {host!r} -> {guest!r}")
            f.write(f"{host}\t{guest}\n")
    r = subprocess.run([HOSTFS, "--image", fs, "--put-list", list_path],
                       capture_output=True, text=True)
    if r.returncode != 0:
        raise SystemExit(f"hostfs --put-list failed: {r.stdout}{r.stderr}")
    disk = os.path.join(work, "disk.img")
    r = subprocess.run([sys.executable, os.path.join(ROOT, "tools/mkdisk.py"),
                        "--stage1", STAGE1, "--stage2", STAGE2,
                        "--kernel", KERNEL, "--fs", fs, "--out", disk],
                       capture_output=True, text=True)
    if r.returncode != 0:
        raise SystemExit(f"mkdisk failed: {r.stdout}{r.stderr}")
    return disk
