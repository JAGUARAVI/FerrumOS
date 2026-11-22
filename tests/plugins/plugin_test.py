#!/usr/bin/env python3
"""Real bash + real ELF loadable builtin under the FerrumOS Linux ABI.

This is intentionally not a shim test.  The guest runs the host distribution's
dynamically linked /bin/bash binary, its glibc ld.so and shared libraries, and
bash's own `enable -f` path (dlopen/dlsym/dlclose) loads the same real ELF
shared objects in tests/plugins/.  A loadable builtin is a real `struct
builtin` (`<name>_struct`), optionally with `<name>_builtin_load` /
`<name>_builtin_unload` hooks, matching bash 5.x.

The test boots a disposable FerrumFS image on the BIOS and UEFI paths.  QEMU
runs FerrumOS; there is no Linux kernel in the guest.
"""
from __future__ import annotations

import argparse
import os
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import time

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
BUILD = os.path.join(ROOT, "build")
BIOS = os.path.join(BUILD, "ferrum-bios.img")
UEFI = os.path.join(BUILD, "ferrum-uefi.img")
FS_BASE = os.path.join(BUILD, "ferrumfs.img")
KERNEL = os.path.join(BUILD, "kernel.bin")
ESP = os.path.join(BUILD, "efi-fat.img")
PLUGIN_DIR = os.path.join(ROOT, "tests", "plugins")
LOG_BIOS = os.path.join(BUILD, "bash-plugins-bios.log")
LOG_UEFI = os.path.join(BUILD, "bash-plugins-uefi.log")

OVMF_CODE = "/usr/share/edk2/x64/OVMF_CODE.4m.fd"
OVMF_VARS = "/usr/share/edk2/x64/OVMF_VARS.4m.fd"

ANSI_RE = re.compile(rb"\x1b\[[0-9;?]*[A-Za-z]")
PANIC_RE = re.compile(rb"KERNEL PANIC|KERNEL EXCEPTION|\[user fault\]|"
                      rb"linux: mmap FAIL|linux: mprotect FAIL|spawn error")


class Qemu:
    def __init__(self, image: str, mode: str, workdir: str):
        self.image = image
        self.mode = mode
        self.dir = workdir
        self.sock = os.path.join(workdir, f"serial-{mode}.sock")
        self.proc = None
        self.ser = None
        self.cmd = None

    def start(self):
        cmd = [
            "qemu-system-x86_64", "-M", "pc", "-cpu", "max", "-m", "1024",
            "-nic", "none", "-display", "none", "-no-reboot",
            "-serial", f"unix:{self.sock},server=on,wait=on",
        ]
        if self.mode == "uefi":
            if not os.path.exists(OVMF_CODE) or not os.path.exists(OVMF_VARS):
                raise RuntimeError(
                    f"OVMF firmware not found ({OVMF_CODE} / {OVMF_VARS})"
                )
            vars_copy = os.path.join(self.dir, "OVMF_VARS.4m.fd")
            shutil.copyfile(OVMF_VARS, vars_copy)
            cmd += [
                "-drive", f"if=pflash,format=raw,readonly=on,file={OVMF_CODE}",
                "-drive", f"if=pflash,format=raw,file={vars_copy}",
            ]
        cmd += ["-drive", f"file={self.image},format=raw,if=ide"]
        self.cmd = cmd
        self.proc = subprocess.Popen(
            cmd, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL, start_new_session=True,
        )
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
                    raise RuntimeError(f"QEMU exited {self.proc.returncode}")
                time.sleep(0.05)
        raise RuntimeError("QEMU serial socket did not appear")

    def read_until(self, pattern, timeout=120.0):
        buf = b""
        end = time.time() + timeout
        while time.time() < end:
            try:
                d = self.ser.recv(65536)
                if d:
                    buf += d
                    if os.environ.get("FERRUM_STREAM") == "1":
                        sys.stdout.write(d.decode("utf-8", "replace"))
                        sys.stdout.flush()
            except socket.timeout:
                pass
            if re.search(pattern, buf):
                return buf
        return buf

    def send(self, text):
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
    env["PATH"] = env.get("HOME", "/root") + "/.cargo/bin:" + env.get("PATH", "")
    subprocess.run(["cargo", "build", "--release"], cwd=os.path.join(ROOT, "hostfs"),
                   check=True, env=env, stdout=subprocess.DEVNULL)
    return exe


