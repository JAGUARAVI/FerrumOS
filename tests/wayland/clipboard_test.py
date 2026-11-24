#!/usr/bin/env python3
"""FerrumOS Wayland clipboard/data-device M1 gate.

Boots the native-ABI compositor and proves the text clipboard end to end:

  1. two independent AF_UNIX clients in one Linux-ABI process: A sets a
     selection, B receives the exact bytes, B takes ownership, A receives the
     new bytes and `wl_data_source.cancelled`, then B clears and A observes
     `wl_data_device.selection(NULL)`;
  2. the native `ferrum-desktop` Notes toplevel (with `SYS_GUI` keyboard
     ownership): Ctrl+A/Ctrl+C sets the compositor selection, Ctrl+V receives
     it back through a pipe forwarded by the compositor, and the buffer/caret
     are asserted exactly from the serial log plus a QMP pixel.

This is a bounded text selection M1.  It does not claim drag-and-drop from the
desktop, images, primary selection, X11/XWayland, GTK/Qt or Firefox.  Independent
Linux-ABI client modes (`--clipboard-read`/`--clipboard-owner`) exist for
manual/local compositor checks but are not part of this gate; it must not be
read as a foreign-toolkit clipboard test.

Usage: tests/wayland/clipboard_test.py [--keep]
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
FS_BASE = os.path.join(BUILD, "ferrumfs.img")
KERNEL = os.path.join(BUILD, "kernel.bin")
STAGE1 = os.path.join(BUILD, "stage1.bin")
STAGE2 = os.path.join(BUILD, "stage2.bin")
COMPOSITOR = os.path.join(BUILD, "diskbin", "wayland-native")
DESKTOP = os.path.join(BUILD, "diskbin", "ferrum-desktop")
CLIENT = os.path.join(BUILD, "diskbin", "wl_shm_client")
LOG = os.path.join(BUILD, "wayland-clipboard-test.log")

NOTES_BG = (0x10, 0x18, 0x26)


def fail(msg: str) -> None:
    raise w.Fail(msg)


def make_disk(work: str) -> str:
    for path in (FS_BASE, KERNEL, STAGE1, STAGE2, COMPOSITOR, DESKTOP, CLIENT):
        if not os.path.exists(path):
            fail(f"missing build artifact {path}; run make test-wayland-clipboard")
    fs = os.path.join(work, "ferrumfs.img")
    shutil.copyfile(FS_BASE, fs)
    hostfs = w.build_hostfs()

    def put(src: str, dst: str) -> None:
        r = subprocess.run([hostfs, "--image", fs, "--put", src, dst],
                           capture_output=True, text=True)
        if r.returncode != 0:
            fail(f"hostfs put {src} {dst}: {r.stdout}{r.stderr}")

    put(COMPOSITOR, "/bin/wayland-native")
    put(DESKTOP, "/bin/ferrum-desktop")
    put(CLIENT, "/bin/wl_shm_client")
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


def expect(s, marker: bytes, start: int = 0, timeout: float = 60) -> bytes:
    end = time.time() + timeout
    while time.time() < end:
        data = bytes(s.serial.all)
        if data.find(marker, start) >= 0:
            return data[start:]
        s.serial.read_until(b"\x00__no_such_clipboard_marker__\x00", 0.2)
    raise w.Fail(f"timeout waiting for {marker!r}: {bytes(s.serial.all)[start:][-2500:]!r}")


def last_match(s, pattern: bytes, what: str):
    m = None
    for m in re.finditer(pattern, bytes(s.serial.all)):
        pass
    if m is None:
        raise w.Fail(f"no {what} log record")
    return m


def key_down(s, qcode: str) -> None:
    s.qmp.send([{"type": "key", "data": {"down": True,
                "key": {"type": "qcode", "data": qcode}}}])


def key_up(s, qcode: str) -> None:
    s.qmp.send([{"type": "key", "data": {"down": False,
                "key": {"type": "qcode", "data": qcode}}}])


def type_text(s, text: str) -> None:
    for ch in text:
        key_down(s, ch.lower())
        time.sleep(0.25)
        key_up(s, ch.lower())
        time.sleep(0.25)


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


def click(s, x: int, y: int, out_w: int, out_h: int) -> None:
    s.activate_tablet()
    s.tablet(x, y, out_w, out_h)
    time.sleep(0.35)
    s.qmp.button(True)
    s.qmp.button(False)
    time.sleep(0.35)


def notes_rect(s, timeout: float = 30) -> tuple[int, int, int, int]:
    """Return the mapped Notes rectangle.  The client prints DESKTOP-WINDOW
    before the compositor has necessarily logged WAYLAND-MAP, so poll for the
    compositor's record instead of assuming it is already in the buffer."""
    end = time.time() + timeout
    while time.time() < end:
        text = bytes(s.serial.all)
        wins = re.findall(
            rb'DESKTOP-WINDOW id=\d+ name="Clipboard Notes" surface=(\d+) w=(\d+) h=(\d+)',
            text,
        )
        if wins:
            sid = int(wins[-1][0])
            maps = re.findall(
                rb"WAYLAND-MAP client=\d+ surface=%d x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)"
                % sid,
                text,
            )
            if maps:
                mm = maps[-1]
                return (int(mm[0]), int(mm[1]), int(mm[2]), int(mm[3]))
        s.serial.read_until(b"\x00__no_such_clipboard_marker__\x00", 0.2)
    raise w.Fail("no Clipboard Notes window/map log record")


