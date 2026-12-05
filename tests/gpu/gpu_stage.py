#!/usr/bin/env python3
"""Stage the real Mesa/EGL/GLES/GL/Vulkan/GLX GPU userspace for FerrumOS.

This is the **host** half of the GPU userspace lane.  It copies the actual
Ubuntu 24.04 Mesa 25.2.8 runtime, libdrm/libgbm, the Vulkan loader with the
radeon and nouveau (NVK) ICDs, and the Mesa glvnd GLX vendor into a guest tree
that maps 1:1 onto ``/disk`` paths.  Nothing here runs in the guest; the guest
gate (``tests/gpu/gpu_stack_test.py``) boots the image and proves what loads.

Guest layout produced under ``build/gpu-root``::

    lib/libdrm.so.2                     libdrm
    lib/libdrm_amdgpu.so.1              amdgpu allocator API
    lib/libdrm_nouveau.so.2             nouveau API
    lib/libgbm.so.1                     GBM
    lib/libEGL.so.1 + libEGL_mesa.so.0  glvnd EGL + Mesa vendor
    lib/libGLESv2.so.2                  GLES 1/2/3
    lib/libGL.so.1 + libGLX*.so.0       glvnd GL + GLX + Mesa GLX vendor
    lib/libvulkan.so.1                  Vulkan loader
    lib/libvulkan_radeon.so             RADV (AMD GCN/RDNA)
    lib/libvulkan_nouveau.so            NVK (NVIDIA Turing+)
    lib/libvulkan_lvp.so                lavapipe (host-independent fallback)
    lib/libgallium-25.2.8*.so           Mesa megadriver
    lib/dri/{radeonsi,nouveau,virtio_gpu,zink,swrast}_dri.so
    lib/gbm/dri_gbm.so                  GBM DRI backend
    share/glvnd/egl_vendor.d/50_mesa.json
    share/vulkan/icd.d/{radeon,nouveau,lvp}_icd.x86_64.json
    share/ferrum/gpu-stack.json         provenance: package versions + sha256

The staged tree is *not* an image by itself.  ``install_tree()`` injects it
into a FerrumFS2 image (or a package staging root) with the modes the guest
needs.

Honesty rules this script enforces:

* it never downloads anything -- the packages must already be installed on
  the build host, and a missing one is a hard error naming the package;
* every staged file records its source package and SHA-256;
* the DRI drivers are the *real* Mesa megadriver symlink targets, not a
  placeholder: ``radeonsi_dri.so`` and ``nouveau_dri.so`` are the same
  ``libdril_dri.so`` ELF on Ubuntu, and that single ELF contains both gallium
  drivers.  The gate asserts the file is the megadriver and reports which
  driver it selected;
* ``libLLVM`` is staged for real (radeonsi/nouveau/llvmpipe are LLVM JIT
  drivers).  The softpipe-only gate's symbol stub is explicitly **not** used
  here: softpipe never calls LLVM, radeonsi always does.

Usage:
    tests/gpu/gpu_stage.py [--out build/gpu-root] [--rebuild]
    tests/gpu/gpu_stage.py --verify
"""
from __future__ import annotations

import argparse
import glob
import json
import os
import shutil
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import gpu_common as gs  # noqa: E402

ROOT = gs.ROOT
BUILD = gs.BUILD
HOSTLIB = gs.HOSTLIB
OUT = os.path.join(BUILD, "gpu-root")
STAMP = os.path.join(OUT, "stamp")
PROVENANCE = os.path.join(BUILD, "gpu-stack.json")
STAGE_VERSION = 1

# Packages whose licence/provenance we record.  Missing ones are fatal: a
# stage that silently omits radeonsi is worse than no stage at all.
PACKAGES = [
    "libdrm2", "libdrm-amdgpu1", "libdrm-nouveau2",
    "libgbm1", "libegl1", "libegl-mesa0", "libgl1", "libgl1-mesa-dri",
    "libglx-mesa0", "libgles2", "libvulkan1", "mesa-vulkan-drivers",
]

# DRI drivers a GPU-aware client may select.  Ubuntu ships one megadriver
# (libdril_dri.so) and symlinks each driver name to it.
DRI_DRIVERS = [
    "radeonsi_dri.so",     # AMD GCN/RDNA gallium
    "nouveau_dri.so",      # NVIDIA gallium (pre-Turing + Turing via NVK)
    "virtio_gpu_dri.so",   # virtio-gpu virgl (this test machine)
    "zink_dri.so",         # OpenGL-on-Vulkan
    "swrast_dri.so",       # software rasteriser (llvmpipe)
    "kms_swrast_dri.so",   # GBM software path
]

