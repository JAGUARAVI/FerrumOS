> **Historical design note:** current behavior is in `docs/LINUX_ABI.md`,
> `docs/SYSCALL_ABI.md` and the code. This file records the original design and
> may describe work that has since landed or changed.

# Linux x86_64 ABI compatibility design for FerrumOS

**Status: design + host-tested foundation, partially integrated. Firefox does
not run on FerrumOS.** This document describes what the compatibility layer
must do, what exists in the tree today, and where the hard boundaries are. The
lead added `mod linux_abi;` to `kernel/src/main.rs` during this run, so the
module compiles into the real kernel; no Linux task entry, loader or
`LinuxSyscall` handler exists yet. The host-tested part is
`kernel/src/linux_abi/` + `compat/hosttest.rs`.

The design target is a **native Linux userspace ABI**, not a Linux kernel and
not virtualization. There is no VM, no hardware passthrough and no emulator in
the path. A Linux program executes as a FerrumOS ring-3 task; the kernel
implements the Linux syscall contract.

Companion documents:

* [LOW_ADDRESS_LOADER.md](LOW_ADDRESS_LOADER.md) — 0x400000 conflict, the
  applied 8 GiB PMM bitmap/PDS change, 4..16 MiB PML4 plan, pitfalls.
* [FIREFOX_FEASIBILITY.md](FIREFOX_FEASIBILITY.md) — measured Firefox 160.0.1
  dependencies and the staging plan.
* `tests/linux/README.md` — integration gates.

---

## 1. Entry path

### 1.1 Native Linux tasks use `syscall`, not FerrumOS `int 0x80`

FerrumOS's existing ABI is `int 0x80` with its own numbers (`docs/SYSCALL_ABI.md`,
`kernel/src/syscall.rs`). It is **not** the Linux x86_64 ABI:

* glibc on x86_64 issues the `syscall` instruction, not `int 0x80`;
* Linux `int 0x80` in 64-bit mode is the **i386** ABI: different numbers,
  different argument registers, 32-bit pointers;
* the FerrumOS numbers 0–38 are unrelated to Linux numbers (Linux 0 is `read`,
  FerrumOS 0 is `exit`).

A Linux task therefore needs the architectural `syscall` path. The existing
`int 0x80` path can remain for native FerrumOS userland and as a debugging
fallback, but it cannot run glibc.

### 1.2 MSRs and GDT selectors

`kernel/src/gdt.rs` has:

| selector | use |
|---------:|-----|
| `0x08` | kernel code (DPL 0) |
| `0x10` | kernel data (DPL 0) |
| `0x18` | user data (DPL 3) |
| `0x20` | user code (DPL 3) |
| `0x28` | TSS |

For `syscall`:

```
EFER.SCE      = 1
IA32_STAR     = (0x10 << 48) | (0x08 << 32)
IA32_LSTAR    = address of syscall_entry
IA32_FMASK    = RFLAGS.IF | TF | DF | AC = 0x40700
```

Why `0x10` in STAR[63:48]: SYSRET computes user CS as `STAR[63:48] + 16` and
user SS as `STAR[63:48] + 8`, with RPL 3 applied by the CPU. `0x10 + 16 = 0x20`
(user CS), `0x10 + 8 = 0x18` (user SS). This differs from Linux's `0x23`
because Linux has a different GDT layout (user32 CS at 0x23, user DS at 0x2b,
user CS at 0x33). Do not copy Linux's STAR constant.

`FMASK` clears interrupts, the trap flag, the direction flag and alignment
check on entry. The kernel's compiler assumes DF=0.

### 1.3 Stack switch

`syscall` does **not** switch the stack. The entry stub must:

1. `swapgs` (user `GS_BASE` ↔ kernel `GS_BASE`; `KERNEL_GS_BASE` holds the
   kernel per-CPU pointer while in user mode);
2. load a kernel RSP from the per-CPU area (`gs:0`), storing the user RSP in
   a scratch slot;
3. push the user register frame (`rax, rdi, rsi, rdx, r10, r8, r9, rcx, r11`,
   plus callee-saved registers as needed);
4. call the Rust dispatcher;
5. restore the frame and return with `sysretq` or `iretq`.

FerrumOS is single-core today, so a **single static entry state** is enough
for the first integration, but the code must be written as a per-CPU structure
so SMP does not become a silent corruption later. The TSS `rsp0` is used by
interrupts from ring 3; `syscall` must not rely on it because the CPU does not
load RSP from the TSS for `syscall`.

Return-path hazards:

* `SYSRET` requires RCX to be a canonical user RIP. A malicious or buggy
  userspace RCX causes a #GP in ring 0. Either validate RCX and RFLAGS or use
  `iretq`; Linux uses entry trampolines and a careful SYSRET path.
* RCX and R11 are clobbered by `syscall`; userspace expects them clobbered,
  but a signal frame must save the *original* values.
* Do not enable interrupts in the entry stub until the kernel stack and frame
  are valid.
* Never return a positive value in `rax` to indicate an error. Linux userspace
  tests `rax` in `[-4095, -1]`; a positive errno is interpreted as success.

### 1.4 Register contract

| register | syscall input | return |
|----------|---------------|--------|
| `rax` | syscall number | result or `-errno` |
| `rdi` | arg 0 | preserved |
| `rsi` | arg 1 | preserved |
| `rdx` | arg 2 | preserved |
| `r10` | arg 3 (not `rcx`) | preserved |
| `r8` | arg 4 | preserved |
| `r9` | arg 5 | preserved |
| `rcx` | clobbered (return RIP) | clobbered |
| `r11` | clobbered (saved RFLAGS) | clobbered |
| all other GPRs | — | preserved |

The dispatcher exposes `LinuxRegs` and `args()` in
`kernel/src/linux_abi/dispatcher.rs`. `syscall_entry` should fill it from the
push frame; `dispatch()` is the only place that writes `rax`.

### 1.5 Errno conversion

Handlers return `Result<i64, Errno>`. `Errno::as_i64()` negates exactly once.
`-ENOSYS` is the correct answer for a known-but-unimplemented syscall, not
`-EINVAL`: glibc and Rust's standard library probe features by calling a
syscall and checking for `ENOSYS`, then fall back. Returning `EINVAL` breaks
the fallback.

The validator (`validate_args`) checks pointers, lengths, fd width and
structure sizes *before* a handler runs. It uses a `UserMemory` trait; the
kernel implementation must walk the current Linux task's page tables and must
not reuse the existing `user::copy_to_user`, which is hard-limited to
`USER_BASE..USER_LIMIT` (see §9).

---

## 2. Syscall table

`kernel/src/linux_abi/numbers.rs` contains **379 rows** covering x86_64 Linux
numbers `0..=335` and `424..=466` (the classic table plus modern additions,
snapshot through Linux 6.13; 335 is `uretprobe`). `336..=423` are unassigned.
The table is sorted and binary-searched; the host test asserts strict ordering
and uniqueness and checks it against the official `syscall_64.tbl` names.

`dispatcher::SPECS` contains **137 validated signatures** for the syscalls that
have a concrete implementation plan; anything else is `-ENOSYS` rather than a
guessed pointer type.

A precise ABI also needs the **semantic** table. The status column is about
FerrumOS today, not about the Linux numbers.

### 2.1 Process, thread and signal-adjacent calls

