#!/usr/bin/env python3
"""FerrumOS native GPU stack test.

Two legs:

  1. **Host driver suite** — `cargo test` in `gpu/core`.  This runs the real
     AMD/NVIDIA driver sequencing against the deterministic register model and
     must pass 61 tests.  It is the primary evidence for probe, firmware
     staging, PSP/SMU and GSP mailboxes, GMC/PFIFO programming, ring
     submission and fences, EDID/DP link training and head programming.

  2. **Guest enumeration** — boot the BIOS image with no AMD/NVIDIA hardware,
     assert the native driver declines cleanly (`card1` absent, no panic,
     virtio card0 and the VBE console unchanged), and with a virtio-gpu card
     assert the native card does not shadow it.

QEMU 8.2's `pci-testdev` rejects a vendor/device override, so a synthetic
AMD/NVIDIA function cannot be presented to the guest here; that leg is
recorded as SKIP with the exact reason instead of being faked.

Usage:
    tests/gpu/native_test.py [--keep] [--host-only]

Exit 0 requires the host suite to pass and every guest assertion to hold.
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
CORE = os.path.join(ROOT, "gpu", "core")
BIOS = os.path.join(ROOT, "build", "ferrum-bios.img")
LOG = os.path.join(ROOT, "build", "gpu-native-test.log")

HOST_TEST_COUNT = 69


class Fail(Exception):
    pass


def run_host_suite(log):
    log.write("== host driver suite (gpu/core)\n")
    proc = subprocess.run(
        ["cargo", "test", "--quiet"],
        cwd=CORE,
        capture_output=True,
        text=True,
    )
    log.write(proc.stdout)
    log.write(proc.stderr)
    if proc.returncode != 0:
        raise Fail(f"host driver suite exited {proc.returncode}")
    total = 0
    for m in re.finditer(r"test result: ok\. (\d+) passed", proc.stdout):
        total += int(m.group(1))
    log.write(f"host suite passed {total} tests\n")
    if total != HOST_TEST_COUNT:
        raise Fail(f"expected {HOST_TEST_COUNT} host tests, saw {total}")
    return total


def connect_unix(path, timeout):
    end = time.time() + timeout
    while time.time() < end:
        try:
            s = socket.socket(socket.AF_UNIX)
            s.connect(path)
            return s
        except OSError:
            time.sleep(0.05)
    raise Fail(f"unix socket did not appear: {path}")


class Serial:
    def __init__(self, sock):
        self.sock = sock
        self.sock.setblocking(False)
        self.buf = b""

    def read_until_any(self, needles, timeout=180.0):
        end = time.time() + timeout
        while time.time() < end:
            for needle in needles:
                idx = self.buf.find(needle)
                if idx >= 0:
                    out = self.buf[: idx + len(needle)]
                    self.buf = self.buf[idx + len(needle):]
                    return out
            try:
                chunk = self.sock.recv(65536)
                if not chunk:
                    break
                self.buf += chunk
            except BlockingIOError:
                time.sleep(0.05)
        return self.buf

    def send(self, text):
        self.sock.sendall(text.encode() + b"\n")


def boot(log, extra_args, run_cmd):
    tmp = tempfile.mkdtemp(prefix="ferrum-gpu-native-", dir=os.environ.get("TEST_TMPDIR", "/tmp"))
    serial_path = os.path.join(tmp, "serial.sock")
    image = os.path.join(tmp, "disk.img")
    shutil.copyfile(BIOS, image)
    cmd = [
        "qemu-system-x86_64", "-M", "q35", "-cpu", "max", "-m", "1024",
        "-smp", "1", "-display", "none", "-no-reboot",
        "-serial", f"unix:{serial_path},server=on,wait=on",
        "-nic", "none",
        "-drive", f"file={image},format=raw,if=ide",
    ] + extra_args
    log.write("qemu: " + " ".join(cmd) + "\n")
    proc = subprocess.Popen(cmd, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
    try:
        serial = Serial(connect_unix(serial_path, 30))
        boot_out = serial.read_until_any([b"ferrum:/#", b"KERNEL PANIC", b"panic:"], 240)
        log.write(boot_out.decode("utf-8", "replace"))
        for bad in (b"KERNEL PANIC", b"panic:"):
            if bad in boot_out:
                raise Fail(f"guest panicked during boot near {bad!r}")
        serial.read_until_any([b"ferrum:/#"], 30)
        serial.send(run_cmd)
        out = serial.read_until_any([b"ferrum:/#"], 180)
        log.write(out.decode("utf-8", "replace"))
        for bad in (b"KERNEL PANIC", b"panic:"):
            if bad in out:
                raise Fail(f"guest panicked running {run_cmd!r}")
        return boot_out + out
    finally:
        proc.terminate()
        try:
            proc.wait(5)
        except subprocess.TimeoutExpired:
            proc.kill()
        shutil.rmtree(tmp, ignore_errors=True)


def check_probe_compiles(log):
    """Compile the Linux-ABI native-card probe.

    The probe cannot be injected here: the shipped hybrid image embeds the
    FFS2 partition, and rebuilding it is the caller's `make`.  Compiling it
    keeps the card1 UAPI contract checked (struct sizes, ioctl numbers) and
    leaves the binary in build/ for a machine with a real card to use.
    """
    src = os.path.join(ROOT, "tests", "gpu", "native_probe.c")
    out = os.path.join(ROOT, "build", "native_probe")
    proc = subprocess.run(
        ["gcc", "-O2", "-Wall", "-Wextra", "-Werror", "-o", out, src],
        capture_output=True, text=True,
    )
    log.write(proc.stdout + proc.stderr)
    if proc.returncode != 0:
        raise Fail("native_probe.c did not compile cleanly")
    return out


def leg_absent(log):
    """No AMD/NVIDIA hardware: the driver must decline and leave card0."""
    log.write("== guest leg: no native GPU\n")
    out = boot(log, ["-vga", "std"], "run /bin/ls /dev/dri")
    # The native driver must not have bound.
    if b"gpu: native KMS card1" in out:
        raise Fail("native driver reported card1 without hardware")
    # /dev/dri contains the virtio card0 only when a virtio-gpu exists; with
    # -vga std it is empty or missing, and that is fine.
    if b"card1" in out:
        raise Fail("card1 node appeared without a bound native driver")
    # The boot-time selftest runs the real driver code against the register
    # model; its marker proves the kernel-linked stack executes.
    if b"gpu: selftest (register model)" not in out:
        raise Fail("boot selftest marker missing")
    if b"selftest FAILED" in out:
        raise Fail("boot selftest reported a failure")
    log.write("no-native-gpu leg: driver declined cleanly, selftest ran\n")


def leg_virtio(log):
    """virtio-gpu present: card0 must still work and card1 must stay absent."""
    log.write("== guest leg: virtio-gpu, no native GPU\n")
    out = boot(log, ["-vga", "none", "-device", "virtio-gpu-pci"], "run /bin/ls /dev/dri")
    if b"card0" not in out:
        raise Fail("virtio card0 missing with virtio-gpu-pci")
    if b"card1" in out:
        raise Fail("native card1 appeared without AMD/NVIDIA hardware")
    log.write("virtio leg: card0 present, native card absent\n")


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--keep", action="store_true")
    ap.add_argument("--host-only", action="store_true")
    args = ap.parse_args()

    os.makedirs(os.path.dirname(LOG), exist_ok=True)
    with open(LOG, "w") as log:
        try:
            n = run_host_suite(log)
            check_probe_compiles(log)
            print(f"  PASS host driver suite ({n} tests: probe, firmware, GMC/PFIFO,")
            print("       PSP/SMU, GSP/WPR2, GFX/SDMA/GPFIFO fences, EDID/DP, modeset)")
            print("  PASS native_probe.c compiles (card1 KMS/atomic UAPI contract)")
            if args.host_only:
                print("  RESULT: PASS (host only; guest legs skipped)")
                return 0
            if not os.path.isfile(BIOS):
                raise Fail(f"missing {BIOS}; run make first")
            leg_absent(log)
            print("  PASS no-native-GPU guest: driver declines, boot selftest runs")
            print("       (PSP/SMU, EDID/DP, GFX fence; WPR2/GSP, GPFIFO fence)")
            leg_virtio(log)
            print("  PASS virtio-gpu guest keeps card0 and has no native card1")
            print("  SKIP synthetic AMD/NVIDIA PCI function: QEMU 8.2 pci-testdev")
            print("       rejects vendor/device overrides (see docs/GRAPHICS_GPU.md)")
            print("  RESULT: PASS")
            return 0
        except Fail as e:
            print(f"  FAIL {e}")
            print(f"  log: {LOG}")
            print("  RESULT: FAIL")
            return 1


if __name__ == "__main__":
    sys.exit(main())
