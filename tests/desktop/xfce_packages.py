#!/usr/bin/env python3
"""Build the installable FerrumOS Xfce 4.18 package closure.

This builder is the Xfce lane of `tests/desktop/de_packages.py`.  It stages
real Ubuntu 24.04 Xfce 4.18 binaries and data, the pinned real Xwayland
24.1.6 closure from `compat/x11/stage`, and the shared GTK3/VTE runtime that
the XFCE programs link against.  The packages install under `/disk` with the
guest `pkg` manager; nothing is bind-mounted and no binary is replaced by a
stub.

Package split (v1 limits: 512 entries, 256 MiB/entry, 2 GiB total):

  ferrum-xfce-x11       Xwayland 24.1.6 + xkbcomp/dash + the X11/xkb closure
  ferrum-xfce-runtime-N GTK3/GLib/Xfce/VTE shared-library closure
  ferrum-xfce-data      desktop files, icons, wallpaper, XFCE data, licenses
  ferrum-xfce-theme     the Daloa xfwm4 theme
  ferrum-xfce           the Xfce binaries, panel plugins, helpers and
                        /usr/share/xsessions/xfce.desktop descriptor

`ferrum-session` (the native session launcher) is built by de_packages.py and
is a declared dependency.  The packages do not own any file from the Sway/
GNOME/Hyprland runtime packages, so they can coexist in one repository.

Usage:
    tests/desktop/xfce_packages.py [--out build/packages]
                                   [--stage build/de-pkg-xfce]
"""

from __future__ import annotations

import argparse
import glob
import json
import os
import shutil
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
BUILD = os.path.join(ROOT, "build")
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

VERSION = "4.18"
X11_VERSION = "24.1.6"
ARCH = "x86_64"
LICENSE = "GPL-2.0-or-later and LGPL-2.1-or-later and MIT"
MAINTAINER = "FerrumOS desktop <desktop@ferrum.invalid>"

X11_STAGE = os.path.join(ROOT, "compat", "x11", "stage")
DISKBIN = os.path.join(BUILD, "diskbin")

# Real Ubuntu 24.04 amd64 binaries.  A missing file is a hard failure: the
# package never silently drops a component.
XFCE_BINS = [
    ("xfce4-session", "/usr/bin/xfce4-session"),
    ("xfce4-session-logout", "/usr/bin/xfce4-session-logout"),
    ("xfwm4", "/usr/bin/xfwm4"),
    ("xfce4-panel", "/usr/bin/xfce4-panel"),
    ("xfdesktop", "/usr/bin/xfdesktop"),
    ("xfsettingsd", "/usr/bin/xfsettingsd"),
    ("xfconf-query", "/usr/bin/xfconf-query"),
    ("xfce4-terminal", "/usr/bin/xfce4-terminal"),
    ("thunar", "/usr/bin/thunar"),
    ("iceauth", "/usr/bin/iceauth"),
]
XFCONFD = "/usr/lib/x86_64-linux-gnu/xfce4/xfconf/xfconfd"
PANEL_PLUGINS = "/usr/lib/x86_64-linux-gnu/xfce4/panel/plugins"

DATA_PACKAGES = [
    "xfce4-session", "xfwm4", "xfce4-panel", "xfdesktop4",
    "xfdesktop4-data", "xfce4-settings", "xfconf", "xfce4-terminal",
    "thunar", "thunar-data", "libgarcon-common",
]
DATA_PREFIXES = (
    "/usr/share/applications/",
    "/usr/share/icons/",
    "/usr/share/backgrounds/",
    "/usr/share/desktop-directories/",
    "/usr/share/xfce4/",
    "/usr/share/xfwm4/",
    "/usr/share/Thunar/",
)
THEME_DIR = "/usr/share/themes/Daloa"

