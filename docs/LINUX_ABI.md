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

* The kernel image and boot stack end below `0x400000`; the linker asserts
  `__stack_top <= 0x400000`.
* The PMM manages 8 GiB and physically reserves `4..16 MiB`, so no kernel
  object can live in the Linux low window.
* Each Linux task gets a private PML4:
  * `0..4 MiB` supervisor identity (kernel text/data/BSS/stack),
  * `4..16 MiB` private user 4 KiB pages for low ET_EXEC images,
  * `16 MiB..8 GiB` supervisor identity (heap, page tables, MMIO),
  * PML4[256] shared for kernel stacks,
  * PML4[255] user stack with real 4 KiB pages,
  * global TLB entries are flushed on every address-space switch.
* `SYSCALL`/`SYSRET` use `STAR`, `LSTAR`, `FMASK` and `EFER.SCE`; the entry
  path switches from the user stack to the task's kernel stack before touching
  kernel memory.
* The initial stack has `argc`, `argv`, **two** NULL terminators (argv and
  envp), then an ordered auxv ending in `AT_NULL`, with `AT_PHDR` pointing at
  the mapped program headers.
* Kernel registers are cleared before the first `iretq`; leaking the kernel's
  `CR4` value into user `RAX` previously corrupted glibc's exit-handler
  pointer guard.
* Dynamic support maps the interpreter at `0x600000`. Non-PIE `ET_EXEC`
  main images stay at `0x400000`; PIE (`ET_DYN`) main images load at
  `0x400000` with `AT_PHDR`/`AT_ENTRY` biased by that base. `AT_BASE` is the
  interpreter base, and execution starts at the interpreter's entry.
* Linux `mmap` has two arenas: the original low `4..16 MiB` window used by
  the in-tree loader, and a high arena from `0x4000_0000_0000` to
  `0x7f00_0000_0000` that grows downward. Non-`MAP_FIXED` mappings use the
  high arena; `MAP_FIXED` is accepted in either arena because glibc's ld.so
  reserves a high range and then remaps pieces of it. Per-map limits are
  256 MiB for file-backed mappings, 16 GiB for anonymous mappings and 64 GiB
  for `PROT_NONE` reservations. Anonymous private mappings are demand-paged:
  `mmap` records a bounded VMA and the first read/write/execute fault
  allocates a zeroed page. `MAP_POPULATE`, the stack, `brk`, ELF segments,
  shared-anonymous mappings and small file mappings stay eager. File/private
  mappings at least 1 MiB are lazy and re-read on fault; reads stop at EOF.
  See `docs/DEMAND_PAGING.md`.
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
  back shared file-cache pages and is a no-op for private memory.
* `fork` uses copy-on-write for private pages: parent and child share the
  physical page, both PTEs become read-only with the software `COW` bit, and
  a write fault copies one page. SHARED memfd/file/DRM pages keep the same
  physical page and are never COW'd or freed by teardown.  Pages from
  `MAP_SHARED` combined with `MAP_ANONYMOUS` are refcounted but remain
  writable in both processes.  Address-space teardown frees a page only on
  its last reference.
* `pidfd_open(pid, 0)` returns a CLOEXEC process handle; the bounded table
  records `(pid, tid)` so a reused pid does not retarget an old handle.
  `pidfd_send_signal` accepts a NULL siginfo and flags 0 and uses the normal
  signal queue. The handle is readable through `poll`/`epoll` once the target
  is a zombie or its slot is reused, and `waitid(P_PIDFD, ...)` reaps it.
  `pidfd_getfd`, `CLONE_PIDFD`, pidfd ioctls and a non-NULL siginfo are not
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
  and absolute timeouts; `exit` ends one thread and `exit_group` the group.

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
`mprotect`, `brk`, `pidfd_open`, `pidfd_send_signal`, `waitid(P_PIDFD)`,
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
release on close/exit), `statfs`/`fstatfs` (tmpfs, FerrumFS1, FAT32, FFS2
magic/block counts),
`fsync`/`fdatasync`/`sync`/`syncfs` (COW filesystems flush synchronously),
`select`/`pselect6` (three fd_sets, pipe/PTY readiness, EBADF),
`getdents64`, `mkdir`/`mkdirat`, `rmdir`, `unlink`/`unlinkat`,
`rename`/`renameat`/`renameat2`, `symlink`/`symlinkat`,
`readlink`/`readlinkat`, `link`/`linkat`, `newfstatat`
(`AT_SYMLINK_NOFOLLOW`), `statx` (`AT_SYMLINK_NOFOLLOW` and `stx_nlink`),
`faccessat`
(AT_FDCWD and absolute paths), `prctl` (name/dumpable/no-new-privs queries),
`getrusage`, `sysinfo`,
`epoll_wait`/`epoll_pwait`, `eventfd2`, `timerfd_create`/`settime`/`gettime`,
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
`set_robust_list`, `prlimit64`, `getrlimit`, `setrlimit`,
`getrandom`, `exit` (thread) / `exit_group` (process).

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

