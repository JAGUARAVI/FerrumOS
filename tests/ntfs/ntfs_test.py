#!/usr/bin/env python3
"""NTFS read-only mount test (BIOS, ATA, QEMU TCG).

Every expected value comes from the host tools that wrote the image:
`mkfs.ntfs` + `ntfs-3g` build the fixtures, `ntfscat` supplies the exact
bytes, `ntfsls` the names/sizes, `ntfsinfo` the times/cluster/free totals and
the raw boot sector the volume serial.  The guest runs a native probe that
prints observations; this script compares them with those host facts.  The
boot image and every NTFS fixture are hashed before and after, so a write by
the guest would fail the gate.

Fixtures:

  * main: 64 MiB, 4 KiB clusters.  Resident and non-resident files, an 8.3
    name (`README.TXT`), long and non-ASCII/4-byte-UTF-8 names, nested
    directories, a 20000-byte file, a 1 MiB sparse file with a valid-data-
    length tail, an empty file, a hard-link pair, a 300-entry directory that
    forces `$INDEX_ALLOCATION` (the root too), and the `$UpCase` table for
    case-insensitive lookup.
  * frag: 64 MiB, 4 KiB clusters.  A 300-run `$DATA` split between the base
    record and an extension record through a non-resident `$ATTRIBUTE_LIST`
    (a `$FILE_NAME` is also moved to an extension record).
  * small: 16 MiB, 512-byte clusters.  `$INDEX_ALLOCATION` is 4096 bytes =
    eight clusters, proving an index block can span cluster boundaries.
  * dirty: a copy of `small` with the `$Volume` dirty flag set in both the
    MFT record and its `$MFTMirr` copy.  The guest must mount it read-only,
    print the named diagnostic and never present it as clean.
  * bad4k: a 4096-byte-sector image.  The driver refuses it by name because
    the device presents 512-byte logical sectors (4Kn is not claimed).

Non-claims: no NTFS write path, no `$LogFile` replay, no compression or
encryption, no alternate data streams, no reparse points/ACLs, no 4Kn, no
physical-media validation.

The probe is a static native ELF injected into the boot image's FFS2
partition (the same technique as tests/ext4/ext4_rw_test.py), so the default
userland is not changed.
"""

import calendar
import datetime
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
LOG = os.path.join(BUILD, "fs-ntfs.log")
SERIAL_LOG = os.path.join(BUILD, "fs-ntfs-serial.log")
PROBE_SRC = os.path.join(HERE, "ntfs_probe.rs")
KERNEL = os.path.join(BUILD, "kernel.bin")
STAGE1 = os.path.join(BUILD, "stage1.bin")
STAGE2 = os.path.join(BUILD, "stage2.bin")
ESP = os.path.join(BUILD, "efi-fat.img")
PROMPT = rb"ferrum:[^\r\n]*# "
ANSI = re.compile(rb"\x1b\[[0-?]*[ -/]*[@-~]")
PANIC = re.compile(r"PANIC|EXCEPTION|triple fault", re.I)

RUSTC_COMMON = [
    "--edition", "2021",
    "--crate-type", "bin",
    "--target", "x86_64-unknown-linux-gnu",
    "-C", "opt-level=2",
    "-C", "panic=abort",
    "-C", "debuginfo=0",
    "-C", "strip=debuginfo",
    "-C", "codegen-units=1",
    "-C", "relocation-model=static",
    "-C", "code-model=large",
    "-C", "no-redzone=yes",
    "-C", "force-frame-pointers=no",
    "-C", "link-arg=-T" + os.path.join(ROOT, "user", "user.ld"),
    "-C", "link-arg=-nostdlib",
    "-C", "link-arg=-no-pie",
    "-C", "link-arg=-Wl,--no-dynamic-linker",
    "-C", "link-arg=-Wl,--build-id=none",
    "-C", "link-arg=-Wl,-z,noexecstack",
    "-C", "link-arg=-Wl,--gc-sections",
]

HELLO = b"hello from ntfs\n"
README = b"eight point three\n"
NESTED = b"nested file in dir\n"
DEEPER = b"deeply nested\n"
LINKME = b"two names, one inode"
CAFE = "café.txt"
ROCKET = "🚀.txt"
LONG = "Long File Name With Spaces.txt"
MANY = 300
FRAG_BLOCKS = 300
FRAG_SIZE = FRAG_BLOCKS * 4096
SMALL_CLUSTER = 512
MAIN_CLUSTER = 4096
# `mount::FsKind::Ntfs` as the `MountInfo.kind` value the kernel reports (the
# enum ordinal plus one): Mem=1, Fat32=2, FerrumFs2=3, Devtmpfs=4, Ext4=5,
# Exfat=6, Ntfs=7.  The exFAT merge inserted `Exfat` before `Ntfs`, moving
# NTFS from 6 to 7; the guest probe's `NTFS_MOUNT_KIND` is the same value.
NTFS_MOUNT_KIND = 7

