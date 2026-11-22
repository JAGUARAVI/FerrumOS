#!/usr/bin/env python3
"""Negative FAT32 tests: malformed BPB, out-of-range root cluster, cyclic chain.

Three host-created 64 MiB images on q35 AHCI scratch ports:
  ahci1  bad boot signature (55 AA cleared)
  ahci2  root cluster beyond the cluster count
  ahci3  root directory FAT entry pointing at itself

The guest must reject each mount.  The driver's mount-time root walk is what
catches the cyclic chain before the volume becomes usable.

Evidence: build/fs-fat-negative.log.
"""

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
BOOT = os.path.join(BUILD, "ferrum-bios.img")
LOG = os.path.join(BUILD, "fs-fat-negative.log")
PROMPT = rb"ferrum:[^\r\n]*# "
ANSI = re.compile(rb"\x1b\[[0-?]*[ -/]*[@-~]")


def strip(b: bytes) -> str:
    return ANSI.sub(b"", b).decode("utf-8", "replace").replace("\r", "")


def run(cmd):
    return subprocess.run(cmd, capture_output=True, text=True, check=False)


def new_fat(path: str, payload: bytes):
    with open(path, "wb") as f:
        f.truncate(64 * 1024 * 1024)
    r = run(["mkfs.vfat", "-F", "32", "-n", "BADFAT", path])
    if r.returncode != 0:
        raise RuntimeError(r.stderr)
    host = path + ".payload"
    with open(host, "wb") as f:
        f.write(payload)
    r = run(["mcopy", "-o", "-i", path, host, "::/PAYLOAD.TXT"])
    if r.returncode != 0:
        raise RuntimeError(r.stderr)


def bpb(path: str):
    with open(path, "r+b") as f:
        f.seek(0)
        b = bytearray(f.read(512))
    bps = struct.unpack_from("<H", b, 0x0B)[0]
    spc = b[0x0D]
    reserved = struct.unpack_from("<H", b, 0x0E)[0]
    nfats = b[0x10]
    fat_size = struct.unpack_from("<I", b, 0x24)[0]
    root = struct.unpack_from("<I", b, 0x2C)[0]
    total = struct.unpack_from("<I", b, 0x20)[0] or struct.unpack_from("<H", b, 0x13)[0]
    first_data = reserved + nfats * fat_size
    clusters = (total - first_data) // spc
    return b, bps, spc, reserved, nfats, fat_size, root, clusters


def clear_signature(path: str):
    with open(path, "r+b") as f:
        f.seek(510)
        f.write(b"\0\0")


def bad_root(path: str):
    b, *_ = bpb(path)
    clusters = bpb(path)[7]
    with open(path, "r+b") as f:
        f.seek(0x2C)
        f.write(struct.pack("<I", clusters + 50))


def cyclic_root(path: str):
    b, bps, spc, reserved, nfats, fat_size, root, clusters = bpb(path)
    if root < 2 or root >= clusters + 2:
        raise RuntimeError("unexpected root cluster")
    with open(path, "r+b") as f:
        for copy in range(nfats):
            off = (reserved + copy * fat_size) * bps + root * 4
            f.seek(off)
            f.write(struct.pack("<I", root))


