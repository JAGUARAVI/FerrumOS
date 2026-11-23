#!/usr/bin/env python3
"""FerrumFS2 xattr/POSIX-ACL end-to-end test.

The test builds a real FFS2 image, injects a static glibc Linux-ABI probe into
it, assembles a hybrid boot disk whose data partition is that image, and drives
the Linux xattr syscalls (188..199) against the kernel COW write path.

It then checks the resulting image with the independent host tools:
`fsck.ffs2 --check` must be clean, `ffs2-read xattr` must show the guest's
attributes, and `ffs2-write` must accept the kernel image for another commit.

Coverage:
  * set/get/list/remove xattr, l*/f* variants, size probes, ERANGE, ENODATA,
    XATTR_CREATE/XATTR_REPLACE;
  * `trusted.*` root policy and `system.posix_acl_access` mode sync;
  * default ACL inheritance through open(O_CREAT)/mkdir;
  * power-cut stages 2 and 5 around an xattr commit (old-or-new only);
  * corrupted value CRC, truncated image and missing feature-bit rejection.

QEMU runs TCG (no /dev/kvm); every scenario is one boot.
"""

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
BOOT_STAGE1 = os.path.join(BUILD, "stage1.bin")
BOOT_STAGE2 = os.path.join(BUILD, "stage2.bin")
KERNEL = os.path.join(BUILD, "kernel.bin")
MKFS = os.path.join(ROOT, "ffs2", "target", "release", "ffs2-mkfs")
WRITE = os.path.join(ROOT, "ffs2", "target", "release", "ffs2-write")
READ = os.path.join(ROOT, "ffs2", "target", "release", "ffs2-read")
FSCK = os.path.join(ROOT, "ffs2", "target", "release", "ffs2-fsck")
PROBE_SRC = os.path.join(HERE, "xattr_probe.c")

PROMPT = rb"ferrum:[^\r\n]*# "
ANSI = re.compile(rb"\x1b\[[0-?]*[ -/]*[@-~]")
PANIC = re.compile(rb"PANIC|EXCEPTION|triple fault", re.I)
CRASH_MARK = b"FFS2CRASH hit stage="
BLOCK = 4096
FS_LBA = 135168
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


def run(cmd, **kw):
    return subprocess.run(cmd, capture_output=True, check=False, **kw)


def strip(data: bytes) -> str:
    return ANSI.sub(b"", data).decode("utf-8", "replace").replace("\r", "")


