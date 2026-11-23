# Bounded Linux io_uring (M1)

FerrumOS implements the shared-ring `io_uring` model for Linux tasks.  It is
real data-path I/O, not a syscall stub, but it is deliberately a bounded M1:
no SQPOLL, no IOPOLL, no worker-thread offload, no linked chains and no
cancellation.

Source:

* `kernel/src/io_uring.rs` — ring layout, PMM-backed ring pages, registration
  tables, CQE publication, the three syscall entry points and SQE execution.
* `kernel/src/linux.rs` — `FD_IO_URING` descriptor kind, `mmap` of the ring
  and SQE regions, VMA map/fork/munmap accounting and close/exec/exit
  teardown hooks.
* `kernel/src/linux_abi/numbers.rs` — syscall numbers 425/426/427.
* `tests/linux/io_uring_probe.c`, `tests/linux/io_uring_test.py` and the
  io_uring phase of `tests/linux/abi_test.py`.

## Setup

```c
int io_uring_setup(unsigned entries, struct io_uring_params *p);
```

* `entries` must be 2..4096.  It is rounded up to a power of two, which is
  what the Linux kernel does internally; `p.sq_entries` and
  `p.cq_entries` report the rounded values.
* `IORING_SETUP_CQSIZE` is accepted and `p.cq_entries` must be in
  `[sq_entries, 4096]`.  Every other setup flag (`SQPOLL`, `IOPOLL`,
  `ATTACH_WQ`, `CLAMP`, `R_DISABLED`, `SUBMIT_ALL`, taskrun/coop flags, ...)
  returns `-EINVAL`.
* The returned descriptor is close-on-exec.  It is a synthetic Linux
  descriptor kind (`FD_IO_URING`) with the ring-slot id in the low byte; it
  is not a VFS file and is only meaningful to the io_uring entry points.
* At most 16 rings may exist at once.  A 17th setup returns `-ENOMEM`.

### Mapping

`p.features` includes:

| feature | meaning |
| --- | --- |
| `IORING_FEAT_SINGLE_MMAP` | one mapping at offset 0 covers the SQ ring, CQ ring and CQE array |
| `IORING_FEAT_NODROP` | a full CQ ring applies back-pressure; a CQE is never silently dropped |
| `IORING_FEAT_SUBMIT_STABLE` | SQE fields are read during `io_uring_enter` and are safe to reuse after it returns |
| `IORING_FEAT_RW_CUR_POS` | `off == -1` means "use the file description's current offset" |

`p.sq_off` and `p.cq_off` are the Linux byte offsets relative to the
single ring mapping.  The CQ ring follows the SQ array, so the mapping length
is `p.cq_off.cqes + p.cq_entries * 16` (the kernel rounds that to pages).
`IORING_OFF_SQES` (`0x1000_0000`) maps `p.sq_entries * 64` bytes of SQE array.

The ring and SQE pages are physically contiguous PMM allocations.  Both the
kernel and every user mapping see the same pages; user PTEs carry
`PTE.SHARED`, so `munmap` does not return them to the PMM.  The last mapping
reference (after the fd is closed) releases them.  A fork clones the SHARED
leaves and takes one mapping reference per page, matching the Linux fd/mapping
lifetime split.

Only `MAP_SHARED` mappings are accepted.  A mapping length must equal the
kernel's ring/SQE length after page rounding; arbitrary prefixes and
over-sized mappings are `-EINVAL`.

## Enter

```c
int io_uring_enter(int fd, unsigned to_submit, unsigned min_complete,
                   unsigned flags, const sigset_t *sig, size_t sigsz);
```

* `to_submit` is clamped by the number of SQEs the user has published.  The
  return value is the number of SQEs consumed (0..`to_submit`).
* `IOSQE_FIXED_FILE` is supported.  `IOSQE_IO_LINK`, `IOSQE_IO_DRAIN`,
  `IOSQE_ASYNC`, `IOSQE_BUFFER_SELECT`, `IOSQE_CQE_SKIP_SUCCESS` and any other
  SQE flag return a CQE with `-EINVAL`.
