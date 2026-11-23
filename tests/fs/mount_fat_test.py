#!/usr/bin/env python3
"""Multi-filesystem test: mount table, second FFS2, FAT32 read/write.

Builds a temporary BIOS disk whose FerrumFS2 partition is seeded with a native
mount syscall probe, attaches a second FerrumFS2 image (secondary IDE master)
and a host-created FAT32 image (secondary IDE slave), then drives the shell
over the serial console.  The guest:

  * auto-mounts /disk (FerrumFS2) and /esp (FAT32, read-only),
  * mounts the second FerrumFS2 at /mnt/fs2, writes a file and a subdirectory,
  * rejects mounting the same volume twice (EBUSY),
  * mounts the FAT32 image read/write, reads 8.3/LFN files, creates a file,
    a long-named file and a directory,
  * proves umount reports EBUSY for non-empty mounts,
  * runs a native program that exercises SYS_MOUNT/SYS_UMOUNT/SYS_MOUNTS,
    EROFS, duplicate rejection and mount-point rollback,
  * reboots and reads every persisted file back.

Afterwards the FAT image must pass `fsck.vfat -n`, `mdir`/`mtype` must show the
guest-created files, and ffs2-read must extract the FerrumFS2 files.  Evidence is written to build/fs-mount-fat.log.
"""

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
BIOS_IMAGE = os.path.join(BUILD, "ferrum-bios.img")
KERNEL = os.path.join(BUILD, "kernel.bin")
STAGE1 = os.path.join(BUILD, "stage1.bin")
STAGE2 = os.path.join(BUILD, "stage2.bin")
ESP = os.path.join(BUILD, "efi-fat.img")
FFS2_MKFS = os.path.join(ROOT, "ffs2", "target", "release", "ffs2-mkfs")
FFS2_WRITE = os.path.join(ROOT, "ffs2", "target", "release", "ffs2-write")
FFS2_READ = os.path.join(ROOT, "ffs2", "target", "release", "ffs2-read")
TEST_SRC = os.path.join(HERE, "mount_syscall.rs")
LOG = os.path.join(BUILD, "fs-mount-fat.log")
PROMPT = rb"ferrum:[^\r\n]*# "

ANSI = re.compile(rb"\x1b\[[0-?]*[ -/]*[@-~]")

FAT_HELLO = b"fat32 read ok\n"
FAT_LONG = b"long name ok\n"
FAT_INNER = b"inner ok\n"
FAT_NEW = b"fat-new-file\n"
FAT_LONG_NEW = b"lfn-created\n"
FAT_NESTED = b"nested-fat\n"
FS2_PERSIST = b"fs2-across-reboot\n"
FS2_NESTED = b"nested-across-reboot\n"


def strip(data: bytes) -> str:
    return ANSI.sub(b"", data).decode("utf-8", "replace").replace("\r", "")


def run(cmd, **kw):
    return subprocess.run(cmd, capture_output=True, text=True, check=False, **kw)


def sparse_copy(src: str, dst: str) -> None:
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


def build_disk(fs_image: str, out: str) -> None:
    for path in (KERNEL, STAGE1, STAGE2, ESP):
        if not os.path.exists(path):
            raise RuntimeError(f"missing {path}; run `make` first")
    r = run(
        [
            sys.executable,
            os.path.join(ROOT, "tools", "mkdisk.py"),
            "--stage1", STAGE1, "--stage2", STAGE2, "--kernel", KERNEL,
            "--efi", ESP, "--fs", fs_image, "--out", out, "--size-mb", "512",
        ]
    )
    if r.returncode != 0:
        raise RuntimeError(f"mkdisk failed:\n{r.stdout}{r.stderr}")
    r = run(
        [
            sys.executable,
            os.path.join(ROOT, "tests", "net", "fix_layout.py"),
            "--image", out, "--kernel", KERNEL, "--esp", ESP,
            "--size-mb", "512",
        ]
    )
    if r.returncode != 0:
        raise RuntimeError(f"fix_layout failed:\n{r.stdout}{r.stderr}")


