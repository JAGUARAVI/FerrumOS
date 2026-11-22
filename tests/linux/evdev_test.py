#!/usr/bin/env python3
"""End-to-end /dev devtmpfs + evdev test for FerrumOS.

Boots the BIOS image with `virtio-tablet-pci`, injects a static glibc probe
into a copy of the FerrumFS image, runs `linux /disk/bin/evdevprobe`, and
drives real input through QMP `input-send-event` plus the HMP PS/2 fallback:

  * QMP key events -> PS/2 keyboard -> /dev/input/event0 (EV_KEY/EV_SYN)
  * QMP abs+btn   -> virtio tablet -> /dev/input/event2 (EV_ABS/EV_KEY/EV_SYN)
  * QMP rel + HMP mouse_move -> PS/2 mouse -> /dev/input/event1 (EV_REL/EV_SYN)

Success requires every probe marker, `EVDEV-OK`, and exit status 0.
"""
from __future__ import annotations

import json
import os
import re
import select
import shutil
import socket
import subprocess
import sys
import tempfile
import time

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
BUILD = os.path.join(ROOT, "build")
BIOS = os.path.join(BUILD, "ferrum-bios.img")
FS_BASE = os.path.join(BUILD, "ferrumfs.img")
KERNEL = os.path.join(BUILD, "kernel.bin")
LOG = os.path.join(BUILD, "linux-evdev.log")
SOURCE = os.path.join(ROOT, "tests", "linux", "evdev_probe.c")


class Fail(Exception):
    pass


def connect_unix(path: str, timeout: float) -> socket.socket:
    end = time.time() + timeout
    while time.time() < end:
        try:
            s = socket.socket(socket.AF_UNIX)
            s.connect(path)
            return s
        except OSError:
            time.sleep(0.05)
    raise Fail(f"unix socket did not appear: {path}")


class Serial:
    def __init__(self, sock):
        self.sock = sock
        self.sock.setblocking(False)
        self.buf = b""

    def read_until(self, needle: bytes, timeout=120.0) -> bytes:
        end = time.time() + timeout
        while time.time() < end:
            idx = self.buf.find(needle)
            if idx >= 0:
                out = self.buf[: idx + len(needle)]
                self.buf = self.buf[idx + len(needle):]
                return out
            r, _, _ = select.select([self.sock], [], [], 0.2)
            if r:
                chunk = self.sock.recv(65536)
                if not chunk:
                    break
                self.buf += chunk
        out = self.buf
        self.buf = b""
        return out

    def wait_contains(self, needle: bytes, timeout=5.0) -> bool:
        """Read into the receive buffer until `needle` appears, without
        consuming the matching bytes (so a later read_until still sees them)."""
        end = time.time() + timeout
        while time.time() < end:
            if needle in self.buf:
                return True
            r, _, _ = select.select([self.sock], [], [], 0.2)
            if r:
                chunk = self.sock.recv(65536)
                if not chunk:
                    break
                self.buf += chunk
        return needle in self.buf

    def send(self, text: str):
        self.sock.sendall(text.encode() + b"\n")


class Monitor:
    def __init__(self, sock):
        self.sock = sock
        self.sock.setblocking(True)
        self.buf = bytearray()
        # consume the banner/prompt
        self._read_prompt(10)

    def _read_prompt(self, timeout):
        end = time.time() + timeout
        while time.time() < end:
            idx = self.buf.find(b"(qemu)")
            if idx >= 0:
                text = bytes(self.buf[: idx + 6])
                del self.buf[: idx + 6]
                return text
            r, _, _ = select.select([self.sock], [], [], 0.2)
            if r:
                chunk = self.sock.recv(65536)
                if not chunk:
                    raise Fail("monitor closed")
                self.buf += chunk
        raise Fail(f"monitor timeout: {bytes(self.buf)!r}")

    def cmd(self, line: str, timeout=10.0) -> bytes:
        self.sock.setblocking(True)
        self.sock.sendall(line.encode() + b"\n")
        self.sock.setblocking(False)
        return self._read_prompt(timeout)


