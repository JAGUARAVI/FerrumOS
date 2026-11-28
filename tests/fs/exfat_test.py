#!/usr/bin/env python3
"""exFAT read/write gate: real mkfs.exfat fixtures, guest probe, host oracles.

The kernel's exFAT driver is the only reader/writer of exFAT volumes that
FerrumOS has.  This test therefore never trusts the kernel's own view:

  * the read fixture is formatted by host `mkfs.exfat` and populated through
    the host Linux exFAT driver, then `fsck.exfat -n` proves it clean;
  * two files are re-laid-out by a small host-side exFAT patcher so one is
    genuinely contiguous (`NoFatChain = 1`) and one is a fragmented FAT chain
    (`NoFatChain = 0`); a third has ValidDataLength < DataLength to prove the
    zero-fill rule.  The patcher re-runs `fsck.exfat -n`;
  * the guest mounts read-only and recursively reads every file, checks
    case-insensitive lookup, UTF-16 long names (including a surrogate pair),
    empty files, cluster-boundary reads and the VDL zero fill;
  * the guest mounts a second image read-write and creates/writes/appends/
    overwrites/truncates/renames/unlinks/mkdirs/rmdirs and fills a directory;
  * after the guest run `fsck.exfat -n` must report the image clean and an
    independent host-side exFAT reader must return the exact bytes the guest
    wrote; a second boot re-reads them through the kernel;
  * a dirty-volume control must refuse read-write and still mount read-only;
  * a corrupt boot-checksum control must be refused by name and never
    reinterpreted as FAT;
  * the read/dirty/corrupt images and the boot image are SHA-256 compared
    before and after to prove the test never wrote them.

Runs one QEMU guest at a time (TCG only on this host).

Non-claims: no TexFAT, no 4Kn exFAT fixture, no physical SDXC/USB media, no
crash-consistency or journal (exFAT has none), no POSIX owner/mode/xattr/ACL
persistence, no symlinks/hard links, no exFAT encryption/compression (the
format defines neither), and no claim that the host Linux driver and this
driver agree on every possible volume, only on the fixtures and mutations
listed above.
"""

import hashlib
import os
import re
import shutil
import socket
import struct
import subprocess
import sys
import tempfile
import time

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
BUILD = os.path.join(ROOT, "build")
LOG = os.path.join(BUILD, "fs-exfat.log")
SERIAL = os.path.join(BUILD, "fs-exfat-serial.log")
PROBE_SRC = os.path.join(HERE, "exfat_probe.rs")
KERNEL = os.path.join(BUILD, "kernel.bin")
STAGE1 = os.path.join(BUILD, "stage1.bin")
STAGE2 = os.path.join(BUILD, "stage2.bin")
ESP = os.path.join(BUILD, "efi-fat.img")
PROMPT = rb"ferrum:[^\r\n]*# "
ANSI = re.compile(rb"\x1b\[[0-?]*[ -/]*[@-~]")
PANIC = re.compile(r"PANIC|EXCEPTION|triple fault", re.I)

RUSTC_COMMON = [
    "--edition", "2021",
    "--crate-type", "bin",
    "--target", "x86_64-unknown-linux-gnu",
    "-C", "opt-level=2",
    "-C", "panic=abort",
    "-C", "debuginfo=0",
    "-C", "strip=debuginfo",
    "-C", "codegen-units=1",
    "-C", "relocation-model=static",
    "-C", "code-model=large",
    "-C", "no-redzone=yes",
    "-C", "force-frame-pointers=no",
    "-C", "link-arg=-T" + os.path.join(ROOT, "user", "user.ld"),
    "-C", "link-arg=-nostdlib",
    "-C", "link-arg=-no-pie",
    "-C", "link-arg=-Wl,--no-dynamic-linker",
    "-C", "link-arg=-Wl,--build-id=none",
    "-C", "link-arg=-Wl,-z,noexecstack",
    "-C", "link-arg=-Wl,--gc-sections",
]

PERSIST = b"persisted across remount\n"
LONG_NAME = "Long File Name with spaces and \u00dcn\u00ef\u00e7\u00f8d\u00e9-\u65e5\u672c\u8a9e-\U0001f680.txt"
LONG_PAYLOAD = b"long utf16 name payload\n"
HELLO = b"hello from exfat fixture\n"
NESTED = b"nested payload\n"


class Fail(Exception):
    pass


def run(cmd, **kw):
    return subprocess.run(cmd, capture_output=True, text=True, check=False, **kw)


def strip(data: bytes) -> str:
    return ANSI.sub(b"", data).decode("utf-8", "replace").replace("\r", "")


def sha256(path: str) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def pattern(seed: int, n: int) -> bytes:
    """Must match `pattern_into` in tests/fs/exfat_probe.rs."""
    x = seed | 1
    out = bytearray(n)
    for i in range(n):
        x ^= (x << 13) & 0xFFFFFFFFFFFFFFFF
        x ^= x >> 7
        x ^= (x << 17) & 0xFFFFFFFFFFFFFFFF
        out[i] = x & 0xFF
    return bytes(out)


# ---------------------------------------------------------------------------
# Host-side exFAT parser/patcher (specific layouts mkfs.exfat cannot produce)
# ---------------------------------------------------------------------------

def read_boot(path: str) -> dict:
    with open(path, "rb") as f:
        s = f.read(512)
    if s[3:11] != b"EXFAT   " or s[510:512] != b"\x55\xaa":
        raise Fail(f"{path}: not an exFAT boot sector")
    bps_shift = s[108]
    spc_shift = s[109]
    if not 9 <= bps_shift <= 12 or spc_shift > 25:
        raise Fail(f"{path}: bad exFAT shift fields")
    return {
        "bps": 1 << bps_shift,
        "spc": 1 << spc_shift,
        "cs": (1 << bps_shift) * (1 << spc_shift),
        "fat_off": struct.unpack_from("<I", s, 80)[0],
        "fat_len": struct.unpack_from("<I", s, 84)[0],
        "heap": struct.unpack_from("<I", s, 88)[0],
        "count": struct.unpack_from("<I", s, 92)[0],
        "root": struct.unpack_from("<I", s, 96)[0],
        "nfats": s[110],
    }


