#!/usr/bin/env python3
"""Build the FerrumOS desktop/session .fpkg repository.

Packages are staged from the worktree's native binaries plus the host's real
third-party ELF closures (Sway/wlroots and GTK3).  Shared runtime libraries
live in two `ferrum-de-runtime-*` packages so Sway and the GTK session do not
own the same file twice; the guest `pkg` manager installs dependencies by
name from /disk/var/lib/pkg/repo.

Usage:
    tests/desktop/de_packages.py [--out build/packages]
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
BUILD = os.path.join(ROOT, "build")
VERSION = "0.1.1"
GNOME_VERSION = "46.2"
ARCH = "x86_64"
LICENSE = "MIT"
MAINTAINER = "FerrumOS desktop <desktop@ferrum.invalid>"

# rel path -> host path; populated from every staged binary closure and the
# curated xkb-data set, then split into two runtime packages.
RUNTIME: dict[str, str] = {}
# Hyprland's own closure: installed by ferrum-hyprland-runtime-*, separate from
# the Sway/GTK runtime so the two compositors do not own the same files twice.
HYPR_RUNTIME: dict[str, str] = {}
HYPR_PREFIX = os.path.join(BUILD, "hyprland-root")
MESA = os.path.join(BUILD, "mesa-host")
# The Mesa softpipe closure is staged into the test image (v1 packages cap one
# entry at 8 MiB and libgallium is ~42 MiB), so the Hyprland runtime package
# must not own those paths.
MESA_PREFIXES = (
    "lib/libEGL", "lib/libGLES", "lib/libgbm", "lib/libgallium",
    "lib/libLLVM", "lib/dri/", "lib/gbm/", "share/glvnd/",
)

SWAY_SESSION = os.path.join(BUILD, "sway-session")
SWAY_SESSION_SRC = os.path.join(ROOT, "tests/desktop/sway_session.c")
SWAYBG = "/usr/bin/swaybg"
SWAYBG_WALLPAPER = "/usr/share/backgrounds/sway/Sway_Wallpaper_Blue_1366x768.png"
SWAYBG_COPYRIGHT = "/usr/share/doc/swaybg/copyright"
SWAY_BACKGROUNDS_COPYRIGHT = "/usr/share/doc/sway-backgrounds/copyright"

XKB_FILES = [
    "rules/evdev",
    "keycodes/evdev", "keycodes/aliases", "keycodes/xfree86",
    "types/basic", "types/caps", "types/complete", "types/extra",
    "types/iso9995", "types/level5", "types/mousekeys", "types/numpad",
    "types/pc",
    "compat/basic", "compat/complete", "compat/iso9995", "compat/level5",
    "compat/misc", "compat/pc", "compat/ledcaps", "compat/lednum",
    "compat/ledscroll", "compat/olpc", "compat/accessx", "compat/xtest",
    "compat/mousekeys", "compat/xfree86", "compat/caps",
    "symbols/altwin", "symbols/capslock", "symbols/compose", "symbols/ctrl",
    "symbols/eurosign", "symbols/group", "symbols/inet", "symbols/keypad",
    "symbols/kpdl", "symbols/latin", "symbols/level3", "symbols/nbsp",
    "symbols/pc", "symbols/shift", "symbols/srvr_ctrl", "symbols/us",
]


def stage_package_closure(out_dir: str, roots: list[str],
                          packages_dir: str | None = None) -> list[str]:
    """Stage only a package dependency closure into a local repo directory.

    The shared ``build/packages`` repository also holds the ~244 MiB GNOME
    package.  Staging every file into the 384 MiB FFS2 used by the DM gates
    leaves no room for the actual install (observed as
    ``pkg: insufficient free space``).  Filter the index and copy only the
    requested roots plus their transitive dependencies, preserving each
    package's sidecar and the original metadata.
    """
    packages_dir = packages_dir or os.path.join(BUILD, "packages")
    with open(os.path.join(packages_dir, "index.json"), encoding="utf-8") as f:
        index = json.load(f)
    by_name = {p["name"]: p for p in index.get("packages", [])}
    wanted: set[str] = set()

    def visit(name: str) -> None:
        if name in wanted:
            return
        if name not in by_name:
            raise SystemExit(f"package closure root missing from index: {name}")
        wanted.add(name)
        for dep in by_name[name].get("depends", []):
            visit(dep)

    for root in roots:
        visit(root)

    os.makedirs(out_dir, exist_ok=True)
    for name in sorted(wanted):
        pkg = by_name[name]
        fn = pkg["filename"]
        for suffix in ("", ".meta.json"):
            src = os.path.join(packages_dir, fn + suffix)
            if os.path.exists(src):
                shutil.copy2(src, os.path.join(out_dir, fn + suffix))
    closure = [by_name[name] for name in sorted(wanted)]
    filtered = dict(index)
    filtered["packages"] = closure
    with open(os.path.join(out_dir, "index.json"), "w", encoding="utf-8") as f:
        json.dump(filtered, f, indent=2, sort_keys=True)
        f.write("\n")
    return [p["filename"] for p in closure]


def run(cmd: list[str], **kw) -> subprocess.CompletedProcess:
    r = subprocess.run(cmd, capture_output=True, text=True, **kw)
    if r.returncode != 0:
        raise SystemExit("command failed: %s\n%s\n%s" %
                         (" ".join(cmd), r.stdout[-4000:], r.stderr[-4000:]))
    return r


def runtime_deps(path: str) -> list[tuple[str, str]]:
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
            if name.strip() == "linux-vdso.so.1" or not src:
                continue
            deps.append((os.path.realpath(src), "lib/" + name.strip()))
        elif line.startswith("/") and "ld-linux" in line:
            deps.append((os.path.realpath(line.split(" (", 1)[0].strip()),
                         "lib64/ld-linux-x86-64.so.2"))
    return deps


def collect_runtime(path: str) -> None:
    for src, rel in runtime_deps(path):
        RUNTIME[rel] = src


def copy_into(tree: str, src: str, rel: str) -> None:
    dst = os.path.join(tree, rel)
    os.makedirs(os.path.dirname(dst), exist_ok=True)
    if os.path.isdir(src):
        shutil.copytree(src, dst, dirs_exist_ok=True)
    else:
        shutil.copy2(src, dst)


def add_binary(tree: str, src: str, rel: str, *, libs: bool = True) -> None:
    copy_into(tree, src, rel)
    if libs:
        collect_runtime(src)


def collect_xkb() -> None:
    """Add the minimal xkb-data closure that compiles us/pc105."""
    xkb = "/usr/share/X11/xkb"
    for rel in XKB_FILES:
        src = os.path.join(xkb, rel)
        if not os.path.exists(src):
            raise SystemExit("host xkb-data is missing " + src)
        RUNTIME["share/X11/xkb/" + rel] = src
    # Xwayland's -xkbdir keymap.  This is the same min.xkb the X11 and GNOME
    # lanes prove; ferrum-gnome excludes its own copy and relies on this file.
    keymap = os.path.join(ROOT, "tests/x11/min.xkb")
    RUNTIME["share/xkb/us.xkb"] = keymap


def collect_gtk_support() -> None:
    schemas = "/usr/share/glib-2.0/schemas/gschemas.compiled"
    if os.path.exists(schemas):
        RUNTIME["share/glib-2.0/schemas/gschemas.compiled"] = schemas
    # GIO's content-type detection needs shared-mime-info's compiled cache;
    # without it gdk-pixbuf reports "Couldn't recognize the image file
    # format" even for a valid PNG (swaybg's wallpaper).  The session
    # launcher puts /disk/share on XDG_DATA_DIRS.
    mime = "/usr/share/mime/mime.cache"
    if not os.path.exists(mime):
        raise SystemExit("host shared-mime-info cache is missing: " + mime)
    RUNTIME["share/mime/mime.cache"] = mime
    mime_copyright = "/usr/share/doc/shared-mime-info/copyright"
    if not os.path.exists(mime_copyright):
        raise SystemExit("shared-mime-info copyright is missing")
    RUNTIME["share/licenses/shared-mime-info/copyright"] = mime_copyright


def patched_runtime_libc() -> str:
    """The shared glibc with the one-site popen()/system() shell patch.

    Xwayland and glibc exec the literal `/bin/sh`; the initrd's `/bin/sh` is
    the FerrumOS native shell, so both literals point at `/tmp/sh`, which the
    session launchers fill from the packaged dash.  The GNOME package and the
    KDE package both reuse this file; a second copy would diverge.
    """
    from gnome_pkg import patched_libc
    return patched_libc()


def collect_hypr_runtime(path: str) -> None:
    """Add Hyprland's ldd closure, minus DE-runtime and Mesa-owned files."""
    env = dict(os.environ)
    env["LD_LIBRARY_PATH"] = os.path.join(HYPR_PREFIX, "lib") + ":" + env.get("LD_LIBRARY_PATH", "")
    r = subprocess.run(["ldd", path], capture_output=True, text=True, env=env)
    if r.returncode != 0:
        raise SystemExit(f"ldd {path}: {r.stderr}")
    for line in r.stdout.splitlines():
        line = line.strip()
        if "=>" not in line:
            continue
        name, rest = line.split("=>", 1)
        dep = rest.strip().split(" (", 1)[0].strip()
        name = name.strip()
        if name == "linux-vdso.so.1" or not dep or "not found" in rest:
            continue
        rel = "lib/" + name
        if rel in RUNTIME or rel in HYPR_RUNTIME:
            continue
        if any(rel.startswith(p) for p in MESA_PREFIXES):
            continue
        HYPR_RUNTIME[rel] = os.path.realpath(dep)


