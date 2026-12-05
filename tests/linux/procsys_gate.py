#!/usr/bin/env python3
"""Focused /proc and /sys live-invariant gate on FerrumOS, BIOS and UEFI.

Builds the static glibc `procsys_gate.c` probe, injects it into a scratch
FFS2 image, rebuilds the hybrid disk and runs only that probe under QEMU TCG in
both firmware modes.  The full `abi_test.py` also runs it; this script is the
fast, isolated gate used while iterating on procfs/sysfs.

Usage: python3 tests/linux/procsys_gate.py [--mode bios|uefi|both]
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

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from abi_test import build_hostfs  # noqa: E402

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
BUILD = os.path.join(ROOT, "build")
BIOS = os.path.join(BUILD, "ferrum-bios.img")
FS_BASE = os.path.join(BUILD, "ffs2.img")
KERNEL = os.path.join(BUILD, "kernel.bin")
STAGE1 = os.path.join(BUILD, "stage1.bin")
STAGE2 = os.path.join(BUILD, "stage2.bin")
EFI = os.path.join(BUILD, "efi-fat.img")

MARKERS = (
    b"PROCSYS-DIRS-OK", b"PROCSYS-STATUS-OK", b"PROCSYS-STAT-OK",
    b"PROCSYS-STAT52-OK", b"PROCSYS-STATM-OK",
    b"PROCSYS-COMM-OK", b"PROCSYS-MAPS-OK", b"PROCSYS-MAPSPERM-OK",
    b"PROCSYS-SMAPS-OK",
    b"PROCSYS-LIMITS-OK", b"PROCSYS-FDINFO-OK", b"PROCSYS-FDFILE-OK",
    b"PROCSYS-MOUNTINFO-OK", b"PROCSYS-MOUNTMATCH-OK",
    b"PROCSYS-CGROUP-NS-OK",
    b"PROCSYS-MEMINFO-OK", b"PROCSYS-PROCSTAT-OK",
    b"PROCSYS-MISC-OK", b"PROCSYS-BLOCK-OK", b"PROCSYS-BLOCKQUEUE-OK",
    b"PROCSYS-SYSCPU-OK", b"PROCSYS-SYSPCI-OK",
    b"PROCSYS-SYSFS-OK", b"PROCSYS-PLATFORM-OK",
    b"PROCSYS-TASKEXTRA-OK",
    b"PROCSYS-IRQ-OK", b"PROCSYS-SYSCTL-OK", b"PROCSYS-SYSCTL-WRITE-OK",
    b"PROCSYS-SYSEXTRA-OK", b"PROCSYS-TASKFILES-OK",
    b"PROCSYS-SCHEDSTAT-OK", b"PROCSYS-CPUSET-OK",
    b"PROCSYS-SOCKINODE-OK", b"PROCSYS-ASLR-OK",
    b"PROCSYS-SYSCLASSES-OK",
    b"PROCSYS-NETTABLES-OK", b"PROCSYS-PIDNET-OK", b"PROCSYS-SOCKSTAT-OK",
    b"PROCSYS-FFS2SYS-OK", b"PROCSYS-SNMP-OK", b"PROCSYS-CGROUP2-OK",
    b"PROCSYS-THP-OK", b"PROCSYS-BLOCKQEXT-OK", b"PROCSYS-STATTTY-OK",
    b"PROCSYS-NEGATIVE-OK", b"PROCSYS-OK",
)


class Qemu:
    """Minimal serial harness for both firmware modes."""

    def __init__(self, image: str, uefi: bool, extra_drives=(), acpitable=None):
        self.dir = tempfile.mkdtemp(prefix="ferrum-procsys-")
        self.sock = os.path.join(self.dir, "serial.sock")
        self.image = image
        self.uefi = uefi
        self.extra_drives = list(extra_drives)
        self.acpitable = acpitable
        self.proc = None
        self.ser = None
        self.buf = b""

    def start(self):
        cmd = [
            "qemu-system-x86_64", "-M", "q35" if self.uefi else "pc",
            "-cpu", "max", "-m", "1024",
            # The socket tables need a ready AF_INET stack.  Use the e1000
            # path the network suite validates; loopback-only mode makes
            # socket(2) return ENETDOWN in this kernel.
            "-nic", "user,model=e1000",
            "-display", "none",
            "-no-reboot",
            "-serial", f"unix:{self.sock},server=on,wait=on",
        ]
        if self.acpitable:
            cmd += ["-acpitable", f"file={self.acpitable}"]
        if self.uefi:
            ovmf_code = "/usr/share/edk2/x64/OVMF_CODE.4m.fd"
            ovmf_vars = "/usr/share/edk2/x64/OVMF_VARS.4m.fd"
            vars_copy = os.path.join(self.dir, "OVMF_VARS.fd")
            shutil.copyfile(ovmf_vars, vars_copy)
            cmd += [
                "-drive", f"if=pflash,format=raw,unit=0,readonly=on,"
                          f"file={ovmf_code}",
                "-drive", f"if=pflash,format=raw,unit=1,file={vars_copy}",
            ]
        cmd += [
            "-drive", f"file={self.image},format=raw,if=ide,index=0",
            "-audiodev", "none,id=snd0",
            "-device", "intel-hda",
            "-device", "hda-duplex,audiodev=snd0",
            "-device", "qemu-xhci,id=xhci",
            "-device", "usb-kbd,bus=xhci.0",
        ]
        for index, path in self.extra_drives:
            cmd += ["-drive", f"file={path},format=raw,if=ide,index={index}"]
        self.proc = subprocess.Popen(
            cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        deadline = time.time() + 300
        while time.time() < deadline:
            try:
                s = socket.socket(socket.AF_UNIX)
                s.connect(self.sock)
                s.settimeout(0.05)
                self.ser = s
                return
            except OSError:
                time.sleep(0.05)
        self.stop()
        raise RuntimeError("QEMU serial socket did not appear")

    def read_until(self, pattern, timeout=2400):
        buf = self.buf
        self.buf = b""
        end = time.time() + timeout
        while time.time() < end:
            if self.proc.poll() is not None:
                break
            try:
                d = self.ser.recv(65536)
            except socket.timeout:
                d = b""
            if d:
                buf += d
            if re.search(pattern, buf):
                return buf
        return buf

    def send(self, text: str):
        time.sleep(0.3)
        self.ser.sendall(text.encode() + b"\r")

    def stop(self):
        if self.proc and self.proc.poll() is None:
            self.proc.terminate()
            try:
                self.proc.wait(5)
            except subprocess.TimeoutExpired:
                self.proc.kill()


def make_disk(fs: str, out: str, uefi: bool) -> None:
    cmd = [
        sys.executable, os.path.join(ROOT, "tools", "mkdisk.py"),
        "--stage1", STAGE1, "--stage2", STAGE2, "--kernel", KERNEL,
    ]
    if uefi:
        cmd += ["--efi", EFI]
    cmd += ["--fs", fs, "--out", out]
    subprocess.run(cmd, check=True, stdout=subprocess.DEVNULL)


def run_mode(mode: str, probes: dict[str, str], transcript: list[bytes],
             failures: list[str], acpitable: str | None = None) -> None:
    work = tempfile.mkdtemp(prefix=f"ferrum-procsys-{mode}-",
                            dir=os.environ.get("TEST_TMPDIR") or None)
    try:
        fs = os.path.join(work, "ffs2.img")
        shutil.copyfile(FS_BASE, fs)
        hostfs = build_hostfs()
        for host, guest in probes.items():
            subprocess.run([hostfs, "--image", fs, "--put", host, guest],
                           check=True, stdout=subprocess.DEVNULL)
        disk = os.path.join(work, "disk.img")
        make_disk(fs, disk, mode == "uefi")

        q = Qemu(disk, uefi=(mode == "uefi"), acpitable=acpitable)
        try:
            q.start()
            boot = q.read_until(rb"ferrum:/# ", 2400)
            transcript.append(f"### {mode} boot\n".encode() + boot)
            if b"FerrumOS" not in boot:
                failures.append(f"{mode}: kernel did not boot")
                return

            commands = (
                ("linux /disk/bin/procsysgate", b"PROCSYS-OK",
                 (b"PROCSYS-FAIL", b"PROCSYS-FAILED"), MARKERS),
                ("linux /disk/bin/numa-probe", b"NUMA-OK",
                 (b"NUMA-FAIL", b"NUMA-MISMATCH", b"NUMA-FAILED"), ()),
                ("linux /disk/bin/mountapi-probe", b"MOUNTAPI-OK",
                 (b"MOUNTAPI-FAIL", b"MOUNTAPI-MISMATCH",
                  b"MOUNTAPI-FAILED"), ()),
                ("linux /disk/bin/enosys-probe", b"ENOSYS-OK",
                 (b"ENOSYS-FAIL", b"ENOSYS-FAILED"), ()),
            )
            if acpitable:
                commands = tuple(
                    (c, o, b, tuple(req) + (b"PROCSYS-THERMAL-OK",
                                            b"PROCSYS-BATTERY-OK")
                     if c.endswith("procsysgate") else req)
                    for (c, o, b, req) in commands)
            for cmd, ok, bad, required in commands:
                q.send(cmd)
                out = q.read_until(rb"ferrum:/# ", 1200)
                transcript.append(f"### {mode} {cmd}\n".encode() + out)
                for marker in required:
                    if marker not in out:
                        failures.append(
                            f"{mode} {cmd}: missing {marker.decode()}; got:\n"
                            + out.decode("utf-8", "replace")[-4000:])
                if cmd.endswith("procsysgate"):
                    for group in ((b"PROCSYS-SYSINPUT-OK", b"PROCSYS-SYSINPUT-SKIP"),
                                  (b"PROCSYS-SYSSOUND-OK", b"PROCSYS-SYSSOUND-SKIP"),
                                  (b"PROCSYS-SYSUSB-OK", b"PROCSYS-SYSUSB-SKIP")):
                        if not any(marker in out for marker in group):
                            failures.append(
                                f"{mode} {cmd}: "
                                f"{group[0].decode()}/{group[1].decode()} missing")
                if ok not in out:
                    failures.append(
                        f"{mode} {cmd}: {ok.decode()} missing; got:\n"
                        + out.decode("utf-8", "replace")[-3000:])
                for marker in bad:
                    if marker in out:
                        failures.append(
                            f"{mode} {cmd}: {marker.decode()} present; got:\n"
                            + out.decode("utf-8", "replace")[-3000:])
                if not re.search(rb"linux: pid \d+ exited \(0\)", out):
                    failures.append(f"{mode} {cmd}: did not exit 0")
        finally:
            q.stop()
    finally:
        shutil.rmtree(work, ignore_errors=True)


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--mode", choices=("bios", "uefi", "both"), default="both")
    ap.add_argument("--acpitable", default=None,
                    help="inject an ACPI table (e.g. the platform thermal/"
                         "battery SSDT) so the thermal/battery attributes exist")
    args = ap.parse_args()
    for path in (BIOS, FS_BASE, KERNEL, STAGE1, STAGE2):
        if not os.path.exists(path):
            print(f"missing {path}; run make all")
            return 2
    if args.mode in ("uefi", "both") and not os.path.exists(EFI):
        print(f"missing {EFI}; run make all")
        return 2
    if shutil.which("gcc") is None:
        print("gcc not found")
        return 2

    work = tempfile.mkdtemp(prefix="ferrum-procsys-build-",
                            dir=os.environ.get("TEST_TMPDIR") or None)
    failures: list[str] = []
    transcript: list[bytes] = []
    try:
        probes: dict[str, str] = {}
        for src, name in (
            ("procsys_gate.c", "procsysgate"),
            ("numa_probe.c", "numa-probe"),
            ("mountapi_probe.c", "mountapi-probe"),
            ("enosys_probe.c", "enosys-probe"),
        ):
            exe = os.path.join(work, name)
            subprocess.run(
                ["gcc", "-static", "-O2", "-no-pie",
                 os.path.join(ROOT, "tests", "linux", src), "-o", exe],
                check=True,
            )
            probes[exe] = "/bin/" + name

        modes = ("bios", "uefi") if args.mode == "both" else (args.mode,)
        # The image build is shared; run each firmware mode on its own copy.
        for mode in modes:
            run_mode(mode, probes, transcript, failures, args.acpitable)
    finally:
        shutil.rmtree(work, ignore_errors=True)

    print("".join(t.decode("utf-8", "replace") for t in transcript))
    if failures:
        for f in failures:
            print("PROCSYS-GATE-FAIL:", f)
        return 1
    print("PROCSYS-GATE-PASS")
    return 0


if __name__ == "__main__":
    sys.exit(main())
