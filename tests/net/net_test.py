#!/usr/bin/env python3
"""FerrumOS end-to-end network test (QEMU TCG, e1000, serial socket).

Boots a copy of the disk image with `-nic user,model=$FERRUM_NIC_MODEL`
(default e1000; set e1000e for the 82574L path), connects to the
serial console, and drives the shell:

    net
    dhcp
    ping 10.0.2.2
    http http://10.0.2.2:<port>/
    resolve example.com

A temporary Python HTTP server serves a page containing FERUM-NET-OK; the test
asserts three ICMP replies, the HTTP body, and the netinfo/static addressing.
If DNS is unavailable on the host, the resolve step records the guest's exact
error as a warning instead of failing (QEMU forwards 10.0.2.3 to the host
resolver, which a sandbox may not provide).

Everything is logged under build/:
    build/net-<mode>.log             full serial transcript
    build/net-<mode>.ppm             QEMU screendump
    build/net-http-server.log        host HTTP server log
    build/net-<mode>.qemu.log        QEMU stderr

Usage:
    python3 tests/net/net_test.py --image build/ferrum-bios.img --mode bios
"""

from __future__ import annotations

import argparse
import os
import re
import select
import shutil
import socket
import subprocess
import sys
import tempfile
import time

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
QEMU = os.environ.get("QEMU", "qemu-system-x86_64")
OVMF_CODE = "/usr/share/edk2/x64/OVMF_CODE.4m.fd"
OVMF_VARS = "/usr/share/edk2/x64/OVMF_VARS.4m.fd"
PROMPT = r"(?m)^ferrum:.*[#$>] ?$"

ANSI_RE = re.compile(
    rb"(?:\x1b\[[0-?]*[ -/]*[@-~]"
    rb"|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)"
    rb"|\x1b[@-Z\\-_]"
    rb"|\x1b)"
)
PANIC_RE = re.compile(r"KERNEL PANIC|EXCEPTION [0-9]|triple fault", re.IGNORECASE)
IPV4_RE = re.compile(r"\b(\d{1,3}(?:\.\d{1,3}){3})\b")
MAC_RE = re.compile(r"\b52:54:00:[0-9a-f]{2}:[0-9a-f]{2}:[0-9a-f]{2}\b", re.IGNORECASE)


class TestError(Exception):
    pass


def strip_ansi(data: bytes) -> str:
    text = ANSI_RE.sub(b"", data)
    text = text.replace(b"\r\n", b"\n").replace(b"\r", b"\n")
    return text.decode("utf-8", "replace")


def connect_unix(path: str, timeout: float = 15.0) -> socket.socket:
    deadline = time.monotonic() + timeout
    last = None
    while time.monotonic() < deadline:
        s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        try:
            s.connect(path)
            s.setblocking(False)
            return s
        except OSError as exc:
            last = exc
            s.close()
            time.sleep(0.05)
    raise TestError(f"cannot connect to unix socket {path}: {last}")


class Serial:
    def __init__(self, sock: socket.socket):
        self.sock = sock
        self.buf = bytearray()
        self.eof = False

    def pump(self, timeout: float) -> bool:
        if self.eof:
            return False
        r, _, _ = select.select([self.sock], [], [], timeout)
        if not r:
            return False
        try:
            data = self.sock.recv(65536)
        except BlockingIOError:
            return False
        except OSError:
            self.eof = True
            return False
        if not data:
            self.eof = True
            return False
        self.buf.extend(data)
        return True

    def text(self) -> str:
        return strip_ansi(bytes(self.buf))

    def wait_for(self, pattern: str, timeout: float, start: int = 0):
        regex = re.compile(pattern)
        deadline = time.monotonic() + timeout
        while True:
            text = self.text()
            m = regex.search(text, start)
            if m:
                return m, text
            if time.monotonic() >= deadline:
                return None, text
            if not self.pump(min(0.2, max(0.01, deadline - time.monotonic()))):
                if self.eof:
                    return None, text
                time.sleep(0.01)

    def send(self, line: str) -> None:
        # A terminal sends CR; sending CRLF makes the shell process a second,
        # empty line and emit an extra prompt, which desynchronises the test.
        self.sock.sendall(line.encode("utf-8", "replace") + b"\r")

    def run(self, line: str, timeout: float, prompt: str = PROMPT):
        text = self.text()
        start = len(text)
        self.send(line)
        m, full = self.wait_for(prompt, timeout, start)
        if m is None:
            # `wait_for` returns already-stripped text; keep the last part for
            # the diagnostic instead of re-running the bytes ANSI stripper.
            tail = full[-2000:] if full else ""
            raise TestError(
                f"timeout waiting for prompt after {line!r}; tail={tail!r}")
        return full[start:m.start()]


