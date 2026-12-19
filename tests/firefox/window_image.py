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

import glob
import hashlib
import json
import math
import os
import re
import shutil
import struct
import subprocess
import sys
import tempfile
import wave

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
AUDIO_PAGE = os.path.join(ROOT, "tests", "firefox", "window-audio.html")
AUDIO_HEADLESS_PAGE = os.path.join(ROOT, "tests", "firefox",
                                   "window-audio-headless.html")
AUDIO_PREFS = os.path.join(ROOT, "tests", "firefox",
                           "window-audio-prefs.js")
AUDIO_WAV = os.path.join(BUILD, "firefox-audio.wav")
PULSE_COOKIE = os.path.join(BUILD, "firefox-pulse-cookie")
PULSEAUDIO = os.path.join(BUILD, "user", "pulseaudio.elf")
# Firefox 160's media utility process dlopens libavcodec; the content/media
# sandbox only permits /disk/firefox, /disk/lib and /disk/lib64, so the real
# FFmpeg DSOs used by the audio gate must be staged there.  These are built
# from pinned FFmpeg sources by compat/firefox/build-libavcodec.sh; they are
# host-built Linux-ABI DSOs, not part of the Firefox tarball.
FFMPEG_DIR = os.path.join(STAGE, "ffmpeg")
FFMPEG_LIBS = ("libavcodec.so.61", "libavutil.so.59",
               "libswresample.so.5")
INPUT_PAGE = os.path.join(ROOT, "tests", "firefox", "window-input.html")
PROFILE_SRC = os.path.join(STAGE, "profile")
PROFILE_COPY = os.path.join(BUILD, "firefox-window-profile")
PROFILE_RAM_COPY = os.path.join(BUILD, "firefox-window-profile-ram")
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


def build_audio_wav(force: bool = False) -> str:
    """Deterministic 48 kHz mono WAV for the audio gate (784 Hz, six seconds)."""
    os.makedirs(os.path.dirname(AUDIO_WAV), exist_ok=True)
    if (not force and os.path.exists(AUDIO_WAV)
            and os.path.getmtime(AUDIO_WAV) >= os.path.getmtime(AUDIO_PAGE)):
        return AUDIO_WAV
    rate = 48000
    seconds = 6.0
    freq = 784.0
    amp = 12000
    fade = int(rate * 0.05)
    total = int(rate * seconds)
    frames = bytearray()
    for i in range(total):
        env = 1.0
        if i < fade:
            env = 0.5 - 0.5 * math.cos(math.pi * i / fade)
        elif i >= total - fade:
            env = 0.5 - 0.5 * math.cos(math.pi * (total - 1 - i) / fade)
        v = int(amp * env * math.sin(2.0 * math.pi * freq * i / rate))
        frames += struct.pack("<h", v)
    with wave.open(AUDIO_WAV, "wb") as w:
        w.setnchannels(1)
        w.setsampwidth(2)
        w.setframerate(rate)
        w.writeframes(bytes(frames))
    print(f"window-image: wrote {AUDIO_WAV} "
          f"({os.path.getsize(AUDIO_WAV)} bytes, {freq:.0f} Hz)")
    return AUDIO_WAV


def build_pulse_cookie(force: bool = False) -> str:
    """Deterministic 256-byte PulseAudio cookie for the audio gate."""
    os.makedirs(os.path.dirname(PULSE_COOKIE), exist_ok=True)
    if not force and os.path.exists(PULSE_COOKIE):
        return PULSE_COOKIE
    data = bytes((i * 37 + 11) & 0xFF for i in range(256))
    with open(PULSE_COOKIE, "wb") as f:
        f.write(data)
    return PULSE_COOKIE


def _ldd_paths(binary: str) -> list[str]:
    r = subprocess.run(["ldd", binary], capture_output=True, text=True)
    if r.returncode != 0:
        return []
    out = []
    for line in r.stdout.splitlines():
        line = line.strip()
        if "=>" in line:
            src = line.split("=>", 1)[1].strip().split(" (", 1)[0].strip()
        elif line.startswith("/"):
            src = line.split(" (", 1)[0].strip()
        else:
            continue
        if src.startswith("/") and os.path.exists(src):
            out.append(src)
    return out


def pulse_runtime_files() -> list[tuple[str, str]]:
    """Stage the host libpulse closure for Firefox's cubeb pulse backend."""
    libpulse = None
    for pat in ("/usr/lib/x86_64-linux-gnu/libpulse.so.0",
                "/lib/x86_64-linux-gnu/libpulse.so.0",
                "/usr/lib64/libpulse.so.0", "/usr/lib/libpulse.so.0"):
        if os.path.exists(pat):
            libpulse = pat
            break
    if not libpulse:
        raise Skip("host libpulse.so.0 not installed (libpulse0)")
    files: list[tuple[str, str]] = []
    seen: set[str] = set()
    for src in _ldd_paths(libpulse) + [libpulse]:
        base = os.path.basename(src)
        if base in seen:
            continue
        seen.add(base)
        files.append((src, "/lib/" + base))
        real_base = os.path.basename(os.path.realpath(src))
        if real_base != base:
            # Firefox dlopens the SONAME; ldd reports the versioned file for
            # NEEDED entries.  Keep both names.
            files.append((src, "/lib/" + real_base))
        if base.startswith("libpulsecommon-"):
            files.append((src, "/lib/pulseaudio/" + base))
    return files


