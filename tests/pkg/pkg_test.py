#!/usr/bin/env python3
"""Native `pkg` end-to-end test (BIOS + UEFI).

The test builds small `.fpkg` fixtures on the host, injects them into a
disposable FerrumFS image together with the freshly built `pkg.elf` (guest
path `/disk/bin/pkg`), boots both firmware paths, and drives the native shell:

  boot 1  reject bad CRC / traversal / absolute path / truncation / duplicate
          / oversized / reserved-database-path / missing-dependency packages;
          install a dependency and a package that uses it; prove an untracked
          file is protected without `--force` and that cross-package ownership
          is refused even with `--force`; list/info/verify; check exact bytes,
          modes and manifest;
  host    extract the FerrumFS partition, run hostfs --check, compare the
          installed bytes and the generated manifest independently;
  boot 2  verify persistence, refuse removal while a dependent exists, remove
          both packages, prove every installed file and manifest is gone;
  host    extract again, hostfs --check, prove the package tree is absent and
          the database is empty.

QEMU runs sequentially (TCG on this host).  Evidence is written to
build/pkg-test.log and build/pkg-<mode>.log.
"""

from __future__ import annotations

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
UEFI_IMAGE = os.path.join(BUILD, "ferrum-uefi.img")
FS_BASE = os.path.join(BUILD, "ferrumfs.img")
KERNEL = os.path.join(BUILD, "kernel.bin")
STAGE1 = os.path.join(BUILD, "stage1.bin")
STAGE2 = os.path.join(BUILD, "stage2.bin")
ESP = os.path.join(BUILD, "efi-fat.img")
PKG_ELF = os.path.join(BUILD, "user", "pkg.elf")
HOSTFS = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
OVMF_CODE = "/usr/share/edk2/x64/OVMF_CODE.4m.fd"
OVMF_VARS = "/usr/share/edk2/x64/OVMF_VARS.4m.fd"
LOG = os.path.join(BUILD, "pkg-test.log")

PROMPT = rb"ferrum:[^\r\n]*# "
PKG = "/disk/bin/pkg"
ANSI = re.compile(rb"\x1b\[[0-?]*[ -/]*[@-~]")
PANIC = re.compile(rb"PANIC|EXCEPTION|triple fault", re.I)
RUN_EXIT = re.compile(rb"run: pid \d+ exited \((\d+)\)")

sys.path.insert(0, HERE)
import fpkg  # noqa: E402

TARGET_ROOT = "/disk/pkgtest"
INSTALLED = [
    ("/pkgtest/lib/libdemo.txt", b"libdemo-1.0.0\n"),
    ("/pkgtest/bin/demo", b"#!/bin/fake\npkg-demo-v1\n"),
    ("/pkgtest/etc/demo.conf", b"mode=600\nowner=ferrum\n"),
    ("/pkgtest/share/demo/readme.txt", b"fpkg-readme-exact\nsecond-line\n"),
]


def strip(data: bytes) -> str:
    return ANSI.sub(b"", data).decode("utf-8", "replace").replace("\r", "")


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


def fs_partition(image: str):
    with open(image, "rb") as f:
        mbr = f.read(512)
    if len(mbr) != 512 or mbr[510:512] != b"\x55\xaa":
        raise RuntimeError("bad MBR")
    for i in range(4):
        off = 446 + 16 * i
        if mbr[off + 4] == 0x99:
            lba, sectors = struct.unpack_from("<II", mbr, off + 8)
            return lba, sectors
    raise RuntimeError("no FerrumFS partition (type 0x99)")


def extract_fs(image: str, out: str) -> None:
    lba, sectors = fs_partition(image)
    total = sectors * 512
    remaining = total
    with open(image, "rb") as fin, open(out, "wb") as fout:
        fin.seek(lba * 512)
        while remaining:
            chunk = fin.read(min(1024 * 1024, remaining))
            if not chunk:
                raise RuntimeError("short read while extracting FerrumFS")
            if any(chunk):
                fout.write(chunk)
            else:
                fout.seek(len(chunk), os.SEEK_CUR)
            remaining -= len(chunk)
        fout.truncate(total)


def run(cmd, **kw):
    return subprocess.run(cmd, capture_output=True, text=True, **kw)


