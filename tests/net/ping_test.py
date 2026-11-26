#!/usr/bin/env python3
"""FerrumOS /bin/ping ring-3 regression (QEMU TCG, e1000, serial socket).

Boots a copy of the disk image, connects to the serial console, and drives
real SYS_PING probes through the ring-3 `/bin/ping` binary.  The bare word
`ping` is the kernel monitor builtin and is NOT what this test exercises.

What is asserted (all strict, none "output looked right"):

  1. liveness       `/bin/ping -c 2 10.0.2.2` -> both icmp_seq lines, a
                    statistics line reporting 2/2, a whole-millisecond
                    `rtt min/avg/max` line, exit 0.
  2. no fabrication  the reply line must carry `ttl=?`.  A `ttl=64` (the
                    kernel monitor's hardcoded literal) fails the test.
  3. size           `/bin/ping -c 1 -s 4000 10.0.2.2` -> a 4000-byte reply,
                    proving the probe rides the IPv4 fragmentation path.
  4. loss path      `/bin/ping -c 1 -W 200 10.0.2.99` -> 0 received,
                    100% loss, exit 1.
  5. no resolver    `/bin/ping localhost` -> the explicit "no userland
                    resolver" diagnostic, exit 2.  A silent failure or a
                    guessed address fails the test.
  6. usage          `/bin/ping` with no host -> usage text, exit 2.
  7. no panic       the transcript is scanned for kernel panics/exceptions.

Usage:
    python3 tests/net/ping_test.py --image build/ferrum-bios.img --mode bios

Results: build/ping-<mode>.log, build/ping-<mode>.ppm,
build/ping-<mode>.qemu.log.
"""

from __future__ import annotations

import argparse
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

# Reuse the harness pieces net_test.py already proves; do not fork the QEMU
# command line, the serial protocol or the prompt regex.
from net_test import (  # noqa: E402
    PANIC_RE,
    QEMU,
    Serial,
    TestError,
    build_qemu_cmd,
    check_ppm,
    connect_unix,
    find_line,
    strip_ansi,
)

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
PROMPT = r"(?m)^ferrum:.*[#$>] ?$"


class MonitorLite:
    """Only `screendump`/`quit`, which is all this test needs."""

    def __init__(self, sock):
        self.sock = sock
        self.buf = b""

    def _until_prompt(self, timeout: float) -> str:
        import select

        deadline = time.monotonic() + timeout
        while b"(qemu)" not in self.buf:
            if time.monotonic() >= deadline:
                raise TestError("monitor timeout")
            r, _, _ = select.select([self.sock], [], [], 0.2)
            if not r:
                continue
            data = self.sock.recv(65536)
            if not data:
                raise TestError("monitor closed")
            self.buf += data
        text = self.buf.decode("utf-8", "replace")
        idx = text.rindex("(qemu)")
        self.buf = text[idx + len("(qemu)"):].encode()
        return text

    def command(self, line: str, timeout: float = 20.0) -> str:
        self.sock.sendall(line.encode() + b"\n")
        return self._until_prompt(timeout)

    def screendump(self, path: str) -> None:
        try:
            self._until_prompt(2.0)
        except TestError:
            pass
        self.command(f"screendump {os.path.abspath(path)}", 30.0)
        deadline = time.monotonic() + 10.0
        while time.monotonic() < deadline:
            if os.path.exists(path) and os.path.getsize(path) > 16:
                time.sleep(0.2)
                return
            time.sleep(0.05)
        raise TestError("screendump did not produce a file")

    def quit(self) -> None:
        try:
            self.sock.sendall(b"quit\n")
        except OSError:
            pass


REPLY_V4_RE = re.compile(
    r"^32 bytes from 10\.0\.2\.2: icmp_seq=(\d+) ttl=(\S+) time=(\d+) ms$")
SUMMARY_RE = re.compile(r"^(\d+) packets transmitted, (\d+) received, (\d+)% packet loss")
RTT_RE = re.compile(r"^rtt min/avg/max = (\d+)/(\d+)/(\d+) ms$")
EXIT_RE = re.compile(r"run: pid \d+ exited \((\d+)\)")


def strip_prompt_noise(out: str) -> str:
    """Drop the echoed command line and the editor's control bytes."""
    return strip_ansi(out.encode()).strip("\r\n ")


def exit_code(out: str) -> int | None:
    """The shell reports a child's status as `run: pid N exited (C)`."""
    m = EXIT_RE.search(out)
    return int(m.group(1)) if m else None


