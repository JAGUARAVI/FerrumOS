#!/usr/bin/env python3
"""Materialise the built split packages into the fresh FFS2 without a guest install.

This reconstructs the already-proven `pkg install` state after the /tmp image
loss: package payloads plus their /var/lib/pkg manifests and installed.db.
Every manifest CRC/size/mode comes from the .fpkg wire data.
"""
import json
import os
import shutil
import struct
import subprocess
import sys

REPO = "/home/ubuntu/ferrum-worktrees/rt-pkg-build/build/toolchain-repo"
DATA = "/home/ubuntu/ferrum-worktrees/rt-pkg-build/build/toolchain-pkg-data.img"
WORK = "/home/ubuntu/toolchain-recover"
STAGE = os.path.join(WORK, "installed-stage")
META = os.path.join(WORK, "installed-meta")
FS = os.path.join(WORK, "data-fs.img")
OUT = os.path.join(WORK, "installed-data.img")
HOSTFS = "/home/ubuntu/ferrum-worktrees/pkg-bulk/hostfs/target/release/hostfs"
PART_LBA = 135168


def u32(b, o):
    return struct.unpack_from("<I", b, o)[0], o + 4


def u64(b, o):
    return struct.unpack_from("<Q", b, o)[0], o + 8


def string(b, o):
    n, o = u32(b, o)
    return b[o:o + n].decode("utf-8"), o + n


def parse_pkg(path):
    b = open(path, "rb").read()
    if b[:8] != b"FERRPKG1":
        raise SystemExit(f"bad magic {path}")
    o = 8
    ver, o = u32(b, o)
    flags, o = u32(b, o)
    name, o = string(b, o)
    version, o = string(b, o)
    desc, o = string(b, o)
    nd, o = u32(b, o)
    deps = []
    for _ in range(nd):
        d, o = string(b, o)
        deps.append(d)
    ne, o = u32(b, o)
    files = []
    for _ in range(ne):
        rel, o = string(b, o)
        mode, o = u32(b, o)
        size, o = u64(b, o)
        crc, o = u32(b, o)
        files.append((rel, mode, size, crc, o))
        o += size
    if b[o:o + 4] != b"ENDP":
        raise SystemExit(f"bad trailer {path}")
    return name, version, desc or name, deps, files, b


def main():
    if os.path.isdir(STAGE):
        shutil.rmtree(STAGE)
    if os.path.isdir(META):
        shutil.rmtree(META)
    os.makedirs(STAGE)
    os.makedirs(META)
    packages = []
    put = []
    total = 0
    for fn in sorted(os.listdir(REPO)):
        if not fn.endswith(".fpkg"):
            continue
        name, version, desc, deps, files, raw = parse_pkg(os.path.join(REPO, fn))
        packages.append((name, version, desc, deps, files))
        mdir = os.path.join(META, "manifests")
        os.makedirs(mdir, exist_ok=True)
        m = [b"FPMANIFEST 1",
             f"name {name}".encode(),
             f"version {version}".encode(),
             f"description {desc}".encode(),
             f"files {len(files)}".encode(),
             b"dirs 0",
             f"deps {len(deps)}".encode()]
        for d in deps:
            m.append(f"dep {d}".encode())
        for rel, mode, size, crc, off in files:
            dst = os.path.join(STAGE, rel)
            os.makedirs(os.path.dirname(dst), exist_ok=True)
            with open(dst, "wb") as fh:
                fh.write(raw[off:off + size])
            os.chmod(dst, mode & 0o7777)
            if os.path.getsize(dst) != size:
                raise SystemExit(f"size mismatch {name}:{rel}")
            m.append(f"file {mode:o} {size} {crc:08x} {rel}".encode())
            put.append((dst, "/" + rel))
            total += size
        with open(os.path.join(mdir, name + ".manifest"), "wb") as fh:
            fh.write(b"\n".join(m) + b"\n")
        print(f"{name:42s} files={len(files):4d} bytes={sum(f[2] for f in files)}")
    # installed.db: counts/version must match each manifest (file contents are
    # not compared by db_check_manifests, but write them for a real DB).
    db = [b"FPDB 1", f"packages {len(packages)}".encode()]
    for name, version, desc, deps, files in packages:
        db.append(f"package {name} {version} {len(files)} 0 {len(deps)} 0 0 0".encode())
        for d in deps:
            db.append(f"dep {d}".encode())
        for rel, mode, size, crc, _off in files:
            db.append(f"file {mode:o} {size} {crc:08x} {rel}".encode())
    os.makedirs(os.path.join(META, "var"), exist_ok=True)
    with open(os.path.join(META, "installed.db"), "wb") as fh:
        fh.write(b"\n".join(db) + b"\n")
    print(f"total files={len(put)} bytes={total} packages={len(packages)}")

    # Extract the raw FFS2 partition from the fresh partitioned data image.
    mbr = open(DATA, "rb").read(512)
    e = 0x1BE
    sectors = int.from_bytes(mbr[e + 12:e + 16], "little")
    print("partition sectors", sectors)
    with open(FS, "wb") as fh:
        pass
    subprocess.run(["dd", f"if={DATA}", f"of={FS}", "bs=512",
                    f"skip={PART_LBA}", f"count={sectors}",
                    "conv=sparse", "status=none"], check=True)

    # Payload batches stay under 160 MiB per hostfs transaction.
    batch = []
    batch_bytes = 0
    for host, guest in put:
        sz = os.path.getsize(host)
        if batch and batch_bytes + sz > 160 * 1024 * 1024:
            flush(batch)
            batch, batch_bytes = [], 0
        batch.append((host, guest))
        batch_bytes += sz
    if batch:
        flush(batch)
    # Manifests + DB.
    meta = []
    mdir = os.path.join(META, "manifests")
    for n in sorted(os.listdir(mdir)):
        meta.append((os.path.join(mdir, n), "/var/lib/pkg/" + n))
    meta.append((os.path.join(META, "installed.db"), "/var/lib/pkg/installed.db"))
    flush(meta)
    subprocess.run([HOSTFS, "--image", FS, "--check"], check=True,
                   stdout=subprocess.DEVNULL)

    # Re-wrap the modified partition in the original MBR image.
    subprocess.run(["cp", "--sparse=always", DATA, OUT], check=True)
    subprocess.run(["dd", f"if={FS}", f"of={OUT}", "bs=512",
                    f"seek={PART_LBA}", "conv=notrunc,sparse", "status=none"],
                   check=True)
    print("installed image", OUT, os.path.getsize(OUT),
          os.stat(OUT).st_blocks * 512)


def flush(items):
    p = os.path.join(WORK, "put.tsv")
    with open(p, "w") as fh:
        for host, guest in items:
            fh.write(f"{host}\t{guest}\n")
    print(f"hostfs put {len(items)} files", flush=True)
    subprocess.run([HOSTFS, "--image", FS, "--put-list", p], check=True)


if __name__ == "__main__":
    main()
