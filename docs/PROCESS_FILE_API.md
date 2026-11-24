# FerrumOS Process and File API v2

**Status: historical design; the descriptor layer is implemented.** A25 landed
`Task.fdtable` + refcounted `OpenFile` (`kernel/src/fdtable.rs`,
`docs/FDTABLE.md`) and A30 ported A22's IPC onto it. The rest of this document
(process handles, completion rings, page-cache APIs) remains a target design.
No kernel or userland code is changed by the document itself.

| Item | Value |
|---|---|
| Scope | native process creation, wait/kill, fd tables, open-file descriptions, path lookup, completion rings, page cache, notifications, security |
| Out of scope | SMP, namespaces, seccomp, full io_uring parity, full POSIX signal semantics, Firefox |
| Baselines | current tree at `kernel/src/{syscall,linux,sched,vfs,pipe}.rs`, measured data in `docs/ABI_PERFORMANCE.md` and `docs/PERFORMANCE.md` |
| ABI rule | v1 syscalls 0-38 stay frozen; v2 is additive (numbers 64-127). Linux syscall numbers do not change |
| Honesty rule | every number below is either **measured** (with environment) or **target** (not measured). No target is a promise |

The current tree is small enough that the central design problem is visible:
`Task` contains `fds: [Fd; 16]`, an `Fd` is `{kind, used, pipe, node,
offset}`, and every syscall reaches into that array directly. That is not a
file API; it is a set of special cases that happens to cover the shell,
`dash`, and the in-tree browser. This document replaces it with a real
file-description layer, then builds process handles, completion rings, and a
page cache on top.

## 0. Executive summary

* **16 fds is a compatibility patch, not a design limit.** It exists because
  static `dash`/BusyBox calls `fcntl(F_DUPFD, 10)`; the array is already
  causing correctness bugs (fds 8-15 are unreachable for Linux `write` and
  `fstat`, leak at task exit, and `dup` copies instead of sharing the offset).
* **Replace it with a refcounted `FdTable` + `OpenFile`.** The table is
  per-process, inline for fds 0-63, chunked above that, bitmap-allocated,
  sparse up to 1M, and shared by `CLONE_FILES`/copied by `fork`. This alone
  saves ~23 KiB of static BSS and removes the `3..16` special cases.
* **Make process handles fds.** `spawn_ex` returns a pollable process handle
  with rights; `wait_handle`, `proc_kill`, `proc_open`, and `proc_getfd`
  replace pid-only wait/kill for native code. POSIX `fork`/`exec`/`wait4`
  remain in the Linux layer.
* **Add a deliberately small completion ring**, not full io_uring: 64-byte
  SQEs, 16-byte CQEs, registered files/buffers, multishot accept/read,
  cancellation/timeouts, no SQPOLL. It batches syscalls; it does not replace
  `epoll` or POSIX signals.
* **Add a real page cache and shared file mappings**, then build
  `memfd`/`splice`/`sendfile` on page refs. This is the biggest performance
  lever because the current `/disk` path is ATA PIO with a flush per write.
* **Do not claim "faster than Linux."** The measured native entry is
  currently ~5x slower than Linux `syscall` for `getpid` under QEMU TCG. v2
  targets specific microbenchmarks and API-shape wins; every target is
  labelled and must be measured with `tests/perf/run_bench.py`.

---

## 1. Why 16 fds exists, and why inline arrays fail at scale

### 1.1 The compatibility patch

The cap was raised from 8 to 16 so that static `dash`/BusyBox, which calls
`fcntl(F_DUPFD, 10)` while opening a script, would not fail. That is the whole
story: it is a compatibility patch for one `fcntl` command, not a decision
that 16 is a good maximum. The current implementation shows the patch shape:

* `kernel/src/sched.rs`: `pub const MAX_FDS: usize = 16;` and
  `pub fds: [Fd; MAX_FDS]` inside `Task`.
* `kernel/src/syscall.rs`: `sys_open` scans `for i in 3..16`, `sys_pipe`
  scans `3..16`, `sys_close` bounds-checks `< 16`.
* `kernel/src/linux.rs`: `do_open` scans `3..16`, `sys_fcntl` accepts
  `F_DUPFD`/`F_DUPFD_CLOEXEC` and scans to 16.

There is no `FD_CLOEXEC` field in `Fd`, no `OpenFile` object, no refcount, no
`RLIMIT_NOFILE`, and no shared file offset. The number 16 therefore does not
buy a design; it buys eight extra slots (13 usable fds instead of 5) and
several new inconsistencies.

### 1.2 What the inline array costs

`Fd` is 12 bytes (`u8 kind`, `bool used`, `u8 pipe`, `u8 pad`, `u16 node`,
`u32 offset`). `Task` is **912 bytes** with 16 inline entries and its 512-byte
FPU save area; the 16-entry array is **192 bytes**, or 21% of the task
structure. `TASKS` is a static `[Task; 128]`, so the array alone is 24 KiB of
kernel image/BSS. With 8 entries the `Task` is 816 bytes and the array is
12 KiB.

The current merged kernel has roughly **76 KiB** of headroom below the 4 MiB
limit (`__stack_top ~0x3ed000` per `AGENTS.md`). Replacing the inline array
with one 8-byte `*mut FdTable` saves about **23 KiB** of static BSS, or 30% of
the remaining budget, before any new feature is added. That matters more than
the abstract "arrays do not scale" argument: the inline array is actively
consuming the kernel's fixed budget.

The copy cost is just as concrete. A future `fork` that copies a `Task`
would copy 192 bytes of descriptor slots per task (plus the 512-byte FPU
area) and then have to bump every pipe/socket reference by hand. With an
`FdTable` pointer it copies 8 bytes, and `fd_table_copy()` only touches the
populated chunks while sharing `OpenFile` descriptions. The current Linux
thread path avoids copying entirely by borrowing the leader's array, which is
why the leader-exit bug in 1.3 exists: there is no refcount to make borrowing
safe.

### 1.3 Correctness failures already visible

The 16-slot patch is incomplete in ways that a larger array would preserve:

1. **Half the slots are unreachable for regular-file writes.**
   `kernel/src/linux.rs::sys_write` still tests `fd >= 3 && fd < 8`, and
   `sys_fstat` does the same. `do_open` allocates in `3..16`. A process that
   opens six files can receive fd 8 and then get `EBADF` from `write` or
   `fstat`. The cap was raised, but not every user of the cap was updated.
2. **Exit leaks descriptors above 7.** `sched::close_task_fds` loops
   `for i in 0..8`, not `0..MAX_FDS`. Fds 8-15 stay open when a task exits
   (and their pipe/socket reference counts are not dropped).
3. **`dup` does not share the file offset.** `linux::sys_fcntl` implements
   `F_DUPFD` as `t.fds[i] = f`, copying the `offset` field. POSIX requires the
   duplicate to refer to the same open file description, so reads on the two
   descriptors must share one offset. Here they do not. Two processes that
   inherit the same pipe or file through `fork` would have the same problem.
4. **There is no close-on-exec.** `Fd` has no flag word. `spawn` manually
   copies only the child's stdout pipe
   (`sys_spawn`: if `stdout_fd` is a pipe write fd, it installs it on child
   fds 1 and 2). Nothing else is inherited, and nothing can be marked
   `CLOEXEC`. `sys_spawn` also passes `&[]` as argv and the child gets a
   single NULL envp; there is no cwd argument. `spawn_ex` fixes argv, env,
   cwd, stdin/stderr, and the fd map together.
5. **Threads borrow the leader's array by pointer.** `linux.rs::group_task`
   returns the group leader for `CLONE_THREAD` siblings. If the leader calls
   `exit` (thread exit, not `exit_group`), `sched::task_exit` sees
   `thread == 0` and calls `close_task_fds`, closing the process's fds while
   the other threads are still running. The sibling tasks still point at the
   same `Task.fds` storage; there is no table refcount and no unshare.
6. **Allocation is a linear scan.** `open`, `pipe`, `socket`, and `F_DUPFD`
   each scan from 3 to 16. At 1024 fds the same code would scan 1024 entries
   per open and per `pipe`, which is both slower and easy to get wrong.
7. **No per-open-file state.** `O_NONBLOCK`, `O_APPEND`, `O_PATH`,
   `O_DIRECT`, file status flags, and `f_pos` all belong to the open file
   description, not to the descriptor slot. The current `Fd` can represent
   none of them. `O_APPEND` cannot be atomic because there is no shared
   description to lock.
8. **No rights or path handles.** Opening a file gives the whole inode; there
   is no way to pass a restricted descriptor, no `O_PATH`, and no
   `openat2`-style resolve policy. The browser and shell run with the same
   authority as everything else.

### 1.4 Why a bigger array is not the fix

Changing `16` to `1024` would make `Task` about 12 KiB and `TASKS` about
1.5 MiB, which does not fit the 4 MiB kernel budget. Making it `4096` would
be worse. A per-task `Vec<Fd>` would fix the static size but still has no
shared descriptions, no close-on-exec, no refcounts, and no fork sharing; it
would also put an allocator call on every task creation and a pointer chase
on every read/write.

The right shape is the one Linux arrived at after 2.6.12: a refcounted
`FdTable` that can be shared by threads and copied by `fork`, entries that
point at refcounted `OpenFile` descriptions, and a per-entry flags word for
`CLOEXEC`. The next section extracts what is good and bad about that design
before proposing the FerrumOS version.

---

## 2. Linux API analysis

This section is deliberately not a feature checklist. It asks, for each
Linux facility, **what object it creates, what it costs, and what is awkward
to map onto a small single-BSP kernel**.

### 2.1 Descriptor tables and open file descriptions

Linux has three layers:

```
files_struct  ->  fdtable  ->  struct file  ->  inode/dentry
(task)            (fd array,     (open file      (cache)
                   open_fds,      description:
                   close_on_exec) f_count, f_pos,
                                  f_flags, f_op)
```

`struct fdtable` contains the `struct file **fd` array, the `open_fds` bitmap,
the `close_on_exec` bitmap, and `max_fds`. `files_struct` initially embeds a
small fdtable and replaces it with a larger one on expansion; readers use
RCU, writers hold `files->file_lock`. The kernel documentation describes the
lock-free reader protocol and the `lookup_fdget_rcu()`/`fput()` lifetime
rules ([kernel docs, file management][kernelfiles]). A `struct file` is
refcounted by `f_count`; `dup`, `fork`, and `SCM_RIGHTS` all add references
to the same `struct file`, so they share `f_pos` and file status flags
([open(2), "Open file descriptions"][open2]). `fdget()` can borrow a
reference when the table is unshared, or take a refcount when it is shared;
the distinction exists because the atomic operations are measurable on
syscall-heavy workloads ([LWN, struct fd][lwnfd]).

What is good:

* One table lookup is a bounds check plus an array load; `fdget` is cheap.
* `open_fds` is a bitmap, so allocation is `find_next_zero_bit`, not a scan
  of `struct file *` entries.
* `close_on_exec` is a bitmap, so `exec` does not walk every slot one by one.
* Shared descriptions give POSIX `dup`/`fork` semantics for free.
* The table can be shared with `CLONE_FILES`, and `exec` unshares it.
* `RLIMIT_NOFILE` gives a per-process soft/hard limit; expansion is lazy, so
  a process that only uses 20 fds does not pay for 1M entries.

What is awkward:

* The fdtable is an RCU-protected, copy-on-expand structure. Correctness
  depends on `SLAB_TYPESAFE_BY_RCU`, pointer identity checks, and a strict
  `fdget`/`fdput` protocol. That is a lot of mechanism for a single-BSP
  kernel, and it is a recurring source of UAF bugs.
* `struct file` shares `f_pos` through `f_pos_lock`; read/write paths must
  decide between `fdget` and `fdget_pos` (`pread`/`pwrite` do not take the
  position lock). The rules are subtle.
* `close()` from one thread is visible to all threads sharing the table;
  this is correct POSIX but forces synchronization on the close path.
* Expansion copies the array and bitmaps while readers may be active.
* The `close_on_exec` bitmap is scanned at exec; a process with a 1M soft
  limit but few open fds still has to scan the allocated table range.

FerrumOS can keep the good parts (bitmaps, shared `OpenFile`, refcounts)
without RCU: a single BSP with preemption still needs locking, but a
per-table spinlock plus an `OpenFile` refcount is enough, and it is far
easier to audit.

### 2.2 Sparse allocation and `RLIMIT_NOFILE`

Linux returns the **lowest-numbered free descriptor** on `open`, `dup`, and
`pipe`. `fcntl(F_DUPFD, min)` returns the lowest free descriptor `>= min`;
`F_DUPFD_CLOEXEC` does the same and sets `FD_CLOEXEC` atomically. The soft
limit is `RLIMIT_NOFILE.rlim_cur`; the hard limit is the ceiling an
unprivileged process may raise the soft limit to. `open`, `pipe`, `dup`, and
`accept` return `EMFILE` at the soft limit. The default is commonly 1024
soft and 1048576 hard on modern Linux, but the hard limit is capped by
`/proc/sys/fs/nr_open` ([getrlimit(2)][getrlimit]).

Sparse IDs are a consequence, not a goal: a process can close fd 3 and keep
fds 4..1000, and the next `open` reuses 3. That reuse is also a hazard:
a stale integer can refer to a different file after close. Linux accepts
that hazard because POSIX requires integer descriptors. FerrumOS v2 keeps
integer fds for compatibility, but adds process handles (which are not
reusable pids) and fd rights so that a restricted descriptor cannot be
silently reused for a more powerful object.

### 2.3 `openat2`: the best path API Linux has

`openat2(dirfd, path, how, size)` replaces a flags word with a versioned
`struct open_how` and adds `RESOLVE_*` policy bits
([openat2(2)][openat2]):

```c
struct open_how {
    __u64 flags;     /* O_* */
    __u64 mode;      /* 07777 */
    __u64 resolve;   /* RESOLVE_* */
};
```

Good:

* Extensible by appending fields; `size` is the version. Unknown nonzero
  fields return `E2BIG`, so old kernels fail safely.
* `RESOLVE_BENEATH`, `RESOLVE_IN_ROOT`, `RESOLVE_NO_SYMLINKS`,
  `RESOLVE_NO_MAGICLINKS`, `RESOLVE_NO_XDEV` make untrusted path resolution
  expressible without `chroot` races.
* `RESOLVE_CACHED` gives a fast path that fails with `EAGAIN` instead of
  doing I/O, which is useful for a non-blocking resolver.
* Unknown/conflicting flags are rejected rather than ignored.

Awkward:

* glibc still has no wrapper; callers use `syscall(SYS_openat2, ...)`.
* The path is still a user string, so the kernel copies it and walks it.
  `RESOLVE_CACHED` only helps if the dcache is warm.
* `RESOLVE_BENEATH` has to handle `..`, absolute symlinks, and magic links
  carefully; a naive implementation is a security bug.
* The API does not give a reusable path handle; `O_PATH` does that
  separately.

FerrumOS v2 should adopt the `open_how` shape almost verbatim, add a
`rights` field, and use the same `RESOLVE_*` values. That makes the Linux
mapping a struct copy rather than a semantic translation.

### 2.4 `statx`

`statx(dirfd, path, flags, mask, buf)` returns a 256-byte structure with a
`stx_mask` describing which fields are valid
([statx(2)][statx]). It adds `btime`, `mnt_id`, direct-I/O alignment,
subvolume, and atomic-write limits. `AT_EMPTY_PATH` lets it operate on an
fd, including an `O_PATH` fd.

Good:

* One extensible structure for `stat`, `lstat`, `fstat`, `fstatat`, and
  filesystem-specific attributes.
* The mask lets a filesystem avoid work for fields the caller does not need.
* `AT_EMPTY_PATH` makes `fstat` on `O_PATH` natural.

Awkward:

* 256 bytes is large for a hot `stat` loop; the kernel must zero/copy it.
* Many fields are irrelevant to a small OS; a filesystem that supports only
  a subset still has to fill the reserved space.
* Timestamp and mount-ID semantics are subtle; `stx_mask` can return fields
  the caller did not ask for and omit fields it did ask for.

v2 mirrors the Linux layout exactly. The cost is one 256-byte copy, which is
still cheaper than several `stat` variants and much cheaper than a path
re-walk for `fstat`.

### 2.5 `close_range`

`close_range(first, last, flags)` closes a contiguous range in one syscall;
`CLOSE_RANGE_CLOEXEC` marks the range close-on-exec instead, and
`CLOSE_RANGE_UNSHARE` unshares the fd table first
([close_range(2)][closerange]). The man page notes that errors closing
individual descriptors are ignored, and that `CLOSE_RANGE_UNSHARE` can be
much cheaper than `unshare(CLONE_FILES)` followed by closing: if the range
extends past the current maximum fd, the kernel can create a small unshared
table and avoid closing each descriptor.

Good:

* One syscall instead of N `close` calls; important for `posix_spawn` and
  sandboxes.
* `CLOSE_RANGE_CLOEXEC` composes with a later `exec` without racing with a
  seccomp profile.
* `UNSHARE` gives a clean private table for a thread that is about to exec.

Awkward:

* `first > last` is `EINVAL`, and ignored close errors mean a caller cannot
  tell whether a specific fd was already closed.
* `UNSHARE` can fail with `EMFILE` if the process is above `nr_open`.
* It is still a per-table operation; a shared table needs synchronization.

v2 implements the same three flags. A bitmap makes the close path a word-wise
clear, and `UNSHARE` is a table copy that only touches populated chunks.

### 2.6 `pidfd`: the right idea for process handles

