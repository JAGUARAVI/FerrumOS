# Pipe wait queues (P8 / O5)

## Problem

`kernel/src/linux.rs` blocked pipe readers and writers with `block_ticks(2)`
and relied on the timer to retry.  That made one-byte pipe ping-pong cost two
PIT deadlines per round trip (about 4 ms) and made `/bin/sh` pipelines sleep in
2 ms quanta.  `kernel/src/pipe.rs` tracked reader/writer counts but had no way
to wake a blocked task.

## Design

`Pipe` (heap-allocated, 16 pipes, `MAX_PIPES`) owns two fixed waiter arrays:

* `read_waiters`
* `write_waiters`

Each array has `MAX_WAITERS = 8` entries storing `task slot + 1`, so the
kernel never allocates for a waiter and a user cannot grow kernel memory by
queueing waiters.  A task beyond the bound falls back to a 1 ms timed retry,
not to an untracked sleep.

`pipe::prepare_wait(id, read, slot, deadline)` performs the readiness test and
the registration under `PIPE_LOCK`, then marks the current task
`TASK_SLEEPING` with the deadline **before releasing the lock**.  Therefore a
writer/reader that observes the registration is guaranteed to observe
`TASK_SLEEPING`, and a wakeup cannot be lost between "pipe empty/full" and
"task on the queue".  The caller only has to call `sched::schedule()`.

Wake paths:

| event | wake |
|---|---|
| `pipe::write` stored bytes | all read waiters |
| `pipe::read` consumed bytes | all write waiters |
| last reader closes | all write waiters (EPIPE/SIGPIPE) |
| last writer closes | all read waiters (EOF) |
| pipe destroyed | both queues |

Data-path wakes drop `PIPE_LOCK` first, then call `sched::wake_task_slot()`,
which takes `SCHED_LOCK`.  Descriptor teardown can run underneath `SCHED_LOCK`
(`kill`, `kill_threads`, `finalize_reap`), so close wakes use
`sched::defer_wake()`; the scheduler drains the per-task marks from
`on_tick()` and from the top of `schedule()`, outside the scheduler lock.  This
keeps the lock order one-way (scheduler -> pipe for teardown, pipe -> scheduler
only after releasing the pipe lock).

Every teardown path calls `pipe::forget_task(slot)` next to
`linux::futex_forget_task`, so a recycled task slot cannot inherit a stale
waiter entry.

`O_NONBLOCK` is checked before registering (unchanged `EAGAIN`), and pipe
readiness for `poll`/`select`/`epoll` still comes from the same count/writer
checks.  PTY and AF_UNIX keep their existing wait paths.

### Baseline switch

`pipewait legacy` selects the historical `block_ticks(2)` loop at runtime;
`pipewait waitq` selects the waiter path.  Both paths run in the same boot,
with the same binary and image, which removes image/boot variance from the
comparison.  The default is `waitq`.

## Benchmark

Probe: `tests/perf/pipe_waitq.c`, harness: `tests/perf/pipe_waitq_bench.py`.
It injects a static glibc binary into a copy of `build/ferrumfs.img`, boots
`build/ferrum-bios.img` under QEMU/TCG, runs the correctness gate, then runs
both modes in alternating order.

Workloads:

* **latency**: parent writes one byte, child reads it and writes one byte back,
  through two pipes, 500 measured round trips after 20 warmups; per-iteration
  `rdtsc`, TSC calibrated against `CLOCK_MONOTONIC`.
* **throughput**: 4 MiB in 64 KiB writes through one pipe with one reader,
  timed until the reader sends its completion byte.

Command:

```sh
export PATH=$HOME/.cargo/bin:$PATH
make -j4
python3 tests/perf/pipe_waitq_bench.py --runs 5 --lat 500 --thr 4194304 \
    --tag final
# or: make bench-pipe
```

Host/toolchain: Linux 7.0.0-1012-aws, Intel Xeon Platinum 8259CL 2.50 GHz,
4 vCPU, QEMU 8.2.2, TCG (`-M pc -cpu max -m 1024 -smp 1`), FerrumOS at
`4dbd38ee` + this change.