def taskbar_rect(s):
    m = last_match(
        s,
        rb"DESKTOP-TASKBAR name=notes x=(\d+) y=(\d+) w=(\d+) h=(\d+)",
        "Clipboard Notes taskbar chip",
    )
    return tuple(int(v) for v in m.groups())


def wait_focus(s, name: bytes, start: int, timeout: float = 30) -> None:
    expect(s, b"DESKTOP-FOCUS name=" + name, start, timeout)
    expect(s, b"DESKTOP-FOCUS-FLUSH name=" + name, start, timeout)


def wait_latest_focus(s, name: bytes, start: int, timeout: float = 60) -> None:
    """Wait until the most recent focus records (not just any old record)
    name this surface.  Used after an independent client exits and the
    compositor refocuses the desktop."""
    end = time.time() + timeout
    while time.time() < end:
        text = bytes(s.serial.all)[start:]
        focus = re.findall(rb"DESKTOP-FOCUS name=(\w+)", text)
        flush = re.findall(rb"DESKTOP-FOCUS-FLUSH name=(\w+)", text)
        if focus and focus[-1] == name and flush and flush[-1] == name:
            return
        s.serial.read_until(b"\x00__no_such_clipboard_marker__\x00", 0.2)
    raise w.Fail(f"latest focus did not return to {name!r}: "
                 f"{bytes(s.serial.all)[start:][-2000:]!r}")


def run_clipboard_self(s, transcript: list) -> None:
    start = len(s.serial.all)
    s.serial.send("linux /disk/bin/wl_shm_client --socket /run/wayland-0 --clipboard-self")
    out = expect(s, b"WL-CLIPBOARD-SELF-OK", start, 120)
    transcript.append(out)
    if b"WL-CLIPBOARD-SELF-FAIL" in out:
        fail("focused self-selection client reported failure: "
             + repr(out[-2000:]))
    if b'payload="ferrum-clipboard-payload" len=24' not in out:
        fail(f"focused self-selection payload mismatch: {out[-1500:]!r}")
    tail = s.serial.read_until(b"ferrum:/# ", 30)
    transcript.append(tail)
    if not re.search(rb"linux: pid \d+ exited \(0\)", out + tail):
        fail(f"focused self-selection client did not exit 0: {(out + tail)[-1200:]!r}")
    print("  PASS focused client set and read its own selection")


