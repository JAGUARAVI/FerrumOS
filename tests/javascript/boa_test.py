#!/usr/bin/env python3
"""Run the static Boa JavaScript engine on FerrumOS through the Linux ABI.

The test has three stages:

1. build/locate `compat/boa/target/x86_64-unknown-linux-gnu/release/boa-js`
   and prove it is a *statically linked* glibc ELF64;
2. run it on the host with `-e 1+2` and with `compat/boa/modern.js`, which
   exercises class fields/private fields/static blocks, arrows, templates,
   destructuring, spread, optional chaining, nullish coalescing, `.at`,
   `Object.hasOwn`, Map/Set, BigInt, RegExp, JSON, generators and async/await
   plus ES2023/2024 extras, and prints `BOA-ES2024-OK`;
3. copy the binary and script into a temporary 16 MiB FerrumFS image, boot the
   BIOS image and run `linux /disk/bin/boa-js`, asserting the same marker and
   a zero exit status on the FerrumOS serial console.

NOTE: the current FerrumOS shell `linux <path>` command does not forward the
remaining command-line words to the Linux task (kernel/src/shell.rs calls
linux::spawn(data, name, parent) with argv[0] only), and this subagent's file
scope did not include shell.rs.  The in-guest run therefore uses boa-js's
documented no-argument form, which evaluates `/disk/modern.js`.  The `-e`
interface is still exercised on the host, and the gap is reported explicitly.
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
PROJECT = os.path.join(ROOT, "compat", "boa")
BINARY = os.path.join(PROJECT, "target", "x86_64-unknown-linux-gnu", "release", "boa-js")
SCRIPT = os.path.join(PROJECT, "modern.js")
BIOS = os.path.join(BUILD, "ferrum-bios.img")
FS_BASE = os.path.join(BUILD, "ferrumfs.img")
KERNEL = os.path.join(BUILD, "kernel.bin")
LOG = os.path.join(BUILD, "boa-js.log")
FS_LIMIT = 4_243_456  # 1036 * 4096: FerrumFS 12 direct + 1024 indirect blocks


class Qemu:
    def __init__(self, image: str):
        self.dir = tempfile.mkdtemp(prefix="ferrum-boa-")
        self.sock = os.path.join(self.dir, "serial.sock")
        self.image = image
        self.proc = None
        self.ser = None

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
        deadline = time.time() + 30
        while time.time() < deadline:
            try:
                s = socket.socket(socket.AF_UNIX)
                s.connect(self.sock)
                s.settimeout(0.05)
                self.ser = s
                return
            except OSError:
                time.sleep(0.05)
        raise RuntimeError("QEMU serial socket did not appear")

    def read_until(self, pattern, timeout=600.0):
        buf = b""
        end = time.time() + timeout
        while time.time() < end:
            try:
                d = self.ser.recv(65536)
                if d:
                    buf += d
            except socket.timeout:
                pass
            if re.search(pattern, buf):
                return buf
        return buf

    def read_until_any(self, patterns, timeout=600.0):
        buf = b""
        end = time.time() + timeout
        while time.time() < end:
            try:
                d = self.ser.recv(65536)
                if d:
                    buf += d
            except socket.timeout:
                pass
            for p in patterns:
                if re.search(p, buf):
                    return buf
        return buf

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


def build_binary(log: list[str]) -> bool:
    env = dict(os.environ)
    env["PATH"] = env.get("HOME", "/root") + "/.cargo/bin:" + env.get("PATH", "")
    # The release profile uses panic="immediate-abort" (Rust 1.100's real
    # panic strategy) and build-std, which keeps the static glibc binary under
    # FerrumFS's 4,243,456-byte per-file limit.  Both need the unstable cargo
    # flags; on stable Rust that means RUSTC_BOOTSTRAP=1.
    env["RUSTC_BOOTSTRAP"] = "1"
    env.pop("RUSTFLAGS", None)  # flags live in .cargo/config.toml
    t0 = time.time()
    p = subprocess.run(
        [
            "cargo", "-Zunstable-options", "build", "--release",
            "--target", "x86_64-unknown-linux-gnu",
            "-Z", "build-std=std,panic_abort",
        ],
        cwd=PROJECT, env=env, capture_output=True, text=True,
    )
    log.append("$ RUSTC_BOOTSTRAP=1 cargo -Zunstable-options build --release "
               "--target x86_64-unknown-linux-gnu -Z build-std=std,panic_abort")
    log.append(p.stdout)
    log.append(p.stderr)
    log.append(f"build seconds: {time.time() - t0:.2f}")
    if p.returncode != 0:
        print("boa: cargo build failed")
        print(p.stderr[-4000:])
        return False
    return True


def host_runs(log: list[str], failures: list[str]) -> None:
    for label, argv in (
        ("-e 1+2", [BINARY, "-e", "1+2"]),
        ("modern.js", [BINARY, SCRIPT]),
    ):
        p = subprocess.run(argv, capture_output=True, text=True, timeout=300)
        header = f"--- host {label} (exit {p.returncode}) ---"
        log.append(header)
        log.append(p.stdout)
        log.append(p.stderr)
        print(header)
        sys.stdout.write(p.stdout)
        sys.stdout.write(p.stderr)
        if p.returncode != 0:
            failures.append(f"host {label}: exit {p.returncode}")
        if label == "-e 1+2" and "boa-js result: 3" not in p.stdout:
            failures.append("host -e 1+2: missing 'boa-js result: 3'")
        if label == "modern.js":
            if "BOA-ES2024-OK" not in p.stdout:
                failures.append("host modern.js: BOA-ES2024-OK missing")
            for line in p.stdout.splitlines():
                if line.startswith("optional-unsupported="):
                    print(f"  {line}")


def build_hostfs() -> str:
    exe = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
    if os.path.exists(exe):
        return exe
    env = dict(os.environ)
    env["PATH"] = env.get("HOME", "/root") + "/.cargo/bin:" + env.get("PATH", "")
    subprocess.run(["cargo", "build", "--release"], cwd=os.path.join(ROOT, "hostfs"),
                   check=True, env=env, stdout=subprocess.DEVNULL)
    return exe


def guest_run(log: list[str], failures: list[str]) -> None:
    work = tempfile.mkdtemp(prefix="ferrum-boa-work-")
    try:
        fs = os.path.join(work, "ferrumfs.img")
        shutil.copyfile(FS_BASE, fs)
        hostfs = build_hostfs()
        for host, guest in ((BINARY, "/bin/boa-js"), (SCRIPT, "/modern.js")):
            subprocess.run([hostfs, "--image", fs, "--put", host, guest],
                           check=True, stdout=subprocess.DEVNULL)

        disk = os.path.join(work, "disk.img")
        subprocess.run(
            [
                sys.executable, os.path.join(ROOT, "tools", "mkdisk.py"),
                "--stage1", os.path.join(BUILD, "stage1.bin"),
                "--stage2", os.path.join(BUILD, "stage2.bin"),
                "--kernel", KERNEL, "--fs", fs, "--out", disk,
            ],
            check=True, stdout=subprocess.DEVNULL,
        )

        q = Qemu(disk)
        try:
            q.start()
            boot = q.read_until(rb"ferrum:/# ", 120)
            log.append("--- guest boot ---\n" + boot.decode("utf-8", "replace"))
            if b"FerrumOS" not in boot:
                failures.append("guest: kernel did not boot")

            # The shell starts the task with argv[0] only; boa-js then reads
            # /disk/modern.js.  Still attempt the documented command line so
            # any future argv forwarding is exercised automatically.
            command = "linux /disk/bin/boa-js"
            q.send(command)
            out = q.read_until_any(
                [rb"linux: pid \d+ exited", rb"\[user fault\]", rb"panic"],
                600,
            )
            if b"linux: pid" in out and b"exited" in out:
                out += q.read_until(rb"ferrum:/# ", 30)
            log.append(f"--- guest {command} ---\n" + out.decode("utf-8", "replace"))
            print(f"--- guest {command} ---")
            sys.stdout.write(out.decode("utf-8", "replace"))

            if b"BOA-ES2024-OK" not in out:
                failures.append("guest: BOA-ES2024-OK missing")
            if b"required-passed=" not in out:
                failures.append("guest: required-passed summary missing")
            if b"optional-unsupported=" not in out:
                failures.append("guest: optional-unsupported summary missing")
            if not re.search(rb"linux: pid \d+ exited \(0\)", out):
                failures.append("guest: boa-js did not exit 0")
            if b"boa-js result:" not in out:
                failures.append("guest: completion value missing")

            # Second guest run: evaluate arithmetic.  The shell's `linux`
            # command does not forward argv (see module docstring), so `-e`
            # cannot be used in-guest; writing `1+2` to the default script
            # path proves evaluation without the file-based feature probe.
            q.send("write /disk/modern.js 1+2")
            wrote = q.read_until(rb"ferrum:/# ", 60)
            log.append("--- guest write /disk/modern.js 1+2 ---\n"
                       + wrote.decode("utf-8", "replace"))
            q.send("linux /disk/bin/boa-js")
            out2 = q.read_until_any(
                [rb"linux: pid \d+ exited", rb"\[user fault\]", rb"panic"],
                600,
            )
            if b"linux: pid" in out2 and b"exited" in out2:
                out2 += q.read_until(rb"ferrum:/# ", 30)
            log.append("--- guest linux /disk/bin/boa-js (1+2) ---\n"
                       + out2.decode("utf-8", "replace"))
            print("--- guest linux /disk/bin/boa-js (1+2) ---")
            sys.stdout.write(out2.decode("utf-8", "replace"))
            if b"boa-js result: 3" not in out2:
                failures.append("guest: 1+2 evaluation did not print 'boa-js result: 3'")
            if not re.search(rb"linux: pid \d+ exited \(0\)", out2):
                failures.append("guest: 1+2 run did not exit 0")

            q.send("shutdown")
            time.sleep(1)
        finally:
            q.stop()
    finally:
        shutil.rmtree(work, ignore_errors=True)


def main() -> int:
    for path in (BIOS, FS_BASE, KERNEL):
        if not os.path.exists(path):
            print(f"missing {path}; run make first")
            return 2
    if not os.path.exists(SCRIPT):
        print(f"missing {SCRIPT}")
        return 2

    log: list[str] = []
    failures: list[str] = []

    if not build_binary(log):
        with open(LOG, "w") as f:
            f.write("\n".join(log))
        return 1
    if not os.path.exists(BINARY):
        print(f"boa: build succeeded but {BINARY} is missing")
        return 1

    size = os.path.getsize(BINARY)
    file_out = subprocess.run(["file", "-b", BINARY], capture_output=True,
                              text=True).stdout.strip()
    banner = f"boa-js size: {size} bytes ({size / 1024 / 1024:.2f} MiB)"
    log.append(banner)
    log.append(f"file: {file_out}")
    print(banner)
    print(f"file: {file_out}")
    if "statically linked" not in file_out:
        failures.append(f"boa-js is not statically linked: {file_out}")
    if size > FS_LIMIT:
        failures.append(
            f"boa-js {size} bytes exceeds the FerrumFS per-file limit {FS_LIMIT}"
        )

    host_runs(log, failures)

    if not failures:
        guest_run(log, failures)

    print()
    print("Boa on FerrumOS")
    if failures:
        for f in failures:
            print("  FAIL", f)
        print("  RESULT: FAIL")
    else:
        print("  PASS static glibc boa-js (host -e and modern.js)")
        print("  PASS BOA-ES2024-OK from FerrumOS Linux ABI, exit 0")
        print("  PASS in-guest 1+2 evaluation, exit 0")
        print("  RESULT: PASS")
    print(f"  log: {LOG}")
    with open(LOG, "w") as f:
        f.write("\n".join(log))
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
