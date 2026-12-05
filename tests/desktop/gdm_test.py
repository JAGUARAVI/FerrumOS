#!/usr/bin/env python3
"""FerrumOS GDM-shaped greeter gate.

The second greeter of the lane, separately packaged as `ferrum-gdm`:

  1. `/bin/gdm` reads `/etc/gdm/gdm.conf`, starts the native compositor and
     an unprivileged `/bin/gdm-greeter` (uid 999);
  2. the greeter paints the GDM-shaped card — account row, password entry,
     Sign in, session chooser and the power tool row — with the
     `gdm-ferrum` theme name and the real account list;
  3. the `ferrum` account authenticates through `/etc/pam.d/gdm-password`
     (native libpam, `pam_unix`, `pam_systemd kernel=0`);
  4. the selected installed session starts as a logind session, maps and is
     painted, receives QMP input, and logs out cleanly;
  5. `/disk/etc/gdm/state` remembers the account+session, and the greeter
     Power button powers the machine off through logind; the image passes
     host fsck afterwards.

This is GDM's *shape* and session flow on FerrumOS, not GNOME's GDM source,
a GDM-owned Wayland compositor, or Qt/GJS theme compatibility.

Usage: tests/desktop/gdm_test.py [--keep] [--image IMG] [--stage]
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
BUILD = os.path.join(ROOT, "build")
sys.path.insert(0, os.path.join(ROOT, "tests", "wayland"))
sys.path.insert(0, os.path.join(ROOT, "tests", "nativejs"))
sys.path.insert(0, os.path.join(ROOT, "tests", "desktop"))

os.environ["PATH"] = os.path.join(ROOT, "tools", "qemu-slots") + os.pathsep + os.environ.get("PATH", "")
os.environ.setdefault("QEMU_SLOTS", "1")
os.environ.setdefault("FERRUM_QEMU_TMP_PREFIX", "qemu-gdm-")

import wayland_test as w  # noqa: E402
import sddm_test  # noqa: E402
import sddm_full_test as full  # noqa: E402

FS_BASE = os.path.join(BUILD, "ffs2.img")
KERNEL = os.path.join(BUILD, "kernel.bin")
STAGE1 = os.path.join(BUILD, "stage1.bin")
STAGE2 = os.path.join(BUILD, "stage2.bin")
HOSTFS = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
DISKBIN = os.path.join(BUILD, "diskbin")
PACKAGES = os.path.join(BUILD, "packages")
PAM = os.path.join(BUILD, "pam")
LOG = os.path.join(BUILD, "gdm-test.log")
REPORT = os.path.join(BUILD, "gdm-evidence.json")
SERIAL_LOG = os.path.join(BUILD, "gdm-serial.log")

MANTLE = (0x10, 0x14, 0x1F)
SURFACE0 = (0x16, 0x1B, 0x28)
SURFACE1 = (0x1D, 0x23, 0x33)
ACCENT = (0x8A, 0xA9, 0xFF)
BASE = (0x0B, 0x0E, 0x16)
SESSION_ID = "sway"


def out(msg: str = "") -> None:
    print(msg, flush=True)
    with open(LOG, "a", encoding="utf-8") as f:
        f.write(msg + "\n")


def fail(msg: str) -> None:
    raise w.Fail(msg)


def require(path: str, hint: str = "") -> None:
    if not os.path.exists(path):
        raise w.Fail(f"missing {path}" + (f" ({hint})" if hint else ""))


def make_image(work: str) -> str:
    require(FS_BASE, "run make")
    require(os.path.join(DISKBIN, "gdm"), "run make test-dm-sddm")
    require(os.path.join(DISKBIN, "gdm-greeter"), "run make test-dm-sddm")
    # The binaries this gate boots must be the ones `ferrum-gdm` installs.
    arc = os.path.join(PACKAGES, "ferrum-gdm-0.1.1-x86_64.fpkg")
    require(arc, "run tests/desktop/de_packages.py --gdm")
    root = os.path.join(tempfile.mkdtemp(prefix="ferrum-gdm-payload-"), "gdm")
    got = {guest: host for host, guest in sddm_test.extract_fpkg(arc, root)}
    for name in ("gdm", "gdm-greeter"):
        guest = "/bin/" + name
        if guest not in got:
            raise w.Fail(f"ferrum-gdm does not install {guest}")
        with open(got[guest], "rb") as f:
            packed = f.read()
        with open(os.path.join(DISKBIN, name), "rb") as f:
            built = f.read()
        if packed != built:
            raise w.Fail(f"ferrum-gdm payload {guest} ({len(packed)} bytes) "
                         f"differs from the tested binary ({len(built)} bytes)")
    pam = "/etc/pam.d/gdm-password"
    src = os.path.join(ROOT, "tests", "pam", "pam.d", "gdm-password")
    if pam not in got:
        raise w.Fail(f"ferrum-gdm does not install {pam}")
    with open(got[pam], "rb") as f:
        if f.read() != open(src, "rb").read():
            raise w.Fail(f"ferrum-gdm payload {pam} differs from {src}")
    out("  PASS ferrum-gdm payload matches the tested binaries")
    fs = os.path.join(work, "ffs2.img")
    subprocess.run(["cp", "--sparse=always", FS_BASE, fs], check=True)
    auth = full.two_account_auth_etc(work)
    files: list[tuple[str, str]] = []
    for name in ("gdm", "gdm-greeter", "dm-auth", "ferrum-session", "dbusd"):
        files.append((os.path.join(DISKBIN, name), "/bin/" + name))
    for name in ("libpam.so.0", "libpam_unix.so", "libpam_permit.so",
                 "libpam_deny.so", "libpam_limits.so", "libpam_env.so",
                 "libpam_nologin.so", "libpam_systemd.so", "libpam_loginuid.so",
                 "libpam_securetty.so", "libpam_motd.so", "libpam_mail.so",
                 "libpam_umask.so", "libpam_faillock.so", "libpam_pwquality.so",
                 "libpam_keyinit.so", "libpam_gnome_keyring.so"):
        files.append((os.path.join(PAM, name), "/lib/" + name))
    for name in ("gdm-password", "common-auth", "common-account",
                 "common-password", "common-session"):
        files.append((os.path.join(ROOT, "tests", "pam", "pam.d", name),
                      "/etc/pam.d/" + name))
    files += [
        (os.path.join(ROOT, "tests", "pam", "limits.conf"),
         "/etc/security/limits.conf"),
        (os.path.join(ROOT, "tests", "pam", "environment"), "/etc/environment"),
        (os.path.join(ROOT, "tests", "pam", "login.defs"), "/etc/login.defs"),
        (os.path.join(auth, "etc/passwd"), "/etc/passwd"),
        (os.path.join(auth, "etc/group"), "/etc/group"),
        (os.path.join(auth, "etc/shadow"), "/etc/shadow"),
        (os.path.join(ROOT, "system", "gdm", "gdm.conf"), "/etc/gdm/gdm.conf"),
    ]
    files += full.package_files(work)
    # Derive the autostart flag from the package payload (see the SDDM gate:
    # a hand-written flag hid a real `/etc/ferrum` vs `/etc` mismatch).
    packed = {guest: host for host, guest in got}
    if "/etc/gdm.enabled" not in packed:
        raise w.Fail("ferrum-gdm does not install /etc/gdm.enabled: "
                     + repr(sorted(packed)))
    files.append((packed["/etc/gdm.enabled"], "/etc/gdm.enabled"))

    list_path = os.path.join(work, "puts.txt")
    with open(list_path, "w", encoding="utf-8") as f:
        for host, guest in files:
            f.write(f"{host}\t{guest}\n")
    r = subprocess.run([HOSTFS, "--image", fs, "--put-list", list_path],
                       capture_output=True, text=True)
    if r.returncode != 0:
        raise w.Fail(f"hostfs put-list: {r.stdout}{r.stderr}")
    r = subprocess.run([HOSTFS, "--image", fs, "--check"],
                       capture_output=True, text=True)
    if r.returncode != 0:
        raise w.Fail("hostfs --check: " + (r.stdout + r.stderr)[-3000:])
    disk = os.path.join(work, "gdm.img")
    r = subprocess.run(["python3", os.path.join(ROOT, "tools/mkdisk.py"),
                        "--stage1", STAGE1, "--stage2", STAGE2,
                        "--kernel", KERNEL, "--fs", fs, "--out", disk],
                       capture_output=True, text=True)
    if r.returncode != 0:
        raise w.Fail("mkdisk: " + r.stdout + r.stderr)
    return disk


def run(image: str, keep: bool) -> tuple[bool, str, bytes]:
    s = w.Session(image, virtio=True, keep=keep)
    transcript = bytearray()
    report = {"result": "FAIL", "markers": {}, "screenshots": []}
    ok = False
    why = ""
    try:
        s.start()
        boot = s.serial.read_until(b"ferrum:/# ", 900)
        transcript += boot
        if b"FerrumOS" not in boot:
            raise w.Fail("kernel did not boot")
        out("  booted")
        start = 0
        # Installing `ferrum-gdm` writes /etc/gdm.enabled, so the kernel must
        # select this greeter on its own.  A manual `gdm` command would hide a
        # packaging/selector regression (this lane found exactly that class of
        # bug: the flag used to land in /etc/ferrum/).
        full.expect(s, b"gdm: autostart enabled by /disk/etc/gdm.enabled", 0, 900)
        full.expect(s, b"GDM-READY", start, 900)
        full.expect(s, b"GDM-LOGIND-READY", start, 900)
        full.expect(s, b"WAYLAND-READY", start, 600)
        full.expect(s, b"GDM-GREETER-READY", start, 900)
        full.expect(s, b"GDM-GREETER-THEME name=gdm-ferrum", start, 900)
        full.expect(s, b"READY", start, 120)
        full.expect(s, b"GDM-GREETER-SESSIONS count=", start, 900)
        full.expect(s, b"GDM-GREETER-USERS count=", start, 900)
        text = bytes(s.serial.all)[start:]
        if b"GDM-GREETER-USER-ENTRY n=0 name=ferrum uid=1000" not in text:
            fail("gdm greeter did not list ferrum")
        if b"GDM-GREETER-USER-ENTRY n=1 name=desktop2 uid=1001" not in text:
            fail("gdm greeter did not list desktop2")
        transcript += bytes(s.serial.all)[start:]
        out("  PASS gdm + greeter + two accounts + installed sessions")

        geom = {}
        for name, pat in (
            ("card", rb"GDM-GREETER-CARD x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)"),
            ("user", rb"GDM-GREETER-USERNAME x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)"),
            ("pass", rb"GDM-GREETER-PASSWORD x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)"),
            ("session", rb"GDM-GREETER-SESSION x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)"),
            ("button", rb"GDM-GREETER-BUTTON x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)"),
            ("power", rb"GDM-GREETER-POWER-BUTTON x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)"),
            ("list", rb"GDM-GREETER-USER-LIST x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)"),
        ):
            geom[name] = full.rect(s, pat, name)
        time.sleep(1.0)
        ppm = os.path.join(BUILD, "gdm-first.ppm")
        s.qmp.screendump(ppm)
        sw, sh, px = w.read_ppm(ppm)
        if w.save_png(ppm, os.path.join(BUILD, "gdm-first.png")):
            out("  wrote build/gdm-first.png")
        full.check(px, sw, sh, geom["card"][0] + 20, geom["card"][1] + 30, SURFACE0, "gdm card")
        full.check(px, sw, sh, geom["pass"][0] + 12, geom["pass"][1] + 12, MANTLE, "password")
        full.check(px, sw, sh, geom["session"][0] + 12, geom["session"][1] + 12, SURFACE1, "session")
        full.check(px, sw, sh, geom["button"][0] + 12, geom["button"][1] + 12, ACCENT, "sign in")
        # Probe the pane's left margin, clear of the selected row's fill.
        full.check(px, sw, sh, geom["list"][0] + 3, geom["list"][1] + 12, BASE,
                   "account pane")
        out("  PASS GDM greeter pixels (card/password/session/button/account pane)")

        # Log in as ferrum.
        start = len(s.serial.all)
        rows = geom["list"]
        full.click(s, rows[0] + rows[2] // 2, rows[1] + 26, sw, sh)
        full.expect(s, b"GDM-GREETER-USER-SELECT n=0 user=ferrum uid=1000", start, 120)
        pw = geom["pass"]
        full.click(s, pw[0] + 40, pw[1] + pw[3] // 2, sw, sh)
        full.type_text(s, "ferrum")
        # Tab from the password field focuses the session chooser.
        full.select_session(s, SESSION_ID, marker=b"GDM-GREETER-SESSION-SELECT")
        full.key(s, "ret", 0.3)
        full.expect(s, b"GDM-GREETER-SUBMIT user=ferrum", start, 180)
        full.expect(s, b"GDM-AUTH-OK user=ferrum uid=1000", start, 900)
        full.expect(s, b"GDM-LOGIND-SESSION", start, 180)
        full.expect(s, b"GDM-STATE-SAVE user=ferrum session=sway ok=1", start, 180)
        full.expect(s, b"FERRUM-SESSION-EXEC", start, 300)
        full.expect(s, (f"SESSION-START id={SESSION_ID}").encode(), start, 300)
        full.expect(s, b"DE-SESSION-MAP-OK", start, 1200)
        transcript += bytes(s.serial.all)[start:]
        out("  PASS gdm: PAM -> logind -> installed session")

        lstart = len(s.serial.all)
        s.serial.send("run /bin/loginctl list-sessions")
        full.expect(s, b"LOGINCTL-SESSIONS count=1", lstart, 300)
        lt = bytes(s.serial.all)[lstart:]
        if b"uid=1000" not in lt:
            fail("loginctl has no uid=1000 session")
        transcript += lt

        time.sleep(1.5)
        end = len(s.serial.all)
        for _ in range(8):
            s.qmp.key("q")
            time.sleep(1.0)
            if b"DE-SESSION-KEY keyval=113" in bytes(s.serial.all)[end:]:
                break
        full.expect(s, b"GDM-SESSION-END", end, 420)
        full.expect(s, b"GDM-GREETER-RESTART", end, 300)
        full.expect(s, b"GDM-GREETER-READY", end, 900)
        text = bytes(s.serial.all)[end:]
        if b"GDM-GREETER-RESTORE-USER user=ferrum" not in text:
            fail("gdm did not remember ferrum")
        transcript += text
        out("  PASS gdm logout + remembered account")
        ppm = os.path.join(BUILD, "gdm-return.ppm")
        s.qmp.screendump(ppm)
        sw, sh, px = w.read_ppm(ppm)
        if w.save_png(ppm, os.path.join(BUILD, "gdm-return.png")):
            out("  wrote build/gdm-return.png")

        # The returned greeter repaints after the restart; re-read its
        # geometry instead of reusing the first login's rectangles.
        geom = {}
        for name, pat in (
            ("power", rb"GDM-GREETER-POWER-BUTTON x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)"),
            ("reboot", rb"GDM-GREETER-REBOOT-BUTTON x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)"),
            ("lock", rb"GDM-GREETER-LOCK-BUTTON x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)"),
        ):
            geom[name] = full.rect(s, pat, name)
        # The greeter's Lock tool is a root-dm request, not a greeter-side
        # no-op: with no live user session logind's LockSessions still
        # succeeds, so dm must ask ListSessions first and report NONE.
        lock = geom["lock"]
        kstart = len(s.serial.all)
        for attempt in range(6):
            s.qmp.abs(sw // 2 * 32767 // max(sw - 1, 1),
                      sh // 2 * 32767 // max(sh - 1, 1))
            time.sleep(0.3)
            full.click(s, lock[0] + lock[2] // 2, lock[1] + lock[3] // 2, sw, sh)
            if b"GDM-LOCK-NONE action=LockSessions sessions=0" in bytes(s.serial.all)[kstart:]:
                break
            time.sleep(1.0)
        full.expect(s, b"GDM-GREETER-LOCK-REQUEST", kstart, 120)
        full.expect(s, b"GDM-LOCK-NONE action=LockSessions sessions=0", kstart, 180)
        full.expect(s, b"GDM-GREETER-LOCK-RESULT result=NONE", kstart, 120)
        transcript += bytes(s.serial.all)[kstart:]
        out("  PASS GDM greeter Lock button reached logind (no live session -> NONE)")

        power = geom["power"]
        pstart = len(s.serial.all)
        # A restarted greeter starts with no pointer focus; move through the
        # centre first, then click the button, retrying if the first motion
        # was consumed by re-focusing the new surface.
        for attempt in range(6):
            s.qmp.abs(sw // 2 * 32767 // max(sw - 1, 1),
                      sh // 2 * 32767 // max(sh - 1, 1))
            time.sleep(0.3)
            full.click(s, power[0] + power[2] // 2, power[1] + power[3] // 2, sw, sh)
            if b"GDM-GREETER-POWER action=poweroff" in bytes(s.serial.all)[pstart:]:
                break
            time.sleep(1.0)
        full.expect(s, b"GDM-GREETER-POWER action=poweroff", pstart, 180)
        full.expect(s, b"GDM-POWER-CAN action=PowerOff result=yes", pstart, 300)
        full.expect(s, b"GDM-POWER action=PowerOff", pstart, 300)
        full.expect(s, b"LOGIND-POWER action=poweroff", pstart, 300)
        transcript += bytes(s.serial.all)[pstart:]
        deadline = time.time() + 180
        while time.time() < deadline and s.proc.poll() is None:
            time.sleep(0.2)
        if s.proc.poll() is None:
            fail("QEMU did not exit after gdm PowerOff")
        out("  PASS GDM power off through logind")
        for bad in (b"kernel panic", b"Kernel panic", b"PANIC"):
            if bad in bytes(s.serial.all):
                fail(f"failure marker {bad!r}")
        ok = True
        report["result"] = "PASS"
    except Exception as exc:  # noqa: BLE001
        why = str(exc)
        transcript += bytes(s.serial.all) if s.serial else b""
    finally:
        try:
            if s.serial and s.proc is not None and s.proc.poll() is None:
                s.serial.send("shutdown")
                time.sleep(1)
        except (OSError, w.Fail):
            pass
        s.stop()
    with open(SERIAL_LOG, "wb") as f:
        f.write(bytes(transcript))
    import json
    with open(REPORT, "w", encoding="utf-8") as f:
        json.dump(report, f, indent=2, sort_keys=True)
        f.write("\n")
    return ok, why, bytes(transcript)


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--keep", action="store_true")
    ap.add_argument("--image", default=None)
    args = ap.parse_args()
    open(LOG, "w").close()
    if not os.path.exists(KERNEL):
        out("GDM: SKIP (run make first)")
        return 2
    work = tempfile.mkdtemp(prefix="ferrum-gdm-")
    try:
        image = args.image or make_image(work)
        ok, why, transcript = run(image, args.keep)
        if ok and not args.image:
            full.check_ffs2(image, work)
        if not ok:
            out(f"GDM: FAIL {why}")
            out(transcript[-12000:].decode("utf-8", "replace"))
            return 1
        out(f"GDM: PASS (packaged gdm -> PAM -> logind -> session -> remembered "
            f"account -> logind poweroff; {LOG})")
        return 0
    finally:
        if not args.keep and not args.image:
            shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    raise SystemExit(main())
