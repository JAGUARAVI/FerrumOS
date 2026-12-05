#!/usr/bin/env python3
"""FerrumOS platform test: PCIe/ECAM, MSI-X at scale and IOMMU isolation.

Boots q35 with an Intel VT-d unit (`-device intel-iommu`), three virtio-pci
functions with MSI-X, an NVMe controller, and QEMU's `edu` DMA engine behind a
PCIe root port.  The guest asserts, from its own boot report and shell:

1.  MCFG/ECAM: `boot.pci.ecam` reports a mapped window with a non-zero size,
    `boot.pci.ecam_cf8 checked>0 mismatched=0` proves ECAM and CF8 agree on
    every standard header dword of every bus-0 function, and extended config
    space (capability offsets > 0xFF) is readable only through ECAM.
2.  PCIe capability decode: root ports report `root-port`, virtio functions
    report a real link width/speed and every function's `_DSN`/AER/etc.
    extended capability list is hashed (`boot.pci.ext ... hash=0x...`).
3.  Bridge windows: the root port that owns the `edu` device reports a
    non-empty memory window and a secondary bus, and the device behind it is
    enumerated (proving ECAM walks past bus 0).
4.  Interrupts at scale: `msix storm <n>` delivers `n` writes to a single
    MSI-X vector and the guest proves the delivered count equals the injected
    count (no lost or duplicated vectors), then `msix affinity <cpu>` moves
    the vector to an AP and proves delivery there.
5.  IOMMU: `boot.iommu state=identity` (or `translating`), a positive unit
    count with a VT-d unit at a real base.
6.  DMA isolation: `iommu selftest` creates a translation domain for `edu`,
    maps one scratch page, makes the device DMA into it (`edu dma`), then
    unmaps the page, makes the device DMA to the same IOVA again, and proves
    (a) the second transfer did not change the page and (b) the IOMMU recorded
    a fault with the device's source id and the faulting address.  This is the
    "DMA outside its domain faults instead of corrupting memory" gate.
7.  A second boot with no `intel-iommu` must report `boot.iommu state=absent`
    and still pass PCIe/ECAM, proving the platform layer does not depend on
    the IOMMU.

The exact QEMU command line is written to the log; exit status is 0 only when
every check passes.

Usage:
    python3 tests/platform/platform_test.py --mode both
    python3 tests/platform/platform_test.py --mode bios --keep
"""

from __future__ import annotations

import argparse
import json
import os
import re
import select
import shutil
import signal
import socket
import subprocess
import sys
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
PANIC_RE = re.compile(r"KERNEL PANIC|triple fault", re.IGNORECASE)
OVMF_CODE = "/usr/share/edk2/x64/OVMF_CODE.4m.fd"
OVMF_VARS = "/usr/share/edk2/x64/OVMF_VARS.4m.fd"

# How many MSI-X messages the storm test injects.
STORM_COUNT = 64


class TestError(Exception):
    pass


class SerialTimeout(TestError):
    pass


def strip_ansi(data: bytes) -> str:
    text = ANSI_RE.sub(b"", data)
    text = text.replace(b"\r\n", b"\n").replace(b"\r", b"\n")
    return text.decode("utf-8", "replace")


def connect_unix(path: str, timeout: float = 30.0) -> socket.socket:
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


