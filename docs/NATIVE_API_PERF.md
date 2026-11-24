# Native ABI performance: M1 vDSO clock and batched I/O

Status: measured on the `perfopt` branch (base `fbba89d5`) with QEMU TCG.
There is no `/dev/kvm` on this host, so every number is guest TSC time inside
QEMU's TCG emulator, not silicon time.  The host is shared (load average
20-30 on 4 vCPUs during these sessions), so absolute cycles/op drift by up to
3x between boots.  The before/after evidence below is therefore the
**within-boot** ratio of two workloads measured in the same guest, plus the
matched native-vs-Linux ratios already used by `docs/ABI_PERFORMANCE.md`.

This document records: the baseline, the M1 changes, the measured result, the
ranked backlog, and the explicit non-goals.  Nothing here claims KVM or
physical-hardware performance, io_uring parity, or a globally faster native
ABI.

## M1 result

Two additive, native-only changes were implemented and measured:

1. **vDSO version 2**: ring-3 monotonic and wall-clock nanoseconds, plus the
   task's real effective uid/gid (version 1 published zero).  The page keeps
   the PIT/RTC time source of `SYS_CLOCK_GETTIME`, so it agrees with the
   kernel clock instead of extrapolating the TSC (which runs ahead of lost
   PIT ticks under TCG host preemption).
2. **`SYS_READV` (78) / `SYS_WRITEV` (79)**: up to eight iovecs, one fd-table
   acquisition and one user-array copy per call, shared `read_open`/
   `write_open` dispatch with `SYS_READ`/`SYS_WRITE`.  The Linux
   `readv`/`writev` implementation and table are untouched.

Same-boot probe (`tests/abi/native_abi_probe.rs`, two executions per kernel,
minimum cycles/op, log `tests/abi/results/m1-abi3/candidate.log`):

| workload | baseline kernel | candidate kernel | effect |
|---|---:|---:|---|
| monotonic clock, vDSO path | 12348.6 cyc/op | 15.0 cyc/op | 823x |
| monotonic clock, trap path | 9374.2 cyc/op | 8074.5 cyc/op | control |
| **trap clock / vDSO clock** | **0.759** | **538.799** | ring 3 removes the trap |
| wall clock, vDSO path | n/a (no v2) | 39.6 cyc/op | new |
| wall clock, trap path | n/a | 3595.4 cyc/op | ~91x |
| 8x8 B memfd writes | 122608.8 cyc/op | 117541.8 cyc/op | control |
| `writev` 8x8 B memfd | n/a (ENOSYS) | 75717.2 cyc/op | **1.552x** vs 8 writes |
| 8x8 B memfd reads | 116772.0 cyc/op | 122711.9 cyc/op | control |
| `readv` 8x8 B memfd | n/a (ENOSYS) | 79259.8 cyc/op | **1.548x** vs 8 reads |

The baseline rows use the *same probe binary*: on a v1/vDSO-less kernel the
new calls return `ENOSYS` and the probe's wrappers execute the old path.  The
candidate boot also passes the probe's correctness checks: pid/uid/gid
agreement, non-decreasing ring-3 monotonic time, "not ahead of the PIT
source" and a 2 s lag bound, wall clock after 2020, iovec round-trips,
`EBADF` for a bad fd, `EINVAL` for >8 iovecs and a 0-byte `writev`.

Repeated gate runs bound the result rather than relying on one boot:
`tests/abi/results/gate2` and `tests/abi/results/final` measured a 15.9 and
45.9 cycles/op vDSO clock (trap ratio 572.5 and 48.7), 1.352 and 2.661x for
`writev`(8) on the memfd, and 1.601 and 1.582x for `readv`(8).  The honest
summary is: the ring-3 clock is 15-46 cycles/op versus thousands for the
trap (at least 48.7x in the worst observed boot), and the memfd batch is
1.35-2.66x for writes and 1.55-1.60x for reads.  The exact multiple depends
on host load because the trap side is what moves, not the ring-3 load.

The 4x64 B **pipe** rows are deliberately not a claim: a pipe write carries
per-chunk wakeup bookkeeping that dominates the saved traps, and the same
binary's pipe ratios moved 0.59-1.41 across boots while the memfd ratio was
1.35-2.66.  The API is generic, but the measured win is on low-cost
descriptors with small scatter/gather elements.  `poll16_empty` and
`getpid_uid_gid` were not changed in their timed path and moved with host
load; they are controls/noise, not claims.

