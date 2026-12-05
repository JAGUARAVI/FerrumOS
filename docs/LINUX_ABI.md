# Linux x86_64 ABI

FerrumOS executes Linux ELF64 binaries as ordinary ring-3 tasks on its own kernel. There is no Linux
kernel, VM, or CPU emulator in the guest: QEMU TCG runs the FerrumOS kernel, and the "Linux process"
is a FerrumOS task with `Task.abi == ABI_LINUX` and a private x86_64 address space.
`make test-linux` boots the BIOS image and runs the real static/dynamic glibc probes plus the in-tree
`ld-linux-x86-64.so.2`; `make test-threads` runs glibc pthreads.

The live implementation is `kernel/src/linux.rs` (dispatch, address spaces, signals, IPC plumbing)
with helpers in `fdtable.rs`, `sysv_ipc.rs`, `mqueue.rs`, `unix_socket.rs`, `pty.rs`, `procfs.rs`,
`sysfs.rs`, `devfs.rs`, `evdev.rs`, `io_uring.rs`, `inotify.rs`, `pidfd.rs`, `memfd.rs`, `cred.rs`
and `net.rs`. `kernel/src/linux_abi/` holds pure, host-testable wire-format models (`numbers`,
`errno`, `abi`, `dispatcher`, `elf`, `auxv`, `layout`, `signal`, `fd`, `proc`, `caps`, `keys`,
`admin`, `namespace`); only `elf` validation is called by the live loader. Status vocabulary:
**Implemented** (code plus a test gate), **Bounded** (works within stated limits), **Partial** (some
paths missing), **Design only**, **Not implemented**. Overall the Linux ABI is **Partial**: a broad,
tested subset with the explicit gaps in §13, not Linux parity.

Evidence: `kernel/src/linux.rs:26106` (`linux_syscall_dispatch`),
`kernel/src/linux_abi/mod.rs`, `tests/linux/abi_test.py`, `tests/linux/threads_test.py`.

## 1. Entry path and ABI conventions

A Linux task enters the kernel only through the `syscall` instruction. `STAR` is programmed for
kernel CS `0x08` / SS `0x10` and user CS `0x23` / SS `0x1b` (SYSRET adds 16/8), `LSTAR` points at
`linux_syscall_entry`, `EFER.SCE` is enabled, and `FMASK` clears TF, IF, DF and AC on entry.
`linux_syscall_entry` (`kernel/src/linux.rs:344`) then:

1. disables interrupts, executes `swapgs`, and clears AC when CR4.SMAP is active (CPUID-gated);
2. saves the user `rsp`, switches to the task's TSS `rsp0` kernel stack and builds a 144-byte
   `NativeRegs` frame (`nr, rdi, rsi, rdx, r10, r8, r9, user_rsp, user_rip, rflags` plus
   `rbx, rbp, r12..r15, rcx, r11`); Linux uses the first 128 bytes as `LinuxRegs`;
3. dispatches through `dispatch_native_frame` when `CURRENT_ABI == 0` and
   `linux_syscall_dispatch` otherwise;
4. restores the general registers, `rsp`, `rcx`/`r11`, executes `swapgs` and returns with
   `sysretq`.

Both dispatch functions re-check `Task.abi`: a native task that reaches the Linux table gets
`-ENOSYS`, and a Linux task cannot call the native table (including through `int 0x80`, which has
its own `isr128` entry). `tests/security/security_test.py` observes both directions.

Conventions:

* Return value is a signed result in `rax`; errors are negative Linux errno values
  (`-1`..`-133`). An unknown syscall number (`_ =>`) returns `-ENOSYS`. Every number in
  `kernel/src/linux_abi/numbers.rs` has a name and arity, and the matrix generator checks that
  the table stays sorted.
* The seccomp strict-mode check and the ptrace syscall-entry/exit stops run in the dispatch
  prologue/epilogue, before and after the `match`. A ptrace tracer can rewrite the syscall
  number, the arguments and the return value.
* `deliver_pending` runs at syscall return unless the call is `rt_sigreturn`; deferred PTY
  hangups are drained after the syscall (`drain_pty_events`).
* User pointers are validated by walking the caller's page tables, not by faulting: a kernel
  address or an unmapped page is `-EFAULT`, and the kernel stays alive. The security probe proves a Linux
  task's `pread64` from a kernel address is `-EFAULT` and that supervisor huge pages are not
  reachable.
* Bounded user-path buffer: `LINUX_PATH_MAX = 512` applies to paths only. `execve` reads at
  most 64 argv and 64 envp entries; each string may be up to 128 KiB
  (`LINUX_ARG_STRING_MAX`, Linux `MAX_ARG_STRLEN`) and the combined argv+envp budget is
  1 MiB (`LINUX_ARG_TOTAL_MAX`). Allocations are fallible, and an overlong string or exhausted
  budget returns `E2BIG`; a longer pointer array is still silently truncated at 64. This bound
  is what lets Firefox's `MOZ_DEFAULT_PREFS` environment value arrive intact rather than being
  rejected by the old 512-byte path cap. `readv`/`writev` accept up to 16 iovecs in M1 (Linux
  `IOV_MAX` 1024 is a documented gap); `sendmsg`/`recvmsg` cap at 64. One `read`/`write` is capped at `0x7fff_f000` bytes.
* Linux tasks have **no vDSO**: `AT_SYSINFO_EHDR` is 0, so `clock_gettime`, `gettimeofday` and
  `time` are real syscalls. (Native tasks have a separate read-only vDSO; the native ABI is
  described in `SYSCALL_ABI.md`.)
* There is no KPTI. SMEP and SMAP are enabled when the CPU supports them, and NX is applied by
  the page-table builder. Kernel text/rodata/data pages are never marked user-accessible.
* Blocking waits are bounded: ordinary I/O blocks for up to 60 s, and `poll`/`epoll`/`wait` for
  up to 600,000 ms on the monotonic clock (10 minutes). A wait that hits the bound returns
  `EINTR`/`EAGAIN`, not an indefinite sleep.

Evidence: `kernel/src/linux.rs:268-430`, `kernel/src/entry.s`,
`kernel/src/syscall.rs:377`, `tests/security/security_test.py`, `tests/linux/abi_test.py`
(`brk-probe`, `k01`).

## 2. Address spaces, ELF loading and memory syscalls

Each Linux thread group owns a private PML4 built from scratch. The low `4..16 MiB` window is user
space for ET_EXEC images loaded at `0x400000`. `0..4 MiB` and `16 MiB..1 GiB` are a 2 MiB
supervisor identity map, with the kernel image and boot stack split into 4 KiB RX/R+NX/RW+NX
pages; `1..64 GiB` is mapped with 1 GiB supervisor pages; `PML4[256]` shares the kernel-stack
entry and `PML4[384..394]` the driver MMIO windows. `PML4[255]` maps a 2 MiB user stack whose top
is `0x7fff_ffff_f000`, and non-fixed `mmap` allocations come from a high arena
`0x4000_0000_0000..0x7f00_0000_0000` that grows downward. `MAP_FIXED` is accepted only when the
whole range lies in the low window or the high arena, because glibc's `ld.so` reserves a high
range and then remaps pieces of it. Switching CR3 flushes global TLB entries (the scheduler
toggles `CR4.PGE`), otherwise the kernel identity map would shadow user pages. Demand paging, the
page cache, frame accounting and COW internals are documented in `MEMORY.md`; this section lists
only the ABI surface.

The ELF loader accepts ET_EXEC, ET_DYN (PIE) and `PT_INTERP`. An ET_EXEC main image is still fixed
inside the `4..16 MiB` window. A PIE main image whose relative extent fits below the interpreter
guard keeps the historical `0x400000` bias; a larger PIE (the policy accepts a 1 GiB relative span; exec file reads are capped at 128 MiB) is based at
`HIGH_START = 0x4000_0000_0000`, the bottom of the high arena, with per-exec ASLR in its first
GiB. Its initial `brk` starts after the BSS and is capped 256 MiB higher, while the downward
`mmap` cursor remains near `HIGH_END`; the two regions cannot meet under the bounded image/heap.
This is what lets a host-PIE GCC `cc1`/`cc1plus` (30-40 MiB) run without widening the low window.
Small PIE images keep the old layout, and the in-tree interpreter is mapped at
`LD_BASE = 0xE00000` (14 MiB); the small-PIE `brk` cap is one page below the selected interpreter
base (`0xDFF000` without ASLR), so a PIE heap cannot overwrite `ld.so`. Dynamic programs use
`/disk/lib64/ld-linux-x86-64.so.2` with libraries in `/disk/lib`, `/disk/lib64` and
`/disk/usr/lib/x86_64-linux-gnu`. The shell exposes `linux` (static or in-tree dynamic) and
`linux-dyn` (explicit `ld.so`).

Per-mapping limits in `sys_mmap_inner` (`kernel/src/linux.rs:3191`):

| `prot` / kind | Per-map limit |
| --- | --- |
| `PROT_NONE` reservation | 64 GiB |
| anonymous (`MAP_PRIVATE`/`MAP_SHARED`) | 16 GiB |
| file-backed | 256 MiB |

The initial stack is built by `build_stack` (`kernel/src/linux.rs:838`): `argc`, `argv[]`, NULL,
`envp[]`, NULL, then an auxv ending in `AT_NULL`, with `%rsp` 16-byte aligned and strings above the
pointer arrays. The live vector is 22 pairs: `AT_PHDR`, `AT_PHENT`, `AT_PHNUM`, `AT_PAGESZ=4096`,
`AT_BASE`, `AT_ENTRY`, `AT_UID/EUID/GID/EGID`, `AT_HWCAP`, `AT_HWCAP2`, `AT_PLATFORM="x86_64"`,
`AT_SECURE`, `AT_SYSINFO_EHDR=0`, `AT_MINSIGSTKSZ=0`, `AT_RSEQ_FEATURE_SIZE=0`, `AT_RSEQ_ALIGN=0`,
`AT_CLKTCK=100`, `AT_RANDOM` (16 bytes from the kernel CSPRNG), `AT_EXECFN`, `AT_NULL`. Notably:
`AT_UID/EUID/GID/EGID` are the real/effective ids after the set-ID transition and `AT_SECURE=1`
only when S_ISUID/S_ISGID actually changed ids (see §8); `AT_HWCAP`/`AT_HWCAP2` are 0. `AT_PHDR`
points at the mapped program headers (either `PT_PHDR` or a synthesized copy), and `AT_BASE` is 0
for static images.

`execve`/`execveat` accept a `#!` script with an optional single argument, read the image through
the VFS, build the complete new address space first, and switch to it only on success; a failed exec
leaves the caller runnable. An absolute exec path is first tried with a `/disk` prefix, so a staged
Linux tree can supply `/disk/bin/sh` (and other Linux programs) without replacing the initrd's
native `/bin/sh`; the same `/disk` preference is used for a `#!` interpreter. On success caught
signal handlers reset to `SIG_DFL` (`SIG_IGN`
survives), the pending siginfo queue is cleared, the robust-futex list and rseq registration are
cleared, `%rdi/%rsi` become 0, and `FD_CLOEXEC` descriptors close. `exit` ends one thread and
`exit_group` the whole group; the PML4 is freed when the last thread's reference drops.

Memory-related syscalls are live: `mmap`, `munmap`, `mprotect`, `brk`, `mremap` (`MAYMOVE`/`FIXED`/`DONTUNMAP`),
`mincore`, `mlock`, `mlock2`, `mlockall`, `munlock`, `munlockall`, `madvise`,
`msync`, `remap_file_pages`, `process_madvise`, `process_mrelease`, `readahead` and `cachestat`.
`mlock`/`mlock2`/`mlockall` are modeled (accounting/no-op); there is no pinning guarantee. `madvise`
covers NORMAL/RANDOM/SEQUENTIAL/WILLNEED/DONTNEED/FREE/REMOVE, DONTFORK/DOFORK,
WIPEONFORK/KEEPONFORK, POPULATE_READ/POPULATE_WRITE, COLD/PAGEOUT and related hints, with
no `MADV_HUGEPAGE`/`MADV_COLLAPSE`. `MADV_DONTFORK` sets `VM_DONTCOPY` and
`MADV_WIPEONFORK` sets `VM_WIPEONFORK`; `do_fork` applies both to the cloned child VMA table
(`clone_fork_flags`), so a child does not receive a `DONTFORK` range and faults fresh zero pages in
a `WIPEONFORK` range while the parent keeps its data.
`MADV_POPULATE_READ`/`WRITE` really fault the range in and report `EINVAL` for a protection that
forbids the access (`PROT_NONE`, or a read-only VMA for write) and `ENOMEM` for a hole, instead of
a bare success. `MADV_PAGEOUT` writes private anonymous pages to an active
swap area; without one it is a successful no-op for anonymous memory. `MADV_REMOVE` accepts only a
`MAP_SHARED` page-cache file mapping, zeroes the range through the VFS write path (FFS2 cannot
punch a sparse hole) and drops its PTEs; anonymous maps are `EINVAL` and private file maps `EACCES`
as on Linux 7.0, while `MAP_SHARED|MAP_ANONYMOUS` is `EINVAL` here because there is no shmem pager
(Linux succeeds there). `mremap` swaps a source range back in, grows in place when the following
range is free and otherwise moves present PTEs; shared mappings and overlapping fixed moves are
rejected. `MREMAP_DONTUNMAP` requires `MREMAP_MAYMOVE` and an unchanged length (otherwise
`EINVAL`, matching Linux) and takes the move path even when the size is unchanged: the
destination takes the moved pages, the source range keeps its VMA and faults fresh pages, and a
userfaultfd registration is copied to the new range. Anonymous private mappings are demand-paged
with zero-fill faults; file-backed mappings
are cache-backed through the bounded page cache; `MAP_POPULATE` fills without creating private
copies. `fork` is copy-on-write for private pages; a parent with swapped entries is first swapped
back in, then the existing COW/share path runs. SHARED memfd/file/DRM pages keep one physical page
and are never COW'd. The per-address-space VMA table holds up to 65,530 entries. `swapon(2)` and
`swapoff(2)` are live on FFS2-file areas (header + 4 KiB slots, truthful `/proc/swaps`,
`SwapTotal`/`SwapFree`, `VmSwap` and `smaps` `Swap`); the pressure path reclaims anonymous pages
below the PMM watermark. There is still no swap partition/readahead/cache, no OOM killer, no
general file-truncate reverse map and no dirty writeback daemon; an already-present file PTE in
another address space keeps its old bytes after a file change until it is unmapped. Those limits
are expanded in `MEMORY.md`; `make test-swap` is the gate.

### ASLR (M1)

Linux execs randomize four bounded regions from the kernel ChaCha20 CSPRNG:
the initial stack mapping base (last 1 GiB below `STACK_TOP`), the high-mmap
cursor (up to 8 GiB below `HIGH_END`), the PIE/`ET_DYN` main-image bias (up to
4 MiB above `0x400000`), and the `ld.so` base (up to 1 MiB below `0xE00000`).
Static `ET_EXEC` images stay at `0x400000`; native FerrumOS images are not
randomized. The bounds preserve the `4..16 MiB` low window, the high arena and
PML4[255]. `personality(ADDR_NO_RANDOMIZE)` selects the deterministic pre-ASLR
layout; `/proc/sys/kernel/randomize_va_space` is the global switch (`0` off,
`1` on; `2` is refused because brk is not randomized). `fork`/`vfork`/thread
clone inherit the parent layout and `exec` re-randomizes when either switch
allows it. This is not KPTI, not kernel-stack/vDSO randomization, and not
full Linux `mmap_rnd_bits` parity.

Evidence: `kernel/src/linux.rs` (stack/mmap/PIE/`ld.so` pickers,
`personality`, `randomize_va_space`, `sys_execve`), `tests/linux/aslr_probe.c`,
`tests/linux/procsys_gate.c` (`PROCSYS-ASLR-OK`), `tests/linux/aslr_test.py`,
`make test-aslr`, `make test-procsys`.

Evidence: `kernel/src/linux.rs:60-80`, `838-936`, `1281-1310`, `3191-3240`, `19798-20010`,
`tests/linux/high_mmap.c`, `tests/linux/mm_probe.c`, `tests/linux/demand_mmap.c`,
`tests/linux/cow_fork.c`, `tests/linux/vma_fork.c`, `tests/linux/pagecache_probe.c` (all through
`make test-linux`), `tests/linux/brk_probe.c`.

## 3. Process model

### 3.1 Creation and exit

The task table has 320 slots (`sched::MAX_TASKS`); clone siblings receive TIDs above that range so a
TID never collides with a slot number. Linux tasks are created by `clone`, `fork`, `vfork`, `clone3`
and the native→Linux bridge.

Supported `clone` flags are `CLONE_VM`, `CLONE_FS`, `CLONE_FILES`, `CLONE_SIGHAND`, `CLONE_THREAD`,
`CLONE_SYSVSEM`, `CLONE_SETTLS`, `CLONE_PARENT_SETTID`, `CLONE_CHILD_SETTID`, `CLONE_CHILD_CLEARTID`
and `CLONE_VFORK`. Unknown bits are `EINVAL`; legacy `clone` does not accept `CLONE_PIDFD` (Linux
uses the `parent_tid` slot for it). A `CLONE_THREAD` child requires `CLONE_SIGHAND|CLONE_FILES`, a
zero low-byte exit signal, and a nonzero stack below `STACK_TOP`; it resumes at the syscall return
address with the caller's general registers and `RAX = 0`, which glibc's clone3 wrapper requires.
`CLONE_SETTLS` installs the per-task `fs_base`, restored on every context switch.

`clone3` takes the 88-byte `clone_args` structure. `size < 64` is `EINVAL`; a `size > 88` is
accepted only with an all-zero tail (`E2BIG` otherwise, scan bounded to 4 KiB). Bits 0..7 of `flags`
are reserved, the exit signal must be in `exit_signal`, and the supported set is the clone set above
plus `CLONE_PIDFD` and `CLONE_CLEAR_SIGHAND` (the latter is mutually exclusive
with `CLONE_SIGHAND` and resets inherited handlers in the child). `set_tid`/`set_tid_size`
and `cgroup` are `EOPNOTSUPP`. `CLONE_PTRACE`,
`CLONE_PARENT`, `CLONE_UNTRACED` and the namespace flags are `EOPNOTSUPP`; unknown bits are
`EINVAL`. `CLONE_THREAD` requires `exit_signal == 0`; a fork-like clone accepts 0 or `SIGCHLD`, and
any other exit signal is `EOPNOTSUPP`. `stack`/`stack_size` must both be zero or both nonzero; a
nonzero size must be at least 128 and 16-byte aligned, and the child stack pointer is
`stack + stack_size`.

`CLONE_PIDFD` stores a `CLOEXEC` pidfd in the `pidfd` field and requires a fork-like clone:
`CLONE_PIDFD|CLONE_THREAD` is `EINVAL` (the leader-only pidfd table has no `PIDFD_THREAD`
equivalent), and `CLONE_PIDFD` with `CLONE_PARENT_SETTID` is allowed only when the two pointers
differ. A NULL or non-user `pidfd` pointer is `EFAULT`; an unmapped page is `EFAULT` after the child
is killed and reaped. A non-NULL `pidfd` is ignored unless the flag is set, matching glibc.

`fork` clones the address space with COW private pages, clones the VMA list and the SysV attach
records, copies the parent's descriptor table, and gives the child `brk`/`mmap_next` state. `vfork`
suspends the parent until the child execs or exits. `wait4` and `waitid` reap zombies; `waitid`
supports `P_ALL`/`P_PID`/`P_PGID`/`P_PIDFD`, `WNOHANG`, `WNOWAIT`, `WSTOPPED` and `WCONTINUED`, and
returns `ECHILD` when no matching live child remains. A reaped pid is never retargeted by `kill`,
`waitid` or a `pidfd` because the thread-group generation is checked.

### 3.2 Pidfds

`pidfd_open(pid, 0)` returns a `CLOEXEC` handle for a Linux thread-group leader in a 32-entry table.
The record is `(pid, tid, group_gen)`, so a reused slot does not retarget an old handle. Readiness
(`poll`/`select`/`epoll`) means "zombie or slot reaped/reused"; `read` on a pidfd is `EINVAL` and
ioctls are not implemented. `pidfd_send_signal` requires flags 0, accepts a NULL siginfo (`SI_USER`)
or a readable 128-byte record with a positive `si_code` (the payload is ignored), applies the normal
`kill` permission check and queues through the ordinary signal path. `pidfd_getfd(pidfd, fd, 0)`
duplicates the target descriptor with `FD_CLOEXEC`; permission is the bounded rule "caller euid is
root or equals the target euid" with no ptrace/yama/LSM/dumpable consultation. A non-pidfd
descriptor is `EBADF` for both calls, a dead target is `ESRCH`, nonzero flags are `EINVAL`, and a
stale `waitid(P_PIDFD)` returns `ECHILD`.

### 3.3 Signals

The per-process `SigState` carries 64 `sigaction` entries (signals 1..64), a pending mask, an
alternate-stack record and a fixed 256-entry `siginfo` queue (`SIGQ_MAX`). The blocked mask is
**per thread** (`Task.sig_blocked`), as on Linux: `rt_sigprocmask` changes only the calling thread,
and `fork`/`clone` copy the calling thread's mask into the child. Standard signals
coalesce (the newest record replaces the old one and one pending bit is kept); real-time signals
32..64 queue separately and return `EAGAIN` when the queue is full. `kill`/`tgkill` queue
`SI_USER`/`SI_TKILL` sender records; `rt_sigqueueinfo`/`rt_tgsigqueueinfo` validate the 128-byte
record and preserve the `sigval`. Thread-directed sends still land in the process-wide queue, so two
threads can consume each other's thread-directed signals.

