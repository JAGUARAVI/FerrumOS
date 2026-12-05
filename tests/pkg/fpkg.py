#!/usr/bin/env python3
"""Builder and validator helpers for the FerrumOS `.fpkg` test fixtures.

The wire format is deliberately tiny and fully specified in docs/USERLAND.md.
This module is the host-side reference used by tests/pkg/pkg_test.py:

    magic       8 bytes  b"FERRPKG1"
    u32         format version = 1
    u32         flags = 0
    string      package name
    string      package version
    string      description
    u32         dependency count
    string[]    dependency names
    u32         entry count
    entry[]     path string, u32 mode, u64 size, u32 crc32c, payload bytes
    trailer     4 bytes  b"ENDP"

All integers are little-endian.  A string is a u32 length followed by that
many bytes.  The guest parser is the authority; this builder is intentionally
permissive so negative fixtures can be generated (absolute paths, `..`,
duplicates, wrong lengths and so on).
"""

from __future__ import annotations

import hashlib
import struct
from dataclasses import dataclass, field

MAGIC = b"FERRPKG1"
TRAILER = b"ENDP"
FORMAT_VERSION = 1


def _make_table() -> list[int]:
    table = []
    for i in range(256):
        c = i
        for _ in range(8):
            c = (c >> 1) ^ (0x82F63B78 if c & 1 else 0)
        table.append(c)
    return table


_CRC_TABLE = _make_table()


def crc32c(data: bytes) -> int:
    """CRC-32C (Castagnoli), matching the guest's bitwise implementation."""
    c = 0xFFFFFFFF
    for b in data:
        c = _CRC_TABLE[(c ^ b) & 0xFF] ^ (c >> 8)
    return c ^ 0xFFFFFFFF


def u32(v: int) -> bytes:
    return struct.pack("<I", v & 0xFFFFFFFF)


def u64(v: int) -> bytes:
    return struct.pack("<Q", v & 0xFFFFFFFFFFFFFFFF)


@dataclass
class File:
    path: str
    data: bytes
    mode: int = 0o644
    # Negative fixtures can claim a size that differs from len(data).
    claimed_size: int | None = None
    claimed_crc: int | None = None


@dataclass
class Package:
    name: str
    version: str
    description: str = ""
    deps: list[str] = field(default_factory=list)
    files: list[File] = field(default_factory=list)
    trailer: bool = True
    extra_tail: bytes = b""
    # Filled by build(): payload offset for every file.
    payload_offsets: list[int] = field(default_factory=list)

    def build(self) -> bytes:
        out = bytearray()
        out += MAGIC
        out += u32(FORMAT_VERSION)
        out += u32(0)
        for s in (self.name, self.version, self.description):
            b = s.encode("ascii")
            out += u32(len(b))
            out += b
        out += u32(len(self.deps))
        for d in self.deps:
            b = d.encode("ascii")
            out += u32(len(b))
            out += b
        out += u32(len(self.files))
        self.payload_offsets = []
        for f in self.files:
            p = f.path.encode("ascii")
            out += u32(len(p))
            out += p
            out += u32(f.mode)
            size = len(f.data) if f.claimed_size is None else f.claimed_size
            out += u64(size)
            out += u32(crc32c(f.data) if f.claimed_crc is None else f.claimed_crc)
            self.payload_offsets.append(len(out))
            out += f.data
        if self.trailer:
            out += TRAILER
        out += self.extra_tail
        return bytes(out)


def valid_package() -> Package:
    return Package(
        name="demo",
        version="1.0.0",
        description="FerrumOS package manager test package",
        deps=["libdemo"],
        files=[
            File("bin/demo", b"#!/bin/fake\npkg-demo-v1\n", 0o755),
            File("etc/demo.conf", b"mode=600\nowner=ferrum\n", 0o600),
            File("share/demo/readme.txt", b"fpkg-readme-exact\nsecond-line\n", 0o644),
        ],
    )


def valid_package_v11() -> Package:
    """1.1.0 drops readme.txt and adds feature.txt under the same dirs.

    The changed payloads make a successful upgrade observable byte-for-byte;
    the dropped file proves the old version's obsolete path is removed.
    """
    return Package(
        name="demo",
        version="1.1.0",
        description="FerrumOS package manager test package 1.1",
        deps=["libdemo"],
        files=[
            File("bin/demo", b"#!/bin/fake\npkg-demo-v11\n", 0o755),
            File("etc/demo.conf", b"mode=600\nrelease=1.1.0\n", 0o600),
            File("share/demo/feature.txt", b"upgrade-adds-file\n", 0o644),
        ],
    )


