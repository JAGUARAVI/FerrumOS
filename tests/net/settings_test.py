#!/usr/bin/env python3
"""FerrumOS settings CLI + persistence test (QEMU TCG, e1000, serial).

Boots a disposable copy of `build/ferrum-bios.img` twice:

  1. drive `/bin/settings`: defaults, GET/SET, hostname apply, bounded DHCP,
     static apply, theme, invalid arguments, `apply`;
  2. reboot the *same* disk image and prove `/disk/etc/ferrum/settings.conf`
     survived (hostname, net.mode=static, theme) and that `netd` re-applied
     the hostname/static address at boot.

The image is a temp copy; the build image is never modified.

Usage:
    python3 tests/net/settings_test.py --image build/ferrum-bios.img
"""

from __future__ import annotations

import argparse
import os
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import time

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
sys.path.insert(0, HERE)

from net_test import (  # noqa: E402
    PANIC_RE,
    PROMPT,
    QEMU,
    Monitor,
    Serial,
    TestError,
    connect_unix,
)

QEMU_LOG = os.path.join(ROOT, "build", "settings-qemu.log")
LOG_PATH = os.path.join(ROOT, "build", "settings-bios.log")


def free_udp_port() -> int:
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    try:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]
    finally:
        s.close()


def build_cmd(image: str, serial_path: str, monitor_path: str,
              nic: str = "user") -> list[str]:
    if nic == "user":
        net = ["-netdev", "user,id=n0", "-device", "e1000,netdev=n0"]
    else:
        # A link-up NIC with no DHCP server on the other end: the bounded boot
        # attempt must fail, keep the fallback and report ETIMEDOUT.
        local = free_udp_port()
        remote = local - 1 if local == 65535 else local + 1
        net = ["-netdev",
               f"socket,id=n0,udp=127.0.0.1:{remote},localaddr=127.0.0.1:{local}",
               "-device", "e1000,netdev=n0"]
    return [
        QEMU,
        "-M", "q35",
        "-cpu", "max",
        "-m", "1024",
        "-smp", "1",
        "-display", "none",
        "-no-reboot",
        "-vga", "std",
        *net,
        "-serial", f"unix:{serial_path},server=on,wait=on",
        "-monitor", f"unix:{monitor_path},server=on,wait=off",
        "-drive", f"file={image},format=raw,if=ide",
    ]


def boot(image: str, work: str, tag: str, transcript: list[str], timeout: float,
         nic: str = "user", monitor: bool = False):
    serial_path = os.path.join(work, "serial.sock")
    monitor_path = os.path.join(work, "monitor.sock")
    for p in (serial_path, monitor_path):
        try:
            os.unlink(p)
        except OSError:
            pass
    qemu_log = open(QEMU_LOG, "wb")
    proc = subprocess.Popen(
        build_cmd(image, serial_path, monitor_path, nic),
        stdin=subprocess.DEVNULL,
        stdout=qemu_log,
        stderr=subprocess.STDOUT,
        start_new_session=True,
    )
    serial = Serial(connect_unix(serial_path, 25.0))
    mon = Monitor(connect_unix(monitor_path, 25.0)) if monitor else None
    m, boot_text = serial.wait_for(PROMPT, timeout)
    if m is None:
        proc.kill()
        raise TestError(f"{tag}: boot prompt timeout")
    transcript.append(f"\n### {tag} boot\n" + boot_text)
    panic = PANIC_RE.search(boot_text)
    if panic:
        proc.kill()
        raise TestError(f"{tag}: kernel panic: {panic.group(0)}")
    if "net: e1000" not in boot_text:
        raise TestError(f"{tag}: e1000 did not initialise")
    return proc, serial, mon, qemu_log


def shutdown(proc: subprocess.Popen, serial: Serial, qemu_log) -> None:
    try:
        serial.send("shutdown 0")
    except OSError:
        pass
    try:
        proc.wait(timeout=90)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait(timeout=10)
    qemu_log.close()


def need(haystack: str, needle: str, failures: list[str], what: str) -> None:
    if needle not in haystack:
        failures.append(f"{what}: missing {needle!r}")


def need_re(haystack: str, pattern: str, failures: list[str], what: str) -> None:
    if not re.search(pattern, haystack, re.MULTILINE):
        failures.append(f"{what}: no match {pattern!r}")


