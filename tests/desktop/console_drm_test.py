#!/usr/bin/env python3
"""FerrumOS console -> DRM handoff gate (BIOS, q35, `-vga none`, virtio-gpu, QMP).

The defect this covers: with `-vga none -device virtio-gpu-pci` there is no
VGA console, so before the fix the boot log and the shell prompt had no
surface and the display stayed blank until `gui` ran.  This test proves, with
QMP pixels and no serial-only assertions:

  1. a boot with **no linear framebuffer and a virtio-gpu** puts the kernel
     text console on the DRM scanout: the boot banner and the
     `Welcome to the FerrumOS shell` / `ferrum:/#` prompt decode from
     Spleen-8x16 glyph cells in the screendump;
  2. the same display is handed to the compositor by `gui` (the desktop's
     palette appears and the text console's glyph rows stop being the only
     content), and Meta+Q returns the display to the text console with the
     shell prompt visible again;
  3. a boot with `-vga std` (linear framebuffer) still renders text through
     the firmware framebuffer and does not allocate a DRM text console.

QEMU is the test machine.  This is not a physical-hardware, VGA/VBE hardware
or multi-monitor claim.

Usage: tests/desktop/console_drm_test.py [--keep]
"""

from __future__ import annotations

import argparse
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
sys.path.insert(0, os.path.join(ROOT, "tests", "desktop"))
import desktop_test as d  # noqa: E402

w = d.w
BUILD = d.BUILD


def fail(msg: str) -> None:
    raise w.Fail(msg)


# ---------------------------------------------------------------------------
# Spleen 8x16 OCR.  The kernel table is generated from the same BDF the
# desktop font module embeds, so decoding a screendump against it is a real
# check that the *kernel console* drew the glyphs, not a painted placeholder.
# ---------------------------------------------------------------------------

_FONT: dict[tuple[int, ...], str] | None = None


def font_table() -> dict[tuple[int, ...], str]:
    global _FONT
    if _FONT is not None:
        return _FONT
    path = os.path.join(ROOT, "kernel", "src", "font.rs")
    src = open(path, encoding="utf-8").read()
    table: dict[tuple[int, ...], str] = {}
    for m in re.finditer(r"\[([0-9x, a-fA-F\n]+)\]\s*,?\s*//\s*0x([0-9a-fA-F]{2})", src):
        vals = tuple(int(v.strip(), 16) for v in m.group(1).split(","))
        if len(vals) == 16:
            table.setdefault(vals, chr(int(m.group(2), 16)))
    if len(table) < 100:
        fail(f"font table parse produced only {len(table)} glyphs from {path}")
    _FONT = table
    return table


def _pel(px, w, x: int, y: int):
    off = (y * w + x) * 3
    return px[off], px[off + 1], px[off + 2]


def glyph_at(px, w, h, x0: int, y0: int, bg, thresh=40):
    """Decode one 8x16 cell relative to the console background colour.

    Ink is any pixel far enough from `bg`, so the console's 16-colour palette
    (grey text, cyan banner, green prompt) decodes without per-colour tuning.
    Returns the character, " " for a blank cell, or None if clipped."""
    bits = []
    for r in range(16):
        row = 0
        for c in range(8):
            x, y = x0 + c, y0 + r
            if x < 0 or y < 0 or x >= w or y >= h:
                return None
            p = _pel(px, w, x, y)
            if sum(abs(p[i] - bg[i]) for i in range(3)) > thresh:
                row |= 0x80 >> c
        bits.append(row)
    if not any(bits):
        return " "
    # A faint antialias-free bitmap is exact, but QEMU's scaler can shift a
    # pixel; fall back to a nearest-glyph match when the exact pattern is
    # unknown so a single stray pixel does not abort a whole line.
    table = font_table()
    ch = table.get(tuple(bits))
    if ch is not None:
        return ch
    best, best_d = None, 1 << 30
    for pat, cand in table.items():
        d = sum(bin(a ^ b).count("1") for a, b in zip(pat, bits))
        if d < best_d:
            best, best_d = cand, d
    return best if best_d <= 6 else "?"


def text_at(px, w, h, x0: int, y0: int, cells: int, bg, thresh=40) -> str:
    out = []
    for i in range(cells):
        ch = glyph_at(px, w, h, x0 + i * 8, y0, bg, thresh)
        if ch is None:
            break
        out.append(ch)
    return "".join(out)


def find_text(px, w, h, needle: str, bg, y0=0, y1=None):
    """Scan every 16-row band for `needle` and return (x, y) of its start."""
    y1 = h - 16 if y1 is None else min(y1, h - 16)
    cols = w // 8
    for y in range(y0, y1):
        line = text_at(px, w, h, 0, y, cols, bg)
        i = line.find(needle)
        if i >= 0:
            return (i * 8, y)
    return None


