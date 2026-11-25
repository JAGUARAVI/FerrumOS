#!/usr/bin/env python3
"""Guest gate for the FerrumOS native SDK (BIOS and UEFI).

Boots a disposable image, runs every SDK sample from ``/disk/bin`` and asserts
the sample's own PASS markers, the shell's ``exited (0)`` line, and that the
kernel stayed healthy.  Both firmware targets use the same disk layout the
other native-ABI suites use:

  * copy ``build/ffs2.img`` to a scratch image;
  * ``hostfs --put`` each sample at ``/disk/bin/<name>``;
  * ``tools/mkdisk.py`` + ``tests/net/fix_layout.py`` build the 512 MiB
    hybrid disk around the *unmodified* ``build/ferrum-bios.img`` kernel and
    loader artifacts.

Usage:
    python3 tests/sdk/sdk_guest.py [--mode bios|uefi|both] [--timeout N]

Exit status 0 only when every program ran on every requested firmware.
"""

from __future__ import annotations

import argparse
import os
import re
import select
import shutil
import socket
import subprocess
import sys
import tempfile
import time

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
SDK_BUILD = os.path.join(ROOT, "build", "sdk")
FS_BASE = os.path.join(ROOT, "build", "ffs2.img")
KERNEL = os.path.join(ROOT, "build", "kernel.bin")
STAGE1 = os.path.join(ROOT, "build", "stage1.bin")
STAGE2 = os.path.join(ROOT, "build", "stage2.bin")
ESP = os.path.join(ROOT, "build", "efi-fat.img")
QEMU = os.path.join(ROOT, "tools", "qemu-slots", "qemu-system-x86_64")
OVMF_CODE = "/usr/share/edk2/x64/OVMF_CODE.4m.fd"
OVMF_VARS = "/usr/share/edk2/x64/OVMF_VARS.4m.fd"
PROMPT = b"ferrum:/# "

# program -> required output lines (each must appear verbatim in that
# program's output).  These are the sample's own assertions, not the test's:
# a sample only prints its OK line when its checks passed.
PROGRAMS = [
    ("hello", [
        "FERRUM-SDK-C hello argc=1",
        "FERRUM-SDK-C argv[0]=/disk/bin/hello",
        "FERRUM-SDK-C OK",
    ]),
    ("fileio", ["FERRUM-SDK-FILE write ok", "FERRUM-SDK-FILE read ok",
                "FERRUM-SDK-FILE OK"]),
    ("alloc", ["FERRUM-SDK-ALLOC small ok", "FERRUM-SDK-ALLOC large ok",
               "FERRUM-SDK-ALLOC OK"]),
    # C++ static constructors run from .init_array before main; the Tracker
    # destructor and the atexit() callback run from the exit table after main.
    ("cxx", ["FERRUM-SDK-CXX ctor attribute", "FERRUM-SDK-CXX ctor init",
             "FERRUM-SDK-CXX shape triangle sides=3",
             "FERRUM-SDK-CXX OK", "FERRUM-SDK-CXX atexit",
             "FERRUM-SDK-CXX dtor init"]),
    ("tls", ["FERRUM-SDK-TLS init ok", "FERRUM-SDK-TLS OK"]),
    ("rust", ["FERRUM-SDK-RUST hello", "FERRUM-SDK-RUST alloc ok",
              "FERRUM-SDK-RUST file ok", "FERRUM-SDK-RUST OK"]),
    ("rust-tls", ["FERRUM-SDK-RUSTTLS init ok", "FERRUM-SDK-RUSTTLS OK"]),
    ("abitest", ["FERRUM-SDK-ABI argc=1", "FERRUM-SDK-ABI OK"]),
    ("alloctest", ["ALLOC OK"]),
]

# The C++ sample registers `__attribute__((constructor))` too, so both
# constructor lines must appear before the OK line.
EXTRA_ORDER = [
    ("cxx", "FERRUM-SDK-CXX ctor attribute", "FERRUM-SDK-CXX OK"),
]


class Fail(Exception):
    pass


class Serial:
    def __init__(self, sock):
        self.sock = sock
        self.sock.setblocking(False)
        self.buf = b""
        self.all = bytearray()

    def read_until(self, needle: bytes, timeout: float) -> bytes:
        end = time.time() + timeout
        while time.time() < end:
            idx = self.buf.find(needle)
            if idx >= 0:
                out = self.buf[: idx + len(needle)]
                self.buf = self.buf[idx + len(needle):]
                self.all += out
                return out
            r, _, _ = select.select([self.sock], [], [], 0.2)
            if r:
                chunk = self.sock.recv(65536)
                if not chunk:
                    break
                self.buf += chunk
        out = self.buf
        self.buf = b""
        self.all += out
        return out

    def send(self, text: str) -> None:
        self.sock.sendall(text.encode() + b"\n")