| nr | name | FerrumOS today | Required behavior |
|---:|------|----------------|-------------------|
| 39 | getpid | native pid | Linux PID (thread-group leader) |
| 186 | gettid | — | per-thread TID |
| 110 | getppid | native parent | Linux PPID |
| 56 | clone | no | thread/process creation; flags in §7 |
| 435 | clone3 | no | struct clone_args; ENOSYS fallback is acceptable initially |
| 57 | fork | no | deep-copy address space (no COW refcounts yet) |
| 58 | vfork | no | suspend parent until exec/exit; hard, defer |
| 59 | execve | no | load ELF from rootfs, replace image, keep PID |
| 322 | execveat | no | exec at dirfd/path or `AT_EMPTY_PATH` |
| 60 | exit | native `task_exit` | exit current thread only |
| 231 | exit_group | no | terminate whole thread group |
| 61 | wait4 | native `wait_pid` | `pid`, status, options, rusage |
| 247 | waitid | no | `P_PID`/`P_ALL`, `WNOWAIT`, siginfo |
| 62 | kill | native `kill` | signal to pid/process group |
| 200 | tkill | no | signal to one TID |
| 234 | tgkill | no | signal to TID in thread group |
| 218 | set_tid_address | no | clear-TID pointer for glibc |
| 273 | set_robust_list | no | 24-byte robust list, len == 24 |
| 274 | get_robust_list | no | copy pointer/len |
| 334 | rseq | no | 32-byte rseq registration; ENOSYS is a valid first answer |
| 158 | arch_prctl | no | FS/GS base; §3 |
| 157 | prctl | no | name, dumpable, no_new_privs, PDEATHSIG, seccomp probe |
| 97/160/302 | getrlimit/setrlimit/prlimit64 | no | RLIMIT_NOFILE, STACK, CORE, AS |
| 203/204 | sched_set/getaffinity | no | one-CPU mask `{1}`; glibc uses it |
| 142–148 | sched_* | no | accept/return sane single-core values |
| 309 | getcpu | no | cpu=0, node=0 |
| 324 | membarrier | no | query mask 0; ENOSYS fallback |
| 202 | futex | no | §6 |
| 13/14/15 | rt_sigaction/procmask/sigreturn | no | §7 |
| 127–131 | rt_sigpending/timedwait/queueinfo/sigsuspend/sigaltstack | no | §7 |
| 282/289 | signalfd/signalfd4 | no | fd delivering siginfo |
| 297 | rt_tgsigqueueinfo | no | thread-directed queued signal |

### 2.2 Memory

| nr | name | FerrumOS today | Required behavior |
|---:|------|----------------|-------------------|
| 9 | mmap | anonymous 24–64 MiB only, address ignored | arbitrary VA, hint/FIXED, anon + file-backed, `MAP_PRIVATE/SHARED`, guard/stack flags |
| 10 | mprotect | no | split mappings, W^X transitions, RELRO |
| 11 | munmap | only mmap window | arbitrary mapping, partial unmap |
| 12 | brk | 16 MiB window | glibc malloc; grow/shrink; return old break |
| 25 | mremap | no | grow/shrink, MAYMOVE, FIXED; glibc realloc |
| 26 | msync | no | no-op success for private/anon; file-backed later |
| 27 | mincore | no | resident page vector |
| 28 | madvise | no | DONTNEED/FREE/SEQUENTIAL/WILLNEED; no-op acceptable for many |
| 149–152 | mlock/munlock/mlockall/munlockall | no | success if no swap |
| 325 | mlock2 | no | success/ENOSYS |
| 216 | remap_file_pages | no | ENOSYS |
| 279 | move_pages | no | ENOSYS |
| 323 | userfaultfd | no | ENOSYS |
| 447 | memfd_secret | no | ENOSYS |
| 462 | mseal | no | ENOSYS or no-op |

`mmap` is the single most important memory call for glibc and Firefox:

* `MAP_ANONYMOUS` (0x20) with `fd == -1`, offset 0: allocate zeroed pages.
* `MAP_FIXED` (0x10): replace the range exactly; `MAP_FIXED_NOREPLACE`
  (0x100000): fail with `EEXIST` on collision.
* `MAP_PRIVATE` (0x02) file-backed: for `ld.so`, map file pages; a first
  implementation can read the file and copy into anonymous pages, but shared
  libraries should share clean file pages eventually.
* `MAP_SHARED` (0x01) + `memfd`/shm: used by GTK/Cairo/Wayland and Firefox IPC.
* `PROT_NONE` guard pages and `PROT_EXEC`; W^X must allow RW→RX `mprotect`
  transitions (JITs and RELRO).
* `MAP_STACK`/`MAP_GROWSDOWN` (0x20000/0x100): at minimum accept the flags;
  stack growth on fault is optional if the full 8 MiB stack is mapped.
* `mmap_min_addr` 0x10000: reject low mappings unless a privileged path
  explicitly allows them (the 0x400000 image is above it).
* Return `MAP_FAILED` = `(void *)-1` on failure, not 0.

The current `SYS_MMAP` ignores the address and allocates sequentially from
24 MiB to 64 MiB, with no file offset and no `MAP_FIXED`. It cannot support
`ld.so`, GTK, or Firefox. The new path must use the general user VM plan, not
the 64 MiB native window.

### 2.3 Files, directories and descriptors

| nr | name | FerrumOS today | Required behavior |
|---:|------|----------------|-------------------|
| 2/257/437 | open/openat/openat2 | open read-only by path; flags ignored; no dirfd | path resolution, flags, `O_CLOEXEC`, `O_DIRECTORY`, `O_PATH`, symlinks |
| 3 | close | 8 fixed fd slots | process fd table, object refcounts |
| 0/1/17/18 | read/write/pread64/pwrite64 | console/pipe/file read; file write limited | arbitrary fd, offsets, short reads, `EAGAIN` |
| 19/20/295/296/327/328 | readv/writev/preadv/pwritev | no | iovec arrays, `IOV_MAX` |
| 8 | lseek | no | SEEK_SET/CUR/END/DATA/HOLE |
| 4/5/6/262/332 | stat/fstat/lstat/newfstatat/statx | only path stat with a 16-byte struct | full 144-byte `stat`, 256-byte `statx`, timestamps, modes |
| 217/78 | getdents64/getdents | custom `readdir` | dirent records with ino/off/type/name |
| 89/267 | readlink/readlinkat | no | symlink targets, `/proc/self/exe`, `/proc/self/fd/N` |
| 21/269/439 | access/faccessat/faccessat2 | no | `F_OK/R_OK/W_OK/X_OK`, `AT_EACCESS` |
| 72 | fcntl | no | `F_GETFD/SETFD`, `F_GETFL/SETFL`, `F_DUPFD`, `F_DUPFD_CLOEXEC`, `F_SETLK` (NSS/SQLite) |
| 32/33/292 | dup/dup2/dup3 | no | shared file description, `CLOEXEC`, `dup3` EINVAL on same fd |
| 22/293 | pipe/pipe2 | 16 pipes, 4 KiB ring | Linux pipe object, `O_NONBLOCK`, `O_CLOEXEC`, `EFD` semantics |
| 74/75 | fsync/fdatasync | no | profile and NSS DB writes |
| 76/77 | truncate/ftruncate | no | ftruncate for memfd/shm/profile |
| 82/264/316 | rename/renameat/renameat2 | no | atomic replace, `RENAME_NOREPLACE` |
| 83/258 | mkdir/mkdirat | native mkdir_p | mode, EEXIST |
| 84/263 | rmdir/unlinkat | native unlink | directory rules, `AT_REMOVEDIR` |
| 87 | unlink | native | |
| 88/266 | symlink/symlinkat | no | `/proc/self/fd`, library aliases |
| 90/91/268/452 | chmod/fchmod/fchmodat/fchmodat2 | no | modes, `AT_SYMLINK_NOFOLLOW` |
| 79/80/81 | getcwd/chdir/fchdir | no | per-process cwd |
| 137/138 | statfs/fstatfs | no | filesystem type/size; glibc probes |
| 221 | fadvise64 | no | accept/ignore |
| 285 | fallocate | no | profile preallocation; can be no-op/ENOSYS |
| 306 | syncfs / 162 sync | no | no-op success |

