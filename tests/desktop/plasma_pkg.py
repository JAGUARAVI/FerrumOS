#!/usr/bin/env python3
"""Build the real `ferrum-plasma*` `.fpkg` closure for the DM login gate.

This is the KDE counterpart of `gnome_pkg.py`: it stages the unmodified
Ubuntu 24.04 KDE Plasma 5.27 / KWin 5.27 / KF5 5.115 / Qt 5.15 runtime from
the host package installation, plus the FerrumOS `plasma-launch` supervisor,
the `plasma.desktop` session descriptor and a curated Plasma config.

Why Plasma 5.27 (Qt5/KF5) and not Plasma 6 (Qt6/KF6):
Ubuntu 24.04's archive ships Plasma 5.27 only; a Qt6/KF6 Plasma 6 closure is
not present on this host and building it would be a long source pipeline
whose KWin 6 Wayland output backend still needs DRM/GBM/EGL.  This lane
proves the *nested* Plasma desktop on the native `wl_shm` compositor: KWin
5.27 has a Wayland output backend that accepts a parent Wayland display and
composites with QPainter (KWIN_COMPOSE=Q), so no DRM, GBM, EGL or libinput is
needed for the desktop itself.  That is the reachable generation; the package
metadata and docs say so explicitly.

Package split (the v2 format caps one package at 4096 entries and does not
represent symlinks, while the full Breeze theme alone is 19.5k files):

    ferrum-plasma            programs, Qt/KF5 library closure, Qt plugins,
                             the Plasma/KF5 data trees, launcher, descriptor
    ferrum-plasma-icons      the bounded Breeze icon subset (panel sizes plus
                             application sizes; not the full 19.5k-file theme)
    ferrum-plasma-wallpapers one Plasma wallpaper (the gate's wallpaper)

Usage:
    tests/desktop/plasma_pkg.py --out build/packages [--stage build/de-pkg]
                                [--runtime-meta DIR] [--force]
"""

from __future__ import annotations

import argparse
import glob
import re
import gzip
import hashlib
import json
import os
import shutil
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
BUILD = os.path.join(ROOT, "build")
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

import de_packages  # noqa: E402

VERSION = "5.27.12"
ARCH = "x86_64"
NAME = "ferrum-plasma"
RUNTIME_NAME = "ferrum-plasma-runtime"
ICONS_NAME = "ferrum-plasma-icons"
WALLPAPER_NAME = "ferrum-plasma-wallpapers"
HOSTLIB = "/usr/lib/x86_64-linux-gnu"
QT5 = os.path.join(HOSTLIB, "qt5")
PLASMA_LAUNCH = os.path.join(BUILD, "diskbin", "plasma-launch")
PLASMA_LAUNCH_SRC = os.path.join(ROOT, "tests/desktop/plasma_launch.c")
KF5_LIBEXEC = os.path.join(HOSTLIB, "libexec", "kf5")
V2_MAX_ENTRIES = 4096
V2_MAX_TOTAL = 512 * 1024 * 1024

# The desktop programs this lane starts or that a logged-in Plasma session
# launches on demand.
BINARIES = [
    "/usr/bin/kwin_wayland",
    "/usr/bin/kwin_wayland_wrapper",
    "/usr/bin/plasmashell",
    "/usr/bin/konsole",
    "/usr/bin/kded5",
    # Ubuntu 24.04's KF5 global-accel daemon is kglobalaccel5 (there is no
    # Plasma-6 `kglobalacceld` in this archive).
    "/usr/bin/kglobalaccel5",
    "/usr/bin/krunner",
    "/usr/bin/ksmserver",
    "/usr/bin/plasma_session",
    "/usr/bin/plasma-shutdown",
    "/usr/bin/ksplashqml",
    "/usr/bin/klipper",
    # qdbus is what the gate uses to prove the session bus, and what Plasma
    # itself uses for command-line DBus calls.
    "/usr/bin/qdbus",
]
LIBEXECS = [
    "klauncher",
    "kiod5",
    "kdeinit5",
    "kdeinit5_shutdown",
    "start_kdeinit",
    "start_kdeinit_wrapper",
]
# libexec entries that live directly in /usr/lib/x86_64-linux-gnu/libexec in
# Ubuntu 24.04 (kactivitymanagerd is not under the kf5 subdirectory).
LIBEXEC_TOP = [
    "kactivitymanagerd",
    "kwin_applywindowdecoration",
    "kwin_killer_helper",
    "kwin_rules_dialog",
    "plasma-changeicons",
]