class Qemu:
    def __init__(self, image: str, mode: str):
        self.dir = tempfile.mkdtemp(prefix=f"ferrum-pkg-{mode}-")
        self.serial_path = os.path.join(self.dir, "serial.sock")
        self.image = image
        self.mode = mode
        self.proc = None
        self.ser = None
        self.buf = b""
        self.all = bytearray()

    def start(self):
        cmd = [
            "qemu-system-x86_64", "-M", "q35", "-cpu", "max", "-m", "1024",
            "-smp", "1", "-display", "none", "-no-reboot", "-nic", "none",
            "-serial", f"unix:{self.serial_path},server=on,wait=on",
        ]
        if self.mode == "uefi":
            if not (os.path.exists(OVMF_CODE) and os.path.exists(OVMF_VARS)):
                raise RuntimeError("OVMF firmware missing")
            self.vars = os.path.join(self.dir, "OVMF_VARS.4m.fd")
            shutil.copyfile(OVMF_VARS, self.vars)
            cmd += [
                "-drive", f"if=pflash,format=raw,readonly=on,file={OVMF_CODE}",
                "-drive", f"if=pflash,format=raw,file={self.vars}",
            ]
        cmd += ["-drive", f"file={self.image},format=raw,if=ide"]
        self.proc = subprocess.Popen(cmd, stdout=subprocess.DEVNULL,
                                     stderr=subprocess.DEVNULL)
        deadline = time.time() + 30
        while time.time() < deadline:
            try:
                s = socket.socket(socket.AF_UNIX)
                s.connect(self.serial_path)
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
                self.all += data
        except socket.timeout:
            pass

    def read_until(self, pattern: bytes, timeout: float = 120.0) -> bytes:
        end = time.time() + timeout
        while time.time() < end:
            m = re.search(pattern, self.buf)
            if m:
                out = self.buf[:m.end()]
                self.buf = self.buf[m.end():]
                return out
            self._pump()
        return b""

    def boot(self, timeout: float = 300.0) -> str:
        out = strip(self.read_until(PROMPT, timeout))
        if not out:
            raise RuntimeError(f"{self.mode}: no shell prompt")
        return out

    def send(self, text: str, timeout: float = 300.0) -> str:
        self.ser.sendall(text.encode() + b"\n")
        return strip(self.read_until(PROMPT, timeout))

    def shutdown(self):
        try:
            self.ser.sendall(b"shutdown\n")
        except OSError:
            pass
        deadline = time.time() + 30
        while self.proc.poll() is None and time.time() < deadline:
            time.sleep(0.1)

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


class Report:
    def __init__(self):
        self.failures: list[str] = []
        self.notes: list[str] = []
        self.transcript: list[str] = []

    def fail(self, msg: str):
        self.failures.append(msg)

    def note(self, msg: str):
        self.notes.append(msg)
        print(f"  {msg}")


def expect(report: Report, text: str, checks: list[tuple[str, str]], mode: str):
    for needle, label in checks:
        if needle not in text:
            report.fail(f"{mode}: {label}: missing {needle!r}; got:\n{text[-2000:]}")


def run_pkg(report: Report, q: Qemu, args: str, code: int, must=(), timeout=300) -> str:
    cmd = f"run {PKG} {args}"
    out = q.send(cmd, timeout)
    report.transcript.append(f"$ {cmd}\n{out}")
    m = RUN_EXIT.search(out.encode("utf-8", "replace"))
    if not m:
        report.fail(f"{q.mode}: `{cmd}` did not report an exit status:\n{out[-2000:]}")
    elif int(m.group(1)) != code:
        report.fail(f"{q.mode}: `{cmd}` exit {m.group(1).decode()} != {code}\n{out[-2000:]}")
    for needle in must:
        if needle not in out:
            report.fail(f"{q.mode}: `{cmd}` missing {needle!r}\n{out[-2000:]}")
    if PANIC.search(out.encode("utf-8", "replace")):
        report.fail(f"{q.mode}: panic marker in `{cmd}`")
    return out


def shell(report: Report, q: Qemu, cmd: str, must=(), timeout=180) -> str:
    out = q.send(cmd, timeout)
    report.transcript.append(f"$ {cmd}\n{out}")
    for needle in must:
        if needle not in out:
            report.fail(f"{q.mode}: `{cmd}` missing {needle!r}\n{out[-2000:]}")
    return out


