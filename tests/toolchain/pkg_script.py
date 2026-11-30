#!/usr/bin/env python3
"""Installed-package CPython gate: imports, stdlib, file I/O, JSON, hashing."""
import hashlib
import json
import math
import os
import statistics
import sys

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
print("PKGPY", sys.version.split()[0], path, "bytes=", os.path.getsize(path))
print("PKGPY sha256=", digest)
print("PKGPY OK", ok and digest == hashlib.sha256(encoded.encode()).hexdigest())
sys.exit(0 if ok else 1)
