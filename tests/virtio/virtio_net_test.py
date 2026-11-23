#!/usr/bin/env python3
"""virtio-net M1 end-to-end test over QEMU user networking.

Boots q35 with modern-only `virtio-net-pci`, then checks the same path the
e1000 `make test-net` target uses:

    net -> dhcp -> ping 10.0.2.2 -> HTTP from a host server -> net
    ping6 ::1 (IPv6 loopback unaffected)

The live queues are inspected through QMP (`x-query-virtio*`): VERSION_1,
MAC and STATUS negotiated, no MRG_RXBUF/offloads, DRIVER_OK, RX and TX used
rings advanced, and no NEEDS_RESET.  Both BIOS and UEFI are exercised when
OVMF is installed.

Usage:
    python3 tests/virtio/virtio_net_test.py --mode both
"""

from __future__ import annotations

import argparse
import http.server
import os
import re
import socket
import sys
import threading

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

from virtio_testlib import (  # noqa: E402
    BUILD,
    Qemu,
    ROOT,
    TestError,
    feature_names,
    status_bits,
)

IMAGE_BIOS = os.path.join(BUILD, "ferrum-bios.img")
IMAGE_UEFI = os.path.join(BUILD, "ferrum-uefi.img")
OVMF = "/usr/share/edk2/x64/OVMF_CODE.4m.fd"
BODY = b"FERUM-VIRTIO-NET-OK\n"
MAC_RE = re.compile(r"\b52:54:00:[0-9a-f]{2}:[0-9a-f]{2}:[0-9a-f]{2}\b", re.I)


class Result:
    def __init__(self, log_path: str):
        self.log_path = log_path
        self.passed = 0
        self.failures: list[str] = []
        self.warnings: list[str] = []
        os.makedirs(os.path.dirname(log_path), exist_ok=True)
        self.fh = open(log_path, "w")

    def record(self, text: str) -> None:
        self.fh.write(text)
        if not text.endswith("\n"):
            self.fh.write("\n")
        self.fh.flush()

    def ok(self, text: str) -> None:
        line = f"PASS {text}"
        print(line)
        self.record(line)
        self.passed += 1

    def fail(self, text: str) -> None:
        line = f"FAIL {text}"
        print(line, file=sys.stderr)
        self.record(line)
        self.failures.append(text)

    def warn(self, text: str) -> None:
        line = f"WARN {text}"
        print(line)
        self.record(line)
        self.warnings.append(text)

    def close(self) -> None:
        self.fh.close()


def expect(res: Result, cond: bool, text: str) -> None:
    if cond:
        res.ok(text)
    else:
        res.fail(text)


class HttpHandler(http.server.BaseHTTPRequestHandler):
    requested = []

    def do_GET(self):  # noqa: N802
        type(self).requested.append(self.path)
        self.send_response(200)
        self.send_header("Content-Type", "text/plain")
        self.send_header("Content-Length", str(len(BODY)))
        self.send_header("Connection", "close")
        self.end_headers()
        self.wfile.write(BODY)

    def log_message(self, fmt, *args):
        sys.stderr.write("http: " + (fmt % args) + "\n")


def start_http() -> tuple[http.server.ThreadingHTTPServer, int]:
    srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), HttpHandler)
    thread = threading.Thread(target=srv.serve_forever, daemon=True)
    thread.start()
    return srv, srv.server_address[1]


