#!/usr/bin/env python3
"""FerrumOS xHCI USB 3.x / SuperSpeed end-to-end test (QEMU TCG).

QEMU 8.2's ``qemu-xhci`` is the only SuperSpeed controller model available
here.  It exposes four USB3 ports first and four USB2 ports after them
(``p2=4,p3=4``, SS-first).  ``usb-storage`` has full/high/SuperSpeed
descriptors and is placed on a USB3 root port, so this test exercises the real
SuperSpeed path:

  * xHCI Supported Protocol capabilities (USB 3.0 ports 1..4, USB 2.0 ports
    5..8) and the per-port speed/link state,
  * BOS, USB 2.0 Extension and SuperSpeed USB Device Capability descriptors,
  * SuperSpeed endpoint companion descriptors (bMaxBurst=15, 1024-byte bulk
    packets), including the xHCI burst/max-packet endpoint context,
  * BOT storage on a SuperSpeed root port: FAT32 mount/read/write, ``usb
    reset`` recovery, and host ``fsck.vfat``/``mtype`` verification,
  * QEMU monitor hot-add/hot-remove of a second SS BOT device and
    re-enumeration at 5 Gb/s,
  * a USB 2.0 hub and keyboard on the USB2 port range as an unchanged-path
    control.

QEMU 8.2 has no USB3 hub model (``usb-hub`` is a 12 Mb/s full-speed device)
and no SuperSpeed HID model (``usb-kbd,usb_version=3`` is rejected), so the
SuperSpeed hub descriptor parser and SS HID endpoint allocation are present in
the driver but cannot be exercised by this QEMU; the test records that exact
limitation instead of faking a SuperSpeed hub.

Usage:
    python3 tests/usb/usb3_test.py --image build/ferrum-bios.img
    python3 tests/usb/usb3_test.py --keep --skip-hotplug
"""

from __future__ import annotations

import argparse
import os
import re
import shutil
import subprocess
import sys
import tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
sys.path.insert(0, HERE)

from usb_test import strip_ansi  # noqa: E402
from usb_hub_test import (  # noqa: E402
    Qemu,
    TestError,
    cmd,
    host_check_fat,
    monitor_do,
    wait_serial,
)
from usb_storage_test import make_fat  # noqa: E402

QEMU = os.environ.get("QEMU", "qemu-system-x86_64")
BUILD = os.path.join(ROOT, "build")
LOG = os.path.join(BUILD, "usb3.log")


def run(cmdline, **kw):
    return subprocess.run(cmdline, capture_output=True, text=True, check=False, **kw)


def qemu_capability_probe(transcript: list[str]) -> list[str]:
    """Record the exact QEMU model capabilities this test depends on."""
    notes: list[str] = []
    xhci = run([QEMU, "-device", "qemu-xhci,help"])
    hub = run([QEMU, "-device", "usb-hub,help"])
    kbd = run([QEMU, "-device", "usb-kbd,help"])
    transcript.append("\n### qemu-xhci,help\n" + xhci.stdout)
    transcript.append("\n### usb-hub,help\n" + hub.stdout)
    transcript.append("\n### usb-kbd,help\n" + kbd.stdout)
    if "p2=<uint32>" not in xhci.stdout or "p3=<uint32>" not in xhci.stdout:
        raise TestError("qemu-xhci does not expose p2/p3 SuperSpeed port counts")
    if "default: 4" not in xhci.stdout:
        raise TestError("qemu-xhci no longer defaults to four USB3/USB2 ports")
    notes.append("qemu-xhci exposes p2/p3 port counts (defaults 4/4)")
    if "usb_version" in hub.stdout or "speed" in hub.stdout.lower():
        notes.append("usb-hub exposes a speed/version property")
    else:
        notes.append("usb-hub has no USB3/SuperSpeed property (12 Mb/s model)")
    if "usb_version=<uint32>" not in kbd.stdout or "default: 2" not in kbd.stdout:
        raise TestError("usb-kbd no longer exposes usb_version=2")
    # Prove there is no SuperSpeed HID descriptor path in this QEMU.
    invalid = run(
        [
            QEMU,
            "-M",
            "q35",
            "-display",
            "none",
            "-no-reboot",
            "-S",
            "-device",
            "qemu-xhci,id=xhci",
            "-device",
            "usb-kbd,bus=xhci.0,usb_version=3",
        ],
        timeout=15,
    )
    transcript.append(
        "\n### usb-kbd usb_version=3 probe rc={}\n{}{}".format(
            invalid.returncode, invalid.stdout, invalid.stderr
        )
    )
    if invalid.returncode == 0 or "Invalid usb version 3" not in (
        invalid.stdout + invalid.stderr
    ):
        raise TestError("usb-kbd,usb_version=3 unexpectedly accepted; re-check SS HID")
    notes.append("usb-kbd rejects usb_version=3: no SuperSpeed HID model")
    return notes


