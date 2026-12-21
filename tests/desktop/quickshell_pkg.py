#!/usr/bin/env python3
"""Stage, package and verify the QuickShell 0.3.2 + end-4 desktop closure.

QuickShell is a Qt 6 / QtQuick shell.  The `quickshell` binary links
QtCore/Gui/Qml/Quick/QuickControls2/Widgets/WaylandClient/DBus/Network/Svg
and loads QML modules, Qt platform plugins (`wayland`), wayland shell
integrations and the QML importer path at runtime.  The end-4
(dots-hyprland "illogical-impulse") tree additionally imports
QtQuick.Effects `RectangularShadow` (Qt 6.9+) and Qt5Compat.

The closure is split like the other DE lanes:

    ferrum-qt6-runtime-N    Qt libraries + plugin trees
    ferrum-qt6-qml          the Qt QML importer tree
    ferrum-quickshell       /disk/bin/quickshell + QuickShell QML modules +
                            the endpoint configuration (the standalone gate)
    ferrum-end4-dots        the end-4 QML/Hyprland/matugen tree, the KDE
                            shim modules and the session descriptor

Every package is written with `tools/mkpkg.py --format 2`, so the guest
`pkg` manager parses exactly these bytes.  `--verify` re-reads the emitted
`.fpkg` files with the same parser and checks the metadata sidecar.

What this tool does NOT claim: it does not build Qt or QuickShell inside the
guest; the host build products are staged.  The runtime is a real Qt 6.9.3 +
QuickShell 0.3.2 pair, not a stub.

Usage:
    tests/desktop/quickshell_pkg.py --out build/quickshell-packages
    tests/desktop/quickshell_pkg.py --verify build/quickshell-packages
"""

from __future__ import annotations

import argparse
import glob
import hashlib
import json
import os
import shutil
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
BUILD = os.path.join(ROOT, "build")
QS_VERSION = "0.3.2"
END4_VERSION = "2026.05.11"
ARCH = "x86_64"
LICENSE = "GPL-3.0-or-later"
MAINTAINER = "FerrumOS desktop <desktop@ferrum.invalid>"
MKPKG = os.path.join(ROOT, "tools", "mkpkg.py")

# Host build products.  Produced by tests/desktop/quickshell/build.sh
# (Qt via aqtinstall, QuickShell via cmake+ninja); git-ignored.
QT_PREFIX = os.environ.get("FERRUM_QT_PREFIX",
                           "/tmp/opencode/Qt/6.9.3/gcc_64")
QS_BUILD = os.environ.get("FERRUM_QUICKSHELL_BUILD",
                        os.path.join(BUILD, "qsbuild69"))
QS_SOURCE = os.environ.get("FERRUM_QUICKSHELL_SRC",
                           os.path.join(BUILD, "quickshell-src"))
DOTS_SOURCE = os.environ.get("FERRUM_END4_SRC",
                             "/tmp/opencode/qs-full/dots-full")

# Qt plugin subtrees the shell, the platform plugin and the image/icon/tls
# paths need.  `platforms/libqwayland-generic.so` is the wl_shm client
# platform; the compositor has no linux-dmabuf, so it must be present.
QT_PLUGIN_DIRS = [
    "platforms",
    "wayland-shell-integration",
    "wayland-graphics-integration-client",
    "wayland-decoration-client",
    "imageformats",
    "iconengines",
    "platforminputcontexts",
    "tls",
    "networkinformation",
]

# Plugins the runtime must carry; checked by `--verify`.
QT_PLUGIN_REQUIRED = [
    "platforms/libqwayland-generic.so",
    "platforms/libqwayland-egl.so",
    "wayland-shell-integration/libxdg-shell.so",
]