The current VFS has 256 nodes, 64-byte names, no permissions, no timestamps,
no symlinks, no rename and no file locks. A separate persistent FFS2
(`diskfs.rs`, ATA PIO) exists, but it is not the POSIX VFS root and caps a
file at ~4.24 MiB. A real Firefox profile needs the POSIX operations and a
rootfs that can hold the browser; see §10.

### 2.4 Polling, events and IPC

| nr | name | FerrumOS today | Required behavior |
|---:|------|----------------|-------------------|
| 7 | poll | no | pollfd array, timeout, `POLLIN/OUT/ERR/HUP` |
| 23/270/271 | select/pselect6/ppoll | no | fd sets / poll + sigmask |
| 213/291 | epoll_create/epoll_create1 | no | epoll object, `EPOLL_CLOEXEC` |
| 233 | epoll_ctl | no | ADD/DEL/MOD, level trigger first |
| 232/281/441 | epoll_wait/epoll_pwait/epoll_pwait2 | no | timeout, signal mask, level/edge |
| 284/290 | eventfd/eventfd2 | no | 64-bit counter, `EFD_SEMAPHORE/NONBLOCK/CLOEXEC` |
| 283/286/287 | timerfd_create/settime/gettime | no | CLOCK_MONOTONIC/REALTIME, abstime |
| 253–255/294 | inotify_* | no | optional; profile watchers |
| 41 | socket | AF_INET TCP/UDP only | AF_UNIX, AF_INET, AF_INET6, AF_NETLINK |
| 42/49/50/43/288 | connect/bind/listen/accept/accept4 | no bind/listen/accept | server sockets, nonblocking |
| 44/45 | sendto/recvfrom | no | datagrams, addresses |
| 46/47 | sendmsg/recvmsg | no | iovec + control messages; **SCM_RIGHTS** for fd passing |
| 48 | shutdown | no | RD/WR/RDWR |
| 51/52 | getsockname/getpeername | no | |
| 53 | socketpair | no | AF_UNIX stream/dgram; Firefox IPC |
| 54/55 | setsockopt/getsockopt | no | SO_REUSEADDR, SO_ERROR, SO_TYPE, timeouts |
| 299/307 | recvmmsg/sendmmsg | no | batching |
| 275/276 | splice/tee | no | optional; can return ENOSYS |
| 319 | memfd_create | no | anonymous sealable file, used for shm |
| 436 | close_range | no | used by libc/sandbox |

`AF_UNIX` + `socketpair` + `sendmsg`/`recvmsg` with `SCM_RIGHTS` is a hard
requirement for Firefox's multi-process IPC. The current kernel has AF_INET
only (`sys_socket` rejects domain != 2) and no control-message handling. This
is not a small addition: it needs a Unix-socket object, a peer queue, fd
passing with refcounts, and `poll`/`epoll` integration.

### 2.5 Time, identity, system information

| nr | name | FerrumOS today | Required behavior |
|---:|------|----------------|-------------------|
| 228/229 | clock_gettime/clock_getres | no | REALTIME, MONOTONIC, MONOTONIC_RAW, BOOTTIME |
| 230 | clock_nanosleep | no | absolute/relative, EINTR |
| 35 | nanosleep | native sleep | timespec, EINTR |
| 96/201 | gettimeofday/time | RTC string | timeval/time_t |
| 99 | sysinfo | native info | 112-byte `sysinfo` |
| 63 | uname | native uname text | `utsname` 390 bytes; sysname "Linux" for compatibility |
| 100/98 | times/getrusage | no | CPU time, self/children |
| 102/104/107/108 | getuid/getgid/geteuid/getegid | no | return 0 (single-user) |
| 115/116 | getgroups/setgroups | no | return 0 / EPERM |
| 112/109/121 | setsid/setpgid/getpgid | no | process groups |
| 124 | getsid | no | |
| 95 | umask | no | store per process |
| 318 | getrandom | native xorshift `random` | CSPRNG; `GRND_NONBLOCK/INSECURE` |
| 135 | personality | no | accept `PER_LINUX`; `ADDR_NO_RANDOMIZE` |
| 169 | reboot | native shutdown | Linux reboot is privileged; return EPERM for tasks |
| 161/165/166/155 | chroot/mount/umount2/pivot_root | no | ENOSYS/EPERM; no mount namespace |
| 272/308 | unshare/setns | no | ENOSYS/EPERM initially; Firefox sandbox probes |
| 317 | seccomp | no | ENOSYS initially; Firefox sandbox needs it for full operation |
| 321 | bpf | bounded | ARRAY/HASH maps, SOCKET_FILTER verifier+interpreter, PROG_TEST_RUN, UDP SO_ATTACH_BPF |
| 298/101 | perf_event_open/ptrace | no | ENOSYS |
| 425–427 | io_uring_* | no | ENOSYS; Firefox does not require it |
| 434/438/424 | pidfd_open/pidfd_getfd/pidfd_send_signal | no | optional; ENOSYS fallback |

---

## 3. TLS and the FS/GS base

glibc's thread pointer is `%fs:0` on x86_64. The TCB (thread control block)
lives at that address; `fs:0x28` is the stack canary, `fs:0x10` the DTV, and
the static TLS block follows in variant II. Without a correct FS base, glibc
crashes before `main`.

### 3.1 `arch_prctl`

x86_64 Linux supports only:

| code | value | action |
|------|------:|--------|
| `ARCH_SET_GS` | 0x1001 | set user GS base |
| `ARCH_SET_FS` | 0x1002 | set user FS base |
| `ARCH_GET_FS` | 0x1003 | read user FS base into `*addr` |
| `ARCH_GET_GS` | 0x1004 | read user GS base into `*addr` |
| `ARCH_GET_CPUID` | 0x1011 | CPUID faulting state |
| `ARCH_SET_CPUID` | 0x1012 | enable/disable CPUID faulting |
| `ARCH_MAP_VDSO_*` | 0x2001–0x2003 | not for 64-bit; ENOSYS |

`ARCH_SET_FS` writes `IA32_FS_BASE` (MSR `0xC0000100`). The base must be
canonical; glibc's static TLS is usually just below the stack or in a mapped
anonymous block. `ARCH_GET_FS` is used by sanitizers and some runtimes.

`ARCH_SET_GS` is subtle: while the kernel is running, `IA32_GS_BASE` is the
kernel GS base and `IA32_KERNEL_GS_BASE` is the user GS base. A handler that
wants to change the **user** GS base must write `IA32_KERNEL_GS_BASE`, not
`IA32_GS_BASE`; `ARCH_GET_GS` must read it. Get this wrong and `swapgs` on
return gives the user a kernel pointer as GS.

`set_thread_area` (205) is the i386 TLS call. On x86_64 glibc does not use it;
return `-ENOSYS` unless a 32-bit compatibility mode is added (it is not in
scope).

### 3.2 Context switch

`IA32_FS_BASE` is a per-CPU MSR, not part of `fxsave`. The scheduler must
save/restore it per Linux thread, exactly like the FPU state:

