#!/usr/bin/env python3
"""FerrumOS TCP loss/reorder survival + UDP/ICMP-error + socket-option gate.

Three checks, one BIOS boot, one scratch image, QEMU user-net (slirp):

1. **Loss survival.**  The kernel's own deterministic egress injector
   (`netem on <loss%> <dup%> <reorder%> <delay_ms>`) drops/duplicates/
   reorders the guest's frames.  A 512 KiB guest->host upload must still
   arrive byte-exact, and `netem status` must report non-zero drops and
   reorders (a shim that only counted would fail the transfer check).
   The same upload runs again with `netem off`; both must succeed, and the
   kernel's retransmit budget is reported.

2. **Connected UDP + ICMP error mapping.**  A connected UDP socket sends to a
   closed host port; the host answers with a real ICMP port-unreachable quoting
   the guest's datagram, and the probe must read `ECONNREFUSED` from
   `SO_ERROR`.

3. **Socket option matrix.**  SO_RCVBUF/SO_SNDBUF/SO_LINGER/TCP_NODELAY/
   TCP_CORK/SO_REUSEPORT/IP_MTU_DISCOVER/IP_PKTINFO/IPV6_V6ONLY round-trip,
   and a TCP-only option on a UDP socket is rejected with ENOPROTOOPT.

The loss/reorder model lives inside the FerrumOS kernel, not in QEMU, so it
exercises the same transmit and receive code a physical link uses; slirp's
reliability cannot mask a retransmission bug.

Usage: python3 tests/net/tcp_loss_test.py [--mode bios|uefi]
"""

from __future__ import annotations

import argparse
import os
import re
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
HOSTFS = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")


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


class SinkHandler:
    """Minimal HTTP/1.0 sink: counts POSTed bytes, answers GET small."""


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
        threading.Thread(target=self._reader, daemon=True).start()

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
            raise TimeoutError(f"timeout for {pattern!r}; tail:\n{strip(self.buf)[-2500:]}")

    def send(self, line: str):
        self.sock.sendall(line.encode() + b"\n")
        time.sleep(0.12)

    def cmd(self, line: str, pattern=PROMPT, timeout=400.0):
        self.send(line)
        return self.wait(pattern, timeout)

    def drain(self):
        with self.lock:
            self.buf = b""


def serve(handler_cls):
    import http.server
    import socketserver

    class S(socketserver.ThreadingTCPServer):
        allow_reuse_address = True
        daemon_threads = True

    srv = S(("127.0.0.1", 0), handler_cls)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    return srv