def connect_unix(path: str, timeout: float) -> socket.socket:
    end = time.time() + timeout
    while time.time() < end:
        try:
            s = socket.socket(socket.AF_UNIX)
            s.connect(path)
            return s
        except OSError:
            time.sleep(0.05)
    raise Fail(f"unix socket did not appear: {path}")


def need(path: str) -> None:
    if not os.path.exists(path):
        raise Fail(f"missing build artifact {path}; run `make`")


def build_image(work: str, mode: str) -> str:
    for path in (FS_BASE, KERNEL, STAGE1, STAGE2, ESP):
        need(path)
    hostfs = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
    if not os.path.exists(hostfs):
        env = dict(os.environ)
        env["PATH"] = env.get("HOME", "/root") + "/.cargo/bin:" + env.get("PATH", "")
        subprocess.run(["cargo", "build", "--release"], check=True,
                       cwd=os.path.join(ROOT, "hostfs"), env=env,
                       stdout=subprocess.DEVNULL)
    fs = os.path.join(work, "ferrumfs.img")
    shutil.copyfile(FS_BASE, fs)
    args = [hostfs, "--image", fs]
    for name, _markers in PROGRAMS:
        src = os.path.join(SDK_BUILD, name)
        if not os.path.exists(src):
            raise Fail(f"missing SDK program {src}; run `make test-sdk`")
        args += ["--put", src, f"/bin/{name}"]
        if name == "abitest":
            pass

    # Negative control: a native binary that issues a Linux syscall number.
    # The SDK guard intentionally rejects it, so it is built with
    # --no-validate and is never packed by `make sdk`.
    bad = os.path.join(work, "badabi")
    env = dict(os.environ)
    env["PATH"] = env.get("HOME", "/root") + "/.cargo/bin:" + env.get("PATH", "")
    proc = subprocess.run(
        [os.path.join(ROOT, "tools", "ferrum-sdk", "ferrum-cc"),
         os.path.join(ROOT, "tests", "sdk", "badabi.c"),
         "-o", bad, "--no-validate"],
        stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, env=env)
    if proc.returncode != 0:
        raise Fail(f"negative-control build failed:\n{proc.stdout}{proc.stderr}")
    args += ["--put", bad, "/bin/badabi"]

    subprocess.run(args, check=True, stdout=subprocess.DEVNULL)

    disk = os.path.join(work, "disk.img")
    subprocess.run(
        [sys.executable, os.path.join(ROOT, "tools", "mkdisk.py"),
         "--stage1", STAGE1, "--stage2", STAGE2, "--kernel", KERNEL,
         "--efi", ESP, "--fs", fs, "--out", disk],
        check=True, stdout=subprocess.DEVNULL,
    )
    subprocess.run(
        [sys.executable, os.path.join(ROOT, "tests", "net", "fix_layout.py"),
         "--image", disk, "--kernel", KERNEL, "--esp", ESP, "--size-mb", "512"],
        check=True, stdout=subprocess.DEVNULL,
    )
    return disk


class Session:
    def __init__(self, image: str, mode: str, work: str):
        self.dir = tempfile.mkdtemp(prefix=f"ferrum-sdk-{mode}-", dir=work)
        self.serial_path = os.path.join(self.dir, "serial.sock")
        self.image = image
        self.mode = mode
        self.proc = None
        self.serial = None
        self.vars = None

    def start(self) -> None:
        cmd = [
            QEMU, "-M", "q35", "-cpu", "max", "-m", "1024",
            "-smp", "1", "-display", "none", "-no-reboot",
            "-vga", "std",
            "-serial", f"unix:{self.serial_path},server=on,wait=on",
            "-nic", "none",
        ]
        if self.mode == "uefi":
            for fw in (OVMF_CODE, OVMF_VARS):
                if not os.path.exists(fw):
                    raise Fail(f"OVMF firmware missing: {fw}")
            self.vars = os.path.join(self.dir, "OVMF_VARS.4m.fd")
            shutil.copyfile(OVMF_VARS, self.vars)
            cmd += [
                "-drive", f"if=pflash,format=raw,readonly=on,file={OVMF_CODE}",
                "-drive", f"if=pflash,format=raw,file={self.vars}",
            ]
        cmd += ["-drive", f"file={self.image},format=raw,if=ide"]
        env = dict(os.environ)
        env.setdefault("QEMU_SLOTS", "1")
        env.setdefault("QEMU_SLOT_DIR", os.path.join(self.dir, "slots"))
        env.setdefault("TEST_TMPDIR", self.dir)
        self.proc = subprocess.Popen(cmd, stdout=subprocess.DEVNULL,
                                     stderr=subprocess.DEVNULL, env=env)
        self.serial = Serial(connect_unix(self.serial_path, 60))

    def stop(self) -> None:
        if self.proc and self.proc.poll() is None:
            self.proc.terminate()
            try:
                self.proc.wait(10)
            except subprocess.TimeoutExpired:
                self.proc.kill()
        shutil.rmtree(self.dir, ignore_errors=True)


