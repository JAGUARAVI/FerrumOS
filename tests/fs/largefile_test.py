#!/usr/bin/env python3
"""FerrumFS2 >256 MiB file test: streaming writes, snapshot COW, reclamation.

The test builds a 1 GiB sparse BIOS disk around a 768 MiB FerrumFS2 partition
(the default image stays 512 MiB / 384 MiB FFS2).  A static glibc probe is
injected with the host FFS2 writer, then the guest:

  1. boots with FerrumFS2 as /disk and records the free-block count;
  2. streams a 300 MiB deterministic file through Linux-ABI write(2) in
     8 MiB chunks, fsyncs it, closes, reopens and verifies every byte;
  3. creates a snapshot, overwrites the first 4 KiB (COW), and records the
     new free count and generation;
  4. reboots, confirms the file still reports 300 MiB, deletes the snapshot
     and the file, and checks that free blocks return to the pre-write level.

After each QEMU run the partition is extracted and checked independently:
  * fsck.ffs2 --check is clean;
  * ffs2-read hashes the live file (modified prefix) and the snapshot
    (original pattern);
  * the final image has no file, no snapshot and the original free count.

This target is intentionally not part of `make test`/`make test-fs`: TCG
makes 300 MiB of I/O take minutes.
"""
from __future__ import annotations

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
KERNEL = os.path.join(BUILD, "kernel.bin")
STAGE1 = os.path.join(BUILD, "stage1.bin")
STAGE2 = os.path.join(BUILD, "stage2.bin")
ESP = os.path.join(BUILD, "efi-fat.img")
FFS2_READ = os.path.join(ROOT, "ffs2", "target", "release", "ffs2-read")
FFS2_WRITE = os.path.join(ROOT, "ffs2", "target", "release", "ffs2-write")
FSCK = os.path.join(ROOT, "ffs2", "target", "release", "ffs2-fsck")
MKFFS2 = os.path.join(ROOT, "tools", "mkffs2.py")
LOG = os.path.join(BUILD, "fs-ffs2-largefile.log")

PROMPT = rb"ferrum:[^\r\n]*# "
ANSI = re.compile(rb"\x1b\[[0-?]*[ -/]*[@-~]")
PANIC = re.compile(rb"PANIC|EXCEPTION|triple fault", re.I)
SIZE_MB = int(os.environ.get("FERRUM_LARGEFILE_MB", "300"))
TOTAL = SIZE_MB * 1024 * 1024
FFS2_MB = int(os.environ.get("FERRUM_LARGEFILE_FFS2_MB", "768"))
DISK_MB = int(os.environ.get("FERRUM_LARGEFILE_DISK_MB", "1024"))
PERIOD = 2048
CHUNK = 1024 * 1024

sys.path.insert(0, HERE)


def strip(data: bytes) -> str:
    return ANSI.sub(b"", data).decode("utf-8", "replace").replace("\r", "")


def pattern_period() -> bytes:
    mask = (1 << 64) - 1
    return bytes((((i * 131 + 17) & mask) >> 3) & 0xFF for i in range(PERIOD))


