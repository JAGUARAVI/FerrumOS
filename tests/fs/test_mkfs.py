#!/usr/bin/env python3
"""Independent validation of tools/mkfs.py output.

This file intentionally does not import tools/mkfs.py: it parses the image
from raw bytes and re-derives every superblock, bitmap, inode and directory
field from the format documented in kernel/src/ferrumfs.rs.  If the writer and
the reader drift apart, this test fails even when mkfs's own self-test passes.

Run with:
    python3 tests/fs/test_mkfs.py -v
"""

import hashlib
import os
import struct
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
MKFS = ROOT / "tools" / "mkfs.py"

BLOCK = 4096
MAGIC = b"FERRFS01"
INODE_SIZE = 128
ROOT_INO = 1
MODE_DIR = 0x41ED
FT_DIR = 2


class ImageError(AssertionError):
    pass


def fnv1a(data: bytes) -> int:
    h = 0x811C9DC5
    for b in data:
        h = ((h ^ b) * 0x01000193) & 0xFFFFFFFF
    return h


def derive_layout(total_blocks: int) -> dict:
    """Independent restatement of the documented deterministic layout."""
    raw = min(max(total_blocks // 8, 64), 4096)
    inode_count = ((raw + 31) // 32) * 32
    block_bitmap = 1
    block_bitmap_blocks = (total_blocks + 32767) // 32768
    inode_bitmap = block_bitmap + block_bitmap_blocks
    inode_bitmap_blocks = (inode_count + 32767) // 32768
    inode_table = inode_bitmap + inode_bitmap_blocks
    inode_table_blocks = (inode_count * INODE_SIZE + BLOCK - 1) // BLOCK
    data_start = inode_table + inode_table_blocks
    return {
        "total_blocks": total_blocks,
        "inode_count": inode_count,
        "block_bitmap": block_bitmap,
        "block_bitmap_blocks": block_bitmap_blocks,
        "inode_bitmap": inode_bitmap,
        "inode_bitmap_blocks": inode_bitmap_blocks,
        "inode_table": inode_table,
        "inode_table_blocks": inode_table_blocks,
        "data_start": data_start,
    }


class ParsedImage:
    def __init__(self, path: Path):
        self.path = path
        self.data = path.read_bytes()
        if len(self.data) < BLOCK or len(self.data) % BLOCK:
            raise ImageError("image is not a positive multiple of 4096 bytes")
        self.sb = self._parse_superblock()
        self.layout = derive_layout(self.sb["total_blocks"])
        if self.layout["total_blocks"] * BLOCK != len(self.data):
            raise ImageError("file size does not match superblock total_blocks")
        for key, want in self.layout.items():
            if self.sb[key] != want:
                raise ImageError(
                    f"superblock {key}={self.sb[key]} != independently derived {want}"
                )

    def block(self, lba: int) -> bytes:
        off = lba * BLOCK
        return self.data[off : off + BLOCK]

    def _parse_superblock(self) -> dict:
        blk = self.data[:BLOCK]
        if blk[:8] != MAGIC:
            raise ImageError("bad magic")
        if struct.unpack_from("<I", blk, 0x40)[0] != fnv1a(blk[:0x40]):
            raise ImageError("bad superblock checksum")
        names = (
            "version",
            "block_size",
            "total_blocks",
            "inode_count",
            "block_bitmap",
            "block_bitmap_blocks",
            "inode_bitmap",
            "inode_bitmap_blocks",
            "inode_table",
            "inode_table_blocks",
            "data_start",
            "root_inode",
            "free_blocks",
            "free_inodes",
        )
        values = struct.unpack_from("<14I", blk, 8)
        sb = dict(zip(names, values))
        sb["checksum"] = struct.unpack_from("<I", blk, 0x40)[0]
        sb["created_mtime"] = struct.unpack_from("<Q", blk, 0x44)[0]
        if sb["version"] != 1:
            raise ImageError("bad version")
        if sb["block_size"] != BLOCK:
            raise ImageError("bad block size")
        if sb["root_inode"] != ROOT_INO:
            raise ImageError("root inode is not 1")
        return sb

    def inode(self, ino: int) -> dict:
        layer = self.layout
        if not 1 <= ino <= layer["inode_count"]:
            raise ImageError(f"inode {ino} out of range")
        blk = layer["inode_table"] + (ino - 1) // 32
        off = ((ino - 1) % 32) * INODE_SIZE
        raw = self.block(blk)[off : off + INODE_SIZE]
        if len(raw) != INODE_SIZE:
            raise ImageError("truncated inode")
        mode, links, size = struct.unpack_from("<HHI", raw, 0)
        direct = list(struct.unpack_from("<12I", raw, 8))
        indirect, mtime, flags, double_indirect = struct.unpack_from("<IQII", raw, 56)
        return {
            "mode": mode,
            "links": links,
            "size": size,
            "direct": direct,
            "indirect": indirect,
            "mtime": mtime,
            "flags": flags,
            "double_indirect": double_indirect,
            "raw": raw,
        }

    def used_blocks(self) -> list:
        out = []
        for b in range(self.sb["total_blocks"]):
            bmi = b // (BLOCK * 8)
            bm = self.block(self.layout["block_bitmap"] + bmi)
            bit = b % (BLOCK * 8)
            if bm[bit // 8] & (1 << (bit % 8)):
                out.append(b)
        return out

    def dirents(self, lba: int) -> list:
        blk = self.block(lba)
        out = []
        off = 0
        while off < BLOCK:
            if off + 8 > BLOCK:
                raise ImageError("dirent header past block end")
            ino, rec, name_len, typ = struct.unpack_from("<IHBB", blk, off)
            if rec < 8 or rec % 4 or off + rec > BLOCK or name_len > rec - 8:
                raise ImageError(f"bad dirent at offset {off}")
            out.append(
                {
                    "off": off,
                    "inode": ino,
                    "rec_len": rec,
                    "name_len": name_len,
                    "type": typ,
                    "name": blk[off + 8 : off + 8 + name_len],
                }
            )
            off += rec
        return out


class MkfsTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.tmp = tempfile.TemporaryDirectory(prefix="ferrumfs-test-")
        cls.image_path = Path(cls.tmp.name) / "default.img"
        cls.run_mkfs(cls.image_path)

    @classmethod
    def tearDownClass(cls):
        cls.tmp.cleanup()

    @classmethod
    def run_mkfs(cls, path: Path, *extra: str):
        cmd = [sys.executable, str(MKFS), str(path), *extra]
        return subprocess.run(cmd, capture_output=True, text=True, check=False)

    def test_default_size_and_layout(self):
        self.assertEqual(self.image_path.stat().st_size, 16 * 1024 * 1024)
        img = ParsedImage(self.image_path)
        self.assertEqual(img.sb["total_blocks"], 4096)
        self.assertEqual(img.sb["inode_count"], 512)
        self.assertEqual(img.sb["block_bitmap"], 1)
        self.assertEqual(img.sb["block_bitmap_blocks"], 1)
        self.assertEqual(img.sb["inode_bitmap"], 2)
        self.assertEqual(img.sb["inode_bitmap_blocks"], 1)
        self.assertEqual(img.sb["inode_table"], 3)
        self.assertEqual(img.sb["inode_table_blocks"], 16)
        self.assertEqual(img.sb["data_start"], 19)
        self.assertEqual(img.sb["root_inode"], 1)
        self.assertEqual(img.sb["free_blocks"], 4096 - 19 - 1)
        self.assertEqual(img.sb["free_inodes"], 511)
        self.assertEqual(img.sb["created_mtime"], 0)

    def test_block_bitmap(self):
        img = ParsedImage(self.image_path)
        used = img.used_blocks()
        # Metadata blocks 0..data_start-1 plus the root data block.
        self.assertEqual(used, list(range(img.layout["data_start"] + 1)))
        self.assertEqual(img.sb["total_blocks"] - len(used), img.sb["free_blocks"])
        # Trailing bits in the bitmap block are clear (deterministic zeros).
        bm = img.block(img.layout["block_bitmap"])
        for byte in bm[img.sb["total_blocks"] // 8 + 1 :]:
            self.assertEqual(byte, 0)

    def test_inode_bitmap_and_table(self):
        img = ParsedImage(self.image_path)
        ib = img.block(img.layout["inode_bitmap"])
        set_inodes = [
            i for i in range(img.sb["inode_count"]) if ib[i // 8] & (1 << (i % 8))
        ]
        self.assertEqual(set_inodes, [ROOT_INO])
        self.assertEqual(img.sb["inode_count"] - 1, img.sb["free_inodes"])

        # Inode 0 and every inode after the root are zero.
        for ino in range(1, img.sb["inode_count"] + 1):
            parsed = img.inode(ino)
            if ino == ROOT_INO:
                continue
            self.assertEqual(parsed["raw"], b"\0" * INODE_SIZE, f"inode {ino} not zero")

    def test_root_inode(self):
        img = ParsedImage(self.image_path)
        root = img.inode(ROOT_INO)
        self.assertEqual(root["mode"], MODE_DIR)
        self.assertEqual(root["links"], 2)
        self.assertEqual(root["size"], BLOCK)
        self.assertEqual(root["direct"][0], img.layout["data_start"])
        self.assertEqual(root["direct"][1:], [0] * 11)
        self.assertEqual(root["indirect"], 0)
        self.assertEqual(root["double_indirect"], 0)
        self.assertEqual(root["flags"], 0)

    def test_root_directory_entries(self):
        img = ParsedImage(self.image_path)
        entries = img.dirents(img.layout["data_start"])
        self.assertEqual(len(entries), 2, "root should contain exactly . and ..")
        dot, dotdot = entries
        self.assertEqual(dot["name"], b".")
        self.assertEqual(dot["inode"], ROOT_INO)
        self.assertEqual(dot["rec_len"], 12)
        self.assertEqual(dot["off"], 0)
        self.assertEqual(dot["type"], FT_DIR)
        self.assertEqual(dotdot["name"], b"..")
        self.assertEqual(dotdot["inode"], ROOT_INO)
        self.assertEqual(dotdot["rec_len"], BLOCK - 12)
        self.assertEqual(dotdot["off"], 12)
        self.assertEqual(dotdot["type"], FT_DIR)
        self.assertEqual(dot["off"] + dot["rec_len"], dotdot["off"])
        self.assertEqual(dotdot["off"] + dotdot["rec_len"], BLOCK)
        self.assertTrue(dot["name_len"] == 1 and dotdot["name_len"] == 2)

    def test_deterministic_output(self):
        path2 = Path(self.tmp.name) / "again.img"
        r = self.run_mkfs(path2)
        self.assertEqual(r.returncode, 0, r.stderr)
        a = self.image_path.read_bytes()
        b = path2.read_bytes()
        self.assertEqual(
            hashlib.sha256(a).hexdigest(),
            hashlib.sha256(b).hexdigest(),
            "two mkfs runs differ",
        )
        self.assertEqual(a, b)

    def test_self_test_mode(self):
        r = subprocess.run(
            [sys.executable, str(MKFS), "--self-test"],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertIn("self-test pass", r.stdout.lower())
        self.assertIn("data_start=19", r.stdout)

    def test_large_384mib_layout(self):
        path = Path(self.tmp.name) / "large.img"
        r = self.run_mkfs(path, "--size-mb", "384")
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertEqual(path.stat().st_size, 384 * 1024 * 1024)
        img = ParsedImage(path)
        self.assertEqual(img.sb["total_blocks"], 98304)
        self.assertEqual(img.sb["inode_count"], 4096)
        self.assertEqual(img.sb["block_bitmap"], 1)
        self.assertEqual(img.sb["block_bitmap_blocks"], 3)
        self.assertEqual(img.sb["inode_bitmap"], 4)
        self.assertEqual(img.sb["inode_bitmap_blocks"], 1)
        self.assertEqual(img.sb["inode_table"], 5)
        self.assertEqual(img.sb["inode_table_blocks"], 128)
        self.assertEqual(img.sb["data_start"], 133)
        self.assertEqual(img.sb["free_blocks"], 98304 - 133 - 1)
        self.assertEqual(img.sb["free_inodes"], 4095)
        self.assertEqual(img.inode(ROOT_INO)["double_indirect"], 0)
        self.assertEqual(img.inode(ROOT_INO)["direct"][0], 133)
        self.assertEqual(img.used_blocks(), list(range(134)))

    def test_small_image_layout(self):
        path = Path(self.tmp.name) / "small.img"
        r = self.run_mkfs(path, "--size-mb", "1")
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertEqual(path.stat().st_size, 1024 * 1024)
        img = ParsedImage(path)
        # 1 MiB = 256 blocks; derived inode count is clamp(32,64) = 64.
        self.assertEqual(img.sb["total_blocks"], 256)
        self.assertEqual(img.sb["inode_count"], 64)
        self.assertEqual(img.sb["data_start"], 5)
        self.assertEqual(img.sb["free_blocks"], 256 - 6)
        self.assertEqual(img.inode(ROOT_INO)["direct"][0], 5)
        entries = img.dirents(5)
        self.assertEqual([e["name"] for e in entries], [b".", b".."])

    def test_tiny_image_rejected(self):
        path = Path(self.tmp.name) / "tiny.img"
        r = self.run_mkfs(path, "--size-mb", "0")
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("error", (r.stdout + r.stderr).lower())

    def test_independent_corruption_detection(self):
        # Sanity-check the validator used above: flipping magic/checksum must
        # be visible to it (this does not touch mkfs.py).
        path = Path(self.tmp.name) / "corrupt.img"
        r = self.run_mkfs(path)
        self.assertEqual(r.returncode, 0, r.stderr)
        data = bytearray(path.read_bytes())
        data[0] ^= 0xFF
        bad = Path(self.tmp.name) / "bad.img"
        bad.write_bytes(data)
        with self.assertRaises(ImageError):
            ParsedImage(bad)


if __name__ == "__main__":
    unittest.main(verbosity=2)
