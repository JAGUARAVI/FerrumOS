#!/usr/bin/env python3
"""FAT32 rename test: same-dir, LFN growth/shrink, cross-dir, directories.

Creates a 64 MiB FAT32 image, attaches it as the primary IDE slave (``ata0s``)
next to the FerrumOS BIOS image, and drives the shell:

    mount ata0s /mnt/fat
    mv HELLO.TXT GREET.TXT                     (same directory)
    mv GREET.TXT ThisIsAVeryLongRenamedFileName.txt   (1 -> 2 LFN slots)
    mv <long> L.TXT                            (2 -> 1 slot)
    mv L.TXT SUBDIR/MOVED.TXT                  (cross-directory)
    mv SUBDIR RENAMEDDIR                       (directory)
    mv TWO.TXT ONE.TXT                         (replace existing file)

After shutdown the raw FAT image must pass ``fsck.vfat -n`` and ``mdir`` must
show only the renamed entries with the expected contents.  Evidence is written
to ``build/fs-fat-rename.log``.
"""

from __future__ import annotations

import os
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import time

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
BUILD = os.path.join(ROOT, "build")
BOOT_IMAGE = os.path.join(BUILD, "ferrum-bios.img")
LOG = os.path.join(BUILD, "fs-fat-rename.log")
PROMPT = rb"ferrum:[^\r\n]*# "
ANSI = re.compile(rb"\x1b\[[0-?]*[ -/]*[@-~]")

HELLO = b"fat rename hello\n"
INNER = b"fat rename inner\n"


def strip(data: bytes) -> str:
    return ANSI.sub(b"", data).decode("utf-8", "replace").replace("\r", "")


def run(cmd, **kw):
    return subprocess.run(cmd, capture_output=True, text=True, check=False, **kw)


def make_fat(path: str, workdir: str) -> None:
    with open(path, "wb") as f:
        f.truncate(64 * 1024 * 1024)
    r = run(["mkfs.vfat", "-F", "32", "-n", "RENAMEFAT", path])
    if r.returncode != 0:
        raise RuntimeError(f"mkfs.vfat failed: {r.stderr}")
    r = run(["mmd", "-i", path, "::/SUBDIR"])
    if r.returncode != 0:
        raise RuntimeError(f"mmd failed: {r.stderr}")
    for guest, data in (("HELLO.TXT", HELLO), ("SUBDIR/INNER.TXT", INNER)):
        host = os.path.join(workdir, guest.replace("/", "_"))
        with open(host, "wb") as f:
            f.write(data)
        r = run(["mcopy", "-o", "-i", path, host, "::/" + guest])
        if r.returncode != 0:
            raise RuntimeError(f"mcopy {guest} failed: {r.stderr}")


