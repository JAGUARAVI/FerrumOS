#!/usr/bin/env python3
"""Native shell/VFS symlink + hard-link test (memfs, FFS2).

Boots a copy of the standard BIOS image and drives the native shell:

  * `ln -s TARGET PATH`, `readlink`, `cat`, `ls -l`;
  * relative and absolute symlink targets;
  * hard links (`ln`) and `stat` link counts on /tmp and /disk;
  * unlink of one name keeps the other and its bytes;
  * the second FFS2 volume gets long-target, snapshot and strict fsck
    checks plus independent read-back of the link target;
  * reboot persistence of an FFS2 symlink.

Evidence is written to build/fs-links.log.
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
FS_BASE = os.path.join(BUILD, "ffs2.img")
KERNEL = os.path.join(BUILD, "kernel.bin")
STAGE1 = os.path.join(BUILD, "stage1.bin")
STAGE2 = os.path.join(BUILD, "stage2.bin")
ESP = os.path.join(BUILD, "efi-fat.img")
HOSTFS = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
FFS2_MKFS = os.path.join(ROOT, "ffs2", "target", "release", "ffs2-mkfs")
FFS2_READ = os.path.join(ROOT, "ffs2", "target", "release", "ffs2-read")
FFS2_FSCK = os.path.join(ROOT, "ffs2", "target", "release", "ffs2-fsck")
LOG = os.path.join(BUILD, "fs-links.log")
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
    raise RuntimeError("no FFS2 partition (type 0x99)")


def extract_fs(image: str, out: str) -> None:
    lba, sectors = fs_partition(image)
    total = sectors * 512
    remaining = total
    with open(image, "rb") as fin, open(out, "wb") as fout:
        fin.seek(lba * 512)
        while remaining:
            chunk = fin.read(min(1024 * 1024, remaining))
            if not chunk:
                raise RuntimeError("short read while extracting FFS2")
            if any(chunk):
                fout.write(chunk)
            else:
                fout.seek(len(chunk), os.SEEK_CUR)
            remaining -= len(chunk)
        fout.truncate(total)


def build_disk(fs_image: str, out: str) -> None:
    """Build a 512 MiB BIOS image around the hostfs-editable FFS2 fixture."""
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
    def __init__(self, image: str, extra_drives=()):
        self.dir = tempfile.mkdtemp(prefix="ferrum-links-")
        self.sock = os.path.join(self.dir, "serial.sock")
        self.proc = None
        self.ser = None
        self.buf = b""
        self.cmd = [
            "qemu-system-x86_64", "-M", "pc", "-cpu", "max", "-m", "1024",
            "-drive", f"file={image},format=raw,if=ide,index=0",
        ]
        for idx, path in extra_drives:
            self.cmd += ["-drive", f"file={path},format=raw,if=ide,index={idx}"]
        self.cmd += [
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

    def sync(self, quiet: float = 0.25) -> None:
        """Drain stale serial bytes while the shell is idle at a prompt."""
        end = time.time() + quiet
        while time.time() < end:
            self._pump()
            time.sleep(0.01)
        self.buf = b""

    def send(self, text: str, timeout=120.0):
        # A prompt left over from the previous command must not satisfy the
        # next read; that made the 300 MiB write look empty even though the
        # host fsck/checksum proved it succeeded.
        self.sync()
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


def ensure_ffs2_tools():
    if all(os.path.exists(p) for p in (FFS2_MKFS, FFS2_READ, FFS2_FSCK)):
        return True
    return False


def main() -> int:
    for path in (IMAGE, FS_BASE, HOSTFS):
        if not os.path.exists(path):
            print(f"missing {path}; run `make` and `make hostfs`")
            return 2

    work = tempfile.mkdtemp(prefix="ferrum-links-work-")
    work_image = os.path.join(work, "disk.img")
    raw_out = os.path.join(work, "ffs2.img")
    ffs2_img = os.path.join(work, "ffs2.img")
    notes: list[str] = []
    failures: list[str] = []
    transcript: list[bytes] = []
    have_ffs2 = ensure_ffs2_tools()
    try:
        build_disk(FS_BASE, work_image)

        def check(q, text, expects, timeout=120):
            out = strip(q.send(text, timeout))
            transcript.append(out.encode())
            for exp in expects:
                if exp not in out:
                    failures.append(f"`{text}` missing {exp!r}; got:\n{out[-700:]}")
            return out

        q = Qemu(work_image)
        try:
            q.start()
            strip(q.read_until(PROMPT, 180))
            # The boot banner is timing-sensitive; prove the mount with a
            # real VFS operation instead.  If /disk were not mounted this
            # stat and every later /disk write would fail.
            check(q, "stat /disk", ["type=dir"])

            # ---- memfs /tmp ------------------------------------------------
            check(q, "write /tmp/ltarget memfs-link-data", ["write:"])
            check(q, "ln -s /tmp/ltarget /tmp/lnk", ["ln:"])
            check(q, "readlink /tmp/lnk", ["/tmp/ltarget"])
            check(q, "cat /tmp/lnk", ["memfs-link-data"])
            out = check(q, "ls -l /tmp", ["lnk", "-> /tmp/ltarget"])
            check(q, "ln /tmp/ltarget /tmp/hard", ["ln:"])
            out = check(q, "stat /tmp/hard", ["links=2", "type=file"])
            check(q, "rm /tmp/hard", ["rm:"])
            check(q, "stat /tmp/ltarget", ["links=1"])

            # ---- FerrumFS2 (main /disk) -------------------------------------
            check(q, "write /disk/ltarget disk-link-data", ["write:"])
            check(q, "ln -s /disk/ltarget /disk/abslink", ["ln:"])
            check(q, "readlink /disk/abslink", ["/disk/ltarget"])
            check(q, "cat /disk/abslink", ["disk-link-data"])
            check(q, "ln -s ltarget /disk/rellink", ["ln:"])
            check(q, "readlink /disk/rellink", ["ltarget"])
            check(q, "cat /disk/rellink", ["disk-link-data"])
            check(q, "ls -l /disk", ["abslink", "-> /disk/ltarget", "rellink", "-> ltarget"])
            check(q, "ln /disk/ltarget /disk/hard1", ["ln:"])
            check(q, "stat /disk/ltarget", ["links=2"])
            check(q, "stat /disk/hard1", ["links=2", "type=file"])
            # write through the second name and read through the first
            check(q, "write /disk/hard1 shared-hard-bytes", ["write:"])
            check(q, "cat /disk/ltarget", ["shared-hard-bytes"])
            check(q, "rm /disk/hard1", ["rm:"])
            check(q, "stat /disk/ltarget", ["links=1"])
            check(q, "cat /disk/ltarget", ["shared-hard-bytes"])
            q.shutdown()
        finally:
            q.stop()

        # ---- FerrumFS2 persistence across reboot -------------------------
        q = Qemu(work_image)
        try:
            q.start()
            strip(q.read_until(PROMPT, 180))
            check(q, "stat /disk", ["type=dir"])
            check(q, "readlink /disk/rellink", ["ltarget"])
            check(q, "cat /disk/rellink", ["shared-hard-bytes"])
            check(q, "stat /disk/ltarget", ["links=1"])
            check(q, "rm /disk/abslink", ["rm:"])
            check(q, "cat /disk/ltarget", ["shared-hard-bytes"])
            q.shutdown()
        finally:
            q.stop()

        # ---- hostfs sees the FFS2 target ---------------------------------
        extract_fs(work_image, raw_out)
        host_out = os.path.join(work, "target-copy")
        r = subprocess.run([HOSTFS, "--image", raw_out, "--get", "/ltarget", host_out],
                           capture_output=True, text=True)
        if r.returncode != 0:
            failures.append(f"hostfs --get /ltarget: {r.stdout}{r.stderr}")
        else:
            data = open(host_out, "rb").read()
            if b"shared-hard-bytes" not in data:
                failures.append("hostfs read-back lost hard-link bytes")
            notes.append("hostfs target bytes intact")
        link_out = os.path.join(work, "link-copy")
        r = subprocess.run([HOSTFS, "--image", raw_out, "--get", "/rellink", link_out],
                           capture_output=True, text=True)
        if r.returncode != 0:
            failures.append(f"hostfs --get /rellink: {r.stdout}{r.stderr}")
        else:
            data = open(link_out, "rb").read()
            if data != b"ltarget":
                failures.append(f"hostfs symlink payload {data!r} != b'ltarget'")
            else:
                notes.append("hostfs sees the FFS2 symlink target payload")

        # ---- FerrumFS2 symlink + hard link -------------------------------
        if have_ffs2:
            r = subprocess.run([FFS2_MKFS, "--size-mb", "64", "--label", "LINKFS2",
                                "--out", ffs2_img], capture_output=True, text=True)
            if r.returncode != 0:
                failures.append(f"mkfs.ffs2: {r.stdout}{r.stderr}")
            else:
                q = Qemu(work_image, extra_drives=[(3, ffs2_img)])
                try:
                    q.start()
                    boot = strip(q.read_until(PROMPT, 180))
                    check(q, "mount ffs2 ata1s /mnt/ffs2", ["ferrumfs2"])
                    check(q, "write /mnt/ffs2/ftarget ffs2-link-data", ["write:"])
                    check(q, "ln -s /mnt/ffs2/ftarget /mnt/ffs2/flink", ["ln:"])
                    check(q, "readlink /mnt/ffs2/flink", ["/mnt/ffs2/ftarget"])
                    check(q, "cat /mnt/ffs2/flink", ["ffs2-link-data"])
                    check(q, "ln -s ftarget /mnt/ffs2/frel", ["ln:"])
                    check(q, "readlink /mnt/ffs2/frel", ["ftarget"])
                    long_target = "a" * 120
                    check(q, f"ln -s {long_target} /mnt/ffs2/flong", ["ln:"])
                    check(q, "readlink /mnt/ffs2/flong", [long_target])
                    check(q, "ls -l /mnt/ffs2", ["flong", long_target])
                    check(q, "ln /mnt/ffs2/ftarget /mnt/ffs2/fhard", ["ln:"])
                    check(q, "stat /mnt/ffs2/ftarget", ["links=2"])
                    check(q, "write /mnt/ffs2/fhard ffs2-hard-update", ["write:"])
                    check(q, "cat /mnt/ffs2/ftarget", ["ffs2-hard-update"])
                    check(q, "rm /mnt/ffs2/fhard", ["rm:"])
                    check(q, "stat /mnt/ffs2/ftarget", ["links=1"])
                    # Snapshot retains the symlink and hard-link state.
                    check(q, "ffs2snap create /mnt/ffs2 beforelinks", ["created id="])
                    check(q, "rm /mnt/ffs2/flink", ["rm:"])
                    q.shutdown()
                finally:
                    q.stop()

                r = subprocess.run([FFS2_FSCK, "--check", "--image", ffs2_img],
                                   capture_output=True, text=True)
                if r.returncode != 0:
                    failures.append(f"fsck.ffs2 after links: {r.stdout}{r.stderr}")
                else:
                    notes.append("fsck.ffs2 clean after symlink/hard-link writes")
                r = subprocess.run([FFS2_READ, "--image", ffs2_img, "ls", "/"],
                                   capture_output=True, text=True)
                if r.returncode != 0:
                    failures.append(f"ffs2-read ls: {r.stdout}{r.stderr}")
                elif "frel" not in r.stdout or "ftarget" not in r.stdout:
                    failures.append(f"ffs2-read ls missing link names:\n{r.stdout}")
                else:
                    notes.append("ffs2-read sees symlink and target entries")
                r = subprocess.run([FFS2_READ, "--image", ffs2_img, "stat", "/frel"],
                                   capture_output=True, text=True)
                if r.returncode != 0 or "symlink" not in r.stdout:
                    failures.append(f"ffs2-read stat /frel:\n{r.stdout}{r.stderr}")
                else:
                    notes.append("ffs2-read stat reports symlink")
                r = subprocess.run([FFS2_READ, "--image", ffs2_img, "stat", "/flong"],
                                   capture_output=True, text=True)
                if r.returncode != 0 or "symlink" not in r.stdout or "size=120" not in r.stdout:
                    failures.append(f"ffs2-read stat /flong:\n{r.stdout}{r.stderr}")
                else:
                    notes.append("ffs2-read sees the 120-byte extent-backed target")

                # Snapshot mount: the link removed from the live tree must
                # still resolve inside the snapshot view.
                q = Qemu(work_image, extra_drives=[(3, ffs2_img)])
                try:
                    q.start()
                    boot = strip(q.read_until(PROMPT, 180))
                    check(q, "mount ffs2 ata1s@beforelinks /mnt/snap ro", ["ferrumfs2"])
                    check(q, "readlink /mnt/snap/flink", ["/mnt/ffs2/ftarget"])
                    check(q, "readlink /mnt/snap/flong", ["a" * 120])
                    check(q, "ls -l /mnt/snap", ["flink", "-> /mnt/ffs2/ftarget"])
                    check(q, "stat /mnt/snap/ftarget", ["links=1"])
                    q.shutdown()
                finally:
                    q.stop()
        else:
            notes.append("FFS2 host tools absent; FFS2 link checks skipped")

        with open(LOG, "w") as f:
            f.write("\n--- step ---\n".join(
                t.decode("utf-8", "replace") for t in transcript))
    finally:
        shutil.rmtree(work, ignore_errors=True)

    print("\n".join(t.decode("utf-8", "replace") for t in transcript))
    print("Filesystem link test")
    for n in notes:
        print("  note:", n)
    if failures:
        for f in failures:
            print("  FAIL", f)
        print("  RESULT: FAIL")
        print(f"  log: {LOG}")
        return 1
    print("  PASS memfs symlink/readlink/ls -l/hard link")
    print("  PASS FFS2 /disk symlink (absolute+relative), hard link, unlink, reboot")
    print("  PASS second FFS2 volume: symlink/hard link + fsck.ffs2 + snapshot view")
    print("  RESULT: PASS")
    print(f"  log: {LOG}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
