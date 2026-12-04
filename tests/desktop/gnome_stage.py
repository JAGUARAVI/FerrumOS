#!/usr/bin/env python3
"""Stage the real host GNOME Shell 46 runtime into a large FerrumOS image.

The guest root is the embedded initrd; the staged Linux runtime lives on a
FerrumFS2 partition mounted at ``/disk``.  This script collects the actual
host Ubuntu 24.04 binaries and their complete shared-library closure, plus
the data files GNOME Shell needs (GSettings schemas, GI typelibs, GIO
modules, gdk-pixbuf loaders, GTK immodules, icons, XKB, MIME, fonts, the
GNOME Shell gresources/modes) and writes a BIOS QEMU image that a test can
boot with ``virtio-gpu``.

Layout on the FFS2 partition::

    /bin/gnome-shell /bin/gjs /bin/gdbus /bin/gnome-launch /bin/dbusd
    /lib/*.so                 flat closure (incl. glibc + Mesa softpipe)
    /lib/dri/swrast_dri.so    Mesa DRI driver selected by GALLIUM_DRIVER
    /lib/gbm/dri_gbm.so
    /lib64/ld-linux-x86-64.so.2
    /usr/share/**             GNOME Shell data, schemas, icons, XKB, MIME
    /usr/lib/.../girepository-1.0, mutter-14, gnome-shell typelibs
    /usr/lib/x86_64-linux-gnu/{gio,gdk-pixbuf,gtk-3.0} runtime dirs
    /etc/fonts/**             fontconfig
    /home/ferrum              writable session home

``/usr`` itself is published at runtime as ``/usr -> /disk/usr`` by
``gnome-launch``; the initrd root is writable for directory entries, and the
compiled absolute paths in GLib/GNOME then resolve unchanged.

Usage:
    tests/desktop/gnome_stage.py [--out build/gnome-bios.img] [--rebuild]
"""
from __future__ import annotations

import argparse
import glob
import hashlib
import os
import re
import shutil
import subprocess
import sys
import tempfile

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
BUILD = os.path.join(ROOT, "build")
HOSTLIB = "/usr/lib/x86_64-linux-gnu"
HOSTLIB64 = "/lib64"
HOSTDRI = os.path.join(HOSTLIB, "dri")
MESA = os.path.join(BUILD, "mesa-host")
STAGE_MESA = os.path.join(ROOT, "tests", "gpu", "stage_mesa.py")
MESA_UTILS = os.path.join(BUILD, "mesa-utils")
STAGE_MESA_UTILS = os.path.join(ROOT, "tests", "gpu", "stage_mesa_utils.py")
HOSTFS = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
FFS2_MKFS = os.path.join(ROOT, "ffs2", "target", "release", "ffs2-mkfs")
DISKBIN = os.path.join(BUILD, "diskbin")
GPU_EXEC_SRC = os.path.join(ROOT, "tests", "gpu", "gpu_exec.c")
GPU_EXEC = os.path.join(DISKBIN, "gpu_exec")
GTK3_GL_SRC = os.path.join(ROOT, "tests", "desktop", "gtk3_gl_probe.c")
GTK3_GL = os.path.join(DISKBIN, "gtk3_gl_probe")
GTK4_GL_SRC = os.path.join(ROOT, "tests", "desktop", "gtk4_gl_probe.c")
GTK4_GL = os.path.join(DISKBIN, "gtk4_gl_probe")
XOPEN_SRC = os.path.join(ROOT, "tests", "desktop", "xopen.c")
XOPEN = os.path.join(DISKBIN, "xopen")
GLXPROBE_SRC = os.path.join(ROOT, "tests", "desktop", "glxprobe.c")
GLXPROBE = os.path.join(DISKBIN, "glxprobe")
EGLPROBE_SRC = os.path.join(ROOT, "tests", "desktop", "eglprobe.c")
EGLPROBE = os.path.join(DISKBIN, "eglprobe")
XSHOT_SRC = os.path.join(ROOT, "tests", "desktop", "xshot.c")
XSHOT = os.path.join(DISKBIN, "xshot")
XPAINT_SRC = os.path.join(ROOT, "tests", "desktop", "xpaint.c")
XPAINT = os.path.join(DISKBIN, "xpaint")
SHMPROBE_SRC = os.path.join(ROOT, "tests", "desktop", "shmprobe.c")
SHMPROBE = os.path.join(DISKBIN, "shmprobe")
LAUNCHER_SRC = os.path.join(ROOT, "tests", "desktop", "gnome_launch.c")
LAUNCHER = os.path.join(DISKBIN, "gnome-launch")
GNOME_APP_SRC = os.path.join(ROOT, "tests", "desktop", "gnome_app.c")
GNOME_APP = os.path.join(DISKBIN, "gnome-app")
GNOME_APP_DESKTOP = os.path.join(BUILD, "gnome-app.desktop")
GNOME_APP_DESKTOP_TEXT = """[Desktop Entry]
Type=Application
Name=Ferrum GNOME App
Comment=GTK3 test client for GNOME Mutter window management
Exec=/disk/bin/gnome-app --title "Ferrum GNOME App"
Icon=applications-utilities
Terminal=false
Categories=GNOME;GTK;Utility;
StartupNotify=true
X-Ferrum-Abi=linux
"""
# The X11 lane's staged Xwayland 24.1.6 (compat/x11/stage.py) is the version
# its gate proves on the native compositor, and it already carries the
# /tmp/sh, /tmp/bin/xkbcomp, /disk/share/xkb and /tmp/xkbc string patches.
# Fall back to the host Xwayland only when that stage was not built.
X11_XWAYLAND = os.path.join(ROOT, "compat", "x11", "stage", "bin", "Xwayland")
DEFAULT_OUT = os.path.join(BUILD, "gnome-bios.img")
FS_LABEL = "GNOME"
FS_LBA = 135168
SECTOR = 512


class Skip(Exception):
    pass


class Fail(Exception):
    pass


def run(cmd, **kw):
    return subprocess.run(cmd, capture_output=True, text=True, **kw)


def require(path: str, why: str = "") -> None:
    if not os.path.exists(path):
        raise Skip(f"missing {path}" + (f" ({why})" if why else ""))


def sha256(path: str) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def ldd_closure(paths: list[str], libdirs: list[str] | None = None) -> dict[str, str]:
    """Return {library name: host realpath} for the transitive ldd closure."""
    libdirs = libdirs or []
    env = dict(os.environ)
    if libdirs:
        env["LD_LIBRARY_PATH"] = os.pathsep.join(
            libdirs + ([env["LD_LIBRARY_PATH"]] if env.get("LD_LIBRARY_PATH") else []))
    out: dict[str, str] = {}
    todo = list(paths)
    while todo:
        p = todo.pop()
        if not p or not os.path.exists(p):
            continue
        rp = os.path.realpath(p)
        if rp in out.values():
            continue
        r = run(["ldd", p], env=env)
        for line in (r.stdout + r.stderr).splitlines():
            line = line.strip()
            if not line or line.startswith("linux-vdso"):
                continue
            if "not found" in line:
                name = line.split()[0]
                found = None
                for d in libdirs:
                    cand = os.path.join(d, name)
                    if os.path.exists(cand):
                        found = os.path.realpath(cand)
                        break
                if not found:
                    raise Fail(f"{p}: unresolved library {name}")
                out.setdefault(name, found)
                todo.append(found)
                continue
            m = re.match(r"^\s*(\S+)\s+=>\s+(/\S+)", line)
            if m:
                name = os.path.basename(m.group(1))
                real = os.path.realpath(m.group(2))
                if name not in out:
                    out[name] = real
                    todo.append(real)
                continue
            m = re.match(r"^(/\S+)\s+\(0x", line)
            if m:
                real = os.path.realpath(m.group(1))
                name = os.path.basename(m.group(1))
                out.setdefault(name, real)
                todo.append(real)
    return out


def add_closure(files: dict[str, tuple[str, int]], paths: list[str],
                guest_dir: str = "/lib", mode: int = 0o755,
                libdirs: list[str] | None = None) -> None:
    for name, real in ldd_closure(paths, libdirs).items():
        if name == "ld-linux-x86-64.so.2":
            files["/lib64/ld-linux-x86-64.so.2"] = (real, 0o755)
        else:
            files[f"{guest_dir}/{name}"] = (real, mode)


def patch_same_length(path: str, old: bytes, new: bytes, label: str) -> None:
    """Replace one NUL-terminated path with a shorter one, NUL padded."""
    data = bytearray(open(path, "rb").read())
    n = data.count(old)
    if n != 1:
        raise Fail(f"{label}: expected exactly one {old!r}, found {n}")
    off = data.find(old)
    data[off:off + len(old)] = new + b"\0" * (len(old) - len(new))
    with open(path, "wb") as f:
        f.write(data)
    print(f"gnome-stage: patched {label} {old.decode()} -> {new.decode()}")


