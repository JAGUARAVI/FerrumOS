#!/usr/bin/env python3
"""Host-side correctness gate for the freestanding FerrumOS memory ops.

The kernel/user memory primitives cannot call libc, so `user/userlib.rs` and
`user/js/rt.rs` each carry a self-contained block delimited by
`FERRUM-MEMOPS-BEGIN` / `FERRUM-MEMOPS-END`.  This script extracts exactly
those blocks from the live tree, renames the exported symbols, compiles them
with the host rustc and compares every result against reference models:

  * memcpy/memmove with guard bytes and every overlapping offset;
  * memset with guard bytes;
  * memcmp including the first differing byte and the sign/magnitude;
  * strlen at every 0..7 alignment and with the NUL in the last byte before
    a PROT_NONE page (the word loop must not cross a page boundary).

It is run as a preflight by tests/browser/native_test.py, so a regression in
the primitives fails `make test-browser-native` before QEMU boots.

Usage: python3 tests/browser/memops_test.py [--source FILE ...]
"""

from __future__ import annotations

import argparse
import os
import re
import subprocess
import sys
import tempfile

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
DEFAULT_SOURCES = [
    os.path.join(ROOT, "user", "userlib.rs"),
    os.path.join(ROOT, "user", "js", "rt.rs"),
]

BEGIN = "FERRUM-MEMOPS-BEGIN"
END = "FERRUM-MEMOPS-END"

RENAMES = {
    "memcpy": "t_memcpy",
    "memmove": "t_memmove",
    "memset": "t_memset",
    "memcmp": "t_memcmp",
    "bcmp": "t_bcmp",
    "strlen": "t_strlen",
}


class Fail(Exception):
    pass


def extract(path: str) -> str:
    src = open(path, "r", encoding="utf-8").read()
    a = src.find(BEGIN)
    b = src.find(END)
    if a < 0 or b < 0 or b <= a:
        raise Fail(f"{path}: missing {BEGIN}/{END} block")
    block = src[a + len(BEGIN):b]
    for old, new in RENAMES.items():
        block = re.sub(rf"\b{old}\b", new, block)
    # The extracted functions are plain test helpers now.
    block = block.replace("#[no_mangle]", "")
    return block


