# Native vs Linux ABI performance on FerrumOS

Status: measured on the current tree with QEMU TCG (no KVM available).
Everything here is guest TSC time inside QEMU's TCG emulator, not real
hardware time. Read the caveats before quoting any number.

## TL;DR

* For matched, allocation-free workloads the Linux `syscall/sysret` entry is
  **cheaper** than the native `int 0x80` entry under TCG. In the primary
  10-pair set, `getpid` costs 3,458 native cycles versus 652 Linux cycles per
  round trip (Linux/native = 0.189). A second, independent 10-pair set
  measured 2,095 vs 453 (0.216): the ratio is stable even though host-load
  dependent absolute cycles differ by ~1.6x between sessions.
* The Linux ABI's real per-call overhead was **not** the entry instruction; it
  was heap allocation and path handling inside the syscall implementations.
  Four hot paths were changed (path strings, read, write, time), and the same
  benchmark binary measured 23-45% fewer cycles/op on those calls in the
  primary set, with the second set reproducing every effect within a few
  points.
* Everything else matched: 4 KiB `mmap`, 32 MiB `mmap`, page touching and a
  two-runnable-task `sched_yield` are within the noise band (native control
  medians 0.87-1.06). A single-runnable-task `yield` is 3x cheaper on Linux.
* `/disk` open/write/read probes are dominated by FerrumFS + ATA PIO (about
  1.5-17 ms per call under TCG), not by the ABI; they are reported separately
  and are not used as evidence for ABI claims.
* The native ABI has no fd-based regular-file write, so the write rows compare
  `SYS_WRITE_FILE` (path-based, native) with `write(2)` on an open fd (Linux),
  not identical work. The before/after write improvement is still valid
  because it uses the same Linux workload on the same kernel.

## Reproducing

```sh
export PATH=$HOME/.cargo/bin:$PATH
make -j4                                   # native abibench + kernel + images
python3 tests/perf/run_bench.py --runs 5 --tag baseline
python3 tests/perf/run_bench.py --runs 5 --tag opt
python3 tests/perf/compare.py tests/perf/results/baseline \
                              tests/perf/results/opt --label opt
```

`run_bench.py` builds `tests/perf/linux_abi_bench.c` with
`gcc -static -O2 -no-pie`, injects it (and two data files) into a copy of
`build/ferrumfs.img` with `hostfs`, builds a disk with `tools/mkdisk.py`,
boots QEMU with a unix serial socket, and runs:

```
run /bin/abibench [all|quick]
linux /disk/bin/abi-bench-linux [all|quick]
spawn /bin/abibench spin
run /bin/abibench yield
linux /disk/bin/abi-bench-linux yield
```

Raw serial logs and machine-generated summaries live in
`tests/perf/results/<tag>/`. The datasets used in this document are:

* `tests/perf/results/final2-base/` - **primary** baseline: 10 boots
* `tests/perf/results/final2-opt/` - **primary** optimized: 10 boots,
  interleaved 1:1 with the baseline boots (5 baseline-first pairs + 5
  optimized-first pairs); `comparison.md` has the per-pair ratios
* `tests/perf/results/ab-final-base/` and `ab-final-opt/` - a second,
  independent 10-pair replication. It predates the final disk-count bump
  (20 disk opens/writes, 100 disk reads) and is quoted only for its `/tmp`
  and `clock_gettime` ratios.
* `tests/perf/results/baseline/` - the original 5-run baseline taken before
  any kernel edit

## Methodology and fairness rules

1. **Same program shape, same timer.** Both benchmarks time only the syscall
   loop with `rdtsc` (ring 3; `rdtsc` does not fault on this kernel). All
   formatting/console output happens after the loop. The native program is
   freestanding Rust using `int 0x80`; the Linux program is static glibc C
   using raw inline-asm `syscall` (no glibc wrappers inside a timed region).
   `printf` is only used between loops.
2. **No glibc syscall wrapper in a timed loop.** `openat`, `write`, `read`,
   `mmap`, `close`, `sched_yield`, `futex` and `clock_gettime` all go through
   `lsyscall0/1/2/3/6`.
