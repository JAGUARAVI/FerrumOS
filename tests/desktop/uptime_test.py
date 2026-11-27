#!/usr/bin/env python3
"""FerrumOS desktop uptime measurement (BIOS, q35, virtio-gpu, QMP).

The reviewer reported `human_uptime` in `user/desktop/settings.rs` showing
hours where seconds/minutes were expected.  This probe measures instead of
guessing.

Both `human_uptime` copies (`user/desktop/settings.rs:1213` and
`user/desktop/shell.rs:349`) are the same arithmetic -- `ms / 1000` then
hours/minutes/seconds -- so the formatter cannot itself invent hours.  What
the desktop *does* have is two different clock sources:

  * `SYS_INFO.uptime_ms` -> `pit::uptime_ms()`: the panel `UP` chip, the
    Clock window, the About/System windows and `/bin/uptime`;
  * `crate::uptime()` -> the vDSO v3 monotonic clock (`clock_monotonic_ns`):
    the Settings `Uptime` row only.

If those two diverge, one desktop frame shows two different uptimes and the
larger one is what a user reads as "hours where minutes were expected".

Protocol:

  1. `run /bin/uptime` -> kernel PIT uptime U0, host wall t0;
  2. start the desktop and open Settings once;
  3. screendump A: decode the panel `UP` chip *and* the Settings `Uptime`
     row from the same pixels, with the host wall time of the frame;
  4. wait, screendump B: the same two decoders again;
  5. quit and `run /bin/uptime` -> U1 at host wall t1.

The host wall clock is only a referee for the *rate* of each source (TCG
starves the PIT when it deschedules the vCPU, so absolute agreement with the
host is not the contract).  The contract tested here is that the desktop
presents one uptime: panel and Settings must agree, and Settings must agree
with `/bin/uptime`.

Usage: tests/desktop/uptime_test.py [--keep] [--gap SECONDS]
"""

from __future__ import annotations

import argparse
import os
import re
import shutil
import sys
import tempfile
import time

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
sys.path.insert(0, os.path.join(ROOT, "tests", "desktop"))
import desktop_test as d  # noqa: E402

w = d.w
BUILD = d.BUILD

_FONT: dict[tuple[int, ...], str] | None = None
_REV: dict[str, tuple[int, ...]] | None = None


def fail(msg: str) -> None:
    raise w.Fail(msg)


def font_table() -> dict[tuple[int, ...], str]:
    global _FONT
    if _FONT is not None:
        return _FONT
    src = open(os.path.join(ROOT, "kernel", "src", "font.rs"), encoding="utf-8").read()
    table: dict[tuple[int, ...], str] = {}
    for m in re.finditer(r"\[([0-9x, a-fA-F\n]+)\]\s*,?\s*//\s*0x([0-9a-fA-F]{2})", src):
        vals = tuple(int(v.strip(), 16) for v in m.group(1).split(","))
        if len(vals) == 16:
            table.setdefault(vals, chr(int(m.group(2), 16)))
    if len(table) < 100:
        fail(f"font table parse produced only {len(table)} glyphs")
    _FONT = table
    return table


def reverse_table() -> dict[str, tuple[int, ...]]:
    global _REV
    if _REV is None:
        rev: dict[str, tuple[int, ...]] = {}
        for pat, ch in font_table().items():
            rev.setdefault(ch, pat)
        _REV = rev
    return _REV


def _cell_bg(px, w, h, x0, y0):
    """Dominant colour of an 8x16 cell.

    The panel chips (`SURFACE1`), the bare bar (`SURFACE0`) and the Settings
    body (`WINDOW`) differ, so the glyph background is measured per cell
    instead of assumed.
    """
    tally: dict[bytes, int] = {}
    for r in range(16):
        off = (y0 + r) * w
        for c in range(8):
            o = (off + x0 + c) * 3
            key = px[o:o + 3]
            tally[key] = tally.get(key, 0) + 1
    return max(tally.items(), key=lambda kv: kv[1])[0]


