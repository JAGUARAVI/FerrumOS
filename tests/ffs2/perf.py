#!/usr/bin/env python3
"""Host-only FerrumFS2 performance sanity: 64 MiB file and 10k small files.

Measures wall-clock mkfs, write, read+verify, readdir and fsck on the host with
the release host tools. These numbers are not kernel performance and say
nothing about a future kernel mount.

Writes a summary to stdout; the same workload is documented in ffs2/WRITE.md.
"""

import hashlib
import os
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
BIN = ROOT / "ffs2" / "bin"
UUID = "00112233-4455-6677-8899-aabbccddeeff"
LABEL = "perf"
BIG_MB = 64
FILES = 10_000
BATCH = 256


def run(cmd, **kw):
    return subprocess.run(cmd, capture_output=True, **kw)


def mkfs(path: Path, size_mb: int) -> float:
    t = time.perf_counter()
    r = run(
        [
            str(BIN / "mkfs.ffs2"),
            "--size-mb",
            str(size_mb),
            "--label",
            LABEL,
            "--uuid",
            UUID,
            "--out",
            str(path),
        ],
        text=True,
    )
    if r.returncode != 0:
        raise SystemExit(f"mkfs failed: {r.stderr}")
    return time.perf_counter() - t


def writer(path: Path, script: Path, extra=()) -> float:
    t = time.perf_counter()
    r = run(
        [str(BIN / "ffs2-write"), "--image", str(path), "--script", str(script), *extra],
        text=True,
    )
    dt = time.perf_counter() - t
    if r.returncode != 0:
        raise SystemExit(f"ffs2-write failed: {r.stderr or r.stdout}")
    return dt


def fsck(path: Path) -> float:
    t = time.perf_counter()
    r = run([str(BIN / "fsck.ffs2"), "--check", "--image", str(path)], text=True)
    dt = time.perf_counter() - t
    if r.returncode != 0:
        raise SystemExit(f"fsck failed: {r.stderr or r.stdout}")
    return dt


def du(path: Path) -> int:
    return int(run(["du", "-B1", str(path)], text=True).stdout.split()[0])


def mb_per_s(mb: float, seconds: float) -> float:
    return mb / seconds if seconds > 0 else float("inf")


def main():
    tmp = Path(tempfile.mkdtemp(prefix="ffs2-perf-"))
    try:
        big = tmp / "big.img"
        big_script = tmp / "big.script"
        big_script.write_text(
            f"begin\ncreate /big\nwrite /big 0 {BIG_MB * 1024 * 1024} 7\ncommit\n"
        )
        mk = mkfs(big, 128)
        wr = writer(big, big_script, ("--quiet",))
        fs = fsck(big)
        logical = big.stat().st_size
        disk = du(big)
        print(f"PERF: mkfs 128 MiB: {mk:.3f} s, logical {logical} B, disk {disk} B")

        # Read + checksum verification. Use the reader binary directly and hash
        # its stdout; the time includes CRC verification of every block.
        t = time.perf_counter()
        r = run([str(BIN / "ffs2-read"), "--image", str(big), "cat", "/big"])
        rd = time.perf_counter() - t
        if r.returncode != 0:
            raise SystemExit(f"reader failed: {r.stderr.decode()}")
        digest = hashlib.sha256(r.stdout).hexdigest()
        assert len(r.stdout) == BIG_MB * 1024 * 1024
        print(
            f"PERF: write 64 MiB file (16384 blocks, 1 txn): {wr:.3f} s, "
            f"{mb_per_s(BIG_MB, wr):.1f} MiB/s"
        )
        print(
            f"PERF: read+verify 64 MiB: {rd:.3f} s, {mb_per_s(BIG_MB, rd):.1f} MiB/s, "
            f"sha256 {digest}"
        )
        print(f"PERF: fsck 64 MiB image: {fs:.3f} s")

        many = tmp / "many.img"
        many_script = tmp / "many.script"
        with open(many_script, "w") as f:
            f.write("mkdir /many\n")
            for i in range(FILES):
                p = f"/many/f{i:05d}"
                f.write(f"create {p}\n")
                f.write(f"write {p} 0 512 7\n")
        mk2 = mkfs(many, 128)
        wr2 = writer(many, many_script, ("--batch", str(BATCH), "--quiet"))
        fs2 = fsck(many)
        t = time.perf_counter()
        r = run([str(BIN / "ffs2-read"), "--image", str(many), "ls", "/many"], text=True)
        ls = time.perf_counter() - t
        if r.returncode != 0:
            raise SystemExit(f"ls failed: {r.stderr}")
        count = sum(1 for line in r.stdout.splitlines() if "\t" in line and not line.startswith("."))
        assert count == FILES, count
        print(f"PERF: mkfs 128 MiB (10k tree): {mk2:.3f} s")
        print(
            f"PERF: create+write {FILES} files (512 B, batch {BATCH}): {wr2:.3f} s, "
            f"{FILES / wr2:.0f} files/s"
        )
        print(f"PERF: readdir {FILES} entries: {ls:.3f} s")
        # Read and CRC-verify every written data block of the 10k files in one
        # process (the writer's `verify` command).
        verify_script = tmp / "verify.script"
        verify_script.write_text("verify\n")
        t = time.perf_counter()
        r = run(
            [
                str(BIN / "ffs2-write"),
                "--image",
                str(many),
                "--script",
                str(verify_script),
                "--quiet",
            ],
            text=True,
        )
        ver = time.perf_counter() - t
        if r.returncode != 0:
            raise SystemExit(f"10k verify failed: {r.stderr or r.stdout}")
        print(f"PERF: verify 10k file data blocks: {ver:.3f} s")
        print(f"PERF: fsck 10k-file image: {fs2:.3f} s")
        print(
            f"PERF: 10k image logical {many.stat().st_size} B, disk {du(many)} B"
        )
        print()
        print("PERF: host-only wall-clock numbers; not kernel or hardware claims")
        return 0
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
