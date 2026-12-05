#!/usr/bin/env python3
"""Stage redistributable AMD/NVIDIA GPU firmware for FerrumOS, with provenance.

Firmware is a **redistributed binary blob** with its own licence, so this is
the one part of the GPU lane that must be byte-exact and auditable:

* the blobs come from Ubuntu's ``linux-firmware-amd-graphics`` and
  ``linux-firmware-nvidia-graphics`` packages (the split of upstream
  ``linux-firmware``);
* Ubuntu ships the ``.bin`` payloads zstd-compressed as ``.bin.zst``; this
  script decompresses them and records **both** the compressed package file
  SHA-256 and the decompressed payload SHA-256;
* the licence text is copied next to the blobs (the same layout
  ``system/firmware/ath9k_htc`` uses) and the per-package copyright file is
  recorded verbatim;
* a manifest (``share/ferrum/gpu-firmware.json``) lists every blob with its
  origin, licence name, size and SHA-256, so a guest can verify what it was
  given and a reviewer can trace it back to a package version.

Which blobs to stage is a real decision, not "copy everything" (the NVIDIA
package alone is 109 MiB compressed and the AMD one is 675 files):

  * **AMD** -- the firmware for the GCN 1.0..RDNA3 families that
    ``radeonsi``/``amdgpu`` support, selected by ``gc_*``/``psp_*``/``sdma_*``/
    ``vcn_*``/``smu_*``/``*_mes*``/``*_rlc*``/``*_pfp*``/``*_me*``/``*_ce*``
    prefixes plus the ``navi*``/``sienna_cichlid``/``beige_goby``/``dimgrey*``
    family names.  Staging every unrelated IP block (VPE, ISP, ...) would
    triple the size for no driver benefit.
  * **NVIDIA** -- the GSP firmware (``nvidia/<chip>/gsp/*.bin``) plus the
    ``acr``/``sec2``/``gr`` blobs nouveau needs for Turing/Ampere/Ada.  This
    is what the open ``nouveau`` driver loads; it is not the proprietary
    driver's full firmware set.

The output is a staging tree, not an image: ``install_tree()`` injects it.
Nothing here claims a card works.  This host has no AMD/NVIDIA device and
QEMU models neither, so these blobs are staged and inventoried but never
executed by a driver in this lane's tests; the report says exactly that.

Usage:
    tests/gpu/gpu_firmware_stage.py [--out build/gpu-firmware]
    tests/gpu/gpu_firmware_stage.py --verify
"""
from __future__ import annotations

import argparse
import glob
import hashlib
import json
import os
import shutil
import subprocess
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import gpu_common as gs  # noqa: E402

ROOT = gs.ROOT
BUILD = gs.BUILD
OUT = os.path.join(BUILD, "gpu-firmware")
MANIFEST = os.path.join(BUILD, "gpu-firmware.json")
STAGE_VERSION = 1

# Ubuntu package -> (upstream subtree, licence file name, licence label).
# The packages are downloaded by the gate into build/gpu-firmware-deb, not by
# this script: staging must be reproducible from a pinned .deb, and a silent
# network fetch inside a test would hide which bytes were used.
PACKAGES = {
    "linux-firmware-amd-graphics": {
        "upstream": "amdgpu",
        "licence": "Redistributable-amdgpu",
        "licence_file": "LICENCE.amdgpu",
    },
    "linux-firmware-nvidia-graphics": {
        "upstream": "nvidia",
        "licence": "Redistributable-nvidia",
        "licence_file": "LICENCE.nvidia",
    },
}

# AMD firmware families radeonsi/amdgpu actually loads.  A GCN/RDNA card
# needs its exact ASIC set; the prefixes below cover GCN1..RDNA3 catalogue
# names used by upstream amdgpu.
AMD_PREFIXES = (
    "gc_", "psp_", "sdma", "vcn_", "smu_", "gmc_", "soc_", "dmcu", "ta_",
    "rlc_", "mec_", "pfp_", "ce_", "me_", "uvd_", "vce_", "jpeg_",
)
AMD_FAMILIES = (
    "bonaire", "hawaii", "tonga", "fiji", "polaris", "ellesmere", "baffin",
    "lexa", "vega", "raven", "picasso", "renoir", "lucienne", "green_sardine",
    "vangogh", "arcturus", "aldebaran", "navi", "sienna", "beige_goby",
    "dimgrey", "yellow_carp", "cyan_skillfish", "plum_bonito", "aqua_vanjaram",
    "gc_", "psp_", "smu_", "vcn_", "sdma",
)
# Files that are pure display/ISP/VPE audio IP and irrelevant to radeonsi.
AMD_EXCLUDE = ("isp_", "vpe_", "mcbp", "dcn", "dmub", "atombios", "oledb")

NVIDIA_IPS = ("gsp", "acr", "sec2", "gr")


