#!/usr/bin/env python3
"""Pack FerrumOS user programs into an initrd image.

The archive itself is format v1 (docs/ARCHITECTURE.md); by default it is
wrapped in the v2 compressed container so the embedded copy costs the kernel
far less .rodata.  Little-endian throughout.

Archive v1::

    struct Header {
        u64 magic;    // 0x54494E4952524546 "FERRINIT"
        u32 version;  // 1
        u32 count;    // <= 192
        u64 reserved; // 0
    };
    struct Entry {    // 88 bytes, immediately after Header
        char name[64]; // NUL-padded absolute path
        u64 offset;    // absolute from archive start
        u64 size;
        u32 mode;      // 0 = file, 1 = directory
        u32 reserved;
    };

Container v2 (this file's default output)::

    struct Container {
        u64 magic;      // 0x32445254494E4946 "FINITRD2"
        u32 version;    // 2
        u32 flags;      // 0 = LZ4 block (raw_size, enc_size, crc32c)
        u64 raw_size;   // decompressed archive bytes
        u64 enc_size;   // compressed payload bytes (exactly the file tail)
        u32 crc32c;     // CRC-32C of the decompressed archive
        u32 reserved;   // 0
    };
    u8 payload[enc_size];   // LZ4 block

Data starts after the entry table, aligned to 8.  Names are ASCII, <= 63
bytes; at most 192 entries.  Output is deterministic: entries are sorted
bytewise by name, the LZ4 matcher is deterministic, and no timestamps or
randomness enter the image.

Usage:
    tools/mkinitrd.py [-o build/initrd.img] [--user-dir build/user]
                      [--motd FILE] [--version FILE] [--no-compress]
    tools/mkinitrd.py --self-test
"""

from __future__ import annotations

import argparse
import hashlib
import os
import stat
import struct
import sys
import tempfile
from collections import deque
from dataclasses import dataclass

MAGIC = 0x54494E4952524546  # "FERRINIT" little-endian
VERSION = 1
MAX_ENTRIES = 192
NAME_MAX = 63  # 64 bytes incl. NUL
ALIGN = 8

HEADER = struct.Struct("<QIIQ")  # 24 bytes
ENTRY = struct.Struct("<64sQQII")  # 88 bytes
assert HEADER.size == 24
assert ENTRY.size == 88

# ---- v2 compressed container --------------------------------------------
COMP_MAGIC = 0x32445254494E4946  # "FINITRD2" little-endian
COMP_VERSION = 2
COMP_FLAG_LZ4 = 0
CONTAINER = struct.Struct("<QIIQQII")  # 40 bytes
assert CONTAINER.size == 40
MAX_RAW = 16 * 1024 * 1024  # matches kernel/src/initrd.rs (alloc_contig cap)
# User images are validated by user/validate.sh.  The browser links rustls,
# its pure-Rust crypto provider and the vendored Boa engine, so its explicit
# cap is 6 MiB; other programs keep the historical 1 MiB limit in
# user/validate.sh.
MAX_USER_ELF = 6 * 1024 * 1024
MAX_MOTD = 1024 * 1024
USER_BASE = 0x10000400000
USER_LIMIT = USER_BASE + 64 * 1024 * 1024
# LZ4 worst case is n + n/255 + 16; leave a little slack for the token.
MAX_ENCODED = MAX_RAW + MAX_RAW // 255 + 64

