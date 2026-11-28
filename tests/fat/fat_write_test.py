#!/usr/bin/env python3
"""FAT12/FAT16/FAT32 write gate (BIOS only; the driver is ABI-agnostic).

Builds real host-created FAT12, FAT16 and FAT32 volumes with `mkfs.vfat`,
mounts each read/write in the guest, and drives every shared mutator through
a native-ABI probe and the shell:

  * create, write, append (O_APPEND), write at a non-zero offset,
  * a file bigger than one cluster, verified byte-exactly,
  * truncate down and grow back with zero fill,
  * LFN creation (long names, at the root and in a subdirectory),
  * rename inside one directory and across directories,
  * mkdir, rmdir (ENOTEMPTY then success), unlink,
  * fill the volume to ENOSPC, proving the failed write left the existing
    files byte-identical and the failed target at size 0 with no chain.

The volume is then unmounted and remounted (a second boot) and the same tree
is re-read and re-written, so persistence and the on-disk encoding are
checked, not just the in-memory cache.

Finally, on the host, `fsck.vfat -n` must report 0 errors for each image and
`mdir`/`mtype` must read the exact bytes the guest wrote.

Fixtures are laid out with a single scratch IDE drive per volume (q35
`ahci1..N`).  The boot disk owns ahci0.

Evidence: build/fs-fat-write.log
"""

from __future__ import annotations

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
BIOS = os.path.join(BUILD, "ferrum-bios.img")
KERNEL = os.path.join(BUILD, "kernel.bin")
STAGE1 = os.path.join(BUILD, "stage1.bin")
STAGE2 = os.path.join(BUILD, "stage2.bin")
ESP = os.path.join(BUILD, "efi-fat.img")
FFS2_MKFS = os.path.join(ROOT, "ffs2", "target", "release", "ffs2-mkfs")
FFS2_WRITE = os.path.join(ROOT, "ffs2", "target", "release", "ffs2-write")
PROBE_SRC = os.path.join(HERE, "fatwriteprobe.rs")
PROMPT = rb"ferrum:[^\r\n]*# "
ANSI = re.compile(rb"\x1b\[[0-?]*[ -/]*[@-~]")
PANIC = re.compile(rb"KERNEL PANIC|triple fault|EXCEPTION|panicked at", re.I)

# (key, label, total KiB, FAT bits, BPB sector bytes, sectors per cluster)
# The FAT12 volume is deliberately small: it is the one filled to ENOSPC, and
# every cluster costs several raw sector transfers under TCG.  256 KiB gives
# 475 clusters with one sector per cluster: enough to fill and to cross the
# FAT12 sector boundary (entry 341 straddles the first 512-byte FAT sector),
# while keeping the fill bounded on a loaded host.
F12 = ("f12", "F12WRITE", 256, 12, 512, 1)      # 1 sector/cluster
F16 = ("f16", "F16WRITE", 16384, 16, 512, 4)    # 4 sectors/cluster
F32 = ("f32", "F32WRITE", 65536, 32, 512, 1)    # 1 sector/cluster

# Names and payloads the host oracle checks after the guest session.
LFN_NAME = "Renamed Long Name.dat"
LFN_DATA = b"fat write long name\n"
KEEP_BYTES = 6000
FIXTURE_SMALL = b"host fixture read ok\n"
FIXTURE_DIR = "HOSTDIR"
FIXTURE_INNER = "INNER.TXT"


def sha256(path: str) -> str:
    import hashlib
    h = hashlib.sha256()
    with open(path, "rb") as f:
        while True:
            b = f.read(1 << 20)
            if not b:
                break
            h.update(b)
    return h.hexdigest()


def strip(data: bytes) -> str:
    return ANSI.sub(b"", data).decode("utf-8", "replace").replace("\r", "")


def run(cmd, **kw):
    return subprocess.run(cmd, capture_output=True, check=False, **kw)


def pattern(i: int) -> int:
    return (i * 37 + 11) & 0xFF


def big_pattern(n: int) -> bytes:
    return bytes(pattern(i) for i in range(n))