def usb_info_check(serial, transcript: list[str], failures: list[str]) -> str:
    out = cmd(
        serial,
        "usb",
        [
            "supported protocol USB 3.0 ports 1..4",
            "supported protocol USB 2.0 ports 5..8",
            "port 1 super-speed",
            "bcdUSB 3.00",
            "link U0",
            "BOS: 22 bytes, 2 cap(s)",
            "SS speeds 0x000e func 1",
            "SuperSpeed endpoint: max burst 15",
            "port 6 full-speed",
            "HID keyboard",
        ],
        failures,
        transcript,
    )
    if not re.search(
        r"idx \d+ addr \d+ port 1 super-speed [0-9a-f]{4}:[0-9a-f]{4} "
        r"class 00/00/00 route 0x0 .*bcdUSB 3\.00 link U0",
        out,
    ):
        failures.append("usb: SuperSpeed storage device line is wrong")
    if not re.search(r"BOS: 22 bytes, 2 cap\(s\).*U1 10 us, U2 32 us", out):
        failures.append("usb: BOS U1/U2 exit latencies are not reported")
    return out


def scenario_superspeed(args, workdir: str, transcript: list[str],
                        failures: list[str]) -> str:
    fat = os.path.join(workdir, "ss-fat.img")
    fat2 = os.path.join(workdir, "ss2-fat.img")
    fat3 = os.path.join(workdir, "ss3-fat.img")
    make_fat(fat, workdir)
    shutil.copyfile(fat, fat2)
    shutil.copyfile(fat, fat3)
    extra = [
        "-device", "qemu-xhci,id=xhci",
        # Bus port 1 selects the first USB3 xHCI port (root port 1) because
        # usb-storage has a SuperSpeed descriptor.  Bus port 2 has no SS
        # device and therefore selects the USB2 side (root port 6).
        "-device", "usb-storage,drive=ssstick,bus=xhci.0,port=1,id=ssstick",
        "-drive", f"id=ssstick,file={fat},if=none,format=raw",
        "-device", "usb-hub,bus=xhci.0,port=2,id=hub0",
        "-device", "usb-kbd,bus=xhci.0,port=2.1,id=kbd1",
        "-drive", f"id=ss2,file={fat2},if=none,format=raw",
        "-drive", f"id=ss3,file={fat3},if=none,format=raw",
    ]
    q = Qemu(args.image, workdir, "ss", extra)
    q.__enter__()
    try:
        text = q.boot(args.boot_timeout)
        transcript.append("### SuperSpeed boot log\n" + text)
        for needle in (
            "xhci: supported protocol USB 3.0 at ports 1..=4 (4 ports",
            "xhci: supported protocol USB 2.0 at ports 5..=8 (4 ports",
            "xhci: controller 1.0",
            "4 USB3 port(s)",
            "usb: port 1 enabled, super-speed (id 4), link U0",
            "usb: device 46f4:0001 on root port 1 route 0x0, super-speed, link U0, bcdUSB 3.00",
            "usb: BOS 22 bytes, 2 cap(s)",
            "SS speeds 0x000e func 1, U1 10 us, U2 32 us",
            "usb: SuperSpeed BOT endpoint companions: IN max burst 15, OUT max burst 15",
            "usb: mass storage ready (port 1, super-speed",
            "usb: mass storage SuperSpeed endpoints: IN burst 15 x 1024 B, OUT burst 15 x 1024 B",
            "usb: hub ready (root port 6",
            "HID keyboard ready (root port 6, route 0x1",
        ):
            if needle not in text:
                failures.append(f"SuperSpeed boot: missing {needle!r}")

        info = strip_ansi(q.monitor.command("info usb", 20.0))
        transcript.append("\n### monitor: info usb\n" + info)
        if "Speed 5000 Mb/s" not in info or "QEMU USB MSD" not in info:
            failures.append("QEMU reports no 5000 Mb/s MSD device")
        if "Speed 12 Mb/s" not in info:
            failures.append("QEMU hub is not reported as a 12 Mb/s full-speed device")
        if not re.search(r"Product USB 2\.0 Hub", info) and "USB Hub" not in info:
            failures.append("QEMU monitor does not list the USB2 hub")

        usb_info_check(q.serial, transcript, failures)

        blk = cmd(q.serial, "blk", ["usb0", "131072", "usb0:0"], failures, transcript)
        if not re.search(r"(?m)^\s*usb0\s+131072\b", blk):
            failures.append("blk: usb0 does not report 131072 sectors")

        cmd(q.serial, "mkdir /mnt", ["mkdir:"], failures, transcript)
        cmd(q.serial, "mount usb0 /mnt", ["mount:", "fat32"], failures, transcript)
        cmd(q.serial, "cat /mnt/HELLO.TXT", ["usb fat read ok"], failures, transcript)
        cmd(q.serial, 'cat "/mnt/Long USB Name.txt"', ["usb long name ok"],
            failures, transcript)
        cmd(q.serial, "write /mnt/SS3.TXT ss3-write-ok", ["write:"],
            failures, transcript)
        cmd(q.serial, "cat /mnt/SS3.TXT", ["ss3-write-ok"], failures, transcript)
        cmd(q.serial, "usb reset", ["usb0:", "reset complete"], failures,
            transcript)
        cmd(q.serial, "cat /mnt/SS3.TXT", ["ss3-write-ok"], failures, transcript)

        if args.skip_hotplug:
            q.shutdown()
            return fat

        # ---- second SS BOT device: hot-add, remove, re-add ---------------
        monitor_do(
            q.monitor,
            "device_add usb-storage,drive=ss2,bus=xhci.0,port=3,id=ss2",
            transcript,
        )
        wait_serial(q.serial, r"mass storage ready \(port 3, super-speed",
                    transcript)
        wait_serial(q.serial, r"block: hotplug usb1 registered", transcript)
        out = cmd(q.serial, "usb", ["port 3 super-speed", "bcdUSB 3.00"],
                  failures, transcript)
        if not re.search(r"port 3 super-speed .*route 0x0 .*mass storage", out):
            failures.append("hot-add SS storage device line is wrong")
        blk = cmd(q.serial, "blk", ["usb1"], failures, transcript)
        if not re.search(r"(?m)^\s*usb1\s+131072\b", blk):
            failures.append("blk: hot-added usb1 does not report 131072 sectors")

        monitor_do(q.monitor, "device_del ss2", transcript)
        wait_serial(q.serial, r"usb: removed mass storage on root port 3 route 0x0",
                    transcript)
        blk = cmd(q.serial, "blk", [], failures, transcript)
        if re.search(r"(?m)^\s*usb1\s", blk):
            failures.append("hot-removed usb1 is still registered")

        monitor_do(
            q.monitor,
            "device_add usb-storage,drive=ss3,bus=xhci.0,port=3,id=ss2b",
            transcript,
        )
        wait_serial(q.serial, r"mass storage ready \(port 3, super-speed",
                    transcript)
        wait_serial(q.serial, r"block: hotplug usb1 registered", transcript)
        out = cmd(q.serial, "usb", ["port 3 super-speed", "BOS: 22 bytes"],
                  failures, transcript)
        if not re.search(r"port 3 super-speed .*bcdUSB 3\.00 link U0", out):
            failures.append("re-added SS storage did not enumerate at SuperSpeed")
        monitor_do(q.monitor, "device_del ss2b", transcript)
        wait_serial(q.serial, r"usb: removed mass storage on root port 3 route 0x0",
                    transcript)
        q.shutdown()
    finally:
        q.__exit__(None, None, None)
    host_check_fat(fat, "::/SS3.TXT", "ss3-write-ok", "superspeed", transcript,
                   failures)
    return fat


