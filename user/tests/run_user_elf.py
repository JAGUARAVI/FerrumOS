#!/usr/bin/env python3
"""Run a FerrumOS user ELF on the host by emulating the kernel contract.

The host kernel cannot execute FerrumOS syscalls, so this harness loads the
program's PT_LOAD image at its link address, fabricates the documented entry
state (RDI=argc, RSI=argv, RSP -> argc), and intercepts every `int 0x80` with
ptrace to implement the syscalls in docs/SYSCALL_ABI.md.

This validates the real compiled artifact end to end: entry point, argv
plumbing, formatting, brk growth, file I/O and exit codes.  It is a test tool
only; nothing here ships in the initrd.

Usage:
    user/tests/run_user_elf.py build/user/hello.elf [args...]
    user/tests/run_user_elf.py --initrd build/initrd.img --name /bin/hello
"""

from __future__ import annotations

import argparse
import ctypes
import os
import struct
import sys

# ptrace / ELF constants (Linux x86_64)
PTRACE_TRACEME = 0
PTRACE_SYSCALL = 24
PTRACE_GETREGS = 12
PTRACE_SETREGS = 13
PTRACE_PEEKDATA = 2
PTRACE_POKEDATA = 5
PTRACE_O_TRACESYSGOOD = 0x1
PTRACE_SETOPTIONS = 0x4200
SIGTRAP = 5
SIGSEGV = 11
SIGILL = 4
SIGBUS = 7
SIGFPE = 8
SIGSTOP = 19

PROT_READ, PROT_WRITE, PROT_EXEC = 1, 2, 4
MAP_PRIVATE, MAP_ANONYMOUS, MAP_FIXED = 0x02, 0x20, 0x10

BRK_BASE = 0x10000000
BRK_SIZE = 64 * 1024 * 1024
STACK_BASE = 0x20000000
STACK_SIZE = 0x1000000  # 16 MiB, mirrors the kernel's stack window
ARGV_STR_BASE = 0x21000000
UNAME = b"FerrumOS 0.1 x86_64"


class Regs(ctypes.Structure):
    _fields_ = [
        (n, ctypes.c_ulonglong)
        for n in (
            "r15", "r14", "r13", "r12", "rbp", "rbx", "r11", "r10",
            "r9", "r8", "rax", "rcx", "rdx", "rsi", "rdi",
            "orig_rax", "rip", "cs", "eflags", "rsp", "ss",
            "fs_base", "gs_base", "ds", "es", "fs", "gs",
        )
    ]


libc = ctypes.CDLL("libc.so.6", use_errno=True)
libc.ptrace.restype = ctypes.c_long
libc.ptrace.argtypes = [ctypes.c_long, ctypes.c_long, ctypes.c_void_p, ctypes.c_void_p]
libc.personality.argtypes = [ctypes.c_ulong]


def ptrace(req, pid, addr=0, data=0):
    res = libc.ptrace(req, pid, ctypes.c_void_p(addr), ctypes.c_void_p(data))
    if res == -1:
        err = ctypes.get_errno()
        if err != 0:
            raise OSError(err, os.strerror(err), f"ptrace({req})")
    return res


def get_regs(pid):
    r = Regs()
    ptrace(PTRACE_GETREGS, pid, 0, ctypes.addressof(r))
    return r


def set_regs(pid, r):
    ptrace(PTRACE_SETREGS, pid, 0, ctypes.addressof(r))


def elf_load_segments(path):
    blob = open(path, "rb").read()
    if blob[:4] != b"\x7fELF" or blob[4] != 2:
        raise SystemExit(f"{path}: not ELF64")
    e_type, e_machine = struct.unpack_from("<HH", blob, 16)
    if e_type != 2 or e_machine != 62:
        raise SystemExit(f"{path}: expected ET_EXEC/x86-64, got type={e_type} machine={e_machine}")
    entry = struct.unpack_from("<Q", blob, 24)[0]
    phoff = struct.unpack_from("<Q", blob, 32)[0]
    phentsize, phnum = struct.unpack_from("<HH", blob, 54)
    segs = []
    for i in range(phnum):
        base = phoff + i * phentsize
        p_type, p_flags = struct.unpack_from("<II", blob, base)
        (p_offset, p_vaddr, p_paddr, p_filesz, p_memsz, p_align) = struct.unpack_from(
            "<QQQQQQ", blob, base + 8
        )
        if p_type == 3:
            raise SystemExit(f"{path}: has PT_INTERP, refusing")
        if p_type == 1:
            segs.append((p_vaddr, p_offset, p_filesz, p_memsz, p_flags))
    return blob, entry, segs


def read_mem(pid, addr, n):
    out = bytearray()
    while len(out) < n:
        chunk = min(8, n - len(out))
        word = ptrace(PTRACE_PEEKDATA, pid, addr + len(out))
        raw = struct.pack("<q", word)
        out += raw[:chunk]
    return bytes(out)


