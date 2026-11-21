#!/usr/bin/env python3
"""FerrumOS xHCI / USB HID end-to-end test (QEMU TCG).

Boots a copy of the BIOS image with a QEMU xHCI controller and one HID
keyboard plus one HID mouse forced onto the xHCI bus:

    -device qemu-xhci,id=xhci
    -device usb-kbd,bus=xhci.0
    -device usb-mouse,bus=xhci.0

It then checks the machine-readable evidence the kernel prints, runs
``/bin/inputtest`` in the background, injects arrow keys and relative mouse
movement/buttons through the HMP monitor, and asserts that both the kernel's
per-device HID report counters and inputtest observe the events.

A second boot without any USB controller proves the normal boot path still
reaches the shell and that the ``usb`` command reports the missing hardware
honestly instead of hanging.

Checks:
  * boot log contains ``xhci: controller X.Y`` and both HID ready lines
  * ``usb`` prints controller version, port count/slots and each device's
    address, port, VID:PID, class and HID type
  * ``usb`` per-device ``events=`` counters increase after injected input
  * inputtest reports USB key releases (``scan=0 pressed=0``; serial input
    never emits releases and PS/2 uses non-zero scancodes)
  * inputtest reports the exact relative deltas with the HID Y axis inverted
    and at least one button press
  * ``INPUTTEST OK``
  * no-USB boot: shell prompt, ``usb`` says ``no xHCI controller``, ``uname``
    still works and no panic marker appears

Everything is logged under build/:
    build/usb-bios.log              full serial transcript and evidence
    build/usb-bios.ppm              QEMU screendump
    build/usb-bios-no-usb.log       transcript of the no-USB boot

Per-boot QEMU stderr is kept in the temporary work directory (use --keep to
preserve it).

Usage:
    python3 tests/usb/usb_test.py --image build/ferrum-bios.img
    python3 tests/usb/usb_test.py --keep --skip-no-usb
"""

from __future__ import annotations

import argparse
import os
import re
import select
import shutil
import signal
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
HID_READY_RE = re.compile(r"usb: HID (keyboard|mouse|tablet) ready", re.IGNORECASE)
EVENTS_RE = re.compile(r"events=(\d+)")


class TestError(Exception):
    pass


def strip_ansi(data: bytes | str) -> str:
    if isinstance(data, str):
        data = data.encode("utf-8", "replace")
    text = ANSI_RE.sub(b"", data)
    text = text.replace(b"\r\n", b"\n").replace(b"\r", b"\n")
    return text.decode("utf-8", "replace")


def connect_unix(path: str, timeout: float = 20.0) -> socket.socket:
    deadline = time.monotonic() + timeout
    last = None
    while time.monotonic() < deadline:
        sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        try:
            sock.connect(path)
            sock.setblocking(False)
            return sock
        except OSError as exc:
            last = exc
            sock.close()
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
        try:
            readable, _, _ = select.select([self.sock], [], [], timeout)
        except (OSError, ValueError):
            self.eof = True
            return False
        if not readable:
            return False
        try:
            data = self.sock.recv(65536)
        except (BlockingIOError, OSError):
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
            match = regex.search(text, start)
            if match:
                return match, text
            if time.monotonic() >= deadline:
                return None, text
            if not self.pump(min(0.2, max(0.01, deadline - time.monotonic()))):
                if self.eof:
                    return None, text
                time.sleep(0.01)

    def send(self, line: str) -> None:
        self.sock.sendall(line.encode("utf-8", "replace") + b"\r")

    def send_raw(self, data: bytes) -> None:
        self.sock.sendall(data)

    def run(self, line: str, timeout: float = 60.0, prompt: str = PROMPT):
        start = len(self.text())
        self.send(line)
        match, full = self.wait_for(prompt, timeout, start)
        if match is None:
            raise TestError(f"timeout waiting for prompt after {line!r}")
        return full[start:match.start()]


