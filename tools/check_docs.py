#!/usr/bin/env python3
"""Check relative Markdown links and references to removed documents."""
import os, re, sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
DOCS = os.path.join(ROOT, "docs")
keep = {
    "README", "ARCHITECTURE", "BUILDING", "SYSCALL_ABI", "LINUX_ABI",
    "FILESYSTEM", "MEMORY", "SMP", "IRQ", "NETWORKING", "DRIVERS",
    "PACKAGING", "GRAPHICS", "DESKTOP", "BROWSER", "COMPAT", "SHELL", "USERLAND",
    "SECURITY", "PERFORMANCE", "ROADMAP", "TOOLCHAIN", "MEDIA",
    # Preserved from main: the historical agent ledger and the ABI
    # measurement log are deliberately not folded into the scope documents.
    "AGENT_LEDGER", "ABI_PERFORMANCE",
}
removed = set()
bad = []
for base, dirs, files in os.walk(ROOT):
    dirs[:] = [d for d in dirs if d not in (".git", "target", "build", "third_party")]
    for name in files:
        if not name.endswith((".md", ".rs", ".c", ".h", ".S", ".py", ".sh")):
            continue
        path = os.path.join(base, name)
        if name == "AGENT_LEDGER.md" and base == DOCS:
            # The ledger is a frozen historical record; its milestone links are
            # not rewritten by the documentation consolidation.
            continue
        try:
            text = open(path, encoding="utf-8").read()
        except (UnicodeDecodeError, OSError):
            continue
        for m in re.finditer(r"(?<!compat/)docs/([A-Za-z0-9_]+)\.md", text):
            # External URLs often contain a path segment such as
            # an external LLVM `.../bolt/` path; that is not a local documentation
            # reference and must not be checked as one.
            line_start = text.rfind("\n", 0, m.start()) + 1
            if "http://" in text[line_start:m.start()] or "https://" in text[line_start:m.start()]:
                continue
            stem = m.group(1)
            if stem not in keep:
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
