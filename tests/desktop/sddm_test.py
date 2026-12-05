#!/usr/bin/env python3
"""FerrumOS SDDM-class display-manager gate.

This is the GDM/SDDM-shape gate built on the native PAM/logind session
infrastructure.  It proves, with real QMP keyboard/pointer events and QMP
scanout pixels:

  1. the greeter paints a typed-username card (username, masked password,
     installed-session chooser, Sign in) and lists the real freedesktop
     sessions found in /disk/usr/share/wayland-sessions;
  2. a typed account name and password reach dm, which authenticates through
     libpam/pam_unix (a wrong password is rejected and shown in the greeter);
  3. the selected installed session starts as a session leader with a kernel
     session, a logind registration and the logged-in uid;
  4. the selected Sway 1.9 session starts nested on the display manager's own
     compositor, runs a real GTK3 client, and the client's red/yellow/white
     pixels plus a pointer click and keyboard event arrive through
     QMP -> evdev -> native compositor -> Sway -> GTK;
  5. the GTK client exits, Sway tears down, dm releases the logind session and
     returns to a fresh greeter with the same login pixels.

The Sway/GTK3 binaries and their shared-library closure are the same
`.fpkg` payloads built by tests/desktop/de_packages.py.  The gate extracts
them host-side because installing the 25 MiB Sway + 32 MiB GTK3 closure
through FFS2 under TCG takes far longer than the login gate; `make test-de`
is the separate in-guest `pkg install` gate for that packaging.

Usage: tests/desktop/sddm_test.py [--keep]
"""

from __future__ import annotations

import argparse
import os
import re
import shutil
import struct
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
import de_session_test as de  # noqa: E402
import de_packages as de_pkg  # noqa: E402
from dm_image import build_disk  # noqa: E402

BUILD = os.path.join(ROOT, "build")
BIOS = os.path.join(BUILD, "ferrum-bios.img")
PACKAGES = os.path.join(BUILD, "packages")
LOG = os.path.join(BUILD, "sddm-test.log")

ACCENT = (0x8A, 0xA9, 0xFF)
SURFACE0 = (0x16, 0x1B, 0x28)
SURFACE1 = (0x1D, 0x23, 0x33)
MANTLE = (0x10, 0x14, 0x1F)


def fail(msg: str) -> None:
    raise w.Fail(msg)


# ---------------------------------------------------------------------------
# .fpkg reader (same wire format tools/mkpkg.py writes; CRC checked)
# ---------------------------------------------------------------------------

_CRC_TABLE = []
for _i in range(256):
    _c = _i
    for _ in range(8):
        _c = (_c >> 1) ^ (0x82F63B78 if _c & 1 else 0)
    _CRC_TABLE.append(_c)


def crc32c(data: bytes) -> int:
    c = 0xFFFFFFFF
    for b in data:
        c = _CRC_TABLE[(c ^ b) & 0xFF] ^ (c >> 8)
    return c ^ 0xFFFFFFFF


def extract_fpkg(path: str, root: str) -> list[tuple[str, str]]:
    raw = open(path, "rb").read()
    off = 0

    def take(n: int) -> bytes:
        nonlocal off
        if off + n > len(raw):
            raise SystemExit(f"{path}: truncated package")
        out = raw[off:off + n]
        off += n
        return out

    def u32() -> int:
        return struct.unpack("<I", take(4))[0]

    def string() -> str:
        return take(u32()).decode("ascii")

    magic = take(8)
    # v2 uses a different magic and raised counts/size bounds only; the entry
    # encoding is identical, so one decoder handles both.
    if magic not in (b"FERRPKG1", b"FERRPKG2"):
        raise SystemExit(f"{path}: bad magic")
    want = 1 if magic == b"FERRPKG1" else 2
    if u32() != want or u32() != 0:
        raise SystemExit(f"{path}: unsupported version/flags")
    name, version, _desc = string(), string(), string()
    for _ in range(u32()):
        string()
    files = []
    for _ in range(u32()):
        rel = string()
        mode = u32()
        size = struct.unpack("<Q", take(8))[0]
        crc = u32()
        data = take(size)
        if crc32c(data) != crc:
            raise SystemExit(f"{path}: CRC mismatch for {rel}")
        dst = os.path.join(root, rel)
        os.makedirs(os.path.dirname(dst), exist_ok=True)
        with open(dst, "wb") as f:
            f.write(data)
        os.chmod(dst, mode & 0o777)
        files.append((dst, "/" + rel))
    if take(4) != b"ENDP" or off != len(raw):
        raise SystemExit(f"{path}: bad trailer")
    print(f"  fpkg {name}-{version}: {len(files)} files")
    return files


