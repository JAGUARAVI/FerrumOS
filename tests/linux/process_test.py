#!/usr/bin/env python3
"""FerrumOS Linux process gate: fork/exec/pipe/wait/signal + BusyBox sh.

Builds two static glibc programs (tests/linux/process.c and
tests/linux/exec_target.c), injects them plus a static BusyBox into a copy of
the FerrumFS image, boots the BIOS disk image under QEMU (TCG) and drives the
FerrumOS shell:

    linux /disk/bin/process /disk/bin/exec-target
    linux /disk/bin/sh /disk/pipeline.sh

Required serial markers:

    FORK-OK PIPE-OK DUP2-OK CLOEXEC-OK EXEC-OK EXEC-TARGET-OK
    EXEC-ENOENT-OK SIGNAL-OK SIGCHLD-OK SIGTERM-OK
    EVENTFD-OK TIMERFD-OK POLL-OK PROCESS-ALL-OK
    PIPE-EXTERNAL-OK EXTERNAL-OK
    linux: pid N exited (0)

The BusyBox script exercises a real `/bin/sh`: `echo hi | cat` (pipe2 +
fork + exec), `> file` redirection (dup2) and an external multi-call applet.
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
LOG = os.path.join(BUILD, "linux-process.log")

SCRIPT = """PATH=/disk/bin
export PATH
echo hi | cat
echo PIPE-EXTERNAL-OK
echo REDIR-DATA > /disk/redir.txt
echo REDIR-APPEND >> /disk/redir.txt
cat /disk/redir.txt
/disk/bin/echo EXTERNAL-OK
"""


class Qemu:
    def __init__(self, image: str):
        self.dir = tempfile.mkdtemp(prefix="ferrum-process-")
        self.sock = os.path.join(self.dir, "serial.sock")
        self.image = image
        self.proc = None
        self.ser = None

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

    def read_until(self, pattern, timeout=300.0):
        buf = b""
        end = time.time() + timeout
        stream = os.environ.get("FERRUM_STREAM") == "1"
        while time.time() < end:
            try:
                d = self.ser.recv(65536)
                if d:
                    buf += d
                    if stream:
                        sys.stdout.write(d.decode("utf-8", "replace"))
                        sys.stdout.flush()
            except socket.timeout:
                pass
            if re.search(pattern, buf):
                return buf
        return buf

    def send(self, text):
        self.ser.sendall(text.encode() + b"\n")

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


def main() -> int:
    for path in (BIOS, FS_BASE, KERNEL):
        if not os.path.exists(path):
            print(f"missing {path}; run make all")
            return 2
    if shutil.which("gcc") is None:
        print("linux-process: gcc not found")
        return 2
    busybox = "/bin/busybox"
    if not os.path.exists(busybox):
        print("linux-process: static BusyBox not found at /bin/busybox")
        return 2

    work = tempfile.mkdtemp(prefix="ferrum-process-work-")
    transcript = []
    failures = []
    try:
        proc = os.path.join(work, "process")
        subprocess.run(
            ["gcc", "-static", "-O2", "-no-pie", "-pthread",
             os.path.join(ROOT, "tests", "linux", "process.c"), "-o", proc],
            check=True,
        )
        target = os.path.join(work, "exec-target")
        subprocess.run(
            ["gcc", "-static", "-O2", "-no-pie",
             os.path.join(ROOT, "tests", "linux", "exec_target.c"), "-o", target],
            check=True,
        )

        fs = os.path.join(work, "ferrumfs.img")
        shutil.copyfile(FS_BASE, fs)
        hostfs = build_hostfs()
        puts = [
            (proc, "/bin/process"),
            (target, "/bin/exec-target"),
            (busybox, "/bin/busybox"),
            (busybox, "/bin/sh"),
            (busybox, "/bin/cat"),
            (busybox, "/bin/echo"),
            (busybox, "/bin/true"),
        ]
        for host, guest in puts:
            subprocess.run([hostfs, "--image", fs, "--put", host, guest],
                           check=True, stdout=subprocess.DEVNULL)
        script = os.path.join(work, "pipeline.sh")
        with open(script, "w") as f:
            f.write(SCRIPT)
        subprocess.run([hostfs, "--image", fs, "--put", script, "/pipeline.sh"],
                       check=True, stdout=subprocess.DEVNULL)
        shebang = os.path.join(work, "shebang.sh")
        with open(shebang, "w") as f:
            f.write("#!/disk/bin/sh\necho SHEBANG-OK\n")
        subprocess.run([hostfs, "--image", fs, "--put", shebang, "/bin/shebang.sh"],
                       check=True, stdout=subprocess.DEVNULL)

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
            boot = q.read_until(rb"ferrum:/# ", 120)
            transcript.append(boot)
            if b"FerrumOS" not in boot:
                failures.append("kernel did not boot")

            q.send("linux /disk/bin/process /disk/bin/exec-target")
            out = q.read_until(rb"ferrum:/# ", 600)
            transcript.append(out)
            for marker in (
                b"FORK-OK", b"PIPE-OK", b"DUP2-OK", b"CLOEXEC-OK",
                b"EXEC-CLOEXEC-OK", b"EXEC-CLOEXEC-RAN", b"CLONE-RAW-OK",
                b"WNOHANG-OK", b"MEMFD-FORK-OK", b"PGRP-OK",
                b"SIGPIPE-OK", b"SHEBANG-OK", b"SHEBANG-EXEC-OK",
                b"EXEC-OK", b"EXEC-TARGET-OK", b"EXEC-ENOENT-OK",
                b"SIGNAL-OK", b"SIGCHLD-OK", b"SIGTERM-OK",
                b"EVENTFD-OK", b"EVENTFD-TIMEOUT-OK", b"TIMERFD-OK",
                b"POLL-OK", b"PROCESS-ALL-OK",
            ):
                if marker not in out:
                    failures.append(f"process gate missing {marker.decode()}")
            if not re.search(rb"linux: pid \d+ exited \(0\)", out):
                failures.append("process gate did not exit 0")

            q.send("linux /disk/bin/sh /disk/pipeline.sh")
            out2 = q.read_until(rb"ferrum:/# ", 600)
            transcript.append(out2)
            if b"\r\nhi" not in out2 and b"\nhi" not in out2:
                failures.append("BusyBox pipeline did not produce 'hi'")
            for marker in (b"PIPE-EXTERNAL-OK", b"REDIR-DATA", b"REDIR-APPEND",
                           b"EXTERNAL-OK"):
                if marker not in out2:
                    failures.append(f"BusyBox shell missing {marker.decode()}")
            if not re.search(rb"linux: pid \d+ exited \(0\)", out2):
                failures.append("BusyBox shell did not exit 0")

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
    print("Linux process test")
    if failures:
        for f in failures:
            print("  FAIL", f)
        print("  RESULT: FAIL")
        print(f"  log: {LOG}")
        return 1
    print("  PASS static fork + wait4 (deep-copied address space)")
    print("  PASS pipe + dup2 + read/write on redirected fd 1")
    print("  PASS execve static ELF + ENOENT + close-on-exec + #! script")
    print("  PASS raw fork clone (SETTID/CLEARTID) + WNOHANG + memfd share")
    print("  PASS setpgid/getpgrp")
    print("  PASS SIGUSR1 handler + SIGCHLD + SIGPIPE + SIGTERM default actions")
    print("  PASS eventfd2 + epoll_create1/ctl/wait + timerfd + poll + timeouts")
    print("  PASS BusyBox sh: pipeline, redirection, external command")
    print("  RESULT: PASS")
    print(f"  log: {LOG}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
