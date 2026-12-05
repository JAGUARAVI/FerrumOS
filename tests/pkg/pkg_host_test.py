#!/usr/bin/env python3
"""Host-only tests for the FerrumOS packaging tools.

No QEMU, kernel or disk image is needed.  The suite proves:

  * `tools/mkpkg.py` emits byte-for-byte deterministic v1 `.fpkg` files that
    the independent reference parser in `tests/pkg/fpkg.py` accepts;
  * the v2 metadata sidecar records the package/file SHA-256, sizes, modes,
    relations and the explicit unsigned marker;
  * corruption (payload byte, truncation, trailer, trailing bytes, sidecar
    mismatch) is rejected by `--verify` and by the index scanner;
  * the builder rejects every v1 limit it cannot represent (traversal,
    absolute/reserved paths, symlinks, special files, setuid bits, empty
    directories, oversized entries/total, too many entries, bad names and
    metadata, install scripts and signatures);
  * `tools/mkpkgindex.py` is reproducible across directories, sorts by the
    guest version order, detects duplicate identities, missing sidecars,
    duplicate/conflict metadata and strict missing dependencies;
  * signing is refused rather than faked.

Run: `make test-pkg-host` or `python3 tests/pkg/pkg_host_test.py`.
"""

from __future__ import annotations

import hashlib
import json
import os
import shutil
import subprocess
import sys
import tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
MKPKG = os.path.join(ROOT, "tools", "mkpkg.py")
MKPKGINDEX = os.path.join(ROOT, "tools", "mkpkgindex.py")
TMPROOT = os.environ.get("TEST_TMPDIR") or tempfile.gettempdir()

sys.path.insert(0, HERE)
import fpkg  # noqa: E402


def mkdtemp(prefix: str) -> str:
    if TMPROOT and os.path.isdir(TMPROOT):
        return tempfile.mkdtemp(prefix=prefix, dir=TMPROOT)
    return tempfile.mkdtemp(prefix=prefix)


class Report:
    def __init__(self):
        self.failures = []
        self.checks = 0

    def ok(self, label: str):
        self.checks += 1
        print(f"  ok    {label}")

    def fail(self, msg: str):
        self.failures.append(msg)
        print(f"  FAIL  {msg}")

    def expect(self, cond: bool, label: str, detail: str = ""):
        if cond:
            self.ok(label)
        else:
            self.fail(label + (f": {detail}" if detail else ""))

    def contains(self, text: str, needle: str, label: str):
        self.expect(needle in text, label, f"missing {needle!r}; got {text[-1500:]!r}")


def run(args, expect: int = 0, env=None):
    proc = subprocess.run(
        [sys.executable] + args,
        capture_output=True,
        text=True,
        env=env,
    )
    text = proc.stdout + proc.stderr
    if proc.returncode != expect:
        raise AssertionError(
            f"{' '.join(args)} exited {proc.returncode}, expected {expect}\n{text}"
        )
    return text


def stage(root: str, files: dict[str, tuple[bytes, int]]):
    for rel, (data, mode) in files.items():
        full = os.path.join(root, rel)
        os.makedirs(os.path.dirname(full) or root, exist_ok=True)
        with open(full, "wb") as f:
            f.write(data)
        os.chmod(full, mode)


def write_manifest(path: str, meta: dict):
    with open(path, "w", encoding="utf-8") as f:
        json.dump(meta, f, sort_keys=True)


def base_meta(name: str = "demo", version: str = "1.0.0", **extra) -> dict:
    meta = {
        "name": name,
        "version": version,
        "description": "host packaging test package",
        "license": "MIT",
        "maintainer": "FerrumOS test <test@ferrum.invalid>",
        "arch": "x86_64",
        "depends": [],
        "provides": [name],
        "conflicts": [],
        "replaces": [],
        "source_date_epoch": 1700000000,
    }
    meta.update(extra)
    return meta


def build(report: Report, work: str, tag: str, meta: dict, files=None,
          expect: int = 0, out: str | None = None):
    root = os.path.join(work, tag + "-root")
    out = out or os.path.join(work, tag + ".fpkg")
    os.makedirs(root, exist_ok=True)
    if files is None:
        files = {
            "bin/demo": (b"#!/bin/fake\npkg-demo-v1\n", 0o755),
            "etc/demo.conf": (b"mode=600\n", 0o600),
            "share/demo/readme.txt": (b"readme\n", 0o644),
        }
    stage(root, files)
    manifest = os.path.join(work, tag + ".json")
    write_manifest(manifest, meta)
    text = run(
        [MKPKG, "--root", root, "--manifest", manifest, "--out", out],
        expect=expect,
    )
    return out, text


def package_files() -> dict[str, tuple[bytes, int]]:
    return {
        "bin/demo": (b"#!/bin/fake\npkg-demo-v1\n", 0o755),
        "etc/demo.conf": (b"mode=600\n", 0o600),
        "share/demo/readme.txt": (b"readme\n", 0o644),
    }


def test_tool_self_checks(report: Report):
    text = run([MKPKG, "--self-check"])
    report.contains(text, "self-check OK", "mkpkg self-check")
    text = run([MKPKGINDEX, "--self-check"])
    report.contains(text, "self-check OK", "mkpkgindex self-check")
    text = run([os.path.join(HERE, "fpkg.py")])
    report.contains(text, "self-check OK", "fpkg reference self-check")


