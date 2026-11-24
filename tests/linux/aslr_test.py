#!/usr/bin/env python3
"""Focused Linux-ABI ASLR M1 test for FerrumOS.

Builds three glibc probes (static ET_EXEC, dynamic ET_EXEC, dynamic PIE),
injects them into a copy of build/ffs2.img, boots the BIOS image under QEMU
TCG and runs each probe several times.  The probe itself proves layout
bounds and that personality(ADDR_NO_RANDOMIZE) survives execve; this script
proves that the stack, high mmap arena, PIE load base and ld.so base actually
vary across independent execs.

Usage:
    python3 tests/linux/aslr_test.py

Requires build/ferrum-bios.img, build/ffs2.img, build/kernel.bin, hostfs and
host gcc with glibc (the same inputs as make test-linux).  QEMU is the test
bench; this is TCG only.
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
FS_BASE = os.path.join(BUILD, "ffs2.img")
KERNEL = os.path.join(BUILD, "kernel.bin")
LOG = os.path.join(BUILD, "linux-aslr.log")
SOURCE = os.path.join(ROOT, "tests", "linux", "aslr_probe.c")

RUNS = 5

LOW_START = 0x00400000
LOW_END = 0x01000000
PIE_MAX = 0x00C00000
LD_BASE = 0x00E00000
LD_SPAN = 0x00100000
STACK_TOP = 0x00007FFFFFFFF000
STACK_SPAN = 0x40000000
HIGH_START = 0x0000400000000000
HIGH_END = 0x00007F0000000000

_ADDR = rb"(0x[0-9a-f]+|0)"
RUN_RE = re.compile(
    rb"ASLR-RUN stack=" + _ADDR + rb" mmap=" + _ADDR + rb" code=" + _ADDR +
    rb" pie=" + _ADDR + rb" ld=" + _ADDR)
FIXED_RE = re.compile(
    rb"ASLR-FIXED stack=" + _ADDR + rb" mmap=" + _ADDR + rb" code=" + _ADDR +
    rb" pie=" + _ADDR + rb" ld=" + _ADDR)


class Qemu:
    def __init__(self, image: str):
        self.dir = tempfile.mkdtemp(prefix="ferrum-aslr-")
        self.sock = os.path.join(self.dir, "serial.sock")
        self.image = image
        self.proc = None
        self.ser = None
        self.buf = b""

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
        raise RuntimeError("QEMU serial socket did not appear")

    def read_until(self, pattern, timeout=180.0):
        buf = self.buf
        self.buf = b""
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

    def send(self, text):
        # Echo-synchronised input: a starved TCG guest can drop a burst that
        # overruns the 16550 FIFO.  Wait for each byte's echo before the next.
        for ch in (text + "\n").encode():
            start = len(self.buf)
            self.ser.sendall(bytes([ch]))
            want = b"\n" if ch == 0x0a else bytes([ch])
            deadline = time.time() + 300.0
            seen = False
            while time.time() < deadline:
                try:
                    d = self.ser.recv(65536)
                except socket.timeout:
                    continue
                if d:
                    self.buf += d
                    if want in self.buf[start:]:
                        seen = True
                        break
            if not seen:
                raise RuntimeError(
                    f"serial echo timeout after {text!r} (byte {ch:#x})")
            if ch == 0x0a:
                # Drop everything through the echoed command newline.  A
                # delayed prompt from the previous command otherwise makes
                # the next read_until return before the new output arrives.
                nl = self.buf.find(b"\n", start)
                if nl >= 0:
                    self.buf = self.buf[nl + 1:]

    def stop(self):
        try:
            if self.proc and self.proc.poll() is None:
                self.proc.terminate()
                try:
                    self.proc.wait(5)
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


def compile_probes(work: str) -> dict:
    probes = {}
    common = ["gcc", "-O2", "-Wall", "-Wextra", SOURCE]
    static = os.path.join(work, "aslr-static")
    subprocess.run(common + ["-static", "-no-pie", "-DPROBE_STATIC", "-o", static],
                   check=True)
    staticpie = os.path.join(work, "aslr-staticpie")
    subprocess.run(common + ["-static-pie", "-DPROBE_STATIC_PIE", "-o", staticpie],
                   check=True)
    dyn = os.path.join(work, "aslr-dyn")
    subprocess.run(common + ["-no-pie", "-DPROBE_DYNAMIC", "-o", dyn], check=True)
    pie = os.path.join(work, "aslr-pie")
    subprocess.run(common + ["-fPIE", "-pie", "-DPROBE_DYNAMIC", "-DPROBE_PIE",
                             "-o", pie], check=True)
    probes["static"] = static
    probes["staticpie"] = staticpie
    probes["dyn"] = dyn
    probes["pie"] = pie
    return probes


def check_variant(name: str, runs, failures) -> None:
    """`runs` is a list of complete serial transcripts, one per probe run."""
    stack, mmap, code, pie, ld = set(), set(), set(), set(), set()
    fixed_lines = set()
    for out in runs:
        if out.count(b"ASLR-OK") != 1:
            failures.append(f"{name}: expected one ASLR-OK per run")
        if out.count(b"ASLR-FIXED-OK") != 1:
            failures.append(f"{name}: expected one ASLR-FIXED-OK per run")
        for line in out.splitlines():
            if b"ASLR-FAIL" in line:
                failures.append(f"{name}: {line.decode('utf-8', 'replace')}")
        for m in RUN_RE.finditer(out):
            v = [int(x, 16) for x in m.groups()]
            stack.add(v[0]); mmap.add(v[1]); code.add(v[2])
            pie.add(v[3]); ld.add(v[4])
            if not (STACK_TOP - STACK_SPAN <= v[0] < STACK_TOP):
                failures.append(f"{name}: stack {v[0]:#x} outside randomized window")
            if not (HIGH_START <= v[1] < HIGH_END):
                failures.append(f"{name}: mmap {v[1]:#x} outside high arena")
            if name in ("pie", "staticpie"):
                if not (LOW_START <= v[3] < PIE_MAX):
                    failures.append(f"{name}: PIE base {v[3]:#x} outside low window")
            if name in ("dyn", "pie"):
                if name == "dyn" and not (LOW_START <= v[2] < 0x00500000):
                    failures.append(f"{name}: ET_EXEC code {v[2]:#x} moved")
                if not (LD_BASE - LD_SPAN <= v[4] <= LD_BASE):
                    failures.append(f"{name}: ld base {v[4]:#x} outside range")
            elif name == "staticpie":
                if v[4] != 0:
                    failures.append(f"{name}: static PIE AT_BASE is {v[4]:#x}, not 0")
            else:
                if not (LOW_START <= v[2] < 0x00500000):
                    failures.append(f"{name}: static ET_EXEC code {v[2]:#x} moved")
                if v[4] != 0:
                    failures.append(f"{name}: static AT_BASE is {v[4]:#x}, not 0")
        for m in FIXED_RE.finditer(out):
            fixed_lines.add(m.group(0))
    if len(stack) < 2:
        failures.append(f"{name}: stack address never varied across {len(runs)} execs")
    if len(mmap) < 2:
        failures.append(f"{name}: mmap address never varied across {len(runs)} execs")
    if name in ("dyn", "pie") and len(ld) < 2:
        failures.append(f"{name}: ld.so base never varied across {len(runs)} execs")
    if name in ("pie", "staticpie") and len(pie) < 2:
        failures.append(f"{name}: PIE load base never varied across {len(runs)} execs")
    if name in ("static", "dyn") and len(code) != 1:
        failures.append(f"{name}: ET_EXEC code address was randomized")
    # Every ADDR_NO_RANDOMIZE child exec must produce exactly the same layout,
    # both inside one probe run and across independent shell execs.
    if len(fixed_lines) != 1:
        failures.append(
            f"{name}: ADDR_NO_RANDOMIZE fixed layouts differed "
            f"({len(fixed_lines)} distinct)")
    if fixed_lines:
        m = FIXED_RE.match(next(iter(fixed_lines)))
        if m:
            fstack, fmmap, fcode, fpie, fld = [int(x, 16) for x in m.groups()]
            if name in ("pie", "staticpie"):
                if fpie != LOW_START:
                    failures.append(f"{name}: fixed PIE base {fpie:#x} != 0x400000")
            if name in ("dyn", "pie"):
                if fld != LD_BASE:
                    failures.append(f"{name}: fixed ld base {fld:#x} != 0xe00000")
            elif fld != 0:
                failures.append(f"{name}: fixed AT_BASE is {fld:#x}, not 0")
            if not (STACK_TOP - STACK_SPAN <= fstack < STACK_TOP):
                failures.append(f"{name}: fixed stack {fstack:#x} out of range")
            if not (HIGH_START <= fmmap < HIGH_END):
                failures.append(f"{name}: fixed mmap {fmmap:#x} out of range")
    print(f"  {name}: stack {len(stack)} mmap {len(mmap)} "
          f"code {len(code)} pie {len(pie)} ld {len(ld)} fixed {len(fixed_lines)}")


def main() -> int:
    for path in (BIOS, FS_BASE, KERNEL):
        if not os.path.exists(path):
            print(f"missing {path}; run make all")
            return 2
    if shutil.which("gcc") is None:
        print("linux-aslr: gcc not found")
        return 2
    ld_so = os.path.realpath("/lib64/ld-linux-x86-64.so.2")
    libc = None
    for cand in ("/lib/x86_64-linux-gnu/libc.so.6",
                 "/usr/lib/x86_64-linux-gnu/libc.so.6"):
        if os.path.exists(cand):
            libc = cand
            break
    if not os.path.exists(ld_so) or libc is None:
        print("linux-aslr: host ld-linux/libc.so.6 not found")
        return 2

    work = tempfile.mkdtemp(prefix="ferrum-aslr-work-")
    transcript = bytearray()
    failures = []
    try:
        probes = compile_probes(work)

        fs = os.path.join(work, "ffs2.img")
        shutil.copyfile(FS_BASE, fs)
        hostfs = build_hostfs()
        for host, guest in (
            (probes["static"], "/bin/aslr-static"),
            (probes["staticpie"], "/bin/aslr-staticpie"),
            (probes["dyn"], "/bin/aslr-dyn"),
            (probes["pie"], "/bin/aslr-pie"),
            (ld_so, "/lib64/ld-linux-x86-64.so.2"),
            (libc, "/lib/libc.so.6"),
        ):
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
                "--kernel", KERNEL, "--fs", fs, "--out", disk,
            ],
            check=True, stdout=subprocess.DEVNULL,
        )

        variants = [
            ("static", "linux /disk/bin/aslr-static", rb"linux: pid \d+ exited \(0\)"),
            ("staticpie", "linux /disk/bin/aslr-staticpie", rb"linux: pid \d+ exited \(0\)"),
            ("dyn", "linux-dyn /disk/bin/aslr-dyn", rb"linux-dyn: pid \d+ exited \(0\)"),
            ("pie", "linux-dyn /disk/bin/aslr-pie", rb"linux-dyn: pid \d+ exited \(0\)"),
        ]

        q = Qemu(disk)
        try:
            q.start()
            boot = q.read_until(rb"ferrum:/# ", 240)
            transcript += boot
            if b"FerrumOS" not in boot:
                failures.append("kernel did not boot")
            for name, command, exit_re in variants:
                runs = []
                for i in range(RUNS):
                    q.send(command)
                    out = q.read_until(rb"ferrum:/# ", 180)
                    transcript += out
                    runs.append(out)
                    if not re.search(exit_re, out):
                        failures.append(
                            f"{name}: run {i + 1} did not exit 0; got:\n"
                            + out.decode("utf-8", "replace")[-1500:])
                check_variant(name, runs, failures)
        finally:
            q.stop()

        with open(LOG, "wb") as f:
            f.write(transcript)
        print()
        if failures:
            print("ASLR TEST: FAIL")
            for f in failures[:40]:
                print("  " + f)
            print(f"  log: {LOG}")
            return 1
        print(f"  PASS ASLR-M1: stack/mmap/PIE/ld.so vary across execs, "
              f"ADDR_NO_RANDOMIZE pins the layout")
        print(f"  log: {LOG}")
        return 0
    finally:
        shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
