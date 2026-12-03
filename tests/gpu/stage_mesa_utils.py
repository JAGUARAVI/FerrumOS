#!/usr/bin/env python3
"""Stage real Mesa demo clients (mesa-utils-bin) for the GPU gates.

The GPU parity gates run *real* GL/GLES/GLX applications, not only the
repository's probes:

  * ``eglinfo``   -- enumerates EGL displays/configurations and the renderer
  * ``es2_info``  -- prints the GLES2 renderer/version/extensions
  * ``glxinfo``   -- asks Xwayland for its GLX renderer and DRI status
  * ``glxgears``  -- draws a real animated GLX scene
  * ``es2gears_x11`` -- the GLES2/X11 sibling

These are the Ubuntu ``mesa-utils-bin`` binaries (mesa-demos, MIT).  This
script copies them into ``build/mesa-utils`` and records the source path,
package version (when known) and SHA-256 of every staged binary.  It uses an
installed ``mesa-utils-bin`` when present; otherwise it downloads the pinned
Ubuntu 24.04 package with ``apt-get download``.  An explicit local ``.deb``
can be supplied with ``FERRUM_MESA_UTILS_DEB``.  If neither is available the
gate prints a ``GL-CLIENTS-SKIP reason=...`` line instead of claiming a pass.

The binaries are dynamically linked against glibc, libEGL/libGLES/libGL and
libX11; the desktop gates already stage that closure (Mesa, Xwayland and the
GNOME runtime).  This script only stages the executables and provenance.
"""
from __future__ import annotations

import glob
import hashlib
import json
import os
import shutil
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
BUILD = os.path.join(ROOT, "build")
OUT = os.path.join(BUILD, "mesa-utils")
CACHE = os.path.join(BUILD, "mesa-utils-deb")
STAGE_VERSION = 1
PACKAGE = "mesa-utils-bin"
# The Ubuntu noble/universe package the gates were developed and tested on.
PINNED_VERSION = "9.0.0-2"
NAMES = ("eglinfo", "es2_info", "glxinfo", "glxgears", "es2gears_x11")


class Skip(Exception):
    pass


def fail(msg: str) -> "NoReturn":
    raise SystemExit(f"mesa-utils-stage: {msg}")


def sha256(path: str) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def installed_binary(name: str) -> str | None:
    # Ubuntu's mesa-utils-bin installs the suffixed names; Debian and some
    # builds also provide the plain names.  Either is the same upstream tool.
    for cand in (f"/usr/bin/{name}", f"/usr/bin/{name}.x86_64-linux-gnu"):
        if os.path.isfile(cand) and os.access(cand, os.X_OK):
            return cand
    return None


def package_version() -> str | None:
    r = subprocess.run(["dpkg-query", "-W", "-f=${Version}", PACKAGE],
                       capture_output=True, text=True)
    if r.returncode == 0:
        return r.stdout.strip() or None
    return None


def download_deb() -> str:
    """Return a local mesa-utils-bin .deb, downloading the pinned one once."""
    if os.environ.get("FERRUM_MESA_UTILS_DEB"):
        path = os.environ["FERRUM_MESA_UTILS_DEB"]
        if not os.path.isfile(path):
            raise Skip(f"FERRUM_MESA_UTILS_DEB={path} does not exist")
        return path
    os.makedirs(CACHE, exist_ok=True)
    hits = sorted(glob.glob(os.path.join(CACHE, f"{PACKAGE}_*.deb")))
    if hits:
        return hits[0]
    if shutil.which("apt-get") is None or shutil.which("dpkg-deb") is None:
        raise Skip("mesa-utils-bin not installed and apt-get/dpkg-deb missing")
    r = subprocess.run(["apt-get", "download", f"{PACKAGE}={PINNED_VERSION}"],
                       cwd=CACHE, capture_output=True, text=True)
    if r.returncode != 0:
        raise Skip("mesa-utils-bin not installed and apt-get download failed: "
                   + (r.stderr.strip().splitlines() or ["?"])[-1])
    hits = sorted(glob.glob(os.path.join(CACHE, f"{PACKAGE}_*.deb")))
    if not hits:
        raise Skip("apt-get download produced no .deb")
    return hits[0]


def extract_deb(deb: str) -> dict[str, str]:
    root = os.path.join(CACHE, "root")
    if not os.path.isdir(root):
        os.makedirs(root, exist_ok=True)
        r = subprocess.run(["dpkg-deb", "-x", deb, root],
                           capture_output=True, text=True)
        if r.returncode != 0:
            fail("dpkg-deb -x failed:\n" + r.stderr[-2000:])
    out = {}
    for name in NAMES:
        for cand in (os.path.join(root, "usr/bin", name),
                     os.path.join(root, "usr/bin", f"{name}.x86_64-linux-gnu")):
            if os.path.isfile(cand):
                out[name] = cand
                break
    return out


def main() -> int:
    os.makedirs(OUT, exist_ok=True)
    sources: dict[str, str] = {}
    version = package_version()
    deb = None
    for name in NAMES:
        p = installed_binary(name)
        if p:
            sources[name] = p
    if len(sources) != len(NAMES):
        deb = download_deb()
        from_deb = extract_deb(deb)
        for name, p in from_deb.items():
            sources.setdefault(name, p)
        if version is None:
            r = subprocess.run(["dpkg-deb", "-f", deb, "Version"],
                               capture_output=True, text=True)
            if r.returncode == 0:
                version = r.stdout.strip() or None
    missing = [n for n in NAMES if n not in sources]
    if missing:
        raise Skip(f"{PACKAGE} is missing {', '.join(missing)}")

    prov = {"package": PACKAGE, "version": version, "deb_sha256": None,
            "version_stage": STAGE_VERSION, "binaries": {}}
    if deb:
        prov["deb_sha256"] = sha256(deb)
    for name in NAMES:
        dst = os.path.join(OUT, "bin", name)
        os.makedirs(os.path.dirname(dst), exist_ok=True)
        shutil.copyfile(os.path.realpath(sources[name]), dst)
        os.chmod(dst, 0o755)
        prov["binaries"][name] = {
            "source": os.path.realpath(sources[name]),
            "sha256": sha256(dst),
            "bytes": os.path.getsize(dst),
        }
    with open(os.path.join(OUT, "provenance.json"), "w", encoding="utf-8") as f:
        json.dump(prov, f, indent=2, sort_keys=True)
        f.write("\n")
    print(f"mesa-utils-stage: {PACKAGE} {version or 'unknown'} -> {OUT} "
          f"({len(NAMES)} clients)")
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except Skip as e:
        print(f"GL-CLIENTS-SKIP reason={e}")
        raise SystemExit(3)