LZ4_MIN_MATCH = 4
LZ4_MAX_OFFSET = 65535
LZ4_HASH_DEPTH = 64  # candidates examined per position
LZ4_CHAIN_MAX = 64   # per-hash history length
LZ4_GOOD_MATCH = 96  # stop searching once this long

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
DEFAULT_VERSION = "FerrumOS 0.1.3 (initrd v1)\n"
DEFAULT_RESOLV = "nameserver 10.0.2.3\n"
DEFAULT_HOSTS = "127.0.0.1 localhost\n10.0.2.15 ferrum\n"
DEFAULT_NSSWITCH = "passwd: files\ngroup: files\nhosts: files dns\n"
DEFAULT_PASSWD = (
    "root:x:0:0:root:/root:/bin/sh\n"
    "ferrum:x:1000:1000:FerrumOS user:/home/ferrum:/bin/sh\n"
)
DEFAULT_GROUP = "root:x:0:\nferrum:x:1000:\n"
DEFAULT_OS_RELEASE = (
    'NAME="FerrumOS"\n'
    'ID=ferrumos\n'
    'VERSION_ID="0.1.3"\n'
    'PRETTY_NAME="FerrumOS 0.1.3 (x86_64)"\n'
)
DEFAULT_SHELLS = "/bin/sh\n"
DEFAULT_HOSTNAME = "ferrum\n"
DEFAULT_PROFILE = (
    "PATH=/bin:/disk/bin\n"
    "export PATH\n"
    "HOME=${HOME:-/root}\n"
    "export HOME\n"
    "# Interactive POSIX shells (dash/BusyBox ash) expand \\u \\h \\w \\$ in\n"
    "# PS1.  Keep an exported PS1 override; replace only the generic default.\n"
    "case $- in *i*)\n"
    "  if [ -z \"${PS1:-}\" ] || [ \"$PS1\" = '$ ' ] || [ \"$PS1\" = '# ' ]; then\n"
    "    PS1='\\u@\\h:\\w\\$ '\n"
    "  fi\n"
    "  ;;\n"
    "esac\n"
    "export PS1\n"
)

# login/su/passwd are auth userland.  su and passwd must run from the
# writable FFS2 seed where mkffs2 can set 04755 root:root; the initrd has no
# mode bits and would shadow them on PATH with a non-setuid copy.  login is
# safe in the initrd (it only drops from a root console).
INITRD_EXCLUDE = {"su.elf", "passwd.elf"}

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
    # `.` and `..` components are not valid VFS names here; a packed
    # `/bin/..` makes vfs::init fail at boot.
    for part in name.split("/"):
        if part in (".", ".."):
            raise ValueError(f"entry name has a dot component: {name!r}")


def build_image(items: list[Item]) -> tuple[bytes, list[EntryInfo]]:
    """Serialise items into (archive bytes, entry table)."""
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
    """Strictly parse and validate an archive image (v1, no container)."""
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


# ---- CRC-32C -------------------------------------------------------------
def _crc32c_table() -> tuple[int, ...]:
    table = []
    for byte in range(256):
        crc = byte
        for _ in range(8):
            if crc & 1:
                crc = (crc >> 1) ^ 0x82F63B78
            else:
                crc >>= 1
        table.append(crc)
    return tuple(table)


CRC32C_TABLE = _crc32c_table()


def crc32c(data: bytes | bytearray | memoryview) -> int:
    crc = 0xFFFFFFFF
    for byte in data:
        crc = CRC32C_TABLE[(crc ^ byte) & 0xFF] ^ (crc >> 8)
    return crc ^ 0xFFFFFFFF


# ---- LZ4 block compressor / decompressor --------------------------------
def lz4_compress(src: bytes, depth: int = LZ4_HASH_DEPTH) -> bytes:
    """Deterministic greedy LZ4 block encoder (4-byte minimum match).

    The history is a hash map from the next four bytes to recent positions.
    Candidates are searched newest-first and limited to the 64 KiB LZ4 offset
    window.  This is not the fastest possible encoder, but it is compact,
    deterministic, and plenty fast for a ~1.4 MiB initrd.
    """
    n = len(src)
    out = bytearray()
    chains: dict[bytes, deque[int]] = {}
    anchor = 0
    i = 0

    while i + LZ4_MIN_MATCH <= n:
        key = src[i : i + LZ4_MIN_MATCH]
        chain = chains.get(key)
        best_len = 0
        best_off = 0
        if chain is not None:
            for cand in reversed(chain):
                off = i - cand
                if off > LZ4_MAX_OFFSET:
                    break  # older entries are even farther away
                limit = n - i
                length = LZ4_MIN_MATCH
                while length < limit and src[cand + length] == src[i + length]:
                    length += 1
                if length > best_len:
                    best_len = length
                    best_off = off
                    if length >= LZ4_GOOD_MATCH:
                        break

        if best_len >= LZ4_MIN_MATCH:
            literals = src[anchor:i]
            lit_len = len(literals)
            match_len = best_len - LZ4_MIN_MATCH
            token = (min(lit_len, 15) << 4) | min(match_len, 15)
            out.append(token)
            if lit_len >= 15:
                extra = lit_len - 15
                while extra >= 255:
                    out.append(255)
                    extra -= 255
                out.append(extra)
            out += literals
            out += struct.pack("<H", best_off)
            if match_len >= 15:
                extra = match_len - 15
                while extra >= 255:
                    out.append(255)
                    extra -= 255
                out.append(extra)

            end = i + best_len
            stop = min(end, n - (LZ4_MIN_MATCH - 1))
            for pos in range(i, stop):
                k = src[pos : pos + LZ4_MIN_MATCH]
                slot = chains.get(k)
                if slot is None:
                    chains[k] = deque([pos], maxlen=LZ4_CHAIN_MAX)
                else:
                    slot.append(pos)
            i = end
            anchor = i
        else:
            slot = chains.get(key)
            if slot is None:
                chains[key] = deque([i], maxlen=LZ4_CHAIN_MAX)
            else:
                slot.append(i)
            i += 1

    literals = src[anchor:]
    lit_len = len(literals)
    out.append(min(lit_len, 15) << 4)
    if lit_len >= 15:
        extra = lit_len - 15
        while extra >= 255:
            out.append(255)
            extra -= 255
        out.append(extra)
    out += literals
    return bytes(out)