def package_hyprland_runtime(out: str, stage_root: str) -> list[str]:
    items = sorted(HYPR_RUNTIME.items())
    if not items:
        raise SystemExit("Hyprland runtime closure is empty")
    chunks: list[list[tuple[str, str]]] = [[]]
    total = [0]
    for rel, src in items:
        size = os.path.getsize(src)
        idx = len(chunks) - 1
        if len(chunks[idx]) >= 110 or total[idx] + size >= 30 * 1024 * 1024:
            chunks.append([])
            total.append(0)
            idx += 1
        chunks[idx].append((rel, src))
        total[idx] += size
    names = []
    for i, chunk in enumerate(chunks, 1):
        if not chunk:
            continue
        name = f"ferrum-hyprland-runtime-{i}"
        stage = make_stage(stage_root, name)
        for rel, src in chunk:
            copy_into(stage, src, rel)
        write_manifest(stage, name,
                       f"Hyprland 0.42 runtime closure {i} "
                       "(Aquamarine/hyprutils/hyprlang/hyprcursor)")
        emit(out, stage, name)
        names.append(name)
    return names


def package_hyprland(out: str, stage_root: str) -> str:
    hypr = os.path.join(HYPR_PREFIX, "bin", "Hyprland")
    if not os.path.exists(hypr):
        raise SystemExit("Hyprland prefix missing: " + hypr +
                         " (run tests/desktop/hyprland/build.sh)")
    stage = make_stage(stage_root, "ferrum-hyprland")
    add_binary(stage, hypr, "bin/Hyprland", libs=False)
    collect_hypr_runtime(hypr)
    hyprctl = os.path.join(HYPR_PREFIX, "bin", "hyprctl")
    if os.path.exists(hyprctl):
        add_binary(stage, hyprctl, "bin/hyprctl", libs=False)
        collect_hypr_runtime(hyprctl)
    # Native-ABI IPC probe: Hyprland's own state, queryable from the session
    # shell without hyprctl's C++/hyprutils dynamic closure.  Built from
    # user/programs/hyprprobe.rs by the gate's build_components step.
    probe = os.path.join(BUILD, "hyprprobe")
    if os.path.exists(probe):
        add_binary(stage, probe, "bin/hyprprobe", libs=False)
    else:
        raise SystemExit("hyprprobe missing: " + probe +
                         " (run the Hyprland gate build step)")
    # One client per class, all real Wayland clients:
    #   * foot -- a terminal (the Linux-ABI shell is BusyBox sh below);
    #   * de-layer-bar -- a wlr-layer-shell top bar (a compact real bar, not a
    #     waybar closure: waybar's GTKmm/ICU/PipeWire deps are ~51 MiB);
    #   * hypr-session -- the session helper that starts the terminal and bar
    #     and then execs the GTK proof client.
    add_binary(stage, "/usr/bin/foot", "bin/foot")
    copy_into(stage, os.path.join(ROOT, "system/hyprland/foot.ini"),
              "etc/xdg/foot/foot.ini")
    # weston-terminal is the second real terminal emulator: a Cairo/Pango
    # client on xdg-shell.  It shares the GTK fontconfig path, so it is the
    # fallback when foot's fcft startup is too slow under TCG.
    add_binary(stage, "/usr/bin/weston-terminal", "bin/weston-terminal")
    busybox = "/bin/busybox"
    if os.path.exists(busybox):
        add_binary(stage, busybox, "bin/sh", libs=False)
    else:
        raise SystemExit("busybox missing; the session terminal needs a "
                         "Linux-ABI /bin/sh")
    term = os.path.join(BUILD, "de-term")
    if os.path.exists(term):
        add_binary(stage, term, "bin/de-term", libs=False)
    else:
        raise SystemExit("de-term missing: " + term +
                         " (run the Hyprland gate build step)")
    bar = os.path.join(BUILD, "de-layer-bar")
    if os.path.exists(bar):
        add_binary(stage, bar, "bin/de-layer-bar", libs=False)
    else:
        raise SystemExit("de-layer-bar missing: " + bar +
                         " (run the Hyprland gate build step)")
    helper = os.path.join(BUILD, "hypr-session")
    if os.path.exists(helper):
        add_binary(stage, helper, "bin/hypr-session", libs=False)
    else:
        raise SystemExit("hypr-session missing: " + helper +
                         " (run the Hyprland gate build step)")
    # XCursor theme.  weston-terminal and foot load a cursor theme at
    # startup; without one they log "could not load cursor" and never create
    # their surface.  Ship the minimal 208 KiB subset.
    copy_into(stage, os.path.join(ROOT, "system/hyprland/cursors"),
              "share/icons")
    # A UTF-8 locale is part of the session contract: foot calls
    # setlocale(LC_ALL, "") and refuses a non-UTF-8 locale, and the base image
    # ships no locale archive.  C.utf8 is 12 small files (408 KiB).
    locale_dir = "/usr/lib/locale/C.utf8"
    if not os.path.isdir(locale_dir):
        raise SystemExit("host C.utf8 locale missing: " + locale_dir)
    copy_into(stage, locale_dir, "lib/locale/C.utf8")
    copy_into(stage,
              os.path.join(ROOT, "system/hyprland/bar-config.jsonc"),
              "etc/xdg/waybar/config.jsonc")
    copy_into(stage,
              os.path.join(ROOT, "system/hyprland/bar-style.css"),
              "etc/xdg/waybar/style.css")
    share = os.path.join(HYPR_PREFIX, "share", "hyprland")
    if os.path.isdir(share):
        copy_into(stage, share, "share/hyprland")
    copy_into(stage, os.path.join(ROOT, "system/hyprland/hyprland.conf"),
              "etc/hypr/hyprland.conf")
    copy_into(stage,
              os.path.join(ROOT, "system/sessions/wayland-sessions/hyprland.desktop"),
              "usr/share/wayland-sessions/hyprland.desktop")
    hypr_runtime = package_hyprland_runtime(out, stage_root)
    write_manifest(stage, "ferrum-hyprland",
                   "Hyprland 0.42 + Aquamarine nested on the native wl_shm "
                   "compositor (Mesa virgl EGL/GLES2 on virtio-gpu when a "
                   "render node exists, otherwise softpipe; wl_shm readback)",
                   depends=["ferrum-session", "ferrum-gtk-session",
                            "ferrum-de-runtime-1", "ferrum-de-runtime-2"] +
                           hypr_runtime)
    return emit(out, stage, "ferrum-hyprland")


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