`pidfd_open(pid, flags)` returns a file descriptor that refers to a task;
the fd is close-on-exec and can be polled. When the task becomes a zombie,
`poll` reports `POLLIN`; when it is reaped, `POLLHUP`. A pidfd can be used
with `waitid(P_PIDFD)`, `pidfd_send_signal`, `pidfd_getfd`, `setns`, and
`process_madvise` ([pidfd_open(2)][pidfdopen]). `CLONE_PIDFD` returns a
pidfd atomically from `clone`/`clone3`, avoiding the race between
`fork` and `pidfd_open` ([clone3(2)][clone3]).

Good:

* No pid-reuse race: the handle refers to the process, not to a number that
  can be recycled.
* Pollable, waitable, signalable, and passable over `SCM_RIGHTS`.
* `pidfd_getfd` gives a controlled way to duplicate another process's fd,
  subject to ptrace-like permission checks.
* Atomic with `clone3(CLONE_PIDFD)`.

Awkward:

* It is a second process API next to `pid_t`; most of POSIX still uses pids.
* A pidfd consumes an fd, so a supervisor watching 10,000 children needs
  10,000 fds (or a different mechanism).
* `poll` readiness is defined at thread-group exit, not at every thread
  exit unless `PIDFD_THREAD` is used.
* `pidfd_getfd` still has to install a descriptor in the caller's table and
  honor `RLIMIT_NOFILE`.

FerrumOS v2 should make the handle the **primary** process API for native
code, with a pid only as a compatibility/statistics field. The handle is an
fd, so `SCM_RIGHTS`, `poll`, and `close` work without a second mechanism.

### 2.7 `clone3`

`clone3(struct clone_args *args, size_t size)` is the extensible process
creation interface: flags, pidfd output, child/parent TID pointers, exit
signal, stack and stack size, TLS, `set_tid`, and cgroup fd
([clone3(2)][clone3]). `CLONE_PIDFD` is atomic; `CLONE_CLEAR_SIGHAND` resets
handlers; `CLONE_INTO_CGROUP` places the child directly.

Good:

* One versioned structure instead of the architecture-specific `clone`
  argument order.
* Stack size is explicit; `CLONE_PIDFD` removes a race.
* New features can be appended without a new syscall.

Awkward:

* The flag matrix is large: `CLONE_VM`, `CLONE_FILES`, `CLONE_FS`,
  `CLONE_SIGHAND`, `CLONE_THREAD`, `CLONE_VFORK`, `CLONE_NEW*`,
  `CLONE_CLEAR_SIGHAND`, `CLONE_PIDFD`, `CLONE_INTO_CGROUP`. Invalid
  combinations are numerous and architecture-specific.
* `clone3` still returns twice (parent and child), so user code must handle
  two control flows and a raw stack.
* A fork-like clone without `CLONE_VM` needs a copy-on-write address space;
  FerrumOS does not have that today.
* `set_tid` and cgroups are not meaningful without namespaces/cgroups.

FerrumOS v2 should not copy `clone3` into the native ABI. Native code gets
`spawn_ex` (new program, new address space, explicit fds) and later a native
`thread_create` if needed. Linux `clone3` remains a Linux-layer operation,
implemented on top of the same process/fd objects.

### 2.8 `io_uring`

`io_uring` is a shared-memory submission/completion ring. The application
fills SQEs, updates the SQ tail, and calls `io_uring_enter`; the kernel
places CQEs on the CQ ring. `io_uring_setup` returns a ring fd, and the
rings/SQEs are mapped with `mmap` ([io_uring(7)][iouring],
[io_uring_setup(2)][iouringsetup]). Registered files and buffers avoid
per-request fd lookup and page pinning; multishot accept/read produce
multiple CQEs from one SQE; `IORING_SETUP_SQPOLL` uses a kernel thread so
submission needs no syscall; `IORING_SETUP_IOPOLL` busy-polls block devices;
restrictions allow-list opcodes and flags
([io_uring_register(2)][iouringreg]).

Good:

* Amortizes syscall entry over a batch; one `enter` can submit 64 ops.
* Shared rings avoid copying SQE/CQE payloads.
* Registered files/buffers remove repeated `fdget` and pinning.
* Multishot and provided buffers fit event-driven servers.
* `IORING_FEAT_NODROP` means completions are not silently dropped when the
  CQ is full; the kernel stores overflow internally
  ([io_uring_setup(2)][iouringsetup]).
* Zero-copy paths (splice/sendfile, registered buffers, send zero-copy)
  avoid bounce buffers.

Awkward:

* It is a large API: setup flags, enter flags, register opcodes, SQE
  unions, link/drain semantics, cancellation, buffer selection, personalities,
  restrictions, SQPOLL, IOPOLL. Implementing all of it is a multi-year
  project.
* It is a large attack surface. Google reported that 60% of the submissions
  to its kernel bug-bounty program in 2022 exploited io_uring; it disabled
  io_uring in ChromeOS and restricted it on Android
  ([Google Security Blog][gsecurity]). A small kernel should implement a
  deliberately restricted subset, not the whole surface.
* Setup costs two or three `mmap`s and a ring fd; for a single op, a normal
  syscall is faster.
* Completion ordering is not submission ordering; linked requests and
  cancellation have subtle races.
* Buffers must remain valid until completion; registered buffers are pinned
  and charged to `RLIMIT_MEMLOCK`.
* Async file I/O often needs worker threads; `io_uring` is not magically
  non-blocking for every operation.
* `SQPOLL` needs a kernel thread, which is awkward on a single BSP and easy
  to get wrong with credentials and teardown.

The design lesson is **shared rings plus batching**, not "copy io_uring".
FerrumOS v2 specifies a smaller ring: fixed 64-byte SQE, 16-byte CQE,
automatic ring mapping, no SQPOLL initially, no personalities, an allow-list
of opcodes, and only the operations the kernel can actually complete
asynchronously.

### 2.9 `epoll`, `eventfd`, `timerfd`, `signalfd`

`epoll` keeps an interest list and a ready list; `epoll_wait` returns only
ready entries, so it scales better than `poll` with many fds
([epoll(7)][epoll]). The cost is one `epoll_ctl` syscall per add/modify/del,
and edge-triggered mode has well-known starvation and drain-to-`EAGAIN`
pitfalls. Level-triggered is easier to make correct and is the right default
for v2.

`eventfd` is an 8-byte counter that supports `read`, `write`, `poll`, and
`epoll`; `EFD_SEMAPHORE` changes read from "return and zero" to "decrement
by one". It is cheaper than a pipe for pure signalling because it needs one
fd, not two ([eventfd(2)][eventfd]).

`timerfd` turns a timer into a readable fd; `read` returns the expiration
count and resets it. It is a natural fit for an event loop and for
`epoll_wait` timeouts.

`signalfd` turns signals into a readable fd, but it cannot receive
synchronously generated signals such as `SIGSEGV`/`SIGFPE`, and it silently
ignores `SIGKILL`/`SIGSTOP`; normal usage requires blocking the signals
first ([signalfd(2)][signalfd]). It is a convenience for event loops, not a
replacement for signal delivery.

v2 should provide `eventfd`, `timerfd`, and `epoll` early (they are small and
unblock the browser/shell event loop), and `signalfd` only after A21's signal
work is real enough to define which signals are deliverable.

### 2.10 `memfd`

`memfd_create(name, flags)` creates an anonymous file backed by RAM, with a
0-byte initial size; `ftruncate` sets the size, `mmap` maps it, and
`MFD_ALLOW_SEALING` enables `F_ADD_SEALS`/`F_GET_SEALS`
([memfd_create(2)][memfd]). Seals (`F_SEAL_SHRINK`, `F_SEAL_GROW`,
`F_SEAL_WRITE`, `F_SEAL_FUTURE_WRITE`, `F_SEAL_SEAL`) let a writer publish
an immutable buffer to an untrusted reader. It is the right primitive for
Wayland buffers, shared image data, and D-Bus payloads.

The current tree already has a small `memfd` implementation from another
workstream: a heap object with a `Vec<u64>` of physical pages, 16 MiB per
memfd and 16 memfds. That is a useful prototype, but it duplicates the page
cache and has mapping lifetime hacks. v2 should make a memfd a **shmem
inode** in the page cache, so `mmap`, `splice`, `sendfile`, and `SCM_RIGHTS`
all share one implementation.

### 2.11 `splice` and `sendfile`

`splice` moves data between two fds where one is a pipe, without copying
through user space; the pipe buffer is an array of refcounted page pointers,
so "copy" often means "copy a pointer and bump a refcount"
([splice(2)][splice]). `sendfile(out, in, offset, count)` copies from a
file to another fd inside the kernel; it avoids the user-space round trip
but still has to respect page-cache and socket semantics
([sendfile(2)][sendfile]).

Good:

* No user/kernel copy; page-cache pages can go directly to a socket or pipe.
* `sendfile` is a simple, well-understood fast path for static files.
* `splice` composes with pipes and `vmsplice`.

Awkward:

* `splice` requires at least one pipe; it is not a general `copy_file_range`.
* `SPLICE_F_MOVE` was historically buggy and is now only a hint; pages may
  still be copied if the pipe buffer does not hold full pages.
* `sendfile` has a 2 GiB per-call cap and historically required a socket
  output; the input must support `mmap`-like operations.
* Pipe buffer size limits and blocking behavior leak into the API.
* Zero-copy to a NIC still depends on the NIC's scatter-gather and on
  physical page addresses; a polled e1000 can do it, but the block layer and
  page cache must cooperate.

v2 should implement `splice`/`sendfile` on page-cache pages and pipe page
refs, not on byte copies. It should document that `SPLICE_F_MOVE` is a hint
and that `sendfile` may fall back to copying when alignment or device
support is missing.

### 2.12 `O_PATH`, `O_CLOEXEC`, `SCM_RIGHTS`

`O_PATH` opens a location rather than a file: the fd can be used as a
`dirfd`, `fstat`, `fchdir`, duplicated, and passed over a socket, but
`read`, `write`, `mmap`, `fchmod`, and `fchown` fail with `EBADF`
([open(2)][open2]). With `O_NOFOLLOW` it can pin a symlink. It is the
closest thing Linux has to a path capability, and it is exactly what
`openat2`'s `dirfd` wants.

`O_CLOEXEC` sets `FD_CLOEXEC` atomically at open. The open(2) man page is
explicit that a separate `fcntl(F_SETFD)` is racy in a multithreaded program
that forks and execs concurrently: another thread can fork between the
`open` and the `fcntl`, leaking the fd to the child. That is why `openat2`,
`pipe2`, `dup3`, `accept4`, `eventfd2`, `timerfd_create`, `memfd_create`,
and `signalfd4` all have `CLOEXEC` variants. The resulting API family is
awkward, but the race is real.

`SCM_RIGHTS` sends an array of fds over an `AF_UNIX` socket. It is
semantically `dup` into the receiver's table; the receiver gets the same
open file description, and therefore shares offset and status flags
([unix(7)][unix]). `SCM_MAX_FD` is 253; if the receiver's control buffer is
too small, the excess fds are closed; if installing them would exceed
`RLIMIT_NOFILE`, the excess are closed; `MSG_CMSG_CLOEXEC` sets
close-on-exec on the received fds. Linux also charges in-flight fds against
`RLIMIT_NOFILE` since 4.5 to prevent a sender from pinning unlimited
descriptions.

Good:

* Passing an open description is the right primitive for service managers,
  Wayland, D-Bus, and sandboxes.
* `MSG_CMSG_CLOEXEC` closes the race on the receive side.
* Rights are not attenuated by Linux, but the receiver can drop them by
  closing or wrapping.

Awkward:

* Installing fds requires taking the receiver's fd-table lock and allocating
  entries; it is not a zero-copy operation on the descriptor table.
* Truncation and `EMSGSIZE`/`ETOOMANYREFS` behavior is fiddly.
* There is no standard way to send a *subset* of rights; the receiver gets
  the same description. A native v2 can do better with an explicit rights
  mask, while the Linux layer keeps full `SCM_RIGHTS` semantics.

### 2.13 Summary of Linux's costs

| Facility | What it buys | What it costs | FerrumOS v2 decision |
|---|---|---|---|
| fdtable + `struct file` | shared offsets, CLOEXEC, fork/dup | RCU, refcounts, expansion copies | adopt the object model, not RCU |
| `openat2` | safe path resolution | path copy/walk; no glibc wrapper | adopt `open_how` + rights |
| `statx` | one extensible stat | 256-byte copy | adopt exact layout |
| `close_range` | bulk close/CLOEXEC | range/unshare edge cases | adopt |
| pidfd | stable process handle | one fd per process | make handles primary |
| clone3 | extensible spawn | huge flag matrix, fork semantics | native `spawn_ex`; Linux clone3 in compat |
| io_uring | batching, zero-copy | complexity, security surface | restricted ring |
| epoll | O(ready) readiness | syscall per modify, ET pitfalls | adopt LT-first |
| eventfd/timerfd | cheap event/timer fds | small object per fd | adopt |
| signalfd | signals as fds | cannot do sync signals | later, after A21 |
| memfd | anonymous shared file | seals/lifetime rules | shmem inode in page cache |
| splice/sendfile | no user copy | pipe/offset/alignment rules | page-ref implementation |
| `O_PATH` | path capability | no I/O | adopt |
| `O_CLOEXEC` | race-free exec hygiene | flag on every open variant | default CLOEXEC in native v2 |
| `SCM_RIGHTS` | fd transfer | install/limit/truncate | rights-aware native; POSIX in Linux layer |

---

## 3. FerrumOS API v2

### 3.1 Design rules

1. **Handles, not integers, for processes.** A process handle is an fd-like
   object with rights. A raw pid is a compatibility field, not the primary
   way to wait or kill.
2. **One open file description per `open`.** `dup`, `fork`, and
   `SCM_RIGHTS` share it; separate `open` calls do not.
3. **Descriptors are per-process; descriptions are shared.** A descriptor
   is a slot plus flags/rights. The description owns `f_pos`, status flags,
   and the inode reference.
4. **Sparse, bitmap-allocated fds.** Lowest-free allocation, `F_DUPFD`
   above a minimum, `close_range` bulk operations, soft 1024 / hard 1M
   limits.
5. **Close-on-exec by default in the native ABI.** A new fd is `CLOEXEC`
   unless the caller asks to inherit it. Linux compatibility keeps POSIX
   default-inherit because glibc and `dash` expect it.
6. **Rights are drop-only.** A descriptor can be attenuated before being
   passed on; it can never gain rights. The creator may start with all
   rights.
7. **Versioned structures.** Any syscall that takes a struct takes a `size`
   as the first field or an explicit size argument. New fields are appended;
   unknown nonzero fields return `E2BIG`.
8. **Hot paths do not allocate.** `read`, `write`, `getpid`, `fcntl`,
   `close`, and fd lookup use preallocated tables. Allocation is allowed in
   `open`, `spawn`, `mmap`, and ring setup.
9. **Single BSP is not an excuse for unsynchronized shared state.** Threads
   and preemption exist. Use per-table locks and `OpenFile` refcounts; do not
   assume a syscall runs to completion without another thread running.
10. **No ambient root.** Credentials and caps are explicit; a process starts
    with the creator's credentials minus anything the creator drops.
11. **The Linux ABI is a translation layer.** It may keep POSIX quirks
    (pid-based wait, default-inherit fds, `SCM_RIGHTS` without attenuation),
    but it uses the same `FdTable` and `OpenFile` objects.

### 3.2 Calling convention and numbering

Native calls use `int 0x80` today. Registers are:

```
rax = syscall number
rdi, rsi, rdx, r10, r8, r9 = arguments
rax = result (>= 0) or negative errno
```

**v1 and v2 use different errno spaces.** v1 keeps its historical compact
codes: `-1 EINVAL`, `-2 ENOMEM`, `-3 ENOENT`, `-4 EBADF`, `-5 EFAULT`,
`-6 EAGAIN`, `-7 EINTR`, `-8 ENOSYS`. v2 uses Linux negative errno values,
because the Linux layer already uses them and because new errors such as
`EMFILE` and `EEXIST` need standard numbers:

| errno | value | errno | value |
|---|---:|---|---:|
| `EPERM` | -1 | `ENOENT` | -2 |
| `EINTR` | -4 | `EIO` | -5 |
| `EBADF` | -9 | `EAGAIN` | -11 |
| `ENOMEM` | -12 | `EACCES` | -13 |
| `EFAULT` | -14 | `EEXIST` | -17 |
| `ENODEV` | -19 | `EINVAL` | -22 |
| `EMFILE` | -24 | `ENOSPC` | -28 |
| `ESPIPE` | -29 | `EROFS` | -30 |
| `EPIPE` | -32 | `ERANGE` | -34 |
| `ENOSYS` | -38 | `ENOTEMPTY` | -39 |
| `ELOOP` | -40 | `EOPNOTSUPP` | -95 |
| `ETIMEDOUT` | -110 | `ECANCELED` | -125 |

A v1 wrapper that is implemented on top of a v2 call must translate the
error back to the v1 code (for example `-2 -> -3` for `ENOENT`); a
v2-aware userland library must use the v2 constants. All v2-numbered calls
(64-127) use v2 errno. The v1-numbered calls (0-38) keep v1 errno even when
they operate on the new objects, so a v2 program must use 121/122/123 for
`read`/`write`/`close` and 124/125 for `munmap`/`mprotect` rather than the
v1 numbers 1/2/9/24. Do not mix the two error spaces in one comparison.

The v1 numbers 0-38 in `kernel/src/syscall.rs` stay frozen. v2 numbers are
additive. If A17 adds a native `syscall` fast path, the same numbers are used
and the entry selects the native table by `Task.abi`; the Linux entry keeps
its own table. The number space is:

| Range | Use |
|---:|---|
| 0-38 | v1, frozen |
| 39-63 | reserved for v1.x corrections (do not allocate without a doc update) |
| 64-79 | v2 process handles and job control |
| 80-111 | v2 file, fd, path, mmap, event, poll |
| 112-119 | v2 completion rings and limits |
| 120-127 | v2 core I/O, memory, cwd/umask, reserved |
| 128+ | future |

