#!/usr/bin/env python3
"""Fast-path ABI microbenchmark: v2 `syscall` + native vDSO vs Linux.

Boots one QEMU/TCG guest per run and executes three injected binaries:

  /bin/native-fast-bench     native v2 wrappers (vDSO getpid/uptime/ticks)
  /bin/legacy-int80-bench    self-contained ABI-v1 `int 0x80` probe; it also
                             boots on a kernel that predates A17
  /disk/bin/fast-linux       matched raw-syscall Linux probes

Usage:
  python3 tests/perf/run_fast.py --runs 3 --tag fast-opt
  python3 tests/perf/run_fast.py --runs 1 --kernel /tmp/base/kernel.bin \
      --legacy-only --tag fast-base

The legacy binary is injected for every run, so `--legacy-only` is the
before/after probe for the dedicated int 0x80 entry.
"""
from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from run_bench import (  # noqa: E402
    BIOS, BUILD, FS_BASE, PROMPT, Qemu, TSC_RE, build_all, parse_lines,
)

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
PERF = os.path.join(ROOT, "tests", "perf")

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
    "-C", "link-arg=-T" + os.path.join(ROOT, "user", "user.ld"),
    "-C", "link-arg=-nostdlib",
    "-C", "link-arg=-no-pie",
    "-C", "link-arg=-Wl,--no-dynamic-linker",
    "-C", "link-arg=-Wl,--build-id=none",
    "-C", "link-arg=-Wl,-z,noexecstack",
    "-C", "link-arg=-Wl,--gc-sections",
]

MATCHED = [
    ("getpid", "getpid", "getpid (vDSO page)"),
    ("getpid_syscall", "getpid", "getpid (raw v2 syscall)"),
    ("getpid_int80", "getpid", "getpid (lean int 0x80)"),
    ("getppid", "getppid", "getppid (vDSO page)"),
    ("getppid_syscall", "getppid", "getppid (raw v2 syscall)"),
    ("getppid_int80", "getppid", "getppid (lean int 0x80)"),
    ("uptime", "clock_gettime", "uptime (vDSO) vs clock_gettime"),
    ("uptime_syscall", "clock_gettime", "uptime (raw v2 syscall) vs clock_gettime"),
    ("uptime_int80", "clock_gettime", "uptime (lean int 0x80) vs clock_gettime"),
    ("ticks", "ticks_rdtsc", "ticks (rdtsc)"),
    ("ticks_syscall", "ticks_rdtsc", "ticks (raw v2 syscall) vs rdtsc"),
    ("ticks_int80", "ticks_rdtsc", "ticks (lean int 0x80) vs rdtsc"),
    ("read1_syscall", "read1", "read 1 byte (raw v2 syscall)"),
    ("read1_int80", "read1", "read 1 byte (lean int 0x80)"),
    ("yield_syscall", "yield", "sched_yield (raw v2 syscall)"),
    ("yield_int80", "yield", "sched_yield (lean int 0x80)"),
]


def build_native(src: str, out: str) -> None:
    env = dict(os.environ)
    env["PATH"] = env.get("HOME", "/root") + "/.cargo/bin:" + env.get("PATH", "")
    subprocess.run(["rustc", *RUSTC_COMMON, "-o", out, src], check=True, env=env,
                   stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)


def make_disk(hostfs: str, work: str, kernel: str, native_bin: str | None,
              legacy_bin: str, linux_bin: str | None) -> str:
    fs = os.path.join(work, "ferrumfs.img")
    shutil.copyfile(FS_BASE, fs)
    puts = [(legacy_bin, "/bin/legacy-int80-bench")]
    if native_bin:
        puts.append((native_bin, "/bin/native-fast-bench"))
    if linux_bin:
        puts.append((linux_bin, "/bin/fast-linux"))
    for host, guest in puts:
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


def run_once(hostfs, work, kernel, native_bin, legacy_bin, linux_bin,
             timeout, legacy_only, reps):
    disk = make_disk(hostfs, work, kernel, native_bin, legacy_bin, linux_bin)
    q = Qemu(disk)
    transcript = []
    all_rows = []
    try:
        q.start()
        boot = q.read_until(PROMPT, 120)
        transcript.append(boot)
        if b"FerrumOS" not in boot:
            raise RuntimeError("kernel did not reach the shell prompt")
        if TSC_RE.search(boot) is None:
            raise RuntimeError("TSC calibration line missing from boot log")

        def command(cmd):
            q.send(cmd)
            out = q.read_until(PROMPT, timeout)
            transcript.append(out)
            if b"exited (0)" not in out:
                tail = b"\n--- step ---\n".join(transcript)[-4000:]
                raise RuntimeError(
                    f"command failed or timed out: {cmd}\n"
                    + tail.decode("utf-8", "replace"))
            return out

        # Alternate the binaries so host-load drift affects both sides of the
        # comparison.  The host is shared; a 3x slowdown between boots is
        # routine, so the summary keeps the MINIMUM cycles/op over reps.
        for _ in range(reps):
            command("run /disk/bin/legacy-int80-bench")
            all_rows.append(parse_lines(transcript[-1]))
            if not legacy_only:
                command("run /disk/bin/native-fast-bench")
                all_rows.append(parse_lines(transcript[-1]))
                command("linux /disk/bin/fast-linux")
                all_rows.append(parse_lines(transcript[-1]))
        q.send("shutdown")
        time.sleep(1)
    finally:
        q.stop()
    blob = b"\n--- step ---\n".join(transcript)
    rows = {}
    for part in all_rows:
        for k, v in part.items():
            cpo = v["total"] / v["n"]
            if k not in rows or cpo < rows[k]["total"] / rows[k]["n"]:
                rows[k] = v
    return rows, blob


