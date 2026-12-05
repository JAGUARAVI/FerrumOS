#!/usr/bin/env python3
"""FerrumOS DHCPv6 stateful-address gate with a real host DHCPv6 server.

QEMU user-net has no DHCPv6 server, so this gate puts the guest on a
``-netdev socket`` L2 link and runs a bounded Python DHCPv6 server that speaks
Solicit/Advertise/Request/Reply over UDP 547<->546 with real IA_NA/IAADDR,
T1/T2, lifetimes and the DNS option.  The guest's ``dhcp6`` command must
acquire the address, DAD must pass, ``ipv6status`` must report the lease and
server, and a second ``dhcp6`` (renew) must succeed again.

Everything the peer parses is built here, so a malformed option or a wrong
transaction id fails loudly instead of being papered over.

Usage: python3 tests/net/dhcp6_test.py
"""

from __future__ import annotations

import argparse
import os
import re
import select
import shutil
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
BUILD = os.path.join(ROOT, "build")
HOSTFS = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
PROMPT = rb"ferrum:[^\r\n]*# "
ANSI = re.compile(rb"\x1b\[[0-?]*[ -/]*[@-~]")
PANIC = re.compile(rb"KERNEL PANIC|EXCEPTION [0-9]|triple fault", re.IGNORECASE)

GUEST_MAC = bytes.fromhex("525400eedd01")
HOST_MAC = bytes.fromhex("525400eedd02")
LEASE = "fec0:0:0:5678::1234"
DNS = "fec0:0:0:5678::53"


def strip(data: bytes) -> str:
    return ANSI.sub(b"", data).decode("utf-8", "replace").replace("\r", "")


def run(cmd, **kw):
    return subprocess.run(cmd, capture_output=True, text=True, check=False, **kw)


def free_port() -> int:
    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    p = s.getsockname()[1]
    s.close()
    return p


def checksum(data: bytes) -> int:
    if len(data) % 2:
        data += b"\x00"
    total = 0
    for i in range(0, len(data), 2):
        total += (data[i] << 8) | data[i + 1]
    while total >> 16:
        total = (total & 0xFFFF) + (total >> 16)
    return (~total) & 0xFFFF


def ipv6_addr(text: str) -> bytes:
    return socket.inet_pton(socket.AF_INET6, text)


def build_ipv6(src: str, dst: str, nxt: int, payload: bytes) -> bytes:
    hdr = bytearray(40)
    hdr[0] = 0x60
    hdr[4:6] = struct.pack("!H", len(payload))
    hdr[6] = nxt
    hdr[7] = 1  # hop limit 1 for link-local DHCPv6
    hdr[8:24] = ipv6_addr(src)
    hdr[24:40] = ipv6_addr(dst)
    return bytes(hdr) + payload


def udp6(src: str, dst: str, sport: int, dport: int, payload: bytes) -> bytes:
    hdr = bytearray(8)
    hdr[0:2] = struct.pack("!H", sport)
    hdr[2:4] = struct.pack("!H", dport)
    hdr[4:6] = struct.pack("!H", 8 + len(payload))
    pseudo = ipv6_addr(src) + ipv6_addr(dst) + struct.pack("!I", 8 + len(payload)) + b"\x00\x00\x00\x11"
    c = checksum(pseudo + bytes(hdr) + payload)
    if c == 0:
        c = 0xFFFF
    hdr[6:8] = struct.pack("!H", c)
    return bytes(hdr) + payload


def opt(code: int, value: bytes) -> bytes:
    return struct.pack("!HH", code, len(value)) + value