def main(argv=None) -> int:
    p = argparse.ArgumentParser(
        description=__doc__,
        formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--image", default=os.path.join(ROOT, "build", "ferrum-bios.img"))
    p.add_argument("--mode", choices=("bios", "uefi"), default="bios")
    p.add_argument("--log", default=None)
    p.add_argument("--screenshot", default=None)
    p.add_argument("--boot-timeout", type=float, default=300.0)
    p.add_argument("--cmd-timeout", type=float, default=90.0)
    p.add_argument("--keep", action="store_true", help="keep the temp workdir")
    args = p.parse_args(argv)

    mode = args.mode
    log_path = args.log or os.path.join(ROOT, "build", f"ping-{mode}.log")
    shot_path = args.screenshot or os.path.join(ROOT, "build", f"ping-{mode}.ppm")
    qemu_log_path = os.path.join(ROOT, "build", f"ping-{mode}.qemu.log")
    for path in (log_path, shot_path, qemu_log_path):
        os.makedirs(os.path.dirname(os.path.abspath(path)) or ".", exist_ok=True)
    if not os.path.exists(args.image):
        print(f"ping_test: image not found: {args.image}", file=sys.stderr)
        return 2

    workdir = tempfile.mkdtemp(prefix=f"ferrum-ping-{mode}-")
    image = os.path.join(workdir, os.path.basename(args.image))
    shutil.copyfile(args.image, image)
    serial_path = os.path.join(workdir, "serial.sock")
    monitor_path = os.path.join(workdir, "monitor.sock")
    ovmf_vars = os.path.join(workdir, "OVMF_VARS.4m.fd")

    transcript: list[str] = []
    failures: list[str] = []
    warnings: list[str] = []
    proc = serial = monitor = None
    qemu_fh = None
    try:
        cmd = build_qemu_cmd(args, image, serial_path, monitor_path, ovmf_vars)
        qemu_fh = open(qemu_log_path, "wb")
        proc = subprocess.Popen(cmd, stdout=qemu_fh, stderr=subprocess.STDOUT,
                                 start_new_session=True)
        serial = Serial(connect_unix(serial_path, args.boot_timeout))
        m, text = serial.wait_for(PROMPT, args.boot_timeout)
        if m is None:
            raise TestError("boot did not reach the shell prompt")
        transcript.append("### boot\n" + text[:2000])
        monitor = MonitorLite(connect_unix(monitor_path, 15.0))

        # ---- 1/2: liveness and no fabricated ttl ----------------------------
        out = serial.run("/bin/ping -c 2 10.0.2.2", args.cmd_timeout)
        transcript.append("\n### command: /bin/ping -c 2 10.0.2.2\n" + out)
        clean = strip_prompt_noise(out)
        if "32(60) bytes of data." not in clean:
            failures.append("ping: PING header line missing or wrong size format")
        replies = REPLY_V4_RE.findall(clean)
        for want in ("1", "2"):
            if not any(r[0] == want for r in replies):
                failures.append(f"ping: no reply line for icmp_seq={want}")
        for seq, ttl, ms in replies:
            if ttl != "?":
                failures.append(
                    f"ping: icmp_seq={seq} printed ttl={ttl}, expected '?' "
                    "(the stack does not measure it)")
            if not ms.isdigit():
                failures.append(f"ping: icmp_seq={seq} RTT {ms!r} is not whole ms")
        s = SUMMARY_RE.search(clean)
        if not s:
            failures.append("ping: statistics line missing")
        elif (s.group(1), s.group(2), s.group(3)) != ("2", "2", "0"):
            failures.append(
                f"ping: summary is {s.group(1)}/{s.group(2)} {s.group(3)}% loss, want 2/2 0%")
        r = RTT_RE.search(clean)
        if not r:
            failures.append("ping: rtt min/avg/max line missing")
        else:
            lo, avg, hi = (int(v) for v in r.groups())
            if not (lo <= avg <= hi):
                failures.append(f"ping: rtt {lo}/{avg}/{hi} is not ordered")
            transcript.append(f"  evidence: {r.group(0)}")
        code = exit_code(out)
        if code != 0:
            failures.append(f"ping: exit status {code}, want 0 (at least one reply)")

        # ---- 3: large payload rides the fragmentation path -------------------
        out = serial.run("/bin/ping -c 1 -s 4000 10.0.2.2", args.cmd_timeout)
        transcript.append("\n### command: /bin/ping -c 1 -s 4000 10.0.2.2\n" + out)
        clean = strip_prompt_noise(out)
        if not re.search(r"^4000 bytes from 10\.0\.2\.2: icmp_seq=1 ttl=\? time=\d+ ms$",
                         clean, re.M):
            failures.append("ping -s 4000: no 4000-byte reply line")
        if summary_mismatch(clean, "1", "1"):
            failures.append("ping -s 4000: summary is not 1/1")

        # ---- 4: loss path ---------------------------------------------------
        out = serial.run("/bin/ping -c 1 -W 200 10.0.2.99", args.cmd_timeout)
        transcript.append("\n### command: /bin/ping -c 1 -W 200 10.0.2.99\n" + out)
        clean = strip_prompt_noise(out)
        s = SUMMARY_RE.search(clean)
        if not s or (s.group(1), s.group(2), s.group(3)) != ("1", "0", "100"):
            failures.append(
                "ping: loss path did not report 1 sent / 0 received / 100% loss")
        if "rtt min/avg/max" in clean:
            failures.append("ping: loss path printed an RTT line with no reply")
        if exit_code(out) != 1:
            failures.append(
                f"ping: loss path exit {exit_code(out)}, want 1 (no reply)")

        # ---- 5: no resolver -------------------------------------------------
        out = serial.run("/bin/ping localhost", args.cmd_timeout)
        transcript.append("\n### command: /bin/ping localhost\n" + out)
        clean = strip_prompt_noise(out)
        if "no userland resolver" not in clean:
            failures.append("ping: hostname did not produce the no-resolver diagnostic")
        if "PING " in clean:
            failures.append("ping: hostname still started a probe (must not resolve)")
        if exit_code(out) != 2:
            failures.append(
                f"ping: hostname exit {exit_code(out)}, want 2 (usage/other)")

        # ---- 6: usage -------------------------------------------------------
        out = serial.run("/bin/ping", args.cmd_timeout)
        transcript.append("\n### command: /bin/ping\n" + out)
        clean = strip_prompt_noise(out)
        if "usage: ping [-c count]" not in clean:
            failures.append("ping: bare invocation did not print usage")
        if exit_code(out) != 2:
            failures.append(
                f"ping: bare invocation exit {exit_code(out)}, want 2")

        # ---- screenshot -----------------------------------------------------
        try:
            monitor.screendump(shot_path)
            w, h = check_ppm(shot_path)
            transcript.append(f"\n### screenshot: {shot_path} ({w}x{h})")
        except TestError as exc:
            warnings.append(f"screenshot: {exc}")

        try:
            serial.send("shutdown")
        except OSError:
            pass
        deadline = time.monotonic() + 5.0
        while time.monotonic() < deadline and proc.poll() is None:
            time.sleep(0.1)
        if proc.poll() is None:
            monitor.quit()
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()
    except (TestError, OSError, subprocess.SubprocessError) as exc:
        failures.append(str(exc))
    finally:
        if monitor is not None:
            try:
                monitor.quit()
            except OSError:
                pass
        if proc is not None and proc.poll() is None:
            proc.kill()
        if serial is not None:
            try:
                serial.sock.close()
            except OSError:
                pass
        if qemu_fh is not None:
            qemu_fh.close()
        if args.keep:
            print(f"ping_test: kept workdir {workdir}")
        else:
            shutil.rmtree(workdir, ignore_errors=True)

    full = "\n".join(transcript)
    if PANIC_RE.search(full):
        failures.append("kernel panic/exception in the transcript")
    with open(log_path, "w", encoding="utf-8") as fh:
        fh.write(full + "\n")

    print("=== SYS_PING / /bin/ping ===")
    print(f"mode: {mode}  image: {args.image}")
    for w in warnings:
        print(f"WARN: {w}")
    for f in failures:
        print(f"FAIL: {f}")
    if failures:
        print(f"RESULT: FAIL ({len(failures)} failure(s)); transcript {log_path}")
        return 1
    print("RESULT: PASS")
    return 0


def summary_mismatch(clean: str, sent: str, received: str) -> bool:
    """True when the statistics line is absent or does not match."""
    s = SUMMARY_RE.search(clean)
    return not s or (s.group(1), s.group(2)) != (sent, received)


if __name__ == "__main__":
    sys.exit(main())
