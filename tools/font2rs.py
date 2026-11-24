#!/usr/bin/env python3
"""Generate kernel/src/font.rs from a console PSF or BDF font.

FerrumOS renders its console with a fixed 8x16 bitmap font.  This tool reads a
PSF1/PSF2 console font (optionally gzip-compressed) or a BDF bitmap font and
emits a self-contained Rust source file::

    pub const FONT_WIDTH: usize = 8;
    pub const FONT_HEIGHT: usize = 16;
    pub static FONT: [[u8; 16]; 256] = [ ... ];

Glyph bit layout is standard PSF: bit 7 is the leftmost pixel, i.e. row byte
0x80 lights the first column.  For BDF, the font bounding box and each glyph's
BBX are mapped into the 8x16 cell, and ENCODING values select the 256 CP437
slots.  PSF unicode tables are ignored; only the raw glyph order is used.
Indices beyond the font's glyph count are filled with zero rows so the array
is always exactly 256 entries.

Usage:
    tools/font2rs.py                     # regenerate kernel/src/font.rs
    tools/font2rs.py --check             # verify kernel/src/font.rs is current
    tools/font2rs.py --font PATH         # use a specific PSF/PSF.GZ/BDF font
    tools/font2rs.py --preview out.ppm   # render a sanity-check preview

The output is deterministic: the same font always produces byte-identical
source, and the header names only the font's base name plus a license note
(never a timestamp, host name or absolute path).
"""

from __future__ import annotations

import argparse
import gzip
import os
import struct
import sys

PSF1_MAGIC = b"\x36\x04"
PSF2_MAGIC = b"\x72\xb5\x4a\x86"
BDF_MAGIC = b"STARTFONT "

REPO_ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
DEFAULT_OUT = os.path.join(REPO_ROOT, "kernel", "src", "font.rs")

GLYPH_COUNT = 256
FONT_HEIGHT = 16
FONT_WIDTH = 8

# License notes for fonts that are commonly installed with kbd/terminus-font.
# The note is informational only; `--license` overrides it and unknown fonts
# get an explicit "verify" marker rather than a guessed license.
_LICENSE_NOTES = {
    "spleen-8x16-ibm-437.bdf": "Spleen 8x16 IBM CP437 (C) 2018-2026 Frederic Cambus, BSD-2-Clause",
    "spleen-12x24-ibm-437.bdf": "Spleen 12x24 IBM CP437 (C) 2018-2026 Frederic Cambus, BSD-2-Clause",
    "spleen-16x32-ibm-437.bdf": "Spleen 16x32 IBM CP437 (C) 2018-2026 Frederic Cambus, BSD-2-Clause",
    "spleen-32x64-ibm-437.bdf": "Spleen 32x64 IBM CP437 (C) 2018-2026 Frederic Cambus, BSD-2-Clause",
    "default8x16.psfu": "kbd default 8x16 VGA console font, GPL-2.0-or-later",
    "default8x16.psf": "kbd default 8x16 VGA console font, GPL-2.0-or-later",
    "default8x16": "kbd default 8x16 VGA console font, GPL-2.0-or-later",
    "lat2-terminus16.psfu": "Terminus Font 4.20 (C) 2006 Dimitar Toshkov Zhekov, GPL-2.0-or-later",
    "lat2-terminus16.psf": "Terminus Font 4.20 (C) 2006 Dimitar Toshkov Zhekov, GPL-2.0-or-later",
    "lat2-terminus16": "Terminus Font 4.20 (C) 2006 Dimitar Toshkov Zhekov, GPL-2.0-or-later",
    "ter-v16n.psf": "Terminus Font 4.20 (C) 2006 Dimitar Toshkov Zhekov, GPL-2.0-or-later",
}

DEFAULT_FONT_CANDIDATES = (
    os.path.join(REPO_ROOT, "system", "fonts", "spleen-8x16-ibm-437.bdf"),
    "/usr/share/kbd/consolefonts/spleen-8x16-ibm-437.bdf",
    "/usr/share/kbd/consolefonts/spleen-8x16.psfu.gz",
    "/usr/share/kbd/consolefonts/spleen-8x16.psf.gz",
    "/usr/share/kbd/consolefonts/default8x16.psfu.gz",
    "/usr/share/kbd/consolefonts/default8x16.psf.gz",
    "/usr/share/kbd/consolefonts/default8x16.psfu",
    "/usr/share/kbd/consolefonts/default8x16.psf",
    "/usr/share/kbd/consolefonts/Lat2-Terminus16.psfu.gz",
    "/usr/share/kbd/consolefonts/Lat2-Terminus16.psf.gz",
    "/usr/share/kbd/consolefonts/Lat2-Terminus16.psf",
)