def expected_manifest(pkg: fpkg.Package, dirs: list[str]) -> bytes:
    lines = [
        "FPMANIFEST 1",
        f"name {pkg.name}",
        f"version {pkg.version}",
        f"description {pkg.description}",
        f"files {len(pkg.files)}",
        f"dirs {len(dirs)}",
        f"deps {len(pkg.deps)}",
    ]
    lines += [f"dep {d}" for d in pkg.deps]
    for f in pkg.files:
        lines.append(
            f"file {f.mode:o} {len(f.data)} {fpkg.crc32c(f.data):08x} {f.path}"
        )
    lines += [f"dir {d}" for d in dirs]
    return ("\n".join(lines) + "\n").encode("ascii")


class Fixtures:
    def __init__(self, work: str):
        self.dir = os.path.join(work, "fixtures")
        os.makedirs(self.dir, exist_ok=True)
        self.valid = fpkg.valid_package()
        self.lib = fpkg.lib_package()
        self.files = {
            "demo": self.valid.build(),
            "libdemo": self.lib.build(),
        }
        bad = fpkg.Package(
            name="badcrc", version="1.0.0",
            files=[fpkg.File("bad/crc.txt", b"crc-payload\n")],
        )
        raw = bytearray(bad.build())
        raw[bad.payload_offsets[0]] ^= 0xFF
        self.files["badcrc"] = bytes(raw)
        trav = fpkg.Package(
            name="traversal", version="1.0.0",
            files=[fpkg.File("../escape.txt", b"must-not-escape\n")],
        )
        self.files["traversal"] = trav.build()
        absolute = fpkg.Package(
            name="absolute", version="1.0.0",
            files=[fpkg.File("/tmp/escape.txt", b"must-not-escape-abs\n")],
        )
        self.files["absolute"] = absolute.build()
        trunc = fpkg.Package(
            name="truncated", version="1.0.0",
            files=[fpkg.File("trunc/file.txt", b"this payload is cut\n")],
        )
        raw = trunc.build()
        self.files["truncated"] = raw[:-7]
        dup = fpkg.Package(
            name="duplicate", version="1.0.0",
            files=[
                fpkg.File("dup/file.txt", b"first\n"),
                fpkg.File("dup/file.txt", b"second\n"),
            ],
        )
        self.files["duplicate"] = dup.build()
        over = fpkg.Package(
            name="oversized", version="1.0.0",
            files=[fpkg.File("big.bin", b"x", claimed_size=9 * 1024 * 1024)],
        )
        self.files["oversized"] = over.build()
        dbpath = fpkg.Package(
            name="dbpath", version="1.0.0",
            files=[fpkg.File("var/lib/pkg/evil.manifest", b"forged\n")],
        )
        self.files["dbpath"] = dbpath.build()
        owned = fpkg.Package(
            name="owned", version="1.0.0",
            files=[fpkg.File("lib/libdemo.txt", b"cross-package-conflict\n")],
        )
        self.files["owned"] = owned.build()
        ghost = fpkg.Package(
            name="needsghost", version="1.0.0", deps=["ghost"],
            files=[fpkg.File("needsghost/file.txt", b"never installed\n")],
        )
        self.files["needsghost"] = ghost.build()

    def write(self) -> None:
        for name, data in self.files.items():
            path = os.path.join(self.dir, f"{name}.fpkg")
            with open(path, "wb") as f:
                f.write(data)


