#!/usr/bin/env python3
"""FerrumFS persistence test: write, reboot the same image, read it again.

Uses the BIOS image on the i440fx machine type because its primary IDE
controller exposes the ATA PIO interface the Rust driver implements.  QEMU
TCG is used (no KVM needed).

The test builds a 512 MiB image around a FerrumFS partition that already
contains an 8 MiB file written by `hostfs` (which includes the kernel's
ferrumfs.rs verbatim).  The guest then:

  * writes and reads a small file through /disk,
  * runs a native test program that reads the whole 8 MiB file through the
    kernel VFS and prints its length + FNV-1a checksum before and after a
    reboot,
  * and the partition is extracted afterwards for `hostfs --get` + sha256.

The 8 MiB payload is well past the old 4,243,456-byte direct+indirect limit,
so both the kernel read path and the hostfs write path must traverse the
double-indirect tree, and the checksums before/after reboot prove it is
durable.
"""

import hashlib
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
IMAGE = os.path.join(ROOT, "build", "ferrum-bios.img")
FS_IMAGE = os.path.join(ROOT, "build", "ferrumfs.img")
KERNEL = os.path.join(ROOT, "build", "kernel.bin")
STAGE1 = os.path.join(ROOT, "build", "stage1.bin")
STAGE2 = os.path.join(ROOT, "build", "stage2.bin")
ESP = os.path.join(ROOT, "build", "efi-fat.img")
HOSTFS = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
LOG = os.path.join(ROOT, "build", "fs-persistence.log")
PROMPT = rb"ferrum:/# "

sys.path.insert(0, HERE)
from large_pattern import fnv64, make_pattern  # noqa: E402

SMALL_TEXT = "persistent-ferrumfs"


def connect(path, timeout=20.0):
    deadline = time.time() + timeout
    last = None
    while time.time() < deadline:
        try:
            s = socket.socket(socket.AF_UNIX)
            s.connect(path)
            s.settimeout(0.05)
            return s
        except OSError as e:
            last = e
            time.sleep(0.05)
    raise RuntimeError(f"cannot connect {path}: {last}")


class Qemu:
    def __init__(self, image):
        self.dir = tempfile.mkdtemp(prefix="ferrum-fs-")
        self.sock = os.path.join(self.dir, "serial.sock")
        self.mon = os.path.join(self.dir, "monitor.sock")
        self.image = image
        self.proc = None
        self.ser = None
        self.buf = b""
        self.transcript = b""

    def start(self):
        cmd = [
            "qemu-system-x86_64", "-M", "pc", "-cpu", "max", "-m", "1024",
            "-drive", f"file={self.image},format=raw,if=ide",
            "-nic", "none", "-display", "none", "-no-reboot",
            "-serial", f"unix:{self.sock},server=on,wait=on",
            "-monitor", f"unix:{self.mon},server=on,wait=off",
        ]
        self.proc = subprocess.Popen(cmd, stdout=subprocess.DEVNULL,
                                     stderr=subprocess.DEVNULL)
        self.ser = connect(self.sock)

    def hmp(self, command: str, wait: float = 0.5) -> str:
        """Read kernel state when a guest stops responding."""
        try:
            m = socket.socket(socket.AF_UNIX)
            m.connect(self.mon)
            m.settimeout(0.2)
            time.sleep(0.1)
            try:
                m.recv(65536)
            except socket.timeout:
                pass
            m.sendall(command.encode() + b"\n")
            end = time.time() + wait
            out = bytearray()
            while time.time() < end:
                try:
                    d = m.recv(65536)
                    if not d:
                        break
                    out.extend(d)
                except socket.timeout:
                    continue
            m.close()
            return re.sub(r"\x1b\[[0-9;]*[A-Za-z]", "",
                          out.decode("utf-8", "replace"))
        except OSError as e:
            return f"<monitor unavailable: {e}>\n"

    def _pump(self):
        try:
            d = self.ser.recv(1024 * 1024)
            if d:
                self.buf += d
                self.transcript += d
        except socket.timeout:
            pass

    def read_until(self, pattern, timeout=30.0):
        """Return bytes through the first match, keeping the remainder buffered."""
        end = time.time() + timeout
        while time.time() < end:
            m = re.search(pattern, self.buf)
            if m:
                out = self.buf[:m.end()]
                self.buf = self.buf[m.end():]
                return out
            self._pump()
        # A timeout must still expose what the guest printed; returning b""
        # hides the only evidence for a slow/failed read.
        out = self.buf
        self.buf = b""
        return out

    def send(self, text):
        # Echo-synchronise each byte: a TCG guest under host load can overrun
        # the 16550 FIFO if a whole command line arrives in one burst.
        for ch in (text + "\n").encode():
            start = len(self.buf)
            self.ser.sendall(bytes([ch]))
            want = b"\n" if ch == 0x0A else bytes([ch])
            deadline = time.time() + 60.0
            seen = False
            while time.time() < deadline:
                if want in self.buf[start:]:
                    seen = True
                    break
                self._pump()
            if not seen:
                raise RuntimeError(f"serial echo timeout after {text!r}")

    def shutdown(self):
        # A loaded TCG guest can miss the per-byte echo bound even though it
        # is still running.  Never turn that into a traceback that discards
        # the guest checksum evidence: try, then stop the VM and let the
        # caller report the file/checksum result it actually observed.
        try:
            self.send("shutdown")
        except RuntimeError:
            pass
        deadline = time.time() + 20
        while self.proc.poll() is None and time.time() < deadline:
            time.sleep(0.1)
        self.stop()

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


