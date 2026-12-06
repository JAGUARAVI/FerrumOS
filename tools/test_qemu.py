#!/usr/bin/env python3
"""FerrumOS QEMU serial test harness.

Boots a FerrumOS disk image in QEMU (BIOS or UEFI), drives the kernel's serial
console with a list of commands, records a transcript, checks for kernel
panics, and captures a framebuffer screenshot through the QEMU monitor.

This file is used by `make test`.  It only needs the Python 3 standard library
and QEMU; it never requires root.

Examples
--------
    python3 tools/test_qemu.py --image build/ferrum-bios.img
    python3 tools/test_qemu.py --image build/ferrum-bios.img --mode uefi \
        --screenshot build/screenshot.ppm --log build/test.log
    python3 tools/test_qemu.py --selftest

Cases file format
-----------------
One case per line.  Blank lines and lines starting with '#' are ignored.

    <command>              send the text plus CRLF, then wait for the shell
                           prompt (default ``(?m)^ferrum:.*[#$>] ?$``)
    expect:<regex>         follows a command; that command additionally passes
                           only if <regex> (Python syntax, MULTILINE) appears
                           in its output
    send:<text>            send <text> plus CRLF without waiting for a prompt
                           (login names, passwords, raw input)
    sleep:<seconds>        pause without sending anything

A plain command passes when the prompt arrives before the timeout, the output
matches every attached ``expect:`` pattern, and no panic marker was seen.

Exit status: 0 all cases passed, 1 a case failed / timed out / panic, 2 setup
error, 130 interrupted.
"""

from __future__ import annotations

import argparse
import errno
import os
import re
import select
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time

DEFAULT_PROMPT = r"(?m)^ferrum:.*[#$>] ?$"
DEFAULT_CASES = os.path.join("tests", "cases.txt")
OVMF_CODE = "/usr/share/edk2/x64/OVMF_CODE.4m.fd"
OVMF_VARS = "/usr/share/edk2/x64/OVMF_VARS.4m.fd"

# Kernel failure markers.  FerrumOS prints these in upper case from its panic /
# exception paths, so matching is deliberately narrow to avoid failing on test
# output such as "panic handler: ok".
PANIC_PATTERNS = (
    re.compile(r"PANIC"),
    re.compile(r"EXCEPTION"),
    re.compile(r"(?i)triple fault"),
)

_ANSI_RE = re.compile(
    rb"(?:\x1b\[[0-?]*[ -/]*[@-~]"      # CSI ... final byte
    rb"|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)"  # OSC ... BEL/ST
    rb"|\x1b[@-Z\\-_]"                   # 2-byte escapes
    rb"|\x1b)"                           # stray ESC
)


class HarnessError(Exception):
    pass


# Set by the SIGINT handler so long waits (sleep cases, prompt waits) can bail
# out promptly instead of finishing their timeout.
_interrupt = threading.Event()


def interrupted() -> bool:
    return _interrupt.is_set()


def interruptible_sleep(seconds: float) -> bool:
    """Sleep in small slices; returns False if interrupted."""
    deadline = time.monotonic() + seconds
    while True:
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            return True
        if _interrupt.wait(min(0.05, remaining)):
            return False


# --------------------------------------------------------------------------
# text helpers
# --------------------------------------------------------------------------

def strip_ansi(data: bytes | str) -> str:
    """Remove ANSI/VT escape sequences and normalise CRLF for assertions."""
    if isinstance(data, str):
        data = data.encode("utf-8", "replace")
    text = _ANSI_RE.sub(b"", data)
    text = text.replace(b"\r\n", b"\n").replace(b"\r", b"\n")
    return text.decode("utf-8", "replace")


def find_panic(text: str) -> str | None:
    for pat in PANIC_PATTERNS:
        m = pat.search(text)
        if m:
            start = max(0, m.start() - 40)
            end = min(len(text), m.end() + 80)
            return " ".join(text[start:end].split())
    return None


def compile_prompt(pattern: str) -> re.Pattern:
    try:
        return re.compile(pattern)
    except re.error as exc:
        raise HarnessError(f"invalid prompt regex {pattern!r}: {exc}") from exc


# --------------------------------------------------------------------------
# cases file
# --------------------------------------------------------------------------

class Case:
    def __init__(self, kind: str, text: str, line: int):
        self.kind = kind          # command | send | sleep
        self.text = text
        self.line = line
        self.expects: list[str] = []

    def __repr__(self) -> str:  # pragma: no cover - debugging aid
        return f"Case({self.kind!r}, {self.text!r}, expects={self.expects!r})"


def parse_cases(path: str) -> list[Case]:
    if not os.path.exists(path):
        raise HarnessError(f"cases file not found: {path}")

    cases: list[Case] = []
    with open(path, "r", encoding="utf-8", errors="replace") as fh:
        for lineno, raw in enumerate(fh, 1):
            line = raw.strip()
            if not line or line.startswith("#"):
                continue

            if line.startswith("expect:"):
                pattern = line[len("expect:"):].strip()
                if not pattern:
                    raise HarnessError(f"{path}:{lineno}: empty expect: pattern")
                if not cases or cases[-1].kind != "command":
                    raise HarnessError(
                        f"{path}:{lineno}: expect: must follow a command line")
                try:
                    re.compile(pattern)
                except re.error as exc:
                    raise HarnessError(
                        f"{path}:{lineno}: bad expect regex {pattern!r}: {exc}"
                    ) from exc
                cases[-1].expects.append(pattern)
                continue

            if line.startswith("send:"):
                cases.append(Case("send", line[len("send:"):], lineno))
                continue

            if line.startswith("sleep:"):
                value = line[len("sleep:"):].strip()
                try:
                    seconds = float(value)
                except ValueError as exc:
                    raise HarnessError(
                        f"{path}:{lineno}: bad sleep value {value!r}") from exc
                if seconds < 0:
                    raise HarnessError(f"{path}:{lineno}: negative sleep")
                cases.append(Case("sleep", value, lineno))
                continue

            cases.append(Case("command", line, lineno))

    if not cases:
        raise HarnessError(f"{path}: no cases found")
    return cases