#### 3.2.1 Process syscalls

| nr | name | arguments (rdi, rsi, rdx, r10, r8, r9) | returns |
|---:|---|---|---|
| 64 | `spawn_ex` | `args*`, `size` | handle fd, or negative errno |
| 65 | `wait_handle` | `handle`, `timeout_ns`, `status*`, `flags` | 0, `-EAGAIN`, `-ECHILD` |
| 66 | `proc_kill` | `handle`, `sig`, `siginfo*`, `flags` | 0 |
| 67 | `proc_ctl` | `handle`, `cmd`, `arg` | command-specific |
| 68 | `proc_open` | `pid`, `flags` | handle fd |
| 69 | `proc_getfd` | `handle`, `target_fd`, `flags` | new fd |
| 70 | `pgrp_kill` | `pgid`, `sig` | 0 |
| 71 | `tty_ctl` | `fd`, `cmd`, `arg` | 0 |

`handle` is an fd in the caller's table whose `OpenFile` is a process
object. `handle = (u64)-1` in `wait_handle` means "any child" (the returned
`status.pid` identifies it); artificial sentinels must not use fd 0, which is
a valid descriptor. `timeout_ns = -1` means infinite; `0` means poll. `flags`
for `wait_handle`: `WAIT_NOHANG = 1`, `WAIT_KEEP = 2` (do not reap; only
valid with `WAIT_NOHANG`), `WAIT_THREAD = 4` (wait for one thread rather than
the group). A successful `wait_handle` reaps the process unless `WAIT_KEEP`
is set.

#### 3.2.2 File and fd syscalls

| nr | name | arguments | returns |
|---:|---|---|---|
| 80 | `openat2` | `dirfd`, `path*`, `how*`, `size` | fd |
| 81 | `close_range` | `first`, `last`, `flags` | 0 |
| 82 | `dup` | `fd` | new fd |
| 83 | `dup3` | `oldfd`, `newfd`, `flags` | new fd |
| 84 | `fcntl` | `fd`, `cmd`, `arg` | value |
| 85 | `statx` | `dirfd`, `path*`, `flags`, `mask`, `buf*` | 0 |
| 86 | `pread64` | `fd`, `buf*`, `len`, `off` | bytes |
| 87 | `pwrite64` | `fd`, `buf*`, `len`, `off` | bytes |
| 88 | `readv` | `fd`, `iov*`, `iovcnt` | bytes |
| 89 | `writev` | `fd`, `iov*`, `iovcnt` | bytes |
| 90 | `lseek` | `fd`, `off`, `whence` | new offset |
| 91 | `fsync` | `fd` | 0 |
| 92 | `fdatasync` | `fd` | 0 |
| 93 | `syncfs` | `fd` | 0 |
| 94 | `ftruncate` | `fd`, `len` | 0 |
| 95 | `fallocate` | `fd`, `mode`, `off`, `len` | 0 |
| 96 | `mmap2` | `addr`, `len`, `prot`, `flags`, `fd`, `off` | VA |
| 97 | `msync` | `addr`, `len`, `flags` | 0 |
| 98 | `madvise` | `addr`, `len`, `advice` | 0 |
| 99 | `memfd_create` | `name*`, `flags` | fd |
| 100 | `splice` | `fd_in`, `off_in*`, `fd_out`, `off_out*`, `len`, `flags` | bytes |
| 101 | `sendfile` | `out_fd`, `in_fd`, `off*`, `count` | bytes |
| 102 | `copy_file_range` | `in`, `off_in*`, `out`, `off_out*`, `len`, `flags` | bytes |
| 103 | `eventfd2` | `initval`, `flags` | fd |
| 104 | `timerfd_create` | `clockid`, `flags` | fd |
| 105 | `timerfd_settime` | `fd`, `flags`, `new*`, `old*` | 0 |
| 106 | `timerfd_gettime` | `fd`, `cur*` | 0 |
| 107 | `epoll_create1` | `flags` | epfd |
| 108 | `epoll_ctl` | `epfd`, `op`, `fd`, `event*` | 0 |
| 109 | `epoll_wait` | `epfd`, `events*`, `maxevents`, `timeout_ns` | count |
| 110 | `signalfd4` | `fd`, `mask*`, `sizemask`, `flags` | fd |
| 111 | `poll` | `fds*`, `nfds`, `timeout_ns` | count |

The existing v1 calls remain meaningful on the new table for v1 binaries:
`read` (1), `write` (2), `open` (8), `close` (9), `pipe` (25), and `mmap`
(23) operate on the dynamic objects but keep the v1 errno space. v2
programs use `read` (121), `write` (122), `close` (123), `openat2` (80),
`pipe2` (116), and `mmap2` (96), and receive v2 errno. `mmap` (23) keeps its
native anonymous-only signature; `mmap2` (96) is the full file-backed API.

#### 3.2.3 Rings, limits, cwd, core I/O, and memory

| nr | name | arguments | returns |
|---:|---|---|---|
| 112 | `io_ring_setup` | `entries`, `params*` | ring fd |
| 113 | `io_ring_enter` | `ring_fd`, `to_submit`, `min_complete`, `flags`, `timeout_ns` | submitted/waited |
| 114 | `io_ring_register` | `ring_fd`, `opcode`, `arg`, `nr_args` | 0 |
| 115 | `prlimit` | `pid`, `resource`, `new*`, `old*` | 0 |
| 116 | `pipe2` | `fds*`, `flags` | 0 |
| 117 | `chdir` | `path*` | 0 |
| 118 | `fchdir` | `fd` | 0 |
| 119 | `getcwd` | `buf*`, `len` | bytes |
| 120 | `umask` | `mask` | old mask |
| 121 | `read` | `fd`, `buf*`, `len` | bytes |
| 122 | `write` | `fd`, `buf*`, `len` | bytes |
| 123 | `close` | `fd` | 0 |
| 124 | `munmap` | `addr`, `len` | 0 |
| 125 | `mprotect` | `addr`, `len`, `prot` | 0 |
| 126 | `mremap` | `old_addr`, `old_len`, `new_len`, `flags`, `new_addr` | addr |
| 127 | reserved | 0 | `ENOSYS` |

`AT_FDCWD` is `-100`, matching Linux. `RLIMIT_NOFILE` is resource 7,
matching Linux. `pipe2` flags use Linux `O_CLOEXEC`/`O_NONBLOCK` values.

### 3.3 Object model

```
Process --owns--> FdTable --entries--> FdEntry --ref--> OpenFile --ref--> Inode
   |                 ^                    |                 |                 |
   |                 |                    |                 |                 +-- page cache
   |                 +-- refcount         +-- FD_CLOEXEC     +-- f_pos
   |                     (threads/fork)   +-- rights         +-- f_flags
   +-- handles --> ProcHandle --ref--> Process              +-- f_op
```

#### `FdTable`

```c
struct ferrum_fd_table {
    u32 refs;            /* shared by CLONE_FILES; fork copies */
    u32 lock;            /* IrqSpinLock */
    u32 max_fds;         /* current table capacity, >= 64 */
    u32 limit_cur;       /* soft RLIMIT_NOFILE */
    u32 limit_max;       /* hard RLIMIT_NOFILE, <= 1,048,576 */
    u32 nr_chunks;       /* ceil(max_fds / 64) */
    u32 hint;            /* next allocation hint */
    u32 flags;           /* FD_TABLE_SHARED, FD_TABLE_UNSHARED */
    u64 inline_open;     /* bits 0..63 */
    u64 inline_cloexec;  /* bits 0..63 */
    struct ferrum_fd_entry inline_entries[64];
    u64 *chunk_map;      /* one bit per 64-entry chunk, fd >= 64 */
    struct ferrum_fd_chunk **chunks;
};
```

* The first 64 descriptors live inline. This covers stdio, the shell's
  pipes, and almost every small program without a pointer chase.
* Descriptors 64..`max_fds` live in 64-entry chunks. A chunk is allocated on
  first use; `chunk_map` marks populated chunks.
* `limit_cur` starts at 1024 (the default soft `RLIMIT_NOFILE`) and
  `limit_max` at 1,048,576 (the hard limit). `max_fds` is the allocated
  capacity, starting at 64; it grows only when a descriptor at or above the
  current capacity is installed. Raising the soft limit grows the table
  lazily; lowering it does not close fds above the new limit, matching Linux
  ("lowering the soft limit succeeds but prevents further allocation").
* `limit_max` is additionally capped by the system-wide `nr_open`
  (1,048,576). A process that never opens a high fd pays only 64 inline
  entries plus a small table. The chunk index is `fd >> 6`; chunk 0 is unused
  because fds 0-63 are inline, so the directory has one spare pointer.
* `FdEntry` is 24 bytes:

```c
struct ferrum_fd_entry {
    struct ferrum_open_file *file; /* NULL = free */
    u64 rights;                    /* FD_R_* drop-only mask */
    u32 flags;                     /* FD_CLOEXEC, FD_CLOFORK */
    u32 generation;                /* debug/stale-handle detection */
};
```

`generation` is not exposed as the fd number (POSIX needs plain integers),
but it lets debug builds catch a stale internal reference. It is not a
security boundary.

#### `OpenFile`

```c
struct ferrum_open_file {
    u32 refs;              /* atomic; one per FdEntry + in-flight op */
    u32 flags;             /* O_APPEND, O_NONBLOCK, O_DIRECT, O_PATH, O_SYNC */
    u32 mode;              /* FMODE_READ/WRITE/MMAP/STAT/PROC */
    u32 _pad;
    u64 rights;            /* creator's rights; entry rights are a subset */
    i64 pos;               /* shared by dup/fork/SCM_RIGHTS */
    struct ferrum_spinlock pos_lock;
    const struct ferrum_file_ops *ops;
    struct ferrum_inode *inode;
    struct ferrum_dentry *dentry; /* pinned path for O_PATH */
    void *private;         /* pipe, socket, epoll, eventfd, proc, ring */
    u64 cookie;            /* generation for poll/debug */
};
```

* `open` creates one `OpenFile` with `pos = 0` (or `O_APPEND` behavior).
  `dup`, `fork`, and `SCM_RIGHTS` increment `refs` and share `pos`.
* `f_pos` is protected by `pos_lock` when the description is shared. A
  single-threaded process can use a fast path that checks `refs == 1` and
  updates without the lock; `pread`/`pwrite` never touch `pos`.
* `O_APPEND` writes take the inode's append lock and set `pos = size` under
  the same lock, making the seek+write atomic.
* `FD_CLOEXEC` lives in `FdEntry.flags`, not in `OpenFile`, because two
  descriptors to the same description can differ in close-on-exec.

#### `Inode`, `Dentry`, `Path`

```c
struct ferrum_inode {
    u32 refs;
    u32 mode;              /* S_IFMT | permission bits */
    u32 uid, gid;
    u64 size;
    u64 blocks;
    i64 atime, mtime, ctime, btime; /* ns */
    u32 nlink;
    u64 ino;
    struct ferrum_page_tree pages;
    const struct ferrum_inode_ops *ops;
    void *fs_private;
};

struct ferrum_dentry {
    u32 refs;
    struct ferrum_inode *inode;
    struct ferrum_dentry *parent;
    struct ferrum_mount *mount;
    u32 hash;
    u16 name_len;
    u8 name[64];
    u8 negative;
};
```

Paths are `(mount, dentry)`. `O_PATH` pins the dentry without opening the
inode for I/O. `openat2` resolves relative to a `dirfd`'s path, not to a
global string.

### 3.4 FD table algorithms

All operations take `FdTable.lock` for updates. Reads either take the lock
briefly or use an `OpenFile` refcount.

* **Lookup** `fd_get(fd, need_rights)`:
  1. `if fd >= max_fds` -> `EBADF` (slot is beyond the allocated capacity).
     Do **not** reject an already-open fd just because the soft limit was
     lowered below it; `RLIMIT_NOFILE` only constrains new allocations.
  2. `if fd < 64`: test `inline_open` bit, entry = `inline_entries[fd]`.
  3. else: `chunk = chunks[fd >> 6]`; test `chunk_map` bit; test
     `chunk->open` bit; entry = `chunk->entries[fd & 63]`.
  4. Check `entry->rights & need_rights == need_rights`.
  5. `open_file_get(entry->file)` (refcount) unless the table is provably
     unshared and the caller will not block. v2 starts with the refcount
     always, then optimizes with a `FD_TABLE_SHARED` flag.
* **Allocate** `fd_alloc(min, flags)`:
  1. If `min >= limit_cur`, return `EMFILE`.
  2. Start at `max(min, hint)`.
  3. If `min < 64`, scan `~inline_open` for the first zero bit at or above
     `min` and below `min(limit_cur, 64)`; if found, set it and return.
  4. Otherwise, scan `chunk_map` for a chunk with a free bit below
     `limit_cur`, then scan its `open` word. If found, set the bit and
     return.
  5. If no free slot exists below `limit_cur`, return `EMFILE`. A specific
     high fd is handled by `fd_install`/`fd_dup2`, which grow the capacity
     to cover it before installing.
  6. `hint = fd + 1` for locality, wrapping at `limit_cur`.
* **Install** `fd_install(fd, file, flags, rights)`:
  1. `if fd >= limit_cur` -> `EMFILE`; if `fd >= max_fds`, grow capacity.
  2. If the slot is occupied, `EEXIST` (or close it first for `dup2`).
  3. `open_file_get(file)`; write entry; set open bit; set the `cloexec`
     bitmap bit if `flags & FD_CLOEXEC`, otherwise clear it.
* **Close** `fd_close(fd)`:
  1. Clear the open bit, copy the entry out, clear the slot.
  2. `open_file_put(file)`; if the last reference, call `f_op->release`.
  3. Clear `hint` if it pointed at this slot.
* **Dup** `fd_dup(old, min, flags)`:
  1. `fd_get(old)` for the duration of the operation.
  2. `fd_alloc(min, flags)`.
  3. `fd_install(new, file, flags, rights)`, which takes the new entry's
     reference.
  4. `fd_put(old)` releases the temporary reference; the new entry keeps the
     description alive.
* **Dup2/dup3** `fd_dup2(old, new, flags)`:
  1. If `old == new`, return `new` (Linux `dup2` no-op).
  2. Validate `old`; check `new < limit_cur`; grow capacity if needed.
  3. Under the table lock, close `new` if open, install old's `OpenFile` at
     `new`, set `FD_CLOEXEC` if requested.
* **Close range**:
  1. Reject `first > last` with `EINVAL`; clamp `last` to `max_fds - 1`
     (not to the soft limit; existing fds above a lowered soft limit must
     still be closable).
  2. For `CLOSE_RANGE_UNSHARE`, copy the table first.
  3. For each 64-bit word in `[first,last]`, `open &= ~mask`,
     `cloexec &= ~mask`; for each set bit, `open_file_put`.
  4. `CLOSE_RANGE_CLOEXEC` sets the bits instead of closing.
* **Fork copy** `fd_table_copy()`:
  1. Allocate a table with the same capacity and `limit_cur`/`limit_max`.
  2. Copy inline entries and populated chunks.
  3. For each open entry, `open_file_get`.
  4. `FD_CLOEXEC` is copied; it only matters at exec, not at fork.
* **CLONE_FILES**:
  1. `fd_table_get()` increments `refs`; both tasks point at the same table.
  2. Any mutation is visible to all threads, as POSIX requires.
  3. `exec` in one thread calls `fd_table_unshare()` first, then closes
     CLOEXEC entries in the new private table.
* **Exec preparation**:
  1. Unshare if the table is shared.
  2. For each open bit with the corresponding `cloexec` bit set, close.
  3. Do not compact or renumber; POSIX keeps fd numbers.

The 64-entry chunk is a compromise: a flat array is faster for low fds, a
radix tree is more memory-efficient for sparse high fds. The inline-first
hybrid gives the common case one load and the sparse case two loads, without
a 16 MiB allocation for a process that opens fd 1,000,000 once.

### 3.5 Process handles, `spawn_ex`, wait, kill, job control

#### 3.5.1 `spawn_ex`

`spawn_ex` creates a new process from an ELF image and returns a handle. It
does not modify the caller's address space, does not return twice, and does
not require a separate `exec` step.

```c
struct ferrum_str {
    u64 ptr;
    u64 len;
};

struct ferrum_fd_map {  /* 24 bytes */
    i32 child_fd;    /* target slot; -1 = lowest free */
    u32 flags;       /* FD_MAP_* */
    i32 parent_fd;   /* source slot; -1 = close/no source */
    u32 _pad;
    u64 rights;      /* 0 = inherit source rights; else subset */
};

struct ferrum_spawn_args {
    u64 size;          /* 0x00, sizeof(struct ferrum_spawn_args) */
    u64 flags;         /* 0x08, SPAWN_* */
    u64 path;          /* 0x10, user pointer */
    u64 path_len;      /* 0x18 */
    u64 argv;          /* 0x20, ferrum_str[] */
    u64 argc;          /* 0x28 */
    u64 env;           /* 0x30, ferrum_str[] */
    u64 envc;          /* 0x38 */
    u64 cwd_fd;        /* 0x40, AT_FDCWD or O_PATH dir fd */
    u64 fd_map;        /* 0x48, ferrum_fd_map[] */
    u64 fd_map_count;  /* 0x50 */
    u64 exec_fd;       /* 0x58, O_PATH file to exec, or -1 */
    u64 reserved[4];   /* 0x60..0x80, must be zero */
};
```

Size is 128 bytes. `SYS_SPAWN_EX(args, sizeof(args))` returns a handle fd
installed in the parent's table. `exec_fd` allows `fexecve`-style execution
from an `O_PATH` descriptor (it must carry `FD_R_EXEC`); if it is not `-1`,
`path` is ignored.

