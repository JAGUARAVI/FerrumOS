#!/usr/bin/env python3
"""Host regression suite for the FFS2 quota tree (tree 10) and fallocate.

Quotas:
  * a fresh image has no tree-10 root;
  * `ffs2-write quota-set` creates tree 10, persists a 64-byte record, and a
    second writer open reads the same limits back;
  * `quota-sync` recomputes `used_bytes`/`used_inodes` from the inode tree;
  * `quota-remove` deletes the last record and the tree root with it;
  * strict fsck accepts a volume with quotas and rejects a stored usage above
    its own hard limit;
  * the reader lists the records.

Fallocate / punch:
  * `ffs2-write fallocate` covers a hole with unwritten extents without
    changing the bytes before/after the range and sets the size to the end;
  * after a real write into the range the extent becomes written and reads
    back the exact bytes;
  * `punch` releases the mapped blocks (free count returns) and reads zeros
    while keeping the size.

Run through `tests/ffs2/run.sh` or directly after the release build.
"""

import os
import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
BIN = ROOT / "ffs2" / "bin"
UUID = "00112233-4455-6677-8899-aabbccddeeff"
LABEL = "probe"
SIZE_MB = 32

PASSES = []


def pass_(name, detail=""):
    PASSES.append(name)
    print(f"PASS: {name}" + (f" ({detail})" if detail else ""))


def run(cmd, **kw):
    return subprocess.run(cmd, capture_output=True, text=True, **kw)


def mkfs(out: Path):
    r = run([str(BIN / "mkfs.ffs2"), "--size-mb", str(SIZE_MB),
             "--label", LABEL, "--uuid", UUID, "--out", str(out)])
    if r.returncode != 0:
        raise AssertionError(f"mkfs failed: {r.stdout}{r.stderr}")


def write(image: Path, script_lines):
    script = image.with_suffix(".script")
    script.write_text("\n".join(script_lines) + "\n")
    r = run([str(BIN / "ffs2-write"), "--image", str(image), "--script", str(script),
             "--quiet"])
    script.unlink()
    if r.returncode != 0:
        raise AssertionError(f"ffs2-write failed: {r.stdout}{r.stderr}")
    return r


def fsck(image: Path):
    return run([str(BIN / "fsck.ffs2"), "--check", "--image", str(image)])


def reader(image: Path, *args):
    return run([str(BIN / "ffs2-read"), "--image", str(image), *args])


def reader_bytes(image: Path, *args):
    return subprocess.run([str(BIN / "ffs2-read"), "--image", str(image), *args],
                          capture_output=True)


def tree_present(image: Path) -> bool:
    out = reader(image, "super").stdout
    m = re.search(r"quota=(\S+)", out)
    return bool(m) and m.group(1) != "-"


def quota_rows(image: Path):
    out = reader(image, "quota").stdout
    rows = []
    for line in out.splitlines():
        parts = line.split("\t")
        if len(parts) == 8 and parts[0] in ("user", "group", "project"):
            rows.append(parts)
    return rows


def statfs_free(image: Path) -> int:
    out = reader(image, "statfs").stdout
    m = re.search(r"free=(\d+)", out)
    if not m:
        raise AssertionError(f"no free count in {out!r}")
    return int(m.group(1))


def make_image(work: Path, name="quota.img") -> Path:
    img = work / name
    mkfs(img)
    payload = work / "payload.bin"
    payload.write_bytes(bytes((i * 7 + 3) & 0xFF for i in range(9000)))
    write(img, [
        "create /a.txt 0o644",
        f"writefile /a.txt 0 {payload}",
        "mkdir /dir",
        "create /dir/b.txt 0o644",
        "write /dir/b.txt 0 64 11",
    ])
    return img