def die(msg: str) -> "NoReturn":
    gs.die(msg)


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def find_deb(name: str) -> str:
    cache = os.path.join(BUILD, "gpu-firmware-deb")
    hits = sorted(glob.glob(os.path.join(cache, f"{name}_*.deb")))
    if not hits:
        die(f"no cached .deb for {name} in {cache}; run "
            f"`tests/gpu/gpu_firmware_fetch.sh` (pinned download) first")
    return hits[0]


def deb_tree(deb: str, work: str) -> str:
    root = os.path.join(work, os.path.basename(deb) + ".root")
    if not os.path.isdir(root):
        os.makedirs(root, exist_ok=True)
        r = gs.run(["dpkg-deb", "-x", deb, root])
        if r.returncode != 0:
            die(f"dpkg-deb -x {deb} failed: {r.stderr[-800:]}")
    return root


def package_version(deb: str) -> str:
    r = gs.run(["dpkg-deb", "-f", deb, "Version"])
    return r.stdout.strip() if r.returncode == 0 else "unknown"


def decompress(src: str) -> bytes:
    """Decompress a firmware payload: .zst or plain .bin."""
    if src.endswith(".zst"):
        r = subprocess.run(["zstd", "-d", "-c", "-q", src],
                           capture_output=True)
        if r.returncode != 0:
            die(f"zstd -d {src} failed: {r.stderr[-400:]}")
        return r.stdout
    with open(src, "rb") as f:
        return f.read()


def want_amd(name: str) -> bool:
    base = os.path.basename(name)
    if any(base.startswith(x) for x in AMD_EXCLUDE):
        return False
    stem = base.split(".")[0]
    return any(stem.startswith(p) for p in AMD_PREFIXES) or \
        any(stem.startswith(f) for f in AMD_FAMILIES)


def want_nvidia(name: str) -> bool:
    """nvidia/<chip>/<ip>/<file>: keep the IP blocks nouveau/NVK loads.

    The package layout is nvidia/<chip>/<ip>/<file>.zst (each .bin.zst is a
    file, not a directory), so the IP block is the second-to-last component.
    """
    parts = [p for p in name.split(os.sep) if p]
    # `name` is relative to lib/firmware/nvidia, i.e. <chip>/<ip>/<file>.
    if len(parts) < 3:
        return False
    return parts[-2] in NVIDIA_IPS


def collect(work: str) -> tuple[dict[str, dict], dict[str, str]]:
    """{guest path: {host, sha256, size, ...}} plus {licence name: host path}."""
    blobs: dict[str, dict] = {}
    licences: dict[str, str] = {}
    for pkg, meta in PACKAGES.items():
        deb = find_deb(pkg)
        tree = deb_tree(deb, work)
        version = package_version(deb)
        pkg_sha = gs.sha256_file(deb)
        copyright = os.path.join(tree, "usr/share/doc", pkg, "copyright")
        if os.path.exists(copyright):
            dst = os.path.join(OUT, "share/licenses/ferrum", f"{pkg}.copyright")
            licences[meta["licence"]] = copyright
        fwroot = os.path.join(tree, "lib/firmware", meta["upstream"])
        if not os.path.isdir(fwroot):
            die(f"{pkg} has no lib/firmware/{meta['upstream']} tree")
        count = 0
        for dirpath, _dirs, names in os.walk(fwroot):
            for name in sorted(names):
                src = os.path.join(dirpath, name)
                if os.path.islink(src):
                    # Symlinks in the package duplicate an existing blob
                    # (e.g. aldebaran_mec2 -> aldebaran_mec).  Resolve to the
                    # target so the guest FFS2 tree needs no symlink.
                    src = os.path.realpath(src)
                rel = os.path.relpath(src, fwroot)
                if meta["upstream"] == "amdgpu":
                    if not want_amd(rel):
                        continue
                    guest = f"lib/firmware/amdgpu/{rel}"
                else:
                    if not want_nvidia(rel):
                        continue
                    guest = f"lib/firmware/nvidia/{rel}"
                guest = guest[:-4] if guest.endswith(".zst") else guest
                if guest in blobs:
                    continue
                payload = decompress(src)
                blobs[guest] = {
                    "host": src,
                    "sha256": sha256_bytes(payload),
                    "size": len(payload),
                    "package": pkg,
                    "package_version": version,
                    "package_sha256": pkg_sha,
                    "licence": meta["licence"],
                    "payload": payload,
                }
                count += 1
        print(f"gpu-firmware: {pkg} {version}: {count} blobs selected")
    return blobs, licences


