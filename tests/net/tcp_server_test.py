#!/usr/bin/env python3
"""FerrumOS AF_INET TCP server / UDP bind end-to-end test.

Injects the static glibc `tcp_server_probe` into a copy of the FerrumFS image
and boots the BIOS image with an e1000 NIC.

Two independent checks run in one boot:

1. Guest-internal loopback: `linux /disk/bin/tcpserver loopback` forks a
   server process and exercises two listeners on different ports, a bounded
   accept queue, accept4 CLOEXEC/NONBLOCK, EAGAIN, poll/select readiness,
   EADDRINUSE, ephemeral port skipping, UDP bind/echo with recvfrom source
   addresses, shutdown(SHUT_WR), and listener close teardown.

2. Host -> guest: QEMU slirp forwards a host loopback port to guest :8080.
   `linux /disk/bin/tcpserver server 8080 6` serves six connections.  The host
   uses curl for a basic GET, then raw sockets for keep-alive (two requests on
   one connection), 404, and three concurrent connections.  Request bytes
   (method/path/keep-alive) and response bodies are verified.

Usage: python3 tests/net/tcp_server_test.py [--host-port N]
"""

from __future__ import annotations

import argparse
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
FS_BASE = os.path.join(BUILD, "ferrumfs.img")
KERNEL = os.path.join(BUILD, "kernel.bin")
STAGE1 = os.path.join(BUILD, "stage1.bin")
STAGE2 = os.path.join(BUILD, "stage2.bin")
ESP = os.path.join(BUILD, "efi-fat.img")
HOSTFS = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
LOG = os.path.join(BUILD, "tcp-server-test.log")
PROMPT = rb"ferrum:[^\r\n]*# "
ANSI = re.compile(rb"\x1b\[[0-?]*[ -/]*[@-~]")
PANIC = re.compile(r"KERNEL PANIC|EXCEPTION [0-9]|triple fault", re.IGNORECASE)
GUEST_PORT = 8080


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


class Serial:
    """Serial console with a continuous reader thread.

    The test spends seconds doing host HTTP requests; without a background
    reader QEMU's chardev socket buffer can fill and later guest output (server
    markers, kernel diagnostics) is lost.
    """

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

    def wait_text(self, text, timeout=300.0):
        return self.wait(re.escape(text.encode()), timeout)

    def send(self, text: str, timeout=300.0):
        self.sock.sendall(text.encode() + b"\n")
        return self.wait(PROMPT, timeout)

    def send_raw(self, text: str):
        self.sock.sendall(text.encode() + b"\n")

    def close(self):
        self.stop.set()


def read_http_response(sock, timeout=60.0):
    """Read one HTTP response with Content-Length framing."""
    sock.settimeout(timeout)
    buf = b""
    while b"\r\n\r\n" not in buf:
        chunk = sock.recv(4096)
        if not chunk:
            raise RuntimeError(f"connection closed before headers: {buf!r}")
        buf += chunk
    head, rest = buf.split(b"\r\n\r\n", 1)
    lines = head.split(b"\r\n")
    status = int(lines[0].split()[1])
    headers = {}
    for line in lines[1:]:
        if b":" in line:
            k, v = line.split(b":", 1)
            headers[k.strip().lower()] = v.strip()
    need = int(headers.get(b"content-length", b"0"))
    while len(rest) < need:
        chunk = sock.recv(4096)
        if not chunk:
            break
        rest += chunk
    return status, headers, rest[:need]