def _read_len(src: bytes, ip: int, base: int, limit: int) -> tuple[int, int]:
    """Read an LZ4 255-continued length extension."""
    length = base
    while True:
        if ip >= len(src):
            raise ValueError("lz4: truncated length extension")
        byte = src[ip]
        ip += 1
        length += byte
        if length > limit:
            raise ValueError("lz4: length exceeds output size")
        if byte != 255:
            return length, ip


def lz4_decompress(src: bytes, raw_size: int) -> bytes:
    """Decode an LZ4 block, bounded by raw_size.  Raises ValueError only."""
    if raw_size < 0 or raw_size > MAX_RAW:
        raise ValueError(f"lz4: raw size out of range: {raw_size}")
    dst = bytearray()
    ip = 0
    while True:
        if ip >= len(src):
            raise ValueError("lz4: truncated token")
        token = src[ip]
        ip += 1

        lit_len = token >> 4
        if lit_len == 15:
            lit_len, ip = _read_len(src, ip, lit_len, raw_size)
        if ip + lit_len > len(src):
            raise ValueError("lz4: literal runs past compressed input")
        if len(dst) + lit_len > raw_size:
            raise ValueError("lz4: literals exceed output size")
        dst += src[ip : ip + lit_len]
        ip += lit_len

        if ip == len(src):
            break  # a block always ends after its final literal sequence

        if ip + 2 > len(src):
            raise ValueError("lz4: truncated offset")
        off = src[ip] | (src[ip + 1] << 8)
        ip += 2
        if off == 0:
            raise ValueError("lz4: zero match offset")
        if off > len(dst):
            raise ValueError("lz4: match offset before output start")

        match_len = token & 0x0F
        if match_len == 15:
            match_len, ip = _read_len(src, ip, match_len, raw_size)
        match_len += LZ4_MIN_MATCH
        if len(dst) + match_len > raw_size:
            raise ValueError("lz4: match exceeds output size")
        start = len(dst) - off
        if match_len <= off:
            dst += dst[start : start + match_len]
        else:
            pattern = bytes(dst[start:])
            repeat, tail = divmod(match_len, off)
            dst += pattern * repeat + pattern[:tail]

    if len(dst) != raw_size:
        raise ValueError(f"lz4: output size {len(dst)} != expected {raw_size}")
    return bytes(dst)


# ---- container -----------------------------------------------------------
def compress_image(raw: bytes) -> bytes:
    """Wrap a v1 archive in the v2 LZ4 container."""
    if len(raw) > MAX_RAW:
        raise ValueError(f"archive too large to embed: {len(raw)} > {MAX_RAW}")
    payload = lz4_compress(raw)
    if len(payload) > MAX_ENCODED:
        raise ValueError(f"compressed payload too large: {len(payload)}")
    header = CONTAINER.pack(
        COMP_MAGIC,
        COMP_VERSION,
        COMP_FLAG_LZ4,
        len(raw),
        len(payload),
        crc32c(raw),
        0,
    )
    return header + payload