def inked_cells(px, w, h, bg, y0=0, y1=None, thresh=40) -> int:
    """Number of non-blank 8x16 glyph cells in a region."""
    y1 = h if y1 is None else min(y1, h)
    n = 0
    for y in range(y0, y1 - 15, 16):
        row = 0
        for x in range(0, w - 7, 8):
            if glyph_at(px, w, h, x, y, bg, thresh) not in (" ", None):
                row += 1
        n += row
    return n


def shot(s, name: str):
    path = os.path.join(BUILD, name + ".ppm")
    s.qmp.screendump(path)
    return w.read_ppm(path)


# ---------------------------------------------------------------------------
# Sessions.  The only difference from wayland_test.Session is `-vga none`,
# which is the configuration the defect is about.
# ---------------------------------------------------------------------------


class NoVgaSession(w.Session):
    """q35 + virtio-gpu + virtio-tablet with **no** legacy VGA device."""

    def start(self):
        cmd = [
            "qemu-system-x86_64", "-M", "q35", "-cpu", "max", "-m", "1536",
            "-smp", "1", "-display", "none", "-no-reboot",
            "-serial", f"unix:{self.serial_path},server=on,wait=on",
            "-monitor", f"unix:{self.monitor_path},server=on,wait=off",
            "-qmp", f"unix:{self.qmp_path},server=on,wait=off",
            "-nic", "none",
            "-device", "virtio-tablet-pci",
            "-drive", f"file={self.image},format=raw,if=ide",
            "-vga", "none", "-device", "virtio-gpu-pci",
        ]
        self.proc = subprocess.Popen(cmd, stdout=subprocess.DEVNULL,
                                     stderr=subprocess.DEVNULL)
        self.serial = w.Serial(w.connect_unix(self.serial_path, 300))
        self.monitor = w.Monitor(w.connect_unix(self.monitor_path, 300))
        self.qmp = w.QMP(w.connect_unix(self.qmp_path, 300))
        self._pick_tablet()


def run_virtio(disk: str, transcript: list, keep: bool = False) -> None:
    s = NoVgaSession(disk, virtio=True, keep=keep)
    bg = (0x10, 0x10, 0x14)  # PALETTE[0], the console's default background
    try:
        s.start()
        boot = s.serial.read_until(b"ferrum:/# ", 240)
        transcript.append(boot)
        if b"FerrumOS" not in boot:
            fail("virtio: kernel did not boot")
        for marker in (b"console: text on virtio-gpu scanout 1280x800",
                       b"virtio-gpu: KMS card0"):
            if marker not in boot:
                fail(f"virtio: boot log missing {marker.decode()}: "
                     f"{boot[-1500:]!r}")
        # The console must have drawn into the DRM surface, not just logged it.
        # Give the final prompt flush a moment: the last glyph run is sent by
        # the same `kprintln!` that wrote the prompt.
        d.sleep(0.4)
        sw, sh, px = shot(s, "console-drm-boot")
        if (sw, sh) != (1280, 800):
            fail(f"virtio: screendump {sw}x{sh} != virtio-gpu mode 1280x800")

        banner = find_text(px, sw, sh, "FerrumOS", bg)
        if banner is None:
            fail("virtio: 'FerrumOS' banner glyphs are not in the screendump")
        print(f"  PASS boot banner glyphs on the virtio-gpu scanout at {banner}")

        welcome = find_text(px, sw, sh, "Welcome to the FerrumOS shell", bg)
        prompt = find_text(px, sw, sh, "ferrum:/#", bg, y0=min(sh - 16, 400))
        if welcome is None:
            fail("virtio: 'Welcome to the FerrumOS shell' glyphs are not on screen")
        if prompt is None:
            fail("virtio: the 'ferrum:/#' prompt glyphs are not on screen")
        cells = inked_cells(px, sw, sh, bg)
        if cells < 300:
            fail(f"virtio: only {cells} inked text cells; the console is not drawn")
        print(f"  PASS shell welcome + prompt glyphs on the scanout, {cells} inked cells")

        # The same display, now handed to the compositor by `gui`.  Mode is
        # read from the compositor's own log so the pixel geometry matches.
        gui_start = len(s.serial.all)
        s.serial.send("gui")
        d.expect(s, b"WAYLAND-READY", gui_start, 240)
        d.expect(s, b"DESKTOP-READY", gui_start, 180)
        d.expect(s, b"desktop: pid", gui_start, 60)
        allready = bytes(s.serial.all)[gui_start:]
        transcript.append(allready)
        if b"WAYLAND-NODRM" in allready:
            fail("virtio: compositor fell back to no-DRM after the console handoff")
        m = re.search(rb"WAYLAND-DRM card0 mode=(\d+)x(\d+)", allready)
        if not m:
            fail("virtio: compositor did not report a DRM mode")
        out_w, out_h = int(m.group(1)), int(m.group(2))
        # Wait for the desktop's first full commit, then sample pixels.
        d.sleep(1.2)
        sw2, sh2, px2 = shot(s, "console-drm-desktop")
        if (sw2, sh2) != (out_w, out_h):
            fail(f"virtio: desktop screendump {sw2}x{sh2} != mode {out_w}x{out_h}")
        bar = d.rect(s, rb"DESKTOP-BAR x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)", "bar")
        r, g, b = d.pixel(px2, sw2, bar[0] + 20, bar[1] + bar[3] - 3)
        if (abs(r - d.SURFACE0[0]) > 10 or abs(g - d.SURFACE0[1]) > 10
                or abs(b - d.SURFACE0[2]) > 10):
            fail(f"virtio: desktop top bar pixel is not the Ferrum Nocturne surface: "
                 f"({r},{g},{b})")
        # And the console's glyph rows are gone from the top of the screen: the
        # compositor owns the scanout now.
        if find_text(px2, sw2, sh2, "FerrumOS", bg) is not None:
            fail("virtio: the boot banner is still on screen under the desktop")
        print(f"  PASS gui took the same {out_w}x{out_h} scanout from the text console")
        transcript.append(bytes(s.serial.all)[gui_start:])

        # Exit the desktop; the shell prompt must come back on the same
        # physical display.
        quit_start = len(s.serial.all)
        d.combo(s, ["meta_l"], "q")
        d.expect(s, b"DESKTOP-QUIT", quit_start, 60)
        d.expect(s, b"desktop exited (0)", quit_start, 60)
        d.expect(s, b"ferrum:/# ", quit_start, 30)
        transcript.append(bytes(s.serial.all)[quit_start:])
        d.sleep(0.5)
        sw3, sh3, px3 = shot(s, "console-drm-after-desktop")
        if (sw3, sh3) != (out_w, out_h):
            fail(f"virtio: post-desktop screendump {sw3}x{sh3} != mode")
        if find_text(px3, sw3, sh3, "desktop exited (0)", bg) is None:
            fail("virtio: the shell did not repaint the text console after gui")
        print("  PASS Meta+Q returned the scanout to the text console")
    finally:
        s.stop()


