# Linux x86_64 ABI and browser status

This document separates what is **proven on FerrumOS** from what is still an
engineering blocker. No Linux kernel, VM or virtualization layer is used to
run any of it. QEMU TCG executes the FerrumOS kernel itself; the "guest" Linux
binaries are ELF files loaded by FerrumOS.

## Proven: native static, dynamic ET_EXEC and PIE Linux binaries

`make test-linux` boots the BIOS image and runs seven real Linux ELF64 files:

1. `compat/artifacts/linux-hello`, a freestanding ET_EXEC linked at
   `0x400000` that uses only `write` and `exit`.
2. A static glibc hello world (`gcc -static -no-pie`) loaded from the
   persistent FerrumFS at `/disk/bin/hello-glibc`. It calls glibc startup,
   TLS setup (`arch_prctl`), `brk`, `mmap`, `fstat`, `writev`, `getpid`,
   `getuid`, `printf`, and `exit_group`.
3. A non-PIE dynamic glibc hello (`gcc -no-pie`) at `/disk/bin/hello-dyn`
   and a default-PIE (`ET_DYN`) glibc hello at `/disk/bin/hello-pie`. Both
   load through the in-tree ld.so at `/disk/lib64/ld-linux-x86-64.so.2` with
   libc at `/disk/lib/libc.so.6`. ld.so opens/reads/maps libc through the
   Linux file syscalls and file-backed mmap, applies relocations, and
   transfers control to the main image.
4. `tests/linux/high_mmap.c`, a static glibc probe that maps 64 MiB of
   anonymous memory and 2 MiB of `/disk/lib/libc.so.6` above 4 GiB, touches
   every anonymous page, checks the ELF magic, and exits 0.
5. `tests/linux/mm_probe.c`, a static glibc probe for `munmap`, `mremap`
   (grow in place, shrink, and `MREMAP_FIXED` move), `mincore`,
   `mlock`/`mlock2`/`munlock`, `madvise(MADV_DONTNEED)` on anonymous and
   file-backed private pages, and `msync`.
6. `tests/linux/pthreads.c` (separate `make test-threads`), a static glibc
   pthread program: four threads each perform 10,000 atomic increments, use
   a mutex/condvar and `pthread_cond_timedwait`, verify distinct TIDs and
   per-thread TLS, join, and exit 0.

Recorded output (`build/linux-abi.log`):

```
ferrum:/# linux
linux: pid 2 started (linux-hello)
FerrumOS linux ABI fixture: hello from a static Linux ELF at 0x400000
fixture: write/exit syscall path complete
linux: pid 2 exited (0)
ferrum:/# linux /disk/bin/hello-glibc
linux: pid 2 started (/disk/bin/hello-glibc)
FerrumOS: hello from a static glibc Linux binary
pid=2 uid=0
linux: pid 2 exited (0)
ferrum:/# linux-dyn /disk/bin/hello-dyn
linux-dyn: pid 2 started (/disk/bin/hello-dyn)
FerrumOS: hello from a static glibc Linux binary
pid=2 uid=0
linux-dyn: pid 2 exited (0)
ferrum:/# linux-dyn /disk/bin/hello-pie
linux-dyn: pid 2 started (/disk/bin/hello-pie)
FerrumOS: hello from a static glibc Linux binary
pid=2 uid=0
linux-dyn: pid 2 exited (0)
ferrum:/# linux-dyn /disk/bin/high-mmap
linux-dyn: pid 2 started (/disk/bin/high-mmap)
HIGH-ANON-OK 0x7efffbde9000 2088960
HIGH-FILE-OK 0x7efffbbe9000 213085058
linux-dyn: pid 2 exited (0)
ferrum:/# linux /disk/bin/pthreads
linux: pid 2 started (/disk/bin/pthreads)
THREADS-GATE 4
TID-OK pid=2 tids=1024,1025,1026,1027
THREADS-OK 40000
TLS-OK
CONDVAR-OK 4
TIMEDWAIT-OK
linux: pid 2 exited (0)
```

### Kernel integration

* The kernel is linked at physical `0x01000000` (16 MiB) with a 64 MiB
  image+stack bound; `linker.ld` asserts both bases.
* The PMM manages usable RAM up to 64 GiB and physically reserves `4..16 MiB`, so no kernel
  object can live in the Linux low window.
* Each Linux task gets a private PML4:
  * `0..4 MiB` supervisor identity (kernel text/data/BSS/stack),
  * `4..16 MiB` private user 4 KiB pages for low ET_EXEC images,
  * `16 MiB..8 GiB` supervisor identity (heap, page tables, MMIO),
  * PML4[256] shared for kernel stacks,
  * PML4[255] user stack with real 4 KiB pages at a per-exec randomized base
    in the last 1 GiB below `0x0000_7fff_ffff_f000`,
  * global TLB entries are flushed on every address-space switch.
* `SYSCALL`/`SYSRET` use `STAR`, `LSTAR`, `FMASK` and `EFER.SCE`; the entry
  path switches from the user stack to the task's kernel stack before touching
  kernel memory.
* The initial stack has `argc`, `argv`, **two** NULL terminators (argv and
  envp), then an ordered auxv ending in `AT_NULL`, with `AT_PHDR` pointing at
  the mapped program headers. The initial `%rsp` starts near the top of the
  2 MiB stack mapping at the per-exec randomized base (`build_stack` keeps the
  16-byte process-entry alignment).
* ASLR M1 (`docs/ASLR.md`) randomizes the initial stack base, the high mmap
  cursor, PIE/`ET_DYN` main-image load bias and the interpreter base from the
  kernel CSPRNG. `personality(ADDR_NO_RANDOMIZE)` is per task, inherited by
  clone/fork and preserved by `execve`; the M1 ranges are bounded to the low
  window and PML4[255]. Static `ET_EXEC` stays at `0x400000`.
* Dynamic support maps the interpreter in the upper part of the low window
  (`LD_BASE - 1 MiB .. LD_BASE`, default `0xE00000`); `brk` is capped one page
  below the selected interpreter base so a PIE heap cannot overwrite ld.so.
  Non-PIE `ET_EXEC` main images stay at `0x400000`; PIE (`ET_DYN`) main images
  load at `0x400000 + bias` with `AT_PHDR`/`AT_ENTRY` biased by that base.
  `AT_BASE` is the interpreter base, and execution starts at the interpreter's
  entry.
* Kernel registers are cleared before the first `iretq`; leaking the kernel's
  `CR4` value into user `RAX` previously corrupted glibc's exit-handler
  pointer guard.
* Linux `mmap` has two arenas: the original low `4..16 MiB` window used by
  the in-tree loader, and a high arena from `0x4000_0000_0000` to
  `0x7f00_0000_0000` that grows downward. The non-fixed cursor starts within
  8 GiB below the arena top; `MAP_FIXED` is still validated against the fixed
  `0x4000_0000_0000..0x7f00_0000_0000` bounds because glibc's ld.so reserves
  a high range and then remaps pieces of it. Per-map limits are
  256 MiB for file-backed mappings, 16 GiB for anonymous mappings and 64 GiB
  for `PROT_NONE` reservations. Anonymous private mappings are demand-paged:
  `mmap` records a per-process VMA (heap-backed vector, capped at 65530
  entries; see `docs/DEMAND_PAGING.md`) and the first read/write/execute
  fault allocates a zeroed page. `MAP_POPULATE`, the stack, `brk`,
  shared-anonymous mappings and ELF segments stay eager.
  **Mounted-file mappings (private and `MAP_SHARED`, all sizes) are
  demand-paged through a bounded 32 MiB VFS page cache**: the fault maps the
  cache page read-only, private writes COW, shared writes stay in the cache
  page, and pages beyond EOF read as zero. `MAP_POPULATE` fills cache pages
  instead of making private copies. memfs/initrd shared mappings keep their
  in-RAM object pages. Read `read(2)`/`pread(2)` also fills and hits the same
  cache with at most 3 pages of sequential readahead. See
  `docs/PAGE_CACHE.md` and `docs/DEMAND_PAGING.md`.
* `munmap` unmaps and releases non-shared pages with COW/REF accounting and
  splits/removes VMAs. `mremap` grows in place when the following range is
  free, otherwise moves present PTEs to a fresh arena range or an explicit
  `MREMAP_FIXED` destination; an anonymous/file tail stays demand-paged. It
  rejects shared mappings, `MREMAP_DONTUNMAP` and overlapping fixed moves.
  `mincore` reports per-page residency. `mlock`/`mlock2`/`munlock`/
  `mlockall`/`munlockall` are advisory: pages are always resident and no
  pinning or rlimit accounting is performed. `madvise(MADV_DONTNEED)`
  unmaps private anonymous pages (the next touch is zero), unmaps file-backed
  private pages so the next fault re-reads the file, and zeroes shared
  anonymous pages in place; `MADV_REMOVE` returns `EINVAL`. `msync` writes
  back dirty `MAP_SHARED` file pages through the VFS page cache (FFS2 uses
  its native partial-write path; FAT32 uses a bounded whole-file fallback),
  and is a no-op for private memory.  `munmap` also flushes dirty
  shared pages, but cannot report an I/O error; there is no writeback daemon.
  Truncate, unlink, rename and `write(2)` invalidate cache entries.  An
  already-present PTE in another address space keeps its old bytes until
  unmapped because there is no reverse map; this is stated in
  `docs/PAGE_CACHE.md`, not hidden as Linux parity.
* `fork` uses copy-on-write for private pages: parent and child share the
  physical page, both PTEs become read-only with the software `COW` bit, and
  a write fault copies one page. SHARED memfd/file/DRM pages keep the same
  physical page and are never COW'd or freed by teardown.  Pages from
  `MAP_SHARED` combined with `MAP_ANONYMOUS` are refcounted but remain
  writable in both processes.  Address-space teardown frees a page only on
  its last reference.
