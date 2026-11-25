#!/usr/bin/env python3
"""FerrumOS e1000/e1000e MSI-X and checksum-offload test (QEMU TCG).

Boots a q35 guest and checks three independent things:

1. e1000e MSI-X M1 on QEMU's 82574L model: `irq on` allocates one vector,
   programs the one-entry MSI-X table and counts RX/TX causes; DHCP/ping/DNS/
   HTTP keep working.  `irq off` masks the vector and the same traffic still
   passes through the polled netd path.
2. Checksum offload: `net offload selftest` exercises the bounded parser;
   live DHCP/ping/HTTP traffic advances `tx_offload` and (on e1000e)
   `rx_good`; `net offload off` forces the software path and `tx_fallback`
   advances while HTTP still succeeds.  A QEMU filter-dump capture is checked
   host-side: every captured IPv4 TCP/UDP frame must carry a valid checksum.
3. RX negative/bounds path: a second boot attaches the NIC to a raw UDP
   `-netdev socket` backend.  The host injects a valid UDP frame, the same
   frame with a corrupted checksum, and malformed/truncated variants.  The
   guest must count good/bad, never deliver the bad datagram, and stay alive.

The e1000 (82540EM) model has no MSI-X capability; the same test records the
truthful "unavailable, polled" result and checks that its checksum offload
still works.  There is no per-queue/multi-vector claim.

Usage:
    python3 tests/net/msix_offload_test.py --image build/ferrum-bios.img
    python3 tests/net/msix_offload_test.py --image build/ferrum-bios.img --mode both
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
import time

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
QEMU = os.environ.get("QEMU", "qemu-system-x86_64")
OVMF_CODE = "/usr/share/edk2/x64/OVMF_CODE.4m.fd"
OVMF_VARS = "/usr/share/edk2/x64/OVMF_VARS.4m.fd"
PROMPT = r"(?m)^ferrum:.*[#$>] ?$"
PANIC_RE = re.compile(r"KERNEL PANIC|EXCEPTION [0-9]|triple fault", re.IGNORECASE)
ANSI_RE = re.compile(
    rb"(?:\x1b\[[0-?]*[ -/]*[@-~]"
    rb"|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)"
    rb"|\x1b[@-Z\\-_]"
    rb"|\x1b)"
)
CSUM_RE = re.compile(
    r"csum rx_good=(\d+) rx_bad=(\d+) rx_unknown=(\d+) "
    r"tx_offload=(\d+) tx_fallback=(\d+)"
)
IRQ_ENABLED_RE = re.compile(
    r"irq\s+e1000e MSI-X vector=(0x[0-9a-f]+) vectors=(\d+) "
    r"count=(\d+) cause_count=(\d+) eoi_total=(\d+) link=(\d+)"
)


class TestError(Exception):
    pass


def strip_ansi(data: bytes) -> str:
    text = ANSI_RE.sub(b"", data)
    text = text.replace(b"\r\n", b"\n").replace(b"\r", b"\n")
    return text.decode("utf-8", "replace")


def connect_unix(path: str, timeout: float = 30.0) -> socket.socket:
    deadline = time.monotonic() + timeout
    last = None
    while time.monotonic() < deadline:
        s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        try:
            s.connect(path)
            s.setblocking(False)
            return s
        except OSError as exc:
            last = exc
            s.close()
            time.sleep(0.05)
    raise TestError(f"cannot connect to unix socket {path}: {last}")


class Serial:
    def __init__(self, sock: socket.socket):
        self.sock = sock
        self.buf = bytearray()
        self.eof = False

    def pump(self, timeout: float) -> bool:
        if self.eof:
            return False
        r, _, _ = select.select([self.sock], [], [], timeout)
        if not r:
            return False
        try:
            data = self.sock.recv(65536)
        except BlockingIOError:
            return False
        except OSError:
            self.eof = True
            return False
        if not data:
            self.eof = True
            return False
        self.buf.extend(data)
        return True

    def text(self) -> str:
        return strip_ansi(bytes(self.buf))

    def wait_for(self, pattern: str, timeout: float, start: int = 0):
        regex = re.compile(pattern)
        deadline = time.monotonic() + timeout
        while True:
            m = regex.search(self.text(), start)
            if m:
                return m
            if time.monotonic() >= deadline:
                return None
            if not self.pump(0.2):
                time.sleep(0.01)

    def run(self, line: str, timeout: float) -> str:
        text = self.text()
        start = len(text)
        self.sock.sendall(line.encode("utf-8", "replace") + b"\r")
        m = self.wait_for(PROMPT, timeout, start)
        if m is None:
            raise TestError(f"timeout waiting for prompt after {line!r}")
        return self.text()[start:m.start()]

    def boot(self, timeout: float) -> str:
        m = self.wait_for(PROMPT, timeout)
        if m is None:
            raise TestError(f"boot prompt timeout after {timeout:.0f}s")
        boot = self.text()[:m.start()]
        panic = PANIC_RE.search(boot)
        if panic:
            raise TestError(f"kernel panic during boot: {panic.group(0)}")
        return boot


def wait_http_server(port: int, timeout: float = 10.0) -> None:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        try:
            with socket.create_connection(("127.0.0.1", port), timeout=0.5):
                return
        except OSError:
            time.sleep(0.05)
    raise TestError(f"host HTTP server did not listen on port {port}")


def start_http(workdir: str):  # -> (proc, port, log)
    www = os.path.join(workdir, "www")
    os.makedirs(www)
    with open(os.path.join(www, "index.html"), "wb") as fh:
        fh.write(b"<!doctype html><html><body><h1>FERUM-NET-OK</h1></body></html>\n")
    log = open(os.path.join(workdir, "http.log"), "wb")
    for candidate in range(8000, 8020):
        try:
            with socket.create_connection(("127.0.0.1", candidate), timeout=0.2):
                continue
        except OSError:
            pass
        proc = subprocess.Popen(
            [sys.executable, "-m", "http.server", str(candidate), "--bind", "127.0.0.1"],
            cwd=www, stdout=log, stderr=subprocess.STDOUT, start_new_session=True)
        try:
            wait_http_server(candidate, 5.0)
            return proc, candidate, log
        except TestError:
            proc.terminate()
            proc.wait(timeout=5)
    raise TestError("cannot start host HTTP server")


def qemu_base(mode: str, ovmf_vars: str) -> list[str]:
    cmd = [
        QEMU, "-M", "q35", "-cpu", "max", "-m", "1024", "-smp", "1",
        "-display", "none", "-no-reboot", "-vga", "std",
    ]
    if mode == "uefi":
        if not os.path.exists(OVMF_CODE) or not os.path.exists(OVMF_VARS):
            raise TestError("OVMF firmware not found (install ovmf/edk2-ovmf)")
        shutil.copyfile(OVMF_VARS, ovmf_vars)
        cmd += [
            "-drive", f"if=pflash,format=raw,readonly=on,file={OVMF_CODE}",
            "-drive", f"if=pflash,format=raw,file={ovmf_vars}",
        ]
    return cmd


def start_qemu(cmd: list[str], log_path: str) -> subprocess.Popen:
    fh = open(log_path, "wb")
    proc = subprocess.Popen(cmd, stdin=subprocess.DEVNULL, stdout=fh,
                            stderr=subprocess.STDOUT, start_new_session=True)
    proc._ferrum_log = fh  # type: ignore[attr-defined]
    return proc


def stop_qemu(proc: subprocess.Popen | None, serial: Serial | None) -> None:
    if proc is None:
        return
    if serial is not None:
        try:
            serial.sock.sendall(b"shutdown\r")
        except OSError:
            pass
    try:
        proc.wait(timeout=12)
    except subprocess.TimeoutExpired:
        proc.kill()
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            pass
    fh = getattr(proc, "_ferrum_log", None)
    if fh is not None:
        fh.flush()
        fh.close()


def parse_stats(text: str) -> tuple[int, int, int, int, int] | None:
    m = CSUM_RE.search(text)
    if not m:
        return None
    return tuple(int(x) for x in m.groups())


def parse_irq(text: str):
    return IRQ_ENABLED_RE.search(text)


# ---------------------------------------------------------------------------
# Host-side pcap checksum verification
# ---------------------------------------------------------------------------

def checksum(data: bytes) -> int:
    s = 0
    for i in range(0, len(data) - 1, 2):
        s += (data[i] << 8) | data[i + 1]
    if len(data) % 2:
        s += data[-1] << 8
    while s >> 16:
        s = (s & 0xffff) + (s >> 16)
    return s


def l4_checksum(frame: bytes, l4_off: int, proto: int, l4_len: int) -> int:
    src = frame[26:30]
    dst = frame[30:34]
    pseudo = src + dst + bytes([0, proto]) + l4_len.to_bytes(2, "big")
    total = checksum(pseudo) + checksum(frame[l4_off:l4_off + l4_len])
    while total >> 16:
        total = (total & 0xffff) + (total >> 16)
    return total


def verify_pcap(path: str) -> tuple[int, int, int]:
    """Return (tcp_valid, udp_nonzero_valid, invalid) counts."""
    data = open(path, "rb").read()
    if len(data) < 24:
        raise TestError("filter-dump capture is missing")
    magic = data[:4]
    if magic == b"\xd4\xc3\xb2\xa1":
        endian = "<"
    elif magic == b"\xa1\xb2\xc3\xd4":
        endian = ">"
    else:
        raise TestError(f"unexpected pcap magic {magic.hex()}")
    tcp_ok = udp_ok = invalid = 0
    off = 24
    while off + 16 <= len(data):
        _ts, _tu, cap, _orig = struct.unpack(endian + "IIII", data[off:off + 16])
        off += 16
        frame = data[off:off + cap]
        off += cap
        if len(frame) < 34:
            continue
        eth = 12
        etype = int.from_bytes(frame[eth:eth + 2], "big")
        if etype == 0x8100 and len(frame) >= 38:
            eth += 4
            etype = int.from_bytes(frame[eth:eth + 2], "big")
        if etype != 0x0800:
            continue
        ip = eth + 2
        if frame[ip] >> 4 != 4:
            continue
        ihl = (frame[ip] & 0x0F) * 4
        if ihl < 20 or ip + ihl > len(frame):
            continue
        total = int.from_bytes(frame[ip + 2:ip + 4], "big")
        if total < ihl or ip + total > len(frame):
            continue
        if int.from_bytes(frame[ip + 6:ip + 8], "big") & 0x3FFF:
            continue
        proto = frame[ip + 9]
        l4 = ip + ihl
        l4_len = total - ihl
        if proto == 6:
            if l4_len < 20:
                continue
            field = int.from_bytes(frame[l4 + 16:l4 + 18], "big")
            if field == 0 or l4_checksum(frame, l4, 6, l4_len) != 0xFFFF:
                invalid += 1
            else:
                tcp_ok += 1
        elif proto == 17:
            if l4_len < 8:
                continue
            field = int.from_bytes(frame[l4 + 6:l4 + 8], "big")
            if field == 0:
                continue  # legal "no checksum" for IPv4 UDP
            if l4_checksum(frame, l4, 17, l4_len) != 0xFFFF:
                invalid += 1
            else:
                udp_ok += 1
    return tcp_ok, udp_ok, invalid


# ---------------------------------------------------------------------------
# Raw frame injection
# ---------------------------------------------------------------------------

def ipv4_udp_frame(guest_mac: str, bad: bool = False) -> bytes:
    mac = bytes.fromhex(guest_mac.replace(":", ""))
    src_mac = bytes.fromhex("020000000002")
    payload = b"RX-CSUM-TEST"
    udp_len = 8 + len(payload)
    ip_total = 20 + udp_len
    ip = bytearray(20)
    ip[0] = 0x45
    ip[2:4] = ip_total.to_bytes(2, "big")
    ip[4:6] = (1).to_bytes(2, "big")
    ip[6:8] = (0x4000).to_bytes(2, "big")
    ip[8] = 64
    ip[9] = 17
    ip[12:16] = bytes([10, 0, 2, 2])
    ip[16:20] = bytes([10, 0, 2, 15])
    ip[10:12] = ((~checksum(bytes(ip))) & 0xFFFF).to_bytes(2, "big")
    udp = bytearray(8)
    udp[0:2] = (1234).to_bytes(2, "big")
    udp[2:4] = (9999).to_bytes(2, "big")
    udp[4:6] = udp_len.to_bytes(2, "big")
    pseudo = ip[12:20] + bytes([0, 17]) + udp_len.to_bytes(2, "big")
    total = checksum(pseudo + bytes(udp) + payload)
    while total >> 16:
        total = (total & 0xffff) + (total >> 16)
    chk = (~total) & 0xffff or 0xffff
    if bad:
        chk ^= 0x5555
    udp[6:8] = chk.to_bytes(2, "big")
    return mac + src_mac + (0x0800).to_bytes(2, "big") + bytes(ip) + bytes(udp) + payload


def malformed_frames(guest_mac: str) -> list[tuple[str, bytes]]:
    mac = bytes.fromhex(guest_mac.replace(":", ""))
    src_mac = bytes.fromhex("020000000002")
    eth = mac + src_mac + (0x0800).to_bytes(2, "big")
    out = [("short-ethernet", mac + src_mac + b"\x08")]
    # IPv4 with IHL=4 and a total length that claims more bytes than present.
    odd = bytearray(eth)
    odd += bytes([0x44, 0, 0, 40]) + bytes(16)
    out.append(("ihl-too-small", bytes(odd)))
    bad_total = bytearray(eth)
    bad_total += bytes([0x45, 0, 0, 60]) + bytes(24)
    out.append(("ip-total-beyond-frame", bytes(bad_total)))
    # TCP with a data offset below 5.
    tcp = bytearray(eth)
    ip = bytearray(20)
    ip[0] = 0x45
    ip[2:4] = (40).to_bytes(2, "big")
    ip[6:8] = (0x4000).to_bytes(2, "big")
    ip[8] = 64
    ip[9] = 6
    ip[12:16] = bytes([10, 0, 2, 2])
    ip[16:20] = bytes([10, 0, 2, 15])
    ip[10:12] = ((~checksum(bytes(ip))) & 0xFFFF).to_bytes(2, "big")
    th = bytearray(20)
    th[0:2] = (1234).to_bytes(2, "big")
    th[2:4] = (80).to_bytes(2, "big")
    th[12] = 0x40  # data offset 4
    tcp += bytes(ip) + bytes(th)
    out.append(("tcp-data-offset-4", bytes(tcp)))
    return out


# ---------------------------------------------------------------------------
# Test phases
# ---------------------------------------------------------------------------

def run_user_net(args, mode: str, nic: str, failures: list[str],
                 transcript: list[str], warnings: list[str]) -> None:
    workdir = tempfile.mkdtemp(prefix=f"ferrum-msix-{nic}-{mode}-")
    src_image = args.uefi_image if mode == "uefi" else args.image
    image = os.path.join(workdir, os.path.basename(src_image))
    if not os.path.exists(src_image):
        failures.append(f"{nic}/{mode}: missing image {src_image}")
        shutil.rmtree(workdir, ignore_errors=True)
        return
    shutil.copyfile(src_image, image)
    serial_path = os.path.join(workdir, "serial.sock")
    monitor_path = os.path.join(workdir, "monitor.sock")
    ovmf_vars = os.path.join(workdir, "OVMF_VARS.4m.fd")
    pcap = os.path.join(workdir, "net.pcap")
    server = None
    proc = None
    serial = None
    http_log = None
    try:
        try:
            server, port, http_log = start_http(workdir)
        except TestError as exc:
            failures.append(f"{nic}/{mode}: {exc}")
            return
        cmd = qemu_base(mode, ovmf_vars) + [
            "-serial", f"unix:{serial_path},server=on,wait=on",
            "-monitor", f"unix:{monitor_path},server=on,wait=off",
            "-netdev", "user,id=net0",
            "-device", f"{nic},netdev=net0",
            "-object", f"filter-dump,id=f1,netdev=net0,file={pcap}",
            "-drive", f"file={image},format=raw,if=ide",
        ]
        transcript.append(f"\n### {nic}/{mode} qemu\n" + " ".join(cmd))
        proc = start_qemu(cmd, os.path.join(ROOT, "build",
                                           f"msix-{nic}-{mode}.qemu.log"))
        serial = Serial(connect_unix(serial_path, 30))
        boot = serial.boot(args.boot_timeout)
        transcript.append(f"\n### {nic}/{mode} boot\n" + boot[-4000:])
        if f"net: {nic}" not in boot:
            failures.append(f"{nic}/{mode}: boot has no 'net: {nic}'")

        out = serial.run("net", args.cmd_timeout)
        transcript.append(f"\n### {nic}/{mode}: net\n" + out)
        if "tx_insert=1" not in out or "rx_hw=" not in out:
            failures.append(f"{nic}/{mode}: offload capability line missing")
        stats0 = parse_stats(out)
        if stats0 is None:
            failures.append(f"{nic}/{mode}: csum counters missing")
            stats0 = (0, 0, 0, 0, 0)

        out = serial.run("net offload selftest", args.cmd_timeout)
        transcript.append(f"\n### {nic}/{mode}: offload selftest\n" + out)
        if "OFFLOAD SELFTEST OK" not in out:
            failures.append(f"{nic}/{mode}: parser/classifier selftest failed")

        out = serial.run("irq on", args.cmd_timeout)
        transcript.append(f"\n### {nic}/{mode}: irq on\n" + out)
        if nic == "e1000e":
            if not re.search(r"irq: nic e1000e MSI-X on vector=0x[0-9a-f]+", out):
                failures.append(f"{nic}/{mode}: MSI-X was not enabled")
        else:
            if "MSI-X unavailable" not in out:
                failures.append(f"{nic}/{mode}: e1000 should report no MSI-X")

        out = serial.run("net", args.cmd_timeout)
        transcript.append(f"\n### {nic}/{mode}: net after irq on\n" + out)
        irq_on = parse_irq(out)
        if nic == "e1000e":
            if irq_on is None:
                failures.append(f"{nic}/{mode}: enabled MSI-X line missing after irq on")
            elif int(irq_on.group(2)) != 5:
                warnings.append(f"{nic}/{mode}: MSI-X table reports {irq_on.group(2)} vectors")
        elif "no MSI-X capability" not in out:
            failures.append(f"{nic}/{mode}: polled e1000 line missing")

        out = serial.run("dhcp", args.cmd_timeout)
        transcript.append(f"\n### {nic}/{mode}: dhcp\n" + out)
        if "DHCP-OK" not in out:
            failures.append(f"{nic}/{mode}: DHCP failed")

        out = serial.run("ping 10.0.2.2", args.cmd_timeout)
        transcript.append(f"\n### {nic}/{mode}: ping\n" + out)
        if "3 packets transmitted, 3 received" not in out:
            failures.append(f"{nic}/{mode}: ping did not pass")

        url = f"http://10.0.2.2:{port}/"
        out = serial.run(f"http {url}", args.cmd_timeout)
        transcript.append(f"\n### {nic}/{mode}: http\n" + out)
        if "FERUM-NET-OK" not in out or not re.search(r"HTTP/\d\.\d\s+200", out):
            failures.append(f"{nic}/{mode}: HTTP failed")

        out = serial.run("resolve example.com", args.cmd_timeout)
        transcript.append(f"\n### {nic}/{mode}: resolve\n" + out)
        if "resolved to" not in out:
            warnings.append(f"{nic}/{mode}: DNS unavailable (host resolver)")

        out = serial.run("net", args.cmd_timeout)
        transcript.append(f"\n### {nic}/{mode}: net after traffic\n" + out)
        stats1 = parse_stats(out)
        irq1 = parse_irq(out)
        if stats1 is None:
            failures.append(f"{nic}/{mode}: counters missing after traffic")
            stats1 = stats0
        if stats1[3] <= stats0[3]:
            failures.append(f"{nic}/{mode}: tx_offload did not advance "
                            f"({stats0[3]} -> {stats1[3]})")
        if nic == "e1000e":
            if stats1[0] <= stats0[0]:
                failures.append(f"{nic}/{mode}: rx_good did not advance "
                                f"({stats0[0]} -> {stats1[0]})")
            if irq1 is None or int(irq1.group(3)) == 0:
                failures.append(f"{nic}/{mode}: MSI-X count did not advance")
            elif int(irq1.group(5)) == 0:
                failures.append(f"{nic}/{mode}: EOI count did not advance")
        else:
            # QEMU's 82540EM does not report validated L4 checksums.
            if stats1[2] == 0:
                failures.append(f"{nic}/{mode}: e1000 rx_unknown did not advance")

        if nic == "e1000e":
            before_off = int(irq1.group(3)) if irq1 else 0
            out = serial.run("irq off", args.cmd_timeout)
            transcript.append(f"\n### {nic}/{mode}: irq off\n" + out)
            if "masked" not in out:
                failures.append(f"{nic}/{mode}: irq off did not mask MSI-X")
            out = serial.run("ping 10.0.2.2", args.cmd_timeout)
            transcript.append(f"\n### {nic}/{mode}: ping polled\n" + out)
            if "3 packets transmitted, 3 received" not in out:
                failures.append(f"{nic}/{mode}: polled ping failed")
            out = serial.run(f"http {url}", args.cmd_timeout)
            transcript.append(f"\n### {nic}/{mode}: http polled\n" + out)
            if "FERUM-NET-OK" not in out:
                failures.append(f"{nic}/{mode}: polled HTTP failed")
            out = serial.run("net", args.cmd_timeout)
            transcript.append(f"\n### {nic}/{mode}: net polled\n" + out)
            if "but masked" not in out:
                failures.append(f"{nic}/{mode}: net does not report polled fallback")
            irq_off = parse_irq(out)
            if irq_off is not None and int(irq_off.group(3)) > before_off + 2:
                warnings.append(f"{nic}/{mode}: vector count moved after irq off")

            out = serial.run("irq on", args.cmd_timeout)
            transcript.append(f"\n### {nic}/{mode}: irq on again\n" + out)
            if "MSI-X on" not in out:
                failures.append(f"{nic}/{mode}: MSI-X re-enable failed")

        # TX fallback: disable insertion, run TCP, then restore.
        before_fallback = stats1[4]
        out = serial.run("net offload off", args.cmd_timeout)
        transcript.append(f"\n### {nic}/{mode}: offload off\n" + out)
        out = serial.run(f"http {url}", args.cmd_timeout)
        transcript.append(f"\n### {nic}/{mode}: http software checksum\n" + out)
        if "FERUM-NET-OK" not in out:
            failures.append(f"{nic}/{mode}: HTTP failed with offload off")
        out = serial.run("net", args.cmd_timeout)
        transcript.append(f"\n### {nic}/{mode}: net after fallback\n" + out)
        stats2 = parse_stats(out)
        if stats2 is None or stats2[4] <= before_fallback:
            failures.append(f"{nic}/{mode}: tx_fallback did not advance")
        out = serial.run("net offload on", args.cmd_timeout)
        transcript.append(f"\n### {nic}/{mode}: offload on\n" + out)
        out = serial.run(f"http {url}", args.cmd_timeout)
        transcript.append(f"\n### {nic}/{mode}: http offload restored\n" + out)
        if "FERUM-NET-OK" not in out:
            failures.append(f"{nic}/{mode}: HTTP failed after offload restore")
        out = serial.run("net", args.cmd_timeout)
        transcript.append(f"\n### {nic}/{mode}: final net\n" + out)

        stop_qemu(proc, serial)
        proc = None
        serial = None
        if nic == "e1000e":
            try:
                tcp_ok, udp_ok, invalid = verify_pcap(pcap)
                transcript.append(
                    f"\n### pcap: tcp_valid={tcp_ok} udp_nonzero_valid={udp_ok} "
                    f"invalid={invalid}")
                if tcp_ok < 2:
                    failures.append(f"{nic}/{mode}: pcap has fewer than 2 valid TCP frames")
                if udp_ok < 1:
                    failures.append(f"{nic}/{mode}: pcap has no valid non-zero UDP checksum")
                if invalid != 0:
                    failures.append(f"{nic}/{mode}: pcap has {invalid} invalid L4 checksum(s)")
            except (OSError, TestError) as exc:
                failures.append(f"{nic}/{mode}: pcap check failed: {exc}")
    except (TestError, OSError, subprocess.SubprocessError) as exc:
        failures.append(f"{nic}/{mode}: {exc}")
    finally:
        stop_qemu(proc, serial)
        if server is not None:
            server.terminate()
            try:
                server.wait(timeout=5)
            except subprocess.TimeoutExpired:
                server.kill()
        if http_log is not None:
            http_log.flush()
            http_log.close()
        if os.path.exists(pcap):
            try:
                shutil.copyfile(pcap, os.path.join(ROOT, "build",
                                                   f"msix-{nic}-{mode}.pcap"))
            except OSError:
                pass
        if not args.keep:
            shutil.rmtree(workdir, ignore_errors=True)


def run_rx_injection(args, failures: list[str], transcript: list[str]) -> None:
    workdir = tempfile.mkdtemp(prefix="ferrum-msix-rx-")
    image = os.path.join(workdir, os.path.basename(args.image))
    shutil.copyfile(args.image, image)
    serial_path = os.path.join(workdir, "serial.sock")
    monitor_path = os.path.join(workdir, "monitor.sock")
    probe = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    probe.bind(("127.0.0.1", 0))
    port = probe.getsockname()[1]
    probe.close()
    proc = None
    serial = None
    sock = None
    try:
        cmd = qemu_base("bios", os.path.join(workdir, "OVMF_VARS.4m.fd")) + [
            "-serial", f"unix:{serial_path},server=on,wait=on",
            "-monitor", f"unix:{monitor_path},server=on,wait=off",
            "-netdev", f"socket,id=n0,udp=127.0.0.1:{port},localaddr=127.0.0.1:{port + 1}",
            "-device", "e1000e,netdev=n0",
            "-drive", f"file={image},format=raw,if=ide",
        ]
        transcript.append("\n### rx qemu\n" + " ".join(cmd))
        proc = start_qemu(cmd, os.path.join(ROOT, "build", "msix-rx.qemu.log"))
        serial = Serial(connect_unix(serial_path, 30))
        serial.boot(args.boot_timeout)
        out = serial.run("net", args.cmd_timeout)
        transcript.append("\n### rx: net\n" + out)
        m = re.search(r"mac\s+([0-9a-f:]{17})", out)
        if not m:
            raise TestError("guest MAC missing")
        mac = m.group(1)
        out = serial.run("irq on", args.cmd_timeout)
        transcript.append("\n### rx: irq on\n" + out)
        if "MSI-X on" not in out:
            failures.append("rx: MSI-X did not enable")
        sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        sock.bind(("127.0.0.1", port))
        sock.setblocking(False)
        for label, bad in (("valid-1", False), ("bad", True), ("valid-2", False)):
            sock.sendto(ipv4_udp_frame(mac, bad), ("127.0.0.1", port + 1))
            time.sleep(0.35)
            out = serial.run("net", args.cmd_timeout)
            transcript.append(f"\n### rx: net after {label}\n" + out)
            st = parse_stats(out)
            if st is None:
                failures.append(f"rx: counters missing after {label}")
                continue
            if label == "valid-1" and st[0] < 1:
                failures.append("rx: valid frame did not increment rx_good")
            if label == "bad":
                if st[1] < 1:
                    failures.append("rx: corrupted checksum did not increment rx_bad")
                if "frag drop bad=0 header=0" not in out:
                    failures.append("rx: corrupted frame reached the protocol parser")
            if label == "valid-2" and st[0] < 2:
                failures.append("rx: second valid frame did not increment rx_good")
            if st[0] >= 1 and st[1] > 1:
                failures.append("rx: more than one bad frame was counted")
        out = serial.run("net", args.cmd_timeout)
        irq = parse_irq(out)
        if irq is None or int(irq.group(3)) == 0:
            failures.append("rx: MSI-X RX cause count did not advance")
        for label, frame in malformed_frames(mac):
            sock.sendto(frame, ("127.0.0.1", port + 1))
            time.sleep(0.1)
            out = serial.run("net", args.cmd_timeout)
            transcript.append(f"\n### rx: net after {label}\n" + out)
            if PANIC_RE.search(out):
                failures.append(f"rx: panic after {label}")
        # Prove the guest survives and the parser still works.
        out = serial.run("net offload selftest", args.cmd_timeout)
        transcript.append("\n### rx: selftest\n" + out)
        if "OFFLOAD SELFTEST OK" not in out:
            failures.append("rx: selftest failed after malformed frames")
        stop_qemu(proc, serial)
        proc = None
        serial = None
    except (TestError, OSError, subprocess.SubprocessError) as exc:
        failures.append(f"rx: {exc}")
    finally:
        if sock is not None:
            sock.close()
        stop_qemu(proc, serial)
        if not args.keep:
            shutil.rmtree(workdir, ignore_errors=True)


def main(argv=None) -> int:
    p = argparse.ArgumentParser(description=__doc__,
                                formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--image", default=os.path.join(ROOT, "build", "ferrum-bios.img"))
    p.add_argument("--uefi-image", default=os.path.join(ROOT, "build", "ferrum-uefi.img"),
                   help="image booted in UEFI mode (default build/ferrum-uefi.img)")
    p.add_argument("--mode", choices=("bios", "uefi", "both"), default="bios")
    p.add_argument("--log", default=None)
    p.add_argument("--boot-timeout", type=float, default=300.0)
    p.add_argument("--cmd-timeout", type=float, default=90.0)
    p.add_argument("--keep", action="store_true")
    p.add_argument("--skip-e1000", action="store_true",
                   help="skip the 82540EM no-MSI-X/offload comparison boot")
    args = p.parse_args(argv)

    if not os.path.exists(args.image):
        print(f"msix_offload_test: image not found: {args.image}", file=sys.stderr)
        return 2
    if args.mode in ("uefi", "both") and not os.path.exists(args.uefi_image):
        print(f"msix_offload_test: UEFI image not found: {args.uefi_image}", file=sys.stderr)
        return 2
    log_path = args.log or os.path.join(ROOT, "build",
                                        f"msix-offload-{args.mode}.log")
    os.makedirs(os.path.dirname(os.path.abspath(log_path)) or ".", exist_ok=True)
    transcript: list[str] = []
    failures: list[str] = []
    warnings: list[str] = []
    t0 = time.monotonic()

    modes = ["bios", "uefi"] if args.mode == "both" else [args.mode]
    for mode in modes:
        run_user_net(args, mode, "e1000e", failures, transcript, warnings)
    run_rx_injection(args, failures, transcript)
    if not args.skip_e1000:
        run_user_net(args, "bios", "e1000", failures, transcript, warnings)

    elapsed = time.monotonic() - t0
    header = (f"### msix_offload_test mode={args.mode} image={args.image} uefi_image={args.uefi_image}\n"
              f"### result: {'PASS' if not failures else 'FAIL'} in {elapsed:.1f}s\n")
    tail = ""
    if warnings:
        tail += "\n### warnings\n" + "\n".join(f"  WARN {w}" for w in warnings)
    if failures:
        tail += "\n### failures\n" + "\n".join(f"  FAIL {f}" for f in failures)
    with open(log_path, "w", encoding="utf-8") as fh:
        fh.write(header + "\n".join(transcript) + tail + "\n")
    print(header.strip())
    for w in warnings:
        print(f"  WARN {w}")
    for f in failures:
        print(f"  FAIL {f}")
    print(f"  log: {log_path}")
    if not failures:
        print("\n--- proof ---")
        for line in "\n".join(transcript).splitlines():
            if any(s in line for s in (
                    "MSI-X on vector", "csum rx_good", "pcap:",
                    "OFFLOAD SELFTEST OK", "MSI-X unavailable")):
                print("  " + line.strip())
    return 0 if not failures else 1


if __name__ == "__main__":
    sys.exit(main())
