#!/usr/bin/env python3
"""FerrumOS IOAPIC + PCI MSI/MSI-X interrupt test (QEMU, TCG).

The test boots a q35 machine with an NVMe controller and checks:

1. MADT IOAPIC discovery/masking and the ISA IRQ1/4/12 redirection routes.
2. The allocated-vector IDT path and EOI bookkeeping via `irq test` (self-IPI).
3. NVMe MSI-X is enabled and `nvme selftest`/read/write completions advance the
   vector counter while the controller queue is interrupt-driven.
4. `nvme irq off` masks MSI-X and the polled fallback still completes commands;
   `nvme irq on` reprograms and re-enables the vector.
5. `irq poll` moves IRQ1/4/12 back to the 8259 PIC and `irq legacy` restores
   the IOAPIC route (serial input proves the polled path stays usable).
6. A second boot without an NVMe device is a clean diagnostic: IOAPIC routing
   and `irq test` still work and no MSI vector is allocated.
7. A PS/2 `sendkey` event proves IRQ1 is delivered through the IOAPIC (the
   IRQ12 route is reported; mouse movement is logged as a diagnostic because
   QEMU's PS/2 mouse only streams after the guest enables it).

The exact QEMU command line is written to the log.  Exit status is 0 only when
every requested check passes.

Usage:
    python3 tests/irq/irq_test.py --image build/ferrum-bios.img
    python3 tests/irq/irq_test.py --mode both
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
PROMPT = r"(?m)^ferrum:.*[#$>] ?$"
ANSI_RE = re.compile(
    rb"(?:\x1b\[[0-?]*[ -/]*[@-~]"
    rb"|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)"
    rb"|\x1b[@-Z\\-_]"
    rb"|\x1b)"
)
PANIC_RE = re.compile(r"KERNEL PANIC|EXCEPTION [0-9]|triple fault", re.IGNORECASE)
SIGNATURE = b"NVME-DISK-OK"
SCRATCH_MB = 16
OVMF_CODE = "/usr/share/edk2/x64/OVMF_CODE.4m.fd"
OVMF_VARS = "/usr/share/edk2/x64/OVMF_VARS.4m.fd"


class TestError(Exception):
    pass


class SerialTimeout(TestError):
    pass


def strip_ansi(data: bytes) -> str:
    text = ANSI_RE.sub(b"", data)
    text = text.replace(b"\r\n", b"\n").replace(b"\r", b"\n")
    return text.decode("utf-8", "replace")


def connect_unix(path: str, timeout: float = 20.0) -> socket.socket:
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

    def pump(self, timeout: float) -> None:
        if self.eof:
            return
        r, _, _ = select.select([self.sock], [], [], timeout)
        if not r:
            return
        try:
            data = self.sock.recv(65536)
        except BlockingIOError:
            return
        except OSError:
            self.eof = True
            return
        if not data:
            self.eof = True
            return
        self.buf.extend(data)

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
            self.pump(min(0.2, max(0.01, deadline - time.monotonic())))

    def send(self, line: str) -> None:
        self.sock.sendall(line.encode("utf-8", "replace") + b"\r")

    def run(self, line: str, timeout: float) -> str:
        text = self.text()
        start = len(text)
        self.send(line)
        m, full = self.wait_for(PROMPT, timeout, start)
        if m is None:
            raise SerialTimeout(f"timeout waiting for prompt after {line!r}")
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

    def quit(self) -> None:
        try:
            self.sock.sendall(b"quit\n")
        except OSError:
            pass


def build_qemu_cmd(image: str, serial_path: str, monitor_path: str,
                   nvme_image: str | None, mode: str,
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
    if mode == "uefi":
        if not os.path.exists(OVMF_CODE) or not os.path.exists(OVMF_VARS):
            raise TestError("OVMF firmware not found (install ovmf/edk2-ovmf)")
        shutil.copyfile(OVMF_VARS, ovmf_vars)
        cmd += [
            "-drive", f"if=pflash,format=raw,readonly=on,file={OVMF_CODE}",
            "-drive", f"if=pflash,format=raw,file={ovmf_vars}",
        ]
    cmd += ["-drive", f"file={image},format=raw,if=ide"]
    if nvme_image is not None:
        cmd += [
            "-drive", f"file={nvme_image},format=raw,if=none,id=nvme0",
            "-device", "nvme,drive=nvme0,serial=FERRUM01",
        ]
    return cmd


class Boot:
    def __init__(self, image: str, nvme_image: str | None, workdir: str,
                 tag: str, mode: str):
        self.tag = tag
        self.mode = mode
        self.serial_path = os.path.join(workdir, f"{tag}-serial.sock")
        self.monitor_path = os.path.join(workdir, f"{tag}-monitor.sock")
        self.ovmf_vars = os.path.join(workdir, f"{tag}-OVMF_VARS.4m.fd")
        self.qemu_log_path = os.path.join(ROOT, "build", f"irq-{tag}.qemu.log")
        os.makedirs(os.path.dirname(self.qemu_log_path), exist_ok=True)
        self.qemu_log = open(self.qemu_log_path, "wb")
        self.boot_text = ""
        self.session_log: list[str] = []
        self.cmd = build_qemu_cmd(image, self.serial_path, self.monitor_path,
                                  nvme_image, mode, self.ovmf_vars)
        self.proc = subprocess.Popen(
            self.cmd, stdin=subprocess.DEVNULL, stdout=self.qemu_log,
            stderr=subprocess.STDOUT, start_new_session=True)
        try:
            self.serial = Serial(connect_unix(self.serial_path, 30.0))
            self.monitor = Monitor(connect_unix(self.monitor_path, 30.0))
        except TestError:
            err = ""
            try:
                with open(self.qemu_log_path, "r", errors="replace") as fh:
                    err = fh.read()[-2000:]
            except OSError:
                pass
            self.close()
            raise TestError(f"QEMU did not open its sockets; stderr:\n{err}")

    def wait_for_shell(self, timeout: float) -> str:
        m, text = self.serial.wait_for(PROMPT, timeout)
        if m is None:
            raise SerialTimeout("timeout waiting for the FerrumOS shell prompt")
        self.boot_text = text[:m.start()]
        return self.boot_text

    def run(self, line: str, timeout: float) -> str:
        out = self.serial.run(line, timeout)
        self.session_log.append(f"$ {line}\n{out}")
        return out

    def send_key(self, key: str, settle: float = 0.35) -> None:
        self.monitor.command(f"sendkey {key}")
        time.sleep(settle)

    def mouse_move(self, dx: int, dy: int, settle: float = 0.35) -> None:
        self.monitor.command(f"mouse_move {dx} {dy}")
        time.sleep(settle)

    def poweroff(self, timeout: float = 90.0) -> None:
        if self.proc.poll() is not None:
            return
        try:
            self.serial.send("shutdown")
        except OSError:
            pass
        try:
            self.proc.wait(timeout=timeout)
            return
        except subprocess.TimeoutExpired:
            pass
        try:
            self.monitor.quit()
        except OSError:
            pass
        try:
            self.proc.wait(timeout=15.0)
        except subprocess.TimeoutExpired:
            self._kill()

    def _kill(self) -> None:
        try:
            os.killpg(self.proc.pid, signal.SIGKILL)
        except OSError:
            pass

    def close(self) -> None:
        if self.proc.poll() is None:
            self._kill()
            try:
                self.proc.wait(timeout=10.0)
            except subprocess.TimeoutExpired:
                pass
        try:
            self.serial.sock.close()
        except (AttributeError, OSError):
            pass
        try:
            self.monitor.sock.close()
        except (AttributeError, OSError):
            pass
        self.qemu_log.flush()
        self.qemu_log.close()
        try:
            with open(os.path.join(ROOT, "build", f"irq-{self.tag}.log"),
                      "w", encoding="utf-8") as fh:
                fh.write("### qemu: " + " ".join(self.cmd) + "\n")
                fh.write("### boot output\n")
                fh.write(self.boot_text)
                fh.write("\n### commands\n")
                fh.write("\n".join(self.session_log))
                fh.write("\n")
        except OSError:
            pass


def make_scratch(path: str) -> None:
    with open(path, "wb") as fh:
        fh.truncate(SCRATCH_MB * 1024 * 1024)
        fh.seek(512)
        fh.write(SIGNATURE + b"\n")
        fh.flush()
        os.fsync(fh.fileno())


def expect(regex: str, text: str, label: str, failures: list[str]) -> bool:
    if re.search(regex, text, re.MULTILINE) is None:
        failures.append(f"{label}: pattern not found: {regex}")
        return False
    return True


def parse_int(regex: str, text: str, label: str, failures: list[str]) -> int | None:
    m = re.search(regex, text, re.MULTILINE)
    if m is None:
        failures.append(f"{label}: pattern not found: {regex}")
        return None
    try:
        return int(m.group(1))
    except (IndexError, ValueError):
        failures.append(f"{label}: unparseable value in {regex}")
        return None


def parse_dump(text: str) -> bytes:
    out = bytearray()
    for line in text.splitlines():
        m = re.match(r"^([0-9a-f]{8})  ((?:[0-9a-f]{2} ){16})", line)
        if not m:
            continue
        out.extend(int(tok, 16) for tok in m.group(2).split())
    return bytes(out)


def host_verify(path: str, failures: list[str]) -> None:
    try:
        with open(path, "rb") as fh:
            fh.seek(0)
            lba0 = fh.read(512)
            fh.seek(512)
            lba1 = fh.read(512)
            fh.seek(1024)
            lba2 = fh.read(512)
    except OSError as exc:
        failures.append(f"host: cannot read scratch image: {exc}")
        return
    if lba1[:len(SIGNATURE)] != SIGNATURE:
        failures.append("host: LBA 1 signature was modified")
    if any(lba0):
        failures.append("host: LBA 0 was modified (must never be written)")
    if len(lba2) != 512 or set(lba2) != {0x5a}:
        failures.append(
            f"host: LBA 2 is not 512 bytes of 0x5a (unique={sorted(set(lba2))})")


def check_boot_routes(text: str, failures: list[str]) -> None:
    expect(r"irq: IOAPIC0 id \d+ at 0x[0-9a-f]+ ver 0x[0-9a-f]+, "
           r"\d+ entries masked", text, "boot IOAPIC", failures)
    expect(r"irq: IOAPIC0 irq1 -> gsi1 vec 0x21 active-high edge",
           text, "boot IRQ1 route", failures)
    expect(r"irq: IOAPIC0 irq4 -> gsi4 vec 0x24 active-high edge",
           text, "boot IRQ4 route", failures)
    expect(r"irq: IOAPIC0 irq12 -> gsi12 vec 0x2c active-high edge",
           text, "boot IRQ12 route", failures)
    expect(r"irq: legacy IOAPIC routing on, PIT on PIC/ExtINT \(3 IOAPIC route",
           text, "boot irq summary", failures)
    expect(r"nvme: MSI-X enabled on vector 0x60 \(dest LAPIC \d+\)",
           text, "boot NVMe MSI-X", failures)


def check_irq_state(out: str, failures: list[str], label: str,
                    want_mode: str = "legacy") -> None:
    expect(rf"irq: mode={want_mode} msi_vectors=\d+ eoi=\d+", out,
           f"{label}: summary", failures)
    expect(r"ioapic0: id=\d+ base=0x[0-9a-f]+ gsi_base=0 ver=0x[0-9a-f]+ "
           r"entries=\d+ masked=\d+", out, f"{label}: ioapic", failures)
    expect(r"lapic: id=\d+ base=0x[0-9a-f]+ svr=0x[0-9a-f]+ tpr=0x[0-9a-f]+ "
           r"isr=0x00000000 irr=0x[0-9a-f]+ eoi=\d+", out,
           f"{label}: lapic isr clear", failures)


def boot_and_check_nvme(image: str, scratch: str, workdir: str, mode: str,
                        boot_timeout: float, cmd_timeout: float,
                        failures: list[str]) -> None:
    make_scratch(scratch)
    boot = Boot(image, scratch, workdir, f"{mode}-with", mode)
    try:
        text = boot.wait_for_shell(boot_timeout)
        check_boot_routes(text, failures)
        if PANIC_RE.search(text):
            failures.append("boot: panic marker in boot output")

        out = boot.run("irq", cmd_timeout)
        check_irq_state(out, failures, "initial irq")
        expect(r"irq: irq\s+1 gsi\s+1 vec 0x21 active-high edge "
               r"src=ioapic count=\d+", out, "initial IRQ1 source", failures)
        expect(r"irq: irq\s+4 gsi\s+4 vec 0x24 active-high edge "
               r"src=ioapic count=\d+", out, "initial IRQ4 source", failures)
        expect(r"irq: irq\s+12 gsi\s+12 vec 0x2c active-high edge "
               r"src=ioapic count=\d+", out, "initial IRQ12 source", failures)
        expect(r"msi: vec 0x60 nvme\s+count=\d+", out,
               "initial NVMe vector", failures)

        test = boot.run("irq test", cmd_timeout)
        expect(r"irq test: entry if=1", test, "self-IPI IF=1", failures)
        expect(r"irq test: self-IPI vec 0x7e count=[1-9]\d* \(delta [1-9]\d*\)",
               test, "self-IPI delivered", failures)
        expect(r"isr=0x00000000", test, "self-IPI EOI", failures)

        boot.run("irq reset", cmd_timeout)
        ok = boot.run("nvme selftest", cmd_timeout)
        expect(r"^NVME SELFTEST OK$", ok, "MSI-X selftest", failures)
        read1 = boot.run("nvme read 1 1", cmd_timeout)
        expect(r"4e 56 4d 45 2d 44 49 53 4b 2d 4f 4b", read1,
               "MSI-X read LBA 1", failures)
        write = boot.run("nvme write 2 0x5a", cmd_timeout)
        expect(r"wrote 1 block \(0x5a repeated\) at lba 2", write,
               "MSI-X write LBA 2", failures)
        read2 = boot.run("nvme read 2 1", cmd_timeout)
        data = parse_dump(read2)
        if len(data) < 128 or set(data[:128]) != {0x5a}:
            failures.append("MSI-X readback: expected 128 bytes of 0x5a")
        for chunk in (ok, read1, write, read2):
            if "timed out" in chunk.lower() or "timeout" in chunk.lower():
                failures.append("NVMe command reported a timeout during MSI-X")

        out = boot.run("irq", cmd_timeout)
        check_irq_state(out, failures, "post-NVMe irq")
        msi = parse_int(r"msi: vec 0x60 nvme\s+count=(\d+)", out,
                        "post-NVMe MSI count", failures)
        eoi = parse_int(r"lapic: .*eoi=(\d+)", out,
                        "post-NVMe EOI count", failures)
        if msi is not None and msi < 4:
            failures.append(f"post-NVMe MSI count {msi} < 4 commands")
        if msi is not None and eoi is not None and eoi < msi:
            failures.append(f"EOI count {eoi} < MSI count {msi}")

        info = boot.run("nvme info", cmd_timeout)
        irq_done = parse_int(
            r"irq:\s+MSI-X vector 0x60; (\d+) irq, (\d+) polled completion",
            info, "NVMe irq completions", failures)
        polled = parse_int(
            r"irq:\s+MSI-X vector 0x60; \d+ irq, (\d+) polled completion",
            info, "NVMe polled completions", failures)
        storms = parse_int(
            r"irq:\s+MSI-X vector 0x60; \d+ irq, \d+ polled completion\(s\), "
            r"(\d+) storm", info, "NVMe storm count", failures)
        hlt = parse_int(r"irq wait: (\d+) hlt,", info,
                        "NVMe hlt waits", failures)
        if irq_done is not None and irq_done < 4:
            failures.append(f"NVMe irq completions {irq_done} < 4")
        if polled is not None and polled > 1:
            failures.append(f"NVMe polled completions {polled} > 1 (lost MSI?)")
        if storms:
            failures.append(f"NVMe storm counter {storms} != 0")
        if hlt is not None and hlt < 4:
            failures.append(f"NVMe hlt waits {hlt} < 4")

        # PS/2 IRQ1 through the IOAPIC.  Shift produces two scancode events
        # (press/release) and never inserts a printable byte into the shell.
        boot.run("irq reset", cmd_timeout)
        boot.send_key("shift")
        out = boot.run("irq", cmd_timeout)
        check_irq_state(out, failures, "keyboard irq")
        irq1 = parse_int(
            r"irq: irq\s+1 gsi\s+1 vec 0x21 .*?src=ioapic count=(\d+)",
            out, "IOAPIC keyboard count", failures)
        if irq1 is not None and irq1 < 2:
            failures.append(f"IOAPIC keyboard count {irq1} < 2")

        # IRQ12 route and (best effort) mouse event diagnostic.
        boot.run("irq reset", cmd_timeout)
        boot.mouse_move(8, 8)
        out = boot.run("irq", cmd_timeout)
        expect(r"irq: irq\s+12 gsi\s+12 vec 0x2c .*src=ioapic",
               out, "IRQ12 route", failures)
        irq12 = parse_int(
            r"irq: irq\s+12 gsi\s+12 vec 0x2c .*?count=(\d+)",
            out, "IRQ12 count", failures)
        if irq12 is not None and irq12 == 0:
            print("  note: mouse_move produced no IRQ12 packet "
                  "(PS/2 stream may be idle); route still programmed)")

        # Polled fallback: mask MSI-X, complete a command by polling, re-enable.
        off = boot.run("nvme irq off", cmd_timeout)
        expect(r"masked; polling fallback active", off,
               "nvme irq off", failures)
        boot.run("irq reset", cmd_timeout)
        ok = boot.run("nvme selftest", cmd_timeout)
        expect(r"^NVME SELFTEST OK$", ok, "polled selftest", failures)
        info = boot.run("nvme info", cmd_timeout)
        expect(r"irq:\s+polled; 0 irq, [1-9]\d* polled completion", info,
               "polled completion counted", failures)
        out = boot.run("irq", cmd_timeout)
        msi = parse_int(r"msi: vec 0x60 nvme\s+count=(\d+)", out,
                        "polled MSI count", failures)
        if msi not in (None, 0):
            failures.append(f"MSI count {msi} advanced while MSI-X was masked")
        on = boot.run("nvme irq on", cmd_timeout)
        expect(r"MSI-X re-enabled", on, "nvme irq on", failures)
        boot.run("irq reset", cmd_timeout)
        ok = boot.run("nvme selftest", cmd_timeout)
        expect(r"^NVME SELFTEST OK$", ok, "re-enabled selftest", failures)
        info = boot.run("nvme info", cmd_timeout)
        expect(r"irq:\s+MSI-X vector 0x60; [1-9]\d* irq, 0 polled completion",
               info, "MSI-X re-enabled completion", failures)

        # Legacy/PIC switch.  Serial input continues to work through the PIC
        # in poll mode; the printed source must change with the mode.
        out = boot.run("irq poll", cmd_timeout)
        expect(r"mode=poll", out, "irq poll", failures)
        out = boot.run("irq", cmd_timeout)
        check_irq_state(out, failures, "poll mode", want_mode="poll")
        expect(r"irq: irq\s+1 gsi\s+1 vec 0x21 .*src=pic \(ioapic masked\)",
               out, "poll mode IRQ1 source", failures)
        out = boot.run("irq legacy", cmd_timeout)
        expect(r"mode=legacy", out, "irq legacy", failures)
        out = boot.run("irq", cmd_timeout)
        check_irq_state(out, failures, "restored legacy mode")
        expect(r"irq: irq\s+1 gsi\s+1 vec 0x21 .*src=ioapic",
               out, "restored IRQ1 source", failures)

        if PANIC_RE.search(boot.serial.text()):
            failures.append("with-device session: panic marker in serial output")
        boot.poweroff()
    finally:
        boot.close()
    host_verify(scratch, failures)


def boot_and_check_none(image: str, workdir: str, mode: str,
                        boot_timeout: float, cmd_timeout: float,
                        failures: list[str]) -> None:
    boot = Boot(image, None, workdir, f"{mode}-none", mode)
    try:
        text = boot.wait_for_shell(boot_timeout)
        expect(r"nvme: no NVMe controller found - NVMe storage disabled",
               text, "no-device boot", failures)
        expect(r"irq: IOAPIC0 irq1 -> gsi1 vec 0x21", text,
               "no-device IOAPIC", failures)
        out = boot.run("irq", cmd_timeout)
        check_irq_state(out, failures, "no-device irq")
        if re.search(r"msi: vec 0x60 nvme", out):
            failures.append("no-device irq: an NVMe vector was allocated")
        expect(r"msi: vec 0x7e self-test", out,
               "no-device self-test vector", failures)
        test = boot.run("irq test", cmd_timeout)
        expect(r"self-IPI vec 0x7e count=[1-9]\d* \(delta [1-9]\d*\)", test,
               "no-device self-IPI", failures)
        info = boot.run("nvme info", cmd_timeout)
        expect(r"nvme: no NVMe controller", info, "no-device nvme info", failures)
        off = boot.run("nvme irq off", cmd_timeout)
        expect(r"already polled", off, "no-device nvme irq off", failures)
        if PANIC_RE.search(boot.serial.text()):
            failures.append("no-device session: panic marker in serial output")
        boot.poweroff()
    finally:
        boot.close()


def run_attempt(fn, failures: list[str], retries: int = 1) -> None:
    for attempt in range(retries + 1):
        try:
            fn()
            return
        except SerialTimeout as exc:
            if attempt < retries:
                print(f"  serial timeout ({exc}); retrying once...")
                continue
            failures.append(f"serial timeout after retry: {exc}")
            return
        except TestError as exc:
            failures.append(str(exc))
            return


def main(argv=None) -> int:
    p = argparse.ArgumentParser(
        description=__doc__,
        formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--image", default=None,
                   help="FerrumOS disk image (default: build/ferrum-<mode>.img)")
    p.add_argument("--mode", choices=("bios", "uefi", "both"), default="bios",
                   help="firmware path (default: bios)")
    p.add_argument("--boot-timeout", type=float, default=600.0)
    p.add_argument("--cmd-timeout", type=float, default=600.0)
    p.add_argument("--keep", action="store_true", help="keep the temp workdir")
    args = p.parse_args(argv)

    if shutil.which(QEMU) is None:
        print(f"irq_test: QEMU not found: {QEMU}", file=sys.stderr)
        return 2

    modes = ["bios", "uefi"] if args.mode == "both" else [args.mode]
    if "uefi" in modes and (not os.path.exists(OVMF_CODE)
                            or not os.path.exists(OVMF_VARS)):
        print("irq_test: OVMF firmware not found (install ovmf/edk2-ovmf)",
              file=sys.stderr)
        return 2

    workdir = tempfile.mkdtemp(prefix="ferrum-irq-")
    transcript: list[str] = []
    failures: list[str] = []
    t0 = time.monotonic()
    for mode in modes:
        image = args.image
        if image is None:
            image = os.path.join(ROOT, "build", f"ferrum-{mode}.img")
        if not os.path.exists(image):
            print(f"irq_test: image not found: {image}", file=sys.stderr)
            shutil.rmtree(workdir, ignore_errors=True)
            return 2
        boot_image = os.path.join(workdir, f"ferrum-{mode}.img")
        shutil.copyfile(image, boot_image)
        scratch = os.path.join(workdir, f"nvme-{mode}.img")
        transcript.append(f"### boot image: {image} ({mode})")
        transcript.append(f"### scratch:    {scratch}")
        print(f"== {mode.upper()}: NVMe MSI-X + IOAPIC routing")
        run_attempt(lambda: boot_and_check_nvme(
            boot_image, scratch, workdir, mode, args.boot_timeout,
            args.cmd_timeout, failures), failures)
        print(f"== {mode.upper()}: no NVMe device diagnostic")
        run_attempt(lambda: boot_and_check_none(
            boot_image, workdir, mode, args.boot_timeout, args.cmd_timeout,
            failures), failures)

    elapsed = time.monotonic() - t0
    log_path = os.path.join(ROOT, "build", "irq-test.log")
    os.makedirs(os.path.dirname(log_path), exist_ok=True)
    with open(log_path, "w", encoding="utf-8") as fh:
        fh.write("\n".join(transcript))
        fh.write(f"\n### elapsed {elapsed:.1f}s\n")
        for failure in failures:
            fh.write("FAIL: " + failure + "\n")

    if args.keep:
        print(f"irq_test: kept workdir {workdir}")
    else:
        shutil.rmtree(workdir, ignore_errors=True)

    print("-" * 64)
    if failures:
        for failure in failures:
            print("FAIL: " + failure)
        print(f"irq_test: FAIL ({len(failures)} check(s)) in {elapsed:.1f}s")
        print(f"irq_test: log {log_path}")
        return 1
    print(f"irq_test: PASS in {elapsed:.1f}s")
    print(f"irq_test: log {log_path}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