Primary sample, 5 alternating runs,
`tests/perf/results/pipe-waitq-final/`:

| mode | run | n | median us | min us | p90 us | max us |
|---|---|---|---|---|---|---|
| waitq | 0 | 500 | 181 | 87 | 253 | 694 |
| legacy | 0 | 500 | 2004 | 314 | 2149 | 4967 |
| legacy | 1 | 500 | 2015 | 1080 | 2115 | 4277 |
| waitq | 1 | 500 | 169 | 141 | 238 | 2485 |
| waitq | 2 | 500 | 166 | 126 | 324 | 1711 |
| legacy | 2 | 500 | 2003 | 1207 | 2023 | 8011 |
| legacy | 3 | 500 | 2050 | 533 | 2084 | 4440 |
| waitq | 3 | 500 | 174 | 139 | 243 | 3044 |
| waitq | 4 | 500 | 178 | 151 | 836 | 2967 |
| legacy | 4 | 500 | 1885 | 306 | 1964 | 3775 |

Across-run median of per-run medians: **waitq 174 us**, **legacy 2004 us**,
about **11.5x** lower latency.  The waitq medians are tightly grouped
(166-181 us); the occasional p90/max spike is TCG host scheduling, not a
per-iteration sleep.  The legacy minimum (306 us) happens when the peer's
2 ms tick was already due, so the median/range are both reported rather than
a best-case number.

Throughput in the same boot:

| mode | run | bytes | us | MiB/s |
|---|---|---|---|---|
| waitq | 0 | 4194304 | 761000 | 5.256 |
| legacy | 0 | 4194304 | 2056000 | 1.946 |
| legacy | 1 | 4194304 | 2173000 | 1.841 |
| waitq | 1 | 4194304 | 660000 | 6.061 |
| waitq | 2 | 4194304 | 432000 | 9.259 |
| legacy | 2 | 4194304 | 2051000 | 1.950 |
| legacy | 3 | 4194304 | 2055000 | 1.946 |
| waitq | 3 | 4194304 | 466000 | 8.584 |
| waitq | 4 | 4194304 | 448000 | 8.929 |
| legacy | 4 | 4194304 | 2050000 | 1.951 |

Median throughput: **waitq 8.584 MiB/s**, **legacy 1.946 MiB/s**, about
**4.4x**.  Waitq throughput varied 5.26-9.26 MiB/s across runs while legacy
stayed at 1.84-1.95 MiB/s (it is pinned to the 2 ms tick); the slowest waitq
run is still ~2.7x legacy, so there is no throughput regression.

An earlier 3-run sample (`tests/perf/results/pipe-waitq-2026-11-22/`) gave
waitq 140 us vs legacy 2003 us (14.3x) and 9.456 vs 1.951 MiB/s (4.85x); both
samples are committed so the claim does not depend on one lucky boot.

The gate run (in the same harness) covers four blocked readers woken by one
writer, four blocked writers woken by reader space, blocked-reader EOF on
close, blocked-writer EPIPE on reader close, `O_NONBLOCK` `EAGAIN` on
empty/full pipes, and `poll`/`select` readiness plus `POLLHUP`.

## Tests run

* `make test` (BIOS + UEFI, 12/12 each)
* `make test-linux` (ABI + IPC), `tests/linux/process_test.py`,
  `tests/linux/dash_test.py`
* `make test-threads`, `make test-fs`, `make test-ffs2-rw`
* `make test-usb-storage`, `make test-browser`, `make test-nativejs`,
  `make test-dom`, `make test-net-sockets`
* `tests/smp/smp_test.py` BIOS `-smp 1/2/4` and UEFI `-smp 4`
* `make test-pipe` / the full harness above

## Remaining gaps

* Poll/select/epoll blocking still poll on their own 2 ms tick; pipe readiness
  values are correct but wakeups are not event-driven yet.  Edge-triggered
  epoll is not implemented in this ABI.
* PTY master/slave and AF_UNIX still use their own timed loops; they were not
  converted to wait queues in this milestone.
* The bounded waiter arrays hold 8 readers and 8 writers per pipe; excess
  waiters fall back to a 1 ms timed retry.
