#!/usr/bin/env python3
"""virtio-blk M1 end-to-end test.

For each firmware/sector-size scenario:

  * boot q35 with a modern-only virtio-blk-pci device;
  * verify the serial boot marker and `blk` inventory (`vd0`, MBR volume);
  * mount the prepared FFS2 partition through the VFS;
  * read a fixture file, write a new file, sync;
  * inspect the live virtqueue through QMP (`x-query-virtio*`): VERSION_1,
    BLK_SIZE/FLUSH negotiated, DRIVER_OK, no NEEDS_RESET, used-idx advanced;
  * shut down, extract the partition from the disk image, and run strict
    `fsck.ffs2`, exact `ffs2-read cat`, and a host `ffs2-write` pass;
  * reboot the same 512-byte image and read the file back to prove
    persistence.

Usage:
    python3 tests/virtio/virtio_blk_test.py --mode both
"""

from __future__ import annotations

import argparse
import os
import re
import shutil
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

from virtio_testlib import (  # noqa: E402
    BUILD,
    PANIC_RE,
    Qemu,
    ROOT,
    TestError,
    ensure_tools,
    extract_range,
    ffs2_cat,
    ffs2_fsck,
    ffs2_host_write,
    ffs2_ls,
    feature_names,
    make_partitioned_disk,
    mkfs_ffs2,
    status_bits,
)

IMAGE_BIOS = os.path.join(BUILD, "ferrum-bios.img")
IMAGE_UEFI = os.path.join(BUILD, "ferrum-uefi.img")
WORK = os.path.join(BUILD, "virtio-blk")
PART_BYTES = 64 * 1024 * 1024
DISK_MB = 128


class Result:
    def __init__(self, log_path: str):
        self.log_path = log_path
        self.passed = 0
        self.failures: list[str] = []
        os.makedirs(os.path.dirname(log_path), exist_ok=True)
        self.fh = open(log_path, "w")

    def record(self, text: str) -> None:
        self.fh.write(text)
        if not text.endswith("\n"):
            self.fh.write("\n")
        self.fh.flush()

    def ok(self, text: str) -> None:
        line = f"PASS {text}"
        print(line)
        self.record(line)
        self.passed += 1

    def fail(self, text: str) -> None:
        line = f"FAIL {text}"
        print(line, file=sys.stderr)
        self.record(line)
        self.failures.append(text)

    def close(self) -> None:
        self.fh.close()


def expect(res: Result, condition: bool, message: str) -> None:
    if condition:
        res.ok(message)
    else:
        res.fail(message)


def build_disk(path: str, part_lba: int, part_sectors: int) -> str:
    os.makedirs(WORK, exist_ok=True)
    fs = path + ".ffs2"
    mkfs_ffs2(64, "VIRTIOBLK", fs)
    make_partitioned_disk(
        path,
        DISK_MB,
        part_lba,
        part_sectors,
        fs,
        part_type=0x99,
        part_byte_offset=1024 * 1024,
    )
    return path