* `flags` may contain `IORING_ENTER_GETEVENTS`; `IORING_ENTER_SQ_WAKEUP` and
  all other enter flags are `-EINVAL`.
* With `GETEVENTS`, the call reaps ready `POLL_ADD` requests and waits until
  `min_complete` CQEs are available.  Like every other FerrumOS wait, the
  wait is bounded (60 s) and returns `-EINTR` on a signal or the bound.
  `IORING_ENTER_EXT_ARG` timeouts and the signal mask are not implemented;
  the last two arguments are ignored.
* When the CQ ring is full, submission stops *before* consuming the next SQE.
  The caller must advance `cq_head` and retry.  This is the NODROP policy and
  avoids a hidden overflow list.

### Completion ordering

Each completed SQE writes exactly one 16-byte `io_uring_cqe`:

```
user_data (the SQE's user_data)
res       (bytes/result on success, negative errno on failure)
flags     (0)
```

CQEs are appended to `cqes[tail & cq_mask]`, then `cq_tail` is published with
release ordering.  SQEs are consumed in SQ order, so completions for
synchronous opcodes are in submission order.  `POLL_ADD` completions appear in
the order polls become ready.  The kernel reads user `cq_head` with acquire
ordering and writes kernel SQ `head`/CQ `tail` with release ordering.

## Opcodes

| opcode | value | behaviour |
| --- | --- | --- |
| `IORING_OP_NOP` | 0 | immediate CQE `res = 0` |
| `IORING_OP_READV` | 1 | up to 16 iovecs, 1 MiB per iovec; real `read`/`pread` |
| `IORING_OP_WRITEV` | 2 | up to 16 iovecs, 1 MiB per iovec; real `write`/`pwrite` |
| `IORING_OP_FSYNC` | 3 | file/mount sync; `op_flags` 0 or `IORING_FSYNC_DATASYNC` |
| `IORING_OP_READ_FIXED` | 4 | read into a registered buffer at `addr` offset |
| `IORING_OP_WRITE_FIXED` | 5 | write from a registered buffer at `addr` offset |
| `IORING_OP_POLL_ADD` | 6 | queue a poll; CQE `res` is the poll mask |

`READV`/`WRITEV` use `off` as a file offset, or `-1` for the open file
description's current offset.  Nonseekable kinds (`pipe`, unix socket, PTY,
device) accept only `-1`; an explicit offset returns `-ESPIPE`.  This matches
the `preadv`/`pwritev` behaviour for those objects.  `op_flags` (RWF flags)
must be zero; `RWF_APPEND`, `RWF_NOWAIT`, `RWF_HIPRI`, etc. return
`-EOPNOTSUPP`.

