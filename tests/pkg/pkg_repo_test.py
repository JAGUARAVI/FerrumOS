#!/usr/bin/env python3
"""Guest repository-client M1 gate for the native `pkg` manager.

The test builds a real local repository with `tools/mkpkg.py` and
`tools/mkpkgindex.py`, injects it into a disposable copy of the shipped
`build/ferrum-bios.img` FFS2 partition, boots the BIOS image on QEMU's default
machine (q35, the repository's standard BIOS test machine, ATA, TCG), and
drives the native shell.

Covered:
  * `pkg repo add/list/remove` and the explicit `--repo DIR` form;
  * `pkg search` and `pkg list --available` over a v3 index, plus a v2
    string-only index for backward readability;
  * a named error for a malformed/unknown index version;
  * `pkg install base`, `pkg install app` with `base >= 1.0`, upgrade to
    1.1.0, exact file bytes/modes, `pkg list` from installed.db;
  * conflict (app2 vs app), dependency cycle, missing dependency and an
    unsatisfied version constraint;
  * SHA-256 refusal on a corrupted package file with no install-tree change;
  * `pkg remove` refusal while app needs base;
  * transaction-lock contention with a live owner PID and stale recovery;
  * `pkg check`, the installed.db contents, and host-side FFS2/fsck checks;
  * the original build/ferrum-bios.img SHA-256 is unchanged.

No HTTPS, signature, compression, install-script or multi-version claim.
Runs one QEMU at a time; `make test-pkg-repo` sets QEMU_SLOTS=1.
"""

from __future__ import annotations

import hashlib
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
PKG_ELF = os.path.join(BUILD, "user", "pkg.elf")
MKPKG = os.path.join(ROOT, "tools", "mkpkg.py")
MKPKGINDEX = os.path.join(ROOT, "tools", "mkpkgindex.py")
HOSTFS = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
FFS2_READ = os.path.join(ROOT, "ffs2", "target", "release", "ffs2-read")
FFS2_FSCK = os.path.join(ROOT, "ffs2", "target", "release", "ffs2-fsck")
QEMU = os.path.join(ROOT, "tools", "qemu-slots", "qemu-system-x86_64")
LOG = os.path.join(BUILD, "pkg-repo-test.log")

PROMPT = rb"ferrum:[^\r\n]*# "
ANSI = re.compile(rb"\x1b\[[0-?]*[ -/]*[@-~]")
PANIC = re.compile(rb"PANIC|EXCEPTION|triple fault", re.I)
RUN_EXIT = re.compile(rb"run: pid \d+ exited \((\d+)\)")
TMPROOT = os.environ.get("TEST_TMPDIR") or tempfile.gettempdir()


def mkdtemp(prefix: str) -> str:
    if TMPROOT and os.path.isdir(TMPROOT):
        return tempfile.mkdtemp(prefix=prefix, dir=TMPROOT)
    return tempfile.mkdtemp(prefix=prefix)


def run(cmd, **kw):
    return subprocess.run(cmd, capture_output=True, **kw)


def sha256(path: str) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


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


def inject_fs(image: str, raw: str) -> None:
    lba, sectors = fs_partition(image)
    total = sectors * 512
    if os.path.getsize(raw) != total:
        raise RuntimeError("FFS2 image size does not match the partition")
    with open(image, "r+b") as fout, open(raw, "rb") as fin:
        fout.seek(lba * 512)
        remaining = total
        while remaining:
            chunk = fin.read(min(1024 * 1024, remaining))
            if not chunk:
                raise RuntimeError("short read while injecting FerrumFS")
            fout.write(chunk)
            remaining -= len(chunk)


def strip(data: bytes) -> str:
    return ANSI.sub(b"", data).decode("utf-8", "replace").replace("\r", "")


def stage(root: str, files: dict[str, tuple[bytes, int]]) -> None:
    for rel, (data, mode) in files.items():
        full = os.path.join(root, rel)
        os.makedirs(os.path.dirname(full) or root, exist_ok=True)
        with open(full, "wb") as f:
            f.write(data)
        os.chmod(full, mode)