## Baseline before M1

### Standard matched suite

`python3 tests/perf/run_bench.py --runs 2 --tag m1-base --no-build`
(logs `tests/perf/results/m1-base/run{1,2}.log`).  Two full boots; medians of
the per-op rate.  `linux/native > 1` means Linux is slower.

| workload | native cyc/op | linux cyc/op | linux/native |
|---|---:|---:|---:|
| getpid round-trip | 54.6 | 8076.0 | 147.9x |
| getppid round-trip | 694.6 | 5997.6 | 8.63x |
| open+close /tmp file | 318835.9 | 140513.2 | 0.441 |
| write 1 byte (/tmp, different APIs) | 199576.7 | 44107.2 | 0.221 |
| write 64 bytes (/tmp, different APIs) | 192253.7 | 55811.6 | 0.290 |
| read 1 byte (/tmp fd) | 6845.2 | 7039.2 | 1.028 |
| anonymous mmap 4 KiB | 194518.9 | 540261.9 | 2.78x |
| `sched_yield`, one task | 575689.3 | 568281.7 | 0.987 |
| `sched_yield`, two tasks | 185745259 | 208878973 | 1.125 |
| open+close /disk (ATA) | 414337953 | 332895152 | 0.803 |
| write 1 byte /disk (ATA) | 3852717013 | 3183744691 | 0.826 |
| read 64 bytes /disk (ATA) | 247270483 | 204265716 | 0.826 |

Linux-only probes: futex wake 4985.6, futex EAGAIN 16355.7,
`clock_gettime` 3658.8 cycles/op.

The `mmap32`/`touch32` rows are not ABI-comparable: the native `mmap` maps and
zeroes 32 MiB eagerly (1.18e9 cycles, 1229.6 cycles/page to touch), Linux
demand-faults (437949 cycles for the call, 195134.7 cycles/page).  They are
reported here as a backlog item, not a claim.

### Entry-point suite

`python3 tests/perf/run_fast.py --runs 2 --reps 2 --tag m1-base-fast
--no-build` (logs `tests/perf/results/m1-base-fast/`).  Minimum cycles/op over
repeated executions:

| workload | native | Linux counterpart | Linux cyc/op | linux/native |
|---|---:|---|---:|---:|
| getpid vDSO | 35.9 | getpid | 2249.1 | 62.6x |
| getpid raw v2 `syscall` | 6051.4 | getpid | 2249.1 | 0.372 |
| getpid lean `int 0x80` | 7979.6 | getpid | 2249.1 | 0.282 |
| getppid vDSO | 26.5 | getppid | 2223.1 | 83.8x |
| uptime vDSO | 31.2 | clock_gettime | 11579.2 | 371.1x |
| `ticks` rdtsc | 76.7 | rdtsc | 100.0 | 1.30x |
| read 1 byte raw v2 | 38572.5 | read 1 byte | 9287.6 | 0.241 |
| read 1 byte `int 0x80` | 10138.3 | read 1 byte | 9287.6 | 0.916 |
| `sched_yield` v2 | 564326.2 | sched_yield | 379545.8 | 0.673 |
| `sched_yield` `int 0x80` | 544619.1 | sched_yield | 379545.8 | 0.697 |

The baseline already had a trap-free vDSO for pid/ppid/uptime; the gap is
clock (no native high-resolution/wall-clock call), scatter/gather I/O, the
1-byte file read (4.15x behind Linux), and `sched_yield` (1.49x behind).
The last two are kernel/VFS/scheduler work outside M1's allowed file scope.

### After M1

`python3 tests/perf/run_fast.py --runs 2 --reps 2 --tag m1-opt-fast
--no-build` (logs `tests/perf/results/m1-opt-fast/`):

