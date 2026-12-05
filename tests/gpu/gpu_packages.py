#!/usr/bin/env python3
"""Build the FerrumOS GPU userspace `.fpkg` closure (real packages, real repo).

This is the packaging half of the GPU lane.  It takes the staged trees from
``gpu_stage.py`` (Mesa/driver runtime) and ``gpu_firmware_stage.py`` (vendor
firmware) and turns them into a dependency closure a *fresh image* can install
with the shipped guest ``pkg`` manager:

    ferrum-gpu-runtime      libdrm, libgbm, EGL/GLES/GL, GLX, gallium, LLVM
    ferrum-gpu-dri          radeonsi/nouveau/virtio_gpu/zink/swrast/swrast-kms
    ferrum-gpu-vulkan       loader + RADV + NVK + lavapipe + ICD manifests
    ferrum-gpu-firmware-amd linux-firmware amdgpu blobs (split in two so a
    ferrum-gpu-firmware-nv  v2 package stays under its 512 MiB payload cap)
    ferrum-gpu-tools        /bin/gpu plus the GL/Vulkan clients

Split rationale: the v2 wire format caps one payload at 512 MiB and one entry
at 128 MiB, and libLLVM alone is 118 MiB.  Keeping LLVM in the runtime package
and firmware separate means a user can install a software-only Vulkan stack
without pulling 224 MiB of vendor blobs, and the AMD/NVIDIA firmware do not
both land on a machine that can only use one.

Every package is written with ``tools/mkpkg.py --format 2`` and a metadata
sidecar; the repository index is written by ``tools/mkpkgindex.py``.  The
index carries the package SHA-256 the guest verifies before install.

Usage:
    tests/gpu/gpu_packages.py [--out build/gpu-packages] [--skip-firmware]
"""
from __future__ import annotations

import argparse
import glob
import json
import os
import shutil
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
BUILD = os.path.join(ROOT, "build")
GPU_ROOT = os.path.join(BUILD, "gpu-root")
FW_ROOT = os.path.join(BUILD, "gpu-firmware")
DISKBIN = os.path.join(BUILD, "diskbin")
MKPKG = os.path.join(ROOT, "tools", "mkpkg.py")
MKPKGINDEX = os.path.join(ROOT, "tools", "mkpkgindex.py")
VERSION = "1.0.0"
MAINTAINER = "FerrumOS GPU <gpu@ferrum.invalid>"


def run(cmd, **kw):
    r = subprocess.run(cmd, capture_output=True, text=True, **kw)
    if r.returncode != 0:
        print(r.stdout, file=sys.stderr)
        print(r.stderr, file=sys.stderr)
        raise SystemExit(f"gpu-packages: command failed: {' '.join(cmd)}")
    return r


def sha256(path: str) -> str:
    import hashlib
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def copy_tree(src_root: str, dst_root: str, prefixes=None, files=None) -> dict[str, str]:
    """Copy selected guest-relative paths from `src_root` into `dst_root`."""
    out: dict[str, str] = {}
    for dirpath, _dirs, names in os.walk(src_root):
        for name in names:
            src = os.path.join(dirpath, name)
            rel = os.path.relpath(src, src_root)
            if prefixes is not None and not any(rel == p or rel.startswith(p + "/")
                                                for p in prefixes):
                continue
            if files is not None and rel not in files:
                continue
            if os.path.islink(src):
                continue
            dst = os.path.join(dst_root, rel)
            os.makedirs(os.path.dirname(dst), exist_ok=True)
            shutil.copyfile(src, dst)
            mode = 0o755 if (name.endswith(".so") or ".so." in name
                             or os.access(src, os.X_OK) and not name.endswith(".json")) else 0o644
            os.chmod(dst, mode)
            out[rel] = dst
    return out


