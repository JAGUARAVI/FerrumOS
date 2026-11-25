#!/usr/bin/env python3
"""Focused browser presentation/input timing on the same TCG boot.

Measures guest (QEMU) CPU seconds, not host wall time, so another loaded
machine does not invalidate the comparison:

  * idle: 8 s with no input after the page settles (old code woke every 40 ms
    and repainted the full frame for each clock update);
  * cursor burst: repeated tablet moves over a link-free background.  Old code
    ran a full-scene render plus a full-frame blit per frame; damage tracking
    only repaints and blits the old/new cursor rectangles;
  * pixel invariants: after moving the pointer around and back to its start,
    every pixel outside the status-bar clock must be identical to the initial
    frame (stale cursors or missed damage are failures).

Run it against two browser ELFs to get an A/B on the same kernel/rootfs:

    python3 tests/browser/perf_test.py --browser-elf /tmp/before/browser.elf
    python3 tests/browser/perf_test.py --browser-elf build/user/browser.elf

Usage: tests/browser/perf_test.py [--image IMG] [--browser-elf ELF] [--keep]
"""

from __future__ import annotations

import argparse
import os
import statistics
import subprocess
import sys
import tempfile
import time
from types import SimpleNamespace

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
BUILD = os.path.join(ROOT, "build")
HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
sys.path.insert(0, os.path.join(ROOT, "tests", "nativejs"))

import browser_test as bt  # noqa: E402
import native_test as nt  # noqa: E402

STATUS_H = 26

PAGE = b"""<!doctype html><html><head><title>perf-blank</title>
<style>
html,body{margin:0;padding:0;background:#123456;}
#pad{height:3000px;}
h1{position:absolute;left:90px;top:90px;color:#7e93b3;font-size:24px;}
</style></head><body><h1>perf blank</h1><div id=pad></div></body></html>
"""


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

