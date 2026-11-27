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


def wait_commit_after_layout(s, layouts: int, timeout: float = 60) -> None:
    """Wait until a `WAYLAND-COMMIT` follows the Nth tiling layout record."""
    end = time.time() + timeout
    while time.time() < end:
        data = all_text(s)
        found = 0
        pos = 0
        while True:
            m = re.search(rb"WAYLAND-TILING layout reason=\w+", data[pos:])
            if m is None:
                break
            found += 1
            pos += m.end()
            if found >= layouts:
                if b"WAYLAND-COMMIT client=0 surface=" in data[pos:]:
                    return
                break
        time.sleep(0.1)
    raise w.Fail(f"no commit after tiling layout #{layouts}: "
                 f"{all_text(s)[-2500:]!r}")


def wait_bar_commit_after(s, anchor: bytes, out_w: int,
                          timeout: float = 60) -> None:
    """Wait for a full-width panel commit after `anchor`.

    The shell repaints its bar several times during startup (initial layout,
    focus, and the first tick), so a commit that merely exists is not enough
    evidence that the *final* panel was painted.  Anchoring on the desktop's
    own `DESKTOP-READY` record and then waiting for a panel-height commit
    makes the sampled frame the shell's bar.
    """
    pat = (rb"WAYLAND-COMMIT client=0 surface=\d+ buffer=\d+ %dx(\d+) " % out_w)
    end = time.time() + timeout
    while time.time() < end:
        data = all_text(s)
        idx = data.find(anchor)
        if idx < 0:
            time.sleep(0.1)
            continue
        for mm in re.finditer(pat, data[idx:]):
            if 16 <= int(mm.group(1)) <= 96:
                return
        time.sleep(0.1)
    raise w.Fail(f"no {out_w}-wide bar commit after {anchor!r}: "
                 f"{all_text(s)[-2500:]!r}")


def wait_bar_commit(s, out_w: int, layouts: int,
                    timeout: float = 60) -> None:
    """Wait until the shell's top bar surface has committed.

    The bar is a full-width `wl_surface` (its height is the panel height,
    larger than the floating bar rect inside it), so match on width only and
    take any small height below the output.

    `layouts` is the number of `WAYLAND-TILING layout` records that must
    precede the commit.  Pass 0 for the floating session, which has no tiling
    records at all.
    """
    pat = (rb"WAYLAND-COMMIT client=0 surface=\d+ buffer=\d+ %dx(\d+) " % out_w)
    end = time.time() + timeout
    while time.time() < end:
        data = all_text(s)
        pos = 0
        if layouts > 0:
            found = 0
            while True:
                m = re.search(rb"WAYLAND-TILING layout reason=\w+", data[pos:])
                if m is None:
                    pos = len(data)
                    break
                found += 1
                pos += m.end()
                if found >= layouts:
                    break
        for mm in re.finditer(pat, data[pos:]):
            # Panel-scale surface: taller than a window title strip, far
            # shorter than a toplevel.
            if 16 <= int(mm.group(1)) <= 96:
                return
        time.sleep(0.1)
    raise w.Fail(f"no {out_w}-wide bar commit after tiling layout "
                 f"#{layouts}: {all_text(s)[-2500:]!r}")


def wait_commit(s, sid: int, start: int, timeout: float = 60) -> None:
    """Wait until the compositor has composited a commit for `sid`."""
    pat = rb"WAYLAND-COMMIT client=0 surface=%d buffer=\d+ " % sid
    end = time.time() + timeout
    while time.time() < end:
        if re.search(pat, all_text(s)[start:]):
            return
        time.sleep(0.1)
    raise w.Fail(
        f"no WAYLAND-COMMIT for surface {sid} after {start}: "
        f"{all_text(s)[start:][-2500:]!r}")


def last_rect(s, pattern: bytes, what: str):
    """Return the last match of a desktop geometry log line, as a tuple."""
    latest = None
    for latest in re.finditer(pattern, all_text(s)):
        pass
    if latest is None:
        raise w.Fail(f"no {what} geometry line in the transcript")
    return tuple(int(v) for v in latest.groups())


def screen(s, name: str):
    path = os.path.join(BUILD, f"gui-shell-{name}.ppm")
    s.qmp.screendump(path)
    time.sleep(0.25)
    sw, sh, px = w.read_ppm(path)
    if w.save_png(path, path[:-4] + ".png"):
        print(f"  wrote {path[:-4]}.png")
    return sw, sh, px


def pixel(px, sw, x, y):
    return w.pixel(px, sw, x, y)


def check(px, sw, sh, x, y, want, label, tol=16) -> None:
    if x < 0 or y < 0 or x >= sw or y >= sh:
        fail(f"{label}: point ({x},{y}) outside {sw}x{sh}")
    r, g, b = pixel(px, sw, x, y)
    wr, wg, wb = want
    if abs(r - wr) > tol or abs(g - wg) > tol or abs(b - wb) > tol:
        fail(f"{label} at ({x},{y}) is ({r},{g},{b}), want {want}")


