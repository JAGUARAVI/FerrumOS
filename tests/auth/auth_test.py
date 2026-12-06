#!/usr/bin/env python3
"""FerrumOS auth gate: login/su/passwd and native+POSIX prompts on a PTY.

`/bin/authpty` runs `/bin/login ferrum` on a real PTY, authenticates against
the writable `/disk/etc/shadow` Argon2id seed, and then drives the
authenticated native shell.  It checks:

  * the password prompt and a successful login to uid 1000;
  * `USER=evil HOSTNAME=evil` cannot spoof the native `\\u@\\h` prompt;
  * an explicit PS1 still wins;
  * `/bin/hostname` and the native prompt agree on `/etc/hostname`;
  * dash reads `/etc/profile` via ENV and expands `\\u@\\h:\\w\\$`;
  * `/disk/bin/passwd` (04755) checks the old hash and rewrites shadow;
  * `/disk/bin/su root` (04755, native setuid exec) authenticates and reaches
    euid 0 without changing the login principal.

The probe is started with the kernel `spawn` command, not `run`: the
authenticated native prompt itself matches the harness's kernel-prompt regex,
so prompt-driven waiting would return before the probe finished.  This script
owns the serial socket and waits for the explicit AUTHPTY markers instead.

The image is a disposable copy of build/ferrum-{bios,uefi}.img with host dash,
ld-linux and libc injected into /disk/bin for the POSIX prompt leg.  The test
fixture password is documented in tests/auth/seed.rs (`ferrum`).
"""
from __future__ import annotations

import os
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import time

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
BUILD = os.path.join(ROOT, "build")
LOG = os.path.join(BUILD, "auth.log")
OVMF_CODE = "/usr/share/edk2/x64/OVMF_CODE.4m.fd"
OVMF_VARS = "/usr/share/edk2/x64/OVMF_VARS.4m.fd"

sys.path.insert(0, os.path.join(ROOT, "tests", "nativejs"))
from prepare_image import put_files  # noqa: E402

REQUIRED = [
    ("CREDPROBE-OK", "credential/authority probe passed"),
    ("SHADOWPROBE-OK", "shadow/Argon2id guest probe passed"),
    ("AUTHPTY-OK PASSWORD-PROMPT", "login printed Password:"),
    ("AUTHPTY-OK PASSWD-QUALITY", "passwd refused a short token via pam_pwquality"),
    ("AUTHPTY-OK LOGIN-SHELL", "login exec'd the ferrum shell prompt"),
    ("AUTHPTY-OK NATIVE-IDENTITY", "USER/HOSTNAME did not spoof the prompt"),
    ("AUTHPTY-OK PS1-OVERRIDE", "an explicit PS1 still wins"),
    ("AUTHPTY-OK HOSTNAME", "hostname command and prompt agree"),
    ("AUTHPTY-OK LINUX-SETID-EXEC", "Linux AT_SECURE/setuid and nnp suppression"),
    ("AUTHPTY-OK DASH-PROFILE-PROMPT", "dash expands /etc/profile PS1"),
    ("AUTHPTY-OK BUSYBOX-PROFILE-PROMPT", "BusyBox ash expands /etc/profile PS1"),
    ("AUTHPTY-OK PASSWD", "passwd verified old hash and updated shadow"),
    ("AUTHPTY-OK SU-ROOT", "setuid su authenticated and reached uid 0"),
    ("AUTHPTY-RESULT PASS", "probe summary"),
]


def host_components(work: str) -> list[tuple[str, str]]:
    dash = shutil.which("dash") or "/usr/bin/dash"
    ld_so = os.path.realpath("/lib64/ld-linux-x86-64.so.2")
    libc = "/lib/x86_64-linux-gnu/libc.so.6"
    for p in (dash, ld_so, libc):
        if not os.path.exists(p):
            raise RuntimeError(f"missing POSIX prompt component {p}")
    gcc = shutil.which("gcc")
    if gcc is None:
        raise RuntimeError("gcc is required for the Linux setuid exec probe")
    exe = os.path.join(work, "credexec")
    src = os.path.join(ROOT, "tests", "auth", "cred_exec_probe.c")
    subprocess.run(
        [gcc, "-static", "-O2", "-no-pie", src, "-o", exe],
        check=True,
    )
    os.chmod(exe, 0o4755)
    # hostfs edits the raw FFS2 partition, whose root is guest `/disk`, and
    # preserves host permission bits (this is how 04755 reaches the image).
    busybox = shutil.which("busybox") or "/bin/busybox"
    if not os.path.exists(busybox):
        raise RuntimeError("BusyBox is required for the ash prompt leg")
    return [
        (dash, "/bin/dash"),
        (ld_so, "/lib64/ld-linux-x86-64.so.2"),
        (libc, "/lib/libc.so.6"),
        (busybox, "/bin/busybox"),
        (exe, "/bin/credexec"),
    ]