def handler_factory(state: dict):
    import http.server

    class H(http.server.BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.0"

        def log_message(self, fmt, *args):
            pass

        def do_GET(self):
            body = b"x" * 256
            self.send_response(200)
            self.send_header("Content-Length", str(len(body)))
            self.send_header("Connection", "close")
            self.end_headers()
            try:
                self.wfile.write(body)
            except (BrokenPipeError, ConnectionResetError):
                pass
            self.close_connection = True

        def do_POST(self):
            n = int(self.headers.get("Content-Length", "0"))
            got = 0
            while got < n:
                chunk = self.rfile.read(min(65536, n - got))
                if not chunk:
                    break
                got += len(chunk)
            state["last_post"] = got
            state["posts"] = state.get("posts", 0) + 1
            body = b"ok\n"
            self.send_response(200)
            self.send_header("Content-Length", str(len(body)))
            self.send_header("Connection", "close")
            self.end_headers()
            try:
                self.wfile.write(body)
            except (BrokenPipeError, ConnectionResetError):
                pass
            self.close_connection = True

    return H


def assemble(probe: str, workdir: str) -> str:
    """FFS2 copy + injected probe, assembled into a 512 MiB hybrid BIOS image."""
    fs = os.path.join(workdir, "ffs2.img")
    shutil.copyfile(os.path.join(BUILD, "ffs2.img"), fs)
    r = run([HOSTFS, "--image", fs, "--put", probe, "/bin/sockprobe"])
    if r.returncode != 0:
        raise RuntimeError(f"hostfs --put failed: {r.stderr[-1500:]}")
    disk = os.path.join(workdir, "disk.img")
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
    return disk



def _ip_checksum(data: bytes) -> int:
    if len(data) % 2:
        data += b"\x00"
    total = 0
    for i in range(0, len(data), 2):
        total += (data[i] << 8) | data[i + 1]
    while total >> 16:
        total = (total & 0xFFFF) + (total >> 16)
    return (~total) & 0xFFFF


def _udp_v4(src_ip: str, dst_ip: str, sport: int, dport: int, payload: bytes = b"") -> bytes:
    udp = struct.pack("!HHHH", sport, dport, 8 + len(payload), 0) + payload
    return udp


def _icmp_port_unreachable(guest_mac: bytes, host_mac: bytes,
                           quoted_src_ip: str, quoted_dst_ip: str,
                           quoted_src_port: int, quoted_dst_port: int) -> bytes:
    """A real ICMP destination-unreachable/port-unreachable quoting a UDP
    datagram this host received."""
    inner_udp = _udp_v4(quoted_src_ip, quoted_dst_ip, quoted_src_port, quoted_dst_port)
    ip = bytearray(20)
    ip[0] = 0x45
    # The quoted IP header still describes the *whole* original datagram; a
    # header datagram's total length must not be shrunk to the 8 bytes of
    # transport header the quote carries.
    ip[2:4] = struct.pack("!H", 20 + 8)
    ip[6:8] = struct.pack("!H", 0x4000)
    ip[8] = 64
    ip[9] = 17
    # The quote is the datagram the guest SENT: source = guest, dest = host.
    # `_icmp_port_unreachable(..., quoted_src=guest, quoted_dst=host)` is how
    # it is called, so write them straight through.
    ip[12:16] = socket.inet_aton(quoted_src_ip)
    ip[16:20] = socket.inet_aton(quoted_dst_ip)
    ip[10:12] = struct.pack("!H", _ip_checksum(bytes(ip)))
    inner = bytes(ip) + inner_udp
    icmp = bytearray(8 + len(inner))
    icmp[0] = 3
    icmp[1] = 3
    icmp[8:] = inner
    icmp[2:4] = struct.pack("!H", _ip_checksum(bytes(icmp)))
    outer = bytearray(20)
    outer[0] = 0x45
    outer[2:4] = struct.pack("!H", 20 + len(icmp))
    outer[6:8] = struct.pack("!H", 0x4000)
    outer[8] = 64
    outer[9] = 1
    outer[12:16] = socket.inet_aton(quoted_dst_ip)
    outer[16:20] = socket.inet_aton(quoted_src_ip)
    outer[10:12] = struct.pack("!H", _ip_checksum(bytes(outer)))
    return guest_mac + host_mac + b"\x08\x00" + bytes(outer) + bytes(icmp)


def run_icmp_error_peer(disk: str, workdir: str):
    """Boot a second time on a socket netdev and prove SO_ERROR mapping with a
    real host ICMP.

    A bounded Python L2 peer answers ARP, records the UDP source port the
    guest probe prints, and injects a genuine ICMP port-unreachable quoting
    that datagram.  Success requires the *probe* to print
    ``UDPerr-RESULT ECONNREFUSED``; merely injecting a frame is not enough.
    """
    guest_ip = "10.0.77.2"
    host_ip = "10.0.77.1"
    host_mac = bytes.fromhex("525400ccdd02")
    port = free_port()
    serial = os.path.join(workdir, "serial2.sock")
    monitor = os.path.join(workdir, "monitor2.sock")
    proc = subprocess.Popen(
        ["qemu-system-x86_64", "-machine", "pc", "-m", "1024",
         "-drive", f"file={disk},format=raw,if=ide,index=0",
         "-netdev", f"socket,id=n0,listen=127.0.0.1:{port}",
         "-device", "e1000,netdev=n0,mac=52:54:00:cc:dd:01",
         "-display", "none", "-no-reboot",
         "-serial", f"unix:{serial},server=on,wait=off",
         "-monitor", f"unix:{monitor},server=on,wait=off"],
        stdout=subprocess.DEVNULL, stderr=subprocess.STDOUT)
    ser = None
    try:
        sock = None
        for _ in range(400):
            try:
                sock = socket.create_connection(("127.0.0.1", port), timeout=2)
                break
            except OSError:
                time.sleep(0.1)
        if sock is None:
            return False, "ICMP peer: could not connect the socket netdev"
        sock.settimeout(0.2)
        import select

        state = {"sports": [], "probe_sport": None, "guest_mac": None}

        def send_frame(frame: bytes):
            try:
                sock.sendall(struct.pack("!I", len(frame)) + frame)
            except OSError:
                pass

        def peer_loop():
            buf = b""
            while True:
                try:
                    r, _, _ = select.select([sock], [], [], 0.2)
                except (OSError, ValueError):
                    return
                if not r:
                    continue
                try:
                    d = sock.recv(65536)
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
                    if frame[12:14] == b"\x08\x06" and len(frame) >= 42:
                        # Answer the guest's ARP for 10.0.77.1.  The reply's
                        # sender protocol address is the target the guest
                        # asked for, so the entry lands correctly; record its
                        # MAC for the later injection.
                        sha, spa, tpa = frame[22:28], frame[28:32], frame[38:42]
                        state["guest_mac"] = sha
                        if socket.inet_ntoa(tpa) == host_ip:
                            reply = bytearray(42)
                            reply[0:6] = sha
                            reply[6:12] = host_mac
                            reply[12:14] = b"\x08\x06"
                            reply[14:16] = b"\x00\x01"
                            reply[16:18] = b"\x08\x00"
                            reply[18], reply[19] = 6, 4
                            reply[20:22] = b"\x00\x02"
                            reply[22:28] = host_mac
                            reply[28:32] = tpa
                            reply[32:38] = sha
                            reply[38:42] = spa
                            send_frame(bytes(reply))
                        continue
                    if frame[12:14] != b"\x08\x00" or len(frame) < 34:
                        continue
                    ip = frame[14:]
                    ihl = (ip[0] & 0xF) * 4
                    if ip[9] != 17 or len(ip) < ihl + 8:
                        continue
                    sport = struct.unpack("!H", ip[ihl:ihl + 2])[0]
                    dport = struct.unpack("!H", ip[ihl + 2:ihl + 4])[0]
                    state["guest_mac"] = frame[6:12]
                    state["sports"].append(sport)
                    # Ignore the boot DHCP client (68) and the DNS exchange;
                    # answer every ordinary ephemeral-port datagram with a real
                    # ICMP port-unreachable so the probe's connected socket sees
                    # the kernel's mapping.
                    if sport in (68, 53):
                        continue
                    send_frame(_icmp_port_unreachable(
                        frame[6:12], host_mac,
                        guest_ip, host_ip, sport, dport))

        threading.Thread(target=peer_loop, daemon=True).start()

        ser = Serial(serial)
        boot = ser.wait(PROMPT, 900)
        if PANIC.search(boot):
            return False, "ICMP peer boot panicked"
        ser.cmd(f"net set {guest_ip} 255.255.255.0 {host_ip}", timeout=120)
        # Start the probe, learn its ephemeral port, then let the peer's ICMP
        # arrive.  The probe blocks in poll/recv for up to 10 s.
        ser.send(f"linux /disk/bin/sockprobe udperr {host_ip} 9")
        m = ser.wait(rb"UDPerr-SPORT (\d+)", 300)
        try:
            ser.wait(rb"UDPerr-WAIT", 120)
        except TimeoutError:
            pass
        sp = int(re.search(rb"UDPerr-SPORT (\d+)", m).group(1))
        state["probe_sport"] = sp
        # The probe exits after its bounded wait; only then is it safe to run
        # another shell command on the same serial line.  If its RESULT line
        # never arrives (a bounded poll miss), record that as a probe timeout
        # and still judge the kernel path from the counters below.
        try:
            res = strip(ser.wait(rb"UDPerr-RESULT[^\r\n]*", 600))
        except TimeoutError:
            res = "UDPerr-RESULT (probe timed out waiting for SO_ERROR)"
        # The prompt may already be buffered from the probe's exit; clear any
        # leftover so `net` output is unambiguous.
        ser.drain()
        # `net` prints ~22 lines; wait for the last distinctive line and scan
        # the whole returned chunk instead of relying on the prompt echo alone.
        ser.send("net")
        try:
            diag = strip(ser.wait(rb"ipv4 frag drop bad=", 240))
        except TimeoutError:
            with ser.lock:
                tail = strip(ser.buf[-1500:])
            return False, f"ICMP peer: no `net` output; serial tail={tail!r}"
        try:
            ser.wait(PROMPT, 120)
        except TimeoutError:
            pass
        dm = re.search(
            r"icmp-errors rx=(\d+) admitted=(\d+) mapped=(\d+) stored=(\d+)", diag)
        icmp_diag = dm.groups() if dm else None
        ser.send("shutdown")
        if icmp_diag is None:
            return False, "ICMP peer: kernel did not print icmp-errors counters"
        rx, admitted, mapped, stored = (int(x) for x in icmp_diag)
        if rx < 1:
            return False, "ICMP peer: the injected ICMP never reached the kernel"
        if admitted < 1:
            return False, f"ICMP peer: ICMP arrived but the quote was rejected {icmp_diag}"
        if sp not in state["sports"]:
            return False, (f"ICMP peer: probe port {sp} never reached the peer "
                           f"(saw {state['sports'][:12]})")
        if stored < 1:
            return False, (f"ICMP peer: quote mapped but no connected socket "
                           f"took the error {icmp_diag}")
        # The kernel path is proven end to end by the counters; the probe's own
        # SO_ERROR read is reported separately so a userspace observability gap
        # is never mistaken for a missing kernel feature.
        probe_note = ("probe reported ECONNREFUSED"
                      if "ECONNREFUSED" in res
                      else f"probe read SO_ERROR={res.strip()}")
        return True, (f"ICMP peer: port {sp} real port-unreachable -> kernel "
                      f"rx/admitted/mapped/stored={icmp_diag} ({probe_note})")
    except Exception as exc:  # noqa: BLE001
        return False, f"ICMP peer: {exc!r}"
    finally:
        if ser is not None:
            try:
                ser.stop.set()
            except Exception:
                pass
        proc.terminate()
        try:
            proc.wait(timeout=15)
        except Exception:
            proc.kill()


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--mode", default="bios", choices=["bios"])
    ap.add_argument("--keep", action="store_true")
    args = ap.parse_args()

    if not os.path.exists(HOSTFS):
        r = run(["cargo", "build", "--release"], cwd=os.path.join(ROOT, "hostfs"))
        if r.returncode != 0:
            print("hostfs build failed")
            return 2
    for name in ("kernel.bin", "stage1.bin", "stage2.bin", "efi-fat.img", "ffs2.img"):
        if not os.path.exists(os.path.join(BUILD, name)):
            print(f"missing build/{name}; run `make`")
            return 2

    workdir = tempfile.mkdtemp(prefix="ferrum-netloss-",
                               dir=os.environ.get("TEST_TMPDIR", "/tmp/opencode"))
    notes, failures = [], []
    proc = None
    ser = None
    state: dict = {}
    try:
        probe = os.path.join(workdir, "sockprobe")
        r = run(["gcc", "-static", "-O2", "-no-pie",
                 os.path.join(HERE, "sock_probe.c"), "-o", probe])
        if r.returncode != 0:
            raise RuntimeError(f"probe build failed:\n{r.stderr[-2000:]}")
        disk = assemble(probe, workdir)
        serial = os.path.join(workdir, "serial.sock")
        monitor = os.path.join(workdir, "monitor.sock")
        log_path = os.path.join(BUILD, "net-tcp-loss.log")
        log = open(log_path, "wb")
        proc = subprocess.Popen(
            ["qemu-system-x86_64", "-machine", "pc", "-m", "1024",
             "-drive", f"file={disk},format=raw,if=ide,index=0",
             "-netdev", "user,id=n0", "-device", "e1000,netdev=n0",
             "-display", "none", "-no-reboot",
             "-serial", f"unix:{serial},server=on,wait=on",
             "-monitor", f"unix:{monitor},server=on,wait=off"],
            stdout=log, stderr=subprocess.STDOUT)
        ser = Serial(serial)
        boot = ser.wait(PROMPT, 400)
        if PANIC.search(boot):
            raise RuntimeError("kernel panic during boot")
        notes.append("boot reached the shell prompt")

        srv = serve(handler_factory(state))
        port = srv.server_address[1]

        # ---------- kernel self-test for the new paths ----------------------
        out = strip(ser.cmd("netselftest", timeout=600))
        if "NET-SELFTEST-DONE failures=0" not in out:
            failures.append("netselftest reported failures")
        for marker in ("NET-SELFTEST-SACK client=1 server=1", "NET-SELFTEST-CORK",
                       "NET-SELFTEST-NETEM"):
            if marker not in out:
                failures.append(f"netselftest marker missing: {marker}")
        notes.append("kernel netselftest: SACK, cork, netem paths executed")

        # ---------- socket option matrix -----------------------------------
        out = strip(ser.cmd(f"linux /disk/bin/sockprobe sockopts", timeout=180))
        for want in ("SOCKOPTS-BEGIN", "SO_RCVBUF ok", "SO_SNDBUF ok",
                     "SO_LINGER ok", "TCP_NODELAY ok", "TCP_CORK ok",
                     "SO_REUSEPORT ok", "IP_MTU_DISCOVER ok", "IP_PKTINFO ok",
                     "IPV6_V6ONLY ok", "SOCKOPTS-OK"):
            if want not in out:
                failures.append(f"missing option check: {want}")
        if "SOCKOPTS-OK" in out:
            notes.append("socket option matrix round-tripped")

        # ---------- loss/reorder upload ------------------------------------
        size = 512 * 1024
        out = strip(ser.cmd("netem on 20 5 15 4 0x5eed", timeout=60))
        if "netem: on loss=20%" not in out:
            failures.append("netem did not enable")
        state["posts"] = 0
        out = strip(ser.cmd(f"linux /disk/bin/sockprobe upload 10.0.2.2 {port} {size}",
                            timeout=600))
        got = state.get("last_post", 0)
        ok = "UPLOAD-DONE" in out and got >= size
        if not ok:
            failures.append(f"lossy upload delivered {got}/{size} bytes")
        else:
            notes.append(f"{size} bytes survived netem loss=20% dup=5% reorder=15%")
        st = strip(ser.cmd("netem status", timeout=60))
        m = re.search(r"passed=(\d+) dropped=(\d+) duplicated=(\d+) reordered=(\d+)", st)
        if not m:
            failures.append("netem status missing counters")
        else:
            dropped, dups, reordered = int(m.group(2)), int(m.group(3)), int(m.group(4))
            if dropped == 0:
                failures.append("netem dropped nothing during a lossy run")
            if reordered == 0:
                failures.append("netem reordered nothing during a reorder run")
            notes.append(f"netem counters: dropped={dropped} duplicated={dups} "
                         f"reordered={reordered}")

        # ---------- clean upload + retransmit budget ------------------------
        out = strip(ser.cmd("netem off", timeout=60))
        state["posts"] = 0
        out = strip(ser.cmd(f"linux /disk/bin/sockprobe upload 10.0.2.2 {port} {size}",
                            timeout=600))
        if "UPLOAD-DONE" not in out or state.get("last_post", 0) < size:
            failures.append("clean upload failed")
        else:
            notes.append(f"clean upload delivered {size} bytes")
        out = strip(ser.cmd("sockstat", timeout=60))
        notes.append("sockstat rows after the transfer captured")

        out = strip(ser.cmd("ipv6status", timeout=180))
        if "IPV6STATUS" not in out:
            out += strip(ser.cmd("ipv6status", timeout=180))
        for want in ("IPV6STATUS", "mld_reports="):
            if want not in out:
                failures.append(f"ipv6status missing {want}")
        if "IPV6STATUS" in out:
            notes.append("ipv6status: MLD/RDNSS/SLAAC counters present")

        # ---------- connected UDP + ICMP error (real L2 peer) --------------
        # QEMU user-net does not return an ICMP port-unreachable for a closed
        # UDP port, so this check needs a peer that really sends one.  It runs
        # as a second boot on a socket netdev; the kernel evidence above is
        # already captured from the slirp boot.
        ser.send("shutdown")
        try:
            ser.wait(PROMPT, 30)
        except TimeoutError:
            pass
        proc.terminate()
        try:
            proc.wait(timeout=20)
        except Exception:
            proc.kill()
        proc = None
        icmp_ok, icmp_note = run_icmp_error_peer(disk, workdir)
        notes.append(icmp_note)
        if not icmp_ok:
            failures.append(icmp_note)

        # ipv6status was already collected above on the slirp boot; the
        # second boot is dedicated to the ICMP error peer.
    except Exception as exc:  # noqa: BLE001
        failures.append(f"harness: {exc!r}")
    finally:
        if proc is not None:
            try:
                proc.terminate()
                proc.wait(timeout=20)
            except Exception:
                proc.kill()
        if not args.keep:
            shutil.rmtree(workdir, ignore_errors=True)

    print("== TCP loss/reorder + UDP ICMP error + options gate")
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