def run_mode(mode: str, work: str, timeout: float) -> tuple[bool, str, bytes]:
    image = build_image(work, mode)
    s = Session(image, mode, work)
    transcript = bytearray()
    try:
        s.start()
        boot = s.serial.read_until(PROMPT, 300)
        transcript += boot
        if b"FerrumOS" not in boot:
            return False, f"{mode}: kernel did not boot", bytes(transcript)
        for name, markers in PROGRAMS:
            cmd = f"run /disk/bin/{name}"
            s.serial.send(cmd)
            out = s.serial.read_until(PROMPT, timeout)
            transcript += out
            text = out.decode("utf-8", "replace")
            if "run: error" in text:
                return False, f"{mode}: {cmd}: {text.strip()[-400:]}", bytes(transcript)
            if not re.search(r"run: pid \d+ exited \(0\)", text):
                return False, (f"{mode}: {cmd}: non-zero exit\n"
                               f"{text[-800:]}"), bytes(transcript)
            missing = [m for m in markers if m not in text]
            if missing:
                return False, (f"{mode}: {cmd}: missing {missing}\n"
                               f"{text[-1200:]}"), bytes(transcript)
            for prog, first, second in EXTRA_ORDER:
                if prog != name:
                    continue
                if not (text.find(first) >= 0 and
                        text.find(first) < text.find(second)):
                    return False, (f"{mode}: {cmd}: {first!r} did not run before "
                                   f"{second!r}"), bytes(transcript)
        health = transcript.decode("utf-8", "replace")
        for bad in ("PANIC", "panic:", "[user fault]", "linux: fault"):
            if bad in health:
                return False, f"{mode}: kernel fault marker {bad!r}", bytes(transcript)

        # Negative control: a native task that issues Linux syscall 231
        # (exit_group) must get ENOSYS from the native dispatcher.  This proves
        # the ABI gate the SDK relies on from the *guest* side.
        s.serial.send("run /disk/bin/badabi")
        out = s.serial.read_until(PROMPT, timeout)
        transcript += out
        text = out.decode("utf-8", "replace")
        if "FERRUM-SDK-NEG linux number refused (ENOSYS)" not in text:
            return False, (f"{mode}: negative control did not observe ENOSYS for "
                           f"a Linux syscall number\n{text[-900:]}"), bytes(transcript)
        if not re.search(r"run: pid \d+ exited \(0\)", text):
            return False, f"{mode}: negative control exited non-zero\n{text[-600:]}", bytes(transcript)
        s.serial.send("shutdown")
        s.serial.read_until(b"", 20)
        return True, (f"{mode}: PASS ({len(PROGRAMS)} programs + Linux-number "
                        f"negative control, native ABI)"), bytes(transcript)
    finally:
        s.stop()


def main(argv: list[str]) -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--mode", choices=("bios", "uefi", "both"), default="both")
    ap.add_argument("--timeout", type=float, default=240.0,
                    help="per-command serial timeout (seconds)")
    ap.add_argument("--keep", action="store_true")
    args = ap.parse_args(argv[1:])

    modes = ["bios", "uefi"] if args.mode == "both" else [args.mode]
    work = tempfile.mkdtemp(prefix="ferrum-sdk-", dir=os.environ.get("TEST_TMPDIR", "/dev/shm"))
    failures = 0
    try:
        for mode in modes:
            t0 = time.time()
            try:
                passed, msg, transcript = run_mode(mode, work, args.timeout)
            except Fail as exc:
                passed, msg, transcript = False, f"{mode}: {exc}", b""
            log = os.path.join(ROOT, "build", f"sdk-guest-{mode}.log")
            with open(log, "wb") as fh:
                fh.write(transcript)
            print(("PASS " if passed else "FAIL ") + msg)
            print(f"  log: {log}  ({time.time() - t0:.1f}s)")
            if not passed:
                failures += 1
    finally:
        if not args.keep:
            shutil.rmtree(work, ignore_errors=True)
    if failures:
        print(f"SDK-GUEST: FAIL ({failures} firmware target(s))")
        return 1
    print(f"SDK-GUEST: PASS ({len(modes)} firmware target(s))")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