* Blocking pipe waits keep the existing 60 s syscall deadline and return
  `EAGAIN` on expiry, rather than blocking indefinitely as Linux would.
* An extra benchmark boot at `-smp 4` exposed a pre-existing Linux-task
  crash (`#PF` in static glibc `memcpy`, `cr2=0x328`) in both the unmodified
  `4dbd38e` kernel and this change (2/3 boots each).  Linux tasks are pinned to
  the BSP and the required SMP suite (`smp_test.py`) passes; this is not a
  regression from the pipe work, but a Linux-ABI-on-SMP gap worth fixing
  separately.

## Phase 0: slice-copied rings, batched copies and pipe-backed epoll

Status: implemented and measured on QEMU/TCG.  This section extends the wait
queue design above; the queue and waiter code is unchanged.

### Ring copies

`pipe::ring_write`/`ring_read` (kernel/src/pipe.rs) copy each contiguous run of
the 4 KiB ring with `copy_from_slice`, wrapping at the boundary, instead of one
byte per loop iteration.  The native and Linux pipe paths now use a 4 KiB
scratch buffer (`PIPE_SIZE`) rather than 256/512 bytes, so a full ring crosses
the syscall boundary in one copy.  PTY reads, canonical line flush and
slave-to-master output use slice copies too; ONLCR expansion keeps the exact
previous CRLF/drop rule.

AF_UNIX needed no ring change on this base: an endpoint already stores a
`Vec<u8>` per `Segment` and copies with `to_vec`/`write_user`, so there is no
byte-at-a-time loop in `unix_socket.rs`.  The native AF_UNIX write chunk was
raised from 2 KiB to 64 KiB (one segment per write) because 2 KiB chunks turned
a 1 MiB write into 512 queued segments, beyond the 64-segment bound.

### Batched user copies

* `poll(2)`: one `copy_from_user` and one `write_user` per 64 `pollfd`
  entries (512 bytes), instead of two copies per descriptor.  The native
  `SYS_POLL` path does the same and hoists the fd-table lookup out of the loop.
* `mincore(2)`: fills a 512-byte result batch and copies it once; a 4 MiB
  range is eight user copies instead of 1,024.
* `epoll_wait`: events are serialized into a 16-entry stack buffer and copied
  once per wait instead of one 12-byte `write_user` per event.
* `getdents64`: entries are serialized straight into the 2 KiB return buffer.
  The old path built `Vec<(Vec<u8>, u64, u8)>` of every entry (one allocation
  per name) on every call and then skipped `offset` entries, so a 500-entry
  directory cost ~1,500 allocations per enumeration.

### Pipe-backed epoll waits

`Epoll` now carries a 16-bit `hot` bitmap.  Entries ready at the previous wait
are polled first; once `maxevents` results are collected the cold entries are
not polled at all.  This is purely local state, so level/edge/one-shot
semantics are the same as before.

When a wait would block and every armed entry is a pipe read/write end,
`epoll_wait` calls `pipe::arm_pipes`: under `PIPE_LOCK` it tests all watched
endpoints, registers the task in each bounded waiter array, and publishes
`TASK_SLEEPING` before releasing the lock.  A writer/reader/close therefore
cannot lose the wakeup.  The task sleeps until data, space, EOF or the epoll
deadline, then rescans.  This removes the 2 ms timer from the common shell and
browser case.  Mixed epoll sets (signalfd, timerfd, sockets, PTYs) keep the
2 ms timer path; all-pipe sets whose waiter arrays are full fall back to a 1 ms
retry.

An edge that has already been delivered keeps the entry out of the watch set
until a scan observes `rev == 0`; without that, an undrained EPOLLET pipe would
wake the waiter immediately forever.  The ABI's edge model is a change in the
readiness snapshot, not a source-side event queue; `tests/linux/ipc.c` asserts
that model explicitly.

### Measured

`tests/perf/ipc_perf.py` builds one native probe and one static glibc probe,
boots the same disk image on a baseline and a candidate kernel, and reports
median cycles over alternating boots.  All numbers are QEMU/TCG guest TSC
cycles on the shared 4-vCPU host; absolute values move with host load, so only
the baseline/candidate ratio in the same campaign is meaningful.

