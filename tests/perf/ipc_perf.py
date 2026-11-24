#!/usr/bin/env python3
"""Focused IPC / native-I/O A/B benchmark for the Phase 0 quick wins.

Builds two probes with identical code for every kernel:

  * tests/perf/ipc_native_probe.rs - native ABI: 4 KiB pipe ring ping-pong,
    memfd and /tmp (memfs) 1 MiB writes and 64 KiB read loop.
  * tests/perf/ipc_linux_probe.c   - Linux ABI: 4 MiB pipe stream, 1 MiB
    AF_UNIX stream, epoll round-trip wake, poll over 128 fds, mincore over
    4 MiB and getdents64 over a 500-entry directory.

Each kernel boots the same disk image (a copy of build/ferrumfs.img with
both probes injected) under QEMU/TCG.  `--baseline-kernel` runs two kernels
in alternating boots so host-load drift does not fake the ratio.

Usage:
  python3 tests/perf/ipc_perf.py --tag ipc-before --kernel /tmp/base-kernel.bin
  python3 tests/perf/ipc_perf.py --tag ipc-after --baseline-kernel /tmp/base-kernel.bin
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
from run_bench import BIOS, BUILD, FS_BASE, PROMPT, Qemu  # noqa: E402

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
PERF_DIR = os.path.dirname(os.path.abspath(__file__))
NATIVE_SRC = os.path.join(PERF_DIR, "ipc_native_probe.rs")
LINUX_SRC = os.path.join(PERF_DIR, "ipc_linux_probe.c")
RESULTS = os.path.join(PERF_DIR, "results")

ROW_RE = re.compile(
    rb"^IPCPERF (native|linux) (\S+) n=(\d+) cycles=(\d+) bytes=(\d+)"
    rb"(?: calls=(\d+))?(?: error=(\S+))?",
    re.M,
)
TSC_RE = re.compile(rb"^IPCPERF-TSC tsc_per_us=([0-9.]+)", re.M)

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


def _run_checked(cmd: list[str], env: dict | None = None) -> None:
    """Run a build command, showing its stderr only when it fails."""
    r = subprocess.run(cmd, env=env, stdout=subprocess.DEVNULL,
                       stderr=subprocess.PIPE)
    if r.returncode != 0:
        sys.stderr.write(r.stderr.decode("utf-8", "replace"))
        raise RuntimeError(f"command failed: {' '.join(cmd)}")


def build_probes(work: str) -> tuple[str, str]:
    env = dict(os.environ)
    env["PATH"] = env.get("HOME", "/root") + "/.cargo/bin:" + env.get("PATH", "")
    native = os.path.join(work, "ipc-native")
    _run_checked(["rustc", *RUSTC_COMMON, "-o", native, NATIVE_SRC], env)
    linux = os.path.join(work, "ipc-linux")
    _run_checked(["gcc", "-static", "-O2", "-no-pie", LINUX_SRC, "-o", linux])
    return native, linux


def make_disk(hostfs: str, work: str, kernel: str, native: str,
              linux: str) -> str:
    fs = os.path.join(work, "ferrumfs.img")
    shutil.copyfile(FS_BASE, fs)
    for host, guest in ((native, "/bin/ipc-native"),
                        (linux, "/bin/ipc-linux")):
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


def parse_rows(blob: bytes) -> dict:
    rows = {}
    for m in ROW_RE.finditer(blob):
        abi = m.group(1).decode()
        name = m.group(2).decode()
        row = {
            "abi": abi,
            "n": int(m.group(3)),
            "cycles": int(m.group(4)),
            "bytes": int(m.group(5)),
            "calls": int(m.group(6)) if m.group(6) else 0,
            "error": m.group(7).decode() if m.group(7) else None,
        }
        rows[name] = row
    tsc = None
    tm = TSC_RE.search(blob)
    if tm:
        tsc = float(tm.group(1))
    return rows, tsc


def run_kernel(hostfs: str, work: str, kernel: str, native: str,
               linux: str, timeout: float, tag: str, probes: str = "both"):
    disk = make_disk(hostfs, work, kernel, native, linux)
    q = Qemu(disk)
    transcript = []
    rows: dict = {}
    tsc = None
    try:
        q.start()
        boot = q.read_until(PROMPT, 120)
        transcript.append(boot)
        if b"FerrumOS" not in boot:
            raise RuntimeError(f"{tag}: kernel did not reach the shell prompt")
        steps = []
        if probes in ("both", "native"):
            steps.append(("run /disk/bin/ipc-native", b"IPCPERF native done"))
        if probes in ("both", "linux"):
            steps.append(("linux /disk/bin/ipc-linux", b"IPCPERF linux done"))
        for cmd, marker in steps:
            q.send(cmd)
            out = q.read_until(PROMPT, timeout)
            transcript.append(out)
            if marker not in out:
                tail = b"\n--- step ---\n".join(transcript)[-4000:]
                raise RuntimeError(
                    f"{tag}: {cmd} did not finish\n"
                    + tail.decode("utf-8", "replace"))
            part, part_tsc = parse_rows(out)
            rows.update(part)
            if part_tsc:
                tsc = part_tsc
        q.send("shutdown")
        time.sleep(1)
    finally:
        q.stop()
    blob = b"\n--- step ---\n".join(transcript)
    return rows, tsc, blob


def summarize(rows_by_kernel: dict, tsc_by_kernel: dict, outdir: str,
              kernels: list[str]) -> str:
    names = sorted({k for r in rows_by_kernel.values() for k in r})
    lines = [
        "# IPC/native-I/O A/B (QEMU TCG)\n",
        "Same probe binaries, same disk image, alternating one boot per kernel",
        "per run; `cycles` is the median total over runs for the identical",
        "workload (lower median when the run count is even).\n",
        "| row | " + " | ".join(kernels) + (" | cand/base |" if len(kernels) > 1 else " |"),
        "|---|" + "---:|" * len(kernels) + ("---:|" if len(kernels) > 1 else ""),
    ]
    ratios = {}
    for name in names:
        cells = []
        vals = []
        for k in kernels:
            r = rows_by_kernel[k].get(name)
            if not r or r["error"]:
                cells.append("error" if r and r["error"] else "-")
                vals.append(None)
            else:
                cells.append(f"{r['cycles']:,}")
                vals.append(r["cycles"])
        if len(kernels) > 1 and vals[0] and vals[-1]:
            ratio = vals[0] / vals[-1]
            ratios[name] = ratio
            cells.append(f"{ratio:.2f}x")
        else:
            if len(kernels) > 1:
                cells.append("-")
        lines.append("| " + name + " | " + " | ".join(cells) + " |")
    lines.append("")
    lines.append("`cand/base > 1` means the candidate kernel spent fewer cycles "
                 "on the same work.")
    lines.append("")
    for name in names:
        r = rows_by_kernel[kernels[-1]].get(name)
        if r:
            lines.append(
                f"- `{name}`: n={r['n']} bytes={r['bytes']} calls={r['calls']}"
                f" cycles min={r.get('min_cycles')} max={r.get('max_cycles')}"
                + (f" error={r['error']}" if r["error"] else "")
            )
    text = "\n".join(lines) + "\n"
    os.makedirs(outdir, exist_ok=True)
    with open(os.path.join(outdir, "summary.json"), "w") as f:
        json.dump({"rows": rows_by_kernel, "tsc_per_us": tsc_by_kernel,
                   "ratios": ratios}, f, indent=2)
    with open(os.path.join(outdir, "summary.md"), "w") as f:
        f.write(text)
    return text


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--kernel", default=os.path.join(BUILD, "kernel.bin"))
    ap.add_argument("--baseline-kernel", default=None)
    ap.add_argument("--runs", type=int, default=1)
    ap.add_argument("--tag", default="latest")
    ap.add_argument("--probes", choices=("both", "native", "linux"),
                    default="both", help="which probe binaries to run")
    ap.add_argument("--out", default=None)
    ap.add_argument("--timeout", type=float, default=900.0)
    args = ap.parse_args()

    if not os.path.exists(BIOS):
        print("missing build/ferrum-bios.img; run make")
        return 2
    hostfs = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
    if not os.path.exists(hostfs):
        print("missing hostfs; run make hostfs")
        return 2

    work = tempfile.mkdtemp(prefix="ferrum-ipcperf-")
    native, linux = build_probes(work)
    kernels = [args.kernel]
    labels = ["candidate" if args.baseline_kernel else "kernel"]
    if args.baseline_kernel:
        kernels.insert(0, args.baseline_kernel)
        labels.insert(0, "baseline")
    best: dict[str, dict] = {k: {} for k in kernels}
    samples: dict[str, dict[str, list]] = {k: {} for k in kernels}
    tsc_by: dict[str, float] = {}
    logs: list[str] = []
    try:
        for rep in range(args.runs):
            for kernel, label in zip(kernels, labels):
                last_err = None
                rows = tsc = blob = None
                for attempt in range(2):
                    try:
                        rows, tsc, blob = run_kernel(
                            hostfs, work, kernel, native, linux, args.timeout,
                            f"{label}#{rep}", args.probes)
                        break
                    except RuntimeError as exc:
                        last_err = exc
                        print(f"retry {label}#{rep} attempt {attempt}: {exc}",
                              flush=True)
                if rows is None:
                    raise last_err
                logs.append(f"===== {label} run {rep} kernel={kernel} =====\n"
                            + blob.decode("utf-8", "replace"))
                for name, row in rows.items():
                    samples[kernel].setdefault(name, []).append(row)
                if tsc:
                    tsc_by[kernel] = tsc
                print(f"run {rep} {label}: {len(rows)} rows", flush=True)
    finally:
        shutil.rmtree(work, ignore_errors=True)

    # Median over alternating boots is the headline; QEMU TCG on a shared host
    # has 2-4x per-boot drift, so a single lucky minimum is not evidence.
    for kernel in kernels:
        for name, rows in samples[kernel].items():
            ordered = sorted(rows, key=lambda r: r["cycles"])
            median = ordered[len(ordered) // 2]
            if len(ordered) % 2 == 0 and len(ordered) > 1:
                # Lower median: deterministic and conservative for a speedup.
                median = ordered[len(ordered) // 2 - 1]
            merged = dict(median)
            merged["min_cycles"] = ordered[0]["cycles"]
            merged["max_cycles"] = ordered[-1]["cycles"]
            merged["samples"] = len(ordered)
            best[kernel][name] = merged

    outdir = args.out or os.path.join(RESULTS, args.tag)
    display = ["baseline", "candidate"] if args.baseline_kernel else labels
    rows_display = {lbl: best[k] for k, lbl in zip(kernels, display)}
    tsc_display = {lbl: tsc_by.get(k, 0.0) for k, lbl in zip(kernels, display)}
    text = summarize(rows_display, tsc_display, outdir, display)
    with open(os.path.join(outdir, "run.log"), "w") as f:
        f.write("\n".join(logs))
    print(text)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
