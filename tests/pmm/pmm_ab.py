#!/usr/bin/env python3
"""Matched A/B allocator benchmark: old bitmap PMM vs buddy PMM.

Both kernels run the identical in-kernel `pmmbench 5` workload (the benchmark
source is the same function; only the allocator under it differs) and the
existing 64 GiB PROT_NONE lazy-reservation Linux probe.  One boot is used per
kernel; pmmbench itself reports the minimum of five rounds.

Usage:
    python3 tests/pmm/pmm_ab.py \
        --candidate-kernel build/kernel.bin \
        --baseline-kernel /tmp/ferrum-buddy-base/build/kernel.bin \
        --tag buddy-vs-bitmap

The baseline kernel must be built from the same userland/loader sources with
the benchmark command added; see docs/MEMORY.md for the exact procedure.
"""

from __future__ import annotations

import argparse
import json
import os
import pathlib
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import time

ROOT = pathlib.Path(__file__).resolve().parents[2]
BUILD = ROOT / "build"
PERF = ROOT / "tests" / "perf"
PROMPT = rb"ferrum:/# "
TSC_RE = re.compile(rb"TSC (\d+)\.(\d{3}) GHz")
PMM_RE = re.compile(
    rb"PMMBENCH (\S+) ops=(\d+) cycles=(\d+) cpo100=(\d+)"
)
LINUX_RE = re.compile(
    rb"LINUX (\S+) n=(\d+) total=(\d+) cpo100=(\d+)"
)


