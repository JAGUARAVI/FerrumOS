#!/usr/bin/env python3
"""Native ABI M1/M2 feature/performance gate.

Injects `native_abi_probe.rs` (the same binary every time) into a copy of the
FerrumFS image, boots one QEMU/TCG guest per kernel, and checks:

  * vDSO presence/pid/uid/gid consistency,
  * SYS_CLOCK_GETTIME correctness and vDSO v2/v3 agreement,
  * vDSO-v3 sub-millisecond extrapolation, monotonicity and trap agreement,
  * SYS_READV/SYS_WRITEV round-trips and error returns,
  * registered poll sets (nr 80-82): readiness, close detection, validation,
    spawn isolation and exec teardown,
  * ring-3 vDSO clock vs the trap fallback,
  * native writev/readv vs the repeated-write/read fallback,
  * registered poll vs SYS_POLL on 16 empty pipes (reported) and on 64
    cheap memfd descriptions (gated: registration removes the per-descriptor
    fd-table round trip and user copies).

The before/after evidence is the *within-boot* ratio: on a baseline kernel
the new calls are ENOSYS and the probe's wrappers fall back to the old path,
so `clock_mono_trap/clock_mono_vdso`, `write4/writev4`,
`read4/readv4` and `poll16/regpoll16` are ~1.  On the candidate kernel they
are > 1.  Both rows are measured in one boot, so host-load drift between
datasets does not fake the result.  The two-kernel table (baseline kernel vs
candidate kernel, same probe binary) is the cross-boot before/after view.

Usage:
  python3 tests/abi/abi_perf_test.py --tag abi-perf
  python3 tests/abi/abi_perf_test.py --baseline-kernel /tmp/base-kernel.bin \
      --tag abi-perf-m1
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

sys.path.insert(0, os.path.join(os.path.dirname(os.path.dirname(os.path.abspath(__file__))), "perf"))
from run_bench import (  # noqa: E402
    BIOS, BUILD, FS_BASE, PROMPT, Qemu, build_all, parse_lines,
)

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
ABI_DIR = os.path.dirname(os.path.abspath(__file__))
PROBE_SRC = os.path.join(ABI_DIR, "native_abi_probe.rs")
RESULT_DIR = os.path.join(ABI_DIR, "results")

CHECK_RE = re.compile(rb"^ABI-CHECK (\S+) (ok|FAIL)", re.M)
FEATURE_RE = re.compile(rb"^ABI-FEATURE ([^\r\n]+)", re.M)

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


def build_probe(out: str) -> None:
    env = dict(os.environ)
    env["PATH"] = env.get("HOME", "/root") + "/.cargo/bin:" + env.get("PATH", "")
    subprocess.run(["rustc", *RUSTC_COMMON, "-o", out, PROBE_SRC], check=True,
                   env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)


def make_disk(hostfs: str, work: str, kernel: str, probe: str) -> str:
    fs = os.path.join(work, "ferrumfs.img")
    shutil.copyfile(FS_BASE, fs)
    subprocess.run([hostfs, "--image", fs, "--put", probe, "/bin/abi-probe"],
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


def run_kernel(hostfs: str, work: str, kernel: str, probe: str,
               reps: int, timeout: float):
    disk = make_disk(hostfs, work, kernel, probe)
    q = Qemu(disk)
    transcript = []
    rows = {}
    checks = {}
    features = {}
    try:
        q.start()
        boot = q.read_until(PROMPT, 120)
        transcript.append(boot)
        if b"FerrumOS" not in boot:
            raise RuntimeError("kernel did not reach the shell prompt")
        for _ in range(reps):
            q.send("run /disk/bin/abi-probe")
            out = q.read_until(PROMPT, timeout)
            transcript.append(out)
            if b"ABI-PROBE done" not in out or b"exited (0)" not in out:
                tail = b"\n--- step ---\n".join(transcript)[-4000:]
                raise RuntimeError(
                    "abi-probe failed or timed out\n"
                    + tail.decode("utf-8", "replace"))
            for name, status in CHECK_RE.findall(out):
                key = name.decode()
                checks[key] = checks.get(key, True) and status == b"ok"
            m = FEATURE_RE.search(out)
            if m:
                for part in m.group(1).decode().split():
                    k, _, v = part.partition("=")
                    if v:
                        features[k] = int(v)
            for k, v in parse_lines(out).items():
                cpo = v["total"] / v["n"]
                if k not in rows or cpo < rows[k]["total"] / rows[k]["n"]:
                    rows[k] = v
        q.send("shutdown")
        time.sleep(1)
    finally:
        q.stop()
    blob = b"\n--- step ---\n".join(transcript)
    return rows, checks, features, blob


def ratio(rows, hi: str, lo: str):
    a = rows.get(f"NATIVE/{hi}")
    b = rows.get(f"NATIVE/{lo}")
    if not a or not b:
        return None
    return (a["total"] / a["n"]) / (b["total"] / b["n"])


def verify(checks, features, rows, expect_features: bool, require_perf: bool):
    errors = []
    failed = [k for k, ok in checks.items() if not ok]
    if failed:
        errors.append("correctness checks failed: " + ", ".join(sorted(failed)))
    if expect_features:
        for k in ("vdso_v2", "vdso_v3", "clock", "iovec", "pollset"):
            if features.get(k) != 1:
                errors.append(f"feature {k} absent (features={features})")
    if require_perf and features.get("clock") == 1:
        r = ratio(rows, "clock_mono_trap", "clock_mono_vdso")
        if r is None:
            errors.append("clock rows missing")
        elif r < 3.0:
            errors.append(f"vDSO clock not >=3x the trap path: {r:.3f}")
    if require_perf and features.get("iovec") == 1:
        for hi, lo in (("write8_memfd", "writev8_memfd"),
                       ("read8_memfd", "readv8_memfd")):
            r = ratio(rows, hi, lo)
            if r is None:
                errors.append(f"{hi}/{lo} rows missing")
            elif r < 1.10:
                errors.append(f"{lo} not >=1.10x faster than {hi}: {r:.3f}")
    if require_perf and features.get("pollset") == 1:
        # Both registered rows are gated.  The 16-pipe row spends most of its
        # time in the same shared pipe readiness lock on both sides and still
        # wins on the saved fd-table round trip and copies; the 64-memfd row
        # isolates those savings because readiness is a constant there.
        for hi, lo in (("poll16_empty", "regpoll16_empty"),
                       ("poll64_cheap", "regpoll64_cheap")):
            r = ratio(rows, hi, lo)
            if r is None:
                errors.append(f"{hi}/{lo} rows missing")
            elif r < 1.10:
                errors.append(
                    f"registered poll not >=1.10x faster than SYS_POLL "
                    f"({lo}): {r:.3f}")
    return errors


def fmt(v):
    return "n/a" if v is None else f"{v:.3f}"


def summarize(tag, base, after, outdir):
    md = [f"# Native ABI M1 probe: {tag}", ""]
    md.append("- QEMU TCG guest TSC ticks; minimum latency per op "
              "(n=1 rows are paired per-iteration minima)")
    md.append("- ratios are measured inside one boot; higher is better")
    md.append("")
    md.append("| row | baseline cyc/op | candidate cyc/op |")
    md.append("|---|---:|---:|")
    b_rows = base[0] if base else {}
    a_rows = after[0] if after else {}
    keys = sorted({k[7:] for k in list(b_rows) + list(a_rows) if k.startswith("NATIVE/")})
    for k in keys:
        b = b_rows.get(f"NATIVE/{k}")
        a = a_rows.get(f"NATIVE/{k}")
        bs = "n/a" if not b else f"{b['total'] / b['n']:.1f}"
        as_ = "n/a" if not a else f"{a['total'] / a['n']:.1f}"
        md.append(f"| {k} | {bs} | {as_} |")
    md.append("")
    md.append("| within-boot ratio | baseline | candidate |")
    md.append("|---|---:|---:|")
    for hi, lo, label in (
        ("clock_mono_trap", "clock_mono_vdso", "trap clock / vDSO clock"),
        ("write4_pipe", "writev4_pipe", "4 writes / writev(4), pipe"),
        ("read4_pipe", "readv4_pipe", "4 reads / readv(4), pipe"),
        ("write8_memfd", "writev8_memfd", "8 writes / writev(8), memfd"),
        ("read8_memfd", "readv8_memfd", "8 reads / readv(8), memfd"),
        ("poll16_empty", "regpoll16_empty", "poll(16) empty pipes / registered"),
        ("poll64_cheap", "regpoll64_cheap", "poll(64) memfd / registered"),
    ):
        md.append(f"| {label} | {fmt(ratio(b_rows, hi, lo))} | "
                  f"{fmt(ratio(a_rows, hi, lo))} |")
    md.append("")
    if after and after[1] is not None:
        md.append("Candidate features: " + ", ".join(
            f"{k}={v}" for k, v in sorted(after[2].items())))
        md.append("")
    text = "\n".join(md) + "\n"
    with open(os.path.join(outdir, "summary.md"), "w") as f:
        f.write(text)
    with open(os.path.join(outdir, "summary.json"), "w") as f:
        json.dump(
            {
                "tag": tag,
                "baseline": {"rows": b_rows, "checks": base[1] if base else {},
                              "features": base[2] if base else {}},
                "candidate": {"rows": a_rows, "checks": after[1] if after else {},
                               "features": after[2] if after else {}},
            },
            f, indent=2,
        )
    return text


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--tag", default="abi-perf")
    ap.add_argument("--baseline-kernel", default=None,
                    help="kernel.bin from the pre-change tree; enables the "
                         "before/after table")
    ap.add_argument("--kernel", default=os.path.join(BUILD, "kernel.bin"))
    ap.add_argument("--reps", type=int, default=2)
    ap.add_argument("--timeout", type=float, default=600.0)
    ap.add_argument("--allow-missing", action="store_true",
                    help="baseline kernel: new calls may be ENOSYS")
    ap.add_argument("--no-build", action="store_true")
    args = ap.parse_args()

    if not os.path.exists(BIOS):
        print("missing build/ferrum-bios.img; run make")
        return 2
    outdir = os.path.join(RESULT_DIR, args.tag)
    os.makedirs(outdir, exist_ok=True)
    hostfs = build_all(args.no_build)

    work0 = tempfile.mkdtemp(prefix="ferrum-abi-probe-bin-")
    try:
        probe = os.path.join(work0, "abi-probe")
        build_probe(probe)

        def one(kernel, label):
            work = tempfile.mkdtemp(prefix="ferrum-abi-work-")
            try:
                rows, checks, features, blob = run_kernel(
                    hostfs, work, kernel, probe, args.reps, args.timeout)
            finally:
                shutil.rmtree(work, ignore_errors=True)
            with open(os.path.join(outdir, f"{label}.log"), "wb") as f:
                f.write(blob)
            return rows, checks, features

        base = None
        if args.baseline_kernel:
            base = one(args.baseline_kernel, "baseline")
            errs = verify(base[1], base[2], base[0], expect_features=False,
                          require_perf=False)
            if errs:
                for e in errs:
                    print("baseline: " + e)
                return 1
        after = one(args.kernel, "candidate")
        errs = verify(after[1], after[2], after[0],
                      expect_features=not args.allow_missing,
                      require_perf=not args.allow_missing)
        text = summarize(args.tag, base, after, outdir)
        print(text)
        if errs:
            for e in errs:
                print("FAIL: " + e)
            return 1
        print("PASS: abi-probe correctness ok" +
              ("" if args.allow_missing else
               "; clock/writev/readv/regpoll thresholds met"))
        print(f"raw logs + summary: {outdir}")
        return 0
    finally:
        shutil.rmtree(work0, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