`rt_sigaction` accepts a `sigsetsize` of 0 or 8 and stores the 32-byte glibc `struct sigaction`
(handler, flags, restorer, mask). A delivered handler gets a 296-byte signal frame with a 168-byte
`siginfo` at `%rsi` when `SA_SIGINFO` is set; the `ucontext` pointer is a private frame, not a POSIX
`ucontext_t`. `SA_RESTART` and restart blocks are not modelled, so `restart_syscall` returns
`EINTR`; `sigaltstack` is a real per-thread alternate stack: `SS_DISABLE`/`SS_ONSTACK`/
`SS_AUTODISARM` and the 2048-byte `MINSIGSTKSZ` rule are enforced, `SA_ONSTACK` delivery switches
the frame to the configured stack, `ucontext.uc_stack` carries the saved stack and `rt_sigreturn`
restores it. A nested signal while already on the alternate stack continues on the current stack
rather than re-entering the top. `rt_sigprocmask`, `rt_sigpending`, `rt_sigtimedwait` (relative
timeout, `EAGAIN`/`EINTR`), `rt_sigsuspend`, `pause` and `tkill` are implemented. `sigreturn`
restores the interrupted register frame.

`signalfd`/`signalfd4` create a per-open-file signal queue reader in a 32-slot table. `sizemask`
must be 8; `SFD_NONBLOCK`/`SFD_CLOEXEC` are the only flags; signal 0, `SIGKILL` and `SIGSTOP` bits
are cleared from the mask. A read requires a buffer of at least 128 bytes and returns exactly one
`struct signalfd_siginfo`; the record carries `SI_USER`/`SI_TKILL`/`SI_QUEUE` payloads and `SIGCHLD`
`CLD_*` status. A `SECCOMP_RET_TRAP` SIGSYS is a synchronous, thread-directed force-delivery, so
its `SYS_SECCOMP` record is delivered through the signal frame described in section 9 rather than
read back from `signalfd`; page faults still queue no detailed record.

A `SECCOMP_RET_TRAP` SIGSYS is delivered to the **trapping thread**, not to the thread group: it
is kept in a per-slot record and synthesised on that thread's own syscall-return path, so a sibling
can never consume it and a thread that exits cannot strand a pending bit. `SIG_IGN` is reset to
`SIG_DFL` (fatal), matching `force_sig_info`. The blocked mask is per thread, so the
`force_sig_info` rule is applied to the **trapping thread's** mask: a SIGSYS that thread blocks is
reset to `SIG_DFL` and unblocked, and is therefore fatal, while a SIGSYS blocked only in a sibling
has no effect on the trap. This is the Linux contract a sandbox (Gecko's `Trap::SigSys`) relies on;
a group-wide mask made a worker's `pthread_sigmask(SIG_BLOCK, SIGSYS)` disarm the leader's handler
and killed the process at the first trapped `openat`. `tests/linux/sigmask_probe.c` pins the
sibling case and `tests/linux/seccomp_sigsys_probe.c` pins the trapping-thread fatal case.

### 3.4 ptrace subset

`ptrace` supports `TRACEME`, `ATTACH`, `CONT`, `SYSCALL`, `KILL`, `DETACH`, `PEEKTEXT`, `PEEKDATA`,
`POKETEXT`, `POKEDATA`, `PEEKUSER`, `POKEUSER`, `GETREGS`, `SETREGS`, `GETSIGINFO`, `SETSIGINFO`,
`SETOPTIONS` and `GETEVENTMSG`, with tracer-side `wait4`/`waitid` reporting. A tracee stops on every
signal and, when armed by `PTRACE_SYSCALL`, at syscall entry and exit; the stop snapshots the
27-register `user_regs_struct`. `PTRACE_CONT`/`SYSCALL`/`DETACH` inject the requested signal (0
suppresses the stop signal), `PTRACE_KILL` queues SIGKILL, `PTRACE_O_TRACESYSGOOD` reports
`SIGTRAP|0x80`, `PTRACE_O_TRACEEXEC` reports `PTRACE_EVENT_EXEC`, and `PTRACE_O_EXITKILL` kills the
tracee when the tracer exits. Tracer death detaches and resumes stopped tracees. The model is one
process-level tracer per thread-group leader; there is no `SEIZE`/`INTERRUPT`/`LISTEN`, no
single-step, no FPU/XSTATE or regset transfer, no hardware breakpoints, no `TRACEFORK/VFORK/CLONE`,
no syscall-info, no LSM/yama gate and no exit reporting unless the tracer is the parent.
Recognized-but-unimplemented requests are `EOPNOTSUPP`; unknown requests are `EIO`.

### 3.5 Process-control helpers

* futex: `FUTEX_WAIT`, `WAKE`, `REQUEUE`, `CMP_REQUEUE`, `WAIT_BITSET` and `WAKE_BITSET`,
  relative and absolute timeouts. Private futexes are keyed by `(PML4, address)`; shared futexes
  by physical page + offset, so a `MAP_SHARED` mapping is one futex across a forked address
  space. The waiter table holds 256 entries.
* futex2: `futex_waitv` (1..128 U32 waiters, absolute timeout, returns the woken index),
  `futex_wake`, `futex_wait` and `futex_requeue`. U8/U16/U64 sizes and `FUTEX2_NUMA` are
  `EINVAL`.
* `set_robust_list`/`get_robust_list`: the 24-byte x86_64 head is stored per task; thread exit
  walks at most 2048 nodes and marks a dying owner's futex with `FUTEX_OWNER_DIED`. `execve`
  clears the head.
* `kcmp`: compares `KCMP_FILE`, `KCMP_FILES`, `KCMP_VM` and `KCMP_SIGHAND`; `KCMP_FS`/`KCMP_IO`
  return 3 for distinct tasks, `KCMP_SYSVSEM` is 0, and `KCMP_EPOLL_TFD` matches offset 0 only.
* `sched_setattr`/`sched_getattr`: `size` 48..4096, zero extension bytes, OTHER/BATCH/IDLE
  stored, FIFO/RR/DEADLINE `EPERM`. `SCHED_FLAG_UTIL_CLAMP_MIN/MAX` are real stored per-task
  state (`sched_util_min`/`sched_util_max`, default 0/1024, 1024 bound, min>max `EINVAL` when
  both flags are present); `sched_getattr` reports `min(size, 56)`, the stored clamp, and masks
  the flags word to `RESET_ON_FORK` as Linux does. There is no capacity controller, so the clamp
  does not change scheduling; it round-trips because a supervisor (`systemd`, `udev`, `rt-app`)
  reads back what it installed.
* `sched_setparam`/`getparam`/`setscheduler`/`getscheduler`: `SCHED_OTHER` with priority 0 only;
  RT policies are `EPERM`, unknown policies `EINVAL`. `sched_get_priority_max/min` and
  `sched_rr_get_interval` report the real Linux ranges. `sched_setaffinity` accepts a mask but
  ring-3 tasks stay pinned to CPU 0; `sched_getaffinity` reports the CPU 0 mask and `getcpu`
  returns 0/0.
* `getpriority`/`setpriority`: `PRIO_PROCESS`/`PGRP`/`USER`, nice in `-20..19`, returned as
  Linux's raw `20-nice`. Nice maps to a scheduler bucket (`priority_for_nice`, 5 nice units per
  level, clamped 7..13), not a CFS weight.
* `personality` stores the 32-bit value per task (`0xffffffff` queries); it does not switch to
  32-bit exec. A forked child starts at 0.
* `rseq`: registration accepts a 32-byte-aligned area, `32 <= len <= 4096`, flags 0, and writes
  `cpu_id = 0`; a second registration on an already-registered thread is `EINVAL` (Linux's
  `sys_rseq` answer, confirmed on a 7.0 host), and `RSEQ_FLAG_UNREGISTER` supports the legacy
  `(NULL, 0)` and registered `(area, len)` forms. There is no restartable sequence handler and no
  migration update (ring-3 tasks are BSP-pinned, so CPU 0 is the real answer).
* `membarrier` QUERY returns 0; every other command is `ENOSYS`.
* `process_vm_readv`/`process_vm_writev`: both iovec arrays are imported first,
  `iovcnt <= 1024`, 64 MiB per call, partial counts on a mid-range fault. Targets sharing the caller's
  address space bypass the credential check; otherwise root or matching uid/gid families with a
  dumpable target is required (the bounded `PTRACE_MODE_ATTACH_REALCREDS` equivalent).
  Unknown/zombie targets are `ESRCH`, denied targets `EPERM`.
* `process_madvise` takes a pidfd and up to 1024 iovecs, requires root for another process, and
  applies destructive advice to self only; `MADV_REMOVE` stays `EINVAL` through this path (it is
  a self-only `madvise` operation here). `process_mrelease` accepts a SIGKILLed zombie with no
  live `CLONE_VM` siblings, drops its user pages and returns 0.
* `reboot` (see §10), `times`, `getrusage` and `sysinfo` report the PIT/CMOS clocks and
  task-group CPU ticks.

### 3.6 Namespaces

`unshare` accepts `CLONE_NEWNS`, `CLONE_NEWUTS`, `CLONE_NEWIPC` and `CLONE_NEWPID`; `setns` accepts
a synthetic `/proc/<pid>/ns/{mnt,uts,pid,ipc}` descriptor and joins that namespace. Both require
euid 0. User, net, cgroup and time namespace flags return `EINVAL` rather than pretending to
isolate. Namespace records live in a fixed 12-entry table per kind and are never reclaimed, so
`unshare` can return `ENOSPC` and a stale nsfs descriptor can keep an old record addressable until
reboot.

* **UTS**: a new namespace copies the current nodename/domainname; `sethostname`/`setdomainname`
  update only the caller's namespace (0..64 bytes, root only). There is no
  `/proc/sys/kernel/hostname`.
* **PID**: `unshare(CLONE_NEWPID)` records the namespace for subsequent children; the caller
  does not move. The first child is local PID 1,
  `getpid`/`getppid`/`gettid`/`wait4`/`waitid`/`kill`/`tgkill`/`pidfd_open` translate local IDs,
  and a child whose parent is outside the namespace sees `getppid() == 0`. This is not a full
  PID namespace: there is no namespace-init reaping or kill-on-init-exit, `/proc` still exposes
  global task IDs and is not per-PID-namespace, process groups/sessions stay global,
  ancestor-to-descendant signalling by local PID is absent, and namespace flags are refused by
  `clone`/`clone3`.
* **Mount**: each task has a mount namespace with up to 8 private overrides. The initial
  namespace is the native mount table; a non-initial namespace maps logical paths through
  `/.ns<N>/...`. `mount` materializes the target below that tree, so the native shell and
  sibling namespaces cannot reach it through normal paths. `umount2` detaches a namespace-owned
  mount when no other namespace references it, otherwise hides the path in this namespace. Only
  block-device sources (FFS2, FAT32), `MS_RDONLY`/`MS_NOSUID`/`MS_NOEXEC`, and no `/proc`, `/dev`,
  `/.ns` or nested-private targets are accepted; there is no tmpfs/proc/bind/remount/move-mount.
  The two policy bits are stored in the mount record and enforced by the VFS (`noexec` refuses
  exec, `nosuid` suppresses the setuid/setgid exec transition).
  `/proc/self/mounts` and `mountinfo` report the global mount table, not the private view.
  Absolute symlink targets resolve in the shared VFS and can escape the private view;
  `/proc/self/exe` can reveal the internal alias path. `setns(CLONE_NEWNS)` switches only the
  calling task, so threads can observe different views.
* **IPC**: `CLONE_NEWIPC` allocates a real namespace identity; SysV shared memory, semaphore
  sets and message queues are keyed inside it. POSIX message queues are named globally, not
  namespace-keyed.

`chroot` installs a per-process lexical root, shares it with threads, inherits it across fork and
preserves it across exec. It clamps `..` at the root, does not change the cwd, and still follows
absolute symlink targets in the shared VFS, so it is not a security boundary. `pivot_root` requires
`CAP_SYS_ADMIN`, a `new_root` that is a live mount point and a `put_old` directory beneath it; it
grafts namespace aliases so the old root stays reachable at `put_old`, remaps existing alias
entries and updates the caller's root/cwd. It is a namespace-alias operation, not a VFS
mount-object move.

### 3.7 Native bridge

A native task can spawn a Linux child with `SYS_SPAWN_LINUX` (native number 57): the bridge reads
the ELF, builds a private Linux address space through the same `build_exec_image` path as `execve`
(including `PT_INTERP`, `AT_*` and a default `LD_LIBRARY_PATH` when no environment is supplied),
copies the parent's non-`CLOEXEC` descriptors, installs explicit stdio descriptors, and returns an
ordinary waitable pid. The child is single-threaded from the native parent's point of view; signals
from the native parent to a Linux child are limited to the native `SYS_KILL` termination path.

Evidence: `kernel/src/linux.rs:19139-20520, 16900-20160, 20900-22000`,
`kernel/src/pidfd.rs`, `tests/linux/process.c`, `tests/linux/pidfd_probe.c`,
`tests/linux/procabi_probe.c`, `tests/linux/ns_probe.c`, `make test-threads`, `make test-linux`,
`make test-native-linux` (`tests/exec/native_linux_test.py`).

## 4. Descriptor tables and open-file descriptions

Every task owns a reference to a heap-allocated `FdTable` (`kernel/src/fdtable.rs`) shared directly
by `CLONE_FILES` siblings. Defaults are 1024 soft / 65536 hard descriptors. Entries are grouped into
64-slot chunks allocated on demand from a 1024-pointer directory; lookup is one directory index, one
chunk index and an array index with a generation check. `dup` and `F_DUPFD` only take another
reference on the shared `OpenFile` (kind,
id, VFS node, offset, file-status flags, refcount); they never allocate. Descriptor flags
(`CLOEXEC`) are per entry; offset and status flags live in the description. The table lock is held
only for bookkeeping, never across blocking I/O.

`O_PATH` (`0o10000000`, tracked as `fdtable::O_PATH` in the shared file-status word) is a path
descriptor for an existing regular file or directory. `open`/`openat` and `openat2` accept it;
`O_NOFOLLOW|O_PATH` opens the symlink node itself instead of returning `ELOOP`, and an `O_PATH`
directory descriptor is a valid `openat` dirfd. The open skips read/write/truncate access checks,
while `read`/`write`/`pread64`/`pwrite64`, file `mmap`, `fchmod` and `fchown` on the description
return `EBADF`. In `openat2`, `O_TMPFILE` is recognized only as the full
`__O_TMPFILE|O_DIRECTORY` combination (`0x410000`), so `O_PATH|O_DIRECTORY` (`0x210000`) is a
valid directory path open; `O_TMPFILE` and `O_DIRECT` remain `EOPNOTSUPP`, and a bare
`__O_TMPFILE` bit is `EINVAL`. Limits: this names a VFS node, not Linux's full `struct path`;
`readlinkat` with an empty path/`AT_EMPTY_PATH` is not implemented, so an `O_PATH` descriptor on
a symlink is limited to `fstat` metadata, and `O_PATH|O_CREAT` is not separately rejected.

`dup`, `dup2`, `dup3`, `fcntl` (`F_DUPFD`, `F_DUPFD_CLOEXEC`, `F_GETFD`, `F_SETFD`, `F_GETFL`,
`F_SETFL`, `F_GETLK`, `F_SETLK`, `F_SETLKW`, `F_ADD_SEALS`, `F_GET_SEALS`), `close_range` (including
`CLOSE_RANGE_CLOEXEC`), `RLIMIT_NOFILE` via `getrlimit`/`setrlimit`/`prlimit64`, and `CLONE_FILES`
sharing are implemented. `F_OFD_*` locks are not implemented; byte-range locks and `flock` are
per-process/description as documented below.

Every descriptor kind has a release hook in `fdtable::release_kind`: AF_UNIX endpoints, memfds, PTY
masters/slaves, inotify instances, pidfds, signalfds and DRM dmabufs. A known bounded leak is
explicit: eventfd, timerfd and epoll slots are fixed global tables (8, 8 and 32) and are **not**
reclaimed when the last descriptor closes, so a long-running process that repeatedly creates and
closes them will eventually see `EMFILE`. The fd table itself is correct: the teardown probe
proves eight pipes (fds 3..18) are closed on exit and do not leak across two runs.

`SCM_RIGHTS` installs received descriptors into the receiver's current `CLONE_FILES` table at its
lowest free slot, with `CLOEXEC` cleared as on Linux; `pidfd_getfd` uses `dup_between` so source and
destination table locks are never nested.

Evidence: `kernel/src/fdtable.rs:35-60, 278-320`, `tests/linux/fdtable.c`
(`FD-OPEN-OK 200`, `FD-RLIMIT-OK soft=1024 hard=65536`, `FD-THREAD-OK`),
`tests/security/security_test.py`, `tests/linux/modern_probe.c` (`PIDFD-GETFD-OK`; `O_PATH`
regular/dir/openat2 checks with `OPENAT2-OK`/`MODERN-OK`), `make test-linux`.

## 5. Inter-process communication

### 5.1 AF_UNIX

`socket(AF_UNIX, SOCK_STREAM|SOCK_DGRAM|SOCK_SEQPACKET, 0)` and `socketpair(AF_UNIX, ...)` are
implemented over a 128-endpoint table. Each endpoint has a bounded receive queue: 1 MiB of bytes, 64
segments and up to 200 passed descriptors per message (the compiled limits in
`kernel/src/unix_socket.rs`). Paths are opaque names of up to 108 bytes, not VFS socket inodes
(`/tmp/...` and abstract names are both accepted; `stat`/`unlink` do not see them). A segment keeps
its data and `SCM_RIGHTS` descriptors together so datagram and seqpacket message boundaries survive;
stream sockets consume from the front of the same queue. `SCM_RIGHTS`,
`SO_PEERCRED`, `SO_PASSCRED` and `SCM_CREDENTIALS` are implemented; a peer that closes the last
descriptor frees the endpoint and drops descriptors still queued in its messages. After a connected
peer closes, stream/seqpacket `send`/`sendmsg` returns `EPIPE`, datagram returns `ECONNREFUSED`, and
a never-connected stream send returns `ENOTCONN`, matching host Linux (`test_peer_close` in
`tests/linux/ipc.c`). Blocking sends/receives sleep with a 60 s bound and are woken by the peer;
nonblocking operations return `EAGAIN`.

### 5.2 memfd and shared memory objects

`memfd_create` supports `MFD_CLOEXEC`, `MFD_ALLOW_SEALING`, `MFD_EXEC` and `MFD_NOEXEC_SEAL` in a
256-object table. Each memfd is
capped at 16 MiB. `ftruncate`, `read`/`write`/`pread`/`pwrite`, mmap (private and `MAP_SHARED`) and
`msync` work. `F_ADD_SEALS`/`F_GET_SEALS` implement `F_SEAL_SEAL`, `F_SEAL_SHRINK`, `F_SEAL_GROW`,
`F_SEAL_WRITE`, `F_SEAL_FUTURE_WRITE` and `F_SEAL_EXEC`; adding `F_SEAL_WRITE` while a mapping
exists is `EBUSY`, and `F_SEAL_EXEC` (or `MFD_NOEXEC_SEAL`, which creates the object with exactly
that seal) makes a later `fchmod` that would add an execute bit `EPERM` while a `PROT_EXEC` map of an
already-executable object still succeeds, matching Linux 6.3+ and a 7.0 host. `MFD_EXEC` asks for
the unsealed executable form, and `MFD_NOEXEC_SEAL|MFD_EXEC` is `EINVAL`. A
`MAP_SHARED` memfd mapping gives two processes coherent views of the same pages, and `SCM_RIGHTS`
can pass the descriptor. Regular-file `MAP_SHARED` mappings are page-cache backed and are written
back by `msync`/`munmap`.

### 5.3 Pipes, eventfd, timerfd, signalfd and epoll

`pipe`/`pipe2` (with `O_NONBLOCK`/`O_CLOEXEC`), `poll`, `ppoll`, `select`, `pselect6`,
`epoll_create`/`epoll_create1`/`epoll_ctl`/`epoll_wait`/`epoll_pwait`/`epoll_pwait2`,
`eventfd`/`eventfd2`, `timerfd_create`/`timerfd_settime`/`timerfd_gettime` and
`signalfd`/`signalfd4` are live. `epoll` is a bounded polling loop with per-entry state: `EPOLLET`
reports one event per readiness transition, `EPOLLONESHOT` disarms until `EPOLL_CTL_MOD`, and
`EPOLLEXCLUSIVE` is refused with `EOPNOTSUPP` because there is no cross-waiter wakeup distribution.
Homogeneous AF_UNIX and PTY sets sleep on the kernel wait queues; a listening AF_UNIX
socket arms its accept queue, and a drained/refilled listener is delivered again under
`EPOLLET` even when the user-visible readiness bit is unchanged.
`epoll_pwait2` takes a real `timespec` deadline (NULL = 10 minutes), validates `tv_sec`/`tv_nsec`,
and accepts but ignores the signal mask. `eventfd` supports the semaphore mode. `timerfd` supports
one-shot and interval timers with absolute/relative time; expiration counts are readable. `signalfd`
is described in §3.3. All of these are pollable, and a closed descriptor is `EBADF` in `epoll_ctl`.
The eventfd/timerfd/epoll tables release their slots on the last close.
`eventfd` and `timerfd` are bounded by their `u8` id space (256 objects each);
`epoll` allows 256 objects of 128 watched descriptors each.  Those bounds are
machine-wide, not per-process, so they are a shared resource — see §13.1.
Epoll entries now own an open-file-description reference and poll
that reference, so closing the original descriptor (and reusing its fd number
or eventfd slot) cannot retarget a watch.  `fileabi_probe.c` creates/closes
24 eventfds, 24 timerfds and 48 epoll objects and checks that a closed watched
eventfd does not observe a newly created eventfd's count.

### 5.4 System V IPC

`shmget`/`shmat`/`shmdt`/`shmctl`, `semget`/`semop`/`semctl`/`semtimedop` and
`msgget`/`msgsnd`/`msgrcv`/`msgctl` run on real kernel objects:

