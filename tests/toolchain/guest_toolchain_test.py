#!/usr/bin/env python3
"""In-guest full toolchain gate (BIOS, QEMU TCG).

Boots the toolchain image and, from the FerrumOS shell, compiles and runs:

  * C with Clang 18.1.3 (structs, qsort, function pointers, malloc);
  * C++17 with Clang++ and libstdc++ (vector/string/map, exceptions, RTTI,
    virtual dispatch, std::function);
  * an LLVM IR pipeline: clang -emit-llvm -> opt -> llc -> link -> run;
  * CPython 3.12.3 and Node.js 18.19.1;
  * rustc 1.100.0 with the std sysroot.

Nothing on the host compiles a guest program.  The host only builds the
image (``tools/toolchain/build_image.py`` copies pinned binaries and headers)
and, after the guest shuts down, inspects the artifacts the guest produced.

Usage:
    python3 tests/toolchain/guest_toolchain_test.py [--rebuild]
        [--image PATH] [--timeout SECONDS] [--keep]

Exit status 0 only when every guest command exits 0 and every marker appears.
"""

from __future__ import annotations

import argparse
import os
import re
import select
import shutil
import socket
import subprocess
import sys
import tempfile
import time

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
BUILD = os.path.join(ROOT, "build")
IMAGE = os.path.join(BUILD, "toolchain-boot.img")
FS_IMG = os.path.join(BUILD, "toolchain-ffs2.img")
NODE_IMG = os.path.join(BUILD, "toolchain-node.img")
BUILDER = os.path.join(ROOT, "tools", "toolchain", "build_image.py")
HOSTFS = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
QEMU = os.path.join(ROOT, "tools", "qemu-slots", "qemu-system-x86_64")
LLVM_DIS = "/usr/lib/llvm-18/bin/llvm-dis"
if not os.path.exists(LLVM_DIS):
    LLVM_DIS = shutil.which("llvm-dis") or LLVM_DIS
PROMPT = b"ferrum:/# "
LOG = os.path.join(BUILD, "toolchain-bios.log")

# (label, command, required output markers, per-command timeout seconds)
COMMANDS = [
    ("clang-version",
     "linux /disk/bin/dash /disk/tc/wrap/clang --version",
     ["clang version 18.1.3"], 300),
    ("c-compile",
     "linux /disk/bin/dash /disk/tc/wrap/clang -O2 "
     "-o /disk/tc/out/hello /disk/tc/src/hello.c",
     [], 900),
    ("c-run",
     "linux /disk/tc/out/hello",
     ["C-OK argc=1 first=alpha last=delta sum=10 buf=alpha-delta fn=42"],
     300),
    ("cxx-compile",
     "linux /disk/bin/dash /disk/tc/wrap/clang++ -std=c++17 -O2 "
     "-o /disk/tc/out/cxx17 /disk/tc/src/cxx17.cpp",
     [], 1200),
    ("cxx-run",
     "linux /disk/tc/out/cxx17",
     ["CXX17 vector=alpha,beta,gamma map=3 sum=6 caught=cxx17-boom "
      "rtti=yes fn=49", "CXX17 OK"], 300),
    ("llvm-emit",
     "linux /disk/bin/dash /disk/tc/wrap/clang -O1 -emit-llvm -c "
     "-o /disk/tc/out/llvm.bc /disk/tc/src/llvm.c",
     [], 900),
    ("llvm-opt",
     "linux /disk/tc/bin/opt -O2 /disk/tc/out/llvm.bc "
     "-o /disk/tc/out/llvm.opt.bc",
     [], 900),
    ("llvm-llc",
     "linux /disk/tc/bin/llc -relocation-model=pic -filetype=obj "
     "/disk/tc/out/llvm.opt.bc -o /disk/tc/out/llvm.o",
     [], 900),
    ("llvm-link",
     "linux /disk/bin/dash /disk/tc/wrap/clang -o /disk/tc/out/llvm "
     "/disk/tc/out/llvm.o",
     [], 900),
    ("llvm-run",
     "linux /disk/tc/out/llvm",
     ["LLVM-OK fib20=6765 sum0..19=10945"], 300),
    ("python",
     "linux /disk/bin/dash /disk/tc/wrap/python3 /disk/tc/src/hello.py",
     ["PYTHON 3.12.3 ", "PYTHON-OK True", "PYTHON-TIME "], 600),
    ("node",
     "linux /disk/bin/dash /disk/tc/wrap/node /disk/tc/src/hello.js",
     ["NODE v18.19.1 ", "NODE-OK true", "NODE-TIME "], 600),
    ("rust-compile",
     "linux /disk/bin/dash /disk/tc/wrap/rustc --edition=2021 -O "
     "-o /disk/tc/out/rusthello /disk/tc/src/hello.rs",
     [], 1800),
    ("rust-run",
     "linux /disk/tc/out/rusthello",
     ["RUST x86_64 beta=2 sum=332833500 max=27", "RUST-OK"], 300),
]