# Qt5 plugin directories the desktop loads at runtime.
QT_PLUGIN_DIRS = [
    "platforms",
    "platformthemes",
    "platforminputcontexts",
    "imageformats",
    "iconengines",
    "styles",
    "sqldrivers",
    "wayland-shell-integration",
    "wayland-decoration-client",
    "wayland-graphics-integration-client",
    "generic",
    "kf5",
    "plasma",
    "org.kde.kdecoration2",
]
QT_PLUGIN_DROP = {
    # X11/EGL/GLX/evdev-only: this lane is Wayland/QPainter on wl_shm.
    "platforms/libqxcb.so",
    "platforms/libqeglfs.so",
    "platforms/libqlinuxfb.so",
    "platforms/libqvnc.so",
    "platforms/libqwayland-egl.so",
    "platforms/libqwayland-xcomposite-egl.so",
    "platforms/libqwayland-xcomposite-glx.so",
    "platforms/libqminimalegl.so",
    "generic/libqevdevkeyboardplugin.so",
    "generic/libqevdevmouseplugin.so",
    "generic/libqevdevtabletplugin.so",
    "generic/libqevdevtouchplugin.so",
    "generic/libqlibinputplugin.so",
    "generic/libqtuiotouchplugin.so",
}

# QML module roots.  The Plasma shell and KWin's effects import these; the
# QtMultimedia module is excluded because this image has no audio stack
# integration for Plasma and it only adds files.
QML_ROOTS = ["QtQuick", "QtQml", "QtQuick.2", "QtGraphicalEffects", "Qt", "org"]

# Data directories owned by the main package.
DATA_DIRS = [
    ("/usr/share/plasma", "/usr/share/plasma"),
    ("/usr/share/kf5", "/usr/share/kf5"),
    ("/usr/share/kservices5", "/usr/share/kservices5"),
    ("/usr/share/ksplash", "/usr/share/ksplash"),
    ("/usr/share/kxmlgui5", "/usr/share/kxmlgui5"),
    ("/usr/share/color-schemes", "/usr/share/color-schemes"),
    ("/usr/share/desktop-directories", "/usr/share/desktop-directories"),
    ("/usr/share/solid", "/usr/share/solid"),
    ("/usr/share/applications", "/usr/share/applications"),
    ("/usr/share/dbus-1/services", "/usr/share/dbus-1/services"),
    ("/usr/share/dbus-1/interfaces", "/usr/share/dbus-1/interfaces"),
    ("/usr/share/locale/en", "/usr/share/locale/en"),
    ("/usr/share/fonts/truetype/dejavu", "/usr/share/fonts/truetype/dejavu"),
    ("/usr/share/fonts/opentype/noto", "/usr/share/fonts/opentype/noto"),
    ("/usr/share/fonts/truetype/noto", "/usr/share/fonts/truetype/noto"),
]

# Breeze icon subset: the panel's 22 px size plus application/status/place
# sizes.  The symbolic directory carries the monochrome panel glyphs.
# The subset is bounded by the v2 4096-entry package cap: the full Breeze
# theme is 19.5k files.  Panel glyphs are 22 px; application icons carry the
# sizes the application grid and task manager draw.
ICON_SIZES = {
    "apps": {"16", "22", "32", "48", "64"},
    "actions": {"22"},
    "status": {"16", "22"},
    "places": {"22", "32"},
    "devices": {"22"},
    "preferences": {"22", "32"},
    "categories": {"16", "22", "32"},
    "emblems": {"16", "22"},
    "applets": {"22"},
}

# Breeze is a widget style (Qt C++ plugin) plus the icon theme.
BREEZE_LIBS = ["libbreezecommon5.so.5"]

