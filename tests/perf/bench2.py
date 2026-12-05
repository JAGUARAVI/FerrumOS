#!/usr/bin/env python3
"""Matched native-vs-Linux ABI benchmark, second suite (bench2).

This is the harness for `tests/perf/abibench2.rs` (native, freestanding) and
`tests/perf/linux_abi_bench2.c` (static glibc, raw `syscall`): identity,
clock, uname, open/close, stat/fstat, 1-byte read, 8-byte write, dup/close,
512-fd churn, 4 KiB mmap, pipe ping-pong, futex wake and a 16-deep batched
completion ring, all in one boot with one guest.

The two binaries are injected into a scratch copy of `build/ffs2.img`; the
boot, prompt and serial handling are the ones `run_bench.py` already uses.
Rows are parsed from the same `NATIVE|LINUX <name> n= total= cpo100=` lines.

Usage:
  python3 tests/perf/bench2.py --runs 3 --tag bench2-before
  python3 tests/perf/bench2.py --runs 3 --tag bench2-after \
      --kernel build/kernel.bin
  python3 tests/perf/bench2.py --summarize tests/perf/results/bench2-before
"""
from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import statistics
import subprocess
import sys
import tempfile
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from run_bench import (  # noqa: E402
    BIOS, BUILD, FS_BASE, KERNEL, PROMPT, Qemu, build_all,
)

# The serial console can leave a stale byte from the boot banner in front of
# the first row of a command's output, so parse with a tolerant prefix and
# strip it.  `run_bench.parse_lines` is strict; bench2 keeps its own parser.
ROW_RE = re.compile(
    rb"^L?(NATIVE|LINUX) (\S+) n=(\d+) total=(\d+) cpo100=(\d+)\s*$", re.M
)


def parse_rows(blob: bytes):
    out = {}
    for m in ROW_RE.finditer(blob):
        abi = m.group(1).decode()
        out[f"{abi}/{m.group(2).decode()}"] = {
            "n": int(m.group(3)),
            "total": int(m.group(4)),
            "cpo100": int(m.group(5)),
        }
    return out

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
NATIVE_SRC = os.path.join(ROOT, "tests", "perf", "abibench2.rs")
LINUX_SRC = os.path.join(ROOT, "tests", "perf", "linux_abi_bench2.c")
TSC_RE = re.compile(rb"TSC (\d+)\.(\d{3}) GHz")

RUSTC_COMMON = [
    "--edition", "2021",
    "--crate-type", "bin",
    "--target", "x86_64-unknown-linux-gnu",
    "-C", "opt-level=2",
    "-C", "panic=abort",
    "-C", "debuginfo=0",
    "-C", "strip=debuginfo",
    "-C", "codegen-units=1",
    "-C", "relocation-model=static",
    "-C", "code-model=large",
    "-C", "no-redzone=yes",
    "-C", "force-frame-pointers=no",
    "-C", "link-arg=-T@LD@",
    "-C", "link-arg=-nostdlib",
    "-C", "link-arg=-no-pie",
    "-C", "link-arg=-Wl,--no-dynamic-linker",
    "-C", "link-arg=-Wl,--build-id=none",
    "-C", "link-arg=-Wl,-z,noexecstack",
    "-C", "link-arg=-Wl,--gc-sections",
]

# Every row that must appear in one boot.
EXPECTED = [
    "NATIVE/getpid", "NATIVE/gettid", "NATIVE/clock_gettime",
    "NATIVE/clock_vdso", "NATIVE/uname", "NATIVE/open_close",
    "NATIVE/stat_path", "NATIVE/fstat", "NATIVE/read1", "NATIVE/write8",
    "NATIVE/dup_close", "NATIVE/manyfd_512x4", "NATIVE/mmap4k",
    "NATIVE/pipe_pingpong", "NATIVE/futex_wake", "NATIVE/ring_read_batch16",
    "LINUX/getpid", "LINUX/gettid", "LINUX/clock_gettime",
    "LINUX/uname", "LINUX/open_close", "LINUX/stat_path", "LINUX/fstat",
    "LINUX/read1", "LINUX/write8", "LINUX/dup_close",
    "LINUX/manyfd_512x4", "LINUX/mmap4k", "LINUX/pipe_pingpong",
    "LINUX/futex_wake", "LINUX/ring_read_batch16",
]