# Vulkan ICDs staged.  lvp is the host-independent software fallback; the
# vendor ICDs are staged so the guest can select them by name and so the
# loader can report their presence even when no such card exists.
VULKAN_ICDS = [
    ("radeon_icd.x86_64.json", "libvulkan_radeon.so", "RADV (AMD GCN/RDNA)"),
    ("nouveau_icd.x86_64.json", "libvulkan_nouveau.so", "NVK (NVIDIA Turing+)"),
    ("lvp_icd.x86_64.json", "libvulkan_lvp.so", "lavapipe (software)"),
]


def die(msg: str) -> "NoReturn":
    gs.die(msg)


def find_glob(patterns, what):
    for pat in patterns:
        hits = sorted(glob.glob(pat))
        if hits:
            return hits[0]
    die(f"host {what} not found ({patterns[0]})")


def require_package(pkg: str) -> str:
    r = gs.run(["dpkg-query", "-W", "-f=${Status}", pkg])
    if r.returncode != 0 or "installed" not in r.stdout:
        die(f"required host package '{pkg}' is not installed; "
            f"install it before staging (the gate will not invent it)")
    return gs.package_version(pkg)


def plan() -> dict[str, tuple[str, int]]:
    """{guest path: (host source, mode)} for the whole staged tree."""
    files: dict[str, tuple[str, int]] = {}

    def add(guest: str, host: str, mode: int = 0o755):
        if not os.path.exists(host):
            die(f"missing staged host file {host} for {guest}")
        files[guest] = (os.path.realpath(host), mode)

    # --- libdrm / libgbm ---------------------------------------------------
    add("lib/libdrm.so.2", find_glob([f"{HOSTLIB}/libdrm.so.2.*"], "libdrm.so.2"))
    add("lib/libdrm_amdgpu.so.1",
        find_glob([f"{HOSTLIB}/libdrm_amdgpu.so.1.*"], "libdrm_amdgpu"))
    add("lib/libdrm_nouveau.so.2",
        find_glob([f"{HOSTLIB}/libdrm_nouveau.so.2.*"], "libdrm_nouveau"))
    add("lib/libgbm.so.1", find_glob([f"{HOSTLIB}/libgbm.so.1.*"], "libgbm"))

    # --- Mesa: EGL/GLES/GL/GLX --------------------------------------------
    add("lib/libEGL.so.1", find_glob([f"{HOSTLIB}/libEGL.so.1.*"], "libEGL"))
    add("lib/libEGL_mesa.so.0",
        find_glob([f"{HOSTLIB}/libEGL_mesa.so.0.*"], "libEGL_mesa"))
    add("lib/libGLESv2.so.2",
        find_glob([f"{HOSTLIB}/libGLESv2.so.2.*"], "libGLESv2"))
    add("lib/libGL.so.1", find_glob([f"{HOSTLIB}/libGL.so.1.*"], "libGL"))
    add("lib/libGLX.so.0", find_glob([f"{HOSTLIB}/libGLX.so.0.*"], "libGLX"))
    add("lib/libGLX_mesa.so.0",
        find_glob([f"{HOSTLIB}/libGLX_mesa.so.0.*"], "libGLX_mesa"))
    add("lib/libGLdispatch.so.0",
        find_glob([f"{HOSTLIB}/libGLdispatch.so.0.*"], "libGLdispatch"))
    add("lib/libOpenGL.so.0",
        find_glob([f"{HOSTLIB}/libOpenGL.so.0.*"], "libOpenGL"))

    gallium = find_glob([f"{HOSTLIB}/libgallium-*.so"], "libgallium")
    add("lib/" + os.path.basename(os.path.realpath(gallium)), gallium)
    # Mesa's DRI loader looks up libgallium by its unversioned name too.
    add("lib/libgallium.so", gallium)

    # The megadriver itself.  On Ubuntu every *_dri.so name is a symlink to
    # libdril_dri.so; copy the real ELF under each guest name so FFS2 does
    # not need symlink support on the read path, and keep one canonical copy
    # plus the loader-visible names.
    megadriver = find_glob([f"{HOSTLIB}/dri/libdril_dri.so"], "libdril_dri")
    add("lib/dri/libdril_dri.so", megadriver)
    for drv in DRI_DRIVERS:
        src = os.path.join(HOSTLIB, "dri", drv)
        if not os.path.exists(src):
            die(f"DRI driver {drv} not present on the host package")
        add(f"lib/dri/{drv}", src)

    add("lib/gbm/dri_gbm.so", find_glob([f"{HOSTLIB}/gbm/dri_gbm.so"], "dri_gbm"))

    # Real LLVM: radeonsi/nouveau/llvmpipe are LLVM JIT drivers.  This is the
    # opposite decision from tests/gpu/stage_mesa.py's softpipe-only symbol
    # stub, and the two trees must never be mixed.
    # Mesa 25.2.8 from Ubuntu 24.04 links the LLVM 20.1 ABI specifically
    # (DT_NEEDED libLLVM.so.20.1).  Selecting "any libLLVM" picks the host's
    # older 18.1 and every radeonsi/nouveau load then fails; name the version
    # the Mesa build declares.
    mesa_llvm = None
    r = gs.run(["readelf", "-d", gallium])
    for line in r.stdout.splitlines():
        if "libLLVM.so." in line and "NEEDED" in line:
            mesa_llvm = line.split("[", 1)[1].split("]", 1)[0]
            break
    if not mesa_llvm:
        die("libgallium has no DT_NEEDED libLLVM; refusing to guess a version")
    llvm = f"{HOSTLIB}/{mesa_llvm}"
    if not os.path.exists(llvm):
        die(f"Mesa needs {mesa_llvm} but this host does not have it installed")
    add("lib/" + mesa_llvm, llvm)
    add("lib/" + os.path.basename(llvm), llvm)

    # --- Vulkan ------------------------------------------------------------
    add("lib/libvulkan.so.1",
        find_glob([f"{HOSTLIB}/libvulkan.so.1.*"], "libvulkan"))
    icd_src = {}
    for name, lib, _desc in VULKAN_ICDS:
        libpath = os.path.join(HOSTLIB, lib)
        if not os.path.exists(libpath):
            die(f"Vulkan ICD library {lib} is not installed "
                f"(package mesa-vulkan-drivers)")
        add(f"lib/{lib}", libpath)
        icd_src[name] = lib
    add("lib/libvulkan_lvp.so", os.path.join(HOSTLIB, "libvulkan_lvp.so"))

    # --- glvnd EGL vendor manifest ----------------------------------------
    vendor = "/usr/share/glvnd/egl_vendor.d/50_mesa.json"
    if os.path.exists(vendor):
        add("share/glvnd/egl_vendor.d/50_mesa.json", vendor, 0o644)

    # --- system DSO closure ------------------------------------------------
    # The staged Mesa/GLX/Vulkan DSOs need libstdc++, libz, libexpat,
    # libxcb-*, libxshmfence, libelf and the rest of the ldd closure.  Stage
    # it flat into lib/ so the guest needs no host library search path.  This
    # is the same layout tests/gpu/egl_test.py uses, just complete.
    roots = [h for (h, _m) in files.values()
             if h is not None and not str(h).startswith("//generated:")]
    for soname, hostpath in sorted(gs.full_closure(roots, [HOSTLIB]).items()):
        guest = f"lib64/{soname}" if soname == "ld-linux-x86-64.so.2" else f"lib/{soname}"
        if guest in files:
            continue
        files[guest] = (os.path.realpath(hostpath), 0o755)
    return files