class Qemu:
    def __init__(self, boot: str, fat: str):
        self.dir = tempfile.mkdtemp(prefix="ferrum-rename-")
        self.sock = os.path.join(self.dir, "serial.sock")
        self.proc = None
        self.ser = None
        self.buf = b""
        self.cmd = [
            "qemu-system-x86_64", "-M", "pc", "-cpu", "max", "-m", "1024",
            "-drive", f"file={boot},format=raw,if=ide,index=0",
            "-drive", f"file={fat},format=raw,if=ide,index=1",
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
    if not os.path.exists(BOOT_IMAGE):
        print(f"missing {BOOT_IMAGE}; run `make` first")
        return 2
    for tool in ("mkfs.vfat", "mcopy", "mmd", "mdir", "mtype", "fsck.vfat"):
        if shutil.which(tool) is None:
            print(f"missing host tool {tool}")
            return 2

    workdir = tempfile.mkdtemp(prefix="ferrum-rename-work-")
    fat = os.path.join(workdir, "fat.img")
    notes: list[str] = []
    failures: list[str] = []
    try:
        make_fat(fat, workdir)
        q = Qemu(BOOT_IMAGE, fat)
        try:
            q.start()
            boot = strip(q.read_until(PROMPT, 180))
            if "KERNEL PANIC" in boot:
                failures.append("boot panicked")

            def cmd(text, expects, timeout=120):
                out = strip(q.send(text, timeout))
                for exp in expects:
                    if exp not in out:
                        failures.append(f"`{text}` missing {exp!r}; got:\n{out[-600:]}")
                return out

            cmd("mkdir /mnt", ["mkdir:"])
            cmd("mkdir /mnt/fat", ["mkdir:"])
            cmd("mount ata0s /mnt/fat", ["fat32"])
            cmd("cat /mnt/fat/HELLO.TXT", ["fat rename hello"])

            # same directory, 8.3 -> 8.3
            cmd("mv /mnt/fat/HELLO.TXT /mnt/fat/GREET.TXT", ["mv:"])
            cmd("cat /mnt/fat/GREET.TXT", ["fat rename hello"])
            out = cmd("ls /mnt/fat", ["GREET.TXT"])
            if "HELLO.TXT" in out:
                failures.append("same-dir rename left HELLO.TXT visible")

            # 1 LFN slot -> 2 slots
            long_name = "ThisIsAVeryLongRenamedFileName.txt"
            cmd(f"mv /mnt/fat/GREET.TXT /mnt/fat/{long_name}", ["mv:"])
            cmd(f"cat /mnt/fat/{long_name}", ["fat rename hello"])
            cmd("ls /mnt/fat", [long_name])

            # 2 slots -> short 8.3
            cmd("mv /mnt/fat/" + long_name + " /mnt/fat/L.TXT", ["mv:"])
            cmd("cat /mnt/fat/L.TXT", ["fat rename hello"])

            # cross-directory move
            cmd("mv /mnt/fat/L.TXT /mnt/fat/SUBDIR/MOVED.TXT", ["mv:"])
            cmd("cat /mnt/fat/SUBDIR/MOVED.TXT", ["fat rename hello"])
            cmd("cat /mnt/fat/SUBDIR/INNER.TXT", ["fat rename inner"])

            # directory rename
            cmd("mv /mnt/fat/SUBDIR /mnt/fat/RENAMEDDIR", ["mv:"])
            cmd("cat /mnt/fat/RENAMEDDIR/MOVED.TXT", ["fat rename hello"])
            cmd("cat /mnt/fat/RENAMEDDIR/INNER.TXT", ["fat rename inner"])
            cmd("ls /mnt/fat", ["RENAMEDDIR/"])

            # replace an existing file (POSIX rename semantics through the VFS)
            cmd("write /mnt/fat/ONE.TXT old-one", ["write:"])
            cmd("write /mnt/fat/TWO.TXT new-two", ["write:"])
            cmd("mv /mnt/fat/TWO.TXT /mnt/fat/ONE.TXT", ["mv:"])
            cmd("cat /mnt/fat/ONE.TXT", ["new-two"])

            # missing source is an error, not a silent success
            out = strip(q.send("mv /mnt/fat/NO-SUCH.TXT /mnt/fat/X.TXT", 60))
            if "mv:" in out and "NotFound" not in out:
                failures.append(f"missing-source mv returned unexpected output: {out[-300:]}")
            q.shutdown()
        finally:
            q.stop()

        fsck = run(["fsck.vfat", "-n", fat])
        notes.append(f"fsck.vfat -n rc={fsck.returncode}")
        if fsck.returncode != 0:
            failures.append(f"fsck.vfat rejected the image: {fsck.stdout}{fsck.stderr}")
        md = run(["mdir", "-i", fat, "::/"])
        notes.append("host mdir:\n" + md.stdout)
        for want in ("RENAMEDDIR", "ONE"):
            if want not in md.stdout:
                failures.append(f"mdir missing {want}")
        for gone in ("HELLO", "GREET", "SUBDIR"):
            if gone in md.stdout:
                failures.append(f"mdir still shows old name {gone}")
        mt = run(["mtype", "-i", fat, "::/RENAMEDDIR/MOVED.TXT"])
        if mt.returncode != 0 or mt.stdout.strip().encode() != HELLO.strip():
            failures.append(f"mtype MOVED.TXT mismatch: {mt.stdout!r}")
        mt = run(["mtype", "-i", fat, "::/ONE.TXT"])
        if mt.returncode != 0 or mt.stdout.strip() != "new-two":
            failures.append(f"mtype ONE.TXT mismatch: {mt.stdout!r}")
    finally:
        shutil.rmtree(workdir, ignore_errors=True)

    with open(LOG, "w") as f:
        f.write("FerrumOS FAT32 rename test\n")
        for n in notes:
            f.write(f"  {n}\n")
        for fail in failures:
            f.write(f"  FAIL {fail}\n")
        f.write("RESULT: FAIL\n" if failures else "RESULT: PASS\n")

    print("FerrumOS FAT32 rename test")
    for n in notes:
        print(f"  {n}")
    for fail in failures:
        print("  FAIL", fail)
    if failures:
        print("  RESULT: FAIL")
        print(f"  log: {LOG}")
        return 1
    print("  PASS same-dir, LFN grow/shrink, cross-dir, directory rename")
    print("  PASS destination replacement and fsck.vfat clean")
    print("  RESULT: PASS")
    print(f"  log: {LOG}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
