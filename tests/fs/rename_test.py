#!/usr/bin/env python3
"""VFS rename test: memfs + FerrumFS shell `mv` and native SYS_RENAME.

Boots a copy of the standard BIOS image, renames files and directories in
``/tmp`` (heap-backed memfs) and ``/disk`` (FerrumFS1), runs a native
``/bin/renameprobe`` that exercises SYS_RENAME directly, then reboots the same
image and reads everything back.  The FerrumFS partition is extracted for
``hostfs --get`` so the on-disk directory entries are checked independently.

Evidence goes to ``build/fs-rename.log``.
"""

from __future__ import annotations

import os
import re
import shutil
import socket
import struct
import subprocess
import sys
import tempfile
import time

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
BUILD = os.path.join(ROOT, "build")
IMAGE = os.path.join(BUILD, "ferrum-bios.img")
FS_BASE = os.path.join(BUILD, "ferrumfs.img")
KERNEL = os.path.join(BUILD, "kernel.bin")
STAGE1 = os.path.join(BUILD, "stage1.bin")
STAGE2 = os.path.join(BUILD, "stage2.bin")
ESP = os.path.join(BUILD, "efi-fat.img")
HOSTFS = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
LOG = os.path.join(BUILD, "fs-rename.log")
PROMPT = rb"ferrum:/# "
ANSI = re.compile(rb"\x1b\[[0-?]*[ -/]*[@-~]")


def strip(data: bytes) -> str:
    return ANSI.sub(b"", data).decode("utf-8", "replace").replace("\r", "")


def sparse_copy(src: str, dst: str) -> None:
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


def fs_partition(image: str):
    with open(image, "rb") as f:
        mbr = f.read(512)
    if len(mbr) != 512 or mbr[510:512] != b"\x55\xaa":
        raise RuntimeError("bad MBR")
    for i in range(4):
        off = 446 + 16 * i
        if mbr[off + 4] == 0x99:
            lba, sectors = struct.unpack_from("<II", mbr, off + 8)
            return lba, sectors
    raise RuntimeError("no FerrumFS partition (type 0x99)")


def extract_fs(image: str, out: str) -> None:
    lba, sectors = fs_partition(image)
    total = sectors * 512
    remaining = total
    with open(image, "rb") as fin, open(out, "wb") as fout:
        fin.seek(lba * 512)
        while remaining:
            chunk = fin.read(min(1024 * 1024, remaining))
            if not chunk:
                raise RuntimeError("short read while extracting FerrumFS")
            if any(chunk):
                fout.write(chunk)
            else:
                fout.seek(len(chunk), os.SEEK_CUR)
            remaining -= len(chunk)
        fout.truncate(total)


def build_disk(fs_image: str, out: str) -> None:
    """Build a 512 MiB BIOS image around the FerrumFS1 fixture."""
    for path in (KERNEL, STAGE1, STAGE2, ESP):
        if not os.path.exists(path):
            raise RuntimeError(f"missing {path}; run `make` first")
    subprocess.run(
        [
            sys.executable, os.path.join(ROOT, "tools", "mkdisk.py"),
            "--stage1", STAGE1, "--stage2", STAGE2, "--kernel", KERNEL,
            "--efi", ESP, "--fs", fs_image, "--out", out,
            "--size-mb", "512",
        ],
        check=True, stdout=subprocess.DEVNULL,
    )
    subprocess.run(
        [
            sys.executable, os.path.join(ROOT, "tests", "net", "fix_layout.py"),
            "--image", out, "--kernel", KERNEL, "--esp", ESP,
            "--size-mb", "512",
        ],
        check=True, stdout=subprocess.DEVNULL,
    )