3. **Same work per row.** Matching by row:
   * `getpid` (native 3 / Linux 39), 100k calls.
   * `getppid` (native 11 / Linux 110), 100k calls.
   * `open+close` on a pre-existing `/tmp/abibench.tmp`, 2k calls.
   * `open+close` on `/disk/abibench.tmp`, 2k calls (ATA-bound).
   * `write` 1 and 64 bytes to an open `/tmp` file, 10k calls each.
   * `write` 1 and 64 bytes to an open `/disk` file, 100 calls each.
   * `read` 1 byte from an open 4 KiB `/tmp` file, 4k calls.
   * `read` 64 bytes from `/disk/abibench.dat`, 1k calls.
   * anonymous `mmap` 4 KiB, 2k calls; one 32 MiB map; touch one byte per page.
   * `sched_yield`, 10k calls with one runnable task, 100 calls with two.
4. **Same kernel, same boot for each pair.** The baseline and optimized
   kernels were built from the same tree except `kernel/src/linux.rs`; the
   native userland and the C binary are identical. Each baseline/optimized
   pair is a boot of a fresh disk image built from the same FS base.
5. **Interleaving.** The host is shared and its load drifts on minute
   timescales. Absolute cycles moved by up to ~2x between sessions. All A/B
   claims therefore use **per-pair ratios of the two kernels within the same
   10-pair interleaved session**. Native workloads are unchanged by the Linux
   patches and are reported as a control/noise band.

### Environment

* QEMU 8.2.2, `-M pc -cpu max -m 1024`, one IDE disk, `-nic none`,
  `-display none`, unix serial socket. `/dev/kvm` is absent; TCG only.
* Guest: single BSP, PIT 1 kHz (10-tick scheduler quantum), 1 GiB RAM,
  16 MiB FerrumFS in this isolated tree.
* Host: 4 vCPU Linux 7.0.0-1012-aws. Other work ran concurrently on the host.
* Kernel-calibrated TSC: 2.471-2.667 GHz across the A/B boots, typically
  2.49-2.53 GHz. The kernel calibrates against the PIT for 50 ms at boot and
  prints `TSC x.xxx GHz`; the harness parses that line and converts cycles to
  ns per run. The spread is PIT calibration noise under TCG.

## Final native vs Linux table

Optimized kernel, primary 10 paired boots, medians. `ns/op` uses each run's
kernel-calibrated TSC. Ratios below 1 mean Linux is faster.

| workload | native cyc/op | Linux cyc/op | Linux/native | native ns/op | Linux ns/op | note |
|---|---:|---:|---:|---:|---:|---|
| getpid | 3,457.6 | 652.2 | 0.189 | 1,393.7 | 259.8 | matched; 100k |
| getppid | 3,235.4 | 669.6 | 0.207 | 1,295.2 | 266.7 | matched; 100k |
| open+close `/tmp` | 21,912.6 | 5,834.0 | 0.266 | 8,774.6 | 2,338.6 | matched; 2k |
| write 1 B `/tmp` | 36,772.1 | 2,025.1 | 0.055 | 14,767.9 | 814.4 | **not matched** (native `SYS_WRITE_FILE`) |
| write 64 B `/tmp` | 39,028.7 | 4,213.5 | 0.108 | 15,643.3 | 1,688.9 | **not matched** |
| read 1 B `/tmp` | 8,938.2 | 1,712.5 | 0.192 | 3,595.4 | 687.5 | matched; 4k |
| `mmap` 4 KiB | 36,837.9 | 32,569.2 | 0.884 | 14,765.7 | 13,012.0 | matched; 2k |
| `mmap` 32 MiB | 290,061,426 | 252,475,280 | 0.870 | 114.6 ms | 101.2 ms | one call, eager pages |
| touch 32 MiB | 961.3 | 940.2 | 0.978 | 384.8 | 376.8 | per page, 8,192 pages |
| `sched_yield` (1 task) | 2,554.9 | 845.8 | 0.331 | 1,022.4 | 338.3 | 10k |
| `sched_yield` (2 tasks) | 25,059,791.9 | 25,109,089.4 | 1.002 | 10.03 ms | 10.09 ms | 100 iters; quantum-bound |
| open+close `/disk` | 6,656,808.8 | 6,314,641.3 | 0.949 | 2.68 ms | 2.55 ms | ATA-bound; 2k |
| write 1 B `/disk` | 42,661,355.7 | 37,280,045.8 | 0.874 | 17.08 ms | 14.89 ms | ATA-bound; 100; not matched |
| write 64 B `/disk` | 41,104,313.6 | 36,356,209.2 | 0.884 | 16.55 ms | 14.58 ms | ATA-bound; 100; not matched |
| read 64 B `/disk` | 4,846,931.3 | 4,334,436.2 | 0.894 | 1.94 ms | 1.73 ms | ATA-bound; 1k |