def write_mem(pid, addr, data):
    i = 0
    while i < len(data):
        chunk = data[i : i + 8]
        if len(chunk) < 8:
            chunk = chunk + read_mem(pid, addr + i + len(chunk), 8 - len(chunk))
        ptrace(PTRACE_POKEDATA, pid, addr + i, struct.unpack("<q", chunk)[0])
        i += 8


class Kernel:
    """The emulated FerrumOS kernel state for one process."""

    def __init__(self, files, out=sys.stdout.buffer):
        self.files = files
        self.out = out
        self.pid_value = 4242
        self.ppid_value = 1
        self.uptime_ms = 1000
        self.ticks_value = 1 << 32
        self.brk_limit = BRK_BASE + BRK_SIZE
        self.brk_value = BRK_BASE
        self.open_fds = {}
        self.next_fd = 3

    def syscall(self, pid, r):
        nr = r.rax & 0xFFFFFFFF
        a1, a2, a3 = r.rdi, r.rsi, r.rdx
        if nr == 0:  # exit
            return ("exit", a1 & 0xFFFFFFFF)
        if nr == 1:  # write
            data = read_mem(pid, a2, a3)
            if a1 in (1, 2):
                self.out.write(data)
                self.out.flush()
            else:
                return -4
            return len(data)
        if nr == 2:  # read
            fd = a1
            if fd == 0:
                return 0
            f = self.open_fds.get(fd)
            if f is None:
                return -4
            data, pos = f
            n = min(a3, len(data) - pos)
            if n > 0:
                write_mem(pid, a2, data[pos : pos + n])
                self.open_fds[fd] = (data, pos + n)
            return n
        if nr == 3:
            return self.pid_value
        if nr == 4:
            return 0
        if nr == 5:  # sleep ms
            self.uptime_ms += a1
            return 0
        if nr == 6:
            return self.uptime_ms
        if nr == 7:  # brk
            if a1 == 0:
                return self.brk_value
            if a1 > self.brk_limit:
                return -2
            self.brk_value = a1
            return a1
        if nr == 8:  # open(path, len, flags)
            path = read_mem(pid, a1, a2).decode("ascii", "replace")
            data = self.files.get(path)
            if data is None:
                return -3
            fd = self.next_fd
            self.next_fd += 1
            self.open_fds[fd] = (data, 0)
            return fd
        if nr == 9:
            if a1 in self.open_fds:
                del self.open_fds[a1]
                return 0
            return -4
        if nr == 10:
            self.ticks_value += 1000
            return self.ticks_value
        if nr == 11:
            return self.ppid_value
        if nr == 12:  # uname(buf, len)
            n = min(a2, len(UNAME))
            write_mem(pid, a1, UNAME[:n])
            return n
        return -8  # ENOSYS

def _child_setup(segs):
    """Map the image, then stop on an int3 (no pending syscall)."""
    libc.mmap.restype = ctypes.c_void_p
    libc.mmap.argtypes = [
        ctypes.c_void_p, ctypes.c_size_t, ctypes.c_int, ctypes.c_int,
        ctypes.c_int, ctypes.c_long,
    ]
    for addr, size in (
        (BRK_BASE, BRK_SIZE),
        (STACK_BASE, STACK_SIZE),
        (ARGV_STR_BASE, 0x100000),
    ):
        res = libc.mmap(ctypes.c_void_p(addr), ctypes.c_size_t(size),
                        PROT_READ | PROT_WRITE,
                        MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0)
        if res in (-1, 0xFFFFFFFFFFFFFFFF, None):
            os._exit(112)
    for vaddr, off, filesz, memsz, flags in segs:
        prot = PROT_READ | (PROT_WRITE if flags & 2 else 0) | (PROT_EXEC if flags & 1 else 0)
        addr = vaddr & ~0xFFF
        size = (memsz + (vaddr - addr) + 0xFFF) & ~0xFFF
        res = libc.mmap(ctypes.c_void_p(addr), ctypes.c_size_t(size), prot,
                        MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0)
        if res in (-1, 0xFFFFFFFFFFFFFFFF, None):
            os._exit(111)
    ptrace(PTRACE_TRACEME, 0)
    # int3 raises SIGTRAP deterministically with no in-flight syscall.
    trap = libc.mmap(None, ctypes.c_size_t(4096), PROT_READ | PROT_WRITE | PROT_EXEC,
                     MAP_PRIVATE | MAP_ANONYMOUS, -1, 0)
    if trap in (-1, 0xFFFFFFFFFFFFFFFF, None):
        os._exit(113)
    ctypes.memmove(trap, b"\xcc\xeb\xfe", 3)  # int3; jmp $
    ctypes.CFUNCTYPE(None)(trap)()
    while True:
        pass


