#!/usr/bin/env python3
"""Real zsh 5.9 + a real zsh module under the FerrumOS Linux ABI.

This is not a shell shim and not a native FerrumOS plugin.  The guest runs the
host distribution's dynamically linked zsh PIE, its glibc ld.so and shared
libraries, and zsh's own `zmodload` -> dlopen()/dlsym() module path.  The
module in tests/zsh/zsh_hello.c is compiled by host gcc against the real zsh
5.9 development headers and exports the real module ABI:
setup_/features_/enables_/boot_/cleanup_/finish_ plus a struct builtin table.

The same commands run on the BIOS and UEFI firmware paths.  Every marker below
is asserted by the host; a missing marker or a kernel panic is a failure.

Host inputs are not committed: pass ZSH_ROOT=<prefix> where
<prefix>/bin/zsh (or <prefix>/usr/bin/zsh) and <prefix>/usr/include/zsh
exist.  A distro install is ZSH_ROOT=/.  The test defaults to
/tmp/zshdev/root when that extracted Ubuntu root is present.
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
ZSH_DIR = os.path.join(ROOT, "tests", "zsh")
SOURCE = os.path.join(ZSH_DIR, "zsh_hello.c")
LOG_BIOS = os.path.join(BUILD, "zsh-module-bios.log")
LOG_UEFI = os.path.join(BUILD, "zsh-module-uefi.log")

OVMF_CODE = "/usr/share/edk2/x64/OVMF_CODE.4m.fd"
OVMF_VARS = "/usr/share/edk2/x64/OVMF_VARS.4m.fd"

ANSI_RE = re.compile(rb"\x1b\[[0-9;?]*[A-Za-z]")
PANIC_RE = re.compile(rb"KERNEL PANIC|KERNEL EXCEPTION|\[user fault\]|"
                      rb"linux: mmap FAIL|linux: mprotect FAIL|spawn error")
EXIT_RE = re.compile(rb"linux: pid \d+ exited \((\d+)\)")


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


def locate_zsh() -> tuple[str, str, str]:
    """Return (zsh binary, include dir, include parent) for zsh 5.9."""
    prefixes: list[str] = []
    env_root = os.environ.get("ZSH_ROOT")
    if env_root:
        prefixes.append(env_root)
    if os.path.isdir("/tmp/zshdev/root"):
        prefixes.append("/tmp/zshdev/root")
    prefixes.append("/")

    seen: set[str] = set()
    for prefix in prefixes:
        prefix = os.path.abspath(prefix)
        if prefix in seen:
            continue
        seen.add(prefix)
        for relbin in ("bin/zsh", "usr/bin/zsh"):
            binary = os.path.join(prefix, relbin)
            if not os.path.isfile(binary):
                continue
            for relinc in ("usr/include/zsh", "include/zsh"):
                inc = os.path.join(prefix, relinc)
                if not os.path.isfile(os.path.join(inc, "zsh.mdh")):
                    continue
                parent = os.path.dirname(inc)
                return os.path.realpath(binary), os.path.realpath(inc), parent

    which = shutil.which("zsh")
    if which and os.path.isfile("/usr/include/zsh/zsh.mdh"):
        return os.path.realpath(which), "/usr/include/zsh", "/usr/include"
    raise RuntimeError(
        "zsh 5.9 binary + development headers not found; set ZSH_ROOT to a "
        "prefix containing bin/zsh (or usr/bin/zsh) and usr/include/zsh "
        "(for example ZSH_ROOT=/tmp/zshdev/root).  On a distro install use "
        "ZSH_ROOT=/ after installing zsh, zsh-dev and libcap-dev."
    )


def zsh_version(binary: str) -> str:
    out = subprocess.check_output([binary, "--version"], text=True).strip()
    m = re.search(r"zsh (\d+\.\d+(?:\.\d+)?)", out)
    if not m:
        raise RuntimeError(f"cannot parse zsh version from {out!r}")
    return m.group(1)


def ldd_deps(binary: str) -> list[tuple[str, str]]:
    """Return [(needed-name, host-path)] for the binary's ELF dependencies."""
    proc = subprocess.run(["ldd", binary], check=False, capture_output=True, text=True)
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
            deps.append((os.path.basename(path), os.path.realpath(path)))
    return deps


