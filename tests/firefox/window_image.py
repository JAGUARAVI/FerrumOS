#!/usr/bin/env python3
"""Build the disposable Firefox Wayland-window image.

The headless Firefox image builder (`compat/firefox/make_image.py`) already
injects the Firefox bundle, the host library closure, the writable NSS
profile, fonts and the local page.  The window milestone additionally needs:

  * the shipped compositor `/bin/wayland-shipped`;
  * `/bin/moz-launch`, a static Linux-ABI launcher whose guest path does not
    contain "firefox", so the kernel's `firefox_env()` (MOZ_HEADLESS=1) does
    not match it; the launcher sets the Wayland environment and execve()s
    `firefox-bin`;
  * `/window-page.html`, the local high-contrast fixture for the page-in-window
    stage (`make test-firefox-window-page`); the default `about:blank` window
    stage does not load it;
  * the compositor keymap `/share/xkb/us.xkb` and the XKB data tree GTK3
    consults before the compositor keymap arrives;
  * `gschemas.compiled` and glibc gconv modules for GTK/GLib;
  * the shared-mime-info database.  `gdk-pixbuf` here is built with
    `GDK_PIXBUF_USE_GIO_MIME`, so it selects a loader with
    `g_content_type_guess()`, not a raw signature scan.  Without
    `/share/mime` even the built-in PNG loader is never selected and GTK
    aborts on its first symbolic icon.

The helper only appends `--extra HOST:GUEST` arguments to the existing
builder; the default headless image path is unchanged.  It also keeps a
stamp so a repeated test run reuses the 2 GiB image instead of re-injecting
~1,700 files.
"""
from __future__ import annotations

import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
BUILD = os.path.join(ROOT, "build")
STAGE = os.path.join(ROOT, "compat", "firefox", "stage")
BUNDLE = os.path.join(ROOT, "compat", "firefox", "cache", "firefox")
MAKE_IMAGE = os.path.join(ROOT, "compat", "firefox", "make_image.py")
WAYLAND = os.path.join(BUILD, "diskbin", "wayland")
WAYLAND_NATIVE = os.path.join(BUILD, "diskbin", "wayland-native")
FERRUM_DESKTOP = os.path.join(BUILD, "diskbin", "ferrum-desktop")
LAUNCHER_SRC = os.path.join(ROOT, "tests", "firefox", "moz_launch.c")
LAUNCHER = os.path.join(BUILD, "diskbin", "moz-launch")
SANDBOX_STATUS_SRC = os.path.join(ROOT, "tests", "firefox", "sandbox_status.c")
SANDBOX_STATUS = os.path.join(BUILD, "diskbin", "sandbox-status")
PREFS = os.path.join(ROOT, "tests", "firefox", "window-prefs.js")
PAGE = os.path.join(ROOT, "tests", "firefox", "window-page.html")
NET_PAGE = os.path.join(ROOT, "tests", "firefox", "window-net.html")
INPUT_PAGE = os.path.join(ROOT, "tests", "firefox", "window-input.html")
PROFILE_SRC = os.path.join(STAGE, "profile")
PROFILE_COPY = os.path.join(BUILD, "firefox-window-profile")
XKB_KEYMAP = os.path.join(ROOT, "tests", "gtk", "fixtures", "us.xkb")
DEFAULT_IMAGE = os.path.join(BUILD, "firefox-window-bios.img")
XKB_TREE = "/usr/share/X11/xkb"
MIME_TREE = "/usr/share/mime"
def _find_gconv() -> str:
    """Host glibc gconv modules; the path is distribution-specific."""
    for cand in ("/usr/lib/x86_64-linux-gnu/gconv", "/usr/lib/gconv",
                 "/usr/lib64/gconv"):
        if os.path.isdir(cand):
            return cand
    return "/usr/lib/x86_64-linux-gnu/gconv"


GCONV_DIR = _find_gconv()
SCHEMAS = "/usr/share/glib-2.0/schemas/gschemas.compiled"

