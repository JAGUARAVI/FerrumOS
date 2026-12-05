#!/usr/bin/env python3
"""Host-side CRC-32C acceleration shared by the package tools.

`tools/mkpkg.py` and `tools/mkpkgindex.py` verify every payload with the same
CRC-32C the guest `pkg` command uses.  The portable table-driven Python loop
runs at ~4 MB/s, so a 1 GiB toolchain repository spends most of a minute in
CRC work alone and a 208 MiB entry gets hashed twice per build.  This module
compiles `tools/crc32c.c` once into `build/crc32c-host.so` with the host C
compiler and calls it through `ctypes`, streaming one chunk at a time.

The helper is optional: if the compiler or the shared library is unavailable
every entry point returns `None` and the caller keeps its pure-Python loop.
`require_fast()` raises instead, so a gate that wants to prove the
accelerated path fails early rather than silently running slowly.

The C helper implements the same reflected Castagnoli update as
`tools/mkpkg.py` (`crc32c_update`) and `user/programs/pkg.rs`.
"""

from __future__ import annotations

import ctypes
import os
import subprocess

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)
SOURCE = os.path.join(HERE, "crc32c.c")
BUILD = os.path.join(ROOT, "build")
LIB = os.path.join(BUILD, "crc32c-host.so")


class FastCrcUnavailable(RuntimeError):
    pass


_lib = None
_tried = False


def _fresh() -> bool:
    try:
        return os.path.getmtime(LIB) >= os.path.getmtime(SOURCE)
    except OSError:
        return False


def _build() -> None:
    os.makedirs(BUILD, exist_ok=True)
    cc = os.environ.get("CC") or "cc"
    tmp = LIB + f".{os.getpid()}.tmp"
    try:
        subprocess.run([cc, "-O2", "-shared", "-fPIC", "-o", tmp, SOURCE],
                       check=True, stdout=subprocess.DEVNULL,
                       stderr=subprocess.PIPE)
        os.replace(tmp, LIB)
    finally:
        try:
            os.unlink(tmp)
        except OSError:
            pass


def _load():
    global _lib, _tried
    if _tried:
        return _lib
    _tried = True
    if not _fresh():
        try:
            _build()
        except (OSError, subprocess.CalledProcessError):
            return None
    try:
        lib = ctypes.CDLL(LIB)
        one = lib.ferrum_crc32c
        one.argtypes = [ctypes.c_char_p, ctypes.c_size_t]
        one.restype = ctypes.c_uint32
        stream = lib.ferrum_crc32c_update
        stream.argtypes = [ctypes.c_uint32, ctypes.c_char_p, ctypes.c_size_t]
        stream.restype = ctypes.c_uint32
    except (OSError, AttributeError):
        return None
    _lib = (one, stream)
    return _lib


def crc32c(data: bytes) -> int | None:
    """Return the CRC-32C of `data`, or None when the helper is unavailable."""
    lib = _load()
    if lib is None:
        return None
    one, _ = lib
    return int(one(data, len(data)))


def crc32c_update(state: int, data: bytes) -> int | None:
    """Advance an un-inverted CRC-32C state over `data`.

    Start with ``0xFFFFFFFF`` and invert the returned value for the wire
    checksum, matching `mkpkg.crc32c_update`.  Returns None when the helper is
    unavailable.
    """
    lib = _load()
    if lib is None:
        return None
    _, stream = lib
    return int(stream(state & 0xFFFFFFFF, data, len(data)))


def require_fast() -> None:
    if crc32c(b"123456789") != 0xE3069283:
        raise FastCrcUnavailable(
            "the fast CRC-32C helper could not be built; install a host C "
            f"compiler or inspect {LIB}"
        )
    if crc32c_update(0xFFFFFFFF, b"123456789") != 0xE3069283 ^ 0xFFFFFFFF:
        raise FastCrcUnavailable(
            f"the streaming CRC-32C helper disagrees with the one-shot form: "
            f"{LIB}"
        )
