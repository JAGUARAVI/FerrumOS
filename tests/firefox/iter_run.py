#!/usr/bin/env python3
"""Fast local iteration helper for the Firefox window/page stages.

`make test-firefox-window-page` rebuilds the 2 GiB image (1476 injected files)
before every run.  While iterating on the *kernel* or on the launcher binary
that overhead dominates: the rest of the image is unchanged.  This helper
patches `build/kernel.bin` and `build/diskbin/moz-launch` into a fresh sparse
copy of an already-built image, then runs the real harness against that copy,
so timing and assertions are exactly the harness's.

It is a developer tool, never a gate: the stage's launch command, the sandbox
assertions and the pixel proof are untouched.  It only skips the image rebuild.

Usage:
    python3 tests/firefox/iter_run.py --stage window-page
    python3 tests/firefox/iter_run.py --stage window-page --settle 60
"""
from __future__ import annotations

import argparse
import os
import shutil
import struct
import subprocess
import sys
import tempfile

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
BUILD = os.path.join(ROOT, "build")
SECTOR = 512
sys.path.insert(0, os.path.join(ROOT, "tests", "firefox"))
import window_image  # noqa: E402


def split_fs(image: str, fs_out: str) -> tuple[int, int]:
    """Copy the MBR type-0x99 FFS2 partition out; return (lba, sectors)."""
    with open(image, "rb") as f:
        mbr = f.read(512)
    fs_lba = fs_len = None
    for i in range(4):
        off = 446 + 16 * i
        if mbr[off + 4] == 0x99:
            fs_lba, fs_len = struct.unpack_from("<II", mbr, off + 8)
    if fs_lba is None:
        raise SystemExit("iter_run: no FFS2 partition in the base image")
    with open(image, "rb") as src, open(fs_out, "wb") as out:
        src.seek(fs_lba * SECTOR)
        left = fs_len * SECTOR
        zero = b"\0" * (1 << 20)
        while left > 0:
            b = src.read(min(1 << 20, left))
            if not b:
                break
            left -= len(b)
            if b == zero[:len(b)]:
                out.seek(len(b), os.SEEK_CUR)
            else:
                out.write(b)
        out.truncate(fs_len * SECTOR)
    return fs_lba, fs_len


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--stage", default="window-page",
                    choices=["window", "window-page"])
    ap.add_argument("--base", default=os.path.join(BUILD, "firefox-window-bios.img"))
    ap.add_argument("--kernel", default="",
                    help="kernel.bin to inject (default build/kernel.bin).  "
                         "Developer A/B only: it lets a run compare this "
                         "tree against another tree's kernel without "
                         "rebuilding the 2 GiB image.")
    ap.add_argument("--settle", default="")
    ap.add_argument("--timeout", default="600")
    a = ap.parse_args()

    kernel = os.path.join(BUILD, "kernel.bin")
    if a.kernel:
        kernel = a.kernel
    launcher = os.path.join(BUILD, "diskbin", "moz-launch")
    if not os.path.exists(kernel):
        print("iter_run: missing build/kernel.bin; run make", file=sys.stderr)
        return 2
    if not os.path.exists(a.base):
        window_image.ensure_image(out=a.base)

    work = tempfile.mkdtemp(prefix="ferrum-ff-iter-")
    fs = os.path.join(work, "ffs2.img")
    # Patch both payloads in place: the Firefox image places its 1.5 GiB FFS2
    # partition past the layout tools/mkdisk.py's default disk size allows, so
    # re-assembling is not possible without rebuilding that layout.
    image = os.path.join(work, "disk.img")
    subprocess.run(["cp", "--sparse=always", "--reflink=auto", a.base, image],
                   check=True)
    subprocess.run([sys.executable,
                    os.path.join(ROOT, "compat", "firefox", "patch_kernel.py"),
                    "--image", image, "--kernel", kernel], check=True)
    fs_lba, fs_len = split_fs(a.base, fs)
    writer = os.path.join(ROOT, "ffs2", "target", "release", "ffs2-write")
    subprocess.run([writer, "--image", fs, "--quiet"], input=(
        "begin\n"
        f"writefile /bin/moz-launch 0 {launcher}\n"
        "commit\n"
    ), text=True, check=True)
    with open(image, "r+b") as f:
        f.seek(fs_lba * SECTOR)
        with open(fs, "rb") as src:
            shutil.copyfileobj(src, f, 1 << 20)

    env = dict(os.environ)
    env["QEMU_SLOTS"] = "1"
    # The window stage copies the 2 GiB sparse image and writes a 3 MiB PPM;
    # /dev/shm is shared with every other guest on this host, so keep this
    # run's scratch under /tmp/ferrum-page-tmp when the caller did not choose.
    env.setdefault("TMPDIR", "/tmp/ferrum-page-tmp")
    if a.settle:
        env["FERRUM_FIREFOX_PAGE_SETTLE"] = a.settle
    try:
        r = subprocess.run(
            [sys.executable,
             os.path.join(ROOT, "tests", "firefox", "firefox_test.py"),
             "--mode", "bios", "--stage", a.stage, "--timeout", a.timeout,
             "--window-image", image, "--skip-image-build"],
            env=env)
    finally:
        shutil.rmtree(work, ignore_errors=True)
    return r.returncode


if __name__ == "__main__":
    sys.exit(main())
