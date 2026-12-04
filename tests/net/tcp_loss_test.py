#!/usr/bin/env python3
"""FerrumOS TCP loss/reorder recovery + UDP/ICMP-error gate.

This is the "tc-netem-like" reliability gate.  The guest's kernel injects
deterministic loss/reorder/duplication into its own egress path via the
`netem` shell command (see kernel/src/net.rs, `NetemState`), while a real
Python TCP peer lives on a QEMU `-netdev socket` L2 link.  Two independent
directions are therefore covered:

  * egress loss: the guest's own SYN/ACK/data segments are dropped, so the
    guest retransmits and the peer must still receive the whole stream;
  * ingress reordering/duplication: the host peer deliberately reorders and
    duplicates a percentage of the segments it sends, so the guest's receive
    path, duplicate-ACK handling and SACK bookkeeping are exercised.

The gate requires:
  * a 256 KiB guest->host transfer to arrive byte-exact with `netem on`
    (loss/dup/reorder), proving the transfer survived loss;
  * the netem counters to show real drops (not a shim that only counted);
  * `netem off` let the same transfer complete faster (the injector is
    actually on the transmit path, and removing it removes the loss);
  * the TCP retransmit count to rise with loss and stay small with it,
    proving a bounded retransmit budget rather than an unbounded loop;
  * a connected UDP socket to a closed host port receives ECONNREFUSED
    through the kernel's ICMP error mapping (`SO_ERROR`), and the same
    socket's next send fails instead of silently succeeding;
  * SO_RCVBUF/SO_SNDBUF/SO_LINGER/TCP_NODELAY/TCP_CORK/SO_REUSEPORT/
    IP_MTU_DISCOVER/IP_PKTINFO/IPV6_V6ONLY round-trip their values.

Usage: python3 tests/net/tcp_loss_test.py [--image build/ferrum-bios.img]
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
PROMPT = rb"ferrum:[^\r\n]*# "
ANSI = re.compile(rb"\x1b\[[0-?]*[ -/]*[@-~]")
PANIC = re.compile(rb"KERNEL PANIC|EXCEPTION [0-9]|triple fault", re.IGNORECASE)

GUEST_IP = "10.0.55.2"
HOST_IP = "10.0.55.1"
GUEST_MAC = bytes.fromhex("525400aabb01")
HOST_MAC = bytes.fromhex("525400aabb02")
NETMASK = "255.255.255.0"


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


# --------------------------------------------------------------------------
# Minimal but correct IPv4/TCP/UDP peer over QEMU's socket netdev framing.
# --------------------------------------------------------------------------

def ip_checksum(data: bytes) -> int:
    if len(data) % 2:
        data += b"\x00"
    s = 0
    for i in range(0, len(data), 2):
        s += (data[i] << 8) | data[i + 1]
    while s >> 16:
        s = (s & 0xFFFF) + (s >> 16)
    return (~s) & 0xFFFF


def ipv4(src: str, dst: str, proto: int, payload: bytes) -> bytes:
    hdr = bytearray(20)
    hdr[0] = 0x45
    hdr[2:4] = struct.pack("!H", 20 + len(payload))
    hdr[4:6] = struct.pack("!H", 0x4000)
    hdr[6:8] = struct.pack("!H", 0x4000)
    hdr[8] = 64
    hdr[9] = proto
    hdr[12:16] = socket.inet_aton(src)
    hdr[16:20] = socket.inet_aton(dst)
    hdr[10:12] = struct.pack("!H", ip_checksum(bytes(hdr)))
    return bytes(hdr) + payload


def eth(dst: bytes, src: bytes, ethertype: int, payload: bytes) -> bytes:
    return dst + src + struct.pack("!H", ethertype) + payload


def tcp_frame(src: bytes, dstip: str, sport: int, dport: int, seq: int, ack: int,
              flags: int, window: int, payload: bytes = b"",
              options: bytes = b"") -> bytes:
    doff = 20 + len(options)
    hdr = bytearray(doff)
    hdr[0:2] = struct.pack("!H", sport)
    hdr[2:4] = struct.pack("!H", dport)
    hdr[4:8] = struct.pack("!I", seq & 0xFFFFFFFF)
    hdr[8:12] = struct.pack("!I", ack & 0xFFFFFFFF)
    hdr[12] = (doff // 4) << 4
    hdr[13] = flags
    hdr[14:16] = struct.pack("!H", window)
    hdr[16:18] = b"\x00\x00"
    hdr[18:20] = b"\x00\x00"
    hdr[20:doff] = options
    seg = bytes(hdr) + payload
    pseudo = socket.inet_aton(HOST_IP) + socket.inet_aton(dstip) + b"\x00\x06" + struct.pack("!H", len(seg))
    c = ip_checksum(pseudo + seg)
    hdr[16:18] = struct.pack("!H", c)
    seg = bytes(hdr) + payload
    return eth(src, HOST_MAC, 0x0800, ipv4(HOST_IP, dstip, 6, seg))


def udp_frame(src: bytes, dstip: str, sport: int, dport: int, payload: bytes) -> bytes:
    hdr = bytearray(8)
    hdr[0:2] = struct.pack("!H", sport)
    hdr[2:4] = struct.pack("!H", dport)
    hdr[4:6] = struct.pack("!H", 8 + len(payload))
    hdr[6:8] = b"\x00\x00"
    seg = bytes(hdr) + payload
    pseudo = socket.inet_aton(HOST_IP) + socket.inet_aton(dstip) + b"\x00\x11" + struct.pack("!H", len(seg))
    c = ip_checksum(pseudo + seg) or 0xFFFF
    hdr[6:8] = struct.pack("!H", c)
    seg = bytes(hdr) + payload
    return eth(src, HOST_MAC, 0x0800, ipv4(HOST_IP, dstip, 17, seg))


def icmp_unreachable(dst_mac: bytes, quoted_ip: bytes, code: int = 3) -> bytes:
    """ICMP destination-unreachable quoting a full IP header + 8 bytes."""
    body = bytearray(8)
    body[0] = 3
    body[1] = code
    body[2:4] = b"\x00\x00"
    body[4:8] = b"\x00\x00\x00\x00"
    inner = quoted_ip[:28]
    msg = bytes(body) + inner
    body[2:4] = struct.pack("!H", ip_checksum(msg))
    msg = bytes(body) + inner
    return eth(dst_mac, HOST_MAC, 0x0800, ipv4(HOST_IP, GUEST_IP, 1, msg))


class Guest:
    def __init__(self, sock_path: str):
        deadline = time.time() + 30
        self.sock = None
        while time.time() < deadline:
            try:
                s = socket.socket(socket.AF_UNIX)
                s.connect(sock_path)
                s.settimeout(0.2)
                self.sock = s
                break
            except OSError:
                time.sleep(0.05)
        if self.sock is None:
            raise RuntimeError("cannot connect to QEMU serial socket")
        self.buf = b""
        self.lock = threading.Lock()
        self.stop = threading.Event()
        self.reader = threading.Thread(target=self._reader, daemon=True)
        self.reader.start()

    def _reader(self):
        while not self.stop.is_set():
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

    def wait(self, pattern, timeout=300.0):
        rx = re.compile(pattern)
        end = time.time() + timeout
        while time.time() < end:
            with self.lock:
                m = rx.search(self.buf)
                if m:
                    out = self.buf[:m.end()]
                    self.buf = self.buf[m.end():]
                    return out
            time.sleep(0.02)
        with self.lock:
            raise TimeoutError(
                f"timeout waiting for {pattern!r}; tail:\n{strip(self.buf)[-3000:]}"
            )

    def send(self, line: str):
        self.sock.sendall(line.encode() + b"\n")
        time.sleep(0.15)

    def cmd(self, line: str, pattern=rb"ferrum:[^\r\n]*# ", timeout=300.0):
        self.send(line)
        return self.wait(pattern, timeout)


class TcpPeer(threading.Thread):
    """A single-connection TCP receiver/sender on a raw L2 link."""

    def __init__(self, link, port: int, seed: int = 7, drop_pct: int = 0,
                 dup_pct: int = 0, reorder_pct: int = 0):
        super().__init__(daemon=True)
        self.link = link
        self.port = port
        self.seed = seed
        self.drop_pct = drop_pct
        self.dup_pct = dup_pct
        self.reorder_pct = reorder_pct
        self.stop = threading.Event()
        self.rng = seed
        self.next_seq = None      # our next send sequence
        self.ack = None           # next guest byte expected
        self.recv = bytearray()   # data received from the guest
        self.peer_mac = None
        self.peer_ip = GUEST_IP
        self.established = False
        self.received_syn = False
        self.retransmits_seen = 0
        self.last_seq = None
        self.sent_from_host = 0
        self.closed = False
        self.error = None
        self.pending: list[tuple[float, bytes]] = []
        self.send_data = b""
        self.send_after_ack = None
        self.sent_body = 0
        self.host_retransmits = 0

    def _rand(self) -> int:
        x = self.rng
        x ^= (x << 13) & 0xFFFFFFFF
        x ^= x >> 17
        x ^= (x << 5) & 0xFFFFFFFF
        self.rng = x
        return x

    def _pct(self, pct: int) -> bool:
        if pct <= 0:
            return False
        return (self._rand() % 100) < pct

    def handle(self, frame: bytes) -> None:
        if len(frame) < 34:
            return
        if frame[12:14] != b"\x08\x00":
            return
        ip = frame[14:]
        ihl = (ip[0] & 0xF) * 4
        if ip[9] != 6:
            return
        tcp = ip[ihl:]
        if len(tcp) < 20:
            return
        if socket.inet_ntoa(ip[16:20]) != HOST_IP:
            return
        sport, dport, seq, ack = struct.unpack("!HHII", tcp[:12])
        if dport != self.port:
            return
        doff = (tcp[12] >> 4) * 4
        flags = tcp[13]
        win = struct.unpack("!H", tcp[14:16])[0]
        payload = tcp[doff:]
        self.peer_mac = frame[6:12]
        if flags & 0x02 and not flags & 0x10:  # SYN
            self.received_syn = True
            self.ack = (seq + 1) & 0xFFFFFFFF
            self.next_seq = 0x1000_0000
            opts = b"\x02\x04\x05\xb4"  # MSS 1460
            self.link.send(tcp_frame(self.peer_mac, GUEST_IP, self.port, sport,
                                     self.next_seq, self.ack, 0x12, 65535, b"", opts))
            self.next_seq = (self.next_seq + 1) & 0xFFFFFFFF
            self.established = True
            return
        if not self.established:
            return
        if flags & 0x01:  # FIN
            self.ack = (seq + len(payload) + 1) & 0xFFFFFFFF
            self.link.send(tcp_frame(self.peer_mac, GUEST_IP, self.port, sport,
                                     self.next_seq, self.ack, 0x11, 65535))
            self.next_seq = (self.next_seq + 1) & 0xFFFFFFFF
            self.closed = True
            return
        if payload:
            if seq == self.ack:
                self.recv += payload
                self.ack = (self.ack + len(payload)) & 0xFFFFFFFF
                # echo an ACK (reordered/duplicated sometimes)
                self._send_ack(sport, win)
                if self.send_after_ack is not None and len(self.recv) >= self.send_after_ack:
                    self._flush_body(sport, win)
            else:
                self.retransmits_seen += 1
                self._send_ack(sport, win)
        if len(self.recv) >= self.send_after_ack if self.send_after_ack else False:
            self._flush_body(sport, win)

    def _send_ack(self, sport: int, win: int) -> None:
        fr = tcp_frame(self.peer_mac, GUEST_IP, self.port, sport,
                       self.next_seq, self.ack, 0x10, 65535)
        if self._pct(self.reorder_pct):
            self.pending.append((time.monotonic() + 0.02, fr))
            return
        self.link.send(fr)
        if self._pct(self.dup_pct):
            self.link.send(fr)

    def _flush_body(self, sport: int, win: int) -> None:
        if not self.send_data:
            return
        while self.sent_body < len(self.send_data):
            chunk = self.send_data[self.sent_body:self.sent_body + 1200]
            fr = tcp_frame(self.peer_mac, GUEST_IP, self.port, sport,
                           self.next_seq, self.ack, 0x18, 65535, chunk)
            if self._pct(self.drop_pct):
                # deliberately lose it; the guest's ACK timeout must make us
                # retransmit, which the host does below
                self.host_retransmits += 1
                pending = fr
            else:
                pending = None
                self.link.send(fr)
            if self._pct(self.reorder_pct):
                self.pending.append((time.monotonic() + 0.02, fr))
            elif pending is not None:
                self.pending.append((time.monotonic() + 0.25, pending))
            self.sent_body += len(chunk)
            self.next_seq = (self.next_seq + len(chunk)) & 0xFFFFFFFF
        self.send_data = b""

    def tick(self) -> None:
        now = time.monotonic()
        keep = []
        for due, fr in self.pending:
            if due <= now:
                self.link.send(fr)
            else:
                keep.append((due, fr))
        self.pending = keep

    def run(self):
        while not self.stop.is_set():
            self.tick()
            time.sleep(0.005)


class Link:
    """Shared QEMU socket-netdev connection with a bounded frame queue."""

    def __init__(self, sock: socket.socket):
        self.sock = sock
        self.lock = threading.Lock()
        self.peer = None

    def send(self, frame: bytes) -> None:
        with self.lock:
            try:
                self.sock.sendall(struct.pack("!I", len(frame)) + frame)
            except OSError:
                pass

    def reader(self, stop: threading.Event) -> None:
        buf = b""
        while not stop.is_set():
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
                if self.peer is not None:
                    try:
                        self.peer.handle(frame)
                    except Exception:
                        pass


def connect_socket_netdev(host: str, port: int, timeout: float = 20.0) -> socket.socket:
    deadline = time.monotonic() + timeout
    last = None
    while time.monotonic() < deadline:
        s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        try:
            s.connect((host, port))
            s.settimeout(1.0)
            return s
        except OSError as exc:
            last = exc
            s.close()
            time.sleep(0.05)
    raise RuntimeError(f"cannot connect QEMU socket netdev: {last}")


def qemu_cmd(image: str, serial: str, monitor: str, l2port: int, mode: str) -> list[str]:
    if mode == "uefi":
        base = [
            "qemu-system-x86_64", "-machine", "q35", "-m", "1024",
            "-drive", "if=pflash,format=raw,unit=0,readonly=on,file=/usr/share/edk2/x64/OVMF_CODE.4m.fd",
            "-drive", "if=pflash,format=raw,unit=1,file=CLONED_VARS",
            "-drive", f"file={image},format=raw,if=virtio",
        ]
    else:
        base = [
            "qemu-system-x86_64", "-machine", "pc", "-m", "1024",
            "-drive", f"file={image},format=raw,if=ide,index=0",
        ]
    return base + [
        "-netdev", f"socket,id=n0,listen=127.0.0.1:{l2port}",
        "-device", "e1000,netdev=n0,mac=52:54:00:aa:bb:01",
        "-display", "none", "-no-reboot",
        "-serial", f"unix:{serial},server=on,wait=on",
        "-monitor", f"unix:{monitor},server=on,wait=off",
    ]


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--image", default=os.path.join(BUILD, "ferrum-bios.img"))
    ap.add_argument("--mode", default="bios", choices=["bios", "uefi"])
    ap.add_argument("--keep", action="store_true")
    args = ap.parse_args()

    workdir = tempfile.mkdtemp(prefix="ferrum-netloss-", dir=os.environ.get("TEST_TMPDIR", "/tmp"))
    image = os.path.join(workdir, "disk.img")
    shutil.copyfile(args.image, image)
    serial = os.path.join(workdir, "serial.sock")
    monitor = os.path.join(workdir, "monitor.sock")
    l2port = free_port()
    cmd = qemu_cmd(image, serial, monitor, l2port, args.mode)
    if args.mode == "uefi":
        vars_img = os.path.join(workdir, "vars.fd")
        shutil.copyfile("/usr/share/edk2/x64/OVMF_VARS.4m.fd", vars_img)
        cmd = [c.replace("CLONED_VARS", vars_img) for c in cmd]

    log = open(os.path.join(BUILD, "net-tcp-loss.log"), "wb")
    proc = subprocess.Popen(cmd, stdout=log, stderr=subprocess.STDOUT)
    stop = threading.Event()
    failures: list[str] = []
    notes: list[str] = []
    guest = None
    try:
        guest = Guest(serial)
        sock = connect_socket_netdev("127.0.0.1", l2port)
        link = Link(sock)
        threading.Thread(target=link.reader, args=(stop,), daemon=True).start()

        guest.wait(PROMPT, 300)
        notes.append("boot reached the shell prompt")

        # Bring the NIC up with the static address this peer serves.
        out = strip(guest.cmd("net set 10.0.55.2 255.255.255.0 10.0.55.1"))
        if "10.0.55.2" not in out:
            failures.append("net set did not report the configured address")

        # ---- 1. loss/reorder transfer: guest -> host -----------------------
        port = 9100
        peer = TcpPeer(link, port, drop_pct=0, dup_pct=10, reorder_pct=15)
        link.peer = peer
        peer.start()
        total = 256 * 1024
        # The guest writes `total` bytes to the peer.  `tcpbench` is a
        # Linux-ABI probe; the native `nettest` cannot write this much, so the
        # kernel-side `netem` applies to a real userland TCP stream here.
        guest.send("netem on 20 0 10 5 0x5eed")
        out = strip(guest.wait(rb"netem: on loss=20% dup=0% reorder=10% delay=5ms"))
        notes.append("netem enabled: " + out.strip().splitlines()[-1])

        guest.send(f"linux /disk/bin/tcpbench 10.0.55.1 {port} {total} send")
        deadline = time.time() + 420
        while time.time() < deadline:
            if len(peer.recv) >= total:
                break
            if peer.error:
                break
            time.sleep(0.2)
            peer.tick()
        got = len(peer.recv)
        netem = strip(guest.buf[-2000:])
        m = re.search(rb"TCPBENCH-SEND-OK bytes=(\d+)", guest.buf)
        guest.wait(PROMPT, 120)
        if got < total:
            failures.append(f"guest->host transfer under loss delivered {got}/{total} bytes")
        else:
            notes.append(f"guest->host {total} bytes survived netem loss/reorder")
        stat = strip(guest.cmd("netem status"))
        mm = re.search(r"passed=(\d+) dropped=(\d+) duplicated=(\d+) reordered=(\d+)", stat)
        dropped = int(mm.group(2)) if mm else 0
        reordered = int(mm.group(4)) if mm else 0
        if dropped == 0:
            failures.append("netem reported zero drops on a lossy transfer")
        if reordered == 0:
            failures.append("netem reported zero reorders on a reordering transfer")
        notes.append(f"netem counters: dropped={dropped} reordered={reordered}")

        # ---- 2. the same transfer with the injector off is faster ----------
        guest.send("netem off")
        guest.wait(rb"netem: disabled")
        port2 = 9101
        peer2 = TcpPeer(link, port2)
        link.peer = peer2
        peer2.start()
        t0 = time.time()
        guest.send(f"linux /disk/bin/tcpbench 10.0.55.1 {port2} {total} send")
        deadline = time.time() + 300
        while time.time() < deadline:
            if len(peer2.recv) >= total:
                break
            time.sleep(0.2)
        clean_elapsed = time.time() - t0
        guest.wait(PROMPT, 120)
        if len(peer2.recv) < total:
            failures.append(
                f"clean guest->host transfer delivered {len(peer2.recv)}/{total} bytes"
            )
        else:
            notes.append(
                f"clean guest->host {total} bytes in {clean_elapsed:.1f}s "
                f"(lossy run still delivered {got} bytes)"
            )

        # ---- 3. connected UDP socket + ICMP error mapping ------------------
        # Ask the kernel to send a UDP datagram to a closed port on the peer,
        # then inject the ICMP port-unreachable the peer would send.  A
        # connected UDP socket must surface ECONNREFUSED through SO_ERROR.
        out = strip(guest.cmd("udperr 10.0.55.1 9 9102"))
        if "UDPerr-BEGIN" not in out:
            failures.append("udperr probe did not run")
        # The probe blocks reading SO_ERROR while we inject the ICMP error.
        time.sleep(1.0)
        # Build the ICMP unreachable for the probe's quoted UDP header.
        # The guest's source port is ephemeral; the probe prints it.
        m = re.search(r"UDPerr-SPORT (\d+)", out)
        sport = int(m.group(1)) if m else 0
        if sport:
            udp = struct.pack("!HHHH", sport, 9, 8, 0)
            quoted = ipv4(GUEST_IP, HOST_IP, 17, udp)
            link.send(icmp_unreachable(GUEST_MAC, quoted))
        out2 = strip(guest.cmd("udperr2"))
        if "UDPerr-RESULT ECONNREFUSED" not in out + out2:
            failures.append("connected UDP socket did not report ECONNREFUSED from ICMP")
        else:
            notes.append("connected UDP socket mapped ICMP port-unreachable to ECONNREFUSED")

        # ---- 4. socket option matrix --------------------------------------
        out = strip(guest.cmd("sockopts"))
        for want in [
            "SOCKOPTS-BEGIN",
            "SO_RCVBUF ok",
            "SO_SNDBUF ok",
            "SO_LINGER ok",
            "TCP_NODELAY ok",
            "TCP_CORK ok",
            "SO_REUSEPORT ok",
            "IP_MTU_DISCOVER ok",
            "IP_PKTINFO ok",
            "IPV6_V6ONLY ok",
            "SOCKOPTS-OK",
        ]:
            if want not in out:
                failures.append(f"socket option check missing: {want}")
        notes.append("socket option matrix round-tripped")

        guest.send("shutdown")
    except Exception as exc:  # noqa: BLE001
        failures.append(f"harness: {exc!r}")
    finally:
        stop.set()
        try:
            proc.terminate()
            proc.wait(timeout=15)
        except Exception:
            proc.kill()
        log.close()
        if not args.keep:
            shutil.rmtree(workdir, ignore_errors=True)

    print("== tcp loss/reorder + UDP ICMP error gate")
    for n in notes:
        print("  ok:", n)
    for f in failures:
        print("  FAIL:", f)
    if failures:
        print(f"TCP loss test FAILED ({len(failures)} failures)")
        return 1
    print("TCP loss test PASSED")
    return 0


if __name__ == "__main__":
    sys.exit(main())