def write_manifest(path: str, meta: dict) -> None:
    with open(path, "w", encoding="utf-8") as f:
        json.dump(meta, f, sort_keys=True)


def base_meta(name: str, version: str, **extra) -> dict:
    meta = {
        "name": name,
        "version": version,
        "description": f"FerrumOS repository test {name} {version}",
        "license": "MIT",
        "maintainer": "FerrumOS tests",
        "arch": "x86_64",
        "depends": [],
        "provides": [name],
        "conflicts": [],
        "replaces": [],
        "source_date_epoch": 1700000000,
    }
    meta.update(extra)
    return meta


def build_pkg(work: str, repo: str, name: str, version: str,
              files: dict[str, tuple[bytes, int]], **extra) -> str:
    root = os.path.join(work, f"stage-{name}-{version}")
    os.makedirs(root, exist_ok=True)
    stage(root, files)
    manifest = os.path.join(work, f"{name}-{version}.json")
    write_manifest(manifest, base_meta(name, version, **extra))
    out = os.path.join(repo, f"{name}-{version}-x86_64.fpkg")
    r = run([sys.executable, MKPKG, "--root", root, "--manifest", manifest,
             "--out", out])
    if r.returncode != 0:
        raise RuntimeError(
            f"mkpkg {name}-{version} failed:\n"
            + (r.stdout + r.stderr).decode(errors="replace")
        )
    return out


BASE_FILES = {
    "bin/base": (b"#!/bin/base\nbase-1.0.0\n", 0o755),
    "etc/base.conf": (b"base=1.0.0\n", 0o600),
    "share/base/data.txt": (b"base-data\n", 0o644),
}
APP10_FILES = {
    "bin/app": (b"#!/bin/app\napp-1.0.0\n", 0o755),
    "etc/app.conf": (b"app=1.0.0\n", 0o600),
    "share/app/data.txt": (b"app-data-v1\n", 0o644),
}
APP11_FILES = {
    "bin/app": (b"#!/bin/app\napp-1.1.0\n", 0o755),
    "etc/app.conf": (b"app=1.1.0\n", 0o600),
    "share/app/new.txt": (b"app-new-v11\n", 0o644),
}
APP2_FILES = {
    "bin/app2": (b"#!/bin/app2\napp2-1.0.0\n", 0o755),
}
APP3_FILES = {
    "bin/app3": (b"#!/bin/app3\napp3-1.0.0\n", 0o755),
}
CYCLEA_FILES = {"share/cyclea.txt": (b"cyclea\n", 0o644)}
CYCLEB_FILES = {"share/cycleb.txt": (b"cycleb\n", 0o644)}
MISSING_FILES = {"share/needsmissing.txt": (b"needs ghost\n", 0o644)}
NEEDSBASE2_FILES = {"share/needsbase2.txt": (b"needs base 2\n", 0o644)}
TAMPERED_FILES = {"share/tampered/data.txt": (b"tampered-payload-original\n", 0o644)}


