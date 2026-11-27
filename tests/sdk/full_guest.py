#!/usr/bin/env python3
"""Guest gate for the full runtime: musl C, libc++, pthreads (BIOS and UEFI).

Builds four probes against the full runtime and runs them inside FerrumOS:

  c_full        ISO C (printf floats/qsort/bsearch/strtod/ctype/div/sqrt)
                and POSIX I/O (open/read/stat/opendir/readdir/unlink/getcwd)
  cxx_full      libc++ exceptions (5 frames unwound with destructors), RTTI,
                vector/string/map/unique_ptr/function/sort
  threads       4 pthreads, shared pthread_mutex_t, counter=4000
  cxx_threads   4 std::thread, std::mutex, std::condition_variable

This is the host-built half of the SDK; the compiler-in-the-guest half is
tests/sdk/cc_guest.py.  Requires `make sdk-musl`.

Usage:
    python3 tests/sdk/full_guest.py [--mode bios|uefi|both] [--timeout N]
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
MUSL = os.path.join(SDK, "build", "musl")
CXX = os.path.join(SDK, "build", "cxx")
LLVM = os.path.join(ROOT, "third_party", "llvm")
TARGET = "x86_64-unknown-none"
CC = os.environ.get("FERRUM_CC", "clang")
CXX_CC = os.environ.get("FERRUM_CXX", "clang++")
OUT = os.path.join(SDK, "build", "full")

CASES = [
    ("c_full", [
        "1 string=[musl]",
        "2 qsort=012345",
        "3 float=3.250000",
        "4 ints=-42 42 ff 10",
        "7 ptr=",
        "12 strtod=2500.000",
        "15 bsearch=found",
        "16 open=",
        "17 read=6 [abcdef]",
        "18 stat=",
        "19 readdir=found",
        "20 errno=No such file or directory",
        "21 getcwd=",
        "MUSL-FULL OK",
    ]),
    ("cxx_full", [
        "caught runtime_error: deep throw",
        "after catch live=0",
        "caught string: string exception",
        "typeid=7Derived name=Derived dynamic_cast=ok",
        "vector sorted: 1 2 3 4 5",
        "map alpha=1 beta=2",
        "string=hello, world size=12",
        "lambda f(21)=42",
        "min=1 max=5 count_if_even=2",
        "CXX-FULL OK",
    ]),
    ("threads", [
        "join 0 -> 0",
        "join 3 -> 30",
        "counter=4000",
        "THREADS OK",
    ]),
    ("cxx_threads", [
        "counter=2000",
        "cv done=1",
        "CXX-THREADS OK",
    ]),
]


class Fail(Exception):
    pass


def builtins() -> str:
    res = subprocess.run([CC, f"--target={TARGET}", "-print-resource-dir"],
                         check=True, stdout=subprocess.PIPE, text=True).stdout.strip()
    for cand in (os.path.join(res, "lib", "linux", "libclang_rt.builtins-x86_64.a"),
                 os.path.join(res, "lib", "libclang_rt.builtins-x86_64.a")):
        if os.path.exists(cand):
            return cand
    raise Fail("compiler-rt builtins archive not found")


def run(cmd, what):
    proc = subprocess.run(cmd, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                          text=True)
    if proc.returncode != 0:
        raise Fail(f"{what} failed:\n{proc.stdout[-4000:]}")


def build() -> None:
    if not os.path.exists(os.path.join(MUSL, "libc.a")):
        raise Fail("musl runtime missing; run `make sdk-musl`")
    for lib in ("libc++.a", "libc++abi.a", "libunwind.a"):
        if not os.path.exists(os.path.join(CXX, lib)):
            raise Fail(f"{lib} missing; run `make sdk-musl`")
    os.makedirs(OUT, exist_ok=True)
    crt0 = os.path.join(OUT, "crt0.o")
    run([CC, f"--target={TARGET}", "-c",
         os.path.join(ROOT, "third_party", "musl", "ferrum", "crt0.S"),
         "-o", crt0], "crt0")

    base = ["--target=" + TARGET, "-ffreestanding", "-fno-builtin",
            "-fno-stack-protector", "-fno-pic", "-fno-pie", "-mno-red-zone",
            "-mcmodel=large", "-O2", "-D_GNU_SOURCE"]
    cflags = base + ["-nostdinc", "-isystem", os.path.join(MUSL, "include")]
    cxxflags = base + ["-nostdinc++", "-D_LIBCPP_HAS_MUSL_LIBC",
                       "-isystem", os.path.join(CXX, "include"),
                       "-isystem", os.path.join(LLVM, "libcxx", "include"),
                       "-isystem", os.path.join(MUSL, "include"),
                       "-fexceptions", "-frtti"]
    link = [CC, f"--target={TARGET}", "-fuse-ld=lld", "-nostdlib", "-static",
            "-Wl,-T," + os.path.join(SDK, "lib", "ferrum.ld"),
            "-Wl,--build-id=none", "-Wl,-z,noexecstack"]

    def compile_link(src, flags, libs, name):
        obj = os.path.join(OUT, name + ".o")
        cc = CXX_CC if src.endswith((".cpp", ".cc")) else CC
        run([cc] + flags + ["-c", os.path.join(HERE, "full", src), "-o", obj],
            f"compile {src}")
        cmd = link + [crt0, obj] + libs + ["-o", os.path.join(OUT, name)]
        run(cmd, f"link {name}")

    c_libs = ["-Wl,--start-group", os.path.join(MUSL, "libc.a"), "-Wl,--end-group",
              builtins()]
    cxx_libs = ["-Wl,--start-group",
                os.path.join(CXX, "libc++.a"),
                os.path.join(CXX, "libc++abi.a"),
                os.path.join(CXX, "libunwind.a"),
                os.path.join(MUSL, "libc.a"),
                "-Wl,--end-group", builtins()]
    compile_link("c_full.c", cflags, c_libs, "c_full")
    compile_link("threads.c", cflags, c_libs, "threads")
    compile_link("cxx_full.cpp", cxxflags, cxx_libs, "cxx_full")
    compile_link("cxx_threads.cpp", cxxflags, cxx_libs, "cxx_threads")


def build_image(work: str) -> str:
    for path in (sg.FS_BASE, sg.KERNEL, sg.STAGE1, sg.STAGE2, sg.ESP):
        sg.need(path)
    fs = os.path.join(work, "ferrumfs.img")
    shutil.copyfile(sg.FS_BASE, fs)
    args = [os.path.join(ROOT, "hostfs", "target", "release", "hostfs"),
            "--image", fs]
    for name, _markers in CASES:
        args += ["--put", os.path.join(OUT, name), f"/bin/{name}"]
    subprocess.run(args, check=True, stdout=subprocess.DEVNULL,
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
        for name, markers in CASES:
            s.serial.send(f"run /disk/bin/{name}")
            text = s.serial.read_until(sg.PROMPT, timeout).decode("utf-8", "replace")
            transcript += text.encode()
            if "run: error" in text:
                return False, f"{mode}: {name}: {text.strip()[-400:]}", bytes(transcript)
            if not re.search(r"run: pid \d+ exited \(0\)", text):
                return False, f"{mode}: {name}: non-zero exit\n{text[-1200:]}", bytes(transcript)
            missing = [m for m in markers if m not in text]
            if missing:
                return False, f"{mode}: {name}: missing {missing}\n{text[-1600:]}", bytes(transcript)
        health = transcript.decode("utf-8", "replace")
        for bad in ("PANIC", "panic:", "[user fault]", "linux: fault"):
            if bad in health:
                return False, f"{mode}: kernel fault marker {bad!r}", bytes(transcript)
        s.serial.send("shutdown")
        s.serial.read_until(b"", 20)
        return True, (f"{mode}: PASS (musl ISO C/POSIX, libc++ exceptions+RTTI, "
                      f"pthreads, std::thread)"), bytes(transcript)
    finally:
        s.stop()


def main(argv):
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--mode", choices=("bios", "uefi", "both"), default="both")
    ap.add_argument("--timeout", type=float, default=300.0)
    ap.add_argument("--keep", action="store_true")
    args = ap.parse_args(argv[1:])
    modes = ["bios", "uefi"] if args.mode == "both" else [args.mode]
    work = tempfile.mkdtemp(prefix="ferrum-sdk-full-",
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
            log = os.path.join(ROOT, "build", f"sdk-full-{mode}.log")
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
        print(f"SDK-FULL-GUEST: FAIL ({failures})")
        return 1
    print(f"SDK-FULL-GUEST: PASS ({len(modes)} firmware target(s))")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
