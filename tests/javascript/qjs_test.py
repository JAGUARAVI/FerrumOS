#!/usr/bin/env python3
"""Run a real static QuickJS on FerrumOS through the Linux x86_64 ABI.

What this proves:

1. the pinned QuickJS 2024-01-13 build is a static glibc qjs binary;
2. the same binary runs `tests/javascript/modern.js` on the host (reference);
3. a temp FerrumFS image gets /bin/qjs + /modern.js injected with hostfs;
4. a BIOS FerrumOS image boots under QEMU TCG and executes:

       linux /disk/bin/qjs /disk/modern.js
       linux /disk/bin/qjs -e print(1+2)

5. the deterministic ES2020 lines, the promise-microtask marker
   `QJS-ES2020-OK`, the `3` result and exit status 0 are asserted.

There is no Linux kernel and no emulator inside the guest; QEMU only runs the
FerrumOS kernel.  The kernel shell splits on whitespace, so the `-e`
expression is passed without the single quotes shown in POSIX shells:
`print(1+2)` reaches qjs as one argv word either way.
"""
from __future__ import annotations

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
BIOS = os.path.join(BUILD, "ferrum-bios.img")
FS_BASE = os.path.join(BUILD, "ferrumfs.img")
KERNEL = os.path.join(BUILD, "kernel.bin")
STAGE1 = os.path.join(BUILD, "stage1.bin")
STAGE2 = os.path.join(BUILD, "stage2.bin")
LOG = os.path.join(BUILD, "js-quickjs.log")

QJS_DIR = os.path.join(ROOT, "compat", "quickjs")
QJS = os.environ.get("QJS_BIN", os.path.join(QJS_DIR, "build", "qjs"))
QJS_BUILD = os.path.join(QJS_DIR, "build-qjs-static.sh")
MODERN = os.path.join(ROOT, "tests", "javascript", "modern.js")

PROMPT = rb"ferrum.*?# "

EXPECTED = [
    "ES2020 class 42",
    "ES2020 arrow 42",
    "ES2020 template hello FerrumOS 42",
    "ES2020 destructuring 1 2 3 10 [3,4,5]",
    "ES2020 spread 1,2,3,4",
    "ES2020 map 3 a,b,c",
    "ES2020 set 3 1,2,3",
    "ES2020 typedarray 16777216 7 9",
    "ES2020 bigint 18446744073709551616 9007199254740993 18446744073709551617",
    "ES2020 regexp abc 123 true",
    'ES2020 json {"a":1,"b":[2,3]} 3',
    "ES2020 optional null 7",
    "ES2020 nullish 0 5",
    "ES2020 generator 1,2,4",
    "ES2020 promise microtask 42",
    "QJS-ES2020-OK",
]

SCRIPT_TIMEOUT = 600
BOOT_TIMEOUT = 120