```
Task {
    ...
    fs_base: u64,
    gs_base: u64,       // user GS base, stored in KERNEL_GS_BASE in kernel
    ...
}
```

On switch to a Linux task: `wrmsr(FS_BASE, next.fs_base)`; set
`KERNEL_GS_BASE = next.gs_base`; on switch away, read them back. Kernel tasks
must not inherit a stale FS base; reset it to 0 when entering a native task.

`clone(CLONE_SETTLS, ..., tls)` sets the child's FS base from the fifth
argument. `CLONE_CHILD_SETTID` and `CLONE_PARENT_SETTID` write the child TID
to user pointers; `CLONE_CHILD_CLEARTID` clears the pointer and futex-wakes on
exit. glibc's `pthread_create` relies on all of these.

### 3.3 Static vs dynamic TLS

* Static glibc: the executable carries `PT_TLS`; glibc's startup allocates the
  TLS block and calls `arch_prctl(ARCH_SET_FS)` itself. The kernel only needs
  to allow the mapping and the MSR write.
* Dynamic glibc: `ld.so` allocates the TCB/TLS with `mmap`, applies `R_X86_64_
  TLS_*` relocations, and sets FS. The kernel must support the file-backed
  `mmap` and `mprotect` that `ld.so` uses.
* Firefox/libxul has a `PT_TLS` of 0x1678 bytes (measured; `firefox-bin` has
  0x38). Each thread needs its own block; a single global FS base is wrong.

Do not try to emulate TLS with segmentation descriptors; x86_64 FS base is the
architectural mechanism.

---

## 4. Initial process stack and auxiliary vector

### 4.1 Layout

`kernel/src/linux_abi/auxv.rs` implements and host-tests this layout:

```
high addresses
  [ 16 random bytes ]                   AT_RANDOM
  [ platform string "x86_64" ]          AT_PLATFORM
  [ execfn string ]                     AT_EXECFN
  [ auxv pairs, 16 bytes each ]
  [ AT_NULL, 0 ]
  [ envp pointers, NULL ]               envp
  [ argv pointers, NULL ]               argv
  [ argc ]                              <- initial %rsp, 16-byte aligned
low addresses
```

Requirements:

* `%rsp` points at `argc` and is 16-byte aligned (glibc's `_start` aligns
  again, but the ABI value is 16).
* `argv[argc] == NULL` and `envp[envc] == NULL`.
* Every string is NUL-terminated and inside the mapped stack.
* `AT_RANDOM` points to 16 bytes that are unpredictable (CSPRNG, not the
  xorshift `SYS_RANDOM`).
* `AT_EXECFN` points to the path used for `execve`; Firefox reads
  `/proc/self/exe` and `AT_EXECFN`.
* `AT_PLATFORM` is "x86_64" (glibc may use it for hwcaps).
* `AT_NULL` terminates the vector; do not omit it.

### 4.2 Required keys

| key | value | notes |
|----:|-------|-------|
| `AT_PHDR` (3) | load_bias + phdr VA | derive from PT_PHDR or the PT_LOAD covering `e_phoff`; `elf::phdr_addr()` |
| `AT_PHENT` (4) | 56 | `sizeof(Elf64_Phdr)` |
| `AT_PHNUM` (5) | e_phnum | |
| `AT_PAGESZ` (6) | 4096 | |
| `AT_BASE` (7) | interpreter load base, or 0 | `ld.so` base for dynamic; 0 for static |
| `AT_FLAGS` (8) | 0 | optional |
| `AT_ENTRY` (9) | main executable entry | not the interpreter entry |
| `AT_UID/EUID/GID/EGID` (11–14) | 0 | single-user |
| `AT_PLATFORM` (15) | pointer to "x86_64" | |
| `AT_HWCAP` (16) | coherent CPUID subset | FPU/SSE/SSE2/CMOV/TSC/PGE etc. (Linux x86 HWCAP bits; no NX bit) |
| `AT_CLKTCK` (17) | 100 | `sysconf(_SC_CLK_TCK)` |
| `AT_SECURE` (23) | 0 | no setuid |
| `AT_RANDOM` (25) | 16 random bytes | |
| `AT_HWCAP2` (26) | RING3MWAIT/FSGSBASE only | x86 does not put AVX2 in HWCAP2; glibc uses CPUID/XGETBV |
| `AT_RSEQ_FEATURE_SIZE` (27) | 28 | only if `rseq` works; omit/ENOSYS otherwise |
| `AT_RSEQ_ALIGN` (28) | 32 | same |
| `AT_EXECFN` (31) | path string | |
| `AT_MINSIGSTKSZ` (51) | 2048 | x86_64 kernel value; glibc grows it |
| `AT_SYSINFO_EHDR` (33) | vDSO base or 0 | 0 means no vDSO; glibc falls back to syscalls |
| `AT_NULL` (0) | 0 | terminator |

`AT_SYSINFO` (32) is the 32-bit vDSO entry; ignore it on x86_64.

### 4.3 Entry registers

For a static executable, the kernel jumps to `e_entry` with:

```
RSP = initial stack pointer (argc)
RDX = 0                  (rtld_fini; unused by static _start)
RBP = 0
RDI = RSI = RCX = R8 = R9 = R10 = 0 (not required, but clean)
RFLAGS = 0x202 (IF set, reserved bit 1)
```

For a dynamic executable with `PT_INTERP`, jump to the **interpreter's**
entry (`ld.so`), not the main entry. `AT_BASE` is the interpreter base,
`AT_ENTRY` is the main entry, `AT_PHDR` is the main program headers. `ld.so`
then maps libraries and transfers to `AT_ENTRY`.

`execve` must replace the current image in place (same PID), close
`FD_CLOEXEC` descriptors, reset signal dispositions, reset the signal mask,
and build a fresh stack/auxv. `argv[0]` is the program path if the caller
passes an empty argv; Linux allows `argv == NULL` in some cases, but glibc
expects at least `argv[0]`.

### 4.4 `AT_PHDR` derivation

`kernel/src/linux_abi/elf.rs` implements both cases:

* If `PT_PHDR` exists, `AT_PHDR = p_vaddr + load_bias`.
* Otherwise, find the `PT_LOAD` whose file range contains `e_phoff` and
  compute `p_vaddr + (e_phoff - p_offset) + load_bias`.
* If neither works, reject the image (`BadPhdr`); do not invent a pointer.

The host fixture is linked with `FILEHDR PHDRS` so its first `PT_LOAD` starts
at file offset 0 and `AT_PHDR = 0x400040` is mapped. This matters: a binary
whose headers are outside every `PT_LOAD` may still run if it never reads the
auxv (a hand-written `_start` does not), but glibc will crash.

---

## 5. vDSO and vsyscall

### 5.1 Phase 0: no vDSO

Set `AT_SYSINFO_EHDR = 0` and do not map a vDSO. glibc checks the auxv and
uses the `clock_gettime`/`gettimeofday` syscalls. Static glibc works. This is
the recommended first integration: it removes an ELF-DSO parser from the
critical path. Performance suffers (every timestamp is a syscall), but
correctness comes first.

### 5.2 Phase 1: minimal vDSO

A hand-built vDSO must be a valid ELF64 `ET_DYN` shared object with:

* `PT_LOAD` RX at `LINUX_VDSO_BASE` (0x7fff_fffe_0000), page-aligned;
* `.dynsym`/`.dynstr`/`.hash` or `.gnu.hash` and a `LINUX_2.6` version
  definition, because glibc's `dl-vdso` parses it;