def build_probe(workdir: str) -> str:
    rustc = os.environ.get("RUSTC") or shutil.which("rustc")
    if not rustc:
        candidate = os.path.expanduser("~/.cargo/bin/rustc")
        if os.path.exists(candidate):
            rustc = candidate
    if not rustc:
        raise RuntimeError("rustc not found")
    ld = os.path.join(ROOT, "user", "user.ld")
    out = os.path.join(workdir, "mount_syscall.elf")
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
        "-o", out, TEST_SRC,
    ]
    r = run(cmd)
    if r.returncode != 0:
        raise RuntimeError(f"mount_syscall build failed:\n{r.stderr}")
    v = run([os.path.join(ROOT, "user", "validate.sh"), out])
    if v.returncode != 0:
        raise RuntimeError(f"mount_syscall validation failed:\n{v.stdout}{v.stderr}")
    return out


def make_fat_image(path: str, workdir: str, prefix: str = "payload") -> None:
    if os.path.exists(path):
        os.unlink(path)
    with open(path, "wb") as f:
        f.truncate(64 * 1024 * 1024)
    r = run(["mkfs.vfat", "-F", "32", "-n", "FERRUMFAT", path])
    if r.returncode != 0:
        raise RuntimeError(f"mkfs.vfat failed: {r.stderr}")
    r = run(["mmd", "-i", path, "::/SUBDIR"])
    if r.returncode != 0:
        raise RuntimeError(f"mmd failed: {r.stderr}")
    files = {
        "HELLO.TXT": FAT_HELLO,
        "Long File Name 2026.txt": FAT_LONG,
        "SUBDIR/INNER.TXT": FAT_INNER,
    }
    for guest, data in files.items():
        host = os.path.join(workdir, prefix + "-" + guest.replace("/", "_").replace(" ", "_"))
        with open(host, "wb") as f:
            f.write(data)
        r = run(["mcopy", "-o", "-i", path, host, "::/" + guest])
        if r.returncode != 0:
            raise RuntimeError(f"mcopy {guest} failed: {r.stderr}")


class Qemu:
    def __init__(self, boot_image: str, fs2: str, fat: str, fat_ro: str):
        self.dir = tempfile.mkdtemp(prefix="ferrum-mount-")
        self.sock = os.path.join(self.dir, "serial.sock")
        self.proc = None
        self.ser = None
        self.buf = b""
        self.cmd = [
            "qemu-system-x86_64", "-M", "pc", "-cpu", "max", "-m", "1024",
            "-drive", f"file={boot_image},format=raw,if=ide,index=0",
            "-drive", f"file={fat_ro},format=raw,if=ide,index=1",
            "-drive", f"file={fs2},format=raw,if=ide,index=2",
            "-drive", f"file={fat},format=raw,if=ide,index=3",
            "-nic", "none", "-display", "none", "-no-reboot",
            "-serial", f"unix:{self.sock},server=on,wait=on",
        ]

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
                time.sleep(0.05)
        raise RuntimeError("cannot connect to the QEMU serial socket")

    def _pump(self):
        try:
            data = self.ser.recv(1024 * 1024)
            if data:
                self.buf += data
        except socket.timeout:
            pass

    def read_until(self, pattern, timeout=60.0):
        end = time.time() + timeout
        while time.time() < end:
            m = re.search(pattern, self.buf)
            if m:
                out = self.buf[: m.end()]
                self.buf = self.buf[m.end():]
                return out
            self._pump()
        return b""

    def send(self, text: str, timeout=60.0):
        self.ser.sendall(text.encode() + b"\n")
        return self.read_until(PROMPT, timeout)

    def shutdown(self):
        try:
            self.ser.sendall(b"shutdown\n")
        except OSError:
            pass
        deadline = time.time() + 30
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


