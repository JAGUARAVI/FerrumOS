#!/usr/bin/env python3
"""Host write-path regression suite for FerrumFS2.

Covers: deterministic writer bytes, create/write/truncate/unlink/rename/
reflink, reader round-trip, strict fsck, the ENOSPC matrix, derived-metadata
corruption detection (bad CRC, torn node, duplicate extent, refcount mismatch,
orphan, directory-to-free-inode, free/alloc overlap), refcount repair, torn
superblock recovery, and a no-panic fsck fuzz pass.

Run after `cargo build --release --manifest-path ffs2/Cargo.toml`, or use
tests/ffs2/run.sh.
"""

import hashlib
import os
import random
import re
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
UUID = "00112233-4455-6677-8899-aabbccddeeff"
LABEL = "probe"

sys.path.insert(0, str(HERE))
from probe import BLOCK, crc32c, parse_slot, u16, u32, u64  # noqa: E402
from test_ffs2 import fix_node_crc, node_items, roots_of, set_super_crc, slot_lba  # noqa: E402

PASSES = []


def pass_(name, detail=""):
    PASSES.append(name)
    print(f"PASS: {name}" + (f" ({detail})" if detail else ""))


def run(cmd, **kw):
    return subprocess.run(cmd, capture_output=True, **kw)


def mkfs(out: Path, size_mb=32):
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
        ],
        text=True,
    )
    if r.returncode != 0:
        raise AssertionError(f"mkfs failed: {r.stderr}")
    return r


def writer(image: Path, script: str, extra=()):
    path = image.with_suffix(".script")
    path.write_text(script)
    r = run(
        [str(BIN / "ffs2-write"), "--image", str(image), "--script", str(path), *extra],
        text=True,
    )
    path.unlink()
    return r


def fsck(image: Path, recover=False):
    args = [str(BIN / "fsck.ffs2"), "--check", "--image", str(image)]
    if recover:
        args.insert(2, "--recover")
    return run(args, text=True)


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


def assert_clean(image: Path, what: str):
    r = fsck(image)
    if r.returncode != 0:
        raise AssertionError(f"{what}: fsck failed: {r.stderr or r.stdout}")
    if "clean" not in r.stdout:
        raise AssertionError(f"{what}: fsck output: {r.stdout}")
    return r


def assert_write_ok(r, what):
    if r.returncode != 0:
        raise AssertionError(f"{what}: writer failed: {r.stderr or r.stdout}")


def assert_write_fails(r, needle, what):
    combined = (r.stdout or "") + (r.stderr or "")
    if r.returncode == 0:
        raise AssertionError(f"{what}: expected failure, got success: {combined}")
    if needle not in combined:
        raise AssertionError(f"{what}: expected {needle!r} in {combined!r}")


# ---- node helpers -----------------------------------------------------------


def read_node(image: bytes, lba: int):
    block = image[lba * BLOCK : (lba + 1) * BLOCK]
    level, items = node_items(block)
    return block, level, items


def node_generation(block: bytes) -> int:
    return u64(block, 8)


def encode_leaf(tree_id: int, generation: int, items, seed: int) -> bytes:
    """Build a level-0 4 KiB node with packed items, then fix its CRC."""
    n = len(items)
    data_start = 64 + 8 * n
    b = bytearray(BLOCK)
    b[0:4] = b"FFT2"
    b[4] = tree_id
    b[5] = 0
    struct.pack_into("<H", b, 6, 0)
    struct.pack_into("<Q", b, 8, generation)
    struct.pack_into("<Q", b, 16, 0)
    struct.pack_into("<H", b, 24, n)
    struct.pack_into("<H", b, 26, data_start)
    off = data_start
    for i, (key, value) in enumerate(items):
        ko = off
        b[ko : ko + len(key)] = key
        off += len(key)
        vo = off
        b[vo : vo + len(value)] = value
        off += len(value)
        struct.pack_into("<HHHH", b, 64 + i * 8, ko, len(key), vo, len(value))
    struct.pack_into("<H", b, 28, off)
    return fix_node_crc(bytes(b), seed)


def write_leaf(image: bytearray, lba: int, block: bytes):
    image[lba * BLOCK : (lba + 1) * BLOCK] = block


