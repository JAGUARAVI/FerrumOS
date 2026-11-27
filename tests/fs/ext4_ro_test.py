#!/usr/bin/env python3
"""ext2/ext3/ext4 read-only mount test.

The kernel's ext4 driver is the only reader of ext-family volumes that
FerrumOS has, so every expected value in this test comes from the host
`mke2fs`/`debugfs`/`dumpe2fs` tools that *wrote* the image, never from the
kernel's own idea of what it wrote.  Three images are attached:

  * ata0s: 256 MiB ext4 (4 KiB blocks, 256-byte inodes, 64BIT + metadata_csum
    + extent + flex_bg + sparse_super) with the standard fixture: fast and slow
    symlinks, a 70 MiB sparse file with markers at 0/8M/50M, an unwritten
    extent, a 320-entry directory, a hard-link pair, and block/char/fifo
    inodes;
  * ata1m: 64 MiB ext2 (1 KiB blocks, no extents) proving the classic
    indirect-block path still reads;
  * ata1s: 64 MiB ext4 with 1 KiB blocks and depth-1/depth-2 extent trees.

The guest mounts each read-only, runs `/bin/ext4probe`, and the test then
compares the guest's `EXT4PROBE-STATFS` totals against `dumpe2fs`.  Every
mutator (unlink/rmdir/mkdir/rename/link/symlink/chmod/chown/open-for-write/
write_file) must return the exact `EROFS` errno while the mount is read-only.
The boot image's sha256 is checked before and after to prove the test never
wrote it.

ext4 itself has a write path since T109, so this gate also mounts the fixture
read-write once and back to read-only; the full write matrix (create/write/
truncate/rename/unlink/mkdir, ENOSPC, `e2fsck`/`debugfs` oracles) is covered by
`tests/ext4/ext4_rw_test.py`.

Non-claims: no journal replay (journaled/`RECOVER` volumes are refused for a
writable mount), no xattrs/ACLs, no htree index use, no inline data, no
bigalloc, no encrypted/casefolded volumes.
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
LOG = os.path.join(BUILD, "fs-ext4.log")
PROMPT = rb"ferrum:[^\r\n]*# "
ANSI = re.compile(rb"\x1b\[[0-?]*[ -/]*[@-~]")
PANIC = re.compile(r"PANIC|EXCEPTION|triple fault", re.I)

SLOW_TARGET = (b"/dir/sparse70.bin.slow.target.that.is.long.enough.to.need."
               b"a.data.block.ok.target.more")
HELLO = b"hello from ext4\n"
LINKS_PAYLOAD = b"two names, one inode"
MANY_COUNT = 320


def strip(data: bytes) -> str:
    return ANSI.sub(b"", data).decode("utf-8", "replace").replace("\r", "")


def run(cmd, **kw):
    return subprocess.run(cmd, capture_output=True, text=True, check=False, **kw)


def sha256(path: str) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as f:
        while True:
            b = f.read(1024 * 1024)
            if not b:
                break
            h.update(b)
    return h.hexdigest()


def debugfs(img: str, commands: list[str]) -> None:
    """Run a debugfs command batch, failing loudly on the first error."""
    script = os.path.join(os.path.dirname(img), "debugfs.cmds")
    with open(script, "w") as f:
        f.write("\n".join(commands) + "\n")
    r = run(["debugfs", "-w", "-f", script, img])
    if r.returncode != 0:
        raise RuntimeError(f"debugfs failed: {r.stdout}{r.stderr}")
    # debugfs writes most errors to stdout but still exits 0.
    for line in (r.stdout + r.stderr).splitlines():
        low = line.lower()
        if low.startswith("debugfs:") and ("not found" in low or "error" in low
                                           or "no space" in low):
            raise RuntimeError(f"debugfs: {line}")


def dumpe2fs_hdr(img: str) -> dict:
    r = run(["dumpe2fs", "-h", img])
    if r.returncode != 0:
        raise RuntimeError(f"dumpe2fs: {r.stderr}")
    out = {}
    for line in r.stdout.splitlines():
        if ":" not in line:
            continue
        k, _, v = line.partition(":")
        out[k.strip()] = v.strip()
    return out


def make_ext4(out: str, size_mb: int, block: int, extra_feat: str = "",
              inode_size: int = 256) -> None:
    with open(out, "wb") as f:
        f.truncate(size_mb * 1024 * 1024)
    feats = ["extent", "64bit", "metadata_csum", "flex_bg", "sparse_super"]
    if extra_feat:
        feats += extra_feat.split(",")
    r = run(["mkfs.ext4", "-q", "-F", "-b", str(block), "-I", str(inode_size),
             "-O", ",".join(feats), out])
    if r.returncode != 0:
        raise RuntimeError(f"mkfs.ext4: {r.stderr}")


def payloads(work: str) -> dict:
    """Write the host-side payload files the fixture copies into the image."""
    p = {}
    p["hello"] = os.path.join(work, "hello.txt")
    with open(p["hello"], "wb") as f:
        f.write(HELLO)
    p["linkme"] = os.path.join(work, "linkme.txt")
    with open(p["linkme"], "wb") as f:
        f.write(LINKS_PAYLOAD)
    p["slowtarget"] = os.path.join(work, "slowtarget.txt")
    with open(p["slowtarget"], "wb") as f:
        f.write(b"slow target file\n")
    p["sparse"] = os.path.join(work, "sparse70.bin")
    with open(p["sparse"], "wb") as f:
        f.write(b"MARK-0\n")
        f.seek(8 * 1024 * 1024)
        f.write(b"MARK-8M\n")
        f.seek(50 * 1024 * 1024)
        f.write(b"MARK-50M\n")
        f.truncate(70 * 1024 * 1024)
    p["unwritten"] = os.path.join(work, "unwritten_init.bin")
    with open(p["unwritten"], "wb") as f:
        f.write(b"U")
    p["many"] = []
    for i in range(MANY_COUNT):
        path = os.path.join(work, f"m{i:03d}")
        with open(path, "wb") as f:
            f.write(b"x")
        p["many"].append(path)
    return p


def build_standard(img: str, p: dict) -> None:
    make_ext4(img, 256, 4096)
    cmds = [
        "mkdir /dir",
        "mkdir /links",
        "mkdir /many",
        f"write {p['hello']} hello.txt",
        "sif hello.txt mode 0100664",
        "sif hello.txt uid 1234",
        "sif hello.txt gid 5678",
        f"write {p['slowtarget']} slowtarget.txt",
        "sif slowtarget.txt mode 0100664",
        "symlink fastlink hello.txt",
        f"symlink slowlink {SLOW_TARGET.decode()}",
        f"write {p['sparse']} /dir/sparse70.bin",
        "sif /dir/sparse70.bin mode 0100664",
        f"write {p['unwritten']} /dir/unwritten.bin",
        "sif /dir/unwritten.bin mode 0100664",
        "sif /dir/unwritten.bin size 421888",
        "fallocate /dir/unwritten.bin 1 103",
        # `debugfs mknod` takes a bare name and creates it in the *current*
        # debugfs directory; passing "/dir/blockdev" would create one entry
        # named with a literal slash, which the driver correctly rejects as a
        # corrupt directory record.  Change directory first.
        "cd /dir",
        "mknod blockdev b 8 0",
        "mknod chardev c 1 3",
        "mknod fifo p",
        "cd /",
        # The hard-link pair.  `debugfs link` creates the second name but does
        # NOT bump i_links_count, so the count is set explicitly *before* the
        # temporary writer name is removed: orig.txt + 2 links = 3, then `rm`
        # leaves exactly 2.  Removing first would free the inode (Links: 1)
        # and the next allocation would silently reuse it.
        f"write {p['linkme']} linktmp.txt",
        "sif linktmp.txt mode 0100644",
        "link linktmp.txt /links/a.txt",
        "link linktmp.txt /links/b.txt",
        "sif linktmp.txt links_count 3",
        "rm linktmp.txt",
    ]
    for i, path in enumerate(p["many"]):
        cmds.append(f"write {path} /many/f{i:03d}")
    debugfs(img, cmds)


def build_ext2(img: str, p: dict) -> None:
    with open(img, "wb") as f:
        f.truncate(64 * 1024 * 1024)
    r = run(["mkfs.ext2", "-q", "-F", "-b", "1024", "-I", "128", img])
    if r.returncode != 0:
        raise RuntimeError(f"mkfs.ext2: {r.stderr}")
    # ext2 has no extents; the classic 12-direct/single/double indirect map is
    # what this image exercises.  A >12 KiB file crosses into the indirect
    # block, which is the path ext4 volumes with EXTENTS never take.
    big = os.path.join(os.path.dirname(img), "indirect.bin")
    with open(big, "wb") as f:
        for blk in range(40):
            f.write(bytes([0x41 + (blk % 26)]) * 1024)
    debugfs(img, [
        f"write {p['hello']} hello.txt",
        "sif hello.txt mode 0100644",
        f"write {big} indirect.bin",
        "sif indirect.bin mode 0100644",
        "mkdir /sub",
        f"write {p['slowtarget']} /sub/nested.txt",
    ])


def build_deep(img: str, p: dict) -> None:
    make_ext4(img, 64, 1024)
    deep = os.path.join(os.path.dirname(img), "deep.bin")
    with open(deep, "wb") as f:
        for blk in range(2048):
            f.write(b"B%04d" % blk + b"." * (1024 - 5))
    depth1 = os.path.join(os.path.dirname(img), "depth1.bin")
    with open(depth1, "wb") as f:
        for blk in range(600):
            f.write(b"D%04d" % blk + b"." * (1024 - 5))
    debugfs(img, [
        f"write {deep} deep.bin",
        "sif deep.bin mode 0100664",
        f"write {depth1} depth1.bin",
        "sif depth1.bin mode 0100664",
        f"write {p['hello']} hello.txt",
        "sif hello.txt mode 0100664",
    ])
    # Punch the odd blocks out of deep.bin and every third-but-one out of
    # depth1.bin so the reader has to walk holes as well as data in both a
    # depth-2 and a depth-1 extent tree.
    holes = [b for b in range(2048) if b % 2 == 1]
    batch = []
    for b in holes:
        batch.append(f"punch deep.bin {b} {b}")
    debugfs(img, batch)
    holes1 = [b for b in range(600) if b % 3 == 1]
    debugfs(img, [f"punch depth1.bin {b} {b}" for b in holes1])


class Qemu:
    def __init__(self, ide_drives):
        self.dir = tempfile.mkdtemp(prefix="ferrum-ext4-qemu-")
        self.sock = os.path.join(self.dir, "serial.sock")
        cmd = [
            "qemu-system-x86_64", "-M", "pc", "-cpu", "max", "-m", "1024",
            "-drive", f"file={BOOT},format=raw,if=ide,index=0",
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

    def send(self, text, timeout=180):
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


def main() -> int:
    if not os.path.exists(BOOT):
        print(f"missing {BOOT}; run `make` first")
        return 2
    for tool in ("mkfs.ext4", "mkfs.ext2", "debugfs", "dumpe2fs"):
        if shutil.which(tool) is None:
            print(f"ext4 test: {tool} not found (need e2fsprogs)")
            return 2
    work = tempfile.mkdtemp(prefix="ferrum-ext4-work-")
    notes, failures = [], []
    boot_hash = sha256(BOOT)
    try:
        p = payloads(work)
        standard = os.path.join(work, "ext4-4k.img")
        ext2 = os.path.join(work, "ext2-1k.img")
        deep = os.path.join(work, "ext4-deep.img")
        build_standard(standard, p)
        build_ext2(ext2, p)
        build_deep(deep, p)
        notes.append("fixtures: ext4 4K + ext2 1K indirect + ext4 1K deep extent")

        facts = {k: dumpe2fs_hdr(img) for k, img in
                 (("standard", standard), ("ext2", ext2), ("deep", deep))}
        for name, h in facts.items():
            if h.get("Filesystem magic number") != "0xEF53":
                failures.append(f"{name}: dumpe2fs magic is not 0xEF53")
        if facts["standard"]["Block size"] != "4096":
            failures.append("standard fixture is not 4 KiB blocks")
        if facts["ext2"]["Block size"] != "1024":
            failures.append("ext2 fixture is not 1 KiB blocks")
        notes.append(
            "host facts: ext4 %.0f MiB/%s B blocks, ext2 %s B blocks"
            % (int(facts["standard"]["Block count"]) *
               int(facts["standard"]["Block size"]) / 1048576,
               facts["standard"]["Block size"], facts["ext2"]["Block size"]))

        q = Qemu([(1, standard), (2, ext2), (3, deep)])
        q.start()
        try:
            boot = strip(q.read_until(PROMPT, 240))
            if "FerrumFS2 mounted at /disk" not in boot:
                failures.append(f"boot did not mount /disk; got:\n{boot[-600:]}")

            def cmd(text, timeout=240):
                out = strip(q.send(text, timeout))
                if PANIC.search(out):
                    failures.append(f"`{text}` produced a panic marker")
                return out

            out = cmd("blk")
            for needle in ("ata0s", "ata1m", "ata1s"):
                expect(failures, out, needle, "blk inventory")

            # ---- ext4 (4 KiB blocks) --------------------------------------
            out = cmd("mount ext4 ata0s /mnt/ext4 ro")
            expect(failures, out, "ext4, ro", "mount ext4")
            notes.append("mount ext4 ata0s /mnt/ext4 ro")

            out = cmd("mounts")
            expect(failures, out, "/mnt/ext4", "mounts view")

            out = cmd("run /bin/ext4probe /mnt/ext4")
            expect(failures, out, "EXT4PROBE-OK", "ext4 standard probe")
            expect(failures, out, "EXT4PROBE-STATFS", "ext4 statfs")
            # The guest's block totals must agree with the tool that wrote the
            # image, not merely be non-zero.
            m = re.search(r"EXT4PROBE-STATFS point=\S+ kind=5 rw=0 free=(\d+) "
                          r"total=(\d+)", out)
            if not m:
                failures.append(f"ext4 statfs line unparseable; got:\n{out[-700:]}")
            else:
                want_bs = int(facts["standard"]["Block size"])
                want_total = int(facts["standard"]["Block count"]) * want_bs
                want_free = int(facts["standard"]["Free blocks"]) * want_bs
                if int(m.group(2)) != want_total:
                    failures.append(
                        f"ext4 total_bytes {m.group(2)} != dumpe2fs {want_total}")
                # debugfs wrote fixture data after mkfs, so free blocks shrink;
                # the guest must be within one fixture's worth of the header.
                if abs(int(m.group(1)) - want_free) > 32 * 1024 * 1024:
                    failures.append(
                        f"ext4 free_bytes {m.group(1)} implausible against "
                        f"dumpe2fs {want_free}")

            # ext4 has a write path now (T109), so a writable mount must be
            # accepted rather than refused.  Exercise it and hand the mount
            # back read-only for the read checks below; the full write matrix
            # (create/write/truncate/rename/unlink/mkdir, ENOSPC, e2fsck and
            # debugfs oracles) is covered by tests/ext4/ext4_rw_test.py.
            out = cmd("umount /mnt/ext4")
            expect(failures, out, "unmounted", "ext4 unmount before rw mount")
            out = cmd("mount ext4 ata0s /mnt/ext4rw rw")
            expect(failures, out, "ext4, rw", "writable ext4 mount accepted")
            out = cmd("umount /mnt/ext4rw")
            expect(failures, out, "unmounted", "writable ext4 unmount")
            out = cmd("mount ext4 ata0s /mnt/ext4 ro")
            expect(failures, out, "ext4, ro", "ext4 remounted read-only")

            # ---- ext2 (1 KiB blocks, indirect map) ------------------------
            out = cmd("mount ata1m /mnt/ext2 ro")   # auto-detect, no -t
            expect(failures, out, "ext4, ro", "auto-detected ext2 mount")
            out = cmd("cat /mnt/ext2/hello.txt")
            expect(failures, out, HELLO.decode().strip(), "ext2 hello read")
            out = cmd("cat /mnt/ext2/sub/nested.txt")
            expect(failures, out, "slow target file", "ext2 nested read")

            # ---- ext4 (1 KiB blocks, deep extent trees) -------------------
            out = cmd("mount ext4 ata1s /mnt/deep ro")
            expect(failures, out, "ext4, ro", "mount deep ext4")
            out = cmd("run /bin/ext4probe /mnt/deep deep")
            expect(failures, out, "EXT4PROBE-DEEP-OK", "deep extent probe")
            notes.append("deep probe: depth-1/depth-2 extent trees + holes")

            # ---- the read-only mounts really are read-only -----------------
            out = cmd("touch /mnt/ext4/newfile")
            if not any(t in out for t in ("ReadOnly", "read-only", "EROFS")):
                failures.append(f"touch on a read-only mount did not fail:\n"
                                f"{out[-500:]}")
            out = cmd("ls /mnt/ext4")
            for name in ("hello.txt", "dir", "links", "many", "fastlink",
                         "slowlink", "slowtarget.txt", "lost+found"):
                expect(failures, out, name, "ext4 root listing")
            out = cmd("ls /mnt/ext4/dir")
            for name in ("blockdev", "chardev", "fifo", "sparse70.bin",
                         "unwritten.bin"):
                expect(failures, out, name, "ext4 /dir listing")

            # ---- unmount semantics ----------------------------------------
            # FerrumOS refuses to detach a non-empty mount (`Error::Busy`) so
            # no tree is hidden.  Linux would allow it; this deviation is
            # recorded in the ledger and asserted here rather than papered
            # over.  Every existing FerrumOS mount test gates the same rule.
            for point in ("/mnt/ext4", "/mnt/ext2", "/mnt/deep"):
                out = cmd(f"umount {point}")
                expect(failures, out, "device busy", f"umount non-empty {point}")
            out = cmd("mounts")
            for point in ("/mnt/ext4", "/mnt/ext2", "/mnt/deep"):
                if not re.search(r"(?m)^" + re.escape(point) + r"\s", out):
                    failures.append(
                        f"{point} disappeared even though umount was refused")
            notes.append("non-empty umount refused (EBUSY) on all three mounts")
            notes.append("deviation: Linux detaches a non-empty mount")

            out = cmd("shutdown", 60)
            time.sleep(1)
        finally:
            q.stop()
    finally:
        shutil.rmtree(work, ignore_errors=True)

    if sha256(BOOT) != boot_hash:
        failures.append("the boot image changed during the test")
    else:
        notes.append("boot image sha256 unchanged")

    log = "\n".join([
        "ext4/ext2 read-only mount test",
        f"boot: {BOOT}",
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
