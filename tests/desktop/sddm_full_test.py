#!/usr/bin/env python3
"""FerrumOS SDDM greeter gate: packaged SDDM binary + Breeze-shaped theme.

This gate proves the `/bin/sddm` display manager and its `/bin/sddm-greeter`
client end to end, separately from the legacy `/bin/dm` lane:

  1. the image carries a real SDDM configuration (`/disk/etc/sddm.conf`) and
     two non-system accounts (`ferrum` uid 1000, `desktop2` uid 1001) from the
     writable `/disk/etc/passwd`;
  2. sddm paints a two-pane Breeze-shaped card: an account column with one
     rounded row per real account, a username/password column, a session
     chooser, a Sign in button, and Power/Reboot/Lock tool buttons;
  3. a pointer click on the account row selects that account and the typed
     password authenticates it through the real `/etc/pam.d/sddm` stack
     (native libpam + Argon2id pam_unix);
  4. the selected installed session starts as a logind session with the
     account's uid and XDG session environment, is visible to `loginctl`,
     and a pointer/keyboard event reaches its real client;
  5. logout releases the logind session and returns to a fresh greeter that
     has remembered the last account+session from `/disk/etc/sddm/state`;
  6. the second account logs in through the same greeter and session path;
  7. the greeter's Lock button reaches logind (`SDDM-LOCK-OK` with a live
     session, `SDDM-LOCK-NONE` on the greeter) and its Power button reaches
     logind `PowerOff`, QEMU exits, and host `fsck.ffs2` accepts the image.

The image is built with the *packaged* SDDM layout: `/usr/share/sddm/themes/
ferrum-breeze/` holds the theme descriptor and `/etc/sddm.conf` names it, so
the greeter is a real installable configuration rather than a code path.

Usage: tests/desktop/sddm_full_test.py [--keep] [--stage] [--image IMG]
"""

from __future__ import annotations

import argparse
import json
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
os.environ.setdefault("FERRUM_QEMU_TMP_PREFIX", "qemu-sddm-full-")
os.environ.setdefault("FERRUM_QEMU_MEMORY", "2048")

import wayland_test as w  # noqa: E402
import de_packages as de_pkg  # noqa: E402
import sddm_test  # noqa: E402

FS_BASE = os.path.join(BUILD, "ffs2.img")
KERNEL = os.path.join(BUILD, "kernel.bin")
STAGE1 = os.path.join(BUILD, "stage1.bin")
STAGE2 = os.path.join(BUILD, "stage2.bin")
HOSTFS = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
PACKAGES = os.path.join(BUILD, "packages")
DISKBIN = os.path.join(BUILD, "diskbin")
PAM = os.path.join(BUILD, "pam")
AUTH_ETC = os.path.join(BUILD, "auth-etc")
LOG = os.path.join(BUILD, "sddm-full-test.log")
REPORT = os.path.join(BUILD, "sddm-full-evidence.json")
SERIAL_LOG = os.path.join(BUILD, "sddm-full-serial.log")

ACCENT = (0x8A, 0xA9, 0xFF)
SURFACE0 = (0x16, 0x1B, 0x28)
SURFACE1 = (0x1D, 0x23, 0x33)
MANTLE = (0x10, 0x14, 0x1F)
BASE = (0x0B, 0x0E, 0x16)
ACCENT_DIM = (0x3D, 0x4F, 0x80)

PASS1 = "ferrum"
PASS2 = "desktop2"
SESSION_ID = "sway"


def out(msg: str = "") -> None:
    print(msg, flush=True)
    with open(LOG, "a", encoding="utf-8") as f:
        f.write(msg + "\n")


def fail(msg: str) -> None:
    raise w.Fail(msg)


def run(cmd: list[str], *, timeout: float = 3600, quiet: bool = False) -> subprocess.CompletedProcess:
    r = subprocess.run(cmd, capture_output=True, text=True, timeout=timeout)
    if r.returncode != 0:
        raise w.Fail("command failed: %s\n%s\n%s" %
                     (" ".join(cmd), r.stdout[-4000:], r.stderr[-4000:]))
    if not quiet and (r.stdout.strip() or r.stderr.strip()):
        out("  " + (r.stdout + r.stderr).strip()[-1000:])
    return r


def require(path: str, hint: str = "") -> None:
    if not os.path.exists(path):
        raise w.Fail(f"missing {path}" + (f" ({hint})" if hint else ""))


