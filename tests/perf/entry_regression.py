#!/usr/bin/env python3
"""Entry/lifecycle regression + benchmark driver (Linux ABI, BIOS, TCG).

Injects three static probes into a copy of the FerrumFS image and boots one
guest per kernel:

  /disk/bin/nice-prio      priority regression (no sleep decay, stable nice)
  /disk/bin/thread-bench   pthread create+join (kernel-stack reuse A/B)
  /disk/bin/reserve-bench  64 GiB PROT_NONE reservation (lazy-mmap A/B)

Usage:
  python3 tests/perf/entry_regression.py --kernel build/kernel.bin --tag opt
  python3 tests/perf/entry_regression.py --kernel build/kernel.bin \
      --baseline-kernel /tmp/base-kernel.bin --smp 4 --tag entry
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
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from run_bench import BUILD, FS_BASE, PROMPT, parse_lines  # noqa: E402

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
PERF = os.path.join(ROOT, "tests", "perf")
RESULT_DIR = os.path.join(PERF, "results")
TSC_RE = re.compile(rb"TSC (\d+)\.(\d{3}) GHz")


class Qemu:
    def __init__(self, image: str, smp: int):
        self.dir = tempfile.mkdtemp(prefix="ferrum-entry-")
        self.sock = os.path.join(self.dir, "serial.sock")
        self.image = image
        self.smp = smp
        self.proc = None
        self.ser = None
        self.log = bytearray()

    def start(self):
        cmd = [
            "qemu-system-x86_64", "-M", "pc", "-cpu", "max", "-m", "1024",
            "-drive", f"file={self.image},format=raw,if=ide",
            "-nic", "none", "-display", "none", "-no-reboot",
            "-serial", f"unix:{self.sock},server=on,wait=on",
        ]
        if self.smp > 1:
            cmd[1:1] = ["-smp", str(self.smp)]
        self.proc = subprocess.Popen(cmd, stdout=subprocess.DEVNULL,
                                     stderr=subprocess.DEVNULL)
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


def make_disk(hostfs: str, work: str, kernel: str) -> str:
    fs = os.path.join(work, "ferrumfs.img")
    shutil.copyfile(FS_BASE, fs)
    for name in ("nice-prio", "thread-bench", "reserve-bench"):
        src = os.path.join(work, name)
        subprocess.run(["gcc", "-static", "-O2", "-no-pie", "-pthread",
                        os.path.join(PERF, {
                            "nice-prio": "nice_priority_probe.c",
                            "thread-bench": "thread_bench.c",
                            "reserve-bench": "reserve_bench.c",
                        }[name]), "-o", src], check=True)
        subprocess.run([hostfs, "--image", fs, "--put", src, f"/bin/{name}"],
                       check=True, stdout=subprocess.DEVNULL)
    disk = os.path.join(work, "disk.img")
    subprocess.run(
        [sys.executable, os.path.join(ROOT, "tools", "mkdisk.py"),
         "--stage1", os.path.join(BUILD, "stage1.bin"),
         "--stage2", os.path.join(BUILD, "stage2.bin"),
         "--kernel", kernel, "--fs", fs, "--out", disk],
        check=True, stdout=subprocess.DEVNULL,
    )
    return disk


def run_kernel(hostfs: str, kernel: str, smp: int, timeout: float):
    work = tempfile.mkdtemp(prefix="ferrum-entry-work-")
    q = Qemu(make_disk(hostfs, work, kernel), smp)
    transcript = []
    rows = {}
    checks = {}
    try:
        q.start()
        boot = q.read_until(PROMPT, 180)
        transcript.append(boot)
        if b"FerrumOS" not in boot:
            raise RuntimeError("kernel did not reach the shell prompt")
        hz = 0
        m = TSC_RE.search(boot)
        if m:
            hz = int(m.group(1)) * 1_000_000_000 + int(m.group(2)) * 1_000_000

        def command(cmd, expect):
            q.send(cmd)
            out = q.read_until(PROMPT, timeout)
            transcript.append(out)
            if expect not in out:
                tail = b"\n--- step ---\n".join(transcript)[-4000:]
                raise RuntimeError(
                    f"command failed: {cmd}\n" + tail.decode("utf-8", "replace"))
            return out

        # Two Linux tasks in one boot: the second one reuses the first one's
        # kernel-stack slot from the per-CPU cache.  A wrong reuse target (the
        # historical `kstack_top` bug put the frame in the previous slot)
        # corrupts the shell and this sequence then hangs or faults.
        command("linux", b"exited (0)")

        prio = command("linux /disk/bin/nice-prio", b"PRIO-DONE")
        for m in re.finditer(rb"^PRIO (\S+) (\S+) (ok|FAIL)\r?$", prio, re.M):
            name = m.group(1).decode()
            checks[name] = m.group(3) == b"ok"

        thread = command("linux /disk/bin/thread-bench 3", b"THREAD-BENCH done")
        for k, v in parse_lines(thread).items():
            cpo = v["total"] / v["n"]
            if k not in rows or cpo < rows[k]["total"] / rows[k]["n"]:
                rows[k] = v

        reserve = command("linux /disk/bin/reserve-bench 1", b"RESERVE-BENCH done")
        for k, v in parse_lines(reserve).items():
            cpo = v["total"] / v["n"]
            if k not in rows or cpo < rows[k]["total"] / rows[k]["n"]:
                rows[k] = v

        q.send("shutdown")
        time.sleep(1)
    finally:
        q.stop()
        shutil.rmtree(work, ignore_errors=True)
    return rows, checks, hz, b"\n--- step ---\n".join(transcript)


def cpo(rows, key):
    v = rows.get(key)
    return None if not v else v["total"] / v["n"]


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--kernel", default=os.path.join(BUILD, "kernel.bin"))
    ap.add_argument("--baseline-kernel", default=None)
    ap.add_argument("--smp", type=int, default=1,
                    help="guest CPUs; >1 makes the reap TLB shootdown visible")
    ap.add_argument("--tag", default="entry")
    ap.add_argument("--out", default=None)
    ap.add_argument("--timeout", type=float, default=1200.0)
    args = ap.parse_args()

    outdir = args.out or os.path.join(RESULT_DIR, args.tag)
    os.makedirs(outdir, exist_ok=True)
    hostfs = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
    if not os.path.exists(hostfs):
        print("missing hostfs; run make hostfs")
        return 2

    base = None
    if args.baseline_kernel:
        base = run_kernel(hostfs, args.baseline_kernel, args.smp, args.timeout)
        with open(os.path.join(outdir, "baseline.log"), "wb") as f:
            f.write(base[3])
    cand = run_kernel(hostfs, args.kernel, args.smp, args.timeout)
    with open(os.path.join(outdir, "candidate.log"), "wb") as f:
        f.write(cand[3])

    rows_b = base[0] if base else {}
    rows_a = cand[0]
    hz = cand[2] or (base[2] if base else 0)

    md = [f"# Entry/lifecycle regression: {args.tag}", ""]
    md.append(f"- QEMU TCG guest, smp={args.smp}; cycles are guest TSC, "
              "minimum over in-guest rounds")
    if hz:
        md.append(f"- guest TSC {hz / 1e9:.3f} GHz")
    md.append("")
    md.append("| row | baseline cyc/op | candidate cyc/op | ratio base/cand |")
    md.append("|---|---:|---:|---:|")
    for key in ("LINUX/thread_cj", "LINUX/reserve64g", "LINUX/reserve4k"):
        b = cpo(rows_b, key)
        a = cpo(rows_a, key)
        ratio = ""
        if b is not None and a:
            ratio = f"{b / a:.2f}x"
        bs = "n/a" if b is None else f"{b:.0f}"
        as_ = "n/a" if a is None else f"{a:.0f}"
        md.append(f"| {key[6:]} | {bs} | {as_} | {ratio} |")
    md.append("")
    md.append("| check | baseline | candidate |")
    md.append("|---|---|---|")
    checks_b = base[1] if base else {}
    for name in sorted(cand[1]):
        b = checks_b.get(name)
        bs = "n/a" if b is None else ("ok" if b else "FAIL")
        md.append(f"| {name} | {bs} | {'ok' if cand[1][name] else 'FAIL'} |")
    if base:
        md.append("")
        md.append(f"baseline priority checks: {sum(checks_b.values())}/"
                  f"{len(checks_b)} ok; candidate: "
                  f"{sum(cand[1].values())}/{len(cand[1])} ok")
    text = "\n".join(md) + "\n"
    print(text)
    with open(os.path.join(outdir, "summary.md"), "w") as f:
        f.write(text)
    with open(os.path.join(outdir, "summary.json"), "w") as f:
        json.dump({"tag": args.tag, "smp": args.smp,
                   "baseline_rows": {k: v["total"] / v["n"] for k, v in rows_b.items()},
                   "candidate_rows": {k: v["total"] / v["n"] for k, v in rows_a.items()},
                   "baseline_checks": checks_b, "candidate_checks": cand[1]},
                  f, indent=2)

    failed = [k for k, ok in cand[1].items() if not ok]
    if failed:
        print("failed checks: " + ", ".join(failed))
        return 1
    if len(cand[1]) < 9:
        print(f"expected 9 priority checks, saw {len(cand[1])}")
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