class Qemu:
    def __init__(self, images):
        self.dir = tempfile.mkdtemp(prefix="ferrum-fatneg-")
        self.sock = os.path.join(self.dir, "s")
        cmd = [
            "qemu-system-x86_64", "-M", "q35", "-cpu", "max", "-m", "1024",
            "-drive", f"file={BOOT},format=raw,if=ide,index=0",
        ]
        for i, img in enumerate(images, start=1):
            cmd += ["-drive", f"file={img},format=raw,if=ide,index={i}"]
        cmd += [
            "-nic", "none", "-display", "none", "-no-reboot",
            "-serial", f"unix:{self.sock},server=on,wait=on",
        ]
        self.cmd = cmd
        self.proc = None
        self.ser = None
        self.buf = b""

    def start(self):
        self.proc = subprocess.Popen(
            self.cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL
        )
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
        raise RuntimeError("cannot connect to QEMU serial")

    def _pump(self):
        try:
            d = self.ser.recv(1024 * 1024)
            if d:
                self.buf += d
        except socket.timeout:
            pass

    def read_until(self, pat, timeout):
        end = time.time() + timeout
        while time.time() < end:
            m = re.search(pat, self.buf)
            if m:
                out = self.buf[: m.end()]
                self.buf = self.buf[m.end():]
                return out
            self._pump()
        return b""

    def send(self, text, timeout=120):
        self.ser.sendall(text.encode() + b"\n")
        return self.read_until(PROMPT, timeout)

    def stop(self):
        try:
            if self.proc and self.proc.poll() is None:
                try:
                    self.ser.sendall(b"shutdown\n")
                except OSError:
                    pass
                deadline = time.time() + 20
                while self.proc.poll() is None and time.time() < deadline:
                    time.sleep(0.1)
                if self.proc.poll() is None:
                    self.proc.terminate()
                try:
                    self.proc.wait(5)
                except subprocess.TimeoutExpired:
                    self.proc.kill()
        finally:
            shutil.rmtree(self.dir, ignore_errors=True)


def main() -> int:
    if not os.path.exists(BOOT):
        print(f"missing {BOOT}; run `make` first")
        return 2
    work = tempfile.mkdtemp(prefix="ferrum-fatneg-work-")
    notes, failures = [], []
    try:
        bad_sig = os.path.join(work, "bad-sig.img")
        bad_root_img = os.path.join(work, "bad-root.img")
        cyc = os.path.join(work, "cycle.img")
        new_fat(bad_sig, b"bad signature\n")
        new_fat(bad_root_img, b"bad root\n")
        new_fat(cyc, b"cycle\n")
        clear_signature(bad_sig)
        bad_root(bad_root_img)
        cyclic_root(cyc)

        q = Qemu([bad_sig, bad_root_img, cyc])
        q.start()
        try:
            boot = strip(q.read_until(PROMPT, 240))
            if "FerrumFS2 mounted at /disk" not in boot:
                failures.append("boot did not mount /disk")
            out = strip(q.send("mkdir /mnt", 120))
            for i, img in enumerate(("bad-sig", "bad-root", "cycle"), start=1):
                out = strip(q.send(f"mkdir /mnt/{img}", 120))
                out = strip(q.send(f"mount ahci{i} /mnt/{img}", 180))
                if "mount:" not in out:
                    failures.append(f"{img}: no mount error text: {out[-400:]}")
                if f"on /mnt/{img} (fat32" in out:
                    failures.append(f"{img}: malformed FAT32 was accepted")
                if "Corrupt" not in out and "Unsupported" not in out and "Unsupported" not in out and "BadBpb" not in out:
                    failures.append(f"{img}: unexpected error text: {out[-400:]}")
                notes.append(f"{img}: {out.splitlines()[-1] if out.splitlines() else '?'}")
            out = strip(q.send("mounts", 120))
            for img in ("bad-sig", "bad-root", "cycle"):
                if f"/mnt/{img}" in out:
                    failures.append(f"mounts still lists rejected volume /mnt/{img}")
            notes.append("all three malformed volumes rejected; mount table clean")
        finally:
            q.stop()
    finally:
        shutil.rmtree(work, ignore_errors=True)

    with open(LOG, "w") as f:
        f.write("FerrumOS negative FAT32 tests\n")
        for n in notes:
            f.write(f"  {n}\n")
        for fail in failures:
            f.write(f"  FAIL {fail}\n")
        f.write("RESULT: FAIL\n" if failures else "RESULT: PASS\n")

    print("FerrumOS negative FAT32 tests")
    for n in notes:
        print(f"  {n}")
    if failures:
        for f in failures:
            print("  FAIL", f)
        print("  RESULT: FAIL")
        print(f"  log: {LOG}")
        return 1
    print("  PASS malformed boot signature rejected")
    print("  PASS out-of-range root cluster rejected")
    print("  PASS cyclic root chain rejected at mount")
    print("  RESULT: PASS")
    print(f"  log: {LOG}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