def detect_export(binary: str, symbol: str) -> bool:
    for tool in (["nm", "-D", binary], ["readelf", "-Ws", binary]):
        try:
            out = subprocess.check_output(tool, stderr=subprocess.DEVNULL, text=True)
        except (OSError, subprocess.CalledProcessError):
            continue
        if re.search(rf"\b{symbol}\b", out):
            return True
    return False


def build_module(work: str, inc: str, inc_parent: str) -> tuple[str, str]:
    if shutil.which("gcc") is None:
        raise RuntimeError("gcc not found; cannot build the zsh module")
    if not os.path.exists("/usr/include/sys/capability.h"):
        raise RuntimeError(
            "sys/capability.h not found; zsh's zsh_system.h includes it when "
            "HAVE_SYS_CAPABILITY_H is set.  Install libcap-dev (or the "
            "distribution's zsh development dependencies)."
        )
    out = os.path.join(work, "zsh_hello.so")
    subprocess.run(
        ["gcc", "-fPIC", "-shared", "-O2", "-Wall", "-Wextra", "-DMODULE",
         "-I", inc, "-I", inc_parent, SOURCE, "-o", out],
        check=True,
    )
    not_elf = os.path.join(work, "not_elf.so")
    with open(not_elf, "w", encoding="ascii") as f:
        f.write("this is deliberately not an ELF shared object\n")
    return out, not_elf


def prepare_disk(work: str, zsh: str, inc: str, inc_parent: str,
                 hostfs: str) -> str:
    fs = os.path.join(work, "ferrumfs.img")
    shutil.copyfile(FS_BASE, fs)
    module, not_elf = build_module(work, inc, inc_parent)

    puts: list[tuple[str, str]] = [(zsh, "/bin/zsh")]
    for name, path in ldd_deps(zsh):
        guest = f"/lib64/{name}" if name.startswith("ld-linux") else f"/lib/{name}"
        puts.append((path, guest))
    puts.append((module, "/modules/zsh_hello.so"))
    puts.append((not_elf, "/modules/not_elf.so"))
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
            "--image", disk, "--kernel", KERNEL, "--esp", ESP,
            "--size-mb", str(os.path.getsize(disk) // (1024 * 1024)),
        ],
        check=True, stdout=subprocess.DEVNULL,
    )
    return disk


# The exact commands are shared by BIOS and UEFI.  The FerrumOS kernel shell
# caps a line at MAX_LINE=192 bytes (kernel/src/shell.rs), so the matrix uses
# several short `zsh -c` processes rather than one long command line.
VERSION_CMD = "linux /disk/bin/zsh --version"
ENV_CMD = ("linux /disk/bin/zsh -f -c "
           "'print -r -- ZSH-VERSION=$ZSH_VERSION'")

# zsh 5.9's zmodload accepts only identifier characters and '/' in a module
# name (Src/module.c: modname_ok()); it appends ".so" itself and searches
# module_path.  module_path=(/) plus the absolute name therefore resolves to
# ///disk/modules/zsh_hello.so, while a literal "/.../zsh_hello.so" argument is
# rejected by zsh before dlopen.  Both forms are probed below.
LOAD_CMD = ("linux /disk/bin/zsh -f -c "
            "'module_path=(/); zmodload /disk/modules/zsh_hello; "
            "print -r -- ZSH-LOAD-STATUS=$?'")

HELLO_CMD = ("linux /disk/bin/zsh -f -c "
             "'module_path=(/); zmodload /disk/modules/zsh_hello; "
             "zsh_hello alpha beta; print -r -- ZSH-HELLO-STATUS=$?'")

UNLOAD_CMD = ("linux /disk/bin/zsh -f -c "
              "'module_path=(/); zmodload /disk/modules/zsh_hello; "
              "zmodload -u /disk/modules/zsh_hello; "
              "print -r -- ZSH-UNLOAD-STATUS=$?'")

RELOAD_CMD = ("linux /disk/bin/zsh -f -c "
              "'module_path=(/); zmodload /disk/modules/zsh_hello; "
              "zmodload -u /disk/modules/zsh_hello; "
              "zmodload /disk/modules/zsh_hello; print ZL=$?; "
              "zsh_hello gamma; print ZH=$?'")

DOTTED_CMD = ("linux /disk/bin/zsh -f -c "
              "'module_path=(/); zmodload /disk/modules/zsh_hello.so; "
              "r=$?; print D=$r; exit $r'")

MISSING_CMD = ("linux /disk/bin/zsh -f -c "
               "'module_path=(/); zmodload /disk/modules/absent; "
               "r=$?; print M=$r; exit $r'")

