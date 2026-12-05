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


def gtk3_closure() -> dict[str, str]:
    """{guest path under /disk: host path} for GTK3 + its DSO closure."""
    import glob
    import subprocess
    libdir = "/usr/lib/x86_64-linux-gnu"
    roots = []
    for cand in (os.path.join(libdir, "libgtk-3.so.0"),
                 os.path.join(libdir, "libgdk-3.so.0")):
        hits = sorted(glob.glob(cand + "*"))
        if hits:
            roots.append(hits[0])
    if not roots:
        print("gpu-packages: no GTK3 on this host; skipping ferrum-gpu-gtk3")
        return {}
    seen: dict[str, str] = {}
    todo = list(roots)
    for _ in range(64):
        if not todo:
            break
        env = dict(os.environ)
        env["LD_LIBRARY_PATH"] = libdir + ":" + env.get("LD_LIBRARY_PATH", "")
        batch = [p for p in todo if os.path.exists(p)]
        todo = []
        for p in batch:
            r = subprocess.run(["ldd", p], capture_output=True, text=True, env=env)
            for line in r.stdout.splitlines():
                line = line.strip()
                if "=>" not in line:
                    continue
                name, rest = line.split("=>", 1)
                name = name.strip()
                src = rest.strip().split(" (", 1)[0].strip()
                if not src or "not found" in rest or name in seen:
                    continue
                # The GPU packages already own Mesa/GL/X11/drm/glibc; a
                # duplicate path would make the installer reject this package.
                if name in _gpu_runtime_sonames():
                    continue
                seen[name] = os.path.realpath(src)
                todo.append(src)
    files = {f"lib/{name}": src for name, src in seen.items()}
    # The two roots themselves: `libgtk-3.so.0` is a symlink in the host tree,
    # so the closure walk above only ever saw its realpath target
    # (libgtk-3.so.0.2404.29), which is not the soname the client asks for.
    for p in roots:
        soname = os.path.basename(os.path.realpath(p))
        # realpath(p) is the versioned file; install it under the soname too.
        files.setdefault(f"lib/{corelib_soname(p)}", os.path.realpath(p))
        if soname != corelib_soname(p):
            files.setdefault(f"lib/{soname}", os.path.realpath(p))
    # GIO modules + gdk-pixbuf loaders are loaded at runtime by path, and the
    # GTK immodules cache names absolute paths; the client needs none of them
    # for a plain GtkGLArea window, so this stays a library-only closure.
    print(f"gpu-packages: ferrum-gpu-gtk3 closure {len(files)} libraries")
    return files


def corelib_soname(path: str) -> str:
    """libgtk-3.so.0.2404.29 -> libgtk-3.so.0 (drop the patch/ABI digits)."""
    base = os.path.basename(path)
    parts = base.split(".so")
    if len(parts) == 2 and parts[1].startswith("."):
        nums = parts[1].split(".")
        # keep the first version component only
        return parts[0] + ".so" + ("." + nums[1] if len(nums) > 1 else "")
    return base


_gpu_runtime_names: set[str] | None = None


def _gpu_runtime_sonames() -> set[str]:
    global _gpu_runtime_names
    if _gpu_runtime_names is None:
        libdir = os.path.join(GPU_ROOT, "lib")
        _gpu_runtime_names = set(os.listdir(libdir)) if os.path.isdir(libdir) else set()
    return _gpu_runtime_names


def sha256(path: str) -> str:
    import hashlib
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def select_tree(src_root: str, prefixes=None, files=None,
                exclude_prefixes=None) -> dict[str, str]:
    """{guest-relative path: host source} for the selected files.

    Selection only; no copy.  `stage_package` copies straight from the staged
    host tree into the package root, so a 308 MiB tree is not duplicated
    twice on a disk that also holds the firmware and the image.
    """
    out: dict[str, str] = {}
    for dirpath, _dirs, names in os.walk(src_root):
        for name in names:
            src = os.path.join(dirpath, name)
            rel = os.path.relpath(src, src_root)
            if os.path.islink(src):
                continue
            if prefixes is not None and not any(
                    rel == p or rel.startswith(p + "/") for p in prefixes):
                continue
            if exclude_prefixes is not None and any(
                    rel == p or rel.startswith(p + "/") for p in exclude_prefixes):
                continue
            if files is not None and rel not in files:
                continue
            out[rel] = src
    return out


