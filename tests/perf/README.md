# ABI performance benchmarks

Matched native (`int 0x80` / `syscall` + native vDSO) versus Linux
(`syscall`) workloads. See `docs/PERFORMANCE.md` for methodology, results
and caveats.

## Run

```sh
export PATH=$HOME/.cargo/bin:$PATH
make -j4
python3 tests/perf/run_bench.py --runs 5 --tag baseline
# edit kernel, rebuild, then:
python3 tests/perf/run_bench.py --runs 5 --tag opt
python3 tests/perf/compare.py tests/perf/results/baseline \
                              tests/perf/results/opt --label opt
```

`run_bench.py` needs `gcc`, `hostfs` (built automatically), `mkdisk.py`,
`stage1.bin`/`stage2.bin` and QEMU. It builds the static C benchmark with
`gcc -static -O2 -no-pie`, injects it and two data files into a copy of
`build/ffs2.img`, and boots one QEMU/TCG guest per run. Raw serial logs
and `summary.md`/`summary.json` are written under `results/<tag>/`.

`--quick` reduces counts by 10 for smoke tests. `--kernel PATH` selects a
`kernel.bin` to boot (used for the interleaved A/B runs), and
`--summarize DIR` re-summarizes existing `runN.log` files.

## Pipe wait queues (`pipe_waitq_bench.py`)

`pipe_waitq_bench.py` boots one image and runs the same static glibc probe
against `pipewait waitq` (per-pipe waiter queues) and `pipewait legacy`
(the historical `block_ticks(2)` loop), alternating the order each round.  It
reports 1-byte ping-pong median/min/p90/max and a 4 MiB throughput number,
and runs multi-waiter/EOF/EPIPE/nonblock/poll gate checks first.  See
`docs/PERFORMANCE.md`; `make test-pipe` is the quick gate, `make bench-pipe`
the full 3x run.

## PTY / AF_UNIX wait queues (`ipc_waitq_bench.py`)

`ipc_waitq_bench.py` is the P2 counterpart for terminals and local sockets.  It
injects the static `ipc_waitq.c` probe and, in one boot, alternates
`waitmode pty waitq|legacy` and `waitmode unix waitq|legacy` around the same
1-byte ping-pong and throughput workload.  The `legacy` mode is the historical
one-waiter + `block_ticks(2)` path.  It runs a wake/cancel/lost-wakeup gate
first (reader/multi-waiter wake, signal cancellation and reuse, write-before-
read, EOF, blocked writer on a socket and a PTY, PTY multi-waiter, blocked
`accept`).  Raw serial logs and `summary.md`/`summary.json` land under
`results/ipc-waitq-<tag>/`; `make bench-ipc-waitq` is the 3x run.

## Fast-path benchmark (`run_fast.py`)

`run_fast.py` is the entry-point microbenchmark for ABI v2. It injects three
binaries into a copy of the FFS2 image:

* `/bin/native-fast-bench` (`native_fast_bench.rs`) - the real v2 userland
  wrappers (vDSO `getpid`/`getppid`/`uptime`/`ticks`), the raw `syscall`
  entry, and the legacy lean `int 0x80` entry for the same syscalls;
* `/bin/legacy-int80-bench` (`legacy_int80_bench.rs`) - a self-contained
  int-0x80-only probe that also boots on a pre-A17 kernel, so the same binary
  measures the generic timer-dispatch entry before the change and the lean
  `isr128` entry after it;
* `/disk/bin/fast-linux` (`fast_linux_bench.c`) - matched raw `syscall`
  probes, including `clock_gettime` and a ring-3 `rdtsc` loop.

```sh
python3 tests/perf/run_fast.py --runs 2 --reps 3 --tag fast-opt
# before/after probe for the dedicated trap entry:
python3 tests/perf/run_fast.py --runs 1 --reps 3 --legacy-only \
    --kernel /tmp/base/kernel.bin --tag fast-base
```

The host is shared and can slow a guest by 3x between boots. `run_fast.py`
runs each binary `--reps` times per boot and keeps the **minimum** cycles/op,
then takes the minimum across boots; the raw logs keep every sample.

## Context-switch benchmark (`run_ctx.py`)

`run_ctx.py` boots a supplied `kernel.bin`, runs the kernel `bench` command,
and records the scheduler ping-pong rows.  The two workers are pinned to CPU 0
so the result is a single-CPU context-switch measurement even if the guest has
more cores.

```sh
python3 tests/perf/run_ctx.py --kernel /tmp/base-kernel.bin --runs 5 --tag ctx-base
python3 tests/perf/run_ctx.py --kernel build/kernel.bin     --runs 5 --tag ctx-opt
```

It parses the `int:` / `fpu:` rows (2 kernel tasks, 4,000 switches per
sample) and the within-boot `ab` matrix (flush/eager, pcid/eager,
flush/lazy, pcid/lazy).  It stops after the `fpu state: OK/FAIL` line so the
long A34 console benchmark does not gate measurement, and writes `runN.log`
plus `summary.json`/`summary.md` under `tests/perf/results/<tag>/`.  The guest
reports whether PCID/INVPCID are available; on QEMU TCG they are not and the
`pcid` rows execute the flush fallback.  The x87 row is self-checking and
prints `fpu state: FAIL` if a saved value was lost or crossed tasks.

