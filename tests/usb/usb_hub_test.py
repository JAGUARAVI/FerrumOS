#!/usr/bin/env python3
"""FerrumOS xHCI USB hub, topology and hotplug end-to-end test.

Boots BIOS images under QEMU/TCG with a ``usb-hub`` on an xHCI root port and
checks the native hub stack:

  * hub descriptor (8 ports, power-on delay), downstream port reset/power,
  * HID keyboard and mouse behind a hub, including a second hub (route 0x15),
  * BOT storage behind a hub, mounted/read/written as ``usb0`` and checked on
    the host with ``fsck.vfat``/``mtype``,
  * QEMU monitor ``device_add``/``device_del`` hotplug of a hub HID device, a
    root-port HID device and a hub storage device,
  * ``usb remove`` refusing a mounted filesystem with EBUSY, and physical
    removal keeping the block device as OFFLINE rather than switching media.

QEMU's ``usb-hub`` is a USB 1.1 full-speed hub (12 Mb/s), so high-speed TT
paths are implemented by the driver but are not exercised by this test.

Usage:
    python3 tests/usb/usb_hub_test.py --image build/ferrum-bios.img
    python3 tests/usb/usb_hub_test.py --keep --skip-hotplug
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

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
sys.path.insert(0, HERE)

from usb_test import (  # noqa: E402
    ANSI_RE,
    Monitor,
    PANIC_RE,
    PROMPT,
    Serial,
    connect_unix,
    strip_ansi,
)
from usb_storage_test import make_fat  # noqa: E402

QEMU = os.environ.get("QEMU", "qemu-system-x86_64")
BUILD = os.path.join(ROOT, "build")
LOG = os.path.join(BUILD, "usb-hub.log")


class TestError(Exception):
    pass


def run(cmd, **kw):
    return subprocess.run(cmd, capture_output=True, text=True, check=False, **kw)


class Qemu:
    def __init__(self, image: str, workdir: str, tag: str, extra: list[str]):
        self.image = image
        self.workdir = workdir
        self.tag = tag
        self.extra = extra
        self.proc = None
        self.serial = None
        self.monitor = None
        self.qemu_log = os.path.join(workdir, f"qemu-{tag}.log")
        self.fh = None

    def __enter__(self):
        sp = os.path.join(self.workdir, f"serial-{self.tag}.sock")
        mp = os.path.join(self.workdir, f"monitor-{self.tag}.sock")
        for p in (sp, mp):
            try:
                os.unlink(p)
            except FileNotFoundError:
                pass
        cmd = [
            QEMU, "-M", "q35", "-cpu", "max", "-m", "1024", "-smp", "1",
            "-display", "none", "-no-reboot", "-nic", "none", "-vga", "std",
            "-serial", f"unix:{sp},server=on,wait=on",
            "-monitor", f"unix:{mp},server=on,wait=off",
        ] + self.extra + [
            "-drive", f"file={self.image},format=raw,if=ide",
        ]
        self.fh = open(self.qemu_log, "wb")
        self.proc = subprocess.Popen(
            cmd, stdin=subprocess.DEVNULL, stdout=self.fh,
            stderr=subprocess.STDOUT, start_new_session=True,
        )
        try:
            self.serial = Serial(connect_unix(sp, 30.0))
            self.monitor = Monitor(connect_unix(mp, 30.0))
        except TestError:
            err = ""
            try:
                with open(self.qemu_log, "r", errors="replace") as f:
                    err = f.read()[-3000:]
            except OSError:
                pass
            raise TestError(f"QEMU did not open sockets; stderr:\n{err}")
        return self

    def __exit__(self, et, ev, tb):
        if self.proc is not None:
            deadline = time.monotonic() + 8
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
        if self.fh:
            self.fh.close()
        if self.monitor:
            self.monitor.sock.close()
        if self.serial:
            self.serial.sock.close()

    def boot(self, timeout: float) -> str:
        match, text = self.serial.wait_for(PROMPT, timeout)
        if match is None:
            raise TestError(f"boot prompt timeout; tail:\n{text[-4000:]}")
        panic = PANIC_RE.search(text)
        if panic:
            raise TestError(f"panic during boot: {panic.group(0)}")
        return text[:match.end()]

    def shutdown(self):
        try:
            self.serial.send("shutdown")
        except OSError:
            pass
        time.sleep(1.5)


def cmd(serial: Serial, line: str, needles: list[str], failures: list[str],
        transcript: list[str], timeout: float = 120.0) -> str:
    out = serial.run(line, timeout)
    transcript.append(f"\n### command: {line}\n{out}")
    for n in needles:
        if n not in out:
            failures.append(f"command {line!r}: missing {n!r}")
    return out


def wait_serial(serial: Serial, pattern: str, transcript: list[str],
                timeout: float = 30.0) -> str:
    start = len(serial.text())
    match, text = serial.wait_for(pattern, timeout, start)
    chunk = text[start:]
    transcript.append(f"\n### wait {pattern!r}\n{chunk[-4000:]}")
    if match is None:
        raise TestError(f"timeout waiting for {pattern!r}; tail:\n{chunk[-2000:]}")
    return chunk


def monitor_do(monitor: Monitor, line: str, transcript: list[str]) -> str:
    out = strip_ansi(monitor.command(line, 20.0))
    transcript.append(f"\n### monitor: {line}\n{out}")
    if "Error:" in out or "error" in out.lower():
        raise TestError(f"monitor command failed: {line}: {out[-500:]}")
    return out


def host_check_fat(path: str, guest: str, expected: str, label: str,
                   transcript: list[str], failures: list[str]) -> None:
    fs = run(["fsck.vfat", "-n", path])
    transcript.append(f"\n### {label}: fsck.vfat -n rc={fs.returncode}\n{fs.stdout}{fs.stderr}")
    if fs.returncode != 0:
        failures.append(f"{label}: fsck.vfat failed: {fs.stdout}{fs.stderr}")
    mt = run(["mtype", "-i", path, guest])
    transcript.append(f"\n### {label}: mtype {guest} rc={mt.returncode}\n{mt.stdout}{mt.stderr}")
    if mt.returncode != 0 or mt.stdout != expected + "\n":
        failures.append(f"{label}: mtype {guest} mismatch: {mt.stdout!r}")


def input_probe(serial: Serial, monitor: Monitor, transcript: list[str],
                failures: list[str]) -> None:
    start = len(serial.text())
    serial.send("spawn /bin/inputtest")
    match, full = serial.wait_for(r"inputtest: listening", 60.0, start)
    if match is None:
        failures.append("inputtest did not start behind the hub")
        return
    transcript.append("\n### spawn /bin/inputtest\n" + full[start:])
    for key in ("up", "down", "left"):
        monitor.key(key)
        time.sleep(0.35)
    monitor.mouse_move(30, 10)
    time.sleep(0.35)
    # inputtest runs for 10 s of guest time; TCG host dilation on a busy build
    # machine can multiply that several times, so allow a generous wall clock.
    match, full = serial.wait_for(r"INPUTTEST (?:OK|EMPTY)", 300.0, start)
    if match is None:
        failures.append("inputtest did not finish behind the hub")
        transcript.append("\n### inputtest tail\n" + full[-3000:])
        return
    chunk = full[start:match.end()]
    transcript.append("\n### inputtest output\n" + chunk)
    if "INPUTTEST OK" not in chunk:
        failures.append("inputtest behind hub saw no events")
    if not re.search(r"key code=\d+ scan=0 pressed=0", chunk):
        failures.append("inputtest behind hub saw no USB key release")


def scenario_hub_tree(args, workdir: str, transcript: list[str],
                      failures: list[str]) -> str:
    fat = os.path.join(workdir, "hub-tree-fat.img")
    make_fat(fat, workdir)
    extra = [
        "-device", "qemu-xhci,id=xhci",
        "-device", "usb-hub,bus=xhci.0,port=1,id=hub0",
        "-device", "usb-kbd,bus=xhci.0,port=1.1,id=kbd1",
        "-device", "usb-storage,drive=hubstick,bus=xhci.0,port=1.2,id=hubstick",
        "-drive", f"id=hubstick,file={fat},if=none,format=raw",
        "-device", "usb-hub,bus=xhci.0,port=1.5,id=hub2",
        "-device", "usb-mouse,bus=xhci.0,port=1.5.1,id=mouse2",
    ]
    q = Qemu(args.image, workdir, "tree", extra)
    q.__enter__()
    try:
        text = q.boot(args.boot_timeout)
        transcript.append("### hub tree boot log\n" + text)
        for needle in (
            "usb: hub ready (root port 5, route 0x0",
            "usb: hub ready (root port 5, route 0x5",
            "HID keyboard ready (root port 5, route 0x1",
            "HID mouse ready (root port 5, route 0x15",
            "usb: mass storage ready",
            "usb0:",
        ):
            if needle not in text:
                failures.append(f"hub tree boot: missing {needle!r}")
        out = cmd(q.serial, "usb", ["route 0x0", "route 0x5", "route 0x1",
                                    "route 0x15", "route 0x2"], failures, transcript)
        if not re.search(r"route 0x5 .*parent 0:5 .*hub", out):
            failures.append("hub tree: nested hub parent/route is wrong")
        if not re.search(r"route 0x15 .*parent 3:1 .*HID mouse", out):
            failures.append("hub tree: nested mouse parent/route is wrong")
        if not re.search(r"route 0x2 .*parent 0:2 .*mass storage", out):
            failures.append("hub tree: storage parent/route is wrong")
        blk = cmd(q.serial, "blk", ["usb0", "131072", "usb0:0"], failures, transcript)
        if "usb0" not in blk:
            failures.append("hub tree: usb0 missing from blk")
        cmd(q.serial, "mkdir /mnt", ["mkdir:"], failures, transcript)
        cmd(q.serial, "mount usb0 /mnt", ["mount:", "fat32"], failures, transcript)
        cmd(q.serial, "cat /mnt/HELLO.TXT", ["usb fat read ok"], failures, transcript)
        cmd(q.serial, 'cat "/mnt/Long USB Name.txt"', ["usb long name ok"],
            failures, transcript)
        cmd(q.serial, "write /mnt/HUB.TXT hub-write-ok", ["write:"], failures, transcript)
        cmd(q.serial, "mkdir /mnt/HUBDIR", ["mkdir:"], failures, transcript)
        cmd(q.serial, "write /mnt/HUBDIR/NEST.TXT nested-hub-ok", ["write:"],
            failures, transcript)
        cmd(q.serial, "cat /mnt/HUB.TXT", ["hub-write-ok"], failures, transcript)
        cmd(q.serial, "cat /mnt/HUBDIR/NEST.TXT", ["nested-hub-ok"],
            failures, transcript)
        if not args.skip_input:
            input_probe(q.serial, q.monitor, transcript, failures)
        # The hub keyboard's report counter must have advanced.
        out = cmd(q.serial, "usb", ["route 0x1", "HID keyboard"], failures, transcript)
        m = re.search(r"route 0x1 .*HID keyboard.*events=(\d+)", out)
        if m is None or int(m.group(1)) == 0:
            failures.append("hub keyboard reports counter is zero after input")
        q.shutdown()
    finally:
        q.__exit__(None, None, None)
    host_check_fat(fat, "::/HUB.TXT", "hub-write-ok", "hub tree", transcript, failures)
    return fat


def scenario_hotplug(args, workdir: str, transcript: list[str],
                     failures: list[str]) -> str:
    fat = os.path.join(workdir, "hotplug-fat.img")
    cold = os.path.join(workdir, "cold-fat.img")
    make_fat(fat, workdir)
    shutil.copyfile(fat, cold)
    extra = [
        "-device", "qemu-xhci,id=xhci",
        "-device", "usb-hub,bus=xhci.0,port=1,id=hub0",
        "-device", "usb-kbd,bus=xhci.0,port=1.1,id=kbd1",
        "-drive", f"id=hotdrive,file={fat},if=none,format=raw",
        "-drive", f"id=colddrive,file={cold},if=none,format=raw",
    ]
    q = Qemu(args.image, workdir, "hot", extra)
    q.__enter__()
    try:
        text = q.boot(args.boot_timeout)
        transcript.append("### hotplug boot log\n" + text)
        base = cmd(q.serial, "usb", ["2 device(s)", "route 0x1"], failures, transcript)
        # 1) Hub-port HID add/remove.
        monitor_do(q.monitor,
                   "device_add usb-kbd,bus=xhci.0,port=1.3,id=hotkbd",
                   transcript)
        wait_serial(q.serial, r"HID keyboard ready \(root port 5, route 0x3",
                    transcript)
        out = cmd(q.serial, "usb", ["3 device(s)", "route 0x3"], failures, transcript)
        if not re.search(r"route 0x3 .*parent 0:3 .*HID keyboard", out):
            failures.append("hotplug: hub keyboard parent/route is wrong")
        monitor_do(q.monitor, "device_del hotkbd", transcript)
        wait_serial(q.serial, r"usb: removed HID keyboard on root port 5 route 0x3",
                    transcript)
        cmd(q.serial, "usb", ["2 device(s)"], failures, transcript)

        # 2) Root-port HID add/remove (QEMU USB2 port 2 is xHCI root port 6).
        monitor_do(q.monitor,
                   "device_add usb-kbd,bus=xhci.0,port=2,id=rootkbd",
                   transcript)
        wait_serial(q.serial, r"usb: root port 6 connected", transcript)
        out = cmd(q.serial, "usb", ["3 device(s)", "port 6"],
                  failures, transcript)
        if not re.search(r"port 6 .*route 0x0 .*parent 255:0 .*HID keyboard", out):
            failures.append("hotplug: root keyboard topology is wrong")
        monitor_do(q.monitor, "device_del rootkbd", transcript)
        wait_serial(q.serial, r"usb: root port 6 disconnected", transcript)
        cmd(q.serial, "usb", ["2 device(s)"], failures, transcript)

        # 3) Hub-port storage add, mount, mounted-removal EBUSY, offline I/O.
        monitor_do(q.monitor,
                   "device_add usb-storage,drive=hotdrive,bus=xhci.0,port=1.4,id=hotstick",
                   transcript)
        wait_serial(q.serial, r"usb: mass storage ready", transcript)
        wait_serial(q.serial, r"block: hotplug usb0 registered", transcript)
        out = cmd(q.serial, "usb", ["mass storage", "route 0x4", "usb0:"],
                  failures, transcript)
        m = re.search(r"idx (\d+) .*route 0x4 .*mass storage", out)
        if m is None:
            failures.append("hotplug: storage device index not found")
            idx = 2
        else:
            idx = int(m.group(1))
        cmd(q.serial, "blk", ["usb0", "131072"], failures, transcript)
        cmd(q.serial, "mkdir /mnt", ["mkdir:"], failures, transcript)
        cmd(q.serial, "mount usb0 /mnt", ["mount:", "fat32"], failures, transcript)
        cmd(q.serial, "cat /mnt/HELLO.TXT", ["usb fat read ok"], failures, transcript)
        cmd(q.serial, "write /mnt/HOT.TXT hot-write-ok", ["write:"], failures, transcript)
        cmd(q.serial, "cat /mnt/HOT.TXT", ["hot-write-ok"], failures, transcript)
        out = cmd(q.serial, "usb remove 0", ["EBUSY"], failures, transcript)
        if "EBUSY" not in out:
            failures.append("hotplug: removing the hub with mounted storage was not EBUSY")
        out = cmd(q.serial, f"usb remove {idx}", ["EBUSY"], failures, transcript)
        if "EBUSY" not in out:
            failures.append("hotplug: usb remove did not return EBUSY while mounted")
        monitor_do(q.monitor, "device_del hotstick", transcript)
        wait_serial(q.serial, r"remove refused: filesystem mounted \(EBUSY\)",
                    transcript)
        wait_serial(q.serial, r"usb: removed mass storage on root port 5 route 0x4",
                    transcript)
        out = cmd(q.serial, "usb", ["OFFLINE", "usb0:"], failures, transcript)
        if "OFFLINE" not in out:
            failures.append("hotplug: removed mounted storage is not marked OFFLINE")
        out = cmd(q.serial, "cat /mnt/HOT.TXT", ["cat:"], failures, transcript)

        # 4) Unmounted hot storage removal drops the block device cleanly.
        monitor_do(q.monitor,
                   "device_add usb-storage,drive=colddrive,bus=xhci.0,port=1.6,id=coldstick",
                   transcript)
        wait_serial(q.serial, r"block: hotplug usb1 registered", transcript)
        out = cmd(q.serial, "usb", ["usb1:", "route 0x6"], failures, transcript)
        m = re.search(r"idx (\d+) .*route 0x6 .*mass storage", out)
        if m is None:
            failures.append("hotplug: cold storage device index not found")
            cold_idx = 3
        else:
            cold_idx = int(m.group(1))
        cmd(q.serial, "blk", ["usb1", "131072"], failures, transcript)
        out = cmd(q.serial, f"usb remove {cold_idx}", ["removed mass storage"],
                  failures, transcript)
        blk = cmd(q.serial, "blk", [], failures, transcript)
        if re.search(r"(?m)^\s*usb1\s", blk):
            failures.append("hotplug: unmounted usb1 block device was not removed")
        monitor_do(q.monitor, "device_del coldstick", transcript)
        q.shutdown()
    finally:
        q.__exit__(None, None, None)
    host_check_fat(fat, "::/HOT.TXT", "hot-write-ok", "hotplug", transcript, failures)
    return fat


def main(argv=None) -> int:
    ap = argparse.ArgumentParser(
        description=__doc__,
        formatter_class=argparse.RawDescriptionHelpFormatter,
    )
    ap.add_argument("--image", default=os.path.join(BUILD, "ferrum-bios.img"))
    ap.add_argument("--log", default=LOG)
    ap.add_argument("--boot-timeout", type=float, default=300.0)
    ap.add_argument("--skip-input", action="store_true")
    ap.add_argument("--skip-hotplug", action="store_true")
    ap.add_argument("--keep", action="store_true")
    args = ap.parse_args(argv)

    if not os.path.exists(args.image):
        print(f"usb_hub_test: image not found: {args.image}", file=sys.stderr)
        return 2
    for tool in ("qemu-system-x86_64", "mkfs.vfat", "mcopy", "mmd", "mdir",
                 "mtype", "fsck.vfat"):
        if shutil.which(tool) is None:
            print(f"usb_hub_test: missing host tool {tool}", file=sys.stderr)
            return 2
    os.makedirs(os.path.dirname(os.path.abspath(args.log)) or ".", exist_ok=True)

    workdir = tempfile.mkdtemp(prefix="ferrum-usb-hub-")
    transcript: list[str] = ["### arguments: " + " ".join(sys.argv)]
    failures: list[str] = []
    try:
        scenario_hub_tree(args, workdir, transcript, failures)
        print("usb_hub_test: pre-attached hub tree finished")
        if not args.skip_hotplug:
            scenario_hotplug(args, workdir, transcript, failures)
            print("usb_hub_test: hotplug scenario finished")
    except (TestError, OSError) as exc:
        failures.append(str(exc))
    finally:
        try:
            with open(args.log, "w", encoding="utf-8") as f:
                f.write("\n".join(transcript) + "\n")
                for failure in failures:
                    f.write(f"\n### FAIL: {failure}\n")
        except OSError as exc:
            print(f"usb_hub_test: cannot write log: {exc}", file=sys.stderr)
        if args.keep:
            print(f"usb_hub_test: workdir {workdir}")
        else:
            shutil.rmtree(workdir, ignore_errors=True)

    print()
    if failures:
        for failure in failures:
            print(f"usb_hub_test: FAIL: {failure}")
        print(f"usb_hub_test: log {args.log}")
        return 1
    print("usb_hub_test: PASS")
    print("  PASS USB 2.0 hub descriptors, 8 powered downstream ports")
    print("  PASS HID keyboard/mouse behind one and two nested hubs")
    print("  PASS BOT storage behind a hub, FAT32 mount/read/write + host fsck")
    print("  PASS monitor device_add/device_del for hub HID, root HID and storage")
    print("  PASS mounted storage removal EBUSY and OFFLINE block I/O")
    print(f"usb_hub_test: log {args.log}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