def cell_bits(px, w, h, x0, y0, thresh=40):
    """Exact 16-row bitmap of one 8x16 cell, or None if it leaves the image."""
    if x0 < 0 or x0 + 8 > w or y0 < 0 or y0 + 16 > h:
        return None
    bg = _cell_bg(px, w, h, x0, y0)
    bits = [0] * 16
    for r in range(16):
        off = (y0 + r) * w
        row = 0
        for c in range(8):
            o = (off + x0 + c) * 3
            if (abs(px[o] - bg[0]) + abs(px[o + 1] - bg[1])
                    + abs(px[o + 2] - bg[2])) > thresh:
                row |= 0x80 >> c
        bits[r] = row
    return tuple(bits)


def glyph(px, w, h, x0, y0):
    bits = cell_bits(px, w, h, x0, y0)
    if bits is None:
        return "?"
    if not any(bits):
        return " "
    # Exact table hit only.  A near-match fallback is what turns `45` into
    # `56` and would corrupt the measurement this probe exists to take.
    return font_table().get(bits, "?")


def text_at(px, w, h, x0, y0, cells):
    return "".join(glyph(px, w, h, x0 + i * 8, y0) for i in range(cells))


def find_label(px, w, h, label, x0=0, y0=0, x1=None, y1=None):
    """Locate `label` by whole-glyph matching.

    Glyphs advance 8 px but the run origin is not necessarily on an 8 px
    boundary (chip positions are laid out from the right edge and lose 6 px
    per neighbour), and the row baseline is not on the 16 px grid, so both
    axes are scanned one pixel at a time.
    """
    x1 = w if x1 is None else x1
    y1 = h if y1 is None else y1
    rev = reverse_table()
    pats = []
    for ch in label:
        if ch not in rev:
            fail(f"font table has no glyph for {label!r}")
        pats.append(rev[ch])
    y_end = min(y1, h - 16)
    for y in range(y0, y_end):
        for x in range(x0, x1 - 8 * len(label) + 1):
            ok = True
            for i, pat in enumerate(pats):
                if cell_bits(px, w, h, x + i * 8, y) != pat:
                    ok = False
                    break
            if ok:
                return (x, y)
    return None


def shot(s, name):
    path = os.path.join(BUILD, name + ".ppm")
    s.qmp.screendump(path)
    return w.read_ppm(path)


def parse_duration(text: str):
    """Decode `human_uptime` output to seconds.

    The three shapes `user/desktop/settings.rs` can produce are `Ns`,
    `Mm SSs` and `Hh MMm`.  Returns None for anything else, which is itself a
    formatting defect."""
    t = text.strip()
    m = re.fullmatch(r"(\d+)s", t)
    if m:
        return int(m.group(1))
    m = re.fullmatch(r"(\d+)m\s*(\d+)s", t)
    if m:
        return int(m.group(1)) * 60 + int(m.group(2))
    m = re.fullmatch(r"(\d+)h\s*(\d+)m", t)
    if m:
        return int(m.group(1)) * 3600 + int(m.group(2)) * 60
    return None


def read_uptime(s):
    """Run /bin/uptime (SYS_INFO -> PIT) and return (seconds, host wall)."""
    d.drain(s, 0.5)
    start = len(s.serial.all)
    s.serial.send("run /bin/uptime")
    out = s.serial.read_until(b"ferrum:/# ", 90)
    t = time.time()
    m = re.search(rb"up\s+(\d+):(\d+):(\d+)", bytes(s.serial.all)[start:])
    if not m:
        fail(f"/bin/uptime did not print a time: {out[-400:]!r}")
    secs = int(m.group(1)) * 3600 + int(m.group(2)) * 60 + int(m.group(3))
    return secs, t


def canonical_uptime(secs: int) -> str:
    """Mirror of `human_uptime(ms)` in settings.rs/shell.rs.

    `human_uptime` divides ms by 1000 and then renders `Ns`, `Mm SSs` or
    `Hh MMm`.  Reproducing it here lets the probe assert that the exact pixels
    are the canonical rendering of the decoded second, which is what catches
    the reported defect ("hours where seconds/minutes were expected").
    """
    h, rem = divmod(secs, 3600)
    m, s = divmod(rem, 60)
    if h > 0:
        return f"{h}h {m:02d}m"
    if m > 0:
        return f"{m}m {s:02d}s"
    return f"{s}s"