def run_mode(res: Result, mode: str) -> None:
    image = IMAGE_UEFI if mode == "uefi" else IMAGE_BIOS
    if mode == "uefi" and not os.path.exists(OVMF):
        res.fail("virtio-net UEFI: OVMF firmware missing")
        return
    srv, port = start_http()
    HttpHandler.requested.clear()
    try:
        q = Qemu(
            image,
            mode=mode,
            devices=[
                "-netdev",
                "user,id=n0",
                "-device",
                "virtio-net-pci,netdev=n0,disable-legacy=on",
            ],
            log_path=os.path.join(BUILD, f"virtio-net-{mode}-qemu.log"),
        )
        try:
            q.start()
            boot = q.boot()
            res.record(f"### {mode} boot\n" + boot)
            expect(
                res,
                "net: virtio-net at PCI 00:02.0" in boot,
                f"virtio-net {mode}: modern PCI probe and boot marker",
            )
            expect(
                res,
                "link up" in boot and MAC_RE.search(boot) is not None,
                f"virtio-net {mode}: device MAC and link-up status",
            )
            if mode == "uefi":
                expect(
                    res,
                    "virtio: high BAR" in boot,
                    f"virtio-net uefi: BAR mapped through the supervisor PCD/NX high window",
                )

            out = q.run("net")
            res.record("\n### net\n" + out)
            expect(
                res,
                "link up" in out and "10.0.2.15" in out,
                f"virtio-net {mode}: net command reports link and static IPv4",
            )
            expect(
                res,
                MAC_RE.search(out) is not None
                and re.search(r"rx\s+\d+ packets", out) is not None
                and re.search(r"tx\s+\d+ packets", out) is not None,
                f"virtio-net {mode}: MAC and RX/TX counters visible",
            )

            out = q.run("dhcp", 300)
            res.record("\n### dhcp\n" + out)
            expect(
                res,
                "DHCP-OK" in out and "10.0.2.15" in out,
                f"virtio-net {mode}: DHCP DISCOVER/OFFER/REQUEST/ACK lease",
            )

            out = q.run("net")
            res.record("\n### net after dhcp\n" + out)
            expect(
                res,
                "dhcp leased" in out,
                f"virtio-net {mode}: lease reflected in net state",
            )

            out = q.run("ping 10.0.2.2", 300)
            res.record("\n### ping\n" + out)
            replies = len(
                re.findall(r"32 bytes from 10\.0\.2\.2: icmp_seq=\d+", out)
            )
            expect(
                res,
                replies == 3
                and "3 packets transmitted, 3 received, 0% packet loss" in out,
                f"virtio-net {mode}: ICMP echo 3/3 over virtio RX/TX",
            )

            out = q.run(f"http http://10.0.2.2:{port}/", 300)
            res.record("\n### http\n" + out)
            expect(
                res,
                "FERUM-VIRTIO-NET-OK" in out
                and re.search(r"HTTP/1\.[01] 200", out) is not None,
                f"virtio-net {mode}: TCP/HTTP 200 through the polled stack",
            )
            expect(
                res,
                "/" in HttpHandler.requested,
                f"virtio-net {mode}: host HTTP server observed the guest request",
            )

            out = q.run("ping6 ::1", 300)
            res.record("\n### ping6 ::1\n" + out)
            v6 = len(re.findall(r"32 bytes from ::1: icmp6_seq=\d+", out))
            expect(
                res,
                v6 == 3
                and "3 packets transmitted, 3 received, 0% packet loss" in out,
                f"virtio-net {mode}: IPv6 loopback unaffected (3/3 ICMPv6)",
            )

            out = q.run("net")
            res.record("\n### net final\n" + out)
            rx = re.search(r"rx\s+(\d+) packets, (\d+) bytes", out)
            tx = re.search(r"tx\s+(\d+) packets, (\d+) bytes", out)
            expect(
                res,
                rx is not None
                and tx is not None
                and int(rx.group(1)) > 0
                and int(tx.group(1)) > 0,
                f"virtio-net {mode}: final counters rx={rx.group(1) if rx else '?'} tx={tx.group(1) if tx else '?'}",
            )

            try:
                qmp = q.qmp_connect()
                devs = qmp.devices()
                res.record("\n### qmp devices\n" + repr(devs))
                path = None
                for d in devs:
                    if d.get("name") == "virtio-net":
                        path = d.get("path")
                        break
                if path is None:
                    raise TestError("QMP cannot find virtio-net")
                st = qmp.status(path)
                q0 = qmp.queue_status(path, 0)
                q1 = qmp.queue_status(path, 1)
                res.record("\n### qmp status\n" + repr(st))
                res.record("\n### qmp rx queue\n" + repr(q0))
                res.record("\n### qmp tx queue\n" + repr(q1))
                feats = feature_names(st)
                bits = status_bits(st)
                expect(
                    res,
                    "VIRTIO_F_VERSION_1" in feats
                    and "VIRTIO_NET_F_MAC" in feats
                    and "VIRTIO_NET_F_STATUS" in feats,
                    f"virtio-net {mode}: QMP guest features are VERSION_1/MAC/STATUS",
                )
                expect(
                    res,
                    "VIRTIO_NET_F_MRG_RXBUF" not in feats
                    and "VIRTIO_NET_F_CSUM" not in feats
                    and "VIRTIO_NET_F_GUEST_TSO4" not in feats,
                    f"virtio-net {mode}: no mergeable-RX/checksum/TSO features claimed",
                )
                expect(
                    res,
                    "VIRTIO_CONFIG_S_DRIVER_OK" in bits
                    and "VIRTIO_CONFIG_S_NEEDS_RESET" not in bits
                    and not st.get("broken"),
                    f"virtio-net {mode}: QMP DRIVER_OK, not broken, no NEEDS_RESET",
                )
                expect(
                    res,
                    q0.get("vring-num") == 64
                    and q0.get("used-idx", 0) > 0
                    and q1.get("vring-num") == 64
                    and q1.get("used-idx", 0) > 0,
                    f"virtio-net {mode}: QMP RX used-idx={q0.get('used-idx')} TX used-idx={q1.get('used-idx')}",
                )
            except TestError as exc:
                res.fail(f"virtio-net {mode}: QMP evidence unavailable: {exc}")

            q.shutdown()
        finally:
            q.close()
    finally:
        srv.shutdown()
        srv.server_close()


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--mode", choices=("bios", "uefi", "both"), default="both")
    ap.add_argument("--log", default=os.path.join(BUILD, "virtio-net.log"))
    args = ap.parse_args()
    os.makedirs(BUILD, exist_ok=True)
    res = Result(args.log)
    try:
        if args.mode in ("bios", "both"):
            run_mode(res, "bios")
        if args.mode in ("uefi", "both"):
            run_mode(res, "uefi")
    except TestError as exc:
        res.fail(str(exc))
    except KeyboardInterrupt:
        res.fail("interrupted")
    finally:
        res.close()
    print(f"SUMMARY: {res.passed} PASS, {len(res.failures)} FAIL, {len(res.warnings)} WARN")
    if res.failures:
        for f in res.failures:
            print(f"  FAILED: {f}", file=sys.stderr)
        return 1
    print("VIRTIO-NET-ALL-PASS")
    return 0


if __name__ == "__main__":
    sys.exit(main())