class Monitor:
    def __init__(self, sock: socket.socket):
        self.sock = sock
        self.buf = b""
        # Consume the QEMU monitor greeting so the first command's output is
        # not mistaken for it.
        try:
            self._read_until_prompt(5.0)
        except TestError:
            pass

    def _read_until_prompt(self, timeout: float = 20.0) -> str:
        deadline = time.monotonic() + timeout
        while b"(qemu)" not in self.buf:
            if time.monotonic() >= deadline:
                raise TestError(f"monitor timeout; tail={strip_ansi(self.buf[-300:])!r}")
            readable, _, _ = select.select([self.sock], [], [], 0.2)
            if not readable:
                continue
            try:
                data = self.sock.recv(65536)
            except OSError as exc:
                raise TestError(f"monitor read failed: {exc}") from exc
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

    def key(self, name: str) -> None:
        self.command(f"sendkey {name}")

    def mouse_move(self, dx: int, dy: int) -> None:
        self.command(f"mouse_move {dx} {dy}")

    def mouse_button(self, mask: int) -> None:
        self.command(f"mouse_button {mask}")

    def screendump(self, path: str) -> None:
        try:
            self._read_until_prompt(1.0)
        except TestError:
            pass
        self.command(f"screendump {os.path.abspath(path)}", 30.0)
        deadline = time.monotonic() + 10.0
        while time.monotonic() < deadline:
            if os.path.exists(path) and os.path.getsize(path) > 16:
                time.sleep(0.15)
                return
            time.sleep(0.05)
        raise TestError(f"screendump did not produce {path}")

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
    if len(tokens) < 4:
        raise TestError(f"{path}: malformed PPM header")
    try:
        width, height = int(tokens[1]), int(tokens[2])
    except ValueError as exc:
        raise TestError(f"{path}: bad PPM dimensions") from exc
    if width < 320 or height < 200:
        raise TestError(f"{path}: suspicious framebuffer {width}x{height}")
    return width, height


def build_qemu_cmd(
    image: str,
    mode: str,
    serial_path: str,
    monitor_path: str,
    ovmf_vars: str,
    usb: bool,
) -> list[str]:
    cmd = [
        QEMU,
        "-M", "q35",
        "-cpu", "max",
        "-m", "1024",
        "-smp", "1",
        "-display", "none",
        "-no-reboot",
        "-nic", "user,model=e1000",
        "-vga", "std",
        "-serial", f"unix:{serial_path},server=on,wait=on",
        "-monitor", f"unix:{monitor_path},server=on,wait=off",
    ]
    if usb:
        cmd += [
            "-device", "qemu-xhci,id=xhci",
            "-device", "usb-kbd,bus=xhci.0",
            "-device", "usb-mouse,bus=xhci.0",
        ]
    if mode == "uefi":
        if not os.path.exists(OVMF_CODE) or not os.path.exists(OVMF_VARS):
            raise TestError("OVMF firmware not found (install ovmf/edk2-ovmf)")
        shutil.copyfile(OVMF_VARS, ovmf_vars)
        cmd += [
            "-drive", f"if=pflash,format=raw,readonly=on,file={OVMF_CODE}",
            "-drive", f"if=pflash,format=raw,file={ovmf_vars}",
        ]
    cmd += ["-drive", f"file={image},format=raw,if=ide"]
    return cmd