HARNESS = r"""
use core::arch::asm;
use std::ffi::c_void;

const PAGE: usize = 4096;

extern "C" {
    fn mmap(addr: *mut c_void, len: usize, prot: i32, flags: i32, fd: i32, off: i64)
        -> *mut c_void;
    fn mprotect(addr: *mut c_void, len: usize, prot: i32) -> i32;
    fn munmap(addr: *mut c_void, len: usize) -> i32;
}

@@BLOCKS@@

#[derive(Clone, Copy)]
struct Ops {
    memcpy: unsafe extern "C" fn(*mut u8, *const u8, usize) -> *mut u8,
    memmove: unsafe extern "C" fn(*mut u8, *const u8, usize) -> *mut u8,
    memset: unsafe extern "C" fn(*mut u8, i32, usize) -> *mut u8,
    memcmp: unsafe extern "C" fn(*const u8, *const u8, usize) -> i32,
    bcmp: unsafe extern "C" fn(*const u8, *const u8, usize) -> i32,
    strlen: unsafe extern "C" fn(*const u8) -> usize,
}

static mut PASS: u64 = 0;
static mut FAIL: u64 = 0;

fn ok(cond: bool, what: &str) {
    unsafe {
        if cond {
            PASS += 1;
        } else {
            FAIL += 1;
            if FAIL <= 20 {
                eprintln!("FAIL: {what}");
            }
        }
    }
}

fn ref_memmove(dst: &mut [u8], src: &[u8]) {
    let tmp = src.to_vec();
    dst[..tmp.len()].copy_from_slice(&tmp);
}

fn test_memcpy(o: &Ops) {
    let mut src = vec![0u8; 320];
    for (i, b) in src.iter_mut().enumerate() {
        *b = (i as u8).wrapping_mul(37).wrapping_add(11);
    }
    for n in 0..=256usize {
        for off in [0usize, 1, 3, 7, 8, 9, 15, 16, 31] {
            let mut buf = vec![0xA5u8; 320];
            let dst = unsafe { buf.as_mut_ptr().add(off + 8) };
            let r = unsafe { (o.memcpy)(dst, src.as_ptr(), n) };
            let mut good = r == dst;
            good &= buf[..off + 8].iter().all(|&b| b == 0xA5);
            good &= buf[off + 8..off + 8 + n] == src[..n];
            good &= buf[off + 8 + n..].iter().all(|&b| b == 0xA5);
            ok(good, &format!("memcpy n={n} off={off}"));
        }
    }
    // Copying zero bytes must not touch memory, including null pointers.
    unsafe { (o.memcpy)(core::ptr::null_mut(), core::ptr::null(), 0) };
    unsafe { (o.memset)(core::ptr::null_mut(), 0, 0) };
}

fn test_memmove(o: &Ops) {
    for n in 0..=96usize {
        for src_off in 0..=16usize {
            for dst_off in 0..=16usize {
                let base: Vec<u8> = (0..128u8).collect();
                let mut buf = base.clone();
                let mut expect = base.clone();
                let s = unsafe { buf.as_ptr().add(8 + src_off) };
                let d = unsafe { buf.as_mut_ptr().add(8 + dst_off) };
                unsafe { (o.memmove)(d, s, n) };
                ref_memmove(
                    &mut expect[8 + dst_off..8 + dst_off + n],
                    &base[8 + src_off..8 + src_off + n],
                );
                ok(buf == expect, &format!("memmove n={n} src={src_off} dst={dst_off}"));
            }
        }
    }
    // Non-overlapping large copy (exercises the forward path).
    let src: Vec<u8> = (0..4096u32).map(|i| (i * 7) as u8).collect();
    let mut dst = vec![0u8; 4096];
    unsafe { (o.memmove)(dst.as_mut_ptr(), src.as_ptr(), src.len()) };
    ok(dst == src, "memmove 4096 forward");
}

fn test_memset(o: &Ops) {
    for n in 0..=256usize {
        for v in [0u8, 1, 0x7f, 0x80, 0xff] {
            let mut buf = vec![0x5Au8; 320];
            let dst = unsafe { buf.as_mut_ptr().add(9) };
            let r = unsafe { (o.memset)(dst, v as i32, n) };
            let mut good = r == dst;
            good &= buf[..9].iter().all(|&b| b == 0x5A);
            good &= buf[9..9 + n].iter().all(|&b| b == v);
            good &= buf[9 + n..].iter().all(|&b| b == 0x5A);
            ok(good, &format!("memset n={n} v={v}"));
        }
    }
    // The upper input bits of the int value must be ignored.
    let mut buf = vec![0u8; 64];
    unsafe { (o.memset)(buf.as_mut_ptr(), 0x1234_56AB, 17) };
    ok(buf[..17].iter().all(|&b| b == 0xAB), "memset uses the low byte");
}

fn test_memcmp(o: &Ops) {
    let a: Vec<u8> = (0..300u32).map(|i| (i * 13) as u8).collect();
    for n in 0..=256usize {
        ok(unsafe { (o.memcmp)(a.as_ptr(), a.as_ptr(), n) } == 0, &format!("memcmp equal n={n}"));
    }
    for pos in 0..=64usize {
        let mut b = a.clone();
        b[pos] = b[pos].wrapping_add(1);
        for n in pos + 1..=pos + 32 {
            let got = unsafe { (o.memcmp)(a.as_ptr(), b.as_ptr(), n) };
            let want = a[pos] as i32 - b[pos] as i32;
            ok(got == want, &format!("memcmp diff pos={pos} n={n} got={got} want={want}"));
            let got2 = unsafe { (o.memcmp)(b.as_ptr(), a.as_ptr(), n) };
            ok(got2 == -want, &format!("memcmp reversed pos={pos} n={n}"));
        }
        // A difference beyond `n` must be invisible.
        if pos >= 8 {
            ok(unsafe { (o.memcmp)(a.as_ptr(), b.as_ptr(), pos) } == 0,
               &format!("memcmp ignores diff beyond n pos={pos}"));
        }
    }
    // Every byte value and every position inside a word.
    for pos in 0..32usize {
        for v in [1u8, 2, 0x7f, 0x80, 0xff] {
            let mut b = a.clone();
            b[pos] = b[pos].wrapping_add(v);
            let got = unsafe { (o.memcmp)(a.as_ptr(), b.as_ptr(), 32) };
            let want = a[pos] as i32 - b[pos] as i32;
            ok(got == want, &format!("memcmp value pos={pos} v={v}"));
        }
    }
    ok(unsafe { (o.bcmp)(a.as_ptr(), a.as_ptr(), 300) } == 0, "bcmp equal");
}

fn test_strlen(o: &Ops) {
    let text = b"the quick brown fox jumps over the lazy dog 0123456789";
    for n in 0..=text.len() {
        for align in 0..16usize {
            let mut buf = vec![b'X'; align + n + 1];
            buf[align..align + n].copy_from_slice(&text[..n]);
            buf[align + n] = 0;
            let got = unsafe { (o.strlen)(buf.as_ptr().add(align)) };
            ok(got == n, &format!("strlen n={n} align={align} got={got}"));
        }
    }
    // Word loop must stop at a NUL in the last byte before an unmapped page.
    unsafe {
        let p = mmap(core::ptr::null_mut(), PAGE * 2, 3, 0x22, -1, 0) as *mut u8;
        if p as isize == -1 {
            ok(false, "mmap for page-boundary strlen");
            return;
        }
        ok(mprotect(p.add(PAGE) as *mut c_void, PAGE, 0) == 0, "mprotect PROT_NONE");
        // Every alignment 0..7 with the NUL exactly at PAGE-1.
        for align in 0..8usize {
            let start = PAGE - 1 - align;
            for i in 0..align {
                *p.add(start + i) = b'q';
            }
            *p.add(PAGE - 1) = 0;
            let got = (o.strlen)(p.add(start));
            ok(got == align, &format!("strlen page-end align={align} got={got}"));
        }
        // A full page of non-NUL bytes plus the NUL at PAGE-1.
        for i in 0..PAGE - 1 {
            *p.add(i) = b'z';
        }
        *p.add(PAGE - 1) = 0;
        let got = (o.strlen)(p);
        ok(got == PAGE - 1, "strlen page-end long");
        munmap(p as *mut c_void, PAGE * 2);
    }
}

fn main() {
@@MAIN@@
    unsafe {
        println!("MEMOPS {} passed, {} failed", PASS, FAIL);
        if FAIL != 0 {
            std::process::exit(1);
        }
    }
}
"""


