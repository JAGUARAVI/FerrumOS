#!/usr/bin/env python3
"""Matched native-vs-Linux ABI benchmark harness.

Boots one QEMU/TCG guest per run, executes the native benchmark
(`/bin/abibench`, int 0x80) and the static Linux binary
(`/disk/bin/abi-bench-linux`, raw `syscall`), then repeats the sched_yield
probe with a second CPU-bound native task (spawn `/bin/abibench spin`).

The Linux binary is built here with `gcc -static -O2 -no-pie`; the native
binary comes from the normal `make` userland build.  Both write temp state on
/disk so the timed regions contain no console I/O.

Usage:
  python3 tests/perf/run_bench.py --runs 5 --tag baseline
  python3 tests/perf/run_bench.py --runs 1 --quick --tag pilot   # smoke

Outputs raw serial logs plus summary.json/summary.md under
tests/perf/results/<tag>/ (or --out DIR).
"""
from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import socket
import statistics
import subprocess
import sys
import tempfile
import time

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
BUILD = os.path.join(ROOT, "build")
BIOS = os.path.join(BUILD, "ferrum-bios.img")
FS_BASE = os.path.join(BUILD, "ffs2.img")
KERNEL = os.path.join(BUILD, "kernel.bin")
C_SRC = os.path.join(ROOT, "tests", "perf", "linux_abi_bench.c")
PROMPT = rb"ferrum:/# "

LINE_RE = re.compile(
    rb"^(NATIVE|LINUX) (\S+) n=(\d+) total=(\d+) cpo100=(\d+)\s*$", re.M
)
TSC_RE = re.compile(rb"TSC (\d+)\.(\d{3}) GHz")


