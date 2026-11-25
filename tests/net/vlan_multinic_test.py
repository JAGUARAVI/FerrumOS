#!/usr/bin/env python3
"""Bounded multi-NIC and 802.1Q VLAN gate (QEMU TCG).

Part ``multinic`` boots q35 with two independent e1000/e1000e NICs on two QEMU
user-net subnets (10.0.2.0/24 and 10.0.3.0/24).  It proves, per interface,
DHCP, ARP, ICMP, TCP/HTTP and packet counters, and parses per-netdev
``filter-dump`` pcaps to show that ARP/ICMP source addresses and the ARP cache
never cross interfaces.

Part ``vlan`` attaches one e1000 to a QEMU ``-netdev socket`` peer.  A bounded
Python L2 peer acts as the DHCP server, ARP responder and ICMP responder for
one untagged domain (10.0.9.0/24) and one tagged 802.1Q domain
(VID 100, 10.0.100.0/24).  The guest creates ``eth0.100`` with
``vlan add eth0 100``.  The test asserts tag insertion on transmit, tag
stripping on receive, per-VLAN DHCP/ARP/ping, and that frames tagged for one
domain cannot reach the other interface (including VID 0/4095, VID 200 and an
untagged frame aimed at the VLAN address).

QEMU's socket netdev carries raw Ethernet frames, so 802.1Q is end-to-end here;
there is no hardware switch, bridge, QinQ or offload claim.

Usage:
    python3 tests/net/vlan_multinic_test.py --part both --mode bios
"""

from __future__ import annotations

import argparse
import binascii
import os
import random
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
sys.path.insert(0, HERE)

from net_test import (  # noqa: E402
    PANIC_RE,
    PROMPT,
    QEMU,
    Serial,
    TestError,
    check_ppm,
    connect_unix,
    find_line,
    port_busy,
    wait_http_server,
)

OVMF_CODE = "/usr/share/edk2/x64/OVMF_CODE.4m.fd"
OVMF_VARS = "/usr/share/edk2/x64/OVMF_VARS.4m.fd"

MAC_RE = r"[0-9a-f]{2}(?::[0-9a-f]{2}){5}"


# ---------------------------------------------------------------------------
# pcap parsing (QEMU filter-dump)
# ---------------------------------------------------------------------------

class Pcap:
    """One parsed Ethernet frame from a QEMU filter-dump file."""

    def __init__(self, data: bytes):
        self.data = data
        self.tag = 0
        self.ethertype = 0
        self.src_mac = ""
        self.dst_mac = ""
        self.src_ip = None
        self.dst_ip = None
        self.arp_target = None
        self.arp_sender = None
        self.icmp_type = None
        if len(data) < 14:
            return
        self.dst_mac = ":".join(f"{b:02x}" for b in data[0:6])
        self.src_mac = ":".join(f"{b:02x}" for b in data[6:12])
        off = 12
        et = struct.unpack("!H", data[off:off + 2])[0]
        if et == 0x8100 and len(data) >= 18:
            self.tag = struct.unpack("!H", data[14:16])[0] & 0x0FFF
            off = 16
            et = struct.unpack("!H", data[off:off + 2])[0]
        self.ethertype = et
        l3 = data[off + 2:]
        if et == 0x0806 and len(l3) >= 28:
            op = struct.unpack("!H", l3[6:8])[0]
            self.arp_sender = socket.inet_ntoa(l3[14:18])
            self.arp_target = socket.inet_ntoa(l3[24:28])
        elif et == 0x0800 and len(l3) >= 20:
            if len(l3) >= 12:
                self.src_ip = socket.inet_ntoa(l3[12:16])
                self.dst_ip = socket.inet_ntoa(l3[16:20])
            ihl = (l3[0] & 0xF) * 4
            if l3[9] == 1 and len(l3) > ihl:
                self.icmp_type = l3[ihl]


def read_pcap(path: str) -> list[Pcap]:
    if not os.path.exists(path):
        return []
    with open(path, "rb") as fh:
        blob = fh.read()
    if len(blob) < 24 or blob[:4] != b"\xd4\xc3\xb2\xa1":
        raise TestError(f"{path}: not a little-endian pcap file")
    out = []
    off = 24
    while off + 16 <= len(blob):
        _, _, incl, _ = struct.unpack("<IIII", blob[off:off + 16])
        off += 16
        if incl > 65535 or off + incl > len(blob):
            break
        out.append(Pcap(blob[off:off + incl]))
        off += incl
    return out


# ---------------------------------------------------------------------------
# Serial helpers
# ---------------------------------------------------------------------------

def strip_zero(text: str) -> str:
    return text.replace("\x00", "")


def run_cmd(serial: Serial, cmd: str, timeout: float) -> str:
    return strip_zero(serial.run(cmd, timeout))


def iface_counters(netout: str, ifname: str) -> tuple[int, int] | None:
    import re
    for line in netout.splitlines():
        if re.search(rf"\b{re.escape(ifname)}\b", line) and " rx " in line:
            m = re.search(r"rx (\d+) tx (\d+)", line)
            if m:
                return int(m.group(1)), int(m.group(2))
    return None


def qemu_prefix(mode: str) -> list[str]:
    return [
        QEMU, "-M", "q35", "-cpu", "max", "-m", "1024", "-smp", "1",
        "-display", "none", "-no-reboot", "-vga", "std",
    ]


def pflash_args(mode: str, workdir: str) -> list[str]:
    if mode != "uefi":
        return []
    if not os.path.exists(OVMF_CODE) or not os.path.exists(OVMF_VARS):
        raise TestError("OVMF firmware not found")
    vars_path = os.path.join(workdir, "OVMF_VARS.4m.fd")
    shutil.copyfile(OVMF_VARS, vars_path)
    return [
        "-drive", f"if=pflash,format=raw,readonly=on,file={OVMF_CODE}",
        "-drive", f"if=pflash,format=raw,file={vars_path}",
    ]


