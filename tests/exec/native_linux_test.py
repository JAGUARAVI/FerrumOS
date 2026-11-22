#!/usr/bin/env python3
"""Native parent -> Linux ABI child bridge gate.

Injects a static glibc child, the compat static fixture, dynamic dash through
the in-tree ld.so/libc, and a long-running static child into a temporary
FerrumFS image.  /bin/linuxspawn (native, int 0x80/syscall ABI only) spawns
them with SYS_SPAWN_LINUX, redirects stdin/stdout over native pipes, waits for
status, reads captured output, and kills a long-running Linux child.
"""
from __future__ import annotations

import os
import shutil
import subprocess
import sys
import tempfile

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
BUILD = os.path.join(ROOT, "build")
CASES = """run /bin/linuxspawn
expect:LINUXSPAWN: PASS
shutdown
"""


def build_hostfs() -> str:
    exe = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
    if os.path.exists(exe):
        return exe
    env = dict(os.environ)
    env["PATH"] = env.get("HOME", "/root") + "/.cargo/bin:" + env.get("PATH", "")
    subprocess.run(
        ["cargo", "build", "--release"], cwd=os.path.join(ROOT, "hostfs"),
        check=True, env=env, stdout=subprocess.DEVNULL,
    )
    return exe


def run_one(mode: str, disk: str, log: str, timeout: int = 600) -> tuple[bool, str]:
    with tempfile.NamedTemporaryFile("w", suffix=".txt", delete=False) as f:
        f.write(CASES)
        cases = f.name
    try:
        cmd = [
            sys.executable,
            os.path.join(ROOT, "tools", "test_qemu.py"),
            "--image", disk,
            "--mode", mode,
            "--commands", cases,
            "--log", log,
        ]
        try:
            proc = subprocess.run(
                cmd, cwd=ROOT, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                text=True, timeout=timeout,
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
            return False, f"{mode}: exit {proc.returncode}\n{out[-3000:]}"
        for marker in (
            "LINUXSPAWN: static child ok",
            "LINUXSPAWN: static fixture ok",
            "LINUXSPAWN: dynamic dash ok",
            "LINUXSPAWN: kill+wait ok",
            "LINUXSPAWN: PASS",
            "RESULT: PASS",
        ):
            if marker not in log_text and marker not in out:
                return False, f"{mode}: missing {marker!r}\n{out[-3000:]}"
        return True, f"{mode}: PASS ({os.path.basename(log)})"
    finally:
        os.unlink(cases)


def main() -> int:
    for path in (
        os.path.join(BUILD, "ferrum-bios.img"),
        os.path.join(BUILD, "ferrumfs.img"),
        os.path.join(BUILD, "kernel.bin"),
        os.path.join(BUILD, "efi-fat.img"),
        os.path.join(ROOT, "compat", "artifacts", "linux-hello"),
    ):
        if not os.path.exists(path):
            print(f"missing {path}; run make all")
            return 2
    if shutil.which("gcc") is None:
        print("native-linux: gcc not found")
        return 2
    dash = shutil.which("dash") or "/usr/bin/dash"
    ld_so = os.path.realpath("/lib64/ld-linux-x86-64.so.2")
    libc = "/lib/x86_64-linux-gnu/libc.so.6"
    for p in (dash, ld_so, libc):
        if not os.path.exists(p):
            print(f"native-linux: missing {p}")
            return 2

    work = tempfile.mkdtemp(prefix="ferrum-native-linux-")
    try:
        child = os.path.join(work, "linux-child")
        sleeper = os.path.join(work, "linux-sleep")
        subprocess.run(
            ["gcc", "-static", "-O2", "-no-pie",
             os.path.join(ROOT, "tests", "exec", "linux_child.c"), "-o", child],
            check=True,
        )
        subprocess.run(
            ["gcc", "-static", "-O2", "-no-pie",
             os.path.join(ROOT, "tests", "exec", "linux_sleep.c"), "-o", sleeper],
            check=True,
        )
        fs = os.path.join(work, "ferrumfs.img")
        shutil.copyfile(os.path.join(BUILD, "ferrumfs.img"), fs)
        hostfs = build_hostfs()
        puts = [
            (child, "/bin/linux-child"),
            (sleeper, "/bin/linux-sleep"),
            (os.path.join(ROOT, "compat", "artifacts", "linux-hello"),
             "/bin/linux-hello"),
            (dash, "/bin/dash"),
            (ld_so, "/lib64/ld-linux-x86-64.so.2"),
            (libc, "/lib/libc.so.6"),
        ]
        for host, guest in puts:
            subprocess.run(
                [hostfs, "--image", fs, "--put", host, guest],
                check=True, stdout=subprocess.DEVNULL,
            )
        disk = os.path.join(work, "disk.img")
        subprocess.run(
            [
                sys.executable, os.path.join(ROOT, "tools", "mkdisk.py"),
                "--stage1", os.path.join(BUILD, "stage1.bin"),
                "--stage2", os.path.join(BUILD, "stage2.bin"),
                "--kernel", os.path.join(BUILD, "kernel.bin"),
                "--efi", os.path.join(BUILD, "efi-fat.img"),
                "--fs", fs, "--out", disk,
            ],
            check=True, stdout=subprocess.DEVNULL,
        )
        subprocess.run(
            [
                sys.executable, os.path.join(ROOT, "tests", "net", "fix_layout.py"),
                "--image", disk,
                "--kernel", os.path.join(BUILD, "kernel.bin"),
                "--esp", os.path.join(BUILD, "efi-fat.img"),
                "--size-mb", "512",
            ],
            check=True, stdout=subprocess.DEVNULL,
        )
        failures = 0
        for mode in ("bios", "uefi"):
            log = os.path.join(BUILD, f"native-linux-{mode}.log")
            ok, msg = run_one(mode, disk, log)
            print(msg)
            if not ok:
                failures += 1
            else:
                print(f"  log: {log}")
        if failures:
            print(f"NATIVE-LINUX: FAIL ({failures} firmware target(s))")
            return 1
        print("NATIVE-LINUX: PASS (BIOS + UEFI)")
        return 0
    finally:
        shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