def parse_container(blob: bytes) -> dict:
    """Validate the v2 header and return its fields; payload is blob[40:]."""
    if len(blob) < CONTAINER.size:
        raise ValueError("container shorter than header")
    magic, version, flags, raw_size, enc_size, crc, reserved = CONTAINER.unpack_from(
        blob, 0
    )
    if magic != COMP_MAGIC:
        raise ValueError(f"bad container magic: 0x{magic:016x}")
    if version != COMP_VERSION:
        raise ValueError(f"unsupported container version: {version}")
    if flags != COMP_FLAG_LZ4:
        raise ValueError(f"unsupported container flags: {flags}")
    if reserved != 0:
        raise ValueError("container reserved field is not zero")
    if raw_size == 0 or raw_size > MAX_RAW:
        raise ValueError(f"container raw size out of range: {raw_size}")
    if enc_size > MAX_ENCODED:
        raise ValueError(f"container encoded size out of range: {enc_size}")
    tail = len(blob) - CONTAINER.size
    if enc_size != tail:
        raise ValueError(
            f"container encoded size {enc_size} != payload length {tail}"
        )
    return {
        "magic": magic,
        "version": version,
        "flags": flags,
        "raw_size": raw_size,
        "enc_size": enc_size,
        "crc32c": crc,
        "reserved": reserved,
    }


def decompress_image(blob: bytes) -> bytes:
    """Validate a v2 container, decompress it, and verify CRC-32C."""
    header = parse_container(blob)
    raw = lz4_decompress(blob[CONTAINER.size :], header["raw_size"])
    if crc32c(raw) != header["crc32c"]:
        raise ValueError("container crc32c mismatch")
    return raw


def is_compressed(blob: bytes) -> bool:
    return len(blob) >= 8 and struct.unpack_from("<Q", blob, 0)[0] == COMP_MAGIC


# ---- filesystem helpers --------------------------------------------------
def read_file(path: str, max_size: int = MAX_MOTD) -> bytes:
    """Read a regular file without following a final symlink."""
    flags = os.O_RDONLY
    if hasattr(os, "O_NOFOLLOW"):
        flags |= os.O_NOFOLLOW
    try:
        fd = os.open(path, flags)
    except OSError as exc:
        raise SystemExit(f"error: cannot open {path}: {exc}") from exc
    try:
        st = os.fstat(fd)
        if not stat.S_ISREG(st.st_mode):
            raise SystemExit(f"error: not a regular file: {path}")
        if st.st_size > max_size:
            raise SystemExit(
                f"error: {path} is {st.st_size} bytes (limit {max_size})"
            )
        chunks = []
        remaining = max_size + 1
        while remaining > 0:
            chunk = os.read(fd, min(65536, remaining))
            if not chunk:
                break
            chunks.append(chunk)
            remaining -= len(chunk)
        data = b"".join(chunks)
    finally:
        os.close(fd)
    if len(data) > max_size:
        raise SystemExit(f"error: {path} exceeds {max_size} bytes")
    return data


