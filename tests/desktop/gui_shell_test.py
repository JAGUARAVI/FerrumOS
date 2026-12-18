#!/usr/bin/env python3
"""FerrumOS `gui` shell command gate -- the acceptance test for the desktop.

`make test-desktop` proves the compositor and the desktop shell work when a
test harness spawns them directly from `/disk/bin`.  It does *not* prove the
thing a user actually does: boot the shipped image to a text console, type
`gui`, and get a desktop on the screen.  For a long time that gap hid a real
failure -- `gui` printed a compositor pid and a desktop pid while the screen
stayed on the text console, because the shipped boot has no virtio-gpu and
the compositor silently selected its headless path.

This gate uses the image exactly as shipped (`build/ferrum-bios.img`, no
injected binaries, no FFS2 edits) and the default QEMU machine the `make run`
target uses: q35 with the firmware VGA device and no virtio-gpu.  It proves:

  1. `gui` starts the pair: `gui: starting`, `gui: compositor pid`,
     `gui: socket bound`, `desktop: pid`;
  2. the compositor binds `/run/wayland-0` and reports a real scanout
     (`scanout=fb` on the firmware framebuffer, or `scanout=drm` when a DRM
     card is present);
  3. the desktop connects on that socket, creates xdg_toplevels and maps them
     (`DESKTOP-READY`, `WAYLAND-MAP`);
  4. the composed frame reaches the scanout: a QMP screendump contains the
     Ferrum Nocturne palette -- the floating top bar, an active workspace
     pill and the dock -- not a blank or text-only console;
  5. `gui --tiling` starts the same pair with the compositor's master/stack
     layout enabled (`WAYLAND-TILING enabled`).

`gui` is interactive: it deliberately blocks until the desktop exits, so this
gate never waits for the shell prompt after typing it.  It waits for the
desktop's own readiness markers and ends each boot by stopping QEMU.

Usage: tests/desktop/gui_shell_test.py [--keep]
"""

from __future__ import annotations

import argparse
import os
import re
import sys
import time

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
sys.path.insert(0, os.path.join(ROOT, "tests", "wayland"))
import wayland_test as w  # noqa: E402

BUILD = os.path.join(ROOT, "build")
BIOS = os.path.join(BUILD, "ferrum-bios.img")
LOG = os.path.join(BUILD, "gui-shell-test.log")

# Palette contract shared with user/desktop/theme.rs (Ferrum Nocturne).
ACCENT = (0x8A, 0xA9, 0xFF)
SURFACE0 = (0x16, 0x1B, 0x28)
SURFACE1 = (0x1D, 0x23, 0x33)
SURFACE2 = (0x26, 0x2E, 0x42)
TITLE_ON = (0x1D, 0x24, 0x36)


def fail(msg: str) -> None:
    raise w.Fail(msg)


def all_text(s) -> bytes:
    return bytes(s.serial.all)


def expect(s, marker: bytes, start: int = 0, timeout: float = 90) -> bytes:
    """Wait for a serial marker from the running guest."""
    end = time.time() + timeout
    while time.time() < end:
        data = all_text(s)
        idx = data.find(marker, start)
        if idx >= 0:
            return data[idx:]
        time.sleep(0.1)
    raise w.Fail(
        f"timeout waiting for {marker!r} after offset {start}: "
        f"{all_text(s)[start:][-3000:]!r}")


def expect_re(s, pattern: bytes, start: int = 0, timeout: float = 90):
    """Wait for a serial regex and return the match."""
    rx = re.compile(pattern)
    end = time.time() + timeout
    while time.time() < end:
        m = rx.search(all_text(s), start)
        if m is not None:
            return m
        time.sleep(0.1)
    raise w.Fail(
        f"timeout waiting for /{pattern!r}/ after offset {start}: "
        f"{all_text(s)[start:][-3000:]!r}")


def last_rect(s, pattern: bytes, what: str):
    """Return the last match of a desktop geometry log line, as a tuple."""
    latest = None
    for latest in re.finditer(pattern, all_text(s)):
        pass
    if latest is None:
        raise w.Fail(f"no {what} geometry line in the transcript")
    return tuple(int(v) for v in latest.groups())


def rgb(want, tol=16):
    """Predicate: the sampled pixel matches `want` within `tol` per channel."""
    wr, wg, wb = want

    def pred(r, g, b):
        return (abs(r - wr) <= tol and abs(g - wg) <= tol
                and abs(b - wb) <= tol)

    return pred


