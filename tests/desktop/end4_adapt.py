#!/usr/bin/env python3
"""Adapt the end-4/dots-hyprland QML tree to the FerrumOS QuickShell package.

upstream: github.com/end-4/dots-hyprland, commit 21733c3c ("gentoo: update to
the latest version (#3771)"), tag/date 2026-05-11 in `sdata/dist-arch`.

Three upstream dependencies are KDE-only and are not part of a Qt 6.8 build
of QuickShell:

  * `Qt.labs.synchronizer` (a `Synchronizer` attached property from KDE's
    qtdeclarative branch; not in upstream Qt).  The 10 sites are rewritten
    as explicit two-way property syncs.
  * `org.kde.kirigami` `Icon` (KF6).  A shim module with the four properties
    end-4 actually uses (source/fallback/color/isMask) is emitted under
    `system/quickshell/qml-shims/` and packaged to `/disk/lib/qt6/qml`.
  * `org.kde.syntaxhighlighting` (KSyntaxHighlighting).  The AI-chat code
    block falls back to plain monospace text; a stub module makes the
    import resolve without pretending to highlight.

The script is idempotent: run it on a fresh checkout of the upstream dots and
it produces the tree under `system/end4/`.
"""

from __future__ import annotations

import os
import re
import shutil
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
OUT = os.path.join(ROOT, "system", "end4")

SYNC_RE = re.compile(
    r"^(?P<indent>[ \t]*)Synchronizer on (?P<prop>\w+) \{\n"
    r"(?P=indent)[ \t]*property alias (?P<alias>source|target): (?P<expr>[^\n]+)\n"
    r"(?P=indent)\}\n",
    re.MULTILINE,
)


def adapt_synchronizer(text: str, rel: str) -> tuple[str, int]:
    count = 0

    def repl(m: re.Match[str]) -> str:
        nonlocal count
        count += 1
        indent = m.group("indent")
        prop = m.group("prop")
        expr = m.group("expr").strip()
        # The alias always names the object whose property is mirrored; the
        # Synchronizer's own property lives on the object it is attached to.
        obj = expr.rsplit(".", 1)[0]
        remote = expr.rsplit(".", 1)[1]
        return (
            f"{indent}// FerrumOS: Qt.labs.synchronizer is a KDE qtdeclarative\n"
            f"{indent}// extension and is not part of upstream Qt; sync both ways.\n"
            f"{indent}{prop}: {expr}\n"
            f"{indent}on{prop[0].upper()}{prop[1:]}Changed: {expr} = {prop}\n"
            f"{indent}Connections {{\n"
            f"{indent}    target: {obj}\n"
            f"{indent}    function on{remote[0].upper()}{remote[1:]}Changed() {{\n"
            f"{indent}        if ({prop} !== {expr}) {prop} = {expr}\n"
            f"{indent}    }}\n"
            f"{indent}}}\n"
        )

    new = SYNC_RE.sub(repl, text)
    return new, count


def main() -> int:
    src = sys.argv[1] if len(sys.argv) > 1 else None
    if not src:
        print("usage: end4_adapt.py UPSTREAM_DOTS_ROOT", file=sys.stderr)
        return 2
    if not os.path.isdir(os.path.join(src, "dots", ".config", "quickshell")):
        print(f"not an end-4 checkout: {src}", file=sys.stderr)
        return 2
    if os.path.isdir(OUT):
        shutil.rmtree(OUT)
    os.makedirs(OUT)
    dots = os.path.join(src, "dots")
    shutil.copytree(os.path.join(dots, ".config", "quickshell"),
                    os.path.join(OUT, "quickshell"), symlinks=True,
                    # A nested submodule carries its own .git; the payload
                    # must be source files only (and .fpkg rejects dotfiles
                    # only by policy, not by grammar, so strip it here).
                    ignore=shutil.ignore_patterns(".git"))
    shutil.copytree(os.path.join(dots, ".config", "hypr"),
                    os.path.join(OUT, "hypr"), symlinks=True)
    for nested in ("quickshell", "hypr", "matugen", "fontconfig", "icons"):
        for dirpath, dirnames, _ in os.walk(os.path.join(OUT, nested)):
            if ".git" in dirnames:
                shutil.rmtree(os.path.join(dirpath, ".git"))
                dirnames.remove(".git")
    shutil.copytree(os.path.join(dots, ".config", "matugen"),
                    os.path.join(OUT, "matugen"), symlinks=True)
    shutil.copytree(os.path.join(dots, ".config", "fontconfig"),
                    os.path.join(OUT, "fontconfig"), symlinks=True)
    shutil.copytree(os.path.join(dots, ".local", "share", "icons"),
                    os.path.join(OUT, "icons"), symlinks=True)
    shutil.copy2(os.path.join(src, "LICENSE"), os.path.join(OUT, "LICENSE"))
    # `.fpkg` has no symlink record; end-4's four icon symlinks are upstream
    # conveniences (openai/gemini/cloudflare badges).  Dereference them so the
    # package installs the same bytes without inventing a link format.
    dereferenced = 0
    for dirpath, dirnames, filenames in os.walk(OUT):
        for name in dirnames + filenames:
            p = os.path.join(dirpath, name)
            if not os.path.islink(p):
                continue
            target = os.path.realpath(p)
            if not os.path.exists(target):
                raise SystemExit(f"end4: dangling symlink {p}")
            os.unlink(p)
            shutil.copy2(target, p)
            dereferenced += 1
    print(f"end4: dereferenced {dereferenced} symlinks")
    total = 0
    stripped = 0
    for dirpath, _, files in os.walk(os.path.join(OUT, "quickshell")):
        for fn in files:
            if not fn.endswith(".qml"):
                continue
            path = os.path.join(dirpath, fn)
            text = open(path, encoding="utf-8").read()
            if "Synchronizer on" in text:
                new, n = adapt_synchronizer(text, os.path.relpath(path, OUT))
                if n:
                    text = new
                    total += n
            if "import Qt.labs.synchronizer" in text:
                # The module itself is not part of Qt 6.8; once the attached
                # properties are rewritten the import is dead, and Qt fails
                # the whole file on an unresolvable module.  Files that only
                # imported it (no use) are simply stripped.
                text = text.replace("import Qt.labs.synchronizer\n", "")
                stripped += 1
            if text != open(path, encoding="utf-8").read():
                open(path, "w", encoding="utf-8").write(text)
    print(f"end4: adapted {total} Qt.labs.synchronizer sites, "
          f"stripped {stripped} imports")
    if total != 10:
        print(f"end4: expected 10 sites, found {total}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
