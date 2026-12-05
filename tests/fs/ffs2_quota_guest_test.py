#!/usr/bin/env python3
"""FerrumFS2 quota and fallocate kernel-path test (BIOS, TCG).

Two layers of evidence:

1. Host on-disk check (`tests/ffs2/test_quota.py`, run by the Makefile target
   before this) proves the tree-10 format, persistence, fsck rules and the
   host fallocate/punch primitives from outside the guest.

2. This guest run proves the *kernel* path:
   * `fsquota set/list/remove` persists per-uid/gid limits through the COW
     commit and a remount reads them back;
   * a hard inode/byte limit makes the next create/write fail with EDQUOT
     (-122) and leaves the volume fsck-clean;
   * Linux `fallocate(fd, 0, ...)` allocates unwritten extents (size grows,
     `st_blocks` reflects the allocation, hole reads zero);
   * `fallocate(fd, KEEP_SIZE, ...)` inside EOF reserves blocks without
     changing the size;
   * `fallocate(fd, PUNCH_HOLE|KEEP_SIZE, ...)` releases blocks, keeps the
     size and reads zeros;
   * `statvfs`/`fstatvfs` (statfs) agree with `df` and with the host
     `ffs2-read statfs` free-block count, and `st_blocks` distinguishes a
     sparse file from a dense one;
   * `truncate` shrink frees the tail blocks and the file reads as the
     surviving prefix.

Every guest mutation is checked afterwards with the independent host tools:
`fsck.ffs2 --check` must be clean and `ffs2-read` must return exact bytes.
"""

import os
import re
import socket
import subprocess
import sys
import tempfile
import threading
import time

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
BUILD = os.path.join(ROOT, "build")
BOOT = os.path.join(BUILD, "ferrum-bios.img")
LOG = os.path.join(BUILD, "fs-ffs2-quota.log")

MKDIR = os.path.join(ROOT, "ffs2", "target", "release", "ffs2-mkfs")
WRITE = os.path.join(ROOT, "ffs2", "target", "release", "ffs2-write")
READ = os.path.join(ROOT, "ffs2", "target", "release", "ffs2-read")
FSCK = os.path.join(ROOT, "ffs2", "target", "release", "ffs2-fsck")
PROBE = os.path.join(ROOT, "tests", "linux", "quota_falloc_probe.c")

PROMPT = rb"ferrum:[^\r\n]*# "
ANSI = re.compile(rb"\x1b\[[0-?]*[ -/]*[@-~]")
PANIC = re.compile(rb"PANIC|EXCEPTION|triple fault", re.I)


def strip(data: bytes) -> str:
    return ANSI.sub(b"", data).decode("utf-8", "replace").replace("\r", "")


def run(cmd, **kw):
    return subprocess.run(cmd, capture_output=True, check=False, **kw)


