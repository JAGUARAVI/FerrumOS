#!/usr/bin/env python3
"""RTL8139 Ethernet gate: boot, DHCP, ping, HTTP, native socket, link flap.

Runs the existing `net_test.py` packet path with an explicit QEMU
`-netdev user,id=net0 -device rtl8139,netdev=net0` pair and asserts the boot
and `net` output name `rtl8139`.  The monitor link-flap check forces the NIC
carrier down/up and requires the kernel's debounced link state, DHCP-on-link-up
recovery and a subsequent ICMP exchange.

BIOS is always run; UEFI is optional via --mode (the PCI function needs no
option ROM, but the firmware path is still exercised).

Usage:
    python3 tests/net/rtl8139_test.py --mode both
"""

from __future__ import annotations

import argparse
import os
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
sys.path.insert(0, HERE)

import net_test  # noqa: E402


def main(argv=None) -> int:
    p = argparse.ArgumentParser(description=__doc__,
                                formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--mode", choices=("bios", "uefi", "both"), default="both")
    p.add_argument("--log", default=os.path.join(ROOT, "build", "net-rtl8139.log"))
    p.add_argument("--boot-timeout", type=float, default=360.0)
    p.add_argument("--cmd-timeout", type=float, default=60.0)
    args = p.parse_args(argv)
    os.makedirs(os.path.dirname(os.path.abspath(args.log)), exist_ok=True)

    modes = ("bios", "uefi") if args.mode == "both" else (args.mode,)
    failures = 0
    for mode in modes:
        image = os.path.join(ROOT, "build",
                             "ferrum-uefi.img" if mode == "uefi"
                             else "ferrum-bios.img")
        if not os.path.exists(image):
            print(f"rtl8139_test: missing image {image}", file=sys.stderr)
            failures += 1
            continue
        rc = net_test.main([
            "--image", image,
            "--mode", mode,
            "--expect-driver", "rtl8139",
            "--nic-device", "rtl8139",
            "--netdev-id", "net0",
            "--link-flap", "net0",
            "--log", os.path.join(ROOT, "build", f"net-rtl8139-{mode}.log"),
            "--screenshot", os.path.join(ROOT, "build", f"net-rtl8139-{mode}.ppm"),
            "--boot-timeout", str(args.boot_timeout),
            "--cmd-timeout", str(args.cmd_timeout),
        ])
        if rc != 0:
            failures += 1
    if failures:
        print(f"RTL8139-NET-FAIL ({failures} mode(s))", file=sys.stderr)
        return 1
    print("RTL8139-NET-ALL-PASS")
    return 0


if __name__ == "__main__":
    sys.exit(main())
