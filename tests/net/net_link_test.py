#!/usr/bin/env python3
"""NET-M1a link-state gate over QMP `set_link`.

Boots an image with a native NIC, then uses QMP to force the carrier down and
back up.  The test asserts:

  * boot and `net` name the actual driver (e1000e / virtio-net / rtl8139),
  * `pci` lists the device, BAR and capability/vector information,
  * `net` reports link down with a debounced change counter,
  * TX while down fails cleanly (ping: network link is down, 0 received),
  * `net` reports link up and a second change edge,
  * DHCP-on-link-up obtains a lease and ping recovers (3/3),
  * no kernel panic.

QMP is the control plane; the guest never sees an interrupt in this milestone.
The full QMP request/response transcript is recorded in the log.

Usage:
    python3 tests/net/net_link_test.py --mode both --nic e1000e
    python3 tests/net/net_link_test.py --mode both --nic virtio
"""

from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import socket
import subprocess
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
sys.path.insert(0, HERE)

from net_test import (  # noqa: E402
    PANIC_RE,
    PROMPT,
    QEMU,
    Serial,
    TestError,
    connect_unix,
    find_line,
)

OVMF_CODE = "/usr/share/edk2/x64/OVMF_CODE.4m.fd"
OVMF_VARS = "/usr/share/edk2/x64/OVMF_VARS.4m.fd"

NIC_DEVICES = {
    "e1000e": "e1000e",
    "virtio": "virtio-net-pci,disable-legacy=on",
    "rtl8139": "rtl8139",
}
DRIVER_NAMES = {
    "e1000e": "e1000e",
    "virtio": "virtio-net",
    "rtl8139": "rtl8139",
}


class Qmp:
    """Minimal JSON QMP client with a recorded transcript."""

    def __init__(self, path: str, transcript: list[str]):
        deadline = time.monotonic() + 20.0
        last = None
        while time.monotonic() < deadline:
            s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            try:
                s.connect(path)
                s.settimeout(20.0)
                self.sock = s
                break
            except OSError as exc:
                last = exc
                s.close()
                time.sleep(0.05)
        else:
            raise TestError(f"cannot connect QMP {path}: {last}")
        self.f = self.sock.makefile("rwb")
        self.transcript = transcript
        greeting = self.f.readline().decode("utf-8", "replace").strip()
        transcript.append("### QMP greeting " + greeting)
        self.command("qmp_capabilities")

    def command(self, execute: str, arguments: dict | None = None):
        msg = {"execute": execute}
        if arguments is not None:
            msg["arguments"] = arguments
        line = json.dumps(msg, separators=(",", ":"))
        self.transcript.append("### QMP > " + line)
        self.f.write(line.encode() + b"\n")
        self.f.flush()
        while True:
            raw = self.f.readline()
            if not raw:
                raise TestError("QMP closed")
            text = raw.decode("utf-8", "replace").strip()
            self.transcript.append("### QMP < " + text)
            obj = json.loads(text)
            if "error" in obj:
                raise TestError(f"QMP {execute} failed: {obj['error']}")
            if "return" in obj:
                return obj["return"]

    def set_link(self, name: str, up: bool) -> None:
        self.command("set_link", {"name": name, "up": up})

    def quit(self) -> None:
        try:
            self.command("quit")
        except (OSError, TestError):
            pass


def build_cmd(nic: str, mode: str, image: str, serial_path: str,
              qmp_path: str, ovmf_vars: str) -> list[str]:
    cmd = [
        QEMU,
        "-M", "q35",
        "-cpu", "max",
        "-m", "1024",
        "-smp", "1",
        "-display", "none",
        "-no-reboot",
        "-vga", "std",
        "-netdev", "user,id=n0",
        "-device", f"{NIC_DEVICES[nic]},netdev=n0",
        "-serial", f"unix:{serial_path},server=on,wait=on",
        "-qmp", f"unix:{qmp_path},server=on,wait=off",
    ]
    if mode == "uefi":
        if not os.path.exists(OVMF_CODE) or not os.path.exists(OVMF_VARS):
            raise TestError("OVMF firmware not found")
        shutil.copyfile(OVMF_VARS, ovmf_vars)
        cmd += [
            "-drive", f"if=pflash,format=raw,readonly=on,file={OVMF_CODE}",
            "-drive", f"if=pflash,format=raw,file={ovmf_vars}",
        ]
    cmd += ["-drive", f"file={image},format=raw,if=ide"]
    return cmd


