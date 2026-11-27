#!/usr/bin/env python3
"""Guest gate for Rust `std` on the FerrumOS native ABI (BIOS and UEFI).

Builds tests/sdk/stdapp with `-Z build-std=std,panic_abort` for the
`x86_64-ferrum-std` target, links it with the SDK's musl port through
tools/ferrum-sdk/rust/link-ferrum-std.sh, then boots a disposable image and
runs it.  The program uses Vec, String, HashMap, std::thread + Mutex, std::fs
and println!.

Requires `make sdk-musl` (musl libc.a, libunwind, libc++abi) and the Rust
`rust-src` component.  The first build compiles std (~4 minutes); later builds
reuse target/.

Usage:
    python3 tests/sdk/std_guest.py [--mode bios|uefi|both] [--timeout N]
"""

from __future__ import annotations

import argparse
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import sdk_guest as sg  # noqa: E402

ROOT = sg.ROOT
SDK = os.path.join(ROOT, "tools", "ferrum-sdk")
TARGET = os.path.join(SDK, "rust", "x86_64-ferrum-std.json")
LINKER = os.path.join(SDK, "rust", "link-ferrum-std.sh")
APP = os.path.join(HERE, "stdapp")
BIN = os.path.join(APP, "target", "x86_64-ferrum-std", "release", "stdapp")

MARKERS = [
    "STD hello from FerrumOS",
    "vec len=1000 total=1498500",
    "string=hello, std len=10",
    "hashmap len=2 beta=2",
    "threads counter=1000",
    "fs read: written by Rust std",
    "STD OK",
]


class Fail(Exception):
    pass


def build() -> None:
    env = dict(os.environ)
    env["PATH"] = env.get("HOME", "/root") + "/.cargo/bin:" + env.get("PATH", "")
    env["RUSTC_BOOTSTRAP"] = "1"
    env["CARGO_TARGET_X86_64_FERRUM_STD_LINKER"] = LINKER
    if not os.path.exists(os.path.join(SDK, "build", "musl", "libc.a")):
        raise Fail("musl runtime missing; run `make sdk-musl`")
    cmd = ["cargo", "build", "--release", "-Z", "build-std=std,panic_abort",
           "-Zjson-target-spec", "--target", TARGET]
    proc = subprocess.run(
        cmd, cwd=APP, env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
        text=True)
    if proc.returncode != 0 and "unknown `-Z` flag specified: json-target-spec" in proc.stdout:
        # Cargo gained -Zjson-target-spec in a later nightly; older releases
        # accept a .json --target directly.  Retry without it so the same gate
        # runs on both toolchains.
        cmd.remove("-Zjson-target-spec")
        proc = subprocess.run(
            cmd, cwd=APP, env=env, stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT, text=True)
    if proc.returncode != 0:
        raise Fail("cargo build-std failed:\n" + proc.stdout[-4000:])
    if not os.path.exists(BIN):
        raise Fail(f"missing {BIN}")


def build_image(work: str) -> str:
    for path in (sg.FS_BASE, sg.KERNEL, sg.STAGE1, sg.STAGE2, sg.ESP):
        sg.need(path)
    fs = os.path.join(work, "ferrumfs.img")
    shutil.copyfile(sg.FS_BASE, fs)
    hostfs = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
    subprocess.run([hostfs, "--image", fs, "--put", BIN, "/bin/stdapp"],
                   check=True, stdout=subprocess.DEVNULL,
                   stderr=subprocess.DEVNULL)
    disk = os.path.join(work, "disk.img")
    subprocess.run(
        [sys.executable, os.path.join(ROOT, "tools", "mkdisk.py"),
         "--stage1", sg.STAGE1, "--stage2", sg.STAGE2, "--kernel", sg.KERNEL,
         "--efi", sg.ESP, "--fs", fs, "--out", disk],
        check=True, stdout=subprocess.DEVNULL)
    subprocess.run(
        [sys.executable, os.path.join(ROOT, "tests", "net", "fix_layout.py"),
         "--image", disk, "--kernel", sg.KERNEL, "--esp", sg.ESP,
         "--size-mb", "512"],
        check=True, stdout=subprocess.DEVNULL)
    return disk


def run_mode(mode: str, work: str, timeout: float):
    image = build_image(work)
    s = sg.Session(image, mode, work)
    transcript = bytearray()
    try:
        s.start()
        boot = s.serial.read_until(sg.PROMPT, 300)
        transcript += boot
        if b"FerrumOS" not in boot:
            return False, f"{mode}: kernel did not boot", bytes(transcript)
        s.serial.send("run /disk/bin/stdapp")
        text = s.serial.read_until(sg.PROMPT, timeout).decode("utf-8", "replace")
        transcript += text.encode()
        if not re.search(r"run: pid \d+ exited \(0\)", text):
            return False, f"{mode}: stdapp failed\n{text[-1200:]}", bytes(transcript)
        missing = [m for m in MARKERS if m not in text]
        if missing:
            return False, f"{mode}: missing {missing}\n{text[-1500:]}", bytes(transcript)
        for bad in ("PANIC", "panic:", "[user fault]", "linux: fault"):
            if bad in transcript.decode("utf-8", "replace"):
                return False, f"{mode}: kernel fault marker {bad!r}", bytes(transcript)
        s.serial.send("shutdown")
        s.serial.read_until(b"", 20)
        return True, f"{mode}: PASS (Rust std: Vec/String/HashMap/thread/fs/println)", bytes(transcript)
    finally:
        s.stop()


def main(argv):
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--mode", choices=("bios", "uefi", "both"), default="both")
    ap.add_argument("--timeout", type=float, default=300.0)
    ap.add_argument("--keep", action="store_true")
    args = ap.parse_args(argv[1:])
    modes = ["bios", "uefi"] if args.mode == "both" else [args.mode]
    work = tempfile.mkdtemp(prefix="ferrum-sdk-std-",
                            dir=os.environ.get("TEST_TMPDIR", "/dev/shm"))
    failures = 0
    try:
        build()
        for mode in modes:
            t0 = time.time()
            try:
                passed, msg, transcript = run_mode(mode, work, args.timeout)
            except (Fail, subprocess.CalledProcessError) as exc:
                passed, msg, transcript = False, f"{mode}: {exc}", b""
            log = os.path.join(ROOT, "build", f"sdk-std-{mode}.log")
            with open(log, "wb") as fh:
                fh.write(transcript)
            print(("PASS " if passed else "FAIL ") + msg)
            print(f"  log: {log}  ({time.time() - t0:.1f}s)")
            if not passed:
                failures += 1
    except Fail as exc:
        print(f"FAIL {exc}")
        failures += 1
    finally:
        if not args.keep:
            shutil.rmtree(work, ignore_errors=True)
    if failures:
        print(f"SDK-STD-GUEST: FAIL ({failures})")
        return 1
    print(f"SDK-STD-GUEST: PASS ({len(modes)} firmware target(s))")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