# --------------------------------------------------------------------------
# serial / monitor links
# --------------------------------------------------------------------------

class SerialLink:
    """Byte stream from the guest serial port with prompt waiting."""

    def __init__(self, sock: socket.socket, prompt: re.Pattern,
                 settle_quiet: float = 0.35, settle_limit: float = 4.0):
        self.sock = sock
        self.prompt = prompt
        self.settle_quiet = settle_quiet
        self.settle_limit = settle_limit
        self.raw = bytearray()
        self.lock = threading.Lock()
        self.eof = False
        self.closed = False
        self.reader = threading.Thread(target=self._read_loop, daemon=True)
        self.reader.start()

    @classmethod
    def connect(cls, path: str, prompt: re.Pattern,
                timeout: float = 10.0, settle_quiet: float = 0.20,
                settle_limit: float = 3.0) -> "SerialLink":
        sock = connect_unix(path, timeout)
        return cls(sock, prompt, settle_quiet, settle_limit)

    def _read_loop(self) -> None:
        self.sock.settimeout(0.2)
        while True:
            try:
                chunk = self.sock.recv(65536)
            except socket.timeout:
                continue
            except OSError:
                break
            if not chunk:
                break
            with self.lock:
                self.raw += chunk
        self.eof = True

    def mark(self) -> int:
        with self.lock:
            return len(self.raw)

    def snapshot(self) -> bytes:
        with self.lock:
            return bytes(self.raw)

    def send(self, text: str, newline: bool = True) -> None:
        payload = text.encode("utf-8", "replace")
        if newline:
            payload += b"\r\n"
        try:
            self.sock.sendall(payload)
        except OSError as exc:
            raise HarnessError(f"serial write failed: {exc}") from exc

    def wait_for(self, pattern: re.Pattern, start: int,
                 timeout: float, echo: str | None = None
                 ) -> tuple[bool, bool, str]:
        """Wait until `pattern` matches raw[start:].

        Returns (matched, eof, output_text).  `output_text` is the stripped
        text from `start` to the end of the match, or to EOF / timeout.

        When `echo` names the command line the caller just sent, the prompt
        must appear *after* that echo.  A loaded TCG guest can emit the
        previous command's prompt after the settle window; accepting it made
        the command look like it produced no output and moved its real output
        into the next case (the false `ls`/`wc` failures).  If the console
        never echoes (a non-TTY path), fall back to the first prompt match.
        """
        deadline = time.monotonic() + timeout
        echo_seen = False
        while True:
            with self.lock:
                tail = bytes(self.raw[start:])
            text = strip_ansi(tail)
            if echo:
                pos = text.find(echo)
                if pos >= 0:
                    echo_seen = True
                    m = pattern.search(text, pos + len(echo))
                else:
                    m = None
            else:
                m = pattern.search(text)
            if m:
                return True, self.eof, text[:m.end()]
            if self.eof:
                return False, True, text
            if time.monotonic() >= deadline or interrupted():
                if echo and not echo_seen:
                    # Non-echoing console: accept a plain prompt match rather
                    # than failing the case for a property it cannot show.
                    m = pattern.search(text)
                    if m:
                        return True, self.eof, text[:m.end()]
                return False, self.eof, text
            time.sleep(0.05)

    def wait_quiet(self, seconds: float, start: int | None = None,
                   limit: float = 5.0) -> str:
        """Wait until no new bytes arrive for `seconds` (bounded settle).

        Returns only the output produced since `start` (default: everything so
        far).  Gives up after `limit` seconds even if output keeps trickling.
        """
        if start is None:
            start = 0
        began = time.monotonic()
        deadline = began + limit
        last_len = None
        last_change = began
        while time.monotonic() < deadline and not interrupted():
            with self.lock:
                size = len(self.raw)
            now = time.monotonic()
            if size != last_len:
                last_len = size
                last_change = now
            elif now - last_change >= seconds:
                break
            if self.eof:
                break
            time.sleep(0.02)
        with self.lock:
            return strip_ansi(bytes(self.raw[start:]))

    def settle(self, quiet: float | None = None, limit: float | None = None) -> str:
        """Drain trailing output/prompt before sending the next command.

        TCG serial can deliver a prompt and the previous command's output in
        separate chunks.  If the next case starts immediately, it can mistake
        a stale prompt for its own completion.  Wait for a quiet window first;
        the per-case timeout/assertions are unchanged.
        """
        if quiet is None:
            quiet = self.settle_quiet
        if limit is None:
            limit = self.settle_limit
        mark = self.mark()
        return self.wait_quiet(quiet, start=mark, limit=limit)

    def close(self) -> None:
        if self.closed:
            return
        self.closed = True
        try:
            self.sock.shutdown(socket.SHUT_RDWR)
        except OSError:
            pass
        try:
            self.sock.close()
        except OSError:
            pass


def connect_unix(path: str, timeout: float = 10.0) -> socket.socket:
    """Connect to a unix socket, retrying until the listener appears."""
    deadline = time.monotonic() + timeout
    last: OSError | None = None
    while time.monotonic() < deadline:
        sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        try:
            sock.connect(path)
            return sock
        except OSError as exc:
            last = exc
            sock.close()
            if exc.errno not in (errno.ENOENT, errno.ECONNREFUSED):
                break
            time.sleep(0.02)
    raise HarnessError(f"cannot connect to unix socket {path}: {last}")


