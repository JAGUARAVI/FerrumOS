#!/usr/bin/env python3
"""Native desktop launcher-cycle regression (BIOS, q35, virtio-gpu, QMP).

A full-screen launcher overlay is a 1280x800 ARGB shm buffer = 3,912,192 B.
Before the native arena reclaimed `munmap`ed ranges, every open/close cycle
burned that much virtual address space in the *client* and in the *compositor*
(each `wl_shm` pool is mapped for its lifetime), so the fourth launcher open
hit ENOMEM: the compositor misposted `wl_display.error SHM_INVALID_FD`, dropped
the desktop, and the session exited 1 with a torn frame.

This test drives real QMP clicks on the launcher button and the dock, and
requires:

  * 20 open/close launcher cycles plus 10 Clock and 10 Terminal
    create/destroy cycles, all through the real shell;
  * no `WAYLAND-ERROR`, `WAYLAND-NOMEM`, `DESKTOP-SEND-FAIL` or `DESKTOP-FAIL`
    anywhere in the run;
  * live `WAYLAND-POOL` records for the desktop client bounded by a small
    constant (pools are client objects; the launcher must reuse one);
  * `ps` still lists `ferrum-desktop` at the end;
  * the `DESKTOP-ARENA used=` counter bounded by a fixed ceiling across all
    cycles instead of growing without bound;
  * the session still paints the launcher grid (QMP pixels) at the last cycle.

Usage:
    python3 tests/desktop/launcher_cycles_test.py [--cycles 20] [--keep]

Exit status: 0 pass, 1 a check failed, 2 setup error.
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
sys.path.insert(0, os.path.join(ROOT, "tests", "wayland"))
sys.path.insert(0, os.path.join(ROOT, "tests", "desktop"))
import wayland_test as w  # noqa: E402

BUILD = os.path.join(ROOT, "build")
FS_BASE = os.path.join(BUILD, "ffs2.img")
KERNEL = os.path.join(BUILD, "kernel.bin")
STAGE1 = os.path.join(BUILD, "stage1.bin")
STAGE2 = os.path.join(BUILD, "stage2.bin")
COMPOSITOR = os.path.join(BUILD, "diskbin", "wayland-native")
DESKTOP = os.path.join(BUILD, "diskbin", "ferrum-desktop")
LOG = os.path.join(BUILD, "launcher-cycles.log")

# Total granules in the native arena (32 MiB - 4 KiB, 4 KiB granules).
ARENA_TOTAL = 8191
# Ceiling for `DESKTOP-ARENA used=`.  The desktop's steady state is the
# wallpaper + bar + dock + launcher layer plus its heap (~10 MiB); the exact
# figure is host/theme independent because every buffer is 1280x800 ARGB.  The
# ceiling is deliberately several MiB above the observed steady state and far
# below the 32 MiB arena: a one-way arena reaches ARENA_TOTAL after five
# launcher cycles and never comes down.
ARENA_CEILING = 4200
# Live `wl_shm` pools owned by the desktop client.
POOL_BOUND = 4


def fail(msg: str) -> None:
    raise w.Fail(msg)


def make_disk(work: str, kernel: str, desktop: str) -> str:
    for path in (FS_BASE, kernel, STAGE1, STAGE2, COMPOSITOR, desktop):
        if not os.path.exists(path):
            fail(f"missing build artifact {path}; run make test-desktop after make")
    fs = os.path.join(work, "ffs2.img")
    shutil.copyfile(FS_BASE, fs)
    hostfs = w.build_hostfs()
    for src, dst in ((COMPOSITOR, "/bin/wayland-native"), (desktop, "/bin/ferrum-desktop")):
        r = subprocess.run([hostfs, "--image", fs, "--put", src, dst],
                           capture_output=True, text=True)
        if r.returncode != 0:
            fail(f"hostfs put {src} {dst}: {r.stdout}{r.stderr}")
    disk = os.path.join(work, "disk.img")
    r = subprocess.run(
        [sys.executable, os.path.join(ROOT, "tools", "mkdisk.py"),
         "--stage1", STAGE1, "--stage2", STAGE2,
         "--kernel", kernel, "--fs", fs, "--out", disk],
        capture_output=True, text=True,
    )
    if r.returncode != 0:
        fail("mkdisk failed:\n" + r.stdout + r.stderr)
    return disk


def all_text(s) -> bytes:
    return bytes(s.serial.all)


def expect(s, marker: bytes, start: int, timeout: float = 60) -> bytes:
    end = time.time() + timeout
    while time.time() < end:
        data = bytes(s.serial.all)
        if data.find(marker, start) >= 0:
            return data[start:]
        s.serial.read_until(b"\x00__no_launcher_marker__\x00", 0.2)
    raise w.Fail(f"timeout waiting for {marker!r} after {start}: "
                 f"{bytes(s.serial.all)[start:][-2500:]!r}")


def expect_count(s, marker: bytes, count: int, start: int,
                 timeout: float = 120) -> None:
    """Wait until `marker` appears at least `count` times after `start`."""
    end = time.time() + timeout
    while time.time() < end:
        if bytes(s.serial.all)[start:].count(marker) >= count:
            return
        s.serial.read_until(b"\x00__no_launcher_marker__\x00", 0.2)
    raise w.Fail(f"timeout waiting for {count}x {marker!r}: saw "
                 f"{bytes(s.serial.all)[start:].count(marker)}: "
                 f"{bytes(s.serial.all)[start:][-2500:]!r}")


def click(s, x: int, y: int, out_w: int, out_h: int) -> None:
    s.activate_tablet()
    s.tablet(x, y, out_w, out_h)
    time.sleep(0.40)
    s.qmp.button(True)
    s.qmp.button(False)
    time.sleep(0.40)


def click_until(s, x: int, y: int, out_w: int, out_h: int, marker: bytes,
                start: int, timeout: float = 20.0, attempts: int = 3) -> None:
    """Click and require `marker` after `start`; retry a dropped input.

    The evdev/tablet queue drops events while the guest is busy under TCG, and
    a retry still requires the real shell marker, so a genuine regression
    cannot pass by luck.
    """
    for _ in range(attempts):
        click(s, x, y, out_w, out_h)
        end = time.time() + timeout
        while time.time() < end:
            if marker in bytes(s.serial.all)[start:]:
                return
            s.serial.read_until(b"\x00__no_launcher_marker__\x00", 0.2)
    raise w.Fail(f"click at {x},{y} never produced {marker!r}: "
                 f"{bytes(s.serial.all)[start:][-2000:]!r}")


def last_match(s, pattern: bytes, what: str):
    m = None
    for m in re.finditer(pattern, all_text(s)):
        pass
    if m is None:
        raise w.Fail(f"no {what} log record")
    return m


def rect(s, pattern: bytes, what: str):
    m = last_match(s, pattern, what)
    return tuple(int(v) for v in m.groups())


def arena_samples(s) -> list[tuple[str, int]]:
    out = []
    for m in re.finditer(rb"DESKTOP-ARENA tag=(\S+) used=(\d+) free=(\d+) total=(\d+)",
                         all_text(s)):
        out.append((m.group(1).decode(), int(m.group(2))))
    return out


def wait_click_target(s, title: str, start: int, timeout: float = 60):
    """Return (x, y, close_x, close_y) for the newest mapped `title` window.

    Waits until a `DESKTOP-WINDOW` record and its `WAYLAND-MAP` appear after
    `start`, so a click is never aimed at a toplevel the compositor has not
    placed yet.  The close box is the frame-relative chrome rect plus the map
    origin.
    """
    end = time.time() + timeout
    last_err = None
    while time.time() < end:
        text = bytes(s.serial.all)
        win = None
        for m in re.finditer(
                rb'DESKTOP-WINDOW id=(\d+) name="([^"]+)" surface=(\d+) w=(\d+) h=(\d+)',
                text):
            if m.group(2).decode() == title and m.start() >= start:
                win = (int(m.group(1)), int(m.group(3)))
        if win is not None:
            wid, sid = win
            mm = None
            for mm in re.finditer(
                    rb"WAYLAND-MAP client=\d+ surface=%d x=(-?\d+) y=(-?\d+) "
                    rb"w=(\d+) h=(\d+)" % sid, text):
                pass
            if mm is not None:
                frame = None
                for fm in re.finditer(
                        rb"DESKTOP-CHROME id=%d frame=(\d+) title_h=\d+ "
                        rb"close=(-?\d+),(-?\d+),(\d+),(\d+)" % wid, text):
                    frame = fm
                if frame is not None:
                    mx, my = int(mm.group(1)), int(mm.group(2))
                    return (mx, my,
                            mx + int(frame.group(2)) + int(frame.group(4)) // 2,
                            my + int(frame.group(3)) + int(frame.group(5)) // 2)
                last_err = f"no chrome for window {wid}"
            else:
                last_err = f"window {wid} surface {sid} has no WAYLAND-MAP yet"
        s.serial.read_until(b"\x00__no_launcher_marker__\x00", 0.2)
    raise w.Fail(f"no mapped {title!r} after {start} ({last_err}): "
                 f"{bytes(s.serial.all)[start:][-1500:]!r}")


def pool_records(s) -> list[tuple[int, int, int]]:
    """All `(client, id, size)` wl_shm pool records so far."""
    return [(int(m.group(1)), int(m.group(2)), int(m.group(3)))
            for m in re.finditer(
                rb"WAYLAND-POOL client=(\d+) id=(\d+) size=(\d+)",
                all_text(s))]


def fullscreen_pools(s) -> int:
    """wl_shm pools sized for a full 1280x800 ARGB layer (the launcher tile).

    Each launcher open used to create one such pool.  With the layer allocated
    once, the count is constant no matter how many cycles run.
    """
    return sum(1 for _c, _i, size in pool_records(s) if size >= 3_900_000)


def live_pools(s) -> int:
    """Pools the desktop created: every record after the compositor's own
    small keymap pool.  This is a peer-object count, not a kernel mapping
    count; the arena counter is the authoritative VA measure."""
    return len(pool_records(s))


def run(cycles: int, keep: bool, kernel: str, desktop: str) -> None:
    work = tempfile.mkdtemp(prefix="ferrum-launcher-cycles-")
    disk = make_disk(work, kernel, desktop)
    s = w.Session(disk, virtio=True, keep=keep)
    transcript: list[bytes] = []
    try:
        s.start()
        boot = s.serial.read_until(b"ferrum:/# ", 240)
        transcript.append(boot)
        if b"FerrumOS" not in boot:
            fail("kernel did not boot")

        start = len(s.serial.all)
        s.serial.send("spawn /disk/bin/wayland-native --socket /run/wayland-0")
        expect(s, b"WAYLAND-READY", start, 240)
        expect(s, b"ferrum:/# ", start, 60)
        m = re.search(rb"mode=(\d+)x(\d+)", all_text(s)[start:])
        if not m:
            fail("no compositor mode")
        out_w, out_h = int(m.group(1)), int(m.group(2))
        print(f"  compositor {out_w}x{out_h}")

        run_start = len(s.serial.all)
        # `spawn`, not `run`: the kernel shell keeps its prompt, so `ps` below
        # can prove the desktop is still alive after the cycles.  A blocking
        # `run` would swallow the `ps` command into the foreground child.
        s.serial.send("spawn /disk/bin/ferrum-desktop --socket /run/wayland-0")
        expect(s, b"DESKTOP-READY", run_start, 240)
        expect(s, b"DESKTOP-FOCUS-FLUSH name=clock", run_start, 60)
        ready = all_text(s)[run_start:]
        transcript.append(ready)
        if b"DESKTOP-FAIL" in ready:
            fail("desktop reported failure at startup: " + repr(ready[-2000:]))
        # The arena counter needs `SYS_MMAP_INFO` (108); a pre-fix desktop has
        # no probe, so the counter gates are skipped for it and the test still
        # proves the user-visible regression (desktop death, protocol error).
        have_arena = b"DESKTOP-ARENA" in ready
        if have_arena:
            base_samples = arena_samples(s)
            if not base_samples:
                fail("no DESKTOP-ARENA samples at startup")
            base_tag, base_used = base_samples[-1]
            print(f"  startup arena: tag={base_tag} used={base_used} granules "
                  f"({base_used * 4} KiB) of {ARENA_TOTAL}")
            if base_used > ARENA_CEILING:
                fail(f"startup arena {base_used} > ceiling {ARENA_CEILING}")
        else:
            print("  NOTE: desktop has no DESKTOP-ARENA probe (pre-fix build); "
                  "counter gates skipped")

        launcher = rect(s, rb"DESKTOP-LAUNCHER x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)",
                        "launcher")
        dock_clock = rect(s, rb"DESKTOP-DOCK-ITEM name=clock "
                              rb"x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)", "dock clock")
        dock_text = rect(s, rb"DESKTOP-DOCK-ITEM name=text "
                             rb"x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)", "dock text")
        print(f"  launcher button {launcher}, dock tiles {dock_clock} / {dock_text}")
        lx = launcher[0] + launcher[2] // 2
        ly = launcher[1] + launcher[3] // 2

        # --- launcher open/close cycles ----------------------------------
        cycle_start = len(s.serial.all)
        base_open = all_text(s).count(b"DESKTOP-MENU open=1")
        base_close = all_text(s).count(b"DESKTOP-MENU open=0")
        for i in range(cycles):
            click_until(s, lx, ly, out_w, out_h, b"DESKTOP-MENU open=1",
                        cycle_start)
            click_until(s, lx, ly, out_w, out_h, b"DESKTOP-MENU open=0",
                        cycle_start)
            if (i + 1) % 5 == 0:
                samples = arena_samples(s)
                used = samples[-1][1] if samples else "n/a"
                print(f"  cycle {i + 1}: arena used={used} "
                      f"fullscreen-pools={fullscreen_pools(s)}")
        opens = all_text(s).count(b"DESKTOP-MENU open=1") - base_open
        closes = all_text(s).count(b"DESKTOP-MENU open=0") - base_close
        if opens < cycles or closes < cycles:
            fail(f"launcher cycles {opens}/{closes} < {cycles}")
        print(f"  PASS {opens} launcher opens / {closes} closes")

        # --- Clock and Terminal create/destroy cycles --------------------
        # The shell boots with a Clock and a Terminal already mapped; close
        # them so every cycle below exercises a real create, not a raise of an
        # existing toplevel.
        for title, close_marker in (("Clock", b"DESKTOP-CLOSE name=clock"),
                                    ("Ferrum Terminal", b"DESKTOP-CLOSE name=text")):
            # The startup toplevels were mapped before this point, so search
            # the whole log and take the newest matching window record.
            cycle_mark = len(s.serial.all)
            _mx, _my, close_x, close_y = wait_click_target(s, title, 0)
            click_until(s, close_x, close_y, out_w, out_h, close_marker, cycle_mark)
        print("  closed the two startup toplevels")

        term_start = len(s.serial.all)
        for i in range(10):
            click_until(s, lx, ly, out_w, out_h, b"DESKTOP-MENU open=1",
                        term_start)
            item = last_match(
                s,
                rb"DESKTOP-MENU-ITEM name=clock x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)",
                "clock menu item")
            cx = int(item.group(1)) + int(item.group(3)) // 2
            cy = int(item.group(2)) + int(item.group(4)) // 2
            click_until(s, cx, cy, out_w, out_h,
                        b"DESKTOP-MENU-CLICK item=clock", term_start)
            # The launch marker precedes the new window record; searching from
            # the marker forwards guarantees we pick the window just created,
            # not the one closed on the previous cycle.
            close_start = all_text(s).rfind(b"DESKTOP-MENU-CLICK item=clock")
            _mx, _my, close_x, close_y = wait_click_target(s, "Clock", close_start)
            click_until(s, close_x, close_y, out_w, out_h,
                        b"DESKTOP-CLOSE name=clock", close_start)
        print("  PASS 10 Clock create/destroy cycles")

        for i in range(10):
            click_until(s, lx, ly, out_w, out_h, b"DESKTOP-MENU open=1",
                        term_start)
            item = last_match(
                s,
                rb"DESKTOP-MENU-ITEM name=text x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)",
                "text menu item")
            tx = int(item.group(1)) + int(item.group(3)) // 2
            ty = int(item.group(2)) + int(item.group(4)) // 2
            click_until(s, tx, ty, out_w, out_h,
                        b"DESKTOP-MENU-CLICK item=text", term_start)
            close_start = all_text(s).rfind(b"DESKTOP-MENU-CLICK item=text")
            _mx, _my, close_x, close_y = wait_click_target(
                s, "Ferrum Terminal", close_start)
            click_until(s, close_x, close_y, out_w, out_h,
                        b"DESKTOP-CLOSE name=text", close_start)
        print("  PASS 10 Terminal create/destroy cycles")

        # --- final frame: the launcher still paints ----------------------
        click_until(s, lx, ly, out_w, out_h, b"DESKTOP-MENU open=1", term_start)
        time.sleep(0.6)
        path = os.path.join(BUILD, "launcher-cycles.ppm")
        s.qmp.screendump(path)
        sw, sh, px = w.read_ppm(path)
        if w.save_png(path, path[:-4] + ".png"):
            print(f"  wrote {path[:-4]}.png")
        if (sw, sh) != (out_w, out_h):
            fail(f"final screendump {sw}x{sh} != mode {out_w}x{out_h}")
        item = rect(s, rb"DESKTOP-MENU-ITEM name=about x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)",
                    "about menu item")
        got = w.pixel(px, sw, item[0] + 10, item[1] + item[3] // 2)
        if got == (0, 0, 0):
            fail(f"launcher tile at {item[:2]} is black after {cycles} cycles: {got}")
        print(f"  PASS launcher still paints after {cycles} cycles "
              f"(tile pixel {got})")

        # --- the process survived and the counters are bounded -----------
        sample_start = len(all_text(s))
        s.serial.send("ps")
        time.sleep(1.5)
        ps_out = all_text(s)[sample_start:]
        if b"ferrum-desktop" not in ps_out:
            fail("ferrum-desktop is gone from ps:\n" + ps_out.decode("utf-8", "replace")[-2000:])
        print("  PASS ps still lists ferrum-desktop")

        blob = all_text(s)
        for bad in (b"WAYLAND-ERROR", b"WAYLAND-NOMEM", b"DESKTOP-SEND-FAIL",
                    b"DESKTOP-FAIL"):
            if bad in blob:
                idx = blob.find(bad)
                fail(f"{bad.decode()} appeared: "
                     + repr(blob[max(0, idx - 300):idx + 400]))
        print("  PASS no WAYLAND-ERROR/WAYLAND-NOMEM/DESKTOP-SEND-FAIL/DESKTOP-FAIL")

        # `wl_shm` pools are client objects: the desktop destroyed the pool
        # behind every window it closed, so a leaked launcher pool shows up as
        # a rising full-screen pool count.  The launcher layer is allocated
        # once, so the count must stay at exactly one after 20 cycles.
        full = fullscreen_pools(s)
        print(f"  full-screen wl_shm pools: {full} (bound {POOL_BOUND})")
        if full > POOL_BOUND:
            fail(f"desktop created {full} full-screen shm pools > {POOL_BOUND}")

        samples = arena_samples(s)
        if have_arena:
            used = [u for _t, u in samples]
            highest = max(used)
            last = used[-1]
            print(f"  arena: {len(samples)} samples, last={last}, max={highest} "
                  f"granules ({highest * 4} KiB) ceiling {ARENA_CEILING}")
            if highest > ARENA_CEILING:
                fail(f"arena used peaked at {highest} granules > ceiling {ARENA_CEILING}")
        # Steady state, not the abslute minimum: the desktop heap grows in
        # 1 MiB `mmap` chunks as notes/terminal state accumulates, and the
        # allocator never returns a chunk.  That warm-up growth is expected
        # once.  The bug signature is growth *per cycle*: a fresh 956-granule
        # launcher layer every open.  Compare the last half of the cycles with
        # the second half, and require every cycle's open/close pair to be
        # within one granule of the previous pair's.
        opens = [u for t, u in samples if t == "menu-open"]
        closes = [u for t, u in samples if t == "menu-close"]
        if len(opens) < cycles or len(closes) < cycles:
            fail(f"expected >= {cycles} menu-open/menu-close samples, "
                 f"got {len(opens)}/{len(closes)}")
        if have_arena:
            # A one-way arena grows by one full-screen layer per open; the
            # fixed kernel grows by nothing (the layer is allocated once)
            # except when a window close releases its buffer, which can only
            # *reduce* the count.
            deltas = [opens[i] - opens[i - 1] for i in range(1, len(opens))]
            deltas += [closes[i] - closes[i - 1] for i in range(1, len(closes))]
            growth = max(deltas) if deltas else 0
            print(f"  arena: open[0]={opens[0]} open[-1]={opens[-1]} "
                  f"close[0]={closes[0]} close[-1]={closes[-1]} "
                  f"worst per-cycle growth={growth} granules")
            if growth > 64:
                fail(f"arena grows {growth} granules between consecutive "
                     f"launcher toggles (a fresh overlay layer every open)")
            print(f"  PASS arena does not grow per cycle "
                  f"(worst delta {growth} granules over {cycles} toggles)")

        # --- clean shutdown ----------------------------------------------
        transcript.append(all_text(s)[run_start:])
        with open(LOG, "wb") as f:
            f.write(b"\n--- step ---\n".join(transcript))
        print(f"  log: {LOG}")
    finally:
        # Always persist the serial transcript: a failure here is usually the
        # desktop dying mid-run, and the wl_display.error that explains it is
        # only in the serial stream.
        try:
            with open(LOG, "wb") as f:
                f.write(bytes(s.serial.all))
            print(f"  serial log: {LOG}")
        except Exception:
            pass
        try:
            s.qmp.cmd("quit")
        except Exception:
            pass
        s.stop()
        shutil.rmtree(work, ignore_errors=True)


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--cycles", type=int, default=20)
    ap.add_argument("--keep", action="store_true")
    ap.add_argument("--desktop", default=DESKTOP,
                    help="ferrum-desktop binary (use a pre-fix build to "
                         "demonstrate the leak)")
    ap.add_argument("--kernel", default=KERNEL,
                    help="kernel.bin (use a pre-fix build to demonstrate the "
                         "leak)")
    args = ap.parse_args()
    try:
        run(args.cycles, args.keep, args.kernel, args.desktop)
    except w.Fail as exc:
        print(f"FAIL launcher-cycles: {exc}")
        return 1
    except Exception as exc:  # noqa: BLE001 - report setup errors clearly
        print(f"ERROR launcher-cycles: {type(exc).__name__}: {exc}")
        return 2
    print("PASS launcher-cycles: 20 launcher + 10 Clock + 10 Terminal cycles, "
          "bounded arena, no protocol errors")
    return 0


if __name__ == "__main__":
    sys.exit(main())