# Every Qt shared library the QuickShell binary or a plugin loads.  `ldd` on
# the binary is the seed; plugin closures are added from each plugin.
QT_MIN_LIBS = [
    "libQt6Core.so.6",
    "libQt6Gui.so.6",
    "libQt6Qml.so.6",
    "libQt6Quick.so.6",
    "libQt6QuickControls2.so.6",
    "libQt6QuickControls2Basic.so.6",
    "libQt6QuickControls2Impl.so.6",
    "libQt6QuickTemplates2.so.6",
    "libQt6QuickLayouts.so.6",
    "libQt6QuickShapes.so.6",
    "libQt6QuickDialogs2.so.6",
    "libQt6QuickDialogs2QuickImpl.so.6",
    "libQt6QuickDialogs2Utils.so.6",
    "libQt6QuickEffects.so.6",
    "libQt6QmlMeta.so.6",
    "libQt6QmlModels.so.6",
    "libQt6QmlWorkerScript.so.6",
    "libQt6Widgets.so.6",
    "libQt6DBus.so.6",
    "libQt6Network.so.6",
    "libQt6Svg.so.6",
    "libQt6OpenGL.so.6",
    "libQt6WaylandClient.so.6",
    "libQt6XcbQpa.so.6",
    "libQt6ShaderTools.so.6",
    "libQt6Core5Compat.so.6",
    "libQt6Positioning.so.6",
    "libQt6PositioningQuick.so.6",
]

# QML modules kept from the Qt importer tree.  Everything else (Qt3D, WebEngine,
# examples, ...) is not part of this closure.  QtQuick and QtQuick/Controls
# alone are ~13 MiB, so the tree is copied rather than listed file by file.
QT_QML_MODULES = [
    "QtQml",
    "QtQuick",
    "QtCore",
    "QtNetwork",
    "QtTest",
    "QtWayland",
    "Qt5Compat",
    "QtPositioning",
]

# QML modules that must exist for `--verify` (the actual imports of the
# endpoint panel plus the end-4 tree); a missing one aborts QML compilation
# at runtime instead of failing here, so the gate checks them explicitly.
QT_QML_REQUIRED = [
    "QtQuick",
    "QtQuick/Controls",
    "QtQuick/Controls/Basic",
    "QtQuick/Controls/Material",
    "QtQuick/Controls/FluentWinUI3",
    "QtQuick/Layouts",
    "QtQuick/Window",
    "QtQuick/Shapes",
    "QtQuick/Effects",
    "QtQuick/Particles",
    "QtQuick/VectorImage",
    "Qt5Compat/GraphicalEffects",
    "QtPositioning",
    "QtQml",
    "QtQml/Models",
    "QtQml/WorkerScript",
    "QtCore",
    "QtNetwork",
]


def out(msg: str = "") -> None:
    print(msg, flush=True)


def fail(msg: str) -> None:
    raise SystemExit(msg)


def run(cmd: list[str], **kw) -> subprocess.CompletedProcess:
    r = subprocess.run(cmd, capture_output=True, text=True, **kw)
    if r.returncode != 0:
        raise SystemExit("command failed: %s\n%s\n%s" %
                         (" ".join(cmd), r.stdout[-4000:], r.stderr[-4000:]))
    return r


def sha256_file(path: str) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def ldd_closure(path: str) -> list[tuple[str, str]]:
    """Host path + guest SONAME for every shared object `path` needs."""
    r = subprocess.run(["ldd", path], capture_output=True, text=True)
    if r.returncode != 0:
        if "not a dynamic executable" in (r.stdout + r.stderr):
            return []
        raise SystemExit(f"ldd {path}: {r.stderr}")
    deps: list[tuple[str, str]] = []
    for line in r.stdout.splitlines():
        line = line.strip()
        if "=>" in line:
            name, rest = line.split("=>", 1)
            src = rest.strip().split(" (", 1)[0].strip()
            if not src or name.strip() == "linux-vdso.so.1":
                continue
            deps.append((os.path.realpath(src), os.path.basename(name.strip())))
        elif line.startswith("/") and "ld-linux" in line:
            deps.append((os.path.realpath(line.split(" (", 1)[0].strip()),
                         "ld-linux-x86-64.so.2"))
    return deps


RUNTIME: dict[str, str] = {}
# Plugin/importer files have their own copy step; their shared-object
# dependencies go into RUNTIME like everything else.
PLUGINS: dict[str, str] = {}


def collect_runtime(path: str) -> None:
    for src, name in ldd_closure(path):
        if name == "ld-linux-x86-64.so.2":
            RUNTIME["lib64/ld-linux-x86-64.so.2"] = src
        else:
            RUNTIME["lib/" + name] = src