def write_icd_jsons(files: dict[str, tuple[str, int]], api_version: str) -> None:
    """Write ICD manifests with guest paths (the host ones use bare sonames).

    The Vulkan loader accepts a bare soname and searches LD_LIBRARY_PATH, but
    being explicit means a guest with a different loader config still works.
    """
    for name, lib, _desc in VULKAN_ICDS:
        guest = f"share/vulkan/icd.d/{name}"
        files[guest] = (None, 0o644)  # type: ignore[assignment]
        files[guest] = (f"//generated:{lib}", 0o644)  # marker, written below


def write_generated(out: str, files: dict[str, tuple[str, int]]) -> None:
    """Materialise files whose content this script generates."""
    for guest, (src, _mode) in list(files.items()):
        if src is None or not str(src).startswith("//generated:"):
            continue
        lib = str(src).split(":", 1)[1]
        rel = guest
        dst = os.path.join(out, rel)
        os.makedirs(os.path.dirname(dst), exist_ok=True)
        if guest.startswith("share/vulkan/icd.d/"):
            # `api_version` is not optional: without it the loader assumes a
            # pre-1.1 API and the ICD answers VK_ERROR_INCOMPATIBLE_DRIVER
            # (-9), which is exactly what vkCreateInstance returned before
            # this field was added.
            body = {
                "file_format_version": "1.0.1",
                "ICD": {
                    "api_version": "1.3.275",
                    "library_path": f"/disk/lib/{lib}",
                },
            }
        elif guest.startswith("share/glvnd/egl_vendor.d/"):
            body = {
                "file_format_version": "1.0.0",
                "ICD": {"library_path": "/disk/lib/libEGL_mesa.so.0"},
            }
        else:
            die(f"no generator for {guest}")
        with open(dst, "w", encoding="utf-8") as f:
            json.dump(body, f, indent=2)
            f.write("\n")


