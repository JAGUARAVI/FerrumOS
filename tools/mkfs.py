#!/usr/bin/env python3
"""Create a FerrumFS v1 image.

FerrumFS is the persistent filesystem used by FerrumOS (kernel/src/ferrumfs.rs).
This tool is an independent implementation of the on-disk format: it writes
exactly the same deterministic metadata layout that the Rust `format()` helper
uses, so a host test can format with either side and mount with the other.

Layout (all integers little-endian, 4096-byte blocks):

    block 0              superblock
    block 1 ..           block bitmap, one bit per block (LSB first)
    ...                  inode bitmap, one bit per inode
    ...                  inode table, 128-byte inodes (32 per block)
    data_start ..        data blocks; root directory lives in data_start

Inodes carry 12 direct block numbers, one single-indirect block and one
double-indirect block (offset 0x48).  The double-indirect word is written as
zero; mkfs only creates the root directory inode.

The default image is 16 MiB.  Metadata is fully deterministic: the creation
timestamp defaults to 0 and no host state leaks into the image.

Usage:
    tools/mkfs.py IMAGE [--size-mb N]
    tools/mkfs.py --self-test [IMAGE]
"""

import argparse
import hashlib
import os
import struct
import sys
import tempfile

BLOCK = 4096
MAGIC = b"FERRFS01"
VERSION = 1
INODE_SIZE = 128
INODES_PER_BLOCK = BLOCK // INODE_SIZE
DIRECT_BLOCKS = 12
INDIRECT_ENTRIES = BLOCK // 4
MAX_INODE_COUNT = 4096
ROOT_INO = 1

S_IFDIR = 0x4000
MODE_DIR = 0x41ED  # 040755
MODE_FILE = 0x81A4  # 0100644
FT_REG = 1
FT_DIR = 2

# Superblock offsets (see kernel/src/ferrumfs.rs).
SB_MAGIC = 0x00
SB_VERSION = 0x08
SB_BLOCK_SIZE = 0x0C
SB_TOTAL_BLOCKS = 0x10
SB_INODE_COUNT = 0x14
SB_BLOCK_BITMAP = 0x18
SB_BLOCK_BITMAP_BLOCKS = 0x1C
SB_INODE_BITMAP = 0x20
SB_INODE_BITMAP_BLOCKS = 0x24
SB_INODE_TABLE = 0x28
SB_INODE_TABLE_BLOCKS = 0x2C
SB_DATA_START = 0x30
SB_ROOT_INODE = 0x34
SB_FREE_BLOCKS = 0x38
SB_FREE_INODES = 0x3C
SB_CHECKSUM = 0x40
SB_CREATED_MTIME = 0x44
SB_CHECKSUM_LEN = 0x40

