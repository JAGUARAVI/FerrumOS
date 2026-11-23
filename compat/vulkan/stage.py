#!/usr/bin/env python3
"""Stage the host Vulkan loader + lavapipe closure for a FerrumOS guest.

The output tree maps one-to-one onto guest paths under ``/disk``:

    bin/vkprobe                              dynamic Linux-ABI probe
    lib/libc.so.6                            guest glibc
    lib64/ld-linux-x86-64.so.2               guest dynamic loader
    usr/lib/x86_64-linux-gnu/*.so*           loader + lavapipe + ldd closure
    vulkan/lvp_icd.json                      ICD manifest with guest paths
    usr/share/vulkan/icd.d/lvp_icd.json      same manifest, loader default dir

This is a host-side staging tool.  It does not claim Vulkan support: the
probe only proves that the real loader can discover and open lavapipe inside
the guest.

The staging directory is cached by a hash of the closure metadata, the probe
source and the ICD manifest, so the 190 MiB copy is only rebuilt when one of
those inputs changes.
"""
from __future__ import annotations

import hashlib
import json
import os
import shutil
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
DEFAULT_OUT = os.path.join(ROOT, "build", "vulkan-root")
PROBE_SRC = os.path.join(ROOT, "tests", "vulkan", "vkprobe.c")
COMPUTE_SRC = os.path.join(ROOT, "tests", "vulkan", "vkcompute.c")
SPV_GEN = os.path.join(ROOT, "tests", "vulkan", "spirv_compute.py")
SEED_A = 0x12345678
SEED_B = 0x9E3779B9
HOST_LIBDIR = "/usr/lib/x86_64-linux-gnu"
GUEST_LIBDIR = "usr/lib/x86_64-linux-gnu"
GUEST_ICD = "/disk/vulkan/lvp_icd.json"


def die(msg: str) -> "NoReturn":
    print(f"vulkan-stage: {msg}", file=sys.stderr)
    raise SystemExit(1)


def find_libvulkan() -> str:
    for cand in (
        os.path.join(HOST_LIBDIR, "libvulkan.so.1"),
        "/lib/x86_64-linux-gnu/libvulkan.so.1",
        os.path.join(HOST_LIBDIR, "libvulkan.so"),
    ):
        if os.path.exists(cand):
            return cand
    die("host Vulkan loader (libvulkan.so.1) not found; install libvulkan1")


def find_lavapipe() -> str:
    for cand in (
        os.path.join(HOST_LIBDIR, "libvulkan_lvp.so"),
        "/lib/x86_64-linux-gnu/libvulkan_lvp.so",
    ):
        if os.path.exists(cand):
            return cand
    die("host lavapipe ICD (libvulkan_lvp.so) not found; install mesa-vulkan-drivers")


def find_icd_json() -> str:
    for cand in (
        "/usr/share/vulkan/icd.d/lvp_icd.json",
        "/etc/vulkan/icd.d/lvp_icd.json",
    ):
        if os.path.exists(cand):
            return cand
    die("host lvp_icd.json not found; install mesa-vulkan-drivers")


def ldd(path: str) -> list[str]:
    r = subprocess.run(["ldd", path], capture_output=True, text=True)
    if r.returncode != 0:
        die(f"ldd failed for {path}: {r.stderr.strip()}")
    out = []
    for line in r.stdout.splitlines():
        line = line.strip()
        if not line:
            continue
        if "=>" in line:
            target = line.split("=>", 1)[1].split("(", 1)[0].strip()
        else:
            target = line.split("(", 1)[0].strip()
        if not target or target == "not found":
            die(f"unresolved dependency in {path}: {line}")
        if target.startswith("/") and os.path.exists(target):
            # Keep the SONAME path exactly as ldd reports it.  It is usually a
            # symlink (libz.so.1 -> libz.so.1.3); the loader asks for the
            # SONAME, so copying under the real basename would break it.
            out.append(target)
    return out


def closure() -> dict[str, str]:
    """Return SONAME basename -> source path for the loader/ICD closure."""
    starts = [find_libvulkan(), find_lavapipe()]
    seen: dict[str, str] = {}
    todo = [(p, os.path.basename(p)) for p in starts]
    while todo:
        p, name = todo.pop()
        if name in seen:
            continue
        seen[name] = p
        for dep in ldd(p):
            todo.append((dep, os.path.basename(dep)))
    return seen