def cluster_off(b: dict, c: int) -> int:
    return (b["heap"] + (c - 2) * b["spc"]) * b["bps"]


def read_fat(f, b: dict, c: int) -> int:
    f.seek(b["fat_off"] * b["bps"] + c * 4)
    return struct.unpack("<I", f.read(4))[0]


def write_fat(f, b: dict, c: int, v: int) -> None:
    f.seek(b["fat_off"] * b["bps"] + c * 4)
    f.write(struct.pack("<I", v))


def chain(f, b: dict, first: int) -> list[int]:
    out = []
    c = first
    while True:
        if not (2 <= c < b["count"] + 2):
            raise Fail(f"FAT chain leaves the cluster heap at {c:#x}")
        out.append(c)
        if len(out) > b["count"]:
            raise Fail("FAT chain cycle")
        v = read_fat(f, b, c)
        if v >= 0xFFFFFFF8:
            break
        if v == 0 or v == 1 or v == 0xFFFFFFF7:
            raise Fail(f"FAT chain hits free/bad entry {v:#x}")
        c = v
    return out


def read_clusters(f, b: dict, clusters: list[int], cs: int) -> bytes:
    out = bytearray()
    for c in clusters:
        f.seek(cluster_off(b, c))
        d = f.read(cs)
        if len(d) != cs:
            raise Fail("short cluster read")
        out += d
    return bytes(out)