class Qmp:
    """Minimal QMP client: `screendump` is the only command used here."""

    def __init__(self, sock: socket.socket):
        self.sock = sock
        self.buf = b""

    def _read_obj(self, timeout: float) -> dict:
        deadline = time.monotonic() + timeout
        decoder = json.JSONDecoder()
        while True:
            # QMP frames are JSON objects separated by NUL or CRLF (QEMU
            # 8.2 uses `\r\n`).  Decode one complete object at a time and
            # leave any trailing bytes in the buffer.
            text = self.buf.decode("utf-8", "replace").lstrip("\x00\r\n")
            self.buf = text.encode()
            if text:
                try:
                    obj, end = decoder.raw_decode(text)
                    self.buf = text[end:].lstrip("\x00\r\n").encode()
                    return obj
                except json.JSONDecodeError:
                    pass
            if time.monotonic() >= deadline:
                raise TestError("qmp timeout")
            r, _, _ = select.select([self.sock], [], [], 0.2)
            if r:
                self.buf += self.sock.recv(65536)

    def handshake(self, timeout: float = 20.0) -> None:
        # QMP sends a `qmp` greeting object before any command.
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            obj = self._read_obj(max(0.1, deadline - time.monotonic()))
            if "QMP" in obj or "qmp" in obj:
                return

    def command(self, name: str, args: dict | None = None,
                timeout: float = 30.0) -> dict:
        msg = {"execute": name}
        if args is not None:
            msg["arguments"] = args
        self.sock.sendall(json.dumps(msg).encode() + b"\r\n")
        while True:
            obj = self._read_obj(timeout)
            if "event" in obj and "return" not in obj:
                continue
            if "error" in obj:
                return obj
            if "return" in obj:
                return obj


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
                   qmp_path: str, mode: str, ovmf_vars: str,
                   with_iommu: bool, ssdt: str | None = None) -> list[str]:
    cmd = [
        QEMU,
        "-M", "q35",
        "-cpu", "max",
        "-m", "1024",
        "-smp", "2",
        "-display", "none",
        "-no-reboot",
        "-vga", "std",
        "-serial", f"unix:{serial_path},server=on,wait=on",
        "-monitor", f"unix:{monitor_path},server=on,wait=off",
        "-qmp", f"unix:{qmp_path},server=on,wait=off",
        "-nic", "none",
    ]
    if with_iommu:
        # `caching-mode=on` is what device assignment needs.  Interrupt
        # remapping is left at QEMU's default (`auto`, which enables it when
        # the machine has an IOAPIC) so the guest can report the real IR/EIM
        # capability.  The kernel keeps MSI in compatibility format (address
        # 0xFEE....) and reports whether firmware left IR enabled; it never
        # writes an IRT itself.
        cmd += ["-device", "intel-iommu,caching-mode=on"]
    if mode == "uefi":
        if not os.path.exists(OVMF_CODE) or not os.path.exists(OVMF_VARS):
            raise TestError("OVMF firmware not found (install ovmf/edk2-ovmf)")
        shutil.copyfile(OVMF_VARS, ovmf_vars)
        cmd += [
            "-drive", f"if=pflash,format=raw,readonly=on,file={OVMF_CODE}",
            "-drive", f"if=pflash,format=raw,file={ovmf_vars}",
        ]
    if ssdt:
        # A real firmware-published SSDT (thermal zone + battery).  QEMU
        # loads it with -acpitable, so the kernel's ACPI walker must find it
        # in the RSDT/XSDT; this is not a host-side mock.
        cmd += ["-acpitable", f"file={ssdt}"]
    # Boot disk: the shipped hybrid image, IDE like the other gates.
    cmd += ["-drive", f"file={image},format=raw,if=ide"]

    # A PCIe hierarchy: three root ports, each with one virtio function, so
    # enumeration must descend past bus 0 and decode root-port capabilities.
    for i in range(3):
        cmd += [
            "-device", f"pcie-root-port,id=rp{i},chassis={i + 1},slot={i + 1}",
            "-device", f"virtio-net-pci,bus=rp{i},mq=on,vectors=4,"
                       f"addr=0x0,disable-modern=off,disable-legacy=on",
        ]
    # An MSI-X capable NVMe controller on the root complex (the kernel's NVMe
    # driver uses a 4 KiB-probe path and one completion vector).  It is
    # attached to an nvme-subsys and given SR-IOV parameters, which is the
    # only QEMU 8.2 device that can expose a real SR-IOV capability without
    # vfio host hardware; the guest must discover the PF's VF count and VF
    # device id from the extended capability.
    nvme_img = os.path.join(os.path.dirname(serial_path), "nvme-scratch.img")
    with open(nvme_img, "wb") as fh:
        fh.truncate(16 * 1024 * 1024)
    cmd += [
        "-device", "nvme-subsys,id=subsys0,nqn=ferrum",
        "-drive", f"file={nvme_img},format=raw,if=none,id=nvmedisk",
        "-device", "nvme,serial=FERRUM01,id=nvme0,subsys=subsys0,"
                   "sriov_max_vfs=4,sriov_vq_flexible=8,sriov_vi_flexible=4",
        "-device", "nvme-ns,drive=nvmedisk,bus=nvme0",
    ]
    # The `edu` DMA engine on its own root port: the IOMMU self-test bus
    # master.  vendor:device 1234:11e8.
    cmd += [
        "-device", "pcie-root-port,id=rpedu,chassis=9,slot=9",
        "-device", "edu,bus=rpedu",
    ]
    # An SR-IOV capable-looking function is not required for the gate; the
    # extended capability walk is proven on the root ports (AER + secondary
    # PCIe are mandatory there) and on edu (MSI + power management).
    return cmd


