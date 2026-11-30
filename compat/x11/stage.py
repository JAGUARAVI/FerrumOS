#!/usr/bin/env python3
"""Stage the pinned Xwayland/X11 runtime closure for the FerrumOS image.

Inputs:
    compat/x11/cache/root/        fetch.sh extraction of the pinned packages
    build/diskbin/{wayland,x11-wm,x11-probe,x11-launch}
                                   built by tests/x11/x11_test.py / the Makefile

Output (gitignored):
    compat/x11/stage/bin/Xwayland, xeyes, wayland, x11-wm, x11-probe,
                        x11-launch
    compat/x11/stage/lib/<SONAME>  host shared-library closure, flat
    compat/x11/stage/lib64/ld-linux-x86-64.so.2
    compat/x11/stage/share/xkb/us.xkb
    compat/x11/stage/manifest.json

The flat /lib layout is what the FerrumOS Linux ABI's LD_LIBRARY_PATH uses.
Every library is copied under the SONAME the binaries actually request.
"""
from __future__ import annotations

import hashlib
import json
import os
import re
import shutil
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
CACHE = os.path.join(ROOT, "compat", "x11", "cache")
PKGROOT = os.path.join(CACHE, "root")
STAGE = os.path.join(ROOT, "compat", "x11", "stage")
BUILD = os.path.join(ROOT, "build", "diskbin")
KEYMAP = os.path.join(ROOT, "tests", "x11", "min.xkb")
XKB_DATA = os.path.join(PKGROOT, "usr", "share", "X11", "xkb")

BINARIES = [
    ("Xwayland", os.path.join(PKGROOT, "usr", "bin", "Xwayland")),
    ("xkbcomp", os.path.join(PKGROOT, "usr", "bin", "xkbcomp")),
    ("dash", os.path.join(PKGROOT, "usr", "bin", "dash")),
    ("xeyes", os.path.join(PKGROOT, "usr", "bin", "xeyes")),
    ("wayland", os.path.join(BUILD, "wayland")),
    ("x11-wm", os.path.join(BUILD, "x11-wm")),
    ("x11-probe", os.path.join(BUILD, "x11-probe")),
    ("x11-launch", os.path.join(BUILD, "x11-launch")),
    ("x11-procdump", os.path.join(BUILD, "x11-procdump")),
]


def sha256(path: str) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def patch_xwayland(path: str) -> list[dict]:
    """Relocate Xwayland's compile-time xkbcomp paths into the writable /tmp.

    Xwayland's XKB string-keymap path runs the external `xkbcomp` helper at
    the compile-time XKB_BIN_DIRECTORY and writes the .xkm into
    XKM_OUTPUT_DIR.  The guest root is the read-only initrd, so those /usr
    paths do not exist; the launcher creates /tmp/bin/xkbcomp and /tmp/xkb
    symlinks into the staged FFS2 files.  The three strings are replaced in
    place (same or shorter length, NUL padded); no code or behaviour is
    changed.  The original and patched SHA-256 are recorded in the manifest.
    """
    data = bytearray(open(path, "rb").read())
    patches = [
        (b"/usr/bin", b"/tmp/bin", b'/usr/bin\x00"> "'),
        (b"/usr/share/X11/xkb", b"/disk/share/xkb",
         b"/usr/share/X11/xkb\x00xkb_types"),
        (b"/usr/share/X11/xkb/compiled/", b"/tmp/xkbc/",
         b"/usr/share/X11/xkb/compiled/\x00"),
        (b"/bin/sh", b"/tmp/sh", b"/bin/sh\x00"),
    ]
    applied = []
    for old, new, anchor in patches:
        i = data.find(anchor)
        if i < 0:
            raise SystemExit(f"stage: Xwayland patch anchor missing: {anchor!r}")
        if data[i:i + len(old)] != old:
            raise SystemExit(f"stage: Xwayland patch context mismatch at {i:#x}")
        data[i:i + len(old)] = new + b"\0" * (len(old) - len(new))
        applied.append({"offset": i, "old": old.decode(),
                        "new": new.decode()})
    with open(path, "wb") as f:
        f.write(data)
    return applied


