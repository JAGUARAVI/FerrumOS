#!/usr/bin/env python3
"""SMP bring-up and multi-core scheduler test for FerrumOS.

This is intentionally independent of tools/test_qemu.py, which hard-codes
`-smp 1`.  It boots the same disk image with an arbitrary `-smp N`, checks the
MADT/AP online log, then verifies the boot-time SMP stress task's per-CPU
task-tick deltas and the 2-second timer heartbeat lines.

Usage:
    python3 tests/smp/smp_test.py --image build/ferrum-bios.img --smp 4
    python3 tests/smp/smp_test.py --image build/ferrum-uefi.img --mode uefi --smp 4

Exit status 0 only when every check passes.  The full serial transcript is
saved to --log (or a temporary file) for evidence.
"""

import argparse
import os
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import time

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
OVMF_CODE = "/usr/share/edk2/x64/OVMF_CODE.4m.fd"
OVMF_VARS = "/usr/share/edk2/x64/OVMF_VARS.4m.fd"
PROMPT = rb"ferrum.{0,80}# "


class Qemu:
    def __init__(self, args):
        self.args = args
        self.dir = tempfile.mkdtemp(prefix="ferrum-smp-")
        self.sock_path = os.path.join(self.dir, "serial.sock")
        self.proc = None
        self.serial = None
        self.buf = b""

    def start(self):
        cmd = [
            self.args.qemu, "-M", "q35", "-cpu", "max", "-m", str(self.args.memory),
            "-smp", str(self.args.smp), "-display", "none", "-no-reboot",
            "-serial", f"unix:{self.sock_path},server=on,wait=on",
            "-nic", "none",
        ]
        if self.args.mode == "uefi":
            for p in (OVMF_CODE, OVMF_VARS):
                if not os.path.exists(p):
                    raise RuntimeError(f"missing OVMF file: {p}")
            vars_copy = os.path.join(self.dir, "OVMF_VARS.fd")
            shutil.copyfile(OVMF_VARS, vars_copy)
            cmd += [
                "-drive", f"if=pflash,format=raw,readonly=on,file={OVMF_CODE}",
                "-drive", f"if=pflash,format=raw,file={vars_copy}",
            ]
        cmd += ["-drive", f"file={self.args.image},format=raw,if=ide"]
        self.log("$ " + " ".join(cmd))
        self.proc = subprocess.Popen(
            cmd, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL, start_new_session=True)
        deadline = time.time() + 20
        while time.time() < deadline:
            try:
                s = socket.socket(socket.AF_UNIX)
                s.connect(self.sock_path)
                s.settimeout(0.1)
                self.serial = s
                return
            except OSError:
                time.sleep(0.05)
        raise RuntimeError("QEMU serial socket did not appear")

    def log(self, line: str):
        print(line, flush=True)

    def read(self):
        try:
            d = self.serial.recv(65536)
            if d:
                self.buf += d
        except (socket.timeout, BlockingIOError):
            pass
        except OSError:
            pass

    def wait(self, pattern: bytes, timeout: float):
        rx = re.compile(pattern)
        end = time.time() + timeout
        while time.time() < end:
            self.read()
            if rx.search(self.buf):
                return True
            time.sleep(0.05)
        return False

    def wait_count(self, pattern: bytes, minimum: int, timeout: float):
        rx = re.compile(pattern)
        end = time.time() + timeout
        while time.time() < end:
            self.read()
            if len(rx.findall(self.buf)) >= minimum:
                return True
            time.sleep(0.05)
        return False

    def pump(self, seconds: float):
        end = time.time() + seconds
        while time.time() < end:
            self.read()
            time.sleep(0.05)

    def send(self, text: str):
        self.log(f"> {text}")
        self.serial.sendall(text.encode() + b"\n")

    def transcript(self) -> str:
        return self.buf.decode(errors="replace")

    def stop(self):
        try:
            if self.proc and self.proc.poll() is None:
                self.proc.terminate()
                try:
                    self.proc.wait(3)
                except subprocess.TimeoutExpired:
                    self.proc.kill()
        finally:
            shutil.rmtree(self.dir, ignore_errors=True)


def check(cond, what, failures):
    if cond:
        print(f"  PASS {what}", flush=True)
    else:
        print(f"  FAIL {what}", flush=True)
        failures.append(what)