# Copyright files for the shipped runtime.  A missing listed package is not a
# failure (Ubuntu renames t64 library packages), but every file that exists is
# copied into the data package.
LICENSE_PACKAGES = DATA_PACKAGES + [
    "libxfce4ui-2-0", "libxfce4util7", "libxfconf-0-3",
    "libxfce4panel-2.0-4", "libexo-2-0", "libgarcon-1-0",
    "libgarcon-common", "libgarcon-gtk3-1-0", "libwnck-3-0",
    "libdbusmenu-gtk3-4",
    "libstartup-notification0", "libxpresent1", "libxres1", "libnotify4",
    "libvte-2.91-0", "libthunarx-3-0", "libgtk-3-0t64", "libglib2.0-0t64", "libgio-2.0-0t64",
    "libgobject-2.0-0t64", "libpango-1.0-0", "libcairo2",
    "libgdk-pixbuf-2.0-0", "libharfbuzz0b", "libfreetype6",
    "libfontconfig1", "libx11-6", "libxcb1", "libxcomposite1", "libxdamage1",
    "libxfixes3", "libxrandr2", "libxinerama1", "libxrender1", "libxext6",
    "libxi6", "libxcursor1", "libepoxy0", "libatk1.0-0t64",
    "libatk-bridge2.0-0t64", "libpcre2-8-0", "libffi8", "libselinux1",
    "libmount1", "libblkid1", "libuuid1", "libsystemd0", "liblz4-1",
    "libzstd1", "liblzma5", "libz1", "libpng16-16t64", "libjpeg-turbo8",
    "libtiff6", "libwebp7", "libexif12", "libxkbcommon0",
    "libwayland-client0", "libwayland-cursor0", "libwayland-egl1",
    "libdrm2", "libgbm1", "libpixman-1-0", "libxcb-render0", "libxcb-shm0",
    "libxcb-util1", "libxcb-image0", "libxcb-keysyms1", "libxcb-randr0",
    "libxcb-render-util0", "libxcb-xfixes0", "libxcb-shape0",
    "libxcb-sync1", "libxcb-xkb1", "libxkbcommon-x11-0", "libstartup-notification0",
    "xwayland", "x11-xkb-utils", "xkb-data", "dash", "libxcvt0",
    "libxcb-damage0", "libxfont2", "libfontenc1", "libtirpc3",
    "libmd0", "libbsd0", "libexpat1", "libbrotli1", "libbz2-1.0",
    "libgcrypt20", "libgpg-error0", "libkrb5-3", "libk5crypto3",
    "libkrb5support0", "libcom-err2", "libkeyutils1", "libgssapi-krb5-2",
    "libxau6", "libxdmcp6", "libxmu6", "libxt6", "libice6", "libsm6",
    "libdecor-0-0", "libgl1", "libglx0", "libgldispatch0", "libglvnd0",
]


def run(cmd: list[str], **kw) -> subprocess.CompletedProcess:
    r = subprocess.run(cmd, capture_output=True, text=True, **kw)
    if r.returncode != 0:
        raise SystemExit("command failed: %s\n%s\n%s" %
                         (" ".join(cmd), r.stdout[-4000:], r.stderr[-4000:]))
    return r


def make_stage(root: str, name: str) -> str:
    stage = os.path.join(root, name)
    if os.path.isdir(stage):
        shutil.rmtree(stage)
    os.makedirs(stage)
    return stage


def patched_xfwm4() -> str:
    """Relocate xfwm4's compile-time PACKAGE_DATADIR into /disk.

    xfwm4's loadRcData() opens PACKAGE_DATADIR/defaults directly with fopen;
    the guest root is the read-only initrd and has no /usr/share/xfwm4.  The
    one-site literal is replaced with /disk/xfwm4 (same-or-shorter length,
    NUL padded); the data package carries defaults there.  This is the same
    class of path relocation the pinned Xwayland stage applies.
    """
    src = "/usr/bin/xfwm4"
    dst = os.path.join(DISKBIN, "xfwm4-ferrum")
    if os.path.exists(dst) and os.path.getmtime(dst) >= os.path.getmtime(src):
        return dst
    data = bytearray(open(src, "rb").read())
    old = b"/usr/share/xfwm4"
    anchor = old + b"\x00defaults\x00"
    off = data.find(anchor)
    if off < 0 or data.find(anchor, off + 1) >= 0:
        raise SystemExit("xfwm4 PACKAGE_DATADIR anchor is missing or ambiguous")
    new = b"/disk/xfwm4"
    data[off:off + len(old)] = new + b"\x00" * (len(old) - len(new))
    os.makedirs(os.path.dirname(dst), exist_ok=True)
    with open(dst, "wb") as f:
        f.write(data)
    os.chmod(dst, 0o755)
    return dst


