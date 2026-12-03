#!/usr/bin/env python3
"""Shared helpers for staging a real Linux-ABI GPU userspace onto FerrumOS.

The GPU userspace lane stages three distinct things and this module keeps them
apart, because they have different evidence status:

  * ``gpu_stack``     -- the Mesa/EGL/GLES/GL/Vulkan/libdrm/libgbm/X11 closure
                         that a guest actually loads, staged under ``/disk``;
  * ``gpu_firmware``  -- vendor firmware blobs (linux-firmware amdgpu,
                         NVIDIA GSP) recorded with licence + SHA-256;
  * ``gpu_tools``     -- the in-guest ``gpu`` CLI and the diagnostic probes.

Every function here is a *host* staging helper: it copies bytes and records
provenance.  It never claims a driver works on hardware.
"""
from __future__ import annotations

import glob
import hashlib
import json
import os
import shutil
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
BUILD = os.path.join(ROOT, "build")
HOSTLIB = "/usr/lib/x86_64-linux-gnu"
HOSTLIB64 = "/lib64"
FPKG_MAGIC2 = b"FERRPKG2"


def die(msg: str) -> "NoReturn":
    print(f"gpu-stage: {msg}", file=sys.stderr)
    raise SystemExit(1)


def run(cmd, **kw):
    return subprocess.run(cmd, capture_output=True, text=True, **kw)


def sha256_file(path: str) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def copy_file(src: str, dst: str, mode: int = 0o755) -> None:
    os.makedirs(os.path.dirname(dst), exist_ok=True)
    shutil.copyfile(os.path.realpath(src), dst)
    os.chmod(dst, mode)


def ldd_closure(paths: list[str], extra_libdirs: list[str] | None = None) -> dict[str, str]:
    """{soname: host realpath} for the transitive ldd closure of `paths`.

    Only the direct ``ldd`` lines are parsed; recursion is done by the caller
    walking the map.  ``linux-vdso`` and missing entries are skipped.
    """
    env = dict(os.environ)
    extra_libdirs = extra_libdirs or []
    if extra_libdirs:
        env["LD_LIBRARY_PATH"] = os.pathsep.join(
            extra_libdirs + ([env["LD_LIBRARY_PATH"]] if env.get("LD_LIBRARY_PATH") else []))
    out: dict[str, str] = {}
    for path in paths:
        r = subprocess.run(["ldd", path], capture_output=True, text=True, env=env)
        for line in r.stdout.splitlines():
            line = line.strip()
            if "=>" in line:
                name, rest = line.split("=>", 1)
                name = name.strip()
                src = rest.strip().split(" (", 1)[0].strip()
                if name == "linux-vdso.so.1" or not src or "not found" in rest:
                    continue
                out[name] = src
            elif line.startswith("/") and "ld-linux" in line:
                out["ld-linux-x86-64.so.2"] = line.split(" (", 1)[0].strip()
    return out


def full_closure(paths: list[str], extra_libdirs: list[str] | None = None) -> dict[str, str]:
    """Transitive closure: resolve each DSO's own ldd in turn."""
    seen: dict[str, str] = {}
    todo = list(paths)
    rounds = 0
    while todo and rounds < 64:
        rounds += 1
        batch = [p for p in todo if os.path.exists(p)]
        todo = []
        for name, src in ldd_closure(batch, extra_libdirs).items():
            if name in seen:
                continue
            seen[name] = src
            todo.append(src)
    return seen


def package_version(pkg: str) -> str:
    r = run(["dpkg-query", "-W", "-f=${Version}", pkg])
    return r.stdout.strip() if r.returncode == 0 else "unknown"


def dpkg_copyright_path(pkg: str) -> str | None:
    """Locate an installed package's copyright file (licence evidence)."""
    for cand in (f"/usr/share/doc/{pkg}/copyright",
                 f"/usr/share/doc/{pkg}.txt"):
        if os.path.exists(cand):
            return cand
    # Multi-arch package names sometimes suffix :amd64 in the doc dir.
    hits = glob.glob(f"/usr/share/doc/{pkg}*/copyright")
    return sorted(hits)[0] if hits else None


def provenance_record(files: dict[str, str], extra: dict | None = None) -> dict:
    """Per-file size + SHA-256 for a staged {guest_path: host_path|None} map."""
    rec = {
        "generated_by": "tests/gpu/gpu_stage.py",
        "files": {},
    }
    if extra:
        rec.update(extra)
    for guest, host in sorted(files.items()):
        if host is None:
            continue
        rec["files"][guest] = {
            "size": os.path.getsize(host),
            "sha256": sha256_file(host),
        }
    return rec


def write_json(path: str, obj) -> None:
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w", encoding="utf-8") as f:
        json.dump(obj, f, indent=2, sort_keys=True)
        f.write("\n")