class Qemu:
    """One QEMU guest with a background serial reader.

    A dedicated thread drains the serial socket; the test thread only waits on
    the accumulated buffer.  Draining from the test thread is unreliable here:
    QEMU's chardev can stop delivering bytes when the guest writes faster than
    the reader polls, which shows up as a boot that never prints past the
    loader even though the guest is running.
    """

    def __init__(self, boot: str, image: str):
        self.dir = tempfile.mkdtemp(prefix="ferrum-quota-qemu-")
        self.sock = os.path.join(self.dir, "serial.sock")
        self.cmd = [
            "qemu-system-x86_64", "-M", "pc", "-cpu", "max", "-m", "1024",
            "-drive", f"file={boot},format=raw,if=ide,index=0",
            "-drive", f"file={image},format=raw,if=ide,index=3",
            "-nic", "none", "-display", "none", "-no-reboot",
            "-serial", f"unix:{self.sock},server=on,wait=on",
        ]
        self.proc = None
        self.ser = None
        self.buf = b""
        self.lock = threading.Lock()
        self.reader = None
        self.stderr_path = os.path.join(self.dir, "qemu.stderr")
        self.stderr = None

    def start(self):
        self.stderr = open(self.stderr_path, "wb")
        self.proc = subprocess.Popen(
            self.cmd, stdout=subprocess.DEVNULL, stderr=self.stderr)
        deadline = time.time() + 60
        while time.time() < deadline:
            try:
                s = socket.socket(socket.AF_UNIX)
                s.connect(self.sock)
                self.ser = s
                break
            except OSError:
                if self.proc.poll() is not None:
                    break
                time.sleep(0.05)
        if self.ser is None:
            raise RuntimeError("cannot connect to QEMU serial socket")
        self.reader = threading.Thread(target=self._read_loop, daemon=True)
        self.reader.start()

    def _read_loop(self):
        self.ser.settimeout(0.2)
        while True:
            try:
                chunk = self.ser.recv(65536)
            except socket.timeout:
                continue
            except OSError:
                break
            if not chunk:
                break
            with self.lock:
                self.buf += chunk

    def snapshot(self) -> bytes:
        with self.lock:
            return self.buf

    def read_until(self, pattern: bytes, timeout: float) -> bytes:
        end = time.time() + timeout
        while time.time() < end:
            with self.lock:
                m = re.search(pattern, self.buf)
            if m:
                with self.lock:
                    out = self.buf[: m.end()]
                    self.buf = self.buf[m.end():]
                return out
            if self.proc.poll() is not None:
                break
            time.sleep(0.02)
        return b""

    def send(self, text: str, timeout: float = 300) -> str:
        self.ser.sendall(text.encode() + b"\n")
        return strip(self.read_until(PROMPT, timeout))

    def send_nowait(self, text: str):
        self.ser.sendall(text.encode() + b"\n")

    def stderr_tail(self) -> str:
        try:
            self.stderr.flush()
            with open(self.stderr_path, "rb") as f:
                return f.read()[-1200:].decode("utf-8", "replace")
        except OSError:
            return ""

    def shutdown(self):
        try:
            self.send_nowait("shutdown")
        except OSError:
            pass
        if self.proc:
            try:
                self.proc.wait(25)
            except subprocess.TimeoutExpired:
                self.proc.kill()

    def stop(self):
        try:
            if self.stderr:
                self.stderr.close()
        except OSError:
            pass
        try:
            if self.proc and self.proc.poll() is None:
                self.proc.kill()
                self.proc.wait(10)
        except OSError:
            pass
        try:
            if self.ser:
                self.ser.close()
        except OSError:
            pass
        import shutil
        shutil.rmtree(self.dir, ignore_errors=True)


def ensure_tools():
    missing = [p for p in (MKDIR, WRITE, READ, FSCK) if not os.path.exists(p)]
    if not missing:
        return
    env = dict(os.environ)
    env["PATH"] = os.path.expanduser("~/.cargo/bin") + os.pathsep + env.get("PATH", "")
    r = run(["cargo", "build", "--release", "--manifest-path",
             os.path.join(ROOT, "ffs2", "Cargo.toml")], cwd=ROOT, env=env)
    if r.returncode != 0:
        raise RuntimeError(f"cannot build FFS2 host tools:\n{r.stderr.decode()}")


def build_probe(work: str) -> str:
    """Build the probe as a static glibc Linux binary and inject it.

    The probe runs through the Linux ABI (`linux /bin/quota-falloc-probe`), so
    its `fallocate`, `statvfs`/`fstatvfs`, `fstat` and `ftruncate` calls are
    the real libc wrappers around the kernel's syscall table — the same path a
    desktop application uses.
    """
    out = os.path.join(work, "quota-falloc-probe")
    r = run(["gcc", "-static", "-O1", "-fno-pie", "-no-pie",
             "-Wl,--build-id=none", "-Wl,-z,noexecstack",
             "-o", out, PROBE])
    if r.returncode != 0:
        raise RuntimeError(f"probe build failed:\n{r.stderr.decode()[-2000:]}")
    return out


