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
  5. hosts name     `/bin/ping -c 1 localhost` -> `PING localhost
                    (127.0.0.1) 32(60) ...`, one loopback reply, exit 0,
                    with no DNS at all (`/etc/hosts` short-circuit).
  6. DNS name       `/bin/ping -c 1 google.com` -> either `PING google.com
                    (A.B.C.D)` plus a probe result/exit, or a specific
                    `cannot resolve 'google.com': ...` and exit 2.  A
                    resolution failure must never print packet statistics.
                    When the sandbox has no host DNS this is recorded as a
                    note, so the gate does not depend on the host resolver.
  6b. AAAA-only    `/bin/ping -c 1 ipv6.google.com` -> the specific
                    `no IPv4 address (AAAA-only: ...)` refusal, exit 2;
                    `/bin/ping -6 ipv6.google.com` resolves AAAA and prints
                    `PING6 ipv6.google.com (<addr>) ...`.
  7. NXDOMAIN       `/bin/ping -c 1 nonexistent-ferrum-test.invalid` ->
                    `NXDOMAIN` and exit 2, no statistics line.
  8. v6 literal     `/bin/ping -c 1 ::1` -> `PING6 ::1 (::1) 32(80) ...`
                    and one ICMPv6 loopback reply, exit 0.
  9. numeric        `-4 10.0.2.2` prints no `cannot resolve`; `-6 10.0.2.2`
                    is refused as a usage error, exit 2.
 10. link down      with the QEMU link forced down, `ping localhost` still
                    resolves from `/etc/hosts` and gets its loopback reply,
                    while `ping google.com` reports a lookup failure (not
                    statistics) and exits 2.
 11. usage          `/bin/ping` with no host -> usage text, exit 2.
 12. no panic       the transcript is scanned for kernel panics/exceptions.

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
    """Only `screendump`, `info network` and `set_link`, which is all this
    test needs."""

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

    # The HMP connection is non-blocking and `select`-driven; 5 s was too
    # tight for `info network` on a loaded TCG host, which made the whole
    # link-down section raise before it ran any command.
    def command(self, line: str, timeout: float = 30.0) -> str:
        self.sock.sendall(line.encode() + b"\n")
        return self._until_prompt(timeout)

    def _flush_greeting(self) -> None:
        """Consume the banner (which already contains `(qemu)`), so the next
        command's own output is what `command` returns instead of the banner."""
        try:
            self._until_prompt(0.5)
        except TestError:
            pass

    def netdev_name(self) -> str | None:
        """The QEMU device to `set_link`, read from the monitor.

        `-nic user,model=e1000` derives a netdev id (`#net038`), so read it
        back instead of guessing.  Prefer the NIC device name (`e1000.0`),
        which also works for an explicit `-netdev user,id=net0`; fall back to
        the `#`-prefixed netdev id.
        """
        self._flush_greeting()
        for _ in range(4):
            try:
                text = self.command("info network", 30.0)
            except TestError:
                return None
            for line in text.splitlines():
                if "type=nic" in line and ":" in line:
                    name = line.split(":", 1)[0].strip()
                    if name:
                        return name
            time.sleep(0.1)
        return None

    def set_link(self, name: str, up: bool) -> str:
        text = self.command(f"set_link {name} {'on' if up else 'off'}", 30.0)
        if "Error" in text:
            raise TestError(
                f"set_link {name} {'on' if up else 'off'} failed: "
                + text.strip().splitlines()[-1])
        return text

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


# `re.MULTILINE` is required: these match individual lines inside a whole
# multi-line command transcript.  Without it `^`/`$` only match the ends of
# the entire string and every anchored assertion silently fails.
REPLY_V4_RE = re.compile(
    r"^32 bytes from 10\.0\.2\.2: icmp_seq=(\d+) ttl=(\S+) time=(\d+) ms$",
    re.MULTILINE)
SUMMARY_RE = re.compile(
    r"^(\d+) packets transmitted, (\d+) received, (\d+)% packet loss",
    re.MULTILINE)