FIXTURE_PY = r'''
import os
import sys

mode = sys.argv[1]
base = sys.argv[2]

def w(path, data):
    with open(os.path.join(base, path), "wb") as f:
        f.write(data)

def big_bytes():
    out = bytearray()
    for b in range(39):
        out += b"B%04d" % b + b"." * 507
    out += b"B0039" + b"." * 27
    assert len(out) == 20000, len(out)
    return bytes(out)

def long_bytes():
    out = bytearray()
    for i in range(40):
        out += b"L%04d" % i + b"." * 96
    assert len(out) == 4040, len(out)
    return bytes(out)

if mode == "main":
    os.makedirs(os.path.join(base, "dir/sub"), exist_ok=True)
    os.makedirs(os.path.join(base, "many"), exist_ok=True)
    os.makedirs(os.path.join(base, "links"), exist_ok=True)
    w("hello.txt", b"hello from ntfs\n")
    w("README.TXT", b"eight point three\n")
    w("Long File Name With Spaces.txt", long_bytes())
    w("café.txt", b"unicode name\n")
    w("🚀.txt", b"rocket\n")
    w("big.bin", big_bytes())
    w("empty.bin", b"")
    # 1 MiB file: three data clusters, sparse runs in between, and one
    # uninitialized byte at the end (valid-data-length boundary).
    p = os.path.join(base, "sparse.bin")
    with open(p, "wb") as f:
        f.write(b"MARK-0\n")
        f.seek(524288)
        f.write(b"MARK-512K\n")
        f.seek(1048566)
        f.write(b"MARK-END\n")
        f.truncate(1048576)
    w("dir/nested.txt", b"nested file in dir\n")
    w("dir/sub/deeper.txt", b"deeply nested\n")
    w("links/a.txt", b"two names, one inode")
    os.link(os.path.join(base, "links/a.txt"),
            os.path.join(base, "links/b.txt"))
    for i in range(300):
        w("many/file-%03d-abcdefghijklmnopqrstuvwxyz0123456789.txt" % i, b"")
elif mode == "frag":
    # Interleave 4 KiB writes to frag2.bin with three filler files so the
    # file's runlist has one extent per block.  300 runs do not fit in one
    # 1024-byte MFT record, forcing $ATTRIBUTE_LIST + an extension record.
    w("frag2.bin", b"")
    for i in range(300):
        with open(os.path.join(base, "frag2.bin"), "r+b") as f:
            f.seek(i * 4096)
            f.write(b"F%04d" % i + b"." * 4091)
        for j in range(3):
            w("fill-%03d-%d.bin" % (i, j), b"x" * 4096)
    for i in range(300):
        for j in range(3):
            os.unlink(os.path.join(base, "fill-%03d-%d.bin" % (i, j)))
    w("hello.txt", b"hello from ntfs\n")
elif mode == "small":
    os.makedirs(os.path.join(base, "dir"), exist_ok=True)
    w("hello.txt", b"hello from ntfs\n")
    w("big.bin", big_bytes())
    w("dir/nested.txt", b"nested file in dir\n")
else:
    raise SystemExit("unknown fixture mode " + mode)
'''


class Fail(Exception):
    pass


def run(cmd, **kw):
    kw.setdefault("encoding", "utf-8")
    kw.setdefault("errors", "replace")
    return subprocess.run(cmd, capture_output=True, text=True, check=False, **kw)


def strip(data: bytes) -> str:
    return ANSI.sub(b"", data).decode("utf-8", "replace").replace("\r", "")


def sha256(path: str) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def fnv1a(data: bytes) -> int:
    h = 0xCBF29CE484222325
    for b in data:
        h ^= b
        h = (h * 0x100000001B3) & 0xFFFFFFFFFFFFFFFF
    return h


def require_tools() -> None:
    for tool in ("mkfs.ntfs", "ntfscat", "ntfsls", "ntfsinfo", "ntfs-3g"):
        if shutil.which(tool) is None:
            raise Fail(f"{tool} not found (need ntfs-3g/ntfsprogs)")
    r = run(["sudo", "-n", "true"])
    if r.returncode != 0:
        raise Fail(
            "fixture creation needs root for the ntfs-3g mount: `sudo -n true` failed. "
            "mkfs.ntfs/ntfscp cannot create nested directories or hard links on their own."
        )


def build_probe(work: str) -> str:
    env = dict(os.environ)
    env["PATH"] = env.get("HOME", "/root") + "/.cargo/bin:" + env.get("PATH", "")
    out = os.path.join(work, "ntfs_probe")
    r = run(["rustc", *RUSTC_COMMON, "-o", out, PROBE_SRC], env=env)
    if r.returncode != 0:
        raise Fail(f"probe build failed:\n{r.stderr[-4000:]}")
    v = run([os.path.join(ROOT, "user", "validate.sh"), "--mode", "static", out])
    if v.returncode != 0:
        raise Fail(f"probe validation failed:\n{v.stdout[-2000:]}{v.stderr[-2000:]}")
    return out


def build_boot_image(work: str, probe: str) -> str:
    for path in (KERNEL, STAGE1, STAGE2, ESP):
        if not os.path.exists(path):
            raise Fail(f"missing {path}; run `make` first")
    fs = os.path.join(work, "ffs2-probe.img")
    r = run([
        sys.executable, os.path.join(ROOT, "tools", "mkffs2.py"),
        "--out", fs, "--size-mb", "32", "--label", "FERRUM",
        "--put", probe, "/bin/ntfsprobe",
    ])
    if r.returncode != 0:
        raise Fail(f"mkffs2 failed:\n{r.stdout[-800:]}{r.stderr[-800:]}")
    boot = os.path.join(work, "ferrum-ntfs.img")
    r = run([
        sys.executable, os.path.join(ROOT, "tools", "mkdisk.py"),
        "--stage1", STAGE1, "--stage2", STAGE2, "--kernel", KERNEL,
        "--efi", ESP, "--fs", fs, "--out", boot, "--size-mb", "512",
    ])
    if r.returncode != 0:
        raise Fail(f"mkdisk failed:\n{r.stdout}{r.stderr}")
    r = run([
        sys.executable, os.path.join(ROOT, "tests", "net", "fix_layout.py"),
        "--image", boot, "--kernel", KERNEL, "--esp", ESP, "--size-mb", "512",
    ])
    if r.returncode != 0:
        raise Fail(f"fix_layout failed:\n{r.stdout}{r.stderr}")
    return boot


def mkntfs(path: str, size_mb: int, cluster: int, sector: int, label: str) -> None:
    with open(path, "wb") as f:
        f.truncate(size_mb * 1024 * 1024)
    r = run(["mkfs.ntfs", "-F", "-Q", "-s", str(sector), "-c", str(cluster),
             "-L", label, path])
    if r.returncode != 0:
        raise Fail(f"mkfs.ntfs {path}: {r.stdout[-1000:]}{r.stderr[-1000:]}")


def mount_fixture(img: str, mnt: str) -> None:
    os.makedirs(mnt, exist_ok=True)
    r = run(["sudo", "-n", "ntfs-3g", img, mnt])
    if r.returncode != 0:
        raise Fail(f"ntfs-3g mount {img}: {r.stdout[-1000:]}{r.stderr[-1000:]}")


