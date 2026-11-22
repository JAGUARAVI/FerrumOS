#!/usr/bin/env python3
"""Repeated kernel context-switch measurements.

Boots one QEMU/TCG guest per run with the supplied `kernel.bin`, runs the
kernel `bench` command, and records the `int:`/`fpu:` context-switch rows
plus the within-boot `ab` matrix.  Each row is the minimum (and median) of
three 4000-switch samples inside the guest.

Usage:
  python3 tests/perf/run_ctx.py --kernel /tmp/base-kernel.bin --runs 3 \
      --tag ctx-base
  python3 tests/perf/run_ctx.py --kernel build/kernel.bin --runs 3 \
      --tag ctx-opt

Raw serial logs and summary.json/summary.md land in
tests/perf/results/<tag>/ (or --out DIR).  Minimum-of-runs is the headline
number because the TCG host is shared and can slow a guest by 3x.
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
PROMPT = rb"ferrum:/# "

FEAT_RE = re.compile(rb"features:.*pcid=(true|false) invpcid=(true|false)")
SCHED_RE = re.compile(rb"PCID=(on|off), lazy FPU=(on|off)")
INT_RE = re.compile(
    rb"^  int: min (\d+) cyc/switch, median (\d+) cyc/switch, (\d+) ns/switch",
    re.M,
)
FPU_RE = re.compile(
    rb"^  fpu: min (\d+) cyc/switch, median (\d+) cyc/switch, (\d+) ns/switch",
    re.M,
)
AB_RE = re.compile(
    rb"^  ab (\S+): int min (\d+)(?: med (\d+))? cyc/switch, "
    rb"fpu min (\d+)(?: med (\d+))? cyc/switch",
    re.M,
)


class Qemu:
    def __init__(self, image: str):
        self.dir = tempfile.mkdtemp(prefix="ferrum-ctx-")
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


def make_disk(kernel: str) -> str:
    work = tempfile.mkdtemp(prefix="ferrum-ctx-work-")
    fs = os.path.join(work, "ferrumfs.img")
    shutil.copyfile(FS_BASE, fs)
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


def parse_blob(blob: bytes):
    out = {"pcid": None, "invpcid": None, "pcid_on": None, "lazy_fpu": None,
           "int": None, "fpu": None, "ab": {}}
    m = FEAT_RE.search(blob)
    if m:
        out["pcid"] = m.group(1) == b"true"
        out["invpcid"] = m.group(2) == b"true"
    m = SCHED_RE.search(blob)
    if m:
        out["pcid_on"] = m.group(1) == b"on"
        out["lazy_fpu"] = m.group(2) == b"on"
    m = INT_RE.search(blob)
    if m:
        out["int"] = {"min": int(m.group(1)), "median": int(m.group(2)),
                      "ns": int(m.group(3))}
    m = FPU_RE.search(blob)
    if m:
        out["fpu"] = {"min": int(m.group(1)), "median": int(m.group(2)),
                      "ns": int(m.group(3))}
    for m in AB_RE.finditer(blob):
        out["ab"][m.group(1).decode()] = {
            "int_min": int(m.group(2)),
            "int_median": int(m.group(3)) if m.group(3) else None,
            "fpu_min": int(m.group(4)),
            "fpu_median": int(m.group(5)) if m.group(5) else None,
        }
    return out


def run_once(kernel: str, timeout: float):
    disk = make_disk(kernel)
    work = os.path.dirname(disk)
    q = Qemu(disk)
    try:
        q.start()
        boot = q.read_until(PROMPT, 120)
        if b"FerrumOS" not in boot:
            raise RuntimeError("kernel did not reach the shell prompt\n"
                               + boot.decode("utf-8", "replace")[-3000:])
        q.send("bench")
        # The context rows and the x87 self-check are printed before the A34
        # console benchmark, which can take many minutes under TCG.  Stop as
        # soon as the scheduler evidence is complete.
        out = q.read_until(rb"fpu state: (OK|FAIL)[^\r\n]*\r?\n", timeout)
        if not re.search(rb"fpu state: (OK|FAIL)", out):
            raise RuntimeError("context benchmark did not finish\n"
                               + out.decode("utf-8", "replace")[-3000:])
    finally:
        q.stop()
        shutil.rmtree(work, ignore_errors=True)
    blob = bytes(q.log)
    return parse_blob(blob), blob


def summary(runs, outdir, tag, kernel):
    def best(path):
        vals = []
        for r in runs:
            cur = r
            for p in path:
                if cur is None:
                    break
                cur = cur.get(p) if isinstance(cur, dict) else None
            if isinstance(cur, int):
                vals.append(cur)
        return vals

    def minmed(path):
        v = best(path)
        if not v:
            return None
        return min(v), statistics.median(v)

    rows = [("int", ("int", "min")), ("fpu", ("fpu", "min"))]
    for name in sorted({k for r in runs for k in r["ab"]}):
        rows.append((f"ab {name} int", ("ab", name, "int_min")))
        rows.append((f"ab {name} fpu", ("ab", name, "fpu_min")))

    md = [f"# Context-switch benchmark: {tag}", ""]
    md.append(f"- kernel: `{kernel}`")
    md.append(f"- runs: {len(runs)} (minimum and median across boots)")
    md.append(f"- PCID reported: {runs[0]['pcid']} / INVPCID: "
              f"{runs[0]['invpcid']} / scheduler PCID={runs[0]['pcid_on']} "
              f"lazy FPU={runs[0]['lazy_fpu']}")
    md.append("- 4000 switches per sample, 3 samples per row, 2 kernel tasks")
    md.append("")
    md.append("| row | min cyc/switch | median of run minima |")
    md.append("|---|---:|---:|")
    stats = {}
    for label, path in rows:
        v = minmed(path)
        if v is None:
            continue
        stats[label] = {"min": v[0], "median": v[1]}
        md.append(f"| {label} | {v[0]} | {v[1]:.0f} |")
    md.append("")
    text = "\n".join(md) + "\n"
    with open(os.path.join(outdir, "summary.md"), "w") as f:
        f.write(text)
    with open(os.path.join(outdir, "summary.json"), "w") as f:
        json.dump({"tag": tag, "kernel": kernel, "runs": len(runs),
                   "pcid": runs[0]["pcid"], "invpcid": runs[0]["invpcid"],
                   "pcid_on": runs[0]["pcid_on"],
                   "lazy_fpu": runs[0]["lazy_fpu"], "stats": stats}, f,
                  indent=2)
    return text


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--kernel", default=KERNEL)
    ap.add_argument("--runs", type=int, default=3)
    ap.add_argument("--tag", default="ctx")
    ap.add_argument("--out", default=None)
    ap.add_argument("--timeout", type=float, default=900.0)
    args = ap.parse_args()

    if not os.path.exists(args.kernel):
        print(f"missing kernel: {args.kernel}")
        return 2
    if not os.path.exists(BIOS) or not os.path.exists(FS_BASE):
        print("missing build images; run make first")
        return 2
    outdir = args.out or os.path.join(ROOT, "tests", "perf", "results", args.tag)
    os.makedirs(outdir, exist_ok=True)
    good = []
    attempt = 0
    while len(good) < args.runs:
        attempt += 1
        if attempt > args.runs * 2:
            print("too many failed attempts")
            return 1
        try:
            r, blob = run_once(args.kernel, args.timeout)
        except Exception as e:
            print(f"run {attempt} failed: {e}")
            continue
        if r["int"] is None:
            print(f"run {attempt}: context rows missing")
            continue
        good.append(r)
        with open(os.path.join(outdir, f"run{len(good)}.log"), "wb") as f:
            f.write(blob)
        print(f"run {len(good)}: int {r['int']['min']} cyc/switch, "
              f"fpu {r['fpu']['min']} cyc/switch")
    text = summary(good, outdir, args.tag, args.kernel)
    print(text)
    return 0


if __name__ == "__main__":
    sys.exit(main())