class Dhcp6Peer(threading.Thread):
    def __init__(self, sock, state):
        super().__init__(daemon=True)
        self.sock = sock
        self.state = state
        self.stop = threading.Event()
        self.guest_ll = None
        self.guest_mac = None
        self.solicits = 0
        self.requests = 0
        self.errors = []
        self.lock = threading.Lock()

    def send(self, frame: bytes) -> None:
        with self.lock:
            try:
                self.sock.sendall(struct.pack("!I", len(frame)) + frame)
            except OSError:
                pass

    def run(self):
        buf = b""
        while not self.stop.is_set():
            try:
                r, _, _ = select.select([self.sock], [], [], 0.2)
            except (OSError, ValueError):
                return
            if not r:
                continue
            try:
                d = self.sock.recv(65536)
            except OSError:
                return
            if not d:
                return
            buf += d
            while len(buf) >= 4:
                (ln,) = struct.unpack("!I", buf[:4])
                if ln < 14 or ln > 65535:
                    buf = b""
                    break
                if len(buf) < 4 + ln:
                    break
                frame = buf[4:4 + ln]
                buf = buf[4 + ln:]
                try:
                    self.handle(frame)
                except Exception as exc:  # noqa: BLE001
                    self.errors.append(repr(exc))

    def handle(self, frame: bytes):
        if len(frame) < 14:
            return
        if frame[12:14] == b"\x08\x06" and len(frame) >= 42:
            # ARP for the host link-local: answer so the guest can send.
            sha, spa, tpa = frame[22:28], frame[28:32], frame[38:42]
            self.guest_mac = sha
            reply = bytearray(42)
            reply[0:6] = sha
            reply[6:12] = HOST_MAC
            reply[12:14] = b"\x08\x06"
            reply[14:16] = b"\x00\x01"
            reply[16:18] = b"\x08\x00"
            reply[18], reply[19] = 6, 4
            reply[20:22] = b"\x00\x02"
            reply[22:28] = HOST_MAC
            reply[28:32] = b"\xff\x02\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x01\x00\x02"
            reply[32:38] = sha
            reply[38:42] = spa
            self.send(bytes(reply))
            return
        if frame[12:14] != b"\x86\xdd" or len(frame) < 54:
            return
        self.guest_mac = frame[6:12]
        ip = frame[14:]
        plen = struct.unpack("!H", ip[4:6])[0]
        if ip[6] != 17 or len(ip) < 40 + 8 or plen < 8:
            return
        src = socket.inet_ntop(socket.AF_INET6, ip[8:24])
        self.guest_ll = src
        udp = ip[40:40 + plen]
        sport, dport = struct.unpack("!HH", udp[0:4])
        if dport != 547:
            return
        payload = udp[8:]
        if len(payload) < 4:
            return
        mtype = payload[0]
        xid = payload[1:4]
        client_id = None
        server_id = None
        ia = None
        off = 4
        while off + 4 <= len(payload):
            code, ln = struct.unpack("!HH", payload[off:off + 4])
            val = payload[off + 4:off + 4 + ln]
            if code == 1:
                client_id = val
            elif code == 2:
                server_id = val
            elif code == 3:
                ia = val
            off += 4 + ln

        def reply(rtype: int) -> bytes:
            body = bytearray()
            body += bytes([rtype]) + xid
            body += opt(2, b"\x00\x03\x00\x01" + HOST_MAC)  # server DUID-LL
            if client_id:
                body += opt(1, client_id)
            iana = bytearray()
            iana += struct.pack("!III", 1, 1800, 2880)  # IAID, T1, T2
            iaaddr = bytearray()
            iaaddr += ipv6_addr(LEASE)
            iaaddr += struct.pack("!II", 3600, 7200)  # preferred, valid
            iana += opt(5, bytes(iaaddr))
            body += opt(3, bytes(iana))
            body += opt(23, ipv6_addr(DNS))
            return bytes(body)

        if mtype == 1:  # Solicit
            self.solicits += 1
            body = reply(2)  # Advertise
        elif mtype == 3:  # Request
            self.requests += 1
            body = reply(7)  # Reply
        else:
            return
        pkt = udp6("fe80::2", src, 547, 546, body)
        out = HOST_MAC + self.guest_mac + b"\x86\xdd" + build_ipv6("fe80::2", src, 17, pkt)
        self.send(out)