class Fail(Exception):
    pass


class Serial:
    def __init__(self, sock):
        self.sock = sock
        self.sock.setblocking(False)
        self.buf = b""

    def read_until(self, needle: bytes, timeout: float) -> bytes:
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

    def send(self, text: str) -> None:
        self.sock.sendall(text.encode() + b"\n")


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


def prepare_images(a):
    """Return (boot image, toolchain FFS2, Node support FFS2).

    Explicit --image/--toolchain-fs/--node-fs win.  Otherwise the builder
    produces the separate-volume set: a no-data-partition boot image plus the
    toolchain and Node FFS2 volumes.  This is the memory-friendly layout used
    on the KVM host and by `make test-toolchain`."""
    # Explicit flags win, then the environment: the release gate and the KVM
    # host already have the prebuilt volumes and must not rebuild the 1.4 GiB
    # FFS2 just to run the gate.
    image = a.image or os.environ.get("FERRUM_TOOLCHAIN_BOOT")
    toolchain_fs = a.toolchain_fs or os.environ.get("FERRUM_TOOLCHAIN_FS")
    node_fs = a.node_fs or os.environ.get("FERRUM_TOOLCHAIN_NODE")
    if image and toolchain_fs:
        for p, what in ((image, "boot image"),
                        (toolchain_fs, "toolchain volume")):
            if not os.path.exists(p):
                raise Fail(f"missing {what} {p}")
        if node_fs and not os.path.exists(node_fs):
            raise Fail(f"missing Node volume {node_fs}")
        return image, toolchain_fs, node_fs
    if not os.path.exists(HOSTFS):
        raise Fail("missing hostfs; run `make hostfs`")
    watch = [BUILDER, os.path.join(HERE, "hello.c"),
             os.path.join(HERE, "cxx17.cpp"), os.path.join(HERE, "llvm.c"),
             os.path.join(HERE, "hello.py"), os.path.join(HERE, "hello.js"),
             os.path.join(HERE, "hello.rs"),
             os.path.join(BUILD, "kernel.bin"),
             os.path.join(BUILD, "stage1.bin"),
             os.path.join(BUILD, "stage2.bin"),
             os.path.join(BUILD, "efi-fat.img")]
    present = all(os.path.exists(p) for p in (IMAGE, FS_IMG, NODE_IMG))
    stale = not present
    if present:
        stamp = min(os.path.getmtime(p) for p in (IMAGE, FS_IMG, NODE_IMG))
        stale = any(os.path.exists(p) and os.path.getmtime(p) > stamp
                    for p in watch)
    if a.no_build:
        if stale:
            raise Fail("toolchain images missing/stale and --no-build was given")
        return IMAGE, FS_IMG, NODE_IMG
    if a.rebuild or stale:
        print("toolchain: building the separate-volume image set "
              "(host staging only)", flush=True)
        env = dict(os.environ)
        env["PATH"] = env.get("HOME", "/root") + "/.cargo/bin:" + env.get("PATH", "")
        subprocess.run([sys.executable, BUILDER, "--out", IMAGE,
                        "--fs-out", FS_IMG],
                       check=True, cwd=ROOT, env=env)
    for p in (IMAGE, FS_IMG, NODE_IMG):
        if not os.path.exists(p):
            raise Fail(f"missing image {p}")
    return IMAGE, FS_IMG, NODE_IMG