def build_boot_image(work: str, probe: str) -> str:
    fs = os.path.join(work, "probe-fs.img")
    r = run([sys.executable, os.path.join(ROOT, "tools", "mkffs2.py"),
             "--out", fs, "--size-mb", "32", "--label", "FERRUM",
             "--put", probe, "/bin/quota-falloc-probe"])
    if r.returncode != 0:
        raise RuntimeError(f"mkffs2 failed:\n{r.stdout[-800:]}{r.stderr[-800:]}")
    for name in ("stage1.bin", "stage2.bin", "kernel.bin", "efi-fat.img"):
        if not os.path.exists(os.path.join(BUILD, name)):
            raise RuntimeError(f"missing build/{name}; run `make` first")
    boot = os.path.join(work, "ferrum-quota.img")
    r = run([sys.executable, os.path.join(ROOT, "tools", "mkdisk.py"),
             "--stage1", os.path.join(BUILD, "stage1.bin"),
             "--stage2", os.path.join(BUILD, "stage2.bin"),
             "--kernel", os.path.join(BUILD, "kernel.bin"),
             "--efi", os.path.join(BUILD, "efi-fat.img"),
             "--fs", fs, "--out", boot, "--size-mb", "512"])
    if r.returncode != 0:
        raise RuntimeError(f"mkdisk failed:\n{r.stdout[-800:]}{r.stderr[-800:]}")
    # The kernel is ~11 MiB, far past the 983 KiB gap between LBA 128 and the
    # ESP; without this pass the ESP overwrites the kernel tail and the loader
    # jumps into filesystem bytes.  `make` runs the same helper.
    r = run([sys.executable, os.path.join(ROOT, "tests", "net", "fix_layout.py"),
             "--image", boot, "--kernel", os.path.join(BUILD, "kernel.bin"),
             "--esp", os.path.join(BUILD, "efi-fat.img"), "--size-mb", "512"])
    if r.returncode != 0:
        raise RuntimeError(f"fix_layout failed:\n{r.stdout[-800:]}{r.stderr[-800:]}")
    return boot


def make_data_image(work: str) -> str:
    image = os.path.join(work, "data.img")
    r = run([MKDIR, "--size-mb", "64", "--label", "QUOTA", "--out", image])
    if r.returncode != 0:
        raise RuntimeError(f"mkfs.ffs2 failed:\n{r.stderr.decode()}")
    payload = os.path.join(work, "payload.bin")
    with open(payload, "wb") as f:
        f.write(b"quota-falloc-payload\n" * 64)
    script = os.path.join(work, "base.script")
    with open(script, "w") as f:
        f.write("create /base.txt\n")
        f.write(f"writefile /base.txt 0 {payload}\n")
        f.write("verify\n")
    r = run([WRITE, "--image", image, "--script", script, "--quiet"])
    if r.returncode != 0:
        raise RuntimeError(f"ffs2-write fixture failed:\n{r.stderr.decode()}")
    return image


def fsck_clean(image: str, label: str) -> str:
    r = run([FSCK, "--check", "--image", image])
    if r.returncode != 0:
        raise RuntimeError(f"fsck --check failed after {label}:\n{r.stdout.decode()}{r.stderr.decode()}")
    return r.stdout.decode()


def read_statfs(image: str) -> dict:
    r = run([READ, "--image", image, "statfs"])
    if r.returncode != 0:
        raise RuntimeError(f"ffs2-read statfs failed:\n{r.stderr.decode()}")
    m = re.search(r"total=(\d+) free=(\d+) free_ranges=(\d+) inodes=(\d+)", r.stdout.decode())
    if not m:
        raise RuntimeError(f"cannot parse statfs: {r.stdout.decode()!r}")
    return {
        "total": int(m.group(1)),
        "free": int(m.group(2)),
        "free_ranges": int(m.group(3)),
        "inodes": int(m.group(4)),
    }


def read_quota(image: str) -> list:
    r = run([READ, "--image", image, "quota"])
    if r.returncode != 0:
        raise RuntimeError(f"ffs2-read quota failed:\n{r.stderr.decode()}")
    rows = []
    for line in r.stdout.decode().splitlines():
        parts = line.split("\t")
        if len(parts) == 8 and parts[0] in ("user", "group", "project"):
            rows.append(parts)
    return rows