def make_image(path: str, label: str, kib: int, bits: int, bps: int, spc: int,
               work: str) -> dict:
    """Create one image with a small host fixture tree; returns geometry."""
    if os.path.exists(path):
        os.unlink(path)
    with open(path, "wb") as f:
        f.truncate(kib * 1024)
    cmd = ["mkfs.vfat", "-F", str(bits), "-s", str(spc), "-n", label[:11]]
    if bps != 512:
        cmd[1:1] = ["-S", str(bps)]
    r = run(cmd + [path])
    if r.returncode != 0:
        raise RuntimeError(f"mkfs.vfat {label} failed: {r.stderr.decode()}")

    payload = os.path.join(work, f"{label}-payload")
    os.makedirs(payload, exist_ok=True)

    def put(name: str, data: bytes) -> None:
        host = os.path.join(payload, name.replace("/", "_").replace(" ", "_"))
        with open(host, "wb") as h:
            h.write(data)
        r = run(["mcopy", "-o", "-i", path, host, "::/" + name])
        if r.returncode != 0:
            raise RuntimeError(f"mcopy {label}:{name} failed: {r.stderr.decode()}")

    if run(["mmd", "-i", path, "::/" + FIXTURE_DIR]).returncode != 0:
        raise RuntimeError(f"mmd {label} failed")
    put(FIXTURE_DIR + "/" + FIXTURE_INNER, FIXTURE_SMALL)
    put("HOST.TXT", FIXTURE_SMALL)
    r = run(["fsck.vfat", "-n", path])
    if r.returncode != 0:
        raise RuntimeError(f"fsck.vfat rejected the {label} fixture: {r.stdout.decode()}")
    return geometry(path)


def fs_info(path: str, geom: dict) -> dict:
    """Read the FAT32 FSInfo free/next-free fields and count the real free
    clusters from FAT copy 0."""
    with open(path, "rb") as f:
        b = f.read()
    fsi = int.from_bytes(b[0x30:0x32], "little")
    off = fsi * geom["bps"]
    free = int.from_bytes(b[off + 0x1E8:off + 0x1EC], "little")
    nxt = int.from_bytes(b[off + 0x1EC:off + 0x1F0], "little")
    fat_off = geom["reserved"] * geom["bps"]
    real = 0
    for c in range(2, geom["clusters"] + 2):
        o = fat_off + c * 4
        v = int.from_bytes(b[o:o + 4], "little") & 0x0FFFFFFF
        if v == 0:
            real += 1
    return {"free": free, "next": nxt, "real": real}


def set_fs_info_unknown(path: str, geom: dict) -> None:
    """Set the FAT32 FSInfo free/next hints to the 0xFFFFFFFF 'unknown'
    sentinel, the case a real volume is left in after an unclean unmount."""
    with open(path, "r+b") as f:
        f.seek(0x30)
        fsi = int.from_bytes(f.read(2), "little")
        off = fsi * geom["bps"]
        f.seek(off + 0x1E8)
        f.write(b"\xff" * 8)


def volume_label(path: str, geom: dict) -> bytes:
    """The BPB `BS_VolLab` bytes (FAT12/16 at 0x2B, FAT32 at 0x47)."""
    with open(path, "rb") as f:
        b = f.read(512)
    at = 0x47 if geom["kind"] == 32 else 0x2B
    return b[at:at + 11]