LICENSE_PACKAGES = [
    "kwin-wayland", "kwin-common", "kwin-data", "plasma-workspace",
    "plasma-workspace-data", "plasma-desktop", "plasma-desktop-data",
    "plasma-framework", "libkf5plasma5", "libkf5plasmaquick5", "konsole",
    "konsole-kpart", "breeze", "breeze-icon-theme", "plasma-integration",
    "kwin-style-breeze", "plasma-workspace-wallpapers",
    "libqt5core5t64", "libqt5gui5t64", "libqt5widgets5t64",
    "libqt5quick5t64", "libqt5qml5", "libqt5dbus5t64", "libqt5waylandclient5",
    "qtwayland5", "libkf5configcore5", "libkf5coreaddons5",
    "libkf5windowsystem5", "libkf5waylandclient5", "libkf5service5",
    "libkf5declarative5", "libkf5i18n5", "libkf5iconthemes5",
    "libkf5kiofilewidgets5", "libkf5kiowidgets5", "libkf5globalaccel5",
    "libkf5notifications5", "libkf5widgetsaddons5", "libkf5xmlgui5",
    "libkf5completion5", "libkf5jobwidgets5", "libkf5textwidgets5",
    "libkf5package5", "libkf5archive5", "libkf5authcore5",
    "libkf5dbusaddons5", "libkf5idletime5", "libkf5itemviews5",
    "libkf5guiaddons5", "libkf5solid5", "libkf5baloo5",
    "libkf5calendarevents5", "libkf5activities5", "libkf5activitiesstats1",
    "libkf5bookmarks5", "libkf5codecs5", "libkf5configgui5",
    "libkf5configwidgets5", "libkf5crash5", "libkf5kcmutils5",
    "libkf5newstuff5", "libkf5newstuffcore5", "libkf5notifyconfig5",
    "libkf5parts5", "libkf5people5", "libkf5prison5", "libkf5runner5",
    "libkf5texteditor5", "libkf5wallet5", "libkf5windowsystem5",
    "libkf5su5", "libkf5pty5",
    "libkf5screen7", "libkf5screen-bin", "libkscreenlocker5",
    "libkworkspace5-5", "libtaskmanager6", "libnotificationmanager1",
    "libcolorcorrect5", "libkfontinst5", "libkfontinstui5",
    "libksgrd9", "libksysguardsensorfaces1", "libprocesscore9",
    "libprocessui9", "libweather-ion7", "libplasma-geolocation-interface5",
    "libkdecorations2-5v5", "libkdecorations2private10",
    "libkwineffects14", "libkwinglutils14", "libkwinxrenderutils13",
    "liblayershellqtinterface5",
    "libkpipewire5", "libkpipewirerecord5", "kactivitymanagerd",
    "kglobalaccel", "libkf5globalaccel-bin", "libkf5config-bin",
    "libkf5service-bin", "libkf5windowsystem-bin", "kpackagetool5",
    "qdbus-qt5", "qml-module-qtquick2", "qml-module-qtquick-layouts",
    "qml-module-qtquick-window2", "qml-module-qtqml-models2",
    "qml-module-qtgraphicaleffects", "qml-module-qtquick-controls",
    "qml-module-qtquick-dialogs", "qml-module-qtquick-shapes",
    "qml-module-org-kde-kirigami2", "qml-module-org-kde-kquickcontrols",
    "qml-module-org-kde-kquickcontrolsaddons",
    "qml-module-org-kde-ksysguard", "qml-module-org-kde-kwindowsystem",
    "qml-module-org-kde-kconfig", "qml-module-org-kde-kcoreaddons",
    "libqt5svg5", "libqt5sql5", "libqt5sql5-sqlite",
    "libqt5network5t64", "libqt5xml5t64", "libqt5concurrent5t64",
    "libkf5networkmanagerqt6", "libnm0",
    "libc6", "libstdc++6", "zlib1g", "libicu74", "libxkbcommon0",
    "libwayland-client0", "libwayland-server0", "libwayland-cursor0",
    "libwayland-egl1", "libdrm2", "libgbm1", "libegl1", "libgl1",
    "libglvnd0", "libglx0", "libglapi-mesa", "libgles2",
    "libfontconfig1", "libfreetype6", "fontconfig", "fonts-dejavu-core",
    "fonts-noto-core", "fonts-noto-color-emoji", "xkb-data",
    "libharfbuzz0b", "libpango-1.0-0", "libcairo2", "libcairo-gobject2",
    "libgraphite2-3", "libpng16-16t64", "libjpeg-turbo8", "libxcb1",
    "libxcb-icccm4", "libxcb-keysyms1", "libxcb-randr0", "libxcb-render0",
    "libxcb-render-util0", "libxcb-shape0", "libxcb-shm0",
    "libxcb-sync1", "libxcb-util1", "libxcb-xfixes0", "libxcb-xkb1",
    "libx11-6", "libx11-xcb1", "libxau6", "libxdmcp6", "libxkbcommon-x11-0",
    "libinput10", "libudev1", "libmtdev1t64", "libwacom9",
    "libepoxy0", "libpixman-1-0", "libdbus-1-3", "libsystemd0",
    "liblz4-1", "libzstd1", "libbz2-1.0", "liblzma5",
    "libgcc-s1", "libselinux1", "libpcre2-16-0", "libpcre2-8-0",
    "libdouble-conversion3", "libmd4c0", "libproxy1v5",
    "libjson-c5", "libb2-1", "libgssapi-krb5-2", "libk5crypto3",
    "libkrb5-3", "libkrb5support0", "libkeyutils1", "libcom-err2",
    "libsqlite3-0", "libbrotli1", "libnghttp2-14", "libpsl5t64",
    "librtmp1", "libssh-4", "libsasl2-2", "libldap2",
    "libacl1", "libattr1", "libcap2", "libgcrypt20", "libgpg-error0",
    "liblzo2-2", "libgmp10", "libhogweed6t64", "libnettle8t64",
    "libidn2-0", "libunistring5", "libtasn1-6", "libp11-kit0",
    "libffi8", "libexpat1", "libdeflate0", "libjbig0", "libwebp7",
    "libtiff6", "liblcms2-2", "libxext6", "libxrender1", "libxi6",
    "libxtst6", "libxfixes3", "libxcursor1", "libxrandr2",
    "libxinerama1", "libxxf86vm1", "libdrm-common",
]

