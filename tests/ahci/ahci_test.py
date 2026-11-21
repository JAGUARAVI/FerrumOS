#!/usr/bin/env python3
"""End-to-end AHCI/SATA test for FerrumOS.

Boots ``build/ferrum-bios.img`` on QEMU q35 (the machine's built-in
``ich9-ahci`` controller), attaches a 16 MiB scratch disk with
``AHCI-DISK-OK`` at LBA 1 on its own AHCI port, and drives the kernel shell:

    ahci info
    ahci selftest
    ahci read  <port> 1 1
    ahci write <port> 2 0x5a

After a clean ACPI shutdown the scratch image is checked on the host: LBA 2
must be 512 bytes of 0x5a, LBA 1 must still hold the signature and LBA 0 must
remain untouched.  A second boot without the scratch disk proves that a
machine with no extra AHCI disk still reaches the shell.

The normal boot image stays on ``if=ide`` (q35's AHCI bus ide.0); the scratch
disk uses ide.1 because each ich9-ahci bus exposes one unit.

Usage:
    python3 tests/ahci/ahci_test.py [--image build/ferrum-bios.img]
                                   [--timeout 600] [--keep]

Exit status: 0 on success, 1 on a test failure/timeout, 2 on setup error.
"""

from __future__ import annotations

import argparse
import os
import re
import shutil
import signal
import subprocess
import sys
import tempfile

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
sys.path.insert(0, os.path.join(ROOT, "tools"))

import test_qemu as tq  # noqa: E402  (path set above)

DEFAULT_IMAGE = os.path.join(ROOT, "build", "ferrum-bios.img")
SCRATCH_MIB = 16
SIGNATURE = b"AHCI-DISK-OK"
PROMPT = tq.compile_prompt(tq.DEFAULT_PROMPT)
PORT_LINE = re.compile(r"port (\d+):.*?\b(\d+) sectors x (\d+) B")
SELFTEST_PORT = re.compile(r"signature AHCI-DISK-OK on port (\d+)")


class TestFailure(Exception):
    pass


def note(msg: str) -> None:
    print(msg, flush=True)


def tail(text: str, limit: int = 4000) -> str:
    text = text.strip()
    return text[-limit:] if len(text) > limit else text


def make_scratch(path: str) -> None:
    data = bytearray(SCRATCH_MIB * 1024 * 1024)
    data[512 : 512 + len(SIGNATURE)] = SIGNATURE
    with open(path, "wb") as fh:
        fh.write(data)