`SPAWN_*` flags:

| flag | value | meaning |
|---|---:|---|
| `SPAWN_NEW_PGRP` | `1<<0` | child starts in a new process group with pgid = child pid |
| `SPAWN_NEW_SESSION` | `1<<1` | child starts a new session and process group |
| `SPAWN_CTTY` | `1<<2` | child's first tty fd becomes its controlling terminal |
| `SPAWN_SUSPEND` | `1<<3` | child starts stopped (SIGSTOP-like) before first user instruction |
| `SPAWN_CLOEXEC_DEFAULT` | `1<<4` | close all inherited fds except those explicitly mapped |
| `SPAWN_EMPTY_ENV` | `1<<5` | ignore `env` and give the child an empty environment |
| `SPAWN_NO_NEW_PRIVS` | `1<<6` | child may not gain credentials through setuid-like files |
| `SPAWN_SELF_HANDLE` | `1<<7` | install a handle to the child in the child itself |

`FD_MAP_*` values: `REPLACE=1`, `CLOEXEC=2`, `CLOSE=4`, `REQUIRED=8`,
`INHERIT_RIGHTS=16`.

`fd_map` semantics:

* `child_fd >= 0`, `parent_fd >= 0`: duplicate `parent_fd` into `child_fd`.
  If `child_fd` is already occupied, `EEXIST` unless `FD_MAP_REPLACE`.
* `child_fd >= 0`, `parent_fd == -1`, `FD_MAP_CLOSE`: ensure `child_fd` is
  closed in the child.
* `child_fd == -1`: allocate the lowest free child slot.
* `FD_MAP_CLOEXEC`: set `FD_CLOEXEC` on the child entry.
* `FD_MAP_REQUIRED`: fail the spawn if the map cannot be satisfied.
* `rights != 0`: intersect the source rights with `rights`; `0` inherits.
* If `fd_map_count == 0` and `SPAWN_CLOEXEC_DEFAULT` is not set, the child
  inherits the parent's table minus `FD_CLOEXEC` entries (exec-like). The
  shell passes an explicit map for 0/1/2 and uses `SPAWN_CLOEXEC_DEFAULT` for
  everything else.

`argv`/`env` are arrays of `{ptr,len}`, not NUL-terminated strings. This
avoids a `strlen` over user memory and lets the kernel copy exactly the
declared bytes. Total `argv`+`env` is capped at 128 KiB (`E2BIG`). The child
stack is built with `argc`, `argv[]`, a NULL, `envp[]`, a NULL, and an auxv
ending in `AT_NULL`; `%rsp` is 16-byte aligned.

`cwd_fd`: `AT_FDCWD` inherits the parent's cwd; otherwise an `O_PATH`
directory fd pins the dentry. The child's `Process.cwd` is a `(mount,dentry)`
reference, not a string.

#### 3.5.2 `wait_handle`

```c
struct ferrum_wait_status {  /* 88 bytes */
    u32 size;       /* sizeof, version */
    u32 flags;      /* WAIT_STATUS_* */
    i32 pid;        /* tgid */
    i32 code;       /* exit code if normal */
    u32 signal;     /* terminating signal, 0 if none */
    u32 state;      /* PROC_EXITED / PROC_KILLED / PROC_STOPPED */
    u64 cpu_ns;
    u64 start_ns;
    u64 end_ns;
    u64 maxrss;
    u64 reserved[4];
};
```

`wait_handle(handle, timeout_ns, status, flags)`:

* Checks `FD_R_WAIT`.
* If the process is running, sleeps on `Process.waitq` until exit or timeout.
* On exit, fills `status`, reaps the process (drops its resources) unless
  `WAIT_KEEP`.
* Returns `0`, `-EAGAIN` on timeout, `-ECHILD` if already reaped or not a
  child.
* `handle = (u64)-1` waits for any child; `status.pid` identifies it.

A process handle remains valid after the process exits, until the handle is
closed. `poll(handle)` returns `POLLIN` when the process is a zombie and
`POLLHUP` after it is reaped. `read(handle)` is not supported (`EINVAL`);
the handle is for control, not data.

#### 3.5.3 `proc_kill`, `proc_ctl`, `proc_open`, `proc_getfd`

`proc_kill(handle, sig, siginfo, flags)`:

* Requires `FD_R_SIGNAL`.
* `sig = 0` performs an existence/permission check, like `kill(pid, 0)`.
* Signals are delivered by the A21 signal layer. Until that layer exists,
  `SIGKILL` and `SIGSTOP` are implemented as direct state changes; other
  signals return `ENOSYS`.
* `siginfo` may be `NULL`; if non-NULL, it is copied and validated.

`proc_ctl(handle, cmd, arg)` commands:

| cmd | name | arg | result |
|---:|---|---|---|
| 0 | `GET_PID` | 0 | tgid |
| 1 | `GET_TGID` | 0 | tgid |
| 2 | `GET_PGRP` | 0 | pgid |
| 3 | `SET_PGRP` | pgid (0 = own pid) | 0 |
| 4 | `GET_SID` | 0 | sid |
| 5 | `SETSID` | 0 | new sid |
| 6 | `GET_STATE` | 0 | `PROC_*` state |
| 7 | `GET_STATS` | `ferrum_proc_stats*` | 0 |
| 8 | `GET_RIGHTS` | 0 | rights mask |
| 9 | `SET_RIGHTS` | mask | 0 (drop-only) |
| 10 | `SET_PRIORITY` | nice value | 0 |
| 11 | `GET_EXIT` | `ferrum_wait_status*` | 0 (does not reap) |
| 12 | `SET_CTTY` | tty fd or -1 | 0 |
| 13 | `GET_CTTY` | 0 | tty fd or -1 |

`SET_PGRP`/`SETSID` enforce the POSIX rules: a process may join a process
group in the same session, a session leader may not call `SETSID`, and a
child may be moved before it execs. The kernel checks that the target pgid
exists; a pgid is a pid in the same pid namespace (FerrumOS has one flat pid
space).

`proc_open(pid, flags)` returns a handle to an existing process. Default
rights:

* parent -> `WAIT|SIGNAL|STATS|POLL`
* same uid -> `SIGNAL|STATS|POLL`
* otherwise -> `STATS|POLL` only if permitted; `EPERM` otherwise.

`flags` includes `PROC_OPEN_THREAD` (`1`, handle a specific thread rather
than the thread group), `PROC_OPEN_NONBLOCK` (`2`), and `PROC_OPEN_GETFD`
(`4`, request `FD_R_GETFD`; still subject to the ptrace-like check). This is
the pidfd analogue.

`proc_getfd(handle, target_fd, flags)` duplicates a descriptor from another
process into the caller. It requires `FD_R_GETFD`, which is only granted by
`proc_open` when the caller has the equivalent of `CAP_SYS_PTRACE` or is the
parent with an explicit `PROC_OPEN_GETFD` flag. The duplicated description
gets the same `OpenFile` (shared offset), with rights intersected with the
caller's requested rights. This is the `pidfd_getfd` analogue, and it is
deliberately harder to obtain than `wait`/`signal`.

#### 3.5.4 Process groups, sessions, job control

`Process` has `pid`, `tgid`, `pgid`, `sid`, `ctty`, `parent`, and
`waitq`. `pgrp_kill(pgid, sig)` sends to every process in the group after a
credential check (same uid, or `CAP_KILL`); it deliberately does not require
a handle to each member, because a shell may not have opened one for every
child. The shell uses it for `kill %1` and for terminal-generated signals.

Job control needs a terminal driver:

* `tty_ctl(fd, TIOCSPGRP, pgid)` sets the foreground process group;
* `TIOCGPGRP` reads it;
* `TIOCSCTTY` attaches a controlling terminal (only if the process is a
  session leader and has no ctty);
* the x86 ioctl values are `TIOCGPGRP=0x540F`, `TIOCSPGRP=0x5410`,
  `TIOCSCTTY=0x540E`;
* `SIGTSTP`/`SIGCONT`/`SIGTTIN`/`SIGTTOU` are delivered by A21.

Until A21 and A22 (PTY) land, v2 can implement group membership, group
`SIGKILL`, and foreground-pgrp storage; full interactive job control is a
later phase. The API is designed so the terminal driver only needs to call
`signal_pgrp(pgid, sig)` and the process layer only needs to expose
`set_pgrp`/`get_pgrp`.

### 3.6 Paths, `openat2`, `statx`

#### 3.6.1 `openat2`

```c
struct ferrum_open_how {
    u64 flags;      /* O_*; same numeric values as Linux x86_64 */
    u64 mode;       /* 07777, only with O_CREAT/O_TMPFILE */
    u64 resolve;    /* RESOLVE_*; same values as Linux */
    u64 rights;     /* FD_R_*; 0 = default for flags */
    u64 reserved[4];/* must be zero */
};
```

`size` must be at least 32 and at most 64; a larger size with nonzero
unknown bytes returns `E2BIG`; a smaller size uses the fields present.
`flags` accepts the Linux x86_64 `O_*` values, including `O_PATH` and
`O_TMPFILE`. The key values are: `O_RDONLY=0`, `O_WRONLY=1`, `O_RDWR=2`,
`O_CREAT=0x40`, `O_EXCL=0x80`, `O_TRUNC=0x200`, `O_APPEND=0x400`,
`O_NONBLOCK=0x800`, `O_DSYNC=0x1000`, `O_DIRECT=0x4000`,
`O_DIRECTORY=0x10000`, `O_NOFOLLOW=0x20000`, `O_CLOEXEC=0x80000`,
`O_PATH=0x200000`, `O_TMPFILE=0x410000`. `AT_FDCWD=-100`,
`AT_SYMLINK_NOFOLLOW=0x100`, `AT_NO_AUTOMOUNT=0x800`,
`AT_EMPTY_PATH=0x1000`. `mmap2` uses `MAP_SHARED=1`, `MAP_PRIVATE=2`,
`MAP_FIXED=0x10`, `MAP_ANONYMOUS=0x20`, `MAP_POPULATE=0x8000`,
`MAP_FIXED_NOREPLACE=0x100000`.

Additional native flags:

| flag | value | meaning |
|---|---:|---|
| `O_INHERIT` | `0x8000_0000` | clear `FD_CLOEXEC` on the new fd (native default is CLOEXEC) |
| `O_RIGHTS` | `0x4000_0000` | `how.rights` is authoritative; fail if the caller cannot grant it |

`RESOLVE_*` uses the Linux values: `BENEATH=0x08`, `IN_ROOT=0x10`,
`NO_MAGICLINKS=0x02`, `NO_SYMLINKS=0x04`, `NO_XDEV=0x01`, `CACHED=0x20`.
`RESOLVE_CACHED` fails with `EAGAIN` if any component needs I/O to resolve;
it is the fast path for a warm dcache.
`O_PATH` returns an fd with `PATH|STAT|DUP|PASS|OPEN|EXEC` rights; `read`,
`write`, `mmap`, `ftruncate`, `ioctl` return `EBADF`. `OPEN` lets it be a
`dirfd`; `EXEC` lets it be used as `spawn_ex(exec_fd=...)` after the inode's
execute permission is checked. `O_PATH|O_NOFOLLOW` pins a symlink for
`statx(AT_EMPTY_PATH)` and `readlinkat`.

Native default is `FD_CLOEXEC` for every new fd. A program that wants a
child to inherit a descriptor must pass `O_INHERIT` or set `F_SETFD` to
clear `FD_CLOEXEC`. This is a deliberate divergence from POSIX; the Linux
layer keeps POSIX default-inherit.

#### 3.6.2 `statx`

v2 uses the exact Linux `struct statx` byte layout (256 bytes including the
reserved tail), with the same `STATX_*` mask bits and `AT_*` flags. The
fields and offsets are:

| offset | field | type |
|---:|---|---|
| 0x00 | `stx_mask` | u32 |
| 0x04 | `stx_blksize` | u32 |
| 0x08 | `stx_attributes` | u64 |
| 0x10 | `stx_nlink` | u32 |
| 0x14 | `stx_uid` | u32 |
| 0x18 | `stx_gid` | u32 |
| 0x1c | `stx_mode` | u16 + 2 pad |
| 0x20 | `stx_ino` | u64 |
| 0x28 | `stx_size` | u64 |
| 0x30 | `stx_blocks` | u64 |
| 0x38 | `stx_attributes_mask` | u64 |
| 0x40 | `stx_atime` | `{i64 sec; u32 nsec; u32 pad}` |
| 0x50 | `stx_btime` | same |
| 0x60 | `stx_ctime` | same |
| 0x70 | `stx_mtime` | same |
| 0x80 | `stx_rdev_major` / `minor` | u32 / u32 |
| 0x88 | `stx_dev_major` / `minor` | u32 / u32 |
| 0x90 | `stx_mnt_id` | u64 |
| 0x98 | `stx_dio_mem_align` | u32 |
| 0x9c | `stx_dio_offset_align` | u32 |
| 0xa0 | `stx_subvol` | u64 |
| 0xa8 | `stx_atomic_write_unit_min` | u32 |
| 0xac | `stx_atomic_write_unit_max` | u32 |
| 0xb0 | `stx_atomic_write_segments_max` | u32 |
| 0xb4 | `stx_dio_read_offset_align` | u32 |
| 0xb8 | `stx_atomic_write_unit_max_opt` | u32 |
| 0xbc | reserved | 68 bytes |

`statx(dirfd, path, flags, mask, buf)` supports `AT_EMPTY_PATH`,
`AT_SYMLINK_NOFOLLOW`, `AT_NO_AUTOMOUNT`, and the `AT_STATX_*_SYNC` flags.
`mask` is advisory: the kernel fills what it has and sets/clears `stx_mask`
accordingly. A filesystem that does not support `btime` clears
`STATX_BTIME`; a filesystem without permissions reports `uid/gid` from the
mount or the caller until FFS2 adds real ownership.

`fstat` is `statx(fd, "", AT_EMPTY_PATH, STATX_BASIC_STATS, buf)`; `lstat`
is `statx(AT_FDCWD, path, AT_SYMLINK_NOFOLLOW, ...)`.

#### 3.6.3 `fcntl` and `close_range` command values

`fcntl` uses the Linux command numbers where they exist, so the Linux
layer is a value pass-through:

| cmd | value | argument | effect |
|---|---:|---|---|
| `F_DUPFD` | 0 | min fd | lowest free fd `>= min`, same description |
| `F_GETFD` | 1 | 0 | `FD_CLOEXEC`/`FD_CLOFORK` bits |
| `F_SETFD` | 2 | flags | set descriptor flags |
| `F_GETFL` | 3 | 0 | `O_APPEND`/`O_NONBLOCK`/`O_PATH`/... |
| `F_SETFL` | 4 | flags | set status flags on the description |
| `F_SETOWN` | 8 | pid/handle | owner for `SIGIO`/`EPOLL` (later) |
| `F_GETOWN` | 9 | 0 | owner |
| `F_DUPFD_CLOEXEC` | 1030 | min fd | `F_DUPFD` + `FD_CLOEXEC` |
| `F_SETPIPE_SZ` | 1031 | bytes | pipe capacity |
| `F_GETPIPE_SZ` | 1032 | 0 | pipe capacity |
| `F_ADD_SEALS` | 1033 | seal mask | memfd seals |
| `F_GET_SEALS` | 1034 | 0 | memfd seals |
| `F_GET_RIGHTS` | `0x4000` | 0 | native rights mask |
| `F_SET_RIGHTS` | `0x4001` | mask | drop-only rights update |

`close_range` flags use the Linux values: `CLOSE_RANGE_UNSHARE=2`,
`CLOSE_RANGE_CLOEXEC=4`. `first > last` is `EINVAL`; the range is clamped to
the table capacity (`max_fds - 1`), **not** to the soft limit, because fds
that were opened before the soft limit was lowered must still be closable.
Errors closing individual descriptors are ignored, as Linux documents.

### 3.7 Synchronous file I/O

v2 `read`/`write` are 121/122 (v1 1/2 remain compatibility wrappers with v1
errno). Both become descriptor operations on `OpenFile`:

* `read(fd, buf, len)`:
  1. `fd_get(fd, FD_R_READ)`.
  2. If `O_PATH`, `EBADF`.
  3. `f_op->read(file, buf, len, &pos)`: pipe/socket/console/page-cache.
  4. Validate the user buffer once and copy directly into user pages. Do
     not bounce through a 256/512-byte kernel stack buffer.
  5. Update `pos` under `pos_lock` unless `pread`.
* `write` is the mirror. For a regular file, copy user data into the page
  cache page, mark dirty, and return; writeback is asynchronous. `O_SYNC`
  waits for the page and metadata; `O_DSYNC` waits for data and size.
* `readv`/`writev` iterate an iovec array with a total cap (1 MiB per call
  initially) and the same direct-copy path. `preadv`/`pwritev` with
  `RWF_NOWAIT` can return `EAGAIN` instead of blocking.
* `lseek` supports `SEEK_SET/CUR/END` for seekable files; `ESPIPE` for
  pipes/sockets. `O_APPEND` ignores the requested offset for writes.
* `fsync` flushes the inode's dirty pages and metadata; `fdatasync` may skip
  timestamps; `syncfs` flushes the mount.
* `ftruncate` adjusts inode size and page cache; `fallocate` reserves blocks
  (mode 0 only initially; `FALLOC_FL_PUNCH_HOLE` later).

The v1 `SYS_WRITE_FILE(path, data)` remains for compatibility but is
implemented as open+write+close in the kernel, not as a separate VFS path.
The native ABI no longer needs a path-based write for normal programs.

### 3.8 Completion rings