def build_components() -> None:
    missing = [
        os.path.join(BUILD, "user/session.elf"),
        os.path.join(BUILD, "de-launch"),
        os.path.join(BUILD, "de-session-client"),
        os.path.join(PACKAGES, "index.json"),
    ]
    if all(os.path.exists(p) for p in missing):
        return
    print("  building session launcher / GTK client / .fpkg repository")
    de.build_components(False)


def package_files(work: str) -> list[tuple[str, str]]:
    root = os.path.join(work, "pkgroot")
    files: list[tuple[str, str]] = []
    # Extract only the Sway closure.  build/packages also holds the ~244 MiB
    # GNOME package; extracting every .fpkg into the 384 MiB DM image leaves
    # no room for the Sway/GTK payload.
    repo = os.path.join(work, "pkgrepo")
    de_pkg.stage_package_closure(repo, [
        "ferrum-session",
        "ferrum-de-runtime-1",
        "ferrum-de-runtime-2",
        "ferrum-gtk-session",
        "ferrum-sway",
    ])
    for name in sorted(os.listdir(repo)):
        if name.endswith(".fpkg"):
            files += extract_fpkg(os.path.join(repo, name), root)
    if not files:
        fail("no closure .fpkg files; run tests/desktop/de_packages.py")
    return files


def make_image(work: str) -> tuple[str, str]:
    build_components()
    for p in (BIOS,):
        if not os.path.exists(p):
            fail(f"missing {p}; run make")
    diskbin = os.path.join(BUILD, "diskbin")
    pam = os.path.join(BUILD, "pam")
    files: list[tuple[str, str]] = []
    for name in ("greeter", "dm", "dm-auth", "ferrum-session", "dbusd"):
        files.append((os.path.join(diskbin, name), "/bin/" + name))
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
        (os.path.join(ROOT, "tests", "pam", "limits.conf"),
         "/etc/security/limits.conf"),
        (os.path.join(ROOT, "tests", "pam", "environment"), "/etc/environment"),
    ]

    # The installed-session path is the product path: /bin/session parses the
    # descriptor and starts the nested compositor.  Package payloads carry the
    # Sway/GTK closure and the sway/ferrum-gtk descriptors.
    files += package_files(work)
    # The ferrum-session package also carries a packaged /bin/session; put the
    # freshly built launcher last so the gate exercises the current binary.
    files.append((os.path.join(BUILD, "user", "session.elf"), "/bin/session"))
    flag = os.path.join(work, "dm.enabled")
    with open(flag, "w", encoding="ascii") as f:
        f.write("1\n")
    files.append((flag, "/etc/ferrum/dm.enabled"))
    print(f"  injecting {len(files)} files (one FFS2 transaction)")
    return build_disk(work, files), os.path.join(work, "pkgroot")


# ---------------------------------------------------------------------------
# serial / QMP helpers
# ---------------------------------------------------------------------------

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
        f"{bytes(s.serial.all)[start:][-10000:]!r}")


def all_text(s) -> bytes:
    return bytes(s.serial.all)


def has_marker(s, marker: bytes, start: int, timeout: float) -> bool:
    end = time.time() + timeout
    while time.time() < end:
        if marker in all_text(s)[start:]:
            return True
        time.sleep(0.1)
    return False


def has_blob(blob: bytes, needle: bytes, label: str) -> None:
    if needle not in blob:
        raise w.Fail(f"{label}: missing {needle!r}\n"
                     + blob.decode(errors="replace")[-8000:])


def rect(s, pattern: bytes, what: str, timeout: float = 20.0):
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
    ppm = os.path.join(BUILD, f"sddm-{name}.ppm")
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


def type_text(s, text: str) -> None:
    for ch in text:
        key(s, ch, 0.22)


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


def select_session(s, target: str, timeout: float = 120) -> None:
    """Cycle the real session chooser until the greeter reports `target`.

    The installed-session order is the product's sorted id order and changes
    when a descriptor is added, so the gate must not assume Sway is the third
    row; it presses Down and reads the greeter's own selection marker.
    """
    for _ in range(16):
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


def wait_greeter(s, start: int, timeout: float = 900):
    expect(s, b"GREETER-READY", start, timeout)
    expect(s, b"GREETER-THEME name=ferrum-nocturne", start, timeout)
    expect(s, b"READY", start, timeout)
    expect(s, b"GREETER-SESSIONS count=", start, timeout)


