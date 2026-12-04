#!/usr/bin/env python3
"""Bounded FFS2 repair regression suite.

Each case starts from a clean deterministic mkfs image, injects one corruption,
proves strict `--check` rejects it, runs `--repair`, then proves:

* the repaired image is strict-clean;
* the original file payloads are still readable and byte-identical;
* only the expected metadata block(s) changed (and no data block changed);
* `--dry-run` leaves the original image byte-identical.

Negative cases prove that unique data corruption, torn B-tree nodes, missing
superblocks and orphan inodes are refused with the original left untouched.

Run through `tests/ffs2/run.sh` or directly after the release build.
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
BIN = ROOT / "ffs2" / "bin"
SIZE_MB = 32
TOTAL_BLOCKS = SIZE_MB * 256
UUID = "00112233-4455-6677-8899-aabbccddeeff"
LABEL = "probe"
HELLO = b"Hello, FerrumFS2!\n"
DATA = bytes(((i * 31 + 7) & 0xFF) for i in range(4096))
DATA_SHA = "d41d438c379110c7f7b2c561b1f04f26c1b4549110791f8e022f48974280c13e"

sys.path.insert(0, str(HERE))
from probe import BLOCK, crc32c, parse_slot, u16, u32, u64  # noqa: E402

PASSES = []


def pass_(name, detail=""):
    PASSES.append(name)
    print(f"PASS: {name}" + (f" ({detail})" if detail else ""))


def run(cmd):
    return subprocess.run(cmd, capture_output=True, text=True)


def sha256(path: Path) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def mkfs(out: Path, size_mb=SIZE_MB):
    r = run(
        [
            str(BIN / "mkfs.ffs2"),
            "--size-mb",
            str(size_mb),
            "--label",
            LABEL,
            "--uuid",
            UUID,
            "--out",
            str(out),
        ]
    )
    if r.returncode != 0:
        raise AssertionError(f"mkfs failed: {r.stderr}")
    return r


def fsck(image: Path, repair=False, dry_run=False):
    args = [str(BIN / "fsck.ffs2")]
    if repair:
        args.append("--repair")
        if dry_run:
            args.append("--dry-run")
    else:
        args.append("--check")
    args += ["--image", str(image)]
    return run(args)


def reader(image: Path, *args):
    return run([str(BIN / "ffs2-read"), "--image", str(image), *args])


def reader_bytes(image: Path, *args):
    return subprocess.run(
        [str(BIN / "ffs2-read"), "--image", str(image), *args],
        capture_output=True,
    )


def combined(r):
    return (r.stdout or "") + (r.stderr or "")


# ---- independent on-disk helpers ------------------------------------------

def node_items(block: bytes):
    assert block[:4] == b"FFT2", block[:4]
    n = u16(block, 24)
    level = block[5]
    items = []
    for i in range(n):
        ko, kl, vo, vl = struct.unpack_from("<HHHH", block, 64 + i * 8)
        assert ko + kl <= BLOCK and vo + vl <= BLOCK
        items.append((block[ko : ko + kl], block[vo : vo + vl]))
    return level, items


def encode_leaf(tree_id: int, generation: int, items, seed: int) -> bytes:
    n = len(items)
    data_start = 64 + 8 * n
    table = bytearray()
    payload = bytearray()
    off = data_start
    for key, value in items:
        ko, kl, vo, vl = off, len(key), off + len(key), len(value)
        table += struct.pack("<HHHH", ko, kl, vo, vl)
        payload += key + value
        off = vo + vl
    block = bytearray(BLOCK)
    block[:4] = b"FFT2"
    block[4] = tree_id
    block[5] = 0
    struct.pack_into("<Q", block, 8, generation)
    struct.pack_into("<Q", block, 16, 0)
    struct.pack_into("<H", block, 24, n)
    struct.pack_into("<H", block, 26, data_start)
    struct.pack_into("<H", block, 28, off)
    block[64 : 64 + len(table)] = table
    block[data_start:off] = payload
    struct.pack_into("<I", block, 32, 0)
    struct.pack_into("<I", block, 32, crc32c(bytes(block), seed))
    return bytes(block)


def write_leaf(image: bytearray, lba: int, block: bytes):
    assert len(block) == BLOCK
    image[lba * BLOCK : (lba + 1) * BLOCK] = block


def fix_inode_crc(value: bytes, seed: int) -> bytes:
    b = bytearray(value)
    b[252:256] = b"\0\0\0\0"
    struct.pack_into("<I", b, 252, crc32c(bytes(b), seed))
    return bytes(b)


def fix_super_crc(block: bytes) -> bytes:
    b = bytearray(block)
    b[176:180] = b"\0\0\0\0"
    struct.pack_into("<I", b, 176, crc32c(bytes(b)))
    return bytes(b)


def parse_all_slots(image: bytes):
    slots = [parse_slot(image[i * BLOCK : (i + 1) * BLOCK]) for i in range(4)]
    total = slots[0]["total_blocks"]
    backup = total - 4
    slots += [
        parse_slot(image[(backup + i) * BLOCK : (backup + i + 1) * BLOCK])
        for i in range(4)
    ]
    return slots


def selected_slot(image: bytes):
    return max(parse_all_slots(image), key=lambda s: s["sequence"])


def slot_lba(index: int, total: int) -> int:
    return index if index < 4 else total - 4 + (index - 4)


def roots_of(image: bytes, sb: dict):
    rb = sb["root_tree"]
    block = image[rb * BLOCK : (rb + 1) * BLOCK]
    level, items = node_items(block)
    assert level == 0
    roots = {}
    for key, value in items:
        assert key[2] == 11 and key[3] == 11 and len(key) == 5
        roots[key[4]] = (u64(value, 0), u64(value, 8))
    return roots


def walk_tree(image: bytes, lba: int, level: int, seed: int):
    block = image[lba * BLOCK : (lba + 1) * BLOCK]
    got_level, items = node_items(block)
    assert got_level == level, (lba, got_level, level)
    if level == 0:
        return items
    out = []
    for _key, value in items:
        out.extend(walk_tree(image, u64(value, 0), level - 1, seed))
    return out


def tree_root_level(image: bytes, lba: int) -> int:
    return image[lba * BLOCK + 5]


def tree_items(image: bytes, sb: dict, roots, tree_id: int):
    lba, gen = roots[tree_id]
    return walk_tree(image, lba, tree_root_level(image, lba), sb["checksum_seed"])


def find_tree_leaf(image: bytes, lba: int, level: int, predicate):
    block = image[lba * BLOCK : (lba + 1) * BLOCK]
    got_level, items = node_items(block)
    assert got_level == level
    if level == 0:
        return lba if any(predicate(k, v) for k, v in items) else None
    for _key, value in items:
        found = find_tree_leaf(image, u64(value, 0), level - 1, predicate)
        if found is not None:
            return found
    return None


def replace_leaf(image: bytearray, lba: int, tree_id: int, gen: int, items, seed: int):
    write_leaf(image, lba, encode_leaf(tree_id, gen, items, seed))


def changed_blocks(a: bytes, b: bytes):
    assert len(a) == len(b)
    return {i for i in range(len(a) // BLOCK) if a[i * BLOCK : (i + 1) * BLOCK] != b[i * BLOCK : (i + 1) * BLOCK]}


def make_tree_key(tree_id, fields):
    if tree_id == 1:
        key = bytearray(12)
        struct.pack_into("<HBBQ", key, 0, 12, 1, 1, fields[0])
    elif tree_id == 2:
        key = bytearray(20)
        struct.pack_into("<HBBQQ", key, 0, 20, 2, 2, fields[0], fields[1])
    elif tree_id == 5:
        key = bytearray(20)
        struct.pack_into("<HBBIQ", key, 0, 20, 5, 5, fields[0], fields[1])
        struct.pack_into("<Q", key, 12, fields[2])
    elif tree_id == 7:
        key = bytearray(16)
        struct.pack_into("<HBBQ", key, 0, 16, 7, 7, fields[0])
        struct.pack_into("<I", key, 12, fields[1])
    else:
        raise AssertionError(tree_id)
    return bytes(key)


def assert_reader_payloads(image: Path, what: str):
    r = reader_bytes(image, "cat", "hello.txt")
    assert r.returncode == 0, f"{what}: cat hello.txt failed: {r.stderr.decode()}"
    assert r.stdout == HELLO, f"{what}: hello.txt bytes changed"
    r = reader_bytes(image, "cat", "data.bin")
    assert r.returncode == 0, f"{what}: cat data.bin failed: {r.stderr.decode()}"
    assert r.stdout == DATA, f"{what}: data.bin bytes changed"
    assert hashlib.sha256(r.stdout).hexdigest() == DATA_SHA


# ---- test driver -----------------------------------------------------------

def corruption_case(name, good_bytes, tmp, mutate, expected_check, expected_action, allowed):
    good = tmp / "good.img"
    bad = tmp / f"{name}.img"
    img = bytearray(good_bytes)
    mutate(img)
    bad.write_bytes(img)
    r = fsck(bad)
    text = combined(r)
    assert r.returncode == 1, f"{name}: check rc={r.returncode}: {text}"
    assert "panicked" not in text.lower(), f"{name}: panic: {text}"
    assert expected_check in text, f"{name}: expected check {expected_check!r} in {text!r}"

    before = sha256(bad)
    r = fsck(bad, repair=True, dry_run=True)
    text = combined(r)
    assert r.returncode == 0, f"{name}: dry-run rc={r.returncode}: {text}"
    assert expected_action in text, f"{name}: dry-run missing {expected_action!r}: {text}"
    assert "original image unchanged" in text, f"{name}: no dry-run notice: {text}"
    assert sha256(bad) == before, f"{name}: dry-run modified the original"

    r = fsck(bad, repair=True)
    text = combined(r)
    assert r.returncode == 0, f"{name}: repair rc={r.returncode}: {text}"
    assert expected_action in text, f"{name}: repair missing {expected_action!r}: {text}"
    assert "strict check passed" in text, f"{name}: no post-repair check: {text}"

    r = fsck(bad)
    assert r.returncode == 0, f"{name}: repaired image still fails check: {combined(r)}"
    assert "clean" in r.stdout, f"{name}: no clean line: {r.stdout}"
    assert_reader_payloads(bad, name)
    repaired = bad.read_bytes()
    changed = changed_blocks(good_bytes, repaired)
    extra = changed - set(allowed)
    assert not extra, f"{name}: unexpected blocks changed: {sorted(extra)} (allowed {sorted(allowed)})"
    assert 15 not in changed, f"{name}: data block 15 changed"
    pass_(f"repair {name}", f"blocks changed {sorted(changed)}; reader payloads intact")
    return repaired


def refusal_case(name, good_bytes, tmp, mutate, expected):
    bad = tmp / f"{name}.img"
    img = bytearray(good_bytes)
    mutate(img)
    bad.write_bytes(img)
    before = sha256(bad)
    r = fsck(bad, repair=True)
    text = combined(r)
    assert r.returncode == 1, f"{name}: repair rc={r.returncode}: {text}"
    assert "repair refused" in text or "no bounded repair applies" in text, (
        f"{name}: missing refusal: {text}"
    )
    assert expected in text, f"{name}: expected {expected!r} in {text!r}"
    assert sha256(bad) == before, f"{name}: refused repair modified the original"
    leftovers = [p.name for p in tmp.iterdir() if ".ffs2-repair-" in p.name]
    assert not leftovers, f"{name}: temporary files left behind: {leftovers}"
    pass_(f"refuse {name}", next((ln.strip() for ln in text.splitlines() if "ERROR:" in ln), ""))


def main():
    tmp = Path(tempfile.mkdtemp(prefix="ffs2-repair-"))
    try:
        good = tmp / "good.img"
        mkfs(good)
        good_bytes = good.read_bytes()
        sb = selected_slot(good_bytes)
        seed = sb["checksum_seed"]
        total = sb["total_blocks"]
        backup = total - 4
        roots = roots_of(good_bytes, sb)
        gen = roots[1][1]
        assert sb["generation"] == gen

        r = fsck(good)
        assert r.returncode == 0, r.stderr
        r = fsck(good, repair=True)
        assert r.returncode == 0 and "no repairs needed" in r.stdout, combined(r)
        assert sha256(good) == hashlib.sha256(good_bytes).hexdigest()
        pass_("clean image repair is a no-op", "no repairs needed, bytes unchanged")

        def corrupt_slot_crc(img):
            img[0 * BLOCK + 40] ^= 0x5A

        corruption_case(
            "superblock-crc",
            good_bytes,
            tmp,
            corrupt_slot_crc,
            "superblock slot 0: bad CRC",
            "superblock pair 0: rewrote primary and backup",
            [0, backup],
        )

        def stale_backup(img):
            img[backup * BLOCK : (backup + 1) * BLOCK] = img[2 * BLOCK : 3 * BLOCK]

        corruption_case(
            "stale-backup",
            good_bytes,
            tmp,
            stale_backup,
            "superblock slot pair 0: primary and backup differ",
            "superblock pair 0: rewrote primary and backup",
            [0, backup],
        )

        def free_overlap(img):
            lba, _ = roots[5]
            items = tree_items(img, sb, roots, 5)
            k = make_tree_key(5, (0, 1, 15))
            value = struct.pack("<I", 0)
            items = [it for it in items if u64(it[0], 12) != 16]
            items.append((k, value))
            items.sort(key=lambda kv: (u32(kv[0], 4), u32(kv[0], 8), u64(kv[0], 12)))
            replace_leaf(img, lba, 5, roots[5][1], items, seed)

        corruption_case(
            "free-overlap",
            good_bytes,
            tmp,
            free_overlap,
            "free extent starts below the metadata area",
            "free tree: rebuilt",
            [12],
        )

        def free_missing(img):
            lba, _ = roots[5]
            k = make_tree_key(5, (0, 984, 16))
            replace_leaf(img, lba, 5, roots[5][1], [(k, struct.pack("<I", 0))], seed)

        corruption_case(
            "free-missing",
            good_bytes,
            tmp,
            free_missing,
            "block accounting mismatch",
            "free tree: rebuilt",
            [12],
        )

        def refcount_overcount(img):
            lba, _ = roots[7]
            items = tree_items(img, sb, roots, 7)
            key, value = items[0]
            items[0] = (key, struct.pack("<I", 3))
            replace_leaf(img, lba, 7, roots[7][1], items, seed)

        corruption_case(
            "refcount-overcount",
            good_bytes,
            tmp,
            refcount_overcount,
            "refcount is 3",
            "refcount tree: rebuilt",
            [13],
        )

        def checksum_tree_bad(img):
            lba, _ = roots[6]
            items = tree_items(img, sb, roots, 6)
            key, value = items[0]
            bad = bytearray(value)
            bad[0] ^= 0xFF
            replace_leaf(img, lba, 6, roots[6][1], [(key, bytes(bad))], seed)

        corruption_case(
            "checksum-packed-bad",
            good_bytes,
            tmp,
            checksum_tree_bad,
            "checksum mismatch",
            "inline extent checksum matched",
            [14],
        )

        def checksum_missing(img):
            lba, _ = roots[6]
            replace_leaf(img, lba, 6, roots[6][1], [], seed)

        corruption_case(
            "checksum-missing",
            good_bytes,
            tmp,
            checksum_missing,
            "has no checksum entry",
            "inline extent checksum matched",
            [14],
        )

        def checksum_extra(img):
            lba, _ = roots[6]
            items = tree_items(img, sb, roots, 6)
            key = bytearray(16)
            struct.pack_into("<HBBQHH", key, 0, 16, 6, 6, 100, 1, 1)
            items.append((bytes(key), struct.pack("<I", 1234)))
            items.sort(key=lambda kv: (u64(kv[0], 4), u16(kv[0], 12), u16(kv[0], 14)))
            replace_leaf(img, lba, 6, roots[6][1], items, seed)

        corruption_case(
            "checksum-extra",
            good_bytes,
            tmp,
            checksum_extra,
            "not an allocated data block",
            "removed entry for unallocated block 100",
            [14],
        )

        def inline_checksum_bad(img):
            lba, _ = roots[2]
            items = tree_items(img, sb, roots, 2)
            key, value = items[0]
            bad = bytearray(value)
            struct.pack_into("<I", bad, 16, 0xDEADBEEF)
            replace_leaf(img, lba, 2, roots[2][1], [(key, bytes(bad))], seed)

        corruption_case(
            "inline-checksum",
            good_bytes,
            tmp,
            inline_checksum_bad,
            "inline checksum",
            "packed checksum matched",
            [10],
        )

        def inode_blocks(img):
            lba, _ = roots[1]
            items = tree_items(img, sb, roots, 1)
            out = []
            for key, value in items:
                if u64(key, 4) == 3:
                    bad = bytearray(value)
                    struct.pack_into("<Q", bad, 32, 0)
                    value = fix_inode_crc(bytes(bad), seed)
                out.append((key, value))
            replace_leaf(img, lba, 1, roots[1][1], out, seed)

        corruption_case(
            "inode-blocks",
            good_bytes,
            tmp,
            inode_blocks,
            "blocks=0 but extents cover 1",
            "inode 3: blocks 0 -> 1",
            [9],
        )

        def inode_nlink(img):
            lba, _ = roots[1]
            items = tree_items(img, sb, roots, 1)
            out = []
            for key, value in items:
                if u64(key, 4) == 2:
                    bad = bytearray(value)
                    struct.pack_into("<I", bad, 12, 5)
                    value = fix_inode_crc(bytes(bad), seed)
                out.append((key, value))
            replace_leaf(img, lba, 1, roots[1][1], out, seed)

        corruption_case(
            "inode-nlink",
            good_bytes,
            tmp,
            inode_nlink,
            "nlink=5 but 1 directory entries",
            "inode 2: nlink 5 -> 1",
            [9],
        )

        def dir_type(img):
            lba, _ = roots[3]
            items = tree_items(img, sb, roots, 3)
            out = []
            for key, value in items:
                if key[22:] == b"hello.txt":
                    bad = bytearray(value)
                    bad[8] = 2
                    value = bytes(bad)
                out.append((key, value))
            replace_leaf(img, lba, 3, roots[3][1], out, seed)

        corruption_case(
            "directory-type",
            good_bytes,
            tmp,
            dir_type,
            "type 2 does not match inode 2 type 1",
            'entry "hello.txt": type 2 -> 1',
            [11],
        )

        def dir_hash(img):
            lba, _ = roots[3]
            items = tree_items(img, sb, roots, 3)
            out = []
            for key, value in items:
                if key[22:] == b"hello.txt":
                    bad = bytearray(key)
                    struct.pack_into("<Q", bad, 12, 0x12345678)
                    key = bytes(bad)
                out.append((key, value))
            out.sort(key=lambda kv: (u64(kv[0], 4), u64(kv[0], 12), kv[0][22:]))
            replace_leaf(img, lba, 3, roots[3][1], out, seed)

        corruption_case(
            "directory-hash",
            good_bytes,
            tmp,
            dir_hash,
            "does not match computed",
            'entry "hello.txt": hash',
            [11],
        )

        def ghost_entry(img):
            lba, _ = roots[3]
            items = tree_items(img, sb, roots, 3)
            h = reader(good, "hash", "ghost")
            assert h.returncode == 0, h.stderr
            hash_value = int(h.stdout.split("0x", 1)[1], 16)
            key = bytearray(22 + 5)
            struct.pack_into("<HBBQQH", key, 0, len(key), 3, 3, 1, hash_value, 5)
            key[22:] = b"ghost"
            value = bytearray(16)
            struct.pack_into("<Q", value, 0, 9999)
            value[8] = 1
            items.append((bytes(key), bytes(value)))
            items.sort(key=lambda kv: (u64(kv[0], 4), u64(kv[0], 12), kv[0][22:]))
            replace_leaf(img, lba, 3, roots[3][1], items, seed)

        corruption_case(
            "directory-missing-target",
            good_bytes,
            tmp,
            ghost_entry,
            "references inode 9999 which does not exist",
            'removed entry "ghost"',
            [11],
        )

        def orphan_extent(img):
            lba, _ = roots[2]
            items = tree_items(img, sb, roots, 2)
            key = bytearray(20)
            struct.pack_into("<HBBQQ", key, 0, 20, 2, 2, 9999, 0)
            value = bytearray(24)
            struct.pack_into("<QIH", value, 0, 100, 1, 0)
            items.append((bytes(key), bytes(value)))
            items.sort(key=lambda kv: (u64(kv[0], 4), u64(kv[0], 12)))
            replace_leaf(img, lba, 2, roots[2][1], items, seed)

        corruption_case(
            "extent-missing-inode",
            good_bytes,
            tmp,
            orphan_extent,
            "extent for missing inode 9999",
            "removed extent for missing inode 9999",
            [10],
        )

        # ---- negative cases -------------------------------------------------
        def data_corruption(img):
            img[15 * BLOCK + 100] ^= 0xFF

        refusal_case(
            "unique-data-corruption",
            good_bytes,
            tmp,
            data_corruption,
            "unique data corruption is not repairable",
        )

        def torn_node(img):
            img[roots[6][0] * BLOCK + 100] ^= 0xFF

        refusal_case(
            "torn-tree-node",
            good_bytes,
            tmp,
            torn_node,
            "bad CRC in B-tree node",
        )

        def no_superblock(img):
            for i in range(4):
                img[i * BLOCK : i * BLOCK + 8] = b"BADMAGIC"
                img[(backup + i) * BLOCK : (backup + i) * BLOCK + 8] = b"BADMAGIC"

        refusal_case(
            "no-valid-superblock",
            good_bytes,
            tmp,
            no_superblock,
            "no readable superblock slot",
        )

        def orphan_inode(img):
            lba, _ = roots[1]
            items = tree_items(img, sb, roots, 1)
            src = next(value for key, value in items if u64(key, 4) == 2)
            key = bytearray(12)
            struct.pack_into("<HBBQ", key, 0, 12, 1, 1, 99)
            value = bytearray(src)
            struct.pack_into("<Q", value, 48, 1)
            value = fix_inode_crc(bytes(value), seed)
            items.append((bytes(key), value))
            items.sort(key=lambda kv: u64(kv[0], 4))
            replace_leaf(img, lba, 1, roots[1][1], items, seed)

        refusal_case(
            "orphan-inode",
            good_bytes,
            tmp,
            orphan_inode,
            "orphan inode; lost+found is not implemented",
        )

        def equal_sequence(img):
            block = bytearray(img[3 * BLOCK : 4 * BLOCK])
            struct.pack_into("<Q", block, 136, 3)
            struct.pack_into("<Q", block, 152, 9)
            img[0:BLOCK] = fix_super_crc(bytes(block))

        refusal_case(
            "equal-sequence-disagreement",
            good_bytes,
            tmp,
            equal_sequence,
            "slots with equal sequence disagree",
        )

        # ---- multi-node writer image: rewrite with the existing topology ----
        wide = tmp / "wide.img"
        mkfs(wide, size_mb=64)
        script = tmp / "wide.script"
        with open(script, "w") as f:
            for i in range(1, 301):
                f.write(f"create /f{i}\n")
                f.write(f"write /f{i} 0 64 {i % 250}\n")
        r = run(
            [
                str(BIN / "ffs2-write"),
                "--image",
                str(wide),
                "--script",
                str(script),
                "--batch",
                "100",
                "--quiet",
            ]
        )
        assert r.returncode == 0, combined(r)
        r = fsck(wide)
        assert r.returncode == 0, combined(r)
        wide_bytes = wide.read_bytes()
        wide_sb = selected_slot(wide_bytes)
        wide_roots = roots_of(wide_bytes, wide_sb)
        wide_seed = wide_sb["checksum_seed"]
        before_cat = reader_bytes(wide, "cat", "f150")
        assert before_cat.returncode == 0 and len(before_cat.stdout) == 64

        def wide_dir_type(img):
            dir_root = wide_roots[3][0]
            level = tree_root_level(img, dir_root)
            lba = find_tree_leaf(
                img, dir_root, level, lambda key, value: key[22:] == b"f150"
            )
            assert lba is not None
            _level, items = node_items(img[lba * BLOCK : (lba + 1) * BLOCK])
            out = []
            for key, value in items:
                if key[22:] == b"f150":
                    bad = bytearray(value)
                    bad[8] = 2
                    value = bytes(bad)
                out.append((key, value))
            replace_leaf(img, lba, 3, wide_roots[3][1], out, wide_seed)

        inspect = bytearray(wide_bytes)
        wide_dir_type(inspect)
        wide_bad = tmp / "wide-bad.img"
        wide_bad.write_bytes(inspect)
        r = fsck(wide_bad)
        assert r.returncode == 1 and "does not match inode" in combined(r), combined(r)
        r = fsck(wide_bad, repair=True)
        assert r.returncode == 0, combined(r)
        assert "directory tree: inode 1 entry \"f150\": type 2 -> 1" in r.stdout, r.stdout
        r = fsck(wide_bad)
        assert r.returncode == 0, combined(r)
        after_cat = reader_bytes(wide_bad, "cat", "f150")
        assert after_cat.returncode == 0 and after_cat.stdout == before_cat.stdout
        ls = reader(wide_bad, "ls", "/")
        assert ls.returncode == 0
        names = {line.split("\t")[0] for line in ls.stdout.splitlines() if "\t" in line}
        assert {"f1", "f150", "f300"} <= names, sorted(names)[:10]
        pass_(
            "multi-node directory repair",
            "writer image with underfull path-copy leaves rebuilt in place; payload and names intact",
        )

        # ---- repair preserves a live quota tree (tree 10) -----------------
        # The bounded repair rebuilds inode/free/refcount/checksum/directory in
        # place; a volume whose damage is only in those trees must keep every
        # tree-10 record byte-identical and fsck must still accept it.  This
        # is the fault-injection case the quota tree introduced: a repair that
        # silently drops optional metadata would otherwise pass.
        qimg = tmp / "quota.img"
        mkfs(qimg, size_mb=32)
        qscript = tmp / "quota.script"
        with open(qscript, "w") as f:
            f.write("create /q1\n")
            f.write("write /q1 0 64 3\n")
            f.write("quota-set user 1000 1048576 4194304 128 512\n")
            f.write("quota-set group 100 2097152 8388608 64 256\n")
        r = run([str(BIN / "ffs2-write"), "--image", str(qimg),
                 "--script", str(qscript), "--quiet"])
        assert r.returncode == 0, combined(r)
        r = fsck(qimg)
        assert r.returncode == 0, combined(r)
        assert "quotas 2" in r.stdout, r.stdout
        q_bytes = qimg.read_bytes()
        q_sb = selected_slot(q_bytes)
        q_roots = roots_of(q_bytes, q_sb)
        q_seed = q_sb["checksum_seed"]
        quota_root = q_roots[10][0]
        quota_before = q_bytes[quota_root * BLOCK:(quota_root + 1) * BLOCK]
        quota_rows_before = reader(qimg, "quota").stdout

        # Damage the free tree (a repairable derived tree), then repair.
        def q_free_overlap(img):
            lba, _ = q_roots[5]
            items = tree_items(img, q_sb, q_roots, 5)
            k = make_tree_key(5, (0, 1, 15))
            items = [it for it in items if u64(it[0], 12) != 16]
            items.append((k, struct.pack("<I", 0)))
            items.sort(key=lambda kv: (u32(kv[0], 4), u32(kv[0], 8), u64(kv[0], 12)))
            replace_leaf(img, lba, 5, q_roots[5][1], items, q_seed)

        qbad = tmp / "quota-bad.img"
        qimg_bytes = bytearray(q_bytes)
        q_free_overlap(qimg_bytes)
        qbad.write_bytes(qimg_bytes)
        r = fsck(qbad)
        assert r.returncode == 1, combined(r)
        r = fsck(qbad, repair=True)
        assert r.returncode == 0, combined(r)
        assert "free tree: rebuilt" in r.stdout, r.stdout
        r = fsck(qbad)
        assert r.returncode == 0, combined(r)
        assert "quotas 2" in r.stdout, r.stdout
        repaired = qbad.read_bytes()
        repaired_root = roots_of(repaired, selected_slot(repaired))[10][0]
        if repaired_root != quota_root:
            # The repair rewrites only damaged trees, so the quota root node
            # and its block should be untouched.
            raise AssertionError(
                f"quota tree root moved {quota_root} -> {repaired_root} during repair"
            )
        if repaired[quota_root * BLOCK:(quota_root + 1) * BLOCK] != quota_before:
            raise AssertionError("repair changed the quota tree node bytes")
        quota_rows_after = reader(qbad, "quota").stdout
        if quota_rows_after != quota_rows_before:
            raise AssertionError(
                f"quota records changed across repair: {quota_rows_before!r} -> {quota_rows_after!r}"
            )
        pass_(
            "repair preserves a live quota tree",
            "tree 10 node byte-identical, records unchanged, fsck quotas 2",
        )

        print()
        print(f"ALL FFS2 REPAIR TESTS PASSED ({len(PASSES)} checks)")
        return 0
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


if __name__ == "__main__":
    try:
        sys.exit(main())
    except AssertionError as exc:
        print(f"FAIL: {exc}", file=sys.stderr)
        sys.exit(1)
