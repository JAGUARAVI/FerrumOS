#!/usr/bin/env python3
"""Focused 0.1.4 all-in-one full-image smoke test (QEMU BIOS/TCG, QMP).

Boots `build/ferrum-full-bios.img`, proves the packaged SDDM autostart flag
selected the Breeze greeter, checks that all eight installed sessions are
listed and available, types the `ferrum` account password through the real
greeter/PAM/logind path, logs into the selected installed session, captures
QMP screenshots and confirms `loginctl list-sessions`.

This is intentionally a focused smoke, not eight separate session gates:
the subsystem gates own each session's deeper pixel/input/teardown checks.

Usage:
    python3 tests/desktop/full_image_test.py
    python3 tests/desktop/full_image_test.py --image build/ferrum-full-bios.img
    python3 tests/desktop/full_image_test.py --session hyprland
    python3 tests/desktop/full_image_test.py --session ferrum-x11
"""
from __future__ import annotations

import argparse
import os
import re
import sys
import time

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
BUILD = os.path.join(ROOT, "build")
sys.path.insert(0, os.path.join(ROOT, "tests", "wayland"))
sys.path.insert(0, os.path.join(ROOT, "tests", "nativejs"))
sys.path.insert(0, os.path.join(ROOT, "tests", "desktop"))

os.environ["PATH"] = os.path.join(ROOT, "tools", "qemu-slots") + os.pathsep + os.environ.get("PATH", "")
os.environ.setdefault("QEMU_SLOTS", "1")
os.environ.setdefault("FERRUM_QEMU_TMP_PREFIX", "qemu-full-smoke-")
os.environ.setdefault("FERRUM_QEMU_MEMORY", "2048")

import wayland_test as w  # noqa: E402
import sddm_full_test as sf  # noqa: E402

EXPECTED_SESSIONS = {
    "end4", "ferrum", "ferrum-gtk", "ferrum-x11",
    "gnome", "hyprland", "plasma", "sway",
}
DEFAULT_IMAGE = os.path.join(BUILD, "ferrum-full-bios.img")


def log(msg: str) -> None:
    print(msg, flush=True)


