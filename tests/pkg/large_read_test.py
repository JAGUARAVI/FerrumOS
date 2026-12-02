#!/usr/bin/env python3
"""Focused regression: install the real 245 MiB FERRPKG2 GNOME package.

The FFS2 checksum tree packs written data blocks into 16-block windows.  A
dense run ending at the backup reserve used to pin its final window to
`backup_start - 16`, overlapping the preceding window by one block.  A later
commit that shifted the dense window chain left moved the preceding window's
end left and left the shared boundary block with no checksum entry; the guest
`read()` then failed partway through the ~245 MiB package (observed at
93,298,688 bytes, the block mapped to that boundary) with a collapsed errno.

This gate builds a fresh FFS2 image with the repository, installs the three
runtime packages (their commits create the shift) and then the full
`ferrum-gnome` package, asks the guest to verify the installed payload, and
runs the independent host fsck on the resulting image.  The package is read
and hashed more than once, so it crosses the failing extent and boundary.

Usage:
    tests/pkg/large_read_test.py [--packages DIR] [--keep] [--accel tcg|kvm]

`--packages` defaults to build/packages; if the GNOME package is absent the
test builds the repository with tests/desktop/de_packages.py --gnome.
"""
from __future__ import annotations

import argparse
import os
import re
import shutil
import struct
import subprocess
import sys
import tempfile
import time

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
BUILD = os.path.join(ROOT, "build")
sys.path.insert(0, os.path.join(ROOT, "tests", "wayland"))
os.environ["PATH"] = (os.path.join(ROOT, "tools", "qemu-slots") + os.pathsep
                      + os.environ.get("PATH", ""))
os.environ.setdefault("QEMU_SLOTS", "1")
os.environ.setdefault("FERRUM_QEMU_TMP_PREFIX", "qemu-pkglarge-")
import wayland_test as w  # noqa: E402

KERNEL = os.path.join(BUILD, "kernel.bin")
STAGE1 = os.path.join(BUILD, "stage1.bin")
STAGE2 = os.path.join(BUILD, "stage2.bin")
PKG_ELF = os.path.join(BUILD, "user", "pkg.elf")
HOSTFS = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
FSCK = os.path.join(ROOT, "ffs2", "target", "release", "ffs2-fsck")
FFS2_READ = os.path.join(ROOT, "ffs2", "target", "release", "ffs2-read")
MKFFS2 = os.path.join(ROOT, "tools", "mkffs2.py")
MKDISK = os.path.join(ROOT, "tools", "mkdisk.py")
DE_PACKAGES = os.path.join(ROOT, "tests", "desktop", "de_packages.py")
LOG = os.path.join(BUILD, "pkg-large-read.log")
FS_MB = 1280
DISK_MB = 1536
ANSI = re.compile(rb"\x1b\[[0-?]*[ -/]*[@-~]")


class Fail(Exception):
    pass


def log(msg: str = "") -> None:
    print(msg, flush=True)
    os.makedirs(os.path.dirname(LOG), exist_ok=True)
    with open(LOG, "a", encoding="utf-8") as f:
        f.write(msg + "\n")


def run(cmd: list[str], *, timeout: float = 3600, quiet: bool = False,
        **kw) -> subprocess.CompletedProcess:
    r = subprocess.run(cmd, capture_output=True, text=True, timeout=timeout,
                       **kw)
    if r.returncode != 0:
        raise Fail("command failed: %s\n%s\n%s" %
                   (" ".join(cmd), (r.stdout or "")[-4000:],
                    (r.stderr or "")[-4000:]))
    if not quiet and (r.stdout.strip() or r.stderr.strip()):
        log("  " + (r.stdout + r.stderr).strip()[-1200:])
    return r


def require(path: str, hint: str = "") -> None:
    if not os.path.exists(path):
        raise Fail(f"missing {path}" + (f" ({hint})" if hint else ""))


def package_names(packages: str) -> list[str]:
    return sorted(n for n in os.listdir(packages)
                  if n.endswith((".fpkg", ".json")))


