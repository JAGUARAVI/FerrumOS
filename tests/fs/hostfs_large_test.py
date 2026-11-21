#!/usr/bin/env python3
"""Host-side double-indirect test through the hostfs CLI.

`hostfs` includes kernel/src/ferrumfs.rs verbatim, so one `--put` process
writes an 8 MiB file through the very same block map the kernel uses, and a
separate `--get` process mounts the image again and reads it back.  Comparing
the sha256 on the host proves the on-disk double-indirect tree is complete
after a remount, including for a file far beyond the old 4,243,456-byte cap.
"""

import hashlib
import os
import shutil
import subprocess
import sys
import tempfile

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
FS_IMAGE = os.path.join(ROOT, "build", "ferrumfs.img")
HOSTFS = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from large_pattern import make_pattern  # noqa: E402


def sparse_copy(src: str, dst: str) -> None:
    """Copy `src` to `dst` keeping zero runs as holes (the FS image is sparse)."""
    size = os.path.getsize(src)
    with open(src, "rb") as fin, open(dst, "wb") as fout:
        while True:
            chunk = fin.read(1024 * 1024)
            if not chunk:
                break
            if any(chunk):
                fout.write(chunk)
            else:
                fout.seek(len(chunk), os.SEEK_CUR)
        fout.truncate(size)


def run(*args: str) -> subprocess.CompletedProcess:
    return subprocess.run(
        [HOSTFS, *args], capture_output=True, text=True, check=False
    )


def main() -> int:
    for path in (FS_IMAGE, HOSTFS):
        if not os.path.exists(path):
            print(f"missing {path}; run `make` and `make hostfs`")
            return 2

    data = make_pattern()
    want = hashlib.sha256(data).hexdigest()
    print(
        f"large file: {len(data)} bytes, sha256={want}\n"
        f"  (old direct+indirect limit was 4,243,456 bytes)"
    )

    workdir = tempfile.mkdtemp(prefix="ferrum-hostfs-large-")
    failures = []
    try:
        image = os.path.join(workdir, "ferrumfs.img")
        sparse_copy(FS_IMAGE, image)
        host_file = os.path.join(workdir, "large.bin")
        with open(host_file, "wb") as f:
            f.write(data)

        put = run("--image", image, "--put", host_file, "/persist/large.bin")
        sys.stdout.write(put.stdout)
        if put.returncode != 0:
            failures.append(f"hostfs --put failed: {put.stderr.strip()}")
        elif f"{len(data)} bytes" not in put.stdout:
            failures.append("hostfs --put did not report the full size")

        # A separate process: this is a real unmount/remount of the image.
        info = run("--image", image)
        marker = f"f /persist/large.bin (inode "
        if info.returncode != 0 or marker not in info.stdout:
            failures.append("hostfs --image did not list /persist/large.bin")
        elif f", {len(data)} bytes)" not in info.stdout:
            failures.append("hostfs --image reported the wrong file size")

        out_file = os.path.join(workdir, "got.bin")
        get = run("--image", image, "--get", "/persist/large.bin", out_file)
        sys.stdout.write(get.stdout)
        if get.returncode != 0:
            failures.append(f"hostfs --get failed: {get.stderr.strip()}")
        else:
            with open(out_file, "rb") as f:
                got = f.read()
            if len(got) != len(data):
                failures.append(f"extracted {len(got)} bytes, expected {len(data)}")
            got_hash = hashlib.sha256(got).hexdigest()
            print(f"  extracted sha256={got_hash}")
            if got_hash != want:
                failures.append("extracted sha256 does not match the input")
    finally:
        shutil.rmtree(workdir, ignore_errors=True)

    print()
    print("FerrumFS hostfs large-file test")
    if failures:
        for f in failures:
            print("  FAIL", f)
        print("  RESULT: FAIL")
        return 1
    print(f"  PASS put/remount/get of {len(data)} bytes, sha256 matches")
    print("  RESULT: PASS")
    return 0


if __name__ == "__main__":
    sys.exit(main())
