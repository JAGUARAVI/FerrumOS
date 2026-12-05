#!/usr/bin/env python3
"""Build the real `ferrum-gnome` `.fpkg` from the working GNOME staging path.

The package is the same Ubuntu 24.04 GNOME Shell 46.0 / mutter 46.2 / GJS
1.80.2 closure that `gnome_stage.py` boots in `make test-gnome`, installed
under the FerrumOS data partition's `/disk` root and laid out exactly like the
staged image (`/disk/bin`, `/disk/lib`, `/disk/usr/share`, `/disk/share`,
`/disk/etc/fonts`).  `ferrum-session` starts it through `--gnome-session`.

Two things are intentionally different from the raw image:

* files already carried by `ferrum-de-runtime-1`/`-2` are not duplicated.  The
  packages are compared byte-for-byte and a divergence is a hard failure, not
  a silent skip.  This is the "deduplicate" step.
* optional lanes are excluded: no Hyprland closure, no `usr/bin/Xwayland`
  duplicate, no second copy of the XKB tree under `/usr/share/X11/xkb`, and no
  debug probes that the session does not run (`xopen`, `glxprobe`, `xshot`,
  `shmprobe`).

The entry encoding is the `.fpkg` v2 format (same record layout as v1 with
raised count/size bounds); `tools/mkpkg.py --format 2` writes it and the guest
`pkg` accepts it.

Usage:
    tests/desktop/gnome_pkg.py --out build/packages [--stage build/de-pkg]
                               [--runtime-meta DIR] [--force]
"""

from __future__ import annotations

import argparse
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

import gnome_stage  # noqa: E402

VERSION = "46.2"
ARCH = "x86_64"
NAME = "ferrum-gnome"

# The X11 WM and EGL probe are renamed to session-component names.  The
# original names are test fixtures, not desktop commands.
RENAME = {
    "/bin/x11-wm": "/bin/gnome-x11wm",
    "/bin/eglprobe": "/bin/gnome-eglprobe",
}
# Diagnostics that the live session never executes.
DROP = {
    "/usr/bin/Xwayland",   # /bin/Xwayland is the one the launcher execs
    "/bin/xopen",
    "/bin/glxprobe",
    "/bin/xshot",
    "/bin/xpaint",
    "/bin/shmprobe",
    "/bin/hyprland",
    "/bin/hyprctl",
    "/usr/bin/Hyprland",
    "/usr/bin/hyprctl",
    "/usr/bin/gnome-shell",  # only /bin/gnome-shell is used by the launcher
    # The native broker is base-system (the shipped image puts /bin/dbusd in
    # the FFS2 seed) and the base fonts.conf is the untracked file that
    # includes /disk/etc/fonts/conf.d; the package must not own either.
    "/bin/dbusd",
    "/etc/fonts/fonts.conf",
}
# The full XKB tree is staged once at /share/xkb, which is what Xwayland's
# -xkbdir and libxkbcommon's XKB_CONFIG_ROOT use.  /usr/share/X11/xkb was a
# second copy of the same 293 files.
DROP_PREFIXES = ("/usr/share/X11/xkb/",)
# The host session descriptor is replaced by the FerrumOS one.
DROP_SUFFIX = "/usr/share/wayland-sessions/gnome.desktop"

# Ubuntu source packages whose copyright files are collected.  The list is
# the runtime actually staged; a missing copyright file is a hard failure so
# the package cannot ship without its notices.
LICENSE_PACKAGES = [
    "gnome-shell", "gnome-shell-common", "mutter", "mutter-common",
    "libmutter-14-0", "gjs", "libgjs0g", "libglib2.0-0t64",
    "libgtk-3-0t64", "libgtk-4-1", "libmozjs-115-0t64",
    "libgweather-4-0t64", "iso-codes", "adwaita-icon-theme",
    "fonts-dejavu-core", "fonts-cantarell", "libegl-mesa0",
    "libgl1-mesa-dri", "libgbm1", "xwayland", "libx11-6", "libxkbcommon0",
    "xkb-data", "libc6", "fontconfig", "libfontconfig1", "libharfbuzz0b",
    "libpango-1.0-0", "libcairo2", "librsvg2-2", "libgdk-pixbuf-2.0-0",
    "gsettings-desktop-schemas", "libgstreamer1.0-0", "libnm0",
    "libupower-glib3", "libpolkit-gobject-1-0", "libaccountsservice0",
    "libadwaita-1-0", "libjson-glib-1.0-0", "libsoup-3.0-0",
    # gnome-control-center (Settings) and the panel libraries the app-grid
    # tile launches.  The stage only adds the program when the host carries
    # it, so a host without it still builds a valid GNOME package.
    "gnome-control-center", "gnome-control-center-data",
    "libgtop2", "libgoa-1.0-0b", "libgoa-backend-1.0-1",
]