def valid_package_v12() -> Package:
    return Package(
        name="demo",
        version="1.2.0",
        description="FerrumOS package manager test package 1.2",
        deps=["libdemo"],
        files=[
            File("bin/demo", b"#!/bin/fake\npkg-demo-v12\n", 0o755),
            File("etc/demo.conf", b"mode=600\nrelease=1.2.0\n", 0o600),
            File("share/demo/feature.txt", b"upgrade-adds-file-12\n", 0o644),
            File("share/demo/extra.txt", b"v12-extra\n", 0o640),
        ],
    )


def valid_package_v09() -> Package:
    return Package(
        name="demo",
        version="0.9.0",
        description="FerrumOS package manager downgrade fixture",
        deps=["libdemo"],
        files=[
            File("bin/demo", b"#!/bin/fake\npkg-demo-v09\n", 0o755),
            File("etc/demo.conf", b"mode=600\nrelease=0.9.0\n", 0o600),
            File("share/demo/readme.txt", b"downgrade-readme\n", 0o644),
        ],
    )


def reinstall_package() -> Package:
    """Same name/version as valid_package with different bytes.

    A real --reinstall must copy the candidate payload over the installed
    tree, so these bytes must replace the originals.
    """
    return Package(
        name="demo",
        version="1.0.0",
        description="FerrumOS package manager test package (reinstall)",
        deps=["libdemo"],
        files=[
            File("bin/demo", b"#!/bin/fake\npkg-demo-reinstalled\n", 0o755),
            File("etc/demo.conf", b"mode=600\nreinstalled=yes\n", 0o600),
            File("share/demo/readme.txt", b"reinstalled-readme\n", 0o644),
        ],
    )


def lib_package() -> Package:
    return Package(
        name="libdemo",
        version="1.0.0",
        description="small dependency fixture",
        files=[File("lib/libdemo.txt", b"libdemo-1.0.0\n", 0o644)],
    )


def lib_package_v2() -> Package:
    return Package(
        name="libdemo",
        version="2.0.0",
        description="small dependency fixture, major upgrade",
        files=[File("lib/libdemo.txt", b"libdemo-2.0.0\n", 0o644)],
    )


def parse_package(raw: bytes) -> dict:
    """Strict reference parser for the guest's v1 reader.

    `build()` is deliberately permissive so negative fixtures can be made;
    this parser is the positive-path checker used by host tests.  It rejects
    the same conditions as `user/programs/pkg.rs`: bad magic/version/flags,
    over-limit fields, unsafe/duplicate paths, bad modes, bad sizes/CRC,
    missing trailer and trailing bytes.
    """
    if len(raw) < 32 or len(raw) > 40 * 1024 * 1024:
        raise ValueError("package size out of bounds")
    off = 0

    def take(n: int) -> bytes:
        nonlocal off
        if n < 0 or off + n > len(raw):
            raise ValueError("truncated package")
        data = raw[off:off + n]
        off += n
        return data

    def u32read() -> int:
        return struct.unpack("<I", take(4))[0]

    def u64read() -> int:
        return struct.unpack("<Q", take(8))[0]

    def string(max_len: int) -> str:
        n = u32read()
        if n > max_len:
            raise ValueError("field exceeds format limit")
        try:
            return take(n).decode("ascii")
        except UnicodeDecodeError as exc:
            raise ValueError("field is not ASCII") from exc

    if take(8) != MAGIC:
        raise ValueError("bad package magic")
    if u32read() != FORMAT_VERSION:
        raise ValueError("unsupported package format version")
    if u32read() != 0:
        raise ValueError("unsupported package flags")
    name = string(48)
    if not valid_name(name):
        raise ValueError("invalid package name")
    version = string(32)
    if not valid_version(version):
        raise ValueError("invalid package version")
    description = string(256)
    if any(ord(c) < 0x20 or ord(c) > 0x7E for c in description):
        raise ValueError("invalid package description")
    dep_count = u32read()
    if dep_count > 16:
        raise ValueError("too many dependencies")
    deps = [string(48) for _ in range(dep_count)]
    if any(not valid_name(d) for d in deps):
        raise ValueError("invalid dependency name")
    entry_count = u32read()
    # Alpha.2 toolchain bounds (docs/PACKAGING.md section 2): the v1 grammar
    # is unchanged, the v1 resource caps are 512 entries / 256 MiB per entry /
    # 2 GiB payload.  FERRPKG2 (a separate magic) is parsed by tools/mkpkg.py.
    if entry_count > 512:
        raise ValueError("too many entries")
    files = []
    total = 0
    seen = set()
    for _ in range(entry_count):
        path = string(200)
        comps = path.split("/")
        if (not path or path.startswith("/") or path.endswith("/")
                or any(c in ("", ".", "..") or len(c) > 63 for c in comps)):
            raise ValueError("unsafe or invalid entry path")
        if any(c not in "abcdefghijklmnopqrstuvwxyz"
               "ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789._+-/"
               for c in path):
            raise ValueError("unsafe or invalid entry path")
        if path == "var/lib/pkg" or path.startswith("var/lib/pkg/"):
            raise ValueError("entry path is inside the package database")
        if path in seen:
            raise ValueError("duplicate entry path")
        seen.add(path)
        mode = u32read()
        if mode > 0o777:
            raise ValueError("mode has non-permission bits")
        size = u64read()
        if size > 256 * 1024 * 1024:
            raise ValueError("entry size exceeds limit")
        total += size
        if total > 2 * 1024 * 1024 * 1024:
            raise ValueError("total package payload exceeds limit")
        crc = u32read()
        data = take(size)
        if crc32c(data) != crc:
            raise ValueError("payload CRC32C mismatch")
        files.append({
            "path": path,
            "mode": mode,
            "size": size,
            "crc32c": crc,
            "sha256": hashlib.sha256(data).hexdigest(),
        })
    if take(4) != TRAILER:
        raise ValueError("missing package trailer")
    if off != len(raw):
        raise ValueError("trailing bytes after package trailer")
    return {
        "name": name,
        "version": version,
        "description": description,
        "deps": deps,
        "files": files,
        "installed_size": total,
        "size": len(raw),
        "sha256": hashlib.sha256(raw).hexdigest(),
    }