PATCHED_LIBC = os.path.join(BUILD, "gnome-libc-popen.so.6")
PATCHED_XWAYLAND = os.path.join(BUILD, "gnome-Xwayland-tmp-sh")


def patch_shell_literal(src: str, dst: str, label: str,
                        require_one: bool) -> int:
    """Replace the ELF's `/bin/sh` literal with `/tmp/sh`.

    The guest root is the initrd, whose `/bin/sh` is the FerrumOS native
    shell, not a Linux ELF.  Xwayland's Popen() and glibc's popen()/system()
    exec that literal.  gnome-launch copies the staged dash to /tmp/sh, so
    the patched programs reach a Linux shell without replacing the native
    one.  Same-length replacement; no other bytes change."""
    data = bytearray(open(src, "rb").read())
    old = b"/bin/sh\x00"
    n = data.count(old)
    if n == 0 or (require_one and n != 1):
        raise Fail(f"{label}: expected {'exactly one' if require_one else 'at least one'} "
                   f"/bin/sh literal, found {n}")
    data = data.replace(old, b"/tmp/sh\x00")
    with open(dst, "wb") as f:
        f.write(data)
    os.chmod(dst, 0o755)
    print(f"gnome-stage: patched {label} /bin/sh -> /tmp/sh "
          f"({n} occurrence(s))")
    return n


SHELL_BACKGROUND_OLD = b"""        } catch (e) {
            this._setLoaded();
            return;
        }"""
# Same byte length as SHELL_BACKGROUND_OLD: the JS resource is stored
# uncompressed inside .gresource.shell_js_resources, and an in-place patch
# preserves every other entry (recompiling the gresource moved a resource
# boundary and made ibusCandidatePopup.js disappear at runtime).
SHELL_BACKGROUND_NEW = b"""        } catch (e) {
            this._loadImage(file);         return;
        }"""


def patch_shell_background_resource(src: str, dst: str) -> None:
    """Make Background._loadFile() paint when the content-type query fails.

    GNOME Shell awaits Gio.File.query_info() and treats any error as "no
    picture", leaving the desktop on primary-color.  On FerrumOS that query
    currently returns G_IO_ERROR_INVALID_ARGUMENT even though open/read and
    GdkPixbuf decode succeed, so the error path loads the file as an image.
    The replacement is byte-length identical; no gresource is recompiled and
    no other shell resource moves.
    """
    data = bytearray(open(src, "rb").read())
    n = data.count(SHELL_BACKGROUND_OLD)
    if n != 1:
        raise Fail("libshell background.js error path changed; update the "
                   f"byte patch (found {n} matches)")
    off = data.find(SHELL_BACKGROUND_OLD)
    data[off:off + len(SHELL_BACKGROUND_OLD)] = SHELL_BACKGROUND_NEW
    if len(SHELL_BACKGROUND_NEW) != len(SHELL_BACKGROUND_OLD):
        raise Fail("libshell background byte patch changed length")
    with open(dst, "wb") as f:
        f.write(data)
    os.chmod(dst, 0o755)
    check = open(dst, "rb").read()
    if SHELL_BACKGROUND_OLD in check or SHELL_BACKGROUND_NEW not in check:
        raise Fail("patched libshell does not carry the background fallback")

# ---------------------------------------------------------------------------
# DT_NEEDED closure verification
#
# `ldd` is a good collector, but it silently elides libraries it cannot load
# and it says nothing about where the *staged* image will look at runtime.
# The guest ld.so sees the FFS2 partition as `/disk`, and gnome-launch puts
# `/disk/lib:/disk/lib64:/disk/usr/lib/x86_64-linux-gnu` on
# LD_LIBRARY_PATH.  This check parses PT_DYNAMIC directly from every staged
# ELF, walks DT_NEEDED transitively, and resolves each name against that
# exact image layout.  A missing name fails the stage instead of producing an
# image that dies later with "error while loading shared libraries".
# ---------------------------------------------------------------------------

PT_LOAD = 1
PT_DYNAMIC = 2
PT_INTERP = 3
DT_NULL = 0
DT_NEEDED = 1
DT_STRTAB = 5
DT_STRSZ = 10
DT_RPATH = 15
DT_RUNPATH = 29

# Runtime search order gnome-launch installs, then ld.so's built-in defaults.
GUEST_LD_DIRS = ("/disk/lib", "/disk/lib64",
                 "/disk/usr/lib/x86_64-linux-gnu",
                 "/disk/usr/lib/gnome-shell",
                 "/disk/usr/lib/x86_64-linux-gnu/mutter-14")
GUEST_DEFAULT_DIRS = ("/lib64", "/usr/lib64", "/lib", "/usr/lib")


def elf_dynamic_info(path: str) -> dict | None:
    """Parse the ELF64 program headers and PT_DYNAMIC tags of *path*.

    Returns ``None`` for a non-ELF or non-x86-64-LE file, otherwise a dict
    with ``needed``, ``rpath``, ``runpath`` and ``interp``.  Only header
    bytes and the dynamic segment are read; libLLVM is 143 MiB.
    """
    try:
        with open(path, "rb") as f:
            ident = f.read(64)
            if len(ident) < 64 or ident[:4] != b"\x7fELF":
                return None
            if ident[4] != 2 or ident[5] != 1:  # ELFCLASS64, ELFDATA2LSB
                return None
            e_phoff = int.from_bytes(ident[32:40], "little")
            e_phentsize = int.from_bytes(ident[54:56], "little")
            e_phnum = int.from_bytes(ident[56:58], "little")
            if e_phentsize < 56 or e_phnum == 0 or e_phnum > 4096:
                return None
            phdrs = f.read(e_phentsize * e_phnum)
            if len(phdrs) < e_phentsize * e_phnum:
                return None
            loads: list[tuple[int, int, int]] = []
            dyn = None
            interp = None
            for i in range(e_phnum):
                o = i * e_phentsize
                p_type = int.from_bytes(phdrs[o:o + 4], "little")
                p_offset = int.from_bytes(phdrs[o + 8:o + 16], "little")
                p_vaddr = int.from_bytes(phdrs[o + 16:o + 24], "little")
                p_filesz = int.from_bytes(phdrs[o + 32:o + 40], "little")
                if p_type == PT_LOAD:
                    loads.append((p_vaddr, p_offset, p_filesz))
                elif p_type == PT_DYNAMIC:
                    dyn = (p_offset, p_filesz)
                elif p_type == PT_INTERP:
                    f.seek(p_offset)
                    raw = f.read(min(p_filesz, 4096))
                    interp = raw.split(b"\0", 1)[0].decode("utf-8", "replace")
            if dyn is None:
                return {"needed": [], "rpath": [], "runpath": [],
                        "interp": interp}
            f.seek(dyn[0])
            raw = f.read(dyn[1])
    except OSError:
        return None
    tags = []
    for j in range(0, len(raw) - 15, 16):
        tag, val = int.from_bytes(raw[j:j + 8], "little", signed=True), \
            int.from_bytes(raw[j + 8:j + 16], "little")
        if tag == DT_NULL:
            break
        tags.append((tag, val))
    strtab_vaddr = next((v for t, v in tags if t == DT_STRTAB), None)
    strsz = next((v for t, v in tags if t == DT_STRSZ), 0)
    if strtab_vaddr is None:
        return {"needed": [], "rpath": [], "runpath": [], "interp": interp}
    strtab_off = None
    for vaddr, poff, filesz in loads:
        if vaddr <= strtab_vaddr < vaddr + filesz:
            strtab_off = poff + (strtab_vaddr - vaddr)
            break
    if strtab_off is None:
        return {"needed": [], "rpath": [], "runpath": [], "interp": interp}
    try:
        with open(path, "rb") as f:
            f.seek(strtab_off)
            strtab = f.read(strsz)
    except OSError:
        return None

    def string(off: int) -> str:
        if off >= len(strtab):
            return ""
        end = strtab.find(b"\0", off)
        if end < 0:
            end = len(strtab)
        return strtab[off:end].decode("utf-8", "replace")

    needed = [string(v) for t, v in tags if t == DT_NEEDED]
    rpath = [string(v) for t, v in tags if t == DT_RPATH]
    runpath = [string(v) for t, v in tags if t == DT_RUNPATH]
    return {"needed": needed, "rpath": rpath, "runpath": runpath,
            "interp": interp}


def _guest_image_key(runtime_path: str) -> str | None:
    """Map a runtime path on the FFS2 data partition to an image key."""
    if runtime_path == "/disk":
        return "/"
    if runtime_path.startswith("/disk/"):
        return runtime_path[len("/disk"):]
    return None  # the initrd root, not part of this image