class Qemu:
    def __init__(self, image: str):
        self.dir = tempfile.mkdtemp(prefix="ferrum-qjs-")
        self.sock = os.path.join(self.dir, "serial.sock")
        self.image = image
        self.proc = None
        self.ser = None
        self.pending = b""
        self.transcript = b""

    def start(self):
        self.proc = subprocess.Popen(
            [
                "qemu-system-x86_64", "-M", "pc", "-cpu", "max", "-m", "1024",
                "-drive", f"file={self.image},format=raw,if=ide",
                "-nic", "none", "-display", "none", "-no-reboot",
                "-serial", f"unix:{self.sock},server=on,wait=on",
            ],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        deadline = time.time() + 20
        while time.time() < deadline:
            try:
                s = socket.socket(socket.AF_UNIX)
                s.connect(self.sock)
                s.settimeout(0.2)
                self.ser = s
                return
            except OSError:
                time.sleep(0.05)
        raise RuntimeError("QEMU serial socket did not appear")

    def read_until(self, pattern, timeout):
        """Return bytes through the end of `pattern`, or None on timeout."""
        end = time.time() + timeout
        while True:
            m = re.search(pattern, self.pending)
            if m:
                cut = m.end()
                out = self.pending[:cut]
                self.pending = self.pending[cut:]
                self.transcript += out
                return out
            if time.time() >= end:
                self.transcript += self.pending
                return None
            try:
                d = self.ser.recv(65536)
                if d:
                    self.pending += d
            except socket.timeout:
                pass

    def send(self, text):
        self.ser.sendall(text.encode() + b"\n")

    def stop(self):
        try:
            if self.proc and self.proc.poll() is None:
                self.proc.terminate()
                try:
                    self.proc.wait(3)
                except subprocess.TimeoutExpired:
                    self.proc.kill()
        finally:
            shutil.rmtree(self.dir, ignore_errors=True)


def build_hostfs() -> str:
    exe = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
    if os.path.exists(exe):
        return exe
    env = dict(os.environ)
    env["PATH"] = env.get("HOME", "/root") + "/.cargo/bin:" + env.get("PATH", "")
    subprocess.run(["cargo", "build", "--release"], cwd=os.path.join(ROOT, "hostfs"),
                   check=True, env=env, stdout=subprocess.DEVNULL)
    return exe


def ensure_qjs() -> int:
    if not os.path.exists(QJS):
        if not os.path.exists(QJS_BUILD):
            raise SystemExit(f"missing {QJS_BUILD}")
        subprocess.run([QJS_BUILD], check=True)
    return os.path.getsize(QJS)


def host_check():
    """Reference run on the host; establishes the expected output lines."""
    p = subprocess.run([QJS, MODERN], stdout=subprocess.PIPE,
                       stderr=subprocess.STDOUT, timeout=120)
    return p.returncode, p.stdout


def make_disk(hostfs: str, work: str) -> str:
    fs = os.path.join(work, "ferrumfs.img")
    shutil.copyfile(FS_BASE, fs)
    for host, guest in ((QJS, "/bin/qjs"), (MODERN, "/modern.js")):
        subprocess.run([hostfs, "--image", fs, "--put", host, guest],
                       check=True, stdout=subprocess.DEVNULL)
    disk = os.path.join(work, "disk.img")
    subprocess.run(
        [
            sys.executable, os.path.join(ROOT, "tools", "mkdisk.py"),
            "--stage1", STAGE1, "--stage2", STAGE2,
            "--kernel", KERNEL, "--fs", fs, "--out", disk,
        ],
        check=True, stdout=subprocess.DEVNULL,
    )
    return disk


def run_session(disk: str):
    """Boot, run both commands, return (steps, timed_out)."""
    q = Qemu(disk)
    steps = []
    timed_out = False
    try:
        q.start()
        boot = q.read_until(PROMPT, BOOT_TIMEOUT)
        steps.append(("boot", boot))
        if boot is None:
            return steps, True
        for cmd in (
            "linux /disk/bin/qjs /disk/modern.js",
            "linux /disk/bin/qjs -e print(1+2)",
        ):
            q.send(cmd)
            out = q.read_until(PROMPT, SCRIPT_TIMEOUT)
            steps.append((cmd, out))
            if out is None:
                timed_out = True
                break
        if not timed_out:
            q.send("shutdown")
            time.sleep(1)
    finally:
        q.stop()
        steps.append(("__transcript__", q.transcript))
    return steps, timed_out


def check_script(out: bytes):
    failures = []
    text = out.decode("utf-8", "replace")
    pos = 0
    for line in EXPECTED:
        i = text.find(line, pos)
        if i < 0:
            failures.append(f"missing/in-order ES2020 line: {line}")
        else:
            pos = i + len(line)
    if "QJS-ES2020-OK" in text:
        tail = text[text.rfind("QJS-ES2020-OK"):]
        if not re.search(r"linux: pid \d+ exited \(0\)", tail):
            failures.append("script task did not exit 0")
    else:
        failures.append("QJS-ES2020-OK missing")
    if not re.search(r"linux: pid \d+ started \(/disk/bin/qjs\)", text):
        failures.append("qjs task did not start")
    if re.search(r"SyntaxError|ReferenceError|TypeError|InternalError", text):
        failures.append("JavaScript error in script output")
    return failures


def check_expr(out: bytes):
    failures = []
    text = out.decode("utf-8", "replace")
    if not re.search(r"(?m)^3\r?$", text):
        failures.append("`-e print(1+2)` did not print 3")
    if not re.search(r"linux: pid \d+ exited \(0\)", text):
        failures.append("`-e` task did not exit 0")
    return failures


def main() -> int:
    for path in (BIOS, FS_BASE, KERNEL, STAGE1, STAGE2):
        if not os.path.exists(path):
            print(f"missing {path}; run `make` first")
            return 2
    if shutil.which("qemu-system-x86_64") is None:
        print("qjs-test: qemu-system-x86_64 not found")
        return 2

    try:
        size = ensure_qjs()
    except Exception as e:
        print(f"qjs-test: cannot build qjs: {e}")
        print("  see compat/quickjs/build-qjs-static.sh")
        return 2
    print(f"QuickJS static binary: {QJS} ({size} bytes)")

    rc, host_out = host_check()
    print(host_out.decode("utf-8", "replace"), end="")
    if rc != 0 or b"QJS-ES2020-OK" not in host_out:
        print("qjs-test: FAIL host reference run")
        return 1
    print(f"  PASS host reference qjs run (exit {rc})")

    work = tempfile.mkdtemp(prefix="ferrum-qjs-work-")
    steps = []
    retried = False
    failures = []
    try:
        hostfs = build_hostfs()
        disk = make_disk(hostfs, work)
        steps, timed_out = run_session(disk)
        if timed_out and not retried:
            retried = True
            print("qjs-test: serial timeout; retrying the boot once")
            steps, timed_out = run_session(disk)

        script_out = b""
        expr_out = b""
        for name, out in steps:
            if name == "linux /disk/bin/qjs /disk/modern.js":
                script_out = out or b""
            elif name == "linux /disk/bin/qjs -e print(1+2)":
                expr_out = out or b""
        failures += check_script(script_out)
        failures += check_expr(expr_out)
        if timed_out:
            failures.append("serial timeout waiting for shell prompt")
    finally:
        transcript = b""
        for name, out in steps:
            if name == "__transcript__":
                transcript = out or b""
        if not transcript:
            transcript = b"\n--- step ---\n".join(out or b"" for _, out in steps)
        os.makedirs(BUILD, exist_ok=True)
        with open(LOG, "wb") as f:
            f.write(transcript)
        shutil.rmtree(work, ignore_errors=True)

    print()
    print("QuickJS on FerrumOS")
    if failures:
        for f in failures:
            print("  FAIL", f)
        print("  RESULT: FAIL")
        print(f"  log: {LOG}")
        return 1
    print("  PASS host reference: ES2020 features + microtasks")
    print("  PASS FerrumOS script mode: ES2020 features + QJS-ES2020-OK")
    print("  PASS FerrumOS -e expression: 3")
    print("  PASS both Linux ABI tasks exited 0")
    print("  RESULT: PASS")
    print(f"  log: {LOG}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