class Guest:
    def __init__(self, image: str, mode: str, work: str):
        self.image = image
        self.mode = mode
        self.work = work
        self.sock_path = os.path.join(work, f"serial-{mode}.sock")
        self.vars = os.path.join(work, f"vars-{mode}.fd")
        self.proc: subprocess.Popen | None = None
        self.ser: socket.socket | None = None
        self.buf = bytearray()
        self.scan = 0

    def start(self) -> None:
        cmd = [
            "qemu-system-x86_64",
            "-M", "q35", "-cpu", "max", "-m", "1024", "-smp", "1",
            "-display", "none", "-no-reboot", "-nic", "none",
            "-serial", f"unix:{self.sock_path},server=on,wait=on",
        ]
        if self.mode == "uefi":
            if not os.path.exists(OVMF_CODE) or not os.path.exists(OVMF_VARS):
                raise RuntimeError("OVMF firmware is missing")
            shutil.copyfile(OVMF_VARS, self.vars)
            cmd += [
                "-drive", f"if=pflash,format=raw,readonly=on,file={OVMF_CODE}",
                "-drive", f"if=pflash,format=raw,file={self.vars}",
                "-drive", f"file={self.image},format=raw,if=ide",
            ]
        else:
            cmd += ["-drive", f"file={self.image},format=raw,if=ide"]
        self.proc = subprocess.Popen(
            cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        deadline = time.time() + 30
        while time.time() < deadline:
            try:
                s = socket.socket(socket.AF_UNIX)
                s.connect(self.sock_path)
                s.settimeout(0.2)
                self.ser = s
                return
            except OSError:
                time.sleep(0.05)
        raise RuntimeError(f"{self.mode}: serial socket did not appear")

    def read_next(self, pattern: bytes, timeout: float) -> bool:
        """Wait for the next match after the previous successful one."""
        assert self.ser is not None
        deadline = time.time() + timeout
        rx = re.compile(pattern)
        data = None
        while time.time() < deadline:
            try:
                data = self.ser.recv(65536)
                if data:
                    self.buf += data
            except socket.timeout:
                pass
            m = rx.search(bytes(self.buf), self.scan)
            if m:
                self.scan = m.end()
                return True
            if data == b"":
                return False
        return False

    def read_until(self, pattern: bytes, timeout: float) -> bool:
        return self.read_next(pattern, timeout)

    def send(self, line: str) -> None:
        assert self.ser is not None
        self.ser.sendall(line.encode() + b"\n")

    def stop(self) -> None:
        try:
            if self.proc and self.proc.poll() is None:
                self.proc.terminate()
                try:
                    self.proc.wait(5)
                except subprocess.TimeoutExpired:
                    self.proc.kill()
        finally:
            if self.ser:
                self.ser.close()


def run_one(mode: str, image: str, work: str, files: list[tuple[str, str]]) -> tuple[bool, str]:
    if not os.path.exists(image):
        return False, f"missing image {image}"
    dst = os.path.join(work, f"auth-{mode}.img")
    shutil.copyfile(image, dst)
    put_files(dst, files)
    log = os.path.join(BUILD, f"auth-{mode}.log")
    q = Guest(dst, mode, work)
    ok = False
    why = ""
    try:
        q.start()
        if not q.read_until(rb"ferrum:/# ", 180):
            why = f"{mode}: kernel prompt not seen"
        else:
            # Run the serial credential/shadow probes first; they do not
            # mutate the image (credprobe works in its own process and ends
            # as uid 1000, shadowprobe writes only a scratch tmp file).
            q.send("run /bin/credprobe")
            cred_ok = q.read_until(rb"CREDPROBE-OK", 300)
            # Wait for the kernel shell prompt before typing the next line;
            # sending during the child's exit/prompt transition can lose
            # serial characters ("un /bin/shadowprobe" was observed).
            q.read_until(rb"ferrum:/# ", 60)
            q.send("run /bin/shadowprobe")
            shadow_ok = q.read_until(rb"SHADOWPROBE-OK", 600)
            q.read_until(rb"ferrum:/# ", 60)
            if not cred_ok or not shadow_ok:
                text = bytes(q.buf).decode("utf-8", "replace")
                tail = "\n".join(text.splitlines()[-40:])
                why = (
                    f"{mode}: guest primitive probe failed "
                    f"(credprobe={cred_ok}, shadowprobe={shadow_ok})\n{tail}"
                )
            else:
                q.send("spawn /bin/authpty")
                ok = q.read_until(rb"AUTHPTY-RESULT PASS", 1200)
                if not ok:
                    text = bytes(q.buf).decode("utf-8", "replace")
                    tail = "\n".join(text.splitlines()[-40:])
                    why = f"{mode}: probe did not pass\n{tail}"
        q.send("shutdown")
        time.sleep(1)
    except Exception as exc:  # noqa: BLE001 - report the exact harness failure
        why = f"{mode}: harness exception: {exc}"
    finally:
        q.stop()
        with open(log, "wb") as f:
            f.write(q.buf)
    if ok:
        text = bytes(q.buf).decode("utf-8", "replace")
        for bad in ("AUTHPTY-FAIL", "PANIC", "panic"):
            if bad in text:
                return False, f"{mode}: failure marker {bad}"
        missing = [desc for marker, desc in REQUIRED if marker not in text]
        if missing:
            return False, f"{mode}: missing markers: {missing}"
        return True, f"{mode}: PASS ({len(REQUIRED)} checks, {os.path.basename(log)})"
    return False, why or f"{mode}: failed"


def main() -> int:
    work = tempfile.mkdtemp(prefix="ferrum-auth-")
    files = host_components(work)
    failures = 0
    try:
        for mode, image in (
            ("bios", os.path.join(BUILD, "ferrum-bios.img")),
            ("uefi", os.path.join(BUILD, "ferrum-uefi.img")),
        ):
            ok, msg = run_one(mode, image, work, files)
            print(("PASS " if ok else "FAIL ") + msg)
            if not ok:
                failures += 1
    finally:
        shutil.rmtree(work, ignore_errors=True)
    if failures:
        print(f"AUTH: FAIL ({failures} firmware target(s))")
        return 1
    print(f"AUTH: PASS (BIOS + UEFI, {len(REQUIRED)} checks each)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
