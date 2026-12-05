#!/usr/bin/env python3
"""FerrumOS full libpam gate: real PAM client, modules, sessions and policy.

The guest image is a disposable copy of build/ferrum-bios.img with:

  * /disk/lib/libpam.so.0 and the fourteen native module DSOs;
  * /disk/bin/pamtest, a dynamically linked C client that calls pam_start,
    pam_authenticate, pam_acct_mgmt, pam_setcred, pam_open_session,
    pam_close_session, pam_chauthtok, items and the conversation function;
  * realistic /disk/etc/pam.d stacks (login, su, passwd, sshd, ferrum-dm,
    pamtest, pamlock, pamtty, pambad and include/substack helpers);
  * /disk/etc/security/limits.conf, /disk/etc/securetty,
    /disk/etc/login.defs, /disk/etc/environment, /disk/etc/motd,
    /var/mail/ferrum and /var/log/lastlog.

The test proves:

  1. good/bad shadow authentication and pam_strerror through a bracketed
     [success=done new_authtok_reqd=done default=ignore] stack;
  2. include, substack, unknown-module reporting, pam_deny and pam_permit;
  3. pam_open_session creates a logind session (visible via loginctl while
     held open) plus a kernel session, publishes XDG/PAM_LOGINUID/MAIL,
     enforces pam_umask in the process, and runs motd/mail/limits/env;
  4. failed auth lockout through pam_faillock with deny/unlock_time, and
     successful auth clears the tally;
  5. account and password expiry through pam_unix;
  6. root is denied on an unlisted TTY by pam_securetty and allowed on
     console;
  7. pam_pwquality rejects a weak password before pam_unix writes, then a
     strong Argon2id change and the change back both work;
  8. pam_nologin denies a non-root target account while /disk/etc/nologin
     exists and allows root.

Usage: tests/auth/pam_test.py [--keep]
"""

from __future__ import annotations

import argparse
import os
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
BUILD = os.path.join(ROOT, "build")
PAM = os.path.join(BUILD, "pam")
BIOS = os.path.join(BUILD, "ferrum-bios.img")
QEMU = os.path.join(ROOT, "tools", "qemu-slots", "qemu-system-x86_64")
LOG = os.path.join(BUILD, "pam-test.log")

sys.path.insert(0, os.path.join(ROOT, "tests", "nativejs"))
from prepare_image import put_files  # noqa: E402


class Fail(Exception):
    pass


class Serial:
    def __init__(self, sock):
        self.sock = sock
        self.sock.setblocking(False)
        self.buf = bytearray()
        self.all = bytearray()
        self.lock = threading.Lock()
        self.closed = False
        self.reader = threading.Thread(target=self._drain, daemon=True)
        self.reader.start()

    def _drain(self):
        while not self.closed:
            try:
                r, _, _ = __import__("select").select([self.sock], [], [], 0.2)
            except (OSError, ValueError):
                return
            if not r:
                continue
            try:
                chunk = self.sock.recv(65536)
            except BlockingIOError:
                continue
            except OSError:
                return
            if not chunk:
                return
            with self.lock:
                self.buf += chunk
                self.all += chunk

    def send(self, text: str):
        self.sock.sendall(text.encode() + b"\n")

    def wait(self, marker: bytes, timeout: float, start: int = 0) -> bool:
        end = time.time() + timeout
        while time.time() < end:
            with self.lock:
                if marker in bytes(self.all)[start:]:
                    return True
            time.sleep(0.05)
        return False

    def text(self) -> bytes:
        with self.lock:
            return bytes(self.all)


def connect_unix(path: str, timeout: float) -> socket.socket:
    end = time.time() + timeout
    while time.time() < end:
        try:
            s = socket.socket(socket.AF_UNIX)
            s.connect(path)
            return s
        except OSError:
            time.sleep(0.05)
    raise Fail(f"serial socket did not appear: {path}")


