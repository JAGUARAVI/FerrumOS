#!/usr/bin/env python3
"""Native node-identity gate: `SYS_STAT_META` and `readdir` after the u32 widen.

VFS node indices moved from `u16` to `u32` and the node cache stopped being a
fixed 1024-entry array, so the native syscall surface that carries node
identities had to widen with it.  The name-width fix then changed the
`Dirent` wire stride: v2 is 272 bytes with a 256-byte name buffer.  This gate
boots a real guest, runs the freestanding `statmeta_probe.rs` program through
the native ABI, and rejects any truncation, instability or type misreport:

  * `Dirent` is 272 bytes with `name`/`kind`/`version`/`node`/`size` at their
    documented v2 offsets (`0`/`256`/`260`/`264`); `version` is 2.
  * `FsMeta.ino` is non-zero and identical across two calls for every entry.
  * `readdir`'s `node` is non-zero for every entry.
  * `kind` is the documented 0/1/2/3 split, and a directory entry's
    `kind == 1` agrees with its own metadata.
  * A directory with >1100 live entries (the dynamic-node case) pushes the
    node table past the old 1024-entry ceiling, so at least one reported node
    index is above 1024 and every reported node index is distinct — a
    truncation of a wide id into 16 bits would collide.  On a tree without
    the dynamic node table the probe prints `STATMETA-SKIP wide-index` and the
    runner reports that one case as SKIP, never as PASS.
  * A 200-byte and a 255-byte component create, list at full length and read
    back through a 512-byte path sargument; a 256-byte create is
    `ENAMETOOLONG`; a legacy 80-byte `readdir` of that directory is
    `ENAMETOOLONG` rather than a truncated record.

Usage:
  python3 tests/fs/statmeta_test.py [bios|uefi]

One QEMU guest at a time (this host has no /dev/kvm).
"""
from __future__ import annotations

import os
import shutil
import subprocess
import sys
import tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
BUILD = os.path.join(ROOT, "build")
PROBE_SRC = os.path.join(HERE, "statmeta_probe.rs")
BIOS = os.path.join(BUILD, "ferrum-bios.img")
UEFI = os.path.join(BUILD, "ferrum-uefi.img")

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

# Every marker the probe must print for a pass.  `STATMETA-RESULT PASS` is
# the summary; the per-behaviour lines make a failure point at one rule.
REQUIRED = [
    "STATMETA-OK layout",
    "STATMETA-OK readdir-etc",
    "STATMETA-OK kind-file",
    "STATMETA-OK kind-directory",
    "STATMETA-OK kind-other",
    "STATMETA-OK kind-symlink",
    "STATMETA-OK symlink-target",
    "STATMETA-OK dirent-version",
    "STATMETA-OK dirent-node-nonzero",
    "STATMETA-OK long-name-v2",
    "STATMETA-OK long-name-v1-refused",
    "STATMETA-OK long-name-256-refused",
    "STATMETA-OK meta-ino-nonzero",
    "STATMETA-OK meta-ino-stable",
    "STATMETA-OK meta-kind-range",
    "STATMETA-OK meta-header",
    "STATMETA-OK walk-stock-dirs",
    "STATMETA-RESULT PASS",
]

# The wide-index case additionally requires these when the dynamic node table
# is present; they are checked separately because the case is skipped on a
# tree that still has the fixed 1024-entry cache.
WIDE_REQUIRED = [
    "STATMETA-OK dirent-node-above-1024",
    "STATMETA-OK dirent-node-distinct",
    "STATMETA-OK wide-index-walk",
]


class Fail(Exception):
    pass


def run(cmd, **kw):
    return subprocess.run(cmd, capture_output=True, text=True, check=False, **kw)


def build_probe(work: str) -> str:
    env = dict(os.environ)
    env["PATH"] = env.get("HOME", "/root") + "/.cargo/bin:" + env.get("PATH", "")
    out = os.path.join(work, "statmeta_probe")
    r = run(["rustc", *RUSTC_COMMON, "-o", out, PROBE_SRC], env=env)
    if r.returncode != 0:
        raise Fail(f"probe build failed:\n{r.stderr[-4000:]}")
    validate = os.path.join(ROOT, "user", "validate.sh")
    v = run([validate, "--mode", "static", out])
    if v.returncode != 0:
        raise Fail(f"probe validation failed:\n{v.stdout[-2000:]}{v.stderr[-2000:]}")
    return out


def build_hostfs() -> str:
    exe = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
    if os.path.exists(exe):
        return exe
    env = dict(os.environ)
    env["PATH"] = env.get("HOME", "/root") + "/.cargo/bin:" + env.get("PATH", "")
    subprocess.run(["cargo", "build", "--release"], cwd=os.path.join(ROOT, "hostfs"),
                   check=True, env=env, stdout=subprocess.DEVNULL)
    return exe