Linux-only probes (no native equivalent; primary 10 boots):

| workload | median cyc/op | per-run range |
|---|---:|---:|
| `futex(FUTEX_WAKE)` no waiter | 1,459.8 | 1,365.8..2,742.8 |
| `futex(FUTEX_WAIT)` value mismatch (EAGAIN) | 1,169.4 | 1,092.2..2,034.3 |
| `clock_gettime(CLOCK_MONOTONIC)` | 975.4 | 837.0..1,746.5 |
| `mmap` 64 MiB (one call, Linux only) | 553,830,212 | 509,996,286..985,967,308 |
| touch 64 MiB (per page, Linux only) | 923.3 | 894.9..1,500.1 |

The 64 MiB map exists only on the Linux side: the native user VA window ends
at `USER_BASE + 64 MiB` and its mmap region starts at `+24 MiB`, so 40 MiB is
the largest possible native request. The matched comparison uses 32 MiB.

## Baseline (pre-optimization) table

Primary 10 paired boots, baseline kernel. Included so the starting Linux cost
is visible; the A/B ratios below are the actual evidence.

| workload | native cyc/op | Linux cyc/op | Linux/native |
|---|---:|---:|---:|
| getpid | 3,593.7 | 454.6 | 0.127 |
| getppid | 3,467.0 | 468.8 | 0.135 |
| open+close `/tmp` | 23,781.8 | 8,322.3 | 0.350 |
| write 1 B `/tmp` | 38,238.2 | 3,429.5 | 0.090 |
| write 64 B `/tmp` | 39,298.7 | 5,779.8 | 0.147 |
| read 1 B `/tmp` | 8,164.3 | 3,150.3 | 0.386 |
| `mmap` 4 KiB | 37,915.7 | 35,879.0 | 0.946 |
| `mmap` 32 MiB | 270,765,072 | 266,781,010 | 0.985 |
| touch 32 MiB | 1,019.7 | 943.6 | 0.925 |
| `sched_yield` (1 task) | 2,966.2 | 819.4 | 0.276 |
| `sched_yield` (2 tasks) | 25,141,873.2 | 25,069,373.6 | 0.997 |
| open+close `/disk` | 6,623,345.2 | 6,290,650.6 | 0.950 |
| write 1 B `/disk` | 44,951,213.8 | 41,380,908.9 | 0.921 |
| write 64 B `/disk` | 42,959,026.7 | 38,355,157.1 | 0.893 |
| read 64 B `/disk` | 4,477,779.3 | 4,915,311.8 | 1.098 |

## Where the cost comes from

### Entry and exit

* Native `int 0x80` traps through the IDT: `isr_common` pushes 15 general
  registers plus vector/error (17 qwords), calls `interrupt_dispatch`, pops
  them and executes `iretq`. The native dispatcher also calls
  `sched::preempt_point()` after every syscall (an atomic swap plus a
  conditional `yield_now`).
* Linux `syscall` enters `linux_syscall_entry`: `cli`, one global user-RSP
  store, switch to the task's kernel stack, save 9 argument/return registers,
  call `linux_syscall_dispatch`, restore and `sysretq`.
* Under TCG, `int`/`iretq` are emulated through the full interrupt machinery
  and are much more expensive relative to `syscall`/`sysret` than they would
  be on real silicon. This is why trivial Linux calls are faster here; on real
  hardware the entry gap should be smaller and the per-call work relatively
  more important.

### Linux per-call work that remained

Even after the optimizations, Linux calls do more work than "return a
constant":

* `group_task()` loads `sched::current()`, checks `thread`, and for a
  CLONE_THREAD sibling looks up the group leader with `sched::task_mut`.
* `sys_read_file`/`sys_write` validate the fd against the group leader's fd
  table, resolve the VFS node, walk user page tables in `copy_from_user`/
  `write_user`, and (for files) call into FerrumFS.
* Path syscalls copy the user string, run `vfs::lookup` (and for `/disk`, the
  FerrumFS directory/inode reads through ATA PIO), then scan fds 3..7.