NSS_FILES = ("cert9.db", "key4.db", "pkcs11.txt")


class Skip(Exception):
    """A prerequisite is absent; the harness prints a hint and exits 2."""


class Fail(Exception):
    pass


def sha256_file(path: str) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def tree_signature(root: str) -> dict:
    count = 0
    size = 0
    newest = 0
    for dirpath, _dirs, names in os.walk(root):
        for name in names:
            path = os.path.join(dirpath, name)
            try:
                st = os.stat(path)
            except OSError:
                continue
            count += 1
            size += st.st_size
            newest = max(newest, st.st_mtime_ns)
    return {"files": count, "bytes": size, "newest_ns": newest}


def require(path: str, hint: str = "") -> None:
    if not os.path.exists(path):
        raise Skip(f"missing {path}" + (f" ({hint})" if hint else ""))


def build_launcher(force: bool = False) -> str:
    require(LAUNCHER_SRC)
    os.makedirs(os.path.dirname(LAUNCHER), exist_ok=True)
    if (not force and os.path.exists(LAUNCHER)
            and os.path.getmtime(LAUNCHER) >= os.path.getmtime(LAUNCHER_SRC)):
        return LAUNCHER
    r = subprocess.run(["gcc", "-O2", "-Wall", "-Wextra", "-static", "-no-pie",
                        LAUNCHER_SRC, "-o", LAUNCHER],
                       capture_output=True, text=True)
    if r.returncode != 0:
        raise Fail("gcc failed for moz_launch.c:\n" + r.stdout + r.stderr)
    print(f"window-image: built {LAUNCHER} ({os.path.getsize(LAUNCHER)} bytes)")
    return LAUNCHER


def build_sandbox_status(force: bool = False) -> str:
    require(SANDBOX_STATUS_SRC)
    os.makedirs(os.path.dirname(SANDBOX_STATUS), exist_ok=True)
    if (not force and os.path.exists(SANDBOX_STATUS)
            and os.path.getmtime(SANDBOX_STATUS) >= os.path.getmtime(SANDBOX_STATUS_SRC)):
        return SANDBOX_STATUS
    r = subprocess.run(["gcc", "-O2", "-Wall", "-Wextra", "-static", "-no-pie",
                        SANDBOX_STATUS_SRC, "-o", SANDBOX_STATUS],
                       capture_output=True, text=True)
    if r.returncode != 0:
        raise Fail("gcc failed for sandbox_status.c:\n" + r.stdout + r.stderr)
    print(f"window-image: built {SANDBOX_STATUS} "
          f"({os.path.getsize(SANDBOX_STATUS)} bytes)")
    return SANDBOX_STATUS


