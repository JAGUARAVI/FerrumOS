#!/usr/bin/env python3
"""Host regression suite for the FerrumFS2 first increment.

Covers: deterministic mkfs bytes, an independent superblock/CRC probe, reader
round-trip (list/inline/1-block), directory hash agreement, clean fsck, and a
corruption matrix that must produce a nonzero, precise fsck error (never a
panic).

Run after `cargo build --release --manifest-path ffs2/Cargo.toml`, or use
tests/ffs2/run.sh. No kernel and no write path are exercised.
"""

import hashlib
import os
import shutil
import struct
import subprocess
import sys
import tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
FFS2 = ROOT / "ffs2"
BIN = FFS2 / "bin"
TARGET = FFS2 / "target" / "release"
SIZE_MB = 32
TOTAL_BLOCKS = SIZE_MB * 256
UUID = "00112233-4455-6677-8899-aabbccddeeff"
LABEL = "probe"
HELLO = b"Hello, FerrumFS2!\n"
DATA = bytes(((i * 31 + 7) & 0xFF) for i in range(4096))

sys.path.insert(0, str(HERE))
from probe import BLOCK, crc32c, parse_slot, probe, u16, u32, u64  # noqa: E402

PASSES = []


def pass_(name, detail=""):
    PASSES.append(name)
    print(f"PASS: {name}" + (f" ({detail})" if detail else ""))


def run(cmd, **kw):
    return subprocess.run(cmd, capture_output=True, **kw)


def mkfs(out: Path, uuid=UUID, label=LABEL, size_mb=SIZE_MB):
    r = run(
        [
            str(BIN / "mkfs.ffs2"),
            "--size-mb",
            str(size_mb),
            "--label",
            label,
            "--uuid",
            uuid,
            "--out",
            str(out),
        ],
        text=True,
    )
    if r.returncode != 0:
        raise AssertionError(f"mkfs failed: {r.stderr}")
    return r


def fsck(image: Path):
    return run(
        [str(BIN / "fsck.ffs2"), "--check", "--image", str(image)],
        text=True,
    )


def reader(image: Path, *args):
    return run([str(BIN / "ffs2-read"), "--image", str(image), *args], text=True)


def reader_bytes(image: Path, *args):
    return run([str(BIN / "ffs2-read"), "--image", str(image), *args], text=False)


def sha256(path: Path) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


# ---- independent node helpers ------------------------------------------------

def node_items(block: bytes):
    assert block[:4] == b"FFT2", block[:4]
    n = u16(block, 24)
    level = block[5]
    items = []
    for i in range(n):
        ko, kl, vo, vl = struct.unpack_from("<HHHH", block, 64 + i * 8)
        assert ko + kl <= BLOCK and vo + vl <= BLOCK
        items.append((ko, kl, vo, vl))
    return level, items


def fix_node_crc(block: bytes, seed: int) -> bytes:
    b = bytearray(block)
    b[32:36] = b"\0\0\0\0"
    struct.pack_into("<I", b, 32, crc32c(bytes(b), seed))
    return bytes(b)


def roots_of(image: bytes) -> dict:
    sb = parse_slot(image[:BLOCK])
    root_block = sb["root_tree"]
    block = image[root_block * BLOCK : (root_block + 1) * BLOCK]
    level, items = node_items(block)
    assert level == 0
    roots = {}
    for ko, kl, vo, vl in items:
        key = block[ko : ko + kl]
        assert key[2] == 11 and key[3] == 11 and len(key) == 5
        roots[key[4]] = (u64(block, vo), u64(block, vo + 8))
    return roots


def slot_lba(index: int, total: int) -> int:
    return index if index < 4 else total - 4 + (index - 4)


def set_super_crc(block: bytes) -> bytes:
    b = bytearray(block)
    b[176:180] = b"\0\0\0\0"
    struct.pack_into("<I", b, 176, crc32c(bytes(b)))
    return bytes(b)


def rewrite_node(image: bytearray, lba: int, block: bytes):
    assert len(block) == BLOCK
    image[lba * BLOCK : (lba + 1) * BLOCK] = block


def copy_image(src: Path, dst: Path) -> bytearray:
    shutil.copyfile(src, dst)
    return bytearray(dst.read_bytes())


def write_image(path: Path, image: bytearray):
    path.write_bytes(image)