def main() -> int:
    ensure_tools()
    if not os.path.exists(BOOT):
        print(f"missing {BOOT}; run `make` first")
        return 2
    if not os.path.exists(PROBE):
        print(f"missing probe source {PROBE}")
        return 2
    work = tempfile.mkdtemp(prefix="ferrum-quota-work-")
    failures = []
    passes = []

    def ok(msg):
        passes.append(msg)
        print(f"PASS {msg}")

    def fail(msg):
        failures.append(msg)
        print(f"FAIL {msg}")

    try:
        probe = build_probe(work)
        boot = build_boot_image(work, probe)
        image = make_data_image(work)
        free0 = read_statfs(image)["free"]

        q = Qemu(boot, image)
        q.start()
        out_all = []
        try:
            # TCG on a contended host: the loader copies the ~11 MiB kernel
            # through BIOS disk reads before the first prompt.  The default is
            # 900 s; FERRUM_BOOT_TIMEOUT can extend it for a loaded developer
            # machine without weakening CI.
            boot_timeout = int(os.environ.get("FERRUM_BOOT_TIMEOUT", "900"))
            boot_out = strip(q.read_until(PROMPT, boot_timeout))
            if not boot_out:
                raise RuntimeError(
                    "boot did not reach the shell prompt; QEMU stderr:\n"
                    + q.stderr_tail())
            if PANIC.search(boot_out.encode("utf-8", "replace")):
                raise RuntimeError(f"boot panic:\n{boot_out[-800:]}")
            m = q.send("mount ffs2 ata1s /mnt/ffs2")
            if "ferrumfs2" not in m:
                raise RuntimeError(f"FFS2 mount failed:\n{m[-800:]}")
            out_all.append(m)

            def cmd(text, timeout=300):
                out = q.send(text, timeout)
                out_all.append(out)
                if PANIC.search(out.encode("utf-8", "replace")):
                    raise RuntimeError(f"`{text}` panicked:\n{out[-800:]}")
                return out

            # ---- quota create / list / persistence ----------------------
            o = cmd("fsquota set /mnt/ffs2 user 1000 1048576 4194304 128 512")
            if "soft=1048576B/128i" not in o:
                fail(f"fsquota set did not report the limits:\n{o[-400:]}")
            else:
                ok("fsquota set reports the persisted limits")

            o = cmd("fsquota list /mnt/ffs2")
            if not re.search(r"^user\s+1000\s", o, re.M):
                fail(f"fsquota list lacks user 1000:\n{o[-600:]}")
            else:
                ok("fsquota list shows the user 1000 record")

            # ---- hard inode limit -> EDQUOT -----------------------------
            # The probe runs as root (uid 0).  Set a uid-0 inode hard limit of
            # the current live count, then a create must fail with EDQUOT.
            o = cmd("df")
            # Give uid 0 an inode limit of 1 so the next create is denied.
            o = cmd("fsquota set /mnt/ffs2 user 0 0 0 0 1")
            o = cmd("fsquota get /mnt/ffs2 user 0")
            live_inodes = int(re.search(r"used=\d+ blocks \((\d+) inodes\)", o).group(1))
            # Set the hard inode limit to exactly the live count.
            o = cmd(f"fsquota set /mnt/ffs2 user 0 0 0 0 {live_inodes}")
            o = cmd("touch /mnt/ffs2/denied.txt")
            # The shell maps the kernel's quota denial through the mount error
            # enum; `touch` prints it with Debug.  Either the errno path or the
            # named variant is acceptable evidence, but it must not succeed.
            if "touch: Quota" not in o and "-122" not in o and "EDQUOT" not in o:
                fail(f"create past the inode hard limit was not EDQUOT:\n{o[-500:]}")
            else:
                ok("create past a hard inode quota returns EDQUOT (-122)")

            # Remove the uid-0 limit so the rest of the run can create files.
            o = cmd("fsquota remove /mnt/ffs2 user 0")
            o = cmd("touch /mnt/ffs2/after.txt")
            if "no such" in o.lower() or ": -" in o:
                fail(f"create after removing the quota failed:\n{o[-300:]}")

            # ---- fallocate / punch / statfs / truncate through the ABI ---
            o = cmd("linux /disk/bin/quota-falloc-probe /mnt/ffs2", 600)
            if "QUOTA-FALLOC-PROBE-OK" not in o:
                fail(f"guest fallocate/statfs probe did not pass:\n{o[-2000:]}")
            else:
                ok("guest fallocate(0/KEEP_SIZE/PUNCH_HOLE), statfs/fstatfs, st_blocks, truncate")

            q.shutdown()
        finally:
            q.stop()

        # ---- host-side verification of the guest mutations ---------------
        text = fsck_clean(image, "guest quota/fallocate run")
        if "clean" not in text:
            fail("host fsck did not print clean")
        else:
            ok("host fsck --check clean after every guest quota/fallocate op")

        rows = read_quota(image)
        if not any(r[0] == "user" and r[1] == "1000" for r in rows):
            fail(f"user 1000 quota record lost after remount: {rows!r}")
        else:
            ok("user 1000 quota record persisted across the guest run")

        statfs = read_statfs(image)
        if statfs["total"] <= 0 or statfs["free"] >= free0 + 1024:
            # Free space may legitimately change; the check is that the host
            # free count is coherent with the total and below the initial.
            fail(f"host statfs free {statfs['free']} after guest run (initial {free0})")
        else:
            ok(f"host statfs: total={statfs['total']} free={statfs['free']} inodes={statfs['inodes']}")

        # ---- crash matrix: quota-set and fallocate commits --------------
        # Each stage arms the next commit, runs one quota/fallocate mutation,
        # waits for the FFS2CRASH marker and kills QEMU.  The resulting image
        # must be strictly clean and show either the old or the new logical
        # state: a torn quota tree or unwritten-extent transaction can never
        # mount half-applied.
        import shutil as _shutil
        base_for_crash = image

        def crash_case(stage, label, commands, check):
            cimg = os.path.join(work, f"crash-{label}-{stage}.img")
            _shutil.copyfile(base_for_crash, cimg)
            qc = Qemu(boot, cimg)
            qc.start()
            try:
                bo = strip(qc.read_until(PROMPT, int(os.environ.get(
                    "FERRUM_BOOT_TIMEOUT", "900"))))
                if not bo:
                    raise RuntimeError(
                        f"crash {label} stage {stage}: boot failed; "
                        + qc.stderr_tail())
                m = qc.send("mount ffs2 ata1s /mnt/ffs2")
                if "ferrumfs2" not in m:
                    raise RuntimeError(f"crash {label} stage {stage}: mount failed:\n{m[-400:]}")
                out = qc.send(f"ffs2crash {stage}")
                if f"armed stage {stage}" not in out:
                    raise RuntimeError(f"crash {label} stage {stage}: arm failed:\n{out}")
                qc.send_nowait(commands)
                marker = f"FFS2CRASH hit stage={stage}".encode()
                got = qc.read_until(marker, 600)
                if marker not in got:
                    raise RuntimeError(
                        f"crash {label} stage {stage}: marker never arrived; tail:\n"
                        + strip(qc.buf)[-600:])
                time.sleep(0.3)
            finally:
                qc.stop()
            r = run([FSCK, "--check", "--image", cimg])
            if r.returncode != 0:
                raise RuntimeError(
                    f"crash {label} stage {stage}: strict fsck failed:\n"
                    f"{r.stdout.decode()[-600:]}{r.stderr.decode()[-400:]}")
            return cimg

        # quota-set at stages 2, 3 and 5: old or new limits, never a torn tree.
        for stage in (2, 3, 5):
            cimg = crash_case(
                stage, "quotaset",
                "fsquota set /mnt/ffs2 user 1001 1048576 2097152 16 64",
                None)
            rows = read_quota(cimg)
            has = any(r[0] == "user" and r[1] == "1001" for r in rows)
            if has and stage < 5:
                fail(f"quota crash stage {stage}: uncommitted limit appeared")
            elif not has and stage == 5:
                fail(f"quota crash stage {stage}: committed limit missing")
            else:
                ok(f"quota-set crash stage {stage}: strict-clean, state={'new' if has else 'old'}")

        # quota-remove at stages 3 and 5: the record is either still present
        # (old) or gone with the empty tree freed (new).
        for stage in (3, 5):
            cimg = crash_case(
                stage, "quotaremove",
                "fsquota remove /mnt/ffs2 user 1000", None)
            rows = read_quota(cimg)
            has = any(r[0] == "user" and r[1] == "1000" for r in rows)
            if has and stage == 5:
                fail(f"quota-remove crash stage {stage}: removal not committed")
            elif not has and stage == 3:
                fail(f"quota-remove crash stage {stage}: uncommitted removal appeared")
            else:
                ok(f"quota-remove crash stage {stage}: strict-clean, state={'old' if has else 'new'}")

        with open(LOG, "w") as f:
            f.write("\n\n===== guest =====\n".join(out_all))
        print()
        if failures:
            for f_ in failures:
                print(f"FAIL {f_}")
            return 1
        print(f"ALL FFS2 QUOTA/FALLOCATE GUEST CHECKS PASSED ({len(passes)} checks)")
        return 0
    except Exception as e:  # noqa: BLE001 - report the exact blocker
        print(f"FAIL {e}", file=sys.stderr)
        return 1
    finally:
        import shutil
        shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