PATTERN = pattern_period()
PATTERN_MB = (PATTERN * (CHUNK // PERIOD + 1))[:CHUNK]


def expected_sha(prefix: bytes = b"") -> str:
    """SHA-256 of the deterministic file, optionally with a modified prefix."""
    h = hashlib.sha256()
    off = 0
    while off < TOTAL:
        n = min(CHUNK, TOTAL - off)
        block = PATTERN_MB[:n]
        if off == 0 and prefix:
            block = prefix + block[len(prefix):]
        h.update(block)
        off += n
    return h.hexdigest()


def run(cmd, **kw):
    return subprocess.run(cmd, capture_output=True, text=True, check=False, **kw)


def fs_partition(image: str):
    with open(image, "rb") as f:
        mbr = f.read(512)
    if len(mbr) != 512 or mbr[510:512] != b"\x55\xaa":
        raise RuntimeError(f"{image}: bad MBR")
    for i in range(4):
        off = 446 + 16 * i
        if mbr[off + 4] == 0x99:
            lba, sectors = struct.unpack_from("<II", mbr, off + 8)
            return lba, sectors
    raise RuntimeError(f"{image}: no type-0x99 data partition")


def extract_fs(image: str, out: str) -> None:
    lba, sectors = fs_partition(image)
    total = sectors * 512
    remaining = total
    with open(image, "rb") as fin, open(out, "wb") as fout:
        fin.seek(lba * 512)
        while remaining:
            chunk = fin.read(min(CHUNK, remaining))
            if not chunk:
                raise RuntimeError("short read while extracting FFS2")
            if any(chunk):
                fout.write(chunk)
            else:
                fout.seek(len(chunk), os.SEEK_CUR)
            remaining -= len(chunk)
        fout.truncate(total)


def build_disk(fs_image: str, out: str) -> None:
    for path in (KERNEL, STAGE1, STAGE2, ESP):
        if not os.path.exists(path):
            raise RuntimeError(f"missing {path}; run `make` first")
    r = run([
        sys.executable, os.path.join(ROOT, "tools", "mkdisk.py"),
        "--stage1", STAGE1, "--stage2", STAGE2, "--kernel", KERNEL,
        "--efi", ESP, "--fs", fs_image, "--out", out,
        "--size-mb", str(DISK_MB),
    ])
    if r.returncode != 0:
        raise RuntimeError(f"mkdisk failed:\n{r.stdout}{r.stderr}")
    r = run([
        sys.executable, os.path.join(ROOT, "tests", "net", "fix_layout.py"),
        "--image", out, "--kernel", KERNEL, "--esp", ESP,
        "--size-mb", str(DISK_MB),
    ])
    if r.returncode != 0:
        raise RuntimeError(f"fix_layout failed:\n{r.stdout}{r.stderr}")


def build_probe(workdir: str) -> str:
    gcc = shutil.which("gcc")
    if not gcc:
        raise RuntimeError("gcc not found (needed for the static Linux probe)")
    out = os.path.join(workdir, "largefile")
    r = run([
        gcc, "-static", "-O2", "-no-pie",
        os.path.join(HERE, "largefile.c"), "-o", out,
    ])
    if r.returncode != 0:
        raise RuntimeError(f"gcc failed:\n{r.stdout}{r.stderr}")
    return out


def ffs2_statfs(image: str) -> dict[str, int]:
    r = run([FFS2_WRITE, "--image", image, "--quiet"],
            input="statfs\n")
    if r.returncode != 0:
        raise RuntimeError(f"ffs2-write statfs failed: {r.stdout}{r.stderr}")
    m = re.search(r"statfs: total=(\d+) free=(\d+) pending=(\d+) reserve=(\d+) "
                  r"inodes=(\d+)", r.stdout)
    if not m:
        raise RuntimeError(f"unparsed statfs: {r.stdout!r}")
    return {
        "total": int(m.group(1)),
        "free": int(m.group(2)),
        "pending": int(m.group(3)),
        "reserve": int(m.group(4)),
        "inodes": int(m.group(5)),
    }


def hash_cat(image: str, guest: str, snapshot: str | None = None) -> str:
    cmd = [FFS2_READ, "--image", image]
    if snapshot:
        cmd += ["--snapshot", snapshot]
    cmd += ["cat", guest]
    p = subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    h = hashlib.sha256()
    assert p.stdout is not None
    while True:
        b = p.stdout.read(CHUNK)
        if not b:
            break
        h.update(b)
    err = p.stderr.read().decode("utf-8", "replace") if p.stderr else ""
    rc = p.wait()
    if rc != 0:
        raise RuntimeError(f"ffs2-read cat {guest} failed: {err}")
    return h.hexdigest()


def fsck_clean(image: str) -> str:
    r = run([FSCK, "--check", "--image", image])
    text = r.stdout + r.stderr
    if r.returncode != 0 or "clean" not in text:
        raise RuntimeError(f"fsck.ffs2 not clean:\n{text}")
    return text.strip().splitlines()[-1]


class Qemu:
    def __init__(self, image: str):
        self.dir = tempfile.mkdtemp(prefix="ferrum-largefile-")
        self.sock = os.path.join(self.dir, "serial.sock")
        if not os.path.exists(BOOT):
            raise RuntimeError(f"missing {BOOT}; run `make` first")
        self.cmd = [
            "qemu-system-x86_64", "-M", "pc", "-cpu", "max", "-m", "1024",
            "-drive", f"file={image},format=raw,if=ide,index=0",
            "-nic", "none", "-display", "none", "-no-reboot",
            "-serial", f"unix:{self.sock},server=on,wait=on",
        ]
        self.proc = None
        self.ser = None
        self.buf = b""
        self.transcript = b""

    def start(self):
        self.proc = subprocess.Popen(self.cmd, stdout=subprocess.DEVNULL,
                                     stderr=subprocess.DEVNULL)
        # tools/qemu-slots may hold this guest until another TCG slot frees;
        # a 30 s socket deadline turns that legitimate wait into a failure.
        deadline = time.time() + 300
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
                self.transcript += data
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

    def sync(self, quiet: float = 1.0, limit: float = 6.0) -> None:
        """Drain until the line has been quiet, then drop stale bytes.

        A fixed drain window is not enough under TCG: the previous command's
        prompt can arrive after it, and then satisfies the *next*
        read_until(PROMPT) before that command has produced anything (the
        300 MiB write marker was lost exactly this way).
        """
        end = time.time() + limit
        last_change = time.time()
        size = len(self.buf)
        while time.time() < end:
            self._pump()
            if len(self.buf) != size:
                size = len(self.buf)
                last_change = time.time()
            elif time.time() - last_change >= quiet:
                break
            time.sleep(0.01)
        self.buf = b""

    def send(self, text: str, timeout=120.0):
        # Clear a prompt left over from the previous command, then drop
        # everything through the echoed command newline.  Without both steps
        # a delayed prompt can satisfy read_until(PROMPT) before the command
        # runs, so the capture is empty even though the command succeeded.
        self.sync()
        self.ser.sendall(text.encode() + b"\n")
        end = time.time() + 120.0
        while time.time() < end:
            self._pump()
            nl = self.buf.find(b"\n")
            if nl >= 0:
                self.buf = self.buf[nl + 1:]
                break
            time.sleep(0.01)
        return self.read_until(PROMPT, timeout)

    def send_capture(self, text: str, done: str, timeout=120.0):
        """Send a command and wait for its own completion marker, then prompt.

        A delayed prompt from the previous command can arrive after the
        quiet-window drain; accepting the first prompt would lose the entire
        output of a long `linux` child (the 300 MiB write marker was lost
        this way).  `done` is the child's own exit marker, which is emitted
        after all of its output.
        """
        self.sync()
        self.ser.sendall(text.encode() + b"\n")
        end = time.time() + 120.0
        while time.time() < end:
            self._pump()
            nl = self.buf.find(b"\n")
            if nl >= 0:
                self.buf = self.buf[nl + 1:]
                break
            time.sleep(0.01)
        end = time.time() + timeout
        seen = False
        while time.time() < end:
            self._pump()
            if not seen and re.search(done, self.buf):
                seen = True
            if seen:
                m = re.search(PROMPT, self.buf)
                if m:
                    out = self.buf[:m.end()]
                    self.buf = self.buf[m.end():]
                    return out
            time.sleep(0.01)
        out = self.buf
        self.buf = b""
        return out

    def shutdown(self):
        try:
            self.ser.sendall(b"shutdown\n")
        except OSError:
            pass
        deadline = time.time() + 30
        while self.proc and self.proc.poll() is None and time.time() < deadline:
            time.sleep(0.1)

    def stop(self):
        try:
            if self.proc and self.proc.poll() is None:
                self.proc.terminate()
                try:
                    self.proc.wait(10)
                except subprocess.TimeoutExpired:
                    self.proc.kill()
        finally:
            if self.ser:
                self.ser.close()
            shutil.rmtree(self.dir, ignore_errors=True)


def guest_free(text: str) -> int | None:
    m = re.search(r"free=(\d+)", text)
    if m:
        return int(m.group(1))
    m = re.search(r"(\d+)/(\d+) blocks free", text)
    if m:
        return int(m.group(1))
    return None


def main() -> int:
    for path in (BOOT, KERNEL, STAGE1, STAGE2, ESP, FFS2_READ, FFS2_WRITE, FSCK):
        if not os.path.exists(path):
            print(f"missing {path}; run `make` and `make ffs2-tools`")
            return 2

    notes: list[str] = []
    failures: list[str] = []
    work = tempfile.mkdtemp(prefix="ferrum-largefile-work-")
    image = os.path.join(work, "disk.img")
    fs_img = os.path.join(work, "ffs2.img")
    raw_before = os.path.join(work, "ffs2-before.img")
    raw_mid = os.path.join(work, "ffs2-mid.img")
    raw_snap = os.path.join(work, "ffs2-snap.img")
    raw_after = os.path.join(work, "ffs2-after.img")
    try:
        probe = build_probe(work)
        r = run([sys.executable, MKFFS2, "--out", fs_img,
                 "--size-mb", str(FFS2_MB), "--label", "LARGEFS2",
                 "--put", probe, "/bin/largefile"])
        if r.returncode != 0:
            raise RuntimeError(f"mkffs2 failed:\n{r.stdout}{r.stderr}")
        build_disk(fs_img, image)
        base = ffs2_statfs(fs_img)
        notes.append(f"host: {FFS2_MB} MiB FFS2, free={base['free']} blocks")
        notes.append(f"host: fsck before boot: {fsck_clean(fs_img)}")

        # ---- boot 1: write 300 MiB, fsync, read back, snapshot, COW ------
        q = Qemu(image)
        try:
            q.start()
            boot = strip(q.read_until(PROMPT, 600))
            if "FerrumFS2 mounted at /disk" not in boot:
                failures.append("boot 1 did not mount FerrumFS2 at /disk")
            if PANIC.search(q.transcript):
                failures.append("panic/exception in boot 1 transcript")
            before = strip(q.send("ffs2stat /disk", 300))
            free0 = guest_free(before)
            if free0 is None:
                failures.append(f"boot 1 ffs2stat unparsed: {before[-300:]}")
            notes.append(f"guest: free before write={free0}")

            write = strip(q.send_capture(
                f"linux /disk/bin/largefile write /disk/large.bin {SIZE_MB}",
                r"linux-dyn: pid \d+ exited \(\d+\)",
                timeout=14400))
            m = re.search(r"LARGEFILE WRITE ok size=(\d+) fnv=([0-9a-f]{16})", write)
            if not m:
                failures.append(f"large write produced no marker: {write[-800:]}")
            else:
                if int(m.group(1)) != TOTAL:
                    failures.append(f"guest wrote {m.group(1)} of {TOTAL} bytes")
                notes.append(f"guest: WRITE size={m.group(1)} fnv={m.group(2)}")
            if "exited (0)" not in write:
                failures.append("large write child did not exit 0")
            if PANIC.search(q.transcript):
                failures.append("panic/exception after large write")

            q.shutdown()
        finally:
            q.stop()

        # ---- host verification of the post-write image -------------------
        extract_fs(image, raw_mid)
        lines = fsck_clean(raw_mid).splitlines()
        notes.append(f"host: fsck after write: {lines[-1]}")
        st = run([FFS2_READ, "--image", raw_mid, "stat", "/large.bin"])
        if st.returncode != 0:
            failures.append(f"ffs2-read stat failed: {st.stderr}")
        else:
            m = re.search(r"size=(\d+)", st.stdout)
            if not m or int(m.group(1)) != TOTAL:
                failures.append(f"host size mismatch: {st.stdout!r}")
            else:
                notes.append(f"host: ffs2-read stat size={m.group(1)}")
        live_sha = hash_cat(raw_mid, "/large.bin")
        want_orig = expected_sha()
        if live_sha != want_orig:
            failures.append(f"written content sha256 {live_sha} != {want_orig}")
        else:
            notes.append(f"host: written sha256={live_sha}")

        # ---- boot 2: snapshot + COW on the freshly loaded image ----------
        q2 = Qemu(image)
        try:
            q2.start()
            boot2 = strip(q2.read_until(PROMPT, 600))
            if "FerrumFS2 mounted at /disk" not in boot2:
                failures.append("boot 2 did not mount FerrumFS2")
            stat2 = strip(q2.send("stat /disk/large.bin", 120))
            if f"size={TOTAL}" not in stat2:
                failures.append(f"boot 2 lost file size: {stat2[-300:]}")
            else:
                notes.append(f"guest reboot: stat reports {TOTAL} bytes")
            snap = strip(q2.send_capture("ffs2snap create /disk big",
                                         r"ffs2snap: created", 1800))
            notes.append("guest: snapshot create output: "
                         + snap[-300:].replace("\n", " | "))
            if "created" not in snap:
                failures.append(f"snapshot create failed: {snap[-300:]}")
            else:
                notes.append("guest: snapshot big created")
            mod = strip(q2.send_capture(
                "linux /disk/bin/largefile modify /disk/large.bin",
                r"linux-dyn: pid \d+ exited \(\d+\)", 1200))
            if "LARGEFILE MODIFY ok" not in mod:
                failures.append(f"large modify failed: {mod[-400:]}")
            else:
                notes.append("guest: first 4 KiB overwritten (COW)")
            after = strip(q2.send("ffs2stat /disk", 300))
            free1 = guest_free(after)
            notes.append(f"guest: free after snapshot+COW={free1}")
            q2.shutdown()
        finally:
            q2.stop()

        # ---- host verification of the snapshot/COW image ----------------
        extract_fs(image, raw_snap)
        lines = fsck_clean(raw_snap).splitlines()
        notes.append(f"host: fsck after snapshot/COW: {lines[-1]}")
        live_sha = hash_cat(raw_snap, "/large.bin")
        want_live = expected_sha(prefix=b"\xa5" * 4096)
        if live_sha != want_live:
            failures.append(f"live content sha256 {live_sha} != {want_live}")
        else:
            notes.append(f"host: live sha256={live_sha}")
        snap_sha = hash_cat(raw_snap, "/large.bin", snapshot="big")
        if snap_sha != want_orig:
            failures.append(f"snapshot content sha256 {snap_sha} != {want_orig}")
        else:
            notes.append(f"host: snapshot(big) sha256={snap_sha}")
        snaps = run([FFS2_READ, "--image", raw_snap, "snapshots"])
        if snaps.returncode != 0 or "big" not in snaps.stdout:
            failures.append(f"snapshot list missing big: {snaps.stdout}{snaps.stderr}")

        # ---- boot 3: delete snapshot + file, check reclamation -----------
        q3 = Qemu(image)
        try:
            q3.start()
            boot3 = strip(q3.read_until(PROMPT, 600))
            if "FerrumFS2 mounted at /disk" not in boot3:
                failures.append("boot 3 did not mount FerrumFS2")
            dsnap = strip(q3.send_capture("ffs2snap delete /disk big",
                                          r"ffs2snap: deleted", 1200))
            if "deleted" not in dsnap:
                failures.append(f"snapshot delete failed: {dsnap[-400:]}")
            else:
                notes.append("guest: snapshot deleted")
            dele = strip(q3.send_capture(
                "linux /disk/bin/largefile delete /disk/large.bin",
                r"linux-dyn: pid \d+ exited \(\d+\)", 600))
            if "LARGEFILE DELETE ok" not in dele:
                failures.append(f"file delete failed: {dele[-400:]}")
            else:
                notes.append("guest: large file deleted")
            final = strip(q3.send("ffs2stat /disk", 300))
            free2 = guest_free(final)
            notes.append(f"guest: free after snapshot+file delete={free2}")
            if free0 is not None and free2 is not None:
                if free2 < free0:
                    failures.append(
                        f"reclamation failed: free {free2} < initial {free0}")
                else:
                    notes.append(f"guest: reclaimed {free2 - free0} blocks")
            q3.shutdown()
        finally:
            q3.stop()

        extract_fs(image, raw_after)
        lines = fsck_clean(raw_after).splitlines()
        notes.append(f"host: final fsck: {lines[-1]}")
        st = run([FFS2_READ, "--image", raw_after, "stat", "/large.bin"])
        if st.returncode == 0:
            failures.append("ffs2-read still finds /large.bin after delete")
        else:
            notes.append("host: /large.bin is gone")
        snaps = run([FFS2_READ, "--image", raw_after, "snapshots"])
        if "big" in snaps.stdout:
            failures.append("snapshot big still present after delete")
        else:
            notes.append("host: no snapshot big")
        final_st = ffs2_statfs(raw_after)
        notes.append(
            f"host: free after delete={final_st['free']} "
            f"(initial {base['free']})")
        if final_st["free"] < base["free"]:
            failures.append(
                f"host free blocks {final_st['free']} < initial {base['free']}")
    except Exception as e:
        failures.append(f"exception: {e}")
        with open(os.path.join(BUILD, "fs-ffs2-largefile-transcript.log"), "wb") as f:
            for name in ("q3", "q2", "q"):
                if name in locals():
                    f.write(getattr(locals()[name], "transcript", b""))
        with open(LOG, "w") as f:
            f.write("FerrumFS2 >256 MiB file + snapshot COW test (aborted)\n")
            for n in notes:
                f.write(f"  {n}\n")
            for fail in failures:
                f.write(f"  FAIL {fail}\n")
            f.write("RESULT: FAIL\n")
        raise
    finally:
        shutil.rmtree(work, ignore_errors=True)

    with open(LOG, "w") as f:
        f.write("FerrumFS2 >256 MiB file + snapshot COW test\n")
        for n in notes:
            f.write(f"  {n}\n")
        for fail in failures:
            f.write(f"  FAIL {fail}\n")
        f.write("RESULT: FAIL\n" if failures else "RESULT: PASS\n")

    print()
    print("FerrumFS2 >256 MiB file + snapshot COW test")
    for n in notes:
        print(f"  {n}")
    if failures:
        for f in failures:
            print("  FAIL", f)
        print("  RESULT: FAIL")
        print(f"  log: {LOG}")
        return 1
    print(f"  PASS {SIZE_MB} MiB streaming write/read/fsync on FFS2")
    print("  PASS host fsck + ffs2-read live/snapshot SHA-256")
    print("  PASS reboot persistence, snapshot delete, file delete, reclamation")
    print("  RESULT: PASS")
    print(f"  log: {LOG}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