def gnome_package(packages: str) -> str:
    for n in package_names(packages):
        if (n.startswith("ferrum-gnome-") and n.endswith(".fpkg")
                and not n.startswith("ferrum-gnome-session-")):
            return os.path.join(packages, n)
    raise Fail(f"{packages} has no ferrum-gnome .fpkg")


def build_packages(packages: str) -> None:
    if os.path.exists(os.path.join(packages, "index.json")):
        try:
            gnome_package(packages)
            return
        except Fail:
            pass
    log("== build the .fpkg repository (including ferrum-gnome)")
    run([sys.executable, DE_PACKAGES, "--out", packages, "--gnome"],
        timeout=7200)
    gnome_package(packages)


def build_base(work: str, packages: str) -> str:
    ffs = os.path.join(work, "base-ffs2.img")
    log(f"  mkffs2 {FS_MB} MiB base filesystem")
    run([sys.executable, MKFFS2, "--out", ffs, "--size-mb", str(FS_MB),
         "--label", "PKGLARGE", "--put", PKG_ELF, "/bin/pkg"], quiet=True)
    pairs = []
    for name in package_names(packages):
        pairs.append((os.path.join(packages, name),
                      "/var/lib/pkg/repo/" + name))
    put_list = os.path.join(work, "repo-put.txt")
    with open(put_list, "w", encoding="utf-8") as f:
        for host, guest in pairs:
            f.write(f"{host}\t{guest}\n")
    log(f"  inject {len(pairs)} repository files "
        f"({sum(os.path.getsize(h) for h, _ in pairs) // (1 << 20)} MiB)")
    run([HOSTFS, "--image", ffs, "--put-list", put_list], timeout=3600,
        quiet=True)
    disk = os.path.join(work, "base-disk.img")
    run([sys.executable, MKDISK, "--stage1", STAGE1, "--stage2", STAGE2,
         "--kernel", KERNEL, "--fs", ffs, "--out", disk,
         "--size-mb", str(DISK_MB)], quiet=True)
    return disk


def prompt(s, timeout: float = 900) -> bytes:
    return s.serial.read_until(b"ferrum:/#", timeout)


def cmd(s, line: str, timeout: float = 7200) -> bytes:
    time.sleep(0.5)
    s.serial.drain()
    s.serial.send(line)
    return prompt(s, timeout)


def expect(blob: bytes, needle: bytes, label: str) -> None:
    if needle not in blob:
        raise Fail(f"{label}: missing {needle!r}\n"
                   + ANSI.sub(b"", blob).decode("utf-8", "replace")[-8000:])


def fs_partition_lba(disk: str) -> tuple[int, int]:
    with open(disk, "rb") as f:
        mbr = f.read(512)
    for i in range(4):
        e = mbr[446 + i * 16: 446 + (i + 1) * 16]
        if e[4] == 0x99:
            return (struct.unpack_from("<I", e, 8)[0],
                    struct.unpack_from("<I", e, 12)[0])
    raise Fail("no type-0x99 FFS2 partition in the disk image")


def fsck_disk(disk: str, work: str) -> None:
    lba, count = fs_partition_lba(disk)
    ffs = os.path.join(work, "post-ffs2.img")
    run(["dd", f"if={disk}", f"of={ffs}", "bs=512", f"skip={lba}",
         f"count={count}", "conv=sparse", "status=none"], quiet=True)
    r = subprocess.run([FSCK, "--check", "--image", ffs],
                       capture_output=True, text=True)
    log("  " + (r.stdout or "").strip().replace("\n", " | "))
    if r.returncode != 0 or "clean" not in (r.stdout or ""):
        raise Fail("host fsck failed:\n" + (r.stdout or "") +
                   (r.stderr or ""))
    r = subprocess.run(
        [FFS2_READ, "--image", ffs, "cat",
         "/usr/share/wayland-sessions/gnome.desktop"],
        capture_output=True, text=True)
    if r.returncode != 0 or "Name=GNOME" not in (r.stdout or ""):
        raise Fail("installed GNOME session descriptor is missing:\n"
                   + (r.stdout or "") + (r.stderr or ""))
    log("  GNOME session descriptor present at "
        "/usr/share/wayland-sessions/gnome.desktop")