class AhciSession:
    """One q35 boot with an optional scratch disk on the AHCI controller."""

    def __init__(self, image: str, workdir: str, timeout: float):
        self.image = image
        self.workdir = workdir
        self.timeout = timeout
        self.serial = os.path.join(workdir, "serial.sock")
        self.stderr_path = os.path.join(workdir, "qemu.stderr")
        self.proc: subprocess.Popen | None = None
        self.link: tq.SerialLink | None = None
        self.stderr_file = None

    def build_cmdline(self, scratch: str | None) -> list[str]:
        cmd = [
            "qemu-system-x86_64",
            "-M", "q35",
            "-cpu", "max",
            "-m", "1024",
            "-smp", "1",
            "-display", "none",
            "-no-reboot",
            "-accel", "tcg",
            "-nic", "none",
            "-monitor", "none",
            "-serial", f"unix:{self.serial},server=on,wait=on",
            "-drive", f"file={os.path.abspath(self.image)},format=raw,if=ide",
        ]
        if scratch:
            # q35's ich9-ahci provides ide.0 .. ide.5, one unit each.  The
            # if=ide boot disk occupies ide.0, so the scratch disk goes to
            # ide.1 (AHCI port 1).  The test discovers the actual port from
            # `ahci info` / `ahci selftest` rather than assuming the number.
            cmd += [
                "-drive", f"file={scratch},format=raw,if=none,id=ahci0",
                "-device", "ide-hd,drive=ahci0,bus=ide.1",
            ]
        return cmd

    def start(self, scratch: str | None) -> str:
        try:
            os.unlink(self.serial)
        except FileNotFoundError:
            pass
        self.stderr_file = open(self.stderr_path, "wb")
        cmd = self.build_cmdline(scratch)
        note("qemu: " + " ".join(cmd))
        try:
            self.proc = subprocess.Popen(
                cmd,
                stdin=subprocess.DEVNULL,
                stdout=self.stderr_file,
                stderr=subprocess.STDOUT,
                start_new_session=True,
            )
        except OSError as exc:
            raise TestFailure(f"failed to launch QEMU: {exc}") from exc

        try:
            self.link = tq.SerialLink.connect(self.serial, PROMPT, timeout=30.0)
        except Exception as exc:
            self.terminate()
            raise TestFailure(f"serial connection failed: {exc}") from exc

        mark = self.link.mark()
        ok, _eof, text = self.link.wait_for(PROMPT, mark, self.timeout)
        if not ok:
            raise TestFailure(
                "kernel did not reach the shell\n--- serial tail ---\n"
                + tail(text)
                + self.qemu_stderr()
            )
        if tq.find_panic(text):
            raise TestFailure(
                f"panic marker during boot: {tq.find_panic(text)}\n{tail(text)}"
            )
        return text

    def qemu_stderr(self) -> str:
        try:
            with open(self.stderr_path, "r", encoding="utf-8", errors="replace") as fh:
                data = fh.read().strip()
        except OSError:
            return ""
        if not data:
            return ""
        return "\n--- qemu stderr ---\n" + tail(data)

    def command(self, cmd: str, timeout: float | None = None) -> str:
        assert self.link is not None
        mark = self.link.mark()
        self.link.send(cmd)
        ok, eof, text = self.link.wait_for(
            PROMPT, mark, self.timeout if timeout is None else timeout
        )
        if not ok:
            reason = "serial EOF" if eof else "timeout"
            raise TestFailure(
                f"command {cmd!r} did not return to the prompt ({reason})\n"
                + tail(text)
                + self.qemu_stderr()
            )
        panic = tq.find_panic(text)
        if panic:
            raise TestFailure(f"panic after {cmd!r}: {panic}\n{tail(text)}")
        return text

    def shutdown(self) -> None:
        if self.link is not None and self.alive():
            mark = self.link.mark()
            try:
                self.link.send("shutdown")
                self.link.wait_for(
                    re.compile(r"powering off|shutdown"), mark, timeout=30.0
                )
            except Exception:
                pass
            try:
                assert self.proc is not None
                self.proc.wait(timeout=60.0)
            except subprocess.TimeoutExpired:
                pass
        self.close()

    def stop(self) -> None:
        self.terminate()
        self.close()

    def terminate(self) -> None:
        if self.proc is None or self.proc.poll() is not None:
            return
        try:
            os.killpg(os.getpgid(self.proc.pid), signal.SIGTERM)
        except OSError:
            self.proc.terminate()
        try:
            self.proc.wait(timeout=10.0)
        except subprocess.TimeoutExpired:
            try:
                os.killpg(os.getpgid(self.proc.pid), signal.SIGKILL)
            except OSError:
                self.proc.kill()
            try:
                self.proc.wait(timeout=5.0)
            except subprocess.TimeoutExpired:
                pass

    def close(self) -> None:
        if self.link is not None:
            self.link.close()
            self.link = None
        if self.stderr_file is not None:
            self.stderr_file.close()
            self.stderr_file = None

    def alive(self) -> bool:
        return self.proc is not None and self.proc.poll() is None


def assert_boot_log(boot: str, scratch: bool) -> None:
    if "boot complete" not in boot:
        raise TestFailure("boot log has no 'boot complete'\n" + tail(boot))
    if not re.search(r"(?m)^\s+ahci: [0-9a-f]{4}:", boot):
        raise TestFailure(
            "boot log has no AHCI controller line\n" + tail(boot)
        )
    if scratch and not re.search(r"(?m)^\s+ahci: port \d+:", boot):
        raise TestFailure("boot log has no AHCI disk line\n" + tail(boot))


def parse_ports(text: str) -> list[tuple[int, int, int]]:
    ports = []
    for line in text.splitlines():
        m = PORT_LINE.search(line)
        if m:
            ports.append((int(m.group(1)), int(m.group(2)), int(m.group(3))))
    return ports