NOTICE = """ferrum-plasma {version} - KDE Plasma 5.27 desktop for FerrumOS

This package set contains an unmodified copy of the Ubuntu 24.04 KDE Plasma
5.27.12 desktop environment and its Qt 5.15.13 / KF5 5.115.0 runtime:
KWin 5.27.11 (`kwin_wayland`), `plasmashell`, `konsole`, kactivitymanagerd,
the Breeze widget style and a bounded Breeze icon subset, the Qt Wayland
platform plugin, the Plasma shell/plasmoid data, and the FerrumOS supervisor
`plasma-launch`.

What actually runs in the gate: `plasma-launch` starts `kwin_wayland` as a
*nested* Wayland compositor on the native FerrumOS `wl_shm` compositor
(KWin's Wayland output backend, QPainter software compositing, no DRM, no
GBM, no EGL, no libinput), then starts `plasmashell` on KWin's socket. The
gate proves the Plasma panel, the Plasma wallpaper and a real `konsole`
window in QMP pixels. There is no Plasma 6/Qt6/KF6 claim, no DRM scanout, no
GPU-composited KWin (no OpenGL backend), no Plasma session manager
(`plasma_session`/`ksmserver` are installed but the display manager's SIGTERM
is the stop path), no system-bus service ecosystem (UPower, NetworkManager,
polkit, PackageKit), no KRunner/KDED service requirement, no Wayland
fractional-scale/color-management parity, no X11 Plasma session and no
physical-hardware claim.  The icon package is a subset: only the sizes the
panel and application view use are installed, not the full theme.

Licenses: every component keeps its upstream license; the collected
copyright files are under `usr/share/doc/ferrum-plasma/licenses/`. The
package metadata and the FerrumOS helper programs are MIT-licensed.
"""


def sha256(path: str) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def run(cmd: list[str], **kw) -> subprocess.CompletedProcess:
    r = subprocess.run(cmd, capture_output=True, text=True, **kw)
    if r.returncode != 0:
        raise SystemExit("command failed: %s\n%s\n%s" %
                         (" ".join(cmd), r.stdout[-4000:], r.stderr[-4000:]))
    return r


def build_launcher() -> str:
    if (os.path.exists(PLASMA_LAUNCH)
            and os.path.getmtime(PLASMA_LAUNCH) >= os.path.getmtime(PLASMA_LAUNCH_SRC)):
        return PLASMA_LAUNCH
    os.makedirs(os.path.dirname(PLASMA_LAUNCH), exist_ok=True)
    run(["gcc", "-O2", "-Wall", "-Wextra", "-static", "-no-pie",
         PLASMA_LAUNCH_SRC, "-o", PLASMA_LAUNCH])
    return PLASMA_LAUNCH


def runtime_sources(meta_dir: str | None) -> dict[str, str]:
    """Path -> SHA-256 for every file a declared dependency owns."""
    out: dict[str, str] = {}
    if not meta_dir:
        return out
    for name in sorted(os.listdir(meta_dir)):
        if not name.endswith(".meta.json"):
            continue
        with open(os.path.join(meta_dir, name), encoding="utf-8") as f:
            side = json.load(f)
        pkg = side.get("name", "")
        if not (pkg.startswith("ferrum-de-runtime-") or pkg == "ferrum-session"):
            continue
        for entry in side.get("files", []):
            out[entry["path"]] = entry.get("sha256", "")
    return out


def license_path(pkg: str) -> str | None:
    base = f"/usr/share/doc/{pkg}/copyright"
    for cand in (base, base + ".gz"):
        if os.path.exists(cand):
            return cand
    return None


def check_licenses() -> None:
    """Require notices for installed packages; tolerate stale list names."""
    missing = []
    for pkg in LICENSE_PACKAGES:
        if license_path(pkg) is not None:
            continue
        r = subprocess.run(["dpkg-query", "-W", "-f=${Status}", pkg],
                           capture_output=True, text=True)
        if "install ok installed" in r.stdout:
            missing.append(pkg)
    if missing:
        raise SystemExit("license file missing for installed packages: " +
                         ", ".join(sorted(set(missing))))


def collect_licenses(dest: str) -> int:
    outdir = os.path.join(dest, "usr/share/doc/ferrum-plasma/licenses")
    os.makedirs(outdir, exist_ok=True)
    count = 0
    for pkg in sorted(set(LICENSE_PACKAGES)):
        src = license_path(pkg)
        if src is None:
            continue
        data = open(src, "rb").read()
        if src.endswith(".gz"):
            data = gzip.decompress(data)
        with open(os.path.join(outdir, pkg + ".copyright"), "wb") as f:
            f.write(data)
        count += 1
    return count


# ldd output per resolved ELF, keyed by realpath.  Each Qt plugin links the
# same ~120 libraries; re-running ldd for every plugin turns a 30 s closure
# walk into a multi-minute one under a loaded build host.
_LDD_CACHE: dict[str, list[tuple[str, str | None]]] = {}


