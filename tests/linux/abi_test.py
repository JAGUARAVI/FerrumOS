#!/usr/bin/env python3
"""End-to-end Linux x86_64 ABI test on FerrumOS.

Three real Linux ELFs are executed natively (no VM, no emulator in the guest):

1. the freestanding fixture at 0x400000 (write/exit), built by
   compat/build-fixture.sh and embedded in the kernel;
2. a static glibc hello world loaded from the persistent FerrumFS2 at
   /disk/bin/hello-glibc;
3. a non-PIE dynamic glibc hello and a default-PIE glibc hello, both loaded
   through the in-tree ld.so at /disk/lib64/ld-linux-x86-64.so.2 with libc at
   /disk/lib/libc.so.6.

QEMU TCG runs the FerrumOS kernel itself; there is no Linux kernel involved.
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
LOG = os.path.join(BUILD, "linux-abi.log")

SOURCE = r"""
#include <stdio.h>
#include <unistd.h>
int main(void) {
    puts("FerrumOS: hello from a static glibc Linux binary");
    printf("pid=%d uid=%d\n", getpid(), getuid());
    return 0;
}
"""

class Qemu:
    def __init__(self, image: str, extra_drives=(), extra_args=()):
        self.dir = tempfile.mkdtemp(prefix="ferrum-linux-")
        self.sock = os.path.join(self.dir, "serial.sock")
        self.image = image
        self.proc = None
        self.ser = None
        self.buf = b""
        self.extra_drives = list(extra_drives)
        self.extra_args = list(extra_args)

    def start(self):
        args = [
            "qemu-system-x86_64", "-M", "pc", "-cpu", "max", "-m",
            os.environ.get("FERRUM_TEST_MEMORY", "1024"),
            "-drive", f"file={self.image},format=raw,if=ide,index=0",
            # e1000 is the kernel's preferred NIC and gives the sysfs probe a
            # live eth0 alongside the always-present loopback interface.
            "-nic", "user,model=e1000", "-display", "none", "-no-reboot",
            "-serial", f"unix:{self.sock},server=on,wait=on",
        ]
        for index, path in self.extra_drives:
            args.extend(["-drive", f"file={path},format=raw,if=ide,index={index}"])
        args.extend(self.extra_args)
        # The qemu-slots wrapper may wait for a free slot before exec'ing the
        # real QEMU.  A 20 s socket deadline killed *queued* guests and looked
        # like a QEMU launch failure; 300 s covers slot admission under load.
        self.err_path = os.path.join(self.dir, "qemu.err")
        self.err = open(self.err_path, "wb")
        self.proc = subprocess.Popen(
            args,
            stdout=subprocess.DEVNULL,
            stderr=self.err,
        )
        deadline = time.time() + 300
        while time.time() < deadline:
            try:
                s = socket.socket(socket.AF_UNIX)
                s.connect(self.sock)
                s.settimeout(0.05)
                self.ser = s
                return
            except OSError:
                time.sleep(0.05)
        try:
            self.err.flush()
            tail = open(self.err_path, "rb").read()[-800:].decode("utf-8", "replace")
        except OSError:
            tail = ""
        # A failed start (for example the QEMU slot gate still waiting) must
        # not leave a guest behind to starve the next run.
        self.stop()
        raise RuntimeError(f"QEMU serial socket did not appear: {tail}")

    def read_until(self, pattern, timeout=30.0):
        # Host contention is the norm on a shared TCG builder: the whole guest
        # runs maybe 10-30x slower than an idle machine, and a 30 s window
        # expires while a Linux program is still faulting in its first pages.
        # Stretch every in-guest command window by the same factor the boot
        # window already honours; an idle host never waits for the ceiling
        # because the helper returns as soon as the pattern matches.
        timeout *= float(os.environ.get("FERRUM_IN_GUEST_TIMEOUT_SCALE", "1"))
        buf = self.buf
        self.buf = b""
        end = time.time() + timeout
        while time.time() < end:
            if self.proc.poll() is not None:
                # QEMU exited (triple fault, panic+halt after -no-reboot, or
                # an explicit stop): return what the guest wrote instead of
                # spinning on a closed serial socket until the timeout.
                break
            try:
                d = self.ser.recv(65536)
                if not d:
                    time.sleep(0.01)
                    continue
                buf += d
            except socket.timeout:
                pass
            if re.search(pattern, buf):
                return buf
        return buf

    def send(self, text):
        # Let the console line editor settle after the previous probe's
        # output.  A newly idle TCG guest can echo a byte and still lose it
        # from the line buffer at the transition; a short pause removes that
        # race without changing any assertion.
        time.sleep(0.5)
        # Wait for the guest to echo each byte before sending the next one.
        # A TCG guest can be starved by host load for hundreds of ms; sending a
        # whole line in one burst then overruns the 16550 FIFO and drops the
        # command prefix.  Echo synchronisation makes the harness independent of
        # host scheduling at the cost of one round trip per character.
        for ch in (text + "\n").encode():
            start = len(self.buf)
            self.ser.sendall(bytes([ch]))
            want = b"\n" if ch == 0x0a else bytes([ch])
            # Five concurrent worktrees can starve a TCG guest on a 4-core
            # host for minutes; 120 s produced false serial-echo failures.
            deadline = time.time() + 300.0
            seen = False
            while time.time() < deadline:
                if self.proc.poll() is not None:
                    raise RuntimeError(
                        f"QEMU exited while sending {text!r} (byte {ch:#x})")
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
            if ch == 0x0a:
                # Drop everything through the echoed command newline.  A
                # delayed prompt from the previous command can otherwise sit
                # in self.buf and make the next read_until believe the new
                # command already finished.  Output produced after the
                # newline (including a prompt for a fast command) is kept.
                nl = self.buf.find(b"\n", start)
                if nl >= 0:
                    self.buf = self.buf[nl + 1:]

    def stop(self):
        try:
            if self.proc and self.proc.poll() is None:
                self.proc.terminate()
                try:
                    self.proc.wait(3)
                except subprocess.TimeoutExpired:
                    self.proc.kill()
        finally:
            try:
                if self.err:
                    self.err.close()
            except OSError:
                pass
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


def build_ffs2_mkfs() -> str:
    exe = os.path.join(ROOT, "ffs2", "target", "release", "ffs2-mkfs")
    if os.path.exists(exe):
        return exe
    env = dict(os.environ)
    env["PATH"] = env.get("HOME", "/root") + "/.cargo/bin:" + env.get("PATH", "")
    subprocess.run(["cargo", "build", "--release",
                    "--manifest-path", os.path.join(ROOT, "ffs2", "Cargo.toml")],
                   check=True, env=env, stdout=subprocess.DEVNULL)
    if not os.path.exists(exe):
        raise RuntimeError("ffs2-mkfs was not produced")
    return exe


def main() -> int:
    for path in (BIOS, FS_BASE, KERNEL):
        if not os.path.exists(path):
            print(f"missing {path}; run make all")
            return 2
    if shutil.which("gcc") is None:
        print("linux-abi: gcc not found; cannot build the glibc probes")
        return 2
    # Debian puts the loader in /lib64 and libc in /lib/x86_64-linux-gnu;
    # Arch/Fedora use /usr/lib.  Accept an explicit override so a CI host can
    # point at a staged glibc, then probe the common layouts.
    def _first(cands, env):
        v = os.environ.get(env)
        if v:
            return os.path.realpath(v)
        for c in cands:
            if os.path.exists(c):
                return os.path.realpath(c)
        return None

    ld_so = _first([
        "/lib64/ld-linux-x86-64.so.2",
        "/usr/lib/ld-linux-x86-64.so.2",
        "/lib/x86_64-linux-gnu/ld-linux-x86-64.so.2",
        "/usr/lib64/ld-linux-x86-64.so.2",
    ], "FERRUM_LD_SO")
    libc = _first([
        "/lib/x86_64-linux-gnu/libc.so.6",
        "/usr/lib/libc.so.6",
        "/lib64/libc.so.6",
        "/usr/lib64/libc.so.6",
    ], "FERRUM_LIBC")
    if not ld_so or not libc:
        print("linux-abi: host ld-linux/libc.so.6 not found (need glibc dev/runtime)")
        return 2
    nss_files = os.environ.get("FERRUM_LIBNSS_FILES")
    if nss_files:
        nss_files = os.path.realpath(nss_files)
    else:
        nss_files = None
        for cand in (
            "/lib/x86_64-linux-gnu/libnss_files.so.2",
            "/usr/lib/x86_64-linux-gnu/libnss_files.so.2",
            "/usr/lib/libnss_files.so.2",
            "/lib64/libnss_files.so.2",
            "/usr/lib64/libnss_files.so.2",
        ):
            if os.path.exists(cand):
                nss_files = cand
                break
    if nss_files is None:
        print("linux-abi: host libnss_files.so.2 not found (needed for getpwuid)")
        return 2

    work = tempfile.mkdtemp(prefix="ferrum-linux-work-")
    transcript = []
    failures = []
    try:
        src = os.path.join(work, "hello.c")
        exe = os.path.join(work, "hello-glibc")
        with open(src, "w") as f:
            f.write(SOURCE)
        subprocess.run(["gcc", "-static", "-O2", "-no-pie", src, "-o", exe], check=True)
        dyn = os.path.join(work, "hello-dyn")
        subprocess.run(["gcc", "-O2", "-no-pie", src, "-o", dyn], check=True)
        pie = os.path.join(work, "hello-pie")
        subprocess.run(["gcc", "-O2", src, "-o", pie], check=True)
        brkprobe = os.path.join(work, "brk-probe")
        subprocess.run(
            ["gcc", "-O2", "-fPIE", "-pie",
             os.path.join(ROOT, "tests", "linux", "brk_probe.c"),
             "-o", brkprobe],
            check=True,
        )
        high = os.path.join(work, "high-mmap")
        subprocess.run(
            ["gcc", "-O2", "-no-pie",
             os.path.join(ROOT, "tests", "linux", "high_mmap.c"), "-o", high],
            check=True,
        )
        mmprobe = os.path.join(work, "mmprobe")
        subprocess.run(
            ["gcc", "-static", "-O2", "-no-pie",
             os.path.join(ROOT, "tests", "linux", "mm_probe.c"), "-o", mmprobe],
            check=True,
        )
        demandprobe = os.path.join(work, "demand-mmap")
        subprocess.run(
            ["gcc", "-static", "-O2", "-no-pie",
             os.path.join(ROOT, "tests", "linux", "demand_mmap.c"),
             "-o", demandprobe],
            check=True,
        )
        cowprobe = os.path.join(work, "cow-fork")
        subprocess.run(
            ["gcc", "-static", "-O2", "-no-pie",
             os.path.join(ROOT, "tests", "linux", "cow_fork.c"),
             "-o", cowprobe],
            check=True,
        )
        vmaprobe = os.path.join(work, "vma-fork")
        subprocess.run(
            ["gcc", "-static", "-O2", "-no-pie",
             os.path.join(ROOT, "tests", "linux", "vma_fork.c"),
             "-o", vmaprobe],
            check=True,
        )
        pagecacheprobe = os.path.join(work, "pagecache-probe")
        subprocess.run(
            ["gcc", "-static", "-O2", "-no-pie",
             os.path.join(ROOT, "tests", "linux", "pagecache_probe.c"),
             "-o", pagecacheprobe],
            check=True,
        )
        pidfdprobe = os.path.join(work, "pidfdprobe")
        subprocess.run(
            ["gcc", "-static", "-O2", "-no-pie",
             os.path.join(ROOT, "tests", "linux", "pidfd_probe.c"), "-o", pidfdprobe],
            check=True,
        )
        timeprobe = os.path.join(work, "timeprobe")
        subprocess.run(
            ["gcc", "-O2", "-no-pie",
             os.path.join(ROOT, "tests", "linux", "time_probe.c"), "-o", timeprobe],
            check=True,
        )
        atprobe = os.path.join(work, "atprobe")
        subprocess.run(
            ["gcc", "-O2", "-no-pie",
             os.path.join(ROOT, "tests", "linux", "at_probe.c"), "-o", atprobe],
            check=True,
        )
        proctabprobe = os.path.join(work, "proctabprobe")
        subprocess.run(
            ["gcc", "-O2", "-no-pie",
             os.path.join(ROOT, "tests", "linux", "proctab_probe.c"),
             "-o", proctabprobe],
            check=True,
        )
        mprotprobe = os.path.join(work, "mprotect-probe")
        subprocess.run(
            ["gcc", "-O2", "-no-pie",
             os.path.join(ROOT, "tests", "linux", "mprotect_probe.c"),
             "-o", mprotprobe],
            check=True,
        )
        statxprobe = os.path.join(work, "statxprobe")
        subprocess.run(
            ["gcc", "-O2", "-no-pie",
             os.path.join(ROOT, "tests", "linux", "statx_probe.c"), "-o", statxprobe],
            check=True,
        )
        selectprobe = os.path.join(work, "selectprobe")
        subprocess.run(
            ["gcc", "-O2", "-no-pie",
             os.path.join(ROOT, "tests", "linux", "select_probe.c"), "-o", selectprobe],
            check=True,
        )
        inotifyprobe = os.path.join(work, "inotifyprobe")
        subprocess.run(
            ["gcc", "-static", "-O2", "-no-pie",
             os.path.join(ROOT, "tests", "linux", "inotify_probe.c"),
             "-o", inotifyprobe],
            check=True,
        )
        cwdprobe = os.path.join(work, "cwdprobe")
        subprocess.run(
            ["gcc", "-static", "-O2", "-no-pie",
             os.path.join(ROOT, "tests", "linux", "cwd_probe.c"),
             "-o", cwdprobe],
            check=True,
        )
        lockprobe = os.path.join(work, "lockprobe")
        subprocess.run(
            ["gcc", "-static", "-O2", "-no-pie",
             os.path.join(ROOT, "tests", "linux", "lock_probe.c"),
             "-o", lockprobe],
            check=True,
        )
        pwrite_probe = os.path.join(work, "pwriteprobe")
        subprocess.run(
            ["gcc", "-static", "-O2", "-no-pie",
             os.path.join(ROOT, "tests", "linux", "pwrite_probe.c"),
             "-o", pwrite_probe],
            check=True,
        )
        statfsprobe = os.path.join(work, "statfsprobe")
        subprocess.run(
            ["gcc", "-static", "-O2", "-no-pie",
             os.path.join(ROOT, "tests", "linux", "statfs_probe.c"),
             "-o", statfsprobe],
            check=True,
        )
        fs_txn_probe = os.path.join(work, "fstxnprobe")
        subprocess.run(
            ["gcc", "-static", "-O2", "-no-pie",
             os.path.join(ROOT, "tests", "linux", "fs_txn_probe.c"),
             "-o", fs_txn_probe],
            check=True,
        )
        randomprobe = os.path.join(work, "randomprobe")
        subprocess.run(
            ["gcc", "-static", "-O2", "-no-pie",
             os.path.join(ROOT, "tests", "linux", "random_probe.c"),
             "-o", randomprobe],
            check=True,
        )
        unlinkprobe = os.path.join(work, "unlinkopen")
        subprocess.run(
            ["gcc", "-static", "-O2", "-no-pie",
             os.path.join(ROOT, "tests", "linux", "unlink_open_probe.c"),
             "-o", unlinkprobe],
            check=True,
        )
        fdprobe = os.path.join(work, "fdtable")
        subprocess.run(
            ["gcc", "-static", "-O2", "-no-pie", "-pthread",
             os.path.join(ROOT, "tests", "linux", "fdtable.c"), "-o", fdprobe],
            check=True,
        )
        permprobe = os.path.join(work, "permprobe")
        subprocess.run(
            ["gcc", "-static", "-O2", "-no-pie", "-pthread",
             os.path.join(ROOT, "tests", "linux", "perm_probe.c"), "-o", permprobe],
            check=True,
        )
        argexecprobe = os.path.join(work, "argexec-probe")
        subprocess.run(
            ["gcc", "-static", "-O2", "-no-pie",
             os.path.join(ROOT, "tests", "linux", "argexec_probe.c"),
             "-o", argexecprobe],
            check=True,
        )
        linkprobe = os.path.join(work, "linkprobe")
        subprocess.run(
            ["gcc", "-static", "-O2", "-no-pie",
             os.path.join(ROOT, "tests", "linux", "link_probe.c"), "-o", linkprobe],
            check=True,
        )
        utimeprobe = os.path.join(work, "utimeprobe")
        subprocess.run(
            ["gcc", "-static", "-O2", "-no-pie",
             os.path.join(ROOT, "tests", "linux", "utime_probe.c"),
             "-o", utimeprobe],
            check=True,
        )
        passwdprobe = os.path.join(work, "passwdprobe")
        subprocess.run(
            ["gcc", "-O2", "-no-pie",
             os.path.join(ROOT, "tests", "linux", "passwd_probe.c"),
             "-o", passwdprobe],
            check=True,
        )
        modernprobe = os.path.join(work, "modernprobe")
        subprocess.run(
            ["gcc", "-static", "-O2", "-no-pie",
             os.path.join(ROOT, "tests", "linux", "modern_probe.c"),
             "-o", modernprobe],
            check=True,
        )
        seccompprobe = os.path.join(work, "seccompprobe")
        subprocess.run(
            ["gcc", "-static", "-O2", "-no-pie",
             os.path.join(ROOT, "tests", "linux", "seccomp_probe.c"),
             "-o", seccompprobe],
            check=True,
        )
        sigsysprobe = os.path.join(work, "sigsysprobe")
        subprocess.run(
            ["gcc", "-static", "-O2", "-no-pie", "-pthread",
             os.path.join(ROOT, "tests", "linux", "seccomp_sigsys_probe.c"),
             "-o", sigsysprobe],
            check=True,
        )
        sigmaskprobe = os.path.join(work, "sigmaskprobe")
        subprocess.run(
            ["gcc", "-static", "-O2", "-no-pie", "-pthread",
             os.path.join(ROOT, "tests", "linux", "sigmask_probe.c"),
             "-o", sigmaskprobe],
            check=True,
        )
        secprobe = os.path.join(work, "secprobe")
        subprocess.run(
            ["gcc", "-static", "-O2", "-no-pie", "-pthread",
             os.path.join(ROOT, "tests", "linux", "sec_probe.c"),
             "-o", secprobe],
            check=True,
        )
        timerprobe = os.path.join(work, "timerprobe")
        subprocess.run(
            ["gcc", "-static", "-O2", "-no-pie",
             os.path.join(ROOT, "tests", "linux", "timer_probe.c"),
             "-o", timerprobe],
            check=True,
        )
        adminprobe = os.path.join(work, "adminprobe")
        subprocess.run(
            ["gcc", "-static", "-O2", "-no-pie",
             os.path.join(ROOT, "tests", "linux", "admin_probe.c"),
             "-o", adminprobe],
            check=True,
        )
        procprobe = os.path.join(work, "procprobe")
        subprocess.run(
            ["gcc", "-static", "-O2", "-no-pie",
             os.path.join(ROOT, "tests", "linux", "proc_probe.c"),
             "-o", procprobe],
            check=True,
        )
        sysfsprobe = os.path.join(work, "sysfsprobe")
        subprocess.run(
            ["gcc", "-static", "-O2", "-no-pie",
             os.path.join(ROOT, "tests", "linux", "sysfs_probe.c"),
             "-o", sysfsprobe],
            check=True,
        )
        procsysgate = os.path.join(work, "procsysgate")
        subprocess.run(
            ["gcc", "-static", "-O2", "-no-pie",
             os.path.join(ROOT, "tests", "linux", "procsys_gate.c"),
             "-o", procsysgate],
            check=True,
        )
        gapprobe = os.path.join(work, "abi-gap-probe")
        subprocess.run(
            ["gcc", "-static", "-O2", "-no-pie", "-pthread",
             os.path.join(ROOT, "tests", "linux", "abi_gap_probe.c"),
             "-o", gapprobe],
            check=True,
        )
        numaprobe = os.path.join(work, "numa-probe")
        subprocess.run(
            ["gcc", "-static", "-O2", "-no-pie",
             os.path.join(ROOT, "tests", "linux", "numa_probe.c"),
             "-o", numaprobe],
            check=True,
        )
        mountapiprobe = os.path.join(work, "mountapi-probe")
        subprocess.run(
            ["gcc", "-static", "-O2", "-no-pie",
             os.path.join(ROOT, "tests", "linux", "mountapi_probe.c"),
             "-o", mountapiprobe],
            check=True,
        )
        enosysprobe = os.path.join(work, "enosys-probe")
        subprocess.run(
            ["gcc", "-static", "-O2", "-no-pie",
             os.path.join(ROOT, "tests", "linux", "enosys_probe.c"),
             "-o", enosysprobe],
            check=True,
        )
        nsprobe = os.path.join(work, "nsprobe")
        subprocess.run(
            ["gcc", "-static", "-O2", "-no-pie",
             os.path.join(ROOT, "tests", "linux", "ns_probe.c"),
             "-o", nsprobe],
            check=True,
        )
        dmprobe = os.path.join(work, "data-movement-probe")
        subprocess.run(
            ["gcc", "-static", "-O2", "-no-pie",
             os.path.join(ROOT, "tests", "linux", "data_movement_probe.c"),
             "-o", dmprobe],
            check=True,
        )
        fileabiprobe = os.path.join(work, "fileabi-probe")
        subprocess.run(
            ["gcc", "-static", "-O2",
             os.path.join(ROOT, "tests", "linux", "fileabi_probe.c"),
             "-o", fileabiprobe],
            check=True,
        )
        parityprobe = os.path.join(work, "syscall-parity-probe")
        subprocess.run(
            ["gcc", "-static", "-O2", "-no-pie",
             os.path.join(ROOT, "tests", "linux", "syscall_parity_probe.c"),
             "-o", parityprobe],
            check=True,
        )
        uringprobe = os.path.join(work, "io-uring-probe")
        subprocess.run(
            ["gcc", "-static", "-O2", "-pthread",
             os.path.join(ROOT, "tests", "linux", "io_uring_probe.c"),
             "-o", uringprobe],
            check=True,
        )
        procabiprobe = os.path.join(work, "procabi-probe")
        subprocess.run(
            ["gcc", "-static", "-O2", "-pthread",
             os.path.join(ROOT, "tests", "linux", "procabi_probe.c"),
             "-o", procabiprobe],
            check=True,
        )
        glibcmodern = os.path.join(work, "glibcmodern")
        subprocess.run(
            ["gcc", "-static", "-O2", "-no-pie",
             os.path.join(ROOT, "tests", "linux", "glibc_modern_probe.c"),
             "-o", glibcmodern],
            check=True,
        )
        avx512probe = os.path.join(work, "avx512probe")
        subprocess.run(
            ["gcc", "-static", "-O2", "-no-pie", "-mavx512f",
             os.path.join(ROOT, "tests", "linux", "avx512_probe.c"),
             "-o", avx512probe],
            check=True,
        )

        fs = os.path.join(work, "ffs2.img")
        shutil.copyfile(FS_BASE, fs)
        hostfs = build_hostfs()
        for host, guest in (
            (exe, "/bin/hello-glibc"),
            (dyn, "/bin/hello-dyn"),
            (pie, "/bin/hello-pie"),
            (brkprobe, "/bin/brk-probe"),
            (high, "/bin/high-mmap"),
            (mmprobe, "/bin/mmprobe"),
            (demandprobe, "/bin/demand-mmap"),
            (cowprobe, "/bin/cow-fork"),
            (vmaprobe, "/bin/vma-fork"),
            (pagecacheprobe, "/bin/pagecache-probe"),
            (pidfdprobe, "/bin/pidfdprobe"),
            (timeprobe, "/bin/timeprobe"),
            (atprobe, "/bin/atprobe"),
            (proctabprobe, "/bin/proctabprobe"),
            (mprotprobe, "/bin/mprotect-probe"),
            (statxprobe, "/bin/statxprobe"),
            (selectprobe, "/bin/selectprobe"),
            (fdprobe, "/bin/fdtable"),
            (unlinkprobe, "/bin/unlinkopen"),
            (fs_txn_probe, "/bin/fstxnprobe"),
            (randomprobe, "/bin/randomprobe"),
            (statfsprobe, "/bin/statfsprobe"),
            (lockprobe, "/bin/lockprobe"),
            (pwrite_probe, "/bin/pwriteprobe"),
            (cwdprobe, "/bin/cwdprobe"),
            (inotifyprobe, "/bin/inotifyprobe"),
            (permprobe, "/bin/permprobe"),
            (argexecprobe, "/bin/argexec-probe"),
            (linkprobe, "/bin/linkprobe"),
            (utimeprobe, "/bin/utimeprobe"),
            (passwdprobe, "/bin/passwdprobe"),
            (nss_files, "/lib/libnss_files.so.2"),
            (modernprobe, "/bin/modernprobe"),
            (seccompprobe, "/bin/seccompprobe"),
            (sigsysprobe, "/bin/sigsysprobe"),
            (sigmaskprobe, "/bin/sigmaskprobe"),
            (secprobe, "/bin/secprobe"),
            (timerprobe, "/bin/timerprobe"),
            (adminprobe, "/bin/adminprobe"),
            (procprobe, "/bin/procprobe"),
            (sysfsprobe, "/bin/sysfsprobe"),
            (procsysgate, "/bin/procsysgate"),
            (gapprobe, "/bin/abi-gap-probe"),
            (numaprobe, "/bin/numa-probe"),
            (mountapiprobe, "/bin/mountapi-probe"),
            (enosysprobe, "/bin/enosys-probe"),
            (dmprobe, "/bin/data-movement-probe"),
            (nsprobe, "/bin/nsprobe"),
            (fileabiprobe, "/bin/fileabi-probe"),
            (parityprobe, "/bin/syscall-parity-probe"),
            (uringprobe, "/bin/io-uring-probe"),
            (procabiprobe, "/bin/procabi-probe"),
            (glibcmodern, "/bin/glibcmodern"),
            (avx512probe, "/bin/avx512probe"),
            (ld_so, "/lib64/ld-linux-x86-64.so.2"),
            (libc, "/lib/libc.so.6"),
        ):
            subprocess.run([hostfs, "--image", fs, "--put", host, guest],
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

        # Extra volumes for the timestamp probe: a writable FFS2 filesystem at
        # ata1m and a FAT32 filesystem at ata1s.  Both are tiny 64 MiB images.
        ffs2_img = os.path.join(work, "utime-ffs2.img")
        subprocess.run(
            [build_ffs2_mkfs(), "--size-mb", "64", "--label", "UTIME",
             "--out", ffs2_img],
            check=True, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE,
        )
        fat_img = os.path.join(work, "utime-fat.img")
        with open(fat_img, "wb") as f:
            f.truncate(64 * 1024 * 1024)
        subprocess.run(
            ["mkfs.vfat", "-F", "32", "-n", "UTIMEFAT", fat_img],
            check=True, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE,
        )

        # Dedicated writable FFS2 volume for the page-cache probe (ata0s).
        # The runtime cache is RAM-derived (up to 128 MiB), so the eviction
        # file is capacity + 16 MiB and the bench file is 96 MiB; 512 MiB
        # leaves room for both plus the 64 MiB mapping fixture.
        pagecache_img = os.path.join(work, "pagecache-ffs2.img")
        subprocess.run(
            [build_ffs2_mkfs(), "--size-mb", "512", "--label", "PCACHE",
             "--out", pagecache_img],
            check=True, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE,
        )

        q = Qemu(disk, extra_drives=[(1, pagecache_img), (2, ffs2_img),
                                     (3, fat_img)])
        try:
            q.start()
            # A loaded CI host can starve TCG for many minutes while the
            # loader copies a ~12 MiB kernel through BIOS disk reads; the
            # default stays 180 s, and FERRUM_BOOT_TIMEOUT raises it for a
            # contended developer machine without weakening CI.
            boot = q.read_until(
                rb"ferrum:/# ",
                int(os.environ.get("FERRUM_BOOT_TIMEOUT", "180")),
            )
            transcript.append(boot)
            if b"FerrumOS" not in boot:
                failures.append("kernel did not boot")

            q.send("linux")
            out = q.read_until(rb"ferrum:/# ", 30)
            transcript.append(out)
            if b"FerrumOS linux ABI fixture: hello from a static Linux ELF at 0x400000" not in out:
                failures.append("fixture banner missing")
            if b"fixture: write/exit syscall path complete" not in out:
                failures.append("fixture second write missing")
            if not re.search(rb"linux: pid \d+ exited \(0\)", out):
                failures.append("fixture did not exit 0")

            q.send("linux /disk/bin/hello-glibc")
            out2 = q.read_until(rb"ferrum:/# ", 40)
            transcript.append(out2)
            if b"FerrumOS: hello from a static glibc Linux binary" not in out2:
                failures.append("glibc banner missing")
            if b"pid=" not in out2 or b"uid=0" not in out2:
                failures.append("glibc printf output missing")
            if not re.search(rb"linux: pid \d+ exited \(0\)", out2):
                failures.append("glibc binary did not exit 0")

            # Modern static glibc: on a x86-64-v4 distro (CachyOS/Arch
            # glibc 2.40+) the startup path executes EVEX/ZMM instructions
            # unconditionally.  This probe must print and exit 0, which
            # requires the kernel to enable the AVX-512 XCR0 state.
            q.send("linux /disk/bin/glibcmodern")
            out_modern = q.read_until(rb"ferrum:/# ", 60)
            transcript.append(out_modern)
            if b"GLIBC-MODERN-OK static" not in out_modern:
                failures.append(
                    "modern static glibc probe did not print; got:\n"
                    + out_modern.decode("utf-8", "replace")[-2000:])
            if not re.search(rb"linux: pid \d+ exited \(0\)", out_modern):
                failures.append("modern static glibc probe did not exit 0")

            # Direct ZMM store: #UD unless XCR0 bits 5..7 are enabled.
            # QEMU 8.2 TCG does not advertise AVX-512, so the probe reports
            # AVX512-SKIP there; a real AVX-512 CPU must report OK (or FAIL,
            # which means the kernel did not enable the state).
            q.send("linux /disk/bin/avx512probe")
            out_avx = q.read_until(rb"ferrum:/# ", 60)
            transcript.append(out_avx)
            if b"AVX512-FAIL" in out_avx:
                failures.append(
                    "AVX-512 CPU present but XCR0 state missing; got:\n"
                    + out_avx.decode("utf-8", "replace")[-2000:])
            elif b"AVX512-SKIP" not in out_avx:
                if b"AVX512-OK zmm=0" not in out_avx:
                    failures.append(
                        "AVX-512 ZMM probe did not print; got:\n"
                        + out_avx.decode("utf-8", "replace")[-2000:])
            if not re.search(rb"linux: pid \d+ exited \(0\)", out_avx):
                failures.append("AVX-512 probe did not exit 0")

            # execve argv/envp values are not path buffers: an 8 KiB value
            # must survive the self-exec and the child's exit status is 42.
            q.send("linux /disk/bin/argexec-probe")
            out_execenv = q.read_until(rb"ferrum:/# ", 90)
            transcript.append(out_execenv)
            if b"ARGEXEC-OK 8191" not in out_execenv:
                failures.append("8 KiB exec environment value did not survive")
            if not re.search(rb"linux: pid \d+ exited \(42\)", out_execenv):
                failures.append("argexec probe did not exit 42")

            q.send("linux-dyn /disk/bin/hello-dyn")
            out3 = q.read_until(rb"ferrum:/# ", 45)
            transcript.append(out3)
            if b"FerrumOS" not in out3:
                failures.append("dynamic glibc banner missing")
            if b"pid=" not in out3 or b"uid=0" not in out3:
                failures.append("dynamic glibc printf output missing")
            if not re.search(rb"linux-dyn: pid \d+ exited \(0\)", out3):
                failures.append("dynamic glibc binary did not exit 0")

            q.send("linux-dyn /disk/bin/hello-pie")
            out4 = q.read_until(rb"ferrum:/# ", 45)
            transcript.append(out4)
            if b"FerrumOS" not in out4:
                failures.append("PIE glibc banner missing")
            if b"pid=" not in out4 or b"uid=0" not in out4:
                failures.append("PIE glibc printf output missing")

            # PIE heap must not overwrite ld.so at LD_BASE.
            q.send("linux /disk/bin/brk-probe")
            out_brk = q.read_until(rb"ferrum:/# ", 60)
            transcript.append(out_brk)
            if b"BRK-OK" not in out_brk or b"BRK-FAIL" in out_brk:
                failures.append(
                    "PIE brk/loader guard failed; got:\n"
                    + out_brk.decode("utf-8", "replace")[-1200:])
            if not re.search(rb"linux: pid \d+ exited \(0\)", out_brk):
                failures.append("PIE brk probe did not exit 0")
            if not re.search(rb"linux-dyn: pid \d+ exited \(0\)", out4):
                failures.append("PIE glibc binary did not exit 0")

            q.send("linux-dyn /disk/bin/high-mmap")
            # 4 GiB anonymous and file-backed mappings under TCG need more
            # than two minutes when the host is loaded; this only lengthens
            # the wait, the assertions are unchanged.
            out5 = q.read_until(rb"ferrum:/# ", 300)
            transcript.append(out5)
            anon = re.search(rb"HIGH-ANON-OK (0x[0-9a-fA-F]+) (\d+)", out5)
            if anon is None:
                failures.append("high anonymous mmap above 4 GiB (no HIGH-ANON-OK)")
            elif int(anon.group(1), 16) <= 0xFFFFFFFF:
                failures.append("high anonymous mmap above 4 GiB")
            fmap = re.search(rb"HIGH-FILE-OK (0x[0-9a-fA-F]+) (\d+)", out5)
            if fmap is None:
                failures.append("high file-backed mmap above 4 GiB (no HIGH-FILE-OK)")
            elif int(fmap.group(1), 16) <= 0xFFFFFFFF:
                failures.append("high file-backed mmap above 4 GiB")
            if not re.search(rb"linux-dyn: pid \d+ exited \(0\)", out5):
                failures.append("high mmap probe did not exit 0")

            q.send("linux /disk/bin/mmprobe")
            out_mm = q.read_until(rb"ferrum:/# ", 120)
            transcript.append(out_mm)
            for marker in (
                b"MINCORE-OK", b"MLOCK-OK", b"MADV-OK", b"MREMAP-GROW-OK",
                b"MREMAP-SHRINK-OK", b"MREMAP-MOVE-OK", b"FILE-MREMAP-OK",
                b"MM-PROBE-OK",
            ):
                if marker not in out_mm:
                    failures.append(
                        "mm probe: missing " + marker.decode())
            if b"MM-FAIL" in out_mm:
                failures.append("mm probe: MM-FAIL reported")
            if not re.search(rb"linux: pid \d+ exited \(0\)", out_mm):
                failures.append("mm probe did not exit 0")

            q.send("linux /disk/bin/demand-mmap")
            out_dm = q.read_until(rb"ferrum:/# ", 180)
            transcript.append(out_dm)
            for marker in (
                b"DEMAND-LAZY-OK", b"DEMAND-MINCORE-OK", b"DEMAND-ZERO-OK",
                b"DEMAND-PROT-OK", b"DEMAND-MREMAP-OK", b"DEMAND-MADV-OK",
                b"DEMAND-MAPS-OK", b"DEMAND-MMAP-OK",
            ):
                if marker not in out_dm:
                    failures.append(
                        "demand mmap probe: " + marker.decode() + " missing; got:\n"
                        + out_dm.decode("utf-8", "replace")[-1200:])
            if b"DEMAND-FAIL" in out_dm:
                failures.append("demand mmap probe reported a failure")
            if not re.search(rb"linux: pid \d+ exited \(0\)", out_dm):
                failures.append("demand mmap probe did not exit 0")

            # mprotect(2) behaviour and madvise(MADV_REMOVE/MADV_DONTNEED).
            # Each marker is a behavioural result (a store that landed, a
            # SIGSEGV that was delivered, a range that read as zeros, RSS that
            # fell), not merely a return code.
            q.send("linux /disk/bin/mprotect-probe")
            out_mp = q.read_until(rb"ferrum:/# ", 240)
            transcript.append(out_mp)
            for marker in (
                b"MPROTECT-RW-OK", b"MPROTECT-SEGV-OK", b"MPROTECT-MAPS-OK",
                b"MPROTECT-ENOMEM-OK", b"MPROTECT-ENOMEM-MID-OK",
                b"MPROTECT-EXEC-OK", b"MPROTECT-MAPS-EXEC-OK",
                b"MPROTECT-NX-OK",
                b"MPROTECT-REMOVE-ANON-OK", b"MPROTECT-REMOVE-HOLE-OK",
                b"MPROTECT-REMOVE-UNMAPPED-OK", b"MPROTECT-REMOVE-PRIVATE-OK",
                b"MPROTECT-REMOVE-SHARED-ANON-OK", b"MPROTECT-REMOVE-RSS-OK",
                b"MPROTECT-REMOVE-OK", b"MPROTECT-REMOVE-FILE-OK",
                b"MPROTECT-REMOVE-SIZE-OK", b"MPROTECT-REMOVE-UNALIGNED-OK",
                b"MPROTECT-DONTNEED-OK",
                b"MPROTECT RESULT PASS",
            ):
                if marker not in out_mp:
                    failures.append(
                        "mprotect probe: " + marker.decode() + " missing; got:\n"
                        + out_mp.decode("utf-8", "replace")[-2000:])
            if b"MPROTECT-FAIL" in out_mp or b"MPROTECT RESULT FAIL" in out_mp:
                failures.append(
                    "mprotect probe reported a failure; got:\n"
                    + out_mp.decode("utf-8", "replace")[-2000:])
            if not re.search(rb"linux: pid \d+ exited \(0\)", out_mp):
                failures.append("mprotect probe did not exit 0")

            q.send("linux /disk/bin/cow-fork")
            out_cow = q.read_until(rb"ferrum:/# ", 240)
            transcript.append(out_cow)
            for marker in (
                b"COW-WRITE-OK", b"COW-EXIT-FREE-OK", b"COW-MEMFD-SHARED-OK",
                b"COW-ANON-SHARED-OK", b"COW-LAZY-FORK-OK",
                b"COW-CYCLES-OK", b"COW-FORK-OK",
            ):
                if marker not in out_cow:
                    failures.append(
                        "cow fork probe: " + marker.decode() + " missing; got:\n"
                        + out_cow.decode("utf-8", "replace")[-1600:])
            if b"COW-FAIL" in out_cow:
                failures.append("cow fork probe reported a failure")
            if not re.search(rb"linux: pid \d+ exited \(0\)", out_cow):
                failures.append("cow fork probe did not exit 0")

            # Dynamic per-address-space VMA table: 7200 mappings, COW fork,
            # unmap and repeated fork/exit under constant VMA load.  The old
            # machine-wide 4096-entry table failed this probe at mmap time.
            q.send("linux /disk/bin/vma-fork")
            out_vma = q.read_until(rb"ferrum:/# ", 600)
            transcript.append(out_vma)
            for marker in (
                b"VMA-MAPS-OK", b"VMA-COW-OK", b"VMA-UNMAP-OK",
                b"VMA-CYCLES-OK", b"VMA-LEAK-OK", b"VMA-FORK-OK",
            ):
                if marker not in out_vma:
                    failures.append(
                        "vma fork probe: " + marker.decode() + " missing; got:\n"
                        + out_vma.decode("utf-8", "replace")[-2000:])
            if b"VMA-FAIL" in out_vma:
                failures.append(
                    "vma fork probe reported a failure; got:\n"
                    + out_vma.decode("utf-8", "replace")[-2000:])
            if not re.search(rb"linux: pid \d+ exited \(0\)", out_vma):
                failures.append("vma fork probe did not exit 0")

            # File-backed page cache on a dedicated FFS2 volume.  Phase 1
            # proves lazy 64 MiB mappings, page sharing, private COW,
            # truncate invalidation and bounded eviction; the harness then
            # unmounts and remounts and phase 2 proves stale pages cannot
            # survive the mount-generation change.
            q.send("mkdir /mnt")
            q.read_until(rb"ferrum:/# ", 30)
            q.send("mount ffs2 ata0s /mnt/pc")
            out_pcm = q.read_until(rb"ferrum:/# ", 60)
            transcript.append(out_pcm)
            if b"ferrumfs2" not in out_pcm:
                failures.append(
                    "page cache: FFS2 mount failed; got:\n"
                    + out_pcm.decode("utf-8", "replace")[-700:])
            q.send("linux /disk/bin/pagecache-probe /mnt/pc phase1")
            # 64 MiB sparse fill + eviction is the heaviest single TCG step;
            # give a loaded host enough time without weakening the markers.
            out_pc = q.read_until(rb"ferrum:/# ", 3600)
            transcript.append(out_pc)
            for marker in (
                b"PC-CAPACITY-OK", b"PC-LAZY-OK", b"PC-MINCORE-OK",
                b"PC-SHARE-OK", b"PC-COW-OK", b"PC-DONTNEED-OK", b"PC-EOF-OK",
                b"PC-FORK-OK", b"PC-TRUNC-OK", b"PC-SHARED-WRITE-OK",
                b"PC-EVICT-OK", b"PC-RELOAD-OK", b"PC-PHASE1-OK",
            ):
                if marker not in out_pc:
                    failures.append(
                        "page cache: " + marker.decode() + " missing; got:\n"
                        + out_pc.decode("utf-8", "replace")[-2500:])
            if b"PC-FAIL" in out_pc:
                failures.append(
                    "page cache phase1 reported a failure; got:\n"
                    + out_pc.decode("utf-8", "replace")[-2500:])
            if not re.search(rb"linux: pid \d+ exited \(0\)", out_pc):
                failures.append("page cache phase1 did not exit 0")
            q.send("umount /mnt/pc")
            out_pcu = q.read_until(rb"ferrum:/# ", 60)
            transcript.append(out_pcu)
            if b"detached" not in out_pcu:
                failures.append(
                    "page cache: umount failed; got:\n"
                    + out_pcu.decode("utf-8", "replace")[-700:])
            q.send("mount ffs2 ata0s /mnt/pc")
            out_pcr = q.read_until(rb"ferrum:/# ", 60)
            transcript.append(out_pcr)
            if b"ferrumfs2" not in out_pcr:
                failures.append(
                    "page cache: remount failed; got:\n"
                    + out_pcr.decode("utf-8", "replace")[-700:])
            q.send("linux /disk/bin/pagecache-probe /mnt/pc phase2")
            out_pc2 = q.read_until(rb"ferrum:/# ", 120)
            transcript.append(out_pc2)
            for marker in (b"PC-STALE-OK", b"PC-PHASE2-OK"):
                if marker not in out_pc2:
                    failures.append(
                        "page cache: " + marker.decode() + " missing; got:\n"
                        + out_pc2.decode("utf-8", "replace")[-1500:])
            if b"PC-FAIL" in out_pc2:
                failures.append(
                    "page cache phase2 reported a failure; got:\n"
                    + out_pc2.decode("utf-8", "replace")[-1500:])
            if not re.search(rb"linux: pid \d+ exited \(0\)", out_pc2):
                failures.append("page cache phase2 did not exit 0")
            q.send("umount /mnt/pc")
            q.read_until(rb"ferrum:/# ", 60)

            q.send("linux /disk/bin/pidfdprobe")
            out_pidfd = q.read_until(rb"ferrum:/# ", 120)
            transcript.append(out_pidfd)
            for marker in (b"PIDFD-SELF-OK", b"PIDFD-REUSE-OK",
                           b"PIDFD-CLONE3-OK",
                           b"PIDFD-TERM-OK", b"PIDFD-KILL-OK",
                           b"PIDFD-OK"):
                if marker not in out_pidfd:
                    failures.append(
                        "pidfd probe: " + marker.decode() + " missing; got:\n"
                        + out_pidfd.decode("utf-8", "replace")[-1200:])
            if b"PIDFD-PERM-OK" not in out_pidfd and b"PIDFD-PERM-SKIP" not in out_pidfd:
                failures.append("pidfd probe: permission case missing")
            if b"PIDFD-FAIL" in out_pidfd:
                failures.append("pidfd probe: PIDFD-FAIL reported")
            if not re.search(rb"linux: pid \d+ exited \(0\)", out_pidfd):
                failures.append("pidfd probe did not exit 0")

            q.send("linux-dyn /disk/bin/timeprobe")
            out_time = q.read_until(rb"ferrum:/# ", 90)
            transcript.append(out_time)
            if b"TIME-OK" not in out_time:
                failures.append("time probe: TIME-OK missing")
            if not re.search(rb"linux-dyn: pid \d+ exited \(0\)", out_time):
                failures.append("time probe did not exit 0")
            mt = re.search(rb"TIME t=(\d+) realtime=(\d+)\..* mono=(\d+)\.", out_time)
            if mt is None:
                failures.append("time probe: TIME fields missing")
            else:
                if int(mt.group(1)) < 1577836800:
                    failures.append("time(): not a post-2020 wall clock")
                if int(mt.group(2)) < 1577836800:
                    failures.append("clock_gettime(CLOCK_REALTIME): not post-2020")
                if int(mt.group(3)) >= int(mt.group(2)):
                    failures.append("CLOCK_MONOTONIC is not distinct from realtime")

            q.send("linux-dyn /disk/bin/atprobe")
            out_at = q.read_until(rb"ferrum:/# ", 120)
            transcript.append(out_at)
            for marker in (b"DIR-OK", b"AT-OK", b"PRCTL-OK", b"RUSAGE-OK",
                           b"WAIT4-RUSAGE-OK",
                           b"RUSAGE-CPU", b"RUSAGE-CHILDREN-OK",
                           b"SYSINFO-OK", b"SYSINFO-LOADS-OK",
                           b"RENAME2-OK noreplace=EEXIST",
                           b"RENAME2-OK noreplace-free",
                           b"RENAME2-OK exchange-swapped",
                           b"RENAME2-OK exchange-missing=ENOENT",
                           b"RENAME2-OK whiteout=EOPNOTSUPP",
                           b"RENAME2-OK unknown-flag=EINVAL",
                           b"PDEATHSIG-OK roundtrip=15",
                           b"PDEATHSIG-OK sigkill=EINVAL",
                           b"PDEATHSIG-OK delivered-on-parent-exit",
                           b"SYSINFO-LOADS-LIVE",
                           b"AT-PROBE-OK"):
                if marker not in out_at:
                    failures.append(
                        f"at probe: {marker.decode()} missing; got:\n"
                        + out_at.decode("utf-8", "replace")[-700:])
            # A RUSAGE-FAIL or SYSINFO-FAIL line means the probe's own
            # assertions rejected a fabricated field; surface it explicitly.
            for bad in (b"RUSAGE-FAIL", b"SYSINFO-FAIL", b"RENAME2-FAIL",
                        b"PDEATHSIG-FAIL"):
                if bad in out_at:
                    failures.append(
                        f"at probe: {bad.decode()} reported; got:\n"
                        + out_at.decode("utf-8", "replace")[-700:])
            if not re.search(rb"linux-dyn: pid \d+ exited \(0\)", out_at):
                failures.append("at probe did not exit 0")

            q.send("linux-dyn /disk/bin/proctabprobe")
            out_proctab = q.read_until(rb"ferrum:/# ", 120)
            transcript.append(out_proctab)
            for marker in (b"PROCTAB-OK io ", b"PROCTAB-OK wchan=",
                           b"PROCTAB-OK status ", b"PROCTAB-OK uptime ",
                           b"PROCTAB-PROBE-OK"):
                if marker not in out_proctab:
                    failures.append(
                        f"proctab probe: {marker.decode()} missing; got:\n"
                        + out_proctab.decode("utf-8", "replace")[-900:])
            if b"PROCTAB-FAIL" in out_proctab:
                failures.append(
                    "proctab probe: a live-value check failed; got:\n"
                    + out_proctab.decode("utf-8", "replace")[-900:])
            if not re.search(rb"linux-dyn: pid \d+ exited \(0\)", out_proctab):
                failures.append("proctab probe did not exit 0")

            q.send("linux-dyn /disk/bin/statxprobe")
            out_statx = q.read_until(rb"ferrum:/# ", 90)
            transcript.append(out_statx)
            for marker in (b"STATX-OK", b"STATX-EMPTY-OK",
                           b"STATX-EMPTY-PROBE-OK", b"CPU-OK",
                           b"MEMBARRIER-QUERY=", b"AFFINITY-OK",
                           b"STATX-PROBE-OK"):
                if marker not in out_statx:
                    failures.append(
                        f"statx probe: {marker.decode()} missing; got:\n"
                        + out_statx.decode("utf-8", "replace")[-700:])
            if not re.search(rb"linux-dyn: pid \d+ exited \(0\)", out_statx):
                failures.append("statx probe did not exit 0")

            q.send("linux-dyn /disk/bin/selectprobe")
            out_sel = q.read_until(rb"ferrum:/# ", 90)
            transcript.append(out_sel)
            if b"SELECT-OK" not in out_sel:
                failures.append(
                    "select probe: SELECT-OK missing; got:\n"
                    + out_sel.decode("utf-8", "replace")[-700:])
            # poll() must accept more descriptors than the old 1024 ceiling,
            # which sat below this kernel's own RLIMIT_NOFILE.
            if b"POLL-BIG-OK 1100 descriptors" not in out_sel:
                failures.append(
                    "select probe: poll rejected more than 1024 descriptors; got:\n"
                    + out_sel.decode("utf-8", "replace")[-700:])
            if not re.search(rb"linux-dyn: pid \d+ exited \(0\)", out_sel):
                failures.append("select probe did not exit 0")

            q.send("linux /disk/bin/inotifyprobe")
            out_ino = q.read_until(rb"ferrum:/# ", 180)
            transcript.append(out_ino)
            if b"INOTIFY-OK" not in out_ino:
                failures.append(
                    "inotify probe: INOTIFY-OK missing; got:\n"
                    + out_ino.decode("utf-8", "replace")[-900:])
            if not re.search(rb"linux: pid \d+ exited \(0\)", out_ino):
                failures.append("inotify probe did not exit 0")

            q.send("linux /disk/bin/cwdprobe")
            out_cwd = q.read_until(rb"ferrum:/# ", 120)
            transcript.append(out_cwd)
            if b"CWD-OK" not in out_cwd:
                failures.append(
                    "cwd probe: CWD-OK missing; got:\n"
                    + out_cwd.decode("utf-8", "replace")[-900:])
            if not re.search(rb"linux: pid \d+ exited \(0\)", out_cwd):
                failures.append("cwd probe did not exit 0")

            q.send("linux /disk/bin/lockprobe")
            out_lock = q.read_until(rb"ferrum:/# ", 180)
            transcript.append(out_lock)
            if b"LOCK-OK" not in out_lock:
                failures.append(
                    "lock probe: LOCK-OK missing; got:\n"
                    + out_lock.decode("utf-8", "replace")[-900:])
            if not re.search(rb"linux: pid \d+ exited \(0\)", out_lock):
                failures.append("lock probe did not exit 0")

            q.send("linux /disk/bin/pwriteprobe")
            out_pwrite = q.read_until(rb"ferrum:/# ", 180)
            transcript.append(out_pwrite)
            if b"PWRITE-OK" not in out_pwrite:
                failures.append(
                    "pwrite probe: PWRITE-OK missing; got:\n"
                    + out_pwrite.decode("utf-8", "replace")[-900:])
            if not re.search(rb"linux: pid \d+ exited \(0\)", out_pwrite):
                failures.append("pwrite probe did not exit 0")

            q.send("linux /disk/bin/statfsprobe")
            out_sfs = q.read_until(rb"ferrum:/# ", 120)
            transcript.append(out_sfs)
            for marker in (b"STATFS /", b"STATFS /disk", b"STATFS-OK"):
                if marker not in out_sfs:
                    failures.append(
                        "statfs probe: " + marker.decode() + " missing; got:\n"
                        + out_sfs.decode("utf-8", "replace")[-800:])
            if not re.search(rb"linux: pid \d+ exited \(0\)", out_sfs):
                failures.append("statfs probe did not exit 0")

            # Grouped FFS2 commit from a real Linux-ABI process: begin,
            # write many files, end, verify every byte and that the work cost
            # a bounded number of generations (not one per write).
            q.send("linux /disk/bin/fstxnprobe")
            out_txn = q.read_until(rb"ferrum:/# ", 300)
            transcript.append(out_txn)
            for marker in (b"TXN-BEGIN", b"TXN-WROTE", b"TXN-END",
                           b"TXN-DURABLE", b"TXN-SECOND", b"TXN-OK"):
                if marker not in out_txn:
                    failures.append(
                        "fs txn probe: " + marker.decode() + " missing; got:\n"
                        + out_txn.decode("utf-8", "replace")[-1200:])
            if b"TXN-GROUPED" not in out_txn:
                failures.append(
                    "fs txn probe: grouping was not measured; got:\n"
                    + out_txn.decode("utf-8", "replace")[-1200:])
            if not re.search(rb"linux: pid \d+ exited \(0\)", out_txn):
                failures.append("fs txn probe did not exit 0")

            # A batch left open at process exit must be published by the
            # kernel, and the mount must accept a new one afterwards.  The
            # kernel shell has no `VAR=value cmd` prefix, so pass the mode as
            # the probe's own argv switch.
            q.send("linux /disk/bin/fstxnprobe --exit-open")
            out_open = q.read_until(rb"ferrum:/# ", 300)
            transcript.append(out_open)
            if b"TXN-EXIT-OPEN" not in out_open:
                failures.append(
                    "fs txn exit-open: marker missing; got:\n"
                    + out_open.decode("utf-8", "replace")[-1200:])
            q.send("linux /disk/bin/fstxnprobe")
            out_after = q.read_until(rb"ferrum:/# ", 300)
            transcript.append(out_after)
            if b"TXN-OK" not in out_after:
                failures.append(
                    "fs txn after exit-open: mount did not accept a new "
                    "batch; got:\n"
                    + out_after.decode("utf-8", "replace")[-1200:])

            q.send("linux /disk/bin/randomprobe")
            out_rng = q.read_until(rb"ferrum:/# ", 180)
            transcript.append(out_rng)
            if b"RANDOM-OK" not in out_rng:
                failures.append(
                    "random probe: RANDOM-OK missing; got:\n"
                    + out_rng.decode("utf-8", "replace")[-700:])
            if not re.search(rb"linux: pid \d+ exited \(0\)", out_rng):
                failures.append("random probe did not exit 0")

            q.send("linux /disk/bin/unlinkopen")
            out_uo = q.read_until(rb"ferrum:/# ", 90)
            transcript.append(out_uo)
            if b"UNLINK-OPEN-OK" not in out_uo:
                failures.append(
                    "unlink/open probe: UNLINK-OPEN-OK missing; got:\n"
                    + out_uo.decode("utf-8", "replace")[-700:])
            if not re.search(rb"linux: pid \d+ exited \(0\)", out_uo):
                failures.append("unlink/open probe did not exit 0")

            q.send("linux /disk/bin/permprobe")
            out_perm = q.read_until(rb"ferrum:/# ", 180)
            transcript.append(out_perm)
            if b"PERM-OK" not in out_perm:
                failures.append(
                    "perm probe: PERM-OK missing; got:\n"
                    + out_perm.decode("utf-8", "replace")[-1200:])
            if not re.search(rb"linux: pid \d+ exited \(0\)", out_perm):
                failures.append("permission probe did not exit 0")

            q.send("linux /disk/bin/linkprobe")
            # Wait for the probe's own final marker; the shell can print a
            # prompt after starting the child but before its buffered output
            # reaches the serial (observed under TCG load).
            out_link = q.read_until(rb"LINK-PROBE-OK", 240)
            out_link += q.read_until(rb"ferrum:/# ", 30)
            transcript.append(out_link)
            for marker in (b"LINK-DISK-OK", b"LINK-TMP-OK", b"LINK-PROBE-OK"):
                if marker not in out_link:
                    failures.append(
                        "link probe: " + marker.decode() + " missing; got:\n"
                        + out_link.decode("utf-8", "replace")[-1600:])
            if not re.search(rb"linux: pid \d+ exited \(0\)", out_link):
                failures.append("link probe did not exit 0")

            q.send("linux /disk/bin/fdtable")
            out6 = q.read_until(rb"ferrum:/# ", 180)
            transcript.append(out6)
            if b"FD-OPEN-OK 200" not in out6:
                failures.append("fd table: 200 simultaneous opens failed")
            if b"FD-FD10-OK" not in out6:
                failures.append("fd table: dash-style fd 10 duplicate failed")
            if b"FD-OPEN-CLOEXEC-OK" not in out6:
                failures.append("fd table: open(O_CLOEXEC) flag failed")
            if b"FD-DUP-OK" not in out6:
                failures.append("fd table: dup/dup2/dup3/F_DUPFD failed")
            if b"FD-CLOSE-RANGE-OK" not in out6:
                failures.append("fd table: close_range failed")
            if b"FD-CLOEXEC-RANGE-OK" not in out6:
                failures.append("fd table: close_range(CLOEXEC) failed")
            if b"FD-EMFILE-OK" not in out6:
                failures.append("fd table: soft-limit EMFILE failed")
            if b"FD-RLIMIT-OK soft=1024 hard=65536" not in out6:
                failures.append("fd table: RLIMIT_NOFILE get/set failed")
            if b"FD-THREAD-OK" not in out6:
                failures.append("fd table: CLONE_FILES thread sharing failed")
            if b"FD-BENCH" not in out6:
                failures.append("fd table: microbenchmark missing")
            if b"FD-TABLE-OK" not in out6:
                failures.append("fd table probe did not print FD-TABLE-OK")
            if not re.search(rb"linux: pid \d+ exited \(0\)", out6):
                failures.append("fd table probe did not exit 0")

            # Modern ABI: signalfd4/signalfd, openat2, clone3,
            # clone3(CLONE_PIDFD), pidfd_getfd, epoll level readiness,
            # EPOLLET transitions and EPOLLONESHOT re-arm.
            q.send("linux /disk/bin/modernprobe")
            out_modern = q.read_until(rb"ferrum:/# ", 240)
            transcript.append(out_modern)
            for marker in (b"SIGNALFD-OK", b"OPENAT2-OK", b"CLONE3-OK",
                           b"CLONE3-PIDFD-OK", b"PIDFD-GETFD-OK",
                           b"EPOLL-OK", b"MODERN-OK"):
                if marker not in out_modern:
                    failures.append(
                        "modern probe: " + marker.decode() + " missing; got:\n"
                        + out_modern.decode("utf-8", "replace")[-1800:])
            if b"MODERN-FAIL" in out_modern or b"MODERN-MISMATCH" in out_modern:
                failures.append(
                    "modern probe reported a failure; got:\n"
                    + out_modern.decode("utf-8", "replace")[-1800:])
            if not re.search(rb"linux: pid \d+ exited \(0\)", out_modern):
                failures.append("modern probe did not exit 0")

            # Sandbox: real no_new_privs/dumpable state and strict seccomp.
            q.send("linux /disk/bin/seccompprobe")
            out_sec = q.read_until(rb"ferrum:/# ", 180)
            transcript.append(out_sec)
            for marker in (b"SECCOMP-NNP-REQUIRED-OK", b"SECCOMP-FLAGS-OK",
                           b"SECCOMP-NOTIF-SIZES-OK",
                           b"SECCOMP-NNP-INHERIT-OK",
                           b"SECCOMP-STRICT-KILL-OK",
                           b"SECCOMP-STRICT-ALLOWED-OK",
                           b"SECCOMP-ACTION-OK",
                           b"SECCOMP-FILTER-INVALID-OK",
                           b"SECCOMP-FILTER-ERRNO-OK",
                           b"SECCOMP-FILTER-ARG-OK",
                           b"SECCOMP-FILTER-ARCH-OK",
                           b"SECCOMP-FILTER-KILL-OK",
                           b"SECCOMP-FILTER-TRAP-OK",
                           b"SECCOMP-FILTER-TRAP-PAYLOAD-OK",
                           b"SECCOMP-FILTER-INHERIT-OK",
                           b"SECCOMP-FILTER-EXEC-OK",
                           b"SECCOMP-FILTER-STACK-OK",
                           b"SECCOMP-FILTER-COW-OK", b"SECCOMP-OK"):
                if marker not in out_sec:
                    failures.append(
                        "seccomp probe: " + marker.decode() + " missing; got:\n"
                        + out_sec.decode("utf-8", "replace")[-2400:])
            if b"SECCOMP-FAIL" in out_sec:
                failures.append(
                    "seccomp probe reported a failure; got:\n"
                    + out_sec.decode("utf-8", "replace")[-2400:])
            if not re.search(rb"linux: pid \d+ exited \(0\)", out_sec):
                failures.append("seccomp probe did not exit 0")

            # The `SECCOMP_RET_TRAP` SIGSYS ABI Gecko's sandbox depends on:
            # SYS_SECCOMP siginfo, a real ucontext_t and REG_RAX emulation.
            q.send("linux /disk/bin/sigsysprobe")
            out_sigsys = q.read_until(rb"ferrum:/# ", 180)
            transcript.append(out_sigsys)
            for marker in (b"SECCOMP-SIGSYS-INFO-OK",
                           b"SECCOMP-SIGSYS-EMULATE-OK",
                           b"SECCOMP-SIGSYS-BLOCKED-FATAL-OK",
                           b"SECCOMP-SIGSYS-SIBLING-BLOCK-OK",
                           b"SECCOMP-SIGSYS-IGNORED-FATAL-OK",
                           b"SECCOMP-SIGSYS-REPEAT-OK",
                           b"SECCOMP-SIGSYS-ZERODATA-OK",
                           b"SECCOMP-SIGSYS-OK"):
                if marker not in out_sigsys:
                    failures.append(
                        "seccomp SIGSYS probe: " + marker.decode()
                        + " missing; got:\n"
                        + out_sigsys.decode("utf-8", "replace")[-2400:])
            if b"SECCOMP-SIGSYS-FAIL" in out_sigsys:
                failures.append(
                    "seccomp SIGSYS probe reported a failure; got:\n"
                    + out_sigsys.decode("utf-8", "replace")[-2400:])
            if not re.search(rb"linux: pid \d+ exited \(0\)", out_sigsys):
                failures.append("seccomp SIGSYS probe did not exit 0")

            # Per-thread blocked mask: a worker's `pthread_sigmask(SIG_BLOCK,
            # SIGSYS)` must not disarm the leader's seccomp-trap handler.
            q.send("linux /disk/bin/sigmaskprobe")
            out_sigmask = q.read_until(rb"ferrum:/# ", 180)
            transcript.append(out_sigmask)
            for marker in (b"SIGMASK-CONTROL-OK",
                           b"SIGMASK-THREAD-BLOCK-OK",
                           b"SIGMASK-OK"):
                if marker not in out_sigmask:
                    failures.append(
                        "per-thread sigmask probe: " + marker.decode()
                        + " missing; got:\n"
                        + out_sigmask.decode("utf-8", "replace")[-2400:])
            if b"SIGMASK-FAIL" in out_sigmask:
                failures.append(
                    "per-thread sigmask probe reported a failure; got:\n"
                    + out_sigmask.decode("utf-8", "replace")[-2400:])
            if not re.search(rb"linux: pid \d+ exited \(0\)", out_sigmask):
                failures.append("per-thread sigmask probe did not exit 0")

            # Credentials, capabilities, keyrings and the honest errors for
            # facilities this kernel does not implement.
            q.send("linux /disk/bin/secprobe")
            out_sec2 = q.read_until(rb"ferrum:/# ", 300)
            transcript.append(out_sec2)
            for marker in (
                b"SEC-FSUID-OK", b"SEC-CAP-OK", b"SEC-CAP-EXEC-CHILD-OK",
                b"SEC-CAP-EXEC-OK", b"SEC-KEY-OK", b"SEC-KEY-QUOTA-OK",
                b"SEC-ABSENT-OK", b"SEC-SECCOMP-OK", b"SEC-PROBE-OK",
            ):
                if marker not in out_sec2:
                    failures.append(
                        "security probe: " + marker.decode() + " missing; got:\n"
                        + out_sec2.decode("utf-8", "replace")[-2500:])
            if b"SEC-FAIL" in out_sec2 or b"SEC-PROBE-FAILED" in out_sec2:
                failures.append(
                    "security probe reported a failure; got:\n"
                    + out_sec2.decode("utf-8", "replace")[-2500:])
            if not re.search(rb"linux: pid \d+ exited \(0\)", out_sec2):
                failures.append("security probe did not exit 0")

            # POSIX timers: create/settime/gettime/getoverrun/delete,
            # one-shot/interval/absolute, SIGEV_NONE, fork/exec semantics.
            q.send("linux /disk/bin/timerprobe")
            out_timer = q.read_until(rb"ferrum:/# ", 240)
            transcript.append(out_timer)
            for marker in (b"TIMER-INVALID-OK", b"TIMER-ONE-SHOT-OK",
                           b"TIMER-INTERVAL-OK", b"TIMER-ABSOLUTE-OK",
                           b"TIMER-NONE-OK", b"TIMER-OVERRUN-OK",
                           b"TIMER-FORK-OK", b"TIMER-EXEC-OK",
                           b"TIMER-BOUNDED-OK", b"TIMER-OK"):
                if marker not in out_timer:
                    failures.append(
                        "timer probe: " + marker.decode() + " missing; got:\n"
                        + out_timer.decode("utf-8", "replace")[-2400:])
            if b"TIMER-FAIL" in out_timer:
                failures.append(
                    "timer probe reported a failure; got:\n"
                    + out_timer.decode("utf-8", "replace")[-2400:])
            if not re.search(rb"linux: pid \d+ exited \(0\)", out_timer):
                failures.append("timer probe did not exit 0")

            # Administrative syscalls: itimers/alarm, times, clock discipline,
            # syslog reads, quotactl ABI errors, reboot checks, chroot,
            # ioprio, mount inquiry and the documented ENOSYS facilities.
            q.send("linux /disk/bin/adminprobe")
            out_admin = q.read_until(rb"ferrum:/# ", 300)
            transcript.append(out_admin)
            for marker in (
                b"ADMIN-ITIMER-OK", b"ADMIN-TIMES-OK", b"ADMIN-CLOCK-OK",
                b"ADMIN-SCHED-OK", b"ADMIN-SYSLOG-OK", b"ADMIN-QUOTA-OK",
                b"ADMIN-REBOOT-ERRNO-OK", b"ADMIN-CHROOT-OK",
                b"ADMIN-IOPRIO-OK", b"ADMIN-LIVE-OK",
                b"ADMIN-UNSUPPORTED-OK",
                b"ADMIN-MOUNTINFO-OK", b"ADMIN-OK"):
                if marker not in out_admin:
                    failures.append(
                        "admin probe: " + marker.decode() + " missing; got:\n"
                        + out_admin.decode("utf-8", "replace")[-3000:])
            if b"ADMIN-FAIL" in out_admin:
                failures.append(
                    "admin probe reported a failure; got:\n"
                    + out_admin.decode("utf-8", "replace")[-3000:])
            if not re.search(rb"linux: pid \d+ exited \(0\)", out_admin):
                failures.append("admin probe did not exit 0")

            # Read-only /proc compatibility layer: live status/stat/statm,
            # meminfo/cpuinfo/version/uptime/loadavg/mounts/limits, fd dir,
            # readlink and open-through links, lseek/short reads, ENOENT.
            q.send("linux /disk/bin/procprobe")
            out_proc = q.read_until(rb"ferrum:/# ", 240)
            transcript.append(out_proc)
            for marker in (
                b"PROC-STATUS-OK", b"PROC-STAT-OK", b"PROC-STATM-OK",
                b"PROC-CMDLINE-OK", b"PROC-CMDLINE-ARGV-OK",
                b"PROC-CMDLINE-CHUNKED-OK", b"PROC-CMDLINE-NOEXEC-OK",
                b"PROC-CMDLINE-INHERIT-OK", b"PROC-ENVIRON-OK",
                b"PROC-ENVIRON-CHUNKED-OK",
                b"PROC-MAPS-OK", b"PROC-MEMINFO-OK",
                b"PROC-CPUINFO-OK", b"PROC-VERSION-OK", b"PROC-UPTIME-OK",
                b"PROC-LOADAVG-OK", b"PROC-MOUNTS-OK", b"PROC-LIMITS-OK",
                b"PROC-1-STATUS-OK", b"PROC-FD-DIR-OK",
                b"PROC-READLINK-EXE-OK", b"PROC-READLINK-FD-OK",
                b"PROC-OPEN-THROUGH-OK", b"PROC-ENOENT-OK",
                b"PROC-SHORT-READ-OK", b"PROC-LSEEK-OK",
                b"PROC-STAT-META-OK", b"PROC-OK",
                # /proc/net: the network views Linux tools and Firefox read.
                b"PROC-NET-DEV-OK", b"PROC-NET-ROUTE-OK", b"PROC-NET-ARP-OK",
                b"PROC-NET-TCP-OK", b"PROC-NET-IFINET6-OK",
                b"PROC-NET-UDP-OK", b"PROC-NET-UDP6-OK",
                b"PROC-NET-UNIX-OK",
                # /proc/partitions + /proc/diskstats block accounting.
                b"PROC-PARTITIONS-OK", b"PROC-DISKSTATS-OK",
                # Read-only /proc/sys: live values, and a write is refused.
                b"PROC-SYS-HOSTNAME-OK", b"PROC-SYS-OSTYPE-OK",
                b"PROC-SYS-pid_max-OK", b"PROC-SYS-threads-max-OK",
                b"PROC-SYS-file-max-OK", b"PROC-SYS-overcommit_memory-OK",
                b"PROC-SYS-BOOTID-OK",
            ):
                if marker not in out_proc:
                    failures.append(
                        "proc probe: " + marker.decode() + " missing; got:\n"
                        + out_proc.decode("utf-8", "replace")[-2000:])
            if b"PROC-FAIL" in out_proc:
                failures.append(
                    "proc probe reported a failure; got:\n"
                    + out_proc.decode("utf-8", "replace")[-2000:])
            if not re.search(rb"linux: pid \d+ exited \(0\)", out_proc):
                failures.append("proc probe did not exit 0")

            # Read-only /sys compatibility layer: live net/block/dev/DRM
            # discovery, directory reads, readlink/follow, lseek, permissions,
            # ENOENT/EISDIR/ENOTDIR semantics.
            q.send("linux /disk/bin/sysfsprobe")
            out_sysfs = q.read_until(rb"ferrum:/# ", 240)
            transcript.append(out_sysfs)
            for marker in (
                b"SYSFS-OSRELEASE-OK", b"SYSFS-DIRS-OK", b"SYSFS-NET-OK",
                b"SYSFS-NET-ETH-OK", b"SYSFS-NET-STATS-OK",
                b"SYSFS-BLOCK-OK", b"SYSFS-CHAR-OK",
                b"SYSFS-ERRORS-OK", b"SYSFS-OK",
            ):
                if marker not in out_sysfs:
                    failures.append(
                        "sysfs probe: " + marker.decode() + " missing; got:\n"
                        + out_sysfs.decode("utf-8", "replace")[-2000:])
            if b"SYSFS-DRM-OK" not in out_sysfs and b"SYSFS-DRM-SKIP" not in out_sysfs:
                failures.append(
                    "sysfs probe: no DRM result marker; got:\n"
                    + out_sysfs.decode("utf-8", "replace")[-2000:])
            if b"SYSFS-FAIL" in out_sysfs:
                failures.append(
                    "sysfs probe reported a failure; got:\n"
                    + out_sysfs.decode("utf-8", "replace")[-2000:])
            if not re.search(rb"linux: pid \d+ exited \(0\)", out_sysfs):
                failures.append("sysfs probe did not exit 0")

            # /proc and /sys live-invariant gate: every value is cross-checked
            # against the owning syscall (sysinfo, getpid, sigprocmask,
            # lseek/fcntl, stat, /proc/partitions, PCI config space).
            q.send("linux /disk/bin/procsysgate")
            out_psgate = q.read_until(rb"ferrum:/# ", 300)
            transcript.append(out_psgate)
            for marker in (
                b"PROCSYS-DIRS-OK", b"PROCSYS-STATUS-OK", b"PROCSYS-STAT-OK",
                b"PROCSYS-STAT52-OK", b"PROCSYS-STATM-OK",
                b"PROCSYS-COMM-OK", b"PROCSYS-MAPS-OK", b"PROCSYS-MAPSPERM-OK",
                b"PROCSYS-SMAPS-OK",
                b"PROCSYS-LIMITS-OK", b"PROCSYS-FDINFO-OK", b"PROCSYS-FDFILE-OK",
                b"PROCSYS-MOUNTINFO-OK", b"PROCSYS-MOUNTMATCH-OK",
                b"PROCSYS-CGROUP-NS-OK",
                b"PROCSYS-MEMINFO-OK", b"PROCSYS-PROCSTAT-OK",
                b"PROCSYS-MISC-OK", b"PROCSYS-BLOCK-OK",
                b"PROCSYS-BLOCKQUEUE-OK",
                b"PROCSYS-SYSCPU-OK", b"PROCSYS-SYSPCI-OK",
                b"PROCSYS-SYSFS-OK", b"PROCSYS-TASKEXTRA-OK",
                b"PROCSYS-IRQ-OK", b"PROCSYS-SYSCTL-OK",
                b"PROCSYS-SYSCTL-WRITE-OK",
                b"PROCSYS-SYSEXTRA-OK", b"PROCSYS-FFS2SYS-OK",
                b"PROCSYS-TASKFILES-OK", b"PROCSYS-SNMP-OK",
                b"PROCSYS-CGROUP2-OK", b"PROCSYS-THP-OK",
                b"PROCSYS-BLOCKQEXT-OK", b"PROCSYS-STATTTY-OK",
                b"PROCSYS-NETTABLES-OK", b"PROCSYS-PIDNET-OK",
                b"PROCSYS-SOCKSTAT-OK",
                b"PROCSYS-NEGATIVE-OK",
                b"PROCSYS-OK",
            ):
                if marker not in out_psgate:
                    failures.append(
                        "proc/sys gate: " + marker.decode() + " missing; got:\n"
                        + out_psgate.decode("utf-8", "replace")[-3000:])
            if b"PROCSYS-FAIL" in out_psgate or b"PROCSYS-FAILED" in out_psgate:
                failures.append(
                    "proc/sys gate reported a failure; got:\n"
                    + out_psgate.decode("utf-8", "replace")[-3000:])
            for group in ((b"PROCSYS-SYSSOUND-OK", b"PROCSYS-SYSSOUND-SKIP"),
                          (b"PROCSYS-SYSUSB-OK", b"PROCSYS-SYSUSB-SKIP"),
                          (b"PROCSYS-SYSINPUT-OK", b"PROCSYS-SYSINPUT-SKIP")):
                if not any(marker in out_psgate for marker in group):
                    failures.append(
                        "proc/sys gate: " + group[0].decode() + "/"
                        + group[1].decode() + " missing; got:\n"
                        + out_psgate.decode("utf-8", "replace")[-3000:])
            if not re.search(rb"linux: pid \d+ exited \(0\)", out_psgate):
                failures.append("proc/sys gate did not exit 0")

            # linuxabi3 gap probe: rseq, epoll_pwait2, faccessat2, fchmodat2
            # and the sched_* introspection family with positive/negative cases.
            q.send("linux /disk/bin/abi-gap-probe")
            out_gap = q.read_until(rb"ferrum:/# ", 240)
            transcript.append(out_gap)
            for marker in (b"GAP-EPOLL-PWAIT2-OK",
                           b"GAP-FACCESSAT2-OK", b"GAP-FCHMODAT2-OK",
                           b"GAP-SCHED-OK", b"GAP-PRIORITY-OK",
                           b"GAP-SENDMMSG-OK", b"GAP-OK"):
                if marker not in out_gap:
                    failures.append(
                        "ABI gap probe: " + marker.decode() + " missing; got:\n"
                        + out_gap.decode("utf-8", "replace")[-2000:])
            if b"GAP-FAIL" in out_gap or b"GAP-MISMATCH" in out_gap or \
                    b"GAP-FAILED" in out_gap:
                failures.append(
                    "ABI gap probe reported a failure; got:\n"
                    + out_gap.decode("utf-8", "replace")[-2000:])
            # rseq is registered by glibc at startup, so the probe's own
            # registration takes the already-registered branch; either marker
            # proves sched_getcpu() agrees with the live area.
            if b"GAP-RSEQ-OK" not in out_gap and b"GAP-RSEQ-BUSY-OK" not in out_gap:
                failures.append(
                    "ABI gap probe: rseq marker missing; got:\n"
                    + out_gap.decode("utf-8", "replace")[-2000:])
            if not re.search(rb"linux: pid \d+ exited \(0\)", out_gap):
                failures.append("ABI gap probe did not exit 0")

            # NUMA policy family: single-node real semantics, node-mask and
            # capability errors, and per-page move_pages statuses.
            q.send("linux /disk/bin/numa-probe")
            out_numa = q.read_until(rb"ferrum:/# ", 300)
            transcript.append(out_numa)
            if b"NUMA-OK" not in out_numa:
                failures.append(
                    "NUMA probe: NUMA-OK missing; got:\n"
                    + out_numa.decode("utf-8", "replace")[-2500:])
            if b"NUMA-FAIL" in out_numa or b"NUMA-MISMATCH" in out_numa or \
                    b"NUMA-FAILED" in out_numa:
                failures.append(
                    "NUMA probe reported a failure; got:\n"
                    + out_numa.decode("utf-8", "replace")[-2500:])
            if not re.search(rb"linux: pid \d+ exited \(0\)", out_numa):
                failures.append("NUMA probe did not exit 0")

            # New mount API: mount handles, real mount_setattr policy changes,
            # and the precise EOPNOTSUPP for a mount move.
            q.send("linux /disk/bin/mountapi-probe")
            out_mnt = q.read_until(rb"ferrum:/# ", 300)
            transcript.append(out_mnt)
            if b"MOUNTAPI-OK" not in out_mnt:
                failures.append(
                    "mount API probe: MOUNTAPI-OK missing; got:\n"
                    + out_mnt.decode("utf-8", "replace")[-2500:])
            if b"MOUNTAPI-FAIL" in out_mnt or b"MOUNTAPI-MISMATCH" in out_mnt or \
                    b"MOUNTAPI-FAILED" in out_mnt:
                failures.append(
                    "mount API probe reported a failure; got:\n"
                    + out_mnt.decode("utf-8", "replace")[-2500:])
            if not re.search(rb"linux: pid \d+ exited \(0\)", out_mnt):
                failures.append("mount API probe did not exit 0")

            # ENOSYS classification: every number Linux itself answers with
            # ENOSYS (or a documented CONFIG_*=n model) must do exactly that.
            q.send("linux /disk/bin/enosys-probe")
            out_enosys = q.read_until(rb"ferrum:/# ", 300)
            transcript.append(out_enosys)
            if b"ENOSYS-OK" not in out_enosys:
                failures.append(
                    "ENOSYS probe: ENOSYS-OK missing; got:\n"
                    + out_enosys.decode("utf-8", "replace")[-2500:])
            if b"ENOSYS-FAIL" in out_enosys or b"ENOSYS-FAILED" in out_enosys:
                failures.append(
                    "ENOSYS probe reported a failure; got:\n"
                    + out_enosys.decode("utf-8", "replace")[-2500:])
            if not re.search(rb"linux: pid \d+ exited \(0\)", out_enosys):
                failures.append("ENOSYS probe did not exit 0")

            # Data movement: process_vm_readv/writev, splice/tee,
            # copy_file_range, fallocate modes and sendfile offsets.  The
            # FFS2 scratch volume is remounted so copy/fallocate run on the
            # default on-disk FFS2 format (the only data-partition format).
            q.send("mount ffs2 ata0s /mnt/pc")
            out_dmm = q.read_until(rb"ferrum:/# ", 60)
            transcript.append(out_dmm)
            if b"ferrumfs2" not in out_dmm:
                failures.append(
                    "data movement: FFS2 mount failed; got:\n"
                    + out_dmm.decode("utf-8", "replace")[-700:])
            q.send("linux /disk/bin/data-movement-probe /mnt/pc")
            out_dm = q.read_until(rb"ferrum:/# ", 300)
            transcript.append(out_dm)
            for marker in (
                b"DM-SENDFILE-OK", b"DM-SPLICE-OK", b"DM-COPY-RANGE-OK",
                b"DM-FALLOCATE-OK", b"DM-PROCESS-VM-OK", b"DM-OK",
            ):
                if marker not in out_dm:
                    failures.append(
                        "data movement probe: " + marker.decode()
                        + " missing; got:\n"
                        + out_dm.decode("utf-8", "replace")[-2500:])
            if b"DM-FAIL" in out_dm or b"DM-FAILED" in out_dm or \
                    b"DM-WANTERR" in out_dm:
                failures.append(
                    "data movement probe reported a failure; got:\n"
                    + out_dm.decode("utf-8", "replace")[-2500:])
            if not re.search(rb"linux: pid \d+ exited \(0\)", out_dm):
                failures.append("data movement probe did not exit 0")
            q.send("umount /mnt/pc")
            out_dmu = q.read_until(rb"ferrum:/# ", 60)
            transcript.append(out_dmu)
            if b"detached" not in out_dmu:
                failures.append(
                    "data movement: FFS2 umount failed; got:\n"
                    + out_dmu.decode("utf-8", "replace")[-700:])
            # File-ABI completion: truncate/creat/mknod/getdents, legacy
            # eventfd/epoll, utimes/futimesat, readahead/sync_file_range,
            # vmsplice, preadv/pwritev, remap_file_pages, cachestat, handles
            # and bounded POSIX AIO.
            q.send("linux /disk/bin/fileabi-probe")
            out_fileabi = q.read_until(rb"ferrum:/# ", 300)
            transcript.append(out_fileabi)
            for marker in (
                b"FILEABI-TRUNCATE-OK", b"FILEABI-OPEN-FTRUNCATE-OK",
                b"FILEABI-MKNOD-OK",
                b"FILEABI-GETDENTS-OK", b"FILEABI-ADVICE-OK",
                b"FILEABI-UTIMES-OK", b"FILEABI-EVENTFD-OK",
                b"FILEABI-VMSPLICE-OK", b"FILEABI-VECTORED-OK",
                b"FILEABI-REMAP-OK", b"FILEABI-CACHESTAT-OK",
                b"FILEABI-HANDLES-OK", b"FILEABI-AIO-OK",
                b"FILEABI-PERM-OK", b"FILEABI-OK",
            ):
                if marker not in out_fileabi:
                    failures.append(
                        "file ABI probe: " + marker.decode() + " missing; got:\n"
                        + out_fileabi.decode("utf-8", "replace")[-2500:])
            if b"FILEABI-FAIL" in out_fileabi or b"FILEABI-MISMATCH" in out_fileabi:
                failures.append(
                    "file ABI probe reported a failure; got:\n"
                    + out_fileabi.decode("utf-8", "replace")[-2500:])
            if not re.search(rb"linux: pid \d+ exited \(0\)", out_fileabi):
                failures.append("file ABI probe did not exit 0")

            # Syscall-parity semantics: MADV_DONTFORK/DOFORK,
            # MADV_WIPEONFORK/KEEPONFORK, MREMAP_DONTUNMAP, STATX_BTIME and
            # STATX_MNT_ID.  These are behaviours a live dispatch row can
            # still get wrong (a no-op flag), so they are asserted here.
            q.send("linux /disk/bin/syscall-parity-probe")
            out_parity = q.read_until(rb"ferrum:/# ", 300)
            transcript.append(out_parity)
            for marker in (
                b"PARITY-DONTFORK-OK", b"PARITY-DOFORK-OK",
                b"PARITY-WIPEONFORK-OK", b"PARITY-KEEPONFORK-OK",
                b"PARITY-DONTUNMAP-FLAGS-OK", b"PARITY-DONTUNMAP-LEN-OK",
                b"PARITY-DONTUNMAP-OK", b"PARITY-BTIME-OK",
                b"PARITY-MNTID-OK", b"PARITY-UCLAMP-OK",
                b"PARITY-POPULATE-NEG-OK", b"PARITY-POPULATE-HOLE-OK",
                b"PARITY-LINKAT-EMPTY-OK",
                b"PARITY-SEAL-EXEC-OK", b"PARITY-MFD-NOEXEC-OK",
                b"PARITY-CFR-XDEV-OK",
                b"PARITY-RSEQ-OK", b"PARITY-RSEQ-ERR-OK",
                b"PARITY-TEE-FLAGS-OK", b"PARITY-VMSPLICE-FLAGS-OK",
                b"PARITY-VMA-OK", b"PARITY-STATX-OK", b"PARITY-OK",
            ):
                if marker not in out_parity:
                    failures.append(
                        "syscall parity probe: " + marker.decode()
                        + " missing; got:\n"
                        + out_parity.decode("utf-8", "replace")[-2500:])
            if b"PARITY-FAIL" in out_parity or b"PARITY-FAILED" in out_parity:
                failures.append(
                    "syscall parity probe reported a failure; got:\n"
                    + out_parity.decode("utf-8", "replace")[-2500:])
            if not re.search(rb"linux: pid \d+ exited \(0\)", out_parity):
                failures.append("syscall parity probe did not exit 0")

            # Namespace milestone: UTS/mount/PID/IPC unshare, setns, private
            # mount views, nodename isolation and PID translation.
            q.send("linux /disk/bin/nsprobe")
            out_ns = q.read_until(rb"ferrum:/# ", 300)
            transcript.append(out_ns)
            for marker in (
                b"NS-BASE-OK", b"NS-NSFD-OK", b"NS-NEG-OK",
                b"NS-UTS-CHILD-OK", b"NS-UTS-INHERIT-OK",
                b"NS-UTS-PARENT-OK", b"NS-SETNS-UTS-OK",
                b"NS-SETNS-UTS-RESTORE-OK", b"NS-MNT-CHILD-OK",
                b"NS-MNT-PARENT-OK", b"NS-SETNS-MNT-OK",
                b"NS-SETNS-MNT-RESTORE-OK", b"NS-MNT-UMOUNT-OK",
                b"NS-IPC-DIFF-OK", b"NS-IPC-OK", b"NS-PID-CALLER-OK",
                b"NS-PID-CHILD-OK", b"NS-PID-GRAND-OK", b"NS-PID-WAIT-OK",
                b"NS-PID-KILL-OK", b"NS-PID-PARENT-OK", b"NS-PROBE-OK",
            ):
                if marker not in out_ns:
                    failures.append(
                        "namespace probe: " + marker.decode() + " missing; got:\n"
                        + out_ns.decode("utf-8", "replace")[-2500:])
            if b"NS-FAIL" in out_ns or b"NS-PROBE-FAILED" in out_ns:
                failures.append(
                    "namespace probe reported a failure; got:\n"
                    + out_ns.decode("utf-8", "replace")[-2500:])
            if not re.search(rb"linux: pid \d+ exited \(0\)", out_ns):
                failures.append("namespace probe did not exit 0")

            # Bounded raw io_uring M1: shared SQ/CQ rings, NOP/READV/WRITEV/
            # FSYNC/POLL_ADD, registered files/buffers and error paths, plus
            # IORING_ENTER_EXT_ARG timeouts, in-place fixed-file updates and
            # POLL_REMOVE cancellation.
            q.send("linux /disk/bin/io-uring-probe")
            out_uring = q.read_until(rb"ferrum:/# ", 300)
            transcript.append(out_uring)
            for marker in (
                b"URING-SETUP-OK", b"URING-NOP-OK", b"URING-ORDER-OK",
                b"URING-WRITEV-OK", b"URING-READV-OK", b"URING-FSYNC-OK",
                b"URING-POLL-OK", b"URING-FILES-OK", b"URING-BUFFERS-OK",
                b"URING-ERROR-OK", b"URING-THREAD-OK", b"URING-EXEC-OK",
                b"URING-CLOSE-OK", b"URING-EXTARG-OK",
                b"URING-FILES-UPDATE-OK", b"URING-POLL-REMOVE-OK", b"URING-OK",
            ):
                if marker not in out_uring:
                    failures.append(
                        "io_uring probe: " + marker.decode() + " missing; got:\n"
                        + out_uring.decode("utf-8", "replace")[-2000:])
            if b"URING-FAIL" in out_uring or b"URING-FAILED" in out_uring:
                failures.append(
                    "io_uring probe reported a failure; got:\n"
                    + out_uring.decode("utf-8", "replace")[-2000:])
            if not re.search(rb"linux: pid \d+ exited \(0\)", out_uring):
                failures.append("io_uring probe did not exit 0")

            # Process-control ABI: real siginfo queue/timeouts, ptrace stops
            # and registers, futex2, robust lists, kcmp, sched_attr and
            # process_madvise/process_mrelease.
            q.send("linux /disk/bin/procabi-probe")
            out_procabi = q.read_until(rb"ferrum:/# ", 360)
            transcript.append(out_procabi)
            if b"PROCABI-OK" not in out_procabi:
                failures.append(
                    "process-control probe: PROCABI-OK missing; got:\n"
                    + out_procabi.decode("utf-8", "replace")[-3000:])
            if b"PROCABI-FAIL" in out_procabi:
                failures.append(
                    "process-control probe reported a failure; got:\n"
                    + out_procabi.decode("utf-8", "replace")[-3000:])
            if not re.search(rb"linux: pid \d+ exited \(0\)", out_procabi):
                failures.append("process-control probe did not exit 0")

            # POSIX timestamps across memfs, FFS2 (/disk) and FAT32.
            q.send("mkdir /mnt")
            q.read_until(rb"ferrum:/# ", 30)
            q.send("mount ffs2 ata1m /mnt/ffs")
            out_mffs = q.read_until(rb"ferrum:/# ", 60)
            transcript.append(out_mffs)
            if b"ferrumfs2" not in out_mffs:
                failures.append(
                    "utime: FFS2 mount failed; got:\n"
                    + out_mffs.decode("utf-8", "replace")[-600:])
            q.send("mount fat32 ata1s /mnt/fat")
            out_mfat = q.read_until(rb"ferrum:/# ", 60)
            transcript.append(out_mfat)
            if b"fat32" not in out_mfat:
                failures.append(
                    "utime: FAT32 mount failed; got:\n"
                    + out_mfat.decode("utf-8", "replace")[-600:])

            q.send("linux /disk/bin/utimeprobe")
            out_ut = q.read_until(rb"ferrum:/# ", 180)
            transcript.append(out_ut)
            for marker in (
                b"UTIME-TMP-OK", b"UTIME-SET-OK", b"UTIME-STATX-OK",
                b"UTIME-FUTIMENS-OK", b"UTIME-LEGACY-OK", b"UTIME-ERR-OK",
                b"UTIME-NULL-OK", b"UTIME-EMPTY-OK",
                b"UTIME-DISK-OK", b"UTIME-FFS-OK", b"UTIME-FAT-OK",
                b"UTIME-PROBE-OK",
            ):
                if marker not in out_ut:
                    failures.append(
                        "utime probe: " + marker.decode() + " missing; got:\n"
                        + out_ut.decode("utf-8", "replace")[-1800:])
            if b"UTIME-FAIL" in out_ut or b"UTIME-PROBE-FAILED" in out_ut:
                failures.append("utime probe reported a failure")
            if not re.search(rb"linux: pid \d+ exited \(0\)", out_ut):
                failures.append("utime probe did not exit 0")

            q.send("linux-dyn /disk/bin/passwdprobe")
            out_pw = q.read_until(rb"ferrum:/# ", 120)
            transcript.append(out_pw)
            if b"PASSWD-OK" not in out_pw:
                failures.append(
                    "passwd/NSS probe: PASSWD-OK missing; got:\n"
                    + out_pw.decode("utf-8", "replace")[-1500:])
            if b"PASSWD-FAIL" in out_pw:
                failures.append("passwd/NSS probe reported a failure")
            if not re.search(rb"linux-dyn: pid \d+ exited \(0\)", out_pw):
                failures.append("passwd/NSS probe did not exit 0")

            # FFS2 timestamp persistence is checked on the host after QEMU
            # exits with the independent ffs2-read tool (below), plus a live
            # stat here.  A writable mount is EBUSY while non-empty, so it
            # cannot be remounted in place just to re-read metadata.
            q.send("stat /mnt/ffs/utime-ffs")
            out_sffs = q.read_until(rb"ferrum:/# ", 30)
            transcript.append(out_sffs)
            if b"mtime=1600000100" not in out_sffs:
                failures.append(
                    "utime: FFS2 mtime missing from live stat; got:\n"
                    + out_sffs.decode("utf-8", "replace")[-600:])
            q.send("stat /mnt/fat/UTIME.TXT")
            out_sfat = q.read_until(rb"ferrum:/# ", 30)
            transcript.append(out_sfat)
            if b"mtime=1600000100" not in out_sfat:
                failures.append(
                    "utime: FAT32 mtime not updated in place; got:\n"
                    + out_sfat.decode("utf-8", "replace")[-600:])

            q.send("shutdown")
            time.sleep(1)
        finally:
            q.stop()

        # Independent on-disk proof for FFS2: after QEMU has exited, the host
        # reader must see the exact COW-committed atime/mtime.
        reader = os.path.join(ROOT, "ffs2", "target", "release", "ffs2-read")
        r = subprocess.run(
            [reader, "--image", ffs2_img, "stat", "/utime-ffs"],
            stdout=subprocess.PIPE, stderr=subprocess.PIPE,
        )
        transcript.append(r.stdout)
        if r.returncode != 0:
            failures.append(
                "utime: ffs2-read failed; got:\n"
                + r.stderr.decode("utf-8", "replace")[-600:])
        elif b"mtime=1600000100000000000" not in r.stdout or \
                b"atime=1600000000000000000" not in r.stdout:
            failures.append(
                "utime: FFS2 on-disk timestamps missing; got:\n"
                + r.stdout.decode("utf-8", "replace")[-800:])
    finally:
        with open(LOG, "wb") as f:
            f.write(b"\n--- step ---\n".join(transcript))
        shutil.rmtree(work, ignore_errors=True)

    for t in transcript:
        sys.stdout.write(t.decode("utf-8", "replace"))
    print()
    print("Linux ABI test")
    if failures:
        for f in failures:
            print("  FAIL", f)
        print("  RESULT: FAIL")
        print(f"  log: {LOG}")
        return 1
    print("  PASS static fixture at 0x400000 (write/exit)")
    print("  PASS static glibc binary from FFS2 (printf/getpid/getuid)")
    print("  PASS dynamic glibc through in-tree ld.so (printf/getpid/getuid)")
    print("  PASS default-PIE glibc through in-tree ld.so")
    print("  PASS high anonymous mmap above 4 GiB")
    print("  PASS CLOCK_REALTIME/gettimeofday/time wall clock and nanosleep")
    print("  PASS getdents64/*at/prctl/getrusage/sysinfo")
    print("  PASS statx/getcpu/membarrier/sched_setaffinity")
    print("  PASS select/pselect6 pipe readiness and EBADF")
    print("  PASS credentials/umask/chmod/chown/DAC + sticky /tmp")
    print("  PASS symlink/readlink/stat-no-follow/O_NOFOLLOW/ELOOP + hard links")
    print("  PASS POSIX stat/statx timestamps, utimensat/futimens/utime, UTIME_NOW/OMIT")
    print("  PASS timestamp persistence: memfs, FFS2 COW on-disk, FAT32 DOS time")
    print("  PASS high file-backed mmap above 4 GiB")
    print("  PASS anonymous demand paging: lazy mmap, zero faults, mincore, mprotect/mremap/madvise, /proc maps")
    print("  PASS COW fork: PMM-proven lazy copies, memfd/shared-anon isolation, leak-free cycles")
    print("  PASS dynamic per-process VMA table: 7200 mappings, mprotect splits, COW fork, unmap, 12 leak-free fork cycles")
    print("  PASS PIE brk: heap capped below ld.so, 2 MiB growth, rejected 0xF00000 does not corrupt libc")
    print("  PASS file page cache: PMM-proven 64 MiB lazy mmap, shared pages, private COW, mincore/DONTNEED, EOF, fork, truncate, bounded eviction, msync writeback")
    print("  PASS page cache mount generation: unmount/remount never serves stale file pages")
    print("  PASS fd table: 200 fds, dup/dup2/dup3, close_range, CLOEXEC, EMFILE, pthread sharing")
    print("  PASS signalfd/signalfd4: SIGUSR1/SIGCHLD siginfo, mask update, poll/epoll, EAGAIN/EINVAL/EBADF")
    print("  PASS openat2: open_how decode, O_CREAT relative dirfd, size/tail/resolve validation")
    print("  PASS clone3: CLONE_THREAD and fork-like forms, bad size/flags/unsupported fields")
    print("  PASS pidfd: open/poll/select/epoll, SIGTERM/SIGKILL, permission, EBADF/EINVAL/ESRCH, reaped-generation reuse, waitid(P_PIDFD)")
    print("  PASS pidfd_getfd: same-uid duplicate is CLOEXEC, EINVAL/EBADF checks")
    print("  PASS epoll: level-triggered repeats, EPOLLET no-repeat/new-edge, EPOLLONESHOT disarm/re-arm, EPOLLEXCLUSIVE refused")
    print("  PASS seccomp: no_new_privs/CAP_SYS_ADMIN gate, strict SIGKILL/write+exit, BPF allow/errno/kill/trap, arch/args, fork/clone/exec inheritance, COW chains, invalid programs, TSYNC group install + diverged-TID")
    print("  PASS seccomp SIGSYS ABI: SYS_SECCOMP siginfo (si_code/si_errno/si_call_addr/si_syscall/si_arch), real ucontext_t with the trapped syscall in REG_RAX, REG_RAX emulation of the trapped call, blocked/ignored force-fatal, repeat delivery, raw RET_DATA pass-through")
    print("  PASS security ABI: setfsuid/setfsgid VFS effect, capget/capset + bounding/ambient sets, keyring permissions/quota/cleanup, bounded perf/bpf, live userfaultfd, protection keys, Landlock, memfd_secret, LSM attributes and live VMA sealing")
    print("  PASS POSIX timers: create/settime/gettime/getoverrun/delete, one-shot/interval/absolute, SIGEV_NONE, overrun, fork/exec, bounded EAGAIN")
    print("  PASS administrative: getitimer/alarm/setitimer, times, clock discipline/adjtimex, syslog reads, quotactl/quotactl_fd ABI, reboot errno/permission, chroot, ioprio, statmount/listmount, documented ENOSYS facilities")
    print("  PASS read-only /proc: live status/stat/statm/maps, meminfo/cpuinfo/version/uptime/loadavg/mounts/limits, fd dir + readlink/open-through, lseek/ENOENT")
    print("  PASS /proc/<pid>/cmdline+environ: real exec argv/envp (all args, NUL-separated, chunked reads), fork inheritance, zero bytes for a never-exec'd kernel task")
    print("  PASS read-only /sys: class/net + block + dev/char/block + devices discovery, readlink/follow, lseek/ENOENT/EISDIR/ENOTDIR, 0444/0555/0777")
    print("  PASS rseq: registration/unregistration, ALIGN/len/flags validation, sched_getcpu CPU 0")
    print("  PASS epoll_pwait2: timespec deadline, NULL timeout readiness, tv_nsec/negative EINVAL, EBADF")
    print("  PASS faccessat2: flags 0/AT_EACCESS/AT_SYMLINK_NOFOLLOW/AT_EMPTY_PATH, real-vs-effective IDs, EINVAL/ENOENT")
    print("  PASS fchmodat2: mode change, AT_SYMLINK_NOFOLLOW EOPNOTSUPP, AT_EMPTY_PATH, glibc fchmodat")
    print("  PASS sched: getparam/getscheduler SCHED_OTHER, setparam/setscheduler, EINVAL/EPERM/ESRCH/EFAULT")
    print("  PASS getpriority/setpriority: Linux 20-nice, clamping, EINVAL/ESRCH")
    print("  PASS sendmmsg/recvmmsg: 2-message batch, msg_len, EBADF, vlen EINVAL")
    print("  PASS data movement: sendfile/splice/tee/copy_file_range/fallocate/process_vm real bytes, offsets, short counts and errno on FFS2")
    print("  PASS namespaces: unshare mount/UTS/PID/IPC, setns via /proc/pid/ns, private FFS2 mount, UTS/PID isolation")
    print("  PASS io_uring: SINGLE_MMAP rings, NOP/READV/WRITEV/FSYNC/POLL_ADD, registered files/buffers, CQE order/errors, shared-ring threads, teardown")
    print("  PASS io_uring EXT_ARG: relative timespec deadline returns ETIME, nsec carry, argsz/sigmask validation, temporary sigmask blocks or unblocks a pending signal")
    print("  PASS io_uring fixed files: FILES_UPDATE/_UPDATE2 in-place slots via sqe->fd, -2 skip, -1 clear, partial count, EBUSY/ENXIO/EOVERFLOW")
    print("  PASS io_uring POLL_REMOVE: cancel by user_data (remove 0 then -ECANCELED), ENOENT miss, EINVAL off/op_flags/buf_index, update refused EOPNOTSUPP")
    print("  PASS process control: siginfo queue/timeouts, ptrace stops+registers, futex2 waitv/wake/wait/requeue, robust lists, kcmp, sched_attr, process_madvise/mrelease")
    print("  RESULT: PASS")
    print(f"  log: {LOG}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