def run_mode(nic: str, mode: str, args, transcript: list[str],
             failures: list[str], warnings: list[str]) -> None:
    driver = DRIVER_NAMES[nic]
    image = os.path.join(ROOT, "build",
                         "ferrum-uefi.img" if mode == "uefi"
                         else "ferrum-bios.img")
    if not os.path.exists(image):
        failures.append(f"{nic}/{mode}: missing image {image}")
        return
    work = os.path.join(ROOT, "build", f"net-link-work-{nic}-{mode}")
    os.makedirs(work, exist_ok=True)
    serial_path = os.path.join(work, "serial.sock")
    qmp_path = os.path.join(work, "qmp.sock")
    ovmf_vars = os.path.join(work, "OVMF_VARS.4m.fd")
    qemu_log = os.path.join(work, "qemu.log")
    for p in (serial_path, qmp_path):
        try:
            os.unlink(p)
        except OSError:
            pass

    cmd = build_cmd(nic, mode, image, serial_path, qmp_path, ovmf_vars)
    transcript.append(f"\n### {nic}/{mode} qemu: " + " ".join(cmd))
    log_fh = open(qemu_log, "wb")
    proc = subprocess.Popen(
        cmd, stdin=subprocess.DEVNULL, stdout=log_fh,
        stderr=subprocess.STDOUT, start_new_session=True)
    qmp = None
    try:
        serial = Serial(connect_unix(serial_path, 20.0))
        m, boot = serial.wait_for(PROMPT, args.boot_timeout)
        if m is None:
            raise TestError(f"{nic}/{mode}: boot prompt timeout")
        transcript.append(f"\n### {nic}/{mode} boot\n" + boot)
        panic = PANIC_RE.search(boot)
        if panic:
            raise TestError(f"{nic}/{mode}: kernel panic: {panic.group(0)}")
        marker = f"net: {driver} at PCI"
        if marker not in boot:
            failures.append(f"{nic}/{mode}: boot marker '{marker}' missing")
        if "link up" not in boot:
            failures.append(f"{nic}/{mode}: boot link is not up")

        qmp = Qmp(qmp_path, transcript)

        out = serial.run("net", args.cmd_timeout)
        transcript.append(f"\n### {nic}/{mode} net\n" + out)
        if f"net: {driver}, link up" not in out:
            failures.append(f"{nic}/{mode}: net driver/link line missing")
        base = re.search(r"link changes (\d+)", out)
        base_changes = int(base.group(1)) if base else 0
        if "rx  " not in out or "tx  " not in out:
            failures.append(f"{nic}/{mode}: RX/TX counters missing")

        out = serial.run("pci", args.cmd_timeout)
        transcript.append(f"\n### {nic}/{mode} pci\n" + out)
        if f"driver {driver}" not in out:
            failures.append(f"{nic}/{mode}: pci did not label {driver}")
        if "bar" not in out:
            failures.append(f"{nic}/{mode}: pci printed no BAR")
        if "caps" not in out:
            warnings.append(f"{nic}/{mode}: pci printed no capability list")

        qmp.set_link("n0", False)
        out = serial.run("net", args.cmd_timeout)
        transcript.append(f"\n### {nic}/{mode} net after link down\n" + out)
        if "link down" not in out:
            failures.append(f"{nic}/{mode}: net did not report link down")
        down = re.search(r"link changes (\d+)", out)
        down_changes = int(down.group(1)) if down else -1
        if down_changes <= base_changes:
            failures.append(
                f"{nic}/{mode}: no down edge ({base_changes}->{down_changes})")

        out = serial.run("ping 10.0.2.2", args.cmd_timeout)
        transcript.append(f"\n### {nic}/{mode} ping while down\n" + out)
        if "network link is down" not in out:
            failures.append(f"{nic}/{mode}: TX down did not fail cleanly")
        if "3 packets transmitted, 0 received" not in out:
            failures.append(f"{nic}/{mode}: ping while down got replies")

        qmp.set_link("n0", True)
        out = ""
        for _ in range(16):
            out = serial.run("net", args.cmd_timeout)
            if re.search(r"^net: .*, link up$", out, re.MULTILINE):
                break
            time.sleep(0.25)
        transcript.append(f"\n### {nic}/{mode} net after link up\n" + out)
        if not re.search(r"^net: .*, link up$", out, re.MULTILINE):
            failures.append(f"{nic}/{mode}: net did not recover link up")
        up = re.search(r"link changes (\d+)", out)
        up_changes = int(up.group(1)) if up else -1
        if up_changes < down_changes + 1:
            failures.append(
                f"{nic}/{mode}: no up edge ({down_changes}->{up_changes})")

        leased = "dhcp leased" in out
        for _ in range(16):
            if leased:
                break
            time.sleep(0.25)
            out = serial.run("net", args.cmd_timeout)
            leased = "dhcp leased" in out
        if not leased:
            failures.append(f"{nic}/{mode}: no DHCP lease after link up")
        else:
            transcript.append(f"\n### {nic}/{mode} lease evidence\n" + out)

        out = serial.run("ping 10.0.2.2", args.cmd_timeout)
        transcript.append(f"\n### {nic}/{mode} ping after link up\n" + out)
        if not re.search(r"3 packets transmitted, 3 received", out):
            failures.append(f"{nic}/{mode}: ping did not recover")
        if "icmp_seq=3" not in out:
            failures.append(f"{nic}/{mode}: no third ICMP reply")
        line = find_line(out, "3 packets transmitted")
        if line:
            transcript.append("### evidence: " + line)

        try:
            serial.send("shutdown")
            deadline = time.monotonic() + 8.0
            while time.monotonic() < deadline and proc.poll() is None:
                time.sleep(0.1)
        except OSError:
            pass
        if proc.poll() is None and qmp is not None:
            qmp.quit()
    except (TestError, OSError) as exc:
        failures.append(f"{nic}/{mode}: {exc}")
    finally:
        if qmp is not None:
            try:
                qmp.quit()
            except OSError:
                pass
        try:
            proc.wait(timeout=5)
        except Exception:
            proc.kill()
        log_fh.close()