class Qemu:
    def __init__(self, image: str):
        self.dir = tempfile.mkdtemp(prefix="ferrum-rename-")
        self.sock = os.path.join(self.dir, "serial.sock")
        self.proc = None
        self.ser = None
        self.buf = b""
        self.cmd = [
            "qemu-system-x86_64", "-M", "pc", "-cpu", "max", "-m", "1024",
            "-drive", f"file={image},format=raw,if=ide",
            "-nic", "none", "-display", "none", "-no-reboot",
            "-serial", f"unix:{self.sock},server=on,wait=on",
        ]

    def start(self):
        self.proc = subprocess.Popen(
            self.cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        deadline = time.time() + 30
        while time.time() < deadline:
            try:
                s = socket.socket(socket.AF_UNIX)
                s.connect(self.sock)
                s.settimeout(0.05)
                self.ser = s
                return
            except OSError:
                time.sleep(0.05)
        raise RuntimeError("cannot connect to the QEMU serial socket")

    def _pump(self):
        try:
            data = self.ser.recv(1024 * 1024)
            if data:
                self.buf += data
        except socket.timeout:
            pass

    def read_until(self, pattern, timeout=90.0):
        end = time.time() + timeout
        while time.time() < end:
            m = re.search(pattern, self.buf)
            if m:
                out = self.buf[:m.end()]
                self.buf = self.buf[m.end():]
                return out
            self._pump()
        return b""

    def send(self, text: str, timeout=120.0):
        self.ser.sendall(text.encode() + b"\n")
        return self.read_until(PROMPT, timeout)

    def shutdown(self):
        try:
            self.ser.sendall(b"shutdown\n")
        except OSError:
            pass
        deadline = time.time() + 30
        while self.proc.poll() is None and time.time() < deadline:
            time.sleep(0.1)

    def stop(self):
        try:
            if self.proc and self.proc.poll() is None:
                self.proc.terminate()
                try:
                    self.proc.wait(5)
                except subprocess.TimeoutExpired:
                    self.proc.kill()
        finally:
            shutil.rmtree(self.dir, ignore_errors=True)


def main() -> int:
    for path in (IMAGE, FS_BASE, HOSTFS):
        if not os.path.exists(path):
            print(f"missing {path}; run `make` and `make hostfs`")
            return 2

    workdir = tempfile.mkdtemp(prefix="ferrum-rename-work-")
    work_image = os.path.join(workdir, "disk.img")
    raw_out = os.path.join(workdir, "ferrumfs.img")
    notes: list[str] = []
    failures: list[str] = []
    try:
        build_disk(FS_BASE, work_image)

        def check(q, text, expects, timeout=120):
            out = strip(q.send(text, timeout))
            for exp in expects:
                if exp not in out:
                    failures.append(f"`{text}` missing {exp!r}; got:\n{out[-600:]}")
            return out

        q = Qemu(work_image)
        try:
            q.start()
            boot = strip(q.read_until(PROMPT, 180))
            if "FerrumFS mounted" not in boot:
                failures.append("boot 1 did not mount /disk")

            # ---- memfs /tmp -------------------------------------------------
            check(q, "write /tmp/shell-old memfs-rename-ok", ["write:"])
            check(q, "mv /tmp/shell-old /tmp/shell-new", ["mv:"])
            check(q, "cat /tmp/shell-new", ["memfs-rename-ok"])
            out = strip(q.send("ls /tmp", 60))
            if "shell-old" in out:
                failures.append("memfs old name still listed")
            check(q, "mv /tmp/shell-new /tmp/shell-new2", ["mv:"])
            check(q, "cat /tmp/shell-new2", ["memfs-rename-ok"])

            # ---- FerrumFS same-directory -----------------------------------
            check(q, "write /disk/rn-old.txt ferrum-rename-ok", ["write:"])
            check(q, "mv /disk/rn-old.txt /disk/rn-new.txt", ["mv:"])
            check(q, "cat /disk/rn-new.txt", ["ferrum-rename-ok"])
            out = strip(q.send("ls /disk", 60))
            if "rn-old.txt" in out:
                failures.append("FerrumFS old name still listed")

            # ---- cross-directory file move -------------------------------
            check(q, "mkdir /disk/rndir", ["mkdir:"])
            check(q, "write /disk/move.txt move-data", ["write:"])
            check(q, "mv /disk/move.txt /disk/rndir/moved.txt", ["mv:"])
            check(q, "cat /disk/rndir/moved.txt", ["move-data"])

            # ---- directory rename ----------------------------------------
            check(q, "mkdir /disk/dirA", ["mkdir:"])
            check(q, "write /disk/dirA/f.txt dir-inner", ["write:"])
            check(q, "mv /disk/dirA /disk/dirB", ["mv:"])
            check(q, "cat /disk/dirB/f.txt", ["dir-inner"])
            out = strip(q.send("ls /disk", 60))
            if "dirA/" in out:
                failures.append("directory old name still listed")

            # ---- replace an existing file --------------------------------
            check(q, "write /disk/one.txt one", ["write:"])
            check(q, "write /disk/two.txt two", ["write:"])
            check(q, "mv /disk/two.txt /disk/one.txt", ["mv:"])
            check(q, "cat /disk/one.txt", ["two"])

            # ---- native SYS_RENAME --------------------------------------
            check(q, "run /bin/renameprobe", ["RENAMEPROBE OK"], timeout=180)
            q.shutdown()
        finally:
            q.stop()

        # ---- host-side verification of the FerrumFS directory entries ----
        extract_fs(work_image, raw_out)
        for guest, want in (
            ("/rn-new.txt", b"ferrum-rename-ok\n"),
            ("/rndir/moved.txt", b"move-data\n"),
            ("/dirB/f.txt", b"dir-inner\n"),
            ("/one.txt", b"two\n"),
            ("/renameprobe-new.txt", b"rename-ferrumfs-ok"),
        ):
            host = os.path.join(workdir, "got-" + guest.replace("/", "_"))
            r = subprocess.run(
                [HOSTFS, "--image", raw_out, "--get", guest, host],
                capture_output=True, text=True, check=False,
            )
            if r.returncode != 0:
                failures.append(f"hostfs --get {guest} failed: {r.stderr.strip()}")
                continue
            with open(host, "rb") as f:
                got = f.read()
            if got != want:
                failures.append(f"hostfs {guest}: {got!r} != {want!r}")
        notes.append("hostfs read every renamed path from the FerrumFS image")

        # ---- reboot the same image and read everything back --------------
        q = Qemu(work_image)
        try:
            q.start()
            boot = strip(q.read_until(PROMPT, 180))
            if "FerrumFS mounted" not in boot:
                failures.append("boot 2 did not mount /disk")
            check(q, "cat /disk/rn-new.txt", ["ferrum-rename-ok"])
            check(q, "cat /disk/rndir/moved.txt", ["move-data"])
            check(q, "cat /disk/dirB/f.txt", ["dir-inner"])
            check(q, "cat /disk/one.txt", ["two"])
            check(q, "cat /disk/renameprobe-new.txt", ["rename-ferrumfs-ok"])
            q.shutdown()
        finally:
            q.stop()
        notes.append("boot 2: all renamed files survived reboot")
    finally:
        shutil.rmtree(workdir, ignore_errors=True)

    with open(LOG, "w") as f:
        f.write("FerrumOS VFS rename test\n")
        for n in notes:
            f.write(f"  {n}\n")
        for fail in failures:
            f.write(f"  FAIL {fail}\n")
        f.write("RESULT: FAIL\n" if failures else "RESULT: PASS\n")

    print("FerrumOS VFS rename test")
    for n in notes:
        print(f"  {n}")
    for fail in failures:
        print("  FAIL", fail)
    if failures:
        print("  RESULT: FAIL")
        print(f"  log: {LOG}")
        return 1
    print("  PASS memfs + FerrumFS mv (same-dir, cross-dir, directory, replace)")
    print("  PASS native SYS_RENAME and hostfs/reboot verification")
    print("  RESULT: PASS")
    print(f"  log: {LOG}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