def main(argv=None) -> int:
    p = argparse.ArgumentParser(description=__doc__,
                                formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--image", default=os.path.join(ROOT, "build", "ferrum-bios.img"))
    p.add_argument("--boot-timeout", type=float, default=300.0)
    p.add_argument("--cmd-timeout", type=float, default=90.0)
    p.add_argument("--log", default=LOG_PATH)
    p.add_argument("--keep", action="store_true")
    args = p.parse_args(argv)

    if not os.path.exists(args.image):
        print(f"settings_test: image not found: {args.image}", file=sys.stderr)
        return 2
    for path in (args.log, QEMU_LOG):
        os.makedirs(os.path.dirname(path) or ".", exist_ok=True)

    work = tempfile.mkdtemp(prefix="ferrum-settings-")
    image = os.path.join(work, "ferrum-bios.img")
    shutil.copyfile(args.image, image)
    transcript: list[str] = []
    failures: list[str] = []
    t0 = time.monotonic()
    proc = serial = mon = qemu_log = None
    try:
        # ---------------- boot 1: CLI + persist ---------------------------
        proc, serial, mon, qemu_log = boot(
            image, work, "boot1", transcript, args.boot_timeout)

        # Let the bounded boot DHCP finish before driving the CLI; this keeps
        # the first command from racing netd's exchange under slow TCG.
        m, text = serial.wait_for(r"net: boot DHCP-(OK|failed)", 25.0)
        transcript.append("\n### boot1 boot DHCP result\n" + text)
        if m is None:
            failures.append("boot1: bounded boot DHCP did not finish")

        out = serial.run("run /bin/settings show", args.cmd_timeout)
        transcript.append("\n### boot1 settings show (defaults)\n" + out)
        need(out, "store: defaults", failures, "defaults show")
        need(out, "hostname=ferrum", failures, "defaults show")
        need(out, "net.mode=dhcp", failures, "defaults show")
        need(out, "runtime hostname=ferrum", failures, "defaults show")
        need_re(out, r"net: link up", failures, "defaults show")

        out = serial.run("run /bin/hostname", args.cmd_timeout)
        transcript.append("\n### boot1 hostname (initial)\n" + out)
        need(out, "ferrum", failures, "initial hostname")

        out = serial.run("run /bin/settings hostname fern-node", args.cmd_timeout)
        transcript.append("\n### boot1 settings hostname\n" + out)
        need(out, "settings: hostname fern-node applied", failures,
             "hostname apply")
        need(out, "exited (0)", failures, "hostname apply")

        out = serial.run("run /bin/settings get hostname", args.cmd_timeout)
        transcript.append("\n### boot1 settings get hostname\n" + out)
        need(out, "fern-node", failures, "get hostname")

        # SYS_HOSTNAME drives /bin/hostname, not just the store.
        out = serial.run("run /bin/hostname", args.cmd_timeout)
        transcript.append("\n### boot1 hostname (after settings)\n" + out)
        need(out, "fern-node", failures, "hostname after apply")

        out = serial.run("run /bin/settings hostname bad!", args.cmd_timeout)
        transcript.append("\n### boot1 invalid hostname\n" + out)
        need(out, "invalid hostname", failures, "invalid hostname")
        need(out, "exited (1)", failures, "invalid hostname")

        out = serial.run("run /bin/settings net dhcp", args.cmd_timeout)
        transcript.append("\n### boot1 settings net dhcp\n" + out)
        need(out, "settings: net.mode=dhcp saved", failures, "net dhcp")
        need_re(out, r"net: source dhcp", failures, "net dhcp")
        need(out, "10.0.2.15", failures, "net dhcp")
        need(out, "exited (0)", failures, "net dhcp")

        out = serial.run("run /bin/settings net static 10.0.2.15/24 10.0.2.2 10.0.2.3",
                         args.cmd_timeout)
        transcript.append("\n### boot1 settings net static\n" + out)
        need(out, "settings: net.mode=static saved", failures, "net static")
        need_re(out, r"net: source static", failures, "net static")
        need(out, "10.0.2.15/24", failures, "net static")
        need(out, "exited (0)", failures, "net static")

        out = serial.run("run /bin/settings set theme ferrum-dark", args.cmd_timeout)
        transcript.append("\n### boot1 settings set theme\n" + out)
        need(out, "theme=ferrum-dark saved", failures, "set theme")

        out = serial.run("run /bin/settings get net.mode", args.cmd_timeout)
        transcript.append("\n### boot1 get net.mode\n" + out)
        need(out, "static", failures, "get net.mode")

        out = serial.run("run /bin/settings get theme", args.cmd_timeout)
        transcript.append("\n### boot1 get theme\n" + out)
        need(out, "ferrum-dark", failures, "get theme")

        # Invalid arguments must be rejected with a non-zero exit status.
        for cmd, marker in (
            ("run /bin/settings get nosuch", "unknown key"),
            ("run /bin/settings set net.prefix 99", "invalid value"),
            ("run /bin/settings net static 10.0.2.15/33 10.0.2.2", "expected <ip/prefix>"),
            ("run /bin/settings bogus", "usage: settings show"),
        ):
            out = serial.run(cmd, args.cmd_timeout)
            transcript.append(f"\n### boot1 invalid: {cmd}\n" + out)
            need(out, marker, failures, f"invalid {cmd}")
            need(out, "exited (1)", failures, f"invalid {cmd}")

        # A rejected static configuration must not overwrite the saved values.
        out = serial.run("run /bin/settings net static 127.0.0.1/8 127.0.0.1",
                         args.cmd_timeout)
        transcript.append("\n### boot1 invalid unicast static\n" + out)
        need(out, "must be unicast", failures, "invalid unicast static")
        need(out, "exited (1)", failures, "invalid unicast static")
        out = serial.run("run /bin/settings get net.ip", args.cmd_timeout)
        transcript.append("\n### boot1 get net.ip after rejection\n" + out)
        need(out, "10.0.2.15", failures, "rejected config persistence")

        out = serial.run("run /bin/settings apply", args.cmd_timeout)
        transcript.append("\n### boot1 settings apply\n" + out)
        need(out, "apply: hostname fern-node", failures, "apply")
        need(out, "apply: net.mode=static", failures, "apply")
        need(out, "apply: OK", failures, "apply")

        out = serial.run("run /bin/settings show", args.cmd_timeout)
        transcript.append("\n### boot1 settings show (final)\n" + out)
        need(out, "store: loaded", failures, "final show")
        need(out, "hostname=fern-node", failures, "final show")
        need(out, "net.mode=static", failures, "final show")
        need(out, "theme=ferrum-dark", failures, "final show")
        need(out, "runtime hostname=fern-node", failures, "final show")
        need_re(out, r"net: source static", failures, "final show")

        out = serial.run("stat /disk/etc/ferrum/settings.conf", args.cmd_timeout)
        transcript.append("\n### boot1 store mode\n" + out)
        need(out, "mode=0o100644", failures, "store mode")
        out = serial.run("stat /disk/etc/ferrum", args.cmd_timeout)
        transcript.append("\n### boot1 store dir mode\n" + out)
        need(out, "mode=0o40755", failures, "store dir mode")

        shutdown(proc, serial, qemu_log)
        proc = serial = mon = qemu_log = None
        transcript.append("\n### boot1 shutdown\n")

        # ---------------- boot 2: persistence + boot apply -----------------
        proc, serial, mon, qemu_log = boot(
            image, work, "boot2", transcript, args.boot_timeout, monitor=True)

        # netd's boot apply log line is the evidence that the persisted file
        # was re-applied, not merely read back by the CLI.
        m, text = serial.wait_for(r"net: settings hostname=fern-node", 15.0)
        transcript.append("\n### boot2 netd settings apply\n" + text)
        if m is None:
            failures.append("boot apply: no 'net: settings hostname=fern-node' line")
        m, text = serial.wait_for(r"net: settings net.mode=static", 10.0)
        transcript.append("\n### boot2 netd static apply\n" + text)
        if m is None:
            failures.append("boot apply: no 'net: settings net.mode=static' line")

        out = serial.run("run /bin/settings show", args.cmd_timeout)
        transcript.append("\n### boot2 settings show (persisted)\n" + out)
        need(out, "store: loaded", failures, "boot2 show")
        need(out, "hostname=fern-node", failures, "boot2 show")
        need(out, "net.mode=static", failures, "boot2 show")
        need(out, "net.ip=10.0.2.15", failures, "boot2 show")
        need(out, "net.prefix=24", failures, "boot2 show")
        need(out, "theme=ferrum-dark", failures, "boot2 show")
        need(out, "runtime hostname=fern-node", failures, "boot2 show")
        need_re(out, r"net: source static", failures, "boot2 show")

        out = serial.run("run /bin/hostname", args.cmd_timeout)
        transcript.append("\n### boot2 hostname\n" + out)
        need(out, "fern-node", failures, "boot2 hostname")

        out = serial.run("run /bin/settings apply", args.cmd_timeout)
        transcript.append("\n### boot2 settings apply\n" + out)
        need(out, "apply: OK", failures, "boot2 apply")

        # Static -> DHCP is a live transition and is persisted for next boot.
        out = serial.run("run /bin/settings net dhcp", args.cmd_timeout)
        transcript.append("\n### boot2 settings net dhcp\n" + out)
        need(out, "settings: net.mode=dhcp saved", failures, "boot2 dhcp")
        need_re(out, r"net: source dhcp", failures, "boot2 dhcp")
        need(out, "10.0.2.15", failures, "boot2 dhcp")

        out = serial.run("run /bin/settings get net.mode", args.cmd_timeout)
        transcript.append("\n### boot2 get net.mode\n" + out)
        need(out, "dhcp", failures, "boot2 get net.mode")

        # Carrier-down DHCP must return the exact ENETDOWN errno (-41), not a
        # generic failure.  QMP is the control plane, as in the link tests.
        if mon is None:
            failures.append("boot2: monitor missing for link-down errno test")
        else:
            mon.command("set_link n0 off")
            time.sleep(1.0)
            out = serial.run("run /bin/settings net dhcp", args.cmd_timeout)
            transcript.append("\n### boot2 DHCP while link down\n" + out)
            need(out, "errno -41 ENETDOWN", failures, "link-down errno")
            need(out, "exited (1)", failures, "link-down errno")

        shutdown(proc, serial, qemu_log)
        proc = serial = mon = qemu_log = None
        transcript.append("\n### boot2 shutdown\n")

        # ---------------- boot 3: no DHCP server -> timeout + fallback -----
        no_dhcp = os.path.join(work, "no-dhcp.img")
        shutil.copyfile(args.image, no_dhcp)
        proc, serial, mon, qemu_log = boot(
            no_dhcp, work, "boot3-no-dhcp", transcript, args.boot_timeout,
            nic="socket")
        m, text = serial.wait_for(
            r"keeping fallback 10\.0\.2\.15/24", 20.0)
        transcript.append("\n### boot3 boot DHCP failure\n" + text)
        if m is None:
            failures.append("boot3: boot DHCP did not fail without a server")
        need(text, "net: boot DHCP failed", failures, "boot3 fallback")
        need(text, "keeping fallback 10.0.2.15/24", failures, "boot3 fallback")

        out = serial.run("run /bin/settings show", args.cmd_timeout)
        transcript.append("\n### boot3 settings show (fallback)\n" + out)
        need_re(out, r"net: source static", failures, "boot3 show")
        need(out, "dhcp attempts 1, failures 1", failures, "boot3 show")
        need(out, "10.0.2.15/24", failures, "boot3 show")

        out = serial.run("run /bin/settings net dhcp", args.cmd_timeout)
        transcript.append("\n### boot3 DHCP timeout errno\n" + out)
        need(out, "errno -10 ETIMEDOUT", failures, "DHCP timeout errno")
        need(out, "exited (1)", failures, "DHCP timeout errno")

        shutdown(proc, serial, qemu_log)
        proc = serial = mon = qemu_log = None
        transcript.append("\n### boot3 shutdown\n")
    except TestError as exc:
        failures.append(str(exc))
        if proc is not None:
            proc.kill()
            proc.wait(timeout=10)
    finally:
        if qemu_log is not None:
            qemu_log.close()
        if not args.keep:
            shutil.rmtree(work, ignore_errors=True)

    elapsed = time.monotonic() - t0
    with open(args.log, "w") as fh:
        fh.write("".join(transcript))
        fh.write(f"\n### elapsed {elapsed:.1f}s\n")
        if failures:
            fh.write("### FAIL\n")
            for f in failures:
                fh.write("  - " + f + "\n")
        else:
            fh.write("### PASS\n")
    print(f"settings_test: log {args.log}")
    if failures:
        print(f"settings_test: FAIL ({len(failures)} issue(s))")
        for f in failures:
            print("  - " + f)
        return 1
    print(f"settings_test: PASS in {elapsed:.1f}s")
    return 0


if __name__ == "__main__":
    sys.exit(main())
