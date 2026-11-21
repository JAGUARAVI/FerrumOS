#!/usr/bin/env python3
"""Inspect a real Firefox (or Zen) Linux x86_64 tarball.

This is host-side evidence collection, not a claim that the browser runs on
FerrumOS.  It reports:

* ELF type, interpreter, PT_LOAD span and GNU_STACK flags;
* direct DT_NEEDED entries for firefox-bin and libxul.so;
* the recursive loader closure (`ldd`) and any unresolved libraries;
* required GLIBC/GLIBCXX/CXXABI symbol versions;
* bundle size and the largest libraries.

Usage:
    python3 compat/firefox_deps.py /tmp/opencode/firefox/firefox
    python3 compat/firefox_deps.py --json out.json /path/to/firefox
    python3 compat/firefox_deps.py --tarball firefox.tar.xz --workdir /tmp/x
"""

from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
from pathlib import Path

NEEDED_RE = re.compile(r"\(NEEDED\)\s+Shared library: \[([^\]]+)\]")
LDD_PATH_RE = re.compile(r"^\s*(\S+)\s+=>\s+(\S+)")
LDD_NOT_FOUND_RE = re.compile(r"^\s*(\S+)\s+=>\s+not found")
VER_RE = re.compile(r"(GLIBC(?:XX)?|CXXABI)_([0-9][0-9.]*)")


def run(cmd: list[str], env: dict | None = None) -> str:
    try:
        return subprocess.check_output(
            cmd, text=True, stderr=subprocess.STDOUT, env=env, timeout=120
        )
    except subprocess.CalledProcessError as e:
        return e.output
    except FileNotFoundError:
        return ""


def elf_header(path: Path) -> dict:
    out = run(["readelf", "-hW", str(path)])
    data: dict[str, object] = {}
    for line in out.splitlines():
        if ":" not in line:
            continue
        k, v = line.split(":", 1)
        k = k.strip()
        v = v.strip()
        if k == "Type":
            data["type"] = v.split()[0]
        elif k == "Machine":
            data["machine"] = v
        elif k == "Entry point address":
            data["entry"] = v
        elif k == "Number of program headers":
            data["phnum"] = int(v.split()[0])
    return data


def program_headers(path: Path) -> dict:
    out = run(["readelf", "-lW", str(path)])
    loads = []
    interp = None
    gnu_stack = None
    for line in out.splitlines():
        s = line.strip()
        if s.startswith("LOAD"):
            p = s.split()
            if len(p) >= 6:
                loads.append(
                    {
                        "offset": p[1],
                        "vaddr": int(p[2], 16),
                        "filesz": int(p[4], 16),
                        "memsz": int(p[5], 16),
                        "flags": " ".join(p[6:-1]),
                    }
                )
        elif s.startswith("INTERP"):
            interp = True
        elif s.startswith("GNU_STACK"):
            p = s.split()
            gnu_stack = " ".join(p[6:-1]) if len(p) >= 7 else s
        elif "Requesting program interpreter" in s:
            interp = s.split(":", 1)[1].strip().rstrip("]")
    span = 0
    if loads:
        lo = min(x["vaddr"] for x in loads)
        hi = max(x["vaddr"] + x["memsz"] for x in loads)
        span = hi - lo
    return {
        "loads": loads,
        "load_count": len(loads),
        "span": span,
        "interp": interp,
        "gnu_stack": gnu_stack,
    }


def needed(path: Path) -> list[str]:
    out = run(["readelf", "-dW", str(path)])
    return NEEDED_RE.findall(out)


def versions(path: Path) -> dict:
    out = run(["objdump", "-T", str(path)])
    found: dict[str, tuple[int, ...]] = {}
    for line in out.splitlines():
        for family, ver in VER_RE.findall(line):
            parts = tuple(int(x) for x in ver.split(".") if x.isdigit())
            if family not in found or parts > found[family]:
                found[family] = parts
    return {k: ".".join(str(x) for x in v) for k, v in sorted(found.items())}


def ldd_closure(path: Path, bundle: Path) -> dict:
    env = dict(os.environ)
    env["LD_LIBRARY_PATH"] = str(bundle) + (
        ":" + env["LD_LIBRARY_PATH"] if env.get("LD_LIBRARY_PATH") else ""
    )
    out = run(["ldd", str(path)], env=env)
    resolved: dict[str, str] = {}
    missing: list[str] = []
    for line in out.splitlines():
        m = LDD_NOT_FOUND_RE.match(line)
        if m:
            missing.append(m.group(1))
            continue
        m = LDD_PATH_RE.match(line)
        if m:
            resolved[m.group(1)] = m.group(2)
            continue
        s = line.strip()
        if s.startswith("linux-vdso") or s.startswith("/lib") or s.startswith("/usr/lib"):
            name = s.split(" (")[0]
            resolved[name] = s.split(" (")[0]
    return {"count": len(resolved), "libraries": resolved, "missing": missing}


def gather(bundle: Path) -> dict:
    exe = bundle / "firefox-bin"
    xul = bundle / "libxul.so"
    if not exe.exists():
        exe = bundle / "firefox"
    report: dict[str, object] = {
        "bundle": str(bundle),
        "bundle_bytes": sum(f.stat().st_size for f in bundle.rglob("*") if f.is_file()),
        "binaries": {},
    }
    for name, p in [("firefox-bin", exe), ("libxul.so", xul)]:
        if not p.exists():
            continue
        st = p.stat()
        report["binaries"][name] = {
            "path": str(p),
            "bytes": st.st_size,
            "header": elf_header(p),
            "program_headers": program_headers(p),
            "direct_needed": needed(p),
            "versions": versions(p),
        }
    # Direct dependencies of every bundled ELF library, for the rootfs list.
    bundled_needed: dict[str, list[str]] = {}
    for p in sorted(bundle.rglob("*.so*")):
        if p.is_file():
            try:
                n = needed(p)
            except Exception:
                continue
            if n:
                bundled_needed[p.name] = n
    report["bundled_needed"] = bundled_needed

    # Recursive closure of libxul: this is the set a rootfs must provide.
    report["closure"] = ldd_closure(xul, bundle) if xul.exists() else {}

    # Sizes of the largest bundled files.
    files = sorted(
        ((f.stat().st_size, str(f.relative_to(bundle))) for f in bundle.rglob("*") if f.is_file()),
        reverse=True,
    )
    report["largest"] = [{"bytes": s, "path": p} for s, p in files[:15]]
    return report


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("bundle", nargs="?", help="extracted Firefox directory")
    ap.add_argument("--tarball", help="Firefox .tar.xz to extract")
    ap.add_argument("--workdir", help="extraction directory for --tarball")
    ap.add_argument("--json", help="write JSON report here")
    args = ap.parse_args()

    if args.tarball:
        work = Path(args.workdir or tempfile.mkdtemp(prefix="ffdeps-"))
        work.mkdir(parents=True, exist_ok=True)
        with tarfile.open(args.tarball) as tf:
            tf.extractall(work)
        candidates = [p for p in work.iterdir() if (p / "firefox-bin").exists()]
        if not candidates:
            print("no firefox-bin found after extraction", file=sys.stderr)
            return 2
        bundle = candidates[0]
    elif args.bundle:
        bundle = Path(args.bundle)
    else:
        ap.error("provide a bundle directory or --tarball")

    report = gather(bundle)
    text = json.dumps(report, indent=2)
    if args.json:
        Path(args.json).write_text(text + "\n")
    print(text)
    missing = report.get("closure", {}).get("missing", [])  # type: ignore[union-attr]
    if missing:
        print("\nMISSING LIBS:", ", ".join(missing), file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