class Session:
    def __init__(self, image: str, work: str, toolchain_fs: str | None = None,
                 node_fs: str | None = None, mem: int = 1536):
        self.dir = tempfile.mkdtemp(prefix="ferrum-toolchain-", dir=work)
        self.serial_path = os.path.join(self.dir, "serial.sock")
        self.image = image
        self.toolchain_fs = toolchain_fs
        self.node_fs = node_fs
        self.mem = mem
        self.proc = None
        self.serial = None

    def start(self) -> None:
        accel = os.environ.get("FERRUM_QEMU_ACCEL", "").strip()
        cpu = "host" if accel == "kvm" else "max"
        cmd = [
            QEMU, "-M", "q35", "-cpu", cpu, "-m", str(self.mem),
            "-smp", "1", "-display", "none", "-no-reboot", "-vga", "std",
            "-serial", f"unix:{self.serial_path},server=on,wait=on",
            "-nic", "none",
            "-drive", f"file={self.image},format=raw,if=ide,snapshot=on",
        ]
        if self.toolchain_fs:
            cmd += ["-drive", f"file={self.toolchain_fs},format=raw,if=ide"]
        if self.node_fs:
            cmd += ["-drive", f"file={self.node_fs},format=raw,if=ide"]
        else:
            cmd += ["-drive", f"file={NODE_IMG},format=raw,if=ide"]
        env = dict(os.environ)
        env.setdefault("QEMU_SLOTS", "1")
        env.setdefault("QEMU_SLOT_DIR", os.path.join(self.dir, "slots"))
        env.setdefault("TEST_TMPDIR", self.dir)
        self.proc = subprocess.Popen(cmd, stdout=subprocess.DEVNULL,
                                     stderr=subprocess.DEVNULL, env=env)
        self.serial = Serial(connect_unix(self.serial_path, 120))

    def stop(self) -> None:
        if self.proc and self.proc.poll() is None:
            self.proc.terminate()
            try:
                self.proc.wait(10)
            except subprocess.TimeoutExpired:
                self.proc.kill()
        shutil.rmtree(self.dir, ignore_errors=True)


def ffs2_extent(disk: str) -> tuple[int, int]:
    """Return (LBA, sector count) of the MBR type-0x99 FerrumFS2 partition."""
    with open(disk, "rb") as fh:
        mbr = fh.read(512)
    for i in range(4):
        e = mbr[0x1BE + 16 * i:0x1BE + 16 * (i + 1)]
        if len(e) < 16:
            continue
        ptype = e[4]
        lba = int.from_bytes(e[8:12], "little")
        count = int.from_bytes(e[12:16], "little")
        if ptype == 0x99 and count:
            return lba, count
    raise Fail(f"{disk}: no FerrumFS2 MBR partition")


def extract_ffs2(disk: str, work: str) -> str:
    lba, count = ffs2_extent(disk)
    if lba % 2048 or count % 2048:
        raise Fail("FFS2 partition is not MiB aligned")
    fs = os.path.join(work, "guest-fs.img")
    subprocess.run(["dd", f"if={disk}", f"of={fs}", "bs=1M",
                    f"skip={lba // 2048}", f"count={count // 2048}",
                    "conv=sparse", "status=none"], check=True)
    return fs


