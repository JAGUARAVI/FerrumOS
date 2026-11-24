#!/usr/bin/env python3
"""FerrumOS TCP bulk-transfer probe (QEMU TCG, e1000, Linux ABI probe).

Builds the static glibc `tcp_bench_probe.c`, injects it as /bin/tcpbench into
a copy of the FerrumFS image, boots the BIOS image and runs:

    linux /disk/bin/tcpbench 10.0.2.2 <port> <bytes>

The host serves `GET /big?bytes=N` with exactly N body bytes and accepts
`POST /sink` with a Content-Length body.  The probe reports wall-clock
milliseconds for a full N-byte download and upload, so the same workload can
be compared before/after a kernel networking change.

`--artifacts DIR` boots a saved build (kernel.bin/stage1.bin/stage2.bin/
efi-fat.img/ferrumfs.img) instead of the live `build/` tree, which is how the
before/after A/B is taken from a single worktree.

Usage:
    python3 tests/net/tcp_bench_test.py --label before
    python3 tests/net/tcp_bench_test.py --artifacts build/ab-before --label before
"""

from __future__ import annotations

import argparse
import http.server
import json
import os
import re
import shutil
import socket
import socketserver
import struct
import subprocess
import sys
import tempfile
import threading
import time

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
BUILD = os.path.join(ROOT, "build")
LOG = os.path.join(BUILD, "net-tcp-bench.log")
PROMPT = rb"ferrum:[^\r\n]*# "
ANSI = re.compile(rb"\x1b\[[0-?]*[ -/]*[@-~]")
PANIC = re.compile(rb"KERNEL PANIC|EXCEPTION [0-9]|triple fault", re.IGNORECASE)

BODY = bytes(range(256)) * 4  # 1 KiB pattern, repeated


def strip(data: bytes) -> str:
    return ANSI.sub(b"", data).decode("utf-8", "replace").replace("\r", "")


def run(cmd, **kw):
    return subprocess.run(cmd, capture_output=True, text=True, check=False, **kw)


class BenchHandler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.0"

    def log_message(self, fmt, *args):  # keep the host log quiet
        pass

    def do_GET(self):
        if self.path.startswith("/index.html") or self.path == "/":
            body = b"<!doctype html><title>TCPBENCH</title><p>FERUM-NET-OK</p>\n"
            self.send_response(200)
            self.send_header("Content-Type", "text/html")
            self.send_header("Content-Length", str(len(body)))
            self.send_header("Connection", "close")
            self.end_headers()
            self.wfile.write(body)
            self.close_connection = True
            return
        if not self.path.startswith("/big"):
            self.send_error(404)
            return
        m = re.search(r"bytes=(\d+)", self.path)
        want = int(m.group(1)) if m else 0
        if want <= 0:
            self.send_error(400)
            return
        self.send_response(200)
        self.send_header("Content-Type", "application/octet-stream")
        self.send_header("Content-Length", str(want))
        self.send_header("Connection", "close")
        self.end_headers()
        left = want
        try:
            while left > 0:
                chunk = BODY if left >= len(BODY) else BODY[:left]
                self.wfile.write(chunk)
                left -= len(chunk)
        except (BrokenPipeError, ConnectionResetError):
            pass
        self.close_connection = True

    def do_POST(self):
        if not self.path.startswith("/sink"):
            self.send_error(404)
            return
        n = int(self.headers.get("Content-Length", "0"))
        got = 0
        while got < n:
            b = self.rfile.read(min(65536, n - got))
            if not b:
                break
            got += len(b)
        body = f"SINK-OK {got}\n".encode()
        try:
            self.send_response(200)
            self.send_header("Content-Type", "text/plain")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
        except (BrokenPipeError, ConnectionResetError):
            pass
        self.close_connection = True


class ThreadingServer(socketserver.ThreadingMixIn, http.server.HTTPServer):
    daemon_threads = True
    allow_reuse_address = True


class Serial:
    def __init__(self, path: str):
        deadline = time.time() + 30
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
        return b""

    def send(self, text: str, timeout=300.0):
        self.sock.sendall(text.encode() + b"\n")
        return self.wait(PROMPT, timeout)

    def close(self):
        self.stop.set()
        try:
            self.reader.join(timeout=2)
        except RuntimeError:
            pass
        try:
            self.sock.close()
        except OSError:
            pass