| Object | Limits and semantics |
| --- | --- |
| Shared memory | 64 segments, 16 MiB each, 64 MiB system total, 128 attaches; `IPC_PRIVATE`/`IPC_CREAT`/`IPC_EXCL`/`IPC_RMID`, `SHM_RDONLY`/`RND`/`REMAP`/`EXEC`, `nattch`, deferred free at last detach |
| Semaphores | 64 sets of up to 64 semaphores, 32 operations per `semop`, `SEMVMX=32767`, atomic rollback, blocking down/zero waits, `SEM_UNDO` applied when the last address space exits |
| Message queues | 64 queues, `MSGMAX=8192`, `MSGMNB=16384`, positive `mtype`, `MSG_NOERROR`/`MSG_EXCEPT`/`MSG_COPY`, blocking full/empty queues |

`IPC_INFO`/`SHM_INFO`/`SEM_INFO`/`MSG_INFO` are `EINVAL`; `SHM_LOCK`/`UNLOCK` are no-op residency
hints. `fork` clones the attach records so a child sees the same shared pages.
`unshare(CLONE_NEWIPC)` switches the key namespace for new objects.

### 5.5 POSIX message queues

`mq_open`, `mq_unlink`, `mq_timedsend`, `mq_timedreceive`, `mq_notify` and `mq_getsetattr` are
implemented over 64 named queues (name component up to 64 bytes, at most 16 messages, at most 8192
bytes each, priority range `0..MQ_PRIO_MAX-1`). Higher priority is dequeued first and equal
priorities are FIFO. `mq_notify` supports `SIGEV_SIGNAL` and `SIGEV_NONE`, one-shot on an
empty→nonempty transition; `SIGEV_THREAD` is `EINVAL`. There is no mqueue filesystem: a queue
descriptor is a memfd handle carrying a queue id, so `dup`/`fork`/`CLOEXEC` behave like any other
descriptor and an unlinked queue stays alive while a descriptor exists.

### 5.6 io_uring

`io_uring_setup`/`enter`/`register` implement a bounded shared-ring model:

* 2..4096 SQ entries, rounded to a power of two, optional `IORING_SETUP_CQSIZE` (up to 4096);
  every other setup flag is `EINVAL`; `IORING_FEAT_SINGLE_MMAP` is advertised, offset 0 maps
  SQ+CQ+CQE and `IORING_OFF_SQES` maps the SQE array. 16 rings; one ring maps at most 96 pages.
* SQEs: `NOP`, `READV`, `WRITEV`, `FSYNC`, `READ_FIXED`, `WRITE_FIXED`, `POLL_ADD` and
  `POLL_REMOVE`; `IOSQE_FIXED_FILE` is the only SQE flag. With it the slot number is
  `sqe->fd`, as in Linux (`io_file_get_fixed`); `sqe->file_index` is the buffer group and is
  not a descriptor index.
* `enter` submits synchronously. `IORING_ENTER_GETEVENTS` waits for completions and
  `IORING_ENTER_EXT_ARG` supplies a real *relative* `timespec` deadline (`-ETIME` when it
  expires, `-EINTR` for an unblocked pending signal) plus an optional temporary 8-byte
  `sigset_t` that replaces the blocked set for that wait only; `nsec >= 1e9` carries into
  seconds and a negative relative timeout is an already-expired deadline instead of `EINVAL`,
  matching Linux. `IORING_ENTER_ABS_TIMER`/`EXT_ARG_REG` are `-EOPNOTSUPP`. `min_complete`
  is clamped to the CQ size, the return value is the submission count once any SQE was
  submitted, and a full CQ ring applies back-pressure rather than dropping a CQE; a wait
  without an `EXT_ARG` deadline is bounded to 60 s and reports `-EAGAIN`.
* `register` implements registered files (64), registered buffers (16), and in-place updates
  through `IORING_REGISTER_FILES_UPDATE`/`_UPDATE2`. An update returns the number of entries
  processed; `-2` skips a slot, `-1` clears it, and an invalid fd clears its slot and stops
  the update with a partial-success count (all verified against Linux). Registering a second
  table is `EBUSY`, unregistering none is `ENXIO`, an update on an unregistered ring is
  `ENXIO`, and `offset + nr` overflow is `EOVERFLOW`. Resource tags are accepted and
  validated but never read back, because `IORING_FEAT_RSRC_TAGS` is not advertised.
* `POLL_REMOVE` cancels a queued `POLL_ADD` by `user_data`: the remove completes `0`, then
  the cancelled poll completes `-ECANCELED`; an unknown target is `-ENOENT`. `off` without
  `IORING_POLL_UPDATE_USER_DATA`, `op_flags` without `IORING_POLL_UPDATE_EVENTS`, and a
  non-zero `buf_index` are `EINVAL`. Re-arming an armed poll with new events or `user_data`
  is `-EOPNOTSUPP` rather than a silent cancellation.

Missing: SQPOLL/IOPOLL/ATTACH_WQ/CLAMP, linked or drained chains, worker offload,
`IORING_POLL_UPDATE_*` re-arming, multishot polls, provided-buffer selection, personalities,
restrictions, eventfd registration, registered-buffer page pinning and `ABS_TIMER`/
`EXT_ARG_REG`. Queued `POLL_ADD` requests are bounded at 64 per ring.

### 5.7 POSIX AIO and data-movement calls

`io_setup`/`io_destroy`/`io_submit`/`io_getevents`/`io_pgetevents`/`io_cancel` implement a
synchronous-completion model: four 256-event contexts owned by the creating address space,
`IOCB_CMD_PREAD/PWRITE/PREADV/PWRITEV` executed through the VFS/memfd path, real `struct io_event`
results, FIFO delivery, relative timeouts and `EINTR`. `io_cancel` always returns `EINVAL` because
nothing is ever in flight. There is no mmap-able AIO ring, eventfd notification, `IOCB_CMD_POLL` or
asynchronous completion interrupt.

`sendfile` moves regular-file input to a file, pipe, socket, memfd or console; an explicit offset
pointer updates in place, a NULL pointer advances the shared offset, short counts never advance past
unwritten data, `in_fd == out_fd` and `O_APPEND` destinations are `EINVAL`. `splice` and `tee`
require at least one pipe end and copy through a bounded kernel buffer (4 KiB chunks, 64 MiB per
call); the defined splice hint bits (`0x1..0x8`, including `SPLICE_F_MOVE`/`MORE`/`GIFT`) are
accepted on `splice`/`tee`/`vmsplice` and only undefined bits are `EINVAL`, matching a 7.0 host;
`tee`'s `SPLICE_F_NONBLOCK` is `EAGAIN` only on an empty source. The unwritten tail is restored
ahead of queued bytes. `vmsplice` is a copy-based pipe ingest,
not zero-copy. `copy_file_range` supports regular files on one filesystem and memfds with explicit
or NULL offsets; Linux 5.19's rule applies, so a cross-filesystem or memfd↔file copy is `EXDEV`
(memfd→memfd succeeds because every memfd shares the internal shmem filesystem), and
same-object overlapping ranges and `O_APPEND` are `EINVAL`. `fallocate` supports mode
0 (sparse grow), `PUNCH_HOLE|KEEP_SIZE`, `ZERO_RANGE` (with or without `KEEP_SIZE`) and
`COLLAPSE_RANGE` on FFS2 and memfds; zeroing goes through the write path and does not promise block
deallocation. `INSERT_RANGE`/`UNSHARE_RANGE`/bare `KEEP_SIZE` are `EOPNOTSUPP`; a pipe is `ESPIPE`,
a read-only descriptor `EBADF`, other non-regular objects `ENODEV`. `sendmmsg`/`recvmmsg` loop over
the validated `sendmsg`/`recvmsg` paths (1024 elements); `recvmmsg` ignores its timeout argument, so
a deadline needs `poll`/`epoll` or `MSG_DONTWAIT`.

Evidence: `kernel/src/unix_socket.rs:20-27`, `kernel/src/memfd.rs:24-40`,
`kernel/src/sysv_ipc.rs:94-108`, `kernel/src/mqueue.rs:26-32`, `kernel/src/io_uring.rs:37-70`,
`kernel/src/linux.rs:11136-11260, 11422-11470, 25670-25700`, `tests/linux/ipc_test.py` (AF_UNIX,
SCM_RIGHTS, memfd seals, PTY, SysV, mqueue), `tests/linux/data_movement_probe.c`,
`tests/linux/fileabi_probe.c`, `tests/linux/io_uring_probe.c`.

### 5.8 AF_INET/AF_INET6 message I/O

`sendmsg`/`recvmsg` support AF_INET and AF_INET6 sockets in addition to
AF_UNIX and the `NETLINK_ROUTE` socket in §7.4. They gather or scatter up to
64 iovecs (64 KiB total), preserve one UDP datagram per send, fill `msg_name`
with the sender's `sockaddr_in`/`sockaddr_in6`, and set `msg_controllen` to 0
on receive. A non-empty send control buffer returns `EINVAL`: IP ancillary
messages such as `IP_PKTINFO` are not implemented. `getaddrinfo`'s route probe
uses the netlink receive path.

Evidence: `kernel/src/linux.rs` (`sys_sendmsg`/`sys_recvmsg`),
`tests/linux/socket_poll_probe.c` (`SENDMSG`, `RECVMSG namelen=16 family=2`)
and `tests/net/socket_poll_test.py` (hosts and DNS resolution).

## 6. Terminals, PTYs and job control

`/dev/ptmx` and `/dev/pts/N` create up to 8 pseudo-terminals. Each direction has a 4096-byte queue
and a 1024-byte canonical line limit. The line discipline implements canonical mode, ECHO, ERASE,
KILL and VEOF; other termios flags are stored but not interpreted. `TCGETS`/`TCSETS`/`TCSETSW`/
`TCSETSF`, `TIOCGWINSZ`/`TIOCSWINSZ`, `TIOCGPGRP`/`TIOCSPGRP`, `TIOCSCTTY`/`TIOCNOTTY`,
`TIOCGPTN`/`TIOCSPTLCK`, `TCFLSH` and `FIONREAD` are handled; `TCGETS` on a non-tty is `ENOTTY`.

One session can own a PTY as its controlling terminal.  Opening the master never
auto-acquires one: only a slave open without `O_NOCTTY`, or `TIOCSCTTY` from the
session leader, installs the session's controlling terminal.  The foreground
process group is stored per
PTY and initialized from the acquiring session leader. `ISIG` characters are delivered to the
foreground group (`VINTR`→SIGINT, `VQUIT`→SIGQUIT, `VSUSP`→SIGTSTP with `IEXTEN`), `TIOCSWINSZ`
sends SIGWINCH, background reads/writes are gated by SIGTTIN/SIGTTOU (with TOSTOP for writes), and
closing the master hangs up the slave (SIGHUP + SIGCONT, then `EIO`). Signal delivery is deferred
until the PTY lock is dropped, so a descriptor teardown that already holds the scheduler lock only
queues a hangup event. `setsid`, `setpgid`, `getpgid`, `getsid`, `tcsetpgrp` and `vhangup` (root,
`ENXIO` without a controlling tty) are implemented; `wait4(WUNTRACED|WCONTINUED)` reports
stop/continue.

`make test-ptyjob` proves setsid, `/dev/tty`, `tcgetpgrp`/`tcsetpgrp`, SIGWINCH, SIGTTIN
stop/resume, Ctrl-C→SIGINT, Ctrl-Z→SIGTSTP, TOSTOP→SIGTTOU, foreign-session `EPERM`, non-tty
`ENOTTY` and `/dev/tty` acquisition. `make test-dash-job` runs an interactive `dash -i` on a PTY and
checks the prompt, `sleep 30 &`, `jobs`, `kill %1` and exit. `make test-nativepty` covers the native
ABI's separate terminal surface and is not Linux-ABI evidence.

Evidence: `kernel/src/pty.rs:1-33`, `tests/linux/ipc_test.py`
(`OPENPTY-*`, `PTY-*`), `make test-ptyjob`, `make test-dash-job`.

## 7. procfs, sysfs, devtmpfs and netlink

### 7.1 `/proc`

A bounded synthetic procfs is resolved before the VFS, so unknown `/proc` paths return `ENOENT`
instead of stale files. The top-level directory is enumerable and lists the live thread-group
leaders plus `self`/`thread-self`. Resolved paths include:

* `/proc/{meminfo,cpuinfo,version,uptime,loadavg,mounts,mountinfo,filesystems,stat,pagecache,
  diskstats,partitions,devices,misc,modules,swaps,vmstat,interrupts,softirqs}`;
* `/proc/<pid>/{status,stat,statm,cmdline,environ,comm,io,wchan,maps,smaps,smaps_rollup,limits,
  cgroup,children,sched,schedstat,cpuset,stack,mounts,mountinfo,auxv,personality,oom_score_adj}`
  and the `fd`, `fdinfo`, `net`, `task` and `ns` directories;
* `/proc/<pid>/net/{dev,if_inet6,tcp,tcp6,udp,udp6,unix,route,arp,protocols,sockstat,sockstat6,...}`:
  the same single network namespace as `/proc/net`, with the target task as owner.  The kernel has
  no network namespace isolation, so these rows are identical by construction, not copies;
* `/proc/<pid>/task/<tid>/...` for every thread in the group, with the tid in `Pid` and the
  group leader in `Tgid`;
* `/proc/<pid>/fd/<n>` and `/proc/<pid>/fdinfo/<n>` for any task the caller may inspect, not
  only self;
* `/proc/self/{exe,cwd,root}` magic links, and `/proc/<pid>/root` reports the task's chroot root;
* `/proc/<pid>/ns/{mnt,uts,pid,ipc}` readlink targets and openable namespace handles (the same
  handles `setns` consumes).

`/proc/self/cgroup` is empty because no cgroup hierarchy exists (Linux `CONFIG_CGROUPS=n`
semantics). `/sys/fs/cgroup` is present as the cgroup-v2 mount point with an empty
`cgroup.controllers` (no controller is implemented, so none is advertised) and a `cgroup.procs`
that lists the live thread-group leaders, which is the truthful membership of a single root group.
There is no writable cgroup tree, controller or nested group. There
is no `/proc/kcore`, `pagemap`, `numa_maps`, `sched` debug tree, cgroup tree or
per-PID-namespace `/proc`; those paths return `ENOENT`. `/proc/<pid>/auxv` is the real initial
`AT_*` vector (including `AT_PHDR`/`AT_RANDOM`/`AT_EXECFN` and `AT_NULL`) copied from the target's
initial stack, not a re-derivation from the ELF header; `/proc/<pid>/personality` is the live
`personality(2)` word; and `/proc/<pid>/oom_score_adj` is writable with Linux's `-1000..1000` and
`CAP_SYS_RESOURCE` rules. The kernel has no OOM killer, so the stored score has no victim-selection
effect; it is real per-thread-group state, not a fabricated success. `/proc/<pid>/comm` is
writable for the caller's own thread group (Linux's `comm_write` rule: any other thread group is
`EINVAL`) and truncates to 15 bytes.  `/proc/<pid>/children` is the live
scheduler child list (space separated, trailing space like Linux), `/proc/<pid>/sched` reports the
switch counts, executed time, policy and priority this kernel really keeps, and
`/proc/<pid>/schedstat` reports the same dispatch accounting in Linux's three-field schema:
CPU time in ns (`user_ticks + sys_ticks`, PIT/TSC millisecond granularity), runnable-queue delay
in ns (stamped at `enqueue_locked` and closed at `pick_next_locked`, so a wake path cannot forget
it) and the number of dispatches. A task that has never waited reports zero delay rather than a
synthetic positive figure. `/proc/<pid>/cpuset` is the root cpuset's CPU list (every online CPU,
formatted as a cpulist); there is no cpuset cgroup hierarchy, so a `sched_setaffinity` restriction
appears in `status`'s `Cpus_allowed` but must not rewrite the cpuset view, matching Linux with a
root cpuset. `/proc/<pid>/task/<tid>/schedstat` and `cpuset` expose the same live state per
thread. `/proc/<pid>/stack` is empty for the caller and `EPERM` for another task: there is no
unwinder, so a symbol trace would be invented. `/proc/interrupts` is the real per-vector, per-CPU
delivery table from the IDT entry path, and its numeric sum equals `/proc/stat`'s `intr`;
`/proc/softirqs` has the standard rows with zero counters because this kernel has no softirq layer
(network/USB/timer work runs in interrupt or PIT context).

Proc modes follow Linux rather than flattening every file to `0444`: `status`/`stat`/`statm`/
`maps`/`smaps`/`mounts`/`limits`/`cgroup` are `0444`, `environ`/`io`/`stack`/`auxv`/`personality`/
`schedstat`/`cpuset` are `0400`, `comm`/`sched`/`oom_score_adj` are `0644`, `fd` is `0500`,
`ns` is `0511` and the pid/ns/fd links are `0777`. Read-only sysctls are `0444`; only the leaves
the write path actually applies (`kernel/{hostname,domainname,randomize_va_space}`) claim `0644`,
so a mode-based pre-check is not told to attempt a write that will be refused. `access(2)` applies
the target task's uid/gid and the caller's credentials, so a same-uid helper sees `EACCES` for a
`0400` file it does not own. An open
`/proc/<pid>` file records the task-slot generation: once the target exits or its slot is reused,
reads return `ESRCH` (Linux's pinned-task result) and a fresh open returns `ENOENT`, never the
replacement process's data.


Data is generated at read time from the scheduler, credentials, fd table, live VMAs/page tables,
PMM, mount table, CPUID, PIT, IRQ counters, block layer, devtmpfs and network stack; no VFS node or
heap object is created per open and the path parser is capped at 256 bytes. `VmSize` is the sum of
tracked VMA lengths; `VmRSS` is a present-user-page walk; `VmHWM` is the sampled high-water mark
and `VmPeak` a sampled lower bound that is never below the current size. `RssAnon`/`RssFile`/
`RssShmem` are a live per-VMA page-table walk (the vDSO page is counted as file-backed), and
`VmData`/`VmStk`/`VmExe`/`VmLib`/`VmPTE` come from the VMA table and page-table walk. `status`
reports one `NStgid`/`NSpid`/`NSpgid`/`NSsid` column per PID namespace the task belongs to
(`<local>` in the initial namespace, `<local>\t<initial>` inside one), `FDSize` as the capacity of
the live descriptor table rounded to the 64-slot allocation chunk (0 once the table is gone),
`THP_enabled` as 0 because no huge page is ever mapped, and `HugetlbPages`/`CoreDumping` as the
real zero/disabled state. `Seccomp_filters` is the live length of the task's BPF filter chain
(zero in strict/no-seccomp mode, the stacked count in filter mode), so the sandbox inspector reads
it rather than a constant. The ELF
loader is eager, so a static executable's segments are anonymous VMAs and `/proc/<pid>/maps` has
no file path for the main image; dynamic libraries and the vDSO remain file-backed, and
`/proc/<pid>/exe` still reports the exec path. `SigBlk`, `SigIgn` and `SigCgt` are the live signal
masks; `SigQ` is the pending-bit count over the `RLIMIT_SIGPENDING` soft limit. `Cpus_allowed` is the task's real pin mask. `smaps` emits per-VMA
`Size`/`Rss`/`Anonymous` and permission-derived `Private_*`; `Pss` equals `Rss` for private
mappings and is 0 for shared mappings because there is no reverse map to divide a shared frame.
`smaps_rollup` uses Linux's rollup schema: an address-range header labelled `[rollup]` followed by
`Rss`/`Pss`/`Pss_Dirty`/`Pss_Anon`/`Pss_File`/`Pss_Shmem`, the `Shared_*`/`Private_*` split and the
zero-valued huge-page/KSM rows, and every value is the exact sum of the per-VMA `smaps` rows for
the same key (the gate asserts that equality, including `Pss = Pss_Anon + Pss_File + Pss_Shmem`).
A task with no user mappings gets an empty rollup, as in Linux.
`/proc/<pid>/stat` emits all 52 proc(5) fields: real pid/ppid/pgrp/session, the controlling
terminal's device number and foreground process group (`tty_nr`/`tpgid`, `0 -1` for a session with
no terminal like Linux), task and reaped-child fault counters, CPU counters, nice/priority, thread
count, starttime, vsize/rss/rsslim, code/data/stack/brk ranges, pending/blocked/ignored/caught
masks, exit signal, processor and scheduler policy, and the live exit code.
`rt_priority`, delay-accounting, guest time and `arg_start`/`env_start` are 0 because this kernel
has no RT class, delay accounting, guest execution or saved argv/env addresses; they are not
shifted onto other fields. `/proc/<pid>/statm` follows Linux `task_statm()`: size, resident,
shared (file+shmem pages), text, 0, data, 0, rather than five fabricated zeros.
Synthetic files report `st_size = 0` like Linux procfs, so `SEEK_END` is zero while `SEEK_SET` and
short reads work. `/proc/pagecache` is a FerrumOS-specific summary of the bounded page cache.

`/proc/diskstats` and `/proc/partitions` are generated from the live block layer, which keeps real
per-device I/O counters (`block::io_stats`): completed requests, logical sectors, PIT service
milliseconds and in-flight read/write counts, incremented around a successful extent transfer.  The
merge columns are genuinely zero because there is no request queue; with one request per extent the
`ms_io` and weighted columns equal the measured service time.  Minor numbering is
`240:<device index>` for whole disks and `240:<MAX_DEVICES + volume index>` for partitions, the same
scheme `/sys/dev/block` publishes. Partition rows carry zero counters because per-partition I/O is
not tracked. `/proc/<pid>/mountinfo` reports the encoded `st_dev` (`major:minor`), mount id, parent
id from the longest mount-point prefix, and the root/source/options; it is not yet namespace-scoped.

`/proc/devices` and `/proc/misc` are built from devtmpfs and the block layer; `/proc/modules`
reports the live loadable-module table (`kernel/src/module.rs`, Linux's
`name size refcount deps state address` layout). `/proc/swaps` lists live FFS2-file swap areas with real 1 KiB `Size`/`Used`/priority values; `/proc/vmstat` adds `pswpin`/`pswpout` from the swap subsystem. `/proc/vmstat` emits only counters the kernel actually maintains: free/cached pages,
page-cache pages, dirty pages, `pgpgin`/`pgpgout` from block sectors, and `pgfault`/`pgmajfault`
summed from live task counters.

