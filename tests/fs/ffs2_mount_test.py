#!/usr/bin/env python3
"""FerrumFS2 read-only kernel mount test (ATA + AHCI + NVMe).

The test builds real host FFS2 images with `ffs2/bin/mkfs.ffs2` and
`ffs2/bin/ffs2-write`, attaches them as scratch disks, boots FerrumOS, and
mounts them through the A14 block/mount layer:

  * BIOS/pc: raw 64 MiB FFS2 on ata1s, plus corrupt images on ata0s/ata1m
    (bad CRC, bad magic, bad version, unsupported feature, cyclic B-tree,
    out-of-range extent, non-4K volume) and a partition-formatted image.
  * q35: the same content on ahci1 and nvme0, proving the adapter is not
    ATA-specific.

Reads are verified against host-computed bytes (inline file, multi-block file,
subdirectory, sparse/unwritten blocks).  These mounts are explicitly `ro`, and
writes must fail with EROFS.  Every corrupt image must be refused without a
mount entry and without a panic.  The boot disk's sha256 is checked before and
after to prove the test never wrote it.

Kernel read-write, COW commits and the power-cut matrix live in
`tests/fs/ffs2_rw_test.py` (run by `make test-ffs2`).  Snapshots, permissions,
rename/link/symlink, mmap and kernel fsck repair remain absent.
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
BUILD = os.path.join(ROOT, "build")
BOOT = os.path.join(BUILD, "ferrum-bios.img")
LOG = os.path.join(BUILD, "fs-ffs2.log")
MKDIR = os.path.join(ROOT, "ffs2", "target", "release", "ffs2-mkfs")
WRITE = os.path.join(ROOT, "ffs2", "target", "release", "ffs2-write")
READ = os.path.join(ROOT, "ffs2", "target", "release", "ffs2-read")

PROMPT = rb"ferrum:[^\r\n]*# "
# Boot window for each guest.  A shared TCG builder can spend minutes in the
# loader/FAT/FFS2 init under load, and `read_until` returns b"" on timeout, so
# a too-small window reports every later marker as "missing ... got: <empty>"
# instead of a real mismatch.  CI keeps 240 s; a contended host raises it.
BOOT_TIMEOUT = float(os.environ.get("FERRUM_BOOT_TIMEOUT", "240"))
ANSI = re.compile(rb"\x1b\[[0-?]*[ -/]*[@-~]")
PANIC = re.compile(r"PANIC|EXCEPTION|triple fault", re.I)

SECTOR = 512
BLOCK = 4096
LARGE_MB = 8
LARGE_PROBE_SRC = os.path.join(HERE, "largefile.c")


def strip(data: bytes) -> str:
    return ANSI.sub(b"", data).decode("utf-8", "replace").replace("\r", "")


def run(cmd, **kw):
    return subprocess.run(cmd, capture_output=True, text=True, check=False, **kw)


def sha256_file(path: str) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as f:
        while True:
            b = f.read(1024 * 1024)
            if not b:
                break
            h.update(b)
    return h.hexdigest()


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


# ---------------------------------------------------------------------------
# CRC32C and corrupted-image builders
# ---------------------------------------------------------------------------

CRC_TABLE = []
for _i in range(256):
    _c = _i
    for _ in range(8):
        _c = (_c >> 1) ^ (0x82F63B78 if _c & 1 else 0)
    CRC_TABLE.append(_c)


def crc_raw(crc: int, data: bytes) -> int:
    for byte in data:
        crc = (crc >> 8) ^ CRC_TABLE[(crc ^ byte) & 0xFF]
    return crc


def crc32c(data: bytes) -> int:
    return crc_raw(0xFFFFFFFF, data) ^ 0xFFFFFFFF


def crc32c_seeded(seed: int, data: bytes) -> int:
    return crc_raw(seed, data) ^ 0xFFFFFFFF


def u16(buf, off):
    return struct.unpack_from("<H", buf, off)[0]


def u32(buf, off):
    return struct.unpack_from("<I", buf, off)[0]


def u64(buf, off):
    return struct.unpack_from("<Q", buf, off)[0]


def put32(buf, off, value):
    struct.pack_into("<I", buf, off, value)


def put64(buf, off, value):
    struct.pack_into("<Q", buf, off, value)


def slot_lba(total_blocks: int, index: int) -> int:
    return index if index < 4 else total_blocks - 4 + (index - 4)


def fix_superblock_crc(block: bytearray) -> None:
    put32(block, 176, 0)
    put32(block, 176, crc32c(block))


def selected_slot(data: bytearray) -> int:
    total = u64(data, 16)
    return max(range(8), key=lambda i: u64(data, slot_lba(total, i) * BLOCK + 136))


def root_entries(data: bytearray, root_block: int) -> dict:
    node = data[root_block * BLOCK:(root_block + 1) * BLOCK]
    if u32(node, 0) != 0x32544646:
        raise RuntimeError(f"root tree block {root_block} is not an FFT2 node")
    if node[5] != 0:
        raise RuntimeError("root tree is not a leaf in this fixture")
    out = {}
    for i in range(u16(node, 24)):
        t = 64 + i * 8
        ko, _kl, vo, _vl = (u16(node, t + j * 2) for j in range(4))
        out[node[ko + 4]] = (u64(node, vo), u64(node, vo + 8))
    return out


def make_bad_images(good: str, work: str) -> dict:
    data = bytearray(open(good, "rb").read())
    total = u64(data, 16)
    if len(data) != total * BLOCK:
        raise RuntimeError("host image size does not match its superblock")
    seed = u32(data, slot_lba(total, selected_slot(data)) * BLOCK + 168)
    sb_off = slot_lba(total, selected_slot(data)) * BLOCK
    root_block = u64(data, sb_off + 152)
    roots = root_entries(data, root_block)
    extent_block, extent_gen = roots[2]
    out = {}

    def write(name, buf):
        path = os.path.join(work, name)
        with open(path, "wb") as f:
            f.write(buf)
        out[name] = path

    # Torn ring: every slot has a bad CRC, so no committed slot is valid.
    buf = bytearray(data)
    for i in range(8):
        put32(buf, slot_lba(total, i) * BLOCK + 176, 0)
    write("bad_crc.img", buf)

    # Bad magic in every slot.
    buf = bytearray(data)
    for i in range(8):
        off = slot_lba(total, i) * BLOCK
        buf[off:off + 8] = b"\0" * 8
    write("bad_magic.img", buf)

    # Bad version in every slot (checked before the CRC).
    buf = bytearray(data)
    for i in range(8):
        put32(buf, slot_lba(total, i) * BLOCK + 8, 3)
    write("bad_version.img", buf)

    # Unknown incompatible feature bit; the superblock CRC must still pass so
    # the rejection comes from ensure_supported(), not the CRC check.
    buf = bytearray(data)
    for i in range(8):
        off = slot_lba(total, i) * BLOCK
        blk = bytearray(buf[off:off + BLOCK])
        put64(blk, 120, u64(blk, 120) | (1 << 63))
        fix_superblock_crc(blk)
        buf[off:off + BLOCK] = blk
    write("bad_features.img", buf)

    # Cyclic extent B-tree: replace the extent root with an internal node whose
    # only child is the same block.  The CRC is valid so cycle detection, not
    # node validation, is what rejects it.
    buf = bytearray(data)
    node = bytearray(BLOCK)
    put32(node, 0, 0x32544646)
    node[4] = 2      # TREE_EXTENT
    node[5] = 1      # internal
    put64(node, 8, extent_gen)
    put64(node, 16, 0)
    struct.pack_into("<H", node, 24, 1)
    struct.pack_into("<H", node, 26, 72)
    struct.pack_into("<H", node, 28, 100)
    struct.pack_into("<HHHH", node, 64, 72, 20, 92, 8)
    struct.pack_into("<HBBQQ", node, 72, 20, 2, 2, 3, 0)
    put64(node, 92, extent_block)
    put32(node, 32, 0)
    put32(node, 32, crc32c_seeded(seed, node))
    buf[extent_block * BLOCK:(extent_block + 1) * BLOCK] = node
    write("bad_cycle.img", buf)

    # Out-of-range extent physical block, with a valid node CRC.
    buf = bytearray(data)
    node = bytearray(buf[extent_block * BLOCK:(extent_block + 1) * BLOCK])
    if node[5] != 0:
        raise RuntimeError("extent root is not a leaf in this fixture")
    patched = False
    for i in range(u16(node, 24)):
        t = 64 + i * 8
        _ko, _kl, vo, vl = (u16(node, t + j * 2) for j in range(4))
        if vl == 24:
            put64(node, vo, total + 8)
            patched = True
            break
    if not patched:
        raise RuntimeError("no extent value to corrupt")
    put32(node, 32, 0)
    put32(node, 32, crc32c_seeded(seed, node))
    buf[extent_block * BLOCK:(extent_block + 1) * BLOCK] = node
    write("bad_extent.img", buf)

    # A volume that is not a whole number of 4 KiB blocks.
    buf = bytearray(data)
    buf.extend(b"\0" * SECTOR)
    write("bad_non4k.img", buf)
    return out


def make_partitioned(good: str, path: str) -> None:
    data = open(good, "rb").read()
    start = 2048
    sectors = len(data) // SECTOR
    total = start + sectors + 4096
    buf = bytearray(total * SECTOR)
    mbr = bytearray(SECTOR)
    mbr[446 + 4] = 0x99  # FerrumFS2/experimental partition type
    struct.pack_into("<I", mbr, 446 + 8, start)
    struct.pack_into("<I", mbr, 446 + 12, sectors)
    mbr[510:512] = b"\x55\xaa"
    buf[:SECTOR] = mbr
    buf[start * SECTOR:start * SECTOR + len(data)] = data
    with open(path, "wb") as f:
        f.write(buf)


# ---------------------------------------------------------------------------
# QEMU driver
# ---------------------------------------------------------------------------

class Qemu:
    def __init__(self, ide_drives, nvme=None, machine="pc"):
        self.dir = tempfile.mkdtemp(prefix="ferrum-ffs2-qemu-")
        self.sock = os.path.join(self.dir, "serial.sock")
        if not os.path.exists(BOOT):
            raise RuntimeError(f"missing {BOOT}; run `make` first")
        cmd = [
            "qemu-system-x86_64", "-M", machine, "-cpu", "max", "-m", "1024",
            "-drive", f"file={BOOT},format=raw,if=ide,index=0",
            "-nic", "none", "-display", "none", "-no-reboot",
            "-serial", f"unix:{self.sock},server=on,wait=on",
        ]
        for index, path in ide_drives:
            cmd += ["-drive", f"file={path},format=raw,if=ide,index={index}"]
        if nvme:
            cmd += [
                "-drive", f"file={nvme},format=raw,if=none,id=nvmedisk",
                "-device", "nvme,drive=nvmedisk,serial=FERRUMTEST",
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
                if self.proc.poll() is not None:
                    break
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
                out = self.buf[:m.end()]
                self.buf = self.buf[m.end():]
                return out
            self._pump()
        return b""

    def send(self, text, timeout=180):
        self.ser.sendall(text.encode() + b"\n")
        return strip(self.read_until(PROMPT, timeout))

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


# ---------------------------------------------------------------------------
# Test body
# ---------------------------------------------------------------------------

def ensure_tools() -> None:
    if all(os.path.exists(p) for p in (MKDIR, WRITE, READ)):
        return
    env = dict(os.environ)
    cargo_bin = os.path.expanduser("~/.cargo/bin")
    env["PATH"] = cargo_bin + os.pathsep + env.get("PATH", "")
    r = run(
        ["cargo", "build", "--release", "--manifest-path",
         os.path.join(ROOT, "ffs2", "Cargo.toml")],
        cwd=ROOT, env=env,
    )
    if r.returncode != 0:
        raise RuntimeError(f"cannot build FFS2 host tools:\n{r.stdout}{r.stderr}")
    for path in (MKDIR, WRITE, READ):
        if not os.path.exists(path):
            raise RuntimeError(f"host tool missing after build: {path}")


def build_large_probe(work: str) -> str:
    gcc = shutil.which("gcc")
    if not gcc:
        raise RuntimeError("gcc not found (needed for the static Linux FFS2 read probe)")
    out = os.path.join(work, "largefile")
    r = run([gcc, "-static", "-O2", "-no-pie", LARGE_PROBE_SRC, "-o", out])
    if r.returncode != 0:
        raise RuntimeError(f"gcc failed building the Linux FFS2 probe:\n{r.stdout}{r.stderr}")
    return out


def write_pattern(path: str, size: int) -> None:
    """Write the deterministic pattern used by tests/fs/largefile.c."""
    period = bytes((((i * 131 + 17) & ((1 << 64) - 1)) >> 3) & 0xFF
                   for i in range(2048))
    with open(path, "wb") as f:
        off = 0
        while off < size:
            n = min(1024 * 1024, size - off)
            f.write((period * ((n + 2047) // 2048))[:n])
            off += n


def make_fixtures(work: str) -> dict:
    texts = {
        "multi.txt": (
            "<<<MULTI-START>>>\n"
            + "\n".join(f"line {i:03d} " + "x" * 48 for i in range(100))
            + "\n<<<MULTI-END>>>\n"
        ),
        "nested.txt": "nested file ok: FerrumFS2 in-kernel read\n",
        "sparse-head.txt": "<<<SPARSE-HEAD>>>\n" + "H" * 45 + "\n",
        "sparse-tail.txt": "<<<SPARSE-TAIL>>>\n" + "T" * 45 + "\n",
    }
    if len(texts["sparse-head.txt"]) != 64 or len(texts["sparse-tail.txt"]) != 64:
        raise RuntimeError("sparse marker blocks must be exactly 64 bytes")
    paths = {}
    for name, text in texts.items():
        p = os.path.join(work, name)
        with open(p, "w") as f:
            f.write(text)
        paths[name] = p
    probe = build_large_probe(work)
    large = os.path.join(work, "large.bin")
    write_pattern(large, LARGE_MB * 1024 * 1024)
    script = os.path.join(work, "write.script")
    with open(script, "w") as f:
        f.write(
            "create /multi.bin\n"
            f"writefile /multi.bin 0 {paths['multi.txt']}\n"
            "create /sub/nested.txt\n"
            f"writefile /sub/nested.txt 0 {paths['nested.txt']}\n"
            "create /sparse.bin\n"
            "fallocate /sparse.bin 0 98304\n"
            f"writefile /sparse.bin 0 {paths['sparse-head.txt']}\n"
            f"writefile /sparse.bin 98240 {paths['sparse-tail.txt']}\n"
            "mkdir /bin\n"
            "create /bin/largefile 0755\n"
            f"writefile /bin/largefile 0 {probe}\n"
            "create /large.bin 0644\n"
            f"writefile /large.bin 0 {large}\n"
            "verify\n"
        )
    good = os.path.join(work, "ffs2-good.img")
    r = run([MKDIR, "--size-mb", "64", "--label", "FFS2KERN", "--out", good])
    if r.returncode != 0:
        raise RuntimeError(f"mkfs.ffs2 failed:\n{r.stdout}{r.stderr}")
    r = run([WRITE, "--image", good, "--script", script, "--quiet"])
    if r.returncode != 0:
        raise RuntimeError(f"ffs2-write failed:\n{r.stdout}{r.stderr}")
    # Host-side sanity: the same reader that the kernel integration uses.
    r = run([READ, "--image", good, "cat", "/multi.bin"])
    if r.returncode != 0 or r.stdout.encode() != texts["multi.txt"].encode():
        raise RuntimeError("host FFS2 reader disagrees with the multi-block fixture")
    return {
        "good": good,
        "multi": texts["multi.txt"].encode(),
        "nested": texts["nested.txt"].encode(),
        "sparse_head": texts["sparse-head.txt"],
        "sparse_tail": texts["sparse-tail.txt"],
    }


def expect(problems, text, needle, context=""):
    if needle not in text:
        problems.append(f"{context}: missing {needle!r}; got:\n{text[-800:]}")


def expect_re(problems, text, pattern, context=""):
    if not re.search(pattern, text):
        problems.append(f"{context}: missing /{pattern}/; got:\n{text[-800:]}")


def expect_linux_read(problems, q, mount: str, context: str) -> None:
    """Read the 8 MiB pattern through FFS2 from a Linux task.

    The static probe runs with a Linux PML4 and issues read(2) for the whole
    file, so this exercises the block driver and the per-task device-window
    mapping (the UEFI virtio #PF was only reachable from a Linux task).
    """
    out = q.send(
        f"linux {mount}/bin/largefile verify {mount}/large.bin {LARGE_MB}",
        timeout=420,
    )
    if PANIC.search(out):
        problems.append(f"{context}: Linux large read produced a panic marker")
    expect(
        problems,
        out,
        f"LARGEFILE VERIFY ok size={LARGE_MB * 1024 * 1024} fnv=",
        f"{context} Linux large read",
    )
    if re.search(r"linux: pid \d+ exited \(0\)", out) is None:
        problems.append(f"{context}: Linux large read did not exit 0:\n{out[-800:]}")


def session_valid_ata(fx, bad, notes, failures):
    q = Qemu([(1, bad["bad_crc.img"]), (2, bad["bad_magic.img"]), (3, fx["good"])])
    q.start()
    try:
        boot = strip(q.read_until(PROMPT, BOOT_TIMEOUT))
        for marker in ("FerrumFS2 mounted at /disk", "FAT32 mounted read-only at /esp"):
            expect(failures, boot, marker, "boot")
        notes.append("ATA boot: /disk and /esp mounted")

        def cmd(text, timeout=180):
            out = q.send(text, timeout)
            if PANIC.search(out):
                failures.append(f"`{text}` produced a panic marker")
            return out

        out = cmd("blk")
        expect(failures, out, "ata1s", "blk")
        expect(failures, out, "131072 sectors", "blk")

        out = cmd("mount ffs2 ata1s /mnt/ffs2 ro")
        expect(failures, out, "ferrumfs2, ro", "mount")
        notes.append("mount ffs2 ata1s /mnt/ffs2 (ferrumfs2, ro)")

        out = cmd("mounts")
        for needle in ("/mnt/ffs2", "ferrumfs2"):
            expect(failures, out, needle, "mounts")
        expect_re(failures, out, r"(?m)^/mnt/ffs2\s+ata1s\s+ferrumfs2\s+ro\b", "mounts row")

        out = cmd("ls /mnt/ffs2")
        for name in ("hello.txt", "data.bin", "multi.bin", "sparse.bin", "sub/"):
            expect(failures, out, name, "ls root")
        out = cmd("ls /mnt/ffs2/sub")
        expect(failures, out, "nested.txt", "ls sub")

        out = cmd("cat /mnt/ffs2/hello.txt")
        expect(failures, out, "Hello, FerrumFS2!", "cat hello (inline)")
        out = cmd("cat /mnt/ffs2/sub/nested.txt")
        expect(failures, out, fx["nested"].decode(), "cat nested")

        out = cmd("stat /mnt/ffs2/multi.bin")
        expect(failures, out, "type=file", "stat multi")
        expect(failures, out, "mode=0o100644", "stat multi")
        expect(failures, out, f"size={len(fx['multi'])}", "stat multi")
        out = cmd("stat /mnt/ffs2/sub")
        expect(failures, out, "type=dir", "stat sub")
        expect(failures, out, "mode=0o40755", "stat sub")
        out = cmd("stat /mnt/ffs2/sparse.bin")
        expect(failures, out, "size=98304", "stat sparse")
        out = cmd("stat /mnt/ffs2/sub/nested.txt")
        expect(failures, out, f"size={len(fx['nested'])}", "stat nested")
        expect(failures, out, "blocks=0", "stat nested inline")

        # Multi-block content: isolate the unique markers and compare bytes.
        out = cmd("cat /mnt/ffs2/multi.bin")
        m = re.search(r"<<<MULTI-START>>>\n.*?<<<MULTI-END>>>\n", out, re.S)
        if not m:
            failures.append(f"cat multi: markers missing; got:\n{out[-800:]}")
        else:
            got = m.group(0).encode()
            if got != fx["multi"]:
                failures.append(
                    "cat multi: content mismatch "
                    f"({len(got)} vs {len(fx['multi'])} bytes)"
                )
            elif sha256_bytes(got) != sha256_bytes(fx["multi"]):
                failures.append("cat multi: sha256 mismatch")
        notes.append("multi-block read matches host bytes (sha256)")

        # Sparse/unwritten data and a hole must read as zeros.  The serial
        # mirror drops NULs, so both written edge blocks remain visible.
        out = cmd("cat /mnt/ffs2/sparse.bin")
        expect(failures, out, fx["sparse_head"], "sparse head")
        expect(failures, out, fx["sparse_tail"], "sparse tail")
        if out.find(fx["sparse_head"]) > out.find(fx["sparse_tail"]):
            failures.append("sparse: tail appeared before head")
        notes.append("sparse file: written head/tail survive an unwritten middle")

        # data.bin is binary; serial drops non-printable bytes, but a failed
        # data CRC would make `cat` print an error and abort.
        out = cmd("cat /mnt/ffs2/data.bin")
        if "cat:" in out:
            failures.append(f"cat data.bin reported an error:\n{out[-500:]}")
        notes.append("checksummed one-block data.bin read without EIO")

        expect_linux_read(failures, q, "/mnt/ffs2", "ATA")
        notes.append(f"Linux task read {LARGE_MB} MiB sequentially through ATA + FFS2")

        # Writes must stop at the read-only mount flag.
        for command in (
            "touch /mnt/ffs2/nope",
            "mkdir /mnt/ffs2/nodir",
            "rm /mnt/ffs2/hello.txt",
            "write /mnt/ffs2/nope hello",
        ):
            out = cmd(command)
            expect(failures, out, "ReadOnly", f"write rejection `{command}`")
        notes.append("create/mkdir/unlink/write rejected with ReadOnly (EROFS)")
        out = cmd("cat /mnt/ffs2/hello.txt")
        expect(failures, out, "Hello, FerrumFS2!", "hello after rejected writes")

        # Malformed images must leave no mount entry behind.
        out = cmd("mount ffs2 ata0s /mnt/bad-crc")
        expect(failures, out, "Corrupt", "bad CRC")
        out = cmd("mount ffs2 ata1m /mnt/bad-magic")
        expect(failures, out, "Corrupt", "bad magic")
        out = cmd("mounts")
        expect_re(failures, out, r"5 mount\(s\)", "mount count after rejections")
        out = cmd("ls /mnt")
        for badname in ("bad-crc", "bad-magic"):
            if badname in out:
                failures.append(f"failed mount left /mnt/{badname} behind")
        out = cmd("umount /mnt/ffs2")
        expect(failures, out, "device busy", "umount non-empty FFS2")
        notes.append("bad CRC/magic rejected; no mount entry; non-empty umount EBUSY")
    finally:
        q.stop()


def session_corrupt_trees(bad, notes, failures):
    q = Qemu([(1, bad["bad_version.img"]), (2, bad["bad_features.img"]),
              (3, bad["bad_cycle.img"])])
    q.start()
    try:
        boot = strip(q.read_until(PROMPT, BOOT_TIMEOUT))
        expect(failures, boot, "FerrumFS2 mounted at /disk", "boot")
        for dev, img, label in (
            ("ata0s", "bad_version", "bad version"),
            ("ata1m", "bad_features", "unsupported feature"),
            ("ata1s", "bad_cycle", "cyclic B-tree"),
        ):
            out = q.send(f"mount ffs2 {dev} /mnt/{label.replace(' ', '-')}")
            expect_re(failures, out, r"Corrupt|Unsupported", label)
            if PANIC.search(out):
                failures.append(f"{label}: panic marker")
        out = q.send("mounts")
        expect_re(failures, out, r"4 mount\(s\)", "mount count after corrupt trees")
        notes.append("bad version/features/cyclic B-tree rejected with no mount entry")
    finally:
        q.stop()


def session_partition_and_extent(bad, part_img, notes, failures):
    q = Qemu([(1, bad["bad_extent.img"]), (2, bad["bad_non4k.img"]),
              (3, part_img)])
    q.start()
    try:
        boot = strip(q.read_until(PROMPT, BOOT_TIMEOUT))
        expect(failures, boot, "FerrumFS2 mounted at /disk", "boot")
        out = q.send("mount ata0s /mnt/bad-extent -t ffs2")
        expect(failures, out, "Corrupt", "out-of-range extent")
        out = q.send("mount ffs2 ata1m /mnt/bad-4k")
        expect(failures, out, "Invalid", "non-4K volume")
        out = q.send("mount ffs2 ata1s:1 /mnt/ffs2p ro")
        expect(failures, out, "ferrumfs2, ro", "partition mount")
        out = q.send("cat /mnt/ffs2p/hello.txt")
        expect(failures, out, "Hello, FerrumFS2!", "partition cat hello")
        out = q.send("stat /mnt/ffs2p/multi.bin")
        expect(failures, out, "type=file", "partition stat")
        out = q.send("mounts")
        expect(failures, out, "/mnt/ffs2p", "partition mounts")
        expect(failures, out, "ata1s:1", "partition source name")
        notes.append("out-of-range extent/non-4K rejected; ata1s:1 partitioned mount read")
    finally:
        q.stop()


def session_ahci_nvme(fx, work, notes, failures):
    ahci = os.path.join(work, "ffs2-ahci.img")
    nvme = os.path.join(work, "ffs2-nvme.img")
    shutil.copyfile(fx["good"], ahci)
    shutil.copyfile(fx["good"], nvme)
    q = Qemu([(1, ahci)], nvme=nvme, machine="q35")
    q.start()
    try:
        boot = strip(q.read_until(PROMPT, BOOT_TIMEOUT))
        for marker in ("AHCI", "NVMe"):
            if marker.lower() not in boot.lower():
                failures.append(f"q35 boot missing {marker!r}")
        out = q.send("blk")
        for name in ("ahci0", "ahci1", "nvme0"):
            expect(failures, out, name, "q35 blk")
        out = q.send("mount ffs2 ahci1 /mnt/ffs2a ro")
        expect(failures, out, "ferrumfs2, ro", "ahci mount")
        out = q.send("cat /mnt/ffs2a/hello.txt")
        expect(failures, out, "Hello, FerrumFS2!", "ahci cat")
        out = q.send("mount ffs2 nvme0 /mnt/ffs2n ro")
        expect(failures, out, "ferrumfs2, ro", "nvme mount")
        out = q.send("cat /mnt/ffs2n/sub/nested.txt")
        expect(failures, out, fx["nested"].decode(), "nvme cat")
        expect_linux_read(failures, q, "/mnt/ffs2a", "AHCI")
        notes.append(f"Linux task read {LARGE_MB} MiB sequentially through AHCI + FFS2")
        expect_linux_read(failures, q, "/mnt/ffs2n", "NVMe")
        notes.append(f"Linux task read {LARGE_MB} MiB sequentially through NVMe + FFS2")
        # Same on-disk inode numbers on two different mounts must remain
        # distinct VFS nodes: both multi.bin files (ino 5) are readable.
        out = q.send("stat /mnt/ffs2a/multi.bin")
        expect(failures, out, "ino=5", "ahci stat multi")
        out = q.send("stat /mnt/ffs2n/multi.bin")
        expect(failures, out, "ino=5", "nvme stat multi")
        out = q.send("mounts")
        for needle in ("/mnt/ffs2a", "/mnt/ffs2n", "ahci1", "nvme0"):
            expect(failures, out, needle, "q35 mounts")
        out = q.send("mount ffs2 ahci1 /mnt/dup ro")
        expect(failures, out, "already mounted", "duplicate AHCI volume")
        notes.append("FFS2 mounted and read on ahci1 and nvme0 (distinct VFS keys)")
    finally:
        q.stop()


def main() -> int:
    if not os.path.exists(BOOT):
        print(f"missing {BOOT}; run `make` first")
        return 2
    work = tempfile.mkdtemp(prefix="ferrum-ffs2-work-")
    notes, failures = [], []
    boot_hash = sha256_file(BOOT)
    try:
        ensure_tools()
        fx = make_fixtures(work)
        bad = make_bad_images(fx["good"], work)
        part_img = os.path.join(work, "ffs2-part.img")
        make_partitioned(fx["good"], part_img)
        notes.append("host image: 64 MiB FFS2, inline/multi-block/subdir/sparse fixtures")

        session_valid_ata(fx, bad, notes, failures)
        session_corrupt_trees(bad, notes, failures)
        session_partition_and_extent(bad, part_img, notes, failures)
        session_ahci_nvme(fx, work, notes, failures)
    except Exception as e:  # noqa: BLE001 - report the setup/IO failure as a test failure
        failures.append(f"harness error: {e}")
    finally:
        shutil.rmtree(work, ignore_errors=True)

    if sha256_file(BOOT) != boot_hash:
        failures.append("boot disk changed (sha256 mismatch)")
    else:
        notes.append("boot disk sha256 unchanged after all scratch-disk mounts")

    os.makedirs(BUILD, exist_ok=True)
    with open(LOG, "w") as f:
        f.write("FerrumOS FerrumFS2 read-only kernel mount test\n")
        for n in notes:
            f.write(f"  {n}\n")
        for fail in failures:
            f.write(f"  FAIL {fail}\n")
        f.write("RESULT: FAIL\n" if failures else "RESULT: PASS\n")

    print("FerrumOS FerrumFS2 read-only kernel mount test")
    for n in notes:
        print(f"  {n}")
    if failures:
        for fail in failures:
            print("  FAIL", fail)
        print("  RESULT: FAIL")
        print(f"  log: {LOG}")
        return 1
    print("  PASS FFS2 read-only mount over ATA (ata1s) and partitioned ata1s:1")
    print("  PASS inline, multi-block, subdirectory and sparse reads match host bytes")
    print("  PASS ls/stat/readdir and VFS node keys across /disk, /esp, /mnt/ffs2")
    print("  PASS writes rejected with ReadOnly (EROFS); mount reported ro")
    print("  PASS malformed images rejected without panic or mount entry")
    print("  PASS FFS2 mounts on AHCI (ahci1) and NVMe (nvme0)")
    print("  PASS boot disk sha256 unchanged")
    print("  RESULT: PASS")
    print(f"  log: {LOG}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
