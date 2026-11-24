#!/usr/bin/env python3
"""Native dynamic-linking and static-PIE gate (BIOS, optionally UEFI).

Builds the native loader/shared library/probes, injects them into a disposable
FFS2 image, boots FerrumOS and runs:

  * /disk/bin/statichello            static ET_EXEC baseline (TLS, auxv, call)
  * /disk/bin/piehello               static-PIE relocated by the kernel
  * /disk/bin/dynhello               ET_DYN + PT_INTERP + libferrumdemo.so
  * /disk/bin/dynhello lazy          same, but JUMP_SLOT binding is lazy
  * /disk/bin/statichello exec-dyn   static -> dynamic SYS_EXEC
  * /disk/bin/dynhello exec          dynamic -> static-PIE SYS_EXEC
  * /disk/bin/badinterp              missing interpreter must fail (ENOENT)
  * /disk/bin/badelf                 truncated ELF must fail (ENOEXEC)

It records the loader/kernel load-cycle and call-cycle lines from the probes
into build/nativedyn-bench.json.  QEMU TCG only; no hardware claim.

Usage:
    python3 tests/nativeabi/nativedyn_test.py [--no-build] [--uefi]
Environment:
    NATIVEDYN_MODES=bios,uefi   firmware targets (default bios)
    NATIVEDYN_TIMEOUT=...       boot/command timeout in seconds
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
DYN = os.path.join(BUILD, "nativedyn")
PROBE_STATIC = os.path.join(DYN, "statichello.elf")
PROBE_PIE = os.path.join(DYN, "piehello.elf")
PROBE_DYN = os.path.join(DYN, "dynhello.elf")
LIB = os.path.join(DYN, "libferrumdemo.so")
LOADER = os.path.join(BUILD, "user", "ld-ferrum.elf")
FS_BASE = os.path.join(BUILD, "ffs2.img")
KERNEL = os.path.join(BUILD, "kernel.bin")
STAGE1 = os.path.join(BUILD, "stage1.bin")
STAGE2 = os.path.join(BUILD, "stage2.bin")
ESP = os.path.join(BUILD, "efi-fat.img")
OVMF_CODE = "/usr/share/edk2/x64/OVMF_CODE.4m.fd"
OVMF_VARS = "/usr/share/edk2/x64/OVMF_VARS.4m.fd"
QEMU = os.path.join(ROOT, "tools", "qemu-slots", "qemu-system-x86_64")
PROMPT = b"ferrum:/# "
TIMEOUT = float(os.environ.get("NATIVEDYN_TIMEOUT", "240"))


class Fail(Exception):
    pass


class Serial:
    def __init__(self, sock):
        self.sock = sock
        self.sock.setblocking(False)
        self.buf = b""
        self.all = bytearray()

    def read_until(self, needle: bytes, timeout=TIMEOUT) -> bytes:
        end = time.time() + timeout
        while time.time() < end:
            idx = self.buf.find(needle)
            if idx >= 0:
                out = self.buf[: idx + len(needle)]
                self.buf = self.buf[idx + len(needle):]
                self.all += out
                return out
            r, _, _ = select.select([self.sock], [], [], 0.2)
            if r:
                chunk = self.sock.recv(65536)
                if not chunk:
                    break
                self.buf += chunk
        out = self.buf
        self.buf = b""
        self.all += out
        return out

    def send(self, text: str):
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


def build_hostfs() -> str:
    exe = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
    if os.path.exists(exe):
        return exe
    env = dict(os.environ)
    env["PATH"] = env.get("HOME", "/root") + "/.cargo/bin:" + env.get("PATH", "")
    subprocess.run(["cargo", "build", "--release"], cwd=os.path.join(ROOT, "hostfs"),
                   check=True, env=env, stdout=subprocess.DEVNULL)
    return exe


def ensure_artifacts() -> None:
    need = [PROBE_STATIC, PROBE_PIE, PROBE_DYN, LIB, LOADER]
    if all(os.path.exists(p) for p in need):
        return
    env = dict(os.environ)
    env["PATH"] = env.get("HOME", "/root") + "/.cargo/bin:/usr/sbin:" + env.get("PATH", "")
    subprocess.run([os.path.join(ROOT, "user", "native_ld", "build.sh")],
                   cwd=ROOT, check=True, env=env)


def make_bad_files(work: str) -> dict[str, str]:
    """Two malformed images the kernel must reject before running any code."""
    bad_interp = os.path.join(work, "badinterp")
    data = bytearray(open(PROBE_DYN, "rb").read())
    old = b"/bin/ld-ferrum\x00"
    new = b"/bin/no-ferrum\x00"
    idx = data.find(old)
    if idx < 0:
        raise Fail("cannot patch PT_INTERP in dynhello")
    data[idx:idx + len(old)] = new
    open(bad_interp, "wb").write(data)
    os.chmod(bad_interp, 0o755)

    # A static-PIE with one relocation retagged from R_X86_64_RELATIVE (8)
    # to R_X86_64_GLOB_DAT (6): the kernel's static-PIE path must reject it
    # with ENOEXEC instead of writing an unrelocated slot.
    bad_pie = os.path.join(work, "badpie")
    data = bytearray(open(PROBE_PIE, "rb").read())
    import struct
    phoff = struct.unpack_from("<Q", data, 32)[0]
    phentsize, phnum = struct.unpack_from("<HH", data, 54)
    rela = None
    rela_size = 0
    for i in range(phnum):
        o = phoff + i * phentsize
        p_type, _flags, p_off, _va, _pa, p_filesz, _memsz, _align = struct.unpack_from(
            "<IIQQQQQQ", data, o)
        if p_type == 2:  # PT_DYNAMIC
            off = p_off
            while off + 16 <= p_off + p_filesz:
                tag, val = struct.unpack_from("<Qq", data, off)
                off += 16
                if tag == 0:
                    break
                if tag == 7:    # DT_RELA
                    rela = val
                elif tag == 8:  # DT_RELASZ
                    rela_size = val
    if rela is None or rela_size < 24:
        raise Fail("cannot locate .rela.dyn in piehello")
    # PT_LOAD layout: first LOAD maps file offset 0 at vaddr 0.
    struct.pack_into("<Q", data, rela + 8, 6)
    open(bad_pie, "wb").write(data)
    os.chmod(bad_pie, 0o755)

    bad_elf = os.path.join(work, "badelf")
    data = bytearray(open(PROBE_STATIC, "rb").read()[:256])
    if len(data) < 64:
        raise Fail("statichello too small")
    data[4] = 2
    data[5] = 1
    data[6] = 1
    data[16] = 3  # ET_DYN
    data[18] = 62
    open(bad_elf, "wb").write(data)
    os.chmod(bad_elf, 0o755)
    return {"badinterp": bad_interp, "badelf": bad_elf, "badpie": bad_pie}


def build_linux_baseline(work: str):
    """Build the glibc/ld.so control for the dynamic call benchmark.

    Returns None (with a printed note) when the host has no suitable
    toolchain/runtime; that is a skip, not a native-side failure.
    """
    if shutil.which("gcc") is None:
        print("bench: skipping Linux baseline (gcc not found)")
        return None
    ld_so = os.path.realpath("/lib64/ld-linux-x86-64.so.2")
    libc = "/lib/x86_64-linux-gnu/libc.so.6"
    if not os.path.exists(ld_so) or not os.path.exists(libc):
        print("bench: skipping Linux baseline (host ld.so/libc not found)")
        return None
    src = os.path.join(ROOT, "tests", "nativeabi", "dyn")
    lib = os.path.join(work, "liblinuxbench.so")
    exe = os.path.join(work, "linuxbench")
    try:
        subprocess.run(["gcc", "-O2", "-fPIC", "-shared", "-o", lib,
                        os.path.join(src, "linuxbench_lib.c"),
                        "-Wl,-soname,liblinuxbench.so"], check=True,
                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        subprocess.run(["gcc", "-O2", "-o", exe,
                        os.path.join(src, "linuxbench.c"),
                        "-L" + work, "-llinuxbench",
                        "-Wl,-rpath,/disk/lib"], check=True,
                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    except subprocess.CalledProcessError as exc:
        print(f"bench: skipping Linux baseline (gcc failed: {exc})")
        return None
    return {"exe": exe, "lib": lib, "ld_so": ld_so, "libc": libc}


def make_image(work: str, bad: dict[str, str], linux=None) -> str:
    for path in (FS_BASE, KERNEL, STAGE1, STAGE2, ESP):
        if not os.path.exists(path):
            raise Fail(f"missing build artifact {path}; run make")
    fs = os.path.join(work, "ferrumfs.img")
    shutil.copyfile(FS_BASE, fs)
    hostfs = build_hostfs()
    puts = [
        (PROBE_STATIC, "/bin/statichello"),
        (PROBE_PIE, "/bin/piehello"),
        (PROBE_DYN, "/bin/dynhello"),
        (LIB, "/lib/libferrumdemo.so"),
        (bad["badinterp"], "/bin/badinterp"),
        (bad["badelf"], "/bin/badelf"),
        (bad["badpie"], "/bin/badpie"),
    ]
    if linux:
        puts += [
            (linux["exe"], "/bin/linuxbench"),
            (linux["lib"], "/lib/liblinuxbench.so"),
            (linux["ld_so"], "/lib64/ld-linux-x86-64.so.2"),
            (linux["libc"], "/lib/libc.so.6"),
        ]
    args = [hostfs, "--image", fs]
    for host, guest in puts:
        args += ["--put", host, guest]
    subprocess.run(args, check=True, stdout=subprocess.DEVNULL)
    disk = os.path.join(work, "disk.img")
    subprocess.run(
        [sys.executable, os.path.join(ROOT, "tools", "mkdisk.py"),
         "--stage1", STAGE1, "--stage2", STAGE2, "--kernel", KERNEL,
         "--efi", ESP, "--fs", fs, "--out", disk],
        check=True, stdout=subprocess.DEVNULL,
    )
    subprocess.run(
        [sys.executable, os.path.join(ROOT, "tests", "net", "fix_layout.py"),
         "--image", disk, "--kernel", KERNEL, "--esp", ESP, "--size-mb", "512"],
        check=True, stdout=subprocess.DEVNULL,
    )
    return disk


class Session:
    def __init__(self, image: str, mode: str, work: str):
        self.dir = tempfile.mkdtemp(prefix=f"ferrum-nativedyn-{mode}-", dir=work)
        self.serial_path = os.path.join(self.dir, "serial.sock")
        self.image = image
        self.mode = mode
        self.proc = None
        self.serial = None

    def start(self):
        cmd = [
            QEMU, "-M", "q35", "-cpu", "max", "-m", "1024",
            "-smp", "1", "-display", "none", "-no-reboot",
            "-vga", "std",
            "-serial", f"unix:{self.serial_path},server=on,wait=on",
            "-nic", "none",
        ]
        if self.mode == "uefi":
            if not os.path.exists(OVMF_CODE) or not os.path.exists(OVMF_VARS):
                raise Fail("OVMF firmware missing")
            self.vars = os.path.join(self.dir, "OVMF_VARS.4m.fd")
            shutil.copyfile(OVMF_VARS, self.vars)
            cmd += [
                "-drive", f"if=pflash,format=raw,readonly=on,file={OVMF_CODE}",
                "-drive", f"if=pflash,format=raw,file={self.vars}",
            ]
        cmd += ["-drive", f"file={self.image},format=raw,if=ide"]
        env = dict(os.environ)
        env.setdefault("QEMU_SLOTS", "1")
        env.setdefault("QEMU_SLOT_DIR", os.path.join(self.dir, "slots"))
        env.setdefault("TEST_TMPDIR", self.dir)
        self.proc = subprocess.Popen(cmd, stdout=subprocess.DEVNULL,
                                     stderr=subprocess.DEVNULL, env=env)
        self.serial = Serial(connect_unix(self.serial_path, 60))

    def stop(self):
        if self.proc and self.proc.poll() is None:
            self.proc.terminate()
            try:
                self.proc.wait(5)
            except subprocess.TimeoutExpired:
                self.proc.kill()
        shutil.rmtree(self.dir, ignore_errors=True)




def parse_bench(text: bytes) -> list[dict]:
    rows = []
    for m in re.finditer(rb"NATIVEDYN-BENCH (\S+) ((?:\w+=\S+ )*\w+=\S+)", text):
        kind = m.group(1).decode()
        row = {"kind": kind}
        for kv in m.group(2).split():
            k, v = kv.decode().split("=", 1)
            if v.isdigit():
                row[k] = int(v)
            else:
                row[k] = v
        rows.append(row)
    for m in re.finditer(rb"NATIVEDYN-LD ok ((?:\w+=\S+ )*\w+=\S+)", text):
        row = {"kind": "loader"}
        for kv in m.group(1).split():
            k, v = kv.decode().split("=", 1)
            row[k] = int(v) if v.isdigit() else v
        rows.append(row)
    return rows


def median(vals):
    vals = sorted(vals)
    if not vals:
        return None
    return vals[len(vals) // 2]


def summarise(rows: list[dict]) -> list[dict]:
    groups: dict[tuple, list[dict]] = {}
    for row in rows:
        key = (row["kind"], row.get("binding", ""))
        groups.setdefault(key, []).append(row)
    out = []
    for (kind, binding), group in sorted(groups.items()):
        entry = {"kind": kind, "binding": binding, "samples": len(group)}
        for field in ("load_cycles", "kernel_cycles", "loader_cycles",
                      "call_cyc100", "call_min_cyc100", "plt_cyc100",
                      "plt_min_cyc100", "first_plt_cycles", "first_cyc"):
            vals = [g[field] for g in group if isinstance(g.get(field), int)]
            if vals:
                entry[field] = median(vals)
                entry[field + "_min"] = min(vals)
        out.append(entry)
    return out


def run_step(s: Serial, cmd: str, expect: list[bytes], timeout=TIMEOUT) -> bytes:
    s.send(cmd)
    out = s.read_until(b"ferrum:/# ", timeout)
    text = out
    for marker in expect:
        if marker not in text:
            raise Fail(f"{cmd!r}: missing {marker!r}\n{text[-4000:].decode('utf-8', 'replace')}")
    if b"NATIVEDYN-FAIL" in text:
        raise Fail(f"{cmd!r}: probe failure\n{text[-4000:].decode('utf-8', 'replace')}")
    return text


def run_one(mode: str, work: str) -> tuple[bool, str, list[dict]]:
    s = None
    log = os.path.join(BUILD, f"nativedyn-{mode}.log")
    benches: list[dict] = []
    try:
        bad = make_bad_files(work)
        linux = build_linux_baseline(work)
        image = make_image(work, bad, linux)
        s = Session(image, mode, work)
        s.start()
        boot = s.serial.read_until(PROMPT, 300)
        if b"FerrumOS" not in boot:
            return False, f"{mode}: kernel did not boot", []
        reps = int(os.environ.get("NATIVEDYN_REPS", "3"))
        steps = [
            ("run /disk/bin/statichello",
             [b"NATIVEDYN-RESULT PASS static", b"NATIVEDYN-OK STATIC-TLS"]),
            ("run /disk/bin/piehello",
             [b"NATIVEDYN-RESULT PASS pie", b"NATIVEDYN-OK PIE-RELOC"]),
            ("run /disk/bin/dynhello",
             [b"NATIVEDYN-RESULT PASS dyn", b"NATIVEDYN-LD ok",
              b"binding=eager", b"NATIVEDYN-OK DYN-CALLBACK"]),
            ("run /disk/bin/dynhello lazy",
             [b"NATIVEDYN-RESULT PASS dyn", b"binding=lazy"]),
        ]
        for _ in range(reps):
            for cmd, markers in steps:
                out = run_step(s.serial, cmd, markers)
                if not re.search(rb"run: pid \d+ exited \(0\)", out):
                    raise Fail(f"{cmd!r}: non-zero exit\n{out[-2000:].decode('utf-8', 'replace')}")
                benches.extend(parse_bench(out))

        exec_steps = [
            ("run /disk/bin/statichello exec-dyn",
             [b"NATIVEDYN-OK STATIC-EXEC-DYN", b"NATIVEDYN-RESULT PASS dyn"]),
            ("run /disk/bin/dynhello exec",
             [b"NATIVEDYN-OK DYN-EXEC", b"NATIVEDYN-OK PIE-EXEC",
              b"NATIVEDYN-RESULT PASS pie"]),
        ]
        for cmd, markers in exec_steps:
            out = run_step(s.serial, cmd, markers)
            if not re.search(rb"run: pid \d+ exited \(0\)", out):
                raise Fail(f"{cmd!r}: non-zero exit\n{out[-2000:].decode('utf-8', 'replace')}")
            benches.extend(parse_bench(out))

        if linux:
            for _ in range(reps):
                out = run_step(s.serial, "linux-dyn /disk/bin/linuxbench",
                               [b"LINUXDYN-RESULT PASS"])
                if not re.search(rb"linux-dyn: pid \d+ exited \(0\)", out):
                    raise Fail("linux baseline: non-zero exit")
                for m in re.finditer(
                        rb"LINUXDYN-BENCH (\S+) ((?:\w+=\S+ )*\w+=\S+)", out):
                    row = {"kind": "linux", "binding": m.group(1).decode()}
                    for kv in m.group(2).split():
                        k, v = kv.decode().split("=", 1)
                        row[k] = int(v) if v.isdigit() else v
                    benches.append(row)

        # The loader is an ordinary /bin program; a direct run must refuse
        # rather than fault on the (unmapped) handoff page.
        out = run_step(s.serial, "run /bin/ld-ferrum",
                       [b"ld-ferrum: not an interpreter"], 60)
        if not re.search(rb"run: pid \d+ exited \(126\)", out):
            raise Fail("direct ld-ferrum run did not exit 126")

        # Negative: the kernel must reject a missing interpreter and a
        # truncated ELF before any user code runs.
        out = run_step(s.serial, "run /disk/bin/badinterp", [], 60)
        if b"run: error -3" not in out:
            raise Fail(f"badinterp: expected ENOENT (-3)\n{out[-2000:].decode('utf-8', 'replace')}")
        out = run_step(s.serial, "run /disk/bin/badelf", [], 60)
        if b"run: error -8" not in out:
            raise Fail(f"badelf: expected ENOEXEC (-8)\n{out[-2000:].decode('utf-8', 'replace')}")
        out = run_step(s.serial, "run /disk/bin/badpie", [], 60)
        if b"run: error -8" not in out:
            raise Fail(f"badpie: expected ENOEXEC (-8)\n{out[-2000:].decode('utf-8', 'replace')}")

        text = bytes(s.serial.all)
        return True, f"{mode}: PASS", benches
    except Fail as exc:
        return False, f"{mode}: {exc}", benches
    finally:
        if s:
            try:
                with open(log, "wb") as lf:
                    lf.write(bytes(s.serial.all))
            except OSError:
                pass
            s.stop()


def main() -> int:
    if "--help" in sys.argv:
        print(__doc__)
        return 0
    if "--no-build" not in sys.argv:
        ensure_artifacts()
    modes = [m.strip() for m in os.environ.get("NATIVEDYN_MODES", "bios").split(",")
             if m.strip()]
    if "--uefi" in sys.argv and "uefi" not in modes:
        modes.append("uefi")
    work = tempfile.mkdtemp(prefix="ferrum-nativedyn-work-", dir=os.environ.get("TEST_TMPDIR"))
    failures = 0
    all_bench: list[dict] = []
    try:
        for mode in modes:
            ok, msg, benches = run_one(mode, work)
            print(msg)
            all_bench.extend(benches)
            if not ok:
                failures += 1
    finally:
        shutil.rmtree(work, ignore_errors=True)
    if all_bench:
        summary = summarise(all_bench)
        out = os.path.join(BUILD, "nativedyn-bench.json")
        with open(out, "w") as f:
            json.dump({"raw": all_bench, "summary": summary}, f,
                      indent=2, sort_keys=True)
        print(f"bench: {len(all_bench)} samples -> {out}")
        for row in summary:
            print("  " + " ".join(f"{k}={v}" for k, v in row.items()))
    if failures:
        print(f"NATIVEDYN: FAIL ({failures} firmware target(s))")
        return 1
    print(f"NATIVEDYN: PASS ({' + '.join(m.upper() for m in modes)})")
    return 0


if __name__ == "__main__":
    sys.exit(main())
