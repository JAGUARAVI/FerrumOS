#!/usr/bin/env python3
"""Shared helpers for the Blitz headless HTML/CSS prototype tests.

No third-party Python packages are required: the PPM reader, pixel checks and
PNG writer are implemented here with the standard library only.
"""
from __future__ import annotations

import binascii
import os
import shutil
import struct
import subprocess
import zlib

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
BUILD = os.path.join(ROOT, "build")
BLITZ_DIR = os.path.join(ROOT, "third_party", "blitz")
PROTO_DIR = os.path.join(BLITZ_DIR, "proto")
FIXTURE = os.path.join(ROOT, "tests", "blitz", "fixture.html")

# Solid fixture colours (see tests/blitz/fixture.html).
BANNER = (22, 82, 160)
CARD_BORDER = (200, 40, 40)
CARD_FILL = (255, 235, 180)
FOOTER = (40, 160, 60)
BACKGROUND = (244, 241, 232)


def cargo_env() -> dict[str, str]:
    env = dict(os.environ)
    env["PATH"] = os.path.expanduser("~/.cargo/bin") + ":" + env.get("PATH", "")
    target = (
        os.environ.get("BLITZ_TARGET_DIR")
        or os.environ.get("CARGO_TARGET_DIR")
        or os.path.join(BUILD, "blitz-target")
    )
    env["CARGO_TARGET_DIR"] = target
    return env


def fetch_blitz() -> str:
    """Clone/check out the pinned Blitz tree. Returns its directory."""
    script = os.path.join(BLITZ_DIR, "fetch.sh")
    subprocess.run([script], check=True)
    return os.path.join(BUILD, "blitz-upstream")


def build_proto() -> tuple[str, str, str]:
    """Build the host binary and the Linux-ABI shared object.

    Returns (target_dir, host_binary, shared_object).
    """
    fetch_blitz()
    env = cargo_env()
    subprocess.run(
        [
            "cargo",
            "build",
            "--release",
            "--locked",
            "--manifest-path",
            os.path.join(PROTO_DIR, "Cargo.toml"),
        ],
        cwd=ROOT,
        env=env,
        check=True,
    )
    target = env["CARGO_TARGET_DIR"]
    host = os.path.join(target, "release", "blitz-ferrum")
    so = os.path.join(target, "release", "libblitz_ferrum.so")
    for path in (host, so):
        if not os.path.exists(path):
            raise RuntimeError(f"cargo did not produce {path}")
    return target, host, so


def read_ppm(path: str) -> tuple[int, int, bytes]:
    data = open(path, "rb").read()
    if not data.startswith(b"P6"):
        raise ValueError(f"{path}: not a binary P6 PPM")
    pos = 2
    values = []
    while len(values) < 3:
        while pos < len(data) and data[pos] in b" \t\r\n":
            pos += 1
        if pos < len(data) and data[pos:pos + 1] == b"#":
            pos = data.index(b"\n", pos) + 1
            continue
        start = pos
        while pos < len(data) and data[pos] not in b" \t\r\n":
            pos += 1
        values.append(int(data[start:pos]))
    pos += 1  # single whitespace byte after maxval
    width, height, maxval = values
    if maxval != 255:
        raise ValueError(f"{path}: maxval {maxval} != 255")
    expected = width * height * 3
    pixels = data[pos:]
    if len(pixels) != expected:
        raise ValueError(f"{path}: {len(pixels)} pixel bytes, expected {expected}")
    return width, height, pixels


def pixel(width: int, pixels: bytes, x: int, y: int) -> tuple[int, int, int]:
    i = (y * width + x) * 3
    return pixels[i], pixels[i + 1], pixels[i + 2]


def count_color(width: int, height: int, pixels: bytes, color: tuple[int, int, int]) -> int:
    return sum(
        1
        for i in range(0, width * height * 3, 3)
        if (pixels[i], pixels[i + 1], pixels[i + 2]) == color
    )


def write_png(path: str, width: int, height: int, pixels: bytes) -> None:
    """Write RGB8 pixels as a PNG (one filter-0 row per scanline)."""
    raw = bytearray()
    stride = width * 3
    for y in range(height):
        raw.append(0)
        raw.extend(pixels[y * stride:(y + 1) * stride])

    def chunk(tag: bytes, payload: bytes) -> bytes:
        return (
            struct.pack(">I", len(payload))
            + tag
            + payload
            + struct.pack(">I", binascii.crc32(tag + payload) & 0xFFFFFFFF)
        )

    png = b"\x89PNG\r\n\x1a\n"
    png += chunk(b"IHDR", struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0))
    png += chunk(b"IDAT", zlib.compress(bytes(raw), 9))
    png += chunk(b"IEND", b"")
    with open(path, "wb") as f:
        f.write(png)


def check_fixture(ppm_path: str, label: str) -> list[str]:
    """Check the fixture's layout/paint in a rendered PPM.

    Returns a list of human-readable failures (empty means pass) and prints the
    measured evidence.  Checks are deliberately about solid regions and text
    ink, not exact antialiased glyph pixels.
    """
    failures: list[str] = []
    width, height, pixels = read_ppm(ppm_path)
    print(f"  {label}: {width}x{height}, {len(pixels)} RGB bytes, ppm={ppm_path}")
    if (width, height) != (640, 480):
        failures.append(f"{label}: expected 640x480, got {width}x{height}")
        return failures

    samples = {
        "banner": (320, 48, BANNER),
        "card border": (18, 150, CARD_BORDER),
        "card fill": (100, 150, CARD_FILL),
        "footer": (200, 320, FOOTER),
        "background": (620, 470, BACKGROUND),
    }
    for name, (x, y, want) in samples.items():
        got = pixel(width, pixels, x, y)
        print(f"    pixel {name:12s} ({x:3d},{y:3d}) = {got}")
        if got != want:
            failures.append(f"{label}: {name} at ({x},{y}) = {got}, want {want}")

    minimums = {
        "banner": (BANNER, 50_000),
        "card border": (CARD_BORDER, 5_000),
        "card fill": (CARD_FILL, 70_000),
        "footer": (FOOTER, 15_000),
        "background": (BACKGROUND, 140_000),
    }
    for name, (color, minimum) in minimums.items():
        count = count_color(width, height, pixels, color)
        print(f"    count {name:12s} {color} = {count} (>= {minimum})")
        if count < minimum:
            failures.append(f"{label}: {name} count {count} < {minimum}")

    # White glyph pixels inside the blue banner prove Parley/skrifa actually
    # shaped and rasterised text rather than painting empty boxes.
    ink = 0
    for y in range(0, 96):
        for x in range(width):
            r, g, b = pixel(width, pixels, x, y)
            if r > 200 and g > 200 and b > 200:
                ink += 1
    print(f"    banner white text pixels = {ink} (>= 500)")
    if ink < 500:
        failures.append(f"{label}: banner text ink {ink} < 500 (font not rasterised)")

    return failures