def frame_diff(a: bytes, b: bytes, w: int, h: int, y0: int, y1: int) -> int:
    diff = 0
    for y in range(y0, y1):
        row = y * w * 3
        if a[row:row + w * 3] != b[row:row + w * 3]:
            for x in range(w):
                o = row + x * 3
                if a[o:o + 3] != b[o:o + 3]:
                    diff += 1
    return diff


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--image", default=os.path.join(BUILD, "ferrum-bios.img"))
    ap.add_argument("--qemu", default="qemu-system-x86_64")
    ap.add_argument("--browser-elf", default="")
    ap.add_argument("--timeout", type=float, default=240.0)
    ap.add_argument("--idle-seconds", type=float, default=8.0)
    ap.add_argument("--bursts", type=int, default=3)
    ap.add_argument("--keep", action="store_true")
    ap.add_argument("--label", default="", help="tag printed with the PERF line")
    args = ap.parse_args()

    os.makedirs(BUILD, exist_ok=True)
    work = tempfile.mkdtemp(prefix="ferrum-browser-perf-")
    page = os.path.join(work, "blank.html")
    with open(page, "wb") as f:
        f.write(PAGE)
    files = [(page, "/blank.html")]
    browser_cmd = b"/bin/browser"
    if args.browser_elf:
        files.append((args.browser_elf, "/bin/browser"))
        browser_cmd = b"/disk/bin/browser"
    disk = nt.inject(args.image, work, files)
    a = SimpleNamespace(
        image=disk, qemu=args.qemu, timeout=args.timeout, http_port=0, kvm=False, net=False
    )
    sess = bt.Session(a, machine="pc", disk=disk)
    try:
        sess.start()
        boot = sess.serial.read_until(b"ferrum:/#", timeout=args.timeout)
        if b"KERNEL PANIC" in boot:
            raise Fail("kernel panic during boot")
        sess.serial.type_text(
            b"run " + browser_cmd + b" file:///disk/blank.html\n", delay=0.012
        )
        sess.serial.read_until(b"[browsergeom]", timeout=args.timeout)
        sess.serial.read_until(b"\n", 5)
        # The engine may still be parsing/painting when [browsergeom] is
        # logged; retry the first capture until the cursor sprite is visible.
        c0 = None
        px = b""
        prev = None
        w = h = 0
        for attempt in range(30):
            time.sleep(0.5)
            png, w, h, px = sess.screenshot("browser-perf-start", settle=0.3)
            c0 = bt.find_cursor(px, w, h)
            # A screendump can land in the middle of the row-by-row blit; only
            # accept a frame that is identical to the previous one outside the
            # status-bar clock.
            stable = False
            if prev is not None and len(prev) == len(px) and h > STATUS_H:
                stable = frame_diff(prev, px, w, h, 0, h - STATUS_H) == 0
            prev = px
            if c0 is not None and stable:
                break
            c0 = None
        if c0 is None:
            raise Fail("no stable frame with a visible cursor after 15 s")
        print(f"  framebuffer {w}x{h}, cursor start {c0}")

        # --- idle guest CPU ------------------------------------------------
        cpu0 = qemu_cpu_seconds(sess.proc.pid)
        t0 = time.monotonic()
        time.sleep(args.idle_seconds)
        cpu1 = qemu_cpu_seconds(sess.proc.pid)
        idle_wall = time.monotonic() - t0
        idle_cpu = cpu1 - cpu0
        print(f"  idle: {args.idle_seconds:.1f}s wall, {idle_cpu:.3f} s guest CPU "
              f"({100.0 * idle_cpu / idle_wall:.1f}% of one core)")

        # A link-free vertical strip in the page viewport; the final move
        # returns to the start so the whole frame can be compared pixel-wise.
        vy = 72
        xs = [w // 4, w // 2, (3 * w) // 4]
        ys = [vy + 90 + i * max(24, (h - vy - STATUS_H - 220) // 10) for i in range(10)]
        path = []
        for i in range(12):
            path.append((xs[i % 3], ys[(i * 3) % len(ys)]))
        path.append(c0)

        bursts = []
        for b in range(args.bursts):
            cpu0 = qemu_cpu_seconds(sess.proc.pid)
            t0 = time.monotonic()
            for (x, y) in path:
                sess.aim_abs(x, y, w, h)
                time.sleep(0.12)
            # Wait for the final frame: the cursor must be back at the start.
            shot = None
            deadline = time.monotonic() + 8.0
            while time.monotonic() < deadline:
                shot = sess.screenshot("browser-perf-burst", settle=0.10)
                _, bw, bh, bpx = shot
                got = bt.find_cursor(bpx, bw, bh, expect=c0)
                if got is not None and abs(got[0] - c0[0]) <= 3 and abs(got[1] - c0[1]) <= 3:
                    break
                shot = None
            cpu1 = qemu_cpu_seconds(sess.proc.pid)
            wall = time.monotonic() - t0
            if shot is None:
                raise Fail(f"burst {b}: cursor never returned to {c0} (last frame {bw}x{bh})")
            bursts.append((wall, cpu1 - cpu0))
            print(f"  burst {b}: {len(path)} moves, {wall:.2f}s wall, "
                  f"{cpu1 - cpu0:.3f} s guest CPU")

        # --- pixel invariants ---------------------------------------------
        _, w2, h2, px2 = sess.screenshot("browser-perf-end", settle=0.3)
        if (w2, h2) != (w, h):
            raise Fail(f"framebuffer changed size {w}x{h} -> {w2}x{h2}")
        diff = frame_diff(px, px2, w, h, 0, h - STATUS_H)
        print(f"  frame diff outside status bar: {diff} pixels")
        if diff != 0:
            raise Fail(f"{diff} pixels changed after moving the pointer away and back")
        mid = bt.find_cursor(px2, w2, h2, expect=c0)
        if mid is None or abs(mid[0] - c0[0]) > 3 or abs(mid[1] - c0[1]) > 3:
            raise Fail(f"cursor not restored: {mid} vs {c0}")

        med = statistics.median([c for _, c in bursts]) if bursts else 0.0
        tag = (args.label + " ") if args.label else ""
        print(f"PERF {tag}browser idle_cpu={idle_cpu:.3f}s/{idle_wall:.1f}s "
              f"burst_cpu_median={med:.3f}s moves={len(path)} pixels=diff0")
        return 0
    except Fail as exc:
        print(f"FAILED: {exc}")
        return 1
    finally:
        try:
            if sess.serial:
                sess.serial.drain(0.2)
        except Exception:
            pass
        sess.stop()
        if args.keep:
            print(f"  kept {work}")
        else:
            import shutil
            shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
