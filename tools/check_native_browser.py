#!/usr/bin/env python3
"""Assert that the shipped FerrumOS browser is a native-ABI Rust binary.

The browser uses the native ABI-v2 `syscall` entry (the kernel dispatches it to
the native table for Task.abi == 0); that instruction is expected.  What is not
allowed is a Linux-ABI executable, an interpreter/glibc dynamic dependency, or
a Blitz/GTK/WebKit/Linux-subprocess renderer.
"""
import pathlib
import re
import subprocess
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
ELF = ROOT / "build/user/browser.elf"
SRC = ROOT / "user/browser"
FAILS = []


def fail(msg):
    FAILS.append(msg)
    print("FAIL " + msg)


def run(*args):
    return subprocess.run(args, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                          text=True, check=False).stdout


def main():
    if not ELF.is_file():
        print(f"SKIP browser ELF missing: {ELF}")
        return 2
    hdr = run("readelf", "-h", str(ELF))
    if "Type:" not in hdr or "EXEC" not in hdr:
        fail("browser is not ET_EXEC")
    else:
        print("PASS browser is a static ET_EXEC")
    if "Entry point address:               0x0000010000400000" not in hdr:
        # readelf pads the field width; compare the parsed value instead.
        m = re.search(r"Entry point address:\s+(0x[0-9a-fA-F]+)", hdr)
        if not m or int(m.group(1), 16) != 0x0000010000400000:
            fail(f"browser entry is not 0x10000400000: {m.group(1) if m else 'missing'}")
        else:
            print("PASS browser entry is USER_BASE + 4 MiB")
    ph = run("readelf", "-l", str(ELF))
    if "INTERP" in ph or ".interp" in ph:
        fail("browser has a PT_INTERP")
    else:
        print("PASS browser has no PT_INTERP")
    if re.search(r"\bDYNAMIC\b", ph):
        fail("browser has a PT_DYNAMIC")
    else:
        print("PASS browser has no PT_DYNAMIC")
    dyn = run("readelf", "-d", str(ELF))
    if "NEEDED" in dyn:
        fail("browser has a NEEDED shared library")
    else:
        print("PASS browser has no NEEDED libraries")
    nm = run("nm", "-u", str(ELF))
    if "no symbols" in nm:
        # The Boa-linked image is stripped to keep it under the 6 MiB native
        # cap.  A static -nostdlib link cannot retain unresolved imports; make
        # that explicit through the symbol table we do have.
        undef = [line for line in run("readelf", "-sW", str(ELF)).splitlines()
                 if re.search(r"\bUND\b", line)]
        if undef:
            fail("browser has undefined symbols:\n" + "\n".join(undef[:20]))
        else:
            print("PASS browser has no unresolved symbols (stripped static ELF)")
    elif nm.strip():
        fail("browser has undefined symbols:\n" + nm[:1200])
    else:
        print("PASS browser has no undefined symbols")
    size = ELF.stat().st_size
    if size > 6 * 1024 * 1024:
        fail(f"browser is {size} bytes, above the 6 MiB native cap")
    else:
        print(f"PASS browser size {size} bytes <= 6 MiB native cap")

    strings = run("strings", str(ELF))
    for needle in ("blitz", "libgtk", "libwayland", "ld-linux", "libc.so.6",
                   "/lib64/ld-linux", "libX11", "libwebkit"):
        if needle.lower() in strings.lower():
            fail(f"browser ELF references forbidden component: {needle}")
    if not FAILS:
        print("PASS browser ELF has no Blitz/GTK/Wayland/ld.so/glibc strings")

    for path in sorted(SRC.glob("*.rs")):
        text = path.read_text(errors="replace")
        for needle in ("blitz", "dlopen", "spawn_linux", "linux::spawn",
                       "third_party/blitz", "wry", "webkit2"):
            if needle in text:
                fail(f"{path.relative_to(ROOT)} contains forbidden hook: {needle}")
    if not FAILS:
        print("PASS browser sources contain no Blitz/Linux-spawn renderer hooks")

    if FAILS:
        print(f"BROWSER-NATIVE-ABI: FAIL ({len(FAILS)} check(s))")
        return 1
    print("BROWSER-NATIVE-ABI: PASS")
    return 0


if __name__ == "__main__":
    sys.exit(main())