def validate_user_elf(name: str, data: bytes) -> None:
    """Reject an ELF that user/validate.sh (or a stale build) did not bless."""
    if len(data) < 64 or data[:4] != b"\x7fELF":
        raise SystemExit(f"error: {name}: not an ELF")
    if data[4] != 2 or data[5] != 1 or data[6] != 1:
        raise SystemExit(f"error: {name}: not ELF64 little-endian")
    e_type, e_machine, e_version = struct.unpack_from("<HHI", data, 16)
    e_entry, e_phoff, _e_shoff = struct.unpack_from("<QQQ", data, 24)
    _e_flags = struct.unpack_from("<I", data, 48)[0]
    e_phentsize, e_phnum = struct.unpack_from("<HH", data, 54)
    if e_type != 2 or e_machine != 62 or e_version != 1:
        raise SystemExit(f"error: {name}: not a static ET_EXEC x86-64 image")
    if e_entry != USER_BASE:
        raise SystemExit(f"error: {name}: entry {e_entry:#x} != {USER_BASE:#x}")
    if e_phentsize < 56 or e_phnum == 0 or e_phnum > 8:
        raise SystemExit(f"error: {name}: bad program-header count")
    if e_phoff > len(data) or e_phnum * e_phentsize > len(data) - e_phoff:
        raise SystemExit(f"error: {name}: program headers out of bounds")
    loads = []
    for i in range(e_phnum):
        off = e_phoff + i * e_phentsize
        p_type, p_flags, p_offset, p_vaddr, _pa, p_filesz, p_memsz, p_align = (
            struct.unpack_from("<IIQQQQQQ", data, off)
        )
        if p_type == 3:  # PT_INTERP
            raise SystemExit(f"error: {name}: dynamic interpreter is not supported")
        if p_type == 2:  # PT_DYNAMIC
            raise SystemExit(f"error: {name}: dynamic segment is not supported")
        if p_type != 1:
            continue
        if p_memsz < p_filesz:
            raise SystemExit(f"error: {name}: p_memsz < p_filesz")
        if p_offset > len(data) or p_filesz > len(data) - p_offset:
            raise SystemExit(f"error: {name}: LOAD file range out of bounds")
        if p_vaddr < USER_BASE or p_vaddr + p_memsz > USER_LIMIT:
            raise SystemExit(f"error: {name}: LOAD outside the user window")
        if p_align > 1 and p_vaddr % p_align != p_offset % p_align:
            raise SystemExit(f"error: {name}: LOAD alignment mismatch")
        if (p_flags & 2) and (p_flags & 1):
            raise SystemExit(f"error: {name}: W+X LOAD segment")
        loads.append((p_vaddr, p_memsz, p_flags))
    if not loads:
        raise SystemExit(f"error: {name}: no LOAD segment")
    if loads[0][0] != USER_BASE:
        raise SystemExit(f"error: {name}: first LOAD is not at the link address")
    if not any(va <= e_entry < va + sz and fl & 1 for va, sz, fl in loads):
        raise SystemExit(f"error: {name}: entry is not in an executable segment")