ORDER = [
    ("getpid", "getpid (native vDSO page / Linux syscall)"),
    ("gettid", "gettid"),
    ("clock_gettime", "clock_gettime (raw trap)"),
    ("clock_vdso", "clock_monotonic_ns (native vDSO; Linux traps)"),
    # `uname` is deliberately not a ratio row: the native call returns the
    # 22-byte FerrumOS banner and the Linux call fills a 390-byte `utsname`,
    # so the two move different amounts of data.
    ("open_close", "open+close /tmp file"),
    ("stat_path", "stat(path)"),
    ("fstat", "fstat(fd)"),
    ("read1", "1-byte read from open /tmp file"),
    ("write8", "8-byte write to open /tmp file"),
    ("dup_close", "dup+close"),
    ("manyfd_512x4", "512 open fds then close, x4"),
    ("mmap4k", "anonymous mmap 4 KiB"),
    ("pipe_pingpong", "1-byte pipe ping-pong"),
    ("futex_wake", "futex WAKE, no waiter"),
    ("ring_read_batch16", "16 x 1-byte read via completion ring"),
]


def build_native(out: str) -> None:
    """Build the freestanding probe.  The include! path and the linker script
    are absolute (derived from this file) so the build works from any cwd and
    a failure is never silently turned into a missing guest binary."""
    env = dict(os.environ)
    env["PATH"] = env.get("HOME", "/root") + "/.cargo/bin:" + env.get("PATH", "")
    cmd = ["rustc"] + [
        c.replace("@LD@", os.path.join(ROOT, "user", "user.ld"))
        for c in RUSTC_COMMON]
    cmd += ["-o", out, NATIVE_SRC]
    r = subprocess.run(cmd, env=env, stdout=subprocess.PIPE,
                       stderr=subprocess.STDOUT)
    if r.returncode != 0:
        sys.stderr.write(r.stdout.decode("utf-8", "replace")[-4000:])
        raise SystemExit("abibench2 build failed")


def make_disk(hostfs: str, work: str, kernel: str, native: str, linux: str) -> str:
    fs = os.path.join(work, "ffs2.img")
    shutil.copyfile(FS_BASE, fs)
    # The FFS2 partition is mounted at /disk, so a hostfs guest path of
    # "/bin/x" is VFS "/disk/bin/x".  Put both probes there.
    for host, guest in ((native, "/bin/abibench2"), (linux, "/bin/abi2-bench-linux")):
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


def run_once(hostfs: str, work: str, kernel: str, native: str, linux: str,
             timeout: float):
    disk = make_disk(hostfs, work, kernel, native, linux)
    q = Qemu(disk)
    transcript = []
    try:
        q.start()
        boot = q.read_until(PROMPT, 300)
        transcript.append(boot)
        if b"FerrumOS" not in boot:
            raise RuntimeError("kernel did not reach the shell prompt")
        m = TSC_RE.search(boot)
        if m is None:
            raise RuntimeError("TSC calibration line missing from boot log")
        tsc_hz = int(m.group(1)) * 1_000_000_000 + int(m.group(2)) * 1_000_000

        for cmd in ("run /disk/bin/abibench2 all",
                    "linux /disk/bin/abi2-bench-linux"):
            q.send(cmd)
            out = q.read_until(PROMPT, timeout)
            transcript.append(out)
            if b"exited (0)" not in out and b"LINUX2-BENCH done" not in out \
                    and b"NATIVE2-BENCH done" not in out:
                raise RuntimeError(
                    f"command failed or timed out: {cmd}\n"
                    + out.decode("utf-8", "replace")[-3000:])
        q.send("shutdown")
        time.sleep(1)
    finally:
        q.stop()

    blob = b"\n--- step ---\n".join(transcript)
    rows = parse_rows(blob)
    missing = [k for k in EXPECTED if k not in rows]
    if missing:
        raise RuntimeError("missing benchmark rows: " + ", ".join(missing)
                           + "\n" + blob.decode("utf-8", "replace")[-4000:])
    return tsc_hz, rows, blob