def host_bash() -> str:
    bash = shutil.which("bash") or "/bin/bash"
    if not os.path.exists(bash):
        raise RuntimeError("host bash not found")
    return os.path.realpath(bash)


def ldd_deps(bash: str) -> list[tuple[str, str]]:
    """Return [(needed-name, host-path)] for bash's dynamic dependencies."""
    proc = subprocess.run(["ldd", bash], check=False, capture_output=True, text=True)
    out = proc.stdout + proc.stderr
    deps: list[tuple[str, str]] = []
    for line in out.splitlines():
        m = re.match(r"\s*(\S+)\s+=>\s+(/\S+)\s+\(", line)
        if m:
            name, path = m.group(1), m.group(2)
            if name == "linux-vdso.so.1":
                continue
            deps.append((name, os.path.realpath(path)))
            continue
        m = re.match(r"\s*(/\S+)\s+\(", line)
        if m:
            path = m.group(1)
            name = os.path.basename(path)
            deps.append((name, os.path.realpath(path)))
    return deps


def detect_export(bash: str, symbol: str) -> bool:
    for tool in (["nm", "-D", bash], ["readelf", "-Ws", bash]):
        try:
            out = subprocess.check_output(tool, stderr=subprocess.DEVNULL, text=True)
        except (OSError, subprocess.CalledProcessError):
            continue
        if re.search(rf"\b{symbol}\b", out):
            return True
    return False


def build_plugins(work: str) -> dict[str, str]:
    if shutil.which("gcc") is None:
        raise RuntimeError("gcc not found; cannot build the loadable builtins")
    outs = {}
    specs = [
        ("hello.so", "hello.c", []),
        ("hello_api.so", "hello_api.c", []),
        ("second.so", "second.c", []),
        ("no_such_struct.so", "no_such_struct.c", []),
    ]
    bash = host_bash()
    if detect_export(bash, "builtin_error"):
        specs[1][2].append("-DFERRUM_BASH_BUILTIN_ERROR")
    for so, src, extra in specs:
        out = os.path.join(work, so)
        subprocess.run(
            ["gcc", "-fPIC", "-shared", "-O2", "-Wall", "-Wextra", "-I", PLUGIN_DIR,
             *extra, os.path.join(PLUGIN_DIR, src), "-o", out],
            check=True,
        )
        outs[so] = out
    outs["bad.so"] = os.path.join(PLUGIN_DIR, "bad.so")
    outs["plugin_cases.sh"] = os.path.join(PLUGIN_DIR, "plugin_cases.sh")
    return outs