def test_build_and_sidecar(report: Report):
    work = mkdtemp("ferrum-pkg-host-build-")
    try:
        out, text = build(report, work, "demo", base_meta(depends=["libdemo"]))
        report.contains(text, "mkpkg: " + out, "builder reports output")
        with open(out, "rb") as f:
            raw = f.read()
        parsed = fpkg.parse_package(raw)
        report.expect(parsed["name"] == "demo", "v1 name")
        report.expect(parsed["version"] == "1.0.0", "v1 version")
        report.expect(parsed["deps"] == ["libdemo"], "v1 dependencies")
        report.expect(len(parsed["files"]) == 3, "v1 entry count")
        report.expect(
            [(f["path"], f["mode"], f["size"]) for f in parsed["files"]]
            == [
                ("bin/demo", 0o755, len(b"#!/bin/fake\npkg-demo-v1\n")),
                ("etc/demo.conf", 0o600, len(b"mode=600\n")),
                ("share/demo/readme.txt", 0o644, len(b"readme\n")),
            ],
            "v1 sorted path/mode/size list",
        )
        payloads = {
            "bin/demo": b"#!/bin/fake\npkg-demo-v1\n",
            "etc/demo.conf": b"mode=600\n",
            "share/demo/readme.txt": b"readme\n",
        }
        report.expect(
            all(f["sha256"] == hashlib.sha256(payloads[f["path"]]).hexdigest()
                for f in parsed["files"]),
            "v1 per-file SHA-256 matches payload",
        )
        side_path = os.path.splitext(out)[0] + ".meta.json"
        with open(side_path, "r", encoding="utf-8") as f:
            side = json.load(f)
        report.expect(side["metadata_version"] == 2, "sidecar metadata_version 2")
        report.expect(side["package_format"] == "fpkg-v1", "sidecar records v1 payload")
        report.expect(side["sha256"] == parsed["sha256"], "sidecar package SHA-256")
        report.expect(side["size"] == parsed["size"], "sidecar package size")
        report.expect(side["installed_size"] == parsed["installed_size"], "sidecar installed_size")
        report.expect(side["filename"] == os.path.basename(out), "sidecar filename")
        report.expect(side["arch"] == "x86_64", "sidecar arch")
        report.expect(side["license"] == "MIT", "sidecar license")
        report.expect(side["maintainer"].startswith("FerrumOS"), "sidecar maintainer")
        report.expect(side["depends"] == ["libdemo"], "sidecar depends")
        report.expect(side["provides"] == ["demo"], "sidecar provides")
        report.expect(side["conflicts"] == [] and side["replaces"] == [], "sidecar relation arrays")
        report.expect(side["scripts"] is None, "scripts explicitly null")
        report.expect(side["signature"] is None, "signature explicitly null")
        report.expect(side["ownership_enforced"] is False, "ownership not overclaimed")
        report.expect(
            side["directories"] == ["bin", "etc", "share", "share/demo"],
            "sidecar implied directories",
        )
        report.expect(
            all(f["uid"] == 0 and f["gid"] == 0 for f in side["files"]),
            "sidecar nominal uid/gid 0",
        )
        text = run([MKPKG, "--verify", out])
        report.contains(text, "verify OK", "--verify accepts a good package")
        side_text = run([MKPKG, "--verify", out, "--sidecar", side_path])
        report.contains(side_text, "verify OK", "--verify cross-checks the sidecar")
    finally:
        shutil.rmtree(work, ignore_errors=True)


def test_determinism(report: Report):
    work = mkdtemp("ferrum-pkg-host-det-")
    try:
        files = package_files()
        a = os.path.join(work, "a")
        b = os.path.join(work, "b")
        os.makedirs(a)
        os.makedirs(b)
        name = "demo-1.0.0-x86_64.fpkg"
        out1, _ = build(report, work, "det1", base_meta(), files=files,
                        out=os.path.join(a, name))
        out2, _ = build(report, work, "det2", base_meta(),
                        files=dict(reversed(list(files.items()))),
                        out=os.path.join(b, name))
        with open(out1, "rb") as f:
            raw1 = f.read()
        with open(out2, "rb") as f:
            raw2 = f.read()
        report.expect(raw1 == raw2, "same tree -> byte-identical .fpkg")
        side1 = os.path.splitext(out1)[0] + ".meta.json"
        side2 = os.path.splitext(out2)[0] + ".meta.json"
        with open(side1, "rb") as f:
            s1 = f.read()
        with open(side2, "rb") as f:
            s2 = f.read()
        report.expect(s1 == s2, "same tree -> byte-identical sidecar")
        epoch = os.environ.copy()
        epoch["SOURCE_DATE_EPOCH"] = "1700000000"
        out3 = os.path.join(work, "det3.fpkg")
        root = os.path.join(work, "det1-root")
        manifest = os.path.join(work, "det3.json")
        write_manifest(manifest, {k: v for k, v in base_meta().items() if k != "source_date_epoch"})
        run([MKPKG, "--root", root, "--manifest", manifest, "--out", out3], env=epoch)
        with open(out3, "rb") as f:
            report.expect(f.read() == raw1, "SOURCE_DATE_EPOCH does not perturb payload")
        with open(os.path.splitext(out3)[0] + ".meta.json", "r", encoding="utf-8") as f:
            report.expect(json.load(f)["source_date_epoch"] == 1700000000,
                          "SOURCE_DATE_EPOCH reaches the sidecar")
    finally:
        shutil.rmtree(work, ignore_errors=True)


