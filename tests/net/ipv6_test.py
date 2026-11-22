#!/usr/bin/env python3
"""FerrumOS IPv6 / dual-stack M1 test (BIOS, e1000, TCG).

Builds the static glibc `ipv6_probe`, injects it into a copy of the FerrumFS
image, assembles a fresh BIOS disk image with the existing parts, boots it, and
drives the shell:

    ping6 ::1
    ipv6selftest
    linux /disk/bin/ipv6probe loopback
    net

Expected evidence:
  * `ping6 ::1`: three ICMPv6 echo replies, 0% loss
  * `ipv6selftest`: every IPV6-SELFTEST-OK line, DONE failures=0, including
    malformed IPv6, fragment, extension-length, ICMPv6/UDP/TCP checksum and
    extension-header-walk cases
  * probe: IPV6-GUEST-OK failures=0 with AF_INET6 bind/connect/sendto/recvfrom/
    getsockname/getpeername/listen/accept over ::1
  * `net`: the IPv4 interface is still configured (no IPv4 regression in the
    same boot)

The full serial transcript is written to build/ipv6-<mode>.log.

Usage: python3 tests/net/ipv6_test.py [--mode bios|uefi]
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
import time

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
BUILD = os.path.join(ROOT, "build")
FS_BASE = os.path.join(BUILD, "ferrumfs.img")
KERNEL = os.path.join(BUILD, "kernel.bin")
STAGE1 = os.path.join(BUILD, "stage1.bin")
STAGE2 = os.path.join(BUILD, "stage2.bin")
ESP = os.path.join(BUILD, "efi-fat.img")
HOSTFS = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
PROMPT = rb"ferrum:[^\r\n]*# "
ANSI = re.compile(rb"\x1b\[[0-?]*[ -/]*[@-~]")
PANIC = re.compile(r"KERNEL PANIC|EXCEPTION [0-9]|triple fault", re.IGNORECASE)


def strip(data: bytes) -> str:
    return ANSI.sub(b"", data).decode("utf-8", "replace").replace("\r", "")


def run(cmd, **kw):
    return subprocess.run(cmd, capture_output=True, text=True, check=False, **kw)


class Serial:
    def __init__(self, path: str, timeout: float = 30.0):
        deadline = time.time() + timeout
        self.sock = None
        while time.time() < deadline:
            try:
                s = socket.socket(socket.AF_UNIX)
                s.connect(path)
                s.settimeout(0.2)
                self.sock = s
                break
            except OSError:
                time.sleep(0.05)
        if self.sock is None:
            raise RuntimeError(f"cannot connect to QEMU serial socket {path}")
        self.buf = b""

    def wait(self, pattern, timeout: float = 300.0) -> bytes:
        rx = re.compile(pattern)
        end = time.time() + timeout
        while time.time() < end:
            try:
                data = self.sock.recv(65536)
            except socket.timeout:
                continue
            except OSError:
                return b""
            if not data:
                return b""
            self.buf += data
            m = rx.search(self.buf)
            if m:
                out = self.buf[: m.end()]
                self.buf = self.buf[m.end():]
                return out
        return b""

    def send(self, text: str, timeout: float = 300.0) -> bytes:
        self.sock.sendall(text.encode() + b"\n")
        return self.wait(PROMPT, timeout)


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--mode", choices=("bios", "uefi"), default="bios")
    ap.add_argument("--keep", action="store_true")
    args = ap.parse_args()

    for path in (FS_BASE, KERNEL, STAGE1, STAGE2, ESP, HOSTFS):
        if not os.path.exists(path):
            print(f"missing {path}; run `make` and `make hostfs`")
            return 2
    if shutil.which("gcc") is None:
        print("missing gcc")
        return 2

    work = tempfile.mkdtemp(prefix="ferrum-ipv6-")
    notes: list[str] = []
    failures: list[str] = []
    warnings: list[str] = []
    qemu = ser = None
    transcript = ""
    try:
        probe = os.path.join(work, "ipv6probe")
        r = run(["gcc", "-static", "-O2", "-no-pie",
                 os.path.join(HERE, "ipv6_probe.c"), "-o", probe])
        if r.returncode != 0:
            raise RuntimeError(f"probe build failed:\n{r.stderr}")
        notes.append(f"built static glibc probe ({os.path.getsize(probe)} bytes)")

        fs = os.path.join(work, "ferrumfs.img")
        shutil.copyfile(FS_BASE, fs)
        r = run([HOSTFS, "--image", fs, "--put", probe, "/bin/ipv6probe"])
        if r.returncode != 0:
            raise RuntimeError(f"hostfs --put: {r.stderr}")
        notes.append("injected /bin/ipv6probe into a FerrumFS copy")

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
        notes.append("assembled a hybrid BIOS/UEFI disk image with the probe")

        sock = os.path.join(work, "serial.sock")
        cmd = ["qemu-system-x86_64", "-M", "q35", "-cpu", "max", "-m", "1024",
               "-smp", "1", "-display", "none", "-no-reboot",
               "-nic", "user,model=e1000",
               "-serial", f"unix:{sock},server=on,wait=on",
               "-drive", f"file={disk},format=raw,if=ide"]
        if args.mode == "uefi":
            code = "/usr/share/edk2/x64/OVMF_CODE.4m.fd"
            var = os.path.join(work, "OVMF_VARS.4m.fd")
            shutil.copyfile("/usr/share/edk2/x64/OVMF_VARS.4m.fd", var)
            cmd += ["-drive", f"if=pflash,format=raw,readonly=on,file={code}",
                    "-drive", f"if=pflash,format=raw,file={var}"]
        qemu = subprocess.Popen(cmd, stdout=subprocess.DEVNULL,
                                stderr=subprocess.STDOUT,
                                start_new_session=True)
        ser = Serial(sock)
        boot = ser.wait(PROMPT, 300)
        transcript += strip(boot)
        if not boot:
            raise RuntimeError("boot did not reach the shell prompt")
        notes.append(f"{args.mode} boot reached the shell prompt")

        # ---- IPv4 interface remains configured ---------------------------
        out = ser.send("net", 60)
        transcript += strip(out)
        text = strip(out)
        if "10.0.2.15" not in text or "255.255.255.0" not in text:
            failures.append(f"net did not report the IPv4 interface:\n{text[-1500:]}")
        else:
            notes.append("net: IPv4 10.0.2.15/255.255.255.0 still configured")

        # ---- ping6 ::1 ----------------------------------------------------
        out = ser.send("ping6 ::1", 120)
        transcript += strip(out)
        text = strip(out)
        replies = len(re.findall(r"32 bytes from ::1: icmp6_seq=\d+", text))
        if replies != 3:
            failures.append(
                f"ping6 ::1 produced {replies} replies (want 3):\n{text[-1500:]}")
        if "3 packets transmitted, 3 received, 0% packet loss" not in text:
            failures.append(f"ping6 ::1 statistics wrong:\n{text[-1500:]}")
        if replies == 3:
            notes.append("ping6 ::1: 3/3 ICMPv6 echo replies, 0% loss")

        # ---- in-kernel malformed-packet / loopback self-test ---------------
        out = ser.send("ipv6selftest", 180)
        transcript += strip(out)
        text = strip(out)
        if "IPV6-SELFTEST-DONE failures=0" not in text:
            failures.append(f"ipv6selftest did not pass:\n{text[-3000:]}")
        if "IPV6-SELFTEST-FAIL" in text:
            failures.append("ipv6selftest reported FAIL lines")
        for marker in (
            "IPV6-SELFTEST-OK parse-loopback",
            "IPV6-SELFTEST-OK icmpv6-echo-request-answered",
            "IPV6-SELFTEST-OK reject-truncated-header",
            "IPV6-SELFTEST-OK reject-bad-version",
            "IPV6-SELFTEST-OK reject-oversized-payload",
            "IPV6-SELFTEST-OK reject-fragment-header",
            "IPV6-SELFTEST-OK reject-bad-ext-length",
            "IPV6-SELFTEST-OK reject-icmpv6-bad-checksum",
            "IPV6-SELFTEST-OK reject-udp6-bad-checksum",
            "IPV6-SELFTEST-OK accept-hop-by-hop-udp6",
            "IPV6-SELFTEST-OK udp6-sendto-builder-checksum",
            "IPV6-SELFTEST-OK udp6-recvfrom-source",
            "IPV6-SELFTEST-OK connect-tcp6",
            "IPV6-SELFTEST-OK accept-tcp6",
            "IPV6-SELFTEST-OK recv-tcp6",
            "IPV6-SELFTEST-OK reject-tcp6-bad-checksum-no-child",
            "IPV6-SELFTEST-OK accept-tcp6-good-syn-creates-child",
            "IPV6-SELFTEST-OK socket-count-restored",
        ):
            if marker not in text:
                failures.append(f"ipv6selftest missing marker: {marker}")
        if "IPV6-SELFTEST-DONE failures=0" in text and "IPV6-SELFTEST-FAIL" not in text:
            notes.append("ipv6selftest: 26 checks, malformed IPv6 rejected safely")

        # ---- Linux ABI AF_INET6 socket probe -------------------------------
        out = ser.send("linux /disk/bin/ipv6probe loopback", 240)
        transcript += strip(out)
        text = strip(out)
        if "IPV6-GUEST-OK failures=0" not in text:
            failures.append(f"AF_INET6 probe did not pass:\n{text[-3000:]}")
        if "IPV6-PROBE-FAIL" in text:
            failures.append("AF_INET6 probe reported FAIL lines")
        for marker in (
            "IPV6-PROBE-OK tcp6-so-domain-af-inet6",
            "IPV6-PROBE-OK tcp6-ipv6-v6only-is-1",
            "IPV6-PROBE-OK tcp6-set-v6only-0-eopnotsupp",
            "IPV6-PROBE-OK tcp6-bind-::1",
            "IPV6-PROBE-OK tcp6-getsockname",
            "IPV6-PROBE-OK tcp6-listen",
            "IPV6-PROBE-OK tcp6-connect",
            "IPV6-PROBE-OK tcp6-getpeername",
            "IPV6-PROBE-OK tcp6-send",
            "IPV6-PROBE-OK tcp6-recv",
            "IPV6-PROBE-OK tcp6-child-exit",
            "IPV6-PROBE-OK udp6-bind-server",
            "IPV6-PROBE-OK udp6-client-getsockname",
            "IPV6-PROBE-OK udp6-sendto",
            "IPV6-PROBE-OK udp6-recvfrom-source",
            "IPV6-PROBE-OK udp6-server-reply",
            "IPV6-PROBE-OK udp6-poll-readable",
            "IPV6-PROBE-OK udp6-recv-reply-source",
            "IPV6-PROBE-OK bind-nonlocal-eaddrnotavail",
            "IPV6-PROBE-OK connect-nonlocal-enetunreach",
            "IPV6-PROBE-OK bind-short-sockaddr-einval",
        ):
            if marker not in text:
                failures.append(f"AF_INET6 probe missing marker: {marker}")
        if not re.search(r"linux: pid \d+ exited \(0\)", text):
            failures.append("AF_INET6 probe did not exit 0")
        if "IPV6-GUEST-OK failures=0" in text:
            notes.append("AF_INET6 Linux ABI probe: TCP/UDP over ::1 passed")

        # ---- clean shutdown ------------------------------------------------
        try:
            ser.send("shutdown", 60)
        except Exception:  # noqa: BLE001 - QEMU exits and closes the socket
            pass

        all_text = transcript
        if PANIC.search(all_text):
            failures.append("kernel panic/exception detected in serial transcript")
        if "IPV6-SELFTEST-FAIL" in all_text or "IPV6-PROBE-FAIL" in all_text:
            failures.append("FAIL marker found in serial transcript")
    finally:
        if qemu is not None:
            try:
                qemu.terminate()
                qemu.wait(timeout=10)
            except Exception:  # noqa: BLE001
                try:
                    qemu.kill()
                except Exception:  # noqa: BLE001
                    pass
        log = os.path.join(BUILD, f"ipv6-{args.mode}.log")
        with open(log, "w") as fh:
            fh.write(transcript)
        if not args.keep:
            shutil.rmtree(work, ignore_errors=True)

    print("== IPv6 M1 test ==")
    for note in notes:
        print(f"PASS: {note}")
    for warning in warnings:
        print(f"WARN: {warning}", file=sys.stderr)
    if failures:
        for failure in failures:
            print(f"FAIL: {failure}", file=sys.stderr)
        print(f"IPv6 test FAILED ({len(failures)} failure(s)); log: "
              f"build/ipv6-{args.mode}.log", file=sys.stderr)
        return 1
    print(f"IPv6 test PASSED (log: build/ipv6-{args.mode}.log)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
