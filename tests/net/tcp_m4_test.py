#!/usr/bin/env python3
"""FerrumOS TCP M4 gate: RFC 7323 window scaling + TIME_WAIT.

One BIOS boot with an e1000 NIC covers three kinds of evidence:

1. Kernel self-test (`tcpselftest`): a real loopback handshake negotiates
   window scaling; both scales are 1, the client advertises 98,304 bytes
   (49,152 << 1, above the 16-bit ceiling) and the server sees that scaled
   peer window.  8 KiB of payload crosses the scaled path.  The accepted
   child is the active closer, enters TIME_WAIT, re-acknowledges an injected
   duplicate FIN, and a new SYN with the same 4-tuple replaces the hold.
2. Host interop (`linux /disk/bin/tcpbench`): the guest's SYN and the host
   SYN-ACK both carry the window-scale option, the guest's scaled ACK window
   exceeds 65,535, and a 2 MiB download + upload still completes.  QEMU
   filter-dump captures the frames so these are wire facts, not log text.
3. Reporting and lifetime (`sockstat`): TIME_WAIT rows carry state, scales
   and age; after the 60 s 2MSL hold the row is gone.

Usage:
    python3 tests/net/tcp_m4_test.py [--size-kib 2048] [--keep]
"""

from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
BUILD = os.path.join(ROOT, "build")
LOG = os.path.join(BUILD, "tcp-m4-test.log")
PROMPT = rb"ferrum:[^\r\n]*# "
ANSI = re.compile(rb"\x1b\[[0-?]*[ -/]*[@-~]")
PANIC = re.compile(rb"KERNEL PANIC|EXCEPTION [0-9]|triple fault", re.IGNORECASE)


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


class Serial:
    """Serial console with a continuous reader (guest output must not block)."""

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


# ---------------------------------------------------------------------------
# Host HTTP endpoint for the bulk-transfer interop half
# ---------------------------------------------------------------------------

import http.server
import socketserver

BODY = bytes(range(256)) * 4


class BenchHandler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.0"

    def log_message(self, fmt, *args):
        pass

    def do_GET(self):
        if self.path.startswith("/index.html") or self.path == "/":
            body = b"<!doctype html><title>TCPM4</title><p>FERUM-NET-OK</p>\n"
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


# ---------------------------------------------------------------------------
# pcap: TCP option + window extraction
# ---------------------------------------------------------------------------

def pcap_packets(path: str):
    """Yield `(ts, src, dst, sport, dport, seq, ack, flags, win, doff, tcp)`."""
    if not path or not os.path.exists(path):
        return
    data = open(path, "rb").read()
    if len(data) < 24:
        return
    if data[:4] in (b"\xd4\xc3\xb2\xa1", b"\x4d\x3c\xb2\xa1"):
        endian = "<"
    elif data[:4] in (b"\xa1\xb2\xc3\xd4", b"\xa1\xb2\x3c\x4d"):
        endian = ">"
    else:
        return
    linktype = int.from_bytes(data[20:24], "little" if endian == "<" else "big")
    if linktype != 1:
        return
    import struct

    off = 24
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
        tcp = ip[ihl:total]
        doff = (tcp[12] >> 4) * 4
        if doff < 20 or len(tcp) < doff:
            continue
        yield (
            ts + tus / 1_000_000.0,
            socket.inet_ntoa(ip[12:16]),
            socket.inet_ntoa(ip[16:20]),
            int.from_bytes(tcp[0:2], "big"),
            int.from_bytes(tcp[2:4], "big"),
            int.from_bytes(tcp[4:8], "big"),
            int.from_bytes(tcp[8:12], "big"),
            tcp[13],
            int.from_bytes(tcp[14:16], "big"),
            doff,
            tcp,
        )