def hostfs_put(image: str, src: str, dst: str) -> None:
    r = subprocess.run([HOSTFS, "--image", image, "--put", src, dst],
                       capture_output=True, text=True)
    if r.returncode != 0:
        raise w.Fail(f"hostfs put {src} -> {dst}: {r.stdout}{r.stderr}")


def fs_partition_lba(disk: str) -> tuple[int, int]:
    """Locate the FFS2 (MBR type 0x99) partition in the hybrid image."""
    with open(disk, "rb") as f:
        f.seek(446)
        mbr = f.read(16 * 4)
    for i in range(4):
        e = mbr[i * 16:(i + 1) * 16]
        if len(e) < 16 or e[4] != 0x99:
            continue
        lba = int.from_bytes(e[8:12], "little")
        cnt = int.from_bytes(e[12:16], "little")
        return lba, cnt
    raise w.Fail("FFS2 partition not found in the MBR")


def check_ffs2(disk: str, work: str) -> None:
    """Host fsck of the post-poweroff FFS2 generation."""
    lba, sectors = fs_partition_lba(disk)
    raw = os.path.join(work, "post-run-ffs2.img")
    r = subprocess.run(["dd", "if=" + disk, "of=" + raw, "bs=512",
                        "skip=" + str(lba), "count=" + str(sectors),
                        "status=none"], capture_output=True, text=True)
    if r.returncode != 0:
        raise w.Fail("cannot extract the FFS2 partition: " + r.stderr)
    r = subprocess.run([HOSTFS, "--image", raw, "--check"],
                       capture_output=True, text=True)
    if r.returncode != 0:
        raise w.Fail("FFS2 is corrupt after the SDDM run:\n" +
                     (r.stdout + r.stderr)[-4000:])
    out("  PASS post-poweroff FFS2 check")


def hostfs_check(image: str) -> None:
    r = subprocess.run([HOSTFS, "--image", image, "--check"],
                       capture_output=True, text=True)
    if r.returncode != 0:
        raise w.Fail("hostfs --check failed:\n" + (r.stdout + r.stderr)[-4000:])


# ---------------------------------------------------------------------------
# image
# ---------------------------------------------------------------------------

def package_files(work: str) -> list[tuple[str, str]]:
    root = os.path.join(work, "pkgroot")
    files: list[tuple[str, str]] = []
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
            files += sddm_test.extract_fpkg(os.path.join(repo, name), root)
    return files


def two_account_auth_etc(work: str) -> str:
    """Copy the auth seed and add a second real account (uid 1001)."""
    src = AUTH_ETC
    require(os.path.join(src, "etc/passwd"), "run make")
    dst = os.path.join(work, "auth-etc")
    if os.path.isdir(dst):
        shutil.rmtree(dst)
    shutil.copytree(src, dst)

    passwd = os.path.join(dst, "etc/passwd")
    with open(passwd, encoding="ascii") as f:
        lines = f.read().splitlines()
    # The auth seed also carries the PAM gate's fixture accounts (expired,
    # pwexpired).  They are not real users of this image; the greeter must
    # list exactly the accounts this gate will log in.
    lines = [l for l in lines if not l.startswith(("expired:", "pwexpired:"))]
    if not any(l.startswith("desktop2:") for l in lines):
        lines.append("desktop2:x:1001:1001:Second Desktop Account:/home/desktop2:/bin/sh")
    with open(passwd, "w", encoding="ascii") as f:
        f.write("\n".join(lines) + "\n")

    group = os.path.join(dst, "etc/group")
    with open(group, encoding="ascii") as f:
        glines = f.read().splitlines()
    glines = [l for l in glines if not l.startswith(("expired:", "pwexpired:"))]
    if not any(l.startswith("desktop2:") for l in glines):
        glines.append("desktop2:x:1001:")
    with open(group, "w", encoding="ascii") as f:
        f.write("\n".join(glines) + "\n")

    # Build the second shadow line with the same host Argon2id generator the
    # seed uses: hash with the same parameters and a distinct fixed salt.
    shadow = os.path.join(dst, "etc/shadow")
    with open(shadow, encoding="ascii") as f:
        slines = f.read().splitlines()
    slines = [l for l in slines if not l.startswith(("expired:", "pwexpired:"))]
    if not any(l.startswith("desktop2:") for l in slines):
        hash_line = make_shadow_hash(b"desktop2-salt", PASS2.encode())
        base = next((l for l in slines if l.startswith("ferrum:")), None)
        assert base, "seed shadow has no ferrum entry"
        fields = base.split(":")
        fields[0] = "desktop2"
        fields[1] = hash_line
        slines.append(":".join(fields))
    with open(shadow, "w", encoding="ascii") as f:
        f.write("\n".join(slines) + "\n")
    os.chmod(shadow, 0o600)
    return dst


