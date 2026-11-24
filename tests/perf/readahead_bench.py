#!/usr/bin/env python3
"""Boot a readahead/fadvise/madvise probe on two kernels and compare.

The same static Linux-ABI probe and the same pre-injected FFS2 files are used
for every boot.  Each case reads a distinct file so the first pass is cold.
Numbers are QEMU TCG only; the runner prints them side by side and never calls
a ratio a speedup unless both kernels ran the same workload and the probe
reported `fails=0`.

Usage:
  python3 tests/perf/readahead_bench.py \
      --candidate-kernel build/kernel.bin \
      --baseline-kernel /path/to/baseline-kernel.bin \
      --rounds 2
"""
import argparse
import os
import pathlib
import re
import shutil
import statistics
import subprocess
import sys
import tempfile

ROOT = pathlib.Path(__file__).resolve().parents[2]
BUILD = ROOT / "build"
PROBE_SRC = ROOT / "tests" / "perf" / "readahead_probe.c"
PROBE_NAME = "readahead-probe"
DATA_MIB = 1
FILES = (
    "ra-4k",
    "ra-64k",
    "ra-1m",
    "ra-map-plain",
    "ra-map-will",
    "ra-map-rand",
    "ra-map-seq",
    "ra-hint",
    "ra-benefit",
)
NUM_KEYS = ("ns", "ra_ns", "pread_ns", "minflt", "bytes", "n", "sum")


def run(cmd, **kw):
    print("+ " + " ".join(str(x) for x in cmd))
    return subprocess.run(cmd, **kw)


def fail(msg):
    print(f"readahead_bench: ERROR: {msg}", file=sys.stderr)
    raise SystemExit(1)


def ensure_probe(work):
    out = work / PROBE_NAME
    cc = os.environ.get("CC", "gcc")
    r = run([cc, "-O2", "-static", "-o", str(out), str(PROBE_SRC)],
            capture_output=True, text=True)
    if r.returncode != 0:
        fail(f"probe compile failed:\n{r.stdout}{r.stderr}")
    return out


def find_hostfs():
    for p in (
        BUILD / "hostfs",
        ROOT / "hostfs" / "target" / "release" / "hostfs",
        pathlib.Path("/home/ubuntu/my_own_os/hostfs/target/release/hostfs"),
    ):
        if p.is_file():
            return p
    fail("hostfs binary missing; run make hostfs")


def make_data(work):
    """One non-sparse 1 MiB pattern file per probe case."""
    path = work / "pattern.bin"
    block = bytes(((i * 37 + 11) & 0xFF) for i in range(4096))
    with path.open("wb") as f:
        for _ in range(DATA_MIB * 256):
            f.write(block)
    return path


def make_image(kernel, probe, data, work, tag):
    fs = work / f"{tag}-ffs2.img"
    shutil.copyfile(BUILD / "ffs2.img", fs)
    h = find_hostfs()
    r = run([str(h), "--image", str(fs), "--put", str(probe), "/" + PROBE_NAME],
            capture_output=True, text=True)
    if r.returncode != 0:
        fail(f"hostfs probe put failed:\n{r.stdout}{r.stderr}")
    for name in FILES:
        r = run([str(h), "--image", str(fs), "--put", str(data), "/" + name],
                capture_output=True, text=True)
        if r.returncode != 0:
            fail(f"hostfs data put {name} failed:\n{r.stdout}{r.stderr}")
    disk = work / f"{tag}-disk.img"
    r = run([
        sys.executable, str(ROOT / "tools" / "mkdisk.py"),
        "--stage1", str(BUILD / "stage1.bin"),
        "--stage2", str(BUILD / "stage2.bin"),
        "--kernel", str(kernel),
        "--fs", str(fs),
        "--out", str(disk),
    ], capture_output=True, text=True)
    if r.returncode != 0:
        fail(f"mkdisk failed:\n{r.stdout}{r.stderr}")
    return disk


