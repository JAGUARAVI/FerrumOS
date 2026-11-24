#!/usr/bin/env python3
"""FFS2 derived-tree test on a fragmented volume.

The large-image benchmark has only a few free ranges, so the free/refcount
B-trees stay one node deep.  This test builds a 96 MiB image, creates 400
64 KiB files, unlinks every other one and commits: the free map now has
hundreds of ranges interleaved with live extents, which forces the kernel's
free and refcount trees to grow an internal level.  A guest write then makes
`ffs2_rw::commit` compute `required_nodes`/`build_tree` for those multi-level
trees, and a snapshot create/write/delete exercises the same trees with pins.

The image is checked by the independent host tools after the guest:
`fsck.ffs2 --check`, exact bytes of a retained file, absence of a deleted one,
and `ffs2-write` accepting the image (a further host transaction).
"""
from __future__ import annotations

import os
import re
import shutil
import subprocess
import sys
import tempfile
import time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)

from ffs2_rw_test import Qemu, cmd, strip  # type: ignore  # noqa: E402

ROOT = os.path.dirname(os.path.dirname(HERE))
TOOLS = os.path.join(ROOT, "ffs2", "target", "release")
MKFS = os.path.join(TOOLS, "ffs2-mkfs")
WRITE = os.path.join(TOOLS, "ffs2-write")
READ = os.path.join(TOOLS, "ffs2-read")
FSCK = os.path.join(TOOLS, "ffs2-fsck")

FILES = 400
FILE_BYTES = 64 * 1024
SEED = 7


def run(cmd, **kw):
    return subprocess.run(cmd, capture_output=True, check=False, **kw)


def pattern(n: int, offset: int = 0, seed: int = SEED) -> bytes:
    return bytes(((i + offset) * 31 + seed) & 0xFF for i in range(n))


def build_image(path: str) -> str:
    r = run([MKFS, "--size-mb", "96", "--label", "FRAGFFS2", "--out", path])
    if r.returncode != 0:
        raise RuntimeError(f"mkfs failed: {r.stderr}")
    lines = ["begin", "mkdir /frag"]
    for i in range(FILES):
        lines.append(f"create /frag/f{i:04d} 0644")
        lines.append(f"write /frag/f{i:04d} 0 {FILE_BYTES} {SEED}")
    for i in range(0, FILES, 2):
        lines.append(f"unlink /frag/f{i:04d}")
    lines.append("commit")
    r = run([WRITE, "--image", path, "--quiet"], input="\n".join(lines) + "\n",
            text=True)
    if r.returncode != 0:
        raise RuntimeError(f"ffs2-write fixture failed:\n{r.stdout}{r.stderr}")
    # Prove the fixture is actually fragmented before blaming the kernel.
    r = run([WRITE, "--image", path], input="dump\n", text=True)
    m = re.search(r"free: (\d+) ranges, (\d+) blocks", r.stdout)
    if not m:
        raise RuntimeError(f"dump did not report free ranges:\n{r.stdout}{r.stderr}")
    return (int(m.group(1)), int(m.group(2)))


def main() -> int:
    fails = 0
    work = tempfile.mkdtemp(prefix="ferrum-ffs2frag-",
                            dir=os.environ.get("TEST_TMPDIR") or "/dev/shm")
    img = os.path.join(work, "ffs2.img")
    try:
        for tool in (MKFS, WRITE, READ, FSCK):
            if not os.path.exists(tool):
                print(f"missing {tool}; run `make ffs2-tools`")
                return 2
        ranges, free_blocks = build_image(img)
        print(f"fixture: {FILES} files, {ranges} free ranges, "
              f"{free_blocks} free blocks")
        if ranges < 150:
            print(f"FAIL fixture is not fragmented enough ({ranges} ranges)")
            fails += 1

        q = Qemu(img)
        try:
            q.start()
            boot = strip(q.read_until(rb"ferrum:[^\r\n]*# ", 300))
            if not boot:
                print("FAIL boot did not reach the shell prompt")
                return 1
            out = cmd(q, "mount ffs2 ata1s /mnt/ffs2")
            if "ferrumfs2" not in out:
                print(f"FAIL mount: {out[-300:]}")
                return 1
            # A first write after mount: the free/refcount trees are already
            # multi-level and get rebuilt/reserved here.
            out = cmd(q, "write /mnt/ffs2/frag-proof.txt hello")
            if "bytes to" not in out:
                print(f"FAIL first write: {out[-300:]}")
                fails += 1
            # Snapshot create/write/delete with the fragmented trees pinned.
            out = cmd(q, "ffs2snap create /mnt/ffs2 pre")
            if "created" not in out:
                print(f"FAIL snapshot create: {out[-300:]}")
                fails += 1
            out = cmd(q, "write /mnt/ffs2/frag-proof.txt after-snapshot")
            if "bytes to" not in out:
                print(f"FAIL post-snapshot write: {out[-300:]}")
                fails += 1
            out = cmd(q, "ffs2snap list /mnt/ffs2")
            if "pre" not in out:
                print(f"FAIL snapshot list: {out[-300:]}")
                fails += 1
            out = cmd(q, "ffs2snap delete /mnt/ffs2 pre")
            if "deleted" not in out:
                print(f"FAIL snapshot delete: {out[-300:]}")
                fails += 1
            out = cmd(q, "write /mnt/ffs2/frag-proof.txt after-delete")
            if "bytes to" not in out:
                print(f"FAIL post-delete write: {out[-300:]}")
                fails += 1
            q.shutdown()
        finally:
            q.stop()

        # Independent host validation of the guest-modified image.
        r = run([FSCK, "--check", "--image", img])
        if r.returncode != 0:
            print(f"FAIL fsck.ffs2 --check: {r.stderr[-500:]}")
            fails += 1
        r = run([READ, "--image", img, "cat", "/frag/f0001"])
        want = pattern(FILE_BYTES)
        if r.returncode != 0 or r.stdout != want:
            print(f"FAIL retained file bytes ({len(r.stdout)} of {FILE_BYTES})")
            fails += 1
        r = run([READ, "--image", img, "cat", "/frag/f0000"])
        if r.returncode == 0:
            print("FAIL deleted file /frag/f0000 is still readable")
            fails += 1
        # frag-proof.txt lives at the volume root, not in /frag.
        r = run([READ, "--image", img, "cat", "/frag-proof.txt"])
        if r.returncode != 0 or r.stdout != b"after-delete\n":
            print(f"FAIL proof file contents: {r.stdout!r} {r.stderr[-200:]!r}")
            fails += 1
        # The host writer must still accept the kernel-produced image.
        r = run([WRITE, "--image", img], input="begin\ncreate /host-proof 0644\n"
                 "write /host-proof 0 4096 3\ncommit\n", text=True)
        if r.returncode != 0:
            print(f"FAIL host writer rejected the image: {r.stderr[-400:]}")
            fails += 1
        r = run([FSCK, "--check", "--image", img])
        if r.returncode != 0:
            print(f"FAIL fsck after host transaction: {r.stderr[-400:]}")
            fails += 1

        print(f"RESULT: {'FAIL' if fails else 'PASS'} ({fails} failure(s))")
        return 1 if fails else 0
    finally:
        shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