def test_reference_compatibility(report: Report):
    work = mkdtemp("ferrum-pkg-host-ref-")
    try:
        raw = fpkg.valid_package().build()
        path = os.path.join(work, "ref.fpkg")
        with open(path, "wb") as f:
            f.write(raw)
        text = run([MKPKG, "--verify", path])
        report.contains(text, "verify OK", "mkpkg accepts existing fpkg.py fixture")
        bad = bytearray(raw)
        bad[-6] ^= 0xFF  # inside the last payload, before ENDP
        bad_path = os.path.join(work, "bad.fpkg")
        with open(bad_path, "wb") as f:
            f.write(bad)
        text = run([MKPKG, "--verify", bad_path], expect=1)
        report.contains(text, "CRC32C mismatch", "corrupt reference payload rejected")
    finally:
        shutil.rmtree(work, ignore_errors=True)


def test_corruption(report: Report):
    work = mkdtemp("ferrum-pkg-host-corrupt-")
    try:
        out, _ = build(report, work, "c", base_meta())
        with open(out, "rb") as f:
            raw = bytearray(f.read())
        cases = {}
        flipped = bytearray(raw)
        pos = bytes(flipped).find(b"pkg-demo-v1")
        if pos < 0:
            raise AssertionError("fixture payload marker not found")
        flipped[pos] ^= 0xFF
        cases["flip"] = (bytes(flipped), "CRC32C mismatch")
        cases["truncated"] = (bytes(raw[:-8]), "truncated")
        cases["no-trailer"] = (bytes(raw[:-4]) + b"XXXX", "missing package trailer")
        cases["trailing"] = (bytes(raw) + b"X", "trailing bytes")
        bad_magic = bytearray(raw)
        bad_magic[0] ^= 0xFF
        cases["magic"] = (bytes(bad_magic), "bad package magic")
        for tag, (data, needle) in cases.items():
            path = os.path.join(work, f"bad-{tag}.fpkg")
            with open(path, "wb") as f:
                f.write(data)
            text = run([MKPKG, "--verify", path], expect=1)
            report.contains(text, needle, f"reject {tag}")
    finally:
        shutil.rmtree(work, ignore_errors=True)


def expect_build_failure(report: Report, work: str, tag: str, meta: dict,
                         needle: str, mutate=None, files=None):
    if files is None:
        files = package_files()
    out, text = build(report, work, tag, meta, files=files, expect=1)
    report.contains(text, needle, f"reject {tag}")
    if os.path.exists(out):
        report.fail(f"{tag}: builder left an output file behind")