## File timestamps: stat/statx, utimensat and futimens

`stat`, `lstat`, `fstat`, `newfstatat` and `statx` fill all three
`atime`/`mtime`/`ctime` fields (whole seconds; `tv_nsec` is zero).  The values
come from the mounted filesystem, not from a VFS cache:

| Filesystem | atime | mtime | ctime | `utimensat` persistence |
| --- | --- | --- | --- | --- |
| memfs (`/`, `/tmp`, `/etc`) | RAM | RAM | RAM | in-memory node metadata |
| initrd files | boot time | boot time | boot time | `EROFS` (embedded image) |
| FerrumFS1 (`/disk`) | mtime | inode `mtime` | mtime | rewrites the inode table + superblock flush; atime is dropped |
| FFS2 rw | inode `atime_ns` | inode `mtime_ns` | inode `ctime_ns` | one COW metadata commit (same barriers as every FFS2 write) |
| FAT32 | DOS write time | DOS write time | DOS write time | rewrites the 32-byte directory entry in place, then flushes; atime/ctime are dropped |
| devtmpfs (`/dev`) | 0 | 0 | 0 | permission-checked no-op (no backing inode) |

The non-obvious mappings are deliberate and lossy:

* **FerrumFS1** has a single on-disk `mtime` per inode.  `stat` reports it for
  all three fields; `utimensat` writes only the mtime argument.  A caller that
  sets atime and mtime to different values will read the mtime value back for
  both.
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
timestamps work with `AT_SYMLINK_NOFOLLOW` on memfs, FerrumFS1 and FFS2 because
the link inode has its own mtime; following a dangling link returns `ENOENT`.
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
`statx` maps the fields; a `/disk` FerrumFS1 timestamp survives close/re-stat;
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
* `pipe2`, `fcntl` `O_NONBLOCK` and `poll` readiness/timeout/wakeup.

See [`IPC_ABI.md`](IPC_ABI.md) for the exact limits and gaps. Process/exec/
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
  (seccomp/namespaces). FerrumOS has none of these.
* The current Linux layer supports static, dynamic ET_EXEC and PIE main
  images plus a high mmap arena with anonymous demand paging and COW fork.
  `MAP_SHARED` is still limited to memfds and a 64-page read-modify-write
  file cache; there is no swap, page cache, reclaim or reverse mapping.
  `munmap`, `mremap` and private/file-backed `madvise(MADV_DONTNEED)` release
  pages with COW/REF accounting; shared-file cache pages and memfd mapping
  refcounts are released at address-space teardown. Threads, real futex,
  descriptor passing, fork/vfork, execve (including PIE through ld.so),
  wait4, basic signals, pipes/dup/sendfile, poll, epoll, eventfd and timerfd
  now work. There is still no tty job control or termios signal delivery, no
  edge-triggered epoll, no rusage/waitid, and no file locks.

Running the real Firefox binary therefore requires a much wider syscall/VM
layer (anonymous demand paging and COW fork now exist, but libxul needs
larger file-backed mappings/page-cache behavior, plus broader threads,
signals, epoll and exec coverage), a display server and GTK stack, then
packaging the browser bundle into a filesystem large enough. FerrumFS is now 384 MiB with a 256 MiB
per-file cap; the 331 MiB Firefox bundle plus ~47.5 MiB of system libraries
is still at the edge, so storage sizing remains a real constraint. None of
that is claimed here.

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

## Reproduce

```sh
make test-linux     # fixture + static/dynamic/PIE glibc + ld.so, BIOS, TCG
make test-threads   # glibc pthreads: clone/futex/TLS/condvar
make test-net       # e1000, ARP, ICMP, DNS, TCP, HTTP
make test-fs        # FerrumFS persistence across reboot
make test-browser   # HTML/CSS, HTTP, links, scrolling, screenshots
python3 tests/browser/js_test.py  # ES5-subset document.write/title evidence
python3 tests/javascript/qjs_test.py  # real QuickJS ES2020 via Linux ABI
make test           # BIOS + UEFI serial suites
```