class FontError(Exception):
    """Raised for unreadable, unsupported or malformed font files."""


def read_font_bytes(path: str) -> bytes:
    """Read a font file, transparently decompressing gzip data."""
    try:
        with open(path, "rb") as fh:
            data = fh.read()
    except OSError as exc:
        raise FontError(f"cannot read font {path!r}: {exc}") from exc
    if data[:2] == b"\x1f\x8b":
        try:
            data = gzip.decompress(data)
        except OSError as exc:
            raise FontError(f"cannot decompress font {path!r}: {exc}") from exc
    return data


def parse_psf(data: bytes, path: str) -> tuple[list[bytes], str]:
    """Parse PSF1/PSF2 bytes.

    Returns (glyphs, format_name) where each glyph is exactly 16 row bytes.
    """
    if len(data) < 4:
        raise FontError(f"{path}: file too short to be a PSF font")

    if data[:2] == PSF1_MAGIC:
        return _parse_psf1(data, path)

    if data[:4] == PSF2_MAGIC:
        return _parse_psf2(data, path)

    if data[:len(BDF_MAGIC)] == BDF_MAGIC:
        return _parse_bdf(data, path)

    raise FontError(
        f"{path}: not a PSF1/PSF2/BDF font (magic {data[:4].hex()}); "
        "expected 3604 (PSF1), 72b54a86 (PSF2) or STARTFONT (BDF)"
    )


def _parse_psf1(data: bytes, path: str) -> tuple[list[bytes], str]:
    if len(data) < 4:
        raise FontError(f"{path}: truncated PSF1 header")
    mode = data[2]
    charsize = data[3]
    count = 512 if (mode & 0x01) else 256
    header = 4
    expected = header + count * charsize
    if len(data) < expected:
        raise FontError(
            f"{path}: truncated PSF1 glyph data "
            f"(need {expected} bytes, have {len(data)})"
        )
    if charsize != FONT_HEIGHT:
        raise FontError(
            f"{path}: PSF1 charsize {charsize} unsupported; "
            f"need {FONT_HEIGHT} rows"
        )
    # PSF1 is always 8 pixels wide (one byte per row).  A unicode table, if
    # present (mode bit 1), follows the glyph data and is ignored.
    glyphs = []
    for idx in range(count):
        start = header + idx * charsize
        glyphs.append(bytes(data[start:start + charsize]))
    return glyphs, "PSF1"


def _parse_psf2(data: bytes, path: str) -> tuple[list[bytes], str]:
    if len(data) < 32:
        raise FontError(f"{path}: truncated PSF2 header")
    (version, header_size, flags, length,
     charsize, height, width) = struct.unpack_from("<7I", data, 4)

    if version != 0:
        raise FontError(f"{path}: unsupported PSF2 version {version}")
    if header_size < 32 or header_size > len(data):
        raise FontError(f"{path}: invalid PSF2 header size {header_size}")
    if width != FONT_WIDTH or height != FONT_HEIGHT:
        raise FontError(
            f"{path}: font is {width}x{height}, FerrumOS requires "
            f"{FONT_WIDTH}x{FONT_HEIGHT}"
        )
    if length == 0:
        raise FontError(f"{path}: PSF2 font contains no glyphs")
    if charsize < height:
        raise FontError(
            f"{path}: PSF2 charsize {charsize} smaller than height {height}"
        )
    # 8 pixels wide consumes exactly one byte per row.
    if charsize != height:
        raise FontError(
            f"{path}: PSF2 charsize {charsize} != height {height}; "
            "only 1 byte/row (8-pixel-wide) fonts are supported"
        )
    glyph_bytes = length * charsize
    if header_size + glyph_bytes > len(data):
        raise FontError(
            f"{path}: truncated PSF2 glyph data "
            f"(need {header_size + glyph_bytes} bytes, have {len(data)})"
        )
    # flags bit 0 marks a unicode table after the glyph data; it is ignored.
    glyphs = []
    for idx in range(length):
        start = header_size + idx * charsize
        glyphs.append(bytes(data[start:start + charsize]))
    return glyphs, "PSF2"