`/proc/stat` has the aggregate `cpu` line, one `cpuN` line per online CPU from real per-CPU
user/system/idle timer ticks, where the system column excludes idle ticks in both the per-CPU and
aggregate rows so the aggregate equals the sum of the `cpuN` rows, `intr` from the IRQ vector counters, `ctxt` from completed context
switches, a fixed `btime`, a real fork counter in `processes`, and live `procs_running`/
`procs_blocked`. `/proc/uptime` and `/proc/loadavg` are live; the three load averages are the
scheduler's sampled decaying runnable averages.

`/proc/<pid>/cmdline` and `/proc/<pid>/environ` stream the real vectors the image was exec'd with:
each entry followed by `\0`, no trailing newline, honouring the read offset so a long command line can
be read in chunks. They are served from a bounded per-task record (`sched::ExecArgs`, 512 bytes shared
by both blocks) filled at `execve`/spawn time from the exact strings `build_stack` installs, not from
the live user stack. A longer vector is truncated at a whole-entry boundary and the record is then a
true prefix. `fork`/`vfork`/`CLONE_THREAD` copy the parent's record because the child is the same
image; `execve` replaces it and sets `comm` to the executable basename.

Limits: the writable sysctls are `/proc/sys/kernel/{hostname,domainname}`, backed by the
calling task's UTS namespace through the same helper `sethostname(2)` uses, and
`/proc/sys/kernel/randomize_va_space`, the global ASLR switch consulted by the next `execve`.
The ASLR sysctl accepts 0 (off) and 1 (stack/mmap/PIE/loader randomization); it refuses 2 because
this kernel does not randomize the brk heap, so it will not advertise a mitigation it does not
apply. Every other sysctl leaf is read-only, is reported as `0444`, and refuses an open for write
with `EACCES`. There are no cgroups, kcore/pagemap, per-PID-namespace `/proc`, or writable
attributes other than those three and `comm`/`oom_score_adj`; `mounts`/`mountinfo` are not
namespace-scoped (see §3.6). There is no `/proc/kallsyms` or `/proc/sys/kernel/kptr_restrict`:
the kernel keeps only the module-export table, and a partial symbol list would make a missing
symbol look absent, so the path returns `ENOENT` instead. `/proc/<pid>/syscall` is likewise
absent (the syscall entry frame is not retained per task), and `pagemap`/`numa_maps`/`timer_list`
are not synthesized. The namespace
links cover the four implemented namespace kinds only; user/net/cgroup/time namespaces are absent
(`CONFIG_USER_NS`/`CONFIG_NET_NS`/`CONFIG_CGROUPS`/`CONFIG_TIME_NS=n` semantics, so Linux also omits
`/proc/self/ns/user` and `/proc/self/ns/net` in that build).  There is no `/proc/cmdline` because
the loaders pass no command line; an empty file would be indistinguishable from a boot with no
parameters and is not advertised as parsed state.

#### 7.1.1 `/proc/net`

These exist because Linux tools and Gecko read them rather than issuing netlink requests:

| path | content |
|---|---|
| `/proc/net/dev` | The two Linux header lines, a `lo` row from the stack's separate loopback counters, then one row per present NIC/VLAN in the Linux column order. Per-queue `drop`/`fifo`/`frame`/`compressed`/`multicast` are zero because the stack keeps no such counters; `errs` reports the tagged-drop/error counters it does keep. |
| `/proc/net/if_inet6` | One row per configured IPv6 address plus the always-present `::1` on `lo`: 32 lowercase hex digits, the sysfs/netlink interface index (`eth0=1`, `lo=2`), prefix length, `IPV6_ADDR_*` scope, flags and device. |
| `/proc/net/tcp`, `/proc/net/tcp6` | Linux column layout with the in-memory little-endian address and port printed as hex, and the numeric `TCP_*` state code that tools parse. Paged by socket slot. |
| `/proc/net/udp`, `/proc/net/udp6` | The same column layout for datagram sockets, with state `07` (`TCP_CLOSE`) for an unconnected socket and the real receive-ring occupancy in the `rx_queue` column (`tx_queue:rx_queue`, not the reverse). |
| `/proc/net/unix` | Linux's `Num RefCount Protocol Flags Type St Inode Path` layout. An abstract name is printed with Linux's `@` prefix. |
| `/proc/net/route` | The `127.0.0.0/8` loopback route, then on-link and default rows in Linux's little-endian hex columns. There is no policy routing to report. |
| `/proc/net/arp` | Live ARP entries from every present interface. |
| `/proc/net/protocols` | Per-protocol TCP/UDP/UNIX socket counts; size/memory/press columns are zero because those are not tracked. |
| `/proc/net/sockstat`, `sockstat6` | Live socket-population counts from the same snapshots as the tcp/udp/unix tables, including IPv4 TIME_WAIT/orphan counts. `mem` and fragment rows are zero because socket memory and IP fragments are not accounted. |
| `/proc/net/{netlink,packet,raw,raw6,igmp}` | The Linux header with no rows: user netlink, packet, raw and IGMP-group sockets are not exposed by this stack, so the tables are truthfully empty. |
| `/proc/net/snmp` | Linux's `Ip:`/`Icmp:`/`IcmpMsg:`/`Tcp:`/`Udp:`/`UdpLite:` two-line counter tables with the standard column names in order. `InReceives`/`OutRequests` are the live interface packet totals plus fragment arrivals, `Icmp` echo counts come from the ICMP handler, `Tcp: CurrEstab` is the live ESTABLISHED population (the same rows `/proc/net/tcp` prints), and IPv4 fragments come from the fragmenter. Counters this stack does not maintain are reported as their real value; no segment/memory accounting is invented. |
| `/proc/net/snmp6` | The `Ip6*`/`Icmp6*` counter rows the IPv6 path really maintains (`InReceives`/`OutRequests`/error/deliver and echo request/reply totals). Rows with no implementation are absent rather than printed as zero. |

Every socket row's Inode column is the same synthetic per-endpoint inode published by
`/proc/<pid>/fdinfo/<n>` and by the `socket:[...]` target of `/proc/<pid>/fd/<n>`, so `lsof`,
`netstat` and `ss` can join a descriptor to its network row. The value is `0x534f434b00000000 |
slot`; it is unique only among open endpoints and disappears when the slot is released. The
`Num` column of `/proc/net/unix` is the kernel pointer Linux would print; this kernel prints 0
because there is no address to publish. Socket owner uid and TCP retransmit/timer columns are 0
because those values are not stored per socket; they are not copied from another row.

Not implemented: `/proc/net/{udplite,ip_tables,...}` (an empty `UdpLite` header row is still
printed for column-compatible parsers), writable `/proc/sys/net/*`, and the
namespace-scoped variants.  The per-task `/proc/<pid>/net/*` paths share the one network
namespace; they are not a second table.

#### 7.1.2 `/proc/sys`

A bounded sysctl tree.  Linux exposes these values here and tools (`sysctl`, `hostnamectl`,
monitoring agents) read them rather than calling a syscall.  Two leaves are writable because the
kernel has real state behind them; the rest are read-only limits whose values the corresponding
syscall enforces:

| path | value |
|---|---|
| `/proc/sys/kernel/hostname` | The calling task's UTS namespace nodename; equals `uname(2)`'s `nodename`. Writable: a trailing newline is stripped, the value is bounded by `UTS_LEN` and the same root check as `sethostname(2)` applies. |
| `/proc/sys/kernel/domainname` | The same UTS namespace's domainname, writable with the same rules. |
| `/proc/sys/kernel/randomize_va_space` | Global ASLR switch: `0` disables and `1` enables the stack/mmap/PIE/loader randomization the exec path implements (default `1`). Writable; `2` is `EINVAL` because brk is not randomized. |
| `/proc/sys/kernel/ostype`, `osrelease`, `version` | `Linux`, the `KERNEL_RELEASE` constant and the build string. |
| `/proc/sys/kernel/pid_max`, `threads-max` | The task table size (`sched::MAX_TASKS`). |
| `/proc/sys/kernel/cap_last_cap` | The highest capability number the live `capget`/`capset` table accepts (`linux_abi::caps::CAP_LAST_CAP`). |
| `/proc/sys/kernel/random/boot_id` | A UUID-shaped id stable for one boot and different across boots, derived from the usable-RAM total and boot RTC. |
| `/proc/sys/kernel/random/uuid` | A fresh RFC 4122 version-4 UUID from the kernel CSPRNG on every read. |
| `/proc/sys/kernel/random/entropy_avail` | `0`: the ChaCha20 CSPRNG has no entropy accounting, so no nonzero figure is invented. |
| `/proc/sys/kernel/{shmmax,shmmni,msgmax,msgmnb,msgmni,sem,semmni,semmsl,semopm,semmns}` | The SysV IPC limits `shmget`/`msgsnd`/`semop` enforce, from `sysv_ipc::limits()`. |
| `/proc/sys/kernel/{sched_child_runs_first,sched_autogroup_enabled,numa_balancing,panic,panic_on_oops,print-fatal-signals,dmesg_restrict}` | Real zero state: this scheduler has no child-first/autogroup/NUMA balancing, and the kernel does not panic on oops, print fatal-signal banners or restrict dmesg. |
| `/proc/sys/fs/{file-nr,inode-nr,inode-max,nr_open,overflowuid,overflowgid}` | Live descriptor count summed once per descriptor table, VFS node count/cap, descriptor hard cap and the Linux overflow ids (65534). |
| `/proc/sys/fs/inotify/*` | The fixed inotify table sizes (instances, watches, event ring). |
| `/proc/sys/fs/mqueue/*` | `mqueue`'s queue count, per-queue message count and maximum message size. |
| `/proc/sys/vm/{max_map_count,mmap_min_addr,min_free_kbytes,nr_hugepages}` | The VMA ceiling (`VMA_MAX_PER_SPACE`), 0 (no low-address policy), 0 (no free watermark) and 0 (no huge pages). |
| `/proc/sys/net/core/somaxconn` | The `listen(2)` backlog clamp. |
| `/proc/sys/net/ipv4/{ip_local_port_range,ip_forward,ip_default_ttl,tcp_syncookies,tcp_fin_timeout}` | The ephemeral range, 0 (no forwarding/syncookies), 64 and the FIN_WAIT_2 bound. |
| `/proc/sys/net/ipv6/conf/all/{disable_ipv6,forwarding}` | 0: IPv6 is enabled and not forwarded. |
| `/proc/sys/vm/overcommit_memory` | `0`, because this kernel faults and allocates on demand rather than reserving. |
| `/proc/sys/fs/file-max` | `fdtable::FD_HARD_MAX`. |
| `/proc/sys/net` | The `core`, `ipv4` and `ipv6/conf/all` read-only leaves above; no writable per-protocol sysctls. |

A write to any other leaf is refused with `EACCES` by the procfs open path. Accepting a sysctl write
and not applying it would be worse than refusing.  The two UTS leaves reject an over-`UTS_LEN`
write with `EINVAL` rather than truncating it into a different name, and apply the change to the
calling task's UTS namespace (initial or `unshare(CLONE_NEWUTS)`), not to a global copy.

### 7.2 `/sys`

A synthetic, read-only sysfs exposes discovery paths, all generated from the live subsystem that
owns the value:

* `/sys/kernel/osrelease`, `/sys/kernel/version`, `/sys/kernel/hostname` and
  `/sys/kernel/mm/transparent_hugepage/{enabled,defrag,shmem_enabled,use_zero_page}` plus
  `hugepages-2048kB/{nr_hugepages,size_kb}` (`[never]`/0: no THP and no huge-page pool, so the
  per-size pool reports the real zero count and its 2048 KiB granule);
* `/sys/class/net/<iface>/{address,addr_len,broadcast,carrier,carrier_changes,flags,operstate,
  ifindex,type,mtu,uevent}` and
  `statistics/{rx_bytes,rx_packets,rx_errors,rx_dropped,tx_bytes,tx_packets,tx_errors,tx_dropped,multicast}`;
  `flags` is the live `IFF_UP|IFF_BROADCAST|IFF_RUNNING` set (`IFF_MULTICAST` is not claimed
  because this stack has no multicast filter), and `carrier_changes` is the observed edge count;
* `/sys/class/drm/card0/{dev,uevent,device}` plus connector `status`, `modes` (the same preferred
  mode KMS reports) and `enabled`, `/sys/class/drm/renderD128`, and the device topology libdrm and
  Xwayland walk: `/sys/dev/char/226:{0,128}/device/{drm/{card0,renderD128},subsystem,uevent}`,
  `/sys/devices/pci0000:00/<addr>/{uevent,subsystem,drm/...}` and the live PCI `PCI_ID`/
  `MODALIAS` in `uevent`. The nodes exist only when the virtio-gpu driver registered them;
* `/sys/class/sound/{card0,controlC0,pcmC0D0p,timer}` when the HDA driver registered the ALSA
  nodes; `card0/number` and each node's real 116:x `dev`;
* `/sys/bus/usb/devices/{usb1,1-<port>,...}` from the live xHCI topology, with
  `{idVendor,idProduct,bDeviceClass,bDeviceSubClass,bDeviceProtocol,speed,version,busnum,devnum,
  port_number,uevent}` for devices and `{bNumPorts,busnum,devnum,uevent}` for the root hub; the
  directory is absent when no xHCI controller is present;
* `/sys/devices/system/memory/block_size_bytes` and one `memoryN` per 128 MiB block that
  overlaps usable RAM, with `online`, `state` and `phys_index`;
* `/sys/devices/system/node/{possible,online}` and `node0/{meminfo,cpulist,cpumap,distance}`
  for the single NUMA node, with `MemTotal` equal to `/proc/meminfo`;
* `/sys/class/block/<dev>`, `/sys/class/misc/<dev>`, `/sys/class/tty/{console,ptmx,tty}` and
  `/sys/class/input/{eventN,inputN}`, all aliases to the devtmpfs/block devices that actually
  exist; each alias also resolves its `dev`/`uevent` attribute.  Input devices expose
  `device/{name,phys,uniq,properties,id/{bustype,vendor,product,version},capabilities/{ev,key,rel,abs}}`
  from the evdev driver's real id and capability bitmaps, which is how libinput/udev discover a
  device before opening `eventN`;
* `/sys/block/<dev>/{size,dev,ro,uevent,stat,inflight,removable}` and
  `/sys/block/<dev>/queue/{logical_block_size,hw_sector_size,physical_block_size,min_io_size,
  optimal_io_size,max_segments,max_sectors_kb,mq,nomerges,add_random,io_poll,dax,wbt_stable,
  wbt_lat_usec}`, plus `/sys/devices/virtual/{net,block,drm,char}/...`.  `stat` is the same
  11-column live counter set as `/proc/diskstats` (real requests, 512-byte sectors, PIT service
  milliseconds, in-flight reads/writes; merges are zero because there is no request queue).
  `physical_block_size` equals the logical size because the drivers do not parse a distinct
  physical-sector field (the same fallback Linux uses), `min_io_size`/`optimal_io_size` are 0
  because one extent per command needs no alignment, and the boolean queue flags report this
  layer's real state (single queue, no merge, no polling/DAX/writeback-throttling) rather than a
  Linux default.  `removable` is 1 only for USB mass storage.  Attributes that need a request
  scheduler or tunables this kernel does not have (`rotational`, `scheduler`, `nr_requests`,
  `rq_affinity`, ...) return `ENOENT` rather than a fabricated zero;
* `/sys/devices/system/cpu/{possible,present,online,offline,kernel_max,isolated,nohz_full}`.
  `possible` is the `MAX_CPUS` ceiling, `present` the enabled MADT entries (at least the BSP),
  and `online` the CPUs the BP really brought up, so the three are distinct on a machine with
  parked CPUs;
  `/sys/devices/system/cpu/cpuN/{online,uevent,topology/{core_id,physical_package_id,
  core_siblings,thread_siblings,core_cpus,core_cpus_list,core_siblings_list,
  thread_siblings_list},cache/indexM/...}`.  Core/package ids, sibling masks and the cache
  hierarchy (level/type/size/line/ways/sets/shared mask) come from CPUID leaf 0x1f/0xb and leaf 4
  on the running CPU; a CPU whose CPUID reports no deterministic cache has no `cache` directory;
* `/sys/bus/pci/devices/<domain:bus:dev.fn>/{vendor,device,class,revision,subsystem_vendor,subsystem_device,irq,uevent,subsystem,drm/...}`,
  enumerated from PCI config space, plus `/sys/bus/pci/drivers` and the
  `/sys/devices/pci0000:00/<addr>` alias the DRM `device` links point at;
* `/sys/class/{power_supply,thermal,leds,hwmon}` exist as empty `0555` classes.  This machine has
  no battery, thermal zone, LED or hardware-monitor device that this kernel drives, and Linux
  registers those classes at boot so a driver can attach later; an empty class lets a consumer
  distinguish "no device" from "no such subsystem" without inventing a device;
* `/sys/fs/cgroup` as the cgroup-v2 mount point (empty `cgroup.controllers`, `cgroup.procs`
  listing the live thread-group leaders of the single root group).
* `/sys/fs/{ferrumfs2,ffs2,fat32,ext4,devtmpfs,tmpfs}` directories.  `ferrumfs2` (and its short
  `ffs2` alias) exposes live `block_size`, `free_blocks`, `total_blocks` and `label` from the
  mounted FerrumFS2 instances; the other filesystem directories are empty because those drivers
  have no per-filesystem sysfs knobs.  `/sys/module/<name>` is generated from the live loadable
  module table (`refcnt`, `size`, `initstate` and a `parameters` directory), and is empty when no
  module is loaded.  `/sys/power/{state,disk}` is empty (no suspend/hibernate implementation);
* `/sys/dev/{char,block}/MAJ:MIN` links.

Attributes are generated on every read from the live network stack, block layer, CPU topology,
PCI config space, DRM/ALSA/USB presence, PMM memory map and devtmpfs table; nothing is fabricated
for an absent subsystem.
Attribute files are `0444` with `st_size = 4096`, directories `0555`, and class/device aliases
`0777` symlinks. `stat`/`statx` follow aliases unless `AT_SYMLINK_NOFOLLOW`, `O_NOFOLLOW` is
`ELOOP`, and a directory read is `EISDIR`. Block `dev` numbers use FerrumOS major 240 plus the block
layer's stable index. CPU `possible`/`present` are the online set because there is no CPU hotplug;
`offline`, `isolated` and `nohz_full` are empty. There is no writable sysfs, `uevent` trigger,
hotplug netlink, partition tree, full PCI/platform hierarchy or `/sys/class/leds`.

### 7.3 devtmpfs and evdev

`/dev` is a fixed synthetic devtmpfs with 19 nodes: `null`, `zero`, `full`, `random`, `urandom`,
`tty`, `console`, `/dev/ptmx` (also `/dev/pts/ptmx`), `event0..event5`, `/dev/dri/card0`,
`/dev/dri/renderD128`, `audio` and `audioctl`. Nodes are real VFS nodes with a device id but not
on-disk inodes; they cannot be created on FAT32 or FFS2. There is no udev, hotplug daemon, dynamic
`/dev/pts/N` directory entry (the PTY allocator is reached through `/dev/ptmx`) or per-device
permission/group policy beyond the fixed modes.

The six evdev nodes are a bounded Linux-input compatibility layer over the PS/2, virtio and USB HID
sources. Each device has a fixed 64-event ring and a monotonic sequence counter; each open
description tracks its next sequence, so two opens do not steal events. `EV_KEY`, `EV_REL`, `EV_ABS`
and `EV_SYN` are produced with `BTN_LEFT`/`RIGHT`/`MIDDLE` and `REL_X`/`REL_Y`/`ABS_X`/`ABS_Y`.
`EVIOCGVERSION`/`EVIOCGID`/`EVIOCGNAME`, `EVIOCGPHYS`/`EVIOCGUNIQ` (empty),
`EVIOCGPROP`/`EVIOCGKEY` (zero bitmap), `EVIOCGBIT`, `FIONREAD`, blocking/nonblocking reads and
`poll` work; other `EVIOC*` requests are `ENOTTY`. A reader more than 64 events behind skips the
overwritten prefix; there is no `SYN_DROPPED`, grab, hotplug uevent or libinput. `make test-evdev`
drives a virtio-tablet through QMP and checks key/rel/abs/FIONREAD/multi-open.

### 7.4 Netlink

`AF_NETLINK` supports only `NETLINK_ROUTE` with `SOCK_RAW` or `SOCK_DGRAM`, one 4096-byte dump reply
per request and a batch cap of 8 requests (8192-byte request buffer). `sendto`/`write` and
`sendmsg` queue requests; `recv`/`recvfrom` and `recvmsg` read the reply, with `recvmsg` reporting
`nl_pid` 0 and rejecting an empty iovec. `RTM_GETLINK`, `RTM_GETADDR`
and `RTM_GETROUTE` dumps are generated from the live interface, address and route tables; port IDs
are `0x4000_0000 | n`. There is no generic netlink, uevent, `NETLINK_KOBJECT_UEVENT` or multicast
subscription beyond group storage, so this is discovery support for tools such as `ip`, not udev
parity.

Evidence: `kernel/src/procfs.rs:45-190`, `kernel/src/sysfs.rs:1-60`,
`kernel/src/devfs.rs:54-90`, `kernel/src/evdev.rs:1-30`, `kernel/src/net.rs:6585-6640`,
`tests/linux/proc_probe.c`, `tests/linux/sysfs_probe.c`, `tests/linux/procsys_gate.c`
(`PROCSYS-SCHEDSTAT-OK`, `PROCSYS-CPUSET-OK`, `PROCSYS-SOCKINODE-OK`,
`PROCSYS-ASLR-OK`, `PROCSYS-SYSCLASSES-OK`), `make test-procsys`, `make test-evdev`.
The optional `tests/linux/proc_consumer.js` probe exercises the same files from a real
Node 22 runtime (`os.cpus`, `os.availableParallelism`, `os.totalmem` and `fs`), on the
Node 22 artifact image built by `tests/cli-agents/artifacts.py`; it is not part of
`make test-linux` because that artifact is a fetch, not an in-tree binary.