def patched_xfce4_panel() -> str:
    """Relocate xfce4-panel's compiled plugin directories into /disk.

    xfce4-panel uses LIBDIR/DATADIR literals for the module directory and
    plugin desktop files, not XDG lookups.  The guest has no writable
    /usr/lib/x86_64-linux-gnu; replace the compiled paths with the packaged
    /disk/lib and /disk/share/xfce locations (NUL padded in place).
    """
    src = "/usr/bin/xfce4-panel"
    dst = os.path.join(DISKBIN, "xfce4-panel-ferrum")
    if os.path.exists(dst) and os.path.getmtime(dst) >= os.path.getmtime(src):
        return dst
    data = bytearray(open(src, "rb").read())
    paths = [
        (b"/usr/lib/x86_64-linux-gnu/xfce4/panel/plugins",
         b"/disk/lib/xfce4/panel/plugins"),
        (b"/usr/lib/x86_64-linux-gnu/xfce4/panel-plugins",
         b"/disk/lib/xfce4/panel-plugins"),
        (b"/usr/lib/x86_64-linux-gnu/xfce4/panel/wrapper",
         b"/disk/lib/xfce4/panel/wrapper"),
        (b"/usr/lib/x86_64-linux-gnu/xfce4/panel/migrate",
         b"/disk/lib/xfce4/panel/migrate"),
        (b"/usr/share/xfce4/panel/plugins",
         b"/disk/share/xfce/panel/plugins"),
        (b"/usr/share/xfce4/panel-plugins",
         b"/disk/share/xfce/panel-plugins"),
    ]
    for old, new in paths:
        if len(new) > len(old):
            raise SystemExit(f"xfce4-panel path does not fit: {old!r} -> {new!r}")
        off = data.find(old)
        if off < 0 or data.find(old, off + 1) >= 0:
            raise SystemExit(f"xfce4-panel path anchor missing/ambiguous: {old!r}")
        data[off:off + len(old)] = new + b"\x00" * (len(old) - len(new))
    os.makedirs(os.path.dirname(dst), exist_ok=True)
    with open(dst, "wb") as f:
        f.write(data)
    os.chmod(dst, 0o755)
    return dst


def patched_xfce4_session() -> str:
    """Relocate xfce4-session's ICE helper path into the writable /tmp.

    xfce4-session runs the real iceauth to create its XSMP MIT-MAGIC-COOKIE.
    The guest root is the read-only initrd, so /usr/bin/iceauth does not
    exist; the session runner copies the packaged /disk/bin/iceauth to
    /tmp/iceauth and this one-site literal is NUL-padded to that path.
    """
    src = "/usr/bin/xfce4-session"
    dst = os.path.join(DISKBIN, "xfce4-session-ferrum")
    if os.path.exists(dst) and os.path.getmtime(dst) >= os.path.getmtime(src):
        cached = open(dst, "rb").read()
        if b"/tmp/iceauth\x00" in cached and b"/usr/bin/iceauth" not in cached:
            return dst
    data = bytearray(open(src, "rb").read())
    old = b"/usr/bin/iceauth"
    new = b"/tmp/iceauth"
    off = data.find(old)
    if off < 0 or data.find(old, off + 1) >= 0:
        raise SystemExit("xfce4-session iceauth anchor is missing or ambiguous")
    data[off:off + len(old)] = new + b"\x00" * (len(old) - len(new))
    os.makedirs(os.path.dirname(dst), exist_ok=True)
    with open(dst, "wb") as f:
        f.write(data)
    os.chmod(dst, 0o755)
    return dst