def boot_and_check(
    res: Result,
    mode: str,
    disk: str,
    label: str,
    sector_size: int,
    sectors: int,
    part_lba: int,
    expected: bytes,
    expect_persistence: bool = False,
) -> None:
    image = IMAGE_UEFI if mode == "uefi" else IMAGE_BIOS
    if not os.path.exists(image):
        raise TestError(f"boot image missing: {image}; run `make` first")
    dev = (
        f"virtio-blk-pci,drive=vd0,disable-legacy=on"
    )
    if sector_size == 4096:
        dev += ",logical_block_size=4096,physical_block_size=4096"
    q = Qemu(
        image,
        mode=mode,
        devices=[
            "-nic",
            "none",
            "-drive",
            f"file={disk},format=raw,if=none,id=vd0",
            "-device",
            dev,
        ],
        log_path=os.path.join(BUILD, f"virtio-blk-{mode}-{label}-qemu.log"),
    )
    try:
        q.start()
        boot = q.boot()
        res.record(f"### {label} ({mode}) boot\n" + boot)
        marker = f"virtio-blk: vd0 at PCI 00:02.0 {sectors} sectors x {sector_size} B"
        expect(
            res,
            marker in boot,
            f"virtio-blk {label} {mode}: modern PCI marker and geometry ({sectors}x{sector_size})",
        )
        expect(
            res,
            "flush=1 ro=0 probe=ok" in boot,
            f"virtio-blk {label} {mode}: feature negotiation + probe DMA read",
        )
        if mode == "uefi":
            expect(
                res,
                "virtio: high BAR" in boot,
                f"virtio-blk {label} uefi: BAR mapped through the supervisor PCD/NX high window",
            )
        if expect_persistence:
            out = q.run("mount ffs2 vd0:1 /mnt/vd")
            res.record("\n### mount (persistence)\n" + out)
            out = q.run("cat /mnt/vd/virtio.txt")
            res.record("\n### cat (persistence)\n" + out)
            expect(
                res,
                expected.decode("utf-8", "replace").strip() in out,
                f"virtio-blk {label} {mode}: file persisted across reboot",
            )
            q.shutdown()
            return

        out = q.run("blk")
        res.record("\n### blk\n" + out)
        expect(
            res,
            "vd0" in out
            and (f"{sectors} sectors x {sector_size} B" in out),
            f"virtio-blk {label} {mode}: block layer registers vd0 geometry",
        )
        expect(
            res,
            f"vd0:1  start={part_lba} sectors={PART_BYTES // sector_size} type=0x99" in out,
            f"virtio-blk {label} {mode}: MBR volume vd0:1 scanned",
        )

        out = q.run("mount ffs2 vd0:1 /mnt/vd")
        res.record("\n### mount\n" + out)
        expect(
            res,
            "ferrumfs2, rw" in out,
            f"virtio-blk {label} {mode}: FFS2 mounted read-write through VFS",
        )

        out = q.run("cat /mnt/vd/hello.txt")
        res.record("\n### cat hello\n" + out)
        expect(
            res,
            "Hello, FerrumFS2!" in out,
            f"virtio-blk {label} {mode}: read prepared host file",
        )

        payload = expected.decode("utf-8", "replace").strip()
        out = q.run(f"write /mnt/vd/virtio.txt {payload}")
        res.record("\n### write\n" + out)
        expect(
            res,
            "write:" in out and "bytes to /mnt/vd/virtio.txt" in out,
            f"virtio-blk {label} {mode}: VFS write issued",
        )
        out = q.run("sync")
        res.record("\n### sync\n" + out)
        expect(
            res,
            re.search(r"sync: \d+ filesystem\(s\) flushed, 0 error", out)
            is not None,
            f"virtio-blk {label} {mode}: sync flushed without errors",
        )

        try:
            qmp = q.qmp_connect()
            devs = qmp.devices()
            res.record("\n### qmp x-query-virtio\n" + repr(devs))
            path = None
            for d in devs:
                if d.get("name") == "virtio-blk":
                    path = d.get("path")
                    break
            if path is None:
                raise TestError("QMP cannot find virtio-blk")
            st = qmp.status(path)
            qs = qmp.queue_status(path, 0)
            res.record("\n### qmp status\n" + repr(st))
            res.record("\n### qmp queue0\n" + repr(qs))
            feats = feature_names(st)
            bits = status_bits(st)
            expect(
                res,
                "VIRTIO_F_VERSION_1" in feats
                and "VIRTIO_BLK_F_FLUSH" in feats
                and "VIRTIO_BLK_F_BLK_SIZE" in feats,
                f"virtio-blk {label} {mode}: QMP confirms modern features (VERSION_1/FLUSH/BLK_SIZE)",
            )
            expect(
                res,
                "VIRTIO_CONFIG_S_DRIVER_OK" in bits
                and "VIRTIO_CONFIG_S_NEEDS_RESET" not in bits
                and not st.get("broken"),
                f"virtio-blk {label} {mode}: QMP status DRIVER_OK, not broken, no NEEDS_RESET",
            )
            expect(
                res,
                qs.get("vring-num") == 8 and qs.get("used-idx", 0) > 0,
                f"virtio-blk {label} {mode}: QMP split queue used ring advanced (used-idx={qs.get('used-idx')})",
            )
        except TestError as exc:
            res.fail(f"virtio-blk {label} {mode}: QMP evidence unavailable: {exc}")

        q.shutdown()
    finally:
        q.close()

    part = os.path.join(WORK, f"{label}-{mode}-after.img")
    extract_range(disk, part, 1024 * 1024, PART_BYTES)
    host_log = os.path.join(BUILD, f"virtio-blk-{label}-{mode}-host.log")
    try:
        fsck = ffs2_fsck(part, host_log)
        got = ffs2_cat(part, "/virtio.txt")
        listing = ffs2_ls(part, "/")
        res.record(f"### host evidence {label} {mode}\n{fsck}\n")
        res.record(f"ffs2-read cat /virtio.txt = {got!r}\n")
        res.record(listing)
        expect(
            res,
            got == expected,
            f"virtio-blk {label} {mode}: host fsck clean + exact host read-back",
        )
        expect(
            res,
            "virtio.txt" in listing,
            f"virtio-blk {label} {mode}: host directory listing contains virtio.txt",
        )
        evidence = ffs2_host_write(part, WORK, b"host writer accepted virtio image\n")
        res.record(f"host writer: {evidence}\n")
        res.ok(f"virtio-blk {label} {mode}: {evidence}")
    except TestError as exc:
        res.fail(f"virtio-blk {label} {mode}: host verification failed: {exc}")