* exported functions `__vdso_clock_gettime`, `__vdso_gettimeofday`,
  `__vdso_time`, `__vdso_getcpu`, `__vdso_clock_getres` (the exact set is
  glibc's choice; at least clock_gettime is worth it);
* each function issues `syscall` with the Linux ABI and returns; no libc,
  no stack protector, no TLS assumptions;
* `AT_SYSINFO_EHDR` points at the ELF header;
* mapping is user RX, never writable; use 4 KiB pages.

Do not advertise a vDSO that is not fully valid: glibc will call into it and
crash. A broken vDSO is worse than no vDSO.

### 5.3 vsyscall

The legacy page at `0xffff_ffff_ff60_0000` is in the canonical high half and
is not part of `TASK_SIZE_MAX`. Modern glibc (2.17+) does not require it; it
uses the vDSO or syscalls. Leave it unmapped unless an old binary is a target.
If emulating it, map a user-executable page at that fixed address (PML4[511])
with the three stubs (`gettimeofday`, `time`, `getcpu`), and be aware that this
address is in the kernel half; a mistake here is a privilege boundary bug.

`arch_prctl(ARCH_MAP_VDSO_64)` is not used by 64-bit glibc; return `-ENOSYS`.

---

## 6. Futex and threads

### 6.1 Futex

glibc's pthread locks, condvars and `pthread_join` use futex. The minimum
useful set:

* `FUTEX_WAIT` / `FUTEX_WAIT_PRIVATE`: compare `*uaddr == val`, then sleep;
  timeout is a relative `timespec` (or absolute with `FUTEX_CLOCK_REALTIME`);
  return `-EAGAIN` if the value changed, `-ETIMEDOUT` on timeout, `-EINTR` on
  a signal.
* `FUTEX_WAKE` / `FUTEX_WAKE_PRIVATE`: wake up to `val` waiters.
* `FUTEX_WAIT_BITSET` / `FUTEX_WAKE_BITSET`: glibc uses these for condvars;
  mask matching.
* `FUTEX_REQUEUE` / `FUTEX_CMP_REQUEUE`: condvar broadcast; requeue waiters.
* `FUTEX_WAKE_OP`: atomic wake+op used by some glibc paths.
* PI futexes (`LOCK_PI`, `UNLOCK_PI`, `TRYLOCK_PI`): return `-ENOSYS`
  initially. glibc only uses them for `PTHREAD_PRIO_INHERIT`; Firefox's normal
  mutexes are not PI.

Key the wait queue by `(address_space, uaddr)` and honor the `_PRIVATE` flag
(private futexes are not shared across processes; they can use a per-mm hash).
Because FerrumOS is single-core, a simple hash bucket of blocked tasks is
enough; the hard part is the atomic compare and the wake ordering, not
parallelism. If the waiter is killed or its mm is destroyed, remove it from
the bucket (otherwise a later wake touches freed state).

### 6.2 `clone`

`clone(flags, child_stack, parent_tid, child_tid, tls)`:

* `CLONE_VM` (0x100): share the PML4; refcount the address space.
* `CLONE_FS` (0x200), `CLONE_FILES` (0x400), `CLONE_SIGHAND` (0x800):
  share cwd/root, fd table, signal handlers.
* `CLONE_THREAD` (0x10000): same thread group/TGID; `gettid` differs.
* `CLONE_SETTLS` (0x80000): child FS base = `tls`.
* `CLONE_PARENT_SETTID` (0x100000): write child TID to `parent_tid` in the
  parent's address space.
* `CLONE_CHILD_SETTID` (0x1000000), `CLONE_CHILD_CLEARTID` (0x200000):
  write/clear child TID in the child; clear is followed by a futex wake.
* `CLONE_SYSVSEM` (0x40000): accept.
* `CLONE_VFORK` (0x4000): parent sleeps until child exec/exit; needed by some
  `posix_spawn` paths; can return `-ENOSYS` initially if Firefox uses plain
  `fork`.
* Namespace flags (`CLONE_NEWUSER`, `NEWPID`, `NEWNS`, ...), `CLONE_IO`,
  `CLONE_CLEAR_SIGHAND`, `CLONE_INTO_CGROUP`: return `-EINVAL`/`-EPERM`
  initially; Firefox's sandbox probes `unshare(CLONE_NEWPID)` and handles
  failure (the host run showed `EPERM` and still worked).
* The child stack must be 16-byte aligned at entry; the kernel sets up the
  child's return to userspace at `child_stack` with `%rax = 0` (child) and
  returns the TID in the parent.
* `clone3` has a structure (`CloneArgs`, 88 bytes) and a size argument; a
  modern glibc uses it when available. Returning `-ENOSYS` makes glibc fall
  back to `clone`; this is acceptable initially, but `clone3` is used by
  Firefox's process launch in some configurations, so implement it before
  claiming process support.

### 6.3 `fork` and `execve`

Firefox's multi-process model needs process creation. FerrumOS has `spawn`
(load a new ELF from VFS) but no `fork`, no `execve`, and no per-process
address-space copy. Options:

1. **Deep copy** on `fork`: walk the parent's user page tables, allocate new
   physical pages, copy each mapped page, and clone the fd table. With no page
   refcounts, this is the only safe fork without COW. It is expensive but
   correct for a first demo; Firefox forks a handful of processes, not
   thousands.
2. **COW later**: add page refcounts and write-protect both copies; handle
   write faults. This is a larger MM change.
3. `execve` replaces the image: load the new ELF (and interpreter), build a
   new stack/auxv, close CLOEXEC fds, reset signals, switch PML4, keep PID.
   `PT_INTERP` means jumping to `ld.so`, not the main entry.

`vfork` and `posix_spawn` can be deferred if the browser's spawn path uses
plain fork; verify with the target build rather than assuming.

### 6.4 Signals

Linux signals are not a syscall-only feature. The minimum for glibc:

* `rt_sigaction`: 32-byte kernel structure (`handler, flags, restorer, mask`),
  `sigsetsize == 8`. Enforce uncatchable `SIGKILL`/`SIGSTOP`.
* `rt_sigprocmask`: `SIG_BLOCK/UNBLOCK/SETMASK`, 8-byte mask.
* `rt_sigreturn`: restore the `ucontext` from the signal frame.
* `sigaltstack`: 24-byte `stack_t`; `SS_DISABLE`, `MINSIGSTKSZ`.
* `SA_RESTORER` (0x04000000): glibc supplies a restorer trampoline in
  `sa_restorer`; the kernel must place it in the frame and return through it.
  Without this, glibc's `rt_sigreturn` never runs and the process dies.
* `SA_SIGINFO`: pass `siginfo_t` (128 bytes) and `ucontext_t` (968 bytes).
* `SA_ONSTACK`, `SA_NODEFER`, `SA_RESETHAND`, `SA_RESTART`.
* x86_64 `ucontext_t` offsets used by the host code:
  `uc_mcontext` at 40, `uc_sigmask` at 296, `gregs` at 40+40; FPU state
  follows. The signal frame budget is at least 4 KiB + xsave; allocate a
  guard page and fail delivery cleanly if the stack is too small.
* `tgkill`/`tkill`/`kill` and `SIGCHLD` on child exit; `SIGPIPE` on a pipe
  with no readers; `SIGSEGV`/`SIGBUS` from user faults (the existing IDT
  prints `[user fault]` and kills; Linux delivery must instead build a frame
  and invoke the handler, or terminate with the right signal).
* `signalfd` for event loops: read `signalfd_siginfo` records.
* Thread-directed signals and `rt_tgsigqueueinfo`; blocked/pending masks per
  thread; `sigsuspend`/`rt_sigtimedwait`.

A first integration can deliver only fatal signals and `SIGCHLD` (killing the
task with the right exit status), but glibc's `pthread_cancel`, `sigwait`, and
Firefox's crash handling will not be correct until full frame delivery exists.

---

## 7. File descriptors

The current `Task` has `fds: [Fd; 8]`, with `kind`, `pipe`, `node`, `offset`
and no refcounts. Linux needs a process-wide table:

| field | meaning |
|-------|---------|
| `used` | slot allocated |
| `kind` | console, file, dir, pipe read/write, socket, epoll, eventfd, timerfd, signalfd, inotify, memfd |
| `fd_flags` | `FD_CLOEXEC` |
| `object` | index/id of a refcounted open-file description |
| `offset` | shared by `dup`ed descriptors (or stored in the object) |

Rules:

* lowest-free allocation;
* `dup` shares the description (offset, status flags) but has its own
  `FD_CLOEXEC`;
* `dup2` replaces `newfd` atomically, closing the old entry;
* `dup3(old, old, ...)` is `EINVAL`;
* `close` of an unused fd is `EBADF` (except special native cases);
* `execve` closes `FD_CLOEXEC` descriptors *after* a successful load;
* `fcntl(F_DUPFD/F_DUPFD_CLOEXEC/F_GETFD/F_SETFD/F_GETFL/F_SETFL)` and file
  locks (`F_SETLK/F_SETLKW/F_GETLK`) for NSS/SQLite;
* `close_range` (436) for libc/sandbox;
* `pipe2` must install both ends and honor `O_CLOEXEC`/`O_NONBLOCK`;
* `epoll` interest lists hold object references; closing an fd removes it;
* `eventfd`/`timerfd`/`signalfd`/`inotify` are objects with their own wait
  queues and `poll` methods;
* `socketpair(AF_UNIX, SOCK_STREAM)` is the Firefox IPC primitive;
* `memfd_create` is an anonymous file with seals, used for shared memory.

`kernel/src/linux_abi/fd.rs` implements a tested 256-slot model. The real
table should be at least `RLIMIT_NOFILE` (1024) and ideally growable; 8 slots
are not close to enough (libxul opens dozens of files and glibc opens NSS
modules, fonts, locale archives and profile files).

---

## 8. `/proc`, `/sys`, `/dev`

FerrumOS's VFS has no symlinks, no permissions, no device nodes and no
synthetic files. The Linux layer should intercept paths by component and
synthesize them. The minimum is in `kernel/src/linux_abi/proc.rs`:

* `/proc/self/{cmdline,environ,exe,auxv,maps,smaps,stat,status,statm,limits,
  mountinfo,mounts,fd,fd/N,task,ns/...}`
* `/proc/{meminfo,cpuinfo,version,uptime,loadavg,filesystems,mounts}`
* `/proc/sys/kernel/{osrelease,ostype,pid_max,random/boot_id}`
* `/proc/sys/vm/{overcommit_memory,max_map_count}`

Content requirements:

* `/proc/self/maps`: one line per mapping, `start-end perms offset dev inode
  path`; Firefox, crash reporters and sanitizers parse it. Generate from the
  page tables, not from a static string.
* `/proc/self/stat`: Linux field order; field 2 is the comm in parentheses
  (escape `)` and spaces); fields include state, ppid, pgrp, session, tty,
  tpgid, flags, minflt, cminflt, majflt, utime, stime, cutime, cstime,
  priority, nice, num_threads, itrealvalue, starttime, vsize, rss, rsslim,
  startcode, endcode, startstack, kstkesp, kstkeip, signal, blocked,
  sigignore, sigcatch, wchan, nswap, cnswap, exit_signal, processor, rtprio.
  Many fields can be 0, but the field count/order must be right.
* `/proc/self/status`: Name, State, Tgid, Pid, PPid, Threads, Uid, Gid,
  SigQ, SigPnd, ShdPnd, SigBlk, SigIgn, SigCgt, Cap*, VmPeak, VmSize,
  VmLck, VmPin, VmHWM, VmRSS, RssAnon, RssFile, RssShmem, VmData, VmStk,
  VmExe, VmLib, VmPTE, VmSwap, etc. Firefox reads several of these.
* `/proc/self/auxv`: binary `(u64 key, u64 value)` pairs, exactly the auxv
  given at exec.
* `/proc/meminfo`: MemTotal/MemFree/MemAvailable/Buffers/Cached/SwapTotal/
  SwapFree/Shmem/Slab/SReclaimable/SUnreclaim/KernelStack/PageTables/...
  Values from `pmm::stats()`; swap 0.
* `/proc/cpuinfo`: one `processor` block per logical CPU (FerrumOS reports
  one online BSP), `vendor_id`, `model name`, `cpu MHz`, `flags`.
* `/proc/sys/vm/overcommit_memory`: "0" or "1"; glibc/Firefox reads it.
* `/proc/sys/kernel/random/boot_id`: a stable UUID per boot.
* `/proc/self/fd/N`: a symlink target; the VFS has no symlinks, so special-case
  `readlink` and `stat`.

`/sys` minimum:

* `/sys/devices/system/cpu/{online,present,possible}` and
  `cpu0/topology/{core_id,physical_package_id}`;
* `/sys/class/net/*` (the e1000 interface);
* `/sys/class/drm`, `/sys/class/input`, `/sys/class/sound`;
* `/sys/bus/pci/devices`.

All read-only. `/sys` writes should return `-EROFS`.

`/dev`:

| path | major:minor | implementation |
|------|-------------|----------------|
| `/dev/null` | 1:3 | read EOF, write discard |
| `/dev/zero` | 1:5 | read zeros, write discard |
| `/dev/full` | 1:7 | read zeros, write ENOSPC |
| `/dev/random`, `/dev/urandom` | 1:8, 1:9 | CSPRNG; urandom must not block |
| `/dev/tty`, `/dev/console` | 5:0, 5:1 | console |
| `/dev/ptmx` | 5:2 | pty master; needed by terminal apps and some sandboxes |
| `/dev/shm` | directory | shared memory (memfd/tmpfs) |
| `/dev/pts` | directory | pty slaves |
| `/dev/dri` | directory | only if a DRM driver exists; otherwise absent |
| `/dev/input` | directory | evdev nodes if input is exposed |
| `/dev/snd` | directory | audio, optional |
| `/dev/net/tun` | 10:200 | only if TUN is implemented |

`ioctl` on a tty needs at least `TCGETS`/`TCSETS`/`TIOCGWINSZ`; GTK/Firefox
may query terminal size. `/dev/urandom` is used by NSS; if `getrandom` is
implemented, NSS prefers it, but the device node should exist.

---

## 9. Memory management changes

The existing native user window is:

| range | use |
|-------|-----|
| `USER_BASE = 1 TiB` | image at +4 MiB |
| +4 MiB..+16 MiB | image |
| +16 MiB - 64 KiB..+16 MiB | stack |
| +24 MiB..+64 MiB | anonymous mmap |
| `USER_LIMIT = +64 MiB` | hard limit |

This is not a Linux layout and cannot host `ld.so`/libxul:

* `mmap` ignores the requested address, so `ld.so` cannot place libraries;
* no file-backed mappings, so shared libraries cannot be mapped;
* no `mprotect`, so RELRO and W^X transitions fail;
* no `munmap` outside the 24–64 MiB window;
* `brk` is capped at ~15.9 MiB;
* `copy_to_user`/`read_user` reject any pointer outside
  `USER_BASE..USER_LIMIT`, so they cannot be reused for 0x400000 or the high
  stack.

The Linux task needs:

* a per-task `UserVm` descriptor with image base/limit, stack, mmap, vDSO,
  brk and cwd;
* generalized `copy_to_user`/`read_user` that accept the task's user range and
  check U/S bits; for Linux tasks this is the lower canonical half, not the
  native 1 TiB window;
* page-table operations that can split/merge 4 KiB mappings and track
  permissions; the existing `map_page` refuses to split huge entries;
* file-backed mappings: either a page cache or a read-into-anonymous fallback
  for the loader; `ld.so` maps each library segment, then `mprotect`s it;
* demand paging or eager mapping of the whole image; eager is acceptable for
  a first milestone but Firefox's 181 MiB libxul plus heap will need enough
  RAM (the PMM cap is 8 or 16 GiB depending on the chosen bitmap/PDS
  variant; a machine with 1 GiB of physical RAM is enough for a browser only
  if mappings are lazy, so physical RAM on the target must be sufficient).

The concrete low-address plan is in [LOW_ADDRESS_LOADER.md](LOW_ADDRESS_LOADER.md).

---

## 10. Root filesystem, glibc and the dynamic loader

A native Linux program cannot run without a Linux root filesystem. The
minimum:

```
/lib64/ld-linux-x86-64.so.2        glibc dynamic loader
/lib/x86_64-linux-gnu/libc.so.6
/lib/x86_64-linux-gnu/libm.so.6
/lib/x86_64-linux-gnu/libpthread.so.0
/lib/x86_64-linux-gnu/libdl.so.2
/lib/x86_64-linux-gnu/librt.so.1
/lib/x86_64-linux-gnu/libresolv.so.2
/lib/x86_64-linux-gnu/libnss_files.so.2
/lib/x86_64-linux-gnu/libnss_dns.so.2
/lib/x86_64-linux-gnu/libnss_compat.so.2
/usr/lib/x86_64-linux-gnu/libstdc++.so.6
/usr/lib/x86_64-linux-gnu/libgcc_s.so.1
/etc/ld.so.cache                    optional if LD_LIBRARY_PATH is set
/etc/passwd /etc/group
/etc/nsswitch.conf
/etc/hosts /etc/resolv.conf
/etc/ssl/certs/ca-certificates.crt
/usr/share/fonts/...                DejaVu/Liberation/Noto
/usr/share/fonts/.../fonts.conf     via /etc/fonts/fonts.conf
/usr/lib/locale/locale-archive      or C.UTF-8 only
/usr/share/zoneinfo
```

Measured Firefox 160.0.1 tarball (see `compat/artifacts/firefox-deps.json`):

* bundle 331 MiB; `libxul.so` 181 MiB with a 181.6 MiB PT_LOAD span;
* `firefox-bin` is PIE, `PT_INTERP = /lib64/ld-linux-x86-64.so.2`, four
  PT_LOADs, `GNU_STACK RW`;
* `libxul.so` has 49 direct `DT_NEEDED` entries and a 90-library `ldd`
  closure on Ubuntu 24.04; the system closure alone is 47.5 MiB;
* required symbol versions: `GLIBC_2.17` max, `GLIBCXX_3.4.19`,
  `CXXABI_1.3.7`; a glibc/libstdc++ at least that new is required.

The current FerrumOS root is an initrd compiled into the kernel. The data
disk is a 384 MiB FFS2 partition (`build/ffs2.img`; 4 KiB blocks, `u64`
sizes, extents, COW metadata, >256 MiB files, snapshots, DAC permissions and
symlinks/hard links) behind ATA/AHCI/NVMe/virtio-blk, with FAT32 for the ESP
and memfs for the initrd/heap (`kernel/src/ffs2.rs`, `ffs2_rw/`,
`mount.rs`, `diskfs.rs`). It is still not a POSIX-complete root or a journaled
filesystem. A 331 MiB browser bundle plus a glibc/GTK/font/cert rootfs would
fit the 384 MiB partition only with little headroom, and the Firefox blockers
remain the display/sandbox stack. Before Firefox, the project needs one of:

1. a larger disk image and a filesystem that can hold 181 MiB shared objects
   (ext4/FAT/FFS2 with extents or larger indirection), integrated as the
   VFS root;
2. a separate ramdisk loaded by the loader (the boot ABI currently has no
   initrd pointer; the initrd is embedded);
3. a much smaller custom rootfs (musl + minimal libs) — but Firefox is not
   supported on musl in the way glibc is, and GTK/NSS still pull a large
   dependency set.

The 64 MiB user window is also far too small: libxul alone is 181 MiB of
virtual span. Firefox must be loaded as PIE at a high address with file-backed
shared libraries.

### 10.1 Static glibc vs dynamic glibc

**Static glibc** (`gcc -static`) is the smallest useful milestone:

* no `PT_INTERP`, no `ld.so`, no shared library mapping;
* still needs `arch_prctl(ARCH_SET_FS)`, `set_tid_address`,
  `set_robust_list`, `rseq` (ENOSYS is handled), `brk`, `mmap`, `mprotect`
  (for RELRO/ifunc), `openat`, `read`, `write`, `fstat`, `exit_group`,
  `uname`, `getrandom`, `clock_gettime`, `rt_sigaction/procmask`;
* static glibc's NSS is limited (`libnss_files` can be linked in, but
  `getaddrinfo`/DNS may not work the same way); for a hello-world/thread test
  this is fine.