def shot(s, name: str) -> tuple[int, int, bytes, str]:
    ppm = os.path.join(BUILD, f"full-image-{name}.ppm")
    png = os.path.join(BUILD, f"full-image-{name}.png")
    s.qmp.screendump(ppm)
    sw, sh, px = w.read_ppm(ppm)
    if w.save_png(ppm, png):
        log(f"  wrote {png}")
    return sw, sh, px, png


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--image", default=DEFAULT_IMAGE)
    ap.add_argument("--session", default="ferrum",
                    help="installed session id to log into (default ferrum)")
    ap.add_argument("--keep", action="store_true")
    args = ap.parse_args()
    image = os.path.abspath(args.image)
    if not os.path.isfile(image):
        log(f"missing {image}; build it with tools/full_image.py")
        return 2
    s = w.Session(image, virtio=True, disk_if="virtio", keep=args.keep)
    ok = False
    try:
        s.start()
        log("  starting full image boot...")
        boot = s.serial.read_until(b"ferrum:/# ", 1200)
        if b"FerrumOS" not in boot:
            raise w.Fail("kernel did not boot: " + repr(boot[-2000:]))
        log("  booted to shell")
        sf.expect(s, b"sddm: autostart enabled by /disk/etc/sddm.enabled", 0, 300)
        sf.expect(s, b"SDDM-READY", 0, 900)
        sf.expect(s, b"SDDM-LOGIND-READY", 0, 600)
        sf.expect(s, b"WAYLAND-READY", 0, 600)
        sf.wait_greeter(s, 0)
        log("  PASS SDDM autostart, logind, greeter ready")

        text = bytes(s.serial.all)
        descs = re.findall(
            rb"SDDM-SESSION-DESC id=(\S+) name=\"([^\"]*)\" type=(\S+) .*?available=(\S+) reason=(\S+)",
            text)
        available = []
        for sid, name, typ, avail, reason in descs:
            log(f"    {sid.decode():12s} {typ.decode():7s} available={avail.decode():3s} "
                f"reason={reason.decode():12s} {name.decode()}")
            if avail == b"yes":
                available.append(sid.decode())
        if set(available) != EXPECTED_SESSIONS:
            raise w.Fail(f"available sessions {sorted(available)} != "
                         f"expected {sorted(EXPECTED_SESSIONS)}")
        if b"SDDM-GREETER-SESSIONS count=8" not in text:
            raise w.Fail("greeter did not report 8 installed sessions")
        if b"SDDM-GREETER-USERS count=1" not in text:
            raise w.Fail("release greeter should list only the ferrum account")
        if b"SDDM-GREETER-USER-ENTRY n=0 name=ferrum uid=1000" not in text:
            raise w.Fail("greeter did not list ferrum uid 1000")

        g = sf.greeter_geometry(s)
        time.sleep(1.0)
        sw, sh, px, _ = shot(s, "greeter")
        log(f"  greeter card={g['card']} screenshot={sw}x{sh}")
        card = (g["card"][0] + 20, g["card"][1] + 30)
        button = (g["button"][0] + 12, g["button"][1] + 12)
        log(f"  greeter card@{card}={w.pixel(px, sw, *card)} "
            f"button@{button}={w.pixel(px, sw, *button)}")

        # Click the account row and password field, type the alpha password
        # (all over QMP -> evdev -> greeter), then select the target session.
        rows = g["list"]
        sf.click(s, rows[0] + rows[2] // 2, rows[1] + 12, sw, sh)
        pw = g["pass"]
        sf.click(s, pw[0] + 40, pw[1] + pw[3] // 2, sw, sh)
        sf.type_text(s, "ferrum")
        sf.key(s, "tab")
        reached = False
        for _ in range(18):
            allsel = re.findall(rb"SDDM-GREETER-SESSION-SELECT id=(\S+)",
                                bytes(s.serial.all))
            if allsel and allsel[-1] == args.session.encode():
                reached = True
                break
            sf.key(s, "down")
            time.sleep(0.4)
        if not reached:
            raise w.Fail(f"session chooser never selected {args.session}")
        log(f"  PASS session chooser selected {args.session}")

        sub = len(s.serial.all)
        sf.key(s, "ret", 0.3)
        sf.expect(s, b"SDDM-GREETER-SUBMIT user=ferrum", sub, 300)
        sf.expect(s, b"SDDM-AUTH-OK user=ferrum uid=1000", sub, 900)
        sf.expect(s, b"SDDM-SESSION-START user=ferrum uid=1000", sub, 300)
        sf.expect(s, b"SDDM-LOGIND-SESSION", sub, 300)
        sf.expect(s, b"FERRUM-SESSION-EXEC", sub, 300)
        sf.expect(s, (f"SESSION-START id={args.session}").encode(), sub, 300)
        if args.session == "ferrum":
            sf.expect(s, b"DESKTOP-READY", sub, 900)
        elif args.session == "ferrum-x11":
            sf.expect(s, b"X11-PROBE-READY", sub, 600)
            sf.expect(s, b"X11-PROBE-REPAINT-DONE", sub, 600)
        else:
            end = time.time() + 240
            while time.time() < end:
                blob = bytes(s.serial.all)[sub:]
                if b"DE-SESSION-MAP-OK" in blob:
                    break
                if b"SDDM-SESSION-END" in blob or b"SESSION-ERROR" in blob:
                    raise w.Fail(f"{args.session} failed: " +
                                 blob[-4000:].decode("utf-8", "replace"))
                time.sleep(0.5)
            else:
                raise w.Fail(f"timeout waiting for {args.session} DE-SESSION-MAP-OK")
        log(f"  PASS typed login -> PAM -> logind -> {args.session}")

        time.sleep(3.0)
        sw2, sh2, px2, _ = shot(s, "desktop")
        colors = set()
        for y in range(0, sh2, 20):
            for x in range(0, sw2, 20):
                r, g_, b_ = w.pixel(px2, sw2, x, y)
                colors.add((r // 16, g_ // 16, b_ // 16))
        if len(colors) < 2:
            raise w.Fail(f"desktop scanout is a flat colour: {colors}")
        log(f"  desktop screenshot {sw2}x{sh2}, coarse colours={len(colors)}")

        lstart = len(s.serial.all)
        s.serial.send("run /bin/loginctl list-sessions")
        sf.expect(s, b"LOGINCTL-SESSIONS count=1", lstart, 300)
        lt = bytes(s.serial.all)[lstart:]
        if b"user=ferrum" not in lt:
            raise w.Fail("loginctl did not show the ferrum session")
        log("  PASS loginctl shows the ferrum session")
        ok = True
    except Exception as exc:  # noqa: BLE001
        log(f"FULL-IMAGE: FAIL {exc}")
        try:
            log("serial tail: " +
                bytes(s.serial.all)[-6000:].decode("utf-8", "replace"))
        except Exception:
            pass
    finally:
        try:
            if s.serial:
                s.serial.send("shutdown", pace=0.01)
                time.sleep(2)
        except Exception:
            pass
        s.stop()
    log("FULL-IMAGE: PASS" if ok else "FULL-IMAGE: FAILED")
    return 0 if ok else 1


if __name__ == "__main__":
    raise SystemExit(main())
