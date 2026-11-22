#!/usr/bin/env python3
"""SNTP client test with a local mock server.

The guest sends a 48-byte mode-3 request to 10.0.2.2:<port>; the host UDP
server replies with mode 4 and a fixed 2026-07-01T12:00:00Z transmit timestamp.
The shell must report synchronization and `date` must show that wall clock,
proving NTP updates the cached RTC/PIT epoch rather than only a counter.

Usage: python3 tests/net/ntp_test.py [--port 8129]
"""

from __future__ import annotations

import argparse
import calendar
import os
import re
import socket
import subprocess
import sys
import tempfile
import threading
import time

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
BUILD = os.path.join(ROOT, "build")
IMAGE = os.path.join(BUILD, "ferrum-bios.img")
LOG = os.path.join(BUILD, "net-ntp.log")
PROMPT = rb"ferrum:[^\r\n]*# "
ANSI = re.compile(rb"\x1b\[[0-?]*[ -/]*[@-~]")
FIXED = calendar.timegm((2026, 7, 1, 12, 0, 0))
NTP_EPOCH = 2_208_988_800


def strip(data: bytes) -> str:
    return ANSI.sub(b"", data).decode("utf-8", "replace").replace("\r", "")


class UdpServer:
    def __init__(self, port: int):
        self.port = port
        self.sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        self.sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self.sock.bind(("127.0.0.1", port))
        self.sock.settimeout(0.2)
        self.stop_flag = False
        self.requests = 0
        self.thread = threading.Thread(target=self._run, daemon=True)
        self.thread.start()

    def _run(self):
        while not self.stop_flag:
            try:
                data, addr = self.sock.recvfrom(256)
            except socket.timeout:
                continue
            except OSError:
                return
            if len(data) < 48:
                continue
            self.requests += 1
            resp = bytearray(48)
            resp[0] = 0x24  # LI=0, VN=4, mode=4 (server)
            resp[1] = 2     # stratum
            resp[2] = 6     # poll
            resp[3] = 0xEC  # precision
            secs = (FIXED + NTP_EPOCH) & 0xFFFFFFFF
            resp[40:44] = secs.to_bytes(4, "big")
            try:
                self.sock.sendto(bytes(resp), addr)
            except OSError:
                return

    def close(self):
        self.stop_flag = True
        try:
            self.sock.close()
        except OSError:
            pass


class Qemu:
    def __init__(self, image: str):
        self.dir = tempfile.mkdtemp(prefix="ferrum-ntp-")
        self.sock_path = os.path.join(self.dir, "serial.sock")
        self.proc = subprocess.Popen(
            [
                "qemu-system-x86_64", "-M", "q35", "-cpu", "max", "-m", "1024",
                "-display", "none", "-no-reboot", "-nic", "user,model=e1000",
                "-serial", f"unix:{self.sock_path},server=on,wait=on",
                "-drive", f"file={image},format=raw,if=ide",
            ],
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        )
        deadline = time.time() + 20
        while time.time() < deadline:
            try:
                s = socket.socket(socket.AF_UNIX)
                s.connect(self.sock_path)
                s.settimeout(0.05)
                self.ser = s
                self.buf = b""
                return
            except OSError:
                time.sleep(0.05)
        raise RuntimeError("QEMU serial socket did not appear")

    def read_until(self, pattern, timeout=90.0):
        end = time.time() + timeout
        rx = re.compile(pattern)
        while time.time() < end:
            m = rx.search(self.buf)
            if m:
                out = self.buf[:m.end()]
                self.buf = self.buf[m.end():]
                return out
            try:
                data = self.ser.recv(65536)
                if data:
                    self.buf += data
            except socket.timeout:
                pass
        return b""

    def send(self, text: str, timeout=90.0):
        self.ser.sendall(text.encode() + b"\n")
        return self.read_until(PROMPT, timeout)

    def close(self):
        try:
            self.ser.sendall(b"shutdown\n")
        except OSError:
            pass
        deadline = time.time() + 20
        while self.proc.poll() is None and time.time() < deadline:
            time.sleep(0.1)
        if self.proc.poll() is None:
            self.proc.terminate()
        try:
            self.proc.wait(5)
        except subprocess.TimeoutExpired:
            self.proc.kill()


def main() -> int:
    p = argparse.ArgumentParser()
    p.add_argument("--port", type=int, default=8129)
    args = p.parse_args()
    if not os.path.exists(IMAGE):
        print(f"missing {IMAGE}; run `make`")
        return 2

    server = UdpServer(args.port)
    q = None
    notes = []
    failures = []
    text = ""
    try:
        q = Qemu(IMAGE)
        boot = strip(q.read_until(PROMPT, 180))
        if "link up" not in boot and "e1000" not in boot:
            notes.append("boot did not print the NIC line")
        out = strip(q.send(f"ntp 10.0.2.2:{args.port}", 90))
        text += out
        if "ntp: synchronized" not in out:
            failures.append(f"ntp did not synchronize:\n{out[-600:]}")
        if "2026-07-01 12:00:00" not in out:
            failures.append(f"ntp did not set the expected date:\n{out[-600:]}")
        out2 = strip(q.send("date", 30))
        text += out2
        if "2026-07-01 12:00:00" not in out2:
            failures.append(f"date did not show the NTP time:\n{out2[-400:]}")
        notes.append(f"host UDP requests={server.requests}")
        if server.requests == 0:
            failures.append("guest did not send an NTP request")
    finally:
        if q is not None:
            q.close()
        server.close()

    with open(LOG, "w") as f:
        f.write("FerrumOS SNTP test\n")
        for n in notes:
            f.write(f"  {n}\n")
        f.write(text)
        for fail in failures:
            f.write(f"  FAIL {fail}\n")
        f.write("RESULT: FAIL\n" if failures else "RESULT: PASS\n")

    print("FerrumOS SNTP test")
    for n in notes:
        print(f"  {n}")
    for fail in failures:
        print("  FAIL", fail)
    if failures:
        print("  RESULT: FAIL")
        print(f"  log: {LOG}")
        return 1
    print("  PASS mock SNTP request/response, cached wall clock, date")
    print("  RESULT: PASS")
    print(f"  log: {LOG}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
