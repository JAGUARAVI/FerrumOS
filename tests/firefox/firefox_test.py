#!/usr/bin/env python3
"""Run the real Mozilla Firefox Linux x86_64 binary on FerrumOS.

The bytes executed in ring 3 are the pinned Mozilla tarball's ELF files, loaded
by FerrumOS's own Linux x86_64 ABI.  QEMU is only the test machine; there is no
Linux kernel, VM or Firefox reimplementation in the path.

Stages:
  version  `linux /disk/firefox/firefox-bin --version`  (required to pass)
  wrapper  `linux /disk/firefox/firefox --version`      (Mozilla launcher ELF)
  headless `firefox-bin --headless ... --screenshot`    (currently blocked on
           the A21 process layer: glxtest needs fork-like clone3 + execve)

Every stage is reported separately.  A known missing-syscall blocker is printed
as BLOCKED with its syscall/flags; it is not reported as success.

Usage:
    python3 tests/firefox/firefox_test.py
    python3 tests/firefox/firefox_test.py --stage version
    python3 tests/firefox/firefox_test.py --mode uefi --stage version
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

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
BUILD = os.path.join(ROOT, "build")
DEFAULT_IMAGE = os.path.join(BUILD, "firefox-bios.img")
DEFAULT_UEFI_IMAGE = os.path.join(BUILD, "firefox-uefi.img")
OVMF_CODE = "/usr/share/edk2/x64/OVMF_CODE.4m.fd"
OVMF_VARS = "/usr/share/edk2/x64/OVMF_VARS.4m.fd"
SECTOR = 512
HDR_OFF = 0x1F00


def check_kernel_header(image: str) -> tuple[bool, str]:
    """Verify the stage2 header points at the 16 MiB load address."""
    with open(image, "rb") as f:
        f.seek(SECTOR + HDR_OFF)
        raw = f.read(32)
    if len(raw) != 32:
        return False, "truncated stage2 header"
    magic, lba, sectors, load, *_ = struct.unpack("<8I", raw)
    if magic != 0x4E52454B:
        return False, f"bad stage2 magic {magic:#x}"
    if load != 0x01000000:
        return False, f"kernel load is {load:#x}, expected 0x1000000"
    return True, f"kernel LBA {lba}, {sectors} sectors, load 0x1000000"


def extract_screenshot(image: str, guest_path: str, dest: str) -> bool:
    """Copy a file from the FerrumFS partition of a disk image via hostfs."""
    with open(image, "rb") as f:
        mbr = f.read(512)
    fs_lba = fs_len = None
    for i in range(4):
        off = 446 + 16 * i
        if mbr[off + 4] == 0x99:
            fs_lba, fs_len = struct.unpack_from("<II", mbr, off + 8)
    if fs_lba is None:
        return False
    hostfs = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
    if not os.path.exists(hostfs):
        env = dict(os.environ)
        env["PATH"] = env.get("HOME", "/root") + "/.cargo/bin:" + env.get("PATH", "")
        subprocess.run(["cargo", "build", "--release"],
                       cwd=os.path.join(ROOT, "hostfs"), check=True, env=env,
                       stdout=subprocess.DEVNULL)
    with open(image, "rb") as src, open(dest + ".fs", "wb") as out:
        src.seek(fs_lba * 512)
        left = fs_len * 512
        while left > 0:
            b = src.read(min(1 << 20, left))
            if not b:
                break
            out.write(b)
            left -= len(b)
    r = subprocess.run([hostfs, "--image", dest + ".fs", "--get", guest_path, dest],
                       capture_output=True, text=True)
    os.unlink(dest + ".fs")
    return r.returncode == 0 and os.path.exists(dest)


class Qemu:
    def __init__(self, image: str, mode: str = "bios", memory: int = 2048):
        self.dir = tempfile.mkdtemp(prefix="ferrum-firefox-")
        self.sock = os.path.join(self.dir, "serial.sock")
        self.image = image
        self.mode = mode
        self.memory = memory
        self.proc = None
        self.ser = None
        self.vars = None

    def start(self):
        cmd = [
            "qemu-system-x86_64", "-M", "pc", "-cpu", "max",
            "-m", str(self.memory),
        ]
        if self.mode == "uefi":
            self.vars = os.path.join(self.dir, "OVMF_VARS.fd")
            shutil.copyfile(OVMF_VARS, self.vars)
            cmd += [
                "-drive", f"if=pflash,format=raw,readonly=on,file={OVMF_CODE}",
                "-drive", f"if=pflash,format=raw,file={self.vars}",
            ]
        cmd += [
            "-drive", f"file={self.image},format=raw,if=ide",
            "-nic", "none", "-display", "none", "-no-reboot",
            "-serial", f"unix:{self.sock},server=on,wait=on",
        ]
        self.proc = subprocess.Popen(
            cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        deadline = time.time() + 30
        while time.time() < deadline:
            try:
                s = socket.socket(socket.AF_UNIX)
                s.connect(self.sock)
                s.settimeout(0.05)
                self.ser = s
                return
            except OSError:
                if self.proc.poll() is not None:
                    raise RuntimeError("QEMU exited before the serial socket appeared")
                time.sleep(0.05)
        raise RuntimeError("QEMU serial socket did not appear")

    def read_until(self, pattern: bytes, timeout: float):
        buf = bytearray()
        end = time.time() + timeout
        while time.time() < end:
            try:
                d = self.ser.recv(65536)
                if not d:
                    break
                buf.extend(d)
            except socket.timeout:
                continue
            except OSError:
                break
            if re.search(pattern, bytes(buf), re.MULTILINE):
                return bytes(buf)
        return bytes(buf)

    def send(self, text: str):
        self.ser.sendall(text.encode() + b"\n")

    def stop(self):
        try:
            if self.proc and self.proc.poll() is None:
                self.proc.terminate()
                try:
                    self.proc.wait(5)
                except subprocess.TimeoutExpired:
                    self.proc.kill()
        finally:
            shutil.rmtree(self.dir, ignore_errors=True)


def run_case(q: Qemu, command: str, pattern: bytes, timeout: float) -> bytes:
    q.send(command)
    return q.read_until(pattern, timeout)


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--image", default=None)
    ap.add_argument("--mode", choices=("bios", "uefi"), default="bios")
    ap.add_argument("--memory", type=int, default=2048)
    ap.add_argument("--timeout", type=float, default=600.0)
    ap.add_argument("--stage",
                    choices=("version", "wrapper", "headless", "all"),
                    default="all")
    ap.add_argument("--log", default=os.path.join(BUILD, "firefox-test.log"))
    ap.add_argument("--keep", action="store_true")
    a = ap.parse_args()

    image = a.image or (DEFAULT_IMAGE if a.mode == "bios" else DEFAULT_UEFI_IMAGE)
    if not os.path.exists(image):
        print(f"firefox_test: missing image {image}", file=sys.stderr)
        print("firefox_test: run compat/firefox/fetch.sh, stage-libs.py and make_image.py",
              file=sys.stderr)
        return 2
    if a.mode == "uefi" and not (os.path.exists(OVMF_CODE) and os.path.exists(OVMF_VARS)):
        print("firefox_test: OVMF not installed", file=sys.stderr)
        return 2

    header_ok, header_note = check_kernel_header(image)
    print(f"kernel header: {'OK' if header_ok else 'BAD'}: {header_note}")
    if not header_ok:
        return 2

    transcript: list[bytes] = []
    results: list[tuple[str, bool, str]] = []
    q = Qemu(image, a.mode, a.memory)
    try:
        q.start()
        prompt = rb"(?m)^ferrum:.*[#$>] ?$"
        boot = q.read_until(prompt, 180)
        transcript.append(boot)
        booted = re.search(prompt, boot, re.MULTILINE) is not None
        results.append(("boot", booted, "shell prompt" if booted else "no shell prompt"))

        if booted and a.stage in ("version", "all"):
            out = run_case(
                q, "linux /disk/firefox/firefox-bin --version", prompt, a.timeout)
            transcript.append(out)
            ok = (b"Mozilla Firefox 160.0.1" in out
                  and re.search(rb"linux: pid \d+ exited \(0\)", out) is not None)
            note = ("Mozilla Firefox 160.0.1, exit 0" if ok
                    else "no version banner / exit 0")
            results.append(("firefox-bin --version", ok, note))

        if booted and a.stage in ("wrapper", "all"):
            out = run_case(
                q, "linux /disk/firefox/firefox --version", prompt, a.timeout)
            transcript.append(out)
            if b"Mozilla Firefox 160.0.1" in out:
                results.append(("firefox --version (Mozilla launcher)", True,
                                "launcher ran through execve"))
            elif b"spawn error -8" in out:
                results.append(("firefox --version (Mozilla launcher)", False,
                                "BLOCKED: launcher ET_EXEC at 0x200000 below the "
                                "4 MiB user window; A21 execve/low loader needed"))
            else:
                results.append(("firefox --version (Mozilla launcher)", False,
                                "launcher did not reach a version banner"))

        if booted and a.stage in ("headless", "all"):
            q.send("mkdir /tmp/ffhome")
            transcript.append(q.read_until(prompt, 60))
            q.send("mkdir /tmp/ff-profile")
            transcript.append(q.read_until(prompt, 60))
            cmd = ("linux /disk/firefox/firefox-bin --headless --no-remote "
                   "--profile /tmp/ff-profile --screenshot /disk/ff.png about:blank")
            out = run_case(q, cmd, prompt, a.timeout)
            transcript.append(out)
            exited0 = re.search(rb"linux: pid \d+ exited \(0\)", out) is not None
            shot_path = os.path.join(BUILD, "firefox-shot.png")
            if os.path.exists(shot_path):
                os.unlink(shot_path)
            have_png = False
            png_note = "no /disk/ff.png"
            if extract_screenshot(image, "/ff.png", shot_path):
                data = open(shot_path, "rb").read()
                have_png = data.startswith(b"\x89PNG\r\n\x1a\n") and len(data) > 100
                png_note = f"/disk/ff.png {len(data)} bytes, PNG={have_png}"
            if have_png:
                results.append(("headless screenshot", True,
                                f"{png_note}; process exit0={exited0}"))
            elif exited0:
                results.append(("headless screenshot", False,
                                "process exited 0 but produced no /disk/ff.png "
                                "(content/IPC still incomplete)"))
            else:
                results.append(("headless screenshot", False,
                                f"no exit 0; {png_note}; see serial transcript"))

        if booted:
            q.send("shutdown")
            time.sleep(1)
    except Exception as e:  # noqa: BLE001 - report, do not hide
        results.append(("boot", False, f"{type(e).__name__}: {e}"))
    finally:
        q.stop()

    with open(a.log, "wb") as f:
        f.write(b"\n--- stage ---\n".join(transcript))
    for t in transcript:
        sys.stdout.write(t.decode("utf-8", "replace"))
    print()
    print("Firefox on FerrumOS")
    failed = False
    for name, ok, note in results:
        print(f"  {'PASS' if ok else 'FAIL'} {name}: {note}")
        failed = failed or not ok
    print(f"  RESULT: {'FAIL' if failed else 'PASS'}")
    print(f"  log: {a.log}")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