class Monitor:
    """Minimal QEMU HMP client (just enough for screendump / quit)."""

    def __init__(self, sock: socket.socket):
        self.sock = sock
        self.buf = bytearray()

    @classmethod
    def connect(cls, path: str, timeout: float = 10.0) -> "Monitor":
        mon = cls(connect_unix(path, timeout))
        # Drain the banner so the first command() does not match the greeting's
        # "(qemu)" and return before the command has actually run.
        mon.buf.clear()
        mon._read_until_prompt(timeout)
        return mon

    def _read_until_prompt(self, timeout: float) -> str:
        deadline = time.monotonic() + timeout
        while True:
            if b"(qemu)" in self.buf:
                text = self.buf.decode("utf-8", "replace")
                idx = text.rindex("(qemu)") + len("(qemu)")
                self.buf.clear()
                return text[:idx]
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                text = self.buf.decode("utf-8", "replace")
                self.buf.clear()
                raise HarnessError(f"monitor timeout; got {text!r}")
            ready, _, _ = select.select([self.sock], [], [], min(0.2, remaining))
            if ready:
                chunk = self.sock.recv(65536)
                if not chunk:
                    raise HarnessError("monitor closed unexpectedly")
                self.buf += chunk

    def command(self, line: str, timeout: float = 10.0) -> str:
        try:
            self.sock.sendall(line.encode() + b"\n")
        except OSError as exc:
            raise HarnessError(f"monitor write failed: {exc}") from exc
        return self._read_until_prompt(timeout)

    def screendump(self, path: str, timeout: float = 20.0) -> str:
        return self.command(f"screendump {path}", timeout)

    def quit(self, timeout: float = 5.0) -> None:
        try:
            self.command("quit", timeout)
        except HarnessError:
            pass

    def close(self) -> None:
        try:
            self.sock.close()
        except OSError:
            pass


# --------------------------------------------------------------------------
# screenshot validation
# --------------------------------------------------------------------------

def check_ppm(path: str) -> dict:
    """Validate a binary PPM.  Rejects missing files, bad headers, blank frames."""
    if not os.path.exists(path):
        raise HarnessError(f"screendump missing: {path}")
    size = os.path.getsize(path)
    if size < 15:
        raise HarnessError(f"screendump too small ({size} bytes): {path}")
    with open(path, "rb") as fh:
        data = fh.read()

    if not data.startswith(b"P6"):
        raise HarnessError(
            f"screendump is not a binary PPM (starts with {data[:2]!r})")

    pos = 2
    n = len(data)
    fields: list[int] = []
    while len(fields) < 3:
        while pos < n and data[pos:pos + 1] in b" \t\r\n":
            pos += 1
        if pos < n and data[pos:pos + 1] == b"#":
            while pos < n and data[pos:pos + 1] not in b"\r\n":
                pos += 1
            continue
        start = pos
        while pos < n and data[pos:pos + 1] not in b" \t\r\n":
            pos += 1
        if start == pos:
            raise HarnessError(f"screendump header truncated: {path}")
        try:
            fields.append(int(data[start:pos]))
        except ValueError as exc:
            raise HarnessError(
                f"screendump has non-numeric header field: {path}") from exc
    pos += 1  # exactly one whitespace byte after maxval

    width, height, maxval = fields
    if width <= 0 or height <= 0:
        raise HarnessError(f"screendump bad dimensions {width}x{height}")
    if maxval != 255:
        raise HarnessError(f"screendump unsupported maxval {maxval}")
    expected = width * height * 3
    payload = data[pos:]
    if len(payload) != expected:
        raise HarnessError(
            f"screendump raster is {len(payload)} bytes, expected {expected}")

    seen: set[bytes] = set()
    nonblack = 0
    step = 3
    for i in range(0, expected, step):
        px = payload[i:i + 3]
        seen.add(px)
        if px != b"\x00\x00\x00":
            nonblack += 1
        if len(seen) >= 2 and nonblack > 32:
            break

    if nonblack == 0:
        raise HarnessError(
            f"screendump is entirely black ({width}x{height}): {path}")
    if len(seen) < 2:
        raise HarnessError(
            f"screendump has no pixel variation ({width}x{height}): {path}")

    return {
        "path": path,
        "width": width,
        "height": height,
        "bytes": len(data),
        "colors": len(seen),
        "nonblack": nonblack,
    }


# --------------------------------------------------------------------------
# QEMU process
# --------------------------------------------------------------------------

