#!/usr/bin/env python3
"""Build-time security checks for mkinitrd.py and user/validate.sh.

These are host-side tests (no QEMU): they prove that a stale/injected ELF, a
symlink, a FIFO, a dot name, a W+X segment or an oversized image is rejected
before it can become /bin/<name> in the initrd.
"""
from __future__ import annotations

import os
import shutil
import stat
import subprocess
import sys
import tempfile

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
MKINITRD = os.path.join(ROOT, "tools", "mkinitrd.py")
VALIDATE = os.path.join(ROOT, "user", "validate.sh")
BUILD_USER = os.path.join(ROOT, "build", "user")
GOOD = os.path.join(BUILD_USER, "hello.elf")


def run(cmd, **kw):
    return subprocess.run(cmd, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, **kw)


def mkinitrd(user_dir, out):
    return run([sys.executable, MKINITRD, "--user-dir", user_dir, "-o", out])


def check(name, cond, detail=""):
    if cond:
        print(f"  PASS {name}")
        return 0
    print(f"  FAIL {name}: {detail}")
    return 1


def main() -> int:
    if not os.path.exists(GOOD):
        print(f"missing {GOOD}; run make")
        return 2
    work = tempfile.mkdtemp(prefix="ferrum-build-sec-")
    fails = 0
    try:
        # 1. A clean directory builds.
        d = os.path.join(work, "good")
        os.makedirs(d)
        shutil.copyfile(GOOD, os.path.join(d, "hello.elf"))
        out = os.path.join(work, "good.img")
        r = mkinitrd(d, out)
        fails += check("mkinitrd accepts a validated ELF", r.returncode == 0,
                       r.stdout.decode("utf-8", "replace")[-400:])

        # 2. Symlinks are not followed.
        d = os.path.join(work, "symlink")
        os.makedirs(d)
        os.symlink(GOOD, os.path.join(d, "evil.elf"))
        r = mkinitrd(d, os.path.join(work, "symlink.img"))
        fails += check("mkinitrd rejects a symlink", r.returncode != 0 and
                       b"symlink" in r.stdout, r.stdout.decode("utf-8", "replace")[-300:])

        # 3. FIFOs/special files are rejected.
        d = os.path.join(work, "fifo")
        os.makedirs(d)
        os.mkfifo(os.path.join(d, "pipe.elf"))
        r = mkinitrd(d, os.path.join(work, "fifo.img"))
        fails += check("mkinitrd rejects a FIFO", r.returncode != 0 and
                       b"regular file" in r.stdout, r.stdout.decode("utf-8", "replace")[-300:])

        # 4. A stale/garbage ELF is rejected.
        d = os.path.join(work, "garbage")
        os.makedirs(d)
        with open(os.path.join(d, "evil.elf"), "wb") as f:
            f.write(b"not an elf" * 20)
        r = mkinitrd(d, os.path.join(work, "garbage.img"))
        fails += check("mkinitrd rejects a non-ELF", r.returncode != 0 and
                       b"not an ELF" in r.stdout, r.stdout.decode("utf-8", "replace")[-300:])

        # 5. Dot names are rejected (`..elf` -> /bin/..).
        for bad in ("..elf", ".elf"):
            d = os.path.join(work, "dot" + bad.replace(".", "_"))
            os.makedirs(d)
            shutil.copyfile(GOOD, os.path.join(d, bad))
            r = mkinitrd(d, os.path.join(work, "dot.img"))
            fails += check(f"mkinitrd rejects name {bad!r}", r.returncode != 0,
                           r.stdout.decode("utf-8", "replace")[-300:])

        # 6. Oversized images are rejected.  mkinitrd's guard is 6 MiB (the
        # browser links rustls and uses the larger per-program limit).
        d = os.path.join(work, "big")
        os.makedirs(d)
        p = os.path.join(d, "big.elf")
        shutil.copyfile(GOOD, p)
        with open(p, "ab") as f:
            f.write(b"\0" * (7 * 1024 * 1024))
        r = mkinitrd(d, os.path.join(work, "big.img"))
        fails += check("mkinitrd rejects a >6 MiB ELF", r.returncode != 0,
                       r.stdout.decode("utf-8", "replace")[-300:])

        # 7. validate.sh accepts the real image and rejects W+X.
        r = run(["bash", VALIDATE, GOOD])
        fails += check("validate.sh accepts a split R+X/RW image", r.returncode == 0,
                       r.stdout.decode("utf-8", "replace")[-300:])

        d = os.path.join(work, "wx")
        os.makedirs(d)
        asm = os.path.join(d, "wx.S")
        ld = os.path.join(d, "wx.ld")
        with open(asm, "w") as f:
            f.write(".global _start\n.text\n_start:\n  ret\n")
        with open(ld, "w") as f:
            f.write(
                "ENTRY(_start)\nPHDRS { image PT_LOAD FLAGS(7); }\n"
                "SECTIONS { . = 0x10000400000; .text : { *(.text) } :image }\n"
            )
        obj = os.path.join(d, "wx.o")
        exe = os.path.join(d, "wx.elf")
        r1 = run(["as", "--64", asm, "-o", obj])
        r2 = run(["ld", "-T", ld, "-o", exe, obj])
        if r1.returncode == 0 and r2.returncode == 0:
            r = run(["bash", VALIDATE, exe])
            fails += check("validate.sh rejects W+X", r.returncode != 0 and
                           b"W+X" in r.stdout, r.stdout.decode("utf-8", "replace")[-300:])
        else:
            print("  SKIP validate.sh W+X (host as/ld unavailable)")
    finally:
        shutil.rmtree(work, ignore_errors=True)

    if fails:
        print(f"build security checks: FAIL ({fails})")
        return 1
    print("build security checks: PASS")
    return 0


if __name__ == "__main__":
    sys.exit(main())
