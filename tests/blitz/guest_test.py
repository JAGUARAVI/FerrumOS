#!/usr/bin/env python3
"""Run the pinned Blitz HTML/CSS renderer inside FerrumOS through the Linux ABI.

This is the runtime half of the Blitz prototype:

  * Cargo builds `blitz-ferrum` (host reference) and `libblitz_ferrum.so`.
  * A tiny dynamically linked glibc launcher `dlopen`s the .so.  The .so's
    ~13.4 MiB PT_LOAD span cannot fit the 4..16 MiB Linux low window, so the
    ld.so high-arena dlopen path is the only Linux-ABI option.
  * The test injects the launcher, .so, host libc/libm/libgcc_s/ld.so, and
    tests/blitz/fixture.html into a disposable FerrumFS image, boots QEMU, runs
    the renderer, extracts `/blitz/out.ppm` from the FerrumFS partition and
    compares it byte-for-byte with the host render.

QEMU runs the FerrumOS kernel; there is no Linux kernel in the guest.
"""
from __future__ import annotations

import argparse
import os
import re
import shutil
import socket
import struct
import subprocess
import sys
import tempfile
import time

from blitz_common import (
    BUILD,
    FIXTURE,
    build_proto,
    check_fixture,
    read_ppm,
    write_png,
)
ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
BIOS = os.path.join(BUILD, "ferrum-bios.img")
UEFI = os.path.join(BUILD, "ferrum-uefi.img")
FS_BASE = os.path.join(BUILD, "ferrumfs.img")
KERNEL = os.path.join(BUILD, "kernel.bin")
ESP = os.path.join(BUILD, "efi-fat.img")

OVMF_CODE = "/usr/share/edk2/x64/OVMF_CODE.4m.fd"
OVMF_VARS = "/usr/share/edk2/x64/OVMF_VARS.4m.fd"

ANS = re.compile(rb"\x1b\[[0-9;?]*[A-Za-z]")
BAD = re.compile(
    rb"KERNEL PANIC|KERNEL EXCEPTION|\[user fault\]|BLITZ-RENDER-ERR|"
    rb"BLITZ-RENDER-PANIC|spawn error|linux: mmap FAIL|linux: mprotect FAIL"
)


class Qemu:
    def __init__(self, image: str, mode: str, work: str, memory: str):
        self.image = image
        self.mode = mode
        self.dir = work
        self.memory = memory
        self.sock = os.path.join(work, f"serial-{mode}.sock")
        self.proc = None
        self.ser = None

    def start(self) -> None:
        cmd = [
            "qemu-system-x86_64", "-M", "pc", "-cpu", "max", "-m", self.memory,
            "-nic", "none", "-display", "none", "-no-reboot",
            "-serial", f"unix:{self.sock},server=on,wait=on",
        ]
        if self.mode == "uefi":
            for path in (OVMF_CODE, OVMF_VARS):
                if not os.path.exists(path):
                    raise RuntimeError(f"OVMF firmware not found: {path}")
            vars_copy = os.path.join(self.dir, "OVMF_VARS.4m.fd")
            shutil.copyfile(OVMF_VARS, vars_copy)
            cmd += [
                "-drive", f"if=pflash,format=raw,readonly=on,file={OVMF_CODE}",
                "-drive", f"if=pflash,format=raw,file={vars_copy}",
            ]
        cmd += ["-drive", f"file={self.image},format=raw,if=ide"]
        self.proc = subprocess.Popen(
            cmd, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL, start_new_session=True,
        )
        deadline = time.time() + 30
        while time.time() < deadline:
            try:
                s = socket.socket(socket.AF_UNIX)
                s.connect(self.sock)
                s.settimeout(0.1)
                self.ser = s
                return
            except OSError:
                if self.proc.poll() is not None:
                    raise RuntimeError(f"QEMU exited {self.proc.returncode}")
                time.sleep(0.05)
        raise RuntimeError("QEMU serial socket did not appear")

    def read_until(self, pattern: bytes, timeout: float, start: int = 0) -> tuple[bool, bytes]:
        buf = b""
        end = time.time() + timeout
        while time.time() < end:
            try:
                data = self.ser.recv(65536)
                if data:
                    buf += data
                    if os.environ.get("FERRUM_STREAM") == "1":
                        sys.stdout.buffer.write(data)
                        sys.stdout.buffer.flush()
            except socket.timeout:
                pass
            if re.search(pattern, buf[start:]):
                return True, buf
        return False, buf

    def send_slow(self, text: str) -> None:
        # The UART under TCG drops burst input; type at a human-ish rate.
        for ch in text.encode() + b"\n":
            self.ser.sendall(bytes([ch]))
            time.sleep(0.01)

    def stop(self) -> None:
        try:
            if self.proc and self.proc.poll() is None:
                self.proc.terminate()
                try:
                    self.proc.wait(5)
                except subprocess.TimeoutExpired:
                    self.proc.kill()
        finally:
            if self.ser:
                try:
                    self.ser.close()
                except OSError:
                    pass