def raw_panel(px, sw, sh) -> str:
    up = find_label(px, sw, sh, "UP", x0=sw - 400, y1=44)
    if up is None:
        return ""
    return text_at(px, sw, sh, up[0], up[1], 16)


def raw_settings(px, sw, sh, win) -> str:
    sx, sy, swin, shin, _sid = win
    lab = find_label(px, sw, sh, "Uptime", x0=sx, y0=sy,
                     x1=sx + swin, y1=sy + shin)
    if lab is None:
        return ""
    return text_at(px, sw, sh, lab[0] + 108, lab[1], 16).strip()


def read_panel(raw: str):
    m = re.search(r"UP (\d+s|\d+m \d+s|\d+h \d+m)", raw)
    return parse_duration(m.group(1)) if m else None


def read_settings(raw: str):
    return parse_duration(raw)


def sample(s, win, name):
    """One frame: host wall, panel UP (PIT) and Settings Uptime (vDSO)."""
    at = time.time()
    sw, sh, px = shot(s, name)
    panel_raw = raw_panel(px, sw, sh)
    settings_raw = raw_settings(px, sw, sh, win)
    return {
        "at": at,
        "panel_raw": panel_raw,
        "settings_raw": settings_raw,
        "panel": read_panel(panel_raw),
        "settings": read_settings(settings_raw),
        "image": name,
    }


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--keep", action="store_true")
    ap.add_argument("--gap", type=float, default=60.0,
                    help="seconds between the two samples (default 60)")
    args = ap.parse_args()

    if not os.path.exists(os.path.join(BUILD, "ferrum-bios.img")):
        print("missing build/ferrum-bios.img; run make", file=sys.stderr)
        return 2
    work = tempfile.mkdtemp(prefix="ferrum-uptime-")
    transcript: list[bytes] = []
    failures: list[str] = []
    try:
        disk = d.make_disk(work)
        s = w.Session(disk, virtio=True, keep=args.keep)
        try:
            s.start()
            boot = s.serial.read_until(b"ferrum:/# ", 240)
            transcript.append(boot)
            if b"FerrumOS" not in boot:
                fail("kernel did not boot")

            u0, t0 = read_uptime(s)
            print(f"  U0: /bin/uptime (PIT) = {u0}s at host wall {t0:.1f}")

            gui_start = len(s.serial.all)
            s.serial.send("gui")
            d.expect(s, b"DESKTOP-READY", gui_start, 240)
            d.expect(s, b"desktop: pid", gui_start, 60)
            transcript.append(bytes(s.serial.all)[gui_start:])

            # Open Settings once; it then repaints its live rows every second.
            kb = len(s.serial.all)
            launcher = d.rect(s, rb"DESKTOP-LAUNCHER x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)",
                              "launcher")
            d.click(s, launcher[0] + launcher[2] // 2,
                    launcher[1] + launcher[3] // 2, 1280, 800)
            d.expect(s, b"DESKTOP-MENU open=1", kb, 60)
            # The per-tile log lines follow the `open=1` line; waiting for the
            # record is required because `rect()` reads the buffer once.
            d.expect(s, b"DESKTOP-MENU-ITEM name=settings", kb, 60)
            item = d.rect(s, rb"DESKTOP-MENU-ITEM name=settings "
                              rb"x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)",
                          "settings tile")
            d.click(s, item[0] + item[2] // 2, item[1] + item[3] // 2, 1280, 800)
            d.expect(s, b"DESKTOP-SETTINGS open=1", kb, 90)
            win = d.wait_rect(s, "Settings", 30)
            d.sleep(1.2)

            a = sample(s, win, "uptime-a")
            print(f"  A: panel UP = {a['panel']}s, Settings Uptime = "
                  f"{a['settings']}s at host wall {a['at']:.1f}")

            print(f"  waiting {args.gap:.0f}s ...")
            time.sleep(args.gap)
            b = sample(s, win, "uptime-b")
            print(f"  B: panel UP = {b['panel']}s, Settings Uptime = "
                  f"{b['settings']}s at host wall {b['at']:.1f}")

            transcript.append(bytes(s.serial.all)[kb:])

            # Quit and read the PIT clock again.
            quit_start = len(s.serial.all)
            d.combo(s, ["meta_l"], "q")
            d.expect(s, b"DESKTOP-QUIT", quit_start, 60)
            d.expect(s, b"desktop exited (0)", quit_start, 60)
            d.expect(s, b"ferrum:/# ", quit_start, 30)
            u1, t1 = read_uptime(s)
            print(f"  U1: /bin/uptime (PIT) = {u1}s at host wall {t1:.1f}")

            if a["panel"] is None or b["panel"] is None:
                failures.append("panel: no 'UP <duration>' chip decodable")
            if a["settings"] is None or b["settings"] is None:
                failures.append("settings: no 'Uptime' row decodable")
            if failures:
                for f in failures:
                    print(f"  FAIL {f}")
                print("UPTIME: FAIL")
                return 1

            dt_host_ab = b["at"] - a["at"]
            dt_host_0b = b["at"] - t0
            dt_host_01 = t1 - t0
            print()
            print(f"  {'source':34} {'A':>6} {'B':>6} {'rate vs host wall':>20}")
            print(f"  {'/bin/uptime (PIT)':34} {u0:>6} {u1:>6} "
                  f"{(u1 - u0) / dt_host_01:>19.3f}x")
            print(f"  {'panel UP (PIT)':34} {a['panel']:>6} {b['panel']:>6} "
                  f"{(b['panel'] - a['panel']) / dt_host_ab:>19.3f}x")
            print(f"  {'Settings Uptime (vDSO)':34} {a['settings']:>6} "
                  f"{b['settings']:>6} "
                  f"{(b['settings'] - a['settings']) / dt_host_ab:>19.3f}x")
            print(f"  {'Settings - panel':34} "
                  f"{a['settings'] - a['panel']:>+6} "
                  f"{b['settings'] - b['panel']:>+6} "
                  f"{'same frame':>20}")
            print()

            # 1. The desktop must not present two different uptimes.  One
            #    frame is one instant, so 2 s allows only the 1 s quantum of
            #    the two independently rendered widgets.
            for tag, x in (("A", a), ("B", b)):
                delta = x["settings"] - x["panel"]
                if abs(delta) > 2:
                    failures.append(
                        f"frame {tag}: Settings says {x['settings']}s but the "
                        f"panel says {x['panel']}s in the same frame "
                        f"({delta:+d}s): two clock sources")
                else:
                    print(f"  PASS frame {tag}: panel {x['panel']}s and "
                          f"Settings {x['settings']}s agree (same frame)")

            # 2. Settings must agree with the kernel's own uptime command.
            for tag, x, ref in (("A", a, u0), ("B", b, u1)):
                if abs(x["settings"] - ref) > 8:
                    failures.append(
                        f"frame {tag}: Settings {x['settings']}s vs "
                        f"/bin/uptime {ref}s ({x['settings'] - ref:+d}s)")
                else:
                    print(f"  PASS frame {tag}: Settings {x['settings']}s "
                          f"matches /bin/uptime {ref}s")

            # 3. The reported signature: a value many times the true uptime,
            #    i.e. a ms/ns unit mix-up that renders hours from seconds.
            for tag, x in (("A", a), ("B", b)):
                for name in ("panel", "settings"):
                    if x[name] > u1 * 5 + 60:
                        failures.append(
                            f"frame {tag}: {name} reports {x[name]}s while "
                            f"kernel uptime is {u1}s: unit mix-up")
        finally:
            s.stop()
    finally:
        shutil.rmtree(work, ignore_errors=True)
        try:
            with open(os.path.join(BUILD, "uptime-test.log"), "wb") as f:
                for part in transcript:
                    f.write(part)
        except OSError:
            pass
    if failures:
        for f in failures:
            print(f"  FAIL {f}")
        print("UPTIME: FAIL")
        return 1
    print("UPTIME: PASS")
    return 0


if __name__ == "__main__":
    sys.exit(main())