def prepare_disk(work: str, plugins: dict[str, str], hostfs: str) -> str:
    fs = os.path.join(work, "ferrumfs.img")
    shutil.copyfile(FS_BASE, fs)
    bash = host_bash()
    puts: list[tuple[str, str]] = [(bash, "/bin/bash")]
    for name, path in ldd_deps(bash):
        if name.startswith("ld-linux"):
            guest = f"/lib64/{name}"
        else:
            guest = f"/lib/{name}"
        puts.append((path, guest))
    for name, host in plugins.items():
        if name == "plugin_cases.sh":
            guest = "/plugins/plugin_cases.sh"
        else:
            guest = f"/plugins/{name}"
        puts.append((host, guest))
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
    # mkdisk places the ESP after the kernel in its default 2048-sector slot,
    # which overlaps the 16 MiB kernel image.  The project's fix_layout step
    # moves the ESP to LBA 4096 (the layout used by the shipped images).
    subprocess.run(
        [
            sys.executable, os.path.join(ROOT, "tests", "net", "fix_layout.py"),
            "--image", disk, "--kernel", KERNEL, "--esp", ESP,
            "--size-mb", str(os.path.getsize(disk) // (1024 * 1024)),
        ],
        check=True, stdout=subprocess.DEVNULL,
    )
    return disk


def run_mode(mode: str, disk: str, work: str, log_path: str,
             bash_version: str, api_symbol: bool) -> tuple[list[str], bytes]:
    failures: list[str] = []
    transcript: list[bytes] = []
    q = Qemu(disk, mode, work)
    try:
        q.start()
        boot = q.read_until(rb"ferrum:/# ", 180)
        transcript.append(boot)
        if b"FerrumOS" not in boot:
            failures.append(f"{mode}: kernel did not boot")
        if mode == "uefi" and b"loader=UEFI" not in boot:
            failures.append(f"{mode}: UEFI loader banner missing")

        # The exact command requested by the milestone: real bash -c, real
        # enable -f, real ELF builtin, visible status.
        exact = ("linux /disk/bin/bash --noprofile --norc -c "
                 "'enable -f /disk/plugins/hello.so hello; hello; echo status=$?'")
        q.send(exact)
        out1 = q.read_until(rb"ferrum:/# ", 180)
        transcript.append(out1)
        for marker in (b"hello: builtin_load hook OK",
                       b"hello: real bash loadable builtin OK",
                       b"status=0"):
            if marker not in out1:
                failures.append(
                    f"{mode}: exact command missing {marker.decode()}: "
                    + out1.decode("utf-8", "replace")[-900:])
        if not re.search(rb"linux: pid \d+ exited \(0\)", out1):
            failures.append(f"{mode}: exact command did not exit 0")

        # Extended matrix: unload/reload, API calls, WORD_LIST, help, enable -a,
        # missing symbol, bad ELF, missing file, delete-all.
        q.send("linux /disk/bin/bash --noprofile --norc /disk/plugins/plugin_cases.sh")
        out2 = q.read_until(rb"ferrum:/# ", 240)
        transcript.append(out2)
        expected = {
            b"BASH-VERSION=": "bash version banner",
            b"HELLO-ENABLE-STATUS=0": "no-API plugin enable",
            b"HELLO-STATUS=0": "no-API plugin run",
            b"hello: builtin_unload hook OK": "unload hook",
            b"HELLO-RELOAD-ENABLE-STATUS=0": "reload enable",
            b"HELLO-RELOAD-STATUS=0": "reload run",
            b"API-ENABLE-STATUS=0": "API plugin enable",
            b"api: printf from plugin arg=XYZ": "plugin printf",
            b"API-STATUS=0": "API plugin status",
            b"SECOND-ENABLE-STATUS=0": "second plugin enable",
            b"second: argv[0]=a": "WORD_LIST first arg",
            b"second: argv[1]=b": "WORD_LIST second arg",
            b"SECOND-ONE-STATUS=0": "second plugin success status",
            b"SECOND-TWO-STATUS=1": "second plugin failure status",
            b"HELP-STATUS=0": "help status",
            b"HELP-DOC-STATUS=0": "help long_doc",
            b"ENABLE-LIST-HELLO-STATUS=0": "enable -a lists hello",
            b"ENABLE-LIST-SECOND-STATUS=0": "enable -a lists second",
            b"MISSING-SYMBOL-STATUS=1": "missing struct symbol rejected",
            b"MISSING-SYMBOL-MSG-STATUS=0": "missing symbol diagnostic",
            b"BAD-ELF-STATUS=1": "non-ELF rejected",
            b"MISSING-FILE-STATUS=1": "missing file rejected",
            b"DELETE-ALL-STATUS=0": "delete all plugins",
            b"HELLO-GONE-STATUS=0": "hello gone after delete",
            b"SECOND-GONE-STATUS=0": "second gone after delete",
            b"PLUGIN-CASES-DONE": "matrix completion marker",
        }
        for marker, what in expected.items():
            if marker not in out2:
                failures.append(
                    f"{mode}: {what} ({marker.decode()}) missing: "
                    + out2.decode("utf-8", "replace")[-1200:])
        mv = re.search(rb"BASH-VERSION=(\S+)", out2)
        if not mv or not mv.group(1).decode().startswith(bash_version):
            failures.append(
                f"{mode}: guest bash version {mv.group(1).decode() if mv else '(missing)'}"
                f" != host {bash_version}")
        if api_symbol and b"builtin_error from plugin arg=XYZ" not in out2:
            failures.append(f"{mode}: builtin_error was exported but not observed")
        if not re.search(rb"linux: pid \d+ exited \(0\)", out2):
            failures.append(f"{mode}: plugin script did not exit 0")

        combined = ANSI_RE.sub(b"", b"\n".join(transcript))
        bad = PANIC_RE.search(combined)
        if bad:
            failures.append(f"{mode}: kernel/loader failure marker {bad.group(0)!r}")
        q.send("shutdown")
        time.sleep(1)
    finally:
        q.stop()
        with open(log_path, "wb") as f:
            f.write(b"\n--- step ---\n".join(transcript))
    return failures, b"\n--- step ---\n".join(transcript)


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--mode", choices=("bios", "uefi", "both"), default="both")
    args = ap.parse_args()

    for path in (BIOS, UEFI, FS_BASE, KERNEL, ESP):
        if not os.path.exists(path):
            print(f"missing {path}; run make all")
            return 2
    bash = host_bash()
    version = subprocess.check_output([bash, "--version"], text=True).splitlines()[0]
    m = re.search(r"version (\d+)\.(\d+)\.(\d+)", version)
    if not m:
        print(f"cannot parse bash version: {version}")
        return 2
    if int(m.group(1)) < 5:
        print(f"bash {version} is too old for the 5.x WORD_LIST/struct builtin ABI")
        return 2
    bash_version = f"{m.group(1)}.{m.group(2)}.{m.group(3)}"
    api_symbol = detect_export(bash, "builtin_error")
    if not ldd_deps(bash):
        print(f"{bash} is not dynamically linked; this test requires a dynamic bash")
        return 2

    modes = ["bios", "uefi"] if args.mode == "both" else [args.mode]
    work = tempfile.mkdtemp(prefix="ferrum-bash-plugins-")
    failures: list[str] = []
    try:
        hostfs = build_hostfs()
        plugins = build_plugins(work)
        disk = prepare_disk(work, plugins, hostfs)
        for mode in modes:
            log = LOG_BIOS if mode == "bios" else LOG_UEFI
            f, _ = run_mode(mode, disk, work, log, bash_version, api_symbol)
            failures.extend(f)
    finally:
        shutil.rmtree(work, ignore_errors=True)

    print("Real bash / loadable-builtin test")
    print(f"  bash: {bash} {version}")
    print(f"  API symbol builtin_error exported: {api_symbol}")
    if failures:
        for f in failures:
            print("  FAIL", f)
        print("  RESULT: FAIL")
        return 1
    print("  PASS dynamic host bash runs under the FerrumOS Linux ABI")
    print("  PASS real ELF builtin loads via bash enable -f (dlopen/dlsym)")
    print("  PASS no-API and bash builtin_error/printf plugins execute")
    print("  PASS unload/reload, second object, WORD_LIST argument/status ABI")
    print("  PASS help long_doc, enable -a, missing symbol, bad ELF, missing file")
    print("  PASS BIOS and UEFI boots (no kernel/loader failure markers)")
    print("  RESULT: PASS")
    return 0


if __name__ == "__main__":
    sys.exit(main())
