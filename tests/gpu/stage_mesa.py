#!/usr/bin/env python3
"""Stage the host Mesa softpipe EGL/GLES/GBM runtime for the FerrumOS guest.

The FerrumOS EGL gate runs a Linux-ABI dynamic client against a real Mesa
25.2.8 build.  This script copies the host Ubuntu Mesa runtime into
``build/mesa-host`` in the layout the gate expects and writes the provenance
record.

Why an LLVM stub?  The host ``libgallium`` is a single DSO built with LLVM and
llvmpipe support, so it has a DT_NEEDED on ``libLLVM.so.20.1`` even when the
process selects the pure-C softpipe driver.  Loading the real 143 MiB LLVM
over QEMU TCG/FFS2 costs many minutes and is never executed by softpipe.  The
script generates a **symbol-complete, versioned stub** from libgallium's
undefined ``LLVM_20.1`` symbols.  It is only safe because the gate forces
``GALLIUM_DRIVER=softpipe`` and asserts ``renderer=softpipe``; this is not a
general LLVM runtime and llvmpipe must not be selected with it.

The real Mesa source is MIT-licensed; the staged host libraries are the
Ubuntu 25.2.8-0ubuntu0.24.04.5 package build.  The source tarball used for the
optional minimal in-tree build is mesa-25.2.8.tar.xz, SHA-256
097842f3e49d996868b38688db87b006f7d4541e93ce86d2f341d8b3e7be7c93.
"""
from __future__ import annotations

import hashlib
import json
import os
import shutil
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
BUILD = os.path.join(ROOT, "build")
OUT = os.path.join(BUILD, "mesa-host")
HOSTLIB = "/usr/lib/x86_64-linux-gnu"
HOSTDRI = os.path.join(HOSTLIB, "dri")
HOSTGBM = os.path.join(HOSTLIB, "gbm")
STAGE_VERSION = 2


def die(msg: str) -> "NoReturn":
    print(f"mesa-stage: {msg}", file=sys.stderr)
    raise SystemExit(1)


def run(cmd, **kw):
    return subprocess.run(cmd, capture_output=True, text=True, **kw)


def find(patterns, what):
    import glob
    for pat in patterns:
        hits = sorted(glob.glob(pat))
        if hits:
            return hits[0]
    die(f"host {what} not found ({patterns[0]})")


def sha256(path: str) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def copy(src: str, dst: str, mode: int = 0o755):
    os.makedirs(os.path.dirname(dst), exist_ok=True)
    shutil.copyfile(os.path.realpath(src), dst)
    os.chmod(dst, mode)


def generate_llvm_stub(libgallium: str, out: str) -> int:
    r = run(["nm", "-D", "--undefined-only", libgallium])
    if r.returncode != 0:
        die("nm failed on libgallium; cannot generate the softpipe LLVM stub")
    syms = []
    for line in r.stdout.splitlines():
        parts = line.split()
        if not parts:
            continue
        sym = parts[-1]
        if "@LLVM_" not in sym:
            continue
        name, ver = sym.split("@", 1)
        syms.append((name, ver))
    syms = sorted(set(syms))
    if not syms:
        die("libgallium has no LLVM_20.1 undefined symbols")
    asm = os.path.join(BUILD, "mesa-llvm-stub.S")
    ver_map = os.path.join(BUILD, "mesa-llvm-stub.map")
    versions = sorted({v for _n, v in syms})
    with open(asm, "w", encoding="utf-8") as f:
        f.write(".text\n")
        for name, ver in syms:
            f.write(f".globl {name}\n.type {name},@function\n{name}:\n  xor %eax,%eax\n  ret\n")
            f.write(f".symver {name},{name}@{ver}\n")
        f.write('.section .note.GNU-stack,"",@progbits\n')
    with open(ver_map, "w", encoding="utf-8") as f:
        for ver in versions:
            f.write(f"{ver} {{ global: *; }};\n")
    r = run(["gcc", "-shared", "-o", out, asm, "-Wl,-soname,libLLVM.so.20.1",
             f"-Wl,--version-script={ver_map}"])
    if r.returncode != 0:
        die("LLVM stub build failed:\n" + r.stderr[-2000:])
    return len(syms)