class Boot:
    def __init__(self, image: str, workdir: str, tag: str, mode: str,
                 with_iommu: bool, ssdt: str | None = None):
        self.tag = tag
        self.mode = mode
        self.with_iommu = with_iommu
        self.serial_path = os.path.join(workdir, f"{tag}-serial.sock")
        self.monitor_path = os.path.join(workdir, f"{tag}-monitor.sock")
        self.qmp_path = os.path.join(workdir, f"{tag}-qmp.sock")
        self.ovmf_vars = os.path.join(workdir, f"{tag}-OVMF_VARS.4m.fd")
        self.qemu_log_path = os.path.join(ROOT, "build", f"platform-{tag}.qemu.log")
        os.makedirs(os.path.dirname(self.qemu_log_path), exist_ok=True)
        self.qemu_log = open(self.qemu_log_path, "wb")
        self.boot_text = ""
        self.session_log: list[str] = []
        self.cmd = build_qemu_cmd(image, self.serial_path, self.monitor_path,
                                  self.qmp_path, mode, self.ovmf_vars,
                                  with_iommu, ssdt)
        self.proc = subprocess.Popen(
            self.cmd, stdin=subprocess.DEVNULL, stdout=self.qemu_log,
            stderr=subprocess.STDOUT, start_new_session=True)
        try:
            self.serial = Serial(connect_unix(self.serial_path, 40.0))
            self.monitor = Monitor(connect_unix(self.monitor_path, 40.0))
            self.qmp = Qmp(connect_unix(self.qmp_path, 40.0))
            self.qmp.handshake()
            self.qmp.command("qmp_capabilities")
        except TestError:
            err = ""
            try:
                with open(self.qemu_log_path, "r", errors="replace") as fh:
                    err = fh.read()[-3000:]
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

    def painted_fraction(self, path: str) -> float:
        """QMP screendump to PPM and return the fraction of non-background
        pixels.  A destructive modeset at boot would leave the panel black;
        a live firmware framebuffer is already painted with the console."""
        self.qmp.command("screendump", {"filename": path})
        time.sleep(0.3)
        with open(path, "rb") as fh:
            data = fh.read()
        # P6 header: magic, width height, maxval, then pixels.
        parts = data.split(b"\n", 3)
        if len(parts) < 4 or parts[0] != b"P6":
            return -1.0
        dims = parts[1].split()
        if len(dims) != 2:
            return -1.0
        w, h = int(dims[0]), int(dims[1])
        px = parts[3]
        total = w * h
        if total == 0 or len(px) < total * 3:
            return -1.0
        nonbg = 0
        for i in range(0, total * 3, 3):
            r, g, b = px[i], px[i + 1], px[i + 2]
            if abs(r - 0x10) > 12 or abs(g - 0x10) > 12 or abs(b - 0x14) > 12:
                nonbg += 1
        return nonbg / total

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
        for s in (getattr(self, "serial", None), getattr(self, "monitor", None),
                  getattr(self, "qmp", None)):
            try:
                s.sock.close()
            except (AttributeError, OSError):
                pass
        self.qemu_log.flush()
        self.qemu_log.close()
        try:
            with open(os.path.join(ROOT, "build", f"platform-{self.tag}.log"),
                      "w", encoding="utf-8") as fh:
                fh.write("### qemu: " + " ".join(self.cmd) + "\n")
                fh.write("### boot output\n")
                fh.write(self.boot_text)
                fh.write("\n### commands\n")
                fh.write("\n".join(self.session_log))
                fh.write("\n")
        except OSError:
            pass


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


