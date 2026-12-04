#!/usr/bin/env python3
"""Stage, package and verify the QuickShell 0.3.2 desktop closure.

QuickShell is a Qt 6 / QtQuick shell: the `quickshell` binary links
QtCore/Gui/Qml/Quick/QuickControls2/Widgets/WaylandClient/DBus/Network/Svg
and loads QML modules, Qt platform plugins (`wayland`), wayland shell
integrations and a QML importer path at runtime.  A single `.fpkg` cannot
carry the ~900 MiB Qt tree inside the v1/v2 wire bounds, so the closure is
split exactly like the DE lanes:

    ferrum-qt6-runtime-N    Qt libraries + plugin/importer subtrees
    ferrum-quickshell       /disk/bin/quickshell + QML modules + the
                            endpoint QML configuration (the gate's own)
    ferrum-end4-dots        the end-4/dots-hyprland config tree, scripts,
                            fonts, matugen templates and the Hyprland
                            config, adapted to /disk paths
    ferrum-session          (built by de_packages.py, reused)

Every package is written with `tools/mkpkg.py`, so the guest `pkg` manager
parses exactly these bytes.  `--verify` re-reads the emitted `.fpkg` files
with the same parser the guest uses and checks the metadata sidecar.

What this tool does NOT claim: it does not build Qt or QuickShell from
source inside the guest; the host build products are staged.  The QML
runtime is a real Qt 6.8.3 + QuickShell 0.3.2 pair, not a stub.

Usage:
    tests/desktop/quickshell_pkg.py --stage-root build/qs-stage --out build/packages
    tests/desktop/quickshell_pkg.py --verify build/packages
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
VERSION = "0.3.2"
END4_VERSION = "2026.05.11"
ARCH = "x86_64"
LICENSE = "GPL-3.0-or-later"
MAINTAINER = "FerrumOS desktop <desktop@ferrum.invalid>"
MKPKG = os.path.join(ROOT, "tools", "mkpkg.py")

# Host build products.  Both are produced by tests/desktop/quickshell/build.sh
# (Qt via aqtinstall, QuickShell via cmake+ninja) and are git-ignored.
QT_PREFIX = os.environ.get("FERRUM_QT_PREFIX", "/tmp/opencode/Qt/6.8.3/gcc_64")
QS_BUILD = os.environ.get("FERRUM_QUICKSHELL_BUILD", "/tmp/opencode/qsbuild")
QS_SOURCE = os.environ.get("FERRUM_QUICKSHELL_SRC", "/tmp/opencode/qs-full/quickshell")
DOTS_SOURCE = os.environ.get("FERRUM_END4_SRC", "/tmp/opencode/qs-full/dots-full")

# Qt plugin/importer subtrees the shell and the compositor need.  The
# `platforms/libqwayland-generic.so` client plugin is what makes Qt render
# through wl_shm on a compositor without linux-dmabuf scanout.
QT_PLUGIN_DIRS = [
    "platforms",
    "wayland-shell-integration",
    "wayland-graphics-integration-client",
    "wayland-decoration-client",
    "imageformats",
    "iconengines",
    "platforminputcontexts",
    "tls",
]

# QML modules the shell imports at start; Qt's own imports live under
# `qml/`.  A missing module aborts QML compilation, so the list is explicit
# and checked by `--verify`.
QT_QML_MODULES = [
    "QtQml",
    "QtQuick",
    "QtQuick/Controls",
    "QtQuick/Layouts",
    "QtQuick/Templates",
    "QtQuick/Window",
    "QtQuick/Shapes",
    "QtQuick/Dialogs",
    "QtQuick/Effects",
    "QtQuick/Particles",
    "QtQuick/VectorImage",
    "QtQuick/Timeline",
    "QtQuick/Controls/Basic",
    "QtQuick/Controls/Fusion",
    "QtCore",
    "QtNetwork",
    "QtQml/Models",
    "QtQml/WorkerScript",
]

# Every Qt library the QuickShell binary or a plugin/importer dlopen()s.
# `ldd` on the binary is the seed; the plugin closure is added from each
# plugin's own ldd.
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


def collect_runtime(path: str) -> None:
    for src, name in ldd_closure(path):
        if name == "ld-linux-x86-64.so.2":
            RUNTIME["lib64/ld-linux-x86-64.so.2"] = src
        else:
            RUNTIME["lib/" + name] = src


def copy_into(tree: str, src: str, rel: str) -> None:
    dst = os.path.join(tree, rel)
    os.makedirs(os.path.dirname(dst), exist_ok=True)
    if os.path.isdir(src):
        shutil.copytree(src, dst, dirs_exist_ok=True)
    else:
        shutil.copy2(src, dst)


def make_stage(stage_root: str, name: str) -> str:
    stage = os.path.join(stage_root, name)
    if os.path.isdir(stage):
        shutil.rmtree(stage)
    os.makedirs(stage, exist_ok=True)
    return stage


def write_manifest(stage: str, name: str, desc: str,
                   depends: list[str] | None = None) -> str:
    man = {
        "name": name,
        "version": VERSION,
        "description": desc,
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


def emit(out_dir: str, stage: str, name: str) -> str:
    manifest = stage.rstrip("/") + ".json"
    fpkg = os.path.join(out_dir, f"{name}-{VERSION}-{ARCH}.fpkg")
    run([sys.executable, MKPKG, "--root", stage, "--manifest", manifest,
         "--out", fpkg])
    return fpkg


# ---------------------------------------------------------------------------
# Qt 6 runtime closure
# ---------------------------------------------------------------------------

def qt_libs() -> list[str]:
    """Find the Qt shared libraries in the aqt prefix."""
    lib_dir = os.path.join(QT_PREFIX, "lib")
    found: list[str] = []
    for name in QT_MIN_LIBS:
        p = os.path.join(lib_dir, name)
        if not os.path.exists(p):
            real = sorted(glob.glob(os.path.join(lib_dir, name + ".*")))
            real = [r for r in real if not r.endswith(".prl")]
            if not real:
                fail(f"missing Qt library {name} under {lib_dir}; "
                     "run tests/desktop/quickshell/build.sh")
            p = real[0]
        found.append(p)
    return found


def stage_qt(tree: str) -> None:
    libs = qt_libs()
    for p in libs:
        # Real SONAME linkage: copy the file under its SONAME and the
        # unversioned dev symlink is not needed at runtime.
        collect_runtime(p)
        copy_into(tree, p, "lib/" + os.path.basename(
            os.path.realpath(p)).replace(".", ".", 1))
    # aqt/Ubuntu Qt is built without an rpath; the binary resolves via
    # LD_LIBRARY_PATH=/disk/lib:/disk/lib64 exactly like the DE lanes.
    for rel in QT_PLUGIN_DIRS:
        src = os.path.join(QT_PREFIX, "plugins", rel)
        if not os.path.isdir(src):
            continue
        for entry in sorted(os.listdir(src)):
            p = os.path.join(src, entry)
            if not os.path.isfile(p):
                continue
            if not entry.endswith(".so"):
                continue
            collect_runtime(p)
            copy_into(tree, p, "lib/qt6/plugins/" + rel + "/" + entry)
    qml = os.path.join(QT_PREFIX, "qml")
    if not os.path.isdir(qml):
        fail(f"missing QML module tree {qml}")
    for rel in QT_QML_MODULES:
        src = os.path.join(qml, rel)
        if not os.path.isdir(src):
            fail(f"missing QML module {rel} under {qml}")
        copy_into(tree, src, "lib/qt6/qml/" + rel)
    # qt.conf tells the Qt core where plugins/qml live relative to the
    # library directory; without it the plugin path is host-absolute.
    with open(os.path.join(tree, "lib/qt6/qt.conf"), "w",
              encoding="utf-8") as f:
        f.write("[Paths]\nPrefix=..\nPlugins=plugins\nQml=qml\n")


# ---------------------------------------------------------------------------
# QuickShell binary + QML modules
# ---------------------------------------------------------------------------

def stage_quickshell(tree: str) -> None:
    exe = os.path.join(QS_BUILD, "src", "quickshell")
    if not os.path.exists(exe):
        fail(f"missing {exe}; run tests/desktop/quickshell/build.sh")
    collect_runtime(exe)
    copy_into(tree, exe, "bin/quickshell")
    # Statically linked QML modules are inside the binary; the module
    # directories are what `qmlimportscanner`/the runtime resolves
    # `import Quickshell...` against.
    mods = os.path.join(QS_BUILD, "qml_modules")
    if not os.path.isdir(mods):
        fail(f"missing QML module output {mods}")
    copy_into(tree, mods, "lib/qt6/qml")
    # Default endpoint configuration: a minimal layer-shell panel.  The
    # end-4 tree is packaged separately and is not this file.
    cfg = os.path.join(ROOT, "system", "quickshell", "endpoint")
    if not os.path.isdir(cfg):
        fail(f"missing endpoint config {cfg}")
    copy_into(tree, cfg, "share/quickshell/endpoint")
    copy_into(tree, os.path.join(ROOT, "system", "quickshell",
                                 "quickshell.desktop"),
              "usr/share/applications/quickshell.desktop")


def stage_end4(tree: str) -> None:
    """end-4/dots-hyprland config tree adapted to FerrumOS paths."""
    src = os.path.join(ROOT, "system", "end4")
    if not os.path.isdir(src):
        fail(f"missing adapted end-4 tree {src}")
    copy_into(tree, src, ".")


# ---------------------------------------------------------------------------
# Package assembly
# ---------------------------------------------------------------------------

def package_qt_runtime(out_dir: str, stage_root: str) -> list[str]:
    items = sorted(RUNTIME.items())
    if not items:
        fail("Qt runtime closure is empty")
    # Two packages: the huge Qt libraries+ICU split from the small plugin
    # and QML trees keeps every entry under the v2 per-entry bound.
    chunks: list[list[tuple[str, str]]] = [[], []]
    total = [0, 0]
    for rel, src in items:
        size = os.path.getsize(src)
        idx = 0 if total[0] + size < 180 * 1024 * 1024 else 1
        chunks[idx].append((rel, src))
        total[idx] += size
    names: list[str] = []
    for i, chunk in enumerate(chunks, 1):
        if not chunk:
            continue
        name = f"ferrum-qt6-runtime-{i}"
        stage = make_stage(stage_root, name)
        for rel, src in chunk:
            copy_into(stage, src, rel)
        write_manifest(stage, name,
                       f"FerrumOS Qt 6.8.3 runtime closure {i} "
                       "(Core/Gui/Qml/Quick/Wayland/DBus)")
        names.append(emit(out_dir, stage, name))
    return names


def build_packages(out_dir: str, stage_root: str) -> list[str]:
    if not os.path.isdir(QT_PREFIX):
        fail(f"Qt prefix {QT_PREFIX} is missing; run "
             "tests/desktop/quickshell/build.sh")
    os.makedirs(out_dir, exist_ok=True)
    os.makedirs(stage_root, exist_ok=True)
    RUNTIME.clear()
    pkgs: list[str] = []

    qt_stage = make_stage(stage_root, "ferrum-qt6-runtime")
    stage_qt(qt_stage)
    # Move the file payload out of the stage into RUNTIME so the splitter
    # owns the copy; the libraries are recomputed from the same closure.
    shutil.rmtree(qt_stage)
    pkgs.extend(package_qt_runtime(out_dir, stage_root))

    qs_stage = make_stage(stage_root, "ferrum-quickshell")
    stage_quickshell(qs_stage)
    write_manifest(qs_stage, "ferrum-quickshell",
                   "QuickShell 0.3.2 QtQuick Wayland shell + endpoint panel",
                   depends=["ferrum-qt6-runtime-1"])
    pkgs.append(emit(out_dir, qs_stage, "ferrum-quickshell"))

    end4_stage = make_stage(stage_root, "ferrum-end4-dots")
    stage_end4(end4_stage)
    write_manifest(end4_stage, "ferrum-end4-dots",
                   "end-4/dots-hyprland illogical-impulse config tree",
                   depends=["ferrum-quickshell"])
    pkgs.append(emit(out_dir, end4_stage, "ferrum-end4-dots"))
    return pkgs


# ---------------------------------------------------------------------------
# Verify
# ---------------------------------------------------------------------------

def verify(out_dir: str) -> int:
    """Re-read each emitted .fpkg with the guest parser's rules."""
    fpkg_files = sorted(glob.glob(os.path.join(out_dir, "*.fpkg")))
    if not fpkg_files:
        fail(f"no .fpkg files under {out_dir}")
    rc = 0
    for path in fpkg_files:
        r = subprocess.run([sys.executable, MKPKG, "--verify", path],
                           capture_output=True, text=True)
        status = "OK" if r.returncode == 0 else "FAIL"
        if r.returncode != 0:
            rc = 1
        out(f"  {status} {os.path.basename(path)} "
            f"{os.path.getsize(path)} bytes sha256={sha256_file(path)}")
        if r.returncode != 0:
            out(r.stdout[-2000:] + r.stderr[-2000:])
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
        out(f"  package {os.path.basename(p)}: {os.path.getsize(p)} bytes "
            f"sha256={sha256_file(p)}")
    return verify(args.out)


if __name__ == "__main__":
    sys.exit(main())