class QMP:
    def __init__(self, sock):
        self.sock = sock
        self.sock.setblocking(True)
        self.buf = bytearray()
        greet = self._read_json(10)
        if "QMP" not in greet:
            raise Fail(f"bad QMP greeting: {greet!r}")
        self.cmd("qmp_capabilities")

    def _read_json(self, timeout=10.0):
        end = time.time() + timeout
        while True:
            idx = self.buf.find(b"\n")
            if idx >= 0:
                line = bytes(self.buf[:idx]).strip()
                del self.buf[: idx + 1]
                if not line:
                    continue
                try:
                    return json.loads(line)
                except ValueError:
                    continue
            r, _, _ = select.select([self.sock], [], [], 0.2)
            if r:
                chunk = self.sock.recv(65536)
                if not chunk:
                    raise Fail("qmp closed")
                self.buf += chunk
            if time.time() > end:
                raise Fail(f"qmp timeout: {bytes(self.buf)!r}")

    def cmd(self, name, args=None):
        msg = {"execute": name}
        if args is not None:
            msg["arguments"] = args
        self.sock.sendall(json.dumps(msg).encode() + b"\n")
        while True:
            resp = self._read_json(10)
            if "error" in resp:
                raise Fail(f"qmp {name}: {resp['error']}")
            if "return" in resp:
                return resp["return"]

    def send(self, events):
        return self.cmd("input-send-event", {"events": events})


class Session:
    def __init__(self, image):
        self.dir = tempfile.mkdtemp(prefix="ferrum-evdev-")
        self.serial_path = os.path.join(self.dir, "serial.sock")
        self.monitor_path = os.path.join(self.dir, "monitor.sock")
        self.qmp_path = os.path.join(self.dir, "qmp.sock")
        self.image = image
        self.proc = None
        self.serial = None
        self.monitor = None
        self.qmp = None
        self.tablet_index = None
        self.mouse_index = None
        self.ps2_mouse_index = None
        self.hid_mouse_index = None

    def start(self, usb: bool = False):
        cmd = [
            "qemu-system-x86_64", "-M", "q35", "-cpu", "max", "-m", "1024",
            "-smp", "1", "-display", "none", "-no-reboot",
            "-vga", "std",
            "-serial", f"unix:{self.serial_path},server=on,wait=on",
            "-monitor", f"unix:{self.monitor_path},server=on,wait=off",
            "-qmp", f"unix:{self.qmp_path},server=on,wait=off",
            "-nic", "none",
            "-drive", f"file={self.image},format=raw,if=ide",
        ]
        if usb:
            cmd += ["-device", "qemu-xhci,id=xhci",
                    "-device", "usb-kbd,bus=xhci.0",
                    "-device", "usb-mouse,bus=xhci.0",
                    "-device", "usb-tablet,bus=xhci.0"]
        else:
            cmd += ["-device", "virtio-tablet-pci"]
        self.proc = subprocess.Popen(cmd, stdout=subprocess.DEVNULL,
                                     stderr=subprocess.DEVNULL)
        self.serial = Serial(connect_unix(self.serial_path, 30))
        self.monitor = Monitor(connect_unix(self.monitor_path, 5))
        self.qmp = QMP(connect_unix(self.qmp_path, 5))
        self._pick_inputs()

    def _pick_inputs(self):
        text = self.monitor.cmd("info mice").decode("latin-1", "replace")
        for m in re.finditer(r"Mouse #(\d+):\s*([^\r\n]*)", text):
            idx = int(m.group(1))
            desc = m.group(2)
            if "Tablet" in desc:
                self.tablet_index = idx
            elif "HID Mouse" in desc:
                self.hid_mouse_index = idx
            elif "PS/2 Mouse" in desc:
                self.ps2_mouse_index = idx
        # Prefer the HID mouse when one exists; it is the only relative
        # handler in the USB phase and PS/2 in the virtio-tablet phase.
        self.mouse_index = (self.hid_mouse_index
                            if self.hid_mouse_index is not None
                            else self.ps2_mouse_index)
        if self.tablet_index is not None:
            self.monitor.cmd(f"mouse_set {self.tablet_index}")
        print(f"  input handlers: tablet={self.tablet_index} "
              f"ps2={self.ps2_mouse_index} hid={self.hid_mouse_index}")

    def activate(self, which: str):
        idx = self.tablet_index if which == "tablet" else self.mouse_index
        if idx is not None:
            self.monitor.cmd(f"mouse_set {idx}")

    def key(self, qcode: str):
        self.qmp.send([
            {"type": "key", "data": {"down": True,
                                     "key": {"type": "qcode", "data": qcode}}},
        ])
        time.sleep(0.05)
        self.qmp.send([
            {"type": "key", "data": {"down": False,
                                     "key": {"type": "qcode", "data": qcode}}},
        ])

    def tablet_click(self):
        self.activate("tablet")
        self.qmp.send([
            {"type": "abs", "data": {"axis": "x", "value": 16000}},
            {"type": "abs", "data": {"axis": "y", "value": 12000}},
        ])
        time.sleep(0.1)
        self.qmp.send([
            {"type": "btn", "data": {"button": "left", "down": True}},
        ])
        time.sleep(0.1)
        self.qmp.send([
            {"type": "btn", "data": {"button": "left", "down": False}},
        ])

    def relative_move(self) -> None:
        self.activate("mouse")
        self.qmp.send([
            {"type": "rel", "data": {"axis": "x", "value": 13}},
            {"type": "rel", "data": {"axis": "y", "value": 7}},
        ])

    def relative_move_hmp(self) -> None:
        self.activate("mouse")
        self.monitor.cmd("mouse_move 13 7")

    def stop(self):
        try:
            if self.monitor:
                self.monitor.cmd("quit", timeout=3)
        except Exception:
            pass
        if self.proc and self.proc.poll() is None:
            self.proc.terminate()
            try:
                self.proc.wait(5)
            except subprocess.TimeoutExpired:
                self.proc.kill()
        shutil.rmtree(self.dir, ignore_errors=True)


