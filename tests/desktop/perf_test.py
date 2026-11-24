#!/usr/bin/env python3
"""Idle/presentation CPU measurement for the native desktop + compositor.

The desktop repaints its clock, panel, dock and System Monitor once per
second.  Before damage tracking every one of those commits recomposited the
whole 1280x800 scanout and issued a full DIRTYFB; the compositor now repaints
and presents only the committed surface rectangles.

Guest CPU is read from `/proc/<qemu>/task/*/stat`, so the number is QEMU TCG
guest time and is stable under host load.  Run with baseline binaries and
current binaries against the same kernel/rootfs to get an A/B:

    python3 tests/desktop/perf_test.py --compositor /tmp/before/wayland-native \\
        --desktop /tmp/before/ferrum-desktop
    python3 tests/desktop/perf_test.py

`make test-desktop` remains the pixel/protocol gate.
"""

from __future__ import annotations

import argparse
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
BUILD = os.path.join(ROOT, "build")
sys.path.insert(0, os.path.join(ROOT, "tests", "wayland"))
import wayland_test as w  # noqa: E402

FS_BASE = os.path.join(BUILD, "ferrumfs.img")
KERNEL = os.path.join(BUILD, "kernel.bin")
STAGE1 = os.path.join(BUILD, "stage1.bin")
STAGE2 = os.path.join(BUILD, "stage2.bin")
DEFAULT_COMPOSITOR = os.path.join(BUILD, "diskbin", "wayland-native")
DEFAULT_DESKTOP = os.path.join(BUILD, "diskbin", "ferrum-desktop")


class Fail(Exception):
    pass


def qemu_cpu_seconds(pid: int) -> float:
    """User+sys CPU seconds for the QEMU process.

    `/proc/<pid>/stat` fields 14/15 are process-wide and monotonic.  Summing
    `/proc/<pid>/task/*/stat` is wrong here: QEMU starts and retires helper
    threads, so a retired thread's time disappears from the live-thread sum
    and an 8 s idle sample can appear negative.
    """
    hz = os.sysconf("SC_CLK_TCK")
    fields = open(f"/proc/{pid}/stat", "r", encoding="ascii").read().split()
    return (int(fields[13]) + int(fields[14])) / hz

def make_disk(work: str, compositor: str, desktop: str) -> str:
    for path in (FS_BASE, KERNEL, STAGE1, STAGE2, compositor, desktop):
        if not os.path.exists(path):
            raise Fail(f"missing build artifact {path}")
    fs = os.path.join(work, "ferrumfs.img")
    shutil.copyfile(FS_BASE, fs)
    hostfs = w.build_hostfs()
    for src, dst in ((compositor, "/bin/wayland-native"), (desktop, "/bin/ferrum-desktop")):
        r = subprocess.run([hostfs, "--image", fs, "--put", src, dst],
                           capture_output=True, text=True)
        if r.returncode != 0:
            raise Fail(f"hostfs put {src}: {r.stdout}{r.stderr}")
    disk = os.path.join(work, "disk.img")
    r = subprocess.run(
        [sys.executable, os.path.join(ROOT, "tools", "mkdisk.py"),
         "--stage1", STAGE1, "--stage2", STAGE2,
         "--kernel", KERNEL, "--fs", fs, "--out", disk],
        capture_output=True, text=True)
    if r.returncode != 0:
        raise Fail("mkdisk failed:\n" + r.stdout + r.stderr)
    return disk


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--compositor", default=DEFAULT_COMPOSITOR)
    ap.add_argument("--desktop", default=DEFAULT_DESKTOP)
    ap.add_argument("--idle-seconds", type=float, default=10.0)
    ap.add_argument("--keep", action="store_true")
    ap.add_argument("--label", default="", help="tag printed with the PERF line")
    args = ap.parse_args()

    work = tempfile.mkdtemp(prefix="ferrum-desktop-perf-")
    s = None
    try:
        disk = make_disk(work, args.compositor, args.desktop)
        s = w.Session(disk, virtio=True, keep=args.keep)
        s.start()
        boot = s.serial.read_until(b"ferrum:/# ", 180)
        if b"FerrumOS" not in boot:
            raise Fail("kernel did not boot")
        start = len(s.serial.all)
        s.serial.send("spawn /disk/bin/wayland-native --socket /run/wayland-0")
        s.serial.read_until(b"WAYLAND-READY", 180)
        s.serial.read_until(b"ferrum:/# ", 60)
        ready = bytes(s.serial.all)[start:]
        if b"WAYLAND-DRM card0" not in ready:
            raise Fail("compositor did not bind DRM: " + repr(ready[-800:]))
        m = re.search(rb"mode=(\d+)x(\d+)", ready)
        out_w, out_h = (int(m.group(1)), int(m.group(2))) if m else (0, 0)
        if out_w < 640 or out_h < 480:
            raise Fail(f"bad mode {out_w}x{out_h}")

        start = len(s.serial.all)
        cpu_s0 = qemu_cpu_seconds(s.proc.pid)
        t_s0 = time.monotonic()
        s.serial.send("run /disk/bin/ferrum-desktop --socket /run/wayland-0")
        s.serial.read_until(b"DESKTOP-READY", 180)
        cpu_s1 = qemu_cpu_seconds(s.proc.pid)
        startup_cpu = cpu_s1 - cpu_s0
        startup_wall = time.monotonic() - t_s0
        ready = bytes(s.serial.all)[start:]
        if b"DESKTOP-FAIL" in ready or b"DESKTOP-THEME name=ferrum-nocturne" not in ready:
            raise Fail("desktop did not become ready: " + repr(ready[-1200:]))
        time.sleep(2.0)
        print(f"  desktop ready on {out_w}x{out_h}")

        cpu0 = qemu_cpu_seconds(s.proc.pid)
        t0 = time.monotonic()
        time.sleep(args.idle_seconds)
        cpu1 = qemu_cpu_seconds(s.proc.pid)
        wall = time.monotonic() - t0
        cpu = cpu1 - cpu0
        print(f"  idle: {wall:.1f}s wall, {cpu:.3f} s guest CPU "
              f"({100.0 * cpu / wall:.1f}% of one core)")

        # A deterministic 1 Hz workload: the clock/system renders each second.
        # The QEMU process must still be alive and the desktop responsive.
        line = bytes(s.serial.all)
        if b"DESKTOP-FAIL" in line:
            raise Fail("desktop reported a failure during the measurement")
        tag = (args.label + " ") if args.label else ""
        print(f"  startup: {startup_wall:.2f}s wall, {startup_cpu:.3f} s guest CPU")
        print(f"PERF {tag}desktop startup_cpu={startup_cpu:.3f}s/{startup_wall:.1f}s "
              f"idle_cpu={cpu:.3f}s/{wall:.1f}s mode={out_w}x{out_h}")
        return 0
    except Fail as exc:
        print(f"FAILED: {exc}")
        return 1
    finally:
        if s is not None:
            s.stop()
        if args.keep:
            print(f"  kept {work}")
        else:
            shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