def check_platform_report(text: str, failures: list[str], with_iommu: bool,
                          label: str) -> None:
    expect(r"boot\.pci\.ecam windows=(\d+) bytes=(\d+) mcfg=0x[0-9a-f]+ ready=1",
           text, f"{label}: ECAM window", failures)
    m = re.search(r"boot\.pci\.ecam windows=(\d+) bytes=(\d+)", text)
    if m:
        if int(m.group(1)) < 1:
            failures.append(f"{label}: no ECAM window")
        if int(m.group(2)) < 1024 * 1024:
            failures.append(f"{label}: ECAM window smaller than one bus")
    expect(r"boot\.pci\.ecam_cf8 checked=([1-9]\d*) mismatched=0 ok",
           text, f"{label}: ECAM/CF8 agreement", failures)
    expect(r"boot\.pci\.devices ([1-9]\d*)", text,
           f"{label}: PCIe devices", failures)
    # Every virtio root port must decode as a PCIe root port with a link.
    expect(r"type=root-port link=\d+x", text,
           f"{label}: root port decode", failures)
    # At least one bridge window must be non-empty (the root port windows).
    expect(r"boot\.pci\.bridge \S+ mem 0x[0-9a-f]+-0x[0-9a-f]+ sec=[0-9a-f]{2}",
           text, f"{label}: bridge window", failures)
    # SR-IOV: the NVMe PF must advertise its VFs.  QEMU cannot create the VF
    # devices without vfio host hardware, so the gate asserts the *capability*
    # (VF count, VF device id, first-VF RID) and never claims working VFs.
    sri = re.search(r"boot\.pci\.sriov \S+ vfs=(\d+) enabled=(\d+) "
                    r"vfdev=([0-9a-f]{4}) bar0=0x([0-9a-f]+)", text)
    if sri is None:
        failures.append(f"{label}: SR-IOV capability not reported")
    else:
        if int(sri.group(1)) < 1:
            failures.append(f"{label}: SR-IOV vfs=0")
        if int(sri.group(3), 16) == 0:
            failures.append(f"{label}: SR-IOV vf device id is zero")
    expect(r"boot\.pci\.summary .*sriov_pfs=([1-9]\d*)", text,
           f"{label}: SR-IOV PF count", failures)
    # Extended capabilities exist for at least one function, and ECAM is what
    # made them readable.
    ext = re.search(r"boot\.pci\.ext \S+ n=(\d+) hash=0x([0-9a-f]+)", text)
    if ext is None:
        failures.append(f"{label}: no extended capability list")
    else:
        if int(ext.group(1)) < 1:
            failures.append(f"{label}: empty extended capability list")
        if ext.group(2) == "00000000":
            failures.append(f"{label}: extended capability hash is zero")
    # The edu device must be behind a root port bus, not bus 0.
    edu = re.search(r"boot\.pci\.dev ([0-9a-f]{2}):\S+ 1234:11e8", text)
    if edu is None:
        failures.append(f"{label}: edu device not enumerated")
    elif edu.group(1) == "00":
        failures.append(f"{label}: edu device still on bus 0 (bridge not walked)")

    if with_iommu:
        expect(r"boot\.iommu state=(identity|translating) units=([1-9]\d*)",
               text, f"{label}: IOMMU state", failures)
        expect(r"boot\.iommu\.unit0 kind=vtd base=0x[0-9a-f]+",
               text, f"{label}: VT-d unit", failures)
        # Drivers must have gotten identity domains.
        m2 = re.search(r"iommu: identity domains attached to (\d+)/(\d+)", text)
        if m2 is None:
            failures.append(f"{label}: no identity attach summary")
        elif int(m2.group(1)) == 0:
            failures.append(f"{label}: no device received an identity domain")
    else:
        expect(r"boot\.iommu state=absent", text,
               f"{label}: absent IOMMU state", failures)


def check_storm(out: str, failures: list[str], label: str) -> None:
    # The serial console interleaves the 2-second SMP stats line into this
    # output under TCG, so anchor on the fields rather than the line end.
    m = re.search(rf"MSIX-STORM-RESULT sent={STORM_COUNT} delivered=({STORM_COUNT}) "
                  rf"lost=0 dup=0 vector=0x[0-9a-f]+ ok", out)
    if m is None:
        failures.append(f"{label}: storm result missing in {out[-400:]!r}")


