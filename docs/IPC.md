# System V IPC and POSIX message queues

FerrumOS implements the Linux x86_64 System V IPC families and the POSIX
message-queue syscalls with real kernel objects, cross-process shared pages,
blocking wait queues and timeouts. The code is split between:

* `kernel/src/linux.rs` — syscall entry points, user-pointer copies and the
  address-space hooks (`fork`, `munmap`, teardown);
* `kernel/src/sysv_ipc.rs` — shared-memory segments, semaphore sets, message
  queues, permissions, `SEM_UNDO`, and the shared waiter table;
* `kernel/src/mqueue.rs` — named POSIX queues, priority ordering, notification
  and the memfd-backed descriptor mapping.

`tests/linux/sysv_ipc_probe.c` is the executable specification. It uses real
`fork(2)` children (different address spaces, inherited descriptors) rather
than threads, so a single-process stub cannot pass the cross-process markers.

## SysV shared memory

| call | implementation |
| --- | --- |
| `shmget(29)` | keyed and `IPC_PRIVATE` segments, `IPC_CREAT`/`IPC_EXCL`, mode bits, per-IPC-namespace keys, page-rounded size |
| `shmat(30)` | maps the segment's physical pages into the caller (real sharing), `SHM_RDONLY`, `SHM_RND`, `SHM_REMAP`, `SHM_EXEC`, explicit or arena address |
| `shmdt(67)` | unmaps the exact attachment, decrements `nattch`, returns `EINVAL` for an address that is not attached |
| `shmctl(31)` | `IPC_RMID`, `IPC_SET`, `IPC_STAT`, `SHM_STAT`, `SHM_STAT_ANY`, `SHM_LOCK`/`SHM_UNLOCK` (residency is already total; no swap) |

Properties:

* Segment pages are allocated at `shmget` time and are always zero-filled.
  Every attachment maps the same physical pages, so a write in one process is
  visible in another without copying.
* `IPC_RMID` marks the segment removed; pages are freed when the last
  attachment detaches (or its address space exits). A `shmat` of a removed
  segment returns `EIDRM`.
* `fork` inherits attachments: the page-table clone maps the same `SHARED`
  pages and the attach table is cloned for `nattch` accounting.
* `munmap` of a complete attachment detaches it as well, so lifetime
  accounting does not leak when a process unmaps instead of calling `shmdt`.
* `IPC_STAT` writes the x86_64 `struct shmid64_ds` (112 bytes, with the 48-byte
  `ipc64_perm` prefix, `shm_segsz`, `*time`, `cpid`, `lpid`, `nattch`).
* Permissions use the classic owner/group/other mode classes and effective
  uid/gid; root bypasses them. `shmat` requires read and, unless `SHM_RDONLY`
  is set, write permission. `shmctl(IPC_RMID|IPC_SET)` requires ownership.

## SysV semaphores

| call | implementation |
| --- | --- |
| `semget(64)` | keyed/private sets, `IPC_CREAT`/`IPC_EXCL`, up to 64 semaphores per set |
| `semop(65)` | operation arrays up to 32 entries, atomic simulation with rollback, blocking down/zero waits, `IPC_NOWAIT`, `SEM_UNDO` |
| `semctl(66)` | `IPC_RMID`, `IPC_SET`, `IPC_STAT`, `SEM_STAT`, `SEM_STAT_ANY`, `GETPID`, `GETVAL`, `GETALL`, `GETNCNT`, `GETZCNT`, `SETVAL`, `SETALL` |
| `semtimedop(220)` | same body with an absolute PIT-tick deadline; `EAGAIN` on timeout, matching Linux |

Properties:

* An operation array is validated and simulated against a local copy. If any
  operation would block, no operation in the array is applied; a blocked call
  sleeps in the scheduler and is woken when the value changes, the set is
  removed (`EIDRM`), a signal arrives (`EINTR`) or the timeout expires
  (`EAGAIN`).