def decode_refcount_items(block: bytes, items):
    out = []
    for ko, kl, vo, vl in items:
        physical = u64(block, ko + 4)
        length = u32(block, ko + 12)
        count = u32(block, vo)
        out.append((physical, length, count))
    return out


def encode_refcount_leaf(generation: int, ranges, seed: int) -> bytes:
    items = []
    for physical, length, count in ranges:
        key = bytearray(16)
        struct.pack_into("<HBB", key, 0, 16, 7, 7)
        struct.pack_into("<Q", key, 4, physical)
        struct.pack_into("<I", key, 12, length)
        value = struct.pack("<I", count)
        items.append((bytes(key), value))
    items.sort(key=lambda kv: (u64(kv[0], 4), u32(kv[0], 12)))
    return encode_leaf(7, generation, items, seed)


def ranges_from_blocks(blocks_counts):
    """[(block, count)] -> sorted coalesced [(start, len, count)]."""
    ranges = []
    for block, count in sorted(blocks_counts):
        if ranges and ranges[-1][0] + ranges[-1][1] == block and ranges[-1][2] == count:
            start, length, c = ranges[-1]
            ranges[-1] = (start, length + 1, c)
        else:
            ranges.append((block, 1, count))
    return ranges


def encode_free_leaf(generation: int, ranges, seed: int) -> bytes:
    items = []
    for start, length in ranges:
        group = start // 32768
        key = bytearray(20)
        struct.pack_into("<HBB", key, 0, 20, 5, 5)
        struct.pack_into("<I", key, 4, group)
        struct.pack_into("<I", key, 8, length)
        struct.pack_into("<Q", key, 12, start)
        items.append((bytes(key), struct.pack("<I", 0)))
    items.sort(key=lambda kv: (u32(kv[0], 4), u32(kv[0], 8), u64(kv[0], 12)))
    return encode_leaf(5, generation, items, seed)


def add_free_block(image: bytearray, block: int, seed: int):
    roots = roots_of(bytes(image))
    lba, gen = roots[5]
    node, level, items = read_node(bytes(image), lba)
    assert level == 0, "free tree is not a leaf; test expects a small image"
    ranges = []
    for ko, kl, vo, vl in items:
        start = u64(node, ko + 12)
        length = u32(node, ko + 8)
        ranges.append((start, length))
    ranges.append((block, 1))
    # Coalesce within an allocation group.
    merged = []
    for start, length in sorted(ranges):
        if (
            merged
            and merged[-1][0] + merged[-1][1] == start
            and merged[-1][0] // 32768 == start // 32768
        ):
            merged[-1] = (merged[-1][0], merged[-1][1] + length)
        else:
            merged.append((start, length))
    write_leaf(image, lba, encode_free_leaf(gen, merged, seed))


def rewrite_refcounts_without(image: bytearray, remove_block: int, seed: int):
    roots = roots_of(bytes(image))
    lba, gen = roots[7]
    block, level, items = read_node(bytes(image), lba)
    assert level == 0, "refcount tree is not a leaf; test expects a small image"
    per_block = []
    for physical, length, count in decode_refcount_items(block, items):
        for p in range(physical, physical + length):
            if p != remove_block:
                per_block.append((p, count))
    ranges = ranges_from_blocks(per_block)
    new_block = encode_refcount_leaf(gen, ranges, seed)
    write_leaf(image, lba, new_block)


def corrupt_refcount_count(image: bytearray, seed: int, delta=3):
    """Change the first refcount value, returning the covered block number."""
    roots = roots_of(bytes(image))
    lba, gen = roots[7]
    block, level, items = read_node(bytes(image), lba)
    assert level == 0
    new_items = []
    changed_block = None
    for i, (ko, kl, vo, vl) in enumerate(items):
        key = bytes(block[ko : ko + kl])
        value = bytearray(block[vo : vo + vl])
        if i == 0:
            count = u32(value, 0)
            struct.pack_into("<I", value, 0, count + delta)
            changed_block = u64(key, 4)
        new_items.append((key, bytes(value)))
    write_leaf(image, lba, encode_leaf(7, gen, new_items, seed))
    return changed_block


def copy_image(src: Path, dst: Path) -> bytearray:
    shutil.copyfile(src, dst)
    return bytearray(dst.read_bytes())