def build_disk(work: str, fixtures: Fixtures) -> str:
    for path in (FS_BASE, KERNEL, STAGE1, STAGE2, ESP, PKG_ELF, HOSTFS):
        if not os.path.exists(path):
            raise RuntimeError(f"missing build artifact {path}; run `make` / `make hostfs`")
    fs = os.path.join(work, "ferrumfs-pkg.img")
    sparse_copy(FS_BASE, fs)
    puts = [(PKG_ELF, "/bin/pkg")]
    for name in fixtures.files:
        puts.append((os.path.join(fixtures.dir, f"{name}.fpkg"), f"/pkg/{name}.fpkg"))
    for host, guest in puts:
        r = run([HOSTFS, "--image", fs, "--put", host, guest])
        if r.returncode != 0:
            raise RuntimeError(f"hostfs --put {guest}: {r.stdout}{r.stderr}")
    disk = os.path.join(work, "disk-pkg.img")
    r = run([sys.executable, os.path.join(ROOT, "tools", "mkdisk.py"),
             "--stage1", STAGE1, "--stage2", STAGE2, "--kernel", KERNEL,
             "--efi", ESP, "--fs", fs, "--out", disk, "--size-mb", "512"])
    if r.returncode != 0:
        raise RuntimeError(f"mkdisk.py failed: {r.stdout}{r.stderr}")
    r = run([sys.executable, os.path.join(ROOT, "tests", "net", "fix_layout.py"),
             "--image", disk, "--kernel", KERNEL, "--esp", ESP, "--size-mb", "512"])
    if r.returncode != 0:
        raise RuntimeError(f"fix_layout.py failed: {r.stdout}{r.stderr}")
    return disk


def drive_boot1(report: Report, q: Qemu):
    boot = q.boot()
    expect(report, boot, [("FerrumOS", "boot banner"), ("FerrumFS mounted", "FerrumFS mount")], q.mode)

    out = run_pkg(report, q, f"list --root {TARGET_ROOT}", 0, ["pkg: no packages installed"])
    run_pkg(report, q, "", 1, ["usage:"])
    run_pkg(report, q, "info", 1, ["requires a package NAME"])
    run_pkg(report, q, "bogus", 1, ["unknown command bogus"])
    run_pkg(report, q, f"install /disk/pkg/demo.fpkg --root relative", 1,
            ["--root must be a clean absolute path"])

    negatives = [
        ("badcrc", 2, "payload CRC32C mismatch"),
        ("traversal", 2, "unsafe or invalid entry path"),
        ("absolute", 2, "unsafe or invalid entry path"),
        ("truncated", 2, "truncated"),
        ("duplicate", 2, "duplicate entry path"),
        ("oversized", 2, "entry size exceeds limit"),
        ("dbpath", 2, "inside the package database"),
    ]
    for name, code, needle in negatives:
        run_pkg(report, q, f"install /disk/pkg/{name}.fpkg --root {TARGET_ROOT}", code,
                [f"pkg: rejected /disk/pkg/{name}.fpkg", needle])
    run_pkg(report, q, f"install /disk/pkg/needsghost.fpkg --root {TARGET_ROOT}", 3,
            ["missing dependency ghost"])

    # Every rejected package failed before the root or database was created.
    run_pkg(report, q, f"list --root {TARGET_ROOT}", 0, ["pkg: no packages installed"])
    shell(report, q, f"stat {TARGET_ROOT}", ["no such file or directory"])
    for p in ("/disk/escape.txt", "/disk/pkgtest/escape.txt",
              "/disk/pkgtest/tmp/escape.txt"):
        shell(report, q, f"stat {p}", ["no such file or directory"])

    run_pkg(report, q, f"install /disk/pkg/libdemo.fpkg --root {TARGET_ROOT}", 0,
            ["pkg: installed libdemo 1.0.0 (1 files, 14 bytes)"])
    out = run_pkg(report, q, f"list --root {TARGET_ROOT}", 0,
                  ["libdemo 1.0.0 files=1 deps=0"])
    run_pkg(report, q, f"install /disk/pkg/owned.fpkg --root {TARGET_ROOT}", 4,
            ["already owned by package libdemo"])
    run_pkg(report, q, f"install /disk/pkg/owned.fpkg --root {TARGET_ROOT} --force", 4,
            ["already owned by package libdemo"])
    shell(report, q, f"cat {TARGET_ROOT}/lib/libdemo.txt", ["libdemo-1.0.0"])

    # An unrelated, untracked file must not be overwritten without --force.
    shell(report, q, f"mkdir {TARGET_ROOT}/share/demo", ["created"])
    shell(report, q, f"write {TARGET_ROOT}/share/demo/readme.txt untracked-original", ["write:"])
    shell(report, q, f"cat {TARGET_ROOT}/share/demo/readme.txt", ["untracked-original"])
    run_pkg(report, q, f"install /disk/pkg/demo.fpkg --root {TARGET_ROOT}", 4,
            ["refusing to overwrite untracked file"])
    shell(report, q, f"cat {TARGET_ROOT}/share/demo/readme.txt", ["untracked-original"])
    out = run_pkg(report, q, f"list --root {TARGET_ROOT}", 0, ["libdemo 1.0.0"])
    if re.search(r"(?m)^demo 1\.0\.0", out):
        report.fail(f"{q.mode}: rejected demo install appeared in pkg list")
    run_pkg(report, q, f"info demo --root {TARGET_ROOT}", 6)

    run_pkg(report, q, f"install /disk/pkg/demo.fpkg --root {TARGET_ROOT} --force", 0,
            ["pkg: installed demo 1.0.0 (3 files, 76 bytes)"])
    run_pkg(report, q, f"install /disk/pkg/demo.fpkg --root {TARGET_ROOT}", 4,
            ["already installed"])

    shell(report, q, f"cat {TARGET_ROOT}/share/demo/readme.txt",
          ["fpkg-readme-exact", "second-line"])
    shell(report, q, f"cat {TARGET_ROOT}/bin/demo", ["pkg-demo-v1"])
    shell(report, q, f"cat {TARGET_ROOT}/etc/demo.conf", ["mode=600", "owner=ferrum"])
    shell(report, q, f"cat {TARGET_ROOT}/lib/libdemo.txt", ["libdemo-1.0.0"])
    shell(report, q, f"stat {TARGET_ROOT}/bin/demo", ["type=file", "mode=0o100755"])
    shell(report, q, f"stat {TARGET_ROOT}/etc/demo.conf", ["type=file", "mode=0o100600"])
    shell(report, q, f"stat {TARGET_ROOT}/share/demo/readme.txt",
          ["type=file", "mode=0o100644"])
    shell(report, q, f"stat {TARGET_ROOT}/lib/libdemo.txt", ["type=file", "mode=0o100644"])

    out = run_pkg(report, q, f"list --root {TARGET_ROOT}", 0,
                  ["libdemo 1.0.0 files=1 deps=0", "demo 1.0.0 files=3 deps=1"])
    out = run_pkg(report, q, f"info demo --root {TARGET_ROOT}", 0,
                  ["name: demo", "version: 1.0.0", "deps: libdemo",
                   "files: 3", "path=bin/demo", "path=etc/demo.conf",
                   "path=share/demo/readme.txt", "dir path=bin", "dir path=etc"])
    run_pkg(report, q, f"verify demo --root {TARGET_ROOT}", 0,
            ["pkg: verify OK name=demo files=3 bytes=76"])
    run_pkg(report, q, f"verify libdemo --root {TARGET_ROOT}", 0,
            ["pkg: verify OK name=libdemo files=1 bytes=14"])
    shell(report, q, f"cat {TARGET_ROOT}/var/lib/pkg/demo.manifest",
          ["FPMANIFEST 1", "name demo", "dep libdemo", "file 755 24 ",
           "bin/demo", "dir bin", "dir etc"])
    q.shutdown()
    if q.proc.poll() is None:
        report.fail(f"{q.mode}: shutdown did not stop QEMU after boot 1")