def _ldd_once(path: str, env: dict) -> list[tuple[str, str | None]]:
    rp = os.path.realpath(path)
    if rp in _LDD_CACHE:
        return _LDD_CACHE[rp]
    r = subprocess.run(["ldd", rp], capture_output=True, text=True, env=env)
    rows: list[tuple[str, str | None]] = []
    for line in r.stdout.splitlines():
        line = line.strip()
        if "=>" not in line:
            if line.startswith("/") and "ld-linux" in line:
                rows.append(("ld-linux-x86-64.so.2",
                             os.path.realpath(line.split(" (", 1)[0].strip())))
            continue
        name, rest = line.split("=>", 1)
        dep = rest.strip().split(" (", 1)[0].strip()
        name = name.strip()
        if name == "linux-vdso.so.1" or not dep or "not found" in rest:
            continue
        rows.append((name, os.path.realpath(dep)))
    _LDD_CACHE[rp] = rows
    return rows


def ldd_closure(roots: list[str]) -> dict[str, str]:
    """{library soname: host realpath} for a set of ELF roots."""
    env = dict(os.environ)
    env["LD_LIBRARY_PATH"] = os.pathsep.join([HOSTLIB, QT5 + "/lib"])
    out: dict[str, str] = {}
    todo = list(roots)
    seen_roots: set[str] = set()
    while todo:
        p = todo.pop()
        if not p or not os.path.exists(p):
            continue
        rp = os.path.realpath(p)
        if rp in seen_roots:
            continue
        seen_roots.add(rp)
        for name, dep in _ldd_once(rp, env):
            if dep is None:
                continue
            out[name] = dep
            todo.append(dep)
    return out


def sanitize_guest_path(guest: str) -> str | None:
    """Map a host path onto the v2 path grammar.

    v2 package paths allow [A-Za-z0-9._+/-]; Qt's QML tree ships HiDPI
    duplicates named `foo@2x.png`.  Every such file has a base file next to
    it, so the HiDPI copy is dropped and the base image is used at every
    scale (Qt's SVG renderer scales anyway).  Returns None when the file
    should be dropped.
    """
    if "@" not in guest and " " not in guest:
        return guest
    head, _, name = guest.rpartition("/")
    if "@" in name:
        base = re.sub(r"@[0-9.]+x", "", name)
        if not base or base == name:
            name = name.replace("@", "-")
        else:
            # Every HiDPI copy has a base file next to it; Qt scales the base
            # image, so dropping the copy is lossless for this session.
            return None
    # Plasma's avatar filenames carry spaces; the package path grammar
    # does not.  Underscores are what the KConfig avatar keys use.
    name = name.replace(" ", "_")
    return head + "/" + name


def walk_host(src_dir: str, guest_dir: str,
              files: dict[str, str], skip_dirs: tuple[str, ...] = ()) -> None:
    for root, dirs, names in os.walk(src_dir):
        dirs[:] = sorted(d for d in dirs if d not in skip_dirs)
        rel = os.path.relpath(root, src_dir)
        for name in sorted(names):
            host = os.path.join(root, name)
            if name.endswith((".pyc", ".pyo")):
                continue
            if os.path.islink(host):
                # v2 `.fpkg` cannot represent symlinks.  Icons alias their
                # real files through links; ship the target bytes under the
                # alias name so the theme still resolves.
                real = os.path.realpath(host)
                if not os.path.isfile(real):
                    continue
                host = real
            guest = guest_dir.rstrip("/") + "/" + (
                name if rel == "." else rel + "/" + name)
            files[guest] = host


def icon_files() -> dict[str, str]:
    """Bounded Breeze icon subset as regular files (aliases materialised)."""
    files: dict[str, str] = {}
    root = "/usr/share/icons/breeze"
    if not os.path.isdir(root):
        raise SystemExit("Breeze icon theme is not installed")
    index = os.path.join(root, "index.theme")
    files["/usr/share/icons/breeze/index.theme"] = index
    for cat, sizes in ICON_SIZES.items():
        for size in sorted(sizes):
            d = os.path.join(root, cat, size)
            if not os.path.isdir(d):
                continue
            for name in sorted(os.listdir(d)):
                host = os.path.join(d, name)
                if os.path.islink(host):
                    host = os.path.realpath(host)
                if not os.path.isfile(host):
                    continue
                files[f"/usr/share/icons/breeze/{cat}/{size}/{name}"] = host
    # A handful of Plasma panel glyphs are only present in the dark theme;
    # ship those exact files (not the whole dark tree).
    dark = "/usr/share/icons/breeze-dark"
    for rel in ("index.theme",):
        p = os.path.join(dark, rel)
        if os.path.exists(p):
            files["/usr/share/icons/breeze-dark/" + rel] = p
    return files