def build_hostfs() -> str:
    exe = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
    if os.path.exists(exe):
        return exe
    env = dict(os.environ)
    env["PATH"] = os.path.expanduser("~/.cargo/bin") + ":" + env.get("PATH", "")
    subprocess.run(["cargo", "build", "--release"],
                   cwd=os.path.join(ROOT, "hostfs"), check=True, env=env)
    return exe


def ldd_deps(path: str) -> list[tuple[str, str]]:
    proc = subprocess.run(["ldd", path], check=False, capture_output=True, text=True)
    deps: list[tuple[str, str]] = []
    for line in (proc.stdout + proc.stderr).splitlines():
        m = re.match(r"\s*(\S+)\s+=>\s+(/\S+)\s+\(", line)
        if m:
            name, host = m.group(1), m.group(2)
            if name != "linux-vdso.so.1":
                deps.append((name, os.path.realpath(host)))
    return deps


def prepare_disk(work: str, launcher: str, so: str, hostfs: str) -> str:
    if not os.path.exists(FS_BASE):
        raise RuntimeError(f"missing {FS_BASE}; run make")
    fs = os.path.join(work, "ferrumfs.img")
    shutil.copyfile(FS_BASE, fs)

    puts: list[tuple[str, str]] = [
        (launcher, "/bin/blitz-launch"),
        (so, "/lib/libblitz_ferrum.so"),
        (FIXTURE, "/blitz/fixture.html"),
    ]
    ld_so = os.path.realpath("/lib64/ld-linux-x86-64.so.2")
    if not os.path.exists(ld_so):
        raise RuntimeError("host ld-linux-x86-64.so.2 not found")
    puts.append((ld_so, "/lib64/ld-linux-x86-64.so.2"))
    for name, host in ldd_deps(so):
        if name.startswith("ld-linux"):
            continue
        puts.append((host, f"/lib/{name}"))

    for host, guest in puts:
        subprocess.run([hostfs, "--image", fs, "--put", host, guest],
                       check=True, stdout=subprocess.DEVNULL)

    disk = os.path.join(work, "disk.img")
    subprocess.run(
        [
            sys.executable, os.path.join(ROOT, "tools", "mkdisk.py"),
            "--stage1", os.path.join(BUILD, "stage1.bin"),
            "--stage2", os.path.join(BUILD, "stage2.bin"),
            "--kernel", KERNEL, "--efi", ESP, "--fs", fs, "--out", disk,
        ],
        check=True, stdout=subprocess.DEVNULL,
    )
    subprocess.run(
        [
            sys.executable, os.path.join(ROOT, "tests", "net", "fix_layout.py"),
            "--image", disk, "--kernel", KERNEL, "--esp", ESP, "--size-mb", "512",
        ],
        check=True, stdout=subprocess.DEVNULL,
    )
    return disk


def ferrumfs_partition(disk: str) -> tuple[int, int]:
    with open(disk, "rb") as f:
        mbr = f.read(512)
    for i in range(4):
        entry = mbr[446 + 16 * i:446 + 16 * (i + 1)]
        if len(entry) < 16:
            break
        if entry[4] == 0x99:
            lba, sectors = struct.unpack_from("<II", entry, 8)
            return lba * 512, sectors * 512
    raise RuntimeError("no FerrumFS (type 0x99) partition in MBR")


def extract_output(disk: str, work: str, hostfs: str) -> str:
    offset, size = ferrumfs_partition(disk)
    fs_copy = os.path.join(work, "ferrumfs-after.img")
    subprocess.run(
        [
            "dd", f"if={disk}", f"of={fs_copy}", "bs=1M",
            "iflag=skip_bytes,count_bytes", f"skip={offset}", f"count={size}",
            "status=none",
        ],
        check=True,
    )
    out = os.path.join(work, "guest-out.ppm")
    subprocess.run([hostfs, "--image", fs_copy, "--get", "/blitz/out.ppm", out],
                   check=True, stdout=subprocess.DEVNULL)
    return out