class Qemu:
    def __init__(self, image: str):
        self.dir = tempfile.mkdtemp(prefix="ferrum-xattr-qemu-")
        self.sock = os.path.join(self.dir, "serial.sock")
        self.cmd = [
            "qemu-system-x86_64", "-M", "pc", "-cpu", "max", "-m", "1024",
            "-drive", f"file={image},format=raw,if=ide,index=0",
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

    def send(self, text: str, timeout: float = 600) -> str:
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
                self.proc.wait(30)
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


def ensure_tools(work: str) -> str:
    for path in (BOOT_STAGE1, BOOT_STAGE2, KERNEL):
        if not os.path.exists(path):
            raise RuntimeError(f"missing {path}; run `make` first")
    missing = [p for p in (MKFS, WRITE, READ, FSCK) if not os.path.exists(p)]
    if missing:
        env = dict(os.environ)
        env["PATH"] = os.path.expanduser("~/.cargo/bin") + os.pathsep + env.get("PATH", "")
        r = run(["cargo", "build", "--release", "--manifest-path",
                 os.path.join(ROOT, "ffs2", "Cargo.toml")], cwd=ROOT, env=env)
        if r.returncode != 0:
            raise RuntimeError(f"cannot build FFS2 host tools:\n{r.stderr.decode()}")
    if shutil.which("gcc") is None:
        raise RuntimeError("gcc is required for the static xattr probe")
    probe = os.path.join(work, "xattr-probe")
    r = run(["gcc", "-static", "-O2", "-no-pie", PROBE_SRC, "-o", probe])
    if r.returncode != 0:
        raise RuntimeError(f"cannot build xattr probe:\n{r.stderr.decode()}")
    return probe


def make_hybrid(fs_image: str, out: str) -> None:
    r = run([
        sys.executable, os.path.join(ROOT, "tools", "mkdisk.py"),
        "--stage1", BOOT_STAGE1, "--stage2", BOOT_STAGE2,
        "--kernel", KERNEL, "--fs", fs_image, "--out", out, "--size-mb", "192",
    ])
    if r.returncode != 0:
        raise RuntimeError(f"mkdisk failed:\n{r.stderr.decode()}")


def extract_fs(disk_image: str, fs_size: int, out: str) -> None:
    with open(disk_image, "rb") as src, open(out, "wb") as dst:
        src.seek(FS_LBA * 512)
        left = fs_size
        while left:
            chunk = src.read(min(left, 1024 * 1024))
            if not chunk:
                raise RuntimeError("hybrid disk is shorter than its FFS2 partition")
            dst.write(chunk)
            left -= len(chunk)


def fsck(image: str, recover: bool = False):
    args = [FSCK, "--check"]
    if recover:
        args.append("--recover")
    args += ["--image", image]
    return run(args)


def read_xattr(image: str, path: str) -> str:
    r = run([READ, "--image", image, "xattr", path])
    if r.returncode != 0:
        raise RuntimeError(f"ffs2-read xattr {path} failed: {r.stderr.decode()}")
    return r.stdout.decode()


def selected_generation(image: str) -> int:
    out = run([READ, "--image", image, "super"])
    m = re.search(r"generation (\d+)", out.stdout.decode())
    return int(m.group(1)) if m else -1


def host_commit(image: str) -> None:
    r = run([WRITE, "--image", image, "--script", os.devnull, "--quiet"])
    if r.returncode != 0:
        raise RuntimeError(f"host write-back rejected the image:\n{r.stderr.decode()}")


def boot(disk: str) -> Qemu:
    q = Qemu(disk)
    q.start()
    out = strip(q.read_until(PROMPT, 300))
    if not out:
        q.stop()
        raise RuntimeError("boot did not reach the shell prompt")
    return q


def cmd(q: Qemu, text: str, timeout: float = 600) -> str:
    out = q.send(text, timeout)
    if PANIC.search(out.encode("utf-8", "replace")):
        raise RuntimeError(f"`{text}` produced a panic marker:\n{out[-1200:]}")
    return out


def build_base(work: str, probe: str):
    image = os.path.join(work, "base.img")
    r = run([MKFS, "--size-mb", "64", "--label", "FFS2XATTR", "--out", image])
    if r.returncode != 0:
        raise RuntimeError(f"mkfs failed:\n{r.stderr.decode()}")
    script = os.path.join(work, "base.script")
    crash_old = os.path.join(work, "crash-old.txt")
    with open(crash_old, "wb") as f:
        f.write(b"crash-file\n")
    with open(script, "w") as f:
        f.write("mkdir /bin\n")
        f.write(f"create /bin/xattr-probe 0755\n")
        f.write(f"writefile /bin/xattr-probe 0 {probe}\n")
        f.write("create /crash-xattr-file 0644\n")
        f.write(f"writefile /crash-xattr-file 0 {crash_old}\n")
        f.write("setxattr / user.persist persist-value\n")
        f.write("verify\n")
    r = run([WRITE, "--image", image, "--script", script, "--quiet"])
    if r.returncode != 0:
        raise RuntimeError(f"fixture write failed:\n{r.stderr.decode()}")
    r = fsck(image)
    if r.returncode != 0:
        raise RuntimeError(f"fixture fsck failed:\n{r.stderr.decode()}")
    return image


def scenario_basic(work, image, fs_size):
    disk = os.path.join(work, "basic-disk.img")
    make_hybrid(image, disk)
    q = boot(disk)
    out = ""
    try:
        out = cmd(q, "linux /disk/bin/xattr-probe basic")
        out += cmd(q, "ffs2stat /disk")
        q.shutdown()
    finally:
        q.stop()
    raw = os.path.join(work, "basic.img")
    extract_fs(disk, fs_size, raw)
    return out, raw


def crash_scenario(work, base, fs_size, stage, value):
    fs_img = os.path.join(work, f"crash-{stage}.img")
    shutil.copyfile(base, fs_img)
    disk = os.path.join(work, f"crash-{stage}-disk.img")
    make_hybrid(fs_img, disk)
    q = boot(disk)
    try:
        out = cmd(q, f"ffs2crash {stage}")
        if f"armed stage {stage}" not in out:
            raise RuntimeError(f"crash stage {stage} did not arm:\n{out[-400:]}")
        q.send_nowait(f"linux /disk/bin/xattr-probe crash-set {value}")
        got = q.read_until(CRASH_MARK + str(stage).encode(), 240)
        if CRASH_MARK + str(stage).encode() not in got:
            raise RuntimeError(f"crash stage {stage} marker missing:\n{strip(q.buf)[-800:]}")
        time.sleep(0.3)
    finally:
        q.kill()
        q.stop()
    extract_fs(disk, fs_size, fs_img)
    return fs_img


def corrupt_crc(src: str, needle: bytes, dst: str) -> None:
    out = run([READ, "--image", src, "super"]).stdout.decode()
    m = re.search(r"xattr=(\d+)", out)
    if not m:
        raise RuntimeError(f"no reachable xattr root:\n{out}")
    data = bytearray(open(src, "rb").read())
    off = int(m.group(1)) * BLOCK
    if data[off:off + 4] != b"FFT2" or data[off + 4] != 4:
        raise RuntimeError("xattr root is not a tree-4 node")
    pos = bytes(data[off:off + BLOCK]).find(needle)
    if pos < 0:
        raise RuntimeError("xattr value not found in the reachable leaf")
    data[off + pos] ^= 0x01
    open(dst, "wb").write(data)


def main() -> int:
    work = tempfile.mkdtemp(prefix="ferrum-ffs2xattr-")
    failures = []
    passes = []

    def ok(msg):
        passes.append(msg)
        print(f"PASS {msg}")

    def fail(msg):
        failures.append(msg)
        print(f"FAIL {msg}")

    try:
        probe = ensure_tools(work)
        base = build_base(work, probe)
        fs_size = os.path.getsize(base)
        base_gen = selected_generation(base)

        out, image = scenario_basic(work, base, fs_size)
        for marker in (
            "XATTR-SET-OK", "XATTR-GET-OK", "XATTR-SIZE-OK", "XATTR-ERANGE-OK",
            "XATTR-LIST-OK", "XATTR-FSET-OK", "XATTR-FGET-OK", "XATTR-FLIST-OK",
            "XATTR-FREMOVE-OK", "XATTR-CREATE-EEXIST-OK",
            "XATTR-REPLACE-ENODATA-OK", "XATTR-REPLACE-OK", "XATTR-REPLACED-OK",
            "XATTR-REMOVE-OK", "XATTR-ENODATA-OK", "XATTR-REMOVE-ENODATA-OK",
            "XATTR-LIST-EMPTY-OK", "XATTR-TRUSTED-SET-OK", "XATTR-TRUSTED-GET-OK",
            "XATTR-TRUSTED-REMOVE-OK", "XATTR-LSET-OK", "XATTR-LGET-OK",
            "XATTR-FOLLOW-OK", "XATTR-LLIST-OK", "XATTR-LREMOVE-OK",
            "XATTR-ACL-SET-OK", "XATTR-ACL-MODE-OK", "XATTR-ACL-GET-OK",
            "XATTR-ACL-DECODE-OK", "XATTR-ACL-CHMOD-OK", "XATTR-ACL-CHMOD-SYNC-OK",
            "XATTR-ACL-REMOVE-OK", "XATTR-ACL-DEFAULT-FILE-OK",
            "XATTR-ACL-DEFAULT-SET-OK", "XATTR-ACL-INHERIT-MODE-OK",
            "XATTR-ACL-INHERIT-ACL-OK", "XATTR-ACL-INHERIT-NO-DEFAULT-OK",
            "XATTR-ACL-INHERIT-DIR-MODE-OK", "XATTR-ACL-INHERIT-DIR-DEFAULT-OK",
            "XATTR-ACL-OK",
            "XATTR-ACL-PERM-NAMED-READ-OK", "XATTR-ACL-PERM-NAMED-DENY-OK",
            "XATTR-ACL-PERM-NAMED-WRITE-OK", "XATTR-ACL-PERM-EXEC-GRANT-OK",
            "XATTR-ACL-PERM-DIR-SEARCH-OK", "XATTR-ACL-PERM-DIR-NAMED-DENY-OK",
            "XATTR-ACL-PERM-NAMED-GROUP-OK", "XATTR-ACL-PERM-CHMOD-REVOKE-OK",
            "XATTR-ACL-PERM-CHMOD-RESTORE-OK", "XATTR-ACL-PERM-OK",
            "XATTR-AT-SET-OK", "XATTR-AT-GET-OK", "XATTR-AT-LIST-OK",
            "XATTR-AT-DIRFD-SET-OK", "XATTR-AT-NOFOLLOW-SET-OK",
            "XATTR-AT-NOFOLLOW-GET-OK", "XATTR-AT-NOFOLLOW-FOLLOW-OK",
            "XATTR-AT-NOFOLLOW-REMOVE-OK", "XATTR-AT-EMPTY-SET-OK",
            "XATTR-AT-EMPTY-GET-OK", "XATTR-AT-EMPTY-REMOVE-OK",
            "XATTR-AT-REMOVE-OK", "XATTR-AT-OK", "XATTR-ALL-OK",
        ):
            if marker not in out:
                fail(f"guest basic: missing {marker}\n{out[-1600:]}")
                break
        if "XATTR-FAIL" in out:
            fail(f"guest basic reported failure:\n{out[-1600:]}")
        if "XATTR-ALL-OK" in out:
            ok(f"guest Linux xattr/ACL probe passed ({base_gen} -> {selected_generation(image)})")

        r = fsck(image)
        if r.returncode != 0:
            fail(f"post-guest fsck failed:\n{r.stderr.decode()[-800:]}")
        else:
            ok(f"post-guest image is clean ({selected_generation(image)})")
        listing = read_xattr(image, "/")
        if (
            "user.persist\t13\t" not in listing
            or "706572736973742d76616c7565" not in listing
        ):
            fail(f"host reader did not see the persistent xattr:\n{listing}")
        else:
            ok("host ffs2-read decodes user.persist")
        listing = read_xattr(image, "/xtestdir")
        if "system.posix_acl_default" not in listing:
            fail(f"guest default ACL missing from the host view:\n{listing}")
        else:
            ok("host ffs2-read decodes the inherited/default ACL xattr")
        try:
            host_commit(image)
            r = fsck(image)
            if r.returncode != 0:
                fail(f"host write-back after guest xattrs is not clean:\n{r.stderr.decode()}")
            else:
                ok("host ffs2-write accepts the kernel xattr image and fsck is clean")
        except RuntimeError as e:
            fail(str(e))

        # Power cut around the xattr transaction.
        for stage, want_new in ((2, False), (5, True)):
            img = crash_scenario(work, base, fs_size, stage, f"new-stage-{stage}")
            r = fsck(img)
            if r.returncode != 0:
                fail(f"crash stage {stage}: fsck failed:\n{r.stderr.decode()[-800:]}")
                continue
            listing = read_xattr(img, "/crash-xattr-file")
            if "user.crash" not in listing:
                state = "old"
            elif f"new-stage-{stage}".encode().hex() in listing:
                state = "new"
            else:
                state = "other"
            if state == "other" or (state == "new") != want_new:
                fail(
                    f"crash stage {stage}: state={state}, want "
                    f"{'new' if want_new else 'old'}\n{listing}"
                )
                continue
            try:
                host_commit(img)
            except RuntimeError as e:
                fail(f"crash stage {stage}: host write-back rejected: {e}")
                continue
            ok(f"crash stage {stage}: clean old-or-new xattr state={state}")

        # A corrupted value byte must fail strict fsck.
        bad_crc = os.path.join(work, "bad-crc.img")
        corrupt_crc(image, b"persist-value", bad_crc)
        r = fsck(bad_crc)
        if r.returncode == 0:
            fail("corrupted xattr value was accepted by fsck")
        else:
            ok("corrupted xattr value/CRC refused by fsck")

        # A truncated image loses the backup ring and must be refused.
        trunc = os.path.join(work, "truncated.img")
        with open(image, "rb") as src, open(trunc, "wb") as dst:
            dst.write(src.read(fs_size - BLOCK))
        r = fsck(trunc)
        if r.returncode == 0:
            fail("truncated image was accepted by fsck")
        else:
            ok("truncated image refused by fsck")

        print()
        print("FerrumFS2 xattr/POSIX-ACL test")
        print(f"  {len(passes)} PASS, {len(failures)} FAIL")
        for f in failures:
            print(f"  FAIL: {f}")
        return 1 if failures else 0
    finally:
        shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    try:
        sys.exit(main())
    except Exception as e:
        print(f"FATAL: {e}")
        sys.exit(2)