def umount_fixture(mnt: str) -> None:
    r = run(["sudo", "-n", "umount", mnt])
    if r.returncode != 0:
        raise Fail(f"umount {mnt}: {r.stdout[-1000:]}{r.stderr[-1000:]}")


def fixture_script(work: str) -> str:
    path = os.path.join(work, "ntfs_fixture.py")
    with open(path, "w", encoding="utf-8") as f:
        f.write(FIXTURE_PY)
    os.chmod(path, 0o755)
    return path


def build_fixture(work: str, script: str, img: str, mnt: str, mode: str) -> None:
    mount_fixture(img, mnt)
    try:
        r = run(["sudo", "-n", "python3", script, mode, mnt])
        if r.returncode != 0:
            raise Fail(f"fixture {mode}: {r.stdout[-2000:]}{r.stderr[-2000:]}")
    finally:
        umount_fixture(mnt)


def ntfsls_names(img: str, path: str = "/") -> list[str]:
    r = run(["ntfsls", "-p", path, img])
    if r.returncode != 0:
        raise Fail(f"ntfsls {path} {img}: {r.stdout[-800:]}{r.stderr[-800:]}")
    return [line for line in r.stdout.splitlines()
            if line.strip() and line.strip() not in (".", "..")]


def ntfsls_long(img: str, path: str = "/") -> dict[str, int]:
    r = run(["ntfsls", "-l", "-p", path, img])
    if r.returncode != 0:
        raise Fail(f"ntfsls -l {path} {img}: {r.stdout[-800:]}{r.stderr[-800:]}")
    out = {}
    pat = re.compile(r"^\s*(\d+)\s+\w{3}\s+\d+\s+\d+:\d+\s+\d{4}\s+(.*)$")
    for line in r.stdout.splitlines():
        m = pat.match(line)
        if m:
            out[m.group(2)] = int(m.group(1))
    return out


def ntfsls_inodes(img: str, path: str = "/") -> dict[str, int]:
    r = run(["ntfsls", "-i", "-p", path, img])
    if r.returncode != 0:
        raise Fail(f"ntfsls -i {path} {img}: {r.stdout[-800:]}{r.stderr[-800:]}")
    out = {}
    for line in r.stdout.splitlines():
        parts = line.split(None, 1)
        if len(parts) == 2 and parts[0].isdigit():
            out[parts[1]] = int(parts[0])
    return out


def ntfscat(img: str, path: str) -> bytes:
    r = subprocess.run(["ntfscat", "-f", img, path], capture_output=True, check=False)
    if r.returncode != 0:
        raise Fail(f"ntfscat {path} {img}: {r.stdout[-400:]}{r.stderr[-800:]}")
    return r.stdout


def boot_facts(img: str) -> dict:
    with open(img, "rb") as f:
        b = f.read(512)
    if b[3:11] != b"NTFS    " or b[510:512] != b"\x55\xaa":
        raise Fail(f"{img}: not an NTFS boot sector")
    return {
        "sector": struct.unpack_from("<H", b, 0x0B)[0],
        "spc": b[0x0D],
        "cluster": struct.unpack_from("<H", b, 0x0B)[0] * b[0x0D],
        "total_sectors": struct.unpack_from("<Q", b, 0x28)[0],
        "mft": struct.unpack_from("<Q", b, 0x30)[0],
        "mftmirr": struct.unpack_from("<Q", b, 0x38)[0],
        "serial": struct.unpack_from("<Q", b, 0x48)[0],
    }


def ntfsinfo_mft(img: str, force: bool = False) -> dict:
    cmd = ["ntfsinfo"] + (["-f"] if force else []) + ["-m", img]
    r = run(cmd)
    text = r.stdout + r.stderr
    if "Volume Information" not in text:
        raise Fail(f"ntfsinfo -m {img}:\n{text[-1500:]}")
    out = {}
    for line in text.splitlines():
        if ":" not in line:
            continue
        k, _, v = line.partition(":")
        out[k.strip()] = v.strip()
    return out


def ntfsinfo_file(img: str, path: str, force: bool = False) -> dict:
    cmd = ["ntfsinfo"] + (["-f"] if force else []) + ["-F", path, img]
    r = run(cmd)
    text = r.stdout + r.stderr
    if "Dumping Inode" not in text:
        raise Fail(f"ntfsinfo -F {path} {img}:\n{text[-1200:]}")
    out = {}
    m = re.search(r"Dumping Inode\s+(\d+)", text)
    if m:
        out["ino"] = int(m.group(1))
    m = re.search(r"Number of Hard Links:\s*(\d+)", text)
    if m:
        out["nlink"] = int(m.group(1))
    for label, key in (
        ("File Creation Time", "ctime_created"),
        ("File Altered Time", "mtime"),
        ("MFT Changed Time", "ctime"),
        ("Last Accessed Time", "atime"),
    ):
        m = re.search(label + r":\s+(.+?)\s+UTC", text)
        if m:
            dt = datetime.datetime.strptime(m.group(1).strip(), "%a %b %d %H:%M:%S %Y")
            out[key] = calendar.timegm(dt.timetuple())
    if "mtime" not in out:
        raise Fail(f"ntfsinfo -F {path}: no File Altered Time in\n{text[-800:]}")
    return out


