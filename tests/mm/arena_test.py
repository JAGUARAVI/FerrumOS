#!/usr/bin/env python3
"""Native mmap-arena exhaustion/reclaim test (BIOS, QEMU TCG).

The native anonymous `mmap` window is 32 MiB - 4 KiB
(`USER_MMAP_BASE..USER_MMAP_LIMIT`).  `mmaparena` fills it with 128 KiB
buffers, unmaps them all, fills it again and then runs a mixed-size
free/refill pattern.  A one-way bump pointer fails the refill stage; a kernel
that returns `munmap`ed ranges to the arena passes.

Usage:
    python3 tests/mm/arena_test.py                    # current build
    python3 tests/mm/arena_test.py --kernel K --tag before
    python3 tests/mm/arena_test.py --keep

The same probe binary is used for both kernels.  `SYS_MMAP_INFO` (108) only
exists on the fixed kernel, so the occupancy assertions are conditional while
the allocation results are not: the pre-fix kernel stops at
`MMAPARENA-FAIL refill`.

Exit status: 0 all checks pass, 1 a check failed, 2 setup error.
"""

from __future__ import annotations

import argparse
import os
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import time

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
BUILD = os.path.join(ROOT, "build")
FS_BASE = os.path.join(BUILD, "ffs2.img")
STAGE1 = os.path.join(BUILD, "stage1.bin")
STAGE2 = os.path.join(BUILD, "stage2.bin")
PROBE = os.path.join(BUILD, "user", "mmaparena.elf")
HOSTFS = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
PROMPT = rb"ferrum:[^\r\n]*# "
ANSI = re.compile(rb"\x1b\[[0-?]*[ -/]*[@-~]")
PANIC = re.compile(rb"PANIC|EXCEPTION [0-9]|triple fault", re.I)


class Fail(Exception):
    pass


def strip(data: bytes) -> str:
    return ANSI.sub(b"", data).decode("utf-8", "replace").replace("\r", "")


class Qemu:
    def __init__(self, image: str, keep: bool = False):
        self.dir = tempfile.mkdtemp(prefix="ferrum-mmaparena-")
        self.keep = keep
        self.sock = os.path.join(self.dir, "serial.sock")
        self.cmd = [
            "qemu-system-x86_64", "-M", "pc", "-cpu", "max", "-m", "1024",
            "-drive", f"file={image},format=raw,if=ide,index=0",
            "-nic", "none", "-display", "none", "-no-reboot",
            "-serial", f"unix:{self.sock},server=on,wait=on",
        ]
        self.proc = None
        self.ser = None
        self.buf = b""

    def start(self):
        self.proc = subprocess.Popen(
            self.cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL
        )
        deadline = time.time() + 60
        while time.time() < deadline:
            try:
                s = socket.socket(socket.AF_UNIX)
                s.connect(self.sock)
                s.settimeout(0.05)
                self.ser = s
                return
            except OSError:
                if self.proc.poll() is not None:
                    break
                time.sleep(0.05)
        raise Fail("cannot connect to QEMU serial socket")

    def _pump(self):
        try:
            data = self.ser.recv(1024 * 1024)
            if data:
                self.buf += data
        except socket.timeout:
            pass

    def read_until(self, pattern: bytes, timeout: float) -> bytes:
        end = time.time() + timeout
        while time.time() < end:
            m = re.search(pattern, self.buf)
            if m:
                out = self.buf[: m.end()]
                self.buf = self.buf[m.end():]
                return out
            self._pump()
        return b""

    def send(self, text: str, timeout: float = 300) -> str:
        self.ser.sendall(text.encode() + b"\n")
        return strip(self.read_until(PROMPT, timeout))

    def stop(self):
        if self.proc and self.proc.poll() is None:
            try:
                self.ser.sendall(b"shutdown\n")
                time.sleep(1.0)
            except OSError:
                pass
            self.proc.terminate()
            try:
                self.proc.wait(20)
            except subprocess.TimeoutExpired:
                self.proc.kill()
                self.proc.wait(10)
        if not self.keep:
            shutil.rmtree(self.dir, ignore_errors=True)


def build_hostfs() -> str:
    if not os.path.exists(HOSTFS):
        r = subprocess.run(["make", "hostfs"], cwd=ROOT,
                           capture_output=True, text=True)
        if r.returncode != 0:
            raise Fail(f"make hostfs failed:\n{r.stdout}{r.stderr}")
    return HOSTFS