The ring is deliberately smaller than io_uring. It is one ring per process
(or per thread, if the process wants independent submission), shared pages,
and a strict allow-list of opcodes.

#### 3.8.1 Setup

```c
struct ferrum_io_ring_params {  /* 136 bytes */
    u32 size;          /* sizeof, version */
    u32 flags;         /* FIO_RING_* */
    u32 sq_entries;    /* in: requested; out: actual */
    u32 cq_entries;    /* out; default 2 * sq_entries */
    u32 features;      /* out: FIO_FEAT_* */
    u32 sq_head;       /* out: offset in SQ ring */
    u32 sq_tail;
    u32 sq_ring_mask;
    u32 sq_ring_entries;
    u32 sq_flags;
    u32 sq_dropped;
    u32 sq_array;
    u32 cq_head;
    u32 cq_tail;
    u32 cq_ring_mask;
    u32 cq_ring_entries;
    u32 cq_overflow;
    u32 cq_flags;
    u32 cqes;
    u32 _pad0;
    u64 sq_ring_va;    /* out: user VA of SQ ring */
    u64 cq_ring_va;    /* out: user VA of CQ ring */
    u64 sqes_va;       /* out: user VA of SQE array */
    u64 reserved[4];
};
```

`io_ring_setup(entries, params)` allocates the ring pages, maps them into the
caller, fills the offsets/VAs, and returns a ring fd. `entries` must be a
power of two between 1 and 4096 initially. `flags`:

| flag | meaning |
|---|---|
| `FIO_RING_CQSIZE` (`1`) | use `cq_entries` from the caller; must be >= `sq_entries` |
| `FIO_RING_SINGLE_ISSUER` (`2`) | only the creating thread may submit |
| `FIO_RING_DEFER` (`4`) | process completions only on `io_ring_enter(GETEVENTS)` |
| `FIO_RING_R_DISABLED` (`8`) | start disabled; enable via `REGISTER_ENABLE` |

No `SQPOLL` initially: it needs a kernel thread and a credential model, and
the single BSP makes the wakeup path expensive. `FIO_FEAT_NODROP` is
advertised when the CQ overflow list is implemented; until then the kernel
stops submitting when the CQ is full and returns `-EBUSY` from `enter`.

#### 3.8.2 SQE and CQE

```c
struct ferrum_io_sqe {
    u8  opcode;       /* 0x00 */
    u8  flags;        /* 0x01, FIO_SQE_* */
    u16 ioprio;       /* 0x02 */
    i32 fd;           /* 0x04 */
    u64 off;          /* 0x08 */
    u64 addr;         /* 0x10 */
    u32 len;          /* 0x18 */
    u32 op_flags;     /* 0x1c, opcode-specific */
    u64 user_data;    /* 0x20 */
    u16 buf_index;    /* 0x28 */
    u16 file_index;   /* 0x2a */
    u32 personality;  /* 0x2c, must be 0 */
    u64 addr2;        /* 0x30 */
    u64 _pad;         /* 0x38 */
}; /* 64 bytes */

struct ferrum_io_cqe {
    u64 user_data;    /* 0x00 */
    i32 res;          /* 0x08: result or -errno */
    u32 flags;        /* 0x0c: FIO_CQE_* */
}; /* 16 bytes */
```

`FIO_SQE_*`:

| flag | value | meaning |
|---|---:|---|
| `FIXED_FILE` | 1 | `fd` is an index into registered files |
| `LINK` | 2 | next SQE runs only if this one succeeds |
| `DRAIN` | 4 | wait for all previous requests before starting |
| `ASYNC` | 8 | force async worker path |
| `MULTISHOT` | 16 | one SQE, many CQEs (`ACCEPT`, `RECV`, `POLL_ADD`) |
| `BUFFER_SELECT` | 32 | pick a buffer from a provided buffer group |
| `CQE_SKIP_SUCCESS` | 64 | no CQE on success; errors still produce one |

`FIO_CQE_*`: `MORE=1` (multishot has more completions), `BUFFER=2` (upper
16 bits of `flags` carry the buffer id), `NOTIF=4` (zero-copy notification).

#### 3.8.3 Opcodes

| opcode | name | arguments in SQE |
|---:|---|---|
| 0 | `NOP` | none |
| 1 | `READ` | `fd`, `addr`, `len`, `off` |
| 2 | `WRITE` | `fd`, `addr`, `len`, `off` |
| 3 | `READV` | `fd`, `addr=iovec*`, `len=iovcnt`, `off` |
| 4 | `WRITEV` | same |
| 5 | `FSYNC` | `fd`, `op_flags=FIO_FSYNC_*` |
| 6 | `CLOSE` | `fd` |
| 7 | `OPENAT` | `fd=dirfd`, `addr=path*`, `len=path_len`, `off=how*` |
| 8 | `STATX` | `fd=dirfd`, `addr=path*`, `len=path_len`, `off=statx*` |
| 9 | `POLL_ADD` | `fd`, `op_flags=events` |
| 10 | `ACCEPT` | `fd`, `addr=sockaddr*`, `addr2=addrlen*`, `op_flags=flags` |
| 11 | `RECV` | `fd`, `addr`, `len`, `op_flags=MSG_*` |
| 12 | `SEND` | `fd`, `addr`, `len`, `op_flags=MSG_*` |
| 13 | `SPLICE` | `fd`, `off`, `addr2=fd_out`, `len`, `op_flags` |
| 14 | `SENDFILE` | `fd=in`, `off`, `addr2=out`, `len` |
| 15 | `TIMEOUT` | `addr=timespec*`, `off=count`, `op_flags` |
| 16 | `CANCEL` | `addr=user_data`, `off=flags`, `op_flags=target_op` |
| 17 | `LINK_TIMEOUT` | `addr=timespec*`, `off=count` |
| 18 | `FALLOCATE` | `fd`, `off`, `len`, `op_flags=mode` |
| 19 | `MADVISE` | `addr`, `len`, `off=advice` |
| 20 | `PROC_WAIT` | `fd=handle`, `addr=status*`, `off=timeout_ns`, `op_flags` |
| 21 | `PROVIDE_BUFFERS` | `addr=buffer array`, `len=count`, `op_flags=group` |
| 22 | `REMOVE_BUFFERS` | `op_flags=group`, `len=count` |

Initial implementation (phase 3) covers 0-9 and 15-16; `ACCEPT`/`RECV`/
`SEND` depend on A22's Unix/inet socket work; `SPLICE`/`SENDFILE` depend on
the page cache (phase 4) and fall back to copying until then.

#### 3.8.4 Enter, register, cancellation, timeouts

`io_ring_enter(ring_fd, to_submit, min_complete, flags, timeout_ns)`:

* `to_submit` tells the kernel how many new SQEs to consume.
* `min_complete` waits until at least that many CQEs are available (or the
  timeout expires).
* `flags`: `ENTER_GETEVENTS=1`, `ENTER_SQ_WAKEUP=2` (no-op without SQPOLL),
  `ENTER_EXT_ARG=4` (reserved). Features: `FIO_FEAT_NODROP=1`,
  `FIO_FEAT_SINGLE_MMAP` is irrelevant because v2 maps the rings
  automatically.
* Returns the number of SQEs submitted, or `-EAGAIN` if `min_complete` was
  not reached before the timeout, or `-EBUSY` if the CQ is full and cannot
  be flushed.

`io_ring_register(ring_fd, opcode, arg, nr_args)`:

| opcode | name | arg |
|---:|---|---|
| 1 | `REGISTER_FILES` | `i32[]` fds |
| 2 | `REGISTER_BUFFERS` | `iovec[]` |
| 3 | `REGISTER_EVENTFD` | `i32*` eventfd |
| 4 | `REGISTER_RESTRICTIONS` | `ferrum_io_restriction[]` |
| 5 | `FILES_UPDATE` | `ferrum_io_rsrc_update*` |
| 6 | `ENABLE` | none (for `R_DISABLED`) |

Registered files/buffers take long-term references. Buffers are pinned and
accounted against `RLIMIT_MEMLOCK` (or a v2 equivalent); a buffer must be
anonymous, non-file-backed memory, same as io_uring. Registered file slots
are sparse: `-1` means empty.

Cancellation:

* `CANCEL` with `addr = user_data` cancels the request with that
  `user_data`; with `addr = 0` and `off = fd`, cancels all requests on an fd.
* `CANCEL` completes with `-ECANCELED` for each cancelled request, then its
  own CQE with `res = 0` (or `-ENOENT` if nothing matched).
* `TIMEOUT` completes after the relative/absolute time; `LINK_TIMEOUT`
  cancels the linked chain if it has not completed.
* `LINK` chains stop on the first error; the failed request's CQE has the
  error, subsequent linked requests get `-ECANCELED`.
* `DRAIN` waits for all prior requests in the ring, not just the link.

Completion ordering: requests may complete out of order. A multishot
`ACCEPT` emits one CQE per accepted connection with `MORE` set; the request
ends on error or cancellation. Multishot `RECV` uses provided buffers, one
CQE per buffer, `BUFFER` carrying the buffer id.

The ring's shared pages are normal cached memory; user and kernel must use
release/acquire fences on the head/tail as io_uring does. On a single BSP
this is mostly compiler ordering, but the fences are still required because
the compiler and the CPU can reorder.

### 3.9 Page cache, `mmap`, `memfd`, zero-copy

#### 3.9.1 Page cache

The page cache is the single backing store for regular-file data:

```c
struct ferrum_page {
    u64 phys;              /* physical page */
    u32 refs;              /* mappings + cache + in-flight I/O */
    u16 flags;             /* PG_UPTODATE, PG_DIRTY, PG_WRITEBACK, PG_ERROR */
    u16 _pad;
    struct ferrum_inode *inode;
    u64 index;             /* page index in inode */
    struct ferrum_page *hash_next;
    struct ferrum_page *lru_prev, *lru_next;
};
```

* Key: `(inode, page index)`; a hash table plus a radix tree for large files.
* Global cap: default 64 MiB or RAM/16, whichever is smaller, following the
  FFS2 design target. The cap is a tunable, not a hard architectural limit.
* Replacement: clock/LRU; dirty pages are written back before eviction;
  clean pages can be dropped.
* State: `UPTODATE` (data read), `DIRTY` (needs writeback), `WRITEBACK`
  (in flight), `ERROR` (I/O failed; reads return `EIO`).
* `read` copies from the page to the user buffer; `write` copies from user
  to the page and marks dirty. One copy, not two.
* `fsync` writes back dirty pages and metadata for the inode and waits.
  `fdatasync` may skip timestamps. `syncfs` walks the mount's dirty inodes.
* Readahead: per-`OpenFile` sequential detector; 128 KiB window, capped by
  the inode size and the global cache budget. `MADV_WILLNEED` starts
  readahead; `MADV_DONTNEED` drops clean pages.

#### 3.9.2 `mmap2`

```c
mmap2(addr, len, prot, flags, fd, off)
```

* Anonymous (`fd == -1` or `MAP_ANONYMOUS`): allocate pages on fault or
  eagerly with `MAP_POPULATE`.
* File-backed (`fd >= 0`): map page-cache pages at `off + page_index*4096`.
  The mapping holds a `Page` reference; `munmap` drops it.
* `MAP_SHARED`: the PTE points at the page-cache page; stores are visible to
  all mappings and to `read`. `msync` writes dirty pages back.
* `MAP_PRIVATE`: read-only mappings share the page; a write fault allocates
  a private copy (COW). `fork` uses the same COW path.
* `MAP_FIXED`: replace existing mappings; `MAP_FIXED_NOREPLACE` returns
  `EEXIST`.
* `MAP_POPULATE`: prefault up to a cap (64 MiB) to avoid unbounded latency;
  larger requests return `EINVAL` or are clamped with a documented policy.
* `mprotect` changes PTE permissions; `mremap` moves/grows a VMA.
* `msync(MS_SYNC)` writes back and waits; `MS_ASYNC` marks for writeback;
  `MS_INVALIDATE` drops clean pages.
* `madvise`: `MADV_WILLNEED`, `MADV_DONTNEED`, `MADV_SEQUENTIAL`,
  `MADV_RANDOM`, `MADV_FREE` later.

Demand paging is a separate phase 4b. The first page-cache implementation can
map file pages eagerly for small files and fall back to eager allocation for
large ones; that is not sufficient for a 181 MiB `libxul.so`, so demand
paging is required before claiming Firefox-class workloads. The design keeps
the VMA and page-cache structures ready for a page-fault handler:
`vmm::handle_page_fault(addr, error_code)` finds the VMA, asks the inode for
the page, installs the PTE, and returns.

#### 3.9.3 `memfd`

`memfd_create(name, flags)` creates an anonymous `ShmemInode`:

* `size = 0` initially; `ftruncate` grows/shrinks the page tree.
* Pages are page-cache pages with `PG_DIRTY`; no block device writeback.
* `MFD_CLOEXEC` sets `FD_CLOEXEC`; `MFD_ALLOW_SEALING` enables seals.
* Seals: `F_SEAL_SEAL`, `SHRINK`, `GROW`, `WRITE`, `FUTURE_WRITE`; a sealed
  memfd rejects the corresponding `ftruncate`/`write`/`mmap(PROT_WRITE)`.
* `mmap(MAP_SHARED)` shares the same pages; `SCM_RIGHTS` passes the memfd.
* `F_SEAL_WRITE` requires no existing writable shared mappings; otherwise
  `EBUSY` (or `ETXTBSY` for execute mappings, depending on the final
  semantics).

This replaces the current separate memfd page array and its `MAPREFS` table.
The page cache owns the page lifetime; mapping teardown only drops refs.

#### 3.9.4 `splice`, `sendfile`, direct I/O

* Pipe buffers hold `PageRef` objects `{page, offset, len}`. `splice` from a
  file to a pipe reads pages into the cache, appends refs; `splice` from a
  pipe to a file copies/appends pages and marks dirty. `SPLICE_F_MOVE` is a
  hint; full-page aligned buffers can move, partial buffers copy.
* `sendfile` walks the inode's page cache and hands pages to the output
  `f_op`. For a socket, the NIC's TX descriptor can point at the physical
  page if the driver supports scatter-gather; the e1000 does, but the current
  driver copies through a bounce buffer. The first implementation may copy;
  the API is designed for zero-copy later.
* `copy_file_range` is a filesystem operation when both files are on the
  same mount; otherwise it falls back to read/write or splice.
* `O_DIRECT` bypasses the page cache and requires alignment from
  `statx(STATX_DIOALIGN)`. The current ATA PIO path is not ready; v2 returns
  `EOPNOTSUPP` until the block layer supports multi-sector DMA and the
  filesystem can guarantee alignment. Do not fake direct I/O with buffered
  I/O; that breaks the cache-coherency contract.

### 3.10 Notifications

`epoll` is the unified readiness object. Every pollable `OpenFile` implements:

```c
struct ferrum_file_ops {
    ssize_t (*read)(...);
    ssize_t (*write)(...);
    int (*poll)(struct ferrum_open_file *, u32 events);
    int (*release)(...);
    ...
};
```

`poll` returns the current readiness mask and, if not ready, registers the
caller on the object's wait queue. `epoll` keeps an interest list keyed by
`(fd, OpenFile)` (Linux uses the same key), and a ready list. `epoll_ctl`
add/modify/del is O(1); `epoll_wait` is O(number of ready events), not
O(number of watched fds).

v2 `epoll_event`:

```c
struct ferrum_epoll_event {
    u32 events;   /* EPOLLIN/OUT/ERR/HUP/ET/ONESHOT/... */
    u32 data;     /* user data (fd, id) */
    u64 data2;    /* second user word; Linux packs data into 8 bytes */
};
```

Level-triggered is the default and the only mode in phase 3; edge-triggered
is added after the readiness paths are proven. `EPOLLONESHOT` and
`EPOLLEXCLUSIVE` are later. `epoll_wait` timeout is in nanoseconds; `-1`
blocks forever, `0` polls. A signal interruption returns `-EINTR`. The
`poll` syscall uses the Linux-compatible 8-byte
`struct pollfd { i32 fd; i16 events; i16 revents; }` and the `POLL*` values.

`eventfd` is an 8-byte counter with `EFD_SEMAPHORE`, `EFD_NONBLOCK`,
`EFD_CLOEXEC`; `read`/`write`/`poll`/`epoll` are supported. `timerfd` uses
`CLOCK_MONOTONIC`/`CLOCK_REALTIME`, relative or absolute (`TFD_TIMER_ABSTIME`),
and `TFD_TIMER_CANCEL_ON_SET` later. `signalfd` is deferred until A21 defines
deliverable signals; the v2 design reserves the fd type and rights.

The completion ring and epoll compose: `io_ring_register(REGISTER_EVENTFD)`
posts an eventfd notification on CQ progress; epoll watches that eventfd; a
single event loop can wait on both sockets and ring completions. This is the
"one poll object" requirement without forcing every operation through
`epoll_ctl`.

### 3.11 Security

#### Credentials and capabilities

```c
struct ferrum_cred {
    u32 refs;
    u32 uid, gid, euid, egid;
    u64 caps;          /* CAP_* bits */
    u8  no_new_privs;
};
```

* Native v2 processes start with the creator's credentials. The initial
  shell may hold `CAP_ALL`; a spawned program gets `caps` intersected with
  the `spawn_ex` flags. `SPAWN_NO_NEW_PRIVS` sets the sticky bit.
* There is no ambient root: `uid == 0` does not automatically bypass checks.
  Capabilities are explicit bits; `CAP_DAC_OVERRIDE` is the only bypass and
  it must be granted.
* Today `getuid` returns 0 in the Linux layer because there is no user
  database and no FerrumFS permissions. That is a compatibility stub, not a
  security model. v2 must not claim file permissions until FFS2 provides
  mode/uid/gid enforcement. The rights model is enforced independently and
  is useful even with uid 0.