def geometry(path: str) -> dict:
    with open(path, "rb") as f:
        b = f.read(512)
    bps = int.from_bytes(b[0x0B:0x0D], "little")
    spc = b[0x0D]
    reserved = int.from_bytes(b[0x0E:0x10], "little")
    nfats = b[0x10]
    root_entries = int.from_bytes(b[0x11:0x13], "little")
    total = int.from_bytes(b[0x13:0x15], "little") or int.from_bytes(b[0x20:0x24], "little")
    fat_size = int.from_bytes(b[0x16:0x18], "little") or int.from_bytes(b[0x24:0x28], "little")
    root_sectors = (root_entries * 32 + bps - 1) // bps if fat_size else 0
    first_data = reserved + nfats * fat_size + root_sectors
    clusters = (total - first_data) // spc
    kind = 12 if clusters <= 4084 else (16 if clusters < 65525 else 32)
    return {
        "bps": bps,
        "spc": spc,
        "reserved": reserved,
        "nfats": nfats,
        "root_entries": root_entries,
        "fat_size": fat_size,
        "total": total,
        "first_data": first_data,
        "root_dir_start": reserved + nfats * fat_size,
        "root_cluster": int.from_bytes(b[0x2C:0x30], "little"),
        "clusters": clusters,
        "kind": kind,
        "cluster_bytes": bps * spc,
        "capacity": clusters * bps * spc,
    }


def build_probe(work: str) -> str:
    rustc = os.environ.get("RUSTC") or shutil.which("rustc")
    if not rustc:
        candidate = os.path.expanduser("~/.cargo/bin/rustc")
        if os.path.exists(candidate):
            rustc = candidate
    if not rustc:
        raise RuntimeError("rustc not found")
    out = os.path.join(work, "fatwriteprobe")
    cmd = [
        rustc, "--edition", "2021", "--crate-type", "bin",
        "--target", "x86_64-unknown-linux-gnu",
        "-C", "opt-level=2", "-C", "panic=abort", "-C", "debuginfo=0",
        "-C", "strip=debuginfo", "-C", "codegen-units=1",
        "-C", "relocation-model=static", "-C", "code-model=large",
        "-C", "no-redzone=yes", "-C", "force-frame-pointers=no",
        "-C", f"link-arg=-T{os.path.join(ROOT, 'user', 'user.ld')}",
        "-C", "link-arg=-nostdlib", "-C", "link-arg=-no-pie",
        "-C", "link-arg=-Wl,--no-dynamic-linker",
        "-C", "link-arg=-Wl,--build-id=none",
        "-C", "link-arg=-Wl,-z,noexecstack",
        "-C", "link-arg=-Wl,--gc-sections",
        "-o", out, PROBE_SRC,
    ]
    r = run(cmd)
    if r.returncode != 0:
        raise RuntimeError(f"fatwriteprobe build failed:\n{r.stderr.decode()[-4000:]}")
    v = run([os.path.join(ROOT, "user", "validate.sh"), "--mode", "static", out])
    if v.returncode != 0:
        raise RuntimeError(
            f"fatwriteprobe validation failed:\n{v.stdout.decode()}{v.stderr.decode()}")
    return out


def build_seed_disk(work: str, probe: str) -> str:
    for p in (KERNEL, STAGE1, STAGE2, ESP):
        if not os.path.exists(p):
            raise RuntimeError(f"missing {p}; run `make` first")
    for p in (FFS2_MKFS, FFS2_WRITE):
        if not os.path.exists(p):
            raise RuntimeError(f"missing {p}; run `make ffs2-tools`")
    seed = os.path.join(work, "seed-ffs2.img")
    r = run([FFS2_MKFS, "--size-mb", "384", "--label", "FERRUM", "--out", seed])
    if r.returncode != 0:
        raise RuntimeError(f"mkfs.ffs2 failed: {r.stdout.decode()}{r.stderr.decode()}")
    script = "mkdir /bin\n"
    script += "create /bin/fatwriteprobe 0755\n"
    script += f"writefile /bin/fatwriteprobe 0 {probe}\n"
    r = run([FFS2_WRITE, "--image", seed, "--quiet"], input=script.encode())
    if r.returncode != 0:
        raise RuntimeError(
            f"ffs2-write seeding failed: {r.stdout.decode()}{r.stderr.decode()}")
    disk = os.path.join(work, "disk.img")
    r = run([
        sys.executable, os.path.join(ROOT, "tools", "mkdisk.py"),
        "--stage1", STAGE1, "--stage2", STAGE2, "--kernel", KERNEL,
        "--efi", ESP, "--fs", seed, "--out", disk, "--size-mb", "512",
    ])
    if r.returncode != 0:
        raise RuntimeError(f"mkdisk failed:\n{r.stdout.decode()}{r.stderr.decode()}")
    r = run([
        sys.executable, os.path.join(ROOT, "tests", "net", "fix_layout.py"),
        "--image", disk, "--kernel", KERNEL, "--esp", ESP, "--size-mb", "512",
    ])
    if r.returncode != 0:
        raise RuntimeError(f"fix_layout failed:\n{r.stdout.decode()}{r.stderr.decode()}")
    return disk