class QemuSession:
    def __init__(self, args: argparse.Namespace, workdir: str):
        self.args = args
        self.workdir = workdir
        self.serial_sock = os.path.join(workdir, "serial.sock")
        self.monitor_sock = os.path.join(workdir, "monitor.sock")
        self.vars_copy = os.path.join(workdir, "OVMF_VARS.4m.fd")
        self.proc: subprocess.Popen | None = None
        self.err_path = os.path.join(workdir, "qemu.stderr")
        self.err_file = None
        self.serial: SerialLink | None = None
        self.monitor: Monitor | None = None

    def build_cmdline(self) -> list[str]:
        a = self.args
        image = os.path.abspath(a.image)
        cmd = [
            a.qemu,
            "-M", "q35",
        ]
        accel = getattr(a, "accel", "")
        if accel == "kvm":
            # Hardware acceleration on a host with /dev/kvm: `max` is a TCG
            # CPU model, so KVM needs the host model and an explicit accelerator.
            cmd += ["-accel", "kvm", "-cpu", "host"]
        else:
            cmd += ["-cpu", "max"]
            if accel == "tcg":
                cmd += ["-accel", "tcg,tb-size=256"]
        cmd += [
            "-m", str(a.memory),
            "-smp", "1",
            "-display", "none",
            "-no-reboot",
            "-serial", f"unix:{self.serial_sock},server=on,wait=on",
            "-monitor", f"unix:{self.monitor_sock},server=on,wait=off",
        ]
        if a.mode == "uefi":
            if not os.path.exists(OVMF_CODE):
                raise HarnessError(f"OVMF code firmware not found: {OVMF_CODE}")
            if not os.path.exists(OVMF_VARS):
                raise HarnessError(f"OVMF vars template not found: {OVMF_VARS}")
            os.makedirs(self.workdir, exist_ok=True)
            shutil.copyfile(OVMF_VARS, self.vars_copy)
            cmd += [
                "-drive", f"if=pflash,format=raw,readonly=on,file={OVMF_CODE}",
                "-drive", f"if=pflash,format=raw,file={self.vars_copy}",
                "-drive", f"file={image},format=raw,if=ide",
            ]
        else:
            cmd += ["-drive", f"file={image},format=raw,if=ide"]
        return cmd

    def start(self) -> None:
        if not os.path.exists(self.args.image):
            raise HarnessError(f"image not found: {self.args.image}")
        if not shutil.which(self.args.qemu) and not os.path.exists(self.args.qemu):
            raise HarnessError(
                f"QEMU binary not found: {self.args.qemu!r} "
                "(install qemu-system-x86 or pass --qemu PATH)")
        for stale in (self.serial_sock, self.monitor_sock):
            try:
                os.unlink(stale)
            except FileNotFoundError:
                pass

        cmd = self.build_cmdline()
        self.err_file = open(self.err_path, "wb")
        try:
            self.proc = subprocess.Popen(
                cmd, stdin=subprocess.DEVNULL, stdout=self.err_file,
                stderr=subprocess.STDOUT, start_new_session=True)
        except OSError as exc:
            raise HarnessError(f"failed to launch QEMU: {exc}") from exc

        # Ordering matters: the serial chardev uses wait=on, so QEMU will not
        # start executing the guest until we connect.  Connect it first.
        self.serial = SerialLink.connect(
            self.serial_sock, compile_prompt(self.args.prompt), timeout=15.0,
            settle_quiet=getattr(self.args, "settle_quiet", 0.20),
            settle_limit=getattr(self.args, "settle_limit", 3.0))
        self.monitor = Monitor.connect(self.monitor_sock, timeout=15.0)

    def alive(self) -> bool:
        return self.proc is not None and self.proc.poll() is None

    def stop(self) -> None:
        if self.monitor is not None:
            self.monitor.quit()
            self.monitor.close()
            self.monitor = None
        if self.serial is not None:
            self.serial.close()
            self.serial = None
        if self.proc is not None and self.proc.poll() is None:
            self.proc.terminate()
            try:
                self.proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                self.proc.kill()
                try:
                    self.proc.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    pass
        if self.err_file is not None:
            self.err_file.close()
            self.err_file = None

    def qemu_stderr(self) -> str:
        try:
            with open(self.err_path, "r", encoding="utf-8",
                      errors="replace") as fh:
                return fh.read().strip()
        except OSError:
            return ""


# --------------------------------------------------------------------------
# test execution
# --------------------------------------------------------------------------

class Result:
    def __init__(self, case: Case):
        self.case = case
        self.status = "FAIL"
        self.note = ""
        self.output = ""


def run_case(link: SerialLink, case: Case, timeout: float) -> Result:
    res = Result(case)
    if case.kind == "sleep":
        delay = float(case.text)
        if not interruptible_sleep(delay):
            res.status = "FAIL"
            res.note = "interrupted during sleep"
            return res
        res.status = "SKIP"
        res.note = f"slept {delay:g}s"
        return res

    if case.kind == "send":
        link.settle()
        mark = link.mark()
        link.send(case.text, newline=True)
        output = link.wait_quiet(0.4, start=mark)
        res.output = output
        panic = find_panic(output)
        if panic:
            res.note = f"panic in output: {panic}"
        else:
            res.status = "PASS"
        return res

    link.settle()
    mark = link.mark()
    link.send(case.text, newline=True)
    matched, eof, output = link.wait_for(
        link.prompt, mark, timeout=timeout, echo=case.text)
    res.output = output

    panic = find_panic(output)
    if panic:
        res.note = f"panic detected: {panic}"
        return res

    missing = [p for p in case.expects
               if not re.search(p, output, re.MULTILINE)]
    if missing:
        res.note = "expect not matched: " + ", ".join(repr(p) for p in missing)
        return res

    if matched:
        res.status = "PASS"
    elif eof:
        # The guest powered off (e.g. `shutdown`); the console closing is a
        # legitimate end of session, not a lost prompt.
        res.status = "PASS"
        res.note = "console closed (guest exited)"
    else:
        res.note = f"timeout after {timeout:g}s waiting for prompt"
    return res


def execute_cases(link: SerialLink, cases: list[Case], timeout: float,
                  log: list[str]) -> list[Result]:
    results = []
    for idx, case in enumerate(cases, 1):
        if case.kind == "command":
            label = f"[{idx}/{len(cases)}] {case.text}"
        else:
            label = f"[{idx}/{len(cases)}] {case.kind}:{case.text}"
        print(f"  ... {label}", flush=True)
        res = run_case(link, case, timeout)
        results.append(res)
        log.append(f"\n### {label} -> {res.status}"
                   + (f" ({res.note})" if res.note else ""))
        if res.output:
            log.append(res.output)
        print(f"  {res.status:<4} {case.text or case.kind}", flush=True)
    return results


# --------------------------------------------------------------------------
# main run
# --------------------------------------------------------------------------

def render_summary(results: list[Result], screenshot: dict | None,
                   log_path: str, aborted: bool = False,
                   was_interrupted: bool = False) -> str:
    lines = ["", "=" * 60, "FerrumOS QEMU test summary", "=" * 60]
    passed = sum(1 for r in results if r.status == "PASS")
    failed = sum(1 for r in results if r.status == "FAIL")
    skipped = sum(1 for r in results if r.status == "SKIP")
    for r in results:
        text = r.case.text if r.case.kind != "sleep" else f"sleep {r.case.text}"
        lines.append(f"  {r.status:<4} line {r.case.line:>3}  {text}")
        if r.note:
            lines.append(f"         note: {r.note}")
    lines.append("-" * 60)
    lines.append(f"  {passed} passed, {failed} failed, {skipped} skipped")
    if screenshot:
        lines.append(
            f"  screenshot: {screenshot['path']} "
            f"({screenshot['width']}x{screenshot['height']} PPM, "
            f"{screenshot['colors']}+ colours)")
    lines.append(f"  log: {log_path}")
    if was_interrupted:
        lines.append("  RESULT: INTERRUPTED")
    elif failed or aborted:
        lines.append("  RESULT: FAIL")
    else:
        lines.append("  RESULT: PASS")
    lines.append("=" * 60)
    return "\n".join(lines)


