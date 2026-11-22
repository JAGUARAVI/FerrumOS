#!/usr/bin/env python3
"""Native in-place exec gate (BIOS + UEFI).

Runs /bin/execprobe, which proves SYS_EXEC failure atomicity and then execs
/bin/shtool with argv/envp, a non-CLOEXEC descriptor and a CLOEXEC descriptor.
shtool verifies pid, argv, env, fd survival and the CLOEXEC close.
"""
from __future__ import annotations

import os
import subprocess
import sys
import tempfile

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
CASES = """run /bin/execprobe
expect:EXECPROBE: marker pid=\\d+ entry=syscall
expect:EXECPROBE: failure ok
expect:SHTOOL: PASS
run /bin/execprobe int80
expect:EXECPROBE: marker pid=\\d+ entry=int80
expect:EXECPROBE: failure ok
expect:SHTOOL: PASS
shutdown
"""


def run_one(mode: str, image: str, log: str) -> tuple[bool, str]:
    if not os.path.exists(image):
        return False, f"missing image {image}"
    with tempfile.NamedTemporaryFile("w", suffix=".txt", delete=False) as f:
        f.write(CASES)
        cases = f.name
    try:
        cmd = [
            sys.executable,
            os.path.join(ROOT, "tools", "test_qemu.py"),
            "--image", image,
            "--mode", mode,
            "--commands", cases,
            "--log", log,
        ]
        try:
            proc = subprocess.run(
                cmd, cwd=ROOT, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                text=True, timeout=420,
            )
        except subprocess.TimeoutExpired:
            return False, f"{mode}: timeout"
        out = proc.stdout or ""
        log_text = ""
        try:
            with open(log, "r", errors="replace") as lf:
                log_text = lf.read()
        except OSError:
            pass
        if proc.returncode != 0:
            return False, f"{mode}: exit {proc.returncode}\n{out[-2000:]}"
        for marker in ("EXECPROBE: failure ok", "SHTOOL: PASS",
                       "run: pid", "RESULT: PASS"):
            if marker not in log_text and marker not in out:
                return False, f"{mode}: missing {marker!r}\n{out[-2000:]}"
        return True, f"{mode}: PASS ({os.path.basename(log)})"
    finally:
        os.unlink(cases)


def main() -> int:
    failures = 0
    for mode, image in (
        ("bios", os.path.join(ROOT, "build", "ferrum-bios.img")),
        ("uefi", os.path.join(ROOT, "build", "ferrum-uefi.img")),
    ):
        log = os.path.join(ROOT, "build", f"exec-{mode}.log")
        ok, msg = run_one(mode, image, log)
        print(msg)
        if not ok:
            failures += 1
        else:
            print(f"  log: {log}")
    if failures:
        print(f"EXEC: FAIL ({failures} firmware target(s))")
        return 1
    print("EXEC: PASS (BIOS + UEFI)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