def greeter_pixels(s, stage: str, selected: str):
    card = rect(s, rb"GREETER-CARD x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)", "card")
    user = rect(s, rb"GREETER-USERNAME x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)", "username")
    pw = rect(s, rb"GREETER-PASSWORD x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)", "password")
    sess = rect(s, rb"GREETER-SESSION x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)", "session")
    btn = rect(s, rb"GREETER-BUTTON x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)", "button")
    if selected not in all_text(s).decode("utf-8", "replace"):
        fail(f"session list does not contain selected session {selected!r}")
    time.sleep(1.0)
    sw, sh, px = shot(s, f"greeter-{stage}")
    check(px, sw, sh, card[0] + 20, card[1] + 30, SURFACE0, "greeter card")
    check(px, sw, sh, user[0] + 12, user[1] + 12, MANTLE, "username field")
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
    done = [False]
    try:
        s.start()
        import threading
        def live_dump():
            while not done[0]:
                try:
                    with open(LOG + ".live", "wb") as f:
                        f.write(bytes(s.serial.all))
                except Exception:
                    pass
                time.sleep(1)
        threading.Thread(target=live_dump, daemon=True).start()
        boot = s.serial.read_until(b"ferrum:/# ", 600)
        transcript += boot
        if b"FerrumOS" not in boot:
            raise w.Fail("kernel did not boot")
        print("  booted", flush=True)
        log_mark = len(s.serial.all)
        start = 0
        if not has_marker(s, b"dm: autostart enabled", start, 300):
            print("  boot autostart not present; using explicit spawn", flush=True)
            s.serial.send("spawn /disk/bin/dm")
            start = len(s.serial.all)
        expect(s, b"DM-READY", start, 900)
        expect(s, b"DM-LOGIND-READY", start, 600)
        expect(s, b"WAYLAND-READY", start, 600)
        wait_greeter(s, start)
        expect(s, b"GREETER-SESSION-ENTRY id=sway", start, 120)
        expect(s, b"GREETER-SESSION-ENTRY id=ferrum-gtk", start, 120)
        expect(s, b"GREETER-SESSION-ENTRY id=ferrum", start, 120)
        transcript += all_text(s)[log_mark:]
        print("  PASS dm, logind, greeter and installed session list", flush=True)
        greeter_pixels(s, "first", "GREETER-SESSION-ENTRY id=sway")

        # Typed account name, a deliberately wrong password, then the real
        # fixture password.  No account list is clicked: this is the same
        # keyboard path an SDDM/XDM username prompt uses.
        bad_start = len(s.serial.all)
        type_text(s, "ferrum")
        key(s, "tab")
        expect(s, b"GREETER-USERNAME value=ferrum", bad_start, 120)
        type_text(s, "wrong")
        key(s, "ret", 0.3)
        expect(s, b"GREETER-SUBMIT user=ferrum session=ferrum", bad_start, 120)
        expect(s, b"DM-AUTH-FAIL", bad_start, 900)
        expect(s, b"GREETER-FAIL code=7", bad_start, 120)
        transcript += all_text(s)[bad_start:]
        print("  PASS typed account + wrong password rejected by PAM", flush=True)
        time.sleep(1.0)

        submit_start = len(s.serial.all)
        type_text(s, "ferrum")
        key(s, "tab")
        select_session(s, "sway")
        key(s, "ret", 0.3)
        expect(s, b"GREETER-SUBMIT user=ferrum session=sway", submit_start, 120)
        expect(s, b"DM-AUTH-OK user=ferrum uid=1000", submit_start, 900)
        expect(s, b"DM-SESSION-START user=ferrum uid=1000 session=sway", submit_start, 120)
        expect(s, b"DM-LOGIND-SESSION", submit_start, 120)
        # The launcher's FERRUM-SESSION-EXEC line and the nested compositor's
        # WAYLAND-* lines share the serial console; the descriptor/name can be
        # interleaved.  Require the marker, then the session's own start line
        # (which proves the selected id) instead of one contiguous string.
        expect(s, b"FERRUM-SESSION-EXEC", submit_start, 300)
        expect(s, b"SESSION-START id=sway", submit_start, 300)
        expect(s, b"SESSION-COMPOSITOR-READY socket=/tmp/ferrum-dm-session/run-", submit_start, 900)
        expect(s, b"DE-SESSION-INIT-OK backend=wayland", submit_start, 900)
        expect(s, b"DE-SESSION-MAP-OK", submit_start, 900)
        transcript += all_text(s)[submit_start:]
        print("  PASS PAM -> kernel session -> logind -> Sway + GTK session", flush=True)

        # Real input through the whole stack.
        r_all = b""
        for _ in range(6):
            s.qmp.abs(640 * 32767 // 1279, 400 * 32767 // 799)
            time.sleep(0.6)
            s.qmp.button(True)
            s.qmp.button(False)
            time.sleep(1.0)
            r_all += s.serial.read_until(b"DE-SESSION-BUTTON button=1", 20)
            if b"DE-SESSION-BUTTON button=1" in r_all:
                break
        has_blob(r_all, b"DE-SESSION-BUTTON button=1", "pointer button to GTK")
        r_all = b""
        for _ in range(6):
            s.qmp.key("c")
            r_all += s.serial.read_until(b"DE-SESSION-KEY keyval=99", 60)
            if b"DE-SESSION-KEY keyval=99" in r_all:
                break
            time.sleep(0.5)
        has_blob(r_all, b"DE-SESSION-KEY keyval=99", "keyboard to GTK")
        print("  PASS QMP pointer/keyboard reach Sway's GTK client", flush=True)

        # QMP scanout: the GTK client's red/yellow/white content.
        shot_path = os.path.join(work, "sddm-sway.ppm")
        want_px = (
            ((200, 200), (204, 46, 46), "left red quadrant"),
            ((1000, 600), (230, 191, 25), "right yellow quadrant"),
            ((640, 450), (243, 243, 243), "white band"),
        )
        last = None
        for attempt in range(40):
            s.qmp.screendump(shot_path)
            width, height, px = w.read_ppm(shot_path)
            bad = None
            for (x, y), want, label in want_px:
                r_, g_, b_ = w.pixel(px, width, x, y)
                if (abs(r_ - want[0]) > 14 or abs(g_ - want[1]) > 14
                        or abs(b_ - want[2]) > 14):
                    bad = f"{label} at ({x},{y}) is ({r_},{g_},{b_}), want {want}"
                    break
            if bad is None:
                last = None
                break
            last = bad
            time.sleep(0.5)
        if last is not None:
            raise w.Fail(f"QMP pixels never reached the Sway/GTK colours: {last}")
        if w.save_png(shot_path, os.path.join(BUILD, "sddm-sway.png")):
            print(f"  wrote {os.path.join(BUILD, 'sddm-sway.png')}")
        print(f"  PASS QMP pixels: {width}x{height}, red/yellow/white Sway client", flush=True)

        # loginctl from the serial management console while Sway runs.
        lstart = len(s.serial.all)
        s.serial.send("run /bin/loginctl list-sessions")
        expect(s, b"LOGINCTL-SESSIONS count=1", lstart, 240)
        text = all_text(s)[lstart:]
        if b"user=ferrum" not in text or b"uid=1000" not in text:
            fail("loginctl session is not the ferrum uid 1000 session: "
                 + repr(text[-2000:]))
        transcript += text
        print("  PASS loginctl shows the Sway session", flush=True)

        # Logout: the GTK session's own 'q' binding ends the session, Sway
        # tears down, dm releases logind and restarts the greeter.
        end_start = len(s.serial.all)
        s.qmp.key("q")
        expect(s, b"SESSION-CLIENT-EXIT pid=", end_start, 300)
        expect(s, b"SESSION-DONE id=sway", end_start, 300)
        expect(s, b"DM-SESSION-END", end_start, 300)
        expect(s, b"DM-GREETER-RESTART", end_start, 300)
        wait_greeter(s, end_start)
        transcript += all_text(s)[end_start:]
        time.sleep(1.0)
        greeter_pixels(s, "return", "GREETER-SESSION-ENTRY id=sway")
        lstart = len(s.serial.all)
        s.serial.send("run /bin/loginctl list-sessions")
        expect(s, b"LOGINCTL-SESSIONS count=0", lstart, 240)
        transcript += all_text(s)[lstart:]
        print("  PASS logout released logind and returned to the greeter", flush=True)

        text = all_text(s)
        for bad in (b"NATIVEDYN-FAIL", b"kernel panic", b"Kernel panic",
                    b"PANIC"):
            if bad in text:
                fail(f"failure marker {bad!r} in transcript")
        ok = True
    except Exception as exc:  # noqa: BLE001 - report the exact harness failure
        why = str(exc)
        transcript += bytes(s.serial.all) if s.serial else b""
    finally:
        done[0] = True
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
    work = tempfile.mkdtemp(prefix="ferrum-sddm-")
    try:
        image = args.image or make_image(work)[0]
        ok, why, transcript = run(work, image, args.keep)
        with open(LOG, "wb") as f:
            f.write(transcript)
        if not ok:
            print(f"SDDM: FAIL {why}")
            print(transcript[-12000:].decode("utf-8", "replace"))
            return 1
        print("SDDM: PASS (typed greeter -> PAM -> kernel/logind -> Sway/GTK "
              f"-> QMP pixels/input -> logout; {LOG})")
        return 0
    finally:
        if not args.keep:
            shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    raise SystemExit(main())
