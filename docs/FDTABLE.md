# File-descriptor tables

Status: **implemented** in `kernel/src/fdtable.rs` (declared as
`crate::sched::fdtable`). The old fixed `[Fd; 16]` array is gone.

This document describes the descriptor layer itself. It is deliberately not
called a POSIX fd layer yet: `fork`/`execve` are still absent (clone is
thread-only), there are no file locks, and `/proc/self/fd` is not provided.
The IPC objects built on the table (AF_UNIX, SCM_RIGHTS, memfd, PTY) are
documented in `docs/IPC_ABI.md`. Section [Remaining gaps](#remaining-gaps)
lists the rest.

## Object kinds

`OpenFile::kind` is one of `pipe::FD_FILE`, `FD_PIPE_READ`,
`FD_PIPE_WRITE`, `net::FD_SOCKET`, `FD_UNIX`, `FD_MEMFD`,
`FD_PTY_MASTER`, `FD_PTY_SLAVE`, or the console pseudo-kinds
`FD_CONSOLE_IN`/`FD_CONSOLE_OUT`. `OpenFile::pipe` carries the pipe, socket,
memfd, unix-endpoint or PTY table id; `node` carries the VFS node for files.
`open_put` releases the object reference through `release_kind`, which is
also the failure path for partially created IPC descriptors. Console kinds
are `0x10`/`0x11`, above every real IPC kind, so an uninitialised descriptor
cannot alias stdio.

## Objects

```
FdTable                         (one per descriptor table, heap)
├── chunks: [*mut FdChunk; 1024] (8 KiB directory, allocated at table create)
├── soft_limit = 1024           (RLIMIT_NOFILE cur)
├── hard_limit = 65536          (RLIMIT_NOFILE max, fixed kernel cap)
├── hint                        (lowest-free allocation hint)
├── used_count / high_water
└── lock: IrqSpinLock

FdChunk                         (allocated on demand, one 64-entry chunk)
├── entries: [FdEntry; 64]
└── used: u64                   (one bit per slot)

FdEntry                         (16 bytes)
├── open: *mut OpenFile
├── gen: u32                    (generation tag copied from OpenFile::gen)
└── flags: u32                  (FD_CLOEXEC; per descriptor)

OpenFile                        (shared open file description, heap)
├── kind: u8                    (file / pipe / socket / unix / memfd / pty / console)
├── pipe: u8                    (pipe or socket table id)
├── node: u16                   (VFS node)
├── flags: u32                  (O_ACCMODE, O_APPEND, O_NONBLOCK)
├── offset: u64                 (shared file offset)
├── refs: AtomicU32             (description reference count)
└── gen / magic                 (stale-pointer validation)
```

`FD_CHUNK_SIZE = 64`, `FD_MAX_CHUNKS = 65536 / 64 = 1024`. The 1024-pointer
chunk directory (8 KiB) is the only fixed-size part of a table. It is allocated
from the kernel heap, **not** from `.bss`, and only when the task first touches
a descriptor. A process that opens three files therefore allocates:

* one `FdTable` + 8 KiB directory,
* one 1 KiB chunk (rounded to a 2 KiB heap slab),
* four `OpenFile` records (one each for console fds 0, 1, 2 and the file).

Chunks above the highest live descriptor are never allocated.

## Lookup and allocation

Lookup is `chunks[fd >> 6]->entries[fd & 63]` after one bounds check. The entry
is valid when `open != null`, `open->magic` matches and `open->gen` equals
`entry.gen`. No list walk, no allocation, no refcount is taken by `is_valid`.
The hot read/write path uses `acquire`, which does take a temporary description
reference (see below).

Allocation returns the lowest free descriptor at or above 3:

* `hint` caches the lowest candidate; allocation starts there rather than at 3;
* after allocating `fd`, `hint = fd + 1` (clamped to the soft limit);
* `close(fd)` sets `hint = min(hint, fd)`;
* `F_DUPFD` with a higher `min` scans from `min` without disturbing `hint`.

The result is O(1) for the common append/close/reopen pattern and still
lowest-free, except that descriptors 0-2 are never returned by fresh
allocation (see [Deviation](#deviation-from-posix-lowest-free)).

`FD_HARD_MAX = 65536` is a kernel cap, not a compile-time array size. Raising
the hard limit later only needs a larger chunk directory; the current
`RLIMIT_NOFILE` hard value is reported as 65536 and requests above it fail with
`EINVAL`.

## Reference-count rules

There are two independent reference counts.

### Table references

Every task owns exactly one `FdTable` reference:

| event | table ref effect |
| --- | --- |
| first fd operation (`task_fdtable`) | create, refs = 1 |
| `clone(CLONE_FILES)` | `retain`, both tasks point at it |
| spawn/exec inheritance | new table, refs = 1, descriptions copied |
| thread/process exit (`close_task_fds`) | `put`; pointer cleared first |
| `reap` of a kill_group victim | `put` if exit did not already do so |
| last `put` | close every description, free chunks, free table |

A leader exiting before its workers does **not** close the table: the workers
still hold references. This is why `close_task_fds` is called for every task,
not only for `thread == 0`, and why it is idempotent.

### Description references

`OpenFile::refs` counts table entries plus temporary syscall references:

| event | description ref effect |
| --- | --- |
| `open`, `socket`, `pipe` | new description, refs = 1, installed in table |
| `dup`, `dup2`, `dup3`, `F_DUPFD*` | `+1` for the new entry; no allocation |
| `read` / `write` / `fstat` / `lseek` / `mmap` / socket op | temporary `+1`, released after the operation |
| `close` / `close_range` | entry removed, then `-1` |
| spawn inheritance | `+1` for each copied entry in the child table |
| `dup2` over an occupied slot | target reference released after installation |
| last `-1` | pipe/socket close hook, then `kfree(OpenFile)` |

The temporary reference is what makes close-during-blocking-I/O safe: a worker
thread may close a descriptor while another thread is blocked reading the same
shared description; the blocked syscall still owns a reference and the
description is destroyed only when it returns. The table lock is dropped before
the read/write/sleep.

## Flags and semantics

* **Descriptor flags**: `FD_CLOEXEC` only. `fcntl(F_GETFD/F_SETFD)` reads and
  writes it; `dup3(..., O_CLOEXEC)`, `fcntl(F_DUPFD_CLOEXEC)` and
  `open(..., O_CLOEXEC)` set it.
* **File-status flags**: `O_ACCMODE`, `O_APPEND`, `O_NONBLOCK`, stored in the
  shared `OpenFile`. `F_GETFL` returns them; `F_SETFL` changes only
  `O_APPEND|O_NONBLOCK`. An offset is shared by all descriptors that refer to
  the same `OpenFile`, as POSIX requires.
* **`dup2(old, new)`**: closes the previous `new` atomically, returns `new`.
  `dup2(fd, fd)` is a no-op when `fd` is valid.
* **`dup3(old, new, flags)`**: only 0 or `O_CLOEXEC`; `old == new` is `EINVAL`.
* **`close`**: `EBADF` for an unused/out-of-range descriptor; a second close is
  `EBADF`, not success.
* **`close_range(first, last, flags)`**: supports 0 (close) and
  `CLOSE_RANGE_CLOEXEC` (set `FD_CLOEXEC`). `CLOSE_RANGE_UNSHARE` is accepted and
  treated as a plain close because there is no fork yet; it never copies the
  table.
* **Limits**: default soft 1024 / hard 65536. `getrlimit`, `setrlimit` and
  `prlimit64` operate on `RLIMIT_NOFILE` (resource 7). Exhausting the soft limit
  returns `EMFILE`; `F_DUPFD` with `arg >= soft` returns `EINVAL`.
* **stdio**: fds 0, 1 and 2 are normal console `FdEntry`s in every real table.
  They can be `dup`ed, closed and redirected (`dup2(pipe_write, 1)`). A task
  that has never touched the table has no table at all; its implicit
  console-only behavior is preserved as a compatibility fast path.

### Deviation from POSIX lowest-free

`FD_MIN_ALLOC = 3`: new descriptors are allocated at the lowest free slot
**at or above 3**, even if fd 0/1/2 were closed. This preserves the historical
native FerrumOS and Linux-ABI contract that `open`/`pipe`/`socket` return
descriptors >= 3. `F_DUPFD(0)` is therefore also floored at 3. The stdio slots
remain directly addressable and can be reused explicitly with `dup2` or
`fcntl(F_DUPFD)` from a lower starting point only if that floor is lifted in a
future ABI revision.

## Locking and blocking

* One `IrqSpinLock` per table protects the chunk directory, chunk masks and
  entries. All table operations are O(1) plus, at most, one chunk allocation.
* Heap allocation happens while the table lock is held only for `ensure_chunk`;
  heap lock ordering is always `fdtable -> heap`. No path takes the heap lock
  and then an fd-table lock.
* The lock is never held across `read`, `write`, pipe waits, socket polling,
  `sleep_ms`, or any scheduler call. Descriptions are acquired under the lock,
  then used and released outside it.
* `OpenFile::refs` is atomic so two tables (spawn inheritance) can share the
  same description without a common lock.
* Single BSP only, matching the rest of the kernel. There are no per-CPU
  tables and no lock-free fast path yet.

## Lifecycle examples

```
task opens /etc/motd
  task.fdtable == null -> create() -> console entries 0,1,2
  FdEntry(3) = OpenFile{kind=file,node=...,refs=1}

dup(3) -> 4
  FdEntry(4) = same OpenFile{refs=2}; no heap allocation

close(3)
  FdEntry(3)=empty; refs=1 (entry 4 still owns it)

worker thread = clone(CLONE_FILES)
  child.fdtable = same table; table refs=2

leader exits first
  close_task_fds(leader): table refs=1; fd 4 still usable by worker

worker exits
  close_task_fds(worker): table refs=0 -> close OpenFile -> VFS/pipe cleanup
```

## Tests

`tests/linux/fdtable.c` is a static glibc probe run by
`tests/linux/abi_test.py` (`make test-linux`) as `/disk/bin/fdtable`:

* opens the same file 200 times (soft limit 1024),
* `dup2(fds[0], 10)` and uses fd 10 (the old dash/BusyBox script-fd pattern),
* `dup`, `dup2(.., 500)`, `fcntl(F_DUPFD, 600)`,
  `fcntl(F_DUPFD_CLOEXEC, 700)`, `dup3(.., 800, O_CLOEXEC)`,
* `F_GETFD/F_SETFD`, `F_GETFL/F_SETFL`,
* `close_range(3, 1000, 0)` and `close_range(..., CLOSE_RANGE_CLOEXEC)`,
* `getrlimit/setrlimit(RLIMIT_NOFILE)`, EMFILE at soft limit 64,
* two static-glibc pthreads that share and close a descriptor through
  `CLONE_FILES`,
* a 2000-iteration `getpid`, `open+close`, `dup+close` microbenchmark printing
  `FD-BENCH ... ns/op`. On TCG (`make test-linux`) this reports roughly
  `getpid=1000`, `openclose=5..15 µs`, `dupclose=8..18 µs`; the point is that
  `dup+close` performs no `OpenFile` allocation (it only bumps an atomic and
  touches two array entries), so its overhead is the syscall plus the shared
  table lock, not the heap.

Observed focused output:

```
FD-TABLE start pid=2
FD-OPEN-OK 200 first=3 last=202
FD-FD10-OK
FD-OPEN-CLOEXEC-OK
FD-DUP-OK d0=10 d2=500 d3=600 d4=700 d5=800
FD-CLOSE-RANGE-OK
FD-CLOEXEC-RANGE-OK
FD-EMFILE-OK opened=61 errno=24
FD-RLIMIT-OK soft=1024 hard=65536
FD-THREAD-OK fd=3
FD-BENCH getpid=1000 openclose=5500 dupclose=8000 ns/op
FD-TABLE-OK
linux: pid 2 exited (0)
```

Native FerrumOS ABI coverage remains `run /bin/apitest` in `make test`
(pipe + spawn + read/close) and the desktop terminal (`spawn` with a pipe
stdout).

## Remaining gaps

* **No `fork` and no `execve`**: `clone` only supports the thread subset
  (`CLONE_VM|CLONE_FILES|CLONE_THREAD|CLONE_SIGHAND`). Inheritance exists as a
  spawn-time copy (`copy_for_spawn`), which skips `CLOEXEC` entries and is
  exercised by native `spawn`; it is not an `exec` implementation.
* **No file locks** (`F_SETLK`, `F_GETLK`, `flock`), no `O_PATH`, no
  `F_DUPFD_QUERY`, no `close_range` sharing/unshare semantics.
* **`fcntl(F_GETFL)` reports only the modelled flags**; `O_DIRECT`, `O_SYNC`,
  `O_CLOEXEC` in `F_GETFL` and access modes are not fully round-tripped.
* **`write_node` replaces whole-file contents** and ignores the shared offset;
  the fd layer tracks offsets, but FerrumOS VFS still has no partial-write API.
* **Per-subsystem caps remain**: `pipe::MAX_PIPES = 16`,
  `unix_socket::MAX_ENDPOINTS = 24`, `memfd::MAX_MEMFDS = 16`,
  `pty::MAX_PTYS = 8`, `net::MAX_SOCKETS = 8` and the VFS 1024-node limit.
  The fd table itself reaches 65536.
* **No `epoll`/`eventfd`/`timerfd`/`signalfd`**; `poll` has real readiness for
  files, pipes, AF_UNIX, memfds and PTYs but rescans and sleeps on scheduler
  ticks (bounded 60 s).
* **`RLIMIT_NOFILE` is the only live rlimit**; the other resources report
  zeros (stack reports a fixed 8 MiB in `prlimit64`).
* **stdin/stdout/stderr are console-only**, not a tty: no controlling
  terminal and no `TIOCSPGRP`. The separate `/dev/ptmx` + `/dev/pts/N` PTY
  layer does implement termios, winsize, pgrp, echo and canonical mode; it is
  not wired to fd 0/1/2.
