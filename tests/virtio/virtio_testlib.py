#!/usr/bin/env python3
"""Shared QEMU/serial/QMP helpers for the virtio driver tests.

The tests boot a real FerrumOS image, drive the shell over a Unix serial
socket, inspect the virtio queues through QEMU's QMP
`x-query-virtio*` commands, and verify disk images with the independent
host FFS2 tools.
"""

from __future__ import annotations

import json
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
BUILD = os.path.join(ROOT, "build")
QEMU = os.environ.get("QEMU", "qemu-system-x86_64")
OVMF_CODE = "/usr/share/edk2/x64/OVMF_CODE.4m.fd"
OVMF_VARS = "/usr/share/edk2/x64/OVMF_VARS.4m.fd"
PROMPT = r"(?m)^ferrum:.*[#$>] ?$"
ANSI_RE = re.compile(
    rb"(?:\x1b\[[0-?]*[ -/]*[@-~]"
    rb"|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)"
    rb"|\x1b[@-Z\\-_]"
    rb"|\x1b)"
)
PANIC_RE = re.compile(r"KERNEL PANIC|EXCEPTION [0-9]|triple fault", re.IGNORECASE)


class TestError(Exception):
    pass


def strip_ansi(data: bytes) -> str:
    text = ANSI_RE.sub(b"", data)
    text = text.replace(b"\r\n", b"\n").replace(b"\r", b"\n")
    return text.decode("utf-8", "replace")


def connect_unix(path: str, timeout: float = 20.0) -> socket.socket:
    deadline = time.monotonic() + timeout
    last = None
    while time.monotonic() < deadline:
        s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        try:
            s.connect(path)
            s.setblocking(False)
            return s
        except OSError as exc:
            last = exc
            s.close()
            time.sleep(0.05)
    raise TestError(f"cannot connect to unix socket {path}: {last}")


class Serial:
    def __init__(self, sock: socket.socket):
        self.sock = sock
        self.buf = bytearray()
        self.eof = False

    def pump(self, timeout: float) -> bool:
        if self.eof:
            return False
        import select

        r, _, _ = select.select([self.sock], [], [], timeout)
        if not r:
            return False
        try:
            data = self.sock.recv(65536)
        except BlockingIOError:
            return False
        except OSError:
            self.eof = True
            return False
        if not data:
            self.eof = True
            return False
        self.buf.extend(data)
        return True

    def text(self) -> str:
        return strip_ansi(bytes(self.buf))

    def wait_for(self, pattern: str, timeout: float, start: int = 0):
        regex = re.compile(pattern)
        deadline = time.monotonic() + timeout
        while True:
            text = self.text()
            m = regex.search(text, start)
            if m:
                return m, text
            if time.monotonic() >= deadline:
                return None, text
            if not self.pump(min(0.2, max(0.01, deadline - time.monotonic()))):
                if self.eof:
                    return None, text
                time.sleep(0.01)

    def send(self, line: str) -> None:
        self.sock.sendall(line.encode("utf-8", "replace") + b"\r")

    def run(self, line: str, timeout: float, prompt: str = PROMPT) -> str:
        text = self.text()
        start = len(text)
        self.send(line)
        m, full = self.wait_for(prompt, timeout, start)
        if m is None:
            raise TestError(f"timeout waiting for prompt after {line!r}")
        return full[start:m.start()]

    def close(self) -> None:
        try:
            self.sock.close()
        except OSError:
            pass