def verify_closure(files: dict[str, tuple[str, int]]) -> tuple[int, int]:
    """Fail if any staged ELF's transitive DT_NEEDED is not in the image.

    Every staged ELF is a root (gnome-shell, its DSOs, GIO modules, pixbuf
    loaders, immodules, Mesa).  A DT_NEEDED name is resolved exactly as the
    guest loader resolves it: the DT_RPATH/DT_RUNPATH entries (with $ORIGIN
    expanded), then the LD_LIBRARY_PATH directories gnome-launch sets, then
    ld.so's defaults.  Only paths on the staged FFS2 partition count; the
    read-only initrd does not provide Linux libraries.
    """
    img: dict[str, str] = {g: h for g, (h, _m) in files.items()}
    cache: dict[str, dict | None] = {}

    def info_for(key: str) -> dict | None:
        host = img[key]
        if host not in cache:
            cache[host] = elf_dynamic_info(host)
        return cache[host]

    def resolve(name: str, origin_runtime: str, extra_dirs=()) -> str | None:
        if "/" in name:
            key = _guest_image_key(name) if name.startswith("/") else None
            return key if key in img else None
        dirs = [d.replace("${ORIGIN}", origin_runtime)
                  .replace("$ORIGIN", origin_runtime) for d in extra_dirs]
        dirs += list(GUEST_LD_DIRS)
        dirs += list(GUEST_DEFAULT_DIRS)
        for d in dirs:
            key = _guest_image_key(os.path.normpath(os.path.join(d, name)))
            if key is not None and key in img:
                return key
        return None

    roots = sorted(k for k in img
                   if img[k] and os.path.isfile(img[k])
                   and open(img[k], "rb").read(4) == b"\x7fELF")
    missing: list[str] = []
    edges = 0
    checked = 0
    for root in roots:
        seen = {root}
        todo = [root]
        while todo:
            cur = todo.pop()
            info = info_for(cur)
            if info is None:
                continue
            checked += 1
            origin = os.path.dirname("/disk" + cur)
            search = list(info["rpath"]) + list(info["runpath"])
            for need in info["needed"]:
                edges += 1
                hit = resolve(need, origin, search)
                if hit is None:
                    missing.append(f"  {cur} needs {need} "
                                   f"(RPATH/RUNPATH={search or 'none'})")
                elif hit not in seen:
                    seen.add(hit)
                    todo.append(hit)
    if missing:
        raise Fail("staged DT_NEEDED closure is incomplete "
                   f"({len(missing)} missing edge(s)):\n"
                   + "\n".join(sorted(set(missing)))
                   + "\nsearched: " + " ".join(GUEST_LD_DIRS
                                               + GUEST_DEFAULT_DIRS))
    # The kernel maps PT_INTERP from the image (/disk/lib64/...).  It is not
    # a DT_NEEDED, so check it explicitly for every dynamic executable.
    interp = "/lib64/ld-linux-x86-64.so.2"
    for key in roots:
        info = info_for(key)
        if info and info["interp"] and info["interp"] not in ("", interp):
            raise Fail(f"{key}: unsupported PT_INTERP {info['interp']!r} "
                       f"(only {interp} is staged)")
    if interp not in img:
        raise Fail(f"missing ELF interpreter {interp}")
    return checked, edges


def walk(files: dict[str, tuple[str, int]], host_root: str, guest_root: str,
         mode: int = 0o644, skip_dirs=()) -> None:
    for dirpath, dirnames, names in os.walk(host_root):
        dirnames[:] = sorted(d for d in dirnames if d not in skip_dirs)
        for name in sorted(names):
            src = os.path.join(dirpath, name)
            if not os.path.isfile(src):
                continue
            rel = os.path.relpath(src, host_root)
            files[os.path.join(guest_root, rel)] = (os.path.realpath(src), mode)


def build_launcher() -> None:
    require(LAUNCHER_SRC)
    os.makedirs(DISKBIN, exist_ok=True)
    if (os.path.exists(LAUNCHER)
            and os.path.getmtime(LAUNCHER) >= os.path.getmtime(LAUNCHER_SRC)):
        return
    r = run(["gcc", "-O2", "-static", "-no-pie", "-Wall", "-Wextra",
             LAUNCHER_SRC, "-o", LAUNCHER])
    if r.returncode != 0:
        raise Fail("gnome-launch build failed:\n" + r.stderr[-4000:])
    print(f"gnome-stage: built {LAUNCHER} ({os.path.getsize(LAUNCHER)} bytes)")


def stage_control_center(files: dict[str, tuple[str, int]]) -> bool:
    """Stage gnome-control-center (Settings) and its runtime closure.

    Ubuntu 24.04's gnome-control-center 46 compiles every panel into the
    binary, so the package needs the executable, the GTK4/libadwaita runtime
    that gnome-shell already links, the panel metadata (`gnome-control-center`
    data dir), the icon themes and the desktop entries.  Returns False when
    the host image does not carry the program (the gate then reports Settings
    as unavailable instead of pretending it launched)."""
    binary = "/usr/bin/gnome-control-center"
    if not os.path.exists(binary):
        print("gnome-stage: gnome-control-center not installed; "
              "Settings stage unavailable")
        return False
    files["/bin/gnome-control-center"] = (os.path.realpath(binary), 0o755)
    add_closure(files, [binary])
    data = "/usr/share/gnome-control-center"
    if os.path.isdir(data):
        walk(files, data, data)
    # The panel entries are only useful with the binary; stage the whole
    # applications directory subset the control center owns.
    for entry in sorted(glob.glob("/usr/share/applications/gnome-*-panel.desktop")):
        files["/usr/share/applications/" + os.path.basename(entry)] = (
            os.path.realpath(entry), 0o644)
    for src in ("/usr/share/applications/org.gnome.Settings.desktop",):
        if os.path.exists(src):
            files["/usr/share/applications/" + os.path.basename(src)] = (
                os.path.realpath(src), 0o644)
    # Adwaita/legacy icons the panel rows and the app-grid tile use.
    for tree in ("/usr/share/icons/hicolor",):
        if os.path.isdir(tree):
            walk(files, tree, tree)
    return True


def build_gnome_app() -> str | None:
    """Build the GTK3 test application and its desktop entry.

    The application is a normal dynamically linked GTK client; the package
    already carries the GTK3 stack for the shell.  When the host lacks the
    GTK3 development files the application is skipped (the gate then reports
    that stage as unavailable rather than pretending it ran)."""
    require(GNOME_APP_SRC)
    os.makedirs(DISKBIN, exist_ok=True)
    if not (os.path.exists(GNOME_APP)
            and os.path.getmtime(GNOME_APP) >= os.path.getmtime(GNOME_APP_SRC)):
        pc = run(["pkg-config", "--cflags", "--libs", "gtk+-3.0"])
        if pc.returncode != 0:
            print("gnome-stage: gtk+-3.0 development files missing; "
                  "skipping gnome-app")
            return None
        r = run(["gcc", "-O2", "-Wall", "-Wextra", GNOME_APP_SRC,
                 "-o", GNOME_APP] + pc.stdout.split())
        if r.returncode != 0:
            print("gnome-stage: gnome-app build failed; skipping:\n"
                  + r.stderr[-2000:])
            return None
        print(f"gnome-stage: built {GNOME_APP} ({os.path.getsize(GNOME_APP)} bytes)")
    with open(GNOME_APP_DESKTOP, "w", encoding="utf-8") as f:
        f.write(GNOME_APP_DESKTOP_TEXT)
    return GNOME_APP


def ensure_mesa() -> None:
    if not os.path.isdir(os.path.join(MESA, "src", "gallium")):
        r = run([sys.executable, STAGE_MESA])
        if r.returncode != 0:
            raise Fail("Mesa softpipe staging failed:\n" + r.stdout + r.stderr)


def ensure_mesa_utils() -> bool:
    """Stage the real mesa-utils clients; False means this host cannot."""
    names = ("eglinfo", "es2_info", "glxinfo", "glxgears", "es2gears_x11")
    if all(os.path.exists(os.path.join(MESA_UTILS, "bin", n)) for n in names):
        return True
    r = run([sys.executable, STAGE_MESA_UTILS])
    if r.returncode != 0:
        print("gnome-stage: real GL clients unavailable: "
              + (r.stdout.strip().splitlines() or ["?"])[-1])
        return False
    print("gnome-stage: " + r.stdout.strip())
    return True