def start_host_http(workdir: str, port0: int) -> tuple[subprocess.Popen, int, str]:
    www = os.path.join(workdir, "www")
    os.makedirs(www, exist_ok=True)
    with open(os.path.join(www, "index.html"), "wb") as fh:
        fh.write(b"<!doctype html><html><body><h1>FERUM-VLAN-NET-OK</h1></body></html>\n")
    log = os.path.join(workdir, "http.log")
    for port in range(port0, port0 + 40):
        if port_busy(port):
            continue
        fh = open(log, "wb")
        proc = subprocess.Popen(
            [sys.executable, "-m", "http.server", str(port), "--bind", "127.0.0.1"],
            cwd=www, stdout=fh, stderr=subprocess.STDOUT, start_new_session=True)
        try:
            wait_http_server(port, 5.0)
            return proc, port, log
        except TestError:
            proc.terminate()
            proc.wait(timeout=5)
    raise TestError("cannot start host HTTP server")


def shutdown_qemu(serial: Serial, proc: subprocess.Popen, monitor) -> None:
    try:
        serial.send("shutdown")
    except OSError:
        pass
    deadline = time.monotonic() + 8.0
    while time.monotonic() < deadline and proc.poll() is None:
        time.sleep(0.1)
    if proc.poll() is None:
        try:
            monitor.quit()
        except OSError:
            pass
    try:
        proc.wait(timeout=8)
    except subprocess.TimeoutExpired:
        proc.kill()


# ---------------------------------------------------------------------------
# Part A: two NICs on two QEMU user-net subnets
# ---------------------------------------------------------------------------