def run_clipboard_handoff(s, transcript: list) -> None:
    start = len(s.serial.all)
    s.serial.send("linux /disk/bin/wl_shm_client --socket /run/wayland-0 --clipboard-test")
    out = expect(s, b"WL-CLIPBOARD-HANDOFF-OK", start, 180)
    transcript.append(out)
    if b"WL-CLIPBOARD-FAIL" in out:
        fail("clipboard handoff client reported failure: "
             + repr(out[-2500:]))
    for marker in (
        b"WL-CLIPBOARD-A-SET",
        b"WL-CLIPBOARD-A-TO-B-OK payload=\"ferrum-selection-a\"",
        b"WL-CLIPBOARD-A-FOCUSED",
        b"WL-CLIPBOARD-B-SET",
        b"WL-CLIPBOARD-CANCEL-OK",
        b"WL-CLIPBOARD-B-TO-A-OK payload=\"ferrum-selection-b\"",
        b"WL-CLIPBOARD-CLEAR-OK",
    ):
        if marker not in out:
            fail(f"clipboard handoff missing {marker!r}: {out[-2500:]!r}")
    tail = s.serial.read_until(b"ferrum:/# ", 30)
    transcript.append(tail)
    if not re.search(rb"linux: pid \d+ exited \(0\)", out + tail):
        fail(f"clipboard handoff client did not exit 0: {(out + tail)[-1500:]!r}")
    print("  PASS two clients: selection A->B, ownership B->A, cancelled + NULL")


def run_desktop(s, transcript: list) -> tuple[int, int, tuple]:
    out_w, out_h = 1280, 800
    start = len(s.serial.all)
    s.serial.send("run /disk/bin/ferrum-desktop --socket /run/wayland-0")
    ready = expect(s, b"DESKTOP-READY", start, 360)
    transcript.append(ready)
    if b"DESKTOP-FAIL" in ready:
        fail("desktop reported failure: " + repr(ready[-2000:]))
    m = re.search(rb"mode=(\d+)x(\d+)", bytes(s.serial.all))
    if m:
        out_w, out_h = int(m.group(1)), int(m.group(2))

    # Launch the Notes surface with the documented Meta+N shortcut.
    launch = len(s.serial.all)
    combo(s, ["meta_l"], "n")
    expect(s, b"DESKTOP-SHORTCUT key=meta-n action=notes", launch, 60)
    expect(s, b"DESKTOP-LAUNCH name=notes", launch, 60)
    wait_focus(s, b"notes", launch, 60)
    rect = notes_rect(s)
    print(f"  Notes toplevel at {rect[0]},{rect[1]} {rect[2]}x{rect[3]}")

    # Type a known buffer and copy it through the compositor.
    type_text(s, "alpha")
    expect(s, b'DESKTOP-NOTES-STATE action=type', launch, 60)
    expect(s, b'text="alpha"', launch, 60)
    copy_start = len(s.serial.all)
    combo(s, ["ctrl"], "a")
    expect(s, b"DESKTOP-NOTES-SELECT id=", copy_start, 60)
    combo(s, ["ctrl"], "c")
    copy = expect(s, b"DESKTOP-NOTES-COPY", copy_start, 60)
    transcript.append(copy)
    if b'ok=1 len=5 sel=0,5 text="alpha"' not in copy:
        fail(f"Notes Ctrl+C did not copy the selected five bytes: {copy[-1500:]!r}")
    if b"DESKTOP-CLIPBOARD-SET" not in copy:
        fail("Notes Ctrl+C did not create/own a wl_data_source")
    print("  PASS Notes Ctrl+A/Ctrl+C -> wl_data_device selection")

    # Paste back through the real compositor pipe (same client owns it).
    paste_start = len(s.serial.all)
    s.qmp.key("right")  # collapse the selection; caret is already at the end
    time.sleep(0.1)
    combo(s, ["ctrl"], "v")
    got = expect(s, b'DESKTOP-NOTES-STATE', paste_start, 90)
    got = expect(s, b'text="alphaalpha"', paste_start, 30)
    transcript.append(got)
    if b"DESKTOP-CLIPBOARD-GET" not in (bytes(s.serial.all)[paste_start:]):
        fail("Notes Ctrl+V did not request the selection through wl_data_device")
    if b"eof=1" not in bytes(s.serial.all)[paste_start:]:
        fail("Notes paste pipe did not reach EOF")
    print("  PASS Notes Ctrl+V received alphaalpha through the compositor pipe")

    # Screenshot evidence for the Notes surface (not just serial markers).
    s.qmp.screendump(os.path.join(BUILD, "wayland-clipboard-notes.ppm"))
    sw, sh, px = w.read_ppm(os.path.join(BUILD, "wayland-clipboard-notes.ppm"))
    rx, ry, rw, rh = rect
    if (sw, sh) != (out_w, out_h):
        fail(f"clipboard screendump {sw}x{sh} != output {out_w}x{out_h}")
    w.check_rgb(px, sw, sh, rx + rw // 2, ry + rh - 30, NOTES_BG,
                "Notes clipboard content")
    if w.save_png(os.path.join(BUILD, "wayland-clipboard-notes.ppm"),
                  os.path.join(BUILD, "wayland-clipboard-notes.png")):
        print("  wrote " + os.path.join(BUILD, "wayland-clipboard-notes.png"))
    print("  PASS QMP pixel shows the Notes surface")

    # Clean desktop exit.
    quit_start = len(s.serial.all)
    combo(s, ["meta_l"], "q")
    expect(s, b"DESKTOP-QUIT", quit_start, 60)
    tail = s.serial.read_until(b"ferrum:/# ", 60)
    transcript.append(tail)
    # The shell may buffer keys typed while SYS_GUI suppressed console input;
    # tolerate the echoed leftovers but require the run exit record.
    done = bytes(s.serial.all)[quit_start:]
    if not re.search(rb"run: pid \d+ exited \(0\)", done):
        fail(f"desktop did not exit 0: {done[-1500:]!r}")
    if b"DESKTOP-FAIL" in done:
        fail("desktop reported a failure during quit")
    print("  PASS desktop exit 0 after clipboard exercise")
    return out_w, out_h, rect