def extra_files(with_desktop: bool = False,
                with_firefox_compositor: bool = True) -> list[tuple[str, str]]:
    """Return (host, guest) pairs the window image needs beyond make_image.

    ``with_desktop`` adds the native desktop (``wayland-native`` +
    ``ferrum-desktop``) so one image can run the desktop and Firefox.
    ``with_firefox_compositor`` injects the Linux-ABI ``wayland-shipped`` the
    Firefox window harness drives; the combined image uses the desktop's own
    compositor instead, so it disables this.
    """
    if with_desktop:
        for need, why in ((WAYLAND_NATIVE, "run make build/diskbin/wayland-native"),
                          (FERRUM_DESKTOP, "run make build/diskbin/ferrum-desktop")):
            require(need, why)
    for need, why in (
        (WAYLAND, "run make (builds build/diskbin/wayland)"),
        (PAGE, "tests/firefox/window-page.html"),
        (NET_PAGE, "tests/firefox/window-net.html"),
        (INPUT_PAGE, "tests/firefox/window-input.html"),
        (XKB_KEYMAP, "tests/gtk/fixtures/us.xkb"),
        (SCHEMAS, "install libglib2.0-0 / glib2.0-dev"),
        (XKB_TREE, "install xkb-data"),
        (MIME_TREE, "install shared-mime-info; gdk-pixbuf needs the mime DB"),
        (GCONV_DIR, "host glibc gconv modules"),
    ):
        require(need, why)
    files: list[tuple[str, str]] = []
    if with_firefox_compositor:
        files.append((WAYLAND, "/bin/wayland-shipped"))
    if with_desktop:
        files += [(WAYLAND_NATIVE, "/bin/wayland-native"),
                  (FERRUM_DESKTOP, "/bin/ferrum-desktop")]
    files += [
        (build_launcher(), "/bin/moz-launch"),
        (build_sandbox_status(), "/bin/sandbox-status"),
        (PAGE, "/window-page.html"),
        # Network-gate fixture (served over HTTP/HTTPS; never a local file).
        (NET_PAGE, "/window-net.html"),
        # Pointer/keyboard gate fixture: a toggle button and a text field
        # whose value is mirrored into the toplevel title by a real key event.
        (INPUT_PAGE, "/window-input.html"),
        # Diagnostic-only no-text variant; harmless when unused.
        (os.path.join(ROOT, "tests", "firefox", "window-page-notext.html"),
         "/window-page-notext.html"),
        # Diagnostic-only no-font variant; harmless when unused.
        (os.path.join(ROOT, "tests", "firefox", "window-page-minimal.html"),
         "/window-page-minimal.html"),
        # Diagnostic-only content-viewport probe; harmless when unused.
        (os.path.join(ROOT, "tests", "firefox", "window-page-dims.html"),
         "/window-page-dims.html"),
        (XKB_KEYMAP, "/share/xkb/us.xkb"),
        (SCHEMAS, "/share/glib-2.0/schemas/gschemas.compiled"),
    ]
    for root, guest_root in ((XKB_TREE, "/share/X11/xkb"),
                             (MIME_TREE, "/share/mime")):
        for dirpath, _dirs, names in os.walk(root):
            for name in names:
                src = os.path.join(dirpath, name)
                rel = os.path.relpath(src, root)
                files.append((src, guest_root + "/" + rel.replace(os.sep, "/")))
    for name in sorted(os.listdir(GCONV_DIR)):
        src = os.path.join(GCONV_DIR, name)
        if os.path.isfile(src):
            files.append((src, "/lib/gconv/" + name))
    # make_image rejects duplicate guest paths; keep the first occurrence.
    seen: set[str] = set()
    unique: list[tuple[str, str]] = []
    for src, guest in files:
        if guest in seen:
            continue
        seen.add(guest)
        unique.append((os.path.realpath(src), guest))
    return unique