def stage_package(name: str, description: str, files: dict[str, str],
                  depends: list[str], root: str, license_expr: str,
                  provides: list[str] | None = None) -> str:
    stage = os.path.join(root, "stage", name)
    shutil.rmtree(stage, ignore_errors=True)
    manifest_files = {}
    for rel, src in files.items():
        dst = os.path.join(stage, rel)
        os.makedirs(os.path.dirname(dst), exist_ok=True)
        shutil.copyfile(src, dst)
        shutil.copymode(src, dst)
        manifest_files[rel] = dst
    # Guest installs land under /disk, so package paths are disk-relative.
    manifest = {
        "name": name,
        "version": VERSION,
        "description": description,
        "license": license_expr,
        "maintainer": MAINTAINER,
        "arch": "x86_64",
        "depends": depends,
        "files": sorted(manifest_files),
    }
    if provides:
        manifest["provides"] = provides
    # The manifest lives outside the staged root: `--root` is the install
    # tree, and a package.json inside it would be installed as /disk/package.json.
    mpath = os.path.join(root, "manifests", f"{name}.json")
    os.makedirs(os.path.dirname(mpath), exist_ok=True)
    with open(mpath, "w", encoding="utf-8") as f:
        json.dump(manifest, f, indent=2, sort_keys=True)
        f.write("\n")
    outdir = os.path.join(root, "repo")
    os.makedirs(outdir, exist_ok=True)
    out = os.path.join(outdir, f"{name}-{VERSION}-x86_64.fpkg")
    run([sys.executable, MKPKG, "--root", stage, "--manifest", mpath,
         "--out", out, "--format", "2"])
    print(f"gpu-packages: {name} {VERSION} {os.path.getsize(out)} bytes "
          f"sha256={sha256(out)}")
    return out


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--out", default=os.path.join(BUILD, "gpu-packages"))
    ap.add_argument("--skip-firmware", action="store_true")
    a = ap.parse_args()
    root = a.out
    shutil.rmtree(root, ignore_errors=True)
    os.makedirs(root, exist_ok=True)

    if not os.path.isdir(GPU_ROOT):
        raise SystemExit("gpu-packages: build/gpu-root missing; run "
                         "tests/gpu/gpu_stage.py first")

    # --- runtime: drm/gbm/EGL/GLES/GL/GLX/gallium --------------------------
    # libLLVM.so.20.1 is 137 MiB, over the v2 per-entry cap of 128 MiB, so it
    # is its own package.  That is also honest: a radeonsi/nouveau/llvmpipe
    # user needs LLVM, while a virgl or zink user does not.
    runtime_prefixes = ["lib"]
    runtime = copy_tree(GPU_ROOT, os.path.join(root, "files-runtime"),
                        prefixes=runtime_prefixes)
    # Keep DRI/gbm/vulkan/LLVM out of the base runtime package.
    runtime_llvm = {k: v for k, v in runtime.items() if "/libLLVM.so." in k or k.startswith("lib/libLLVM.so.")}
    runtime = {k: v for k, v in runtime.items()
               if not k.startswith("lib/dri/")
               and not k.startswith("lib/gbm/")
               and not k.startswith("lib/libvulkan")
               and k not in runtime_llvm}
    stage_package(
        "ferrum-gpu-runtime",
        "Mesa/libdrm/libgbm EGL, GLES, GL and GLX runtime for FerrumOS",
        runtime, [], root,
        "MIT AND BSD-3-Clause",
    )
    # libLLVM.so.20.1 is 137 MiB: its own package, because radeonsi, nouveau
    # and llvmpipe link it while a virgl/zink-only install does not need it.
    # (This is why the v2 per-entry cap is 256 MiB, the same as v1: the first
    # v2 draft's 128 MiB could not represent a real LLVM DSO at all.)
    llvm_note = None
    if runtime_llvm:
        stage_package(
            "ferrum-gpu-llvm",
            "LLVM 20.1 runtime required by Mesa radeonsi/nouveau/llvmpipe",
            runtime_llvm, [], root, "Apache-2.0 WITH LLVM-exception",
        )

    # --- DRI drivers -------------------------------------------------------
    dri = copy_tree(GPU_ROOT, os.path.join(root, "files-dri"),
                    prefixes=["lib/dri", "lib/gbm", "share/glvnd"])
    dri_deps = ["ferrum-gpu-runtime"]
    if runtime_llvm:
        dri_deps.append("ferrum-gpu-llvm")
    stage_package(
        "ferrum-gpu-dri",
        "Mesa gallium DRI drivers (radeonsi, nouveau, virtio_gpu, zink, swrast)",
        dri, dri_deps, root, "MIT",
    )

    # --- Vulkan ------------------------------------------------------------
    vulkan = copy_tree(GPU_ROOT, os.path.join(root, "files-vulkan"),
                       prefixes=["lib/libvulkan", "share/vulkan"])
    # The Vulkan ICDs name /disk/lib/<lib>, so the loader DSO lives here.
    for extra in ("lib/libvulkan.so.1",):
        src = os.path.join(GPU_ROOT, extra)
        if os.path.exists(src):
            vulkan[extra] = src
    vulkan_deps = ["ferrum-gpu-runtime"]
    if runtime_llvm:
        vulkan_deps.append("ferrum-gpu-llvm")
    stage_package(
        "ferrum-gpu-vulkan",
        "Vulkan loader + RADV (AMD), NVK (NVIDIA) and lavapipe ICDs",
        vulkan, vulkan_deps, root,
        "Apache-2.0 AND MIT",
    )

    # --- tools -------------------------------------------------------------
    tools: dict[str, str] = {}
    for name in ("gpu",):
        src = os.path.join(BUILD, "user", f"{name}.elf")
        if os.path.exists(src):
            tools[f"bin/{name}"] = src
    mesa_utils = os.path.join(BUILD, "mesa-utils")
    for name in ("eglinfo", "es2_info", "glxinfo", "glxgears"):
        src = os.path.join(mesa_utils, name)
        if os.path.exists(src):
            tools[f"bin/{name}"] = src
    if tools:
        stage_package(
            "ferrum-gpu-tools",
            "gpu report CLI and Mesa GL/GLES/GLX diagnostic clients",
            tools, ["ferrum-gpu-runtime"], root, "MIT",
        )

    # --- firmware ----------------------------------------------------------
    if not a.skip_firmware and os.path.isdir(FW_ROOT):
        amd = copy_tree(FW_ROOT, os.path.join(root, "files-fw-amd"),
                        prefixes=["lib/firmware/amdgpu",
                                  "share/licenses/ferrum",
                                  "share/ferrum"])
        for extra in ("share/licenses/ferrum/Redistributable-amdgpu.txt",):
            src = os.path.join(FW_ROOT, extra)
            if os.path.exists(src):
                amd[extra] = src
        amd = {k: v for k, v in amd.items()
               if "nvidia" not in k and not k.endswith("gpu-firmware.json")}
        if amd:
            stage_package(
                "ferrum-gpu-firmware-amd",
                "AMD amdgpu/radeonsi firmware (linux-firmware, redistributable)",
                amd, [], root, "Redistributable-amdgpu",
            )
        nv = copy_tree(FW_ROOT, os.path.join(root, "files-fw-nv"),
                       prefixes=["lib/firmware/nvidia"])
        nv["share/licenses/ferrum/Redistributable-nvidia.txt"] = os.path.join(
            FW_ROOT, "share/licenses/ferrum/Redistributable-nvidia.txt")
        if nv:
            stage_package(
                "ferrum-gpu-firmware-nv",
                "NVIDIA GSP/ACR/SEC2/GR firmware for nouveau/NVK "
                "(linux-firmware, redistributable)",
                nv, [], root, "Redistributable-nvidia",
            )

    # --- repository index --------------------------------------------------
    repo = os.path.join(root, "repo")
    run([sys.executable, MKPKGINDEX, "--dir", repo,
         "--repo-name", "ferrum-gpu"])
    idx = os.path.join(repo, "index.json")
    with open(idx, encoding="utf-8") as f:
        data = json.load(f)
    print(f"gpu-packages: index {idx} ({len(data.get('packages', []))} packages, "
          f"sha256={sha256(idx)})")
    for p in data.get("packages", []):
        print(f"  {p['name']:<26} {p['version']:<8} {p['size']:>10} bytes  "
              f"depends={','.join(p.get('depends', [])) or '-'}")
    if llvm_note:
        print(f"gpu-packages: NOTE {llvm_note}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