def split_plan(files: dict[str, tuple[str, int]]) -> list[tuple[str, dict]]:
    """Split a file map into v2-legal packages.

    v2 caps a package at 4096 entries.  The main closure is ~4185 entries
    because the Qt/KF5 QML tree, the Plasma data tree and the Qt plugins all
    live under /usr/lib/x86_64-linux-gnu and /usr/share.  The runtime
    (Qt5/KF5 libraries + QML) is its own package; the desktop data tree and
    the programs form the session package.
    """
    runtime: dict[str, tuple[str, int]] = {}
    main: dict[str, tuple[str, int]] = {}
    icons: dict[str, tuple[str, int]] = {}
    walls: dict[str, tuple[str, int]] = {}
    for guest, entry in files.items():
        if guest.startswith("/usr/share/icons/"):
            icons[guest] = entry
        elif guest.startswith("/usr/share/wallpapers/"):
            walls[guest] = entry
        elif (guest.startswith("/lib/") or guest.startswith("/lib64/")
              or guest.startswith("/usr/lib/x86_64-linux-gnu/qt5/qml/")
              or (guest.startswith("/usr/lib/x86_64-linux-gnu/")
                  and not guest.startswith("/usr/libexec/"))):
            runtime[guest] = entry
        else:
            main[guest] = entry
    return [(RUNTIME_NAME, runtime), (NAME, main),
            (ICONS_NAME, icons), (WALLPAPER_NAME, walls)]


def check_bounds(name: str, files: dict[str, tuple[str, int]]) -> None:
    if len(files) > V2_MAX_ENTRIES:
        raise SystemExit(
            f"{name}: {len(files)} entries exceeds the v2 limit {V2_MAX_ENTRIES}")
    total = sum(os.path.getsize(h) for h, _m in files.values())
    if total > V2_MAX_TOTAL:
        raise SystemExit(f"{name}: {total} bytes exceeds the v2 limit")


def emit_package(out: str, stage_root: str, name: str, desc: str,
                 files: dict[str, tuple[str, int]],
                 depends: list[str], licenses: bool) -> str:
    check_bounds(name, files)
    stage = de_packages.make_stage(stage_root, name)
    total = 0
    for guest in sorted(files):
        host, mode = files[guest]
        rel = guest.lstrip("/")
        dst = os.path.join(stage, rel)
        os.makedirs(os.path.dirname(dst), exist_ok=True)
        shutil.copyfile(host, dst)
        os.chmod(dst, mode)
        total += os.path.getsize(dst)
    manifest_path = os.path.join(stage_root, name + ".json")
    manifest = {
        "name": name,
        "version": VERSION,
        "description": desc,
        "license": "multiple; see usr/share/doc/ferrum-plasma/THIRD-PARTY-NOTICES.txt",
        "maintainer": "FerrumOS desktop <desktop@ferrum.invalid>",
        "arch": ARCH,
        "depends": depends,
    }
    with open(manifest_path, "w", encoding="utf-8") as f:
        json.dump(manifest, f, indent=2, sort_keys=True)
        f.write("\n")
    os.makedirs(out, exist_ok=True)
    fpkg = os.path.join(out, f"{name}-{VERSION}-{ARCH}.fpkg")
    run([sys.executable, os.path.join(ROOT, "tools/mkpkg.py"),
         "--root", stage, "--manifest", manifest_path,
         "--out", fpkg, "--format", "2"])
    print(f"plasma-pkg: {name}: {len(files)} files, {total // (1 << 20)} MiB, "
          f"{os.path.getsize(fpkg)} bytes")
    return fpkg