def collect_items(
    user_dir: str, motd_path: str | None, version_path: str | None,
    no_dbus: bool = False,
) -> list[Item]:
    items: list[Item] = [
        Item("/bin", b"", MODE_DIR),
        Item("/etc", b"", MODE_DIR),
    ]

    if motd_path is None:
        items.append(Item("/etc/motd", DEFAULT_MOTD.encode("ascii")))
    else:
        items.append(Item("/etc/motd", read_file(motd_path, MAX_MOTD)))

    if version_path is None:
        items.append(Item("/etc/version", DEFAULT_VERSION.encode("ascii")))
    else:
        items.append(Item("/etc/version", read_file(version_path, MAX_MOTD)))

    items.append(Item("/etc/resolv.conf", DEFAULT_RESOLV.encode("ascii")))
    items.append(Item("/etc/hosts", DEFAULT_HOSTS.encode("ascii")))
    items.append(Item("/etc/nsswitch.conf", DEFAULT_NSSWITCH.encode("ascii")))
    items.append(Item("/etc/passwd", DEFAULT_PASSWD.encode("ascii")))
    items.append(Item("/etc/group", DEFAULT_GROUP.encode("ascii")))
    items.append(Item("/etc/os-release", DEFAULT_OS_RELEASE.encode("ascii")))
    items.append(Item("/etc/shells", DEFAULT_SHELLS.encode("ascii")))
    items.append(Item("/etc/hostname", DEFAULT_HOSTNAME.encode("ascii")))
    items.append(Item("/etc/profile", DEFAULT_PROFILE.encode("ascii")))
    items.append(Item("/home", b"", MODE_DIR))
    items.append(Item("/home/ferrum", b"", MODE_DIR))

    # Standard D-Bus system service-activation directory.  The broker scans
    # /usr/share/dbus-1/services and starts these programs on first call.
    service_src = os.path.join(
        os.path.dirname(os.path.dirname(os.path.abspath(__file__))),
        "system", "dbus-1", "services",
    )
    if not no_dbus and os.path.isdir(service_src):
        items.extend([
            Item("/usr", b"", MODE_DIR),
            Item("/usr/share", b"", MODE_DIR),
            Item("/usr/share/dbus-1", b"", MODE_DIR),
            Item("/usr/share/dbus-1/services", b"", MODE_DIR),
        ])
        for filename in sorted(os.listdir(service_src), key=lambda n: n.encode("ascii")):
            if not filename.endswith(".service"):
                continue
            path = os.path.join(service_src, filename)
            st = os.lstat(path)
            if stat.S_ISLNK(st.st_mode) or not stat.S_ISREG(st.st_mode):
                raise SystemExit(f"error: bad service file: {path}")
            if st.st_size > 8192:
                raise SystemExit(f"error: service file too large: {path}")
            items.append(Item(
                f"/usr/share/dbus-1/services/{filename}",
                read_file(path, 8192),
            ))
        config_src = os.path.join(
            os.path.dirname(os.path.dirname(os.path.abspath(__file__))),
            "system", "dbus-1", "system.conf",
        )
        if os.path.isfile(config_src):
            st = os.lstat(config_src)
            if stat.S_ISLNK(st.st_mode) or not stat.S_ISREG(st.st_mode):
                raise SystemExit(f"error: bad bus config: {config_src}")
            if st.st_size > 128 * 1024:
                raise SystemExit(f"error: bus config too large: {config_src}")
            items.append(Item(
                "/usr/share/dbus-1/system.conf",
                read_file(config_src, 128 * 1024),
            ))

    if not os.path.isdir(user_dir):
        raise SystemExit(f"error: user build dir not found: {user_dir}")
    names = sorted(
        (n for n in os.listdir(user_dir)
         if n.endswith(".elf") and n not in INITRD_EXCLUDE),
        key=lambda n: n.encode("ascii"),
    )
    if not names:
        raise SystemExit(f"error: no *.elf programs in {user_dir}")
    for filename in names:
        path = os.path.join(user_dir, filename)
        st = os.lstat(path)
        if stat.S_ISLNK(st.st_mode):
            raise SystemExit(f"error: refusing to follow symlink: {path}")
        if not stat.S_ISREG(st.st_mode):
            raise SystemExit(f"error: not a regular file: {path}")
        if st.st_size > MAX_USER_ELF:
            raise SystemExit(
                f"error: {path} is {st.st_size} bytes (limit {MAX_USER_ELF})"
            )
        stem = filename[: -len(".elf")]
        if not stem or "/" in stem or stem in (".", ".."):
            raise SystemExit(f"error: bad program file name: {filename}")
        data = read_file(path, MAX_USER_ELF)
        validate_user_elf(filename, data)
        items.append(Item(f"/bin/{stem}", data))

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
    # An unchanged image must keep its *old* mtime.  build/kernel.bin embeds
    # the initrd and depends on it, so touching an identical file would force
    # a full kernel relink on every make.  Compare first and leave it alone.
    try:
        with open(path, "rb") as fh:
            if fh.read() == blob:
                return
    except OSError:
        pass
    parent = os.path.dirname(os.path.abspath(path))
    if parent:
        os.makedirs(parent, exist_ok=True)
    # mkstemp creates the file with O_EXCL in the target directory; replacing
    # a fixed `path + ".tmp"` closes the symlink/clobber race.
    fd, tmp = tempfile.mkstemp(prefix=os.path.basename(path) + ".", dir=parent or ".")
    try:
        with os.fdopen(fd, "wb") as fh:
            fh.write(blob)
            fh.flush()
            os.fsync(fh.fileno())
        os.replace(tmp, path)
    except BaseException:
        try:
            os.unlink(tmp)
        except OSError:
            pass
        raise