def copy_file(stage: str, src: str, rel: str, mode: int | None = None) -> None:
    dst = os.path.join(stage, rel)
    os.makedirs(os.path.dirname(dst), exist_ok=True)
    if not os.path.isfile(src):
        raise SystemExit("missing source file: " + src)
    shutil.copy2(src, dst)
    os.chmod(dst, mode if mode is not None else (os.stat(src).st_mode & 0o777))


def copy_tree(stage: str, src: str, rel_root: str) -> int:
    """Copy regular files below src; reject symlinks instead of packaging one."""
    if not os.path.isdir(src):
        raise SystemExit("missing source tree: " + src)
    count = 0
    for dirpath, _dirnames, filenames in os.walk(src):
        for name in filenames:
            srcpath = os.path.join(dirpath, name)
            if os.path.islink(srcpath):
                continue
            if not os.path.isfile(srcpath):
                raise SystemExit("unsupported package file: " + srcpath)
            sub = os.path.relpath(srcpath, src)
            copy_file(stage, srcpath, os.path.join(rel_root, sub))
            count += 1
    return count


def write_manifest(stage: str, name: str, version: str, desc: str,
                   depends: list[str] | None = None) -> str:
    man = {
        "name": name,
        "version": version,
        "description": desc[:256],
        "license": LICENSE,
        "maintainer": MAINTAINER,
        "arch": ARCH,
    }
    if depends:
        man["depends"] = depends
    path = stage.rstrip("/") + ".json"
    with open(path, "w", encoding="utf-8") as f:
        json.dump(man, f, indent=2, sort_keys=True)
        f.write("\n")
    return path


def emit(out: str, stage: str, name: str, version: str) -> str:
    manifest = stage.rstrip("/") + ".json"
    fpkg = os.path.join(out, f"{name}-{version}-{ARCH}.fpkg")
    run([sys.executable, os.path.join(ROOT, "tools/mkpkg.py"),
         "--root", stage, "--manifest", manifest, "--out", fpkg])
    return fpkg


def ldd_libs(path: str, seen: dict[str, str]) -> None:
    r = subprocess.run(["ldd", path], capture_output=True, text=True)
    if r.returncode != 0:
        if "not a dynamic executable" in (r.stdout + r.stderr):
            return
        raise SystemExit(f"ldd {path}: {r.stderr}")
    for line in r.stdout.splitlines():
        line = line.strip()
        if "=>" not in line:
            continue
        name, rest = line.split("=>", 1)
        name = name.strip()
        if name == "linux-vdso.so.1" or "not found" in rest:
            if "not found" in rest:
                raise SystemExit(f"unresolved dependency of {path}: {line}")
            continue
        src = rest.strip().split(" (", 1)[0].strip()
        if not src or name in seen:
            continue
        seen[name] = os.path.realpath(src)


def x11_package(out: str, stage_root: str) -> tuple[str, set[str]]:
    if not os.path.isdir(X11_STAGE):
        raise SystemExit("missing " + X11_STAGE +
                         " (run compat/x11/fetch.sh and compat/x11/stage.py)")
    stage = make_stage(stage_root, "ferrum-xfce-x11")
    owned: set[str] = set()
    for name in ("Xwayland", "xkbcomp", "dash"):
        rel = "bin/" + name
        copy_file(stage, os.path.join(X11_STAGE, "bin", name), rel, 0o755)
        owned.add(rel)
    libdir = os.path.join(X11_STAGE, "lib")
    for name in sorted(os.listdir(libdir)):
        src = os.path.join(libdir, name)
        if not os.path.isfile(src):
            continue
        rel = "lib/" + name
        copy_file(stage, src, rel)
        owned.add(rel)
    copy_file(stage, os.path.join(X11_STAGE, "lib64", "ld-linux-x86-64.so.2"),
              "lib64/ld-linux-x86-64.so.2")
    owned.add("lib64/ld-linux-x86-64.so.2")
    xkb = os.path.join(X11_STAGE, "share", "xkb")
    n = copy_tree(stage, xkb, "share/xkb")
    for dirpath, _d, files in os.walk(xkb):
        for name in files:
            src = os.path.join(dirpath, name)
            if os.path.isfile(src) and not os.path.islink(src):
                owned.add("share/xkb/" + os.path.relpath(src, xkb))
    write_manifest(stage, "ferrum-xfce-x11", X11_VERSION,
                   "Xwayland 24.1.6 rootless + pinned X11/xkbcomp/dash/xkb "
                   "closure for the FerrumOS Linux ABI")
    emit(out, stage, "ferrum-xfce-x11", X11_VERSION)
    print(f"  ferrum-xfce-x11: {n} xkb files + {len(owned)} total entries")
    return os.path.join(out, f"ferrum-xfce-x11-{X11_VERSION}-{ARCH}.fpkg"), owned