def make_disk(work: str, probe: str, mode: str) -> str:
    base = BIOS if mode == "bios" else UEFI
    for path in (os.path.join(BUILD, "ffs2.img"), os.path.join(BUILD, "kernel.bin"),
                 os.path.join(BUILD, "stage1.bin"), os.path.join(BUILD, "stage2.bin"),
                 os.path.join(BUILD, "efi-fat.img"), base):
        if not os.path.exists(path):
            raise Fail(f"missing build artifact {path}; run make")
    fs = os.path.join(work, f"ffs2-{mode}.img")
    shutil.copyfile(os.path.join(BUILD, "ffs2.img"), fs)
    hostfs = build_hostfs()
    r = run([hostfs, "--image", fs, "--put", probe, "/bin/statmeta"])
    if r.returncode != 0:
        raise Fail(f"hostfs put failed:\n{r.stdout[-2000:]}{r.stderr[-2000:]}")
    disk = os.path.join(work, f"disk-{mode}.img")
    r = run([
        sys.executable, os.path.join(ROOT, "tools", "mkdisk.py"),
        "--stage1", os.path.join(BUILD, "stage1.bin"),
        "--stage2", os.path.join(BUILD, "stage2.bin"),
        "--kernel", os.path.join(BUILD, "kernel.bin"),
        "--efi", os.path.join(BUILD, "efi-fat.img"),
        "--fs", fs, "--out", disk, "--size-mb", "512",
    ])
    if r.returncode != 0:
        raise Fail(f"mkdisk failed:\n{r.stdout[-2000:]}{r.stderr[-2000:]}")
    # The kernel embeds the initrd and can outgrow the fixed gap before the
    # ESP; this rewrites the payloads and moves the ESP only if needed.
    r = run([
        sys.executable, os.path.join(ROOT, "tests", "net", "fix_layout.py"),
        "--image", disk,
        "--kernel", os.path.join(BUILD, "kernel.bin"),
        "--esp", os.path.join(BUILD, "efi-fat.img"),
        "--size-mb", "512",
    ])
    if r.returncode != 0:
        raise Fail(f"fix_layout failed:\n{r.stdout[-2000:]}{r.stderr[-2000:]}")
    return disk


def run_one(mode: str, log: str) -> tuple[bool, str, str]:
    """Returns (passed, message, status) where status is PASS/SKIP/FAIL."""
    work = tempfile.mkdtemp(prefix=f"ferrum-statmeta-{mode}-", dir=os.environ.get("TEST_TMPDIR", "/dev/shm"))
    cases = os.path.join(work, "cases.txt")
    try:
        probe = build_probe(work)
        disk = make_disk(work, probe, mode)
        with open(cases, "w") as f:
            f.write("run /disk/bin/statmeta\nexpect:STATMETA-RESULT PASS\nshutdown\n")
        cmd = [
            sys.executable, os.path.join(ROOT, "tools", "test_qemu.py"),
            "--image", disk, "--mode", mode, "--commands", cases,
            "--timeout", "600", "--log", log,
        ]
        try:
            proc = subprocess.run(cmd, cwd=ROOT, capture_output=True, text=True, timeout=1800)
        except subprocess.TimeoutExpired:
            return False, f"{mode}: timeout", "FAIL"
        out = (proc.stdout or "")
        try:
            text = open(log, errors="replace").read()
        except OSError:
            text = ""
        if proc.returncode != 0:
            return False, f"{mode}: harness exit {proc.returncode}\n{out[-2500:]}", "FAIL"
        if "RESULT: PASS" not in out:
            return False, f"{mode}: harness RESULT not PASS\n{out[-2500:]}", "FAIL"
        for bad in ("STATMETA-FAIL", "STATMETA-RESULT FAIL", "PANIC", "panic"):
            if bad in text:
                lines = [ln for ln in text.splitlines() if bad in ln]
                return False, f"{mode}: failure marker {bad}: {lines[:8]}", "FAIL"
        missing = [m for m in REQUIRED if m not in text]
        if missing:
            return False, f"{mode}: missing markers: {missing}", "FAIL"
        wide = "STATMETA-OK wide-index-walk" in text
        if wide:
            missing_wide = [m for m in WIDE_REQUIRED if m not in text]
            if missing_wide:
                return False, f"{mode}: missing wide-index markers: {missing_wide}", "FAIL"
            return True, f"{mode}: PASS (wide-index >1024 proven, {len(REQUIRED) + len(WIDE_REQUIRED)} markers)", "PASS"
        if "STATMETA-SKIP wide-index" in text:
            return (
                True,
                f"{mode}: PASS for stock indices, wide-index SKIPPED "
                "(tree has no dynamic node table; rerun after the vfs merge)",
                "SKIP",
            )
        return False, f"{mode}: wide-index case neither passed nor skipped", "FAIL"
    finally:
        shutil.rmtree(work, ignore_errors=True)


def main() -> int:
    only = sys.argv[1] if len(sys.argv) > 1 else None
    modes = [("bios", BIOS), ("uefi", UEFI)]
    if only:
        modes = [m for m in modes if m[0] == only]
        if not modes:
            print(f"unknown mode {only!r} (use bios or uefi)")
            return 2
    failures = 0
    skips = 0
    for mode, _ in modes:
        log = os.path.join(BUILD, f"statmeta-{mode}.log")
        ok, msg, status = run_one(mode, log)
        print(("PASS " if ok else "FAIL ") + msg)
        if ok and status == "SKIP":
            skips += 1
        if not ok:
            failures += 1
        elif os.path.exists(log):
            print(f"  log: {log}")
    if failures:
        print(f"STATMETA: FAIL ({failures} firmware target(s))")
        return 1
    if skips:
        print(f"STATMETA: PASS with {skips} wide-index SKIP(s)")
    else:
        print(f"STATMETA: PASS ({len(modes)} firmware target(s))")
    return 0


if __name__ == "__main__":
    sys.exit(main())