## 8. Credentials, permissions, capabilities and keyrings

Classic DAC credentials are per task: real/effective/saved/fs uid and gid, up to 16 supplementary
groups (`NGROUPS_MAX`) and a per-process umask. A task starts as root (uid/gid 0, umask 022).
`fork`/`clone` copy the block. `setuid`, `setgid`, `setreuid`, `setregid`, `setresuid`,
`setresgid`, `getresuid`, `getresgid`, `getgroups`, `setgroups`, `setfsuid`, `setfsgid` and `umask`
are live. set-ID calls broadcast to every live task of the thread group; `fsuid`/`fsgid` are
per-thread and are what the VFS checks. `setfsuid`/`setfsgid` always return the previous id (no
errno path) and allow a change when the new id matches real/effective/saved/fs or the thread has
`CAP_SETUID`/`CAP_SETGID`.

`execve` now performs the Linux set-ID transition after ELF validation and before installing the
new image: an executable S_ISUID sets euid/suid to the file uid (and fsuid), S_ISGID with the
group-exec bit sets egid/sgid (and fsgid), and the stack publishes the real/effective ids and
`AT_SECURE=1`. `no_new_privs` and a `nosuid` mount suppress both bits; a `#!` script never
elevates (the interpreter is not the exec target). Native spawn/exec implements the same
setuid/setgid rule for `/disk/bin/{su,passwd}` (04755). There are still no file capabilities in
exec, no `rootid`, and no `nosuid` inheritance from a parent mount namespace beyond the mount
record itself.

A native parent that calls `SYS_SPAWN_LINUX` now passes its own credential block, capability sets,
`no_new_privs` and seccomp chain into the Linux child instead of silently starting it as root.

VFS permission checks implement owner/group/other mode bits, sticky directories, root bypass
(execute still needs an x bit), ACL-based access when `system.posix_acl_access` is present, and a
corrupt ACL denies rather than falling back to mode bits. The initrd carries `/etc/passwd`,
`/etc/group` and `/etc/nsswitch.conf` with `passwd: files` / `group: files`; the default database
has `root` and `ferrum` (1000/1000). The writable FFS2 `/disk/etc` seed adds `/etc/shadow` (0600
root:root, Argon2id v19), `/etc/pam.d/*` data and `/etc/hostname`; `login`, `su` and `passwd`
authenticate against it. The PAM-shaped file is parsed by a bounded static evaluator; there is no
libpam ABI, `dlopen`, `.so` module, `pam_exec`, writable user DB beyond the seed or `/etc` bind
mount (`/etc` itself remains the read-only initrd).