def run(sources=None, quiet=False) -> int:
    sources = sources or DEFAULT_SOURCES
    blocks = []
    calls = []
    for i, path in enumerate(sources):
        rel = os.path.relpath(path, ROOT)
        blocks.append(
            f"mod impl_{i} {{ // extracted from {rel}\nuse super::asm;\n" + extract(path) + "\n}"
        )
        calls.append(
            f"""    {{
        use impl_{i} as m;
        let o = Ops {{
            memcpy: m::t_memcpy, memmove: m::t_memmove, memset: m::t_memset,
            memcmp: m::t_memcmp, bcmp: m::t_bcmp, strlen: m::t_strlen,
        }};
        println!("== {rel}");
        test_memcpy(&o);
        test_memmove(&o);
        test_memset(&o);
        test_memcmp(&o);
        test_strlen(&o);
    }}"""
        )
    harness = HARNESS.replace("@@BLOCKS@@", "\n\n".join(blocks))
    harness = harness.replace("@@MAIN@@", "\n".join(calls))
    with tempfile.TemporaryDirectory(prefix="ferrum-memops-") as tmp:
        src = os.path.join(tmp, "memops.rs")
        exe = os.path.join(tmp, "memops")
        with open(src, "w", encoding="utf-8") as f:
            f.write(harness)
        env = dict(os.environ)
        env["PATH"] = os.path.expanduser("~/.cargo/bin") + ":/usr/bin:/bin:" + env.get("PATH", "")
        subprocess.run(
            ["rustc", "--edition", "2021", "-O", "-A", "warnings", src, "-o", exe],
            check=True,
            env=env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
        )
        r = subprocess.run([exe], capture_output=True, text=True)
        if not quiet or r.returncode != 0:
            sys.stdout.write(r.stdout)
            sys.stderr.write(r.stderr)
        return r.returncode


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--source", action="append", default=None, help="Rust source with a memops block")
    args = ap.parse_args()
    try:
        return run(args.source)
    except Fail as exc:
        print(f"MEMOPS FAIL: {exc}")
        return 1
    except subprocess.CalledProcessError as exc:
        print(f"MEMOPS COMPILE FAIL: {exc}")
        if exc.stderr:
            sys.stderr.write(exc.stderr.decode("utf-8", "replace"))
        return 1


if __name__ == "__main__":
    sys.exit(main())
