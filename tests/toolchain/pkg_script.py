#!/usr/bin/env python3
"""Installed-package CPython gate: imports, stdlib, file I/O, JSON, hashing."""
import hashlib
import json
import math
import os
import statistics
import subprocess
import sys
import sysconfig

TC = "/disk/tc"
OUT = TC + "/out"
SRC = TC + "/src"
DASH = "/disk/bin/dash"

path = sys.argv[1] if len(sys.argv) > 1 else "/disk/tc/out/pkgpy.json"
values = [i * i for i in range(1, 65)]
mean = statistics.fmean(values)
stdev = statistics.pstdev(values)
payload = {
    "name": "ferrum-pkg",
    "count": len(values),
    "sum": sum(values),
    "mean": round(mean, 4),
    "stdev": round(stdev, 4),
    "root": round(math.sqrt(sum(values)), 6),
    "primes": [n for n in range(2, 60) if all(n % d for d in range(2, int(n ** 0.5) + 1))],
}
encoded = json.dumps(payload, sort_keys=True)

with open(path, "w", encoding="utf-8") as fh:
    fh.write(encoded + "\n")
with open(path, "r", encoding="utf-8") as fh:
    back = json.load(fh)

digest = hashlib.sha256(encoded.encode()).hexdigest()
ok = (back == payload and back["count"] == 64 and back["sum"] == 89440
      and len(back["primes"]) == 17 and os.path.getsize(path) == len(encoded) + 1)
# Build and import a real CPython C extension with the packaged Clang and
# headers.  This is the installed-package counterpart to pyprobe.py: nothing
# on the host compiles it.
ext_suffix = sysconfig.get_config_var("EXT_SUFFIX") or \
    ".cpython-312-x86_64-linux-gnu.so"
ext = OUT + "/_ferrumprobe" + ext_suffix
build = subprocess.run(
    [DASH, TC + "/wrap/clang", "-O2", "-shared", "-fPIC",
     "-I" + TC + "/python/include/python3.12", "-o", ext,
     SRC + "/pyext.c"],
    stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
if build.returncode != 0:
    sys.stderr.write(build.stdout)
    print("PKGPYEXT build failed", build.returncode)
    sys.exit(1)
sys.path.insert(0, OUT)
import importlib
importlib.invalidate_caches()
import _ferrumprobe
ext_ok = _ferrumprobe.add(20, 22) == 42 and _ferrumprobe.mix("ferrum", 1) == 7
print("PKGPYEXT", os.path.basename(ext), "add=42 mix=7", ext_ok)

print("PKGPY", sys.version.split()[0], path, "bytes=", os.path.getsize(path))
print("PKGPY sha256=", digest)
print("PKGPY OK", ok and ext_ok and
      digest == hashlib.sha256(encoded.encode()).hexdigest())
sys.exit(0 if ok and ext_ok else 1)