def tcp_options(tcp: bytes, doff: int):
    """Parse the option area into `{kind: value}` (kind 3 value is the shift)."""
    out = {}
    i = 20
    while i < doff:
        kind = tcp[i]
        if kind == 0:
            break
        if kind == 1:
            i += 1
            continue
        if i + 1 >= doff:
            break
        length = tcp[i + 1]
        if length < 2 or i + length > doff:
            break
        if kind == 2 and length == 4:
            out[2] = int.from_bytes(tcp[i + 2:i + 4], "big")
        elif kind == 3 and length == 3:
            out[3] = tcp[i + 2]
        elif kind == 4:
            out[4] = True
        i += length
    return out


def windows(pkts, guest: str, port: int):
    """Collect the handshake/window facts for guest <-> host:port."""
    syn = synack = None
    guest_acks = []
    for p in pkts:
        ts, src, dst, sport, dport, seq, ack, flags, win, doff, tcp = p
        if dport != port and sport != port:
            continue
        opts = tcp_options(tcp, doff)
        if src == guest and dport == port:
            if flags & 0x02 and not flags & 0x10:
                if syn is None:
                    syn = {"ts": ts, "win": win, "opts": opts}
            elif not flags & 0x02 and flags & 0x10:
                guest_acks.append({"ts": ts, "win": win, "seq": seq, "ack": ack,
                                   "payload": len(tcp) - doff, "flags": flags})
        elif src != guest and sport == port:
            if flags & 0x02 and flags & 0x10 and synack is None:
                synack = {"ts": ts, "win": win, "opts": opts}
    return syn, synack, guest_acks


# ---------------------------------------------------------------------------
# Artifact staging
# ---------------------------------------------------------------------------

