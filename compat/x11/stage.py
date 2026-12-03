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

import argparse
import glob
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
# The full `xkbcli compile-keymap --layout us` keymap from tests/gtk.  The
# earlier 3.6 KiB min.xkb only named the letters and the four arrows, so real
# X clients could not resolve most keysyms, modifiers or XKB actions.  This is
# the same 64,756-byte keymap the shipped GTK gate proves.
# The bounded US keymap the X11 lane has always proved.  The 64 KiB GTK
# keymap (708 keycodes) makes Xwayland's xkbcomp/LoadXKM startup take many
# minutes under TCG; the X11 apps gate needs a fast, deterministic server
# start and only letter/digit/arrow keysyms.  Full XKB/compose is a non-claim.
KEYMAP = os.path.join(ROOT, "tests", "x11", "min.xkb")
XKB_DATA = os.path.join(PKGROOT, "usr", "share", "X11", "xkb")
HOSTLIB = "/usr/lib/x86_64-linux-gnu"
MESA = os.path.join(ROOT, "build", "mesa-host")
STAGE_MESA = os.path.join(ROOT, "tests", "gpu", "stage_mesa.py")
SYSTEM_FONTS = os.path.join(ROOT, "system", "fonts")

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

# Real, packaged X11 clients and utilities used by `make test-x11-apps`.
# They are the Ubuntu 24.04 binaries, not in-tree probes.  x11-apps supplies
# xclock/xlogo/xcalc/oclock/xload, x11-utils xdpyinfo/xev/xwininfo/xprop/
# xlsclients, xterm the terminal, mesa-utils glxinfo/glxgears and xinput the
# XI2 query tool.
APP_BINARIES = [
    # x11-apps
    ("xclock", os.path.join(PKGROOT, "usr", "bin", "xclock")),
    ("xlogo", os.path.join(PKGROOT, "usr", "bin", "xlogo")),
    ("xcalc", os.path.join(PKGROOT, "usr", "bin", "xcalc")),
    ("oclock", os.path.join(PKGROOT, "usr", "bin", "oclock")),
    ("xload", os.path.join(PKGROOT, "usr", "bin", "xload")),
    ("xwd", os.path.join(PKGROOT, "usr", "bin", "xwd")),
    ("xgc", os.path.join(PKGROOT, "usr", "bin", "xgc")),
    ("xbiff", os.path.join(PKGROOT, "usr", "bin", "xbiff")),
    # x11-utils
    ("xdpyinfo", os.path.join(PKGROOT, "usr", "bin", "xdpyinfo")),
    ("xev", os.path.join(PKGROOT, "usr", "bin", "xev")),
    ("xwininfo", os.path.join(PKGROOT, "usr", "bin", "xwininfo")),
    ("xprop", os.path.join(PKGROOT, "usr", "bin", "xprop")),
    ("xlsclients", os.path.join(PKGROOT, "usr", "bin", "xlsclients")),
    # x11-xserver-utils
    ("xset", os.path.join(PKGROOT, "usr", "bin", "xset")),
    ("xmodmap", os.path.join(PKGROOT, "usr", "bin", "xmodmap")),
    ("xrdb", os.path.join(PKGROOT, "usr", "bin", "xrdb")),
    # xinput / xterm / mesa-utils
    ("xinput", os.path.join(PKGROOT, "usr", "bin", "xinput")),
    ("setxkbmap", os.path.join(PKGROOT, "usr", "bin", "setxkbmap")),
    ("xterm", os.path.join(PKGROOT, "usr", "bin", "xterm")),
    ("glxinfo", os.path.join(PKGROOT, "usr", "bin", "glxinfo.x86_64-linux-gnu")),
    ("glxgears", os.path.join(PKGROOT, "usr", "bin", "glxgears.x86_64-linux-gnu")),
    ("glxheads", os.path.join(PKGROOT, "usr", "bin", "glxheads.x86_64-linux-gnu")),
    ("glxdemo", os.path.join(PKGROOT, "usr", "bin", "glxdemo.x86_64-linux-gnu")),
    ("es2_info", os.path.join(PKGROOT, "usr", "bin", "es2_info.x86_64-linux-gnu")),
    ("es2gears_x11", os.path.join(PKGROOT, "usr", "bin", "es2gears_x11.x86_64-linux-gnu")),
]

