#!/usr/bin/env python3
"""Generate the small PNG fixtures used by tests/browser/img_test.py.

Pillow is only a host-side fixture generator.  The FerrumOS PNG decoder is a
from-scratch no_std implementation; the committed PNGs are what the guest
reads.  Re-run this script when changing the images:

    python3 tests/browser/make_img_fixtures.py

Fixtures:
  quad.png    64x64 RGB, four quadrants + magenta centre (filtered RGB)
  pal.png     32x32 palette, cyan/orange halves + magenta centre
  gray.png    16x16 8-bit greyscale (colour type 0)
  alpha.png   16x16 RGBA, semi-transparent red (colour type 6, alpha blend)
  grayalpha.png 16x16 grey+alpha (colour type 4)
  filters.png 40x10 RGB using filters 0..4 explicitly
  stored.png  16x16 RGB with stored deflate blocks
  fixed.png   16x16 RGB with fixed-Huffman deflate blocks
  huge.png    4097x1 RGB (rejected: dimension cap)
  sixteen.png 8x8 16-bit greyscale (rejected: bit depth)
  bad.png     first 40 bytes of quad.png (rejected: truncated)
  notpng.txt  a short text file (rejected: signature)
"""

from __future__ import annotations

import os
import struct
import zlib

from PIL import Image

HERE = os.path.dirname(os.path.abspath(__file__))
SITE = os.path.join(HERE, "site")

RED = (255, 0, 0)
GREEN = (0, 255, 0)
BLUE = (0, 0, 255)
YELLOW = (255, 255, 0)
MAGENTA = (255, 0, 255)
CYAN = (0, 200, 255)
ORANGE = (255, 120, 0)


def quad() -> Image.Image:
    im = Image.new("RGB", (64, 64), RED)
    px = im.load()
    for y in range(64):
        for x in range(64):
            if x < 32 and y < 32:
                px[x, y] = RED
            elif x >= 32 and y < 32:
                px[x, y] = GREEN
            elif x < 32:
                px[x, y] = BLUE
            else:
                px[x, y] = YELLOW
    for y in range(24, 40):
        for x in range(24, 40):
            px[x, y] = MAGENTA
    return im


def palette() -> Image.Image:
    im = Image.new("P", (32, 32))
    pal = []
    for c in (CYAN, ORANGE, MAGENTA):
        pal.extend(c)
    pal.extend([0] * (768 - len(pal)))
    im.putpalette(pal)
    px = im.load()
    for y in range(32):
        for x in range(32):
            if 12 <= x < 20 and 12 <= y < 20:
                px[x, y] = 2
            elif x < 16:
                px[x, y] = 0
            else:
                px[x, y] = 1
    return im


def _chunk(typ: bytes, data: bytes) -> bytes:
    return (struct.pack(">I", len(data)) + typ + data
            + struct.pack(">I", zlib.crc32(typ + data) & 0xFFFFFFFF))


def _filtered_rows(rows, bpp, filters):
    out = bytearray()
    prev = bytes(len(rows[0]))
    for y, row in enumerate(rows):
        ft = filters[y % len(filters)]
        out.append(ft)
        for i, x in enumerate(row):
            a = row[i - bpp] if i >= bpp else 0
            u = prev[i]
            c = prev[i - bpp] if i >= bpp else 0
            if ft == 0:
                v = x
            elif ft == 1:
                v = x - a
            elif ft == 2:
                v = x - u
            elif ft == 3:
                v = x - (a + u) // 2
            else:
                p = a + u - c
                pa, pb, pc = abs(p - a), abs(p - u), abs(p - c)
                pr = a if pa <= pb and pa <= pc else (u if pb <= pc else c)
                v = x - pr
            out.append(v & 0xFF)
        prev = row
    return bytes(out)


def make_rgb_png(path: str, colors, width: int, height: int, filters,
                 level: int, strategy=None):
    """Write an 8-bit RGB PNG with an explicit filter per row.

    `colors` is a list of RGB triples cycled per row.  Used to prove that
    filters 0..4 and stored/fixed/dynamic deflate blocks all round-trip.
    """
    rows = [bytes(colors[y % len(colors)]) * width for y in range(height)]
    raw = _filtered_rows(rows, 3, filters)
    if strategy is None:
        comp = zlib.compress(raw, level)
    else:
        co = zlib.compressobj(level, zlib.DEFLATED, 15, 8, strategy)
        comp = co.compress(raw) + co.flush()
    ihdr = struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0)
    png = (b"\x89PNG\r\n\x1a\n" + _chunk(b"IHDR", ihdr)
           + _chunk(b"IDAT", comp) + _chunk(b"IEND", b""))
    with open(path, "wb") as f:
        f.write(png)


def main() -> None:
    os.makedirs(SITE, exist_ok=True)
    quad().save(os.path.join(SITE, "quad.png"), optimize=False)
    palette().save(os.path.join(SITE, "pal.png"), optimize=False)

    grey = Image.new("L", (16, 16), 160)
    grey.save(os.path.join(SITE, "gray.png"))

    alpha = Image.new("RGBA", (16, 16), (255, 0, 0, 128))
    alpha.save(os.path.join(SITE, "alpha.png"))

    gray_alpha = Image.new("LA", (16, 16), (128, 128))
    gray_alpha.save(os.path.join(SITE, "grayalpha.png"))

    # One row per filter (0..4), repeated twice; dynamic deflate blocks.
    make_rgb_png(os.path.join(SITE, "filters.png"),
                 [RED, GREEN, BLUE, YELLOW, MAGENTA], 40, 10,
                 [0, 1, 2, 3, 4], 9)
    # Stored and fixed-Huffman deflate blocks.
    make_rgb_png(os.path.join(SITE, "stored.png"),
                 [RED, GREEN, BLUE, YELLOW], 16, 16, [0], 0)
    make_rgb_png(os.path.join(SITE, "fixed.png"),
                 [RED, GREEN, BLUE, YELLOW], 16, 16, [1], 9,
                 zlib.Z_FIXED)

    # 4097 is one pixel past the decoder's 4096 dimension cap.
    huge = Image.new("RGB", (4097, 1), RED)
    huge.save(os.path.join(SITE, "huge.png"))

    sixteen = Image.new("I;16", (8, 8), 1000)
    sixteen.save(os.path.join(SITE, "sixteen.png"))

    data = open(os.path.join(SITE, "quad.png"), "rb").read()
    with open(os.path.join(SITE, "bad.png"), "wb") as f:
        f.write(data[:40])
    with open(os.path.join(SITE, "notpng.txt"), "wb") as f:
        f.write(b"this is not a PNG file\n")

    for name in ("quad.png", "pal.png", "gray.png", "alpha.png", "grayalpha.png",
                 "filters.png", "stored.png", "fixed.png", "huge.png",
                 "sixteen.png", "bad.png", "notpng.txt"):
        p = os.path.join(SITE, name)
        print(f"{name}: {os.path.getsize(p)} bytes")


if __name__ == "__main__":
    main()