_only: set[str] | None = None


def stage_package(name: str, description: str, files: dict[str, str],
                  depends: list[str], root: str, license_expr: str,
                  provides: list[str] | None = None) -> str | None:
    if _only is not None and name not in _only:
        print(f"gpu-packages: {name} unchanged (--only)")
        return None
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
    ap.add_argument("--only", default=None,
                    help="rebuild only these package names (comma separated); "
                         "the index still covers every package in the repo")
    a = ap.parse_args()
    global _only
    _only = set(x.strip() for x in a.only.split(",") if x.strip()) if a.only else None
    root = a.out
    only = set(x.strip() for x in a.only.split(",") if x.strip()) if a.only else None
    if only is None:
        shutil.rmtree(root, ignore_errors=True)
    os.makedirs(root, exist_ok=True)
    os.makedirs(os.path.join(root, "repo"), exist_ok=True)

    if not os.path.isdir(GPU_ROOT):
        raise SystemExit("gpu-packages: build/gpu-root missing; run "
                         "tests/gpu/gpu_stage.py first")

    # --- runtime: drm/gbm/EGL/GLES/GL/GLX/gallium --------------------------
    # libLLVM.so.20.1 is 137 MiB, over the v2 per-entry cap of 128 MiB, so it
    # is its own package.  That is also honest: a radeonsi/nouveau/llvmpipe
    # user needs LLVM, while a virgl or zink user does not.
    runtime_prefixes = ["lib"]
    # libvulkan* and share/vulkan belong to ferrum-gpu-vulkan; shipping them
    # in the base runtime too makes the guest installer reject whichever
    # package is installed second ("already owned by").
    runtime = select_tree(GPU_ROOT, prefixes=runtime_prefixes,
                          exclude_prefixes=["lib/dri", "lib/gbm",
                                            "lib/libvulkan_dri", "lib/libvulkan_virtio"])
    # Keep LLVM out of the base runtime package.
    runtime_llvm = {k: v for k, v in runtime.items()
                    if k.startswith("lib/libLLVM.so.")}
    runtime = {k: v for k, v in runtime.items()
               if k not in runtime_llvm and not k.startswith("lib/libvulkan")}
    # The guest's dynamic loader for /disk Linux binaries.  Without it a
    # package-installed dynamic client cannot start at all (the kernel exec
    # path opens /disk/lib64/ld-linux-x86-64.so.2 and refuses a missing or
    # non-executable interpreter).
    guest_ld = os.path.join(GPU_ROOT, "lib64/ld-linux-x86-64.so.2")
    if os.path.exists(guest_ld):
        runtime["lib64/ld-linux-x86-64.so.2"] = guest_ld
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
    dri = select_tree(GPU_ROOT, prefixes=["lib/dri", "lib/gbm", "share/glvnd"])
    dri_deps = ["ferrum-gpu-runtime"]
    if runtime_llvm:
        dri_deps.append("ferrum-gpu-llvm")
    stage_package(
        "ferrum-gpu-dri",
        "Mesa gallium DRI drivers (radeonsi, nouveau, virtio_gpu, zink, swrast)",
        dri, dri_deps, root, "MIT",
    )

    # --- Vulkan ------------------------------------------------------------
    vulkan = select_tree(GPU_ROOT, prefixes=["lib/libvulkan", "share/vulkan"])
    # The ICD libraries themselves (loader + RADV/NVK/lavapipe).
    for name in sorted(os.listdir(os.path.join(GPU_ROOT, "lib"))):
        if name.startswith("libvulkan"):
            vulkan[f"lib/{name}"] = os.path.join(GPU_ROOT, "lib", name)
    # The Vulkan ICDs name /disk/lib/<lib>, so the loader DSO lives here.
    for extra in ("lib/libvulkan.so.1",):
        src = os.path.join(GPU_ROOT, extra)
        if os.path.exists(src):
            vulkan[extra] = src
    # tests/vulkan/vkcompute.c names /disk/vulkan/lvp_icd.json (the path the
    # existing Vulkan gate stages).  Ship the same manifest there so the
    # client works without a wrapper.
    # vkcompute's SPIR-V modules live beside the ICD manifest in the existing
    # Vulkan stage; ship them at the same guest paths.
    vkroot = os.path.join(BUILD, "vulkan-root", "vulkan")
    for name in ("compute_a.spv", "compute_b.spv"):
        src = os.path.join(vkroot, name)
        if os.path.exists(src):
            vulkan[f"vulkan/{name}"] = src
    lvp = os.path.join(GPU_ROOT, "share/vulkan/icd.d/lvp_icd.x86_64.json")
    if os.path.exists(lvp):
        vulkan["vulkan/lvp_icd.json"] = lvp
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
        if not os.path.exists(src):
            raise SystemExit(
                f"gpu-packages: {src} is missing; build userland first "
                f"(make userland) so the shipped `gpu` CLI is in the package")
        tools[f"bin/{name}"] = src
    # stage_mesa_utils.py writes build/mesa-utils/bin/<name>; accept the flat
    # layout too so this does not depend on a staging detail.
    mesa_utils = os.path.join(BUILD, "mesa-utils")
    for name in ("eglinfo", "es2_info", "glxinfo", "glxgears"):
        for cand in (os.path.join(mesa_utils, name),
                     os.path.join(mesa_utils, "bin", name)):
            if os.path.exists(cand):
                tools[f"bin/{name}"] = cand
                break
    if tools:
        stage_package(
            "ferrum-gpu-tools",
            "gpu report CLI and Mesa GL/GLES/GLX diagnostic clients",
            tools, ["ferrum-gpu-runtime"], root, "MIT",
        )

    # --- GTK3 toolkit GL client closure ------------------------------------
    # gtk3_gl_probe needs GTK3, which the Mesa runtime does not ship.  Build a
    # small package from the host's GTK3 closure so the toolkit GL step is a
    # real GtkGLArea on this image, not a skip.  This is the same library set
    # tests/desktop/gnome_stage.py stages; here it is a package.
    gtk = gtk3_closure()
    if gtk:
        stage_package(
            "ferrum-gpu-gtk3",
            "GTK3 runtime closure for the GtkGLArea GPU client",
            gtk, ["ferrum-gpu-runtime"], root, "LGPL-2.1-or-later",
        )

    # --- firmware ----------------------------------------------------------
    if not a.skip_firmware and os.path.isdir(FW_ROOT):
        amd = select_tree(FW_ROOT, prefixes=["lib/firmware/amdgpu",
                                             "share/licenses/ferrum",
                                             "share/ferrum"])
        for extra in ("share/licenses/ferrum/Redistributable-amdgpu.txt",):
            src = os.path.join(FW_ROOT, extra)
            if os.path.exists(src):
                amd[extra] = src
        # Own only this vendor's blobs and licence; the *_nv inventory and
        # NVIDIA blobs belong to ferrum-gpu-firmware-nv.  Two packages owning
        # one path makes the guest installer reject the second.
        amd = {k: v for k, v in amd.items()
               if "nvidia" not in k and "gpu-firmware-nv" not in k
               and "Redistributable-nvidia" not in k}
        # Both firmware packages carry the same inventory document (it lists
        # every blob); it is the guest-readable provenance record.
        amd["share/ferrum/gpu-firmware-amd.json"] = os.path.join(
            FW_ROOT, "share/ferrum/gpu-firmware-amd.json")
        if amd:
            stage_package(
                "ferrum-gpu-firmware-amd",
                "AMD amdgpu/radeonsi firmware (linux-firmware, redistributable)",
                amd, [], root, "Redistributable-amdgpu",
            )
        nv = select_tree(FW_ROOT, prefixes=["lib/firmware/nvidia"])
        nv["share/licenses/ferrum/Redistributable-nvidia.txt"] = os.path.join(
            FW_ROOT, "share/licenses/ferrum/Redistributable-nvidia.txt")
        nv["share/ferrum/gpu-firmware-nv.json"] = os.path.join(
            FW_ROOT, "share/ferrum/gpu-firmware-nv.json")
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
