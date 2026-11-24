#!/usr/bin/env python3
"""Check relative Markdown links and references to removed documents."""
import os, re, sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
DOCS = os.path.join(ROOT, "docs")
removed = {p[:-3] for p in os.listdir(DOCS) if p.endswith(".md")} - {
    "README", "ARCHITECTURE", "BUILDING", "SYSCALL_ABI", "LINUX_ABI",
    "FILESYSTEM", "MEMORY", "SMP", "IRQ", "NETWORKING", "DRIVERS",
    "GRAPHICS", "DESKTOP", "BROWSER", "COMPAT", "SHELL", "USERLAND",
    "SECURITY", "PERFORMANCE", "ROADMAP",
}
bad = []
for base, dirs, files in os.walk(ROOT):
    dirs[:] = [d for d in dirs if d not in (".git", "target", "build")]
    for name in files:
        if not name.endswith((".md", ".rs", ".c", ".h", ".S", ".py", ".sh")):
            continue
        path = os.path.join(base, name)
        try:
            text = open(path, encoding="utf-8").read()
        except (UnicodeDecodeError, OSError):
            continue
        for m in re.finditer(r"docs/([A-Za-z0-9_]+)\.md", text):
            stem = m.group(1)
            if stem in removed:
                bad.append((path, "removed-doc", stem))
        if path.startswith(DOCS) or path == os.path.join(ROOT, "README.md"):
            for m in re.finditer(r"\]\(([^)#]+\.md)(?:#[^)]*)?\)", text):
                target = m.group(1)
                if target.startswith("http"):
                    continue
                full = os.path.normpath(os.path.join(os.path.dirname(path), target))
                if not os.path.exists(full):
                    bad.append((path, "missing-link", target))
for path, kind, value in sorted(set(bad)):
    print(f"{kind}: {os.path.relpath(path, ROOT)} -> {value}")
print(f"{len(set(bad))} problem(s)")
sys.exit(1 if bad else 0)