def main() -> int:
    out = DEFAULT_OUT
    if len(sys.argv) > 1:
        if sys.argv[1] in ("-h", "--help"):
            print("usage: stage.py [OUTDIR]")
            return 0
        out = os.path.abspath(sys.argv[1])
    if not os.path.exists(PROBE_SRC):
        die(f"probe source missing: {PROBE_SRC}")

    libs = closure()
    loader = os.path.basename(find_libvulkan())
    if loader not in libs:
        die(f"loader {loader} missing from closure")
    icd_src = find_icd_json()
    with open(icd_src, "rb") as f:
        icd_bytes = f.read()
    with open(PROBE_SRC, "rb") as f:
        probe_bytes = f.read()
    with open(COMPUTE_SRC, "rb") as f:
        compute_bytes = f.read()
    with open(SPV_GEN, "rb") as f:
        spv_gen_bytes = f.read()
    gcc_version = subprocess.run(["gcc", "--version"], capture_output=True, text=True).stdout

    h = hashlib.sha256()
    h.update(probe_bytes)
    h.update(compute_bytes)
    h.update(spv_gen_bytes)
    h.update(f"seeds:{SEED_A:#x}:{SEED_B:#x}".encode())
    h.update(gcc_version.encode())
    h.update(icd_bytes)
    for name in sorted(libs):
        p = libs[name]
        st = os.stat(p)
        h.update(f"{name}|{p}|{st.st_size}|{st.st_mtime_ns}\n".encode())
    digest = h.hexdigest()

    hash_path = os.path.join(out, "hash")
    if os.path.exists(hash_path):
        try:
            with open(hash_path, "r", encoding="utf-8") as f:
                if f.read().strip() == digest:
                    print(f"vulkan-stage: cached {out} ({len(libs)} libraries)")
                    return 0
        except OSError:
            pass

    if os.path.isdir(out):
        shutil.rmtree(out)
    for d in ("bin", "lib", "lib64", GUEST_LIBDIR, "vulkan",
              "usr/share/vulkan/icd.d"):
        os.makedirs(os.path.join(out, d), exist_ok=True)

    for name, src in sorted(libs.items()):
        if name == "ld-linux-x86-64.so.2":
            dst = os.path.join(out, "lib64", name)
        elif name == "libc.so.6":
            dst = os.path.join(out, "lib", name)
        else:
            dst = os.path.join(out, GUEST_LIBDIR, name)
        shutil.copyfile(src, dst)
        os.chmod(dst, 0o755)

    icd = json.loads(icd_bytes)
    icd["ICD"]["library_path"] = f"/disk/{GUEST_LIBDIR}/libvulkan_lvp.so"
    manifest = json.dumps(icd, indent=4, sort_keys=True) + "\n"
    for rel in ("vulkan/lvp_icd.json", "usr/share/vulkan/icd.d/lvp_icd.json"):
        with open(os.path.join(out, rel), "w", encoding="utf-8") as f:
            f.write(manifest)

    probe = os.path.join(out, "bin", "vkprobe")
    r = subprocess.run(["gcc", "-O2", "-Wall", "-Wextra", "-o", probe,
                        PROBE_SRC, "-lvulkan"], capture_output=True, text=True)
    if r.returncode != 0:
        die(f"probe build failed:\n{r.stdout}{r.stderr}")

    compute = os.path.join(out, "bin", "vkcompute")
    r = subprocess.run(["gcc", "-O2", "-Wall", "-Wextra", "-o", compute,
                        COMPUTE_SRC, "-lvulkan"], capture_output=True, text=True)
    if r.returncode != 0:
        die(f"compute probe build failed:\n{r.stdout}{r.stderr}")

    for name, seed, local_size in (
        ("compute_a.spv", SEED_A, 64),
        ("compute_b.spv", SEED_B, 32),
    ):
        r = subprocess.run([sys.executable, SPV_GEN, "--seed", hex(seed),
                            "--local-size", str(local_size),
                            "--out", os.path.join(out, "vulkan", name)],
                           capture_output=True, text=True)
        if r.returncode != 0:
            die(f"SPIR-V generation failed ({name}):\n{r.stdout}{r.stderr}")

    with open(hash_path, "w", encoding="utf-8") as f:
        f.write(digest + "\n")

    total = 0
    for dirpath, _dirnames, filenames in os.walk(out):
        for name in filenames:
            total += os.path.getsize(os.path.join(dirpath, name))
    print(f"vulkan-stage: staged {out} ({len(libs)} libraries, "
          f"{total / 1048576:.1f} MiB)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
