#!/usr/bin/env python3
"""Run the real Mozilla Firefox Linux x86_64 binary on FerrumOS.

The bytes executed in ring 3 are the pinned Mozilla tarball's ELF files, loaded
by FerrumOS's own Linux x86_64 ABI.  QEMU is only the test machine; there is no
Linux kernel, VM or Firefox reimplementation in the path.

Required real-run stages:
  version  `linux /disk/firefox/firefox-bin --version`
  nss      host Firefox opens the seeded SQL store; guest profile/DB extracted
  blank    `--headless --screenshot /disk/ff-blank.png about:blank`
  page     `--headless --screenshot /disk/ff-page.png file:///disk/firefox-test.html`
  window   non-headless Firefox on the shipped Wayland compositor: a real
           xdg_toplevel ("Mozilla Firefox", app_id "firefox") plus QMP scanout
           pixels.  This stage does NOT use --headless and fails if the guest
           prints the headless banner or falls back to X11.
  window-page
           the same non-headless path loading file:///disk/window-page.html:
           a real toplevel plus QMP proof of three large red/green/blue page
           blocks, a white band and dark text inside the mapped window.  The
           default `window` stage stays about:blank.

The wrapper launcher `firefox` is also attempted.  It is an ET_EXEC at
0x200000, below FerrumOS's 4 MiB Linux main-image window, so a spawn failure is
reported as BLOCKED (not as success).

The harness never invokes fetch.sh.  If the 87 MiB pinned tarball / 331 MiB
extracted bundle is absent under compat/firefox/cache/, it prints the exact
fetch command and exits 2.  A real browser run (and, for the page stage, a
decoded non-blank PNG) is required for PASS.

Usage:
    python3 tests/firefox/firefox_test.py --mode both --stage all
    python3 tests/firefox/firefox_test.py --mode bios --stage version
    python3 tests/firefox/firefox_test.py --stage page --image build/firefox-bios.img
    python3 tests/firefox/firefox_test.py --stage window --timeout 1800
    python3 tests/firefox/firefox_test.py --stage window-page --timeout 1800
"""
from __future__ import annotations

import argparse
import hashlib
import http.server
import json
import math
import os
import re
import shutil
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time
import urllib.parse
import zlib

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
BUILD = os.path.join(ROOT, "build")
STAGE = os.path.join(ROOT, "compat", "firefox", "stage")
BUNDLE = os.path.join(ROOT, "compat", "firefox", "cache", "firefox")
DEFAULT_IMAGE = os.path.join(BUILD, "firefox-bios.img")
WINDOW_IMAGE = os.path.join(BUILD, "firefox-window-bios.img")
OVMF_CODE = "/usr/share/edk2/x64/OVMF_CODE.4m.fd"
OVMF_VARS = "/usr/share/edk2/x64/OVMF_VARS.4m.fd"
SECTOR = 512
HDR_OFF = 0x1F00
PROFILE = "/disk/firefox-profile/default"
PAGE_URL = "file:///disk/firefox-test.html"
WINDOW_PAGE_URL = "file:///disk/window-page.html"
# The window-page fixture is normally a local file:// load.  A second served
# copy proves whether a content-process paint failure is specific to Firefox's
# separate `file:// Content` remote type / its broker file-read policy or is
# the universal e10s frame handoff.  The fixture bytes are identical: serve
# tests/firefox/ (python3 -m http.server) and point the gate at the
# guest-visible slirp address (QEMU user-net maps 10.0.2.2 to the host
# loopback), e.g.
#   FERRUM_FIREFOX_PAGE_URL=http://10.0.2.2:8765/window-page.html
# The QEMU window stage then attaches user-mode networking; a local file URL
# still boots with no NIC.  This is a test-input override, not a relaxation:
# the same pixel proof runs against the same HTML.
if os.environ.get("FERRUM_FIREFOX_PAGE_URL"):
    WINDOW_PAGE_URL = os.environ["FERRUM_FIREFOX_PAGE_URL"]
# Diagnostic only: the same three colour blocks with no text, to separate
# "the content process cannot load fonts" from "frames never arrive".
if os.environ.get("FERRUM_FIREFOX_PAGE_NOTEXT") == "1":
    WINDOW_PAGE_URL = "file:///disk/window-page-notext.html"
# Diagnostic only: a page with no text and no font-family at all, to separate
# "the content process cannot render text" from "no frame reaches the UI".
if os.environ.get("FERRUM_FIREFOX_PAGE_MINIMAL") == "1":
    WINDOW_PAGE_URL = "file:///disk/window-page-minimal.html"
# Diagnostic only: the same layout as the gate fixture plus a script that
# reports the CONTENT process's own CSS viewport via dump() (serial console).
# Answers "what size does the content process lay out at?" directly.  Never a
# gate pass.
if os.environ.get("FERRUM_FIREFOX_PAGE_DIMS") == "1":
    WINDOW_PAGE_URL = "file:///disk/window-page-dims.html"
# Pointer/keyboard gate fixture: a large toggle button and a text field.  It
# is a local file:// page, so the first paint proof is the same content-path
# proof as window-page; the input stage additionally drives QMP pointer and
# key events and requires the page's own listeners to change the pixels and
# the toplevel title.
WINDOW_INPUT_URL = "file:///disk/window-input.html"
SHELL_PROMPT = rb"(?m)^ferrum:.*[#$>] ?$"
NET_SERVER = os.path.join(ROOT, "tests", "firefox", "window_net_server.py")
NET_CERT_DIR = os.path.join(BUILD, "firefox-net-certs")
NET_TITLE_PREFIX = "FERRUM-NET "
NET_FIXTURE = "window-net.html"
NET_IMAGE = os.path.join(BUILD, "firefox-window-net-bios.img")
AUDIO_PAGE_URL = "file:///disk/window-audio.html"
AUDIO_PAGE = os.path.join(ROOT, "tests", "firefox", "window-audio.html")
AUDIO_QEMU_WAV = os.path.join(BUILD, "firefox-audio-qemu.wav")
AUDIO_TONE_HZ = 784.0
AUDIO_TITLE_PREFIX = "FERRUM-AUDIO "
AUDIO_IMAGE = os.path.join(BUILD, "firefox-window-audio-bios.img")
AUDIO_HEADLESS_PAGE = "file:///disk/window-audio-headless.html"
AUDIO_HEADLESS_IMAGE = os.path.join(BUILD,
                                    "firefox-audio-headless-bios.img")
NSS_IMAGE = os.path.join(BUILD, "firefox-window-nss-bios.img")

sys.path.insert(0, os.path.join(ROOT, "tests", "wayland"))
import wayland_test as w  # noqa: E402
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import window_image  # noqa: E402

WINDOW_XKB_SIZE = os.path.getsize(
    os.path.join(ROOT, "tests", "gtk", "fixtures", "us.xkb"))
WINDOW_CHROME_BAND = 0.20
WINDOW_CONTENT_BAND = 0.60
WINDOW_MIN_W = 640
WINDOW_MIN_H = 480
WINDOW_NEAR_WHITE = 235
WINDOW_CONTENT_FRACTION = 0.80
WINDOW_CHROME_FRACTION = 0.005
WINDOW_OUTSIDE_FRACTION = 0.01

# Local window-page fixture (tests/firefox/window-page.html).  The CSS paints
# exact #d00000/#00a000/#0000d0 blocks, a #ffffff band and black text.  The
# checker allows a per-channel tolerance for compositor conversion, never a
# generic "some non-white pixel" rule.
WINDOW_PAGE_RED = (208, 0, 0)
WINDOW_PAGE_GREEN = (0, 160, 0)
WINDOW_PAGE_BLUE = (0, 0, 208)
WINDOW_PAGE_TOL = 48
WINDOW_PAGE_MIN_FRACTION = 0.01
WINDOW_PAGE_MIN_PIXELS = 4000
WINDOW_PAGE_ROW_FRACTION = 0.20
WINDOW_PAGE_BAND_WHITE = 0.70
WINDOW_PAGE_TEXT_MIN = 200
WINDOW_PAGE_TEXT_MAX = 96
# How long the page proof waits for the frame to converge.  Overridable so a
# TCG run can distinguish "the page never paints" from "the page has not
# painted yet": a very slow host needs longer than the default, and a run that
# succeeds only when the window is extended is evidence about startup cost,
# not a pass.  The gate's default stays 180 s.
WINDOW_PAGE_SETTLE = float(os.environ.get("FERRUM_FIREFOX_PAGE_SETTLE", "180"))


