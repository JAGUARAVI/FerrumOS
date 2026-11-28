#!/usr/bin/env python3
"""Stage the real GNOME 46 session closure for the FerrumOS Linux ABI.

The guest layout uses /disk as the writable root prefix:

    bin/        Xvfb, dbus-daemon, gnome-shell, gjs, de-xmirror, ...
    lib/        the ELF closure, Mesa softpipe GL/GLX/EGL/GBM, typelibs
    lib64/      ld-linux-x86-64.so.2
    libexec/    gnome-session-binary, gsd-*, mutter-x11-frames
    share/      gnome-shell data, schemas, icons, XKB, session/autostart files

This is a staging helper for the QMP gate; `de_packages.py` turns the same
closure into size-bounded `.fpkg` packages.  Run with --image to apply the
tree to an FFS2 image through hostfs in one transaction.
"""

from __future__ import annotations

import argparse
import glob
import os
import re
import shutil
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
BUILD = os.path.join(ROOT, "build")
TREE = os.path.join(BUILD, "gnome-tree")
PUT_LIST = os.path.join(BUILD, "gnome-put-list.txt")
HOSTFS = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
MESA = os.path.join(BUILD, "mesa-gnome")

FILES: dict[str, str] = {}
PATCH: dict[str, bytes] = {}


def add(src: str, rel: str) -> None:
    if not os.path.exists(src):
        raise SystemExit(f"missing host file {src}")
    FILES[rel] = os.path.realpath(src)


def add_ldd(path: str, libdir: str = "lib") -> None:
    r = subprocess.run(["ldd", path], capture_output=True, text=True)
    if r.returncode != 0:
        return
    for line in r.stdout.splitlines():
        line = line.strip()
        if "=>" in line:
            name = line.split("=>", 1)[0].strip()
            src = line.split("=>", 1)[1].strip().split(" (", 1)[0].strip()
        elif line.startswith("/"):
            src = line.split(" (", 1)[0].strip()
            name = os.path.basename(os.path.realpath(src))
        else:
            continue
        if not src or not os.path.exists(src):
            continue
        if name.startswith("libLLVM"):
            # The staged Mesa uses the symbol-complete softpipe LLVM stub;
            # never replace it with the host's 143 MiB LLVM.
            continue
        if "ld-linux" in name:
            add(src, "lib64/" + name)
        else:
            add(src, libdir + "/" + name)


def add_binary(src: str, rel: str) -> None:
    add(src, rel)
    add_ldd(os.path.realpath(src))


def add_tree(src: str, rel: str, pattern: str = "*") -> None:
    for path in sorted(glob.glob(os.path.join(src, pattern))):
        if os.path.isdir(path):
            continue
        add(path, rel + "/" + os.path.basename(path))


def patch_file(rel: str, data: bytes) -> None:
    PATCH[rel] = data


def desktop_patch(text: str) -> bytes:
    text = text.replace("/usr/libexec/", "/disk/libexec/")
    text = text.replace("Exec=/usr/bin/gjs", "Exec=/disk/bin/gjs")
    text = text.replace("Exec=/usr/bin/gnome-shell", "Exec=/disk/bin/gnome-shell")
    text = text.replace("Exec=gnome-shell", "Exec=/disk/bin/gnome-shell")
    text = text.replace("/usr/share/gnome-shell", "/disk/share/gnome-shell")
    text = text.replace("TryExec=gnome-shell", "TryExec=/disk/bin/gnome-shell")
    return text.encode()