def run_mode(mode: str, disk: str, work: str, hostfs: str, timeout: float,
             host_ppm: str) -> tuple[list[str], str | None]:
    failures: list[str] = []
    log: list[bytes] = []
    q = Qemu(disk, mode, work, os.environ.get("FERRUM_TEST_MEMORY", "2048"))
    try:
        q.start()
        ok, boot = q.read_until(rb"ferrum:/# ", 180)
        log.append(boot)
        if not ok or b"FerrumOS" not in boot:
            failures.append(f"{mode}: kernel did not boot")
            return failures, None
        if mode == "uefi" and b"loader=UEFI" not in boot:
            failures.append(f"{mode}: UEFI loader banner missing")

        command = (
            "linux /disk/bin/blitz-launch /disk/lib/libblitz_ferrum.so "
            "/disk/blitz/fixture.html /disk/blitz/out.ppm 640 480"
        )
        print(f"  [{mode}] {command}")
        started = time.time()
        q.send_slow(command)
        ok, out = q.read_until(rb"ferrum:/# ", timeout)
        elapsed = time.time() - started
        print(f"  [{mode}] command completed in {elapsed:.1f}s (TCG)")
        log.append(out)
        new = out
        if not ok:
            failures.append(f"{mode}: render did not finish in {timeout:.0f}s")
        for marker in (
            b"BLITZ-LAUNCHER dlopen /disk/lib/libblitz_ferrum.so",
            b"BLITZ-LAUNCHER render",
            b"BLITZ-STAGE painted 640x480",
            b"BLITZ-RENDER-OK 640x480 /disk/blitz/out.ppm",
            b"BLITZ-LAUNCHER rc=0",
        ):
            if marker not in new:
                failures.append(f"{mode}: missing {marker.decode()}")
        if not re.search(rb"linux: pid \d+ exited \(0\)", new):
            failures.append(f"{mode}: guest did not exit 0")

        clean = ANS.sub(b"", b"".join(log))
        bad = BAD.search(clean)
        if bad:
            failures.append(f"{mode}: failure marker {bad.group(0)!r}")
        if not ok or b"BLITZ-RENDER-OK 640x480 /disk/blitz/out.ppm" not in new:
            return failures, None

        guest_ppm = extract_output(disk, work, hostfs)
        print(f"  [{mode}] extracted {guest_ppm} ({os.path.getsize(guest_ppm)} bytes)")
        host_hash = hash_file(host_ppm)
        guest_hash = hash_file(guest_ppm)
        print(f"  [{mode}] host  sha256 {host_hash}")
        print(f"  [{mode}] guest sha256 {guest_hash}")
        if host_hash != guest_hash:
            failures.append(f"{mode}: guest pixels differ from host render")

        failures.extend(check_fixture(guest_ppm, f"{mode} guest"))
        width, height, pixels = read_ppm(guest_ppm)
        png = os.path.join(BUILD, "blitz", f"guest-{mode}.png")
        write_png(png, width, height, pixels)
        print(f"  [{mode}] evidence PNG: {png}")

        q.send_slow("shutdown")
        time.sleep(1)
        return failures, guest_hash
    finally:
        q.stop()
        with open(os.path.join(BUILD, "blitz", f"guest-{mode}.log"), "wb") as f:
            f.write(b"\n--- step ---\n".join(log))


def hash_file(path: str) -> str:
    import hashlib

    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--mode", choices=("bios", "uefi", "both"), default="bios")
    args = ap.parse_args()

    for path in (BIOS, FS_BASE, KERNEL, ESP):
        if not os.path.exists(path):
            print(f"missing {path}; run make all")
            return 2
    if args.mode in ("uefi", "both") and not os.path.exists(UEFI):
        print(f"missing {UEFI}; run make all")
        return 2
    if shutil.which("gcc") is None:
        print("blitz guest: gcc not found; cannot build the launcher")
        return 2

    print("Blitz Linux-ABI guest render")
    print("  building pinned Blitz prototype...")
    _, host_bin, so = build_proto()
    print(f"  shared object: {so} ({os.path.getsize(so)} bytes)")

    out_dir = os.path.join(BUILD, "blitz")
    os.makedirs(out_dir, exist_ok=True)
    host_ppm = os.path.join(out_dir, "reference.ppm")
    subprocess.run([host_bin, FIXTURE, host_ppm, "640", "480"], check=True)

    hostfs = build_hostfs()
    work = tempfile.mkdtemp(prefix="ferrum-blitz-")
    failures: list[str] = []
    try:
        launcher = os.path.join(work, "blitz-launch")
        subprocess.run(
            ["gcc", "-O2", "-Wall", "-Wextra",
             os.path.join(ROOT, "third_party", "blitz", "launcher.c"),
             "-o", launcher, "-ldl"],
            check=True,
        )
        print(f"  launcher: {launcher} ({os.path.getsize(launcher)} bytes)")
        disk = prepare_disk(work, launcher, so, hostfs)
        timeout = float(os.environ.get("BLITZ_GUEST_TIMEOUT", "900"))
        modes = ["bios", "uefi"] if args.mode == "both" else [args.mode]
        for mode in modes:
            f, _ = run_mode(mode, disk, work, hostfs, timeout, host_ppm)
            failures.extend(f)
    finally:
        if os.environ.get("BLITZ_KEEP") != "1":
            shutil.rmtree(work, ignore_errors=True)

    if failures:
        for failure in failures:
            print("  FAIL", failure)
        print("  RESULT: FAIL")
        return 1
    print("  PASS dlopen + dlsym of libblitz_ferrum.so under the FerrumOS Linux ABI")
    print("  PASS Stylo CSS + Taffy flexbox + Parley text + Vello CPU paint in guest")
    print("  PASS guest PPM is byte-identical to the host Blitz reference render")
    print("  RESULT: PASS")
    return 0


if __name__ == "__main__":
    sys.exit(main())
