#!/usr/bin/env python3
"""AHCI/NVMe scratch-disk mount test (q35).

The boot disk stays on the emulated AHCI controller.  A second AHCI port and
an NVMe namespace carry host-created FAT32 scratch images.  The guest mounts
both through the shared block layer (`mouse`-free, q35, no KVM), reads a file
from each, and prints the `blk` inventory.  The boot image's sha256 is checked
before and after to prove the boot disk was not written.

AHCI is mandatory; NVMe is asserted when QEMU exposes it (it does with the
`nvme` device used here).  Evidence: build/fs-ahci-nvme.log.
"""

import hashlib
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
BOOT = os.path.join(BUILD, "ferrum-bios.img")
LOG = os.path.join(BUILD, "fs-ahci-nvme.log")
PROMPT = rb"ferrum:[^\r\n]*# "
ANSI = re.compile(rb"\x1b\[[0-?]*[ -/]*[@-~]")


def strip(data: bytes) -> str:
    return ANSI.sub(b"", data).decode("utf-8", "replace").replace("\r", "")


def run(cmd):
    return subprocess.run(cmd, capture_output=True, text=True, check=False)


def sha256(path: str) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as f:
        while True:
            b = f.read(1024 * 1024)
            if not b:
                break
            h.update(b)
    return h.hexdigest()


def make_fat(path: str, payload: bytes) -> None:
    with open(path, "wb") as f:
        f.truncate(64 * 1024 * 1024)
    r = run(["mkfs.vfat", "-F", "32", "-n", "SCRATCH", path])
    if r.returncode != 0:
        raise RuntimeError(f"mkfs.vfat: {r.stderr}")
    host = path + ".payload"
    with open(host, "wb") as f:
        f.write(payload)
    r = run(["mcopy", "-o", "-i", path, host, "::/SCRATCH.TXT"])
    if r.returncode != 0:
        raise RuntimeError(f"mcopy: {r.stderr}")


class Qemu:
    def __init__(self, boot: str, ahci: str, nvme: str):
        self.dir = tempfile.mkdtemp(prefix="ferrum-ahci-")
        self.sock = os.path.join(self.dir, "serial.sock")
        self.cmd = [
            "qemu-system-x86_64", "-M", "q35", "-cpu", "max", "-m", "1024",
            "-drive", f"file={boot},format=raw,if=ide,index=0",
            "-drive", f"file={ahci},format=raw,if=ide,index=1",
            "-drive", f"file={nvme},format=raw,if=none,id=nvmedisk",
            "-device", "nvme,drive=nvmedisk,serial=FERRUMTEST",
            "-nic", "none", "-display", "none", "-no-reboot",
            "-serial", f"unix:{self.sock},server=on,wait=on",
        ]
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
        raise RuntimeError("cannot connect to QEMU serial socket")

    def _pump(self):
        try:
            data = self.ser.recv(1024 * 1024)
            if data:
                self.buf += data
        except socket.timeout:
            pass

    def read_until(self, pattern, timeout):
        end = time.time() + timeout
        while time.time() < end:
            m = re.search(pattern, self.buf)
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
    work = tempfile.mkdtemp(prefix="ferrum-ahci-work-")
    notes, failures = [], []
    boot_hash = sha256(BOOT)
    try:
        ahci = os.path.join(work, "ahci-fat.img")
        nvme = os.path.join(work, "nvme-fat.img")
        make_fat(ahci, b"ahci scratch ok\n")
        make_fat(nvme, b"nvme scratch ok\n")

        q = Qemu(BOOT, ahci, nvme)
        q.start()
        try:
            boot = strip(q.read_until(PROMPT, 240))
            for marker in (
                "FerrumFS2 mounted at /disk",
                "FAT32 mounted read-only at /esp",
                "ahci: port 0",
                "ahci: port 1",
                "nvme: QEMU NVMe",
            ):
                if marker not in boot:
                    failures.append(f"boot missing {marker!r}")
            notes.append("boot: /disk and /esp mounted through AHCI; NVMe initialised")

            def cmd(text, expects, timeout=180):
                out = strip(q.send(text, timeout))
                for exp in expects:
                    if exp not in out:
                        failures.append(f"`{text}` missing {exp!r}; got:\n{out[-600:]}")
                return out

            out = cmd("blk", ["ahci0", "ahci1", "nvme0", "ahci1:0", "nvme0:0"])
            notes.append("block inventory:\n" + out)
            for d in ("/mnt", "/mnt/ahci", "/mnt/nvme"):
                cmd(f"mkdir {d}", ["mkdir:"])
            cmd("mount ahci1 /mnt/ahci", ["fat32"])
            cmd("cat /mnt/ahci/SCRATCH.TXT", ["ahci scratch ok"])
            cmd("mount nvme0 /mnt/nvme", ["fat32"])
            cmd("cat /mnt/nvme/SCRATCH.TXT", ["nvme scratch ok"])
            out = cmd("mounts", ["/disk", "/esp", "/mnt/ahci", "/mnt/nvme"])
            notes.append("mounts:\n" + out)
            cmd("umount /mnt/nvme", ["device busy", "EBUSY"])
        finally:
            q.stop()
        after = sha256(BOOT)
        if after != boot_hash:
            failures.append("boot disk changed: AHCI/NVMe scratch test wrote it")
        else:
            notes.append("boot disk sha256 unchanged after scratch mounts")
    finally:
        shutil.rmtree(work, ignore_errors=True)

    with open(LOG, "w") as f:
        f.write("FerrumOS AHCI/NVMe scratch mount test\n")
        for n in notes:
            f.write(f"  {n}\n")
        for fail in failures:
            f.write(f"  FAIL {fail}\n")
        f.write("RESULT: FAIL\n" if failures else "RESULT: PASS\n")

    print("FerrumOS AHCI/NVMe scratch mount test")
    for n in notes:
        print(f"  {n}")
    if failures:
        for fail in failures:
            print("  FAIL", fail)
        print("  RESULT: FAIL")
        print(f"  log: {LOG}")
        return 1
    print("  PASS AHCI scratch FAT32 mounted and read")
    print("  PASS NVMe scratch FAT32 mounted and read through the block layer")
    print("  PASS boot disk untouched (sha256)")
    print("  RESULT: PASS")
    print(f"  log: {LOG}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
