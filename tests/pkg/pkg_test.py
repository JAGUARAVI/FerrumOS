#!/usr/bin/env python3
"""Native `pkg` end-to-end test: format, transactions, upgrades, FFS2.

The test builds small `.fpkg` fixtures on the host, injects them into a
disposable image together with the freshly built `pkg.elf` (guest path
`/disk/bin/pkg`), boots both firmware paths, and drives the native shell.

Filesystems:
  * `ffs2` runs the full matrix on a real FFS2 data partition (the default
    `/disk` format) and checks it with the independent `fsck.ffs2`,
    `ffs2-read` and `ffs2-write` host tools.

Guest matrix:
  boot 1  reject bad CRC / traversal / absolute path / truncation / duplicate
          / oversized / reserved-database-path / missing-dependency packages;
          install a dependency and a package that uses it; prove an untracked
          file is protected without `--force`; prove cross-package ownership
          is refused even with `--force`; reject install-over-installed,
          mismatched `--reinstall`, upward `--downgrade`, downward
          `--upgrade` and same-version `--upgrade`; upgrade, downgrade,
          reinstall and downgrade again with exact byte/mode checks; upgrade a
          dependency under a live dependent; inject failures at the backup,
          install and manifest commit points and prove rollback restores the
          previous version and manifest; inject remove failures and prove the
          package is still complete; then upgrade to the final version and
          run `pkg check` (database vs filesystem) at every stable point;
  host    extract the partition, run the independent fsck/checker, compare
          every installed payload and both generated manifests;
  boot 2  verify persistence, remove both packages, prove every installed
          file, recorded directory and manifest is gone and `pkg check` is
          clean at packages=0;
  host    extract again, fsck/check, prove the package tree is absent.

QEMU runs sequentially (TCG on this host).  Evidence is written to
build/pkg-test.log and build/pkg-<backend>-<mode>.log.
"""

from __future__ import annotations

import json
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
KERNEL = os.path.join(BUILD, "kernel.bin")
STAGE1 = os.path.join(BUILD, "stage1.bin")
STAGE2 = os.path.join(BUILD, "stage2.bin")
ESP = os.path.join(BUILD, "efi-fat.img")
PKG_ELF = os.path.join(BUILD, "user", "pkg.elf")
MKPKG = os.path.join(ROOT, "tools", "mkpkg.py")
HOSTFS = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
FFS2_READ = os.path.join(ROOT, "ffs2", "target", "release", "ffs2-read")
FFS2_WRITE = os.path.join(ROOT, "ffs2", "target", "release", "ffs2-write")
FFS2_FSCK = os.path.join(ROOT, "ffs2", "target", "release", "ffs2-fsck")
MKFFS2 = os.path.join(ROOT, "tools", "mkffs2.py")
OVMF_CODE = "/usr/share/edk2/x64/OVMF_CODE.4m.fd"
OVMF_VARS = "/usr/share/edk2/x64/OVMF_VARS.4m.fd"
LOG = os.path.join(BUILD, "pkg-test.log")

PROMPT = rb"ferrum:[^\r\n]*# "
PKG = "/disk/bin/pkg"
ANSI = re.compile(rb"\x1b\[[0-?]*[ -/]*[@-~]")
PANIC = re.compile(rb"PANIC|EXCEPTION|triple fault", re.I)
RUN_EXIT = re.compile(rb"run: pid \d+ exited \((\d+)\)")

TMPROOT = os.environ.get("TEST_TMPDIR") or tempfile.gettempdir()


def mkdtemp(prefix: str) -> str:
    if TMPROOT and os.path.isdir(TMPROOT):
        return tempfile.mkdtemp(prefix=prefix, dir=TMPROOT)
    return tempfile.mkdtemp(prefix=prefix)


sys.path.insert(0, HERE)
import fpkg  # noqa: E402

TARGET_ROOT = "/disk/pkgtest"

