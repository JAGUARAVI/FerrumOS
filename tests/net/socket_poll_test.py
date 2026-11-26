#!/usr/bin/env python3
"""Linux poll/select TCP readiness test over QEMU slirp.

Builds a static glibc probe, injects it into a copy of the FFS2 image,
boots the BIOS image with an e1000 NIC, and connects to a host HTTP server at
10.0.2.2:<port>. The probe must see POLLOUT after connect, POLLIN after the
request, and select-readable before recv.

Usage: python3 tests/net/socket_poll_test.py [--port 8131]
"""

from __future__ import annotations

import argparse
import os
import re
import select
import shutil
import socket
import subprocess
import sys
import tempfile
import time

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
BUILD = os.path.join(ROOT, "build")
FS_BASE = os.path.join(BUILD, "ffs2.img")
KERNEL = os.path.join(BUILD, "kernel.bin")
STAGE1 = os.path.join(BUILD, "stage1.bin")
STAGE2 = os.path.join(BUILD, "stage2.bin")
ESP = os.path.join(BUILD, "efi-fat.img")
HOSTFS = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
LOG = os.path.join(BUILD, "net-socketpoll.log")
PROMPT = rb"ferrum:[^\r\n]*# "
ANSI = re.compile(rb"\x1b\[[0-?]*[ -/]*[@-~]")


def strip(data: bytes) -> str:
    return ANSI.sub(b"", data).decode("utf-8", "replace").replace("\r", "")


def run(cmd, **kw):
    return subprocess.run(cmd, capture_output=True, text=True, check=False, **kw)


