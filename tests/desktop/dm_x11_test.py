#!/usr/bin/env python3
"""FerrumOS display-manager X11 gate (real rootless Xwayland).

Logs in through the same typed-username PAM/logind display-manager path as
`tests/desktop/sddm_test.py`, selecting the installed `ferrum-x11` xsession.
The session launcher starts the real Ubuntu Xwayland 24.1.6 as a client of
dm's native wl_shm compositor, starts the X11 redirect window manager, and
runs the real libX11 probe as the logged-in uid.  QMP pixels, a QMP key and
logout are asserted; nothing in this gate is a stub X server.

Usage: tests/desktop/dm_x11_test.py [--keep]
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
sys.path.insert(0, os.path.join(ROOT, "tests", "desktop"))

os.environ["PATH"] = os.path.join(ROOT, "tools", "qemu-slots") + os.pathsep + os.environ.get("PATH", "")
os.environ.setdefault("QEMU_SLOTS", "1")

import wayland_test as w  # noqa: E402
import sddm_test as sm  # noqa: E402
import de_session_test as de  # noqa: E402
from dm_image import build_disk  # noqa: E402

BUILD = os.path.join(ROOT, "build")
BIOS = os.path.join(BUILD, "ferrum-bios.img")
STAGE = os.path.join(ROOT, "compat", "x11", "stage")
LOG = os.path.join(BUILD, "dm-x11-test.log")


def build_components() -> None:
    # The X11 session needs the current native session launcher and the
    # static Linux exec shim.  `make test-dm-x11` depends on USER_STAMP for
    # the former; build either directly so a debug --image run is also
    # self-contained.
    if not os.path.exists(de.SESSION):
        r = subprocess.run(["rustc", *de.RUST_FLAGS,
                            os.path.join(ROOT, "user", "programs", "session.rs"),
                            "-o", de.SESSION], capture_output=True, text=True)
        if r.returncode != 0:
            raise w.Fail(f"build session: {r.stdout}{r.stderr}")
    if not os.path.exists(de.LAUNCH):
        r = subprocess.run(["gcc", "-O2", "-Wall", "-Wextra", "-static", "-no-pie",
                            os.path.join(ROOT, "tests", "desktop", "de_launch.c"),
                            "-o", de.LAUNCH], capture_output=True, text=True)
        if r.returncode != 0:
            raise w.Fail(f"build de-launch: {r.stdout}{r.stderr}")
    diskbin = os.path.join(BUILD, "diskbin")
    fixtures = [
        ("x11-launch", "x11_launch.c", ["-static", "-O2", "-no-pie"]),
        ("x11-wm", "x11_wm.c", ["-O2", "-lX11", "-lXcomposite"]),
        ("x11-probe", "x11_probe.c", ["-O2", "-lX11"]),
    ]
    os.makedirs(diskbin, exist_ok=True)
    for name, src, flags in fixtures:
        out = os.path.join(diskbin, name)
        srcpath = os.path.join(ROOT, "tests", "x11", src)
        if os.path.exists(out) and os.path.getmtime(out) >= os.path.getmtime(srcpath):
            continue
        r = subprocess.run(["gcc", "-Wall", "-Wextra", "-o", out, srcpath, *flags],
                           capture_output=True, text=True)
        if r.returncode != 0:
            raise w.Fail(f"build {name}: {r.stdout}{r.stderr}")
    if not os.path.isdir(os.path.join(ROOT, "compat", "x11", "cache", "root")):
        raise w.Fail("compat/x11 cache missing; run compat/x11/fetch.sh")
    r = subprocess.run([sys.executable, os.path.join(ROOT, "compat", "x11", "stage.py")],
                       capture_output=True, text=True)
    if r.returncode != 0:
        raise w.Fail("compat/x11 stage failed:\n" + r.stdout + r.stderr)


def make_image(work: str) -> str:
    build_components()
    if not os.path.exists(BIOS):
        raise w.Fail("missing build/ferrum-bios.img; run make")
    diskbin = os.path.join(BUILD, "diskbin")
    pam = os.path.join(BUILD, "pam")
    files: list[tuple[str, str]] = []
    for name in ("greeter", "dm", "dm-auth", "ferrum-session", "dbusd"):
        files.append((os.path.join(diskbin, name), "/bin/" + name))
    files.append((os.path.join(BUILD, "user", "session.elf"), "/bin/session"))
    # The session launcher starts every Linux-ABI component through the
    # static native exec shim, including the static x11-launch helper.
    files.append((os.path.join(BUILD, "de-launch"), "/bin/de-launch"))
    # Keep the whole DT_NEEDED closure of libpam.so.0; a subset fails in the
    # native loader before PAM is ever entered.
    for name in ("libpam.so.0", "libpam_unix.so", "libpam_permit.so",
                 "libpam_deny.so", "libpam_limits.so", "libpam_env.so",
                 "libpam_nologin.so", "libpam_systemd.so", "libpam_loginuid.so",
                 "libpam_securetty.so", "libpam_motd.so", "libpam_mail.so",
                 "libpam_umask.so", "libpam_faillock.so", "libpam_pwquality.so",
                 "libpam_keyinit.so", "libpam_gnome_keyring.so"):
        files.append((os.path.join(pam, name), "/lib/" + name))
    files += [
        (os.path.join(ROOT, "tests", "pam", "pam.d", "ferrum-dm"),
         "/etc/pam.d/ferrum-dm"),
        (os.path.join(ROOT, "tests", "pam", "pam.d", "ferrum-dm-x11"),
         "/etc/pam.d/ferrum-dm-x11"),
        (os.path.join(ROOT, "tests", "pam", "limits.conf"),
         "/etc/security/limits.conf"),
        (os.path.join(ROOT, "tests", "pam", "environment"), "/etc/environment"),
    ]
    for name in sorted(os.listdir(os.path.join(STAGE, "bin"))):
        files.append((os.path.join(STAGE, "bin", name), "/bin/" + name))
    for name in sorted(os.listdir(os.path.join(STAGE, "lib"))):
        files.append((os.path.join(STAGE, "lib", name), "/lib/" + name))
    files.append((os.path.join(STAGE, "lib64", "ld-linux-x86-64.so.2"),
                  "/lib64/ld-linux-x86-64.so.2"))
    for dirpath, _dirnames, names in os.walk(os.path.join(STAGE, "share")):
        for name in names:
            src = os.path.join(dirpath, name)
            rel = os.path.relpath(src, os.path.join(STAGE, "share"))
            if rel == os.path.join("xkb", "us.xkb"):
                # The X11-lane stage carries a tiny X11-only keymap; the DM
                # compositor needs the real XKB keymap the DE gate uses, or a
                # key event terminates the native greeter.
                continue
            files.append((src, "/share/" + rel))
    files.append((os.path.join(ROOT, "tests", "gtk", "fixtures", "us.xkb"),
                  "/share/xkb/us.xkb"))
    files.append((os.path.join(ROOT, "system", "sessions", "xsessions",
                               "ferrum-x11.desktop"),
                  "/usr/share/xsessions/ferrum-x11.desktop"))
    flag = os.path.join(work, "dm.enabled")
    with open(flag, "w", encoding="ascii") as f:
        f.write("1\n")
    files.append((flag, "/etc/ferrum/dm.enabled"))
    print(f"  injecting {len(files)} files (one FFS2 transaction)")
    return build_disk(work, files)


def login(s, username: str, password: str, session_id: str) -> int:
    start = len(s.serial.all)
    # The X11 image can finish the greeter's first frame before its internal
    # username focus settles; click the field the greeter reported so the
    # typed account does not race the session-selector focus.
    time.sleep(1.0)
    user = sm.rect(s, rb"GREETER-USERNAME x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)",
                   "username")
    s.qmp.abs((user[0] + user[2] // 2) * 32767 // 1279,
              (user[1] + user[3] // 2) * 32767 // 799)
    time.sleep(0.5)
    sm.type_text(s, username)
    sm.key(s, "tab")
    sm.expect(s, b"GREETER-USERNAME value=" + username.encode(), start, 120)
    sm.type_text(s, password)
    sm.key(s, "tab")
    for _ in range(8):
        text = bytes(s.serial.all)[start:]
        m = re.findall(rb"GREETER-SESSION-SELECT id=([^\s]+)", text)
        if m and m[-1].decode() == session_id:
            break
        sm.key(s, "down")
    sm.expect(s, ("GREETER-SESSION-SELECT id=" + session_id).encode(), start, 120)
    sm.key(s, "ret", 0.3)
    return start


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
        start = 0
        if not sm.has_marker(s, b"dm: autostart enabled", 0, 300):
            s.serial.send("spawn /disk/bin/dm")
            start = len(s.serial.all)
        sm.expect(s, b"DM-READY", start, 900)
        sm.expect(s, b"DM-LOGIND-READY", start, 600)
        sm.expect(s, b"WAYLAND-READY", start, 600)
        sm.wait_greeter(s, start)
        sm.expect(s, b"GREETER-SESSION-ENTRY id=ferrum-x11 ", start, 120)
        sm.expect(s, b"GREETER-SESSION-ENTRY id=ferrum label=", start, 120)
        print("  PASS greeter lists the X11 xsession", flush=True)

        submit = login(s, "ferrum", "ferrum", "ferrum-x11")
        sm.expect(s, b"GREETER-SUBMIT user=ferrum session=ferrum-x11", submit, 120)
        sm.expect(s, b"DM-AUTH-OK user=ferrum uid=1000", submit, 900)
        sm.expect(s, b"DM-SESSION-START user=ferrum uid=1000 session=ferrum-x11", submit, 120)
        # The launcher and the Xwayland/WM serial output share the console;
        # accept the marker separately from the session's own start line.
        sm.expect(s, b"FERRUM-SESSION-EXEC", submit, 300)
        sm.expect(s, b"SESSION-START id=ferrum-x11 ", submit, 300)
        sm.expect(s, b"SESSION-X11-SERVER-READY socket=/tmp/.X11-unix/X0", submit, 900)
        sm.expect(s, b"X11-LAUNCH mode=xwayland", submit, 300)
        sm.expect(s, b"WAYLAND-CLIENT", submit, 900)
        sm.expect(s, b"X11-WM-READY", submit, 900)
        sm.expect(s, b"X11-PROBE-READY", submit, 1200)
        sm.expect(s, b"X11-PROBE-REPAINT-DONE", submit, 900)
        sm.expect(s, b"WAYLAND-XWAYLAND-SURFACE", submit, 300)
        transcript += bytes(s.serial.all)[submit:]
        print("  PASS PAM/logind -> Xwayland + X11 WM + libX11 client", flush=True)

        time.sleep(1.0)
        mapm = None
        end = time.time() + 60
        while time.time() < end:
            found = re.findall(
                rb"WAYLAND-MAP client=(\d+) surface=(\d+) x=(-?\d+) y=(-?\d+) "
                rb"w=(\d+) h=(\d+)", bytes(s.serial.all))
            for m in reversed(found):
                if int(m[4]) == 320 and int(m[5]) == 240:
                    mapm = m
                    break
            if mapm:
                break
            time.sleep(0.5)
        if not mapm:
            raise w.Fail("no mapped 320x240 X11 probe surface")
        px, py, pw, ph = (int(mapm[2]), int(mapm[3]),
                          int(mapm[4]), int(mapm[5]))
        ppm = os.path.join(work, "dm-x11.ppm")
        s.qmp.screendump(ppm)
        sw, sh, pix = w.read_ppm(ppm)
        w.check_rgb(pix, sw, sh, px + 10, py + 10, (255, 0, 0), "probe TL")
        w.check_rgb(pix, sw, sh, px + pw - 10, py + 10, (0, 255, 0), "probe TR")
        w.check_rgb(pix, sw, sh, px + 10, py + ph - 10, (0, 0, 255), "probe BL")
        w.check_rgb(pix, sw, sh, px + pw - 10, py + ph - 10,
                    (255, 255, 255), "probe BR")
        w.check_rgb(pix, sw, sh, px + pw // 2, py + ph // 2, (0, 0, 0),
                    "probe centre")
        w.save_png(ppm, os.path.join(BUILD, "dm-x11-probe.png"))
        print(f"  PASS QMP pixels: {sw}x{sh} X11 probe at {px},{py} {pw}x{ph}",
              flush=True)

        # QMP key -> DM compositor wl_seat -> Xwayland -> X11 KeyPress; the
        # probe repaints its top-left quadrant yellow.
        s.qmp.key("a")
        sm.expect(s, b"X11-PROBE-KEY", submit, 300)
        deadline = time.time() + 20
        yellow = False
        while time.time() < deadline:
            s.qmp.screendump(ppm)
            sw, sh, pix = w.read_ppm(ppm)
            if w.pixel(pix, sw, px + 10, py + 10) == (255, 255, 0):
                yellow = True
                break
            time.sleep(0.25)
        if not yellow:
            raise w.Fail("X11 probe did not repaint after the QMP key")
        print("  PASS QMP key reaches the X11 client", flush=True)

        # 'q' exits the probe; the session launcher reaps Xwayland/WM, dm
        # releases logind and restarts the greeter.
        end_start = len(s.serial.all)
        s.qmp.key("q")
        sm.expect(s, b"SESSION-CLIENT-EXIT", end_start, 300)
        sm.expect(s, b"SESSION-DONE id=ferrum-x11", end_start, 300)
        sm.expect(s, b"DM-SESSION-END", end_start, 300)
        sm.expect(s, b"DM-GREETER-RESTART", end_start, 300)
        sm.wait_greeter(s, end_start)
        transcript += bytes(s.serial.all)[end_start:]
        lstart = len(s.serial.all)
        s.serial.send("run /bin/loginctl list-sessions")
        sm.expect(s, b"LOGINCTL-SESSIONS count=0", lstart, 240)
        transcript += bytes(s.serial.all)[lstart:]
        print("  PASS X11 logout released logind and returned to greeter",
              flush=True)
        ok = True
    except Exception as exc:  # noqa: BLE001 - report exact failure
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
    ap.add_argument("--image", default=None,
                    help="debug: boot a prepared disk image (skips packaging)")
    args = ap.parse_args()
    work = tempfile.mkdtemp(prefix="ferrum-dm-x11-")
    try:
        image = args.image or make_image(work)
        ok, why, transcript = run(work, image, args.keep)
        with open(LOG, "wb") as f:
            f.write(transcript)
        if not ok:
            print(f"DM-X11: FAIL {why}")
            print(transcript[-12000:].decode("utf-8", "replace"))
            return 1
        print("DM-X11: PASS (typed greeter -> PAM/logind -> Xwayland session "
              f"-> QMP pixels/input -> logout; {LOG})")
        return 0
    finally:
        if not args.keep:
            shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    raise SystemExit(main())