DEMO_V1 = {
    "/pkgtest/bin/demo": b"#!/bin/fake\npkg-demo-v1\n",
    "/pkgtest/etc/demo.conf": b"mode=600\nowner=ferrum\n",
    "/pkgtest/share/demo/readme.txt": b"fpkg-readme-exact\nsecond-line\n",
}
DEMO_V09 = {
    "/pkgtest/bin/demo": b"#!/bin/fake\npkg-demo-v09\n",
    "/pkgtest/etc/demo.conf": b"mode=600\nrelease=0.9.0\n",
    "/pkgtest/share/demo/readme.txt": b"downgrade-readme\n",
}
DEMO_V11 = {
    "/pkgtest/bin/demo": b"#!/bin/fake\npkg-demo-v11\n",
    "/pkgtest/etc/demo.conf": b"mode=600\nrelease=1.1.0\n",
    "/pkgtest/share/demo/feature.txt": b"upgrade-adds-file\n",
}
DEMO_V12 = {
    "/pkgtest/bin/demo": b"#!/bin/fake\npkg-demo-v12\n",
    "/pkgtest/etc/demo.conf": b"mode=600\nrelease=1.2.0\n",
    "/pkgtest/share/demo/feature.txt": b"upgrade-adds-file-12\n",
    "/pkgtest/share/demo/extra.txt": b"v12-extra\n",
}
DEMO_REINSTALL = {
    "/pkgtest/bin/demo": b"#!/bin/fake\npkg-demo-reinstalled\n",
    "/pkgtest/etc/demo.conf": b"mode=600\nreinstalled=yes\n",
    "/pkgtest/share/demo/readme.txt": b"reinstalled-readme\n",
}
LIB_V1 = {"/pkgtest/lib/libdemo.txt": b"libdemo-1.0.0\n"}
LIB_V2 = {"/pkgtest/lib/libdemo.txt": b"libdemo-2.0.0\n"}
HOSTDEMO_BIN = b"#!/bin/fake\npkg-hostdemo-v1\n"
HOSTDEMO_README = b"host-mkpkg-package\n"
HOSTDEMO_BYTES = len(HOSTDEMO_BIN) + len(HOSTDEMO_README)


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
    return subprocess.run(cmd, capture_output=True, **kw)


class Qemu:
    def __init__(self, image: str, mode: str, tag: str):
        self.dir = mkdtemp(prefix=f"ferrum-pkg-{tag}-{mode}-")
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

    def boot(self, timeout: float = 420.0) -> str:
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


def run_pkg(report: Report, q: Qemu, args: str, code: int, must=(), timeout=600) -> str:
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


def shell(report: Report, q: Qemu, cmd: str, must=(), timeout=300) -> str:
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


def build_hostdemo(work: str) -> bytes:
    """Build one fixture with the real host tool, not the reference builder.

    The guest boot matrix installs this file, so `make test-pkg` proves that
    `tools/mkpkg.py` output (not only `tests/pkg/fpkg.py`) is accepted by the
    native package manager.
    """
    stage = os.path.join(work, "hostdemo-stage")
    os.makedirs(os.path.join(stage, "bin"), exist_ok=True)
    os.makedirs(os.path.join(stage, "share", "hostdemo"), exist_ok=True)
    for rel, data, mode in (
        ("bin/hostdemo", HOSTDEMO_BIN, 0o755),
        ("share/hostdemo/readme.txt", HOSTDEMO_README, 0o644),
    ):
        path = os.path.join(stage, rel)
        with open(path, "wb") as f:
            f.write(data)
        os.chmod(path, mode)
    manifest = os.path.join(work, "hostdemo-package.json")
    with open(manifest, "w", encoding="utf-8") as f:
        json.dump({
            "name": "hostdemo",
            "version": "1.0.0",
            "description": "mkpkg host-built fixture",
            "license": "MIT",
            "maintainer": "FerrumOS tests",
            "provides": ["hostdemo"],
            "source_date_epoch": 1700000000,
        }, f)
    out = os.path.join(work, "hostdemo.fpkg")
    r = run([sys.executable, MKPKG, "--root", stage,
             "--manifest", manifest, "--out", out])
    if r.returncode != 0:
        raise RuntimeError(
            "mkpkg host fixture failed: "
            + (r.stdout + r.stderr).decode(errors="replace")
        )
    with open(out, "rb") as f:
        return f.read()