def dark(r, g, b):
    """Predicate: a dark wallpaper pixel (not the console's flat background)."""
    return r <= 48 and g <= 56 and b <= 92


def wait_frame(s, stage: str, checks, timeout: float = 90):
    """Poll QMP screendumps until every pixel check passes.

    The desktop paints its panel, pills, dock and wallpaper across several
    commits after `DESKTOP-READY`, and under tiling the compositor relayouts
    the toplevels a second time.  A single fixed sleep is therefore a race
    under TCG.  This polls like `wayland_test.wait_rgb` does: it returns as
    soon as the real frame is on the scanout and **fails** if the expected
    colours never appear, so a wrong frame can never pass.

    `checks` is a list of `(x, y, label, predicate)` where `predicate` takes
    the sampled `(r, g, b)`.
    """
    path = os.path.join(BUILD, f"gui-shell-{stage}.ppm")
    end = time.time() + timeout
    last = None
    bad = "no screendump taken"
    while time.time() < end:
        s.qmp.screendump(path)
        time.sleep(0.15)
        sw, sh, px = w.read_ppm(path)
        last = (sw, sh, px)
        bad = None
        for x, y, label, pred in checks:
            if x < 0 or y < 0 or x >= sw or y >= sh:
                bad = f"{label}: point ({x},{y}) outside {sw}x{sh}"
                break
            r, g, b = w.pixel(px, sw, x, y)
            if not pred(r, g, b):
                bad = f"{label} at ({x},{y}) is ({r},{g},{b})"
                break
        if bad is None:
            if w.save_png(path, path[:-4] + ".png"):
                print(f"  wrote {path[:-4]}.png")
            return sw, sh, px
        time.sleep(0.1)
    sw, sh, _ = last
    fail(f"{stage}: the expected frame never reached the scanout "
         f"({bad}); last screendump {sw}x{sh}")