class Monitor:
    def __init__(self, sock: socket.socket):
        self.sock = sock
        self.buf = b""

    def _read_until_prompt(self, timeout: float) -> str:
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
        return self._read_until_prompt(timeout)

    def screendump(self, path: str) -> None:
        # Flush any greeting first.
        try:
            self._read_until_prompt(2.0)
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


def check_ppm(path: str) -> tuple[int, int]:
    with open(path, "rb") as fh:
        header = fh.read(64)
    if not header.startswith(b"P6"):
        raise TestError(f"{path}: not a P6 PPM")
    tokens = header.split()
    # P6 <width> <height> <maxval>
    if len(tokens) < 4:
        raise TestError(f"{path}: malformed PPM header")
    try:
        w, h = int(tokens[1]), int(tokens[2])
    except ValueError as exc:
        raise TestError(f"{path}: bad PPM dimensions") from exc
    if w < 320 or h < 200:
        raise TestError(f"{path}: suspicious framebuffer {w}x{h}")
    return w, h


def port_busy(port: int) -> bool:
    try:
        with socket.create_connection(("127.0.0.1", port), timeout=0.3):
            return True
    except OSError:
        return False


def wait_http_server(port: int, timeout: float = 10.0) -> None:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        try:
            with socket.create_connection(("127.0.0.1", port), timeout=0.5):
                return
        except OSError:
            time.sleep(0.05)
    raise TestError(f"host HTTP server did not listen on port {port}")


def build_qemu_cmd(args, image: str, serial_path: str, monitor_path: str,
                   ovmf_vars: str) -> list[str]:
    cmd = [
        QEMU,
        "-M", "q35",
        "-cpu", "max",
        "-m", "1024",
        "-smp", "1",
        "-display", "none",
        "-no-reboot",
        "-vga", "std",
        "-serial", f"unix:{serial_path},server=on,wait=on",
        "-monitor", f"unix:{monitor_path},server=on,wait=off",
    ]
    if args.nic_device:
        cmd += ["-netdev", f"user,id={args.netdev_id}",
                "-device", f"{args.nic_device},netdev={args.netdev_id}"]
    else:
        cmd += ["-nic", "user,model=" + os.environ.get("FERRUM_NIC_MODEL", "e1000")]
    if args.mode == "uefi":
        if not os.path.exists(OVMF_CODE) or not os.path.exists(OVMF_VARS):
            raise TestError("OVMF firmware not found (install ovmf/edk2-ovmf)")
        shutil.copyfile(OVMF_VARS, ovmf_vars)
        cmd += [
            "-drive", f"if=pflash,format=raw,readonly=on,file={OVMF_CODE}",
            "-drive", f"if=pflash,format=raw,file={ovmf_vars}",
        ]
    cmd += ["-drive", f"file={image},format=raw,if=ide"]
    return cmd


def find_line(text: str, needle: str) -> str:
    for line in text.splitlines():
        if needle in line:
            return line.strip()
    return ""