def copy_into(tree: str, src: str, rel: str) -> None:
    dst = os.path.join(tree, rel)
    os.makedirs(os.path.dirname(dst) or tree, exist_ok=True)
    if os.path.isdir(src):
        shutil.copytree(src, dst, symlinks=True, dirs_exist_ok=True)
    else:
        shutil.copy2(src, dst, follow_symlinks=False)


def make_stage(stage_root: str, name: str) -> str:
    stage = os.path.join(stage_root, name)
    if os.path.isdir(stage):
        shutil.rmtree(stage)
    os.makedirs(stage, exist_ok=True)
    return stage


def write_manifest(stage: str, name: str, version: str, desc: str,
                   depends: list[str] | None = None) -> str:
    man = {
        "name": name,
        "version": version,
        "description": desc,
        "license": LICENSE,
        "maintainer": MAINTAINER,
        "arch": ARCH,
    }
    if depends:
        man["depends"] = depends
    if len(man["description"]) > 256:
        man["description"] = man["description"][:253] + "..."
    path = stage.rstrip("/") + "-manifest.json"
    with open(path, "w", encoding="utf-8") as f:
        json.dump(man, f, indent=2, sort_keys=True)
        f.write("\n")
    return path


def emit(out_dir: str, stage: str, name: str, version: str) -> list[str]:
    manifest = stage.rstrip("/") + "-manifest.json"
    fpkg = os.path.join(out_dir, f"{name}-{version}-{ARCH}.fpkg")
    run([sys.executable, MKPKG, "--root", stage, "--manifest", manifest,
         "--out", fpkg, "--format", "2"])
    files = [fpkg]
    side = fpkg[:-5] + ".meta.json"
    if os.path.exists(side):
        files.append(side)
    return files


# ---------------------------------------------------------------------------
# Qt runtime closure
# ---------------------------------------------------------------------------

def qt_libs() -> list[str]:
    lib_dir = os.path.join(QT_PREFIX, "lib")
    found: list[str] = []
    missing: list[str] = []
    for name in QT_MIN_LIBS:
        p = os.path.join(lib_dir, name)
        if not os.path.exists(p):
            missing.append(name)
            continue
        found.append(os.path.realpath(p))
    if missing:
        fail(f"missing Qt libraries under {lib_dir}: {missing}; "
             "run tests/desktop/quickshell/build.sh")
    return found


def stage_qt_plugins(tree: str) -> None:
    """Copy the Qt plugin subtrees the shell needs.

    Collecting each plugin's shared-object closure is not enough: the plugin
    file itself must be installed where Qt looks for it.  The platform
    plugin (`libqwayland-generic.so`) is what makes Qt render through
    wl_shm; without it Qt aborts with "Could not find the Qt platform plugin".
    """
    root = os.path.join(QT_PREFIX, "plugins")
    if not os.path.isdir(root):
        fail(f"missing Qt plugin tree {root}")
    for rel in QT_PLUGIN_DIRS:
        src = os.path.join(root, rel)
        if not os.path.isdir(src):
            continue
        for entry in sorted(os.listdir(src)):
            p = os.path.join(src, entry)
            if not os.path.isfile(p) or ".so" not in entry:
                continue
            collect_runtime(p)
            PLUGINS["lib/qt6/plugins/" + rel + "/" + entry] = p
    # Qt also looks for `qt.conf` next to the QtCore library; the launcher
    # exports QT_PLUGIN_PATH, and this file keeps the default lookup honest.
    os.makedirs(os.path.join(tree, "lib"), exist_ok=True)
    with open(os.path.join(tree, "lib", "qt.conf"), "w", encoding="utf-8") as f:
        f.write("[Paths]\nPrefix=/disk\nPlugins=lib/qt6/plugins\n"
                "Qml=lib/qt6/qml\nImports=lib/qt6/qml\n")
    for rel in QT_PLUGIN_REQUIRED:
        if "lib/qt6/plugins/" + rel not in PLUGINS:
            fail(f"Qt plugin {rel} is missing from the package stage")
        copy_into(tree, PLUGINS["lib/qt6/plugins/" + rel],
                  "lib/qt6/plugins/" + rel)


