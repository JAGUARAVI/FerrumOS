#!/usr/bin/env python3
"""Builder and validator helpers for the FerrumOS `.fpkg` test fixtures.

The wire format is deliberately tiny and fully specified in docs/PKG.md.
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


def lib_package() -> Package:
    return Package(
        name="libdemo",
        version="1.0.0",
        description="small dependency fixture",
        files=[File("lib/libdemo.txt", b"libdemo-1.0.0\n", 0o644)],
    )


if __name__ == "__main__":
    # A fast structural self-check: the reference CRC and a round-trip build.
    assert crc32c(b"123456789") == 0xE3069283, hex(crc32c(b"123456789"))
    p = valid_package()
    raw = p.build()
    assert raw.startswith(MAGIC) and raw.endswith(TRAILER)
    assert len(p.payload_offsets) == 3
    print("fpkg.py self-check OK", len(raw), "bytes")