def sha256(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


class Fail(Exception):
    """A window-stage assertion failed; never converted into PASS."""


def is_content_comm(name: str) -> bool:
    """True for a Firefox content-process leader's Linux `comm`.

    `comm` is 15 bytes plus NUL.  The content leader is either `Web Content`
    or, when Gecko selects the site-isolated remote type, the truncated
    `Isolated Web Co`; both name the content security boundary.  Socket,
    utility and worker threads do not match.
    """
    return "Content" in name or "Isolated Web Co" in name


def file_sha256(path: str) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def check_kernel_header(image: str) -> tuple[bool, str]:
    with open(image, "rb") as f:
        f.seek(SECTOR + HDR_OFF)
        raw = f.read(32)
    if len(raw) != 32:
        return False, "truncated stage2 header"
    magic, lba, sectors, load, *_ = struct.unpack("<8I", raw)
    if magic != 0x4E52454B:
        return False, f"bad stage2 magic {magic:#x}"
    if load != 0x01000000:
        return False, f"kernel load is {load:#x}, expected 0x1000000"
    return True, f"kernel LBA {lba}, {sectors} sectors, load 0x1000000"


# ---- PNG evidence ---------------------------------------------------------
class PngError(Exception):
    pass


def decode_png(data: bytes) -> tuple[int, int, int, list[bytearray]]:
    """Decode a non-interlaced 8-bit PNG into unfiltered rows.

    Returns (width, height, bytes_per_pixel, rows).  This intentionally
    supports the ordinary 8-bit gray/RGB/RGBA screenshots Firefox writes; an
    unsupported PNG is an explicit error, never a guessed pass.
    """
    if not data.startswith(b"\x89PNG\r\n\x1a\n"):
        raise PngError("not a PNG signature")
    pos = 8
    width = height = bitdepth = colortype = interlace = None
    idat = bytearray()
    while pos + 12 <= len(data):
        ln = struct.unpack(">I", data[pos:pos + 4])[0]
        typ = data[pos + 4:pos + 8]
        chunk = data[pos + 8:pos + 8 + ln]
        if len(chunk) != ln:
            raise PngError("truncated PNG chunk")
        pos += 12 + ln
        if typ == b"IHDR":
            width, height, bitdepth, colortype, _comp, _filt, interlace = struct.unpack(
                ">IIBBBBB", chunk)
        elif typ == b"IDAT":
            idat.extend(chunk)
        elif typ == b"IEND":
            break
    if width is None or height is None:
        raise PngError("missing IHDR")
    if bitdepth != 8:
        raise PngError(f"unsupported bit depth {bitdepth} (want 8)")
    if interlace != 0:
        raise PngError("interlaced PNG is not supported by the checker")
    channels = {0: 1, 2: 3, 4: 2, 6: 4}.get(colortype)
    if channels is None:
        raise PngError(f"unsupported PNG color type {colortype}")
    try:
        raw = zlib.decompress(bytes(idat))
    except zlib.error as e:
        raise PngError(f"bad zlib stream: {e}") from e
    bpp = channels
    stride = width * bpp
    if len(raw) != (stride + 1) * height:
        raise PngError(f"raw size {len(raw)} != {(stride + 1) * height}")
    rows: list[bytearray] = []
    prev = bytearray(stride)
    off = 0
    for _y in range(height):
        filt = raw[off]
        row = bytearray(raw[off + 1:off + 1 + stride])
        off += stride + 1
        if filt == 1:
            for i in range(bpp, stride):
                row[i] = (row[i] + row[i - bpp]) & 0xFF
        elif filt == 2:
            for i in range(stride):
                row[i] = (row[i] + prev[i]) & 0xFF
        elif filt == 3:
            for i in range(stride):
                left = row[i - bpp] if i >= bpp else 0
                row[i] = (row[i] + ((left + prev[i]) >> 1)) & 0xFF
        elif filt == 4:
            for i in range(stride):
                a = row[i - bpp] if i >= bpp else 0
                b = prev[i]
                c = prev[i - bpp] if i >= bpp else 0
                p = a + b - c
                pa, pb, pc = abs(p - a), abs(p - b), abs(p - c)
                pred = a if pa <= pb and pa <= pc else (b if pb <= pc else c)
                row[i] = (row[i] + pred) & 0xFF
        elif filt != 0:
            raise PngError(f"bad PNG filter {filt}")
        rows.append(row)
        prev = row
    return width, height, bpp, rows


def png_stats(data: bytes) -> dict:
    width, height, bpp, rows = decode_png(data)

    def px(x: int, y: int) -> tuple[int, ...]:
        i = x * bpp
        return tuple(rows[y][i:i + bpp])

    # Sample a bounded grid for the colour histogram/uniformity test.
    try:
        bg = px(0, 0)
    except IndexError as e:
        raise PngError("zero-sized PNG") from e
    distinct: set[tuple[int, ...]] = set()
    nonbg = 0
    total = 0
    red = green = blue = 0
    step = max(1, min(width, height) // 320)
    for y in range(0, height, step):
        for x in range(0, width, step):
            c = px(x, y)
            total += 1
            if len(distinct) < 64:
                distinct.add(c)
            if max(abs(c[i] - bg[i]) for i in range(min(3, bpp))) > 24:
                nonbg += 1
            if bpp >= 3:
                r, g, b = c[0], c[1], c[2]
                if r > 140 and r > g + 50 and r > b + 50:
                    red += 1
                if g > 100 and g > r + 40 and g > b + 40:
                    green += 1
                if b > 140 and b > r + 50 and b > g + 50:
                    blue += 1
    pixels = width * height
    return {
        "width": width,
        "height": height,
        "channels": bpp,
        "bytes": len(data),
        "sha256": sha256(data),
        "sampled": total,
        "distinct_sampled": len(distinct),
        "background": list(bg),
        "nonbackground_pct": round(100.0 * nonbg / max(1, total), 2),
        "red_pct": round(100.0 * red / max(1, total), 2),
        "green_pct": round(100.0 * green / max(1, total), 2),
        "blue_pct": round(100.0 * blue / max(1, total), 2),
        "pixels": pixels,
    }


# ---- guest image helpers --------------------------------------------------
def prune_dangling_bundle_links() -> None:
    """Remove dangling symlinks inside the cached Firefox bundle.

    A Firefox startup in the staging tree leaves `updated/lock` as a symlink
    whose target is a Unix-socket name (e.g. `updated/lock -> 100.97.63.121:+3336502`).
    That target never resolves, so `compat/firefox/make_image.py`'s
    `os.path.getsize()` on it aborts the whole 2 GiB image build.  The link
    carries no image content, so pruning it is safe and keeps an image build
    from failing for a reason that has nothing to do with the test.
    """
    if not os.path.isdir(BUNDLE):
        return
    removed = 0
    for dirpath, _dirnames, filenames in os.walk(BUNDLE):
        for name in filenames:
            path = os.path.join(dirpath, name)
            if os.path.islink(path) and not os.path.exists(path):
                try:
                    os.unlink(path)
                    removed += 1
                except OSError:
                    pass
    if removed:
        print(f"firefox_test: pruned {removed} dangling bundle symlink(s)")


def ensure_artifacts(skip_image_build: bool = False, force_image: bool = False) -> str:
    if not os.path.isfile(os.path.join(BUNDLE, "firefox-bin")):
        print(f"firefox_test: SKIP: no cached Firefox bundle at {BUNDLE}", file=sys.stderr)
        print("firefox_test: fetch it (87 MiB, SHA-256 pinned) with:", file=sys.stderr)
        print("  compat/firefox/fetch.sh", file=sys.stderr)
        print("firefox_test: then stage the host library closure:", file=sys.stderr)
        print("  python3 compat/firefox/stage-libs.py", file=sys.stderr)
        raise SystemExit(2)
    prune_dangling_bundle_links()

    ld = os.path.join(STAGE, "lib64", "ld-linux-x86-64.so.2")
    if not os.path.isfile(ld):
        print("firefox_test: staging host library closure (one time)")
        subprocess.run([sys.executable, os.path.join(ROOT, "compat", "firefox",
                                                     "stage-libs.py"), "--link"],
                       check=True)
    prof = os.path.join(STAGE, "profile", "default", "prefs.js")
    nss_marker = os.path.join(STAGE, "profile", "default", "nss-policy.json")
    if not os.path.isfile(prof) or not os.path.isfile(nss_marker):
        print("firefox_test: generating deterministic M1 profile with NSS store")
        subprocess.run([sys.executable, os.path.join(ROOT, "compat", "firefox",
                                                     "stage-profile.py")], check=True)

    image = DEFAULT_IMAGE
    if skip_image_build:
        if not os.path.exists(image):
            print(f"firefox_test: missing image {image}", file=sys.stderr)
            raise SystemExit(2)
        return image

    inputs = [
        os.path.join(BUILD, "kernel.bin"),
        os.path.join(BUNDLE, "firefox-bin"),
        os.path.join(STAGE, "profile", "default", "prefs.js"),
        os.path.join(ROOT, "tests", "firefox", "page.html"),
    ]
    if force_image or not os.path.exists(image):
        rebuild = True
    else:
        mtime = os.path.getmtime(image)
        rebuild = any(os.path.exists(p) and os.path.getmtime(p) > mtime for p in inputs)
    if rebuild:
        print("firefox_test: building the disposable 2 GiB Firefox image")
        subprocess.run([sys.executable,
                        os.path.join(ROOT, "compat", "firefox", "make_image.py"),
                        "--out", image], check=True)
    return image


def sparse_copy(src: str, dst: str) -> None:
    subprocess.run(["cp", "--sparse=always", "--reflink=auto", src, dst], check=True)


def extract_fs(image: str, dst: str) -> bool:
    """Copy the MBR type-0x99 FFS2 partition out, preserving sparseness."""
    with open(image, "rb") as f:
        mbr = f.read(512)
    fs_lba = fs_len = None
    for i in range(4):
        off = 446 + 16 * i
        if mbr[off + 4] == 0x99:
            fs_lba, fs_len = struct.unpack_from("<II", mbr, off + 8)
    if fs_lba is None:
        return False
    with open(image, "rb") as src, open(dst, "wb") as out:
        src.seek(fs_lba * SECTOR)
        left = fs_len * SECTOR
        zero = b"\0" * (1 << 20)
        while left > 0:
            b = src.read(min(1 << 20, left))
            if not b:
                break
            left -= len(b)
            if b == zero[:len(b)]:
                out.seek(len(b), os.SEEK_CUR)
            else:
                out.write(b)
        out.truncate(fs_len * SECTOR)
    return True


def hostfs() -> str:
    path = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
    if not os.path.exists(path):
        env = dict(os.environ)
        env["PATH"] = env.get("HOME", "/root") + "/.cargo/bin:" + env.get("PATH", "")
        subprocess.run(["cargo", "build", "--release"],
                       cwd=os.path.join(ROOT, "hostfs"), check=True, env=env,
                       stdout=subprocess.DEVNULL)
    return path


def ffs2_read() -> str | None:
    """The FFS2 reader for the shipped /disk format.

    hostfs is the FFS1 reader; the Firefox image and the default /disk are
    FFS2, so a hostfs-only extractor silently misses every file.  Keep this
    optional so FFS1 fixtures still use the hostfs fallback.
    """
    path = os.path.join(ROOT, "ffs2", "target", "release", "ffs2-read")
    return path if os.path.exists(path) else None


def extract_guest(image: str, guest: str, outdir: str) -> str | None:
    """Extract one guest file; return the host path or None if absent.

    hostfs addresses the FFS2 image root, not the guest mount point, so
    strip the kernel's `/disk` prefix when callers pass a mounted path.
    The shipped `/disk` is FFS2, so try `ffs2-read` before the FFS1 hostfs
    fallback; a failure on non-FFS2 media simply falls through.
    """
    fs = os.path.join(outdir, "fs.img")
    if not os.path.exists(fs):
        if not extract_fs(image, fs):
            return None
    name = guest.strip("/").replace("/", "_") or "root"
    dest = os.path.join(outdir, name)
    candidates = [guest]
    if guest.startswith("/disk/"):
        candidates.append(guest[len("/disk"):])
    reader = ffs2_read()
    for path in candidates:
        if reader:
            r = subprocess.run([reader, "--image", fs, "cat", path],
                               capture_output=True)
            if r.returncode == 0:
                with open(dest, "wb") as f:
                    f.write(r.stdout)
                return dest
        r = subprocess.run([hostfs(), "--image", fs, "--get", path, dest],
                           capture_output=True, text=True)
        if r.returncode == 0 and os.path.exists(dest):
            return dest
    return None


# ---- QEMU -----------------------------------------------------------------
class Qemu:
    def __init__(self, image: str, mode: str = "bios", memory: int = 2048,
                 window: bool = False, nic: str = "none",
                 snapshot: bool = False, audio_wav: str | None = None,
                 headless_nic: str | None = None):
        self.dir = tempfile.mkdtemp(prefix="ferrum-firefox-")
        self.sock = os.path.join(self.dir, "serial.sock")
        self.mon = os.path.join(self.dir, "monitor.sock")
        self.qmp_sock = os.path.join(self.dir, "qmp.sock")
        self.qemu_log = os.path.join(self.dir, "qemu.log")
        self.image = image
        self.mode = mode
        self.memory = memory
        self.window = window
        self.nic = nic
        # The headless (non-window) Qemu path used to hardcode `-nic none`.
        # A network fixture needs user-mode networking; opt in explicitly so
        # no existing headless stage silently gains a NIC.
        self.headless_nic = headless_nic
        self.snapshot = snapshot
        self.audio_wav = audio_wav
        self.proc = None
        self.cmd: list[str] = []
        self.ser = None
        self.vars = None
        self.qmp = None
        self.buf = bytearray()
        self.lock = threading.Lock()
        self.pos = 0
        self.reader = None
        self.running = False

    def start(self):
        if self.window:
            if self.mode != "bios":
                raise RuntimeError("the window stage is BIOS-only in M1")
            qemu = os.path.join(ROOT, "tools", "qemu-slots",
                                "qemu-system-x86_64")
            if not os.access(qemu, os.X_OK):
                qemu = "qemu-system-x86_64"
            # q35 + virtio-gpu + virtio-tablet is the milestone's proof
            # machine.  Screenshots come from QMP, so the default stays
            # headless.  A host display can be selected for a visible
            # hardware-path run; KVM is opt-in because CI hosts may not have
            # /dev/kvm.
            accel = os.environ.get("FERRUM_FIREFOX_ACCEL", "tcg")
            cpu = os.environ.get(
                "FERRUM_FIREFOX_CPU", "host" if accel == "kvm" else "max")
            display = os.environ.get("FERRUM_FIREFOX_DISPLAY", "none")
            if accel == "kvm":
                accel_args = ["-enable-kvm", "-cpu", cpu]
            else:
                tb = os.environ.get("FERRUM_FIREFOX_TCG_TB", "256")
                accel_args = ["-accel", f"tcg,tb-size={tb}", "-cpu", cpu]
            # `-no-reboot` is the gate default so a guest reset fails the
            # run.  The diagnostic path removes it so a triple fault reboots
            # and the serial transcript keeps the exception/panic lines.
            reboot_args = ([] if os.environ.get(
                "FERRUM_FIREFOX_QEMU_REBOOT") == "1" else ["-no-reboot"])
            cmd = [
                qemu, "-M", "q35", *accel_args,
                "-m", str(self.memory), "-smp", "1",
                "-display", display, *reboot_args, "-vga", "none",
                "-device", "virtio-gpu-pci",
                "-device", "virtio-tablet-pci",
                "-nic", self.nic,
                "-serial", f"unix:{self.sock},server=on,wait=on",
                "-monitor", f"unix:{self.mon},server=on,wait=off",
                "-qmp", f"unix:{self.qmp_sock},server=on,wait=off",
                "-drive", f"file={self.image},format=raw,if=ide",
            ]
            if self.audio_wav:
                cmd += [
                    # Pin the capture format: the wav backend otherwise
                    # defaults to 44.1 kHz, and the gate's rate/tone checks
                    # must see the 48 kHz stream the native HDA driver and the
                    # PulseAudio server negotiate.
                    "-audiodev", ("wav,id=snd0,"
                                  f"path={self.audio_wav},"
                                  "out.frequency=48000,out.channels=2,"
                                  "out.format=s16"),
                    # Playback-only codec.  hda-duplex asks the host wav
                    # backend for an ADC too; on QEMU 11.1.2 that logs
                    # "Can not open `adc'" and can wedge the main loop.
                    "-device", "ich9-intel-hda",
                    "-device", "hda-output,audiodev=snd0",
                ]
            if self.snapshot:
                cmd.append("-snapshot")
            if os.environ.get("FERRUM_FIREFOX_QEMU_DEBUG"):
                cmd += ["-d", "int,cpu_reset,guest_errors",
                        "-D", os.path.join(self.dir, "qemu-int.log")]
            qlog = open(self.qemu_log, "wb")
            self.cmd = cmd
            self.proc = subprocess.Popen(
                cmd, stdout=qlog, stderr=subprocess.STDOUT)
            qlog.close()
            deadline = time.time() + 45
            while time.time() < deadline:
                try:
                    s = socket.socket(socket.AF_UNIX)
                    s.connect(self.sock)
                    s.settimeout(0.1)
                    self.ser = s
                    self.running = True
                    self.reader = threading.Thread(target=self._drain, daemon=True)
                    self.reader.start()
                    break
                except OSError:
                    if self.proc.poll() is not None:
                        raise RuntimeError(
                            "QEMU exited before the serial socket appeared")
                    time.sleep(0.05)
            else:
                raise RuntimeError("QEMU serial socket did not appear")
            self.qmp = w.QMP(w.connect_unix(self.qmp_sock, 15))
            return

        cmd = [
            "qemu-system-x86_64", "-M",
            os.environ.get("FERRUM_QEMU_MACHINE", "pc"), "-cpu",
            os.environ.get("FERRUM_QEMU_CPU", "max"),
            "-m", str(self.memory),
        ]
        if self.mode == "uefi":
            self.vars = os.path.join(self.dir, "OVMF_VARS.fd")
            shutil.copyfile(OVMF_VARS, self.vars)
            cmd += [
                "-drive", f"if=pflash,format=raw,readonly=on,file={OVMF_CODE}",
                "-drive", f"if=pflash,format=raw,file={self.vars}",
            ]
        cmd += [
            "-drive", f"file={self.image},format=raw,if=ide"
            + os.environ.get("FERRUM_QEMU_DRIVE_OPTS", ""),
            "-nic", (self.headless_nic or "none"),
            "-display", "none", "-no-reboot",
            "-serial", f"unix:{self.sock},server=on,wait=on",
            "-monitor", f"unix:{self.mon},server=on,wait=off",
        ]
        second = os.environ.get("FERRUM_QEMU_SECOND_DRIVE")
        if second:
            cmd += ["-drive", f"file={second},format=raw,if=ide,index=1"]
        vd = os.environ.get("FERRUM_QEMU_VIRTIO_BLK")
        if vd:
            cmd += ["-drive", f"if=none,id=vd0,file={vd},format=raw",
                    "-device", "virtio-blk-pci,drive=vd0"]
        if os.environ.get("FERRUM_QEMU_SNAPSHOT"):
            cmd += ["-snapshot"]
        trace = os.environ.get("FERRUM_QEMU_TRACE")
        if trace:
            cmd += ["-trace", "enable=ide_bus_exec_cmd",
                    "-trace", "enable=ide_sector_read",
                    "-trace", "enable=ide_ioport_write",
                    "-trace", f"file={trace}"]
        self.cmd = cmd
        self.proc = subprocess.Popen(
            cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        deadline = time.time() + 45
        while time.time() < deadline:
            try:
                s = socket.socket(socket.AF_UNIX)
                s.connect(self.sock)
                s.settimeout(0.1)
                self.ser = s
                self.running = True
                self.reader = threading.Thread(target=self._drain, daemon=True)
                self.reader.start()
                return
            except OSError:
                if self.proc.poll() is not None:
                    raise RuntimeError("QEMU exited before the serial socket appeared")
                time.sleep(0.05)
        raise RuntimeError("QEMU serial socket did not appear")

    def _drain(self):
        """Continuously drain the serial socket into self.buf.

        Reading only inside read_until() can leave QEMU's chardev blocked when
        the guest logs while the harness is sleeping, which stalls the vCPU and
        hides the very output that explains a hang.  A dedicated reader also
        makes the full transcript available after a timeout.

        `FERRUM_FIREFOX_SERIAL_TEE` additionally writes every chunk to a file
        as it arrives, so a harness-level timeout still leaves the transcript.
        """
        tee = None
        tee_path = os.environ.get("FERRUM_FIREFOX_SERIAL_TEE")
        if tee_path:
            try:
                tee = open(tee_path, "ab", buffering=0)
            except OSError:
                tee = None
        while self.running:
            try:
                d = self.ser.recv(65536)
                if not d:
                    break
                if tee is not None:
                    tee.write(d)
                with self.lock:
                    self.buf.extend(d)
            except socket.timeout:
                continue
            except OSError:
                break
        if tee is not None:
            try:
                tee.close()
            except OSError:
                pass

    def read_until(self, pattern: bytes, timeout: float) -> bytes:
        end = time.time() + timeout
        while time.time() < end:
            with self.lock:
                data = bytes(self.buf)
            m = re.search(pattern, data[self.pos:], re.MULTILINE)
            if m:
                stop = self.pos + m.end()
                out = data[self.pos:stop]
                self.pos = stop
                return out
            if self.proc is not None and self.proc.poll() is not None:
                # Let the reader thread drain the final bytes, then fail
                # immediately instead of sleeping until the harness timeout.
                time.sleep(0.15)
                with self.lock:
                    data = bytes(self.buf)
                out = data[self.pos:]
                self.pos = len(data)
                raise RuntimeError(
                    f"QEMU exited with status {self.proc.returncode} while "
                    f"waiting for {pattern!r}; serial tail:\n"
                    + out[-6000:].decode("utf-8", "replace"))
            time.sleep(0.05)
        with self.lock:
            data = bytes(self.buf)
        out = data[self.pos:]
        self.pos = len(data)
        return out

    def send(self, text: str):
        # Pace serial input: under TCG the guest shell can otherwise lose
        # bytes when a whole long command arrives in one burst.
        for b in text.encode() + b"\n":
            self.ser.sendall(bytes([b]))
            time.sleep(0.001)

    def hmp(self, command: str, wait: float = 0.5) -> str:
        """Run one QEMU monitor command and return its text.

        Used only to make a hung ABI/storage stage precise: `info registers`
        gives the kernel RIP and CR3 when the guest never returns to the shell.
        """
        try:
            m = socket.socket(socket.AF_UNIX)
            m.connect(self.mon)
            m.settimeout(0.2)
            time.sleep(0.1)
            try:
                m.recv(65536)
            except socket.timeout:
                pass
            m.sendall(command.encode() + b"\n")
            end = time.time() + wait
            out = bytearray()
            while time.time() < end:
                try:
                    d = m.recv(65536)
                    if not d:
                        break
                    out.extend(d)
                except socket.timeout:
                    continue
            m.close()
            text = out.decode("utf-8", "replace")
            # QEMU echoes the command with readline control sequences.
            return re.sub(r"\x1b\[[0-9;]*[A-Za-z]", "", text)
        except OSError as e:
            return f"<monitor unavailable: {e}>\n"

    def stop(self):
        self.running = False
        try:
            if self.qmp:
                try:
                    self.qmp.cmd("quit")
                except Exception:
                    pass
            if self.proc and self.proc.poll() is None:
                self.proc.terminate()
                try:
                    self.proc.wait(5)
                except subprocess.TimeoutExpired:
                    self.proc.kill()
        finally:
            if self.ser:
                try:
                    self.ser.close()
                except OSError:
                    pass
            if os.environ.get("FERRUM_FIREFOX_KEEP_QEMU_DIR") != "1":
                shutil.rmtree(self.dir, ignore_errors=True)


def run_case(q: Qemu, command: str, timeout: float) -> bytes:
    q.send(command)
    return q.read_until(SHELL_PROMPT, timeout)


# ---- audio evidence --------------------------------------------------------
#
# QEMU's WAV audiodev is an independent capture oracle for the HDA codec.  The
# checks require a sustained tone at the fixture's frequency, not merely
# non-zero samples: a click, one buffer or a wrong-rate tone must not pass.

def parse_pcm_wav(path: str) -> dict:
    data = open(path, "rb").read()
    if len(data) < 44 or data[:4] != b"RIFF" or data[8:12] != b"WAVE":
        raise Fail(f"audio: {path} is not a RIFF/WAVE file "
                   f"({len(data)} bytes)")
    pos = 12
    fmt = None
    payload = None
    while pos + 8 <= len(data):
        cid = data[pos:pos + 4]
        size = struct.unpack("<I", data[pos + 4:pos + 8])[0]
        body = data[pos + 8:pos + 8 + size]
        if cid == b"fmt " and len(body) >= 16:
            fmt = struct.unpack("<HHIIHH", body[:16])
        elif cid == b"data":
            payload = body
        pos += 8 + size + (size & 1)
    if fmt is None or payload is None:
        raise Fail(f"audio: {path} has no fmt/data chunk")
    channels, rate, _byte_rate, _align, bits = fmt[1], fmt[2], fmt[3], fmt[4], fmt[5]
    if bits != 16:
        raise Fail(f"audio: expected S16LE, got {bits}-bit")
    frame_bytes = channels * 2
    frames = len(payload) // frame_bytes
    samples = struct.unpack("<" + "h" * (frames * channels),
                            payload[:frames * frame_bytes])
    mono = []
    for i in range(frames):
        base = i * channels
        mono.append(sum(samples[base:base + channels]) / channels)
    return {"path": path, "bytes": len(data), "rate": rate,
            "channels": channels, "bits": bits, "frames": frames,
            "seconds": frames / rate if rate else 0.0,
            "samples": mono, "raw": payload[:frames * frame_bytes]}


def wav_tone_analysis(path: str, freq: float = AUDIO_TONE_HZ) -> dict:
    wav = parse_pcm_wav(path)
    s = wav["samples"]
    n = len(s)
    if n == 0:
        raise Fail(f"audio: {path} has no samples")
    # QEMU writes from power-on until quit, so the capture normally contains a
    # long silent tail.  Find the longest active span (50 ms energy blocks,
    # 200 ms gap tolerance) and analyse the middle 80% of it.
    rate = wav["rate"] or 48000
    block = max(1, int(rate * 0.05))
    energies = []
    for i in range(0, n, block):
        chunk = s[i:i + block]
        energies.append(math.sqrt(sum(v * v for v in chunk) / len(chunk)))
    epeak = max(energies) if energies else 0.0
    threshold = max(60.0, epeak * 0.08)
    active = [e >= threshold for e in energies]
    best_start = best_end = 0
    i = 0
    while i < len(active):
        if not active[i]:
            i += 1
            continue
        j = i
        gap = 0
        last = i
        while j < len(active):
            if active[j]:
                last = j
                gap = 0
            else:
                gap += 1
                if gap > 4:
                    break
            j += 1
        if last - i > best_end - best_start:
            best_start, best_end = i, last
        i = j
    start = best_start * block
    end = min(n, (best_end + 1) * block)
    active_samples = s[start:end]
    if len(active_samples) < rate // 4:
        raise Fail(f"audio: {path} has no sustained active span")
    lo = len(active_samples) // 10
    hi = len(active_samples) - len(active_samples) // 10
    mid = active_samples[lo:hi] or active_samples
    rms = math.sqrt(sum(v * v for v in mid) / len(mid))
    peak = max(abs(v) for v in mid)
    nonzero = sum(1 for v in mid if abs(v) > 32) / len(mid)
    dc = sum(mid) / len(mid)
    ac = [v - dc for v in mid]

    def goertzel(samples: list[float], hz: float) -> float:
        coeff = 2.0 * math.cos(2.0 * math.pi * hz / rate)
        q0 = q1 = q2 = 0.0
        for v in samples:
            q0 = coeff * q1 - q2 + v
            q2, q1 = q1, q0
        return (q1 * q1 + q2 * q2 - coeff * q1 * q2) / max(1, len(samples))

    target = goertzel(ac, freq)
    below = goertzel(ac, freq * 0.75)
    above = goertzel(ac, freq * 1.25)
    return {
        "path": path, "bytes": wav["bytes"], "rate": rate,
        "channels": wav["channels"], "bits": wav["bits"],
        "frames": wav["frames"], "seconds": wav["seconds"],
        "active_start_s": start / rate,
        "active_seconds": (end - start) / rate,
        "rms": rms, "peak": peak, "nonzero_pct": nonzero * 100.0,
        "target_hz": freq, "target_power": target,
        "neighbour_power": max(below, above),
        "tone_ratio": target / max(1e-9, max(below, above)),
    }


def audio_wav_proof(path: str, min_rms: float = 300.0,
                    min_seconds: float = 1.0) -> dict:
    a = wav_tone_analysis(path)
    a["result"] = "PASS"
    if a["rate"] != 48000:
        raise Fail(f"audio: capture rate is {a['rate']}, expected 48000")
    if a["channels"] != 2:
        raise Fail(f"audio: capture has {a['channels']} channels, expected 2")
    if a["peak"] < 1000 or a["rms"] < min_rms:
        raise Fail(f"audio: capture is silent or too quiet "
                   f"(rms={a['rms']:.1f}, peak={a['peak']})")
    if a["active_seconds"] < min_seconds:
        raise Fail(f"audio: capture has only {a['active_seconds']:.2f}s "
                   "of sustained output")
    if a["tone_ratio"] < 4.0:
        raise Fail(f"audio: {AUDIO_TONE_HZ:.0f} Hz bin does not dominate "
                   f"(ratio={a['tone_ratio']:.2f})")
    return a


def make_audio_state_server(slow_seconds: float = 900.0):
    """HTTP fixture for the headless audio page.

    `/slow.js` is parser-blocking in the page and holds the document's load
    event open until either the media element reports a terminal state or
    `slow_seconds` elapses, so Firefox's `--headless --screenshot` process
    stays alive through decoder/utility-process startup and the whole 6 s WAV.
    `/state?name=...` records the media element's state transitions; a
    sandboxed content child's dump() does not reach the FerrumOS serial
    console, but its HTTP requests do.
    """
    events: list[dict] = []
    lock = threading.Lock()
    done_event = threading.Event()
    state = {"slow_requests": 0, "state_requests": 0}

    def record(name: str):
        with lock:
            state["state_requests"] += 1
            events.append({"event": "state", "name": name,
                           "t": time.time()})
        if (name == "DONE" or name.startswith("ERROR")
                or name.startswith("PLAYFAIL")
                or name.startswith("TIMEOUT")):
            done_event.set()

    class Handler(http.server.BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, fmt, *args):  # noqa: A003
            pass

        def do_POST(self):  # noqa: N802
            parsed = urllib.parse.urlparse(self.path)
            length = int(self.headers.get("Content-Length") or 0)
            if length:
                try:
                    self.rfile.read(length)
                except OSError:
                    pass
            if parsed.path == "/state":
                qs = urllib.parse.parse_qs(parsed.query)
                record((qs.get("name") or [""])[0])
                self.send_response(204)
                self.send_header("Content-Length", "0")
                self.end_headers()
                return
            if parsed.path == "/batch":
                qs = urllib.parse.parse_qs(parsed.query)
                states = (qs.get("states") or [""])[0]
                with lock:
                    events.append({"event": "batch",
                                   "states": [s for s in states.split(",")
                                              if s],
                                   "t": time.time()})
                self.send_response(204)
                self.send_header("Content-Length", "0")
                self.end_headers()
                return
            self.send_response(404)
            self.send_header("Content-Length", "0")
            self.end_headers()

        def do_GET(self):  # noqa: N802
            parsed = urllib.parse.urlparse(self.path)
            if parsed.path == "/slow.js":
                with lock:
                    state["slow_requests"] += 1
                done_event.wait(max(0.1, slow_seconds))
                host = self.headers.get("Host") or ""
                body = (
                    "/* ferrum headless audio load holder */\n"
                    "(function(){try{"
                    "var a=(window.__audioStates||[]).join(',');"
                    "var x=new XMLHttpRequest();"
                    "x.open('POST','http://" + host + "/batch?states='+"
                    "encodeURIComponent(a),false);"
                    "x.send('');"
                    "}catch(e){}})();\n"
                ).encode()
                ctype = "application/javascript"
            elif parsed.path == "/state":
                qs = urllib.parse.parse_qs(parsed.query)
                record((qs.get("name") or [""])[0])
                body = b""
                ctype = "image/gif"
            else:
                self.send_response(404)
                self.send_header("Content-Length", "0")
                self.end_headers()
                return
            self.send_response(200)
            self.send_header("Content-Type", ctype)
            self.send_header("Content-Length", str(len(body)))
            self.send_header("Cache-Control", "no-store")
            self.end_headers()
            try:
                self.wfile.write(body)
            except OSError:
                pass

    server = http.server.ThreadingHTTPServer(("0.0.0.0", 0), Handler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    return server, events, state, lock


def run_audio_headless_stage(image: str, timeout: float,
                             evidence_dir: str | None = None) -> tuple[bool, dict]:
    """Prove real Firefox playback without the Wayland/GTK window.

    This is not a replacement for `window-audio`: it makes no QMP-pixel or
    toplevel claim.  It runs the same image, native Pulse server, real
    libpulse/cubeb, HDA codec and QEMU `-audiodev wav` capture, but launches
    Firefox `--headless` so a CPU-starved TCG host does not have to bring up
    GTK and the compositor before the media pipeline starts.  The fixture
    reports `DONE` over HTTP and the independent WAV capture must contain the
    784 Hz tone with sustained RMS/peak.
    """
    os.makedirs(BUILD, exist_ok=True)
    tag = "firefox-audio-headless-bios"
    log_path = os.path.join(BUILD, tag + ".log")
    json_path = os.path.join(BUILD, tag + ".json")
    try:
        os.unlink(AUDIO_QEMU_WAV)
    except OSError:
        pass
    server, events, state, lock = make_audio_state_server()
    port = server.server_address[1]
    base = f"http://10.0.2.2:{port}"
    url = f"{AUDIO_HEADLESS_PAGE}?base={base}"
    nosandbox = os.environ.get("FERRUM_AUDIO_NOSANDBOX") == "1"
    singleprocess = os.environ.get("FERRUM_AUDIO_SINGLEPROCESS") == "1"
    ipcdiag = os.environ.get("FERRUM_AUDIO_IPCDIAG") == "1"
    ram_profile = os.environ.get("FERRUM_FIREFOX_RAM_PROFILE") == "1"
    profile_path = "/tmp/profile" if ram_profile else PROFILE
    launch_cmd = ("linux-spawn /disk/bin/moz-launch "
                  + ("--ferrum-singleprocess " if singleprocess else
                     ("--ferrum-no-content-sandbox " if nosandbox else ""))
                  + ("--ferrum-ipcdiag " if ipcdiag else "")
                  + "--ferrum-audio "
                  "/disk/firefox/firefox-bin --headless --no-remote "
                  "--width 1024 --height 720 "
                  f"--profile {profile_path} "
                  "--screenshot /tmp/ff-audio-headless.png "
                  + url)
    report: dict = {
        "mode": "bios",
        "stage": "audio-headless",
        "image": image,
        "image_sha256": file_sha256(image),
        "expected": {
            "firefox": launch_cmd,
            "pulse_server": "spawn /disk/bin/pulseaudio "
                            "--socket /tmp/pulse/native "
                            "--cookie /disk/etc/pulse-cookie",
            "pulse_client": "real host libpulse.so.0 via cubeb",
            "state_server": base,
            "tone_hz": AUDIO_TONE_HZ,
            "qemu_wav": AUDIO_QEMU_WAV,
            "window_required": False,
            "pixel_claim": False,
        },
        "result": "FAIL",
        "content_sandbox": ("disabled-diagnostic" if nosandbox or singleprocess
                            else "enabled"),
        "sandbox_claim": not (nosandbox or singleprocess),
        "e10s": "disabled-diagnostic" if singleprocess else "enabled",
        "ipcdiag": ipcdiag,
    }
    boot_dir = tempfile.mkdtemp(prefix="ferrum-ff-audio-")
    boot_image = os.path.join(boot_dir, "disk.img")
    sparse_copy(image, boot_image)
    report["boot_image"] = boot_image
    report["boot_image_sha256"] = file_sha256(boot_image)
    if report["boot_image_sha256"] != report["image_sha256"]:
        shutil.rmtree(boot_dir, ignore_errors=True)
        raise Fail("audio-headless: sparse boot image differs from source")
    q = Qemu(boot_image, mode="bios",
             memory=int(os.environ.get("FERRUM_FIREFOX_MEMORY", "2048")),
             window=True, nic="user,model=e1000",
             audio_wav=AUDIO_QEMU_WAV)
    serial = bytearray()
    try:
        q.start()
        boot = q.read_until(SHELL_PROMPT, 600)
        serial += boot
        if b"FerrumOS" not in boot or re.search(SHELL_PROMPT, boot, re.M) is None:
            raise Fail("audio-headless: no FerrumOS shell prompt:\n"
                       + boot.decode("utf-8", "replace")[-6000:])
        q.send(f"cat {PROFILE}/user.js")
        prefs_out = q.read_until(SHELL_PROMPT, 60)
        serial += prefs_out
        if b"ferrum.window.audio" not in prefs_out:
            raise Fail("audio-headless: staged profile lacks the audio prefs")
        if ram_profile:
            # Bounded profile strategy for a TCG host whose FFS2 COW commits
            # are slow: the DB is still the FFS2-seeded store, but the browser
            # works on a RAM copy so profile writes do not become multi-second
            # FFS2 metadata commits before the media pipeline starts.  This is
            # not a persistence claim for the browser's own writes.
            q.send("run /bin/rm -rf /tmp/profile")
            rm_out = q.read_until(SHELL_PROMPT, 120)
            serial += rm_out
            q.send("run /bin/cp -r /disk/firefox-profile-ram/default /tmp/profile")
            t0 = time.time()
            cp_out = q.read_until(SHELL_PROMPT, 600)
            cp_seconds = time.time() - t0
            serial += cp_out
            if re.search(rb"(?m)^cp: ", cp_out):
                raise Fail("audio-headless: RAM profile copy failed:\n"
                           + cp_out.decode("utf-8", "replace")[-4000:])
            report["profile_mode"] = "ram-copy"
            report["profile_source"] = "/disk/firefox-profile-ram"
            report["profile_path"] = profile_path
            report["profile_copy_seconds"] = round(cp_seconds, 2)
        else:
            report["profile_mode"] = "ffs2-direct"
        q.send("spawn /disk/bin/pulseaudio --socket /tmp/pulse/native "
               "--cookie /disk/etc/pulse-cookie")
        pulse_out = q.read_until(b"PULSE-SERVER-READY", 120)
        pulse_out += q.read_until(SHELL_PROMPT, 20)
        serial += pulse_out
        if b"PULSE-SERVER-READY" not in pulse_out:
            raise Fail("audio-headless: native PulseAudio server did not "
                       "become ready")
        if b"version=20" not in pulse_out or b"hda=yes" not in pulse_out:
            raise Fail("audio-headless: Pulse server not v20 with HDA bound")
        report["pulse_server"] = pulse_out[-2000:].decode("utf-8", "replace")
        q.send(launch_cmd)
        pid = None
        deadline = time.time() + timeout
        blob = bytearray()
        exit_seen = False
        screenshot_seen = False
        while time.time() < deadline:
            chunk = q.read_until(rb"(?!)", 2.0)
            blob += chunk
            serial += chunk
            m = re.search(rb"linux-spawn: pid (\d+) started", blob)
            if m:
                pid = int(m.group(1))
            if b"Screenshot saved to:" in blob:
                screenshot_seen = True
            if pid is not None and re.search(
                    rb"linux: pid %d exited \(0\)" % pid, blob):
                exit_seen = True
            if b"MOZ-LAUNCH-EXEC-FAIL" in blob:
                raise Fail("audio-headless: launcher exec failed:\n"
                           + blob[-4000:].decode("utf-8", "replace"))
            with lock:
                done_now = any(
                    e.get("event") == "state" and e.get("name") == "DONE"
                    for e in events) or any(
                    e.get("event") == "batch" and "DONE" in e.get("states", [])
                    for e in events)
            if exit_seen:
                break
            # A TCG host can leave the browser winding down after the
            # screenshot; the media evidence is already complete at this
            # point.  Keep waiting for a clean exit until the deadline, but
            # do not discard a DONE state plus screenshot if shutdown hangs.
            if done_now and screenshot_seen:
                break
        with lock:
            names = [e["name"] for e in events if e["event"] == "state"]
            batches = [e["states"] for e in events if e["event"] == "batch"]
        if batches:
            # The page batches its local state log through the parser-blocking
            # /slow.js response.  That channel does not depend on the async
            # image GETs, which the content process can drop under TCG.
            names = list(batches[-1])
        report["state_events"] = names
        report["state_server_requests"] = dict(state)
        report["audio_title"] = next(
            (n for n in reversed(names) if n == "DONE"),
            names[-1] if names else None)
        failures = [n for n in names
                    if n.startswith("ERROR") or n.startswith("PLAYFAIL")
                    or n.startswith("TIMEOUT")]
        if failures:
            raise Fail("audio-headless: media element failed: "
                       + failures[-1])
        if "DONE" not in names:
            raise Fail("audio-headless: media element did not reach DONE; "
                       f"states {names!r}")
        if pid is None:
            raise Fail("audio-headless: launcher PID was not observed")
        if not screenshot_seen:
            raise Fail("audio-headless: Firefox never reported the screenshot")
        report["firefox_exit"] = 0 if exit_seen else "not-observed-after-screenshot"
        report["clean_exit"] = exit_seen
        report["ffmpeg_libs"] = [
            {"name": n,
             "sha256": file_sha256(os.path.join(window_image.FFMPEG_DIR, n))}
            for n in window_image.FFMPEG_LIBS
            if os.path.exists(os.path.join(window_image.FFMPEG_DIR, n))]
    except Fail as e:
        report["error"] = str(e)
        return False, report
    finally:
        q.stop()
        server.shutdown()
        server.server_close()
        shutil.rmtree(boot_dir, ignore_errors=True)
        with open(log_path, "wb") as f:
            f.write(bytes(serial))
        report["log"] = log_path
        report["log_sha256"] = file_sha256(log_path)
        report["log_bytes"] = os.path.getsize(log_path)
        with open(json_path, "w") as f:
            json.dump(report, f, indent=1, sort_keys=True)
            f.write("\n")
        report["json"] = json_path
        if evidence_dir:
            os.makedirs(evidence_dir, exist_ok=True)
            for src, name in ((log_path, tag + ".log"),
                              (json_path, tag + ".json"),
                              (AUDIO_QEMU_WAV,
                               "firefox-audio-headless-qemu.wav")):
                if os.path.exists(src):
                    shutil.copyfile(src, os.path.join(evidence_dir, name))
                    print(f"  evidence: {os.path.join(evidence_dir, name)}")
    if not os.path.exists(AUDIO_QEMU_WAV):
        report["error"] = "QEMU produced no WAV capture"
        with open(json_path, "w") as f:
            json.dump(report, f, indent=1, sort_keys=True)
            f.write("\n")
        return False, report
    try:
        report["audio"] = audio_wav_proof(AUDIO_QEMU_WAV)
        report["audio"]["qemu_wav_sha256"] = file_sha256(AUDIO_QEMU_WAV)
        report["audio"]["qemu_wav_bytes"] = os.path.getsize(AUDIO_QEMU_WAV)
    except Fail as e:
        report["error"] = str(e)
        with open(json_path, "w") as f:
            json.dump(report, f, indent=1, sort_keys=True)
            f.write("\n")
        return False, report
    report["result"] = "PASS"
    with open(json_path, "w") as f:
        json.dump(report, f, indent=1, sort_keys=True)
        f.write("\n")
    return True, report


# ---- evidence classification ----------------------------------------------
ERROR_PATTERNS = [
    ("chrome-ipc", re.compile(r"(pipe error|Transport endpoint|ENOTCONN|ECHILD|"
                              r"ipc_channel|contentproc|ContentParent|"
                              r"sendmsg|recvmsg|SCM_RIGHTS)")),
    ("glx-gtk", re.compile(r"(glxtest|GLX|Gtk|GTK|gdk|X11|xcb|Wayland|"
                           r"libEGL|libGL|ManageChildProcess)")),
    ("dbus", re.compile(r"(dbus|D-Bus|DBus)")),
    ("nss", re.compile(r"(NSS|nss|softokn|cert9|cert8|key4|pkcs11|"
                       r"SEC_ERROR|ssl3|TLS)")),
    ("fontconfig", re.compile(r"(fontconfig|Fontconfig|freetype|harfbuzz|"
                              r"font cache|FcInit)")),
    ("sandbox", re.compile(r"(sandbox|seccomp|unshare|prctl|no_new_privs|"
                           r"namespace)")),
    ("kernel-abi", re.compile(r"(linux: .*(FAIL|error|ENOSYS|EINVAL|ENOMEM|"
                              r"spawn error|no such file))")),
    ("crash", re.compile(r"(MOZ_CRASH|crash|SIGSEGV|SIGABRT|panic|FAULT)")),
]


def classify_errors(text: str) -> dict[str, list[str]]:
    found: dict[str, list[str]] = {}
    for line in text.splitlines():
        line = line.replace("\r", "")
        for name, pat in ERROR_PATTERNS:
            if pat.search(line):
                found.setdefault(name, [])
                if len(found[name]) < 40 and line not in found[name]:
                    found[name].append(line)
    return found


def parse_profile_listing(text: str) -> dict[str, int]:
    files: dict[str, int] = {}
    for line in text.replace("\r", "").splitlines():
        m = re.match(r"^\x1b\[[0-9;]*m?([A-Za-z0-9._-]+)/\x1b\[0m$", line)
        if m:
            files[m.group(1) + "/"] = 0
            continue
        m = re.match(r"^([A-Za-z0-9._-]+)/$", line)
        if m:
            files[m.group(1) + "/"] = 0
            continue
        m = re.match(r"^([A-Za-z0-9._-]+)\s+(\d+) bytes$", line)
        if m:
            files[m.group(1)] = int(m.group(2))
    return files


def nss_db_summary(dbdir: str) -> dict:
    """Query an extracted NSS SQL DB with the host certutil tool."""
    certutil = shutil.which("certutil")
    if not certutil:
        return {"ok": False, "note": "host certutil not installed"}
    out: dict = {"ok": False, "dbdir": dbdir, "certutil": certutil}
    r = subprocess.run([certutil, "-L", "-d", f"sql:{dbdir}"],
                       capture_output=True, text=True)
    out["exit"] = r.returncode
    out["stdout_head"] = "\n".join(r.stdout.splitlines()[:8])
    if r.returncode != 0:
        out["note"] = (r.stderr or r.stdout).strip()[:400]
        return out
    roots = [line for line in r.stdout.splitlines() if line.rstrip().endswith("C,,")]
    out["roots"] = len(roots)
    out["ok"] = True
    out["note"] = f"{len(roots)} trusted CA roots (C,,) readable"
    return out


def staged_nss_policy() -> dict | None:
    path = os.path.join(STAGE, "profile", "default", "nss-policy.json")
    if not os.path.isfile(path):
        return None
    try:
        return json.load(open(path))
    except (OSError, ValueError):
        return None


def host_firefox_nss_proof(timeout: float = 90.0) -> dict:
    """Run the same Mozilla binary on the host against a copy of the profile.

    This is *host Linux* evidence, not FerrumOS execution: it proves that the
    host-generated NSS SQL store is one Firefox itself opens, trusts (120 C,,
    roots) and writes.  The guest run is reported separately; this proof is
    never used to claim a FerrumOS page render.
    """
    src = os.path.join(STAGE, "profile")
    binary = os.path.join(BUNDLE, "firefox-bin")
    out: dict = {"ok": False, "kind": "host-linux-proof"}
    if not os.path.isfile(binary):
        out["note"] = "no cached firefox-bin"
        return out
    if not os.path.isfile(os.path.join(src, "default", "cert9.db")):
        out["note"] = "no staged NSS DB"
        return out
    work = tempfile.mkdtemp(prefix="ferrum-ff-host-nss-")
    try:
        prof = os.path.join(work, "profile")
        shutil.copytree(src, prof)
        pkcs11 = os.path.join(prof, "default", "pkcs11.txt")
        text = open(pkcs11, "r", encoding="utf-8", errors="replace").read()
        text = re.sub(r"configdir='[^']*'",
                      "configdir='sql:%s'" % os.path.join(prof, "default"),
                      text)
        open(pkcs11, "w").write(text)
        before = file_sha256(os.path.join(prof, "default", "cert9.db"))
        shot = os.path.join(work, "shot.png")
        r = subprocess.run(
            [binary, "--headless", "--no-remote",
             "--profile", os.path.join(prof, "default"),
             "--screenshot", shot, "about:blank"],
            capture_output=True, text=True, timeout=timeout,
            env=dict(os.environ, MOZ_HEADLESS="1"))
        out["exit"] = r.returncode
        out["log_tail"] = "\n".join((r.stdout + r.stderr).splitlines()[-6:])
        if r.returncode != 0:
            out["note"] = f"host Firefox exited {r.returncode}"
            return out
        if not os.path.isfile(shot) or not open(shot, "rb").read(8) == b"\x89PNG\r\n\x1a\n":
            out["note"] = "host Firefox produced no PNG"
            return out
        after = file_sha256(os.path.join(prof, "default", "cert9.db"))
        out["cert9_before"] = before
        out["cert9_after"] = after
        out["cert9_written"] = before != after
        summary = nss_db_summary(os.path.join(prof, "default"))
        out["nss"] = summary
        saved = os.path.join(BUILD, "firefox-host-nss.png")
        shutil.copyfile(shot, saved)
        out["screenshot"] = saved
        out["screenshot_bytes"] = os.path.getsize(saved)
        out["ok"] = bool(summary.get("ok") and out["cert9_written"]
                         and summary.get("roots", 0) >= 100)
        out["note"] = (
            f"host Firefox exit 0, NSS DB written, "
            f"{summary.get('roots', 0)} roots readable, blank PNG"
            if out["ok"] else
            f"host Firefox opened but NSS evidence incomplete: {summary}")
        return out
    except (OSError, subprocess.TimeoutExpired, ValueError) as e:
        out["note"] = f"{type(e).__name__}: {e}"
        return out
    finally:
        shutil.rmtree(work, ignore_errors=True)


# ---- Wayland window stage -------------------------------------------------
# The non-headless Firefox milestone.  The guest path /disk/bin/moz-launch
# deliberately does not contain "firefox": the kernel's firefox_env() matches
# that substring and would inject MOZ_HEADLESS=1.  The launcher sets
# GDK_BACKEND=wayland, WAYLAND_DISPLAY=/run/wayland-0, MOZ_ENABLE_WAYLAND=1,
# unsets MOZ_HEADLESS/DISPLAY and execve()s /disk/firefox/firefox-bin.
WINDOW_ENV_MARKER = (b"MOZ-LAUNCH-ENV GDK_BACKEND=wayland "
                     b"WAYLAND_DISPLAY=/run/wayland-0 "
                     b"MOZ_ENABLE_WAYLAND=1 MOZ_HEADLESS=unset "
                     b"MOZ_DEFAULT_PREFS=unset")
WINDOW_SANDBOX_MARKER = (b"MOZ-LAUNCH-SANDBOX content=enabled e10s=enabled "
                         b"gpu=disabled MOZ_DISABLE_CONTENT_SANDBOX=unset "
                         b"MOZ_FORCE_DISABLE_E10S=unset")
WINDOW_PAGE_FALLBACK_MARKER = (b"MOZ-LAUNCH-SANDBOX content=disabled "
                               b"e10s=disabled gpu=disabled "
                               b"reason=page-render-fallback")
# Wait long enough for a slow first content-process launch.  The page stage
# can lose the first tab child ("Failed to launch tab subprocess") and retry
# after tens of seconds under KVM; the proof still requires the live leader,
# it just does not turn an early scan into a failure.  The probe exits as soon
# as a content leader is seen, so a normal run does not pay this timeout.
WINDOW_SANDBOX_STATUS_CMD = "linux /disk/bin/sandbox-status 300"
# Any broker denial naming the local page fixture is a hard FAIL: the page
# gate must prove that the sandbox permits its only document read, not merely
# that a content process exists.
WINDOW_PAGE_DENIAL = b"window-page.html"
# Firefox refuses to use a content sandbox at all unless this probe returns
# EFAULT (Linux's "seccomp-bpf exists" answer); the kernel implements it.
WINDOW_SANDBOX_LOG_MARKERS = (
    b"Sandbox: policy for ",
    b"Sandbox: using seccomp tsync",
)


def gfx_log_names(listing: bytes) -> list:
    """Return the MOZ_LOG files Gecko wrote, whatever it named them.

    `MOZ_LOG_FILE=/tmp/cache/gfx-%PID%.log` is a *template*, not a filename:
    NSPR appends `.<process-type>-<n>.moz_log` and leaves the `%PID%` token in
    place when it cannot expand it, so the real names look like
    `gfx--main.3%.log.moz_log` / `gfx--child.48%.log.child-1.moz_log`.  An
    anchored `gfx-main.<pid>.log` pattern therefore matched nothing and the
    parent's 33 KB log was thrown away.  Accept any directory entry that starts
    with the template prefix and carries NSPR's `.moz_log` suffix.
    """
    return [n for n in re.findall(rb"gfx-[^\s/]*\.moz_log", listing)]


def harvest_gfx_logs(q, serial: bytearray, report: dict) -> None:
    """Copy Gecko's per-process MOZ_LOG files out of the guest.

    Diagnostic-only (`FERRUM_FIREFOX_PAGE_GFXLOG=1`), and deliberately called
    on both the PASS and the FAIL path: a failing run is the one whose log is
    needed.  The guest shell has no `;` separator, and the shell prompt is not
    a safe terminator - it appears in the echoed `cat` command line while the
    compositor keeps printing `WAYLAND-COMMIT` lines from another task, which
    truncated the log to the command echo.  Read until an explicit `echo`
    marker instead; it can only appear after the file.

    Each body keeps BOTH ends: the first `GFX_LOG_HEAD_CHARS` and the last
    `GFX_LOG_TAIL_CHARS`.  The old tail-only slice was actively misleading:
    a refresh-driver-only child log is ~99% "ticking drivers.../done." pairs,
    so tail-only truncation threw away the single `about:blank` document that
    proved the process never left its initial document, and kept thousands of
    identical ticks.  The head is where a document load, a process type
    decision and the first paint appear.
    """
    q.send("ls /tmp/cache")
    q.send("echo GFX-LS-END")
    listing = q.read_until(b"GFX-LS-END", 30)
    serial += listing
    logs = {}
    full_paths = {}
    for i, raw in enumerate(gfx_log_names(listing)[:6]):
        name = raw.decode("ascii", "replace")
        end = b"GFX-LOG-END-%d" % i
        q.send(f"cat /tmp/cache/{name}")
        q.send(f"echo {end.decode()}")
        text = q.read_until(end, 120)
        serial += text
        body = text.decode("utf-8", "replace")
        # Drop only the harvest framing, never real log content.
        kept = [ln for ln in body.splitlines()
                if "GFX-LOG-END" not in ln and "GFX-LS-END" not in ln
                and not ln.startswith("ferrum:/#")]
        body = "\n".join(kept)
        if len(body) > 32:
            logs[name] = clip_log(body)
            if len(body) > GFX_LOG_HEAD_CHARS + GFX_LOG_TAIL_CHARS:
                # Persist the *unclipped* body next to the report.  The
                # head+tail clip below silently dropped 2.2 MB of the middle
                # of a 2.65 MB parent log, and an analysis that grepped only
                # the clipped `gfx_logs` blob concluded "the parent never
                # logged the URL".  That was a measurement error in this
                # harness, not a fact about Firefox; keeping the full body on
                # the host makes that class of mistake impossible to repeat.
                safe = re.sub(r"[^A-Za-z0-9._-]+", "-", name)[-60:]
                full = os.path.join(
                    BUILD,
                    f"{report.get('tag') or 'window-page'}"
                    f"-mozlog-{safe}.txt")
                try:
                    with open(full, "w") as f:
                        f.write(body)
                    full_paths[name] = full
                except OSError:
                    pass
    if full_paths:
        report["gfx_log_files"] = full_paths
    if logs:
        report["gfx_logs"] = logs
        # Keep the legacy single-file key for the largest log too.
        report["gfx_log"] = max(logs.items(), key=lambda kv: len(kv[1]))[1]
        # Say in the report what each process log actually witnessed.  The
        # window-page investigation spent a whole run inferring "the parent
        # never sees the URI" from a clipped blob; these counts make that
        # question answerable without re-reading a megabyte of Gecko output.
        report["gfx_navigation"] = {
            name: gfx_log_navigation_summary(body)
            for name, body in logs.items()}


# The head is where startup decisions live: window creation, the command-line
# URI, and the process-selection that decides whether a content process ever
# receives the document.  60 KB was not enough for the parent log on a
# window-page run and the answer was cut out of the middle, so the head gets
# the larger budget and the tail keeps enough for the final compositor state.
#
# A head+tail slice is still not safe on its own.  The parent's document-load
# evidence is *late*, and the 2026-11-26 `--ferrum-gfxlog` run is the proof:
# its stored `gfx--main` blob was 120,040 bytes (60,005 head + 60,035 tail,
# "1473345 bytes omitted") and contained **zero** occurrences of
# `window-page`, while the raw serial transcript of that same run -- every byte
# Gecko's `cat` wrote -- contains 24.  The clipped report therefore read as
# "the parent never mentions the URL", and that artefact produced a false
# engineering conclusion ("the command-line URI is dropped before any
# document load starts") that sent a whole investigation down the wrong path.
# Filtering the transcript to `[Parent 3: ...]` lines and measuring the first
# occurrence puts `OpenDocument [uri=file:///disk/window-page.html]` at about
# byte 907,000 of a ~1.53 MB parent log, so no fixed head budget reaches it.
#
# So clipping keeps the head and tail *and* every navigation-evidence line from
# the omitted middle.  That survives whatever position the step lands in, in a
# bounded amount of report bytes.
GFX_LOG_HEAD_CHARS = 400000
GFX_LOG_TAIL_CHARS = 40000

# Substrings of a Gecko log line that name a document-load / process-selection
# step.  A line carrying one is never allowed to be clipped away.  Keep this to
# tokens that really occur in the modules moz_launch arms: `PresShell`,
# `DocLoader`, `DocumentChannel`, `ProcessIsolation`, `ipc` and `CSMLog`.
GFX_LOG_EVIDENCE = (
    "DocumentLoadListener",
    "DocumentChannel",
    "TriggerRedirectToRealChannel",
    "RedirectToRealChannelFinished",
    "FinishReplacementChannelSetup",
    "OpenDocument",
    "OnDocumentStartRequest",
    "MaybeTriggerProcessSwitch",
    "IsolationOptionsForNavigation",
    "IsolationBehavior",
    "Selecting specific remote type",
    "Process Switch",
    "OnStartRequest",
    "OnStopRequest",
    "OnLocationChange",
    "ShutdownListeners",
    "load begin",
    "first paint",
    "nsDocShell",
    "window-page",
    "GetNewOrUsedProcess",
    "Launching new process",
    "ContentParent::",
)
# Bounded so a pathological log cannot blow the report up.  800 lines is
# ~240 KB worst case and far more than any single navigation needs.
GFX_LOG_EVIDENCE_MAX = 800

# One compiled alternation instead of 23 substring scans per line: the parent
# log is ~1.5 MB and a pathological one can be tens of MB.
_GFX_EVIDENCE_RE = re.compile("|".join(re.escape(t) for t in GFX_LOG_EVIDENCE))


def gfx_log_evidence(text: str, limit: int = GFX_LOG_EVIDENCE_MAX) -> list:
    """Return the navigation-evidence lines of `text`, in order, bounded.

    Both ends of the evidence are kept.  A busy parent log can name a dozen
    extension/`chrome://` document loads before the one being investigated, so
    a plain first-N cap can exhaust the budget before the interesting URI
    appears -- the exact failure mode this whole mechanism exists to prevent.
    Keeping half from each end guarantees that the most recent navigation (the
    page under test) is represented even when earlier ones were noisy.
    """
    hits = [ln for ln in text.splitlines() if _GFX_EVIDENCE_RE.search(ln)]
    if len(hits) <= limit:
        return hits
    half = limit // 2
    return hits[:half] + ["[harness: %d evidence lines omitted here]"
                          % (len(hits) - limit)] + hits[-half:]


def clip_log(body: str) -> str:
    """Keep the head, the tail and every navigation-evidence line.

    `FERRUM_FIREFOX_PAGE_LOGFULL=1` disables clipping entirely: a diagnostic
    run that wants the complete per-process log pays for a larger JSON report.
    """
    if os.environ.get("FERRUM_FIREFOX_PAGE_LOGFULL") == "1":
        return body
    budget = GFX_LOG_HEAD_CHARS + GFX_LOG_TAIL_CHARS
    if len(body) <= budget:
        return body
    omitted = len(body) - budget
    middle = body[GFX_LOG_HEAD_CHARS:len(body) - GFX_LOG_TAIL_CHARS]
    ev = gfx_log_evidence(middle)
    note = f"\n...[harness: {omitted} bytes omitted]...\n"
    if ev:
        note += ("...[harness: retained %d navigation-evidence lines from the "
                 "omitted region]...\n" % len(ev))
        note += "\n".join(ev) + "\n"
    return body[:GFX_LOG_HEAD_CHARS] + note + body[-GFX_LOG_TAIL_CHARS:]


def gfx_log_navigation_summary(text: str) -> dict:
    """Summarise what a Gecko log says about the startup navigation.

    Recorded in the report next to the log itself so the next reader does not
    have to grep (or, worse, infer from a clip).  Every value here is a count
    of real lines; `document_uris` is the set of URIs a parent-side
    `OpenDocument` line actually named.
    """
    summary = {
        "bytes": len(text),
        "document_load_listener": text.count("DocumentLoadListener"),
        "open_document": text.count("OpenDocument"),
        "trigger_redirect": text.count("TriggerRedirectToRealChannel"),
        "redirect_finished": text.count("RedirectToRealChannelFinished"),
        "process_isolation": text.count("ProcessIsolation"),
        "document_channel": text.count("DocumentChannel"),
        "shutdown_listeners": text.count("ShutdownListeners"),
        "first_paint": text.count("first paint"),
    }
    uris = []
    for ln in text.splitlines():
        if "OpenDocument [uri=" in ln:
            uri = ln.split("OpenDocument [uri=", 1)[1]
            uri = uri.rstrip("]\n")
            if uri not in uris:
                uris.append(uri)
    summary["document_uris"] = uris
    statuses = []
    for ln in text.splitlines():
        if "ShutdownListeners" in ln and "status=" in ln:
            statuses.append(ln.split("status=", 1)[1].strip().rstrip("]"))
    summary["shutdown_statuses"] = statuses
    return summary


# Kernel process-lifecycle trace lines (`FERRUM_LINUX_LIFECYCLE_DIAG=1`, or
# the wider IPC diagnostic which arms it too).  They are parsed out of the
# serial transcript on PASS *and* FAIL: "some content process is alive" is not
# the same statement as "the content process the parent handed the document to
# is alive", and only pid/tgid continuity across a census answers it.
# Both serial formats must stay readable.  The `t=<ticks>` prefix was added
# after the first lifecycle run, so transcripts recorded before it exist in
# evidence directories; a parser that only matched the new shape silently
# reported zero records for an old log instead of failing loudly.
LIFECYCLE_RE = re.compile(
    r"(?m)^lt-diag (?:t=(?P<t>\d+) )?(?P<kind>[a-z-]+) (?P<rest>.*)$")


def parse_lifecycle(blob: bytes) -> dict:
    """Turn `lt-diag` serial lines into a structured per-process history."""
    out: dict = {
        "armed": b"lt-diag: enabled" in blob,
        "spawns": [], "forks": [], "execs": [], "renames": [],
        "exits": [], "signals": [], "kills": [], "reaps": [],
        "census": [], "others": [],
    }
    for m in LIFECYCLE_RE.finditer(blob.decode("utf-8", "replace")):
        kind, rest, uptime = m.group("kind"), m.group("rest"), m.group("t")
        # Names contain spaces ("Web Content", "file:// Content"), so a field
        # value runs until the next ` key=` token rather than to whitespace.
        fields = dict(re.findall(r"(\w+)=([^=]*?)(?=\s+\w+=|$)", rest))
        if uptime is not None:
            fields["t"] = int(uptime)
        elif "t" in fields:
            # Census rows on the pre-prefix format carry an inline `t=`; keep
            # it as an integer when it really is one and drop the token when
            # the greedy value ran into the rest of the record.
            if fields["t"].isdigit():
                fields["t"] = int(fields["t"])
            else:
                del fields["t"]
        fields["_raw"] = m.group(0)
        fields["_kind"] = kind
        if kind == "spawn":
            out["spawns"].append(fields)
        elif kind == "fork":
            out["forks"].append(fields)
        elif kind == "exec":
            out["execs"].append(fields)
        elif kind == "rename":
            out["renames"].append(fields)
        elif kind == "exit":
            out["exits"].append(fields)
        elif kind in ("signal", "signal-handled", "fault-site",
                      "group-kill", "group-exit"):
            out["signals"].append(fields)
        elif kind in ("kill", "kill-victim"):
            out["kills"].append(fields)
        elif kind == "reap":
            out["reaps"].append(fields)
        elif kind in ("census", "census-summary"):
            out["census"].append(fields)
        else:
            out["others"].append(fields)
    return out


def lifecycle_summary(life: dict) -> list[str]:
    """Human-readable lines: every exit with its code/signal, every kill."""
    lines = []
    for r in life["renames"]:
        lines.append(f"t={r.get('t')} rename pid={r.get('pid')} "
                      f"tgid={r.get('tgid')} tid={r.get('tid')} "
                      f"from={r.get('from')} to={r.get('to')}")
    for e in life["exits"]:
        lines.append(f"t={e.get('t')} exit pid={e.get('pid')} "
                      f"tgid={e.get('tgid')} name={e.get('name')} "
                      f"code={e.get('code')} sig={e.get('sig')} "
                      f"how={e.get('how')}")
    for s in life["signals"]:
        if s.get("_kind") == "fault-site":
            lines.append(f"t={s.get('t')} fault-site ip={s.get('ip')} "
                          f"pid={s.get('pid')} name={s.get('name')} "
                          f"file={s.get('file')} "
                          f"fileoff={s.get('fileoff')} "
                          f"exec={'yes' if s.get('exec') == 'true' else 'no'}")
        elif s.get("_kind") == "signal-handled":
            lines.append(f"t={s.get('t')} signal-handled sig={s.get('sig')} "
                          f"pid={s.get('pid')} name={s.get('name')} "
                          f"handler={s.get('handler')} "
                          f"interrupted_rip={s.get('interrupted_rip')}")
        elif s.get("_kind") == "signal":
            extra = ""
            if s.get("kind") == "seccomp-trap":
                extra = (f" kind=seccomp-trap syscall={s.get('syscall')}"
                         f" pending={s.get('pending')}"
                         f" blocked={s.get('blocked')}"
                         f" deliverable={s.get('deliverable')}")
            lines.append(f"t={s.get('t')} signal sig={s.get('sig')} "
                          f"pid={s.get('pid')} name={s.get('name')} "
                          f"rip={s.get('rip')} cr2={s.get('cr2')}{extra}")
        else:
            lines.append(f"t={s.get('t')} {s.get('_kind')} "
                          f"sig={s.get('sig')} pid={s.get('pid')} "
                          f"name={s.get('name')}")
    for k in life["kills"]:
        if "target" in k:
            lines.append(f"t={k.get('t')} kill sig={k.get('sig')} "
                          f"target={k.get('target')} name={k.get('name')} "
                          f"from={k.get('from_name')}({k.get('from')})")
        else:
            lines.append(f"t={k.get('t')} kill-victim sig={k.get('sig')} "
                          f"pid={k.get('pid')} name={k.get('name')}")
    for r in life["reaps"]:
        lines.append(f"t={r.get('t')} reap child={r.get('child')} "
                      f"name={r.get('name')} code={r.get('code')} "
                      f"sig={r.get('sig')}")
    return lines


def lifecycle_verdict(life: dict) -> list[str]:
    """Answer the crash/hang questions directly from the trace.

    A reader should not have to infer "no content process died" from an
    absence of lines: this prints the *conclusion* and the count that
    supports it, so a future run that does show a death is a visible
    difference rather than a silent one.
    """
    if not life.get("armed"):
        return []
    out = []

    def is_content(name: str) -> bool:
        return is_content_comm(name)

    content_pids = sorted({
        e.get("pid") for e in life["exits"] if e.get("pid")
        and is_content(e.get("name", ""))})
    content_kills = [k for k in life["kills"]
                     if is_content(k.get("name", ""))]
    content_sigs = [s for s in life["signals"]
                    if is_content(s.get("name", "")) and
                    s.get("_kind") in ("signal", "signal-handled")]
    content_faults = [s for s in life["signals"]
                      if is_content(s.get("name", "")) and
                      s.get("_kind") == "fault-site"]
    content_reaps = [r for r in life["reaps"]
                     if is_content(r.get("name", ""))]

    # 1. Did a content process exit, and was it signalled?
    if not life["exits"]:
        out.append("no process exit recorded at all")
    elif content_pids:
        for e in life["exits"]:
            if e.get("pid") in content_pids:
                out.append(f"CONTENT EXIT pid={e.get('pid')} "
                           f"name={e.get('name')} sig={e.get('sig')} "
                           f"how={e.get('how')} t={e.get('t')}")
    else:
        out.append(f"no content-process exit "
                   f"({len(life['exits'])} exit record(s), all non-content)")

    # 2. Was a content process killed, and by whom?
    if content_kills:
        for k in content_kills:
            out.append(f"CONTENT KILL sig={k.get('sig')} "
                       f"target={k.get('target')} name={k.get('name')} "
                       f"from={k.get('from_name')}")
    else:
        out.append(f"no content-process kill "
                   f"({len(life['kills'])} kill/kill-victim record(s))")

    # 3. Did a content process take a signal or fault, contained or not?
    if content_sigs:
        for s in content_sigs:
            out.append(f"CONTENT SIGNAL sig={s.get('sig')} "
                       f"pid={s.get('pid')} name={s.get('name')} "
                       f"kind={s.get('kind', s.get('_kind'))} "
                       f"rip={s.get('rip', s.get('interrupted_rip'))}")
    else:
        out.append(f"no content-process signal "
                   f"({len(life['signals'])} signal record(s) total)")
    if content_faults:
        for s in content_faults:
            out.append(f"CONTENT FAULT ip={s.get('ip')} "
                       f"file={s.get('file')} fileoff={s.get('fileoff')}")
    else:
        out.append("no content-process fault-site record")

    # 4. Was the content process reaped, i.e. did the parent notice?
    if content_reaps:
        for r in content_reaps:
            out.append(f"CONTENT REAP child={r.get('child')} "
                       f"code={r.get('code')} sig={r.get('sig')}")
    else:
        out.append("no content-process reap (the parent never collected a "
                   "dead content child)")
    return out


def lifecycle_content_pids(blob: bytes) -> list[dict]:
    """Every content-process leader pid that ever appears in the transcript.

    A `Content` name in any line (spawn, census, sandbox probe) is recorded
    with the first guest-uptime tick seen, so a *replacement* content process
    shows up as a second pid rather than being invisible.

    Identity is the **pid**, not `(pid, name)`: the same content process
    renames itself `Web Content` -> `file:// Content` at document handoff, and
    keying on the pair split one process into two "pids" and doubled every
    content row in the report.  `names` keeps every name observed for that pid
    so the rename is still visible.

    The `t=` field is anchored to a `lt-diag t=<digits>` prefix.  A generic
    `key=value` scan reads `t=130780 census` on a census line (the census
    carries both the `t=` prefix and its own `ts=`), which silently left
    `first_t` empty and would have hidden *when* a replacement appeared.
    """
    seen: dict[int, dict] = {}
    for line in blob.decode("utf-8", "replace").splitlines():
        # Scalar fields only: `pid=83` never runs into the next token.
        fields = dict(re.findall(r"(?:^|[\s(])(\w+)=(\d+)(?=\s|$)", line))
        name_m = re.search(r"(?:^|\s)name=([^=]*?)(?=\s+\w+=|\s*$)", line)
        name = name_m.group(1) if name_m else ""
        if not name:
            # A `rename` record names the process with `to=` instead of
            # `name=`.  Without this a content leader that appears only in its
            # rename line (a respawn followed immediately by handoff) would be
            # invisible to the pid census.
            to_m = re.search(r"(?:^|\s)to=([^=]*?)(?=\s+\w+=|\s*$)", line)
            if to_m:
                name = to_m.group(1)
        if not is_content_comm(name):
            continue
        # SANDBOX-PROC lines use the same `pid=`/`tgid=`/`name=` shape.
        pid = fields.get("pid")
        if not pid:
            continue
        pid = int(pid)
        rec = seen.setdefault(pid, {"pid": pid, "name": name,
                                    "tgid": int(fields["tgid"])
                                    if fields.get("tgid") else None,
                                    "names": [], "first_t": None, "lines": 0})
        if name not in rec["names"]:
            rec["names"].append(name)
        # Report the most specific name observed, so a replaced process that
        # kept `Web Content` is described the same way as a `file:// Content`
        # one.  The first name is the pre-handoff one.
        if name != rec["name"]:
            rec["name"] = name
        rec["lines"] += 1
        # New format carries the uptime in a `lt-diag t=` prefix; the older
        # one put an inline `t=` on census rows only.
        t_m = re.match(r"lt-diag t=(\d+) ", line)
        if not t_m:
            inline = re.search(r"(?:^|\s)t=(\d+)(?=\s|$)", line)
            t_m = inline
        if t_m and rec["first_t"] is None:
            rec["first_t"] = int(t_m.group(1))
    return sorted(seen.values(), key=lambda r: r["pid"])


def window_launch_cmd(url: str, singleprocess: bool = False,
                      nosandbox: bool = False, gfxlog: bool = False,
                      ipcdiag: bool = False, audio: bool = False,
                      gpu: bool = False, profile: str = PROFILE) -> str:
    mode = ""
    if singleprocess:
        mode = "--ferrum-singleprocess "
    elif nosandbox:
        mode = "--ferrum-no-content-sandbox "
    if gfxlog:
        mode += "--ferrum-gfxlog "
    if ipcdiag:
        mode += "--ferrum-ipcdiag "
    if audio:
        mode += "--ferrum-audio "
    if gpu:
        mode += "--ferrum-gpu "
    return ("linux-spawn /disk/bin/moz-launch " + mode
            + "/disk/firefox/firefox-bin "
            "--no-remote --width 1024 --height 720 "
            f"--profile {profile} {url}")


# Both window stages use the default multi-process launcher.  about:blank
# proves the content sandbox solo; the local-page gate must prove the same
# live content process while the fixture's red/green/blue/white/text pixels
# are present.  `--ferrum-singleprocess` remains a diagnostic fallback in
# moz_launch.c but is not reachable from either gate.
WINDOW_LAUNCH_CMD = window_launch_cmd("about:blank")
# Diagnostic A/B only: FERRUM_FIREFOX_PAGE_SINGLEPROCESS=1 reproduces the
# pre-e10s fallback on the same image.  The gate itself is always the default
# multi-process launcher, so a single-process paint is never a gate pass.
if os.environ.get("FERRUM_FIREFOX_PAGE_SINGLEPROCESS") == "1":
    WINDOW_PAGE_LAUNCH_CMD = window_launch_cmd(WINDOW_PAGE_URL,
                                               singleprocess=True)
elif os.environ.get("FERRUM_FIREFOX_PAGE_NOSANDBOX") == "1":
    # Diagnostic A/B: e10s stays on (a separate content process), the sandbox
    # does not.  Never a gate pass.
    WINDOW_PAGE_LAUNCH_CMD = window_launch_cmd(WINDOW_PAGE_URL, nosandbox=True)
elif (os.environ.get("FERRUM_FIREFOX_PAGE_GFXLOG") == "1"
      and os.environ.get("FERRUM_FIREFOX_PAGE_IPCDIAG") == "1"):
    # Diagnostic: both channels in one boot.  The two flags are independent in
    # moz_launch, so the combined case is the only way to correlate Gecko's
    # own per-process log with the kernel's syscall-level park record from the
    # same run.  Still a failing pixel proof, never a gate pass.
    WINDOW_PAGE_LAUNCH_CMD = window_launch_cmd(WINDOW_PAGE_URL, gfxlog=True,
                                               ipcdiag=True)
elif os.environ.get("FERRUM_FIREFOX_PAGE_GFXLOG") == "1":
    # Diagnostic: normal multi-process sandboxed launch plus Gecko graphics
    # logging.  Produces a failing run, but its serial log explains why the
    # content process never renders.
    WINDOW_PAGE_LAUNCH_CMD = window_launch_cmd(WINDOW_PAGE_URL, gfxlog=True)
elif os.environ.get("FERRUM_FIREFOX_PAGE_IPCDIAG") == "1":
    # Diagnostic: the default multi-process sandboxed launch, unchanged, with
    # the kernel's bounded IPC tracing armed through the launcher.  The stage
    # still fails its pixel proof (the tracing does not change behaviour); its
    # serial log answers "did the parent send, and what is the child parked
    # on?".  Never a gate pass.
    WINDOW_PAGE_LAUNCH_CMD = window_launch_cmd(WINDOW_PAGE_URL, ipcdiag=True)
else:
    WINDOW_PAGE_LAUNCH_CMD = window_launch_cmd(WINDOW_PAGE_URL)
# The audio gate is a normal sandboxed e10s launch plus the explicit
# PULSE_SERVER/PULSE_COOKIE environment; never a single-process/no-sandbox
# path.
WINDOW_AUDIO_LAUNCH_CMD = window_launch_cmd(AUDIO_PAGE_URL, audio=True)
WINDOW_COMPOSITOR_CMD = (
    "linux-spawn /disk/bin/wayland-shipped --socket /run/wayland-0")

# Any of these is a hard FAIL for the non-headless stage, even if a later
# marker appears.  They name the exact fallbacks/limitations M1 forbids.
WINDOW_FAILURES = (
    (b"*** You are running in headless mode.", "headless banner"),
    (b"MOZ_HEADLESS=1", "MOZ_HEADLESS=1 in the launched environment"),
    (b"Error: Failed to open Wayland display, fallback to X11.",
     "X11 fallback"),
    (b"Failed to open Wayland display", "Wayland display open failure"),
    (b"WAYLAND-ERROR", "compositor protocol error"),
    (b"WaylandShmPool: Unable to allocate shared memory",
     "Wayland shm allocation failure"),
    (b"Failed to create wl_buffer", "wl_buffer creation failure"),
    (b"MOZ_CRASH", "Firefox crash marker"),
    (b"SIGSEGV", "SIGSEGV"),
    (b"SIGABRT", "SIGABRT"),
    (b"MOZ-LAUNCH-EXEC-FAIL", "launcher exec failure"),
    (b"MOZ-LAUNCH-ENV-FAIL", "launcher environment failure"),
    (b"MOZ-LAUNCH-SANDBOX-FAIL", "launcher sandbox environment failure"),
    (b"MOZ-LAUNCH-PREFS-FAIL", "launcher prefs failure"),
    (b"WARNING! Disabling sandbox for debugging purposes",
     "libmozsandbox disabled itself"),
    (b"$MOZ_DEFAULT_PREFS", "default-prefs parse error"),
)


def window_failure(blob: bytes) -> str | None:
    for needle, label in WINDOW_FAILURES:
        if needle in blob:
            pos = blob.find(needle)
            tail = blob[max(0, pos - 200):pos + 400].decode("utf-8", "replace")
            return f"{label}: {needle.decode(errors='replace')}\n...{tail}..."
    return None


def window_sandbox_proof(blob: bytes, status_out: bytes) -> dict:
    """Require real content-sandbox evidence, not just a started Firefox.

    The launched environment must not contain the old content/e10s disables,
    libmozsandbox must log its seccomp setup, and the live kernel
    /proc/<pid>/status read must show a content task with Seccomp: 2 and
    NoNewPrivs: 1.  NSpid is recorded so a future pid namespace is visible.
    """
    if WINDOW_SANDBOX_MARKER not in blob:
        raise Fail("sandbox: launcher did not report a content/e10s-enabled "
                   "environment:\n" + blob.decode("utf-8", "replace")[-6000:])
    # The serial transcript includes the staged user.js, whose explanatory
    # comments may name the old environment variable.  Only an actual
    # non-comment occurrence is a leak into the launched process; the enabled
    # launcher marker above already asserts the live environment.
    leaked = [ln for ln in blob.splitlines()
              if b"MOZ_DISABLE_CONTENT_SANDBOX=1" in ln
              and not ln.lstrip().startswith(b"//")]
    if leaked:
        raise Fail("sandbox: MOZ_DISABLE_CONTENT_SANDBOX=1 reached the "
                   "launched process: " + leaked[0].decode("utf-8", "replace"))
    for marker in WINDOW_SANDBOX_LOG_MARKERS:
        if marker not in blob:
            raise Fail(f"sandbox: missing MOZ_SANDBOX_LOGGING marker "
                       f"{marker!r}:\n"
                       + blob.decode("utf-8", "replace")[-6000:])
    procs = []
    for line in status_out.splitlines():
        m = re.match(rb"SANDBOX-PROC pid=(\d+) tgid=(\d+) name=(.*?) "
                     rb"seccomp=2 nnp=(-?\d+) nspid=(\S+)", line)
        if not m:
            continue
        pid = int(m.group(1))
        tgid = int(m.group(2))
        name = m.group(3).decode("utf-8", "replace")
        nnp = int(m.group(4))
        nspid = m.group(5).decode("utf-8", "replace")
        if not name or name == "?":
            raise Fail(f"sandbox: task {pid} has no task name")
        procs.append({"pid": pid, "tgid": tgid, "name": name, "seccomp": 2,
                      "no_new_privs": nnp, "nspid": nspid})
    if not procs:
        raise Fail("sandbox: no /proc/<pid>/status with Seccomp: 2 was "
                   "observed for any Firefox process:\n"
                   + status_out.decode("utf-8", "replace")[-6000:])
    # The security boundary is the content-process leader (tgid == pid, name
    # ending in "Content"), not its worker threads.  Firefox applies the
    # filter to the whole thread group with TSYNC, but PR_SET_NO_NEW_PRIVS is
    # per-thread on Linux, so worker threads legitimately report nnp=0 while
    # the leader that installed the filter reports nnp=1.
    task_count = len(procs)
    content = [p for p in procs
               if p["pid"] == p["tgid"] and is_content_comm(p["name"])]
    if not content:
        names = sorted({p["name"] for p in procs})
        raise Fail("sandbox: no Firefox content-process leader (tgid==pid, "
                   f"name 'Web Content'/'Isolated Web Co') in {names}:\n"
                   + status_out.decode("utf-8", "replace")[-6000:])
    for p in content:
        if p["no_new_privs"] != 1:
            raise Fail(f"sandbox: content process {p['pid']} ({p['name']}) "
                       f"NoNewPrivs={p['no_new_privs']}, expected 1")
        if str(p["pid"]) not in p["nspid"].split(","):
            raise Fail(f"sandbox: content process {p['pid']} NSpid="
                       f"{p['nspid']} does not include the outer pid")
    procs = content
    # Log lines are evidence too (MOZ_SANDBOX_LOGGING=1).  Keep a bounded set
    # in the JSON report; denial lines are not fatal by themselves (optional
    # paths probe by design) but are visible for review.
    lines = [ln.decode("utf-8", "replace") for ln in
             re.findall(rb"(?m)^[^\r\n]*Sandbox: [^\r\n]*", blob)]
    if len(lines) > 80:
        lines = lines[:80]
    denials = [ln.decode("utf-8", "replace") for ln in
               re.findall(rb"(?m)^[^\r\n]*SandboxBroker: denied[^\r\n]*",
                          blob)]
    if len(denials) > 40:
        denials = denials[:40]
    if any("Killing process" in ln for ln in lines):
        raise Fail("sandbox: a seccomp violation killed a thread:\n"
                   + "\n".join(lines[-20:]))
    return {"content_processes": procs,
            "sandboxed_tasks": task_count, "log_lines": lines,
            "broker_denials": denials,
            "env_marker": WINDOW_SANDBOX_MARKER.decode(),
            "logging": "MOZ_SANDBOX_LOGGING=1"}


def window_toplevel(blob: bytes) -> dict:
    """Return the Firefox xdg_toplevel, its title/app_id and latest map."""
    tops = list(re.finditer(
        rb"WAYLAND-TOPLEVEL client=(\d+) id=(\d+) surface=(\d+) "
        rb"x=(-?\d+) y=(-?\d+)", blob))
    if not tops:
        raise Fail("window: no WAYLAND-TOPLEVEL:\n"
                   + blob.decode("utf-8", "replace")[-8000:])
    titles = {}
    for m in re.finditer(
            rb'WAYLAND-TITLE client=(\d+) id=(\d+) title="([^"]*)"', blob):
        titles[(int(m.group(1)), int(m.group(2)))] = m.group(3)
    appids = {}
    for m in re.finditer(
            rb'WAYLAND-APPID client=(\d+) id=(\d+) app_id="([^"]*)"', blob):
        appids[(int(m.group(1)), int(m.group(2)))] = m.group(3)
    maps = {}
    for m in re.finditer(
            rb"WAYLAND-MAP client=(\d+) surface=(\d+) x=(-?\d+) y=(-?\d+) "
            rb"w=(\d+) h=(\d+) scale=(\d+)", blob):
        key = (int(m.group(1)), int(m.group(2)))
        maps[key] = (int(m.group(3)), int(m.group(4)),
                     int(m.group(5)), int(m.group(6)))
    # A page load can create or update more than one toplevel.  Choose the
    # largest *mapped* Firefox toplevel (title Mozilla Firefox or app_id
    # firefox) instead of the last protocol event, which may be a tiny helper
    # surface without a buffer.
    candidates = []
    matched = 0
    for m in tops:
        key = (int(m.group(1)), int(m.group(2)))
        if titles.get(key) != b"Mozilla Firefox" \
                and appids.get(key) != b"firefox":
            continue
        matched += 1
        surface = int(m.group(3))
        rect = maps.get((key[0], surface))
        if rect is not None:
            candidates.append((m, key, rect))
    if not candidates:
        if matched:
            raise Fail("window: Firefox toplevel has no WAYLAND-MAP:\n"
                       + blob.decode("utf-8", "replace")[-8000:])
        raise Fail("window: no xdg_toplevel with a TITLE marker and "
                   "app_id 'firefox':\n"
                   + blob.decode("utf-8", "replace")[-8000:])
    m, key, rect = max(candidates, key=lambda c: c[2][2] * c[2][3])
    surface = int(m.group(3))
    top = {
        "client": key[0],
        "toplevel_id": key[1],
        "surface": surface,
        "x": int(m.group(4)),
        "y": int(m.group(5)),
        "title": titles.get(key, b"").decode("utf-8", "replace"),
        "app_id": appids.get(key, b"").decode("utf-8", "replace"),
        "rect": rect,
    }
    # Both protocol markers are part of the window proof, for the blank and
    # page stages alike.  An empty TITLE/APPID marker is not a real toplevel.
    if not top["title"] or not top["app_id"]:
        raise Fail("window: xdg_toplevel is missing a non-empty TITLE or "
                   f"APPID marker: {top}")
    return top


def window_required_markers(blob: bytes) -> dict:
    missing = []
    for iface, version in ((b"wl_compositor", 4), (b"wl_shm", 1),
                           (b"wl_seat", 5), (b"wl_output", 3),
                           (b"xdg_wm_base", 1)):
        pat = (rb"WAYLAND-BIND client=\d+ name=\d+ interface=" + iface
               + rb" version=(\d+) id=\d+")
        versions = [int(m.group(1)) for m in re.finditer(pat, blob)]
        if not versions or max(versions) < version:
            missing.append(f"{iface.decode()} >= v{version} (saw {versions})")
    if not re.search(rb"WAYLAND-SEAT client=\d+ caps=3 "
                     rb"pointer=(?:1|true) keyboard=(?:1|true)", blob):
        missing.append("WAYLAND-SEAT caps=3 pointer=1 keyboard=1")
    if not re.search(rb"WAYLAND-OUTPUT client=\d+ mode=1280x800", blob):
        missing.append("WAYLAND-OUTPUT mode=1280x800")
    if not re.search(rb"WAYLAND-KEYMAP client=\d+ format=1 size=%d\b"
                     % WINDOW_XKB_SIZE, blob):
        missing.append(f"WAYLAND-KEYMAP size={WINDOW_XKB_SIZE}")
    if not re.search(rb"WAYLAND-ACK client=\d+ xdg=\d+ serial=\d+", blob):
        missing.append("WAYLAND-ACK")
    if not re.search(rb"WAYLAND-COMMIT client=\d+ surface=\d+ buffer=\d+ "
                     rb"\d+x\d+ attach=-?\d+,-?\d+ pos=-?\d+,-?\d+ z=\d+ "
                     rb"serial=\d+", blob):
        missing.append("WAYLAND-COMMIT")
    if not re.search(rb"WAYLAND-MAP client=\d+ surface=\d+ x=-?\d+ y=-?\d+ "
                     rb"w=\d+ h=\d+ scale=\d+", blob):
        missing.append("WAYLAND-MAP")
    return {"missing": missing,
            "bindings": {i.decode(): [int(m.group(1)) for m in re.finditer(
                rb"WAYLAND-BIND client=\d+ name=\d+ interface=" + i
                + rb" version=(\d+) id=\d+", blob)]
                for i in (b"wl_compositor", b"wl_shm", b"wl_seat",
                          b"wl_output", b"xdg_wm_base")}}


def near_white(r: int, g: int, b: int) -> bool:
    return r >= WINDOW_NEAR_WHITE and g >= WINDOW_NEAR_WHITE \
        and b >= WINDOW_NEAR_WHITE


def window_pixel_proof(ppm: str, rect: tuple[int, int, int, int]) -> dict:
    """Check the QMP scanout against the mapped Firefox toplevel.

    The lower 60% of the *visible* toplevel must be near-white (about:blank),
    and the top chrome band must contain non-white pixels (a rendered Firefox
    toolbar/tab strip).  When the window does not cover the output, the area
    outside the rectangle must also contain non-white desktop pixels.  A
    full-white frame with no mapped toplevel cannot reach this function: the
    caller requires WAYLAND-TOPLEVEL + WAYLAND-MAP first.
    """
    sw, sh, px = w.read_ppm(ppm)
    if (sw, sh) != (1280, 800):
        raise Fail(f"window: QMP scanout is {sw}x{sh}, expected 1280x800")
    x, y, ww, hh = rect
    if ww < WINDOW_MIN_W or hh < WINDOW_MIN_H:
        raise Fail(f"window: mapped toplevel {ww}x{hh} is smaller than "
                   f"{WINDOW_MIN_W}x{WINDOW_MIN_H}")
    vx0, vy0 = max(0, x), max(0, y)
    vx1, vy1 = min(sw, x + ww), min(sh, y + hh)
    vw, vh = vx1 - vx0, vy1 - vy0
    if vw <= 0 or vh <= 0:
        raise Fail(f"window: mapped toplevel {ww}x{hh} at {x},{y} is entirely "
                   f"outside the {sw}x{sh} scanout")
    if vw * vh < WINDOW_MIN_W * WINDOW_MIN_H:
        raise Fail(f"window: only {vw}x{vh} of the toplevel is visible, "
                   f"expected at least {WINDOW_MIN_W}x{WINDOW_MIN_H}")

    def scan(x0: int, y0: int, x1: int, y1: int) -> tuple[int, int]:
        total = white = 0
        for yy in range(y0, y1):
            base = yy * sw
            for xx in range(x0, x1):
                o = (base + xx) * 3
                total += 1
                if near_white(px[o], px[o + 1], px[o + 2]):
                    white += 1
        return total, white

    content_y0 = vy0 + int(vh * (1.0 - WINDOW_CONTENT_BAND))
    content_total, content_white = scan(vx0, content_y0, vx1, vy1)
    content_frac = content_white / max(1, content_total)
    chrome_y1 = vy0 + max(1, int(vh * WINDOW_CHROME_BAND))
    chrome_total, chrome_white = scan(vx0, vy0, vx1, chrome_y1)
    chrome_nonwhite = chrome_total - chrome_white
    chrome_frac = chrome_nonwhite / max(1, chrome_total)
    whole_total, whole_white = scan(vx0, vy0, vx1, vy1)
    whole_nonwhite_frac = (whole_total - whole_white) / max(1, whole_total)

    outside_total = sw * sh - vw * vh
    outside_nonwhite = 0
    if outside_total:
        for yy in range(sh):
            base = yy * sw
            for xx in range(sw):
                if vx0 <= xx < vx1 and vy0 <= yy < vy1:
                    continue
                o = (base + xx) * 3
                if not near_white(px[o], px[o + 1], px[o + 2]):
                    outside_nonwhite += 1
    outside_frac = outside_nonwhite / max(1, outside_total)

    if content_frac < WINDOW_CONTENT_FRACTION:
        raise Fail(f"window: lower {int(WINDOW_CONTENT_BAND * 100)}% of the "
                   f"mapped toplevel is only {content_frac * 100:.2f}% "
                   f"near-white; expected > {WINDOW_CONTENT_FRACTION * 100:.0f}%")
    if chrome_frac < WINDOW_CHROME_FRACTION and whole_nonwhite_frac < 0.01:
        raise Fail(f"window: no Firefox chrome pixels inside the mapped "
                   f"toplevel (top band non-white {chrome_frac * 100:.2f}%, "
                   f"whole {whole_nonwhite_frac * 100:.2f}%)")
    if outside_total >= 0.05 * sw * sh and outside_frac < WINDOW_OUTSIDE_FRACTION:
        raise Fail(f"window: outside the mapped toplevel is "
                   f"{outside_frac * 100:.2f}% non-white; a white frame with "
                   "no real window is a fail")
    return {
        "scanout": [sw, sh],
        "rect": [x, y, ww, hh],
        "visible": [vx0, vy0, vw, vh],
        "content_band": [content_y0, vy1],
        "content_near_white_pct": round(100.0 * content_frac, 2),
        "chrome_band": [vy0, chrome_y1],
        "chrome_nonwhite_pct": round(100.0 * chrome_frac, 2),
        "whole_nonwhite_pct": round(100.0 * whole_nonwhite_frac, 2),
        "outside_pixels": outside_total,
        "outside_nonwhite_pct": round(100.0 * outside_frac, 2),
        "ppm": ppm,
    }


def window_page_blocks_proof(ppm: str, rect: tuple[int, int, int, int]) -> dict:
    """Diagnostic-only proof for the no-text fixture.

    Counts the three saturated blocks inside the visible toplevel without
    requiring the white text band, so a run can answer "do colour blocks in a
    content process reach the screen?" independently of fonts.
    """
    sw, sh, px = w.read_ppm(ppm)
    if (sw, sh) != (1280, 800):
        raise Fail(f"window-page: QMP scanout is {sw}x{sh}, expected 1280x800")
    x, y, ww, hh = rect
    vx0, vy0 = max(0, x), max(0, y)
    vx1, vy1 = min(sw, x + ww), min(sh, y + hh)
    wants = {"red": WINDOW_PAGE_RED, "green": WINDOW_PAGE_GREEN,
             "blue": WINDOW_PAGE_BLUE}
    counts = {n: 0 for n in wants}
    area = 0
    for yy in range(vy0, vy1):
        base = yy * sw
        for xx in range(vx0, vx1):
            o = (base + xx) * 3
            r, g, b = px[o], px[o + 1], px[o + 2]
            area += 1
            for n, want in wants.items():
                if (abs(r - want[0]) <= WINDOW_PAGE_TOL
                        and abs(g - want[1]) <= WINDOW_PAGE_TOL
                        and abs(b - want[2]) <= WINDOW_PAGE_TOL):
                    counts[n] += 1
    need = max(1, int(area * 0.01))
    short = {n: c for n, c in counts.items() if c < need}
    if short:
        raise Fail("window-page: no-text blocks missing inside the visible "
                   f"toplevel: got {counts}, need >= {need} px each")
    return {"blocks": counts, "visible_px": area}


def window_page_pixel_stats(ppm: str, rect: tuple[int, int, int, int]) -> dict:
    """Measure the page-specific pixel evidence without asserting a PASS.

    Diagnostic-only: on FAIL the gate's JSON must carry the measured
    red/green/blue/near-white/text numbers, otherwise a zero-pixel failure is
    indistinguishable from "the checker never ran".  Uses exactly the counting
    rules of window_page_pixel_proof; it never converts a failure into a PASS.
    """
    sw, sh, px = w.read_ppm(ppm)
    x, y, ww, hh = rect
    vx0, vy0 = max(0, x), max(0, y)
    vx1, vy1 = min(sw, x + ww), min(sh, y + hh)
    vw, vh = max(0, vx1 - vx0), max(0, vy1 - vy0)
    names = ("red", "green", "blue")
    wants = (WINDOW_PAGE_RED, WINDOW_PAGE_GREEN, WINDOW_PAGE_BLUE)
    counts = {n: 0 for n in names}
    halves = tuple(tuple(c // 2 for c in want) for want in wants)
    half_counts = {n: 0 for n in names}
    white = text = 0
    row_colored: dict[int, int] = {}

    def close(r: int, g: int, b: int, want: tuple[int, int, int]) -> bool:
        return (abs(r - want[0]) <= WINDOW_PAGE_TOL
                and abs(g - want[1]) <= WINDOW_PAGE_TOL
                and abs(b - want[2]) <= WINDOW_PAGE_TOL)

    def half_tinted(r: int, g: int, b: int,
                    want: tuple[int, int, int]) -> bool:
        """The 50%-backdrop variant of `want`, with its own channel leading.

        A plain per-channel tolerance also matches the dark Firefox chrome
        (24,32,40) against half-green (0,80,0); that produced a misleading
        "half intensity" diagnostic on a completely unpainted page.  Require
        the same channel dominance as the full colour.
        """
        if not close(r, g, b, want):
            return False
        lead = want.index(max(want))
        vals = (r, g, b)
        others = [vals[i] for i in range(3) if i != lead]
        return vals[lead] > max(others) + 40

    for yy in range(vy0, vy1):
        base = yy * sw
        rowcount = 0
        for xx in range(vx0, vx1):
            o = (base + xx) * 3
            r, g, b = px[o], px[o + 1], px[o + 2]
            if near_white(r, g, b):
                white += 1
            elif r <= WINDOW_PAGE_TEXT_MAX \
                    and g <= WINDOW_PAGE_TEXT_MAX and b <= WINDOW_PAGE_TEXT_MAX:
                text += 1
            for name, want in zip(names, wants):
                if close(r, g, b, want):
                    counts[name] += 1
                    rowcount += 1
                    break
            else:
                for name, half in zip(names, halves):
                    if half_tinted(r, g, b, half):
                        half_counts[name] += 1
                        break
        row_colored[yy] = rowcount
    total = max(1, vw * vh)
    block_rows = [yy for yy, n in row_colored.items()
                  if n >= max(8, int(vw * WINDOW_PAGE_ROW_FRACTION))]
    return {
        "scanout": [sw, sh],
        "rect": list(rect),
        "visible": [vx0, vy0, vw, vh],
        "visible_px": vw * vh,
        "blocks": {n: {"pixels": counts[n],
                       "pct_visible": round(100.0 * counts[n] / total, 2),
                       "half_intensity_pixels": half_counts[n]}
                   for n in names},
        "near_white_pixels": white,
        "near_white_pct": round(100.0 * white / total, 2),
        "dark_text_pixels": text,
        "block_rows": ([min(block_rows), max(block_rows)]
                       if block_rows else None),
    }


def window_page_pixel_proof(ppm: str, rect: tuple[int, int, int, int]) -> dict:
    """Check the local page inside the mapped Firefox toplevel.

    This is the page-specific gate; the about:blank near-white proof above is
    unchanged.  `tests/firefox/window-page.html` is a fixed local fixture:

      * a white band with large black text (30vh), then
      * three equal #d00000/#00a000/#0000d0 blocks (70vh).

    PASS requires each expected block colour (with a per-channel tolerance) to
    cover a real area inside the visible toplevel, the three blocks in
    left-to-right red/green/blue order at the same vertical band, and a
    near-white band with dark text pixels immediately above the blocks.  A
    chrome-only window, a white window, or three stray pixels cannot pass.
    """
    sw, sh, px = w.read_ppm(ppm)
    if (sw, sh) != (1280, 800):
        raise Fail(f"window-page: QMP scanout is {sw}x{sh}, expected 1280x800")
    x, y, ww, hh = rect
    if ww < WINDOW_MIN_W or hh < WINDOW_MIN_H:
        raise Fail(f"window-page: mapped toplevel {ww}x{hh} is smaller than "
                   f"{WINDOW_MIN_W}x{WINDOW_MIN_H}")
    vx0, vy0 = max(0, x), max(0, y)
    vx1, vy1 = min(sw, x + ww), min(sh, y + hh)
    vw, vh = vx1 - vx0, vy1 - vy0
    if vw <= 0 or vh <= 0:
        raise Fail(f"window-page: mapped toplevel {ww}x{hh} at {x},{y} is "
                   f"entirely outside the {sw}x{sh} scanout")
    if vw * vh < WINDOW_MIN_W * WINDOW_MIN_H:
        raise Fail(f"window-page: only {vw}x{vh} of the toplevel is visible, "
                   f"expected at least {WINDOW_MIN_W}x{WINDOW_MIN_H}")

    def close(r: int, g: int, b: int, want: tuple[int, int, int]) -> bool:
        return (abs(r - want[0]) <= WINDOW_PAGE_TOL
                and abs(g - want[1]) <= WINDOW_PAGE_TOL
                and abs(b - want[2]) <= WINDOW_PAGE_TOL)

    def half_tinted(r: int, g: int, b: int,
                    want: tuple[int, int, int]) -> bool:
        """Match a 50%-dimmed block without matching dark neutral chrome.

        A plain tolerance matches the chrome colour (24,32,40) against
        half-green (0,80,0), which reported a bogus "half intensity" result
        for a page with zero paint.  The leading channel must still lead.
        """
        if not close(r, g, b, want):
            return False
        lead = want.index(max(want))
        vals = (r, g, b)
        return vals[lead] > max(vals[i] for i in range(3) if i != lead) + 40

    names = ("red", "green", "blue")
    wants = (WINDOW_PAGE_RED, WINDOW_PAGE_GREEN, WINDOW_PAGE_BLUE)
    counts = {n: 0 for n in names}
    # Firefox's first-run Terms-of-Use/data-reporting window-modal dialog has
    # a 50% black backdrop.  If that regresses, the page still paints at half
    # intensity; count the halves so the failure names the real cause instead
    # of reporting "0 red pixels".
    halves = tuple(tuple(c // 2 for c in want) for want in wants)
    half_counts = {n: 0 for n in names}
    sumx = {n: 0 for n in names}
    sumy = {n: 0 for n in names}
    minx = {n: sw for n in names}
    maxx = {n: -1 for n in names}
    miny = {n: sh for n in names}
    maxy = {n: -1 for n in names}
    row_colored: dict[int, int] = {}
    for yy in range(vy0, vy1):
        base = yy * sw
        rowcount = 0
        for xx in range(vx0, vx1):
            o = (base + xx) * 3
            r, g, b = px[o], px[o + 1], px[o + 2]
            if near_white(r, g, b):
                continue
            matched = False
            for name, want in zip(names, wants):
                if close(r, g, b, want):
                    counts[name] += 1
                    sumx[name] += xx
                    sumy[name] += yy
                    minx[name] = min(minx[name], xx)
                    maxx[name] = max(maxx[name], xx)
                    miny[name] = min(miny[name], yy)
                    maxy[name] = max(maxy[name], yy)
                    rowcount += 1
                    matched = True
                    break
            if not matched:
                for name, half in zip(names, halves):
                    if half_tinted(r, g, b, half):
                        half_counts[name] += 1
                        break
        row_colored[yy] = rowcount

    total = vw * vh
    need = max(WINDOW_PAGE_MIN_PIXELS, int(total * WINDOW_PAGE_MIN_FRACTION))
    for name in names:
        if counts[name] < need:
            if half_counts[name] >= need:
                raise Fail(
                    f"window-page: {name} is only at half intensity "
                    f"({half_counts[name]} pixels near "
                    f"{halves[names.index(name)]}); the page is under the "
                    "50% window-modal backdrop (check the first-run "
                    "termsofuse/data-reporting bypass prefs)")
            raise Fail(f"window-page: only {counts[name]} {name} pixels inside "
                       f"the {vw}x{vh} visible toplevel; expected at least "
                       f"{need} ({WINDOW_PAGE_MIN_FRACTION * 100:.1f}%)")

    # The blocks share one top edge and are ordered red, green, blue.
    block_rows = [yy for yy, n in row_colored.items()
                  if n >= max(8, int(vw * WINDOW_PAGE_ROW_FRACTION))]
    if not block_rows:
        raise Fail("window-page: no row inside the toplevel contains enough "
                   "red/green/blue block pixels")
    block_top = min(block_rows)
    if block_top + int(vh * 0.15) > vy1:
        raise Fail(f"window-page: colour blocks start at y={block_top}, "
                   f"leaving too little visible height inside {vy0}..{vy1}")

    centers = {n: (sumx[n] / counts[n], sumy[n] / counts[n]) for n in names}
    rx, gx, bx = (centers[n][0] for n in names)
    if not (rx + vw * 0.05 < gx < bx - vw * 0.05):
        raise Fail("window-page: red/green/blue block centres are not in "
                   f"left-to-right order: red={rx:.1f} green={gx:.1f} "
                   f"blue={bx:.1f}")
    ry, gy, by = (centers[n][1] for n in names)
    if max(ry, gy, by) - min(ry, gy, by) > vh * 0.10:
        raise Fail("window-page: red/green/blue blocks are not vertically "
                   f"aligned: red={ry:.1f} green={gy:.1f} blue={by:.1f}")

    # The white band with text sits directly above the blocks.  This window is
    # independent of the Firefox chrome height (unlike a fixed top band).
    band_bot = block_top - max(2, int(vh * 0.03))
    band_top = max(vy0, block_top - int(vh * 0.22))
    if band_bot - band_top < int(vh * 0.06):
        raise Fail(f"window-page: white band {band_top}..{band_bot} is too "
                   "small inside the visible toplevel")
    band_total = band_white = band_text = 0
    for yy in range(band_top, band_bot):
        base = yy * sw
        for xx in range(vx0, vx1):
            o = (base + xx) * 3
            r, g, b = px[o], px[o + 1], px[o + 2]
            band_total += 1
            if near_white(r, g, b):
                band_white += 1
            elif (r <= WINDOW_PAGE_TEXT_MAX
                  and g <= WINDOW_PAGE_TEXT_MAX
                  and b <= WINDOW_PAGE_TEXT_MAX):
                band_text += 1
    white_frac = band_white / max(1, band_total)
    if white_frac < WINDOW_PAGE_BAND_WHITE:
        raise Fail(f"window-page: band {band_top}..{band_bot} above the "
                   f"blocks is only {white_frac * 100:.2f}% near-white; "
                   f"expected >= {WINDOW_PAGE_BAND_WHITE * 100:.0f}%")
    if band_text < WINDOW_PAGE_TEXT_MIN:
        raise Fail(f"window-page: white band has only {band_text} dark text "
                   f"pixels; expected at least {WINDOW_PAGE_TEXT_MIN}")

    return {
        "scanout": [sw, sh],
        "rect": [x, y, ww, hh],
        "visible": [vx0, vy0, vw, vh],
        "block_top": block_top,
        "block_rows": [min(block_rows), max(block_rows)],
        "blocks": {
            n: {
                "expected_rgb": list(want),
                "pixels": counts[n],
                "pct_visible": round(100.0 * counts[n] / total, 2),
                "bbox": [minx[n], miny[n], maxx[n], maxy[n]],
                "centre": [round(centers[n][0], 1),
                           round(centers[n][1], 1)],
            }
            for n, want in zip(names, wants)
        },
        "band": [band_top, band_bot],
        "band_white_pct": round(100.0 * white_frac, 2),
        "band_text_pixels": band_text,
        "ppm": ppm,
    }


def write_rgb_png(path: str, width: int, height: int, px: bytes) -> None:
    """Write an 8-bit RGB PNG without requiring Pillow."""
    def chunk(kind: bytes, data: bytes) -> bytes:
        return (struct.pack(">I", len(data)) + kind + data
                + struct.pack(">I", zlib.crc32(kind + data) & 0xFFFFFFFF))

    raw = bytearray()
    stride = width * 3
    for y in range(height):
        raw.append(0)
        raw += px[y * stride:(y + 1) * stride]
    with open(path, "wb") as f:
        f.write(b"\x89PNG\r\n\x1a\n")
        f.write(chunk(b"IHDR", struct.pack(">IIBBBBB", width, height, 8, 2,
                                           0, 0, 0)))
        f.write(chunk(b"IDAT", zlib.compress(bytes(raw), 6)))
        f.write(chunk(b"IEND", b""))


def ensure_net_certs() -> dict:
    """Create (or reuse) the gate's test CA and server certificates.

    The CA is imported into the disposable profile's NSS store with `C,,` SSL
    trust; the trusted server certificate is signed by it.  The BAD listener
    uses a self-signed certificate with the same SAN that is deliberately not
    imported.  Verification is never disabled.
    """
    os.makedirs(NET_CERT_DIR, exist_ok=True)
    paths = {
        "ca": os.path.join(NET_CERT_DIR, "ca.pem"),
        "ca_key": os.path.join(NET_CERT_DIR, "ca.key"),
        "cert": os.path.join(NET_CERT_DIR, "server.pem"),
        "key": os.path.join(NET_CERT_DIR, "server.key"),
        "bad_cert": os.path.join(NET_CERT_DIR, "bad.pem"),
        "bad_key": os.path.join(NET_CERT_DIR, "bad.key"),
        "client_cert": os.path.join(NET_CERT_DIR, "client.pem"),
        "client_key": os.path.join(NET_CERT_DIR, "client.key"),
        "client_p12": os.path.join(NET_CERT_DIR, "client.p12"),
    }

    def fresh(path: str) -> bool:
        if not os.path.isfile(path):
            return False
        r = subprocess.run(
            ["openssl", "x509", "-checkend", "86400", "-noout", "-in", path],
            capture_output=True, text=True)
        return r.returncode == 0

    if all(fresh(paths[k]) for k in ("ca", "cert", "bad_cert",
                                     "client_cert", "client_p12")):
        return paths

    for k in list(paths):
        try:
            os.unlink(paths[k])
        except OSError:
            pass
    ext = os.path.join(NET_CERT_DIR, "server.ext")
    csr = os.path.join(NET_CERT_DIR, "server.csr")
    client_ext = os.path.join(NET_CERT_DIR, "client.ext")
    client_csr = os.path.join(NET_CERT_DIR, "client.csr")
    with open(ext, "w") as f:
        f.write("basicConstraints=critical,CA:FALSE\n"
                "keyUsage=critical,digitalSignature,keyEncipherment\n"
                "extendedKeyUsage=serverAuth\n"
                "subjectAltName=IP:10.0.2.2,DNS:firefox.test\n")
    with open(client_ext, "w") as f:
        f.write("basicConstraints=critical,CA:FALSE\n"
                "keyUsage=critical,digitalSignature,keyEncipherment\n"
                "extendedKeyUsage=clientAuth\n")

    def run(args: list[str]) -> None:
        r = subprocess.run(args, capture_output=True, text=True)
        if r.returncode != 0:
            raise Fail("openssl failed: " + " ".join(args) + "\n"
                       + (r.stderr or r.stdout).strip())

    run(["openssl", "req", "-x509", "-newkey", "rsa:2048", "-sha256",
         "-days", "30", "-nodes", "-keyout", paths["ca_key"],
         "-out", paths["ca"], "-subj", "/CN=FerrumOS Window Net Test CA",
         "-addext", "basicConstraints=critical,CA:TRUE",
         "-addext", "keyUsage=critical,keyCertSign,cRLSign"])
    run(["openssl", "req", "-newkey", "rsa:2048", "-nodes",
         "-keyout", paths["key"], "-out", csr,
         "-subj", "/CN=10.0.2.2"])
    run(["openssl", "x509", "-req", "-in", csr, "-CA", paths["ca"],
         "-CAkey", paths["ca_key"], "-CAcreateserial", "-out", paths["cert"],
         "-days", "30", "-sha256", "-extfile", ext])
    run(["openssl", "req", "-x509", "-newkey", "rsa:2048", "-sha256",
         "-days", "30", "-nodes", "-keyout", paths["bad_key"],
         "-out", paths["bad_cert"], "-subj", "/CN=10.0.2.2",
         "-addext", "basicConstraints=critical,CA:FALSE",
         "-addext", "keyUsage=critical,digitalSignature,keyEncipherment",
         "-addext", "extendedKeyUsage=serverAuth",
         "-addext", "subjectAltName=IP:10.0.2.2,DNS:firefox.test"])
    run(["openssl", "req", "-newkey", "rsa:2048", "-nodes",
         "-keyout", paths["client_key"], "-out", client_csr,
         "-subj", "/CN=FerrumOS NSS Client/O=FerrumOS"])
    run(["openssl", "x509", "-req", "-in", client_csr, "-CA", paths["ca"],
         "-CAkey", paths["ca_key"], "-CAcreateserial",
         "-out", paths["client_cert"], "-days", "30", "-sha256",
         "-extfile", client_ext])
    run(["openssl", "verify", "-CAfile", paths["ca"], paths["cert"]])
    run(["openssl", "verify", "-CAfile", paths["ca"], paths["client_cert"]])
    run(["openssl", "pkcs12", "-export", "-out", paths["client_p12"],
         "-inkey", paths["client_key"], "-in", paths["client_cert"],
         "-certfile", paths["ca"], "-name", "Ferrum Client",
         "-passout", "pass:ferrum"])
    return paths


def start_net_server(certs: dict, require_client_cert: bool = False
                     ) -> tuple[subprocess.Popen, dict, str]:
    """Start the three loopback listeners and return their actual ports."""
    log_path = os.path.join(BUILD, "firefox-net-server.jsonl")
    try:
        os.unlink(log_path)
    except OSError:
        pass
    extra = []
    if require_client_cert:
        extra = ["--require-client-cert", "--client-ca", certs["ca"]]
    proc = subprocess.Popen(
        [sys.executable, NET_SERVER,
         "--root", os.path.join(ROOT, "tests", "firefox"),
         "--log", log_path,
         "--cert", certs["cert"], "--key", certs["key"],
         "--bad-cert", certs["bad_cert"], "--bad-key", certs["bad_key"]]
        + extra,
        stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
    import select
    ready_line = ""
    deadline = time.time() + 20
    while time.time() < deadline:
        r, _, _ = select.select([proc.stdout], [], [], 0.5)
        if not r:
            if proc.poll() is not None:
                break
            continue
        ready_line = proc.stdout.readline()
        if ready_line.startswith("WINDOW-NET-READY "):
            break
        ready_line = ""
    if not ready_line.startswith("WINDOW-NET-READY "):
        err = ""
        try:
            err = proc.stderr.read() if proc.poll() is not None else ""
        except Exception:
            pass
        proc.kill()
        raise Fail("window-net: fixture server did not become ready"
                   + (":\n" + err[-4000:] if err else ""))
    ready = json.loads(ready_line[len("WINDOW-NET-READY "):])
    return proc, ready, log_path


def read_net_server_log(path: str) -> list[dict]:
    out = []
    try:
        with open(path, "r", encoding="utf-8") as f:
            for line in f:
                line = line.strip()
                if line:
                    try:
                        out.append(json.loads(line))
                    except ValueError:
                        pass
    except OSError:
        pass
    return out


def window_title_seen(blob: bytes, top: dict) -> str | None:
    """Latest `WAYLAND-TITLE` for the selected Firefox toplevel, if any."""
    pat = (rb'WAYLAND-TITLE client=%d id=%d title="([^"]*)"'
           % (top["client"], top["toplevel_id"]))
    seen = None
    for m in re.finditer(pat, blob):
        seen = m.group(1).decode("utf-8", "replace")
    # Firefox appends its application name to the xdg_toplevel title
    # ("<page title> — Mozilla Firefox").  The fixture's title proof is the
    # page-controlled prefix; strip only the known browser suffix.
    if seen is not None:
        for suffix in (" — Mozilla Firefox", " - Mozilla Firefox"):
            if seen.endswith(suffix):
                seen = seen[:-len(suffix)]
                break
    return seen


# ---------------------------------------------------------------------------
# QMP pointer/keyboard input into the real Firefox toplevel
# ---------------------------------------------------------------------------

WINDOW_INPUT_FIELD = "FERRUM-IN"
WINDOW_INPUT_RED = (0xC0, 0x00, 0x00)
WINDOW_INPUT_GREEN = (0x00, 0x60, 0x00)
WINDOW_INPUT_TOL = 40


def window_input_count(ppm: str, rect: tuple[int, int, int, int],
                       rgb: tuple[int, int, int]) -> int:
    """Count pixels within `WINDOW_INPUT_TOL` of `rgb` inside the toplevel."""
    sw, sh, px = w.read_ppm(ppm)
    x, y, ww, hh = rect
    x0, y0 = max(0, x), max(0, y)
    x1, y1 = min(sw, x + ww), min(sh, y + hh)
    n = 0
    for yy in range(y0, y1, 2):
        base = yy * sw * 3
        for xx in range(x0, x1, 2):
            o = base + xx * 3
            if (abs(px[o] - rgb[0]) <= WINDOW_INPUT_TOL
                    and abs(px[o + 1] - rgb[1]) <= WINDOW_INPUT_TOL
                    and abs(px[o + 2] - rgb[2]) <= WINDOW_INPUT_TOL):
                n += 1
    return n


def window_input_paint_proof(ppm: str, rect: tuple[int, int, int, int]) -> dict:
    """Require the input fixture's pre-input paint inside the toplevel.

    A dark bar (the fixture's 30vh header), a light panel and the large red
    toggle button must all be visible.  The exact colours are the fixture's
    own; the tolerance is the same as the page gate's.  This proves the
    content frame reached the compositor before any input is delivered, so a
    later "the click changed nothing" result is a real input failure rather
    than "the page never painted".
    """
    sw, sh, px = w.read_ppm(ppm)
    x, y, ww, hh = rect
    x0, y0 = max(0, x), max(0, y)
    x1, y1 = min(sw, x + ww), min(sh, y + hh)
    if x1 - x0 < WINDOW_MIN_W or y1 - y0 < WINDOW_MIN_H:
        raise Fail(f"input: mapped toplevel too small: {rect}")
    dark = light = red = 0
    for yy in range(y0, y1, 2):
        base = yy * sw * 3
        for xx in range(x0, x1, 2):
            o = base + xx * 3
            r, g, b = px[o], px[o + 1], px[o + 2]
            if r <= 64 and g <= 64 and b <= 64:
                dark += 1
            elif r >= 216 and g >= 224 and b >= 232:
                light += 1
            if (abs(r - WINDOW_INPUT_RED[0]) <= WINDOW_INPUT_TOL
                    and abs(g - WINDOW_INPUT_RED[1]) <= WINDOW_INPUT_TOL
                    and abs(b - WINDOW_INPUT_RED[2]) <= WINDOW_INPUT_TOL):
                red += 1
    if dark < 2000:
        raise Fail(f"input: fixture header bar not painted ({dark} dark px)")
    if light < 2000:
        raise Fail(f"input: fixture panel not painted ({light} light px)")
    if red < 500:
        raise Fail(f"input: fixture toggle button not painted ({red} red px)")
    return {"scanout": [sw, sh], "rect": list(rect),
            "dark_px": dark, "light_px": light, "red_px": red,
            "ppm": ppm}


def window_input_qcode(ch: str) -> str | None:
    """Map one printable ASCII character to a QEMU QKeyCode name.

    Only the characters the gate types are mapped; an unmapped character is
    a hard failure in the caller, never a silently skipped key.
    """
    if "a" <= ch <= "z":
        return ch
    if "0" <= ch <= "9":
        return ch
    return {"-": "minus", ".": "dot", " ": "spc"}.get(ch)


def window_input_geometry(blob: bytes) -> dict | None:
    """Parse the content process's own `INPUT-GEOM` line from the serial.

    The content process reports its CSS viewport and each control's rect via
    dump(); the driver converts viewport coordinates to the mapped
    toplevel's output pixels.  Returns None until the line arrives.
    """
    m = None
    for m in re.finditer(
            rb"INPUT-GEOM viewport=(\d+)x(\d+) "
            rb"button=(-?\d+),(-?\d+),(-?\d+),(-?\d+) "
            rb"field=(-?\d+),(-?\d+),(-?\d+),(-?\d+)", blob):
        pass
    if m is None:
        return None
    vals = [int(v) for v in m.groups()]
    return {"view": (vals[0], vals[1]),
            "button": tuple(vals[2:6]),
            "field": tuple(vals[6:10])}


def window_input_point(top: dict, view: tuple[int, int],
                       rect: tuple[int, int, int, int]) -> tuple[int, int]:
    """Convert a content-viewport rect centre to an output pixel.

    The content area is the mapped toplevel below the browser chrome.  The
    chrome height is derived from the content viewport the content process
    reports: visible_toplevel_height - viewport_height.  That keeps the
    conversion exact without hard-coding a Firefox chrome size.
    """
    x, y, ww, hh = top["rect"]
    vx0 = max(0, x)
    vy0 = max(0, y)
    vy1 = min(800, y + hh)
    vis_w, vis_h = min(1280, x + ww) - vx0, vy1 - vy0
    if vis_w < 200 or vis_h < 150:
        raise Fail(f"input: mapped toplevel too small: rect={top['rect']}")
    vw, vh = view
    if vw <= 0 or vh <= 0:
        raise Fail(f"input: content viewport is {vw}x{vh}")
    chrome_h = max(0, vis_h - vh)
    left, top_, w, h = rect
    cx = vx0 + left + w // 2
    cy = vy0 + chrome_h + top_ + h // 2
    if not (vx0 <= cx < vx0 + vis_w and vy0 <= cy < vy1):
        raise Fail(f"input: control centre ({cx},{cy}) is outside the "
                   f"visible toplevel {vx0},{vy0}..{vx0 + vis_w},{vy1}")
    return cx, cy


def window_input_click(q, px: int, py: int):
    q.qmp.abs(int(px * 32767 / 1279), int(py * 32767 / 799))
    time.sleep(0.4)
    q.qmp.button(True)
    q.qmp.button(False)
    time.sleep(0.6)


def window_input_focus_field(q, top: dict, shot_dir: str,
                             serial: bytearray, geom: dict) -> tuple[int, int]:
    """Click the fixture's text field at its reported position."""
    fx, fy = window_input_point(top, geom["view"], geom["field"])
    window_input_click(q, fx, fy)
    shot = os.path.join(shot_dir, "input-focus.ppm")
    q.qmp.screendump(shot)
    return fx, fy


def window_input_type(q, text: str, serial: bytearray) -> list[str]:
    """Type `text` with QMP key events and return the qcodes used."""
    codes: list[str] = []
    for ch in text:
        code = window_input_qcode(ch)
        if code is None:
            raise Fail(f"input: no QMP qcode for character {ch!r}")
        codes.append(code)
        q.qmp.key(code)
        time.sleep(0.12)
    return codes


def run_window_input_proof(q, top: dict, blob: bytearray,
                           serial: bytearray, shot_dir: str,
                           timeout: float) -> dict:
    """Drive real pointer and key events; require the page's own effects.

    Two independent proofs, both from outside the page:

      * pointer: clicking the fixture button flips a large red area to green
        in the QMP scanout (the page's own click listener does it);
      * keyboard: typing into the focused field makes the page mirror the
        value into document.title, which the parent forwards as the
        xdg_toplevel title.

    Control positions come from the content process's own `INPUT-GEOM` line
    (dump()), converted against its CSS viewport, so a wrong chrome height or
    a layout change fails instead of clicking empty space.  The harness never
    writes the field or the button state; only QMP input changes them.
    """
    geom = window_input_geometry(bytes(blob))
    if geom is None:
        end = time.time() + 60
        while time.time() < end and geom is None:
            chunk = q.read_until(rb"(?!)", 1.0)
            blob += chunk
            serial += chunk
            geom = window_input_geometry(bytes(blob))
    if geom is None:
        raise Fail("input: the content process never reported INPUT-GEOM; "
                   "the fixture script did not run (dump() disabled?)")
    report: dict = {"geometry": geom, "rect": list(top["rect"])}

    before = os.path.join(shot_dir, "input-before.ppm")
    q.qmp.screendump(before)
    red_before = window_input_count(before, top["rect"], WINDOW_INPUT_RED)
    green_before = window_input_count(before, top["rect"], WINDOW_INPUT_GREEN)
    report["before"] = {"red_px": red_before, "green_px": green_before,
                        "ppm": before}
    if red_before < 500:
        raise Fail(
            "input: the fixture's red toggle button is not visible before "
            f"input ({red_before} red px sampled); the page did not paint")

    # --- pointer: click the toggle button at its reported centre -------
    bx, by = window_input_point(top, geom["view"], geom["button"])
    window_input_click(q, bx, by)
    clicked = os.path.join(shot_dir, "input-after-click.ppm")
    q.qmp.screendump(clicked)
    red_after = window_input_count(clicked, top["rect"], WINDOW_INPUT_RED)
    green_after = window_input_count(clicked, top["rect"], WINDOW_INPUT_GREEN)
    report["after_click"] = {
        "red_px": red_after, "green_px": green_after,
        "click": [bx, by], "ppm": clicked,
    }
    if green_after <= green_before + 500:
        raise Fail(
            "input: the pointer click did not reach the page's click "
            f"listener (green {green_before} -> {green_after} px)")
    if red_after >= red_before - 500:
        raise Fail(
            "input: the toggle button did not leave its red state "
            f"(red {red_before} -> {red_after} px)")

    # --- keyboard: click the field, type, and read the title back --------
    fx, fy = window_input_focus_field(q, top, shot_dir, serial, geom)
    report["focus"] = [fx, fy]
    report["qcodes"] = window_input_type(q, WINDOW_INPUT_FIELD, serial)
    expected = "INPUT " + WINDOW_INPUT_FIELD
    end = time.time() + max(30.0, min(120.0, timeout / 8))
    seen = window_title_seen(bytes(blob), top)
    typed = os.path.join(shot_dir, "input-after-type.ppm")
    while time.time() < end:
        chunk = q.read_until(rb"(?!)", 1.0)
        blob += chunk
        serial += chunk
        seen = window_title_seen(bytes(blob), top)
        if seen == expected:
            break
    q.qmp.screendump(typed)
    report["after_type"] = {"title": seen, "expected": expected, "ppm": typed}
    if seen != expected:
        raise Fail(
            "input: typing into the focused field did not reach the page; "
            f"toplevel title is {seen!r}, expected {expected!r}")
    report["ppm"] = typed
    return report


def run_window_stage(image: str, timeout: float,
                     evidence_dir: str | None = None,
                     page: bool = False,
                     url: str | None = None,
                     expected_title: str | None = None,
                     net_mode: str | None = None,
                     tag: str | None = None,
                     audio: bool = False,
                     input_mode: bool = False) -> tuple[bool, dict]:
    os.makedirs(BUILD, exist_ok=True)
    if audio:
        page = True
        page_url = url or AUDIO_PAGE_URL
    else:
        page_url = url or WINDOW_PAGE_URL
    if net_mode:
        stage = f"window-net-{net_mode}"
        tag = tag or f"firefox-window-net-{net_mode}-bios"
    elif audio:
        stage = "window-audio"
        tag = tag or "firefox-window-audio-bios"
    elif input_mode:
        stage = "window-input"
        tag = tag or "firefox-window-input-bios"
    else:
        stage = "window-page" if page else "window"
        tag = tag or ("firefox-window-page-bios" if page
                      else "firefox-window-bios")
    log_path = os.path.join(BUILD, tag + ".log")
    json_path = os.path.join(BUILD, tag + ".json")
    ppm_path = os.path.join(BUILD, tag + ".ppm")
    png_path = os.path.join(BUILD, tag + ".png")
    ram_profile = os.environ.get("FERRUM_FIREFOX_RAM_PROFILE") == "1"
    profile_path = "/tmp/profile" if ram_profile else PROFILE
    if net_mode:
        launch_cmd = window_launch_cmd(page_url, profile=profile_path)
    elif audio:
        launch_cmd = window_launch_cmd(page_url, audio=True,
                                       profile=profile_path)
    elif input_mode:
        # The input fixture is a local file:// page, but its launch command
        # goes through the same multi-process sandboxed launcher as the page
        # gate; no single-process fallback is reachable here.
        launch_cmd = window_launch_cmd(page_url, profile=profile_path)
    elif page:
        launch_cmd = window_launch_cmd(page_url, profile=profile_path,
                                       singleprocess=(
                                           os.environ.get(
                                               "FERRUM_FIREFOX_PAGE_SINGLEPROCESS")
                                           == "1"),
                                       nosandbox=(
                                           os.environ.get(
                                               "FERRUM_FIREFOX_PAGE_NOSANDBOX")
                                           == "1"),
                                       gfxlog=(
                                           os.environ.get(
                                               "FERRUM_FIREFOX_PAGE_GFXLOG")
                                           == "1"),
                                       ipcdiag=(
                                           os.environ.get(
                                               "FERRUM_FIREFOX_PAGE_IPCDIAG")
                                           == "1"))
    else:
        launch_cmd = window_launch_cmd("about:blank", profile=profile_path)
    report: dict = {
        "mode": "bios",
        "stage": stage,
        "image": image,
        "image_bytes": os.path.getsize(image),
        "image_sha256": file_sha256(image),
        "expected": {
            "compositor": WINDOW_COMPOSITOR_CMD,
            "firefox": launch_cmd,
            "headless_allowed": False,
            "x11_fallback_allowed": False,
        },
        "result": "FAIL",
    }
    tag_note = os.environ.get("FERRUM_FIREFOX_PAGE_TAG", "") if (
        page or input_mode) else ""
    if tag_note:
        report["tag"] = tag_note
    if page or input_mode:
        report["expected"].update({
            "url": page_url,
            "nic": (os.environ.get("FERRUM_FIREFOX_NET_NIC",
                                   "user,model=virtio-net-pci")
                    if net_mode else
                    ("user,model=e1000"
                     if not page_url.startswith("file://") else "none")),
            "blocks_rgb": {"red": list(WINDOW_PAGE_RED),
                           "green": list(WINDOW_PAGE_GREEN),
                           "blue": list(WINDOW_PAGE_BLUE)},
            "colour_tolerance": WINDOW_PAGE_TOL,
            "band_white_pct_min": int(WINDOW_PAGE_BAND_WHITE * 100),
            "band_text_pixels_min": WINDOW_PAGE_TEXT_MIN,
        })
    if audio:
        report["expected"].update({
            "audio": True,
            "pulse_server": "spawn /disk/bin/pulseaudio "
                            "--socket /tmp/pulse/native "
                            "--cookie /disk/etc/pulse-cookie",
            "pulse_client": "real host libpulse.so.0 via cubeb",
            "tone_hz": AUDIO_TONE_HZ,
            "qemu_wav": AUDIO_QEMU_WAV,
        })
        try:
            os.unlink(AUDIO_QEMU_WAV)
        except OSError:
            pass
    # Firefox writes caches/profile state.  Boot a sparse copy so the built
    # image stays pristine and the recorded image hash is reproducible.  A
    # space-constrained diagnostic host may set FERRUM_FIREFOX_SNAPSHOT=1 to
    # use QEMU's temporary overlay instead; the image hash assertion is
    # unchanged and the gate default stays the copy.
    use_snapshot = os.environ.get("FERRUM_FIREFOX_SNAPSHOT") == "1"
    boot_dir = None if use_snapshot else tempfile.mkdtemp(
        prefix="ferrum-ff-window-")
    if use_snapshot:
        boot_image = image
        report["boot_image"] = image
        report["boot_image_sha256"] = report["image_sha256"]
        report["boot_overlay"] = "qemu -snapshot"
    else:
        try:
            boot_image = os.path.join(boot_dir, "disk.img")
            sparse_copy(image, boot_image)
            report["boot_image"] = boot_image
            report["boot_image_sha256"] = file_sha256(boot_image)
            if report["boot_image_sha256"] != report["image_sha256"]:
                raise Fail("window: sparse copy of the boot image differs "
                           "from the source")
        except Exception:
            shutil.rmtree(boot_dir, ignore_errors=True)
            raise
    # 2048 MiB is the gate's shipped memory.  A lower value is a diagnostic
    # knob for a memory-constrained host; it does not relax any assertion.
    # The network stages default to modern virtio-net; the e1000 model is the
    # historical path and can be selected with FERRUM_FIREFOX_NET_NIC for an
    # A/B.  The page/sandbox proof is independent of the NIC model.
    net_nic = os.environ.get("FERRUM_FIREFOX_NET_NIC",
                             "user,model=virtio-net-pci")
    q = Qemu(boot_image, mode="bios",
             memory=int(os.environ.get("FERRUM_FIREFOX_MEMORY", "2048")),
             window=True, snapshot=use_snapshot,
             audio_wav=(AUDIO_QEMU_WAV if audio else None),
             nic=(net_nic if net_mode else
                  ("user,model=e1000" if page and "://" in page_url
                   and not page_url.startswith("file://") else "none")))
    serial = bytearray()
    blob = bytearray()
    lifecycle: dict = {}
    try:
        q.start()
        boot = q.read_until(SHELL_PROMPT, 600)
        serial += boot
        if b"FerrumOS" not in boot or re.search(SHELL_PROMPT, boot, re.M) is None:
            raise Fail("window: no FerrumOS shell prompt:\n"
                       + boot.decode("utf-8", "replace")[-6000:])
        # The window prefs travel in the disposable profile's user.js, not in
        # a long environment variable (the live execve path caps one
        # argv/env string at 512 bytes; see the README).
        q.send("cat /disk/firefox-profile/default/user.js")
        prefs_out = q.read_until(SHELL_PROMPT, 60)
        serial += prefs_out
        if b"ferrum.window.milestone" not in prefs_out:
            raise Fail("window: staged profile user.js lacks the window "
                       "prefs marker:\n"
                       + prefs_out.decode("utf-8", "replace")[-6000:])
        report["profile_user_js_marker"] = True
        report["profile_user_js_lines"] = prefs_out.count(b"\n")
        level_m = re.search(
            rb'security\.sandbox\.content\.level",\s*(\d+)', prefs_out)
        if not level_m:
            raise Fail("window: staged profile user.js lacks the content "
                       "sandbox level:\n"
                       + prefs_out.decode("utf-8", "replace")[-6000:])
        report["content_sandbox_level"] = int(level_m.group(1))
        # Diagnostic A/B only: FERRUM_FIREFOX_CONTENT_LEVEL lets a local run
        # try a lower real Linux level without weakening the shipped gate.
        want_level = int(os.environ.get("FERRUM_FIREFOX_CONTENT_LEVEL", "3"))
        report["expected"]["content_sandbox_level"] = want_level
        if report["content_sandbox_level"] != want_level:
            raise Fail("window: expected the proven Linux content sandbox "
                       f"level 3, profile asks for "
                       f"{report['content_sandbox_level']}")
        # The staged profile must ship a real Places database.  Without one
        # the guest has to create it, every SQLite file it creates there ends
        # up 0 bytes, and Firefox reports Places as locked
        # ("The bookmarks and history system will not be functional...")
        # plus `PlacesUtils... executeBeforeShutdown, db is undefined`.
        # This is recorded for the report; the pixel proof below is unchanged.
        q.send(f"ls -l {PROFILE}/places.sqlite")
        places_out = q.read_until(SHELL_PROMPT, 60)
        serial += places_out
        m = re.search(rb"places\.sqlite\s+(\d+) bytes", places_out)
        report["places_sqlite_bytes"] = int(m.group(1)) if m else 0
        report["places_staged"] = bool(m and int(m.group(1)) > 0)
        q.send(WINDOW_COMPOSITOR_CMD)
        ready = q.read_until(b"WAYLAND-READY socket=/run/wayland-0", 600)
        serial += ready
        if b"WAYLAND-READY socket=/run/wayland-0" not in ready:
            raise Fail("window: shipped compositor did not become ready:\n"
                       + ready.decode("utf-8", "replace")[-6000:])
        keymap_file = (f"WAYLAND-KEYMAP-FILE path=/disk/share/xkb/us.xkb "
                       f"size={WINDOW_XKB_SIZE}").encode()
        if keymap_file not in ready:
            raise Fail(f"window: compositor did not load the {WINDOW_XKB_SIZE}-"
                       "byte keymap:\n"
                       + ready.decode("utf-8", "replace")[-6000:])
        prompt = q.read_until(SHELL_PROMPT, 30)
        serial += prompt
        if audio:
            q.send("spawn /disk/bin/pulseaudio --socket /tmp/pulse/native "
                   "--cookie /disk/etc/pulse-cookie")
            pulse_out = q.read_until(b"PULSE-SERVER-READY", 90)
            pulse_out += q.read_until(SHELL_PROMPT, 20)
            serial += pulse_out
            if b"PULSE-SERVER-READY" not in pulse_out:
                raise Fail("window-audio: the native PulseAudio server did "
                           "not become ready:\n"
                           + pulse_out.decode("utf-8", "replace")[-6000:])
            if b"version=20" not in pulse_out:
                raise Fail("window-audio: the PulseAudio server did not "
                           "negotiate protocol v20:\n"
                           + pulse_out.decode("utf-8", "replace")[-6000:])
            if b"hda=yes" not in pulse_out:
                raise Fail("window-audio: the native PulseAudio server did "
                           "not bind an HDA playback device:\n"
                           + pulse_out.decode("utf-8", "replace")[-6000:])
            report["pulse_server"] = pulse_out[-4000:].decode(
                "utf-8", "replace")
        if ram_profile:
            # Bounded profile strategy for a TCG host whose FFS2 COW commits
            # are slow: the DB is still the FFS2-seeded store, but the browser
            # works on a RAM copy so every profile write does not turn into a
            # multi-second FFS2 metadata commit before the window maps.  The
            # report records the copy time and the source path; this is not a
            # persistence claim for the browser's own writes.
            q.send("run /bin/rm -rf /tmp/profile")
            rm_out = q.read_until(SHELL_PROMPT, 120)
            serial += rm_out
            q.send("run /bin/cp -r /disk/firefox-profile-ram/default /tmp/profile")
            t0 = time.time()
            cp_out = q.read_until(SHELL_PROMPT, 600)
            cp_seconds = time.time() - t0
            serial += cp_out
            if re.search(rb"(?m)^cp: ", cp_out):
                raise Fail("window: RAM profile copy failed:\n"
                           + cp_out.decode("utf-8", "replace")[-4000:])
            q.send("run /bin/ls -l /tmp/profile/cert9.db "
                   "/tmp/profile/key4.db /tmp/profile/places.sqlite")
            ls_out = q.read_until(SHELL_PROMPT, 60)
            serial += ls_out
            report["profile_mode"] = "ram-copy"
            report["profile_source"] = "/disk/firefox-profile-ram"
            report["profile_path"] = profile_path
            report["profile_copy_seconds"] = round(cp_seconds, 2)
            report["profile_ls"] = ls_out.decode(
                "utf-8", "replace")[-2000:]
        else:
            report["profile_mode"] = "ffs2-direct"
            report["profile_path"] = profile_path
        q.send(launch_cmd)

        deadline = time.time() + timeout
        blob = bytearray()
        markers = None
        while time.time() < deadline:
            chunk = q.read_until(rb"(?!)", 5)
            blob += chunk
            serial += chunk
            bad = window_failure(bytes(blob))
            if bad:
                raise Fail("window: forbidden marker appeared: " + bad)
            if WINDOW_ENV_MARKER in blob and b"WAYLAND-MAP" in blob:
                try:
                    markers = window_required_markers(bytes(blob))
                    top = window_toplevel(bytes(blob))
                except Fail:
                    markers = None
                else:
                    if not markers["missing"]:
                        report["toplevel"] = top
                        break
        if markers is None or markers["missing"]:
            tail = bytes(blob).decode("utf-8", "replace")[-10000:]
            missing = markers["missing"] if markers else ["launcher/toplevel"]
            raise Fail("window: timed out waiting for Firefox to map; "
                       f"missing {missing}:\n{tail}")

        report["toplevel"] = top
        report["bindings"] = markers["bindings"]
        report["launcher_marker"] = WINDOW_ENV_MARKER.decode()

        # Network proof: the fixture's script rewrites document.title to
        # `FERRUM-NET <location.href>`, so a matching xdg_toplevel title is
        # evidence that the content process actually loaded that exact URL
        # (after any redirect) and executed its script.  The TLS-failure stage
        # proves the opposite: the fixture script never ran on the rejected
        # certificate.
        if expected_title or net_mode == "tls-fail":
            title_deadline = time.time() + (
                max(90.0, min(timeout, 300.0)) if expected_title else 10.0)
            seen = window_title_seen(bytes(blob), top)
            while time.time() < title_deadline:
                if expected_title and seen == expected_title:
                    break
                chunk = q.read_until(rb"(?!)", 1)
                blob += chunk
                serial += chunk
                seen = window_title_seen(bytes(blob), top)
                if expected_title and seen == expected_title:
                    break
            report["title_proof"] = seen
            if expected_title and seen != expected_title:
                raise Fail(
                    "window-net: toplevel title never became the expected "
                    f"URL {expected_title!r}; last title {seen!r}")
            if net_mode == "tls-fail" and seen and seen.startswith(
                    NET_TITLE_PREFIX):
                raise Fail(
                    "window-net: the rejected-certificate page executed the "
                    f"fixture script and set title {seen!r}; that is not a "
                    "TLS failure page")

        pid_m = re.search(rb"linux-spawn: pid (\d+) started "
                          rb"\(/disk/bin/moz-launch\)", blob)
        if not pid_m:
            raise Fail("window: no linux-spawn line for moz-launch:\n"
                       + bytes(blob).decode("utf-8", "replace")[-8000:])
        pid = int(pid_m.group(1))
        report["moz_launch_pid"] = pid
        if re.search(rb"linux: pid %d exited" % pid, blob):
            raise Fail(f"window: Firefox (pid {pid}) exited before the "
                       "screenshot")

        # Prove the content process is actually sandboxed: the helper scans
        # the kernel's /proc/<pid>/status for Seccomp: 2 and the launcher
        # already asserted that the old MOZ_DISABLE_CONTENT_SANDBOX=1 /
        # MOZ_FORCE_DISABLE_E10S=1 concessions are absent.  Both window
        # stages require this proof; the page gate additionally rejects a
        # broker denial of its only document read.
        diag_single = os.environ.get("FERRUM_FIREFOX_PAGE_SINGLEPROCESS") == "1"
        diag_nosandbox = os.environ.get("FERRUM_FIREFOX_PAGE_NOSANDBOX") == "1"
        diag_gfxlog = os.environ.get("FERRUM_FIREFOX_PAGE_GFXLOG") == "1"
        diag_ipcdiag = os.environ.get("FERRUM_FIREFOX_PAGE_IPCDIAG") == "1"
        diag_dims = os.environ.get("FERRUM_FIREFOX_PAGE_DIMS") == "1"
        # Content-viewport probe lines: the content process's own CSS viewport,
        # printed by the dims fixture with dump().
        dims_lines = [ln for ln in re.findall(
            rb"(?m)^FERRUM-DIMS[^\r\n]*", bytes(blob))]
        if dims_lines:
            report["content_dimensions"] = [
                ln.decode("utf-8", "replace") for ln in dims_lines[-12:]]
        if (diag_single or diag_nosandbox or diag_gfxlog or diag_ipcdiag
                or diag_dims) and page:
            # Diagnostic-only: the viewport probe changes the fixture and the
            # pre-e10s fallback has no content process, so neither can carry
            # the gate's sandbox proof.  Never a gate pass.
            report["sandbox"] = {"claim": False,
                                 "reason": ("diagnostic single-process run"
                                            if diag_single else
                                            "diagnostic content-viewport "
                                            "probe")}
            q.send(WINDOW_SANDBOX_STATUS_CMD)
            sandbox_out = q.read_until(rb"SANDBOX-PROC (?:count=|none)", 60)
            sandbox_out += q.read_until(SHELL_PROMPT, 20)
            serial += sandbox_out
            blob += sandbox_out
        else:
            q.send(WINDOW_SANDBOX_STATUS_CMD)
            sandbox_out = q.read_until(rb"SANDBOX-PROC (?:count=|none)", 330)
        sandbox_out += q.read_until(SHELL_PROMPT, 30)
        serial += sandbox_out
        blob += sandbox_out
        if re.search(SHELL_PROMPT, sandbox_out, re.M) is None:
            raise Fail("window: the shell did not return after sandbox-status")
        report["shell_returned"] = True
        report["sandbox_status"] = sandbox_out[-8000:].decode(
            "utf-8", "replace")
        # Diagnostic-only kernel IPC evidence: the process inventory, the
        # payload-marker totals and the per-tgid fixture table are the answer
        # to "did any process ever put the fixture URL on a socket?".  They are
        # captured only when the opt-in trace was armed, so a gate run's JSON
        # stays free of diagnostic state.
        if diag_ipcdiag:
            proc_lines = re.findall(rb"(?m)^ipc-diag proc [^\r\n]*", bytes(blob))
            needle_lines = re.findall(rb"(?m)^ipc-diag needles [^\r\n]*", bytes(blob))
            fx_lines = re.findall(rb"(?m)^ipc-diag fx tgid=[^\r\n]*", bytes(blob))
            fx_payload = re.findall(rb"(?m)^ipc-diag fx payload [^\r\n]*", bytes(blob))
            sendx = re.findall(rb"(?m)^ipc-diag sendx [^\r\n]*", bytes(blob))
            report["ipc_diag"] = {
                "processes": [ln.decode("utf-8", "replace") for ln in proc_lines],
                "needles": [ln.decode("utf-8", "replace") for ln in needle_lines],
                "fixture_table": [ln.decode("utf-8", "replace") for ln in fx_lines],
                "fixture_payloads": [ln.decode("utf-8", "replace")
                                     for ln in fx_payload],
                "sends": [ln.decode("utf-8", "replace") for ln in sendx],
            }
        if diag_single and page:
            sandbox = report["sandbox"]
        else:
            sandbox = window_sandbox_proof(bytes(blob), sandbox_out)
            report["sandbox"] = sandbox
        report["sandbox_content_pids"] = [p["pid"] for p in
                                          sandbox.get("content_processes", [])]
        # Kernel process-lifecycle history (`lt-diag`), collected on PASS and
        # FAIL alike.  A content process that exited and was replaced gives a
        # second pid here and an `exit`/`kill` record, even though the park
        # snapshot's "a content process is alive" stays true throughout.
        lifecycle = parse_lifecycle(bytes(blob))
        report["lifecycle"] = lifecycle
        report["lifecycle_summary"] = lifecycle_summary(lifecycle)
        report["content_pids_seen"] = lifecycle_content_pids(bytes(blob))
        if page or input_mode:
            denied = [ln for ln in sandbox.get("broker_denials", [])
                      if WINDOW_PAGE_DENIAL.decode() in ln]
            if denied:
                raise Fail("window-page: the sandbox broker denied the local "
                           "page read:\n" + "\n".join(denied[-8:]))
            if WINDOW_PAGE_FALLBACK_MARKER in blob and not diag_single:
                raise Fail("window-page: the launcher used the single-process "
                           "fallback; this gate requires the multi-process "
                           "sandboxed path")
            if WINDOW_PAGE_FALLBACK_MARKER in blob:
                report["result"] = "DIAGNOSTIC"
                report["sandbox"] = {"claim": False,
                                     "reason": "single-process diagnostic"}

        if audio:
            # The page's script drives document.title through the media
            # element's lifecycle; the parent forwards it to the compositor.
            audio_deadline = time.time() + min(max(240.0, timeout / 2),
                                               900.0)
            audio_title = window_title_seen(bytes(blob), top)
            while time.time() < audio_deadline:
                if audio_title == "FERRUM-AUDIO DONE":
                    break
                if audio_title and (audio_title.startswith(
                        "FERRUM-AUDIO ERROR")
                        or audio_title.startswith("FERRUM-AUDIO PLAYFAIL")
                        or audio_title.startswith("FERRUM-AUDIO TIMEOUT")):
                    raise Fail("window-audio: the media element failed: "
                               + audio_title)
                chunk = q.read_until(rb"(?!)", 1.0)
                blob += chunk
                serial += chunk
                bad = window_failure(bytes(blob))
                if bad:
                    raise Fail("window-audio: forbidden marker appeared: "
                               + bad)
                if re.search(rb"linux: pid %d exited" % pid, blob):
                    raise Fail(f"window-audio: Firefox (pid {pid}) exited "
                               "before the media element finished")
                audio_title = window_title_seen(bytes(blob), top)
            report["audio_title"] = audio_title
            if audio_title != "FERRUM-AUDIO DONE":
                raise Fail("window-audio: media element never reached the "
                           f"ended state; last title {audio_title!r}")

        # Diagnostic-only content-viewport probe: the fixture's script reports
        # the content process's own CSS viewport through document.title, which
        # the parent forwards to the compositor as xdg_toplevel.set_title
        # (WAYLAND-TITLE).  Wait for a bounded number of title updates, keep a
        # screenshot as evidence, and return a DIAGNOSTIC report (never a gate
        # PASS).  It never runs the pixel gate, so a probe fixture can never
        # stand in for the gate fixture.
        if diag_dims:
            deadline = time.time() + (WINDOW_PAGE_SETTLE if page else 60.0)
            while time.time() < deadline:
                chunk = q.read_until(rb"(?!)", 0.5)
                blob += chunk
                serial += chunk
                bad = window_failure(bytes(blob))
                if bad:
                    raise Fail("window-page: forbidden marker appeared: " + bad)
                titles = re.findall(
                    rb'WAYLAND-TITLE client=(\d+) id=(\d+) title="([^"]*)"',
                    bytes(blob))
                probes = [t for t in titles if t[2].startswith(b"CV ")]
                if len(probes) >= 3:
                    break
            q.qmp.screendump(ppm_path)
            report["screendump"] = ppm_path
            write_rgb_png(png_path, *w.read_ppm(ppm_path))
            report["png"] = png_path
            report["png_sha256"] = file_sha256(png_path)
            report["png_bytes"] = os.path.getsize(png_path)
            titles = re.findall(
                rb'WAYLAND-TITLE client=(\d+) id=(\d+) title="([^"]*)"',
                bytes(blob))
            report["content_dimensions"] = [
                t[2].decode("utf-8", "replace") for t in titles
                if t[2].startswith(b"CV")][-12:]
            if not report["content_dimensions"]:
                raise Fail(
                    "window-page: the content process never reported its "
                    "viewport; the page script did not run or document.title "
                    "never reached the parent (titles seen: "
                    + repr([t[2].decode("utf-8", "replace")
                            for t in titles][-6:]) + ")")
            report["page_url"] = page_url
            report["result"] = "DIAGNOSTIC"
            return True, report

        # The compositor composites a new toplevel before it logs
        # WAYLAND-MAP; a short settle also lets Firefox finish its first
        # chrome frames under TCG.  The page stage additionally polls: local
        # paint can land a few frames after the first mapped buffer, and a
        # chrome-only early frame must not become a PASS or a hard failure.
        if net_mode == "tls-fail":
            # The certificate was rejected, so the fixture must never paint.
            # Poll long enough for Firefox to render its error page, and fail
            # immediately if a single fixture-coloured block appears: that
            # would mean a plaintext fallback or a disabled check.
            stats = None
            deadline = time.time() + 45
            while time.time() < deadline:
                time.sleep(3)
                q.qmp.screendump(ppm_path)
                report["screendump"] = ppm_path
                sw, sh, px = w.read_ppm(ppm_path)
                write_rgb_png(png_path, sw, sh, px)
                stats = window_page_pixel_stats(ppm_path, top["rect"])
                colored = sum(v["pixels"] for v in stats["blocks"].values())
                if colored:
                    raise Fail(
                        "window-net: the rejected-certificate page painted "
                        f"fixture colour blocks ({colored} px); TLS "
                        "verification was not enforced")
                if time.time() > deadline - 30:
                    break
            report["pixels"] = {"tls_fail": True, "stats": stats}
            report["png"] = png_path
            report["png_sha256"] = file_sha256(png_path)
            report["png_bytes"] = os.path.getsize(png_path)
            report["page_url"] = page_url
            report["result"] = "PASS"
            return True, report

        settle_deadline = time.time() + (
            WINDOW_PAGE_SETTLE if (page or input_mode) else 0.0)
        proof = None
        last_error = None
        while True:
            time.sleep(2.0 if (page or input_mode) else 1.0)
            q.qmp.screendump(ppm_path)
            report["screendump"] = ppm_path
            sw, sh, px = w.read_ppm(ppm_path)
            # Keep the latest QMP frame for evidence even when the checker
            # rejects it (the exception is raised after the PNG is written).
            write_rgb_png(png_path, sw, sh, px)
            if page or input_mode:
                chunk = q.read_until(rb"(?!)", 0.2)
                blob += chunk
                serial += chunk
                bad = window_failure(bytes(blob))
                if bad:
                    raise Fail("window-page: forbidden marker appeared: " + bad)
                if re.search(rb"linux: pid %d exited" % pid, blob):
                    raise Fail(f"window-page: Firefox (pid {pid}) exited "
                               "before the page pixels appeared")
            try:
                if input_mode:
                    # The input fixture paints a dark bar, a light panel and
                    # a large red button.  Require that paint before the
                    # pointer/keyboard phase, then let that phase assert the
                    # page's own reaction.
                    proof = window_input_paint_proof(ppm_path, top["rect"])
                elif page:
                    if (os.environ.get("FERRUM_FIREFOX_PAGE_NOTEXT") == "1"
                            or os.environ.get("FERRUM_FIREFOX_PAGE_MINIMAL") == "1"):
                        # Diagnostic-only fixture: colour blocks, no text.
                        proof = window_page_blocks_proof(ppm_path, top["rect"])
                    else:
                        proof = window_page_pixel_proof(ppm_path, top["rect"])
                else:
                    proof = window_pixel_proof(ppm_path, top["rect"])
            except Fail as e:
                if not page and not input_mode:
                    raise
                last_error = str(e)
                report["page_last_error"] = last_error
                if time.time() >= settle_deadline:
                    raise Fail("window-page: page proof did not converge "
                               f"within {WINDOW_PAGE_SETTLE:.0f}s: {last_error}")
                continue
            break
        if os.environ.get("FERRUM_FIREFOX_PAGE_GFXLOG") == "1":
            # Diagnostic-only: pull Gecko's graphics log out of the guest so a
            # failing run explains itself instead of just reporting blank
            # pixels.  See harvest_gfx_logs for the naming/termination rules.
            harvest_gfx_logs(q, serial, report)
        report.pop("page_last_error", None)
        report["pixels"] = proof
        report["png"] = png_path
        report["png_sha256"] = file_sha256(png_path)
        report["png_bytes"] = os.path.getsize(png_path)
        if page or input_mode:
            report["page_url"] = page_url
        if audio:
            # QEMU finalises the WAV header on quit.  Stop the VM explicitly
            # and analyse the independent capture before declaring PASS.
            q.stop()
            deadline = time.time() + 10
            while time.time() < deadline and not os.path.exists(AUDIO_QEMU_WAV):
                time.sleep(0.2)
            if not os.path.exists(AUDIO_QEMU_WAV):
                raise Fail("window-audio: QEMU produced no WAV capture")
            report["audio"] = audio_wav_proof(AUDIO_QEMU_WAV)
            report["audio"]["qemu_wav_sha256"] = file_sha256(AUDIO_QEMU_WAV)
            report["audio"]["qemu_wav_bytes"] = os.path.getsize(AUDIO_QEMU_WAV)
        if input_mode:
            # Pointer and keyboard gates: both effects are produced by the
            # page's own listeners after a QMP event, never by the harness.
            # The final PNG is the post-input frame so the committed evidence
            # shows the green toggle state and the typed field.
            report["input"] = run_window_input_proof(
                q, top, blob, serial, os.path.dirname(png_path), timeout)
            q.qmp.screendump(ppm_path)
            sw2, sh2, px2 = w.read_ppm(ppm_path)
            write_rgb_png(png_path, sw2, sh2, px2)
            report["png_sha256"] = file_sha256(png_path)
            report["png_bytes"] = os.path.getsize(png_path)
        report["result"] = "PASS"
        return True, report
    except Exception as e:  # noqa: BLE001 - the transcript is the evidence
        report["error"] = f"{type(e).__name__}: {e}"
        if page and os.path.exists(ppm_path) and report.get("toplevel"):
            # Record the measured page pixels on FAIL too, so the JSON proves
            # what the failed frame actually contained.
            try:
                report["page_pixels_fail"] = window_page_pixel_stats(
                    ppm_path, report["toplevel"]["rect"])
            except Exception as stats_fail:  # noqa: BLE001
                report["page_pixels_fail_error"] = str(stats_fail)
        if os.environ.get("FERRUM_FIREFOX_PAGE_GFXLOG") == "1":
            # Diagnostic-only: a failing run is exactly the one whose log is
            # needed, so harvest it here as well as on the PASS path.
            try:
                harvest_gfx_logs(q, serial, report)
            except Exception as log_fail:  # noqa: BLE001
                report["gfx_log_error"] = str(log_fail)
        # The lifecycle trace is cheap and is the whole point of a diagnostic
        # run, so parse whatever the failure path collected too.
        life = parse_lifecycle(bytes(blob) + bytes(serial))
        report["lifecycle"] = life
        report["lifecycle_summary"] = lifecycle_summary(life)
        report["content_pids_seen"] = lifecycle_content_pids(
            bytes(blob) + bytes(serial))
        try:
            regs = q.hmp("info registers")
            report["monitor"] = regs
        except Exception:
            pass
        return False, report
    finally:
        try:
            more = q.read_until(rb"(?!)", 2)
            serial += more
        except Exception:
            pass
        if q.window and os.path.exists(q.qemu_log):
            try:
                with open(q.qemu_log, "rb") as f:
                    report["qemu_log_tail"] = f.read()[-4000:].decode(
                        "utf-8", "replace")
            except OSError:
                pass
        # Record the exact QEMU session (command, socket paths, exit status
        # and QMP status) before stop() removes the temp directory.  A
        # harness-side read failure must never be reported as a browser
        # failure without this evidence.
        try:
            qstatus = None
            if q.qmp is not None:
                try:
                    qstatus = q.qmp.cmd("query-status")
                except Exception as status_err:  # noqa: BLE001
                    qstatus = f"query-status failed: {status_err}"
            qlog_full = ""
            if os.path.exists(q.qemu_log):
                with open(q.qemu_log, "rb") as f:
                    qlog_full = f.read()[-8000:].decode(
                        "utf-8", "replace")
            report["qemu"] = {
                "cmd": q.cmd,
                "serial": q.sock,
                "serial_exists": os.path.exists(q.sock),
                "monitor": q.mon,
                "monitor_exists": os.path.exists(q.mon),
                "qmp": q.qmp_sock,
                "qmp_exists": os.path.exists(q.qmp_sock),
                "exit_status": q.proc.poll() if q.proc else None,
                "qmp_status": qstatus,
                "log": qlog_full,
            }
        except Exception as qerr:  # noqa: BLE001
            report["qemu_session_error"] = f"{type(qerr).__name__}: {qerr}"
        q.stop()
        if boot_dir:
            shutil.rmtree(boot_dir, ignore_errors=True)
        with open(log_path, "wb") as f:
            f.write(bytes(serial))
        report["log"] = log_path
        report["log_sha256"] = file_sha256(log_path)
        report["log_bytes"] = os.path.getsize(log_path)
        report["serial_excerpt_tail"] = bytes(serial)[-4000:].decode(
            "utf-8", "replace")
        # Keep a per-run copy so an A/B pair (e.g. file:// vs http://) does not
        # overwrite one JSON with the other.  The stable path above stays the
        # canonical result for the default configuration.  Copy *after* the
        # canonical JSON/PNG are final, or the pair file is the previous run.
        with open(json_path, "w") as f:
            json.dump(report, f, indent=1, sort_keys=True)
            f.write("\n")
        report["json"] = json_path
        tag_note = os.environ.get("FERRUM_FIREFOX_PAGE_TAG")
        if page and tag_note:
            safe = re.sub(r"[^A-Za-z0-9._-]+", "-", tag_note)[:80]
            pair_json = os.path.join(BUILD, f"{tag}-{safe}.json")
            pair_log = os.path.join(BUILD, f"{tag}-{safe}.log")
            pair_png = os.path.join(BUILD, f"{tag}-{safe}.png")
            shutil.copyfile(json_path, pair_json)
            shutil.copyfile(log_path, pair_log)
            if os.path.exists(png_path):
                shutil.copyfile(png_path, pair_png)
            report["pair_json"] = pair_json
            report["pair_log"] = pair_log
            report["pair_png"] = pair_png
        if evidence_dir:
            os.makedirs(evidence_dir, exist_ok=True)
            evidence_tag = (tag if net_mode else
                            ("window-audio" if audio else
                             "window-input" if input_mode else
                             "window-page" if page else "window-map"))
            for src, ext in ((log_path, "log"), (json_path, "json"),
                             (png_path, "png")):
                if os.path.exists(src):
                    dst = os.path.join(evidence_dir, evidence_tag + "." + ext)
                    shutil.copyfile(src, dst)
                    print(f"  evidence: {dst}")
            if audio and os.path.exists(AUDIO_QEMU_WAV):
                dst = os.path.join(evidence_dir,
                                   "firefox-window-audio-qemu.wav")
                shutil.copyfile(AUDIO_QEMU_WAV, dst)
                print(f"  evidence: {dst}")
            if os.path.exists(ppm_path):
                # The PNG is the committed evidence; keep the PPM in build/.
                pass


def run_window_repeat_stage(image: str, timeout: float, count: int = 10,
                            evidence_dir: str | None = None
                            ) -> tuple[bool, dict]:
    """Launch the real Firefox window `count` times in one boot.

    This is the deterministic content-process launch gate.  Each iteration
    clears the disposable profile lock, launches `moz-launch`, waits for the
    xdg_toplevel map and a live sandboxed content-process leader, then kills
    the browser and waits for its exit before the next launch.  A harness
    retry cannot turn a failed iteration into a pass: any missing map, missing
    content leader or failed exit stops the run.
    """
    os.makedirs(BUILD, exist_ok=True)
    tag = "firefox-window-repeat-bios"
    log_path = os.path.join(BUILD, tag + ".log")
    json_path = os.path.join(BUILD, tag + ".json")
    report: dict = {
        "mode": "bios",
        "stage": "window-repeat",
        "image": image,
        "image_bytes": os.path.getsize(image),
        "image_sha256": file_sha256(image),
        "expected": {"count": count, "compositor": WINDOW_COMPOSITOR_CMD,
                     "launch": window_launch_cmd("about:blank")},
        "launches": [],
        "result": "FAIL",
    }
    boot_dir = None if os.environ.get("FERRUM_FIREFOX_SNAPSHOT") == "1" \
        else tempfile.mkdtemp(prefix="ferrum-ff-repeat-")
    serial = bytearray()
    q = None
    try:
        if boot_dir:
            boot_image = os.path.join(boot_dir, "disk.img")
            sparse_copy(image, boot_image)
        else:
            boot_image = image
        q = Qemu(boot_image, mode="bios",
                 memory=int(os.environ.get("FERRUM_FIREFOX_MEMORY", "2048")),
                 window=True, nic="none",
                 snapshot=os.environ.get("FERRUM_FIREFOX_SNAPSHOT") == "1")
        q.start()
        boot = q.read_until(SHELL_PROMPT, 600)
        serial += boot
        if b"FerrumOS" not in boot or re.search(SHELL_PROMPT, boot, re.M) is None:
            raise Fail("window-repeat: no FerrumOS shell prompt:\n"
                       + boot.decode("utf-8", "replace")[-6000:])
        q.send(WINDOW_COMPOSITOR_CMD)
        ready = q.read_until(b"WAYLAND-READY socket=/run/wayland-0", 600)
        serial += ready
        if b"WAYLAND-READY socket=/run/wayland-0" not in ready:
            raise Fail("window-repeat: compositor did not become ready:\n"
                       + ready.decode("utf-8", "replace")[-6000:])
        q.read_until(SHELL_PROMPT, 30)
        launch_cmd = window_launch_cmd(
            "about:blank",
            ipcdiag=os.environ.get("FERRUM_FIREFOX_PAGE_IPCDIAG") == "1")
        for i in range(count):
            q.send(f"rm -f {PROFILE}/lock {PROFILE}/.parentlock")
            q.read_until(SHELL_PROMPT, 30)
            q.send(launch_cmd)
            blob = bytearray()
            pid = None
            map_seen = False
            deadline = time.time() + timeout
            while time.time() < deadline:
                chunk = q.read_until(rb"(?!)", 5)
                blob += chunk
                serial += chunk
                bad = window_failure(bytes(blob))
                if bad:
                    raise Fail(f"window-repeat: launch {i + 1} hit a forbidden "
                               "marker: " + bad)
                m = re.search(
                    rb"linux-spawn: pid (\d+) started \(/disk/bin/moz-launch\)",
                    blob)
                if m:
                    pid = int(m.group(1))
                if pid is not None and b"WAYLAND-MAP" in blob:
                    map_seen = True
                    break
            if pid is None or not map_seen:
                raise Fail(f"window-repeat: launch {i + 1} did not map a "
                           "toplevel:\n"
                           + bytes(blob).decode("utf-8", "replace")[-8000:])
            q.send(WINDOW_SANDBOX_STATUS_CMD)
            sandbox_out = q.read_until(
                rb"SANDBOX-PROC (?:count=|none)", 330)
            sandbox_out += q.read_until(SHELL_PROMPT, 30)
            serial += sandbox_out
            blob += sandbox_out
            sandbox = window_sandbox_proof(bytes(blob), sandbox_out)
            leaders = [p for p in sandbox.get("content_processes", [])
                       if p.get("seccomp") == 2
                       and p.get("no_new_privs") == 1]
            if not leaders:
                raise Fail(f"window-repeat: launch {i + 1} has no live "
                           "sandboxed content leader:\n"
                           + sandbox_out.decode("utf-8", "replace")[-8000:])
            report["launches"].append({
                "n": i + 1,
                "pid": pid,
                "toplevel": window_toplevel(bytes(blob)),
                "content": leaders,
            })
            q.send(f"kill {pid}")
            killed = q.read_until(rb"linux: pid %d exited" % pid, 90)
            serial += killed
            if not re.search(rb"linux: pid %d exited" % pid, killed):
                q.send(f"kill -9 {pid}")
                killed += q.read_until(rb"linux: pid %d exited" % pid, 60)
                serial += killed
            if not re.search(rb"linux: pid %d exited" % pid, killed):
                raise Fail(f"window-repeat: launch {i + 1} (pid {pid}) did not "
                           "exit after SIGTERM/SIGKILL:\n"
                           + killed.decode("utf-8", "replace")[-8000:])
            # Let the compositor process the destroy before the next launch.
            q.read_until(SHELL_PROMPT, 30)
        report["result"] = "PASS"
        report["count"] = len(report["launches"])
        return True, report
    except Exception as e:  # noqa: BLE001 - transcript is the evidence
        report["error"] = f"{type(e).__name__}: {e}"
        report["serial_excerpt_tail"] = bytes(serial)[-8000:].decode(
            "utf-8", "replace")
        return False, report
    finally:
        if q is not None:
            q.stop()
        with open(log_path, "w", encoding="utf-8", errors="replace") as f:
            f.write(bytes(serial).decode("utf-8", "replace"))
        with open(json_path, "w") as f:
            json.dump(report, f, indent=1, sort_keys=True)
            f.write("\n")
        report["json"] = json_path
        report["log"] = log_path
        if evidence_dir:
            os.makedirs(evidence_dir, exist_ok=True)
            for src, ext in ((log_path, "log"), (json_path, "json")):
                if os.path.exists(src):
                    dst = os.path.join(evidence_dir, tag + "." + ext)
                    shutil.copyfile(src, dst)
                    print(f"  evidence: {dst}")
        if boot_dir:
            shutil.rmtree(boot_dir, ignore_errors=True)


def headless_page_net_main(a) -> int:
    """Headless Firefox loads a real HTTP page through the guest TCP stack.

    This is the network half of the headless path (the screenshot pixel
    checker already exists), and it does not depend on the e10s content-frame
    handoff: `--headless --screenshot` renders in the browser process.  The
    fixture is an ordinary page served by the host over QEMU user networking,
    so DNS is not exercised (the guest uses the slirp IP); the HTTP request,
    response, HTML/CSS layout, font selection and the PNG write are real.

    PASS requires:
      * the shell returns and the command exits 0,
      * `/disk/ff-net.png` exists, is a valid PNG of at least 320x240 and is
        not a blank/background-only image (a real block-colour page),
      * the fixture server recorded a GET for the exact path, and
      * no forbidden marker (crash, headless-off, TLS fallback) appears.
    """
    import http.server
    import threading
    print("Firefox on FerrumOS: headless network page (guest TCP/HTTP)")
    os.makedirs(BUILD, exist_ok=True)
    image = a.image or a.net_image
    if not a.skip_image_build and not a.image:
        try:
            image = window_image.ensure_image(out=a.net_image,
                                              rebuild=a.rebuild_image)
        except window_image.Skip as e:
            print(f"firefox_test: SKIP network image: {e}", file=sys.stderr)
            return 2
    if not os.path.exists(image):
        print(f"firefox_test: missing image {image}", file=sys.stderr)
        return 2
    header_ok, header_note = check_kernel_header(image)
    print(f"kernel header: {'OK' if header_ok else 'BAD'}: {header_note}")
    if not header_ok:
        return 2

    page = (b"<!doctype html><html><head><meta charset=utf-8>"
            b"<title>FERRUM-HEADLESS-NET</title><style>"
            b"html,body{margin:0;padding:0;width:100%;height:100%;"
            b"background:#101820}"
            b"#band{height:30vh;background:#ffffff;color:#000000;"
            b"font:bold 40px sans-serif;display:flex;align-items:center;"
            b"justify-content:center}#row{height:70vh;display:flex}"
            b"#row div{flex:1 1 0}"
            b"#r{background:#d00000}#g{background:#00a000}#b{background:#0000d0}"
            b"</style></head><body><div id=band>FERRUM HEADLESS NETWORK</div>"
            b"<div id=row><div id=r></div><div id=g></div><div id=b></div>"
            b"</div></body></html>")
    seen: list[str] = []
    lock = threading.Lock()

    class H(http.server.BaseHTTPRequestHandler):
        def do_GET(self):
            with lock:
                seen.append(self.path)
            self.send_response(200)
            self.send_header("Content-Type", "text/html; charset=utf-8")
            self.send_header("Content-Length", str(len(page)))
            self.end_headers()
            self.wfile.write(page)

        def log_message(self, *_a):
            pass

    srv = http.server.ThreadingHTTPServer(("127.0.0.2", 0), H)
    port = srv.server_address[1]
    t = threading.Thread(target=srv.serve_forever, daemon=True)
    t.start()
    boot_dir = tempfile.mkdtemp(prefix="ferrum-ff-netheadless-")
    boot_image = os.path.join(boot_dir, "disk.img")
    sparse_copy(image, boot_image)
    q = Qemu(boot_image, mode="bios",
             memory=int(os.environ.get("FERRUM_FIREFOX_MEMORY", "2048")),
             headless_nic="user,model=e1000")
    report: dict = {"image": image, "url": f"http://10.0.2.2:1/netpage.html",
                    "server_port": port, "paths": seen, "result": "FAIL"}
    transcript = bytearray()
    ok = False
    try:
        q.start()
        boot = q.read_until(SHELL_PROMPT, 600)
        transcript += boot
        if re.search(SHELL_PROMPT, boot, re.M) is None:
            raise Fail("netheadless: no shell prompt")
        # QEMU user-net maps guest 10.0.2.2 to the host loopback, so serve on
        # a host port and point the guest at the slirp gateway with that port.
        # (The guest port is the host port: slirp forwards by port number.)
        report["url"] = f"http://10.0.2.2:{port}/netpage.html"
        # A profile on /disk makes every Firefox profile write an FFS2
        # commit; under TCG that is tens of seconds each and dominates the
        # run.  The README documents the supported alternative: an empty
        # memfs profile keeps profile state off the disk while the PNG still
        # lands on /disk.  This stage is about the network page, not profile
        # persistence (the `nss`/`headless` stages cover the seeded profile).
        # Use the same seeded profile the working `headless` stage uses.
        # (A memfs copy would avoid per-write FFS2 commits, but the guest
        # shell is a line-oriented console, not a PTY: interleaving setup
        # commands with the harness's prompt reads misfires, and the staged
        # profiles.ini names the /disk path absolutely.)  The stage timeout
        # therefore covers the profile writes, which are slow under TCG.
        cmd = ("linux /disk/firefox/firefox-bin --headless --no-remote "
               f"--profile {PROFILE} --screenshot /disk/ff-net.png "
               f"{report['url']}")
        # `linux` spawns and returns; wait for the process to exit.  Startup
        # under TCG is slow, and the first run also creates every profile
        # file, so the wait uses the full stage timeout.
        end = time.time() + max(a.timeout, 3600.0)
        q.send(cmd)
        while time.time() < end:
            chunk = q.read_until(rb"(?!)", 5)
            transcript += chunk
            if b"linux: pid" in transcript and re.search(
                    rb"linux: pid \d+ exited \(0\)", transcript):
                break
        exited = re.search(rb"linux: pid \d+ exited \(0\)", transcript)
        report["exited_zero"] = exited is not None
        if exited is None:
            raise Fail("netheadless: Firefox did not exit 0; serial tail:\n"
                       + bytes(transcript)[-4000:].decode("utf-8", "replace"))
        with lock:
            report["paths"] = list(seen)
        if "/netpage.html" not in seen:
            raise Fail("netheadless: the fixture server never received "
                       f"GET /netpage.html (saw {seen})")
        png_host = extract_guest(boot_image, "/disk/ff-net.png", boot_dir)
        if not png_host:
            raise Fail("netheadless: Firefox wrote no /disk/ff-net.png")
        data = open(png_host, "rb").read()
        stats = png_stats(data)
        report["png"] = stats
        report["png_host"] = png_host
        os.replace(png_host, os.path.join(BUILD, "firefox-net-headless.png"))
        report["png_host"] = os.path.join(BUILD, "firefox-net-headless.png")
        if stats["width"] < 320 or stats["height"] < 240:
            raise Fail(f"netheadless: PNG is {stats['width']}x{stats['height']}")
        if stats["nonbackground_pct"] < 20.0:
            raise Fail("netheadless: PNG is essentially blank "
                       f"({stats['nonbackground_pct']}% non-background); the "
                       "network page did not render")
        if stats["red_pct"] < 1.0 or stats["green_pct"] < 1.0 \
                or stats["blue_pct"] < 1.0:
            raise Fail("netheadless: the three fixture blocks are not all "
                       f"present (rgb {stats['red_pct']}/"
                       f"{stats['green_pct']}/{stats['blue_pct']}%)")
        ok = True
        report["result"] = "PASS"
        return 0
    except Fail as e:
        report["error"] = str(e)
        print(f"  FAIL: {e}")
        return 1
    finally:
        try:
            q.stop()
        except Exception:
            pass
        try:
            srv.shutdown()
        except Exception:
            pass
        with open(os.path.join(BUILD, "firefox-net-headless.log"), "wb") as f:
            f.write(bytes(transcript))
        with open(os.path.join(BUILD, "firefox-net-headless.json"), "w") as f:
            json.dump(report, f, indent=1, sort_keys=True)
            f.write("\n")
        print(f"  serial: {os.path.join(BUILD, 'firefox-net-headless.log')}")
        print(f"  report: {os.path.join(BUILD, 'firefox-net-headless.json')}")
        if ok:
            print(f"  png: {os.path.join(BUILD, 'firefox-net-headless.png')} "
                  f"sha256 {file_sha256(os.path.join(BUILD, 'firefox-net-headless.png'))}")
        shutil.rmtree(boot_dir, ignore_errors=True)


def window_net_main(a) -> int:
    """HTTP redirect -> trusted HTTPS page, then an untrusted-certificate page.

    Both stages boot the same CA-bearing image.  The host server log is the
    external half of the proof: the redirect really issued a 302, the trusted
    listener really received a GET, and the untrusted listener saw a TLS
    handshake failure and no HTTP request (so there was no plaintext
    fallback).
    """
    print("Firefox on FerrumOS: network window gate "
          "(HTTP redirect -> HTTPS, then untrusted TLS)")
    if a.mode == "uefi":
        print("firefox_test: the window network stage is BIOS-only; UEFI is "
              "not attempted", file=sys.stderr)
        return 2
    try:
        certs = ensure_net_certs()
        server, ready, server_log = start_net_server(certs)
    except (Fail, OSError) as e:
        print(f"firefox_test: network fixture setup failed: {e}",
              file=sys.stderr)
        return 2
    try:
        if a.image:
            image = a.image
        else:
            image = a.net_image
        if not a.skip_image_build:
            try:
                image = window_image.ensure_image(
                    out=image, rebuild=a.rebuild_image, test_ca=certs["ca"])
            except window_image.Skip as e:
                print(f"firefox_test: SKIP window image: {e}", file=sys.stderr)
                return 2
            except (window_image.Fail, OSError) as e:
                print(f"firefox_test: window image build failed: {e}",
                      file=sys.stderr)
                return 2
        elif not os.path.exists(image):
            print(f"firefox_test: missing network window image {image}",
                  file=sys.stderr)
            return 2
        header_ok, header_note = check_kernel_header(image)
        print(f"kernel header: {'OK' if header_ok else 'BAD'}: {header_note}")
        if not header_ok:
            return 2

        https_url = f"https://10.0.2.2:{ready['https']}/{NET_FIXTURE}"
        http_url = f"http://10.0.2.2:{ready['http']}/{NET_FIXTURE}"
        redirect_url = f"http://10.0.2.2:{ready['http']}/redirect"
        expected_http = NET_TITLE_PREFIX + http_url
        expected_https = NET_TITLE_PREFIX + https_url
        print(f"  http: {http_url}")
        ok0, rep0 = run_window_stage(
            image, a.timeout, a.evidence_dir, page=True,
            url=http_url, expected_title=expected_http, net_mode="http",
            tag="firefox-window-net-http-bios")
        print(f"  redirect: {redirect_url} -> {https_url}")
        ok1, rep1 = run_window_stage(
            image, a.timeout, a.evidence_dir, page=True,
            url=redirect_url, expected_title=expected_https,
            net_mode="redirect", tag="firefox-window-net-redirect-bios")
        bad_url = f"https://10.0.2.2:{ready['bad']}/{NET_FIXTURE}"
        print(f"  untrusted TLS: {bad_url}")
        ok2, rep2 = run_window_stage(
            image, a.timeout, a.evidence_dir, page=True,
            url=bad_url, net_mode="tls-fail",
            tag="firefox-window-net-tlsfail-bios")

        events = read_net_server_log(server_log)
        http_gets = [e for e in events
                     if e.get("event") == "request"
                     and e.get("scheme") == "http"
                     and e.get("path") == "/" + NET_FIXTURE
                     and e.get("status") == 200]
        redirects = [e for e in events
                     if e.get("event") == "request"
                     and e.get("scheme") == "http"
                     and e.get("path") == "/redirect"]
        https_gets = [e for e in events
                      if e.get("event") == "request"
                      and e.get("scheme") == "https"
                      and e.get("status") == 200]
        bad_tls = [e for e in events
                   if e.get("event") == "tls_error"
                   and e.get("scheme") == "bad-https"]
        bad_gets = [e for e in events
                    if e.get("event") == "request"
                    and e.get("scheme") == "bad-https"]
        report = {
            "result": "PASS" if ok0 and ok1 and ok2 else "FAIL",
            "image": image,
            "image_sha256": file_sha256(image),
            "http": rep0,
            "redirect": rep1,
            "tls_fail": rep2,
            "certs": {
                "ca_sha256": file_sha256(certs["ca"]),
                "server_sha256": file_sha256(certs["cert"]),
                "bad_sha256": file_sha256(certs["bad_cert"]),
                "ca_subject": openssl_subject(certs["ca"]),
                "server_subject": openssl_subject(certs["cert"]),
                "server_san": openssl_san(certs["cert"]),
            },
            "server_log": server_log,
            "server_events": {
                "http_get_200": len(http_gets),
                "redirect_302": len(redirects),
                "https_get_200": len(https_gets),
                "bad_tls_error": len(bad_tls),
                "bad_http_requests": len(bad_gets),
            },
        }
        json_path = os.path.join(BUILD, "firefox-window-net-bios.json")
        with open(json_path, "w") as f:
            json.dump(report, f, indent=1, sort_keys=True)
            f.write("\n")
        print()
        print("Firefox network window gate")
        if http_gets:
            print(f"  PASS HTTP: {len(http_gets)} GET /{NET_FIXTURE}")
        else:
            print("  FAIL HTTP: the HTTP listener never served the fixture")
        if redirects:
            print(f"  PASS redirect: HTTP 302 -> {redirects[-1].get('location')}")
        else:
            print("  FAIL redirect: the HTTP listener never saw /redirect")
        if https_gets:
            print(f"  PASS trusted HTTPS: {len(https_gets)} GET /{NET_FIXTURE}")
        else:
            print("  FAIL trusted HTTPS: the HTTPS listener never served the page")
        if bad_tls:
            print(f"  PASS untrusted TLS: {len(bad_tls)} handshake failure(s), "
                  f"{len(bad_gets)} HTTP request(s) on that listener")
        else:
            print("  FAIL untrusted TLS: no handshake failure was observed")
        if bad_gets:
            print("  FAIL untrusted TLS: the rejected listener served an HTTP "
                  "request (plaintext fallback)")
        if ok0:
            print(f"  PASS HTTP title: {rep0.get('title_proof')!r}")
        if ok1:
            print(f"  PASS redirect title: {rep1.get('title_proof')!r}")
        if ok2:
            stats = rep2.get("pixels", {}).get("stats", {})
            blocks = stats.get("blocks", {})
            block_px = {k: v.get("pixels") for k, v in blocks.items()}
            print("  PASS TLS failure page: no fixture colour blocks "
                  f"({block_px})")
        print(f"  json: {json_path}")
        good = (ok0 and ok1 and ok2 and http_gets and redirects and https_gets
                and bad_tls and not bad_gets)
        return 0 if good else 1
    finally:
        server.terminate()
        try:
            server.wait(timeout=5)
        except subprocess.TimeoutExpired:
            server.kill()


def openssl_subject(path: str) -> str:
    r = subprocess.run(["openssl", "x509", "-noout", "-subject", "-in", path],
                       capture_output=True, text=True)
    return (r.stdout or r.stderr).strip()


def openssl_san(path: str) -> str:
    r = subprocess.run(["openssl", "x509", "-noout", "-ext",
                        "subjectAltName", "-in", path],
                       capture_output=True, text=True)
    return (r.stdout or r.stderr).strip()


def window_nss_main(a) -> int:
    """Prove guest Firefox opens cert9.db and key4.db, not just that they exist.

    The HTTPS listener requires a client certificate signed by the gate CA.
    A successful GET therefore means NSS read the CA and the client cert from
    cert9.db, read the matching private key from key4.db, and signed the TLS
    handshake.  The server records the peer certificate subject; the page's
    title records the exact URL the content process loaded.
    """
    print("Firefox on FerrumOS: guest NSS SQL DB + mutual-TLS window gate")
    if a.mode == "uefi":
        print("firefox_test: the window NSS stage is BIOS-only; UEFI is not "
              "attempted", file=sys.stderr)
        return 2
    try:
        certs = ensure_net_certs()
        server, ready, server_log = start_net_server(
            certs, require_client_cert=True)
    except (Fail, OSError) as e:
        print(f"firefox_test: NSS fixture setup failed: {e}", file=sys.stderr)
        return 2
    try:
        image = a.image or a.nss_image
        if not a.skip_image_build:
            try:
                image = window_image.ensure_image(
                    out=image, rebuild=a.rebuild_image, test_ca=certs["ca"],
                    client_p12=certs["client_p12"])
            except window_image.Skip as e:
                print(f"firefox_test: SKIP NSS window image: {e}",
                      file=sys.stderr)
                return 2
            except (window_image.Fail, OSError) as e:
                print(f"firefox_test: NSS window image build failed: {e}",
                      file=sys.stderr)
                return 2
        elif not os.path.exists(image):
            print(f"firefox_test: missing NSS window image {image}",
                  file=sys.stderr)
            return 2
        header_ok, header_note = check_kernel_header(image)
        print(f"kernel header: {'OK' if header_ok else 'BAD'}: {header_note}")
        if not header_ok:
            return 2
        url = f"https://10.0.2.2:{ready['https']}/{NET_FIXTURE}"
        expected = NET_TITLE_PREFIX + url
        ok, rep = run_window_stage(
            image, a.timeout, a.evidence_dir, page=True, url=url,
            expected_title=expected, net_mode="nss",
            tag="firefox-window-nss-bios")
        events = read_net_server_log(server_log)
        gets = [e for e in events
                if e.get("event") == "request"
                and e.get("scheme") == "https"
                and e.get("path") == "/" + NET_FIXTURE
                and e.get("status") == 200]
        with_cert = [e for e in gets if e.get("client_cert_cn")]
        report = {
            "result": "PASS" if (ok and with_cert) else "FAIL",
            "image": image,
            "image_sha256": file_sha256(image),
            "url": url,
            "require_client_cert": True,
            "server_events": {
                "https_get_200": len(gets),
                "with_client_cert": len(with_cert),
                "client_cert_cn": (with_cert[-1].get("client_cert_cn")
                                   if with_cert else ""),
                "client_cert_subject": (with_cert[-1].get("client_cert_subject")
                                        if with_cert else {}),
            },
            "staged_nss": staged_nss_policy(),
            "window": rep,
            "server_log": server_log,
            "certs": {
                "ca_sha256": file_sha256(certs["ca"]),
                "client_p12_sha256": file_sha256(certs["client_p12"]),
                "client_subject": openssl_subject(certs["client_cert"]),
            },
        }
        json_path = os.path.join(BUILD, "firefox-window-nss-bios.json")
        with open(json_path, "w") as f:
            json.dump(report, f, indent=1, sort_keys=True)
            f.write("\n")
        print()
        print("Firefox guest NSS SQL DB gate")
        if ok:
            print(f"  PASS page: {url} rendered inside the mapped toplevel")
            sb = rep.get("sandbox", {})
            print(f"  PASS content sandbox: level {rep.get('content_sandbox_level')}, "
                  f"Seccomp: 2 / NoNewPrivs: 1 in "
                  f"{len(sb.get('content_processes', []))} content process")
        else:
            print(f"  FAIL window: {rep.get('error')}")
        if gets:
            print(f"  PASS HTTPS: {len(gets)} GET with a verified server cert")
        else:
            print("  FAIL HTTPS: no trusted request reached the listener")
        if with_cert:
            print(f"  PASS NSS client cert: {with_cert[-1].get('client_cert_cn')} "
                  f"({with_cert[-1].get('client_cert_serial')})")
            print("  PASS cert9.db/key4.db: CA, personal cert and private key "
                  "were read and used by the guest NSS")
        else:
            print("  FAIL NSS client cert: the listener received no client "
                  "certificate (key4.db/cert9.db not used)")
        print(f"  json: {json_path}")
        return 0 if report["result"] == "PASS" else 1
    finally:
        server.terminate()
        try:
            server.wait(timeout=5)
        except subprocess.TimeoutExpired:
            server.kill()


def window_audio_headless_main(a) -> int:
    print("Firefox on FerrumOS: real WAV playback via native PulseAudio "
          "(headless audio gate)")
    if a.mode == "uefi":
        print("firefox_test: the headless audio stage is BIOS-only; UEFI is "
              "not attempted", file=sys.stderr)
        return 2
    image = a.image or AUDIO_HEADLESS_IMAGE
    if not a.skip_image_build:
        try:
            image = window_image.ensure_image(
                out=image, rebuild=a.rebuild_image, with_audio=True)
        except window_image.Skip as e:
            print(f"firefox_test: SKIP headless audio image: {e}",
                  file=sys.stderr)
            return 2
        except (window_image.Fail, OSError) as e:
            print(f"firefox_test: headless audio image build failed: {e}",
                  file=sys.stderr)
            return 2
    elif not os.path.exists(image):
        print(f"firefox_test: missing headless audio image {image}",
              file=sys.stderr)
        return 2
    header_ok, header_note = check_kernel_header(image)
    print(f"kernel header: {'OK' if header_ok else 'BAD'}: {header_note}")
    if not header_ok:
        return 2
    ok, rep = run_audio_headless_stage(image, a.timeout, a.evidence_dir)
    print()
    print("Firefox headless audio gate")
    if ok:
        au = rep.get("audio", {})
        print(f"  PASS media states: {' -> '.join(rep.get('state_events', []))}")
        print(f"  PASS PulseAudio: native server protocol v20, HDA bound, real "
              "libpulse.so.0 client (cubeb)")
        print(f"  PASS QEMU WAV: {au.get('seconds', 0):.2f}s @ {au.get('rate')} "
              f"Hz {au.get('channels')}ch, rms {au.get('rms', 0):.1f}, peak "
              f"{au.get('peak', 0)}, {au.get('target_hz')} Hz bin dominates "
              f"{au.get('tone_ratio', 0):.2f}x, active "
              f"{au.get('active_seconds', 0):.2f}s")
        print(f"  PASS capture: {AUDIO_QEMU_WAV} sha256 "
              f"{au.get('qemu_wav_sha256', '')}")
        ex = rep.get("firefox_exit")
        if ex == 0:
            print("  PASS Firefox exit: 0 after the screenshot")
        else:
            print("  NOTE Firefox exit: not observed after the screenshot "
                  "(audio evidence is complete; clean shutdown remains a "
                  "separate blocker)")
        print(f"  serial: {rep.get('log')}")
        print(f"  json:   {rep.get('json')}")
        print("\n  RESULT: PASS")
        return 0
    print(f"  FAIL {rep.get('error', 'headless audio failed')}")
    print(f"  serial: {rep.get('log')}")
    print(f"  json:   {rep.get('json')}")
    print("\n  RESULT: FAIL")
    return 1


def window_repeat_main(a) -> int:
    print("Firefox on FerrumOS: repeated content-process launches")
    image = a.image or a.net_image
    if not os.path.exists(image):
        print(f"firefox_test: missing repeat image {image}", file=sys.stderr)
        return 2
    count = int(os.environ.get("FERRUM_FIREFOX_REPEAT_COUNT",
                               str(a.repeat_count)))
    ok, report = run_window_repeat_stage(
        image, a.timeout, count=count, evidence_dir=a.evidence_dir)
    print()
    print(f"Firefox repeated content launches: {report.get('count', 0)}/"
          f"{count} deterministic")
    for launch in report.get("launches", []):
        content = launch.get("content", [])
        print(f"  PASS launch {launch['n']}: moz-launch pid {launch['pid']}, "
              f"toplevel surface {launch['toplevel']['surface']}, content "
              + ", ".join(f"{c['pid']}({c['name']})" for c in content))
    if not ok:
        print(f"  FAIL: {report.get('error', 'unknown')}")
        tail = report.get("serial_excerpt_tail", "")
        if tail:
            print(tail[-4000:])
    print(f"  json: {report.get('json')}")
    return 0 if ok else 1


def window_main(a) -> int:
    audio = a.stage == "window-audio"
    input_mode = a.stage == "window-input"
    page = a.stage == "window-page" or audio
    print("Firefox on FerrumOS: non-headless Wayland window "
          + ("(audio page)" if audio
             else "(pointer/keyboard input)" if input_mode
             else "(local page)" if page else "(about:blank)"))
    if a.mode == "uefi":
        print("firefox_test: the window M1 stage is BIOS-only; UEFI is not "
              "attempted", file=sys.stderr)
        return 2
    if a.mode == "both":
        print("  note: window M1 runs on BIOS only; UEFI is not attempted")
    try:
        if a.image:
            image = a.image
            if not os.path.exists(image):
                print(f"firefox_test: missing image {image}", file=sys.stderr)
                return 2
        elif a.skip_image_build:
            image = a.audio_image if audio else a.window_image
            if not os.path.exists(image):
                print(f"firefox_test: missing window image {image}",
                      file=sys.stderr)
                return 2
        else:
            image = window_image.ensure_image(
                out=(a.audio_image if audio else a.window_image),
                rebuild=a.rebuild_image, with_audio=audio)
    except window_image.Skip as e:
        print(f"firefox_test: SKIP window image: {e}", file=sys.stderr)
        print("firefox_test: run compat/firefox/fetch.sh and "
              "python3 compat/firefox/stage-libs.py / stage-profile.py first",
              file=sys.stderr)
        return 2
    except (window_image.Fail, OSError) as e:
        print(f"firefox_test: window image build failed: {e}", file=sys.stderr)
        return 2
    header_ok, header_note = check_kernel_header(image)
    print(f"kernel header: {'OK' if header_ok else 'BAD'}: {header_note}")
    if not header_ok:
        return 2
    ok, report = run_window_stage(image, a.timeout, a.evidence_dir, page=page,
                                  audio=audio,
                                  input_mode=input_mode,
                                  url=(WINDOW_INPUT_URL if input_mode else None))
    print()
    print("Firefox Wayland window (M1: "
          + ("pointer/keyboard input)" if input_mode else
             "local page content)" if page else "blank xdg_toplevel)"))
    # Process-lifecycle evidence, printed in both outcomes: a content process
    # that exited or was killed and replaced is invisible to a "some content
    # process is alive" check, but it is exactly what the per-pid census and
    # exit records show.
    life = report.get("lifecycle", {})
    if life.get("armed"):
        print(f"  lifecycle: {len(life['spawns'])} spawn, "
              f"{len(life['forks'])} fork, {len(life['execs'])} exec, "
              f"{len(life['renames'])} rename, "
              f"{len(life['exits'])} exit, {len(life['signals'])} signal, "
              f"{len(life['kills'])} kill, {len(life['reaps'])} reap, "
              f"{len(life['census'])} census line(s)")
        for line in report.get("lifecycle_summary", [])[:40]:
            print(f"        {line}")
        pids = report.get("content_pids_seen", [])
        if pids:
            print("        content-process pids seen: " + ", ".join(
                f"{p['pid']}({p['name']})" for p in pids))
        census = [c for c in life["census"] if c.get("pid")]
        if census:
            print("        census rows: " + ", ".join(
                f"t={c['t']} pid={c.get('pid')} {c.get('name')}"
                for c in census[-12:]))
        for line in lifecycle_verdict(life):
            print(f"        verdict: {line}")
    if ok:
        top = report["toplevel"]
        px = report["pixels"]
        print(f"  PASS image: {report['image']} "
              f"({report['image_bytes'] // 1048576} MiB, sha256 "
              f"{report['image_sha256'][:16]}...)")
        print(f"  PASS launcher: /disk/bin/moz-launch -> "
              f"/disk/firefox/firefox-bin, MOZ_HEADLESS unset")
        print(f"  PASS compositor: WAYLAND-READY, {WINDOW_XKB_SIZE}-byte "
              "XKB_V1 keymap")
        print(f"  PASS xdg_toplevel: title=\"{top['title']}\" "
              f"app_id=\"{top['app_id']}\" surface={top['surface']} "
              f"rect={top['rect']}")
        sb = report.get("sandbox", {})
        procs = sb.get("content_processes", [])
        print(f"  PASS content sandbox: level "
              f"{report['content_sandbox_level']}"
              f" (seccomp-bpf + broker), {len(procs)} content process"
              f"{'es' if len(procs) != 1 else ''} with Seccomp: 2, "
              f"NoNewPrivs: 1 "
              f"({sb.get('sandboxed_tasks', 0)} sandboxed tasks)")
        for p in procs:
            print(f"        pid {p['pid']} name={p['name']!r} "
                  f"NSpid={p['nspid']}")
        print("  PASS sandbox env: MOZ_DISABLE_CONTENT_SANDBOX is unset; "
              "MOZ_FORCE_DISABLE_E10S is unset; MOZ_SANDBOX_LOGGING=1")
        if page and not input_mode:
            blocks = px["blocks"]
            print(f"  PASS page: {WINDOW_PAGE_URL} inside the mapped toplevel")
            print(f"  PASS pixels: QMP {px['scanout'][0]}x{px['scanout'][1]}, "
                  f"visible {px['visible'][2]}x{px['visible'][3]}, red "
                  f"{blocks['red']['pixels']} px "
                  f"({blocks['red']['pct_visible']}%), green "
                  f"{blocks['green']['pixels']} px "
                  f"({blocks['green']['pct_visible']}%), blue "
                  f"{blocks['blue']['pixels']} px "
                  f"({blocks['blue']['pct_visible']}%)")
            print(f"  PASS band: y {px['band'][0]}..{px['band'][1]} "
                  f"near-white {px['band_white_pct']}% "
                  f"(>={int(WINDOW_PAGE_BAND_WHITE * 100)}%), dark text "
                  f"{px['band_text_pixels']} px "
                  f"(>={WINDOW_PAGE_TEXT_MIN}); blocks start y="
                  f"{px['block_top']}")
        elif input_mode:
            print(f"  PASS page: {report.get('page_url')} inside the mapped "
                  "toplevel")
            print(f"  PASS paint: QMP {px['scanout'][0]}x{px['scanout'][1]}, "
                  f"dark bar {px['dark_px']} px, light panel "
                  f"{px['light_px']} px, red button {px['red_px']} px")
            inp = report.get("input", {})
            b = inp.get("before", {})
            a2 = inp.get("after_click", {})
            print(f"  PASS pointer: QMP click at {a2.get('click')} -> page "
                  f"listener toggled the button (red {b.get('red_px')} -> "
                  f"{a2.get('red_px')} px, green {b.get('green_px')} -> "
                  f"{a2.get('green_px')} px)")
            t = inp.get("after_type", {})
            print(f"  PASS keyboard: QMP keys {inp.get('qcodes')} typed into "
                  f"the focused field -> toplevel title {t.get('title')!r}")
        else:
            print(f"  PASS pixels: QMP {px['scanout'][0]}x{px['scanout'][1]}, "
                  f"lower {int(WINDOW_CONTENT_BAND * 100)}% near-white "
                  f"{px['content_near_white_pct']}% (>80%), top chrome "
                  f"non-white {px['chrome_nonwhite_pct']}%, outside non-white "
                  f"{px['outside_nonwhite_pct']}%")
        if audio:
            au = report.get("audio", {})
            print(f"  PASS audio element: title \"{report.get('audio_title')}\" "
                  "reached the media ended state inside the sandboxed content "
                  "process")
            print(f"  PASS PulseAudio: native server protocol v20, real "
                  "libpulse.so.0 client (cubeb)")
            print(f"  PASS audio capture: QEMU WAV {au.get('seconds', 0):.2f}s "
                  f"@ {au.get('rate')} Hz {au.get('channels')}ch, "
                  f"rms {au.get('rms', 0):.1f}, peak {au.get('peak', 0)}, "
                  f"{au.get('target_hz')} Hz bin dominates "
                  f"{au.get('tone_ratio', 0):.2f}x "
                  f"(active {au.get('active_seconds', 0):.2f}s)")
            print(f"  PASS audio wav: {AUDIO_QEMU_WAV} "
                  f"sha256 {au.get('qemu_wav_sha256', '')}")
        print(f"  PASS no headless banner, no X11 fallback, no WAYLAND-ERROR/"
              "shm failure")
        print(f"  serial: {report['log']}")
        print(f"  png:    {report['png']} sha256 {report['png_sha256']}")
        print(f"  json:   {report['json']}")
        print("\n  RESULT: PASS")
        return 0
    print(f"  FAIL {report.get('error', 'window stage failed')}")
    print(f"  serial: {report.get('log')}")
    print(f"  json:   {report.get('json')}")
    print("\n  RESULT: FAIL")
    return 1


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--image", default=None)
    ap.add_argument("--mode", choices=("bios", "uefi", "both"), default="both")
    ap.add_argument("--memory", type=int, default=2048)
    ap.add_argument("--timeout", type=float, default=900.0)
    ap.add_argument("--stage", choices=("version", "wrapper", "headless", "page", "nss",
                                        "window", "window-page", "window-net",
                                        "window-input", "window-audio",
                                        "window-audio-headless",
                                        "window-nss", "headless-net",
                                        "window-repeat", "all"),
                    default="all")
    ap.add_argument("--log", default=os.path.join(BUILD, "firefox-test.log"))
    ap.add_argument("--json", default=os.path.join(BUILD, "firefox-report.json"))
    ap.add_argument("--errors", default=os.path.join(BUILD, "firefox-errors.log"))
    ap.add_argument("--skip-image-build", action="store_true")
    ap.add_argument("--rebuild-image", action="store_true")
    ap.add_argument("--window-image", default=WINDOW_IMAGE)
    ap.add_argument("--net-image", default=NET_IMAGE)
    ap.add_argument("--audio-image", default=AUDIO_IMAGE)
    ap.add_argument("--nss-image", default=NSS_IMAGE)
    ap.add_argument("--repeat-count", type=int, default=10)
    ap.add_argument("--evidence-dir", default=None,
                    help="copy the window serial/JSON/PNG evidence here")
    a = ap.parse_args()

    if a.stage in ("window", "window-page", "window-audio", "window-input"):
        return window_main(a)
    if a.stage == "window-audio-headless":
        return window_audio_headless_main(a)
    if a.stage == "window-net":
        return window_net_main(a)
    if a.stage == "window-nss":
        return window_nss_main(a)
    if a.stage == "headless-net":
        return headless_page_net_main(a)
    if a.stage == "window-repeat":
        return window_repeat_main(a)

    if a.mode == "both" and not (os.path.exists(OVMF_CODE) and os.path.exists(OVMF_VARS)):
        print("firefox_test: OVMF missing; running BIOS only", file=sys.stderr)
        modes = ["bios"]
    else:
        modes = ["bios", "uefi"] if a.mode == "both" else [a.mode]

    os.makedirs(BUILD, exist_ok=True)
    image = a.image or ensure_artifacts(a.skip_image_build, a.rebuild_image)
    if not os.path.exists(image):
        print(f"firefox_test: missing image {image}", file=sys.stderr)
        return 2
    header_ok, header_note = check_kernel_header(image)
    print(f"kernel header: {'OK' if header_ok else 'BAD'}: {header_note}")
    if not header_ok:
        return 2

    report: dict = {
        "bundle": BUNDLE,
        "image": image,
        "image_bytes": os.path.getsize(image),
        "image_sha256": file_sha256(image),
        "profile": PROFILE,
        "staged_nss": staged_nss_policy(),
        "mode": modes,
        "stage": a.stage,
        "runs": [],
        "result": "FAIL",
    }
    all_errors: dict[str, list[str]] = {}
    transcript_all: list[bytes] = []
    results: list[tuple[str, bool | None, str]] = []

    # The generated NSS store is exercised by the same Mozilla binary on host
    # Linux.  This isolates "is this a real Firefox-openable DB?" from the
    # separate FerrumOS storage/render blockers.
    if a.stage in ("nss", "all"):
        host_proof = host_firefox_nss_proof()
        report["host_nss_proof"] = host_proof
        results.append(("host: Firefox opens seeded NSS DB",
                        True if host_proof.get("ok") else False,
                        host_proof.get("note", "")))

    for mode in modes:
        run_dir = tempfile.mkdtemp(prefix=f"ferrum-ff-{mode}-")
        run_image = os.path.join(run_dir, "disk.img")
        sparse_copy(image, run_image)
        q = Qemu(run_image, mode, a.memory)
        transcript: list[bytes] = []
        mode_results: list[tuple[str, bool | None, str]] = []
        run: dict = {"mode": mode, "stages": [], "profile_files": {}}
        pngs: dict[str, str] = {}
        try:
            q.start()
            boot = q.read_until(SHELL_PROMPT, 300)
            transcript.append(boot)
            booted = re.search(SHELL_PROMPT, boot, re.MULTILINE) is not None
            mode_results.append(("boot", booted, "shell prompt" if booted else "no shell prompt"))
            if not booted:
                raise RuntimeError("no shell prompt")

            setup = run_case(q, "mkdir /tmp/.mozilla", 60)
            transcript.append(setup)
            blocked = False

            if a.stage in ("version", "all"):
                out = run_case(q, "linux /disk/firefox/firefox-bin --version",
                               a.timeout)
                transcript.append(out)
                ok = (b"Mozilla Firefox 160.0.1" in out
                      and re.search(rb"linux: pid \d+ exited \(0\)", out) is not None)
                note = ("Mozilla Firefox 160.0.1, exit 0" if ok
                        else "no version banner / exit 0")
                mode_results.append(("firefox-bin --version", ok, note))
                run["stages"].append({"name": "version", "ok": ok, "note": note})
                prompt_ok = re.search(SHELL_PROMPT, out, re.MULTILINE) is not None
                if not prompt_ok:
                    run["shell_blocked_after"] = "version"
                    mode_results.append(("shell after version", False,
                                         "no prompt; guest did not return from "
                                         "the version command"))
                if not ok:
                    regs = q.hmp("info registers")
                    run.setdefault("monitor", {})["version"] = regs
                    reg_path = os.path.join(BUILD, f"firefox-{mode}-version-registers.txt")
                    with open(reg_path, "w") as f:
                        f.write(regs)
                    run["register_log"] = reg_path
                if not prompt_ok:
                    # Do not queue more commands behind a blocked shell: that
                    # would make the next stage look "attempted" when it never
                    # ran.  A separate stage invocation can retry after a fix.
                    mode_results.append(("remaining stages", None,
                                         "not attempted: shell blocked after "
                                         "version (see register log)"))
                    blocked = True

            if not blocked and a.stage in ("wrapper", "all"):
                out = run_case(q, "linux /disk/firefox/firefox --version",
                               a.timeout)
                transcript.append(out)
                if b"Mozilla Firefox 160.0.1" in out:
                    mode_results.append(("firefox --version (Mozilla launcher)",
                                         True, "launcher ran through execve"))
                elif b"spawn error -8" in out:
                    mode_results.append(("firefox --version (Mozilla launcher)",
                                         None,
                                         "BLOCKED: launcher ET_EXEC at 0x200000 "
                                         "below the 4 MiB user window; spawn error -8"))
                else:
                    mode_results.append(("firefox --version (Mozilla launcher)",
                                         False, "launcher did not reach a version banner"))

            if not blocked and a.stage == "nss":
                cmd = (f"linux /disk/firefox/firefox-bin --headless --no-remote "
                       f"--profile {PROFILE} --screenshot /disk/ff-nss.png about:blank")
                out = run_case(q, cmd, min(a.timeout, 180.0))
                transcript.append(out)
                pngs["nss"] = "/disk/ff-nss.png"
                returned = re.search(SHELL_PROMPT, out, re.MULTILINE) is not None
                mode_results.append((
                    "Firefox startup with seeded NSS profile",
                    None if not returned else True,
                    "shell returned; screenshot checked below" if returned
                    else "BLOCKED before shell return (storage/render); "
                         "profile/NSS evidence extracted after QEMU stop"))
                if not returned:
                    blocked = True
                    run.setdefault("monitor", {})["nss"] = q.hmp("info registers")

            if not blocked and a.stage in ("headless", "all"):
                cmd = (f"linux /disk/firefox/firefox-bin --headless --no-remote "
                       f"--profile {PROFILE} --screenshot /disk/ff-blank.png about:blank")
                out = run_case(q, cmd, a.timeout)
                transcript.append(out)
                pngs["blank"] = "/disk/ff-blank.png"
                if re.search(SHELL_PROMPT, out, re.MULTILINE) is None:
                    blocked = True
                    mode_results.append(("shell after blank", False,
                                         "no prompt after the blank screenshot command"))
                    regs = q.hmp("info registers")
                    run.setdefault("monitor", {})["blank"] = regs
                    reg_path = os.path.join(BUILD, f"firefox-{mode}-blank-registers.txt")
                    with open(reg_path, "w") as f:
                        f.write(regs)
                    run["blank_register_log"] = reg_path

            if not blocked and a.stage in ("page", "all"):
                cmd = (f"linux /disk/firefox/firefox-bin --headless --no-remote "
                       f"--profile {PROFILE} --screenshot /disk/ff-page.png {PAGE_URL}")
                out = run_case(q, cmd, a.timeout)
                transcript.append(out)
                pngs["page"] = "/disk/ff-page.png"
                if re.search(SHELL_PROMPT, out, re.MULTILINE) is None:
                    blocked = True
                    mode_results.append(("shell after page", False,
                                         "no prompt after the page screenshot command"))
                    regs = q.hmp("info registers")
                    run.setdefault("monitor", {})["page"] = regs
                    reg_path = os.path.join(BUILD, f"firefox-{mode}-page-registers.txt")
                    with open(reg_path, "w") as f:
                        f.write(regs)
                    run["page_register_log"] = reg_path

            # Profile/NSS evidence after Firefox has exited.  This is a plain
            # listing of the writable FFS2 profile, not a synthetic DB.
            if pngs and not blocked:
                out = run_case(q, f"ls -l {PROFILE}", 60)
                transcript.append(out)
                run["profile_files"] = parse_profile_listing(
                    out.decode("utf-8", "replace"))

            if booted:
                q.send("shutdown")
                time.sleep(1)
        except Exception as e:  # noqa: BLE001 - report, do not hide
            import traceback
            traceback.print_exc()
            mode_results.append(("boot", False, f"{type(e).__name__}: {e}"))
            run["exception"] = f"{type(e).__name__}: {e}"
        finally:
            q.stop()

        # Read profile files only after QEMU has stopped writing the disk.
        # A bounded hostfs tree dump is evidence even when a name-specific
        # extraction races a still-dirty image after a hung guest.
        if pngs or a.stage in ("headless", "page", "all"):
            fs = os.path.join(run_dir, "fs.img")
            if not os.path.exists(fs):
                extract_fs(run_image, fs)
            dump = subprocess.run([hostfs(), "--image", fs],
                                  capture_output=True, text=True)
            run["profile_dump"] = [
                line for line in (dump.stdout + dump.stderr).splitlines()
                if "firefox-profile/default/" in line or "firefox-profile/profiles.ini" in line
            ]
            for name in ("prefs.js", "cert9.db", "key4.db", "pkcs11.txt",
                         "times.json", "compatibility.ini"):
                got = None
                for _try in range(2):
                    got = extract_guest(run_image, f"{PROFILE}/{name}", run_dir)
                    if got:
                        break
                    time.sleep(0.2)
                if got:
                    data = open(got, "rb").read()
                    run.setdefault("profile_get", {})[name] = {
                        "bytes": len(data),
                        "sha256": sha256(data),
                        "sqlite": data.startswith(b"SQLite format 3\0"),
                        "head": data[:64].decode("latin-1")
                        if name.endswith(".txt") else None,
                    }

            # Query the extracted NSS SQL store with the host certutil.  This
            # proves the bytes survived injection and the guest filesystem, not
            # that a blocked guest startup opened them.  The host Firefox proof
            # above is what proves the store is genuinely Firefox-openable.
            nssdir = os.path.join(run_dir, "nss")
            os.makedirs(nssdir, exist_ok=True)
            got_any = False
            for name in ("cert9.db", "key4.db", "pkcs11.txt"):
                got = extract_guest(run_image, f"{PROFILE}/{name}", run_dir)
                if got:
                    shutil.copyfile(got, os.path.join(nssdir, name))
                    got_any = True
            if got_any:
                ns = nss_db_summary(nssdir)
                run["nss_db"] = ns
                staged = staged_nss_policy() or {}
                staged_roots = staged.get("roots_imported")
                if ns.get("ok") and staged_roots is not None:
                    ns["staged_roots"] = staged_roots
                    ns["roots_match"] = ns.get("roots") == staged_roots
                    if not ns["roots_match"]:
                        ns["ok"] = False
                        ns["note"] += (f" (staged {staged_roots}); DB changed "
                                       "or root set is incomplete")
                mode_results.append((
                    "NSS DB queryable after guest run",
                    True if ns.get("ok") else False, ns.get("note", "")))
                run["stages"].append({"name": "nss-db", "ok": ns.get("ok"),
                                      "note": ns.get("note", "")})

        # Extract and validate the screenshots from the *copy* that QEMU ran.
        if pngs:
            for tag, guest in pngs.items():
                host = extract_guest(run_image, guest, run_dir)
                entry: dict = {"tag": tag, "guest": guest}
                if not host:
                    if tag == "nss":
                        entry.update({"ok": None,
                                      "note": "BLOCKED: guest did not write "
                                              "ff-nss.png; the extracted NSS DB "
                                              "is the stage evidence"})
                    else:
                        entry.update({"ok": False, "note": f"no {guest}"})
                else:
                    data = open(host, "rb").read()
                    save = os.path.join(BUILD, f"firefox-{mode}-{tag}.png")
                    with open(save, "wb") as f:
                        f.write(data)
                    try:
                        stats = png_stats(data)
                        entry.update(stats)
                        entry["host_path"] = save
                        if tag in ("blank", "nss"):
                            # about:blank is expected to be white.  A real PNG
                            # with the right dimensions is the evidence; do not
                            # claim rendered content.
                            ok = (stats["width"] >= 320 and stats["height"] >= 240
                                  and stats["nonbackground_pct"] <= 5.0)
                            note = (f"PNG {stats['width']}x{stats['height']}, "
                                    f"{stats['bytes']} bytes, sha256 "
                                    f"{stats['sha256'][:16]}..., "
                                    f"{stats['nonbackground_pct']}% non-background "
                                    f"(white about:blank expected)")
                        else:
                            ok = (stats["width"] >= 320 and stats["height"] >= 240
                                  and stats["nonbackground_pct"] > 0.5
                                  and stats["red_pct"] > 0.05
                                  and stats["green_pct"] > 0.05
                                  and stats["blue_pct"] > 0.05)
                            note = (f"PNG {stats['width']}x{stats['height']}, "
                                    f"{stats['bytes']} bytes, sha256 "
                                    f"{stats['sha256'][:16]}..., "
                                    f"{stats['nonbackground_pct']}% non-background, "
                                    f"red/green/blue {stats['red_pct']}/"
                                    f"{stats['green_pct']}/{stats['blue_pct']}%")
                        entry.update({"ok": ok, "note": note})
                    except PngError as e:
                        entry.update({"ok": False, "note": f"invalid PNG: {e}"})
                run["stages"].append({"name": f"screenshot-{tag}",
                                      "ok": entry.get("ok"),
                                      "note": entry.get("note"),
                                      "png": entry})
                mode_results.append((f"headless {tag} screenshot",
                                     entry.get("ok"), entry.get("note", "")))

        text = b"\n--- stage ---\n".join(transcript).decode("utf-8", "replace")
        errs = classify_errors(text)
        for k, v in errs.items():
            all_errors.setdefault(k, [])
            for line in v:
                if line not in all_errors[k]:
                    all_errors[k].append(line)
        run["errors"] = errs
        run["log"] = os.path.join(BUILD, f"firefox-{mode}.log")
        with open(run["log"], "wb") as f:
            f.write(b"\n--- stage ---\n".join(transcript))
        report["runs"].append(run)
        transcript_all.extend(transcript)
        results.extend([(f"{mode}: {n}", ok, note) for n, ok, note in mode_results])

    # Write the combined transcript and classified error log.
    with open(a.log, "wb") as f:
        f.write(b"\n--- mode ---\n".join(transcript_all))
    lines = []
    for k in sorted(all_errors):
        lines.append(f"## {k}")
        lines.extend(all_errors[k])
        lines.append("")
    with open(a.errors, "w") as f:
        f.write("\n".join(lines))

    required_ok = a.stage != "wrapper"
    print()
    print("Firefox on FerrumOS")
    for name, ok, note in results:
        tag = "PASS" if ok is True else ("BLOCKED" if ok is None else "FAIL")
        print(f"  {tag} {name}: {note}")
        if ok is not True and (name.startswith("bios: firefox-bin --version")
                               or name.startswith("uefi: firefox-bin --version")
                               or name.endswith(": boot")
                               or "blank screenshot" in name or "page screenshot" in name):
            required_ok = False
    # Missing requested results (for example an exception before a stage ran)
    # must not silently pass.
    names = {n for n, _ok, _note in results}
    for mode in modes:
        if a.stage in ("version", "all") and f"{mode}: firefox-bin --version" not in names:
            required_ok = False
        if a.stage in ("headless", "all") and f"{mode}: headless blank screenshot" not in names:
            required_ok = False
        if a.stage in ("page", "all") and f"{mode}: headless page screenshot" not in names:
            required_ok = False
        if a.stage == "nss" and f"{mode}: NSS DB queryable after guest run" not in names:
            required_ok = False
    if a.stage in ("nss", "all"):
        host = next((ok for n, ok, _note in results
                     if n == "host: Firefox opens seeded NSS DB"), None)
        if host is not True:
            required_ok = False
    if all_errors:
        print("\n  Classified blockers/errors (full text:" + a.errors + ")")
        for k in sorted(all_errors):
            print(f"    {k}: {len(all_errors[k])} line(s)")
            for line in all_errors[k][:3]:
                print(f"      {line[:180]}")
    report["errors"] = all_errors
    report["results"] = [{"name": n, "ok": ok, "note": note}
                         for n, ok, note in results]
    report["result"] = "PASS" if required_ok else "FAIL"
    with open(a.json, "w") as f:
        json.dump(report, f, indent=1, sort_keys=True)
        f.write("\n")
    print(f"\n  RESULT: {'PASS' if required_ok else 'FAIL'}")
    print(f"  serial: {a.log}")
    print(f"  report: {a.json}")
    print(f"  errors: {a.errors}")
    return 0 if required_ok else 1


if __name__ == "__main__":
    sys.exit(main())
