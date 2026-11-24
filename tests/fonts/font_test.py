#!/usr/bin/env python3
"""Host-side font-stack gate.

Checks the shipped font collection, license notices, the generated console
table and the fontconfig generic-family aliases.  No QEMU or guest is needed.
"""

from __future__ import annotations

import os
import shutil
import subprocess
import sys
import tempfile

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
FONTS = os.path.join(ROOT, "system", "fonts")
LICENSES = os.path.join(FONTS, "licenses")
FONT_RS = os.path.join(ROOT, "kernel", "src", "font.rs")
FONTS_CONF = os.path.join(FONTS, "fonts.conf")
LICENSE = os.path.join(ROOT, "LICENSE")


def run(cmd, **kw):
    return subprocess.run(cmd, capture_output=True, text=True, **kw)


def fail(msg: str) -> None:
    print(f"FAIL: {msg}", file=sys.stderr)
    raise SystemExit(1)


def ok(msg: str) -> None:
    print(f"PASS {msg}")


def main() -> int:
    if not shutil.which("fc-scan") or not shutil.which("fc-match"):
        fail("fontconfig host tools (fc-scan/fc-match) are required")

    tracked = run(["git", "-C", ROOT, "ls-files", "-s"])
    if tracked.returncode != 0:
        fail("git ls-files failed; cannot audit tracked symlinks")
    for line in tracked.stdout.splitlines():
        meta, _, path = line.partition("\t")
        if not meta.startswith("120000 ") or not path:
            continue
        target = os.readlink(os.path.join(ROOT, path))
        if target.startswith("/"):
            fail(f"absolute tracked symlink {path} -> {target}")
    ok("no absolute tracked symlinks")

    sys.path.insert(0, os.path.join(ROOT, "tools"))
    import font2rs

    if not font2rs.DEFAULT_FONT_CANDIDATES:
        fail("font2rs has no default console font")
    if not font2rs.DEFAULT_FONT_CANDIDATES[0].endswith("spleen-8x16-ibm-437.bdf"):
        fail("font2rs default is not the vendored Spleen 8x16 BDF")
    if any("default8x16" in p or "terminus" in p.lower()
           for p in font2rs.DEFAULT_FONT_CANDIDATES):
        fail("font2rs still falls back to the old GPL/ambiguous console font")
    ok("font2rs defaults only to the vendored BSD Spleen face")

    generated = run([sys.executable, os.path.join(ROOT, "tools", "font2rs.py"),
                     "--check"])
    if generated.returncode != 0:
        fail(f"kernel/src/font.rs is stale:\n{generated.stderr}")
    ok("kernel/src/font.rs matches the vendored Spleen BDF")

    with open(FONT_RS, encoding="utf-8") as fh:
        font_rs = fh.read()
    if "spleen-8x16-ibm-437.bdf" not in font_rs:
        fail("kernel/src/font.rs is not generated from Spleen 8x16")
    if "BSD-2-Clause" not in font_rs:
        fail("kernel/src/font.rs lacks the Spleen BSD-2-Clause notice")
    if "GPL-2.0" in font_rs:
        fail("kernel/src/font.rs still carries a GPL font notice")
    if "pub const FONT_WIDTH: usize = 8;" not in font_rs:
        fail("kernel font width is not 8")
    if "pub const FONT_HEIGHT: usize = 16;" not in font_rs:
        fail("kernel font height is not 16")
    if font_rs.count("\n    [0x") != 256:
        fail("kernel font table does not contain 256 glyphs")
    ok("console table is 256 Spleen 8x16 CP437 glyphs under BSD-2-Clause")

    with open(LICENSE, encoding="utf-8") as fh:
        license_text = fh.read()
    if "Spleen" not in license_text or "BSD-2-Clause" not in license_text:
        fail("root LICENSE lacks the Spleen BSD-2-Clause notice")
    if "Console font data — GPL-2.0-or-later" in license_text:
        fail("root LICENSE still contains the old GPL console-font restriction")
    ok("root LICENSE records the permissive font terms")

    required_licenses = {
        "Spleen-LICENSE.txt", "DejaVu-LICENSE.txt",
        "Noto-LICENSE.txt", "Droid-LICENSE.txt",
    }
    actual_licenses = set(os.listdir(LICENSES)) if os.path.isdir(LICENSES) else set()
    missing = required_licenses - actual_licenses
    if missing:
        fail(f"missing font license files: {sorted(missing)}")
    for name in required_licenses:
        if os.path.getsize(os.path.join(LICENSES, name)) < 64:
            fail(f"font license {name} is empty or truncated")
    ok("font license files are present and complete")

    ttfs = sorted(
        os.path.join(FONTS, name) for name in os.listdir(FONTS)
        if name.lower().endswith((".ttf", ".otf")))
    if len(ttfs) < 8:
        fail(f"expected at least 8 scalable faces, found {len(ttfs)}")
    families = set()
    for path in ttfs:
        r = run(["fc-scan", "--format", "%{family}\\n", path])
        if r.returncode != 0:
            fail(f"fc-scan failed for {path}: {r.stderr}")
        for line in r.stdout.splitlines():
            for family in line.split(","):
                family = family.strip()
                if family:
                    families.add(family)
    expected = {
        "DejaVu Sans", "DejaVu Serif", "DejaVu Sans Mono",
        "Noto Sans Mono", "Noto Mono", "Droid Sans Fallback",
    }
    missing = expected - families
    if missing:
        fail(f"missing expected font families: {sorted(missing)}")
    ok(f"fc-scan sees {len(families)} families across {len(ttfs)} faces")

    if not os.path.isfile(FONTS_CONF):
        fail("system/fonts/fonts.conf is missing")
    with open(FONTS_CONF, encoding="utf-8") as fh:
        conf = fh.read()
    for needle in ("sans-serif", "serif", "monospace", "system-ui",
                   "DejaVu Sans", "DejaVu Serif", "DejaVu Sans Mono"):
        if needle not in conf:
            fail(f"fonts.conf lacks {needle!r}")
    ok("fontconfig aliases cover sans-serif/system-ui/serif/monospace")

    # fontconfig needs host-real paths; the shipped config names guest paths.
    with tempfile.TemporaryDirectory(prefix="ferrum-fonts-") as tmp:
        host_conf = os.path.join(tmp, "fonts.conf")
        with open(host_conf, "w", encoding="utf-8") as fh:
            fh.write('<?xml version="1.0"?>\n'
                     '<!DOCTYPE fontconfig SYSTEM "fonts.dtd">\n'
                     '<fontconfig>\n'
                     f'  <dir>{FONTS}</dir>\n'
                     f'  <cachedir>{tmp}/cache</cachedir>\n'
                     '  <alias><family>sans-serif</family><prefer><family>DejaVu Sans</family></prefer></alias>\n'
                     '  <alias><family>serif</family><prefer><family>DejaVu Serif</family></prefer></alias>\n'
                     '  <alias><family>monospace</family><prefer><family>DejaVu Sans Mono</family></prefer></alias>\n'
                     '</fontconfig>\n')
        env = dict(os.environ)
        env["FONTCONFIG_FILE"] = host_conf
        for generic, want in (("sans-serif", "DejaVu Sans"),
                              ("serif", "DejaVu Serif"),
                              ("monospace", "DejaVu Sans Mono")):
            r = run(["fc-match", "-f", "%{family}\\n", generic], env=env)
            if r.returncode != 0 or not r.stdout.strip():
                fail(f"fc-match {generic} failed: {r.stderr}")
            got = r.stdout.split(",")[0].strip()
            if got != want:
                fail(f"fc-match {generic} -> {got!r}, expected {want!r}")
            ok(f"fc-match {generic} -> {got}")

    print("FONTS-OK")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