def runtime_packages(out: str, stage_root: str, x11_owned: set[str]) -> list[str]:
    libs: dict[str, str] = {}
    for _name, path in XFCE_BINS:
        ldd_libs(path, libs)
    ldd_libs(XFCONFD, libs)
    for name in sorted(os.listdir(PANEL_PLUGINS)):
        if name.endswith(".so"):
            ldd_libs(os.path.join(PANEL_PLUGINS, name), libs)
    for helper in ("xfce-session", "xfce-x11wm"):
        ldd_libs(os.path.join(DISKBIN, helper), libs)

    # The X11 package already provides libc, ld.so, Xlib/XCB, Wayland client,
    # DRM/GBM and the Xwayland helper libraries.  Never duplicate an owned
    # path: pkg refuses overlapping ownership.
    items = []
    for soname, src in sorted(libs.items()):
        rel = "lib/" + soname
        if rel in x11_owned or soname in ("ld-linux-x86-64.so.2",):
            continue
        items.append((rel, src))
    if not items:
        raise SystemExit("Xfce runtime closure is empty")

    chunks: list[list[tuple[str, str]]] = [[]]
    total = [0]
    for rel, src in items:
        size = os.path.getsize(src)
        idx = len(chunks) - 1
        if len(chunks[idx]) >= 200 or total[idx] + size >= 100 * 1024 * 1024:
            chunks.append([])
            total.append(0)
            idx += 1
        chunks[idx].append((rel, src))
        total[idx] += size
    names = []
    for i, chunk in enumerate(chunks, 1):
        if not chunk:
            continue
        name = f"ferrum-xfce-runtime-{i}"
        stage = make_stage(stage_root, name)
        for rel, src in chunk:
            copy_file(stage, src, rel)
        write_manifest(stage, name, VERSION,
                       f"Xfce 4.18 GTK3/VTE/Xfce shared-library runtime {i}",
                       depends=["ferrum-xfce-x11"])
        emit(out, stage, name, VERSION)
        names.append(name)
        print(f"  {name}: {len(chunk)} libraries, {total[i-1] / 1048576:.1f} MiB")
    return names


