#!/usr/bin/env python3
"""Deterministic printable payload shared by the FerrumFS large-file tests.

The bytes are all in 0x21..=0x7e so the kernel console mirrors them to the
serial port unchanged.  The first and last markers make it possible to find
the payload in a serial transcript without trusting command echo.
"""

BEGIN = b"FERRUM-LARGE-BEGIN"
END = b"FERRUM-LARGE-END"
DEFAULT_SIZE = 8 * 1024 * 1024  # > 4,243,456 (the old direct+indirect limit)


def make_pattern(size: int = DEFAULT_SIZE) -> bytes:
    if size < len(BEGIN) + len(END) + 1:
        raise ValueError("size too small")
    # A position-dependent 64 KiB block: a stale hole (zeros) or a block
    # copied to the wrong offset is visible in the sha256 comparison.
    block = bytes(33 + ((i * 37 + (i // 256) * 11) % 94) for i in range(65536))
    body_len = size - len(BEGIN) - len(END)
    body = (block * ((body_len + len(block) - 1) // len(block)))[:body_len]
    data = BEGIN + body + END
    assert len(data) == size
    assert all(0x21 <= b <= 0x7E for b in data)
    return data


def fnv64(data: bytes) -> int:
    h = 0xCBF29CE484222325
    for b in data:
        h ^= b
        h = (h * 0x100000001B3) & 0xFFFFFFFFFFFFFFFF
    return h


if __name__ == "__main__":
    import hashlib

    d = make_pattern()
    print(len(d), hashlib.sha256(d).hexdigest(), f"{fnv64(d):016x}")