def make_stage(stage_root: str, name: str) -> str:
    stage = os.path.join(stage_root, name)
    if os.path.isdir(stage):
        shutil.rmtree(stage)
    os.makedirs(stage, exist_ok=True)
    return stage


def emit(out: str, stage: str, name: str) -> str:
    manifest = stage.rstrip("/") + ".json"
    fpkg = os.path.join(out, f"{name}-{VERSION}-{ARCH}.fpkg")
    run([sys.executable, os.path.join(ROOT, "tools/mkpkg.py"),
         "--root", stage, "--manifest", manifest, "--out", fpkg])
    return fpkg


def package_session(out: str, stage_root: str) -> str:
    stage = make_stage(stage_root, "ferrum-session")
    add_binary(stage, os.path.join(BUILD, "user/session.elf"), "bin/session", libs=False)
    add_binary(stage, os.path.join(BUILD, "diskbin/wayland-native"),
               "bin/wayland-native", libs=False)
    add_binary(stage, os.path.join(BUILD, "de-launch"), "bin/de-launch", libs=False)
    copy_into(stage, os.path.join(ROOT, "system/sessions/wayland-sessions/ferrum.desktop"),
              "usr/share/wayland-sessions/ferrum.desktop")
    write_manifest(stage, "ferrum-session",
                   "Native session launcher, native compositor and .desktop parser")
    return emit(out, stage, "ferrum-session")