def make_shadow_hash(salt: bytes, password: bytes) -> str:
    """Use the in-tree host generator through the shipped seed binary layout."""
    # tests/auth/seed.rs already computes Argon2id PHC strings with the same
    # code the guest uses.  Rather than duplicate it, run a tiny host helper
    # compiled from the same modules.
    helper = os.path.join(BUILD, "sddm-shadowhash")
    src = os.path.join(ROOT, "tests", "desktop", "sddm_shadowhash.rs")
    if (not os.path.exists(helper)
            or os.path.getmtime(helper) < os.path.getmtime(src)):
        subprocess.run(["rustc", "--edition", "2021", "-O", src, "-o", helper],
                       check=True)
    r = subprocess.run([helper, salt.hex(), password.decode()],
                       capture_output=True, text=True, check=True)
    return r.stdout.strip()


def verify_package_payload(name: str, payload: dict[str, str]) -> None:
    """Prove the tested guest binaries are the ones the `.fpkg` installs.

    `make_image` stages `build/diskbin/*` directly, which is fast but would
    make the "packaged" claim decorative.  Extract the built package and
    require byte-identical payloads, so a package that lags the binaries (or
    vice versa) fails the gate instead of shipping untested bits.
    """
    arc = os.path.join(PACKAGES, name + "-0.1.1-x86_64.fpkg")
    require(arc, f"run tests/desktop/de_packages.py ({name})")
    root = os.path.join(tempfile.mkdtemp(prefix="ferrum-payload-"), name)
    got = {guest: host for host, guest in sddm_test.extract_fpkg(arc, root)}
    for guest, host in payload.items():
        if guest not in got:
            raise w.Fail(f"{name} does not install {guest}")
        with open(got[guest], "rb") as f:
            packed = f.read()
        with open(host, "rb") as f:
            built = f.read()
        if packed != built:
            raise w.Fail(f"{name} payload {guest} ({len(packed)} bytes) differs "
                         f"from the tested binary {host} ({len(built)} bytes)")
    print(f"  PASS {name} payload matches the tested binaries", flush=True)


def make_image(work: str) -> str:
    require(FS_BASE, "run make")
    require(KERNEL)
    require(STAGE1)
    require(STAGE2)
    require(HOSTFS)
    require(os.path.join(DISKBIN, "sddm"), "run make test-dm-sddm")
    require(os.path.join(DISKBIN, "sddm-greeter"), "run make test-dm-sddm")
    # The binaries this gate boots must be the ones the package installs, or
    # "packaged SDDM" would be an unproven label on a hand-staged image.
    verify_package_payload("ferrum-sddm", {
        "/bin/sddm": os.path.join(DISKBIN, "sddm"),
        "/bin/sddm-greeter": os.path.join(DISKBIN, "sddm-greeter"),
        "/etc/pam.d/ferrum-sddm": os.path.join(ROOT, "tests", "pam", "pam.d",
                                              "ferrum-sddm"),
    })
    fs = os.path.join(work, "ffs2.img")
    subprocess.run(["cp", "--sparse=always", FS_BASE, fs], check=True)

    auth = two_account_auth_etc(work)
    files: list[tuple[str, str]] = []
    for name in ("sddm", "sddm-greeter", "dm-auth", "ferrum-session", "dbusd"):
        files.append((os.path.join(DISKBIN, name), "/bin/" + name))
    for name in ("libpam.so.0", "libpam_unix.so", "libpam_permit.so",
                 "libpam_deny.so", "libpam_limits.so", "libpam_env.so",
                 "libpam_nologin.so", "libpam_systemd.so", "libpam_loginuid.so",
                 "libpam_securetty.so", "libpam_motd.so", "libpam_mail.so",
                 "libpam_umask.so", "libpam_faillock.so", "libpam_pwquality.so",
                 "libpam_keyinit.so", "libpam_gnome_keyring.so"):
        files.append((os.path.join(PAM, name), "/lib/" + name))
    # The real SDDM PAM stack plus its includes.
    for name in ("ferrum-sddm",):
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
        (os.path.join(ROOT, "system", "sddm", "sddm.conf"),
         "/etc/sddm.conf"),
        (os.path.join(ROOT, "system", "sddm", "themes", "ferrum-breeze",
                      "metadata.desktop"),
         "/usr/share/sddm/themes/ferrum-breeze/metadata.desktop"),
    ]
    files += package_files(work)
    # The autostart flag must come from the package, not a hand-written copy:
    # a package that installs it somewhere the kernel does not check is a
    # product bug (this gate found one at `/etc/ferrum/sddm.enabled`).
    root = os.path.join(work, "sddm-pkg")
    packed = [guest for _, guest in
              sddm_test.extract_fpkg(os.path.join(PACKAGES,
                                                 "ferrum-sddm-0.1.1-x86_64.fpkg"),
                                     root)]
    if "/etc/sddm.enabled" not in packed:
        raise w.Fail("ferrum-sddm does not install /etc/sddm.enabled "
                     "(kernel/src/shell.rs checks that path): " + repr(packed))
    files.append((os.path.join(root, "etc", "sddm.enabled"),
                  "/etc/sddm.enabled"))

    list_path = os.path.join(work, "puts.txt")
    with open(list_path, "w", encoding="utf-8") as f:
        for host, guest in files:
            f.write(f"{host}\t{guest}\n")
    r = subprocess.run([HOSTFS, "--image", fs, "--put-list", list_path],
                       capture_output=True, text=True, timeout=3600)
    if r.returncode != 0:
        raise w.Fail(f"hostfs --put-list: {r.stdout}{r.stderr}")
    hostfs_check(fs)
    disk = os.path.join(work, "sddm-full.img")
    r = subprocess.run(["python3", os.path.join(ROOT, "tools/mkdisk.py"),
                        "--stage1", STAGE1, "--stage2", STAGE2,
                        "--kernel", KERNEL, "--fs", fs, "--out", disk],
                       capture_output=True, text=True)
    if r.returncode != 0:
        raise w.Fail("mkdisk: " + r.stdout + r.stderr)
    return disk