def _parse_bdf(data: bytes, path: str) -> tuple[list[bytes], str]:
    """Parse a BDF font and map its glyphs into CP437 8x16 cells."""
    try:
        text = data.decode("ascii")
    except UnicodeDecodeError as exc:
        raise FontError(f"{path}: BDF is not ASCII: {exc}") from exc
    lines = text.splitlines()
    font_w = font_h = None
    font_yoff = 0
    glyphs: list[bytearray | None] = [None] * GLYPH_COUNT
    seen = 0
    i = 0
    while i < len(lines):
        line = lines[i].strip()
        if line.startswith("FONTBOUNDINGBOX "):
            parts = line.split()
            if len(parts) >= 5:
                font_w, font_h, _font_xoff, font_yoff = (
                    int(parts[1]), int(parts[2]), int(parts[3]), int(parts[4]))
        elif line.startswith("STARTCHAR"):
            encoding = None
            bbx = None
            bitmap: list[str] = []
            i += 1
            while i < len(lines):
                item = lines[i].strip()
                if item.startswith("ENCODING "):
                    encoding = int(item.split()[1])
                elif item.startswith("BBX "):
                    parts = item.split()
                    if len(parts) >= 5:
                        bbx = tuple(int(x) for x in parts[1:5])
                elif item == "BITMAP":
                    i += 1
                    while i < len(lines) and lines[i].strip() != "ENDCHAR":
                        if lines[i].strip():
                            bitmap.append(lines[i].strip())
                        i += 1
                    break
                elif item == "ENDCHAR":
                    break
                i += 1
            if (encoding is None or bbx is None
                    or encoding < 0 or encoding >= GLYPH_COUNT):
                i += 1
                continue
            gw, gh, bx, by = bbx
            if gw <= 0 or gh <= 0 or gw > 8:
                i += 1
                continue
            cell = bytearray(FONT_HEIGHT)
            # BDF's y axis points up.  Align the glyph's top edge with the
            # font cell's top edge; this keeps ascenders, descenders and
            # box-drawing glyphs on the same baseline as the old PSF face.
            font_top = (font_yoff + font_h) if font_h is not None else FONT_HEIGHT
            row0 = font_top - (by + gh)
            for ry, hexrow in enumerate(bitmap[:gh]):
                try:
                    raw = bytes.fromhex(hexrow)
                except ValueError:
                    continue
                for gx in range(gw):
                    byte = gx // 8
                    bit = 7 - (gx % 8)
                    if byte >= len(raw) or not (raw[byte] & (1 << bit)):
                        continue
                    dx = bx + gx
                    dy = row0 + ry
                    if 0 <= dx < FONT_WIDTH and 0 <= dy < FONT_HEIGHT:
                        cell[dy] |= 0x80 >> dx
            glyphs[encoding] = cell
            seen += 1
        i += 1

    if font_w != FONT_WIDTH or font_h != FONT_HEIGHT:
        raise FontError(
            f"{path}: font bounding box is {font_w}x{font_h}, FerrumOS "
            f"requires {FONT_WIDTH}x{FONT_HEIGHT}")
    if seen == 0:
        raise FontError(f"{path}: BDF contains no encodable glyphs")
    return [bytes(g if g is not None else bytes(FONT_HEIGHT))
            for g in glyphs], "BDF"


def normalize_glyphs(glyphs: list[bytes], path: str) -> list[bytes]:
    """Trim/extend to exactly 256 glyphs of 16 row bytes each."""
    if not glyphs:
        raise FontError(f"{path}: font has no glyph data")
    out = []
    for idx in range(GLYPH_COUNT):
        if idx < len(glyphs):
            row = glyphs[idx]
            if len(row) != FONT_HEIGHT:
                raise FontError(
                    f"{path}: glyph {idx} has {len(row)} rows, "
                    f"expected {FONT_HEIGHT}"
                )
            out.append(row)
        else:
            out.append(bytes(FONT_HEIGHT))
    return out


def font_basename(path: str) -> str:
    base = os.path.basename(path)
    if base.endswith(".gz"):
        base = base[:-3]
    return base


def license_note(path: str, override: str | None) -> str:
    if override:
        return override
    base = font_basename(path)
    note = _LICENSE_NOTES.get(base) or _LICENSE_NOTES.get(base.lower())
    if note:
        return note
    return "license unknown; verify font distribution terms before shipping"


def rust_string(text: str) -> str:
    """Keep generated source ASCII-only and comment-safe."""
    clean = text.replace("*/", "* /")
    clean = "".join(ch if 0x20 <= ord(ch) < 0x7F else "?" for ch in clean)
    return clean.replace("\n", " ").replace("\r", " ")


def char_label(code: int) -> str:
    if 0x20 <= code <= 0x7E:
        ch = chr(code)
        if ch == "\\":
            ch = "\\\\"
        return f"  // 0x{code:02X} {ch!r}"
    if code == 0x7F:
        return "  // 0x7F DEL"
    return f"  // 0x{code:02X}"