def build_sway_session() -> str:
    """Build the static Linux-ABI Sway session/wallpaper helper."""
    if not os.path.exists(SWAY_SESSION_SRC):
        raise SystemExit("missing " + SWAY_SESSION_SRC)
    if (os.path.exists(SWAY_SESSION)
            and os.path.getmtime(SWAY_SESSION) >= os.path.getmtime(SWAY_SESSION_SRC)):
        return SWAY_SESSION
    run(["gcc", "-O2", "-Wall", "-Wextra", "-static", "-no-pie",
         SWAY_SESSION_SRC, "-o", SWAY_SESSION])
    return SWAY_SESSION


def package_sway(out: str, stage_root: str) -> str:
    stage = make_stage(stage_root, "ferrum-sway")
    add_binary(stage, "/usr/bin/sway", "bin/sway")
    if not os.path.exists(SWAYBG):
        raise SystemExit("missing " + SWAYBG + " (Ubuntu: swaybg)")
    if not os.path.exists(SWAYBG_WALLPAPER):
        raise SystemExit("missing " + SWAYBG_WALLPAPER +
                         " (Ubuntu: sway-backgrounds)")
    if not os.path.exists(SWAYBG_COPYRIGHT) or not os.path.exists(SWAY_BACKGROUNDS_COPYRIGHT):
        raise SystemExit("swaybg/sway-backgrounds copyright files are missing")
    add_binary(stage, SWAYBG, "bin/swaybg")
    add_binary(stage, build_sway_session(), "bin/sway-session", libs=False)
    copy_into(stage, SWAYBG_WALLPAPER,
              "share/backgrounds/sway/" + os.path.basename(SWAYBG_WALLPAPER))
    copy_into(stage, SWAYBG_COPYRIGHT, "share/licenses/swaybg/copyright")
    copy_into(stage, SWAY_BACKGROUNDS_COPYRIGHT,
              "share/licenses/sway-backgrounds/copyright")
    copy_into(stage, os.path.join(ROOT, "system/sway/config"), "etc/sway/config")
    copy_into(stage, os.path.join(ROOT, "system/sessions/wayland-sessions/sway.desktop"),
              "usr/share/wayland-sessions/sway.desktop")
    write_manifest(stage, "ferrum-sway",
                   "Sway 1.9 + wlroots 0.17 on the Linux ABI (nested, pixman "
                   "software renderer) with swaybg wallpaper and a GTK3 session "
                   "client",
                   depends=["ferrum-session", "ferrum-de-runtime-1",
                            "ferrum-de-runtime-2", "ferrum-gtk-session"])
    return emit(out, stage, "ferrum-sway")


