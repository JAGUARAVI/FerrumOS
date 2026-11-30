#!/usr/bin/env python3
"""Matched before/after benchmark for the P2 PTY / AF_UNIX wait queues.

Builds `tests/perf/ipc_waitq.c` as a static glibc binary, injects it into a
copy of the FFS2 image, boots the BIOS image under QEMU/TCG and runs the same
binary against both kernel paths in one boot:

    waitmode pty  waitq|legacy
    waitmode unix waitq|legacy

`waitq` is the pinned intrusive queue; `legacy` is the historical
single-waiter + `block_ticks(2)` path kept behind the runtime switch for this
measurement.  The workload, binary, image and boot are identical for both
modes; only the kernel wait path changes.

Usage:
  python3 tests/perf/ipc_waitq_bench.py --runs 3 --lat 300 --thr 524288
  python3 tests/perf/ipc_waitq_bench.py --quick
Outputs serial.log + summary.json/summary.md under
tests/perf/results/ipc-waitq-<tag>/ unless --out is given.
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
STAGE1 = os.path.join(BUILD, "stage1.bin")
STAGE2 = os.path.join(BUILD, "stage2.bin")
SOURCE = os.path.join(ROOT, "tests", "perf", "ipc_waitq.c")
# Prefer the repository's slot wrapper so a benchmark never runs outside the
# same QEMU admission policy as the test suite.
QEMU_BIN = os.path.join(ROOT, "tools", "qemu-slots", "qemu-system-x86_64")

LAT_RE = re.compile(
    rb"IPCWAIT lat kind=(pty|unix)(?: load=(\d+))? n=(\d+) median_us=(\d+) "
    rb"min_us=(\d+) max_us=(\d+) p90_us=(\d+) median_cyc=(\d+) "
    rb"tsc_per_us=([0-9.]+)"
)
THR_RE = re.compile(
    rb"IPCWAIT thr kind=(pty|unix) bytes=(\d+) us=(\d+) mb_s=([0-9.]+)"
    rb"(?: cpu_us=(\d+))?"
)
MULTI_RE = re.compile(
    rb"IPCWAIT multi kind=(pty|unix) n=(\d+) median_us=(\d+) min_us=(\d+) "
    rb"max_us=(\d+) p90_us=(\d+)(?: cpu_us=(\d+))?"
)
EXIT_RE = re.compile(rb"linux: pid \d+ exited \(0\)")


class Qemu:
    def __init__(self, image: str):
        self.dir = tempfile.mkdtemp(prefix="ferrum-ipcbench-")
        self.sock = os.path.join(self.dir, "serial.sock")
        self.image = image
        self.proc = None
        self.ser = None
        self.buf = b""
        self.raw = bytearray()

    def start(self):
        self.proc = subprocess.Popen(
            [
                QEMU_BIN, "-M", "pc", "-cpu", "max", "-m", "512",
                "-smp", "1",
                "-drive", f"file={self.image},format=raw,if=ide",
                "-nic", "none", "-display", "none", "-no-reboot",
                "-serial", f"unix:{self.sock},server=on,wait=on",
            ],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        deadline = time.time() + 120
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

    def read_until(self, pattern, timeout=600.0):
        buf = self.buf
        self.buf = b""
        end = time.time() + timeout
        while time.time() < end:
            if self.proc.poll() is not None:
                break
            try:
                d = self.ser.recv(65536)
            except socket.timeout:
                d = b""
            if d:
                buf += d
                self.raw += d
            if re.search(pattern, buf):
                break
        return buf

    def send(self, text):
        for ch in (text + "\n").encode():
            start = len(self.buf)
            self.ser.sendall(bytes([ch]))
            want = b"\n" if ch == 0x0a else bytes([ch])
            deadline = time.time() + 60.0
            seen = False
            while time.time() < deadline:
                try:
                    d = self.ser.recv(65536)
                except socket.timeout:
                    continue
                if d:
                    self.buf += d
                    self.raw += d
                    if want in self.buf[start:]:
                        seen = True
                        break
            if not seen:
                raise RuntimeError(f"serial echo timeout after {text!r}")
        # Retain post-echo output: the command may print its first lines in
        # the same serial burst as the newline echo.

    def stop(self):
        try:
            # Preserve the raw serial stream even when a probe or guest dies;
            # the structured summary is only written after a clean run.
            if self.raw:
                with open(os.path.join(tempfile.gettempdir(),
                                       "ipcbench-last-serial.log"), "wb") as f:
                    f.write(self.raw)
        except OSError:
            pass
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


def make_disk(fs: str, out: str) -> None:
    subprocess.run(
        [
            sys.executable, os.path.join(ROOT, "tools", "mkdisk.py"),
            "--stage1", STAGE1, "--stage2", STAGE2, "--kernel", KERNEL,
            "--fs", fs, "--out", out,
        ],
        check=True, stdout=subprocess.DEVNULL,
    )


def run_probe(q: Qemu, args: str, timeout: float):
    q.send(f"linux /disk/bin/ipcbench {args}")
    return q.read_until(rb"ferrum:/# ", timeout)


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--runs", type=int, default=3)
    ap.add_argument("--lat", type=int, default=300)
    ap.add_argument("--multi", type=int, default=100,
                    help="rounds for the 4-reader one-endpoint test")
    ap.add_argument("--thr", type=int, default=4 * 1024 * 1024)
    ap.add_argument("--quick", action="store_true", help="1 run, 100 lat samples, 64 KiB")
    ap.add_argument("--tag", default="manual")
    ap.add_argument("--out", default=None)
    ap.add_argument("--no-build", action="store_true", help="reuse an existing image")
    ap.add_argument("--keep-work", action="store_true")
    a = ap.parse_args()
    if a.quick:
        a.runs, a.lat, a.multi, a.thr = 1, 100, 20, 64 * 1024
    if a.runs < 1:
        print("--runs must be >= 1", file=sys.stderr)
        return 2
    if not a.no_build:
        env = dict(os.environ)
        env["PATH"] = env.get("HOME", "/root") + "/.cargo/bin:" + env.get("PATH", "")
        subprocess.run(["make", "-j4"], cwd=ROOT, check=True, env=env,
                       stdout=subprocess.DEVNULL)
    for path in (BIOS, FS_BASE, KERNEL, STAGE1, STAGE2):
        if not os.path.exists(path):
            print(f"missing {path}; run make all")
            return 2
    if shutil.which("gcc") is None:
        print("ipc-waitq: gcc not found")
        return 2

    work = tempfile.mkdtemp(prefix="ferrum-ipcbench-work-")
    transcript: list[bytes] = []
    rows: list[dict] = []
    failures: list[str] = []
    gate_ok = False
    try:
        probe = os.path.join(work, "ipcbench")
        subprocess.run(["gcc", "-static", "-O2", "-no-pie", SOURCE, "-o", probe],
                       check=True)
        fs = os.path.join(work, "ffs2.img")
        shutil.copyfile(FS_BASE, fs)
        subprocess.run([build_hostfs(), "--image", fs, "--put", probe,
                        "/bin/ipcbench"], check=True,
                       stdout=subprocess.DEVNULL)
        disk = os.path.join(work, "disk.img")
        make_disk(fs, disk)
        q = Qemu(disk)
        try:
            q.start()
            boot = q.read_until(rb"ferrum:/# ", 2400)
            transcript.append(boot)
            if b"FerrumOS" not in boot:
                failures.append("kernel did not boot")

            # Correctness gate on the waitq path, before any timing.
            q.send("waitmode pty waitq")
            q.read_until(rb"ferrum:/# ", 30)
            q.send("waitmode unix waitq")
            q.read_until(rb"ferrum:/# ", 30)
            out = run_probe(q, "gate", 600)
            transcript.append(out)
            if b"IPCWAIT-RESULT PASS failures=0" not in out:
                failures.append("wait-queue gate failed")
            if EXIT_RE.search(out):
                gate_ok = True
            else:
                failures.append("gate process did not exit 0")

            # Warm both paths in both subsystems once, then alternate order so
            # TCG drift cannot systematically favour one mode.
            for kind in ("pty", "unix"):
                for mode in ("waitq", "legacy"):
                    q.send(f"waitmode {kind} {mode}")
                    transcript.append(q.read_until(rb"ferrum:/# ", 30))
                    run_probe(q, f"{kind}lat 10", 120)
                    run_probe(q, f"{kind}multi 5", 120)
                    run_probe(q, f"{kind}thr 32768", 120)

            for r in range(a.runs):
                order = ("waitq", "legacy") if r % 2 == 0 else ("legacy", "waitq")
                for kind in ("pty", "unix"):
                    for mode in order:
                        q.send(f"waitmode {kind} {mode}")
                        transcript.append(q.read_until(rb"ferrum:/# ", 30))
                        out = run_probe(q, f"{kind}lat {a.lat}", 300)
                        transcript.append(out)
                        m = LAT_RE.search(out)
                        if not m:
                            failures.append(f"run {r} {kind} {mode}: no latency line")
                        else:
                            rows.append({
                                "kind": kind, "metric": "lat", "mode": mode,
                                "run": r, "n": int(m.group(3)),
                                "median_us": int(m.group(4)),
                                "min_us": int(m.group(5)),
                                "max_us": int(m.group(6)),
                                "p90_us": int(m.group(7)),
                                "median_cyc": int(m.group(8)),
                                "tsc_per_us": float(m.group(9)),
                            })
                        if not EXIT_RE.search(out):
                            failures.append(f"run {r} {kind} {mode}: lat process failed")

                        q.send(f"waitmode {kind} {mode}")
                        transcript.append(q.read_until(rb"ferrum:/# ", 30))
                        out = run_probe(q, f"{kind}multi {a.multi}", 300)
                        transcript.append(out)
                        m = MULTI_RE.search(out)
                        if not m:
                            failures.append(f"run {r} {kind} {mode}: no multi line")
                        else:
                            rows.append({
                                "kind": kind, "metric": "multi", "mode": mode,
                                "run": r, "n": int(m.group(2)),
                                "median_us": int(m.group(3)),
                                "min_us": int(m.group(4)),
                                "max_us": int(m.group(5)),
                                "p90_us": int(m.group(6)),
                                "cpu_us": int(m.group(7)) if m.group(7) else 0,
                            })
                        if not EXIT_RE.search(out):
                            failures.append(f"run {r} {kind} {mode}: multi process failed")

                        q.send(f"waitmode {kind} {mode}")
                        transcript.append(q.read_until(rb"ferrum:/# ", 30))
                        out = run_probe(q, f"{kind}thr {a.thr}", 300)
                        transcript.append(out)
                        m = THR_RE.search(out)
                        if not m:
                            failures.append(f"run {r} {kind} {mode}: no throughput line")
                        else:
                            rows.append({
                                "kind": kind, "metric": "thr", "mode": mode,
                                "run": r, "bytes": int(m.group(2)),
                                "us": int(m.group(3)),
                                "mb_s": float(m.group(4)),
                                "cpu_us": int(m.group(5)) if m.group(5) else 0,
                            })
                        if not EXIT_RE.search(out):
                            failures.append(f"run {r} {kind} {mode}: thr process failed")

            q.send("shutdown")
            time.sleep(1)
        finally:
            q.stop()
    finally:
        if not a.keep_work:
            shutil.rmtree(work, ignore_errors=True)

    outdir = a.out or os.path.join(ROOT, "tests", "perf", "results",
                                   f"ipc-waitq-{a.tag}")
    os.makedirs(outdir, exist_ok=True)
    with open(os.path.join(outdir, "serial.log"), "wb") as f:
        f.write(b"\n--- step ---\n".join(transcript))
    with open(os.path.join(outdir, "summary.json"), "w") as f:
        json.dump({"args": vars(a), "rows": rows, "failures": failures}, f, indent=2)

    print()
    print("PTY / AF_UNIX wait-queue benchmark (same boot, QEMU/TCG)")
    print("  gate: " + ("PASS (wake/cancel/lost-wakeup)" if gate_ok else "FAIL"))
    summary: dict[str, dict[str, float]] = {}
    for kind in ("pty", "unix"):
        print()
        print(f"  {kind} latency: 1-byte ping-pong")
        print("  mode    run   n     median_us  min_us  p90_us  max_us")
        lat = [r for r in rows if r["kind"] == kind and r["metric"] == "lat"]
        for r in lat:
            print(f"  {r['mode']:<7} {r['run']:<5} {r['n']:<5} "
                  f"{r['median_us']:>9} {r['min_us']:>7} {r['p90_us']:>7} "
                  f"{r['max_us']:>7}")
        for mode in ("waitq", "legacy"):
            vals = [r["median_us"] for r in lat if r["mode"] == mode]
            if vals:
                summary.setdefault(kind, {})[mode] = statistics.median(vals)
                print(f"  {mode:<7} across-run median: "
                      f"{summary[kind][mode]:.1f} us (runs: {vals})")
        if kind in summary and "waitq" in summary[kind] and "legacy" in summary[kind]:
            print(f"  speedup: {summary[kind]['legacy'] / summary[kind]['waitq']:.2f}x")

        print()
        print(f"  {kind} multi-waiter delivery (4 readers, one endpoint)")
        print("  mode    run   n     median_us  min_us  p90_us  max_us  cpu_us")
        multi = [r for r in rows if r["kind"] == kind and r["metric"] == "multi"]
        for r in multi:
            print(f"  {r['mode']:<7} {r['run']:<5} {r['n']:<5} "
                  f"{r['median_us']:>9} {r['min_us']:>7} {r['p90_us']:>7} "
                  f"{r['max_us']:>7} {r['cpu_us']:>7}")
        for mode in ("waitq", "legacy"):
            vals = [r["median_us"] for r in multi if r["mode"] == mode]
            if vals:
                summary.setdefault(kind, {})[mode + "_multi"] = statistics.median(vals)
                print(f"  {mode:<7} across-run median: "
                      f"{summary[kind][mode + '_multi']:.1f} us (runs: {vals})")
        if (kind in summary and "waitq_multi" in summary[kind]
                and "legacy_multi" in summary[kind]):
            print(f"  speedup: {summary[kind]['legacy_multi'] / summary[kind]['waitq_multi']:.2f}x")

        print()
        print(f"  {kind} throughput: {a.thr} bytes")
        print("  mode    run   us        MiB/s     cpu_us")
        thr = [r for r in rows if r["kind"] == kind and r["metric"] == "thr"]
        for r in thr:
            print(f"  {r['mode']:<7} {r['run']:<5} {r['us']:>9} {r['mb_s']:>9.3f} "
                  f"{r['cpu_us']:>9}")
        for mode in ("waitq", "legacy"):
            vals = [r["mb_s"] for r in thr if r["mode"] == mode]
            if vals:
                summary.setdefault(kind, {})[mode + "_thr"] = statistics.median(vals)
                print(f"  {mode:<7} median: {summary[kind][mode + '_thr']:.3f} MiB/s")
        if (kind in summary and "waitq_thr" in summary[kind]
                and "legacy_thr" in summary[kind]):
            print(f"  ratio: {summary[kind]['waitq_thr'] / summary[kind]['legacy_thr']:.2f}x legacy")

    print()
    if failures:
        print("  RESULT: FAIL")
        for f in failures:
            print("   ", f)
    else:
        print("  RESULT: PASS")
    print(f"  log: {os.path.join(outdir, 'serial.log')}")

    with open(os.path.join(outdir, "summary.md"), "w") as f:
        f.write("# PTY / AF_UNIX wait-queue benchmark\n\n")
        f.write(f"args: `{vars(a)}`\n\n")
        f.write("Both modes run in one boot on the same binary and image; "
                "`waitmode` selects the kernel path.\n")
        for kind in ("pty", "unix"):
            f.write(f"\n## {kind}: 1-byte ping-pong latency\n\n")
            f.write("| mode | run | n | median us | min us | p90 us | max us |\n")
            f.write("|---|---|---|---|---|---|---|\n")
            for r in rows:
                if r["kind"] == kind and r["metric"] == "lat":
                    f.write(f"| {r['mode']} | {r['run']} | {r['n']} | "
                            f"{r['median_us']} | {r['min_us']} | {r['p90_us']} | "
                            f"{r['max_us']} |\n")
            for mode in ("waitq", "legacy"):
                vals = [r["median_us"] for r in rows
                        if r["kind"] == kind and r["metric"] == "lat"
                        and r["mode"] == mode]
                if vals:
                    f.write(f"\n{mode} across-run median: {statistics.median(vals):.1f} us\n")
            f.write(f"\n## {kind}: multi-waiter delivery (4 readers)\n\n")
            f.write("| mode | run | n | median us | min us | p90 us | max us |\n")
            f.write("|---|---|---|---|---|---|---|\n")
            for r in rows:
                if r["kind"] == kind and r["metric"] == "multi":
                    f.write(f"| {r['mode']} | {r['run']} | {r['n']} | "
                            f"{r['median_us']} | {r['min_us']} | {r['p90_us']} | "
                            f"{r['max_us']} |\n")
            for mode in ("waitq", "legacy"):
                vals = [r["median_us"] for r in rows
                        if r["kind"] == kind and r["metric"] == "multi"
                        and r["mode"] == mode]
                if vals:
                    f.write(f"\n{mode} across-run median: {statistics.median(vals):.1f} us\n")
            f.write(f"\n## {kind}: throughput\n\n| mode | run | us | MiB/s |\n")
            f.write("|---|---|---|---|\n")
            for r in rows:
                if r["kind"] == kind and r["metric"] == "thr":
                    f.write(f"| {r['mode']} | {r['run']} | {r['us']} | "
                            f"{r['mb_s']:.3f} |\n")
            for mode in ("waitq", "legacy"):
                vals = [r["mb_s"] for r in rows
                        if r["kind"] == kind and r["metric"] == "thr"
                        and r["mode"] == mode]
                if vals:
                    f.write(f"\n{mode} median: {statistics.median(vals):.3f} MiB/s\n")
        if failures:
            f.write("\nFailures:\n")
            for x in failures:
                f.write(f"- {x}\n")
    return 0 if not failures else 1


if __name__ == "__main__":
    sys.exit(main())
