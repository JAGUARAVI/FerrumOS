#!/usr/bin/env python3
"""Host-side CRC-32C acceleration shared by the package tools.

`tools/mkpkg.py` and `tools/mkpkgindex.py` verify every payload with the same
CRC-32C the guest `pkg` command uses.  The portable bitwise Python loop is
correct but runs at ~0.4 MB/s, so a 1 GiB toolchain package would spend most
of an hour in CRC work alone.  This module compiles `tools/crc32c.c` once
into `build/crc32c-host.so` with the host C compiler and calls it through
`ctypes`.

If the compiler or the shared library is unavailable the caller can still
fall back to the pure-Python loop; `require_fast()` raises instead so the
toolchain builder fails early rather than appearing to hang.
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
        fn = lib.ferrum_crc32c
        fn.argtypes = [ctypes.c_char_p, ctypes.c_size_t]
        fn.restype = ctypes.c_uint32
    except (OSError, AttributeError):
        return None
    _lib = fn
    return _lib


def crc32c(data: bytes) -> int | None:
    """Return the CRC-32C of `data`, or None when the helper is unavailable."""
    fn = _load()
    if fn is None:
        return None
    return int(fn(data, len(data)))


def require_fast() -> None:
    if crc32c(b"123456789") != 0xE3069283:
        raise FastCrcUnavailable(
            "the fast CRC-32C helper could not be built; install a host C "
            f"compiler or inspect {LIB}"
        )