def parse_stats(text):
    """Return {cpu: (ticks, task_ticks, switches, last_pid)}."""
    out = {}
    for m in re.finditer(
            r"cpu(\d+) a\d+ t(\d+) w(\d+) s(\d+) p(\d+)", text):
        cpu = int(m.group(1))
        out[cpu] = tuple(int(m.group(i)) for i in range(2, 6))
    return out


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--image", required=True)
    ap.add_argument("--mode", choices=("bios", "uefi"), default="bios")
    ap.add_argument("--smp", type=int, default=4)
    ap.add_argument("--memory", type=int, default=1024)
    ap.add_argument("--qemu", default="qemu-system-x86_64")
    ap.add_argument("--log", default=None)
    ap.add_argument("--boot-timeout", type=float, default=180.0)
    args = ap.parse_args()

    if not os.path.exists(args.image):
        print(f"missing image: {args.image}; run make all", file=sys.stderr)
        return 2
    if args.smp < 1:
        print("--smp must be >= 1", file=sys.stderr)
        return 2

    q = Qemu(args)
    failures = []
    try:
        q.start()
        if not q.wait(PROMPT, args.boot_timeout):
            print("boot did not reach the shell prompt", file=sys.stderr)
            failures.append("boot prompt")
        # A33c prints the scheduler/PCID line just after the prompt on some
        # boots; wait for it rather than snapshotting the transcript too early.
        q.wait(rb"scheduler: O\(1\) global bitmap queues,", 5.0)
        q.pump(0.2)
        text = q.transcript()

        check(re.search(rf"smp: {args.smp} CPUs, BSP id \d+", text) is not None,
              f"MADT reports {args.smp} CPUs", failures)
        check(f"scheduler: O(1) global bitmap queues, {args.smp} CPU(s) online"
              in text,
              f"scheduler reports {args.smp} online CPUs", failures)

        if args.smp > 1:
            for cpu in range(1, args.smp):
                # APIC IDs are 0..N-1 on QEMU's pc/q35 machine.
                check(f"smp: cpu {cpu} apic {cpu} online" in text,
                      f"AP {cpu} online log", failures)

            # The kernel runs a boot-time SMP stress task: one CPU-bound
            # worker per online CPU.  It prints per-CPU task-tick deltas.
            if not q.wait(rb"smp: stress ", 30.0):
                failures.append("SMP stress line")
            q.pump(1.0)
            text = q.transcript()
            m = re.search(
                r"smp: stress (\d+) workers, \d+ ms, (\d+) yields, task_ticks"
                r"((?: \d+)+)", text)
            if not m:
                failures.append("SMP stress result")
                active_cpus = 0
                active_aps = 0
            else:
                workers = int(m.group(1))
                yields = int(m.group(2))
                deltas = [int(x) for x in m.group(3).split()]
                active_cpus = sum(1 for d in deltas if d > 0)
                active_aps = sum(1 for d in deltas[1:] if d > 0)
                print(f"  stress: {workers} workers, {yields} yields, "
                      f"task_ticks {deltas}", flush=True)
                check(workers >= args.smp,
                      f"{workers} stress workers created", failures)
                check(yields > 100,
                      f"stress workers made progress ({yields} yields)",
                      failures)
                check(active_cpus >= 2,
                      f"{active_cpus} CPU(s) executed stress workers", failures)
                check(active_aps >= 1,
                      f"{active_aps} AP(s) executed stress workers", failures)

            # Verify timer heartbeats on every online CPU as well.
            q.wait(rb"smp: t=", 10.0)
            q.pump(2.2)
            stats = parse_stats(q.transcript())
            check(len(stats) >= args.smp,
                  f"timer stats for {len(stats)}/{args.smp} CPUs", failures)
            for cpu in range(0, args.smp):
                st = stats.get(cpu)
                if st is not None:
                    ticks, task_ticks, switches, _ = st
                    print(f"  cpu{cpu}: ticks={ticks} task_ticks={task_ticks} "
                          f"switches={switches}", flush=True)

            q.send("ps")
            check(q.wait(PROMPT, 60.0), "ps returns to the prompt", failures)
        else:
            q.send("uname")
            check(q.wait(PROMPT, 60.0), "uname returns to the prompt", failures)

        text = q.transcript()
        for bad in ("KERNEL PANIC", "KERNEL EXCEPTION", "#UD invalid opcode",
                    "#GP general protection", "sched lock stall"):
            check(bad not in text, f"no '{bad}' in the transcript", failures)

        q.send("shutdown")
        time.sleep(1.0)
        if args.log:
            with open(args.log, "w", errors="replace") as f:
                f.write(q.transcript())
            q.log(f"serial transcript: {args.log}")
        return 1 if failures else 0
    finally:
        q.stop()


if __name__ == "__main__":
    sys.exit(main())
