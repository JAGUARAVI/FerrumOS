#!/usr/bin/env python3
"""FerrumOS IPv4 fragmentation/reassembly test (BIOS, e1000, TCG).

One boot does three independent things:

1. `ipv4fragselftest` feeds hand-built fragment lists into the live
   `handle_frame` path.  It proves out-of-order UDP reassembly (including the
   UDP checksum over the reassembled payload), a fragmented ICMP echo request
   answered with the full payload, and the fail-closed negative cases
   (bad header checksum, unaligned MF fragment, offset beyond the cap,
   overlap/duplicate, conflicting total length, bounded concurrent datagrams,
   expiry and a reassembled UDP datagram with a bad checksum).

2. `ping 10.0.2.2 4000` sends a 4000-byte ICMP request through the real e1000
   to QEMU's slirp.  It must be fragmented by the guest (3 fragments) and
   reassembled by slirp, then the 4000-byte reply must be fragmented by slirp
   and reassembled by the guest.  The guest only prints three replies if the
   full payload tag matched.

3. `net` dumps the counters.  The test asserts that the transmit path emitted
   fragments, the receive path reassembled them, and every bounded drop
   counter moved in the negative cases.

Usage:
    python3 tests/net/ipv4_frag_test.py [--image PATH] [--mode bios|uefi]
"""

from __future__ import annotations

import argparse
import os
import re
import socket
import subprocess
import sys
import tempfile
import threading

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
BUILD = os.path.join(ROOT, "build")
TEST_QEMU = os.path.join(ROOT, "tools", "test_qemu.py")

SELFTEST_MARKERS = [
    "have-ipv4-address",
    "bind-udp-receiver",
    "udp-out-of-order-reassembly",
    "udp-reassembly-counters",
    "icmp-fragmented-request-replied",
    "reject-bad-ip-checksum",
    "reject-unaligned-mf-fragment",
    "reject-offset-beyond-cap",
    "reject-tcp-fragment",
    "reject-foreign-destination-fragment",
    "reject-overlapping-fragment",
    "overlap-no-delivery",
    "reject-duplicate-fragment",
    "reject-conflicting-total-length",
    "bounded-concurrent-datagrams",
    "incomplete-datagram-expires",
    "reassembled-udp-bad-checksum-dropped",
]


class UdpEchoServer:
    """Host-side UDP echo server reached by the guest as 10.0.2.2:<port>."""

    def __init__(self) -> None:
        self.sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        self.sock.bind(("127.0.0.1", 0))
        self.sock.settimeout(0.2)
        self.port = self.sock.getsockname()[1]
        self.stop = threading.Event()
        self.datagrams: list[int] = []
        self.error: str | None = None
        self.thread = threading.Thread(target=self._run, daemon=True)
        self.thread.start()

    def _run(self) -> None:
        while not self.stop.is_set():
            try:
                data, peer = self.sock.recvfrom(8192)
            except socket.timeout:
                continue
            except OSError as exc:
                if not self.stop.is_set():
                    self.error = str(exc)
                return
            self.datagrams.append(len(data))
            try:
                self.sock.sendto(data, peer)
            except OSError as exc:
                self.error = str(exc)
                return

    def close(self) -> None:
        self.stop.set()
        self.thread.join(timeout=2.0)
        self.sock.close()


def cases_for(udp_port: int) -> str:
    return f"""\
ipv4fragselftest
expect:IPV4-FRAG-SELFTEST-DONE failures=0
expect:IPV4-FRAG-SELFTEST-OK udp-out-of-order-reassembly
expect:IPV4-FRAG-SELFTEST-OK icmp-fragmented-request-replied
expect:IPV4-FRAG-SELFTEST-OK reject-overlapping-fragment
ping 10.0.2.2 4000
expect:4000 bytes from 10\\.0\\.2\\.2: icmp_seq=1
expect:4000 bytes from 10\\.0\\.2\\.2: icmp_seq=2
expect:4000 bytes from 10\\.0\\.2\\.2: icmp_seq=3
expect:3 packets transmitted, 3 received, 0% packet loss
run /bin/fragtest 10.0.2.2 {udp_port} 4000
expect:FRAGTEST-OK
ping 10.0.2.2 9000
expect:payload must be 8\\.\\.=8192 bytes
net
expect:ipv4 frag tx_datagrams=
expect:ipv4 frag drop bad=
shutdown
"""