* `setuid`/`setgid` are not implemented; `spawn_ex` can drop credentials but
  cannot raise them. `SPAWN_NO_NEW_PRIVS` prevents future setuid-like
  transitions.
* `CAP_KILL` allows signalling a process with a different uid;
  `CAP_SYS_PTRACE` allows `PROC_GETFD`; `CAP_SYS_ADMIN` is deliberately
  broad and should be avoided.

#### FD rights

```c
#define FD_R_READ       (1ull << 0)
#define FD_R_WRITE      (1ull << 1)
#define FD_R_SEEK       (1ull << 2)
#define FD_R_MMAP       (1ull << 3)
#define FD_R_STAT       (1ull << 4)
#define FD_R_IOCTL      (1ull << 5)
#define FD_R_FSYNC      (1ull << 6)
#define FD_R_DUP        (1ull << 7)
#define FD_R_PASS       (1ull << 8)   /* SCM_RIGHTS */
#define FD_R_POLL       (1ull << 9)
#define FD_R_PATH       (1ull << 10)  /* dirfd / O_PATH */
#define FD_R_TRUNCATE   (1ull << 11)
#define FD_R_OPEN       (1ull << 12)   /* openat beneath this dir */
#define FD_R_LOCK       (1ull << 13)
#define FD_R_WAIT       (1ull << 14)   /* process handle */
#define FD_R_SIGNAL     (1ull << 15)
#define FD_R_GETFD      (1ull << 16)
#define FD_R_SETPGID    (1ull << 17)
#define FD_R_STATS      (1ull << 18)
#define FD_R_EXEC       (1ull << 19)   /* O_PATH used as spawn_ex(exec_fd) */
#define FD_R_ALL        0x000fffffull
```

* An `open` with `rights == 0` gets the default for its flags: read/write
  for a regular file, `READ|WRITE|SEEK|MMAP|STAT|IOCTL|FSYNC|DUP|PASS|POLL|
  TRUNCATE|LOCK`; `O_PATH` gets `PATH|STAT|DUP|PASS|OPEN|EXEC`; a process
  handle gets
  `WAIT|SIGNAL|STATS|SETPGID|PASS|POLL` for a child and a subset for
  `proc_open`. `GETFD` is never granted implicitly; it requires an explicit
  `PROC_OPEN_GETFD` request and the ptrace-like check described above.
* `F_SET_RIGHTS` can only clear bits: `new = old & arg`. `F_GET_RIGHTS`
  returns the mask. There is no way to add a right, even as owner; reopen or
  duplicate before dropping.
* `dup`/`fork` copy the entry rights. `SCM_RIGHTS` in native v2 carries an
  optional rights array (`SCM_FERRUM_RIGHTS`) and the receiver intersects;
  Linux `SCM_RIGHTS` sends the full mask (the Linux layer cannot express
  attenuation).
* `O_PATH` fds can be used as `dirfd` only for `FD_R_OPEN` operations; the
  kernel checks the right, not just the file type.

#### Path resolution handles

* `O_PATH` pins a `(mount,dentry)` and gives a stable `dirfd`; it is the
  native path handle.
* `openat2` with `RESOLVE_BENEATH|IN_ROOT` allows a service to accept an
  untrusted relative path without escaping its directory.
* `RESOLVE_NO_SYMLINKS|NO_MAGICLINKS|NO_XDEV` are enforced during the walk.
* `AT_EMPTY_PATH` operates on the fd itself; `fstat`, `fchmod`, `fchown`,
  `linkat`, and `readlinkat` can use it.
* There are no `/proc/self/fd` magic links until a procfs implementation is
  safe; `O_PATH` plus `openat2` is the supported way to pass a path.
* `exec_fd` in `spawn_ex` allows executing an `O_PATH` file without a
  pathname, avoiding a TOCTOU race.

#### Close-on-exec

* Native v2: every new fd is `FD_CLOEXEC` unless `O_INHERIT` or `F_SETFD`
  clears it. `spawn_ex` applies `fd_map` and `SPAWN_CLOEXEC_DEFAULT`; the
  child never sees a descriptor the parent did not explicitly map.
* Linux ABI: default-inherit, `O_CLOEXEC`/`pipe2`/`dup3`/`accept4` set the
  flag, `execve` scans the `cloexec` bitmap. This is required for `dash`,
  `BusyBox`, and glibc.
* `close_range(CLOSE_RANGE_CLOEXEC)` marks a range without closing; useful
  before a seccomp-like restriction or an exec.
* `fork` copies the flag; `CLONE_FILES` shares the table and therefore the
  flags; `exec` unshares before applying them.

#### Resource limits and DoS

* `RLIMIT_NOFILE`: soft 1024 / hard 1,048,576; per-process. `FD_TABLE_MAX`
  and system-wide `nr_open` cap allocations.
* `RLIMIT_NPROC`: max tasks per uid; `MAX_TASKS=128` is a hard kernel limit
  today and must be raised or made dynamic before process-heavy workloads.
* `RLIMIT_MEMLOCK`: registered ring buffers and pinned pages.
* `RLIMIT_FSIZE`: max file size; `RLIMIT_AS`: address-space cap.
* `SCM_RIGHTS` in-flight fds are charged against `RLIMIT_NOFILE` to prevent
  a sender from pinning unlimited descriptions.
* `io_ring` registered files/buffers are per-ring and per-user accounted;
  a process cannot pin unbounded memory through many rings.
* `memfd` size is capped by `RLIMIT_FSIZE`/memory; seals prevent shrink and
  write attacks.
* User copy validation: every pointer is checked against the task's PML4
  before use; async ops pin pages and revalidate on completion; no TOCTOU
  between validation and use.

---

## 4. Performance model

### 4.1 What is actually measured today

All FerrumOS numbers below are from QEMU **TCG**, no KVM, on the shared host
described in `docs/ABI_PERFORMANCE.md`. Absolute cycles drift with host load;
quote per-pair ratios, not raw cycles across sessions. The kernel-calibrated
TSC is ~2.5 GHz in those runs.

| workload (TCG) | native `int 0x80` cyc/op | Linux `syscall` cyc/op | Linux/native | note |
|---|---:|---:|---:|---|
| `getpid` | 3,457.6 | 652.2 | 0.189 | 100k calls; entry-dominated |
| `open+close /tmp` | 21,912.6 | 5,834.0 | 0.266 | 2k calls |
| `read 1 B /tmp` | 8,938.2 | 1,712.5 | 0.192 | 4k calls |
| `write 64 B /tmp` | 39,028.7 | 4,213.5 | 0.108 | **not matched**: native uses `SYS_WRITE_FILE` |
| `mmap 4 KiB` | 36,837.9 | 32,569.2 | 0.884 | 2k calls, eager pages |
| `mmap 32 MiB` | 290,061,426 | 252,475,280 | 0.870 | one call, eager pages |
| `touch 32 MiB` | 961.3 | 940.2 | 0.978 | per page |
| `open+close /disk` | 6,656,808.8 | 6,314,641.3 | 0.949 | ATA-bound |
| `read 64 B /disk` | 4,846,931.3 | 4,334,436.2 | 0.894 | ATA-bound |
| `sched_yield` (1 task) | 2,554.9 | 845.8 | 0.331 | 10k calls |

These are from `docs/ABI_PERFORMANCE.md`; the full table has the per-run
ranges. The important result is not "Linux is faster". It is that **the
native entry path and the native path/fd implementations dominate**; the
Linux numbers are a useful control because they use the same kernel, same
disk, and same QEMU.

The older KVM measurements in `docs/PERFORMANCE.md` give a different scale:
native `getpid` ~298 cycles/call (13.3 M/s), context switch ~78 ns
(~12.7 M/s), allocator ~10 ns/op, 4 MiB copy median ~11,479 MiB/s
(~11.2 GiB/s), 4 MiB fill ~21,557 MiB/s (~21.0 GiB/s). Under TCG the same
copy benchmark is ~596 MiB/s, so do not mix
the two environments.

For external reference, lmbench on a 4.95 GHz Linux 6.14 host reports
~0.13 µs for a null syscall, ~0.21 µs for `read`/`write`, ~0.32 µs for
`fstat`, ~1.9-2.1 µs for `open+close`, and ~549 µs for `fork+execve`
([lmbench results][lmbench]). Those are order-of-magnitude anchors, not a
comparison to FerrumOS.

### 4.2 Cost decomposition

For any syscall:

```
T_syscall = E + D + L + C(n) + B + X
```

* `E`: entry/exit. Trap gate, register save/restore, CR3 switch, GS/TSS,
  scheduler `preempt_point`. Current native `getpid` measures **E+D+X** at
  ~3,458 TCG cycles; Linux `syscall` measures ~652 on the same kernel. A17's
  fast native entry is the only way to close this gap. v2 cannot fix `E`
  with API design.
* `D`: dispatch. The current `match nr` chain is fine for 39 numbers; at
  120 numbers it should be a bounds-checked table of function pointers or a
  jump table. Target ~10-30 cycles.
* `L`: lookup. Current `Task.fds[fd]` is one load; v2's inline-first table
  is one load for fd < 64 and two for higher fds, plus a rights check and an
  `OpenFile` refcount. This is **not** where v2 wins; Linux `fdget` is
  already a bounds check plus an array load. Target 10-20 cycles hot.
* `C(n)`: copy. Measured KVM copy bandwidth is ~11.2 GiB/s (11,479 MiB/s);
  at 4 GHz that is ~3.0 bytes/cycle, so a 4 KiB copy costs ~1,360 cycles plus
  fixed overhead.
  Under TCG it is ~596 MiB/s, so a 4 KiB copy is ~6.9 µs. The current native
  read copies through a 512-byte stack buffer in a loop; v2 copies directly
  into user pages with one validation and one `memcpy`, or maps the page
  cache page and copies zero times with `mmap`.
* `B`: blocking I/O. Current ATA PIO with a flush per write is the dominant
  cost for `/disk`: 1.5-17 ms per operation under TCG. No syscall API can
  hide that; a page cache and a proper block layer can.
* `X`: exit work. `preempt_point`, signal checks, accounting. Keep it out of
  the hot path.

### 4.3 Where v2 can and cannot win

**Can win:**

* **Path/open setup**: a dentry cache plus `openat2` with `RESOLVE_CACHED`
  avoids repeated sibling-list scans and `diskfs::lookup` calls. The current
  VFS has a 1024-node flat table and a linked sibling list; a hash dcache is
  a clear algorithmic win for repeated opens.
* **FD setup**: `spawn_ex` atomically installs argv/env/cwd/fd_map, instead
  of `spawn` + `dup2` + `chdir` + `fcntl` sequences. This reduces syscalls
  and races, not necessarily the per-syscall cost.
* **Batched I/O**: a ring amortizes entry/exit over 64 operations and
  registered files/buffers remove repeated fd lookup/pinning. This is a
  genuine syscall-count win, but only for workloads that batch.
* **Page cache**: repeated reads/writes of the same file avoid ATA PIO
  entirely. Cold I/O remains disk-bound.
* **Single-BSP simplicity**: no cross-CPU IPIs, no per-CPU caches to
  reconcile, no RCU grace periods. A single-thread hot path may be smaller
  than Linux's, but Linux's hot path is extremely well tuned; do not assume
  a win without measurement.
* **Rights/CLOEXEC**: fewer checks on spawn because the fd_map is explicit,
  and no `/proc` walk to close fds. Security win more than a speed win.

**Cannot win without breaking semantics:**

* `fork` must copy page tables or establish COW; `spawn_ex` avoids it only
  because it is a different operation. A POSIX `fork` cannot be made
  zero-cost.
* `dup`/`fork` must share `f_pos`; the refcount and lock are required.
* `close` must be visible to other threads sharing the table; synchronization
  is required.
* `waitpid(pid)` must keep zombies and a pid table; a handle-only design
  cannot replace the Linux ABI.
* `epoll` level-trigger must report current readiness; it cannot skip a
  wakeup just because the event was reported before.
* `read`/`write` must copy user buffers unless the caller uses `mmap` or
  `splice`; there is no general zero-copy syscall for arbitrary buffers.
* `fsync` must wait for stable storage; the API cannot make the disk faster.
* `SCM_RIGHTS` must install descriptors in the receiver's table and honor
  `RLIMIT_NOFILE`; it is not a zero-copy operation on the table.
* Signals and `signalfd` must preserve asynchronous delivery, masks, and
  `SA_RESTART`; a completion ring does not replace them.
* `stat` must fill POSIX fields; caching helps but does not eliminate the
  copy.

### 4.4 Target metrics (targets, not measurements)

The following are engineering targets for the phases in section 7. Each
must be replaced by a measured number before it is quoted outside this
document. Cycle targets are host-cycle estimates for a KVM-class run where
the baseline is a KVM cycle; the `getpid`/`open`/`read`/`write` rows inherit
the TCG baseline because that is how they were measured here. Under TCG, use
ns/op and relative ratios; absolute "cycles" are emulator artifacts.

| metric | current measured | v2 target | why / how measured |
|---|---:|---:|---|
| native `getpid` (TCG cycles) | 3,458 | 1,000-1,500 | A17 fast entry + table dispatch; `tests/perf` getpid loop |
| native `open+close /tmp` (TCG) | 21,913 | 6,000-9,000 | dentry cache, no path alloc; Linux control 5,834 |
| native `read 1 B /tmp` (TCG) | 8,938 | 2,000-3,500 | direct fd lookup + one copy; Linux 1,713 |
| native `write 64 B /tmp` fd (TCG) | 39,029 (path-based) | 3,500-6,000 | page-cache write, no path; Linux 4,214; not apples-to-apples |
| `dup+close` (TCG) | not measured | <500 | refcount + bitmap; measure first |
| `close_range(3,1023)` (TCG) | not measured | <2,000 | word-wise bitmap clear |
| `eventfd` write+read (TCG) | not measured | <1,500 | one object, no pipe |
| `epoll_wait` 1 ready of 1000 (TCG) | not measured | <5,000 | O(ready), not O(n) |
| 4 KiB warm read throughput (KVM, single BSP) | copy bench 11.2 GiB/s KVM | >1.5 GiB/s | page cache + one copy; `read` loop; TCG is lower |
| 4 KiB random IOPS, NVMe warm (KVM-class) | ATA PIO is ms-scale | 50k (FFS2 target) | requires DMA/queued block layer and larger transfers; aspirational |
| `spawn_ex` + `wait` small static ELF | not measured | 2x current `spawn` | measure current first; no promise |
| context switch | 78 ns KVM | no regression | dynamic table must stay out of switch path |
| fd allocation | linear scan | <100 cycles hot | 1M `open`/`close` loop |
| fd table memory for 1024 fds | n/a (current 192 B for 16 slots) | <32 KiB per process | 64 inline + 15 chunks x 1.5 KiB + table |

Why these are plausible, not guaranteed:

* The `getpid` target assumes A17 actually reduces entry cost; if it does
  not, 2,000-3,000 is more realistic.
* The open/read targets also assume A17's fast entry. With the current
  `int 0x80` entry, the floor for any syscall is already ~3,458 TCG cycles,
  so a 2,000-3,500 target is not reachable without it. They additionally
  assume a warm dentry cache and a heap-backed `/tmp` file; a cold `/disk`
  open remains ATA-bound and will not hit them.
* The write target compares a native fd write to the current path-based
  `SYS_WRITE_FILE`; it is not the same workload as Linux `write(2)`. A fair
  comparison must use the same file, offset, and cache state, and it also
  needs the A17 entry work for the low end of the range.
* The IOPS target is from the FFS2 design document and is not achievable
  with the current 8-sector PIO + flush-per-write block layer. It is a
  target for phase 4, not a claim about today.

### 4.5 How to measure with `tests/perf/run_bench.py`

The existing harness boots one QEMU/TCG guest per run, executes a native
binary (`/bin/abibench`) and a static Linux binary
(`/disk/bin/abi-bench-linux`), parses `NATIVE`/`LINUX` lines, and writes
`summary.json`/`summary.md` under `tests/perf/results/<tag>/`
(`tests/perf/run_bench.py`). It already handles TSC calibration, disk
injection, serial console, and interleaved A/B runs.

Extend it as follows:

1. **Add a v2 native benchmark** (`tests/perf/v2_abi_bench.rs` or C with
   raw `int 0x80`) that emits `V2 <name> n=... total=... cpo100=...` lines
   in the same format. Update the regex in `run_bench.py` from
   `(NATIVE|LINUX)` to `(NATIVE|LINUX|V2)`.
2. **Keep each timed loop free of console I/O and allocation.** Seed files
   before the loop; use `rdtsc` with `lfence` as the existing C benchmark
   does; print one summary line after the loop.
3. **Add rows**:
   * `v2_getpid` (100k): entry/dispatch.
   * `v2_open_close_tmp` (2k): dentry cache + fd alloc.
   * `v2_open_close_disk` (100): ATA-bound control.
   * `v2_read1_tmp` (4k), `v2_read4k_tmp` (4k): copy/page cache.
   * `v2_write64_tmp` (10k): page-cache write.
   * `v2_dup_close` (100k): refcount.
   * `v2_fcntl_getfd` (100k): fd lookup only.
   * `v2_close_range` (10k): bitmap clear.
   * `v2_pipe_write_read` (10k): pipe page refs.
   * `v2_eventfd` (10k): event object.
   * `v2_epoll_wait_1000` (1k): ready-list scaling.
   * `v2_ring_batch64` (1k batches of 64): ring vs 64 syscalls.
   * `v2_mmap_shared_touch` (one 32 MiB map, per-page touch).
   * `v2_memfd` (1k): create/ftruncate/mmap/close.
   * `v2_spawn_wait` (100): process creation + wait.
   * `v2_scm_rights` (1k): fd passing over a Unix socket, once A22 lands.