def cmd_run(args: argparse.Namespace) -> int:
    try:
        prompt = compile_prompt(args.prompt)
        cases = parse_cases(args.commands)
    except HarnessError as exc:
        print(f"test_qemu: error: {exc}", file=sys.stderr)
        return 2
    workdir = tempfile.mkdtemp(prefix="ferrum-qemu-")
    session = QemuSession(args, workdir)
    log: list[str] = [
        "FerrumOS QEMU test transcript",
        f"image    : {os.path.abspath(args.image)}",
        f"mode     : {args.mode}",
        f"qemu     : {args.qemu}",
        f"memory   : {args.memory} MiB",
        f"cases    : {args.commands} ({len(cases)} entries)",
        f"prompt   : {args.prompt}",
        "",
    ]
    log_path = args.log or os.path.join("build", "qemu-test.log")
    screenshot_info: dict | None = None
    shot_tmp = os.path.join(workdir, "screendump.ppm")
    shot_out = args.screenshot or os.path.join(workdir, "screenshot.ppm")

    old_handler = signal.getsignal(signal.SIGINT)

    def on_sigint(signum, frame):
        _interrupt.set()
        print("\ninterrupted: shutting down QEMU", file=sys.stderr)
        if session.proc is not None and session.proc.poll() is None:
            try:
                session.proc.terminate()
            except OSError:
                pass

    signal.signal(signal.SIGINT, on_sigint)

    exit_code = 1
    results: list[Result] = []
    summary_printed = False

    def capture_screenshot(stage: str) -> dict | None:
        """Ask the monitor for a screendump, validate it and save it."""
        if not session.alive() or session.monitor is None:
            log.append(f"\n### {stage} screenshot skipped: QEMU already exited")
            return None
        try:
            session.monitor.screendump(shot_tmp)
            info = check_ppm(shot_tmp)
            os.makedirs(os.path.dirname(os.path.abspath(shot_out)) or ".",
                        exist_ok=True)
            if os.path.abspath(shot_out) != os.path.abspath(shot_tmp):
                shutil.copyfile(shot_tmp, shot_out)
            info["path"] = shot_out
            log.append(f"\n### {stage} screenshot")
            log.append(str(info))
            return info
        except HarnessError as exc:
            log.append(f"\n### {stage} screenshot failed: {exc}")
            print(f"warning: {stage} screenshot failed: {exc}", file=sys.stderr)
            return None

    try:
        print(f"booting {args.image} ({args.mode}) ...", flush=True)
        session.start()
        assert session.serial is not None and session.monitor is not None

        boot_timeout = (args.boot_timeout if args.boot_timeout is not None
                        else args.timeout)
        matched, eof, boot_out = session.serial.wait_for(
            prompt, 0, timeout=boot_timeout)
        log.append("### boot output")
        log.append(boot_out)
        if not matched:
            panic = find_panic(boot_out)
            # Still grab a screenshot when the guest is alive: a failed boot
            # is exactly when the framebuffer is most useful.
            screenshot_info = capture_screenshot("boot-failure")
            raise HarnessError(
                ("kernel panic during boot: " + panic) if panic else
                ("guest exited during boot" if eof else
                 f"boot prompt not seen within {boot_timeout:g}s"))
        print("boot prompt seen", flush=True)

        results = execute_cases(session.serial, cases, args.timeout, log)

        # Screenshot after the command list, via the QEMU monitor.
        time.sleep(0.3)
        screenshot_info = capture_screenshot("post-run")

        failed = [r for r in results if r.status == "FAIL"]
        exit_code = 1 if failed else 0
        summary = render_summary(results, screenshot_info, log_path,
                                 was_interrupted=interrupted())
        print(summary)
        log.append(summary)
        summary_printed = True

        if interrupted():
            exit_code = 130
    except HarnessError as exc:
        log.append(f"\n### HARNESS ERROR: {exc}")
        print(f"test_qemu: error: {exc}", file=sys.stderr)
        if results and not summary_printed:
            summary = render_summary(results, screenshot_info, log_path,
                                     aborted=True,
                                     was_interrupted=interrupted())
            print(summary)
            log.append(summary)
            summary_printed = True
        exit_code = 130 if interrupted() else 1
    except Exception as exc:  # pragma: no cover - defensive
        log.append(f"\n### INTERNAL ERROR: {exc!r}")
        print(f"test_qemu: internal error: {exc!r}", file=sys.stderr)
        exit_code = 1
    finally:
        signal.signal(signal.SIGINT, old_handler)
        stderr_tail = session.qemu_stderr()
        serial_snapshot = None
        if session.serial is not None:
            serial_snapshot = session.serial.snapshot()
        session.stop()
        if args.serial_log and serial_snapshot is not None:
            try:
                os.makedirs(os.path.dirname(os.path.abspath(args.serial_log)) or ".",
                            exist_ok=True)
                with open(args.serial_log, "w", encoding="utf-8") as fh:
                    fh.write(strip_ansi(serial_snapshot))
            except OSError as exc:
                print(f"warning: cannot write serial log {args.serial_log}: {exc}",
                      file=sys.stderr)
        if stderr_tail:
            log.append("\n### qemu stderr")
            log.append(stderr_tail)
        if not args.keep:
            shutil.rmtree(workdir, ignore_errors=True)
        else:
            print(f"kept temporary files in {workdir}")
        try:
            os.makedirs(os.path.dirname(os.path.abspath(log_path)) or ".",
                        exist_ok=True)
            with open(log_path, "w", encoding="utf-8") as fh:
                fh.write("\n".join(log) + "\n")
            print(f"wrote log: {log_path}")
        except OSError as exc:
            print(f"test_qemu: cannot write log {log_path}: {exc}",
                  file=sys.stderr)
        if screenshot_info is None and args.screenshot and not interrupted():
            print("warning: no screenshot was captured", file=sys.stderr)
        if not summary_printed:
            print("\nRESULT: FAIL (run aborted before the summary)",
                  file=sys.stderr)

    return exit_code