def self_test(user_dir: str, out_path: str) -> int:
    print("mkinitrd self-test: building archive")
    items = collect_items(user_dir, None, None)
    blob, built = build_image(items)
    compressed = compress_image(blob)
    write_image(out_path, compressed)

    print(f"  archive {len(blob)} bytes -> {out_path} ({len(compressed)} bytes)")
    print("  first 64 bytes:", compressed[:64].hex(" "))

    with open(out_path, "rb") as fh:
        reread = fh.read()
    if reread != compressed:
        print("FAIL: file on disk differs from in-memory image", file=sys.stderr)
        return 1

    raw = decompress_image(reread)
    if raw != blob:
        print("FAIL: decompressed image differs from source", file=sys.stderr)
        return 1

    print("  parsed entry table:")
    header, parsed = parse_image(raw)
    print_table(parsed, raw)

    failures: list[str] = []

    if header["count"] != len(built):
        failures.append(f"count mismatch: {header['count']} != {len(built)}")
    if header["magic"] != MAGIC:
        failures.append("magic mismatch")
    if len(built) != len(parsed):
        failures.append("entry table length mismatch")
    if crc32c(raw) == 0:
        failures.append("crc32c unexpectedly zero")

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
    if compress_image(again) != compressed:
        failures.append("compression is not deterministic")

    for item in items:
        pe = next((e for e in parsed if e.name == item.name), None)
        if pe is None:
            failures.append(f"missing entry {item.name}")
            continue
        if item.mode == MODE_DIR:
            if pe.mode != MODE_DIR or pe.size != 0:
                failures.append(f"directory entry wrong for {item.name}")
            continue
        payload = raw[pe.offset : pe.offset + pe.size]
        if payload != item.data:
            failures.append(f"payload mismatch for {item.name}")
        if hashlib.sha256(payload).digest() != hashlib.sha256(item.data).digest():
            failures.append(f"sha256 mismatch for {item.name}")

    # LZ4 unit cases: literal-only, runs, overlaps, length extensions.
    patterns = [
        b"",
        b"a",
        b"abc",
        b"abcd" * 100,
        bytes(4096),
        bytes(range(256)) * 33,
        (b"the quick brown fox jumps over the lazy dog\n" * 97),
    ]
    for pattern in patterns:
        packed = lz4_compress(pattern)
        if lz4_decompress(packed, len(pattern)) != pattern:
            failures.append(f"lz4 round-trip failed for {len(pattern)} bytes")

    # Negative tests: the archive parser must reject corrupt images.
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

    # Negative tests: the container must reject corrupt input.
    def expect_reject(name: str, value: bytes) -> None:
        try:
            decompress_image(value)
        except ValueError:
            return
        failures.append(f"decompress accepted {name}")

    expect_reject("truncated header", compressed[: CONTAINER.size - 1])
    expect_reject("truncated payload", compressed[:-1])
    bad = bytearray(compressed)
    bad[0] ^= 0xFF
    expect_reject("bad magic", bytes(bad))
    bad = bytearray(compressed)
    struct.pack_into("<I", bad, 8, 99)
    expect_reject("bad version", bytes(bad))
    bad = bytearray(compressed)
    struct.pack_into("<I", bad, 12, 7)
    expect_reject("bad flags", bytes(bad))
    bad = bytearray(compressed)
    struct.pack_into("<I", bad, 36, 1)
    expect_reject("bad reserved", bytes(bad))
    bad = bytearray(compressed)
    struct.pack_into("<Q", bad, 16, MAX_RAW + 1)
    expect_reject("oversized raw size", bytes(bad))
    bad = bytearray(compressed)
    struct.pack_into("<Q", bad, 16, len(blob) + 1)
    expect_reject("raw size mismatch", bytes(bad))
    bad = bytearray(compressed)
    struct.pack_into("<Q", bad, 24, len(compressed))
    expect_reject("encoded size mismatch", bytes(bad))
    bad = bytearray(compressed)
    struct.pack_into("<I", bad, 32, crc32c(blob) ^ 1)
    expect_reject("bad crc", bytes(bad))
    bad = bytearray(compressed)
    bad[CONTAINER.size] = 0xFF  # huge literal run
    expect_reject("literal overrun", bytes(bad))

    malformed = [
        ("zero offset", bytes([0x00, 0x00, 0x00])),
        ("offset before output", bytes([0x10, 0x41, 0x00, 0x00])),
        ("match without final literal", bytes([0x10, 0x41, 0x01, 0x00, 0x00])),
        ("missing literal extension", bytes([0xF0])),
        ("truncated offset", bytes([0x00, 0x01])),
    ]
    for label, payload in malformed:
        try:
            lz4_decompress(payload, 64)
            failures.append(f"decompress accepted malformed block: {label}")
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
        f"sha256 {hashlib.sha256(raw).hexdigest()}"
    )
    print(
        f"  compressed {len(blob)} -> {len(compressed)} bytes "
        f"({len(blob) - len(compressed)} saved, "
        f"{100 * len(compressed) / len(blob):.1f}%), "
        f"crc32c 0x{crc32c(blob):08x}"
    )
    print("PASS")
    return 0