def make_disk(work: str, kernel: str, probe: str) -> str:
    for path in (FS_BASE, STAGE1, STAGE2, kernel):
        if not os.path.exists(path):
            raise Fail(f"missing build artifact {path}")
    fs = os.path.join(work, "ffs2.img")
    shutil.copyfile(FS_BASE, fs)
    hostfs = build_hostfs()
    r = subprocess.run([hostfs, "--image", fs, "--put", probe, "/bin/mmaparena"],
                       capture_output=True, text=True)
    if r.returncode != 0:
        raise Fail(f"hostfs put: {r.stdout}{r.stderr}")
    disk = os.path.join(work, "disk.img")
    r = subprocess.run(
        [sys.executable, os.path.join(ROOT, "tools", "mkdisk.py"),
         "--stage1", STAGE1, "--stage2", STAGE2,
         "--kernel", kernel, "--fs", fs, "--out", disk],
        capture_output=True, text=True,
    )
    if r.returncode != 0:
        raise Fail("mkdisk failed:\n" + r.stdout + r.stderr)
    return disk


def run(kernel: str, tag: str, keep: bool) -> tuple[bool, str]:
    work = tempfile.mkdtemp(prefix=f"ferrum-mmaparena-{tag}-")
    disk = make_disk(work, kernel, PROBE)
    q = Qemu(disk, keep=keep)
    log = []
    try:
        q.start()
        boot = q.read_until(PROMPT, 180)
        log.append(strip(boot))
        if b"FerrumOS" not in boot:
            raise Fail(f"{tag}: kernel did not boot")
        out = q.send("run /disk/bin/mmaparena", timeout=600)
        log.append(out)
        q.send("shutdown", timeout=10)
    finally:
        q.stop()
        shutil.rmtree(work, ignore_errors=True)
    text = "\n".join(log)
    if PANIC.search(text.encode()):
        return False, text
    passed = ("MMAPARENA-OK" in text
              and "run: pid" in text
              and "exited (0)" in text
              and "MMAPARENA-FAIL" not in text)
    return passed, text


def summarize(text: str) -> dict:
    out = {"fill": [], "used": {}, "refill": None, "fail": None}
    for m in re.finditer(r"MMAPARENA-FILL round=(\S+) buffers=(\d+)", text):
        out["fill"].append((m.group(1), int(m.group(2))))
    for m in re.finditer(r"MMAPARENA-USED phase=(\S+) used=(\S+)", text):
        out["used"][m.group(1)] = m.group(2)
    m = re.search(r"MMAPARENA-(?:REFILL ok buffers=|RECLAIM ok buffers=)(\d+)", text)
    if m:
        out["refill"] = int(m.group(1))
    m = re.search(r"MMAPARENA-FAIL (\S+)", text)
    if m:
        out["fail"] = m.group(1)
    return out


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--kernel", default=os.path.join(BUILD, "kernel.bin"))
    ap.add_argument("--tag", default="fixed")
    ap.add_argument("--keep", action="store_true")
    ap.add_argument("--expect", choices=["pass", "fail"], default="pass",
                    help="required outcome (used to demonstrate the pre-fix "
                         "failure with --expect fail)")
    args = ap.parse_args()

    try:
        passed, text = run(args.kernel, args.tag, args.keep)
    except Fail as exc:
        print(f"FAIL [{args.tag}] {exc}")
        return 2

    log = os.path.join(BUILD, f"mmaparena-{args.tag}.log")
    with open(log, "w") as f:
        f.write(text + "\n")
    info = summarize(text)
    print(f"[{args.tag}] kernel={os.path.basename(args.kernel)} log={log}")
    print(f"  fills: {info['fill']}")
    print(f"  used:  {info['used']}")
    print(f"  fail:  {info['fail']}")
    for line in text.splitlines():
        if line.startswith("MMAPARENA-") or line.startswith("run: pid"):
            print(f"  | {line}")
    want = args.expect == "pass"
    if passed != want:
        print(f"FAIL [{args.tag}] expected {args.expect}, got "
              f"{'pass' if passed else 'fail'}")
        return 1
    if passed:
        print(f"PASS [{args.tag}] mmap arena reclaim + refill "
              f"({info['fill']}, used {info['used']})")
    else:
        print(f"PASS [{args.tag}] expected pre-fix failure reproduced: "
              f"MMAPARENA-FAIL {info['fail']} after {info['fill']}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