class Qemu:
    def __init__(self, image: str):
        self.dir = tempfile.mkdtemp(prefix="ferrum-perf-")
        self.sock = os.path.join(self.dir, "serial.sock")
        self.image = image
        self.proc = None
        self.ser = None
        self.log = bytearray()

    def start(self):
        self.proc = subprocess.Popen(
            [
                "qemu-system-x86_64", "-M", "pc", "-cpu", "max", "-m", "1024",
                "-drive", f"file={self.image},format=raw,if=ide",
                "-nic", "none", "-display", "none", "-no-reboot",
                "-serial", f"unix:{self.sock},server=on,wait=on",
            ],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        deadline = time.time() + 60
        while time.time() < deadline:
            try:
                s = socket.socket(socket.AF_UNIX)
                s.connect(self.sock)
                s.settimeout(0.05)
                self.ser = s
                return
            except OSError:
                time.sleep(0.05)
        raise RuntimeError("QEMU serial socket did not appear")

    def read_until(self, pattern, timeout):
        buf = bytearray()
        end = time.time() + timeout
        while time.time() < end:
            try:
                d = self.ser.recv(65536)
                if d:
                    buf += d
            except socket.timeout:
                pass
            if re.search(pattern, buf):
                break
        self.log += buf
        return bytes(buf)

    def send(self, text):
        self.ser.sendall(text.encode() + b"\n")

    def stop(self):
        try:
            if self.proc and self.proc.poll() is None:
                self.proc.terminate()
                try:
                    self.proc.wait(5)
                except subprocess.TimeoutExpired:
                    self.proc.kill()
        finally:
            shutil.rmtree(self.dir, ignore_errors=True)


def build_all(no_build: bool) -> str:
    env = dict(os.environ)
    env["PATH"] = env.get("HOME", "/root") + "/.cargo/bin:" + env.get("PATH", "")
    if not no_build:
        subprocess.run(["make", "-j4"], cwd=ROOT, check=True, env=env,
                       stdout=subprocess.DEVNULL)
    exe = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
    if not os.path.exists(exe):
        subprocess.run(["cargo", "build", "--release"], cwd=os.path.join(ROOT, "hostfs"),
                       check=True, env=env, stdout=subprocess.DEVNULL)
    return exe


def make_disk(hostfs: str, work: str, kernel: str) -> str:
    fs = os.path.join(work, "ffs2.img")
    shutil.copyfile(FS_BASE, fs)

    linux_bin = os.path.join(work, "abi-bench-linux")
    subprocess.run(["gcc", "-static", "-O2", "-no-pie", C_SRC, "-o", linux_bin],
                   check=True)
    tmp = os.path.join(work, "abibench.tmp")
    with open(tmp, "wb") as f:
        f.write(b"x" * 4096)
    dat = os.path.join(work, "abibench.dat")
    with open(dat, "wb") as f:
        f.write(bytes((i * 7 + 3) & 0xFF for i in range(1024 * 1024)))

    # NOTE: the FFS2 root is mounted at VFS /disk, and hostfs takes
    # paths relative to the FFS2 root.  So hostfs guest "/abibench.tmp"
    # is guest VFS "/disk/abibench.tmp".
    for host, guest in (
        (linux_bin, "/bin/abi-bench-linux"),
        (tmp, "/abibench.tmp"),
        (dat, "/abibench.dat"),
    ):
        subprocess.run([hostfs, "--image", fs, "--put", host, guest],
                       check=True, stdout=subprocess.DEVNULL)

    disk = os.path.join(work, "disk.img")
    subprocess.run(
        [
            sys.executable, os.path.join(ROOT, "tools", "mkdisk.py"),
            "--stage1", os.path.join(BUILD, "stage1.bin"),
            "--stage2", os.path.join(BUILD, "stage2.bin"),
            "--kernel", kernel, "--fs", fs, "--out", disk,
        ],
        check=True, stdout=subprocess.DEVNULL,
    )
    return disk


def parse_lines(blob: bytes):
    out = {}
    for m in LINE_RE.finditer(blob):
        abi = m.group(1).decode()
        name = m.group(2).decode()
        n = int(m.group(3))
        total = int(m.group(4))
        cpo100 = int(m.group(5))
        out[f"{abi}/{name}"] = {"n": n, "total": total, "cpo100": cpo100}
    return out


def run_once(hostfs: str, work: str, mode: str, timeout: float, kernel: str,
             boot_timeout: float = 90):
    disk = make_disk(hostfs, work, kernel)
    q = Qemu(disk)
    transcript = []
    try:
        q.start()
        boot = q.read_until(PROMPT, boot_timeout)
        transcript.append(boot)
        if b"FerrumOS" not in boot:
            raise RuntimeError("kernel did not reach the shell prompt")
        m = TSC_RE.search(boot)
        if m is None:
            raise RuntimeError("TSC calibration line missing from boot log")
        tsc_hz = int(m.group(1)) * 1_000_000_000 + int(m.group(2)) * 1_000_000

        def command(cmd, require_exit=True):
            q.send(cmd)
            out = q.read_until(PROMPT, timeout)
            transcript.append(out)
            if require_exit and b"exited (0)" not in out:
                raise RuntimeError(f"command failed or timed out: {cmd}")
            return out

        command(f"run /bin/abibench {mode}")
        command(f"linux /disk/bin/abi-bench-linux {mode}")

        if mode != "quick":
            # A fresh address space is required for the large mapping; the
            # 4 KiB loop above deliberately leaves the bump cursor advanced.
            command("run /bin/abibench mmap32")
            command("linux /disk/bin/abi-bench-linux mmap32")

            spin = command("spawn /bin/abibench spin", require_exit=False)
            pm = re.search(rb"spawn: pid (\d+)", spin)
            if pm is None:
                raise RuntimeError("spawn did not report a pid")
            command("run /bin/abibench yield")
            command("linux /disk/bin/abi-bench-linux yield")
            command(f"kill {pm.group(1).decode()}", require_exit=False)

        q.send("shutdown")
        time.sleep(1)
    finally:
        q.stop()

    blob = b"\n--- step ---\n".join(transcript)
    rows = parse_lines(blob)
    # Every timed loop must be present in both "all" and "yield" modes.
    expected = (
        ["NATIVE/getpid", "NATIVE/getppid",
         "NATIVE/open_close_tmp", "NATIVE/open_close_disk",
         "NATIVE/write1_tmp", "NATIVE/write64_tmp",
         "NATIVE/write1_disk", "NATIVE/write64_disk",
         "NATIVE/read1_tmp", "NATIVE/read64_disk",
         "NATIVE/mmap4k", "NATIVE/mmap32", "NATIVE/touch32",
         "NATIVE/yield", "NATIVE/yield2",
         "LINUX/getpid", "LINUX/getppid",
         "LINUX/open_close_tmp", "LINUX/open_close_disk",
         "LINUX/write1_tmp", "LINUX/write64_tmp",
         "LINUX/write1_disk", "LINUX/write64_disk",
         "LINUX/read1_tmp", "LINUX/read64_disk",
         "LINUX/mmap4k", "LINUX/mmap32", "LINUX/touch32",
         "LINUX/yield", "LINUX/yield2",
         "LINUX/futex_wake_linuxonly", "LINUX/futex_eagain_linuxonly",
         "LINUX/clock_gettime_linuxonly"]
        if mode != "quick" else []
    )
    missing = [k for k in expected if k not in rows]
    if missing:
        raise RuntimeError("missing benchmark rows: " + ", ".join(missing)
                           + "\n" + blob.decode("utf-8", "replace")[-4000:])
    return tsc_hz, rows, blob


def summarize(tsc_hz: int, runs, outdir: str, tag: str):
    keys = sorted({k for r in runs for k in r["rows"]})
    stats = {}
    for k in keys:
        vals = [(r["tsc"], r["rows"][k]) for r in runs if k in r["rows"]]
        if len(vals) < len(runs):
            continue
        cpo = [v["total"] / v["n"] for _, v in vals]
        # Convert each run with its own kernel-calibrated TSC before taking
        # the median, so boot-to-boot TSC calibration noise does not leak in.
        ns = [c / tsc * 1e9 for (tsc, _), c in zip(vals, cpo)]
        stats[k] = {
            "median_cycles_per_op": statistics.median(cpo),
            "min_cycles_per_op": min(cpo),
            "max_cycles_per_op": max(cpo),
            "median_ns_per_op": statistics.median(ns),
            "runs": len(vals),
        }

    def line(abi, name):
        s = stats.get(f"{abi}/{name}")
        if not s:
            return None
        return s

    order = [
        ("getpid", "getpid round-trip"),
        ("getppid", "getppid round-trip"),
        ("open_close_tmp", "open+close /tmp/abibench.tmp"),
        ("write1_tmp", "write 1 byte to open /tmp file"),
        ("write64_tmp", "write 64 bytes to open /tmp file"),
        ("read1_tmp", "read 1 byte from open /tmp file"),
        ("mmap4k", "anonymous mmap 4 KiB (syscall only)"),
        ("mmap32", "anonymous mmap (one call; 16 MiB on both ABIs)"),
        ("touch32", "touch one byte per page (same 16 MiB mapping)"),
        ("yield", "sched_yield, one runnable task"),
        ("yield2", "sched_yield, two runnable tasks (100 iters)"),
        ("open_close_disk", "open+close /disk/abibench.tmp (ATA-bound)"),
        ("write1_disk", "write 1 byte to open /disk file (ATA-bound)"),
        ("write64_disk", "write 64 bytes to open /disk file (ATA-bound)"),
        ("read64_disk", "read 64 bytes from /disk file (ATA-bound)"),
    ]
    md = []
    md.append(f"# ABI benchmark summary: {tag}")
    md.append("")
    md.append(f"- runs: {len(runs)} (medians shown)")
    md.append(f"- kernel-calibrated TSC: {tsc_hz} Hz "
              f"({tsc_hz / 1e9:.3f} GHz)")
    md.append("- cycles are guest TSC ticks under QEMU TCG, not real hardware")
    md.append("")
    md.append("| workload | native cyc/op | linux cyc/op | linux/native | "
              "native ns/op | linux ns/op |")
    md.append("|---|---:|---:|---:|---:|---:|")
    ratios = {}
    for name, label in order:
        a = line("NATIVE", name)
        b = line("LINUX", name)
        if not a or not b:
            continue
        ratio = b["median_cycles_per_op"] / a["median_cycles_per_op"]
        ratios[name] = ratio
        md.append(
            f"| {label} | {a['median_cycles_per_op']:.1f} | "
            f"{b['median_cycles_per_op']:.1f} | {ratio:.3f} | "
            f"{a['median_ns_per_op']:.1f} | {b['median_ns_per_op']:.1f} |"
        )
    md.append("")
    md.append("Linux-only probes (no native equivalent):")
    md.append("")
    md.append("| workload | median cyc/op | range |")
    md.append("|---|---:|---:|")
    for name in ("futex_wake_linuxonly", "futex_eagain_linuxonly",
                 "clock_gettime_linuxonly",
                 "mmap64_linuxonly", "touch64_linuxonly"):
        s = line("LINUX", name)
        if not s:
            continue
        md.append(f"| {name} | {s['median_cycles_per_op']:.1f} | "
                  f"{s['min_cycles_per_op']:.1f}..{s['max_cycles_per_op']:.1f} |")
    md.append("")
    md.append("The `/disk` rows include FFS2 + ATA latency (one write sync "
              "costs tens of ms under TCG) and are not ABI-dominated; `/tmp` "
              "rows are heap-backed.  The `/tmp` write rows are descriptor "
              "writes on both sides (native SYS_WRITE on an open file vs "
              "Linux write(2)); the `/disk` write rows use the native "
              "path-based SYS_WRITE_FILE, so those two are not matched.  See "
              "docs/PERFORMANCE.md for the full caveats.")
    md.append("")
    text = "\n".join(md) + "\n"
    with open(os.path.join(outdir, "summary.md"), "w") as f:
        f.write(text)
    with open(os.path.join(outdir, "summary.json"), "w") as f:
        json.dump({"tag": tag, "tsc_hz": tsc_hz, "runs": len(runs),
                   "stats": stats, "ratios": ratios}, f, indent=2)
    return text


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--runs", type=int, default=5)
    ap.add_argument("--tag", default="latest")
    ap.add_argument("--out", default=None)
    ap.add_argument("--quick", action="store_true")
    ap.add_argument("--no-build", action="store_true")
    ap.add_argument("--timeout", type=float, default=900.0)
    ap.add_argument("--kernel", default=KERNEL,
                    help="kernel.bin to boot (default build/kernel.bin)")
    ap.add_argument("--boot-timeout", type=float, default=90.0,
                    help="seconds allowed for the boot prompt (TCG under a "
                         "shared host can take far longer than 90 s)")
    ap.add_argument("--summarize", default=None,
                    help="summarize an existing results directory and exit")
    args = ap.parse_args()

    if args.summarize:
        d = args.summarize
        runs = []
        i = 1
        while True:
            p = os.path.join(d, f"run{i}.log")
            if not os.path.exists(p):
                break
            blob = open(p, "rb").read()
            m = TSC_RE.search(blob)
            if m is None:
                print(f"{p}: TSC line missing")
                return 1
            tsc = int(m.group(1)) * 1_000_000_000 + int(m.group(2)) * 1_000_000
            runs.append({"tsc": tsc, "rows": parse_lines(blob)})
            i += 1
        if not runs:
            print(f"no runN.log files in {d}")
            return 1
        text = summarize(runs[-1]["tsc"], runs, d, args.tag)
        print(text)
        return 0

    if not os.path.exists(BIOS):
        print("missing build/ferrum-bios.img; run make")
        return 2
    outdir = args.out or os.path.join(ROOT, "tests", "perf", "results", args.tag)
    os.makedirs(outdir, exist_ok=True)

    hostfs = build_all(args.no_build)
    mode = "quick" if args.quick else "all"
    good = []
    tsc_hz = 0
    attempt = 0
    while len(good) < args.runs:
        attempt += 1
        if attempt > args.runs * 2:
            print("too many failed attempts")
            return 1
        work = tempfile.mkdtemp(prefix="ferrum-perf-work-")
        try:
            tsc_hz, rows, blob = run_once(hostfs, work, mode, args.timeout,
                                              args.kernel, args.boot_timeout)
        except Exception as e:  # one retry per failed run
            print(f"run {attempt} failed: {e}")
            work2 = tempfile.mkdtemp(prefix="ferrum-perf-work-")
            try:
                tsc_hz, rows, blob = run_once(hostfs, work2, mode, args.timeout,
                                                  args.kernel, args.boot_timeout)
            except Exception as e2:
                print(f"run {attempt} retry failed: {e2}")
                return 1
            finally:
                shutil.rmtree(work, ignore_errors=True)
                shutil.rmtree(work2, ignore_errors=True)
        else:
            shutil.rmtree(work, ignore_errors=True)
        idx = len(good) + 1
        with open(os.path.join(outdir, f"run{idx}.log"), "wb") as f:
            f.write(blob)
        good.append({"tsc": tsc_hz, "rows": rows})
        print(f"run {idx}/{args.runs}: {len(rows)} rows, TSC {tsc_hz} Hz")

    text = summarize(tsc_hz, good, outdir, args.tag)
    print()
    print(text)
    print(f"raw logs + summary: {outdir}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