class Qemu:
    def __init__(self, boot: str, drives: list[str]):
        self.dir = tempfile.mkdtemp(prefix="ferrum-fatwrite-")
        self.sock = os.path.join(self.dir, "serial.sock")
        cmd = [
            "qemu-system-x86_64", "-M", "q35", "-cpu", "max", "-m", "1024",
            "-smp", "1", "-display", "none", "-no-reboot", "-monitor", "none",
            "-serial", f"unix:{self.sock},server=on,wait=on",
            "-drive", f"file={boot},format=raw,if=ide",
        ]
        for img in drives:
            cmd += ["-drive", f"file={img},format=raw,if=ide"]
        self.cmd = cmd
        self.proc = None
        self.ser = None
        self.buf = b""
        tp = os.environ.get("FAT_SERIAL_LOG")
        self.transcript = open(tp, "wb") if tp else None

    def start(self):
        self.log = os.path.join(self.dir, "qemu.log")
        self.logf = open(self.log, "wb")
        self.proc = subprocess.Popen(
            self.cmd, stdout=self.logf, stderr=subprocess.STDOUT)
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
        raise RuntimeError("cannot connect to the QEMU serial socket")

    def _pump(self):
        try:
            data = self.ser.recv(1 << 20)
            if data:
                self.buf += data
                if self.transcript is not None:
                    self.transcript.write(data)
                    self.transcript.flush()
        except socket.timeout:
            pass
        except OSError:
            pass

    def read_until(self, pattern, timeout=240.0):
        end = time.time() + timeout
        while time.time() < end:
            m = re.search(pattern, self.buf)
            if m:
                out = self.buf[:m.end()]
                self.buf = self.buf[m.end():]
                return out
            self._pump()
        return b""

    def send(self, text: str, timeout=240.0) -> str:
        self.ser.sendall(text.encode() + b"\n")
        return strip(self.read_until(PROMPT, timeout))

    def stop(self):
        try:
            if self.proc and self.proc.poll() is None:
                try:
                    self.ser.sendall(b"shutdown\n")
                except OSError:
                    pass
                try:
                    self.proc.wait(25)
                except subprocess.TimeoutExpired:
                    self.proc.terminate()
                    self.proc.wait(5)
        except subprocess.TimeoutExpired:
            self.proc.kill()
        finally:
            try:
                self.logf.close()
            except Exception:
                pass
            try:
                if self.transcript is not None:
                    self.transcript.close()
            except Exception:
                pass
            keep = os.environ.get("KEEP_QEMU_LOG")
            if keep and os.path.exists(self.log):
                shutil.copyfile(self.log, keep)
            shutil.rmtree(self.dir, ignore_errors=True)


class ProbeTimeout(RuntimeError):
    pass


class Result:
    def __init__(self):
        self.passed = 0
        self.failures: list[str] = []
        self.notes: list[str] = []

    def ok(self, text: str):
        self.passed += 1
        self.notes.append("PASS " + text)

    def fail(self, text: str):
        self.failures.append(text)
        self.notes.append("FAIL " + text)

    def expect(self, cond: bool, text: str):
        if cond:
            self.ok(text)
        else:
            self.fail(text)


def cmd(res: Result, q: Qemu, text: str, expects=(), reject=(), timeout=300):
    out = q.send(text, timeout)
    for exp in expects:
        if exp not in out:
            res.fail(f"`{text}` missing {exp!r}; got:\n{out[-900:]}")
    for bad in reject:
        if bad in out:
            res.fail(f"`{text}` unexpectedly contained {bad!r}; got:\n{out[-900:]}")
    if PANIC.search(out.encode("utf-8", "replace")):
        res.fail(f"`{text}` produced a panic marker")
    return out