def signature(test_ca: str | None = None) -> dict:
    """Cheap-but-specific fingerprint of every input the image content uses."""
    require(os.path.join(BUILD, "kernel.bin"), "run make")
    require(os.path.join(BUNDLE, "firefox-bin"),
            "compat/firefox/fetch.sh")
    require(os.path.join(STAGE, "lib64", "ld-linux-x86-64.so.2"),
            "python3 compat/firefox/stage-libs.py")
    prof = os.path.join(STAGE, "profile", "default")
    if not all(os.path.isfile(os.path.join(prof, n)) for n in NSS_FILES):
        raise Skip(f"missing NSS store in {prof}; run "
                   "python3 compat/firefox/stage-profile.py")
    # A staged Places database is what stops the guest from having to create
    # one (every SQLite file it creates there ends up 0 bytes, so Places
    # reports DATABASE_STATUS_LOCKED).  Fail loudly rather than booting a
    # profile whose DB is missing.
    if not os.path.isfile(os.path.join(prof, "places.sqlite")):
        raise Skip(f"missing places.sqlite in {prof}; run "
                   "python3 compat/firefox/stage-profile.py")
    return {
        "kernel_sha256": sha256_file(os.path.join(BUILD, "kernel.bin")),
        "launcher_sha256": sha256_file(build_launcher()),
        "sandbox_status_sha256": sha256_file(build_sandbox_status()),
        "prefs_sha256": sha256_file(PREFS),
        "extra_prefs_sha256": (
            sha256_file(os.environ["FERRUM_FIREFOX_WINDOW_EXTRA_PREFS"])
            if os.environ.get("FERRUM_FIREFOX_WINDOW_EXTRA_PREFS") else ""),
        "window_page_sha256": sha256_file(PAGE),
        "window_net_page_sha256": sha256_file(NET_PAGE),
        "window_input_page_sha256": sha256_file(INPUT_PAGE),
        "window_page_dims_sha256": sha256_file(
            os.path.join(ROOT, "tests", "firefox", "window-page-dims.html")),
        "profile_user_js_sha256": sha256_file(
            os.path.join(prof, "user.js")),
        "profile_prefs_js_sha256": sha256_file(
            os.path.join(prof, "prefs.js")),
        # The staged Places database changes with the pinned bundle's schema.
        # Without it in the signature a re-staged profile reuses the old image
        # and the new file silently never ships (the same class of bug the
        # desktop hashes below were added for).
        "profile_places_sha256": (
            sha256_file(os.path.join(prof, "places.sqlite"))
            if os.path.exists(os.path.join(prof, "places.sqlite")) else ""),
        "compositor_sha256": sha256_file(WAYLAND),
        # The combined image ships these; without them in the stamp a rebuilt
        # desktop is silently skipped and the image keeps a stale shell.
        "desktop_sha256": (sha256_file(FERRUM_DESKTOP)
                           if os.path.exists(FERRUM_DESKTOP) else ""),
        "wayland_native_sha256": (sha256_file(WAYLAND_NATIVE)
                                  if os.path.exists(WAYLAND_NATIVE) else ""),
        "xkb_keymap_sha256": sha256_file(XKB_KEYMAP),
        "schemas_sha256": sha256_file(SCHEMAS),
        "xkb_tree": tree_signature(XKB_TREE),
        "mime_tree": tree_signature(MIME_TREE),
        "gconv": tree_signature(GCONV_DIR),
        **({"test_ca_sha256": sha256_file(test_ca)} if test_ca else {}),
    }


def import_test_ca(profile_root: str, ca_pem: str) -> None:
    """Import a test CA into the copied profile's NSS DB with SSL trust.

    The profile is opened by Firefox at `/disk/firefox-profile/default`; the
    staging path only exists on the build host.  `certutil -A` rewrites the
    NSS `configdir` back to the host path, so restore the guest path after the
    import (the same ordering rule stage-profile.py documents).
    """
    certutil = shutil.which("certutil")
    if not certutil:
        raise Fail("certutil not found (install libnss3-tools)")
    db = os.path.join(profile_root, "default")
    with tempfile.NamedTemporaryFile("w", prefix="ff-ca-pw-", delete=False) as pw:
        pw.write("")
        pw_path = pw.name
    try:
        r = subprocess.run(
            [certutil, "-A", "-d", f"sql:{db}", "-n", "Ferrum Test CA",
             "-t", "C,,", "-i", ca_pem, "-f", pw_path],
            capture_output=True, text=True)
    finally:
        os.unlink(pw_path)
    if r.returncode != 0:
        raise Fail(f"certutil could not import {ca_pem}: "
                   f"{(r.stderr or r.stdout).strip()}")
    pkcs11 = os.path.join(db, "pkcs11.txt")
    if os.path.isfile(pkcs11):
        text = open(pkcs11, "r", encoding="utf-8", errors="replace").read()
        text, changed = re.subn(r"configdir='[^']*'",
                                "configdir='/disk/firefox-profile/default'", text)
        if changed:
            with open(pkcs11, "w") as f:
                f.write(text)


