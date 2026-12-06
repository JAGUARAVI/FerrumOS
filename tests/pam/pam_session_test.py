#!/usr/bin/env python3
"""Focused PAM session gate: real C client + real DM on BIOS and UEFI.

The image is a disposable copy of build/ferrum-{bios,uefi}.img with the
current libpam/module DSOs, service files and the dynamically linked
/bin/pamtest injected into the FFS2 partition.  For each firmware this gate:

  1. runs the host ABI audit (exported symbols, 16 DT_NEEDED modules,
     per-module descriptors, no dlopen);
  2. boots the real image, starts dbusd/logind on the default system bus and
     runs the real C client against the GNOME-shaped `gdm-password` stack:
     wrong password, uid-1000 auth, a held session visible in loginctl,
     PAM session environment, logout, and a password change/change-back;
  3. starts the real /disk/bin/dm, drives its greeter through QMP keyboard
     events (wrong password rejected, ferrum/ferrum login), verifies the PAM
     environment reached `ferrum-session` and the logind session is active,
     then logs out with the real Meta+Q binding and requires count=0.

Usage: tests/pam/pam_session_test.py [--mode bios|uefi|both] [--keep]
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
LOG = os.path.join(BUILD, "pam-session.log")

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

DM_FILES = [
    "wayland-native", "ferrum-desktop", "greeter", "ferrum-session",
    "dm", "dm-auth", "dbusd",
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
    dst = os.path.join(work, f"pam-{tag}.img")
    r = subprocess.run(["cp", "--sparse=always", src, dst], capture_output=True)
    if r.returncode != 0:
        fail(f"cp --sparse=always failed: {r.stderr!r}")
    files = []
    for n in MODULES:
        files.append((os.path.join(PAM, n), "/lib/" + n))
    files.append((os.path.join(PAM, "pamtest"), "/bin/pamtest"))
    files.append((os.path.join(PAM, "pam-auth"), "/bin/pam-auth"))
    for n in DM_FILES:
        p = os.path.join(DISKBIN, n)
        if os.path.exists(p):
            files.append((p, "/bin/" + n))
    for n in SERVICES:
        files.append((os.path.join(ROOT, "tests", "pam", "pam.d", n),
                      "/etc/pam.d/" + n))
    files += [
        (os.path.join(ROOT, "tests", "pam", "limits.conf"), "/etc/security/limits.conf"),
        (os.path.join(ROOT, "tests", "pam", "securetty"), "/etc/securetty"),
        (os.path.join(ROOT, "tests", "pam", "environment"), "/etc/environment"),
        (os.path.join(ROOT, "tests", "pam", "login.defs"), "/etc/login.defs"),
        (os.path.join(ROOT, "tests", "pam", "motd"), "/etc/motd"),
        (os.path.join(ROOT, "tests", "pam", "mail-ferrum"), "/var/mail/ferrum"),
        (os.path.join(ROOT, "tests", "pam", "lastlog"), "/var/log/lastlog"),
        (os.path.join(ROOT, "tests", "pam", "access.conf"),
         "/etc/security/access.conf"),
        (os.path.join(ROOT, "tests", "pam", "time.conf"),
         "/etc/security/time.conf"),
        (os.path.join(ROOT, "tests", "pam", "group.conf"),
         "/etc/security/group.conf"),
    ]
    put_files(dst, files)
    return dst


def all_text(s) -> bytes:
    return bytes(s.serial.all)


def expect(s, marker: bytes, start: int = 0, timeout: float = 600) -> bytes:
    # `s` is normally the live Session, but several assertions pass the
    # already-captured command output.  Accept both shapes so a missing
    # marker reports the real assertion failure.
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
    # Let the shell prompt return before the next line; serial input sent
    # during a child's exit transition can otherwise lose characters.
    expect(s, b"ferrum:/# ", start, 120)
    return all_text(s)[start:]


def key(s, qcode: str, hold: float = 0.25) -> None:
    s.qmp.send([{"type": "key", "data": {"down": True,
                "key": {"type": "qcode", "data": qcode}}}])
    time.sleep(hold)
    s.qmp.send([{"type": "key", "data": {"down": False,
                "key": {"type": "qcode", "data": qcode}}}])
    time.sleep(hold)


def combo(s, mods, qcode: str) -> None:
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


def greeter_rect(s, name: bytes, timeout: float = 60,
                 start: int = 0) -> tuple[int, int, int, int]:
    """Field geometry published by the greeter.

    Prefer a line printed after `start`, but the greeter keeps the same layout
    across a failed-login repaint and does not always re-publish it, so fall
    back to the most recent earlier line.  The coordinates are fixed by the
    greeter's layout code, not by the attempt number.
    """
    pattern = (rb"GREETER-" + name +
               rb" x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)")
    end = time.time() + timeout
    while time.time() < end:
        text = all_text(s)
        m = re.search(pattern, text[start:])
        if m:
            return tuple(int(v) for v in m.groups())
        m = re.search(pattern, text)
        if m:
            return tuple(int(v) for v in m.groups())
        time.sleep(0.1)
    raise w.Fail(f"no GREETER-{name.decode()} geometry")


def click(s, x: int, y: int, sw: int = 1280, sh: int = 800) -> None:
    s.qmp.abs(x * 32767 // max(1, sw - 1), y * 32767 // max(1, sh - 1))
    time.sleep(0.3)
    s.qmp.button(True)
    time.sleep(0.1)
    s.qmp.button(False)
    time.sleep(0.3)


def c_client_phase(s, tag: str, transcript: bytearray) -> None:
    """Boot-to-shell C client: gdm-password stack + logind + password change."""
    boot = s.serial.read_until(b"ferrum:/# ", 900)
    if b"FerrumOS" not in boot:
        fail(f"{tag}: kernel did not boot")
    transcript += boot
    print(f"  {tag}: booted", flush=True)

    # A GNOME-shaped stack uses pam_systemd with its default system bus.
    cmd(s, "mkdir /run/dbus 2>/dev/null", b"ferrum:/# ", 60)
    out = cmd(s, "spawn /disk/bin/dbusd --address /run/dbus/system_bus_socket --max-clients 16",
              b"DBUSD-READY", 180)
    transcript += out
    out = cmd(s, "spawn /bin/logind --address /run/dbus/system_bus_socket",
              b"LOGIND-READY name=org.freedesktop.login1", 180)
    transcript += out
    out = cmd(s, "run /bin/loginctl --address /run/dbus/system_bus_socket list-sessions",
              b"LOGINCTL-SESSIONS count=0", 120)
    transcript += out

    # Host ABI checks are repeated inside the real client process: token
    # items are module-private, PAM_CONV cannot be NULL, putenv unset works
    # and the native environment enumeration is non-empty.
    out = cmd(s, "run /disk/bin/pamtest abi pamtest ferrum", b"PAMTEST-RESULT", 300)
    transcript += out
    expect(out, b"PAMTEST-ABI get-authtok rc=29", 0, 10)
    expect(out, b"PAMTEST-ABI set-oldauthtok rc=29", 0, 10)
    expect(out, b"PAMTEST-ABI set-conv-null rc=6", 0, 10)
    expect(out, b"PAMTEST-ABI putenv-unset rc=0 value=(null)", 0, 10)
    expect(out, b"PAMTEST-ABI getenvlist-alloc=null", 0, 10)
    expect(out, b"PAMTEST-ABI native-env-count=", 0, 10)
    print(f"  {tag}: PASS PAM item/token/putenv ABI", flush=True)

    # Wrong password and a successful uid-1000 login through the GNOME stack.
    out = cmd(s, "run /disk/bin/pamtest bad gdm-password ferrum wrong",
              b"PAMTEST-RESULT", 1200)
    transcript += out
    expect(out, b"PAMTEST-AUTH-DENIED code=7", 0, 10)
    out = cmd(s, "run /disk/bin/pamtest auth gdm-password ferrum ferrum",
              b"PAMTEST-RESULT", 1200)
    transcript += out
    expect(out, b"PAMTEST-AUTH-OK user=ferrum service=gdm-password", 0, 10)
    expect(out, b"PAMTEST-ACCT rc=0", 0, 10)
    print(f"  {tag}: PASS wrong password rejected; uid-1000 auth accepted", flush=True)

    # Account policy modules read their real config files: pam_access allows
    # and denies by rhost/CIDR/tty, pam_time applies an all-day window.
    out = cmd(s, "run /disk/bin/pamtest acct-rhost pamaccess ferrum 192.168.5.9 console",
              b"PAMTEST-RESULT", 300)
    transcript += out
    expect(out, b"PAMTEST-ACCT rc=0", 0, 10)
    # `ferrum` is in the wheel group, so the earlier `+:@wheel:tty` line wins;
    # use an account with no earlier match for the CIDR deny.
    out = cmd(s, "run /disk/bin/pamtest acct-rhost pamaccess expired 10.9.9.7 console",
              b"PAMTEST-RESULT", 300)
    transcript += out
    expect(out, b"PAMTEST-ACCT rc=6", 0, 10)
    out = cmd(s, "run /disk/bin/pamtest acct-rhost pamaccess blocked 192.168.5.9 console",
              b"PAMTEST-RESULT", 300)
    transcript += out
    expect(out, b"PAMTEST-ACCT rc=6", 0, 10)
    out = cmd(s, "run /disk/bin/pamtest acct-rhost pamaccess blocked 8.8.8.8 tty1",
              b"PAMTEST-RESULT", 300)
    transcript += out
    expect(out, b"PAMTEST-ACCT rc=6", 0, 10)
    out = cmd(s, "run /disk/bin/pamtest acct-rhost pamtime ferrum 127.0.0.1 console",
              b"PAMTEST-RESULT", 300)
    transcript += out
    expect(out, b"PAMTEST-ACCT rc=0", 0, 10)
    out = cmd(s, "run /disk/bin/pamtest acct-rhost pamtime blocked 127.0.0.1 console",
              b"PAMTEST-RESULT", 300)
    transcript += out
    expect(out, b"PAMTEST-ACCT rc=6", 0, 10)
    print(f"  {tag}: PASS pam_access/pam_time read real policy", flush=True)

    # Missing result: session modules grant a real supplementary group and
    # create the home directory.  The guest shell is root, so the module's
    # privileged paths are live.
    out = cmd(s, "rm -rf /home/newuser", b"ferrum:/# ", 120)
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
    out = cmd(s, "run /disk/bin/pamtest session-modules pamgroup ferrum",
              b"PAMTEST-RESULT", 600)
    transcript += out
    expect(out, b"PAMTEST-SESSION-OPEN rc=0", 0, 10)
    expect(out, b"PAMTEST-ENV PAM_GROUP_ADDED=25,29", 0, 10)
    print(f"  {tag}: PASS pam_group/pam_mkhomedir real effects", flush=True)

    # A known-failed login must take at least the configured fail delay.
    out = cmd(s, "run /disk/bin/pamtest bad pamdelay ferrum wrong",
              b"PAMTEST-RESULT", 600)
    transcript += out
    expect(out, b"PAMTEST-AUTH-DENIED code=7", 0, 10)
    print(f"  {tag}: PASS pam_faildelay failed-auth path", flush=True)

    # Held PAM session: logind count=1, PAM environment and honest keyring
    # markers reach the application, then close and require count=0.
    out = cmd(s, "rm /tmp/pam-release 2>/dev/null", b"ferrum:/# ", 60)
    transcript += out
    out = cmd(s, "spawn /disk/bin/pamtest session-hold gdm-password ferrum ferrum",
              b"PAMTEST-HOLD-READY", 1800)
    transcript += out
    expect(out, b"PAMTEST-SESSION-OPEN rc=0", 0, 10)
    expect(out, b"PAMTEST-ENV XDG_SESSION_ID=", 0, 10)
    expect(out, b"PAMTEST-ENV XDG_SESSION_PATH=/org/freedesktop/login1/session/", 0, 10)
    expect(out, b"PAMTEST-ENV FERRUM_PAM_ENV=1", 0, 10)
    expect(out, b"PAMTEST-ENV PAM_KEYINIT=unavailable", 0, 10)
    expect(out, b"PAMTEST-ENV PAM_GNOME_KEYRING=unavailable", 0, 10)
    # limits.d/10-nofile.conf overrides limits.conf (lexical order).
    expect(out, b"PAMTEST-ENV PAM_LIMITS_NOFILE=2048", 0, 10)
    expect(out, b"PAMTEST-ENV PAM_LIMITS_NOFILE_HARD=8192", 0, 10)
    expect(out, b"PAMTEST-ENV PAM_UMASK=0022", 0, 10)
    expect(out, b"PAMTEST-UMASK mode=644", 0, 10)
    out = cmd(s, "run /bin/loginctl --address /run/dbus/system_bus_socket list-sessions",
              b"LOGINCTL-SESSIONS count=1", 120)
    transcript += out
    if b"uid=1000" not in out:
        fail(f"{tag}: logind session has no uid=1000: {out[-3000:]!r}")
    m = re.search(rb"SESSION id=(\S+) uid=1000", out)
    if not m:
        fail(f"{tag}: logind session row shape: {out[-3000:]!r}")
    sid = m.group(1).decode()
    out = cmd(s, f"run /bin/loginctl --address /run/dbus/system_bus_socket session-status {sid}",
              b"LOGINCTL-SESSION", 120)
    transcript += out
    expect(out, b"service=gdm-password", 0, 10)
    expect(out, b"state=active", 0, 10)
    hold = len(s.serial.all)
    s.send("touch /tmp/pam-release")
    expect(s, b"PAMTEST-HOLD-RELEASED", hold, 300)
    expect(s, b"PAMTEST-RESULT PASS", hold, 300)
    out = cmd(s, "run /bin/loginctl --address /run/dbus/system_bus_socket list-sessions",
              b"LOGINCTL-SESSIONS count=0", 120)
    transcript += out
    print(f"  {tag}: PASS held logind session, PAM env, clean close", flush=True)

    # Password change: policy rejects a weak token, a strong token is written
    # through pam_unix/Argon2id, the old one stops working, and change-back
    # restores the image fixture.
    out = cmd(s, "run /disk/bin/pamtest chauthtok gdm-password ferrum ferrum abc",
              b"PAMTEST-RESULT", 1800)
    transcript += out
    expect(out, b"PAMTEST-CHAUTHTOK rc=20", 0, 10)
    out = cmd(s, "run /disk/bin/pamtest chauthtok gdm-password ferrum ferrum newpass9",
              b"PAMTEST-RESULT", 1800)
    transcript += out
    expect(out, b"PAMTEST-CHAUTHTOK-OK user=ferrum", 0, 10)
    out = cmd(s, "run /disk/bin/pamtest auth gdm-password ferrum newpass9",
              b"PAMTEST-RESULT", 1200)
    transcript += out
    expect(out, b"PAMTEST-AUTH-OK", 0, 10)
    out = cmd(s, "run /disk/bin/pamtest bad gdm-password ferrum ferrum",
              b"PAMTEST-RESULT", 1200)
    transcript += out
    expect(out, b"PAMTEST-AUTH-DENIED code=7", 0, 10)
    out = cmd(s, "run /disk/bin/pamtest chauthtok gdm-password ferrum newpass9 oldpass9",
              b"PAMTEST-RESULT", 1800)
    transcript += out
    expect(out, b"PAMTEST-CHAUTHTOK-OK", 0, 10)
    out = cmd(s, "run /disk/bin/pamtest auth gdm-password ferrum oldpass9",
              b"PAMTEST-RESULT", 1200)
    transcript += out
    expect(out, b"PAMTEST-AUTH-OK", 0, 10)
    print(f"  {tag}: PASS password change/reject/change-back", flush=True)

    # ---- the real login tools go through the same PAM policy -----------
    # `su` and `passwd` are static images; they spawn /bin/pam-auth, so these
    # assertions are about the shipped binaries, not about /bin/pamtest.
    out = cmd(s, "run /bin/su absentuser", b"ferrum:/# ", 120)
    transcript += out
    expect(out, b"su: unknown user", 0, 10)
    # A weak token must be refused by /etc/pam.d/passwd (pam_pwquality).
    # `passwd` prompts on the console, so drive the two prompts explicitly:
    # as root it asks only for the new token twice.
    start = len(s.serial.all)
    s.send("run /disk/bin/passwd ferrum")
    expect(s, b"New password:", start, 600)
    # The console is in no-echo mode here; a burst can outrun the UART FIFO,
    # so pace the token and then send the newline separately.
    s.send("abc", pace=0.05)
    expect(s, b"Retype new password:", start, 600)
    s.send("abc", pace=0.05)
    expect(s, b"ferrum:/# ", start, 600)
    out = all_text(s)[start:]
    transcript += out
    expect(out, b"passwd: Authentication token error", 0, 10)
    expect(out, b"Password quality check failed", 0, 10)
    # The account is unchanged: the old token still authenticates.
    out = cmd(s, "run /disk/bin/pamtest auth gdm-password ferrum ferrum",
              b"PAMTEST-RESULT", 900)
    transcript += out
    expect(out, b"PAMTEST-AUTH-OK", 0, 10)
    print(f"  {tag}: PASS real su/passwd use the PAM stack", flush=True)


def dm_phase(s, tag: str, transcript: bytearray) -> None:
    """Real display manager: wrong password, env into session, logout."""
    out = cmd(s, "spawn /disk/bin/dm", b"GREETER-READY", 1200)
    transcript += out
    expect(out, b"DM-READY", 0, 10)
    expect(out, b"DM-LOGIND-READY", 0, 10)
    expect(out, b"WAYLAND-READY", 0, 10)
    expect(out, b"GREETER-SESSION-ENTRY id=ferrum", 0, 60)
    expect(s, b"WAYLAND-INPUT keyboard-focus", 0, 120)
    expect(s, b"GREETER-SESSION-LIST", 0, 60)
    print(f"  {tag}: greeter ready", flush=True)
    time.sleep(1.5)

    start = len(s.serial.all)
    u = greeter_rect(s, b"USERNAME")
    p = greeter_rect(s, b"PASSWORD")
    click(s, u[0] + u[2] // 2, u[1] + u[3] // 2)
    type_text(s, "ferrum")
    click(s, p[0] + p[2] // 2, p[1] + p[3] // 2)
    type_text(s, "wrong")
    key(s, "ret", 0.3)
    expect(s, b"GREETER-SUBMIT user=ferrum", start, 120)
    expect(s, b"DM-AUTH-FAIL", start, 1200)
    expect(s, b"GREETER-FAIL code=7", start, 120)
    print(f"  {tag}: PASS DM wrong password rejected", flush=True)
    # The greeter is restarted on failure; wait for the fresh card before
    # typing again, then use the published field rectangles instead of
    # assuming which field kept focus.
    restart = len(s.serial.all)
    # The greeter is respawned after a failed attempt.  Wait for the fresh
    # process to announce GREETER-READY and take keyboard focus before typing;
    # the field rectangles are stable across the restart.
    expect(s, b"GREETER-READY", restart, 600)
    expect(s, b"WAYLAND-INPUT keyboard-focus", restart, 300)
    u = greeter_rect(s, b"USERNAME", 300)
    p = greeter_rect(s, b"PASSWORD", 60)
    time.sleep(1.5)

    start = len(s.serial.all)
    click(s, u[0] + u[2] // 2, u[1] + u[3] // 2)
    type_text(s, "ferrum")
    click(s, p[0] + p[2] // 2, p[1] + p[3] // 2)
    type_text(s, "oldpass9")
    key(s, "ret", 0.3)
    expect(s, b"DM-AUTH-OK user=ferrum uid=1000", start, 1200)
    expect(s, b"DM-SESSION-START user=ferrum uid=1000 session=ferrum", start, 180)
    expect(s, b"DM-LOGIND-SESSION", start, 180)
    # PAM environment from pam_env reaches dm and then the real session
    # launcher (ferrum-session prints what it actually received).
    expect(s, b"DM-SESSION-PAM-ENV FERRUM_PAM_ENV=1", start, 180)
    expect(s, b"FERRUM-SESSION-PAM-ENV FERRUM_PAM_ENV=1", start, 180)
    expect(s, b"FERRUM-SESSION-PAM-ENV PAM_KEYINIT=unavailable", start, 180)
    expect(s, b"DESKTOP-READY", start, 1800)
    transcript += all_text(s)[start:]
    print(f"  {tag}: PASS DM login, PAM env reached session", flush=True)

    time.sleep(1.5)
    out = cmd(s, "run /bin/loginctl --address /run/dbus/system_bus_socket list-sessions",
              b"LOGINCTL-SESSIONS count=1", 180)
    transcript += out
    if b"uid=1000" not in out:
        fail(f"{tag}: DM logind session has no uid=1000: {out[-3000:]!r}")
    print(f"  {tag}: PASS logind sees the DM session", flush=True)

    end = len(s.serial.all)
    combo(s, ["meta_l"], "q")
    expect(s, b"DM-SESSION-END", end, 600)
    expect(s, b"DM-GREETER-RESTART", end, 180)
    expect(s, b"GREETER-READY", end, 900)
    expect(s, b"DM-AUTH-RELEASE", end, 180)
    transcript += all_text(s)[end:]
    time.sleep(1.0)
    out = cmd(s, "run /bin/loginctl --address /run/dbus/system_bus_socket list-sessions",
              b"LOGINCTL-SESSIONS count=0", 180)
    transcript += out
    print(f"  {tag}: PASS DM logout released PAM/logind session", flush=True)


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
        c_client_phase(s, tag, transcript)
        dm_phase(s, tag, transcript)
        text = all_text(s)
        for bad in (b"NATIVEDYN-FAIL", b"kernel panic", b"Kernel panic",
                    b"PANIC", b"PAMTEST-BAD-FAIL", b"DM-SESSION-CRASH"):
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
    ap.add_argument("--mode", choices=("bios", "uefi", "both"), default="both")
    ap.add_argument("--keep", action="store_true")
    args = ap.parse_args()

    abi = subprocess.run([sys.executable, os.path.join(ROOT, "tests", "pam", "abi_check.py")],
                         capture_output=True, text=True)
    print(abi.stdout.strip(), flush=True)
    if abi.returncode != 0:
        print(abi.stderr, file=sys.stderr)
        return 1

    modes = ["bios", "uefi"] if args.mode == "both" else [args.mode]
    work = tempfile.mkdtemp(prefix="ferrum-pam-session-")
    failures = 0
    try:
        for mode in modes:
            ok, why, transcript = run_one(mode, work, args.keep)
            log = os.path.join(BUILD, f"pam-session-{mode}.log")
            with open(log, "wb") as f:
                f.write(transcript)
            if ok:
                print(f"PASS {mode}: real C client + real DM + logind + password change ({log})")
            else:
                failures += 1
                print(f"FAIL {why}")
                print(transcript[-10000:].decode("utf-8", "replace"))
    finally:
        shutil.rmtree(work, ignore_errors=True)
    if failures:
        print(f"PAM-SESSION: FAIL ({failures}/{len(modes)} firmware targets)")
        return 1
    print(f"PAM-SESSION: PASS ({len(modes)} firmware target(s): ABI, C client, DM, logind, password change)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