def corruption_case(name, src: Path, dst: Path, mutate, expected):
    image = copy_image(src, dst)
    seed = parse_slot(bytes(image[:BLOCK]))["checksum_seed"]
    mutate(image, seed)
    dst.write_bytes(image)
    r = fsck(dst)
    combined = (r.stdout or "") + (r.stderr or "")
    assert r.returncode == 1, f"{name}: rc={r.returncode}, out={combined}"
    assert "panicked" not in combined.lower(), f"{name}: panic: {combined}"
    assert "ERROR:" in combined, f"{name}: no ERROR: {combined}"
    assert expected in combined, f"{name}: expected {expected!r} in {combined!r}"
    line = next((ln for ln in combined.splitlines() if "ERROR:" in ln), "").strip()
    pass_(f"corruption {name}", line)


def main():
    tmp = Path(tempfile.mkdtemp(prefix="ffs2-write-"))
    try:
        # ---- deterministic mkfs is unchanged -------------------------------
        base = tmp / "base.img"
        base2 = tmp / "base2.img"
        mkfs(base, 32)
        mkfs(base2, 32)
        assert sha256(base) == sha256(base2)
        assert sha256(base) == (
            "110c72b18b16e927ccd878e1df3630e3ad6eafa0c6f68a51ed103c671abaa721"
        )
        pass_("deterministic mkfs unchanged", sha256(base))

        # ---- basic write path ---------------------------------------------
        img = tmp / "basic.img"
        mkfs(img, 32)
        script = """
begin
create /a
write /a 0 5000 7
mkdir /dir
create /dir/b
write /dir/b 10 200 3
link /dir/b /dir/c
commit
begin
truncate /a 50
commit
begin
truncate /a 100000
write /a 9000 10 5
commit
begin
rename /dir/b /dir/moved
reflink /a /copy
write /copy 0 4096 9
unlink /dir/c
commit
"""
        r = writer(img, script)
        assert_write_ok(r, "basic script")
        assert "commit" in r.stdout and "free" in r.stdout
        assert_clean(img, "basic")
        rows = {}
        r = reader(img, "ls", "/")
        assert r.returncode == 0, r.stderr
        for line in r.stdout.splitlines():
            if "\t" in line:
                name, ino, typ, size = line.split("\t")
                rows[name] = (int(ino), typ, int(size))
        assert "a" in rows and "copy" in rows and "dir" in rows
        drow = {}
        r = reader(img, "ls", "/dir")
        assert r.returncode == 0, r.stderr
        for line in r.stdout.splitlines():
            if "\t" in line:
                name, ino, typ, size = line.split("\t")
                drow[name] = (int(ino), typ, int(size))
        assert "moved" in drow and "b" not in drow and "c" not in drow
        r = reader_bytes(img, "cat", "a")
        assert r.returncode == 0, r.stderr.decode()
        assert len(r.stdout) == 100000
        assert r.stdout[9000:9010] == bytes(
            ((9000 + i) * 31 + 5) & 0xFF for i in range(10)
        )
        r = reader(img, "verify" if False else "stat", "copy")
        assert r.returncode == 0 and "size=100000" in r.stdout
        r = reader(img, "extents", "copy")
        assert r.returncode == 0 and "physical=" in r.stdout
        pass_(
            "create/write/truncate/rename/reflink",
            "reader round-trip 100000 bytes; hardlink + reflink + COW",
        )

        # ---- short aligned write preserves the rest of the block -----------
        img = tmp / "partial.img"
        mkfs(img, 32)
        payload = tmp / "payload.bin"
        payload.write_bytes(b"SHORT-ALIGNED")
        r = writer(img, f"""
begin
create /f
write /f 0 8192 7
commit
begin
writefile /f 4096 {payload}
commit
""")
        assert_write_ok(r, "partial-block write")
        assert_clean(img, "partial-block")
        r = reader_bytes(img, "cat", "f")
        assert r.returncode == 0, r.stderr.decode()
        assert len(r.stdout) == 8192
        assert r.stdout[4096:4096 + 13] == b"SHORT-ALIGNED"
        assert r.stdout[4096 + 13:8192] == bytes(
            ((4096 + i) * 31 + 7) & 0xFF for i in range(13, 8192 - 4096)
        )
        assert r.stdout[:4096] == bytes(((i * 31 + 7) & 0xFF) for i in range(4096))
        pass_("short aligned write preserves the rest of the block",
              "offset 4096 in a two-block extent")

        # ---- xattr storage, ACL mode sync and corruption -------------------
        ximg = tmp / "xattr.img"
        mkfs(ximg, 16)
        value = tmp / "value.txt"
        value.write_bytes(b"host-xattr-value")
        acl = tmp / "acl.bin"
        # Linux v2 minimal 0640 ACL: user_obj=6, group_obj=4, other=0.
        acl.write_bytes(
            struct.pack("<IHHIHHIHHI", 2, 1, 6, 0xFFFFFFFF, 4, 4, 0xFFFFFFFF,
                        0x20, 0, 0xFFFFFFFF)
        )
        r = writer(ximg, f"""
create /f 0644
mkdir /d
setxattr /f user.note @{value}
setxattr / user.persist persist-value
setxattr /d system.posix_acl_default @{acl}
setxattr /f system.posix_acl_access @{acl}
""")
        assert_write_ok(r, "xattr fixture")
        assert_clean(ximg, "xattr fixture")
        out = reader(ximg, "xattr", "f").stdout
        assert "user.note\t16\t" in out and "686f73742d78617474722d76616c7565" in out, out
        assert "system.posix_acl_access" in out, out
        out = reader(ximg, "super").stdout
        assert "xattr=" in out and "xattr=-" not in out, out
        out = reader(ximg, "stat", "f").stdout
        assert "mode=0o100640" in out, out
        guard = tmp / "xattr-guard.img"
        guard.write_bytes(ximg.read_bytes())
        r = writer(guard, "removexattr /f user.note\nremovexattr /f system.posix_acl_access\n")
        assert_write_ok(r, "xattr remove")
        assert_clean(guard, "xattr remove")
        raw = bytearray(guard.read_bytes())
        # Removing every xattr from /f leaves user.persist and the default ACL;
        # corrupt the persisting value at the *reachable* xattr root and require
        # a CRC failure. (Scanning all FFT2 nodes would also hit stale COW
        # nodes that are already free.)
        super_out = reader(guard, "super").stdout
        m = re.search(r"xattr=(\d+)", super_out)
        assert m, super_out
        off = int(m.group(1)) * BLOCK
        assert raw[off:off + 4] == b"FFT2" and raw[off + 4] == 4, raw[off:off + 8]
        pos = bytes(raw[off:off + BLOCK]).find(b"persist-value")
        assert pos >= 0, "persist-value not found in the reachable xattr leaf"
        raw[off + pos] ^= 1
        bad = tmp / "xattr-bad.img"
        bad.write_bytes(raw)
        r = fsck(bad)
        assert r.returncode == 1 and "CRC" in (r.stderr + r.stdout), r.stderr + r.stdout
        pass_("xattr CLI/ACL storage",
              "set/get/list/remove, ACL mode sync 0640, inner CRC corruption refused")

        # ---- deterministic writer bytes ------------------------------------
        det_a = tmp / "det-a.img"
        det_b = tmp / "det-b.img"
        mkfs(det_a, 16)
        mkfs(det_b, 16)
        det_script = """
begin
mkdir /d
create /d/x
write /d/x 0 3000 7
create /d/y
write /d/y 100 700 9
reflink /d/x /d/z
write /d/z 0 1 1
commit
begin
rename /d/x /d/w
unlink /d/y
truncate /d/z 50
commit
"""
        assert_write_ok(writer(det_a, det_script, ("--quiet",)), "det a")
        assert_write_ok(writer(det_b, det_script, ("--quiet",)), "det b")
        assert sha256(det_a) == sha256(det_b), "writer output is not deterministic"
        pass_("deterministic writer bytes", sha256(det_a))

        # ---- ENOSPC matrix --------------------------------------------------
        enospc = tmp / "enospc.img"
        mkfs(enospc, 8)
        assert_write_ok(writer(enospc, "create /fill\n"), "enospc create")
        r = writer(enospc, "write /fill 0 7340032 7\n")
        assert_write_fails(r, "ENOSPC", "fill write")
        assert_clean(enospc, "after ENOSPC write")
        # Metadata-only operations still use the reserve.
        r = writer(
            enospc,
            "write /fill 0 6291456 7\n"
            "create /new\n"
            "mkdir /d\n"
            "create /d/x\n"
            "rename /new /renamed replace\n",
        )
        assert_write_ok(r, "reserve metadata")
        r = writer(enospc, "write /renamed 0 4194304 7\n")
        assert_write_fails(r, "ENOSPC", "over-reserve write")
        r = writer(enospc, "fallocate /renamed 0 4194304\n")
        assert_write_fails(r, "ENOSPC", "over-reserve fallocate")
        r = writer(enospc, "snapshot s1\n")
        assert_write_fails(r, "format-reserved", "snapshot-free")
        assert_clean(enospc, "after ENOSPC matrix")
        # Free space and retry.
        r = writer(enospc, "unlink /fill\ncreate /freed\nwrite /freed 0 1048576 7\n")
        assert_write_ok(r, "write after free")
        assert_clean(enospc, "after free")
        r = reader(enospc, "stat", "freed")
        assert r.returncode == 0 and "size=1048576" in r.stdout
        pass_(
            "ENOSPC matrix",
            "fill-create/write/rename/fallocate/snapshot-free; free-then-retry",
        )

        # ---- writable mount policy -----------------------------------------
        ro = tmp / "ro.img"
        shutil.copyfile(base, ro)
        raw = bytearray(ro.read_bytes())
        total = parse_slot(bytes(raw[:BLOCK]))["total_blocks"]
        for i in range(8):
            lba = slot_lba(i, total)
            block = bytearray(raw[lba * BLOCK : (lba + 1) * BLOCK])
            struct.pack_into("<Q", block, 112, 1)  # unknown read-only feature
            raw[lba * BLOCK : (lba + 1) * BLOCK] = set_super_crc(bytes(block))
        ro.write_bytes(raw)
        assert_clean(ro, "unknown-ro image is still checkable")
        r = writer(ro, "create /x\n")
        assert_write_fails(r, "read-only feature", "unknown-ro writable mount")
        raw = bytearray(ro.read_bytes())
        for i in range(8):
            lba = slot_lba(i, total)
            block = bytearray(raw[lba * BLOCK : (lba + 1) * BLOCK])
            struct.pack_into("<Q", block, 112, 0)
            struct.pack_into("<I", block, 172, 0x5)  # FLAG_CLEAN | FLAG_READ_ONLY
            raw[lba * BLOCK : (lba + 1) * BLOCK] = set_super_crc(bytes(block))
        ro.write_bytes(raw)
        assert_clean(ro, "read-only-flag image is still checkable")
        r = writer(ro, "create /x\n")
        assert_write_fails(r, "marked read-only", "read-only-flag writable mount")
        pass_(
            "writable mount policy",
            "unknown features_ro and FLAG_READ_ONLY refused without corruption",
        )

        # ---- corruption matrix on a writer image ---------------------------
        corr = tmp / "corr.img"
        mkfs(corr, 8)
        script = """
begin
create /a
write /a 0 4096 7
create /b
write /b 8192 4096 7
create /orphan
write /orphan 0 100 7
create /ref
write /ref 0 4096 7
commit
"""
        assert_write_ok(writer(corr, script, ("--quiet",)), "corruption setup")
        assert_clean(corr, "corruption setup")

        def bad_crc(image, seed):
            image[3 * BLOCK + 40] ^= 0x5A

        corruption_case("bad superblock CRC", corr, tmp / "c1.img", bad_crc, "bad CRC")

        def torn_node(image, seed):
            roots = roots_of(bytes(image))
            lba, _ = roots[1]
            image[lba * BLOCK + 100] ^= 0xFF

        corruption_case(
            "torn B-tree node",
            corr,
            tmp / "c2.img",
            torn_node,
            "bad CRC in B-tree node",
        )

        def free_overlap(image, seed):
            roots = roots_of(bytes(image))
            lba, _gen = roots[5]
            block, level, items = read_node(bytes(image), lba)
            assert level == 0
            new = []
            for i, (ko, kl, vo, vl) in enumerate(items):
                key = bytearray(block[ko : ko + kl])
                value = bytes(block[vo : vo + vl])
                if i == 0:
                    struct.pack_into("<Q", key, 12, 15)
                new.append((bytes(key), value))
            write_leaf(image, lba, encode_leaf(5, node_generation(block), new, seed))

        corruption_case(
            "free/alloc overlap",
            corr,
            tmp / "c3.img",
            free_overlap,
            "free extent",
        )

        def dir_to_free(image, seed):
            roots = roots_of(bytes(image))
            lba, gen = roots[3]
            block, level, items = read_node(bytes(image), lba)
            assert level == 0
            new = []
            for ko, kl, vo, vl in items:
                key = bytes(block[ko : ko + kl])
                value = bytearray(block[vo : vo + vl])
                struct.pack_into("<Q", value, 0, 9999)
                new.append((key, bytes(value)))
            write_leaf(image, lba, encode_leaf(3, gen, new, seed))

        corruption_case(
            "directory entry to free inode",
            corr,
            tmp / "c4.img",
            dir_to_free,
            "references inode 9999 which does not exist",
        )

        def duplicate_extent(image, seed):
            roots = roots_of(bytes(image))
            lba, gen = roots[2]
            block, level, items = read_node(bytes(image), lba)
            assert level == 0
            decoded = []
            for ko, kl, vo, vl in items:
                decoded.append(
                    (
                        u64(block, ko + 4),
                        u64(block, ko + 12),
                        u64(block, vo),
                        bytes(block[ko : ko + kl]),
                        bytes(block[vo : vo + vl]),
                    )
                )
            a = next(d for d in decoded if d[1] == 0 and d[2] != 0)
            b = next(d for d in decoded if d[1] == 2)
            removed = b[2]
            new = []
            for ino, logical, physical, key, value in decoded:
                if ino == b[0] and logical == 2:
                    value = bytearray(value)
                    struct.pack_into("<Q", value, 0, a[2])
                    value = bytes(value)
                new.append((key, value))
            write_leaf(image, lba, encode_leaf(2, gen, new, seed))
            rewrite_refcounts_without(image, removed, seed)
            add_free_block(image, removed, seed)

        corruption_case(
            "duplicate extent",
            corr,
            tmp / "c5.img",
            duplicate_extent,
            "refcount is 1 but the roots reference it 2 time(s)",
        )

        def refcount_mismatch(image, seed):
            corrupt_refcount_count(image, seed, delta=3)

        corruption_case(
            "refcount mismatch",
            corr,
            tmp / "c6.img",
            refcount_mismatch,
            "refcount is",
        )

        def orphan(image, seed):
            roots = roots_of(bytes(image))
            lba, gen = roots[3]
            block, level, items = read_node(bytes(image), lba)
            assert level == 0
            new = []
            removed = None
            for ko, kl, vo, vl in items:
                key = bytes(block[ko : ko + kl])
                name_len = u16(key, 20)
                name = key[22 : 22 + name_len]
                if name == b"orphan":
                    removed = u64(block, vo)
                    continue
                new.append((key, bytes(block[vo : vo + vl])))
            assert removed is not None
            write_leaf(image, lba, encode_leaf(3, gen, new, seed))

        corruption_case(
            "orphan inode",
            corr,
            tmp / "c7.img",
            orphan,
            "is not referenced by any directory",
        )

        # ---- refcount repair -----------------------------------------------
        repair = tmp / "repair.img"
        shutil.copyfile(corr, repair)
        image = bytearray(repair.read_bytes())
        seed = parse_slot(bytes(image[:BLOCK]))["checksum_seed"]
        corrupt_refcount_count(image, seed, delta=5)
        repair.write_bytes(image)
        r = fsck(repair)
        assert r.returncode == 1 and "refcount" in (r.stderr or "") + (r.stdout or "")
        r = writer(repair, "repair-refcounts\n")
        assert_write_ok(r, "repair-refcounts")
        assert "repair-refcounts" in r.stdout
        assert_clean(repair, "after refcount repair")
        pass_("fsck rebuilds refcounts from roots", "repair-refcounts -> strict clean")

        # ---- torn superblock: no silent fallback ---------------------------
        torn = tmp / "torn.img"
        mkfs(torn, 8)
        assert_write_ok(writer(torn, "create /one\n"), "torn setup 1")
        assert_write_ok(writer(torn, "create /two\n"), "torn setup 2")
        raw = bytearray(torn.read_bytes())
        sb = parse_slot(bytes(raw[:BLOCK]))
        latest = max(parse_slot(bytes(raw[i * BLOCK : (i + 1) * BLOCK]))["sequence"] for i in range(4))
        idx = latest % 4
        for lba in (idx, sb["total_blocks"] - 4 + idx):
            raw[lba * BLOCK + 200] ^= 0x5A
        torn.write_bytes(raw)
        r = fsck(torn)
        combined = ((r.stderr or "") + (r.stdout or "")).lower()
        assert r.returncode == 1 and ("bad crc" in combined or "torn" in combined), combined
        r = fsck(torn, recover=True)
        combined = (r.stdout or "") + (r.stderr or "")
        assert r.returncode == 0, combined
        assert "recover:" in combined and "clean" in combined
        pass_("torn 4K superblock detected", "strict refuses; --recover selects older generation")
        r = writer(torn, "", ("--repair-ring", "--quiet"))
        assert_write_ok(r, "ring repair")
        assert_clean(torn, "after explicit ring repair")
        pass_("generation-pinned ring repair", "torn copies replaced; 8/8 strict clean")

        # A valid but stale backup (interrupted backup write) must not be
        # treated as a valid mirror. Recovery selects the new primary and
        # rewrites both copies.
        mismatch = tmp / "mismatch.img"
        mkfs(mismatch, 8)
        assert_write_ok(writer(mismatch, "create /one\n"), "mismatch setup 1")
        assert_write_ok(writer(mismatch, "create /two\n"), "mismatch setup 2")
        raw = bytearray(mismatch.read_bytes())
        sb = parse_slot(bytes(raw[:BLOCK]))
        seqs = [
            parse_slot(bytes(raw[i * BLOCK : (i + 1) * BLOCK]))["sequence"]
            for i in range(4)
        ]
        latest = max(seqs)
        idx = latest % 4
        prev = (latest - 1) % 4
        backup_lba = sb["total_blocks"] - 4 + idx
        raw[backup_lba * BLOCK : (backup_lba + 1) * BLOCK] = raw[
            prev * BLOCK : (prev + 1) * BLOCK
        ]
        mismatch.write_bytes(raw)
        r = fsck(mismatch)
        combined = ((r.stderr or "") + (r.stdout or "")).lower()
        assert r.returncode == 1 and "pair" in combined and "differ" in combined, combined
        r = fsck(mismatch, recover=True)
        assert r.returncode == 0, (r.stdout or "") + (r.stderr or "")
        r = writer(mismatch, "", ("--repair-ring", "--quiet"))
        assert_write_ok(r, "mismatch ring repair")
        assert_clean(mismatch, "after mismatched-pair repair")
        pass_(
            "mirrored backup pair",
            "stale valid backup refused by strict; repair rewrites the pair",
        )

        # ---- fsck fuzz: never panic on mutated images ----------------------
        fuzz_base = bytearray((tmp / "corr.img").read_bytes())
        rng = random.Random(0xF5C2)
        panics = 0
        clean = 0
        for _ in range(250):
            img = bytearray(fuzz_base)
            for _ in range(rng.randint(1, 4)):
                # Bias to the first 80 blocks: superblock slots, low metadata,
                # all small-image trees and data blocks.
                off = rng.randrange(80) * BLOCK + rng.randrange(BLOCK)
                img[off] ^= 1 << rng.randrange(8)
            p = tmp / "fuzz.img"
            p.write_bytes(img)
            r = fsck(p)
            combined = (r.stdout or "") + (r.stderr or "")
            if "panicked" in combined.lower():
                panics += 1
                print(combined)
            if r.returncode == 0:
                clean += 1
            assert r.returncode in (0, 1), f"fsck rc {r.returncode}: {combined}"
        assert panics == 0, f"{panics} fsck panics"
        pass_("fsck fuzz", f"250 mutated images, 0 panics, {clean} still clean")

        print()
        print(f"ALL FFS2 WRITE TESTS PASSED ({len(PASSES)} checks)")
        return 0
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


if __name__ == "__main__":
    try:
        sys.exit(main())
    except AssertionError as exc:
        print(f"FAIL: {exc}", file=sys.stderr)
        sys.exit(1)