def build_gpu_clients() -> dict[str, str]:
    """Build the dynamic Linux-ABI GL launcher and GTK GL probes."""
    os.makedirs(DISKBIN, exist_ok=True)
    built: dict[str, str] = {}
    require(GPU_EXEC_SRC)
    if (not os.path.exists(GPU_EXEC)
            or os.path.getmtime(GPU_EXEC) < os.path.getmtime(GPU_EXEC_SRC)):
        r = run(["gcc", "-O2", "-Wall", "-Wextra", GPU_EXEC_SRC, "-o", GPU_EXEC])
        if r.returncode != 0:
            raise Fail("gpu_exec build failed:\n" + r.stderr[-4000:])
    built["gpu-exec"] = GPU_EXEC
    for name, src, out, pkg, extra in (
            ("gtk3-gl-probe", GTK3_GL_SRC, GTK3_GL, "gtk+-3.0", ["-lGL"]),
            ("gtk4-gl-probe", GTK4_GL_SRC, GTK4_GL, "gtk4", ["-lGLESv2"])):
        require(src)
        if (os.path.exists(out) and os.path.getmtime(out) >= os.path.getmtime(src)):
            built[name] = out
            continue
        pc = run(["pkg-config", "--cflags", "--libs", pkg])
        if pc.returncode != 0:
            print(f"gnome-stage: {pkg} headers missing; skip {name}")
            continue
        cmd = ["gcc", "-O2", "-Wall", src, "-o", out] \
            + pc.stdout.split() + extra
        r = run(cmd)
        if r.returncode != 0:
            print(f"gnome-stage: {name} build failed; skip:\n" + r.stderr[-2000:])
            continue
        built[name] = out
    return built


def generate_c_locale(out: str) -> None:
    if os.path.isdir(os.path.join(out, "C.utf8")):
        return
    os.makedirs(out, exist_ok=True)
    r = run(["localedef", "-i", "C", "-f", "UTF-8", os.path.join(out, "C.utf8")])
    if r.returncode != 0:
        raise Fail("localedef C.UTF-8 failed:\n" + r.stdout + r.stderr)


def write_fontconfig(path: str) -> None:
    os.makedirs(os.path.dirname(path), exist_ok=True)
    conf = """<?xml version="1.0"?>
<!DOCTYPE fontconfig SYSTEM "urn:fontconfig:fonts.dtd">
<fontconfig>
  <dir>/usr/share/fonts/truetype/dejavu</dir>
  <dir>/usr/share/fonts/opentype/cantarell</dir>
  <dir>/disk/fonts</dir>
  <cachedir>/disk/var/cache/fontconfig</cachedir>
  <include ignore_missing="yes">/etc/fonts/conf.d</include>
  <config><rescan><int>30</int></rescan></config>
</fontconfig>
"""
    with open(path, "w", encoding="utf-8") as f:
        f.write(conf)


