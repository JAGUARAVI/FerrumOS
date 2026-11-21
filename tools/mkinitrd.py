#!/usr/bin/env python3
"""Pack FerrumOS user programs into an initrd image.

Format: docs/INITRD_FORMAT.md (initrd v1), little-endian.

    struct Header {
        u64 magic;    // 0x54494E4952524546 "FERRINIT"
        u32 version;  // 1
        u32 count;    // <= 128
        u64 reserved; // 0
    };
    struct Entry {    // 88 bytes, immediately after Header
        char name[64]; // NUL-padded absolute path
        u64 offset;    // absolute from archive start
        u64 size;
        u32 mode;      // 0 = file, 1 = directory
        u32 reserved;
    };

Data starts after the entry table, aligned to 8.  Names are ASCII, <= 63
bytes; at most 128 entries.  Output is deterministic: entries are sorted
bytewise by name and no timestamps or randomness enter the image.

Usage:
    tools/mkinitrd.py [-o build/initrd.img] [--user-dir build/user]
                      [--motd FILE] [--version FILE]
    tools/mkinitrd.py --self-test
"""

from __future__ import annotations

import argparse
import hashlib
import os
import struct
import sys
from dataclasses import dataclass

MAGIC = 0x54494E4952524546  # "FERRINIT" little-endian
VERSION = 1
MAX_ENTRIES = 128
NAME_MAX = 63  # 64 bytes incl. NUL
ALIGN = 8

HEADER = struct.Struct("<QIIQ")  # 24 bytes
ENTRY = struct.Struct("<64sQQII")  # 88 bytes
assert HEADER.size == 24
assert ENTRY.size == 88

MODE_FILE = 0
MODE_DIR = 1

DEFAULT_MOTD = (
    "Welcome to FerrumOS.\n"
    "\n"
    "This is a from-scratch x86_64 monolithic Rust kernel.\n"
    "User programs live in /bin and talk to the kernel over int 0x80.\n"
    "Try: hello world, bench, files, spin, crash\n"
    "Desktop: type 'gui' at the shell prompt.\n"
)
DEFAULT_VERSION = "FerrumOS 0.1 (initrd v1)\n"

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))


@dataclass(frozen=True)
class Item:
    name: str
    data: bytes
    mode: int = MODE_FILE


@dataclass(frozen=True)
class EntryInfo:
    name: str
    offset: int
    size: int
    mode: int


def align_up(value: int, alignment: int = ALIGN) -> int:
    return (value + alignment - 1) // alignment * alignment


def validate_name(name: str) -> None:
    if not name.startswith("/"):
        raise ValueError(f"entry name must be absolute: {name!r}")
    try:
        raw = name.encode("ascii")
    except UnicodeEncodeError as exc:
        raise ValueError(f"entry name must be ASCII: {name!r}") from exc
    if not raw:
        raise ValueError("empty entry name")
    if len(raw) > NAME_MAX:
        raise ValueError(
            f"entry name too long ({len(raw)} > {NAME_MAX} bytes): {name!r}"
        )
    if b"\x00" in raw:
        raise ValueError(f"entry name contains NUL: {name!r}")
    if name.endswith("/") and name != "/":
        raise ValueError(f"entry name must not end with '/': {name!r}")
    if "//" in name:
        raise ValueError(f"entry name contains '//': {name!r}")