def host_checks(disk_img: str, work: str,
                toolchain_fs: str | None = None) -> list[str]:
    """Inspect the artifacts the guest produced.  No host compilation."""
    if toolchain_fs:
        if not os.path.exists(toolchain_fs):
            raise Fail(f"missing {toolchain_fs} for artifact checks")
        try:
            fs_img = extract_ffs2(toolchain_fs, work)
        except Fail:
            fs_img = toolchain_fs
    else:
        if not os.path.exists(disk_img):
            raise Fail(f"missing {disk_img} for artifact checks")
        fs_img = extract_ffs2(disk_img, work)
    checks = []
    got = {}
    for guest, name in (("/tc/out/llvm.bc", "llvm.bc"),
                        ("/tc/out/cxx17", "cxx17"),
                        ("/tc/out/rusthello", "rusthello")):
        host = os.path.join(work, name)
        subprocess.run([HOSTFS, "--image", fs_img, "--get", guest, host],
                       check=True, stdout=subprocess.DEVNULL)
        got[name] = host
    if os.path.exists(LLVM_DIS):
        dis = subprocess.run([LLVM_DIS, got["llvm.bc"], "-o", "-"],
                             stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                             text=True)
        if dis.returncode != 0 or "define" not in dis.stdout:
            raise Fail(f"guest llvm.bc is not valid LLVM bitcode:\n{dis.stderr}")
        checks.append("llvm.bc parses with host llvm-dis")
    for name in ("cxx17", "rusthello"):
        hdr = subprocess.run(["readelf", "-h", "-l", got[name]],
                             stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                             text=True)
        if hdr.returncode != 0:
            raise Fail(f"readelf failed for guest {name}")
        if "Type:" not in hdr.stdout or not re.search(r"Type:\s+(DYN|EXEC)",
                                                       hdr.stdout):
            raise Fail(f"guest {name} is not an ELF executable")
        if "/lib64/ld-linux-x86-64.so.2" not in hdr.stdout:
            raise Fail(f"guest {name} has no glibc interpreter")
        checks.append(f"{name} is a dynamic ELF with the FerrumOS loader path")
    return checks