def stage_tree(include_hyprland: bool = True) -> tuple[dict[str, tuple[str, int]], dict]:
    """Return ({guest path: (host path, mode)}, provenance info).

    ``include_hyprland=False`` is used by the GNOME package builder: the
    Hyprland closure is an optional desktop lane, not a GNOME dependency, and
    a GNOME runtime package must not carry 35 MiB of unrelated compositor.
    """
    ensure_mesa()
    build_launcher()
    have_utils = ensure_mesa_utils()
    gpu_clients = build_gpu_clients()
    files: dict[str, tuple[str, int]] = {}
    prov: dict = {"host": {}, "mesa": {}, "closure": {}}

    def add(guest: str, host: str, mode: int = 0o644) -> None:
        if not os.path.exists(host):
            raise Skip(f"missing {host}")
        files[guest] = (os.path.realpath(host), mode)

    # --- GNOME binaries ----------------------------------------------------
    add("/bin/gnome-shell", "/usr/bin/gnome-shell", 0o755)
    add("/bin/gjs", "/usr/bin/gjs-console", 0o755)
    add("/bin/gdbus", "/usr/bin/gdbus", 0o755)
    add("/bin/gnome-launch", LAUNCHER, 0o755)
    # A real GTK3 application the packaged session can launch from the Shell.
    # It is a normal Linux-ABI client (four solid quadrants + a title band) and
    # the desktop gate uses it to prove Mutter window management; the desktop
    # entry below makes it visible in the app grid.
    app = build_gnome_app()
    if app:
        add("/bin/gnome-app", app, 0o755)
        add("/usr/share/applications/org.ferrum.GnomeApp.desktop",
            os.path.join(BUILD, "gnome-app.desktop"), 0o644)
    # The shell's in-process automation module (test-only control surface).
    js = os.path.join(ROOT, "tests/desktop/gnome_desktop.js")
    add("/usr/share/ferrum-gnome/gnome-desktop.js", js, 0o644)
    add("/bin/dbusd", os.path.join(DISKBIN, "dbusd"), 0o755)
    add("/bin/wayland-native", os.path.join(DISKBIN, "wayland-native"), 0o755)
    xwayland = X11_XWAYLAND if os.path.exists(X11_XWAYLAND) else "/usr/bin/Xwayland"
    add("/bin/Xwayland", xwayland, 0o755)
    add("/bin/xkbcomp", "/usr/bin/xkbcomp", 0o755)
    add("/usr/bin/Xwayland", xwayland, 0o755)
    add("/usr/bin/xkbcomp", "/usr/bin/xkbcomp", 0o755)
    # The X11 lane's self-contained keymap: Xwayland's XKB init compiles this
    # in seconds under TCG, while the full rules tree takes minutes.  The
    # full tree stays staged for client-side libxkbcommon.
    add("/share/xkb/us.xkb", os.path.join(ROOT, "tests", "x11", "min.xkb"),
        0o644)
    # Real Linux shell for system()/popen() and #! scripts.  The initrd
    # /bin/sh is a FerrumOS-native ELF and cannot be a Linux interpreter.
    add("/bin/sh", "/bin/dash", 0o755)
    add("/bin/bash", "/bin/bash", 0o755)
    # Linux shells and GLib helpers exec /bin/sleep; without this the native
    # FerrumOS sleep is selected and returns ENOEXEC.
    add("/bin/sleep", "/usr/bin/sleep", 0o755)
    add_closure(files, ["/bin/dash", "/bin/bash", "/usr/bin/sleep"])
    # Xwayland compiles its keymap with popen("xkbcomp ..."), i.e. through
    # /bin/sh.  The initrd's /bin/sh is the FerrumOS native shell, which a
    # Linux task cannot exec; stage the real Linux shell at /disk/bin/sh so
    # the Linux exec path has a working /bin/sh without replacing the native
    # one.  The compiler command then finds /disk/bin/xkbcomp via PATH.
    # A real X11 client used by the Xwayland isolation gate.
    r = run(["gcc", "-O2", "-Wall", XOPEN_SRC, "-o", XOPEN, "-lX11"])
    if r.returncode != 0:
        raise Fail("xopen build failed:\n" + r.stderr[-3000:])
    add("/bin/xopen", XOPEN, 0o755)
    add_closure(files, [XOPEN])
    # Minimal GLX client: distinguishes a GLX/Xwayland hang from a mutter
    # renderer bug during the nested-shell debug run.
    r = run(["gcc", "-O2", "-Wall", GLXPROBE_SRC, "-o", GLXPROBE,
             "-lX11", "-lGL"])
    if r.returncode != 0:
        raise Fail("glxprobe build failed:\n" + r.stderr[-3000:])
    add("/bin/glxprobe", GLXPROBE, 0o755)
    add_closure(files, [GLXPROBE])
    # Mutter's nested renderer picks EGL Xlib, not GLX, whenever it runs as a
    # Wayland compositor; probe that path separately.
    r = run(["gcc", "-O2", "-Wall", EGLPROBE_SRC, "-o", EGLPROBE,
             "-lEGL", "-lX11", "-lGL"])
    if r.returncode != 0:
        raise Fail("eglprobe build failed:\n" + r.stderr[-3000:])
    add("/bin/eglprobe", EGLPROBE, 0o755)
    add_closure(files, [EGLPROBE])

    # --- real GL/GLES/GLX clients (mesa-utils) and toolkit GL widgets ------
    # These are unmodified host programs: eglinfo/es2_info/glxinfo/glxgears
    # from Ubuntu mesa-utils-bin plus GTK3/GTK4 GtkGLArea probes.  The GPU
    # gates run them through Xwayland and EGL to prove the renderer with real
    # clients, not only the repository's C probes.  Missing host package or
    # GTK headers is recorded and simply omits the client, never faked.
    add("/bin/gpu-exec", GPU_EXEC, 0o755)
    add_closure(files, [GPU_EXEC])
    if have_utils:
        util_paths = []
        for p in sorted(glob.glob(os.path.join(MESA_UTILS, "bin", "*"))):
            add("/bin/" + os.path.basename(p), p, 0o755)
            util_paths.append(p)
        provjson = os.path.join(MESA_UTILS, "provenance.json")
        if os.path.exists(provjson):
            add("/share/mesa-utils-provenance.json", provjson, 0o644)
        add_closure(files, util_paths)
    add("/usr/bin/timeout", "/usr/bin/timeout", 0o755)
    add_closure(files, ["/usr/bin/timeout"])
    for name, path in gpu_clients.items():
        if name == "gpu-exec":
            continue
        add("/bin/" + name, path, 0o755)
        add_closure(files, [path])
    # X window inspector: lists mutter's X11 stage window attributes and
    # samples its pixels to separate a client-side paint failure from an
    # Xwayland forwarding failure.
    r = run(["gcc", "-O2", "-Wall", XSHOT_SRC, "-o", XSHOT, "-lX11"])
    if r.returncode != 0:
        raise Fail("xshot build failed:\n" + r.stderr[-3000:])
    add("/bin/xshot", XSHOT, 0o755)
    add_closure(files, [XSHOT])
    # Prime-buffer window client: paints four quadrants and holds, so the
    # compositor's wl_drm import can be checked without starting GNOME.
    r = run(["gcc", "-O2", "-Wall", XPAINT_SRC, "-o", XPAINT, "-lX11"])
    if r.returncode != 0:
        raise Fail("xpaint build failed:\n" + r.stderr[-3000:])
    add("/bin/xpaint", XPAINT, 0o755)
    add_closure(files, [XPAINT])
    # MIT-SHM attach/put against Xwayland: Mesa's swrast EGL path depends on
    # a segment staying attachable after IPC_RMID and has no PutImage
    # fallback when the attach fails.
    r = run(["gcc", "-O2", "-Wall", SHMPROBE_SRC, "-o", SHMPROBE,
             "-lX11", "-lXext"])
    if r.returncode != 0:
        raise Fail("shmprobe build failed:\n" + r.stderr[-3000:])
    add("/bin/shmprobe", SHMPROBE, 0o755)
    add_closure(files, [SHMPROBE])
    # Minimal X11 WM: rootless Xwayland only creates a Wayland surface for a
    # top-level X window after a WM redirects subwindows through Composite.
    # Mutter's own nested window is such a client of the parent X server.
    x11wm = os.path.join(ROOT, "tests", "x11", "x11_wm.c")
    x11wm_bin = os.path.join(DISKBIN, "x11-wm")
    r = run(["gcc", "-O2", "-Wall", x11wm, "-o", x11wm_bin,
             "-lX11", "-lXcomposite"])
    if r.returncode != 0:
        raise Fail("x11-wm build failed:\n" + r.stderr[-3000:])
    add("/bin/x11-wm", x11wm_bin, 0o755)
    add_closure(files, [x11wm_bin])

    # --- Hyprland (noble PPA build, glibc 2.38 ABI) ------------------------
    hypr = os.environ.get("FERRUM_HYPR_ROOT", "/tmp/opencode/hyprdeb/root")
    if include_hyprland and os.path.isdir(hypr):
        add("/bin/hyprland", os.path.join(hypr, "usr/bin/Hyprland"), 0o755)
        add("/bin/hyprctl", os.path.join(hypr, "usr/bin/hyprctl"), 0o755)
        add("/usr/bin/Hyprland", os.path.join(hypr, "usr/bin/Hyprland"), 0o755)
        add("/usr/bin/hyprctl", os.path.join(hypr, "usr/bin/hyprctl"), 0o755)
        hyprlib = os.path.join(hypr, "usr/lib/x86_64-linux-gnu")
        if os.path.isdir(hyprlib):
            for p in sorted(glob.glob(os.path.join(hyprlib, "*.so*"))):
                if os.path.islink(p) and not os.path.exists(p):
                    continue
                add("/lib/" + os.path.basename(p), p, 0o755)
        add_closure(files, [os.path.join(hypr, "usr/bin/Hyprland"),
                            os.path.join(hypr, "usr/bin/hyprctl")],
                    libdirs=[hyprlib, HOSTLIB])
        conf = os.path.join(BUILD, "hyprland.conf")
        with open(conf, "w", encoding="utf-8") as f:
            f.write("monitor=,preferred,auto,1\n"
                    "general {\n  gaps_in = 5\n  gaps_out = 10\n"
                    "  border_size = 2\n}\n"
                    "decoration {\n  rounding = 8\n}\n"
                    "animations {\n  enabled = false\n}\n")
        add("/etc/hypr/hyprland.conf", conf, 0o644)
    # GNOME Shell's own DSOs are roots, not dependencies of another binary;
    # the linker records them as DT_NEEDED of gnome-shell but ldd's closure
    # walk only records the dependencies it finds, so copy them explicitly.
    for name in ("libshell-14.so", "libst-14.so", "libgnome-shell-menu.so",
                 "libgvc.so", "libshew-0.so"):
        add("/lib/" + name, "/usr/lib/gnome-shell/" + name, 0o755)
    for p in sorted(glob.glob("/usr/lib/x86_64-linux-gnu/mutter-14/*.so.0")):
        add("/lib/" + os.path.basename(p), p, 0o755)

    # --- library closure ---------------------------------------------------
    roots = ["/usr/bin/gnome-shell", "/usr/bin/gjs-console",
             "/usr/bin/gdbus", "/usr/lib/gnome-shell/libshell-14.so",
             xwayland, "/usr/bin/xkbcomp", "/bin/dash", "/bin/bash",
             "/usr/bin/sleep"]
    # Every staged shell DSO is a closure root too: a DSO that is only
    # dlopen()ed (libgvc) still has DT_NEEDED libraries the image must have.
    roots += sorted(glob.glob("/usr/lib/gnome-shell/*.so*"))
    roots += sorted(glob.glob("/usr/lib/x86_64-linux-gnu/mutter-14/*.so.0"))
    # The JS imports these through GIRepository; they are not DT_NEEDED by
    # gnome-shell itself.
    extra = ["libgtk-3.so.0", "libgdk-3.so.0", "libatk-1.0.so.0",
             "libatk-bridge-2.0.so.0", "libatspi.so.0",
             "libgdk_pixbuf-2.0.so.0", "libgraphene-1.0.so.0",
             "libgnome-desktop-4.so.2", "libnm.so.0", "libsoup-3.0.so.0",
             "libgweather-4.so.0", "libgeoclue-2.so.0", "libupower-glib.so.3",
             "libpolkit-gobject-1.so.0", "libpolkit-agent-1.so.0",
             "libgcr-4.so.4", "libgck-2.so.2", "libibus-1.0.so.5",
             "libaccountsservice.so.0", "libgdm.so.1",
             "libnss_files.so.2", "libnss_dns.so.2", "libnss_compat.so.2",
             "libjson-glib-1.0.so.0", "libmbim-glib.so.4",
             "libmm-glib.so.0", "libqmi-glib.so.5",
             "libgnome-bluetooth-3.0.so.13", "libadwaita-1.so.0",
             "libgnome-bg-4.so.2", "libgtk-4.so.1", "libnma-gtk4.so.0",
             "libgstreamer-1.0.so.0", "libgstbase-1.0.so.0",
             "libgstcontroller-1.0.so.0", "libgstcheck-1.0.so.0",
             "libgstnet-1.0.so.0", "libharfbuzz-gobject.so.0",
             "libpangoxft-1.0.so.0",
             # libgvc.so (the GDM voice-control DSO shipped with gnome-shell)
             # links libpulse; stage it even though the headless shell does
             # not load gvc, so the staged closure has no untestable hole.
             "libpulse.so.0", "libpulse-mainloop-glib.so.0"]
    for name in extra:
        p = os.path.join(HOSTLIB, name)
        if os.path.exists(p):
            # The root itself is part of the runtime even when nothing in
            # `roots` links it (libpulse-mainloop-glib is only needed by
            # libgvc).  Stage it, then walk its own dependencies.
            add("/lib/" + os.path.basename(name), p, 0o755)
            roots.append(p)
    add_closure(files, roots)

    # Xwayland reaches xkbcomp through a shell: its own Popen() and glibc's
    # popen()/system() exec the literal /bin/sh.  The initrd /bin/sh is the
    # FerrumOS native shell, so a Linux child cannot exec it (ENOEXEC).  Point
    # both literals at /tmp/sh, which gnome-launch fills with the staged dash.
    libc = files.get("/lib/libc.so.6")
    if libc is None:
        raise Fail("staged closure has no /lib/libc.so.6 to patch")
    patch_shell_literal(libc[0], PATCHED_LIBC, "libc.so.6 popen", True)
    files["/lib/libc.so.6"] = (PATCHED_LIBC, libc[1])
    xway = files.get("/usr/bin/Xwayland")
    if xway is None:
        raise Fail("staged image has no /usr/bin/Xwayland to patch")
    raw = open(xway[0], "rb").read()
    if b"/tmp/sh\x00" in raw and b"/tmp/xkbc/\x00" in raw:
        # compat/x11/stage.py already applied the same-length patches to the
        # pinned Xwayland 24.1.6.  Copy it unchanged; do not look for the
        # original /bin/sh or /usr/share/X11/... strings again.
        shutil.copy2(xway[0], PATCHED_XWAYLAND)
        os.chmod(PATCHED_XWAYLAND, 0o755)
        print("gnome-stage: Xwayland already carries the /tmp sh/xkbc patches")
    else:
        patch_shell_literal(xway[0], PATCHED_XWAYLAND, "Xwayland Popen", False)
        patch_same_length(PATCHED_XWAYLAND,
                          b"/usr/share/X11/xkb/compiled/\x00",
                          b"/tmp/xkbc/\x00",
                          "Xwayland XKB compiled dir")
    files["/usr/bin/Xwayland"] = (PATCHED_XWAYLAND, xway[1])
    files["/bin/Xwayland"] = (PATCHED_XWAYLAND, 0o755)

    # GIO modules (TLS, proxy, dconf) and their private dependencies.
    for p in sorted(glob.glob(os.path.join(HOSTLIB, "gio", "modules", "*.so"))):
        add("/usr/lib/x86_64-linux-gnu/gio/modules/" + os.path.basename(p), p, 0o755)
        add_closure(files, [p])

    # gdk-pixbuf loaders + cache.
    pixdir = os.path.join(HOSTLIB, "gdk-pixbuf-2.0", "2.10.0")
    for p in sorted(glob.glob(os.path.join(pixdir, "loaders", "*.so"))):
        add("/usr/lib/x86_64-linux-gnu/gdk-pixbuf-2.0/2.10.0/loaders/"
            + os.path.basename(p), p, 0o755)
        add_closure(files, [p])
    add("/usr/lib/x86_64-linux-gnu/gdk-pixbuf-2.0/2.10.0/loaders.cache",
        os.path.join(pixdir, "loaders.cache"))

    # GTK immodules + cache.
    gtkim = os.path.join(HOSTLIB, "gtk-3.0", "3.0.0")
    for p in sorted(glob.glob(os.path.join(gtkim, "immodules", "*.so"))):
        add("/usr/lib/x86_64-linux-gnu/gtk-3.0/3.0.0/immodules/"
            + os.path.basename(p), p, 0o755)
        add_closure(files, [p])
    add("/usr/lib/x86_64-linux-gnu/gtk-3.0/3.0.0/immodules.cache",
        os.path.join(gtkim, "immodules.cache"))

    # --- Mesa softpipe -----------------------------------------------------
    m = MESA
    mesa_map = {
        "src/egl/libEGL.so.1": "/lib/libEGL.so.1",
        "src/egl/libEGL_mesa.so.0": "/lib/libEGL_mesa.so.0",
        "src/gles/libGLESv2.so.2": "/lib/libGLESv2.so.2",
        "src/gbm/libgbm.so.1": "/lib/libgbm.so.1",
        "src/gbm/backends/dri/dri_gbm.so": "/lib/gbm/dri_gbm.so",
        "src/gallium/targets/dri/swrast_dri.so": "/lib/dri/swrast_dri.so",
        "src/gallium/targets/dri/kms_swrast_dri.so": "/lib/dri/kms_swrast_dri.so",
        "src/gallium/targets/dri/virtio_gpu_dri.so": "/lib/dri/virtio_gpu_dri.so",
        "src/gallium/targets/dri/libLLVM.so.20.1": "/lib/libLLVM.so.20.1",
        "share/glvnd/egl_vendor.d/50_mesa.json":
            "/share/glvnd/egl_vendor.d/50_mesa.json",
    }
    for rel, guest in mesa_map.items():
        add(guest, os.path.join(m, rel), 0o755 if guest.endswith(".so") or
            ".so." in guest else 0o644)
    gallium = sorted(glob.glob(os.path.join(
        m, "src/gallium/targets/dri/libgallium-*.so")))
    if not gallium:
        raise Fail("mesa-host has no libgallium")
    add("/lib/" + os.path.basename(gallium[0]), gallium[0], 0o755)
    # The Mesa DSOs' own closure (libdrm, libxcb, libstdc++ ...) is already
    # covered by the GNOME closure above; add anything still missing.
    # libGLX_mesa is the glvnd GLX vendor library: glxinfo/glxgears (and
    # Mutter when it uses GLX) load it through libGLX's
    # libGLX_%s.so.0 lookup.  Without it the client sees zero GLX configs
    # even though the X server logged "Initialized glamor GL provider".
    add_closure(files, [gallium[0],
                        os.path.join(m, "src/egl/libEGL_mesa.so.0"),
                        os.path.join(m, "src/gbm/backends/dri/dri_gbm.so"),
                        os.path.join(HOSTLIB, "libGLX_mesa.so.0")])
    add("/lib/libGLX_mesa.so.0", os.path.join(HOSTLIB, "libGLX_mesa.so.0"),
        0o755)
    # libgallium has DT_NEEDED libLLVM.so.20.1, so the closure walk above
    # resolves the *host* 143 MiB LLVM and would silently replace the
    # symbol-only stub staged at /lib/libLLVM.so.20.1.  softpipe never calls
    # LLVM; put the stub back after the closure walk (the documented Mesa
    # staging contract in tests/gpu/stage_mesa.py).  Earlier images carried
    # the real LLVM despite the evidence text; this makes the staged bytes
    # match the claim and cuts the image/runtime by 143 MiB.
    stub_llvm = os.path.join(m, "src/gallium/targets/dri/libLLVM.so.20.1")
    add("/lib/libLLVM.so.20.1", stub_llvm, 0o755)

    # --- GNOME data files --------------------------------------------------
    walk(files, "/usr/share/gnome-shell", "/usr/share/gnome-shell")
    add("/usr/share/glib-2.0/schemas/gschemas.compiled",
        "/usr/share/glib-2.0/schemas/gschemas.compiled")
    walk(files, "/usr/lib/x86_64-linux-gnu/girepository-1.0",
         "/usr/lib/x86_64-linux-gnu/girepository-1.0")
    # GJS ships GjsPrivate outside the public typelib directory; its Gio
    # override requires it and aborts the shell JS without it.
    walk(files, "/usr/lib/x86_64-linux-gnu/gjs",
         "/usr/lib/x86_64-linux-gnu/gjs")
    walk(files, "/usr/lib/x86_64-linux-gnu/mutter-14",
         "/usr/lib/x86_64-linux-gnu/mutter-14",
         skip_dirs=("plugins",))
    walk(files, "/usr/lib/gnome-shell", "/usr/lib/gnome-shell")
    walk(files, "/usr/share/icons/Adwaita", "/usr/share/icons/Adwaita")
    walk(files, "/usr/share/icons/hicolor", "/usr/share/icons/hicolor")
    walk(files, "/usr/share/X11/xkb", "/usr/share/X11/xkb")
    # Xwayland is launched with -xkbdir /disk/share/xkb.  It needs the full
    # rules/keycodes/symbols tree there, not just the us.xkb keymap (the X11
    # lane stages the same layout).
    walk(files, "/usr/share/X11/xkb", "/share/xkb")
    walk(files, "/usr/share/mime", "/usr/share/mime")
    # libgweather loads its location database from the compiled-in libdir
    # when the date menu initialises; without Locations.bin
    # gweather_location_ref_for_idx() asserts and aborts the whole shell.
    walk(files, "/usr/lib/x86_64-linux-gnu/libgweather-4",
         "/usr/lib/x86_64-linux-gnu/libgweather-4")
    # iso-codes XML backs locale/country names (warnings only, but cheap).
    walk(files, "/usr/share/xml/iso-codes", "/usr/share/xml/iso-codes")
    walk(files, "/usr/share/fonts/truetype/dejavu",
         "/usr/share/fonts/truetype/dejavu")
    walk(files, "/usr/share/fonts/opentype/cantarell",
         "/usr/share/fonts/opentype/cantarell")
    walk(files, "/usr/share/dbus-1/interfaces", "/usr/share/dbus-1/interfaces")
    # Localized shell strings are optional; the gate runs in C.UTF-8.
    walk(files, "/usr/share/locale/en", "/usr/share/locale/en")
    walk(files, "/usr/share/locale/en_GB", "/usr/share/locale/en_GB")

    # Locale data: a real C.UTF-8, not LANG=C.
    loc = os.path.join(BUILD, "gnome-locale")
    generate_c_locale(loc)
    walk(files, os.path.join(loc, "C.utf8"), "/usr/lib/locale/C.utf8")

    # fontconfig: the host's config tree plus a guest-specific cache dir.
    walk(files, "/etc/fonts/conf.d", "/etc/fonts/conf.d")
    write_fontconfig(os.path.join(BUILD, "gnome-fonts.conf"))
    add("/etc/fonts/fonts.conf", os.path.join(BUILD, "gnome-fonts.conf"))

    # Application desktop entries the Shell reads for the app grid.  The
    # Settings entry launches gnome-control-center; it is only staged when the
    # package carries the control center (the About/Network panels come from
    # the gnome-control-center package).
    for entry in ("/usr/share/applications/org.gnome.Settings.desktop",
                  "/usr/share/applications/gnome-about-panel.desktop",
                  "/usr/share/applications/gnome-network-panel.desktop"):
        if os.path.exists(entry):
            add(entry, os.path.basename(entry), 0o644)

    # --- gnome-control-center ----------------------------------------------
    # The Settings app the Shell launches from the app grid.  It is a real
    # GTK4/libadwaita program; its panel code is compiled into the binary
    # (the Ubuntu 46 build has no panel DSOs), so the runtime closure is the
    # binary plus its libs and the Adwaita icon data.  When the host does not
    # have it staged the tree keeps the shell-only desktop and the gate
    # reports the Settings stage as unavailable.
    stage_control_center(files)

    # Fontconfig's XDG data dir (for font dirs under /usr/share/fonts).
    walk(files, "/usr/share/fontconfig", "/usr/share/fontconfig")

    # A writable home marker so FFS2 has the directory even before first use.
    keep = os.path.join(BUILD, "gnome-home-keep")
    with open(keep, "w", encoding="utf-8") as f:
        f.write("ferrum\n")
    add("/home/ferrum/.keep", keep)
    add("/var/cache/fontconfig/.keep", keep)

    # Session metadata copied for the display manager's chooser.
    for src, dst in (
        ("/usr/share/wayland-sessions/gnome.desktop",
         "/usr/share/wayland-sessions/gnome.desktop"),
        ("/usr/share/xsessions/gnome.desktop",
         "/usr/share/xsessions/gnome.desktop"),
    ):
        if os.path.exists(src):
            add(dst, src)

    # GNOME Shell calls g_irepository_prepend_library_path() with the
    # absolute /usr/lib/gnome-shell and /usr/lib/x86_64-linux-gnu/mutter-14
    # directories.  GIRepository then dlopen()s the typelib shlib through
    # those absolute paths, while the shell binary's DT_NEEDED would find a
    # flat /disk/lib copy.  Two mappings of libshell have separate statics;
    # `Shell.Global.get()` then returns a NULL singleton from the second copy
    # and GJS dies with "Unsupported type (null)".  Keep exactly one copy of
    # each private DSO, under its real /usr path, and put those directories
    # on LD_LIBRARY_PATH (gnome-launch) so the DT_NEEDED resolution uses the
    # same path string GIRepository uses.
    for name in ("libshell-14.so", "libst-14.so",
                 "libgnome-shell-menu.so", "libgvc.so", "libshew-0.so",
                 "libmutter-clutter-14.so.0", "libmutter-cogl-14.so.0",
                 "libmutter-cogl-pango-14.so.0", "libmutter-mtk-14.so.0"):
        files.pop("/lib/" + name, None)

    # The nested X11 stage inherits meta_stage_x11_redraw_view(), which marks
    # every frame CLUTTER_FRAME_RESULT_PENDING_PRESENTED.  That result is
    # completed by presentation feedback a bare X11 host (our x11-wm, which
    # sends no compositor frame-drawn events) never delivers, so Clutter's
    # frame clock dispatches in a "code should not be reached" warning loop
    # and the shell never starts.  The nested finish_frame already swaps the
    # buffer synchronously, so report IDLE instead.  Byte site verified in
    # Ubuntu 24.04 mutter 46.2 libmutter-14.so.0; this is the X11 stage
    # function, not the native-KMS 0x1a6467/0x1a657c sites:
    #   mov $1,%esi (PENDING_PRESENTED) -> xor %esi,%esi (IDLE)
    MUTTER_PATCH_OFF = 0x108699
    MUTTER_OLD = b"\xbe\x01\x00\x00\x00"
    MUTTER_NEW = b"\x31\xf6\x90\x90\x90"
    mutter_guest = "/lib/libmutter-14.so.0"
    if mutter_guest not in files:
        raise Fail("staged closure has no libmutter-14.so.0 to patch")
    mutter_src = files[mutter_guest][0]
    mutter_data = bytearray(open(mutter_src, "rb").read())
    if mutter_data[MUTTER_PATCH_OFF:MUTTER_PATCH_OFF + 5] != MUTTER_OLD:
        raise Fail("libmutter frame-result patch site changed; update the "
                   f"offset for {mutter_src}")
    mutter_data[MUTTER_PATCH_OFF:MUTTER_PATCH_OFF + 5] = MUTTER_NEW
    patched_mutter = os.path.join(BUILD, "gnome-libmutter-14.so.0")
    if (not os.path.exists(patched_mutter)
            or open(patched_mutter, "rb").read() != mutter_data):
        with open(patched_mutter, "wb") as f:
            f.write(mutter_data)
        os.chmod(patched_mutter, 0o755)
    for guest in (mutter_guest, "/lib/libmutter-14.so.0.0.0"):
        if guest in files:
            files[guest] = (patched_mutter, 0o755)
    print("gnome-stage: patched libmutter nested X11 frame result -> IDLE")

    # GNOME Shell's Background._loadFile() first awaits Gio.File.query_info()
    # for standard::content-type and treats any error as "no picture", which
    # leaves the desktop on primary-color (#023c88).  On FerrumOS that query
    # currently fails with G_IO_ERROR_INVALID_ARGUMENT even though open/read
    # and GdkPixbuf decode of the same path succeed, so the packaged shell
    # falls back to loading the file as an image.  The resource is a text JS
    # entry in .gresource.shell_js_resources; recompile it and replace the
    # section.  This is a session/runtime workaround, not a kernel change and
    # not a claim that GIO's full query path works.
    shell_guest = "/usr/lib/gnome-shell/libshell-14.so"
    if shell_guest not in files:
        raise Fail("staged closure has no libshell-14.so to patch")
    shell_src = files[shell_guest][0]
    patched_shell = os.path.join(BUILD, "gnome-libshell-14.so")
    need_patch = (not os.path.exists(patched_shell)
                  or os.path.getmtime(patched_shell) < os.path.getmtime(shell_src))
    if not need_patch:
        try:
            cached = open(patched_shell, "rb").read()
        except OSError:
            cached = b""
        need_patch = (SHELL_BACKGROUND_OLD in cached
                      or SHELL_BACKGROUND_NEW not in cached)
    if need_patch:
        patch_shell_background_resource(shell_src, patched_shell)
    files[shell_guest] = (patched_shell, 0o755)
    print("gnome-stage: patched libshell background content-type fallback")

    # The kernel timerfd ABI now matches Linux on re-arm and disarm, so the
    # Clutter frame clock keeps its own timerfd.  No Mutter/Clutter binary
    # patch is applied; tests/desktop/timerfd_probe.c and the GNOME gate
    # assert the real kernel semantics before the session starts.
    prov["host"] = {
        "gnome_shell": run(["gnome-shell", "--version"]).stdout.strip(),
        "mutter": run(["mutter", "--version"]).stdout.strip(),
        "gjs": run(["gjs", "--version"]).stdout.strip(),
    }
    return files, prov


