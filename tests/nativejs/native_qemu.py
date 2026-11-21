#!/usr/bin/env python3
"""Drive the FerrumOS serial shell in QEMU with the i440fx machine.

The stock test harness boots q35 where the ATA PIO driver cannot see the
disk; /bin/js lives on FerrumFS, so the native-JS tests need `-M pc`.
No pty tricks: QEMU's serial port is wired to our stdin/stdout pipes.
"""
from __future__ import annotations

import os
import select
import subprocess
import sys
import time

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
PROMPT = b"ferrum:"


class Qemu:
    def __init__(self, image: str, timeout: float = 900.0, vga: bool = False, monitor: str | None = None):
        self.timeout = timeout
        self.buf = bytearray()
        self.monitor_path = monitor
        self.mon = None
        args = [
            "qemu-system-x86_64",
            "-M", "pc",
            "-cpu", "max",
            "-m", "1024",
            "-smp", "1",
            "-nic", "user,model=e1000",
            "-drive", f"file={image},format=raw,if=ide",
            "-display", "none",
            "-serial", "stdio",
            "-no-reboot",
        ]
        if vga:
            args += ["-vga", "std"]
        if monitor:
            args += ["-monitor", f"unix:{monitor},server=on,wait=off"]
        else:
            args += ["-monitor", "none"]
        self.proc = subprocess.Popen(
            args,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            bufsize=0,
        )

    def _pump(self, deadline: float) -> bool:
        while time.monotonic() < deadline:
            r, _, _ = select.select([self.proc.stdout], [], [], 0.1)
            if not r:
                if self.proc.poll() is not None:
                    self.buf.extend(self.proc.stdout.read() or b"")
                    return True
                continue
            chunk = os.read(self.proc.stdout.fileno(), 4096)
            if not chunk:
                return True
            self.buf.extend(chunk)
            if self.buf.rstrip().endswith(PROMPT):
                pass
            return True
        return False

    def wait_for(self, needle: bytes, timeout: float | None = None) -> bool:
        deadline = time.monotonic() + (timeout or self.timeout)
        while time.monotonic() < deadline:
            if needle in bytes(self.buf[-262144:]):
                return True
            if not self._pump(deadline):
                break
            if self.proc.poll() is not None:
                break
        return needle in bytes(self.buf[-262144:])

    def _at_prompt(self) -> bool:
        tail = bytes(self.buf).rstrip()
        line = tail.splitlines()[-1] if tail else b""
        return line.startswith(PROMPT) and line.endswith((b"#", b"$", b">"))

    def wait_prompt(self, timeout: float | None = None) -> bool:
        deadline = time.monotonic() + (timeout or self.timeout)
        while time.monotonic() < deadline:
            if self._at_prompt():
                return True
            if not self._pump(deadline):
                break
            if self.proc.poll() is not None:
                break
        return self._at_prompt()

    def send(self, line: str) -> None:
        self.proc.stdin.write(line.encode() + b"\r\n")
        self.proc.stdin.flush()

    def run(self, line: str, expect: bytes | None = None, timeout: float | None = None) -> bytes:
        start = len(self.buf)
        self.send(line)
        deadline = time.monotonic() + (timeout or self.timeout)
        sent = line.encode()
        while time.monotonic() < deadline:
            chunk = bytes(self.buf[start:])
            if expect and expect in chunk:
                break
            if sent in chunk:
                tail = chunk[chunk.find(sent) + len(sent):]
                if b"\n" in tail and self._at_prompt():
                    break
            if not self._pump(deadline):
                break
            if self.proc.poll() is not None:
                break
        return bytes(self.buf[start:])

    def connect_monitor(self) -> None:
        if not self.monitor_path:
            return
        import socket as _socket
        deadline = time.monotonic() + 20
        while time.monotonic() < deadline:
            try:
                s = _socket.socket(_socket.AF_UNIX, _socket.SOCK_STREAM)
                s.settimeout(5)
                s.connect(self.monitor_path)
                greeting = b""
                while b"(qemu)" not in greeting:
                    chunk = s.recv(4096)
                    if not chunk:
                        break
                    greeting += chunk
                self.mon = s
                return
            except OSError:
                time.sleep(0.1)
        raise RuntimeError("cannot connect QEMU monitor")

    def screendump(self, path: str) -> None:
        if self.mon is None:
            self.connect_monitor()
        self.mon.settimeout(20)
        try:
            self.mon.recv(65536)
        except Exception:
            pass
        self.mon.sendall(f"screendump {path}\n".encode())
        data = b""
        deadline = time.monotonic() + 20
        while time.monotonic() < deadline:
            try:
                chunk = self.mon.recv(4096)
            except Exception:
                break
            if not chunk:
                break
            data += chunk
            if b"(qemu)" in data:
                break
        if not os.path.exists(path):
            raise RuntimeError(f"screendump failed: {data!r}")

    def close(self) -> None:
        try:
            self.send("shutdown")
        except Exception:
            pass
        try:
            self.proc.wait(timeout=20)
        except subprocess.TimeoutExpired:
            self.proc.kill()
            self.proc.wait()


def main() -> int:
    import argparse

    ap = argparse.ArgumentParser()
    ap.add_argument("--image", default=os.path.join(ROOT, "build", "ferrum-bios.img"))
    ap.add_argument("--timeout", type=float, default=900.0)
    ap.add_argument("--vga", action="store_true")
    ap.add_argument("--monitor")
    ap.add_argument("commands", nargs="*", help="shell command(s) to run")
    args = ap.parse_args()

    q = Qemu(args.image, args.timeout, vga=args.vga, monitor=args.monitor)
    try:
        if not q.wait_for(b"FerrumOS shell", timeout=180):
            sys.stderr.write(bytes(q.buf).decode("utf-8", "replace"))
            return 1
        q.wait_prompt(30)
        for line in args.commands:
            out = q.run(line, timeout=args.timeout)
            sys.stdout.write(out.decode("utf-8", "replace"))
            sys.stdout.flush()
        return 0
    finally:
        q.close()


if __name__ == "__main__":
    raise SystemExit(main())
