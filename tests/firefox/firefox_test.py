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
"""
from __future__ import annotations

import argparse
import hashlib
import json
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
import zlib

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
BUILD = os.path.join(ROOT, "build")
STAGE = os.path.join(ROOT, "compat", "firefox", "stage")
BUNDLE = os.path.join(ROOT, "compat", "firefox", "cache", "firefox")
DEFAULT_IMAGE = os.path.join(BUILD, "firefox-bios.img")
OVMF_CODE = "/usr/share/edk2/x64/OVMF_CODE.4m.fd"
OVMF_VARS = "/usr/share/edk2/x64/OVMF_VARS.4m.fd"
SECTOR = 512
HDR_OFF = 0x1F00
PROFILE = "/disk/firefox-profile/default"
PAGE_URL = "file:///disk/firefox-test.html"
SHELL_PROMPT = rb"(?m)^ferrum:.*[#$>] ?$"


def sha256(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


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
def ensure_artifacts(skip_image_build: bool = False, force_image: bool = False) -> str:
    if not os.path.isfile(os.path.join(BUNDLE, "firefox-bin")):
        print(f"firefox_test: SKIP: no cached Firefox bundle at {BUNDLE}", file=sys.stderr)
        print("firefox_test: fetch it (87 MiB, SHA-256 pinned) with:", file=sys.stderr)
        print("  compat/firefox/fetch.sh", file=sys.stderr)
        print("firefox_test: then stage the host library closure:", file=sys.stderr)
        print("  python3 compat/firefox/stage-libs.py", file=sys.stderr)
        raise SystemExit(2)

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
    def __init__(self, image: str, mode: str = "bios", memory: int = 2048):
        self.dir = tempfile.mkdtemp(prefix="ferrum-firefox-")
        self.sock = os.path.join(self.dir, "serial.sock")
        self.mon = os.path.join(self.dir, "monitor.sock")
        self.image = image
        self.mode = mode
        self.memory = memory
        self.proc = None
        self.ser = None
        self.vars = None
        self.buf = bytearray()
        self.lock = threading.Lock()
        self.pos = 0
        self.reader = None
        self.running = False

    def start(self):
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
            "-nic", "none", "-display", "none", "-no-reboot",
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
        """
        while self.running:
            try:
                d = self.ser.recv(65536)
                if not d:
                    break
                with self.lock:
                    self.buf.extend(d)
            except socket.timeout:
                continue
            except OSError:
                break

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
            shutil.rmtree(self.dir, ignore_errors=True)


def run_case(q: Qemu, command: str, timeout: float) -> bytes:
    q.send(command)
    return q.read_until(SHELL_PROMPT, timeout)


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


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--image", default=None)
    ap.add_argument("--mode", choices=("bios", "uefi", "both"), default="both")
    ap.add_argument("--memory", type=int, default=2048)
    ap.add_argument("--timeout", type=float, default=900.0)
    ap.add_argument("--stage", choices=("version", "wrapper", "headless", "page", "nss", "all"),
                    default="all")
    ap.add_argument("--log", default=os.path.join(BUILD, "firefox-test.log"))
    ap.add_argument("--json", default=os.path.join(BUILD, "firefox-report.json"))
    ap.add_argument("--errors", default=os.path.join(BUILD, "firefox-errors.log"))
    ap.add_argument("--skip-image-build", action="store_true")
    ap.add_argument("--rebuild-image", action="store_true")
    a = ap.parse_args()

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