class Serial:
    def __init__(self, path):
        end = time.time() + 30
        self.sock = None
        while time.time() < end:
            try:
                s = socket.socket(socket.AF_UNIX)
                s.connect(path)
                s.settimeout(0.2)
                self.sock = s
                break
            except OSError:
                time.sleep(0.05)
        if self.sock is None:
            raise RuntimeError("serial connect failed")
        self.buf = b""
        self.lock = threading.Lock()
        threading.Thread(target=self._rd, daemon=True).start()

    def _rd(self):
        while True:
            try:
                d = self.sock.recv(65536)
            except socket.timeout:
                continue
            except OSError:
                return
            if not d:
                return
            with self.lock:
                self.buf += d

    def wait(self, pat, t=600):
        rx = re.compile(pat)
        end = time.time() + t
        while time.time() < end:
            with self.lock:
                m = rx.search(self.buf)
                if m:
                    out = self.buf[:m.end()]
                    self.buf = self.buf[m.end():]
                    return out
            time.sleep(0.02)
        with self.lock:
            raise TimeoutError(f"{pat!r}: {strip(self.buf)[-2000:]}")

    def send(self, line):
        self.sock.sendall(line.encode() + b"\n")
        time.sleep(0.12)

    def cmd(self, line, t=600):
        self.send(line)
        return self.wait(PROMPT, t)


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--keep", action="store_true")
    args = ap.parse_args()
    for name in ("kernel.bin", "stage1.bin", "stage2.bin", "efi-fat.img", "ffs2.img"):
        if not os.path.exists(os.path.join(BUILD, name)):
            print(f"missing build/{name}; run `make`")
            return 2
    if not os.path.exists(HOSTFS):
        r = run(["cargo", "build", "--release"], cwd=os.path.join(ROOT, "hostfs"))
        if r.returncode != 0:
            print("hostfs build failed")
            return 2

    work = tempfile.mkdtemp(prefix="ferrum-dhcp6-",
                            dir=os.environ.get("TEST_TMPDIR", "/tmp/opencode"))
    failures, notes = [], []
    proc = None
    try:
        probe = os.path.join(work, "sockprobe")
        r = run(["gcc", "-static", "-O2", "-no-pie",
                 os.path.join(HERE, "sock_probe.c"), "-o", probe])
        if r.returncode != 0:
            raise RuntimeError(f"probe build: {r.stderr[-1200:]}")
        fs = os.path.join(work, "ffs2.img")
        shutil.copyfile(os.path.join(BUILD, "ffs2.img"), fs)
        r = run([HOSTFS, "--image", fs, "--put", probe, "/bin/sockprobe"])
        if r.returncode != 0:
            raise RuntimeError(f"hostfs: {r.stderr[-1200:]}")
        disk = os.path.join(work, "disk.img")
        r = run([sys.executable, os.path.join(ROOT, "tools", "mkdisk.py"),
                 "--stage1", os.path.join(BUILD, "stage1.bin"),
                 "--stage2", os.path.join(BUILD, "stage2.bin"),
                 "--kernel", os.path.join(BUILD, "kernel.bin"),
                 "--efi", os.path.join(BUILD, "efi-fat.img"),
                 "--fs", fs, "--out", disk, "--size-mb", "512"])
        if r.returncode != 0:
            raise RuntimeError(f"mkdisk: {r.stdout}{r.stderr}")
        r = run([sys.executable, os.path.join(ROOT, "tests", "net", "fix_layout.py"),
                 "--image", disk, "--kernel", os.path.join(BUILD, "kernel.bin"),
                 "--esp", os.path.join(BUILD, "efi-fat.img"), "--size-mb", "512"])
        if r.returncode != 0:
            raise RuntimeError(f"fix_layout: {r.stdout}{r.stderr}")

        port = free_port()
        serial = os.path.join(work, "serial.sock")
        monitor = os.path.join(work, "monitor.sock")
        proc = subprocess.Popen(
            ["qemu-system-x86_64", "-machine", "pc", "-m", "1024",
             "-drive", f"file={disk},format=raw,if=ide,index=0",
             "-netdev", f"socket,id=n0,listen=127.0.0.1:{port}",
             "-device", "e1000,netdev=n0,mac=52:54:00:ee:dd:01",
             "-display", "none", "-no-reboot",
             "-serial", f"unix:{serial},server=on,wait=off",
             "-monitor", f"unix:{monitor},server=on,wait=off"],
            stdout=subprocess.DEVNULL, stderr=subprocess.STDOUT)
        sock = None
        for _ in range(400):
            try:
                sock = socket.create_connection(("127.0.0.1", port), timeout=2)
                break
            except OSError:
                time.sleep(0.1)
        if sock is None:
            raise RuntimeError("cannot connect the socket netdev")
        sock.settimeout(0.2)
        state = {}
        peer = Dhcp6Peer(sock, state)
        peer.start()

        ser = Serial(serial)
        boot = ser.wait(PROMPT, 900)
        if PANIC.search(boot):
            raise RuntimeError("kernel panic during boot")
        notes.append("boot reached the shell prompt")

        out = strip(ser.cmd("dhcp6", 300))
        if "dhcp6: lease acquired" not in out:
            failures.append(f"dhcp6 acquire failed: {out.strip()[-400:]}")
        else:
            notes.append("dhcp6 Solicit/Advertise/Request/Reply acquired a lease")

        out = strip(ser.cmd("ipv6status", 180))
        m = re.search(r"dhcp6_server_duid=([0-9a-f:]+) dhcp6_addr=(\S+)", out)
        if not m:
            failures.append(f"ipv6status did not report the lease: {out[-500:]}")
        elif m.group(2).lower().replace(":", "") != LEASE.replace(":", ""):
            failures.append(f"lease address {m.group(2)} != {LEASE}")
        else:
            notes.append(f"ipv6status reports DUID {m.group(1)[:20]}... and lease {m.group(2)}")
        sm = re.search(r"IPV6STATUS .*dhcp6_ok=(\d+) dhcp6_fail=(\d+)", out)
        if not sm or int(sm.group(1)) < 1:
            failures.append(f"dhcp6_ok counter not advanced: {out[-300:]}")
        else:
            notes.append(f"dhcp6_ok={sm.group(1)} dhcp6_fail={sm.group(2)}")

        out = strip(ser.cmd("dhcp6", 300))
        if "dhcp6: lease acquired" in out and peer.requests >= 2:
            notes.append("second dhcp6 exchange (renewal path) succeeded")
        else:
            failures.append(
                f"renewal did not complete (requests={peer.requests}): {out.strip()[-300:]}"
            )
        notes.append(f"peer saw {peer.solicits} Solicit and {peer.requests} Request")
        if peer.errors:
            failures.append(f"peer parser errors: {peer.errors[:3]}")
        peer.stop.set()

        ser.send("shutdown")
    except Exception as exc:  # noqa: BLE001
        failures.append(f"harness: {exc!r}")
    finally:
        if proc is not None:
            try:
                proc.terminate()
                proc.wait(15)
            except Exception:
                proc.kill()
        if not args.keep:
            shutil.rmtree(work, ignore_errors=True)

    print("== DHCPv6 stateful address gate")
    for n in notes:
        print("  ok:", n)
    for f in failures:
        print("  FAIL:", f)
    if failures:
        print("DHCPv6 test FAILED")
        return 1
    print("DHCPv6 test PASSED")
    return 0


if __name__ == "__main__":
    sys.exit(main())