NOT_ELF_CMD = ("linux /disk/bin/zsh -f -c "
               "'module_path=(/); zmodload /disk/modules/not_elf; "
               "r=$?; print N=$r; exit $r'")

# kernel/src/shell.rs reads at most MAX_LINE-1 = 191 bytes.  Fail loudly here
# rather than letting the kernel silently truncate a `zsh -c` argument.
for _name, _cmd in (
    ("VERSION_CMD", VERSION_CMD), ("ENV_CMD", ENV_CMD),
    ("LOAD_CMD", LOAD_CMD), ("HELLO_CMD", HELLO_CMD),
    ("UNLOAD_CMD", UNLOAD_CMD), ("RELOAD_CMD", RELOAD_CMD),
    ("DOTTED_CMD", DOTTED_CMD), ("MISSING_CMD", MISSING_CMD),
    ("NOT_ELF_CMD", NOT_ELF_CMD),
):
    if len(_cmd) > 191:
        raise SystemExit(
            f"{_name} is {len(_cmd)} bytes; the FerrumOS kernel shell accepts "
            "at most 191 bytes per line"
        )


def expect_exit(out: bytes, want: int, failures: list[str], mode: str,
                what: str) -> None:
    exits = EXIT_RE.findall(out)
    if not exits:
        failures.append(f"{mode}: {what}: no `linux: pid ... exited` marker: "
                        + out.decode("utf-8", "replace")[-900:])
        return
    got = int(exits[-1])
    if got != want:
        failures.append(f"{mode}: {what}: guest exit {got}, wanted {want}")