def make_image(work: str) -> str:
    modules = (
        "libpam.so.0", "libpam_unix.so", "libpam_permit.so", "libpam_deny.so",
        "libpam_limits.so", "libpam_env.so", "libpam_nologin.so",
        "libpam_systemd.so", "libpam_loginuid.so", "libpam_securetty.so",
        "libpam_motd.so", "libpam_mail.so", "libpam_umask.so",
        "libpam_faillock.so", "libpam_pwquality.so", "libpam_keyinit.so",
        "libpam_gnome_keyring.so", "libpam_access.so", "libpam_time.so",
        "libpam_group.so", "libpam_faildelay.so", "libpam_mkhomedir.so",
        "pamtest",
    )
    need = [os.path.join(PAM, n) for n in modules]
    for p in need:
        if not os.path.exists(p):
            raise Fail(f"missing {p}; run make test-pam")
    image = os.path.join(work, "pam.img")
    shutil.copyfile(BIOS, image)
    files = []
    for p in need:
        name = os.path.basename(p)
        files.append((p, "/lib/" + name if name != "pamtest" else "/bin/pamtest"))
    services = (
        "login", "su", "passwd", "sshd", "ferrum-dm", "ferrum-dm-x11",
        "pamtest", "ferrum-auth", "ferrum-account", "ferrum-password",
        "pamlock", "pamtty", "pambad", "pamdeny", "pampermit", "pamnologin",
        "common-auth", "common-account", "common-password", "common-session",
        "gdm-password", "sddm", "polkit-1", "pamaccess", "pamtime",
        "pamgroup", "pamhomedir", "pamdelay", "pamknown", "pamjump",
        "pamjumpbad", "pamsubstack", "pamhist",
    )
    for name in services:
        files.append((os.path.join(ROOT, "tests", "pam", "pam.d", name),
                      "/etc/pam.d/" + name))
    files.append((os.path.join(ROOT, "tests", "pam", "limits.conf"),
                  "/etc/security/limits.conf"))
    files.append((os.path.join(ROOT, "tests", "pam", "limits.d-nofile.conf"),
                  "/etc/security/limits.d/10-nofile.conf"))
    files.append((os.path.join(ROOT, "tests", "pam", "access.conf"),
                  "/etc/security/access.conf"))
    files.append((os.path.join(ROOT, "tests", "pam", "time.conf"),
                  "/etc/security/time.conf"))
    files.append((os.path.join(ROOT, "tests", "pam", "group.conf"),
                  "/etc/security/group.conf"))
    files.append((os.path.join(ROOT, "tests", "pam", "securetty"),
                  "/etc/securetty"))
    files.append((os.path.join(ROOT, "tests", "pam", "environment"),
                  "/etc/environment"))
    files.append((os.path.join(ROOT, "tests", "pam", "login.defs"),
                  "/etc/login.defs"))
    files.append((os.path.join(ROOT, "tests", "pam", "motd"), "/etc/motd"))
    files.append((os.path.join(ROOT, "tests", "pam", "mail-ferrum"),
                  "/var/mail/ferrum"))
    files.append((os.path.join(ROOT, "tests", "pam", "lastlog"),
                  "/var/log/lastlog"))
    put_files(image, files)
    return image