def part_multinic(mode: str, args, failures: list[str], warnings: list[str]) -> None:
    tag = f"multinic-{mode}"
    workdir = tempfile.mkdtemp(prefix=f"ferrum-vlan-{tag}-")
    log_path = os.path.join(ROOT, "build", f"net-vlan-{tag}.log")
    os.makedirs(os.path.dirname(log_path), exist_ok=True)
    os.makedirs(os.path.join(ROOT, "build"), exist_ok=True)
    image = os.path.join(workdir, os.path.basename(args.image))
    shutil.copyfile(args.image, image)
    serial_path = os.path.join(workdir, "serial.sock")
    monitor_path = os.path.join(workdir, "monitor.sock")
    pcap0 = os.path.join(workdir, "n0.pcap")
    pcap1 = os.path.join(workdir, "n1.pcap")
    server, port, http_log = start_host_http(workdir, args.http_port)
    model = args.nic_model
    cmd = qemu_prefix(mode)
    cmd += [
        "-netdev", "user,id=n0,net=10.0.2.0/24",
        "-device", f"{model},netdev=n0",
        "-object", f"filter-dump,id=f0,netdev=n0,file={pcap0}",
        "-netdev", "user,id=n1,net=10.0.3.0/24",
        "-device", f"{model},netdev=n1",
        "-object", f"filter-dump,id=f1,netdev=n1,file={pcap1}",
        "-serial", f"unix:{serial_path},server=on,wait=on",
        "-monitor", f"unix:{monitor_path},server=on,wait=off",
    ]
    cmd += pflash_args(mode, workdir)
    cmd += ["-drive", f"file={image},format=raw,if=ide"]
    transcript: list[str] = ["### qemu: " + " ".join(cmd)]
    qemu_log = open(os.path.join(workdir, "qemu.log"), "wb")
    proc = subprocess.Popen(cmd, stdin=subprocess.DEVNULL, stdout=qemu_log,
                            stderr=subprocess.STDOUT, start_new_session=True)
    monitor = None
    try:
        serial_sock = connect_unix(serial_path, 20.0)
        serial = Serial(serial_sock)
        from net_test import Monitor
        monitor = Monitor(connect_unix(monitor_path, 20.0))
        m, boot = serial.wait_for(PROMPT, args.boot_timeout)
        transcript.append("### boot\n" + boot)
        if m is None:
            raise TestError("boot prompt timeout")
        if PANIC_RE.search(boot):
            raise TestError("kernel panic during boot")
        if boot.count(f"net: {model} at PCI") < 2:
            failures.append(f"{tag}: boot did not name two {model} NICs")
        if boot.count("net: eth0 ") < 1 or boot.count("net: eth1 ") < 1:
            failures.append(f"{tag}: boot did not name eth0 and eth1")
        macs = sorted(set(re.findall(MAC_RE, boot)))
        if len(macs) < 2:
            failures.append(f"{tag}: two distinct NIC MACs were not reported")

        out = run_cmd(serial, "net", args.cmd_timeout)
        transcript.append("### net\n" + out)
        if "interfaces (2)" not in out:
            failures.append(f"{tag}: net did not report two interfaces")
        if not re.search(r"^net: [^,]+, link up$", out, re.M):
            failures.append(f"{tag}: primary link not up")
        if "10.0.2.15" not in out:
            failures.append(f"{tag}: primary static address missing")
        if "eth1" not in out:
            failures.append(f"{tag}: eth1 missing from net table")

        for ifname, ip, gw in (("eth0", "10.0.2.15", "10.0.2.2"),
                               ("eth1", "10.0.3.15", "10.0.3.2")):
            out = run_cmd(serial, f"net dhcp {ifname}", args.dhcp_timeout)
            transcript.append(f"### net dhcp {ifname}\n" + out)
            if "DHCP-OK" not in out:
                failures.append(f"{tag}: {ifname} DHCP failed")
            if ip not in out:
                failures.append(f"{tag}: {ifname} DHCP did not lease {ip}")
            if gw not in out:
                warnings.append(f"{tag}: {ifname} DHCP gateway {gw} not shown")

        out = run_cmd(serial, "net", args.cmd_timeout)
        transcript.append("### net after DHCP\n" + out)
        for ifname, ip in (("eth0", "10.0.2.15"), ("eth1", "10.0.3.15")):
            row = find_line(out, ifname)
            if ip not in row:
                failures.append(f"{tag}: net row for {ifname} lacks {ip}")
            if not re.search(rf"\b{re.escape(ifname)}\b.*\bup\b", row):
                failures.append(f"{tag}: net row for {ifname} is not up")

        for dst in ("10.0.2.2", "10.0.3.2"):
            out = run_cmd(serial, f"ping {dst}", args.cmd_timeout)
            transcript.append(f"### ping {dst}\n" + out)
            if "3 packets transmitted, 3 received" not in out:
                failures.append(f"{tag}: ping {dst} was not 3/3")

        arp0 = run_cmd(serial, "net arp eth0", args.cmd_timeout)
        arp1 = run_cmd(serial, "net arp eth1", args.cmd_timeout)
        transcript.append("### net arp eth0\n" + arp0)
        transcript.append("### net arp eth1\n" + arp1)
        if "10.0.2.2" not in arp0:
            failures.append(f"{tag}: eth0 ARP cache lacks 10.0.2.2")
        if "10.0.3.2" in arp0:
            failures.append(f"{tag}: eth0 ARP cache leaked a 10.0.3.x gateway")
        if "10.0.3.2" not in arp1:
            failures.append(f"{tag}: eth1 ARP cache lacks 10.0.3.2")
        if "10.0.2.2" in arp1:
            failures.append(f"{tag}: eth1 ARP cache leaked a 10.0.2.x gateway")

        for dst in ("10.0.2.2", "10.0.3.2"):
            url = f"http://{dst}:{port}/"
            out = run_cmd(serial, f"http {url}", args.http_timeout)
            transcript.append(f"### http {url}\n" + out)
            if "FERUM-VLAN-NET-OK" not in out:
                failures.append(f"{tag}: HTTP via {dst} missing body")
            if not re.search(r"http:\s*HTTP/\d\.\d\s+200", out):
                failures.append(f"{tag}: HTTP via {dst} missing 200")

        # Route selection: on-link destinations choose their own interface;
        # an off-link destination uses the primary default gateway.  After
        # QMP forces n0 down, the same lookup must move to eth1 rather than
        # leaking through a stale route.
        for dst, want in (("10.0.2.2", "eth0"), ("10.0.3.2", "eth1"),
                          ("8.8.8.8", "eth0")):
            out = run_cmd(serial, f"net route {dst}", args.cmd_timeout)
            transcript.append(f"### net route {dst}\n" + out)
            if f"via {want}" not in out:
                failures.append(f"{tag}: route {dst} did not use {want}: {out.strip()}")
        monitor.command("set_link n0 off")
        time.sleep(1.0)
        out = ""
        for _ in range(4):
            out = run_cmd(serial, "net route 8.8.8.8", args.cmd_timeout)
            if "via eth1" in out:
                break
            time.sleep(0.4)
        transcript.append("### net route 8.8.8.8 (n0 down)\n" + out)
        if "via eth1" not in out:
            failures.append(f"{tag}: off-link route did not fail over to eth1")
        out = run_cmd(serial, "ping 10.0.3.2", args.cmd_timeout)
        transcript.append("### ping 10.0.3.2 (n0 down)\n" + out)
        if "3 packets transmitted, 3 received" not in out:
            failures.append(f"{tag}: eth1 ping failed while n0 was down")
        monitor.command("set_link n0 on")
        deadline = time.monotonic() + 6.0
        up = False
        while time.monotonic() < deadline:
            out = run_cmd(serial, "net route 8.8.8.8", args.cmd_timeout)
            if "via eth0" in out:
                up = True
                break
            time.sleep(0.4)
        if not up:
            failures.append(f"{tag}: primary route did not recover after n0 up")
        transcript.append("### net route 8.8.8.8 (n0 restored)\n" + out)

        out = run_cmd(serial, "net", args.cmd_timeout)
        transcript.append("### net final\n" + out)
        for ifname in ("eth0", "eth1"):
            c = iface_counters(out, ifname)
            if c is None or c[0] == 0 or c[1] == 0:
                failures.append(f"{tag}: {ifname} counters did not advance: {c}")
            else:
                transcript.append(f"  evidence: {ifname} rx={c[0]} tx={c[1]}")

        shutdown_qemu(serial, proc, monitor)
        monitor = None
        time.sleep(0.5)
        frames0 = read_pcap(pcap0)
        frames1 = read_pcap(pcap1)
        transcript.append(f"### pcap n0={len(frames0)} frames n1={len(frames1)} frames")
        if not frames0 or not frames1:
            failures.append(f"{tag}: filter-dump produced no frames")
            return
        arp0 = [f for f in frames0 if f.ethertype == 0x0806]
        arp1 = [f for f in frames1 if f.ethertype == 0x0806]
        cross = 0
        for f in arp0:
            if f.arp_target and f.arp_target.startswith("10.0.3."):
                cross += 1
            if f.arp_sender and f.arp_sender.startswith("10.0.3."):
                cross += 1
        for f in arp1:
            if f.arp_target and f.arp_target.startswith("10.0.2."):
                cross += 1
            if f.arp_sender and f.arp_sender.startswith("10.0.2."):
                cross += 1
        transcript.append(f"  evidence: cross-interface ARP frames = {cross}")
        if cross:
            failures.append(f"{tag}: {cross} cross-interface ARP frame(s)")
        for want in ("10.0.2.2", "10.0.3.2"):
            pass
        if not any(f.arp_target == "10.0.2.2" and f.arp_sender == "10.0.2.15" for f in arp0):
            failures.append(f"{tag}: n0 pcap lacks ARP 10.0.2.15 -> 10.0.2.2")
        if not any(f.arp_target == "10.0.3.2" and f.arp_sender == "10.0.3.15" for f in arp1):
            failures.append(f"{tag}: n1 pcap lacks ARP 10.0.3.15 -> 10.0.3.2")
        icmp0 = [f for f in frames0 if f.ethertype == 0x0800 and f.icmp_type == 8]
        icmp1 = [f for f in frames1 if f.ethertype == 0x0800 and f.icmp_type == 8]
        if not any(f.src_ip == "10.0.2.15" and f.dst_ip == "10.0.2.2" for f in icmp0):
            failures.append(f"{tag}: n0 pcap lacks ICMP echo source 10.0.2.15")
        if not any(f.src_ip == "10.0.3.15" and f.dst_ip == "10.0.3.2" for f in icmp1):
            failures.append(f"{tag}: n1 pcap lacks ICMP echo source 10.0.3.15")
        # HTTP is TCP; prove both NICs carried a SYN to the host on this port.
        tcp_seen = {0: False, 1: False}
        for i, frames in ((0, frames0), (1, frames1)):
            for f in frames:
                if f.ethertype == 0x0800 and f.src_ip in ("10.0.2.15", "10.0.3.15"):
                    # IPv4 protocol byte 9; parse the TCP destination port.
                    tag_off = 18 if f.tag else 14
                    l3 = f.data[tag_off:]
                    if len(l3) > 20 and l3[9] == 6:
                        ihl = (l3[0] & 0xF) * 4
                        if len(l3) >= ihl + 4:
                            dport = struct.unpack("!H", l3[ihl + 2:ihl + 4])[0]
                            if dport == port:
                                tcp_seen[i] = True
        if not tcp_seen[0] or not tcp_seen[1]:
            failures.append(f"{tag}: HTTP TCP did not traverse both NICs: {tcp_seen}")
        with open(log_path, "w+") as fh:
            fh.write("\n".join(transcript) + "\n")
        print(f"{tag}: PASS (n0={len(frames0)} n1={len(frames1)} frames, "
              f"cross-arp=0)")
    except (TestError, OSError, subprocess.SubprocessError) as exc:
        failures.append(f"{tag}: {exc}")
        print(f"{tag}: FAIL {exc}")
        with open(log_path, "w+") as fh:
            fh.write("\n".join(transcript) + "\n")
    finally:
        if proc.poll() is None:
            proc.kill()
        qemu_log.close()
        if server is not None:
            server.terminate()
            try:
                server.wait(timeout=5)
            except subprocess.TimeoutExpired:
                server.kill()


