#!/usr/bin/env python3
"""Recompute .cargo-checksum.json files for edited vendored crates."""
import hashlib
import json
import os
import sys


def fix(root):
    files = {}
    for base, _dirs, names in os.walk(root):
        for n in names:
            p = os.path.join(base, n)
            rel = os.path.relpath(p, root)
            if rel == ".cargo-checksum.json":
                continue
            with open(p, "rb") as f:
                files[rel] = hashlib.sha256(f.read()).hexdigest()
    cs = os.path.join(root, ".cargo-checksum.json")
    package = None
    if os.path.exists(cs):
        try:
            package = json.load(open(cs)).get("package")
        except Exception:
            pass
    json.dump({"files": files, "package": package}, open(cs, "w"))


if __name__ == "__main__":
    for arg in sys.argv[1:]:
        fix(arg)
        print("fixed", arg)