A static glibc binary is ~800 KiB–2 MiB and can fit a small rootfs. It proves
TLS, syscall entry, stack/auxv, `brk`, `mmap`, `mprotect`, signals and
futexes before the dynamic loader is attempted.

**Dynamic glibc/Firefox** additionally needs:

* file-backed `mmap` of `ld.so` and every `.so`;
* `mprotect` to apply segment permissions and RELRO;
* `openat`/`fstat`/`pread64`/`read`/`close` on each library;
* `AT_BASE`/`AT_PHDR`/`AT_ENTRY`;
* `R_X86_64_*` relocations and TLS relocations (done by `ld.so`, not the
  kernel, but the mappings must be correct);
* `dlopen`/`dlsym` for NSS, GTK modules, gdk-pixbuf loaders, Pango modules,
  GIO modules, and Firefox's own libraries;
* `ld.so.cache` or `LD_LIBRARY_PATH`;
* `getcwd`, `readlink`, `stat`, `access`, `fcntl`, `futex`, `set_robust_list`,
  `rseq`;
* `madvise`, `mremap`, `munmap`.

Firefox is a PIE (`ET_DYN`) with a non-zero entry; the kernel must choose a
load bias (ASLR or fixed), map all PT_LOADs, set `AT_PHDR`/`AT_ENTRY`, and
jump to `ld.so`. The kernel's existing `elf::load` rejects `ET_DYN`, requires
`p_vaddr >= USER_BASE + 0x1000`, and has a 16 MiB image cap; it cannot load
Firefox.