class Boot:
    """One QEMU boot: process, serial link, monitor link."""

    def __init__(self, args, workdir: str, image: str, usb: bool, tag: str):
        self.args = args
        self.workdir = workdir
        self.image = image
        self.usb = usb
        self.tag = tag
        self.proc: subprocess.Popen | None = None
        self.serial: Serial | None = None
        self.monitor: Monitor | None = None
        self.qemu_log_path = os.path.join(workdir, f"qemu-{tag}.log")
        self.qemu_fh = None

    def __enter__(self):
        serial_path = os.path.join(self.workdir, f"serial-{self.tag}.sock")
        monitor_path = os.path.join(self.workdir, f"monitor-{self.tag}.sock")
        ovmf_vars = os.path.join(self.workdir, "OVMF_VARS.fd")
        for stale in (serial_path, monitor_path):
            try:
                os.unlink(stale)
            except FileNotFoundError:
                pass
        cmd = build_qemu_cmd(
            self.image, self.args.mode, serial_path, monitor_path,
            ovmf_vars, self.usb,
        )
        self.qemu_fh = open(self.qemu_log_path, "wb")
        self.proc = subprocess.Popen(
            cmd, stdin=subprocess.DEVNULL, stdout=self.qemu_fh,
            stderr=subprocess.STDOUT, start_new_session=True,
        )
        try:
            serial_sock = connect_unix(serial_path, 20.0)
            self.serial = Serial(serial_sock)
            monitor_sock = connect_unix(monitor_path, 20.0)
            self.monitor = Monitor(monitor_sock)
        except TestError:
            err = ""
            try:
                with open(self.qemu_log_path, "r", errors="replace") as fh:
                    err = fh.read()[-2000:]
            except OSError:
                pass
            raise TestError(f"QEMU did not open its sockets; stderr:\n{err}")
        return self

    def __exit__(self, exc_type, exc, tb):
        try:
            if self.monitor is not None:
                self.monitor.quit()
        except OSError:
            pass
        if self.proc is not None:
            deadline = time.monotonic() + 5.0
            while time.monotonic() < deadline and self.proc.poll() is None:
                time.sleep(0.1)
            if self.proc.poll() is None:
                try:
                    os.killpg(self.proc.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
            try:
                self.proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                pass
        if self.qemu_fh is not None:
            self.qemu_fh.close()
        if self.monitor is not None:
            self.monitor.sock.close()
        if self.serial is not None:
            self.serial.sock.close()

    def boot_to_shell(self, timeout: float) -> str:
        assert self.serial is not None
        match, text = self.serial.wait_for(PROMPT, timeout)
        if match is None:
            raise TestError(f"boot prompt timeout after {timeout:.0f}s")
        panic = PANIC_RE.search(text)
        if panic:
            raise TestError(f"panic during boot: {panic.group(0)}")
        return text[:match.end()]


def parse_usb_info(text: str) -> dict:
    """Extract the controller line and per-device event counts."""
    info = {
        "controller": "",
        "ports": None,
        "slots": None,
        "devices": {},
        "events": [],
        "lines": [],
    }
    for raw in text.splitlines():
        line = raw.strip()
        if "xhci: controller" in line:
            info["controller"] = line
            m = re.search(r"(\d+) ports", line)
            if m:
                info["ports"] = int(m.group(1))
            m = re.search(r"(\d+) slots", line)
            if m:
                info["slots"] = int(m.group(1))
        if line.startswith("usb: ") and "device(s)" in line:
            info["lines"].append(line)
        for kind in ("HID keyboard", "HID mouse", "HID tablet"):
            if kind in line:
                m = EVENTS_RE.search(line)
                if m:
                    info["devices"][kind] = int(m.group(1))
                    info["lines"].append(line)
    return info


def wait_for_usb_info(serial: Serial, start: int, timeout: float) -> dict:
    deadline = time.monotonic() + timeout
    while True:
        text = serial.text()
        info = parse_usb_info(text[start:])
        if info["controller"] and len(info["devices"]) >= 2:
            return info
        if time.monotonic() >= deadline:
            raise TestError("timeout waiting for the usb command device table")
        if not serial.pump(min(0.2, max(0.01, deadline - time.monotonic()))):
            if serial.eof:
                raise TestError("serial closed while waiting for the usb command")
            time.sleep(0.01)


def select_hid_mouse(monitor: Monitor) -> str | None:
    text = strip_ansi(monitor.command("info mice"))
    for line in text.splitlines():
        if "Mouse #" in line and re.search(r"(HID|USB).*Mouse|Mouse.*(HID|USB)", line):
            match = re.search(r"Mouse #(\d+)", line)
            if match:
                monitor.command(f"mouse_set {match.group(1)}")
                return line.strip()
    return None


def run_usb_boot(args, workdir: str, transcript: list[str], failures: list[str]) -> None:
    image = os.path.join(workdir, "usb.img")
    shutil.copyfile(args.image, image)
    with Boot(args, workdir, image, usb=True, tag="usb") as boot:
        assert boot.serial is not None and boot.monitor is not None
        serial, monitor = boot.serial, boot.monitor
        boot_text = boot.boot_to_shell(args.boot_timeout)
        transcript.append("### USB boot log\n" + boot_text)
        print("usb_test: booted with qemu-xhci, usb-kbd and usb-mouse")

        if "xhci: controller" not in boot_text:
            failures.append("boot log has no 'xhci: controller' line")
        if not re.search(r"xhci: controller \d+\.\d+", boot_text):
            failures.append("boot log does not report the xHCI controller version")
        ready = HID_READY_RE.findall(boot_text)
        kinds = {k.lower() for k in ready}
        if "keyboard" not in kinds:
            failures.append("boot log has no 'usb: HID keyboard ready'")
        if "mouse" not in kinds:
            failures.append("boot log has no 'usb: HID mouse ready'")

        # ---- controller and device table --------------------------------
        out = serial.run("usb", args.cmd_timeout)
        transcript.append("\n### command: usb (before input)\n" + out)
        before = parse_usb_info(out)
        for line in before["lines"]:
            transcript.append("  evidence: " + line.strip())
        if not before["controller"]:
            failures.append("usb: controller summary missing")
        if before["ports"] is None or before["slots"] is None:
            failures.append("usb: port count or slot count missing")
        for kind in ("HID keyboard", "HID mouse"):
            if kind not in before["devices"]:
                failures.append(f"usb: no '{kind}' device line with events=")
        # Device lines must carry address, port, VID:PID and class.
        device_re = re.compile(
            r"addr \d+ port \d+ \S+ [0-9a-f]{4}:[0-9a-f]{4} "
            r"class [0-9a-f]{2}/[0-9a-f]{2}/[0-9a-f]{2}"
        )
        for kind in ("keyboard", "mouse"):
            found = any(
                device_re.search(line) and f"hid {kind}" in line.lower()
                for line in out.splitlines()
            )
            if not found:
                failures.append(f"usb: {kind} line is missing addr/port/VID:PID/class")
        print(
            "usb_test: "
            + (before["controller"] or "controller summary missing")
        )
        for kind, count in sorted(before["devices"].items()):
            print(f"usb_test: {kind}: {count} HID reports")

        # ---- make QEMU route relative motion to the USB mouse -----------
        mouse_line = select_hid_mouse(monitor)
        transcript.append(f"\n### info mice: {mouse_line or 'no HID mouse handler'}")
        if mouse_line:
            print(f"usb_test: {mouse_line}")

        # ---- inputtest and injected input -------------------------------
        start = len(serial.text())
        serial.send("spawn /bin/inputtest")
        match, full = serial.wait_for(r"inputtest: listening", args.cmd_timeout, start)
        if match is None:
            failures.append("inputtest did not start (no 'listening' line)")
            return
        transcript.append("\n### spawn /bin/inputtest\n" + full[start:])

        keys = ("up", "down", "left")
        moves = ((40, 20), (-25, -10), (30, 5))
        for name in keys:
            monitor.key(name)
            time.sleep(0.35)
        for dx, dy in moves:
            monitor.mouse_move(dx, dy)
            time.sleep(0.35)
        monitor.mouse_button(1)
        time.sleep(0.25)
        monitor.mouse_button(0)
        time.sleep(0.8)
        print("usb_test: injected 3 keys, 3 relative moves and a left click")

        # Read the counters while inputtest is still draining reports.  The
        # shell prompt is available (spawn, not run), so this is safe.
        info_start = len(serial.text())
        serial.send("usb")
        after = wait_for_usb_info(serial, info_start, args.cmd_timeout)
        transcript.append("\n### command: usb (after input)\n")
        for line in after["lines"]:
            transcript.append("  evidence: " + line.strip())
            print("usb_test: " + line.strip())

        for kind in ("HID keyboard", "HID mouse"):
            if kind not in after["devices"]:
                failures.append(f"usb after input: no {kind} event counter")
                continue
            old = before["devices"].get(kind, 0)
            new = after["devices"][kind]
            if new <= old:
                failures.append(
                    f"usb {kind} report counter did not increase ({old} -> {new})"
                )
            else:
                print(f"usb_test: {kind} reports {old} -> {new}")

        match, full = serial.wait_for(r"INPUTTEST (?:OK|EMPTY)", args.input_timeout, start)
        if match is None:
            failures.append("inputtest did not finish with INPUTTEST OK/EMPTY")
            transcript.append("\n### inputtest tail\n" + full[-3000:])
            return
        chunk = full[start:match.end()]
        transcript.append("\n### inputtest output\n" + chunk)
        if "INPUTTEST OK" not in chunk:
            failures.append("inputtest reported no events (INPUTTEST EMPTY)")

        # USB key *releases* are the discriminating evidence: serial input
        # synthesizes only presses with scan=0, and PS/2 uses real scancodes.
        usb_release = re.search(r"key code=\d+ scan=0 pressed=0", chunk)
        if not usb_release:
            failures.append("inputtest saw no USB key release (scan=0 pressed=0)")
        else:
            print("usb_test: inputtest saw USB key press/release reports")

        mouse_lines = re.findall(
            r"mouse dx=(-?\d+) dy=(-?\d+) buttons=(\d+)", chunk
        )
        parsed = [(int(dx), int(dy), int(btn)) for dx, dy, btn in mouse_lines]
        expected = [(dx, -dy) for dx, dy in moves]
        matched = sum(1 for want in expected if want in [(x, y) for x, y, _ in parsed])
        nonzero = any(dx != 0 or dy != 0 for dx, dy, _ in parsed)
        button = any(btn != 0 for _, _, btn in parsed)
        if not nonzero:
            failures.append("inputtest saw no relative mouse movement")
        if matched < 2:
            failures.append(
                f"inputtest USB mouse deltas do not match HID Y inversion "
                f"(matched {matched}/3 of {expected}, saw {parsed})"
            )
        if not button:
            failures.append("inputtest saw no mouse button press")
        for line in chunk.splitlines():
            if line.startswith("mouse ") or line.startswith("inputtest:") or "INPUTTEST" in line:
                transcript.append("  evidence: " + line.strip())

        # ---- screenshot --------------------------------------------------
        try:
            monitor.screendump(args.screenshot)
            width, height = check_ppm(args.screenshot)
            transcript.append(f"\n### screenshot: {args.screenshot} ({width}x{height})")
        except (TestError, OSError) as exc:
            failures.append(f"screendump failed: {exc}")

        # Ask the guest to power off, then let __exit__ reap it.
        try:
            serial.send("shutdown")
        except OSError:
            pass
        deadline = time.monotonic() + 5.0
        while time.monotonic() < deadline and boot.proc.poll() is None:
            time.sleep(0.1)


def run_no_usb_boot(args, workdir: str, transcript: list[str], failures: list[str]) -> None:
    image = os.path.join(workdir, "no-usb.img")
    shutil.copyfile(args.image, image)
    log_path = args.no_usb_log or os.path.join(ROOT, "build", "usb-no-usb.log")
    with Boot(args, workdir, image, usb=False, tag="no-usb") as boot:
        assert boot.serial is not None
        serial = boot.serial
        boot_text = boot.boot_to_shell(args.boot_timeout)
        transcript.append("### no-USB boot log\n" + boot_text)
        print("usb_test: booted without USB devices")
        if "usb: no xHCI controller" not in boot_text:
            failures.append("no-USB boot log does not report a missing xHCI controller")
        out = serial.run("usb", args.cmd_timeout)
        transcript.append("\n### command: usb (no controller)\n" + out)
        if "usb: no xHCI controller" not in out:
            failures.append("no-USB 'usb' command did not report 'no xHCI controller'")
        else:
            print("usb_test: no-USB 'usb' command reports no xHCI controller")
        out = serial.run("uname", args.cmd_timeout)
        transcript.append("\n### command: uname\n" + out)
        if "FerrumOS" not in out:
            failures.append("no-USB boot: shell 'uname' command failed")
        try:
            serial.send("shutdown")
        except OSError:
            pass
        deadline = time.monotonic() + 5.0
        while time.monotonic() < deadline and boot.proc.poll() is None:
            time.sleep(0.1)
    try:
        with open(log_path, "w", encoding="utf-8") as fh:
            fh.write("\n".join(transcript))
    except OSError:
        pass


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(
        description=__doc__,
        formatter_class=argparse.RawDescriptionHelpFormatter,
    )
    parser.add_argument("--image", default=os.path.join(ROOT, "build", "ferrum-bios.img"))
    parser.add_argument("--mode", choices=("bios", "uefi"), default="bios")
    parser.add_argument("--log", default=None)
    parser.add_argument("--screenshot", default=None)
    parser.add_argument("--no-usb-log", default=None)
    parser.add_argument("--boot-timeout", type=float, default=300.0)
    parser.add_argument("--cmd-timeout", type=float, default=60.0)
    parser.add_argument("--input-timeout", type=float, default=120.0)
    parser.add_argument("--skip-no-usb", action="store_true",
                        help="skip the second, no-USB boot check")
    parser.add_argument("--keep", action="store_true", help="keep the temp workdir")
    args = parser.parse_args(argv)

    log_path = args.log or os.path.join(ROOT, "build", f"usb-{args.mode}.log")
    args.screenshot = args.screenshot or os.path.join(ROOT, "build", f"usb-{args.mode}.ppm")
    args.no_usb_log = args.no_usb_log or os.path.join(ROOT, "build", f"usb-{args.mode}-no-usb.log")
    for path in (log_path, args.screenshot, args.no_usb_log):
        os.makedirs(os.path.dirname(os.path.abspath(path)) or ".", exist_ok=True)

    if not os.path.exists(args.image):
        print(f"usb_test: image not found: {args.image}", file=sys.stderr)
        return 2

    workdir = tempfile.mkdtemp(prefix=f"ferrum-usb-{args.mode}-")
    transcript: list[str] = []
    failures: list[str] = []
    try:
        transcript.append("### arguments: " + " ".join(sys.argv))
        run_usb_boot(args, workdir, transcript, failures)
        if not args.skip_no_usb:
            run_no_usb_boot(args, workdir, transcript, failures)
    except (TestError, OSError) as exc:
        failures.append(str(exc))
    finally:
        try:
            with open(log_path, "w", encoding="utf-8") as fh:
                fh.write("\n".join(transcript) + "\n")
        except OSError as exc:
            print(f"usb_test: cannot write log: {exc}", file=sys.stderr)
        if args.keep:
            print(f"usb_test: workdir {workdir}")
        else:
            shutil.rmtree(workdir, ignore_errors=True)

    print()
    if failures:
        for failure in failures:
            print(f"usb_test: FAIL: {failure}")
        print(f"usb_test: log {log_path}")
        return 1
    print("usb_test: PASS")
    print(f"usb_test: log {log_path}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