def run_probe(disk, work, tag, timeout):
    commands = work / f"{tag}-commands.txt"
    commands.write_text(
        f"linux /disk/{PROBE_NAME}\n"
        "expect:RA-PROBE-OK\n"
        "shutdown\n",
        encoding="ascii",
    )
    log = work / f"{tag}.log"
    env = os.environ.copy()
    env["PATH"] = str(ROOT / "tools" / "qemu-slots") + ":" + env.get("PATH", "")
    env["QEMU_SLOTS"] = "1"
    env["QEMU_SLOT_DIR"] = str(work / f"{tag}-slots")
    env["TEST_TMPDIR"] = str(work)
    r = run([sys.executable, str(ROOT / "tools" / "test_qemu.py"),
             "--image", str(disk), "--mode", "bios",
             "--timeout", str(timeout), "--commands", str(commands),
             "--log", str(log)], env=env, capture_output=True, text=True)
    if r.returncode != 0:
        fail(f"QEMU harness {tag} failed ({r.returncode}); log {log}")
    text = log.read_text(errors="replace")
    if "RA-PROBE-OK" not in text:
        fail(f"probe did not print RA-PROBE-OK for {tag}; log {log}")
    rows = {}
    fails = None
    for line in text.splitlines():
        if line.startswith("RA-PROBE-OK"):
            m = re.search(r"fails=(\d+)", line)
            if m:
                fails = int(m.group(1))
            continue
        if not line.startswith("RA "):
            continue
        parts = line.split()
        if len(parts) < 3:
            continue
        key = " ".join(parts[1:3])
        vals = {}
        for k, v in re.findall(r"([a-z_]+)=(-?[0-9]+)", line):
            if k in NUM_KEYS and int(v) >= 0:
                vals[k] = int(v)
        rows.setdefault(key, []).append(vals)
    if fails is None:
        fail(f"missing fails= marker for {tag}; log {log}")
    return rows, fails, log


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--candidate-kernel", default=str(BUILD / "kernel.bin"))
    ap.add_argument("--baseline-kernel", default="")
    ap.add_argument("--rounds", type=int, default=2)
    ap.add_argument("--timeout", type=float, default=300.0)
    ap.add_argument("--tag", default="readahead")
    a = ap.parse_args()
    if a.rounds < 1:
        fail("--rounds must be >= 1")
    for p in (BUILD / "ffs2.img", BUILD / "stage1.bin", BUILD / "stage2.bin",
              pathlib.Path(a.candidate_kernel)):
        if not p.is_file():
            fail(f"missing kernel/build artifact {p}; run make")
    work = pathlib.Path(tempfile.mkdtemp(prefix="ferrum-readahead-bench-",
                                         dir="/dev/shm" if pathlib.Path("/dev/shm").is_dir() else None))
    print(f"work: {work}")
    probe = ensure_probe(work)
    data = make_data(work)
    kernels = {"candidate": pathlib.Path(a.candidate_kernel)}
    if a.baseline_kernel:
        base = pathlib.Path(a.baseline_kernel)
        if not base.is_file():
            fail(f"baseline kernel missing: {base}")
        kernels["baseline"] = base
    disks = {tag: make_image(k, probe, data, work, tag) for tag, k in kernels.items()}
    results = {tag: [] for tag in kernels}
    fail_counts = {tag: 0 for tag in kernels}
    for i in range(a.rounds):
        for tag in kernels:
            rows, fails, log = run_probe(disks[tag], work, f"{tag}-r{i+1}", a.timeout)
            results[tag].append(rows)
            fail_counts[tag] += fails
            print(f"  {tag} r{i+1}: fails={fails} log={log}")
    # Median of each metric per key.
    med = {}
    for tag in kernels:
        keys = set()
        for r in results[tag]:
            keys.update(r)
        med[tag] = {}
        for key in keys:
            metric = {}
            for r in results[tag]:
                for vals in r.get(key, []):
                    for k, v in vals.items():
                        metric.setdefault(k, []).append(v)
            med[tag][key] = {k: statistics.median(v) for k, v in metric.items()}
    print("\nREADAHEAD (median; ratio = baseline/candidate, >1 candidate faster)")
    for key in sorted(set().union(*(m.keys() for m in med.values()))):
        b = med.get("baseline", {}).get(key, {})
        c = med.get("candidate", {}).get(key, {})
        if not c:
            continue
        detail = []
        for k in ("ns", "ra_ns", "pread_ns", "minflt"):
            if k not in c:
                continue
            if k in b and b[k] and c[k]:
                detail.append(f"{k}={c[k]} ({b[k] / c[k]:.2f}x vs base)")
            else:
                detail.append(f"{k}={c[k]}")
        print(f"  {key:24} " + " ".join(detail))
    print(f"\nfail counts: " + " ".join(f"{t}={fail_counts[t]}" for t in kernels))
    print(f"logs/workdir: {work}")
    if any(fail_counts.values()):
        print("WARNING: a nonzero fail count means the probe itself failed on "
              "at least one case; do not treat the timing table as a valid A/B.")
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