def boot_shell(res: Result, q: Qemu, tag: str) -> str:
    q.start()
    boot = strip(q.read_until(PROMPT, 420))
    if "FAT32 mounted read-only at /esp" not in boot:
        res.fail(f"{tag}: boot did not mount the FAT32 ESP: {boot[-900:]}")
    if PANIC.search(boot.encode("utf-8", "replace")):
        res.fail(f"{tag}: panic during boot")
    return boot


def probe(res: Result, q: Qemu, tag: str, mp: str, capacity: int, mode: str = "") -> None:
    if mode == "roread":
        return
    if mode == "verify":
        out = q.send(f"run /disk/bin/fatwriteprobe verify {mp}", 900)
        if "FATWRITE-VERIFY PASS" not in out:
            raise ProbeTimeout(f"{tag}: remount verify did not finish cleanly")
        if "FATWRITE-FAIL" in out:
            res.fail(f"{tag}: remount verify reported a failure:\n{out[-3000:]}")
            return
        for line in out.splitlines():
            line = line.strip()
            if line.startswith("FATWRITE-OK"):
                res.notes.append(f"  {tag}: {line}")
        res.ok(f"{tag}: files persist across remount and the volume is still writable")
        return
    extra = " fill" if mode == "fill" else ""
    # The fill walks every cluster with raw sector I/O.  On a TCG host that
    # also runs other guests this is minutes, not seconds, so the probe gets a
    # generous budget instead of a timeout that masquerades as a driver bug.
    out = q.send(f"run /disk/bin/fatwriteprobe {mp} {capacity}{extra}", 2700)
    if "FATWRITE-RESULT" not in out:
        # The guest process may still be running; the serial stream cannot be
        # trusted for further commands in this boot.
        raise ProbeTimeout(f"{tag}: write probe did not finish within the timeout")
    if "FATWRITE-RESULT PASS" not in out:
        res.fail(f"{tag}: write probe failed:\n{out[-4000:]}")
        return
    if "FATWRITE-FAIL" in out:
        res.fail(f"{tag}: write probe reported a failed check:\n{out[-4000:]}")
        return
    # Keep the probe's individual checks in the evidence log: they name the
    # operation and the width, not just an aggregate PASS.
    for line in out.splitlines():
        line = line.strip()
        if line.startswith("FATWRITE-OK"):
            res.notes.append(f"  {tag}: {line}")
    res.ok(f"{tag}: create/append/offset/truncate/LFN/rename/mkdir/rmdir/unlink/ENOSPC")


def shell_read_write(res: Result, q: Qemu, tag: str, mp: str) -> None:
    """Exercise writes through the shell (a second, independent path)."""
    cmd(res, q, f"write {mp}/SHELL.TXT shell-write-ok", ["write:"])
    cmd(res, q, f"cat {mp}/SHELL.TXT", ["shell-write-ok"])
    cmd(res, q, f"mkdir {mp}/SHELLDIR", ["mkdir:"])
    cmd(res, q, f"write {mp}/SHELLDIR/DEEP.TXT deep-ok", ["write:"])
    cmd(res, q, f"cat {mp}/SHELLDIR/DEEP.TXT", ["deep-ok"])
    # Append through the shell's `write` (it truncates) then `dwrite`?  The
    # native path is covered by the probe; here the point is that the shell
    # sees the same writable mount.
    cmd(res, q, f"mv {mp}/SHELL.TXT {mp}/SHELL-MOVED.TXT", ["mv:"])
    cmd(res, q, f"cat {mp}/SHELL-MOVED.TXT", ["shell-write-ok"])
    cmd(res, q, f"rm {mp}/SHELL-MOVED.TXT", ["rm:"])
    out = cmd(res, q, f"ls {mp}")
    if "SHELL-MOVED.TXT" in out:
        res.fail(f"{tag}: shell rm left SHELL-MOVED.TXT in the listing")
    res.ok(f"{tag}: shell write/mkdir/mv/rm on the FAT mount")


