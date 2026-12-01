#!/usr/bin/env python3
"""Optional OpenTUI (Rust binding) flex gate on a real PTY.

The shipping flex is the native `/bin/flex` covered by `make test-tui`.  This
gate builds and runs a separate Linux-ABI OpenTUI implementation from
`tests/tui/opentui-flex`, injects it into a disposable FFS2 image, and drives
it through `/bin/otuiprobe` (a native PTY parent that uses SYS_SPAWN_LINUX).

OpenTUI's native archive is built by Zig and published for Linux glibc/musl;
there is no FerrumOS-native archive.  The gate therefore needs an extracted
upstream release:

    curl -LO https://github.com/anomalyco/opentui/releases/download/v0.9.12/\
opentui-native-v0.9.12-linux-x64-musl.zip
    python3 -m zipfile -e opentui-native-v0.9.12-linux-x64-musl.zip \
        /tmp/opentui-native
    OPENTUI_LIB_DIR=/tmp/opentui-native python3 tests/tui/opentui_test.py

A prebuilt static binary can be supplied with OPENTUI_FLEX_BIN to skip Cargo.
Set OPENTUI_TEST_MODES=bios,uefi to run the UEFI boot too.
"""
from __future__ import annotations

import hashlib
import os
import shutil
import subprocess
import sys
import tempfile

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
BUILD = os.path.join(ROOT, "build")
APP_DIR = os.path.join(ROOT, "tests", "tui", "opentui-flex")
APP_NAME = "flex-opentui"
PROBE = os.path.join(BUILD, "user", "otuiprobe.elf")
QEMU = os.path.join(ROOT, "tools", "test_qemu.py")
MKDISK = os.path.join(ROOT, "tools", "mkdisk.py")
HOSTFS = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")

CASES = f"""
run /disk/bin/otuiprobe
expect:OTUI-OK RAW
expect:OTUI-OK READY
expect:OTUI-OK ART
expect:OTUI-OK PANEL
expect:OTUI-OK NET
expect:OTUI-OK HEALTH
expect:OTUI-OK QUIT
expect:OTUI-RESULT PASS
shutdown
"""

MARKERS = [
    (b"OTUI-OK RAW", "the child never entered raw terminal mode"),
    (b"OTUI-OK READY", "OpenTUI did not paint the FLEX header"),
    (b"OTUI-OK ART", "wordmark/online banner missing"),
    (b"OTUI-OK PANEL", "system panel (MEM) missing"),
    (b"OTUI-OK NET", "network panel missing"),
    (b"OTUI-OK HEALTH", "health line missing"),
    (b"OTUI-OK QUIT", "q did not exit 0 or termios was not restored"),
    (b"OTUI-RESULT PASS", "probe did not pass"),
]


def need(path: str, why: str) -> None:
    if not os.path.exists(path):
        raise SystemExit(f"opentui: missing {path}: {why}")


def build_app() -> str:
    prebuilt = os.environ.get("OPENTUI_FLEX_BIN")
    if prebuilt:
        if not os.path.isfile(prebuilt):
            raise SystemExit(f"opentui: OPENTUI_FLEX_BIN={prebuilt!r} is not a file")
        return os.path.abspath(prebuilt)

    lib = os.environ.get("OPENTUI_LIB_DIR")
    if not lib:
        raise SystemExit(
            "opentui: SKIP: set OPENTUI_LIB_DIR to an extracted "
            "opentui-native-v0.9.12-linux-x64-musl archive\n"
            "  (or set OPENTUI_FLEX_BIN to an already-built static binary).\n"
            "  See the header of tests/tui/opentui_test.py."
        )
    lib = os.path.abspath(lib)
    for name in ("libopentui.a", "opentui.h"):
        if not os.path.isfile(os.path.join(lib, name)):
            raise SystemExit(
                f"opentui: {lib} has no {name}; extract "
                "opentui-native-v0.9.12-linux-x64-musl.zip there"
            )

    target = os.path.join(BUILD, "opentui-flex-target")
    env = dict(os.environ)
    env["OPENTUI_LIB_DIR"] = lib
    env["CARGO_TARGET_DIR"] = target
    print(f"== OpenTUI: cargo build (linux-musl, native archive {lib})",
          flush=True)
    r = subprocess.run(
        [
            "cargo", "build", "--release", "--locked",
            "--target", "x86_64-unknown-linux-musl",
        ],
        cwd=APP_DIR,
        env=env,
        check=False,
    )
    if r.returncode != 0:
        raise SystemExit(
            "opentui: cargo build failed; the static Linux target needs "
            "`rustup target add x86_64-unknown-linux-musl`"
        )
    exe = os.path.join(
        target, "x86_64-unknown-linux-musl", "release", APP_NAME
    )
    need(exe, "cargo reported success but produced no binary")
    return exe