def host_verify_installed(report: Report, mode: str, image: str, work: str):
    raw = os.path.join(work, f"{mode}-installed.img")
    extract_fs(image, raw)
    r = run([HOSTFS, "--image", raw, "--check"])
    if r.returncode != 0 or not re.search(r"\bPASS\b", r.stdout):
        report.fail(f"{mode}: hostfs --check after install failed:\n{r.stdout}{r.stderr}")
    else:
        report.note(f"{mode}: hostfs --check PASS after install")
    r = run([HOSTFS, "--image", raw])
    if r.returncode != 0:
        report.fail(f"{mode}: hostfs inspect failed: {r.stderr}")
    for path, want in INSTALLED:
        out = os.path.join(work, f"{mode}-{path.strip('/').replace('/', '_')}")
        r = run([HOSTFS, "--image", raw, "--get", path, out])
        if r.returncode != 0:
            report.fail(f"{mode}: hostfs --get {path}: {r.stdout}{r.stderr}")
            continue
        got = open(out, "rb").read()
        if got != want:
            report.fail(f"{mode}: {path} bytes differ: {got!r} != {want!r}")
    for rel in ("escape.txt", "pkgtest/escape.txt", "pkgtest/tmp/escape.txt"):
        out = os.path.join(work, "should-not-exist")
        r = run([HOSTFS, "--image", raw, "--get", f"/{rel}", out])
        if r.returncode == 0:
            report.fail(f"{mode}: hostfs found escaped path /{rel}")
    for rel, source, dirs in (
        ("/pkgtest/var/lib/pkg/libdemo.manifest", fpkg.lib_package(), ["lib"]),
        ("/pkgtest/var/lib/pkg/demo.manifest", fpkg.valid_package(), ["bin", "etc"]),
    ):
        out = os.path.join(work, f"{mode}-{os.path.basename(rel)}")
        r = run([HOSTFS, "--image", raw, "--get", rel, out])
        if r.returncode != 0:
            report.fail(f"{mode}: missing manifest {rel}: {r.stdout}{r.stderr}")
            continue
        got = open(out, "rb").read()
        want = expected_manifest(source, dirs)
        if got != want:
            report.fail(f"{mode}: manifest {rel} differs:\n{got!r}\n!=\n{want!r}")
    report.note(f"{mode}: installed bytes and manifests match on the host")


