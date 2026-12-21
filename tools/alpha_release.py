#!/usr/bin/env python3
"""Assemble the FerrumOS alpha QEMU release assets.

This script is deliberately separate from the build and test harness: it never
runs a QEMU test and it never treats a missing image as success.  The release
gate is `make test`, the subsystem suites and `make verify`; this tool only
packages images that already exist or that it can build with `make`.

Default output (build/release/<tag>/):

  ferrum-0.1.4-bios.img.xz
  ferrum-0.1.4-uefi.img.xz
  ferrum-0.1.4-full.img.xz
  ferrum-0.1.4-packages.tar.xz
  ferrum-0.1.4-host-tools.tar.xz
  ferrum-0.1.4-toolchain.tar.xz
  ferrum-0.1.4-sdk.tar.xz
  SHA256SUMS
  RELEASE-NOTES.md
  README-alpha.md

The full image is the all-in-one product image built by tools/full_image.py:
base FFS2 + native desktop + SDDM autostart + Hyprland, Sway, GNOME Shell 46,
Plasma 5.27, end-4/QuickShell, X11/Xwayland and real Firefox 160.0.1 with
FFmpeg decoders.  It is a single BIOS+UEFI hybrid disk.  The lean base
BIOS/UEFI images remain for serial tests and recovery.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
import shutil
import subprocess
import sys
import tarfile
import tempfile
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
BUILD = os.path.join(ROOT, "build")
DEFAULT_DIST = os.path.join(BUILD, "release")
# GitHub release assets are limited to 2 GiB each.  Keep a little headroom for
# the HTTP/API overhead and reject an oversized compressed image before upload.
GITHUB_ASSET_LIMIT = 2 * 1024 * 1024 * 1024 - (8 * 1024 * 1024)
BIOS = os.path.join(BUILD, "ferrum-bios.img")
UEFI = os.path.join(BUILD, "ferrum-uefi.img")
FFS2 = os.path.join(BUILD, "ffs2.img")
DESKTOP_FFS2 = os.path.join(BUILD, "desktop-ffs2.img")
DESKTOP_IMG = os.path.join(BUILD, "ferrum-desktop-test.img")
FIREFOX = os.path.join(BUILD, "ferrum-firefox-alpha.img")
COMBINED_IMG = os.path.join(BUILD, "ferrum-desktop-firefox.img")
FULL_IMG = os.path.join(BUILD, "ferrum-full-bios.img")
FULL_IMG_UEFI = os.path.join(BUILD, "ferrum-full-uefi.img")
HOSTFS = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
WAYLAND_NATIVE = os.path.join(BUILD, "diskbin", "wayland-native")
FERRIUM_DESKTOP = os.path.join(BUILD, "diskbin", "ferrum-desktop")
STAGE1 = os.path.join(BUILD, "stage1.bin")
STAGE2 = os.path.join(BUILD, "stage2.bin")
KERNEL_BIN = os.path.join(BUILD, "kernel.bin")
EFI_FAT = os.path.join(BUILD, "efi-fat.img")
MKDISK = os.path.join(ROOT, "tools", "mkdisk.py")
FIX_LAYOUT = os.path.join(ROOT, "tests", "net", "fix_layout.py")
# Single source of truth for the release identity.  Every filename, manifest
# version, repo base and default tag derives from these two strings; before
# this they were spelled out by hand in ~20 places and a bump could silently
# leave stale ones behind (the 0.1.0 -> 0.1.1 bump hit exactly that).
RELEASE_VERSION = "0.1.4"
RELEASE_TAG = f"v{RELEASE_VERSION}"
RELEASE_TITLE = f"FerrumOS {RELEASE_VERSION} — full desktop alpha"
RELEASE_BASE = f"ferrum-{RELEASE_VERSION}"
RELEASE_PREFIX = f"ferrum-{RELEASE_VERSION}-"

ALPHA_REPO = os.path.join(BUILD, "alpha-repo")
MKPKG = os.path.join(ROOT, "tools", "mkpkg.py")
MKPKGINDEX = os.path.join(ROOT, "tools", "mkpkgindex.py")
WL_CLIENT_NATIVE = os.path.join(BUILD, "diskbin", "wlclient-native")
# In-guest compiler/runtime volumes (Clang/LLVM, Python, Node, rustc).  The
# boot image is deliberately separate from the 1.4 GiB FFS2 so it can be
# rebuilt and attached to a second AHCI port.  The toolchain boot image must
# be built from a kernel whose initrd was produced with `mkinitrd --no-dbus`
# (the Node builtin volume mounts at /usr); `make test-toolchain` is the gate
# that proves the supplied set is coherent.
TOOLCHAIN_BOOT = os.path.join(BUILD, "toolchain-boot.img")
TOOLCHAIN_FS = os.path.join(BUILD, "toolchain-ffs2.img")
TOOLCHAIN_NODE = os.path.join(BUILD, "toolchain-node.img")
TOOLCHAIN_BUILDER = os.path.join(ROOT, "tools", "toolchain", "build_image.py")
SDK_DIR = os.path.join(ROOT, "tools", "ferrum-sdk")


def log(msg: str) -> None:
    print(f"alpha-release: {msg}", flush=True)


def die(msg: str) -> "NoReturn":
    print(f"alpha-release: error: {msg}", file=sys.stderr, flush=True)
    raise SystemExit(1)


def run(cmd: list[str], *, dry_run: bool = False, capture: bool = False) -> str:
    if dry_run:
        log("would run: " + " ".join(cmd))
        return ""
    log("run: " + " ".join(cmd))
    r = subprocess.run(cmd, cwd=ROOT, text=True,
                       capture_output=capture, check=False)
    if r.returncode != 0:
        if capture:
            sys.stderr.write(r.stdout or "")
            sys.stderr.write(r.stderr or "")
        die(f"command failed ({r.returncode}): {' '.join(cmd)}")
    return (r.stdout or "") if capture else ""


def require_file(path: str, why: str) -> None:
    if not os.path.isfile(path):
        die(f"missing {path} ({why})")


def sha256_file(path: str) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(8 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def git_commit() -> str:
    try:
        r = subprocess.run(["git", "rev-parse", "HEAD"], cwd=ROOT,
                           text=True, capture_output=True, check=False)
        if r.returncode == 0:
            return r.stdout.strip()
    except OSError:
        pass
    return "unknown"


def check_clean(allow_dirty: bool) -> None:
    try:
        r = subprocess.run(["git", "status", "--porcelain",
                            "--untracked-files=no"], cwd=ROOT,
                           text=True, capture_output=True, check=False)
    except OSError as e:
        die(f"git not available: {e}")
    if r.returncode != 0:
        die("git status failed: " + (r.stderr or "").strip())
    dirty = [ln for ln in r.stdout.splitlines() if ln.strip()]
    if dirty and not allow_dirty:
        die("tracked files are modified; commit or pass --allow-dirty:\n  "
            + "\n  ".join(dirty[:12]))


def human_size(n: int) -> str:
    for unit in ("B", "KiB", "MiB", "GiB"):
        if n < 1024 or unit == "GiB":
            return f"{n:.1f} {unit}" if unit != "B" else f"{n} B"
        n /= 1024.0
    return f"{n:.1f} GiB"


def compress_xz(src: str, dst: str, level: int, dry_run: bool) -> None:
    # Keep the uncompressed image for the next run and let the operator
    # delete it.  -T0 uses every core; the write goes to a temporary file so
    # an interrupted run never leaves a half-written asset behind.
    if os.path.exists(dst):
        os.unlink(dst)
    tmp = dst + ".part"
    if dry_run:
        log(f"would write {dst} from {src}")
        return
    with open(tmp, "wb") as out:
        r = subprocess.run(["xz", "-T0", f"-{level}", "-c", src],
                           cwd=ROOT, stdout=out, stderr=subprocess.PIPE,
                           check=False)
    if r.returncode != 0:
        try:
            os.unlink(tmp)
        except OSError:
            pass
        die(f"xz failed: {r.stderr.decode('utf-8', 'replace')}")
    os.replace(tmp, dst)
    size = os.path.getsize(dst)
    if size > GITHUB_ASSET_LIMIT:
        die(f"{os.path.basename(dst)} is {human_size(size)}, over the "
            f"GitHub asset limit; use a smaller test image or split it")
    log(f"{os.path.basename(dst)}: {human_size(size)} "
        f"(from {human_size(os.path.getsize(src))})")


def build_base(dry_run: bool, jobs: int | None) -> None:
    j = str(jobs or os.cpu_count() or 1)
    run(["make", "-j" + j], dry_run=dry_run)
    run(["make", "build/diskbin/wayland", "build/diskbin/wayland-native",
         "build/diskbin/wlclient-native", "build/diskbin/ferrum-desktop"],
        dry_run=dry_run)
    run(["make", "hostfs", "ffs2-tools"], dry_run=dry_run)
    require_file(BIOS, "base BIOS image")
    require_file(UEFI, "base UEFI image")


def build_desktop(dry_run: bool) -> str:
    """Build the test-desktop image from the base FFS2 image.

    This is the same injection the desktop QMP tests use: the base system plus
    `/bin/wayland-native` and `/bin/ferrum-desktop`.  It is not covered by
    `make verify` and is not a separate product image.
    """
    for p, why in (
        (FFS2, "base FFS2 image"),
        (WAYLAND_NATIVE, "run make build/diskbin/wayland-native"),
        (FERRIUM_DESKTOP, "run make build/diskbin/ferrum-desktop"),
        (HOSTFS, "run make hostfs"),
        (STAGE1, "BIOS stage1"),
        (STAGE2, "BIOS stage2"),
        (KERNEL_BIN, "kernel binary"),
        (EFI_FAT, "FAT32 ESP image"),
    ):
        require_file(p, why)
    if dry_run:
        log(f"would build {DESKTOP_IMG} from {FFS2} + desktop binaries")
        return DESKTOP_IMG
    shutil.copyfile(FFS2, DESKTOP_FFS2)
    run([HOSTFS, "--image", DESKTOP_FFS2,
         "--put", WAYLAND_NATIVE, "/bin/wayland-native",
         "--put", FERRIUM_DESKTOP, "/bin/ferrum-desktop"])
    run([sys.executable, MKDISK,
         "--stage1", STAGE1, "--stage2", STAGE2,
         "--kernel", KERNEL_BIN, "--efi", EFI_FAT,
         "--fs", DESKTOP_FFS2, "--out", DESKTOP_IMG, "--size-mb", "512"])
    run([sys.executable, FIX_LAYOUT,
         "--image", DESKTOP_IMG, "--kernel", KERNEL_BIN,
         "--esp", EFI_FAT, "--size-mb", "512"])
    require_file(DESKTOP_IMG, "desktop test image")
    return DESKTOP_IMG


# Directories the Firefox window image needs in addition to make_image.py's
# bundle, host closure, NSS profile, fonts and page fixture.
XKB_TREE = "/usr/share/X11/xkb"
MIME_TREE = "/usr/share/mime"
GCONV_DIR = "/usr/lib/x86_64-linux-gnu/gconv"
SCHEMAS = "/usr/share/glib-2.0/schemas/gschemas.compiled"
XKB_KEYMAP = os.path.join(ROOT, "tests", "gtk", "fixtures", "us.xkb")
MOZ_LAUNCH_SRC = os.path.join(ROOT, "tests", "firefox", "moz_launch.c")
MOZ_LAUNCH = os.path.join(BUILD, "diskbin", "moz-launch")
SANDBOX_STATUS_SRC = os.path.join(ROOT, "tests", "firefox", "sandbox_status.c")
SANDBOX_STATUS = os.path.join(BUILD, "diskbin", "sandbox-status")


def firefox_extras(dry_run: bool) -> list[tuple[str, str]]:
    """Return (host, guest) pairs that make Firefox work on the desktop image.

    This is the same set tests/firefox/window_image.py injects, minus the
    compositor: the combined image ships the native desktop's own
    `/bin/wayland-native` instead of duplicating the Linux-ABI
    `/bin/wayland-shipped`.
    """
    for p, why in ((MOZ_LAUNCH_SRC, "Firefox launcher source"),
                   (SANDBOX_STATUS_SRC, "sandbox-status source"),
                   (XKB_KEYMAP, "tests/gtk/fixtures/us.xkb")):
        if not os.path.exists(p):
            die(f"missing {p} ({why})")
    for root in (XKB_TREE, MIME_TREE, GCONV_DIR):
        if not os.path.isdir(root):
            die(f"missing {root}; install xkb-data, shared-mime-info and "
                "libglib2.0-0 to build the combined image")
    if not os.path.isfile(SCHEMAS):
        die(f"missing {SCHEMAS}; install libglib2.0-0")
    if dry_run:
        return []
    os.makedirs(os.path.dirname(MOZ_LAUNCH), exist_ok=True)
    for src, out in ((MOZ_LAUNCH_SRC, MOZ_LAUNCH),
                     (SANDBOX_STATUS_SRC, SANDBOX_STATUS)):
        if (os.path.exists(out)
                and os.path.getmtime(out) >= os.path.getmtime(src)):
            continue
        run(["gcc", "-O2", "-Wall", "-Wextra", "-static", "-no-pie",
             src, "-o", out])
    files: list[tuple[str, str]] = [
        (MOZ_LAUNCH, "/bin/moz-launch"),
        (SANDBOX_STATUS, "/bin/sandbox-status"),
        (os.path.join(ROOT, "tests", "firefox", "window-page.html"),
         "/window-page.html"),
        (XKB_KEYMAP, "/share/xkb/us.xkb"),
        (SCHEMAS, "/share/glib-2.0/schemas/gschemas.compiled"),
    ]
    for root, guest_root in ((XKB_TREE, "/share/X11/xkb"),
                             (MIME_TREE, "/share/mime")):
        for dirpath, _dirs, names in os.walk(root):
            for name in names:
                src = os.path.join(dirpath, name)
                rel = os.path.relpath(src, root)
                files.append((src, guest_root + "/" + rel.replace(os.sep, "/")))
    for name in sorted(os.listdir(GCONV_DIR)):
        src = os.path.join(GCONV_DIR, name)
        if os.path.isfile(src):
            files.append((src, "/lib/gconv/" + name))
    return files


def build_combined(dry_run: bool) -> str:
    """Build the combined desktop + Firefox image.

    Firefox needs a ~490 MiB bundle plus its host closure, so it does not fit
    the 512 MiB base image.  This variant uses the same 2 GiB sparse FFS2
    builder as the window image and injects the native desktop binaries too
    (`wayland-native`, `ferrum-desktop`) alongside Firefox; the desktop then
    launches the real browser from its Firefox entry.  It replaces the two
    separate test images in the release asset set.
    """
    bundle = os.path.join(ROOT, "compat", "firefox", "cache", "firefox",
                          "firefox-bin")
    if not os.path.isfile(bundle):
        die("no pinned Firefox bundle at compat/firefox/cache/firefox; "
            "run compat/firefox/fetch.sh and stage-libs.py, or pass "
            "--skip-firefox")
    for p, why in (
        (os.path.join(BUILD, "diskbin", "wayland-native"),
         "run make build/diskbin/wayland-native"),
        (os.path.join(BUILD, "diskbin", "ferrum-desktop"),
         "run make build/diskbin/ferrum-desktop"),
    ):
        require_file(p, why)
    out = COMBINED_IMG
    if dry_run:
        log(f"would build {out} from the 2 GiB FFS2 builder + desktop + Firefox")
        return out
    code = (
        "import sys;"
        f"sys.path.insert(0, {os.path.join(ROOT, 'tests', 'firefox')!r});"
        "import window_image;"
        f"print(window_image.ensure_image(out={out!r}, rebuild=True, "
        "with_desktop=True, with_firefox_compositor=False))"
    )
    run([sys.executable, "-c", code])
    require_file(out, "combined desktop+Firefox image")
    return out


def build_full(dry_run: bool) -> str:
    """Return the all-in-one full desktop image (BIOS+UEFI hybrid)."""
    script = os.path.join(ROOT, "tools", "full_image.py")
    require_file(FFS2, "run make")
    require_file(os.path.join(BUILD, "ferrum-desktop-firefox.img"),
                 "run tests/firefox/window_image.py with_desktop=True")
    for d, why in (
        (os.path.join(BUILD, "packages"),
         "run tests/desktop/de_packages.py --hyprland --gnome"),
        (os.path.join(BUILD, "quickshell-packages"),
         "run tests/desktop/quickshell_pkg.py"),
    ):
        if not os.path.isdir(d):
            die(f"missing package directory {d} ({why})")
    if not os.path.isfile(FULL_IMG) or not os.path.isfile(FULL_IMG_UEFI):
        if dry_run:
            log(f"would build {FULL_IMG} and {FULL_IMG_UEFI} with {script}")
            return FULL_IMG
        cmd = [sys.executable, script]
        if os.path.isdir(os.path.join(BUILD, "full-root", "root")):
            cmd.append("--reuse-staging")
        run(cmd)
    require_file(FULL_IMG, "full BIOS/UEFI hybrid image")
    require_file(FULL_IMG_UEFI, "full UEFI image (same hybrid bytes)")
    return FULL_IMG


def build_firefox(dry_run: bool) -> str:
    bundle = os.path.join(ROOT, "compat", "firefox", "cache", "firefox",
                          "firefox-bin")
    if not os.path.isfile(bundle):
        die("no pinned Firefox bundle at compat/firefox/cache/firefox; "
            "run compat/firefox/fetch.sh and stage-libs.py, or pass "
            "--skip-firefox")
    out = FIREFOX
    code = (
        "import sys;"
        f"sys.path.insert(0, {os.path.join(ROOT, 'tests', 'firefox')!r});"
        "import window_image;"
        f"print(window_image.ensure_image(out={out!r}, rebuild=True))"
    )
    if dry_run:
        log(f"would build {out} from the Firefox bundle + host closure")
        return out
    run([sys.executable, "-c", code])
    require_file(out, "Firefox window test image")
    return out


def build_alpha_repo(dry_run: bool) -> str:
    """Build the optional Wayland/desktop `.fpkg` repository.

    The package payloads are the same native binaries the desktop test image
    uses.  The v2 index is unsigned (no signing implementation exists); the
    tarball is integrity metadata, not an authenticity or remote-repo claim.
    """
    for p, why in (
        (MKPKG, "packaging tools"),
        (MKPKGINDEX, "packaging tools"),
        (WAYLAND_NATIVE, "run make build/diskbin/wayland-native"),
        (WL_CLIENT_NATIVE, "run make build/diskbin/wlclient-native"),
        (FERRIUM_DESKTOP, "run make build/diskbin/ferrum-desktop"),
    ):
        require_file(p, why)
    if dry_run:
        log(f"would build the unsigned .fpkg repository in {ALPHA_REPO}")
        return ALPHA_REPO

    shutil.rmtree(ALPHA_REPO, ignore_errors=True)
    stage_w = os.path.join(ALPHA_REPO, "stage-wayland", "bin")
    stage_d = os.path.join(ALPHA_REPO, "stage-desktop", "bin")
    os.makedirs(stage_w, exist_ok=True)
    os.makedirs(stage_d, exist_ok=True)
    shutil.copy2(WAYLAND_NATIVE, os.path.join(stage_w, "wayland-native"))
    shutil.copy2(WL_CLIENT_NATIVE, os.path.join(stage_w, "wlclient-native"))
    shutil.copy2(FERRIUM_DESKTOP, os.path.join(stage_d, "ferrum-desktop"))
    for d in (stage_w, stage_d):
        for name in os.listdir(d):
            os.chmod(os.path.join(d, name), 0o755)

    epoch = 1764547200
    manifests = {
        "wayland": {
            "name": "ferrum-wayland",
            "version": RELEASE_VERSION,
            "description": "Native wl_shm/xdg-shell compositor and client",
            "license": "MIT",
            "maintainer": "FerrumOS authors",
            "provides": ["ferrum-wayland", "wayland"],
            "source_date_epoch": epoch,
        },
        "desktop": {
            "name": "ferrum-desktop",
            "version": RELEASE_VERSION,
            "description": "Ferrum Nocturne native desktop shell",
            "license": "MIT",
            "maintainer": "FerrumOS authors",
            "depends": ["ferrum-wayland"],
            "provides": ["ferrum-desktop"],
            "source_date_epoch": epoch,
        },
    }
    for stem, doc in manifests.items():
        with open(os.path.join(ALPHA_REPO, stem + ".json"), "w") as f:
            json.dump(doc, f, indent=1, sort_keys=True)
            f.write("\n")

    run([sys.executable, MKPKG,
         "--root", os.path.join(ALPHA_REPO, "stage-wayland"),
         "--manifest", os.path.join(ALPHA_REPO, "wayland.json"),
         "--out", os.path.join(ALPHA_REPO, f"ferrum-wayland-{RELEASE_VERSION}-x86_64.fpkg")])
    run([sys.executable, MKPKG,
         "--root", os.path.join(ALPHA_REPO, "stage-desktop"),
         "--manifest", os.path.join(ALPHA_REPO, "desktop.json"),
         "--out", os.path.join(ALPHA_REPO, f"ferrum-desktop-{RELEASE_VERSION}-x86_64.fpkg")])
    run([sys.executable, MKPKGINDEX,
         "--dir", ALPHA_REPO,
         "--repo-name", "ferrum-alpha",
         "--channel", "alpha",
         "--base", RELEASE_BASE,
         "--generated", "2026-11-25T00:00:00Z",
         "--strict", "--require-canonical"])

    shutil.rmtree(os.path.join(ALPHA_REPO, "stage-wayland"), ignore_errors=True)
    shutil.rmtree(os.path.join(ALPHA_REPO, "stage-desktop"), ignore_errors=True)
    for stem in manifests:
        try:
            os.unlink(os.path.join(ALPHA_REPO, stem + ".json"))
        except OSError:
            pass
    names = sorted(
        n for n in os.listdir(ALPHA_REPO)
        if n.endswith((".fpkg", ".meta.json")) or n == "index.json"
    )
    rows = [f"{sha256_file(os.path.join(ALPHA_REPO, n))}  {n}" for n in names]
    with open(os.path.join(ALPHA_REPO, "SHA256SUMS"), "w") as f:
        f.write("\n".join(rows) + "\n")
    log(f"alpha package repo: {len(names)} files, "
        f"{human_size(os.path.getsize(os.path.join(ALPHA_REPO, 'index.json')))} index")
    return ALPHA_REPO


def build_toolchain(dry_run: bool, boot: str | None, fs: str | None,
                    node: str | None) -> tuple[str, str, str]:
    """Return the three toolchain volume paths, building them if needed.

    The builder writes the boot image from the current `build/kernel.bin`.
    A release boot image must use a no-D-Bus initrd (the Node support volume
    mounts at /usr); pass `--toolchain-boot` for an image built by the
    toolchain lane, or rebuild the kernel with `mkinitrd --no-dbus` first.
    `make test-toolchain` is the release gate that proves the set.
    """
    boot = boot or TOOLCHAIN_BOOT
    fs = fs or TOOLCHAIN_FS
    node = node or TOOLCHAIN_NODE
    missing = [p for p in (boot, fs, node) if not os.path.isfile(p)]
    if missing:
        if dry_run:
            log("would build the toolchain volumes with " + TOOLCHAIN_BUILDER)
            return boot, fs, node
        require_file(TOOLCHAIN_BUILDER, "toolchain image builder")
        log("toolchain volumes missing; building " + TOOLCHAIN_BUILDER)
        run([sys.executable, TOOLCHAIN_BUILDER,
             "--out", boot, "--fs-out", fs, "--size-mb", "1536"])
        if node != TOOLCHAIN_NODE and os.path.isfile(TOOLCHAIN_NODE):
            shutil.copy2(TOOLCHAIN_NODE, node)
    for p, why in ((boot, "toolchain boot image"),
                   (fs, "toolchain FFS2 volume"),
                   (node, "Node support FFS2 volume")):
        require_file(p, why)
    return boot, fs, node


def build_sdk(dry_run: bool) -> str:
    """Stage the self-contained native SDK (drivers, sysroot, musl/libc++).

    The SDK tree is relocatable: the drivers resolve `sysroot`, `lib`, `rust`
    and `build` relative to their own directory.  The stage keeps that layout
    and drops only object/intermediate directories.
    """
    need = [os.path.join(SDK_DIR, "sysroot"),
            os.path.join(SDK_DIR, "lib"),
            os.path.join(SDK_DIR, "build", "musl"),
            os.path.join(SDK_DIR, "build", "cxx"),
            os.path.join(SDK_DIR, "build", "libferrum.rlib")]
    for p in need:
        if not os.path.exists(p):
            die(f"missing SDK artifact {p}; run `make sdk sdk-musl`")
    if dry_run:
        log("would stage the native SDK tarball")
        return ""
    tmp = tempfile.mkdtemp(prefix="ferrum-sdk-stage-")
    stage = os.path.join(tmp, "ferrum-sdk")
    os.makedirs(stage)
    for name in ("ferrum-cc", "ferrum-c++", "ferrum-rustc",
                 "ferrum-cc.py", "ferrum-rustc.py", "elfguard.py",
                 "install.sh", "build-libs.sh", "lib", "rust", "sysroot"):
        src = os.path.join(SDK_DIR, name)
        if not os.path.exists(src):
            shutil.rmtree(tmp, ignore_errors=True)
            die(f"missing SDK file {src}")
        dst = os.path.join(stage, name)
        if os.path.isdir(src):
            shutil.copytree(src, dst)
        else:
            shutil.copy2(src, dst)
    os.makedirs(os.path.join(stage, "build"))
    for name in ("libferrum.rlib", "libferrumc.a", "libferrumcxx.a"):
        src = os.path.join(SDK_DIR, "build", name)
        if not os.path.exists(src):
            shutil.rmtree(tmp, ignore_errors=True)
            die(f"missing SDK runtime {src}")
        shutil.copy2(src, os.path.join(stage, "build", name))
    # Keep the installable musl/libc++ runtime only.  The source and object
    # trees are host build intermediates (and build.log is 36 MiB of text);
    # shipping them would bloat the asset without making it more usable.
    for sub, names in (("musl", ("libc.a", "include")),
                       ("cxx", ("libc++.a", "libc++abi.a", "libunwind.a",
                                "include"))):
        dst_dir = os.path.join(stage, "build", sub)
        os.makedirs(dst_dir)
        for name in names:
            src = os.path.join(SDK_DIR, "build", sub, name)
            if not os.path.exists(src):
                shutil.rmtree(tmp, ignore_errors=True)
                die(f"missing SDK runtime {src}")
            dst = os.path.join(dst_dir, name)
            if os.path.isdir(src):
                shutil.copytree(src, dst)
            else:
                shutil.copy2(src, dst)
    with open(os.path.join(stage, "README.md"), "w") as f:
        f.write(
            "# FerrumOS native SDK\n\n"
            "This is the relocatable host-side native-ABI toolchain.\n\n"
            "  ./ferrum-cc hello.c -o hello\n"
            "  ./ferrum-c++ hello.cpp -o hello\n"
            "  ./ferrum-rustc hello.rs -o hello\n\n"
            "Every output is a static native FerrumOS ET_EXEC at\n"
            "0x10000400000: no interpreter, no shared libraries and no Linux\n"
            "syscalls.  `sysroot/` is the small C/C++ subset; `build/musl`\n"
            "and `build/cxx` are the full ISO C11/POSIX and libc++ runtime.\n"
            "Set `FERRUM_SYSROOT` to override the sysroot.  The guest-side\n"
            "TinyCC and the Clang/LLVM/Python/Node/rustc volumes are separate\n"
            "assets (see RELEASE-NOTES.md).\n")
    log(f"staged SDK at {stage} ({human_size(_tree_size(stage))})")
    return stage


def _tree_size(root: str) -> int:
    total = 0
    for base, _dirs, files in os.walk(root):
        for name in files:
            try:
                total += os.path.getsize(os.path.join(base, name))
            except OSError:
                pass
    return total


def write_tar_xz(dst: str, entries: list[tuple[str, str]], dry_run: bool) -> None:
    """entries: (host_path_or_dir, arcname).  Deterministic metadata."""
    if dry_run:
        log(f"would write {dst} with {len(entries)} entries")
        return
    tmp = dst + ".part"
    skip = {os.path.abspath(dst), os.path.abspath(tmp)}
    with tarfile.open(tmp, "w:xz", preset=6) as tf:
        for host, arc in entries:
            def add(path: str, name: str) -> None:
                if os.path.abspath(path) in skip:
                    return
                ti = tf.gettarinfo(path, arcname=name)
                ti.uid = 0
                ti.gid = 0
                ti.uname = "root"
                ti.gname = "root"
                ti.mtime = 0
                if ti.isdir():
                    tf.addfile(ti)
                elif ti.isfile():
                    with open(path, "rb") as f:
                        tf.addfile(ti, f)
                else:
                    # Symlinks are meaningful for host tools only; preserve
                    # them rather than silently dereferencing.
                    tf.addfile(ti)
            if os.path.isdir(host):
                for base, dirs, files in os.walk(host):
                    dirs.sort()
                    rel = os.path.relpath(base, host)
                    name = arc if rel == "." else arc + "/" + rel.replace(os.sep, "/")
                    add(base, name)
                    for f in sorted(files):
                        add(os.path.join(base, f), name + "/" + f)
            else:
                add(host, arc)
    os.replace(tmp, dst)
    log(f"{os.path.basename(dst)}: {human_size(os.path.getsize(dst))}")


def write_notes(path: str, tag: str, assets: list[tuple[str, str]],
                tests: str | None, commit: str) -> None:
    lines = [
        f"# FerrumOS {tag} — full desktop alpha",
        "",
        f"Source commit: `{commit}`.",
        "",
        "This is a **public alpha** of FerrumOS, a from-scratch x86_64",
        "operating system. It boots under QEMU BIOS and UEFI with a native",
        "freestanding userland, the native ABI, a Linux ABI compatibility layer,",
        "a native Wayland desktop/compositor, a native browser and a native",
        "package manager. It is not a Linux distribution and does not use a Linux",
        "VM.",
        "",
        "The README, media provenance, performance charts and",
        "`/bin/larp`/`/bin/status` ship alongside the images: a headline claim",
        "should have a gate, a log or a QMP capture behind it.",
        "",
        "## Assets",
        "",
    ]
    for name, desc in assets:
        lines.append(f"- `{name}` — {desc}")
    lines += [
        "",
        "The BIOS and UEFI images have **identical SHA-256**.  That is by",
        "design, not a packaging bug: each is the same hybrid disk carrying",
        "both an MBR stage1/stage2 loader and a FAT32 ESP, built from the same",
        "inputs by the same deterministic command (`Makefile`, the two image",
        "rules).  Download one; you do not need both.",
    ]
    lines += [
        "",
        "## New in 0.1.4",
        "",
        "- **All-in-one full desktop image** (`ferrum-0.1.4-full.img.xz`): one",
        "  BIOS+UEFI hybrid disk that boots straight into the packaged",
        "  SDDM-class Breeze greeter (`/etc/sddm.enabled`).  It includes the",
        "  native Ferrum Nocturne desktop, Hyprland 0.42/Aquamarine, Sway 1.9 +",
        "  GTK3 session, GNOME Shell 46/Mutter, KDE Plasma 5.27, end-4",
        "  (illogical-impulse) QuickShell 0.3.2, X11 via Xwayland, real Firefox",
        "  160.0.1 with FFmpeg H.264/AAC/VP8/VP9/AV1 decoders, Mesa",
        "  softpipe/virgl, libpam, D-Bus, ALSA/PulseAudio, GTK3/GTK4, Qt6 and",
        "  the native apps.  The greeter lists all 8 installed sessions; the",
        "  full-image smoke run verified PAM login into the native desktop,",
        "  Hyprland and X11 sessions plus `loginctl` (BIOS/QEMU TCG).",
        "- **Single clean login account**: the release image removes the auth",
        "  test fixtures (`expired`/`pwexpired`/`blocked`/`newuser`) and keeps",
        "  `root` + `ferrum`; the alpha document password for `ferrum` is",
        "  `ferrum` (change it after first login).",
        "- **SDDM/display-manager fixes**: packaged SDDM now creates the",
        "  per-user `/run/user/<uid>` and `/run/hypr` runtime directories for",
        "  Hyprland/end-4 before dropping privileges; the session launcher",
        "  rebases a compositor's relative `--socket=NAME` onto the per-login",
        "  runtime directory.  QuickShell's host libpam copy is isolated under",
        "  `/disk/lib/host` so the native libpam/PAM stack remains authoritative.",
        "- **Firefox**: the pinned real Firefox 160.0.1 window loads external",
        "  `https://example.com/` over TLS 1.3/ALPN h2; the in-tree FFmpeg",
        "  libavcodec DSOs add H.264/AAC/VP8/VP9/AV1 decoders and a local",
        "  H.264/AAC MP4 plays in the window.  YouTube playback is **not**",
        "  claimed: YouTube returned its server-side sign-in/bot gate for this",
        "  host IP.",
        "- **X11 helpers** (`x11-launch`/`x11-wm`/`x11-probe` + dash) are",
        "  installed in the full image so the Ferrum X11 session is selectable",
        "  and was verified through the SDDM login path.",
        "- **Packaging**: the unsigned package repository carries the DE/Plasma/",
        "  GNOME/Hyprland/SDDM packages and the Qt6/QuickShell/end-4 packages;",
        "  index validation accepts FERRPKG2's 255-byte path components.",
        "",
        "## What is in this build",
        "",
        "- Native shell, coreutils-style tools, **edit** TUI editor and pager,",
        "  plus native `chmod`/`chown`/`ln`/`stat`/`du` VFS tools.",
        "- Native Wayland desktop with launcher, panel, terminal, browser and the",
        "  opt-in master/stack tiling mode (`--tiling`).",
        "- Native libpam-compatible ABI (`libpam.so.0` + real modules) and a",
        "  graphical login manager: greeter -> PAM -> kernel/logind session ->",
        "  desktop -> logout.  The full image autostarts the packaged SDDM",
        "  Breeze greeter; the lean base keeps `dm`/`sddm` opt-in so the serial",
        "  root shell remains the recovery console.",
        "- Native D-Bus broker with `.service` activation, Properties,",
        "  ObjectManager, notifications and logind; a real libdbus-1 client",
        "  interoperates over AF_UNIX.",
        "- ALSA `/dev/snd` UAPI with a real `libasound.so.2` client path and HDA",
        "  playback/mixer, plus the native `/dev/audio` mixer.",
        "- DRM render node, virtio-gpu UAPI, Mesa softpipe EGL/GLES2, GBM/KMS",
        "  scanout and a wl_shm compositor client.",
        "- Native four-pane Settings GUI (System/Network/Appearance/About) and the",
        "  `settings` CLI backed by the same store/native 102/103; no settings",
        "  daemon or security boundary.",
        "- Boot DHCP via `netd`, native `SYS_NETCTL`/`SYS_HOSTNAME` and the",
        "  `/disk/etc/ferrum/settings.conf` store.",
        "- Native browser with in-tree Boa JavaScript; no Blink/WebKit/GTK.",
        "- Linux ABI: static/dynamic glibc, pthreads, namespaces, seccomp,",
        "  signals, PTY, auth/setuid, sockets and epoll.  The syscall table is",
        "  audited through Linux 7.3: 386 entries, 348 dispatched, 38 documented",
        "  ENOSYS (`sys_ni_syscall`/config-out/new gaps); `/proc/<pid>/auxv`,",
        "  personality, oom_score_adj and comm plus the DRM/input/net/cache",
        "  `/sys` topology are live.",
        "- Native IPv4/IPv6 stack, DHCP, DNS, TCP/UDP, e1000/e1000e/virtio-net/",
        "  RTL8139 and bounded network-control ABI.",
        "- Bounded two-NIC table and software 802.1Q VLANs (8), per-interface",
        "  DHCP/ARP/NDP/routing and `net ifaces/show/route` + `vlan` commands.",
        "- e1000e uses one shared MSI-X notification vector with a polled fallback",
        "  and IPv4 TCP/UDP checksum offload; no per-queue/TSO/RSS/hardware-VLAN/",
        "  IPv6-offload claim.",
        "- AR9271/ath9k_htc **M0** firmware/HTC/WMI scaffold only; it does not",
        "  associate or register a usable WiFi interface and is hardware-blocked.",
        "- FFS2 with COW metadata, snapshots, permissions and hostfs/fsck tools.",
        "- NTFS read-only M1 (`$MFT`, attribute lists, runlists, index records,",
        "  dirty-volume warning) and exFAT read/write M1, both checked against",
        "  host `ntfs-3g`/`exfatprogs` oracles.",
        "- The Firefox payload is an **alpha test image**, not a browser-parity",
        "  claim: the real Firefox 160.0.1 binary runs through the Linux ABI in",
        "  a non-headless Wayland window.  The about:blank window runs the Linux",
        "  content sandbox at level 3 (`Seccomp: 2`, `NoNewPrivs: 1`); the local",
        "  `file:///disk/window-page.html` fixture paints its three-colour page",
        "  through the e10s path; the network-window gate uses a loopback",
        "  HTTP/HTTPS test CA; manual probes loaded external",
        "  `https://example.com/` over TLS 1.3/ALPN h2; FFmpeg libavcodec DSOs",
        "  decode a local H.264/AAC MP4.  There is **no YouTube playback claim**",
        "  (YouTube returned its server-side sign-in/bot gate for this host IP),",
        "  no general external-site/render-parity claim, no input/IME claim and",
        "  no Zen/WebKit/Chrome or GPU-sandbox claim.  GPU sandbox/process remain",
        "  disabled.  The asset is not the lean base image.",
        "",
        "## Evidence and limits",
        "",
        tests or ("The release was assembled from a tree whose test evidence is "
                  "recorded in docs/AGENT_LEDGER.md. A test that was not run is "
                  "not evidence."),
        "",
        "Known limits: QEMU/TCG and QEMU/KVM evidence only; no physical-hardware",
        "validation;",
        "AR9271 WiFi is a hardware-blocked M0 (no association or usable netdev);",
        "software 802.1Q supports two NICs/8 VLANs; no bridging/bonding/QinQ/",
        "hardware VLAN offload;",
        "the edit TUI is one-buffer nano-compatible (no syntax highlighting/",
        "mouse/atomic save); cp does not preserve mode/owner/times and less/find",
        "are bounded;",
        "e1000e has one shared MSI-X notification vector and IPv4 TCP/UDP checksum",
        "offload only, with no per-queue/TSO/RSS/IPv6-offload claim; no",
        "DRM-atomic/vblank/layer-shell; Mesa is softpipe/virgl in QEMU (no",
        "physical GPU or hardware DRM/GBM/EGL desktop parity claim);",
        "Hyprland, Sway, GNOME Shell, Plasma and end-4/QuickShell are nested",
        "bounded sessions on the native wl_shm compositor, not Weston/KWin/",
        "Mutter desktop parity; no physical-hardware validation;",
        "Weston is not included in the full image: its",
        "`wl_shm_pool.resize` uses `mremap` on MAP_SHARED memfd pages, which",
        "the Linux ABI rejects; the stale Weston descriptor is removed from the",
        "release image;",
        "the Firefox window-input and general external-site gates are not",
        "claimed; YouTube playback is blocked by YouTube's server-side bot gate",
        "on the tested host IP; no Firefox/Zen/WebKit/Chrome render parity;",
        "the Firefox audio output backend remains a test configuration;",
        "no physical-hardware validation.",
        "",
        "### Firefox window rendering",
        "",
        "The real Firefox 160.0.1 window renders the external",
        "`https://example.com/` page over TLS 1.3/ALPN h2 (QMP-evidenced",
        "pixels) and plays a local H.264/AAC MP4 with the in-tree FFmpeg",
        "decoders.  The local three-colour fixture also paints under the real",
        "e10s content sandbox.  The pointer/keyboard page-input stage is still",
        "red and the full browser-parity and YouTube playback claims are",
        "explicitly absent.",
        "",
        "## Boot",
        "",
        "The full all-in-one desktop image boots into the SDDM-class greeter:",
        "",
        "```",
        "qemu-system-x86_64 -M q35 -accel tcg -cpu max -m 2048 \\",
        f"  -drive file={RELEASE_PREFIX}full.img,format=raw,if=virtio \\",
        "  -nic user,model=e1000 -device virtio-gpu-pci -device virtio-tablet-pci",
        "```",
        "",
        "The base BIOS/UEFI images are lean serial-console images:",
        "",
        "```",
        "qemu-system-x86_64 -M q35 -accel tcg -cpu max -m 2048 \\",
        f"  -drive file={RELEASE_PREFIX}bios.img,format=raw,if=ide",
        "```",
        "",
        "UEFI needs OVMF (`OVMF_CODE.4m.fd`/`OVMF_VARS.4m.fd`); the full image is",
        "a BIOS+UEFI hybrid disk.  The `ferrum` account's documented alpha",
        "password is `ferrum`; change it before exposing the machine.",
        "",
        "## Starting the desktop",
        "",
        "The full image starts its display manager automatically.  The base",
        "image boots to the text console; add a display and start the native",
        "desktop on demand:",
        "",
        "```",
        "qemu-system-x86_64 -M q35 -accel tcg -cpu max -m 2048 \\",
        f"  -drive file={RELEASE_PREFIX}bios.img,format=raw,if=ide \\",
        "  -device virtio-gpu-pci -device virtio-tablet-pci -display gtk",
        "```",
        "",
        "Then, at the `ferrum:/#` prompt:",
        "",
        "```",
        "gui                      # compositor + desktop shell",
        "```",
        "",
        "The persisted layout options are unchanged:",
        "",
        "```",
        "tiling on                # next session starts in master/stack",
        "tiling off               # next session floating (default)",
        "tiling status            # show the stored value",
        "gui --tiling             # one-session override",
        "```",
        "",
        "`tiling`, `settings desktop tiling on|off` and the Settings app's",
        "Appearance pane all write the same `desktop.tiling` key in",
        "`/disk/etc/ferrum/settings.conf`.  See docs/DESKTOP.md.",
        "",
        "## Graphical login",
        "",
        "The full image boots the packaged SDDM-class Breeze greeter from",
        "`/etc/sddm.enabled`.  It authenticates through native libpam/pam_unix",
        "against the FFS2 shadow database, creates a kernel session and logind",
        "record, and starts the chosen installed session.  The session chooser",
        "lists Ferrum Desktop (native), Hyprland, Sway, GNOME, Plasma, end-4,",
        "Ferrum GTK and Ferrum X11; the lean base image keeps `dm`/`sddm` opt-in",
        "so the serial root shell remains the recovery console.  Logout",
        "returns to a fresh greeter.  `ferrum-session list` shows installed",
        "sessions.",
        "",
        "## In-guest toolchain",
        "",
        f"`{RELEASE_PREFIX}toolchain.tar.xz` contains `boot.img`, `ffs2.img`,",
        "`node.img` and a README.  The boot image uses a no-D-Bus initrd so the",
        "Node support volume can mount at `/usr`.  Attach `ffs2.img` and",
        "`node.img` as separate AHCI disks, then at the shell:",
        "",
        "```",
        "mount ffs2 ahci1:0 /disk",
        "mount ffs2 ahci2:0 /usr ro",
        "/disk/tc/wrap/clang --version",
        "/disk/tc/wrap/python3 --version",
        "/disk/tc/wrap/node --version",
        "/disk/tc/wrap/rustc --version",
        "```",
        "",
        "The exact QEMU command is in the tarball README.  `make test-toolchain`",
        "compiles and runs C, C++17, LLVM IR, Python, Node and Rust from the",
        "guest shell; it is the release gate for this asset.",
        "",
        "## Native SDK",
        "",
        f"`{RELEASE_PREFIX}sdk.tar.xz` is relocatable: `ferrum-cc`, `ferrum-c++`,",
        "`ferrum-rustc`, `sysroot/`, the musl/libc++ runtime and `elfguard.py`.",
        "Every output is a static native FerrumOS `ET_EXEC` at `0x10000400000`",
        "with no interpreter, no shared libraries and no Linux syscall.  See",
        "`docs/TOOLCHAIN.md` and the tarball README.",
        "",
        "## Packages",
        "",
        f"`{RELEASE_PREFIX}packages.tar.xz` is the unsigned local `.fpkg` repository",
        "(index plus SHA-256 sidecars).  `pkg repo add`, `pkg search` and",
        "`pkg install` consume it; the repository is local and trusted, not a",
        "signature/HTTPS distribution channel.  See `docs/PACKAGING.md`.",
        "",
        "## SHA-256",
        "",
        "Verify every asset with `sha256sum -c SHA256SUMS`.",
        "",
    ]
    with open(path, "w") as f:
        f.write("\n".join(lines))


def write_readme(path: str, tag: str, commit: str) -> None:
    with open(path, "w") as f:
        f.write(f"""# FerrumOS {tag}