def elf_checks(exe: str) -> None:
    out = subprocess.run(
        ["readelf", "-h", "-l", "-d", exe],
        check=True, capture_output=True, text=True,
    ).stdout
    if "EXEC (Executable file)" not in out and "DYN (Position-Independent" not in out:
        raise SystemExit("opentui: executable is not an x86_64 ELF")
    if "INTERP" in out:
        raise SystemExit("opentui: unexpected PT_INTERP; expected static-pie")
    if "(NEEDED)" in out:
        raise SystemExit("opentui: unexpected DT_NEEDED; expected static-pie")
    if "Linux" not in out and "UNIX" not in out:
        raise SystemExit("opentui: unexpected ELF OSABI")
    size = os.path.getsize(exe)
    with open(exe, "rb") as fh:
        digest = hashlib.sha256(fh.read()).hexdigest()[:16]
    print(f"== OpenTUI binary: {size} bytes, sha256 {digest}", flush=True)


def prepare_disk(exe: str, work: str, mode: str) -> str:
    fs = os.path.join(work, f"ffs2-{mode}.img")
    shutil.copyfile(os.path.join(BUILD, "ffs2.img"), fs)
    for host, guest in (
        (exe, f"/bin/{APP_NAME}"),
        (PROBE, "/bin/otuiprobe"),
    ):
        subprocess.run(
            [HOSTFS, "--image", fs, "--put", host, guest],
            check=True, stdout=subprocess.DEVNULL,
        )
    disk = os.path.join(work, f"disk-{mode}.img")
    cmd = [
        sys.executable, MKDISK,
        "--stage1", os.path.join(BUILD, "stage1.bin"),
        "--stage2", os.path.join(BUILD, "stage2.bin"),
        "--kernel", os.path.join(BUILD, "kernel.bin"),
        "--fs", fs,
        "--out", disk,
    ]
    if mode == "uefi":
        cmd += ["--efi", os.path.join(BUILD, "efi-fat.img")]
    subprocess.run(cmd, check=True, stdout=subprocess.DEVNULL)
    return disk


def run_mode(exe: str, work: str, mode: str) -> bool:
    need(os.path.join(BUILD, "kernel.bin"), "run make")
    need(os.path.join(BUILD, "ffs2.img"), "run make")
    need(os.path.join(BUILD, "ferrum-bios.img"), "run make")
    if mode == "uefi":
        need(os.path.join(BUILD, "efi-fat.img"), "run make")
    need(PROBE, "run make (builds user/programs/otuiprobe.rs)")
    need(HOSTFS, "run make hostfs")
    disk = prepare_disk(exe, work, mode)
    cases = os.path.join(work, f"cases-{mode}.txt")
    with open(cases, "w") as f:
        f.write(CASES)
    log = os.path.join(work, f"opentui-{mode}.log")
    shot = os.path.join(work, f"opentui-{mode}.ppm")
    env = dict(os.environ)
    env["QEMU_SLOTS"] = env.get("QEMU_SLOTS", "1")
    cmd = [
        sys.executable, QEMU,
        "--image", disk,
        "--mode", mode,
        "--commands", cases,
        "--timeout", os.environ.get("OPENTUI_TIMEOUT", "1500"),
        "--boot-timeout", os.environ.get("OPENTUI_BOOT_TIMEOUT", "600"),
        "--log", log,
        "--screenshot", shot,
        "--settle-quiet", "0.2",
    ]
    print(f"== OpenTUI: {mode} boot + PTY", flush=True)
    r = subprocess.run(cmd, cwd=ROOT, env=env, check=False)
    ok = r.returncode == 0
    if ok:
        with open(log, "rb") as f:
            data = f.read()
        missing = [why for marker, why in MARKERS if marker not in data]
        if missing:
            ok = False
            print("opentui: serial transcript is missing:", file=sys.stderr)
            for why in missing:
                print(f"  - {why}", file=sys.stderr)
    if not ok:
        print(f"opentui: {mode} FAILED; log: {log}", file=sys.stderr)
        try:
            with open(log, "r", errors="replace") as f:
                print(f.read()[-12000:], file=sys.stderr)
        except OSError:
            pass
    else:
        print(f"  PASS {mode}: OpenTUI flex through a real PTY, q exit, "
              "termios restore", flush=True)
    return ok


def main() -> int:
    if shutil.which("cargo") is None:
        raise SystemExit("opentui: cargo not found")
    exe = build_app()
    elf_checks(exe)
    modes = [
        m.strip()
        for m in os.environ.get("OPENTUI_TEST_MODES", "bios").split(",")
        if m.strip()
    ]
    work = tempfile.mkdtemp(
        prefix="ferrum-opentui-",
        dir=os.environ.get("TEST_TMPDIR") or None,
    )
    try:
        ok = True
        for mode in modes:
            if mode not in ("bios", "uefi"):
                raise SystemExit(f"opentui: unknown mode {mode!r}")
            if not run_mode(exe, work, mode):
                ok = False
        if ok:
            print("OpenTUI flex: PASS", flush=True)
            return 0
        print("OpenTUI flex: FAIL", file=sys.stderr)
        return 1
    finally:
        shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