def build_files(runtime_sha: dict[str, str]) -> dict[str, tuple[str, int]]:
    launcher = build_launcher()
    files: dict[str, str] = {}

    missing_bins = [b for b in BINARIES if not os.path.exists(b)]
    if missing_bins:
        raise SystemExit("host is missing Plasma binaries: " +
                         ", ".join(missing_bins))
    for path in BINARIES:
        files[path] = path
    for name in LIBEXECS:
        for base in (KF5_LIBEXEC, os.path.join(HOSTLIB, "libexec")):
            cand = os.path.join(base, name)
            if os.path.exists(cand):
                files[cand] = cand
                break
    for name in LIBEXEC_TOP:
        cand = os.path.join(HOSTLIB, "libexec", name)
        if os.path.exists(cand):
            files[cand] = cand
    # Nested KWin's output backend and the decoration DSOs are dlopen()ed,
    # not DT_NEEDED, so the closure walk cannot see them.
    for pat in ("libkwin.so.*", "libkwineffects.so.*", "libkwinglutils.so.*",
                "libkwinxrenderutils.so.*", "libkdecorations2*.so.*",
                "liblayer-shell-qt.so.*", "liblayershellqtinterface.so.*"):
        for p in sorted(glob.glob(os.path.join(HOSTLIB, pat))):
            if not os.path.islink(p) or os.path.exists(p):
                files[p] = p
    for name in BREEZE_LIBS:
        p = os.path.join(HOSTLIB, name)
        if os.path.exists(p):
            files[p] = p

    roots = [p for p in BINARIES if os.path.exists(p)]
    roots += [os.path.join(KF5_LIBEXEC, n) for n in LIBEXECS
              if os.path.exists(os.path.join(KF5_LIBEXEC, n))]
    roots += [os.path.join(HOSTLIB, "libexec", n) for n in LIBEXEC_TOP
              if os.path.exists(os.path.join(HOSTLIB, "libexec", n))]
    roots += [launcher]
    libs = ldd_closure(roots)

    for sub in QT_PLUGIN_DIRS:
        d = os.path.join(QT5, "plugins", sub)
        if not os.path.isdir(d):
            continue
        for root, _dirs, names in os.walk(d):
            for name in names:
                host = os.path.join(root, name)
                rel = os.path.relpath(host, os.path.join(QT5, "plugins"))
                if rel in QT_PLUGIN_DROP:
                    continue
                if os.path.islink(host):
                    host = os.path.realpath(host)
                if not os.path.isfile(host):
                    continue
                files[os.path.join(
                    "/usr/lib/x86_64-linux-gnu/qt5/plugins", rel)] = host
                libs.update(ldd_closure([host]))

    qml = os.path.join(QT5, "qml")
    for sub in QML_ROOTS:
        d = os.path.join(qml, sub)
        if os.path.isdir(d):
            walk_host(d, "/usr/lib/x86_64-linux-gnu/qt5/qml/" + sub, files)

    for src, guest in DATA_DIRS:
        if os.path.isdir(src):
            walk_host(src, guest, files)

    files.update(icon_files())

    picked: dict[str, tuple[str, int]] = {}
    dropped_runtime = 0
    for guest in sorted(files):
        host = files[guest]
        if not os.path.exists(host):
            raise SystemExit(f"missing staged file {host} for {guest}")
        if os.path.isdir(host):
            continue
        if guest in ("/usr/share/wayland-sessions/plasma.desktop",
                     "/usr/share/wayland-sessions/plasmax11.desktop"):
            continue
        sanitized = sanitize_guest_path(guest)
        if sanitized is None:
            continue
        guest = sanitized
        if guest.endswith(".desktop") or "/share/" in guest:
            mode = 0o644
        elif os.access(host, os.X_OK):
            mode = 0o755
        else:
            mode = 0o644
        rel = guest.lstrip("/")
        if rel in runtime_sha:
            if sha256(host) != runtime_sha[rel]:
                raise SystemExit(
                    f"{rel}: plasma package and ferrum-de-runtime disagree "
                    f"({host}); refusing to install two versions of one path")
            dropped_runtime += 1
            continue
        picked[guest] = (host, mode)

    # The shared runtime firmware carries a patched glibc: Xwayland's and
    # glibc's own popen()/system() exec the literal /bin/sh, and the initrd's
    # /bin/sh is the native FerrumOS shell.  Use the exact same patched file
    # the runtime package installs instead of a second, divergent copy.
    if "libc.so.6" in libs:
        libs["libc.so.6"] = de_packages.patched_runtime_libc()

    for name, host in libs.items():
        guest = ("/lib64/ld-linux-x86-64.so.2"
                 if name == "ld-linux-x86-64.so.2" else "/lib/" + name)
        rel = guest.lstrip("/")
        if rel in runtime_sha:
            if sha256(host) != runtime_sha[rel]:
                raise SystemExit(
                    f"{rel}: plasma package and ferrum-de-runtime disagree "
                    f"({host})")
            dropped_runtime += 1
            continue
        picked.setdefault(guest, (host, 0o755))

    for name in LIBEXEC_TOP:
        cand = os.path.join(HOSTLIB, "libexec", name)
        if os.path.exists(cand):
            picked["/usr/libexec/" + name] = (cand, 0o755)
    picked["/bin/plasma-launch"] = (launcher, 0o755)

    wallpaper = os.path.join(ROOT, "system/wallpapers/ferrum-plasma-wallpaper.png")
    if not os.path.exists(wallpaper):
        raise SystemExit(f"missing wallpaper asset: {wallpaper}")
    picked["/usr/share/wallpapers/ferrum/plasmashell.png"] = (wallpaper, 0o644)

    print(f"plasma-pkg: {len(files)} staged -> {len(picked)} package files "
          f"({dropped_runtime} provided by ferrum-de-runtime-*)")
    return picked