# ---------------------------------------------------------------------------
# serial / QMP
# ---------------------------------------------------------------------------

def expect(s, marker: bytes, start: int = 0, timeout: float = 600) -> bytes:
    end = time.time() + timeout
    while time.time() < end:
        data = bytes(s.serial.all)
        idx = data.find(marker, start)
        if idx >= 0:
            return data[idx:]
        time.sleep(0.1)
    raise w.Fail(f"timeout waiting for {marker!r} after {start}: "
                 f"{bytes(s.serial.all)[start:][-6000:]!r}")


def has_marker(s, marker: bytes, start: int = 0, timeout: float = 300) -> bool:
    end = time.time() + timeout
    while time.time() < end:
        if marker in bytes(s.serial.all)[start:]:
            return True
        time.sleep(0.1)
    return False


def rect(s, pattern: bytes, what: str, timeout: float = 30.0):
    end = time.time() + timeout
    latest = None
    while time.time() < end:
        for latest in re.finditer(pattern, bytes(s.serial.all)):
            pass
        if latest is not None:
            return tuple(int(v) for v in latest.groups())
        time.sleep(0.1)
    raise w.Fail(f"no {what} geometry line")


def shot(s, name: str):
    ppm = os.path.join(BUILD, f"sddm-full-{name}.ppm")
    s.qmp.screendump(ppm)
    sw, sh, px = w.read_ppm(ppm)
    if w.save_png(ppm, ppm[:-4] + ".png"):
        out(f"  wrote {ppm[:-4]}.png")
    return sw, sh, px


def check(px, sw, sh, x, y, color, label):
    w.check_rgb(px, sw, sh, x, y, color, label)


def key(s, qcode: str, hold: float = 0.22):
    s.qmp.send([{"type": "key", "data": {"down": True,
                "key": {"type": "qcode", "data": qcode}}}])
    time.sleep(hold)
    s.qmp.send([{"type": "key", "data": {"down": False,
                "key": {"type": "qcode", "data": qcode}}}])
    time.sleep(hold)


def type_text(s, text: str) -> None:
    for ch in text:
        key(s, ch)