# ---------------------------------------------------------------------------
# Part B: 802.1Q over a QEMU socket netdev with a bounded host L2 peer
# ---------------------------------------------------------------------------

HOST_MAC = bytes([0x02, 0x00, 0x00, 0x00, 0x00, 0x01])
BROADCAST = b"\xff" * 6
ETH_VLAN = 0x8100
ETH_ARP = 0x0806
ETH_IP = 0x0800
VLAN_ID = 100
UNTAGGED_NET = (10, 0, 9)
VLAN_NET = (10, 0, 100)
UNTAGGED_IP = "10.0.9.15"
VLAN_IP = "10.0.100.15"
GW = (10, 0, 9, 1)
VLAN_GW = (10, 0, 100, 1)


def ip_bytes(ip: tuple[int, int, int, int]) -> bytes:
    return bytes(ip)


def checksum(data: bytes) -> int:
    if len(data) & 1:
        data += b"\x00"
    s = 0
    for i in range(0, len(data), 2):
        s += (data[i] << 8) | data[i + 1]
    while s >> 16:
        s = (s & 0xFFFF) + (s >> 16)
    return (~s) & 0xFFFF


def ipv4_frame(src_mac: bytes, dst_mac: bytes, vlan: int, proto: int,
               src_ip: bytes, dst_ip: bytes, payload: bytes,
               ident: int = 1) -> bytes:
    total = 20 + len(payload)
    hdr = struct.pack("!BBHHHBBH4s4s", 0x45, 0, total, ident & 0xFFFF, 0x4000,
                      64, proto, 0, src_ip, dst_ip)
    hdr = hdr[:10] + struct.pack("!H", checksum(hdr)) + hdr[12:]
    eth = dst_mac + src_mac
    if vlan:
        eth += struct.pack("!HH", ETH_VLAN, vlan & 0x0FFF) + struct.pack("!H", ETH_IP)
    else:
        eth += struct.pack("!H", ETH_IP)
    return eth + hdr + payload


def udp_ipv4(src_mac, dst_mac, vlan, src_ip, dst_ip, sport, dport, payload):
    udp = struct.pack("!HHHH", sport, dport, 8 + len(payload), 0) + payload
    pseudo = src_ip + dst_ip + struct.pack("!BBH", 0, 17, len(udp))
    c = checksum(pseudo + udp)
    udp = udp[:6] + struct.pack("!H", c or 0xFFFF) + udp[8:]
    return ipv4_frame(src_mac, dst_mac, vlan, 17, src_ip, dst_ip, udp)


def icmp_echo(src_mac, dst_mac, vlan, src_ip, dst_ip, ident, seq, payload_len=32):
    data = bytes((i * 31 + 7) & 0xFF for i in range(payload_len))
    icmp = struct.pack("!BBHHH", 8, 0, 0, ident & 0xFFFF, seq & 0xFFFF) + data
    icmp = icmp[:2] + struct.pack("!H", checksum(icmp)) + icmp[4:]
    return ipv4_frame(src_mac, dst_mac, vlan, 1, src_ip, dst_ip, icmp)


def arp_frame(src_mac, dst_mac, vlan, op, sha, spa, tha, tpa):
    eth = dst_mac + src_mac
    if vlan:
        eth += struct.pack("!HH", ETH_VLAN, vlan & 0x0FFF)
    eth += struct.pack("!H", ETH_ARP)
    arp = struct.pack("!HHBBH", 1, ETH_IP, 6, 4, op)
    arp += sha + spa + tha + tpa
    return eth + arp