class Qmp:
    def __init__(self, path: str, timeout: float = 20.0):
        self.sock = connect_unix(path, timeout)
        self.sock.setblocking(True)
        self.sock.settimeout(15.0)
        self.f = self.sock.makefile("rwb")
        greeting = self.f.readline()
        if not greeting:
            raise TestError("QMP closed before greeting")
        self._send({"execute": "qmp_capabilities"})
        self._read()

    def _send(self, obj) -> None:
        self.f.write((json.dumps(obj) + "\n").encode())
        self.f.flush()

    def _read(self):
        line = self.f.readline()
        if not line:
            raise TestError("QMP connection closed")
        return json.loads(line)

    def cmd(self, name: str, arguments=None):
        obj = {"execute": name}
        if arguments is not None:
            obj["arguments"] = arguments
        self._send(obj)
        reply = self._read()
        if "error" in reply:
            raise TestError(f"QMP {name}: {reply['error']}")
        return reply.get("return")

    def try_cmd(self, name: str, arguments=None):
        try:
            return self.cmd(name, arguments)
        except TestError:
            return None

    def devices(self):
        return self.cmd("x-query-virtio")

    def status(self, path: str):
        return self.cmd("x-query-virtio-status", {"path": path})

    def queue_status(self, path: str, queue: int):
        return self.cmd(
            "x-query-virtio-queue-status", {"path": path, "queue": queue}
        )

    def queue_element(self, path: str, queue: int, index: int):
        return self.cmd(
            "x-query-virtio-queue-element",
            {"path": path, "queue": queue, "index": index},
        )

    def close(self) -> None:
        try:
            self.sock.close()
        except OSError:
            pass


def feature_names(status_obj) -> set[str]:
    names = set()
    for key in ("guest-features",):
        block = status_obj.get(key) or {}
        for item in block.get("dev-features", []) + block.get("transports", []):
            names.add(item.split(":", 1)[0])
    return names


def status_bits(status_obj) -> set[str]:
    names = set()
    for item in (status_obj.get("status") or {}).get("statuses", []):
        names.add(item.split(":", 1)[0])
    return names


class Qemu:
    def __init__(
        self,
        image: str,
        mode: str = "bios",
        devices: list[str] | None = None,
        log_path: str | None = None,
        memory: int = 1024,
    ):
        self.image = os.path.abspath(image)
        self.mode = mode
        self.devices = devices or []
        self.log_path = log_path or os.path.join(BUILD, f"virtio-{mode}-qemu.log")
        self.dir = tempfile.mkdtemp(prefix="ferrum-virtio-qemu-")
        self.serial_sock = os.path.join(self.dir, "serial.sock")
        self.qmp_sock = os.path.join(self.dir, "qmp.sock")
        self.vars_copy = os.path.join(self.dir, "OVMF_VARS.4m.fd")
        self.proc = None
        self.err = None
        self.serial = None
        self.qmp = None
        self.memory = memory

    def build_cmd(self) -> list[str]:
        cmd = [
            QEMU,
            "-M",
            "q35",
            "-cpu",
            "max",
            "-m",
            str(self.memory),
            "-smp",
            "1",
            "-display",
            "none",
            "-no-reboot",
            "-serial",
            f"unix:{self.serial_sock},server=on,wait=on",
            "-qmp",
            f"unix:{self.qmp_sock},server=on,wait=off",
        ]
        if self.mode == "uefi":
            if not os.path.exists(OVMF_CODE) or not os.path.exists(OVMF_VARS):
                raise TestError(
                    f"OVMF firmware missing ({OVMF_CODE}, {OVMF_VARS})"
                )
            shutil.copyfile(OVMF_VARS, self.vars_copy)
            cmd += [
                "-drive",
                f"if=pflash,format=raw,readonly=on,file={OVMF_CODE}",
                "-drive",
                f"if=pflash,format=raw,file={self.vars_copy}",
                "-drive",
                f"file={self.image},format=raw,if=ide",
            ]
        else:
            cmd += ["-drive", f"file={self.image},format=raw,if=ide"]
        cmd += self.devices
        return cmd

    def start(self) -> None:
        if not os.path.exists(self.image):
            raise TestError(f"boot image not found: {self.image}")
        os.makedirs(os.path.dirname(self.log_path), exist_ok=True)
        self.err = open(self.log_path, "wb")
        self.cmdline = self.build_cmd()
        self.err.write(("### qemu: " + " ".join(self.cmdline) + "\n").encode())
        self.err.flush()
        try:
            self.proc = subprocess.Popen(
                self.cmdline,
                stdin=subprocess.DEVNULL,
                stdout=self.err,
                stderr=subprocess.STDOUT,
                start_new_session=True,
            )
        except OSError as exc:
            raise TestError(f"cannot start QEMU: {exc}") from exc
        try:
            s = connect_unix(self.serial_sock, 30.0)
        except TestError:
            time.sleep(0.3)
            self.kill()
            raise TestError(f"QEMU did not open serial; see {self.log_path}")
        self.serial = Serial(s)

    def boot(self, timeout: float = 300.0) -> str:
        m, text = self.serial.wait_for(PROMPT, timeout)
        if m is None:
            raise TestError(f"boot prompt timeout after {timeout:.0f}s")
        panic = PANIC_RE.search(text)
        if panic:
            raise TestError(f"kernel panic during boot: {panic.group(0)}")
        return text

    def run(self, line: str, timeout: float = 300.0) -> str:
        if self.serial is None:
            raise TestError("QEMU serial not started")
        out = self.serial.run(line, timeout)
        panic = PANIC_RE.search(out)
        if panic:
            raise TestError(f"`{line}` produced {panic.group(0)}")
        return out

    def qmp_connect(self) -> Qmp:
        if self.qmp is None:
            self.qmp = Qmp(self.qmp_sock)
        return self.qmp

    def shutdown(self, timeout: float = 30.0) -> None:
        try:
            if self.serial:
                self.serial.send("shutdown")
        except OSError:
            pass
        if self.proc:
            try:
                self.proc.wait(timeout=timeout)
            except subprocess.TimeoutExpired:
                self.kill()

    def kill(self) -> None:
        if self.proc and self.proc.poll() is None:
            try:
                self.proc.kill()
            except OSError:
                pass
            try:
                self.proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                pass

    def close(self) -> None:
        self.kill()
        if self.serial:
            self.serial.close()
        if self.qmp:
            self.qmp.close()
        if self.err:
            self.err.close()
        shutil.rmtree(self.dir, ignore_errors=True)