# In-tree fixtures built by tests/x11/x11_apps_test.py.
APP_FIXTURES = [
    ("wayland-native", os.path.join(BUILD, "wayland-native")),
    ("x11-xtest", os.path.join(BUILD, "x11-xtest")),
    ("x11-xi2", os.path.join(BUILD, "x11-xi2")),
    ("x11-sel", os.path.join(BUILD, "x11-sel")),
    ("x11-popup", os.path.join(BUILD, "x11-popup")),
    ("x11-resize", os.path.join(BUILD, "x11-resize")),
    ("x11-act", os.path.join(BUILD, "x11-act")),
    ("x11-quit", os.path.join(BUILD, "x11-quit")),
    ("x11-shm", os.path.join(BUILD, "x11-shm")),
]

# glvnd/Mesa pieces that ldd cannot discover: they are dlopen()ed by libGLX,
# libEGL or the DRI loader.  They come from the host Ubuntu 24.04 Mesa
# packages; the DRI megadriver and virtio_gpu target come from
# tests/gpu/stage_mesa.py (the same staged Mesa the GNOME/Hyprland gates use).
MESA_LIBS = [
    "libGL.so.1",
    "libGLX.so.0",
    "libGLdispatch.so.0",
    "libOpenGL.so.0",
    "libGLX_mesa.so.0",
    "libEGL.so.1",
    "libEGL_mesa.so.0",
    "libgbm.so.1",
    "libGLESv2.so.2",
    "libdrm.so.2",
    "libxshmfence.so.1",
    "libepoxy.so.0",
    "libxcb-dri3.so.0",
    "libxcb-present.so.0",
    "libxcb-sync.so.1",
    "libxcb-xfixes.so.0",
    "libxcb-glx.so.0",
    "libxcb-shm.so.0",
    "libX11-xcb.so.1",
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


def host_lib(soname: str) -> str | None:
    exact = os.path.join(HOSTLIB, soname)
    if os.path.isfile(exact):
        return os.path.realpath(exact)
    hits = sorted(glob.glob(os.path.join(HOSTLIB, soname + ".*")))
    return os.path.realpath(hits[0]) if hits else None


def add_lib(libs: dict[str, str], soname: str, src: str) -> None:
    if not os.path.isfile(src):
        raise SystemExit(f"stage: {soname} source missing: {src}")
    libs.setdefault(soname, os.path.realpath(src))


def stage_mesa_runtime(libs: dict[str, str]) -> dict:
    """Add the host Mesa GL/EGL/GBM/DRI closure for virgl and GLX.

    `tests/gpu/stage_mesa.py` stages the Ubuntu Mesa runtime in the layout the
    GNOME/Hyprland gates use.  This adds the pieces glvnd/GLX load with
    dlopen(): libGLX_mesa, the DRI megadriver and the virtio_gpu target, plus
    the XCB/DRI3 libraries a GLX client needs.  The staged 42 MiB libgallium
    has a DT_NEEDED on libLLVM; the symbol-only LLVM stub is copied last on
    purpose, because softpipe never calls LLVM and the real 143 MiB library is
    not used by any gate.
    """
    if not os.path.isdir(os.path.join(MESA, "src", "gallium")):
        r = subprocess.run([sys.executable, STAGE_MESA],
                           capture_output=True, text=True)
        if r.returncode != 0:
            raise SystemExit("stage: Mesa staging failed:\n" + r.stdout + r.stderr)

    mesa_map = {
        "src/egl/libEGL.so.1": "libEGL.so.1",
        "src/egl/libEGL_mesa.so.0": "libEGL_mesa.so.0",
        "src/gbm/libgbm.so.1": "libgbm.so.1",
        "src/gles/libGLESv2.so.2": "libGLESv2.so.2",
    }
    for rel, soname in mesa_map.items():
        add_lib(libs, soname, os.path.join(MESA, rel))
    for soname in MESA_LIBS:
        src = host_lib(soname)
        if src is None:
            raise SystemExit(f"stage: host {soname} not found for GPU staging")
        add_lib(libs, soname, src)
    # glvnd's libGLX/EGL load these with dlopen().  libgallium's DT_NEEDED
    # libLLVM is deliberately not staged for real: softpipe never executes
    # it, and tests/gpu/stage_mesa.py installs a symbol-complete stub under
    # /disk/lib/dri instead.
    for lib in (os.path.join(MESA, "src/gbm/backends/dri/dri_gbm.so"),
                os.path.join(MESA, "src/gallium/targets/dri/virtio_gpu_dri.so")):
        for soname, src in runtime_deps(lib):
            if "LLVM" in soname:
                continue
            add_lib(libs, soname, src)
    dri_dir = os.path.join(STAGE, "lib", "dri")
    gbm_dir = os.path.join(STAGE, "lib", "gbm")
    os.makedirs(dri_dir, exist_ok=True)
    os.makedirs(gbm_dir, exist_ok=True)
    dri_files = []
    for rel in ("src/gallium/targets/dri/swrast_dri.so",
                "src/gallium/targets/dri/kms_swrast_dri.so",
                "src/gallium/targets/dri/virtio_gpu_dri.so",
                "src/gallium/targets/dri/libLLVM.so.20.1"):
        src = os.path.join(MESA, rel)
        if not os.path.isfile(src):
            raise SystemExit(f"stage: missing staged Mesa {rel}")
        dst = os.path.join(dri_dir, os.path.basename(rel))
        shutil.copy2(src, dst)
        os.chmod(dst, 0o755)
        dri_files.append(dst)
    gallium = sorted(glob.glob(os.path.join(
        MESA, "src/gallium/targets/dri/libgallium-*.so")))
    if not gallium:
        raise SystemExit("stage: staged Mesa has no libgallium")
    dst = os.path.join(STAGE, "lib", os.path.basename(gallium[0]))
    shutil.copy2(gallium[0], dst)
    os.chmod(dst, 0o755)
    # DT_NEEDED lookup for libgallium's LLVM dependency searches
    # LD_LIBRARY_PATH (/disk/lib), not the DRI directory.
    shutil.copy2(os.path.join(MESA, "src/gallium/targets/dri/libLLVM.so.20.1"),
                 os.path.join(STAGE, "lib", "libLLVM.so.20.1"))
    shutil.copy2(os.path.join(MESA, "src/gbm/backends/dri/dri_gbm.so"),
                 os.path.join(gbm_dir, "dri_gbm.so"))
    vendor = os.path.join(STAGE, "share", "glvnd", "egl_vendor.d")
    os.makedirs(vendor, exist_ok=True)
    shutil.copy2(os.path.join(MESA, "share/glvnd/egl_vendor.d/50_mesa.json"),
                 os.path.join(vendor, "50_mesa.json"))
    print("stage: Mesa GL/EGL/GBM/DRI runtime staged (virgl + swrast + LLVM stub)")
    return {
        "dri": [os.path.relpath(p, STAGE) for p in dri_files],
        "libgallium": os.path.basename(gallium[0]),
        "vendor": "share/glvnd/egl_vendor.d/50_mesa.json",
    }


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--with-apps", action="store_true",
                    help="stage the packaged real clients (xterm/xclock/xdpyinfo/glxinfo)")
    ap.add_argument("--with-gpu", action="store_true",
                    help="stage Mesa GL/EGL/GBM/DRI so Xwayland can do GLX/DRI3")
    args = ap.parse_args()

    if not os.path.isdir(PKGROOT):
        print("stage: missing compat/x11/cache/root; run compat/x11/fetch.sh",
              file=sys.stderr)
        return 2
    wanted = list(BINARIES)
    if args.with_apps:
        wanted += APP_BINARIES + APP_FIXTURES
    missing = [name for name, src in wanted if not os.path.isfile(src)]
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
    for name, src in wanted:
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
    for name, _src in wanted:
        path = os.path.join(bindir, name)
        # The launcher is static; ldd still prints the vdso line only.
        for soname, libsrc in runtime_deps(path):
            if soname in libs:
                continue
            if not os.path.isfile(libsrc):
                raise SystemExit(f"stage: {soname} source missing: {libsrc}")
            libs[soname] = os.path.realpath(libsrc)
    mesa_info = None
    if args.with_gpu:
        mesa_info = stage_mesa_runtime(libs)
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

    # libX11's compose tables and locale data.  Xwayland and real clients
    # (xterm, XIM) open $XLOCALEDIR; the launcher points at /disk/share/X11.
    locale_src = "/usr/share/X11/locale"
    locale_files = 0
    if os.path.isdir(locale_src):
        locale_dst = os.path.join(STAGE, "share", "X11", "locale")
        shutil.copytree(locale_src, locale_dst, dirs_exist_ok=True)
        locale_files = sum(len(files) for _d, _s, files in os.walk(locale_dst))
        print(f"stage: share/X11/locale {locale_files} files")

    font_files = 0
    if args.with_apps:
        # Xft/fontconfig fallback for xterm and the Xlib clients.  The
        # project font tree is the same asset the GTK/Firefox images use.
        fonts_dst = os.path.join(STAGE, "share", "fonts")
        os.makedirs(fonts_dst, exist_ok=True)
        for name in sorted(os.listdir(SYSTEM_FONTS)):
            src = os.path.join(SYSTEM_FONTS, name)
            if os.path.isfile(src) and name.lower().endswith((".ttf", ".otf")):
                shutil.copy2(src, os.path.join(fonts_dst, name))
                font_files += 1
        conf = os.path.join(SYSTEM_FONTS, "fonts.conf")
        if os.path.isfile(conf):
            etc = os.path.join(STAGE, "share", "fonts", "fonts.conf")
            shutil.copy2(conf, etc)
        print(f"stage: share/fonts {font_files} font files")

        # Xt/Xaw clients (xcalc, xterm, xclock) read per-application
        # resources from /etc/X11/app-defaults.  The Ubuntu packages install
        # them under that path; without them a complex Xaw app can start
        # without its geometry/resources or fail to build its widget tree.
        ad_src = os.path.join(PKGROOT, "etc", "X11", "app-defaults")
        ad_files = 0
        if os.path.isdir(ad_src):
            ad_dst = os.path.join(STAGE, "share", "X11", "app-defaults")
            shutil.copytree(ad_src, ad_dst, dirs_exist_ok=True)
            ad_files = sum(len(files) for _d, _s, files in os.walk(ad_dst))
            print(f"stage: share/X11/app-defaults {ad_files} files")

        # Xt's bitmap converter (XLogo/XCalc icon pixmaps) reads
        # /usr/include/X11/bitmaps/xlogo32 and friends.
        bm_src = os.path.join(PKGROOT, "usr", "include", "X11", "bitmaps")
        bm_files = 0
        if os.path.isdir(bm_src):
            bm_dst = os.path.join(STAGE, "usr", "include", "X11", "bitmaps")
            shutil.copytree(bm_src, bm_dst, dirs_exist_ok=True)
            bm_files = sum(len(files) for _d, _s, files in os.walk(bm_dst))
            print(f"stage: usr/include/X11/bitmaps {bm_files} files")

        # Core (bitmap/PCF) fonts.  Xt's XtOpenApplication creates a default
        # fontset before a widget's first MapWindow; with only Xwayland's
        # "built-ins" the server cannot resolve it and Xt clients can stall in
        # their startup loop.
        fx_src = os.path.join(PKGROOT, "usr", "share", "fonts", "X11")
        fx_files = 0
        if os.path.isdir(fx_src):
            fx_dst = os.path.join(STAGE, "share", "fonts", "X11")
            shutil.copytree(fx_src, fx_dst, dirs_exist_ok=True)
            fx_files = sum(len(files) for _d, _s, files in os.walk(fx_dst))
            for fdir, _dirs, files in os.walk(fx_dst):
                if any(n.endswith((".pcf", ".pcf.gz", ".bdf")) for n in files):
                    r = subprocess.run(["mkfontdir", fdir],
                                       capture_output=True, text=True)
                    if r.returncode != 0:
                        raise SystemExit("stage: mkfontdir failed: " +
                                         r.stderr[-2000:])
                    # Xt's default fontset asks for the 'fixed' alias; the
                    # Ubuntu xfonts-base aliases live in /etc/X11/fonts/misc,
                    # not in the font directory mkfontdir writes.  Without
                    # fonts.alias the server cannot resolve 'fixed' and Xt
                    # clients stall before their first map.
                    alias = os.path.join(PKGROOT, "etc", "X11", "fonts",
                                         "misc", "xfonts-base.alias")
                    if os.path.isfile(alias):
                        shutil.copy2(alias, os.path.join(fdir, "fonts.alias"))
                    fx_files += 1
            print(f"stage: share/fonts/X11 {fx_files} files")

    manifest = {
        "xwayland": "24.1.6-1 (Ubuntu 24.04 noble amd64)",
        "x11_apps": "7.7+11build3 (Ubuntu 24.04 noble amd64)",
        "x11_utils": "7.7+6build2 (Ubuntu 24.04 noble amd64)",
        "x11_xserver_utils": "7.7+10build2 (Ubuntu 24.04 noble amd64)",
        "xinput": "1.6.4-1build1 (Ubuntu 24.04 noble amd64)",
        "xterm": "390-1ubuntu3 (Ubuntu 24.04 noble amd64)",
        "mesa_utils": "mesa-utils-bin 9.0.0-2 (Ubuntu 24.04 noble amd64)",
        "libxcvt": "0.1.2-1build1 (Ubuntu 24.04 noble amd64)",
        "libxcb_damage": "1.15-1ubuntu2 (Ubuntu 24.04 noble amd64)",
        "xwayland_patch": xwayland_patch,
        "libc_popen_shell": libc_patch,
        "xkb_data_files": xkb_files,
        "locale_files": locale_files,
        "font_files": font_files,
        "app_defaults_files": ad_files if args.with_apps else 0,
        "bitmap_files": bm_files if args.with_apps else 0,
        "core_font_files": fx_files if args.with_apps else 0,
        "with_apps": args.with_apps,
        "with_gpu": args.with_gpu,
        "mesa": mesa_info,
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