def drive_boot2(report: Report, q: Qemu):
    boot = q.boot()
    expect(report, boot, [("FerrumOS", "boot banner"), ("FerrumFS mounted", "FerrumFS mount")], q.mode)
    run_pkg(report, q, f"list --root {TARGET_ROOT}", 0,
            ["libdemo 1.0.0 files=1 deps=0", "demo 1.0.0 files=3 deps=1"])
    run_pkg(report, q, f"verify demo --root {TARGET_ROOT}", 0,
            ["pkg: verify OK name=demo files=3 bytes=76"])
    shell(report, q, f"stat {TARGET_ROOT}/bin/demo", ["mode=0o100755"])
    shell(report, q, f"stat {TARGET_ROOT}/etc/demo.conf", ["mode=0o100600"])
    run_pkg(report, q, f"remove libdemo --root {TARGET_ROOT}", 5,
            ["required by demo"])
    run_pkg(report, q, f"verify libdemo --root {TARGET_ROOT}", 0,
            ["pkg: verify OK name=libdemo files=1 bytes=14"])
    run_pkg(report, q, f"remove demo --root {TARGET_ROOT}", 0,
            ["pkg: removed demo 1.0.0 (3 files)"])
    for p in (f"{TARGET_ROOT}/bin/demo", f"{TARGET_ROOT}/etc/demo.conf",
              f"{TARGET_ROOT}/share/demo/readme.txt"):
        shell(report, q, f"stat {p}", ["no such file or directory"])
    shell(report, q, f"stat {TARGET_ROOT}/var/lib/pkg/demo.manifest",
          ["no such file or directory"])
    run_pkg(report, q, f"info demo --root {TARGET_ROOT}", 6)
    run_pkg(report, q, f"verify demo --root {TARGET_ROOT}", 6)
    run_pkg(report, q, f"remove libdemo --root {TARGET_ROOT}", 0,
            ["pkg: removed libdemo 1.0.0 (1 files)"])
    shell(report, q, f"stat {TARGET_ROOT}/lib/libdemo.txt", ["no such file or directory"])
    run_pkg(report, q, f"verify libdemo --root {TARGET_ROOT}", 6)
    run_pkg(report, q, f"list --root {TARGET_ROOT}", 0, ["pkg: no packages installed"])
    q.shutdown()
    if q.proc.poll() is None:
        report.fail(f"{q.mode}: shutdown did not stop QEMU after boot 2")