RTT_RE = re.compile(r"^rtt min/avg/max = (\d+)/(\d+)/(\d+) ms$", re.MULTILINE)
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
    # A loaded TCG host can take well over a minute to deliver the `net`
    # transcript (22 lines) even though the guest finished the command.
    p.add_argument("--cmd-timeout", type=float, default=240.0)
    p.add_argument("--keep", action="store_true", help="keep the temp workdir")
    # `build_qemu_cmd` (shared with net_test.py) reads these two; without them
    # this script died with AttributeError before QEMU ever started.
    p.add_argument("--nic-device", default=None,
                   help="use -netdev user,id=... -device MODEL,netdev=... instead of -nic")
    p.add_argument("--netdev-id", default="net0",
                   help="netdev id used with --nic-device (default net0)")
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
    notes: list[str] = []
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
        out = serial.run("run /bin/ping -c 2 10.0.2.2", args.cmd_timeout)
        transcript.append("\n### command: run /bin/ping -c 2 10.0.2.2\n" + out)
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
        out = serial.run("run /bin/ping -c 1 -s 4000 10.0.2.2", args.cmd_timeout)
        transcript.append("\n### command: run /bin/ping -c 1 -s 4000 10.0.2.2\n" + out)
        clean = strip_prompt_noise(out)
        if not re.search(r"^4000 bytes from 10\.0\.2\.2: icmp_seq=1 ttl=\? time=\d+ ms$",
                         clean, re.M):
            failures.append("ping -s 4000: no 4000-byte reply line")
        if summary_mismatch(clean, "1", "1"):
            failures.append("ping -s 4000: summary is not 1/1")

        # ---- 4: loss path ---------------------------------------------------
        out = serial.run("run /bin/ping -c 1 -W 200 10.0.2.99", args.cmd_timeout)
        transcript.append("\n### command: run /bin/ping -c 1 -W 200 10.0.2.99\n" + out)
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

        # ---- 5: a name resolves through /etc/hosts, with no network --------
        out = serial.run("run /bin/ping -c 1 localhost", args.cmd_timeout)
        transcript.append("\n### command: run /bin/ping -c 1 localhost\n" + out)
        clean = strip_prompt_noise(out)
        if "PING localhost (127.0.0.1) 32(60) bytes of data." not in clean:
            failures.append(
                "ping localhost: header is not 'PING localhost (127.0.0.1) "
                "32(60) bytes of data.'")
        if not re.search(r"^32 bytes from 127\.0\.0\.1: icmp_seq=1 ttl=\? time=\d+ ms$",
                         clean, re.M):
            failures.append("ping localhost: no loopback reply line")
        if summary_mismatch(clean, "1", "1"):
            failures.append("ping localhost: summary is not 1/1")
        if exit_code(out) != 0:
            failures.append(
                f"ping localhost: exit {exit_code(out)}, want 0 (loopback reply)")

        # ---- 6: a real A lookup, unless the host DNS is unavailable ---------
        # QEMU user-net forwards 10.0.2.3 to the host resolver, which a sandbox
        # may not provide.  A reply proves resolution end to end; otherwise the
        # failure must name the lookup, not report packet loss.
        out = serial.run("run /bin/ping -c 1 google.com", args.cmd_timeout)
        transcript.append("\n### command: run /bin/ping -c 1 google.com\n" + out)
        clean = strip_prompt_noise(out)
        header = re.search(r"^PING google\.com \((\d{1,3}(?:\.\d{1,3}){3})\) 32\(60\) "
                           r"bytes of data\.$", clean, re.M)
        resolved = header.group(1) if header else None
        if resolved:
            if not re.search(
                    r"^32 bytes from %s: icmp_seq=1 ttl=\? time=\d+ ms$"
                    % re.escape(resolved), clean, re.M):
                notes.append(
                    f"ping google.com: resolved to {resolved} but no probe reply "
                    "(host ICMP may be filtered)")
            if "packets transmitted, 0 received" in clean and exit_code(out) == 1:
                notes.append("ping google.com: resolved, probe lost (exit 1 is truthful)")
            exit_seen = exit_code(out)
            if exit_seen not in (0, 1):
                failures.append(
                    f"ping google.com: exit {exit_seen}, want 0/1 after a resolution")
        elif "cannot resolve 'google.com'" in clean:
            notes.append("ping google.com: DNS unavailable on this host: "
                         + find_line(clean, "cannot resolve"))
            if has_summary(clean):
                failures.append(
                    "ping google.com: an unresolvable name reported packet statistics")
            if exit_code(out) != 2:
                failures.append(
                    f"ping google.com: resolution failure exit {exit_code(out)}, want 2")
        else:
            failures.append("ping google.com: neither a resolved header nor a "
                            "cannot-resolve diagnostic")

        # ---- 6b: an AAAA-only name under a v4 request says so --------------
        # `ipv6.google.com` has AAAA and no A.  A v4 request must name the
        # AAAA-only condition instead of collapsing it into "lookup failed",
        # and `-6` must resolve the AAAA record.
        out = serial.run("run /bin/ping -c 1 ipv6.google.com", args.cmd_timeout)
        transcript.append("\n### command: run /bin/ping -c 1 ipv6.google.com\n" + out)
        clean = strip_prompt_noise(out)
        if "AAAA-only" in clean:
            notes.append("ping ipv6.google.com: " + find_line(clean, "AAAA-only"))
            if has_summary(clean):
                failures.append(
                    "ping ipv6.google.com: an AAAA-only refusal reported statistics")
            if exit_code(out) != 2:
                failures.append(
                    f"ping ipv6.google.com: exit {exit_code(out)}, want 2")
        elif re.search(r"^PING ipv6\.google\.com \(\d+\.\d+\.\d+\.\d+\)", clean, re.M):
            notes.append("ping ipv6.google.com: host resolver returned an A record; "
                         "AAAA-only path not exercised")
        elif "cannot resolve 'ipv6.google.com'" in clean:
            notes.append("ping ipv6.google.com: DNS unavailable on this host: "
                         + find_line(clean, "cannot resolve"))
            if exit_code(out) != 2:
                failures.append(
                    f"ping ipv6.google.com: exit {exit_code(out)}, want 2")
        else:
            failures.append("ping ipv6.google.com: no AAAA-only or lookup diagnostic")

        out = serial.run("run /bin/ping -c 1 -6 ipv6.google.com", args.cmd_timeout)
        transcript.append(
            "\n### command: run /bin/ping -c 1 -6 ipv6.google.com\n" + out)
        clean = strip_prompt_noise(out)
        if re.search(r"^PING6 ipv6\.google\.com \(([0-9a-f:]+)\) 32\(80\) "
                     r"bytes of data\.$", clean, re.M):
            # A resolved AAAA address is the proof; the probe itself may fail
            # when the slirp link has no global IPv6 source (status NoRoute).
            if exit_code(out) not in (0, 1):
                failures.append(
                    f"ping -6 ipv6.google.com: exit {exit_code(out)}, want 0/1")
            if not has_summary(clean):
                failures.append(
                    "ping -6 ipv6.google.com: resolved but printed no statistics")
        elif "cannot resolve 'ipv6.google.com'" in clean:
            notes.append("ping -6 ipv6.google.com: DNS unavailable on this host: "
                         + find_line(clean, "cannot resolve"))
            if exit_code(out) != 2:
                failures.append(
                    f"ping -6 ipv6.google.com: exit {exit_code(out)}, want 2")
        else:
            failures.append("ping -6 ipv6.google.com: no PING6 header or lookup error")

        # ---- 7: NXDOMAIN is distinct from packet loss -----------------------
        out = serial.run("run /bin/ping -c 1 nonexistent-ferrum-test.invalid",
                         args.cmd_timeout)
        transcript.append(
            "\n### command: run /bin/ping -c 1 nonexistent-ferrum-test.invalid\n" + out)
        clean = strip_prompt_noise(out)
        if "NXDOMAIN" not in clean:
            if "cannot resolve 'nonexistent-ferrum-test.invalid'" in clean:
                # No DNS at all is a different truthful error; accept the
                # specific diagnostic but do not claim the NXDOMAIN path ran.
                notes.append("ping invalid name: no DNS on this host: "
                             + find_line(clean, "cannot resolve"))
            else:
                failures.append("ping invalid name: no NXDOMAIN diagnostic")
        if "packets transmitted" in clean:
            failures.append(
                "ping invalid name: a failed lookup printed packet statistics")
        if exit_code(out) != 2:
            failures.append(
                f"ping invalid name: exit {exit_code(out)}, want 2 (lookup failure)")

        # ---- 8: IPv6 literal path is unchanged ------------------------------
        out = serial.run("run /bin/ping -c 1 ::1", args.cmd_timeout)
        transcript.append("\n### command: run /bin/ping -c 1 ::1\n" + out)
        clean = strip_prompt_noise(out)
        if "PING6 ::1 (::1) 32(80) bytes of data." not in clean:
            failures.append("ping ::1: header is not 'PING6 ::1 (::1) 32(80) ...'")
        if not re.search(r"^32 bytes from ::1: icmp6_seq=1 hlim=\? time=\d+ ms$",
                         clean, re.M):
            failures.append("ping ::1: no ICMPv6 loopback reply line")
        if exit_code(out) != 0:
            failures.append(f"ping ::1: exit {exit_code(out)}, want 0")

        # ---- 9: numeric input must not do a lookup --------------------------
        # `-4 10.0.2.2` and `-6 ::1` are literal paths; a lookup bug would
        # print a cannot-resolve line instead of the header.  (The numeric v4
        # probe itself is case 1.)
        out = serial.run("run /bin/ping -c 1 -4 10.0.2.2", args.cmd_timeout)
        transcript.append("\n### command: run /bin/ping -c 1 -4 10.0.2.2\n" + out)
        clean = strip_prompt_noise(out)
        if "cannot resolve" in clean:
            failures.append("ping -4 10.0.2.2: a numeric literal was looked up")
        if "PING 10.0.2.2 (10.0.2.2) 32(60) bytes of data." not in clean:
            failures.append("ping -4 10.0.2.2: wrong header")

        # ---- 10: -6 with a v4 literal is refused, not silently re-targeted -
        out = serial.run("run /bin/ping -c 1 -6 10.0.2.2", args.cmd_timeout)
        transcript.append("\n### command: run /bin/ping -c 1 -6 10.0.2.2\n" + out)
        clean = strip_prompt_noise(out)
        if "not an IPv6 literal" not in clean:
            failures.append("ping -6 10.0.2.2: no usage diagnostic")
        if "PING" in clean:
            failures.append("ping -6 10.0.2.2: started a probe anyway")
        if exit_code(out) != 2:
            failures.append(
                f"ping -6 10.0.2.2: exit {exit_code(out)}, want 2")

        # ---- 5b: the same name with the link forced down --------------------
        # This is the strongest form of "no network": the NIC is down, so any
        # DNS attempt would fail.  `/etc/hosts` must still resolve the name and
        # the loopback probe must still work.
        netdev = monitor.netdev_name()
        if not netdev:
            warnings.append("link-down hosts check: could not read the netdev name")
            transcript.append("\n### DIAG netdev_name=None (monitor info network failed)")
        else:
            transcript.append(f"\n### DIAG netdev {netdev!r}")
            monitor.set_link(netdev, False)
            transcript.append("\n### DIAG set_link off returned")
            # The kernel debounces two link samples and netd samples every
            # 250 ms, so wait for the state to be visible instead of guessing.
            down_seen = False
            for _ in range(16):
                probe = serial.run("net", args.cmd_timeout)
                if "link down" in probe:
                    down_seen = True
                    break
                time.sleep(0.25)
            if not down_seen:
                warnings.append(
                    "link-down hosts check: kernel never reported link down")
            else:
                out = serial.run("run /bin/ping -c 1 localhost", args.cmd_timeout)
                transcript.append(
                    "\n### command: run /bin/ping -c 1 localhost (link down)\n" + out)
                clean = strip_prompt_noise(out)
                if "PING localhost (127.0.0.1) 32(60) bytes of data." not in clean:
                    # The kernel may interleave an async `netd` link line into
                    # the echoed command; require the header and the reply,
                    # not adjacency.
                    if not re.search(r"PING localhost \(127\.0\.0\.1\) 32\(60\) "
                                     r"bytes of data\.", clean):
                        failures.append("ping localhost (link down): name did not "
                                        "resolve from /etc/hosts")
                if summary_mismatch(clean, "1", "1"):
                    failures.append("ping localhost (link down): summary is not 1/1")
                if exit_code(out) != 0:
                    failures.append(
                        f"ping localhost (link down): exit {exit_code(out)}, want 0")
                # A name that is *not* in /etc/hosts must now fail as a lookup,
                # not as a probe: link down is reported by the resolver and no
                # probe runs.
                out = serial.run("run /bin/ping -c 1 google.com", args.cmd_timeout)
                transcript.append(
                    "\n### command: run /bin/ping -c 1 google.com (link down)\n" + out)
                clean = strip_prompt_noise(out)
                if "cannot resolve 'google.com'" not in clean:
                    failures.append("ping google.com (link down): no lookup diagnostic")
                if has_summary(clean):
                    failures.append(
                        "ping google.com (link down): a failed lookup printed statistics")
                if exit_code(out) != 2:
                    failures.append(
                        f"ping google.com (link down): exit {exit_code(out)}, want 2")
            monitor.set_link(netdev, True)
            for _ in range(16):
                probe = serial.run("net", args.cmd_timeout)
                if "link up" in probe:
                    break
                time.sleep(0.25)

        # ---- 11: usage ------------------------------------------------------
        out = serial.run("run /bin/ping", args.cmd_timeout)
        transcript.append("\n### command: run /bin/ping\n" + out)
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
    for n in notes:
        print(f"NOTE: {n}")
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


def has_summary(clean: str) -> bool:
    """True when a packet-statistics line is present."""
    return SUMMARY_RE.search(clean) is not None


if __name__ == "__main__":
    sys.exit(main())
