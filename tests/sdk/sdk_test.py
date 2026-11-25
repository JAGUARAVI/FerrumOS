#!/usr/bin/env python3
"""Host-side gate for the FerrumOS native SDK.

Run with `make test-sdk` (which builds the SDK first) or directly:

    python3 tests/sdk/sdk_test.py [--keep]

What it does, in order:

  1. installs the SDK sysroot (`tools/ferrum-sdk/install.sh`) and builds all
     sample programs (`samples/*.c`, `*.cpp`, `*.rs`) into `build/sdk/`;
  2. checks each produced ELF with `tools/ferrum-sdk/elfguard.py --scan` and
     with the repository's `user/validate.sh --mode static` — this is the
     ELF/ABI gate and does not need QEMU;
  3. cross-checks the SDK's syscall numbers and structures against
     `kernel/src/syscall.rs` / `user/userlib.rs` textual tables, so a number
     cannot silently drift;
  4. checks the C/C++/Rust sources for a forbidden Linux-ABI entry (no
     `int $0x80` in SDK-produced code, no `-Wl,--dynamic-linker`, no
     `ld-linux`/`libc.so` reference, no `std` crate link);
  5. reports sizes, PT_LOAD/PT_TLS layout and the per-program native marker
     evidence.

No QEMU is started here; `make test-sdk-guest` boots BIOS and UEFI and runs
the programs.  Everything this script asserts is host-executable evidence.
"""

from __future__ import annotations

import argparse
import os
import re
import shutil
import struct
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
SDK = os.path.join(ROOT, "tools", "ferrum-sdk")
BUILD = os.path.join(ROOT, "build", "sdk")
GUARD = os.path.join(SDK, "elfguard.py")
VALIDATE = os.path.join(ROOT, "user", "validate.sh")

# Sample -> (driver, expected guest markers).  The guest test asserts the same
# markers, so this table is the contract between host and guest gates.
SAMPLES = [
    ("hello.c", "cc", ["FERRUM-SDK-C hello", "FERRUM-SDK-C OK"]),
    ("fileio.c", "cc", ["FERRUM-SDK-FILE OK"]),
    ("alloc.c", "cc", ["FERRUM-SDK-ALLOC OK"]),
    ("cxx.cpp", "c++", ["FERRUM-SDK-CXX ctor init", "FERRUM-SDK-CXX OK"]),
    ("tls.c", "cc", ["FERRUM-SDK-TLS init ok", "FERRUM-SDK-TLS OK"]),
    ("rust.rs", "rust", ["FERRUM-SDK-RUST OK"]),
    ("rust-tls.rs", "rust", ["FERRUM-SDK-RUSTTLS OK"]),
    # Not samples: internal conformance probes kept next to the gate.
    ("../abitest.c", "cc", ["FERRUM-SDK-ABI OK"]),
    ("../alloctest.c", "cc", ["ALLOC OK"]),
]


def fail(msg: str) -> None:
    print(f"FAIL: {msg}", file=sys.stderr)
    raise SystemExit(1)


def ok(msg: str) -> None:
    print(f"PASS {msg}")


def run(cmd, **kw):
    return subprocess.run(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                          text=True, **kw)


def build_sdk() -> None:
    proc = run(["bash", os.path.join(SDK, "install.sh")])
    if proc.returncode != 0:
        sys.stderr.write(proc.stdout + proc.stderr)
        fail("SDK install failed")
    print("SDK sysroot:", os.path.join(SDK, "sysroot"))


def build_samples() -> dict[str, str]:
    os.makedirs(BUILD, exist_ok=True)
    env = dict(os.environ)
    env["PATH"] = env.get("HOME", "/root") + "/.cargo/bin:" + env.get("PATH", "")
    produced: dict[str, str] = {}
    for name, lang, _markers in SAMPLES:
        if name.startswith("../"):
            src = os.path.join(ROOT, "tests", "sdk", name[3:])
        else:
            src = os.path.join(SDK, "samples", name)
        stem = os.path.basename(name)
        out = os.path.join(BUILD, os.path.splitext(stem)[0])
        driver = {"cc": "ferrum-cc", "c++": "ferrum-c++", "rust": "ferrum-rustc"}[lang]
        print(f"  build {name} -> {os.path.relpath(out, ROOT)}")
        proc = subprocess.run([os.path.join(SDK, driver), src, "-o", out],
                              stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                              text=True, env=env, cwd=ROOT)
        if proc.returncode != 0:
            sys.stderr.write(proc.stdout + proc.stderr)
            fail(f"{driver} {name}")
        produced[name] = out
    return produced