def scenario_512(res: Result) -> str:
    disk = os.path.join(WORK, "disk-512.img")
    if os.path.exists(disk):
        os.unlink(disk)
    build_disk(disk, 2048, PART_BYTES // 512)
    expected = b"VIRTIO-BLK-512-OK\n"
    boot_and_check(
        res, "bios", disk, "512", 512, DISK_MB * 2048, 2048, expected
    )
    # Same disk, fresh boot: the file must still be there.
    boot_and_check(
        res,
        "bios",
        disk,
        "512",
        512,
        DISK_MB * 2048,
        2048,
        expected,
        expect_persistence=True,
    )
    return disk


def scenario_4kn(res: Result) -> None:
    disk = os.path.join(WORK, "disk-4kn.img")
    if os.path.exists(disk):
        os.unlink(disk)
    build_disk(disk, 256, PART_BYTES // 4096)
    boot_and_check(
        res,
        "bios",
        disk,
        "4kn",
        4096,
        DISK_MB * 256,
        256,
        b"VIRTIO-BLK-4KN-OK\n",
    )


def scenario_uefi(res: Result) -> None:
    if not os.path.exists(IMAGE_UEFI):
        res.fail("virtio-blk UEFI: build/ferrum-uefi.img missing")
        return
    if not os.path.exists("/usr/share/edk2/x64/OVMF_CODE.4m.fd"):
        res.fail("virtio-blk UEFI: OVMF firmware missing")
        return
    disk = os.path.join(WORK, "disk-uefi.img")
    if os.path.exists(disk):
        os.unlink(disk)
    build_disk(disk, 2048, PART_BYTES // 512)
    boot_and_check(
        res,
        "uefi",
        disk,
        "512",
        512,
        DISK_MB * 2048,
        2048,
        b"VIRTIO-BLK-UEFI-OK\n",
    )


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--mode", choices=("bios", "uefi", "both"), default="both")
    ap.add_argument("--log", default=os.path.join(BUILD, "virtio-blk.log"))
    args = ap.parse_args()
    os.makedirs(BUILD, exist_ok=True)
    ensure_tools()
    res = Result(args.log)
    try:
        if args.mode in ("bios", "both"):
            scenario_512(res)
            scenario_4kn(res)
        if args.mode in ("uefi", "both"):
            scenario_uefi(res)
    except TestError as exc:
        res.fail(str(exc))
    except KeyboardInterrupt:
        res.fail("interrupted")
    finally:
        res.close()
    print(f"SUMMARY: {res.passed} PASS, {len(res.failures)} FAIL")
    if res.failures:
        for f in res.failures:
            print(f"  FAILED: {f}", file=sys.stderr)
        return 1
    print("VIRTIO-BLK-ALL-PASS")
    return 0


if __name__ == "__main__":
    sys.exit(main())