def summarize(runs, outdir, tag):
    stats = {}
    keys = sorted({k for r in runs for k in r})
    for k in keys:
        vals = [r[k]["total"] / r[k]["n"] for r in runs if k in r]
        if not vals:
            continue
        stats[k] = min(vals)

    md = [f"# Fast-path ABI summary: {tag}", ""]
    md.append(f"- runs: {len(runs)}; cycles/op is the minimum over repeated "
              "executions (host-preemption spikes rejected)")
    md.append("- QEMU TCG guest TSC ticks, not silicon cycles")
    md.append("")
    md.append("| workload | native cyc/op | linux counterpart | linux cyc/op | linux/native |")
    md.append("|---|---:|---|---:|---:|")
    for nkey, lkey, label in MATCHED:
        a = stats.get(f"NATIVE/{nkey}")
        b = stats.get(f"LINUX/{lkey}")
        if a is None or b is None:
            continue
        md.append(f"| {label} | {a:.1f} | {lkey} | {b:.1f} | {b / a:.3f} |")
    md.append("")
    md.append("All native rows (min cycles/op):")
    md.append("")
    md.append("| row | cyc/op |")
    md.append("|---|---:|")
    for k in sorted(stats):
        if k.startswith("NATIVE/"):
            md.append(f"| {k[7:]} | {stats[k]:.1f} |")
    md.append("")
    md.append("All Linux rows (min cycles/op):")
    md.append("")
    md.append("| row | cyc/op |")
    md.append("|---|---:|")
    for k in sorted(stats):
        if k.startswith("LINUX/"):
            md.append(f"| {k[6:]} | {stats[k]:.1f} |")
    md.append("")
    text = "\n".join(md) + "\n"
    with open(os.path.join(outdir, "summary.md"), "w") as f:
        f.write(text)
    with open(os.path.join(outdir, "summary.json"), "w") as f:
        json.dump({"tag": tag, "stats": stats, "runs": len(runs)}, f, indent=2)
    return text


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--runs", type=int, default=2)
    ap.add_argument("--reps", type=int, default=3,
                    help="executions of each binary per boot; summary uses "
                         "the min cycles/op to reject host-preemption spikes")
    ap.add_argument("--tag", default="fast")
    ap.add_argument("--out", default=None)
    ap.add_argument("--kernel", default=os.path.join(BUILD, "kernel.bin"))
    ap.add_argument("--timeout", type=float, default=900.0)
    ap.add_argument("--legacy-only", action="store_true")
    ap.add_argument("--no-build", action="store_true")
    args = ap.parse_args()

    outdir = args.out or os.path.join(PERF, "results", args.tag)
    os.makedirs(outdir, exist_ok=True)
    if not os.path.exists(BIOS):
        print("missing build/ferrum-bios.img; run make")
        return 2
    hostfs = build_all(args.no_build)

    work0 = tempfile.mkdtemp(prefix="ferrum-fast-bin-")
    try:
        native_bin = os.path.join(work0, "native-fast-bench")
        legacy_bin = os.path.join(work0, "legacy-int80-bench")
        linux_bin = os.path.join(work0, "fast-linux")
        if not args.legacy_only:
            build_native(os.path.join(PERF, "native_fast_bench.rs"), native_bin)
            subprocess.run(["gcc", "-static", "-O2", "-no-pie",
                            os.path.join(PERF, "fast_linux_bench.c"),
                            "-o", linux_bin], check=True)
        else:
            native_bin = None
            linux_bin = None
        build_native(os.path.join(PERF, "legacy_int80_bench.rs"), legacy_bin)

        good = []
        attempt = 0
        while len(good) < args.runs:
            attempt += 1
            if attempt > args.runs * 2:
                print("too many failed attempts")
                return 1
            work = tempfile.mkdtemp(prefix="ferrum-fast-work-")
            try:
                rows, blob = run_once(hostfs, work, args.kernel, native_bin,
                                       legacy_bin, linux_bin, args.timeout,
                                       args.legacy_only, args.reps)
            except Exception as e:
                print(f"run {attempt} failed: {e}")
                shutil.rmtree(work, ignore_errors=True)
                continue
            finally:
                shutil.rmtree(work, ignore_errors=True)
            with open(os.path.join(outdir, f"fast{len(good) + 1}.log"), "wb") as f:
                f.write(blob)
            good.append(rows)
            print(f"run {len(good)}/{args.runs}: {len(rows)} rows")
        text = summarize(good, outdir, args.tag)
        print()
        print(text)
        print(f"raw logs + summary: {outdir}")
        return 0
    finally:
        shutil.rmtree(work0, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
