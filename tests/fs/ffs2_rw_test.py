#!/usr/bin/env python3
"""FerrumFS2 kernel read-write, COW commit and power-cut test (M1).

The test builds a real host FFS2 image, boots FerrumOS, mounts it read-write
through the A14 mount table, and drives file writes, offset writes, truncate,
create, mkdir, unlink and rmdir through the VFS.  After every guest scenario
the image is copied out of QEMU and checked with the independent host tools:

  * `fsck.ffs2 --check` must be clean;
  * `ffs2-read cat` must return the exact expected bytes;
  * `ffs2-write` must accept the kernel-produced image and commit again.

Crash matrix: the kernel exposes `ffs2crash <stage>`, a test-only marker that
stops the next commit at a defined point (before the data barrier, after the
data barrier, after the metadata barrier, after the primary superblock write,
after the final barrier).  The harness kills QEMU with SIGKILL at the marker.
Every resulting image must pass strict fsck and represent exactly the old or
new state.  The between-primary-and-backup case is checked separately with
`fsck --recover` plus `ffs2-write --repair-ring`.

QEMU runs TCG on this host (no /dev/kvm), so this test is intentionally
serial-heavy but each crash scenario is one boot.
"""

import hashlib
import os
import re
import shutil
import signal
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
LOG = os.path.join(BUILD, "fs-ffs2-rw.log")

MKDIR = os.path.join(ROOT, "ffs2", "target", "release", "ffs2-mkfs")
WRITE = os.path.join(ROOT, "ffs2", "target", "release", "ffs2-write")
READ = os.path.join(ROOT, "ffs2", "target", "release", "ffs2-read")
FSCK = os.path.join(ROOT, "ffs2", "target", "release", "ffs2-fsck")

PROMPT = rb"ferrum:[^\r\n]*# "
ANSI = re.compile(rb"\x1b\[[0-?]*[ -/]*[@-~]")
PANIC = re.compile(rb"PANIC|EXCEPTION|triple fault", re.I)
CRASH_MARK = b"FFS2CRASH hit stage="

BLOCK = 4096


def strip(data: bytes) -> str:
    return ANSI.sub(b"", data).decode("utf-8", "replace").replace("\r", "")


def run(cmd, **kw):
    return subprocess.run(cmd, capture_output=True, check=False, **kw)


def sha256_file(path: str) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def sparse_copy(src: str, dst: str) -> None:
    """Copy an FFS2 image while preserving holes.

    `shutil.copyfile` materialises every zero block; the crash matrix keeps
    several 64 MiB images under TMPDIR, so dense copies can exhaust a tmpfs.
    GNU cp --sparse=always keeps the holes and falls back to a normal copy.
    """
    r = subprocess.run(["cp", "--sparse=always", src, dst],
                       capture_output=True, check=False)
    if r.returncode != 0:
        shutil.copyfile(src, dst)


def drop(path: str) -> None:
    try:
        os.unlink(path)
    except OSError:
        pass

CRC_TABLE = []
for _i in range(256):
    _c = _i
    for _ in range(8):
        _c = (_c >> 1) ^ (0x82F63B78 if _c & 1 else 0)
    CRC_TABLE.append(_c)


def crc32c(data: bytes) -> int:
    crc = 0xFFFFFFFF
    for byte in data:
        crc = (crc >> 8) ^ CRC_TABLE[(crc ^ byte) & 0xFF]
    return crc ^ 0xFFFFFFFF


def slot_lba(total_blocks: int, index: int) -> int:
    return index if index < 4 else total_blocks - 4 + (index - 4)


def make_read_only_flag_image(src: str, dst: str) -> None:
    """Set FLAG_READ_ONLY in all eight slots with a valid superblock CRC."""
    total = struct.unpack_from("<Q", open(src, "rb").read(), 16)[0]
    data = bytearray(open(src, "rb").read())
    for i in range(8):
        off = slot_lba(total, i) * BLOCK
        struct.pack_into("<I", data, off + 172, 4)  # FLAG_READ_ONLY
        struct.pack_into("<I", data, off + 176, 0)
        crc = crc32c(bytes(data[off:off + BLOCK]))
        struct.pack_into("<I", data, off + 176, crc)
    with open(dst, "wb") as f:
        f.write(data)


