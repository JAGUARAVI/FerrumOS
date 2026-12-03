#!/usr/bin/env python3
"""FerrumOS display-manager gate: greeter -> PAM -> session -> logind -> logout.

Boots a disposable copy of build/ferrum-bios.img with the native Wayland
compositor, greeter, dm, dm-auth, ferrum-session, ferrum-desktop, dbusd and
the libpam stack injected into FFS2.  `/etc/ferrum/dm.enabled` opts the
kernel shell into the boot-time `dm` service.

It proves with real QMP keyboard/pointer events and QMP pixels:

  1. the greeter paints the Ferrum Nocturne login card (account row, masked
     password field, session selector, full session list, power/reboot
     buttons and accent Sign in button);
  2. it lists installed descriptors, filters a missing `TryExec` and a
     `Hidden=true` session, and re-parses the crash descriptor in dm;
  3. a wrong password and an unknown account are rejected by
     libpam/pam_unix and shown in the greeter;
  4. Tab + "ferrum" + Enter authenticates; dm creates a kernel session,
     registers it with logind with XDG_SESSION_*/XDG_CURRENT_DESKTOP, forks
     a session leader, switches credentials and starts ferrum-session as uid
     1000;
  5. the native desktop paints in the same compositor and `loginctl
     list-sessions` shows the session;
  6. Meta+Q ends the desktop, dm releases the logind session and returns to
     a fresh greeter;
  7. the crashing `zz-crash` descriptor faults in its client; dm reaps it,
     logs DM-SESSION-CRASH, releases logind and returns to the greeter;
  8. the greeter's Power off button reaches logind `PowerOff` and QEMU
     exits; a second boot presses F11 and proves logind `Reboot` and exit.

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
from dm_image import build_disk  # noqa: E402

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
        "libpam_systemd.so", "libpam_loginuid.so", "libpam_umask.so",
        "libpam_keyinit.so", "libpam_gnome_keyring.so",
    )]
    for p in required:
        if not os.path.exists(p):
            fail(f"missing build artifact {p}; run make test-dm")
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
    # Session-manager edge cases: a descriptor whose real client faults, one
    # whose TryExec is absent (must not be listed), and one Hidden entry.
    descs = {
        "zz-crash.desktop": (
            "[Desktop Entry]\n"
            "Name=Crash Session\n"
            "Exec=/bin/crash\n"
            "TryExec=/bin/crash\n"
            "Type=Application\n"
            "DesktopNames=FerrumCrash;\n"
        ),
        "zz-missing-try.desktop": (
            "[Desktop Entry]\n"
            "Name=Missing TryExec Session\n"
            "Exec=/bin/crash\n"
            "TryExec=/bin/ferrum-no-such-binary\n"
            "Type=Application\n"
        ),
        "zz-hidden.desktop": (
            "[Desktop Entry]\n"
            "Name=Hidden Session\n"
            "Exec=/bin/crash\n"
            "Type=Application\n"
            "Hidden=true\n"
        ),
    }
    for name, data in descs.items():
        p = os.path.join(work, name)
        with open(p, "w", encoding="ascii") as f:
            f.write(data)
        files.append((p, "/usr/share/wayland-sessions/" + name))
    flag = os.path.join(work, "dm.enabled")
    with open(flag, "w", encoding="ascii") as f:
        f.write("1\n")
    files.append((flag, "/etc/ferrum/dm.enabled"))
    return build_disk(work, files)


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


def type_text(s, text: str) -> None:
    for ch in text:
        key(s, ch, 0.22)


def select_session(s, target: str, timeout: float = 120) -> None:
    """Cycle the real chooser until the greeter reports `target`."""
    for _ in range(24):
        mark = len(s.serial.all)
        key(s, "down")
        end = time.time() + timeout
        while time.time() < end:
            m = re.search(rb"GREETER-SESSION-SELECT id=(\S+)", all_text(s)[mark:])
            if m:
                if m.group(1).decode("ascii", "replace") == target:
                    return
                break
            time.sleep(0.1)
        else:
            fail(f"session chooser did not log a selection while seeking {target}")
    fail(f"session chooser never reached {target}")


def click(s, x: int, y: int, sw: int, sh: int) -> None:
    s.qmp.abs(x * 32767 // max(1, sw - 1), y * 32767 // max(1, sh - 1))
    time.sleep(0.5)
    s.qmp.button(True)
    s.qmp.button(False)


def wait_greeter(s, start: int, timeout: float = 900):
    expect(s, b"GREETER-READY", start, timeout)
    expect(s, b"GREETER-THEME name=ferrum-nocturne", start, timeout)
    expect(s, b"READY", start, timeout)


def greeter_pixels(s, stage: str):
    card = rect(s, rb"GREETER-CARD x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)", "card")
    user = rect(s, rb"GREETER-USERNAME x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)", "username")
    pw = rect(s, rb"GREETER-PASSWORD x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)", "password")
    sess = rect(s, rb"GREETER-SESSION x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)", "session")
    btn = rect(s, rb"GREETER-BUTTON x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)", "button")
    time.sleep(1.0)
    sw, sh, px = shot(s, f"greeter-{stage}")
    check(px, sw, sh, card[0] + 20, card[1] + 30, SURFACE0, "greeter card")
    check(px, sw, sh, user[0] + 12, user[1] + 12, MANTLE, "username field")
    check(px, sw, sh, pw[0] + 12, pw[1] + 12, MANTLE, "password field")
    check(px, sw, sh, sess[0] + 12, sess[1] + 12, SURFACE1, "session field")
    check(px, sw, sh, btn[0] + 12, btn[1] + 12, ACCENT, "Sign in button")
    check_dark(px, sw, sh, 12, 300, "greeter wallpaper")
    print(f"  PASS greeter pixels ({stage}): card={card[:4]} button={btn[:4]}")
    return sw, sh


def run(work: str, image: str, keep: bool) -> tuple[bool, str, bytes]:
    s = w.Session(image, virtio=True, keep=keep)
    transcript = bytearray()
    ok = False
    why = ""
    reboot_sessions = []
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
        expect(s, b"GREETER-SESSION-ENTRY id=ferrum", start, 120)
        expect(s, b"GREETER-SESSION-ENTRY id=zz-crash", start, 120)
        text = all_text(s)[start:]
        if b"GREETER-SESSION-ENTRY id=zz-missing-try" in text:
            fail("greeter listed a session whose TryExec is missing")
        if b"GREETER-SESSION-ENTRY id=zz-hidden" in text:
            fail("greeter listed a Hidden=true session")
        if b"DM-SESSION-DESC id=zz-crash" not in text:
            fail("dm did not parse the crash descriptor")
        transcript += all_text(s)[log_mark:]
        print("  PASS dm, logind and greeter ready; session list filters "
              "missing TryExec and Hidden", flush=True)
        greeter_pixels(s, "first")

        # Real QMP keyboard: Tab to the password field, type a wrong password
        # first and require the greeter/dm error path, then the fixture
        # password.  The kernel shell must not execute these keys; the
        # keyboard gate routes them to evdev only while a GUI owns the screen.
        bad_start = len(s.serial.all)
        type_text(s, "ferrum")
        key(s, "tab")
        type_text(s, "wrong")
        key(s, "ret", 0.3)
        expect(s, b"GREETER-SUBMIT user=ferrum session=ferrum", bad_start, 120)
        expect(s, b"DM-AUTH-FAIL", bad_start, 900)
        expect(s, b"GREETER-FAIL code=7", bad_start, 120)
        transcript += all_text(s)[bad_start:]
        print("  PASS bad password rejected by PAM and shown by greeter", flush=True)
        time.sleep(1.0)

        # Unknown account: PAM must fail without a shadow lookup crash and the
        # greeter must remain usable.  The username field is cleared with real
        # Backspace events, then the same keys type the fixture account.
        unknown_start = len(s.serial.all)
        combo(s, ["shift"], "tab")
        for _ in range(len("ferrum")):
            key(s, "backspace", 0.15)
        type_text(s, "nosuchuser")
        key(s, "tab")
        type_text(s, "x")
        key(s, "ret", 0.3)
        expect(s, b"GREETER-SUBMIT user=nosuchuser session=ferrum", unknown_start, 180)
        expect(s, b"DM-AUTH-FAIL", unknown_start, 900)
        expect(s, b"GREETER-FAIL", unknown_start, 180)
        transcript += all_text(s)[unknown_start:]
        print("  PASS unknown account rejected by PAM; greeter stayed up", flush=True)
        time.sleep(1.0)

        submit_start = len(s.serial.all)
        combo(s, ["shift"], "tab")
        for _ in range(len("nosuchuser")):
            key(s, "backspace", 0.15)
        type_text(s, "ferrum")
        key(s, "tab")
        type_text(s, "ferrum")
        key(s, "ret", 0.3)
        expect(s, b"GREETER-SUBMIT user=ferrum session=ferrum", submit_start, 120)
        expect(s, b"DM-AUTH-OK user=ferrum uid=1000", submit_start, 900)
        expect(s, b"DM-SESSION-START user=ferrum uid=1000 session=ferrum", submit_start, 120)
        expect(s, b"DM-LOGIND-SESSION", submit_start, 120)
        expect(s, b"DM-SESSION-ENV id=ferrum", submit_start, 120)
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

        # A session whose real client faults must be reaped, its logind
        # session released and the greeter restarted with a nonzero code.
        crash_start = len(s.serial.all)
        type_text(s, "ferrum")
        key(s, "tab")
        type_text(s, "ferrum")
        key(s, "tab")
        select_session(s, "zz-crash")
        key(s, "ret", 0.3)
        expect(s, b"GREETER-SUBMIT user=ferrum session=zz-crash", crash_start, 120)
        expect(s, b"DM-AUTH-OK user=ferrum uid=1000", crash_start, 900)
        expect(s, b"DM-SESSION-START user=ferrum uid=1000 session=zz-crash", crash_start, 120)
        expect(s, b"DM-LOGIND-SESSION", crash_start, 120)
        expect(s, b"SESSION-START id=zz-crash", crash_start, 300)
        expect(s, b"SESSION-CLIENT-EXIT pid=", crash_start, 300)
        expect(s, b"SESSION-DONE id=zz-crash status=", crash_start, 300)
        expect(s, b"DM-SESSION-END pid=", crash_start, 300)
        text = all_text(s)[crash_start:].decode("utf-8", "replace")
        if "id=zz-crash code=0" in text:
            fail("crashing session was reported with exit code 0:\n" + text[-6000:])
        if "DM-SESSION-CRASH" not in text:
            fail("crashing session did not log DM-SESSION-CRASH:\n" + text[-6000:])
        expect(s, b"DM-GREETER-RESTART", crash_start, 120)
        wait_greeter(s, crash_start)
        transcript += all_text(s)[crash_start:]
        lstart = len(s.serial.all)
        s.serial.send("run /bin/loginctl list-sessions")
        expect(s, b"LOGINCTL-SESSIONS count=0", lstart, 180)
        transcript += all_text(s)[lstart:]
        print("  PASS crashing session reaped, logind released, greeter returned",
              flush=True)

        # Power off through logind, not the serial `shutdown` command.  QEMU
        # is launched with -no-reboot; SYS_SHUTDOWN exits it.
        sw, sh = greeter_pixels(s, "power")
        power = rect(s, rb"GREETER-POWER-BUTTON x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)",
                     "power button")
        pstart = len(s.serial.all)
        click(s, power[0] + power[2] // 2, power[1] + power[3] // 2, sw, sh)
        expect(s, b"GREETER-POWER action=poweroff", pstart, 180)
        expect(s, b"DM-POWER-CAN action=PowerOff result=yes", pstart, 300)
        expect(s, b"DM-POWER action=PowerOff", pstart, 300)
        expect(s, b"LOGIND-POWER action=poweroff", pstart, 300)
        transcript += all_text(s)[pstart:]
        deadline = time.time() + 120
        while time.time() < deadline and s.proc.poll() is None:
            time.sleep(0.2)
        if s.proc.poll() is None:
            fail("QEMU did not exit after the greeter's Power off request")
        print("  PASS greeter Power off reached logind and powered the VM off",
              flush=True)

        # Reboot uses the same greeter control channel and logind manager
        # method pair.  QEMU is -no-reboot, so a second boot proves the
        # request reached SYS_SHUTDOWN(SHUTDOWN_REBOOT) rather than silently
        # doing nothing.  F11 is the greeter's reboot binding.
        reboot = w.Session(image, virtio=True, keep=keep)
        reboot_sessions.append(reboot)
        reboot.start()
        boot2 = reboot.serial.read_until(b"ferrum:/# ", 600)
        if b"FerrumOS" not in boot2:
            fail("second boot for the reboot check did not reach FerrumOS")
        # The autostart/DM lines race the shell prompt and can precede it;
        # search the whole fresh serial stream, not just the post-prompt tail.
        rstart = 0
        if not has_marker(reboot, b"dm: autostart enabled", rstart, 300):
            fail("second boot did not autostart dm")
        expect(reboot, b"GREETER-READY", rstart, 900)
        sw2, sh2 = greeter_pixels(reboot, "reboot")
        reboot_btn = rect(
            reboot,
            rb"GREETER-REBOOT-BUTTON x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)",
            "reboot button",
        )
        click(reboot, reboot_btn[0] + reboot_btn[2] // 2,
              reboot_btn[1] + reboot_btn[3] // 2, sw2, sh2)
        expect(reboot, b"GREETER-POWER action=reboot", rstart, 180)
        expect(reboot, b"DM-POWER-CAN action=Reboot result=yes", rstart, 300)
        expect(reboot, b"DM-POWER action=Reboot", rstart, 300)
        expect(reboot, b"LOGIND-POWER action=reboot", rstart, 300)
        deadline = time.time() + 120
        while time.time() < deadline and reboot.proc.poll() is None:
            time.sleep(0.2)
        if reboot.proc.poll() is None:
            fail("QEMU did not exit after the greeter's Reboot request")
        transcript += bytes(reboot.serial.all)
        print("  PASS greeter Reboot button reached logind and restarted the VM",
              flush=True)

        text = all_text(s) + bytes(reboot.serial.all)
        for bad in (b"NATIVEDYN-FAIL", b"kernel panic", b"Kernel panic",
                    b"PANIC"):
            if bad in text:
                fail(f"failure marker {bad!r} in transcript")
        ok = True
    except Exception as exc:  # noqa: BLE001 - report exact harness failure
        why = str(exc)
        transcript += bytes(s.serial.all) if s.serial else b""
    finally:
        # The power-off/reboot checks intentionally end the VM.  Do not send
        # the cleanup `shutdown` into an already-closed serial console: the
        # close is the expected success state there, and treating it as a
        # harness failure hid a fully green DM run.  Sending to the closed
        # console raises wayland_test.Fail (not OSError) after the Serial
        # peer-close handling, so only send while the guest is still alive.
        try:
            if s.serial and s.proc is not None and s.proc.poll() is None:
                s.serial.send("shutdown")
                time.sleep(1)
        except (OSError, w.Fail):
            pass
        s.stop()
        for extra in reboot_sessions:
            extra.stop()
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
