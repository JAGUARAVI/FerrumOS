#!/usr/bin/env python3
"""End-to-end AF_UNIX / memfd / PTY test for the FerrumOS Linux ABI.

Builds tests/linux/ipc.c as a static glibc binary, injects it into a copy of
the FFS2 image, boots the BIOS disk image under QEMU (TCG) and runs
`linux /disk/bin/ipctest`.  The program deliberately uses one process:
parent/child roles are pthreads sharing the fd table (CLONE_FILES), exactly as
a real process shares descriptors. Fork/exec are covered separately by
`process_test.py` and `dash_test.py`.

Success requires IPC-GATE, every category marker, IPC-RESULT failures=0 and
`linux: pid N exited (0)`.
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
FS_BASE = os.path.join(BUILD, "ffs2.img")
KERNEL = os.path.join(BUILD, "kernel.bin")
LOG = os.path.join(BUILD, "linux-ipc.log")
SOURCE = os.path.join(ROOT, "tests", "linux", "ipc.c")
SYSV_SOURCE = os.path.join(ROOT, "tests", "linux", "sysv_ipc_probe.c")


class Qemu:
    def __init__(self, image: str):
        self.dir = tempfile.mkdtemp(prefix="ferrum-ipc-")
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

    def read_until(self, pattern, timeout=120.0):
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
    (rb"IPC-GATE", "program did not start"),
    (rb"IPC-OK MEMFD-CREATE", "memfd_create failed"),
    (rb"IPC-OK MEMFD-BIG-FTRUNCATE-32M",
     "a 32 MiB memfd was refused (a single 4K frame is 31.6 MiB)"),
    (rb"IPC-OK MEMFD-BIG-FSTAT-SIZE", "32 MiB memfd fstat st_size is wrong"),
    (rb"IPC-OK MEMFD-BIG-MMAP-32M", "32 MiB MAP_SHARED memfd mapping failed"),
    (rb"IPC-OK MEMFD-BIG-SPARSE-ZERO",
     "ftruncate eagerly allocated the whole 32 MiB instead of leaving holes"),
    (rb"IPC-OK MEMFD-BIG-LAST-PAGE",
     "the last page of a 32 MiB memfd is not addressable"),
    (rb"IPC-OK MEMFD-BIG-MIDDLE-STILL-ZERO",
     "touching the far pages disturbed an untouched middle page"),
    (rb"IPC-OK MEMFD-BIG-PWRITE-TAIL",
     "pwrite near the end of a 32 MiB memfd failed"),
    (rb"IPC-OK MEMFD-BIG-FD-TO-MAP",
     "pwrite near the end was not visible through the mapping"),
    (rb"IPC-OK MEMFD-BIG-SHRINK", "shrinking a 32 MiB memfd failed"),
    (rb"IPC-OK MEMFD-BIG-SHRINK-KEEPS-FIRST-PAGE",
     "shrink dropped a page inside the new size"),
    (rb"IPC-OK MEMFD-VIEW-A-TO-B", "two MAP_SHARED memfd views not coherent"),
    (rb"IPC-OK MEMFD-MSYNC", "msync failed"),
    (rb"IPC-OK MEMFD-SEAL-ENFORCED", "memfd seals did not block ftruncate"),
    (rb"IPC-OK FILEMAP-TWO-VIEWS", "regular-file MAP_SHARED pages not coherent"),
    (rb"IPC-OK FILEMAP-WRITEBACK", "msync did not write the shared file page back"),
    (rb"IPC-OK NONBLOCK-EAGAIN", "non-blocking unix socket read did not return EAGAIN"),
    (rb"IPC-OK SCM-RIGHTS-CONTENT", "SCM_RIGHTS fd did not expose the shared page"),
    (rb"IPC-OK SCM-RIGHTS-SHARED-PAGE", "write through passed fd not visible"),
    (rb"IPC-OK PATH-CONNECT", "filesystem AF_UNIX path connect failed"),
    (rb"IPC-OK PATH-PEERCRED-PID", "SO_PEERCRED pid mismatch"),
    (rb"IPC-OK ABS-CONNECT", "abstract namespace connect failed"),
    (rb"IPC-OK ABS-EOF", "shutdown did not produce EOF"),
    (rb"IPC-OK DGRAM-CONN-GETPEERNAME", "getpeername on connected dgram failed"),
    (rb"IPC-OK DGRAM-CONN-PEERCRED", "SO_PEERCRED on connected dgram failed"),
    (rb"IPC-OK DGRAM-CONN-RECV", "connected SOCK_DGRAM receive failed"),
    (rb"IPC-OK DGRAM-BOUNDARY-2", "SOCK_DGRAM message boundaries lost"),
    (rb"IPC-OK SEQPACKET-RECV", "SOCK_SEQPACKET message lost"),
    (rb"IPC-OK PASSCRED-CREDENTIALS", "SO_PASSCRED/SCM_CREDENTIALS missing"),
    (rb"IPC-OK OPENPTY-GRANTPT", "glibc grantpt() failed on /dev/ptmx"),
    (rb"IPC-OK OPENPTY-PTSNAME", "glibc ptsname() failed"),
    (rb"IPC-OK PTY-OPEN-SLAVE", "PTY slave could not be opened"),
    (rb"IPC-OK PTY-CANON-READ", "canonical PTY read did not return the line"),
    (rb"IPC-OK PTY-GET-WINSIZE", "TIOCGWINSZ/TIOCSWINSZ mismatch"),
    (rb"IPC-OK PIPE2", "pipe2 failed"),
    (rb"IPC-OK POLL-READABLE", "poll did not report POLLIN"),
    (rb"IPC-OK POLL-BLOCKING-WAKE", "blocking poll was not woken"),
    (rb"IPC-RESULT failures=0", "reported failures"),
]
# Multi-process SysV IPC / POSIX mqueue probe.  The marker names intentionally
# include the cross-process assertions: a single-process stub cannot pass
# SHM-CROSS-PROCESS-READ, SEM-CHILD-WOKE, MSG-FULL-CHILD-WOKE or MQ-CHILD-WOKE.
SYSV_REQUIRED = [
    (rb"SYSV-GATE", "sysv probe did not start"),
    (rb"SYSV-OK SHM-CREATE", "shmget failed"),
    (rb"SYSV-OK SHM-CROSS-PROCESS-READ", "child's shared-memory write not visible in the parent"),
    (rb"SYSV-OK SHM-CHILD2-SAW-PARENT-WRITE", "second child did not see the parent's page write"),
    (rb"SYSV-OK SHM-PARENT-SAW-CHILD2-WRITE", "parent did not see the second child's page write"),
    (rb"SYSV-OK SHM-STAT-NATTCH-ONE", "shm_nattch accounting is wrong"),
    (rb"SYSV-OK SHM-RDONLY-READ", "SHM_RDONLY attach did not read the shared data"),
    (rb"SYSV-OK SHM-SET-MODE", "shmctl IPC_SET mode did not persist"),
    (rb"SYSV-OK SHM-RMID", "shmctl IPC_RMID failed"),
    (rb"SYSV-OK SEM-CREATE", "semget failed"),
    (rb"SYSV-OK SEM-CHILD-WOKE", "blocked semop was not woken by the parent"),
    (rb"SYSV-OK SEM-TIMEDOP-EAGAIN", "semtimedop did not time out with EAGAIN"),
    (rb"SYSV-OK SEM-UNDO-RESTORED", "SEM_UNDO was not applied on process exit"),
    (rb"SYSV-OK SEM2-GETALL-VALUES", "SETALL/GETALL values mismatch"),
    (rb"SYSV-OK MSG-CREATE", "msgget failed"),
    (rb"SYSV-OK MSG-TYPE-NEGATIVE", "negative msgtyp selection is wrong"),
    (rb"SYSV-OK MSG-TYPE-ZERO", "FIFO msgtyp=0 selection is wrong"),
    (rb"SYSV-OK MSG-EXCEPT", "MSG_EXCEPT selection is wrong"),
    (rb"SYSV-OK MSG-NOERROR", "MSG_NOERROR truncation is wrong"),
    (rb"SYSV-OK MSG-CHILD-RECEIVED", "blocked msgrcv was not woken by the parent"),
    (rb"SYSV-OK MSG-FULL-CHILD-WOKE", "blocked msgsnd was not woken by a receive"),
    (rb"SYSV-OK MQ-OPEN", "mq_open failed"),
    (rb"SYSV-OK MQ-PRIORITY-FIRST", "highest-priority message not dequeued first"),
    (rb"SYSV-OK MQ-PRIORITY-FIFO", "equal-priority messages are not FIFO"),
    (rb"SYSV-OK MQ-RECV-TIMEOUT", "mq_timedreceive did not time out with ETIMEDOUT"),
    (rb"SYSV-OK MQ-SEND-TIMEOUT", "mq_timedsend did not time out with ETIMEDOUT"),
    (rb"SYSV-OK MQ-CHILD-WOKE", "blocked mq_receive was not woken by the parent"),
    (rb"SYSV-OK MQ-NOTIFY-SIGNAL", "mq_notify did not deliver SIGUSR1"),
    (rb"SYSV-OK MQ-NOTIFY-ONCE", "mq_notify fired more than once"),
    (rb"SYSV-OK MQ-UNLINK", "mq_unlink failed"),
    (rb"SYSV-OK MQ-SEND-AFTER-UNLINK", "unlinked queue descriptor stopped working"),
    (rb"SYSV-RESULT failures=0", "SysV IPC / mqueue probe reported failures"),
]


def main() -> int:
    for path in (BIOS, FS_BASE, KERNEL):
        if not os.path.exists(path):
            print(f"missing {path}; run make all")
            return 2
    if shutil.which("gcc") is None:
        print("linux-ipc: gcc not found")
        return 2

    work = tempfile.mkdtemp(prefix="ferrum-ipc-work-")
    transcript = []
    failures = []
    try:
        exe = os.path.join(work, "ipctest")
        subprocess.run(
            ["gcc", "-static", "-O2", "-pthread", SOURCE, "-o", exe],
            check=True,
        )
        sysvex = os.path.join(work, "sysvipc")
        subprocess.run(
            ["gcc", "-static", "-O2", "-pthread", SYSV_SOURCE, "-o", sysvex],
            check=True,
        )

        fs = os.path.join(work, "ffs2.img")
        shutil.copyfile(FS_BASE, fs)
        hostfs = build_hostfs()
        for host, guest in ((exe, "/bin/ipctest"), (sysvex, "/bin/sysvipc")):
            subprocess.run(
                [hostfs, "--image", fs, "--put", host, guest],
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

            q.send("linux /disk/bin/ipctest")
            out = q.read_until(rb"ferrum:/# ", 240)
            transcript.append(out)
            for pattern, why in REQUIRED:
                if not re.search(pattern, out):
                    failures.append(why)
            if re.search(rb"IPC-FAIL", out):
                for line in out.splitlines():
                    if b"IPC-FAIL" in line:
                        failures.append(line.decode("utf-8", "replace"))
            if not re.search(rb"linux: pid \d+ exited \(0\)", out):
                failures.append("ipctest did not exit 0")

            q.send("linux /disk/bin/sysvipc")
            out2 = q.read_until(rb"ferrum:/# ", 300)
            transcript.append(out2)
            for pattern, why in SYSV_REQUIRED:
                if not re.search(pattern, out2):
                    failures.append(why)
            if re.search(rb"SYSV-FAIL", out2):
                for line in out2.splitlines():
                    if b"SYSV-FAIL" in line:
                        failures.append(line.decode("utf-8", "replace"))
            if not re.search(rb"linux: pid \d+ exited \(0\)", out2):
                failures.append("sysvipc did not exit 0")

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
    print("Linux IPC test")
    if failures:
        for f in failures:
            print("  FAIL", f)
        print("  RESULT: FAIL")
        print(f"  log: {LOG}")
        return 1
    print("  PASS memfd_create/ftruncate/two MAP_SHARED views/seals/msync")
    print("  PASS SCM_RIGHTS fd passing with a shared memfd page")
    print("  PASS AF_UNIX SOCK_STREAM on a /tmp path and abstract namespace")
    print("  PASS SO_PEERCRED pid and SO_PASSCRED/SCM_CREDENTIALS")
    print("  PASS SOCK_DGRAM/SOCK_SEQPACKET boundaries and shutdown/EOF")
    print("  PASS PTY master/slave, termios, winsize, echo and canonical line")
    print("  PASS pipe2, fcntl(O_NONBLOCK) and poll readiness/timeout")
    print("  PASS SysV shm shared pages, nattch, SHM_RDONLY, IPC_SET/RMID")
    print("  PASS SysV sem wait/wake, IPC_NOWAIT, semtimedop EAGAIN, SEM_UNDO")
    print("  PASS SysV msg type selection, MSG_EXCEPT/NOERROR, full-queue wake")
    print("  PASS POSIX mqueue priority/FIFO, timed send/receive, SIGEV_SIGNAL")
    print("  RESULT: PASS")
    print(f"  log: {LOG}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