def run_vga(disk: str, transcript: list, keep: bool = False) -> None:
    """A linear framebuffer must keep the firmware path, not adopt DRM text."""
    s = w.Session(disk, virtio=False, keep=keep)
    try:
        s.start()
        boot = s.serial.read_until(b"ferrum:/# ", 180)
        transcript.append(boot)
        if b"FerrumOS" not in boot:
            fail("vga: kernel did not boot")
        if b"display: linear framebuffer" not in boot:
            fail("vga: boot log does not report a linear framebuffer")
        if b"console: text on virtio-gpu scanout" in boot:
            fail("vga: console adopted the DRM text surface with a VBE framebuffer")
        if b"virtio-gpu" in boot:
            fail("vga: virtio-gpu present without the device")
        # The firmware VBE console keeps drawing text through the linear
        # framebuffer.  The mode is whatever stage2 picked (1024x768 first,
        # then 1280x800, then 800x600), so read it from the screendump.
        d.sleep(0.3)
        sw, sh, px = shot(s, "console-vbe")
        if sw < 640 or sh < 400:
            fail(f"vga: screendump {sw}x{sh} is too small for a VBE mode")
        if inked_cells(px, sw, sh, (0x10, 0x10, 0x14), y0=0, y1=400) < 300:
            fail("vga: no text glyphs on the VBE framebuffer")
        if find_text(px, sw, sh, "FerrumOS", (0x10, 0x10, 0x14)) is None:
            fail("vga: boot banner glyphs are not on the VBE framebuffer")
        print(f"  PASS -vga std keeps the {sw}x{sh} firmware framebuffer console")
    finally:
        s.stop()


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--keep", action="store_true")
    args = ap.parse_args()

    if not os.path.exists(os.path.join(BUILD, "ferrum-bios.img")):
        print("missing build/ferrum-bios.img; run make", file=sys.stderr)
        return 2
    work = tempfile.mkdtemp(prefix="ferrum-console-drm-")
    transcript: list[bytes] = []
    failures: list[str] = []
    try:
        disk = d.make_disk(work)
        try:
            run_virtio(disk, transcript, args.keep)
        except Exception as exc:
            failures.append(f"virtio: {exc}")
        try:
            run_vga(disk, transcript, args.keep)
        except Exception as exc:
            failures.append(f"vga: {exc}")
    finally:
        shutil.rmtree(work, ignore_errors=True)
        try:
            with open(os.path.join(BUILD, "console-drm-test.log"), "wb") as f:
                for part in transcript:
                    f.write(part)
        except OSError:
            pass
    if failures:
        for f in failures:
            print(f"  FAIL {f}")
        print("CONSOLE-DRM: FAIL")
        return 1
    print("CONSOLE-DRM: PASS")
    return 0


if __name__ == "__main__":
    sys.exit(main())