class Qemu:
    def __init__(self, image: pathlib.Path):
        self.dir = tempfile.mkdtemp(prefix="ferrum-pmm-")
        self.sock = os.path.join(self.dir, "serial.sock")
        self.image = image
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
        self.proc = subprocess.Popen(
            cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL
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
                data = self.ser.recv(65536)
                if data:
                    buf += data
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


def make_disk(hostfs: str, work: pathlib.Path, kernel: pathlib.Path) -> pathlib.Path:
    fs = work / "ffs2.img"
    shutil.copyfile(BUILD / "ffs2.img", fs)
    probe = work / "reserve-bench"
    subprocess.run(
        ["gcc", "-static", "-O2", "-no-pie", str(PERF / "reserve_bench.c"),
         "-o", str(probe)],
        check=True,
    )
    subprocess.run([hostfs, "--image", str(fs), "--put", str(probe),
                    "/bin/reserve-bench"], check=True,
                   stdout=subprocess.DEVNULL)
    disk = work / "disk.img"
    subprocess.run(
        [sys.executable, str(ROOT / "tools/mkdisk.py"),
         "--stage1", str(BUILD / "stage1.bin"),
         "--stage2", str(BUILD / "stage2.bin"),
         "--kernel", str(kernel), "--fs", str(fs), "--out", str(disk)],
        check=True, stdout=subprocess.DEVNULL,
    )
    return disk


def run_kernel(hostfs: str, kernel: pathlib.Path, timeout: float):
    work = pathlib.Path(tempfile.mkdtemp(prefix="ferrum-pmm-work-"))
    q = Qemu(make_disk(hostfs, work, kernel))
    transcript = []
    pmm: dict[str, int] = {}
    linux: dict[str, int] = {}
    hz = 0
    try:
        q.start()
        boot = q.read_until(PROMPT, timeout)
        transcript.append(boot)
        if b"FerrumOS" not in boot:
            raise RuntimeError("kernel did not reach the shell prompt")
        m = TSC_RE.search(boot)
        if m:
            hz = int(m.group(1)) * 1_000_000_000 + int(m.group(2)) * 1_000_000

        def command(cmd: str, expect: bytes) -> bytes:
            q.send(cmd)
            out = q.read_until(PROMPT, timeout)
            transcript.append(out)
            if expect not in out:
                tail = b"\n--- step ---\n".join(transcript)[-4000:]
                raise RuntimeError(
                    f"command failed: {cmd}\n" + tail.decode("utf-8", "replace")
                )
            return out

        bench = command("pmmbench 5", b"PMMBENCH contig64m")
        for m in PMM_RE.finditer(bench):
            pmm[m.group(1).decode()] = int(m.group(4))
        probe = command("linux /disk/bin/reserve-bench 3", b"RESERVE-BENCH done")
        for m in LINUX_RE.finditer(probe):
            linux[m.group(1).decode()] = int(m.group(4))
        q.send("shutdown")
        time.sleep(1)
    finally:
        q.stop()
        shutil.rmtree(work, ignore_errors=True)
    return pmm, linux, hz, b"\n--- step ---\n".join(transcript)


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--candidate-kernel", default=str(BUILD / "kernel.bin"))
    ap.add_argument("--baseline-kernel", required=True)
    ap.add_argument("--hostfs", default=str(ROOT / "hostfs/target/release/hostfs"))
    ap.add_argument("--tag", default="buddy-vs-bitmap")
    ap.add_argument("--out", default=None)
    ap.add_argument("--timeout", type=float, default=1800.0)
    ap.add_argument("--attempts", type=int, default=1,
                    help="run full baseline/candidate pairs until TSC drift <= max")
    ap.add_argument("--max-drift", type=float, default=0.10)
    args = ap.parse_args()

    for path in (args.candidate_kernel, args.baseline_kernel, args.hostfs):
        if not pathlib.Path(path).exists():
            print(f"error: missing {path}", file=sys.stderr)
            return 2
    outdir = pathlib.Path(args.out or (ROOT / "tests/pmm/results" / args.tag))
    outdir.mkdir(parents=True, exist_ok=True)

    attempt = 0
    drift = 1.0
    while attempt < max(1, args.attempts):
        attempt += 1
        base_pmm, base_linux, base_hz, base_log = run_kernel(
            args.hostfs, pathlib.Path(args.baseline_kernel), args.timeout
        )
        cand_pmm, cand_linux, cand_hz, cand_log = run_kernel(
            args.hostfs, pathlib.Path(args.candidate_kernel), args.timeout
        )
        (outdir / "baseline.log").write_bytes(base_log)
        (outdir / "candidate.log").write_bytes(cand_log)
        drift = (abs(base_hz - cand_hz) / max(base_hz, cand_hz)
                 if base_hz and cand_hz else 1.0)
        print(f"attempt {attempt}: baseline {base_hz / 1e9:.3f} GHz, "
              f"candidate {cand_hz / 1e9:.3f} GHz, drift {drift * 100:.1f}%",
              file=sys.stderr)
        if drift <= args.max_drift:
            break

    def ns(cpo100: int | None, hz: int) -> float | None:
        if cpo100 is None or hz == 0:
            return None
        return (cpo100 / 100.0) * 1e9 / hz

    rows = [
        ("alloc_page+free_page", base_pmm.get("alloc_free"), cand_pmm.get("alloc_free")),
        ("alloc/free batch", base_pmm.get("alloc_batch"), cand_pmm.get("alloc_batch")),
        ("alloc_contig 4 MiB", base_pmm.get("contig4m"), cand_pmm.get("contig4m")),
        ("alloc_contig 64 MiB", base_pmm.get("contig64m"), cand_pmm.get("contig64m")),
        ("64 GiB PROT_NONE lazy reserve", base_linux.get("reserve64g"),
         cand_linux.get("reserve64g")),
        ("4 KiB PROT_NONE control", base_linux.get("reserve4k"),
         cand_linux.get("reserve4k")),
    ]
    md = [f"# PMM A/B: {args.tag}", ""]
    md.append("QEMU TCG, 1024 MiB guest, identical pmmbench workload. Values are "
              "guest-TSC nanoseconds per operation (cpo100/100 / tsc_hz), "
              "minimum of five in-kernel rounds. Lower is better.")
    md.append("")
    if base_hz and cand_hz:
        md.append(f"- baseline TSC {base_hz / 1e9:.3f} GHz, candidate "
                  f"{cand_hz / 1e9:.3f} GHz (drift {drift * 100:.1f}%, "
                  f"{attempt} attempt(s))")
        if drift > args.max_drift:
            md.append("- **WARNING: TSC calibration differs by more than the "
                      "configured limit; this run is not a fair comparison.**")
    md.append("")
    md.append("| workload | baseline ns/op | buddy ns/op | baseline/buddy |")
    md.append("|---|---:|---:|---:|")
    for name, b, c in rows:
        b_ns = ns(b, base_hz)
        c_ns = ns(c, cand_hz)
        bs = "n/a" if b_ns is None else f"{b_ns:.1f}"
        cs = "n/a" if c_ns is None else f"{c_ns:.1f}"
        ratio = "n/a"
        if b_ns is not None and c_ns:
            ratio = f"{b_ns / c_ns:.2f}x"
        md.append(f"| {name} | {bs} | {cs} | {ratio} |")
    text = "\n".join(md) + "\n"
    print(text)
    (outdir / "summary.md").write_text(text)
    (outdir / "summary.json").write_text(json.dumps({
        "tag": args.tag,
        "attempts": attempt,
        "tsc_drift": drift,
        "baseline_tsc_hz": base_hz,
        "candidate_tsc_hz": cand_hz,
        "baseline_pmm_cpo100": base_pmm,
        "candidate_pmm_cpo100": cand_pmm,
        "baseline_linux_cpo100": base_linux,
        "candidate_linux_cpo100": cand_linux,
    }, indent=2) + "\n")
    return 0


if __name__ == "__main__":
    sys.exit(main())