SUPERBLOCK_FIELDS = (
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


class MkfsError(Exception):
    pass


def fnv1a(data: bytes) -> int:
    h = 0x811C9DC5
    for b in data:
        h = ((h ^ b) * 0x01000193) & 0xFFFFFFFF
    return h


def layout(total_blocks: int) -> dict:
    """Mirror of ferrumfs::layout()."""
    if total_blocks < 8:
        raise MkfsError("device is too small (need at least 8 blocks / 32 KiB)")
    raw = min(max(total_blocks // 8, 64), MAX_INODE_COUNT)
    inode_count = ((raw + 31) // 32) * 32
    block_bitmap = 1
    block_bitmap_blocks = (total_blocks + BLOCK * 8 - 1) // (BLOCK * 8)
    inode_bitmap = block_bitmap + block_bitmap_blocks
    inode_bitmap_blocks = (inode_count + BLOCK * 8 - 1) // (BLOCK * 8)
    inode_table = inode_bitmap + inode_bitmap_blocks
    inode_table_blocks = (inode_count * INODE_SIZE + BLOCK - 1) // BLOCK
    data_start = inode_table + inode_table_blocks
    if data_start + 1 > total_blocks:
        raise MkfsError("device is too small for metadata + root directory")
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


def pack_inode(
    mode: int,
    links: int,
    size: int,
    direct,
    indirect: int,
    mtime: int,
    double_indirect: int = 0,
) -> bytes:
    if len(direct) != DIRECT_BLOCKS:
        raise MkfsError("bad direct block count")
    raw = struct.pack(
        "<HHI12IIQII",
        mode,
        links,
        size,
        *direct,
        indirect,
        mtime,
        0,  # flags
        double_indirect,
    )
    assert len(raw) == 76
    assert struct.unpack_from("<I", raw, 0x48)[0] == double_indirect
    return raw + b"\0" * (INODE_SIZE - len(raw))


def pack_dirent(inode: int, rec_len: int, name: bytes, typ: int) -> bytes:
    if not 1 <= len(name) <= 255:
        raise MkfsError("bad directory entry name length")
    raw = struct.pack("<IHBB", inode, rec_len, len(name), typ) + name
    if len(raw) > rec_len or rec_len % 4:
        raise MkfsError("bad directory entry record length")
    return raw + b"\0" * (rec_len - len(raw))


def pack_superblock(lay: dict, free_blocks: int, free_inodes: int, created: int) -> bytes:
    head = struct.pack(
        "<8s14I",
        MAGIC,
        VERSION,
        BLOCK,
        lay["total_blocks"],
        lay["inode_count"],
        lay["block_bitmap"],
        lay["block_bitmap_blocks"],
        lay["inode_bitmap"],
        lay["inode_bitmap_blocks"],
        lay["inode_table"],
        lay["inode_table_blocks"],
        lay["data_start"],
        ROOT_INO,
        free_blocks,
        free_inodes,
    )
    assert len(head) == SB_CHECKSUM_LEN
    crc = fnv1a(head)
    record = head + struct.pack("<IQ", crc, created)
    return record + b"\0" * (BLOCK - len(record))


def set_bit(buf: bytearray, bit: int) -> None:
    buf[bit // 8] |= 1 << (bit % 8)


def make_image(path: str, size_mb: int = 16, created: int = 0) -> dict:
    """Write a fresh image.  Returns the layout dictionary."""
    if size_mb <= 0:
        raise MkfsError("--size-mb must be positive")
    total = size_mb * 1024 * 1024 // BLOCK
    lay = layout(total)
    free_blocks = total - lay["data_start"] - 1
    free_inodes = lay["inode_count"] - 1

    with open(path, "wb") as f:
        # Zeros everywhere; sparse files are fine and stay deterministic.
        f.truncate(total * BLOCK)

        # Block bitmap: superblock + bitmaps + inode table + root data block.
        bm = bytearray(BLOCK)
        for block in range(lay["data_start"] + 1):
            set_bit(bm, block)
        f.seek(lay["block_bitmap"] * BLOCK)
        f.write(bm)

        # Inode bitmap: only inode 1 (root).
        ib = bytearray(BLOCK)
        set_bit(ib, ROOT_INO)
        f.seek(lay["inode_bitmap"] * BLOCK)
        f.write(ib)

        # Inode table: root inode at index 1 (offset 128 of the first block).
        table = bytearray(BLOCK)
        direct = [0] * DIRECT_BLOCKS
        direct[0] = lay["data_start"]
        root_inode = pack_inode(
            MODE_DIR, 2, BLOCK, direct, 0, created
        )
        off = ((ROOT_INO - 1) % INODES_PER_BLOCK) * INODE_SIZE
        table[off : off + INODE_SIZE] = root_inode
        f.seek(lay["inode_table"] * BLOCK)
        f.write(table)

        # Root directory: "." then ".." (both inode 1), filling the block.
        data = bytearray(BLOCK)
        data[0:12] = pack_dirent(ROOT_INO, 12, b".", FT_DIR)
        data[12:BLOCK] = pack_dirent(
            ROOT_INO, BLOCK - 12, b"..", FT_DIR
        )
        f.seek(lay["data_start"] * BLOCK)
        f.write(data)

        # Superblock last, so an interrupted run is not a valid filesystem.
        f.seek(0)
        f.write(pack_superblock(lay, free_blocks, free_inodes, created))
        f.flush()
        os.fsync(f.fileno())

    return lay


def parse_superblock(image: bytes) -> dict:
    if len(image) < BLOCK:
        raise MkfsError("image is smaller than one block")
    blk = image[:BLOCK]
    if blk[SB_MAGIC : SB_MAGIC + 8] != MAGIC:
        raise MkfsError("bad magic")
    stored = struct.unpack_from("<I", blk, SB_CHECKSUM)[0]
    actual = fnv1a(blk[:SB_CHECKSUM_LEN])
    if stored != actual:
        raise MkfsError(f"bad superblock checksum: stored {stored:#x}, computed {actual:#x}")
    values = struct.unpack_from("<14I", blk, SB_VERSION)
    sb = {name: value for name, value in zip(SUPERBLOCK_FIELDS, values)}
    sb["magic"] = MAGIC.decode("ascii")
    sb["root_inode"] = struct.unpack_from("<I", blk, SB_ROOT_INODE)[0]
    sb["checksum"] = stored
    sb["created_mtime"] = struct.unpack_from("<Q", blk, SB_CREATED_MTIME)[0]
    return sb


def read_inode(image: bytes, lay: dict, ino: int) -> dict:
    if not 1 <= ino <= lay["inode_count"]:
        raise MkfsError(f"inode {ino} out of range")
    block = lay["inode_table"] + (ino - 1) // INODES_PER_BLOCK
    off = ((ino - 1) % INODES_PER_BLOCK) * INODE_SIZE
    base = block * BLOCK + off
    raw = image[base : base + INODE_SIZE]
    if len(raw) != INODE_SIZE:
        raise MkfsError("truncated inode table")
    mode, links, size = struct.unpack_from("<HHI", raw, 0)
    direct = list(struct.unpack_from("<12I", raw, 8))
    (indirect, mtime, flags, double_indirect) = struct.unpack_from("<IQII", raw, 56)
    return {
        "ino": ino,
        "mode": mode,
        "links": links,
        "size": size,
        "direct": direct,
        "indirect": indirect,
        "mtime": mtime,
        "flags": flags,
        "double_indirect": double_indirect,
    }


def parse_dirents(block: bytes) -> list:
    entries = []
    off = 0
    while off < BLOCK:
        if off + 8 > BLOCK:
            raise MkfsError("directory record header out of range")
        ino, rec, name_len, typ = struct.unpack_from("<IHBB", block, off)
        if rec < 8 or rec % 4 or off + rec > BLOCK or name_len > rec - 8:
            raise MkfsError(f"bad directory record at offset {off}")
        name = block[off + 8 : off + 8 + name_len]
        entries.append(
            {
                "off": off,
                "inode": ino,
                "rec_len": rec,
                "name_len": name_len,
                "type": typ,
                "name": name,
            }
        )
        off += rec
        if ino == 0:
            pass
    return entries


def validate_image(path: str) -> dict:
    """Parse an image from scratch and check every structural invariant."""
    with open(path, "rb") as f:
        image = f.read()
    size = len(image)
    if size == 0 or size % BLOCK:
        raise MkfsError("image size is not a positive multiple of 4096")
    sb = parse_superblock(image)
    if sb["block_size"] != BLOCK:
        raise MkfsError(f"bad block size {sb['block_size']}")
    if sb["version"] != VERSION:
        raise MkfsError(f"bad version {sb['version']}")
    total = sb["total_blocks"]
    if total * BLOCK != size:
        raise MkfsError(
            f"superblock total_blocks={total} does not match file size {size}"
        )
    lay = layout(total)
    for name, expected in lay.items():
        if sb[name] != expected:
            raise MkfsError(
                f"superblock {name}={sb[name]} does not match layout ({expected})"
            )
    if sb["root_inode"] != ROOT_INO:
        raise MkfsError("root inode is not 1")
    if sb["free_blocks"] != total - lay["data_start"] - 1:
        raise MkfsError("bad free_blocks count")
    if sb["free_inodes"] != lay["inode_count"] - 1:
        raise MkfsError("bad free_inodes count")

    # Block bitmap: metadata and root data block used, everything else free.
    used = 0
    for bmi in range(lay["block_bitmap_blocks"]):
        bm_off = (lay["block_bitmap"] + bmi) * BLOCK
        bm = image[bm_off : bm_off + BLOCK]
        if len(bm) != BLOCK:
            raise MkfsError("truncated block bitmap")
        for bit in range(BLOCK * 8):
            block = bmi * BLOCK * 8 + bit
            if block >= total:
                break
            is_set = bm[bit // 8] & (1 << (bit % 8)) != 0
            want = block <= lay["data_start"]
            if is_set != want:
                raise MkfsError(f"block bitmap bit {block} is {is_set}, expected {want}")
            used += 1 if is_set else 0
    if total - used != sb["free_blocks"]:
        raise MkfsError("block bitmap and free_blocks disagree")

    # Inode bitmap: only inode 1.
    ib_off = lay["inode_bitmap"] * BLOCK
    ib = image[ib_off : ib_off + BLOCK]
    if len(ib) != BLOCK:
        raise MkfsError("truncated inode bitmap")
    for ino in range(lay["inode_count"]):
        is_set = ib[ino // 8] & (1 << (ino % 8)) != 0
        if is_set != (ino == ROOT_INO):
            raise MkfsError(f"inode bitmap bit {ino} is wrong")
    if lay["inode_count"] - 1 != sb["free_inodes"]:
        raise MkfsError("inode bitmap and free_inodes disagree")

    # Root inode.
    root = read_inode(image, lay, ROOT_INO)
    if root["mode"] != MODE_DIR:
        raise MkfsError(f"root mode {root['mode']:#x} is not a directory")
    if root["links"] != 2:
        raise MkfsError("root link count is not 2")
    if root["size"] != BLOCK:
        raise MkfsError("root size is not one block")
    if root["direct"][0] != lay["data_start"]:
        raise MkfsError("root data block is not data_start")
    if any(root["direct"][1:]) or root["indirect"] != 0 or root["double_indirect"] != 0:
        raise MkfsError("root has unexpected extra blocks")
    if root["flags"] != 0:
        raise MkfsError("root inode flags are not zero")

    # Every other inode slot must be zero.
    table_start = lay["inode_table"] * BLOCK
    for ino in range(1, lay["inode_count"] + 1):
        if ino == ROOT_INO:
            continue
        block = lay["inode_table"] + (ino - 1) // INODES_PER_BLOCK
        off = ((ino - 1) % INODES_PER_BLOCK) * INODE_SIZE
        raw = image[block * BLOCK + off : block * BLOCK + off + INODE_SIZE]
        if raw != b"\0" * INODE_SIZE:
            raise MkfsError(f"inode {ino} is not zero")

    # Root directory data.
    root_data = image[lay["data_start"] * BLOCK : (lay["data_start"] + 1) * BLOCK]
    entries = parse_dirents(root_data)
    if len(entries) != 2:
        raise MkfsError(f"root has {len(entries)} entries, expected 2")
    dot, dotdot = entries
    if dot["name"] != b"." or dot["rec_len"] != 12 or dot["inode"] != ROOT_INO:
        raise MkfsError('bad "." entry')
    if dot["type"] != FT_DIR:
        raise MkfsError('bad "." type')
    if (
        dotdot["name"] != b".."
        or dotdot["rec_len"] != BLOCK - 12
        or dotdot["inode"] != ROOT_INO
    ):
        raise MkfsError('bad ".." entry')
    if dotdot["type"] != FT_DIR:
        raise MkfsError('bad ".." type')
    if dot["off"] + dot["rec_len"] != dotdot["off"]:
        raise MkfsError("root entries overlap")
    if dotdot["off"] + dotdot["rec_len"] != BLOCK:
        raise MkfsError("root directory does not fill its block")

    return {
        "superblock": sb,
        "layout": lay,
        "root": root,
        "root_entries": entries,
        "sha256": hashlib.sha256(image).hexdigest(),
    }


def self_test(image_path=None, size_mb: int = 16, created: int = 0) -> int:
    temporary = None
    path = image_path
    if path is None:
        temporary = tempfile.TemporaryDirectory(prefix="ferrumfs-mkfs-")
        path = os.path.join(temporary.name, "fs.img")
    try:
        lay = make_image(path, size_mb, created)
        info = validate_image(path)
        # Determinism: a second image of the same size must be byte-identical.
        if temporary is None:
            second = path + ".det"
        else:
            second = os.path.join(temporary.name, "fs2.img")
        try:
            make_image(second, size_mb, created)
            info2 = validate_image(second)
            with open(path, "rb") as f1, open(second, "rb") as f2:
                a = f1.read()
                b = f2.read()
            if a != b:
                raise MkfsError("two identical mkfs runs produced different bytes")
            if info["sha256"] != info2["sha256"]:
                raise MkfsError("sha256 mismatch between deterministic images")
        finally:
            if temporary is not None:
                pass
            elif os.path.exists(second):
                os.unlink(second)
        print(
            "mkfs self-test PASS: "
            f"{len(a)} bytes, {lay['total_blocks']} blocks, "
            f"{lay['inode_count']} inodes, data_start={lay['data_start']}, "
            f"sha256={info['sha256']}"
        )
        return 0
    finally:
        if temporary is not None:
            temporary.cleanup()


def main(argv=None) -> int:
    ap = argparse.ArgumentParser(
        description="Create a FerrumFS v1 image",
        epilog="The default image is 16 MiB and fully deterministic.",
    )
    ap.add_argument("image", nargs="?", help="output image path")
    ap.add_argument(
        "--size-mb",
        type=int,
        default=16,
        help="image size in MiB (default: 16)",
    )
    ap.add_argument(
        "--self-test",
        action="store_true",
        help="format a temporary image, validate it, and test determinism",
    )
    ap.add_argument(
        "--created-mtime",
        type=int,
        default=0,
        help="creation timestamp stored in the superblock (default: 0)",
    )
    args = ap.parse_args(argv)

    try:
        if args.self_test:
            return self_test(args.image, args.size_mb, args.created_mtime)
        if not args.image:
            ap.error("an output image path is required (or use --self-test)")
        lay = make_image(args.image, args.size_mb, args.created_mtime)
        print(
            f"mkfs: wrote {args.image}: {args.size_mb} MiB, "
            f"{lay['total_blocks']} blocks, {lay['inode_count']} inodes, "
            f"data_start={lay['data_start']}"
        )
        return 0
    except (MkfsError, OSError) as e:
        print(f"mkfs: error: {e}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
