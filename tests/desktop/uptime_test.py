#!/usr/bin/env python3
"""FerrumOS desktop uptime measurement (BIOS, q35, virtio-gpu, QMP).

The reviewer reported `human_uptime` in `user/desktop/settings.rs` showing
hours where seconds/minutes were expected.  This probe measures instead of
guessing.

Both `human_uptime` copies (`user/desktop/settings.rs` and
`user/desktop/shell.rs`) are the same arithmetic -- `ms / 1000` then
hours/minutes/seconds -- so the formatter cannot itself invent hours.  What
the desktop had was two different clock sources:

  * `SYS_INFO.uptime_ms` -> `pit::uptime_ms()`: the panel `UP` chip, the
    Clock/About/System windows and `/bin/uptime`;
  * `crate::uptime()` -> the vDSO v3 monotonic clock: the Settings row.

`pit::uptime_ms()` used to count delivered IRQ0 ticks.  The 8254 keeps
pulsing while the PIC already has the previous edge pending, so every tick
not serviced in time is lost; under QEMU TCG that was measured at 0.54x real
time while the TSC extrapolation kept 0.92x.  One desktop frame then showed
two different uptimes, and the larger one reads as "hours" once it crosses
an hour.  `pit::uptime_ms()` now derives from the calibrated TSC, so every
consumer shares one clock.

Protocol:

  1. `run /bin/uptime` -> kernel uptime U0;
  2. start the desktop and open Settings once;
  3. screendump A: decode the panel `UP` chip and the Settings `Uptime` row
     from the same pixels;
  4. wait, screendump B: the same two decoders;
  5. quit and `run /bin/uptime` -> U1.

Contracts asserted:

  * both widgets decode to a canonical `human_uptime` rendering (the
    reported defect);
  * panel and Settings agree in the same frame (one desktop, one uptime);
  * both values lie between U0 and U1 (the same clock as `/bin/uptime`);
  * neither value is a multiple of the true uptime (a ms/ns mix-up).

Host wall time is only reported, not asserted: QEMU TCG starves the vCPU
when the host is loaded, so guest time and host time genuinely differ.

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
    """Dominant colour of an 8x16 cell (chip fill, bar fill or window body)."""
    tally: dict[bytes, int] = {}
    for r in range(16):
        off = (y0 + r) * w
        for c in range(8):
            o = (off + x0 + c) * 3
            key = px[o:o + 3]
            tally[key] = tally.get(key, 0) + 1
    return max(tally.items(), key=lambda kv: kv[1])[0]


def cell_bits(px, w, h, x0, y0, thresh=40):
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
    # Exact table hit only: a nearest-match fallback is what turns `45` into
    # `56` and would corrupt the measurement this probe exists to take.
    return font_table().get(bits, "?")


def text_at(px, w, h, x0, y0, cells):
    return "".join(glyph(px, w, h, x0 + i * 8, y0) for i in range(cells))


def find_label(px, w, h, label, x0, y0, x1, y1):
    """Locate `label` by whole-glyph matching over a bounded region.

    Glyphs advance 8 px but a run origin is not necessarily on an 8 px
    boundary (chip positions are laid out from the right edge), and the row
    baseline is not on the 16 px grid, so both axes are scanned one pixel at
    a time.  Callers pass a tight region: a full-window scan is minutes of
    Python when the host is loaded.
    """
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


def canonical_uptime(secs: int) -> str:
    """Mirror of `human_uptime(ms)` in settings.rs/shell.rs.

    `ms / 1000`, then `Ns`, `Mm SSs` or `Hh MMm`.  Comparing the pixels with
    this rendering is what catches the reported "hours where seconds were
    expected" defect.
    """
    h, rem = divmod(secs, 3600)
    m, s = divmod(rem, 60)
    if h > 0:
        return f"{h}h {m:02d}m"
    if m > 0:
        return f"{m}m {s:02d}s"
    return f"{s}s"


def parse_duration(text: str):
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
    """Run /bin/uptime (SYS_INFO -> kernel uptime) and return (seconds, wall)."""
    d.drain(s, 0.5)
    start = len(s.serial.all)
    s.serial.send("run /bin/uptime")
    out = s.serial.read_until(b"ferrum:/# ", 120)
    t = time.time()
    m = re.search(rb"up\s+(\d+):(\d+):(\d+)", bytes(s.serial.all)[start:])
    if not m:
        fail(f"/bin/uptime did not print a time: {out[-400:]!r}")
    secs = int(m.group(1)) * 3600 + int(m.group(2)) * 60 + int(m.group(3))
    return secs, t


def raw_panel(px, sw, sh) -> str:
    up = find_label(px, sw, sh, "UP", sw - 400, 0, sw - 8, 44)
    if up is None:
        return ""
    return text_at(px, sw, sh, up[0], up[1], 16)


def raw_settings(px, sw, sh, win) -> str:
    # Layout::new: label at clip.x + 164, value at label + 108; the Uptime row
    # is clip.y + 172.  Search a generous band around the label column rather
    # than the whole 660x480 body.
    sx, sy, swin, shin, _sid = win
    lab = find_label(px, sw, sh, "Uptime", sx + 140, sy + 40,
                     sx + 300, sy + shin - 20)
    if lab is None:
        return ""
    return text_at(px, sw, sh, lab[0] + 108, lab[1], 16).strip()


def read_panel(raw: str):
    m = re.search(r"UP (\d+s|\d+m \d+s|\d+h \d+m)", raw)
    if not m:
        return None, ""
    return parse_duration(m.group(1)), m.group(0)


def sample(s, win, name):
    at = time.time()
    sw, sh, px = shot(s, name)
    panel_raw = raw_panel(px, sw, sh)
    settings_raw = raw_settings(px, sw, sh, win)
    panel_s, panel_match = read_panel(panel_raw)
    return {
        "at": at,
        "panel_raw": panel_raw,
        "panel_match": panel_match,
        "settings_raw": settings_raw,
        "panel": panel_s,
        "settings": parse_duration(settings_raw),
        "image": name,
    }


def wait_marker(s, marker: bytes, start: int, timeout: float) -> bool:
    """Non-raising `expect`: returns False on timeout."""
    end = time.time() + timeout
    while time.time() < end:
        if bytes(s.serial.all).find(marker, start) >= 0:
            return True
        d.drain(s, 0.2)
    return False


def open_settings(s) -> tuple[int, int, int, int, int]:
    """Open the Settings toplevel from the launcher, retrying dropped input.

    The evdev/tablet queue can drop an event while the guest is busy, and
    `rect()` only reads the log once, so each step waits for its own marker.
    """
    launcher = d.rect(s, rb"DESKTOP-LAUNCHER x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)",
                      "launcher")
    for _ in range(3):
        kb = len(s.serial.all)
        d.click(s, launcher[0] + launcher[2] // 2,
                launcher[1] + launcher[3] // 2, 1280, 800)
        if not wait_marker(s, b"DESKTOP-MENU open=1", kb, 90):
            continue
        if not wait_marker(s, b"DESKTOP-MENU-ITEM name=settings", kb, 30):
            continue
        item = d.rect(s, rb"DESKTOP-MENU-ITEM name=settings "
                          rb"x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)",
                      "settings tile")
        d.click(s, item[0] + item[2] // 2, item[1] + item[3] // 2, 1280, 800)
        if wait_marker(s, b"DESKTOP-SETTINGS open=1", kb, 90):
            return d.wait_rect(s, "Settings", 60)
    fail("could not open Settings from the launcher after 3 attempts")


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--keep", action="store_true")
    ap.add_argument("--gap", type=float, default=30.0,
                    help="seconds between the two samples (default 30)")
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
            boot = s.serial.read_until(b"ferrum:/# ", 300)
            transcript.append(boot)
            if b"FerrumOS" not in boot:
                fail("kernel did not boot")

            u0, t0 = read_uptime(s)
            print(f"  U0: /bin/uptime = {u0}s at host wall {t0:.1f}")

            gui_start = len(s.serial.all)
            s.serial.send("gui")
            d.expect(s, b"DESKTOP-READY", gui_start, 300)
            d.expect(s, b"desktop: pid", gui_start, 120)
            transcript.append(bytes(s.serial.all)[gui_start:])

            kb = len(s.serial.all)
            win = open_settings(s)
            # `log_geometry` runs at the end of the System pane render, so this
            # record proves the Uptime row has been drawn.
            d.expect(s, b"DESKTOP-SETTINGS-RECT tab=system name=tab-system", kb, 120)
            d.sleep(1.0)

            a = sample(s, win, "uptime-a")
            print(f"  A: panel UP = {a['panel']}s, Settings Uptime = "
                  f"{a['settings']}s at host wall {a['at']:.1f}")

            print(f"  waiting {args.gap:.0f}s ...")
            time.sleep(args.gap)
            b = sample(s, win, "uptime-b")
            print(f"  B: panel UP = {b['panel']}s, Settings Uptime = "
                  f"{b['settings']}s at host wall {b['at']:.1f}")

            transcript.append(bytes(s.serial.all)[kb:])

            quit_start = len(s.serial.all)
            d.combo(s, ["meta_l"], "q")
            d.expect(s, b"DESKTOP-QUIT", quit_start, 90)
            d.expect(s, b"desktop exited (0)", quit_start, 90)
            d.expect(s, b"ferrum:/# ", quit_start, 60)
            u1, t1 = read_uptime(s)
            print(f"  U1: /bin/uptime = {u1}s at host wall {t1:.1f}")

            if a["panel"] is None or b["panel"] is None:
                failures.append("panel: no 'UP <duration>' chip decodable")
            if a["settings"] is None or b["settings"] is None:
                failures.append("settings: no 'Uptime' row decodable")
            if failures:
                for f in failures:
                    print(f"  FAIL {f}")
                print("UPTIME: FAIL")
                return 1

            print()
            print(f"  {'frame':8} {'panel (SYS_INFO)':>18} "
                  f"{'Settings (vDSO)':>16} {'host wall':>12}")
            for tag, x in (("A", a), ("B", b)):
                print(f"  {tag:8} {str(x['panel']) + 's':>18} "
                      f"{str(x['settings']) + 's':>16} {x['at']:>12.1f}")
            print(f"  kernel: /bin/uptime {u0}s -> {u1}s "
                  f"({t1 - t0:.1f}s host wall)")
            print()

            # 1. Both widgets must be the canonical rendering of their second.
            for tag, x in (("A", a), ("B", b)):
                want_panel = "UP " + canonical_uptime(x["panel"])
                if x["panel_match"] != want_panel:
                    failures.append(
                        f"frame {tag}: panel pixels {x['panel_match']!r} "
                        f"are not {want_panel!r}")
                want_settings = canonical_uptime(x["settings"])
                if x["settings_raw"] != want_settings:
                    failures.append(
                        f"frame {tag}: Settings pixels {x['settings_raw']!r} "
                        f"are not {want_settings!r}")
            if not any("pixels" in f for f in failures):
                print("  PASS both widgets render canonical human_uptime text")

            # 2. One desktop, one uptime: same frame, same value.
            for tag, x in (("A", a), ("B", b)):
                delta = x["settings"] - x["panel"]
                if abs(delta) > 2:
                    failures.append(
                        f"frame {tag}: Settings {x['settings']}s vs panel "
                        f"{x['panel']}s in the same frame ({delta:+d}s)")
                else:
                    print(f"  PASS frame {tag}: panel {x['panel']}s and "
                          f"Settings {x['settings']}s agree")

            # 3. Same clock as /bin/uptime: monotonic bracket U0 <= A <= B <= U1.
            for tag, x in (("A", a), ("B", b)):
                for name in ("panel", "settings"):
                    v = x[name]
                    if not (u0 <= v <= u1):
                        failures.append(
                            f"frame {tag}: {name} {v}s is outside "
                            f"/bin/uptime [{u0}s, {u1}s]")
            if not any("outside" in f for f in failures):
                print(f"  PASS both frames lie inside /bin/uptime "
                      f"[{u0}s, {u1}s]")

            # 4. Both must advance, and by the same amount.
            adv_panel = b["panel"] - a["panel"]
            adv_settings = b["settings"] - a["settings"]
            if adv_panel <= 0 or adv_settings <= 0:
                failures.append(
                    f"uptime did not advance: panel {adv_panel:+d}s, "
                    f"Settings {adv_settings:+d}s")
            elif abs(adv_panel - adv_settings) > 2:
                failures.append(
                    f"clocks advanced differently: panel {adv_panel:+d}s, "
                    f"Settings {adv_settings:+d}s")
            else:
                print(f"  PASS both clocks advanced together "
                      f"(panel {adv_panel:+d}s, Settings {adv_settings:+d}s)")

            # 5. The reported signature: a value many times the true uptime,
            #    i.e. a ms/ns unit mix-up that renders hours from seconds.
            for tag, x in (("A", a), ("B", b)):
                for name in ("panel", "settings"):
                    if x[name] > u1 * 5 + 60:
                        failures.append(
                            f"frame {tag}: {name} reports {x[name]}s while "
                            f"kernel uptime is {u1}s: unit mix-up")
            if not any("unit mix-up" in f for f in failures):
                print("  PASS no unit mix-up (values are not multiples of "
                      "the true uptime)")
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
