#!/usr/bin/env python3
"""Fast focused D-Bus selftest runner (BIOS only, no UEFI).

Injects the native broker/CLI/selftest/test-service into a scratch copy of
build/ffs2.img, boots one QEMU, starts the broker and runs the protocol
selftest.  Used while iterating on the broker; the full gates are
`make test-dbus`, `make test-dbus-full`, `make test-dbus-services`,
`make test-dbus-desktop` and `make test-dbus-glib`.

Usage: tests/dbus/dbus_selftest_quick.py [--keep] [--tag NAME]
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
BUILD = os.path.join(ROOT, "build")
BIOS = os.path.join(BUILD, "ferrum-bios.img")
FS_BASE = os.path.join(BUILD, "ffs2.img")
KERNEL = os.path.join(BUILD, "kernel.bin")
STAGE1 = os.path.join(BUILD, "stage1.bin")
STAGE2 = os.path.join(BUILD, "stage2.bin")
HOSTFS = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
DISKBIN = os.path.join(BUILD, "diskbin")

ADDR = "/test/quick_bus"


class Fail(Exception):
    pass


def fail(msg):
    raise Fail(msg)


def connect_unix(path, timeout):
    end = time.time() + timeout
    while time.time() < end:
        try:
            s = socket.socket(socket.AF_UNIX)
            s.connect(path)
            return s
        except OSError:
            time.sleep(0.05)
    fail(f"serial socket did not appear: {path}")


class Serial:
    def __init__(self, sock):
        self.sock = sock
        self.sock.setblocking(False)
        self.buf = b""
        self.all = bytearray()

    def read_until(self, needle, timeout=120.0):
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

    def send(self, text):
        self.sock.sendall(text.encode() + b"\n")


def put(image, src, guest):
    r = subprocess.run([HOSTFS, "--image", image, "--put", src, guest],
                       capture_output=True, text=True)
    if r.returncode != 0:
        fail(f"hostfs put {guest}: {r.stdout}{r.stderr}")


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--keep", action="store_true")
    ap.add_argument("--tag", default="quick")
    args = ap.parse_args()
    for p in (BIOS, FS_BASE, KERNEL, STAGE1, STAGE2, HOSTFS):
        if not os.path.exists(p):
            print(f"missing {p}; run `make` and `make hostfs`", file=sys.stderr)
            return 1
    work = tempfile.mkdtemp(prefix=f"ferrum-dbus-{args.tag}-")
    s = None
    proc = None
    try:
        fs = os.path.join(work, "fs.img")
        shutil.copyfile(FS_BASE, fs)
        for name in ("dbusd", "dbus", "dbus-selftest", "dbus-test-service"):
            put(fs, os.path.join(DISKBIN, name), f"/bin/{name}")
        disk = os.path.join(work, "disk.img")
        r = subprocess.run([sys.executable, os.path.join(ROOT, "tools", "mkdisk.py"),
                            "--stage1", STAGE1, "--stage2", STAGE2,
                            "--kernel", KERNEL, "--fs", fs, "--out", disk],
                           capture_output=True, text=True)
        if r.returncode != 0:
            fail("mkdisk failed:\n" + r.stdout + r.stderr)
        sock = os.path.join(work, "serial.sock")
        env = dict(os.environ)
        env["QEMU_SLOTS"] = "1"
        proc = subprocess.Popen([
            "qemu-system-x86_64", "-M", "q35", "-cpu", "max", "-m", "1536",
            "-smp", "1", "-display", "none", "-no-reboot",
            "-serial", f"unix:{sock},server=on,wait=on",
            "-nic", "user,model=e1000",
            "-drive", f"file={disk},format=raw,if=ide",
        ], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, env=env)
        s = Serial(connect_unix(sock, 60))
        boot = s.read_until(b"ferrum:/# ", 300)
        if b"FerrumOS" not in boot:
            fail(f"kernel did not boot: {boot[-1500:]!r}")
        print("  booted")
        s.send(f"spawn /disk/bin/dbusd --address {ADDR} --max-clients 16")
        out = s.read_until(b"DBUSD-READY", 120)
        if b"DBUSD-READY" not in out:
            fail(f"broker did not start: {out[-2500:]!r}")
        s.read_until(b"ferrum:/# ", 30)
        print("  broker ready")
        s.send(f"run /disk/bin/dbus-selftest --address {ADDR}")
        out = s.read_until(b"DBUS-SELFTEST: PASS", 900)
        if b"DBUS-SELFTEST: PASS" not in out:
            s.read_until(b"ferrum:/# ", 60)
            tail = bytes(s.all[-8000:])
            fail(f"selftest failed: {tail!r}")
        passes = re.findall(rb"DBUS-TEST-PASS ([a-z0-9-]+)", out)
        s.read_until(b"ferrum:/# ", 60)
        print(f"  PASS selftest ({len(passes)} checks)")
        s.send(f"run /disk/bin/dbus --address {ADDR} shutdown")
        out = s.read_until(b"DBUSD-EXIT", 120)
        if b"DBUSD-EXIT" not in out:
            fail(f"broker did not shut down: {out[-2000:]!r}")
        print("  PASS broker shutdown")
        allbytes = bytes(s.all)
        if b"kernel panic" in allbytes.lower():
            fail("kernel panic in transcript")
        print(f"  log: {os.path.join(BUILD, 'dbus-quick.log')}")
        with open(os.path.join(BUILD, "dbus-quick.log"), "wb") as f:
            f.write(allbytes)
        print("DBUS-QUICK: PASS")
        return 0
    except Fail as e:
        print(f"  FAIL {e}")
        if s is not None:
            with open(os.path.join(BUILD, "dbus-quick.log"), "wb") as f:
                f.write(bytes(s.all))
        print("DBUS-QUICK: FAIL")
        return 1
    finally:
        if proc is not None and proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(5)
            except subprocess.TimeoutExpired:
                proc.kill()
        if args.keep:
            print(f"  kept {work}")
        else:
            shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