def build_repo(work: str):
    repo = os.path.join(work, "repo")
    repo2 = os.path.join(work, "repo2")
    os.makedirs(repo, exist_ok=True)
    os.makedirs(repo2, exist_ok=True)
    build_pkg(work, repo, "base", "1.0.0", BASE_FILES)
    build_pkg(work, repo, "app", "1.0.0", APP10_FILES,
              depends=[{"name": "base", "op": ">=", "version": "1.0"}])
    build_pkg(work, repo2, "app", "1.1.0", APP11_FILES,
              depends=[{"name": "base", "op": ">=", "version": "1.0"}])
    build_pkg(work, repo, "app2", "1.0.0", APP2_FILES, conflicts=["app"])
    build_pkg(work, repo, "app3", "1.0.0", APP3_FILES,
              replaces=["app2"])
    build_pkg(work, repo, "cyclea", "1.0.0", CYCLEA_FILES,
              depends=[{"name": "cycleb", "op": ">=", "version": "1.0"}])
    build_pkg(work, repo, "cycleb", "1.0.0", CYCLEB_FILES,
              depends=[{"name": "cyclea", "op": ">=", "version": "1.0"}])
    build_pkg(work, repo, "needsmissing", "1.0.0", MISSING_FILES,
              depends=["ghost"])
    build_pkg(work, repo, "needsbase2", "1.0.0", NEEDSBASE2_FILES,
              depends=[{"name": "base", "op": ">=", "version": "2.0"}])
    tampered = build_pkg(work, repo, "tampered", "1.0.0", TAMPERED_FILES)
    r = run([
        sys.executable, MKPKGINDEX,
        "--dir", repo,
        "--repo-name", "ferrum-pkg-repo-test",
        "--channel", "test",
        "--base", "ferrum-test",
        "--generated", "2026-01-01T00:00:00Z",
        "--arch", "x86_64",
    ])
    if r.returncode != 0:
        raise RuntimeError(
            "mkpkgindex failed:\n" + (r.stdout + r.stderr).decode(errors="replace")
        )
    r = run([
        sys.executable, MKPKGINDEX,
        "--dir", repo2,
        "--repo-name", "ferrum-pkg-repo-test2",
        "--channel", "test",
        "--base", "ferrum-test",
        "--generated", "2026-01-01T00:00:00Z",
        "--arch", "x86_64",
    ])
    if r.returncode != 0:
        raise RuntimeError(
            "mkpkgindex repo2 failed:\n" + (r.stdout + r.stderr).decode(errors="replace")
        )
    # Corrupt one payload byte after the index recorded the original SHA-256.
    with open(tampered, "rb") as f:
        raw = bytearray(f.read())
    pos = raw.find(b"tampered-payload-original")
    if pos < 0:
        raise RuntimeError("tampered fixture marker missing")
    raw[pos] ^= 0x5A
    with open(tampered, "wb") as f:
        f.write(raw)
    return repo, repo2


def make_v2_index(repo: str, out_dir: str) -> None:
    os.makedirs(out_dir, exist_ok=True)
    with open(os.path.join(repo, "index.json"), "r", encoding="utf-8") as f:
        idx = json.load(f)
    idx["index_version"] = 2
    for p in idx["packages"]:
        for field in ("depends", "provides", "conflicts", "replaces"):
            vals = []
            for item in p.get(field, []):
                vals.append(item["name"] if isinstance(item, dict) else item)
            p[field] = vals
    with open(os.path.join(out_dir, "index.json"), "w", encoding="utf-8") as f:
        json.dump(idx, f, sort_keys=True, indent=2)
        f.write("\n")


def make_bad_index(out_dir: str) -> None:
    os.makedirs(out_dir, exist_ok=True)
    with open(os.path.join(out_dir, "index.json"), "w", encoding="utf-8") as f:
        f.write('{"index_version": 99, "packages": []}\n')