* `SEM_UNDO` records one adjustment per `(address space, set, semaphore)`.
  When the last task using that address space exits, adjustments are applied,
  values are clamped to `0..SEMVMX`, and waiters are woken. A fork does not
  inherit undo adjustments.
* `semval` is bounded by `SEMVMX` (32767); `sem_op` magnitudes larger than
  that return `E2BIG`, a value overflow returns `ERANGE`.
* `GETNCNT`/`GETZCNT` count the live waiters blocked on negative and zero
  operations for that semaphore.
* Values are stored as `u16` but returned as non-negative `int`s.

## SysV message queues

| call | implementation |
| --- | --- |
| `msgget(68)` | keyed/private queues, `IPC_CREAT`/`IPC_EXCL`, 16 KiB default byte limit |
| `msgsnd(69)` | positive `mtype`, `MSGMAX` (8192) payload bound, blocking when the byte queue is full, `IPC_NOWAIT` → `EAGAIN` |
| `msgrcv(70)` | `msgtyp` 0/positive/negative selection, `MSG_EXCEPT`, `MSG_COPY`, `MSG_NOERROR`, `ENOMSG`/`E2BIG`, blocking receive |
| `msgctl(71)` | `IPC_RMID`, `IPC_SET`, `IPC_STAT`, `MSG_STAT`, `MSG_STAT_ANY` |

Properties:

* Messages are stored as `(mtype, bytes)` and removed by receive. Negative
  `msgtyp` selects the lowest type `<= |msgtyp|`; `MSG_EXCEPT` inverts an
  exact positive type match; `MSG_COPY` (with `IPC_NOWAIT`) copies the
  `msgtyp`-th message without removing it.
* `msgrcv` checks the payload size before removing the message: without
  `MSG_NOERROR` a too-small buffer returns `E2BIG` and leaves the message in
  the queue; with `MSG_NOERROR` the payload is truncated and the truncated
  length is returned.
* Waiters block on the empty/full transition and are woken by the opposite
  operation or `IPC_RMID` (`EIDRM`).
* `IPC_SET` can lower `msg_qbytes`; only root may raise it, and never above
  Linux's `MSGMNB` (16384).

## POSIX message queues

| call | implementation |
| --- | --- |
| `mq_open(240)` | leading-slash names, `O_CREAT`/`O_EXCL`, `O_RDONLY`/`O_WRONLY`/`O_RDWR`, `O_NONBLOCK`, `O_CLOEXEC`, mode/umask and `struct mq_attr` |
| `mq_unlink(241)` | removes the name; existing descriptors keep the queue alive |
| `mq_timedsend(242)` | priority-ordered enqueue, `EMSGSIZE`, `EAGAIN`, blocking with `ETIMEDOUT`; the timeout is an absolute `CLOCK_REALTIME` timespec like Linux |
| `mq_timedreceive(243)` | highest priority first, FIFO within a priority, `EMSGSIZE`, `EAGAIN`, blocking with `ETIMEDOUT`; absolute `CLOCK_REALTIME` deadline |
| `mq_notify(244)` | `SIGEV_SIGNAL` and `SIGEV_NONE`; one-shot registration; `EBUSY`/`EINVAL` |
| `mq_getsetattr(245)` | `mq_flags` (`O_NONBLOCK`) get/set; `mq_maxmsg`, `mq_msgsize`, `mq_curmsgs` reported |

FerrumOS has no mqueue filesystem. A queue descriptor is a `memfd` handle
whose first 16 bytes carry `{magic, queue slot, generation}`. This reuses the
ordinary descriptor lifetime: `dup`, `fork`, `CLOEXEC` and `close` behave like
every other file descriptor, and a blocked send/receive holds a temporary
`OpenFile` reference so the queue cannot disappear under it. A registry maps
memfd ids to queue slots; a sweep at each mqueue syscall reclaims descriptors
whose memfd was closed and destroys unlinked queues with no descriptors left.