def generate(font_path: str, license_override: str | None = None) -> str:
    data = read_font_bytes(font_path)
    glyphs, psf_format = parse_psf(data, font_path)
    glyphs = normalize_glyphs(glyphs, font_path)

    name = font_basename(font_path)
    note = rust_string(license_note(font_path, license_override))

    lines = []
    lines.append(
        f"// generated by tools/font2rs.py from {rust_string(name)} ({note})"
    )
    lines.append("")
    lines.append(f"pub const FONT_WIDTH: usize = {FONT_WIDTH};")
    lines.append(f"pub const FONT_HEIGHT: usize = {FONT_HEIGHT};")
    lines.append("")
    lines.append(
        f"pub static FONT: [[u8; {FONT_HEIGHT}]; {GLYPH_COUNT}] = ["
    )
    for idx, glyph in enumerate(glyphs):
        hexed = ", ".join(f"0x{b:02x}" for b in glyph)
        lines.append(f"    [{hexed}],{char_label(idx)}")
    lines.append("];")
    lines.append("")
    return "\n".join(lines)


# ---------------------------------------------------------------- preview --


def _ppm_header(width: int, height: int) -> bytes:
    return b"P6\n# FerrumOS font preview\n# rendered by tools/font2rs.py\n%d %d\n255\n" % (
        width, height,
    )


def render_preview(glyphs: list[bytes], out_path: str,
                   text: str = "FerrumOS 0123 abcXYZ",
                   scale: int = 2) -> dict:
    """Render `text` with the parsed glyphs into a binary PPM (P6)."""
    cell_w = FONT_WIDTH * scale
    cell_h = FONT_HEIGHT * scale
    margin = 8
    width = len(text) * cell_w + 2 * margin
    height = cell_h + 2 * margin

    bg = (16, 18, 24)
    fg = (235, 238, 242)
    pixels = bytearray()
    rows = []
    # Precompute scaled scanlines for each text row to keep it simple.
    for row in range(height):
        line = bytearray()
        for col in range(width):
            line += bytes(bg)
        rows.append(line)

    for ci, ch in enumerate(text):
        code = ord(ch)
        if not 0x20 <= code <= 0x7E:
            code = 0x3F  # '?'
        glyph = glyphs[code]
        x0 = margin + ci * cell_w
        y0 = margin
        for gy in range(FONT_HEIGHT):
            bits = glyph[gy]
            for gx in range(FONT_WIDTH):
                if bits & (0x80 >> gx):
                    for sy in range(scale):
                        y = y0 + gy * scale + sy
                        if y >= height:
                            continue
                        # x0/gx*scale are pixel columns in this row; rows[y]
                        # holds width*3 bytes.
                        base = (x0 + gx * scale) * 3
                        for sx in range(scale):
                            p = base + sx * 3
                            rows[y][p:p + 3] = bytes(fg)

    for line in rows:
        pixels += line

    with open(out_path, "wb") as fh:
        fh.write(_ppm_header(width, height))
        fh.write(pixels)

    return {
        "path": out_path,
        "width": width,
        "height": height,
        "bytes": len(pixels) + len(_ppm_header(width, height)),
        "text": text,
        "scale": scale,
    }


def check_ppm(path: str) -> dict:
    """Validate a binary PPM file; returns dimensions and pixel statistics."""
    with open(path, "rb") as fh:
        data = fh.read()
    if not data.startswith(b"P6"):
        raise FontError(f"{path}: not a P6 PPM")
    # Tokenize the header, skipping whitespace and '#' comments.
    pos = 2
    fields = []
    n = len(data)
    while len(fields) < 3:
        while pos < n and data[pos] in b" \t\r\n":
            pos += 1
        if pos < n and data[pos:pos + 1] == b"#":
            while pos < n and data[pos:pos + 1] not in b"\r\n":
                pos += 1
            continue
        start = pos
        while pos < n and data[pos] not in b" \t\r\n":
            pos += 1
        if start == pos:
            raise FontError(f"{path}: truncated PPM header")
        fields.append(int(data[start:pos]))
    pos += 1  # single whitespace separates header from raster
    width, height, maxval = fields
    if maxval != 255:
        raise FontError(f"{path}: unsupported maxval {maxval}")
    if width <= 0 or height <= 0:
        raise FontError(f"{path}: bad dimensions {width}x{height}")
    expected = width * height * 3
    payload = data[pos:]
    if len(payload) != expected:
        raise FontError(
            f"{path}: raster is {len(payload)} bytes, expected {expected}"
        )
    # Non-uniformity: at least two distinct RGB triplets and not all black.
    unique = set()
    black = True
    for i in range(0, expected, 3):
        px = payload[i:i + 3]
        if px != b"\x00\x00\x00":
            black = False
        unique.add(px)
        if len(unique) > 2:
            break
    if black:
        raise FontError(f"{path}: image is entirely black")
    if len(unique) < 2:
        raise FontError(f"{path}: image has no pixel variation")
    return {
        "path": path,
        "width": width,
        "height": height,
        "bytes": len(data),
        "unique_colors": len(unique),
        "all_black": black,
    }


