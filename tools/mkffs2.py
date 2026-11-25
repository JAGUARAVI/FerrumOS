#!/usr/bin/env python3
"""Create a deterministic FerrumFS2 image and optionally inject host files.

This is the build-time wrapper around the host tools in `ffs2/`:

  ffs2/target/release/ffs2-mkfs   deterministic format fixture builder
  ffs2/target/release/ffs2-write  transaction-oriented image editor

The image bytes produced by mkfs alone are deterministic for a fixed
size/label/UUID.  Injecting files adds normal FerrumFS2 transactions (with an
RTC timestamp), so the final image is reproducible only for mkfs-only runs.

Usage:
    tools/mkffs2.py --out build/ffs2.img --size-mb 384 \\
        --put build/diskbin/js /bin/js

Parent directories for `--put` guests are created as needed.  Existing guest
files are replaced through `truncate 0` + `writefile`.
"""
from __future__ import annotations

import argparse
import os
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)
TOOLS = os.path.join(ROOT, "ffs2", "target", "release")
MKFS = os.path.join(TOOLS, "ffs2-mkfs")
WRITE = os.path.join(TOOLS, "ffs2-write")


def build_tools() -> None:
    if os.path.exists(MKFS) and os.path.exists(WRITE):
        return
    env = dict(os.environ)
    env["PATH"] = env.get("HOME", "/root") + "/.cargo/bin:" + env.get("PATH", "")
    subprocess.run(
        ["cargo", "build", "--release", "--manifest-path",
         os.path.join(ROOT, "ffs2", "Cargo.toml")],
        check=True, env=env,
    )


def script_for_puts(puts: list[tuple[str, str, int]]) -> str:
    lines: list[str] = []
    made: set[str] = set()
    for host, guest, mode in puts:
        if not guest.startswith("/"):
            raise SystemExit(f"guest path must be absolute: {guest!r}")
        if not os.path.exists(host):
            raise SystemExit(f"missing host file: {host}")
        parts = [p for p in guest.split("/") if p]
        if not parts:
            raise SystemExit("cannot replace the root directory")
        # Create each parent directory once.  `mkdir` only accepts an
        # existing parent, so walk from the root in order.
        path = ""
        for comp in parts[:-1]:
            path += "/" + comp
            if path in made:
                continue
            lines.append(f"mkdir {path}")
            made.add(path)
        # Preserve setuid-setgid-sticky and permission bits so a seeded
        # /disk/bin/su or /etc/shadow carries the mode the security tests
        # assert.  --put keeps its historical 0755 default; --put-mode names
        # an explicit octal mode.
        lines.append(f"create {guest} {mode:04o}")
        lines.append(f"truncate {guest} 0")
        lines.append(f"writefile {guest} 0 {host}")
    return "\n".join(lines) + ("\n" if lines else "")


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--out", required=True)
    ap.add_argument("--size-mb", type=int, default=384)
    ap.add_argument("--label", default="FERRUM")
    ap.add_argument("--uuid", default=None)
    ap.add_argument("--put", action="append", nargs=2, metavar=("HOST", "GUEST"),
                    default=[])
    ap.add_argument("--put-mode", action="append", nargs=3,
                    metavar=("HOST", "GUEST", "MODE"), default=[],
                    help="inject HOST as GUEST with an explicit octal mode")
    a = ap.parse_args()

    build_tools()
    os.makedirs(os.path.dirname(os.path.abspath(a.out)) or ".", exist_ok=True)
    cmd = [MKFS, "--size-mb", str(a.size_mb), "--label", a.label,
           "--out", a.out]
    if a.uuid:
        cmd += ["--uuid", a.uuid]
    subprocess.run(cmd, check=True)

    puts: list[tuple[str, str, int]] = [(h, g, 0o755) for h, g in a.put]
    for host, guest, mode in a.put_mode:
        try:
            value = int(mode, 8)
        except ValueError:
            raise SystemExit(f"--put-mode: {mode!r} is not octal")
        if value < 0 or value > 0o7777:
            raise SystemExit(f"--put-mode: {mode!r} outside 0000..7777")
        puts.append((host, guest, value))
    if puts:
        script = script_for_puts(puts)
        r = subprocess.run([WRITE, "--image", a.out, "--quiet"],
                           input=script, text=True,
                           capture_output=True)
        if r.returncode != 0:
            sys.stderr.write(r.stdout)
            sys.stderr.write(r.stderr)
            raise SystemExit(f"ffs2-write failed with status {r.returncode}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