def run(elf, argv, files, trace_limit=None):
    blob, entry, segs = elf_load_segments(elf)
    kern = Kernel(files)

    pid = os.fork()
    if pid == 0:
        _child_setup(segs)

    _, status = os.waitpid(pid, 0)
    if not os.WIFSTOPPED(status) or os.WSTOPSIG(status) != SIGTRAP:
        raise SystemExit(f"child did not stop on int3 (status={status})")

    # Load the image into the tracee now that it is stopped.
    for vaddr, off, filesz, memsz, flags in segs:
        write_mem(pid, vaddr, blob[off : off + filesz])

    # Build [argc][argv0..argvN-1][NULL][envp NULL] on the stack.
    sp = STACK_BASE + STACK_SIZE - 0x1000
    strs = []
    for s in argv:
        raw = s.encode() + b"\x00"
        sp -= len(raw)
        strs.append(sp)
        write_mem(pid, sp, raw)
    sp -= 8
    write_mem(pid, sp, struct.pack("<Q", 0))  # envp NULL (top)
    sp -= 8
    write_mem(pid, sp, struct.pack("<Q", 0))  # argv NULL terminator
    for sptr in reversed(strs):
        sp -= 8
        write_mem(pid, sp, struct.pack("<Q", sptr))
    sp -= 8
    write_mem(pid, sp, struct.pack("<Q", len(argv)))  # argc
    entry_sp = sp

    r = get_regs(pid)
    r.rip = entry
    r.rsp = entry_sp
    r.rdi = len(argv)
    r.rsi = entry_sp + 8
    r.rbp = 0
    r.rax = 0
    set_regs(pid, r)
    ptrace(PTRACE_SETOPTIONS, pid, 0, PTRACE_O_TRACESYSGOOD)

    at_entry = True       # next syscall stop is an entry
    pending = None        # result to install at the exit stop
    stops = 0
    ptrace(PTRACE_SYSCALL, pid, 0, 0)

    while True:
        _, status = os.waitpid(pid, 0)
        if os.WIFEXITED(status):
            return os.WEXITSTATUS(status), "exit"
        if os.WIFSIGNALED(status):
            return -(os.WTERMSIG(status)), "signal"

        sig = os.WSTOPSIG(status)
        if sig == (SIGTRAP | 0x80):
            r = get_regs(pid)
            if at_entry:
                num = r.orig_rax
                args = Regs()
                ctypes.pointer(args)[0] = r
                args.rax = num
                x = kern.syscall(pid, args)
                if isinstance(x, tuple) and x[0] == "exit":
                    try:
                        os.kill(pid, 9)
                        os.waitpid(pid, 0)
                    except OSError:
                        pass
                    return x[1], "exit"
                pending = x
                # Neutralise the host call: an out-of-range syscall number
                # makes the host return -ENOSYS with no side effects.
                r.orig_rax = 0xFFFFFFFFFFFFFFFF
                r.rax = 0xFFFFFFFFFFFFFFFF
                set_regs(pid, r)
                at_entry = False
            else:
                if pending is not None:
                    r.rax = pending & 0xFFFFFFFFFFFFFFFF
                    set_regs(pid, r)
                pending = None
                at_entry = True
            stops += 1
            if trace_limit is not None and stops > trace_limit:
                os.kill(pid, 9)
                os.waitpid(pid, 0)
                return -999, "trace-limit"
            ptrace(PTRACE_SYSCALL, pid, 0, 0)
            continue

        if sig == SIGTRAP:
            ptrace(PTRACE_SYSCALL, pid, 0, 0)
            continue

        # A real CPU fault: this is what `crash` is meant to trigger.
        try:
            os.kill(pid, 9)
            os.waitpid(pid, 0)
        except OSError:
            pass
        if sig in (SIGSEGV, SIGILL, SIGBUS, SIGFPE):
            return -sig, "fault"
        return -sig, "signal"


def files_from_initrd(path):
    import importlib.util

    spec = importlib.util.spec_from_file_location(
        "mkinitrd", os.path.join(os.path.dirname(__file__), "..", "..", "tools", "mkinitrd.py")
    )
    mod = importlib.util.module_from_spec(spec)
    sys.modules["mkinitrd"] = mod  # dataclasses needs the module registered
    spec.loader.exec_module(mod)
    blob = open(path, "rb").read()
    _, entries = mod.parse_image(blob)
    out = {}
    for e in entries:
        if e.mode == mod.MODE_FILE:
            out[e.name] = blob[e.offset : e.offset + e.size]
    return out


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("elf", nargs="?")
    ap.add_argument("--initrd", default=None)
    ap.add_argument("--name", default=None)
    ap.add_argument("args", nargs=argparse.REMAINDER)
    o = ap.parse_args()

    files = {}
    elf = o.elf
    if o.initrd and o.name:
        files = files_from_initrd(o.initrd)
        elf = "/tmp/opencode/initrd-prog"
        open(elf, "wb").write(files[o.name])
    if not elf:
        raise SystemExit("usage: run_user_elf.py <elf> [args...]")

    argv = [os.path.basename(o.name or elf)] + [a for a in o.args if a != "--"]
    code, why = run(elf, argv, files)
    print(f"[harness] {why} code={code}", file=sys.stderr)
    return 0 if code == 0 else 1


if __name__ == "__main__":
    sys.exit(main())