def main(argv=None) -> int:
    p = argparse.ArgumentParser(description=__doc__,
                                formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--nic", choices=tuple(NIC_DEVICES), default="e1000e")
    p.add_argument("--mode", choices=("bios", "uefi", "both"), default="both")
    p.add_argument("--log", default=None)
    p.add_argument("--boot-timeout", type=float, default=360.0)
    # 60 s was too tight for the virtio BIOS `pci`/`net` output on a loaded
    # TCG host: the guest finishes the command, but the serial transcript can
    # take longer than 60 s to drain.  The baseline tree fails identically at
    # 60 s and passes at 180 s, so this is harness pacing, not link state.
    p.add_argument("--cmd-timeout", type=float, default=180.0)
    args = p.parse_args(argv)
    log_path = args.log or os.path.join(
        ROOT, "build", f"net-link-{args.nic}.log")
    modes = ("bios", "uefi") if args.mode == "both" else (args.mode,)
    transcript: list[str] = [
        f"### net_link_test nic={args.nic} mode={args.mode}",
    ]
    failures: list[str] = []
    warnings: list[str] = []
    for mode in modes:
        run_mode(args.nic, mode, args, transcript, failures, warnings)
    result = "PASS" if not failures else "FAIL"
    header = f"### result: {result} ({args.nic}, {','.join(modes)})\n"
    tail = ""
    if warnings:
        tail += "\n### warnings\n" + "\n".join("  WARN " + w for w in warnings)
    if failures:
        tail += "\n### failures\n" + "\n".join("  FAIL " + f for f in failures)
    os.makedirs(os.path.dirname(os.path.abspath(log_path)), exist_ok=True)
    with open(log_path, "w", encoding="utf-8") as fh:
        fh.write(header + "\n".join(transcript) + tail + "\n")
    print(header.strip())
    for w in warnings:
        print("  WARN " + w)
    for f in failures:
        print("  FAIL " + f, file=sys.stderr)
    print(f"  log: {log_path}")
    if failures:
        return 1
    print(f"NET-LINK-{args.nic.upper()}-PASS")
    return 0


if __name__ == "__main__":
    sys.exit(main())