def files_manifest(files: dict[str, tuple[str, int]], size_mb: int) -> str:
    """Hash the exact staged file set so a reused image cannot go stale.

    Comparing only the newest source mtime is wrong when the stager starts
    staging an *older* host file: the existing image is newer and the cache
    would silently keep a runtime that lacks the new library.  The manifest
    covers guest path, host path, mode, size and mtime.
    """
    h = hashlib.sha256()
    h.update(f"label={FS_LABEL}\tsize_mb={size_mb}\n".encode())
    for guest in sorted(files):
        host, mode = files[guest]
        st = os.stat(host)
        h.update(f"{guest}\t{host}\t{mode:o}\t{st.st_size}\t"
                 f"{st.st_mtime_ns}\n".encode())
    return h.hexdigest()


def seed_pairs() -> list[tuple[str, str]]:
    """Host->guest files the FFS2 seed must contain, without the setuid pair
    that ``mkfs.ffs2 --put-mode`` installs."""
    user = os.path.join(BUILD, "user")
    auth = os.path.join(BUILD, "auth-etc")
    pam = os.path.join(BUILD, "pam")
    need = [
        os.path.join(auth, "etc/passwd"),
        os.path.join(auth, "etc/shadow"),
        os.path.join(user, "su.elf"),
        os.path.join(user, "passwd.elf"),
        os.path.join(DISKBIN, "dm"),
        os.path.join(DISKBIN, "dm-auth"),
        os.path.join(DISKBIN, "greeter"),
        os.path.join(DISKBIN, "ferrum-session"),
        os.path.join(pam, "libpam.so.0"),
    ]
    for p in need:
        require(p, "run make test-dm (builds the auth seed and DM pieces)")
    pairs: list[tuple[str, str]] = []
    for rel in ("etc/passwd", "etc/group", "etc/shadow", "etc/hostname",
                "etc/pam.d/login", "etc/pam.d/su", "etc/pam.d/passwd",
                "etc/pam.d/ferrum-dm", "etc/pam.d/pamtest",
                "etc/pam.d/pamdeny", "etc/pam.d/pampermit",
                "etc/pam.d/pamnologin", "etc/security/limits.conf",
                "etc/environment"):
        src = os.path.join(auth, rel)
        if os.path.exists(src):
            pairs.append((src, "/" + rel))
    for name in ("wayland-native", "dm", "dm-auth", "greeter",
                 "ferrum-session", "dbusd"):
        src = os.path.join(DISKBIN, name)
        if os.path.exists(src):
            pairs.append((src, "/bin/" + name))
    # Keep the whole DT_NEEDED closure of libpam.so.0; a subset fails in the
    # native loader before PAM is ever entered.
    for name in ("libpam.so.0", "libpam_unix.so", "libpam_permit.so",
                 "libpam_deny.so", "libpam_limits.so", "libpam_env.so",
                 "libpam_nologin.so", "libpam_systemd.so", "libpam_loginuid.so",
                 "libpam_securetty.so", "libpam_motd.so", "libpam_mail.so",
                 "libpam_umask.so", "libpam_faillock.so", "libpam_pwquality.so",
                 "libpam_keyinit.so", "libpam_gnome_keyring.so"):
        src = os.path.join(pam, name)
        if os.path.exists(src):
            pairs.append((src, "/lib/" + name))
    return pairs