def build_image(items: list[Item]) -> tuple[bytes, list[EntryInfo]]:
    """Serialise items into (image bytes, entry table)."""
    if len(items) > MAX_ENTRIES:
        raise ValueError(f"too many entries: {len(items)} > {MAX_ENTRIES}")

    ordered = sorted(items, key=lambda it: it.name.encode("ascii"))
    seen: set[str] = set()
    for item in ordered:
        validate_name(item.name)
        if item.name in seen:
            raise ValueError(f"duplicate entry: {item.name!r}")
        seen.add(item.name)
        if item.mode not in (MODE_FILE, MODE_DIR):
            raise ValueError(f"bad mode {item.mode} for {item.name!r}")

    table_end = HEADER.size + ENTRY.size * len(ordered)
    cursor = align_up(table_end)

    data = bytearray(cursor)
    HEADER.pack_into(data, 0, MAGIC, VERSION, len(ordered), 0)

    entries: list[EntryInfo] = []
    for index, item in enumerate(ordered):
        if item.mode == MODE_DIR:
            payload = b""
            offset = 0
        else:
            payload = item.data
            offset = cursor
            data += payload
            cursor += len(payload)
            pad = align_up(cursor) - cursor
            if pad:
                data += b"\x00" * pad
                cursor += pad

        name = item.name.encode("ascii")
        ENTRY.pack_into(
            data,
            HEADER.size + ENTRY.size * index,
            name,
            offset,
            len(payload),
            item.mode,
            0,
        )
        entries.append(EntryInfo(item.name, offset, len(payload), item.mode))

    return bytes(data), entries


def parse_image(blob: bytes) -> tuple[dict, list[EntryInfo]]:
    """Strictly parse and validate an initrd image."""
    if len(blob) < HEADER.size:
        raise ValueError("image shorter than header")
    magic, version, count, reserved = HEADER.unpack_from(blob, 0)
    if magic != MAGIC:
        raise ValueError(f"bad magic: 0x{magic:016x}")
    if version != VERSION:
        raise ValueError(f"unsupported version: {version}")
    if count > MAX_ENTRIES:
        raise ValueError(f"entry count {count} > {MAX_ENTRIES}")
    if reserved != 0:
        raise ValueError("reserved header field is not zero")

    table_end = HEADER.size + ENTRY.size * count
    if len(blob) < table_end:
        raise ValueError("image truncated inside entry table")
    data_start = align_up(table_end)
    if len(blob) < data_start:
        raise ValueError("image truncated before data area")

    entries: list[EntryInfo] = []
    names: set[str] = set()
    for index in range(count):
        raw_name, offset, size, mode, rsv = ENTRY.unpack_from(
            blob, HEADER.size + ENTRY.size * index
        )
        nul = raw_name.find(b"\x00")
        if nul < 0:
            raise ValueError(f"entry {index}: name is not NUL-terminated")
        if any(b != 0 for b in raw_name[nul:]):
            raise ValueError(f"entry {index}: garbage after name NUL")
        try:
            name = raw_name[:nul].decode("ascii")
        except UnicodeDecodeError as exc:
            raise ValueError(f"entry {index}: name is not ASCII") from exc
        validate_name(name)
        if name in names:
            raise ValueError(f"duplicate entry name: {name!r}")
        names.add(name)
        if mode not in (MODE_FILE, MODE_DIR):
            raise ValueError(f"entry {index}: bad mode {mode}")
        if rsv != 0:
            raise ValueError(f"entry {index}: reserved field is not zero")
        if mode == MODE_DIR:
            if size != 0 or offset != 0:
                raise ValueError(f"entry {index}: directory carries data")
        else:
            if offset % ALIGN != 0:
                raise ValueError(f"entry {index}: data offset not 8-byte aligned")
            if offset < data_start:
                raise ValueError(f"entry {index}: data overlaps the entry table")
            if offset + size > len(blob):
                raise ValueError(f"entry {index}: data runs past end of image")
        entries.append(EntryInfo(name, offset, size, mode))

    entries.sort(key=lambda e: e.name.encode("ascii"))
    return (
        {"magic": magic, "version": version, "count": count, "reserved": reserved},
        entries,
    )


def read_file(path: str) -> bytes:
    with open(path, "rb") as fh:
        return fh.read()