---

## 11. GTK, X11/Wayland, fonts, D-Bus

Firefox's UI is GTK3. `libxul.so` directly needs:

```
libgtk-3.so.0 libgdk-3.so.0 libpangocairo-1.0.so.0 libpango-1.0.so.0
libatk-1.0.so.0 libcairo-gobject.so.2 libcairo.so.2
libgdk_pixbuf-2.0.so.0 libgio-2.0.so.0 libgobject-2.0.so.0
libglib-2.0.so.0 libdbus-1.so.3 libX11.so.6 libXcomposite.so.1
libXdamage.so.1 libXext.so.6 libXfixes.so.3 libXrandr.so.2
libXrender.so.1 libxcb-shm.so.0 libX11-xcb.so.1 libXcursor.so.1
libXi.so.6 libxcb.so.1 libasound.so.2 libfreetype.so.6
libfontconfig.so.1
```

plus Wayland (`libwayland-client/cursor/egl`), `libxkbcommon`, `libepoxy`,
`libharfbuzz`, `libpixman`, `libpng`, `libjpeg`, `libbrotli`, `libexpat`,
`libffi`, `libpcre2`, `libsystemd`, `libselinux`, `libgcrypt`, etc.

Implications:

* **Display server**: FerrumOS has a framebuffer and PS/2 input, but no X11
  server and no Wayland compositor. GTK's `gtk_init` fails without one.
  Options are (a) port a small X server (Xvfb/kdrive/Xfbdev) as a ring-3
  FerrumOS program, (b) implement a minimal Wayland compositor + shell, or
  (c) run Firefox headless as an intermediate milestone (no UI). A remote X
  server over the network is not native and is not the goal.
