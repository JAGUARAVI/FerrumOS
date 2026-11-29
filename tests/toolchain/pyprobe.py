#!/usr/bin/env python3
"""Real CPython 3.12 in-guest probe.

Checks the standard library (json/hashlib/re/sqlite3/zlib/threading), then
drives the in-guest Clang to build and import a C extension and to build a
static native-ABI FerrumOS program with ferrum-cc.  The native program is
executed by the FerrumOS shell after this Python process exits; the script
only proves the build and inspects the ELF header.
"""
import hashlib
import json
import os
import re
import sqlite3
import struct
import subprocess
import sys
import sysconfig
import threading
import zlib

TC = "/disk/tc"
OUT = TC + "/out"
SRC = TC + "/src"
DASH = "/disk/bin/dash"


def run(args, what):
    # Inherit stdio: CPython's text-mode pipe capture is unreliable on the
    # current FerrumOS Linux ABI (BufferedReader.read() can return None).
    proc = subprocess.run(args)
    if proc.returncode != 0:
        raise SystemExit(f"PYTHON-FAIL {what}: exit {proc.returncode}")
    return ""


def main():
    print("PYTHON", sys.version.split()[0], sys.platform)
    doc = {"ferrum": [1, 2, 3], "ok": True}
    assert json.loads(json.dumps(doc)) == doc
    assert hashlib.sha256(b"ferrum").hexdigest().startswith("55ff")
    assert re.findall(r"[a-z]+", "a1b22cc333") == ["a", "b", "cc"]
    assert len(zlib.decompress(zlib.compress(b"x" * 1000))) == 1000

    db = sqlite3.connect(":memory:")
    db.execute("create table t(v integer)")
    db.executemany("insert into t values (?)", [(i,) for i in range(10)])
    total = db.execute("select sum(v) from t").fetchone()[0]
    assert total == 45
    db.close()

    counter = [0]

    def worker():
        for _ in range(500):
            counter[0] += 1

    threads = [threading.Thread(target=worker) for _ in range(4)]
    for t in threads:
        t.start()
    for t in threads:
        t.join()
    assert counter[0] == 2000

    ext_suffix = sysconfig.get_config_var("EXT_SUFFIX") or \
        ".cpython-312-x86_64-linux-gnu.so"
    mod = OUT + "/_ferrumprobe" + ext_suffix
    run([DASH, TC + "/wrap/clang", "-O2", "-shared", "-fPIC",
         "-I" + TC + "/python/include/python3.12", "-o", mod,
         SRC + "/pyext.c"], "compile extension")
    sys.path.insert(0, OUT)
    import importlib
    importlib.invalidate_caches()
    import _ferrumprobe
    assert _ferrumprobe.add(20, 22) == 42
    assert _ferrumprobe.mix("ferrum", 1) == 7
    print("PYTHON-EXT", mod.rsplit("/", 1)[-1], "add=42 mix=7")

    native = OUT + "/native_from_py"
    run([DASH, TC + "/wrap/ferrum-cc", "-O2", "-o", native,
         TC + "/native/src/native_hello.c"], "compile native")
    with open(native, "rb") as fh:
        hdr = fh.read(64)
    e_type, e_machine, _ver, e_entry, _phoff = struct.unpack_from(
        "<HHIQQ", hdr, 16)
    assert hdr[:4] == b"\x7fELF" and e_type == 2 and e_machine == 62
    assert e_entry == 0x10000400000, hex(e_entry)
    print("PYTHON-NATIVE-BUILD", native, "entry=%#x" % e_entry,
          "size=%d" % os.path.getsize(native))

    print("PYTHON-OK True total=%d threads=%d" % (total, counter[0]))
    return 0


if __name__ == "__main__":
    sys.exit(main())