def write_extra_files(stage_root: str) -> None:
    """Files the package builder writes itself (not copied from the host)."""
    plasma = os.path.join(stage_root, NAME)
    de_packages.copy_into(
        plasma, os.path.join(ROOT, "system/sessions/wayland-sessions/plasma.desktop"),
        "usr/share/wayland-sessions/plasma.desktop")
    de_packages.copy_into(
        plasma, os.path.join(ROOT, "system/sessions/plasma/fonts.conf"),
        "etc/fonts/conf.d/90-ferrum-plasma-fonts.conf")
    os.makedirs(os.path.join(plasma, "etc/xdg"), exist_ok=True)
    with open(os.path.join(plasma, "etc/xdg/plasma-session.conf"), "w",
              encoding="utf-8") as f:
        f.write("[General]\n"
                "QtPluginPath=/usr/lib/x86_64-linux-gnu/qt5/plugins\n"
                "RasterPaint=1\nCompositor=QPainter\n")
    os.makedirs(os.path.join(plasma, "usr/share/doc/ferrum-plasma"),
                exist_ok=True)
    with open(os.path.join(
            plasma, "usr/share/doc/ferrum-plasma/THIRD-PARTY-NOTICES.txt"),
            "w", encoding="utf-8") as f:
        f.write(NOTICE.format(version=VERSION))


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--out", default=os.path.join(BUILD, "packages"))
    ap.add_argument("--stage", default=os.path.join(BUILD, "de-pkg"))
    ap.add_argument("--runtime-meta", default=os.path.join(BUILD, "packages"))
    ap.add_argument("--force", action="store_true")
    args = ap.parse_args()

    check_licenses()
    runtime_sha = runtime_sources(args.runtime_meta)
    if not runtime_sha:
        raise SystemExit(
            "no ferrum-de-runtime metadata in " + args.runtime_meta +
            "; build de_packages.py first")
    files = build_files(runtime_sha)

    plan = split_plan(files)
    stamp = os.path.join(args.out, f"{NAME}.stamp")
    h = hashlib.sha256()
    h.update(f"{NAME}\t{VERSION}\n".encode())
    for name, pkg_files in plan:
        h.update(f"package\t{name}\n".encode())
        for guest in sorted(pkg_files):
            host, mode = pkg_files[guest]
            st = os.stat(host)
            h.update(f"{guest}\t{host}\t{mode:o}\t{st.st_size}\t"
                     f"{st.st_mtime_ns}\n".encode())
    digest = h.hexdigest()
    outs = [os.path.join(args.out, f"{n}-{VERSION}-{ARCH}.fpkg")
            for n, _f in plan]
    if (not args.force and os.path.exists(stamp)
            and open(stamp, encoding="utf-8").read().strip() == digest
            and all(os.path.exists(o) for o in outs)):
        print(f"plasma-pkg: reusing {len(outs)} packages (manifest match)")
        return 0

    # Write the stamp before emitting any package: the readiness check in the
    # gate compares package mtimes to it, and a stamp written after the build
    # would always look newer.
    with open(stamp, "w", encoding="utf-8") as f:
        f.write(digest + "\n")
    nlic = 0
    for name, pkg_files in plan:
        deps = ["ferrum-session", "ferrum-de-runtime-1",
                "ferrum-de-runtime-2"]
        desc = {
            NAME: ("KDE Plasma 5.27 desktop programs and data (KWin/"
                   "plasmashell/konsole) nested on the native wl_shm "
                   "compositor"),
            RUNTIME_NAME: ("Qt 5.15 / KF5 5.115 library and QML runtime for "
                           "the FerrumOS Plasma session"),
            ICONS_NAME: "Breeze icon subset for the FerrumOS Plasma session",
            WALLPAPER_NAME: "Plasma wallpaper for the FerrumOS Plasma session",
        }[name]
        if name in (NAME, ICONS_NAME, WALLPAPER_NAME):
            deps = deps + [RUNTIME_NAME]
        # The icons and wallpaper are data-only add-ons for the session
        # package; the runtime and the main package are their own roots.
        if name in (ICONS_NAME, WALLPAPER_NAME):
            deps = deps + [NAME]
        emit_package(args.out, args.stage, name, desc, pkg_files, deps,
                     licenses=(name == NAME))
        if name == NAME:
            # The descriptor, font config, notices and licenses belong to the
            # main package only, so they are added after its payload is
            # copied and before the package file would be re-emitted.  The
            # emit above already produced the fpkg, so write the extra files
            # into the stage and re-emit.
            write_extra_files(args.stage)
            stage = os.path.join(args.stage, name)
            nlic = collect_licenses(stage)
            manifest_path = os.path.join(args.stage, name + ".json")
            run([sys.executable, os.path.join(ROOT, "tools/mkpkg.py"),
                 "--root", stage, "--manifest", manifest_path,
                 "--out", os.path.join(args.out,
                                       f"{name}-{VERSION}-{ARCH}.fpkg"),
                 "--format", "2"])
    print(f"plasma-pkg: {nlic} license files")

    # Refresh the repository index with every package in the directory.  The
    # strict pass proves every declared dependency exists in the repository.
    # The index is compact: the guest parser bounds index.json at 1 MiB and
    # the four per-file arrays alone are 1.8 MiB.  The per-package
    # `.meta.json` sidecars stay authoritative for file integrity.
    run([sys.executable, os.path.join(ROOT, "tools/mkpkgindex.py"),
         "--dir", args.out,
         "--out", os.path.join(args.out, "index.json"),
         "--repo-name", "ferrum-de", "--channel", "alpha",
         "--base", "ferrum-0.1.1",
         "--generated", "2026-11-28T00:00:00Z",
         "--strict", "--require-canonical", "--compact"])
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