def summarize(runs, outdir: str, tag: str) -> str:
    keys = sorted({k for r in runs for k in r["rows"]})
    stats = {}
    for k in keys:
        vals = [r["rows"][k] for r in runs if k in r["rows"]]
        if len(vals) < len(runs):
            continue
        cpo = [v["total"] / v["n"] for v in vals]
        stats[k] = {
            "median_cycles_per_op": statistics.median(cpo),
            "min_cycles_per_op": min(cpo),
            "max_cycles_per_op": max(cpo),
            "runs": len(vals),
        }
    md = [f"# ABI benchmark 2 summary: {tag}", "",
          f"- runs: {len(runs)} (medians shown)",
          "- cycles are guest TSC ticks under QEMU TCG; the host is shared,"
          " so treat absolute cycles as indicative and the within-boot ratio"
          " as the measurement.", "",
          "| workload | native cyc/op | linux cyc/op | linux/native |"
          " native range | linux range |",
          "|---|---:|---:|---:|---:|---:|"]
    ratios = {}
    for name, label in ORDER:
        a = stats.get(f"NATIVE/{name}")
        b = stats.get(f"LINUX/{name}")
        if not a or not b:
            continue
        ra = b["median_cycles_per_op"] / a["median_cycles_per_op"]
        ratios[name] = ra
        md.append(
            f"| {label} | {a['median_cycles_per_op']:.1f} | "
            f"{b['median_cycles_per_op']:.1f} | {ra:.3f} | "
            f"{a['min_cycles_per_op']:.0f}..{a['max_cycles_per_op']:.0f} | "
            f"{b['min_cycles_per_op']:.0f}..{b['max_cycles_per_op']:.0f} |")
    md.append("")
    md.append("Ratio is Linux/native, so >1 means the native call was cheaper.")
    md.append("")
    text = "\n".join(md) + "\n"
    with open(os.path.join(outdir, "summary.md"), "w") as f:
        f.write(text)
    with open(os.path.join(outdir, "summary.json"), "w") as f:
        json.dump({"tag": tag, "runs": len(runs), "stats": stats,
                   "ratios": ratios}, f, indent=2)
    return text


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--runs", type=int, default=3)
    ap.add_argument("--tag", default="bench2")
    ap.add_argument("--out", default=None)
    ap.add_argument("--no-build", action="store_true")
    ap.add_argument("--timeout", type=float, default=900.0)
    ap.add_argument("--kernel", default=KERNEL)
    ap.add_argument("--summarize", default=None)
    args = ap.parse_args()

    if args.summarize:
        d = args.summarize
        runs = []
        i = 1
        while True:
            p = os.path.join(d, f"run{i}.log")
            if not os.path.exists(p):
                break
            runs.append({"rows": parse_rows(open(p, "rb").read())})
            i += 1
        if not runs:
            print(f"no runN.log files in {d}")
            return 1
        print(summarize(runs, d, args.tag))
        return 0

    if not os.path.exists(BIOS):
        print("missing build/ferrum-bios.img; run make")
        return 2
    outdir = args.out or os.path.join(ROOT, "tests", "perf", "results", args.tag)
    os.makedirs(outdir, exist_ok=True)

    hostfs = build_all(args.no_build)
    work = tempfile.mkdtemp(prefix="ferrum-bench2-build-")
    native = os.path.join(work, "abibench2")
    linux = os.path.join(work, "abi2-bench-linux")
    build_native(native)
    # `-fno-stack-protector`: the guest's Linux-ABI `_exit` does not run
    # glibc's `__stack_chk_fail`, and this is a leaf benchmark probe.
    subprocess.run(["gcc", "-static", "-O2", "-no-pie", "-fno-stack-protector",
                    LINUX_SRC, "-o", linux], check=True)
    good = []
    attempt = 0
    while len(good) < args.runs:
        attempt += 1
        if attempt > args.runs * 2:
            print("too many failed attempts")
            return 1
        w = tempfile.mkdtemp(prefix="ferrum-bench2-")
        try:
            tsc, rows, blob = run_once(hostfs, w, args.kernel, native, linux,
                                       args.timeout)
        except Exception as e:
            print(f"run {attempt} failed: {e}")
            shutil.rmtree(w, ignore_errors=True)
            continue
        shutil.rmtree(w, ignore_errors=True)
        idx = len(good) + 1
        with open(os.path.join(outdir, f"run{idx}.log"), "wb") as f:
            f.write(blob)
        good.append({"tsc": tsc, "rows": rows})
        print(f"run {idx}/{args.runs}: {len(rows)} rows, TSC {tsc} Hz")
    shutil.rmtree(work, ignore_errors=True)

    text = summarize(good, outdir, args.tag)
    print()
    print(text)
    print(f"raw logs + summary: {outdir}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