| workload | native | Linux counterpart | Linux cyc/op | linux/native |
|---|---:|---|---:|---:|
| getpid vDSO | 19.0 | getpid | 9586.5 | 505.8x |
| getpid raw v2 `syscall` | 5976.1 | getpid | 9586.5 | 1.604 |
| getpid lean `int 0x80` | 22086.4 | getpid | 9586.5 | 0.434 |
| getppid vDSO | 33.3 | getppid | 7518.4 | 225.6x |
| uptime vDSO | 29.7 | clock_gettime | 10215.5 | 344.0x |
| `ticks` rdtsc | 86.8 | rdtsc | 161.4 | 1.86x |
| read 1 byte raw v2 | 6533.4 | read 1 byte | 3962.4 | 0.606 |
| `sched_yield` v2 | 616069.7 | sched_yield | 613942.1 | 0.997 |

The absolute Linux trap cost differs from the baseline session (2.2k vs 9.6k
cycles for `getpid`) because the host was under different load, so the
`linux/native` column is not a cross-session comparison.  The stable fact is
the native vDSO cost: 19-36 cycles/op for pid/ppid/uptime across both
sessions, versus thousands of cycles for any trap.  `read 1 byte` and
`sched_yield` remain outside M1's file scope; their movement between sessions
is host noise, not an M1 effect.

Standard-suite candidate medians (`tests/perf/results/m1-opt/`) and the
native/Linux ratio next to the baseline ratio:

| workload | baseline native/Linux | after native/Linux |
|---|---:|---:|
| getpid | 147.9x | 448.7x |
| getppid | 8.63x | 432.2x |
| open+close /tmp | 0.441 | 1.129 |
| write 1 byte /tmp (different APIs) | 0.221 | 0.252 |
| read 1 byte /tmp fd | 1.028 | 1.393 |
| anonymous mmap 4 KiB | 2.777x | 2.919x |
| `sched_yield`, one task | 0.987 | 0.996 |

These ratios are medians of two boots and the host moved the Linux side by
up to 3x; the table is evidence that the tree still runs and that no row
collapsed, not a per-row performance claim.  The within-boot probe and the
entry-point table above are the controlled evidence.



## Implemented APIs

### vDSO v2 layout

```c
struct NativeVdso {             // 120 bytes of the 4 KiB page
    u64 magic_version;          // 0x0000_0002_4653_5246 ("FRSF", v2)
    u32 pid, ppid, uid, gid;    // uid/gid = effective cred
    u64 uptime_ms;              // PIT ms
    u64 ticks;                  // PIT ticks (HZ=1000)
    u64 tsc_hz;
    u64 tsc_at_update;
    u64 mono_ns_at_update;      // PIT ms * 1e6 at last refresh
    u64 real_ns_at_update;      // RTC ms * 1e6 at last refresh
    u64 _reserved[6];
};
```

`user::vdso_refresh()` runs on every native context switch (the existing
call site in `linux::set_kernel_stack`) and resolves the page through the
task's page tables, so pid reuse cannot alias a freed page.  The wrapper
functions in `user/userlib.rs` validate the magic and fall back to
`SYS_GETPID`/`SYS_UPTIME`/`SYS_TICKS`/`SYS_CLOCK_GETTIME` for v1 pages.
The clock values are snapshots: between switches they lag by at most a
scheduling quantum, and they never run ahead of the kernel's PIT clock.
`tsc_at_update`/`tsc_hz` remain published for callers that choose to
extrapolate, but `userlib` does not (TCG host pauses make the TSC advance
while PIT ticks are lost).

### Native syscalls 77-79

```
77 clock_gettime(clockid, timespec*)   clockid 0=realtime, 1=monotonic
78 readv(fd, iovec*, count)            count <= 8, len <= 1 MiB each
79 writev(fd, iovec*, count)           count <= 8, len <= 1 MiB each
```

`struct timespec` and `struct iovec` are 16 bytes with 64-bit fields.
`readv` stops at the first short read; `writev` writes each iovec to
completion unless an error occurs.  The range of every iovec is validated
against the native user window before any data moves (zero-length iovecs
accept any base).  Both calls acquire the descriptor table once and use the
same `read_open`/`write_open` helpers as `SYS_READ`/`SYS_WRITE`; the
implicit console (`fd 0/1/2` with no table) keeps its old behavior.  The
Linux ABI's own table and `sys_readv`/`sys_writev` are unchanged.

## Why these two