class Serial:
    def __init__(self, path: str):
        deadline = time.time() + 25
        self.sock = None
        while time.time() < deadline:
            try:
                s = socket.socket(socket.AF_UNIX)
                s.connect(path)
                s.settimeout(0.05)
                self.sock = s
                break
            except OSError:
                time.sleep(0.05)
        if self.sock is None:
            raise RuntimeError("cannot connect to QEMU serial socket")
        self.buf = b""

    def wait(self, pattern, timeout=300.0):
        rx = re.compile(pattern)
        end = time.time() + timeout
        while time.time() < end:
            m = rx.search(self.buf)
            if m:
                out = self.buf[:m.end()]
                self.buf = self.buf[m.end():]
                return out
            try:
                d = self.sock.recv(65536)
                if d:
                    self.buf += d
            except socket.timeout:
                pass
        return b""

    def send(self, text: str, timeout=300.0):
        self.sock.sendall(text.encode() + b"\n")
        return self.wait(PROMPT, timeout)


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--port", type=int, default=8131)
    args = ap.parse_args()
    for path in (FS_BASE, KERNEL, STAGE1, STAGE2, ESP, HOSTFS):
        if not os.path.exists(path):
            print(f"missing {path}; run `make` and `make hostfs`")
            return 2
    if shutil.which("gcc") is None:
        print("missing gcc")
        return 2

    work = tempfile.mkdtemp(prefix="ferrum-sockpoll-")
    notes, failures = [], []
    server = qemu = ser = None
    transcript = ""
    try:
        gai = os.path.join(work, "getaddrinfo")
        r = run(["gcc", "-static", "-O2", "-no-pie",
                 os.path.join(ROOT, "tests", "linux", "getaddrinfo_probe.c"),
                 "-o", gai])
        if r.returncode != 0:
            raise RuntimeError(f"getaddrinfo build failed:\n{r.stderr}")
        probe = os.path.join(work, "socketpoll")
        r = run(["gcc", "-static", "-O2", "-no-pie",
                 os.path.join(ROOT, "tests", "linux", "socket_poll_probe.c"),
                 "-o", probe])
        if r.returncode != 0:
            raise RuntimeError(f"probe build failed:\n{r.stderr}")

        fs = os.path.join(work, "ffs2.img")
        shutil.copyfile(FS_BASE, fs)
        for host, guest in ((probe, "/bin/socketpoll"), (gai, "/bin/getaddrinfo")):
            r = run([HOSTFS, "--image", fs, "--put", host, guest])
            if r.returncode != 0:
                raise RuntimeError(f"hostfs --put {guest}: {r.stderr}")

        disk = os.path.join(work, "disk.img")
        r = run([sys.executable, os.path.join(ROOT, "tools", "mkdisk.py"),
                 "--stage1", STAGE1, "--stage2", STAGE2, "--kernel", KERNEL,
                 "--efi", ESP, "--fs", fs, "--out", disk, "--size-mb", "512"])
        if r.returncode != 0:
            raise RuntimeError(f"mkdisk: {r.stdout}{r.stderr}")
        r = run([sys.executable, os.path.join(ROOT, "tests", "net", "fix_layout.py"),
                 "--image", disk, "--kernel", KERNEL, "--esp", ESP, "--size-mb", "512"])
        if r.returncode != 0:
            raise RuntimeError(f"fix_layout: {r.stdout}{r.stderr}")

        www = os.path.join(work, "www")
        os.makedirs(www)
        with open(os.path.join(www, "index.html"), "wb") as f:
            f.write(b"<!doctype html><title>SOCKPOLL</title><p>SOCKPOLL-OK</p>\n")
        http_log_path = os.path.join(work, "http.log")
        http_log = open(http_log_path, "wb")
        server = subprocess.Popen(
            [sys.executable, "-m", "http.server", str(args.port), "--bind", "127.0.0.1"],
            cwd=www, stdout=http_log, stderr=subprocess.STDOUT,
            start_new_session=True)
        for _ in range(100):
            try:
                with socket.create_connection(("127.0.0.1", args.port), 0.2):
                    break
            except OSError:
                time.sleep(0.05)

        sock = os.path.join(work, "serial.sock")
        qemu = subprocess.Popen(
            ["qemu-system-x86_64", "-M", "q35", "-cpu", "max", "-m", "1024",
             "-smp", "1", "-display", "none", "-no-reboot",
             "-nic", "user,model=e1000",
             "-serial", f"unix:{sock},server=on,wait=on",
             "-drive", f"file={disk},format=raw,if=ide"],
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
            start_new_session=True)
        ser = Serial(sock)
        boot = ser.wait(PROMPT, 300)
        transcript += strip(boot)
        if not boot:
            raise RuntimeError("boot did not reach the prompt")

        out = ser.send(f"linux /disk/bin/socketpoll 10.0.2.2 {args.port}", 120)
        transcript += strip(out)
        if "SOCKPOLL-OK" not in strip(out):
            failures.append(f"probe did not report SOCKPOLL-OK:\n{strip(out)[-1000:]}")
        # SO_RCVBUF/SO_SNDBUF must report the real buffers, not a hardcoded
        # 8192: the receive ring is 96 KiB and a caller sizes reads from this.
        if "SOCKPOLL-BUF-Ok" not in strip(out):
            failures.append(
                "probe: getsockopt(SO_RCVBUF/SO_SNDBUF) did not report the "
                f"real buffers:\n{strip(out)[-1000:]}")
        if not re.search(r"linux: pid \d+ exited \(0\)", strip(out)):
            failures.append("probe did not exit 0")
        if "POLLOUT" not in strip(out) or "POLLIN" not in strip(out):
            failures.append("probe did not exercise POLLOUT/POLLIN")
        if "SELECT" not in strip(out):
            failures.append("probe did not exercise select")
        notes.append("static glibc socket poll probe returned")
        out = ser.send("linux /disk/bin/getaddrinfo", 120)
        transcript += strip(out)
        if "GETADDRINFO-OK" not in strip(out):
            failures.append(f"getaddrinfo probe failed:\n{strip(out)[-1200:]}")
        if "GETADDRINFO-HOSTS-OK" not in strip(out):
            failures.append("getaddrinfo did not resolve /etc/hosts localhost")
        if "GETADDRINFO-DNS-OK" not in strip(out):
            failures.append("getaddrinfo did not resolve a DNS name")
        if not re.search(r"linux: pid \d+ exited \(0\)", strip(out)):
            failures.append("getaddrinfo probe did not exit 0")
        try:
            http_log.flush()
            with open(http_log_path, "r", errors="replace") as f:
                hlog = f.read().strip()
            notes.append("host HTTP log: " + (hlog[-300:] if hlog else "<empty>"))
        except OSError:
            pass
    finally:
        try:
            if ser:
                ser.sock.sendall(b"shutdown\n")
                time.sleep(0.5)
        except OSError:
            pass
        try:
            http_log.close()
        except Exception:
            pass
        for p in (qemu, server):
            if p:
                try:
                    p.terminate()
                    p.wait(5)
                except Exception:
                    try:
                        p.kill()
                    except Exception:
                        pass
        shutil.rmtree(work, ignore_errors=True)

    with open(LOG, "w") as f:
        f.write("FerrumOS Linux socket poll/select test\n")
        f.write(transcript)
        for n in notes:
            f.write(f"  {n}\n")
        for fail in failures:
            f.write(f"  FAIL {fail}\n")
        f.write("RESULT: FAIL\n" if failures else "RESULT: PASS\n")

    print("FerrumOS Linux socket poll/select test")
    for n in notes:
        print(f"  {n}")
    for fail in failures:
        print("  FAIL", fail)
    if failures:
        print("  RESULT: FAIL")
        print(f"  log: {LOG}")
        return 1
    print("  PASS POLLOUT/POLLIN/select over TCP")
    print("  RESULT: PASS")
    print(f"  log: {LOG}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