def run_with_scratch(image: str, workdir: str, timeout: float) -> None:
    scratch = os.path.join(workdir, "ahci-scratch.img")
    make_scratch(scratch)
    session = AhciSession(image, workdir, timeout)
    try:
        note("== boot with AHCI scratch disk")
        boot = session.start(scratch)
        assert_boot_log(boot, scratch=True)

        note("== ahci info")
        info = session.command("ahci info")
        note(tail(info, 1200))
        ports = parse_ports(info)
        if not ports:
            raise TestFailure("'ahci info' listed no ports\n" + tail(info))
        scratch_ports = [
            p
            for (p, sectors, size) in ports
            if sectors * size == SCRATCH_MIB * 1024 * 1024
        ]
        if len(scratch_ports) != 1:
            raise TestFailure(
                "expected exactly one 16 MiB AHCI disk, got ports "
                f"{scratch_ports}\n{tail(info)}"
            )
        port = scratch_ports[0]

        note("== ahci selftest")
        sel = session.command("ahci selftest")
        note(tail(sel, 800))
        if "AHCI SELFTEST OK" not in sel:
            raise TestFailure("'ahci selftest' did not report OK\n" + tail(sel))
        m = SELFTEST_PORT.search(sel)
        if not m:
            raise TestFailure("selftest did not name the signature port\n" + tail(sel))
        sig_port = int(m.group(1))
        if sig_port != port:
            raise TestFailure(
                f"selftest found the signature on port {sig_port}, "
                f"but the 16 MiB scratch disk is port {port}"
            )

        note(f"== ahci read {port} 1 1 (signature sector)")
        rd = session.command(f"ahci read {port} 1 1")
        if "AHCI-DISK-OK" not in rd:
            raise TestFailure(
                "hex dump of LBA 1 does not contain AHCI-DISK-OK\n" + tail(rd, 2500)
            )

        note(f"== ahci write {port} 2 0x5a")
        wr = session.command(f"ahci write {port} 2 0x5a")
        note(tail(wr, 500))
        if not re.search(rf"wrote port {port} LBA 2", wr):
            raise TestFailure("write command did not report success\n" + tail(wr))

        back = session.command(f"ahci read {port} 2 1")
        if "5a 5a 5a 5a" not in back:
            raise TestFailure(
                "read-back of LBA 2 is not 0x5a-filled\n" + tail(back, 2500)
            )

        note("== shutdown")
        session.shutdown()
    finally:
        session.stop()

    note("== host verification of the scratch image")
    with open(scratch, "rb") as fh:
        fh.seek(0)
        lba0 = fh.read(512)
        lba1 = fh.read(512)
        lba2 = fh.read(512)
    if lba0 != b"\x00" * 512:
        raise TestFailure("host check: LBA 0 was modified")
    if SIGNATURE not in lba1:
        raise TestFailure("host check: signature at LBA 1 was lost")
    if lba2 != b"\x5a" * 512:
        raise TestFailure(
            "host check: LBA 2 is not 512 bytes of 0x5a "
            f"(first bytes: {lba2[:16].hex()})"
        )
    note("host check: LBA 0 zero, LBA 1 signature intact, LBA 2 all 0x5a")


def run_without_scratch(image: str, workdir: str, timeout: float) -> None:
    os.makedirs(workdir, exist_ok=True)
    session = AhciSession(image, workdir, timeout)
    try:
        note("== boot without a scratch disk")
        boot = session.start(None)
        assert_boot_log(boot, scratch=False)
        if "boot complete" not in boot:
            raise TestFailure("boot did not complete without a scratch disk")

        note("== ahci info (boot disk only)")
        info = session.command("ahci info")
        note(tail(info, 1200))
        if "ahci:" not in info:
            raise TestFailure("'ahci info' produced no controller data")

        uname = session.command("uname")
        if "FerrumOS" not in uname:
            raise TestFailure("shell did not answer 'uname'\n" + tail(uname))

        note("== shutdown")
        session.shutdown()
    finally:
        session.stop()


def main(argv: list[str] | None = None) -> int:
    p = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    p.add_argument("--image", default=DEFAULT_IMAGE,
                   help=f"boot image (default: {DEFAULT_IMAGE})")
    p.add_argument("--timeout", type=float, default=600.0,
                   help="boot/command timeout in seconds (default: 600)")
    p.add_argument("--keep", action="store_true",
                   help="keep the temporary work directory")
    args = p.parse_args(argv)

    if not os.path.exists(args.image):
        print(f"ahci_test: boot image not found: {args.image}", file=sys.stderr)
        return 2
    if not shutil.which("qemu-system-x86_64"):
        print("ahci_test: qemu-system-x86_64 not found", file=sys.stderr)
        return 2
    if args.timeout <= 0:
        print("ahci_test: --timeout must be positive", file=sys.stderr)
        return 2

    workdir = tempfile.mkdtemp(prefix="ferrum-ahci-")
    note(f"workdir: {workdir}")
    try:
        run_with_scratch(args.image, workdir, args.timeout)
        run_without_scratch(args.image, os.path.join(workdir, "no-scratch"), args.timeout)
    except TestFailure as exc:
        print(f"\nAHCI TEST FAILED: {exc}", file=sys.stderr)
        return 1
    except KeyboardInterrupt:
        print("\nahci_test: interrupted", file=sys.stderr)
        return 130
    finally:
        if args.keep:
            note(f"kept: {workdir}")
        else:
            shutil.rmtree(workdir, ignore_errors=True)

    print("\nAHCI TEST PASSED")
    return 0


if __name__ == "__main__":
    sys.exit(main())