def stage_qt_runtime(tree: str) -> None:
    for p in qt_libs():
        collect_runtime(p)
    stage_qt_plugins(tree)


def stage_qt_qml(tree: str) -> None:
    qml_root = os.path.join(QT_PREFIX, "qml")
    if not os.path.isdir(qml_root):
        fail(f"missing Qt QML tree {qml_root}")
    for rel in QT_QML_MODULES:
        src = os.path.join(qml_root, rel)
        if not os.path.isdir(src):
            fail(f"missing Qt QML module {rel} under {qml_root}; "
                 "install the qtshadertools/qt5compat/qtpositioning modules")
        copy_into(tree, src, "lib/qt6/qml/" + rel)
    # The .fpkg path grammar is [A-Za-z0-9._+/-]; Qt's FluentWinUI3 and
    # designer style assets use `@2x`/`@3x` scale suffixes.  They are cosmetic
    # raster chrome for the non-default waffle panel family and for Designer
    # previews, so they are omitted and counted rather than renamed (renaming
    # breaks Qt's scale-variant lookup convention).
    dropped = 0
    for dirpath, dirnames, filenames in os.walk(os.path.join(tree, "lib/qt6/qml")):
        for name in dirnames + filenames:
            if "@" not in name:
                continue
            p = os.path.join(dirpath, name)
            if os.path.isdir(p):
                shutil.rmtree(p)
                dirnames.remove(name)
            else:
                os.unlink(p)
            dropped += 1
    out(f"  qt-qml: omitted {dropped} @-suffixed style assets (path grammar)")
    for rel in QT_QML_REQUIRED:
        p = os.path.join(tree, "lib/qt6/qml", rel, "qmldir")
        if not os.path.exists(p):
            fail(f"packaged QML module {rel} has no qmldir")


# ---------------------------------------------------------------------------
# QuickShell binary + QML modules
# ---------------------------------------------------------------------------

def qs_binary() -> str:
    exe = os.path.join(QS_BUILD, "src", "quickshell")
    if not os.path.exists(exe):
        fail(f"missing {exe}; run tests/desktop/quickshell/build.sh")
    return exe


def stage_quickshell(tree: str) -> None:
    exe = qs_binary()
    # The binary's whole DT_NEEDED closure (Qt plus jemalloc, PipeWire, PAM,
    # Polkit, libgbm, wayland-client, xkbcommon, ...) is part of the Qt
    # runtime packages; collect it before those packages are emitted.
    collect_runtime(exe)
    copy_into(tree, exe, "bin/quickshell")
    mods = os.path.join(QS_BUILD, "qml_modules")
    if not os.path.isdir(mods):
        fail(f"missing QML module output {mods}")
    copy_into(tree, mods, "lib/qt6/qml")
    cfg = os.path.join(ROOT, "system", "quickshell", "endpoint")
    if not os.path.isdir(cfg):
        fail(f"missing endpoint config {cfg}")
    copy_into(tree, cfg, "share/quickshell/endpoint")
    copy_into(tree, os.path.join(ROOT, "system", "quickshell",
                                 "quickshell.desktop"),
              "share/applications/quickshell.desktop")