def ffmpeg_runtime_files() -> list[tuple[str, str]]:
    """Stage the FFmpeg DSOs Firefox's media utility process dlopens.

    The linker in Firefox 160 accepts libavcodec 53..63 and resolves every
    required API symbol before it registers a decoder module.  A subtree
    build of pinned FFmpeg 7.1 (`build-libavcodec.sh`) produces the real
    libavcodec.so.61/libavutil.so.59/libswresample.so.5 used here; the DSOs
    are staged under /lib because the media child's broker policy grants
    read access there and denies the host /usr/lib paths.
    """
    files: list[tuple[str, str]] = []
    for name in FFMPEG_LIBS:
        src = os.path.join(FFMPEG_DIR, name)
        if not os.path.isfile(src):
            raise Skip(f"missing {src}; run "
                       "compat/firefox/build-libavcodec.sh")
        files.append((src, "/lib/" + name))
    return files


def import_client_cert(profile_root: str, p12: str, nickname: str,
                       password: str = "ferrum") -> None:
    """Import a PKCS#12 client identity into the copied NSS profile."""
    pk12util = shutil.which("pk12util")
    certutil = shutil.which("certutil")
    if not pk12util or not certutil:
        raise Skip("pk12util/certutil not installed (libnss3-tools)")
    db = os.path.join(profile_root, "default")
    r = subprocess.run(
        [pk12util, "-i", p12, "-d", f"sql:{db}", "-W", password,
         "-K", ""],
        capture_output=True, text=True)
    if r.returncode != 0:
        raise Fail(f"pk12util could not import {p12}: "
                   f"{(r.stderr or r.stdout).strip()}")
    with tempfile.NamedTemporaryFile("w", prefix="ff-cert-pw-",
                                     delete=False) as pw:
        pw.write("")
        pw_path = pw.name
    try:
        subprocess.run(
            [certutil, "-M", "-d", f"sql:{db}", "-n", nickname,
             "-t", "u,u,u", "-f", pw_path],
            capture_output=True, text=True)
    finally:
        os.unlink(pw_path)
    pkcs11 = os.path.join(db, "pkcs11.txt")
    if os.path.isfile(pkcs11):
        text = open(pkcs11, "r", encoding="utf-8", errors="replace").read()
        text, changed = re.subn(r"configdir='[^']*'",
                                "configdir='/disk/firefox-profile/default'",
                                text)
        if changed:
            with open(pkcs11, "w") as f:
                f.write(text)


def extra_files(with_desktop: bool = False,
                with_firefox_compositor: bool = True,
                with_audio: bool = False,
                ram_profile_root: str | None = None) -> list[tuple[str, str]]:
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
    if with_audio:
        require(AUDIO_PAGE, "tests/firefox/window-audio.html")
        require(AUDIO_HEADLESS_PAGE, "tests/firefox/window-audio-headless.html")
        require(AUDIO_PREFS, "tests/firefox/window-audio-prefs.js")
        require(PULSEAUDIO, "run ./user/build.sh (native /bin/pulseaudio)")
        files += [
            (AUDIO_PAGE, "/window-audio.html"),
            (AUDIO_HEADLESS_PAGE, "/window-audio-headless.html"),
            (build_audio_wav(), "/firefox-audio.wav"),
            (build_pulse_cookie(), "/etc/pulse-cookie"),
            # The image starts this FFS2 copy so the gate uses the same native
            # server binary even when the embedded initrd was not rebuilt.
            (PULSEAUDIO, "/bin/pulseaudio"),
        ]
        files += pulse_runtime_files()
    # Every window/desktop image gets the real FFmpeg DSOs: the media utility
    # process needs them for H.264/AAC playback (YouTube/media pages), not
    # just for the audio gate.  The pinned build now enables those decoders.
    files += ffmpeg_runtime_files()
    if ram_profile_root:
        files += ram_profile_files(ram_profile_root)
    # make_image rejects duplicate guest paths; keep the first occurrence.
    seen: set[str] = set()
    unique: list[tuple[str, str]] = []
    for src, guest in files:
        if guest in seen:
            continue
        seen.add(guest)
        unique.append((os.path.realpath(src), guest))
    return unique