def host_request(host_port, path, keepalive=False, sock=None, timeout=60.0):
    own = sock is None
    if own:
        deadline = time.time() + timeout
        while True:
            try:
                sock = socket.create_connection(("127.0.0.1", host_port), 10.0)
                break
            except OSError as exc:
                if time.time() >= deadline:
                    raise
                time.sleep(0.1)
    conn = "keep-alive" if keepalive else "close"
    req = (
        f"GET {path} HTTP/1.1\r\n"
        f"Host: 127.0.0.1:{host_port}\r\n"
        f"Connection: {conn}\r\n\r\n"
    ).encode()
    sock.sendall(req)
    status, headers, body = read_http_response(sock, timeout)
    if own:
        sock.close()
    return status, headers, body


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--host-port", type=int, default=0)
    args = ap.parse_args()
    for path in (FS_BASE, KERNEL, STAGE1, STAGE2, ESP, HOSTFS):
        if not os.path.exists(path):
            print(f"missing {path}; run `make` and `make hostfs`")
            return 2
    if shutil.which("gcc") is None:
        print("missing gcc")
        return 2
    host_port = args.host_port or free_port()
    if host_port == GUEST_PORT:
        host_port = free_port()

    work = tempfile.mkdtemp(prefix="ferrum-tcpsrv-")
    notes: list[str] = []
    failures: list[str] = []
    warnings: list[str] = []
    qemu = ser = None
    transcript = ""
    try:
        probe = os.path.join(work, "tcpserver")
        r = run(["gcc", "-static", "-O2", "-no-pie",
                 os.path.join(HERE, "tcp_server_probe.c"), "-o", probe])
        if r.returncode != 0:
            raise RuntimeError(f"probe build failed:\n{r.stderr}")
        notes.append(f"built static glibc probe ({os.path.getsize(probe)} bytes)")

        fs = os.path.join(work, "ferrumfs.img")
        shutil.copyfile(FS_BASE, fs)
        r = run([HOSTFS, "--image", fs, "--put", probe, "/bin/tcpserver"])
        if r.returncode != 0:
            raise RuntimeError(f"hostfs --put: {r.stderr}")

        disk = os.path.join(work, "disk.img")
        r = run([sys.executable, os.path.join(ROOT, "tools", "mkdisk.py"),
                 "--stage1", STAGE1, "--stage2", STAGE2, "--kernel", KERNEL,
                 "--efi", ESP, "--fs", fs, "--out", disk, "--size-mb", "512"])
        if r.returncode != 0:
            raise RuntimeError(f"mkdisk: {r.stdout}{r.stderr}")
        r = run([sys.executable, os.path.join(ROOT, "tests", "net", "fix_layout.py"),
                 "--image", disk, "--kernel", KERNEL, "--esp", ESP, "--size-mb", "512"])
        if r.returncode != 0:
            raise RuntimeError(f"fix_layout: {r.stdout}{r.stderr}")

        sock = os.path.join(work, "serial.sock")
        qemu = subprocess.Popen(
            ["qemu-system-x86_64", "-M", "q35", "-cpu", "max", "-m", "1024",
             "-smp", "1", "-display", "none", "-no-reboot",
             "-nic", f"user,model=e1000,hostfwd=tcp:127.0.0.1:{host_port}-:{GUEST_PORT}",
             "-serial", f"unix:{sock},server=on,wait=on",
             "-drive", f"file={disk},format=raw,if=ide"],
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
            start_new_session=True)
        ser = Serial(sock)
        boot = ser.wait(PROMPT, 300)
        transcript += strip(boot)
        if not boot:
            raise RuntimeError("boot did not reach the prompt")
        notes.append("BIOS boot reached the shell prompt")

        # ---- guest-internal loopback, two processes ----
        out = ser.send("linux /disk/bin/tcpserver loopback", 240)
        transcript += strip(out)
        text = strip(out)
        if "TCP-GUEST-OK failures=0" not in text:
            failures.append(
                "guest loopback probe did not report TCP-GUEST-OK:\n"
                + text[-2500:])
        for marker in (
            "TCP-PROBE-OK accept4-nonblock-cloexec",
            "TCP-PROBE-OK accept-eagain",
            "TCP-PROBE-OK listener-poll-readable",
            "TCP-PROBE-OK listener-select-readable",
            "TCP-PROBE-OK bind-conflict-eaddrinuse",
            "TCP-PROBE-OK so-reuseaddr",
            "TCP-PROBE-OK so-reuseport",
            "TCP-PROBE-OK unsupported-setsockopt-enoprotoopt",
            "TCP-PROBE-OK reuseport-no-load-balance-eaddrinuse",
            "TCP-PROBE-OK child-poll-readable",
            "TCP-PROBE-OK client-poll-writable",
            "TCP-PROBE-OK udp-bind-conflict",
            "TCP-PROBE-OK udp-client-recv-echo",
            "TCP-PROBE-OK multi-recv-echo",
            "TCP-PROBE-OK tcp2-recv",
            "TCP-PROBE-OK shutdown-eof",
            "TCP-PROBE-OK listener-close-resets-queued-child",
            "TCP-CHILD-OK rc=0",
        ):
            if marker not in text:
                failures.append(f"guest loopback missing marker: {marker}")
        if not re.search(r"linux: pid \d+ exited \(0\)", text):
            failures.append("guest loopback probe did not exit 0")
        notes.append("guest loopback (server+client processes) completed")

        # ---- host -> guest via slirp hostfwd ----
        ser.send_raw(f"linux /disk/bin/tcpserver server {GUEST_PORT} 6")
        ready = ser.wait_text(f"TCPD-READY port={GUEST_PORT}", 120)
        transcript += strip(ready)
        if ready:
            notes.append(f"guest HTTP server ready; hostfwd 127.0.0.1:{host_port}")
            # 1. curl through the forwarded port.
            if shutil.which("curl"):
                r = run(["curl", "-sS", "--max-time", "60", "--connect-timeout", "30",
                         "-H", "Connection: close",
                         f"http://127.0.0.1:{host_port}/"])
                if r.returncode != 0:
                    failures.append(f"curl failed rc={r.returncode}: {r.stderr.strip()}")
                elif "FERRUM-TCP-OK" not in r.stdout:
                    failures.append(f"curl body wrong: {r.stdout!r}")
                else:
                    notes.append("host curl GET / -> FERRUM-TCP-OK")
            else:
                warnings.append("curl not installed; raw socket GET used instead")
                status, _, body = host_request(host_port, "/")
                if status != 200 or b"FERRUM-TCP-OK" not in body:
                    failures.append(f"raw GET / wrong: status={status} body={body!r}")

            # 2. Keep-alive: two requests over one TCP connection.
            try:
                conn = socket.create_connection(("127.0.0.1", host_port), 60)
                try:
                    s1, h1, b1 = host_request(host_port, "/", keepalive=True, sock=conn)
                    ka = h1.get(b"connection", b"")
                    s2, h2, b2 = host_request(host_port, "/missing", keepalive=False, sock=conn)
                    if s1 != 200 or b"FERRUM-TCP-OK" not in b1:
                        failures.append(f"keepalive first response wrong: {s1} {b1!r}")
                    if ka.lower() != b"keep-alive":
                        failures.append(f"keepalive header wrong: {ka!r}")
                    if s2 != 404 or b"FERRUM-404" not in b2:
                        failures.append(f"keepalive 404 response wrong: {s2} {b2!r}")
                    else:
                        notes.append("host keep-alive: 200 then 404 on one connection")
                finally:
                    conn.close()
            except OSError as exc:
                failures.append(f"keep-alive connection failed: {exc}")
            except Exception as exc:  # noqa: BLE001 - keep later checks running
                failures.append(f"keep-alive exchange failed: {exc!r}")

            # 3. Plain 404 via curl status.
            if shutil.which("curl"):
                r = run(["curl", "-sS", "--max-time", "60", "--connect-timeout", "30", "-o", os.devnull,
                         "-H", "Connection: close",
                         "-w", "%{http_code}", f"http://127.0.0.1:{host_port}/missing"])
                if r.stdout.strip() != "404":
                    failures.append(f"curl /missing status={r.stdout!r} err={r.stderr!r}")
                else:
                    notes.append("host curl GET /missing -> 404")

            # 4. Three concurrent host connections.
            results = [None] * 3
            errors = [None] * 3

            def worker(i):
                stage = "connect"
                sock = None
                try:
                    sock = socket.create_connection(("127.0.0.1", host_port), 60.0)
                    stage = "send"
                    req = (
                        f"GET / HTTP/1.1\r\n"
                        f"Host: 127.0.0.1:{host_port}\r\n"
                        f"Connection: close\r\n\r\n"
                    ).encode()
                    sock.sendall(req)
                    stage = "recv"
                    st, _, body = read_http_response(sock, 60)
                    results[i] = (st, body, sock.getsockname()[1])
                except Exception as exc:  # noqa: BLE001 - report exact host failure
                    local = None
                    try:
                        local = sock.getsockname()[1] if sock else None
                    except OSError:
                        pass
                    errors[i] = f"{stage}: {exc!r} local_port={local}"
                finally:
                    try:
                        if sock:
                            sock.close()
                    except OSError:
                        pass

            threads = [threading.Thread(target=worker, args=(i,)) for i in range(3)]
            for t in threads:
                t.start()
            for t in threads:
                t.join(120)
            if any(errors):
                failures.append(f"concurrent host connections failed: {errors}")
            elif any(r[0] != 200 or b"FERRUM-TCP-OK" not in r[1] for r in results):
                failures.append(f"concurrent host responses wrong: {results}")
            else:
                notes.append("host 3 concurrent connections -> 200 FERRUM-TCP-OK")

            done = ser.wait_text("TCPD-DONE conns=6 requests=7", 120)
            transcript += strip(done)
            if done:
                notes.append("guest server served 6 connections / 7 requests")
            else:
                failures.append("guest server did not report TCPD-DONE")
            tail = ser.wait(PROMPT, 60)
            transcript += strip(tail)
            if not tail:
                failures.append("shell prompt did not return after server exit")
        else:
            blocker = (
                "QEMU slirp hostfwd did not start the guest HTTP server "
                "(TCPD-READY not seen); host->guest check skipped")
            failures.append(blocker)
            warnings.append(blocker)

        full = transcript
        for marker in ("TCPD-REQ 0 GET / close",
                       "TCPD-REQ 1 GET / keep-alive",
                       "TCPD-REQ 1 GET /missing close",
                       "TCPD-CONN 0 "):
            if marker not in full:
                failures.append(f"serial transcript missing {marker!r}")
        if PANIC.search(full):
            failures.append("kernel panic/exception in serial transcript")
    except Exception as exc:  # noqa: BLE001 - keep the transcript for diagnosis
        failures.append(f"{type(exc).__name__}: {exc}")
    finally:
        try:
            if ser:
                with ser.lock:
                    transcript += strip(ser.buf)
                    ser.buf = b""
                ser.sock.sendall(b"shutdown\n")
                time.sleep(0.5)
        except OSError:
            pass
        if qemu:
            try:
                qemu.terminate()
                qemu.wait(5)
            except Exception:
                try:
                    qemu.kill()
                except Exception:
                    pass
        try:
            shutil.rmtree(work, ignore_errors=True)
        except Exception:
            pass

    with open(LOG, "w") as f:
        f.write("FerrumOS AF_INET server-socket test\n")
        f.write(f"hostfwd 127.0.0.1:{host_port} -> guest :{GUEST_PORT}\n")
        f.write(transcript)
        for n in notes:
            f.write(f"  note: {n}\n")
        for w in warnings:
            f.write(f"  WARN {w}\n")
        for fail in failures:
            f.write(f"  FAIL {fail}\n")
        f.write("RESULT: FAIL\n" if failures else "RESULT: PASS\n")

    print("FerrumOS AF_INET server-socket test")
    for n in notes:
        print(f"  {n}")
    for w in warnings:
        print(f"  WARN {w}")
    for fail in failures:
        print("  FAIL", fail)
    if failures:
        print("  RESULT: FAIL")
        print(f"  log: {LOG}")
        return 1
    print("  PASS TCP listeners/accept/accept4, UDP bind, guest loopback, hostfwd")
    print("  RESULT: PASS")
    print(f"  log: {LOG}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