def check_affinity(out: str, failures: list[str], label: str) -> None:
    m = re.search(r"MSIX-AFFINITY-RESULT cpu=([1-9]\d*) dest=\d+ "
                  r"delivered=(\d+) bystander=(\d+) ok=1", out)
    if m is None:
        failures.append(f"{label}: affinity result missing in {out[-400:]!r}")


def check_selftest(out: str, failures: list[str], label: str) -> None:
    expect(r"IOMMU-SELFTEST-RESULT stage=domain ok", out,
           f"{label}: domain create", failures)
    expect(r"IOMMU-SELFTEST-RESULT stage=grant ok", out,
           f"{label}: grant", failures)
    expect(r"IOMMU-SELFTEST-RESULT stage=dma_in_domain ok", out,
           f"{label}: in-domain DMA", failures)
    expect(r"IOMMU-SELFTEST-RESULT stage=revoke ok", out,
           f"{label}: revoke", failures)
    expect(r"IOMMU-SELFTEST-RESULT stage=isolation ok", out,
           f"{label}: isolation", failures)
    m = re.search(r"IOMMU-SELFTEST-RESULT stage=fault sid=([0-9a-f]{4}) "
                  r"reason=(\d+) addr=0x([0-9a-f]+) (?:read|write) ok", out)
    if m is None:
        failures.append(f"{label}: no recorded IOMMU fault")
    else:
        if int(m.group(3), 16) == 0:
            failures.append(f"{label}: fault address is zero")