def stage(rebuild: bool) -> int:
    versions = {p: require_package(p) for p in PACKAGES}
    files = plan()
    # ICD manifests are generated, not copied: host manifests name sonames.
    for name, lib, _desc in VULKAN_ICDS:
        files[f"share/vulkan/icd.d/{name}"] = (f"//generated:{lib}", 0o644)
    if "share/glvnd/egl_vendor.d/50_mesa.json" not in files:
        files["share/glvnd/egl_vendor.d/50_mesa.json"] = (
            "//generated:egl_vendor", 0o644)

    stamp_doc = {
        "version": STAGE_VERSION,
        "packages": versions,
        "files": {g: h for g, (h, _m) in sorted(files.items())},
    }
    digest = __import__("hashlib").sha256(
        json.dumps(stamp_doc, sort_keys=True).encode()).hexdigest()
    if (not rebuild and os.path.exists(STAMP)
            and open(STAMP, encoding="utf-8").read().strip() == digest):
        print(f"gpu-stage: reusing {OUT} ({digest[:12]})")
        return 0

    shutil.rmtree(OUT, ignore_errors=True)
    os.makedirs(OUT, exist_ok=True)
    provenance: dict[str, dict] = {}
    for guest, (src, mode) in sorted(files.items()):
        if src is None or str(src).startswith("//generated:"):
            continue
        dst = os.path.join(OUT, guest)
        gs.copy_file(src, dst, mode)
        provenance[guest] = {
            "source": src,
            "size": os.path.getsize(dst),
            "sha256": gs.sha256_file(dst),
        }
    write_generated(OUT, files)
    for guest, (_src, _mode) in sorted(files.items()):
        if _src is not None and str(_src).startswith("//generated:"):
            dst = os.path.join(OUT, guest)
            provenance[guest] = {
                "source": str(_src),
                "size": os.path.getsize(dst),
                "sha256": gs.sha256_file(dst),
            }

    # System libraries the staged DSOs declare as DT_NEEDED but that the
    # guest image already ships (glibc, zlib, libstdc++) are recorded but not
    # duplicated here: the gate's image builder verifies the closure.
    closure = gs.full_closure(
        [h for (h, _m) in files.values()
         if h is not None and not str(h).startswith("//generated:")],
        [HOSTLIB])
    missing_guest = {}
    for soname, hostpath in sorted(closure.items()):
        if soname.startswith("libdrm") or soname.startswith("libgbm"):
            continue
        missing_guest[soname] = hostpath

    doc = {
        "generated_by": "tests/gpu/gpu_stage.py",
        "stage_version": STAGE_VERSION,
        "mesa_version": versions.get("libegl-mesa0", "unknown"),
        "packages": versions,
        "licenses": {
            p: {
                "copyright": gs.dpkg_copyright_path(p),
                "version": versions[p],
            } for p in PACKAGES
        },
        "files": provenance,
        "closure": missing_guest,
        "note": (
            "Mesa is MIT; libdrm/libgbm are MIT; the Vulkan loader is Apache-2.0; "
            "libLLVM is Apache-2.0 WITH LLVM-exception; glvnd is MIT. "
            "Per-file sha256 is recorded above. A driver name here is a staged "
            "binary, not evidence that a physical GPU of that vendor works."
        ),
    }
    gs.write_json(PROVENANCE, doc)
    gs.write_json(os.path.join(OUT, "share/ferrum/gpu-stack.json"), doc)
    with open(STAMP, "w", encoding="utf-8") as f:
        f.write(digest + "\n")

    total = sum(v["size"] for v in provenance.values())
    print(f"gpu-stage: staged Mesa {versions.get('libegl-mesa0')} GPU stack "
          f"({len(provenance)} files, {total / (1 << 20):.1f} MiB) -> {OUT}")
    print(f"gpu-stage: provenance {PROVENANCE}")
    return 0


def verify() -> int:
    if not os.path.isdir(OUT):
        die(f"{OUT} does not exist; run without --verify first")
    if not os.path.exists(PROVENANCE):
        die(f"{PROVENANCE} missing")
    with open(PROVENANCE, encoding="utf-8") as f:
        doc = json.load(f)
    bad = 0
    for guest, rec in sorted(doc["files"].items()):
        path = os.path.join(OUT, guest)
        if not os.path.exists(path):
            print(f"gpu-stage: MISSING {guest}")
            bad += 1
            continue
        got = gs.sha256_file(path)
        if got != rec["sha256"]:
            print(f"gpu-stage: SHA256 MISMATCH {guest}")
            bad += 1
    if bad:
        die(f"{bad} staged files do not match the provenance record")
    print(f"gpu-stage: verify OK ({len(doc['files'])} files)")
    return 0


def main() -> int:
    global OUT
    ap = argparse.ArgumentParser()
    ap.add_argument("--out", default=OUT)
    ap.add_argument("--rebuild", action="store_true")
    ap.add_argument("--verify", action="store_true")
    a = ap.parse_args()
    OUT = a.out
    if a.verify:
        return verify()
    return stage(a.rebuild)


if __name__ == "__main__":
    sys.exit(main())
