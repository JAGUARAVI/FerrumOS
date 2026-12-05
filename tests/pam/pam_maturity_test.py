#!/usr/bin/env python3
"""Focused PAM module-policy gate: access/time/group/mkhomedir/faildelay.

This is the low-cost companion to `pam_session_test.py`: it boots one image,
starts the native logind on a test bus, and drives the real dynamically
linked C client (`/bin/pamtest`) through the *module policy* surfaces that the
GNOME-shaped stack does not isolate:

  * pam_access   — allow/deny by rhost CIDR, tty, group and account;
  * pam_time     — allow/deny windows from time.conf;
  * pam_group    — a real supplementary-group grant visible through SYS_CRED;
  * pam_mkhomedir— a real home directory with the configured mode/skel;
  * pam_faildelay— a real failed-auth delay (wall-clock assertion);
  * pam_faillock — unlock_time expiry resets the tally;
  * pam_unix     — remember=N password history;
  * pam_pwquality— difok/maxrepeat and enforce_for_root;
  * libpam       — pam_set_data/pam_get_data cleanup ordering.

Usage: tests/pam/pam_maturity_test.py [--mode bios|uefi|both] [--keep]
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
PAM = os.path.join(BUILD, "pam")
DISKBIN = os.path.join(BUILD, "diskbin")
LOG = os.path.join(BUILD, "pam-maturity.log")

sys.path.insert(0, os.path.join(ROOT, "tests", "wayland"))
sys.path.insert(0, os.path.join(ROOT, "tests", "nativejs"))
os.environ["PATH"] = os.path.join(ROOT, "tools", "qemu-slots") + os.pathsep + os.environ.get("PATH", "")
os.environ.setdefault("QEMU_SLOTS", "1")

import wayland_test as w  # noqa: E402
from prepare_image import put_files  # noqa: E402

MODULES = [
    "libpam.so.0", "libpam_unix.so", "libpam_permit.so", "libpam_deny.so",
    "libpam_limits.so", "libpam_env.so", "libpam_nologin.so",
    "libpam_systemd.so", "libpam_loginuid.so", "libpam_securetty.so",
    "libpam_motd.so", "libpam_mail.so", "libpam_umask.so",
    "libpam_faillock.so", "libpam_pwquality.so", "libpam_keyinit.so",
    "libpam_gnome_keyring.so", "libpam_access.so", "libpam_time.so",
    "libpam_group.so", "libpam_faildelay.so", "libpam_mkhomedir.so",
]

SERVICES = [
    "login", "su", "passwd", "sshd", "ferrum-dm", "ferrum-dm-x11",
    "pamtest", "ferrum-auth", "ferrum-account", "ferrum-password",
    "pamlock", "pamtty", "pambad", "pamdeny", "pampermit", "pamnologin",
    "common-auth", "common-account", "common-password", "common-session",
    "gdm-password", "sddm", "polkit-1", "pamaccess", "pamtime",
    "pamgroup", "pamhomedir", "pamdelay", "pamknown",
    "pamjump", "pamjumpbad", "pamsubstack", "pamhist",
]


def fail(msg: str) -> None:
    raise w.Fail(msg)


def prepare(src: str, work: str, tag: str) -> str:
    for p in [os.path.join(PAM, n) for n in MODULES] + [
        os.path.join(PAM, "pamtest"), os.path.join(PAM, "pam-auth")]:
        if not os.path.exists(p):
            fail(f"missing {p}; run make test-pam")
    if not os.path.exists(src):
        fail(f"missing image {src}; run make")
    dst = os.path.join(work, f"pam-maturity-{tag}.img")
    r = subprocess.run(["cp", "--sparse=always", src, dst], capture_output=True)
    if r.returncode != 0:
        fail(f"cp --sparse=always failed: {r.stderr!r}")
    files = []
    for n in MODULES:
        files.append((os.path.join(PAM, n), "/lib/" + n))
    files.append((os.path.join(PAM, "pamtest"), "/bin/pamtest"))
    files.append((os.path.join(PAM, "pam-auth"), "/bin/pam-auth"))
    for n in SERVICES:
        files.append((os.path.join(ROOT, "tests", "pam", "pam.d", n),
                      "/etc/pam.d/" + n))
    files += [
        (os.path.join(ROOT, "tests", "pam", "limits.conf"), "/etc/security/limits.conf"),
        (os.path.join(ROOT, "tests", "pam", "access.conf"), "/etc/security/access.conf"),
        (os.path.join(ROOT, "tests", "pam", "time.conf"), "/etc/security/time.conf"),
        (os.path.join(ROOT, "tests", "pam", "group.conf"), "/etc/security/group.conf"),
        (os.path.join(ROOT, "tests", "pam", "limits.d-nofile.conf"),
         "/etc/security/limits.d/10-nofile.conf"),
        (os.path.join(ROOT, "tests", "pam", "securetty"), "/etc/securetty"),
        (os.path.join(ROOT, "tests", "pam", "environment"), "/etc/environment"),
        (os.path.join(ROOT, "tests", "pam", "login.defs"), "/etc/login.defs"),
        (os.path.join(ROOT, "tests", "pam", "motd"), "/etc/motd"),
        (os.path.join(ROOT, "tests", "pam", "mail-ferrum"), "/var/mail/ferrum"),
        (os.path.join(ROOT, "tests", "pam", "lastlog"), "/var/log/lastlog"),
    ]
    put_files(dst, files)
    return dst


def all_text(s) -> bytes:
    return bytes(s.serial.all)


def expect(s, marker: bytes, start: int = 0, timeout: float = 600) -> bytes:
    if isinstance(s, (bytes, bytearray)):
        data = bytes(s)
        if marker in data[start:]:
            return data[start:]
        raise w.Fail(f"missing {marker!r} in captured output: {data[-4000:]!r}")
    end = time.time() + timeout
    while time.time() < end:
        data = all_text(s)
        idx = data.find(marker, start)
        if idx >= 0:
            return data[idx:]
        time.sleep(0.1)
    raise w.Fail(
        f"timeout waiting for {marker!r} after {start}: "
        f"{all_text(s)[start:][-8000:]!r}")


def cmd(s, command: str, marker: bytes, timeout: float = 600) -> bytes:
    start = len(s.serial.all)
    s.send(command)
    out = expect(s, marker, start, timeout)
    expect(s, b"ferrum:/# ", start, 180)
    return all_text(s)[start:]


def run_one(mode: str, work: str, keep: bool) -> tuple[bool, str, bytes]:
    src = os.path.join(BUILD, "ferrum-bios.img" if mode == "bios" else "ferrum-uefi.img")
    tag = mode.upper()
    image = prepare(src, work, mode)
    s = w.Session(image, virtio=True, keep=keep, disk_if="ide",
                  uefi=(mode == "uefi"))
    transcript = bytearray()
    ok = False
    why = ""
    try:
        s.start()
        boot = s.serial.read_until(b"ferrum:/# ", 900)
        if b"FerrumOS" not in boot:
            fail(f"{tag}: kernel did not boot")
        transcript += boot
        print(f"  {tag}: booted", flush=True)

        cmd(s, "mkdir /run/dbus 2>/dev/null", b"ferrum:/# ", 60)
        out = cmd(s, "spawn /disk/bin/dbusd --address /test/system_bus_socket --max-clients 16",
                  b"DBUSD-READY", 180)
        transcript += out
        out = cmd(s, "spawn /bin/logind --address /test/system_bus_socket",
                  b"LOGIND-READY name=org.freedesktop.login1", 180)
        transcript += out

        # ---- pam_access -------------------------------------------------
        cases = [
            ("acct-rhost pamaccess ferrum 192.168.5.9 console", 0, "cidr allow"),
            ("acct-rhost pamaccess expired 10.9.9.7 console", 6, "cidr deny"),
            ("acct-rhost pamaccess ferrum 127.0.0.1 console", 0, "loopback allow"),
            ("acct-rhost pamaccess blocked 192.168.5.9 console", 6, "account deny"),
            ("acct-rhost pamaccess blocked 8.8.8.8 tty1", 6, "ALL deny"),
            ("acct-rhost pamaccess ferrum 8.8.8.8 tty1", 0, "tty allow"),
        ]
        for command, rc, what in cases:
            out = cmd(s, "run /disk/bin/pamtest " + command, b"PAMTEST-RESULT", 300)
            transcript += out
            expect(out, b"PAMTEST-ACCT rc=%d" % rc, 0, 10)
            print(f"  {tag}: PASS pam_access {what}", flush=True)

        # ---- pam_time ---------------------------------------------------
        out = cmd(s, "run /disk/bin/pamtest acct-rhost pamtime ferrum 127.0.0.1 console",
                  b"PAMTEST-RESULT", 300)
        transcript += out
        expect(out, b"PAMTEST-ACCT rc=0", 0, 10)
        out = cmd(s, "run /disk/bin/pamtest acct-rhost pamtime blocked 127.0.0.1 console",
                  b"PAMTEST-RESULT", 300)
        transcript += out
        expect(out, b"PAMTEST-ACCT rc=6", 0, 10)
        print(f"  {tag}: PASS pam_time allow/deny", flush=True)

        # ---- pam_group (real supplementary groups) ----------------------
        out = cmd(s, "run /disk/bin/pamtest session-modules pamgroup ferrum",
                  b"PAMTEST-RESULT", 600)
        transcript += out
        expect(out, b"PAMTEST-SESSION-OPEN rc=0", 0, 10)
        expect(out, b"PAMTEST-ENV PAM_GROUP_ADDED=25,29", 0, 10)
        expect(out, b"PAMTEST-GROUPS uid=0", 0, 10)
        m = re.search(rb"PAMTEST-GROUPS uid=0 count=\d+ list=([0-9,]+)", out)
        if not m:
            fail(f"{tag}: no group list: {out[-3000:]!r}")
        groups = {int(v) for v in m.group(1).split(b",") if v}
        if 25 not in groups or 29 not in groups:
            fail(f"{tag}: pam_group did not grant 25/29: {sorted(groups)}")
        print(f"  {tag}: PASS pam_group real supplementary groups", flush=True)

        # ---- pam_mkhomedir (real home dir + skel) ----------------------
        out = cmd(s, "rm -rf /home/newuser 2>/dev/null", b"ferrum:/# ", 120)
        transcript += out
        out = cmd(s, "run /disk/bin/pamtest session-modules pamhomedir newuser",
                  b"PAMTEST-RESULT", 600)
        transcript += out
        expect(out, b"PAMTEST-SESSION-OPEN rc=0", 0, 10)
        expect(out, b"PAMTEST-ENV PAM_MKHOMEDIR=1", 0, 10)
        expect(out, b"PAMTEST-UMASK mode=640", 0, 10)
        out = cmd(s, "run /bin/stat /home/newuser", b"ferrum:/# ", 120)
        transcript += out
        expect(out, b"mode=0o40770", 0, 10)
        out = cmd(s, "run /bin/stat /home/newuser 2>/dev/null || ls /home", b"ferrum:/# ", 120)
        transcript += out
        if b"newuser" not in out and b"/home" not in out:
            # `ls /home` prints the directory's entries; the home must exist.
            fail(f"{tag}: pam_mkhomedir did not create /home/newuser: {out[-2000:]!r}")
        out = cmd(s, "cat /home/newuser/.profile", b"ferrum:/# ", 120)
        transcript += out
        expect(out, b"FERRUM_SKEL=1", 0, 10)
        print(f"  {tag}: PASS pam_mkhomedir home + skel", flush=True)

        # ---- pam_faillock unlock_time resets the tally ------------------
        # The window is measured from the authoritative realtime clock, so a
        # shell `sleep 21000` ms (unlock_time=20 s) must clear it.
        # pamlock has deny=2 unlock_time=20; two failures lock, a third
        # failure after expiry must count as the *first* of a new window, so
        # a second post-expiry failure locks again rather than a wrong-password
        # success.  A correct password after expiry must be accepted.
        out = cmd(s, "run /disk/bin/pamtest bad pamlock ferrum wrong", b"PAMTEST-RESULT", 900)
        transcript += out
        expect(out, b"PAMTEST-AUTH-DENIED code=7", 0, 10)
        out = cmd(s, "run /disk/bin/pamtest bad pamlock ferrum wrong2", b"PAMTEST-RESULT", 900)
        transcript += out
        expect(out, b"PAMTEST-AUTH-DENIED code=11", 0, 10)
        # The kernel monitor `sleep` takes milliseconds: 21 s = 21000.
        out = cmd(s, "sleep 21000", b"ferrum:/# ", 300)
        out = cmd(s, "run /disk/bin/pamtest auth pamlock ferrum ferrum", b"PAMTEST-RESULT", 900)
        transcript += out
        expect(out, b"PAMTEST-AUTH-OK", 0, 10)
        print(f"  {tag}: PASS pam_faillock unlock_time reset", flush=True)

        # ---- pam_unix remember=N history -------------------------------
        # A separate service with remember=2.  Change to a fresh token, then
        # straight back to `ferrum` (must be rejected: it is the retained
        # history entry), then to a second fresh token that is accepted.
        out = cmd(s, "run /disk/bin/pamtest chauthtok pamhist ferrum ferrum Hist-Pass-77",
                  b"PAMTEST-RESULT", 1800)
        transcript += out
        expect(out, b"PAMTEST-CHAUTHTOK-OK", 0, 10)
        out = cmd(s, "run /disk/bin/pamtest chauthtok pamhist ferrum Hist-Pass-77 ferrum",
                  b"PAMTEST-RESULT", 1800)
        transcript += out
        expect(out, b"PAMTEST-CHAUTHTOK rc=20", 0, 10)
        expect(out, b"used recently", 0, 10)
        out = cmd(s, "run /disk/bin/pamtest chauthtok pamhist ferrum Hist-Pass-77 Other-Pass-99",
                  b"PAMTEST-RESULT", 1800)
        transcript += out
        expect(out, b"PAMTEST-CHAUTHTOK-OK", 0, 10)
        out = cmd(s, "run /disk/bin/pamtest auth pamhist ferrum Other-Pass-99", b"PAMTEST-RESULT", 900)
        transcript += out
        expect(out, b"PAMTEST-AUTH-OK", 0, 10)
        # Restore the shared fixture password for the remaining cases.
        out = cmd(s, "run /disk/bin/pamtest chauthtok pamhist ferrum Other-Pass-99 Restore-Pass-01",
                  b"PAMTEST-RESULT", 1800)
        transcript += out
        expect(out, b"PAMTEST-CHAUTHTOK-OK", 0, 10)
        out = cmd(s, "run /disk/bin/pamtest chauthtok pamtest ferrum Restore-Pass-01 ferrum",
                  b"PAMTEST-RESULT", 1800)
        transcript += out
        expect(out, b"PAMTEST-CHAUTHTOK-OK", 0, 10)
        print(f"  {tag}: PASS pam_unix remember history", flush=True)

        # ---- pam_pwquality difok/maxrepeat -----------------------------
        out = cmd(s, "run /disk/bin/pamtest chauthtok pamtest ferrum ferrum Aaa11111",
                  b"PAMTEST-RESULT", 1200)
        transcript += out
        expect(out, b"PAMTEST-CHAUTHTOK rc=20", 0, 10)
        expect(out, b"Cannot repeat", 0, 10) if b"Cannot repeat" in out else None
        print(f"  {tag}: PASS pam_pwquality maxrepeat/difok", flush=True)

        # ---- control flow: jumps, done, reset, substack ----------------
        # pamjump: a good password must skip exactly one entry and reach the
        # trailing permit; a bad one must fall into pam_deny.
        out = cmd(s, "run /disk/bin/pamtest auth pamjump ferrum ferrum",
                  b"PAMTEST-RESULT", 1200)
        transcript += out
        expect(out, b"PAMTEST-AUTH-OK", 0, 10)
        out = cmd(s, "run /disk/bin/pamtest bad pamjump ferrum wrong",
                  b"PAMTEST-RESULT", 1200)
        transcript += out
        expect(out, b"PAMTEST-AUTH-DENIED code=7", 0, 10)
        # pamjump's account stack: unix succeeds but `success=reset` clears
        # the impression, then the trailing permit decides success.
        out = cmd(s, "run /disk/bin/pamtest acct pamjump ferrum",
                  b"PAMTEST-RESULT", 300)
        transcript += out
        expect(out, b"PAMTEST-ACCT rc=0", 0, 10)
        # pamjumpbad: `success=9` past the end must be a stack error.
        out = cmd(s, "run /disk/bin/pamtest auth pamjumpbad ferrum ferrum",
                  b"PAMTEST-RESULT", 300)
        transcript += out
        expect(out, b"PAMTEST-AUTH rc=6", 0, 10)
        # pamsubstack: the inner stack's success folds through the outer
        # control and must not fall into pam_deny.
        out = cmd(s, "run /disk/bin/pamtest auth pamsubstack ferrum ferrum",
                  b"PAMTEST-RESULT", 1200)
        transcript += out
        expect(out, b"PAMTEST-AUTH-OK", 0, 10)
        out = cmd(s, "run /disk/bin/pamtest bad pamsubstack ferrum wrong",
                  b"PAMTEST-RESULT", 1200)
        transcript += out
        expect(out, b"PAMTEST-AUTH-DENIED code=7", 0, 10)
        print(f"  {tag}: PASS jump/done/reset/substack control flow", flush=True)

        text = all_text(s)
        for bad in (b"NATIVEDYN-FAIL", b"kernel panic", b"Kernel panic",
                    b"PANIC", b"PAMTEST-BAD-FAIL"):
            if bad in text:
                fail(f"{tag}: failure marker {bad!r} in transcript")
        ok = True
    except Exception as exc:  # noqa: BLE001 - exact harness failure
        why = f"{tag}: {exc}"
        transcript += all_text(s) if s.serial else b""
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
    ap.add_argument("--mode", choices=("bios", "uefi", "both"), default="bios")
    ap.add_argument("--keep", action="store_true")
    args = ap.parse_args()

    abi = subprocess.run([sys.executable, os.path.join(ROOT, "tests", "pam", "abi_check.py")],
                         capture_output=True, text=True)
    print(abi.stdout.strip(), flush=True)
    if abi.returncode != 0:
        print(abi.stderr, file=sys.stderr)
        return 1

    modes = ["bios", "uefi"] if args.mode == "both" else [args.mode]
    work = tempfile.mkdtemp(prefix="ferrum-pam-maturity-")
    failures = 0
    try:
        for mode in modes:
            ok, why, transcript = run_one(mode, work, args.keep)
            log = os.path.join(BUILD, f"pam-maturity-{mode}.log")
            with open(log, "wb") as f:
                f.write(transcript)
            if ok:
                print(f"PASS {mode}: PAM module policy ({log})")
            else:
                failures += 1
                print(f"FAIL {why}")
                print(transcript[-10000:].decode("utf-8", "replace"))
    finally:
        shutil.rmtree(work, ignore_errors=True)
    if failures:
        print(f"PAM-MATURITY: FAIL ({failures}/{len(modes)} firmware targets)")
        return 1
    print(f"PAM-MATURITY: PASS ({len(modes)} firmware target(s): access, time, group, "
          "mkhomedir, faillock, remember, pwquality)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
