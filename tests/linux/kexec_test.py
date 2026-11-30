#!/usr/bin/env python3
"""Real kexec + lookup_dcookie gate on FerrumOS (BIOS, QEMU TCG).

The shell registers a dentry cookie, the test renames the path, and a static
glibc probe proves lookup_dcookie resolves the current name.  The same probe
then loads the *stripped build/kernel ELF* through both kexec_load (one
ELF-bearing segment) and kexec_file_load and calls
reboot(LINUX_REBOOT_CMD_KEXEC).  The serial log must show a second FerrumOS
kernel banner, a second `boot complete`, four re-brought-up CPUs and a working
shell, then a clean ACPI shutdown.

Usage: python3 tests/linux/kexec_test.py
"""
from __future__ import annotations

import os
import re
import shutil
import subprocess
import sys
import tempfile
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from abi_test import Qemu, build_hostfs  # noqa: E402
from procsys_gate import BIOS, FS_BASE, KERNEL, STAGE1, STAGE2, make_disk  # noqa: E402

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
BUILD = os.path.join(ROOT, "build")
KERNEL_ELF = os.path.join(
    ROOT, "kernel", "target", "x86_64-unknown-none", "release", "ferrum-kernel"
)

PROMPT = rb"ferrum:/# "
FAIL_MARKERS = (b"KEXEC-PROBE-FAILED", b"KEXEC-PROBE-FAIL ", b"PANIC",
                b"EXCEPTION", b"triple fault")


def main() -> int:
    for path in (BIOS, FS_BASE, KERNEL, STAGE1, STAGE2, KERNEL_ELF):
        if not os.path.exists(path):
            print(f"missing {path}; run make all")
            return 2
    if shutil.which("gcc") is None:
        print("gcc not found")
        return 2
    if shutil.which("objcopy") is None:
        print("objcopy not found")
        return 2

    work = tempfile.mkdtemp(prefix="ferrum-kexec-",
                            dir=os.environ.get("TEST_TMPDIR") or None)
    transcript: list[bytes] = []
    failures: list[str] = []
    q = None

    def emit(title: str, out: bytes) -> None:
        transcript.append(title.encode() + out)
        # Stream the serial transcript: a hung handover otherwise only shows
        # "<TIMEOUT>" with no clue which loader or quirk stopped it.
        sys.stdout.write(title + "\n")
        sys.stdout.write(out.decode("utf-8", "replace"))
        sys.stdout.write("\n")
        sys.stdout.flush()

    def summarize() -> int:
        if failures:
            for f in failures:
                print("KEXEC-GATE-FAIL:", f)
            return 1
        print("KEXEC-GATE-PASS")
        return 0

    try:
        fs = os.path.join(work, "ffs2.img")
        shutil.copyfile(FS_BASE, fs)

        probe = os.path.join(work, "kexec-probe")
        subprocess.run(
            ["gcc", "-static", "-O2", "-no-pie",
             os.path.join(ROOT, "tests", "linux", "kexec_probe.c"),
             "-o", probe],
            check=True,
        )
        # The shipped ELF carries debug sections; the loader only needs the
        # PT_LOAD payload, so strip it.  This also proves the image parser does
        # not depend on section headers.
        image = os.path.join(work, "ferrum-kernel.elf")
        subprocess.run(["objcopy", "--strip-all", KERNEL_ELF, image],
                       check=True)

        hostfs = build_hostfs()
        subprocess.run([hostfs, "--image", fs, "--put", probe, "/bin/kexec-probe"],
                       check=True, stdout=subprocess.DEVNULL)
        subprocess.run([hostfs, "--image", fs, "--put", image, "/bin/ferrum-kernel"],
                       check=True, stdout=subprocess.DEVNULL)

        disk = os.path.join(work, "disk.img")
        make_disk(fs, disk, False)

        q = Qemu(disk, extra_args=["-smp", "4"])
        q.start()
        boot = q.read_until(PROMPT, 1200)
        emit("### boot", boot)
        if b"FerrumOS" not in boot or b"boot complete" not in boot:
            failures.append("first boot did not complete")
        if boot.count(b"FerrumOS kernel 0.1") != 1:
            failures.append("first boot banner count is not 1")

        def command(text: str, timeout: float = 600.0) -> bytes:
            q.send(text)
            out = q.read_until(PROMPT, timeout)
            emit(f"### {text}", out)
            return out

        command("touch /disk/dcookie-a", 180)
        out = command("dcookie add /disk/dcookie-a", 180)
        m = re.search(rb"dcookie: cookie (\d+) path /disk/dcookie-a", out)
        if not m:
            failures.append("dcookie add did not print a cookie")
            return summarize()
        cookie = m.group(1).decode()
        command("mv /disk/dcookie-a /disk/dcookie-b", 180)

        # This command does not return: the probe arms the image and calls
        # reboot(KEXEC).  The next prompt is the new kernel's shell.
        out = command(f"linux /disk/bin/kexec-probe {cookie} /disk/dcookie-b", 600)
        loaded = b"KEXEC-PROBE-REBOOTING" in out
        if b"KEXEC-PROBE-OK" not in out:
            failures.append("probe did not report KEXEC-PROBE-OK")
        if not loaded:
            failures.append("probe did not report the reboot request")
        if out.count(b"FerrumOS kernel 0.1") != 1:
            failures.append("second boot banner count is not 1")
        if b"boot complete" not in out:
            failures.append("second boot did not complete")
        if b"4 CPU(s) online" not in out:
            failures.append("second boot did not re-bring-up four CPUs")
        for marker in FAIL_MARKERS:
            if marker in out:
                failures.append(f"failure marker {marker!r} present")
        if failures:
            return summarize()

        out = command("uname", 180)
        if b"FerrumOS" not in out:
            failures.append("second shell did not answer uname")

        q.send("shutdown")
        try:
            q.proc.wait(120)
        except subprocess.TimeoutExpired:
            failures.append("guest did not power off after shutdown")
        emit("### shutdown", b"")
    finally:
        if q is not None:
            q.stop()
        shutil.rmtree(work, ignore_errors=True)

    if failures:
        for f in failures:
            print("KEXEC-GATE-FAIL:", f)
        return 1
    print("KEXEC-GATE-PASS")
    return 0


if __name__ == "__main__":
    sys.exit(main())