def seed_manifest(pairs: list[tuple[str, str]]) -> str:
    """Fingerprint the seed binaries too.

    ``files_manifest`` only covers the staged closure.  The auth/DM/session
    binaries are installed by the seed path, so a changed ``dbusd`` (the
    2026-11-28 GLib EXTERNAL-auth fix, for example) must invalidate a cached
    FFS2 image instead of silently reusing the old broker."""
    h = hashlib.sha256()
    h.update(b"seed\n")
    user = os.path.join(BUILD, "user")
    for host, guest, mode in (
        (os.path.join(user, "su.elf"), "/bin/su", 0o4755),
        (os.path.join(user, "passwd.elf"), "/bin/passwd", 0o4755),
    ):
        if os.path.exists(host):
            st = os.stat(host)
            h.update(f"{guest}\t{host}\t{mode:o}\t{st.st_size}\t"
                     f"{st.st_mtime_ns}\n".encode())
    for host, guest in sorted(pairs, key=lambda p: p[1]):
        st = os.stat(host)
        h.update(f"{guest}\t{host}\t{st.st_size}\t{st.st_mtime_ns}\n".encode())
    return h.hexdigest()


def seed_base(fs_img: str, size_mb: int,
              pairs: list[tuple[str, str]]) -> None:
    """Build the FFS2 image with the auth/display-manager seed."""
    user = os.path.join(BUILD, "user")
    r = run([sys.executable, os.path.join(ROOT, "tools", "mkffs2.py"),
             "--out", fs_img, "--size-mb", str(size_mb), "--label", FS_LABEL,
             "--put-mode", os.path.join(user, "su.elf"), "/bin/su", "04755",
             "--put-mode", os.path.join(user, "passwd.elf"), "/bin/passwd", "04755",
             ])
    if r.returncode != 0:
        raise Fail("mkffs2 seed failed:\n" + r.stdout + r.stderr)


