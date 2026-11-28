#!/usr/bin/env python3
"""FerrumOS libpam gate: real PAM client, real modules, real shadow change.

The guest image is a disposable copy of build/ferrum-bios.img with:

  * /disk/lib/libpam.so.0 and the six native module DSOs;
  * /disk/bin/pamtest, a dynamically linked C client that calls pam_start,
    pam_authenticate, pam_acct_mgmt, pam_setcred, pam_open_session,
    pam_close_session, pam_chauthtok, items and the conversation function;
  * /disk/etc/pam.d/{pamtest,pamdeny,pampermit,pamnologin,ferrum-dm};
  * /disk/etc/security/limits.conf and /disk/etc/environment.

The test proves:

  1. a good password authenticates through pam_unix (shadow/Argon2id);
  2. a bad password is rejected with PAM_AUTH_ERR and pam_strerror text;
  3. pam_deny denies and pam_permit allows;
  4. pam_chauthtok verifies the old token, hashes a new Argon2id token,
     writes /disk/etc/shadow, and the new password works while the old one
     no longer does; the test changes it back;
  5. pam_open_session runs pam_limits and pam_env and exposes their values;
  6. pam_nologin denies a non-root target account while /disk/etc/nologin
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
    need = [os.path.join(PAM, n) for n in (
        "libpam.so.0", "libpam_unix.so", "libpam_permit.so", "libpam_deny.so",
        "libpam_limits.so", "libpam_env.so", "libpam_nologin.so", "pamtest",
    )]
    for p in need:
        if not os.path.exists(p):
            raise Fail(f"missing {p}; run make test-pam")
    image = os.path.join(work, "pam.img")
    shutil.copyfile(BIOS, image)
    files = []
    for p in need:
        name = os.path.basename(p)
        files.append((p, "/lib/" + name if name != "pamtest" else "/bin/pamtest"))
    for name in ("pamtest", "pamdeny", "pampermit", "pamnologin", "ferrum-dm"):
        files.append((os.path.join(ROOT, "tests", "pam", "pam.d", name),
                      "/etc/pam.d/" + name))
    files.append((os.path.join(ROOT, "tests", "pam", "limits.conf"),
                  "/etc/security/limits.conf"))
    files.append((os.path.join(ROOT, "tests", "pam", "environment"),
                  "/etc/environment"))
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

        out = cmd("run /disk/bin/pamtest auth pamtest ferrum ferrum",
                  b"PAMTEST-RESULT", 900)
        expect(out, b"PAMTEST-AUTH-OK user=ferrum service=pamtest", "good auth")
        expect(out, b"PAMTEST-RESULT PASS", "good auth result")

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

        out = cmd("run /disk/bin/pamtest session pamtest ferrum ferrum",
                  b"PAMTEST-RESULT", 900)
        expect(out, b"PAMTEST-SESSION-OPEN rc=0", "session open")
        expect(out, b"PAMTEST-ENV LANG=C.UTF-8", "pam_env LANG")
        expect(out, b"PAMTEST-ENV PAM_LIMITS_NOFILE=1024", "pam_limits soft")
        expect(out, b"PAMTEST-ENV PAM_LIMITS_NOFILE_HARD=4096", "pam_limits hard")
        expect(out, b"PAMTEST-ENV PAM_LIMITS_ENFORCE=0", "limits honesty")
        expect(out, b"PAMTEST-SESSION-CLOSE rc=0", "session close")
        expect(out, b"PAMTEST-RESULT PASS", "session result")

        out = cmd("run /disk/bin/pamtest chauthtok pamtest ferrum ferrum newpass",
                  b"PAMTEST-RESULT", 1200)
        expect(out, b"PAMTEST-CHAUTHTOK-OK user=ferrum", "chauthtok")
        expect(out, b"PAMTEST-RESULT PASS", "chauthtok result")

        out = cmd("run /disk/bin/pamtest auth pamtest ferrum newpass",
                  b"PAMTEST-RESULT", 900)
        expect(out, b"PAMTEST-AUTH-OK", "new password auth")
        expect(out, b"PAMTEST-RESULT PASS", "new password result")

        out = cmd("run /disk/bin/pamtest bad pamtest ferrum ferrum",
                  b"PAMTEST-RESULT", 900)
        expect(out, b"PAMTEST-AUTH-DENIED code=7", "old password rejected")
        expect(out, b"PAMTEST-RESULT PASS", "old password result")

        out = cmd("run /disk/bin/pamtest chauthtok pamtest ferrum newpass ferrum",
                  b"PAMTEST-RESULT", 1200)
        expect(out, b"PAMTEST-CHAUTHTOK-OK", "change back")
        expect(out, b"PAMTEST-RESULT PASS", "change back result")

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
        print(f"PAM: PASS (libpam.so.0 + 6 modules + real C client; {LOG})")
        return 0
    finally:
        shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