# ---------------------------------------------------------------------------
# FFS2 host tools and image preparation
# ---------------------------------------------------------------------------

TOOLS = {
    name: os.path.join(ROOT, "ffs2", "target", "release", f"ffs2-{name}")
    for name in ("mkfs", "read", "write", "fsck")
}


def ensure_tools() -> None:
    missing = [p for p in TOOLS.values() if not os.path.exists(p)]
    if not missing:
        return
    env = dict(os.environ)
    env["PATH"] = os.path.expanduser("~/.cargo/bin") + os.pathsep + env.get(
        "PATH", ""
    )
    r = subprocess.run(
        [
            "cargo",
            "build",
            "--release",
            "--manifest-path",
            os.path.join(ROOT, "ffs2", "Cargo.toml"),
        ],
        cwd=ROOT,
        env=env,
        capture_output=True,
        text=True,
    )
    if r.returncode != 0:
        raise TestError(f"cannot build FFS2 tools:\n{r.stderr}")
    for p in TOOLS.values():
        if not os.path.exists(p):
            raise TestError(f"host tool missing after build: {p}")


def mkfs_ffs2(size_mb: int, label: str, out: str) -> None:
    r = subprocess.run(
        [
            TOOLS["mkfs"],
            "--size-mb",
            str(size_mb),
            "--label",
            label,
            "--out",
            out,
        ],
        capture_output=True,
        text=True,
    )
    if r.returncode != 0:
        raise TestError(f"ffs2-mkfs failed:\n{r.stderr}")