Capabilities: `capget`/`capset` implement `_LINUX_CAPABILITY_VERSION_1/2/3` and the version-0
preferred-version write-back over five per-thread sets (effective, permitted, inheritable, bounding,
ambient) for the 41 Linux 6.x capabilities. `capget(pid)` reads another live Linux task with the
same real/effective uid (or as root) and reports `ESRCH` for a missing pid; `capset` targets only
the caller. `capset` enforces effective ⊆ permitted, inheritable growth only into
`P(inheritable) | P(permitted)`, and no growth without `CAP_SETPCAP` (`EPERM`). Sets are inherited
across `fork`/`clone` and recomputed at exec as a kernel without file capabilities does: euid 0
gets `P = E = bounding`, a non-root exec keeps only ambient, and the thread keyring is cleared.
The same state backs `PR_CAPBSET_READ`/`PR_CAPBSET_DROP`, `PR_CAP_AMBIENT`,
`PR_SET_KEEPCAPS`/`GET`, and `PR_SET_SECUREBITS`/`GET` (NOROOT, NO_SETUID_FIXUP, KEEP_CAPS,
NO_CAP_AMBIENT_RAISE and their locked bits). Exec applies KEEPCAPS for a setuid transition and
clears ambient; `/proc/<pid>/status` reports CapInh/Prm/Eff/Bnd/Amb, NoNewPrivs and Seccomp. The
VFS `AuthView` consults the live effective set through `vfs::set_capability_provider`, installed
once in `linux::init`, so `capset`-dropped DAC capabilities are enforced (synthetic views such as
`access(2)`'s real-uid credential use the classic fsuid/euid mapping instead of leaking the
caller's caps). There are no file capabilities, user namespaces or LSM; many other privileged
checks still test `euid == 0`.

Keyrings: `add_key`, `request_key` and `keyctl` run on a bounded static table with `user` and
`keyring` types. Limits are 64 keys globally, 32 keys and 16 KiB per uid (`EDQUOT`), a 64-byte
description, a 32767-byte payload, 32 links per keyring and a search depth of 8. Implemented
commands are `GET_KEYRING_ID`, `JOIN_SESSION_KEYRING`, `UPDATE`, `REVOKE`, `CHOWN`, `SETPERM`,
`DESCRIBE`, `CLEAR`, `LINK`, `UNLINK`, `SEARCH`, `READ` and `INVALIDATE`; the permission word uses
the real `KEY_POS_*`/`KEY_USR_*`/`KEY_GRP_*`/`KEY_OTH_*` layout and possession is computed from the
thread/process/session keyrings. `add_key` updates an existing `user` key in place, refuses keyring
cycles (`EDEADLK`) and non-keyring destinations (`ENOTDIR`). There is no
`logon`/`big_key`/asymmetric/trusted/encrypted type, no `/sbin/request-key` upcall, no
user/user-session/group/persistent keyrings, no key timeouts, and
`KEYCTL_INSTANTIATE`/`NEGATE`/`ASSUME_AUTHORITY`/`GET_SECURITY`/`CAPABILITIES` are `EOPNOTSUPP`.
The session keyring is keyed by session id, not per-cred, and process/thread keyrings are not
inherited across fork.

`prctl` supports `PR_SET_NAME`/`GET_NAME`, `PR_SET_DUMPABLE`/`GET_DUMPABLE` (0/1/2),
`PR_SET_NO_NEW_PRIVS`/`GET_NO_NEW_PRIVS`, capability bounding-set read/drop and ambient
raise/lower/read/clear. `PR_SET_PDEATHSIG`/`PR_GET_PDEATHSIG` are accepted and return 0 without
storing or delivering a parent-death signal; other commands are `EINVAL`.

xattrs: `setxattr`/`lsetxattr`/`fsetxattr`, `getxattr`/`lgetxattr`/`fgetxattr`,
`listxattr`/`llistxattr`/`flistxattr`, `removexattr`/`lremovexattr`/`fremovexattr` and the
`*xattrat` family are implemented on FFS2 only. The classic and `l*`/`f*` forms are directly
probed by `tests/fs/xattr_probe.c`; the four `*xattrat` numbers are live but currently have no
direct probe reference. FFS2 stores namespaced xattrs on disk through COW metadata, and
`system.posix_acl_access` mode synchronization is real; FAT32 returns `EOPNOTSUPP`, and
memfs/initrd have no xattr mount backend. The syscall layer caps a name at 255 bytes and a value
at 2048 bytes per call, which is smaller than Linux's 64 KiB xattr limit. `make test-ffs2` includes
the xattr/ACL crash and corruption matrix.

Evidence: `kernel/src/cred.rs`, `kernel/src/linux_abi/caps.rs`,
`kernel/src/linux_abi/keys.rs`, `kernel/src/vfs.rs:404-460, 592-623`,
`kernel/src/linux.rs:12740-13040, 13200-14400`, `tests/linux/perm_probe.c`,
`tests/linux/sec_probe.c`, `tests/linux/passwd_probe.c`, `tests/fs/ffs2_xattr_test.py`
(`make test-ffs2`).

## 9. seccomp

`seccomp(SECCOMP_SET_MODE_STRICT, 0, 0)` enables strict mode: only `read`, `write`, `_exit` and
`rt_sigreturn` dispatch; any other number kills the process with SIGKILL, which `wait4` reports as
`WIFSIGNALED`. Strict mode is inherited and preserved across exec.

`SECCOMP_SET_MODE_FILTER` installs a classic-BPF program after a bounded verifier: at most 4096
instructions, forward jumps only, 4-byte-aligned absolute loads inside the 64-byte `seccomp_data`,
and 16 words of scratch memory. A maximum of 32 programs and a chain depth of 32 are enforced.
`ALLOW`, `ERRNO`, `KILL_PROCESS`, `KILL_THREAD`, `TRAP`, `TRACE` (`ENOSYS` without a tracer), `LOG`
(allow, no audit backend) and `USER_NOTIF` (`ENOSYS`) are decoded; the most restrictive action wins.
An install requires `PR_SET_NO_NEW_PRIVS` or `CAP_SYS_ADMIN` in the effective set, otherwise
`EACCES`. Chains are refcounted, inherited by fork/vfork/clone, preserved across exec, and copied on
write so a child install cannot change the parent.

`SECCOMP_FILTER_FLAG_TSYNC` verifies that every live thread of the group shares the caller's chain
and mode, returns the diverging thread's TID (not an errno) when one does not, and otherwise
publishes the new chain to all of them. `TSYNC_ESRCH` is accepted only with `TSYNC` and kills the
diverging thread with SIGSYS. `NEW_LISTENER` has no listener-fd backend and returns `EOPNOTSUPP`, as
does `WAIT_KILLABLE_RECV`; a `USER_NOTIF` action installed without a listener resolves the syscall
to `ENOSYS` as on Linux. `SECCOMP_GET_ACTION_AVAIL` accepts flags 0 and a `u32` action pointer,
returning 0 for enforced actions and `EOPNOTSUPP` otherwise; `SECCOMP_GET_NOTIF_SIZES` reports the
real 80/24/64-byte structure sizes. `LOG` and `SPEC_ALLOW` are accepted as hints.

Evidence: `kernel/src/linux.rs:14438-15160`, `tests/linux/seccomp_probe.c`
(`SECCOMP-*` markers), `tests/linux/sec_probe.c` (`SEC-SECCOMP-OK`), `tests/linux/secabi_test.py`.

`SECCOMP_RET_TRAP` is Linux-compatible, which is what a real sandbox needs. The kernel builds a
Linux x86_64 `rt_sigframe` (8-byte `pretcode`, the 304-byte kernel `ucontext` with its 256-byte
`sigcontext`, a 128-byte `siginfo_t`, and a 512-byte legacy FXSAVE `_fpstate`) below the interrupted
`%rsp`, aligned so handler entry sees `%rsp % 16 == 8`. `siginfo_t` carries `si_code = SYS_SECCOMP`,
the filter's 16-bit `RET_DATA` in `si_errno`, and `si_call_addr` / `si_syscall` / `si_arch =
AUDIT_ARCH_X86_64`; `sigcontext.REG_RAX` holds the trapped syscall number and `REG_RIP` equals
`si_call_addr`. The handler runs with `%rax = 0` (Linux `x64_setup_rt_frame`) and rewrites
`sigcontext.REG_RAX` to emulate the call; `rt_sigreturn` restores the whole register file, the
`uc_sigmask` and the FXSAVE image, and that rewrite is what the interrupted syscall returns.
Delivery is `force_sig_info`-style: a SIGSYS that the **trapping thread** blocks or ignores is
reset to `SIG_DFL`, unblocked, and therefore fatal, so a sandbox cannot opt out of trap delivery.
A SIGSYS blocked only in a sibling is irrelevant because the mask is per thread. This is what
Gecko's `sandbox::Trap::SigSys` validates before it will emulate a brokered `openat`/`stat`.

Evidence: `kernel/src/linux.rs` (`seccomp_deliver_trap`, `build_sig_frame`, `sys_rt_sigreturn`),
`tests/linux/seccomp_sigsys_probe.c` (`SECCOMP-SIGSYS-*`), `tests/linux/sigmask_probe.c`
(`SIGMASK-*`), `tests/linux/abi_test.py`.

### 9.1 eBPF maps and socket-filter programs

`bpf(2)` is a bounded eBPF subsystem (`kernel/src/bpf.rs`), not a claim of Linux BPF parity.
`BPF_MAP_CREATE` supports `BPF_MAP_TYPE_ARRAY` and `BPF_MAP_TYPE_HASH`; every other map type,
map-in-map and BTF metadata is `EINVAL`. Map fds are ordinary refcounted file descriptions:
`dup`, `fork`/`CLONE_FILES`, `CLOEXEC` and close follow the generic fd table. An fd, a loaded
program and a socket attachment each hold one map reference, so closing the fd cannot pull a map
out from under a running program. `BPF_MAP_UPDATE_ELEM` implements `BPF_ANY`/`NOEXIST`/`EXIST`
(`EEXIST`/`ENOENT`/`E2BIG` as on Linux), array delete is `EINVAL`, `BPF_MAP_GET_NEXT_KEY` accepts a
NULL start key, and `BPF_MAP_FREEZE` makes later syscall updates `EPERM` and makes the verifier reject
a new program that writes the map; a program loaded before the freeze can still write a map value it
already holds (there is no BPF spin-lock/RW synchronization). Limits: 64 live maps, 256 KiB storage
per map, 4 MiB total, key <=64 bytes, value <=4096 bytes, 65536 entries.

`BPF_PROG_LOAD` accepts `BPF_PROG_TYPE_SOCKET_FILTER` only (other types are `EINVAL`). Programs are
limited to 4096 instructions and 8 distinct maps. The verifier is an acyclic-CFG dataflow pass:
register types are scalar/constant/context/map pointer/stack pointer/map-value pointer, forward
jumps only (backward jumps are rejected rather than analyzed as bounded loops), stack accesses are
bounded to the 512-byte frame, stack bytes must be written before they are read, map-value accesses
are bounded by the map's `value_size`, pointer arithmetic is restricted to constant add/sub, R10 is
read-only, and `BPF_EXIT` requires a scalar R0. Helper calls are checked against an allowlist
(`map_lookup_elem`, `map_update_elem`, `map_delete_elem`, `ktime_get_ns`, `get_prandom_u32`,
`get_smp_processor_id`, `get_current_pid_tgid`, `get_current_uid_gid`, `skb_load_bytes`); unknown
helpers are `EINVAL`, verifier type/bounds failures are `EACCES`, malformed instructions are
`EINVAL`, and `log_buf` receives a truncated best-effort log.

There is an interpreter and no JIT. `BPF_PROG_TEST_RUN`/`BPF_PROG_RUN` runs a socket filter over
`data_in` (the packet view starts at the UDP header), honors `repeat` (1..1000), returns `retval`,
`duration`, `data_out` and `ctx_out`, and updates `run_cnt`/`run_time_ns` in `bpf_prog_info`.
`BPF_OBJ_GET_INFO_BY_FD` reports real map/program type, id, sizes, name, tag (a checksum, not the
SHA-1 Linux uses), translated instruction length, map ids and translated instructions.

The real attach path is `SO_ATTACH_BPF` on an AF_INET/AF_INET6 UDP socket. The filter runs when a
matching datagram is enqueued; a return of 0 drops it, a return smaller than the UDP header-plus-
payload length truncates it to that many bytes, and a larger value accepts it unchanged. This is
the same verdict shape as a Linux socket filter at the transport layer. TCP attach, cgroup/trace/
XDP attachment, `SO_ATTACH_FILTER` (classic-BPF attach on sockets), map-in-map, per-CPU maps, BTF,
tail calls, spin locks, user-ring buffers and `BPF_LINK_CREATE` are not implemented and return the
Linux unsupported/`EINVAL` error instead of faking success.  There is no
`CAP_BPF`/`CAP_SYS_ADMIN` gate on `bpf(2)`: any task that can issue the syscall can create maps and
load this program type.  Evidence: `tests/linux/bpf_probe.c` (`BPF-*` markers), `make test-bpf`
(BIOS + UEFI).

## 10. Time, timers and administrative calls

Wall time comes from the CMOS RTC, cached at first use and advanced by the 1 ms PIT;
`CLOCK_REALTIME` and the file timestamps use it, and `CLOCK_MONOTONIC` is uptime. `clock_gettime`,
`gettimeofday`, `time`, `clock_getres`, `nanosleep`, `clock_nanosleep`, `settimeofday` and
`clock_settime` (root, `CLOCK_REALTIME` only) are live. `adjtimex` and `clock_adjtime` implement a
bounded software NTP clock: `ADJ_SETOFFSET` steps, `ADJ_OFFSET`/adjtime slews at 500 ppm,
`ADJ_FREQUENCY` applies a scaled-ppm correction, and error/status/TAI fields are stored; there is no
PLL, PPS, leap-second or tick reprogramming, and `ADJ_TICK` is `EINVAL`. `clock_adjtime` is
`EOPNOTSUPP` for monotonic/CPU clocks and `EINVAL` for unknown ids.

POSIX timers: `timer_create`/`settime`/`gettime`/`getoverrun`/`delete` use a 16-slot process-owned
table. `CLOCK_REALTIME` and `CLOCK_MONOTONIC` (and coarse/alarm variants) are supported;
`CLOCK_PROCESS_CPUTIME_ID` and `CLOCK_THREAD_CPUTIME_ID` are `EINVAL`. `SIGEV_SIGNAL` queues the
requested standard signal without a `sigev_value` payload and `SIGEV_NONE` advances without a
signal; other notification modes are `EOPNOTSUPP`. `TIMER_ABSTIME`, one-shot and interval timers
work; overrun counts skipped expirations. Timers are not inherited by fork, are disassociated by
exec, and are dropped at leader reap; a 17th live timer is `EAGAIN`. `alarm`, `getitimer` and
`setitimer` share the clock bases. `ITIMER_REAL` queues SIGALRM; `ITIMER_VIRTUAL`/`ITIMER_PROF`
count the thread group's `cpu_ticks`. FerrumOS does not split user and kernel time, so `ITIMER_PROF`
observes the same total as `ITIMER_VIRTUAL`; `times` reports all ticks as `utime`, `stime` is zero
and `cutime`/`cstime` are not accumulated.

Administrative calls:

| Call | Behavior |
| --- | --- |
| `syslog` | reads the 16 KiB console dmesg ring (`READ`, `READ_ALL`, `READ_CLEAR`, `SIZE_UNREAD`, `SIZE_BUFFER`); `CLEAR` and `CONSOLE_*` are `ENOSYS`; non-root may read all and query the size |
| `quotactl`/`quotactl_fd` | real command/type/device validation, then `ENOSYS` because no FerrumOS superblock has quota operations (the Linux no-`s_qcop` result); no on-disk quota tree |
| `reboot` | validates both magics, requires root, implements `RESTART`/`RESTART2`/`POWER_OFF` through ACPI/8042 after a sync, `HALT` disables interrupts and halts; `CAD_ON/OFF`, `KEXEC`, `SW_SUSPEND` are `ENOSYS` |
| `chroot` | per-process lexical root; see §3.6 |
| `ioprio_set`/`ioprio_get` | Linux class/level encoding, `PROCESS`/`PGRP`/`USER`, raw/effective readback, RT root requirement; compatibility state only (no block I/O scheduler) |
| `statmount`/`listmount` | read-only mount-table queries: unique slot ids, parent, superblock dev/magic/flags, attributes, `fs_type`/`mnt_root`/`mnt_point`, `EOVERFLOW`, `LSMT_ROOT`, resume-after-`param` |
| `getrlimit`/`setrlimit`/`prlimit64` | `RLIMIT_NOFILE` live (1024/65536); `RLIMIT_STACK` fixed at 8 MiB soft/hard and not enforced (the mapped stack is 2 MiB); other resources `EINVAL` |
| `sysinfo`, `getrusage`, `times` | live memory/task counts and PIT/CPU-tick times |
| `wait4`/`waitid` | reap children; `wait4` reads its fourth argument (`rusage`) from the x86_64 syscall register r10, not r8, and fills it from the child's final counters |
| `getrandom` | kernel CSPRNG; `GRND_NONBLOCK` handled, `GRND_RANDOM` treated as urandom |
| `ustat` | decodes the 32-bit `new_encode_dev` `st_dev`, resolves it through the live mount table and fills `f_tfree`/`f_tinode` from statfs; `EINVAL` for an unknown device |
| `acct` | BSD process accounting to a VFS file: `CAP_SYS_PACCT`, truncate on enable, one 64-byte `struct acct` per process exit with live CPU/RSS/I/O/fault counters; `AFORK`/`ACORE` are not tracked |
| `iopl`/`ioperm` | per-task saved IOPL and an 8193-byte TSS I/O permission bitmap installed on context switch; `CAP_SYS_RAWIO` to raise access, `EINVAL` past port 65535 |
| `modify_ldt` | per-task bounded LDT (8192 descriptors, lazy allocation) with read/write/read-default and `entry_number == -1` allocation; no i386 compat mode, and `set_thread_area`/`get_thread_area` remain x86_64 `sys_ni_syscall` |
| `pivot_root` | `CAP_SYS_ADMIN`; `new_root` must be a live mount point and `put_old` a directory beneath it; grafts namespace aliases and remaps existing entries; not a VFS mount-tree move |

The mount-construction fd API is bounded: `open_tree`/`fspick` return
generation-tagged handles for a live mount, `mount_setattr` changes the
`RDONLY`/`NOSUID`/`NOEXEC` policy bits the VFS enforces (with `AT_RECURSIVE`
walking child mounts), and `open_tree_attr` applies the same atomic attribute
set to a non-`CLONE` handle. `fsopen`/`fsconfig` name one of the block
filesystem types, accept `source=` plus the three policy flags and validate a
`FSCONFIG_CMD_CREATE` against the on-disk format; `fsmount` builds a real
detached mount object and `move_mount` publishes it at an empty directory in
the initial mount namespace. `open_tree(OPEN_TREE_CLONE)`, live-mount moves,
bind mounts and mount-tree propagation remain `EOPNOTSUPP` because the flat
VFS has no mount-tree object. See §12.1.

x86-64-v4 startup: `enable_xsave` now enables XCR0 bits 5..7 (opmask,
ZMM_Hi256, Hi16_ZMM) when CPUID leaf 0xD advertises the AVX-512 group and
sizes the per-task XSAVE image at 4 KiB, so a static glibc built for x86-64-v4
(CachyOS/Arch glibc 2.40+; the reproduced image was 2.44) no longer takes
`#UD` in `_dl_aux_init` before `main`.  QEMU 8.2 TCG does not advertise
AVX-512, so `avx512probe` reports `AVX512-SKIP` there; the end-to-end check is
`tests/linux/glibc_modern_probe.c` on AVX-512 hardware.

Evidence: `kernel/src/linux.rs:11422-11700, 15300-15420, 22500-24100`,
`kernel/src/linux_abi/admin.rs`, `tests/linux/timer_probe.c`, `tests/linux/admin_probe.c`,
`tests/linux/time_probe.c`.

## 11. File metadata and timestamps

`stat`, `lstat`, `fstat`, `newfstatat` and `statx` fill `atime`/`mtime`/`ctime` from the mounted
filesystem, not from a VFS cache:

| Filesystem | atime/mtime/ctime source | `utimensat` persistence |
| --- | --- | --- |
| memfs (`/`, `/tmp`, `/etc`) | RAM node metadata | in-memory |
| initrd | boot time | `EROFS` |
| FFS2 rw | inode `atime_ns`/`mtime_ns`/`ctime_ns` | one COW metadata commit |
| FAT32 | one DOS write time, 2 s resolution, interpreted as UTC | rewrites the 32-byte directory entry in place; atime/ctime dropped |
| devtmpfs | 0 | permission-checked no-op |

FFS2 stores nanoseconds but the syscall layer accepts whole seconds and reports `tv_nsec = 0`;
`utimensat` advances `ctime`. `statx` always sets `STATX_MNT_ID` from the live mount table and
advertises `STATX_BTIME` with a nonzero `stx_btime` only when the filesystem really records a birth
time; FFS2 is the format that does, from its on-disk inode `btime_ns`, while FAT32/memfs/ext4/
devtmpfs report no btime and set no bit. Reads never update atime (no relatime policy); atime changes only at
create and through `utimensat`. Pre-epoch seconds clamp to zero; invalid `tv_nsec`, `UTIME_NOW` and
`UTIME_OMIT` combinations are `EINVAL`. Permission follows Linux `setattr_prepare`: root bypasses
DAC, explicit timestamps require ownership (legacy `utime` accepts write permission),
`UTIME_NOW`/`UTIME_OMIT` accept owner or write permission, and a read-only mount or initrd file is
`EROFS`. `utimensat`, `futimens` (including `AT_EMPTY_PATH`) and legacy `utime`, `utimes`,
`futimesat` are implemented; `AT_SYMLINK_NOFOLLOW` is accepted and symlink timestamps work on
memfs/FFS2 (FAT32 has no symlinks).

Evidence: `kernel/src/linux.rs:4000-4300`, `tests/linux/utime_probe.c`,
`tests/linux/statx_probe.c`, `make test-linux` (host `ffs2-read` verifies the on-disk FFS2 timestamp
after QEMU exits).

## 12. Syscall coverage matrix

`tests/linux/syscall-matrix.tsv` is generated from executable sources, not prose:
`kernel/src/linux_abi/numbers.rs` (the table), the live `linux_syscall_dispatch` match in
`kernel/src/linux.rs` (dispatch and handler) and direct syscall references in `tests/linux/*.c`
(probe column). `tests/linux/required-syscalls.txt` is the 100-call host headless-Firefox checklist.
`make test-linux` runs `python3 tests/linux/syscall_matrix.py --check`, so the TSV cannot silently
go stale. Regenerate with `python3 tests/linux/syscall_matrix.py`.

Current summary (386 table entries):

| Metric | Count |
| --- | --- |
| Named x86_64 numbers in the table | 386 |
| Numbers with a live dispatch arm | 368 |
| Numbers whose dispatch is `ENOSYS` | 18 |
| Numbers referenced directly by a probe | 386 (every table row) |
| Calls in the 100-call required-headless checklist | 100 |

Every table row now has a direct probe reference; no live arm is untested. The
`make test-abi-matrix` gate asserts this exact 386/368/18 summary, rejects a live row without a
probe, and runs `tests/linux/abi_matrix_probe.c` plus `tests/linux/enosys_probe.c` on BIOS and
UEFI.

Every required-headless call has a dispatch arm. "Live" means "has an arm", not "matches Linux": 6
arms are explicit classifications that return `ENOSYS` or `EOPNOTSUPP` after real argument
validation (`map_shadow_stack` and the removed module numbers
`create_module`/`get_kernel_syms`/`query_module`), and `quotactl`/`quotactl_fd` validate then
return the Linux no-quota-superblock `ENOSYS`. `perf_event_open`, `bpf`, `userfaultfd`,
protection keys, Landlock, `memfd_secret` and the LSM attribute calls are no longer in this
class: each has a bounded implementation, documented in §12.6/§12.7. The TSV `notes` column
records the narrow contract for every bounded call and is the authoritative per-call summary.

The 18 numbers whose dispatch is `ENOSYS`, grouped:

| Group | Numbers |
| --- | --- |
| Removed / `sys_ni_syscall` | `uselib`, `_sysctl`, `nfsservctl`, `getpmsg`, `putpmsg`, `afs_syscall`, `tuxcall`, `security`, `vserver`, `epoll_ctl_old`, `epoll_wait_old`, `uretprobe`, `set_thread_area`, `get_thread_area` |
| Removed module numbers | `create_module`, `get_kernel_syms`, `query_module` |
| uprobes (`CONFIG_UPROBES=n`) | `uprobe` |

Every one of these is exercised by `tests/linux/enosys_probe.c`, which asserts `ENOSYS` and not
`EINVAL`/success. Five of them (`create_module`/`get_kernel_syms`/`query_module` and
`epoll_ctl_old`/`epoll_wait_old`) have explicit dispatch arms that return `ENOSYS`; the other 13
fall through the default. `init_module`/`finit_module`/`delete_module` are a real bounded module
loader (below), and `sysfs(2)`, `lookup_dcookie(2)`, both kexec calls, fanotify and swapon/swapoff are live. The six NUMA calls, the four mount-handle calls and the former
filesystem-context/new-syscall block are now live: the NUMA family is a single-node
implementation (`set_mempolicy` stores a per-address-space mode, `get_mempolicy` returns it, node
masks naming anything but node 0 are `EINVAL`, `move_pages` fills per-page
`-ENOENT`/`-EINVAL` statuses, and the `CAP_SYS_NICE` gates are real); `open_tree`/`fspick`/
`mount_setattr` operate on generation-tagged mount handles; `fsopen`/`fsconfig`/`fsmount`/
`move_mount` implement the bounded context-to-detached-mount path; `mseal` has real per-VMA seal
state; `openat2` has a component-tracking resolver; `listns`, `fchroot`, `rseq_slice_yield`,
`file_getattr`/`file_setattr` and `open_tree_attr` are live. `tests/linux/numa_probe.c`,
`tests/linux/mountapi_probe.c` and `tests/linux/syscall_next_probe.c` exercise them.

### 12.1 syscall-next contract (2026-11-29)

The Linux 6.x/7.x syscalls added in this milestone are not stubs. Their exact bounds:

* **`openat2`** validates the 24-byte `open_how`, rejects unknown flag/resolve bits with `EINVAL`,
  and uses a node-tracking resolver for `RESOLVE_NO_XDEV` (mount-id change → `EXDEV`),
  `RESOLVE_NO_SYMLINKS` (any symlink component → `ELOOP`), `RESOLVE_BENEATH` (absolute path or
  absolute symlink target or `..` past the dirfd → `EXDEV`) and `RESOLVE_IN_ROOT` (dirfd is the
  root; absolute targets restart there and `..` clamps). `RESOLVE_NO_MAGICLINKS` rejects
  `/proc/<pid>/{fd/N,exe,cwd,root}` with `ELOOP`; the procfs open path has no other magic links.
  `RESOLVE_CACHED` is accepted as a hint because VFS metadata lookup is synchronous. Paths under
  synthetic procfs/sysfs are still opened through the legacy path path when no component-tracking
  flag is used; with a tracking flag they resolve through the VFS and synthetic files are not
  addressable, an honest limitation rather than a silent success. `O_CREAT` creates through the
  resolved parent node, not by re-resolving text.
* **`mseal`** has one `sealed` bit per VMA. `flags != 0`, unaligned `addr`, zero `len` or overflow
  is `EINVAL`; a hole is `ENOMEM`; an already-sealed VMA is `EPERM`. `mprotect`, `munmap`,
  `mremap`, `MAP_FIXED` and `MADV_DONTNEED`/`FREE`/`REMOVE` check the bit first and return
  `EPERM`; other advice is still allowed. `fork` copies the bit through the VMA table and `exec`
  drops it with the old address space.
* **`membarrier`** reports `QUERY=0x3ff` and implements `GLOBAL`, `GLOBAL_EXPEDITED`
  (`FLAG_CPU` only for CPU 0), the registered private commands, and `GET_REGISTRATIONS`.
  Registration is per address space (copied by `fork`, cleared by `exec`); an unregistered
  `PRIVATE_EXPEDITED*` command is `EPERM`. Ring-3 execution is pinned to one CPU and x86 TSO
  orders user memory, so the barrier is a real compiler/CPU fence with no cross-CPU IPI claim.
* **`fsopen`/`fsconfig`/`fsmount`/`move_mount`** implement a bounded new-mount-API path:
  a context names `ffs2`/`fat32`/`ext4`/`exfat`/`ntfs` (`CAP_SYS_ADMIN`, unknown type `ENODEV`);
  `source=` and `ro`/`nosuid`/`noexec` are accepted; `FSCONFIG_CMD_CREATE`/`CREATE_EXCL`
  validate the block volume, its detected format and that it is not already mounted, then move
  the context to `CREATED`; `fsmount` creates a real detached mount object (one use,
  `FSMOUNT_CLOEXEC`, `MS_RDONLY`/`MS_NOSUID`/`MS_NOEXEC`), and `move_mount` publishes it at an
  empty directory in the initial mount namespace. Closing an unattached fsmount handle destroys
  the object. `SET_BINARY`/`SET_PATH`/`SET_FD`/`RECONFIGURE` are `EOPNOTSUPP`; parameters after
  CREATE are `EBUSY`. `open_tree(OPEN_TREE_CLONE)` and live-mount moves remain `EOPNOTSUPP`
  because the flat VFS has no mount-tree object. `open_tree_attr` without `CLONE` applies the
  same atomic `mount_attr` rules to the live mount; `CLONE` is `EOPNOTSUPP`.
* **`file_getattr`/`file_setattr`** validate `FILE_ATTR_SIZE_VER0` (24 bytes), the two `AT_*`
  flags, `AT_EMPTY_PATH` and path resolution. No VFS inode has immutable/append/project/extent
  attributes: `file_getattr` reports a zeroed structure (an accurate report, not a capability
  claim) and `file_setattr` accepts an all-zero request as a no-op but returns `EOPNOTSUPP` for
  any non-zero attribute.
* **`listns`** implements the 32-byte `ns_id_req` rules (size, spare words, type mask, owner and
  cursor pagination) and enumerates live mount/UTS/PID/IPC records with stable kind-tagged IDs.
  There is no user namespace, so any `user_ns_id` other than 0/`LISTNS_CURRENT_USER` is `EINVAL`;
  non-root callers see only their current namespaces.
* **`rseq_slice_yield`** returns 0: `rseq` is CPU-id registration only, no slice extension has
  ever been granted. **`fchroot`** takes a live VFS directory fd, `flags == 0`, requires
  `CAP_SYS_CHROOT`, and sets the same lexical per-process root as `chroot` without re-resolving
  the pathname. It still shares `chroot`'s absolute-symlink escape and rename limitations.
* **`membarrier`/`mseal` are not classified gaps any more.** The remaining no-op block is the
  18 entries above (removed/config-out only).

### 12.2 kexec, dcookie and sysfs contracts (2026-11-30)

These three calls are no longer blanket `ENOSYS`; each has a real, bounded implementation and a
live guest gate.

* **`kexec_file_load`/`kexec_load`** stage a FerrumOS ELF64 `ET_EXEC` kernel
  (`EM_X86_64`, entry exactly `0x01000000`) in the reserved 48..80 MiB kernel window. The image
  must have only 4 KiB-aligned, non-overlapping `PT_LOAD` segments, the first at 16 MiB, a total
  span of at most 31 MiB (leaving the 512 KiB boot stack below the 48 MiB staging area), and the
  `FerrumOS-kexec-image-v1` signature in a loadable  segment. `CAP_SYS_BOOT` is required. `kexec_file_load` reads the ELF from a read-only regular
  descriptor and accepts `KEXEC_FILE_UNLOAD` and `KEXEC_FILE_NO_INITRAMFS`; a kernel command
  line, a real initrd or `KEXEC_FILE_ON_CRASH` is refused (`EINVAL`/`EOPNOTSUPP`), not silently
  ignored. `kexec_load` accepts the same ELF as one `kexec_segment` whose `mem` is
  `0x01000000`; raw multi-segment Linux images and bzImage are `ENOEXEC`.
  `reboot(LINUX_REBOOT_CMD_KEXEC)` flushes file data, stops the LAPIC timer, INITs every AP,
  clears PCI bus mastering, installs a private 0..1 GiB identity map plus a ring-0 GDT and a
  halt-everything IDT in the staging window, clears NX on the current Linux-task PML4 leaf that
  maps the copied trampoline (that window is otherwise supervisor NX data), copies the image to
  16 MiB and jumps with a copied
  `BootInfo`/memory map. The new kernel performs a complete `vmm`/`pmm`/device/scheduler boot;
  the gate requires a second banner, a second `boot complete`, four re-brought-up CPUs and a
  clean ACPI shutdown. Crash-kernel reservations, signing/verification policy and physical
  hardware validation remain absent.
* **`lookup_dcookie(2)`** implements the pre-6.7 ABI (Linux 6.7 removed the number): a fixed
  64-entry registry records a VFS node index and generation, `CAP_SYS_ADMIN` is required, and
  lookup resolves the *current* path with `vfs::path_string`, so a rename is visible. Unknown,
  stale or reused cookies return `EINVAL` (the Linux `do_lookup_dcookie` answer; also the
  documented `lookup_dcookie(2)` error, not the `ENOENT` one might expect), a short user buffer
  is `ERANGE`, a bad pointer is `EFAULT`. Cookies are opaque monotonic ids, never kernel
  pointers. FerrumOS has no OProfile driver, so the in-kernel producer is the `dcookie add
  <path>` shell diagnostic (the equivalent of `get_dcookie`); the guest probe registers, renames
  and then looks the cookie up.
* **`sysfs(2)`** is real with `CONFIG_SYSFS_SYSCALL=y` (the upstream default and the tested host
  configuration). Option 1 returns the index of a name, option 2 copies the NUL-terminated name
  for an index, option 3 returns the count; unknown names/indices/options are `EINVAL`. The list
  is the eight types the tree actually knows: `proc`, `tmpfs`, `devtmpfs`, `ferrumfs2`,
  `fat32`, `ext4`, `exfat`, `ntfs`. `uselib`, `_sysctl`, `nfsservctl`, `getpmsg`, `putpmsg`,
  `afs_syscall`, `tuxcall`, `security`, `set_thread_area`, `get_thread_area`,
  `epoll_ctl_old`, `epoll_wait_old` and `vserver` have no `syscall_64.tbl` implementation and
  stay `ENOSYS`.

**uprobe/uretprobe parity.** `syscall_64.tbl` numbers 335 (`uretprobe`, Linux 6.11) and 336
(`uprobe`, Linux 6.18) are *not* the tracefs/perf_event_open user-probe ABI: they are no-argument
trampoline helpers accepted only when the kernel installed a uprobe trampoline mapping. A normal
userspace call to 335 raises `SIGILL` (with `CONFIG_UPROBES=y` and a trampoline present) and 336
returns `-EPROTO`; both are `ENOSYS` when `CONFIG_UPROBES=n`. This kernel reports the 6.1-era
table (where neither number exists) and has no uprobes infrastructure, so `ENOSYS` is the
correct comparable answer, proven by `tests/linux/enosys_probe.c`. There is no synthetic success
and no invented ABI.

Evidence: `make test-kexec` on 2026-11-30 boots the stripped build ELF on BIOS with four vCPUs,
prints the dcookie rename/current-path round-trip, both loaders, `KEXEC-PROBE-OK`,
`KEXEC-PROBE-REBOOTING`, `kexec: handing off 17703 KiB image; quiescing 3 AP(s)`, then a second
`FerrumOS kernel 0.1` banner with `handoff @ 0x3007000`, a second `boot complete`,
`4 CPU(s) online`, a working second shell and an ACPI poweroff; the gate prints
`KEXEC-GATE-PASS`. The first attempt exposed a real bug in this design: the Linux task PML4 maps
the 48 MiB staging window NX, so the trampoline fetch faulted at RIP/CR2 `0x03000000` after the
APs were INITed. The final path clears NX on the current PML4 leaf, invalidates it with `invlpg`,
then enters the copied blob; the transcript above is from the fixed build. The matrix is
regenerated by `tests/linux/syscall_matrix.py`. Focused runs of `admin_probe.c`,
`fileabi_probe.c` and `enosys_probe.c` on the same build printed `ADMIN-OK`, `FILEABI-OK` and
`ENOSYS-OK` (the admin probe now expects `reboot(KEXEC)` without an image to return `EINVAL`).

### 12.3 fanotify notification-class contract (2026-11-29)

`fanotify_init`/`fanotify_mark` (300/301) are live for Linux's **notification class**, not as a
stub that returns success:

* `fanotify_init` accepts `FAN_CLASS_NOTIF` with `FAN_CLOEXEC`/`FAN_NONBLOCK`/`FAN_REPORT_TID`.
  `event_f_flags` accepts any access mode plus
  `O_APPEND`/`O_CLOEXEC`/`O_LARGEFILE`/`O_NOATIME`/`O_NONBLOCK`/`O_SYNC`/`O_DSYNC`; the
  open-only `O_DIRECT`/`O_DIRECTORY`/`O_NOFOLLOW`/`O_CREAT` are `EINVAL` (verified against
  Linux 7.0). Groups are a fixed table of 32; a 33rd returns `ENOSPC`.
* `fanotify_mark` supports inode marks (default) and `FAN_MARK_MOUNT` scope, `ADD`/`REMOVE`/
  `FLUSH`, `DONT_FOLLOW`/`ONLYDIR`, and `FAN_MARK_IGNORED_MASK`/`IGNORED_SURV_MODIFY`. Mount
  marks require `CAP_SYS_ADMIN`. Marks are a fixed table of 256. Normal and ignored mask
  bits are independent on one mark (an ignore mask can be added to an existing mark, and either
  set removed separately); removing a missing mark is `ENOENT`. `FAN_MARK_FLUSH` accepts the
  same mask/pathname arguments as Linux, where both are documented as ignored. Inode marks
  store the VFS node generation, so a recycled node slot cannot retarget a stale mark; the
  mark table slot itself is reclaimed by `REMOVE`, `FLUSH` or group close; a mark whose inode
  was unlinked can no longer match a recycled slot and is reclaimed by `FLUSH`/group close.
  Mount marks are keyed by the live mount id (no mount generation exists), so an unmount
  followed by id reuse is not revoked automatically.
* Delivered events are `FAN_ACCESS`, `FAN_MODIFY`, `FAN_OPEN`, `FAN_CLOSE_WRITE` and
  `FAN_CLOSE_NOWRITE`. A directory event additionally needs `FAN_ONDIR`; an inode mark on a
  directory sees events for its immediate children only with `FAN_EVENT_ON_CHILD`. While queued,
  events for the same object and pid merge into one record whose mask is the union, as Linux's
  `fanotify_merge` does. A non-`SURV_MODIFY` ignore mask is cleared by the next `FAN_MODIFY`
  event on the object; `FAN_MARK_IGNORED_SURV_MODIFY` keeps it. The per-group ring holds 128
  events; when it fills, the next read yields one `FAN_Q_OVERFLOW` record with `fd = FAN_NOFD`.
* `read(2)` returns `struct fanotify_event_metadata` records (`event_len` 24, `vers` 3,
  `metadata_len` 24, `mask`, `fd`, `pid`). The event descriptor is installed in the reading
  task and names the watched object; the reported pid is the triggering tgid (`tid` with
  `FAN_REPORT_TID`). A blocking read sleeps and returns `EINTR` on a signal; `FAN_NONBLOCK`
  returns `EAGAIN`. `poll(2)` reports `POLLIN` while events or an overflow are pending. Event
  descriptors never generate further fanotify events for their own open/read/write/close, so a
  listener cannot loop on itself.
* **Permission boundary.** `FAN_CLASS_CONTENT`/`FAN_CLASS_PRE_CONTENT` return `EOPNOTSUPP`
  (after the Linux `CAP_SYS_ADMIN` `EPERM` check) and `*_PERM` mask bits return `EINVAL`.
  FerrumOS does not deliver permission events and has no allow/deny response path; accepting a
  content group would let a listener believe it gates file access while every access proceeded.
  That fake gate is deliberately absent.
* **Report-mode boundary.** `FAN_REPORT_FID`/`DIR_FID`/`NAME`/`TARGET_FID`/`PIDFD`/`MNT` and
  `FAN_REPORT_FD_ERROR` return `EOPNOTSUPP`: no FerrumOS filesystem implements exportfs file
  handles, and there is no pidfd-per-event or mount-id record. `FAN_UNLIMITED_QUEUE`/
  `FAN_UNLIMITED_MARKS`/`FAN_ENABLE_AUDIT` are also `EOPNOTSUPP` (fixed tables, no audit
  backend). `FAN_MARK_FILESYSTEM` is `EOPNOTSUPP`; mount marks are the whole-subtree scope.
  `FAN_MARK_EVICTABLE`/`FAN_MARK_IGNORE`/`FAN_MARK_IGNORE_SURV` are also `EOPNOTSUPP`
  (the old per-bit ignore mask above is the supported form).
  Other valid event bits (`FAN_CREATE`, `FAN_DELETE`, `FAN_MOVED_*`, `FAN_ATTRIB`,
  `FAN_OPEN_EXEC`, `FAN_RENAME`, `FAN_FS_ERROR`) are `EOPNOTSUPP` at mark time rather than
  accepted and silently dropped.
* **Observation boundary.** Events are generated by user file operations (`open`, `read`,
  `write`, the last close of a description) from both the Linux and native ABIs on regular
  files and directories, so a Linux monitoring daemon also sees native shell file traffic.
  Kernel-internal VFS reads (ELF loading, page-cache fill, `/proc` generation), synthetic
  `/proc`, `/sys` and `/dev` opens, and `O_PATH` opens are not reported;
  truncate/ftruncate/fallocate/chmod changes are not reported because only the read/write class
  is observed. This is a bounded M1 limitation, not Linux parity.

Evidence: `tests/linux/fanotify_probe.c` (real file and mount marks, child/ignore marks, poll,
merge-defeating overflow (distinct objects), event descriptors and every refusal above) is injected and run by
`tests/linux/syscall_next_test.py` on BIOS and UEFI through `make test-syscall-next`.

### 12.4 Why the remaining config-out calls stay `ENOSYS`

The numbers below are not stubs waiting for an ABI handler; each group is
missing a kernel facility, and returning success would claim a capability the
kernel cannot honour.  Protection keys, Landlock, `memfd_secret` and the LSM
attribute calls used to be in this group; they are live facilities now and are
documented in §12.6, with the CPUID-gated `ENOSYS` answer retained only for a
CPU without PKU and for a boot where the secret-memory pool could not be
created.

* **Uprobes (`uprobe`, `uretprobe`, `CONFIG_UPROBES=n`).**  A ring-3 `#BP` has no
  uprobe dispatch, per-address-space probe registry, int3 patching, single-step
  handling, return trampoline or out-of-line instruction emulator.  The 6.1-era
  table this kernel reports has no 335/336 numbers; Linux accepts those numbers
  only from a kernel-installed trampoline.  `tests/linux/enosys_probe.c` proves
  the `ENOSYS` answer.
* **Removed and `sys_ni_syscall` numbers (`uselib`, `_sysctl`, `nfsservctl`,
  `getpmsg`/`putpmsg`, `afs_syscall`, `tuxcall`, `security`, `vserver`,
  `set_thread_area`/`get_thread_area`, `epoll_ctl_old`/`epoll_wait_old`,
  `create_module`/`get_kernel_syms`/`query_module`).**  x86_64 Linux itself
  answers `ENOSYS` here (`sys_ni_syscall`, the removed sysctl, or the removed
  module numbers); returning `EINVAL` or success would diverge from the kernel
  this ABI targets.  The live module loader (`init_module`/`finit_module`/
  `delete_module`), swap, kexec, `sysfs(2)`, `lookup_dcookie(2)` and fanotify are
  documented in §12.2, §12.3, §12.5 and the swap contract above.

Evidence: `make test-syscall-next` on 2026-11-30 passed BIOS and UEFI with
`SYSCALL-NEXT-OK`, `FANOTIFY-OK events=15`, `ENOSYS-OK` and
`SYSCALL-NEXT-GATE-PASS`; the swap gate and `make test-modules` cover the newly
live calls.  The matrix is regenerated by `tests/linux/syscall_matrix.py`.

### 12.4.1 Reconciling the 47-ENOSYS objective (2026-12-02)

The "47 ENOSYS" figure in the older objective is a historical measurement, not a
current one.  `git show 8608c6d9:tests/linux/syscall-matrix.tsv` records
**379 table entries, 332 live, 47 ENOSYS**.  The current tree records
**386 entries, 368 live, 18 ENOSYS**, and the 29-row difference is accounted for:

* **30 of the 47 now have real handlers**: `ustat`, `sysfs`, `modify_ldt`,
  `pivot_root`, `acct`, `swapon`, `swapoff`, `iopl`, `ioperm`, `init_module`,
  `delete_module`, `lookup_dcookie`, `mbind`, `set_mempolicy`,
  `get_mempolicy`, `migrate_pages`, `move_pages`, `fanotify_init`,
  `fanotify_mark`, `finit_module`, `kexec_load`, `kexec_file_load`,
  `open_tree`, `move_mount`, `fsopen`, `fsconfig`, `fsmount`, `fspick`,
  `mount_setattr` and `set_mempolicy_home_node`.
* **17 of the 47 remain**, and Linux 6.18's `uprobe` (336) was added to the
  table as a further ENOSYS row: `47 - 30 + 1 = 18`.
* **Seven rows were added to the table**: six live calls (`open_tree_attr`,
  `file_getattr`, `file_setattr`, `listns`, `rseq_slice_yield`, `fchroot`)
  plus the ENOSYS `uprobe` number, so the table grew from 379 to 386.

The 18 are exactly the upstream x86_64 `sys_ni_syscall`/config-out set, not
unfinished work:

* `arch/x86/entry/syscalls/syscall_64.tbl` (v6.18) gives `uselib` (134),
  `create_module` (174), `get_kernel_syms` (177), `query_module` (178),
  `nfsservctl` (180), `getpmsg` (181), `putpmsg` (182), `afs_syscall` (183),
  `tuxcall` (184), `security` (185), `set_thread_area` (205),
  `get_thread_area` (211), `epoll_ctl_old` (214), `epoll_wait_old` (215) and
  `vserver` (236) with **no handler entry**, i.e. `sys_ni_syscall` on x86_64;
  `_sysctl` (156) is the explicit `sys_ni_syscall` line.  `uselib` remains
  `COND_SYSCALL(uselib)` in `kernel/sys_ni.c`, but x86_64 never wires it.
* `uretprobe` (335) and `uprobe` (336) are `COND_SYSCALL(...)` entries under
  `CONFIG_UPROBES`: with that config off they resolve to `sys_ni_syscall`; with
  it on they are kernel-trampoline helpers, not a general userspace ABI.  This
  kernel reports the 6.1-era table (where neither number exists) and has no
  uprobe registry, int3 patching or return trampoline, so `ENOSYS` is the
  comparable answer.  No removed or obsolete number was turned into a fake
  success.

Evidence: `tests/linux/enosys_probe.c` asserts `ENOSYS` for all 18 numbers on
BIOS and UEFI; the objective's 47-row list and the current 18-row list are
reproducible from the two TSV revisions above.

### 12.4.3 The 18-row ENOSYS proof, re-measured 2026-12-04

The claim "the 18 are exactly upstream `sys_ni_syscall`" is checked three ways,
and none of the checks is prose:

1. **The host's authoritative table.** `/usr/include/x86_64-linux-gnu/asm/
   unistd_64.h` (Linux 7.0) defines all sixteen pre-6.11 numbers:
   `__NR_uselib 134`, `__NR__sysctl 156`, `__NR_create_module 174`,
   `__NR_get_kernel_syms 177`, `__NR_query_module 178`,
   `__NR_nfsservctl 180`, `__NR_getpmsg 181`, `__NR_putpmsg 182`,
   `__NR_afs_syscall 183`, `__NR_tuxcall 184`, `__NR_security 185`,
   `__NR_set_thread_area 205`, `__NR_get_thread_area 211`,
   `__NR_epoll_ctl_old 214`, `__NR_epoll_wait_old 215`, `__NR_vserver 236`.
   Every one of those numbers is a `-` row in
   `arch/x86/entry/syscalls/syscall_64.tbl` (or the explicit
   `sys_ni_syscall` for `_sysctl`), so x86_64 Linux answers `ENOSYS`.
   `uselib` is `COND_SYSCALL(uselib)` in `kernel/sys_ni.c` but x86_64 never
   wires it; `create_module`/`get_kernel_syms`/`query_module` were removed in
   2.6; `set_thread_area`/`get_thread_area` are i386-only;
   `epoll_ctl_old`/`epoll_wait_old` were removed in 2.6.
2. **The table is complete.** A machine cross-check of every `__NR_*` in the
   host header against `kernel/src/linux_abi/numbers.rs` shows no host number
   missing from the FerrumOS table. The only extra numbers are newer than the
   host header (`mseal`, `setxattrat`..`fchroot`, and 335/336).
3. **The guest answers `ENOSYS`, not `EINVAL` or success.**
   `tests/linux/enosys_probe.c` calls each number and asserts
   `r == -1 && errno == ENOSYS`, printing `ENOSYS-OK` only when all 18 pass.
   `make test-linux` runs it and `make test-abi-matrix` additionally pins the
   exact 18-element set in `abi_matrix_test.py` (`ENOSYS_ROWS`), so the matrix
   cannot silently acquire a nineteenth row or lose one.

`uretprobe` (335) and `uprobe` (336) are `COND_SYSCALL` entries under
`CONFIG_UPROBES`; with the config off they are `sys_ni_syscall`, and with it on
they are kernel-trampoline helpers rather than a userspace ABI. This kernel has
no uprobe registry, int3 patching or return trampoline, so `ENOSYS` is the
comparable answer. No removed or obsolete number was turned into a fake
success.

### 12.4.4 Syscall-parity semantics gate (2026-12-04)

A dispatch row can be live and still return a placeholder; the matrix counts
arms, not behaviour. `tests/linux/syscall_parity_probe.c` (injected by
`make test-linux`) asserts the semantics of the calls this milestone touched,
each against the Linux answer rather than "did it return 0":

* `MADV_DONTFORK`: a forked child must fault (SIGSEGV) on the range;
  `MADV_DOFORK` restores inheritance. `MADV_WIPEONFORK`: the child reads a
  fresh zero page while the parent keeps its data; `MADV_KEEPONFORK` restores
  inheritance. Markers `PARITY-DONTFORK-OK child-faults`,
  `PARITY-DOFORK-OK child-inherits`, `PARITY-WIPEONFORK-OK child-zeroed`,
  `PARITY-KEEPONFORK-OK child-inherits`.
* `MREMAP_DONTUNMAP` without `MAYMOVE`, or with a changed length, is `EINVAL`;
  the real move keeps the source mapped, splits source/destination (writing
  one does not change the other) and returns a different address.
  `PARITY-DONTUNMAP-FLAGS-OK`, `PARITY-DONTUNMAP-LEN-OK`,
  `PARITY-DONTUNMAP-OK moved-and-split`.
* `statx` reports `STATX_BTIME` with a nonzero `stx_btime` on FFS2, not in the
  future and not after `ctime`; `STATX_MNT_ID` is the same for two paths on
  one mount and differs for `/tmp`. `PARITY-BTIME-OK sec=…`,
  `PARITY-MNTID-OK id=…`.
* `MADV_POPULATE_READ/WRITE` on `PROT_NONE` is `EINVAL` and on an unmapped
  hole is `ENOMEM`. `PARITY-POPULATE-NEG-OK`, `PARITY-POPULATE-HOLE-OK`.
* `linkat(fd, "", ..., AT_EMPTY_PATH)` links the descriptor's object and both
  names share an inode. `PARITY-LINKAT-EMPTY-OK ino=…`.
* `F_SEAL_EXEC`/`MFD_NOEXEC_SEAL` block a later `fchmod` that adds an execute
  bit (`EPERM`) but still allow a `PROT_EXEC` mapping of an already
  executable object; `MFD_NOEXEC_SEAL` starts at exactly seal word `0x20`
  and stays sealable, `MFD_EXEC` starts unsealed and `fchmod` succeeds.
  `PARITY-SEAL-EXEC-OK`, `PARITY-MFD-NOEXEC-OK seals=20`.
* `copy_file_range` follows Linux 5.19's same-filesystem rule: a
  memfd↔file copy is `EXDEV`, memfd→memfd (one object class) copies with the
  explicit in/out offsets advancing. `PARITY-CFR-XDEV-OK`.
* `rseq` validation is `EINVAL` (bad flags, misaligned area, short length)
  and a second registration on an already-registered thread is `EINVAL`;
  `sched_getcpu()` reads the live area. `PARITY-RSEQ-ERR-OK`,
  `PARITY-RSEQ-OK`.
* `tee`/`vmsplice` accept every defined splice hint bit (`0x1..0x8`) and
  reject undefined bits (`>=0x10`); `tee` `NONBLOCK` is `EAGAIN` only on an
  empty source. `PARITY-TEE-FLAGS-OK`, `PARITY-VMSPLICE-FLAGS-OK`.
* `sched_setattr` util-clamp round-trips through `sched_getattr`
  (`PARITY-UCLAMP-OK min=… max=…`), and `min > max` with both flags is
  `EINVAL`; `procabi_probe.c` also asserts the round-trip.
* `process_madvise` on a hole is `ENOMEM`, asserted by `procabi_probe.c`.
* `sync_file_range` rejects a negative offset and an offset+length past the
  signed `loff_t` range with `EINVAL`, asserted by `fileabi_probe.c`.

The probe's negative cases are what make it useful: "accept the flag and
return 0" fails `PARITY-DONTFORK-OK` (the child would still read the page) and
`PARITY-DONTUNMAP-OK` (the source would be unmapped). `make test-linux`
requires the final `PARITY-OK` and exit 0, and `tests/linux/abi_test.py` treats
`PARITY-FAIL`/`PARITY-FAILED` as a hard failure.

### 12.4.2 Probe coverage and the two real gaps the audit found

`tests/linux/abi_matrix_probe.c` gives the 97 live rows that previously had no
direct probe a semantic exercise (file/memory primitives, credentials, process
groups/sessions, `tgkill`/`rt_sigreturn`, `futex`, `ptrace`, clocks/timerfd,
AF_UNIX `listen`/`accept`/`accept4`, `sendmmsg`/`recvmmsg`, `mq_getsetattr`,
the `*at` family, the classic and 6.13 xattr blocks, the poll family, inotify
and `execveat`).  It asserted, and the audit fixed, two calls that were live
dispatch rows but not honest implementations:

* **`sigaltstack`** returned 0 without storing a stack.  It now has a real
  per-thread `stack_t` (base/size/flags), enforces `MINSIGSTKSZ`, reports
  `SS_ONSTACK` from the live user SP, refuses a change while active with
  `EPERM`, switches `SA_ONSTACK` frames, writes `ucontext.uc_stack` and
  restores it on `rt_sigreturn`; `SS_AUTODISARM` disables the stack for the
  handler and restores it on return.
* **`execveat`** ignored its `dirfd` and `flags` registers and treated the
  call as `execve(path)`.  It now resolves dirfd-relative paths,
  implements `AT_EMPTY_PATH` for a named descriptor (`fexecve`), returns
  `ELOOP` for `AT_SYMLINK_NOFOLLOW` on a symlink, and keeps the normal exec
  pipeline.  An unlinked `AT_EMPTY_PATH` descriptor is `ENOENT` because there
  is no inode-level exec yet; that is a named limitation, not a fake success.

`make test-abi-matrix` builds both probes, injects them into a scratch FFS2
image, boots BIOS and UEFI, and asserts `ABI-MATRIX-OK`, the eight
`ABIMAT-GROUP-OK` markers, `ABI-MATRIX-EXEC-OK`, `ENOSYS-OK`, an exit status of
0 and the exact matrix counts.

### 12.5 Loadable kernel modules (2026-11-29)

`init_module`, `finit_module` and `delete_module` run a real bounded loader
(`kernel/src/module.rs`), not a `CONFIG_MODULES=n` stub. `create_module`,
`get_kernel_syms` and `query_module` stay `ENOSYS` because those numbers are
`sys_ni_syscall` on x86_64 Linux.

**Image ABI.** ELF64 `ET_REL`, `EM_X86_64`, little-endian. Allocated sections
must be `PROGBITS` or `NOBITS`; `.text`/`SHF_EXECINSTR` becomes RX, non-writable
alloc sections become R+NX, writable sections and `.bss` become RW+NX. TLS,
constructor arrays, W+X sections and unknown relocation types are rejected.
Relocations are limited to `R_X86_64_NONE/64/PC32/PLT32/32/32S/PC64`; undefined
symbols resolve only through the kernel export table. `.modinfo` must contain
`name=` (55 bytes, `[A-Za-z0-9_-]`) and `vermagic=6.1.0-ferrum` (`finit_module`
with `MODULE_INIT_IGNORE_VERMAGIC` skips the latter); `version=` is stored and
reported. The module must export global `int fmod_init(void)` and
`void fmod_exit(void)` in executable text. Parameters are bounded
`key=value` tokens exposed by `fmod_param_get`, not typed descriptors.

**Exports.** `fmod_log`, `fmod_alloc`/`fmod_free` (kernel heap, 1 MiB cap),
`fmod_uptime_ms`, `fmod_param_get`, `fmod_chardev_register`/
`fmod_chardev_unregister`, plus the freestanding `memcpy`/`memmove`/`memset`/
`memcmp`/`bcmp`/`strlen` helpers. A module registers one or more `/dev` char
devices with a C `fmod_fops` table (`open`/`release`/`read`/`write` in module
text); reads/writes bounce through a 4 KiB kernel buffer. Every successful
open increments the module refcount, and `delete_module` returns `EBUSY`
(`EWOULDBLOCK` with `O_NONBLOCK`) while it is nonzero. `O_TRUNC` forced unload
is `EOPNOTSUPP`. Load/unload is `CAP_SYS_MODULE`; a failed init unregisters its
devices and frees the image, and unload calls `fmod_exit`, removes leftover
owned devices, zeroes and frees the pages.

**Memory and reporting.** Images come from a boot-allocated 16 MiB arena below
1 GiB; its identity-map 2 MiB leaves are split at boot and shared with every
Linux PML4 so the active mapping enforces RX/RW+NX per page. `/proc/modules`
reports `name size refcount deps state address`; `/sys/module/<name>/` exposes
`refcnt`, `size`, `initstate`, and `parameters/<key>`. There is no signature
verification, GPL-only export split, symbol versioning/CRC, compressed-module
support, per-module allocator, module hotplug or physical-hardware claim.
Module code runs with full kernel privilege and may panic the kernel. Test:
`make test-modules` builds `modules/fmodtest.c`, `modules/fmodbad.c` and
`modules/fmodfail.c`, loads the real device module, exercises `/dev/fmodtest`,
verifies the busy/unload refcount boundary, the unknown-symbol rejection and
the failed-init cleanup, and proves `/dev/fmodtest` and both `/proc`/`/sys`
entries disappear after unload.

### 12.6 perf_event_open contract (2026-12-01)

`perf_event_open` is a **counting-only** implementation, not a promise of perf ring-buffer
parity. `kernel/src/perf.rs` keeps a bounded 256-event table plus 256 inherited-child shadows.

* **Software events.** `PERF_TYPE_SOFTWARE` accepts task-clock, cpu-clock, page-faults,
  minor/major page faults, context switches and CPU migrations. Per-task values come from
  `Task.user_ticks`/`sys_ticks`, `min_flt`/`maj_flt`, `nvcsw`/`nivcsw` and the scheduler's
  migration counter; per-CPU values come from the live `PerCpu` tick/switch/fault counters.
  Clock resolution is the real 1 kHz PIT tick split (1 ms), not a synthetic high-resolution
  clock. Alignment/emulation faults and DUMMY are accepted and read zero, as on x86 Linux;
  BPF-output and cgroup-switch software events return `EOPNOTSUPP` because no producer exists.
* **Formats and ioctls.** `PERF_FORMAT_TOTAL_TIME_ENABLED`, `TOTAL_TIME_RUNNING`, `ID`,
  `GROUP` and `LOST` are implemented; short reads return `ENOSPC`. `ENABLE`, `DISABLE`,
  `RESET`, `PERIOD` and `ID` work, with `PERF_IOC_FLAG_GROUP` applying to every group member.
  Groups are bounded at 16 members and must share one task/CPU target. Poll is valid but a
  counting event has no samples, so it never reports readable.
* **Lifetime.** `PERF_FLAG_FD_CLOEXEC`, dup/fork descriptor sharing, exec close and event
  release are wired through the shared fd table. `inherit=1` creates bounded child shadows for
  software events, including grandchildren; a reaped task's shadow is frozen before slot reuse.
  Hardware inheritance and CPU-wide inheritance are `EOPNOTSUPP`.
* **Hardware events.** CPUID leaf 0xA is consulted and fixed counter 0 is exercised during
  boot. With no PMU (QEMU TCG reports version 0) `PERF_TYPE_HARDWARE`, `PERF_TYPE_RAW`,
  `HW_CACHE` and `BREAKPOINT` requests return `ENOENT`, the Linux no-PMU answer; no counts are
  invented. On a CPU that passes the self test, architectural cycles/instructions/ref-cycles
  use fixed counters and the bounded GP whitelist (cache references/misses, branches, bus
  cycles) uses `IA32_PERFEVTSEL`/`IA32_PMC`; per-task counters accumulate and reprogram on the
  BSP context switch, CPU-wide counters stay armed. `HW_CACHE` and `BREAKPOINT` remain
  `ENOENT` because their encodings are not implemented. This path has **no hardware validation**
  in this workspace (the host and QEMU TCG both expose no PMU), so it is not claimed as tested.
* **No sampling.** `mmap` of a perf descriptor returns `EOPNOTSUPP`; no `PERF_RECORD_SAMPLE`,
  `PERF_RECORD_LOST`, overflow interrupt, watermark, frequency mode, tracepoint, breakpoint,
  BPF-output or cgroup-filter ring exists. `perf` should treat this as a counting-only kernel.

Evidence: `tests/linux/perf_probe.c` via `make test-perf` on BIOS and UEFI. It proves counters
advance/freeze/reset, formats/groups/inheritance, CLOEXEC/exec lifetime, exact `EINVAL`/`ESRCH`/
`EBADF`/`ENOENT` validation, mmap `EOPNOTSUPP`, and the TCG no-PMU `ENOENT` answer.
### 12.7 Protection keys, Landlock, secret memory and LSM attributes (2026-12-01)

**Protection keys.** `pkey_alloc`, `pkey_free` and `pkey_mprotect` are live when
CPUID.7.0:ECX.PKU reports the feature and CR4.PKE can be set (checked on the
boot CPU and again on each AP).  The allocation bitmap is per address space
(`VmaSpace::pkeys`, keys 1..15; key 0 is the reserved default), so CLONE_VM
threads share it, `fork` copies it and `exec` starts empty.  PKRU is per thread:
`fork`/`clone` inherit the live register, `exec` installs Linux's
`init_pkru_value` (`0x55555554`, keys 1..15 access-disabled), and the scheduler
saves/restores the register with RDPKRU/WRPKRU on every context switch.
`pkey_mprotect` puts the 4-bit key in the leaf PTE (bits 59..62) and stores it
in the VMA so a demand-fault page gets the same key; `mprotect` preserves the
key.  `pkey_alloc` applies the requested `PKEY_DISABLE_*` rights to the calling
thread, 15 keys exhaust with `ENOSPC`, and key 0/unallocated frees are
`EINVAL`.  A CPU without PKU keeps the `CONFIG_ARCH_HAS_PKEYS=n` `ENOSYS`
answer instead of handing out unusable keys.  Execute-only pkeys, XSAVE-managed
PKRU and `init_pkru` tuning are not implemented.  `make test-pkeys` proves
allocation/free, validation, a real PKRU `#PF` and recovery, fork inheritance,
exec reset and exhaustion on BIOS and UEFI.

**Landlock.** `landlock_create_ruleset` advertises ABI version 2 (filesystem
access through `TRUNCATE`) and returns an anonymous O_CLOEXEC ruleset
descriptor.  `landlock_add_rule` accepts `LANDLOCK_RULE_PATH_BENEATH` with an
O_PATH directory parent, validates that `allowed_access` is a non-empty subset
of the ruleset's handled bits (`ENOMSG` for empty, `EINVAL` for unhandled,
`EBADF` for a non-O_PATH/bad parent, `ENOTDIR` for a file) and pins the VFS
node.  `landlock_restrict_self` requires `no_new_privs` (`EPERM`), snapshots
the ruleset into an immutable layer and stacks it on the calling thread; layers
are inherited by fork/clone, preserved by exec and ANDed.  The VFS enforces
`EXECUTE`, `READ_FILE`/`WRITE_FILE`/`READ_DIR` at open/exec,
`REMOVE_FILE`/`REMOVE_DIR`, `MAKE_*`, `REFER` and `TRUNCATE` (with the
`WRITE_FILE` fallback for a layer that does not handle truncate), denying with
`EACCES`.  Network-port/namespace/capability scoping, `LANDLOCK_ADD_RULE_QUIET`
and device ioctls are rejected, not emulated.  `make test-landlock` proves the
rule validation, VFS denials, fork/exec inheritance and two-layer stacking.

