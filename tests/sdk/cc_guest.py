#!/usr/bin/env python3
"""Guest gate for the in-guest C compiler (BIOS and UEFI).

This is the headline SDK test: the compiler itself runs inside FerrumOS.
Nothing on the host compiles the C programs.  The host only builds the
compiler binary and stages a sysroot into the disk image; the guest then runs

    run /disk/bin/tcc /disk/sdkcc/hello.c -o /disk/sdkcc/hello
    run /disk/sdkcc/hello

and the produced binary is executed by the same guest.

The compiler is TinyCC 0.9.28rc linked against the musl port (see
tools/ferrum-sdk/tcc/).  Its output is a static native ET_EXEC at
0x10000400000 with no interpreter, which the kernel's native loader accepts.

Usage:
    python3 tests/sdk/cc_guest.py [--mode bios|uefi|both] [--timeout N]
"""

from __future__ import annotations

import argparse
import os
import re
import shutil
import struct
import subprocess
import sys
import tempfile
import time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import sdk_guest as sg  # noqa: E402  (shared serial/session helpers)

ROOT = sg.ROOT
TCC_BUILD = os.path.join(ROOT, "tools", "ferrum-sdk", "build", "tcc")
TCC = os.path.join(TCC_BUILD, "tcc")
SYSROOT = os.path.join(TCC_BUILD, "sysroot")
SRC_DIR = os.path.join(HERE, "cc")
GUEST = "/disk/sdkcc"
GUEST_IMG = "/sdkcc"   # hostfs paths are relative to the FFS2 root

# (source files, output name, argv tail, required lines)
CASES = [
    (["hello.c"], "hello", [],
     ["hello from the in-guest tcc: argc=1",
      "argv[0]=/disk/sdkcc/hello"]),
    (["prog.c"], "prog", [],
     ["sorted: (1,1) (1,2) (2,3) (3,1)",
      "fnptr 20+22=42",
      "string=tcc-42 len=6",
      "mean=2.750 sqrt=1.4142",
      "file=written by a guest-compiled program",
      "sum=5050",
      "PROG OK"]),
    (["a.c", "b.c"], "ab", [],
     ["mul(6,7)=42", "MULTI OK"]),
]


class Fail(Exception):
    pass


def check_compiler_elf(path: str) -> None:
    """Host-side shape check: native static ET_EXEC, no interpreter."""
    with open(path, "rb") as fh:
        data = fh.read(64 + 56 * 16)
    if data[:4] != b"\x7fELF" or data[4] != 2:
        raise Fail(f"{path}: not an ELF64 image")
    e_type, e_machine, _ver, e_entry, e_phoff = struct.unpack_from(
        "<HHIQQQ", data, 16)[:5]
    if e_type != 2 or e_machine != 62:
        raise Fail(f"{path}: not ET_EXEC x86_64")
    if e_entry != 0x10000400000:
        raise Fail(f"{path}: entry {e_entry:#x} is not the native image base")
    e_phnum = struct.unpack_from("<H", data, 56)[0]
    for i in range(e_phnum):
        p_type = struct.unpack_from("<I", data, e_phoff + i * 56)[0]
        if p_type in (2, 3):  # PT_DYNAMIC, PT_INTERP
            raise Fail(f"{path}: dynamic/interpreter segment in the compiler")