def run(disk: str, transcript: list[bytes], keep: bool = False) -> None:
    s = w.Session(disk, virtio=True, keep=keep)
    try:
        s.start()
        boot = s.serial.read_until(b"ferrum:/# ", 360)
        transcript.append(boot)
        if b"FerrumOS" not in boot:
            fail("kernel did not boot")
        spawn_start = len(s.serial.all)
        s.serial.send("spawn /disk/bin/wayland-native --socket /run/wayland-0")
        expect(s, b"WAYLAND-READY", spawn_start, 360)
        expect(s, b"ferrum:/# ", spawn_start, 60)
        ready = bytes(s.serial.all)[spawn_start:]
        transcript.append(ready)
        if b"WAYLAND-DRM card0" not in ready or b"abi=native" not in ready:
            fail("native compositor/DRM not ready: " + repr(ready[-1500:]))
        m = re.search(rb"mode=(\d+)x(\d+)", ready)
        if not m:
            fail("no compositor output mode")
        print(f"  native compositor ready: {m.group(1).decode()}x{m.group(2).decode()}")

        # The self test proves a focused client receives its own selection
        # offer; the handoff test then uses two independent connections.
        run_clipboard_self(s, transcript)
        run_clipboard_handoff(s, transcript)
        run_desktop(s, transcript)

        log = bytes(s.serial.all)
        if b"kernel panic" in log.lower():
            fail("kernel panic in clipboard transcript")
        if b"WL-CLIPBOARD-FAIL" in log:
            fail("a clipboard client reported failure")
        print("  PASS no clipboard failure markers in the serial transcript")
    finally:
        # Keep the complete serial transcript even when a marker assertion
        # fails; the partial list above is useful too, but this is the oracle.
        transcript.append(bytes(s.serial.all))
        s.stop()


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--keep", action="store_true")
    args = ap.parse_args()
    work = tempfile.mkdtemp(prefix="ferrum-wayland-clipboard-", dir=os.environ.get("TMPDIR"))
    transcript: list[bytes] = []
    try:
        disk = make_disk(work)
        print("== FerrumOS Wayland clipboard/data-device M1 ==")
        run(disk, transcript, args.keep)
        with open(LOG, "wb") as f:
            f.write(b"".join(transcript))
        print(f"  log: {LOG}")
        print("  RESULT: PASS")
        return 0
    except w.Fail as e:
        with open(LOG, "wb") as f:
            f.write(b"".join(transcript))
        print(f"  FAIL {e}")
        print(f"  log: {LOG}")
        print("  RESULT: FAIL")
        return 1
    finally:
        if not args.keep:
            shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