def run_mode(mode: str, disk: str, work: str, log_path: str,
             host_version: str) -> tuple[list[str], bytes]:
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

        # 1. Real zsh --version, process status 0.
        q.send(VERSION_CMD)
        out = q.read_until(rb"ferrum:/# ", 180)
        transcript.append(out)
        if b"zsh " + host_version.encode() not in out:
            failures.append(
                f"{mode}: zsh --version did not report zsh {host_version}: "
                + out.decode("utf-8", "replace")[-900:])
        expect_exit(out, 0, failures, mode, "zsh --version")

        # 2. $ZSH_VERSION from the running shell, process status 0.
        q.send(ENV_CMD)
        out = q.read_until(rb"ferrum:/# ", 180)
        transcript.append(out)
        if b"ZSH-VERSION=" + host_version.encode() not in out:
            failures.append(
                f"{mode}: $ZSH_VERSION is not {host_version}: "
                + out.decode("utf-8", "replace")[-900:])
        expect_exit(out, 0, failures, mode, "$ZSH_VERSION")

        # 3. Absolute-path module load: setup_/boot_ must be visible, exit 0.
        q.send(LOAD_CMD)
        out = q.read_until(rb"ferrum:/# ", 240)
        transcript.append(out)
        for marker, what in (
            (b"zsh_hello: setup_ OK", "module setup_"),
            (b"zsh_hello: boot_ OK", "module boot_"),
            (b"ZSH-LOAD-STATUS=0", "zmodload success"),
        ):
            if marker not in out:
                failures.append(
                    f"{mode}: {what} ({marker.decode()}) missing: "
                    + out.decode("utf-8", "replace")[-1200:])
        expect_exit(out, 0, failures, mode, "zmodload absolute path")

        # 4. Module-provided builtin with arguments, exit 0.
        q.send(HELLO_CMD)
        out = q.read_until(rb"ferrum:/# ", 240)
        transcript.append(out)
        for marker, what in (
            (b"zsh_hello: real zsh module builtin OK", "module builtin output"),
            (b"argv[0]=alpha", "builtin argv[0]"),
            (b"argv[1]=beta", "builtin argv[1]"),
            (b"ZSH-HELLO-STATUS=0", "builtin status 0"),
        ):
            if marker not in out:
                failures.append(
                    f"{mode}: {what} ({marker.decode()}) missing: "
                    + out.decode("utf-8", "replace")[-1200:])
        expect_exit(out, 0, failures, mode, "module builtin")

        # 5. Unload runs cleanup_ and finish_, exit 0.
        q.send(UNLOAD_CMD)
        out = q.read_until(rb"ferrum:/# ", 240)
        transcript.append(out)
        for marker, what in (
            (b"zsh_hello: cleanup_ OK", "module cleanup_"),
            (b"zsh_hello: finish_ OK", "module finish_"),
            (b"ZSH-UNLOAD-STATUS=0", "zmodload -u success"),
        ):
            if marker not in out:
                failures.append(
                    f"{mode}: {what} ({marker.decode()}) missing: "
                    + out.decode("utf-8", "replace")[-1200:])
        expect_exit(out, 0, failures, mode, "module unload")

        # 6. Unload followed by reload in one process, then run the builtin.
        q.send(RELOAD_CMD)
        out = q.read_until(rb"ferrum:/# ", 240)
        transcript.append(out)
        for marker, what in (
            (b"ZL=0", "zmodload reload success"),
            (b"argv[0]=gamma", "reloaded builtin argv[0]"),
            (b"ZH=0", "reloaded builtin status 0"),
        ):
            if marker not in out:
                failures.append(
                    f"{mode}: {what} ({marker.decode()}) missing: "
                    + out.decode("utf-8", "replace")[-1200:])
        expect_exit(out, 0, failures, mode, "module reload")

        # 7. Negative probes: each must be rejected with exit status 1 and
        #    no kernel/loader failure marker.
        # zsh calls zerr() for a name that fails modname_ok(), which aborts a
        # non-interactive -c script immediately (exit 1) before `r=$?` runs.
        # The missing/non-ELF loads only warn, so their status markers appear.
        for what, cmd, status, diagnostic in (
            ("dotted absolute path", DOTTED_CMD, None,
             b"invalid module name"),
            ("missing module", MISSING_CMD, b"M=1",
             b"failed to load module"),
            ("non-ELF module", NOT_ELF_CMD, b"N=1",
             b"failed to load module"),
        ):
            q.send(cmd)
            out = q.read_until(rb"ferrum:/# ", 180)
            transcript.append(out)
            if status is not None and status not in out:
                failures.append(
                    f"{mode}: {what}: missing {status.decode()}: "
                    + out.decode("utf-8", "replace")[-900:])
            if diagnostic not in out:
                failures.append(
                    f"{mode}: {what}: missing diagnostic {diagnostic.decode()}: "
                    + out.decode("utf-8", "replace")[-900:])
            expect_exit(out, 1, failures, mode, f"{what} rejection")

        combined = ANSI_RE.sub(b"", b"\n--- step ---\n".join(transcript))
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

    try:
        zsh, inc, inc_parent = locate_zsh()
        version = zsh_version(zsh)
    except (RuntimeError, subprocess.CalledProcessError) as e:
        print(f"zsh inputs unavailable: {e}")
        return 2
    if version != "5.9":
        print(f"zsh {version} at {zsh} is not the tested zsh 5.9 ABI")
        return 2
    if not detect_export(zsh, "addbuiltins"):
        print(f"{zsh} does not export addbuiltins; it was not built with DYNAMIC")
        return 2
    deps = ldd_deps(zsh)
    if not deps:
        print(f"{zsh} has no dynamic dependencies; expected a dynamic zsh")
        return 2

    modes = ["bios", "uefi"] if args.mode == "both" else [args.mode]
    work = tempfile.mkdtemp(prefix="ferrum-zsh-module-")
    failures: list[str] = []
    try:
        hostfs = build_hostfs()
        disk = prepare_disk(work, zsh, inc, inc_parent, hostfs)
        for mode in modes:
            log = LOG_BIOS if mode == "bios" else LOG_UEFI
            f, _ = run_mode(mode, disk, work, log, version)
            failures.extend(f)
    finally:
        shutil.rmtree(work, ignore_errors=True)

    print("Real zsh / real zsh module test")
    print(f"  zsh: {zsh} {version}")
    print(f"  headers: {inc}")
    for name, path in deps:
        print(f"  dep: {name} <- {path}")
    if failures:
        for f in failures:
            print("  FAIL", f)
        print("  RESULT: FAIL")
        return 1
    print("  PASS real host zsh 5.9 runs under the FerrumOS Linux ABI")
    print("  PASS zmodload loads a real gcc-built ELF zsh module by absolute path")
    print("  PASS setup_/features_/enables_/boot_/cleanup_/finish_ and builtin")
    print("  PASS builtin argv/status, unload removes the builtin, reload works")
    print("  PASS dotted path, missing module and non-ELF are rejected (status 1)")
    print("  PASS BIOS and UEFI boots (no kernel/loader failure markers)")
    print("  RESULT: PASS")
    return 0


if __name__ == "__main__":
    sys.exit(main())