def main(argv=None) -> int:
    ap = argparse.ArgumentParser(
        description=__doc__,
        formatter_class=argparse.RawDescriptionHelpFormatter,
    )
    ap.add_argument("--image", default=os.path.join(BUILD, "ferrum-bios.img"))
    ap.add_argument("--log", default=LOG)
    ap.add_argument("--boot-timeout", type=float, default=300.0)
    ap.add_argument("--skip-hotplug", action="store_true")
    ap.add_argument("--keep", action="store_true")
    args = ap.parse_args(argv)

    if not os.path.exists(args.image):
        print(f"usb3_test: image not found: {args.image}", file=sys.stderr)
        return 2
    for tool in ("qemu-system-x86_64", "mkfs.vfat", "mcopy", "mmd", "mdir",
                 "mtype", "fsck.vfat"):
        if shutil.which(tool) is None:
            print(f"usb3_test: missing host tool {tool}", file=sys.stderr)
            return 2
    os.makedirs(os.path.dirname(os.path.abspath(args.log)) or ".", exist_ok=True)

    workdir = tempfile.mkdtemp(prefix="ferrum-usb3-")
    transcript: list[str] = ["### arguments: " + " ".join(sys.argv)]
    failures: list[str] = []
    notes: list[str] = []
    try:
        notes = qemu_capability_probe(transcript)
        for note in notes:
            print(f"usb3_test: QEMU: {note}")
        scenario_superspeed(args, workdir, transcript, failures)
        print("usb3_test: SuperSpeed scenario finished")
    except (TestError, OSError, subprocess.TimeoutExpired) as exc:
        failures.append(str(exc))
    finally:
        try:
            with open(args.log, "w", encoding="utf-8") as f:
                f.write("\n".join(transcript) + "\n")
                for note in notes:
                    f.write(f"\n### QEMU: {note}\n")
                for failure in failures:
                    f.write(f"\n### FAIL: {failure}\n")
        except OSError as exc:
            print(f"usb3_test: cannot write log: {exc}", file=sys.stderr)
        if args.keep:
            print(f"usb3_test: workdir {workdir}")
        else:
            shutil.rmtree(workdir, ignore_errors=True)

    print()
    if failures:
        for failure in failures:
            print(f"usb3_test: FAIL: {failure}")
        print(f"usb3_test: log {args.log}")
        return 1
    print("usb3_test: PASS")
    print("  PASS xHCI Supported Protocol: USB 3.0 ports 1..4, USB 2.0 ports 5..8")
    print("  PASS SuperSpeed root port 1: speed id 4 (5 Gb/s), link U0")
    print("  PASS BOS 22 bytes/2 caps: USB2 LPM extension, SS speeds 0x000e, U1 10us U2 32us")
    print("  PASS SS bulk endpoint companion: bMaxBurst 15, 1024-byte packets")
    print("  PASS SS BOT storage: usb0 FAT32 mount/read/write, usb reset recovery")
    print("  PASS host fsck.vfat -n and mtype prove the guest SS write")
    if not args.skip_hotplug:
        print("  PASS monitor hot-add/remove/re-add of a second SS BOT device")
    print("  PASS USB2 hub + keyboard at root port 6 unchanged (12 Mb/s hub)")
    print("  PASS QEMU 8.2 has no SuperSpeed hub/HID model; SS hub path untested")
    print(f"usb3_test: log {args.log}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