# --------------------------------------------------------------------------
# selftest: mock QEMU (serial + monitor sockets), no guest required
# --------------------------------------------------------------------------

MOCK_RESPONSES = {
    "help": "commands: help uname cpuinfo mem ls cat run ps selftest shutdown",
    "uname": "FerrumOS 0.1.3 x86_64",
    "cpuinfo": "vendor: GenuineIntel\nmodel: QEMU Virtual CPU\ncores: 1",
    "mem": "total: 1024 MiB\nused : 12 MiB\nfree : 1012 MiB",
    "run /bin/hello": "Hello from FerrumOS userland!",
    "run /bin/id": "uid=0(root) gid=0(root) groups=0(root)",
    "run /bin/whoami": "root",
    "run /bin/date": "2026-01-01 00:00:00",
    "run /bin/uname": "FerrumOS 0.1.3 x86_64",
    "run /bin/sh -c '/bin/env'": "PATH=/bin:/disk/bin",
    "run /bin/sleep 1": "run: pid 2 exited (0)",
    "run /bin/df": "Filesystem      Type       Size  Avail  Mounted on",
    "run /bin/free": "Mem:",
    "run /bin/ps": "PID  PPID  STAT   PRI  NAME",
    "run /bin/ifconfig": "eth0: flags=UP",
    "run /bin/hostname": "ferrum",
    "run /bin/uptime": "up 0:00:03, 3 tasks, 1 CPU",
    "run /bin/mount": "on /disk type ffs2 (rw)",
    "run /bin/wc /etc/version": "1 3 27 /etc/version",
    "run /bin/head -n 1 /etc/version": "FerrumOS 0.1.3",
    "run /bin/grep FerrumOS /etc/os-release": "NAME=\"FerrumOS\"",
    "run /bin/cat /etc/version": "FerrumOS 0.1.3",
    "run /bin/tail -n 1 /etc/version": "FerrumOS 0.1.3",
    "run /bin/umount /nonexistent": "umount: failed",
    "run /bin/bench": "bench: 120000 iterations in 10 ms",
    "ls": "bin  dev  etc  proc",
    "cat /etc/motd": "Welcome to FerrumOS - a ferrous little kernel.",
    "cat /etc/passwd": "root:x:0:0:root:/root:/bin/sh",
    "cat /etc/group": "root:x:0:",
    "cat /etc/os-release": 'NAME="FerrumOS"',
    "cat /etc/shells": "/bin/sh",
    "cat /etc/hostname": "ferrum",
    "selftest": "selftest: ok (panic handler armed, exceptions: 0)",
    "ps": "PID 1 init\nPID 2 shell\nPID 3 idle",
    "shutdown": "Shutting down; good bye.",
}


class MockQemu:
    """Tiny fake guest + monitor listening on two unix sockets."""

    def __init__(self, serial_path: str, monitor_path: str):
        self.serial_path = serial_path
        self.monitor_path = monitor_path
        self.stop_event = threading.Event()
        self.servers = []
        self.threads = []
        self.shot_count = 0
        self.errors: list[str] = []

    def start(self) -> None:
        for path in (self.serial_path, self.monitor_path):
            srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            srv.bind(path)
            srv.listen(1)
            self.servers.append(srv)
        self.threads.append(threading.Thread(
            target=self._serve_serial, args=(self.servers[0],), daemon=True))
        self.threads.append(threading.Thread(
            target=self._serve_monitor, args=(self.servers[1],), daemon=True))
        for t in self.threads:
            t.start()

    def _serve_serial(self, srv: socket.socket) -> None:
        try:
            conn, _ = srv.accept()
        except OSError:
            return
        with conn:
            conn.sendall(b"\x1b[2J\x1b[H")
            conn.sendall(b"FerrumOS mock boot\r\n")
            self._prompt(conn)
            buf = b""
            while not self.stop_event.is_set():
                try:
                    chunk = conn.recv(4096)
                except OSError:
                    break
                if not chunk:
                    break
                buf += chunk
                while b"\n" in buf:
                    line, buf = buf.split(b"\n", 1)
                    cmd = strip_ansi(line).strip()
                    if not cmd:
                        self._prompt(conn)
                        continue
                    reply = MOCK_RESPONSES.get(cmd)
                    if reply is None and cmd.startswith("echo "):
                        reply = cmd[5:]
                    if reply is None:
                        reply = f"mock: command not found: {cmd}"
                    for row in reply.split("\n"):
                        conn.sendall(("\x1b[37m" + row + "\x1b[0m\r\n")
                                     .encode())
                    self._prompt(conn)

    def _prompt(self, conn: socket.socket) -> None:
        conn.sendall(b"\x1b[32mferrum:~#\x1b[0m ")

    def _serve_monitor(self, srv: socket.socket) -> None:
        try:
            conn, _ = srv.accept()
        except OSError:
            return
        with conn:
            conn.sendall(b"QEMU 9.0.0 monitor - type 'help' for more "
                         b"information\r\n(qemu) ")
            buf = b""
            while not self.stop_event.is_set():
                try:
                    chunk = conn.recv(4096)
                except OSError:
                    break
                if not chunk:
                    break
                buf += chunk
                while b"\n" in buf:
                    line, buf = buf.split(b"\n", 1)
                    cmd = line.decode("utf-8", "replace").strip()
                    if cmd.startswith("screendump "):
                        path = cmd.split(None, 1)[1].strip()
                        self.shot_count += 1
                        ok = self._write_ppm(path)
                        if not ok:
                            self.errors.append(f"cannot write {path}")
                            self._reply(conn, b"could not write file\r\n")
                        else:
                            self._reply(conn, b"")
                    elif cmd == "quit":
                        self._reply(conn, b"")
                        self.stop_event.set()
                        return
                    else:
                        self._reply(conn, b"")
            self.stop_event.set()

    def _reply(self, conn: socket.socket, extra: bytes) -> None:
        """Send monitor output plus the prompt, tolerating a closed client."""
        try:
            conn.sendall(extra + b"(qemu) ")
        except OSError:
            self.stop_event.set()

    def _write_ppm(self, path: str) -> bool:
        width, height = 64, 32
        out = bytearray(b"P6\n# mock screendump\n%d %d\n255\n"
                        % (width, height))
        for y in range(height):
            for x in range(width):
                out += bytes(((x * 4) % 256, (y * 8) % 256, 90))
        try:
            with open(path, "wb") as fh:
                fh.write(out)
            return True
        except OSError:
            return False

    def shutdown(self) -> None:
        self.stop_event.set()
        for srv in self.servers:
            try:
                srv.close()
            except OSError:
                pass


