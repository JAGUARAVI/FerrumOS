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
import subprocess
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

from virtio_testlib import (  # noqa: E402
    BUILD,
    PANIC_RE,
    Qemu,
    ROOT,
    TOOLS,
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
LARGE_MB = 8
PROBE_SRC = os.path.join(ROOT, "tests", "fs", "largefile.c")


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


def build_linux_probe(work: str) -> str:
    gcc = shutil.which("gcc")
    if not gcc:
        raise TestError("gcc not found (needed for the static Linux FFS2 read probe)")
    out = os.path.join(work, "largefile")
    r = subprocess.run(
        [gcc, "-static", "-O2", "-no-pie", PROBE_SRC, "-o", out],
        capture_output=True,
        text=True,
    )
    if r.returncode != 0:
        raise TestError(f"gcc failed building the Linux probe:\n{r.stdout}{r.stderr}")
    return out


def write_pattern(path: str, size: int) -> None:
    """Write the same deterministic pattern as tests/fs/largefile.c."""
    period = bytes((((i * 131 + 17) & ((1 << 64) - 1)) >> 3) & 0xFF
                   for i in range(2048))
    with open(path, "wb") as f:
        off = 0
        while off < size:
            n = min(1024 * 1024, size - off)
            f.write((period * ((n + 2047) // 2048))[:n])
            off += n


def make_linux_fixture(work: str) -> list[tuple[str, str]]:
    """Return `(guest_path, host_path)` pairs for an absolute-path Linux probe.

    The probe is a static glibc ELF, so it does not need the host loader or
    libc closure.  `/large.bin` is read through FFS2 by the Linux task itself,
    which is what exercises the virtio BAR mapping in a Linux PML4 (native
    shell I/O runs in the kernel PML4 and missed the old UEFI #PF).
    """
    os.makedirs(work, exist_ok=True)
    probe = build_linux_probe(work)
    large = os.path.join(work, "large.bin")
    write_pattern(large, LARGE_MB * 1024 * 1024)
    return [("/bin/largefile", probe), ("/large.bin", large)]


def build_disk(
    path: str,
    part_lba: int,
    part_sectors: int,
    extra: list[tuple[str, str]] | None = None,
) -> str:
    os.makedirs(WORK, exist_ok=True)
    fs = path + ".ffs2"
    mkfs_ffs2(64, "VIRTIOBLK", fs)
    if extra:
        script = path + ".script"
        with open(script, "w") as f:
            f.write("mkdir /bin\n")
            for guest, host in extra:
                mode = "0755" if guest.startswith("/bin/") else "0644"
                f.write(f"create {guest} {mode}\n")
                f.write(f"writefile {guest} 0 {host}\n")
            f.write("verify\n")
        r = subprocess.run(
            [TOOLS["write"], "--image", fs, "--script", script, "--quiet"],
            capture_output=True,
            text=True,
        )
        if r.returncode != 0:
            raise TestError(f"ffs2-write rejected the Linux fixture:\n{r.stdout}{r.stderr}")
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
    linux_read: bool = False,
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
            # The window must live in a PML4 slot copied into every Linux
            # address space (linux.rs copies 384..=394).  The old C6 base
            # (index 396) faulted at common-config +0x14 on the first Linux
            # task block request.
            m = re.search(
                r"virtio: high BAR4 0x[0-9a-f]+\+0x[0-9a-f]+ mapped at (0x[0-9a-f]+)",
                boot,
            )
            if m:
                va = int(m.group(1), 16)
                slot = (va >> 39) & 0x1FF
                expect(
                    res,
                    384 <= slot <= 394,
                    f"virtio-blk {label} uefi: BAR window slot {slot} is copied into Linux PML4s",
                )
            else:
                res.fail(
                    f"virtio-blk {label} uefi: high BAR mapping address not in boot log"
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

        if linux_read:
            # Static glibc probe through the Linux ABI.  This is the UEFI
            # regression: a Linux task's PML4 must contain the virtio BAR
            # window before the first block request reads its status byte.
            out = q.run(
                f"linux /mnt/vd/bin/largefile verify /mnt/vd/large.bin {LARGE_MB}",
                timeout=420,
            )
            res.record("\n### linux large read\n" + out)
            expect(
                res,
                f"LARGEFILE VERIFY ok size={LARGE_MB * 1024 * 1024} fnv=" in out,
                f"virtio-blk {label} {mode}: Linux task read {LARGE_MB} MiB sequentially through FFS2",
            )
            expect(
                res,
                re.search(r"linux: pid \d+ exited \(0\)", out) is not None,
                f"virtio-blk {label} {mode}: Linux large-read probe exited 0",
            )
            # A 4 KiB synchronous driver must not need its timeout/recovery
            # path for an 8 MiB sequential read.  A timeout here means the
            # completion bound is too tight or the queue wedged, and must not
            # be hidden behind a retry that still passes.
            serial = q.serial.text() if q.serial else ""
            expect(
                res,
                "virtio-blk: vd req timeout" not in serial
                and "virtio-blk: vd offline" not in serial,
                f"virtio-blk {label} {mode}: no request timeout or device offline during the Linux read",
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


def scenario_512(res: Result, fixture: list[tuple[str, str]]) -> str:
    disk = os.path.join(WORK, "disk-512.img")
    if os.path.exists(disk):
        os.unlink(disk)
    build_disk(disk, 2048, PART_BYTES // 512, fixture)
    expected = b"VIRTIO-BLK-512-OK\n"
    boot_and_check(
        res, "bios", disk, "512", 512, DISK_MB * 2048, 2048, expected,
        linux_read=True,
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


def scenario_uefi(res: Result, fixture: list[tuple[str, str]]) -> None:
    if not os.path.exists(IMAGE_UEFI):
        res.fail("virtio-blk UEFI: build/ferrum-uefi.img missing")
        return
    if not os.path.exists("/usr/share/edk2/x64/OVMF_CODE.4m.fd"):
        res.fail("virtio-blk UEFI: OVMF firmware missing")
        return
    disk = os.path.join(WORK, "disk-uefi.img")
    if os.path.exists(disk):
        os.unlink(disk)
    build_disk(disk, 2048, PART_BYTES // 512, fixture)
    boot_and_check(
        res,
        "uefi",
        disk,
        "512",
        512,
        DISK_MB * 2048,
        2048,
        b"VIRTIO-BLK-UEFI-OK\n",
        linux_read=True,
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
        fixture = make_linux_fixture(WORK)
        if args.mode in ("bios", "both"):
            scenario_512(res, fixture)
            scenario_4kn(res)
        if args.mode in ("uefi", "both"):
            scenario_uefi(res, fixture)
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