def host_verify_removed(report: Report, mode: str, image: str, work: str):
    raw = os.path.join(work, f"{mode}-removed.img")
    extract_fs(image, raw)
    r = run([HOSTFS, "--image", raw, "--check"])
    if r.returncode != 0 or not re.search(r"\bPASS\b", r.stdout):
        report.fail(f"{mode}: hostfs --check after removal failed:\n{r.stdout}{r.stderr}")
    else:
        report.note(f"{mode}: hostfs --check PASS after removal")
    r = run([HOSTFS, "--image", raw])
    tree = r.stdout
    for path, _ in INSTALLED:
        if path in tree:
            report.fail(f"{mode}: {path} still present in FerrumFS tree")
    for d in ("/pkgtest/bin/", "/pkgtest/etc/", "/pkgtest/lib/"):
        if d in tree:
            report.fail(f"{mode}: package-created directory {d} still present")
    for rel in ("/pkgtest/var/lib/pkg/demo.manifest",
                "/pkgtest/var/lib/pkg/libdemo.manifest",
                "/escape.txt", "/pkgtest/escape.txt", "/pkgtest/tmp/escape.txt"):
        if rel in tree:
            report.fail(f"{mode}: {rel} still present in FerrumFS tree")
        out = os.path.join(work, "should-not-exist")
        r = run([HOSTFS, "--image", raw, "--get", rel, out])
        if r.returncode == 0:
            report.fail(f"{mode}: hostfs --get {rel} succeeded after removal")
    report.note(f"{mode}: installed files and manifests are gone on the host")


def run_mode(mode: str, pristine: str, work: str) -> int:
    report = Report()
    image = os.path.join(work, f"disk-{mode}.img")
    sparse_copy(pristine, image)
    log = os.path.join(BUILD, f"pkg-{mode}.log")
    q = Qemu(image, mode)
    try:
        q.start()
        drive_boot1(report, q)
    except Exception as exc:  # noqa: BLE001 - report the exact harness failure
        report.fail(f"{mode}: boot 1 exception: {exc}")
    finally:
        try:
            with open(log, "wb") as f:
                f.write(bytes(q.all))
        except OSError:
            pass
        q.stop()

    if not report.failures:
        try:
            host_verify_installed(report, mode, image, work)
        except Exception as exc:  # noqa: BLE001
            report.fail(f"{mode}: host verification after install: {exc}")

    q = Qemu(image, mode)
    try:
        q.start()
        drive_boot2(report, q)
    except Exception as exc:  # noqa: BLE001
        report.fail(f"{mode}: boot 2 exception: {exc}")
    finally:
        try:
            with open(log, "ab") as f:
                f.write(b"\n--- boot 2 ---\n")
                f.write(bytes(q.all))
        except OSError:
            pass
        q.stop()

    if not report.failures:
        try:
            host_verify_removed(report, mode, image, work)
        except Exception as exc:  # noqa: BLE001
            report.fail(f"{mode}: host verification after removal: {exc}")

    try:
        with open(LOG, "a") as lf:
            lf.write(f"===== {mode} =====\n")
            for t in report.transcript:
                lf.write(t)
                if not t.endswith("\n"):
                    lf.write("\n")
            for note in report.notes:
                lf.write(f"NOTE {note}\n")
            for f in report.failures:
                lf.write(f"FAIL {f}\n")
    except OSError:
        pass
    if report.failures:
        for f in report.failures:
            print(f"FAIL {f}")
        return 1
    print(f"pkg test: {mode}: PASS")
    return 0


def main() -> int:
    for path in (BIOS_IMAGE, UEFI_IMAGE, FS_BASE, KERNEL, STAGE1, STAGE2, ESP,
                 PKG_ELF, HOSTFS):
        if not os.path.exists(path):
            print(f"missing {path}; run `make test-pkg`")
            return 2
    if not (os.path.exists(OVMF_CODE) and os.path.exists(OVMF_VARS)):
        print("OVMF firmware missing; install ovmf/edk2-ovmf")
        return 2
    for name in ("fpkg.py",):
        r = run([sys.executable, os.path.join(HERE, name)])
        if r.returncode != 0:
            print(f"{name} self-check failed:\n{r.stdout}{r.stderr}")
            return 2

    try:
        os.remove(LOG)
    except OSError:
        pass
    work = tempfile.mkdtemp(prefix="ferrum-pkg-work-")
    failures = 0
    try:
        fixtures = Fixtures(work)
        fixtures.write()
        pristine = build_disk(work, fixtures)
        modes = [m.strip() for m in
                 os.environ.get("PKG_MODES", "bios,uefi").split(",") if m.strip()]
        for mode in modes:
            failures += run_mode(mode, pristine, work)
        if failures:
            print(f"pkg test: FAIL ({failures} mode(s))")
            return 1
        print("pkg test: PASS (BIOS+UEFI)" if "bios" in modes and "uefi" in modes
              else f"pkg test: PASS ({','.join(modes)})")
        return 0
    finally:
        shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