def find_default_font() -> str:
    for candidate in DEFAULT_FONT_CANDIDATES:
        if os.path.exists(candidate):
            return candidate
    raise FontError(
        "no default 8x16 console font found; searched:\n  "
        + "\n  ".join(DEFAULT_FONT_CANDIDATES)
        + "\ninstall the 'kbd' package or pass --font PATH"
    )


def cmd_check(font_path: str, out_path: str, license_override: str | None) -> int:
    expected = generate(font_path, license_override)
    try:
        with open(out_path, "r", encoding="utf-8") as fh:
            actual = fh.read()
    except OSError as exc:
        print(f"font.rs missing or unreadable: {exc}", file=sys.stderr)
        return 1

    if actual == expected:
        print(f"font.rs is up to date ({os.path.relpath(out_path, REPO_ROOT)})")
        return 0

    exp_lines = expected.splitlines()
    act_lines = actual.splitlines()
    print(
        f"font.rs is STALE: {len(act_lines)} lines on disk, "
        f"{len(exp_lines)} expected",
        file=sys.stderr,
    )
    shown = 0
    for i in range(max(len(exp_lines), len(act_lines))):
        a = act_lines[i] if i < len(act_lines) else "<missing>"
        e = exp_lines[i] if i < len(exp_lines) else "<missing>"
        if a != e:
            print(f"  line {i + 1}:\n    disk: {a[:160]}\n    want: {e[:160]}",
                  file=sys.stderr)
            shown += 1
            if shown >= 10:
                print("  ... (more differences suppressed)", file=sys.stderr)
                break
    print("run: python3 tools/font2rs.py", file=sys.stderr)
    return 1


def build_parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(
        description="Generate kernel/src/font.rs from a PSF/BDF console font.",
        formatter_class=argparse.RawDescriptionHelpFormatter,
        epilog=__doc__.split("Usage:", 1)[1] if "Usage:" in __doc__ else None,
    )
    p.add_argument("--font", metavar="PATH",
                   help="PSF1/PSF2/BDF font file (PSF may be gzip-compressed)")
    p.add_argument("--out", metavar="PATH", default=DEFAULT_OUT,
                   help="output Rust file (default: kernel/src/font.rs)")
    p.add_argument("--license", metavar="TEXT",
                   help="override the license note in the header comment")
    p.add_argument("--check", action="store_true",
                   help="regenerate in memory and compare with --out; exit 1 if stale")
    p.add_argument("--preview", metavar="PATH",
                   help="also render a 2x preview PPM of 'FerrumOS 0123 abcXYZ'")
    p.add_argument("--preview-text", metavar="TEXT",
                   default="FerrumOS 0123 abcXYZ",
                   help="text to render with --preview")
    return p


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    font_path = args.font or find_default_font()

    try:
        if args.check:
            return cmd_check(font_path, args.out, args.license)

        source = generate(font_path, args.license)
        os.makedirs(os.path.dirname(os.path.abspath(args.out)), exist_ok=True)
        with open(args.out, "w", encoding="utf-8", newline="\n") as fh:
            fh.write(source)

        data = read_font_bytes(font_path)
        glyphs, psf_format = parse_psf(data, font_path)
        glyphs = normalize_glyphs(glyphs, font_path)
        print(
            f"wrote {os.path.relpath(args.out, REPO_ROOT)}: "
            f"{len(source)} bytes, 256 glyphs of {FONT_WIDTH}x{FONT_HEIGHT} "
            f"from {font_basename(font_path)} ({psf_format})"
        )
        print(f"license: {license_note(font_path, args.license)}")

        if args.preview:
            os.makedirs(os.path.dirname(os.path.abspath(args.preview)),
                        exist_ok=True)
            info = render_preview(glyphs, args.preview, args.preview_text)
            chk = check_ppm(args.preview)
            print(
                f"preview {os.path.relpath(info['path'], REPO_ROOT)}: "
                f"{info['width']}x{info['height']} P6, {info['bytes']} bytes, "
                f"{chk['unique_colors']}+ unique colours, "
                f"text={info['text']!r} scale={info['scale']}"
            )
        return 0
    except FontError as exc:
        print(f"font2rs: error: {exc}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main())