* `pidfd_open(pid, 0)` returns a CLOEXEC process handle for a Linux
  thread-group leader. The bounded table records `(pid, tid, group_gen)`;
  `group_gen` is the scheduler's thread-group generation, so a reaped pid
  whose slot is reused does not retarget an old handle. `pidfd_send_signal`
  accepts flags 0, a NULL siginfo (SI_USER) or a readable non-NULL siginfo
  with a positive `si_code` (the payload itself is ignored), applies the same
  `may_signal` permission check as `kill(2)`, and then uses the normal signal
  queue. `pidfd_getfd(pidfd, targetfd, 0)` duplicates a target
  descriptor into the caller's table with `FD_CLOEXEC` set; permission is the
  bounded rule "caller euid is root or equals the target euid" (there is no
  yama/LSM; dumpable/no_new_privs are tracked but not consulted here). A reaped or reused target is
  `ESRCH`, a non-pidfd argument is `EBADF` for both `pidfd_send_signal` and
  `pidfd_getfd`, and nonzero flags are `EINVAL`. A stale `waitid(P_PIDFD)`
  reports `ECHILD`. The handle is readable through `poll`/`select`/`epoll`
  once the target is a zombie or its slot is reused, and
  `waitid(P_PIDFD, ...)` reaps it.
  `clone3(CLONE_PIDFD)` creates the same handle atomically with a fork-like
  child: the child's raw slot and `group_gen` are captured inside the fork
  critical section before it can run, the descriptor is CLOEXEC, and a
  copy-out failure kills/reaps the child and releases both the descriptor and
  its pidfd-table slot. `CLONE_PIDFD|CLONE_THREAD` is `EINVAL` (this table is
  leader-only; Linux 6.9's separate `PIDFD_THREAD` is not modelled), and
  `CLONE_PIDFD|CLONE_PARENT_SETTID` is `EINVAL` when both fields name the same
  destination. Legacy `clone(2)` still rejects `CLONE_PIDFD`. Pidfd ioctls,
  thread-specific pidfds and an acted-upon non-NULL siginfo payload are not
  implemented; `read` on a pidfd returns `EINVAL`.
* `destroy_low_address_space` frees the low window, the high arena, the stack,
  the kernel-image page tables private to each Linux PML4, and their page
  tables when a Linux task is reaped. It releases COW/REF references and
  skips SHARED object pages, so the supervisor identity map and the shared
  kernel PML4 entries are never touched.
* Linux threads use `clone` with `CLONE_VM|CLONE_FILES|CLONE_THREAD|
  CLONE_SETTLS` (plus `CLONE_SIGHAND`/`CLONE_SYSVSEM`): each thread has a TID
  distinct from the process TGID, a per-task `fs_base` restored on every
  context switch, and shared brk/mmap state through the group leader. The
  descriptor table is a separate refcounted object shared directly by every
  `CLONE_FILES` sibling (not borrowed from the leader), so it survives a
  leader that exits before its workers. An address-space refcount frees the
  PML4 only when the last thread exits.
  `futex` implements WAIT/WAKE/REQUEUE/WAIT_BITSET/WAKE_BITSET with relative
  and absolute timeouts, and the futex2 calls `futex_waitv`/`futex_wake`/
  `futex_wait`/`futex_requeue` (see the process-control section below);
  `exit` ends one thread and `exit_group` the group.

### File-descriptor tables

The fixed 16-entry per-task `[Fd; 16]` array has been replaced by a heap
allocated, shared, refcounted table (`kernel/src/fdtable.rs`, documented in
`docs/FDTABLE.md`). Defaults are **1024 soft / 65536 hard descriptors**:
64-entry chunks are allocated on demand from a 1024-pointer chunk directory,
lookup is a single array index + generation check, and `dup` only increments
an `OpenFile` reference (no allocation). Descriptor flags (`CLOEXEC`) are per
entry; offset and file-status flags live in the shared open-file description.
Pipes, sockets, console, VFS files, memfds, PTYs and AF_UNIX endpoints all use
this layer. `dup`/`dup2`/`dup3`, `fcntl`, `close_range`, `RLIMIT_NOFILE`
(`getrlimit`/`setrlimit`/`prlimit64`) and `CLONE_FILES` thread sharing are
implemented and covered by `tests/linux/fdtable.c`.

### User/group database

The initrd carries `/etc/passwd`, `/etc/group` and an `/etc/nsswitch.conf` with
`passwd: files` / `group: files`.  The default database has `root` (0/0,
`/root`, `/bin/sh`) and `ferrum` (1000/1000, `/home/ferrum`, `/bin/sh`).
`tests/linux/passwd_probe.c` is a dynamic glibc probe that loads
`libnss_files.so.2` and proves `getpwuid(0)`, `getpwnam("ferrum")`,
`getgrgid(0)` and `getgrnam("ferrum")`; it is part of `make test-linux`.
There is no login/`su`/PAM/`/etc/shadow`, no writable user database, no
password authentication and no `/home/ferrum` directory yet; the files are
read-only initrd data.

### Implemented Linux system calls

`read`, `write`, `readv`, `writev`, `open`, `openat`, `close`,
`dup`, `dup2`, `dup3`, `close_range`, `fcntl`
(F_DUPFD/F_DUPFD_CLOEXEC/F_GETFD/F_SETFD/F_GETFL/F_SETFL plus memfd seals),
`stat`/`lstat`/`newfstatat`, `fstat`, `lseek`, `pread64`, `pwrite64`,
`ftruncate`, `access`, `chmod`/`fchmod`/`fchmodat`,
`chown`/`fchown`/`lchown`/`fchownat`, `umask`,
`utime`/`utimensat`/`futimens` (see the file-timestamp section below),
`getuid`/`geteuid`/`getgid`/`getegid`,
`setuid`/`setgid`/`setreuid`/`setregid`,
`setresuid`/`getresuid`/`setresgid`/`getresgid`,
`getgroups`/`setgroups`,
`getcwd`, `mmap` (high arena by default, low/high `MAP_FIXED`, anonymous,
file-backed and `MAP_SHARED`, 256 MiB per map), `munmap`,
`mprotect`, `brk`, `pidfd_open`, `pidfd_send_signal`, `pidfd_getfd`,
`signalfd`/`signalfd4`, `openat2`, `clone3`, `waitid(P_PIDFD)`,
`clone` (thread, fork-like deep copy and vfork forms),
`fork`, `vfork`, `execve`/`execveat` (static, PIE, ld.so and `#!`), `wait4`,
`exit`/`exit_group`, `kill`, `tgkill`, `rt_sigaction`, `rt_sigprocmask`,
`rt_sigreturn`, `sigaltstack` (accepted/ignored), `setpgid`/`getpgid`/
`getpgrp`/`setsid`, `sendfile`, `ppoll`, `epoll_create1`/`epoll_ctl`/
glibc `getaddrinfo` through `/etc/hosts`, `/etc/resolv.conf` and `/etc/nsswitch.conf`;
`socket(AF_INET, SOCK_STREAM|SOCK_DGRAM)` backed by the native e1000 stack,
`connect`/`sendto`/`recvfrom`/`read`/`write`/`shutdown`/`getsockname`/
`getpeername`, `SO_TYPE`/`SO_ERROR`/`SO_DOMAIN`/buffer options, and
`socket_poll` readiness (drains the polled NIC) used by `poll`/`select`/
`epoll`; no AF_INET `bind`/`listen`/`accept` server path yet.
`inotify_init1`/`inotify_add_watch`/`inotify_rm_watch` with bounded
instances/watches/event rings, directory and file watches, and
CREATE/MODIFY/DELETE/MOVED_FROM/MOVED_TO/IGNORED events from VFS hooks;
per-task cwd with `chdir`/`fchdir`/real `getcwd`, relative paths for legacy
syscalls and `*at`/`openat` dirfds (including mounted filesystems); legacy
`mkdir`/`rmdir`/`rename` (82–84) wired for static glibc;
`fcntl(F_SETLK/F_SETLKW/F_GETLK)` byte-range record locks and `flock`
(shared/exclusive/non-blocking, per-process/per-description ownership,
release on close/exit), `statfs`/`fstatfs` (tmpfs, FAT32, FFS2 magic/block counts),
`fsync`/`fdatasync`/`sync`/`syncfs` (COW filesystems flush synchronously),
`select`/`pselect6` (three fd_sets, pipe/PTY readiness, EBADF),
`getdents64`, `mkdir`/`mkdirat`, `rmdir`, `unlink`/`unlinkat`,
`rename`/`renameat`/`renameat2`, `symlink`/`symlinkat`,
`readlink`/`readlinkat`, `link`/`linkat`, `newfstatat`
(`AT_SYMLINK_NOFOLLOW`), `statx` (`AT_SYMLINK_NOFOLLOW` and `stx_nlink`),
`faccessat`
(AT_FDCWD and absolute paths), `prctl` (name, dumpable set/get,
no_new_privs set/get, capability bounding set read/drop, capability ambient
raise/lower/read/clear), `setfsuid`/`setfsgid`, `capget`/`capset`,
`add_key`/`request_key`/`keyctl`, `seccomp` (strict + classic-BPF filter
mode + TSYNC),
`getrusage`, `sysinfo`,
`epoll_wait`/`epoll_pwait`, `eventfd2`, `timerfd_create`/`settime`/`gettime`,
`io_uring_setup`/`enter`/`register` (bounded shared-ring M1),
POSIX `timer_create`/`settime`/`gettime`/`getoverrun`/`delete`,
`futex` (WAIT/WAKE/REQUEUE/WAIT_BITSET/WAKE_BITSET with timeouts),
`sched_yield`, `sched_getaffinity`,
`getpid`, `getppid`, `gettid`, `uname`, `arch_prctl`
(`ARCH_SET_FS`/`ARCH_GET_FS`, per-task FS base),
`clock_gettime`/`gettimeofday`/`time` (CMOS RTC wall clock; `CLOCK_MONOTONIC`
stays PIT uptime), `nanosleep`/`clock_nanosleep`, `clock_getres`, `ioctl`
(termios/winsize/pgrp/FIONREAD for
PTYs; console `TIOCGWINSZ`; `TCGETS` on a non-tty is `ENOTTY`), `poll` (real
readiness for files, pipes, AF_UNIX, memfds and PTYs, with a bounded blocking
timeout), `set_tid_address` (clear-tid + futex wake),
`set_robust_list`/`get_robust_list`, `prlimit64`, `getrlimit`, `setrlimit`,
`getrandom`, `exit` (thread) / `exit_group` (process).
The process-control additions from the [process-control](#process-control-signal-queues-and-futex2)
section are also live: `pause`, `ptrace`, `rt_sigpending`, `rt_sigtimedwait`,
`rt_sigqueueinfo`, `rt_tgsigqueueinfo`, `rt_sigsuspend`, `tkill`, `kcmp`,
`sched_setattr`/`sched_getattr`, `process_madvise`, `process_mrelease`,
`personality`, `restart_syscall`, `futex_waitv`, `futex_wake`, `futex_wait`
and `futex_requeue`.

IPC additions: `socket`, `socketpair`, `bind`, `listen`, `connect`, `accept`,
`accept4`, `sendto`, `recvfrom`, `sendmsg`, `recvmsg`, `shutdown`,
`getsockname`, `getpeername`, `setsockopt`, `getsockopt`, `pipe2`,
`memfd_create` and `msync`. `SCM_RIGHTS` descriptors are received into the
current `CLONE_FILES` table at its lowest free slot. Unknown numbers return
`-ENOSYS`. The `linux` shell command now forwards its words as `argv`, so
interpreters can receive a script path or `-e EXPR`. Process, signal,
descriptor and multiplexing semantics (fork/vfork, execve, wait4, signals,
pipe SIGPIPE, sendfile, epoll/eventfd/timerfd) are documented in
[`PROCESS_ABI.md`](PROCESS_ABI.md).

### Data-movement calls

`tests/linux/data_movement_probe.c` is a static glibc raw-syscall probe run by
`make test-linux`.  It verifies bytes, offsets, short counts and errno values
(not just success markers) for the calls below.

* `sendfile` (40): regular-file input only; output may be a regular file,
  pipe, AF_INET/AF_UNIX socket, memfd or the console.  An explicit
  `loff_t *` updates in place and leaves the shared file offset alone; a NULL
  pointer advances it.  Short counts at EOF, on a full non-blocking pipe, or
  when a socket accepts only part of a chunk are returned without discarding
  the unwritten tail: the input offset advances only by bytes the output
  accepted.  `in_fd == out_fd` and an `O_APPEND` destination are EINVAL; an
  unsupported destination type (for example a pipe read end) is EINVAL.
* `splice` (275): at least one end must be a pipe.  Pipe↔file, pipe↔memfd,
  pipe↔pipe and pipe↔socket are supported through a bounded kernel buffer
  (4 KiB chunks, 64 MiB per call), with explicit offset pointers accepted only
  for regular files and memfds (ESPIPE otherwise).  `SPLICE_F_MOVE`,
  `SPLICE_F_NONBLOCK`, `SPLICE_F_MORE` and `SPLICE_F_GIFT` are accepted;
  unknown flag bits, both ends non-pipes, the same descriptor on both sides
  and a pipe write end used as input are EINVAL.  If the output accepts only
  part of a chunk read from a pipe, the unwritten tail is restored ahead of
  the bytes still queued (order-preserving) instead of being dropped.  This is
  byte-preserving copy semantics, not a zero-copy page handoff.
* `tee` (276): pipe read end → pipe write end only.  It preserves the source
  contents and order with a bounded read/write-back of the queued bytes and
  returns a short count rather than duplicating more than one queue's worth.
  Only `SPLICE_F_NONBLOCK` is accepted; every other flag bit is EINVAL.
  `vmsplice` remains ENOSYS.
* `copy_file_range` (326): regular files on FFS2, FAT32 and memfds,
  with explicit or NULL in/out offsets.  `flags` must be 0 (EINVAL);
  same-object overlapping ranges are EINVAL; an `O_APPEND` destination is
  EINVAL; the copy stops at input EOF and returns the real byte count.  The
  copy is a bounded kernel-buffer loop (4 KiB chunks, 64 MiB per call), not a
  reflink.
* `fallocate` (285): FFS2 files and memfds.  Mode 0 grows sparsely and never
  shrinks.  `PUNCH_HOLE|KEEP_SIZE` zeroes the range without changing the file
  size; `ZERO_RANGE` (optionally with `KEEP_SIZE`) zeroes the range and,
  without `KEEP_SIZE`, extends to the end offset; `COLLAPSE_RANGE` shifts the
  tail left and shrinks the file.  These modes write zeroes through the
  normal VFS path and do **not** promise sparse block deallocation or
  guarantee future allocation.  `KEEP_SIZE` alone succeeds only when the
  requested range already lies inside the file (no growth is needed);
  extending preallocation without changing the size, `INSERT_RANGE`,
  `UNSHARE_RANGE` and unknown bits return EOPNOTSUPP; `PUNCH_HOLE` without
  `KEEP_SIZE` and zero length return EINVAL.  A read-only descriptor is
  EBADF, a pipe is ESPIPE and any other non-regular object is ENODEV.
* `process_vm_readv` (310) / `process_vm_writev` (311): both iovec arrays are
  read from the caller; only data buffers named by the remote array are
  mapped in the target.  Both arrays are validated before the pid lookup, so
  a malformed iovec is EFAULT/EINVAL even when the pid is unknown.  The pid
  is resolved in the caller's PID namespace; 0 is ESRCH and a negative pid is
  EINVAL.  Targets sharing the caller's address space (threads) bypass the
  credential check as in Linux's `task->mm == current->mm` path; otherwise
  permission is root or matching uid **and** gid families including
  fsuid/fsgid with a dumpable target (the bounded equivalent of
  `PTRACE_MODE_ATTACH_REALCREDS`).  There is no yama/LSM, `ptrace` stop or
  `CAP_SYS_PTRACE` split.  `iovcnt` is capped at 1024, each call at 64 MiB,
  and a fault part-way through a remote range returns the bytes already
  transferred instead of EFAULT.  Unknown/zombie/non-Linux targets are
  ESRCH; a denied target is EPERM.  The iovec walk is allocation-free: the
  common one-iovec call does not touch the heap.

All six entry points are in `kernel/src/linux.rs`; the matrix generator
(`tests/linux/syscall_matrix.py`) records their handlers and direct probe
references.

## Modern ABI additions: signalfd4, openat2, clone3, pidfd_getfd

These calls are implemented in `kernel/src/linux.rs` and exercised in the same
`make test-linux` boot by `tests/linux/modern_probe.c`. The probe prints
`SIGNALFD-OK`, `OPENAT2-OK`, `CLONE3-OK`, `PIDFD-GETFD-OK`, `EPOLL-OK` and
`MODERN-OK`; the harness fails on `MODERN-FAIL`/`MODERN-MISMATCH`.

### signalfd4 (289) and signalfd (282)

* `signalfd4(fd, mask, sizemask, flags)` and the legacy 3-argument
  `signalfd(fd, mask, sizemask)` create a signalfd when `fd == -1` and update
  the mask of an existing signalfd otherwise. `sizemask` must be exactly 8
  (`sizeof(sigset_t)` on x86_64); anything else is `EINVAL`.
* Supported flags are `SFD_NONBLOCK` (`O_NONBLOCK`, `0x800`) and
  `SFD_CLOEXEC` (`O_CLOEXEC`, `0x80000`). Other bits are `EINVAL`. On an
  existing descriptor `SFD_NONBLOCK` is OR-ed into the open-file status and
  `SFD_CLOEXEC` is set on the descriptor.
* Bits for signal 0, `SIGKILL` and `SIGSTOP` are cleared from the mask, like
  Linux. The mask is per open-file description (`kernel/src/pipe.rs`
  `FD_SIGNALFD = 15`), so `dup`/`fork` share it and closing the last
  description frees the slot.
* `read(fd, buf, len)` requires `len >= 128` (`EINVAL` otherwise) and returns
  exactly one **128-byte `struct signalfd_siginfo`** per call:
  `ssi_signo` at offset 0, `ssi_errno` at 4, `ssi_code` at 8, `ssi_pid` at 12,
  `ssi_uid` at 16, `ssi_status` at 40, `ssi_ptr` at 48, `ssi_utime` at 56,
  `ssi_stime` at 64, `ssi_addr` at 72, `ssi_addr_lsb` at 80,
  `ssi_syscall` at 84, `ssi_call_addr` at 88, `ssi_arch` at 96.
  The fields come from the kernel's bounded per-process `siginfo` queue
  (`SigState::queue`, 64 fixed entries): `SI_USER`/`SI_TKILL`/`SI_QUEUE`
  sender pid/uid and `sigval` payloads are preserved, and `SIGCHLD` carries
  `CLD_EXITED`/`CLD_KILLED`/`CLD_STOPPED`/`CLD_CONTINUED` with the child pid
  and status. `ssi_addr`/`ssi_syscall`/`ssi_arch` remain zero because page
  faults and seccomp do not queue a detailed record.
* Reading dequeues the lowest pending signal selected by the fd mask. A
  nonblocking fd returns `EAGAIN` when none is pending; a blocking read sleeps
  and returns `EINTR` when an unrelated unblocked signal is pending. A user
  copy fault restores the queued record and returns `EFAULT`.
* `poll`/`select`/`epoll` report the fd readable when
  `pending & fd_mask != 0`.
* Interaction with `rt_sigprocmask`: signals must normally be blocked in the
  process, otherwise `deliver_pending` may consume them before user space
  reads the signalfd. The implementation does not silently block signals; the
  caller does, as on Linux.
* Negative paths proven: `read` with `len < 128` -> `EINVAL`, bad flags ->
  `EINVAL`, a non-signalfd/closed fd -> `EBADF`, nonblocking empty read ->
  `EAGAIN`.

### openat2 (437)

`struct open_how` is exactly 24 bytes:

| offset | field | type |
| --- | --- | --- |
| 0 | `flags` | `u64` |
| 8 | `mode` | `u64` |
| 16 | `resolve` | `u64` |

* `size < 24` -> `EINVAL`; `size > 24` is accepted only when every trailing
  byte is zero, otherwise `E2BIG` (the zero scan is bounded to 4 KiB, after
  which `E2BIG` is returned). An unreadable `open_how` -> `EFAULT`.
* `mode` must be zero unless `O_CREAT` is present, and must fit `0o7777`;
  otherwise `EINVAL`.
* Supported `flags`: access mode, `O_CREAT`, `O_EXCL`, `O_NOCTTY`, `O_TRUNC`,
  `O_APPEND`, `O_NONBLOCK`, `O_DSYNC`, `O_LARGEFILE`, `O_DIRECTORY`,
  `O_NOFOLLOW`, `O_NOATIME`, `O_CLOEXEC` and `O_SYNC`. Unknown bits ->
  `EINVAL`. Known but unimplemented `O_PATH`, `O_TMPFILE` and `O_DIRECT` ->
  `EOPNOTSUPP`.
* `resolve` accepts `RESOLVE_NO_SYMLINKS (0x04)`, `RESOLVE_BENEATH (0x08)`
  and `RESOLVE_CACHED (0x20)`; `RESOLVE_CACHED` is a no-op performance hint.
  Unknown bits -> `EINVAL`. `RESOLVE_NO_XDEV (0x01)`,
  `RESOLVE_NO_MAGICLINKS (0x02)` and `RESOLVE_IN_ROOT (0x10)` need
  per-component mount/magic-link tracking the VFS does not expose, so they
  return `EOPNOTSUPP`.
* `RESOLVE_NO_SYMLINKS` is a **bounded final-component check**: the joined
  path is looked up with `lookup_nofollow_result` and a symlink final
  component returns `ELOOP`; intermediate symlinks are not inspected.
  `RESOLVE_BENEATH` rejects an absolute path or any `..` component with
  `EXDEV`; it does not inspect symlink targets.
* After validation the call funnels into the normal `openat` implementation,
  so relative `dirfd`/`AT_FDCWD`, `O_CREAT`, DAC and pseudo-path handling are
  identical. Proven: `O_CREAT` relative to a directory fd, absolute
  `O_RDONLY`, a zero tail of a larger size, nonzero tail `E2BIG`, short size
  `EINVAL`, unknown flag/resolve `EINVAL`, `O_PATH`/`RESOLVE_IN_ROOT`/
  `RESOLVE_NO_XDEV` `EOPNOTSUPP`, `RESOLVE_BENEATH` absolute/`..` `EXDEV`,
  symlink + `RESOLVE_NO_SYMLINKS` `ELOOP`, and following the same symlink
  without the flag.

### clone3 (435)

`struct clone_args` version 0/1/2 is 88 bytes:

| offset | field | offset | field |
| --- | --- | --- | --- |
| 0 | `flags` | 48 | `stack_size` |
| 8 | `pidfd` | 56 | `tls` |
| 16 | `child_tid` | 64 | `set_tid` |
| 24 | `parent_tid` | 72 | `set_tid_size` |
| 32 | `exit_signal` | 80 | `cgroup` |
| 40 | `stack` | | |

* `size < 64` -> `EINVAL`; fields beyond the supplied size are zero; a
  `size > 88` must have zero trailing bytes (`E2BIG` otherwise, bounded scan).
* `flags` bits 0..7 are reserved in clone3 and rejected with `EINVAL`; the
  exit signal must be passed in `exit_signal`. Supported flags are
  `CLONE_VM`, `CLONE_FS`, `CLONE_FILES`, `CLONE_SIGHAND`, `CLONE_THREAD`,
  `CLONE_SYSVSEM`, `CLONE_SETTLS`, `CLONE_PARENT_SETTID`,
  `CLONE_CHILD_SETTID`, `CLONE_CHILD_CLEARTID`, `CLONE_VFORK`,
  `CLONE_PIDFD` and `CLONE_CLEAR_SIGHAND`.
* `CLONE_PIDFD` stores a new CLOEXEC pidfd (the same bounded handle as
  `pidfd_open`) in `pidfd` and returns the child pid. It requires a fork-like
  clone: `CLONE_PIDFD|CLONE_THREAD` is `EINVAL` (the acceptable subset of
  Linux 5.2..6.8 semantics; Linux 6.9 added `PIDFD_THREAD` for thread
  pidfds). `CLONE_PIDFD|CLONE_PARENT_SETTID` is allowed only when `pidfd`
  and `parent_tid` are different addresses, matching `kernel_clone`'s
  check. A NULL or non-user `pidfd` pointer is `EFAULT`; an unmapped page is
  `EFAULT` with the child killed/reaped and the fd released. Legacy
  `clone(2)` continues to reject `CLONE_PIDFD`.
* `CLONE_CLEAR_SIGHAND` resets the child's signal dispositions to `SIG_DFL`
  after the fork/vfork signal-state copy. It is `EINVAL` together with
  `CLONE_SIGHAND` (the thread path requires `CLONE_SIGHAND`), matching
  Linux's incompatibility rule. The `modern_probe.c` vfork-like child
  installs a parent `SIGUSR1` handler and requires the child to observe
  `SIG_DFL`.
* Known-but-missing flags (`CLONE_PARENT`, `CLONE_PTRACE`,
  namespace flags, `CLONE_IO`, `CLONE_INTO_CGROUP`, ...) return
  `EOPNOTSUPP`; truly unknown bits return `EINVAL`. A non-NULL `pidfd` field is ignored unless `CLONE_PIDFD` is set
  (glibc fills it unconditionally for `pthread_create`). `set_tid`/
  `set_tid_size` and `cgroup` are `EOPNOTSUPP` when used.
* `exit_signal` must be 0 for `CLONE_THREAD`; fork-like clones accept 0 or
  `SIGCHLD`. A different exit signal returns `EOPNOTSUPP` because the fork
  path always reports `SIGCHLD`.
* `stack`/`stack_size` must both be zero or both nonzero; a nonzero size must
  be at least 128 and 16-byte aligned. The child stack pointer is
  `stack + stack_size` (clone3 semantics, unlike clone's stack top). Overflow
  is `EINVAL`. The decoded clone is handed to the existing clone/fork/vfork
  path.
* **Registers**: a `CLONE_THREAD` child resumes at the syscall return address
  with the caller's general registers intact and `RAX = 0`, as Linux does.
  This is required by glibc's clone3 wrapper, which keeps the start routine
  in `RDX` and its argument in `R8` across `syscall`. The thread-spawn path
  now uses `create_user_frame`/`fork_child_regs` instead of the
  zeroed-register `create_user` path; legacy `clone` still works because
  glibc's clone wrapper stores its start routine on the new stack.
* Proven: a thread-like `CLONE_VM|CLONE_THREAD` child runs and sets a shared
  flag; a fork-like clone with `exit_signal=SIGCHLD` exits 42 and `waitpid`
  observes it; short size, CSIGNAL-in-flags, unknown flag, thread-with-exit-
  signal and `set_tid` return the documented errors. A `CLONE_PIDFD` child
  returns a CLOEXEC descriptor that is not ready while the child lives, becomes
  poll-ready after `pidfd_send_signal(SIGTERM)`, and is reaped with
  `waitid(P_PIDFD)`; NULL/unmapped pidfd pointers, same-pointer
  `CLONE_PARENT_SETTID` and `CLONE_PIDFD|CLONE_THREAD` are rejected.
  `test-threads` and `tests/linux/fdtable.c` `pthread_create` exercise
  glibc's real clone3 path.

### pidfd_getfd (438)

`pidfd_getfd(pidfd, targetfd, flags)` with `flags == 0` duplicates
`targetfd` from the process captured by `pidfd` into the caller's descriptor
table. The new descriptor has `FD_CLOEXEC` set. The source and destination
tables are locked separately (`fdtable::dup_between`), so no cross-table lock
nesting exists. A closed `targetfd` is `EBADF`; a non-pidfd first argument is
`EBADF` (matching Linux); a target that exited or whose pid slot was reused is
`ESRCH`; nonzero flags are `EINVAL`.

Permission is a **bounded subset of Linux's
`PTRACE_MODE_ATTACH_REALCREDS`**: the caller must be root (`euid == 0`) or
have the same effective uid as the target. There is no yama/LSM; dumpable and
no_new_privs are tracked per task but are not yet consulted by this check.
Proven for the self case: content is read back through the duplicate, the
`FD_CLOEXEC` bit is set, and the error paths above are checked.

### fsuid/fsgid and capability sets

`setfsuid(122)`/`setfsgid(123)` change the calling **thread's** file-system
identity, which is what the VFS checks (`kernel/src/vfs.rs` compares
`cred.fsuid`/`cred.fsgid`).  They follow Linux's return-value contract
exactly: the previous fsuid/fsgid is returned on success *and* on refusal,
there is no errno path, and `(uid_t)-1` is not a valid kuid/gid so it changes
nothing.  A change is allowed when the new id equals the current
real/effective/saved/fs id, or when the caller has `CAP_SETUID`/`CAP_SETGID`
in its effective set.  This is a real capability check: a task with euid 0
that dropped `CAP_SETUID` from its effective set can no longer change its
fsuid, and `tests/linux/sec_probe.c` proves that by opening a 0600 root file
before and after the transition.  Unlike `setuid`/`setresuid` (which broadcast
to the thread group through `cred::commit`), the fsuid is per-thread.

`capget(125)`/`capset(126)` implement `_LINUX_CAPABILITY_VERSION_1/2/3`
headers (one or two `__user_cap_data_struct`s), the version-0 "write back the
preferred version" rule, and Linux's `EINVAL`-plus-rewrite for an unknown
version.  Each thread has the five real sets — effective, permitted,
inheritable, bounding and ambient — over the 41 capabilities Linux 6.x
defines (`CAP_CHOWN`..`CAP_CHECKPOINT_RESTORE`).  `capget(pid)` reads another
live Linux task with the same real/effective uid (or as root) and reports
`ESRCH` for a missing pid; `capset` only targets the caller (`EPERM`
otherwise).  `capset` enforces the Linux rules: effective must be a subset of
permitted, inheritable may only grow into `P(inheritable) | P(permitted)`, and
permitted/inheritable may not grow without `CAP_SETPCAP`; violation is
`EPERM`.  Dropping capabilities is always allowed, and the ambient set is
clamped when a capability leaves permitted or inheritable.

The sets live beside `cred::Cred` (which stays the classic DAC structure) in
a per-slot table validated by TID, so no security path allocates.  They are
materialised on first use, inherited unchanged across
`fork`/`clone`, and recomputed at `execve` exactly as a kernel without file
capabilities does: euid 0 gets `P = E = bounding`, a non-root exec keeps only
the ambient set, and the thread keyring is cleared (see below).  A later
`setuid` transition is reconciled lazily against the stored euid.  The same
state backs `PR_CAPBSET_READ`/`PR_CAPBSET_DROP` (with `CAP_SETPCAP` and
`CAP_LAST_CAP` checks) and `PR_CAP_AMBIENT` (raise needs the capability in
both permitted and inheritable).

Honest limits: the rest of the kernel's privileged checks (mount,
`sethostname`, chown, key admin, ...) still test `euid == 0` rather than a
capability; there are no file capabilities, securebits, `PR_SET_KEEPCAPS`,
user namespaces or LSM.  Ambient is modelled but only its `prctl` state is
observable (there is no `capget` field for it).

### Keyrings

`add_key(248)`, `request_key(249)` and `keyctl(250)` are implemented over a
bounded static key table (`kernel/src/linux.rs`; wire constants and the
permission model are in `kernel/src/linux_abi/keys.rs`).  Two key types exist:
`user` (bounded payload, readable) and `keyring` (bounded list of linked
serials).  Unknown types return `ENODEV`, like Linux.  Each task has a real
thread keyring, process keyring (per thread group) and session keyring (per
POSIX session); `KEYCTL_GET_KEYRING_ID` creates them on demand and
`KEYCTL_JOIN_SESSION_KEYRING` reuses a same-named keyring owned by the caller
or creates one.  Possession is computed from the thread/process/session
keyrings and their nested keyrings, and selects the possessor permission bits;
otherwise the owner uid is compared against `fsuid`, the owner gid against
`fsgid` and the supplementary groups, then the other bits.  The permission
word has the real `KEY_POS_*`/`KEY_USR_*`/`KEY_GRP_*`/`KEY_OTH_*` layout with
six bits per class; `KEYCTL_SETPERM` rejects undefined bits with `EINVAL` and
`KEYCTL_DESCRIBE` prints Linux's `type;uid;gid;perm;description` form.

Implemented commands: `GET_KEYRING_ID`, `JOIN_SESSION_KEYRING`, `UPDATE`,
`REVOKE`, `CHOWN`, `SETPERM`, `DESCRIBE`, `CLEAR`, `LINK`, `UNLINK`, `SEARCH`,
`READ`, `INVALIDATE`.  `add_key` updates an existing `user` key with the same
description in place (same serial, new payload), links new keys into the
destination keyring, and refuses keyring cycles (`EDEADLK`) and non-keyring
destinations (`ENOTDIR`).  `keyctl_read` on a keyring returns the linked
serials as little-endian `u32`s; a zero buffer length returns the required
size.  Revoked and invalidated keys answer `EKEYREVOKED`/`ENOKEY`; a key with
no remaining references is freed with its payload.

Bounds: 64 keys globally, 32 keys and 16 KiB per owner uid (`EDQUOT`), a
64-byte description, a 32767-byte payload, 32 links per keyring and a search
depth of 8.  Cleanup is lazy but real: every key syscall reaps thread
keyrings of dead threads (and of threads that exec'd), process keyrings whose
thread group is gone, and session keyrings whose session has no live task;
dropping the last reference frees the key and its payload.  A child that
fills the uid quota and exits therefore returns its quota to the parent, which
`tests/linux/sec_probe.c` checks.

Honest limits: no `logon`/`big_key`/asymmetric/trusted/encrypted types, no
`/sbin/request-key` upcall (an absent key is `ENOKEY`), no user, user-session,
group, persistent or request-key-auth keyrings (`ENOKEY`), no key timeouts,
no `KEYCTL_INSTANTIATE`/`NEGATE`/`ASSUME_AUTHORITY`/`GET_SECURITY`/
`CAPABILITIES` (they return `EOPNOTSUPP`, the keyctl error for an unsupported
command).  The session keyring is keyed by session id, so a `JOIN` in one
process is visible to other processes of the same session (Linux keeps it
per-cred); process and thread keyrings are not inherited across `fork` (Linux
shares them through the cred).

### Absent facilities return the Linux error

These calls are explicitly classified instead of falling through to a generic
path, and each returns the error a Linux kernel built without that facility
uses.  None of them fakes success or allocates a descriptor:

| syscall | error | reason |
| --- | --- | --- |
| `perf_event_open(298)` | `ENOSYS` | no PMU driver, perf counters or ring buffer |
| `bpf(321)` | `ENOSYS` | no verifier, interpreter or map implementation |
| `userfaultfd(323)` | `ENOSYS` | no userfault object or fault queue |
| `pkey_mprotect/pkey_alloc/pkey_free(329-331)` | `ENOSYS` | `CR4.PKE` is never enabled, there are no per-VMA key bits and PKRU is not context-switched |
| `landlock_create_ruleset/add_rule/restrict_self(444-446)` | `ENOSYS` | no LSM hook framework or ruleset object |
| `memfd_secret(447)` | `ENOSYS` | no secret-memory pool |
| `map_shadow_stack(453)` | `EOPNOTSUPP` | no CET user shadow stack (the error Linux returns when the CPU lacks CET) |
| `lsm_get_self_attr/set_self_attr/list_modules(459-461)` | `ENOSYS` | no LSM infrastructure |
| `mseal(462)` | `ENOSYS` | the VMA model has no seal bit and `mprotect`/`munmap` do not consult one |

`tests/linux/sec_probe.c` asserts the exact errno for every row, so a future
implementation that silently accepted one of these calls would fail the
suite.  `tests/linux/secabi_test.py` boots the BIOS image with only that
probe for a fast focused loop; `make test-linux` runs it inside the full ABI
suite as well.

### Sandbox flags and seccomp

`prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0)` sets a real per-task flag that is
inherited by fork/vfork/`clone` and preserved across exec; it cannot be
cleared, and `PR_GET_NO_NEW_PRIVS` reports it. `PR_SET_DUMPABLE` accepts the
three Linux values 0/1/2 (others return `EINVAL`) and `PR_GET_DUMPABLE` returns
the stored value. `seccomp(SECCOMP_SET_MODE_STRICT, 0, 0)` enables Linux
strict mode: only `read`, `write`, `_exit` and `rt_sigreturn` are dispatched;
any other syscall kills the offending process with SIGKILL, which `wait4`
reports as `WIFSIGNALED`. Strict mode is inherited and preserved across exec.
`SECCOMP_SET_MODE_FILTER` installs a real classic-BPF filter after a bounded
verifier (4096 instructions, forward jumps only, 4-byte aligned loads inside
the 64-byte `seccomp_data`, 16-word scratch memory).  `ALLOW`, `ERRNO`,
`KILL_PROCESS`, `KILL_THREAD`, `TRAP`, `TRACE` (ENOSYS without a tracer),
`LOG` (allow, no audit backend) and `USER_NOTIF` (ENOSYS) are decoded; the
most restrictive action wins.  A filter install requires
`PR_SET_NO_NEW_PRIVS` **or** `CAP_SYS_ADMIN` in the effective set, exactly
like Linux.  Chains are refcounted, inherited by fork/vfork/clone and
preserved across exec, with copy-on-write nodes so a child install cannot
change the parent.  `SECCOMP_FILTER_FLAG_TSYNC` is implemented: the install
verifies that every live thread of the group already shares the caller's
chain and mode, returns the diverging thread's TID (not an errno) when one
does not, and publishes the new chain to all of them.  `TSYNC_ESRCH` is
accepted with `TSYNC` and kills the diverging thread with `SIGSYS`.
`NEW_LISTENER` has no listener-fd backend and returns `EOPNOTSUPP`, and a
`USER_NOTIF` action on a filter installed without a listener still resolves
the syscall to `ENOSYS` (the Linux behaviour).  `LOG` and `SPEC_ALLOW` are
accepted as hints (there is no audit backend and no speculative execution to
filter).  `SECCOMP_GET_ACTION_AVAIL` accepts flags 0 and a user pointer to a
`u32` action via arg3, returning 0 for the enforced actions and `EOPNOTSUPP`
for anything else (`EINVAL` for nonzero flags, `EFAULT` for a bad pointer).
`SECCOMP_GET_NOTIF_SIZES` reports the real 80/24/64-byte structure sizes, so
a caller can size its buffers before learning that listener fds are
unavailable.  `tests/linux/seccomp_probe.c` and `tests/linux/sec_probe.c`
cover flags, fork/exec inheritance, strict mode, BPF allow/errno/kill/trap,
arch/argument checks, stacked filters, copy-on-write isolation, invalid
programs, the CAP_SYS_ADMIN gate, TSYNC group install and the diverged-TID
return.  See `docs/SECCOMP.md`.

### POSIX timers

`timer_create`/`timer_settime`/`timer_gettime`/`timer_getoverrun`/
`timer_delete` are implemented over a bounded 16-slot, process-owned table.
The clock base is the same CMOS wall clock / PIT uptime split as
`clock_gettime`: `CLOCK_REALTIME` (and coarse/alarm variants) uses wall time,
`CLOCK_MONOTONIC` (and raw/coarse/boottime variants) uses uptime.
`CLOCK_PROCESS_CPUTIME_ID` and `CLOCK_THREAD_CPUTIME_ID` are `EINVAL`
because there is no per-task CPU clock.  Resolution is the 1 ms PIT tick.

`SIGEV_SIGNAL` queues the requested standard signal on the process (no
`siginfo.si_value` payload); `SIGEV_NONE` advances the timer without a
signal.  Notification modes other than those two return `EOPNOTSUPP`.
`TIMER_ABSTIME`, one-shot and interval timers are supported; the overrun
count is the number of expirations skipped while a previous signal was still
pending.  Timers are not inherited by fork, are disassociated by execve, and
are dropped when the process's last leader slot is reaped.  The 17th live
timer returns `EAGAIN`.  `alarm`, `getitimer` and `setitimer` share the same
clock bases and signal delivery; see the administrative-syscall section below.
`tests/linux/timer_probe.c` proves invalid IDs/clocks/notification modes,
one-shot/interval/absolute delivery, overrun, SIGEV_NONE, fork/exec
semantics and the bounded table.

### Administrative syscalls

`tests/linux/admin_probe.c` (run by `make test-linux`) covers this surface.
It asserts both the working state and the exact errno for every deliberately
absent facility; a call that cannot do its job is never a fake success.

**Interval timers and process times.** `getitimer(36)`, `setitimer(38)` and
`alarm(37)` are real per-process timers over the same 1 ms PIT/CMOS clock as
`clock_gettime`.  `ITIMER_REAL` counts wall time and queues `SIGALRM`;
`ITIMER_VIRTUAL` and `ITIMER_PROF` count the thread group's `cpu_ticks` and
queue `SIGVTALRM`/`SIGPROF`.  FerrumOS does not split user and kernel time, so
`ITIMER_PROF` currently observes the same CPU total as `ITIMER_VIRTUAL`; this
is documented rather than presented as a distinct profile clock.  One-shot
and interval timers, `setitimer` old-value readback, `alarm()`'s
rounded-up remaining seconds and zero-value disarm match Linux.  Timers are
process-owned (not inherited by fork) and cleared on exec and leader reap.
`times(100)` returns PIT uptime in `USER_HZ` and writes `struct tms`; `utime`
is the thread group's CPU ticks, `stime` is zero because ticks are not split,
and `cutime`/`cstime` are not accumulated across reaped children.

**Wall-clock discipline.** `settimeofday(164)` and `clock_settime(227)` set
the CMOS/PIT wall-clock base (root only, `CLOCK_REALTIME` only); the
sub-second part is carried in the software correction.  The stored timezone
is returned by `gettimeofday` but is not used to warp the clock.
`adjtimex(159)` and `clock_adjtime(305)` implement a bounded software NTP
clock: `ADJ_SETOFFSET` steps the clock, `ADJ_OFFSET`/adjtime slews at
500 ppm, `ADJ_FREQUENCY` applies a scaled-ppm rate correction, and
`ADJ_MAXERROR`/`ADJ_ESTERROR`/`ADJ_STATUS`/`ADJ_TAI`/`ADJ_TIMECONST` are
stored and reported.  There is no PLL, PPS, leap-second or tick
reprogramming: those status/mode bits are `EINVAL`, `ADJ_TICK` is `EINVAL`,
and a non-root time change is `EPERM`.  `clock_adjtime` returns
`EOPNOTSUPP` for monotonic/CPU clocks and `EINVAL` for unknown clock ids,
matching `do_clock_adjtime`.  Every Linux clock path (`clock_gettime`,
`gettimeofday`, `time`, POSIX timers, timerfd) reads the corrected clock.

**`syslog(103)`** reads the real 16 KiB console dmesg ring:
`READ_ALL`, `READ_CLEAR`, `READ` (non-blocking, advances a cursor over the
current ring snapshot and does not carry absolute sequence numbers across a
wrap), `SIZE_UNREAD` and `SIZE_BUFFER`.  `CLEAR` and the
`CONSOLE_OFF/ON/LEVEL` actions are `ENOSYS`: the console ring has no clear or
loglevel-filter API, and returning success would misreport what the kernel
did.  Non-root callers may read all messages and ask the buffer size, matching
the unrestricted `dmesg_restrict=0` policy.  The ring is the display console's
dmesg buffer; on a boot with no initialized console (pure serial fallback)
READ_ALL is empty, as it would be for an empty Linux printk buffer.

**Quotas.** `quotactl(179)` performs the real ABI work: `QCMD(cmd, type)`
decoding, `type >= MAXQUOTAS` → `EINVAL`, `Q_SYNC` without a device → 0, and
`special` resolution (`ENOENT`/`ENOTBLK`/`ENODEV`).  `quotactl_fd(443)`
validates the descriptor (`EBADF`) and type (`EINVAL`).  Every FerrumOS
superblock has no quota operations, so a valid mounted device returns
`ENOSYS` — exactly what Linux returns when `sb->s_qcop == NULL` (before its
capability check, so no quota command ever reaches the permission split).
FFS2 has no on-disk quota tree; implementing real accounting requires VFS/FFS2
write hooks and an on-disk quota record, which are outside this change.  This
makes the last missing headless-Firefox checklist call ABI-correct while not
pretending quotas are enforced.

**reboot(169)** validates both magics, requires root (`EPERM`), and implements
`RESTART`, `RESTART2` and `POWER_OFF` through the real ACPI/8042 reset and
poweroff paths after a filesystem sync; `HALT` disables interrupts and halts
the CPU.  `CAD_ON/OFF` (no keyboard CAD policy hook), `KEXEC` and
`SW_SUSPEND` are `ENOSYS`; an unknown command is `EINVAL`.

**chroot(161)** installs a per-process lexical root (shared by threads,
inherited by fork, preserved across exec), applies it to absolute paths,
clamps `..` at the root and reports `getcwd` relative to it.  It does not
change the cwd, and the shared VFS still resolves absolute symlink targets
outside the tree; that escape (plus fd-based escape) is a documented limit,
not a security boundary.  `pivot_root(155)` stays `ENOSYS`: it needs a
bind/move of the old root at `put_old` and a mount-tree graft; chroot covers
only the root-switch half.

**I/O priorities.** `ioprio_set(251)`/`ioprio_get(252)` implement the Linux
class/level encoding, `PROCESS`/`PGRP`/`USER` selectors, raw-vs-effective
readback (effective defaults derive from nice as `(nice+20)/5`) and the
`RT`-class root requirement.  FerrumOS has no block I/O scheduler, so the
stored value is compatibility state (like `nice`), not a scheduling promise,
and it is not inherited across fork.

**Mount inquiry.** `statmount(457)` and `listmount(458)` are real read-only
queries over the mount table: unique slot IDs (`1` is the root mount),
parent chains, superblock dev/magic/flags, mount attributes, and
`fs_type`/`mnt_root`/`mnt_point` strings with `EOVERFLOW` when the caller's
buffer is too small.  `listmount` supports `LSMT_ROOT`, ID ordering and
resume-after-`param`; private mount namespaces translate points through their
alias tree.  There are no propagation groups, `mnt_ns_id`/NSFS handles or
mount-attribute changes.  The mount-construction fd API
(`fsopen`/`fsconfig`/`fsmount`/`fspick`/`open_tree`/`move_mount`/
`mount_setattr`) remains `ENOSYS`: there are no filesystem-context or
detached-mount descriptors, no superblock reconfiguration and no mount-tree
move/graft.

**Deliberate ENOSYS classifications** (the Linux x86_64 result for a kernel
built without the facility): `uselib` (sys_ni), old `sysfs`
(`CONFIG_SYSFS_SYSCALL=n`), `_sysctl` (removed in 5.5, sys_ni), `acct`
(no BSD process accounting), `swapon`/`swapoff` (no swap subsystem),
`iopl`/`ioperm` (no I/O bitmap, the `CONFIG_X86_IOPL_IOPERM=n` model),
`create_module`/`init_module`/`delete_module`/`get_kernel_syms`/
`query_module`/`finit_module` (no module loader), `kexec_load`/
`kexec_file_load` (no kexec), `nfsservctl`/`getpmsg`/`putpmsg`/
`afs_syscall`/`tuxcall`/`security`/`vserver` (sys_ni), and all six NUMA
calls `mbind`/`set_mempolicy`/`get_mempolicy`/`migrate_pages`/`move_pages`/
`set_mempolicy_home_node` (single-node `CONFIG_NUMA=n` model).  `ustat(136)`
is also `ENOSYS` with a narrower blocker: VFS `stat` has no per-mount
`st_dev` identity and there is no `dev_t`-to-superblock lookup, so pretending
to resolve the caller's device would be false.  `vhangup(153)` is real over
the caller's PTY controlling terminal (root only; deferred SIGHUP/SIGCONT)
and returns `ENXIO` when there is no controlling tty.


### io_uring (425/426/427)

`io_uring_setup`, `io_uring_enter` and `io_uring_register` implement a
bounded M1 shared-ring subset.  `setup` accepts 2..4096 SQ entries (rounded
to a power of two) plus an optional `IORING_SETUP_CQSIZE`; `SQPOLL`, `IOPOLL`
and all other setup flags are `EINVAL`.  `IORING_FEAT_SINGLE_MMAP` is
advertised: offset 0 maps the SQ ring, CQ ring and CQE array, and
`IORING_OFF_SQES` maps the SQE array.  `enter` consumes published SQEs and
supports `IORING_ENTER_GETEVENTS`; when the CQ ring is full it applies
back-pressure instead of dropping a CQE.  `register` implements registered
files (64) and buffers (16); other register opcodes are `EINVAL`.

Supported SQEs are `NOP`, `READV`, `WRITEV`, `FSYNC`, `READ_FIXED`,
`WRITE_FIXED` and `POLL_ADD`.  `IOSQE_FIXED_FILE` is the only SQE flag.
CQEs carry the SQE `user_data`, the byte count or negative errno in `res`,
and zero flags, in submission order for synchronous opcodes.  There is no
SQPOLL/IOPOLL, linked/drained chain, async worker offload, EXT_ARG timeout or
signal mask, cancellation, provided-buffer selection, personality,
restriction, eventfd registration or registered-buffer page pinning.
Queued `POLL_ADD` requests are bounded at 64 per ring and can only be dropped
by closing the ring.  Ring pages are PMM-backed contiguous allocations shared
through `PTE.SHARED`; fd close/exec/exit teardown and munmap are reference
counted separately so a mapping can outlive its descriptor.  See
`docs/IO_URING.md`; `tests/linux/io_uring_probe.c`,
`tests/linux/io_uring_test.py` and `make test-linux` exercise real file I/O,
CQE ordering, error paths, registered files/buffers, shared-ring threads,
fork inheritance and close-on-exec teardown.

### Namespaces (mount, UTS, PID, IPC)

`unshare(272)` accepts `CLONE_NEWNS` (`0x0002_0000`), `CLONE_NEWUTS`
(`0x0400_0000`), `CLONE_NEWIPC` (`0x0800_0000`) and `CLONE_NEWPID`
(`0x2000_0000`). `setns(308)` accepts a synthetic `/proc/<pid>/ns/{mnt,uts,pid,ipc}`
descriptor and joins that namespace. Both calls require `euid == 0`; there is
no user namespace, so no unprivileged namespace creation exists. User, net,
cgroup and time namespace flags return `EINVAL` instead of pretending to
isolate. Namespace records live in a fixed 12-entry table per kind
(`ENOSPC` when exhausted) and are never reclaimed, so a stale `nsfs`
descriptor can keep an old record addressable until reboot.

**UTS.** `unshare(CLONE_NEWUTS)` copies the current nodename/domainname, and
`sethostname(170)`/`setdomainname(171)` update only the calling namespace
(0..64 bytes, root only, `EINVAL` above 64). `uname(63)` reports the
namespace's nodename and domainname. Children inherit the UTS namespace.
There is no `/proc/sys/kernel/hostname` and no sysctl surface.

**PID.** `unshare(CLONE_NEWPID)` follows Linux's rule that the caller does not
move: it records the new namespace for subsequent children. The first child is
local PID 1, later children and threads receive monotonically increasing local
IDs, and `getpid`, `getppid`/`gettid`, `wait4`/`waitid`, `kill`, `tgkill` and
`pidfd_open` translate between the caller's local IDs and raw scheduler slots.
A child whose parent lives outside its PID namespace observes `getppid() ==
0`. This is **not a full PID namespace**: there is no namespace-init reaping or
kill-on-init-exit, `/proc` still exposes global task IDs and is not per-PID-
namespace, process groups/sessions/pgids remain global, ancestor-to-descendant
signalling by the descendant's local PID is not implemented, and `CLONE_NEWPID`
via `clone3`/`clone` is still refused. The probe checks local PIDs 1 and 2,
`getppid` 0/1, local `wait4`, self-`kill`, `ESRCH` for an unmapped PID, and
that the parent keeps its own ID space.

**Mount.** Each task has a mount namespace with a private table of up to
8 overrides. The initial namespace is the native VFS mount table. A
non-initial namespace maps its logical paths through an internal alias tree
`/.ns<N>/...`: `mount(165)` materializes the target below that tree, so
sibling namespaces and the native shell cannot reach the mount through normal
paths. `umount2(166)` detaches a namespace-owned mount when no other namespace
references it; otherwise it marks the path hidden in this namespace. The alias
tree is reserved and absolute user paths beginning `/.ns` are rejected.
Limits are exact and intentional: block-device sources only (FFS2, FAT32), `MS_RDONLY` or flags 0, no tmpfs/proc/bind/remount/move-mount, mount
targets may not be inside an existing private view, absolute symlink targets
are resolved by the shared VFS (so they do not re-enter the caller's private
view), `/proc/self/mounts` and `/proc/self/mountinfo` are not namespace-aware,
`/proc/self/exe` and recorded exec paths can expose the internal alias for a
binary executed from a private mount, and detached mounts do not reveal the
covered directory. `setns(CLONE_NEWNS)` switches the calling task's view (not
other threads), so a multithreaded process can observe per-thread views unlike
Linux's normal shared behavior.

**IPC.** `CLONE_NEWIPC` allocates a real namespace identity, visible through
`/proc/self/ns/ipc`. System V shared-memory segments, semaphore sets and
message queues are keyed inside that identity, so `unshare(CLONE_NEWIPC)`
gives a process a fresh SysV namespace (existing objects remain in the old
one). POSIX message queues are named, not namespace-keyed. See
[`IPC.md`](IPC.md) for the implemented semantics and limits.

`tests/linux/ns_probe.c` (run by `make test-linux`) covers positive and
negative `unshare`/`setns` results, UTS child/parent isolation and inheritance,
a private FFS2 mount that the parent cannot see, joining the child's mount and
UTS namespaces through `/proc/<pid>/ns/*`, mount cleanup, IPC identity change,
PID 1/2 translation, local `wait4`/`kill`, and the documented `EINVAL`/`EBADF`/
`ENODEV` refusals.

### epoll, EPOLLET and EPOLLONESHOT

The epoll implementation is a bounded polling wait loop over registered
descriptors with per-entry edge state. `epoll_ctl` validates that the target
descriptor is open (`EBADF`). `EPOLLET` delivers one event per observed
readiness transition: it does not repeat while the same readiness persists,
resets when the source is observed not-ready, and reports a new edge after a
drain. `EPOLLONESHOT` disables the entry after one delivery until
`EPOLL_CTL_MOD` re-arms it. Level-triggered readiness, `EPOLLIN`/`EPOLLOUT`/
`EPOLLHUP`, `epoll_wait`/`epoll_pwait` and `EPOLL_CTL_ADD/MOD/DEL` remain
supported. `EPOLLEXCLUSIVE` is refused with `EOPNOTSUPP`: cross-waiter
exclusive wakeup distribution is not meaningful on this single-BSP polling
implementation, and silently treating it as a normal registration would be
wrong. A readiness transition that occurs entirely between two `epoll_wait`
calls with no intervening wait observing the not-ready state is inherently
invisible to polling; callers must drain and re-check. The modern probe covers
ET no-repeat/new-edge, one-shot disarm/re-arm and the exclusive refusal.

### Assessed but not implemented

* Signalfd now exposes the bounded queue, but see the signal section for the
  missing `SI_TIMER`/fault/seccomp payloads.
* `pidfd_getfd` has no full ptrace credential/LSM model.
* `openat2` `RESOLVE_NO_XDEV`/`RESOLVE_NO_MAGICLINKS`/`RESOLVE_IN_ROOT` and
  intermediate-symlink tracking under `RESOLVE_NO_SYMLINKS` are not
  implemented.
* `CLONE_PIDFD|CLONE_THREAD` (leader-only handle table; no `PIDFD_THREAD`),
  clone3 `set_tid`, `cgroup` and non-`SIGCHLD` exit signals
  are not implemented.

## Process-control, signal queues and futex2

This milestone implements the POSIX signal-queue/control family and a coherent
ptrace subset on top of the existing dispatcher.  Every path below is covered
by `tests/linux/procabi_probe.c` in `make test-linux`.

### Signal queue and wait calls

* `SigState` owns a fixed 64-entry `siginfo` queue (`SIGQ_MAX`) in the same
  heap block as the action table.  Standard signals coalesce (the newest
  record replaces the old one); real-time signals (`32..64`) queue separately
  and `EAGAIN` when the bounded queue is full.  Raising and dequeuing a signal
  never allocates.
* `rt_sigpending(2)` returns `pending & blocked`; `sigsetsize` may be
  0..8 and larger values are `EINVAL`.
* `rt_sigtimedwait(2)` requires `sigsetsize == 8`, consumes one selected
  queued signal plus its `siginfo`, accepts a relative `timespec` (`0` polls),
  returns `EAGAIN` on timeout and `EINTR` when an unrelated deliverable
  signal arrives.
* `rt_sigqueueinfo(2)`/`rt_tgsigqueueinfo(2)` validate the 128-byte record,
  the signal number, sender/pid permissions (`SI_QUEUE`, `SI_USER` and
  `SI_TKILL` rules), and preserve the supplied `sigval` payload.  `kill` and
  `tgkill` now queue `SI_USER`/`SI_TKILL` sender information instead of a bare
  bit.  Thread-directed sends still land in the process-wide queue, so two
  threads can consume each other's thread-directed signals.
* `rt_sigsuspend(2)` installs the temporary mask, blocks until a handled,
  stop or fatal signal is deliverable, restores the caller's mask and returns
  `EINTR`.  The handler therefore runs with the *restored* mask because this
  kernel has no restart-block mechanism; Linux keeps the temporary mask until
  the handler returns.
* `pause(2)` blocks until a handled/stop/fatal signal is deliverable and
  returns `EINTR`; ignored and default-ignored signals do not wake it.
* `tkill(2)` resolves the TID, applies the same-uid/root (or same-thread-
  group) permission rule, queues `SI_TKILL`, and returns `ESRCH`/`EINVAL` for
  bad targets/signals.
* `SA_SIGINFO` handlers now receive a real 128-byte `siginfo_t` at `%rsi`
  (the signal frame grew from 168 to 296 bytes to hold it).  The `ucontext`
  pointer remains a private frame, not a POSIX `ucontext_t`.

### ptrace subset

`ptrace(2)` supports `PTRACE_TRACEME`, `ATTACH`, `CONT`, `SYSCALL`, `KILL`,
`DETACH`, `PEEKTEXT`, `PEEKDATA`, `POKETEXT`, `POKEDATA`, `PEEKUSER`,
`POKEUSER`, `GETREGS`, `SETREGS`, `GETSIGINFO`, `SETSIGINFO`,
`SETOPTIONS`, `GETEVENTMSG` and a tracer-side `wait4`/`waitid` report.

* A tracee stops on its own kernel path for every signal (signal-delivery
  stop) and, when armed by `PTRACE_SYSCALL`, at syscall entry and exit.  The
  stop snapshots `struct user_regs_struct` (27 registers), so
  `GETREGS`/`SETREGS`/`PEEKUSER` see and change the live image.
* `PTRACE_CONT`/`SYSCALL`/`DETACH` inject the requested signal; signal 0
  suppresses the signal that caused the stop.  `PTRACE_KILL` queues SIGKILL.
  `PTRACE_DETACH` clears the relation and resumes.
* `PTRACE_O_TRACESYSGOOD` reports `SIGTRAP|0x80` (0x85), `PTRACE_O_TRACEEXEC`
  produces a `PTRACE_EVENT_EXEC` stop (otherwise a successful traced `execve`
  queues SIGTRAP), and `PTRACE_O_EXITKILL` SIGKILLs the tracee when its tracer
  exits.  Other option bits are `EINVAL` rather than silently accepted.
* Tracer death (normal exit or SIGKILL) detaches/resumes stopped tracees and
  clears the relation.  A tracee that is `exit_group`'d as a sibling is only
  cleaned at reap.
* Bounded model: one process-level tracer per thread-group leader; no
  `PTRACE_SEIZE`/`INTERRUPT`/`LISTEN`, single-step, FPU/XSTATE or regset
  transfer, no hardware breakpoints, no `PTRACE_O_TRACEFORK/VFORK/CLONE`,
  no LSM/yama/dumpable gate beyond same-uid/root, no syscall-info, and no
  exit reporting when the tracer is not the tracee's parent.  Requests in the
  recognised-but-unimplemented set return `EOPNOTSUPP`; unknown requests
  return `EIO`.

### Robust lists, kcmp, scheduling and personality

* `set_robust_list(2)` stores the per-task head after requiring the 24-byte
  x86_64 ABI size; `get_robust_list(2)` returns the head and length with a
  same-uid/root permission check.  Thread exit walks at most 2048 nodes,
  marks a futex owned by the dying TID with `FUTEX_OWNER_DIED`, and wakes its
  waiters.  `execve` clears the head.  List nodes must be ordinary user
  memory; malformed lists simply stop the walk.
* `kcmp(2)` compares `KCMP_FILE` open-file descriptions, `KCMP_FILES` tables,
  `KCMP_VM` PML4s and `KCMP_SIGHAND` signal tables; `KCMP_FS`/`KCMP_IO`
  return 3 (different, no ordering) for distinct tasks and 0 for the same
  task; `KCMP_SYSVSEM` is 0 because no SysV undo lists exist.
  `KCMP_EPOLL_TFD` uses a 16-byte `kcmp_epoll_slot` and only matches offset 0.
  Invalid types are `EINVAL`, unknown pids `ESRCH`, bad fds `EBADF`.
* `sched_setattr(2)`/`sched_getattr(2)` validate `sched_attr.size`
  (`48..4096`; setattr returns `E2BIG` below that), nonzero extension bytes
  (`E2BIG`), flags (`EINVAL`, `EOPNOTSUPP` for util-clamp), policy, priority
  and pid permissions.  `SCHED_OTHER`/`BATCH`/`IDLE` are stored; `FIFO`/`RR`
  and `DEADLINE` return `EPERM` because there is no RT/deadline scheduler.
  getattr reports size `min(request, 56)`, nice, policy, flags and
  `util_min=0`/`util_max=1024`.  Nice is mapped to a scheduler bucket with
  `priority_for_nice` and re-buckets a queued task; it is not a full CFS
  weight, and policy is not inherited across fork.
* `personality(2)` stores the full 32-bit value per task and returns the old
  one; `0xffffffff` queries.  It does not switch 32-bit exec or change any
  address-space layout (there is no i386 emulation), and a forked child
  starts with personality 0 (exec preserves the value).
* `restart_syscall(219)` returns `-EINTR`, matching Linux with no saved
  restart block.  This kernel never edits a syscall number into a restart
  block, so `SA_RESTART` is still not modeled.
* `modify_ldt(154)` is `ENOSYS`: this kernel has no LDT (the equivalent of
  `CONFIG_MODIFY_LDT_SYSCALL=n`), and `set_thread_area`/`get_thread_area`
  are `ENOSYS` exactly as Linux x86_64 `sys_ni_syscall`.

### Futex2 and process memory

* `futex_waitv(2)` implements 1..128 waiters, `FUTEX_32` plus
  `FUTEX_PRIVATE_FLAG`, an absolute `timespec` with
  `CLOCK_MONOTONIC`/`CLOCK_REALTIME`, value pre-checks, `EAGAIN` mismatch,
  `ETIMEDOUT`, `EINTR`, and returns the woken waiter index.  The bounded
  waiter table is shared and now has 256 entries; a full table returns
  `EAGAIN`.
* `futex_wake(454)` takes the futex2 u32 size flag, a nonzero 32-bit wake
  mask and returns the number of waiters woken.  `futex_wait(455)` uses the
  same flags plus an absolute timeout and the mask as a bitset.
  `futex_requeue(456)` takes exactly two `futex_waitv` entries, validates the
  source value, wakes up to `nr_wake` and moves up to `nr_requeue` waiters.
  U8/U16/U64 sizes and `FUTEX2_NUMA` are `EINVAL`.  Private futexes are keyed
  by `(PML4, address)`; shared futexes (no `FUTEX_PRIVATE_FLAG`) are keyed by
  the physical page plus in-page offset, so a `MAP_SHARED` anonymous or file
  mapping is one futex across a forked address space.  A shared word that is
  not mapped falls back to the per-PML4 key.
* `process_madvise(2)` accepts a pidfd and up to 1024 iovecs, imports the
  whole array first, requires root for another process (the surrogate for
  `CAP_SYS_NICE`), allows `MADV_WILLNEED`/`COLD`/`PAGEOUT` remotely and the
  ordinary `madvise` advice set for self, and applies `DONTNEED`/`FREE` by
  dropping private pages.  Remote destructive advice returns `EINVAL`
  (pre-6.13 Linux).
* `process_mrelease(2)` accepts a pidfd for a SIGKILLed zombie (exit signal
  SIGKILL) with no live CLONE_VM siblings, drops its mapped user pages
  (keeping VMAs/page tables until reap), and returns `0`; a live or
  non-SIGKILL exit is `EINVAL`, a bad handle `EBADF`, a reaped target
  `ESRCH`.

## File timestamps: stat/statx, utimensat and futimens

`stat`, `lstat`, `fstat`, `newfstatat` and `statx` fill all three
`atime`/`mtime`/`ctime` fields (whole seconds; `tv_nsec` is zero).  The values
come from the mounted filesystem, not from a VFS cache:

| Filesystem | atime | mtime | ctime | `utimensat` persistence |
| --- | --- | --- | --- | --- |
| memfs (`/`, `/tmp`, `/etc`) | RAM | RAM | RAM | in-memory node metadata |
| initrd files | boot time | boot time | boot time | `EROFS` (embedded image) |
| FFS2 rw | inode `atime_ns` | inode `mtime_ns` | inode `ctime_ns` | one COW metadata commit (same barriers as every FFS2 write) |
| FAT32 | DOS write time | DOS write time | DOS write time | rewrites the 32-byte directory entry in place, then flushes; atime/ctime are dropped |
| devtmpfs (`/dev`) | 0 | 0 | 0 | permission-checked no-op (no backing inode) |

The non-obvious mappings are deliberate and lossy:

* **FFS2** stores nanoseconds on disk.  `utimensat` takes whole seconds and
  stores them scaled to nanoseconds; `stat`/`statx` report whole seconds with
  `tv_nsec = 0`, so a caller-supplied nanosecond value is not preserved.
  `utimensat` always advances `ctime` to the current RTC second.  `btime` is
  stored by FFS2 but not exposed: `statx` advertises only `STATX_BASIC_STATS`
  and leaves `stx_btime` zero.  There is no birth-time API.
* **FAT32** has one DOS date/time with two-second resolution and no timezone
  field.  FerrumOS interprets and writes it as UTC (QEMU's RTC default), and
  reports it as atime, mtime and ctime.  The root directory has no directory
  entry to update, so `utimensat` on a FAT32 mount root returns `EOPNOTSUPP`.
* **No read-atime updates**: reads never change atime (there is no `relatime`
  policy).  atime is set at create and by `utimensat` only.
* Pre-epoch seconds are clamped to zero because on-disk metadata is unsigned;
  `tv_nsec` values outside `0..=999999999`, `UTIME_NOW` and `UTIME_OMIT` are
  `EINVAL`.

Permission checking mirrors Linux `setattr_prepare`: root bypasses DAC;
explicit timestamps require ownership (or, for legacy `utime(2)`, write
permission); `UTIME_NOW`/`UTIME_OMIT` accept the owner or a caller with write
permission; a read-only mount and initrd files return `EROFS`.  Symlink
timestamps work with `AT_SYMLINK_NOFOLLOW` on memfs and FFS2 because the link
inode has its own mtime; following a dangling link returns `ENOENT`.
FAT32 has no symlinks at all.

`utimensat(dirfd, path, times, flags)` (280), `futimens(fd, times)` (the Linux
convention `utimensat(fd, NULL, times, 0)`, plus `AT_EMPTY_PATH` with an empty
path) and legacy `utime(path, struct utimbuf*)` (132) are implemented.
`AT_SYMLINK_NOFOLLOW` is accepted; unknown flag bits are `EINVAL`.  A missing
path is `ENOENT`, an unreadable times array is `EFAULT`, and a descriptor that
is not a regular file/directory is `EINVAL` for `futimens`.

Proven by `tests/linux/utime_probe.c` (run from `make test-linux`): a fresh
`/tmp` file has a post-2020 non-zero mtime; `utimensat` sets exact atime/mtime;
`futimens` with `UTIME_OMIT` + `UTIME_NOW` preserves atime and advances mtime;
`statx` maps the fields; a `/disk` FFS2 timestamp survives close/re-stat;
an FFS2 file's timestamps are verified on disk with the independent host
`ffs2-read` tool after QEMU exits; a FAT32 file's DOS write time is updated in
place; and `ENOENT`/`EFAULT`/bad-flags errors match the expected errno.

## Proven: IPC and terminal primitives

`python3 tests/linux/ipc_test.py` runs a static glibc process that exercises
the IPC layer end to end:

* AF_UNIX `SOCK_STREAM`, `SOCK_DGRAM` and `SOCK_SEQPACKET`, both on a
  `/tmp` filesystem path and in the abstract namespace, plus `socketpair`;
* `SCM_RIGHTS` fd passing (a memfd is passed to a pthread, mapped with
  `MAP_SHARED`, and the sender observes the receiver's write);
* `SO_PEERCRED` and `SO_PASSCRED`/`SCM_CREDENTIALS`;
* `memfd_create`, `ftruncate`, two shared views, seals and `msync`;
* `/dev/ptmx` + `/dev/pts/N`, `TCGETS`/`TCSETS`, `TIOCGWINSZ`,
  canonical line input, echo and `isatty`;
* `pipe2`, `fcntl` `O_NONBLOCK` and `poll` readiness/timeout/wakeup;
* real multi-process System V IPC: `shmget`/`shmat`/`shmdt`/`shmctl`
  (shared physical pages, `IPC_PRIVATE`/`IPC_CREAT`/`IPC_EXCL`/`IPC_RMID`,
  `nattch`, `SHM_RDONLY`), `semget`/`semop`/`semctl`/`semtimedop` (blocking
  wait queues, `IPC_NOWAIT`, timeouts, `SEM_UNDO`) and
  `msgget`/`msgsnd`/`msgrcv`/`msgctl` (typed/prioritised messages,
  `MSG_NOERROR`/`MSG_EXCEPT`/`MSG_COPY`, full-queue blocking);
* POSIX message queues: `mq_open`/`mq_unlink`/`mq_timedsend`/
  `mq_timedreceive`/`mq_notify`/`mq_getsetattr`, priority ordering, timed
  waits, `SIGEV_SIGNAL` notification and descriptor lifetime across `fork`.

See [`IPC.md`](IPC.md) for the exact SysV/mqueue semantics, bounds and gaps.
[`IPC_ABI.md`](IPC_ABI.md) remains the AF_UNIX/memfd/PTY reference. Process/exec/
signal/epoll support now exists and real PIE `dash` runs pipelines through the
in-tree ld.so, but terminal job control and termios-driven signal delivery
(`VINTR` → SIGINT) are still absent, so an interactive PTY shell is not yet
claimed; the PTY is tested as a raw device.

## Not proven: Firefox, Zen and general Linux userspace

Firefox and Zen **do not run on FerrumOS**. The static glibc proof does not
change that. The measured dependency and syscall evidence in
`compat/docs/FIREFOX_FEASIBILITY.md` and `compat/artifacts/` shows:

* Firefox 160.0.1 bundle: **331 MiB extracted**, `firefox-bin` is PIE with
  `PT_INTERP=/lib64/ld-linux-x86-64.so.2`, and `libxul.so` is **181.6 MiB**
  of PT_LOAD span with **49 direct DT_NEEDED** entries.
* `ldd libxul.so` closes over **90 shared libraries** (47.5 MiB of system
  libraries on the measurement host).
* A headless host startup uses **100 unique Linux syscalls**, dominated by
  `futex` (4,427), `mmap` (2,237), `mprotect` (1,810), `poll` (2,167),
  `openat` (1,588), `recvmsg`, `epoll_wait`, `clone3`, `execve`, `socket`,
  `sendto` and `statx`.
* GTK needs a display server (X11 or Wayland), fontconfig, D-Bus, NSS, a
  writable profile, certificates, locale/timezone data, and a sandbox
  (seccomp filters/namespaces). FerrumOS has strict seccomp and a bounded
  classic-BPF filter mode with `TSYNC`, per-thread capability sets and
  bounded mount/UTS/PID/IPC namespaces, but no user-notification listener,
  user/network/cgroup namespaces or LSM.
* The current Linux layer supports static, dynamic ET_EXEC and PIE main
  images plus a high mmap arena with anonymous demand paging, COW fork and
  32 MiB of bounded file-backed page cache.  Mounted-file `MAP_PRIVATE` and
  `MAP_SHARED` mappings are demand-paged; clean unreferenced cache pages are
  evictable; dirty shared pages are written by `msync`/`munmap`.  There is
  still no swap, anonymous reclaim, reverse mapping, writeback daemon or
  dirty-page eviction.  The ELF loader still reads an executable (8 MiB cap)
  into memory eagerly and copies `PT_LOAD` segments, so a 181 MiB libxul
  needs the next loader milestone even though the mmap/page-cache path is
  proven for a 64 MiB file.
  `munmap`, `mremap` and private/file-backed `madvise(MADV_DONTNEED)` release
  pages with COW/REF/cache accounting; shared-file cache pages and memfd
  mapping refcounts are released at address-space teardown. Threads, real futex,
  descriptor passing, fork/vfork, execve (including PIE through ld.so),
  wait4, waitid, basic signals, pipes/dup/sendfile, poll, epoll, eventfd,
  timerfd, POSIX timers, `signalfd`, `openat2`, `clone3`, `pidfd_getfd`, file
  locks and TTY job control now work (see `make test-ptyjob`, `test-threads`
  and `tests/linux/lock_probe.c`). `EPOLLEXCLUSIVE` is still refused (the
  polling core supports `EPOLLET`/`EPOLLONESHOT` but not cross-waiter
  exclusive wakeups), and the syscall gaps above (seccomp user-notif,
  user/network namespaces, full signal siginfo, page cache) remain real
  blockers for Firefox/GTK.

Running the real Firefox binary therefore requires a much wider syscall/VM
layer (anonymous demand paging, COW fork and a bounded demand-paged file
cache now exist, but the ELF loader still eagerly reads an 8 MiB-capped
executable, and broader threads/signals/epoll/exec coverage is still
required), a display server and GTK stack, then packaging the browser bundle
into a filesystem large enough. FFS2 supports files over 256 MiB but the
default `/disk` is 384 MiB; the 331 MiB Firefox bundle plus ~47.5 MiB of
system libraries does not leave room for normal OS data, so storage sizing
remains a real constraint. None of that is claimed here.

## Syscall coverage audit (linuxabi3, 2026-11)

`tests/linux/syscall-matrix.tsv` is the complete, generated matrix of every
number in `kernel/src/linux_abi/numbers.rs` (379 rows) against the live
dispatch in `kernel/src/linux.rs` and the direct probe references in
`tests/linux/*.c`.  Regenerate it with:

```sh
python3 tests/linux/syscall_matrix.py           # rewrite the TSV
python3 tests/linux/syscall_matrix.py --check   # what test-linux runs
```

Summary after the merged namespace/security/administrative milestones and the file-AIO completion batch:
**312 numbers live**, **67 ENOSYS**, 252 numbers referenced by a probe (raw
`SYS_*` or the matching libc wrapper in `tests/linux/*.c`), and 100 numbers in
the host headless Firefox checklist (`tests/linux/required-syscalls.txt`).  Every
checklist call now has a handler, but one of them is intentionally
ABI-correct rather than functional: `quotactl` returns the Linux
`ENOSYS`-for-`s_qcop == NULL` result because no FerrumOS superblock has a
quota subsystem (see the administrative section).  The namespace surface is a
documented subset, not full Linux namespaces.  Do not read the 237 as "Linux
ABI complete": the live column includes intentional subsets (see the `notes`
column) and some numbers are absent by design (user/net/cgroup namespaces,
quota accounting, NUMA policy, ...).  The matrix is the authority; this prose
only highlights the browser/toolkit-relevant pieces.

### Calls added/corrected in this milestone

All of these are in `kernel/src/linux.rs` with probes in
`tests/linux/abi_gap_probe.c`; `make test-linux` asserts both the positive and
the negative cases.

* **`rseq(334)`** — `long rseq(struct rseq *area, uint32_t len, int flags,
  uint32_t sig)`.  Registration accepts `flags == 0`, `32 <= len <= 4096`, a
  32-byte aligned user pointer below `0x8000_0000_0000`, and writes
  `cpu_id_start = cpu_id = 0` (Linux ring-3 tasks are BSP-pinned to CPU 0).
  Unregistration accepts `RSEQ_FLAG_UNREGISTER` with either the legacy
  `(NULL, 0)` form or the registered `(area, len)` form and returns `EINVAL`
  for an unregistered task, a wrong area/length, a misaligned pointer, a short
  length or unknown flags.  A second registration replaces the first (Linux
  returns `EBUSY`; glibc registers once per thread, so this is not observable
  to it).  There is no restartable-sequence handler, no `rseq_cs` preemption
  abort and no migration update; if Linux tasks ever become migratable this
  call must update `cpu_id` on context switch or revert to `ENOSYS`.
  A plain `fork` child inherits the parent's registration (pointer into the
  COW image, CPU 0); a `CLONE_VM` thread/vfork child and `execve` clear it,
  matching Linux.  glibc 2.35+ uses the call for `sched_getcpu()`.
* **`epoll_pwait2(441)`** — `int epoll_pwait2(int epfd, struct epoll_event
  *events, int maxevents, const struct timespec *timeout, const sigset_t
  *sigmask)`.  A NULL timeout means "infinite" but the polling core caps it at
  600,000 ticks (10 minutes).  `tv_sec < 0`, `tv_nsec < 0` and `tv_nsec >=
  1e9` are `EINVAL`; sub-millisecond timeouts round up to one tick; a bad
  timeout pointer is `EFAULT`.  The sigmask is accepted and ignored, exactly
  like the existing `epoll_pwait`; pending signals are checked between polls.
* **`faccessat2(439)`** — `int faccessat2(int dirfd, const char *path, int
  mode, int flags)`.  Supports `AT_EACCESS` (effective uid/gid),
  `AT_SYMLINK_NOFOLLOW` (checks the link itself) and `AT_EMPTY_PATH` (empty
  path plus a real file descriptor).  `mode` bits outside 0..7 and unknown
  flags are `EINVAL`; an empty path without `AT_EMPTY_PATH` is `ENOENT`.
  The legacy `faccessat(269)` ignores the fourth register (Linux's
  three-argument ABI) and uses real IDs; `access(21)` was also corrected to
  use real IDs instead of the VFS fsuid.  Devfs/PTY paths remain always
  accessible.
* **`fchmodat2(452)`** — `int fchmodat2(int dirfd, const char *path, mode_t
  mode, int flags)`.  Supports flags 0, `AT_SYMLINK_NOFOLLOW` and
  `AT_EMPTY_PATH`; unknown flags are `EINVAL`.  Chmod on a symlink itself
  returns `EOPNOTSUPP` (VFS symlink modes are immutable); `AT_EMPTY_PATH`
  operates on the descriptor's node.  The legacy `fchmodat(268)` ignores the
  fourth register, matching Linux.  glibc 2.39 uses `fchmodat2` for
  `fchmodat(..., AT_SYMLINK_NOFOLLOW)`.
* **`sched_setparam(142)`, `sched_getparam(143)`, `sched_setscheduler(144)`,
  `sched_getscheduler(145)`** — `struct sched_param` is the 4-byte
  `sched_priority` field.  FerrumOS implements only `SCHED_OTHER` (0) with
  priority 0.  `sched_setscheduler` with FIFO/RR/BATCH/IDLE/DEADLINE returns
  `EPERM` (the unprivileged-Linux result for RT), an unknown policy returns
  `EINVAL`, and a non-zero SCHED_OTHER priority is `EINVAL`.  The `pid`
  argument may be 0 or any TID/TGID in the caller's thread group; other live
  pids are outside this kernel's scheduling-control scope and report `ESRCH`,
  negative pids `EINVAL`, and a NULL `sched_param` `EFAULT`.  `sched_getparam`
  and `sched_getscheduler` are on the host Firefox checklist.  `getpriority`/`setpriority` also map nice to a
  scheduler class through `priority_for_nice` (5 nice units per level, clamped
  7..13); a queued task is re-bucketed.  This is a coarse class mapping, not a
  CFS weight.

### Meaningful remaining gaps for GTK / Firefox / toolkits

The browser stack does not run, so none of this is a Firefox parity claim.
Ordered by what blocks real applications first:

1. **seccomp maturity** — classic-BPF `SECCOMP_SET_MODE_FILTER`, strict
   mode, per-task filter chains and `TSYNC` exist (see `docs/SECCOMP.md`), but
   user notification/listener fds, an audit log, ptrace tracing and
   speculative-store filtering are absent.  Firefox/Chromium sandboxes also
   need namespaces: bounded mount/UTS/PID/IPC namespaces exist, but user,
   network, cgroup and time namespaces do not.
2. **Namespaces / sandbox filesystem API** — mount, UTS, PID and IPC
   namespaces now have a bounded implementation (`unshare`/`setns`/`mount`/
   `umount2`), and `chroot(2)` sets a per-process lexical root; user, network,
   cgroup and time namespaces, `pivot_root`, `open_tree`, `move_mount`,
   `mount_setattr`, `fsopen`/`fsconfig`/`fsmount`, tmpfs/proc/bind mounts and
   mount propagation are still absent.  `statmount`/`listmount` can inspect
   the existing mount table.  The exact limits are in the namespace section
   above.  A container runtime cannot be hosted yet.
3. **Page cache and file-backed mmap maturity** — large libxul/GTK libraries
   need a file-backed page cache, reclaim and MAP_SHARED writeback.  This
   branch deliberately did not touch `mmap`/VMA/page-cache code; that work is
   active in other worktrees.  `memfd` seals, `memfd_secret` and
   `MADV_HUGEPAGE`/`MADV_COLLAPSE` are absent.
4. **Signals** — basic signals, signalfd, `siginfo` queueing and
   `rt_sigpending`/`rt_sigtimedwait`/`rt_sigsuspend`/`rt_sigqueueinfo`/
   `rt_tgsigqueueinfo` now work with real `SI_QUEUE`/`SI_USER`/`SI_TKILL` and
   `SI_CHLD` records.  `SA_RESTART`, restart blocks, alternate-stack
   `SA_ONSTACK` delivery, fault/seccomp `siginfo` detail and `sigwaitinfo`
   corner cases remain limited.
5. **POSIX timers** — `timer_create`/`timer_settime`/`timer_gettime`/
   `timer_getoverrun`/`timer_delete` now work over a bounded 16-slot
   process-owned table (`SIGEV_SIGNAL`/`SIGEV_NONE`, one-shot/interval/
   `TIMER_ABSTIME`, millisecond PIT resolution).  `SIGEV_THREAD`,
   `SIGEV_THREAD_ID`, `siginfo.si_value` delivery and CPU-clock timers are
   absent; `alarm`, `getitimer` and `setitimer` remain absent.
6. **Async/zero-copy file and socket calls** — `splice`, `tee`,
   `copy_file_range` and `sendfile` (regular file → socket/pipe) now work
   with bounded kernel-buffer copies (see the data-movement section), but
   there is no zero-copy page handoff, reflink, `vmsplice`, `preadv`/
   `pwritev`/`preadv2`/`pwritev2`, and `sendmmsg`/`recvmmsg` remain limited to
   their existing loop forms.  Large copies and DNS batching therefore do not
   get Linux's fast paths.
7. **Process inspection/control** — `process_vm_readv`/`process_vm_writev`
   implement the same-uid/gid attach check with partial counts, and a bounded
   `ptrace` (TRACEME/ATTACH/CONT/SYSCALL/peek/poke/GETREGS/SETREGS/
   SETOPTIONS), `kcmp`, `process_madvise` and `process_mrelease` now exist;
   see the process-control section for the exact subset.  `perf_event_open`
   and pidfd thread-specific semantics (`PIDFD_THREAD`) are still absent.
8. **io_uring maturity** — `setup`/`enter`/`register` now implement a bounded
   shared-ring M1 (NOP/READV/WRITEV/FSYNC/READ_FIXED/WRITE_FIXED/POLL_ADD,
   registered files/buffers).  SQPOLL/IOPOLL, worker offload, linked chains,
   EXT_ARG timeouts, cancellation and provided-buffer selection remain absent.
   Nothing in glibc/GTK requires io_uring, but servers and some runtimes probe
   it; see `docs/IO_URING.md` for the exact limits.
9. **futex extensions** — legacy futex WAIT/WAKE/BITSET/REQUEUE/CMP_REQUEUE
   and futex2 `futex_waitv`/`futex_wake`/`futex_wait`/`futex_requeue` work;
   robust lists are walked on thread exit.  PI/requeue-PI and NUMA futexes
   are absent.
10. **Scheduling/NUMA** — `sched_setattr`/`sched_getattr` validate and store
    OTHER/BATCH/IDLE attributes, and nice is mapped to a scheduler bucket
    (`priority_for_nice`); there is no RT/deadline scheduler or full CFS
    weighting.  `mbind`, `set_mempolicy`, `get_mempolicy`, `move_pages`,
    `migrate_pages` and `set_mempolicy_home_node` return the Linux
    single-node `ENOSYS`.  CPU affinity is accepted but ring-3 tasks are
    pinned to CPU 0; sched policy priority queries and the RR interval query
    are implemented.
11. **Filesystem metadata** — no xattrs (`setxattr` family, `*xattrat`), ACLs,
    quotas, `name_to_handle_at`, `open_by_handle_at`, `cachestat`, or
    `readahead`; `statx` returns basic stats without btime/mount-id/DIO
    alignment.  `truncate` (the path-based call) and `creat` are absent even
    though `ftruncate`/`open(O_TRUNC)` work; glibc/coreutils normally avoid
    them.
12. **Security/VM hardening** — no KPTI; ASLR is the bounded M1 subset only
    (per-exec stack base, high-mmap cursor, PIE/ET_DYN load bias and ld.so
    base, honoring `ADDR_NO_RANDOMIZE`) with no kernel-stack/vDSO
    randomization and no full `mmap_rnd_bits` parity; native images and
    kernel virtual layouts stay deterministic.  No `landlock`, no `memfd_secret`, no protection keys
    (`pkey_*`), no `mseal`, no CET shadow stacks (`map_shadow_stack`),
    no `userfaultfd`.
13. **Device/GPU surface** — `ioctl` is a driver-specific subset (console,
    PTY, evdev, DRM/KMS, audio) and does not cover the full DRM/GBM/EGL ioctl
    range; there is no `/dev/dri` render-node parity claim.
14. **Networking** — the e1000 path is IPv4 with IPv6 loopback only; there is
    no external IPv6/NDP, VLAN or link-state event surface.  `sendmmsg`/
    `recvmmsg` are sendmsg/recvmsg loops, not kernel batched I/O.
15. **Bounded kernel tables** — `eventfd` and `timerfd` each have 8 slots and
    `epoll` now has 32 (raised from 4 during this milestone because the ABI
    suite legitimately exhausted it).  Closing a descriptor does not yet
    return the slot: the slot is tied to the global table, not to the last
    `OpenFile` reference.  This is fine for the measured Firefox/GTK probes
    (one or two epoll instances) but is a real long-running leak, and the
    correct fix belongs in the fd-table/OpenFile teardown outside this
    branch's scope.

### Scope/overlap note

This milestone changed only `kernel/src/linux.rs`, the pure constants/parser
in `kernel/src/linux_abi/namespace.rs`, `tests/linux/`, `docs/LINUX_ABI.md` and
`docs/PROCESS_ABI.md`.  It did not touch the VFS/FS drivers, page cache,
`/proc` streams, browser/TLS, Wayland/desktop, net/virtio, audio/USB, D-Bus,
SMP or scheduler internals.  The `sched_*` calls read the existing task table
and never migrate or reprioritize a task; `rseq` and the namespace records
depend on the current BSP-pinning invariant.  The page-cache and `/proc` work
in other worktrees will need to rebase the matrix
(`python3 tests/linux/syscall_matrix.py`) if they add dispatch arms.

The administrative batch (this section) changed only `kernel/src/linux.rs`,
`kernel/src/linux_abi/{admin,mod}.rs`, `tests/linux/{admin_probe.c,abi_test.py,
syscall_matrix.py,syscall-matrix.tsv}`, `docs/LINUX_ABI.md` and
`docs/PROCESS_ABI.md`.  It did not touch the VFS/FS drivers, page cache,
`/proc` streams, net, browser/TLS, Wayland/desktop, audio/USB, D-Bus, SMP or
io_uring.  `quotactl` deliberately stops at the no-quota superblock result
because real quota accounting needs VFS/FFS2 write hooks and an on-disk quota
tree, both outside this scope; `ustat`, modules, kexec, swap, iopl/ioperm,
NUMA policy and the mount-construction fd API are documented `ENOSYS`
classifications, not stubs that report success.

## Browser that does run

The from-scratch ring-3 browser is the working graphical browser:

```sh
run /bin/browser about:ferrum
run /bin/browser http://10.0.2.2:8000/
```

It parses HTML, applies the in-tree CSS cascade, renders tables/lists/cards,
follows links, renders `file://` pages and fetches `http://` pages through the
e1000/TCP stack. Page `<script>` runs in a compact no-alloc ES5-subset
interpreter (arrays, functions, control flow, `document.write`,
`document.title`, and `getElementById` text setters); it is not a full
JavaScript engine. Evidence screenshots: `build/browser-about.png`,
`build/browser-http.png` (HTTP 200, title `BROWSER-HTTP-OK`),
`build/browser-file.png`, `build/browser-tls.png` (TLS explicitly unsupported),
`build/browser-js.png` (`JS-OK 42353`, `JS-COUNT 42`, `JS-SUM 55`), and
`build/browser-scroll-{before,after}.png`.

## Real JavaScript engine: QuickJS through the Linux ABI

The in-tree browser's ES5 subset is not a modern engine. A real **ES2020**
engine is proven separately: QuickJS 2024-01-13 is built as a **2,272,856-byte
static glibc** `qjs` and executed by the Linux ABI from FerrumFS:

```text
ferrum:/# linux /disk/bin/qjs /disk/modern.js
linux: pid 2 started (/disk/bin/qjs)
ES2020 class 42
ES2020 arrow 42
ES2020 template hello FerrumOS 42
ES2020 destructuring 1 2 3 10 [3,4,5]
ES2020 spread 1,2,3,4
ES2020 map 3 a,b,c
ES2020 set 3 1,2,3
ES2020 typedarray 16777216 7 9
ES2020 bigint 18446744073709551616 9007199254740993 18446744073709551617
ES2020 regexp abc 123 true
ES2020 json {"a":1,"b":[2,3]} 3
ES2020 optional null 7
ES2020 nullish 0 5
ES2020 generator 1,2,4
ES2020 promise microtask 42
QJS-ES2020-OK
linux: pid 2 exited (0)
ferrum:/# linux /disk/bin/qjs -e print(1+2)
linux: pid 2 started (/disk/bin/qjs)
3
linux: pid 2 exited (0)
```

`tests/javascript/qjs_test.py` builds the pinned static binary, injects it and
`tests/javascript/modern.js` into a temp FerrumFS image, and asserts every line
above plus both zero exit codes. The 16 MiB `ArrayBuffer` also exercises the
high mmap arena. QuickJS is **not** embedded in the in-tree browser: doing that
needs a userland heap, libc/math/time shims, a larger on-disk browser, and
DOM/event-loop bindings (see `docs/BROWSER_ENGINES.md`).

A second engine is proven the same way: **Boa 0.21.1** (static glibc,
3.93 MiB) prints `BOA-ES2024-OK` for a 14-feature ES2024 probe through
`linux /disk/bin/boa-js`; `python3 tests/javascript/boa_test.py` is the
regression. Boa is larger but has broader language coverage; QuickJS is the
smaller embedding candidate. Neither is embedded in the in-tree browser yet.

## Read-only `/proc` compatibility layer

Linux tasks now resolve a bounded set of synthetic `/proc` paths without
creating VFS nodes: `/proc/self/{status,stat,statm,cmdline,maps,limits,fd}`,
`/proc/self/fd/N`, `/proc/self/{exe,cwd,root}`, `/proc/meminfo`,
`/proc/cpuinfo`, `/proc/version`, `/proc/uptime`, `/proc/loadavg`,
`/proc/{mounts,self/mounts,self/mountinfo,filesystems,stat}` and
`/proc/<pid>/{status,stat,statm,cmdline,maps,limits}` including
`/proc/1/status` for the root kernel task.

Data is generated at read time from the scheduler, credentials, fd table,
live VMAs/page tables, PMM, mount table, CPUID and PIT.  `VmSize` is the sum of
tracked VMA lengths and `VmRSS` is a present-USER-page walk (not an LRU
statistic).  Unknown `/proc` paths return `ENOENT`; synthetic files report
`st_size = 0` like Linux procfs, so `SEEK_END` is zero while `SEEK_SET`/short
reads work normally.  The layer is read-only, allocates nothing in the syscall
path, has no writable sysctls/namespaces/cgroups, and no
`kcore`/`pagemap`/`smaps`/`environ`/`auxv`.  `loadavg` is explicitly synthetic
`0.00` for the three averages; only its runnable/total pair and last pid are
live.  See `docs/PROCFS.md` for the full matrix, placeholders and gaps.
`tests/linux/proc_probe.c` (static glibc, injected by `abi_test.py`) prints
`PROC-OK` and per-area markers in `make test-linux`.

## Read-only `/sys` compatibility layer

Linux tasks also resolve a bounded, synthetic, read-only `/sys` (M1) without
creating VFS nodes or mounting sysfs.  Implemented discovery paths:

* `/sys/kernel/osrelease`
* `/sys/class/net/<iface>/{address,operstate,ifindex,type,mtu,uevent}`, with
  `lo` always present and `eth0` only when `net::present()`; the class entry
  is a symlink to `/sys/devices/virtual/net/<iface>`
* `/sys/class/drm/card0/{dev,uevent}` and
  `card0-Virtual-1/status`, only when virtio-gpu created the card
* `/sys/block/<dev>/{size,dev,ro,uevent}` for every live block-layer device,
  linked to `/sys/devices/virtual/block/<dev>`
* `/sys/dev/char/MAJ:MIN` and `/sys/dev/block/MAJ:MIN` symlinks for visible
  devtmpfs character nodes and live block devices
* `/sys/devices/virtual/{net,block,drm,char}/...` as the link targets

Attributes are generated on every read from the network stack
(`net::netinfo()`), block layer (`block::device()`), DRM presence and the
devtmpfs table; no device is fabricated if the backing subsystem does not
report it.  Attribute files are `0444` with `st_size = 4096`, directories are
`0555`, and class/device aliases are `0777` symlinks.  `stat`/`statx` follow
aliases unless `AT_SYMLINK_NOFOLLOW` is set, `O_NOFOLLOW` returns `ELOOP`,
read-only opens are enforced, directory reads return `EISDIR`, `getdents64`
on a file returns `ENOTDIR`, and unknown `/sys` paths return `ENOENT`.
Block `dev` numbers use the locally administered major 240 plus the block
layer's stable device index; that is a FerrumOS allocation, not Linux driver
numbering.  There is no writable sysfs, `uevent` trigger, hotplug netlink,
partition/class-block tree or PCI/platform hierarchy, so this is discovery
support rather than udev parity.  See `docs/SYSFS.md` for the full matrix and
gaps.  `tests/linux/sysfs_probe.c` (static glibc, injected by `abi_test.py`)
prints `SYSFS-OK` plus per-area markers in `make test-linux`.
## File-ABI completion batch (fileabi, 2026-11)

This batch closes a contiguous slice of the file syscall table that glibc,
POSIX AIO users and older toolkits still probe.  It is implemented in
`kernel/src/linux.rs` with byte-level probes in
`tests/linux/fileabi_probe.c`; `make test-linux` runs it natively.

| Number | Call | Status |
| --- | --- | --- |
| 76 | `truncate` | live: path truncate, real shrink/grow and zero fill; `EISDIR`, trailing-slash `ENOTDIR`, mount `EFBIG`/`ENOSPC` |
| 78 | `getdents` | live: legacy `linux_dirent` (18-byte header, `d_type` in the last record byte) over VFS and `/proc` |
| 85 | `creat` | live: `open(O_CREAT|O_WRONLY|O_TRUNC, mode)` |
| 133/259 | `mknod`/`mknodat` | `S_IFREG` real create; device/FIFO/socket nodes `EPERM` (no special inode types in the VFS); type validation `EINVAL`, existing `EEXIST`, missing parent `ENOENT` |
| 187 | `readahead` | live: page-cache prefetch for cacheable files; memfd no-op; pipe `EINVAL`, write-only `EBADF`, negative offset `EINVAL` |
| 206-210, 333 | POSIX AIO | bounded model, see below |
| 212 | `lookup_dcookie` | `ENOSYS` (no OProfile/dcookie registry; the same result as Linux built without `CONFIG_PROFILING`) |
| 213 | `epoll_create` | live: `size <= 0` is `EINVAL`, otherwise `epoll_create1(0)` |
| 214/215 | `epoll_ctl_old`/`epoll_wait_old` | `ENOSYS` (`sys_ni_syscall` on modern Linux) |
| 216 | `remap_file_pages` | live deprecated emulation for `MAP_SHARED` file VMAs |
| 235/261 | `utimes`/`futimesat` | live: real timestamp metadata, `usec` validated then truncated, legacy write-permission rule, fd form for `futimesat(fd, NULL)` |
| 277 | `sync_file_range` | live: flag validation, dirty page-cache writeback in range when `WRITE` is set; `WAIT_*` implicit (writeback is synchronous) |
| 278 | `vmsplice` | live pipe ingest by copy (no zero-copy claim): data/order/partial counts/blocking, `SPLICE_F_MOVE`/`GIFT` hints ignored |
| 284 | `eventfd` | correct alias of `eventfd2` with flags 0 |
| 295/296/327/328 | `preadv`/`pwritev`/`preadv2`/`pwritev2` | live positioned vectored I/O over regular files, memfd and `/proc`; `ESPIPE` on pipes; positioned calls leave the shared file offset alone; `RWF_APPEND`/`DSYNC`/`SYNC` honored |
| 300/301 | `fanotify_init`/`fanotify_mark` | `ENOSYS`, exactly like Linux with `CONFIG_FANOTIFY=n`; no fake watch state |
| 303/304 | `name_to_handle_at`/`open_by_handle_at` | `EOPNOTSUPP`: no exportfs handle encoder/decoder. Path/flag/pointer errors are real, and `open_by_handle_at` performs the Linux order `EBADF -> EPERM(non-root) -> EINVAL(handle) -> EOPNOTSUPP` |
| 451 | `cachestat` | live `nr_cache` from resident page-cache pages (zero `len` = to EOF, flags must be 0); dirty/writeback/evicted counters are not exported and stay 0; memfd and pipe report 0 pages |

### POSIX AIO model

`io_setup(206)` creates one of four bounded contexts, each with a 256-event
completion queue and an id carrying a generation, owned by the creating
address space (`pml4`).  `io_setup(0)` is `EINVAL`, larger requests and an
exhausted table are `EAGAIN`, and a bad `ctxp` is `EFAULT`.  `io_submit(209)`
accepts only `IOCB_CMD_PREAD`, `PWRITE`, `PREADV` and `PWRITEV`, validates the
descriptor mode and offset, executes each request synchronously through the
same VFS/memfd read-write path as `read`/`write`, and queues a real
`struct io_event { data, obj, res, res2 }`.  A user-buffer failure is reported
as `res = -EFAULT` in the event; a partial batch returns the number already
submitted.  `io_getevents(208)` and `io_pgetevents(333)` implement
`min_nr`/`nr`, a relative timespec timeout, `EINTR`, and FIFO delivery; the
`io_pgetevents` sigmask is accepted and ignored.  `io_cancel(210)` always
returns `EINVAL` because no request is ever in flight when `io_submit`
returns.  Contexts are destroyed by `io_destroy(207)`, at exec/exit when the
last address-space reference drops, and are not usable from a `fork` child.
There is no mmap-able AIO ring, no eventfd notification, no `IOCB_CMD_POLL`,
no cancellation and no asynchronous I/O completion interrupt: this is a
synchronous-completion implementation with real queue semantics, not Linux's
`aio` worker model.

### remap_file_pages limits

The call validates `prot == 0`, a non-zero page-rounded range that stays
inside one `MAP_SHARED` file VMA, and a non-overflowing `pgoff`.  It then
remaps the range through the page cache at the new offset (flags are ignored,
as on Linux).  A range beyond EOF is zero-filled rather than delivered as
`SIGBUS`; private and anonymous mappings return `EINVAL`, matching Linux.

### Deliberately absent facilities

`fanotify`, d-cookies, file-handle exportfs, special inode types (device,
FIFO, socket) and dirty/eviction `cachestat` counters have no kernel
subsystem behind them.  They return the errno Linux returns when the facility
is compiled out or unsupported (`ENOSYS`/`EOPNOTSUPP`/`EPERM`) instead of a
fake success.  `tests/linux/syscall_matrix.py` records the exact limitation
in the notes column for every one of them.

Bounds worth knowing: `readahead` prefetches at most 4 MiB per call (Linux
also caps its readahead window); `sync_file_range` walks only pages below EOF
and `cachestat` scans at most 1 GiB per call, so an adversarial multi-terabyte
range cannot pin the CPU, at the cost of not auditing sparse pages beyond that
window in a single call.  `cachestat`'s `nr_dirty`/`nr_writeback`/`nr_evicted`
fields are zero because the bounded page cache does not expose per-page flags
to this layer, and memfd residency is likewise not queryable without allocating
pages, so memfd reports zero.

## Reproduce

```sh
make test-linux     # fixture + static/dynamic/PIE glibc + ld.so + modern ABI probe, BIOS, TCG
make test-threads   # glibc pthreads: clone3/clone/futex/TLS/condvar
make test-net       # e1000, ARP, ICMP, DNS, TCP, HTTP
make test-fs        # FerrumFS persistence across reboot
make test-browser   # HTML/CSS, HTTP, links, scrolling, screenshots
python3 tests/browser/js_test.py  # ES5-subset document.write/title evidence
python3 tests/javascript/qjs_test.py  # real QuickJS ES2020 via Linux ABI
make test           # BIOS + UEFI serial suites
```

### getpriority/setpriority

`getpriority(140)`/`setpriority(141)` support `PRIO_PROCESS`, `PRIO_PGRP` and
`PRIO_USER`, with `who=0` selecting the caller.  The kernel stores a per-task
nice value in `-20..19`, treats the argument as a 32-bit signed `int` (glibc
zero-extends negative values into the register), returns the Linux raw
`20-nice` value, and lets euid 0 set any value.  `nice` also selects a
scheduler class (`priority_for_nice`: 5 nice units per level, clamped 7..13)
and re-buckets a queued task; this is a coarse class mapping, not CFS weight
or Linux scheduling parity.  `tests/linux/abi_gap_probe.c` covers round-trips, clamping,
`EINVAL` and `ESRCH`.

### sendmmsg/recvmmsg

`sendmmsg(307)` and `recvmmsg(299)` accept up to 1024 `struct mmsghdr`
elements (64 bytes; `msg_len` at offset 56), reuse the validated `sendmsg`/
`recvmsg` paths per element, and return a partial count after a mid-batch
error.  `sendmmsg` covers AF_UNIX/SOCK_DGRAM payload order and `msg_len`
writeback.  `recvmmsg` accepts but does not yet apply the timeout argument;
use poll/epoll or `MSG_DONTWAIT` for deadlines.