def _selftest_assert(cond: bool, label: str, failures: list[str]) -> None:
    if cond:
        print(f"  PASS  {label}")
    else:
        print(f"  FAIL  {label}")
        failures.append(label)


def cmd_selftest(args: argparse.Namespace) -> int:
    print("test_qemu selftest (mock serial + mock monitor)")
    failures: list[str] = []
    workdir = tempfile.mkdtemp(prefix="ferrum-selftest-")
    mock = MockQemu(os.path.join(workdir, "serial.sock"),
                    os.path.join(workdir, "monitor.sock"))
    link = None
    mon = None
    try:
        # --- pure helpers -------------------------------------------------
        ansi = b"\x1b[32mferrum:~#\x1b[0m \x1b[2Khi\r\n"
        stripped = strip_ansi(ansi)
        _selftest_assert(stripped == "ferrum:~# hi\n",
                         "ANSI/CRLF stripping", failures)

        prompt = compile_prompt(DEFAULT_PROMPT)
        _selftest_assert(bool(prompt.search("ferrum:~# \n")),
                         "default prompt regex matches mock prompt", failures)

        _selftest_assert(find_panic("KERNEL PANIC: no boot medium") is not None,
                         "panic marker detected", failures)
        _selftest_assert(find_panic("selftest: ok, panic handler armed") is None,
                         "lowercase 'panic handler' does not false-positive",
                         failures)

        # --- cases parser -------------------------------------------------
        cases_path = os.path.join(workdir, "cases.txt")
        with open(cases_path, "w", encoding="utf-8") as fh:
            fh.write(
                "# selftest cases\n"
                "\n"
                "help\n"
                "uname\n"
                "send:echo ping\n"
                "sleep:0.05\n"
                "run /bin/hello\n"
                "expect:Hello from FerrumOS\n"
                "run /bin/missing\n"
                "expect:command not found\n"
            )
        cases = parse_cases(cases_path)
        kinds = [c.kind for c in cases]
        _selftest_assert(kinds == ["command", "command", "send", "sleep",
                                   "command", "command"],
                         "cases parser handles comments/send/sleep/expect",
                         failures)
        _selftest_assert(cases[4].expects == ["Hello from FerrumOS"],
                         "expect: attaches to preceding command", failures)

        # --- mock guest end-to-end ---------------------------------------
        mock.start()
        link = SerialLink.connect(os.path.join(workdir, "serial.sock"),
                                  prompt, timeout=5.0)
        mon = Monitor.connect(os.path.join(workdir, "monitor.sock"),
                              timeout=5.0)
        matched, eof, boot = link.wait_for(prompt, 0, timeout=5.0)
        _selftest_assert(matched and "mock boot" in boot,
                         "boot banner + prompt over unix socket", failures)

        logged: list[str] = []
        results = execute_cases(link, cases, timeout=5.0, log=logged)
        statuses = [r.status for r in results]
        _selftest_assert(all(s in ("PASS", "SKIP") for s in statuses)
                         and "SKIP" in statuses,
                         f"all mock cases pass, sleep skipped ({statuses})",
                         failures)
        _selftest_assert(any("Hello from FerrumOS" in r.output
                             for r in results),
                         "expected output captured in transcript", failures)
        _selftest_assert(any("command not found" in r.output
                             for r in results),
                         "failure-path output still captured", failures)

        # --- screenshot path ---------------------------------------------
        shot = os.path.join(workdir, "shot.ppm")
        mon.screendump(shot)
        info = check_ppm(shot)
        _selftest_assert(info["width"] == 64 and info["height"] == 32,
                         "screendump PPM validated (64x32)", failures)
        _selftest_assert(info["colors"] >= 2 and info["nonblack"] > 0,
                         "screendump is non-uniform", failures)

        black = os.path.join(workdir, "black.ppm")
        with open(black, "wb") as fh:
            fh.write(b"P6\n8 8\n255\n" + b"\x00" * (8 * 8 * 3))
        try:
            check_ppm(black)
            _selftest_assert(False, "all-black PPM rejected", failures)
        except HarnessError:
            _selftest_assert(True, "all-black PPM rejected", failures)

        bad = os.path.join(workdir, "bad.ppm")
        with open(bad, "wb") as fh:
            fh.write(b"P3\n2 2\n255\n0 0 0\n")
        try:
            check_ppm(bad)
            _selftest_assert(False, "non-P6 PPM rejected", failures)
        except HarnessError:
            _selftest_assert(True, "non-P6 PPM rejected", failures)

        # --- monitor/quit -------------------------------------------------
        mon.quit()
        _selftest_assert(mock.shot_count == 1,
                         "monitor screendump reached mock QEMU", failures)
        _selftest_assert(not mock.errors, "mock QEMU reported no errors",
                         failures)
        mon.close()
        mon = None
        link.close()
        link = None

        # --- silent guest: prompt timeout must FAIL, not hang ------------
        silent_path = os.path.join(workdir, "silent.sock")
        silent_srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        silent_srv.bind(silent_path)
        silent_srv.listen(1)

        def serve_silent(srv):
            try:
                conn, _ = srv.accept()
            except OSError:
                return
            try:
                conn.recv(64)          # swallow the command, never answer
                time.sleep(3)
            finally:
                conn.close()

        t = threading.Thread(target=serve_silent, args=(silent_srv,),
                             daemon=True)
        t.start()
        silent = SerialLink.connect(silent_path, prompt, timeout=5.0)
        res = run_case(silent, Case("command", "uname", 1), timeout=0.5)
        silent.close()
        silent_srv.close()
        _selftest_assert(res.status == "FAIL" and "timeout" in res.note,
                         "missing prompt yields FAIL with timeout note",
                         failures)

        # --- panic in command output must FAIL ---------------------------
        panic_path = os.path.join(workdir, "panic.sock")
        panic_srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        panic_srv.bind(panic_path)
        panic_srv.listen(1)

        def serve_panic(srv):
            try:
                conn, _ = srv.accept()
            except OSError:
                return
            try:
                conn.recv(64)
                conn.sendall(b"KERNEL PANIC: division by zero at 0x100234\r\n"
                             b"\x1b[32mferrum:~#\x1b[0m ")
                time.sleep(1)
            finally:
                conn.close()

        t = threading.Thread(target=serve_panic, args=(panic_srv,),
                             daemon=True)
        t.start()
        panicking = SerialLink.connect(panic_path, prompt, timeout=5.0)
        pres = run_case(panicking, Case("command", "crash", 1), timeout=2.0)
        panicking.close()
        panic_srv.close()
        _selftest_assert(pres.status == "FAIL" and "PANIC" in pres.note,
                         "panic in command output fails the case", failures)

        # --- console closed by guest (shutdown) must PASS ----------------
        closed_path = os.path.join(workdir, "closed.sock")
        closed_srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        closed_srv.bind(closed_path)
        closed_srv.listen(1)

        def serve_closed(srv):
            try:
                conn, _ = srv.accept()
            except OSError:
                return
            try:
                conn.recv(64)
                conn.sendall(b"Powering off...\r\n")
                time.sleep(0.05)
            finally:
                conn.close()          # guest powered off: no final prompt

        t = threading.Thread(target=serve_closed, args=(closed_srv,),
                             daemon=True)
        t.start()
        closing = SerialLink.connect(closed_path, prompt, timeout=5.0)
        cres = run_case(closing, Case("command", "shutdown", 1), timeout=3.0)
        closing.close()
        closed_srv.close()
        _selftest_assert(cres.status == "PASS" and "closed" in cres.note,
                         "console close (shutdown) counts as success", failures)
    except Exception as exc:  # pragma: no cover - selftest diagnostics
        _selftest_assert(False, f"selftest raised {exc!r}", failures)
    finally:
        if mon is not None:
            mon.close()
        if link is not None:
            link.close()
        mock.shutdown()
        shutil.rmtree(workdir, ignore_errors=True)

    print("-" * 60)
    if failures:
        print(f"SELFTEST FAIL ({len(failures)} failed)")
        return 1
    print("SELFTEST PASS")
    return 0