def check_dark(px, sw, sh, x, y, label) -> None:
    r, g, b = pixel(px, sw, x, y)
    if r > 48 or g > 56 or b > 92:
        fail(f"{label} at ({x},{y}) is not a dark wallpaper pixel: ({r},{g},{b})")


def check_desktop(s, stage: str, out_w: int, out_h: int, transcript: list,
                  tiling: bool) -> None:
    """Require the real Ferrum Nocturne frame at the desktop's own geometry.

    The desktop paints its bar, pills and wallpaper across several commits
    after `DESKTOP-READY`.  Sampling immediately can catch a half-drawn frame,
    so this waits for the panel surfaces to have committed (and, under tiling,
    for the tile-sized toplevel commits) before taking one screendump and
    checking every point on it.
    """
    bar = last_rect(s, rb"DESKTOP-BAR x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)", "bar")
    pill1 = last_rect(s, rb"DESKTOP-PILL n=1 x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)", "pill 1")
    pill2 = last_rect(s, rb"DESKTOP-PILL n=2 x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)", "pill 2")
    gap = border = top = 0
    if tiling:
        gap, border = last_rect(
            s, rb"WAYLAND-TILING layout reason=\w+ ws=\d+ n=\d+ changed=\d+ "
               rb"gap=(-?\d+) border=(-?\d+) master=\d+", "tiling layout")
        top = 48
        tm = re.search(rb"WAYLAND-TILING enabled gap=\d+ border=\d+ top=(\d+)",
                       all_text(s))
        if tm is not None:
            top = int(tm.group(1))
        # Wait until the tiled toplevels have committed at tile height.
        end = time.time() + 60
        tiled = []
        while time.time() < end:
            tile_h = out_h - top - 2 * gap - 2 * border
            tiled = re.findall(
                rb"WAYLAND-COMMIT client=0 surface=\d+ buffer=\d+ \d+x%d "
                % tile_h, all_text(s))
            if len(tiled) >= 3:
                break
            time.sleep(0.1)
        if len(tiled) < 3:
            fail(f"{stage}: only {len(tiled)} tile-height commits; tiled "
                 f"content never reached the scanout")
        time.sleep(1.0)
    else:
        # Wait for a full-width bar commit before sampling the panel.
        wait_bar_commit_after(s, b"DESKTOP-READY ", out_w)
        time.sleep(0.6)

    transcript.append(all_text(s))
    sw, sh, px = screen(s, stage)
    if (sw, sh) != (out_w, out_h):
        fail(f"{stage}: screendump {sw}x{sh} != compositor mode {out_w}x{out_h}")

    # Floating bar body, below its rounded top edge.
    check(px, sw, sh, bar[0] + 20, bar[1] + bar[3] - 3, SURFACE0,
          f"{stage}: floating top bar")
    # Active/inactive workspace pills.
    check(px, sw, sh, pill1[0] + 3, pill1[1] + 12, ACCENT,
          f"{stage}: active workspace pill")
    check(px, sw, sh, pill2[0] + 3, pill2[1] + 12, SURFACE1,
          f"{stage}: inactive workspace pill")

    if tiling:
        # Tiling covers the floating dock with tiles.  Sample the tiled content
        # itself and the background gap strip at the left edge.
        inner_x, inner_y = gap + border + 40, top + gap + border + 80
        check_dark(px, sw, sh, inner_x, inner_y,
                   f"{stage}: tiled desktop content")
        check_dark(px, sw, sh, 2, out_h // 2, f"{stage}: wallpaper gap strip")
        return

    dock = last_rect(s, rb"DESKTOP-DOCK x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)", "dock")
    dock_text = last_rect(
        s, rb"DESKTOP-DOCK-ITEM name=text x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)",
        "dock terminal item")
    # Floating dock body and its active app tile.
    check(px, sw, sh, dock[0] + 10, dock[1] + 12, SURFACE0,
          f"{stage}: floating dock body")
    check(px, sw, sh, dock_text[0] + 3, dock_text[1] + 27, SURFACE2,
          f"{stage}: dock terminal tile active")
    # Desktop wallpaper is dark, not the console's near-black background.
    check_dark(px, sw, sh, 20, out_h - 140, f"{stage}: wallpaper")


def wait_commit(s, sid: int, start: int, timeout: float = 60) -> None:
    """Wait until the compositor has composited a commit for `sid`."""
    pat = rb"WAYLAND-COMMIT client=0 surface=%d buffer=\d+ " % sid
    end = time.time() + timeout
    while time.time() < end:
        if re.search(pat, all_text(s)[start:]):
            return
        time.sleep(0.1)
    raise w.Fail(
        f"no WAYLAND-COMMIT for surface {sid} after {start}: "
        f"{all_text(s)[start:][-2500:]!r}")


def last_rect(s, pattern: bytes, what: str):
    """Return the last match of a desktop geometry log line, as a tuple."""
    latest = None
    for latest in re.finditer(pattern, all_text(s)):
        pass
    if latest is None:
        raise w.Fail(f"no {what} geometry line in the transcript")
    return tuple(int(v) for v in latest.groups())


def screen(s, name: str):
    path = os.path.join(BUILD, f"gui-shell-{name}.ppm")
    s.qmp.screendump(path)
    time.sleep(0.25)
    sw, sh, px = w.read_ppm(path)
    if w.save_png(path, path[:-4] + ".png"):
        print(f"  wrote {path[:-4]}.png")
    return sw, sh, px


def pixel(px, sw, x, y):
    return w.pixel(px, sw, x, y)


def check(px, sw, sh, x, y, want, label, tol=16) -> None:
    if x < 0 or y < 0 or x >= sw or y >= sh:
        fail(f"{label}: point ({x},{y}) outside {sw}x{sh}")
    r, g, b = pixel(px, sw, x, y)
    wr, wg, wb = want
    if abs(r - wr) > tol or abs(g - wg) > tol or abs(b - wb) > tol:
        fail(f"{label} at ({x},{y}) is ({r},{g},{b}), want {want}")


def check_dark(px, sw, sh, x, y, label) -> None:
    r, g, b = pixel(px, sw, x, y)
    if r > 48 or g > 56 or b > 92:
        fail(f"{label} at ({x},{y}) is not a dark wallpaper pixel: ({r},{g},{b})")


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
    if require_titles:
        titles = {m.group(1).decode() for m in maps}
        if "Clock" not in titles:
            fail(f"{stage}: the default Clock toplevel is missing: {titles!r}")
    # The desktop creates its toplevels during startup; the first commit for
    # this surface lands *after* DESKTOP-READY.  Wait for it so the screenshot
    # samples a composited window, not the wallpaper it replaced.
    wait_commit(s, sid, 0)
    transcript.append(all_text(s))
    time.sleep(0.4)
    sw, sh, px = screen(s, stage + "-window")
    # The titlebar's left end is chrome; its centre carries the centred title
    # string -- light text -- so sample the left, away from the glyphs.
    check(px, sw, sh, x + 12, y + 16, TITLE_ON,
          f"{stage}: focused titlebar")
    print(f"  PASS {stage}: toplevel {title.decode()} at {x},{y} {mw}x{mh} + chrome pixels")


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
        # The relayout is a full repaint.  Wait for a composited commit that
        # follows the tile configure before any screenshot, or the frame can
        # be a half-tiled intermediate.
        layouts = len(list(re.finditer(
            rb"WAYLAND-TILING layout reason=\w+", all_text(s))))
        wait_commit_after_layout(s, layouts)
        # The shell's own bar and the two toplevels each repaint after the
        # relayout; wait until the bar surface has committed too, so the
        # workspace pills are not sampled from a stale frame.
        wait_bar_commit(s, out_w, layouts)
        time.sleep(0.8)
        # The desktop must still be running with its windows present.
        if b"DESKTOP-FAIL" in all_text(s)[start:]:
            fail(f"{tag}: desktop failed under tiling")
        print(f"  PASS {tag}: desktop toplevels tiled to {tile_w}x{tile_h} "
              f"(gap={gap} border={border})")
    else:
        if b"WAYLAND-TILING enabled" in all_text(s)[start:]:
            fail(f"{tag}: tiling layout was enabled without --tiling")
        check_toplevels(s, tag, transcript, require_titles=True)
        # Wait for a full-width bar commit that follows DESKTOP-READY, so the
        # panel being sampled is the shell's painted bar, not the compositor's
        # initial clear.
        wait_bar_commit_after(s, b"DESKTOP-READY ", out_w)
        time.sleep(0.8)

    # 4. The composed desktop -- not the text console -- is on the scanout.
    check_desktop(s, tag, out_w, out_h, transcript, tiling)
    print(f"  PASS {tag}: Ferrum Nocturne bar/pills/desktop chrome reach the "
          f"{out_w}x{out_h} scanout (QMP pixels)")

    # 5. The console must not paint over the GUI.  Both kernel and userspace
    #    logs keep flowing to serial; none of them may land in the frame.  The
    #    palette checks above already sampled the bar; re-sample after a pause
    #    to prove the frame is still there and not overwritten by console text.
    #
    #    `gui` blocks in its desktop wait, so typed text goes to the focused
    #    Wayland surface, not the kernel line editor.  Do not assert a prompt.
    time.sleep(3.0)
    sw, sh, px = screen(s, tag + "-stable")
    check(px, sw, sh, out_w // 2, 20, SURFACE0,
          f"{tag}: bar still intact after the desktop settled", tol=20)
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