def mark_dirty(img: str) -> None:
    """Set the $Volume dirty flag in record 3 and its $MFTMirr copy.

    Both copies are patched so `ntfsinfo -f` still accepts the image; this is
    a host fixture edit, not a guest write.
    """
    with open(img, "r+b") as f:
        boot = f.read(512)
        bps = struct.unpack_from("<H", boot, 0x0B)[0]
        spc = boot[0x0D]
        cs = bps * spc
        mft = struct.unpack_from("<Q", boot, 0x30)[0]
        mirr = struct.unpack_from("<Q", boot, 0x38)[0]
        cpr = struct.unpack_from("<b", boot, 0x40)[0]
        rs = (1 << (-cpr)) if cpr < 0 else cpr * cs
        for base in (mft * cs + 3 * rs, mirr * cs + 3 * rs):
            f.seek(base)
            rec = bytearray(f.read(rs))
            ao = struct.unpack_from("<H", rec, 0x14)[0]
            used = struct.unpack_from("<I", rec, 0x18)[0]
            found = False
            while ao + 8 <= used:
                ty, ln = struct.unpack_from("<II", rec, ao)
                if ty == 0xFFFFFFFF:
                    break
                if ty == 0x70 and rec[ao + 8] == 0:
                    vl = struct.unpack_from("<I", rec, ao + 0x10)[0]
                    vo = struct.unpack_from("<H", rec, ao + 0x14)[0]
                    if vl < 12:
                        raise Fail("$VOLUME_INFORMATION shorter than 12 bytes")
                    f.seek(base + ao + vo + 10)
                    flags = struct.unpack("<H", f.read(2))[0]
                    f.seek(-2, 1)
                    f.write(struct.pack("<H", flags | 1))
                    found = True
                    break
                ao += ln
            if not found:
                raise Fail("record 3 has no $VOLUME_INFORMATION")
    facts = ntfsinfo_mft(img, force=True)
    if "0x0001" not in facts.get("Volume Flags", ""):
        raise Fail(f"dirty flag did not stick: {facts.get('Volume Flags')!r}")