def run(cmd: list[str]) -> subprocess.CompletedProcess[str]:
    return subprocess.run(cmd, capture_output=True, text=True, check=False)


def parse_kv(line: str) -> dict[str, int]:
    out: dict[str, int] = {}
    for token in line.split():
        if "=" not in token:
            continue
        key, value = token.split("=", 1)
        if re.fullmatch(r"-?\d+", value):
            out[key] = int(value)
    return out


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--image", default=os.path.join(BUILD, "ferrum-bios.img"))
    ap.add_argument("--mode", choices=("bios", "uefi"), default="bios")
    ap.add_argument("--log", default=os.path.join(BUILD, "ipv4-frag.log"))
    ap.add_argument("--serial-log",
                    default=os.path.join(BUILD, "ipv4-frag-serial.log"))
    ap.add_argument("--timeout", type=float, default=240.0)
    ap.add_argument("--boot-timeout", type=float, default=300.0)
    args = ap.parse_args()

    if not os.path.isfile(args.image):
        print(f"ipv4_frag_test: missing image {args.image}", file=sys.stderr)
        return 2

    os.makedirs(os.path.dirname(os.path.abspath(args.log)) or ".", exist_ok=True)
    udp = UdpEchoServer()
    cases_path = os.path.join(tempfile.mkdtemp(prefix="ferrum-ipv4-frag-"),
                              "cases.txt")
    with open(cases_path, "w", encoding="utf-8") as f:
        f.write(cases_for(udp.port))

    cmd = [
        sys.executable, TEST_QEMU,
        "--image", args.image,
        "--mode", args.mode,
        "--commands", cases_path,
        "--log", args.log,
        "--serial-log", args.serial_log,
        "--timeout", str(args.timeout),
        "--boot-timeout", str(args.boot_timeout),
    ]
    # The wrapper (tools/qemu-slots) is selected through PATH/QEMU by the
    # caller; test_qemu.py itself defaults to qemu-system-x86_64.
    try:
        proc = run(cmd)
    finally:
        udp.close()
    sys.stdout.write(proc.stdout)
    if proc.stderr:
        sys.stderr.write(proc.stderr)

    failures: list[str] = []
    if proc.returncode != 0:
        failures.append(f"test_qemu.py exited {proc.returncode}")

    try:
        with open(args.serial_log, "r", encoding="utf-8", errors="replace") as f:
            serial = f.read()
    except OSError as exc:
        print(f"ipv4_frag_test: cannot read {args.serial_log}: {exc}",
              file=sys.stderr)
        return 1

    for marker in SELFTEST_MARKERS:
        if f"IPV4-FRAG-SELFTEST-OK {marker}" not in serial:
            failures.append(f"missing selftest marker: {marker}")
    if "IPV4-FRAG-SELFTEST-FAIL" in serial:
        failures.append("selftest reported a FAIL line")
    if "IPV4-FRAG-SELFTEST-DONE failures=0" not in serial:
        failures.append("selftest did not finish with failures=0")
    if "IPV4-FRAG-SELFTEST-RC failures=0" not in serial:
        failures.append("selftest RC was not 0")

    selftest_stats: dict[str, int] = {}
    for line in serial.splitlines():
        if line.startswith("IPV4-FRAG-STATS "):
            selftest_stats = parse_kv(line)
    if not selftest_stats:
        failures.append("missing IPV4-FRAG-STATS line")
    else:
        required = {
            "reasm_ok": 3,
            "rx_fragments": 23,
            "drop_bad": 1,
            "drop_header": 1,
            "drop_overlap": 2,
            "drop_expired": 1,
            "drop_nospace": 1,
            "drop_oversize": 1,
            "drop_conflict": 1,
            "drop_foreign": 1,
            "drop_proto": 1,
        }
        for key, minimum in required.items():
            if selftest_stats.get(key, -1) < minimum:
                failures.append(
                    f"selftest counter {key}={selftest_stats.get(key)} < {minimum}")
        if selftest_stats.get("active") != 0:
            failures.append("selftest left an active reassembly entry")

    net_stats: dict[str, int] = {}
    for line in serial.splitlines():
        if line.startswith("  ipv4 frag tx_datagrams="):
            net_stats = parse_kv(line)
    if not net_stats:
        failures.append("net did not print IPv4 fragment counters")
    else:
        # 4000-byte ICMP payload = 3 fragments each way for each of 3 replies;
        # the 4000-byte UDP probe adds one 3-fragment datagram each way.
        for key, minimum in (("tx_datagrams", 4), ("tx_fragments", 12),
                             ("rx_fragments", 12), ("reasm_ok", 7)):
            if net_stats.get(key, -1) < minimum:
                failures.append(
                    f"net counter {key}={net_stats.get(key)} < {minimum}")
        if net_stats.get("tx_drops") != 0:
            failures.append(
                f"net tx_drops={net_stats.get('tx_drops')} (expected 0)")
        if net_stats.get("active") != 0:
            failures.append("net left an active reassembly entry")

    replies = re.findall(r"^4000 bytes from 10\.0\.2\.2: icmp_seq=(\d)",
                         serial, re.MULTILINE)
    if sorted(replies) != ["1", "2", "3"]:
        failures.append(f"expected three 4000-byte replies, saw {replies}")
    if "payload must be 8..=8192 bytes" not in serial:
        failures.append("oversized ping was not rejected by the size cap")

    # End-to-end UDP: host server must see exactly one 4000-byte datagram
    # (not several 1400-byte writes) and the guest must verify the reply.
    if udp.error:
        failures.append(f"host UDP echo server failed: {udp.error}")
    if udp.datagrams != [4000]:
        failures.append(
            f"host UDP server saw datagram lengths {udp.datagrams}, expected [4000]")
    if "FRAGTEST-SENT 4000" not in serial or "FRAGTEST-RECV 4000" not in serial:
        failures.append("guest UDP probe did not send/receive 4000 bytes")
    if "FRAGTEST-OK" not in serial:
        failures.append("guest UDP probe did not report FRAGTEST-OK")

    print()
    print("=" * 60)
    print("IPv4 fragmentation/reassembly test summary")
    print("=" * 60)
    if net_stats:
        print("  transmit: datagrams={} fragments={} drops={}".format(
            net_stats.get("tx_datagrams"), net_stats.get("tx_fragments"),
            net_stats.get("tx_drops")))
        print("  receive : fragments={} reassembled={} active={}".format(
            net_stats.get("rx_fragments"), net_stats.get("reasm_ok"),
            net_stats.get("active")))
    print("  udp echo: host datagram lengths={}".format(udp.datagrams))
    if selftest_stats:
        print("  drops   : header={} overlap={} expired={} nospace={} "
              "oversize={} conflict={} bad={} foreign={} proto={}".format(
                  selftest_stats.get("drop_header"),
                  selftest_stats.get("drop_overlap"),
                  selftest_stats.get("drop_expired"),
                  selftest_stats.get("drop_nospace"),
                  selftest_stats.get("drop_oversize"),
                  selftest_stats.get("drop_conflict"),
                  selftest_stats.get("drop_bad"),
                  selftest_stats.get("drop_foreign"),
                  selftest_stats.get("drop_proto")))
    print(f"  log     : {args.log}")
    for failure in failures:
        print(f"  FAIL: {failure}")
    if failures:
        print("  RESULT: FAIL")
        print("=" * 60)
        return 1
    print("  RESULT: PASS")
    print("=" * 60)
    return 0


if __name__ == "__main__":
    sys.exit(main())