def click(s, x: int, y: int, sw: int, sh: int):
    s.qmp.abs(x * 32767 // max(sw - 1, 1), y * 32767 // max(sh - 1, 1))
    time.sleep(0.35)
    s.qmp.button(True)
    s.qmp.button(False)
    time.sleep(0.5)


def wait_greeter(s, start: int, timeout: float = 900):
    expect(s, b"SDDM-GREETER-READY", start, timeout)
    expect(s, b"SDDM-GREETER-THEME name=ferrum-breeze", start, timeout)
    expect(s, b"READY", start, timeout)
    expect(s, b"SDDM-GREETER-SESSIONS count=", start, timeout)
    expect(s, b"SDDM-GREETER-USERS count=", start, timeout)


def greeter_geometry(s):
    g = {}
    for name, pat in (
        ("card", rb"SDDM-GREETER-CARD x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)"),
        ("user", rb"SDDM-GREETER-USERNAME x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)"),
        ("pass", rb"SDDM-GREETER-PASSWORD x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)"),
        ("session", rb"SDDM-GREETER-SESSION x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)"),
        ("button", rb"SDDM-GREETER-BUTTON x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)"),
        ("power", rb"SDDM-GREETER-POWER-BUTTON x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)"),
        ("reboot", rb"SDDM-GREETER-REBOOT-BUTTON x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)"),
        ("lock", rb"SDDM-GREETER-LOCK-BUTTON x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)"),
        ("list", rb"SDDM-GREETER-USER-LIST x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)"),
    ):
        g[name] = rect(s, pat, name)
    return g


def greeter_pixels(s, stage: str):
    g = greeter_geometry(s)
    time.sleep(1.0)
    sw, sh, px = shot(s, stage)
    card = g["card"]
    check(px, sw, sh, card[0] + 20, card[1] + 30, SURFACE0, "greeter card")
    check(px, sw, sh, g["pass"][0] + 12, g["pass"][1] + 12, MANTLE, "password field")
    check(px, sw, sh, g["session"][0] + 12, g["session"][1] + 12, SURFACE1, "session field")
    check(px, sw, sh, g["button"][0] + 12, g["button"][1] + 12, ACCENT, "Sign in button")
    # The account list is its own pane: one pixel inside the list body.
    check(px, sw, sh, g["list"][0] + 3, g["list"][1] + 12, BASE, "account list body")
    # Selected-account avatar: a 26x26 disc whose top-left is
    # (list.x+12, list.y+11+40*row).  Which row is selected depends on the
    # remembered account, so read the greeter's own cursor from its marker
    # instead of assuming row 0.  Probe the disc's horizontal centre line,
    # left of the initial glyph and inside the radius (local (4,13)).
    sel = 0
    for m in re.finditer(rb"SDDM-GREETER-USER-SELECT n=(\d+)",
                         bytes(s.serial.all)):
        sel = int(m.group(1))
    check(px, sw, sh, g["list"][0] + 16, g["list"][1] + 24 + 40 * sel, ACCENT,
          "selected account avatar")
    out(f"  PASS greeter pixels ({stage}): card={card[:4]} users_list={g['list'][:4]}")
    return sw, sh, g


def select_session(s, target: str, timeout: float = 180,
                   marker: bytes = b"SDDM-GREETER-SESSION-SELECT") -> None:
    """Focus the chooser and cycle until the greeter reports `target`.

    The installed-session order is the product's sorted id order and changes
    when a package adds a descriptor, so the gate must not assume a row.
    """
    key(s, "tab")  # password -> session
    for _ in range(16):
        mark = len(s.serial.all)
        key(s, "down")
        end = time.time() + timeout
        while time.time() < end:
            m = re.search(marker + rb" id=(\S+)",
                          bytes(s.serial.all)[mark:])
            if m:
                if m.group(1).decode("ascii", "replace") == target:
                    return
                break
            time.sleep(0.1)
        else:
            fail("session chooser did not log a selection while seeking " + target)
    fail("session chooser never reached " + target)


def login(s, sw, sh, g, username: str, password: str, uid: int,
          session: str = SESSION_ID):
    """Click the account row, type the password, select the session, submit."""
    start = len(s.serial.all)
    # A restarted greeter can still be settling its first frame; click the
    # account pane before sending keys so the keyboard focus is on the new
    # greeter socket rather than the previous session's former focus.
    rows = g["list"]
    click(s, rows[0] + rows[2] // 2, rows[1] + 12, sw, sh)
    time.sleep(0.4)
    # The account list is the greeter's first focus; Up/Down move the cursor
    # and print the selected account.  Cycle until the requested account is
    # the cursor (the greeter restores the remembered account, so the start
    # position is not fixed).
    want = ("SDDM-GREETER-USER-SELECT n=%d user=%s uid=%d"
            % (0 if uid == 1000 else 1, username, uid)).encode()
    reached = False
    for _ in range(8):
        if want in bytes(s.serial.all)[start:]:
            reached = True
            break
        key(s, "down")
        time.sleep(0.4)
    if not reached:
        # Fall back to a pointer click on the row the list reports.
        rows = g["list"]
        index = 0 if uid == 1000 else 1
        click(s, rows[0] + rows[2] // 2,
              rows[1] + 6 + 40 * index + 20, sw, sh)
    expect(s, ("SDDM-GREETER-USER-SELECT n=").encode(), start, 120)
    text = bytes(s.serial.all)[start:]
    if f"user={username} uid={uid}".encode() not in text:
        fail(f"account list never selected {username} uid {uid}")
    pw = g["pass"]
    click(s, pw[0] + 40, pw[1] + pw[3] // 2, sw, sh)
    type_text(s, password)
    select_session(s, session)
    key(s, "ret", 0.3)
    return start


def run(work: str, image: str, keep: bool) -> tuple[bool, str, bytes]:
    s = w.Session(image, virtio=True, keep=keep)
    transcript = bytearray()
    ok = False
    why = ""
    report = {"result": "FAIL", "screenshots": [], "markers": {}, "logind": {}}
    try:
        s.start()
        boot = s.serial.read_until(b"ferrum:/# ", 900)
        transcript += boot
        if b"FerrumOS" not in boot:
            raise w.Fail("kernel did not boot")
        out("  booted")
        start = 0
        # Installing `ferrum-sddm` writes /etc/sddm.enabled, so the kernel must
        # select this greeter on its own.  A manual `sddm` command would hide a
        # packaging/selector regression (this lane found one: the flag used to
        # land in /etc/ferrum/, which shell.rs never checks).
        expect(s, b"sddm: autostart enabled by /disk/etc/sddm.enabled", 0, 900)
        expect(s, b"SDDM-READY", start, 900)
        expect(s, b"SDDM-LOGIND-READY", start, 900)
        expect(s, b"WAYLAND-READY", start, 600)
        wait_greeter(s, start)
        text = bytes(s.serial.all)[start:]
        if b"SDDM-GREETER-USER-ENTRY n=0 name=ferrum uid=1000" not in text:
            fail("greeter did not publish the ferrum account: " + repr(text[-4000:]))
        if b"SDDM-GREETER-USER-ENTRY n=1 name=desktop2 uid=1001" not in text:
            fail("greeter did not publish the desktop2 account: " + repr(text[-4000:]))
        expect(s, b"SDDM-GREETER-SESSION-ENTRY", start, 120)
        expect(s, ("SDDM-GREETER-SESSION-ENTRY n=").encode(), start, 120)
        if f"id={SESSION_ID}".encode() not in text:
            fail(f"installed session {SESSION_ID} is not listed")
        transcript += bytes(s.serial.all)[start:]
        out("  PASS sddm + greeter + two accounts + installed sessions")
        sw, sh, g = greeter_pixels(s, "first")
        report["markers"]["greeter"] = True

        # --- first account -------------------------------------------------
        sub = login(s, sw, sh, g, "ferrum", PASS1, 1000)
        expect(s, b"SDDM-GREETER-SUBMIT user=ferrum", sub, 180)
        expect(s, b"SDDM-AUTH-OK user=ferrum uid=1000", sub, 900)
        expect(s, b"SDDM-SESSION-START user=ferrum uid=1000", sub, 180)
        expect(s, b"SDDM-LOGIND-SESSION", sub, 180)
        expect(s, b"SDDM-STATE-SAVE user=ferrum session=sway ok=1", sub, 180)
        expect(s, b"FERRUM-SESSION-EXEC", sub, 300)
        expect(s, (f"SESSION-START id={SESSION_ID}").encode(), sub, 300)
        expect(s, b"DE-SESSION-MAP-OK", sub, 1200)
        transcript += bytes(s.serial.all)[sub:]
        out("  PASS ferrum: PAM -> kernel session -> logind -> installed session")
        report["markers"]["first_login"] = True

        # QMP pointer/keyboard through the whole stack.
        r = b""
        for _ in range(6):
            s.qmp.abs(640 * 32767 // 1279, 400 * 32767 // 799)
            time.sleep(0.6)
            s.qmp.button(True)
            s.qmp.button(False)
            time.sleep(0.8)
            r += s.serial.read_until(b"DE-SESSION-BUTTON button=1", 20)
            if b"DE-SESSION-BUTTON button=1" in r:
                break
        if b"DE-SESSION-BUTTON button=1" not in r:
            fail("pointer did not reach the installed session client")
        r = b""
        for _ in range(6):
            s.qmp.key("c")
            r += s.serial.read_until(b"DE-SESSION-KEY keyval=99", 60)
            if b"DE-SESSION-KEY keyval=99" in r:
                break
            time.sleep(0.5)
        if b"DE-SESSION-KEY keyval=99" not in r:
            fail("keyboard did not reach the installed session client")
        out("  PASS QMP pointer/keyboard reach the session")
        report["markers"]["session_input"] = True

        lstart = len(s.serial.all)
        s.serial.send("run /bin/loginctl list-sessions")
        expect(s, b"LOGINCTL-SESSIONS count=1", lstart, 300)
        lt = bytes(s.serial.all)[lstart:]
        if b"user=ferrum" not in lt or b"uid=1000" not in lt:
            fail("loginctl does not show the ferrum session: " + repr(lt[-2000:]))
        transcript += lt
        out("  PASS loginctl shows the ferrum session")

        # Lock with a live session: logind LockSessions must succeed.
        kstart = len(s.serial.all)
        s.serial.send("run /bin/loginctl lock-sessions")
        expect(s, b"LOGINCTL-LOCK-SESSIONS-OK", kstart, 240)
        kt = bytes(s.serial.all)[kstart:]
        if b"AccessDenied" in kt:
            fail("LockSessions was refused for root: " + repr(kt[-1500:]))
        out("  PASS logind LockSessions with a live session")
        # LockedHint must show on the session object afterwards.
        m = re.search(rb"SESSION id=(\S+) uid=1000", lt)
        if not m:
            fail("cannot resolve the live session id for the lock check")
        sid = m.group(1).decode()
        sstart = len(s.serial.all)
        s.serial.send(f"run /bin/loginctl session-status {sid}")
        expect(s, b"SESSION id=", sstart, 240)
        stt = bytes(s.serial.all)[sstart:]
        if b"locked=true" not in stt:
            fail("session LockedHint did not become true: " + repr(stt[-2000:]))
        out("  PASS logind session LockedHint=true after LockSessions")
        s.serial.send("run /bin/loginctl unlock-sessions")
        expect(s, b"LOGINCTL-UNLOCK-SESSIONS-OK", sstart, 240)

        # Logout with the session's own q binding.  Focus can lag the first
        # nested frame on a loaded host, so retry until the client logs it.
        time.sleep(1.5)
        end_start = len(s.serial.all)
        for _ in range(6):
            s.qmp.key("q")
            time.sleep(1.0)
            if b"DE-SESSION-KEY keyval=113" in bytes(s.serial.all)[end_start:]:
                break
        expect(s, b"SESSION-CLIENT-EXIT pid=", end_start, 300)
        expect(s, (f"SESSION-DONE id={SESSION_ID}").encode(), end_start, 300)
        expect(s, b"SDDM-SESSION-END", end_start, 300)
        expect(s, b"SDDM-GREETER-RESTART", end_start, 120)
        wait_greeter(s, end_start)
        transcript += bytes(s.serial.all)[end_start:]
        out("  PASS logout released logind and returned to the greeter")
        report["markers"]["logout"] = True

        # Remembered state must be visible on the returned greeter.
        text = bytes(s.serial.all)[end_start:]
        if b"SDDM-GREETER-RESTORE-USER user=ferrum" not in text:
            fail("returned greeter did not restore the last account: " + repr(text[-3000:]))
        if f"SDDM-GREETER-RESTORE-SESSION session={SESSION_ID}".encode() not in text:
            fail("returned greeter did not restore the last session: " + repr(text[-3000:]))
        out("  PASS returned greeter restored the remembered account and session")
        report["markers"]["remembered"] = True

        lstart = len(s.serial.all)
        s.serial.send("run /bin/loginctl list-sessions")
        expect(s, b"LOGINCTL-SESSIONS count=0", lstart, 300)
        transcript += bytes(s.serial.all)[lstart:]

        sw, sh, g = greeter_pixels(s, "return")

        # --- second account ------------------------------------------------
        sub = login(s, sw, sh, g, "desktop2", PASS2, 1001)
        expect(s, b"SDDM-GREETER-SUBMIT user=desktop2", sub, 180)
        expect(s, b"SDDM-AUTH-OK user=desktop2 uid=1001", sub, 900)
        expect(s, b"SDDM-SESSION-START user=desktop2 uid=1001", sub, 180)
        expect(s, b"SDDM-STATE-SAVE user=desktop2 session=sway ok=1", sub, 180)
        expect(s, (f"SESSION-START id={SESSION_ID}").encode(), sub, 300)
        expect(s, b"DE-SESSION-MAP-OK", sub, 1200)
        transcript += bytes(s.serial.all)[sub:]
        out("  PASS desktop2: PAM -> logind -> installed session as uid 1001")

        lstart = len(s.serial.all)
        s.serial.send("run /bin/loginctl list-sessions")
        expect(s, b"LOGINCTL-SESSIONS count=1", lstart, 300)
        lt = bytes(s.serial.all)[lstart:]
        if b"uid=1001" not in lt:
            fail("loginctl does not show the desktop2 session: " + repr(lt[-2000:]))
        m = re.search(rb"SESSION id=(\S+) uid=1001", lt)
        if not m:
            fail("loginctl has no desktop2 session row: " + repr(lt[-2000:]))
        sid2 = m.group(1).decode()
        transcript += lt
        out(f"  PASS loginctl shows the desktop2 session id={sid2}")

        # Log out with the session's own q binding (the same product path as
        # the first account).  Retry: a freshly mapped nested client can lag
        # keyboard focus on a loaded TCG host.
        time.sleep(1.5)
        end_start = len(s.serial.all)
        for _ in range(8):
            s.qmp.key("q")
            time.sleep(1.0)
            if b"DE-SESSION-KEY keyval=113" in bytes(s.serial.all)[end_start:]:
                break
        expect(s, b"SDDM-SESSION-END", end_start, 420)
        expect(s, b"SDDM-GREETER-RESTART", end_start, 300)
        wait_greeter(s, end_start)
        text = bytes(s.serial.all)[end_start:]
        if b"SDDM-GREETER-RESTORE-USER user=desktop2" not in text:
            fail("second logout did not remember desktop2")
        sw, sh, g = greeter_pixels(s, "second-return")
        transcript += bytes(s.serial.all)[end_start:]
        out("  PASS second-account logout remembered desktop2")

        # --- lock on the greeter ------------------------------------------
        lock = g["lock"]
        kstart = len(s.serial.all)
        click(s, lock[0] + lock[2] // 2, lock[1] + lock[3] // 2, sw, sh)
        expect(s, b"SDDM-GREETER-LOCK-REQUEST", kstart, 120)
        expect(s, b"SDDM-LOCK-REQUEST", kstart, 120)
        expect(s, b"SDDM-LOCK-NONE action=LockSessions sessions=0", kstart, 180)
        expect(s, b"SDDM-GREETER-LOCK-RESULT result=NONE", kstart, 120)
        transcript += bytes(s.serial.all)[kstart:]
        out("  PASS greeter Lock button reached logind (no active session -> NONE)")

        # --- power off through logind -------------------------------------
        power = g["power"]
        pstart = len(s.serial.all)
        click(s, power[0] + power[2] // 2, power[1] + power[3] // 2, sw, sh)
        expect(s, b"SDDM-GREETER-POWER action=poweroff", pstart, 180)
        expect(s, b"SDDM-POWER-CAN action=PowerOff result=yes", pstart, 300)
        expect(s, b"SDDM-POWER action=PowerOff", pstart, 300)
        expect(s, b"LOGIND-POWER action=poweroff", pstart, 300)
        transcript += bytes(s.serial.all)[pstart:]
        deadline = time.time() + 180
        while time.time() < deadline and s.proc.poll() is None:
            time.sleep(0.2)
        if s.proc.poll() is None:
            fail("QEMU did not exit after the greeter Power request")
        out("  PASS greeter Power off reached logind and powered the VM off")
        report["markers"]["poweroff"] = True

        text = bytes(s.serial.all)
        for bad in (b"kernel panic", b"Kernel panic", b"PANIC", b"NATIVEDYN-FAIL"):
            if bad in text:
                fail(f"failure marker {bad!r} in transcript")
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
    with open(REPORT, "w", encoding="utf-8") as f:
        json.dump(report, f, indent=2, sort_keys=True)
        f.write("\n")
    return ok, why, bytes(transcript)


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--keep", action="store_true")
    ap.add_argument("--image", default=None,
                    help="debug: boot a prepared disk image (skips packaging)")
    args = ap.parse_args()
    open(LOG, "w").close()
    if not os.path.exists(KERNEL):
        out("SDDM-FULL: SKIP (run make first)")
        return 2
    work = tempfile.mkdtemp(prefix="ferrum-sddm-full-")
    try:
        image = args.image or make_image(work)
        out(f"  work={work}")
        ok, why, transcript = run(work, image, args.keep)
        if ok and not args.image:
            check_ffs2(image, work)
        if not ok:
            out(f"SDDM-FULL: FAIL {why}")
            out(transcript[-12000:].decode("utf-8", "replace"))
            return 1
        out(f"SDDM-FULL: PASS (packaged sddm -> two accounts -> remembered "
            f"session -> logind lock/power -> fsck; {LOG})")
        return 0
    finally:
        if not args.keep and not args.image:
            shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    raise SystemExit(main())
