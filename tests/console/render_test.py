#!/usr/bin/env python3
"""Check that console text lands on the 8x16 glyph grid after scrolling.

The kernel console used to scroll the framebuffer up by one *pixel* row and
then blank the bottom 16 rows, so every newline smeared the whole screen by
one pixel.  A text console must shift by one text row (16 pixel rows).

This test boots the BIOS image, clears the screen, prints `help` twice (about
90 lines, forcing many scrolls) and runs the fixed-output userland hello, then
captures a screenshot and decodes every 8x16 cell against the font baked into
``kernel/src/font.rs``.  Any half-scrolled glyph fails the decode, so a
regression in scrolling or glyph rendering makes the test fail.

Usage:
    python3 tests/console/render_test.py
    python3 tests/console/render_test.py --image build/ferrum-uefi.img --mode uefi
"""

from __future__ import annotations

import argparse
import os
import re
import subprocess
import sys
import tempfile
from collections import Counter

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
DEFAULT_IMAGE = os.path.join(ROOT, "build", "ferrum-bios.img")
FONT_RS = os.path.join(ROOT, "kernel", "src", "font.rs")
GLYPH_W = 8
GLYPH_H = 16
# A 1024x768 console is 128x48 cells.  Larger screens just mean more rows to
# decode; the loop below uses the actual PPM dimensions.
MAX_COLS = 512
MAX_ROWS = 256


def load_font(path: str) -> dict[int, list[int]]:
    text = open(path, "r", encoding="utf-8").read()
    entries = re.findall(r"\[([^\]]+)\]\s*,\s*//\s*0x([0-9A-Fa-f]{2})",
                         text)
    font: dict[int, list[int]] = {}
    for body, code in entries:
        values = [int(v, 16) for v in re.findall(r"0x[0-9A-Fa-f]+", body)]
        if len(values) == GLYPH_H:
            font[int(code, 16)] = values
    if len(font) != 256:
        raise SystemExit(f"error: parsed {len(font)} glyphs from {path}")
    return font


def read_ppm(path: str) -> tuple[int, int, bytes]:
    data = open(path, "rb").read()
    if data[:2] != b"P6":
        raise SystemExit(f"error: {path} is not a binary PPM")
    idx = 2
    fields = []
    while len(fields) < 3:
        while data[idx] in b" \t\r\n":
            idx += 1
        if data[idx] == ord("#"):
            while data[idx] not in b"\r\n":
                idx += 1
            continue
        start = idx
        while data[idx] not in b" \t\r\n":
            idx += 1
        fields.append(int(data[start:idx]))
    idx += 1
    width, height, maxval = fields
    if maxval != 255:
        raise SystemExit(f"error: {path} maxval={maxval}, expected 255")
    return width, height, data[idx:]


def decode(width: int, height: int, pixels: bytes, font: dict[int, list[int]]):
    cols = min(MAX_COLS, width // GLYPH_W)
    rows = min(MAX_ROWS, height // GLYPH_H)
    lines = []
    mismatches = []
    for row in range(rows):
        chars = []
        for col in range(cols):
            colors: Counter[bytes] = Counter()
            for y in range(GLYPH_H):
                off = ((row * GLYPH_H + y) * width + col * GLYPH_W) * 3
                for x in range(GLYPH_W):
                    colors[pixels[off + x * 3:off + x * 3 + 3]] += 1
            bg, _ = colors.most_common(1)[0]
            non_bg = [(c, n) for c, n in colors.most_common() if c != bg]
            if not non_bg:
                chars.append(" ")
                continue
            fg = non_bg[0][0]
            bits = []
            for y in range(GLYPH_H):
                byte = 0
                for x in range(GLYPH_W):
                    off = ((row * GLYPH_H + y) * width + col * GLYPH_W + x) * 3
                    if pixels[off:off + 3] == fg:
                        byte |= 0x80 >> x
                bits.append(byte)
            match = None
            for code, glyph in font.items():
                if glyph == bits:
                    match = code
                    break
            if match is None:
                mismatches.append((row, col, bits, bg, fg))
                chars.append("?")
            else:
                chars.append(chr(match) if 32 <= match < 127 else "?")
        lines.append("".join(chars).rstrip())
    return lines, mismatches


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--image", default=DEFAULT_IMAGE)
    ap.add_argument("--mode", choices=("bios", "uefi"), default="bios")
    ap.add_argument("--timeout", type=int, default=180)
    ap.add_argument("--log", default=os.path.join(ROOT, "build", "console-render.log"))
    ap.add_argument("--screenshot",
                    default=os.path.join(ROOT, "build", "console-render.ppm"))
    ap.add_argument("--qemu", default=os.environ.get("QEMU", "qemu-system-x86_64"))
    args = ap.parse_args()

    image = os.path.abspath(args.image)
    log = os.path.abspath(args.log)
    screenshot = os.path.abspath(args.screenshot)
    if not os.path.exists(image):
        print(f"error: image not found: {image}", file=sys.stderr)
        return 2
    os.makedirs(os.path.dirname(log), exist_ok=True)
    os.makedirs(os.path.dirname(screenshot), exist_ok=True)

    with tempfile.NamedTemporaryFile("w", suffix=".txt", delete=False) as fh:
        fh.write("clear\nhelp\nhelp\nrun /bin/hello\nsleep:2\n")
        cases = fh.name
    cmd = [
        sys.executable,
        os.path.join(ROOT, "tools", "test_qemu.py"),
        "--image", image,
        "--mode", args.mode,
        "--commands", cases,
        "--timeout", str(args.timeout),
        "--log", log,
        "--screenshot", screenshot,
        "--qemu", args.qemu,
    ]
    try:
        rc = subprocess.run(cmd, cwd=ROOT).returncode
    finally:
        try:
            os.unlink(cases)
        except OSError:
            pass
    if rc != 0:
        print(f"error: harness failed (exit {rc}); see {log}", file=sys.stderr)
        return 1

    font = load_font(FONT_RS)
    width, height, pixels = read_ppm(screenshot)
    lines, mismatches = decode(width, height, pixels, font)
    text = "\n".join(lines)

    print(f"decoded {width}x{height} console screenshot: "
          f"{sum(1 for l in lines if l)} non-empty text rows")
    for line in lines:
        if line:
            print("  |" + line)

    ok = True
    if mismatches:
        print(f"FAIL: {len(mismatches)} cells do not match an 8x16 glyph; "
              "text is not aligned to the text grid", file=sys.stderr)
        for row, col, bits, bg, fg in mismatches[:8]:
            print(f"  row {row} col {col}: bits={bits!r} bg={bg!r} fg={fg!r}",
                  file=sys.stderr)
        ok = False
    for needle in ("reboot | shutdown", "hello from userland", "ferrum:/#"):
        if needle not in text:
            print(f"FAIL: expected {needle!r} on screen", file=sys.stderr)
            ok = False

    print("console render: " + ("PASS" if ok else "FAIL"))
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