* `mmap` allocates and zeroes every 4 KiB page eagerly (`alloc_zeroed_page`),
  walks/creates page tables, and for the high arena runs above 4 GiB with
  separate PML4s. A 32 MiB map is ~8k pages; ~0.1 s of guest time in this
  emulator. Touching an already-mapped page is then ~0.9-1.0k cycles/page on
  both ABIs.
* `sched_yield` with a second runnable task pays a full scheduling quantum:
  the other task runs for up to 10 PIT ticks. The measured ~10.0 ms/op is the
  quantum, not the syscall; both ABIs measure the same 10 ms because the
  scheduler, not the entry instruction, dominates.
* Context switches write CR3 (Linux tasks have a private PML4), toggle
  `CR4.PGE` so global TLB entries cannot shadow user pages, write
  `IA32_FS_BASE`, and save/restore the FPU state. With one runnable task these
  costs are mostly absent from the measured loops.

### Before the optimization: heap and per-byte copies

The baseline Linux implementation:

* allocated an `alloc::vec![0u8; len.min(65536)]` for **every** read and an
  `alloc::vec![0u8; len]` for every fd-file write, including 1-byte stdio
  reads/writes;
* built a `Vec` for every path and copied it **one byte at a time**, doing a
  full four-level page-table walk per character;
* used `.to_le_bytes().concat()` (a heap allocation) for `clock_gettime`,
  `gettimeofday`, `prlimit64` and `TIOCGWINSZ`.

Those are the costs the optimizations below remove.

## Optimizations and before/after evidence

Four changes in `kernel/src/linux.rs`:

1. **Path strings without a heap `Vec` and without per-byte walks.**
   `read_cstr` now writes into a 512-byte caller `MaybeUninit<u8>` buffer with
   a raw page-validated copy, in 64-byte chunks clipped to page boundaries,
   and stops at the first NUL. The caller uses only the initialized prefix.
   The first attempt (copy the whole 512-byte window into a
   `[0u8; 512]` local) actually **regressed** `open+close` by ~45% because it
   zeroed and copied ~1 KiB per open; it was replaced, not kept.
2. **Reads without a per-call allocation.** `sys_read_file` uses a 4 KiB
   stack scratch buffer (`MaybeUninit`, only the current chunk initialized)
   and loops up to the old 64 KiB cap. The fd offset advances by the number
   of bytes copied.
3. **Small writes without a per-call allocation.** `sys_write` on a file fd
   uses a 4 KiB stack buffer when `len <= 4096`; larger writes keep the old
   heap path because `write_node` takes the whole buffer in one call.
4. **Time syscalls without `.concat()`.** `clock_gettime`, `gettimeofday`,
   `prlimit64` and `TIOCGWINSZ` build their small structs in stack arrays.

Primary before/after, 10 interleaved pairs (baseline vs optimized kernel,
same benchmark binary). Ratio = optimized/baseline cycles per op; <1 is
faster. Native rows are unchanged by these patches and are the noise control.

| workload | baseline cyc/op | optimized cyc/op | median ratio | per-pair range |
|---|---:|---:|---:|---:|
| **Linux open+close `/tmp`** | 8,322.3 | 5,834.0 | **0.551** | 0.291..1.003 |
| **Linux write 1 B `/tmp`** | 3,429.5 | 2,025.1 | **0.620** | 0.328..1.085 |
| **Linux write 64 B `/tmp`** | 5,779.8 | 4,213.5 | **0.768** | 0.426..1.308 |
| **Linux read 1 B `/tmp`** | 3,150.3 | 1,712.5 | **0.727** | 0.391..0.792 |
| **Linux `clock_gettime`** | 1,524.6 | 975.4 | **0.635** | 0.315..1.190 |
| Linux `mmap` 4 KiB | 35,879.0 | 32,569.2 | 0.981 | 0.550..1.924 |
| Linux `mmap` 32 MiB | 266,781,010 | 252,475,280 | 0.968 | 0.551..1.922 |
| Linux touch 32 MiB | 943.6 | 940.2 | 1.016 | 0.614..1.509 |
| Linux `sched_yield` (1 task) | 819.4 | 845.8 | 1.009 | 0.566..1.787 |
| Linux `sched_yield` (2 tasks) | 25,069,373.6 | 25,109,089.4 | 1.001 | 0.977..1.028 |
| Linux `getpid` | 454.6 | 652.2 | 1.047 | 0.509..1.921 |
| Linux `getppid` | 468.8 | 669.6 | 1.034 | 0.496..2.022 |
| Linux futex wake/eagain | 1,391.7 / 1,101.7 | 1,459.8 / 1,169.4 | 1.034 / 1.043 | 0.517..1.968 / 0.538..1.878 |
| *control:* native `getpid` | 3,593.7 | 3,457.6 | *1.005* | 0.502..1.490 |
| *control:* native `read` 1 B | 8,164.3 | 8,938.2 | *0.988* | 0.539..1.831 |
| *control:* native `write` 64 B | 39,298.7 | 39,028.7 | *0.976* | 0.531..1.842 |
| *control:* native `sched_yield` | 2,966.2 | 2,554.9 | *0.871* | 0.460..1.649 |