| candidate | expected gain | risk | M1 decision |
|---|---|---|---|
| vDSO clock / uid / gid | huge for `clock_gettime` loops, no new kernel state | low: read-only page, existing refresh path | **implemented** |
| native readv/writev | moderate for small scatter/gather, one trap + one fd lookup | low: additive, validates pointers, no VFS change | **implemented** |
| batch poll copy-in/out | moderate for many fds | low: internal to `sys_poll` | next |
| registered fds | moderate for open/read loops | medium: descriptor lifetime/refcount rules | backlog |
| page-cache zero-copy read/write/sendfile | high for file/network throughput | high: page pinning, COW, ownership | backlog |
| completion ring (io_uring-like) | high for many small I/O | high: shared rings, mmap, security, teardown | backlog, not M1 |
| batched mmap / lazy 32 MiB | high for the `mmap32` row | high: COW/refcounts, fault path | backlog |
| process handles (pidfd-like) | correctness, not speed | medium | backlog |
| vDSO CPU time (`CLOCK_PROCESS_CPUTIME`) | small | low | backlog |

## Backlog (ranked)

1. **Batch `SYS_POLL` copies.**  `sys_poll` copies one 8-byte `pollfd` per
   iteration and writes `revents` one at a time.  Copy the array once into a
   bounded stack buffer, evaluate, and copy back once.  No ABI change; the
   `poll16_empty` baseline shows 88k cycles/op, so the fixed cost is visible.
2. **Registered descriptors.**  Add a native handle table mapping a small
   `u32` handle to a stable `OpenFile` reference, so tight loops skip
   `acquire/put` per call.  Security: handles are per-task, generation-tagged,
   and revoked on close/exit; Linux ABI fds stay untouched.
3. **File page cache + zero-copy.**  A file-backed page cache already exists
   on another workstream; the native API should map cache pages directly and
   add a `sendfile`-style call without copying through a 512-byte stack
   buffer.  Requires ownership/COW rules and must not alias writable user
   mappings.
4. **Completion ring.**  A native submission/completion ring for pipe/socket/
   file read-write batches.  It must be an explicit native ABI, not an
   io_uring emulation; shared-ring validation, teardown and per-task limits
   are unresolved.  Do not claim io_uring parity.
5. **mmap batching / demand paging for native.**  The standard suite shows
   eager native 32 MiB mapping at 1.18e9 cycles vs Linux's 437949.  A native
   `mmap` with lazy population needs a page-fault path for native tasks and
   COW bookkeeping; it is much larger than M1.
6. **CPU-time vDSO.**  Publish `cpu_ticks` alongside `ticks` and refresh it
   on the switch path; useful for `ps`/profilers, low risk, low gain.
7. **Process handles.**  Stable `u32` process handles for wait/kill/status,
   avoiding pid reuse.  Correctness/security item, not a throughput win.
8. **Native `fork`/threads.**  Explicitly out of scope; the process model
   remains spawn/exec with the Linux ABI separate.

## Non-goals

* No KVM, hardware, or "native is globally faster than Linux" claim.  The
  numbers are TCG guest TSC ticks with a shared host.
* No io_uring parity, no completion ring in M1, no registered fds in M1.
* No page-cache or zero-copy change in M1 (VFS/page-cache files were out of
  scope for this worktree).
* No native `fork`, no native threads, no signal changes.
* No Linux ABI semantic change: syscalls 77-79 exist only in the native
  dispatch table; Linux `readv`/`writev`/`clock_gettime` are untouched.
* No security-audit claim: iovec ranges are validated and the probe checks
  the error paths, but this is not a fuzzing or audit result.

## Reproduction

```sh
export PATH=$HOME/.cargo/bin:$PATH
make -j4
# Feature gate + correctness + within-boot before/after (2 boots):
python3 tests/abi/abi_perf_test.py --no-build --reps 2 \
    --baseline-kernel /path/to/base/kernel.bin --tag m1-abi
# Standard matched suite, same kernel.  Use two directories and compare.py:
python3 tests/perf/run_bench.py --runs 2 --tag m1-opt
python3 tests/perf/compare.py tests/perf/results/m1-base \
                              tests/perf/results/m1-opt --label m1-opt
# Entry-point suite:
python3 tests/perf/run_fast.py --runs 2 --reps 2 --tag m1-opt-fast
```