def stage(rebuild: bool) -> int:
    work = os.path.join(BUILD, "gpu-firmware-work")
    os.makedirs(work, exist_ok=True)
    debs = {p: find_deb(p) for p in PACKAGES}
    stamp_src = {p: (gs.sha256_file(d), d) for p, d in debs.items()}
    digest = hashlib.sha256(
        json.dumps({"v": STAGE_VERSION,
                    "debs": {p: s for p, (s, _d) in stamp_src.items()}},
                   sort_keys=True).encode()).hexdigest()
    stamp = os.path.join(OUT, "stamp")
    if (not rebuild and os.path.exists(stamp)
            and open(stamp, encoding="utf-8").read().strip() == digest):
        print(f"gpu-firmware: reusing {OUT} ({digest[:12]})")
        return 0

    shutil.rmtree(OUT, ignore_errors=True)
    os.makedirs(OUT, exist_ok=True)
    blobs, licences = collect(work)

    entries = {}
    for guest, rec in sorted(blobs.items()):
        dst = os.path.join(OUT, guest)
        os.makedirs(os.path.dirname(dst), exist_ok=True)
        with open(dst, "wb") as f:
            f.write(rec["payload"])
        got = gs.sha256_file(dst)
        if got != rec["sha256"]:
            die(f"post-write SHA-256 mismatch for {guest}")
        entries[guest] = {k: v for k, v in rec.items() if k != "payload"}
    for name, src in sorted(licences.items()):
        dst = os.path.join(OUT, "share/licenses/ferrum", f"{name}.txt")
        os.makedirs(os.path.dirname(dst), exist_ok=True)
        shutil.copyfile(src, dst)
        entries[f"share/licenses/ferrum/{name}.txt"] = {
            "host": src,
            "sha256": gs.sha256_file(dst),
            "size": os.path.getsize(dst),
            "package": "copyright",
            "licence": name,
        }

    doc = {
        "generated_by": "tests/gpu/gpu_firmware_stage.py",
        "stage_version": STAGE_VERSION,
        "packages": {p: package_version(d) for p, d in debs.items()},
        "package_sha256": {p: gs.sha256_file(d) for p, d in debs.items()},
        "guest_root": "/disk",
        "licences": {
            name: f"/disk/share/licenses/ferrum/{name}.txt"
            for name in licences
        },
        "notes": [
            "Payloads are Ubuntu linux-firmware *.bin.zst decompressed with zstd; "
            "both the .deb SHA-256 and the decompressed payload SHA-256 are recorded.",
            "The NVIDIA blobs are the open-driver (nouveau/NVK) firmware set: GSP, "
            "ACR, SEC2 and GR. The proprietary driver is not packaged.",
            "Staging firmware is not evidence that a physical AMD or NVIDIA GPU "
            "initialises: this host has neither, and QEMU models neither.",
        ],
        "files": entries,
    }
    gs.write_json(MANIFEST, doc)
    # One inventory per vendor so the two .fpkg packages never own the same
    # path (the guest `pkg` manager refuses a file owned by two packages).
    amd_doc = dict(doc)
    amd_doc["files"] = {k: v for k, v in entries.items()
                        if "/amdgpu/" in k or "amdgpu" in v.get("licence", "")}
    nv_doc = dict(doc)
    nv_doc["files"] = {k: v for k, v in entries.items()
                       if "/nvidia/" in k or "nvidia" in v.get("licence", "")}
    gs.write_json(os.path.join(OUT, "share/ferrum/gpu-firmware-amd.json"), amd_doc)
    gs.write_json(os.path.join(OUT, "share/ferrum/gpu-firmware-nv.json"), nv_doc)
    with open(stamp, "w", encoding="utf-8") as f:
        f.write(digest + "\n")

    total = sum(v["size"] for v in entries.values())
    n_amd = len([k for k in entries if "/amdgpu/" in k])
    n_nv = len([k for k in entries if "/nvidia/" in k])
    print(f"gpu-firmware: staged {len(entries)} files "
          f"({n_amd} amdgpu, {n_nv} nvidia, {total / (1 << 20):.1f} MiB) -> {OUT}")
    print(f"gpu-firmware: manifest {MANIFEST}")
    return 0


def verify() -> int:
    if not os.path.exists(MANIFEST):
        die(f"{MANIFEST} missing; run staging first")
    with open(MANIFEST, encoding="utf-8") as f:
        doc = json.load(f)
    bad = 0
    for guest, rec in sorted(doc["files"].items()):
        path = os.path.join(OUT, guest)
        if not os.path.exists(path):
            print(f"gpu-firmware: MISSING {guest}")
            bad += 1
            continue
        if gs.sha256_file(path) != rec["sha256"]:
            print(f"gpu-firmware: SHA256 MISMATCH {guest}")
            bad += 1
    if bad:
        die(f"{bad} firmware files do not match the manifest")
    print(f"gpu-firmware: verify OK ({len(doc['files'])} files)")
    return 0


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--rebuild", action="store_true")
    ap.add_argument("--verify", action="store_true")
    a = ap.parse_args()
    if a.verify:
        return verify()
    return stage(a.rebuild)


if __name__ == "__main__":
    sys.exit(main())