# --------------------------------------------------------------------------
# argument parsing
# --------------------------------------------------------------------------

def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    p = argparse.ArgumentParser(
        description="Boot a FerrumOS image under QEMU and run serial test cases.",
        formatter_class=argparse.RawDescriptionHelpFormatter,
        epilog=("Cases file format"
                + __doc__.split("Cases file format", 1)[1]
                if "Cases file format" in __doc__ else None),
    )
    p.add_argument("--image", metavar="PATH",
                   help="raw disk image to boot (required unless --selftest)")
    p.add_argument("--mode", choices=("bios", "uefi"), default="bios",
                   help="firmware path (default: bios)")
    p.add_argument("--timeout", type=float, default=120.0, metavar="SECONDS",
                   help="per-step timeout for boot prompt / each command "
                        "(default: 120)")
    p.add_argument("--settle-quiet", type=float, default=0.35, metavar="SECONDS",
                   help="quiet window before each command (default: 0.35)")
    p.add_argument("--settle-limit", type=float, default=4.0, metavar="SECONDS",
                   help="maximum settle wait before each command (default: 4.0)")
    p.add_argument("--boot-timeout", type=float, default=None, metavar="SECONDS",
                   help="optional separate boot-prompt timeout (defaults to "
                        "--timeout); command timeouts stay at --timeout")
    p.add_argument("--log", metavar="PATH",
                   help="write the full transcript here "
                        "(default: build/qemu-test.log)")
    p.add_argument("--serial-log", metavar="PATH",
                   help="write the complete raw serial trace (ANSI-stripped) "
                        "to PATH")
    p.add_argument("--screenshot", metavar="PATH",
                   help="save the post-command framebuffer PPM here")
    p.add_argument("--commands", metavar="FILE", default=DEFAULT_CASES,
                   help=f"case list (default: {DEFAULT_CASES})")
    p.add_argument("--qemu", metavar="PATH", default="qemu-system-x86_64",
                   help="QEMU binary (default: qemu-system-x86_64)")
    p.add_argument("--accel", choices=("", "tcg", "kvm"),
                   default=os.environ.get("FERRUM_QEMU_ACCEL", ""),
                   help="accelerator: kvm uses -accel kvm -cpu host; tcg uses "
                        "the bounded TB cache; empty keeps the QEMU/wrapper "
                        "default (default: $FERRUM_QEMU_ACCEL)")
    p.add_argument("--memory", type=int, default=1024, metavar="MIB",
                   help="guest RAM in MiB (default: 1024)")
    p.add_argument("--keep", action="store_true",
                   help="keep temporary sockets/logs/screendumps")
    p.add_argument("--selftest", action="store_true",
                   help="run the harness self-test against a mock guest")
    p.add_argument("--prompt", default=DEFAULT_PROMPT, metavar="REGEX",
                   help="shell prompt regex (default: %(default)s)")
    args = p.parse_args(argv)

    if not args.selftest and not args.image:
        p.error("--image PATH is required (or use --selftest)")
    if args.timeout <= 0:
        p.error("--timeout must be positive")
    if args.memory <= 0:
        p.error("--memory must be positive")
    return args


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    if args.selftest:
        return cmd_selftest(args)
    return cmd_run(args)


if __name__ == "__main__":
    sys.exit(main())