def elf_info(path: str) -> dict:
    data = open(path, "rb").read()
    (e_type, _machine, _ver, entry, _phoff, _shoff, _flags, _ehsize,
     _phentsize, phnum) = struct.unpack_from("<HHIQQQIHHH", data, 16)
    phoff = struct.unpack_from("<Q", data, 32)[0]
    loads = []
    tls = False
    for i in range(phnum):
        o = phoff + i * 56
        p_type, p_flags, p_off, p_va, _pa, p_filesz, p_memsz, p_align = \
            struct.unpack_from("<IIQQQQQQ", data, o)
        if p_type == 7:
            tls = True
        if p_type == 1:
            loads.append({"flags": p_flags, "vaddr": p_va, "filesz": p_filesz,
                          "memsz": p_memsz, "align": p_align})
    return {"type": e_type, "entry": entry, "loads": loads, "tls": tls,
            "size": len(data)}


def guard(produced: dict[str, str]) -> None:
    files = list(produced.values())
    proc = run([sys.executable, GUARD, "--scan", "--validate", VALIDATE] + files)
    sys.stderr.write(proc.stderr)
    if proc.returncode != 0:
        fail("ELF/ABI guard rejected an SDK program")
    ok(f"ELF/ABI guard: {len(files)} programs static native ET_EXEC")

    # Layout summary, so the log itself is evidence.
    for name, path in produced.items():
        info = elf_info(path)
        if info["type"] != 2 or info["entry"] != 0x10000400000:
            fail(f"{name}: not ET_EXEC at the image base")
        if len(info["loads"]) != 2:
            fail(f"{name}: {len(info['loads'])} PT_LOAD, expected 2")
        text, data = info["loads"]
        if text["flags"] != 5 or data["flags"] != 6:
            fail(f"{name}: LOAD flags {text['flags']}/{data['flags']}, "
                 "expected 5/6 (R+X / R+W)")
        print(f"  layout {name}: entry {info['entry']:#x}, "
              f"text {text['memsz']} B RX, data {data['memsz']} B RW, "
              f"TLS={'yes' if info['tls'] else 'no'}, {info['size']} B")


def check_abi_table() -> None:
    """Cross-check the SDK's syscall numbers against the kernel source."""
    ksys = open(os.path.join(ROOT, "kernel", "src", "syscall.rs"),
                encoding="utf-8").read()
    # kernel/src/syscall.rs defines numbers as `const SYS_FOO: u64 = N;`.
    ktable: dict[str, int] = {}
    for m in re.finditer(r"^const (SYS_[A-Z0-9_]+): u64 = (\d+);", ksys, re.M):
        ktable[m.group(1)] = int(m.group(2))

    sdk_h = open(os.path.join(SDK, "lib", "include", "ferrum", "abi.h"),
                 encoding="utf-8").read()
    stable = {
        "SYS_EXIT": "FERRUM_SYS_EXIT",
        "SYS_WRITE": "FERRUM_SYS_WRITE",
        "SYS_READ": "FERRUM_SYS_READ",
        "SYS_OPEN": "FERRUM_SYS_OPEN",
        "SYS_CLOSE": "FERRUM_SYS_CLOSE",
        "SYS_LSEEK": "FERRUM_SYS_LSEEK",
        "SYS_STAT": "FERRUM_SYS_STAT",
        "SYS_FSTAT": "FERRUM_SYS_FSTAT",
        "SYS_MMAP": "FERRUM_SYS_MMAP",
        "SYS_MUNMAP": "FERRUM_SYS_MUNMAP",
        "SYS_UNAME": "FERRUM_SYS_UNAME",
        "SYS_SPAWN": "FERRUM_SYS_SPAWN",
        "SYS_WAIT": "FERRUM_SYS_WAIT",
        "SYS_KILL": "FERRUM_SYS_KILL",
        "SYS_STAT_META": "FERRUM_SYS_STAT_META",
        "SYS_CLOCK_GETTIME": "FERRUM_SYS_CLOCK_GETTIME",
    }
    hemacros = dict(re.findall(r"^#define (FERRUM_SYS_[A-Z0-9_]+)\s+(\d+)$",
                               sdk_h, re.M))
    checked = 0
    for kname, hname in stable.items():
        if kname not in ktable:
            fail(f"kernel source has no {kname}")
        if hname not in hemacros:
            fail(f"SDK abi.h has no {hname}")
        if int(hemacros[hname]) != ktable[kname]:
            fail(f"{hname}={hemacros[hname]} but kernel {kname}={ktable[kname]}")
        checked += 1

    # The Rust mirror must agree too.
    rust_abi = open(os.path.join(SDK, "rust", "ferrum", "src", "abi.rs"),
                    encoding="utf-8").read()
    rtable = dict(re.findall(r"^pub const (SYS_[A-Z0-9_]+): usize = (\d+);",
                             rust_abi, re.M))
    for kname, _hname in stable.items():
        if kname not in rtable:
            fail(f"ferrum crate abi.rs has no {kname}")
        if int(rtable[kname]) != ktable[kname]:
            fail(f"rust {kname}={rtable[kname]} but kernel={ktable[kname]}")
        checked += 1
    ok(f"ABI tables: {checked} syscall numbers agree with kernel/src/syscall.rs")