* **Shared memory**: X11 MIT-SHM/XCB and Wayland `wl_shm` use `memfd_create`/
  `shm_open`, `ftruncate`, `mmap`, `SCM_RIGHTS`. FerrumOS has none of those.
* **Fonts**: fontconfig scans `/usr/share/fonts`, reads `fonts.conf`, writes
  a cache under `~/.cache/fontconfig`; provide font files, a writable `HOME`
  or a prebuilt cache, and `FONTCONFIG_FILE`.
* **D-Bus**: GTK/GIO use D-Bus for settings, portals, accessibility and
  notifications. A session bus needs AF_UNIX + SCM_RIGHTS. Firefox can start
  with a broken/unset `DBUS_SESSION_BUS_ADDRESS` in many configurations, but
  desktop integration, file pickers, notifications and some accessibility
  paths degrade. The honest target needs a bus or a documented reduced-mode
  environment.
* **GPU/DRM**: no DRM/PCI GPU driver and no EGL/GL in FerrumOS. Use software
  rendering (`GSK_RENDERER=cairo`, `LIBGL_ALWAYS_SOFTWARE=1`,
  `MOZ_WEBRENDER=0`/software WebRender) and expect CPU cost. llvmpipe is not
  a shortcut: it needs LLVM, JIT, `mmap`/`mprotect` and likely threads.
* **Audio**: `libasound` may be dlopened; set a null backend or omit
  `/dev/snd`. Not a startup blocker.
* **Accessibility**: `libatk-bridge`/atspi talk to a D-Bus accessibility bus;
  can be disabled with `NO_AT_BRIDGE=1` for a first demo.
* **Printing**: CUPS is dlopened; not a startup blocker.
* **Certificates**: NSS uses its own DB and built-in roots; the profile must
  be writable. `cert9.db`/`key4.db` are SQLite files; SQLite needs `fcntl`
  locks, `fsync`, `ftruncate`, `mmap` and a writable directory.
* **Locale/timezone**: set `LANG=C.UTF-8`, provide locale archive or accept
  fallback; `/usr/share/zoneinfo` for local time.
* **Profile**: `$HOME/.mozilla/firefox/...` needs `mkdir`, `rename`, `unlink`,
  `fsync`, file locks, `stat`, `getdents64`, `symlink` (profile lock), and
  enough space. The current VFS has no rename, no symlink, no file locks, and
  `write_file` is capped at 4 KiB per syscall.

---

## 12. Integration sequence (suggested)

This is the order that minimizes dead ends:

1. ~~**Low-memory prerequisite**~~: **done by the lead during this run** —
   8 GiB PMM bitmap (256 KiB), 8 GiB identity map (`PDS: [PageTable; 8]`),
   4..16 MiB reserved. `__bss_end=0x312000`, `__stack_top=0x392000`, 440 KiB
   spare. Keep the checker green and consider a linker assert.
2. **Linux task kind** (next): `Task.abi = Native | Linux`, per-task user VM
   descriptor, Linux PML4 builder, `copy_to_user` generalization, teardown.
   `mod linux_abi;` is already in `main.rs`; only the module compiles, no
   Linux task path yet.
3. **`syscall` entry**: EFER.SCE, STAR/LSTAR/FMASK, `swapgs`, per-task kernel
   stack, FS base save/restore, dispatcher wiring. Keep `int 0x80` native.
4. **Static no-libc fixture**: map 0x400000, stack/auxv, `write`/`exit_group`,
   no vDSO, no TLS. Gate: fixture prints and exits 0 on FerrumOS.
5. **Static glibc hello**: `arch_prctl`, `brk`, `mmap`, `mprotect`,
   `set_tid_address`, `set_robust_list`, `rseq` ENOSYS, `getrandom`,
   `clock_gettime`, `rt_sig*` fatal-only. Gate: static hello exits 0.
6. **Static pthreads**: `clone`, futex, TLS, signal frames, robust list. Gate:
   4 threads increment a shared counter and join.
7. **Dynamic loader**: file-backed mmap, `ld.so`, shared libc, `AT_BASE`,
   `dlopen`; gate: dynamic hello and `dlopen(libm.so)`.
8. **Filesystem/profile**: writable `/tmp`/`$HOME`, rename, symlink, fcntl
   locks, getdents, statx, fsync, memfd/shm. Gate: create a SQLite DB and a
   fake profile.
9. **IPC/event loop**: AF_UNIX, socketpair, SCM_RIGHTS, epoll, eventfd,
   timerfd, signalfd, pipe2. Gate: a libevent/GLib main-loop test.
10. **Display**: X11 server or Wayland compositor, libX11/libxcb, software
    Cairo; gate: `xeyes` or a GTK3 hello window on the FerrumOS framebuffer.
11. **GTK3/Firefox headless**: GTK init without display (headless backend),
    NSS, profile, `--headless --screenshot about:blank`; gate: PNG written.
12. **Firefox windowed**: X11/Wayland, fonts, D-Bus, no GPU/audio/sandbox
    first; gate: local HTML page rendered. Then enable sandbox, GPU, audio,
    multiprocess one at a time.
13. **Zen**: same Gecko runtime and dependency closure; expect a Firefox
    fork's branding/update channels and a slightly different launcher.

None of steps 4–13 exists today. Steps 1–3 are the lead's integration; the
new files here are the tested contract for them.

---

## 13. Testing the foundation

```sh
compat/run-all.sh
```

Expected evidence:

* `compat/artifacts/hosttest.log`: 28/28 tests pass, 379 syscall numbers
  checked against Linux 6.13, 137 specs, fixture at 0x400000 validated, and
  the real Firefox `firefox-bin`/`libxul.so` accepted by the validator.
* `compat/artifacts/no-std-check.log`: the module compiles for
  `x86_64-unknown-none`.
* `compat/artifacts/fixture-build.log`: the static fixture runs on the host
  Linux kernel and exits 0 (host validity only).
* `compat/artifacts/kernel-layout.json`: the lead applied the 8 GiB bitmap +
  8 GiB PDS + 4..16 MiB reservation; the current kernel has
  `__bss_end=0x312000`, `__stack_top=0x392000`, fits below 4 MiB with 440 KiB
  spare, and reports `physical_hole_4_16m_reserved_in_pmm: true`.
* `compat/artifacts/firefox-deps.json`: real Firefox 160.0.1 ELF spans,
  NEEDED lists, 90-library closure.

The tests are intentionally host-only. Running the fixture under QEMU or a VM
would not prove the FerrumOS Linux ABI and is forbidden by the task; the
kernel-side proof must be a booted FerrumOS with the lead's integration.