* Defaults are `mq_maxmsg=10`, `mq_msgsize=8192`; the implementation bound is
  16 messages and 8192 bytes per message.
* glibc strips the leading `/` before issuing `mq_open`/`mq_unlink` (a
  `strace` shows `mq_open("name", ...)`); the kernel accepts both `name` and
  `/name` and normalizes them to the same queue component.
* `mq_notify` fires only when a send makes an empty queue non-empty. The
  registration is cleared after delivery. `SIGEV_THREAD` is rejected with
  `EINVAL` like the Linux kernel; glibc may implement thread notification in
  userspace, which is outside the syscall.
* A queue stays usable after `mq_unlink` through every open descriptor;
  `mq_open` by the removed name returns `ENOENT`.
* Queue names are keyed by IPC namespace, matching Linux's per-IPC-namespace
  mqueue namespace; `unshare(CLONE_NEWIPC)` gives a fresh set of names.

## Limits and deliberate gaps

| item | bound |
| --- | --- |
| shared segments | 64 |
| segment size | 16 MiB, page rounded |
| total shared memory | 64 MiB |
| attachments | 128 (global table) |
| semaphore sets | 64 |
| semaphores per set | 64 |
| operations per `semop` | 32 |
| semaphore value | 0..32767 |
| message queues | 64 |
| message size / queue bytes | 8192 / 16384 |
| POSIX queues | 64 |
| POSIX messages per queue | 16 |
| POSIX name component | 64 bytes (Linux allows 255) |
| waiters | one per task, 128 task slots |

Deliberate gaps, all reported honestly rather than faked:

* `IPC_INFO`, `SHM_INFO`, `SEM_INFO` and `MSG_INFO` return `EINVAL`; the
  large accounting structures are not synthesized.
* SysV objects are per-IPC-namespace for lookup, but namespace destruction
  does not eagerly free objects: namespace slots are never reused, so stale
  objects cannot become visible in a later namespace, but their memory is
  held until `IPC_RMID` or boot.
* There are no SysV `SHM_HUGETLB` huge pages (`ENOMEM`), no `shmctl` locking
  guarantee beyond "already resident", no `MQ_PRIO` beyond 32767, and no
  mqueue filesystem mount (`/dev/mqueue` is absent).
* `fork` copies the mqueue notification registration table only through
  shared queue state; a notification targets the raw task that registered it.
* The SysV permission model has no capabilities/ACLs; it is the classic
  owner/group/other check used elsewhere in FerrumOS.
* POSIX `mq_notify(SIGEV_THREAD)` is not implemented.

## Tests

`make test-linux` runs `tests/linux/sysv_ipc_probe.c` in the same boot as the
existing AF_UNIX/memfd/PTY probe (`tests/linux/ipc_test.py`). The probe forks
real children and asserts:

* shared-memory data flows child→parent and parent→child, `nattch` counts
  attachments, `SHM_RDONLY` reads, `IPC_SET` mode persists, `IPC_RMID` makes
  the id unusable;
* a semaphore `semop` blocks in a child and is released by the parent,
  `semtimedop` returns `EAGAIN` after the timeout, `SEM_UNDO` is restored on
  child exit, and `SETALL`/`GETALL` round-trip;
* message type selection (`0`, positive, negative), `MSG_EXCEPT`,
  `MSG_NOERROR` truncation, `E2BIG`, a blocked `msgrcv` woken by the parent,
  and a blocked `msgsnd` woken by a receive from a full queue;
* POSIX queue priority/FIFO ordering, timed send/receive `ETIMEDOUT`, a
  blocked `mq_receive` woken across processes, one-shot `SIGEV_SIGNAL`
  notification, `mq_unlink` with a live descriptor, and the expected errno
  for invalid names, attributes, flags, message sizes and priorities.

The test must report `SYSV-RESULT failures=0` and the run must end with
`linux: pid N exited (0)`.
