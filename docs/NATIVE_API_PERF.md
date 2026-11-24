# Native ABI performance: M1 vDSO clock + batched I/O, M2 registered poll

Status: M1 measured on the `perfopt` branch (base `fbba89d5`); M2 measured on
`perf2` (base `d1363310` merged with `79b97b20`) with QEMU TCG.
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

## M2 result

Two further additive, native-only changes were measured on `perf2`:

1. **vDSO version 3**: the page publishes a PIT/RTC-anchored TSC rate instead
   of a frozen PIT snapshot.  Ring 3 computes `anchor + dt_tsc * rate * slew`;
   the anchor is refreshed on every context switch and every native
   time/identity syscall (at most once per 2 ms), and the elapsed interval is
   scaled by the *previous* slew so a refresh cannot step the clock
   backwards.  The slew is a bounded PIT-vs-TSC correction (+/-50 %, 2 % per
   sample) and the anchor is capped at `pit + 100 ms` without ever regressing.
   A ring-3-only program that exhausts the 100 ms window takes one
   `SYS_CLOCK_GETTIME` trap, which re-anchors the page, instead of reading a
   frozen clock.  `SYS_CLOCK_GETTIME` now returns the same sub-millisecond
   value as the ring-3 wrapper.
2. **Registered poll sets, native syscalls 80-82**: `pollset_register` copies
   1..=64 `pollfd` entries once, validates each descriptor, takes a reference
   on its open-file description and returns a per-address-space handle.
   `pollset_wait` evaluates the pinned descriptions without a per-descriptor
   fd-table lookup or refcount pair; `close`/`dup2` invalidate the affected
   entry and drop its pin, and a reused descriptor number stays `POLLNVAL`.
   `pollset_free`, `exec` and task exit release the pins.  `SYS_POLL` also
   snapshots its array once at entry instead of walking user pages per fd.

Same-boot probe (`tests/abi/native_abi_probe.rs`, two executions per kernel,
paired per-iteration minima of 1,000-5,000 samples; logs
`tests/abi/results/m2-final4/`).  The baseline kernel is the pre-M2 tree (M1
included: vDSO v2 and readv/writev), so the delta is exactly M2:

| workload | baseline kernel | candidate kernel | effect |
|---|---:|---:|---|
| monotonic clock, vDSO path | 3890.5 cyc/op | 675.8 cyc/op | v3 extrapolated clock |
| monotonic clock, trap path | 19959.9 cyc/op | 10128.7 cyc/op | seqlock + re-anchor |
| **trap clock / vDSO clock** | **5.130** | **14.988** | gate is >= 3 |
| `poll(16)` empty pipes | 17076.0 cyc/op | 18890.0 cyc/op | snapshot path, host drift |
| registered poll(16) | 17116.0 cyc/op (fallback `SYS_POLL`) | 12228.0 cyc/op | **1.545x** vs `SYS_POLL`; 1.40x vs baseline `poll(16)` |
| `poll(64)` memfd descriptors | 55302.0 cyc/op | 42298.0 cyc/op | snapshot path |
| registered poll(64) | 55052.0 cyc/op (fallback `SYS_POLL`) | 22934.0 cyc/op | **1.844x** vs `SYS_POLL`; 2.41x vs baseline `poll(64)` |
| 8x8 B memfd writes | 26716.0 cyc/op | 26474.0 cyc/op | control |
| `writev` 8x8 B memfd | 15288.0 cyc/op | 14242.0 cyc/op | **1.859x** vs 8 writes (candidate) |
| 8x8 B memfd reads | 29780.0 cyc/op | 31084.0 cyc/op | control |
| `readv` 8x8 B memfd | 18998.0 cyc/op | 18640.0 cyc/op | **1.668x** vs 8 reads (candidate) |

The clock numbers show the ring-3 path is 15x cheaper than the trap in the
same boot (5.13x on the baseline v2 snapshot); the absolute rows move with
host load, so the within-boot ratio is the claim, not the cross-kernel
multiple.  The trap path pays the seqlock reads and the re-anchor but stays
an order of magnitude slower than ring 3.  Resolution is real: the 64
back-to-back reads saw a minimum positive delta of 54 and 38 ns with zero
frozen deltas, and a 3 ms busy wait advanced the clock by 3.18 ms (a second
sample overshot to 37.8 ms because the host preempted the guest; the
extrapolation cap bounds it).

The registered-poll win is 1.545x on 16 empty pipes and 1.844x on 64 cheap
memfd descriptions; earlier boots measured 1.31-1.59x and 1.28-1.85x.  The
baseline kernel cannot run the API, so its registered row is the same
`SYS_POLL` fallback (ratio ~1.0) and the two-kernel table above is the M2
before/after.  The `SYS_POLL` snapshot itself is not a throughput claim at
16 fds (the object fits in one 128-byte chunk either way); it removes O(nfds)
user copies for large arrays and for every wakeup of a blocking poll.

Correctness evidence in the same boots: 90 `ABI-CHECK ... ok` lines and zero
failures per candidate boot, covering the v3 seqlock/rate/cap fields,
non-decreasing ring-3 reads, sub-millisecond resolution, extrapolation over a
busy wait, trap agreement, wall clock after 2020, and the poll-set matrix:
readiness equal to `SYS_POLL`, `POLLNVAL` after close, no following of a
reused descriptor number, pin release on close and on free (a closed
registered write end still gives its peer HUP), invalid handles, short output
arrays, `EINVAL` at 65 descriptors, `EINVAL` for zero descriptors or nonzero
flags, `ENOMEM` at the fifth set, `EBADF` for a bad descriptor, spawn
isolation and `exec` teardown.