def collect() -> None:
    FILES.clear()
    PATCH.clear()

    # X server, session bus and the real GNOME programs.
    add_binary("/usr/bin/Xvfb", "bin/Xvfb")
    add_binary("/usr/bin/xkbcomp", "bin/xkbcomp")
    add_binary("/usr/bin/dbus-daemon", "bin/dbus-daemon")
    add_binary("/usr/bin/dash", "bin/dash")
    for name in ("mkdir", "chmod", "rm", "sleep", "cat", "true", "env", "ln", "tee"):
        p = "/usr/bin/" + name
        if os.path.exists(p):
            add_binary(p, "bin/" + name)
    add_binary("/usr/bin/gnome-shell", "bin/gnome-shell")
    add_binary("/usr/bin/gjs", "bin/gjs")
    add_binary("/usr/bin/dconf", "bin/dconf")
    add_binary("/usr/libexec/gnome-session-binary", "libexec/gnome-session-binary")
    for name in ("mutter-x11-frames", "at-spi2-registryd", "gnome-shell-calendar-server"):
        p = "/usr/libexec/" + name
        if os.path.exists(p):
            add_binary(p, "libexec/" + name)
    for p in sorted(glob.glob("/usr/libexec/gsd-*")):
        if os.path.isfile(p):
            add_binary(p, "libexec/" + os.path.basename(p))

    # gnome-shell's private libraries are not in ldd output of the wrapper.
    for p in sorted(glob.glob("/usr/lib/gnome-shell/*")):
        if os.path.isfile(p):
            add(p, "lib/gnome-shell/" + os.path.basename(p))
    for p in sorted(glob.glob("/usr/lib/x86_64-linux-gnu/mutter-14/*")):
        if os.path.isfile(p):
            add(p, "lib/mutter-14/" + os.path.basename(p))
    for p in sorted(glob.glob("/usr/lib/gnome-shell/*")):
        if os.path.isfile(p):
            add_ldd(p, "lib")

    # Minimal Mesa 25.2.8 softpipe build (no LLVM, GLX + EGL + GLES + GBM).
    mesa_files = {
        "lib/libEGL.so.1": "lib/libEGL.so.1",
        "lib/libEGL_mesa.so.0": "lib/libEGL_mesa.so.0",
        "lib/libGLESv2.so.2": "lib/libGLESv2.so.2",
        "lib/libGL.so.1": "lib/libGL.so.1",
        "lib/libGLX.so.0": "lib/libGLX.so.0",
        "lib/libGLX_mesa.so.0": "lib/libGLX_mesa.so.0",
        "lib/libGLdispatch.so.0": "lib/libGLdispatch.so.0",
        "lib/libgbm.so.1": "lib/libgbm.so.1",
        "lib/libgallium-25.2.8.so": "lib/libgallium-25.2.8.so",
        "dri/swrast_dri.so": "lib/dri/swrast_dri.so",
        "dri/kms_swrast_dri.so": "lib/dri/kms_swrast_dri.so",
        "gbm/dri_gbm.so": "lib/gbm/dri_gbm.so",
        "share/glvnd/egl_vendor.d/50_mesa.json": "share/glvnd/egl_vendor.d/50_mesa.json",
    }
    for src, rel in mesa_files.items():
        add(os.path.join(MESA, src), rel)

    # GNOME data.
    add_tree("/usr/share/gnome-shell", "share/gnome-shell")
    add("/usr/share/gnome-session/sessions/gnome.session",
        "share/gnome-session/sessions/gnome.session")
    add("/usr/share/dbus-1/session.conf", "share/dbus-1/session.conf")
    add_tree("/usr/share/gnome-settings-daemon", "share/gnome-settings-daemon")
    add("/usr/share/glib-2.0/schemas/gschemas.compiled",
        "share/glib-2.0/schemas/gschemas.compiled")
    add_tree("/usr/lib/x86_64-linux-gnu/girepository-1.0", "lib/girepository-1.0")

    # Adwaita cursors and symbolic icons: the shell's default icon theme.
    add_tree("/usr/share/icons/Adwaita", "share/icons/Adwaita", "*")
    for sub in ("cursors", "scalable/status", "symbolic/status", "scalable/actions",
                "symbolic/actions"):
        d = os.path.join("/usr/share/icons/Adwaita", sub)
        if os.path.isdir(d):
            for p in glob.glob(os.path.join(d, "*")):
                if os.path.isfile(p):
                    add(p, "share/icons/Adwaita/" + sub + "/" + os.path.basename(p))

    # XKB and the core X fonts Xvfb uses for its cursor/fallback.
    xkb = "/usr/share/X11/xkb"
    xkb_files = [
        "rules/evdev", "keycodes/evdev", "keycodes/aliases", "keycodes/xfree86",
        "types/basic", "types/caps", "types/complete", "types/extra",
        "types/iso9995", "types/level5", "types/mousekeys", "types/numpad",
        "types/pc", "compat/basic", "compat/complete", "compat/iso9995",
        "compat/level5", "compat/misc", "compat/pc", "compat/ledcaps",
        "compat/lednum", "compat/ledscroll", "compat/olpc", "compat/accessx",
        "compat/xtest", "compat/mousekeys", "compat/xfree86", "compat/caps",
        "symbols/altwin", "symbols/capslock", "symbols/compose", "symbols/ctrl",
        "symbols/eurosign", "symbols/group", "symbols/inet", "symbols/keypad",
        "symbols/kpdl", "symbols/latin", "symbols/level3", "symbols/nbsp",
        "symbols/pc", "symbols/shift", "symbols/srvr_ctrl", "symbols/us",
    ]
    for rel in xkb_files:
        add(os.path.join(xkb, rel), "share/X11/xkb/" + rel)
    for path in glob.glob(xkb + "/**", recursive=True):
        if os.path.isfile(path):
            rel = os.path.relpath(path, xkb)
            add(path, "share/X11/xkb/" + rel)
    for rel in ("rules/evdev.xml", "rules/evdev.lst"):
        if os.path.exists(os.path.join(xkb, rel)):
            add(os.path.join(xkb, rel), "share/X11/xkb/" + rel)
    if os.path.exists("/usr/share/X11/XKeysymDB"):
        add("/usr/share/X11/XKeysymDB", "share/X11/XKeysymDB")
    add_tree("/usr/share/fonts/X11/misc", "share/fonts/X11/misc",
             "6x13-ISO8859-1.pcf.gz")
    add_tree("/usr/share/fonts/X11/misc", "share/fonts/X11/misc", "cursor.pcf.gz")
    add_tree("/usr/share/fonts/X11/misc", "share/fonts/X11/misc", "fonts.alias")
    add_tree("/usr/share/fonts/X11/misc", "share/fonts/X11/misc", "fonts.dir")

    # D-Bus session services used by the shell's helper processes.
    for p in sorted(glob.glob("/usr/share/dbus-1/services/org.gnome.Shell*.service")):
        add(p, "share/dbus-1/services/" + os.path.basename(p))

    # The session descriptor and launcher are worktree files.
    add(os.path.join(ROOT, "system/sessions/ferrum-gnome-session"),
        "bin/ferrum-gnome-session")
    add(os.path.join(ROOT, "system/sessions/wayland-sessions/gnome.desktop"),
        "usr/share/wayland-sessions/gnome.desktop")
    add(os.path.join(ROOT, "system/fonts/fonts.conf"), "etc/fonts/fonts.conf")
    add(os.path.join(BUILD, "de-xmirror"), "bin/de-xmirror")
    add(os.path.join(BUILD, "de-sh.so"), "lib/libferrum-sh.so")
    add(os.path.join(BUILD, "de-sleep"), "bin/de-sleep")
    add(os.path.join(BUILD, "de-prep"), "bin/de-prep")
    add(os.path.join(BUILD, "user/session.elf"), "bin/session")
    add(os.path.join(BUILD, "de-launch"), "bin/de-launch")
    add(os.path.join(BUILD, "diskbin/wayland-native"), "bin/wayland-native")

    # Patch desktop/service files for the /disk prefix.
    for rel, src in list(FILES.items()):
        if rel.endswith(".desktop") or rel.endswith(".service") or rel == "bin/ferrum-gnome-session":
            with open(src, "rb") as f:
                patch_file(rel, desktop_patch(f.read().decode(errors="replace")))