def host_oracle(res: Result, path: str, label: str) -> None:
    r = run(["fsck.vfat", "-n", path])
    text = (r.stdout + r.stderr).decode("utf-8", "replace")
    res.expect(
        r.returncode == 0,
        f"{label}: fsck.vfat -n clean (rc={r.returncode}) :: {text.strip()}",
    )
    if r.returncode != 0:
        res.fail(f"{label}: fsck.vfat said:\n{text}")

    r = run(["mdir", "-i", path, "::/WDIR"])
    listing = r.stdout.decode("utf-8", "replace")
    want = ["KEEP.DAT", "BIG.BIN", "Long File Name 2026.txt",
            "Rename-B-Long-Name.txt", "OFFSET.DAT"]
    for name in want:
        res.expect(name in listing, f"{label}: host mdir ::/WDIR lists {name!r}")
    if r.returncode != 0:
        res.fail(f"{label}: mdir ::/WDIR failed: {r.stderr.decode()}")

    mt = run(["mtype", "-i", path, "::/WDIR/KEEP.DAT"])
    res.expect(
        mt.returncode == 0 and mt.stdout == big_pattern(KEEP_BYTES),
        f"{label}: host mtype KEEP.DAT is byte-exact ({len(mt.stdout)} of {KEEP_BYTES})",
    )
    mt = run(["mtype", "-i", path, "::/WDIR/Long File Name 2026.txt"])
    res.expect(
        mt.returncode == 0 and mt.stdout == b"fat long name write ok\n",
        f"{label}: host mtype the long-named file is byte-exact",
    )
    mt = run(["mtype", "-i", path, "::/WDIR/Rename-B-Long-Name.txt"])
    res.expect(
        mt.returncode == 0 and mt.stdout == b"rename me\n",
        f"{label}: host mtype the renamed file is byte-exact",
    )
    mt = run(["mtype", "-i", path, "::/WDIR/OFFSET.DAT"])
    want_off = bytes(512) + b"\x00" * 10 + b"EFGH"
    res.expect(
        mt.returncode == 0 and mt.stdout == want_off,
        f"{label}: host mtype OFFSET.DAT has the zero-filled gap and EFGH",
    )
    # The host fixtures must still be readable: no write lost an existing file.
    mt = run(["mtype", "-i", path, "::/HOST.TXT"])
    res.expect(
        mt.returncode == 0 and mt.stdout == FIXTURE_SMALL,
        f"{label}: host fixture HOST.TXT still reads byte-exactly",
    )
    mt = run(["mtype", "-i", path, f"::/{FIXTURE_DIR}/{FIXTURE_INNER}"])
    res.expect(
        mt.returncode == 0 and mt.stdout == FIXTURE_SMALL,
        f"{label}: host fixture {FIXTURE_DIR}/{FIXTURE_INNER} still reads",
    )
    md = run(["mdir", "-i", path, "::/"])
    res.expect(
        md.returncode == 0 and "SHELLDIR" in md.stdout.decode("utf-8", "replace"),
        f"{label}: host mdir sees the shell-created SHELLDIR",
    )
    mt = run(["mtype", "-i", path, "::/SHELLDIR/DEEP.TXT"])
    res.expect(
        mt.returncode == 0 and mt.stdout.strip() == b"deep-ok",
        f"{label}: host mtype SHELLDIR/DEEP.TXT is byte-exact",
    )


def run_boot(res: Result, disk: str, images: dict, capacities: dict,
             mode: str = "") -> None:
    keys = list(images)
    q = Qemu(disk, [images[k] for k in keys])
    try:
        boot_shell(res, q, mode or "write")
        try:
            run_boot_body(res, q, keys, capacities, mode)
        except ProbeTimeout as e:
            # The guest process may still be running and the serial stream can
            # no longer be aligned; fail this boot instead of cascading bogus
            # command failures.
            res.fail(str(e))
        q.send("shutdown")
    finally:
        q.stop()