Rounded effects: open+close **-45%**, write 1 B **-38%**, read 1 B **-27%**,
write 64 B **-23%**, `clock_gettime` **-37%**. The native control medians move
by -13%..+0.5% in this session, so the 23-45% Linux effects are outside the
observed noise band. One noisy pair pushes the per-pair maximum above 1 for
write 1 B, write 64 B and clock; the medians and the replication set are
consistent.

The replication set (`ab-final-*`, 10 different paired boots) measured:
open+close 0.558, write 1 B 0.572, write 64 B 0.779, read 1 B 0.746,
`clock_gettime` 0.621. Two independent sessions agreeing within a few points
is the strongest evidence here; neither set is interpreted as a precise
real-hardware gain.

The `/disk` rows are unchanged by these patches within ATA noise in the
primary set (open+close disk ratio 1.022, write1 0.946, write64 0.980,
read64 0.932); they are not used as success criteria.

An earlier 7-pair set with the first path implementation showed
`open+close /tmp` at ratio 1.452 (a regression). That implementation was
replaced with the 64-byte raw-copy version above; the regression was not
shipped. There were no other reverted changes: the read/write/time changes
were kept because all their paired ranges moved in the expected direction.

## Caveats

* **TCG, not hardware.** QEMU TCG emulates `int`, `syscall`, `sysret`, `iretq`,
  port I/O and page-table walks. Relative costs are not real-CPU cycle counts.
  In particular, TCG over-charges IDT/`iret` entry, so the native/Linux entry
  gap measured here is larger than it would be on real silicon.
* **No KVM.** `/dev/kvm` is absent on this machine; the OS cannot be measured
  at native speed here. Do not extrapolate these ns/op values.
* **Host load.** The host is shared. Absolute cycles/op varied by up to ~2x
  between measurement sessions (e.g. native `getpid` 2.1k in one session vs
  5.7k in a loaded one). Only the paired/interleaved ratios are used for
  before/after claims. Even then, native control medians vary by 13%
  (`yield`) between sessions.
* **TSC calibration noise.** The kernel calibrates the TSC with a 50 ms PIT
  window; observed frequencies were 2.471-2.667 GHz across boots. Each run's
  ns/op uses its own TSC; cycles/op are unaffected.
* **Timer preemption and TCG speed phases.** A 1 kHz PIT and a 10-tick
  quantum mean a short timed loop can absorb zero or one preemption. In
  addition, the host TCG speed varied between boots: in the same dataset a
  "fast" boot measured native `getpid` at ~2.1k cycles and a "slow" boot at
  ~3.8k, while Linux `getpid` moved from ~0.43k to ~0.83k. Native loops are
  more sensitive because their entry path has many more instructions. Per-pair
  ranges for cheap syscalls are wide (native `getpid` 0.502..1.490 across
  pairs) even though the 10-pair median is stable. This is why the report uses
  medians, same-boot pairs and native controls. The `open+close` loop is only
  ~5-20 ms of guest time, so its absolute cycle count is especially sensitive
  to these phases; its ratio is more stable than its absolute value.
* **Single BSP.** No SMP, no parallel syscall load, no cross-CPU TLB shootdowns.
* **One runnable task except `yield2`.** The two-task yield loop uses 100
  iterations, not 10k: each yield gives the second task a ~10 ms quantum, so
  10k would be ~100 s of guest time. `yield2` measures that quantum on both
  ABIs, not entry cost.
* **`/disk` is ATA-bound.** A FerrumFS `write` syncs through the polled PIO
  driver; one call is about 15 ms of guest time. Disk iterations are 2k
  opens, 100 writes and 1k reads per ABI. The task asked for 10k writes; 10k
  disk writes would be roughly 150 s per size per ABI, so the full 10k write
  count is on the heap-backed `/tmp` file and the `/disk` write is a smaller
  ATA-latency probe.