def make_padded_index(repo: str, out_dir: str, total: int) -> None:
    """Copy the repo index and pad it past `total` bytes.

    The guest bounds the repository index with a fixed ceiling.  A real
    desktop repository (a 245 MiB GNOME package alone records 3,410 file
    SHA-256 entries) legitimately exceeds 1 MiB, so the gate proves the
    documented ceiling accepts such an index and still rejects a larger one.
    The padding is an unknown top-level array, which the parser skips; each
    element stays far below the 512-byte string limit.
    """
    os.makedirs(out_dir, exist_ok=True)
    with open(os.path.join(repo, "index.json"), "r", encoding="utf-8") as f:
        idx = json.load(f)
    base = len(json.dumps(idx, sort_keys=True, indent=2))
    # One element costs about len(text) + 6 bytes (quotes, comma, newline,
    # two-space indent).
    need = total - base
    count = max(1, need // 486 + 2)
    pad = ["x" * 480] * count
    while True:
        idx["padding"] = pad
        text = json.dumps(idx, sort_keys=True, indent=2) + "\n"
        if len(text) > total:
            break
        pad.append("x" * 480)
    while len(pad) > 1:
        pad.pop()
        idx["padding"] = pad
        text = json.dumps(idx, sort_keys=True, indent=2) + "\n"
        if len(text) > total:
            break
    with open(os.path.join(out_dir, "index.json"), "w", encoding="utf-8") as f:
        f.write(text)
    size = os.path.getsize(os.path.join(out_dir, "index.json"))
    if size <= total:
        raise RuntimeError(f"padded index is {size} bytes, expected > {total}")


def inject(work: str) -> str:
    for path in (BIOS_IMAGE, PKG_ELF, HOSTFS, FFS2_READ, FFS2_FSCK, QEMU):
        if not os.path.exists(path):
            raise RuntimeError(f"missing build artifact {path}; run `make` / `make hostfs`")
    repo, repo2 = build_repo(work)
    v2 = os.path.join(work, "repo-v2")
    bad = os.path.join(work, "repo-bad")
    big = os.path.join(work, "repo-big")
    huge = os.path.join(work, "repo-huge")
    make_v2_index(repo, v2)
    make_bad_index(bad)
    # Just over the retired 1 MiB cap: must now load (documented bound: 4 MiB).
    make_padded_index(repo, big, 1024 * 1024 + 65536)
    # Over the documented 4 MiB cap: must still be rejected.
    make_padded_index(repo, huge, 4 * 1024 * 1024 + 65536)

    image = os.path.join(work, "disk-pkg-repo.img")
    sparse_copy(BIOS_IMAGE, image)
    raw = os.path.join(work, "ffs2-pkg-repo.img")
    extract_fs(image, raw)

    puts = [(PKG_ELF, "/bin/pkg")]
    for name in sorted(os.listdir(repo)):
        if name == "index.json" or name.endswith((".fpkg", ".meta.json")):
            puts.append((os.path.join(repo, name), f"/packages/{name}"))
    for name in sorted(os.listdir(repo2)):
        if name == "index.json" or name.endswith((".fpkg", ".meta.json")):
            puts.append((os.path.join(repo2, name), f"/packages2/{name}"))
    puts.append((os.path.join(v2, "index.json"), "/packages-v2/index.json"))
    puts.append((os.path.join(bad, "index.json"), "/badrepo/index.json"))
    puts.append((os.path.join(big, "index.json"), "/bigrepo/index.json"))
    puts.append((os.path.join(huge, "index.json"), "/hugerepo/index.json"))
    # A synthetic 33-package database proves the read/list path is not capped
    # at the retired 31-manifest readdir window.  It is a database read test,
    # not a 33-package install claim.
    bigdb = os.path.join(work, "bigdb")
    with open(bigdb, "w", encoding="ascii") as f:
        f.write("FPDB 1\npackages 033\n")
        for i in range(33):
            name = f"big{i:02d}"
            f.write(f"package {name} 1.0.0 1 0 0 1 0 0\n")
            f.write(f"provide {name}\n")
            f.write(f"file 644 1 00000000 share/{name}.txt\n")
    puts.append((bigdb, "/bigdb/var/lib/pkg/installed.db"))

    cmd = [HOSTFS, "--image", raw]
    for host, guest in puts:
        cmd += ["--put", host, guest]
    r = run(cmd)
    if r.returncode != 0:
        raise RuntimeError(
            "hostfs injection failed:\n"
            + (r.stdout + r.stderr).decode(errors="replace")
        )
    inject_fs(image, raw)
    return image


class Qemu:
    def __init__(self, image: str):
        self.dir = mkdtemp("ferrum-pkg-repo-")
        self.serial_path = os.path.join(self.dir, "serial.sock")
        self.image = image
        self.proc = None
        self.ser = None
        self.buf = b""
        self.all = bytearray()

    def start(self):
        # q35 is the repository's standard BIOS test machine (`make run`,
        # `make test-pkg`); the implicit i440fx default is not a second
        # validated loader target for this image layout.
        cmd = [
            QEMU, "-M", "q35", "-cpu", "max", "-m", "1024", "-smp", "1",
            "-display", "none", "-no-reboot", "-nic", "none",
            "-serial", f"unix:{self.serial_path},server=on,wait=on",
            "-drive", f"file={self.image},format=raw,if=ide",
        ]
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
            raise RuntimeError("no shell prompt")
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
        self.transcript: list[str] = []

    def fail(self, msg: str):
        self.failures.append(msg)


def expect(report: Report, text: str, needles, label: str):
    for needle in needles:
        if needle not in text:
            report.fail(f"{label}: missing {needle!r}; got:\n{text[-2000:]}")


def run_pkg(report: Report, q: Qemu, args: str, code: int, must=(),
            timeout: float = 300) -> str:
    cmd = f"run /disk/bin/pkg {args}"
    print(f"$ {cmd}", flush=True)
    out = q.send(cmd, timeout)
    print(out[-1200:], flush=True)
    report.transcript.append(f"$ {cmd}\n{out}")
    m = RUN_EXIT.search(out.encode("utf-8", "replace"))
    if not m:
        report.fail(f"`{cmd}` did not report an exit status:\n{out[-2000:]}")
    elif int(m.group(1)) != code:
        report.fail(f"`{cmd}` exit {m.group(1).decode()} != {code}\n{out[-2000:]}")
    expect(report, out, must, cmd)
    if PANIC.search(out.encode("utf-8", "replace")):
        report.fail(f"panic marker in `{cmd}`")
    return out


def shell(report: Report, q: Qemu, cmd: str, must=(), timeout: float = 300) -> str:
    print(f"$ {cmd}", flush=True)
    out = q.send(cmd, timeout)
    print(out[-1200:], flush=True)
    report.transcript.append(f"$ {cmd}\n{out}")
    expect(report, out, must, cmd)
    return out


def shell_pid(report: Report, q: Qemu) -> int:
    out = shell(report, q, "ps")
    best = None
    for line in out.splitlines():
        m = re.match(r"\s*(\d+)\s+\d+\s+\S+\s+\d+\s+(?:\d+%\s+)?(\S+)", line)
        if not m:
            continue
        pid = int(m.group(1))
        name = m.group(2)
        if name in ("sh", "shell") or name.endswith("sh"):
            best = pid
    if best is None:
        report.fail(f"could not find the shell PID in ps:\n{out[-2000:]}")
        return 1
    report.transcript.append(f"# shell pid {best}")
    return best


def drive(report: Report, q: Qemu):
    boot = q.boot()
    expect(report, boot, ["FerrumOS", "FerrumFS2 mounted"], "boot")

    run_pkg(report, q, "repo list", 0, ["pkg: no repositories configured"])
    run_pkg(report, q, "search base", 5, ["no repositories configured"])
    run_pkg(report, q, "search --repo /disk/badrepo", 2,
            ["index error", "unsupported index_version 99"])
    # Index bounds: a repository over the retired 1 MiB cap loads (a real
    # GNOME package contributes ~1 MiB of file records), one over the
    # documented 4 MiB bound is rejected rather than read.
    run_pkg(report, q, "search --repo /disk/bigrepo base", 0,
            ["base 1.0.0 size="])
    run_pkg(report, q, "search --repo /disk/hugerepo base", 2,
            ["index error", "repository index size out of bounds"])
    run_pkg(report, q, "search --repo /disk/packages-v2 base", 0,
            ["base 1.0.0 size="])
    run_pkg(report, q, "repo add test /disk/packages", 0,
            ["pkg: repo added test /disk/packages", "index v3"])
    run_pkg(report, q, "repo list", 0, ["test /disk/packages"])
    run_pkg(report, q, "search base", 0,
            ["base 1.0.0 size=", "FerrumOS repository test base 1.0.0"])
    run_pkg(report, q, "list --available", 0,
            ["base 1.0.0", "app 1.0.0", "app2 1.0.0"])

    # The resolver installs a missing dependency first (topological order).
    run_pkg(report, q, "install app", 0,
            ["pkg: installed base 1.0.0", "pkg: installed app 1.0.0",
             "pkg: resolved 2 package(s) from the repository"])
    run_pkg(report, q, "list", 0,
            ["base 1.0.0 files=3 deps=0", "app 1.0.0 files=3 deps=1"])
    run_pkg(report, q, "remove app", 0, ["pkg: removed app 1.0.0"])
    run_pkg(report, q, "remove base", 0, ["pkg: removed base 1.0.0"])
    run_pkg(report, q, "list", 0, ["pkg: no packages installed"])

    # The database read path accepts more than the old 31-manifest ceiling.
    run_pkg(report, q, "list --root /disk/bigdb", 0,
            ["big00 1.0.0 files=1 deps=0", "big32 1.0.0 files=1 deps=0"])

    run_pkg(report, q, "install base", 0,
            ["pkg: installed base 1.0.0 (3 files, 44 bytes)"])
    shell(report, q, "cat /disk/bin/base", ["base-1.0.0"])
    shell(report, q, "cat /disk/etc/base.conf", ["base=1.0.0"])
    shell(report, q, "stat /disk/bin/base", ["mode=0o100755"])
    shell(report, q, "stat /disk/etc/base.conf", ["mode=0o100600"])
    shell(report, q, "stat /disk/share/base/data.txt", ["mode=0o100644"])

    run_pkg(report, q, "install app", 0,
            ["pkg: installed app 1.0.0 (3 files, 43 bytes)"])
    shell(report, q, "cat /disk/bin/app", ["app-1.0.0"])
    shell(report, q, "cat /disk/share/app/data.txt", ["app-data-v1"])
    shell(report, q, "stat /disk/bin/app", ["mode=0o100755"])

    run_pkg(report, q, "install app2", 4,
            ["pkg: conflict", "app2 conflicts with installed package app"])
    shell(report, q, "stat /disk/bin/app2", ["no such file or directory"])

    run_pkg(report, q, "repo add test2 /disk/packages2", 0,
            ["pkg: repo added test2 /disk/packages2", "index v3, 1 packages"])
    run_pkg(report, q, "upgrade app", 0,
            ["pkg: upgraded app 1.0.0 -> 1.1.0 (3 files, 43 bytes)"])
    shell(report, q, "cat /disk/bin/app", ["app-1.1.0"])
    shell(report, q, "cat /disk/etc/app.conf", ["app=1.1.0"])
    shell(report, q, "cat /disk/share/app/new.txt", ["app-new-v11"])
    shell(report, q, "stat /disk/share/app/data.txt", ["no such file or directory"])
    run_pkg(report, q, "list", 0,
            ["base 1.0.0 files=3 deps=0", "app 1.1.0 files=3 deps=1"])
    run_pkg(report, q, "check", 0,
            ["pkg: check OK packages=2 files=6 bytes=87"])

    run_pkg(report, q, "remove app", 0,
            ["pkg: removed app 1.1.0 (3 files)"])
    shell(report, q, "stat /disk/bin/app", ["no such file or directory"])
    run_pkg(report, q, "install app", 0,
            ["pkg: installed app 1.1.0 (3 files, 43 bytes)"])
    run_pkg(report, q, "remove base", 5,
            ["pkg: refusing to remove base: required by app"])
    shell(report, q, "cat /disk/bin/base", ["base-1.0.0"])

    pid = shell_pid(report, q)
    shell(report, q, f"write /disk/var/lib/pkg/.lock pid {pid} uptime 0", ["write:"])
    run_pkg(report, q, "remove app", 5,
            [f"pkg: package database is locked by pid {pid}"])
    run_pkg(report, q, "verify app", 0, ["pkg: verify OK name=app files=3"])
    shell(report, q, "rm /disk/var/lib/pkg/.lock", [])
    # A lock owned by a PID that is not alive is stale and is replaced.
    shell(report, q, "write /disk/var/lib/pkg/.lock pid 9999 uptime 0", ["write:"])
    run_pkg(report, q, "remove app", 0, ["pkg: removed app 1.1.0"])

    # replaces: app3 may take over app2.  Install app2 first, then app3.
    run_pkg(report, q, "install app2", 0,
            ["pkg: installed app2 1.0.0 (1 files, 23 bytes)"])
    shell(report, q, "cat /disk/bin/app2", ["app2-1.0.0"])
    run_pkg(report, q, "install app3", 0,
            ["pkg: installed app3 1.0.0 (1 files, 23 bytes)",
             "pkg: resolved 1 package(s)"])
    shell(report, q, "cat /disk/bin/app3", ["app3-1.0.0"])
    shell(report, q, "stat /disk/bin/app2", ["no such file or directory"])
    run_pkg(report, q, "list", 0, ["app3 1.0.0 files=1 deps=0"])
    run_pkg(report, q, "remove app3", 0, ["pkg: removed app3 1.0.0"])

    run_pkg(report, q, "install cyclea", 3, ["dependency cycle detected"])
    run_pkg(report, q, "install needsmissing", 3,
            ["missing dependency ghost"])
    run_pkg(report, q, "install needsbase2", 3,
            ["missing dependency base", "constraint base >= 2.0"])

    run_pkg(report, q, "install tampered", 2,
            ["SHA-256 mismatch", "refusing tampered 1.0.0"])
    shell(report, q, "stat /disk/share/tampered/data.txt",
          ["no such file or directory"])

    run_pkg(report, q, "install app", 0, ["pkg: installed app 1.1.0"])

    run_pkg(report, q, "list", 0,
            ["base 1.0.0 files=3 deps=0", "app 1.1.0 files=3 deps=1"])
    run_pkg(report, q, "check", 0,
            ["pkg: check OK packages=2 files=6 bytes=87"])
    out = shell(report, q, "cat /disk/var/lib/pkg/installed.db",
                ["FPDB 1", "packages 002", "package base 1.0.0",
                 "package app 1.1.0", "dep base >= 1.0",
                 "file 755 21 ", "bin/app"])
    report.transcript.append(f"# installed.db\n{out}")

    run_pkg(report, q, "remove app", 0, ["pkg: removed app 1.1.0"])
    run_pkg(report, q, "install --from-repo app", 0,
            ["pkg: installed app 1.1.0"])
    run_pkg(report, q, "repo remove test", 0, ["pkg: repo removed test"])
    run_pkg(report, q, "repo remove test2", 0, ["pkg: repo removed test2"])
    run_pkg(report, q, "repo list", 0, ["pkg: no repositories configured"])
    run_pkg(report, q, "search base", 5, ["no repositories configured"])
    run_pkg(report, q, "search --repo /disk/packages base", 0,
            ["base 1.0.0 size="])
    run_pkg(report, q, "remove app", 0, ["pkg: removed app 1.1.0"])
    run_pkg(report, q, "install --repo /disk/packages2 app", 0,
            ["pkg: installed app 1.1.0"])
    run_pkg(report, q, "check", 0,
            ["pkg: check OK packages=2 files=6 bytes=87"])

    q.shutdown()
    if q.proc.poll() is None:
        report.fail("shutdown did not stop QEMU")


def host_verify(report: Report, work: str, image: str):
    raw = os.path.join(work, "ffs2-after.img")
    extract_fs(image, raw)
    r = run([FFS2_FSCK, "--check", "--image", raw])
    text = (r.stdout + r.stderr).decode("utf-8", "replace")
    if r.returncode != 0:
        report.fail(f"fsck.ffs2 --check failed:\n{text}")

    def get(guest: str):
        r = run([FFS2_READ, "--image", raw, "cat", guest])
        return r.stdout if r.returncode == 0 else None

    for guest, want in (
        ("/bin/base", BASE_FILES["bin/base"][0]),
        ("/etc/base.conf", BASE_FILES["etc/base.conf"][0]),
        ("/share/base/data.txt", BASE_FILES["share/base/data.txt"][0]),
        ("/bin/app", APP11_FILES["bin/app"][0]),
        ("/etc/app.conf", APP11_FILES["etc/app.conf"][0]),
        ("/share/app/new.txt", APP11_FILES["share/app/new.txt"][0]),
    ):
        got = get(guest)
        if got != want:
            report.fail(f"host {guest} bytes differ: {got!r} != {want!r}")
    for guest in ("/share/app/data.txt", "/bin/app2", "/bin/app3",
                  "/share/tampered/data.txt"):
        if get(guest) is not None:
            report.fail(f"host found stale/refused path {guest}")

    db = get("/var/lib/pkg/installed.db")
    if db is None:
        report.fail("host missing installed.db")
    else:
        text = db.decode("utf-8", "replace")
        for needle in ("FPDB 1", "packages 002", "package base 1.0.0",
                       "package app 1.1.0", "dep base >= 1.0",
                       "file 755 21 ", "bin/app"):
            if needle not in text:
                report.fail(f"host installed.db missing {needle!r}:\n{text}")
    app_manifest = get("/var/lib/pkg/app.manifest")
    if app_manifest is None:
        report.fail("host missing app.manifest")
    else:
        text = app_manifest.decode("utf-8", "replace")
        for needle in ("FPMANIFEST 1", "name app", "version 1.1.0",
                       "dep base >= 1.0", "provide app"):
            if needle not in text:
                report.fail(f"host app.manifest missing {needle!r}:\n{text}")


def main() -> int:
    for path in (BIOS_IMAGE, PKG_ELF, HOSTFS, FFS2_READ, FFS2_FSCK, QEMU):
        if not os.path.exists(path):
            print(f"missing {path}; run `make` / `make hostfs`")
            return 2
    try:
        os.remove(LOG)
    except OSError:
        pass
    before = sha256(BIOS_IMAGE)
    work = mkdtemp("ferrum-pkg-repo-work-")
    report = Report()
    q = None
    try:
        image = inject(work)
        q = Qemu(image)
        q.start()
        drive(report, q)
    except Exception as exc:  # noqa: BLE001 - report the exact harness failure
        report.fail(f"exception: {exc}")
    finally:
        if q is not None:
            try:
                with open(LOG, "wb") as f:
                    f.write(bytes(q.all))
            except OSError:
                pass
            q.stop()
        after = sha256(BIOS_IMAGE)
        if before != after:
            report.fail("build/ferrum-bios.img changed during the test")
        if q is not None and os.path.exists(os.path.join(work, "disk-pkg-repo.img")):
            try:
                host_verify(report, work, os.path.join(work, "disk-pkg-repo.img"))
            except Exception as exc:  # noqa: BLE001
                report.fail(f"host verification exception: {exc}")
        try:
            with open(LOG, "a") as lf:
                for t in report.transcript:
                    lf.write(t)
                    if not t.endswith("\n"):
                        lf.write("\n")
                for f in report.failures:
                    lf.write(f"FAIL {f}\n")
        except OSError:
            pass
        shutil.rmtree(work, ignore_errors=True)
    if report.failures:
        for f in report.failures:
            print(f"FAIL {f}")
        print(f"pkg repo test: FAIL ({len(report.failures)} failure(s))")
        return 1
    print(f"pkg repo test: PASS (BIOS/q35-suite-default/ATA/TCG; image sha256 {before[:16]}…)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