def build_hostfs() -> str:
    exe = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
    if os.path.exists(exe):
        return exe
    env = dict(os.environ)
    env["PATH"] = env.get("HOME", "/root") + "/.cargo/bin:" + env.get("PATH", "")
    subprocess.run(["cargo", "build", "--release"], cwd=os.path.join(ROOT, "hostfs"),
                   check=True, env=env, stdout=subprocess.DEVNULL)
    return exe


def run_session(disk: str, usb: bool, transcript: list) -> tuple[list, dict]:
    failures: list[str] = []
    methods = {"key": "qmp", "abs": "qmp", "rel": "?"}
    phase = "USB HID" if usb else "PS/2 + virtio"
    s = Session(disk)
    try:
        s.start(usb=usb)
        boot = s.serial.read_until(b"ferrum:/# ", 60)
        transcript.append(boot)
        if b"FerrumOS" not in boot:
            failures.append(f"{phase}: kernel did not boot")
        s.serial.send("linux /disk/bin/evdevprobe" + (" --usb" if usb else ""))
        out = s.serial.read_until(b"EVDEV-WAIT-KEY", 90)
        transcript.append(out)
        if b"EVDEV-GATE" not in out:
            failures.append(f"{phase}: probe did not start")
        if b"EVDEV-FAIL" in out:
            failures.append(f"{phase}: basic /dev checks failed before evdev")
        if usb and b"EVDEV-OK USB-NODES" not in out:
            failures.append(f"{phase}: no USB HID event3/event4 nodes")
        if usb and b"EVDEV-OK USB-TABLET-NODE" not in out:
            failures.append(f"{phase}: no USB HID tablet node")

        # EV_KEY through the keyboard QEMU routed the key to.
        s.key("a")
        has_tablet = s.tablet_index is not None
        next_marker = b"EVDEV-WAIT-TABLET" if has_tablet else b"EVDEV-WAIT-REL"
        out = s.serial.read_until(next_marker, 30)
        transcript.append(out)
        if b"EVDEV-OK KEY" not in out:
            methods["key"] = "hmp-sendkey"
            try:
                s.monitor.cmd("sendkey a")
            except Fail:
                pass
            out += s.serial.read_until(next_marker, 30)
            transcript.append(out)
        if b"EVDEV-OK KEY" not in out:
            failures.append(f"{phase}: no EV_KEY KEY_A press/release")

        if has_tablet:
            # EV_ABS + BTN_LEFT on the virtio tablet or USB HID tablet.
            s.tablet_click()
            out = s.serial.read_until(b"EVDEV-WAIT-REL", 30)
            transcript.append(out)
            if b"EVDEV-OK ABS" not in out:
                failures.append(f"{phase}: no EV_ABS/BTN_LEFT/SYN on the tablet")

        # EV_REL: QMP first, HMP fallback.
        try:
            s.relative_move()
        except Fail as exc:
            print(f"  note: QMP rel failed: {exc}")
        if s.serial.wait_contains(b"EVDEV-OK REL", 2.0):
            methods["rel"] = "qmp-rel"
        else:
            methods["rel"] = "hmp-mouse_move"
            s.relative_move_hmp()
        out = s.serial.read_until(b"EVDEV-WAIT-FIONREAD", 30)
        transcript.append(out)
        if b"EVDEV-OK REL" not in out:
            failures.append(f"{phase}: no EV_REL/SYN on the relative pointer")

        # FIONREAD must observe a pending evdev event; inject one key.
        s.key("b")
        out = s.serial.read_until(b"EVDEV-OK\r\n", 30)
        transcript.append(out)
        if b"EVDEV-OK FIONREAD" not in out:
            failures.append(f"{phase}: FIONREAD did not report pending bytes")
        if b"EVDEV-OK MULTI-OPEN" not in out:
            failures.append(f"{phase}: second evdev open did not see events")

        end = out + s.serial.read_until(b"ferrum:/# ", 30)
        transcript.append(end)
        if not re.search(rb"linux: pid \d+ exited \(0\)", end):
            failures.append(f"{phase}: probe did not exit 0")
        if b"EVDEV-RESULT failures=" in end:
            failures.append(f"{phase}: probe reported failures")
        try:
            s.monitor.cmd("quit", timeout=3)
        except Exception:
            pass
    finally:
        s.stop()
    return failures, methods


