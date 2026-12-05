#!/usr/bin/env python3
"""FerrumOS network before/after A/B: throughput and request latency.

Runs the same workloads against a host HTTP server twice, from two disk
images, and prints one table:

  * ``before``  = a kernel built from the pre-change tree (``--before-img``)
  * ``after``   = the kernel in this worktree's ``build/`` tree

Workloads (all over a real QEMU e1000 NIC and slirp, BIOS, TCG):

  small:  256-byte request body / response, 200 sequential requests
          -> request latency (mean + p95, milliseconds)
  large:  2 MiB download and 2 MiB upload
          -> throughput (KiB/s) in each direction

Both runs use the same host server, the same image geometry and the same
guest probe (`tests/net/netab_probe.c`), so the only variable is the kernel.
The probe is a Linux-ABI static binary injected into a copy of the FFS2 image,
which is how the existing tcpbench gate takes its measurements too.

Usage:
    python3 tests/net/net_ab_bench.py \
        --before-img /home/ubuntu/my_own_os/build/ferrum-bios.img \
        --after-img build/ferrum-bios.img --label after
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


def strip(data: bytes) -> str:
    return ANSI.sub(b"", data).decode("utf-8", "replace").replace("\r", "")


def run(cmd, **kw):
    return subprocess.run(cmd, capture_output=True, text=True, check=False, **kw)


class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.0"

    def log_message(self, fmt, *args):
        pass

    def do_GET(self):
        if self.path.startswith("/small"):
            body = b"x" * 256
        else:
            m = re.search(r"bytes=(\d+)", self.path)
            want = int(m.group(1)) if m else 0
            body = (bytes(range(256)) * ((want + 255) // 256))[:want] if want else b"pong"
        self.send_response(200)
        self.send_header("Content-Type", "application/octet-stream")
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


class Server(socketserver.ThreadingTCPServer):
    allow_reuse_address = True
    daemon_threads = True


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
            raise TimeoutError(
                f"timeout for {pattern!r}; tail:\n{strip(self.buf)[-2500:]}"
            )

    def send(self, line: str):
        self.sock.sendall(line.encode() + b"\n")
        time.sleep(0.12)

    def cmd(self, line: str, pattern=PROMPT, timeout=400.0):
        self.send(line)
        return self.wait(pattern, timeout)


def free_port() -> int:
    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    p = s.getsockname()[1]
    s.close()
    return p


def build_probe(workdir: str) -> str:
    """Build the static glibc A/B probe once per run."""
    src = os.path.join(HERE, "netab_probe.c")
    out = os.path.join(workdir, "netab")
    r = run(["gcc", "-static", "-O2", "-no-pie", src, "-o", out])
    if r.returncode != 0:
        raise RuntimeError(f"probe build failed: {r.stderr[-2000:]}")
    return out


def assemble(art_dir: str, probe: str, workdir: str, tag: str) -> str:
    """Build a bootable hybrid image from one artifact tree plus the probe.

    This is the same path `tests/net/tcp_bench_test.py` uses: copy the raw
    FFS2 image, `hostfs --put` the probe into /bin/netab, then let
    `tools/mkdisk.py` + `tests/net/fix_layout.py` assemble the MBR image.  An
    artifact tree is a directory holding kernel.bin/stage1.bin/stage2.bin/
    efi-fat.img/ffs2.img, which is exactly what a finished `build/` has.
    """
    hostfs = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
    if not os.path.exists(hostfs):
        r = run(["cargo", "build", "--release"], cwd=os.path.join(ROOT, "hostfs"))
        if r.returncode != 0:
            raise RuntimeError(f"hostfs build failed: {r.stderr[-1500:]}")
    paths = {n: os.path.join(art_dir, n) for n in
             ("kernel.bin", "stage1.bin", "stage2.bin", "efi-fat.img", "ffs2.img")}
    for name, path in paths.items():
        if not os.path.exists(path):
            raise RuntimeError(f"{tag}: missing {path} (build that tree first)")
    fs = os.path.join(workdir, f"ffs2-{tag}.img")
    shutil.copyfile(paths["ffs2.img"], fs)
    r = run([hostfs, "--image", fs, "--put", probe, "/bin/netab"])
    if r.returncode != 0:
        raise RuntimeError(f"{tag}: hostfs --put failed: {r.stderr[-2000:]}")
    disk = os.path.join(workdir, f"disk-{tag}.img")
    r = run([sys.executable, os.path.join(ROOT, "tools", "mkdisk.py"),
             "--stage1", paths["stage1.bin"],
             "--stage2", paths["stage2.bin"],
             "--kernel", paths["kernel.bin"],
             "--efi", paths["efi-fat.img"],
             "--fs", fs, "--out", disk, "--size-mb", "512"])
    if r.returncode != 0:
        raise RuntimeError(f"{tag}: mkdisk: {r.stdout}{r.stderr}")
    r = run([sys.executable, os.path.join(ROOT, "tests", "net", "fix_layout.py"),
             "--image", disk, "--kernel", paths["kernel.bin"],
             "--esp", paths["efi-fat.img"], "--size-mb", "512"])
    if r.returncode != 0:
        raise RuntimeError(f"{tag}: fix_layout: {r.stdout}{r.stderr}")
    return disk


def measure(serial: Serial, port: int, small_n: int, large_kib: int) -> dict:
    out = strip(serial.cmd(f"linux /disk/bin/netab 10.0.2.2 {port} {small_n} {large_kib}"))
    res = {}
    for key in ("SMALL", "DOWN", "UP"):
        m = re.search(rf"NETAB-{key} (\S+)", out)
        if not m:
            raise RuntimeError(f"NETAB-{key} marker missing:\n{out[-3000:]}")
        res[key] = json.loads(m.group(1))
    return res


def boot_and_measure(disk: str, host_port: int,
                     small_n: int, large_kib: int, label: str,
                     timeout: float = 900.0) -> dict:
    workdir = tempfile.mkdtemp(prefix=f"ferrum-ab-{label}-",
                               dir=os.environ.get("TEST_TMPDIR", "/tmp"))
    image_copy = os.path.join(workdir, "disk.img")
    shutil.copyfile(disk, image_copy)
    serial_path = os.path.join(workdir, "serial.sock")
    monitor = os.path.join(workdir, "monitor.sock")
    cmd = [
        "qemu-system-x86_64", "-machine", "pc", "-m", "1024",
        "-drive", f"file={image_copy},format=raw,if=ide,index=0",
        "-netdev", "user,id=n0",
        "-device", "e1000,netdev=n0",
        "-display", "none", "-no-reboot",
        "-serial", f"unix:{serial_path},server=on,wait=on",
        "-monitor", f"unix:{monitor},server=on,wait=off",
    ]
    log = open(os.path.join(BUILD, f"net-ab-{label}.log"), "wb")
    proc = subprocess.Popen(cmd, stdout=log, stderr=subprocess.STDOUT)
    try:
        s = Serial(serial_path)
        s.wait(PROMPT, timeout)
        res = measure(s, host_port, small_n, large_kib)
        s.send("shutdown")
        return res
    finally:
        try:
            proc.terminate()
            proc.wait(timeout=20)
        except Exception:
            proc.kill()
        log.close()
        shutil.rmtree(workdir, ignore_errors=True)


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--before-img", default=None,
                    help="hybrid image built from the pre-change tree")
    ap.add_argument("--after-img", default=os.path.join(BUILD, "ferrum-bios.img"))
    ap.add_argument("--small-requests", type=int, default=200)
    ap.add_argument("--large-kib", type=int, default=2048)
    ap.add_argument("--label", default="after")
    ap.add_argument("--tag", default="latest")
    ap.add_argument("--runs", type=int, default=1,
                    help="repeat the after measurement and report the median")
    args = ap.parse_args()

    workdir = tempfile.mkdtemp(prefix="ferrum-ab-", dir=os.environ.get("TEST_TMPDIR", "/tmp"))
    try:
        probe = build_probe(workdir)
        server = Server(("127.0.0.1", 0), Handler)
        port = server.server_address[1]
        threading.Thread(target=server.serve_forever, daemon=True).start()

        rows = {}
        if args.before_img:
            # Accept an artifact tree (kernel.bin/ffs2.img/...) or a ready
            # hybrid image.  A tree is assembled with the probe injected; a
            # finished image is used as-is only when a sibling tree is absent.
            art = os.path.dirname(os.path.abspath(args.before_img))
            if os.path.exists(os.path.join(art, "ffs2.img")):
                before_disk = assemble(art, probe, workdir, "before")
            else:
                before_disk = os.path.join(workdir, "before.img")
                shutil.copyfile(args.before_img, before_disk)
            rows["before"] = boot_and_measure(
                before_disk, port, args.small_requests, args.large_kib, "before")
        after_disk = assemble(os.path.dirname(args.after_img), probe, workdir, "after")
        runs = []
        for r in range(max(1, args.runs)):
            runs.append(boot_and_measure(
                after_disk, port, args.small_requests, args.large_kib,
                f"{args.label}-{r}"))
        if len(runs) == 1:
            rows["after"] = runs[0]
        else:
            # Median keeps one TCG-slow boot from being reported as a
            # regression; every raw run is saved in the JSON.
            import statistics
            med = {}
            for key in ("SMALL", "DOWN", "UP"):
                fields = set()
                for r in runs:
                    fields |= set(r.get(key, {}))
                med[key] = {}
                for f in fields:
                    vals = [r[key][f] for r in runs if key in r and f in r[key]]
                    if vals:
                        med[key][f] = statistics.median(vals)
            rows["after"] = med
            rows["after_runs"] = runs
        server.shutdown()

        print("== FerrumOS network A/B (e1000, QEMU TCG, slirp)")
        print(f"{'metric':<28}{'before':>14}{'after':>14}{'delta':>12}")
        metrics = [
            ("small mean latency ms", "SMALL", "mean_ms"),
            ("small p95 latency ms", "SMALL", "p95_ms"),
            ("download KiB/s", "DOWN", "kibps"),
            ("upload KiB/s", "UP", "kibps"),
            ("download ms", "DOWN", "ms"),
            ("upload ms", "UP", "ms"),
        ]
        for name, key, field in metrics:
            b = rows.get("before", {}).get(key, {}).get(field)
            a = rows["after"].get(key, {}).get(field)
            if b is None or a is None:
                continue
            if field.endswith("ms"):
                delta = f"{(a - b):+.1f}"
            else:
                delta = f"{(a - b) / b * 100:+.1f}%" if b else "n/a"
            print(f"{name:<28}{b:>14.2f}{a:>14.2f}{delta:>12}")
        results = os.path.join(ROOT, "tests", "perf", "results")
        os.makedirs(results, exist_ok=True)
        path = os.path.join(results, f"net-ab-{args.tag}.json")
        with open(path, "w") as f:
            json.dump(rows, f, indent=2, sort_keys=True)
        print(f"results: {path}")
        return 0
    finally:
        shutil.rmtree(workdir, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
