#!/usr/bin/env python3
"""wl_shm commit/presentation cost on the minimal Wayland compositor.

Boots the compositor under q35 + virtio-gpu, then runs the native wire client
with `--frames N`: it re-commits one released 640x480 ARGB shm buffer and
waits for each `wl_surface.frame` callback.  No pixels are repainted by the
client, so the measured cost is the compositor's commit -> composite ->
frame-callback path.

Guest CPU is read from `/proc/<qemu>/stat` around the client run.  A/B the
same disk/kernel with two compositor binaries:

    python3 tests/wayland/perf_test.py --compositor /tmp/before/wayland-native
    python3 tests/wayland/perf_test.py

`make test-wayland` remains the protocol/pixel gate.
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

FS_BASE = os.path.join(BUILD, "ffs2.img")
KERNEL = os.path.join(BUILD, "kernel.bin")
STAGE1 = os.path.join(BUILD, "stage1.bin")
STAGE2 = os.path.join(BUILD, "stage2.bin")
DEFAULT_COMPOSITOR = os.path.join(BUILD, "diskbin", "wayland-native")
CLIENT = os.path.join(BUILD, "diskbin", "wlclient-native")


class Fail(Exception):
    pass


def qemu_cpu_seconds(pid: int) -> float:
    hz = os.sysconf("SC_CLK_TCK")
    fields = open(f"/proc/{pid}/stat", "r", encoding="ascii").read().split()
    return (int(fields[13]) + int(fields[14])) / hz


def make_disk(work: str, compositor: str) -> str:
    for path in (FS_BASE, KERNEL, STAGE1, STAGE2, compositor, CLIENT):
        if not os.path.exists(path):
            raise Fail(f"missing build artifact {path}")
    fs = os.path.join(work, "ffs2.img")
    shutil.copyfile(FS_BASE, fs)
    hostfs = w.build_hostfs()
    for src, dst in ((compositor, "/bin/wayland-native"), (CLIENT, "/bin/wlclient-native")):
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
    ap.add_argument("--frames", type=int, default=120)
    ap.add_argument("--keep", action="store_true")
    ap.add_argument("--label", default="", help="tag printed with the PERF line")
    ap.add_argument("--compositor-args", default="",
                    help="extra compositor arguments (for example --no-pacing)")
    args = ap.parse_args()

    work = tempfile.mkdtemp(prefix="ferrum-wayland-perf-")
    s = None
    try:
        disk = make_disk(work, args.compositor)
        s = w.Session(disk, virtio=True, keep=args.keep)
        s.start()
        s.serial.read_until(b"ferrum:/# ", 180)
        start = len(s.serial.all)
        s.serial.send("spawn /disk/bin/wayland-native --socket /run/wayland-0 "
                      + args.compositor_args)
        s.serial.read_until(b"WAYLAND-READY", 180)
        s.serial.read_until(b"ferrum:/# ", 60)
        ready = bytes(s.serial.all)[start:]
        if b"WAYLAND-DRM card0" not in ready:
            raise Fail("compositor did not bind DRM: " + repr(ready[-800:]))
        m = re.search(rb"mode=(\d+)x(\d+)", ready)
        mode = (int(m.group(1)), int(m.group(2))) if m else (0, 0)

        cpu0 = qemu_cpu_seconds(s.proc.pid)
        t0 = time.monotonic()
        mark = len(s.serial.all)
        s.serial.send(
            f"run /disk/bin/wlclient-native --frames {args.frames}\n"
        )
        s.serial.read_until(b"WL-NATIVE-READY", 180)
        bench = s.serial.read_until(b"WL-NATIVE-BENCH", 300)
        line = bench + s.serial.read_until(b"\n", 5)
        cpu1 = qemu_cpu_seconds(s.proc.pid)
        wall = time.monotonic() - t0
        mm = re.search(rb"WL-NATIVE-BENCH frames=(\d+) ms=(\d+) us_per_frame=(\d+)", line)
        if not mm:
            tail = bytes(s.serial.all)[mark:][-1600:].decode("latin-1", "replace")
            raise Fail(f"no bench marker; tail:\n{tail}")
        frames, client_ms, us = (int(v) for v in mm.groups())
        print(f"  {frames} frames, client {client_ms} ms ({us} us/frame), "
              f"{wall:.2f}s wall, {cpu1 - cpu0:.3f} s guest CPU, mode {mode[0]}x{mode[1]}")
        tag = (args.label + " ") if args.label else ""
        print(f"PERF {tag}wayland frames={frames} client_ms={client_ms} "
              f"us_per_frame={us} qemu_cpu={cpu1 - cpu0:.3f} wall={wall:.2f}")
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