def package_weston(out: str, stage_root: str) -> str | None:
    weston = os.path.join(BUILD, "weston/weston")
    if not os.path.exists(weston):
        return None
    stage = make_stage(stage_root, "ferrum-weston")
    add_binary(stage, weston, "bin/weston")
    copy_into(stage, os.path.join(ROOT, "system/sessions/wayland-sessions/weston.desktop"),
              "usr/share/wayland-sessions/weston.desktop")
    write_manifest(stage, "ferrum-weston",
                   "Weston 13 on the Linux ABI with the software pixman renderer",
                   depends=["ferrum-session", "ferrum-de-runtime-1",
                            "ferrum-de-runtime-2", "ferrum-gtk-session"])
    return emit(out, stage, "ferrum-weston")


def require_boot_flag(stage: str, flag: str) -> None:
    """Fail the build when the DM selector flag is not where the kernel looks.

    `kernel/src/shell.rs` selects a packaged display manager only when
    `/disk/etc/<name>.enabled` exists.  The flag used to be staged under
    `/etc/ferrum/`, so `pkg install ferrum-sddm` produced a package that could
    never take over the seat.  Check the staged tree so that mismatch cannot
    be reintroduced silently.
    """
    if not os.path.exists(os.path.join(stage, flag)):
        raise SystemExit(
            f"display-manager flag /{flag} missing from the staged package; "
            "kernel/src/shell.rs checks exactly that path")