def chs(lba: int) -> bytes:
    heads, spt = 255, 63
    c = lba // (heads * spt)
    h = (lba // spt) % heads
    s = (lba % spt) + 1
    return bytes([h, s | ((c >> 2) & 0xC0), c & 0xFF])


def make_partitioned_disk(
    out: str,
    disk_mb: int,
    part_lba: int,
    part_sectors: int,
    fs_image: str,
    part_type: int = 0x99,
    part_byte_offset: int | None = None,
) -> None:
    """Create a sparse MBR disk with one partition holding `fs_image`.

    `part_lba`/`part_sectors` are in the device's logical sectors (512 or
    4096); the filesystem bytes always start at `part_byte_offset` (default
    `part_lba * 512`).
    """
    offset = part_byte_offset if part_byte_offset is not None else part_lba * 512
    with open(out, "wb") as f:
        f.truncate(disk_mb * 1024 * 1024)
        mbr = bytearray(512)
        mbr[446:462] = (
            bytes([0])
            + chs(part_lba)
            + bytes([part_type])
            + chs(part_lba + part_sectors - 1)
            + part_lba.to_bytes(4, "little")
            + part_sectors.to_bytes(4, "little")
        )
        mbr[510:512] = b"\x55\xaa"
        f.write(mbr)
        f.seek(offset)
        with open(fs_image, "rb") as src:
            shutil.copyfileobj(src, f, 1024 * 1024)


def extract_range(src: str, out: str, offset: int, length: int) -> None:
    with open(src, "rb") as f, open(out, "wb") as g:
        f.seek(offset)
        left = length
        while left > 0:
            data = f.read(min(left, 1024 * 1024))
            if not data:
                break
            g.write(data)
            left -= len(data)
    if left != 0:
        raise TestError(f"{src}: short extract at offset {offset}")


def ffs2_fsck(image: str, log_path: str | None = None) -> str:
    r = subprocess.run(
        [TOOLS["fsck"], "--check", "--image", image],
        capture_output=True,
        text=True,
    )
    if log_path:
        with open(log_path, "a") as fh:
            fh.write(f"$ fsck.ffs2 --check --image {image}\n")
            fh.write(r.stdout)
            fh.write(r.stderr)
    if r.returncode != 0:
        raise TestError(
            f"strict fsck failed for {image}:\n{r.stdout}\n{r.stderr}"
        )
    return "fsck clean"


def ffs2_cat(image: str, path: str) -> bytes:
    r = subprocess.run(
        [TOOLS["read"], "--image", image, "cat", path],
        capture_output=True,
    )
    if r.returncode != 0:
        raise TestError(f"ffs2-read cat {path} failed: {r.stderr.decode()}")
    return r.stdout


def ffs2_ls(image: str, path: str = "/") -> str:
    r = subprocess.run(
        [TOOLS["read"], "--image", image, "ls", path],
        capture_output=True,
        text=True,
    )
    if r.returncode != 0:
        raise TestError(f"ffs2-read ls {path} failed: {r.stderr}")
    return r.stdout


def ffs2_host_write(image: str, workdir: str, payload: bytes) -> str:
    """Prove the host writer accepts a kernel-produced image."""
    copy = os.path.join(workdir, "host-write.img")
    shutil.copyfile(image, copy)
    data = os.path.join(workdir, "host-payload.bin")
    script = os.path.join(workdir, "host-write.script")
    with open(data, "wb") as f:
        f.write(payload)
    with open(script, "w") as f:
        f.write("create /host-after.txt\n")
        f.write(f"writefile /host-after.txt 0 {data}\n")
        f.write("verify\n")
    r = subprocess.run(
        [TOOLS["write"], "--image", copy, "--script", script, "--quiet"],
        capture_output=True,
        text=True,
    )
    if r.returncode != 0:
        raise TestError(
            f"host ffs2-write rejected the image:\n{r.stdout}\n{r.stderr}"
        )
    if ffs2_cat(copy, "/host-after.txt") != payload:
        raise TestError("host ffs2-write read-back mismatch")
    ffs2_fsck(copy)
    return "host ffs2-write accepted image"


def wait_http(port: int, timeout: float = 10.0) -> None:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        try:
            with socket.create_connection(("127.0.0.1", port), timeout=0.5):
                return
        except OSError:
            time.sleep(0.05)
    raise TestError(f"host HTTP server did not listen on {port}")