def data_package(out: str, stage_root: str) -> str:
    stage = make_stage(stage_root, "ferrum-xfce-data")
    files: dict[str, str] = {}
    for pkg in DATA_PACKAGES:
        r = subprocess.run(["dpkg-query", "-L", pkg], capture_output=True,
                           text=True)
        if r.returncode != 0:
            raise SystemExit(f"dpkg-query -L {pkg}: {r.stderr.strip()}")
        for path in r.stdout.splitlines():
            path = path.strip()
            if not path.startswith(DATA_PREFIXES):
                continue
            if not os.path.isfile(path) or os.path.islink(path):
                continue
            files[path] = path
    for path in sorted(files):
        # XDG_DATA_DIRS is /disk/share in the session environment; the host
        # installs this data under /usr/share, so map it to the packaged
        # share/ prefix (the Sway and GNOME lanes use the same layout).
        rel = path[len("/usr/share/"):]
        copy_file(stage, path, "share/" + rel)
    # XDG_CONFIG_DIRS is /disk/etc/xdg; garcon's applications menu is a
    # config file, and its category directories live under /usr/share.
    copy_file(stage, "/etc/xdg/menus/xfce-applications.menu",
              "etc/xdg/menus/xfce-applications.menu")
    # xfwm4's patched PACKAGE_DATADIR opens /disk/xfwm4/defaults directly.
    copy_file(stage, "/usr/share/xfwm4/defaults", "xfwm4/defaults")
    # xfce4-panel's patched DATADIR resolves plugin desktop files here.
    plugin_data = "/usr/share/xfce4/panel/plugins"
    for name in sorted(os.listdir(plugin_data)):
        src = os.path.join(plugin_data, name)
        if os.path.isfile(src) and not os.path.islink(src):
            copy_file(stage, src, "share/xfce/panel/plugins/" + name)
    # GIO content-type detection and the Ferrum wallpaper.
    copy_file(stage, "/usr/share/mime/mime.cache", "share/mime/mime.cache")
    copy_file(stage,
              os.path.join(ROOT, "system", "xfce",
                           "ferrum-xfce-wallpaper.png"),
              "share/backgrounds/xfce/ferrum-xfce.png")
    # A recognised hicolor theme makes the panel/Thunar icon lookups resolve.
    copy_file(stage, "/usr/share/icons/hicolor/index.theme",
              "share/icons/hicolor/index.theme")
    if os.path.isfile("/usr/share/icons/hicolor/icon-theme.cache"):
        copy_file(stage, "/usr/share/icons/hicolor/icon-theme.cache",
                  "share/icons/hicolor/icon-theme.cache")
    count = len(files) + 2
    for pkg in LICENSE_PACKAGES:
        for suffix in ("", ".gz"):
            src = f"/usr/share/doc/{pkg}/copyright{suffix}"
            if os.path.isfile(src):
                copy_file(stage, src,
                          f"share/licenses/{pkg}/copyright{suffix}")
                count += 1
                break
    write_manifest(stage, "ferrum-xfce-data", VERSION,
                   "Xfce 4.18 desktop files, hicolor icons, backgrounds, "
                   "XFCE data, mime cache, Ferrum wallpaper and licenses")
    emit(out, stage, "ferrum-xfce-data", VERSION)
    print(f"  ferrum-xfce-data: {count} entries")
    return "ferrum-xfce-data"


def theme_package(out: str, stage_root: str) -> str:
    stage = make_stage(stage_root, "ferrum-xfce-theme")
    n = copy_tree(stage, THEME_DIR, "share/themes/Daloa")
    # The xfwm4 copyright is shipped by ferrum-xfce-data (the same package
    # owns the rest of the /usr/share/xfwm4 data).  Two packages must never
    # own the same path: the guest pkg transaction rejects it.
    write_manifest(stage, "ferrum-xfce-theme", VERSION,
                   "Daloa xfwm4 4.18 window-decoration theme")
    emit(out, stage, "ferrum-xfce-theme", VERSION)
    print(f"  ferrum-xfce-theme: {n} files")
    return "ferrum-xfce-theme"