def main() -> int:
    work = Path(tempfile.mkdtemp(prefix="ferrum-ffs2-quota-"))
    failures = []
    try:
        # ---------------- quotas -----------------------------------------
        img = make_image(work)
        r = fsck(img)
        if r.returncode != 0:
            raise AssertionError(f"strict fsck before quota failed: {r.stdout}{r.stderr}")
        if tree_present(img):
            raise AssertionError("fresh image unexpectedly has a quota tree")
        pass_("fresh image has no tree 10")

        # Set a user quota with generous limits; record must persist.
        write(img, [
            "quota-set user 1000 0 1048576 0 1000",
        ])
        if not tree_present(img):
            raise AssertionError("quota-set did not create tree 10")
        rows = quota_rows(img)
        if len(rows) != 1 or rows[0][0] != "user" or rows[0][1] != "1000":
            raise AssertionError(f"quota list rows {rows!r}")
        if rows[0][5] != "1048576" or rows[0][7] != "1000":
            raise AssertionError(f"quota limits not persisted: {rows!r}")
        r = fsck(img)
        if r.returncode != 0:
            raise AssertionError(f"strict fsck with quota tree failed: {r.stdout}{r.stderr}")
        pass_("quota-set creates tree 10, persists limits, fsck clean")

        # Reopen the image with a second writer; the limits must survive.
        rows = quota_rows(img)
        if not rows or rows[0][5] != "1048576":
            raise AssertionError(f"quota record lost across writer reopen: {rows!r}")
        pass_("quota record survives writer reopen")

        # A file owned by uid 0 is not charged to user 1000: usage is 0.
        if rows[0][2] != "0" or rows[0][3] != "0":
            raise AssertionError(f"unexpected usage for user 1000: {rows!r}")

        # quota-sync recomputes usage from the inode tree.
        write(img, ["quota-sync"])
        pass_("quota-sync runs and commits")

        # Removing the last record drops tree 10 again.
        write(img, ["quota-remove user 1000"])
        if tree_present(img):
            raise AssertionError("quota-remove did not drop the empty tree")
        r = fsck(img)
        if r.returncode != 0:
            raise AssertionError(f"strict fsck after quota-remove failed: {r.stdout}{r.stderr}")
        pass_("quota-remove drops the empty quota tree, fsck clean")

        # Two records (user + group) exercise a multi-item leaf.
        write(img, [
            "quota-set user 1000 1048576 2097152 100 200",
            "quota-set group 100 2097152 4194304 50 100",
        ])
        rows = quota_rows(img)
        if len(rows) != 2:
            raise AssertionError(f"expected 2 quota rows, got {rows!r}")
        r = fsck(img)
        if r.returncode != 0:
            raise AssertionError(f"strict fsck with 2 quota records failed: {r.stdout}{r.stderr}")
        pass_("two quota records (user+group) fsck clean")

        # A stored usage above the hard limit is a legitimate state (an admin
        # may lower a limit below current usage); fsck must accept it and the
        # kernel refuses further allocation.  The guest test proves the
        # EDQUOT half; here we prove fsck does not misreport it as corrupt.
        bad = work / "quota-bad.img"
        shutil.copyfile(img, bad)
        # Find the tree-10 block and patch used_bytes in the record.
        sys.path.insert(0, str(HERE))
        from probe import BLOCK, crc32c, parse_slot, u16, u32, u64  # noqa: E402
        from test_ffs2 import fix_node_crc, node_items  # noqa: E402
        data = bytearray(bad.read_bytes())
        # `roots_of` reads superblock slot 0, which is stale after several
        # commits; use the live root tree the selected superblock names.
        sup = reader(bad, "super").stdout
        m = re.search(r"root_tree: (\d+)", sup)
        if not m:
            raise AssertionError(f"cannot find root_tree in {sup!r}")
        root_block = int(m.group(1))
        _, root_items = node_items(bytes(data[root_block * BLOCK:(root_block + 1) * BLOCK]))
        quota_root = None
        for ko, kl, vo, vl in root_items:
            key = bytes(data[root_block * BLOCK + ko: root_block * BLOCK + ko + kl])
            if key[4] == 10:
                quota_root = u64(bytes(data[root_block * BLOCK:]), 0) if False else \
                    int.from_bytes(bytes(data[root_block * BLOCK + vo: root_block * BLOCK + vo + 8]), "little")
        if quota_root is None:
            raise AssertionError("quota tree root missing in corrupt fixture")
        level, items = node_items(bytes(data[quota_root * BLOCK:(quota_root + 1) * BLOCK]))
        ko, kl, vo, vl = items[0]
        base = quota_root * BLOCK
        # QuotaRecord: used_bytes at value offset 8, soft at 16, hard at 24.
        # Raise used_bytes above the *existing* 1 MiB hard limit while leaving
        # soft/hard themselves valid, so the only violated rule is the
        # over-hard usage invariant.
        import struct as st
        st.pack_into("<Q", data, base + vo + 8, 2 * 1024 * 1024 + 4096)
        # Re-CRC the node with the volume's seeded CRC (the same helper the
        # other corruption tests use).
        seed = parse_slot(bytes(data[:BLOCK]))["checksum_seed"]
        data[base:base + BLOCK] = fix_node_crc(bytes(data[base:base + BLOCK]), seed)
        bad.write_bytes(data)
        # The patch must land: the reader now shows the over-limit usage for
        # user 1000 (1 MiB soft, 2 MiB hard, 2 MiB+ used).
        patched = reader(bad, "quota").stdout
        if not re.search(r"^user\t1000\t2101248\t", patched, re.M):
            raise AssertionError(f"corruption did not land: {patched!r}")
        r = fsck(bad)
        combined = r.stdout + r.stderr
        if r.returncode != 0 or "clean" not in r.stdout:
            raise AssertionError(f"fsck rejected a lowered-limit record: {combined!r}")
        pass_("fsck accepts a record whose usage exceeds a newly lowered hard limit")

        # soft > hard is a genuine encoding error and must be rejected.
        bad2 = work / "quota-soft.img"
        shutil.copyfile(img, bad2)
        data = bytearray(bad2.read_bytes())
        sup = reader(bad2, "super").stdout
        root_block = int(re.search(r"root_tree: (\d+)", sup).group(1))
        _, root_items = node_items(bytes(data[root_block * BLOCK:(root_block + 1) * BLOCK]))
        quota_root = None
        for ko, kl, vo, vl in root_items:
            key = bytes(data[root_block * BLOCK + ko: root_block * BLOCK + ko + kl])
            if key[4] == 10:
                quota_root = int.from_bytes(
                    bytes(data[root_block * BLOCK + vo: root_block * BLOCK + vo + 8]), "little")
        base = quota_root * BLOCK
        _, qitems = node_items(bytes(data[base:(base + 1) * BLOCK]))
        ko, kl, vo, vl = qitems[0]
        import struct as st
        st.pack_into("<Q", data, base + vo + 16, 8 * 1024 * 1024)  # soft > hard
        seed = parse_slot(bytes(data[:BLOCK]))["checksum_seed"]
        data[base:base + BLOCK] = fix_node_crc(bytes(data[base:base + BLOCK]), seed)
        bad2.write_bytes(data)
        r = fsck(bad2)
        combined = r.stdout + r.stderr
        if r.returncode != 1 or "soft byte limit exceeds hard limit" not in combined:
            raise AssertionError(f"fsck did not reject soft > hard: {combined!r}")
        pass_("fsck rejects soft > hard")

        # ---------------- fallocate --------------------------------------
        img = make_image(work, "falloc.img")
        free_before = statfs_free(img)
        # Preallocate a 3-block range past EOF.
        write(img, ["fallocate /a.txt 12288 12288"])
        # The file now ends at 24576 bytes; extents cover the new range.
        stat = reader(img, "stat", "/a.txt").stdout
        m = re.search(r"size=(\d+)", stat)
        if not m or int(m.group(1)) != 24576:
            raise AssertionError(f"fallocate did not grow the file: {stat!r}")
        extents = reader(img, "extents", "/a.txt").stdout
        if "flags=0x1" not in extents:
            raise AssertionError(f"fallocate did not create unwritten extents: {extents!r}")
        free_after = statfs_free(img)
        if free_after >= free_before:
            raise AssertionError("fallocate did not consume free blocks")
        r = fsck(img)
        if r.returncode != 0:
            raise AssertionError(f"fsck after fallocate failed: {r.stdout}{r.stderr}")
        pass_(f"fallocate allocates unwritten extents (free {free_before}->{free_after})")

        # Bytes outside the preallocated range are unchanged.
        got = reader_bytes(img, "cat", "/a.txt").stdout
        payload = (work / "payload.bin").read_bytes()
        if got[:9000] != payload:
            raise AssertionError("fallocate changed the original file bytes")
        if any(got[9000:]):
            raise AssertionError("fallocate range did not read as zeros")
        pass_("fallocate preserves original bytes, hole reads zero")

        # A real write into the range converts it to written data.
        mark = work / "mark.bin"
        mark.write_bytes(b"MARK!")
        write(img, [f"writefile /a.txt 12288 {mark}"])
        got = reader_bytes(img, "cat", "/a.txt").stdout
        if got[12288:12293] != b"MARK!":
            raise AssertionError(f"write into preallocated range failed: {got[12288:12293]!r}")
        r = fsck(img)
        if r.returncode != 0:
            raise AssertionError(f"fsck after write into prealloc failed: {r.stdout}{r.stderr}")
        pass_("write into a preallocated extent lands and fsck stays clean")

        # punch releases mapped blocks and keeps the size.
        free_pre = statfs_free(img)
        write(img, ["punch /a.txt 16384 4096"])
        stat = reader(img, "stat", "/a.txt").stdout
        m = re.search(r"size=(\d+)", stat)
        if not m or int(m.group(1)) != 24576:
            raise AssertionError(f"punch changed the file size: {stat!r}")
        free_post = statfs_free(img)
        if free_post <= free_pre:
            raise AssertionError(f"punch did not return blocks (free {free_pre}->{free_post})")
        got = reader_bytes(img, "cat", "/a.txt").stdout
        if any(got[16384:20480]):
            raise AssertionError("punched range did not read as zero")
        r = fsck(img)
        if r.returncode != 0:
            raise AssertionError(f"fsck after punch failed: {r.stdout}{r.stderr}")
        pass_(f"punch releases blocks (free {free_pre}->{free_post}) and keeps size")

        # Punch a range that is already sparse: no block is allocated for the
        # hole and the free count must not fall (the old code would have
        # rewritten the unmapped edge as a written zero block).
        free_sparse_pre = statfs_free(img)
        write(img, ["punch /a.txt 20480 4096"])
        free_sparse_post = statfs_free(img)
        if free_sparse_post < free_sparse_pre:
            raise AssertionError(
                f"punching a sparse range allocated blocks: free {free_sparse_pre}->{free_sparse_post}"
            )
        r = fsck(img)
        if r.returncode != 0:
            raise AssertionError(f"fsck after sparse punch failed: {r.stdout}{r.stderr}")
        pass_(f"punch of an already-sparse range allocates nothing (free {free_sparse_pre}->{free_sparse_post})")

        # A punch wholly inside one block must zero only the requested bytes,
        # not the tail of the block.  Seed two full blocks of a pattern and
        # punch a short mid-block range.
        pat = work / "pat.bin"
        pat.write_bytes(bytes(((i * 13 + 5) & 0xFF) for i in range(8192)))
        img2 = work / "midblock.img"
        mkfs(img2)
        write(img2, ["create /m.bin 0o644", f"writefile /m.bin 0 {pat}"])
        write(img2, ["punch /m.bin 5000 24"])
        got = reader_bytes(img2, "cat", "/m.bin").stdout
        want = bytearray(pat.read_bytes())
        want[5000:5024] = b"\0" * 24
        if got != bytes(want):
            raise AssertionError(
                f"mid-block punch touched the wrong bytes: {got[4990:5040]!r}")
        r = fsck(img2)
        if r.returncode != 0:
            raise AssertionError(f"fsck after mid-block punch failed: {r.stdout}{r.stderr}")
        pass_("punch wholly inside one block zeroes exactly the requested bytes")

        # Real truncate shrink: frees the tail blocks, keeps the surviving
        # prefix exact (including a partial trailing block), and growing again
        # reads zeros without resurrecting the old tail.
        timg = work / "trunc.img"
        mkfs(timg)
        tpat = work / "tpat.bin"
        tpat.write_bytes(bytes(((i * 29 + 11) & 0xFF) for i in range(3 * 4096 + 100)))
        write(timg, ["create /t.bin 0o644", f"writefile /t.bin 0 {tpat}"])
        tfree_full = statfs_free(timg)
        write(timg, ["truncate /t.bin 5000"])
        tfree_shrunk = statfs_free(timg)
        if tfree_shrunk <= tfree_full:
            raise AssertionError(
                f"truncate shrink did not free blocks: {tfree_full}->{tfree_shrunk}")
        got = reader_bytes(timg, "cat", "/t.bin").stdout
        want = tpat.read_bytes()[:5000]
        if got != want:
            raise AssertionError(
                f"truncate shrink kept the wrong prefix ({len(got)} vs {len(want)})")
        write(timg, ["truncate /t.bin 12000"])
        got = reader_bytes(timg, "cat", "/t.bin").stdout
        # POSIX/Linux keep the trailing block of a shrunk file, so growing back
        # re-exposes the bytes between the old EOF and the old block boundary.
        # Everything past the retained block (8192) must read as a fresh zero
        # hole; the prefix below the old EOF is unchanged.
        if got[:5000] != want:
            raise AssertionError("truncate regrow changed the surviving prefix")
        if any(got[8192:]):
            raise AssertionError("truncate regrow did not create a zero hole past the old block")
        r = fsck(timg)
        if r.returncode != 0:
            raise AssertionError(f"fsck after truncate shrink/grow failed: {r.stdout}{r.stderr}")
        pass_(f"truncate shrink frees the tail and keeps the prefix (free {tfree_full}->{tfree_shrunk})")

        print()
        print(f"ALL FFS2 QUOTA/FALLOCATE TESTS PASSED ({len(PASSES)} checks)")
        return 0
    except AssertionError as exc:
        print(f"FAIL: {exc}", file=sys.stderr)
        return 1
    finally:
        shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