def package_sddm(out: str, stage_root: str) -> str:
    """Package the SDDM display manager and its Breeze-shaped greeter.

    The payload is the real `/bin/sddm` manager, the `/bin/sddm-greeter`
    theme client, `/etc/sddm.conf`, the `ferrum-breeze` theme directory and
    `/etc/pam.d/ferrum-sddm`.  It depends on the shared session launcher; the
    session itself is selected from the descriptors other packages install.
    """
    stage = make_stage(stage_root, "ferrum-sddm")
    add_binary(stage, os.path.join(BUILD, "diskbin/sddm"), "bin/sddm", libs=False)
    add_binary(stage, os.path.join(BUILD, "diskbin/sddm-greeter"),
               "bin/sddm-greeter", libs=False)
    add_binary(stage, os.path.join(BUILD, "diskbin/dm-auth"),
               "bin/dm-auth", libs=False)
    copy_into(stage, os.path.join(BUILD, "diskbin/dm-auth"), "bin/dm-auth")
    copy_into(stage, os.path.join(ROOT, "system/sddm/sddm.conf"), "etc/sddm.conf")
    for rel in ("metadata.desktop", "theme.conf"):
        copy_into(stage, os.path.join(ROOT, "system/sddm/themes/ferrum-breeze", rel),
                  "usr/share/sddm/themes/ferrum-breeze/" + rel)
    copy_into(stage, os.path.join(ROOT, "tests/pam/pam.d/ferrum-sddm"),
              "etc/pam.d/ferrum-sddm")
    # The display-manager boot flag.  Installing SDDM selects it; a machine
    # can still boot to the serial recovery console by removing the file.
    # `shell.rs` checks `/disk/etc/sddm.enabled`, so the flag must be
    # `/etc/sddm.enabled` (relative to the `/disk` root).  `/etc/ferrum/`
    # holds dhcp/settings state, not boot selectors.
    flag_dir = os.path.join(stage, "etc")
    os.makedirs(flag_dir, exist_ok=True)
    with open(os.path.join(flag_dir, "sddm.enabled"), "w", encoding="ascii") as f:
        f.write("1\n")
    require_boot_flag(stage, "etc/sddm.enabled")
    write_manifest(stage, "ferrum-sddm",
                   "SDDM-compatible display manager with a packaged Breeze-shaped "
                   "greeter on the native Wayland compositor (PAM/logind)",
                   depends=["ferrum-session"])
    return emit(out, stage, "ferrum-sddm")


def package_gdm(out: str, stage_root: str) -> str:
    """Package the GDM-shaped second greeter (native gdm greeter binary).

    This is the GDM *shape*: the same PAM/logind session stack with GDM's
    greeter layout (account avatar row, password entry, session menu).  It is
    not GNOME's Qt-free GDM/gdm-session source and it does not run a Wayland
    compositor of its own.
    """
    stage = make_stage(stage_root, "ferrum-gdm")
    add_binary(stage, os.path.join(BUILD, "diskbin/gdm"), "bin/gdm", libs=False)
    add_binary(stage, os.path.join(BUILD, "diskbin/gdm-greeter"),
               "bin/gdm-greeter", libs=False)
    add_binary(stage, os.path.join(BUILD, "diskbin/dm-auth"),
               "bin/dm-auth", libs=False)
    copy_into(stage, os.path.join(BUILD, "diskbin/dm-auth"), "bin/dm-auth")
    copy_into(stage, os.path.join(ROOT, "system/gdm/gdm.conf"), "etc/gdm/gdm.conf")
    copy_into(stage, os.path.join(ROOT, "tests/pam/pam.d/gdm-password"),
              "etc/pam.d/gdm-password")
    flag_dir = os.path.join(stage, "etc")
    os.makedirs(flag_dir, exist_ok=True)
    with open(os.path.join(flag_dir, "gdm.enabled"), "w", encoding="ascii") as f:
        f.write("1\n")
    require_boot_flag(stage, "etc/gdm.enabled")
    write_manifest(stage, "ferrum-gdm",
                   "GDM-shaped display manager greeter on the native Wayland "
                   "compositor (PAM/logind)",
                   depends=["ferrum-session"])
    return emit(out, stage, "ferrum-gdm")


