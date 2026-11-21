#!/usr/bin/env python3
"""FerrumOS NVMe end-to-end test (QEMU TCG, real q35 NVMe device).

Three boot scenarios (the third is optional via ``--lba64``):

1. with a 16 MiB raw scratch image attached to QEMU's `nvme` device
   (serial FERRUM01).  The image has ``NVME-DISK-OK`` at LBA 1.  The test
   waits for the kernel's `nvme:` init line, then runs

       nvme info
       nvme selftest
       nvme read 1 1
       nvme read 1 32           (16 KiB: exercises the PRP list)
       nvme write 2 0x5a
       nvme write 0 0xaa        (must be refused)
       nvme read 2 1

   shuts the guest down, and reads LBA 2 back on the host to prove the
   write reached the backing file.  LBA 1 and LBA 0 are also checked.

2. with no NVMe device: the kernel must log exactly one fallback line and
   still reach a working shell.

3. optional (``--lba64``): a sparse 2 TiB image, to prove the CDW10/CDW11
   64-bit LBA path by reading LBA 2**32.

Usage:
    python3 tests/nvme/nvme_test.py --image build/ferrum-bios.img
    python3 tests/nvme/nvme_test.py --mode uefi
    python3 tests/nvme/nvme_test.py --image build/ferrum-bios.img --lba64 --keep

Exit status is 0 only if every requested check passes.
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
SCRATCH_MB = 16
SIGNATURE = b"NVME-DISK-OK"
LBA64_SIZE = (1 << 32) * 512 + 512  # 2 TiB + one sector
OVMF_CODE = "/usr/share/edk2/x64/OVMF_CODE.4m.fd"
OVMF_VARS = "/usr/share/edk2/x64/OVMF_VARS.4m.fd"

ANSI_RE = re.compile(
    rb"(?:\x1b\[[0-?]*[ -/]*[@-~]"
    rb"|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)"
    rb"|\x1b[@-Z\\-_]"
    rb"|\x1b)"
)
PANIC_RE = re.compile(r"KERNEL PANIC|EXCEPTION [0-9]|triple fault", re.IGNORECASE)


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
    cmd += [
        # The boot image stays on IDE; NVMe is a separate scratch disk.
        "-drive", f"file={image},format=raw,if=ide",
    ]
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
        self.qemu_log_path = os.path.join(ROOT, "build", f"nvme-{tag}.qemu.log")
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
            self.serial = Serial(connect_unix(self.serial_path, 20.0))
            self.monitor = Monitor(connect_unix(self.monitor_path, 20.0))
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

    def poweroff(self, timeout: float = 60.0) -> None:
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
            self.monitor.command("quit", 10.0)
        except (TestError, OSError):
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
            with open(os.path.join(ROOT, "build", f"nvme-{self.tag}.log"),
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


def make_lba64(path: str) -> None:
    with open(path, "wb") as fh:
        fh.truncate(LBA64_SIZE)
        fh.seek(512)
        fh.write(SIGNATURE + b"\n")
        fh.flush()
        os.fsync(fh.fileno())


def expect(regex: str, text: str, label: str, failures: list[str]) -> None:
    if re.search(regex, text, re.MULTILINE) is None:
        failures.append(f"{label}: pattern not found: {regex}")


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
        got = sorted(set(lba2))
        failures.append(f"host: LBA 2 is not 512 bytes of 0x5a (unique={got})")


def boot_and_check_nvme(image: str, scratch: str, workdir: str, mode: str,
                        boot_timeout: float, cmd_timeout: float,
                        failures: list[str]) -> None:
    make_scratch(scratch)
    boot = Boot(image, scratch, workdir, f"{mode}-with", mode)
    try:
        text = boot.wait_for_shell(boot_timeout)
        expect(r"nvme: .*serial FERRUM01, nsid 1 16 MiB x 512 B LBA",
               text, "boot", failures)
        if PANIC_RE.search(text):
            failures.append("boot: panic marker in boot output")

        info = boot.run("nvme info", cmd_timeout)
        expect(r"model:\s+QEMU NVMe", info, "nvme info", failures)
        expect(r"serial:\s+FERRUM01", info, "nvme info", failures)
        expect(r"nsid 1:\s+32768 LBAs x 512 B \(16 MiB\)", info,
               "nvme info", failures)
        expect(r"queues:\s+admin \d+, io \d+", info, "nvme info", failures)
        expect(r"bar0 0x[0-9a-f]+ \((identity|mapped uncached)\)", info,
               "nvme info BAR", failures)

        selftest = boot.run("nvme selftest", cmd_timeout)
        expect(r"^NVME SELFTEST OK$", selftest, "nvme selftest", failures)

        one = boot.run("nvme read 1 1", cmd_timeout)
        expect(r"4e 56 4d 45 2d 44 49 53 4b 2d 4f 4b", one,
               "read lba 1", failures)
        expect(r"\|NVME-DISK-OK", one, "read lba 1 ASCII", failures)

        prp = boot.run("nvme read 1 32", cmd_timeout)
        expect(r"32 blocks, 16384 bytes", prp, "read 16 KiB", failures)
        expect(r"4e 56 4d 45 2d 44 49 53 4b 2d 4f 4b", prp,
               "read 16 KiB signature", failures)

        write = boot.run("nvme write 2 0x5a", cmd_timeout)
        expect(r"wrote 1 block \(0x5a repeated\) at lba 2", write,
               "write lba 2", failures)

        refused = boot.run("nvme write 0 0xaa", cmd_timeout)
        expect(r"refusing to overwrite LBA 0", refused,
               "write lba 0 refusal", failures)

        readback = boot.run("nvme read 2 1", cmd_timeout)
        data = parse_dump(readback)
        if len(data) < 128 or set(data[:128]) != {0x5a}:
            failures.append(
                f"guest read LBA 2: expected 128 bytes of 0x5a, got {data[:16].hex()}")

        # The I/O queue depth is 16.  More than 16 completions force the
        # completion-queue head to wrap and the phase tag to toggle.
        for i in range(18):
            out = boot.run("nvme read 2 1", cmd_timeout)
            chunk = parse_dump(out)
            if len(chunk) < 16 or set(chunk[:16]) != {0x5a}:
                failures.append(f"phase-wrap read {i + 1}: no 0x5a data")
                break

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
        boot_nvme_lines = [
            line for line in text.splitlines() if "nvme:" in line
        ]
        if len(boot_nvme_lines) != 1:
            failures.append(
                f"no-device boot: expected one nvme line, got {boot_nvme_lines!r}")
        info = boot.run("nvme info", cmd_timeout)
        expect(r"nvme: no NVMe controller", info, "no-device info", failures)
        selftest = boot.run("nvme selftest", cmd_timeout)
        expect(r"NVME SELFTEST FAILED: no NVMe controller", selftest,
               "no-device selftest", failures)
        uname = boot.run("uname", cmd_timeout)
        expect(r"FerrumOS 0\.1 x86_64", uname, "no-device shell", failures)
        if PANIC_RE.search(boot.serial.text()):
            failures.append("no-device session: panic marker in serial output")
        boot.poweroff()
    finally:
        boot.close()


def boot_and_check_lba64(image: str, huge: str, workdir: str, mode: str,
                         boot_timeout: float, cmd_timeout: float,
                         failures: list[str]) -> None:
    make_lba64(huge)
    boot = Boot(image, huge, workdir, f"{mode}-lba64", mode)
    try:
        text = boot.wait_for_shell(boot_timeout)
        expect(r"nvme: .*serial FERRUM01", text, "lba64 boot", failures)
        info = boot.run("nvme info", cmd_timeout)
        expect(r"nsid 1:\s+4294967297 LBAs x 512 B", info,
               "lba64 info", failures)
        out = boot.run("nvme read 4294967296 1", cmd_timeout)
        expect(r"lba 4294967296 \(1 block, 512 bytes\)", out,
               "lba64 read", failures)
        data = parse_dump(out)
        if len(data) < 128 or any(data[:128]):
            failures.append(
                "lba64 read: LBA 2**32 did not return the expected zeroes")
        if PANIC_RE.search(boot.serial.text()):
            failures.append("lba64 session: panic marker in serial output")
        boot.poweroff()
    finally:
        boot.close()


def run_attempt(fn, failures: list[str], retries: int = 1) -> None:
    """Run one boot, retrying once only on a serial timeout (slow TCG)."""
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
    p.add_argument("--mode", choices=("bios", "uefi"), default="bios",
                   help="firmware path (default: bios)")
    p.add_argument("--boot-timeout", type=float, default=600.0)
    p.add_argument("--cmd-timeout", type=float, default=600.0)
    p.add_argument("--lba64", action="store_true",
                   help="also test a 64-bit LBA on a sparse 2 TiB image")
    p.add_argument("--scratch", default=None,
                   help="scratch image path (default: inside a temp workdir)")
    p.add_argument("--keep", action="store_true", help="keep the temp workdir")
    args = p.parse_args(argv)
    if args.image is None:
        args.image = os.path.join(ROOT, "build", f"ferrum-{args.mode}.img")

    if not os.path.exists(args.image):
        print(f"nvme_test: image not found: {args.image}", file=sys.stderr)
        return 2
    if shutil.which(QEMU) is None:
        print(f"nvme_test: QEMU not found: {QEMU}", file=sys.stderr)
        return 2
    if args.mode == "uefi" and (not os.path.exists(OVMF_CODE)
                                or not os.path.exists(OVMF_VARS)):
        print("nvme_test: OVMF firmware not found (install ovmf/edk2-ovmf)",
              file=sys.stderr)
        return 2

    workdir = tempfile.mkdtemp(prefix=f"ferrum-nvme-{args.mode}-")
    boot_image = os.path.join(workdir, f"ferrum-{args.mode}.img")
    shutil.copyfile(args.image, boot_image)
    scratch = args.scratch or os.path.join(workdir, "nvme.img")
    huge = os.path.join(workdir, "nvme-lba64.img")
    transcript: list[str] = []
    failures: list[str] = []
    t0 = time.monotonic()

    print(f"nvme_test: boot image {args.image} ({args.mode})")
    print(f"nvme_test: scratch    {scratch}")
    print(f"nvme_test: workdir    {workdir}")

    transcript.append("### boot image: " + args.image)
    transcript.append("### scratch:    " + scratch)

    print("== 1. NVMe present: info/selftest/read/write")
    run_attempt(lambda: boot_and_check_nvme(
        boot_image, scratch, workdir, args.mode, args.boot_timeout,
        args.cmd_timeout, failures), failures)

    print("== 2. no NVMe device: boot must still reach the shell")
    run_attempt(lambda: boot_and_check_none(
        boot_image, workdir, args.mode, args.boot_timeout, args.cmd_timeout,
        failures), failures)

    if args.lba64:
        print("== 3. 64-bit LBA read at 2**32")
        run_attempt(lambda: boot_and_check_lba64(
            boot_image, huge, workdir, args.mode, args.boot_timeout,
            args.cmd_timeout, failures), failures)

    elapsed = time.monotonic() - t0
    log_path = os.path.join(ROOT, "build", f"nvme-{args.mode}-test.log")
    os.makedirs(os.path.dirname(log_path), exist_ok=True)
    with open(log_path, "w", encoding="utf-8") as fh:
        fh.write("\n".join(transcript))
        fh.write(f"\n### elapsed {elapsed:.1f}s\n")
        for failure in failures:
            fh.write("FAIL: " + failure + "\n")

    if args.keep:
        print(f"nvme_test: kept workdir {workdir}")
    else:
        shutil.rmtree(workdir, ignore_errors=True)

    print("-" * 64)
    if failures:
        for failure in failures:
            print("FAIL: " + failure)
        print(f"nvme_test: FAIL ({len(failures)} check(s)) in {elapsed:.1f}s")
        print(f"nvme_test: log {log_path}")
        return 1
    extra = " (including 64-bit LBA)" if args.lba64 else ""
    print(f"nvme_test: PASS{extra} in {elapsed:.1f}s")
    print(f"nvme_test: log {log_path}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