def run_boot_body(res: Result, q: Qemu, keys: list, capacities: dict,
                  mode: str) -> None:
    cmd(res, q, "mkdir /mnt", ["mkdir:"])
    for i, key in enumerate(keys, start=1):
        mp = f"/mnt/{key}"
        cmd(res, q, f"mkdir {mp}", ["mkdir:"])
        if mode == "roread":
            cmd(res, q, f"mount fat32 ahci{i} {mp} ro",
                [f"on {mp} (fat32, ro)"])
        else:
            # A writable mount is the default for every FAT width.
            cmd(res, q, f"mount fat32 ahci{i} {mp}",
                [f"on {mp} (fat32, rw)"])
    cmd(res, q, "mounts", [f"/mnt/{k}" for k in keys])
    cmd(res, q, "df", [f"/mnt/{k}" for k in keys])
    res.ok(
        f"{mode or 'write'}: {len(keys)} FAT volumes mounted "
        + ("read-only" if mode == "roread" else "read/write")
    )

    for key in keys:
        mp = f"/mnt/{key}"
        if mode == "verify":
            probe(res, q, f"{key}/remount", mp, capacities[key], "verify")
            continue
        if mode == "roread":
            cmd(res, q, f"stat {mp}/WDIR/KEEP.DAT",
                ["type=file", "size=6000"])
            cmd(res, q, f'cat "{mp}/WDIR/Long File Name 2026.txt"',
                ["fat long name write ok"])
            cmd(res, q, f'cat "{mp}/WDIR/Rename-B-Long-Name.txt"',
                ["rename me"])
            cmd(res, q, f"cat {mp}/HOST.TXT", ["host fixture read ok"])
            cmd(res, q, f"cat {mp}/SHELLDIR/DEEP.TXT", ["deep-ok"])
            cmd(res, q, f"write {mp}/NOPE.TXT x", ["ReadOnly"])
            res.ok(f"{key}: read-only remount reads the written tree and refuses writes")
            continue
        cmd(res, q, f"cat {mp}/HOST.TXT", ["host fixture read ok"],
            reject=["No such", "cat:"])
        cmd(res, q, f"cat {mp}/{FIXTURE_DIR}/{FIXTURE_INNER}",
            ["host fixture read ok"])
        shell_read_write(res, q, key, mp)
        probe(res, q, key, mp, capacities[key],
              "fill" if key == "f12" else "")

    # Every FAT mutation already syncs through `mount::write_file`, and `sync`
    # flushes the remaining mounts.  `umount` refuses a non-empty mount by
    # design (EBUSY), so the remount proof is the next boot mounting the same
    # host images.
    out = cmd(res, q, "sync", ["filesystem(s) flushed"])
    if "0 error(s)" not in out:
        res.fail(f"{mode or 'write'}: sync reported an error: {out[-400:]}")
    else:
        res.ok(f"{mode or 'write'}: sync flushed every FAT mount without error")