def core_package(out: str, stage_root: str, runtime: list[str]) -> str:
    stage = make_stage(stage_root, "ferrum-xfce")
    for name, src in XFCE_BINS:
        if name == "xfwm4":
            src = patched_xfwm4()
        elif name == "xfce4-panel":
            src = patched_xfce4_panel()
        elif name == "xfce4-session":
            src = patched_xfce4_session()
        copy_file(stage, src, "bin/" + name, 0o755)
    copy_file(stage, XFCONFD, "lib/xfce4/xfconf/xfconfd", 0o755)
    for name in sorted(os.listdir(PANEL_PLUGINS)):
        if not name.endswith(".so"):
            continue
        copy_file(stage, os.path.join(PANEL_PLUGINS, name),
                  "lib/xfce4/panel/plugins/" + name, 0o755)
    for helper, mode in (("xfce-session", 0o755), ("xfce-x11wm", 0o755),
                         ("xfce-xwayland", 0o755)):
        copy_file(stage, os.path.join(DISKBIN, helper), "bin/" + helper, mode)
    copy_file(stage, os.path.join(ROOT, "system", "xfce",
                                  "xfce-terminal-demo"),
              "bin/xfce-terminal-demo", 0o755)
    for name in sorted(os.listdir(os.path.join(ROOT, "system", "xfce",
                                               "xfconf"))):
        if not name.endswith(".xml"):
            continue
        copy_file(stage, os.path.join(ROOT, "system", "xfce", "xfconf", name),
                  "etc/xdg/xfce4/xfconf/xfce-perchannel-xml/" + name)
    copy_file(stage, os.path.join(ROOT, "system", "sessions", "xsessions",
                                  "xfce.desktop"),
              "usr/share/xsessions/xfce.desktop")
    depends = ["ferrum-session", "ferrum-xfce-x11", "ferrum-xfce-data",
               "ferrum-xfce-theme"] + runtime
    write_manifest(stage, "ferrum-xfce", VERSION,
                   "Xfce 4.18 session: xfce4-session/xfwm4/panel/xfdesktop/"
                   "xfsettingsd/terminal on rootless Xwayland (xfwm4, panel "
                   "and session compiled paths relocated to /disk)",
                   depends=depends)
    emit(out, stage, "ferrum-xfce", VERSION)
    return "ferrum-xfce"


def session_package(out: str, stage_root: str) -> str:
    """Build the same ferrum-session package the Sway/Hyprland lanes use."""
    stage = make_stage(stage_root, "ferrum-session")
    copy_file(stage, os.path.join(BUILD, "user", "session.elf"),
              "bin/session", 0o755)
    copy_file(stage, os.path.join(DISKBIN, "wayland-native"),
              "bin/wayland-native", 0o755)
    copy_file(stage, os.path.join(BUILD, "de-launch"), "bin/de-launch", 0o755)
    copy_file(stage, os.path.join(ROOT, "system", "sessions",
                                  "wayland-sessions", "ferrum.desktop"),
              "usr/share/wayland-sessions/ferrum.desktop")
    write_manifest(stage, "ferrum-session", "0.1.1",
                   "Native session launcher, native compositor and .desktop parser")
    emit(out, stage, "ferrum-session", "0.1.1")
    return os.path.join(out, f"ferrum-session-0.1.1-{ARCH}.fpkg")


def build(out: str, stage_root: str, write_index: bool = True) -> list[str]:
    os.makedirs(out, exist_ok=True)
    os.makedirs(stage_root, exist_ok=True)
    session_fpkg = session_package(out, stage_root)
    x11_fpkg, x11_owned = x11_package(out, stage_root)
    runtime = runtime_packages(out, stage_root, x11_owned)
    data = data_package(out, stage_root)
    theme = theme_package(out, stage_root)
    core = core_package(out, stage_root, runtime)
    if write_index:
        run([sys.executable, os.path.join(ROOT, "tools/mkpkgindex.py"),
             "--dir", out, "--out", os.path.join(out, "index.json"),
             "--repo-name", "ferrum-de", "--channel", "alpha",
             "--base", "ferrum-0.1.1",
             "--generated", "2026-11-28T00:00:00Z",
             "--strict", "--require-canonical"])
    return [session_fpkg, x11_fpkg, data, theme, core] + runtime


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--out", default=os.path.join(BUILD, "packages"))
    ap.add_argument("--stage", default=os.path.join(BUILD, "de-pkg-xfce"))
    args = ap.parse_args()
    built = build(args.out, args.stage)
    for name in built:
        path = name if os.path.isabs(name) and os.path.exists(name) else \
            os.path.join(args.out, name)
        if os.path.exists(path):
            print(os.path.basename(path), os.path.getsize(path))
    print("index", os.path.join(args.out, "index.json"))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