def valid_name(text: str) -> bool:
    if not text or len(text) > 48:
        return False
    if not (("a" <= text[0] <= "z") or ("0" <= text[0] <= "9")):
        return False
    return all(("a" <= c <= "z") or ("0" <= c <= "9") or c in "._+-"
               for c in text)


def valid_version(text: str) -> bool:
    if not text or len(text) > 32:
        return False
    return all(
        ("a" <= c <= "z") or ("A" <= c <= "Z") or ("0" <= c <= "9")
        or c in "._+-" for c in text
    )


def version_cmp(a: str, b: str) -> int:
    """Reference implementation of the docs/USERLAND.md version order.

    Returns -1/0/1.  It mirrors the guest's `version_cmp`: split into maximal
    digit/non-digit runs, compare aligned numeric runs numerically, aligned
    non-numeric runs bytewise, numeric > non-numeric when aligned, and an
    exhausted version sorts first.
    """
    ab, bb = a.encode("ascii"), b.encode("ascii")
    ia = ib = 0
    while ia < len(ab) or ib < len(bb):
        if ia >= len(ab):
            return -1
        if ib >= len(bb):
            return 1
        na = ab[ia : ia + 1].isdigit()
        nb = bb[ib : ib + 1].isdigit()
        sa, sb = ia, ib
        while ia < len(ab) and ab[ia : ia + 1].isdigit() == na:
            ia += 1
        while ib < len(bb) and bb[ib : ib + 1].isdigit() == nb:
            ib += 1
        ra, rb = ab[sa:ia], bb[sb:ib]
        if na and nb:
            va, vb = int(ra), int(rb)
            if va != vb:
                return -1 if va < vb else 1
        elif not na and not nb:
            if ra != rb:
                return -1 if ra < rb else 1
        elif na:
            return 1
        else:
            return -1
    return 0


if __name__ == "__main__":
    # A fast structural self-check: the reference CRC and a round-trip build.
    assert crc32c(b"123456789") == 0xE3069283, hex(crc32c(b"123456789"))
    p = valid_package()
    raw = p.build()
    assert raw.startswith(MAGIC) and raw.endswith(TRAILER)
    assert len(p.payload_offsets) == 3
    # The version order the guest uses for --upgrade/--downgrade.
    for hi, lo in (
        ("1.1.0", "1.0.0"),
        ("1.0.10", "1.0.9"),
        ("2.0.0", "1.99.99"),
        ("1.0.0a", "1.0.0"),
        ("1.0.0", "1.0"),
        ("1.0.0", "0.9.0"),
    ):
        assert version_cmp(hi, lo) == 1, (hi, lo)
        assert version_cmp(lo, hi) == -1, (lo, hi)
    assert version_cmp("1.0.0", "1.0.0") == 0
    assert version_cmp("1.01", "1.1") == 0
    print("fpkg.py self-check OK", len(raw), "bytes")