def free_port() -> int:
    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    p = s.getsockname()[1]
    s.close()
    return p


def kill(proc):
    if proc is None:
        return
    try:
        proc.terminate()
        proc.wait(5)
    except Exception:
        try:
            proc.kill()
        except Exception:
            pass


def pcap_flows(path: str):
    """Parse the classic pcap written by QEMU filter-dump.

    Returns per-flow (first/last timestamp, payload byte extents per
    direction).  The guest clock is not trustworthy under TCG starvation, so
    throughput is computed from the host's capture timestamps.
    """
    if not path or not os.path.exists(path):
        return []
    data = open(path, "rb").read()
    if len(data) < 24:
        return []
    if data[:4] in (b"\xd4\xc3\xb2\xa1", b"\x4d\x3c\xb2\xa1"):
        endian = "<"
    elif data[:4] in (b"\xa1\xb2\xc3\xd4", b"\xa1\xb2\x3c\x4d"):
        endian = ">"
    else:
        return []
    linktype = struct.unpack(endian + "I", data[20:24])[0]
    if linktype != 1:
        return []
    off = 24
    flows = {}
    while off + 16 <= len(data):
        ts, tus, incl, _orig = struct.unpack(endian + "IIII", data[off:off + 16])
        off += 16
        frame = data[off:off + incl]
        off += incl
        if len(frame) < 34 or frame[12:14] != b"\x08\x00":
            continue
        ip = frame[14:]
        if ip[0] >> 4 != 4:
            continue
        ihl = (ip[0] & 0xF) * 4
        total = int.from_bytes(ip[2:4], "big")
        if ip[9] != 6 or ihl < 20 or total < ihl + 20 or len(ip) < total:
            continue
        t = ts + tus / 1_000_000.0
        src = socket.inet_ntoa(ip[12:16])
        dst = socket.inet_ntoa(ip[16:20])
        tcp = ip[ihl:total]
        sport = int.from_bytes(tcp[0:2], "big")
        dport = int.from_bytes(tcp[2:4], "big")
        doff = (tcp[12] >> 4) * 4
        if doff < 20 or len(tcp) < doff:
            continue
        seq = int.from_bytes(tcp[4:8], "big")
        plen = len(tcp) - doff
        key = tuple(sorted([(src, sport), (dst, dport)]))
        fl = flows.setdefault(key, {"dirs": {}, "first": t, "last": t})
        fl["last"] = t
        d = fl["dirs"].setdefault((src, sport), {
            "base": None, "maxend": 0, "first_payload": None,
            "last_payload": None, "payload_packets": 0,
        })
        if d["base"] is None:
            d["base"] = seq
        rel = (seq - d["base"]) & 0xFFFFFFFF
        if rel > 0x80000000:
            rel = 0
        if plen > 0:
            d["payload_packets"] += 1
            if d["first_payload"] is None:
                d["first_payload"] = t
            d["last_payload"] = t
            d["maxend"] = max(d["maxend"], rel + plen)
    return [dict(k) for k in flows.values()]


def pcap_transfer(flows, want: int):
    """Pick the flow that moved `want` bytes and report both directions."""
    out = {}
    for fl in flows:
        for (ip, port), d in fl["dirs"].items():
            if d["maxend"] < want:
                continue
            # Tolerance for a short trailing segment (< MSS).
            if d["maxend"] > want + 1500:
                continue
            if d["payload_packets"] == 0 or d["first_payload"] is None:
                continue
            ms = max(1, int(round((d["last_payload"] - d["first_payload"]) * 1000)))
            kibps = want // ms
            if ip == "10.0.2.15":
                out.setdefault("up", {"ms": ms, "kibps": kibps,
                                      "packets": d["payload_packets"]})
            else:
                out.setdefault("down", {"ms": ms, "kibps": kibps,
                                        "packets": d["payload_packets"]})
    return out