class NvmeQemu:
    """q35 + a real 4Kn NVMe namespace, used to mount a 4096-byte-NTFS image.

    The IDE devices QEMU 8.2 exposes cannot report a 4096-byte logical sector
    (`ide-hd` rejects `logical_block_size=4096`), so a genuine 4Kn mount has to
    go through NVMe, exactly like `make test-4kn` does for FAT32/FFS2.
    """

    def __init__(self, boot, nvme_image):
        self.dir = tempfile.mkdtemp(prefix="ferrum-ntfs4k-", dir=os.environ.get("TEST_TMPDIR", "/tmp"))
        self.sock = os.path.join(self.dir, "serial.sock")
        self.cmd = [
            "qemu-system-x86_64", "-M", "q35", "-cpu", "max", "-m", "1024",
            "-drive", f"file={boot},format=raw,if=ide,index=0",
            "-drive", f"file={nvme_image},format=raw,if=none,id=nvme4k",
            "-device",
            "nvme,drive=nvme4k,serial=FERRUMNTFS4K,"
            "logical_block_size=4096,physical_block_size=4096",
            "-nic", "none", "-display", "none", "-no-reboot",
            "-serial", f"unix:{self.sock},server=on,wait=on",
        ]
        self.proc = None
        self.ser = None
        self.buf = b""

    def start(self):
        self.proc = subprocess.Popen(
            self.cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        deadline = time.time() + 600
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
        raise Fail("cannot connect to the 4Kn QEMU serial socket")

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

    def send(self, text, timeout=1800):
        self.ser.sendall(text.encode() + b"\n")
        # Mirror the IDE `Qemu.send` contract: return the raw bytes; the caller
        # applies `strip` exactly once.
        return self.read_until(PROMPT, timeout)

    def stop(self):
        if self.proc and self.proc.poll() is None:
            try:
                self.proc.kill()
            except OSError:
                pass
            try:
                self.proc.wait(10)
            except subprocess.TimeoutExpired:
                pass
        try:
            if self.ser:
                self.ser.close()
        except OSError:
            pass
        shutil.rmtree(self.dir, ignore_errors=True)


class Qemu:
    def __init__(self, boot, ide_drives):
        self.dir = tempfile.mkdtemp(prefix="ferrum-ntfs-qemu-", dir=os.environ.get("TEST_TMPDIR", "/tmp"))
        self.sock = os.path.join(self.dir, "serial.sock")
        cmd = [
            "qemu-system-x86_64", "-M", "pc", "-cpu", "max", "-m", "1024",
            "-drive", f"file={boot},format=raw,if=ide,index=0",
            "-nic", "none", "-display", "none", "-no-reboot",
            "-serial", f"unix:{self.sock},server=on,wait=on",
        ]
        for index, path in ide_drives:
            cmd += ["-drive", f"file={path},format=raw,if=ide,index={index}"]
        self.cmd = cmd
        self.proc = None
        self.ser = None
        self.buf = b""

    def start(self):
        self.proc = subprocess.Popen(
            self.cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        deadline = time.time() + 600
        while time.time() < deadline:
            try:
                s = socket.socket(socket.AF_UNIX)
                s.connect(self.sock)
                s.settimeout(0.05)
                self.ser = s
                return
            except OSError:
                time.sleep(0.05)
        raise Fail("cannot connect to QEMU serial socket")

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

    def send(self, text, timeout=1800):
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


def expect(problems, text, needle, context=""):
    if needle not in text:
        problems.append(f"{context}: missing {needle!r}; got:\n{text[-900:]}")


STAT_RE = re.compile(
    r"^NTFSPROBE-STAT ino=(\d+) size=(\d+) mode=0o([0-7]+) uid=(\d+) gid=(\d+) "
    r"nlink=(\d+) atime=(\d+) mtime=(\d+) ctime=(\d+) kind=(\d+) path=(.*)$")
LIST_RE = re.compile(r"^NTFSPROBE-LIST count=(\d+) path=(.*)$")
NAME_RE = re.compile(r"^NTFSPROBE-NAME name=(.*) path=(.*)$")
HASH_RE = re.compile(r"^NTFSPROBE-HASH size=(\d+) fnv=0x([0-9a-f]+) path=(.*)$")
EROFS_RE = re.compile(r"^NTFSPROBE-EROFS op=(.*) rc=(-?\d+)$")
CASE_RE = re.compile(r"^NTFSPROBE-CASE ok=1 path=(.*)$")
MOUNT_RE = re.compile(r"^NTFSPROBE-MOUNT kind=(\d+) rw=(\d+) free=(\d+) total=(\d+) path=(.*)$")
FINAL_RE = re.compile(r"^NTFSPROBE-FINAL count=(\d+)$")


def parse_probe(text: str, base: str) -> dict:
    def rel(p: str) -> str:
        if p == base:
            return "/"
        if p.startswith(base + "/"):
            return p[len(base):]
        return p
    out = {
        "stat": [],
        "list": {},
        "names": {},
        "hash": {},
        "erofs": [],
        "case": [],
        "mount": {},
        "final": None,
    }
    for line in text.splitlines():
        line = line.strip()
        m = STAT_RE.match(line)
        if m:
            out["stat"].append({
                "ino": int(m.group(1)), "size": int(m.group(2)),
                "mode": int(m.group(3), 8), "uid": int(m.group(4)),
                "gid": int(m.group(5)), "nlink": int(m.group(6)),
                "atime": int(m.group(7)), "mtime": int(m.group(8)),
                "ctime": int(m.group(9)), "kind": int(m.group(10)),
                "path": rel(m.group(11)),
            })
            continue
        m = LIST_RE.match(line)
        if m:
            path = rel(m.group(2))
            out["list"][path] = int(m.group(1))
            # A later listing of the same path replaces the earlier one; the
            # main probe lists "/" once before and once after its mutators.
            out["names"][path] = []
            continue
        m = NAME_RE.match(line)
        if m:
            out["names"].setdefault(rel(m.group(2)), []).append(m.group(1))
            continue
        m = HASH_RE.match(line)
        if m:
            out["hash"][rel(m.group(3))] = (int(m.group(1)), int(m.group(2), 16))
            continue
        m = EROFS_RE.match(line)
        if m:
            out["erofs"].append((m.group(1), int(m.group(2))))
            continue
        m = CASE_RE.match(line)
        if m:
            out["case"].append(rel(m.group(1)))
            continue
        m = MOUNT_RE.match(line)
        if m:
            out["mount"][m.group(5)] = tuple(int(m.group(i)) for i in range(1, 5))
            continue
        m = FINAL_RE.match(line)
        if m:
            out["final"] = int(m.group(1))
            continue
    return out


def check_listing(problems, probe, path, expected, context):
    got = sorted(probe["names"].get(path, []))
    if got != sorted(expected):
        missing = sorted(set(expected) - set(got))
        extra = sorted(set(got) - set(expected))
        problems.append(f"{context}: listing {path} mismatch missing={missing} extra={extra}")
    if probe["list"].get(path) != len(expected):
        problems.append(
            f"{context}: listing count {path} = {probe['list'].get(path)} != {len(expected)}")


def parent_of(path: str) -> str:
    head, _, _ = path.rpartition("/")
    return head or "/"


def base_of(path: str) -> str:
    return path.rsplit("/", 1)[-1]


def check_stat(problems, probe, path, img, force=False, mode=None):
    facts = ntfsinfo_file(img, path, force=force)
    sizes = ntfsls_long(img, parent_of(path))
    want_size = sizes.get(base_of(path))
    entries = [s for s in probe["stat"] if s["path"] == path]
    if not entries:
        problems.append(f"probe printed no stat for {path}")
        return
    for s in entries:
        if want_size is not None and s["size"] != want_size:
            problems.append(f"{path}: size {s['size']} != ntfsls {want_size}")
        if (s["ino"] & 0xFFFFFFFFFFFF) != facts["ino"]:
            problems.append(f"{path}: ino {s['ino'] & 0xFFFFFFFFFFFF} != ntfsinfo {facts['ino']}")
        if s["nlink"] != facts["nlink"]:
            problems.append(f"{path}: nlink {s['nlink']} != ntfsinfo {facts['nlink']}")
        if s["mtime"] != facts["mtime"]:
            problems.append(f"{path}: mtime {s['mtime']} != ntfsinfo {facts['mtime']}")
        if s["atime"] != facts["atime"]:
            problems.append(f"{path}: atime {s['atime']} != ntfsinfo {facts['atime']}")
        if s["ctime"] != facts["ctime"]:
            problems.append(f"{path}: ctime {s['ctime']} != ntfsinfo {facts['ctime']}")
        if s["uid"] != 0 or s["gid"] != 0:
            problems.append(f"{path}: uid/gid {s['uid']}/{s['gid']} != 0/0")
        want = mode if mode is not None else (0o040755 if s["kind"] == 1 else 0o100644)
        if s["mode"] != want:
            problems.append(f"{path}: mode 0o{s['mode']:o} != 0o{want:o}")
        if s["kind"] == 1 and s["size"] != 0:
            problems.append(f"{path}: directory stat size {s['size']} != 0")


def check_hash(problems, probe, path, img):
    want = ntfscat(img, path)
    entry = probe["hash"].get(path)
    if entry is None:
        problems.append(f"probe printed no hash for {path}")
        return
    size, h = entry
    if size != len(want):
        problems.append(f"{path}: probe size {size} != ntfscat {len(want)}")
    if h != fnv1a(want):
        problems.append(f"{path}: FNV {h:#x} != ntfscat {fnv1a(want):#x}")


def check_mount(problems, probe, point, img, force=False):
    facts = ntfsinfo_mft(img, force=force)
    cluster = int(facts["Cluster Size"])
    clusters = int(facts["Volume Size in Clusters"])
    free = int(facts["Free Clusters"].split()[0])
    got = probe["mount"].get(point)
    if got is None:
        problems.append(f"probe printed no mount info for {point}")
        return
    kind, rw, got_free, got_total = got
    if kind != NTFS_MOUNT_KIND or rw != 0:
        problems.append(f"{point}: mount kind/rw {kind}/{rw} != {NTFS_MOUNT_KIND}/0")
    if got_total != clusters * cluster:
        problems.append(f"{point}: total {got_total} != ntfsinfo {clusters * cluster}")
    if got_free != free * cluster:
        problems.append(f"{point}: free {got_free} != ntfsinfo {free * cluster}")


def check_geometry(problems, boot_out, img, label, dirty=False):
    facts = boot_facts(img)
    mft = ntfsinfo_mft(img, force=dirty)
    pat = re.compile(
        r"ntfs: serial 0x([0-9a-f]+), (\d+)-byte sectors, (\d+)-byte clusters, "
        r"(\d+) clusters, MFT@(\d+) MFTMirr@(\d+) record (\d+) index (\d+), "
        r'label "([^"]*)"')
    m = pat.search(boot_out)
    if not m:
        problems.append(f"{label}: no ntfs geometry line; got:\n{boot_out[-1200:]}")
        return
    serial = int(m.group(1), 16)
    if serial != facts["serial"]:
        problems.append(f"{label}: serial {serial:#x} != boot sector {facts['serial']:#x}")
    if int(m.group(2)) != facts["sector"]:
        problems.append(f"{label}: sector size {m.group(2)} != {facts['sector']}")
    if int(m.group(3)) != facts["cluster"]:
        problems.append(f"{label}: cluster size {m.group(3)} != {facts['cluster']}")
    clusters = int(facts["total_sectors"]) // facts["spc"]
    if int(m.group(4)) != clusters:
        problems.append(f"{label}: cluster count {m.group(4)} != {clusters}")
    if int(m.group(5)) != facts["mft"] or int(m.group(6)) != facts["mftmirr"]:
        problems.append(f"{label}: MFT/Mirror {m.group(5)}/{m.group(6)} != "
                        f"{facts['mft']}/{facts['mftmirr']}")
    if int(m.group(7)) != int(mft["MFT Record Size"].split()[0]):
        problems.append(f"{label}: record size {m.group(7)} != ntfsinfo")
    if int(m.group(8)) != int(mft["Index Block Size"].split()[0]):
        problems.append(f"{label}: index block size {m.group(8)} != ntfsinfo")
    if m.group(9) != mft["Volume Name"]:
        problems.append(f"{label}: label {m.group(9)!r} != ntfsinfo {mft['Volume Name']!r}")


def main() -> int:
    if not os.path.exists(KERNEL):
        print(f"missing {KERNEL}; run `make` first")
        return 2
    work = tempfile.mkdtemp(prefix="ferrum-ntfs-work-", dir=os.environ.get("TEST_TMPDIR", "/tmp"))
    notes, failures = [], []
    images = {}
    hashes = {}
    try:
        require_tools()
        script = fixture_script(work)
        mnt = os.path.join(work, "mnt")

        main_img = os.path.join(work, "main.img")
        frag_img = os.path.join(work, "frag.img")
        small_img = os.path.join(work, "small.img")
        dirty_img = os.path.join(work, "dirty.img")
        bad4k_img = os.path.join(work, "bad4k.img")

        mkntfs(main_img, 64, MAIN_CLUSTER, 512, "FERRUMNTFS")
        build_fixture(work, script, main_img, mnt, "main")
        mkntfs(frag_img, 64, MAIN_CLUSTER, 512, "FERRUMFRAG")
        build_fixture(work, script, frag_img, mnt, "frag")
        mkntfs(small_img, 16, SMALL_CLUSTER, 512, "FERRUMSMALL")
        build_fixture(work, script, small_img, mnt, "small")
        shutil.copyfile(small_img, dirty_img)
        mark_dirty(dirty_img)
        # The 4Kn fixture is a real volume with the small volume's contents:
        # boot 3 mounts it over a genuine 4096-byte NVMe namespace and reads
        # every file, so the fixture must exercise MFT records, INDX blocks
        # and multi-cluster data on 4Kn media.
        mkntfs(bad4k_img, 32, 4096, 4096, "FERRUM4K")
        build_fixture(work, script, bad4k_img, mnt, "small")
        images = {
            "main": main_img, "frag": frag_img, "small": small_img,
            "dirty": dirty_img, "bad4k": bad4k_img,
        }
        hashes = {k: sha256(v) for k, v in images.items()}
        notes.append("fixtures: main/frag 4K clusters, small 512B clusters, dirty, 4Kn-shaped")

        # Host assertions that the fixtures exercise what the probe assumes.
        main_mft = ntfsinfo_mft(main_img)
        if int(main_mft["Cluster Size"]) != MAIN_CLUSTER:
            failures.append("main fixture is not 4 KiB clusters")
        root_inode = ntfsls_inodes(main_img, "/").get("many")
        if root_inode is None:
            failures.append("main fixture has no /many directory")
        else:
            info = run(["ntfsinfo", "-i", str(root_inode), main_img])
            if "INDEX_ALLOCATION" not in (info.stdout + info.stderr):
                failures.append("/many did not get $INDEX_ALLOCATION; fixture cannot test INDX blocks")
        frag_info = run(["ntfsinfo", "-v", "-F", "/frag2.bin", frag_img])
        if "ATTRIBUTE_LIST" not in (frag_info.stdout + frag_info.stderr):
            failures.append("frag fixture did not produce $ATTRIBUTE_LIST; "
                            "host ntfs-3g allocator changed")
        small_mft = ntfsinfo_mft(small_img)
        if int(small_mft["Cluster Size"]) != SMALL_CLUSTER:
            failures.append("small fixture is not 512-byte clusters")
        if int(small_mft["Index Block Size"]) <= SMALL_CLUSTER:
            failures.append("small fixture index block does not span clusters")
        dirty_mft = ntfsinfo_mft(dirty_img, force=True)
        if "0x0001" not in dirty_mft.get("Volume Flags", ""):
            failures.append("dirty fixture does not report Volume Flags 0x0001")
        bad4k = boot_facts(bad4k_img)
        if bad4k["sector"] != 4096:
            failures.append("bad4k fixture is not a 4096-byte-sector image")
        notes.append("host facts: main %s clusters x %s B, small %s x %s B, dirty flag 0x0001"
                     % (main_mft["Volume Size in Clusters"], main_mft["Cluster Size"],
                        small_mft["Volume Size in Clusters"], small_mft["Cluster Size"]))

        probe = build_probe(work)
        boot = build_boot_image(work, probe)
        boot_hash = sha256(boot)
        notes.append("probe: static native ELF validated; custom boot image built")

        # ---------------- boot 1: main + frag + small ----------------------
        q = Qemu(boot, [(1, main_img), (2, frag_img), (3, small_img)])
        q.start()
        out1 = {}
        try:
            boot_text = strip(q.read_until(PROMPT, 3600))
            out1["<boot>"] = boot_text
            if not boot_text:
                boot_text = strip(q.buf)
            if "FerrumFS2 mounted at /disk" not in boot_text:
                raise Fail(f"boot did not mount /disk; got:\n{boot_text[-4000:]}")

            def cmd(text, timeout=1800):
                out = strip(q.send(text, timeout))
                if PANIC.search(out):
                    failures.append(f"`{text}` produced a panic marker")
                out1[text] = out
                return out

            blk = cmd("blk")
            for needle in ("ata0s", "ata1m", "ata1s"):
                expect(failures, blk, needle, "blk inventory")

            # A writable request is refused before a mount entry exists.
            rw = cmd("mount ntfs ata0s /mnt/ntfs rw")
            expect(failures, rw, "ntfs is read-only", "writable mount refusal")
            expect(failures, rw, "use 'ro'", "writable mount named reason")
            if re.search(r"(?m)^/mnt/ntfs\s", cmd("mounts")):
                failures.append("a refused writable mount left an entry in `mounts`")

            m = cmd("mount ntfs ata0s /mnt/ntfs ro")
            expect(failures, m, "mount: ata0s on /mnt/ntfs (ntfs, ro)", "main mount")
            check_geometry(failures, m, main_img, "main")
            expect(failures, cmd("mounts"), "/mnt/ntfs", "mounts view")
            df = cmd("df")
            expect(failures, df, "/mnt/ntfs", "df mount row")
            expect(failures, df, "ntfs", "df filesystem type")

            out = cmd("run /disk/bin/ntfsprobe /mnt/ntfs main", 1800)
            expect(failures, out, "NTFSPROBE-OK", "main probe")
            p = parse_probe(out, "/mnt/ntfs")
            check_listing(failures, p, "/", ntfsls_names(main_img, "/"), "main")
            for sub in ("/dir", "/dir/sub", "/many", "/links"):
                check_listing(failures, p, sub, ntfsls_names(main_img, sub), "main")
            check_listing(failures, p, "/", ntfsls_names(main_img, "/"), "main-final")
            if p["final"] != 11:
                failures.append(f"main final root count {p['final']} != 11")
            for path in ("/hello.txt", "/README.TXT", "/" + LONG, "/" + CAFE,
                         "/" + ROCKET, "/big.bin", "/empty.bin", "/sparse.bin",
                         "/dir/nested.txt", "/dir/sub/deeper.txt",
                         "/links/a.txt", "/links/b.txt"):
                check_stat(failures, p, path, main_img)
                check_hash(failures, p, path, main_img)
            check_stat(failures, p, "/dir", main_img)
            check_mount(failures, p, "/mnt/ntfs", main_img)
            for want in ("/HELLO.TXT", "/ReadMe.TxT",
                         "/long file name with spaces.txt", "/DIR/NESTED.TXT",
                         "/CAFÉ.TXT"):
                if want not in p["case"]:
                    failures.append(f"case-insensitive lookup did not report {want}")
            if len(p["erofs"]) != 12:
                failures.append(f"main probe reported {len(p['erofs'])} EROFS checks, expected 12")
            for op, rc in p["erofs"]:
                if rc != -30:
                    failures.append(f"main mutator {op} returned {rc}, not EROFS (-30)")

            # A second mount of the live volume is refused.
            busy = cmd("mount ntfs ata0s /mnt/ntfs2 ro")
            expect(failures, busy, "already mounted", "second mount refusal")

            # Auto-detection selects NTFS without -t.
            fm = cmd("mount ata1m /mnt/frag ro")
            expect(failures, fm, "mount: ata1m on /mnt/frag (ntfs, ro)", "frag auto mount")
            check_geometry(failures, fm, frag_img, "frag")
            out = cmd("run /disk/bin/ntfsprobe /mnt/frag frag", 1800)
            expect(failures, out, "NTFSPROBE-OK", "frag probe")
            pf = parse_probe(out, "/mnt/frag")
            check_listing(failures, pf, "/", ntfsls_names(frag_img, "/"), "frag")
            for path in ("/frag2.bin", "/hello.txt"):
                check_stat(failures, pf, path, frag_img)
                check_hash(failures, pf, path, frag_img)
            check_mount(failures, pf, "/mnt/frag", frag_img)
            notes.append("frag probe: 300-run $DATA + extension record + $ATTRIBUTE_LIST")

            sm = cmd("mount ntfs ata1s /mnt/small ro")
            expect(failures, sm, "mount: ata1s on /mnt/small (ntfs, ro)", "small mount")
            check_geometry(failures, sm, small_img, "small")
            out = cmd("run /disk/bin/ntfsprobe /mnt/small small", 1800)
            expect(failures, out, "NTFSPROBE-OK", "small probe")
            ps = parse_probe(out, "/mnt/small")
            check_listing(failures, ps, "/", ntfsls_names(small_img, "/"), "small")
            check_listing(failures, ps, "/dir", ntfsls_names(small_img, "/dir"), "small")
            for path in ("/hello.txt", "/big.bin", "/dir/nested.txt"):
                check_stat(failures, ps, path, small_img)
                check_hash(failures, ps, path, small_img)
            check_mount(failures, ps, "/mnt/small", small_img)
            notes.append("small probe: 512-byte clusters, 4096-byte INDX over 8 clusters")

            # Shell reads and the non-empty umount rule.
            ls = cmd("ls /mnt/ntfs")
            for name in ("hello.txt", "README.TXT", LONG, CAFE, ROCKET,
                         "big.bin", "sparse.bin", "empty.bin", "dir", "many", "links"):
                expect(failures, ls, name, "shell ls main")
            cat = cmd("cat /mnt/ntfs/hello.txt")
            expect(failures, cat, HELLO.decode().strip(), "shell cat main")
            um = cmd("umount /mnt/ntfs")
            expect(failures, um, "device busy", "non-empty umount")

            cmd("shutdown", 60)
            time.sleep(1)
        finally:
            q.stop()

        # ---------------- boot 2: dirty + 4Kn-shaped refusal ---------------
        q = Qemu(boot, [(1, dirty_img), (2, bad4k_img), (3, small_img)])
        q.start()
        out2 = {}
        try:
            boot_text = strip(q.read_until(PROMPT, 3600))
            out2["<boot>"] = boot_text
            if not boot_text:
                boot_text = strip(q.buf)
            if "FerrumFS2 mounted at /disk" not in boot_text:
                raise Fail(f"boot 2 did not mount /disk; got:\n{boot_text[-4000:]}")

            def cmd2(text, timeout=1800):
                out = strip(q.send(text, timeout))
                if PANIC.search(out):
                    failures.append(f"boot2 `{text}` produced a panic marker")
                out2[text] = out
                return out

            blk2 = cmd2("blk")
            notes.append("boot2 block inventory: " + " | ".join(
                line.strip() for line in blk2.splitlines()
                if "ata" in line))
            dm = cmd2("mount ntfs ata0s /mnt/dirty ro")
            expect(failures, dm, "mount: ata0s on /mnt/dirty (ntfs, ro, dirty)", "dirty mount")
            expect(failures, dm, "WARNING: volume is dirty", "dirty diagnostic")
            check_geometry(failures, dm, dirty_img, "dirty", dirty=True)
            out = cmd2("run /disk/bin/ntfsprobe /mnt/dirty dirty", 1800)
            expect(failures, out, "NTFSPROBE-OK", "dirty probe")
            pd = parse_probe(out, "/mnt/dirty")
            check_listing(failures, pd, "/", ntfsls_names(small_img, "/"), "dirty")
            for path in ("/hello.txt", "/big.bin"):
                check_stat(failures, pd, path, small_img)
                check_hash(failures, pd, path, small_img)
            check_mount(failures, pd, "/mnt/dirty", small_img)
            notes.append("dirty volume: mounted ro with named warning, files readable")

            # The 4096-byte-sector image is not an IDE device: IDE cannot
            # report a 4Kn logical sector, so mounting it here must be refused
            # by the sector-size check (a 4096-byte BPB on a 512-byte device
            # would misaddress every LCN).
            bad = cmd2("mount ntfs ata1m /mnt/bad4k ro")
            expect(failures, bad, "does not match the device logical sector size",
                   "4Kn-on-512n refusal diagnostic")
            if re.search(r"(?m)^/mnt/bad4k\s", cmd2("mounts")):
                failures.append("the mismatched-sector mount left an entry in `mounts`")
            notes.append("4096-byte BPB on a 512-byte IDE device refused by the sector check")

            cmd2("shutdown", 60)
            time.sleep(1)
        finally:
            q.stop()

        # ---------------- boot 3: real 4Kn NVMe mount ----------------------
        q4 = NvmeQemu(boot, bad4k_img)
        q4.start()
        out4 = {}
        try:
            boot_text = strip(q4.read_until(PROMPT, 3600))
            out4["<boot>"] = boot_text
            if not boot_text:
                boot_text = strip(q4.buf)
            if "4096 B LBA" not in boot_text:
                raise Fail(f"boot 3 did not see the 4Kn NVMe namespace; got:\n{boot_text[-4000:]}")

            def cmd4(text, timeout=1800):
                out = strip(q4.send(text, timeout))
                if PANIC.search(out):
                    failures.append(f"boot4kn `{text}` produced a panic marker")
                out4[text] = out
                return out

            blk4 = cmd4("blk")
            expect(failures, blk4, "nvme0", "4Kn NVMe inventory")
            expect(failures, blk4, "4096 B (4Kn)", "4Kn geometry line")

            # The NTFS image is a raw whole-disk volume (mkntfs writes the BPB
            # at LBA 0), so it mounts as nvme0:0, not a partition.
            m4 = cmd4("mount ntfs nvme0:0 /mnt/n4kn ro")
            expect(failures, m4, "mount: nvme0:0 on /mnt/n4kn (ntfs, ro)", "4Kn NTFS mount")
            check_geometry(failures, m4, bad4k_img, "4kn")
            out = cmd4("run /disk/bin/ntfsprobe /mnt/n4kn 4kn", 1800)
            expect(failures, out, "NTFSPROBE-OK", "4Kn probe")
            pd = parse_probe(out, "/mnt/n4kn")
            for path in ("/hello.txt", "/big.bin", "/dir/nested.txt"):
                check_stat(failures, pd, path, bad4k_img, force=True)
                check_hash(failures, pd, path, bad4k_img)
            check_mount(failures, pd, "/mnt/n4kn", bad4k_img, force=True)
            notes.append("4Kn NVMe NTFS volume mounted read-only and read exactly")

            cmd4("shutdown", 60)
            time.sleep(1)
        finally:
            q4.stop()
    except Fail as e:
        failures.append(str(e))
    finally:
        # Verify the guest never wrote the images *before* the workdir is
        # removed.  The boot image is checked too.
        for name, path in images.items():
            if os.path.exists(path) and sha256(path) != hashes[name]:
                failures.append(f"the {name} NTFS fixture changed during the test")
        if images and all(os.path.exists(p) for p in images.values()):
            notes.append("all NTFS fixture sha256 values unchanged")
        if 'boot' in locals() and os.path.exists(boot):
            if sha256(boot) != boot_hash:
                failures.append("the boot image changed during the test")
            else:
                notes.append("boot image sha256 unchanged")
        if os.environ.get("KEEP_WORK"):
            print(f"  workdir kept: {work}")
        else:
            shutil.rmtree(work, ignore_errors=True)

    with open(SERIAL_LOG, "w", encoding="utf-8", errors="replace") as f:
        for key, value in (out1 if 'out1' in locals() else {}).items():
            f.write(f"$ {key}\n{value}\n")
        for key, value in (out2 if 'out2' in locals() else {}).items():
            f.write(f"$ {key}\n{value}\n")
    log = "\n".join([
        "NTFS read-only mount test",
        f"boot: {boot if 'boot' in locals() else '?'}",
        *[f"  note: {n}" for n in notes],
        *[f"  FAIL: {f}" for f in failures],
        "RESULT: " + ("FAIL" if failures else "PASS"),
    ])
    with open(LOG, "w") as f:
        f.write(log + "\n")
    print(log)
    print(f"  log: {LOG}")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