Campaign `ipc-native-ab5` (5 boots per kernel, native probe only):

| row | baseline median | candidate median | candidate advantage |
|---|---:|---:|---:|
| 4 KiB pipe write+read x2000 | 8,817,436,022 | 4,363,307,256 | 2.02x |
| 1 MiB /tmp read (64 KiB requests) | 578,607,230 | 165,861,972 | 3.49x |
| 1 MiB /tmp write (one request) | 547,852,400 | 194,772,588 | 2.81x |
| 1 MiB memfd read | 372,170,286 | 197,168,112 | 1.89x |
| 1 MiB memfd write | 202,338,924 | 403,291,680 | 0.50x (noisy) |

The memfd-write row is not a claim: its per-boot samples ranged 50-764 M
cycles on the candidate and 68-590 M on the baseline, so the median flips with
host load.  The file rows and the within-boot 64 KiB-request/2 KiB-pattern pair
are the evidence for the chunk change.

Campaign `ipc-pair3` (3 boots per kernel, native probe only) adds a within-boot
control: the same 64 KiB payload is moved once through a large request and once
through the old small-request pattern, so host speed cancels.

| 64 KiB payload | baseline | candidate | candidate vs baseline |
|---|---:|---:|---:|
| read with one 64 KiB request (loop until full) | 4,873,066 | 2,946,244 | 1.65x |
| read as 128 x 512 B | 4,779,564 | 5,535,422 | 0.86x (control) |
| write with one 64 KiB request | 5,860,300 | 3,814,386 | 1.54x |
| write as 32 x 2 KiB | 4,820,010 | 5,869,734 | 0.82x (control) |
| 1 MiB single write (memfs growth included) | 244,061,070 | 418,885,466 | 0.58x (gap) |

Within one kernel, the large/small ratio is 0.98 (read) and 0.82 (write) on the
baseline and 1.88 / 1.54 on the candidate: the request size is what changed.
The 1 MiB row is a known gap: on memfs the node grows from 0 to 1 MiB and the
copy-on-grow work dominates; the candidate's 16 x 64 KiB chunks do not reduce
that work, and the row stays slower.  A 64 KiB write, which is the FFS2
transaction granularity that matters, is faster.  The FFS2 commit count itself
is structural (one mount write per 64 KiB instead of 32) and was not re-measured
on the ATA path in this worktree.

Campaign `ipc-ab3` (3 boots per kernel, both probes per boot; the table is
the median recomputed from the committed `run.log`, while that directory's
`summary.md` was generated with the earlier minimum statistic):

| row | baseline median | candidate median | candidate advantage |
|---|---:|---:|---:|
| epoll round-trip wake x200 | 6,232,268,692 | 380,751,656 | 16.4x |
| poll 128 fds x1000 | 2,219,317,398 | 1,031,681,866 | 2.15x |
| mincore 4 MiB x50 | 237,022,030 | 8,607,378 | 27.5x |
| getdents 500 entries x20 | 1,004,484,642 | 376,030,592 | 2.67x |
| 4 MiB pipe stream (64 KiB writes) | 6,371,782,418 | 4,049,225,948 | 1.57x |
| 1 MiB AF_UNIX stream | 808,862,898 | 411,266,520 | 1.97x (unchanged path, drift) |

The AF_UNIX row is a control: its Linux data path was not changed, so its
apparent 2x is host drift, not an improvement.  The epoll, mincore, poll,
getdents and pipe rows are far outside that drift.

### What remains

* Event-driven epoll waits cover all-pipe sets only.  signalfd/timerfd/
  evdev/socket/PTY sets still use the 2 ms timer.
* `epoll_wait` still rescans the whole 16-entry table when no hot entry
  produces an event; the hot bitmap only avoids the cold half once
  `maxevents` is satisfied.
* `getdents64` is allocation-free but still starts from entry 0 on every call
  and skips `offset` entries.  A true continuation cursor needs per-open
  state (shared with the storage stream's `getdents` work).
* Ring capacity is still 4 KiB per pipe, so 64 KiB single writes block in
  4 KiB quanta even though each quantum is now one memcpy.