def collect_items(
    user_dir: str, motd_path: str | None, version_path: str | None
) -> list[Item]:
    items: list[Item] = [
        Item("/bin", b"", MODE_DIR),
        Item("/etc", b"", MODE_DIR),
    ]

    if motd_path is None:
        items.append(Item("/etc/motd", DEFAULT_MOTD.encode("ascii")))
    else:
        items.append(Item("/etc/motd", read_file(motd_path)))

    if version_path is None:
        items.append(Item("/etc/version", DEFAULT_VERSION.encode("ascii")))
    else:
        items.append(Item("/etc/version", read_file(version_path)))

    if not os.path.isdir(user_dir):
        raise SystemExit(f"error: user build dir not found: {user_dir}")
    names = sorted(
        (n for n in os.listdir(user_dir) if n.endswith(".elf")),
        key=lambda n: n.encode("ascii"),
    )
    if not names:
        raise SystemExit(f"error: no *.elf programs in {user_dir}")
    for filename in names:
        stem = filename[: -len(".elf")]
        if not stem or "/" in stem:
            raise SystemExit(f"error: bad program file name: {filename}")
        items.append(Item(f"/bin/{stem}", read_file(os.path.join(user_dir, filename))))

    return items


def print_table(entries: list[EntryInfo], blob: bytes) -> None:
    print(f"  {'name':<16} {'mode':<5} {'offset':>8} {'size':>8}  sha256")
    for e in entries:
        kind = "dir" if e.mode == MODE_DIR else "file"
        if e.mode == MODE_DIR:
            digest = "-"
        else:
            digest = hashlib.sha256(
                blob[e.offset : e.offset + e.size]
            ).hexdigest()[:16]
        print(
            f"  {e.name:<16} {kind:<5} {e.offset:>8} {e.size:>8}  {digest}"
        )


def write_image(path: str, blob: bytes) -> None:
    parent = os.path.dirname(os.path.abspath(path))
    if parent:
        os.makedirs(parent, exist_ok=True)
    tmp = path + ".tmp"
    with open(tmp, "wb") as fh:
        fh.write(blob)
        fh.flush()
        os.fsync(fh.fileno())
    os.replace(tmp, path)