def build_profile_copy(test_ca: str | None = None) -> str:
    """Copy the staged profile and append the window user prefs.

    The copy is disposable; stage-profile.py output is never edited in place.
    A network-gate run passes a generated CA certificate that is imported into
    the copy's real NSS store with `C,,` SSL trust; verification is never
    disabled.
    """
    require(PROFILE_SRC, "python3 compat/firefox/stage-profile.py")
    if os.path.isdir(PROFILE_COPY):
        shutil.rmtree(PROFILE_COPY)
    os.makedirs(os.path.dirname(PROFILE_COPY), exist_ok=True)
    shutil.copytree(PROFILE_SRC, PROFILE_COPY)
    user_js = os.path.join(PROFILE_COPY, "default", "user.js")
    base = ""
    if os.path.exists(user_js):
        base = open(user_js, "r", encoding="utf-8", errors="replace").read()
    prefs = open(PREFS, "r", encoding="utf-8", errors="replace").read()
    # Optional extra prefs for focused A/B runs.  The default shipped profile
    # is unchanged; a caller that sets this file gets exactly its preface after
    # the normal window prefs.  Used by `make test-firefox-window-page`'s
    # file://-routing A/B (browser.tabs.remote.separateFileUriProcess=false).
    extra = os.environ.get("FERRUM_FIREFOX_WINDOW_EXTRA_PREFS")
    body = prefs
    if extra:
        with open(extra, "r", encoding="utf-8", errors="replace") as f:
            body += "\n// ---- extra prefs (FERRUM_FIREFOX_WINDOW_EXTRA_PREFS) ----\n"
            body += f.read()
    with open(user_js, "w", encoding="utf-8") as f:
        f.write(base)
        if base and not base.endswith("\n"):
            f.write("\n")
        f.write("\n// ---- window-milestone prefs ----\n")
        f.write(body)
        if not body.endswith("\n"):
            f.write("\n")
    if test_ca:
        import_test_ca(PROFILE_COPY, test_ca)
    return PROFILE_COPY


def ensure_image(out: str = DEFAULT_IMAGE, rebuild: bool = False,
                 with_desktop: bool = False,
                 with_firefox_compositor: bool = True,
                 test_ca: str | None = None) -> str:
    require(os.path.join(BUNDLE, "firefox-bin"),
            "compat/firefox/fetch.sh downloads the pinned 87 MiB bundle")
    require(os.path.join(STAGE, "lib64", "ld-linux-x86-64.so.2"),
            "python3 compat/firefox/stage-libs.py")
    sig = signature(test_ca)
    sig["with_desktop"] = with_desktop
    sig["with_firefox_compositor"] = with_firefox_compositor
    stamp_path = out + ".stamp.json"
    stamp = None
    try:
        stamp = json.load(open(stamp_path))
    except (OSError, ValueError):
        pass
    if (not rebuild and os.path.exists(out) and stamp
            and stamp.get("signature") == sig):
        print(f"window-image: reusing {out} ({os.path.getsize(out) // 1048576} MiB)")
        return out

    files = extra_files(with_desktop=with_desktop,
                        with_firefox_compositor=with_firefox_compositor)
    profile = build_profile_copy(test_ca=test_ca)
    cmd = [sys.executable, MAKE_IMAGE, "--out", out,
           "--profile", profile]
    for src, guest in files:
        cmd += ["--extra", f"{src}:{guest}"]
    print(f"window-image: building {out} with {len(files)} window extras")
    r = subprocess.run(cmd, text=True)
    if r.returncode != 0:
        raise Fail(f"make_image.py failed ({r.returncode}); see its output above")
    with open(stamp_path, "w") as f:
        json.dump({"signature": sig, "image": out,
                   "image_bytes": os.path.getsize(out),
                   "image_sha256": sha256_file(out)}, f, indent=1,
                  sort_keys=True)
        f.write("\n")
    print(f"window-image: wrote {out} ({os.path.getsize(out) // 1048576} MiB, "
          f"{len(files)} window extras)")
    return out