## Native ABI M1 gate (`tests/abi/`)

`tests/abi/abi_perf_test.py` injects `native_abi_probe.rs` and checks the
vDSO v2 clock/uid/gid and `SYS_READV`/`SYS_WRITEV` correctness plus the
within-boot performance ratios.  `make test-abi-perf` runs the gate; set
`BASE_KERNEL=/path/to/pre-m1/kernel.bin` to also boot the baseline and print
the before/after table.  See `docs/PERFORMANCE.md`.

## Files

* `linux_abi_bench.c` - Linux side of the standard suite; raw `syscall`
  inline asm only inside timed loops, static glibc for output between loops.
* `native_fast_bench.rs`, `legacy_int80_bench.rs`, `fast_linux_bench.c` -
  fast-path microbenchmarks described above.
* `run_bench.py` - build, inject, boot, drive, parse, aggregate.
* `run_fast.py` - fast-path entry-point benchmark with min-of-reps sampling.
* `run_ctx.py` - context-switch/PCID/lazy-FPU harness described above.
* `compare.py` - pair-by-pair A/B ratios between two result directories.
* `huge_heap_test.py` - boots the huge-page heap benchmark and asserts the
  2 MiB/64 MiB, 4 KiB alias, fragmentation, fallback and ENOMEM evidence.
* `entry_regression.py` - Phase-0 entry/lifecycle probes (priority stability,
  pthread create+join, lazy 64 GiB reservation) with an optional baseline
  kernel A/B; see below.
* `nice_priority_probe.c`, `thread_bench.c`, `reserve_bench.c` - the static
  Linux-ABI probes injected by `entry_regression.py`.
* `patches/linux_abi_opt.patch` - baseline-to-optimized `kernel/src/linux.rs`.
* `results/` - committed raw logs used by `docs/PERFORMANCE.md`.

## Entry/lifecycle regression (`entry_regression.py`)

One boot runs three injected Linux-ABI probes:

* `nice-prio` asserts that repeated `nanosleep` leaves `/proc/self/stat`
  priority unchanged (the old `sleep_ms` decay pushed a poller from 10 to 1),
  and that `setpriority` nice values map to stable scheduler classes
  (nice 0 -> 10, nice 19 -> 13, nice -20 -> 7).  Prints `PRIO <name> ok|FAIL`
  and `PRIO-DONE pass|fail`.  It runs after the built-in `linux` fixture, so
  the same boot is a two-Linux-task smoke test for the kernel-stack cache: a
  wrong reuse target corrupts the shell and the boot hangs or faults.
* `thread-bench` creates and joins 24 pthreads per round (shared address
  space) and reports `LINUX thread_cj`; it is the kernel-stack reuse A/B.
* `reserve-bench` times a 64 GiB `PROT_NONE` private reservation and a 4 KiB
  control; the reservation must be metadata-only (O(1), not one iteration per
  4 KiB page).  Reports `LINUX reserve64g` / `LINUX reserve4k`.

```sh
python3 tests/perf/entry_regression.py --kernel build/kernel.bin --tag entry
python3 tests/perf/entry_regression.py --kernel build/kernel.bin \
    --baseline-kernel /tmp/base-kernel.bin --smp 4 --tag entry-ab
```

`--smp 4` makes the pre-fix per-reap TLB shootdown (and the SMP heartbeat
`tlb` counters) part of the `thread_cj` measurement.  The script exits
non-zero if any priority check fails or fewer than nine checks are seen.

## Huge-page heap benchmark (`huge_heap_test.py`)

`huge_heap_test.py` boots the BIOS image, runs the kernel's `bench` command,
and asserts the O6 huge-heap evidence: 2 MiB-aligned 4 MiB and 64 MiB
allocations, huge identity-map verification, a 4 KiB alias control mapping of
the same physical pages, fragmentation/reuse, forced legacy fallback, and a
clean ENOMEM for an impossible request.

```sh
python3 tests/perf/huge_heap_test.py --image build/ferrum-bios.img
```

The `bench` output reports medians and min..max ranges over 5 rounds (4 MiB)
and 3 rounds (64 MiB), plus alias/huge paired ratios. Under TCG the host is
shared, so use the paired ratio and the range, not a single absolute sample.

## Notes

* QEMU TCG only on this machine; cycles are guest TSC ticks, not real CPU
  cycles.
* `/disk` probes are FFS2 + ATA PIO bound (tens of ms per write sync under
  TCG) and use small iteration counts. `/tmp` probes are heap-backed and carry
  the high counts.
* The native ABI has no fd write for regular files; native write rows use
  path-based `SYS_WRITE_FILE` and are not directly comparable to Linux
  `write(2)`.
* Use two run directories and `compare.py` for before/after claims; host load
  changes absolute cycles by up to ~2x between sessions.