def signature(test_ca: str | None = None, with_audio: bool = False,
              client_p12: str | None = None,
              ram_profile: str | None = None) -> dict:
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
        "window_audio_page_sha256": sha256_file(AUDIO_PAGE),
        "window_audio_headless_sha256": sha256_file(AUDIO_HEADLESS_PAGE),
        "window_audio_prefs_sha256": sha256_file(AUDIO_PREFS),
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
        **({"client_p12_sha256": sha256_file(client_p12)}
           if client_p12 else {}),
        **({"ram_profile_pkcs11_sha256": sha256_file(
            os.path.join(ram_profile, "default", "pkcs11.txt"))}
           if ram_profile else {}),
        **({"audio_wav_sha256": sha256_file(build_audio_wav()),
            "pulse_cookie_sha256": sha256_file(build_pulse_cookie()),
            "pulseaudio_sha256": sha256_file(PULSEAUDIO),
            "pulse_libs_sha256": hashlib.sha256(
                "\n".join(f"{guest}:{sha256_file(src)}"
                          for src, guest in pulse_runtime_files()
                          ).encode()).hexdigest()}
           if with_audio else {}),
        "ffmpeg_libs_sha256": hashlib.sha256(
            "\n".join(f"{guest}:{sha256_file(src)}"
                      for src, guest in ffmpeg_runtime_files()
                      ).encode()).hexdigest(),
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


def build_profile_copy(test_ca: str | None = None,
                       with_audio: bool = False,
                       client_p12: str | None = None,
                       client_nickname: str = "Ferrum Client") -> str:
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
    if with_audio:
        body += "\n// ---- audio-gate prefs ----\n"
        body += open(AUDIO_PREFS, "r", encoding="utf-8",
                     errors="replace").read()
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
    # Import the identity first and the CA last: a PKCS#12 may carry its own
    # copy of the CA, and the CA must end with the explicit `C,,` SSL trust
    # the verification gate depends on.
    if client_p12:
        import_client_cert(PROFILE_COPY, client_p12, client_nickname)
    if test_ca:
        import_test_ca(PROFILE_COPY, test_ca)
    return PROFILE_COPY


def make_ram_profile_copy(source: str) -> str:
    """Build the `/tmp/profile` variant of the disposable profile.

    Firefox's NSS module reads the absolute `configdir` from `pkcs11.txt`, so a
    plain copy of the FFS2 profile to /tmp would still open the FFS2 database.
    Rewrite that one field to `/tmp/profile`; every other byte is the same
    real NSS/Places store.  The gate copies this tree to /tmp before launch so
    browser profile writes do not become multi-second FFS2 COW commits.
    """
    if os.path.isdir(PROFILE_RAM_COPY):
        shutil.rmtree(PROFILE_RAM_COPY)
    shutil.copytree(source, PROFILE_RAM_COPY)
    db = os.path.join(PROFILE_RAM_COPY, "default")
    pkcs11 = os.path.join(db, "pkcs11.txt")
    if not os.path.isfile(pkcs11):
        raise Fail(f"RAM profile has no {pkcs11}")
    text = open(pkcs11, "r", encoding="utf-8", errors="replace").read()
    text, changed = re.subn(r"configdir='[^']*'",
                            "configdir='/tmp/profile'", text)
    if not changed:
        raise Fail("RAM profile pkcs11.txt has no configdir field")
    with open(pkcs11, "w") as f:
        f.write(text)
    return PROFILE_RAM_COPY


def ram_profile_files(root: str) -> list[tuple[str, str]]:
    """Map the RAM-profile tree onto the image at /firefox-profile-ram."""
    out: list[tuple[str, str]] = []
    for dirpath, _dirs, names in os.walk(root):
        for name in sorted(names):
            host = os.path.join(dirpath, name)
            if not os.path.isfile(host):
                continue
            rel = os.path.relpath(host, root).replace(os.sep, "/")
            out.append((os.path.realpath(host), "/firefox-profile-ram/" + rel))
    return out


def ensure_image(out: str = DEFAULT_IMAGE, rebuild: bool = False,
                 with_desktop: bool = False,
                 with_firefox_compositor: bool = True,
                 test_ca: str | None = None,
                 with_audio: bool = False,
                 client_p12: str | None = None) -> str:
    require(os.path.join(BUNDLE, "firefox-bin"),
            "compat/firefox/fetch.sh downloads the pinned 87 MiB bundle")
    require(os.path.join(STAGE, "lib64", "ld-linux-x86-64.so.2"),
            "python3 compat/firefox/stage-libs.py")
    # The profile copy (and its /tmp-profile variant) must exist before the
    # signature so the RAM-profile pkcs11.txt is part of the image stamp.
    profile = build_profile_copy(test_ca=test_ca, with_audio=with_audio,
                                 client_p12=client_p12)
    ram_profile = make_ram_profile_copy(profile)
    sig = signature(test_ca, with_audio=with_audio, client_p12=client_p12,
                    ram_profile=ram_profile)
    sig["with_desktop"] = with_desktop
    sig["with_firefox_compositor"] = with_firefox_compositor
    sig["with_audio"] = with_audio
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
                        with_firefox_compositor=with_firefox_compositor,
                        with_audio=with_audio,
                        ram_profile_root=ram_profile)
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
