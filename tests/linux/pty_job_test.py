#!/usr/bin/env python3
"""FerrumOS controlling-terminal / job-control gate (static glibc probe).

Builds tests/linux/pty_job_probe.c, injects it into a copy of the FerrumFS
image, boots the BIOS image under QEMU (TCG) and runs `linux /disk/bin/ptyjob`.

The probe's parent creates a PTY with forkpty(); the child is the session
leader and controlling-terminal owner and exercises:
  * setsid / tcgetpgrp / tcsetpgrp / /dev/tty / TIOCGWINSZ
  * TIOCSWINSZ -> SIGWINCH
  * background SIGTTIN stop, foreground move, SIGCONT/WCONTINUED
  * Ctrl-C -> SIGINT, Ctrl-Z -> SIGTSTP stop + SIGCONT, wait4 WUNTRACED
  * FOREIGN-SESSION tcsetpgrp EPERM, non-tty tcgetpgrp ENOTTY
  * master close -> SIGHUP, slave read EIO, /dev/tty ENXIO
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
BIOS = os.path.join(BUILD, "ferrum-bios.img")
FS_BASE = os.path.join(BUILD, "ferrumfs.img")
KERNEL = os.path.join(BUILD, "kernel.bin")
LOG = os.path.join(BUILD, "linux-ptyjob.log")
SOURCE = os.path.join(ROOT, "tests", "linux", "pty_job_probe.c")


class Qemu:
    def __init__(self, image: str):
        self.dir = tempfile.mkdtemp(prefix="ferrum-ptyjob-")
        self.sock = os.path.join(self.dir, "serial.sock")
        self.image = image
        self.proc = None
        self.ser = None
        self.buf = b""

    def start(self):
        self.proc = subprocess.Popen(
            [
                "qemu-system-x86_64", "-M", "pc", "-cpu", "max", "-m", "1024",
                "-drive", f"file={self.image},format=raw,if=ide",
                "-nic", "none", "-display", "none", "-no-reboot",
                "-serial", f"unix:{self.sock},server=on,wait=on",
            ],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        deadline = time.time() + 30
        while time.time() < deadline:
            try:
                s = socket.socket(socket.AF_UNIX)
                s.connect(self.sock)
                s.settimeout(0.05)
                self.ser = s
                return
            except OSError:
                time.sleep(0.05)
        raise RuntimeError("QEMU serial socket did not appear")

    def read_until(self, pattern, timeout=180.0):
        buf = self.buf
        self.buf = b""
        end = time.time() + timeout
        while time.time() < end:
            try:
                d = self.ser.recv(65536)
                if d:
                    buf += d
            except socket.timeout:
                pass
            if re.search(pattern, buf):
                return buf
        return buf

    def send(self, text):
        # Echo-synchronised input: a starved TCG guest drops a burst that
        # overruns the 16550 FIFO.  Wait for each byte's echo before the next.
        for ch in (text + "\n").encode():
            start = len(self.buf)
            self.ser.sendall(bytes([ch]))
            want = b"\n" if ch == 0x0a else bytes([ch])
            deadline = time.time() + 60.0
            seen = False
            while time.time() < deadline:
                try:
                    d = self.ser.recv(65536)
                except socket.timeout:
                    continue
                if d:
                    self.buf += d
                    if want in self.buf[start:]:
                        seen = True
                        break
            if not seen:
                raise RuntimeError(
                    f"serial echo timeout after {text!r} (byte {ch:#x})")

    def stop(self):
        try:
            if self.proc and self.proc.poll() is None:
                self.proc.terminate()
                try:
                    self.proc.wait(5)
                except subprocess.TimeoutExpired:
                    self.proc.kill()
        finally:
            shutil.rmtree(self.dir, ignore_errors=True)


def build_hostfs() -> str:
    exe = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
    if os.path.exists(exe):
        return exe
    env = dict(os.environ)
    env["PATH"] = env.get("HOME", "/root") + "/.cargo/bin:" + env.get("PATH", "")
    subprocess.run(["cargo", "build", "--release"], cwd=os.path.join(ROOT, "hostfs"),
                   check=True, env=env, stdout=subprocess.DEVNULL)
    return exe


REQUIRED = [
    (rb"PROBE-OK SETSID sid=", "setsid did not create a new session"),
    (rb"PROBE-OK SETSID pgrp=", "setsid did not create a new process group"),
    (rb"PROBE-OK DEV-TTY open", "/dev/tty did not open the controlling terminal"),
    (rb"PROBE-OK DEV-TTY pgrp", "/dev/tty did not report the foreground pgrp"),
    (rb"PROBE-OK TCGETPGRP", "tcgetpgrp did not report the opening pgrp"),
    (rb"PROBE-OK WINSZ initial", "initial TIOCGWINSZ geometry wrong"),
    (rb"PROBE-OK SIGWINCH received", "TIOCSWINSZ did not deliver SIGWINCH"),
    (rb"PROBE-OK WINSZ updated", "TIOCGWINSZ did not report the new geometry"),
    (rb"PROBE-OK BG SIGTTIN stop", "background read did not stop with SIGTTIN"),
    (rb"PROBE-OK BG tcsetpgrp", "tcsetpgrp did not move the foreground group"),
    (rb"PROBE-OK BG WCONTINUED", "wait4(WCONTINUED) missed SIGCONT"),
    (rb"PROBE-OK BG resumed read exit", "resumed background reader did not finish"),
    (rb"PROBE-OK INTR child", "Ctrl-C did not terminate the foreground child with SIGINT"),
    (rb"PROBE-OK INTR handler ran", "foreground SIGINT handler did not run"),
    (rb"PROBE-OK SUSP stop", "Ctrl-Z did not stop the foreground child with SIGTSTP"),
    (rb"PROBE-OK SUSP WCONTINUED", "SIGCONT did not resume the stopped child"),
    (rb"PROBE-OK SUSP resumed read exit", "resumed stopped reader did not finish"),
    (rb"PROBE-OK FOREIGN-SESSION tcsetpgrp errno=1", "foreign-session tcsetpgrp was not EPERM"),
    (rb"PROBE-OK NONTTY tcgetpgrp errno=25", "non-tty tcgetpgrp was not ENOTTY"),
    (rb"PTYJOB-LEADER-SETSID OK", "setsid by a process-group leader was not EPERM"),
    (rb"PROBE-OK TOSTOP SIGTTOU stop", "TOSTOP background write did not stop with SIGTTOU"),
    (rb"PROBE-OK TOSTOP WCONTINUED", "TOSTOP job did not report WCONTINUED"),
    (rb"PROBE-OK TOSTOP foreground write exit", "foreground write after TOSTOP resume failed"),
    (rb"PROBE-OK SIGSTOP stop", "kill(SIGSTOP) did not stop the task"),
    (rb"PROBE-OK SIGSTOP WCONTINUED", "SIGCONT did not report WCONTINUED for SIGSTOP"),
    (rb"PROBE-OK SIGKILL stopped task", "SIGKILL on a resumed task failed"),
    (rb"PROBE-OK AUTO-CTTY ptmx acquire", "session-leader /dev/ptmx open did not acquire a controlling tty"),
    (rb"PROBE-OK NOTTY ioctl", "TIOCNOTTY failed"),
    (rb"PROBE-OK NOTTY /dev/tty errno=6", "TIOCNOTTY did not make /dev/tty ENXIO"),
    (rb"PROBE-OK NOTTY SIGHUP handler ran", "TIOCNOTTY did not send SIGHUP"),
    (rb"PROBE-OK NOTTY reacquire", "TIOCSCTTY reacquisition failed"),
    (rb"PTYJOB-HUP n=-1 c=0 errno=5 hup=1 tty=-1 terr=6 ok=1 failures=0", "master close was not SIGHUP + slave EIO + /dev/tty ENXIO"),
    (rb"PTYJOB-RESULT PASS", "probe driver reported failure"),
]


def main() -> int:
    for path in (BIOS, FS_BASE, KERNEL):
        if not os.path.exists(path):
            print(f"missing {path}; run make all")
            return 2
    if shutil.which("gcc") is None:
        print("linux-ptyjob: gcc not found")
        return 2

    work = tempfile.mkdtemp(prefix="ferrum-ptyjob-work-")
    transcript = []
    failures = []
    try:
        exe = os.path.join(work, "ptyjob")
        subprocess.run(
            ["gcc", "-static", "-O2", "-pthread", SOURCE, "-o", exe, "-lutil"],
            check=True,
        )

        fs = os.path.join(work, "ferrumfs.img")
        shutil.copyfile(FS_BASE, fs)
        hostfs = build_hostfs()
        subprocess.run(
            [hostfs, "--image", fs, "--put", exe, "/bin/ptyjob"],
            check=True, stdout=subprocess.DEVNULL,
        )

        disk = os.path.join(work, "disk.img")
        subprocess.run(
            [
                sys.executable, os.path.join(ROOT, "tools", "mkdisk.py"),
                "--stage1", os.path.join(BUILD, "stage1.bin"),
                "--stage2", os.path.join(BUILD, "stage2.bin"),
                "--kernel", KERNEL, "--fs", fs, "--out", disk,
            ],
            check=True, stdout=subprocess.DEVNULL,
        )

        q = Qemu(disk)
        try:
            q.start()
            boot = q.read_until(rb"ferrum:/# ", 180)
            transcript.append(boot)
            if b"FerrumOS" not in boot:
                failures.append("kernel did not boot")

            q.send("linux /disk/bin/ptyjob")
            out = q.read_until(rb"ferrum:/# ", 300)
            transcript.append(out)
            for pattern, why in REQUIRED:
                if not re.search(pattern, out):
                    failures.append(why)
            for line in out.splitlines():
                if b"PROBE-FAIL" in line:
                    failures.append(line.decode("utf-8", "replace"))
            if not re.search(rb"linux: pid \d+ exited \(0\)", out):
                failures.append("ptyjob did not exit 0")

            q.send("shutdown")
            time.sleep(1)
        finally:
            q.stop()
    finally:
        with open(LOG, "wb") as f:
            f.write(b"\n--- step ---\n".join(transcript))
        shutil.rmtree(work, ignore_errors=True)

    for t in transcript:
        sys.stdout.write(t.decode("utf-8", "replace"))
    print()
    print("Linux controlling-terminal / job-control test")
    if failures:
        for f in failures:
            print("  FAIL", f)
        print("  RESULT: FAIL")
        print(f"  log: {LOG}")
        return 1
    print("  PASS setsid session, /dev/tty, tcgetpgrp/tcsetpgrp, winsize")
    print("  PASS TIOCSWINSZ -> SIGWINCH to the foreground group")
    print("  PASS background read SIGTTIN stop + SIGCONT/WCONTINUED")
    print("  PASS Ctrl-C SIGINT, Ctrl-Z SIGTSTP stop + SIGCONT")
    print("  PASS wait4 WUNTRACED/WCONTINUED statuses")
    print("  PASS foreign-session tcsetpgrp EPERM, non-tty ENOTTY")
    print("  PASS TOSTOP SIGTTOU, kill(SIGSTOP)/SIGCONT, auto ctty, TIOCNOTTY")
    print("  PASS master close SIGHUP, slave EIO, /dev/tty ENXIO")
    print("  RESULT: PASS")
    print(f"  log: {LOG}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