def patch_libc_shell(path: str) -> dict:
    """Point glibc's popen()/system() shell at the staged /tmp/sh.

    Xwayland's own os/utils.c Popen() execs the literal patched above, but
    glibc's popen()/system() keep a separate `/bin/sh` string in libc.so.6.
    The guest root is the read-only initrd, whose /bin/sh is the native
    FerrumOS shell, not a Linux ELF.  Replace the single libc literal with
    the same-length /tmp/sh so any libc-spawned helper reaches the staged
    dash.  The test stages its own libc, so this is an image-local fixture
    patch, not a change to the host system.
    """
    data = bytearray(open(path, "rb").read())
    old = b"/bin/sh\x00"
    n = data.count(old)
    if n != 1:
        raise SystemExit(
            f"stage: expected exactly one /bin/sh in {path}, found {n}")
    off = data.find(old)
    data[off:off + len(old)] = b"/tmp/sh\x00"
    with open(path, "wb") as f:
        f.write(data)
    return {"offset": off, "old": "/bin/sh", "new": "/tmp/sh", "count": n}


def runtime_deps(path: str) -> list[tuple[str, str]]:
    env = dict(os.environ)
    extra = os.path.join(PKGROOT, "usr", "lib", "x86_64-linux-gnu")
    env["LD_LIBRARY_PATH"] = extra + (
        ":" + env["LD_LIBRARY_PATH"] if env.get("LD_LIBRARY_PATH") else "")
    out = subprocess.run(["ldd", path], env=env, capture_output=True,
                         text=True).stdout
    deps: list[tuple[str, str]] = []
    for line in out.splitlines():
        line = line.strip()
        if "not found" in line:
            raise SystemExit(f"stage: unresolved dependency of {path}: {line}")
        if "=>" in line:
            name, rest = line.split("=>", 1)
            name = name.strip()
            src = rest.strip().split(" (", 1)[0].strip()
            if not src:
                continue
            deps.append((name, src))
        elif line.startswith("/") and "ld-linux" in line:
            src = line.split(" (", 1)[0].strip()
            deps.append(("ld-linux-x86-64.so.2", src))
    return deps