def host_verify(fat: str, fs2: str, workdir: str, notes, failures):
    fsck = run(["fsck.vfat", "-n", fat])
    notes.append(f"fsck.vfat -n rc={fsck.returncode}: {fsck.stdout.strip().splitlines()[-1] if fsck.stdout.strip() else ''}")
    if fsck.returncode != 0:
        failures.append(f"fsck.vfat rejected the guest-written image:\n{fsck.stdout}{fsck.stderr}")
    md = run(["mdir", "-i", fat, "::/"])
    if md.returncode != 0 or "NEW" not in md.stdout or "NEWDIR" not in md.stdout:
        failures.append(f"mdir did not show NEW.TXT/NEWDIR:\n{md.stdout}{md.stderr}")
    mt = run(["mtype", "-i", fat, "::/NEW.TXT"])
    if mt.returncode != 0 or mt.stdout.strip().encode() != FAT_NEW.strip():
        failures.append(f"mtype NEW.TXT mismatch: {mt.stdout!r}")
    mt = run(["mtype", "-i", fat, "::/ThisIsAVeryLongFileName.txt"])
    if mt.returncode != 0 or mt.stdout.strip().encode() != FAT_LONG_NEW.strip():
        failures.append(f"mtype long LFN mismatch: {mt.stdout!r}")
    md = run(["mdir", "-i", fat, "::/NEWDIR"])
    if md.returncode != 0 or "INNER2" not in md.stdout:
        failures.append(f"mdir NEWDIR did not show INNER2.TXT:\n{md.stdout}{md.stderr}")

    for guest, want in (("/persist.txt", FS2_PERSIST), ("/persistdir/nested.txt", FS2_NESTED)):
        r = run([FFS2_READ, "--image", fs2, "cat", guest])
        if r.returncode != 0:
            failures.append(f"ffs2-read cat {guest} failed: {r.stderr.strip()}")
            continue
        # run() is text-mode; compare the exact bytes.
        got = r.stdout.encode() if isinstance(r.stdout, str) else r.stdout
        if got != want:
            failures.append(f"ffs2-read {guest} mismatch: {got!r} != {want!r}")