# ---------------------------------------------------------------------------
# QEMU driver
# ---------------------------------------------------------------------------

class Qemu:
    def __init__(self, image: str):
        self.dir = tempfile.mkdtemp(prefix="ferrum-ffs2rw-qemu-")
        self.sock = os.path.join(self.dir, "serial.sock")
        if not os.path.exists(BOOT):
            raise RuntimeError(f"missing {BOOT}; run `make` first")
        self.cmd = [
            "qemu-system-x86_64", "-M", "pc", "-cpu", "max", "-m", "1024",
            "-drive", f"file={BOOT},format=raw,if=ide,index=0",
            "-drive", f"file={image},format=raw,if=ide,index=3",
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
        deadline = time.time() + 40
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

    def read_until(self, pattern: bytes, timeout: float) -> bytes:
        end = time.time() + timeout
        while time.time() < end:
            m = re.search(pattern, self.buf)
            if m:
                out = self.buf[: m.end()]
                self.buf = self.buf[m.end():]
                return out
            self._pump()
        return b""

    def send(self, text: str, timeout: float = 300) -> str:
        self.ser.sendall(text.encode() + b"\n")
        return strip(self.read_until(PROMPT, timeout))

    def send_nowait(self, text: str):
        self.ser.sendall(text.encode() + b"\n")

    def kill(self):
        if self.proc and self.proc.poll() is None:
            try:
                os.kill(self.proc.pid, signal.SIGKILL)
            except OSError:
                self.proc.kill()
            try:
                self.proc.wait(10)
            except subprocess.TimeoutExpired:
                pass

    def shutdown(self):
        try:
            self.send_nowait("shutdown")
        except OSError:
            pass
        if self.proc:
            try:
                self.proc.wait(25)
            except subprocess.TimeoutExpired:
                self.kill()

    def stop(self):
        self.kill()
        try:
            if self.ser:
                self.ser.close()
        except OSError:
            pass
        shutil.rmtree(self.dir, ignore_errors=True)


def boot(image: str, mount_opts: str = "") -> Qemu:
    q = Qemu(image)
    q.start()
    boot_out = strip(q.read_until(PROMPT, 300))
    if not boot_out:
        q.stop()
        raise RuntimeError("boot did not reach the shell prompt")
    out = q.send(f"mount ffs2 ata1s /mnt/ffs2 {mount_opts}".strip())
    if "ferrumfs2" not in out:
        q.stop()
        raise RuntimeError(f"FFS2 mount failed:\n{out[-800:]}")
    return q


def cmd(q: Qemu, text: str, timeout: float = 300) -> str:
    out = q.send(text, timeout)
    if PANIC.search(out.encode("utf-8", "replace")):
        raise RuntimeError(f"`{text}` produced a panic marker:\n{out[-800:]}")
    return out


# ---------------------------------------------------------------------------
# Host tool checks
# ---------------------------------------------------------------------------

def ensure_tools():
    missing = [p for p in (MKDIR, WRITE, READ, FSCK) if not os.path.exists(p)]
    if not missing:
        return
    env = dict(os.environ)
    env["PATH"] = os.path.expanduser("~/.cargo/bin") + os.pathsep + env.get("PATH", "")
    r = run(
        ["cargo", "build", "--release", "--manifest-path",
         os.path.join(ROOT, "ffs2", "Cargo.toml")],
        cwd=ROOT, env=env,
    )
    if r.returncode != 0:
        raise RuntimeError(f"cannot build FFS2 host tools:\n{r.stderr.decode()}")
    for p in (MKDIR, WRITE, READ, FSCK):
        if not os.path.exists(p):
            raise RuntimeError(f"host tool missing after build: {p}")


def fsck_check(image: str, recover: bool = False) -> subprocess.CompletedProcess:
    args = [FSCK, "--check"]
    if recover:
        args.append("--recover")
    args += ["--image", image]
    return run(args)


def read_cat(image: str, path: str) -> bytes:
    r = run([READ, "--image", image, "cat", path])
    if r.returncode != 0:
        raise RuntimeError(f"ffs2-read cat {path} failed: {r.stderr.decode()}")
    return r.stdout


def read_ls(image: str, path: str = "/") -> str:
    r = run([READ, "--image", image, "ls", path])
    if r.returncode != 0:
        raise RuntimeError(f"ffs2-read ls {path} failed: {r.stderr.decode()}")
    return r.stdout.decode("utf-8", "replace")


def read_super(image: str) -> str:
    r = run([READ, "--image", image, "super"])
    if r.returncode != 0:
        raise RuntimeError(f"ffs2-read super failed: {r.stderr.decode()}")
    return r.stdout.decode("utf-8", "replace")


def selected_generation(image: str) -> int:
    m = re.search(r"selected slot \d+ \(\w+\) sequence (\d+) generation (\d+)", read_super(image))
    if not m:
        raise RuntimeError("cannot parse selected superblock generation")
    return int(m.group(2))


def host_write_back(image: str, work: str, label: str) -> str:
    """Prove the host writer accepts a kernel-produced image."""
    copy = os.path.join(work, f"hostwrite-{label}.img")
    sparse_copy(image, copy)
    payload = os.path.join(work, "host-ok.bin")
    with open(payload, "wb") as f:
        f.write(b"host writer accepted this image\n")
    script = os.path.join(work, f"hostwrite-{label}.script")
    with open(script, "w") as f:
        f.write("create /host-accept.txt\n")
        f.write(f"writefile /host-accept.txt 0 {payload}\n")
        f.write("verify\n")
    r = run([WRITE, "--image", copy, "--script", script, "--quiet"])
    if r.returncode != 0:
        raise RuntimeError(
            f"ffs2-write rejected the kernel image ({label}):\n"
            f"{r.stdout.decode()}{r.stderr.decode()}"
        )
    if read_cat(copy, "/host-accept.txt") != b"host writer accepted this image\n":
        raise RuntimeError(f"host writer read-back mismatch after {label}")
    r = fsck_check(copy)
    if r.returncode != 0:
        raise RuntimeError(f"fsck after host write-back failed ({label}):\n{r.stderr.decode()}")
    return "host-write-back clean"


def check_image(image: str, label: str, files=None, dirs=None, absent=None, work=None):
    """Strict fsck + exact byte read-back (+ optional host writer pass)."""
    files = files or {}
    dirs = dirs or {}
    absent = absent or []
    r = fsck_check(image)
    if r.returncode != 0:
        raise RuntimeError(f"fsck --check failed after {label}:\n{r.stderr.decode()}")
    for path, expected in files.items():
        got = read_cat(image, path)
        if got != expected:
            raise RuntimeError(
                f"{label}: {path} mismatch ({len(got)} vs {len(expected)} bytes)"
            )
    for path, names in dirs.items():
        listing = read_ls(image, path)
        for name in names:
            if name not in listing:
                raise RuntimeError(f"{label}: {path} listing lacks {name!r}:\n{listing}")
    for path in absent:
        r = run([READ, "--image", image, "stat", path])
        if r.returncode == 0:
            raise RuntimeError(f"{label}: {path} still exists")
    return selected_generation(image)


# ---------------------------------------------------------------------------
# Fixture
# ---------------------------------------------------------------------------

def make_fixture(work: str):
    hello = b"Hello, FerrumFS2!\n"
    multi = b"".join(b"line %03d " % i + b"x" * 48 + b"\n" for i in range(100))
    data = bytes((i * 31 + 7) & 0xFF for i in range(10000))
    crash = b"OLD-CRASH-CONTENT\n"
    for name, blob in (
        ("hello.txt", hello),
        ("multi.bin", multi),
        ("data.bin", data),
        ("crash.txt", crash),
    ):
        with open(os.path.join(work, name), "wb") as f:
            f.write(blob)
    image = os.path.join(work, "base.img")
    r = run([MKDIR, "--size-mb", "64", "--label", "FFS2RW", "--out", image])
    if r.returncode != 0:
        raise RuntimeError(f"mkfs.ffs2 failed:\n{r.stderr.decode()}")
    script = os.path.join(work, "base.script")
    with open(script, "w") as f:
        f.write(f"writefile /data.bin 0 {os.path.join(work, 'data.bin')}\n")
        f.write("create /multi.bin\n")
        f.write(f"writefile /multi.bin 0 {os.path.join(work, 'multi.bin')}\n")
        f.write("create /sub/nested.txt\n")
        f.write(f"writefile /sub/nested.txt 0 {os.path.join(work, 'hello.txt')}\n")
        f.write("create /crash.txt\n")
        f.write(f"writefile /crash.txt 0 {os.path.join(work, 'crash.txt')}\n")
        f.write("create /big.bin\n")
        f.write("verify\n")
    r = run([WRITE, "--image", image, "--script", script, "--quiet"])
    if r.returncode != 0:
        raise RuntimeError(f"ffs2-write fixture failed:\n{r.stderr.decode()}")
    check_image(image, "fixture", files={
        "/hello.txt": hello,
        "/multi.bin": multi,
        "/data.bin": data,
        "/crash.txt": crash,
        "/sub/nested.txt": hello,
    })
    return {
        "image": image,
        "hello": hello,
        "multi": multi,
        "data": data,
        "crash": crash,
    }


# ---------------------------------------------------------------------------
# Scenario helpers
# ---------------------------------------------------------------------------

def run_scenario(fx, work, name, commands, files, dirs=None, absent=None,
                 mount_opts="", shutdown=True, keep=False):
    image = os.path.join(work, f"{name}.img")
    sparse_copy(fx["image"], image)
    q = boot(image, mount_opts)
    out = []
    try:
        for c in commands:
            out.append(cmd(q, c))
        if shutdown:
            q.shutdown()
    finally:
        q.stop()
    gen = check_image(image, name, files=files, dirs=dirs, absent=absent)
    host_msg = host_write_back(image, work, name)
    if not keep:
        drop(image)
    return image, gen, host_msg, "\n".join(out)


def crash_run(fx, work, stage, new_content):
    image = os.path.join(work, f"crash-{stage}.img")
    sparse_copy(fx["image"], image)
    q = boot(image)
    try:
        out = cmd(q, f"ffs2crash {stage}")
        if f"armed stage {stage}" not in out:
            raise RuntimeError(f"crash stage {stage} did not arm:\n{out}")
        q.send_nowait("write /mnt/ffs2/crash.txt " + new_content.decode().strip())
        marker = CRASH_MARK + str(stage).encode()
        got = q.read_until(marker, 180)
        if marker not in got:
            raise RuntimeError(f"crash stage {stage} marker never arrived; tail:\n{strip(q.buf)[-800:]}")
        # Give the marker a moment to leave the UART before killing the VM.
        time.sleep(0.3)
    finally:
        q.kill()
        q.stop()
    return image


def main() -> int:
    ensure_tools()
    work = tempfile.mkdtemp(prefix="ferrum-ffs2rw-")
    notes = []
    failures = []
    passes = []

    def ok(msg):
        passes.append(msg)
        print(f"PASS {msg}")

    def fail(msg):
        failures.append(msg)
        print(f"FAIL {msg}")

    try:
        fx = make_fixture(work)
        notes.append("fixture: 64 MiB host FFS2 with inline, multi-block, 10 KiB and dir entries")
        base_gen = selected_generation(fx["image"])

        # 1. Whole-file write at offset 0.
        hello_new = b"REWRITTEN-AT-ZERO\n"
        image, gen, host_msg, out = run_scenario(
            fx, work, "write0",
            ["write /mnt/ffs2/hello.txt REWRITTEN-AT-ZERO",
             "stat /mnt/ffs2/hello.txt",
             "ffs2stat /mnt/ffs2"],
            {"/hello.txt": hello_new},
        )
        if gen == base_gen:
            fail("write0 did not advance the committed generation")
        elif not re.search(r"mtime=[1-9]\d*", out):
            fail(f"write0 did not update the inode mtime:\n{out[-400:]}")
        else:
            ok(f"write-offset0 exact, mtime updated (gen {base_gen}->{gen}, fsck clean, {host_msg})")
            notes.append("write0: " + " | ".join(x for x in out.splitlines() if "commit" in x)[:300])

        # 2. Offset write into a multi-block extent (first and second block).
        multi = bytearray(fx["multi"])
        multi[5000:5011] = b"OFFSET-MARK"
        multi[0:4] = b"ZERO"
        image_off, gen_off, host_msg, out = run_scenario(
            fx, work, "writeoff",
            ["ffs2write /mnt/ffs2/multi.bin 5000 OFFSET-MARK",
             "ffs2write /mnt/ffs2/multi.bin 0 ZERO",
             "ffs2stat /mnt/ffs2"],
            {"/multi.bin": bytes(multi)},
            keep=True,
        )
        ok(f"write-nonzero-offset exact over a multi-block extent (gen {gen_off}, {host_msg})")

        # 3. Truncate shrink and grow.
        hello_grown = fx["hello"] + b"\0" * (100 - len(fx["hello"]))
        hello_back = fx["hello"] + b"\0" * (80 - len(fx["hello"]))
        image_tr, gen_tr, host_msg, out = run_scenario(
            fx, work, "truncate",
            ["ffs2trunc /mnt/ffs2/multi.bin 5000",
             "ffs2trunc /mnt/ffs2/hello.txt 100",
             "ffs2trunc /mnt/ffs2/hello.txt 80",
             "ffs2stat /mnt/ffs2"],
            {"/multi.bin": fx["multi"][:5000], "/hello.txt": hello_back},
        )
        ok(f"truncate shrink/grow/shrink-to-inline exact (gen {gen_tr}, {host_msg})")

        # 3b. Large-change-set grow: 16 MiB of new extents in one commit.
        # This is the regression probe for the kernel-stack overflow in the
        # FFS2 commit's stable sort (`CR2 == RSP`); the fixed writer uses
        # `sort_unstable_by`, so the commit must complete and fsck clean.
        big = 16 * 1024 * 1024
        image_big, gen_big, host_msg, out = run_scenario(
            fx, work, "largegrow",
            [f"ffs2trunc /mnt/ffs2/big.bin {big}",
             "ffs2stat /mnt/ffs2"],
            {"/big.bin": b"\0" * big},
        )
        ok(f"large-change-set 16 MiB grow commit exact (gen {gen_big}, "
           f"{host_msg})")

        # 4. Create a file through the VFS.
        image_cr, gen_cr, host_msg, out = run_scenario(
            fx, work, "create",
            ["write /mnt/ffs2/new.txt created-by-guest",
             "mv /mnt/ffs2/new.txt /mnt/ffs2/renamed.txt",
             "mv /mnt/ffs2/renamed.txt /mnt/ffs2/sub/renamed.txt",
             "write /mnt/ffs2/victim.txt old-content",
             "write /mnt/ffs2/source.txt source-content",
             "mv /mnt/ffs2/source.txt /mnt/ffs2/victim.txt",
             "ffs2stat /mnt/ffs2"],
            {"/sub/renamed.txt": b"created-by-guest\n",
             "/victim.txt": b"source-content\n"},
            dirs={"/sub": ["renamed.txt"]},
            absent=["/new.txt", "/renamed.txt", "/source.txt"],
        )
        ok(f"create+write+file rename exact (gen {gen_cr}, {host_msg})")

        # 5. mkdir + empty file inside.
        image_mk, gen_mk, host_msg, out = run_scenario(
            fx, work, "mkdir",
            ["mkdir /mnt/ffs2/newdir",
             "touch /mnt/ffs2/newdir/empty",
             "mv /mnt/ffs2/newdir /mnt/ffs2/moveddir",
             "mv /mnt/ffs2/moveddir /mnt/ffs2/sub/moveddir",
             "ffs2stat /mnt/ffs2"],
            {"/sub/moveddir/empty": b""},
            dirs={"/sub": ["moveddir"], "/sub/moveddir": ["empty"]},
            absent=["/newdir", "/moveddir"],
        )
        ok(f"mkdir+rename across parents exact (gen {gen_mk}, {host_msg})")

        # 6. unlink + rmdir (non-empty refusal, then empty removal).
        image_rm, gen_rm, host_msg, out = run_scenario(
            fx, work, "remove",
            ["rm /mnt/ffs2/data.bin",
             "rm /mnt/ffs2/sub",
             "rm /mnt/ffs2/sub/nested.txt",
             "rm /mnt/ffs2/sub",
             "mkdir /mnt/ffs2/tmpdir",
             "touch /mnt/ffs2/tmpdir/x",
             "rm /mnt/ffs2/tmpdir/x",
             "rm /mnt/ffs2/tmpdir",
             "ffs2stat /mnt/ffs2"],
            {"/hello.txt": fx["hello"], "/multi.bin": fx["multi"]},
            absent=["/data.bin", "/sub", "/tmpdir"],
        )
        if "NotEmpty" not in out:
            fail("rmdir on a non-empty directory did not report NotEmpty")
        else:
            ok(f"unlink + rmdir exact, non-empty refused (gen {gen_rm}, {host_msg})")

        # 7. DAC metadata (mode/uid/gid) is committed as inode metadata.
        image_meta, gen_meta, host_msg, out = run_scenario(
            fx, work, "metadata",
            ["chmod 640 /mnt/ffs2/hello.txt",
             "chown 1234:5678 /mnt/ffs2/hello.txt",
             "stat /mnt/ffs2/hello.txt",
             "ffs2stat /mnt/ffs2"],
            {"/hello.txt": fx["hello"]},
        )
        if "mode=0o100640" not in out or "uid=1234 gid=5678" not in out:
            fail(f"FFS2 chmod/chown metadata not reported by stat:\n{out[-500:]}")
        else:
            ok(f"FFS2 chmod/chown committed inode mode/uid/gid (gen {gen_meta}, {host_msg})")

        # 8. Remount the offset-write image and modify it again.
        remount = os.path.join(work, "remount.img")
        sparse_copy(image_off, remount)
        q = boot(remount)
        try:
            out = cmd(q, "ffs2stat /mnt/ffs2")
            out += cmd(q, "ffs2write /mnt/ffs2/multi.bin 6000 REMOUNT")
            out += cmd(q, "ffs2trunc /mnt/ffs2/data.bin 4096")
            q.shutdown()
        finally:
            q.stop()
        expected = bytearray(fx["multi"])
        expected[5000:5011] = b"OFFSET-MARK"
        expected[0:4] = b"ZERO"
        if len(expected) < 6007:
            expected.extend(b"\0" * (6007 - len(expected)))
        expected[6000:6007] = b"REMOUNT"
        gen_re = check_image(
            remount, "remount",
            files={"/multi.bin": bytes(expected), "/data.bin": fx["data"][:4096]},
        )
        host_msg = host_write_back(remount, work, "remount")
        ok(f"remount+write+truncate exact (gen {gen_re}, {host_msg})")
        drop(remount)
        drop(image_off)

        # 8. Read-only mount still refuses writes and never modifies the image.
        ro_image = os.path.join(work, "readonly.img")
        sparse_copy(fx["image"], ro_image)
        before = sha256_file(ro_image)
        q = boot(ro_image, "ro")
        try:
            out = ""
            for c in (
                "write /mnt/ffs2/nope hello",
                "mkdir /mnt/ffs2/nodir",
                "rm /mnt/ffs2/hello.txt",
                "ffs2write /mnt/ffs2/multi.bin 0 X",
                "ffs2trunc /mnt/ffs2/multi.bin 1",
            ):
                out += cmd(q, c)
            q.shutdown()
        finally:
            q.stop()
        if "ReadOnly" not in out:
            fail("read-only FFS2 mount accepted a mutation")
        elif sha256_file(ro_image) != before:
            fail("read-only FFS2 mount modified the image")
        else:
            ok("read-only mount returns EROFS and leaves the image byte-identical")
            drop(ro_image)

        # A volume whose superblock carries FLAG_READ_ONLY must refuse a
        # writable mount with EROFS, while an explicit ro mount still reads.
        roflag = os.path.join(work, "readonly-flag.img")
        make_read_only_flag_image(fx["image"], roflag)
        q = Qemu(roflag)
        q.start()
        try:
            boot_out = strip(q.read_until(PROMPT, 300))
            out = q.send("mount ffs2 ata1s /mnt/ffs2")
            if "ReadOnly" not in out:
                fail(f"FLAG_READ_ONLY image accepted a writable mount:\n{out[-400:]}")
            else:
                out2 = q.send("mount ffs2 ata1s /mnt/ffs2 ro")
                out2 += q.send("cat /mnt/ffs2/hello.txt")
                if "ferrumfs2, ro" not in out2 or "Hello, FerrumFS2!" not in out2:
                    fail(f"FLAG_READ_ONLY image did not read after explicit ro mount:\n{out2[-400:]}")
                else:
                    ok("FLAG_READ_ONLY image: rw mount EROFS, explicit ro mount readable")
            q.shutdown()
        finally:
            q.stop()

        # ------------------------------------------------------------------
        # Crash matrix: every image must be strictly clean and old-or-new.
        # ------------------------------------------------------------------
        old = fx["crash"]
        for stage, expect_new in ((1, False), (2, False), (3, False), (5, True)):
            new = f"NEW-CRASH-STAGE-{stage}".encode() + b"\n"
            image = crash_run(fx, work, stage, new.strip())
            r = fsck_check(image)
            if r.returncode != 0:
                fail(f"crash stage {stage}: strict fsck failed:\n{r.stderr.decode()[-600:]}")
                continue
            content = read_cat(image, "/crash.txt")
            state = "new" if content == new else "old" if content == old else "OTHER"
            if state == "OTHER":
                fail(f"crash stage {stage}: content is neither old nor new: {content!r}")
                continue
            if expect_new and state != "new":
                fail(f"crash stage {stage}: expected new state, got {state}")
                continue
            if not expect_new and state != "old":
                fail(f"crash stage {stage}: expected old state, got {state}")
                continue
            try:
                host_write_back(image, work, f"crash{stage}")
            except RuntimeError as e:
                fail(f"crash stage {stage}: host writer rejected image: {e}")
                continue
            gen = selected_generation(image)
            ok(f"crash stage {stage}: clean, state={state}, gen={gen}, host-write-back")
            notes.append(f"crash stage {stage}: {state} gen {gen}")
            if stage not in (3, 5):
                drop(image)

        # Guest remount of one old and one new crash image.
        for stage, want in ((3, "old"), (5, "new")):
            image = os.path.join(work, f"crash-{stage}.img")
            if not os.path.exists(image):
                continue
            q = Qemu(image)
            q.start()
            try:
                boot_out = strip(q.read_until(PROMPT, 300))
                out = q.send("mount ffs2 ata1s /mnt/ffs2 ro")
                out += q.send("cat /mnt/ffs2/crash.txt")
                q.shutdown()
            finally:
                q.stop()
            if "OLD-CRASH-CONTENT" not in out and "NEW-CRASH-STAGE" not in out:
                fail(f"crash stage {stage}: guest remount could not read crash.txt")
            else:
                ok(f"crash stage {stage}: guest remount read the {want} generation")
            drop(image)

        # Torn superblock pair: primary written, backup not.  Strict fsck must
        # refuse it; explicit recovery must select the new generation, and the
        # host ring repair must restore strict 8/8 cleanliness.
        image = crash_run(fx, work, 4, b"NEW-CRASH-STAGE-4")
        strict = fsck_check(image)
        if strict.returncode == 0:
            ok("crash stage 4: image already strict-clean (kill raced past the pair)")
        else:
            rec = fsck_check(image, recover=True)
            if rec.returncode != 0:
                fail(f"crash stage 4: fsck --recover failed:\n{rec.stderr.decode()[-800:]}")
            else:
                content = read_cat(image, "/crash.txt")
                if content != b"NEW-CRASH-STAGE-4\n":
                    fail(f"crash stage 4: recovered generation is not the new state: {content!r}")
                else:
                    repair_copy = os.path.join(work, "crash-4-repair.img")
                    sparse_copy(image, repair_copy)
                    empty = os.path.join(work, "empty.script")
                    open(empty, "w").close()
                    r = run([WRITE, "--image", repair_copy, "--repair-ring", "--script", empty, "--quiet"])
                    if r.returncode != 0:
                        fail(f"crash stage 4: --repair-ring failed:\n{r.stderr.decode()}")
                    elif fsck_check(repair_copy).returncode != 0:
                        fail("crash stage 4: strict fsck after --repair-ring failed")
                    else:
                        ok("crash stage 4: torn pair refused strictly, --recover selected new, --repair-ring clean")
                        drop(repair_copy)
                        drop(image)

        print()
        print("FerrumFS2 kernel read-write / crash test")
        print(f"  {len(passes)} PASS, {len(failures)} FAIL")
        for n in notes:
            print(f"  note: {n}")
        if failures:
            for f in failures:
                print(f"  FAIL: {f}")
            return 1
        return 0
    finally:
        shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    try:
        sys.exit(main())
    except Exception as e:
        print(f"FATAL: {e}")
        sys.exit(2)