def package_gtk_session(out: str, stage_root: str) -> str:
    stage = make_stage(stage_root, "ferrum-gtk-session")
    add_binary(stage, os.path.join(BUILD, "de-session-client"), "bin/de-session-client")
    copy_into(stage, os.path.join(ROOT, "system/sessions/wayland-sessions/ferrum-gtk.desktop"),
              "usr/share/wayland-sessions/ferrum-gtk.desktop")
    write_manifest(stage, "ferrum-gtk-session",
                   "Ferrum GTK3 session: top panel, settings dialog and a real GTK3 client",
                   depends=["ferrum-session", "ferrum-de-runtime-1",
                            "ferrum-de-runtime-2"])
    return emit(out, stage, "ferrum-gtk-session")


def package_gnome(out: str, stage_root: str, force: bool) -> str:
    """Build the real GNOME package from the working staging path."""
    gnome = os.path.join(ROOT, "tests/desktop/gnome_pkg.py")
    cmd = [sys.executable, gnome, "--out", out, "--stage", stage_root]
    if force:
        cmd.append("--force")
    run(cmd)
    return os.path.join(out, f"ferrum-gnome-{GNOME_VERSION}-{ARCH}.fpkg")


def package_runtime(out: str, stage_root: str) -> list[str]:
    items = sorted(RUNTIME.items())
    if not items:
        raise SystemExit("runtime closure is empty")
    # Split by both entry count (v1 max 128) and payload (v1 max 32 MiB).
    chunks: list[list[tuple[str, str]]] = [[], []]
    total = [0, 0]
    for rel, src in items:
        size = os.path.getsize(src)
        idx = 0 if (len(chunks[0]) < 70 and total[0] + size < 20 * 1024 * 1024) else 1
        if len(chunks[idx]) >= 120 or total[idx] + size >= 31 * 1024 * 1024:
            idx = 1 - idx
        chunks[idx].append((rel, src))
        total[idx] += size
    names = []
    for i, chunk in enumerate(chunks, 1):
        if not chunk:
            continue
        name = f"ferrum-de-runtime-{i}"
        stage = make_stage(stage_root, name)
        for rel, src in chunk:
            copy_into(stage, src, rel)
        write_manifest(stage, name,
                       f"FerrumOS desktop runtime closure {i} (Wayland/GTK/xkb)")
        names.append(emit(out, stage, name))
    return names


