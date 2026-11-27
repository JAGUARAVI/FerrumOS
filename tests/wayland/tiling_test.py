#!/usr/bin/env python3
"""FerrumOS opt-in Wayland tiling compositor M1 gate.

Boots the native-ABI wl_shm compositor with `--tiling` (default remains
floating), injects three independent Linux-ABI `wl_shm` clients and drives a
real master/stack layout through QMP keyboard input and QMP screenshots:

  * automatic master/stack rectangles with 8 px gaps and 2 px compositor
    borders around three xdg_toplevels;
  * focus/raise (border colour + wl_keyboard focus), Super+Arrow cycling and
    Super+Shift+Arrow layout moves;
  * Super+Ctrl+Right master-column resize;
  * two workspaces: Super+2/1 switch, Super+Shift+2 moves the focused window;
  * Super+V restores a window to its captured floating rectangle and back,
    plus floating move/resize keybinds;
  * F11/F10 maximize/fullscreen through xdg_toplevel state requests and a
    return to the tiled rectangle (the same configure/ack path the browser
    uses);
  * a direct initrd `/bin/browser` toplevel under tiling: map -> tile resize,
    F11 full-output maximize, F11 restore to the tile, Esc close.

The compositor is CPU/software-composited into one DRM dumb buffer and uses
`wl_shm` only.  This does not test or claim Hyprland/Sway/Weston parity, GPU
composition, GBM/EGL, layer-shell, dmabuf, vblank, multi-output, IME or
accessibility.

Usage: tests/wayland/tiling_test.py [--keep]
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
import wayland_test as w  # noqa: E402

BUILD = os.path.join(ROOT, "build")
BIOS = os.path.join(BUILD, "ferrum-bios.img")
FS_BASE = os.path.join(BUILD, "ffs2.img")
KERNEL = os.path.join(BUILD, "kernel.bin")
STAGE1 = os.path.join(BUILD, "stage1.bin")
STAGE2 = os.path.join(BUILD, "stage2.bin")
COMPOSITOR = os.path.join(BUILD, "diskbin", "wayland-native")
CLIENT = os.path.join(BUILD, "diskbin", "wl_shm_client")
LOG = os.path.join(BUILD, "wayland-tiling-test.log")

GAP = 8
BORDER = 2
TOP = 48
MASTER = 50

FG = (255, 0, 0)              # client one, top-left quadrant
CYAN = (0, 255, 255)          # client two (--grid2), top-left quadrant
BLUE = (0, 0, 255)            # default variant, bottom-left quadrant
BORDER_FOCUS = (255, 160, 32)
BORDER_IDLE = (80, 96, 120)
TOOL_TOP = (0x17, 0x1E, 0x2A)
PAGE_BG = (0x0D, 0x11, 0x17)
STATUS_BG = (0x0B, 0x10, 0x19)


def fail(msg: str) -> None:
    raise w.Fail(msg)


def make_disk(work: str) -> str:
    for path in (FS_BASE, KERNEL, STAGE1, STAGE2, COMPOSITOR, CLIENT):
        if not os.path.exists(path):
            fail(f"missing build artifact {path}; run make test-wayland-tiling")
    fs = os.path.join(work, "ffs2.img")
    shutil.copyfile(FS_BASE, fs)
    hostfs = w.build_hostfs()

    def put(src: str, dst: str) -> None:
        r = subprocess.run([hostfs, "--image", fs, "--put", src, dst],
                           capture_output=True, text=True)
        if r.returncode != 0:
            fail(f"hostfs put {src} {dst}: {r.stdout}{r.stderr}")

    put(COMPOSITOR, "/bin/wayland-native")
    put(CLIENT, "/bin/wlclient")
    disk = os.path.join(work, "disk.img")
    r = subprocess.run(
        [sys.executable, os.path.join(ROOT, "tools", "mkdisk.py"),
         "--stage1", STAGE1, "--stage2", STAGE2,
         "--kernel", KERNEL, "--fs", fs, "--out", disk],
        capture_output=True, text=True,
    )
    if r.returncode != 0:
        fail("mkdisk failed:\n" + r.stdout + r.stderr)
    return disk


def all_text(s) -> bytes:
    return bytes(s.serial.all)


def drain(s, timeout: float = 0.2) -> None:
    s.serial.read_until(b"\x00__no_such_tiling_marker__\x00", timeout)


def expect(s, marker: bytes, start: int = 0, timeout: float = 60) -> bytes:
    end = time.time() + timeout
    while time.time() < end:
        data = all_text(s)
        if data.find(marker, start) >= 0:
            return data[start:]
        drain(s, 0.2)
    raise w.Fail(f"timeout waiting for {marker!r} after {start}: "
                 f"{all_text(s)[start:][-2500:]!r}")


def wait_re(s, pattern: bytes, start: int = 0, timeout: float = 60):
    end = time.time() + timeout
    while time.time() < end:
        m = re.search(pattern, all_text(s)[start:])
        if m:
            return m
        drain(s, 0.2)
    raise w.Fail(f"timeout waiting for /{pattern!r}/ after {start}: "
                 f"{all_text(s)[start:][-2500:]!r}")


def key_down(s, qcode: str) -> None:
    s.qmp.send([{"type": "key", "data": {"down": True,
                "key": {"type": "qcode", "data": qcode}}}])


def key_up(s, qcode: str) -> None:
    s.qmp.send([{"type": "key", "data": {"down": False,
                "key": {"type": "qcode", "data": qcode}}}])


def combo(s, mods: list[str], key: str) -> None:
    for m in mods:
        key_down(s, m)
        time.sleep(0.10)
    key_down(s, key)
    time.sleep(0.08)
    key_up(s, key)
    time.sleep(0.08)
    for m in reversed(mods):
        key_up(s, m)
        time.sleep(0.10)


def shot(s, name: str):
    path = os.path.join(BUILD, f"wayland-tiling-{name}.ppm")
    s.qmp.screendump(path)
    sw, sh, px = w.read_ppm(path)
    w.save_png(path, path[:-4] + ".png")
    return sw, sh, px


def inner(cx: int, cy: int, cw: int, ch: int):
    bx = max(0, min(BORDER, max(0, cw - 1) // 2))
    by = max(0, min(BORDER, max(0, ch - 1) // 2))
    return (cx + bx, cy + by, max(1, cw - bx * 2), max(1, ch - by * 2))


def layout(n: int, out_w: int, out_h: int, master: int = MASTER):
    """Mirror of Server::tiling_cells for the gate's expected rectangles."""
    x = min(GAP, max(0, out_w - 1))
    y = min(TOP + GAP, max(0, out_h - 1))
    ww = max(1, out_w - x - GAP)
    wh = max(1, out_h - y - GAP)
    cells = []
    if n <= 0:
        return (x, y, ww, wh), cells
    if n == 1:
        cells.append(((x, y, ww, wh), inner(x, y, ww, wh)))
        return (x, y, ww, wh), cells
    usable = max(2, ww - GAP)
    mw = max(1, min(usable - 1, (usable * master) // 100))
    sw = max(1, usable - mw)
    cells.append(((x, y, mw, wh), inner(x, y, mw, wh)))
    count = n - 1
    gap_total = GAP * max(0, count - 1)
    avail = max(count, wh - gap_total)
    each = avail // count
    sx = x + mw + GAP
    cy = y
    for idx in range(count):
        h = max(1, y + wh - cy) if idx + 1 == count else max(1, each)
        cells.append(((sx, cy, sw, h), inner(sx, cy, sw, h)))
        cy += h + GAP
    return (x, y, ww, wh), cells


def parse_tiles(text: bytes):
    tiles = {}
    for m in re.finditer(
        rb'WAYLAND-TILE client=(\d+) toplevel=(\d+) surface=(\d+) '
        rb'title="([^"]*)" ws=(\d+) seq=(\d+) x=(-?\d+) y=(-?\d+) '
        rb'w=(\d+) h=(\d+) cell=(\d+)x(\d+)\+(-?\d+)\+(-?\d+)', text):
        (ci, tid, sid, title, ws, seq, tx, ty, tw, th,
         cw, ch, cx, cy) = m.groups()
        tiles[(int(ci), int(sid))] = {
            "client": int(ci), "toplevel": int(tid), "title": title.decode(),
            "ws": int(ws), "seq": int(seq),
            "inner": (int(tx), int(ty), int(tw), int(th)),
            "cell": (int(cx), int(cy), int(cw), int(ch)),
        }
    return tiles


def tile_for_title(text: bytes, title: str):
    for key, tile in parse_tiles(text).items():
        if tile["title"] == title:
            return key, tile
    fail(f"no tile title {title!r} in log")


def wait_tile(s, title: str, rect, start: int = 0, timeout: float = 90):
    end = time.time() + timeout
    pat = (rb'WAYLAND-TILE client=\d+ toplevel=\d+ surface=\d+ '
           rb'title="%s" ws=\d+ seq=\d+ x=%d y=%d w=%d h=%d '
           rb'cell=\d+x\d+\+-?\d+\+-?\d+' %
           (title.encode(), rect[0], rect[1], rect[2], rect[3]))
    while time.time() < end:
        m = re.search(pat, all_text(s)[start:])
        if m:
            return m
        drain(s, 0.2)
    tiles = parse_tiles(all_text(s))
    raise w.Fail(f"timeout tile {title} {rect}; latest={tiles} "
                 f"tail={all_text(s)[start:][-2000:]!r}")


def wait_tile_surface(s, key, rect, start: int = 0, timeout: float = 180):
    ci, sid = key
    end = time.time() + timeout
    pat = (rb'WAYLAND-TILE client=%d toplevel=\d+ surface=%d '
           rb'title="[^"]*" ws=\d+ seq=\d+ x=%d y=%d w=%d h=%d '
           rb'cell=\d+x\d+\+-?\d+\+-?\d+' %
           (ci, sid, rect[0], rect[1], rect[2], rect[3]))
    while time.time() < end:
        m = re.search(pat, all_text(s)[start:])
        if m:
            return m
        drain(s, 0.2)
    raise w.Fail(f"timeout tile surface {key} {rect}: "
                 f"{all_text(s)[start:][-2500:]!r}")


def wait_commit_surface(s, sid: int, width: int, height: int, start: int = 0,
                        timeout: float = 180):
    end = time.time() + timeout
    pat = rb"WAYLAND-COMMIT client=\d+ surface=%d buffer=\d+ %dx%d " % (
        sid, width, height)
    while time.time() < end:
        if re.search(pat, all_text(s)[start:]):
            return
        drain(s, 0.2)
    raise w.Fail(f"timeout WAYLAND-COMMIT surface {sid} {width}x{height}: "
                 f"{all_text(s)[start:][-2000:]!r}")


def wait_commit(s, name: str, width: int, height: int, start: int = 0,
                timeout: float = 90):
    end = time.time() + timeout
    pat = rb"WL-TILE-COMMIT name=%s w=%d h=%d" % (name.encode(), width, height)
    while time.time() < end:
        if re.search(pat, all_text(s)[start:]):
            return
        drain(s, 0.2)
    raise w.Fail(f"timeout WL-TILE-COMMIT {name} {width}x{height}: "
                 f"{all_text(s)[start:][-2000:]!r}")


def wait_focus_surface(s, key, start: int = 0, timeout: float = 60):
    ci, sid = key
    wait_re(
        s,
        rb"WAYLAND-TILING action=focus client=%d toplevel=\d+ "
        rb"surface=%d " % (ci, sid),
        start,
        timeout,
    )


def title_for_surface(text: bytes, key) -> str:
    tiles = parse_tiles(text)
    if key not in tiles:
        fail(f"no tile title for surface {key}")
    return tiles[key]["title"]


def color_for(title: str):
    # wl_shm_client variant 1 top-left is red; --grid2 top-left is cyan.
    return CYAN if title == "two" else FG


def run_cmd(s, cmd: str, timeout: float = 60) -> bytes:
    """Send one shell command after draining, then require the prompt.

    TCG serial input drops bytes when a burst arrives while the guest is
    printing client/compositor logs.  Also, the kernel monitor still consumes
    the PS/2 keyboard queue while the compositor owns evdev, so QMP chords can
    leave ASCII in the shell line editor.  Ctrl-C first clears that line;
    one command at a time with a prompt barrier keeps the spawn deterministic.
    """
    for _ in range(2):
        drain(s, 0.35)
        clear = len(s.serial.all)
        s.serial.send("\x03")
        try:
            expect(s, b"ferrum:/# ", clear, 10)
            break
        except w.Fail:
            continue
    drain(s, 0.35)
    start = len(s.serial.all)
    s.serial.send(cmd)
    expect(s, b"ferrum:/# ", start, timeout)
    return all_text(s)[start:]


def spawn_client(s, name: str, extra: str = "") -> int:
    start = len(s.serial.all)
    s.serial.send(
        f"linux-spawn /disk/bin/wlclient --socket /run/wayland-0 "
        f"--name {name} --tiling-test --exit-after-ms 600000"
        + (f" {extra}" if extra else "")
    )
    m = wait_re(s, rb"linux-spawn: pid (\d+) started", start, 120)
    expect(s, f"WL-CLIENT-READY name={name}".encode(), start, 180)
    return int(m.group(1))


def check_border(px, sw, sh, cell, want, label):
    x, y, _cw, _ch = cell
    w.check_rgb(px, sw, sh, x + 1, y + 1, want, label)


def bg_at(x: int, y: int):
    # Matches the compositor's 32x32 checkerboard outside the top 20 px.
    if ((x // 32) + (y // 32)) & 1 == 0:
        return (24, 32, 40)
    return (32, 40, 48)


def run(disk: str, keep: bool = False) -> None:
    s = w.Session(disk, virtio=True, keep=keep)
    transcript: list[bytes] = []
    try:
        s.start()
        boot = s.serial.read_until(b"ferrum:/# ", 180)
        transcript.append(boot)
        if b"FerrumOS" not in boot:
            fail("kernel did not boot")

        start = len(s.serial.all)
        s.serial.send(
            "spawn /disk/bin/wayland-native --socket /run/wayland-0 --tiling "
            f"--tiling-gap {GAP} --tiling-border {BORDER} --tiling-top {TOP} "
            f"--tiling-master {MASTER}"
        )
        ready = expect(s, b"WAYLAND-READY", start, 180)
        expect(s, b"WAYLAND-TILING enabled", start, 60)
        expect(s, b"ferrum:/# ", start, 60)
        transcript.append(ready)
        m = re.search(rb"mode=(\d+)x(\d+)", all_text(s)[start:])
        if not m:
            fail("compositor did not report an output mode")
        out_w, out_h = int(m.group(1)), int(m.group(2))
        if b"WAYLAND-NODRM" in all_text(s)[start:]:
            fail("tiling gate requires DRM scanout")
        print(f"  compositor tiling mode ready: {out_w}x{out_h}, "
              f"gap={GAP} border={BORDER} top={TOP}")

        _work, cells3 = layout(3, out_w, out_h)
        spawn_client(s, "one", "--size 500x300")
        spawn_client(s, "two", "--size 520x320 --grid2")
        spawn_client(s, "three", "--size 480x280")
        for name, rect in zip(("one", "two", "three"),
                              [c[1] for c in cells3]):
            wait_tile(s, name, rect, start)
            wait_commit(s, name, rect[2], rect[3], start)
        transcript.append(all_text(s)[start:])
        tiles = parse_tiles(all_text(s))
        if len(tiles) != 3:
            fail(f"expected three tiled toplevels, got {tiles}")
        print("  PASS automatic master/stack layout for three xdg_toplevels")
        for name, c in zip(("one", "two", "three"), cells3):
            print(f"    {name}: cell={c[0]} inner={c[1]}")
        transcript.append(
            ("layout " + repr([(n, c[0], c[1]) for n, c in
                               zip(("one", "two", "three"), cells3)]) + "\n").encode()
        )

        time.sleep(0.8)
        sw, sh, px = shot(s, "three")
        if (sw, sh) != (out_w, out_h):
            fail(f"screendump {sw}x{sh} != output {out_w}x{out_h}")
        one_cell, one_in = cells3[0]
        two_cell, two_in = cells3[1]
        three_cell, three_in = cells3[2]
        check_border(px, sw, sh, three_cell, BORDER_FOCUS,
                     "focused third cell border")
        check_border(px, sw, sh, one_cell, BORDER_IDLE,
                     "unfocused master border")
        gap_x = one_cell[0] + one_cell[2] + GAP // 2
        gap_y = out_h // 3
        w.check_rgb(px, sw, sh, gap_x, gap_y, bg_at(gap_x, gap_y),
                    "8 px background gap between master and stack")
        w.check_rgb(px, sw, sh, one_in[0] + 20, one_in[1] + 20, FG,
                    "master client pixels")
        w.check_rgb(px, sw, sh, two_in[0] + 20, two_in[1] + 20, CYAN,
                    "second client pixels")
        w.check_rgb(px, sw, sh, three_in[0] + 20, three_in[1] + three_in[3] - 20,
                    BLUE, "third client pixels")
        print("  PASS QMP gaps, focused/idle borders and three client buffers")

        # Focus/raise: cycle to the master window and require a focus log,
        # wl_keyboard.enter and a border-colour swap.
        one_key = next(k for k, t in tiles.items() if t["title"] == "one")
        focus_start = len(s.serial.all)
        combo(s, ["meta_l"], "right")
        wait_focus_surface(s, one_key, focus_start)
        expect(s, b"WAYLAND-RAISE", focus_start, 30)
        expect(s, b"WL-KEYBOARD-ENTER", focus_start, 30)
        time.sleep(0.6)
        sw, sh, px = shot(s, "focus")
        check_border(px, sw, sh, one_cell, BORDER_FOCUS,
                     "focused master border after Super+Right")
        check_border(px, sw, sh, three_cell, BORDER_IDLE,
                     "idle third border after focus cycle")
        print("  PASS Super+Right focus/raise and border colour")

        # Layout move: swap the focused master with the next tiled window.
        move_start = len(s.serial.all)
        combo(s, ["meta_l", "shift"], "right")
        expect(s, b"WAYLAND-TILING action=move", move_start, 60)
        _work, moved = layout(3, out_w, out_h)
        two_rect = moved[0][1]
        one_rect = moved[1][1]
        wait_tile(s, "two", two_rect, move_start)
        wait_tile(s, "one", one_rect, move_start)
        wait_commit(s, "two", two_rect[2], two_rect[3], move_start)
        wait_commit(s, "one", one_rect[2], one_rect[3], move_start)
        time.sleep(0.6)
        sw, sh, px = shot(s, "move")
        two_cell = moved[0][0]
        check_border(px, sw, sh, moved[1][0], BORDER_FOCUS,
                     "moved focused border")
        check_border(px, sw, sh, two_cell, BORDER_IDLE,
                     "new master idle border")
        w.check_rgb(px, sw, sh, two_rect[0] + 20, two_rect[1] + 20, CYAN,
                    "new master client pixels")
        print("  PASS Super+Shift+Right moved a window in the layout")

        # Master column resize.
        resize_start = len(s.serial.all)
        combo(s, ["meta_l", "ctrl"], "right")
        expect(s, b"WAYLAND-TILING action=resize-master pct=55", resize_start, 60)
        _work, resized = layout(3, out_w, out_h, master=55)
        for name, c in zip(("two", "one", "three"), resized):
            wait_tile(s, name, c[1], resize_start)
            wait_commit(s, name, c[1][2], c[1][3], resize_start)
        time.sleep(0.6)
        sw, sh, px = shot(s, "resize")
        new_gap = resized[0][0][0] + resized[0][0][2] + GAP // 2
        w.check_rgb(px, sw, sh, new_gap, out_h // 3, bg_at(new_gap, out_h // 3),
                    "moved 8 px gap after master resize")
        print("  PASS Super+Ctrl+Right resized the master column to 55%")

        # Workspaces: switch to empty ws2, return, move the focused window.
        ws_start = len(s.serial.all)
        combo(s, ["meta_l"], "2")
        expect(s, b"WAYLAND-TILING action=workspace ws=2 previous=1", ws_start, 60)
        expect(s, b"WAYLAND-INPUT keyboard-focus none", ws_start, 30)
        # Hidden tiled surfaces leave the output: wl_surface.leave must reach
        # the client before its toplevel is removed from the visible set.
        expect(s, b"WAYLAND-SURFACE-LEAVE", ws_start, 30)
        time.sleep(0.6)
        sw, sh, px = shot(s, "ws2-empty")
        w.check_rgb(px, sw, sh, resized[0][1][0] + 20,
                    resized[0][1][1] + 20,
                    bg_at(resized[0][1][0] + 20, resized[0][1][1] + 20),
                    "workspace 2 background")
        print("  PASS Super+2 switched to an empty second workspace")

        ws1_start = len(s.serial.all)
        combo(s, ["meta_l"], "1")
        expect(s, b"WAYLAND-TILING action=workspace ws=1 previous=2", ws1_start, 60)
        # Returning to workspace 1 re-enters the output.
        expect(s, b"WAYLAND-SURFACE-ENTER", ws1_start, 30)
        time.sleep(0.4)
        mv_start = len(s.serial.all)
        combo(s, ["meta_l", "shift"], "2")
        mm = wait_re(s, rb"WAYLAND-TILING action=move-workspace "
                        rb"client=(\d+) toplevel=\d+ surface=(\d+) "
                        rb"from=1 to=2 active=1", mv_start, 60)
        moved_key = (int(mm.group(1)), int(mm.group(2)))
        tiles_before = parse_tiles(all_text(s))
        if moved_key not in tiles_before:
            fail(f"moved window {moved_key} has no tile record")
        moved_title = tiles_before[moved_key]["title"]
        remaining = [t["title"] for k, t in tiles_before.items()
                     if t["ws"] == 1 and k != moved_key]
        if len(remaining) != 2:
            fail(f"workspace 1 remaining windows {remaining}")
        _work, two_cells = layout(2, out_w, out_h, master=55)
        # Wait for two workspace-1 tiles and order them by their seq.  The
        # remaining master can keep the exact same rectangle/configure it had
        # before the move, so read the latest state for the whole transcript,
        # not just the post-move suffix.
        end = time.time() + 90
        ws1_tiles = []
        while time.time() < end:
            ws1_tiles = sorted(
                [t for t in parse_tiles(all_text(s)).values()
                 if t["ws"] == 1 and t["title"] in remaining],
                key=lambda t: t["seq"])
            if len(ws1_tiles) == 2 and all(
                    ws1_tiles[i]["inner"] == two_cells[i][1]
                    for i in range(2)):
                break
            drain(s, 0.2)
        for tile, c in zip(ws1_tiles, two_cells):
            wait_tile(s, tile["title"], c[1], 0)
            wait_commit(s, tile["title"], c[1][2], c[1][3], 0)
        time.sleep(0.6)
        sw, sh, px = shot(s, "ws1-two")
        w.check_rgb(px, sw, sh, two_cells[0][1][0] + 20,
                    two_cells[0][1][1] + 20,
                    CYAN if ws1_tiles[0]["title"] == "two" else FG,
                    "workspace 1 expanded master pixels")
        print(f"  PASS Super+Shift+2 moved {moved_title!r} to workspace 2; "
              "two windows expanded")

        # Workspace 2 has the moved window alone on the full work area.
        sw2_start = len(s.serial.all)
        combo(s, ["meta_l"], "2")
        expect(s, b"WAYLAND-TILING action=workspace ws=2 previous=1", sw2_start, 60)
        _work, single = layout(1, out_w, out_h, master=55)
        wait_tile(s, moved_title, single[0][1], sw2_start)
        wait_commit(s, moved_title, single[0][1][2], single[0][1][3], sw2_start)
        time.sleep(0.6)
        sw, sh, px = shot(s, "ws2-window")
        w.check_rgb(px, sw, sh, single[0][1][0] + 20,
                    single[0][1][1] + 20,
                    FG if moved_title != "two" else CYAN,
                    "workspace 2 moved client pixels")
        print(f"  PASS workspace 2 tiled {moved_title!r} alone")

        # Floating/tiled toggle on workspace 2.
        float_start = len(s.serial.all)
        adopt = wait_re(s, rb'WAYLAND-TILING adopt client=\d+ toplevel=\d+ '
                           rb'surface=\d+ title="%s" ws=\d+ seq=\d+ '
                           rb'float=(\d+)x(\d+)\+(-?\d+)\+(-?\d+)' %
                        moved_title.encode(), 0, 5)
        cap_w, cap_h = int(adopt.group(1)), int(adopt.group(2))
        cap_x, cap_y = int(adopt.group(3)), int(adopt.group(4))
        combo(s, ["meta_l"], "v")
        fl = wait_re(s, rb"WAYLAND-TILING action=float client=\d+ "
                        rb"toplevel=\d+ surface=\d+ x=(-?\d+) y=(-?\d+) "
                        rb"w=(\d+) h=(\d+)", float_start, 60)
        fx, fy, fw, fh = (int(v) for v in fl.groups())
        if (fw, fh) != (cap_w, cap_h):
            fail(f"floating restore {fw}x{fh} != captured {cap_w}x{cap_h}")
        if (fx, fy) != (cap_x, cap_y):
            fail(f"floating restore {fx},{fy} != captured {cap_x},{cap_y}")
        wait_commit(s, moved_title, fw, fh, float_start)
        time.sleep(0.6)
        sw, sh, px = shot(s, "float")
        w.check_rgb(px, sw, sh, fx + 20, fy + 20, color_for(moved_title),
                    "floating client pixels at captured origin")
        w.check_rgb(px, sw, sh, single[0][0][0] + 1, single[0][0][1] + 1,
                    bg_at(single[0][0][0] + 1, single[0][0][1] + 1),
                    "no tile border around floating window")
        print(f"  PASS Super+V restored floating {fw}x{fh}+{fx}+{fy}")

        fm_start = len(s.serial.all)
        combo(s, ["meta_l", "shift"], "right")
        wait_re(s, rb"WAYLAND-TILING action=move-float .* x=%d y=%d" %
                (fx + 32, fy), fm_start, 60)
        fr_start = len(s.serial.all)
        combo(s, ["meta_l", "ctrl"], "right")
        wait_re(s, rb"WAYLAND-TILING action=resize-float .* w=%d h=%d" %
                (fw + 32, fh), fr_start, 60)
        wait_commit(s, moved_title, fw + 32, fh, fr_start)
        print("  PASS floating move/resize keybinds changed position and size")

        tile_start = len(s.serial.all)
        combo(s, ["meta_l"], "v")
        expect(s, b"WAYLAND-TILING action=tile", tile_start, 60)
        wait_tile(s, moved_title, single[0][1], tile_start)
        wait_commit(s, moved_title, single[0][1][2], single[0][1][3], tile_start)
        print("  PASS Super+V returned the window to its tile")

        # Back to workspace 1 for maximize/fullscreen.
        ws1b = len(s.serial.all)
        combo(s, ["meta_l"], "1")
        expect(s, b"WAYLAND-TILING action=workspace ws=1 previous=2", ws1b, 60)
        time.sleep(0.8)
        tiles = parse_tiles(all_text(s))
        ws1 = [t for t in tiles.values() if t["ws"] == 1]
        if not ws1:
            fail("workspace 1 lost its tiled windows")
        # Focus a deterministic surface: the last focus record is the
        # topmost remaining window after the move.
        focus_records = list(re.finditer(
            rb"WAYLAND-TILING action=focus client=(\d+) toplevel=\d+ "
            rb"surface=(\d+)", all_text(s)))
        if not focus_records:
            fail("no tiling focus record before maximize")
        focused_key = (int(focus_records[-1].group(1)),
                       int(focus_records[-1].group(2)))
        focused_title = title_for_surface(all_text(s), focused_key)
        print(f"  focused window before maximize: {focused_title!r}")

        max_start = len(s.serial.all)
        s.qmp.key("f11")
        expect(s, f"WL-TILE-MAXIMIZE name={focused_title} state=1".encode(),
               max_start, 60)
        wait_re(s, rb"WAYLAND-CONFIGURE client=\d+ toplevel=\d+ xdg=\d+ "
                    rb"serial=\d+ %dx%d states=\[1\]" % (out_w, out_h),
                max_start, 60)
        wait_commit(s, focused_title, out_w, out_h, max_start)
        time.sleep(0.8)
        sw, sh, px = shot(s, "maximize")
        w.check_rgb(px, sw, sh, 20, 20, color_for(focused_title),
                    "maximized client pixels at output origin")
        w.check_rgb(px, sw, sh, out_w - 20, out_h - 20,
                    (128, 0, 255) if focused_title == "two"
                    else (255, 255, 255),
                    "maximized client pixels at output far corner")
        print("  PASS F11 maximize -> full-output configure")

        rest_start = len(s.serial.all)
        s.qmp.key("f11")
        expect(s, f"WL-TILE-MAXIMIZE name={focused_title} state=0".encode(),
               rest_start, 60)
        # No 0x0 floating configure: the managed window returns to its tile.
        if re.search(rb"WAYLAND-CONFIGURE client=\d+ toplevel=\d+ xdg=\d+ "
                     rb"serial=\d+ 0x0 states=\[\]", all_text(s)[rest_start:]):
            fail("tiled maximize restore used the floating 0x0 configure")
        tiles = parse_tiles(all_text(s))
        want = None
        # Remaining two windows are re-tiled; the restored window's rect is
        # read from its own post-restore WAYLAND-TILE line.
        end = time.time() + 90
        while time.time() < end:
            last = None
            for m in re.finditer(
                rb'WAYLAND-TILE .*title="%s" ws=1 seq=\d+ '
                rb'x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)' % focused_title.encode(),
                all_text(s)[rest_start:]):
                last = (int(m.group(1)), int(m.group(2)),
                        int(m.group(3)), int(m.group(4)))
            if last and last[2] < out_w:
                want = last
                break
            drain(s, 0.2)
        if want is None:
            fail("maximize restore did not send a tile configure")
        wait_commit(s, focused_title, want[2], want[3], rest_start)
        time.sleep(0.6)
        sw, sh, px = shot(s, "unmaximize")
        w.check_rgb(px, sw, sh, want[0] + 20, want[1] + 20,
                    color_for(focused_title),
                    "restored tile client pixels")
        print(f"  PASS F11 restore re-tiled to {want[2]}x{want[3]} at "
              f"{want[0]},{want[1]}")

        full_start = len(s.serial.all)
        s.qmp.key("f10")
        expect(s, f"WL-TILE-FULLSCREEN name={focused_title} state=1".encode(),
               full_start, 60)
        wait_re(s, rb"WAYLAND-CONFIGURE client=\d+ toplevel=\d+ xdg=\d+ "
                    rb"serial=\d+ %dx%d states=\[2\]" % (out_w, out_h),
                full_start, 60)
        wait_commit(s, focused_title, out_w, out_h, full_start)
        time.sleep(0.7)
        sw, sh, px = shot(s, "fullscreen")
        w.check_rgb(px, sw, sh, 20, 20, color_for(focused_title),
                    "fullscreen client pixels at output origin")
        full_rest = len(s.serial.all)
        s.qmp.key("f10")
        expect(s, f"WL-TILE-FULLSCREEN name={focused_title} state=0".encode(),
               full_rest, 60)
        wait_commit(s, focused_title, want[2], want[3], full_rest)
        print("  PASS F10 fullscreen -> output configure -> tile restore")

        # ---- browser under tiling ------------------------------------
        # Leave the three test clients mapped on workspaces 1/2 and switch to
        # the empty workspace 3, so the browser gets the full tiling work area
        # as the only toplevel.  This avoids kill/serial-burst timing.
        ws3_start = len(s.serial.all)
        combo(s, ["meta_l"], "3")
        expect(s, b"WAYLAND-TILING action=workspace ws=3 previous=1", ws3_start, 60)
        expect(s, b"WAYLAND-INPUT keyboard-focus none", ws3_start, 30)
        time.sleep(0.6)
        transcript.append(all_text(s)[ws3_start:])
        gone_start = len(s.serial.all)
        done = run_cmd(
            s, "spawn /bin/browser --wayland /run/wayland-0 about:ferrum", 60)
        transcript.append(done)
        ready = expect(s, b"BROWSER-WAYLAND-READY", gone_start, 240)
        transcript.append(ready)
        m = re.search(rb"ready first-commit (\d+)x(\d+) surface=(\d+)",
                       all_text(s)[gone_start:])
        if not m:
            fail("browser did not report its first commit surface")
        _bw0, _bh0, bsid = int(m.group(1)), int(m.group(2)), int(m.group(3))
        _work, bsingle = layout(1, out_w, out_h, master=55)
        b_in = bsingle[0][1]
        bm = wait_re(s, rb'WAYLAND-TILE client=(\d+) toplevel=\d+ '
                        rb'surface=%d ' % bsid, gone_start, 180)
        bkey = (int(bm.group(1)), bsid)
        wait_tile_surface(s, bkey, b_in, gone_start, 180)
        expect(s, b"[browserwl] resize=%dx%d" % (b_in[2], b_in[3]),
               gone_start, 180)
        wait_commit_surface(s, bsid, b_in[2], b_in[3], gone_start, 180)
        time.sleep(1.0)
        sw, sh, px = shot(s, "browser-tile")
        w.check_rgb(px, sw, sh, b_in[0] + 30, b_in[1] + 4, TOOL_TOP,
                    "browser toolbar inside tile")
        w.check_rgb(px, sw, sh, b_in[0] + 20, b_in[1] + 90, PAGE_BG,
                    "browser page inside tile")
        print(f"  PASS browser mapped as xdg_toplevel {bsid} and resized "
              f"into the tile {b_in[2]}x{b_in[3]}")

        bmax = len(s.serial.all)
        s.qmp.key("f11")
        expect(s, b"[browserwl] maximize=set", bmax, 60)
        expect(s, b"[browserwl] resize=%dx%d" % (out_w, out_h), bmax, 60)
        wait_re(s, rb"WAYLAND-CONFIGURE client=\d+ toplevel=\d+ xdg=\d+ "
                    rb"serial=\d+ %dx%d states=\[1\]" % (out_w, out_h),
                bmax, 60)
        wait_commit_surface(s, bsid, out_w, out_h, bmax, 120)
        time.sleep(0.9)
        sw, sh, px = shot(s, "browser-max")
        w.check_rgb(px, sw, sh, 30, 4, TOOL_TOP, "maximized browser toolbar")
        w.check_rgb(px, sw, sh, out_w - 80, 4, TOOL_TOP,
                    "maximized browser toolbar reaches the right edge")
        print(f"  PASS F11 browser maximize -> {out_w}x{out_h} (tiling mode)")

        brest = len(s.serial.all)
        s.qmp.key("f11")
        expect(s, b"[browserwl] maximize=unset", brest, 60)
        expect(s, b"[browserwl] resize=%dx%d" % (b_in[2], b_in[3]),
               brest, 60)
        wait_commit_surface(s, bsid, b_in[2], b_in[3], brest, 120)
        time.sleep(0.9)
        sw, sh, px = shot(s, "browser-restore")
        w.check_rgb(px, sw, sh, b_in[0] + 30, b_in[1] + 4, TOOL_TOP,
                    "restored browser toolbar inside tile")
        print("  PASS F11 browser restore -> tile configure (floating path intact)")

        close_start = len(s.serial.all)
        s.qmp.key("esc")
        expect(s, b"[browserwl] close=request", close_start, 30)
        expect(s, b"WAYLAND-CLIENT-GONE", close_start, 30)
        print("  PASS Esc closed the tiled browser toplevel")

        if b"KERNEL PANIC" in all_text(s).upper():
            fail("kernel panic in tiling transcript")
        transcript.append(all_text(s)[start:])
    finally:
        transcript.append(all_text(s))
        s.stop()
        with open(LOG, "wb") as f:
            for part in transcript:
                f.write(part)
            f.write(b"\n")


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--keep", action="store_true")
    args = ap.parse_args()
    if not os.path.exists(BIOS):
        print(f"missing {BIOS}; run make", file=sys.stderr)
        return 2
    work = tempfile.mkdtemp(prefix="ferrum-tiling-")
    try:
        disk = make_disk(work)
        print("== opt-in Wayland tiling compositor M1 ==")
        run(disk, args.keep)
    except Exception as exc:
        print(f"  FAIL {exc}")
        print(f"  log: {LOG}")
        print("WAYLAND-TILING: FAIL")
        return 1
    finally:
        shutil.rmtree(work, ignore_errors=True)
    print()
    print("  PASS master/stack rectangles, gaps and borders")
    print("  PASS focus/raise and layout move/resize keybinds")
    print("  PASS two workspaces, switch and move-window")
    print("  PASS floating/tiled toggle and floating move/resize")
    print("  PASS maximize/fullscreen state configure and tile restore")
    print("  PASS native browser toplevel resize/maximize under tiling")
    print("  RESULT: PASS")
    return 0


if __name__ == "__main__":
    sys.exit(main())