class Fixtures:
    def __init__(self, work: str):
        self.dir = os.path.join(work, "fixtures")
        os.makedirs(self.dir, exist_ok=True)
        self.valid = fpkg.valid_package()
        self.v11 = fpkg.valid_package_v11()
        self.v12 = fpkg.valid_package_v12()
        self.v09 = fpkg.valid_package_v09()
        self.reinstall = fpkg.reinstall_package()
        self.lib = fpkg.lib_package()
        self.lib2 = fpkg.lib_package_v2()
        self.files = {
            "demo": self.valid.build(),
            "demo11": self.v11.build(),
            "demo12": self.v12.build(),
            "demo09": self.v09.build(),
            "demo-reinstall": self.reinstall.build(),
            "libdemo": self.lib.build(),
            "libdemo2": self.lib2.build(),
            "hostdemo": build_hostdemo(work),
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
            files=[fpkg.File("big.bin", b"x",
                             claimed_size=256 * 1024 * 1024 + 1)],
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


def build_disk(work: str, fixtures: Fixtures, backend: str) -> str:
    for path in (KERNEL, STAGE1, STAGE2, ESP, PKG_ELF, HOSTFS):
        if not os.path.exists(path):
            raise RuntimeError(f"missing build artifact {path}; run `make` / `make hostfs`")
    puts = [(PKG_ELF, "/bin/pkg")]
    for name in fixtures.files:
        puts.append((os.path.join(fixtures.dir, f"{name}.fpkg"), f"/pkg/{name}.fpkg"))

    if backend != "ffs2":
        raise RuntimeError(f"unknown backend {backend}")
    if not os.path.exists(MKFFS2):
        raise RuntimeError(f"missing {MKFFS2}")
    fs = os.path.join(work, "ffs2-pkg.img")
    cmd = [sys.executable, MKFFS2, "--out", fs, "--size-mb", "384",
           "--label", "FERRUM"]
    for host, guest in puts:
        cmd += ["--put", host, guest]
    r = run(cmd)
    if r.returncode != 0:
        raise RuntimeError(
            f"mkffs2.py: {r.stdout.decode(errors='replace')}"
            f"{r.stderr.decode(errors='replace')}"
        )

    disk = os.path.join(work, f"disk-pkg-{backend}.img")
    r = run([sys.executable, os.path.join(ROOT, "tools", "mkdisk.py"),
             "--stage1", STAGE1, "--stage2", STAGE2, "--kernel", KERNEL,
             "--efi", ESP, "--fs", fs, "--out", disk, "--size-mb", "512"])
    if r.returncode != 0:
        raise RuntimeError(
            f"mkdisk.py failed: {r.stdout.decode(errors='replace')}"
            f"{r.stderr.decode(errors='replace')}"
        )
    r = run([sys.executable, os.path.join(ROOT, "tests", "net", "fix_layout.py"),
             "--image", disk, "--kernel", KERNEL, "--esp", ESP, "--size-mb", "512"])
    if r.returncode != 0:
        raise RuntimeError(
            f"fix_layout.py failed: {r.stdout.decode(errors='replace')}"
            f"{r.stderr.decode(errors='replace')}"
        )
    return disk


# ---------------------------------------------------------------------------
# host-side independent verification
# ---------------------------------------------------------------------------

def host_get(backend: str, raw: str, guest: str, out: str) -> bytes | None:
    r = run([FFS2_READ, "--image", raw, "cat", guest])
    if r.returncode != 0:
        return None
    return r.stdout


def host_dir_exists(backend: str, raw: str, guest: str) -> bool:
    r = run([FFS2_READ, "--image", raw, "ls", guest])
    return r.returncode == 0


def host_check(report: Report, backend: str, raw: str, label: str):
    r = run([FFS2_FSCK, "--check", "--image", raw])
    text = r.stdout.decode("utf-8", "replace") + r.stderr.decode("utf-8", "replace")
    if r.returncode != 0:
        report.fail(f"{backend}: fsck.ffs2 --check {label} failed:\n{text}")
    else:
        report.note(f"{backend}: fsck.ffs2 --check PASS {label}")


def host_verify_files(
    report: Report,
    backend: str,
    image: str,
    work: str,
    label: str,
    files: dict[str, bytes],
    manifests: list[tuple[str, bytes]],
):
    raw = os.path.join(work, f"{backend}-{label}.img")
    extract_fs(image, raw)
    host_check(report, backend, raw, f"after {label}")
    for path, want in files.items():
        out = os.path.join(work, f"{backend}-{label}-{path.strip('/').replace('/', '_')}")
        got = host_get(backend, raw, path, out)
        if got is None:
            report.fail(f"{backend}: host read {path} failed after {label}")
            continue
        if got != want:
            report.fail(f"{backend}: {path} bytes differ after {label}: {got!r} != {want!r}")
    for path in ("/escape.txt", "/pkgtest/escape.txt", "/pkgtest/tmp/escape.txt",
                 "/pkgtest/share/demo/readme.txt",
                 "/pkgtest/share/hostdemo/readme.txt"):
        got = host_get(backend, raw, path, os.path.join(work, "should-not-exist"))
        if got is not None:
            report.fail(f"{backend}: host found stale/escaped path {path} after {label}")
    for path, want in manifests:
        out = os.path.join(work, f"{backend}-{label}-{os.path.basename(path)}")
        got = host_get(backend, raw, path, out)
        if got is None:
            report.fail(f"{backend}: missing manifest {path} after {label}")
            continue
        if got != want:
            report.fail(f"{backend}: manifest {path} differs after {label}:\n{got!r}\n!=\n{want!r}")
    if not report.failures:
        report.note(f"{backend}: installed bytes and manifests match on the host after {label}")


def host_verify_removed(report: Report, backend: str, image: str, work: str, label: str):
    raw = os.path.join(work, f"{backend}-{label}.img")
    extract_fs(image, raw)
    host_check(report, backend, raw, f"after {label}")
    for path in list(DEMO_V12) + list(LIB_V2):
        got = host_get(backend, raw, path, os.path.join(work, "should-not-exist"))
        if got is not None:
            report.fail(f"{backend}: {path} still present after {label}")
    for rel in ("/pkgtest/bin", "/pkgtest/etc", "/pkgtest/lib",
                "/pkgtest/share/hostdemo",
                "/pkgtest/var/lib/pkg/demo.manifest",
                "/pkgtest/var/lib/pkg/libdemo.manifest"):
        if host_dir_exists(backend, raw, rel) or host_get(
            backend, raw, rel, os.path.join(work, "should-not-exist")
        ) is not None:
            report.fail(f"{backend}: {rel} still present after {label}")
    if not host_dir_exists(backend, raw, "/pkgtest/share/demo"):
        report.fail(f"{backend}: pre-existing untracked /pkgtest/share/demo disappeared")
    report.note(f"{backend}: installed files and manifests are gone on the host after {label}")


# ---------------------------------------------------------------------------
# guest phases
# ---------------------------------------------------------------------------

def drive_boot1(report: Report, q: Qemu):
    boot = q.boot()
    expect(report, boot, [("FerrumOS", "boot banner"), ("FerrumFS2 mounted", "FFS2 mount")], q.mode)
    root = f"--root {TARGET_ROOT}"

    run_pkg(report, q, f"list {root}", 0, ["pkg: no packages installed"])
    run_pkg(report, q, "", 1, ["usage:"])
    run_pkg(report, q, "info", 1, ["requires a package NAME"])
    run_pkg(report, q, "bogus", 1, ["unknown command bogus"])
    run_pkg(report, q, f"install /disk/pkg/demo.fpkg --root relative", 1,
            ["--root must be a clean absolute path"])
    run_pkg(report, q, f"install /disk/pkg/demo.fpkg {root} --reinstall", 6,
            ["not installed"])
    run_pkg(report, q, f"install /disk/pkg/demo.fpkg {root} --downgrade", 6,
            ["not installed"])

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
        run_pkg(report, q, f"install /disk/pkg/{name}.fpkg {root}", code,
                [f"pkg: rejected /disk/pkg/{name}.fpkg", needle])
    run_pkg(report, q, f"install /disk/pkg/needsghost.fpkg {root}", 3,
            ["missing dependency ghost"])

    # Every rejected package failed before the root or database was created.
    run_pkg(report, q, f"list {root}", 0, ["pkg: no packages installed"])
    shell(report, q, f"stat {TARGET_ROOT}", ["no such file or directory"])
    for p in ("/disk/escape.txt", "/disk/pkgtest/escape.txt",
              "/disk/pkgtest/tmp/escape.txt"):
        shell(report, q, f"stat {p}", ["no such file or directory"])

    run_pkg(report, q, f"install /disk/pkg/libdemo.fpkg {root}", 0,
            ["pkg: installed libdemo 1.0.0 (1 files, 14 bytes)"])
    run_pkg(report, q, f"list {root}", 0, ["libdemo 1.0.0 files=1 deps=0"])

    # This fixture was built by tools/mkpkg.py, not tests/pkg/fpkg.py.  It
    # proves the shipped host builder emits a package the guest accepts.
    run_pkg(report, q, f"install /disk/pkg/hostdemo.fpkg {root}", 0,
            [f"pkg: installed hostdemo 1.0.0 (2 files, {HOSTDEMO_BYTES} bytes)"])
    run_pkg(report, q, f"verify hostdemo {root}", 0,
            [f"pkg: verify OK name=hostdemo files=2 bytes={HOSTDEMO_BYTES}"])
    shell(report, q, f"cat {TARGET_ROOT}/share/hostdemo/readme.txt",
          ["host-mkpkg-package"])
    run_pkg(report, q, f"check {root}", 0,
            [f"pkg: check OK packages=2 files=3 bytes={14 + HOSTDEMO_BYTES}"])
    run_pkg(report, q, f"remove hostdemo {root}", 0,
            ["pkg: removed hostdemo 1.0.0 (2 files)"])
    run_pkg(report, q, f"check {root}", 0,
            ["pkg: check OK packages=1 files=1 bytes=14"])
    run_pkg(report, q, f"list {root}", 0, ["libdemo 1.0.0 files=1 deps=0"])

    run_pkg(report, q, f"install /disk/pkg/owned.fpkg {root}", 4,
            ["already owned by package libdemo"])
    run_pkg(report, q, f"install /disk/pkg/owned.fpkg {root} --force", 4,
            ["already owned by package libdemo"])
    shell(report, q, f"cat {TARGET_ROOT}/lib/libdemo.txt", ["libdemo-1.0.0"])

    # An unrelated, untracked file must not be overwritten without --force.
    shell(report, q, f"mkdir {TARGET_ROOT}/share/demo", ["created"])
    shell(report, q, f"write {TARGET_ROOT}/share/demo/readme.txt untracked-original", ["write:"])
    shell(report, q, f"cat {TARGET_ROOT}/share/demo/readme.txt", ["untracked-original"])
    run_pkg(report, q, f"install /disk/pkg/demo.fpkg {root}", 4,
            ["refusing to overwrite untracked file"])
    shell(report, q, f"cat {TARGET_ROOT}/share/demo/readme.txt", ["untracked-original"])
    run_pkg(report, q, f"list {root}", 0, ["libdemo 1.0.0"])
    run_pkg(report, q, f"info demo {root}", 6)

    run_pkg(report, q, f"install /disk/pkg/demo.fpkg {root} --force", 0,
            ["pkg: installed demo 1.0.0 (3 files, 76 bytes)"])
    run_pkg(report, q, f"install /disk/pkg/demo.fpkg {root}", 4,
            ["already installed", "use --upgrade, --reinstall or --downgrade"])
    run_pkg(report, q, f"check {root}", 0,
            ["pkg: check OK packages=2 files=4 bytes=90"])

    for path, text in (
        (f"{TARGET_ROOT}/share/demo/readme.txt", "fpkg-readme-exact"),
        (f"{TARGET_ROOT}/bin/demo", "pkg-demo-v1"),
        (f"{TARGET_ROOT}/etc/demo.conf", "owner=ferrum"),
        (f"{TARGET_ROOT}/lib/libdemo.txt", "libdemo-1.0.0"),
    ):
        shell(report, q, f"cat {path}", [text])
    shell(report, q, f"stat {TARGET_ROOT}/bin/demo", ["mode=0o100755"])
    shell(report, q, f"stat {TARGET_ROOT}/etc/demo.conf", ["mode=0o100600"])

    # ---- version checks and upgrade -------------------------------------
    run_pkg(report, q, f"install /disk/pkg/demo11.fpkg {root}", 4,
            ["already installed", "use --upgrade, --reinstall or --downgrade"])
    run_pkg(report, q, f"upgrade /disk/pkg/demo11.fpkg {root}", 0,
            ["pkg: upgraded demo 1.0.0 -> 1.1.0 (3 files, 66 bytes)"])
    run_pkg(report, q, f"check {root}", 0,
            ["pkg: check OK packages=2 files=4 bytes=80"])
    run_pkg(report, q, f"verify demo {root}", 0,
            ["pkg: verify OK name=demo files=3 bytes=66"])
    shell(report, q, f"cat {TARGET_ROOT}/bin/demo", ["pkg-demo-v11"])
    shell(report, q, f"cat {TARGET_ROOT}/share/demo/feature.txt", ["upgrade-adds-file"])
    shell(report, q, f"stat {TARGET_ROOT}/share/demo/readme.txt",
          ["no such file or directory"])
    run_pkg(report, q, f"upgrade /disk/pkg/demo11.fpkg {root}", 4,
            ["already installed", "use --reinstall"])
    run_pkg(report, q, f"install /disk/pkg/demo11.fpkg {root} --upgrade", 4,
            ["already installed", "use --reinstall"])

    # ---- downgrade / reinstall ------------------------------------------
    run_pkg(report, q, f"downgrade /disk/pkg/demo09.fpkg {root}", 0,
            ["pkg: downgraded demo 1.1.0 -> 0.9.0 (3 files, 65 bytes)"])
    run_pkg(report, q, f"verify demo {root}", 0,
            ["pkg: verify OK name=demo files=3 bytes=65"])
    shell(report, q, f"cat {TARGET_ROOT}/bin/demo", ["pkg-demo-v09"])
    shell(report, q, f"cat {TARGET_ROOT}/share/demo/readme.txt", ["downgrade-readme"])
    shell(report, q, f"stat {TARGET_ROOT}/share/demo/feature.txt",
          ["no such file or directory"])
    run_pkg(report, q, f"downgrade /disk/pkg/demo11.fpkg {root}", 4,
            ["refusing to downgrade upward"])
    run_pkg(report, q, f"reinstall /disk/pkg/demo11.fpkg {root}", 4,
            ["--reinstall requires the installed version 0.9.0"])
    run_pkg(report, q, f"upgrade /disk/pkg/demo11.fpkg {root}", 0,
            ["pkg: upgraded demo 0.9.0 -> 1.1.0 (3 files, 66 bytes)"])
    run_pkg(report, q, f"reinstall /disk/pkg/demo-reinstall.fpkg {root}", 4,
            ["--reinstall requires the installed version 1.1.0"])

    run_pkg(report, q, f"downgrade /disk/pkg/demo-reinstall.fpkg {root}", 0,
            ["pkg: downgraded demo 1.1.0 -> 1.0.0 (3 files, 77 bytes)"])
    shell(report, q, f"cat {TARGET_ROOT}/bin/demo", ["pkg-demo-reinstalled"])
    run_pkg(report, q, f"reinstall /disk/pkg/demo-reinstall.fpkg {root}", 0,
            ["pkg: reinstalled demo 1.0.0 (3 files, 77 bytes)"])
    shell(report, q, f"cat {TARGET_ROOT}/etc/demo.conf", ["reinstalled=yes"])

    # Upgrade the dependency while the dependent is installed.
    run_pkg(report, q, f"upgrade /disk/pkg/libdemo2.fpkg {root}", 0,
            ["pkg: upgraded libdemo 1.0.0 -> 2.0.0 (1 files, 14 bytes)"])
    shell(report, q, f"cat {TARGET_ROOT}/lib/libdemo.txt", ["libdemo-2.0.0"])
    run_pkg(report, q, f"verify demo {root}", 0,
            ["pkg: verify OK name=demo files=3 bytes=77"])

    # ---- transactional rollback ----------------------------------------
    for flag in ("--fault backup:1", "--fault install:2", "--fault manifest"):
        run_pkg(report, q,
                f"upgrade /disk/pkg/demo12.fpkg {root} {flag}", 2,
                ["injected test fault"])
        run_pkg(report, q, f"verify demo {root}", 0,
                ["pkg: verify OK name=demo files=3 bytes=77"])
        run_pkg(report, q, f"check {root}", 0,
                ["pkg: check OK packages=2 files=4 bytes=91"])
        shell(report, q, f"cat {TARGET_ROOT}/bin/demo", ["pkg-demo-reinstalled"])
        shell(report, q, f"stat {TARGET_ROOT}/share/demo/extra.txt",
              ["no such file or directory"])

    run_pkg(report, q, f"upgrade /disk/pkg/demo12.fpkg {root}", 0,
            ["pkg: upgraded demo 1.0.0 -> 1.2.0 (4 files, 79 bytes)"])
    run_pkg(report, q, f"verify demo {root}", 0,
            ["pkg: verify OK name=demo files=4 bytes=79"])
    run_pkg(report, q, f"check {root}", 0,
            ["pkg: check OK packages=2 files=5 bytes=93"])
    shell(report, q, f"stat {TARGET_ROOT}/share/demo/extra.txt", ["mode=0o100640"])
    shell(report, q, f"stat {TARGET_ROOT}/bin/demo", ["mode=0o100755"])

    # The whole-tree auditor must fail on a payload whose size and FFS2
    # metadata are valid but whose bytes no longer match the manifest CRC.
    # `ffs2write` is an in-place VFS write, so FFS2 recomputes the block
    # checksum; only the package-level CRC-32C can catch this.
    run_pkg(report, q, f"verify libdemo {root}", 0,
            ["pkg: verify OK name=libdemo files=1 bytes=14"])
    shell(report, q, f"ffs2write {TARGET_ROOT}/lib/libdemo.txt 0 libdemo-9.9.9",
          ["ffs2write: 13 bytes"])
    run_pkg(report, q, f"check {root}", 5,
            ["pkg: check FAIL", "crc32c mismatch"])
    run_pkg(report, q, f"verify libdemo {root}", 5,
            ["pkg: verify FAIL", "crc32c mismatch"])
    run_pkg(report, q, f"reinstall /disk/pkg/libdemo2.fpkg {root}", 0,
            ["pkg: reinstalled libdemo 2.0.0 (1 files, 14 bytes)"])
    run_pkg(report, q, f"verify libdemo {root}", 0,
            ["pkg: verify OK name=libdemo files=1 bytes=14"])
    run_pkg(report, q, f"check {root}", 0,
            ["pkg: check OK packages=2 files=5 bytes=93"])

    for flag in ("--fault unlink:1", "--fault remove-manifest"):
        run_pkg(report, q, f"remove demo {root} {flag}", 2,
                ["injected test fault"])
        run_pkg(report, q, f"verify demo {root}", 0,
                ["pkg: verify OK name=demo files=4 bytes=79"])
        run_pkg(report, q, f"check {root}", 0,
                ["pkg: check OK packages=2 files=5 bytes=93"])
        shell(report, q, f"cat {TARGET_ROOT}/bin/demo", ["pkg-demo-v12"])

    run_pkg(report, q, f"list {root}", 0,
            ["demo 1.2.0 files=4 deps=1", "libdemo 2.0.0 files=1 deps=0"])
    out = run_pkg(report, q, f"info demo {root}", 0,
                  ["name: demo", "version: 1.2.0", "deps: libdemo",
                   "files: 4", "path=share/demo/extra.txt", "dir path=bin", "dir path=etc"])
    shell(report, q, f"cat {TARGET_ROOT}/var/lib/pkg/demo.manifest",
          ["FPMANIFEST 1", "name demo", "version 1.2.0", "dep libdemo",
           "file 640 10 ", "share/demo/extra.txt", "dir bin", "dir etc"])
    q.shutdown()
    if q.proc.poll() is None:
        report.fail(f"{q.mode}: shutdown did not stop QEMU after boot 1")


def drive_boot2(report: Report, q: Qemu):
    boot = q.boot()
    expect(report, boot, [("FerrumOS", "boot banner"), ("FerrumFS2 mounted", "FFS2 mount")], q.mode)
    root = f"--root {TARGET_ROOT}"
    run_pkg(report, q, f"list {root}", 0,
            ["demo 1.2.0 files=4 deps=1", "libdemo 2.0.0 files=1 deps=0"])
    run_pkg(report, q, f"verify demo {root}", 0,
            ["pkg: verify OK name=demo files=4 bytes=79"])
    run_pkg(report, q, f"verify libdemo {root}", 0,
            ["pkg: verify OK name=libdemo files=1 bytes=14"])
    run_pkg(report, q, f"check {root}", 0,
            ["pkg: check OK packages=2 files=5 bytes=93"])
    shell(report, q, f"stat {TARGET_ROOT}/bin/demo", ["mode=0o100755"])
    shell(report, q, f"stat {TARGET_ROOT}/etc/demo.conf", ["mode=0o100600"])

    run_pkg(report, q, f"remove libdemo {root}", 5,
            ["required by demo"])
    run_pkg(report, q, f"remove demo {root}", 0,
            ["pkg: removed demo 1.2.0 (4 files)"])
    for p in list(DEMO_V12):
        shell(report, q, f"stat {p}", ["no such file or directory"])
    shell(report, q, f"stat {TARGET_ROOT}/var/lib/pkg/demo.manifest",
          ["no such file or directory"])
    run_pkg(report, q, f"info demo {root}", 6)
    run_pkg(report, q, f"verify demo {root}", 6)
    run_pkg(report, q, f"remove demo {root}", 6)
    run_pkg(report, q, f"check {root}", 0,
            ["pkg: check OK packages=1 files=1 bytes=14"])
    run_pkg(report, q, f"remove libdemo {root}", 0,
            ["pkg: removed libdemo 2.0.0 (1 files)"])
    shell(report, q, f"stat {TARGET_ROOT}/lib/libdemo.txt", ["no such file or directory"])
    run_pkg(report, q, f"verify libdemo {root}", 6)
    run_pkg(report, q, f"check {root}", 0,
            ["pkg: check OK packages=0 files=0 bytes=0"])
    run_pkg(report, q, f"list {root}", 0, ["pkg: no packages installed"])
    q.shutdown()
    if q.proc.poll() is None:
        report.fail(f"{q.mode}: shutdown did not stop QEMU after boot 2")


def run_one(backend: str, mode: str, pristine: str, work: str) -> int:
    report = Report()
    tag = f"{backend}-{mode}"
    image = os.path.join(work, f"disk-{tag}.img")
    sparse_copy(pristine, image)
    log = os.path.join(BUILD, f"pkg-{tag}.log")
    q = Qemu(image, mode, backend)
    try:
        q.start()
        drive_boot1(report, q)
    except Exception as exc:  # noqa: BLE001 - report the exact harness failure
        report.fail(f"{tag}: boot 1 exception: {exc}")
    finally:
        try:
            with open(log, "wb") as f:
                f.write(bytes(q.all))
        except OSError:
            pass
        q.stop()

    if not report.failures:
        try:
            host_verify_files(
                report, backend, image, work, "upgraded",
                {**DEMO_V12, **LIB_V2},
                [
                    ("/pkgtest/var/lib/pkg/demo.manifest",
                     expected_manifest(fpkg.valid_package_v12(), ["bin", "etc"])),
                    ("/pkgtest/var/lib/pkg/libdemo.manifest",
                     expected_manifest(fpkg.lib_package_v2(), ["lib"])),
                ],
            )
        except Exception as exc:  # noqa: BLE001
            report.fail(f"{tag}: host verification after boot 1: {exc}")

    q = Qemu(image, mode, backend)
    try:
        q.start()
        drive_boot2(report, q)
    except Exception as exc:  # noqa: BLE001
        report.fail(f"{tag}: boot 2 exception: {exc}")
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
            host_verify_removed(report, backend, image, work, "removed")
        except Exception as exc:  # noqa: BLE001
            report.fail(f"{tag}: host verification after boot 2: {exc}")

    try:
        with open(LOG, "a") as lf:
            lf.write(f"===== {tag} =====\n")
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
    print(f"pkg test: {tag}: PASS")
    return 0


def main() -> int:
    for path in (BIOS_IMAGE, UEFI_IMAGE, KERNEL, STAGE1, STAGE2, ESP,
                 PKG_ELF, HOSTFS, FFS2_READ, FFS2_WRITE, FFS2_FSCK):
        if not os.path.exists(path):
            print(f"missing {path}; run `make`")
            return 2
    if not (os.path.exists(OVMF_CODE) and os.path.exists(OVMF_VARS)):
        print("OVMF firmware missing; install ovmf/edk2-ovmf")
        return 2
    for name in ("fpkg.py",):
        r = subprocess.run(
            [sys.executable, os.path.join(HERE, name)],
            capture_output=True, text=True,
        )
        if r.returncode != 0:
            print(f"{name} self-check failed:\n{r.stdout}{r.stderr}")
            return 2

    try:
        os.remove(LOG)
    except OSError:
        pass
    work = mkdtemp(prefix="ferrum-pkg-work-")
    failures = 0
    try:
        fixtures = Fixtures(work)
        fixtures.write()
        matrix = os.environ.get("PKG_MATRIX", "ffs2:bios,ffs2:uefi")
        pairs = []
        for item in matrix.split(","):
            item = item.strip()
            if not item:
                continue
            backend, _, mode = item.partition(":")
            if not backend or not mode:
                print(f"bad PKG_MATRIX item {item!r}")
                return 2
            pairs.append((backend, mode))
        pristine: dict[str, str] = {}
        for backend, mode in pairs:
            if backend not in pristine:
                pristine[backend] = build_disk(work, fixtures, backend)
        for backend, mode in pairs:
            failures += run_one(backend, mode, pristine[backend], work)
        if failures:
            print(f"pkg test: FAIL ({failures} matrix item(s))")
            return 1
        print(f"pkg test: PASS ({', '.join(f'{b}/{m}' for b, m in pairs)})")
        return 0
    finally:
        shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