def corruption_case(name, src, dst, mutate, expected):
    image = copy_image(src, dst)
    mutate(image)
    write_image(dst, image)
    r = fsck(dst)
    combined = (r.stdout or "") + (r.stderr or "")
    assert r.returncode == 1, f"{name}: rc={r.returncode}, out={combined}"
    assert "panicked" not in combined.lower(), f"{name}: panic: {combined}"
    assert "ERROR:" in combined, f"{name}: no ERROR: {combined}"
    assert expected in combined, f"{name}: expected {expected!r} in {combined!r}"
    line = next((ln for ln in combined.splitlines() if "ERROR:" in ln), "").strip()
    pass_(f"corruption {name}", line)


# ---- independent SipHash-1-3 ------------------------------------------------

def rotl(x, n):
    return ((x << n) | (x >> (64 - n))) & 0xFFFFFFFFFFFFFFFF


def sipround(v):
    v0, v1, v2, v3 = v
    v0 = (v0 + v1) & 0xFFFFFFFFFFFFFFFF
    v1 = rotl(v1, 13) ^ v0
    v0 = rotl(v0, 32)
    v2 = (v2 + v3) & 0xFFFFFFFFFFFFFFFF
    v3 = rotl(v3, 16) ^ v2
    v0 = (v0 + v3) & 0xFFFFFFFFFFFFFFFF
    v3 = rotl(v3, 21) ^ v0
    v2 = (v2 + v1) & 0xFFFFFFFFFFFFFFFF
    v1 = rotl(v1, 17) ^ v2
    v2 = rotl(v2, 32)
    return [v0, v1, v2, v3]


def siphash13(k0, k1, msg):
    v = [
        0x736F6D6570736575 ^ k0,
        0x646F72616E646F6D ^ k1,
        0x6C7967656E657261 ^ k0,
        0x7465646279746573 ^ k1,
    ]
    i = 0
    while i + 8 <= len(msg):
        m = int.from_bytes(msg[i : i + 8], "little")
        v[3] ^= m
        v = sipround(v)
        v[0] ^= m
        i += 8
    b = (len(msg) & 0xFF) << 56
    for j, byte in enumerate(msg[i:]):
        b |= byte << (8 * j)
    v[3] ^= b
    v = sipround(v)
    v[0] ^= b
    v[2] ^= 0xFF
    for _ in range(3):
        v = sipround(v)
    return v[0] ^ v[1] ^ v[2] ^ v[3]


def dir_hash(seed, uuid_bytes, name):
    k0 = int.from_bytes(uuid_bytes[:8], "little") ^ seed
    k1 = int.from_bytes(uuid_bytes[8:], "little") ^ 0xD6E8FEB86659FD93
    return siphash13(k0, k1, name.encode())