def run_gate(disk: str, keep: bool) -> dict:
    s = w.Session(disk, virtio=True, keep=keep, disk_if="virtio", gpu="2d")
    report = {}
    try:
        s.start()
        boot = prompt(s, 900)
        if b"FerrumOS" not in boot:
            raise Fail("kernel did not boot:\n"
                       + boot.decode("utf-8", "replace")[-4000:])
        log("  booted FerrumOS")
        r = cmd(s, "run /disk/bin/pkg repo add ferrum-de /disk/var/lib/pkg/repo")
        if b"pkg: repo added" not in r and b"pkg: repo updated" not in r:
            raise Fail("pkg repo add failed:\n"
                       + r.decode("utf-8", "replace")[-5000:])
        log("  repository registered")
        for name in ("ferrum-de-runtime-1", "ferrum-de-runtime-2",
                     "ferrum-session"):
            r = cmd(s, f"run /disk/bin/pkg install {name}")
            expect(r, f"pkg: installed {name}".encode(), name)
            log(f"  {name} installed")
        # The failing read is inside this install: sha256 over the 245 MiB
        # repository file, then parse/install, then the full-file verify.
        r = cmd(s, "run /disk/bin/pkg install ferrum-gnome")
        expect(r, b"pkg: installed ferrum-gnome", "ferrum-gnome install")
        log("  ferrum-gnome installed")
        r = cmd(s, "run /disk/bin/pkg verify ferrum-gnome")
        expect(r, b"pkg: verify OK name=ferrum-gnome", "ferrum-gnome verify")
        m = re.search(rb"pkg: verify OK name=ferrum-gnome files=(\d+) "
                      rb"bytes=(\d+)", r)
        if not m:
            raise Fail("pkg verify output missing counters:\n"
                       + r.decode("utf-8", "replace")[-4000:])
        report["files"] = int(m.group(1))
        report["bytes"] = int(m.group(2))
        log(f"  pkg verify OK files={report['files']} bytes={report['bytes']}")
        r = cmd(s, "run /disk/bin/pkg list")
        expect(r, b"ferrum-gnome 46.2", "pkg list after install")
        cmd(s, "sync", 600)
        s.serial.send("shutdown")
        time.sleep(1)
        if s.proc:
            s.proc.wait(timeout=180)
        report["shutdown"] = True
    finally:
        s.stop()
    return report


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--packages", default=os.path.join(BUILD, "packages"))
    ap.add_argument("--keep", action="store_true")
    ap.add_argument("--accel", choices=("tcg", "kvm"), default="tcg")
    args = ap.parse_args()
    if os.path.exists(LOG):
        os.unlink(LOG)
    packages = os.path.abspath(args.packages)
    try:
        for path, hint in ((KERNEL, "run make"),
                           (STAGE1, "run make"), (STAGE2, "run make"),
                           (PKG_ELF, "run make"), (HOSTFS, "run make hostfs"),
                           (FSCK, "run make ffs2-tools"),
                           (FFS2_READ, "run make ffs2-tools")):
            require(path, hint)
        os.makedirs(packages, exist_ok=True)
        build_packages(packages)
        gnome = gnome_package(packages)
        log(f"== package: {os.path.basename(gnome)} "
            f"{os.path.getsize(gnome)} bytes")
        if args.accel == "kvm":
            os.environ["FERRUM_QEMU_ACCEL"] = "kvm"
        else:
            os.environ.pop("FERRUM_QEMU_ACCEL", None)
        work = tempfile.mkdtemp(prefix="ferrum-pkg-large-")
        try:
            log("== fresh FFS2 image + repository")
            disk = build_base(work, packages)
            log("== boot and install (BIOS, virtio-blk)")
            report = run_gate(disk, args.keep)
            log("== host fsck of the post-install image")
            fsck_disk(disk, work)
            log(f"PKG-LARGE-READ: PASS gnome files={report['files']} "
                f"payload={report['bytes']} image={disk}")
            return 0
        finally:
            if not args.keep:
                shutil.rmtree(work, ignore_errors=True)
    except Fail as e:
        log(f"PKG-LARGE-READ: FAIL {e}")
        return 1


if __name__ == "__main__":
    sys.exit(main())