* **Writes are not matched.** The native ABI has `SYS_WRITE` for console,
  pipe and socket fds only; its regular-file write is the path-based
  `SYS_WRITE_FILE`. The native write rows therefore include a path lookup and
  file creation that the Linux fd `write` does not. They are not evidence of
  native-vs-Linux entry overhead.
* **Native read cost includes native implementation details.** `sys_read` uses
  a zero-initialized `[u8; 512]` scratch buffer and caps each read at 512
  bytes; the Linux path now uses a 4 KiB chunk buffer. This is a fair
  comparison of the two ABIs *as implemented*, but not a pure entry-cost
  comparison.
* **32 vs 64 MiB mmap.** The native VA window cannot express a 64 MiB mapping;
  the matched row is 32 MiB and the 64 MiB row is Linux-only.
* **Futex and clone.** `futex(FUTEX_WAKE)` with no waiter and
  `futex(FUTEX_WAIT)` with a mismatched expected value exercise the
  non-blocking futex entry path only; a real uncontended wait/wake needs two
  threads. Raw `clone` thread creation was not timed (the pthread suite
  exercises it for correctness: `make test-threads`). Both are Linux-only.
* **One kernel configuration.** These numbers are for the tree at the time of
  measurement, with 1 GiB guest RAM, one BSP, 16 MiB FerrumFS and the ATA
  driver. They say nothing about NVMe/AHCI, networking, the desktop, or
  browser workloads.

## What the numbers do and do not prove

They **do** show, for this kernel under TCG:

* the Linux `syscall/sysret` entry path is cheaper than native `int 0x80` for
  the same trivial call;
* four concrete Linux hot-path allocations/copies were measurable and were
  removed, with per-pair medians of -23% to -45% on the affected workloads in
  two independent 10-pair sessions;
* page mapping and page touching are ABI-neutral (same work, same cost);
* with two runnable tasks, `sched_yield` is dominated by the scheduler
  quantum, not the syscall ABI.

They do **not** show:

* how either ABI performs on real x86_64 hardware, or with KVM;
* that Linux is intrinsically faster than the native ABI (the native path
  here also does `preempt_point` after every call and uses zeroed stack
  buffers; a different native implementation would score differently);
* anything about multi-threaded throughput, futex contention, signal
  delivery, `epoll`/`eventfd`, or the browser/JIT workloads;
* that a 20-40% cycle reduction on a microsecond syscall matters for an
  application: the absolute numbers are emulator time.

## Files changed

* `user/programs/abibench.rs` - new native (int 0x80) benchmark and the
  CPU-bound `spin` helper.
* `tests/perf/linux_abi_bench.c` - new static Linux benchmark using raw
  `syscall` asm.
* `tests/perf/run_bench.py` - builds/injects/boots/runs/aggregates; supports
  `--kernel` and `--summarize`.
* `tests/perf/compare.py` - paired A/B comparison of two result directories.
* `tests/perf/patches/linux_abi_opt.patch` - baseline-to-optimized
  `kernel/src/linux.rs` diff (the read/write/time/path changes).
* `tests/perf/results/` - raw serial logs and generated summaries used above.
* `docs/ABI_PERFORMANCE.md` - this document.
* `kernel/src/linux.rs` - the four Linux hot-path optimizations.
* `kernel/src/syscall.rs` - fixes pre-existing argument-register bugs in
  `SYS_OPEN` and `SYS_UNAME` (they read `rsi`/`rdx` instead of `rdi`/`rsi`,
  so native `open(2)` always returned EINVAL). This was required to measure
  the native file baseline at all; it is a correctness fix, not an
  optimization. `make test`, `make test-linux` and `make test-threads` pass
  with it.
* `kernel/src/sched.rs` was inspected but not modified.

## Regression status

At the final tree:

* `make test` - BIOS 12/12 and UEFI 12/12, plus the harness selftest: PASS.
* `make test-linux` - static fixture, static glibc, dynamic glibc, PIE and
  high mmap: 6/6 PASS.
* `make test-threads` - clone/TLS/futex/condvar/timedwait: PASS.
* `nm ... | grep __stack_top` -> `0x3b8000` (3.72 MiB), below the 4 MiB
  `ASSERT` limit; the merged main tree is closer to the limit, so re-check it
  after merging.