def main():
    tmp = Path(tempfile.mkdtemp(prefix="ffs2-host-"))
    try:
        # Deterministic mkfs.
        a = tmp / "a.img"
        b = tmp / "b.img"
        mkfs(a)
        mkfs(b)
        assert a.stat().st_size == SIZE_MB * 1024 * 1024
        assert a.stat().st_size // BLOCK == TOTAL_BLOCKS
        ha = sha256(a)
        hb = sha256(b)
        assert ha == hb, (ha, hb)
        pass_(
            "deterministic mkfs",
            f"{a.stat().st_size} bytes, {TOTAL_BLOCKS} blocks, sha256 {ha}",
        )

        # Independent probe against the Rust reader.
        result = probe(str(a), str(BIN / "ffs2-read"))
        pass_(
            "independent superblock probe",
            f"uuid {result['uuid']} latest seq {result['latest_sequence']} "
            f"crc 0x{result['slot_crcs'][result['latest_sequence']]:08x}",
        )
        with open(a, "rb") as f:
            image = f.read()
        sb = parse_slot(image[:BLOCK])
        roots = roots_of(image)
        assert set(roots) == {1, 2, 3, 5, 6, 7}, roots
        pass_("root tree entries", "inode=9 extent=10 dir=11 free=12 checksum=14 refcount=13")

        # fsck clean.
        r = fsck(a)
        assert r.returncode == 0, r.stderr
        assert "clean" in r.stdout, r.stdout
        assert "inodes 4" in r.stdout and "directories 2" in r.stdout
        pass_("fsck valid image", r.stdout.strip().splitlines()[-1])

        # Reader round-trip.
        r = reader(a, "ls", "/")
        assert r.returncode == 0, r.stderr
        rows = {}
        for line in r.stdout.splitlines():
            if "\t" in line:
                name, ino, typ, size = line.split("\t")
                rows[name] = (int(ino), typ, int(size))
        assert rows["hello.txt"] == (2, "file", len(HELLO)), rows
        assert rows["data.bin"] == (3, "file", 4096), rows
        assert rows["sub"] == (4, "dir", 0), rows
        assert rows["."] == (1, "dir", 0) and rows[".."] == (1, "dir", 0)
        pass_("reader ls /", "hello.txt=2 data.bin=3 sub=4")

        r = reader(a, "ls", "/sub/")
        assert r.returncode == 0 and "sub" in r.stdout and r.stdout.count("\n") == 3, r.stdout

        r = reader(a, "ls", "sub")
        assert r.returncode == 0 and r.stdout.count("\n") == 3, r.stdout
        pass_("reader ls sub/", "dot entries only")

        r = reader(a, "cat", "hello.txt")
        assert r.returncode == 0 and r.stdout.encode() == HELLO, (r.returncode, r.stdout)
        pass_("reader inline file", f"hello.txt {len(HELLO)} bytes")

        r = reader_bytes(a, "cat", "data.bin")
        assert r.returncode == 0, r.stderr.decode()
        data = r.stdout
        assert len(data) == 4096
        assert data == DATA, "1-block file content mismatch"
        assert hashlib.sha256(data).hexdigest() == (
            "d41d438c379110c7f7b2c561b1f04f26c1b4549110791f8e022f48974280c13e"
        )
        pass_(
            "reader 1-block file",
            "data.bin 4096 bytes sha256 d41d438c379110c7f7b2c561b1f04f26c1b4549110791f8e022f48974280c13e",
        )

        r = reader(a, "tree")
        assert r.returncode == 0
        assert "tree 2 (extent) root=10" in r.stdout, r.stdout
        assert "tree 6 (checksum) root=14" in r.stdout, r.stdout
        pass_("reader root tree", "7 entries, expected roots and generations")

        r = reader(a, "stat", "data.bin")
        assert r.returncode == 0 and "size=4096" in r.stdout and "extents: 1" in r.stdout
        r = reader(a, "extents", "data.bin")
        assert r.returncode == 0 and "physical=15 length=1" in r.stdout, r.stdout
        pass_("reader stat/extents", "data.bin -> physical block 15, length 1")

        for name in ["hello.txt", "data.bin", "sub", "FerrumFS2"]:
            r = reader(a, "hash", name)
            assert r.returncode == 0, r.stderr
            got = int(r.stdout.split("0x", 1)[1], 16)
            want = dir_hash(sb["checksum_seed"], bytes.fromhex(sb["uuid"]), name)
            assert got == want, (name, hex(got), hex(want))
        pass_("independent SipHash-1-3 agrees", "hello.txt/data.bin/sub/FerrumFS2")

        # Corruption matrix.
        corruption_case(
            "bad magic",
            a,
            tmp / "bad-magic.img",
            lambda img: [
                img.__setitem__(
                    slice(slot_lba(i, sb["total_blocks"]) * BLOCK,
                          slot_lba(i, sb["total_blocks"]) * BLOCK + 8),
                    b"BADMAGIC",
                )
                for i in range(8)
            ],
            "bad magic",
        )

        def bad_crc(img):
            lba = 3
            img[lba * BLOCK + 40] ^= 0x5A

        corruption_case("bad superblock CRC", a, tmp / "bad-crc.img", bad_crc, "bad CRC")

        def tree_cycle(img):
            root = sb["root_tree"]
            node = bytearray(BLOCK)
            node[0:4] = b"FFT2"
            node[4] = 11
            node[5] = 1
            struct.pack_into("<Q", node, 8, sb["generation"])
            struct.pack_into("<Q", node, 16, 0)
            struct.pack_into("<H", node, 24, 1)
            struct.pack_into("<H", node, 26, 72)
            struct.pack_into("<H", node, 28, 85)
            struct.pack_into("<HHHH", node, 64, 72, 5, 77, 8)
            node[72:77] = bytes([5, 0, 11, 11, 1])
            struct.pack_into("<Q", node, 77, root)
            rewrite_node(img, root, fix_node_crc(bytes(node), sb["checksum_seed"]))

        corruption_case("tree cycle", a, tmp / "cycle.img", tree_cycle, "cycle or cross-link")

        def bad_extent(img):
            lba, _gen = roots[2]
            block = bytes(img[lba * BLOCK : (lba + 1) * BLOCK])
            _, items = node_items(block)
            assert items
            ko, kl, vo, vl = items[0]
            node = bytearray(block)
            struct.pack_into("<Q", node, vo, sb["total_blocks"] + 100)
            rewrite_node(img, lba, fix_node_crc(bytes(node), sb["checksum_seed"]))

        corruption_case(
            "out-of-range extent",
            a,
            tmp / "extent-range.img",
            bad_extent,
            "physical range",
        )

        def duplicate_key(img):
            lba, _gen = roots[1]
            block = bytes(img[lba * BLOCK : (lba + 1) * BLOCK])
            _, items = node_items(block)
            assert len(items) >= 2
            ko0, kl0, _, _ = items[0]
            ko1, kl1, _, _ = items[1]
            assert kl0 == kl1
            node = bytearray(block)
            node[ko1 : ko1 + kl1] = node[ko0 : ko0 + kl0]
            rewrite_node(img, lba, fix_node_crc(bytes(node), sb["checksum_seed"]))

        corruption_case("duplicate key", a, tmp / "dup-key.img", duplicate_key, "duplicate key")

        def dir_to_free(img):
            lba, _gen = roots[3]
            block = bytes(img[lba * BLOCK : (lba + 1) * BLOCK])
            _, items = node_items(block)
            ko, kl, vo, vl = items[0]
            node = bytearray(block)
            struct.pack_into("<Q", node, vo, 9999)
            rewrite_node(img, lba, fix_node_crc(bytes(node), sb["checksum_seed"]))

        corruption_case(
            "directory entry to free inode",
            a,
            tmp / "dir-free.img",
            dir_to_free,
            "references inode 9999 which does not exist",
        )

        def checksum_mismatch(img):
            lba, _gen = roots[2]
            block = bytes(img[lba * BLOCK : (lba + 1) * BLOCK])
            _, items = node_items(block)
            ko, kl, vo, vl = items[0]
            physical = u64(block, vo)
            img[physical * BLOCK + 100] ^= 0xFF

        corruption_case(
            "data checksum mismatch",
            a,
            tmp / "data-crc.img",
            checksum_mismatch,
            "checksum mismatch",
        )

        def free_overlap(img):
            lba, _gen = roots[5]
            block = bytes(img[lba * BLOCK : (lba + 1) * BLOCK])
            _, items = node_items(block)
            ko, kl, vo, vl = items[0]
            node = bytearray(block)
            struct.pack_into("<Q", node, ko + 12, 15)
            rewrite_node(img, lba, fix_node_crc(bytes(node), sb["checksum_seed"]))

        corruption_case(
            "free extent overlaps metadata",
            a,
            tmp / "free-overlap.img",
            free_overlap,
            "free extent starts below the metadata area",
        )

        def unknown_incompat(img):
            total = sb["total_blocks"]
            for i in range(8):
                lba = slot_lba(i, total)
                block = bytearray(img[lba * BLOCK : (lba + 1) * BLOCK])
                struct.pack_into("<Q", block, 120, 1 << 40)
                img[lba * BLOCK : (lba + 1) * BLOCK] = set_super_crc(bytes(block))

        corruption_case(
            "unknown incompat feature",
            a,
            tmp / "incompat.img",
            unknown_incompat,
            "unsupported incompatible feature",
        )

        # Reader must also refuse corrupt superblocks without panicking.
        r = reader(tmp / "bad-magic.img", "super")
        assert r.returncode == 1 and "panicked" not in (r.stderr or "").lower()
        pass_("reader rejects bad magic without panic")

        print()
        print(f"ALL FFS2 HOST TESTS PASSED ({len(PASSES)} checks)")
        return 0
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


if __name__ == "__main__":
    try:
        sys.exit(main())
    except AssertionError as exc:
        print(f"FAIL: {exc}", file=sys.stderr)
        sys.exit(1)