def stage_end4(tree: str) -> None:
    """The adapted end-4 tree, the KDE shims and the session descriptor."""
    src = os.path.join(ROOT, "system", "end4")
    if not os.path.isdir(src):
        fail(f"missing adapted end-4 tree {src}; run "
             "tests/desktop/end4_adapt.py UPSTREAM_CHECKOUT")
    copy_into(tree, os.path.join(src, "quickshell", "ii"),
              "share/quickshell/ii")
    copy_into(tree, os.path.join(src, "hypr"), "etc/hypr")
    copy_into(tree, os.path.join(src, "matugen"), "etc/xdg/matugen")
    copy_into(tree, os.path.join(src, "fontconfig"), "etc/fonts/conf.d")
    copy_into(tree, os.path.join(src, "icons"), "share/icons/hicolor")
    copy_into(tree, os.path.join(src, "LICENSE"),
              "share/licenses/end4-dots/LICENSE")
    # QuickShell uses `qs:...` for its own imports and the config root for
    # `qs.modules...`; the tree is installed whole, so no symlink is needed.
    shims = os.path.join(ROOT, "system", "quickshell", "qml-shims")
    if os.path.isdir(shims):
        copy_into(tree, shims, "lib/qt6/qml")
    # The display manager and ferrum-session scan /usr/share/wayland-sessions
    # (and its /disk mirror); a descriptor under share/wayland-sessions is
    # invisible to SDDM and the session chooser.
    copy_into(tree, os.path.join(ROOT, "system", "sessions",
                                 "wayland-sessions", "end4.desktop"),
              "usr/share/wayland-sessions/end4.desktop")
    # end-4 uses the Quickshell IPC socket and per-user dirs; the launcher
    # wrapper makes the pinned config path explicit and finds `qs` on PATH.
    wrapper = os.path.join(ROOT, "system", "quickshell", "end4-session.sh")
    copy_into(tree, wrapper, "bin/end4-session")
    os.chmod(os.path.join(tree, "bin/end4-session"), 0o755)


# ---------------------------------------------------------------------------
# Package assembly
# ---------------------------------------------------------------------------

def is_qt_runtime(rel: str) -> bool:
    base = os.path.basename(rel)
    return (base.startswith("libQt6") or base.startswith("libicu")
            or base == "ld-linux-x86-64.so.2")


def package_qt_runtime(out_dir: str, stage_root: str) -> list[str]:
    """Emit the Qt libraries and the non-Qt shared closure.

    The Qt package keeps the Qt/ICU tree; the second package carries the
    system libraries QuickShell and Qt dlopen/link against (jemalloc,
    PipeWire, PAM, Polkit, libgbm, wayland/xkb/xcb, glib, ...).  Both are
    required at runtime, and splitting them keeps each entry and total
    inside the `.fpkg` v2 bounds.
    """
    items = sorted(RUNTIME.items())
    if not items:
        fail("Qt runtime closure is empty")
    groups: dict[str, list[tuple[str, str]]] = {"qt": [], "system": []}
    for rel, src in items:
        groups["qt" if is_qt_runtime(rel) else "system"].append((rel, src))
    names: list[str] = []
    for suffix, group in (("qt6-runtime", groups["qt"]),
                          ("system-runtime", groups["system"])):
        if not group:
            continue
        name = f"ferrum-{suffix}"
        version = "6.9.3" if suffix.startswith("qt6") else "1.0.0"
        stage = make_stage(stage_root, name)
        total = 0
        for rel, src in group:
            # The base FerrumOS image already owns the native libpam.so.0
            # (and native pam modules) at /lib/libpam.so.0.  QuickShell links
            # the host (glibc) libpam ABI, so keep that copy in a private
            # directory that end4-session.sh prepends to LD_LIBRARY_PATH
            # instead of clobbering the native PAM stack.
            dst = "lib/host/libpam.so.0" if rel == "lib/libpam.so.0" else rel
            copy_into(stage, src, dst)
            total += os.path.getsize(src)
        if suffix.startswith("qt6"):
            # Plugins belong to the Qt package (their library closure is
            # already in RUNTIME); copying them here keeps them in the
            # emitted payload.
            for rel, src in sorted(PLUGINS.items()):
                copy_into(stage, src, rel)
                total += os.path.getsize(src)
            with open(os.path.join(stage, "lib", "qt.conf"), "w",
                      encoding="utf-8") as f:
                f.write("[Paths]\nPrefix=/disk\nPlugins=lib/qt6/plugins\n"
                        "Qml=lib/qt6/qml\nImports=lib/qt6/qml\n")
        desc = ("FerrumOS Qt 6.9.3 runtime closure (Core/Gui/Qml/Quick/"
                "Wayland/DBus/Network/Svg/ShaderTools/ICU)"
                if suffix.startswith("qt6") else
                "Native shared-library closure the Qt/QuickShell runtime "
                "links and dlopens (jemalloc, PipeWire, PAM, Polkit, "
                "libgbm, wayland, xkb, xcb, glib)")
        write_manifest(stage, name, version, desc)
        out(f"  {name}: {len(group)} files, {total // (1024 * 1024)} MiB")
        names.append(name)
        emit(out_dir, stage, name, version)
    return names