def main() -> int:
    for path in (BIOS, FS_BASE, KERNEL):
        if not os.path.exists(path):
            print(f"missing {path}; run make all")
            return 2
    if shutil.which("gcc") is None:
        print("evdev: gcc not found; cannot build the glibc probe")
        return 2

    work = tempfile.mkdtemp(prefix="ferrum-evdev-work-")
    transcript: list[bytes] = []
    failures: list[str] = []
    methods = {"key": "qmp", "abs": "qmp", "rel": "?"}
    try:
        probe = os.path.join(work, "evdevprobe")
        subprocess.run(
            ["gcc", "-static", "-O2", "-no-pie", "-Wall",
             SOURCE, "-o", probe],
            check=True,
        )
        fs = os.path.join(work, "ferrumfs.img")
        shutil.copyfile(FS_BASE, fs)
        hostfs = build_hostfs()
        subprocess.run([hostfs, "--image", fs, "--put", probe, "/bin/evdevprobe"],
                       check=True, stdout=subprocess.DEVNULL)
        disk = os.path.join(work, "disk.img")
        subprocess.run(
            [sys.executable, os.path.join(ROOT, "tools", "mkdisk.py"),
             "--stage1", os.path.join(BUILD, "stage1.bin"),
             "--stage2", os.path.join(BUILD, "stage2.bin"),
             "--kernel", KERNEL, "--fs", fs, "--out", disk],
            check=True, stdout=subprocess.DEVNULL,
        )

        for usb in (False, True):
            f, m = run_session(disk, usb, transcript)
            failures.extend(f)
            if not usb:
                methods = m
    finally:
        with open(LOG, "wb") as fh:
            fh.write(b"\n--- step ---\n".join(transcript))
        shutil.rmtree(work, ignore_errors=True)

    for t in transcript:
        sys.stdout.write(t.decode("utf-8", "replace"))
    print()
    print("Linux devtmpfs + evdev test")
    if failures:
        for f in failures:
            print("  FAIL", f)
        print("  RESULT: FAIL")
        print(f"  log: {LOG}")
        return 1
    print("  PASS /dev/null, /dev/zero, /dev/full, /dev/random, /dev/urandom, /dev/console")
    print("  PASS /dev/tty ENXIO without a controlling terminal")
    print("  PASS fstat/stat char mode 020666 with real major/minor")
    print("  PASS readdir /dev and unknown-node errno")
    print("  PASS EVIOCGVERSION/EVIOCGID/EVIOCGNAME/EVIOCGBIT/EVIOCGABS")
    print("  PASS EV_KEY/EV_SYN from PS/2 keyboard (QMP key injection)")
    print("  PASS EV_ABS/EV_KEY/EV_SYN from virtio tablet (QMP abs/btn)")
    print(f"  PASS EV_REL/EV_SYN from PS/2 mouse ({methods['rel']})")
    print("  PASS EV_KEY/EV_REL/EV_SYN on USB HID event3/event4 nodes")
    print("  PASS EV_ABS/EV_KEY/EV_SYN on USB HID tablet event5")
    print("  PASS nonblocking EAGAIN, poll readiness, FIONREAD, lseek ESPIPE")
    print("  PASS independent cursors for two simultaneous evdev opens")
    print(f"  injection methods: key={methods['key']}, abs=qmp-abs/btn, rel={methods['rel']}")
    print("  RESULT: PASS")
    print(f"  log: {LOG}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