`make test-abi-perf` runs the probe without a baseline kernel and enforces
the correctness checks plus the clock/writev/readv thresholds.  Set
`BASE_KERNEL=/path/to/pre-m1/kernel.bin` to include the before/after table.

Logs committed with this milestone:

* `tests/abi/results/m1-abi3/baseline.log`,
  `tests/abi/results/m1-abi3/candidate.log`,
  `tests/abi/results/m1-abi3/summary.{md,json}`
* `tests/abi/results/gate2/` and `tests/abi/results/final/` (repeated
  candidate-only and two-kernel `make test-abi-perf` gates)
* `tests/perf/results/m1-base/` (2 standard baseline boots)
* `tests/perf/results/m1-base-fast/` (entry-point baseline)
* `tests/perf/results/m1-opt/` (2 standard candidate boots)
* `tests/perf/results/m1-opt-fast/` (entry-point candidate)

## Phase 0 follow-up: native file/memfd/unix chunk sizes

Status: implemented and measured on QEMU/TCG (branch `perf-ipc`, base
`e86a641f`).  Numbers below are guest TSC cycles; the shared host moves them
by 2-4x between boots, so use the paired ratio, not the absolute value.

Changes in `kernel/src/syscall.rs`:

* `SYS_READ` on a regular file or memfd returns up to **64 KiB** instead of
  512 B / 2 KiB.  The VFS/page-cache path is still walked in 4 KiB chunks, so
  this is one syscall and no large kernel heap buffer.
* `SYS_WRITE` on a regular file or memfd materialises up to **64 KiB** in one
  VFS/mount write (one FFS2 COW transaction for a 64 KiB write instead of 32).
  The buffer is heap-backed only above 2 KiB and reused across chunks.
* Native AF_UNIX writes use one 64 KiB segment per chunk instead of 2 KiB.
* Native pipe scratch buffers are 4 KiB on both read and write.

The first implementation used a 1 MiB write buffer.  It was measured slower
than 64 KiB because the kernel heap serves a 1 MiB request from the
contiguous-page path (256 pages per syscall); the A/B environment is recorded
in `docs/PIPE_WAITQ.md`.  64 KiB still removes 32 of 33 commits for a 64 KiB
FFS2 write and keeps the heap request at 16 pages.

Matched probe: `tests/perf/ipc_native_probe.rs` + `tests/perf/ipc_perf.py`.
Campaign `ipc-native-ab5` (5 alternating boots) measured 3.49x for the 1 MiB
read and 2.81x for the 1 MiB write, but the host drifted enough that a later
3-boot campaign (`ipc-pair3`) put the same rows at 2.48x and 0.58x.  The stable
evidence is the within-boot pair, where the same 64 KiB payload is moved with
one large request and with the old pattern:

| workload (64 KiB payload) | baseline median | candidate median | advantage |
|---|---:|---:|---:|
| one 64 KiB read request (loop) | 4,873,066 | 2,946,244 | 1.65x |
| 128 x 512 B reads | 4,779,564 | 5,535,422 | control |
| one 64 KiB write request | 5,860,300 | 3,814,386 | 1.54x |
| 32 x 2 KiB writes | 4,820,010 | 5,869,734 | control |
| 1 MiB single write (memfs growth) | 244,061,070 | 418,885,466 | 0.58x gap |
| 4 KiB pipe write+read x2000 | 8,985,021,496 | 4,404,794,900 | 2.04x |

Within one kernel the large/small ratio moves from 0.98/0.82 (baseline) to
1.88/1.54 (candidate), which isolates the request size from host speed.  The
1 MiB memfs write is slower on the candidate because growing a memfs node from
0 to 1 MiB dominates and 16 larger chunks do not reduce that copy work; it
remains a documented gap, not a claim.  FFS2's gain is the commit count (one
COW transaction per 64 KiB instead of 32); it was not re-measured on ATA here.

Remaining gaps: the native `SYS_READ` still returns a short read at 64 KiB
(callers must loop), writes still start a new FFS2 transaction per 64 KiB
until the storage stream lands writeback, and memfd writes have no batching
win.  The native VM still has no page-cache mapping path, so the 4 KiB copy
through kernel memory remains.