def sparse_copy(src, dst):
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


def build_disk(fs_image, out):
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
        check=True,
    )
    subprocess.run(
        [
            sys.executable, os.path.join(ROOT, "tests", "net", "fix_layout.py"),
            "--image", out, "--kernel", KERNEL, "--esp", ESP,
            "--size-mb", "512",
        ],
        check=True,
    )


def fs_partition(image):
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


def extract_fs(image, out):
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


def hostfs_get(image, guest, host_out):
    r = subprocess.run(
        [HOSTFS, "--image", image, "--get", guest, host_out],
        capture_output=True, text=True, check=False,
    )
    return r


def build_reader(workdir):
    """Compile tests/fs/large_reader.rs with the userland build flags."""
    rustc = os.environ.get("RUSTC") or shutil.which("rustc")
    if not rustc:
        cargo_bin = os.path.expanduser("~/.cargo/bin/rustc")
        if os.path.exists(cargo_bin):
            rustc = cargo_bin
    if not rustc:
        raise RuntimeError("rustc not found (needed to build the large-file reader)")
    src = os.path.join(HERE, "large_reader.rs")
    ld = os.path.join(ROOT, "user", "user.ld")
    out = os.path.join(workdir, "large_reader.elf")
    cmd = [
        rustc, "--edition", "2021", "--crate-type", "bin",
        "--target", "x86_64-unknown-linux-gnu",
        "-C", "opt-level=2", "-C", "panic=abort", "-C", "debuginfo=0",
        "-C", "strip=debuginfo", "-C", "codegen-units=1",
        "-C", "relocation-model=static", "-C", "code-model=large",
        "-C", "no-redzone=yes", "-C", "force-frame-pointers=no",
        "-C", f"link-arg=-T{ld}", "-C", "link-arg=-nostdlib",
        "-C", "link-arg=-no-pie", "-C", "link-arg=-Wl,--no-dynamic-linker",
        "-C", "link-arg=-Wl,--build-id=none",
        "-C", "link-arg=-Wl,-z,noexecstack",
        "-C", "link-arg=-Wl,--gc-sections",
        "-o", out, src,
    ]
    r = subprocess.run(cmd, capture_output=True, text=True, check=False)
    if r.returncode != 0:
        raise RuntimeError(f"large_reader build failed:\n{r.stderr}")
    validate = os.path.join(ROOT, "user", "validate.sh")
    if os.path.exists(validate):
        v = subprocess.run(
            [validate, out], capture_output=True, text=True, check=False
        )
        if v.returncode != 0:
            raise RuntimeError(f"large_reader validation failed:\n{v.stdout}{v.stderr}")
    return out