def build_image(work: str) -> str:
    for path in (sg.FS_BASE, sg.KERNEL, sg.STAGE1, sg.STAGE2, sg.ESP):
        sg.need(path)
    if not os.path.exists(TCC):
        raise Fail(f"missing {TCC}; run tools/ferrum-sdk/tcc/build-guest-tcc.sh")
    if not os.path.isdir(SYSROOT):
        raise Fail(f"missing sysroot {SYSROOT}")
    check_compiler_elf(TCC)

    fs = os.path.join(work, "ferrumfs.img")
    shutil.copyfile(sg.FS_BASE, fs)

    pairs = [(TCC, "/bin/tcc"), (TCC, "/bin/cc")]
    for name in ("crt1.o", "crti.o", "crtn.o", "libc.a", "libtcc1.a"):
        pairs.append((os.path.join(SYSROOT, name), f"/lib/tcc/{name}"))
    inc = os.path.join(SYSROOT, "include")
    for dirpath, _dirs, files in os.walk(inc):
        for f in files:
            hp = os.path.join(dirpath, f)
            pairs.append((hp, "/lib/tcc/include/" +
                          os.path.relpath(hp, inc)))
    for name in ("hello.c", "prog.c", "a.c", "b.c"):
        pairs.append((os.path.join(SRC_DIR, name), f"{GUEST_IMG}/{name}"))
    plist = os.path.join(work, "put.tsv")
    with open(plist, "w") as fh:
        fh.write("\n".join(f"{h}\t{g}" for h, g in pairs) + "\n")
    hostfs = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
    subprocess.run([hostfs, "--image", fs, "--put-list", plist],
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

        # 1. Compile and run each case with one compiler invocation.
        for sources, out, extra, markers in CASES:
            srcs = " ".join(f"{GUEST}/{n}" for n in sources)
            cmd = f"run /disk/bin/tcc {srcs} -o {GUEST}/{out} " + " ".join(extra)
            s.serial.send(cmd.strip())
            text = s.serial.read_until(sg.PROMPT, timeout).decode("utf-8", "replace")
            transcript += text.encode()
            if "run: error" in text or not re.search(r"run: pid \d+ exited \(0\)", text):
                return False, f"{mode}: compile failed: {cmd}\n{text[-1000:]}", bytes(transcript)
            if "error:" in text or "warning:" in text:
                return False, f"{mode}: compiler diagnostics: {cmd}\n{text[-1000:]}", bytes(transcript)

            s.serial.send(f"run {GUEST}/{out}")
            text = s.serial.read_until(sg.PROMPT, timeout).decode("utf-8", "replace")
            transcript += text.encode()
            if not re.search(r"run: pid \d+ exited \(0\)", text):
                return False, f"{mode}: compiled program failed: {out}\n{text[-1000:]}", bytes(transcript)
            missing = [m for m in markers if m not in text]
            if missing:
                return False, f"{mode}: {out}: missing {missing}\n{text[-1200:]}", bytes(transcript)

        # 2. Separate compilation: -c, then link the object with another source.
        s.serial.send(f"run /disk/bin/tcc -c {GUEST}/a.c -o {GUEST}/a.o")
        text = s.serial.read_until(sg.PROMPT, timeout).decode("utf-8", "replace")
        transcript += text.encode()
        if not re.search(r"run: pid \d+ exited \(0\)", text):
            return False, f"{mode}: -c failed\n{text[-800:]}", bytes(transcript)
        s.serial.send(f"run /disk/bin/tcc {GUEST}/a.o {GUEST}/b.c -o {GUEST}/ab2")
        text = s.serial.read_until(sg.PROMPT, timeout).decode("utf-8", "replace")
        transcript += text.encode()
        if not re.search(r"run: pid \d+ exited \(0\)", text):
            return False, f"{mode}: object link failed\n{text[-800:]}", bytes(transcript)
        s.serial.send(f"run {GUEST}/ab2")
        text = s.serial.read_until(sg.PROMPT, timeout).decode("utf-8", "replace")
        transcript += text.encode()
        if "MULTI OK" not in text or not re.search(r"run: pid \d+ exited \(0\)", text):
            return False, f"{mode}: separately-linked program failed\n{text[-900:]}", bytes(transcript)

        health = transcript.decode("utf-8", "replace")
        for bad in ("PANIC", "panic:", "[user fault]", "linux: fault"):
            if bad in health:
                return False, f"{mode}: kernel fault marker {bad!r}", bytes(transcript)
        s.serial.send("shutdown")
        s.serial.read_until(b"", 20)
        return True, (f"{mode}: PASS (compiler ran in the guest; "
                      f"{len(CASES)} compile+run cases, -c and object link)"), bytes(transcript)
    finally:
        s.stop()


def main(argv):
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--mode", choices=("bios", "uefi", "both"), default="both")
    ap.add_argument("--timeout", type=float, default=600.0)
    ap.add_argument("--keep", action="store_true")
    args = ap.parse_args(argv[1:])
    modes = ["bios", "uefi"] if args.mode == "both" else [args.mode]
    work = tempfile.mkdtemp(prefix="ferrum-sdk-cc-",
                            dir=os.environ.get("TEST_TMPDIR", "/dev/shm"))
    failures = 0
    try:
        for mode in modes:
            t0 = time.time()
            try:
                passed, msg, transcript = run_mode(mode, work, args.timeout)
            except (Fail, subprocess.CalledProcessError) as exc:
                passed, msg, transcript = False, f"{mode}: {exc}", b""
            log = os.path.join(ROOT, "build", f"sdk-cc-{mode}.log")
            with open(log, "wb") as fh:
                fh.write(transcript)
            print(("PASS " if passed else "FAIL ") + msg)
            print(f"  log: {log}  ({time.time() - t0:.1f}s)")
            if not passed:
                failures += 1
    finally:
        if not args.keep:
            shutil.rmtree(work, ignore_errors=True)
    if failures:
        print(f"SDK-CC-GUEST: FAIL ({failures} firmware target(s))")
        return 1
    print(f"SDK-CC-GUEST: PASS ({len(modes)} firmware target(s))")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