def build_packages(out_dir: str, stage_root: str) -> list[str]:
    if not os.path.isdir(QT_PREFIX):
        fail(f"Qt prefix {QT_PREFIX} is missing; run "
             "tests/desktop/quickshell/build.sh")
    os.makedirs(out_dir, exist_ok=True)
    os.makedirs(stage_root, exist_ok=True)
    RUNTIME.clear()
    PLUGINS.clear()
    emitted: list[str] = []

    qt_stage = make_stage(stage_root, "ferrum-qt6-runtime")
    stage_qt_runtime(qt_stage)
    qs_stage = make_stage(stage_root, "ferrum-quickshell")
    stage_quickshell(qs_stage)
    shutil.rmtree(qt_stage)
    qt_names = package_qt_runtime(out_dir, stage_root)

    qml_stage = make_stage(stage_root, "ferrum-qt6-qml")
    stage_qt_qml(qml_stage)
    write_manifest(qml_stage, "ferrum-qt6-qml", "6.9.3",
                   "Qt 6.9.3 QML importer tree (Quick/Controls/Effects/"
                   "5Compat/Positioning)")
    emitted.append("ferrum-qt6-qml")
    emit(out_dir, qml_stage, "ferrum-qt6-qml", "6.9.3")

    # The QuickShell binary links the Qt runtime; its QML modules also
    # import the Qt QML tree, so both runtime packages are dependencies.
    write_manifest(qs_stage, "ferrum-quickshell", QS_VERSION,
                   "QuickShell 0.3.2 QtQuick Wayland shell + endpoint panel",
                   depends=["ferrum-qt6-runtime", "ferrum-system-runtime",
                            "ferrum-qt6-qml"])
    emitted.append("ferrum-quickshell")
    emit(out_dir, qs_stage, "ferrum-quickshell", QS_VERSION)

    end4_stage = make_stage(stage_root, "ferrum-end4-dots")
    stage_end4(end4_stage)
    write_manifest(end4_stage, "ferrum-end4-dots", END4_VERSION,
                   "end-4/dots-hyprland illogical-impulse config tree, "
                   "matugen, Hyprland config and session descriptor "
                   "(adapted to FerrumOS paths)",
                   depends=["ferrum-quickshell"])
    emitted.append("ferrum-end4-dots")
    emit(out_dir, end4_stage, "ferrum-end4-dots", END4_VERSION)
    return emitted


# ---------------------------------------------------------------------------
# Verify
# ---------------------------------------------------------------------------

def verify(out_dir: str) -> int:
    """Re-read each emitted .fpkg with the guest parser's rules."""
    fpkg_files = sorted(glob.glob(os.path.join(out_dir, "*.fpkg")))
    if not fpkg_files:
        fail(f"no .fpkg files under {out_dir}")
    rc = 0
    total = 0
    for path in fpkg_files:
        r = subprocess.run([sys.executable, MKPKG, "--verify", path],
                           capture_output=True, text=True)
        status = "OK" if r.returncode == 0 else "FAIL"
        if r.returncode != 0:
            rc = 1
        total += os.path.getsize(path)
        out(f"  {status} {os.path.basename(path)} "
            f"{os.path.getsize(path)} bytes sha256={sha256_file(path)}")
        if r.returncode != 0:
            out(r.stdout[-2000:] + r.stderr[-2000:])
    out(f"  {len(fpkg_files)} packages, {total // (1024 * 1024)} MiB")
    return rc


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--out", default=os.path.join(BUILD, "quickshell-packages"))
    ap.add_argument("--stage-root", default=os.path.join(BUILD, "qs-stage"))
    ap.add_argument("--verify", default=None,
                    help="verify an existing package directory instead")
    args = ap.parse_args()
    if args.verify:
        return verify(args.verify)
    pkgs = build_packages(args.out, args.stage_root)
    for p in pkgs:
        out(f"  package {p}")
    return verify(args.out)


if __name__ == "__main__":
    sys.exit(main())
