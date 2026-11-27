#!/usr/bin/env python3
"""ext2/ext3/ext4 read-write test: guest mutations, host fsck + debugfs proof.

The kernel's ext4 driver is the only writer of ext-family volumes that
FerrumOS has, so this test never trusts the kernel's own view of what it wrote.
Real host images are built with `mke2fs`, the guest mounts each read-write and
performs the operation set, and the images are then checked with the
independent host tools:

  * `e2fsck -fn` must report no errors (exit status 0, no "Fix?" lines);
  * `debugfs` must show every persisted file with the exact size and content
    the guest wrote, and the free-block/free-inode counters must agree with
    `dumpe2fs`;
  * a second boot must read bytes written by the first (remount persistence).

Fixtures:

  * ata0s: 64 MiB ext4, 4 KiB blocks, `metadata_csum` + `extent` + `64bit`
    (the modern `mke2fs` feature set minus the journal, which this driver
    cannot commit), exercising the checksummed extent path;
  * ata1m: 64 MiB ext2, 1 KiB blocks, 128-byte inodes, no extents.  The
    classic indirect block map is the path ext4 volumes never take;
  * ata1s: 32 MiB ext4, 1 KiB blocks with `metadata_csum` and extents, to
    cover 1 KiB directories and extent splits at a small block size;
  * a 4 MiB ext4 volume with almost no free space, for the ENOSPC path;
  * a journaled ext4 control: a writable mount must be refused (this driver
    has no journal replay or commit), the image must stay byte-identical, and
    a read-only mount must still work.

The guest probe is injected into the boot image's FFS2 partition, so the test
builds its own boot image from the just-built kernel/loaders.  Its SHA-256 is
compared before and after to prove the test never wrote the OS disk.

Runs one QEMU guest at a time (TCG only on this host).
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
LOG = os.path.join(BUILD, "fs-ext4-rw.log")
PROBE_SRC = os.path.join(HERE, "ext4_rw_probe.rs")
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

BLOCK = 4096
PERSIST_BLOCKS = 12


class Fail(Exception):
    pass


def run(cmd, **kw):
    return subprocess.run(cmd, capture_output=True, text=True, check=False, **kw)


def strip(data: bytes) -> str:
    return ANSI.sub(b"", data).decode("utf-8", "replace").replace("\r", "")


def sha256(path: str) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def build_probe(work: str) -> str:
    env = dict(os.environ)
    env["PATH"] = env.get("HOME", "/root") + "/.cargo/bin:" + env.get("PATH", "")
    out = os.path.join(work, "ext4_rw_probe")
    r = run(["rustc", *RUSTC_COMMON, "-o", out, PROBE_SRC], env=env)
    if r.returncode != 0:
        raise Fail(f"probe build failed:\n{r.stderr[-4000:]}")
    v = run([os.path.join(ROOT, "user", "validate.sh"), "--mode", "static", out])
    if v.returncode != 0:
        raise Fail(f"probe validation failed:\n{v.stdout[-2000:]}{v.stderr[-2000:]}")
    return out


def mkext4(path: str, size_mb: int, block: int, feats: str, inode_size: int) -> None:
    with open(path, "wb") as f:
        f.truncate(size_mb * 1024 * 1024)
    cmd = ["mkfs.ext4", "-q", "-F", "-b", str(block), "-I", str(inode_size)]
    if feats:
        cmd += ["-O", feats]
    cmd.append(path)
    r = run(cmd)
    if r.returncode != 0:
        raise Fail(f"mkfs.ext4 {path}: {r.stderr}")


def mkfs_ext2(path: str, size_mb: int) -> None:
    with open(path, "wb") as f:
        f.truncate(size_mb * 1024 * 1024)
    r = run(["mkfs.ext2", "-q", "-F", "-b", "1024", "-I", "128", path])
    if r.returncode != 0:
        raise Fail(f"mkfs.ext2 {path}: {r.stderr}")


def build_boot_image(work: str, probe: str) -> str:
    for path in (KERNEL, STAGE1, STAGE2, ESP):
        if not os.path.exists(path):
            raise Fail(f"missing {path}; run `make` first")
    fs = os.path.join(work, "ffs2-probe.img")
    r = run([
        sys.executable, os.path.join(ROOT, "tools", "mkffs2.py"),
        "--out", fs, "--size-mb", "32", "--label", "FERRUM",
        "--put", probe, "/bin/ext4_rw_probe",
    ])
    if r.returncode != 0:
        raise Fail(f"mkffs2 failed:\n{r.stdout[-800:]}{r.stderr[-800:]}")
    ffs2_read = os.path.join(ROOT, "ffs2", "target", "release", "ffs2-read")
    if os.path.exists(ffs2_read):
        r = run([ffs2_read, "--image", fs, "ls", "/bin"])
        if r.returncode != 0 or "ext4_rw_probe" not in r.stdout:
            raise Fail(f"probe is missing from the FFS2 fixture:\n{r.stdout[-800:]}{r.stderr[-800:]}")
    boot = os.path.join(work, "ferrum-ext4rw.img")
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


def debugfs_dump(img: str, path: str) -> bytes:
    out = os.path.join(os.path.dirname(img), "dump.bin")
    try:
        os.unlink(out)
    except FileNotFoundError:
        pass
    r = run(["debugfs", "-R", f"dump {path} {out}", img])
    if r.returncode != 0 or not os.path.exists(out):
        raise Fail(f"debugfs dump {path} on {img} failed:\n{r.stdout[-600:]}{r.stderr[-600:]}")
    with open(out, "rb") as f:
        return f.read()


def debugfs_stat(img: str, path: str) -> dict:
    out = run(["debugfs", "-R", f"stat {path}", img]).stdout
    if "Inode:" not in out:
        raise Fail(f"debugfs stat {path} on {img} failed:\n{out}")
    d = {}
    # debugfs packs several fields on one line ("Inode: N Type: ... Flags: ...",
    # "Links: N Blockcount: N"), so every field is searched by name, not by
    # line prefix.
    m = re.search(r"Inode:\s*(\d+)\s+Type:\s*(\w+)", out)
    if m:
        d["ino"] = int(m.group(1))
        d["type"] = m.group(2)
    m = re.search(r"\bSize:\s*(\d+)", out)
    if m:
        d["size"] = int(m.group(1))
    m = re.search(r"\bLinks:\s*(\d+)", out)
    if m:
        d["links"] = int(m.group(1))
    m = re.search(r"\bBlockcount:\s*(\d+)", out)
    if m:
        d["blocks"] = int(m.group(1))
    m = re.search(r"\bFlags:\s*(0x[0-9a-f]+)", out)
    if m:
        d["flags"] = int(m.group(1), 16)
    return d


def debugfs_ls(img: str, path: str) -> str:
    return run(["debugfs", "-R", f"ls -l {path}", img]).stdout


def dumpe2fs_hdr(img: str) -> dict:
    r = run(["dumpe2fs", "-h", img])
    if r.returncode != 0:
        raise Fail(f"dumpe2fs: {r.stderr}")
    out = {}
    for line in r.stdout.splitlines():
        if ":" in line:
            k, _, v = line.partition(":")
            out[k.strip()] = v.strip()
    return out


def group_free_totals(img: str) -> tuple[int, int]:
    """Sum the per-group free-block/inode ranges printed by dumpe2fs.

    Only lines inside a `Group N:` section are counted: the header also has
    `Free blocks:`/`Free inodes:` totals, and counting both would double the
    value.  A group with exactly one free block prints a bare number, not a
    range, so both forms are handled.
    """
    out = run(["dumpe2fs", img]).stdout
    free_blocks = 0
    free_inodes = 0
    in_group = False

    def count(text: str) -> int:
        total = 0
        for part in text.split(","):
            part = part.strip()
            if not part:
                continue
            if "-" in part:
                a, b = part.split("-", 1)
                total += int(b) - int(a) + 1
            else:
                total += 1
        return total

    for line in out.splitlines():
        s = line.strip()
        if s.startswith("Group ") and ":" in s:
            in_group = True
            continue
        if not in_group:
            continue
        if s.startswith("Free blocks:"):
            free_blocks += count(s[len("Free blocks:"):])
        elif s.startswith("Free inodes:"):
            free_inodes += count(s[len("Free inodes:"):])
    return free_blocks, free_inodes


def e2fsck_check(img: str, problems: list[str], label: str) -> str:
    """Run `e2fsck -fn` and require a clean volume.  Returns its output."""
    r = run(["e2fsck", "-fn", img])
    out = r.stdout + r.stderr
    if r.returncode != 0:
        problems.append(f"{label}: e2fsck -fn exit {r.returncode}:\n{out[-3000:]}")
    for line in out.splitlines():
        low = line.strip().lower()
        if low.startswith("fix?") or "filesystem still has errors" in low:
            problems.append(f"{label}: e2fsck reported: {line.strip()}")
            break
    if "Pass 1:" not in out or "Pass 5:" not in out:
        problems.append(f"{label}: e2fsck did not complete all passes:\n{out[-1200:]}")
    return out


class Qemu:
    def __init__(self, boot: str, drives):
        self.dir = tempfile.mkdtemp(prefix="ferrum-ext4rw-qemu-")
        self.sock = os.path.join(self.dir, "serial.sock")
        cmd = [
            "qemu-system-x86_64", "-M", "pc", "-cpu", "max", "-m", "1024",
            "-drive", f"file={boot},format=raw,if=ide,index=0",
            "-nic", "none", "-display", "none", "-no-reboot",
            "-serial", f"unix:{self.sock},server=on,wait=on",
        ]
        for index, path in drives:
            cmd += ["-drive", f"file={path},format=raw,if=ide,index={index}"]
        self.cmd = cmd
        self.proc = None
        self.ser = None
        self.buf = b""

    def start(self):
        self.proc = subprocess.Popen(
            self.cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        deadline = time.time() + 60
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
        raise Fail("cannot connect to the QEMU serial socket")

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

    def send(self, text, timeout=900):
        self.ser.sendall(text.encode() + b"\n")
        return strip(self.read_until(PROMPT, timeout))

    def stop(self):
        try:
            if self.proc and self.proc.poll() is None:
                try:
                    self.ser.sendall(b"shutdown\n")
                except OSError:
                    pass
                deadline = time.time() + 30
                while self.proc.poll() is None and time.time() < deadline:
                    time.sleep(0.1)
                if self.proc.poll() is None:
                    self.proc.terminate()
                try:
                    self.proc.wait(10)
                except subprocess.TimeoutExpired:
                    self.proc.kill()
        finally:
            shutil.rmtree(self.dir, ignore_errors=True)


def expect(problems, text, needle, context=""):
    if needle not in text:
        problems.append(f"{context}: missing {needle!r}; got:\n{text[-900:]}")


def pattern(blocks: int, bs: int) -> bytes:
    return bytes(((blk + i) & 0xFF) for blk in range(blocks) for i in range(bs))


def session(problems, notes, boot, drives, commands):
    q = Qemu(boot, drives)
    q.start()
    checks = 0
    try:
        bootlog = strip(q.read_until(PROMPT, 600))
        if "FerrumFS2 mounted at /disk" not in bootlog:
            problems.append(f"boot did not mount /disk; got:\n{bootlog[-800:]}")
        for text, timeout in commands:
            checks += 1
            out = q.send(text, timeout)
            if PANIC.search(out):
                problems.append(f"`{text}` produced a panic marker:\n{out[-600:]}")
            yield text, out
        try:
            q.ser.sendall(b"shutdown\n")
        except OSError:
            pass
    finally:
        q.stop()
    notes.append(f"guest commands: {checks}")


def main() -> int:
    for tool in ("mkfs.ext4", "mkfs.ext2", "debugfs", "dumpe2fs", "e2fsck"):
        if shutil.which(tool) is None:
            print(f"ext4-rw test: {tool} not found (need e2fsprogs)")
            return 2
    work = tempfile.mkdtemp(prefix="ferrum-ext4rw-work-")
    notes, failures = [], []
    fsck_out = {}
    checks = 0
    try:
        probe = build_probe(work)
        boot = build_boot_image(work, probe)
        boot_hash = sha256(boot)
        notes.append("probe: static native ELF, validated; boot image built with probe")

        # -- fixtures ------------------------------------------------------
        ext4 = os.path.join(work, "ext4-4k.img")
        ext2 = os.path.join(work, "ext2-1k.img")
        ext4k = os.path.join(work, "ext4-1k.img")
        tiny = os.path.join(work, "ext4-tiny.img")
        journal = os.path.join(work, "ext4-journal.img")

        # No journal: this driver cannot commit one, so a writable fixture
        # must not carry one.  `-O` is additive to mke2fs' defaults, so the
        # journal must be disabled explicitly.  metadata_csum stays on.
        mkext4(ext4, 64, 4096,
               "^has_journal,extent,64bit,metadata_csum,flex_bg,sparse_super", 256)
        mkfs_ext2(ext2, 64)
        mkext4(ext4k, 32, 1024,
               "^has_journal,extent,metadata_csum,flex_bg,sparse_super", 256)
        mkext4(tiny, 4, 1024,
               "^has_journal,extent,metadata_csum,flex_bg,sparse_super", 256)
        mkext4(journal, 32, 4096, "", 256)  # mke2fs defaults: has_journal

        # The tiny volume is unmounted after the ENOSPC run; remove the
        # default /lost+found so its root can actually become empty (the VFS
        # refuses to detach a mount whose root still has entries).
        r = run(["debugfs", "-w", "-R", "rmdir /lost+found", tiny])
        r = run(["debugfs", "-w", "-R", "sif / links_count 2", tiny])

        facts = {
            "ext4": dumpe2fs_hdr(ext4),
            "ext2": dumpe2fs_hdr(ext2),
            "ext4k": dumpe2fs_hdr(ext4k),
            "tiny": dumpe2fs_hdr(tiny),
            "journal": dumpe2fs_hdr(journal),
        }
        if facts["ext4"]["Block size"] != "4096":
            raise Fail("ext4 fixture is not 4 KiB blocks")
        if facts["ext2"]["Block size"] != "1024":
            raise Fail("ext2 fixture is not 1 KiB blocks")
        if facts["ext4k"]["Block size"] != "1024":
            raise Fail("ext4 1K fixture is not 1 KiB blocks")
        if "has_journal" not in facts["journal"]["Filesystem features"]:
            raise Fail("journal fixture has no journal feature")
        if "has_journal" in facts["ext4"]["Filesystem features"]:
            raise Fail("ext4 fixture unexpectedly has a journal")
        if "metadata_csum" not in facts["ext4"]["Filesystem features"]:
            raise Fail("ext4 fixture lost metadata_csum")
        notes.append(
            "fixtures: ext4 4K metadata_csum+extent, ext2 1K indirect, "
            "ext4 1K, 4M tiny, 4K has_journal control")

        journal_hash = sha256(journal)

        # =================================================================
        # Boot 1: mutate ext4 4K, ext2 1K and ext4 1K.
        # =================================================================
        cmds1 = [
            ("blk", 120),
            ("mount ext4 ata0s /mnt/w rw", 180),
            ("run /disk/bin/ext4_rw_probe /mnt/w basic", 900),
            ("run /disk/bin/ext4_rw_probe /mnt/w big", 900),
            ("run /disk/bin/ext4_rw_probe /mnt/w persist", 900),
            ("run /disk/bin/ext4_rw_probe /mnt/w split", 900),
            ("mount ext4 ata1m /mnt/e2 rw", 180),
            ("run /disk/bin/ext4_rw_probe /mnt/e2 basic", 900),
            ("run /disk/bin/ext4_rw_probe /mnt/e2 big", 900),
            ("run /disk/bin/ext4_rw_probe /mnt/e2 persist", 900),
            ("run /disk/bin/ext4_rw_probe /mnt/e2 split", 900),
            ("mount ext4 ata1s /mnt/e4k rw", 180),
            ("run /disk/bin/ext4_rw_probe /mnt/e4k basic", 900),
            ("run /disk/bin/ext4_rw_probe /mnt/e4k big", 900),
            ("run /disk/bin/ext4_rw_probe /mnt/e4k persist", 900),
            ("run /disk/bin/ext4_rw_probe /mnt/e4k split", 900),
            ("sync", 300),
        ]
        drives1 = [(1, ext4), (2, ext2), (3, ext4k)]
        out1 = {}
        for text, out in session(failures, notes, boot, drives1, cmds1):
            out1[text] = out
            checks += 1
        boot1_failures = len(failures)
        expect(failures, out1["blk"], "ata0s", "blk inventory")
        expect(failures, out1["blk"], "ata1m", "blk inventory")
        expect(failures, out1["blk"], "ata1s", "blk inventory")
        expect(failures, out1["mount ext4 ata0s /mnt/w rw"], "ext4, rw", "mount ext4 rw")
        expect(failures, out1["mount ext4 ata1m /mnt/e2 rw"], "ext4, rw", "mount ext2 rw")
        expect(failures, out1["mount ext4 ata1s /mnt/e4k rw"], "ext4, rw", "mount ext4 1K rw")
        for key, mode in (("basic", "ext4"), ("big", "ext4"), ("persist", "ext4"),
                          ("split", "ext4")):
            expect(failures, out1[f"run /disk/bin/ext4_rw_probe /mnt/w {key}"],
                   f"EXT4RW-RESULT PASS mode={key}", f"ext4 {key}")
        for mp, name in (("/mnt/e2", "ext2"), ("/mnt/e4k", "ext4 1K")):
            for key in ("basic", "big", "persist", "split"):
                expect(failures, out1[f"run /disk/bin/ext4_rw_probe {mp} {key}"],
                       f"EXT4RW-RESULT PASS mode={key}", f"{name} {key}")
        expect(failures, out1["run /disk/bin/ext4_rw_probe /mnt/w split"],
               "EXT4RW-OK split entries=300", "ext4 split count")
        expect(failures, out1["sync"], "0 error(s)", "sync")
        if len(failures) == boot1_failures:
            notes.append("boot 1: ext4 4K, ext2 1K and ext4 1K create/write/"
                         "truncate/rename/unlink/mkdir/rmdir/split/persist passed")
        else:
            notes.append("boot 1: probe/assertion failures above")

        # =================================================================
        # Host oracles after boot 1.
        # =================================================================
        for name, img in (("ext4", ext4), ("ext2", ext2), ("ext4k", ext4k)):
            before = len(failures)
            fsck_out[name] = e2fsck_check(img, failures, name)
            if len(failures) == before:
                notes.append(f"{name}: e2fsck -fn clean")

        want12 = pattern(PERSIST_BLOCKS, BLOCK)
        for name, img in (("ext4", ext4), ("ext2", ext2), ("ext4k", ext4k)):
            st = debugfs_stat(img, "/persist.txt")
            if st.get("size") != 25:
                failures.append(f"{name} /persist.txt size {st.get('size')} != 25")
            if debugfs_dump(img, "/persist.txt") != b"persisted across remount\n":
                failures.append(f"{name} /persist.txt content differs")
            st = debugfs_stat(img, "/big-persist.bin")
            if st.get("size") != PERSIST_BLOCKS * BLOCK:
                failures.append(
                    f"{name} /big-persist.bin size {st.get('size')} != "
                    f"{PERSIST_BLOCKS * BLOCK}")
            if debugfs_dump(img, "/big-persist.bin") != want12:
                failures.append(f"{name} /big-persist.bin content differs")
            st = debugfs_stat(img, "/big.bin")
            if st.get("size") != 20 * BLOCK:
                failures.append(f"{name} /big.bin size {st.get('size')} != 81920")
            out = debugfs_ls(img, "/many")
            names = [l for l in out.splitlines() if "e-with-a-long-name" in l]
            if len(names) != 300:
                failures.append(f"{name} /many has {len(names)} long-name entries, want 300")
            hdr = dumpe2fs_hdr(img)
            gb, gi = group_free_totals(img)
            if int(hdr["Free blocks"]) != gb:
                failures.append(
                    f"{name} free blocks header {hdr['Free blocks']} != group sum {gb}")
            if int(hdr["Free inodes"]) != gi:
                failures.append(
                    f"{name} free inodes header {hdr['Free inodes']} != group sum {gi}")
            checks += 6
        notes.append("boot 1: debugfs content/size/entry-count and dumpe2fs free "
                     "counters verified for all three filesystems")

        # =================================================================
        # Boot 2: remount the ext4 4K image and read the bytes boot 1 wrote;
        # fill the tiny volume to ENOSPC; prove a journaled volume is refused.
        # =================================================================
        cmds2 = [
            ("mount ext4 ata0s /mnt/w rw", 180),
            ("run /disk/bin/ext4_rw_probe /mnt/w verify", 900),
            ("mount ext4 ata1m /mnt/tiny rw", 180),
            ("run /disk/bin/ext4_rw_probe /mnt/tiny fill", 1800),
            ("umount /mnt/tiny", 300),
            ("mount ext4 ata1s /mnt/j rw", 300),
            ("mount ext4 ata1s /mnt/j ro", 300),
            ("sync", 300),
        ]
        drives2 = [(1, ext4), (2, tiny), (3, journal)]
        out2 = {}
        for text, out in session(failures, notes, boot, drives2, cmds2):
            out2[text] = out
            checks += 1
        boot2_failures = len(failures)
        expect(failures, out2["run /disk/bin/ext4_rw_probe /mnt/w verify"],
               "EXT4RW-RESULT PASS mode=verify", "ext4 remount verify")
        expect(failures, out2["run /disk/bin/ext4_rw_probe /mnt/w verify"],
               "EXT4RW-OK persist", "ext4 remount persist marker")
        expect(failures, out2["run /disk/bin/ext4_rw_probe /mnt/tiny fill"],
               "EXT4RW-RESULT PASS mode=fill", "tiny ENOSPC")
        expect(failures, out2["run /disk/bin/ext4_rw_probe /mnt/tiny fill"],
               "EXT4RW-OK enospc-clean", "tiny ENOSPC cleanup")
        expect(failures, out2["umount /mnt/tiny"], "detached", "tiny clean unmount")
        if "ext4, rw" in out2["mount ext4 ata1s /mnt/j rw"]:
            failures.append("journaled ext4 mounted rw:\n"
                            f"{out2['mount ext4 ata1s /mnt/j rw'][-700:]}")
        expect(failures, out2["mount ext4 ata1s /mnt/j rw"], "ReadOnly",
               "journal rw refusal")
        expect(failures, out2["mount ext4 ata1s /mnt/j rw"],
               "read-write mount refused", "journal refusal reason")
        expect(failures, out2["mount ext4 ata1s /mnt/j ro"], "ext4, ro",
               "journal ro mount")
        expect(failures, out2["sync"], "0 error(s)", "sync")
        if len(failures) == boot2_failures:
            notes.append("boot 2: ext4 remount read persisted bytes; tiny ENOSPC "
                         "+ clean unmount; journaled volume refused rw, mounted ro")
        else:
            notes.append("boot 2: probe/assertion failures above")

        before = len(failures)
        fsck_out["ext4-after-remount"] = e2fsck_check(ext4, failures, "ext4-after-remount")
        fsck_out["tiny"] = e2fsck_check(tiny, failures, "tiny")
        if len(failures) == before:
            notes.append("boot 2: e2fsck -fn clean for ext4 and tiny")
        tiny_hdr = dumpe2fs_hdr(tiny)
        if "clean" not in tiny_hdr.get("Filesystem state", ""):
            failures.append(
                f"tiny volume was not marked clean after umount: "
                f"{tiny_hdr.get('Filesystem state')!r}")
        else:
            notes.append("tiny volume state=clean after umount")

        if sha256(journal) != journal_hash:
            failures.append("the journaled fixture changed during the test")
        else:
            notes.append("journaled image byte-identical after refused rw mount")

    except Fail as e:
        failures.append(str(e))
    except Exception as e:  # noqa: BLE001 - report the failure, never crash the gate
        failures.append(f"unexpected {type(e).__name__}: {e}")
    finally:
        try:
            if sha256(boot) != boot_hash:
                failures.append("the boot image changed during the test")
            else:
                notes.append("boot image sha256 unchanged")
        except NameError:
            pass
        shutil.rmtree(work, ignore_errors=True)

    fsck_text = "\n\n".join(
        f"$ e2fsck -fn {name}\n{out.strip()}" for name, out in fsck_out.items())
    log = "\n".join([
        "ext2/ext3/ext4 read-write test",
        f"guest commands: {checks}",
        *[f"  note: {n}" for n in notes],
        *[f"  FAIL: {f}" for f in failures],
        "RESULT: " + ("FAIL" if failures else "PASS"),
        "",
        "== e2fsck -fn ==",
        fsck_text,
    ])
    with open(LOG, "w") as f:
        f.write(log + "\n")
    print(log)
    print(f"  log: {LOG}")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
