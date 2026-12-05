#!/usr/bin/env python3
"""Extract a FerrumOS .fpkg v1/v2 payload host-side (development fallback).

The guest `pkg` manager is the authority for installs; this helper exists so
a gate's `--stage` fallback can put the same bytes into a disposable image
without a multi-hour TCG transaction.  It mirrors `tools/mkpkg.py` and
`tests/desktop/sddm_test.py`, but accepts both wire magics.

usage: fpkg_extract.py PKG ROOT
       -> prints HOST<TAB>GUEST pairs for --put-list
"""

from __future__ import annotations

import os
import struct
import sys


def extract(path: str, root: str) -> list[tuple[str, str]]:
    raw = open(path, "rb").read()
    off = 0

    def take(n: int) -> bytes:
        nonlocal off
        if off + n > len(raw):
            raise SystemExit(f"{path}: truncated package")
        out = raw[off:off + n]
        off += n
        return out

    def u32() -> int:
        return struct.unpack("<I", take(4))[0]

    def string() -> str:
        return take(u32()).decode("ascii")

    magic = take(8)
    if magic == b"FERRPKG1":
        if u32() != 1 or u32() != 0:
            raise SystemExit(f"{path}: unsupported v1 version/flags")
    elif magic == b"FERRPKG2":
        if u32() != 2 or u32() != 0:
            raise SystemExit(f"{path}: unsupported v2 version/flags")
    else:
        raise SystemExit(f"{path}: bad magic {magic!r}")
    name, version, _desc = string(), string(), string()
    for _ in range(u32()):
        string()
    files: list[tuple[str, str]] = []
    for _ in range(u32()):
        rel = string()
        mode = u32()
        size = struct.unpack("<Q", take(8))[0]
        take(4)  # crc32c
        data = take(size)
        host = os.path.join(root, rel)
        os.makedirs(os.path.dirname(host) or root, exist_ok=True)
        with open(host, "wb") as f:
            f.write(data)
        os.chmod(host, mode)
        files.append((host, "/" + rel.lstrip("/")))
    if take(4) != b"ENDP":
        raise SystemExit(f"{path}: missing ENDP trailer")
    print(f"# {name} {version}: {len(files)} files", file=sys.stderr)
    return files


def main() -> int:
    if len(sys.argv) != 3:
        print(__doc__, file=sys.stderr)
        return 2
    for host, guest in extract(sys.argv[1], sys.argv[2]):
        print(f"{host}\t{guest}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