def main():
    for path in (IMAGE, FS_IMAGE, HOSTFS):
        if not os.path.exists(path):
            print(f"missing {path}; run `make` and `make hostfs`")
            return 2

    data = make_pattern()
    want = hashlib.sha256(data).hexdigest()
    want_fnv = f"{fnv64(data):016x}"
    small_expected = (SMALL_TEXT + "\n").encode()
    failures = []
    notes = []
    workdir = tempfile.mkdtemp(prefix="ferrum-fs-work-")
    work_image = os.path.join(workdir, "disk.img")
    raw_in = os.path.join(workdir, "ferrumfs-in.img")
    raw_out = os.path.join(workdir, "ferrumfs-out.img")

    try:
        # Seed the FerrumFS image with the 8 MiB file and the reader ELF via
        # hostfs (which includes the kernel's ferrumfs.rs verbatim).
        sparse_copy(FS_IMAGE, raw_in)
        host_file = os.path.join(workdir, "large.bin")
        with open(host_file, "wb") as f:
            f.write(data)
        put = subprocess.run(
            [HOSTFS, "--image", raw_in, "--put", host_file, "/persist/large.bin"],
            capture_output=True, text=True, check=False,
        )
        print(put.stdout.strip())
        if put.returncode != 0:
            failures.append(f"hostfs --put failed: {put.stderr.strip()}")

        reader = build_reader(workdir)
        put_reader = subprocess.run(
            [HOSTFS, "--image", raw_in, "--put", reader, "/bin/large_reader"],
            capture_output=True, text=True, check=False,
        )
        print(put_reader.stdout.strip())
        if put_reader.returncode != 0:
            failures.append(f"hostfs --put reader failed: {put_reader.stderr.strip()}")
        build_disk(raw_in, work_image)
        notes.append(f"built {work_image} around the seeded 384 MiB FerrumFS")

        # ---- first boot: mount, kernel writes a small file, reads both ----
        q = Qemu(work_image)
        try:
            q.start()
            # TCG with a loaded host can take several minutes to reach the prompt.
            boot = q.read_until(PROMPT, 600)
            if b"FerrumFS mounted" not in boot:
                failures.append("filesystem did not mount")
            if b"persistent FerrumFS attached at /disk" not in boot:
                failures.append("filesystem did not attach to the VFS")
            if b"(384 MiB" not in boot:
                failures.append("kernel did not report the 384 MiB partition")
            notes.append("boot 1: FerrumFS mounted at /disk (384 MiB)")

            q.send("mkdir /disk/persist")
            q.read_until(PROMPT, 20)
            q.send(f"write /disk/persist/proof.txt {SMALL_TEXT}")
            q.read_until(PROMPT, 20)
            q.send("cat /disk/persist/proof.txt")
            small1 = q.read_until(PROMPT, 20)
            if SMALL_TEXT.encode() not in small1:
                failures.append("first small-file read failed")

            q.send("run /disk/bin/large_reader")
            # The native file_read path caps every read at 512 bytes and the
            # FFS1 mount currently bypasses the page cache, so an 8 MiB
            # sequential read generates ~300 MiB of ATA PIO traffic (measured
            # via QMP blockstats).  This is a correctness bound for that known
            # slow path, not a performance gate; the FNV checksum must match.
            large1 = q.read_until(PROMPT, 3600)
            m = re.search(rb"LARGE-READ len=(\d+) fnv64=([0-9a-f]{16})", large1)
            if not m:
                failures.append(
                    "boot 1: large_reader produced no checksum: "
                    f"{large1[-400:]!r}"
                )
                notes.append("boot 1 monitor at large-read failure:\n"
                             + q.hmp("info registers")
                             + q.hmp("info blockstats"))
            else:
                got_len = int(m.group(1))
                got_fnv = m.group(2).decode()
                notes.append(
                    f"boot 1: large_reader len={got_len} fnv64={got_fnv}"
                )
                if got_len != len(data):
                    failures.append(
                        f"boot 1: read {got_len} of {len(data)} large-file bytes"
                    )
                if got_fnv != want_fnv:
                    failures.append("boot 1: large-file fnv64 mismatch")
            q.shutdown()
        finally:
            with open(os.path.join(ROOT, "build",
                                   "fs-persistence-boot1-serial.log"), "wb") as f:
                f.write(q.transcript)
            q.stop()

        # ---- second boot: the same file must still be there ----
        q2 = Qemu(work_image)
        try:
            q2.start()
            boot2 = q2.read_until(PROMPT, 600)
            if b"FerrumFS mounted" not in boot2:
                failures.append("filesystem did not mount after reboot")
            q2.send("cat /disk/persist/proof.txt")
            small2 = q2.read_until(PROMPT, 20)
            if SMALL_TEXT.encode() not in small2:
                failures.append("small file lost across reboot")

            q2.send("run /disk/bin/large_reader")
            large2 = q2.read_until(PROMPT, 3600)
            m = re.search(rb"LARGE-READ len=(\d+) fnv64=([0-9a-f]{16})", large2)
            if not m:
                failures.append(
                    "boot 2: large_reader produced no checksum: "
                    f"{large2[-400:]!r}"
                )
                notes.append("boot 2 monitor at large-read failure:\n"
                             + q2.hmp("info registers")
                             + q2.hmp("info blockstats"))
            else:
                got_len = int(m.group(1))
                got_fnv = m.group(2).decode()
                notes.append(
                    f"boot 2: large_reader len={got_len} fnv64={got_fnv}"
                )
                if got_len != len(data) or got_fnv != want_fnv:
                    failures.append("post-reboot large-file fnv64 mismatch")
            q2.shutdown()
        finally:
            with open(os.path.join(ROOT, "build",
                                   "fs-persistence-boot2-serial.log"), "wb") as f:
                f.write(q2.transcript)
            q2.stop()

        # ---- host extraction from the image the guest just used ----
        extract_fs(work_image, raw_out)
        got_small = os.path.join(workdir, "proof.txt")
        r = hostfs_get(raw_out, "/persist/proof.txt", got_small)
        if r.returncode != 0:
            failures.append(f"hostfs --get proof.txt failed: {r.stderr.strip()}")
        else:
            with open(got_small, "rb") as f:
                content = f.read()
            if content != small_expected:
                failures.append(
                    f"hostfs proof.txt mismatch: {content!r} != {small_expected!r}"
                )
            else:
                notes.append("hostfs --get proof.txt matches the kernel write")

        got_large = os.path.join(workdir, "large-out.bin")
        r = hostfs_get(raw_out, "/persist/large.bin", got_large)
        if r.returncode != 0:
            failures.append(f"hostfs --get large.bin failed: {r.stderr.strip()}")
        else:
            with open(got_large, "rb") as f:
                content = f.read()
            h3 = hashlib.sha256(content).hexdigest()
            notes.append(f"hostfs --get large-file sha256={h3}")
            if len(content) != len(data) or h3 != want:
                failures.append("hostfs-extracted large-file sha256 mismatch")
    finally:
        shutil.rmtree(workdir, ignore_errors=True)

    with open(LOG, "w") as f:
        f.write("FerrumFS large-file persistence test\n")
        f.write(f"payload: {len(data)} bytes, sha256={want}\n")
        for n in notes:
            f.write(f"  {n}\n")
        for fail in failures:
            f.write(f"  FAIL {fail}\n")
        f.write("RESULT: FAIL\n" if failures else "RESULT: PASS\n")

    print()
    print("FerrumFS large-file persistence test")
    print(f"  payload: {len(data)} bytes (> 4,243,456), sha256={want}")
    for n in notes:
        print(f"  {n}")
    if failures:
        for f in failures:
            print("  FAIL", f)
        print("  RESULT: FAIL")
        return 1
    print("  PASS mount, 8 MiB double-indirect read, reboot, hostfs extract")
    print("  RESULT: PASS")
    print(f"  log: {LOG}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