def materialize() -> None:
    if os.path.isdir(TREE):
        shutil.rmtree(TREE)
    os.makedirs(TREE, exist_ok=True)
    for rel, src in FILES.items():
        dst = os.path.join(TREE, rel)
        os.makedirs(os.path.dirname(dst), exist_ok=True)
        if rel in PATCH:
            with open(dst, "wb") as f:
                f.write(PATCH[rel])
        else:
            shutil.copy2(src, dst)
        if rel.startswith("bin/") or rel.startswith("libexec/"):
            os.chmod(dst, 0o755)
    with open(PUT_LIST, "w", encoding="utf-8") as f:
        for rel in sorted(FILES):
            f.write(os.path.join(TREE, rel) + "\t/" + rel + "\n")
    total = sum(os.path.getsize(os.path.join(TREE, r)) for r in FILES)
    print(f"gnome-stage: {len(FILES)} files, {total / 1e6:.1f} MB -> {TREE}")
    print(f"gnome-stage: put list {PUT_LIST}")


def apply(image: str) -> None:
    r = subprocess.run([HOSTFS, "--image", image, "--put-list", PUT_LIST],
                       capture_output=True, text=True)
    if r.returncode != 0:
        raise SystemExit(f"hostfs: {r.stdout}{r.stderr}")
    print(f"gnome-stage: applied to {image}")


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--image", help="FFS2 image to populate with hostfs")
    args = ap.parse_args()
    collect()
    materialize()
    if args.image:
        apply(args.image)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
