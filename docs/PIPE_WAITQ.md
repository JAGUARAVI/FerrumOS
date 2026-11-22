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