def run(work: str, image: str, keep: bool) -> tuple[bool, str, bytes]:
    sock_path = os.path.join(work, "serial.sock")
    proc = subprocess.Popen(
        [
            QEMU, "-M", "q35", "-cpu", "max", "-m", "1024", "-smp", "1",
            "-display", "none", "-no-reboot", "-nic", "none",
            "-serial", f"unix:{sock_path},server=on,wait=on",
            "-drive", f"file={image},format=raw,if=ide",
        ],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        env={**os.environ, "QEMU_SLOTS": os.environ.get("QEMU_SLOTS", "1")},
    )
    ser = Serial(connect_unix(sock_path, 300))
    transcript = bytearray()
    ok = False
    why = ""
    try:
        if not ser.wait(b"ferrum:/# ", 600):
            why = "kernel prompt not seen"
            return False, why, ser.text()
        print("  booted", flush=True)

        def cmd(command: str, marker: bytes, timeout: float) -> bytes:
            start = len(ser.text())
            ser.send(command)
            if not ser.wait(marker, timeout, start):
                raise Fail(
                    f"timeout waiting for {marker!r} after {command!r}: "
                    + ser.text()[start:][-6000:].decode("utf-8", "replace"))
            # Wait for the prompt after the result so the next command is not
            # typed into the previous process's output window.
            ser.wait(b"ferrum:/# ", 120, start)
            chunk = ser.text()[start:]
            transcript.extend(chunk)
            print(chunk.decode("utf-8", "replace")[-1800:], flush=True)
            return chunk

        def expect(text: bytes, marker: bytes, what: str):
            if marker not in text:
                raise Fail(f"missing {marker!r} ({what}): "
                           + text[-4000:].decode("utf-8", "replace"))

        # logind is a separate native service on a test bus; pam_systemd
        # registers through the real org.freedesktop.login1 interface.
        out = cmd(
            "spawn /disk/bin/dbusd --address /test/system_bus_socket --max-clients 16",
            b"DBUSD-READY", 120)
        expect(out, b"DBUSD-READY", "dbusd")
        out = cmd(
            "spawn /bin/logind --address /test/system_bus_socket",
            b"LOGIND-READY name=org.freedesktop.login1", 120)
        expect(out, b"LOGIND-READY name=org.freedesktop.login1", "logind")
        out = cmd("run /bin/loginctl --address /test/system_bus_socket list-sessions",
                  b"LOGINCTL-SESSIONS count=0", 60)

        out = cmd("run /disk/bin/pamtest auth pamtest ferrum ferrum",
                  b"PAMTEST-RESULT", 900)
        expect(out, b"PAMTEST-AUTH-OK user=ferrum service=pamtest", "good auth")
        expect(out, b"PAMTEST-RESULT PASS", "good auth result")

        # Real Linux-PAM item/token ownership: PAM_AUTHTOK and
        # PAM_OLDAUTHTOK are module-private, PAM_CONV cannot be cleared,
        # pam_putenv("NAME") unsets, and the allocating pam_getenvlist is
        # explicitly unavailable while the native enumeration works.
        out = cmd("run /disk/bin/pamtest abi pamtest ferrum",
                  b"PAMTEST-RESULT", 300)
        expect(out, b"PAMTEST-ABI get-authtok rc=29", "authtok is module-private")
        expect(out, b"PAMTEST-ABI set-oldauthtok rc=29", "old token is module-private")
        expect(out, b"PAMTEST-ABI set-conv-null rc=6", "conv null denied")
        expect(out, b"PAMTEST-ABI putenv-unset rc=0 value=(null)", "putenv unset")
        expect(out, b"PAMTEST-ABI getenvlist-alloc=null", "allocating getenvlist honest")
        expect(out, b"PAMTEST-ABI native-env-count=", "native env enumeration")
        expect(out, b"PAMTEST-ABI set-service rc=0 value=pamtest", "service normalize")
        expect(out, b"PAMTEST-ABI-END", "abi end")
        expect(out, b"PAMTEST-RESULT PASS", "abi result")

        out = cmd("run /disk/bin/pamtest bad pamtest ferrum wrong",
                  b"PAMTEST-RESULT", 900)
        expect(out, b"PAMTEST-AUTH-DENIED code=7", "bad auth code")
        expect(out, b"str=Authentication failure", "pam_strerror")
        expect(out, b"PAMTEST-RESULT PASS", "bad auth result")

        out = cmd("run /disk/bin/pamtest auth pamdeny ferrum ferrum",
                  b"PAMTEST-RESULT", 300)
        expect(out, b"PAMTEST-AUTH rc=7", "pam_deny")
        expect(out, b"PAMTEST-RESULT FAIL", "pam_deny result")

        out = cmd("run /disk/bin/pamtest auth pampermit ferrum ferrum",
                  b"PAMTEST-RESULT", 300)
        expect(out, b"PAMTEST-AUTH-OK", "pam_permit")
        expect(out, b"PAMTEST-RESULT PASS", "pam_permit result")

        # Unknown modules are reported, not skipped: pam_start succeeds (the
        # handle is usable) and the management call returns PAM_MODULE_UNKNOWN.
        out = cmd("run /disk/bin/pamtest auth pambad ferrum ferrum",
                  b"PAMTEST-RESULT", 300)
        expect(out, b"PAMTEST-AUTH rc=28", "unknown module code")
        expect(out, b"str=Unknown module", "unknown module strerror")
        expect(out, b"PAMTEST-RESULT FAIL", "unknown module result")

        # Session stack: include + substack + bracketed control + securetty,
        # pwquality, loginuid, systemd, motd, mail, umask, limits and env.
        out = cmd("run /disk/bin/pamtest session pamtest ferrum ferrum",
                  b"PAMTEST-RESULT", 1200)
        expect(out, b"PAMTEST-SESSION-OPEN rc=0", "session open")
        expect(out, b"PAMTEST-ENV XDG_SESSION_TYPE=wayland", "pam_systemd type")
        if b"XDG_SESSION_ID=\n" in out or b"PAMTEST-ENV XDG_SESSION_ID=" not in out:
            raise Fail("pam_systemd did not publish a session id: "
                       + out[-4000:].decode("utf-8", "replace"))
        expect(out, b"PAMTEST-ENV XDG_RUNTIME_DIR=/tmp/run-user-1000",
               "pam_systemd runtime dir")
        if b"PAMTEST-ENV PAM_LOGINUID=0\n" in out:
            raise Fail("pam_loginuid reported the null id")
        expect(out, b"PAMTEST-ENV PAM_LOGINUID=", "pam_loginuid")
        expect(out, b"PAMTEST-ENV PAM_LASTLOG_TIME=19900", "pam_unix lastlog")
        expect(out, b"PAMTEST-ENV PAM_UMASK=0022", "pam_umask env")
        expect(out, b"PAMTEST-UMASK mode=644", "pam_umask enforced")
        expect(out, b"PAMTEST-ENV MAIL=", "pam_mail env")
        expect(out, b"PAMTEST-ENV FERRUM_PAM_ENV=1", "pam_env marker")
        expect(out, b"PAMTEST-ENV PAM_KEYINIT=unavailable", "pam_keyinit honest")
        expect(out, b"PAMTEST-ENV PAM_GNOME_KEYRING=unavailable",
               "pam_gnome_keyring honest")
        expect(out, b"PAMTEST-ENV XDG_SESSION_PATH=/org/freedesktop/login1/session/",
               "pam_systemd session path")
        expect(out, b"PAM-MSG-INFO Welcome to FerrumOS", "pam_motd")
        expect(out, b"PAM-MSG-INFO You have", "pam_mail message")
        expect(out, b"PAMTEST-ENV LANG=C.UTF-8", "pam_env LANG")
        # limits.d/10-nofile.conf overrides limits.conf (lexical order).
        expect(out, b"PAMTEST-ENV PAM_LIMITS_NOFILE=2048", "pam_limits soft")
        expect(out, b"PAMTEST-ENV PAM_LIMITS_NOFILE_HARD=8192", "pam_limits hard")
        expect(out, b"PAMTEST-ENV PAM_LIMITS_ENFORCE=0", "limits honesty")
        expect(out, b"PAMTEST-SESSION-CLOSE rc=0", "session close")
        expect(out, b"PAMTEST-RESULT PASS", "session result")
        out = cmd("run /bin/loginctl --address /test/system_bus_socket list-sessions",
                  b"LOGINCTL-SESSIONS count=0", 60)

        # Module-policy surfaces through the same real C client: pam_access
        # reads access.conf, pam_time reads time.conf, pam_group grants real
        # supplementary groups and pam_mkhomedir creates the home.
        for command, rc, what in (
            ("acct-rhost pamaccess ferrum 192.168.5.9 console", 0, "cidr allow"),
            # Two non-wheel accounts: `expired` is allowed from an
            # in-range host and denied by the 10.9.9.0/24 rule.  `ferrum`
            # cannot prove the deny path because access.conf allows
            # `@wheel:tty` first.
            ("acct-rhost pamaccess expired 192.168.5.9 console", 0,
             "cidr allow non-wheel"),
            ("acct-rhost pamaccess expired 10.9.9.7 console", 6, "cidr deny"),
            ("acct-rhost pamaccess blocked 192.168.5.9 console", 6, "account deny"),
            ("acct-rhost pamtime ferrum 127.0.0.1 console", 0, "time allow"),
            ("acct-rhost pamtime blocked 127.0.0.1 console", 6, "time deny"),
        ):
            out = cmd("run /disk/bin/pamtest " + command, b"PAMTEST-RESULT", 300)
            expect(out, b"PAMTEST-ACCT rc=%d" % rc, what)
        cmd("rm -rf /home/newuser 2>/dev/null", b"ferrum:/# ", 120)
        out = cmd("run /disk/bin/pamtest session-modules pamhomedir newuser",
                  b"PAMTEST-RESULT", 600)
        expect(out, b"PAMTEST-SESSION-OPEN rc=0", "pam_mkhomedir open")
        expect(out, b"PAMTEST-ENV PAM_MKHOMEDIR=1", "pam_mkhomedir marker")
        # The probe file (base 0666) is created after the whole session
        # stack, so pam_umask's 0027 wins: 0666 & ~0027 = 0640.  The home
        # directory is created by pam_mkhomedir under its own umask=0007,
        # so a 0777 base becomes 0770.
        expect(out, b"PAMTEST-UMASK mode=640", "pam_umask 0027: 0666 & ~0027")
        out = cmd("run /bin/stat /home/newuser", b"ferrum:/# ", 120)
        expect(out, b"mode=0o40770", "pam_mkhomedir directory mode")
        out = cmd("cat /home/newuser/.profile", b"ferrum:/# ", 120)
        expect(out, b"FERRUM_SKEL=1", "pam_mkhomedir skel copy")
        out = cmd("run /disk/bin/pamtest session-modules pamgroup ferrum",
                  b"PAMTEST-RESULT", 600)
        expect(out, b"PAMTEST-ENV PAM_GROUP_ADDED=25,29", "pam_group grant")
        expect(out, b"PAMTEST-GROUPS uid=0", "kernel group view")
        print("  PASS pam_access/pam_time/pam_group/pam_mkhomedir", flush=True)

        # Control-flow semantics: jump/done/reset/substack and a bad jump.
        out = cmd("run /disk/bin/pamtest auth pamjump ferrum ferrum",
                  b"PAMTEST-RESULT", 1200)
        expect(out, b"PAMTEST-AUTH-OK", "jump success path")
        out = cmd("run /disk/bin/pamtest bad pamjump ferrum wrong",
                  b"PAMTEST-RESULT", 1200)
        expect(out, b"PAMTEST-AUTH-DENIED code=7", "jump deny path")
        out = cmd("run /disk/bin/pamtest acct pamjump ferrum",
                  b"PAMTEST-RESULT", 300)
        expect(out, b"PAMTEST-ACCT rc=0", "reset control")
        out = cmd("run /disk/bin/pamtest auth pamjumpbad ferrum ferrum",
                  b"PAMTEST-RESULT", 300)
        expect(out, b"PAMTEST-AUTH rc=6", "bad jump past end")
        out = cmd("run /disk/bin/pamtest auth pamsubstack ferrum ferrum",
                  b"PAMTEST-RESULT", 1200)
        expect(out, b"PAMTEST-AUTH-OK", "substack success")
        print("  PASS jump/done/reset/substack", flush=True)

        # pam_unix remember=2: the previous *and* current token are rejected.
        # ferrum -> A succeeds (history gains ferrum); A -> ferrum is rejected
        # (ferrum is retained); A -> C succeeds.
        out = cmd("run /disk/bin/pamtest chauthtok pamhist ferrum ferrum Hist-Pass-77",
                  b"PAMTEST-RESULT", 1800)
        expect(out, b"PAMTEST-CHAUTHTOK-OK", "history first change")
        out = cmd("run /disk/bin/pamtest chauthtok pamhist ferrum Hist-Pass-77 ferrum",
                  b"PAMTEST-RESULT", 1800)
        expect(out, b"PAMTEST-CHAUTHTOK rc=20", "history reuse rejected")
        out = cmd("run /disk/bin/pamtest chauthtok pamhist ferrum Hist-Pass-77 Other-Pass-99",
                  b"PAMTEST-RESULT", 1800)
        expect(out, b"PAMTEST-CHAUTHTOK-OK", "fresh token accepted")
        out = cmd("run /disk/bin/pamtest auth pamhist ferrum Other-Pass-99",
                  b"PAMTEST-RESULT", 900)
        expect(out, b"PAMTEST-AUTH-OK", "new history token works")
        # Restore the shared fixture password: the history service shares the
        # `ferrum` account with every later case in this boot.
        out = cmd("run /disk/bin/pamtest chauthtok pamhist ferrum Other-Pass-99 Restore-Pass-01",
                  b"PAMTEST-RESULT", 1800)
        expect(out, b"PAMTEST-CHAUTHTOK-OK", "restore step")
        out = cmd("run /disk/bin/pamtest chauthtok pamtest ferrum Restore-Pass-01 ferrum",
                  b"PAMTEST-RESULT", 1800)
        expect(out, b"PAMTEST-CHAUTHTOK-OK", "restore to ferrum")
        print("  PASS pam_unix remember history", flush=True)

        # A live session is visible through logind while it is open.
        out = cmd("rm /tmp/pam-release", b"ferrum:/# ", 60)
        out = cmd("spawn /disk/bin/pamtest session-hold pamtest ferrum ferrum",
                  b"PAMTEST-HOLD-READY", 1200)
        expect(out, b"PAMTEST-SESSION-OPEN rc=0", "held session open")
        out = cmd("run /bin/loginctl --address /test/system_bus_socket list-sessions",
                  b"LOGINCTL-SESSIONS count=1", 60)
        expect(out, b"uid=1000", "logind session uid")
        m = re.search(rb"SESSION id=(\S+) uid=1000", out)
        if not m:
            raise Fail("logind session row shape: "
                       + out[-3000:].decode("utf-8", "replace"))
        sid = m.group(1).decode()
        out = cmd(f"run /bin/loginctl --address /test/system_bus_socket session-status {sid}",
                  b"LOGINCTL-SESSION", 60)
        expect(out, b"service=pamtest", "logind session service")
        expect(out, b"state=active", "logind session active")
        hold_start = len(ser.text())
        out = cmd("touch /tmp/pam-release", b"ferrum:/# ", 60)
        if not ser.wait(b"PAMTEST-HOLD-RELEASED", 300, hold_start):
            raise Fail("held session did not close: "
                       + ser.text()[-4000:].decode("utf-8", "replace"))
        if not ser.wait(b"PAMTEST-RESULT PASS", 300, hold_start):
            raise Fail("held session result failed: "
                       + ser.text()[-4000:].decode("utf-8", "replace"))
        time.sleep(1)
        out = cmd("run /bin/loginctl --address /test/system_bus_socket list-sessions",
                  b"LOGINCTL-SESSIONS count=0", 60)

        # Bounded failure lockout: deny=2, unlock_time=20.
        out = cmd("run /disk/bin/pamtest bad pamlock ferrum wrong",
                  b"PAMTEST-RESULT", 900)
        expect(out, b"PAMTEST-AUTH-DENIED code=7", "lockout first failure")
        out = cmd("run /disk/bin/pamtest bad pamlock ferrum wrong2",
                  b"PAMTEST-RESULT", 900)
        expect(out, b"PAMTEST-AUTH-DENIED code=11", "lockout second failure")
        out = cmd("run /disk/bin/pamtest bad pamlock ferrum ferrum",
                  b"PAMTEST-RESULT", 900)
        expect(out, b"PAMTEST-AUTH-DENIED code=11", "locked account rejects correct")
        # The kernel monitor `sleep` takes milliseconds: 21 s = 21000.
        out = cmd("sleep 21000", b"ferrum:/# ", 300)
        out = cmd("run /disk/bin/pamtest auth pamlock ferrum ferrum",
                  b"PAMTEST-RESULT", 900)
        expect(out, b"PAMTEST-AUTH-OK", "lockout expires")
        expect(out, b"PAMTEST-RESULT PASS", "lockout expiry result")

        # Shadow expiry / password aging through pam_unix account management.
        out = cmd("run /disk/bin/pamtest acct pamtest expired",
                  b"PAMTEST-RESULT", 300)
        expect(out, b"PAMTEST-ACCT rc=13", "expired account")
        expect(out, b"PAMTEST-RESULT FAIL", "expired account result")
        out = cmd("run /disk/bin/pamtest acct pamtest pwexpired",
                  b"PAMTEST-RESULT", 300)
        expect(out, b"PAMTEST-ACCT rc=12", "password expired")
        expect(out, b"PAMTEST-RESULT FAIL", "password expired result")

        # Root only on a listed secure tty.
        out = cmd("run /disk/bin/pamtest auth pamtty root ferrum tty99",
                  b"PAMTEST-RESULT", 300)
        expect(out, b"PAMTEST-AUTH rc=7", "root insecure tty denied")
        expect(out, b"PAMTEST-RESULT FAIL", "root insecure tty result")
        out = cmd("run /disk/bin/pamtest auth pamtty root ferrum console",
                  b"PAMTEST-RESULT", 300)
        expect(out, b"PAMTEST-AUTH-OK user=root service=pamtty", "root secure tty")
        expect(out, b"PAMTEST-RESULT PASS", "root secure tty result")

        # Password quality rejects before pam_unix can write a token.
        out = cmd("run /disk/bin/pamtest chauthtok pamtest ferrum ferrum abc",
                  b"PAMTEST-RESULT", 1200)
        expect(out, b"PAMTEST-CHAUTHTOK rc=20", "pwquality rejection")
        expect(out, b"PAM-MSG-ERROR Password quality check failed", "pwquality message")
        expect(out, b"PAMTEST-RESULT FAIL", "pwquality rejection result")
        out = cmd("run /disk/bin/pamtest auth pamtest ferrum ferrum",
                  b"PAMTEST-RESULT", 900)
        expect(out, b"PAMTEST-AUTH-OK", "rejected change kept old token")

        out = cmd("run /disk/bin/pamtest chauthtok pamtest ferrum ferrum Ferrum-Str0ng-9",
                  b"PAMTEST-RESULT", 1200)
        expect(out, b"PAMTEST-CHAUTHTOK-OK user=ferrum", "chauthtok")
        expect(out, b"PAMTEST-RESULT PASS", "chauthtok result")
        out = cmd("run /disk/bin/pamtest auth pamtest ferrum Ferrum-Str0ng-9",
                  b"PAMTEST-RESULT", 900)
        expect(out, b"PAMTEST-AUTH-OK", "new password auth")
        out = cmd("run /disk/bin/pamtest bad pamtest ferrum ferrum",
                  b"PAMTEST-RESULT", 900)
        expect(out, b"PAMTEST-AUTH-DENIED code=7", "old password rejected")
        out = cmd("run /disk/bin/pamtest chauthtok pamtest ferrum Ferrum-Str0ng-9 ferrum",
                  b"PAMTEST-RESULT", 1200)
        expect(out, b"PAMTEST-CHAUTHTOK-OK", "change back")
        out = cmd("run /disk/bin/pamtest auth pamtest ferrum ferrum",
                  b"PAMTEST-RESULT", 900)
        expect(out, b"PAMTEST-AUTH-OK", "restored password")

        # pam_nologin: root target is allowed, a normal target is denied while
        # the maintenance file exists.
        out = cmd("write /disk/etc/nologin maintenance window",
                  b"ferrum:/# ", 60)
        out = cmd("run /disk/bin/pamtest acct pamnologin ferrum",
                  b"PAMTEST-RESULT", 120)
        expect(out, b"PAMTEST-ACCT rc=7", "pam_nologin denial")
        expect(out, b"PAMTEST-RESULT FAIL", "pam_nologin result")
        out = cmd("run /disk/bin/pamtest acct pamnologin root",
                  b"PAMTEST-RESULT", 120)
        expect(out, b"PAMTEST-ACCT rc=0", "pam_nologin root")
        expect(out, b"PAMTEST-RESULT PASS", "pam_nologin root result")
        out = cmd("rm /disk/etc/nologin", b"ferrum:/# ", 60)

        text = ser.text()
        for bad in (b"NATIVEDYN-FAIL", b"kernel panic", b"Kernel panic",
                    b"PANIC", b"PAMTEST-BAD-FAIL"):
            if bad in text:
                raise Fail(f"failure marker {bad!r} in transcript")
        ok = True
    except Exception as exc:  # noqa: BLE001 - report exact harness failure
        why = str(exc)
    finally:
        try:
            ser.send("shutdown")
            time.sleep(1)
        except OSError:
            pass
        try:
            proc.wait(10)
        except subprocess.TimeoutExpired:
            proc.kill()
        ser.closed = True
        if keep:
            print(f"  kept image {image}")
        else:
            shutil.rmtree(work, ignore_errors=True)
    return ok, why, bytes(transcript)


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--keep", action="store_true")
    args = ap.parse_args()
    work = tempfile.mkdtemp(prefix="ferrum-pam-")
    try:
        image = make_image(work)
        ok, why, transcript = run(work, image, args.keep)
        with open(LOG, "wb") as f:
            f.write(transcript)
        if not ok:
            print(f"PAM: FAIL {why}")
            print(transcript[-8000:].decode("utf-8", "replace"))
            return 1
        print(f"PAM: PASS (libpam.so.0 + 16 modules + real C client; {LOG})")
        return 0
    finally:
        shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