NOTICE = """ferrum-gnome {version} - GNOME Shell 46 runtime for FerrumOS

This package contains an unmodified copy of the Ubuntu 24.04 GNOME Shell 46.0
/ mutter 46.2 / GJS 1.80.2 runtime (with the documented one-site nested X11
frame-result patch), Mesa (`virtio_gpu_dri.so` for virgl plus softpipe),
Xwayland 24.1.6, GTK, GLib, fonts, icons, GSettings schemas, GI typelibs, XKB
data, GWeather/iso-codes data and the FerrumOS session helper `gnome-launch`.

Licenses: the individual components keep their upstream licenses; see
`licenses/<package>.copyright` in this directory.  The packaged set is
distributed under the same licenses as the Ubuntu packages it is built from.
The package itself (metadata and FerrumOS helper programs) is MIT-licensed.

The Mesa DRI driver links a symbol-only `libLLVM.so.20.1` stub generated by
`tests/gpu/stage_mesa.py`.  When a virtio-gpu-gl render node and the staged
`virtio_gpu_dri.so` are present, `gnome-launch` selects Mesa's virgl driver
and Mutter/Cogl reports `renderer=virgl`.  The nested X11 path is proven by
`gnome_test.py --mode nested --gpu require` (EGL red pixel plus non-black
QMP desktop pixels); presentation is GPU render + CPU readback/composite,
not dmabuf scanout.  The package gate's default `--gpu off` lane still
exercises the documented 2D + softpipe fallback, and `--gpu require` selects
the same GPU path as the nested gate instead of claiming black frames.
llvmpipe is not selected as a guest renderer because the LLVM stub is not an
LLVM runtime.

The package also carries the GTK3 `gnome-app` test client and the in-shell
`gnome-desktop.js` automation module (the desktop-use gate drives the shell's
real overview/app grid/window management through them).  `gnome-control-center`
and its panel data are included when the build host carries them.

There is no gnome-session, system bus, gnome-settings-daemon, colord, ibus,
NetworkManager, xdg-desktop-portal, systemd or physical-GPU parity in this
package.  The shell runs nested on the FerrumOS `wl_shm` compositor through
the Linux ABI; this is a development desktop, not a full GNOME OS image.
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


def patched_libc() -> str:
    """Return the shared patched glibc that popen()/system() use.

    Xwayland and glibc exec the literal `/bin/sh`; the initrd's `/bin/sh` is
    the FerrumOS native shell, so both literals point at `/tmp/sh`, which
    `gnome-launch` fills from the packaged dash.  `de_packages.py` installs
    this exact file in `ferrum-de-runtime-*`, so the GNOME package can rely on
    it instead of owning a second, divergent libc.
    """
    src = "/usr/lib/x86_64-linux-gnu/libc.so.6"
    dst = os.path.join(BUILD, "gnome-pkg-libc.so.6")
    if not os.path.exists(dst):
        gnome_stage.patch_shell_literal(src, dst, "libc.so.6 popen", True)
    return dst


def runtime_sources(meta_dir: str | None) -> dict[str, str]:
    """Path -> SHA-256 for every file owned by a declared dependency.

    The metadata sidecars are the authoritative installed file list.  Reading
    them (instead of re-running the closure walk) keeps the comparison exact
    and also catches a shared `bin/wayland-native` from ferrum-session.
    """
    out: dict[str, str] = {}
    if not meta_dir:
        return out
    for name in sorted(os.listdir(meta_dir)):
        if not name.endswith(".meta.json"):
            continue
        with open(os.path.join(meta_dir, name), encoding="utf-8") as f:
            side = json.load(f)
        pkg = side.get("name", "")
        if not (pkg.startswith("ferrum-de-runtime-") or
                pkg in ("ferrum-session",)):
            continue
        for entry in side.get("files", []):
            out[entry["path"]] = entry.get("sha256", "")
    return out


def stage_root(dest: str) -> str:
    if os.path.isdir(dest):
        shutil.rmtree(dest)
    os.makedirs(dest)
    return dest


def write_text(dest: str, rel: str, text: str, mode: int = 0o644) -> None:
    path = os.path.join(dest, rel)
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w", encoding="utf-8") as f:
        f.write(text)
    os.chmod(path, mode)


# Optional packages: their license file is collected when the package is
# present, but a host that does not carry the component does not fail the
# build (the stage omits the component too, and the gate reports it SKIP).
OPTIONAL_LICENSE_PACKAGES = {
    "gnome-control-center", "gnome-control-center-data",
    "libgtop2", "libgoa-1.0-0b", "libgoa-backend-1.0-1",
}


def check_licenses() -> None:
    for pkg in LICENSE_PACKAGES:
        base = f"/usr/share/doc/{pkg}/copyright"
        if not os.path.exists(base) and not os.path.exists(base + ".gz"):
            if pkg in OPTIONAL_LICENSE_PACKAGES:
                continue
            raise SystemExit(f"license file missing for {pkg}: {base}")


def collect_licenses(dest: str) -> int:
    outdir = os.path.join(dest, "usr/share/doc/ferrum-gnome/licenses")
    os.makedirs(outdir, exist_ok=True)
    count = 0
    for pkg in LICENSE_PACKAGES:
        base = f"/usr/share/doc/{pkg}/copyright"
        src = base
        if not os.path.exists(src) and os.path.exists(src + ".gz"):
            src = src + ".gz"
        if not os.path.exists(src):
            if pkg in OPTIONAL_LICENSE_PACKAGES:
                continue
            raise SystemExit(f"license file missing for {pkg}: {base}")
        data = open(src, "rb").read()
        if src.endswith(".gz"):
            data = gzip.decompress(data)
        with open(os.path.join(outdir, pkg + ".copyright"), "wb") as f:
            f.write(data)
        count += 1
    return count


def build_files(runtime_sha: dict[str, str]) -> dict[str, tuple[str, int]]:
    files, _prov = gnome_stage.stage_tree(include_hyprland=False)
    libc = patched_libc()
    if "/lib/libc.so.6" in files:
        files["/lib/libc.so.6"] = (libc, 0o755)

    picked: dict[str, tuple[str, int]] = {}
    dropped_runtime = 0
    for guest, (host, mode) in files.items():
        if guest in DROP or guest.startswith(DROP_PREFIXES):
            continue
        if guest.endswith(DROP_SUFFIX):
            continue
        guest = RENAME.get(guest, guest)
        rel = guest.lstrip("/")
        if rel in runtime_sha:
            if sha256(host) != runtime_sha[rel]:
                raise SystemExit(
                    f"{rel}: gnome package and ferrum-de-runtime disagree "
                    f"({host}); refusing to install two versions of one path")
            dropped_runtime += 1
            continue
        if guest in picked:
            raise SystemExit(f"duplicate guest path after rename: {guest}")
        picked[guest] = (host, mode)
    # GNOME's compiled background schema defaults to
    # file:///usr/share/backgrounds/gnome/adwaita-l.jpg.  The curated
    # GNOME/Mesa closure does not collect /usr/share/backgrounds, so the shell
    # otherwise paints its flat startup colour and the wallpaper cannot be
    # part of the session.  Stage a 1280x800 JPEG (a centre crop of Ubuntu's
    # fallback wallpaper) under the schema's default names; this is image
    # data, not a renderer claim.  The 3840x2160 PNG source made GdkPixbuf
    # decode 8.3 MP on the shell's main thread under TCG and stalled startup.
    wallpaper = os.path.join(ROOT, "system/wallpapers/ferrum-gnome-wallpaper.jpg")
    if not os.path.exists(wallpaper):
        raise SystemExit(f"missing wallpaper asset: {wallpaper}")
    for guest in ("/usr/share/backgrounds/gnome/adwaita-l.jpg",
                  "/usr/share/backgrounds/gnome/adwaita-d.jpg"):
        picked.setdefault(guest, (wallpaper, 0o644))
    print(f"gnome-pkg: {len(files)} staged -> {len(picked)} package files "
          f"({dropped_runtime} provided by ferrum-de-runtime-*)")
    return picked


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

    stage = os.path.join(args.stage, NAME)
    manifest_path = os.path.join(args.stage, NAME + ".json")
    out = os.path.join(args.out, f"{NAME}-{VERSION}-{ARCH}.fpkg")
    stamp = out + ".manifest"
    h = hashlib.sha256()
    h.update(f"{NAME}\t{VERSION}\n".encode())
    for guest in sorted(files):
        host, mode = files[guest]
        st = os.stat(host)
        h.update(f"{guest}\t{host}\t{mode:o}\t{st.st_size}\t"
                 f"{st.st_mtime_ns}\n".encode())
    digest = h.hexdigest()
    if (not args.force and os.path.exists(out) and os.path.exists(stamp)
            and open(stamp, encoding="utf-8").read().strip() == digest):
        print(f"gnome-pkg: reusing {out} (manifest match)")
        return 0

    stage_root(stage)
    total = 0
    for guest in sorted(files):
        host, mode = files[guest]
        rel = guest.lstrip("/")
        dst = os.path.join(stage, rel)
        os.makedirs(os.path.dirname(dst), exist_ok=True)
        shutil.copyfile(host, dst)
        os.chmod(dst, mode)
        total += os.path.getsize(dst)
    # Strip only the in-tree helper programs.  The Ubuntu libraries are
    # already stripped by the distribution build; stripping them again would
    # change vendor bytes for no size benefit (measured zero on libmozjs,
    # libgallium and libicudata).
    for rel in ("bin/gnome-launch", "bin/gnome-x11wm", "bin/gnome-eglprobe",
                "bin/gnome-app"):
        p = os.path.join(stage, rel)
        if os.path.exists(p):
            run(["strip", "--strip-unneeded", p])
    servicedir = "usr/share/wayland-sessions"
    os.makedirs(os.path.join(stage, servicedir), exist_ok=True)
    shutil.copyfile(os.path.join(ROOT, "system/sessions/wayland-sessions/gnome.desktop"),
                    os.path.join(stage, servicedir, "gnome.desktop"))
    # The shipped fonts.conf includes /disk/etc/fonts/conf.d.  Add the font
    # directories this package installed without replacing that file (which
    # is an untracked base-image file that pkg must not need --force for).
    write_text(stage, "etc/fonts/conf.d/90-ferrum-gnome-fonts.conf",
               """<?xml version="1.0"?>