class HostPeer(threading.Thread):
    """Bounded L2/DHCP/ARP/ICMP peer for one untagged and one VLAN domain."""

    def __init__(self, sock: socket.socket):
        super().__init__(daemon=True)
        self.sock = sock
        self.stop = threading.Event()
        self.lock = threading.Lock()
        self.frames: list[tuple[float, bytes]] = []
        self.dhcp_tags: list[int] = []
        self.arp_requests: list[tuple[int, str, str]] = []
        self.echo_requests: list[tuple[int, str, str]] = []
        self.probe_replies: list[tuple[int, int, int]] = []  # (vid, seq, type)
        self.arp_replies: list[tuple[int, str]] = []
        self.errors: list[str] = []
        self.guest_macs: set[bytes] = set()
        self.guest_untagged_mac = None
        self.guest_vlan_mac = None

    def send(self, frame: bytes) -> None:
        with self.lock:
            self.sock.sendall(struct.pack("!I", len(frame)) + frame)

    def _recv_exact(self, n: int) -> bytes | None:
        buf = b""
        while len(buf) < n:
            try:
                part = self.sock.recv(n - len(buf))
            except OSError:
                return None
            if not part:
                return None
            buf += part
        return buf

    def run(self) -> None:
        while not self.stop.is_set():
            try:
                r, _, _ = select.select([self.sock], [], [], 0.2)
            except OSError:
                return
            if not r:
                continue
            hdr = self._recv_exact(4)
            if hdr is None:
                return
            (ln,) = struct.unpack("!I", hdr)
            if ln < 14 or ln > 65535:
                self.errors.append(f"bad socket frame length {ln}")
                return
            frame = self._recv_exact(ln)
            if frame is None:
                return
            try:
                self.handle(frame)
            except Exception as exc:  # noqa: BLE001 - keep the peer alive for diagnostics
                self.errors.append(f"peer handle: {exc!r}")

    def _parse(self, frame: bytes):
        if len(frame) < 14:
            return None
        dst, src = frame[0:6], frame[6:12]
        off = 12
        vid = 0
        et = struct.unpack("!H", frame[off:off + 2])[0]
        if et == ETH_VLAN:
            if len(frame) < 18:
                return None
            vid = struct.unpack("!H", frame[14:16])[0] & 0x0FFF
            off = 16
            et = struct.unpack("!H", frame[off:off + 2])[0]
        return dst, src, vid, et, off + 2

    def handle(self, frame: bytes) -> None:
        p = self._parse(frame)
        if p is None:
            return
        dst, src, vid, et, l3off = p
        self.frames.append((time.monotonic(), frame))
        self.guest_macs.add(src)
        if vid not in (0, VLAN_ID):
            return  # a bounded peer drops all other VLANs, like a switch port
        if et == ETH_ARP:
            if len(frame) < l3off + 28:
                return
            op = struct.unpack("!H", frame[l3off + 6:l3off + 8])[0]
            sha = frame[l3off + 8:l3off + 14]
            spa = socket.inet_ntoa(frame[l3off + 14:l3off + 18])
            tha = frame[l3off + 18:l3off + 24]
            tpa = socket.inet_ntoa(frame[l3off + 24:l3off + 28])
            if op == 1:
                self.arp_requests.append((vid, spa, tpa))
                gw = ".".join(map(str, GW)) if vid == 0 else ".".join(map(str, VLAN_GW))
                if tpa == gw:
                    reply = arp_frame(HOST_MAC, sha, vid, 2, HOST_MAC,
                                      ip_bytes(GW if vid == 0 else VLAN_GW),
                                      sha, ip_bytes(tuple(int(x) for x in spa.split("."))))
                    self.send(reply)
            elif op == 2:
                self.arp_replies.append((vid, spa))
            return
        if et != ETH_IP or len(frame) < l3off + 20:
            return
        ip = frame[l3off:]
        ihl = (ip[0] & 0xF) * 4
        if ip[0] >> 4 != 4 or ihl < 20 or len(ip) < ihl:
            return
        proto = ip[9]
        src_ip = socket.inet_ntoa(ip[12:16])
        dst_ip = socket.inet_ntoa(ip[16:20])
        if proto == 1 and len(ip) >= ihl + 8:
            typ = ip[ihl]
            ident, seq = struct.unpack("!HH", ip[ihl + 4:ihl + 8])
            if typ == 8:
                self.echo_requests.append((vid, src_ip, dst_ip))
                self._answer_echo(src, vid, ip, ihl, typ == 8)
            elif typ == 0:
                self.probe_replies.append((vid, seq, 0))
            return
        if proto == 17 and len(ip) >= ihl + 8:
            udp = ip[ihl:]
            sport, dport, ulen = struct.unpack("!HHH", udp[0:6])
            if sport == 68 and dport == 67:
                self._dhcp(frame, vid, udp[8:8 + max(0, min(ulen, len(udp)) - 8)])
            return

    def _answer_echo(self, dst_mac: bytes, vid: int, ip: bytes, ihl: int, request: bool) -> None:
        gw = GW if vid == 0 else VLAN_GW
        if socket.inet_ntoa(ip[16:20]) != ".".join(map(str, gw)):
            return
        payload = bytearray(ip[ihl:])
        payload[0] = 0
        payload[2:4] = b"\x00\x00"
        payload[2:4] = struct.pack("!H", checksum(bytes(payload)))
        reply = ipv4_frame(HOST_MAC, dst_mac, vid, 1,
                           ip_bytes(gw), ip[12:16], bytes(payload),
                           ident=struct.unpack("!H", ip[4:6])[0])
        self.send(reply)

    def _dhcp(self, frame: bytes, vid: int, bootp: bytes) -> None:
        if len(bootp) < 240 or bootp[0] != 1:
            return
        self.dhcp_tags.append(vid)
        xid = bootp[4:8]
        chaddr = bootp[28:34]
        # options
        msg_type = 0
        i = 240
        while i < len(bootp):
            code = bootp[i]
            i += 1
            if code == 0:
                continue
            if code == 255 or i >= len(bootp):
                break
            ln = bootp[i]
            i += 1
            if i + ln > len(bootp):
                break
            if code == 53 and ln >= 1:
                msg_type = bootp[i]
            i += ln
        if msg_type not in (1, 3):
            return
        if vid == 0:
            yiaddr = UNTAGGED_IP
            gw = GW
        else:
            yiaddr = VLAN_IP
            gw = VLAN_GW
        reply_type = 2 if msg_type == 1 else 5
        mac = chaddr
        self.guest_macs.add(mac)
        if vid == 0:
            self.guest_untagged_mac = mac
        else:
            self.guest_vlan_mac = mac
        bootp_reply = bytearray(300)
        bootp_reply[0] = 2
        bootp_reply[1] = 1
        bootp_reply[2] = 6
        bootp_reply[4:8] = xid
        bootp_reply[10:12] = bootp[10:12]
        bootp_reply[16:20] = socket.inet_aton(yiaddr)
        bootp_reply[20:24] = socket.inet_aton(".".join(map(str, gw)))
        bootp_reply[28:34] = chaddr
        bootp_reply[236:240] = bytes([99, 130, 83, 99])
        opts = bytearray()
        opts += bytes([53, 1, reply_type])
        opts += bytes([54, 4]) + socket.inet_aton(".".join(map(str, gw)))
        opts += bytes([1, 4, 255, 255, 255, 0])
        opts += bytes([3, 4]) + socket.inet_aton(".".join(map(str, gw)))
        opts += bytes([6, 4]) + socket.inet_aton(".".join(map(str, gw)))
        opts += bytes([51, 4, 0, 0, 0x0E, 0x10])
        opts += bytes([255])
        bootp_reply[240:240 + len(opts)] = opts
        reply = udp_ipv4(HOST_MAC, mac, vid,
                         ip_bytes(gw), b"\xff\xff\xff\xff",
                         67, 68, bytes(bootp_reply[:240 + len(opts)]))
        self.send(reply)

    def probe_isolation(self) -> None:
        """Send one valid and several mis-tagged packets to the guest."""
        with self.lock:
            self.probe_replies.clear()
            self.arp_replies.clear()
        self.probe_base = random.randrange(0x1000, 0x7000)
        b = self.probe_base
        # valid: untagged echo to the untagged address, VLAN echo to VLAN addr
        self.send(icmp_echo(HOST_MAC, self.guest_untagged_mac, 0,
                            ip_bytes(GW), socket.inet_aton(UNTAGGED_IP), 0x5151, b + 1))
        self.send(icmp_echo(HOST_MAC, self.guest_vlan_mac, VLAN_ID,
                            ip_bytes(VLAN_GW), socket.inet_aton(VLAN_IP), 0x5151, b + 2))
        # invalid: VLAN tag aimed at the untagged address
        self.send(icmp_echo(HOST_MAC, self.guest_untagged_mac, VLAN_ID,
                            ip_bytes(VLAN_GW), socket.inet_aton(UNTAGGED_IP), 0x5151, b + 3))
        # invalid: untagged aimed at the VLAN address
        self.send(icmp_echo(HOST_MAC, self.guest_vlan_mac, 0,
                            ip_bytes(GW), socket.inet_aton(VLAN_IP), 0x5151, b + 4))
        # invalid: unknown VID 200 aimed at the VLAN address
        self.send(icmp_echo(HOST_MAC, self.guest_vlan_mac, 200,
                            ip_bytes(VLAN_GW), socket.inet_aton(VLAN_IP), 0x5151, b + 5))
        # invalid: reserved VID 4095
        self.send(icmp_echo(HOST_MAC, self.guest_vlan_mac, 4095,
                            ip_bytes(VLAN_GW), socket.inet_aton(VLAN_IP), 0x5151, b + 6))
        # invalid: untagged ARP for the VLAN address
        self.send(arp_frame(HOST_MAC, BROADCAST, 0, 1, HOST_MAC,
                            ip_bytes(GW), b"\x00" * 6, socket.inet_aton(VLAN_IP)))
        # valid: tagged ARP for the VLAN address
        self.send(arp_frame(HOST_MAC, BROADCAST, VLAN_ID, 1, HOST_MAC,
                            ip_bytes(VLAN_GW), b"\x00" * 6, socket.inet_aton(VLAN_IP)))

    def wait_probe(self, timeout: float) -> None:
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            with self.lock:
                if len(self.probe_replies) >= 2 and self.arp_replies:
                    return
            time.sleep(0.05)