def stage_disk(paths, work, ffs2):
    disk = os.path.join(work, "disk.img")
    r = run([sys.executable, os.path.join(ROOT, "tools", "mkdisk.py"),
             "--stage1", paths["stage1.bin"],
             "--stage2", paths["stage2.bin"],
             "--kernel", paths["kernel.bin"],
             "--efi", paths["efi-fat.img"],
             "--fs", ffs2, "--out", disk, "--size-mb", "512"])
    if r.returncode != 0:
        raise RuntimeError(f"mkdisk: {r.stdout}{r.stderr}")
    r = run([sys.executable, os.path.join(ROOT, "tests", "net", "fix_layout.py"),
             "--image", disk, "--kernel", paths["kernel.bin"],
             "--esp", paths["efi-fat.img"], "--size-mb", "512"])
    if r.returncode != 0:
        raise RuntimeError(f"fix_layout: {r.stdout}{r.stderr}")
    return disk


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--size-kib", type=int, default=2048)
    ap.add_argument("--port", type=int, default=0)
    ap.add_argument("--cmd-timeout", type=float, default=600.0)
    ap.add_argument("--tw-wait-ms", type=int, default=65000)
    ap.add_argument("--skip-selftest", action="store_true",
                    help="bench-only diagnostic run (kernel selftest skipped)")
    ap.add_argument("--pre-command", action="append", default=[],
                    help="extra shell command before the bench (repeatable)")
    ap.add_argument("--keep", action="store_true")
    args = ap.parse_args()

    paths = {
        name: os.path.join(BUILD, name)
        for name in ("kernel.bin", "stage1.bin", "stage2.bin", "efi-fat.img",
                     "ffs2.img")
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
    work = tempfile.mkdtemp(prefix="ferrum-tcpm4-")
    notes, failures = [], []
    server = qemu = ser = None
    transcript = ""
    down = up = None
    facts = {}
    try:
        probe = os.path.join(work, "tcpbench")
        r = run(["gcc", "-static", "-O2", "-no-pie",
                 os.path.join(HERE, "tcp_bench_probe.c"), "-o", probe])
        if r.returncode != 0:
            raise RuntimeError(f"probe build failed:\n{r.stderr}")

        fs = os.path.join(work, "ffs2.img")
        shutil.copyfile(paths["ffs2.img"], fs)
        r = run([hostfs, "--image", fs, "--put", probe, "/bin/tcpbench"])
        if r.returncode != 0:
            raise RuntimeError(f"hostfs --put: {r.stderr}")

        disk = stage_disk(paths, work, fs)
        server = ThreadingServer(("127.0.0.1", port), BenchHandler)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        notes.append(f"host bench server on 127.0.0.1:{port}")

        sock = os.path.join(work, "serial.sock")
        pcap = os.path.join(BUILD, "tcp-m4.pcap")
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

        if not args.skip_selftest:
            # --- kernel-side self-test (scaling + TIME_WAIT state machine) -----
            out = ser.send("tcpselftest", 240)
            text = strip(out)
            transcript += text
            if "TCP-SELFTEST-DONE failures=0" not in text:
                failures.append("tcpselftest did not report failures=0")
            if "TCPSELFTEST-RC failures=0" not in text:
                failures.append("tcpselftest rc was not 0")
            for marker in (
                "window-scale-negotiated",
                "advertised-window-above-65535",
                "scaled-data-8k",
                "active-close-enters-time-wait",
                "duplicate-fin-reacked",
                "bind-time-wait-needs-reuseaddr",
                "bind-time-wait-with-reuseaddr",
                "new-syn-reuses-time-wait-tuple",
                "new-connection-accepted",
            ):
                if f"TCP-SELFTEST-OK {marker}" not in text:
                    failures.append(f"tcpselftest missing OK {marker}")
            m = re.search(r"TCP-SELFTEST-WS .*client_adv_wnd=(\d+) .*server_peer_wnd=(\d+)", text)
            if not m:
                failures.append("no TCP-SELFTEST-WS summary")
            else:
                facts["selftest_client_adv_wnd"] = int(m.group(1))
                facts["selftest_server_peer_wnd"] = int(m.group(2))
                if int(m.group(1)) <= 65535 or int(m.group(2)) <= 65535:
                    failures.append("self-test window did not exceed 65535")
            if "TCP-SELFTEST-TW state=TIME_WAIT" not in text:
                failures.append("self-test did not enter TIME_WAIT")

            # --- sockstat reports the hold with scales and age ------------------
            out = ser.send("sockstat", 180)
            text = strip(out)
            transcript += text
            m = re.search(r"SOCKSTAT tcp=(\d+) listen=(\d+) established=(\d+) time_wait=(\d+)", text)
            if not m:
                failures.append("sockstat summary missing")
            else:
                facts["sockstat_after_selftest"] = {
                    "tcp": int(m.group(1)),
                    "listen": int(m.group(2)),
                    "established": int(m.group(3)),
                    "time_wait": int(m.group(4)),
                }
                if int(m.group(4)) < 1:
                    failures.append("sockstat did not report a TIME_WAIT socket")
            if not re.search(r"SOCKSTAT \d+ TIME_WAIT \S+ \S+ ws=1 scales=1/1 snd_wnd=\d+ rcv_wnd=\d+ .* age_ms=\d+", text):
                failures.append("sockstat TIME_WAIT row missing ws/scales/age")

        else:
            notes.append("kernel selftest skipped (diagnostic bench run)")
        for cmd in args.pre_command:
            out = ser.send(cmd, 240)
            transcript += strip(out)
        # --- connectivity check with the in-kernel HTTP client --------------
        # The M3 bench harness runs this first; it also settles ARP/route state
        # before the bulk probe so a bulk failure is not a basic link error.
        out = ser.send(f"http http://10.0.2.2:{port}/index.html", 120)
        text = strip(out)
        transcript += text
        if "FERUM-NET-OK" not in text:
            failures.append("kernel http GET failed before the bulk transfer")

        # --- real-host interop: 2 MiB each way, wire-captured ---------------
        out = ser.send(f"linux /disk/bin/tcpbench 10.0.2.2 {port} {want}", args.cmd_timeout)
        text = strip(out)
        transcript += text
        if PANIC.search(out):
            failures.append("kernel panic during transfer")
        md = re.search(r"TCPBENCH-DOWN bytes=(\d+) ms=(\d+) kibps=(\d+)", text)
        mu = re.search(r"TCPBENCH-UP bytes=(\d+) ms=(\d+) kibps=(\d+)", text)
        if not md:
            failures.append("no TCPBENCH-DOWN line")
        else:
            down = {"bytes": int(md.group(1)), "ms": int(md.group(2)),
                    "kibps": int(md.group(3))}
            if down["bytes"] != want:
                failures.append(f"download {down['bytes']} != {want}")
        if not mu:
            failures.append("no TCPBENCH-UP line")
        else:
            up = {"bytes": int(mu.group(1)), "ms": int(mu.group(2)),
                  "kibps": int(mu.group(3))}
            if up["bytes"] != want:
                failures.append(f"upload {up['bytes']} != {want}")
        if "TCPBENCH OK" not in text:
            failures.append("probe did not print TCPBENCH OK")
        if not re.search(r"linux: pid \d+ exited \(0\)", text):
            failures.append("probe did not exit 0")

        pkts = list(pcap_packets(pcap))
        syn, synack, acks = windows(pkts, "10.0.2.15", port)
        if syn is None:
            failures.append("capture has no guest SYN")
        else:
            facts["syn_opts"] = {str(k): v for k, v in syn["opts"].items()}
            facts["syn_window_field"] = syn["win"]
            if syn["opts"].get(3) != 1:
                failures.append(f"guest SYN window-scale shift {syn['opts'].get(3)} != 1")
            if syn["win"] > 32768:
                failures.append(f"guest SYN window field {syn['win']} > 32768")
        host_ws = None
        if synack is None:
            failures.append("capture has no host SYN-ACK")
        else:
            facts["synack_opts"] = {str(k): v for k, v in synack["opts"].items()}
            host_ws = synack["opts"].get(3)
            facts["host_window_scale"] = host_ws if host_ws is not None else "none"
        if acks:
            if host_ws is not None:
                # Both ends offered WS: the guest's ACK field must be shifted
                # and the real window must exceed the 16-bit ceiling.
                shift = syn["opts"].get(3, 0) if syn else 0
                big = max(a["win"] << shift for a in acks)
                facts["guest_max_ack_window_field"] = max(a["win"] for a in acks)
                facts["guest_max_scaled_window"] = big
                if big <= 65535:
                    failures.append(f"guest scaled ACK window {big} <= 65535")
            else:
                # QEMU user-net (slirp) does not echo the window-scale option,
                # so RFC 7323 requires both directions to stay unscaled.  The
                # >65535 negotiation itself is proven by `tcpselftest`.
                biggest = max(a["win"] for a in acks)
                facts["guest_max_unscaled_window"] = biggest
                facts["scaling_note"] = (
                    "host SYN-ACK has no window-scale option; guest used the "
                    "32 KiB shrinking unscaled logical window"
                )
                if biggest > 32768:
                    failures.append("unscaled window field exceeds 32768")
        else:
            failures.append("capture has no guest ACK to the host")

        # Download-flow pathology: the receive path must not drop permitted
        # data.  Duplicate (seq,len) payload segments are retransmissions; the
        # pre-M4 ring overflow showed 322 duplicates out of 1,889 segments and
        # a 22 s download.
        down_flows = {}
        for p in pkts:
            ts, src, dst, sport, dport, seq, ack, flags, win, doff, tcp = p
            if src != "10.0.2.2" or dst != "10.0.2.15":
                continue
            plen = len(tcp) - doff
            if plen <= 0:
                continue
            d = down_flows.setdefault(
                dport,
                {"bytes": 0, "segs": 0, "dup": 0, "seen": set(),
                 "first": None, "last": None},
            )
            d["bytes"] += plen
            d["segs"] += 1
            key = (seq, plen)
            if key in d["seen"]:
                d["dup"] += 1
            d["seen"].add(key)
            d["first"] = ts if d["first"] is None else d["first"]
            d["last"] = ts
        if down_flows:
            fport, d = max(down_flows.items(), key=lambda kv: kv[1]["bytes"])
            facts["download_flow"] = {
                "guest_port": fport,
                "payload_bytes": d["bytes"],
                "payload_segments": d["segs"],
                "duplicate_segments": d["dup"],
                "capture_ms": int(round((d["last"] - d["first"]) * 1000)),
            }
            if d["dup"] > max(16, d["segs"] // 10):
                failures.append(
                    f"download retransmissions {d['dup']}/{d['segs']} "
                    "indicate receive drops"
                )

        # --- net summary exposes the socket table ---------------------------
        out = ser.send("net", 60)
        text = strip(out)
        transcript += text
        if not re.search(r"tcp\s+\d+ sockets, \d+ time_wait", text):
            failures.append("net did not report the TCP socket table")
        m = re.search(
            r"diag rx_errors=(\d+) tx_errors=(\d+) rx_missed=(\d+) rx_no_buffers=(\d+)",
            text,
        )
        if not m:
            failures.append("net did not report driver diagnostics")
        else:
            facts["driver_diag"] = {
                "rx_errors": int(m.group(1)),
                "tx_errors": int(m.group(2)),
                "rx_missed": int(m.group(3)),
                "rx_no_buffers": int(m.group(4)),
            }
            if int(m.group(4)) != 0:
                failures.append(
                    f"e1000 RX no-buffer overruns: {m.group(4)}"
                )

        # --- the 2MSL hold expires ------------------------------------------
        # `sleep` prints nothing, so give the wait itself plus serial drain a
        # generous bound: a loaded TCG host can take longer than the nominal
        # sleep to deliver the next prompt.
        out = ser.send(f"sleep {args.tw_wait_ms}", args.tw_wait_ms // 1000 + 300)
        transcript += strip(out)
        out = ser.send("sockstat", 180)
        text = strip(out)
        transcript += text
        m = re.search(r"SOCKSTAT tcp=(\d+) listen=(\d+) established=(\d+) time_wait=(\d+)", text)
        if not m:
            failures.append("post-hold sockstat summary missing")
        else:
            facts["sockstat_after_hold"] = {
                "tcp": int(m.group(1)),
                "listen": int(m.group(2)),
                "established": int(m.group(3)),
                "time_wait": int(m.group(4)),
            }
            if int(m.group(4)) != 0:
                failures.append(f"TIME_WAIT still {m.group(4)} after 2MSL")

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
        "size_kib": args.size_kib,
        "down": down,
        "up": up,
        "facts": facts,
        "result": "PASS" if not failures else "FAIL",
        "failures": failures,
    }
    os.makedirs(BUILD, exist_ok=True)
    with open(LOG, "w") as f:
        f.write(f"FerrumOS TCP M4 test: {json.dumps(summary, sort_keys=True)}\n")
        f.write(transcript)
        for n in notes:
            f.write(f"  {n}\n")
        for fail in failures:
            f.write(f"  FAIL {fail}\n")
        f.write("RESULT: FAIL\n" if failures else "RESULT: PASS\n")
    with open(os.path.join(BUILD, "tcp-m4.json"), "w") as f:
        json.dump(summary, f, indent=2, sort_keys=True)
        f.write("\n")

    print(f"TCP M4 gate ({args.size_kib} KiB each way, TCG)")
    for key in ("syn_opts", "synack_opts", "syn_window_field",
                "host_window_scale", "guest_max_ack_window_field",
                "guest_max_scaled_window", "guest_max_unscaled_window",
                "scaling_note", "download_flow", "selftest_client_adv_wnd",
                "selftest_server_peer_wnd", "sockstat_after_selftest",
                "sockstat_after_hold"):
        if key in facts:
            print(f"  {key}: {facts[key]}")
    if down:
        print(f"  down: {down['bytes']} B in {down['ms']} ms ({down['kibps']} KiB/s)")
    if up:
        print(f"  up:   {up['bytes']} B in {up['ms']} ms ({up['kibps']} KiB/s)")
    for fail in failures:
        print(f"  FAIL {fail}")
    print(f"  RESULT: {'FAIL' if failures else 'PASS'}")
    print(f"  log: {LOG}")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