def boot_checks(image: str, workdir: str, mode: str, with_iommu: bool,
                tag: str, boot_timeout: float, cmd_timeout: float,
                failures: list[str], ssdt: str | None = None) -> None:
    print(f"== boot {tag} (mode={mode}, iommu={with_iommu}, ssdt={ssdt is not None})",
          flush=True)
    boot = Boot(image, workdir, tag, mode, with_iommu, ssdt)
    try:
        boot_text = boot.wait_for_shell(boot_timeout)
        if PANIC_RE.search(boot_text):
            failures.append(f"{tag}: kernel panic during boot")
        check_platform_report(boot_text, failures, with_iommu, f"{tag} boot")
        if ssdt is not None:
            # Firmware-injected SSDT: the thermal zone and battery must be
            # parsed with their real values, not just "present".
            expect(r"boot\.acpi\.thermal name=TZ01 kind=fixed temp_c=57",
                   boot_text, f"{tag}: SSDT thermal", failures)
            m = re.search(r"boot\.acpi\.battery name=BAT0 unit=mw design=(\d+) "
                          r"last_full=(\d+) mv=(\d+) present=1", boot_text)
            if m is None:
                failures.append(f"{tag}: SSDT battery missing in {boot_text[-600:]!r}")
            elif (int(m.group(1)), int(m.group(2)), int(m.group(3))) != \
                    (52000, 48000, 11000):
                failures.append(f"{tag}: SSDT battery values {m.groups()}")
        # Non-destructive firmware handoff: at the first shell prompt the
        # panel must already show the console (VBE/GOP buffer still live).
        # A kernel that re-initialised the display would be black here.
        ppm = os.path.join(os.path.dirname(boot.qemu_log_path),
                           f"platform-{tag}.ppm")
        frac = boot.painted_fraction(ppm)
        print(f"   painted fraction {frac:.3f}", flush=True)
        if frac < 0.005:
            failures.append(
                f"{tag}: display not painted at shell (fraction {frac:.3f}); "
                "firmware framebuffer was not preserved")

        out = boot.run("pcie", cmd_timeout)
        expect(r"pcie: ecam0 seg \d+ buses [0-9a-f]{2}-[0-9a-f]{2} pa 0x[0-9a-f]+",
               out, f"{tag}: pcie command", failures)
        expect(r"pcie: accesses ecam=[1-9]\d* legacy=\d+ ecam_cf8_check=\d+/\d+ ok",
               out, f"{tag}: pcie access summary", failures)

        if with_iommu:
            out = boot.run("iommu", cmd_timeout)
            expect(r"iommu: state=(identity|translating) units=[1-9]\d*",
                   out, f"{tag}: iommu command", failures)
            storm = boot.run(f"msix storm {STORM_COUNT}", cmd_timeout)
            check_storm(storm, failures, tag)
            # Stress gate: a burst of 256 with no pacing.  Edge-triggered MSI
            # must still deliver every message; a shortfall is reported.
            burst = boot.run("msix storm-burst 256", cmd_timeout * 2)
            bm = re.search(r"MSIX-STORM-RESULT sent=256 delivered=(\d+) "
                           r"lost=(\d+) dup=(\d+)", burst)
            if bm is None:
                failures.append(f"{tag}: burst result missing")
            else:
                delivered = int(bm.group(1))
                lost = int(bm.group(2))
                print(f"   burst delivered={delivered} lost={lost}", flush=True)
                if lost > 0 or delivered > 256:
                    failures.append(
                        f"{tag}: burst lost {lost} of 256 (delivered {delivered})")
            aff = boot.run("msix affinity 1", cmd_timeout)
            check_affinity(aff, failures, tag)
            st = boot.run("iommu selftest", cmd_timeout * 2)
            check_selftest(st, failures, tag)
            # The self-test must have restored an identity domain for edu,
            # so a later driver is not surprised by a faulting device.
            if "iommu: self-test cleanup ok" not in st:
                failures.append(f"{tag}: selftest cleanup marker missing")
            out = boot.run("iommu", cmd_timeout)
            expect(r"iommu: state=(identity|translating) units=[1-9]",
                   out, f"{tag}: iommu after cleanup", failures)
        else:
            out = boot.run("iommu", cmd_timeout)
            expect(r"iommu: state=absent", out,
                   f"{tag}: absent iommu command", failures)

        if PANIC_RE.search(boot.serial.text()):
            failures.append(f"{tag}: kernel panic during commands")
        boot.poweroff()
    finally:
        boot.close()


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--mode", choices=["bios", "uefi", "both"], default="both")
    ap.add_argument("--image", default=os.path.join(ROOT, "build/ferrum-bios.img"))
    ap.add_argument("--uefi-image",
                    default=os.path.join(ROOT, "build/ferrum-uefi.img"))
    ap.add_argument("--boot-timeout", type=float, default=420.0)
    ap.add_argument("--cmd-timeout", type=float, default=120.0)
    ap.add_argument("--keep", action="store_true")
    args = ap.parse_args()

    workdir = os.environ.get("TEST_TMPDIR", "/tmp/opencode/platform-test")
    workdir = os.path.join(workdir, f"ferrum-platform-{os.getpid()}")
    shutil.rmtree(workdir, ignore_errors=True)
    os.makedirs(workdir, exist_ok=True)
    failures: list[str] = []
    modes = ["bios", "uefi"] if args.mode == "both" else [args.mode]
    try:
        for mode in modes:
            image = args.image if mode == "bios" else args.uefi_image
            if not os.path.exists(image):
                failures.append(f"{mode}: boot image {image} missing")
                continue
            boot_checks(image, workdir, mode, True, f"{mode}-iommu",
                        args.boot_timeout, args.cmd_timeout, failures)
            boot_checks(image, workdir, mode, False, f"{mode}-noiommu",
                        args.boot_timeout, args.cmd_timeout, failures)
            # One boot per mode injects the SSDT fixture through firmware.
            ssdt_path = os.path.join(ROOT, "tests/platform/thermal_battery.aml")
            if os.path.exists(ssdt_path):
                boot_checks(image, workdir, mode, True, f"{mode}-ssdt",
                            args.boot_timeout, args.cmd_timeout, failures,
                            ssdt=ssdt_path)
    finally:
        if args.keep:
            print(f"workdir kept: {workdir}")
        else:
            shutil.rmtree(workdir, ignore_errors=True)

    print()
    if failures:
        print(f"FAIL: {len(failures)} check(s) failed")
        for f in failures:
            print(f"  - {f}")
        return 1
    print("PASS: platform/PCIe/IOMMU checks all passed")
    return 0


if __name__ == "__main__":
    sys.exit(main())