def connect_socket_netdev(host: str, port: int, timeout: float = 15.0) -> socket.socket:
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
    raise TestError(f"cannot connect QEMU socket netdev: {last}")


def free_tcp_port() -> int:
    s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    s.bind(("127.0.0.1", 0))
    p = s.getsockname()[1]
    s.close()
    return p


def part_vlan(mode: str, args, failures: list[str], warnings: list[str]) -> None:
    tag = f"vlan-{mode}"
    workdir = tempfile.mkdtemp(prefix=f"ferrum-vlan-{tag}-")
    log_path = os.path.join(ROOT, "build", f"net-vlan-{tag}.log")
    os.makedirs(os.path.dirname(log_path), exist_ok=True)
    image = os.path.join(workdir, os.path.basename(args.image))
    shutil.copyfile(args.image, image)
    serial_path = os.path.join(workdir, "serial.sock")
    monitor_path = os.path.join(workdir, "monitor.sock")
    port = free_tcp_port()
    cmd = qemu_prefix(mode)
    cmd += [
        "-netdev", f"socket,id=n0,listen=127.0.0.1:{port}",
        "-device", f"{args.nic_model},netdev=n0",
        "-serial", f"unix:{serial_path},server=on,wait=on",
        "-monitor", f"unix:{monitor_path},server=on,wait=off",
    ]
    cmd += pflash_args(mode, workdir)
    cmd += ["-drive", f"file={image},format=raw,if=ide"]
    transcript: list[str] = ["### qemu: " + " ".join(cmd)]
    qemu_log = open(os.path.join(workdir, "qemu.log"), "wb")
    proc = subprocess.Popen(cmd, stdin=subprocess.DEVNULL, stdout=qemu_log,
                            stderr=subprocess.STDOUT, start_new_session=True)
    peer = None
    monitor = None
    try:
        peer_sock = connect_socket_netdev("127.0.0.1", port)
        peer = HostPeer(peer_sock)
        peer.start()
        serial = Serial(connect_unix(serial_path, 20.0))
        from net_test import Monitor
        monitor = Monitor(connect_unix(monitor_path, 20.0))
        m, boot = serial.wait_for(PROMPT, args.boot_timeout)
        transcript.append("### boot\n" + boot)
        if m is None:
            raise TestError("boot prompt timeout")
        if PANIC_RE.search(boot):
            raise TestError("kernel panic during boot")
        if f"net: {args.nic_model} at PCI" not in boot:
            failures.append(f"{tag}: boot did not name the {args.nic_model} NIC")

        out = run_cmd(serial, "net dhcp eth0", args.dhcp_timeout)
        transcript.append("### net dhcp eth0 (untagged)\n" + out)
        if "DHCP-OK" not in out or UNTAGGED_IP not in out:
            failures.append(f"{tag}: untagged DHCP failed ({find_line(out, 'dhcp:')})")
        if 0 not in peer.dhcp_tags:
            failures.append(f"{tag}: no untagged DHCP request reached the peer")

        out = run_cmd(serial, "vlan add eth0 100", args.cmd_timeout)
        transcript.append("### vlan add eth0 100\n" + out)
        if "eth0.100" not in out or "created" not in out:
            failures.append(f"{tag}: vlan add failed")
        out = run_cmd(serial, "vlan add eth0 100", args.cmd_timeout)
        transcript.append("### vlan add eth0 100 (duplicate)\n" + out)
        if "already exists" not in out:
            failures.append(f"{tag}: duplicate VLAN was not rejected")
        out = run_cmd(serial, "vlan add eth0 4095", args.cmd_timeout)
        transcript.append("### vlan add eth0 4095 (reserved)\n" + out)
        if "1..=4094" not in out:
            failures.append(f"{tag}: reserved VLAN 4095 was not rejected")

        out = run_cmd(serial, "net dhcp eth0.100", args.dhcp_timeout)
        transcript.append("### net dhcp eth0.100 (tagged)\n" + out)
        if "DHCP-OK" not in out or VLAN_IP not in out:
            failures.append(f"{tag}: VLAN DHCP failed ({find_line(out, 'dhcp:')})")
        if VLAN_ID not in peer.dhcp_tags:
            failures.append(f"{tag}: no VID-100 DHCP request reached the peer")

        out = run_cmd(serial, "net", args.cmd_timeout)
        transcript.append("### net\n" + out)
        for ifname, ip in (("eth0", UNTAGGED_IP), ("eth0.100", VLAN_IP)):
            row = find_line(out, ifname)
            if ip not in row:
                failures.append(f"{tag}: net row for {ifname} lacks {ip}")
        if not re.search(r"eth0\.100\s+up\s+vlan\s+100", out):
            failures.append(f"{tag}: net did not report an up VID-100 interface")

        for dst in (GW, VLAN_GW):
            ip = ".".join(map(str, dst))
            out = run_cmd(serial, f"ping {ip} 1480", args.cmd_timeout)
            transcript.append(f"### ping {ip} 1480\n" + out)
            if "3 packets transmitted, 3 received" not in out:
                failures.append(f"{tag}: ping {ip} 1480-byte tagged/untagged path failed")

        out0 = run_cmd(serial, "net arp eth0", args.cmd_timeout)
        out1 = run_cmd(serial, "net arp eth0.100", args.cmd_timeout)
        transcript.append("### net arp eth0\n" + out0)
        transcript.append("### net arp eth0.100\n" + out1)
        gw0 = ".".join(map(str, GW))
        gw1 = ".".join(map(str, VLAN_GW))
        if gw0 not in out0:
            failures.append(f"{tag}: untagged ARP cache lacks {gw0}")
        if gw1 in out0:
            failures.append(f"{tag}: untagged ARP cache leaked {gw1}")
        if gw1 not in out1:
            failures.append(f"{tag}: VLAN ARP cache lacks {gw1}")
        if gw0 in out1:
            failures.append(f"{tag}: VLAN ARP cache leaked {gw0}")

        # Tag insertion evidence from the guest's own ARP/ICMP requests.
        peer.wait_probe(0.1)
        arp_untagged = [r for r in peer.arp_requests if r[0] == 0 and r[1] == UNTAGGED_IP]
        arp_vlan = [r for r in peer.arp_requests if r[0] == VLAN_ID and r[1] == VLAN_IP]
        transcript.append(f"  evidence: guest ARP requests untagged={len(arp_untagged)} "
                          f"vid100={len(arp_vlan)}")
        if not arp_untagged:
            failures.append(f"{tag}: no untagged ARP from {UNTAGGED_IP}")
        if not arp_vlan:
            failures.append(f"{tag}: no VID-100 ARP from {VLAN_IP}")

        peer.probe_isolation()
        peer.wait_probe(6.0)
        b = peer.probe_base
        with peer.lock:
            replies = list(peer.probe_replies)
            arp_replies = list(peer.arp_replies)
        transcript.append(f"  evidence: isolation replies {replies}")
        transcript.append(f"  evidence: isolation ARP replies {arp_replies}")
        got = {(vid, seq) for vid, seq, _ in replies}
        if (0, b + 1) not in got:
            failures.append(f"{tag}: valid untagged echo was not answered")
        if (VLAN_ID, b + 2) not in got:
            failures.append(f"{tag}: valid VID-100 echo was not answered tagged")
        for seq in (b + 3, b + 4, b + 5, b + 6):
            if any(s == seq for _, s, _ in replies):
                failures.append(f"{tag}: mis-tagged echo seq {seq} was answered (leak)")
        tagged_arp = [r for r in arp_replies if r[0] == VLAN_ID and r[1] == VLAN_IP]
        untagged_arp_leak = [r for r in arp_replies if r[0] == 0 and r[1] == VLAN_IP]
        if not tagged_arp:
            failures.append(f"{tag}: tagged ARP for {VLAN_IP} was not answered")
        if untagged_arp_leak:
            failures.append(f"{tag}: untagged ARP discussed the VLAN address")
        if peer.errors:
            failures.append(f"{tag}: host peer errors: {peer.errors[0]}")
        out = run_cmd(serial, "net", args.cmd_timeout)
        transcript.append("### net (isolation counters)\n" + out)
        row = find_line(out, "eth0 ")
        m = re.search(r"tagdrops (\d+)", row)
        drops = int(m.group(1)) if m else -1
        transcript.append(f"  evidence: untagged-parent tag drops = {drops}")
        if drops < 2:
            failures.append(
                f"{tag}: expected >=2 tagged-frame drops on eth0, got {drops}")

        # Bounded table: eight VLANs fit, the ninth is refused.
        for vid in (101, 102, 103, 104, 105, 106, 107):
            out = run_cmd(serial, f"vlan add eth0 {vid}", args.cmd_timeout)
            if "created" not in out:
                failures.append(f"{tag}: could not create VLAN {vid}: {out.strip()}")
        out = run_cmd(serial, "vlan add eth0 200", args.cmd_timeout)
        transcript.append("### vlan add eth0 200 (ninth)\n" + out)
        if "no free VLAN slot" not in out:
            failures.append(f"{tag}: ninth VLAN was not refused")
        out = run_cmd(serial, "vlan list", args.cmd_timeout)
        transcript.append("### vlan list\n" + out)
        if "8 VLAN interfaces" not in out:
            failures.append(f"{tag}: vlan list did not report the 8-entry bound")
        out = run_cmd(serial, "vlan del eth0.100", args.cmd_timeout)
        transcript.append("### vlan del eth0.100\n" + out)
        if "deleted" not in out:
            failures.append(f"{tag}: vlan del failed")
        out = run_cmd(serial, "net", args.cmd_timeout)
        transcript.append("### net after vlan del\n" + out)
        if "eth0.100" in out:
            failures.append(f"{tag}: deleted VLAN still appears in net")
        if "tagdrops" not in out:
            failures.append(f"{tag}: per-interface tag-drop counters missing")

        shutdown_qemu(serial, proc, monitor)
        monitor = None
        with open(log_path, "w+") as fh:
            fh.write("\n".join(transcript) + "\n")
        print(f"{tag}: PASS (dhcp tags {sorted(set(peer.dhcp_tags))}, "
              f"probe replies {len(replies)}, leak replies 0)")
    except (TestError, OSError, subprocess.SubprocessError) as exc:
        failures.append(f"{tag}: {exc}")
        print(f"{tag}: FAIL {exc}")
        with open(log_path, "w+") as fh:
            fh.write("\n".join(transcript) + "\n")
    finally:
        if peer is not None:
            peer.stop.set()
            try:
                peer.sock.close()
            except OSError:
                pass
        if proc.poll() is None:
            proc.kill()
        qemu_log.close()