def main(argv=None) -> int:
    p = argparse.ArgumentParser(description=__doc__,
                                formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--image", default=os.path.join(ROOT, "build", "ferrum-bios.img"))
    p.add_argument("--mode", choices=("bios", "uefi"), default="bios")
    p.add_argument("--log", default=None)
    p.add_argument("--screenshot", default=None)
    p.add_argument("--http-port", type=int, default=8000)
    p.add_argument("--boot-timeout", type=float, default=300.0)
    p.add_argument("--cmd-timeout", type=float, default=60.0)
    p.add_argument("--require-dns", action="store_true",
                   help="fail if resolve example.com has no answer")
    p.add_argument("--expect-driver", default=os.environ.get("FERRUM_EXPECT_DRIVER", "e1000"),
                   help="expected native driver name in boot/net output")
    p.add_argument("--nic-device", default=None,
                   help="use -netdev user,id=... -device MODEL,netdev=... instead of -nic")
    p.add_argument("--netdev-id", default="net0",
                   help="netdev id used with --nic-device (default net0)")
    p.add_argument("--link-flap", default=None,
                   help="QEMU monitor/netdev name for a down/up link-state check")
    p.add_argument("--keep", action="store_true", help="keep the temp workdir")
    args = p.parse_args(argv)

    mode = args.mode
    log_path = args.log or os.path.join(ROOT, "build", f"net-{mode}.log")
    shot_path = args.screenshot or os.path.join(ROOT, "build", f"net-{mode}.ppm")
    http_log_path = os.path.join(ROOT, "build", "net-http-server.log")
    qemu_log_path = os.path.join(ROOT, "build", f"net-{mode}.qemu.log")
    for path in (log_path, shot_path, qemu_log_path):
        os.makedirs(os.path.dirname(os.path.abspath(path)) or ".", exist_ok=True)

    if not os.path.exists(args.image):
        print(f"net_test: image not found: {args.image}", file=sys.stderr)
        return 2

    workdir = tempfile.mkdtemp(prefix=f"ferrum-net-{mode}-")
    http_log_local = os.path.join(workdir, "http-server.log")
    image = os.path.join(workdir, os.path.basename(args.image))
    shutil.copyfile(args.image, image)
    serial_path = os.path.join(workdir, "serial.sock")
    monitor_path = os.path.join(workdir, "monitor.sock")
    ovmf_vars = os.path.join(workdir, "OVMF_VARS.4m.fd")
    www = os.path.join(workdir, "www")
    os.makedirs(www)
    with open(os.path.join(www, "index.html"), "wb") as fh:
        fh.write(b"<!doctype html><html><body><h1>FERUM-NET-OK</h1></body></html>\n")

    transcript: list[str] = []
    failures: list[str] = []
    warnings: list[str] = []
    server = None
    session = None
    monitor = None
    http_fh = None
    qemu_fh = None
    t0 = time.monotonic()
    try:
        # ---- host HTTP server ------------------------------------------------
        port = args.http_port
        http_fh = open(http_log_local, "wb")
        for candidate in range(args.http_port, args.http_port + 20):
            # Never mistake an unrelated host service for our test server.
            if port_busy(candidate):
                continue
            server = subprocess.Popen(
                [sys.executable, "-m", "http.server", str(candidate),
                 "--bind", "127.0.0.1"],
                cwd=www, stdout=http_fh, stderr=subprocess.STDOUT,
                start_new_session=True)
            try:
                wait_http_server(candidate, 5.0)
                port = candidate
                break
            except TestError:
                server.terminate()
                server.wait(timeout=5)
                server = None
        if server is None:
            raise TestError("cannot start host HTTP server")
        if port != args.http_port:
            warnings.append(
                f"host port {args.http_port} was busy; test server used {port}")
        http_log_path = os.path.join(
            ROOT, "build", f"net-http-server-{mode}-{port}.log")
        transcript.append(f"### host http server: 127.0.0.1:{port} cwd={www}")

        # ---- QEMU ------------------------------------------------------------
        cmd = build_qemu_cmd(args, image, serial_path, monitor_path, ovmf_vars)
        transcript.append("### qemu: " + " ".join(cmd))
        qemu_fh = open(qemu_log_path, "wb")
        proc = subprocess.Popen(cmd, stdin=subprocess.DEVNULL, stdout=qemu_fh,
                                stderr=subprocess.STDOUT, start_new_session=True)
        try:
            serial_sock = connect_unix(serial_path, 20.0)
        except TestError:
            time.sleep(0.5)
            err = ""
            try:
                with open(qemu_log_path, "r", errors="replace") as fh:
                    err = fh.read()[-2000:]
            except OSError:
                pass
            raise TestError(f"QEMU did not open the serial socket; stderr:\n{err}")
        serial = Serial(serial_sock)
        monitor_sock = connect_unix(monitor_path, 20.0)
        monitor = Monitor(monitor_sock)

        m, boot = serial.wait_for(PROMPT, args.boot_timeout)
        if m is None:
            raise TestError(f"boot prompt timeout after {args.boot_timeout:.0f}s")
        transcript.append("### boot log\n" + boot)
        panic = PANIC_RE.search(boot)
        if panic:
            raise TestError(f"kernel panic during boot: {panic.group(0)}")
        if f"net: {args.expect_driver}" not in boot:
            failures.append(
                f"boot log has no 'net: {args.expect_driver}' line")
        if not MAC_RE.search(boot):
            failures.append("boot log has no QEMU MAC address")

        # ---- net -------------------------------------------------------------
        out = serial.run("net", args.cmd_timeout)
        transcript.append("\n### command: net\n" + out)
        if not re.search(r"^net: .*, link up$", out, re.MULTILINE):
            failures.append("net: link is not up")
        if f"net: {args.expect_driver}" not in out:
            failures.append(
                f"net: driver label '{args.expect_driver}' missing")
        if "10.0.2.15" not in out:
            failures.append("net: static IP 10.0.2.15 missing")
        if "10.0.2.2" not in out or "10.0.2.3" not in out:
            failures.append("net: gateway/DNS missing")
        if not MAC_RE.search(out):
            failures.append("net: MAC address missing")
        if not re.search(r"rx\s+\d+ packets", out) or not re.search(r"tx\s+\d+ packets", out):
            failures.append("net: counters missing")

        # ---- QMP/monitor link flap and recovery -----------------------------
        if args.link_flap:
            monitor.command(f"set_link {args.link_flap} off")
            out = serial.run("net", args.cmd_timeout)
            transcript.append("\n### command: net (link forced down)\n" + out)
            if "link down" not in out:
                failures.append("link flap: net did not report link down")
            m = re.search(r"link changes (\d+)", out)
            down_changes = int(m.group(1)) if m else -1
            out_ping = serial.run("ping 10.0.2.2", args.cmd_timeout)
            transcript.append(
                "\n### command: ping 10.0.2.2 (link down)\n" + out_ping)
            if "network link is down" not in out_ping:
                failures.append("link flap: ping did not fail with link down")
            if "3 packets transmitted, 0 received" not in out_ping:
                failures.append("link flap: ping unexpectedly reported replies")

            monitor.command(f"set_link {args.link_flap} on")
            out = ""
            for _ in range(12):
                out = serial.run("net", args.cmd_timeout)
                if re.search(r"^net: .*, link up$", out, re.MULTILINE):
                    break
                time.sleep(0.25)
            transcript.append("\n### command: net (link forced up)\n" + out)
            if not re.search(r"^net: .*, link up$", out, re.MULTILINE):
                failures.append("link flap: net did not recover to link up")
            m = re.search(r"link changes (\d+)", out)
            up_changes = int(m.group(1)) if m else -1
            if up_changes < down_changes + 1:
                failures.append(
                    f"link flap: changes {down_changes}->{up_changes}, "
                    "expected down and up edges")
            # The M1a link-up hook must re-acquire/renew DHCP.  netd may have
            # already done it, so sample a few times instead of assuming the
            # first `net` command wins the race.
            leased = "dhcp leased" in out
            for _ in range(12):
                if leased:
                    break
                time.sleep(0.25)
                out_lease = serial.run("net", args.cmd_timeout)
                leased = "dhcp leased" in out_lease
            if not leased:
                failures.append("link flap: no DHCP lease after link up")
            out_ping = serial.run("ping 10.0.2.2", args.cmd_timeout)
            transcript.append(
                "\n### command: ping 10.0.2.2 (after link up)\n" + out_ping)
            if not re.search(r"3 packets transmitted, 3 received", out_ping):
                failures.append("link flap: ping did not recover after link up")

        # ---- dhcp ------------------------------------------------------------
        out = serial.run("dhcp", args.cmd_timeout)
        transcript.append("\n### command: dhcp\n" + out)
        if "DHCP-OK" not in out:
            failures.append("dhcp: no DHCP-OK (lease failed)")
        elif not re.search(r"ip\s+10\.0\.2\.15\b", out):
            failures.append("dhcp: lease did not contain 10.0.2.15")
        else:
            if not re.search(r"gw\s+10\.0\.2\.2\b", out):
                warnings.append("dhcp: lease has no expected gateway 10.0.2.2")
            if not re.search(r"dns\s+10\.0\.2\.3\b", out):
                warnings.append("dhcp: lease has no expected DNS 10.0.2.3")
            out = serial.run("net", args.cmd_timeout)
            transcript.append("\n### command: net (after dhcp)\n" + out)
            if "dhcp leased" not in out:
                failures.append("net: DHCP lease flag missing after dhcp")
            if "remaining of" not in out:
                warnings.append("net: DHCP lease time/remaining not reported")
            out = serial.run("dhcp renew", args.cmd_timeout)
            transcript.append("\n### command: dhcp renew\n" + out)
            if "DHCP-OK" not in out:
                failures.append("dhcp renew: no DHCP-OK")
            elif not re.search(r"ip\s+10\.0\.2\.15\b", out):
                failures.append("dhcp renew: address changed unexpectedly")

        # ---- static reconfiguration -----------------------------------------
        out = serial.run(
            "net set 10.0.2.15 255.255.255.0 10.0.2.2 10.0.2.3",
            args.cmd_timeout)
        transcript.append("\n### command: net set (static)\n" + out)
        if "static configuration applied" not in out:
            failures.append("net set: static configuration was not applied")
        else:
            out = serial.run("net", args.cmd_timeout)
            transcript.append("\n### command: net (after static set)\n" + out)
            if "dhcp leased" in out:
                failures.append("net set: DHCP lease flag was not cleared")
            if "10.0.2.15" not in out or "10.0.2.2" not in out:
                failures.append("net set: static address/gateway missing")

        # ---- ping ------------------------------------------------------------
        out = serial.run("ping 10.0.2.2", args.cmd_timeout)
        transcript.append("\n### command: ping 10.0.2.2\n" + out)
        for seq in (1, 2, 3):
            if not re.search(rf"icmp_seq={seq}\b", out):
                failures.append(f"ping: no reply for icmp_seq={seq}")
        if not re.search(r"3 packets transmitted, 3 received", out):
            failures.append("ping: summary is not 3/3")
        for line in out.splitlines():
            if line.startswith("32 bytes from"):
                transcript.append("  evidence: " + line.strip())

        # ---- ARP cache -------------------------------------------------------
        out = serial.run("net arp", args.cmd_timeout)
        transcript.append("\n### command: net arp\n" + out)
        if "10.0.2.2" not in out:
            failures.append("net arp: gateway entry missing after ping")
        out = serial.run("net arp flush", args.cmd_timeout)
        transcript.append("\n### command: net arp flush\n" + out)
        if "cleared" not in out:
            failures.append("net arp flush: cache was not cleared")

        # ---- http ------------------------------------------------------------
        url = f"http://10.0.2.2:{port}/"
        out = serial.run(f"http {url}", args.cmd_timeout)
        transcript.append(f"\n### command: http {url}\n" + out)
        if "FERUM-NET-OK" not in out:
            failures.append("http: response body does not contain FERUM-NET-OK")
        if not re.search(r"http:\s*HTTP/\d\.\d\s+200", out):
            failures.append("http: no HTTP 200 status line")
        body = find_line(out, "FERUM-NET-OK")
        if body:
            transcript.append("  evidence: " + body)

        # ---- ring-3 syscall path (browser ABI) ------------------------------
        # Repeat so a reused ephemeral port / TIME_WAIT regression is caught.
        for attempt in range(1, 4):
            out = serial.run(f"run /bin/nettest {port}", args.cmd_timeout + 30)
            transcript.append(
                f"\n### command: run /bin/nettest {port} (attempt {attempt})\n" + out)
            if "NETTEST OK" not in out:
                failures.append(
                    f"nettest attempt {attempt}: userland socket test failed")
        if "NETTEST OK" not in out:
            failures.append("nettest: userland socket test did not print NETTEST OK")
        if "FERUM-NET-OK" not in out:
            failures.append("nettest: HTTP body missing FERUM-NET-OK")
        if not re.search(r"\[ok\] netinfo: link=1 ip=10\.0\.2\.15", out):
            failures.append("nettest: netinfo syscall did not report 10.0.2.15")
        if not re.search(r"\[ok\] socket: fd=[3-9]", out):
            failures.append("nettest: socket syscall did not return fd >= 3")
        if not re.search(r"\[ok\] connect: 10\.0\.2\.2", out):
            failures.append("nettest: connect syscall failed")
        if not re.search(r"\[ok\] recv: \d+ bytes", out):
            failures.append("nettest: recv syscall failed")
        for pl in out.splitlines():
            if "[ok]" in pl or "NETTEST" in pl:
                transcript.append("  evidence: " + pl.strip())

        # ---- resolve ---------------------------------------------------------
        out = serial.run("resolve example.com", args.cmd_timeout)
        transcript.append("\n### command: resolve example.com\n" + out)
        answered = re.search(r"resolved to (\d{1,3}(?:\.\d{1,3}){3})", out)
        if answered:
            transcript.append("  evidence: " + find_line(out, "resolved to"))
        else:
            msg = "DNS unavailable: " + (find_line(out, "resolve:") or "no output")
            if args.require_dns:
                failures.append(msg)
            else:
                warnings.append(msg)

        # ---- counters after traffic -----------------------------------------
        out = serial.run("net", args.cmd_timeout)
        transcript.append("\n### command: net (after traffic)\n" + out)

        # ---- screenshot ------------------------------------------------------
        monitor.screendump(shot_path)
        w, h = check_ppm(shot_path)
        transcript.append(f"\n### screenshot: {shot_path} ({w}x{h})")

        # Ask the guest to power off; fall back to the monitor.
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
        if server is not None:
            server.terminate()
            try:
                server.wait(timeout=5)
            except subprocess.TimeoutExpired:
                server.kill()
        if http_fh is not None:
            http_fh.flush()
            http_fh.close()
        if qemu_fh is not None:
            qemu_fh.flush()
            qemu_fh.close()
        if os.path.exists(http_log_local):
            try:
                shutil.copyfile(http_log_local, http_log_path)
                shutil.copyfile(
                    http_log_local,
                    os.path.join(ROOT, "build", "net-http-server.log"))
            except OSError:
                pass
        elapsed = time.monotonic() - t0
        header = (
            f"### net_test mode={mode} image={args.image}\n"
            f"### result: {'PASS' if not failures else 'FAIL'} in {elapsed:.1f}s\n"
        )
        tail = ""
        if warnings:
            tail += "\n### warnings\n" + "\n".join(f"  WARN {w}" for w in warnings)
        if failures:
            tail += "\n### failures\n" + "\n".join(f"  FAIL {f}" for f in failures)
        with open(log_path, "w", encoding="utf-8") as fh:
            fh.write(header + "\n".join(transcript) + tail + "\n")
        if not args.keep:
            shutil.rmtree(workdir, ignore_errors=True)

        print(header.strip())
        for w in warnings:
            print(f"  WARN {w}")
        for f in failures:
            print(f"  FAIL {f}")
        print(f"  log:        {log_path}")
        print(f"  screenshot: {shot_path}")
        print(f"  http log:   {http_log_path}")
        print(f"  qemu log:   {qemu_log_path}")
        if not failures:
            # Echo the proof lines so the terminal shows the evidence.
            print("\n--- proof ---")
            for line in transcript:
                for pl in line.splitlines():
                    if ("32 bytes from" in pl or "FERUM-NET-OK" in pl
                            or "resolved to" in pl or "link up" in pl):
                        print("  " + pl.strip())
    return 0 if not failures else 1


if __name__ == "__main__":
    sys.exit(main())