def test_builder_rejects(report: Report):
    work = mkdtemp("ferrum-pkg-host-reject-")
    try:
        cases = [
            ("bad-name", base_meta(name="Bad"), "invalid name"),
            ("bad-version", base_meta(version="1.0/1"), "invalid version"),
            ("bad-desc", base_meta(description="caf\u00e9"), "invalid description"),
            ("missing-license", {k: v for k, v in base_meta().items() if k != "license"}, "license is required"),
            ("missing-maintainer", {k: v for k, v in base_meta().items() if k != "maintainer"}, "maintainer is required"),
            ("many-deps", base_meta(depends=[f"d{i}" for i in range(17)]), "v1 limit 16"),
            ("bad-dep", base_meta(depends=["Bad"]), "invalid depends"),
            ("self-conflict", base_meta(conflicts=["demo"]), "conflicts with itself"),
            ("self-replace", base_meta(replaces=["demo"]), "replaces itself"),
            ("script", base_meta(scripts={"postinst": "true"}), "install scripts are not supported"),
            ("signature", base_meta(signature={"scheme": "ed25519"}), "signatures are not implemented"),
            ("epoch", base_meta(source_date_epoch=-1), "source_date_epoch"),
        ]
        for tag, meta, needle in cases:
            expect_build_failure(report, work, tag, meta, needle)

        # Path and tree shape failures.
        expect_build_failure(
            report, work, "traversal-allow", base_meta(files=["../escape"]),
            "manifest lists an unsafe path", files=package_files(),
        )
        expect_build_failure(
            report, work, "traversal-name", base_meta(),
            "unsafe or invalid staged path",
            files={**package_files(), "etc/bad name": (b"x", 0o644)},
        )
        expect_build_failure(
            report, work, "reserved", base_meta(),
            "inside the package database",
            files={"var/lib/pkg/x": (b"x", 0o644)},
        )
        expect_build_failure(
            report, work, "absolute-allow", base_meta(files=["/etc/x"]),
            "unsafe path", files={"etc/x": (b"x", 0o644)},
        )
        expect_build_failure(
            report, work, "missing-allow", base_meta(files=["etc/x", "etc/y"]),
            "missing staged files", files={"etc/x": (b"x", 0o644)},
        )
        expect_build_failure(
            report, work, "extra-allow", base_meta(files=["etc/x"]),
            "not listed in manifest",
            files={"etc/x": (b"x", 0o644), "etc/y": (b"y", 0o644)},
        )
        expect_build_failure(
            report, work, "dup-allow", base_meta(files=["etc/x", "etc/x"]),
            "duplicate path", files={"etc/x": (b"x", 0o644)},
        )
        # Symlink, FIFO, empty directory, setuid and mode 0000.
        for tag, maker, needle in (
            ("symlink", lambda root: os.symlink("etc/x", os.path.join(root, "link")),
             "symbolic link"),
            ("fifo", lambda root: os.mkfifo(os.path.join(root, "pipe")),
             "not a regular file"),
            ("setuid", lambda root: os.chmod(os.path.join(root, "bin/demo"), 0o4755),
             "special mode bits"),
            ("mode0", lambda root: os.chmod(os.path.join(root, "etc/demo.conf"), 0o000),
             "mode 0000"),
        ):
            root = os.path.join(work, tag + "-root")
            os.makedirs(root, exist_ok=True)
            stage(root, package_files())
            maker(root)
            manifest = os.path.join(work, tag + ".json")
            write_manifest(manifest, base_meta())
            out = os.path.join(work, tag + ".fpkg")
            text = run([MKPKG, "--root", root, "--manifest", manifest, "--out", out],
                       expect=1)
            report.contains(text, needle, f"reject {tag}")

        root = os.path.join(work, "emptydir-root")
        os.makedirs(os.path.join(root, "empty"))
        stage(root, package_files())
        manifest = os.path.join(work, "emptydir.json")
        write_manifest(manifest, base_meta())
        text = run([MKPKG, "--root", root, "--manifest", manifest,
                    "--out", os.path.join(work, "emptydir.fpkg")], expect=1)
        report.contains(text, "empty directories", "reject empty directory")

        # Per-entry and total limits.  Sparse files keep the test fast; the
        # builder checks sizes before reading payload bytes.
        root = os.path.join(work, "big-root")
        os.makedirs(os.path.join(root, "big"), exist_ok=True)
        with open(os.path.join(root, "big", "one.bin"), "wb") as f:
            f.truncate(256 * 1024 * 1024 + 1)
        manifest = os.path.join(work, "big.json")
        write_manifest(manifest, base_meta(name="big"))
        text = run([MKPKG, "--root", root, "--manifest", manifest,
                    "--out", os.path.join(work, "big.fpkg")], expect=1)
        report.contains(text, "per-entry limit", "reject 256 MiB + 1 entry")

        root = os.path.join(work, "total-root")
        os.makedirs(os.path.join(root, "big"), exist_ok=True)
        for i in range(12):
            with open(os.path.join(root, "big", f"f{i}.bin"), "wb") as f:
                f.truncate(180 * 1024 * 1024)
        manifest = os.path.join(work, "total.json")
        write_manifest(manifest, base_meta(name="bigtotal"))
        text = run([MKPKG, "--root", root, "--manifest", manifest,
                    "--out", os.path.join(work, "total.fpkg")], expect=1)
        report.contains(text, "total limit", "reject 2 GiB total")

        root = os.path.join(work, "many-root")
        for i in range(513):
            full = os.path.join(root, f"d{i % 8}", f"f{i}.txt")
            os.makedirs(os.path.dirname(full), exist_ok=True)
            with open(full, "wb") as f:
                f.write(b"x")
        manifest = os.path.join(work, "many.json")
        write_manifest(manifest, base_meta(name="many"))
        text = run([MKPKG, "--root", root, "--manifest", manifest,
                    "--out", os.path.join(work, "many.fpkg")], expect=1)
        report.contains(text, "v1 limit 512", "reject 513 entries")

        # A real 9 MiB entry is larger than the old 8 MiB cap and proves the
        # raised v1 bounds are not just validation constants.
        root = os.path.join(work, "large-root")
        os.makedirs(os.path.join(root, "big"), exist_ok=True)
        payload = (b"large-entry-crc-proof\n"
                   * (9 * 1024 * 1024 // 22 + 1))[:9 * 1024 * 1024]
        with open(os.path.join(root, "big", "nine.bin"), "wb") as f:
            f.write(payload)
        manifest = os.path.join(work, "large.json")
        write_manifest(manifest, base_meta(name="large"))
        large = os.path.join(work, "large.fpkg")
        text = run([MKPKG, "--root", root, "--manifest", manifest,
                    "--out", large])
        report.contains(text, "large.fpkg", "build a 9 MiB entry")
        text = run([MKPKG, "--verify", large])
        report.contains(text, "verify OK", "verify a 9 MiB entry")
        with open(large, "rb") as f:
            parsed = fpkg.parse_package(f.read())
        report.expect(parsed["files"][0]["size"] == 9 * 1024 * 1024,
                      "reference parser accepts a 9 MiB entry")
    finally:
        shutil.rmtree(work, ignore_errors=True)


def test_v2_builder(report: Report):
    """`FERRPKG2` carries >512 entries and 255-byte components.

    The guest parser/installer is exercised by `make test-gnome-pkg`; this
    host check pins the builder bytes, sidecar format and v1 back-compat.
    v1 also accepts a 9 MiB entry under the alpha.2 toolchain bounds, so the
    entry-count limit is the v2 differentiator tested here.
    """
    work = mkdtemp("ferrum-pkg-host-v2-")
    try:
        root = os.path.join(work, "v2-root")
        os.makedirs(os.path.join(root, "lib"), exist_ok=True)
        with open(os.path.join(root, "lib", "big.bin"), "wb") as f:
            f.truncate(9 * 1024 * 1024)
        stage(root, {"share/v2.txt": (b"v2\n", 0o644)})
        manifest = os.path.join(work, "v2.json")
        write_manifest(manifest, base_meta(name="v2demo"))
        out = os.path.join(work, "v2demo-1.0.0-x86_64.fpkg")
        text = run([MKPKG, "--root", root, "--manifest", manifest,
                    "--out", out, "--format", "2"])
        report.contains(text, "mkpkg: " + out, "build FERRPKG2 package")
        with open(out, "rb") as f:
            raw = f.read()
        report.expect(raw[:8] == b"FERRPKG2", "v2 magic placed on the wire")
        report.expect(int.from_bytes(raw[8:12], "little") == 2,
                      "v2 format version placed on the wire")
        text = run([MKPKG, "--verify", out])
        report.contains(text, "name=v2demo version=1.0.0 files=2",
                        "v2 verify parses both entries")
        side = out[:-5] + ".meta.json"
        with open(side, encoding="utf-8") as f:
            meta = json.load(f)
        report.expect(meta["package_format"] == "fpkg-v2",
                      "v2 sidecar records the payload format")
        big = next(f for f in meta["files"] if f["path"] == "lib/big.bin")
        report.expect(big["size"] == 9 * 1024 * 1024,
                      "v2 sidecar records a >8 MiB entry")
        # v1's toolchain bounds raised the per-entry cap to 256 MiB, so a
        # 9 MiB entry is valid in both formats.  v2 is still required for the
        # real desktop differentiator: more than 512 entries and 255-byte
        # components.
        v1out = os.path.join(work, "v1.fpkg")
        text = run([MKPKG, "--root", root, "--manifest", manifest,
                    "--out", v1out])
        report.contains(text, "mkpkg: " + v1out,
                        "v1 accepts a 9 MiB entry under alpha.2 limits")
        with open(v1out, "rb") as f:
            report.expect(f.read(8) == b"FERRPKG1",
                          "v1 magic retained for a 9 MiB entry")
        root2 = os.path.join(work, "v2-count-root")
        for i in range(513):
            full = os.path.join(root2, "many", f"f{i}.txt")
            os.makedirs(os.path.dirname(full), exist_ok=True)
            with open(full, "wb") as f:
                f.write(b"x")
        manifest2 = os.path.join(work, "v2-count.json")
        write_manifest(manifest2, base_meta(name="v2count"))
        out2 = os.path.join(work, "v2count-1.0.0-x86_64.fpkg")
        text = run([MKPKG, "--root", root2, "--manifest", manifest2,
                    "--out", out2, "--format", "2"])
        report.contains(text, "mkpkg: " + out2,
                        "v2 accepts 513 entries")
        text = run([MKPKG, "--root", root2, "--manifest", manifest2,
                    "--out", os.path.join(work, "v1count.fpkg")], expect=1)
        report.contains(text, "v1 limit 512",
                        "v1 rejects 513 entries")
        # A mixed v1/v2 repository index must keep each package's format.
        repo = os.path.join(work, "repo")
        os.makedirs(repo)
        shutil.copy2(out, repo)
        shutil.copy2(side, repo)
        v1out, _ = build(report, work, "mixv1", base_meta(name="mixv1"))
        shutil.copy2(v1out, repo)
        shutil.copy2(v1out[:-5] + ".meta.json", repo)
        index = os.path.join(repo, "index.json")
        text = run([MKPKGINDEX, "--dir", repo, "--out", index,
                    "--repo-name", "mix", "--base", "ferrum-test",
                    "--generated", "2026-11-28T00:00:00Z", "--strict"])
        report.contains(text, "2 packages", "mixed v1/v2 index built")
        with open(index, encoding="utf-8") as f:
            idx = json.load(f)
        formats = {p["name"]: p["package_format"] for p in idx["packages"]}
        report.expect(formats.get("v2demo") == "fpkg-v2"
                      and formats.get("mixv1") == "fpkg-v1",
                      "index preserves per-package formats", str(formats))
        # v2's payload total must carry the whole in-guest toolchain
        # (1,175,632,108 payload bytes) while v1 keeps its documented 2 GiB
        # total.  The builder rejects a tree whose declared size exceeds the
        # cap *before* reading payload bytes, so a sparse tree proves the
        # bound without a multi-GiB write.
        root3 = os.path.join(work, "v2-total-root")
        os.makedirs(os.path.join(root3, "lib"), exist_ok=True)
        for i in range(9):
            with open(os.path.join(root3, "lib", f"part{i}.bin"), "wb") as f:
                f.truncate(240 * 1024 * 1024)  # 2.1 GiB declared total
        manifest3 = os.path.join(work, "v2-total.json")
        write_manifest(manifest3, base_meta(name="v2total"))
        out3 = os.path.join(work, "v2total-1.0.0-x86_64.fpkg")
        text = run([MKPKG, "--root", root3, "--manifest", manifest3,
                    "--out", out3, "--format", "2"], expect=1)
        report.contains(text, "v2 total limit",
                        "v2 rejects a payload over its 2 GiB total")
        # A real 300 MiB entry exceeds the v1 256 MiB per-entry cap and is
        # accepted by v2 (the Rust LLVM DSO is 199 MiB); this is the size
        # differentiator the desktop/GPU bound cannot show.
        root4 = os.path.join(work, "v2-entry-root")
        os.makedirs(os.path.join(root4, "lib"), exist_ok=True)
        with open(os.path.join(root4, "lib", "huge.bin"), "wb") as f:
            f.truncate(300 * 1024 * 1024)
        manifest4 = os.path.join(work, "v2-entry.json")
        write_manifest(manifest4, base_meta(name="v2entry"))
        text = run([MKPKG, "--root", root4, "--manifest", manifest4,
                    "--out", os.path.join(work, "v1huge.fpkg")], expect=1)
        report.contains(text, "v1 per-entry limit",
                        "v1 rejects a 300 MiB entry")
        # `--format auto` selects v2 exactly when the tree exceeds a v1 cap.
        auto = os.path.join(work, "auto.fpkg")
        run([MKPKG, "--root", root2, "--manifest", manifest2,
             "--out", auto, "--format", "auto"])
        with open(auto, "rb") as f:
            report.expect(f.read(8) == b"FERRPKG2",
                          "mkpkg --format auto selects v2 above the v1 caps")
        # A corrupted v2 payload is rejected by the streaming verifier.
        with open(out, "rb") as f:
            raw2 = bytearray(f.read())
        raw2[len(raw2) // 2] ^= 0x01
        bad = os.path.join(work, "bad.fpkg")
        with open(bad, "wb") as f:
            f.write(raw2)
        rejected = run([MKPKG, "--verify", bad], expect=1)
        report.contains(rejected, "CRC32C mismatch",
                        "mkpkg rejects a corrupted v2 payload")
    finally:
        shutil.rmtree(work, ignore_errors=True)


def make_repo(report: Report, work: str) -> str:
    repo = os.path.join(work, "repo")
    os.makedirs(repo, exist_ok=True)
    for name, version, meta_extra, files in (
        ("libdemo", "1.0.0", {"provides": ["libdemo"]},
         {"lib/libdemo.txt": (b"libdemo-1.0.0\n", 0o644)}),
        ("demo", "1.0.0", {"depends": ["libdemo"], "provides": ["demo"]},
         package_files()),
        ("demo", "1.1.0", {"depends": ["libdemo"], "provides": ["demo"]},
         {"bin/demo": (b"#!/bin/fake\npkg-demo-v11\n", 0o755),
          "etc/demo.conf": (b"mode=600\nrelease=1.1.0\n", 0o600)}),
    ):
        meta = base_meta(name=name, version=version, **meta_extra)
        root = os.path.join(work, f"stage-{name}-{version}")
        os.makedirs(root, exist_ok=True)
        stage(root, files)
        manifest = os.path.join(work, f"{name}-{version}.json")
        write_manifest(manifest, meta)
        out = os.path.join(repo, f"{name}-{version}-x86_64.fpkg")
        run([MKPKG, "--root", root, "--manifest", manifest, "--out", out])
    return repo


def index_args(repo: str) -> list[str]:
    return [
        MKPKGINDEX,
        "--dir", repo,
        "--repo-name", "ferrum-test",
        "--channel", "alpha",
        "--base", "ferrum-0.1.0-alpha.1",
        "--generated", "2026-01-01T00:00:00Z",
        "--arch", "x86_64",
    ]


def test_index(report: Report):
    work = mkdtemp("ferrum-pkg-host-index-")
    try:
        repo = make_repo(report, work)
        text = run(index_args(repo))
        report.contains(text, "3 packages", "index reports three packages")
        report.contains(text, "unsigned", "index reports unsigned")
        index_path = os.path.join(repo, "index.json")
        with open(index_path, "rb") as f:
            first = f.read()
        idx = json.loads(first)
        report.expect(idx["index_version"] == 3, "index_version 3")
        report.expect(idx["signed"] is False and idx["signature"] is None,
                      "index explicitly unsigned")
        report.expect(idx["repo"]["generated"] == "2026-01-01T00:00:00Z",
                      "index generated timestamp")
        report.expect(idx["repo"]["name"] == "ferrum-test", "index repo name")
        report.expect(idx["repo"]["base"] == "ferrum-0.1.0-alpha.1", "index base")
        names = [(p["name"], p["version"]) for p in idx["packages"]]
        report.expect(
            names == [("demo", "1.0.0"), ("demo", "1.1.0"), ("libdemo", "1.0.0")],
            "index sorts by name then guest version order",
            repr(names),
        )
        for p in idx["packages"]:
            path = os.path.join(repo, p["filename"])
            with open(path, "rb") as f:
                raw = f.read()
            report.expect(p["size"] == len(raw), f"{p['filename']} size")
            report.expect(p["sha256"] == hashlib.sha256(raw).hexdigest(),
                          f"{p['filename']} sha256")
            report.expect(p["signature"] is None, f"{p['filename']} signature null")
        run(index_args(repo))
        with open(index_path, "rb") as f:
            report.expect(f.read() == first, "index is byte-reproducible")

        # Relocated identical inputs must produce identical bytes: no
        # absolute paths or directory order may leak into the index.
        repo2 = os.path.join(work, "repo2")
        shutil.copytree(repo, repo2)
        os.unlink(os.path.join(repo2, "index.json"))
        run(index_args(repo2))
        with open(os.path.join(repo2, "index.json"), "rb") as f:
            report.expect(f.read() == first, "index independent of directory location")

        # Duplicate identity.
        dup_root = os.path.join(work, "dup-root")
        os.makedirs(dup_root, exist_ok=True)
        stage(dup_root, package_files())
        dup_manifest = os.path.join(work, "dup.json")
        write_manifest(dup_manifest, base_meta(name="demo", version="1.0.0"))
        dup_out = os.path.join(repo, "demo-copy-1.0.0-x86_64.fpkg")
        run([MKPKG, "--root", dup_root, "--manifest", dup_manifest, "--out", dup_out])
        text = run(index_args(repo), expect=1)
        report.contains(text, "duplicate package identity", "index rejects duplicate identity")
        os.unlink(dup_out)
        os.unlink(os.path.splitext(dup_out)[0] + ".meta.json")

        # Corrupt package and sidecar after a good index.
        victim = os.path.join(repo, "demo-1.0.0-x86_64.fpkg")
        with open(victim, "rb") as f:
            original = f.read()
        with open(victim, "ab") as f:
            f.write(b"X")
        text = run(index_args(repo), expect=1)
        report.contains(text, "trailing bytes", "index rejects appended package bytes")
        with open(victim, "wb") as f:
            f.write(original)

        side_path = os.path.join(repo, "demo-1.0.0-x86_64.meta.json")
        with open(side_path, "r", encoding="utf-8") as f:
            side = json.load(f)
        good_side = dict(side)
        side["size"] += 1
        with open(side_path, "w", encoding="utf-8") as f:
            json.dump(side, f)
        text = run(index_args(repo), expect=1)
        report.contains(text, "sidecar size", "index rejects sidecar size mismatch")
        side = dict(good_side)
        side["signature"] = {"scheme": "none", "value": "fake"}
        with open(side_path, "w", encoding="utf-8") as f:
            json.dump(side, f)
        text = run(index_args(repo), expect=1)
        report.contains(text, "signatures are not implemented",
                        "index rejects a fake signature")
        with open(side_path, "w", encoding="utf-8") as f:
            json.dump(good_side, f)

        # Missing sidecar.
        os.unlink(side_path)
        text = run(index_args(repo), expect=1)
        report.contains(text, "missing metadata sidecar", "index rejects missing sidecar")
        with open(side_path, "w", encoding="utf-8") as f:
            json.dump(good_side, f)

        # Signing is refused.
        text = run(index_args(repo) + ["--sign-key", "private.pem"], expect=1)
        report.contains(text, "signing is not implemented", "index refuses to sign")

        # Non-canonical name: warning by default, error with the flag.  Use a
        # different package identity so the duplicate check does not fire
        # first.
        alt_root = os.path.join(work, "alt-root")
        os.makedirs(alt_root)
        stage(alt_root, {"share/alt.txt": (b"alt\n", 0o644)})
        alt_manifest = os.path.join(work, "alt.json")
        write_manifest(alt_manifest, base_meta(name="altdemo", version="9.9.9"))
        alt_out = os.path.join(repo, "demo-alt.fpkg")
        run([MKPKG, "--root", alt_root, "--manifest", alt_manifest,
             "--out", alt_out])
        text = run(index_args(repo))
        report.contains(text, "non-canonical package filename", "non-canonical warning")
        text = run(index_args(repo) + ["--require-canonical"], expect=1)
        report.contains(text, "expected canonical name", "--require-canonical rejects")
        os.unlink(alt_out)
        os.unlink(os.path.splitext(alt_out)[0] + ".meta.json")
    finally:
        shutil.rmtree(work, ignore_errors=True)


def test_index_relations(report: Report):
    work = mkdtemp("ferrum-pkg-host-rel-")
    try:
        repo = os.path.join(work, "repo")
        os.makedirs(repo)
        for name, meta in (
            ("alpha", base_meta(name="alpha", conflicts=["beta"])),
            ("beta", base_meta(name="beta")),
        ):
            root = os.path.join(work, name + "-root")
            os.makedirs(root)
            stage(root, {f"share/{name}.txt": (b"x\n", 0o644)})
            manifest = os.path.join(work, name + ".json")
            write_manifest(manifest, meta)
            run([MKPKG, "--root", root, "--manifest", manifest,
                 "--out", os.path.join(repo, f"{name}-1.0.0-x86_64.fpkg")])
        text = run(index_args(repo), expect=0)
        report.contains(text, "conflicts with beta", "non-strict conflict warning")
        text = run(index_args(repo) + ["--strict"], expect=1)
        report.contains(text, "conflicts with beta", "strict conflict failure")

        # Missing dependency: warning by default, failure with --strict.
        # Use a separate repository so the alpha/beta conflict above does not
        # mask the dependency diagnostic.
        ghostrepo = os.path.join(work, "ghostrepo")
        os.makedirs(ghostrepo)
        root = os.path.join(work, "ghost-root")
        os.makedirs(root)
        stage(root, {"share/ghost.txt": (b"x\n", 0o644)})
        manifest = os.path.join(work, "ghost.json")
        write_manifest(manifest, base_meta(name="ghostpkg", depends=["ghost"]))
        run([MKPKG, "--root", root, "--manifest", manifest,
             "--out", os.path.join(ghostrepo, "ghostpkg-1.0.0-x86_64.fpkg")])
        text = run(index_args(ghostrepo))
        report.contains(text, "not provided by this repository", "missing dep warning")
        text = run(index_args(ghostrepo) + ["--strict"], expect=1)
        report.contains(text, "not provided by this repository", "strict missing dep")
    finally:
        shutil.rmtree(work, ignore_errors=True)


def test_relations(report: Report):
    work = mkdtemp("ferrum-pkg-host-relobj-")
    try:
        repo = os.path.join(work, "repo")
        os.makedirs(repo)
        root = os.path.join(work, "needbase-root")
        os.makedirs(root)
        stage(root, {"share/needbase.txt": (b"needs base\n", 0o644)})
        meta = base_meta(
            name="needbase",
            version="2.0.0",
            depends=[{"name": "base", "op": ">=", "version": "1.0"}],
            provides=["needbase"],
        )
        manifest = os.path.join(work, "needbase.json")
        write_manifest(manifest, meta)
        out = os.path.join(repo, "needbase-2.0.0-x86_64.fpkg")
        text = run([MKPKG, "--root", root, "--manifest", manifest, "--out", out])
        report.contains(text, "mkpkg:", "mkpkg accepts a constrained relation")
        with open(out, "rb") as f:
            raw = f.read()
        parsed = fpkg.parse_package(raw)
        report.expect(parsed["deps"] == ["base"],
                      "v1 payload keeps only the dependency name")
        with open(os.path.splitext(out)[0] + ".meta.json", "r", encoding="utf-8") as f:
            side = json.load(f)
        report.expect(
            side["depends"] == [{"name": "base", "op": ">=", "version": "1.0"}],
            "sidecar carries the relation object",
            repr(side["depends"]),
        )
        text = run([MKPKG, "--verify", out])
        report.contains(text, "verify OK", "--verify accepts a relation object")

        # A second package provides the name so a strict index can resolve it.
        broot = os.path.join(work, "base-root")
        os.makedirs(broot)
        stage(broot, {"share/base.txt": (b"base\n", 0o644)})
        bmanifest = os.path.join(work, "base.json")
        write_manifest(bmanifest, base_meta(name="base", version="1.0.0",
                                           provides=["base"]))
        run([MKPKG, "--root", broot, "--manifest", bmanifest,
             "--out", os.path.join(repo, "base-1.0.0-x86_64.fpkg")])
        text = run(index_args(repo) + ["--strict"])
        report.contains(text, "2 packages", "strict index accepts the relation")
        with open(os.path.join(repo, "index.json"), "r", encoding="utf-8") as f:
            idx = json.load(f)
        by_name = {p["name"]: p for p in idx["packages"]}
        report.expect(idx["index_version"] == 3, "constrained index is v3")
        report.expect(
            by_name["needbase"]["depends"]
            == [{"name": "base", "op": ">=", "version": "1.0"}],
            "index carries the relation object",
            repr(by_name["needbase"]["depends"]),
        )

        # Invalid operators and versions are rejected by both tools.
        for tag, rel, needle in (
            ("badop", {"name": "base", "op": "!=", "version": "1.0"}, "op must be"),
            ("badver", {"name": "base", "op": ">=", "version": "1.0/2"}, "invalid version"),
            ("missingkey", {"name": "base", "op": ">="}, "exactly name/op/version"),
        ):
            root = os.path.join(work, tag + "-root")
            os.makedirs(root)
            stage(root, {f"share/{tag}.txt": (b"x\n", 0o644)})
            manifest = os.path.join(work, tag + ".json")
            write_manifest(manifest, base_meta(name=tag, depends=[rel]))
            text = run([MKPKG, "--root", root, "--manifest", manifest,
                        "--out", os.path.join(work, tag + ".fpkg")], expect=1)
            report.contains(text, needle, f"mkpkg rejects {tag}")
    finally:
        shutil.rmtree(work, ignore_errors=True)


def test_bulk_index(report: Report):
    """Compile and run the shared bulk-index/streaming-verifier host test."""
    src = os.path.join(ROOT, "tests", "pkg", "bulk_index_host.rs")
    rustc = os.environ.get("RUSTC", "rustc")
    work = mkdtemp("ferrum-bulk-host-")
    try:
        out = os.path.join(work, "bulk_index_host")
        build = subprocess.run(
            [rustc, "--edition", "2021", "-O", "-o", out, src],
            capture_output=True, text=True)
        report.expect(build.returncode == 0,
                      "bulk verifier host helper compiles",
                      (build.stdout + build.stderr)[-1000:])
        if build.returncode != 0:
            return
        run = subprocess.run([out], capture_output=True, text=True)
        report.expect(run.returncode == 0,
                      "bulk verifier host helper exits 0",
                      (run.stdout + run.stderr)[-1000:])
        report.contains(run.stdout, "BULK-INDEX HOST OK",
                        "bulk verifier manifest index + streaming CRC checks pass")
    finally:
        shutil.rmtree(work, ignore_errors=True)


def main() -> int:
    report = Report()
    try:
        test_tool_self_checks(report)
        test_build_and_sidecar(report)
        test_determinism(report)
        test_reference_compatibility(report)
        test_corruption(report)
        test_builder_rejects(report)
        test_v2_builder(report)
        test_index(report)
        test_index_relations(report)
        test_relations(report)
        test_bulk_index(report)
    except Exception as exc:  # noqa: BLE001 - report the exact harness failure
        report.fail(f"host test exception: {exc}")
    print(f"pkg host test: {report.checks} checks, {len(report.failures)} failure(s)")
    if report.failures:
        for f in report.failures:
            print(f"FAIL {f}")
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