def parse_transfer(text: str, tag: str):
    m = re.search(rf"TCPBENCH-{tag} bytes=(\d+) ms=(\d+) kibps=(\d+)", text)
    if not m:
        return None
    return {
        "bytes": int(m.group(1)),
        "ms": int(m.group(2)),
        "kibps": int(m.group(3)),
    }


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--artifacts", default=None,
                    help="directory with kernel.bin/stage1.bin/stage2.bin/"
                         "efi-fat.img/ferrumfs.img (default: build/)")
    ap.add_argument("--label", default="run")
    ap.add_argument("--size-kib", type=int, default=2048,
                    help="transfer size in KiB for each direction")
    ap.add_argument("--port", type=int, default=0)
    ap.add_argument("--cmd-timeout", type=float, default=600.0)
    ap.add_argument("--pcap", default=None,
                    help="capture guest-visible frames with QEMU filter-dump")
    ap.add_argument("--keep", action="store_true")
    args = ap.parse_args()

    art = args.artifacts or BUILD
    paths = {
        name: os.path.join(art, name)
        for name in ("kernel.bin", "stage1.bin", "stage2.bin", "efi-fat.img",
                     "ferrumfs.img")
    }
    for path in paths.values():
        if not os.path.exists(path):
            print(f"missing {path}; run `make` (and `make hostfs`)")
            return 2
    hostfs = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
    if not os.path.exists(hostfs):
        print("missing hostfs; run `make hostfs`")
        return 2
    if shutil.which("gcc") is None:
        print("missing gcc (static libc required)")
        return 2

    want = args.size_kib * 1024
    port = args.port or free_port()
    work = tempfile.mkdtemp(prefix="ferrum-tcpbench-")
    notes, failures = [], []
    server = qemu = ser = None
    transcript = ""
    down = up = None
    pcap_stats = {}
    try:
        probe = os.path.join(work, "tcpbench")
        r = run(["gcc", "-static", "-O2", "-no-pie",
                 os.path.join(HERE, "tcp_bench_probe.c"), "-o", probe])
        if r.returncode != 0:
            raise RuntimeError(f"probe build failed:\n{r.stderr}")

        fs = os.path.join(work, "ferrumfs.img")
        shutil.copyfile(paths["ferrumfs.img"], fs)
        r = run([hostfs, "--image", fs, "--put", probe, "/bin/tcpbench"])
        if r.returncode != 0:
            raise RuntimeError(f"hostfs --put: {r.stderr}")

        disk = os.path.join(work, "disk.img")
        r = run([sys.executable, os.path.join(ROOT, "tools", "mkdisk.py"),
                 "--stage1", paths["stage1.bin"],
                 "--stage2", paths["stage2.bin"],
                 "--kernel", paths["kernel.bin"],
                 "--efi", paths["efi-fat.img"],
                 "--fs", fs, "--out", disk, "--size-mb", "512"])
        if r.returncode != 0:
            raise RuntimeError(f"mkdisk: {r.stdout}{r.stderr}")
        r = run([sys.executable, os.path.join(ROOT, "tests", "net", "fix_layout.py"),
                 "--image", disk, "--kernel", paths["kernel.bin"],
                 "--esp", paths["efi-fat.img"], "--size-mb", "512"])
        if r.returncode != 0:
            raise RuntimeError(f"fix_layout: {r.stdout}{r.stderr}")

        server = ThreadingServer(("127.0.0.1", port), BenchHandler)
        t = threading.Thread(target=server.serve_forever, daemon=True)
        t.start()
        notes.append(f"host bench server on 127.0.0.1:{port}")

        sock = os.path.join(work, "serial.sock")
        pcap = args.pcap or os.path.join(BUILD, f"net-tcp-bench-{args.label}.pcap")
        os.makedirs(os.path.dirname(os.path.abspath(pcap)) or ".", exist_ok=True)
        qemu = subprocess.Popen(
            ["qemu-system-x86_64", "-M", "q35", "-cpu", "max", "-m", "1024",
             "-smp", "1", "-display", "none", "-no-reboot",
             "-netdev", "user,id=n0",
             "-device", "e1000,netdev=n0",
             "-object", f"filter-dump,id=f0,netdev=n0,file={pcap}",
             "-serial", f"unix:{sock},server=on,wait=on",
             "-drive", f"file={disk},format=raw,if=ide"],
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
            start_new_session=True)
        ser = Serial(sock)
        boot = ser.wait(PROMPT, 300)
        transcript += strip(boot)
        if not boot:
            raise RuntimeError("boot did not reach the prompt")
        if PANIC.search(boot):
            failures.append("kernel panic during boot")

        out = ser.send("net", 60)
        transcript += strip(out)

        # Sanity: the small kernel HTTP client must work in this boot before
        # the bulk probe, so a bulk failure is not a basic connectivity error.
        out = ser.send(f"http http://10.0.2.2:{port}/index.html", 120)
        transcript += strip(out)
        if "FERUM-NET-OK" not in strip(out):
            failures.append("kernel http GET failed before the bulk transfer")

        cmd = f"linux /disk/bin/tcpbench 10.0.2.2 {port} {want}"
        t0 = time.monotonic()
        out = ser.send(cmd, args.cmd_timeout)
        elapsed = time.monotonic() - t0
        text = strip(out)
        transcript += text
        if PANIC.search(out):
            failures.append("kernel panic during transfer")
        down = parse_transfer(text, "DOWN")
        up = parse_transfer(text, "UP")
        if down is None:
            failures.append("no TCPBENCH-DOWN line")
        elif down["bytes"] != want:
            failures.append(f"download {down['bytes']} != {want}")
        if up is None:
            failures.append("no TCPBENCH-UP line")
        elif up["bytes"] != want:
            failures.append(f"upload {up['bytes']} != {want}")
        if "TCPBENCH OK" not in text:
            failures.append("probe did not print TCPBENCH OK")
        if not re.search(r"linux: pid \d+ exited \(0\)", text):
            failures.append("probe did not exit 0")

        out = ser.send("net", 60)
        transcript += strip(out)
        counters = dict(re.findall(r"(rx|tx)\s+(\d+) packets", strip(out)))
        notes.append(f"guest counters: {counters}")

        # Host-timestamped rates from the capture: the guest CLOCK_MONOTONIC
        # loses ticks when TCG starves the vCPU, so the probe's own millisecond
        # numbers are reference only.
        pcap_stats = pcap_transfer(pcap_flows(pcap), want)
        transcript += "\n### pcap transfer: " + json.dumps(pcap_stats) + "\n"

        try:
            ser.sock.sendall(b"shutdown\n")
            time.sleep(0.5)
        except OSError:
            pass
        kill(qemu)
        qemu = None
    except Exception as exc:  # noqa: BLE001 - report the exact failure
        failures.append(str(exc))
    finally:
        if ser:
            ser.close()
        kill(qemu)
        if server:
            try:
                server.shutdown()
                server.server_close()
            except Exception:
                pass
        shutil.rmtree(work, ignore_errors=not args.keep)

    summary = {
        "label": args.label,
        "artifacts": art,
        "size_kib": args.size_kib,
        "down": down,
        "up": up,
        "pcap": pcap_stats,
        "elapsed_s": round(elapsed, 2) if "elapsed" in dir() else None,
        "result": "PASS" if not failures else "FAIL",
        "failures": failures,
    }
    os.makedirs(BUILD, exist_ok=True)
    with open(LOG, "w") as f:
        f.write(f"FerrumOS TCP bulk-transfer probe: {json.dumps(summary)}\n")
        f.write(transcript)
        for n in notes:
            f.write(f"  {n}\n")
        for fail in failures:
            f.write(f"  FAIL {fail}\n")
        f.write("RESULT: FAIL\n" if failures else "RESULT: PASS\n")
    with open(os.path.join(BUILD, f"net-tcp-bench-{args.label}.json"), "w") as f:
        json.dump(summary, f, indent=2, sort_keys=True)
        f.write("\n")

    print(f"TCP bulk transfer ({args.label}, {args.size_kib} KiB each way, TCG)")
    if down:
        print(f"  down: {down['bytes']} B in {down['ms']} ms "
              f"({down['kibps']} KiB/s)")
    if up:
        print(f"  up:   {up['bytes']} B in {up['ms']} ms "
              f"({up['kibps']} KiB/s)")
    if pcap_stats.get("down"):
        d = pcap_stats["down"]
        print(f"  pcap down: {d['ms']} ms, {d['kibps']} KiB/s, "
              f"{d['packets']} payload segments (host timestamps)")
    if pcap_stats.get("up"):
        u = pcap_stats["up"]
        print(f"  pcap up:   {u['ms']} ms, {u['kibps']} KiB/s, "
              f"{u['packets']} payload segments (host timestamps)")
    for n in notes:
        print(f"  {n}")
    for fail in failures:
        print(f"  FAIL {fail}")
    print(f"  RESULT: {'FAIL' if failures else 'PASS'}")
    print(f"  log: {LOG}")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
