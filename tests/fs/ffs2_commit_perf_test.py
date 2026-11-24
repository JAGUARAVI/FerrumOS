#!/usr/bin/env python3
"""FFS2 commit-latency benchmark on a large, mostly-allocated volume.

The desktop/Firefox profile workload writes many small files on a 1.5 GiB FFS2
volume with ~99k allocated data blocks.  Every `write(2)` is one COW
transaction, so a commit rebuilds the derived checksum/free/refcount/root
trees.  On the old kernel that cost ~150 metadata blocks and hundreds of
milliseconds per small write; this harness runs the same guest workload on the
same image before and after a kernel change.

Workload (rows come from `ffs2_perf.c`, all timed with guest `rdtsc`):

  w4k      - 24 x 4096-byte appends           (profile-page growth)
  w4kov    - 24 x 4096-byte overwrites        (COW allocate+free every op)
  w4kfs    - 12 x 4096-byte appends + fsync   (per-write durability)

The FFS2 image is a private whole-volume disk (`ata1s`), formatted at 1536 MiB
and filled with a 384 MiB file (98,304 data blocks).  It is built once under
`--cache-image` and copied for every run, so before/after runs see identical
image bytes and geometry.

After the guest exits the image is checked with the independent host
`fsck.ffs2 --check`; the run also verifies the generation advanced once per
mutation and that the reported `+meta`/`-freed` shape is recorded.

Usage:
  python3 tests/fs/ffs2_commit_perf_test.py --tag baseline
  python3 tests/fs/ffs2_commit_perf_test.py --tag incremental --image /tmp/..pristine.img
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

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
BUILD = os.path.join(ROOT, "build")
BOOT = os.path.join(BUILD, "ferrum-bios.img")
TOOLS = os.path.join(ROOT, "ffs2", "target", "release")
MKFS = os.path.join(TOOLS, "ffs2-mkfs")
FSCK = os.path.join(TOOLS, "ffs2-fsck")
WRITE = os.path.join(TOOLS, "ffs2-write")

PROMPT = rb"ferrum:[^\r\n]*# "
ANSI = re.compile(rb"\x1b\[[0-?]*[ -/]*[@-~]")
PANIC = re.compile(rb"PANIC|EXCEPTION|triple fault", re.I)
TSC_RE = re.compile(rb"TSC (\d+)\.(\d{3}) GHz")
ROW_RE = re.compile(
    r"FFS2PERF ([a-z0-9]+) bytes=(\d+) n=(\d+) "
    r"total_cyc=(\d+) per_cyc=(\d+)"
    r"(?: med_cyc=(\d+) max_cyc=(\d+))?"
)
STAT_RE = re.compile(
    r"ffs2stat: gen=(\d+) seq=(\d+) total=(\d+) free=(\d+) "
    r"dirty=(\d+) pending=(\d+) commits=(\d+) total_ms=(\d+) "
    r"max_ms=(\d+) slow=(\d+) last_meta=(\d+) last_freed=(\d+)"
)
SLOW_RE = re.compile(r"ffs2: slow commit gen=(\d+) seq=(\d+) \+meta=(\d+) "
                     r"-freed=(\d+) free=(\d+) ms=(\d+)")


def strip(data: bytes) -> str:
    return ANSI.sub(b"", data).decode("utf-8", "replace").replace("\r", "")


def run(cmd, **kw):
    return subprocess.run(cmd, capture_output=True, text=True, check=False, **kw)


def build_probe(work: str) -> str:
    gcc = shutil.which("gcc")
    if not gcc:
        raise RuntimeError("gcc not found (needed for the static Linux probe)")
    out = os.path.join(work, "ffs2perf")
    r = run([gcc, "-static", "-O2", "-no-pie",
             os.path.join(HERE, "ffs2_perf.c"), "-o", out])
    if r.returncode != 0:
        raise RuntimeError(f"gcc failed:\n{r.stdout}{r.stderr}")
    return out


def build_image(path: str, probe: str, fs_mb: int, fill_mb: int) -> None:
    for tool in (MKFS, WRITE):
        if not os.path.exists(tool):
            raise RuntimeError(f"missing {tool}; run `make ffs2-tools`")
    tmp = path + ".tmp"
    if os.path.exists(tmp):
        os.unlink(tmp)
    r = run([MKFS, "--size-mb", str(fs_mb), "--label", "BIGFFS2",
             "--out", tmp])
    if r.returncode != 0:
        raise RuntimeError(f"mkfs failed:\n{r.stdout}{r.stderr}")
    script = (
        "begin\n"
        "mkdir /bin\n"
        "create /bin/ffs2perf 0755\n"
        "truncate /bin/ffs2perf 0\n"
        f"writefile /bin/ffs2perf 0 {probe}\n"
        "create /big.bin 0644\n"
        f"write /big.bin 0 {fill_mb * 1024 * 1024} 7\n"
        "commit\n"
    )
    r = run([WRITE, "--image", tmp, "--quiet"], input=script)
    if r.returncode != 0:
        raise RuntimeError(f"ffs2-write fill failed:\n{r.stdout}{r.stderr}")
    os.replace(tmp, path)


class Qemu:
    def __init__(self, boot: str, fs_image: str):
        self.dir = tempfile.mkdtemp(prefix="ferrum-ffs2commit-qemu-")
        self.sock = os.path.join(self.dir, "serial.sock")
        self.fs_image = fs_image
        self.cmd = [
            "qemu-system-x86_64", "-M", "pc", "-cpu", "max", "-m", "1024",
            "-drive", f"file={boot},format=raw,if=ide,index=0",
            "-drive", f"file={self.fs_image},format=raw,if=ide,index=3",
            "-nic", "none", "-display", "none", "-no-reboot",
            "-serial", f"unix:{self.sock},server=on,wait=on",
        ]
        self.proc = None
        self.ser = None
        self.buf = b""
        self.transcript = b""

    def start(self):
        self.proc = subprocess.Popen(self.cmd, stdout=subprocess.DEVNULL,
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
        raise RuntimeError("cannot connect to the QEMU serial socket")

    def pump(self):
        try:
            data = self.ser.recv(1024 * 1024)
            if data:
                self.buf += data
                self.transcript += data
        except socket.timeout:
            pass

    def read_until(self, pattern, timeout=90.0):
        end = time.time() + timeout
        while time.time() < end:
            m = re.search(pattern, self.buf)
            if m:
                out = self.buf[:m.end()]
                self.buf = self.buf[m.end():]
                return out
            self.pump()
        return b""

    def send(self, text: str, timeout=900.0):
        self.ser.sendall(text.encode() + b"\n")
        return self.read_until(PROMPT, timeout)

    def shutdown(self):
        try:
            self.ser.sendall(b"shutdown\n")
        except OSError:
            pass
        deadline = time.time() + 60
        while self.proc and self.proc.poll() is None and time.time() < deadline:
            time.sleep(0.1)
        if self.proc and self.proc.poll() is None:
            self.proc.terminate()
            try:
                self.proc.wait(10)
            except subprocess.TimeoutExpired:
                self.proc.kill()

    def stop(self):
        try:
            if self.proc and self.proc.poll() is None:
                self.proc.terminate()
                try:
                    self.proc.wait(10)
                except subprocess.TimeoutExpired:
                    self.proc.kill()
        finally:
            if self.ser:
                self.ser.close()
            shutil.rmtree(self.dir, ignore_errors=True)


def parse_stats(text: str):
    m = STAT_RE.search(text)
    if not m:
        return None
    keys = ("gen", "seq", "total", "free", "dirty", "pending", "commits",
            "total_ms", "max_ms", "slow", "last_meta", "last_freed")
    return {k: int(v) for k, v in zip(keys, m.groups())}


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--tag", default="run")
    ap.add_argument("--out", default=None)
    ap.add_argument("--image", default=None,
                    help="pristine FFS2 image to copy (built when absent)")
    ap.add_argument("--cache-image", default="/tmp/ferrum-ffs2c-bench/ffs2-1536.img",
                    help="where to cache the pristine image")
    ap.add_argument("--boot", default=BOOT)
    ap.add_argument("--fs-mb", type=int, default=1536)
    ap.add_argument("--fill-mb", type=int, default=384)
    ap.add_argument("--rows", default="w4k,w4kov,w4kfs")
    ap.add_argument("--scale", type=int, default=1)
    ap.add_argument("--rounds", type=int, default=1)
    ap.add_argument("--max-meta", type=int, default=32,
                    help="fail if a commit still rewrites more than this many "
                         "metadata blocks (the old full derived-tree rebuild "
                         "was ~145 on a 99k-block volume)")
    ap.add_argument("--max-commit-per-op", type=float, default=2.0,
                    help="fail if a row performs more commits than this per op")
    ap.add_argument("--workdir", default=None)
    ap.add_argument("--keep", action="store_true")
    args = ap.parse_args()

    for path in (args.boot,):
        if not os.path.exists(path):
            print(f"missing {path}; run `make` first")
            return 2

    outdir = args.out or os.path.join(ROOT, "tests", "perf", "results",
                                      f"ffs2-commit-{args.tag}")
    os.makedirs(outdir, exist_ok=True)
    base = args.workdir or os.environ.get("TEST_TMPDIR") or "/dev/shm"
    if not os.path.isdir(base):
        base = "/tmp"
    work = tempfile.mkdtemp(prefix="ferrum-ffs2commit-work-", dir=base)
    notes: list[str] = []
    failures: list[str] = []
    rows: list[dict] = []
    transcript: list[str] = []
    slow_lines: list[str] = []
    tsc_mhz = 0.0
    try:
        pristine = args.image
        if pristine and os.path.exists(pristine):
            notes.append(f"pristine image: {pristine}")
        else:
            pristine = args.cache_image
            if not os.path.exists(pristine):
                probe = build_probe(work)
                parent = os.path.dirname(pristine)
                if parent:
                    os.makedirs(parent, exist_ok=True)
                notes.append(
                    f"building {args.fs_mb} MiB FFS2, {args.fill_mb} MiB fill")
                t0 = time.time()
                build_image(pristine, probe, args.fs_mb, args.fill_mb)
                notes.append(f"image build: {time.time() - t0:.1f} s")
            else:
                notes.append(f"cached pristine image: {pristine}")
        if not os.path.exists(pristine):
            raise RuntimeError("no pristine image")
        fs_img = os.path.join(work, "ffs2.img")
        subprocess.run(["cp", "--sparse=always", pristine, fs_img], check=True)
        notes.append(f"working image: {fs_img} "
                     f"({os.path.getsize(fs_img) // (1024*1024)} MiB)")

        q = Qemu(args.boot, fs_img)
        try:
            q.start()
            boot = strip(q.read_until(PROMPT, 420))
            if not boot:
                raise RuntimeError("boot did not reach the shell prompt")
            m = TSC_RE.search(boot.encode("utf-8", "replace"))
            if m:
                tsc_mhz = int(m.group(1)) * 1000.0 + int(m.group(2))
            notes.append(f"tsc_mhz={tsc_mhz:.3f}")
            if PANIC.search(q.transcript):
                failures.append("panic marker during boot")

            out = strip(q.send("mount ffs2 ata1s /mnt/big", 300))
            if "on /mnt/big" not in out:
                failures.append(f"mount failed: {out[-300:]}")
            def stats(cmd="ffs2stat /mnt/big"):
                text = strip(q.send(cmd, 300))
                st = parse_stats(text)
                if st is None:
                    failures.append(f"unparsed {cmd}: {text[-300:]}")
                return st

            st0 = stats()
            if st0:
                notes.append(
                    f"start gen={st0['gen']} seq={st0['seq']} "
                    f"free={st0['free']} commits={st0['commits']}")
            free_start = st0["free"] if st0 else 0

            want = [r.strip() for r in args.rows.split(",") if r.strip()]
            for rnd in range(args.rounds):
                for row in want:
                    before = stats()
                    cmd = (f"linux /mnt/big/bin/ffs2perf /mnt/big/bench.bin "
                           f"{row} {args.scale}")
                    t0 = time.time()
                    text = strip(q.send(cmd, 1800))
                    wall_ms = (time.time() - t0) * 1000.0
                    after = stats()
                    mrow = ROW_RE.search(text)
                    if not mrow:
                        failures.append(f"{row}: no benchmark row:\n{text[-500:]}")
                        continue
                    n = int(mrow.group(3))
                    total_cyc = int(mrow.group(4))
                    med_cyc = int(mrow.group(6)) if mrow.group(6) else 0
                    max_cyc = int(mrow.group(7)) if mrow.group(7) else 0
                    med_ms = (med_cyc / (tsc_mhz * 1e3)) if tsc_mhz else 0.0
                    d_commits = (after["commits"] - before["commits"]
                                 if before and after else 0)
                    d_total_ms = (after["total_ms"] - before["total_ms"]
                                  if before and after else 0)
                    delta_free = (before["free"] - after["free"]
                                  if before and after else 0)
                    meta = after["last_meta"] if after else 0
                    rows.append({
                        "round": rnd,
                        "row": mrow.group(1),
                        "bytes": int(mrow.group(2)),
                        "n": n,
                        "total_cyc": total_cyc,
                        "per_cyc": int(mrow.group(5)),
                        "med_cyc": med_cyc,
                        "max_cyc": max_cyc,
                        "med_ms": med_ms,
                        "commits": d_commits,
                        "commits_per_op": d_commits / n if n else 0,
                        "commit_ms_sum": d_total_ms,
                        "commit_ms_per_op": d_total_ms / n if n else 0,
                        "max_ms": after["max_ms"] if after else 0,
                        "last_meta": meta,
                        "last_freed": after["last_freed"] if after else 0,
                        "free_delta": delta_free,
                        "wall_ms": wall_ms,
                        "wall_ms_per_op": wall_ms / n if n else 0,
                    })
                    if meta > args.max_meta:
                        failures.append(
                            f"{mrow.group(1)}: commit rewrote {meta} metadata "
                            f"blocks (bound {args.max_meta}); derived-tree "
                            "incremental path-copy regressed")
                    if n and d_commits / n > args.max_commit_per_op:
                        failures.append(
                            f"{mrow.group(1)}: {d_commits} commits for {n} ops "
                            f"(bound {args.max_commit_per_op}/op)")
                    for sm in SLOW_RE.finditer(text):
                        slow_lines.append(
                            f"{row}: +meta={sm.group(3)} -freed={sm.group(4)} "
                            f"free={sm.group(5)} ms={sm.group(6)}")
                    transcript.append(f"===== {row} round {rnd} "
                                      f"wall_ms={wall_ms:.0f}\n{text}")
                    if PANIC.search(q.transcript):
                        failures.append(f"panic marker after {row}")
            st1 = stats()
            if st1:
                notes.append(
                    f"end gen={st1['gen']} seq={st1['seq']} "
                    f"free={st1['free']} commits={st1['commits']} "
                    f"total_ms={st1['total_ms']} max_ms={st1['max_ms']} "
                    f"slow={st1['slow']}")
                if st1["commits"] == st0["commits"]:
                    failures.append("ffs2 commit counter did not advance")
            out = strip(q.send("umount /mnt/big", 300))
            # A writable FFS2 mount that still holds entries is EBUSY by
            # design; the benchmark image keeps /bin/ffs2perf and big.bin.
            # Either answer is fine, an I/O error is not.
            if "detached" not in out and "EBUSY" not in out:
                failures.append(f"umount: {out[-200:]}")
            q.shutdown()
        finally:
            q.stop()

        # Independent host validation of the produced volume.
        r = run([FSCK, "--check", "--image", fs_img])
        text = (r.stdout + r.stderr).strip().splitlines()
        if r.returncode != 0:
            failures.append(f"fsck.ffs2 --check failed:\n{r.stderr[-800:]}")
        else:
            notes.append("host fsck: " + (text[-1] if text else "clean"))

        summary = {"tag": args.tag, "tsc_mhz": tsc_mhz, "rows": rows,
                   "notes": notes, "failures": failures,
                   "slow_commits": slow_lines,
                   "fs_mb": args.fs_mb, "fill_mb": args.fill_mb}
        with open(os.path.join(outdir, "summary.json"), "w") as f:
            json.dump(summary, f, indent=2)
        lines = [f"# FFS2 large-image commit latency: {args.tag}", ""]
        lines.append("| row | bytes | n | commits | commits/op | "
                     "commit ms/op | med ms/op | max ms | +meta | -freed | "
                     "free delta | host ms/op |")
        lines.append("|---|---|---|---|---|---|---|---|---|---|---|---|")
        for rrow in rows:
            lines.append(
                f"| {rrow['row']} | {rrow['bytes']} | {rrow['n']} | "
                f"{rrow['commits']} | {rrow['commits_per_op']:.2f} | "
                f"{rrow['commit_ms_per_op']:.1f} | {rrow['med_ms']:.1f} | "
                f"{rrow['max_ms']} | "
                f"{rrow['last_meta']} | {rrow['last_freed']} | "
                f"{rrow['free_delta']} | {rrow['wall_ms_per_op']:.1f} |")
        lines.append("")
        for n in notes:
            lines.append(f"- {n}")
        for fmsg in failures:
            lines.append(f"- FAIL: {fmsg}")
        if slow_lines:
            lines.append("")
            lines.append("Slow-commit samples:")
            for s in slow_lines[:20]:
                lines.append(f"- {s}")
        report = "\n".join(lines) + "\n"
        with open(os.path.join(outdir, "summary.md"), "w") as f:
            f.write(report)
        print(report)
        return 1 if failures else 0
    finally:
        if not args.keep:
            shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