**Secret memory.** `memfd_secret` creates a descriptor backed by an 8 MiB
physical pool reserved at boot from below 1 GiB.  The pool's 2 MiB identity
leaves are split and the 4 KiB leaves are cleared from the kernel direct map;
every Linux PML4 built afterwards shares that leaf table (and therefore has no
alias), and `fork`/`clone` reject secret leaves (`VM_DONTCOPY`).  Kernel access
to a secret page is only through a per-CPU, supervisor-only scratch window that
is mapped with interrupts disabled for the duration of one copy, mirroring
Linux's temporary `kmap` access rather than a permanent alias.  `ftruncate`
sizes the object (shrink while mapped is `EBUSY`, beyond the pool is `ENOSPC`),
`read`/`write`/`pread`/`pwrite` copy through the scratch window, `mmap` requires
`MAP_SHARED` and a range inside the object, `MAP_PRIVATE` is `EINVAL`, and
pages survive the last descriptor close while a mapping exists.  `O_CLOEXEC`
is honored.  Limits: 8 MiB pool, 64 objects, no huge pages and no
`F_SEAL_*` semantics beyond the descriptor size.  `make test-secretmem` proves
round-trips, mapping flags, pool exhaustion, shrink/close semantics, fork
non-inheritance, data survival across `close` and `O_CLOEXEC` across exec.