def package_blocker(out: str, stage_root: str, name: str, session_name: str,
                    desc: str, gap: str, depends: list[str] | None = None) -> str:
    stage = make_stage(stage_root, name)
    copy_into(stage, os.path.join(ROOT, "system/sessions/blocked", session_name),
              "usr/share/wayland-sessions/" + session_name)
    doc = os.path.join(stage, "usr/share/doc/ferrum", name + ".txt")
    os.makedirs(os.path.dirname(doc), exist_ok=True)
    with open(doc, "w", encoding="utf-8") as f:
        f.write(gap)
        f.write("\n")
    write_manifest(stage, name, desc, depends=depends)
    return emit(out, stage, name)


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--out", default=os.path.join(BUILD, "packages"))
    ap.add_argument("--stage", default=os.path.join(BUILD, "de-pkg"))
    ap.add_argument("--hyprland", action="store_true",
                    help="stage the real Hyprland/Aquamarine packages")
    ap.add_argument("--gnome", action="store_true",
                    help="also build the real ferrum-gnome package (v2, ~250 MiB)")
    ap.add_argument("--gnome-force", action="store_true",
                    help="rebuild ferrum-gnome even when its manifest matches")
    args = ap.parse_args()
    os.makedirs(args.out, exist_ok=True)
    os.makedirs(args.stage, exist_ok=True)
    # The real ferrum-gnome package and the blocked descriptor are mutually
    # exclusive: both own usr/share/wayland-sessions/gnome.desktop.  Remove
    # the stale alternative so one repository never offers both.
    stale = ("ferrum-gnome-session" if args.gnome else "ferrum-gnome")
    import glob
    for path in glob.glob(os.path.join(args.out, stale + "-*.fpkg")):
        os.unlink(path)
    for path in glob.glob(os.path.join(args.out, stale + "-*.meta.json")):
        os.unlink(path)
    RUNTIME.clear()
    collect_xkb()
    collect_gtk_support()
    sys.path.insert(0, os.path.join(ROOT, "tests", "desktop"))
    from gnome_pkg import patched_libc
    pkgs = []
    pkgs.append(package_session(args.out, args.stage))
    pkgs.append(package_gtk_session(args.out, args.stage))
    pkgs.append(package_sddm(args.out, args.stage))
    if os.path.exists(os.path.join(BUILD, "diskbin/gdm")):
        pkgs.append(package_gdm(args.out, args.stage))
    pkgs.append(package_sway(args.out, args.stage))
    weston = package_weston(args.out, args.stage)
    if weston:
        pkgs.append(weston)
    # Once the Hyprland prefix exists, build the real package even when the
    # caller only asked for --gnome.  A repository is shared by the GNOME,
    # Hyprland and DM gates; replacing the real Hyprland payload with the
    # blocked descriptor made a later `pkg install ferrum-hyprland` install a
    # session that could not start.  The explicit flag remains for builders
    # that want the real package without a GNOME build.
    if args.hyprland or os.path.exists(
            os.path.join(HYPR_PREFIX, "bin", "Hyprland")):
        pkgs.append(package_hyprland(args.out, args.stage))
    else:
        pkgs.append(package_blocker(
            args.out, args.stage, "ferrum-hyprland", "hyprland.desktop",
            "Hyprland session descriptor (blocked: Hyprland/Aquamarine are not ported)",
            "Hyprland is not available on FerrumOS.  Hyprland 0.4x needs "
            "Aquamarine with DRM/GBM/EGL, libinput/udev/seatd/logind, DRM atomic "
            "modesetting and planes, linux-dmabuf, hyprutils/hyprlang/hyprcursor/"
            "hyprgraphics, and Xwayland for X11 clients.  FerrumOS has none of the "
            "GPU/EGL/GBM stack; the native compositor is wl_shm/CPU only.  This "
            "package installs only the honest session descriptor; `session list` "
            "reports it unavailable."))
    # The runtime's glibc carries the same one-site popen()/system() patch as
    # the GNOME image: Xwayland needs /tmp/sh, and ferrum-gnome must not own a
    # second libc.so.6 just to carry that patch.  Re-apply it after *all*
    # add_binary()/collect_runtime() calls (Sway, GTK, and Hyprland's foot/
    # weston-terminal); the last collect would otherwise put the unpatched
    # host libc back into RUNTIME and the GNOME comparison rejects it.
    RUNTIME["lib/libc.so.6"] = patched_runtime_libc()
    pkgs.extend(package_runtime(args.out, args.stage))
    if args.gnome:
        pkgs.append(package_gnome(args.out, args.stage, args.gnome_force))
    else:
        pkgs.append(package_blocker(
            args.out, args.stage, "ferrum-gnome-session", "gnome.desktop",
            "GNOME session descriptor (blocked: GNOME Shell is not ported)",
            "This repository was built without --gnome: the real GNOME Shell "
            "46 runtime is available as the optional ferrum-gnome package "
            "(tests/desktop/gnome_pkg.py).  Without it, Mutter/Clutter with "
            "EGL/GBM and DRM atomic modesetting, gnome-session and D-Bus "
            "session services (gnome-settings-daemon, xdg-desktop-portal-"
            "gnome), GSettings schemas, and PAM/logind handoff are absent.  "
            "`session list` reports this descriptor unavailable.",
            depends=["ferrum-sway"]))
    # The guest pkg reader caps index.json at 1 MiB and skips the per-file
    # 'files' field (it reads every `.fpkg` and its sidecar directly).  A
    # 3500-file GNOME package pushes the per-file index past that bound, so
    # keep the index metadata-only and inside the reader's limit: the current
    # mkpkgindex.py always emits a metadata-only index (`--no-files` was
    # removed when the per-file field became opt-in).
    run([sys.executable, os.path.join(ROOT, "tools/mkpkgindex.py"),
         "--dir", args.out,
         "--out", os.path.join(args.out, "index.json"),
         "--repo-name", "ferrum-de", "--channel", "alpha",
         "--base", "ferrum-0.1.1",
         "--generated", "2026-11-28T00:00:00Z",
         "--strict", "--require-canonical"])
    for p in pkgs:
        print(os.path.basename(p), os.path.getsize(p))
    print("index", os.path.join(args.out, "index.json"))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