def main() -> int:
    os.makedirs(OUT, exist_ok=True)
    libegl = find([os.path.join(HOSTLIB, "libEGL.so.1.*")], "libEGL")
    libegl_mesa = find([os.path.join(HOSTLIB, "libEGL_mesa.so.0.*")], "libEGL_mesa")
    libgles = find([os.path.join(HOSTLIB, "libGLESv2.so.2.*")], "libGLESv2")
    libgbm = find([os.path.join(HOSTLIB, "libgbm.so.1.*")], "libgbm")
    libgallium = find([os.path.join(HOSTLIB, "libgallium-*.so")], "libgallium")
    dril = find([os.path.join(HOSTDRI, "libdril_dri.so")], "libdril_dri")
    virgl = find([os.path.join(HOSTDRI, "virtio_gpu_dri.so")], "virtio_gpu_dri")
    gbm_backend = find([os.path.join(HOSTGBM, "dri_gbm.so")], "dri_gbm")

    stamp = {
        "version": STAGE_VERSION,
        "libs": [os.path.realpath(p) + ":" + str(os.path.getsize(p))
                 for p in (libegl, libegl_mesa, libgles, libgbm, libgallium,
                           dril, virgl, gbm_backend)],
    }
    digest = hashlib.sha256(json.dumps(stamp, sort_keys=True).encode()).hexdigest()
    stamp_path = os.path.join(OUT, "stamp")
    if os.path.exists(stamp_path) and open(stamp_path, encoding="utf-8").read().strip() == digest:
        print(f"mesa-stage: reusing {OUT} ({digest[:12]})")
        return 0

    shutil.rmtree(OUT, ignore_errors=True)
    os.makedirs(OUT)
    copy(libegl, os.path.join(OUT, "src/egl/libEGL.so.1"))
    copy(libegl_mesa, os.path.join(OUT, "src/egl/libEGL_mesa.so.0"))
    copy(libgles, os.path.join(OUT, "src/gles/libGLESv2.so.2"))
    copy(libgbm, os.path.join(OUT, "src/gbm/libgbm.so.1"))
    copy(libgallium, os.path.join(OUT, "src/gallium/targets/dri",
                                  os.path.basename(os.path.realpath(libgallium))))
    copy(dril, os.path.join(OUT, "src/gallium/targets/dri/swrast_dri.so"))
    copy(dril, os.path.join(OUT, "src/gallium/targets/dri/kms_swrast_dri.so"))
    # Ubuntu's DRI targets are symlinks into the megadriver.  Copy the real
    # ELF so the guest FFS2 has a loadable virtio_gpu_dri.so for Mesa's virgl
    # winsys.
    copy(virgl, os.path.join(OUT, "src/gallium/targets/dri/virtio_gpu_dri.so"))
    copy(gbm_backend, os.path.join(OUT, "src/gbm/backends/dri/dri_gbm.so"))
    for link, target in (("src/egl/libEGL.so", "libEGL.so.1"),
                         ("src/gles/libGLESv2.so", "libGLESv2.so.2"),
                         ("src/gbm/libgbm.so", "libgbm.so.1"),
                         ("src/gallium/targets/dri/libgallium.so",
                          os.path.basename(os.path.realpath(libgallium)))):
        os.symlink(target, os.path.join(OUT, link))
    stub = os.path.join(OUT, "src/gallium/targets/dri/libLLVM.so.20.1")
    nsyms = generate_llvm_stub(libgallium, stub)
    vendor = os.path.join(OUT, "share/glvnd/egl_vendor.d/50_mesa.json")
    os.makedirs(os.path.dirname(vendor), exist_ok=True)
    with open(vendor, "w", encoding="utf-8") as f:
        json.dump({"file_format_version": "1.0.0",
                   "ICD": {"library_path": "/disk/lib/libEGL_mesa.so.0"}}, f, indent=2)

    r = run(["dpkg-query", "-W", "-f=${Version}", "libegl-mesa0"])
    version = r.stdout.strip() if r.returncode == 0 else "unknown"
    prov = {
        "provenance": "Ubuntu libegl-mesa0 package runtime",
        "mesa_version": version,
        "license": "MIT (Mesa); see /usr/share/doc/libegl-mesa0/copyright",
        "source_tarball_sha256": "097842f3e49d996868b38688db87b006f7d4541e93ce86d2f341d8b3e7be7c93",
        "llvm_stub_symbols": nsyms,
        "llvm_stub_reason": "softpipe never calls LLVM; the gate asserts renderer=softpipe",
        "files": {},
    }
    for dirpath, _dirs, names in os.walk(OUT):
        for name in names:
            path = os.path.join(dirpath, name)
            if os.path.islink(path):
                continue
            rel = os.path.relpath(path, OUT)
            prov["files"][rel] = {"size": os.path.getsize(path), "sha256": sha256(path)}
    with open(os.path.join(OUT, "provenance.json"), "w", encoding="utf-8") as f:
        json.dump(prov, f, indent=2, sort_keys=True)
    with open(stamp_path, "w", encoding="utf-8") as f:
        f.write(digest + "\n")
    print(f"mesa-stage: staged Mesa {version} + {nsyms}-symbol LLVM stub into {OUT}")
    print(f"mesa-stage: provenance {OUT}/provenance.json")
    return 0


if __name__ == "__main__":
    sys.exit(main())