**LSM attributes.** There is no stacked-LSM framework, so the active module id
list is empty.  `lsm_list_modules` uses Linux's size-pointer contract, writes
back the required size (zero) and returns zero modules; a missing size pointer
is `EFAULT`.  `lsm_get_self_attr` validates the attribute id, size pointer and
`LSM_FLAG_SINGLE` shape, writes back a zero size, and reports `ENODATA`
because the registry has no provider (Linux's empty-hook default is
`EOPNOTSUPP`; this kernel documents the no-data answer).  `lsm_set_self_attr`
validates flags, the 40-byte `lsm_ctx` header and its `len`/`ctx_size` fields,
then reports `EOPNOTSUPP`.  `make test-lsm` covers the size/flag/attribute
error classes and the no-provider answers.

Evidence (2026-12-02): `make test-facilities` on BIOS and UEFI prints
`PKEY-OK`, `PKEY-EXEC-OK`, `SECRETMEM-OK`, `SECRET-EXEC-OK`, `LSM-OK`,
`LANDLOCK-OK`, `LANDLOCK-EXEC-OK` and `FACILITY-OK`; `make test` passes 36/36
cases on BIOS and UEFI; `make test-linux` passes the Linux ABI, security and
IPC suites with `SEC-PROBE-OK`; and `make verify` passes 21/21 image checks.  None of these is a Linux-parity claim:
the ranges above are the whole implemented contract.  The explicit non-claims
are: synthetic procfs/sysfs/devtmpfs descriptors are not path-rule checked (they
are not VFS nodes); the PKRU is left as the task programmed it while in the
kernel, exactly like Linux, so a task that disables the default key 0 breaks
its own syscalls; secret pages are a fixed 8 MiB reserve, are never swapped and
are not covered by `F_SEAL_*`; and there is no LSM stacking, no
`/proc/self/attr` bridge and no network/capability Landlock scopes.

## 13. Explicit gaps

Ordered by what blocks real applications first. None of these is a Linux parity claim.

1. **VM/reclaim maturity.** Bounded FFS2-file swap and anonymous reclaim exist, but there
   is no swap partition/readahead, no general reverse map, no dirty-page eviction and no
   writeback daemon. The ELF loader reads the whole image eagerly and rejects
   anything over 8 MiB, so a large `libxul` cannot load yet. No `MAP_HUGEPAGE`/`MAP_SYNC`,
   `MADV_HUGEPAGE`/`COLLAPSE`, protection keys (`pkey_*`), `memfd_secret`,
   `landlock` or CET shadow stacks (`map_shadow_stack`). `mseal` now has real VMA seal state.
   `userfaultfd` is a bounded missing-mode implementation for fully mapped
   private anonymous ranges
   (`UFFDIO_API`/`REGISTER`/`UNREGISTER`/`COPY`/`ZEROPAGE`/`WAKE`, pagefault queue and
   `THREAD_ID`; no WP/minor/poison/move/continue, no fork/remap/remove/unmap events,
   no shmem/hugetlb and no cross-mm copy).
   See `MEMORY.md`.
2. **Sandbox and namespaces.** No user, network, cgroup or time namespace. No seccomp listener
   fd or user-notification delivery, no audit log, no LSM. Mount namespaces expose a private
   alias tree that absolute symlinks can escape; `/proc/*/mounts` is not namespace-aware.
   The mount-construction fd API is bounded: `fsopen`/`fsconfig`/`fsmount` create a detached
   object from a real block filesystem and `move_mount` publishes it at an empty directory in the
   initial namespace; `open_tree(OPEN_TREE_CLONE)`, live-mount moves, bind mounts and mount-tree
   propagation remain `EOPNOTSUPP`. `pivot_root` is a bounded namespace-alias graft; `chroot`
   and the fd-based `fchroot` are lexical roots with absolute-symlink and rename limitations;
   `listns` sees only the four implemented namespace records; `open_tree_attr` is live only
   without `CLONE`.
3. **Process model.** No full PID namespace (no init reaping/kill-on-init, no per-namespace
   `/proc`), no `PIDFD_THREAD`, no pidfd ioctls, no `clone3` `set_tid`/`cgroup`/non-`SIGCHLD`
   exit signals, no namespace flags through `clone`/`clone3`. `ptrace` is a bounded subset (no
   seize, single-step, regsets, hardware breakpoints or fork/clone events); `perf_event_open`
   now has a bounded counting implementation (§12.6). `rseq_slice_yield` is live but always 0 because no time-slice extension is
   granted. `file_getattr` reports no inode attributes (all zero) and `file_setattr` refuses any
   non-zero attribute with `EOPNOTSUPP`.
4. **Signals.** No `SA_RESTART`/restart blocks, no `SI_TIMER` or page-fault detail in
   `siginfo`, and thread-directed sends share one process queue. `sigaltstack` and
   `SA_ONSTACK` are real (base/size/flags, `SS_ONSTACK`, `SS_AUTODISARM`, frame switch and
   `uc_stack` restore); a nested signal while already on the alternate stack continues on the
   current stack. `SECCOMP_RET_TRAP` delivers the full
   Linux `SYS_SECCOMP` `siginfo` plus a real `ucontext_t`/FXSAVE frame (section 9).  The
   scheduler keeps a 4 KiB XSAVE image and enables AVX-512 XCR0 state when the CPU
   advertises it, but the signal frame itself is still the 512-byte legacy FXSAVE area: no
   `UC_FP_XSTATE`/XSAVE extended area, so a handler written for AVX-512 `xstate` sees the
   legacy subset. `PR_SET_PDEATHSIG` is implemented (set/get plus delivery at parent exit,
   cleared by exec and a reparenting fork).
5. **Scheduling.** Ring-3 tasks are BSP-pinned to CPU 0; no RT/deadline scheduler, no full CFS
   weight, no cross-CPU balancing or Linux-task SMP. `nice` maps to a coarse bucket.
6. **IPC bounds.** Every IPC object table is a fixed machine-wide array rather than a
   per-process, RAM-derived limit (§13.1). Current sizes: 128 AF_UNIX endpoints, 64 SysV
   objects of each kind, 64 mqueues, 16 POSIX timers, 32 signalfd, 32 pidfd, 8 inotify
   instances, 256 epoll instances of 128 watches, 256 eventfd and 256 timerfd. eventfd,
   timerfd and epoll slots are reclaimed on last close. No SysV `IPC_INFO`/`*_INFO`; no
   mqueue filesystem or `SIGEV_THREAD`. io_uring lacks
   SQPOLL/IOPOLL, chains, `POLL_UPDATE_*` re-arming, multishot polls, provided buffers and
   worker offload. AF_UNIX has no `SCM_PIDFD` or credential namespace mapping.
7. **Filesystem metadata.** xattrs and POSIX ACLs are FFS2-only; the syscall layer caps names at
   255 B and values at 2048 B; FAT32/memfs have no xattr backend. No quotas, file
   handles/exportfs or dnotify; fanotify is notification-class only (§12.3), and
   `O_TMPFILE`/`O_DIRECT` are not supported. `statx` has no DIO-alignment attributes and
   reports no btime on formats that do not store one (FFS2 does; §11). `truncate`/`creat`
   and `mknod` exist, but `mknod`
   only creates regular files (no device/FIFO/socket inodes).
8. **Networking.** IPv4 is the primary external family; IPv6 has loopback,
   link-local NDP/SLAAC and a bounded external slirp path, but no DHCPv6/MLD/AAAA/dual-stack.
   There is no Linux netlink VLAN configuration or link-state event group, 64 sockets and
   backlog 4, no raw/packet sockets, and netlink is read-only `NETLINK_ROUTE`.
   Kernel-shell `vlan add|del|list` is not exposed as a Linux ABI. `recvmmsg` ignores its timeout. See `NETWORKING.md`.
9. **Security posture.** No KPTI. Linux ASLR M1 randomizes stack/mmap/PIE/`ld.so`
   within bounded ranges; native images stay fixed and static `ET_EXEC` stays at `0x400000`.
   No stack canaries, KASLR, vDSO randomization or full `mmap_rnd_bits` parity. No file
   capabilities, no LSM, no libpam ABI/dlopen and no user namespaces. Set-ID exec,
   securebits, ambient capabilities and login/su/passwd with shadow/Argon2id are
   implemented; the serial console still starts as an unauthenticated root shell. Keyrings
   are a subset. See `SECURITY.md`.
10. **ABI surface.** The 18 `ENOSYS` numbers above comprise 15 no-arm entries and the three
    explicit `ENOSYS` arms for the removed module numbers; they exclude subcommand-level
    `ENOSYS`/`EOPNOTSUPP` gaps.  The matrix is a dispatch contract, not semantic completeness. The 14 classified error arms and the narrow contracts are in §12;
    `ioctl` is a driver-specific subset (console, PTY, evdev, DRM/KMS, audio), not a generic
    Linux ioctl range.

### 13.1 Machine-wide fixed tables

These tables are **global to the kernel**, not per-process. Linux scales the equivalent
limits from RAM or makes them per-user/per-process; here one application can therefore
starve every other one, and the caller sees a `clone(2)`/`open(2)`-class `errno` that most
programs treat as fatal. The Firefox e10s work found three that a normal browser window
exhausts, which is why they are listed with the measured evidence.

| Table (`file:constant`) | Size | Exhausted call → errno |
| --- | --- | --- |
| `sched.rs:MAX_TASKS` (`vmm.rs` follows) | 320 | `clone`/`clone3` → `ENOMEM` |
| `linux.rs:EVENTFD_MAX` | 256 | `eventfd2` → `EMFILE` |
| `linux.rs:TIMERFD_MAX` | 256 | `timerfd_create` → `EMFILE` |
| `linux.rs:EPOLL_MAX` | 256 | `epoll_create1` → `EMFILE` |
| `linux.rs:EPOLL_ENTRIES` (per object) | 128 | `epoll_ctl(ADD)` → `ENOSPC` |
| `pipe.rs:MAX_PIPES` | 4096 | `pipe2` → `ENFILE` |
| `unix_socket.rs:MAX_ENDPOINTS` | 2048 | `socket(AF_UNIX)`/`socketpair` → `ENOMEM` |
| `net.rs:MAX_SOCKETS` | 1024 | `socket(AF_INET)` → `ENOMEM` |
| `inotify.rs:MAX_INSTANCES` | 64 | `inotify_init1` → `EMFILE` |
| `linux.rs:POSIX_TIMER_MAX` | 256 | `timer_create` → `EAGAIN` |
| `linux.rs:SIGNALFD_MAX` | 256 | `signalfd4` → `EMFILE` |
| `pidfd.rs:MAX_PIDFDS` | 256 | `pidfd_open` → `EMFILE` |
| `locks.rs:MAX_RECORD_LOCKS` / `MAX_FLOCK` | 128 / 64 | `fcntl(F_SETLK)` → `ENOLCK` |
| `linux.rs:AIO_MAX_CONTEXTS` | 64 | `io_setup` → `EAGAIN` |
| `io_uring.rs:MAX_RINGS` | 64 | `io_uring_setup` → `ENOMEM` |
| `sysv_ipc.rs:MAX_SHM`/`MAX_SEM`/`MAX_MSG`/`MAX_ATTACH` | 256/256/256/1024 | `shmget`/`semget`/`msgget` → `ENOSPC` |
| `mqueue.rs:MAX_QUEUES` | 256 | `mq_open` → `ENOSPC` |
| `memfd.rs:MAX_MEMFDS` | 256 | `memfd_create` → `ENOMEM` |
| `pty.rs:MAX_PTYS` | 256 | `open("/dev/ptmx")` → `ENXIO` |
| `mount.rs:MAX_MOUNTS` | 8 | `mount` → `ENOSPC` |
| `drm.rs:MAX_DRM_CLIENTS` | 64 | DRM master/auth → `ENOSPC` |
| `audio.rs:MAX_CLIENTS` | 32 | `open("/dev/audio")` → `EBUSY` |
| `vfs.rs:MAX_NODES` | 1024 | create/mkdir → `ENOSPC` |

Measured evidence for the three fixed here (Firefox 160.0.1, q35/TCG, 2 GiB guest):

* `MAX_TASKS`: 124 of 128 slots live (UI + socket + RDD + forkserver), so the content
  process's `clone` failed with `linux: fork create_user_frame failed free=1600364 KiB` —
  1.5 GiB still free, so not memory. Gecko dereferenced the failed thread's null result and
  the content process died as a zombie (`ps` `state=5`), which is why the multi-process page
  never painted. Raising the table to 320 made `make test-firefox-window` report 60 sandboxed
  tasks (was 58) with a live `Web Content` process; see `COMPAT.md`.
* `EVENTFD_MAX`: `eventfd2` returned `EMFILE` (`nr=290 errno=24`) during content startup.
* `EPOLL_MAX`/`EPOLL_ENTRIES`: one epoll instance per Gecko IPC/event-loop thread, each
  watching its transport pair plus every worker signal pipe.

The `Epoll.hot` bitmap widened to `u128` with `EPOLL_ENTRIES`: `1u16 << i` silently aliased
every slot past 15, so the entry count and the bitmap width must move together.

#### Object ids are `u16`, not `u8`

Every table above returns a slot index that is stored in `fdtable::OpenFile::pipe` and
handed to `install_kind(kind, id, ...)`/`release_kind(kind, id)`. That id used to be a
`u8`, which made **256 a hard ceiling for every one of these tables at once** — independent
of the nominal per-table constant. `EVENTFD_MAX = 256` therefore sat exactly on the edge
(valid indices 0..=255) and could not be raised further, and `MAX_PIPES`,
`MAX_ENDPOINTS`, `MAX_SOCKETS` and the rest were pinned well below their listed values by
the same width. The id (and `OpenFile::pipe`) is now `u16`; the `kind` discriminator stays
a `u8` because it is a small enum, not an index. That is what lets the caps above exceed
255. Two consequences worth recording:

* `pipe::Watch.id`, `unix_socket::Endpoint::{peer,dgram_peer,pending}`,
  `net::Socket::{parent,queue}`, `io_uring::Setup.id` and `drm` dmabuf ids were widened
  with the id they carry. `net::Socket`'s 96 KiB + 24 KiB rings moved to lazily allocated
  boxes so `MAX_SOCKETS = 1024` does not cost 120 MiB of `.bss`.
* `pidfd::MAX_PIDFDS` is exactly 256, which still fits the `u8` slot index that file keeps;
  the Linux ABI narrows with `pidfd_slot()` at the boundary instead of widening a table that
  another stream owns.
* `net::SOCKET_TABLE_MAX` stays 64: it bounds the *diagnostic snapshot* arrays the shell
  builds on a 64 KiB kernel stack, not the live socket table. Scaling it with `MAX_SOCKETS`
  overflowed the stack on the `net` command.

Remaining risk is concentrated in the same global tables: they are not yet per-process or
RAM-derived, and `vfs::MAX_NODES` is an architectural 1024-node tree rather than a tunable.

## 14. Reproduce

| Command | Evidence |
| --- | --- |
| `make test-linux` | matrix `--check`, `abi_test.py` (fixture, static/dynamic/PIE glibc, ld.so, mm/COW/VMA/page cache, pidfd, time, statx, select, inotify, cwd, locks, statfs, getrandom, fdtable, modern ABI, seccomp, credentials/caps/keys, timers, admin, proc, sysfs, ABI gaps, data movement, file ABI, namespaces, io_uring, process control, timestamps, NSS) and `ipc_test.py` |
| `make test-kexec` | dcookie rename/current-path lookup, `sysfs(2)` round-trip, both kexec loaders, `reboot(LINUX_REBOOT_CMD_KEXEC)`, a second BIOS boot banner/`boot complete` with four re-brought-up CPUs and a clean `shutdown` |
| `make test-threads` | glibc pthreads: clone3/clone, futex, TLS, mutex/condvar, timedwait, four distinct TIDs |
| `make test-aslr` | Linux ASLR M1: stack/mmap/PIE/ld.so variation and `ADDR_NO_RANDOMIZE` fixed layouts |
| `make test-ptyjob` | controlling terminal, foreground pgrp, SIGTTIN/TTOU/INT/TSTP/CONT, SIGWINCH, hangup |
| `make test-dash-job` | interactive `dash -i` prompt, background job, `jobs`, `kill %1` |
| `make test-nativepty` | native ABI PTY/termios/job-control (contrast, not Linux ABI) |
| `make test-evdev` | devtmpfs nodes and evdev key/rel/abs/FIONREAD/multi-open through QMP |
| `make test-security` | user/kernel copy isolation, fault recovery, ABI gates, fd teardown |
| `make test-net-sockets` | AF_INET TCP through poll/select and `getaddrinfo` via hosts/DNS |
| `make test-tcp-server` | `bind`/`listen`/`accept4`, UDP bind, so-reuse*, hostfwd HTTP |
| `make test-ffs2` | kernel FFS2 mounts including xattr/POSIX-ACL crash and corruption |
| `make test-native-linux` | native→Linux spawn bridge (static, fixture, dash/ld.so, kill/wait) |
| `make test-bash-plugins`, `make test-zsh-module` | real dynamic bash/zsh and `dlopen` modules via the Linux ABI |

All of these run under QEMU TCG on this workspace (no `/dev/kvm`); BIOS is the default for the Linux
ABI targets, UEFI where the target lists it. A pass is serial-marker evidence from a disposable
image, not a hardware validation.

Evidence: `Makefile:385-451, 539-600`, `tests/linux/abi_test.py`,
`tests/linux/ipc_test.py`, `tests/linux/threads_test.py`, `tests/linux/pty_job_test.py`,
`tests/linux/dash_job_test.py`, `tests/security/security_test.py`, `tests/net/socket_poll_test.py`,
`tests/net/tcp_server_test.py`, `tests/fs/ffs2_xattr_test.py`.