`FSYNC` supports regular files (the mount's sync path) and memfds (0).
Other descriptor kinds return `-EINVAL`.

`POLL_ADD` uses the existing pipe/socket/PTY/eventfd/timerfd/signalfd/poll
readiness core.  An immediately-ready request completes in the submission
CQE; otherwise the request is queued.  At most 64 `POLL_ADD` requests may be
outstanding per ring; a 65th returns `-EBUSY`.  There is no
`IORING_OP_POLL_REMOVE`/`ASYNC_CANCEL`; close the ring to drop queued polls.

Unknown opcodes produce a CQE with `-EINVAL`; nonzero `ioprio` or
`personality` is rejected with `-EINVAL` because neither feature is modeled.

## Registration

```c
int io_uring_register(int fd, unsigned opcode, void *arg, unsigned nr_args);
```

| opcode | arg | limit |
| --- | --- | --- |
| `IORING_REGISTER_BUFFERS` (0) | array of `struct iovec` | 16 buffers, 64 MiB each, 256 MiB total |
| `IORING_UNREGISTER_BUFFERS` (1) | NULL, `nr_args = 0` | — |
| `IORING_REGISTER_FILES` (2) | array of `int` descriptors | 64 files |
| `IORING_UNREGISTER_FILES` (3) | NULL, `nr_args = 0` | — |

Registered files take an `OpenFile` reference, so closing the user descriptor
does not invalidate `IOSQE_FIXED_FILE` operations; unregistering (or ring
teardown) releases that reference.  Registered buffers are validated for
range and probed at both ends, but pages are **not pinned** in M1: a later
`munmap`/`mprotect` can make a buffered operation fail with `-EFAULT` or
observe different memory.  No other register opcode (eventfd, personality,
restrictions, files update, ring-fd registration, ...) is implemented; they
return `-EINVAL`.

## Teardown

The ring slot is released when the last descriptor reference is closed, when
`execve` discards a close-on-exec ring, or when the last process/thread group
reference exits.  The implementation scans the descriptor table and compares
the live `OpenFile` reference count with the number of table entries plus its
temporary scan references, so a ring shared by `dup`/`fork` survives until the
last user is gone.  `close_range` uses the same accounting for the range being
closed.  A ring that is still mapped is marked dead and its pages are freed
when the last mapping reference disappears; `munmap`/address-space destruction
drop those references after the PTEs are removed.  Registered files and
buffers are released exactly once.  At most 16 rings and 64 poll requests per
ring bound kernel memory; page allocation is fallible (`-ENOMEM`, never a
panic).

## Deliberate limitations

* no `SQPOLL`/`IOPOLL`, no kernel polling thread, no worker offload;
* no linked/drained SQEs, no `IOSQE_ASYNC`, no cancellation or timeout SQEs;
* no `io_uring_enter` EXT_ARG timeout/sigmask and no `IORING_SETUP_*_TASKRUN`;
* no overflow CQEs (back-pressure instead), no provided-buffer selection;
* no registered-buffer page pinning;
* no `IORING_REGISTER_EVENTFD`, personalities, restrictions, files update or
  ring-fd registration;
* no batched multi-submit CQ ordering across async workers (all synchronous
  opcodes complete inside `io_uring_enter`);
* `POLL_ADD` is bounded to 64 per ring and cannot be cancelled individually.

These limits are part of the ABI contract reported by this implementation:
`io_uring_setup` does not advertise any feature that is not implemented.
glibc/GTK do not require io_uring; servers and runtimes that probe it get the
subset above rather than `-ENOSYS`.

## Tests

`make test-linux` builds `tests/linux/io_uring_probe.c` as a static glibc
binary and runs it in the same BIOS/QEMU boot as the rest of the ABI suite.
The probe uses raw `SYS_io_uring_*` syscalls and the ABI structures only (no
liburing) and checks:

* setup bounds, SQPOLL/IOPOLL/CQSIZE validation and `EFAULT` for a bad params
  pointer;
* SQ/CQ/SQE offsets, masks and entry counts;
* NOP `user_data`/result ordering for three SQEs;
* WRITEV then READV of real file data, including an explicit non-zero offset;
* FSYNC;
* `POLL_ADD` readiness on a pipe and `-EBADF` for an invalid fd;
* registered files surviving `close(fd)`, `IOSQE_FIXED_FILE`, unregister
  failure, registered `READ_FIXED`, and unregister failure;
* unknown opcode/flags, invalid fd, invalid enter flags and register opcodes;
* two threads calling `io_uring_enter` on one shared ring fd;
* fork-shared ring use, then `execve` of the same probe with the ring fd
  closed by `FD_CLOEXEC` and 20 fresh ring setups proving the slot was freed;
* 20 setup/close cycles, which exercises the bounded ring-slot/PMM teardown.

A standalone run is also available:

```sh
python3 tests/linux/io_uring_test.py
```

It boots the BIOS image, injects only the io_uring probe and prints the
`URING-*` markers plus `RESULT: PASS`.  The standalone script and the
`make test-linux` phase assert the same markers; neither test uses
`/dev/kvm` (QEMU TCG is the test bench).
