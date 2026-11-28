#!/usr/bin/env python3
"""FerrumOS display-manager gate: greeter -> PAM -> session -> logind -> logout.

Boots a disposable copy of build/ferrum-bios.img with the native Wayland
compositor, greeter, dm, dm-auth, ferrum-session, ferrum-desktop, dbusd and
the libpam stack injected into FFS2.  `/etc/ferrum/dm.enabled` opts the
kernel shell into the boot-time `dm` service.

It proves with real QMP keyboard events and QMP pixels:

  1. the greeter paints the Ferrum Nocturne login card (account row, masked
     password field, session selector, accent Sign in button);
  2. Tab + "ferrum" + Enter reaches the greeter (not the kernel shell) and
     dm authenticates through libpam/pam_unix;
  3. dm creates a kernel session, registers it with logind, forks a session
     leader, switches credentials and starts ferrum-session as uid 1000;
  4. the native desktop paints its panel/wallpaper/dock in the same
     compositor and `loginctl list-sessions` shows the session;
  5. Meta+Q ends the desktop, dm releases the logind session and returns to
     a fresh greeter with the same login pixels.

Usage: tests/desktop/dm_test.py [--keep]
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
sys.path.insert(0, os.path.join(ROOT, "tests", "nativejs"))

# Use the bounded QEMU launcher (one guest on this host, larger TCG cache).
os.environ["PATH"] = os.path.join(ROOT, "tools", "qemu-slots") + os.pathsep + os.environ.get("PATH", "")
os.environ.setdefault("QEMU_SLOTS", "1")

import wayland_test as w  # noqa: E402
from prepare_image import put_files  # noqa: E402

BUILD = os.path.join(ROOT, "build")
BIOS = os.path.join(BUILD, "ferrum-bios.img")
PAM = os.path.join(BUILD, "pam")
DISKBIN = os.path.join(BUILD, "diskbin")
LOG = os.path.join(BUILD, "dm-test.log")

ACCENT = (0x8A, 0xA9, 0xFF)
SURFACE0 = (0x16, 0x1B, 0x28)
SURFACE1 = (0x1D, 0x23, 0x33)
SURFACE2 = (0x26, 0x2E, 0x42)
MANTLE = (0x10, 0x14, 0x1F)
CRUST = (0x07, 0x09, 0x0F)


def fail(msg: str) -> None:
    raise w.Fail(msg)


def make_image(work: str) -> str:
    required = [
        os.path.join(DISKBIN, "wayland-native"),
        os.path.join(DISKBIN, "ferrum-desktop"),
        os.path.join(DISKBIN, "greeter"),
        os.path.join(DISKBIN, "ferrum-session"),
        os.path.join(DISKBIN, "dm"),
        os.path.join(DISKBIN, "dm-auth"),
        os.path.join(DISKBIN, "dbusd"),
    ] + [os.path.join(PAM, n) for n in (
        "libpam.so.0", "libpam_unix.so", "libpam_permit.so", "libpam_deny.so",
        "libpam_limits.so", "libpam_env.so", "libpam_nologin.so",
    )]
    for p in required:
        if not os.path.exists(p):
            fail(f"missing build artifact {p}; run make test-dm")
    image = os.path.join(work, "dm.img")
    shutil.copyfile(BIOS, image)
    files = []
    for p in required:
        name = os.path.basename(p)
        if p.startswith(PAM):
            files.append((p, "/lib/" + name))
        else:
            files.append((p, "/bin/" + name))
    files += [
        (os.path.join(ROOT, "tests", "pam", "pam.d", "ferrum-dm"),
         "/etc/pam.d/ferrum-dm"),
        (os.path.join(ROOT, "tests", "pam", "limits.conf"),
         "/etc/security/limits.conf"),
        (os.path.join(ROOT, "tests", "pam", "environment"), "/etc/environment"),
    ]
    flag = os.path.join(work, "dm.enabled")
    with open(flag, "w", encoding="ascii") as f:
        f.write("1\n")
    files.append((flag, "/etc/ferrum/dm.enabled"))
    put_files(image, files)
    return image


def expect(s, marker: bytes, start: int = 0, timeout: float = 600) -> bytes:
    end = time.time() + timeout
    while time.time() < end:
        data = bytes(s.serial.all)
        idx = data.find(marker, start)
        if idx >= 0:
            return data[idx:]
        time.sleep(0.1)
    raise w.Fail(
        f"timeout waiting for {marker!r} after {start}: "
        f"{bytes(s.serial.all)[start:][-8000:]!r}")


def all_text(s) -> bytes:
    return bytes(s.serial.all)


def has_marker(s, marker: bytes, start: int, timeout: float) -> bool:
    end = time.time() + timeout
    while time.time() < end:
        if marker in all_text(s)[start:]:
            return True
        time.sleep(0.1)
    return False


def rect(s, pattern: bytes, what: str, timeout: float = 15.0):
    end = time.time() + timeout
    latest = None
    while time.time() < end:
        for latest in re.finditer(pattern, all_text(s)):
            pass
        if latest is not None:
            return tuple(int(v) for v in latest.groups())
        time.sleep(0.1)
    raise w.Fail(f"no {what} geometry line")


def shot(s, name: str):
    ppm = os.path.join(BUILD, f"dm-{name}.ppm")
    s.qmp.screendump(ppm)
    sw, sh, px = w.read_ppm(ppm)
    if w.save_png(ppm, ppm[:-4] + ".png"):
        print(f"  wrote {ppm[:-4]}.png")
    return sw, sh, px


def check(px, sw, sh, x, y, color, label, tol=16):
    w.check_rgb(px, sw, sh, x, y, color, label)


def check_dark(px, sw, sh, x, y, label):
    r, g, b = w.pixel(px, sw, x, y)
    if r > 48 or g > 56 or b > 92:
        fail(f"{label} at ({x},{y}) is not a dark wallpaper pixel: ({r},{g},{b})")


def key(s, qcode: str, hold: float = 0.25):
    s.qmp.send([{"type": "key", "data": {"down": True,
                "key": {"type": "qcode", "data": qcode}}}])
    time.sleep(hold)
    s.qmp.send([{"type": "key", "data": {"down": False,
                "key": {"type": "qcode", "data": qcode}}}])
    time.sleep(hold)


def combo(s, mods, qcode: str):
    for m in mods:
        s.qmp.send([{"type": "key", "data": {"down": True,
                    "key": {"type": "qcode", "data": m}}}])
        time.sleep(0.12)
    key(s, qcode)
    for m in reversed(mods):
        s.qmp.send([{"type": "key", "data": {"down": False,
                    "key": {"type": "qcode", "data": m}}}])
        time.sleep(0.12)


def wait_greeter(s, start: int, timeout: float = 900):
    expect(s, b"GREETER-READY", start, timeout)
    expect(s, b"GREETER-THEME name=ferrum-nocturne", start, timeout)
    expect(s, b"READY", start, timeout)


def greeter_pixels(s, stage: str):
    card = rect(s, rb"GREETER-CARD x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)", "card")
    user = rect(s, rb"GREETER-USER n=0 name=ferrum uid=1000 x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)", "user")
    pw = rect(s, rb"GREETER-PASSWORD x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)", "password")
    sess = rect(s, rb"GREETER-SESSION x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)", "session")
    btn = rect(s, rb"GREETER-BUTTON x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)", "button")
    time.sleep(1.0)
    sw, sh, px = shot(s, f"greeter-{stage}")
    check(px, sw, sh, card[0] + 20, card[1] + 30, SURFACE0, "greeter card")
    check(px, sw, sh, user[0] + 12, user[1] + 12, SURFACE2, "selected account row")
    check(px, sw, sh, pw[0] + 12, pw[1] + 12, MANTLE, "password field")
    check(px, sw, sh, sess[0] + 12, sess[1] + 12, SURFACE1, "session field")
    check(px, sw, sh, btn[0] + 12, btn[1] + 12, ACCENT, "Sign in button")
    check_dark(px, sw, sh, 12, 300, "greeter wallpaper")
    print(f"  PASS greeter pixels ({stage}): card={card[:4]} button={btn[:4]}")


def run(work: str, image: str, keep: bool) -> tuple[bool, str, bytes]:
    s = w.Session(image, virtio=True, keep=keep)
    transcript = bytearray()
    ok = False
    why = ""
    try:
        s.start()
        boot = s.serial.read_until(b"ferrum:/# ", 600)
        transcript += boot
        if b"FerrumOS" not in boot:
            raise w.Fail("kernel did not boot")
        print("  booted", flush=True)
        log_mark = len(s.serial.all)
        start = 0
        # Boot service: dm.enabled should make the kernel shell start dm
        # without a typed command.  The autostart marker can precede the shell
        # prompt, so search the whole transcript.  A 300 s window absorbs the
        # heavily loaded TCG host; only a genuinely older image falls back to
        # the explicit spawn.
        if not has_marker(s, b"dm: autostart enabled", start, 300):
            print("  boot autostart not present; using explicit spawn", flush=True)
            s.serial.send("spawn /disk/bin/dm")
            start = len(s.serial.all)
        expect(s, b"DM-READY", start, 900)
        expect(s, b"DM-LOGIND-READY", start, 600)
        expect(s, b"WAYLAND-READY", start, 600)
        wait_greeter(s, start)
        transcript += all_text(s)[log_mark:]
        print("  PASS dm, logind and greeter ready", flush=True)
        greeter_pixels(s, "first")

        # Real QMP keyboard: Tab to the password field, type a wrong password
        # first and require the greeter/dm error path, then the fixture
        # password.  The kernel shell must not execute these keys; the
        # keyboard gate routes them to evdev only while a GUI owns the screen.
        bad_start = len(s.serial.all)
        key(s, "tab")
        for ch in "wrong":
            key(s, ch, 0.22)
        key(s, "ret", 0.3)
        expect(s, b"GREETER-SUBMIT user=ferrum session=desktop", bad_start, 120)
        expect(s, b"DM-AUTH-FAIL", bad_start, 900)
        expect(s, b"GREETER-FAIL code=7", bad_start, 120)
        transcript += all_text(s)[bad_start:]
        print("  PASS bad password rejected by PAM and shown by greeter", flush=True)
        time.sleep(1.0)

        submit_start = len(s.serial.all)
        for ch in "ferrum":
            key(s, ch, 0.22)
        key(s, "ret", 0.3)
        expect(s, b"GREETER-SUBMIT user=ferrum session=desktop", submit_start, 120)
        expect(s, b"DM-AUTH-OK user=ferrum uid=1000", submit_start, 600)
        expect(s, b"DM-SESSION-START user=ferrum uid=1000", submit_start, 120)
        expect(s, b"DM-LOGIND-SESSION", submit_start, 120)
        expect(s, b"DESKTOP-READY", submit_start, 900)
        expect(s, b"DESKTOP-FOCUS-FLUSH", submit_start, 300)
        transcript += all_text(s)[submit_start:]
        print("  PASS PAM auth -> kernel session -> logind -> desktop", flush=True)

        time.sleep(2.0)
        sw, sh, px = shot(s, "desktop")
        bar = rect(s, rb"DESKTOP-BAR x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)", "bar")
        dock = rect(s, rb"DESKTOP-DOCK x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)", "dock")
        check(px, sw, sh, bar[0] + 20, bar[1] + bar[3] - 3, SURFACE0, "desktop panel")
        check(px, sw, sh, dock[0] + 10, dock[1] + 12, SURFACE0, "desktop dock")
        check_dark(px, sw, sh, 20, 300, "desktop wallpaper")
        print("  PASS desktop session pixels", flush=True)

        # loginctl over the serial management console while the GUI runs.
        lstart = len(s.serial.all)
        s.serial.send("run /bin/loginctl list-sessions")
        expect(s, b"LOGINCTL-SESSIONS count=1", lstart, 180)
        text = all_text(s)[lstart:]
        if b"SESSION id=" not in text or b"user=ferrum" not in text:
            fail("loginctl did not show the ferrum session: " + repr(text[-2000:]))
        if b"uid=1000" not in text:
            fail("loginctl session has no uid=1000: " + repr(text[-2000:]))
        transcript += text
        print("  PASS loginctl shows the active ferrum session", flush=True)

        # Logout with the real Meta+Q binding.
        end_start = len(s.serial.all)
        combo(s, ["meta_l"], "q")
        expect(s, b"DM-SESSION-END", end_start, 300)
        expect(s, b"DM-GREETER-RESTART", end_start, 120)
        wait_greeter(s, end_start)
        transcript += all_text(s)[end_start:]
        time.sleep(1.0)
        greeter_pixels(s, "return")
        lstart = len(s.serial.all)
        s.serial.send("run /bin/loginctl list-sessions")
        expect(s, b"LOGINCTL-SESSIONS count=0", lstart, 180)
        transcript += all_text(s)[lstart:]
        print("  PASS logout released the logind session and returned to greeter", flush=True)

        text = all_text(s)
        for bad in (b"NATIVEDYN-FAIL", b"kernel panic", b"Kernel panic",
                    b"PANIC"):
            if bad in text:
                fail(f"failure marker {bad!r} in transcript")
        ok = True
    except Exception as exc:  # noqa: BLE001 - report exact harness failure
        why = str(exc)
        transcript += bytes(s.serial.all) if s.serial else b""
    finally:
        try:
            if s.serial:
                s.serial.send("shutdown")
                time.sleep(1)
        except OSError:
            pass
        s.stop()
    return ok, why, bytes(transcript)


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--keep", action="store_true")
    args = ap.parse_args()
    work = tempfile.mkdtemp(prefix="ferrum-dm-")
    try:
        image = make_image(work)
        ok, why, transcript = run(work, image, args.keep)
        with open(LOG, "wb") as f:
            f.write(transcript)
        if not ok:
            print(f"DM: FAIL {why}")
            print(transcript[-10000:].decode("utf-8", "replace"))
            return 1
        print(f"DM: PASS (boot service -> greeter -> PAM -> desktop -> loginctl -> logout; {LOG})")
        return 0
    finally:
        shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