<!DOCTYPE fontconfig SYSTEM "urn:fontconfig:fonts.dtd">
<fontconfig>
  <dir>/disk/usr/share/fonts/truetype/dejavu</dir>
  <dir>/disk/usr/share/fonts/opentype/cantarell</dir>
  <cachedir>/disk/var/cache/fontconfig</cachedir>
</fontconfig>
""")
    write_text(stage, "usr/share/doc/ferrum-gnome/THIRD-PARTY-NOTICES.txt",
               NOTICE.format(version=VERSION))
    nlic = collect_licenses(stage)
    print(f"gnome-pkg: {nlic} license files, "
          f"{total // (1 << 20)} MiB payload before strip")

    manifest = {
        "name": NAME,
        "version": VERSION,
        "description": "GNOME Shell 46.0 + mutter 46.2 + GJS 1.80.2 on the FerrumOS Linux ABI",
        "license": "multiple; see usr/share/doc/ferrum-gnome/THIRD-PARTY-NOTICES.txt",
        "maintainer": "FerrumOS desktop <desktop@ferrum.invalid>",
        "arch": ARCH,
        "depends": ["ferrum-session", "ferrum-de-runtime-1",
                    "ferrum-de-runtime-2"],
    }
    with open(manifest_path, "w", encoding="utf-8") as f:
        json.dump(manifest, f, indent=2, sort_keys=True)
        f.write("\n")
    os.makedirs(args.out, exist_ok=True)
    run([sys.executable, os.path.join(ROOT, "tools/mkpkg.py"),
         "--root", stage, "--manifest", manifest_path,
         "--out", out, "--format", "2"])
    with open(stamp, "w", encoding="utf-8") as f:
        f.write(digest + "\n")
    print(f"gnome-pkg: {out} ({os.path.getsize(out)} bytes, "
          f"sha256 {sha256(out)})")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