def _input_manifest(
    user_dir: str, motd_path: str | None, version_path: str | None,
    no_dbus: bool,
) -> str | None:
    """A stable digest of the input set built from path/size/mtime_ns.

    The archive embeds only file bytes, so a matching manifest means identical
    output -- unless a file changed without its size or mtime, which the build
    never does (rustc/cp rewrite both).
    """
    import hashlib as _hashlib

    h = _hashlib.sha256()
    h.update(b"ferrum-initrd-manifest-1\0")
    try:
        names = sorted(os.listdir(user_dir))
    except OSError:
        return None
    for name in names:
        if name.endswith(".build.log"):
            continue
        path = os.path.join(user_dir, name)
        try:
            st = os.stat(path)
        except OSError:
            continue
        if not os.path.isfile(path):
            continue
        h.update(name.encode("utf-8", "surrogateescape"))
        h.update(b"\0")
        h.update(str(st.st_size).encode())
        h.update(b"\0")
        h.update(str(st.st_mtime_ns).encode())
        h.update(b"\0")
    for extra in (motd_path, version_path):
        if extra is None:
            h.update(b"-\0")
            continue
        try:
            st = os.stat(extra)
        except OSError:
            h.update(b"?\0")
            continue
        h.update(f"{extra}:{st.st_size}:{st.st_mtime_ns}\0".encode())
    h.update(b"no_dbus=1" if no_dbus else b"no_dbus=0")
    return h.hexdigest() + "\n"


def main(argv: list[str]) -> int:
    ap = argparse.ArgumentParser(description="Build the FerrumOS initrd image")
    ap.add_argument("-o", "--output", default=os.path.join(ROOT, "build/initrd.img"))
    ap.add_argument("--user-dir", default=os.path.join(ROOT, "build/user"))
    ap.add_argument("--motd", default=None, help="override /etc/motd with a file")
    ap.add_argument("--version", dest="version_file", default=None,
                    help="override /etc/version with a file")
    ap.add_argument("--no-compress", action="store_true",
                    help="write the plain v1 archive (debug/fallback)")
    ap.add_argument("--self-test", action="store_true",
                    help="build, re-parse, compare, and report PASS")
    ap.add_argument("--list", action="store_true", help="print the entry table only")
    ap.add_argument("--no-dbus", action="store_true",
                    help="omit /usr/share/dbus-1/services (toolchain image: "
                         "the Node support volume mounts at /usr)")
    args = ap.parse_args(argv)

    if args.self_test:
        return self_test(args.user_dir, args.output)

    # Fast path: if every input has the same (path, size, mtime_ns) as the run
    # that produced this image, the archive would be identical.  Hashing and
    # LZ4-compressing 13 MB costs minutes under a loaded build host, so skip it
    # when the caller did not ask for a listing or an uncompressed image.
    if not args.list and not args.no_compress:
        key = _input_manifest(args.user_dir, args.motd, args.version_file,
                              args.no_dbus)
        sidecar = args.output + ".inputs"
        if key is not None and os.path.exists(args.output):
            try:
                with open(sidecar, "r", encoding="utf-8") as fh:
                    cached = fh.read()
            except OSError:
                cached = None
            if cached == key:
                # Refresh the image mtime so make sees it newer than the
                # script; the content-addressed stamp keeps the kernel from
                # relinking unless the bytes actually changed.
                try:
                    os.utime(args.output, None)
                except OSError:
                    pass
                print(f"mkinitrd: {args.output} up to date (inputs unchanged)")
                return 0
        output = None
    else:
        key = None
        sidecar = None

    items = collect_items(args.user_dir, args.motd, args.version_file,
                          no_dbus=args.no_dbus)
    blob, entries = build_image(items)
    output = blob if args.no_compress else compress_image(blob)
    write_image(args.output, output)
    if sidecar is not None and key is not None:
        try:
            with open(sidecar, "w", encoding="utf-8") as fh:
                fh.write(key)
        except OSError:
            pass

    if args.list:
        print_table(entries, blob)
    if args.no_compress:
        print(
            f"mkinitrd: {args.output} ({len(output)} bytes, uncompressed v1, "
            f"{len(entries)} entries, sha256 {hashlib.sha256(output).hexdigest()})"
        )
    else:
        print(
            f"mkinitrd: {args.output} ({len(output)} bytes, archive {len(blob)}, "
            f"saved {len(blob) - len(output)}, crc32c 0x{crc32c(blob):08x}, "
            f"{len(entries)} entries, sha256 {hashlib.sha256(output).hexdigest()})"
        )
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