def check_desktop(s, stage: str, out_w: int, out_h: int, transcript: list,
                  tiling: bool) -> None:
    """Require the real Ferrum Nocturne frame at the desktop's own geometry."""
    bar = last_rect(s, rb"DESKTOP-BAR x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)", "bar")
    pill1 = last_rect(s, rb"DESKTOP-PILL n=1 x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)", "pill 1")
    pill2 = last_rect(s, rb"DESKTOP-PILL n=2 x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)", "pill 2")

    checks = [
        # Floating bar body, below its rounded top edge.
        (bar[0] + 20, bar[1] + bar[3] - 3, "floating top bar", rgb(SURFACE0)),
        # Active/inactive workspace pills.
        (pill1[0] + 3, pill1[1] + 12, "active workspace pill", rgb(ACCENT)),
        (pill2[0] + 3, pill2[1] + 12, "inactive workspace pill", rgb(SURFACE1)),
    ]

    if tiling:
        gap, border = last_rect(
            s, rb"WAYLAND-TILING layout reason=\w+ ws=\d+ n=\d+ changed=\d+ "
               rb"gap=(-?\d+) border=(-?\d+) master=\d+", "tiling layout")
        # The compositor paints its tile borders *before* client surfaces, and
        # the desktop shell paints its own full-screen wallpaper, so the border
        # is covered.  The strong pixel evidence is the focused tiled
        # toplevel's own chrome at the tile origin: the desktop reports which
        # window has focus, and its titlebar sits at `x + 120, y + 16` inside
        # the configured tile.
        # `DESKTOP-FOCUS name=clock id=1` names the focused model; its id maps
        # to the `DESKTOP-WINDOW id=1 ... surface=N` record.
        focus = None
        for fm in re.finditer(
                rb"DESKTOP-FOCUS name=(\w+)(?: id=(\d+))?", all_text(s)):
            if fm.group(1) != b"none" and fm.group(2) is not None:
                focus = (fm.group(1), int(fm.group(2)))
        if focus is None:
            fail(f"{stage}: the desktop never reported a focused window id")
        name, model_id = focus
        wid = None
        for wm in re.finditer(
                rb"DESKTOP-WINDOW id=(\d+) name=\"([^\"]+)\" surface=(\d+) "
                rb"w=(\d+) h=(\d+)", all_text(s)):
            if int(wm.group(1)) == model_id:
                wid = int(wm.group(3))
        if wid is None:
            fail(f"{stage}: focused window {name!r} id={model_id} has no "
                 f"DESKTOP-WINDOW record")
        # Wait for the compositor's tiled-geometry record for the focused
        # surface.  The desktop creates the window floating and the surface
        # stays mapped while it is configured to the cell size, so there is
        # deliberately no second WAYLAND-MAP; WAYLAND-TILE is the record that
        # carries the real x/y/w/h after the layout.  Matching the tile height
        # avoids sampling the stale floating position.
        top = 48
        tm = re.search(rb"WAYLAND-TILING enabled gap=\d+ border=\d+ top=(\d+)",
                       all_text(s))
        if tm is not None:
            top = int(tm.group(1))
        tile_h = out_h - top - 2 * gap - 2 * border
        pat = (rb'WAYLAND-TILE client=0 toplevel=\d+ surface=%d '
               rb'title="[^"]*" ws=\d+ seq=\d+ x=(-?\d+) y=(-?\d+) '
               rb"w=(\d+) h=(\d+)" % wid)
        end = time.time() + 90
        wm = None
        while time.time() < end:
            found = None
            for found in re.finditer(pat, all_text(s)):
                if int(found.group(4)) == tile_h:
                    wm = found
            if wm is not None:
                break
            time.sleep(0.1)
        if wm is None:
            fail(f"{stage}: focused window surface {wid} never mapped at the "
                 f"tiled height {tile_h}: {all_text(s)[-2000:]!r}")
        wx, wy, ww, wh = (int(v) for v in wm.groups())
        checks.append(
            (wx + min(120, ww // 2), wy + 16,
             f"focused tiled titlebar ({name.decode()})", rgb(TITLE_ON, tol=10)))
        # Background gap strip at the left edge, outside every tile.
        checks.append((2, out_h // 2, "wallpaper gap strip", dark))
    else:
        dock = last_rect(s, rb"DESKTOP-DOCK x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)", "dock")
        dock_text = last_rect(
            s, rb"DESKTOP-DOCK-ITEM name=text x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)",
            "dock terminal item")
        checks += [
            (dock[0] + 10, dock[1] + 12, "floating dock body", rgb(SURFACE0)),
            (dock_text[0] + 3, dock_text[1] + 27, "dock terminal tile active",
             rgb(SURFACE2)),
            (20, out_h - 140, "wallpaper", dark),
        ]

    transcript.append(all_text(s))
    sw, sh, _ = wait_frame(s, stage, checks)
    if (sw, sh) != (out_w, out_h):
        fail(f"{stage}: screendump {sw}x{sh} != compositor mode {out_w}x{out_h}")


def check_toplevels(s, stage: str, transcript: list, require_titles: bool) -> None:
    """Require at least one mapped xdg_toplevel with real chrome pixels."""
    maps = list(re.finditer(
        rb"DESKTOP-WINDOW id=\d+ name=\"([^\"]+)\" surface=(\d+) w=(\d+) h=(\d+)",
        all_text(s)))
    if not maps:
        fail(f"{stage}: desktop reported no windows")
    title, sid, cw, ch = maps[-1].groups()
    sid = int(sid)
    if require_titles:
        titles = {m.group(1).decode() for m in maps}
        if "Clock" not in titles:
            fail(f"{stage}: the default Clock toplevel is missing: {titles!r}")
    # The desktop reports its windows before their first buffer commit; the
    # commit/map follows `DESKTOP-FOCUS-FLUSH`.  Wait for *this surface's* map:
    # the output wallpaper maps first, so waiting for any map would accept a
    # frame with no window at all.
    pat = (rb"WAYLAND-MAP client=0 surface=%d x=(-?\d+) y=(-?\d+) "
           rb"w=(\d+) h=(\d+)" % sid)
    end = time.time() + 90
    mm = None
    while time.time() < end:
        # A surface can be mapped more than once; the final map is where it
        # lives now (under `--tiling` the toplevel is re-mapped at the tile
        # origin after the floating placement).
        found = None
        for found in re.finditer(pat, all_text(s)):
            pass
        if found is not None:
            mm = found
            break
        time.sleep(0.1)
    if mm is None:
        fail(f"{stage}: window {title!r} surface {sid} never mapped: "
             f"{all_text(s)[-2000:]!r}")
    x, y, mw, mh = (int(v) for v in mm.groups())
    transcript.append(all_text(s))
    # The titlebar's left end is chrome; its centre carries the centred title
    # string -- light text -- so sample the left, away from the glyphs.  Poll
    # until the window's own frame is on the scanout.
    wait_frame(s, stage + "-window",
               [(x + 12, y + 16, "focused titlebar", rgb(TITLE_ON))])
    print(f"  PASS {stage}: toplevel {title.decode()} at {x},{y} {mw}x{mh} "
          f"+ chrome pixels")


def run_session(s, tiling: bool, transcript: list, tag: str) -> None:
    """Boot, type `gui`, and prove the desktop reached the scanout."""
    boot = s.serial.read_until(b"ferrum:/# ", 240)
    transcript.append(boot)
    if b"FerrumOS" not in boot:
        fail(f"{tag}: kernel did not boot")

    start = len(s.serial.all)
    s.serial.send("gui --tiling" if tiling else "gui")

    # 1. `gui` names each stage it starts.  A failure here says exactly which
    #    stage broke, instead of the silent stall this gate was written for.
    expect(s, b"gui: starting /bin/wayland-native", start, 120)
    expect(s, b"gui: compositor pid ", start, 120)
    expect(s, b"gui: waiting for /run/wayland-0", start, 120)
    expect(s, b"gui: socket bound, starting /bin/ferrum-desktop", start, 120)
    print(f"  PASS {tag}: gui starts the compositor and the desktop")

    # 2. The compositor bound its socket and picked a real scanout.  `scanout=fb`
    #    is the firmware framebuffer -- the only display on this boot.  `none`
    #    would mean the desktop is invisible even though both processes ran.
    ready = expect_re(
        s, rb"WAYLAND-READY socket=/run/wayland-0 mode=(\d+)x(\d+) abi=native "
           rb"drm=(\d+) scanout=(\w+)", start, 180)
    out_w, out_h = int(ready.group(1)), int(ready.group(2))
    drm, scanout = ready.group(3), ready.group(4)
    if scanout not in (b"fb", b"drm"):
        fail(f"{tag}: compositor has no scanout (scanout={scanout.decode()}); "
             "the desktop cannot reach the screen")
    if out_w < 640 or out_h < 480:
        fail(f"{tag}: compositor mode {out_w}x{out_h} too small")
    if scanout == b"fb":
        # The firmware framebuffer path is the one this gate exists for; it
        # must say so, and it must not claim a DRM page-flip path.
        if drm != b"0":
            fail(f"{tag}: fb scanout reported drm={drm.decode()}, want 0")
        expect(s, b"WAYLAND-FBSCANOUT ", start, 60)
    else:
        if drm != b"1":
            fail(f"{tag}: DRM scanout reported drm={drm.decode()}, want 1")
        expect(s, b"WAYLAND-DRM card0 ", start, 60)
    if not tiling:
        if b"WAYLAND-TILING enabled" in all_text(s)[start:]:
            fail(f"{tag}: tiling is enabled without --tiling")
    else:
        expect(s, b"WAYLAND-TILING enabled", start, 60)
    print(f"  PASS {tag}: compositor {out_w}x{out_h} on {scanout.decode()} "
          f"scanout, socket bound {'(tiling)' if tiling else ''}")

    # 3. The desktop started, connected and mapped real xdg_toplevels.
    expect(s, b"desktop: pid ", start, 180)
    expect(s, b"DESKTOP-CONNECTED socket=/run/wayland-0", start, 180)
    expect(s, b"DESKTOP-READY ", start, 240)
    if b"DESKTOP-FAIL" in all_text(s)[start:]:
        fail(f"{tag}: desktop reported failure: "
             f"{all_text(s)[start:][-2500:]!r}")
    expect(s, b"WAYLAND-MAP client=0 surface=", start, 120)
    # Wait for the first full focus flush so the frame is settled.
    expect(s, b"DESKTOP-FOCUS-FLUSH name=", start, 120)
    print(f"  PASS {tag}: desktop pid connects, opens xdg_toplevels, maps them")

    if tiling:
        # Wait for the compositor to adopt the desktop's toplevels into the
        # master/stack layout and reconfigure them to the tiled cell size.
        # `test-wayland-tiling` proves the layout/border/focus details; this
        # leg proves the flag reached the compositor and the tiled desktop is
        # what reaches the scanout.
        expect_re(s, rb"WAYLAND-TILING layout reason=\w+ ws=\d+ n=\d+ "
                      rb"changed=\d+ gap=(-?\d+) border=(-?\d+) master=\d+",
                  0, 90)
        gap, border = last_rect(
            s, rb"WAYLAND-TILING layout reason=\w+ ws=\d+ n=\d+ changed=\d+ "
               rb"gap=(-?\d+) border=(-?\d+) master=\d+", "tiling layout")
        if border <= 0:
            fail(f"{tag}: tiling border is {border}, want > 0")
        top = 48
        tm = re.search(rb"WAYLAND-TILING enabled gap=\d+ border=\d+ top=(\d+)",
                       all_text(s))
        if tm is not None:
            top = int(tm.group(1))
        tile_w = out_w - 2 * gap - 2 * border
        tile_h = out_h - top - 2 * gap - 2 * border
        expect_re(s, rb"WAYLAND-CONFIGURE client=0 toplevel=\d+ xdg=\d+ "
                      rb"serial=\d+ %dx%d states=\[\]" % (tile_w, tile_h),
                  0, 90)
        # The desktop must still be running with its windows present.
        if b"DESKTOP-FAIL" in all_text(s)[start:]:
            fail(f"{tag}: desktop failed under tiling")
        print(f"  PASS {tag}: desktop toplevels tiled to {tile_w}x{tile_h} "
              f"(gap={gap} border={border})")
    else:
        if b"WAYLAND-TILING enabled" in all_text(s)[start:]:
            fail(f"{tag}: tiling layout was enabled without --tiling")
        check_toplevels(s, tag, transcript, require_titles=True)

    # 4. The composed desktop -- not the text console -- is on the scanout.
    #    `check_desktop` polls the QMP screendump until the real panel is
    #    present, so a slow first frame cannot fail or falsely pass this.
    check_desktop(s, tag, out_w, out_h, transcript, tiling)
    print(f"  PASS {tag}: Ferrum Nocturne bar/pills/desktop chrome reach the "
          f"{out_w}x{out_h} scanout (QMP pixels)")

    # 5. The console must not paint over the GUI.  Both kernel and userspace
    #    logs keep flowing to serial; none of them may land in the frame.  Wait
    #    a few seconds (the desktop's clock tick repaints the bar) and require
    #    the bar body to still be there.
    #
    #    `gui` blocks in its desktop wait, so typed text goes to the focused
    #    Wayland surface, not the kernel line editor.  Do not assert a prompt.
    time.sleep(3.0)
    bar = last_rect(s, rb"DESKTOP-BAR x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)", "bar")
    wait_frame(s, tag + "-stable",
               [(bar[0] + 20, bar[1] + bar[3] - 3, "bar after settling",
                 rgb(SURFACE0))])
    print(f"  PASS {tag}: desktop frame survives additional serial output")


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--keep", action="store_true", help="keep temp session dirs")
    args = ap.parse_args()

    if not os.path.exists(BIOS):
        print(f"missing {BIOS}; run make", file=sys.stderr)
        return 2

    transcript: list[bytes] = []
    failures: list[str] = []
    try:
        print("== gui from a CLI-only boot on the shipped image ==")
        s = w.Session(BIOS, virtio=False, keep=args.keep)
        try:
            s.start()
            run_session(s, tiling=False, transcript=transcript, tag="gui")
        except Exception as exc:
            failures.append(f"gui: {exc}")
        finally:
            transcript.append(all_text(s))
            s.stop()

        print("== gui --tiling from a CLI-only boot ==")
        s = w.Session(BIOS, virtio=False, keep=args.keep)
        try:
            s.start()
            run_session(s, tiling=True, transcript=transcript, tag="gui --tiling")
        except Exception as exc:
            failures.append(f"gui --tiling: {exc}")
        finally:
            transcript.append(all_text(s))
            s.stop()
    finally:
        try:
            with open(LOG, "wb") as f:
                for part in transcript:
                    f.write(part)
        except OSError:
            pass

    if failures:
        for f in failures:
            print(f"  FAIL {f}")
        print(f"  log: {LOG}")
        print("GUI-SHELL: FAIL")
        return 1
    print("  PASS gui: compositor + socket + desktop + mapped toplevel + QMP pixels")
    print("  PASS gui --tiling: master/stack layout enabled for the session")
    print(f"  log: {LOG}")
    print("GUI-SHELL: PASS")
    return 0


if __name__ == "__main__":
    sys.exit(main())
