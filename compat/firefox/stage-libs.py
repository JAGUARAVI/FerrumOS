#!/usr/bin/env python3
"""Stage the host shared-library closure of Firefox's libxul.so.

The Firefox tarball bundles NSS/NSPR/libxul and friends.  Everything else
(GTK3, GLib, Pango, Cairo, fontconfig, freetype, X11/Wayland, D-Bus, libc,
libstdc++, ld-linux) comes from the host distribution.  `ldd libxul.so` with
the bundle on LD_LIBRARY_PATH is the authoritative closure; this script copies
exactly those files, by basename, into a staging directory that is later
injected as /disk/lib.

Output layout:
    stage/firefox/...         bundle (copy; optional --link)
    stage/lib/NAME            every system library (flat, basename)
    stage/lib64/ld-linux-x86-64.so.2

The flat /disk/lib layout is what the FerrumOS Linux ABI's LD_LIBRARY_PATH
uses.  It avoids needing a bind-mounted host root.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
DEFAULT_BUNDLE = os.path.join(ROOT, "compat", "firefox", "cache", "firefox")
DEFAULT_STAGE = os.path.join(ROOT, "compat", "firefox", "stage")
DEFAULT_MANIFEST = os.path.join(DEFAULT_STAGE, "manifest.json")
TARBALL = os.path.join(ROOT, "compat", "firefox", "cache", "firefox-160.0.1.tar.xz")


def ldd_closure(bundle: str) -> tuple[list[str], list[str]]:
    env = dict(os.environ)
    env["LD_LIBRARY_PATH"] = bundle + (":" + env["LD_LIBRARY_PATH"] if env.get("LD_LIBRARY_PATH") else "")
    libxul = os.path.join(bundle, "libxul.so")
    p = subprocess.run(["ldd", libxul], env=env, capture_output=True, text=True)
    out = p.stdout + p.stderr
    missing: list[str] = []
    paths: list[str] = []
    for line in out.splitlines():
        line = line.strip()
        if "=> not found" in line:
            missing.append(line.split("=>")[0].strip())
            continue
        m = re.search(r"=>\s+(/\S+)", line)
        if m:
            paths.append(m.group(1))
            continue
        # The interpreter line has no "=>": "  /lib64/ld-linux... (0x...)"
        m = re.match(r"(/\S+)\s+\(0x", line)
        if m:
            paths.append(m.group(1))
    # De-duplicate by real path but keep the *requested* basename (SONAME
    # symlink name): libstdc++.so.6 must exist under that name, not only as
    # libstdc++.so.6.0.33.
    uniq: dict[str, str] = {}
    for path in paths:
        uniq.setdefault(os.path.basename(path), os.path.realpath(path))
    return sorted(uniq.items()), missing


def sha256(path: str) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def tree_facts(root: str) -> tuple[int, int]:
    count = total = 0
    for dirpath, _dirnames, filenames in os.walk(root):
        for name in filenames:
            path = os.path.join(dirpath, name)
            if os.path.isfile(path) and not os.path.islink(path):
                count += 1
                total += os.path.getsize(path)
    return count, total


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--bundle", default=DEFAULT_BUNDLE)
    ap.add_argument("--stage", default=DEFAULT_STAGE)
    ap.add_argument("--manifest", default=DEFAULT_MANIFEST)
    ap.add_argument("--link", action="store_true",
                    help="symlink the Firefox bundle instead of copying 331 MiB")
    ap.add_argument("--skip-libs", action="store_true")
    ap.add_argument("--skip-hash", action="store_true",
                    help="omit per-library SHA-256 (much faster, less evidence)")
    a = ap.parse_args()

    if not os.path.isfile(os.path.join(a.bundle, "libxul.so")):
        print(f"stage-libs: no libxul.so in {a.bundle}; run compat/firefox/fetch.sh", file=sys.stderr)
        return 2

    libdir = os.path.join(a.stage, "lib")
    if not a.skip_libs and os.path.isdir(libdir):
        shutil.rmtree(libdir)
    os.makedirs(libdir, exist_ok=True)
    ffdir = os.path.join(a.stage, "firefox")

    closure: list[dict] = []
    missing: list[str] = []
    if not a.skip_libs:
        libs, missing = ldd_closure(a.bundle)
        total = 0
        for name, src in libs:
            dst = os.path.join(libdir, name)
            if os.path.islink(dst) or os.path.exists(dst):
                os.unlink(dst)
            shutil.copy2(src, dst)
            size = os.path.getsize(dst)
            total += size
            closure.append({
                "name": name,
                "host_path": src,
                "size": size,
                "sha256": None if a.skip_hash else sha256(dst),
            })
        ld = os.path.realpath("/lib64/ld-linux-x86-64.so.2")
        os.makedirs(os.path.join(a.stage, "lib64"), exist_ok=True)
        shutil.copy2(ld, os.path.join(a.stage, "lib64", "ld-linux-x86-64.so.2"))
        print(f"stage-libs: {len(libs)} system libraries, {total / 1048576:.1f} MiB")
        if missing:
            print("stage-libs: MISSING: " + ", ".join(missing), file=sys.stderr)

    if os.path.islink(ffdir):
        os.unlink(ffdir)
    elif os.path.isdir(ffdir):
        shutil.rmtree(ffdir)
    if a.link:
        os.symlink(os.path.abspath(a.bundle), ffdir)
    else:
        shutil.copytree(a.bundle, ffdir, symlinks=True)
    print(f"stage-libs: bundle staged at {ffdir}")

    files, bundle_bytes = tree_facts(a.bundle)
    ld = os.path.join(a.stage, "lib64", "ld-linux-x86-64.so.2")
    manifest = {
        "firefox_version": "160.0.1",
        "tarball": {
            "path": TARBALL,
            "exists": os.path.isfile(TARBALL),
            "size": os.path.getsize(TARBALL) if os.path.isfile(TARBALL) else 0,
            "sha256": sha256(TARBALL) if os.path.isfile(TARBALL) and not a.skip_hash else None,
        },
        "bundle": {
            "path": os.path.abspath(a.bundle),
            "files": files,
            "bytes": bundle_bytes,
        },
        "interpreter": {
            "path": ld,
            "size": os.path.getsize(ld) if os.path.isfile(ld) else 0,
            "sha256": sha256(ld) if os.path.isfile(ld) and not a.skip_hash else None,
        },
        "closure": {
            "count": len(closure),
            "bytes": sum(e["size"] for e in closure),
            "missing": missing,
            "libraries": closure,
        },
    }
    os.makedirs(os.path.dirname(a.manifest), exist_ok=True)
    with open(a.manifest, "w") as f:
        json.dump(manifest, f, indent=1, sort_keys=True)
        f.write("\n")
    print(f"stage-libs: manifest {a.manifest} "
          f"({files} bundle files, {len(closure)} libs)")
    return 1 if missing else 0


if __name__ == "__main__":
    sys.exit(main())