def main() -> int:
    for tool in ("mkfs.vfat", "mcopy", "mmd", "mdir", "mtype", "fsck.vfat"):
        if shutil.which(tool) is None:
            print(f"missing host tool {tool}")
            return 2

    work = tempfile.mkdtemp(prefix="ferrum-fat-write-",
                            dir=os.environ.get("TEST_TMPDIR", "/dev/shm"))
    res = Result()
    try:
        probe_bin = build_probe(work)
        print(f"work dir: {work}", flush=True)
        disk = build_seed_disk(work, probe_bin)

        images = {}
        capacities = {}
        labels = {}
        for spec in (F12, F16, F32):
            key, label, kib, bits, bps, spc = spec
            path = os.path.join(work, f"{key}.img")
            geom = make_image(path, label, kib, bits, bps, spc, work)
            if geom["kind"] != bits:
                raise RuntimeError(
                    f"{key}: mkfs.vfat produced FAT{geom['kind']}, wanted FAT{bits}")
            images[key] = path
            capacities[key] = geom["capacity"]
            labels[key] = volume_label(path, geom)
            if bits == 32:
                # Exercise the FSInfo "unknown" (0xFFFFFFFF) path: the driver
                # must count at mount and write a correct count back, or
                # fsck.fat reports "Free cluster summary wrong" and exits 1.
                info = fs_info(path, geom)
                if info["free"] != info["real"]:
                    raise RuntimeError(
                        f"{key}: mkfs FSInfo free {info['free']} != real {info['real']}")
                set_fs_info_unknown(path, geom)
                info = fs_info(path, geom)
                if info["free"] != 0xFFFFFFFF:
                    raise RuntimeError(f"{key}: FSInfo unknown sentinel not set")
                res.ok(f"{key}: FSInfo free/next set to the 0xFFFFFFFF unknown "
                       f"sentinel ({info['real']} clusters really free)")
            res.ok(f"host fixture {key}: FAT{bits}, bps {bps}, spc {spc}, "
                   f"{geom['clusters']} clusters x {geom['cluster_bytes']} B")

        # Boot 1: write everything.
        print("=== boot 1: write ===", flush=True)
        run_boot(res, disk, images, capacities)

        # Boot 2: mount the same images again and verify persistence + a
        # second round of writes.  This also proves the on-disk directory and
        # FAT bytes (not just in-memory state) were correct.
        print("=== boot 2: remount verify ===", flush=True)
        run_boot(res, disk, images, capacities, mode="verify")

        # Boot 3: read-only mounts of the written images must still work and
        # must not change a byte.
        with open(os.path.join(work, "after-hashes.txt"), "w") as f:
            for key, path in images.items():
                f.write(f"{key} {sha256(path)}\n")
        print("=== boot 3: read-only ===", flush=True)
        run_boot(res, disk, images, capacities, mode="roread")

        # The read-only phase must not have changed a byte of any image.
        if os.path.exists(os.path.join(work, "after-hashes.txt")):
            want = {}
            with open(os.path.join(work, "after-hashes.txt")) as f:
                for line in f:
                    k, h = line.split()
                    want[k] = h
            for key, path in images.items():
                res.expect(sha256(path) == want[key],
                           f"{key}: read-only remount left the image byte-identical")

        # Host oracle: fsck + mdir/mtype on every image.
        for key, path in images.items():
            host_oracle(res, path, key)
            # `BS_VolLab` (and the boot sector it lives in) must be untouched
            # by a session that only writes FAT/directory/data sectors.
            geom = geometry(path)
            res.expect(volume_label(path, geom) == labels[key],
                       f"{key}: BPB volume label preserved across guest writes")
            if geom["kind"] == 32:
                info = fs_info(path, geom)
                res.expect(info["free"] == info["real"],
                           f"{key}: FSInfo free count written back exactly "
                           f"({info['free']} vs real {info['real']})")
                res.expect(info["next"] >= 2 or info["real"] == 0,
                           f"{key}: FSInfo next-free is a real hint ({info['next']})")
    finally:
        if os.environ.get("KEEP_WORK"):
            print(f"work dir kept: {work}")
        else:
            shutil.rmtree(work, ignore_errors=True)

    log = os.path.join(BUILD, "fs-fat-write.log")
    with open(log, "w") as f:
        f.write("FerrumOS FAT12/FAT16/FAT32 write gate\n")
        for n in res.notes:
            f.write(n + "\n")
        f.write("RESULT: FAIL\n" if res.failures else "RESULT: PASS\n")
    print(f"\n== FAT write: {res.passed} checks, {len(res.failures)} failure(s); "
          f"log: {log}")
    for fail in res.failures:
        print("  FAIL", fail)
    if res.failures:
        print(f"\nFAT write: FAIL ({len(res.failures)} failure(s))")
        return 1
    print("\nFAT write: PASS (FAT12/FAT16/FAT32 create/write/append/truncate/"
          "LFN/rename/mkdir/rmdir/unlink/ENOSPC, remount persistence, "
          "host fsck.vfat/mdir/mtype)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