4. **Interleave A/B kernels**: build two kernels, boot them 1:1, run the
   same binary and files, and compare per-pair ratios with
   `tests/perf/compare.py`. The existing harness already does 10 paired
   boots; keep that. Absolute cycles drift by up to ~2x between host-load
   sessions, so never compare across sessions.
5. **Warm vs cold**: `/tmp` is heap-backed and warm after the first read;
   `/disk` is ATA-bound. For cold measurements, reboot between runs or use
   distinct files; FerrumOS has no drop-caches. Label warm/cold explicitly.
6. **Measure the right layer**: `getpid` for entry, `fcntl(F_GETFD)` for fd
   lookup, `openat2` with `RESOLVE_CACHED` for dcache, `read 4K` for copy,
   `mmap` touch for page cache, `ring 64` for batching, `spawn_ex` for
   process setup. Do not use one number to claim all of them.
7. **Keep the kernel microbench**: `bench` in `kernel/src/bench.rs` gives
   allocator/context-switch/memory baselines; run it before and after each
   phase. `tests/perf/run_bench.py` is for syscall-level work; `bench` is for
   kernel primitives.

Suggested commands:

```sh
export PATH=$HOME/.cargo/bin:$PATH
make -j4
python3 tests/perf/run_bench.py --runs 10 --tag v2-baseline
python3 tests/perf/run_bench.py --runs 10 --tag v2-fdtable
python3 tests/perf/compare.py tests/perf/results/v2-baseline \
                              tests/perf/results/v2-fdtable --label fdtable
```

### 4.6 What not to claim

* Do not say "faster than Linux". The only matched, measured comparison in
  this tree is native `int 0x80` vs Linux `syscall` on the same QEMU TCG
  kernel, and the native entry is currently **slower** by ~5x for `getpid`.
* Do not compare TCG cycles to KVM cycles or to host lmbench numbers.
* Do not quote `mmap 32 MiB` or disk rows as API wins; they are dominated by
  eager page allocation and ATA PIO.
* Do not quote the IOPS target until the block layer can issue multi-sector
  DMA and avoid a flush per write.
* Do not call a target a measurement. Every target in 4.4 is labelled.

---

## 5. Linux compatibility layer

The Linux ABI keeps its own syscall numbers, structs, and quirks. It becomes
a translation layer over the same `FdTable`, `OpenFile`, `Process`, page
cache, and ring objects. The goal is **correctness for glibc/dash/BusyBox and
the in-tree browser**, not a second implementation.

### 5.1 Descriptor mapping

| Linux object | v2 object | Notes |
|---|---|---|
| `struct files_struct` | `FdTable` | one per process; `CLONE_FILES` shares |
| `struct file` | `OpenFile` | shared by dup/fork/SCM_RIGHTS |
| fd number | `FdEntry` index | same integer, same lowest-free rule |
| `FD_CLOEXEC` | `FdEntry.flags` | per entry, not per description |
| `struct file.f_pos` | `OpenFile.pos` | shared; `pread`/`pwrite` bypass |
| `O_NONBLOCK`/`O_APPEND` | `OpenFile.flags` | status flags on description |
| `O_PATH` | `OpenFile` with `FMODE_PATH` | read/write return `EBADF` |
| `struct inode`/`dentry` | `Inode`/`Dentry` | page cache attached |
| pid | `Process.pid` | compatibility field |
| pidfd | process-handle fd | `proc_open`/`spawn_ex` |

`fork` copies the table and bumps `OpenFile` references. `CLONE_FILES`
shares the table. `execve` unshares and closes `CLOEXEC` entries. `dup2`
closes the target and installs the source description. `fcntl(F_DUPFD)`
allocates the lowest free fd `>= arg`; `F_DUPFD_CLOEXEC` sets the flag.
`close_range` maps directly. The original `dash`/BusyBox case,
`fcntl(F_DUPFD, 10)`, now simply returns 10 (or the lowest free fd above
10), because the table is no longer capped at 16; it is not a special case.

### 5.2 Path and stat mapping

* `open`/`openat` -> `openat2` with a transient `open_how` (`resolve=0`,
  `rights=0`), POSIX default-inherit (`FD_CLOEXEC` only if `O_CLOEXEC`).
* `openat2` -> v2 `openat2` with the same `open_how` fields; the Linux layer
  copies the user struct and ignores the native `rights` field (zero).
* `stat`/`lstat`/`fstat`/`newfstatat` -> `statx` with the appropriate flags,
  then fill the 144-byte `struct stat` from `statx`. `fstat` uses
  `AT_EMPTY_PATH`.
* `access`/`faccessat` -> `statx` + mode check; if FFS2 permissions are not
  enforced yet, return success for the current stub.
* `readlink`/`readlinkat` -> dentry symlink data; `ENOENT` if no procfs.
* `getcwd`/`chdir`/`fchdir` -> `Process.cwd` path; `getcwd` reconstructs the
  string from the dentry chain (with a bound and `ERANGE`).
* `umask` -> `Process.umask`; applied on `O_CREAT`.

### 5.3 Process mapping

* `fork`/`vfork`/`clone` with `CLONE_VM`/`CLONE_FILES`/`CLONE_THREAD`:
  A21's work. `fork` copies the address space and the fd table; `CLONE_FILES`
  shares the table; `CLONE_THREAD` shares the address space and table.
  There is no way to map this to `spawn_ex` without breaking POSIX.
* `execve`/`execveat`: A21's work. It replaces the current image, closes
  `CLOEXEC` entries, resets signal handlers, and keeps the pid/tgid.
  `spawn_ex` is not an exec substitute.
* `wait4`/`waitid`: use the pid table to find the `Process`, then the same
  wait queue/status as `wait_handle`. `waitid(P_PIDFD)` uses the handle's
  `Process`. `WNOWAIT` maps to `WAIT_KEEP`.
* `kill`/`tgkill`/`tkill`: use the pid table to find the `Process`, then
  `proc_kill` (or `pgrp_kill` for a negative pid); permission checks use the
  process credential rules, not a target handle right.
* `setpgid`/`getpgid`/`setsid`/`getsid`: `proc_ctl` commands; `tcsetpgrp`
  maps to `tty_ctl`.
* `pidfd_open`/`pidfd_send_signal`/`pidfd_getfd`: `proc_open`/`proc_kill`/
  `proc_getfd`; the Linux layer sets `FD_CLOEXEC` on the returned handle, as
  Linux does.
* `clone3`: map `clone_args` to the internal fork/thread machinery; support
  the flags the kernel actually implements and return `EINVAL` for the rest.
  `CLONE_PIDFD` returns a handle; `CLONE_CLEAR_SIGHAND` clears handlers;
  `set_tid`/cgroup are `EINVAL`/`ENOSYS`.

### 5.4 Notification and I/O mapping

* `pipe`/`pipe2` -> v2 `pipe2`; `pipe2` sets `CLOEXEC`/`NONBLOCK`.
* `dup`/`dup2`/`dup3` -> v2 `dup`/`dup3`; `dup2` is `dup3` with flags 0.
* `fcntl` -> v2 `fcntl`: `F_DUPFD`, `F_DUPFD_CLOEXEC`, `F_GETFD`, `F_SETFD`,
  `F_GETFL`, `F_SETFL`, `F_GETOWN`, `F_SETOWN`, `F_GETPIPE_SZ`,
  `F_SETPIPE_SZ`, `F_ADD_SEALS`, `F_GET_SEALS`.
* `eventfd`/`eventfd2` -> v2 `eventfd2`; `timerfd_create`/`settime`/
  `gettime` -> v2 timerfd; `epoll_create1`/`ctl`/`wait` -> v2 epoll.
  `epoll_event.data` is 8 bytes in Linux (packed `u32 events; u64 data`);
  the v2 16-byte struct is converted in the syscall wrapper.
* `signalfd4` -> v2 `signalfd4` once A21 defines signal delivery; until then
  return `ENOSYS`.
* `memfd_create` -> v2 `memfd_create`; `ftruncate`/`mmap`/`fcntl` seals use
  the page cache.
* `splice`/`sendfile`/`copy_file_range` -> v2; Linux offset pointers and
  flags are translated.
* `io_uring_setup`/`enter`/`register` -> v2 ring. The Linux layer can expose
  the v2 ring layout directly if the offsets match, or translate to the
  io_uring ABI for liburing. Start with a subset: read/write/readv/writev/
  fsync/close/openat/statx/poll/timeout/cancel. Return `ENOSYS` for
  unsupported opcodes; liburing fallback paths handle that.
* `poll`/`ppoll` -> v2 `poll` or an internal epoll; `select` can be emulated
  with `poll` if needed. The current minimal `poll` for glibc startup must
  keep working.

### 5.5 `SCM_RIGHTS` and Unix sockets

Once A22's Unix sockets land:

* Linux `SCM_RIGHTS` -> v2 fd transfer with the full rights mask. The
  receiver gets a new `FdEntry` pointing at the same `OpenFile`.
* `MSG_CMSG_CLOEXEC` sets `FD_CLOEXEC` on each received fd atomically.
* If the control buffer is too small, close the excess and set `MSG_CTRUNC`,
  matching `unix(7)`.
* If installing would exceed `RLIMIT_NOFILE`, close the excess.
* In-flight fds are charged against `RLIMIT_NOFILE` per user.
* Native `SCM_FERRUM_RIGHTS` is not understood by Linux programs; the Linux
  layer ignores it and sends full rights.

### 5.6 What cannot be made faster without breaking POSIX

| POSIX requirement | Why it costs | Can v2 hide it? |
|---|---|---|
| `fork` returns twice, child has a copy-on-write address space | page-table copy/COW | no; `spawn_ex` is a different API |
| `dup` shares file offset/status flags | refcount + shared `pos` | no; required |
| `close` in one thread affects all threads | table lock/visibility | no; required |
| `waitpid(pid)` zombies and pid reuse rules | pid table + zombie state | no; Linux ABI requires it |
| `epoll` level-trigger reports current readiness | readiness check per event | no; can only make it O(ready) |
| `read`/`write` copy arbitrary user buffers | user/kernel copy | no; `mmap`/`splice` are the escape hatches |
| `fsync` waits for stable storage | device flush | no; hardware |
| `SCM_RIGHTS` installs fds in receiver | table allocation + limits | no; required |
| signals interrupt/restart syscalls | asynchronous delivery | no; required for POSIX |
| `stat` fills POSIX fields | 144/256-byte copy | cache only |

This is the honest boundary: v2 can reduce the **number** of operations and
the **amount of copying**, but it cannot remove the semantic work POSIX
requires.

**Firefox is still not a target.** The v2 work removes several measured
blockers (the 16-fd cap, missing `epoll`/`eventfd`/`memfd`, no shared
mappings), but the current Linux layer still lacks `execve`/`fork`/`wait4`,
real signals, Unix/inet sockets, `clone3`, demand paging for a 181 MiB
`libxul.so`, and the GTK/D-Bus/NSS/sandbox stack. The evidence is in
`compat/docs/FIREFOX_FEASIBILITY.md`; do not turn "more fds and epoll" into a
Firefox claim.

---

## 6. Compact comparison table

`Cost/benefit` is qualitative; `Compat` says whether the Linux ABI can map
directly (`direct`), needs a shim (`shim`), or cannot be provided without
additional kernel work (`blocked`).

| Linux syscall / API | FerrumOS v2 | Cost / benefit | Compat |
|---|---|---|---|
| `openat` (257), `openat2` (437), `struct open_how`, `RESOLVE_*` | `openat2` (80), same `open_how` + `rights` | +64-byte struct, +resolve checks; safer path handling, `RESOLVE_CACHED` fast path | direct + POSIX default-inherit shim |
| `stat`/`lstat`/`fstat`/`newfstatat` (4/6/5/262), `statx` (332) | `statx` (85), exact 256-byte layout | +256-byte copy; one syscall for all stat variants, `AT_EMPTY_PATH` | direct |
| `close` (3), `close_range` (436) | `close` (9), `close_range` (81) | bitmap word clears; bulk close/CLOEXEC; edge cases | direct |
| `dup` (32), `dup2` (33), `dup3` (292), `fcntl(F_DUPFD)` (72) | `dup` (82), `dup3` (83), `fcntl` (84) | refcount + lowest-free; shared offset/status flags | direct |
| `fcntl` (72) flags | `fcntl` (84) + `F_GET/SET_RIGHTS` | one command table; rights are a native extension | shim |
| `pipe` (22), `pipe2` (293) | `pipe` (25), `pipe2` (116) | page-ref pipe, CLOEXEC/NONBLOCK; no byte copies for splice | direct |
| `eventfd`/`eventfd2` (284/290) | `eventfd2` (103) | one 8-byte counter object; cheaper than a pipe | direct |
| `timerfd_create/settime/gettime` (283/286/287) | 104/105/106 | timer object + wait queue; epoll-friendly | direct |
| `epoll_create1/ctl/wait` (291/233/232) | 107/108/109 | O(1) ctl, O(ready) wait; LT first, ET later | direct (event layout shim) |
| `signalfd4` (289) | 110 | signals as fd; cannot replace handlers; needs A21 | blocked |
| `memfd_create` (319), `F_ADD_SEALS` | 99 + `fcntl` seals | shmem inode in page cache; seals; shared mappings | direct |
| `splice` (275), `sendfile` (40), `copy_file_range` (326) | 100/101/102 | page refs, no user copy; pipe/offset/alignment rules | direct |
| `pidfd_open` (434), `pidfd_send_signal` (424), `pidfd_getfd` (438) | `proc_open` (68), `proc_kill` (66), `proc_getfd` (69) | handle fd with rights; no pid reuse; one fd per process | shim |
| `wait4` (61), `waitid` (247) | `wait_handle` (65) | handle/pid table; timeout/poll; zombie until reaped | shim |
| `kill` (62), `tgkill` (234) | `proc_kill` (66), `pgrp_kill` (70) | pid->handle lookup + credential check; group kill; signals need A21 | shim |
| `clone` (56), `clone3` (435) | `spawn_ex` (64) native; Linux clone3 stays | native avoids fork copy; Linux needs fork/COW | blocked for arbitrary clone3 |
| `io_uring_setup/enter/register` (425/426/427) | `io_ring_setup/enter/register` (112/113/114) | batching + shared pages + registered files; smaller opcode set, no SQPOLL | shim (subset) |
| `SCM_RIGHTS` (`sendmsg`/`recvmsg`) | fd transfer + `SCM_FERRUM_RIGHTS` | shared `OpenFile`; rights attenuation native, full rights Linux | shim |
| `O_PATH` | `openat2(O_PATH)` | path handle; no read/write; dirfd/exec_fd | direct |
| `O_CLOEXEC` | native default CLOEXEC; `O_INHERIT` | race-free; Linux layer keeps POSIX default | direct |
| `RLIMIT_NOFILE` (`getrlimit` 97, `prlimit64` 302) | `prlimit` (115), `RLIMIT_NOFILE=7` | soft 1024 / hard 1M; lazy chunked table | direct |
| `SCM_MAX_FD` 253 | native limit 253 per message | same limit; rights array adds metadata | direct |
| `inotify`/`fanotify` | not planned | high complexity; polling is enough for current apps | blocked |
| `seccomp`/namespaces/cgroups | not planned | no ambient root + rights instead; not a container OS | blocked |

The table is deliberately not a promise that every Linux facility will be
implemented. It says which v2 object would back it if it is implemented, and
which ones cannot be made transparent.

---

## 7. Phased plan

The order is chosen to unblock correctness first, then process setup, then
batching, then the expensive memory/FS work, then the Linux shim. Each phase
must keep `make test`, `make test-fs`, `make test-net`, `make test-linux`,
`make test-threads`, and `make test-browser` green as applicable, and must
record a `tests/perf` baseline before/after.

### Phase 0 - Freeze and instrument (1 week)

* Write this document; freeze v1 numbers 0-38; add a `SYS_ABI_VERSION` or
  `uname` field for v2 capability discovery. Do not change syscall semantics.
* Add kernel counters (syscalls by number, fd table expansions, page-cache
  hits/misses, ring submissions/completions) behind `SYS_INFO` or a debug
  command. Counters are cheap and make later measurements explainable.
* Run the current `make test`/`test-fs`/`test-net`/`test-linux`/
  `test-threads`/`test-browser` and save the results as the baseline.
* Measure the current `spawn`, `open`, `read`, `write`, `dup` via
  `SYS_WRITE_FILE`/`fcntl`, and fd exhaustion behavior. The v2 targets in
  section 4.4 need a real "before" number.

### Phase 1 - Dynamic fd table (highest priority, 2-3 weeks)

Deliverables:

* New `kernel/src/fd.rs`: `FdTable`, `FdEntry`, `OpenFile`, rights, CLOEXEC,
  `fd_get/install/close/dup/dup2/close_range/copy/unshare`.
* `Task.fds: [Fd; 16]` replaced by `Task.fd_table: *mut FdTable` (8 bytes).
  Remove `sched::Fd` and the `MAX_FDS` constant. `Task` shrinks to ~728
  bytes; `TASKS` saves ~23 KiB.
* Replace the direct `.fds[...]` accesses (57 lines / 62 occurrences across
  `syscall.rs`, `linux.rs`, and `sched.rs`) with the fd API. Delete the
  `3..8`/`3..16` checks. Fix `close_task_fds` to walk the table, not 0..8.
* `RLIMIT_NOFILE` soft 1024 / hard 1M; `prlimit` (115); `F_DUPFD` above 15
  works; `F_DUPFD_CLOEXEC`; `FD_CLOEXEC`; `close_range`.
* `pipe`/`socket`/`eventfd`/`memfd` become `OpenFile` types with refcounts,
  not `Fd` enum kinds. `close` drops the description once.