def check_no_linux_surface(produced: dict[str, str]) -> None:
    """No Linux ABI surface in the SDK sources or the produced binaries."""
    bad = []
    srcs = []
    for base, _dirs, files in os.walk(SDK):
        if "build" in base.split(os.sep) or "sysroot" in base.split(os.sep):
            continue
        for name in files:
            if name.endswith((".c", ".h", ".cpp", ".S", ".rs", ".py", ".sh")):
                srcs.append(os.path.join(base, name))
    for path in srcs:
        try:
            text = open(path, encoding="utf-8").read()
        except (OSError, UnicodeDecodeError):
            continue
        if "int $0x80" in text or "int\t$0x80" in text:
            bad.append(f"{os.path.relpath(path, ROOT)}: legacy int 0x80")
        if "ld-linux" in text or "libc.so" in text:
            bad.append(f"{os.path.relpath(path, ROOT)}: host glibc reference")
    if bad:
        fail("Linux ABI surface in the SDK:\n  " + "\n  ".join(bad))

    for name, path in produced.items():
        data = open(path, "rb").read()
        for needle in (b"ld-linux", b"libc.so.6", b"/lib64/ld"):
            if needle in data:
                fail(f"{name}: binary references {needle.decode()!r}")
        dyn = run(["readelf", "-dW", path]).stdout
        if "NEEDED" in dyn or "(INTERP)" in run(["readelf", "-lW", path]).stdout:
            fail(f"{name}: dynamic linkage in an SDK program")
        # `RUSTC_BOOTSTRAP` build of `alloc` must not have pulled in `std`.
        syms = run(["readelf", "-sW", path]).stdout
        if re.search(r"std::|__rust_begin_short_backtrace", syms):
            fail(f"{name}: std runtime symbols present")
    ok(f"no Linux ABI surface in {len(srcs)} SDK sources and "
       f"{len(produced)} binaries")


def check_samples_are_freestanding() -> None:
    """Every sample must be no_std (Rust) / freestanding (C, C++)."""
    for name, lang, _m in SAMPLES:
        if name.startswith("../"):
            path = os.path.join(ROOT, "tests", "sdk", name[3:])
        else:
            path = os.path.join(SDK, "samples", name)
        text = open(path, encoding="utf-8").read()
        if lang == "rust":
            if "#![no_std]" not in text:
                fail(f"{name}: Rust sample is not #![no_std]")
            if "extern crate std" in text:
                fail(f"{name}: Rust sample links std")
        if lang == "c++" and "namespace std" in text:
            # The C++ runtime defines the <new> types itself; a sample that
            # opened namespace std would be reaching for libstdc++.
            fail(f"{name}: C++ sample tries to extend namespace std")
    ok("samples are freestanding / no_std")


def check_guard_negatives() -> None:
    """The ELF guard must reject malformed images, not just accept good ones."""
    proc = run([sys.executable, os.path.join(ROOT, "tests", "sdk",
                                             "negative_test.py")])
    if proc.returncode != 0:
        sys.stderr.write(proc.stdout + proc.stderr)
        fail("ELF guard negative controls")
    print("PASS " + [ln for ln in proc.stdout.splitlines()
                     if ln.startswith("GUARD NEGATIVE")][-1])


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--no-build", action="store_true",
                    help="reuse existing build/sdk binaries and SDK sysroot")
    ap.add_argument("--no-install", action="store_true",
                    help="reuse the SDK sysroot, but rebuild the samples")
    args = ap.parse_args()

    if shutil.which("clang") is None:
        fail("clang is required")
    if shutil.which("readelf") is None:
        fail("binutils readelf is required")

    if not args.no_build:
        if not args.no_install:
            build_sdk()
        produced = build_samples()
    else:
        produced = {name: os.path.join(BUILD, os.path.splitext(name)[0])
                    for name, _l, _m in SAMPLES}
        for path in produced.values():
            if not os.path.exists(path):
                fail(f"missing {path}; run without --no-build")

    guard(produced)
    check_guard_negatives()
    check_abi_table()
    check_no_linux_surface(produced)
    check_samples_are_freestanding()
    print(f"SDK: PASS ({len(produced)} programs: "
          f"{', '.join(sorted(produced))})")
    return 0


if __name__ == "__main__":
    sys.exit(main())