def main() -> int:
    if not os.path.isdir(PKGROOT):
        print("stage: missing compat/x11/cache/root; run compat/x11/fetch.sh",
              file=sys.stderr)
        return 2
    missing = [name for name, src in BINARIES if not os.path.isfile(src)]
    if missing:
        print("stage: missing built binaries: " + ", ".join(missing),
              file=sys.stderr)
        print("stage: run: python3 tests/x11/x11_test.py --build-only",
              file=sys.stderr)
        return 2
    if not os.path.isfile(KEYMAP):
        print(f"stage: missing {KEYMAP}", file=sys.stderr)
        return 2

    if os.path.isdir(STAGE):
        # A concurrent/previous run can remove a directory between the
        # isdir() check and the recursive walk; a partially removed stage is
        # exactly what the re-stage below replaces.
        shutil.rmtree(STAGE, ignore_errors=True)
    bindir = os.path.join(STAGE, "bin")
    libdir = os.path.join(STAGE, "lib")
    lib64 = os.path.join(STAGE, "lib64")
    xkb = os.path.join(STAGE, "share", "xkb")
    for d in (bindir, libdir, lib64, xkb):
        os.makedirs(d, exist_ok=True)

    binaries = []
    for name, src in BINARIES:
        dst = os.path.join(bindir, name)
        shutil.copy2(src, dst)
        os.chmod(dst, 0o755)
        binaries.append({
            "name": name,
            "source": os.path.relpath(src, ROOT),
            "size": os.path.getsize(dst),
            "sha256": sha256(dst),
        })
        print(f"stage: bin/{name} {os.path.getsize(dst)} bytes")

    xwayland_patch = patch_xwayland(os.path.join(bindir, "Xwayland"))
    for entry in binaries:
        if entry["name"] == "Xwayland":
            entry["original_sha256"] = entry["sha256"]
            entry["sha256"] = sha256(os.path.join(bindir, "Xwayland"))
    print(f"stage: patched Xwayland xkbcomp paths ({len(xwayland_patch)} strings)")

    libs: dict[str, str] = {}
    for name, src in BINARIES:
        path = os.path.join(bindir, name)
        # The launcher is static; ldd still prints the vdso line only.
        for soname, libsrc in runtime_deps(path):
            if soname in libs:
                continue
            if not os.path.isfile(libsrc):
                raise SystemExit(f"stage: {soname} source missing: {libsrc}")
            libs[soname] = os.path.realpath(libsrc)
    lib_entries = []
    total = 0
    for soname, src in sorted(libs.items()):
        dst = os.path.join(libdir, soname)
        shutil.copy2(src, dst)
        size = os.path.getsize(dst)
        total += size
        lib_entries.append({
            "name": soname,
            "host_path": src,
            "size": size,
            "sha256": sha256(dst),
        })
    print(f"stage: lib/ {len(lib_entries)} libraries, {total / 1048576:.1f} MiB")

    libc_path = os.path.join(libdir, "libc.so.6")
    libc_patch = None
    if os.path.isfile(libc_path):
        libc_patch = patch_libc_shell(libc_path)
        for entry in lib_entries:
            if entry["name"] == "libc.so.6":
                entry["original_sha256"] = entry["sha256"]
                entry["sha256"] = sha256(libc_path)
        print("stage: patched libc.so.6 popen shell -> /tmp/sh "
              f"({libc_patch['count']} occurrence)")

    ld = libs.get("ld-linux-x86-64.so.2")
    if ld is None:
        raise SystemExit("stage: no ld-linux in the closure")
    shutil.copy2(ld, os.path.join(lib64, "ld-linux-x86-64.so.2"))

    shutil.copy2(KEYMAP, os.path.join(xkb, "us.xkb"))
    print(f"stage: share/xkb/us.xkb {os.path.getsize(KEYMAP)} bytes")
    xkm = os.path.join(xkb, "us.xkm")
    r = subprocess.run(["xkbcomp", "-w", "1", "-R" + XKB_DATA,
                        KEYMAP, xkm], capture_output=True, text=True)
    if r.returncode != 0 or not os.path.isfile(xkm) or os.path.getsize(xkm) == 0:
        raise SystemExit("stage: host xkbcomp failed:\n" + r.stdout + r.stderr)
    print(f"stage: share/xkb/us.xkm {os.path.getsize(xkm)} bytes")

    xkb_tree = os.path.join(STAGE, "share", "xkb")
    if not os.path.isdir(XKB_DATA):
        raise SystemExit(f"stage: missing XKB data tree {XKB_DATA}")
    shutil.copytree(XKB_DATA, xkb_tree, dirs_exist_ok=True)
    xkb_files = sum(len(files) for _d, _s, files in os.walk(xkb_tree))
    print(f"stage: share/xkb {xkb_files} files")

    manifest = {
        "xwayland": "24.1.6-1 (Ubuntu 24.04 noble amd64)",
        "x11_apps": "7.7+11build3 (Ubuntu 24.04 noble amd64)",
        "libxcvt": "0.1.2-1build1 (Ubuntu 24.04 noble amd64)",
        "libxcb_damage": "1.15-1ubuntu2 (Ubuntu 24.04 noble amd64)",
        "xwayland_patch": xwayland_patch,
        "libc_popen_shell": libc_patch,
        "xkb_data_files": xkb_files,
        "binaries": binaries,
        "libraries": lib_entries,
        "keymap": {
            "source": "tests/x11/min.xkb",
            "size": os.path.getsize(KEYMAP),
            "sha256": sha256(KEYMAP),
            "xkm_size": os.path.getsize(xkm),
            "xkm_sha256": sha256(xkm),
        },
        "library_bytes": total,
    }
    with open(os.path.join(STAGE, "manifest.json"), "w") as f:
        json.dump(manifest, f, indent=1, sort_keys=True)
        f.write("\n")
    print(f"stage: {STAGE}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