def main() -> int:
    for path in (BIOS_IMAGE, KERNEL, FFS2_MKFS, FFS2_WRITE, FFS2_READ):
        if not os.path.exists(path):
            print(f"missing {path}; run `make` and `make ffs2-tools`")
            return 2
    for tool in ("mkfs.vfat", "mcopy", "mdir", "mtype", "fsck.vfat"):
        if shutil.which(tool) is None:
            print(f"missing host tool {tool}")
            return 2

    workdir = tempfile.mkdtemp(prefix="ferrum-mount-work-")
    notes = []
    failures = []
    try:
        probe = build_probe(workdir)
        boot_image = os.path.join(workdir, "disk.img")
        seed_fs = os.path.join(workdir, "seed-ffs2.img")
        fs2 = os.path.join(workdir, "fs2.img")
        fat = os.path.join(workdir, "fat.img")
        fat_ro = os.path.join(workdir, "fat-ro.img")

        r = run([FFS2_MKFS, "--size-mb", "384", "--label", "FERRUM",
                 "--out", seed_fs])
        if r.returncode != 0:
            raise RuntimeError(f"mkfs.ffs2 failed: {r.stdout}{r.stderr}")
        seed_host = os.path.join(workdir, "host-seed.txt")
        with open(seed_host, "wb") as f:
            f.write(b"host-seeded-ffs2\n")
        script = "mkdir /bin\nmkdir /host\n"
        for host, guest in ((probe, "/bin/mount_syscall"), (seed_host, "/host/seed.txt")):
            mode = "0755" if guest.endswith("mount_syscall") else "0644"
            script += f"create {guest} {mode}\n"
            script += f"writefile {guest} 0 {host}\n"
        r = run([FFS2_WRITE, "--image", seed_fs, "--quiet"], input=script)
        if r.returncode != 0:
            raise RuntimeError(f"ffs2-write seeding failed: {r.stdout}{r.stderr}")
        build_disk(seed_fs, boot_image)
        notes.append("built a temporary 512 MiB BIOS image around a seeded 384 MiB FerrumFS2")

        r = run([FFS2_MKFS, "--size-mb", "64", "--label", "FFS2SEC",
                 "--out", fs2])
        if r.returncode != 0:
            raise RuntimeError(f"mkfs.ffs2 second volume failed: {r.stdout}{r.stderr}")
        # mkfs seeds hello.txt/data.bin/sub for the FFS2 read tests.  The
        # mount-syscall probe mounts this volume's root and expects to be able
        # to unmount it after removing its own proof file, so clear the seeds.
        r = run([FFS2_WRITE, "--image", fs2, "--quiet"],
                input="unlink /hello.txt\nunlink /data.bin\nrmdir /sub\n")
        if r.returncode != 0:
            raise RuntimeError(f"clearing second FFS2 root failed: {r.stdout}{r.stderr}")
        make_fat_image(fat, workdir)
        make_fat_image(fat_ro, workdir, "ro")
        notes.append("host FAT32 images: rw with HELLO/LFN/SUBDIR, ro for the syscall probe")

        # ---------------- boot 1: mount, write, native syscall probe ------
        q = Qemu(boot_image, fs2, fat, fat_ro)
        try:
            q.start()
            boot = strip(q.read_until(PROMPT, 180))
            for marker in (
                "FerrumFS2 mounted at /disk",
                "FAT32 mounted read-only at /esp",
            ):
                if marker not in boot:
                    failures.append(f"boot 1 missing marker: {marker!r}")
            notes.append("boot 1: /disk FerrumFS2 + /esp FAT32 auto-mounted")

            def cmd(text, expects, timeout=120):
                out = strip(q.send(text, timeout))
                for exp in expects:
                    if exp not in out:
                        failures.append(f"boot 1 `{text}` missing {exp!r}; got:\n{out[-500:]}")
                return out

            cmd("cat /disk/host/seed.txt", ["host-seeded-ffs2"])
            cmd("cat /etc/motd", ["Welcome to FerrumOS"])
            cmd("write /tmp/tmp-ok.txt temp-memfs-ok", ["write:"])
            cmd("cat /tmp/tmp-ok.txt", ["temp-memfs-ok"])
            for d in ("/mnt", "/mnt/fs2", "/mnt/fat", "/mnt/other"):
                cmd(f"mkdir {d}", ["mkdir:"])
            out = cmd("run /disk/bin/mount_syscall", ["MOUNTTEST OK"], timeout=300)
            notes.append(next((l for l in out.splitlines() if "MOUNTTEST" in l), "MOUNTTEST missing"))
            if "MOUNTTEST OK" not in out:
                notes.append("mount_syscall transcript:\n" + out)
            cmd("mount ata1m /mnt/fs2", ["ferrumfs2"])
            cmd("write /mnt/fs2/persist.txt fs2-across-reboot", ["write:"])
            cmd("mkdir /mnt/fs2/persistdir", ["mkdir:"])
            cmd("write /mnt/fs2/persistdir/nested.txt nested-across-reboot", ["write:"])
            cmd("cat /mnt/fs2/persist.txt", ["fs2-across-reboot"])
            cmd("mount ata1m /mnt/other", ["already mounted"])
            cmd("mount ata1s /mnt/fat", ["fat32"])
            cmd("cat /mnt/fat/HELLO.TXT", ["fat32 read ok"])
            cmd("ls /mnt/fat", ["Long File Name 2026.txt", "SUBDIR/"])
            cmd("cat /mnt/fat/LONGFI~1.TXT", ["long name ok"])
            cmd("cat /mnt/fat/SUBDIR/INNER.TXT", ["inner ok"])
            cmd("write /mnt/fat/NEW.TXT fat-new-file", ["write:"])
            cmd("cat /mnt/fat/NEW.TXT", ["fat-new-file"])
            # FAT32 has no symlink/hard-link representation: both must be
            # rejected without writing an unrecognised directory entry.
            cmd("ln -s /mnt/fat/HELLO.TXT /mnt/fat/LINK.TXT", ["Unsupported"])
            cmd("ln /mnt/fat/HELLO.TXT /mnt/fat/HARD.TXT", ["Unsupported"])
            out = cmd("ls /mnt/fat", [])
            if "LINK.TXT" in out or "HARD.TXT" in out:
                raise RuntimeError("FAT32 link negative created an entry")
            cmd("write /mnt/fat/ThisIsAVeryLongFileName.txt lfn-created", ["write:"])
            cmd("cat /mnt/fat/ThisIsAVeryLongFileName.txt", ["lfn-created"])
            cmd("mkdir /mnt/fat/NEWDIR", ["mkdir:"])
            cmd("write /mnt/fat/NEWDIR/INNER2.TXT nested-fat", ["write:"])
            cmd("cat /mnt/fat/NEWDIR/INNER2.TXT", ["nested-fat"])
            cmd("umount /mnt/fat", ["device busy", "EBUSY"])
            cmd("umount /mnt/fs2", ["device busy", "EBUSY"])
            out = cmd("mounts", ["/dev", "/disk", "/esp", "/mnt/fs2", "/mnt/fat", "/mnt/fat2", "7 mount(s)"])
            notes.append("boot 1 mounts:\n" + "\n".join(
                line for line in out.splitlines() if line.startswith(("/", "MOUNT", "5 mount"))
            ))
            q.shutdown()
        finally:
            q.stop()

        host_verify(fat, fs2, workdir, notes, failures)

        # ---------------- boot 2: read everything back -------------------
        q = Qemu(boot_image, fs2, fat, fat_ro)
        try:
            q.start()
            boot = strip(q.read_until(PROMPT, 180))
            if "FerrumFS2 mounted at /disk" not in boot:
                failures.append("boot 2 did not mount /disk")
            def cmd2(text, expects, timeout=120):
                out = strip(q.send(text, timeout))
                for exp in expects:
                    if exp not in out:
                        failures.append(f"boot 2 `{text}` missing {exp!r}; got:\n{out[-500:]}")
                return out
            for d in ("/mnt", "/mnt/fs2", "/mnt/fat"):
                cmd2(f"mkdir {d}", ["mkdir:"])
            cmd2("mount ata1m /mnt/fs2", ["ferrumfs2"])
            cmd2("cat /mnt/fs2/persist.txt", ["fs2-across-reboot"])
            cmd2("cat /mnt/fs2/persistdir/nested.txt", ["nested-across-reboot"])
            cmd2("mount ata1s /mnt/fat", ["fat32"])
            cmd2("cat /mnt/fat/NEW.TXT", ["fat-new-file"])
            cmd2("cat /mnt/fat/ThisIsAVeryLongFileName.txt", ["lfn-created"])
            cmd2("cat /mnt/fat/NEWDIR/INNER2.TXT", ["nested-fat"])
            out = cmd2("ls /mnt/fat", ["Long File Name 2026.txt", "NEWDIR/"])
            cmd2("mounts", ["6 mount(s)"])
            notes.append("boot 2: all FerrumFS2 and FAT32 files survived reboot")
            q.shutdown()
        finally:
            q.stop()
    finally:
        shutil.rmtree(workdir, ignore_errors=True)

    with open(LOG, "w") as f:
        f.write("FerrumOS multi-filesystem mount + FAT32 test (FFS2)\n")
        for n in notes:
            f.write(f"  {n}\n")
        for fail in failures:
            f.write(f"  FAIL {fail}\n")
        f.write("RESULT: FAIL\n" if failures else "RESULT: PASS\n")

    print("FerrumOS multi-filesystem mount + FAT32 test")
    for n in notes:
        print(f"  {n}")
    if failures:
        for fail in failures:
            print("  FAIL", fail)
        print("  RESULT: FAIL")
        print(f"  log: {LOG}")
        return 1
    print("  PASS /disk + /esp + /mnt/fs2 + /mnt/fat mounted simultaneously")
    print("  PASS FAT32 8.3/LFN read, file/dir create, EBUSY, fsck.vfat clean")
    print("  PASS FerrumFS2 and FAT32 content persisted across reboot")
    print("  RESULT: PASS")
    print(f"  log: {LOG}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