def run_gate(image: str, work: str, timeout: float, keep: bool,
             toolchain_fs: str | None = None,
             node_fs: str | None = None, mem: int = 1536) -> bool:
    s = Session(image, work, toolchain_fs, node_fs, mem)
    transcript = bytearray()
    timings = []
    ok = False
    try:
        s.start()
        boot = s.serial.read_until(PROMPT, 420)
        transcript += boot
        if b"FerrumOS" not in boot:
            raise Fail("kernel did not boot")
        # Separate-volume mode: the boot image has no data partition, so the
        # toolchain FFS2 (AHCI port 1) mounts directly at /disk.  The Node
        # builtin support volume (AHCI port 2) mounts read-only at /usr.
        if toolchain_fs:
            # Current kernels auto-mount the first type-0x99 partition they
            # find; with a no-data-partition boot image that is the toolchain
            # volume on ahci1:1.  Older kernels need the explicit mount.
            s.serial.send("ls /disk/tc/bin")
            out = s.serial.read_until(PROMPT, 300)
            transcript += out
            text = out.decode("utf-8", "replace")
            if "clang" not in text:
                # The separate toolchain volume is a raw FFS2 image (no MBR),
                # so `ahci1:1` need not exist.  Try the partition, the
                # whole-disk spelling and the bare device; the first one the
                # block layer resolves is the toolchain volume.
                mounted = False
                for src in ("ahci1:1", "ahci1:0", "ahci1"):
                    cmd = f"mount ffs2 {src} /disk"
                    s.serial.send(cmd)
                    out = s.serial.read_until(PROMPT, 300)
                    transcript += out
                    text = out.decode("utf-8", "replace")
                    if "on /disk (ferrumfs2" in text:
                        print(f">>> {cmd}: mounted", flush=True)
                        mounted = True
                        break
                if not mounted:
                    raise Fail(
                        "volume setup failed; tried ahci1:1/ahci1:0/ahci1\n"
                        + text[-1200:])
            else:
                print(">>> toolchain volume already mounted at /disk", flush=True)
        if node_fs:
            s.serial.send("mount ffs2 ahci2:0 /usr ro")
            out = s.serial.read_until(PROMPT, 300)
            transcript += out
            text = out.decode("utf-8", "replace")
            if "mount: ahci2:0 on /usr (ferrumfs2, ro)" not in text:
                raise Fail(f"Node builtin support mount failed\n{text[-1200:]}")
            print(">>> node-support mount: ahci2:0 -> /usr (ro)", flush=True)

        for label, cmd, markers, limit in COMMANDS:
            print(f">>> {label}: {cmd}", flush=True)
            t0 = time.monotonic()
            s.serial.send(cmd)
            out = s.serial.read_until(PROMPT, min(timeout, limit))
            dt = time.monotonic() - t0
            transcript += out
            text = out.decode("utf-8", "replace")
            if "linux: spawn error" in text or "run: error" in text:
                raise Fail(f"{label}: spawn error\n{text[-1500:]}")
            if not re.search(r"linux: pid \d+ exited \(0\)", text):
                raise Fail(f"{label}: non-zero or missing exit\n{text[-2000:]}")
            if "error:" in text:
                raise Fail(f"{label}: compiler diagnostic\n{text[-2000:]}")
            missing = [m for m in markers if m not in text]
            if missing:
                raise Fail(f"{label}: missing {missing}\n{text[-2000:]}")
            timings.append((label, dt))
            print(f"    {dt:.1f}s", flush=True)
        s.serial.send("sync")
        s.serial.read_until(PROMPT, 120)
        s.serial.send("shutdown")
        s.serial.read_until(b"", 20)
        ok = True
    finally:
        s.stop()
        with open(LOG, "wb") as fh:
            fh.write(transcript)
        print(f"toolchain: transcript {LOG}", flush=True)
        if timings:
            print("toolchain: guest wall-clock timings (QEMU TCG, serial "
                  "included):", flush=True)
            for label, dt in timings:
                print(f"  {label:14s} {dt:8.1f} s", flush=True)
        if not keep:
            pass
    if ok:
        checks = host_checks(image, work, toolchain_fs)
        for c in checks:
            print(f"toolchain: host artifact check: {c}", flush=True)
    return ok


def main(argv: list[str]) -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--image", default=None)
    ap.add_argument("--toolchain-fs", default=None,
                    help="raw FFS2 toolchain volume mounted at /disk")
    ap.add_argument("--node-fs", default=None,
                    help="raw FFS2 Node builtin volume mounted at /usr")
    ap.add_argument("--mem", type=int, default=1536)
    ap.add_argument("--no-build", action="store_true")
    ap.add_argument("--rebuild", action="store_true")
    ap.add_argument("--timeout", type=float, default=1800.0,
                    help="per-command ceiling (seconds)")
    ap.add_argument("--keep", action="store_true")
    a = ap.parse_args(argv[1:])
    # The extracted FFS2 partition is ~1.5 GiB; /dev/shm is often smaller.
    work = tempfile.mkdtemp(prefix="ferrum-toolchain-run-",
                            dir=os.environ.get("TEST_TMPDIR") or "/tmp")
    try:
        image, toolchain_fs, node_fs = prepare_images(a)
        passed = run_gate(image, work, a.timeout, a.keep,
                          toolchain_fs, node_fs, a.mem)
    except Fail as exc:
        print(f"TOOLCHAIN: FAIL: {exc}", flush=True)
        passed = False
    except subprocess.CalledProcessError as exc:
        print(f"TOOLCHAIN: FAIL: command failed: {exc}", flush=True)
        passed = False
    finally:
        if not a.keep:
            shutil.rmtree(work, ignore_errors=True)
    if passed:
        print("TOOLCHAIN: PASS (C, C++17, LLVM IR, Python, Node, Rust "
              "compiled and run inside FerrumOS)")
        return 0
    print("TOOLCHAIN: FAIL")
    return 1


if __name__ == "__main__":
    sys.exit(main(sys.argv))
