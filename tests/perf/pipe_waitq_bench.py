#!/usr/bin/env python3
"""Matched before/after benchmark for the P8/O5 pipe wait queues.

Builds tests/perf/pipe_waitq.c as a static glibc binary, injects it into a
copy of the FerrumFS image, boots the BIOS image under QEMU/TCG and runs the
same binary against both kernel paths in one boot:

    pipewait waitq   per-pipe waiter queues (new)
    pipewait legacy  block_ticks(2) polling (historical baseline)

The gate mode also checks multi-waiter wakeup, blocking-read EOF, blocked
writer EPIPE, O_NONBLOCK EAGAIN and poll/select readiness.

Usage:
  python3 tests/perf/pipe_waitq_bench.py --runs 3 --lat 500 --thr 4194304
  python3 tests/perf/pipe_waitq_bench.py --quick     # smoke
Outputs raw serial log + summary.json/summary.md under
tests/perf/results/pipe-waitq-<tag>/ unless --out is given.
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
FS_BASE = os.path.join(BUILD, "ferrumfs.img")
KERNEL = os.path.join(BUILD, "kernel.bin")
SOURCE = os.path.join(ROOT, "tests", "perf", "pipe_waitq.c")

LAT_RE = re.compile(
    rb"PIPEBENCH lat n=(\d+) median_us=(\d+) min_us=(\d+) max_us=(\d+) "
    rb"p90_us=(\d+) median_cyc=(\d+) tsc_per_us=([0-9.]+)"
)
THR_RE = re.compile(
    rb"PIPEBENCH thr bytes=(\d+) us=(\d+) mb_s=([0-9.]+)"
)
MODE_RE = re.compile(rb"pipewait: mode=(waitq|legacy)")


class Qemu:
    def __init__(self, image: str, smp: int = 1):
        self.dir = tempfile.mkdtemp(prefix="ferrum-pipebench-")
        self.sock = os.path.join(self.dir, "serial.sock")
        self.image = image
        self.smp = smp
        self.proc = None
        self.ser = None
        self.log = bytearray()

    def start(self):
        self.proc = subprocess.Popen(
            [
                "qemu-system-x86_64", "-M", "pc", "-cpu", "max", "-m", "1024",
                "-smp", str(self.smp),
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

    def read_until(self, pattern, timeout=300.0):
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


def build_hostfs() -> str:
    exe = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
    if os.path.exists(exe):
        return exe
    env = dict(os.environ)
    env["PATH"] = env.get("HOME", "/root") + "/.cargo/bin:" + env.get("PATH", "")
    subprocess.run(["cargo", "build", "--release"], cwd=os.path.join(ROOT, "hostfs"),
                   check=True, env=env, stdout=subprocess.DEVNULL)
    return exe


def run_probe(q: Qemu, args: str, timeout: float):
    q.send(f"linux /disk/bin/pipebench {args}")
    out = q.read_until(rb"ferrum:/# ", timeout)
    return out


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--runs", type=int, default=3)
    ap.add_argument("--lat", type=int, default=500)
    ap.add_argument("--thr", type=int, default=4 * 1024 * 1024)
    ap.add_argument("--quick", action="store_true", help="1 run, 100 lat samples, 512 KiB")
    ap.add_argument("--tag", default="manual")
    ap.add_argument("--out", default=None)
    ap.add_argument("--smp", type=int, default=1)
    ap.add_argument("--no-build", action="store_true", help="reuse an existing BIOS image")
    ap.add_argument("--keep-work", action="store_true")
    a = ap.parse_args()
    if a.quick:
        a.runs, a.lat, a.thr = 1, 100, 512 * 1024
    if a.runs < 1:
        print("--runs must be >= 1", file=sys.stderr)
        return 2
    if not a.no_build:
        env = dict(os.environ)
        env["PATH"] = env.get("HOME", "/root") + "/.cargo/bin:" + env.get("PATH", "")
        subprocess.run(["make", "-j4"], cwd=ROOT, check=True, env=env,
                       stdout=subprocess.DEVNULL)
    for path in (BIOS, FS_BASE, KERNEL):
        if not os.path.exists(path):
            print(f"missing {path}; run make all")
            return 2
    if shutil.which("gcc") is None:
        print("pipe-waitq: gcc not found")
        return 2

    work = tempfile.mkdtemp(prefix="ferrum-pipebench-work-")
    transcript = []
    rows = []
    gate_ok = False
    failures = []
    try:
        probe = os.path.join(work, "pipebench")
        subprocess.run(
            ["gcc", "-static", "-O2", "-no-pie", SOURCE, "-o", probe],
            check=True,
        )
        fs = os.path.join(work, "ferrumfs.img")
        shutil.copyfile(FS_BASE, fs)
        hostfs = build_hostfs()
        subprocess.run([hostfs, "--image", fs, "--put", probe, "/bin/pipebench"],
                       check=True, stdout=subprocess.DEVNULL)
        disk = os.path.join(work, "disk.img")
        subprocess.run(
            [
                sys.executable, os.path.join(ROOT, "tools", "mkdisk.py"),
                "--stage1", os.path.join(BUILD, "stage1.bin"),
                "--stage2", os.path.join(BUILD, "stage2.bin"),
                "--kernel", KERNEL, "--fs", fs, "--out", disk,
            ],
            check=True, stdout=subprocess.DEVNULL,
        )
        q = Qemu(disk, a.smp)
        try:
            q.start()
            boot = q.read_until(rb"ferrum:/# ", 120)
            transcript.append(boot)
            if b"FerrumOS" not in boot:
                failures.append("kernel did not boot")

            # Correctness gate on the new path, before any timing.
            q.send("pipewait waitq")
            transcript.append(q.read_until(rb"ferrum:/# ", 30))
            gate_out = run_probe(q, "gate", 180)
            transcript.append(gate_out)
            if b"PIPEGATE RESULT PASS failures=0" not in gate_out:
                failures.append("wait-queue gate failed")
            if re.search(rb"linux: pid \d+ exited \(0\)", gate_out):
                gate_ok = True
            else:
                failures.append("gate process did not exit 0")

            # Warm both paths once, then alternate their order per round so a
            # thermal/TCG drift cannot favor either mode.
            for mode in ("waitq", "legacy"):
                q.send(f"pipewait {mode}")
                transcript.append(q.read_until(rb"ferrum:/# ", 30))
                run_probe(q, f"lat 20", 120)
                run_probe(q, f"thr 65536", 120)

            for r in range(a.runs):
                order = ("waitq", "legacy") if r % 2 == 0 else ("legacy", "waitq")
                for mode in order:
                    q.send(f"pipewait {mode}")
                    transcript.append(q.read_until(rb"ferrum:/# ", 30))
                    out = run_probe(q, f"lat {a.lat}", 300)
                    transcript.append(out)
                    m = LAT_RE.search(out)
                    if not m:
                        failures.append(f"run {r} {mode}: no latency line")
                        continue
                    row = {
                        "kind": "lat", "mode": mode, "run": r,
                        "n": int(m.group(1)), "median_us": int(m.group(2)),
                        "min_us": int(m.group(3)), "max_us": int(m.group(4)),
                        "p90_us": int(m.group(5)), "median_cyc": int(m.group(6)),
                        "tsc_per_us": float(m.group(7)),
                    }
                    if not re.search(rb"linux: pid \d+ exited \(0\)", out):
                        failures.append(f"run {r} {mode}: lat process failed")
                    rows.append(row)

                    q.send(f"pipewait {mode}")
                    transcript.append(q.read_until(rb"ferrum:/# ", 30))
                    out = run_probe(q, f"thr {a.thr}", 300)
                    transcript.append(out)
                    m = THR_RE.search(out)
                    if not m:
                        failures.append(f"run {r} {mode}: no throughput line")
                        continue
                    row = {
                        "kind": "thr", "mode": mode, "run": r,
                        "bytes": int(m.group(1)), "us": int(m.group(2)),
                        "mb_s": float(m.group(3)),
                    }
                    if not re.search(rb"linux: pid \d+ exited \(0\)", out):
                        failures.append(f"run {r} {mode}: thr process failed")
                    rows.append(row)

            q.send("shutdown")
            time.sleep(1)
        finally:
            q.stop()
    finally:
        if not a.keep_work:
            shutil.rmtree(work, ignore_errors=True)

    outdir = a.out or os.path.join(ROOT, "tests", "perf", "results", f"pipe-waitq-{a.tag}")
    os.makedirs(outdir, exist_ok=True)
    with open(os.path.join(outdir, "serial.log"), "wb") as f:
        f.write(b"\n--- step ---\n".join(transcript))
    with open(os.path.join(outdir, "summary.json"), "w") as f:
        json.dump({"args": vars(a), "rows": rows, "failures": failures}, f, indent=2)

    print()
    print("Pipe wait-queue benchmark (same boot, QEMU/TCG)")
    if gate_ok:
        print("  gate: PASS (multi-waiter, EOF, EPIPE, nonblock, poll/select)")
    else:
        print("  gate: FAIL")
    print()
    print("  latency: 1-byte ping-pong through two pipes")
    print("  mode    run   n     median_us  min_us  p90_us  max_us")
    lat_rows = [r for r in rows if r["kind"] == "lat"]
    thr_rows = [r for r in rows if r["kind"] == "thr"]
    for r in lat_rows:
        print(f"  {r['mode']:<7} {r['run']:<5} {r['n']:<5} "
              f"{r['median_us']:>9} {r['min_us']:>7} {r['p90_us']:>7} {r['max_us']:>7}")
    summary = {}
    for mode in ("waitq", "legacy"):
        vals = [r["median_us"] for r in lat_rows if r["mode"] == mode]
        if vals:
            summary[mode] = statistics.median(vals)
            print(f"  {mode:<7} across-run median of per-run medians: "
                  f"{summary[mode]:.1f} us  (runs: {vals})")
    if "waitq" in summary and "legacy" in summary and summary["waitq"] > 0:
        print(f"  speedup: {summary['legacy'] / summary['waitq']:.2f}x")
    print()
    print(f"  throughput: {a.thr} bytes one writer / one reader")
    print("  mode    run   us        MiB/s")
    for r in thr_rows:
        print(f"  {r['mode']:<7} {r['run']:<5} {r['us']:>9} {r['mb_s']:>9.3f}")
    thr_summary = {}
    for mode in ("waitq", "legacy"):
        vals = [r["mb_s"] for r in thr_rows if r["mode"] == mode]
        if vals:
            thr_summary[mode] = statistics.median(vals)
            print(f"  {mode:<7} median: {thr_summary[mode]:.3f} MiB/s")
    if "waitq" in thr_summary and thr_summary["waitq"] > 0 and "legacy" in thr_summary:
        print(f"  ratio: {thr_summary['waitq'] / thr_summary['legacy']:.2f}x legacy")
    print()
    if failures:
        print("  RESULT: FAIL")
        for f in failures:
            print("   ", f)
    else:
        print("  RESULT: PASS")
    print(f"  log: {os.path.join(outdir, 'serial.log')}")

    with open(os.path.join(outdir, "summary.md"), "w") as f:
        f.write("# Pipe wait-queue benchmark\n\n")
        f.write(f"args: `{vars(a)}`\n\n")
        f.write("## 1-byte ping-pong latency\n\n")
        f.write("| mode | run | n | median us | min us | p90 us | max us |\n")
        f.write("|---|---|---|---|---|---|---|\n")
        for r in lat_rows:
            f.write(f"| {r['mode']} | {r['run']} | {r['n']} | {r['median_us']} | "
                    f"{r['min_us']} | {r['p90_us']} | {r['max_us']} |\n")
        for mode, v in summary.items():
            f.write(f"\n{mode} across-run median: {v:.1f} us\n")
        f.write("\n## Throughput\n\n| mode | run | us | MiB/s |\n|---|---|---|---|\n")
        for r in thr_rows:
            f.write(f"| {r['mode']} | {r['run']} | {r['us']} | {r['mb_s']:.3f} |\n")
        for mode, v in thr_summary.items():
            f.write(f"\n{mode} median: {v:.3f} MiB/s\n")
        if failures:
            f.write("\nFailures:\n")
            for x in failures:
                f.write(f"- {x}\n")
    return 0 if not failures else 1


if __name__ == "__main__":
    sys.exit(main())