* Threads: `CLONE_FILES` shares the table; a leader `exit` does **not** close
  the table while siblings hold a ref; `exec` unshares.
* Tests: open 100 fds; `dup` shares offset; `dup2` replaces; `close_range`
  closes; `CLOEXEC` flag survives `dup`; fork/thread sharing; 1024-limit
  `EMFILE`; high-fd `F_DUPFD 1000`; no leaks at task exit.

Dependencies: none. This phase should land before A21/A22 add more fd uses.
A21's fd-copy helper should call `fd_table_copy()`, not clone an array.

### Phase 2 - Process handles and `spawn_ex` (2-3 weeks)

Deliverables:

* `Process` object (`pid`, `tgid`, `pgid`, `sid`, `ctty`, `parent`, `state`,
  `exit_code`, `waitq`, `cred`, `fd_table`, `mm`).
* `ProcHandle` as an `OpenFile` type; `spawn_ex` (64), `wait_handle` (65),
  `proc_kill` (66), `proc_ctl` (67), `proc_open` (68), `proc_getfd` (69),
  `pgrp_kill` (70), `tty_ctl` (71).
* `ferrum_spawn_args`/`ferrum_fd_map`; argv/env/cwd; `exec_fd`;
  `SPAWN_NEW_PGRP`/`NEW_SESSION`/`CTTY`/`SUSPEND`/`CLOEXEC_DEFAULT`.
* `wait_handle` with timeout and poll; process handle rights; auto-reap when
  the last handle closes and the process has exited; Linux layer keeps
  zombies.
* Group/session storage and `SIGKILL` group kill. Full `SIGTSTP`/`SIGCONT`
  job control waits for A21/A22; the API is in place.
* Shell migration: `spawn` wrapper -> `spawn_ex` with fd_map for 0/1/2;
  `wait` -> `wait_handle`; pipeline setup uses `pipe2` + `dup3` + spawn map.
* Tests: argv/env/cwd; 3-fd pipeline; fd_map replace/close/rights; wait
  timeout; kill group; handle transfer over `SCM_RIGHTS` once A22 lands; no
  zombie leak; parent exit while child runs.

Dependencies: Phase 1; A21 fork/exec/signals for Linux process semantics;
A22 for PTY/SCM_RIGHTS tests.

### Phase 3 - Completion rings (3-4 weeks)

Deliverables:

* `io_ring_setup` (112), `enter` (113), `register` (114); auto-mapped SQ/CQ/
  SQE pages; 64-byte SQE, 16-byte CQE; `FIO_FEAT_NODROP` overflow list.
* Opcodes 0-9, 15-16 first: NOP, READ, WRITE, READV, WRITEV, FSYNC, CLOSE,
  OPENAT, STATX, POLL_ADD, TIMEOUT, CANCEL. `ACCEPT`/`RECV`/`SEND` after
  A22; `SPLICE`/`SENDFILE` after phase 4.
* Registered files/buffers, eventfd completion, restrictions; multishot
  `POLL_ADD` first, then `ACCEPT`/`RECV`.
* Async execution: a per-ring kernel worker or scheduler-deferred work for
  operations that can block; polled sockets complete from the poll hook;
  block I/O completes from the block layer. No SQPOLL.
* Cancellation, linked requests, timeouts, CQ overflow; tests for ordering,
  `MULTISHOT`, `LINK`, `CANCEL`, timeout, `EBUSY`, teardown with in-flight
  requests.
* Native userland helper library; one benchmark that compares 64 individual
  `read` calls to one ring batch of 64.

Dependencies: Phase 1 (fd/OpenFile); A17 fast syscall for `enter`; A22 for
socket opcodes; phase 4 for file zero-copy. The ring can ship with synchronous
file opcodes first; it is still useful for batching and for socket readiness.

### Phase 4 - Page cache, `mmap`, zero-copy (4-8 weeks)

Deliverables:

* `Page`, `Inode.pages`, global cache (64 MiB default), LRU/clock, dirty and
  writeback lists, readahead, `msync`/`fsync`.
* `mmap2` file-backed `MAP_SHARED`/`MAP_PRIVATE`, COW, `mprotect`, `munmap`,
  `madvise`; demand paging for large files (phase 4b) before any Firefox
  claim.
* `memfd` as shmem inode; seals; shared mappings; remove the separate memfd
  page array.
* `splice`/`sendfile`/`copy_file_range` on page refs; pipe buffers hold
  `PageRef`; e1000 TX zero-copy later.
* `O_DIRECT` only after the block layer supports multi-sector DMA and
  alignment; `statx(STATX_DIOALIGN)`.
* Writeback to FFS2: dirty page -> block layer -> disk; `fsync` waits;
  crash consistency follows the COW-metadata/superblock-ring contract (no
  journal; do not claim more).
* Tests: warm/cold read/write; 4K/64K/1M; `MAP_SHARED` cross-process;
  `memfd` + seals; `splice` file->pipe->file; `sendfile` to socket;
  `msync`; `fsync`; eviction under memory pressure; `munmap` refcounts;
  no double free.

Dependencies: Phase 1/3; FFS2 block layer (`ffs2` design) for multi-sector,
DMA, flush; A22 for memfd/Unix; the FFS2 workstream (A25 in this workspace)
for the filesystem/block layer. Highest risk; do not block phases 1-3 on it.

### Phase 5 - Linux mapping and consolidation (3-4 weeks)

Deliverables:

* Linux `openat`/`openat2`/`statx`/`close_range`/`dup3`/`fcntl`/`pipe2`/
  `eventfd2`/`timerfd`/`epoll`/`memfd`/`splice`/`sendfile` on the v2 objects.
* `pidfd_open`/`pidfd_send_signal`/`pidfd_getfd`/`waitid(P_PIDFD)` map to
  process handles; `kill`/`wait4` use the pid table.
* `clone3` subset and `execve`/`fork` integration with A21; `SCM_RIGHTS` with
  A22; `signalfd4` after signals; `io_uring` subset on the v2 ring.
* Keep the Linux `stat`/`epoll_event`/`io_uring` layouts byte-compatible;
  return `ENOSYS` for unsupported operations rather than silently lying.
* Tests: all existing Linux suites plus new fd-limit, `close_range`,
  `pidfd`, `epoll`, `eventfd`, `memfd`, `SCM_RIGHTS`, `io_uring` subset
  tests; `make test-linux`, `test-threads`, `test-browser`.
* Do not retire v1 wrappers in this design; keep them as thin wrappers after
  shell/browser and all tests pass, and keep the numbers reserved for at
  least one release. Removal is a separate decision.

Dependencies: Phases 1-4; A21 (fork/exec/signals), A22 (Unix/memfd/PTY),
A17 (fast syscall) for performance.

### Dependency summary

```
Phase 0 (freeze/measure)
   |
Phase 1 (FdTable/OpenFile) ---> A21 fd copy, A22 memfd/socket fds
   |
Phase 2 (Process/spawn_ex) ---> A21 fork/exec/wait/signals
   |
Phase 3 (rings) -------------> A17 fast enter, A22 sockets
   |
Phase 4 (page cache/mmap) ---> FFS2 block layer, A22 memfd/PTY
   |
Phase 5 (Linux mapping) -----> all of the above
```

A21 must not add another inline fd array. A22's memfd should be rebased on
the page cache rather than keeping its own physical-page vector. A17's fast
syscall must preserve the v2 number table and the `Task.abi` split; it should
not create a second native ABI.

---

## 8. Risks and non-goals

### 8.1 Risks

1. **`OpenFile` lifetime/UAF.** Refcount mistakes are the classic fd-layer
   bug. Mitigation: one clear ownership rule (table entry owns one ref,
   in-flight op owns one ref), debug poisoning, `refs == 0` assertions,
   stress tests with threads, and no RCU until the simple model is proven.
2. **Lock ordering and blocking.** `FdTable.lock` -> `OpenFile.pos_lock` ->
   inode lock. Never block while holding a spinlock; `read`/`write` release
   the table lock before touching the file. Document the order and assert it
   in debug builds.
3. **Fork/thread sharing.** `CLONE_FILES` and `fork` have opposite sharing
   rules. A leader exit must not close a table still referenced by siblings.
   Tests must cover leader exit, sibling exit, `exec` in one thread, and
   `CLONE_FILES` unshare.
4. **Page-cache writeback and crash consistency.** FFS2 has no journal; a
   crash during writeback is bounded by COW metadata commits and the
   superblock ring. Do not claim durability beyond what `fsync` and the
   filesystem can deliver.
5. **Block layer.** ATA PIO, 8-sector (4 KiB) transfers, flush per write, no
   DMA and no queue. The page cache hides repeated reads but cold I/O and
   IOPS targets require the FFS2 block layer. Do not benchmark IOPS before
   it exists.
6. **Kernel size.** 4 MiB image, 2 MiB `.text`, ~76 KiB headroom. The dynamic
   fd table saves BSS, but page cache/ring code adds `.text`. Move large
   userland assets out of the embedded initrd before phase 4; check `nm`
   after every phase.
7. **Single BSP.** No SMP, no per-CPU caches, no IPIs. Atomics are still
   required for threads/preemption, but throughput will not scale. Do not
   design for SMP assumptions (e.g., per-CPU fd caches) that the kernel
   cannot test.
8. **io_uring security surface.** Even a subset has complicated lifetime
   rules for buffers, files, cancellation, and teardown. Google's experience
   (60% of 2022 kernel bug-bounty submissions) is a warning
   ([Google Security Blog][gsecurity]). Keep the opcode allow-list small,
   fuzz it, and do not expose SQPOLL/personalities early.
9. **Rights are not a full capability system.** Drop-only fd rights are
   useful, but root/caps, path permissions, and setuid semantics are
   separate. Do not claim sandboxing until FFS2 permissions, `no_new_privs`,
   and a seccomp-like filter exist.
10. **ABI stability.** v1 numbers and Linux numbers must not shift. v2
    structs use `size`/reserved fields. Adding a field is allowed only at the
    end and only with zero-is-no-op semantics; changing a field's meaning is
    forbidden. Keep a compatibility test that calls every v1 syscall.
11. **Process handle/zombie semantics.** Native handles auto-reap when the
    last handle closes; POSIX keeps zombies. The Linux layer must use the
    pid table and not accidentally auto-reap a child that `wait4` expects.
12. **`SCM_RIGHTS` in-flight accounting.** Without a per-user charge, a
    process can pin unlimited descriptions. Implement the charge with the
    Unix socket work, not later.
13. **`MAX_TASKS=128`.** The process handle API does not raise the task
    limit. Process-heavy workloads (shell pipelines, browser helpers) will
    hit it. Plan a dynamic task table or a higher static cap with a memory
    budget.
14. **VFS 1024-node limit.** The page cache does not fix the fixed node
    table. A real filesystem mount/FFS2 is required for large trees.
15. **No demand paging initially.** Eager `mmap` of large files can OOM or
    take seconds. Phase 4b is required before claiming browser-scale file
    mappings.

### 8.2 Non-goals

* **Not "faster than Linux" in general.** No blanket claim. The measured
  native entry is currently slower; Linux has a mature block layer, SMP,
  readahead, and years of tuning. v2 targets specific microbenchmarks and
  API-shape wins, measured on FerrumOS.
* **No SMP or multi-core scalability.** Single BSP only.
* **No namespaces, cgroups, seccomp, or containers.** Rights + credentials
  are the native model; Linux compat does not promise container isolation.
* **No full io_uring parity.** No SQPOLL, no personalities, no arbitrary
  opcodes, no `IORING_SETUP_IOPOLL` until the block layer supports polling.
* **No Firefox.** The current Linux layer cannot run it; this design does
  not change that. It removes some blockers (fds, epoll, memfd, shared
  mappings) but not signals, GTK, D-Bus, NSS, sandboxing, or demand paging.
* **No full POSIX signal semantics in phase 2.** `SIGKILL`/`SIGSTOP` and
  group membership first; handlers, alt stacks, `SA_RESTART`, and
  `signalfd` later.
* **No direct I/O until the block layer is ready.** `O_DIRECT` returns
  `EOPNOTSUPP`; do not fake it.
* **No capability/ACL-complete permissions.** FFS2 enforces classic
  mode/uid/gid DAC; xattr/POSIX-ACL storage and default inheritance exist,
  but access-ACL enforcement is not in every VFS check and there are no
  capabilities, quotas or LSM labels.
* **No stable v2 ABI before phase 5.** The numbers/structs in this document
  are the target; they can change while v2 is experimental. v1 and Linux
  numbers are frozen.
* **No removal of v1 syscalls in this design.** They become wrappers over
  the new objects and stay until the shell/browser and tests migrate.

---

## 9. References

Primary Linux man pages and kernel documentation used above:

* [open(2)][open2] - open file descriptions, `O_PATH`, `O_CLOEXEC`,
  `O_DIRECT`, `O_TMPFILE`.
* [openat2(2)][openat2] - `struct open_how`, `RESOLVE_*`, extensibility.
* [statx(2)][statx] - `struct statx`, `stx_mask`, `AT_EMPTY_PATH`.
* [close_range(2)][closerange] - `CLOSE_RANGE_CLOEXEC`,
  `CLOSE_RANGE_UNSHARE`.
* [pidfd_open(2)][pidfdopen] - pidfd semantics, pollability, `PIDFD_THREAD`.
* [clone3(2)][clone3] - `struct clone_args`, `CLONE_PIDFD`,
  `CLONE_CLEAR_SIGHAND`.
* [io_uring(7)][iouring] - ring model, SQE/CQE, batching, SQPOLL.
* [io_uring_setup(2)][iouringsetup] - parameters, ring offsets, features,
  `IORING_FEAT_NODROP`.
* [io_uring_register(2)][iouringreg] - registered files/buffers,
  restrictions, eventfd.
* [epoll(7)][epoll] - interest/ready lists, LT/ET, `EPOLLONESHOT`.
* [eventfd(2)][eventfd] - 8-byte counter, semaphore mode.
* [signalfd(2)][signalfd] - signal fd, limitations.
* [memfd_create(2)][memfd] - anonymous file, seals.
* [splice(2)][splice] - pipe page refs, `SPLICE_F_*`.
* [sendfile(2)][sendfile] - in-kernel file-to-fd copy.
* [unix(7)][unix] - `SCM_RIGHTS`, `SCM_MAX_FD`, in-flight limits.
* [getrlimit(2)][getrlimit] - `RLIMIT_NOFILE`, soft/hard limits.
* [Linux kernel documentation: file management][kernelfiles] - `files_struct`,
  `fdtable`, RCU lookup.
* [LWN: struct fd and memory safety][lwnfd] - borrowed vs cloned file
  references, `fdget`/`fdput`, `f_pos_lock`.
* [Google Security Blog: kCTF VRP learnings][gsecurity] - io_uring exploit
  share and the decision to limit it.
* [lmbench syscall results][lmbench] - external syscall/context-switch
  anchors (not FerrumOS).

FerrumOS sources used for the current-state analysis:

* `kernel/src/sched.rs` - `Task`, `Fd`, `MAX_FDS`, `close_task_fds`,
  `task_exit`, `reap`, `create_user`.
* `kernel/src/syscall.rs` - v1 dispatch, `sys_open`, `sys_close`, `sys_pipe`,
  `sys_spawn`.
* `kernel/src/linux.rs` - Linux dispatch, `group_task`, `sys_write`,
  `sys_fstat`, `sys_fcntl`, `sys_mmap`, `sys_clone`.
* `kernel/src/vfs.rs` - 1024-node flat VFS, `find_child`, `lookup`,
  `write_node`, `read_at`.
* `kernel/src/pipe.rs` - 16 pipes, 4 KiB buffers.
* `kernel/src/diskfs.rs`, `kernel/src/ata.rs` - ATA PIO, 8-sector blocks,
  flush per write.
* `docs/ABI_PERFORMANCE.md` - measured native/Linux TCG numbers.
* `docs/PERFORMANCE.md` - measured KVM allocator/context-switch/memory
  numbers.
* `tests/perf/run_bench.py` - existing harness to extend.

[open2]: https://man7.org/linux/man-pages/man2/open.2.html
[openat2]: https://man7.org/linux/man-pages/man2/openat2.2.html
[statx]: https://man7.org/linux/man-pages/man2/statx.2.html
[closerange]: https://man7.org/linux/man-pages/man2/close_range.2.html
[pidfdopen]: https://man7.org/linux/man-pages/man2/pidfd_open.2.html
[clone3]: https://man7.org/linux/man-pages/man2/clone3.2.html
[iouring]: https://man7.org/linux/man-pages/man7/io_uring.7.html
[iouringsetup]: https://man7.org/linux/man-pages/man2/io_uring_setup.2.html
[iouringreg]: https://man7.org/linux/man-pages/man2/io_uring_register.2.html
[epoll]: https://man7.org/linux/man-pages/man7/epoll.7.html
[eventfd]: https://man7.org/linux/man-pages/man2/eventfd.2.html
[signalfd]: https://man7.org/linux/man-pages/man2/signalfd.2.html
[memfd]: https://man7.org/linux/man-pages/man2/memfd_create.2.html
[splice]: https://man7.org/linux/man-pages/man2/splice.2.html
[sendfile]: https://man7.org/linux/man-pages/man2/sendfile.2.html
[unix]: https://man7.org/linux/man-pages/man7/unix.7.html
[getrlimit]: https://man7.org/linux/man-pages/man2/getrlimit.2.html
[kernelfiles]: https://docs.kernel.org/filesystems/files.html
[lwnfd]: https://lwn.net/Articles/983957/
[gsecurity]: https://security.googleblog.com/2023/06/learnings-from-kctf-vrps-42-linux.html
[lmbench]: https://akawashiro.com/memos/linux-benchmarks.html