def build_ffs2(files: dict[str, tuple[str, int]], fs_img: str,
               size_mb: int, force: bool) -> None:
    for tool in (HOSTFS, FFS2_MKFS):
        require(tool, "run make hostfs")
    stamp = fs_img + ".manifest"
    seed = seed_pairs()
    manifest = files_manifest(files, size_mb) + seed_manifest(seed)
    if (not force and os.path.exists(fs_img) and os.path.exists(stamp)
            and open(stamp, encoding="utf-8").read().strip() == manifest):
        print(f"gnome-stage: reusing {fs_img} (manifest match)")
        return
    if os.path.exists(fs_img):
        os.unlink(fs_img)
    if os.path.exists(stamp):
        os.unlink(stamp)
    seed_base(fs_img, size_mb, seed)
    script = os.path.join(BUILD, "gnome-put-list.txt")
    with open(script, "w", encoding="utf-8") as f:
        for host, guest in seed:
            f.write(f"{host}\t{guest}\n")
        for guest in sorted(files):
            host, _mode = files[guest]
            f.write(f"{host}\t{guest}\n")
    r = run([HOSTFS, "--image", fs_img, "--put-list", script])
    if r.returncode != 0:
        raise Fail("hostfs --put-list failed:\n" + r.stdout[-4000:] + r.stderr[-4000:])
    with open(stamp, "w", encoding="utf-8") as f:
        f.write(manifest + "\n")
    print(f"gnome-stage: {len(files)} files -> {fs_img}")


def relocate_kernel(image: str, kernel_path: str) -> None:
    """Move the flat kernel past the FFS2 partition and fix the stage2 header.

    tools/mkdisk.py places the kernel at LBA 128 (64 KiB); the linked kernel
    is ~14 MiB and would overlap the 66 MiB partition start only if it grew
    past that, but the ESP slot at LBA 2048 is only 1 MiB.  Keeping the
    kernel in the tail makes the image valid with or without an ESP and
    leaves the whole 64 MiB slot in front of the data partition untouched.
    """
    import struct
    data = open(kernel_path, "rb").read()
    total = os.path.getsize(image) // SECTOR
    with open(image, "r+b") as f:
        f.seek(446)
        mbr = f.read(64)
        fs_end = 0
        for i in range(4):
            e = mbr[16 * i:16 * (i + 1)]
            if len(e) == 16 and e[4] == 0x99:
                plba, plen = struct.unpack_from("<II", e, 8)
                fs_end = max(fs_end, plba + plen)
        lba = max(((fs_end + 2047) // 2048) * 2048, 2048)
        slot = 64 * 1024 * 1024 // SECTOR
        if lba + slot > total:
            slot = total - lba
        need = (len(data) + SECTOR - 1) // SECTOR
        if need > slot:
            raise Fail(f"kernel {need} sectors does not fit {slot}-sector tail")
        f.seek(lba * SECTOR)
        f.write(data)
        f.seek(SECTOR + 0x1F00)
        f.write(struct.pack("<8I", 0x4E52454B, lba, need, 0x01000000, 0, 0, 0, 0))
        f.flush()
        os.fsync(f.fileno())
    print(f"gnome-stage: kernel at LBA {lba} ({need} sectors, load 0x1000000)")


def build_disk(fs_img: str, out: str, size_mb: int) -> None:
    for p, why in ((os.path.join(BUILD, "stage1.bin"), "run make"),
                   (os.path.join(BUILD, "stage2.bin"), "run make"),
                   (os.path.join(BUILD, "kernel.bin"), "run make")):
        require(p, why)
    if os.path.exists(out):
        os.unlink(out)
    r = run([sys.executable, os.path.join(ROOT, "tools", "mkdisk.py"),
             "--stage1", os.path.join(BUILD, "stage1.bin"),
             "--stage2", os.path.join(BUILD, "stage2.bin"),
             "--kernel", os.path.join(BUILD, "kernel.bin"),
             "--fs", fs_img, "--out", out, "--size-mb", str(size_mb)])
    if r.returncode != 0:
        raise Fail("mkdisk failed:\n" + r.stdout + r.stderr)
    relocate_kernel(out, os.path.join(BUILD, "kernel.bin"))
    print(f"gnome-stage: {out} ({os.path.getsize(out) // (1 << 20)} MiB)")


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--out", default=DEFAULT_OUT)
    ap.add_argument("--fs-img", default=os.path.join(BUILD, "gnome-ffs2.img"))
    ap.add_argument("--fs-mb", type=int, default=1024)
    ap.add_argument("--disk-mb", type=int, default=1280)
    ap.add_argument("--rebuild", action="store_true")
    ap.add_argument("--list", action="store_true")
    args = ap.parse_args()

    try:
        files, prov = stage_tree()
        total = sum(os.path.getsize(h) for h, _m in files.values())
        print(f"gnome-stage: closure {len(files)} files, "
              f"{total // (1 << 20)} MiB; {prov['host']}")
        checked, edges = verify_closure(files)
        print(f"gnome-stage: DT_NEEDED closure ok "
              f"({checked} ELF visits, {edges} edges)")
        if args.list:
            for g in sorted(files):
                print(f"  {g}\t{files[g][0]}")
            return 0
        if total > args.fs_mb * (1 << 20) * 0.92:
            raise Fail(f"staged runtime {total} bytes does not fit a "
                       f"{args.fs_mb} MiB FFS2 (92% limit)")
        build_ffs2(files, args.fs_img, args.fs_mb, args.rebuild)
        build_disk(args.fs_img, args.out, args.disk_mb)
        return 0
    except Skip as e:
        print(f"gnome-stage: SKIP: {e}", file=sys.stderr)
        return 2
    except Fail as e:
        print(f"gnome-stage: FAIL: {e}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
