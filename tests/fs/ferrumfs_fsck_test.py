#!/usr/bin/env python3
"""FerrumFS1 host consistency-checker test (`hostfs --check`).

Builds a clean 64 MiB image, seeds files and a subdirectory, and verifies:

  * the clean image passes;
  * clearing the root inode bitmap bit is reported;
  * an out-of-range direct block pointer is reported;
  * an allocated but unreachable inode is reported;
  * clearing a referenced data block's bitmap bit is reported;
  * two inode pointers to the same block are reported as a double reference.

This is host-only (no QEMU).  Evidence goes to ``build/fs-ferrumfs-fsck.log``.
"""

from __future__ import annotations

import os
import re
import shutil
import struct
import subprocess
import sys
import tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
BUILD = os.path.join(ROOT, "build")
HOSTFS = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
MKFS = os.path.join(ROOT, "tools", "mkfs.py")
LOG = os.path.join(BUILD, "fs-ferrumfs-fsck.log")
BLOCK = 4096


def run(cmd):
    return subprocess.run(cmd, capture_output=True, text=True, check=False)


def parse_sb(data: bytearray):
    magic = bytes(data[0:8])
    if magic != b"FERRFS01":
        raise RuntimeError(f"bad superblock magic {magic!r}")
    get = lambda off: struct.unpack_from("<I", data, off)[0]
    return {
        "total_blocks": get(0x10),
        "inode_count": get(0x14),
        "block_bitmap": get(0x18),
        "inode_bitmap": get(0x20),
        "inode_table": get(0x28),
        "data_start": get(0x30),
    }


def inode_offset(sb, ino):
    return sb["inode_table"] * BLOCK + (ino - 1) * 128


def set_bit(buf: bytearray, base: int, bit: int) -> None:
    buf[base + bit // 8] |= 1 << (bit % 8)


def clear_bit(buf: bytearray, base: int, bit: int) -> None:
    buf[base + bit // 8] &= ~(1 << (bit % 8)) & 0xFF


def check(path):
    return run([HOSTFS, "--image", path, "--check"])


def main() -> int:
    if not os.path.exists(HOSTFS):
        print(f"missing {HOSTFS}; run `make hostfs`")
        return 2
    work = tempfile.mkdtemp(prefix="ferrum-fsck-")
    failures: list[str] = []
    notes: list[str] = []
    try:
        base = os.path.join(work, "base.img")
        r = run([sys.executable, MKFS, base, "--size-mb", "64"])
        if r.returncode != 0:
            raise RuntimeError(f"mkfs failed: {r.stdout}{r.stderr}")
        small = os.path.join(work, "small.txt")
        with open(small, "wb") as f:
            f.write(b"clean-ferrumfs\n")
        large = os.path.join(work, "large.bin")
        with open(large, "wb") as f:
            f.write(bytes((i * 37) & 0xFF for i in range(9000)))
        for host, guest in ((small, "/hello.txt"), (small, "/dir/nested.txt"),
                            (large, "/large.bin")):
            r = run([HOSTFS, "--image", base, "--put", host, guest])
            if r.returncode != 0:
                raise RuntimeError(f"hostfs --put {guest}: {r.stderr}")
            notes.append(r.stdout.strip())

        clean = check(base)
        if clean.returncode != 0 or "PASS clean" not in clean.stdout:
            failures.append(f"clean image did not pass:\n{clean.stdout}{clean.stderr}")
        else:
            notes.append(clean.stdout.strip().splitlines()[-1])

        data = bytearray(open(base, "rb").read())
        sb = parse_sb(data)
        root_off = inode_offset(sb, 1)
        root_direct0 = struct.unpack_from("<I", data, root_off + 0x08)[0]
        m = re.search(r"inode (\d+)", next(
            n for n in notes if "/large.bin" in n))
        large_ino = int(m.group(1)) if m else 0
        if large_ino:
            large_off = inode_offset(sb, large_ino)
            large_direct = list(struct.unpack_from("<3I", data, large_off + 0x08))
        else:
            large_direct = [0, 0, 0]

        def case(tag, mutate, expect):
            path = os.path.join(work, tag + ".img")
            buf = bytearray(data)
            mutate(buf)
            with open(path, "wb") as f:
                f.write(buf)
            out = check(path)
            text = out.stdout + out.stderr
            if out.returncode == 0:
                failures.append(f"{tag}: corrupt image passed the checker")
            for needle in expect:
                if needle not in text:
                    failures.append(f"{tag}: missing {needle!r} in:\n{text}")
            notes.append(f"{tag}: rc={out.returncode}, "
                         + next((line.strip() for line in out.stdout.splitlines()
                                 if "ERROR" in line), "no ERROR line"))

        def missing_root_inode(buf):
            clear_bit(buf, sb["inode_bitmap"] * BLOCK, 1)

        def out_of_range(buf):
            struct.pack_into("<I", buf, large_off + 0x08,
                             sb["total_blocks"] + 10)

        def leaked_inode(buf):
            set_bit(buf, sb["inode_bitmap"] * BLOCK, 1000)

        def missing_block(buf):
            clear_bit(buf, sb["block_bitmap"] * BLOCK, large_direct[1])

        def double_block(buf):
            struct.pack_into("<I", buf, large_off + 0x0C, large_direct[0])

        # This one is rejected by mount validation (root inode unallocated).
        case("inode-bitmap", missing_root_inode, ["RESULT: FAIL"])
        if large_ino and large_direct[1] and large_direct[2]:
            case("bad-pointer", out_of_range, ["outside data area"])
            case("block-bitmap", missing_block,
                 [f"block {large_direct[1]}", "referenced but not allocated"])
            case("double-block", double_block, ["referenced 2 times"])
        else:
            failures.append("large file has no direct[1]/direct[2] blocks")
        case("inode-leak", leaked_inode,
             ["inode 1000", "allocated but unreachable"])
    finally:
        shutil.rmtree(work, ignore_errors=True)

    with open(LOG, "w") as f:
        f.write("FerrumFS1 host consistency checker test\n")
        for n in notes:
            f.write(f"  {n}\n")
        for fail in failures:
            f.write(f"  FAIL {fail}\n")
        f.write("RESULT: FAIL\n" if failures else "RESULT: PASS\n")

    print("FerrumFS1 host consistency checker test")
    for n in notes:
        print(f"  {n}")
    for fail in failures:
        print("  FAIL", fail)
    if failures:
        print("  RESULT: FAIL")
        print(f"  log: {LOG}")
        return 1
    print("  PASS clean image and five corruption classes detected")
    print("  RESULT: PASS")
    print(f"  log: {LOG}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
