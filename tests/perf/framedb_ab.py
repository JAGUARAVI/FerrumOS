#!/usr/bin/env python3
"""A/B the dense frame database with one probe and one image.

Both kernels boot the same FFS2 image with the same static Linux probe.  The
probe prints `FRAMEDB ... ns=... fail=...`; this runner compares medians and
never labels a result a speedup unless the same workload was run on both.

Usage:
  python3 tests/perf/framedb_ab.py \
      --baseline-kernel build/kernel.bin \
      --candidate-kernel /tmp/framedb3-kernel.bin \
      --rounds 2 --tag framedb-p1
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
import time

ROOT = pathlib.Path(__file__).resolve().parents[2]
BUILD = ROOT / "build"
PROBE_SRC = ROOT / "tests" / "perf" / "framedb_probe.c"
PROBE_NAME = "framedb-probe"
METRICS = ("fork_cow_ns", "teardown_ns", "exec_ns", "munmap_ns")
NS_KEYS = set(METRICS)


def run(cmd, **kw):
    print("+ " + " ".join(str(x) for x in cmd))
    return subprocess.run(cmd, **kw)


def fail(msg):
    print(f"framedb_ab: ERROR: {msg}", file=sys.stderr)
    raise SystemExit(1)


def ensure_probe(work):
    out = work / PROBE_NAME
    cc = os.environ.get("CC", "gcc")
    r = run([cc, "-O2", "-static", "-o", str(out), str(PROBE_SRC)],
            capture_output=True, text=True)
    if r.returncode != 0:
        fail(f"probe compile failed:\n{r.stdout}{r.stderr}")
    return out


def hostfs():
    for p in (
        BUILD / "hostfs",
        ROOT / "hostfs" / "target" / "release" / "hostfs",
        pathlib.Path("/home/ubuntu/my_own_os/hostfs/target/release/hostfs"),
    ):
        if p.is_file():
            return p
    fail("hostfs binary missing; run make hostfs")


def normalize_kernel(path, work, tag):
    src = pathlib.Path(path)
    if not src.is_file():
        fail(f"kernel missing: {src}")
    if src.read_bytes()[:4] == b"\x7fELF":
        raw = work / f"{tag}-kernel.bin"
        r = run(["objcopy", "-O", "binary", str(src), str(raw)],
                capture_output=True, text=True)
        if r.returncode != 0:
            fail(f"objcopy {src} failed:\n{r.stdout}{r.stderr}")
        return raw
    return src


def make_image(kernel, probe, work, tag):
    fs = work / f"{tag}-ffs2.img"
    shutil.copyfile(BUILD / "ffs2.img", fs)
    h = hostfs()
    r = run([str(h), "--image", str(fs), "--put", str(probe), "/bin/" + PROBE_NAME],
            capture_output=True, text=True)
    if r.returncode != 0:
        fail(f"hostfs put failed:\n{r.stdout}{r.stderr}")
    disk = work / f"{tag}-disk.img"
    cmd = [sys.executable, str(ROOT / "tools" / "mkdisk.py"),
           "--stage1", str(BUILD / "stage1.bin"),
           "--stage2", str(BUILD / "stage2.bin"),
           "--kernel", str(kernel),
           "--fs", str(fs),
           "--out", str(disk)]
    r = run(cmd, capture_output=True, text=True)
    if r.returncode != 0:
        fail(f"mkdisk failed:\n{r.stdout}{r.stderr}")
    return disk


def run_probe(disk, work, tag, timeout):
    commands = work / f"{tag}-commands.txt"
    commands.write_text(
        f"linux /disk/bin/{PROBE_NAME}\n"
        "expect:FRAMEDB-OK\n"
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
    if "FRAMEDB-OK" not in text:
        fail(f"probe did not print FRAMEDB-OK for {tag}; log {log}")
    vals = {k: [] for k in NS_KEYS}
    fails = 0
    for line in text.splitlines():
        if not line.startswith("FRAMEDB "):
            continue
        for key, raw in re.findall(r"([a-z_]+)=([0-9]+)", line):
            if key in NS_KEYS:
                vals[key].append(int(raw))
            elif key == "fail":
                fails += int(raw)
    for key in NS_KEYS:
        if not vals[key]:
            fail(f"missing {key} in {tag}; log {log}")
    return {k: statistics.median(v) for k, v in vals.items()}, fails, log


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--baseline-kernel", default=str(BUILD / "kernel.bin"))
    ap.add_argument("--candidate-kernel", required=True)
    ap.add_argument("--rounds", type=int, default=2)
    ap.add_argument("--timeout", type=float, default=420.0)
    ap.add_argument("--tag", default="framedb")
    a = ap.parse_args()
    if a.rounds < 1:
        fail("--rounds must be >= 1")
    for p in (BUILD / "ffs2.img", BUILD / "stage1.bin", BUILD / "stage2.bin"):
        if not p.is_file():
            fail(f"missing build artifact {p}; run make")
    work = pathlib.Path(tempfile.mkdtemp(prefix="ferrum-framedb-ab-"))
    print(f"work: {work}")
    probe = ensure_probe(work)
    base_raw = normalize_kernel(a.baseline_kernel, work, "baseline")
    cand_raw = normalize_kernel(a.candidate_kernel, work, "candidate")
    base_disk = make_image(base_raw, probe, work, "baseline")
    cand_disk = make_image(cand_raw, probe, work, "candidate")
    runs = {"baseline": [], "candidate": []}
    fails = {"baseline": 0, "candidate": 0}
    for i in range(a.rounds):
        for tag, disk in (("baseline", base_disk), ("candidate", cand_disk)):
            vals, f, log = run_probe(disk, work, f"{tag}-r{i+1}", a.timeout)
            runs[tag].append(vals)
            fails[tag] += f
            print(f"  {tag} r{i+1}: " +
                  " ".join(f"{k}={vals[k]//1000}us" for k in METRICS) +
                  f" fail={f} log={log}")
    med = {tag: {k: statistics.median(r[k] for r in runs[tag]) for k in METRICS}
           for tag in runs}
    print("\nFRAMEDB A/B (median ns; ratio = baseline/candidate, >1 candidate faster)")
    print(f"{'metric':16} {'baseline':>12} {'candidate':>12} {'ratio':>8}")
    for k in METRICS:
        b = int(med["baseline"][k])
        c = int(med["candidate"][k])
        ratio = (b / c) if c else 0.0
        print(f"{k:16} {b:12d} {c:12d} {ratio:8.3f}x")
    print(f"\nfail counts: baseline={fails['baseline']} candidate={fails['candidate']}")
    print(f"logs/workdir: {work}")
    if fails["baseline"] or fails["candidate"]:
        print("WARNING: a nonzero fail count means the corresponding scenario is "
              "not a valid performance comparison.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