Source commit: `{commit}`.

This directory contains the release assets. Start with `RELEASE-NOTES.md` and
verify `SHA256SUMS` before booting. `ferrum-{RELEASE_VERSION}-full.img.xz` is
the all-in-one desktop image (SDDM autostart with native desktop, Hyprland,
Sway, GNOME, Plasma, end-4, X11 and Firefox); the base BIOS/UEFI images are
the lean serial-console/recovery system. Use QEMU; this is not a
physical-hardware release.

The repository is the source of truth. `docs/AGENT_LEDGER.md` records which
tests were actually run, and `docs/BUILDING.md` explains how to rebuild.
""")


def publish(tag: str, title: str, notes: str, dist: str,
            assets: list[str], dry_run: bool,
            verify_downloads: bool = False) -> None:
    cmd = ["gh", "release", "create", tag, "--prerelease",
           "--title", title, "--notes-file", notes]
    if dry_run:
        cmd.append("--draft")
    cmd += assets
    run(cmd, dry_run=dry_run)
    if dry_run:
        return
    out = run(["gh", "release", "view", tag, "--json",
               "url,isPrerelease,assets"], capture=True)
    try:
        data = json.loads(out)
    except ValueError:
        die("gh release view did not return JSON: " + out.strip()[:200])
    if not data.get("isPrerelease"):
        die("release is not marked as a pre-release")
    expected = {os.path.basename(p): os.path.getsize(p) for p in assets}
    remote = {a.get("name"): a for a in data.get("assets", [])}
    missing = sorted(set(expected) - set(remote))
    if missing:
        die("release is missing assets: " + ", ".join(missing))
    for name, size in expected.items():
        a = remote[name]
        if int(a.get("size", -1)) != size:
            die(f"release asset {name} size {a.get('size')} != local {size}")
        digest = a.get("digest")
        if digest and str(digest).startswith("sha256:"):
            local = sha256_file(os.path.join(dist, name))
            if digest.split(":", 1)[1].lower() != local:
                die(f"release asset {name} digest mismatch")
    log(f"published and verified {len(expected)} assets: {data.get('url')}")
    if not verify_downloads:
        return
    tmp = tempfile.mkdtemp(prefix="ferrum-release-verify-")
    try:
        run(["gh", "release", "download", tag, "--dir", tmp])
        sums = os.path.join(tmp, "SHA256SUMS")
        require_file(sums, "downloaded SHA256SUMS")
        checked = 0
        with open(sums) as f:
            for line in f:
                line = line.strip()
                if not line:
                    continue
                digest, name = line.split(None, 1)
                name = name.lstrip("*")
                p = os.path.join(tmp, name)
                require_file(p, "downloaded release asset")
                if sha256_file(p) != digest:
                    die(f"downloaded asset hash mismatch: {name}")
                checked += 1
        log(f"re-download verified {checked} hash entries")
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--tag", default=RELEASE_TAG)
    ap.add_argument("--title", default=RELEASE_TITLE)
    ap.add_argument("--dist", default=None)
    ap.add_argument("--jobs", type=int, default=None)
    ap.add_argument("--xz-level", type=int, default=6)
    ap.add_argument("--skip-build", action="store_true")
    ap.add_argument("--skip-desktop", action="store_true")
    ap.add_argument("--skip-full", action="store_true",
                    help="do not include the all-in-one full desktop image")
    ap.add_argument("--legacy-images", action="store_true",
                    help="also build/upload the older combined desktop+Firefox image")
    ap.add_argument("--skip-firefox", action="store_true")
    ap.add_argument("--skip-packages", action="store_true")
    ap.add_argument("--skip-host-tools", action="store_true")
    ap.add_argument("--skip-toolchain", action="store_true",
                    help="do not bundle the in-guest Clang/Python/Node/rustc volumes")
    ap.add_argument("--reuse-toolchain", default=None,
                    help="bundle this existing toolchain tar.xz instead of rebuilding it")
    ap.add_argument("--skip-sdk", action="store_true",
                    help="do not bundle the native SDK tarball")
    ap.add_argument("--toolchain-boot", default=None,
                    help="prebuilt toolchain boot image (no-D-Bus initrd)")
    ap.add_argument("--toolchain-fs", default=None,
                    help="prebuilt toolchain FFS2 volume")
    ap.add_argument("--toolchain-node", default=None,
                    help="prebuilt Node support FFS2 volume")
    ap.add_argument("--packages", default=None,
                    help="directory of .fpkg files plus index.json")
    ap.add_argument("--tests", default=None,
                    help="path to a text file summarising the final gates")
    ap.add_argument("--publish", action="store_true")
    ap.add_argument("--verify-downloads", action="store_true",
                    help="re-download the published assets and check SHA256SUMS")
    ap.add_argument("--dry-run", action="store_true")
    ap.add_argument("--allow-dirty", action="store_true",
                    help="allow tracked modifications (not for a public release)")
    a = ap.parse_args()

    if not a.dry_run:
        check_clean(a.allow_dirty)
    commit = git_commit()
    dist = a.dist or os.path.join(DEFAULT_DIST, a.tag)
    if not a.dry_run:
        os.makedirs(dist, exist_ok=True)
    log(f"tag={a.tag} commit={commit} dist={dist}")

    if not a.skip_build:
        build_base(a.dry_run, a.jobs)
    require_file(BIOS, "base BIOS image")
    require_file(UEFI, "base UEFI image")
    full = None
    desktop = None
    firefox = None
    if not a.skip_full:
        full = build_full(a.dry_run)
    if a.legacy_images:
        if not a.skip_firefox:
            firefox = build_combined(a.dry_run)
        elif not a.skip_desktop:
            desktop = build_desktop(a.dry_run)

    assets: list[tuple[str, str]] = []

    def add_image(src: str, name: str, desc: str) -> str:
        dst = os.path.join(dist, name)
        compress_xz(src, dst, a.xz_level, a.dry_run)
        assets.append((name, desc))
        return dst

    add_image(BIOS, RELEASE_PREFIX + "bios.img.xz",
              "base system, BIOS boot (q35, TCG)")
    add_image(UEFI, RELEASE_PREFIX + "uefi.img.xz",
              "base system, UEFI boot (OVMF)")
    if full:
        add_image(full, RELEASE_PREFIX + "full.img.xz",
                  "all-in-one desktop: SDDM autostart + native desktop, Hyprland, "
                  "Sway/GTK, GNOME Shell 46, Plasma 5.27, end-4/QuickShell, X11, "
                  "Firefox 160.0.1 (BIOS+UEFI hybrid, 2.1 GiB raw)")
    if firefox:
        add_image(firefox, RELEASE_PREFIX + "test-desktop-firefox.img.xz",
                  "2 GiB desktop + real Firefox 160.0.1 (test image)")
    elif desktop:
        add_image(desktop, RELEASE_PREFIX + "test-desktop.img.xz",
                  "base + Wayland compositor/desktop (test image)")

    if a.packages:
        pdir = os.path.abspath(a.packages)
        if not os.path.isdir(pdir):
            die(f"packages directory missing: {pdir}")
    elif not a.skip_packages:
        pdir = build_alpha_repo(a.dry_run)
    else:
        pdir = None
    if pdir:
        pkg_name = RELEASE_PREFIX + "packages.tar.xz"
        pkg_dst = os.path.join(dist, pkg_name)
        write_tar_xz(pkg_dst, [(pdir, RELEASE_PREFIX + "packages")],
                     a.dry_run)
        assets.append((pkg_name,
                       "optional .fpkg packages and index"))

    if not a.skip_host_tools:
        tools = []
        if os.path.isfile(HOSTFS):
            tools.append((HOSTFS, "hostfs"))
        for name in ("ffs2-read", "ffs2-write", "fsck.ffs2"):
            p = os.path.join(ROOT, "ffs2", "target", "release", name)
            if os.path.isfile(p):
                tools.append((p, name))
        if tools:
            tmp = tempfile.mkdtemp(prefix="ferrum-alpha-tools-")
            stage = os.path.join(tmp, "host-tools")
            os.makedirs(stage)
            for src, name in tools:
                shutil.copy2(src, os.path.join(stage, name))
            readme = os.path.join(stage, "README.txt")
            with open(readme, "w") as f:
                f.write("FerrumOS host tools (Linux x86_64).\n"
                        "hostfs: inspect/edit raw FFS2 images.\n"
                        "ffs2-read/ffs2-write/fsck.ffs2: host FFS2 core.\n")
            tools_name = RELEASE_PREFIX + "host-tools.tar.xz"
            tools_dst = os.path.join(dist, tools_name)
            write_tar_xz(tools_dst, [(stage, "ferrum-host-tools")], a.dry_run)
            assets.append((tools_name,
                           "hostfs + FFS2 host tools"))
            shutil.rmtree(tmp, ignore_errors=True)
        else:
            log("host tools not built; skipping host-tools asset")

    if a.reuse_toolchain:
        require_file(a.reuse_toolchain, "reused toolchain asset")
        tc_name = RELEASE_PREFIX + "toolchain.tar.xz"
        tc_dst = os.path.join(dist, tc_name)
        if os.path.abspath(a.reuse_toolchain) != os.path.abspath(tc_dst):
            shutil.copy2(a.reuse_toolchain, tc_dst)
        assets.append((tc_name,
                       "in-guest Clang/LLVM, Python, Node and rustc volumes"))
        log(f"reused toolchain asset {a.reuse_toolchain}")
    elif not a.skip_toolchain:
        boot, tc_fs, tc_node = build_toolchain(
            a.dry_run, a.toolchain_boot, a.toolchain_fs, a.toolchain_node)
        tc_tmp = tempfile.mkdtemp(prefix="ferrum-toolchain-stage-")
        tc_readme = os.path.join(tc_tmp, "README.md")
        with open(tc_readme, "w") as f:
            f.write(
                "# FerrumOS in-guest toolchain volumes\n\n"
                "Attach `ffs2.img` as the data disk (second AHCI port) and\n"
                "`node.img` as the Node support volume at /usr.  The boot image\n"
                "already contains a no-D-Bus initrd so /usr is empty for the\n"
                "Node mount.  Boot with:\n\n"
                "  qemu-system-x86_64 -M q35 -accel kvm -cpu host -m 4096 \\\n"
                "    -drive file=boot.img,format=raw,if=ide \\\n"
                "    -drive file=ffs2.img,format=raw,if=none,id=tc \\\n"
                "    -device ahci,id=ahci1 -device ide-hd,drive=tc,bus=ahci1.0 \\\n"
                "    -drive file=node.img,format=raw,if=none,id=nd \\\n"
                "    -device ahci,id=ahci2 -device ide-hd,drive=nd,bus=ahci2.0\n\n"
                "At the shell mount them (`mount ffs2 ahci1:0 /disk`,\n"
                "`mount ffs2 ahci2:0 /usr ro`) and run `/disk/tc/wrap/clang`,\n"
                "`python3`, `node` or `rustc`.  The full gate is\n"
                "`make test-toolchain`.\n")
        tc_name = RELEASE_PREFIX + "toolchain.tar.xz"
        tc_dst = os.path.join(dist, tc_name)
        write_tar_xz(tc_dst, [
            (boot, "toolchain/boot.img"),
            (tc_fs, "toolchain/ffs2.img"),
            (tc_node, "toolchain/node.img"),
            (tc_readme, "toolchain/README.md"),
        ], a.dry_run)
        assets.append((tc_name,
                       "in-guest Clang/LLVM, Python, Node and rustc volumes"))
        shutil.rmtree(tc_tmp, ignore_errors=True)

    if not a.skip_sdk:
        sdk_stage = build_sdk(a.dry_run)
        if sdk_stage:
            sdk_name = RELEASE_PREFIX + "sdk.tar.xz"
            sdk_dst = os.path.join(dist, sdk_name)
            write_tar_xz(sdk_dst, [(sdk_stage, "ferrum-sdk")], a.dry_run)
            assets.append((sdk_name,
                           "native C/C++/Rust SDK + musl/libc++ runtime"))
            shutil.rmtree(os.path.dirname(sdk_stage), ignore_errors=True)

    notes = os.path.join(dist, "RELEASE-NOTES.md")
    readme = os.path.join(dist, "README-alpha.md")
    tests_text = None
    if a.tests:
        with open(a.tests) as f:
            tests_text = f.read().strip()
    if not a.dry_run:
        write_notes(notes, a.tag, assets, tests_text, commit)
        write_readme(readme, a.tag, commit)

    sums = os.path.join(dist, "SHA256SUMS")
    if not a.dry_run:
        rows = []
        for name, _ in assets:
            p = os.path.join(dist, name)
            require_file(p, "release asset")
            rows.append(f"{sha256_file(p)}  {name}")
        for p in (notes, readme):
            require_file(p, "release document")
            rows.append(f"{sha256_file(p)}  {os.path.basename(p)}")
        with open(sums, "w") as f:
            f.write("\n".join(sorted(rows)) + "\n")
        log("SHA256SUMS:\n" + "\n".join(sorted(rows)))

    upload = [os.path.join(dist, n) for n, _ in assets]
    upload += [notes, readme, sums]
    if a.publish:
        publish(a.tag, a.title, notes, dist, upload, a.dry_run,
                a.verify_downloads)
    else:
        log("not publishing; pass --publish after the release gate passes")
        log("assets: " + ", ".join(os.path.basename(p) for p in upload))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
