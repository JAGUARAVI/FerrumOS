#!/usr/bin/env python3
"""FFS2 write-path latency A/B harness (QEMU TCG).

Measures the three numbers the storage performance work targets:

  * single-commit latency      - one 1-byte or 2048-byte write(2) = one commit
  * 64 KiB write latency       - one Linux-ABI write(2) of 65536 bytes
  * native 64 KiB write        - the native ABI copies 2048-byte chunks, so the
                                 probe records the real multi-chunk cost and the
                                 superblock sequence delta proves the commit
                                 count

Both probes are real guest programs: `ffs2_perf.c` runs as a static glibc
Linux-ABI binary, `ffs2_write_probe.rs` as a freestanding native (int 0x80)
binary.  Timing is rdtsc inside the guest; console output happens after each
timed row because one serial line costs milliseconds under TCG.

The image is a private 96 MiB FFS2 volume in a generated BIOS disk, so the
same workload can be run before and after a kernel change and the partition
is extracted afterwards for `fsck.ffs2 --check`.

Usage:
  python3 tests/fs/ffs2_perf_test.py --tag baseline
  python3 tests/fs/ffs2_perf_test.py --tag commit-batch --scale 2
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
KERNEL = os.path.join(BUILD, "kernel.bin")
STAGE1 = os.path.join(BUILD, "stage1.bin")
STAGE2 = os.path.join(BUILD, "stage2.bin")
ESP = os.path.join(BUILD, "efi-fat.img")
TOOLS = os.path.join(ROOT, "ffs2", "target", "release")
MKFS = os.path.join(TOOLS, "ffs2-mkfs")
FSCK = os.path.join(TOOLS, "ffs2-fsck")
MKFFS2 = os.path.join(ROOT, "tools", "mkffs2.py")

PROMPT = rb"ferrum:[^\r\n]*# "
ANSI = re.compile(rb"\x1b\[[0-?]*[ -/]*[@-~]")
PANIC = re.compile(rb"PANIC|EXCEPTION|triple fault", re.I)
TSC_RE = re.compile(rb"TSC (\d+)\.(\d{3}) GHz")
ROW_RE = re.compile(
    r"FFS2PERF(?:-(NATIVE))? ([a-z0-9]+) bytes=(\d+) n=(\d+) "
    r"total_cyc=(\d+) per_cyc=(\d+)"
)
STAT_RE = re.compile(r"ffs2stat: gen=(\d+) seq=(\d+)")


def strip(data: bytes) -> str:
    return ANSI.sub(b"", data).decode("utf-8", "replace").replace("\r", "")


def run(cmd, **kw):
    return subprocess.run(cmd, capture_output=True, text=True, check=False, **kw)


def build_probes(work: str) -> tuple[str, str]:
    gcc = shutil.which("gcc")
    if not gcc:
        raise RuntimeError("gcc not found (needed for the static Linux probe)")
    linux_bin = os.path.join(work, "ffs2perf-linux")
    r = run([gcc, "-static", "-O2", "-no-pie",
             os.path.join(HERE, "ffs2_perf.c"), "-o", linux_bin])
    if r.returncode != 0:
        raise RuntimeError(f"gcc failed:\n{r.stdout}{r.stderr}")

    rustc = os.environ.get("RUSTC") or shutil.which("rustc")
    if not rustc:
        cand = os.path.expanduser("~/.cargo/bin/rustc")
        if os.path.exists(cand):
            rustc = cand
    if not rustc:
        raise RuntimeError("rustc not found (needed for the native probe)")
    native_bin = os.path.join(work, "ffs2perf-native")
    ld = os.path.join(ROOT, "user", "user.ld")
    cmd = [
        rustc, "--edition", "2021", "--crate-type", "bin",
        "--target", "x86_64-unknown-linux-gnu",
        "-C", "opt-level=2", "-C", "panic=abort", "-C", "debuginfo=0",
        "-C", "strip=debuginfo", "-C", "codegen-units=1",
        "-C", "relocation-model=static", "-C", "code-model=large",
        "-C", "no-redzone=yes", "-C", "force-frame-pointers=no",
        "-C", f"link-arg=-T{ld}", "-C", "link-arg=-nostdlib",
        "-C", "link-arg=-no-pie", "-C", "link-arg=-Wl,--no-dynamic-linker",
        "-C", "link-arg=-Wl,--build-id=none",
        "-C", "link-arg=-Wl,-z,noexecstack",
        "-C", "link-arg=-Wl,--gc-sections",
        "-o", native_bin, os.path.join(HERE, "ffs2_write_probe.rs"),
    ]
    r = run(cmd)
    if r.returncode != 0:
        raise RuntimeError(f"native probe build failed:\n{r.stderr}")
    validate = os.path.join(ROOT, "user", "validate.sh")
    if os.path.exists(validate):
        v = run([validate, native_bin])
        if v.returncode != 0:
            raise RuntimeError(f"native probe validation failed:\n{v.stdout}{v.stderr}")
    return linux_bin, native_bin


def build_image(work: str, linux_bin: str, native_bin: str) -> tuple[str, str]:
    if not os.path.exists(MKFS):
        raise RuntimeError(f"missing {MKFS}; run `make ffs2-tools`")
    fs_img = os.path.join(work, "ffs2.img")
    r = run([sys.executable, MKFFS2, "--out", fs_img, "--size-mb", "96",
             "--label", "PERFFS2",
             "--put", linux_bin, "/bin/ffs2perf",
             "--put", native_bin, "/bin/ffs2perf-native"])
    if r.returncode != 0:
        raise RuntimeError(f"mkffs2 failed:\n{r.stdout}{r.stderr}")
    disk = os.path.join(work, "disk.img")
    r = run([sys.executable, os.path.join(ROOT, "tools", "mkdisk.py"),
             "--stage1", STAGE1, "--stage2", STAGE2, "--kernel", KERNEL,
             "--efi", ESP, "--fs", fs_img, "--out", disk, "--size-mb", "512"])
    if r.returncode != 0:
        raise RuntimeError(f"mkdisk failed:\n{r.stdout}{r.stderr}")
    r = run([sys.executable, os.path.join(ROOT, "tests", "net", "fix_layout.py"),
             "--image", disk, "--kernel", KERNEL, "--esp", ESP,
             "--size-mb", "512"])
    if r.returncode != 0:
        raise RuntimeError(f"fix_layout failed:\n{r.stdout}{r.stderr}")
    return disk, fs_img


def extract_fs(image: str, out: str) -> None:
    sys.path.insert(0, HERE)
    from largefile_test import extract_fs as ef  # type: ignore
    ef(image, out)


class Qemu:
    def __init__(self, image: str):
        self.dir = tempfile.mkdtemp(prefix="ferrum-ffs2perf-")
        self.sock = os.path.join(self.dir, "serial.sock")
        self.cmd = [
            "qemu-system-x86_64", "-M", "pc", "-cpu", "max", "-m", "1024",
            "-drive", f"file={image},format=raw,if=ide,index=0",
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
        deadline = time.time() + 30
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

    def send(self, text: str, timeout=600.0):
        self.ser.sendall(text.encode() + b"\n")
        return self.read_until(PROMPT, timeout)

    def shutdown(self):
        try:
            self.ser.sendall(b"shutdown\n")
        except OSError:
            pass
        deadline = time.time() + 30
        while self.proc and self.proc.poll() is None and time.time() < deadline:
            time.sleep(0.1)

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
    return (int(m.group(1)), int(m.group(2))) if m else None


def commit_lines(text: str):
    return [ln for ln in text.splitlines() if ln.startswith("ffs2: commit gen=")]


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--tag", default="run")
    ap.add_argument("--scale", type=int, default=1)
    ap.add_argument("--out", default=None)
    ap.add_argument("--image", default=None, help="reuse a built BIOS disk image")
    ap.add_argument("--rows", default="w1,w2k,w64k,nw1,nw2k,nw64k",
                    help="comma-separated row selection")
    ap.add_argument("--workdir", default=None,
                    help="scratch dir (default: $TEST_TMPDIR or /dev/shm)")
    ap.add_argument("--save-image", default=None,
                    help="copy the generated BIOS disk here for later --image runs")
    ap.add_argument("--keep", action="store_true")
    args = ap.parse_args()

    for path in (BOOT, KERNEL, STAGE1, STAGE2, ESP):
        if not os.path.exists(path):
            print(f"missing {path}; run `make` first")
            return 2

    outdir = args.out or os.path.join(ROOT, "tests", "perf", "results",
                                      f"ffs2-{args.tag}")
    os.makedirs(outdir, exist_ok=True)
    base = args.workdir or os.environ.get("TEST_TMPDIR") or "/dev/shm"
    if not os.path.isdir(base):
        base = "/tmp"
    work = tempfile.mkdtemp(prefix="ferrum-ffs2perf-work-", dir=base)
    rows = []
    notes = []
    failures = []
    transcript = []
    tsc_mhz = 0.0
    seq_deltas = {}
    try:
        if args.image:
            disk = args.image
            fs_img = None
        else:
            linux_bin, native_bin = build_probes(work)
            disk, fs_img = build_image(work, linux_bin, native_bin)
        notes.append(f"disk: {disk}")
        notes.append(f"scratch: {work}")
        if args.save_image:
            shutil.copyfile(disk, args.save_image)
            notes.append(f"saved image: {args.save_image}")

        q = Qemu(disk)
        try:
            q.start()
            boot = strip(q.read_until(PROMPT, 300))
            if not boot:
                raise RuntimeError("boot did not reach the shell prompt")
            m = TSC_RE.search(boot.encode("utf-8", "replace"))
            if m:
                tsc_mhz = int(m.group(1)) * 1000.0 + int(m.group(2))
            notes.append(f"tsc_mhz={tsc_mhz:.3f}")
            if "FerrumFS2 mounted at /disk" not in boot:
                failures.append("boot did not mount FerrumFS2 at /disk")
            if PANIC.search(q.transcript):
                failures.append("panic marker during boot")

            def stats(cmd="ffs2stat /disk"):
                out = strip(q.send(cmd, 120))
                st = parse_stats(out)
                if st is None:
                    failures.append(f"unparsed ffs2stat: {out[-200:]}")
                    return 0, 0
                return st

            g0, s0 = stats()
            notes.append(f"start gen={g0} seq={s0}")

            def bench(abi, row, command, timeout=1800):
                name = f"{abi}/{row}"
                before = stats()[1]
                t0 = time.time()
                out = strip(q.send(command, timeout))
                wall_ms = (time.time() - t0) * 1000.0
                after = stats()[1]
                found = False
                for mrow in ROW_RE.finditer(out):
                    kind = "native" if mrow.group(1) else "linux"
                    n = int(mrow.group(4))
                    found = True
                    rows.append({
                        "abi": kind,
                        "row": mrow.group(2),
                        "bytes": int(mrow.group(3)),
                        "n": n,
                        "total_cyc": int(mrow.group(5)),
                        "per_cyc": int(mrow.group(6)),
                        "commits": after - before,
                        "wall_ms": wall_ms,
                        # Host wall clock includes command dispatch and the
                        # final prompt, so subtract nothing but note it.
                        "wall_ms_per_op": wall_ms / n,
                        "wall_ms_per_commit":
                            wall_ms / (after - before) if after > before else None,
                    })
                if not found:
                    failures.append(f"{name}: no benchmark rows:\n{out[-600:]}")
                seq_deltas[name] = after - before
                clines = commit_lines(out)
                if clines:
                    seq_deltas[f"{name}_commit_lines"] = len(clines)
                    ms = [int(m.group(1)) for m in
                          (re.search(r"ms=(\d+)", ln) for ln in clines)
                          if m]
                    if ms:
                        ms.sort()
                        notes.append(
                            f"{name}: kernel commit lines={len(clines)} "
                            f"ms p50={ms[len(ms)//2]} min={ms[0]} max={ms[-1]}")
                if PANIC.search(q.transcript):
                    failures.append(f"panic marker after {name}")
                transcript.append(f"===== {name} ===== wall_ms={wall_ms:.0f}\n{out}")

            want = [r.strip() for r in args.rows.split(",") if r.strip()]
            for row in ("w1", "w2k", "w64k"):
                if row in want:
                    bench("linux", row,
                          f"linux /disk/bin/ffs2perf /disk/linux-bench.bin {row} "
                          f"{args.scale}")
            for row in ("nw1", "nw2k", "nw64k"):
                if row in want:
                    bench("native", row,
                          f"run /disk/bin/ffs2perf-native {row} {args.scale}")

            g1, s1 = stats()
            notes.append(f"end gen={g1} seq={s1} commits={s1 - s0}")
            q.shutdown()
        finally:
            q.stop()

        # Independent post-run validation of the produced image.
        if not args.image:
            raw = os.path.join(work, "ffs2-after.img")
            extract_fs(disk, raw)
            r = run([FSCK, "--check", "--image", raw])
            text = (r.stdout + r.stderr).strip().splitlines()
            if r.returncode != 0:
                failures.append(f"fsck.ffs2 --check failed:\n{r.stderr[-600:]}")
            else:
                notes.append("host fsck: " + (text[-1] if text else "clean"))

        summary = {"tag": args.tag, "tsc_mhz": tsc_mhz, "rows": rows,
                   "notes": notes, "failures": failures,
                   "seq_deltas": seq_deltas}
        with open(os.path.join(outdir, "summary.json"), "w") as f:
            json.dump(summary, f, indent=2)
        lines = [f"# FFS2 write performance: {args.tag}", ""]
        lines.append("| abi | row | bytes | n | commits | commits/op | "
                     "cycles/op | host ms/op | host ms/commit | MiB/s |")
        lines.append("|---|---|---|---|---|---|---|---|---|---|")
        for r in rows:
            cpo = r["commits"] / r["n"] if r["n"] else 0
            mib = (r["bytes"] * r["n"]) / (1024.0 * 1024.0)
            secs = r["wall_ms"] / 1000.0
            lines.append(
                f"| {r['abi']} | {r['row']} | {r['bytes']} | {r['n']} | "
                f"{r['commits']} | {cpo:.2f} | {r['per_cyc']} | "
                f"{r['wall_ms_per_op']:.1f} | "
                f"{(r['wall_ms_per_commit'] or 0):.1f} | "
                f"{(mib / secs if secs > 0 else 0):.3f} |")
        lines.append("")
        for n in notes:
            lines.append(f"- {n}")
        for fmsg in failures:
            lines.append(f"- FAIL: {fmsg}")
        text = "\n".join(lines) + "\n"
        with open(os.path.join(outdir, "summary.md"), "w") as f:
            f.write(text)
        with open(os.path.join(outdir, "transcript.txt"), "w") as f:
            f.write("\n".join(transcript))
        print(text)
        return 1 if failures else 0
    finally:
        if not args.keep:
            shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