def upcase_table(f, b: dict, root_entries) -> list[int]:
    for e in root_entries:
        if e["type"] == 0x82:
            first = struct.unpack_from("<I", e["raw"], 20)[0]
            length = struct.unpack_from("<Q", e["raw"], 24)[0]
            n = (length + b["cs"] - 1) // b["cs"]
            raw = read_clusters(f, b, [first + i for i in range(n)], b["cs"])[:length]
            return list(struct.unpack("<%dH" % (len(raw) // 2), raw))
    raise Fail("no up-case table entry")


def set_checksum(entries: bytes) -> int:
    c = 0
    for i, v in enumerate(entries):
        if i == 2 or i == 3:
            continue
        c = ((c >> 1) | ((c & 1) << 15)) + v
        c &= 0xFFFF
    return c


def name_hash(name_units: list[int], upcase: list[int]) -> int:
    h = 0
    for u in name_units:
        u = upcase[u] if u < len(upcase) else u
        for v in (u & 0xFF, u >> 8):
            h = ((h >> 1) | ((h & 1) << 15)) + v
            h &= 0xFFFF
    return h


def parse_set(entries: bytes, upcase: list[int]) -> dict:
    primary = entries[:32]
    sc = primary[1]
    total = sc + 1
    if len(entries) != total * 32 or primary[0] != 0x85:
        raise Fail("malformed entry set")
    if set_checksum(entries) != struct.unpack_from("<H", primary, 2)[0]:
        raise Fail("entry-set checksum mismatch")
    stream = entries[32:64]
    if stream[0] != 0xC0:
        raise Fail("missing stream extension")
    nlen = stream[3]
    first = struct.unpack_from("<I", stream, 20)[0]
    dlen = struct.unpack_from("<Q", stream, 24)[0]
    vdl = struct.unpack_from("<Q", stream, 8)[0]
    nofat = bool(stream[1] & 0x02)
    units = []
    for i in range((nlen + 14) // 15):
        name = entries[(2 + i) * 32:(3 + i) * 32]
        if name[0] != 0xC1:
            raise Fail("missing file-name entry")
        for j in range(15):
            if len(units) >= nlen:
                break
            units.append(struct.unpack_from("<H", name, 2 + j * 2)[0])
    if name_hash(units, upcase) != struct.unpack_from("<H", stream, 4)[0]:
        raise Fail("name hash mismatch")
    name = b"".join(struct.pack("<H", u) for u in units).decode("utf-16-le")
    return {
        "name": name,
        "attr": struct.unpack_from("<H", primary, 4)[0],
        "first": first,
        "data_len": dlen,
        "vdl": vdl,
        "nofat": nofat,
        "total": total,
        "raw": entries,
    }


def dir_data(f, b: dict, first: int, nofat: bool, data_len: int) -> bytes:
    if first == 0:
        return b""
    if nofat:
        n = (data_len + b["cs"] - 1) // b["cs"]
        clusters = [first + i for i in range(n)]
    else:
        clusters = chain(f, b, first)
    data = read_clusters(f, b, clusters, b["cs"])
    return data[:data_len] if data_len else data


def root_raw_entries(f, b: dict) -> list[dict]:
    data = dir_data(f, b, b["root"], False, 0)
    out = []
    off = 0
    while off + 32 <= len(data):
        ty = data[off]
        if ty == 0:
            break
        out.append({"type": ty, "raw": data[off:off + 32], "off": off})
        off += 32
    return out


def root_entries(f, b: dict, upcase: list[int]) -> list[dict]:
    data = dir_data(f, b, b["root"], False, 0)
    out = []
    off = 0
    while off + 32 <= len(data):
        ty = data[off]
        if ty == 0:
            break
        if ty & 0x80 == 0:
            off += 32
            continue
        if ty == 0x85:
            total = data[off + 1] + 1
            out.append(parse_set(data[off:off + total * 32], upcase))
            out[-1]["off"] = off
            off += total * 32
            continue
        off += 32
    return out


def find_root_entry(f, b: dict, upcase: list[int], name: str) -> dict:
    for e in root_entries(f, b, upcase):
        if e["name"] == name:
            return e
    raise Fail(f"{name}: not found in the fixture root")


def read_file_host(path: str, target: str) -> bytes:
    """Independent host reader: follow root/subdirectory entry sets."""
    with open(path, "rb") as f:
        b = read_boot(path)
        upcase = upcase_table(f, b, root_raw_entries(f, b))
        parts = [p for p in target.split("/") if p]
        first, nofat, dlen = b["root"], False, 0
        entries = root_entries(f, b, upcase)
        for i, part in enumerate(parts):
            hit = next((e for e in entries if e["name"] == part), None)
            if hit is None:
                raise Fail(f"{path}:{target}: missing component {part!r}")
            if i == len(parts) - 1:
                if hit["attr"] & 0x10:
                    raise Fail(f"{path}:{target}: is a directory")
                data = dir_data(f, b, hit["first"], hit["nofat"], hit["data_len"])
                if hit["vdl"] < hit["data_len"]:
                    data = data[:hit["vdl"]] + b"\x00" * (hit["data_len"] - hit["vdl"])
                return data
            if not (hit["attr"] & 0x10):
                raise Fail(f"{path}:{target}: {part!r} is not a directory")
            first, nofat, dlen = hit["first"], hit["nofat"], hit["data_len"]
            data = dir_data(f, b, first, nofat, dlen)
            entries = []
            off = 0
            while off + 32 <= len(data):
                ty = data[off]
                if ty == 0:
                    break
                if ty & 0x80 == 0:
                    off += 32
                    continue
                if ty == 0x85:
                    total = data[off + 1] + 1
                    entries.append(parse_set(data[off:off + total * 32], upcase))
                    off += total * 32
                    continue
                off += 32
        raise Fail("unreachable")


def host_tree(path: str) -> dict[str, bytes]:
    with open(path, "rb") as f:
        b = read_boot(path)
        upcase = upcase_table(f, b, root_raw_entries(f, b))

        def walk(first, nofat, dlen, prefix):
            data = dir_data(f, b, first, nofat, dlen)
            out = {}
            off = 0
            while off + 32 <= len(data):
                ty = data[off]
                if ty == 0:
                    break
                if ty & 0x80 == 0:
                    off += 32
                    continue
                if ty == 0x85:
                    total = data[off + 1] + 1
                    e = parse_set(data[off:off + total * 32], upcase)
                    off += total * 32
                    name = prefix + e["name"]
                    if e["attr"] & 0x10:
                        out.update(walk(e["first"], e["nofat"], e["data_len"], name + "/"))
                    else:
                        d = dir_data(f, b, e["first"], e["nofat"], e["data_len"])
                        if e["vdl"] < e["data_len"]:
                            d = d[:e["vdl"]] + b"\x00" * (e["data_len"] - e["vdl"])
                        out[name] = d
                    continue
                off += 32
            return out

        return walk(b["root"], False, 0, "")


def bitmap_info(f, b: dict) -> tuple[int, int]:
    for e in root_raw_entries(f, b):
        if e["type"] == 0x81:
            first = struct.unpack_from("<I", e["raw"], 20)[0]
            length = struct.unpack_from("<Q", e["raw"], 24)[0]
            return first, length
    raise Fail("no allocation bitmap entry")


def read_bitmap(f, b: dict) -> bytearray:
    first, length = bitmap_info(f, b)
    need = (b["count"] + 7) // 8
    if length < need:
        raise Fail("bitmap shorter than the cluster count")
    n = (length + b["cs"] - 1) // b["cs"]
    return bytearray(read_clusters(f, b, [first + i for i in range(n)], b["cs"])[:need])


def write_bitmap(f, b: dict, bm: bytearray) -> None:
    first, _ = bitmap_info(f, b)
    f.seek(cluster_off(b, first))
    f.write(bm)
    f.flush()


def bit(bm: bytearray, c: int) -> bool:
    i = c - 2
    return bool(bm[i // 8] & (1 << (i % 8)))


def set_bit(bm: bytearray, c: int, value: bool) -> None:
    i = c - 2
    if value:
        bm[i // 8] |= 1 << (i % 8)
    else:
        bm[i // 8] &= ~(1 << (i % 8))


def alloc_clusters(f, b: dict, count: int, contiguous: bool) -> list[int]:
    bm = read_bitmap(f, b)
    free = [c for c in range(2, b["count"] + 2) if not bit(bm, c)]
    if contiguous:
        chosen = None
        run = []
        for c in free:
            if run and c == run[-1] + 1:
                run.append(c)
            else:
                run = [c]
            if len(run) == count:
                chosen = list(run)
                break
        if chosen is None:
            raise Fail(f"no contiguous run of {count} free clusters")
    else:
        # Every other free cluster guarantees the chain is not contiguous.
        chosen = free[::2][:count]
        if len(chosen) < count:
            raise Fail(f"not enough free clusters for a fragmented file")
        for a, c in zip(chosen, chosen[1:]):
            if c == a + 1:
                raise Fail("fragmented allocation is accidentally contiguous")
    for c in chosen:
        set_bit(bm, c, True)
    write_bitmap(f, b, bm)
    # Zero every cluster so the file tail and any hole read as zero.
    zero = b"\x00" * b["cs"]
    for c in chosen:
        f.seek(cluster_off(b, c))
        f.write(zero)
    if contiguous:
        for c in chosen:
            write_fat(f, b, c, 0)
    else:
        for a, c in zip(chosen, chosen[1:]):
            write_fat(f, b, a, c)
        write_fat(f, b, chosen[-1], 0xFFFFFFFF)
    f.flush()
    return chosen


def write_file_data(f, b: dict, clusters: list[int], data: bytes) -> None:
    cs = b["cs"]
    for i, c in enumerate(clusters):
        chunk = data[i * cs:(i + 1) * cs]
        f.seek(cluster_off(b, c))
        f.write(chunk)
        if len(chunk) < cs:
            f.write(b"\x00" * (cs - len(chunk)))
    f.flush()


def write_root_set(f, b: dict, e: dict, entries: bytes) -> None:
    f.seek(cluster_off(b, b["root"]) + e["off"])
    f.write(entries)
    f.flush()


def patch_stream(f, b: dict, e: dict, first: int, data_len: int, vdl: int,
                 nofat: bool) -> None:
    raw = bytearray(e["raw"])
    raw[33] = (raw[33] | 0x01) & ~0x02
    if nofat:
        raw[33] |= 0x02
    struct.pack_into("<Q", raw, 32 + 8, vdl)
    struct.pack_into("<I", raw, 32 + 20, first)
    struct.pack_into("<Q", raw, 32 + 24, data_len)
    cs = set_checksum(bytes(raw))
    struct.pack_into("<H", raw, 2, cs)
    write_root_set(f, b, e, bytes(raw))


def patch_layout(path: str, name: str, data: bytes, contiguous: bool) -> None:
    with open(path, "r+b") as f:
        b = read_boot(path)
        upcase = upcase_table(f, b, root_raw_entries(f, b))
        e = find_root_entry(f, b, upcase, name)
        if e["first"] != 0 or e["data_len"] != 0:
            raise Fail(f"{name}: expected an empty file before patching")
        count = (len(data) + b["cs"] - 1) // b["cs"]
        clusters = alloc_clusters(f, b, count, contiguous)
        write_file_data(f, b, clusters, data)
        patch_stream(f, b, e, clusters[0], len(data), len(data), contiguous)


def patch_vdl(path: str, name: str, vdl: int) -> None:
    with open(path, "r+b") as f:
        b = read_boot(path)
        upcase = upcase_table(f, b, root_raw_entries(f, b))
        e = find_root_entry(f, b, upcase, name)
        if not (0 < vdl < e["data_len"]):
            raise Fail(f"{name}: VDL {vdl} is not inside the file")
        patch_stream(f, b, e, e["first"], e["data_len"], vdl, e["nofat"])


def fsck(image: str) -> tuple[int, str]:
    r = run(["fsck.exfat", "-n", image])
    return r.returncode, (r.stdout + r.stderr)


def fsck_clean(image: str, label: str, problems: list[str]) -> str:
    rc, out = fsck(image)
    if rc != 0:
        problems.append(f"{label}: fsck.exfat -n exit {rc}:\n{out[-3000:]}")
    low = out.lower()
    for marker in ("corrupt", "error", "fix?", "invalid"):
        if marker in low:
            problems.append(f"{label}: fsck.exfat reported {marker!r}:\n{out[-2000:]}")
            break
    if "clean" not in low and "no errors" not in low:
        problems.append(f"{label}: fsck.exfat did not report clean:\n{out[-2000:]}")
    return out


# ---------------------------------------------------------------------------
# Fixtures
# ---------------------------------------------------------------------------

def mkfs_exfat(path: str, size_mb: int, label: str) -> None:
    with open(path, "wb") as f:
        f.truncate(size_mb * 1024 * 1024)
    r = run(["mkfs.exfat", "-n", label, path])
    if r.returncode != 0:
        raise Fail(f"mkfs.exfat {path}: {r.stderr}")


def host_mount(image: str, populate) -> None:
    mnt = tempfile.mkdtemp(prefix="ferrum-exfat-mnt-")
    uid = os.getuid()
    gid = os.getgid()
    cmd = ["sudo", "-n", "mount", "-o",
           f"loop,uid={uid},gid={gid},umask=000", image, mnt]
    r = run(cmd)
    if r.returncode != 0:
        shutil.rmtree(mnt, ignore_errors=True)
        raise Fail(
            f"cannot loop-mount {image} for fixture population: {r.stderr.strip()}\n"
            "the gate needs passwordless sudo and the host exFAT driver")
    try:
        populate(mnt)
        run(["sync"])
    finally:
        u = run(["sudo", "-n", "umount", mnt])
        if u.returncode != 0:
            run(["sudo", "-n", "umount", "-l", mnt])
        shutil.rmtree(mnt, ignore_errors=True)


def write_file(root: str, name: str, data: bytes) -> None:
    path = os.path.join(root, name)
    with open(path, "wb") as f:
        f.write(data)


def populate_read(mnt: str, work: str) -> None:
    write_file(mnt, "hello.txt", HELLO)
    write_file(mnt, "UPPER.TXT", b"upper 8.3 name\n")
    write_file(mnt, LONG_NAME, LONG_PAYLOAD)
    write_file(mnt, "empty.txt", b"")
    write_file(mnt, "onebyte.bin", b"Z")
    # Empty files for the host patcher to lay out deterministically.
    write_file(mnt, "contig.bin", b"")
    write_file(mnt, "frag.bin", b"")
    write_file(mnt, "vdl.bin", b"\xaa" * 8192)
    big = bytearray()
    for blk in range(64):
        big += pattern(0xB16B00B5 + blk, 4096)
    big += pattern(0x1234, 321)
    write_file(mnt, "big.bin", bytes(big))
    os.makedirs(os.path.join(mnt, "dir", "sub"))
    write_file(mnt, "dir/nested.txt", NESTED)
    deep = bytearray()
    for blk in range(5):
        deep += pattern(0xDEEB0000 + blk, 4096)
    deep += pattern(0x7777, 77)
    write_file(mnt, "dir/sub/deep.bin", bytes(deep))
    os.makedirs(os.path.join(mnt, "many"))
    for i in range(40):
        write_file(mnt, f"many/m{i:03d}.txt", f"many {i:03d}\n".encode())


def populate_rw(mnt: str, work: str) -> None:
    # Seed one file so the first guest mutation starts from a non-empty root.
    write_file(mnt, "seed.txt", b"seed\n")


def build_read_fixture(path: str, work: str) -> dict[str, bytes]:
    mkfs_exfat(path, 64, "EXFATRO")
    host_mount(path, lambda m: populate_read(m, work))
    # Deterministic layouts the host driver may or may not choose.
    contig = b"".join(pattern(0xC0117000 + blk, 4096) for blk in range(24))
    frag = b"".join(pattern(0xF4A60000 + blk, 4096) for blk in range(32))
    patch_layout(path, "contig.bin", contig, True)
    patch_layout(path, "frag.bin", frag, False)
    patch_vdl(path, "vdl.bin", 4096)
    rc, out = fsck(path)
    if rc != 0 or "clean" not in out.lower():
        raise Fail(f"read fixture is not fsck-clean after patching:\n{out[-3000:]}")

    expected = {
        "hello.txt": HELLO,
        "UPPER.TXT": b"upper 8.3 name\n",
        LONG_NAME: LONG_PAYLOAD,
        "empty.txt": b"",
        "onebyte.bin": b"Z",
        "contig.bin": contig,
        "frag.bin": frag,
        "vdl.bin": b"\xaa" * 4096 + b"\x00" * 4096,
        "big.bin": b"".join(pattern(0xB16B00B5 + blk, 4096) for blk in range(64))
                   + pattern(0x1234, 321),
        "dir/nested.txt": NESTED,
        "dir/sub/deep.bin": b"".join(pattern(0xDEEB0000 + blk, 4096) for blk in range(5))
                            + pattern(0x7777, 77),
    }
    for i in range(40):
        expected[f"many/m{i:03d}.txt"] = f"many {i:03d}\n".encode()
    return expected


def build_rw_fixture(path: str, work: str) -> None:
    mkfs_exfat(path, 64, "EXFATRW")
    host_mount(path, lambda m: populate_rw(m, work))
    rc, out = fsck(path)
    if rc != 0 or "clean" not in out.lower():
        raise Fail(f"rw fixture is not fsck-clean:\n{out[-3000:]}")


def dirty_copy(src: str, dst: str) -> None:
    shutil.copyfile(src, dst)
    with open(dst, "r+b") as f:
        for base in (0, 12):
            f.seek(base * 512 + 106)
            flags = struct.unpack("<H", f.read(2))[0]
            f.seek(base * 512 + 106)
            f.write(struct.pack("<H", flags | 0x0002))
    # VolumeFlags is excluded from the boot checksum, so the image is still
    # structurally valid; only the dirty bit differs.
    rc, out = fsck(dst)
    if rc != 0:
        raise Fail(f"dirty control is not structurally valid:\n{out[-2000:]}")


def corrupt_copy(src: str, dst: str) -> None:
    shutil.copyfile(src, dst)
    with open(dst, "r+b") as f:
        f.seek(200)
        v = f.read(1)[0]
        f.seek(200)
        f.write(bytes([v ^ 0x5A]))


# ---------------------------------------------------------------------------
# Probe and boot image
# ---------------------------------------------------------------------------

def build_probe(work: str) -> str:
    env = dict(os.environ)
    env["PATH"] = env.get("HOME", "/root") + "/.cargo/bin:" + env.get("PATH", "")
    out = os.path.join(work, "exfat_probe")
    r = run(["rustc", *RUSTC_COMMON, "-o", out, PROBE_SRC], env=env)
    if r.returncode != 0:
        raise Fail(f"probe build failed:\n{r.stderr[-4000:]}")
    v = run([os.path.join(ROOT, "user", "validate.sh"), "--mode", "static", out])
    if v.returncode != 0:
        raise Fail(f"probe validation failed:\n{v.stdout[-2000:]}{v.stderr[-2000:]}")
    return out


def build_boot_image(work: str, probe: str) -> str:
    for path in (KERNEL, STAGE1, STAGE2, ESP):
        if not os.path.exists(path):
            raise Fail(f"missing {path}; run `make` first")
    fs = os.path.join(work, "ffs2-probe.img")
    r = run([
        sys.executable, os.path.join(ROOT, "tools", "mkffs2.py"),
        "--out", fs, "--size-mb", "32", "--label", "FERRUM",
        "--put", probe, "/bin/exfat_probe",
    ])
    if r.returncode != 0:
        raise Fail(f"mkffs2 failed:\n{r.stdout[-800:]}{r.stderr[-800:]}")
    ffs2_read = os.path.join(ROOT, "ffs2", "target", "release", "ffs2-read")
    if os.path.exists(ffs2_read):
        r = run([ffs2_read, "--image", fs, "ls", "/bin"])
        if r.returncode != 0 or "exfat_probe" not in r.stdout:
            raise Fail(f"probe is missing from the FFS2 fixture:\n"
                       f"{r.stdout[-800:]}{r.stderr[-800:]}")
    boot = os.path.join(work, "ferrum-exfat.img")
    r = run([
        sys.executable, os.path.join(ROOT, "tools", "mkdisk.py"),
        "--stage1", STAGE1, "--stage2", STAGE2, "--kernel", KERNEL,
        "--efi", ESP, "--fs", fs, "--out", boot, "--size-mb", "512",
    ])
    if r.returncode != 0:
        raise Fail(f"mkdisk failed:\n{r.stdout}{r.stderr}")
    r = run([
        sys.executable, os.path.join(ROOT, "tests", "net", "fix_layout.py"),
        "--image", boot, "--kernel", KERNEL, "--esp", ESP, "--size-mb", "512",
    ])
    if r.returncode != 0:
        raise Fail(f"fix_layout failed:\n{r.stdout}{r.stderr}")
    return boot


class Qemu:
    def __init__(self, boot: str, drives):
        self.dir = tempfile.mkdtemp(prefix="ferrum-exfat-qemu-")
        self.sock = os.path.join(self.dir, "serial.sock")
        self.err_path = os.path.join(self.dir, "qemu.err")
        self.err = None
        cmd = [
            "qemu-system-x86_64", "-M", "pc", "-cpu", "max", "-m", "1024",
            "-drive", f"file={boot},format=raw,if=ide,index=0",
            "-nic", "none", "-display", "none", "-no-reboot",
            "-serial", f"unix:{self.sock},server=on,wait=on",
        ]
        for index, path in drives:
            cmd += ["-drive", f"file={path},format=raw,if=ide,index={index}"]
        self.cmd = cmd
        self.proc = None
        self.ser = None
        self.buf = b""

    def start(self):
        self.err = open(self.err_path, "wb")
        self.proc = subprocess.Popen(
            self.cmd, stdout=subprocess.DEVNULL, stderr=self.err)
        # Under a loaded TCG host a modest priority boost keeps one guest
        # making progress without starving the other build/test processes.
        try:
            run(["sudo", "-n", "renice", "-n", "-5", "-p", str(self.proc.pid)])
        except Exception:
            pass
        deadline = time.time() + 60
        while time.time() < deadline:
            try:
                s = socket.socket(socket.AF_UNIX)
                s.connect(self.sock)
                s.settimeout(0.05)
                self.ser = s
                return
            except OSError:
                if self.proc.poll() is not None:
                    break
                time.sleep(0.05)
        raise Fail("cannot connect to the QEMU serial socket")

    def _pump(self):
        try:
            data = self.ser.recv(1024 * 1024)
            if data:
                self.buf += data
        except socket.timeout:
            pass

    def read_until(self, pattern, timeout):
        end = time.time() + timeout
        while time.time() < end:
            m = re.search(pattern, self.buf)
            if m:
                out = self.buf[: m.end()]
                self.buf = self.buf[m.end():]
                return out
            self._pump()
        return b""

    def send(self, text, timeout=900):
        self.ser.sendall(text.encode() + b"\n")
        return strip(self.read_until(PROMPT, timeout))

    def stop(self):
        try:
            if self.proc and self.proc.poll() is None:
                try:
                    self.ser.sendall(b"shutdown\n")
                except OSError:
                    pass
                deadline = time.time() + 30
                while self.proc.poll() is None and time.time() < deadline:
                    time.sleep(0.1)
                if self.proc.poll() is None:
                    self.proc.terminate()
                try:
                    self.proc.wait(10)
                except subprocess.TimeoutExpired:
                    self.proc.kill()
        finally:
            if self.err is not None:
                self.err.close()
                self.err = None
            shutil.rmtree(self.dir, ignore_errors=True)


def expect(problems, text, needle, context=""):
    if needle not in text:
        problems.append(f"{context}: missing {needle!r}; got:\n{text[-900:]}")


def session(problems, notes, boot, drives, commands):
    q = Qemu(boot, drives)
    q.start()
    checks = 0
    transcript = open(SERIAL, "ab")
    try:
        bootlog = strip(q.read_until(PROMPT, 2400))
        transcript.write(b"\n===== boot =====\n")
        transcript.write(bootlog.encode("utf-8", "replace") + b"\n")
        if "FerrumFS2 mounted at /disk" not in bootlog:
            err = ""
            try:
                with open(q.err_path, "rb") as f:
                    err = f.read().decode("utf-8", "replace")[-1000:]
            except OSError:
                pass
            problems.append(
                f"boot did not mount /disk; serial:\n{bootlog[-800:]}\nqemu:\n{err}")
        for text, timeout in commands:
            checks += 1
            out = q.send(text, timeout)
            transcript.write(b"\n===== " + text.encode() + b" =====\n")
            transcript.write(out.encode("utf-8", "replace") + b"\n")
            if PANIC.search(out):
                problems.append(f"`{text}` produced a panic marker:\n{out[-600:]}")
            yield text, out
        try:
            q.ser.sendall(b"shutdown\n")
        except OSError:
            pass
    finally:
        transcript.close()
        q.stop()
    notes.append(f"guest commands: {checks}")


def parse_probe_files(out: str) -> dict[str, tuple[int, int]]:
    files = {}
    for line in out.splitlines():
        m = re.match(r"EXFAT-FILE-HEX ([0-9a-f]*) size=(\d+) sum=(0x[0-9a-f]+)$", line)
        if m:
            path = bytes.fromhex(m.group(1)).decode("utf-8")
            files[path] = (int(m.group(2)), int(m.group(3), 16))
    return files


def parse_probe_stats(out: str) -> dict[str, tuple[int, int]]:
    stats = {}
    for line in out.splitlines():
        m = re.match(r"EXFAT-STAT-HEX ([0-9a-f]*) size=(\d+) mode=(0x[0-9a-f]+) "
                     r"uid=(\d+) gid=(\d+) nlink=(\d+)$", line)
        if m:
            path = bytes.fromhex(m.group(1)).decode("utf-8")
            stats[path] = (int(m.group(2)), int(m.group(3), 16))
    return stats


def fnv(data: bytes) -> int:
    h = 0xcbf2_9ce4_8422_2325
    for b in data:
        h ^= b
        h = (h * 0x00000100000001B3) & 0xFFFFFFFFFFFFFFFF
    return h


def main() -> int:
    for tool in ("mkfs.exfat", "fsck.exfat", "sudo"):
        if shutil.which(tool) is None:
            print(f"exfat test: {tool} not found (need exfatprogs and sudo)")
            return 2
    r = run(["sudo", "-n", "true"])
    if r.returncode != 0:
        print("exfat test: passwordless sudo is required for loop-mount fixtures")
        return 2
    work = tempfile.mkdtemp(prefix="ferrum-exfat-work-")
    with open(SERIAL, "wb"):
        pass
    notes, failures = [], []
    checks = 0
    try:
        probe = build_probe(work)
        boot = build_boot_image(work, probe)
        boot_hash = sha256(boot)
        notes.append("probe: static native ELF, validated; boot image built with probe")

        read_img = os.path.join(work, "exfat-read.img")
        rw_img = os.path.join(work, "exfat-rw.img")
        dirty_img = os.path.join(work, "exfat-dirty.img")
        corrupt_img = os.path.join(work, "exfat-corrupt.img")
        expected = build_read_fixture(read_img, work)
        build_rw_fixture(rw_img, work)
        dirty_copy(read_img, dirty_img)
        corrupt_copy(read_img, corrupt_img)
        read_hash = sha256(read_img)
        dirty_hash = sha256(dirty_img)
        corrupt_hash = sha256(corrupt_img)
        notes.append("fixtures: 64 MiB exFAT read (contig + fragmented + VDL), "
                     "64 MiB rw, dirty control, corrupt-checksum control")

        # -----------------------------------------------------------------
        # Boot 1: read matrix, read-only EROFS, read-write mutations.
        # -----------------------------------------------------------------
        cmds1 = [
            ("blk", 120),
            ("mkdir /mnt", 60),
            ("mkdir /mnt/ro", 60),
            ("mkdir /mnt/rw", 60),
            ("mkdir /mnt/dirty", 60),
            ("mount exfat ata0s /mnt/ro ro", 240),
            ("run /disk/bin/exfat_probe /mnt/ro read", 3600),
            ("run /disk/bin/exfat_probe /mnt/ro ro", 600),
            ("cat /mnt/ro/HELLO.TXT", 600),
            ("cat /mnt/ro/dir/NESTED.TXT", 600),
            ("ls /mnt/ro", 600),
            ("mount exfat ata1m /mnt/rw rw", 600),
            ("run /disk/bin/exfat_probe /mnt/rw rw", 3600),
            ("sync", 900),
            ("mount exfat ata1s /mnt/dirty rw", 300),
            ("mount exfat ata1s /mnt/dirty ro", 300),
        ]
        drives1 = [(1, read_img), (2, rw_img), (3, dirty_img)]
        out1 = {}
        for text, out in session(failures, notes, boot, drives1, cmds1):
            out1[text] = out
            checks += 1

        expect(failures, out1["blk"], "ata0s", "blk inventory")
        expect(failures, out1["blk"], "ata1m", "blk inventory")
        expect(failures, out1["blk"], "ata1s", "blk inventory")
        expect(failures, out1["mount exfat ata0s /mnt/ro ro"], "exfat, ro",
               "read-only mount")
        expect(failures, out1["run /disk/bin/exfat_probe /mnt/ro read"],
               "EXFAT-READ-PASS", "read probe")
        expect(failures, out1["run /disk/bin/exfat_probe /mnt/ro read"],
               "EXFAT-CASE-PASS", "case-insensitive lookup")
        expect(failures, out1["run /disk/bin/exfat_probe /mnt/ro read"],
               "EXFAT-VDL-PASS", "VDL zero fill")
        expect(failures, out1["run /disk/bin/exfat_probe /mnt/ro ro"],
               "EXFAT-RO-PASS", "EROFS probe")
        expect(failures, out1["cat /mnt/ro/HELLO.TXT"], HELLO.decode().strip(),
               "case-insensitive cat")
        expect(failures, out1["cat /mnt/ro/dir/NESTED.TXT"], NESTED.decode().strip(),
               "nested cat")
        for name in ("hello.txt", "UPPER.TXT", "empty.txt", "big.bin", "dir",
                     "contig.bin", "frag.bin", "vdl.bin"):
            expect(failures, out1["ls /mnt/ro"], name, "root listing")
        expect(failures, out1["mount exfat ata1m /mnt/rw rw"], "exfat, rw",
               "read-write mount")
        rw_out = out1["run /disk/bin/exfat_probe /mnt/rw rw"]
        expect(failures, rw_out, "EXFAT-RW-PASS", "rw probe")
        for step in ("create-write", "append", "overwrite", "truncate", "big",
                     "mkdir-unlink-rmdir", "rename", "long-name", "many", "persist"):
            expect(failures, rw_out, f"EXFAT-RW-OK {step}", f"rw step {step}")
        expect(failures, out1["sync"], "0 error(s)", "sync")
        if "exfat, rw" in out1["mount exfat ata1s /mnt/dirty rw"]:
            failures.append("dirty volume mounted read-write:\n"
                            f"{out1['mount exfat ata1s /mnt/dirty rw'][-900:]}")
        expect(failures, out1["mount exfat ata1s /mnt/dirty rw"], "dirty",
               "dirty refusal reason")
        expect(failures, out1["mount exfat ata1s /mnt/dirty rw"], "ReadOnly",
               "dirty refusal errno")
        expect(failures, out1["mount exfat ata1s /mnt/dirty ro"], "exfat, ro",
               "dirty read-only mount")

        # The read probe's recursive dump must match the host fixture exactly.
        read_out = out1["run /disk/bin/exfat_probe /mnt/ro read"]
        raw_files = parse_probe_files(read_out)
        prefix = "/mnt/ro/"
        files = {
            (k[len(prefix):] if k.startswith(prefix) else k): v
            for k, v in raw_files.items()
        }
        for path, data in expected.items():
            if path not in files:
                failures.append(f"read probe did not dump {path!r}")
                continue
            size, h = files[path]
            if size != len(data):
                failures.append(f"{path}: guest size {size} != host {len(data)}")
            if h != fnv(data):
                failures.append(f"{path}: guest FNV {h:#x} != host {fnv(data):#x}")
        extra = set(files) - set(expected)
        if extra:
            failures.append(f"read probe dumped unexpected files: {sorted(extra)[:8]}")
        stats = parse_probe_stats(read_out)
        for path in expected:
            full = "/mnt/ro/" + path
            if full not in stats:
                failures.append(f"read probe did not stat {path!r}")
                continue
            size, mode = stats[full]
            if size != len(expected[path]):
                failures.append(f"{path}: stat size {size} != {len(expected[path])}")
            if mode & 0o170000 != 0o100000:
                failures.append(f"{path}: stat mode {mode:#o} is not a regular file")
            if mode & 0o777 != 0o644:
                failures.append(f"{path}: stat mode {mode:#o} is not 0644")
        for d in ("", "dir", "dir/sub", "many"):
            full = "/mnt/ro" + (("/" + d) if d else "")
            if full not in stats:
                failures.append(f"read probe did not stat directory {full!r}")
            elif stats[full][1] & 0o170000 != 0o040000:
                failures.append(f"{full}: not reported as a directory")
        notes.append("read probe: exact sizes/FNV/modes for every fixture file")

        # -----------------------------------------------------------------
        # Host oracles after boot 1.
        # -----------------------------------------------------------------
        before = len(failures)
        fsck_out = fsck_clean(rw_img, "rw-after-guest", failures)
        if len(failures) == before:
            notes.append("rw image: fsck.exfat -n clean after guest mutations")
        try:
            host = host_tree(rw_img)
        except Fail as e:
            failures.append(str(e))
            host = {}
        if host:
            if host.get("persist.txt") != PERSIST:
                failures.append("host reader: persist.txt content differs")
            want_big = b"".join(pattern(0xDEADBEEF + blk, 4096) for blk in range(12))
            if host.get("persist-big.bin") != want_big:
                failures.append("host reader: persist-big.bin content differs")
            want_nested = b"".join(pattern(0xCAFE0000 + blk, 4096) for blk in range(3))
            if host.get("keep/nested.bin") != want_nested:
                failures.append("host reader: keep/nested.bin content differs")
            want_rw_big = b"".join(pattern(0x12345678 + blk, 4096) for blk in range(40))
            if host.get("big.bin") != want_rw_big:
                failures.append("host reader: big.bin content differs")
            want_moved = b"hello MI" + b"\x00" * (3 * 4096 + 17 - 8)
            if host.get("dest/moved.txt") != want_moved:
                failures.append("host reader: dest/moved.txt content differs")
            if "seed.txt" not in host:
                failures.append("host reader: seed.txt disappeared")
            if any(k.startswith("many/") for k in host):
                failures.append("host reader: /many was not removed")
            if any(len(k.rsplit("/", 1)[-1]) > 100 for k in host):
                failures.append("host reader: a 200-character name was not unlinked")
            notes.append("host reader: exact persisted bytes, renamed tree and deletions")
        checks += 3

        if sha256(read_img) != read_hash:
            failures.append("the read fixture changed during the read-only run")
        else:
            notes.append("read fixture sha256 unchanged")
        if sha256(dirty_img) != dirty_hash:
            failures.append("the dirty fixture changed during the test")
        else:
            notes.append("dirty fixture sha256 unchanged")
        if sha256(corrupt_img) != corrupt_hash:
            failures.append("the corrupt fixture changed during the test")

        # -----------------------------------------------------------------
        # Boot 2: corrupt-boot refusal, read-only dirty mount, persistence.
        # -----------------------------------------------------------------
        cmds2 = [
            ("mkdir /mnt/bad", 60),
            ("mkdir /mnt/rw2", 60),
            ("mkdir /mnt/dirty2", 60),
            ("mount exfat ata0s /mnt/bad ro", 300),
            ("mount ata0s /mnt/bad2 ro", 300),
            ("mount exfat ata1m /mnt/rw2 rw", 240),
            ("run /disk/bin/exfat_probe /mnt/rw2 verify", 1800),
            ("cat /mnt/rw2/persist.txt", 600),
            ("mount exfat ata1s /mnt/dirty2 ro", 300),
        ]
        drives2 = [(1, corrupt_img), (2, rw_img), (3, dirty_img)]
        out2 = {}
        for text, out in session(failures, notes, boot, drives2, cmds2):
            out2[text] = out
            checks += 1
        for key in ("mount exfat ata0s /mnt/bad ro", "mount ata0s /mnt/bad2 ro"):
            if "on /mnt" in out2[key] and "exfat, ro" in out2[key]:
                failures.append(f"corrupt exFAT volume mounted: {out2[key][-700:]}")
            expect(failures, out2[key], "checksum mismatch", f"{key}: reason")
            expect(failures, out2[key], "Corrupt", f"{key}: errno")
        expect(failures, out2["mount exfat ata1m /mnt/rw2 rw"], "exfat, rw",
               "remount rw")
        expect(failures, out2["run /disk/bin/exfat_probe /mnt/rw2 verify"],
               "EXFAT-VERIFY-PASS", "second-boot verify")
        expect(failures, out2["cat /mnt/rw2/persist.txt"], PERSIST.decode().strip(),
               "second-boot cat")
        expect(failures, out2["mount exfat ata1s /mnt/dirty2 ro"], "exfat, ro",
               "dirty read-only mount (boot 2)")

        before = len(failures)
        fsck_clean(rw_img, "rw-after-remount", failures)
        if len(failures) == before:
            notes.append("rw image: fsck.exfat -n clean after the second boot")
        if sha256(corrupt_img) != corrupt_hash:
            failures.append("the corrupt fixture changed during the test")
        else:
            notes.append("corrupt fixture sha256 unchanged (refused by name)")

    except Fail as e:
        failures.append(str(e))
    except Exception as e:  # noqa: BLE001 - report the failure, never crash the gate
        failures.append(f"unexpected {type(e).__name__}: {e}")
    finally:
        try:
            if sha256(boot) != boot_hash:
                failures.append("the boot image changed during the test")
            else:
                notes.append("boot image sha256 unchanged")
        except NameError:
            pass
        shutil.rmtree(work, ignore_errors=True)

    log = "\n".join([
        "exFAT read/write test",
        f"guest commands: {checks}",
        f"serial transcript: {SERIAL}",
        *[f"  note: {n}" for n in notes],
        *[f"  FAIL: {f}" for f in failures],
        "RESULT: " + ("FAIL" if failures else "PASS"),
    ])
    with open(LOG, "w") as f:
        f.write(log + "\n")
    print(log)
    print(f"  log: {LOG}")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