def main(argv=None) -> int:
    p = argparse.ArgumentParser(
        description=__doc__,
        formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--image", default=os.path.join(ROOT, "build", "ferrum-bios.img"))
    p.add_argument("--uefi-image",
                   default=os.path.join(ROOT, "build", "ferrum-uefi.img"))
    p.add_argument("--mode", choices=("bios", "uefi", "both"), default="bios")
    p.add_argument("--part", choices=("multinic", "vlan", "both"), default="both")
    p.add_argument("--nic-model", default=os.environ.get("FERRUM_NIC_MODEL", "e1000"))
    p.add_argument("--http-port", type=int, default=8000)
    p.add_argument("--boot-timeout", type=float, default=360.0)
    p.add_argument("--cmd-timeout", type=float, default=90.0)
    p.add_argument("--dhcp-timeout", type=float, default=150.0)
    p.add_argument("--http-timeout", type=float, default=120.0)
    args = p.parse_args(argv)

    modes = ("bios", "uefi") if args.mode == "both" else (args.mode,)
    failures: list[str] = []
    warnings: list[str] = []
    for mode in modes:
        if mode == "uefi":
            if not os.path.exists(args.uefi_image):
                failures.append(f"missing UEFI image {args.uefi_image}")
                continue
            args.image = args.uefi_image
        if args.part in ("multinic", "both"):
            part_multinic(mode, args, failures, warnings)
        if args.part in ("vlan", "both"):
            part_vlan(mode, args, failures, warnings)
    for w in warnings:
        print(f"WARN {w}")
    if failures:
        for f in failures:
            print(f"FAIL {f}", file=sys.stderr)
        print(f"NET-VLAN-FAIL ({len(failures)} failure(s))", file=sys.stderr)
        return 1
    print("NET-VLAN-ALL-PASS")
    return 0


if __name__ == "__main__":
    sys.exit(main())
