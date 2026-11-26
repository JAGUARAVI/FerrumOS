#!/usr/bin/env python3
"""255-byte VFS names: a host-created long FFS2 name must list and read exactly.

The bug this gate is built around: FerrumFS2 stores 255-byte names, but the VFS
`Node.name` buffer held 64 bytes (63 usable) and `create_fs_node` silently
copied `min(NAME_MAX - 1, len)` bytes.  A host-created 200-byte name therefore
listed in the guest as its first 63 characters — a name that does not exist on
disk and cannot be opened.

The gate has two halves:

  * a host-side FerrumFS2 fixture with a short name, a 200-'a' name and a
    255-'b' name, mounted as `/disk` in a real guest.  `ls /disk` must print
    both long names **exactly**, and `cat` of each exact path must return the
    file body byte for byte;
  * a native probe (`tests/fs/name_max_probe.rs`) that creates a 200-byte and a
    255-byte component through the ABI, lists them at the v2 stride, requires a
    256-byte create to fail with `ENAMETOOLONG` (-36), and requires the legacy
    80-byte `readdir` stride to fail loudly on that directory instead of
    writing a truncated record.

Runs on BIOS and UEFI.  Evidence is appended to `build/fs-name-max.log`.
One QEMU guest at a time (TCG only on this host).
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
KERNEL = os.path.join(BUILD, "kernel.bin")
STAGE1 = os.path.join(BUILD, "stage1.bin")
STAGE2 = os.path.join(BUILD, "stage2.bin")
ESP = os.path.join(BUILD, "efi-fat.img")
HOSTFS = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
FFS2_MKFS = os.path.join(ROOT, "ffs2", "target", "release", "ffs2-mkfs")
FFS2_READ = os.path.join(ROOT, "ffs2", "target", "release", "ffs2-read")
PROBE_SRC = os.path.join(HERE, "name_max_probe.rs")
LOG = os.path.join(BUILD, "fs-name-max.log")

ANSI = re.compile(rb"\x1b\[[0-?]*[ -/]*[@-~]")
PANIC = re.compile(rb"PANIC|EXCEPTION|triple fault", re.I)
PROMPT = rb"ferrum:/# "

NAME_200 = b"a" * 200 + b".txt"
NAME_255 = b"b" * 255
SHORT = b"short.txt"
BODY_200 = b"name-max-200-byte-name-payload\n"
BODY_255 = b"name-max-255-byte-name-payload\n"
BODY_SHORT = b"name-max-short-payload\n"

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

REQUIRED = [
    "NAMEMAX-OK mkdir",
    "NAMEMAX-OK create-200",
    "NAMEMAX-OK read-200",
    "NAMEMAX-OK create-255",
    "NAMEMAX-OK read-255",
    "NAMEMAX-OK v2-lists-full-length",
    "NAMEMAX-OK v1-refused",
    "NAMEMAX-OK create-256-refused",
    "NAMEMAX-OK disk-shows-host-names",
    "NAMEMAX-RESULT PASS",
]


class Fail(Exception):
    pass


def run(cmd, **kw):
    return subprocess.run(cmd, capture_output=True, text=True, check=False, **kw)


def strip(data: bytes) -> str:
    return ANSI.sub(b"", data).decode("utf-8", "replace").replace("\r", "")


# ---------------------------------------------------------------------------
# Host fixtures
# ---------------------------------------------------------------------------

def build_probe(work: str) -> str:
    env = dict(os.environ)
    env["PATH"] = env.get("HOME", "/root") + "/.cargo/bin:" + env.get("PATH", "")
    out = os.path.join(work, "name_max_probe")
    r = run(["rustc", *RUSTC_COMMON, "-o", out, PROBE_SRC], env=env)
    if r.returncode != 0:
        raise Fail(f"probe build failed:\n{r.stderr[-4000:]}")
    validate = os.path.join(ROOT, "user", "validate.sh")
    v = run([validate, "--mode", "static", out])
    if v.returncode != 0:
        raise Fail(f"probe validation failed:\n{v.stdout[-2000:]}{v.stderr[-2000:]}")
    return out


def build_image(work: str, probe: str) -> str:
    fs = os.path.join(work, "ffs2.img")
    puts = []
    for body, name in ((BODY_SHORT, SHORT), (BODY_200, NAME_200), (BODY_255, NAME_255)):
        # The host file name only needs to be unique; the guest name below is
        # the long one under test.
        host = os.path.join(work, f"src-{len(name)}-{name[:1].decode()}.bin")
        with open(host, "wb") as f:
            f.write(body)
        puts.append((host, "/" + name.decode("ascii", "replace")))
    puts.append((probe, "/bin/namemax"))
    cmd = [
        sys.executable, os.path.join(ROOT, "tools", "mkffs2.py"),
        "--out", fs, "--size-mb", "32", "--label", "NAMEMAX",
    ]
    for host, guest in puts:
        cmd += ["--put", host, guest]
    r = run(cmd)
    if r.returncode != 0:
        raise Fail(f"mkffs2 failed:\n{r.stdout[-800:]}{r.stderr[-800:]}")

    # Prove the fixture really holds the full names before booting: a truncated
    # host image would make the guest assertions meaningless.
    r = run([FFS2_READ, "--image", fs, "ls", "/"])
    if r.returncode != 0:
        raise Fail(f"ffs2-read ls failed: {r.stderr[-400:]}")
    for name in (SHORT, NAME_200, NAME_255):
        if name.decode() not in r.stdout:
            raise Fail(f"host fixture is missing the full {len(name)}-byte name")
    return fs


def build_disk(fs_image: str, mode: str, out: str) -> None:
    for path in (KERNEL, STAGE1, STAGE2, ESP):
        if not os.path.exists(path):
            raise Fail(f"missing {path}; run `make` first")
    r = run([
        sys.executable, os.path.join(ROOT, "tools", "mkdisk.py"),
        "--stage1", STAGE1, "--stage2", STAGE2, "--kernel", KERNEL,
        "--efi", ESP, "--fs", fs_image, "--out", out, "--size-mb", "512",
    ])
    if r.returncode != 0:
        raise Fail(f"mkdisk failed:\n{r.stdout}{r.stderr}")
    r = run([
        sys.executable, os.path.join(ROOT, "tests", "net", "fix_layout.py"),
        "--image", out, "--kernel", KERNEL, "--esp", ESP, "--size-mb", "512",
    ])
    if r.returncode != 0:
        raise Fail(f"fix_layout failed:\n{r.stdout}{r.stderr}")


# ---------------------------------------------------------------------------
# QEMU driver
# ---------------------------------------------------------------------------

class Qemu:
    def __init__(self, image: str, mode: str):
        self.dir = tempfile.mkdtemp(prefix="ferrum-namemax-qemu-")
        self.sock = os.path.join(self.dir, "serial.sock")
        self.mode = mode
        self.proc = None
        self.ser = None
        self.buf = b""
        self.cmd = [
            "qemu-system-x86_64", "-M", "pc", "-cpu", "max", "-m", "1024",
            "-drive", f"file={image},format=raw,if=ide,index=0",
            "-nic", "none", "-display", "none", "-no-reboot",
            "-serial", f"unix:{self.sock},server=on,wait=on",
        ]
        if mode == "uefi":
            self.vars = os.path.join(self.dir, "OVMF_VARS.4m.fd")
            shutil.copyfile("/usr/share/edk2/x64/OVMF_VARS.4m.fd", self.vars)
            self.cmd = [
                "qemu-system-x86_64", "-M", "pc", "-cpu", "max", "-m", "1024",
                "-drive", "if=pflash,format=raw,readonly=on,"
                          "file=/usr/share/edk2/x64/OVMF_CODE.4m.fd",
                "-drive", f"if=pflash,format=raw,file={self.vars}",
                "-drive", f"file={image},format=raw,if=ide,index=0",
                "-nic", "none", "-display", "none", "-no-reboot",
                "-serial", f"unix:{self.sock},server=on,wait=on",
            ]

    def start(self):
        self.proc = subprocess.Popen(
            self.cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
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
        raise Fail("cannot connect to the QEMU serial socket")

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

    def send(self, text: str, timeout: float = 240) -> str:
        self.ser.sendall(text.encode() + b"\n")
        return strip(self.read_until(PROMPT, timeout))

    def stop(self):
        if self.proc and self.proc.poll() is None:
            try:
                os.kill(self.proc.pid, 15)
            except OSError:
                pass
            try:
                self.proc.wait(20)
            except subprocess.TimeoutExpired:
                self.proc.kill()
        if self.ser:
            try:
                self.ser.close()
            except OSError:
                pass
        shutil.rmtree(self.dir, ignore_errors=True)


# ---------------------------------------------------------------------------
# Guest assertions
# ---------------------------------------------------------------------------

def ls_tokens(out: str) -> list[str]:
    """Whitespace-delimited tokens from one `ls` listing."""
    toks = []
    for line in out.splitlines():
        if "ferrum:" in line:
            continue
        if line.strip().startswith("run /bin") or line.strip().startswith("ls "):
            continue
        toks.extend(line.split())
    return toks


def check_ls(q: Qemu, failures: list[str], transcript: list[bytes]) -> None:
    raw = q.send("ls /disk")
    transcript.append(b"### ls /disk\n" + raw.encode() + b"\n")
    toks = ls_tokens(raw)
    for name in (SHORT, NAME_200, NAME_255):
        want = name.decode()
        if want in toks:
            print(f"  PASS ls /disk lists the exact {len(name)}-byte name")
        else:
            got = [t for t in toks if t and t[0] in ("a", "b", "s")]
            failures.append(
                f"ls /disk did not list the exact {len(name)}-byte name "
                f"{want[:20]}...{want[-10:]} (prefix candidates: {got[:3]})"
            )
            for t in toks:
                if t.startswith(want[:32]) and t != want:
                    failures.append(
                        f"  truncated token listed instead: {len(t)} bytes "
                        f"(wanted {len(name)})"
                    )


def check_cat(q: Qemu, failures: list[str], transcript: list[bytes]) -> None:
    for name, body in ((NAME_200, BODY_200), (NAME_255, BODY_255), (SHORT, BODY_SHORT)):
        path = "/disk/" + name.decode()
        raw = q.send("cat " + path)
        transcript.append(f"### cat {path[:40]}... ({len(path)} bytes)\n".encode()
                          + raw.encode() + b"\n")
        # The first line is the echoed command; the payload follows it.
        lines = raw.splitlines()
        payload = "\n".join(lines[1:])
        if body.decode().rstrip("\n") in payload:
            print(f"  PASS cat of the exact {len(name)}-byte path returned the body")
        else:
            failures.append(
                f"cat of the exact {len(name)}-byte path did not return "
                f"{body!r}; got {payload[-200:]!r}"
            )


def check_probe(q: Qemu, failures: list[str], transcript: list[bytes]) -> None:
    raw = q.send("run /disk/bin/namemax", timeout=420)
    transcript.append(b"### run /disk/bin/namemax\n" + raw.encode() + b"\n")
    if PANIC.search(raw.encode()):
        failures.append("panic marker while running the namemax probe")
    for marker in REQUIRED:
        if marker not in raw:
            failures.append(f"probe is missing {marker!r}")
    if "exited (0)" not in raw:
        failures.append("the namemax probe did not exit 0")


def check_256_refused(q: Qemu, failures: list[str], transcript: list[bytes],
                      work: str) -> None:
    """A 256-byte component must be refused by every creation path."""
    name256 = "c" * 256
    # The shell `touch`, the native `touch` and `mkdir` all go through the
    # same VFS name check; each must say "name too long", never create.
    for cmd in ("touch", "run /bin/touch", "run /bin/mkdir", "run /bin/rm"):
        raw = q.send(f"{cmd} /disk/{name256}", timeout=240)
        transcript.append(f"### {cmd} /disk/<256 c's>\n".encode() + raw.encode() + b"\n")
        if ("NameTooLong" not in raw and "ENAMETOOLONG" not in raw
                and "-36" not in raw and "name too long" not in raw):
            failures.append(
                f"`{cmd}` on a 256-byte name was not refused with "
                f"NameTooLong/ENAMETOOLONG/-36; got {raw[-300:]!r}"
            )
    listing = q.send("ls /disk", timeout=240)
    transcript.append(b"### ls /disk (after the 256-byte creates)\n"
                      + listing.encode() + b"\n")
    if name256 in listing:
        failures.append("a 256-byte name was created despite the limit")
    # And the on-disk image must not contain it either.
    fs = os.path.join(work, "after.img")
    try:
        extract_fs(q.image, fs)
        r = run([FFS2_READ, "--image", fs, "ls", "/"])
        if r.returncode == 0 and name256 in r.stdout:
            failures.append("host ffs2-read sees a 256-byte name on disk")
    finally:
        if os.path.exists(fs):
            os.unlink(fs)


def extract_fs(image: str, out: str) -> None:
    import struct
    with open(image, "rb") as f:
        mbr = f.read(512)
    if len(mbr) != 512 or mbr[510:512] != b"\x55\xaa":
        raise Fail(f"{image}: bad MBR")
    lba = sectors = None
    for i in range(4):
        off = 446 + 16 * i
        if mbr[off + 4] == 0x99:
            lba, sectors = struct.unpack_from("<II", mbr, off + 8)
            break
    if lba is None:
        raise Fail(f"{image}: no type-0x99 data partition")
    total = sectors * 512
    remaining = total
    with open(image, "rb") as fin, open(out, "wb") as fout:
        fin.seek(lba * 512)
        while remaining:
            chunk = fin.read(min(1024 * 1024, remaining))
            if not chunk:
                raise Fail("short read while extracting the FFS2 partition")
            if any(chunk):
                fout.write(chunk)
            else:
                fout.seek(len(chunk), os.SEEK_CUR)
            remaining -= len(chunk)
        fout.truncate(total)


def run_one(mode: str, work: str) -> int:
    fs = build_image(work, build_probe(work))
    disk = os.path.join(work, f"disk-{mode}.img")
    build_disk(fs, mode, disk)

    transcript: list[bytes] = []
    failures: list[str] = []
    q = Qemu(disk, mode)
    q.image = disk
    try:
        q.start()
        boot = q.read_until(PROMPT, 300)
        transcript.append(b"### boot\n" + boot)
        text = strip(boot)
        if "FerrumOS" not in text:
            raise Fail(f"{mode}: kernel did not boot")
        if "FerrumFS2" not in text:
            raise Fail(f"{mode}: /disk did not mount as FerrumFS2")
        check_ls(q, failures, transcript)
        check_cat(q, failures, transcript)
        check_probe(q, failures, transcript)
        check_256_refused(q, failures, transcript, work)
        q.send("shutdown", timeout=90)
    except Fail as e:
        failures.append(str(e))
    finally:
        q.stop()

    with open(LOG, "ab") as f:
        f.write(f"\n===== {mode} =====\n".encode())
        f.write(b"\n--- step ---\n".join(transcript))

    if failures:
        print(f"  FAIL {mode}")
        for msg in failures:
            print("    " + msg)
        return 1
    print(f"  PASS {mode}: exact 200/255-byte names listed, read back; "
          "256-byte refused by shell/bin touch, mkdir and rm; probe 10/10")
    return 0


def main() -> int:
    for path in (KERNEL, STAGE1, STAGE2, ESP, HOSTFS, FFS2_MKFS, FFS2_READ):
        if not os.path.exists(path):
            print(f"missing {path}; run `make` and `make hostfs`/`make ffs2-tools`")
            return 2
    os.makedirs(BUILD, exist_ok=True)
    if os.path.exists(LOG):
        os.unlink(LOG)

    modes = sys.argv[1:] or ["bios", "uefi"]
    failures = 0
    for mode in modes:
        if mode not in ("bios", "uefi"):
            print(f"unknown mode {mode!r} (use bios or uefi)")
            return 2
        print(f"== {mode}: 255-byte names (host FFS2 fixture + native probe)")
        work = tempfile.mkdtemp(prefix=f"ferrum-namemax-{mode}-",
                                dir=os.environ.get("TEST_TMPDIR", "/dev/shm"))
        try:
            failures += run_one(mode, work)
        except Fail as e:
            print(f"  FAIL {mode}: {e}")
            failures += 1
        finally:
            shutil.rmtree(work, ignore_errors=True)

    print()
    print("255-byte VFS names: exact listing + exact read + ENAMETOOLONG")
    if failures:
        print("  RESULT: FAIL")
        print(f"  log: {LOG}")
        return 1
    print("  PASS host fixture: 200- and 255-byte names listed and read exactly")
    print("  PASS native probe: create/list/read 200 and 255, 256 refused, v1 loud")
    print("  RESULT: PASS")
    print(f"  log: {LOG}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