def self_test(user_dir: str, out_path: str) -> int:
    print("mkinitrd self-test: building image")
    items = collect_items(user_dir, None, None)
    blob, built = build_image(items)
    write_image(out_path, blob)

    print(f"  wrote {out_path} ({len(blob)} bytes)")
    print("  first 64 bytes:", blob[:64].hex(" "))
    print("  parsed entry table:")

    with open(out_path, "rb") as fh:
        reread = fh.read()
    if reread != blob:
        print("FAIL: file on disk differs from in-memory image", file=sys.stderr)
        return 1

    header, parsed = parse_image(reread)
    print_table(parsed, reread)

    failures: list[str] = []

    if header["count"] != len(built):
        failures.append(f"count mismatch: {header['count']} != {len(built)}")
    if header["magic"] != MAGIC:
        failures.append("magic mismatch")
    if len(built) != len(parsed):
        failures.append("entry table length mismatch")

    by_name = {e.name: e for e in built}
    if [e.name for e in built] != [e.name for e in parsed]:
        failures.append("entry ordering not stable across parse")
    for pe in parsed:
        be = by_name.get(pe.name)
        if be is None:
            failures.append(f"unexpected parsed entry {pe.name}")
            continue
        if (pe.offset, pe.size, pe.mode) != (be.offset, be.size, be.mode):
            failures.append(f"metadata mismatch for {pe.name}")
            continue

    # Rebuild from the same inputs and compare byte-for-byte.
    again, _ = build_image(items)
    if again != blob:
        failures.append("rebuild is not deterministic")

    for item in items:
        pe = next((e for e in parsed if e.name == item.name), None)
        if pe is None:
            failures.append(f"missing entry {item.name}")
            continue
        if item.mode == MODE_DIR:
            if pe.mode != MODE_DIR or pe.size != 0:
                failures.append(f"directory entry wrong for {item.name}")
            continue
        payload = reread[pe.offset : pe.offset + pe.size]
        if payload != item.data:
            failures.append(f"payload mismatch for {item.name}")
        if hashlib.sha256(payload).digest() != hashlib.sha256(item.data).digest():
            failures.append(f"sha256 mismatch for {item.name}")

    # Negative tests: the parser must reject corrupt images.
    bad = bytearray(blob)
    bad[0] ^= 0xFF
    try:
        parse_image(bytes(bad))
        failures.append("parser accepted a corrupted magic")
    except ValueError:
        pass

    # Truncating real file data must be detected.
    for pe in parsed:
        if pe.mode == MODE_FILE and pe.size > 0:
            try:
                parse_image(blob[: pe.offset + pe.size - 1])
                failures.append(f"parser accepted truncated data for {pe.name}")
            except ValueError:
                pass
            break

    # A name that is not NUL-terminated must be rejected.
    bad = bytearray(blob)
    name_off = HEADER.size
    bad[name_off : name_off + 64] = b"/" * 64
    try:
        parse_image(bytes(bad))
        failures.append("parser accepted a non-terminated name")
    except ValueError:
        pass

    # Misaligned file offsets must be rejected.
    bad = bytearray(blob)
    for index in range(header["count"]):
        base = HEADER.size + ENTRY.size * index
        name = blob[base : base + 64].split(b"\x00")[0]
        off_at = base + 64
        off, size, mode = struct.unpack_from("<QQI", bad, off_at)
        if mode == MODE_FILE:
            struct.pack_into("<Q", bad, off_at, off + 1)
            try:
                parse_image(bytes(bad))
                failures.append("parser accepted a misaligned file offset")
            except ValueError:
                pass
            break

    try:
        build_image([Item("/bin/x", b"a"), Item("/bin/x", b"b")])
        failures.append("builder accepted duplicate names")
    except ValueError:
        pass
    try:
        build_image([Item("/bin/" + "a" * 64, b"a")])
        failures.append("builder accepted an over-long name")
    except ValueError:
        pass
    try:
        build_image([Item("bin/x", b"a")])
        failures.append("builder accepted a relative path")
    except ValueError:
        pass
    try:
        build_image([Item("/bin/e%d" % i, b"x") for i in range(MAX_ENTRIES + 1)])
        failures.append("builder accepted too many entries")
    except ValueError:
        pass

    if failures:
        print("SELF-TEST FAIL", file=sys.stderr)
        for f in failures:
            print(f"  - {f}", file=sys.stderr)
        return 1

    total = sum(e.size for e in parsed if e.mode == MODE_FILE)
    print(
        f"  {len(parsed)} entries ({sum(1 for e in parsed if e.mode == MODE_FILE)} files, "
        f"{sum(1 for e in parsed if e.mode == MODE_DIR)} dirs), {total} data bytes, "
        f"sha256 {hashlib.sha256(reread).hexdigest()}"
    )
    print("PASS")
    return 0


def main(argv: list[str]) -> int:
    ap = argparse.ArgumentParser(description="Build the FerrumOS initrd image")
    ap.add_argument("-o", "--output", default=os.path.join(ROOT, "build/initrd.img"))
    ap.add_argument("--user-dir", default=os.path.join(ROOT, "build/user"))
    ap.add_argument("--motd", default=None, help="override /etc/motd with a file")
    ap.add_argument("--version", dest="version_file", default=None,
                    help="override /etc/version with a file")
    ap.add_argument("--self-test", action="store_true",
                    help="build, re-parse, compare, and report PASS")
    ap.add_argument("--list", action="store_true", help="print the entry table only")
    args = ap.parse_args(argv)

    if args.self_test:
        return self_test(args.user_dir, args.output)

    items = collect_items(args.user_dir, args.motd, args.version_file)
    blob, entries = build_image(items)
    write_image(args.output, blob)

    if args.list:
        print_table(entries, blob)
    print(
        f"mkinitrd: {args.output} ({len(blob)} bytes, {len(entries)} entries, "
        f"sha256 {hashlib.sha256(blob).hexdigest()})"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