Bounds and non-claims: four registered sets per process, at most 64
descriptors each; a pinned description stays alive until the descriptor is
closed (entry invalidated, pin dropped), the set is freed, or the address
space is destroyed.  This is level-triggered readiness polling like
`poll(2)`, not epoll: no edge-triggered or one-shot registration, no fd
inheritance by `spawn`, no fully ring-3 registration.  The vDSO is refreshed
by the scheduler and by native time/identity syscalls; a task that makes no
such call pays one clock trap per 100 ms.  All absolute numbers are QEMU TCG
guest TSC ticks on a shared host and drift by 2-3x between boots; none of
this is a hardware, KVM or Linux-parity claim.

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

### vDSO v2 layout (M1; superseded by v3)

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

### vDSO v3 layout (M2)

Version 3 keeps every v2 offset and adds a seqlock plus the rate fields:

```c
struct NativeVdso {             // 160 bytes of the 4 KiB page
    u64 magic_version;          // 0x0000_0003_4653_5246 ("FRSF", v3)
    u32 pid, ppid, uid, gid;
    u64 uptime_ms;              // raw PIT ms at the refresh
    u64 ticks;                  // PIT ticks (HZ=1000)
    u64 tsc_hz;
    u64 tsc_at_update;
    u64 mono_ns_at_update;      // monotonic anchor
    u64 real_ns_at_update;      // wall-clock anchor
    u64 pit_ns_at_update;       // PIT ns diagnostic
    u64 ns_per_tsc_q32;         // Q32 ns per TSC tick
    u64 slew_q32;               // Q32 rate multiplier
    i64 slew_ppm;               // signed correction (diagnostic)
    u64 extrap_max_ns;          // 100 ms ring-3 window
    u64 lead_max_ns;            // 100 ms anchor-vs-PIT target
    u64 seq;                    // seqlock, odd while writing
    u64 _reserved[4];
};
```

`mono_ns = anchor + ((rdtsc - tsc_at_update) * rate * slew >> 64)`; the
kernel uses the same formula for `SYS_CLOCK_GETTIME` after re-anchoring.
`seq` is checked before and after the field reads and retried, so a context
switch cannot expose a torn anchor/rate pair.  The writer disables
interrupts around the update, so two refreshes cannot interleave.  A v3 page
is not required by userlib: v2 snapshots and v1 pid/ppid/uid/gid remain
readable, and an unknown magic falls back to the trap.

### Native syscalls 77-82

```
77 clock_gettime(clockid, timespec*)   clockid 0=realtime, 1=monotonic
78 readv(fd, iovec*, count)            count <= 8, len <= 1 MiB each
79 writev(fd, iovec*, count)           count <= 8, len <= 1 MiB each
80 pollset_register(pollfd*, n, flags)  n <= 64, flags = 0
81 pollset_wait(handle, u16*, n, ms)    revents per registered entry
82 pollset_free(handle)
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
| batch poll copy-in/out | moderate for many fds | low: internal to `sys_poll` | **implemented (M2)** |
| registered fds + batched poll | moderate for repeated waits | medium: descriptor lifetime/refcount rules | **implemented (M2)** |
| vDSO TSC extrapolation | sub-ms clock without a trap | medium: monotonicity and TCG drift | **implemented (M2)** |
| page-cache zero-copy read/write/sendfile | high for file/network throughput | high: page pinning, COW, ownership | backlog |
| completion ring (io_uring-like) | high for many small I/O | high: shared rings, mmap, security, teardown | backlog, not M1 |
| batched mmap / lazy 32 MiB | high for the `mmap32` row | high: COW/refcounts, fault path | backlog |
| process handles (pidfd-like) | correctness, not speed | medium | backlog |
| vDSO CPU time (`CLOCK_PROCESS_CPUTIME`) | small | low | backlog |

## Backlog (ranked)

1. **File page cache + zero-copy.**  A file-backed page cache already exists
   on another workstream; the native API should map cache pages directly and
   add a `sendfile`-style call without copying through a 512-byte stack
   buffer.  Requires ownership/COW rules and must not alias writable user
   mappings.
2. **Completion ring.**  A native submission/completion ring for pipe/socket/
   file read-write batches.  It must be an explicit native ABI, not an
   io_uring emulation; shared-ring validation, teardown and per-task limits
   are unresolved.  Do not claim io_uring parity.
3. **mmap batching / demand paging for native.**  The standard suite shows
   eager native 32 MiB mapping at 1.18e9 cycles vs Linux's 437949.  A native
   `mmap` with lazy population needs a page-fault path for native tasks and
   COW bookkeeping; it is much larger than M1.
4. **CPU-time vDSO.**  Publish `cpu_ticks` alongside `ticks` and refresh it
   on the switch path; useful for `ps`/profilers, low risk, low gain.
5. **Process handles.**  Stable `u32` process handles for wait/kill/status,
   avoiding pid reuse.  Correctness/security item, not a throughput win.
6. **Native `fork`/threads.**  Explicitly out of scope; the process model
   remains spawn/exec with the Linux ABI separate.

## Non-goals

* No KVM, hardware, or "native is globally faster than Linux" claim.  The
  numbers are TCG guest TSC ticks with a shared host.
* No io_uring parity and no completion ring.  Registered poll sets are
  level-triggered readiness only (no edge-triggered/one-shot/epoll parity).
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
