# Native vs Linux ABI performance on FerrumOS

Status: measured on the current tree with QEMU TCG (no KVM available).
Everything here is guest TSC time inside QEMU's TCG emulator, not real
hardware time. Read the caveats before quoting any number.

Two generations are documented:

* **A17 (current)** - native ABI v2 (`syscall`/`sysretq`) plus a read-only
  native vDSO page. This is the shipped native path; `int 0x80` remains as a
  compatibility entry.
* **A13 (historical)** - native `int 0x80` against the Linux `syscall` path.
  Those measurements are kept verbatim because they explain why the entry was
  replaced. They are labelled "A13" below and do not describe the current
  userland.

## A17 TL;DR

* Native `getpid`, `getppid`, `uptime` and `getuid`/`getgid` read the vDSO
  page; `ticks` is a ring-3 `rdtsc`. These wrappers no longer trap. In the
  min-of-reps entry-point benchmark the Linux counterparts cost **16.9-57.9x
  more guest cycles** than the vDSO calls (two boots, 3 executions of each
  binary per boot, minimum kept).
* The native v2 `syscall` entry is **at parity with Linux** for `getpid` in
  the same boot (`linux/native = 1.015`); raw-entry ratios across rows and
  sessions straddled 1 (0.56-1.70) because the host is shared. It is not
  claimed to be faster than Linux in general.
* `int 0x80` still works, but even with the dedicated lean trap entry it costs
  **2.7-5.1x more than the v2 `syscall` entry for the same syscall** under
  TCG. The `int`/`iretq` privilege transition, not the generic dispatcher,
  dominates. Rebuilt userland therefore uses v2; old binaries keep v1.
* Removing unconditional 512-byte/4096-byte stack-buffer zeroing in
  `SYS_READ` and `SYS_WRITE_FILE` removed a per-call `memset` that was larger
  than the payload. In the standard suite the native/Linux write-1-byte ratio
  moved from 0.040 to 0.177 and read 1 byte from 0.331 to 0.806. The write
  rows still compare a path-based native API with a Linux fd write and are not
  matched entry-cost evidence.
* `sched_yield` with one runnable task moved from 2.9x behind Linux in the
  A13 baseline to **0.976** (native 2.4% slower) in the final standard suite.
  The two-runnable row is dominated by the 10 ms scheduler quantum, not the
  ABI, and is within host noise in both directions.
* We do **not** claim native is globally faster than Linux. The measured
  claims are the rows above, under TCG.

## Native API M1 (vDSO v2 clock + readv/writev)

A follow-up native-only milestone added `SYS_CLOCK_GETTIME` (77),
`SYS_READV` (78), `SYS_WRITEV` (79) and a version-2 vDSO page.  The vDSO
publishes the real effective uid/gid and PIT/RTC nanoseconds, refreshed on
the existing context-switch path; `userlib` reads them with no trap.  The
Linux ABI table and dispatch are untouched.

Controlled evidence is the same-boot probe in `tests/abi/` (one binary run
on a pre-M1 kernel and the candidate kernel, minimum of two executions).
Across three candidate boots (`m1-abi3`, `gate2`, `final`):

* trap `clock_gettime` / vDSO clock: **0.759-1.124 on the baseline kernel**
  (the new call is `ENOSYS` and the wrapper falls back to a trap) versus
  **48.7-538.8 on the candidate kernel**; the ring-3 clock itself was
  15-46 cycles/op versus thousands for the trap.
* 8 scalar writes / `writev`(8) on a memfd: **1.352-2.661x**; the matched
  reads are **1.548-1.601x**.  The wide range is host-induced trap cost, not
  an unstable ring-3 value.
* The 4x64 B pipe rows are not a claim: pipe wakeup bookkeeping dominates
  the saved traps and the ratio moved 0.59-1.41 across boots.

The consolidated per-call and matched-workload tables, TCG caveats and
non-goals are in `docs/PERFORMANCE.md`; this document keeps the A17/A13
history, the vDSO/readv/writev M1 evidence and the raw before/after detail.
`make test-abi-perf` runs the correctness and performance gate; set
`BASE_KERNEL=` to include the before/after table.

## A17 changes

1. **Dedicated `int 0x80` trap entry** (`kernel/src/isr.s`, `syscall.rs`).
   `isr128` no longer goes through `isr_common`/`interrupt_dispatch`. It saves
   the nine caller-saved registers the ABI must preserve (SysV already saves
   `rbx`/`rbp`/`r12-r15` across the Rust call), passes
   `dispatch_native(nr, a, b, c, d, e)` values in registers, restores and
   `iretq`s. The ring-0 case is handled explicitly. ABI v1 is unchanged from
   the caller's point of view: only `rax` is written.
2. **One `syscall`/`sysretq` entry, two dispatch tables** (`kernel/src/linux.rs`).
   The LSTAR entry caches the current task's `Task.abi` in `CURRENT_ABI`
   together with `TSS.rsp0` on every context switch. Native tasks (`abi = 0`)
   load the native argument registers and call `dispatch_native`; Linux tasks
   (`abi = 1`) call the existing `linux_syscall_dispatch`. Both use the same
   kernel-stack switch and `sysretq`. `CURRENT_ABI` is set inside the
   interrupt-disabled create/`set_abi` window of every Linux spawn path, so a
   timer tick cannot run a Linux task through the native table.
3. **Native vDSO page** (`kernel/src/user.rs`, `user/userlib.rs`). Every task
   created by `user::spawn` gets a read-only page at `USER_BASE + 16 MiB`
   containing `magic_version`, `pid`, `ppid`, `uid`, `gid`, `uptime_ms`,
   `ticks`, `tsc_hz` and `tsc_at_update`. It is refreshed at task creation,
   on every context switch and on every PIT tick (1 kHz). `getpid`,
   `getppid`, `uptime` check the magic and fall back to the trap syscall;
   `getuid`, `getgid` and `tsc_hz` read their compiled-in/zero-initialised
   fields directly (`uid`/`gid` are always 0 in the A17 page; native API M1
   later added a version-2 page with the real effective ids, see above, and
   `tsc_hz` is 0 before
   calibration). `ticks` validates the page and returns a
   raw ring-3 `rdtsc`, exactly the value `SYS_TICKS` produces. The page layout
   and VA reservation are specified in `docs/SYSCALL_ABI.md`.
   The refresh resolves the page through the task's page tables instead of
   caching a per-pid physical address: pids are reused, and a cached address
   after exit would point at a freed page.
4. **No `preempt_point` on the native fast path.** Linux already returned
   without one; user-mode preemption comes from the PIT. This makes the two
   entries do the same bookkeeping and removes an atomic swap per call.
5. **Scratch-buffer initialisation** (`kernel/src/syscall.rs`).
   `SYS_READ` and `SYS_WRITE_FILE` used `[0u8; 512]`/`[0u8; 4096]` locals, so
   LLVM emitted a `memset` of the whole buffer on every call, including a
   one-byte read or write. They now use `MaybeUninit` and initialise only the
   used prefix. A 32-byte threshold keeps LLVM from turning the one-byte case
   into an out-of-line `rep stosb` under TCG.

Files: `kernel/src/syscall.rs`, `kernel/src/isr.s`, `kernel/src/idt.rs`,
`kernel/src/linux.rs`, `kernel/src/user.rs`, `user/userlib.rs`,
`tests/perf/*`, `docs/SYSCALL_ABI.md`, this document. `kernel/src/sched.rs`
and `kernel/src/gdt.rs` were inspected but not modified.

## A17 methodology

### Standard matched suite (`tests/perf/run_bench.py`)

`abibench` (freestanding Rust, rebuilt with the v2 wrappers) and
`linux_abi_bench.c` (static glibc, raw `syscall` inline asm in every timed
loop) are booted together from the same disk image. Timed regions contain
only the syscall loop; `rdtsc` brackets it and formatting happens afterwards.
The A17 numbers use:

* baseline: `tests/perf/results/a17-base-full/`, 3 boots of the pre-change
  kernel + pre-change userland (`int 0x80` for every native call);
* final: `tests/perf/results/a17-final-opt/`, 3 boots of the A17 kernel and
  rebuilt userland (`syscall` + vDSO).

The host is shared (load average 7-17 on 4 vCPUs during these sessions), so
absolute cycles/op moved by 3x between the two datasets. The evidence is the
**native-vs-Linux ratio within each boot**, not the absolute comparison across
datasets. Both datasets use the same `build/ffs2.img` base and fresh disk images;
only the kernel and userland differ.

### Entry-point suite (`tests/perf/run_fast.py`)

Three injected binaries run from one boot:

* `native_fast_bench.rs` - the real v2 wrappers (vDSO `getpid`/`getppid`/
  `uptime`/`ticks`), the raw v2 `syscall` entry, and the lean v1 `int 0x80`
  entry for the same numbers;
* `legacy_int80_bench.rs` - a self-contained int-0x80-only probe that boots
  on both the pre-A17 and A17 kernels, so it is the before/after probe for
  the trap entry itself;
* `fast_linux_bench.c` - matched raw Linux `syscall` probes including
  `clock_gettime` and a ring-3 `rdtsc` loop.

Every binary is executed three times per boot and the **minimum** cycles/op is
kept; the summary keeps the minimum across boots. Host preemption therefore
inflates samples that are discarded rather than the reported values. Two
final boots: `tests/perf/results/a17-final-fast/`. Earlier sessions cited for
ranges are `a17-fast-min1`, `min2`, `min5`, `min7`.

## A17 standard matched suite

Final A17 kernel + rebuilt userland, 3 boots, medians. Ratios below 1 mean
Linux is faster.

| workload | native cyc/op | Linux cyc/op | Linux/native | note |
|---|---:|---:|---:|---|
| getpid | 158.3 | 2,899.2 | **18.316** | vDSO page; 100k |
| getppid | 85.1 | 2,873.0 | **33.760** | vDSO page; 100k |
| open+close `/tmp` | 43,486.8 | 28,571.1 | 0.657 | matched; 2k |
| write 1 B `/tmp` | 36,861.5 | 6,532.3 | 0.177 | **not matched** (native `SYS_WRITE_FILE`) |
| write 64 B `/tmp` | 56,618.8 | 12,883.3 | 0.228 | **not matched** |
| read 1 B `/tmp` | 7,285.2 | 5,872.5 | 0.806 | matched; 4k |
| `mmap` 4 KiB | 246,871.2 | 155,367.6 | 0.629 | matched; 2k |
| `mmap` 32 MiB | 1,493,882,944 | 1,120,074,478 | 0.750 | one call, eager pages |
| touch 32 MiB | 4,227.5 | 4,777.2 | 1.130 | per page, 8,192 pages |
| `sched_yield` (1 task) | 4,443.0 | 4,337.9 | 0.976 | 10k |
| `sched_yield` (2 tasks) | 40,705,746.3 | 32,071,807.9 | 0.788 | 100 iters; quantum-bound |
| open+close `/disk` | 69,922,653.0 | 71,436,283.4 | 1.022 | ATA-bound; 2k |
| write 1 B `/disk` | 300,316,600.7 | 275,202,842.0 | 0.916 | ATA-bound; 100; not matched |
| write 64 B `/disk` | 333,391,353.3 | 283,924,828.0 | 0.852 | ATA-bound; 100; not matched |
| read 64 B `/disk` | 48,946,140.1 | 54,210,535.9 | 1.108 | ATA-bound; 1k |

Linux-only probes (same 3 boots):

| workload | median cyc/op | per-run range |
|---|---:|---:|
| `futex(FUTEX_WAKE)` no waiter | 7,743.5 | 7,741.8..14,256.9 |
| `futex(FUTEX_WAIT)` value mismatch | 8,440.8 | 6,060.1..10,681.8 |
| `clock_gettime(CLOCK_MONOTONIC)` | 6,691.5 | 6,235.7..8,738.2 |
| `mmap` 64 MiB (Linux only) | 3,131,399,836 | 2,877,274,268..4,315,466,890 |
| touch 64 MiB (per page, Linux only) | 5,023.1 | 3,801.7..7,199.8 |

The host was heavily loaded in this dataset (Linux `getpid` 2,899 cyc/op
versus 889 in the quieter baseline below), which is exactly why only the
within-boot ratios are used. The vDSO `getpid` reads 158.3 here versus 28.5
in the fast-path table: this table is a median of three loaded boots, while
the fast-path harness keeps the minimum over repeated executions. A later
one-boot `--quick` sanity check on the rebuilt tree (`a17-final-quick`)
reproduced getpid at Linux/native = 30.1 and read 1 B at 1.46; it is a single
noisy sample and is not used as evidence.

## A17 baseline of the same suite

Pre-change kernel and userland, 3 boots, medians
(`tests/perf/results/a17-base-full/`, taken in a quieter window).

| workload | native cyc/op | Linux cyc/op | Linux/native |
|---|---:|---:|---:|
| getpid (`int 0x80`) | 3,911.5 | 889.5 | 0.227 |
| getppid (`int 0x80`) | 3,870.5 | 896.5 | 0.232 |
| open+close `/tmp` | 18,678.8 | 7,578.0 | 0.406 |
| write 1 B `/tmp` | 64,061.2 | 2,567.7 | 0.040 |
| write 64 B `/tmp` | 65,559.8 | 6,099.5 | 0.093 |
| read 1 B `/tmp` | 8,031.2 | 2,656.7 | 0.331 |
| `mmap` 4 KiB | 41,685.1 | 59,618.4 | 1.430 |
| `mmap` 32 MiB | 348,062,144 | 376,068,896 | 1.080 |
| touch 32 MiB | 1,370.4 | 1,015.4 | 0.741 |
| `sched_yield` (1 task) | 4,202.8 | 1,420.5 | 0.338 |
| `sched_yield` (2 tasks) | 25,522,797.8 | 25,329,370.8 | 0.992 |
| open+close `/disk` | 7,487,749.0 | 7,463,485.3 | 0.997 |
| write 1 B `/disk` | 89,672,675.5 | 42,977,148.3 | 0.479 |
| write 64 B `/disk` | 131,450,471.8 | 46,762,218.9 | 0.356 |
| read 64 B `/disk` | 14,015,474.8 | 6,275,617.1 | 0.448 |

Ratio change (final / baseline, using the within-boot Linux/native ratios;
larger is better for native):

| workload | A13-style baseline ratio | A17 ratio | change |
|---|---:|---:|---:|
| getpid | 0.227 | 18.316 | **80.7x** |
| getppid | 0.232 | 33.760 | **145.5x** |
| read 1 B `/tmp` | 0.331 | 0.806 | 2.4x closer |
| `sched_yield` (1 task) | 0.338 | 0.976 | 2.9x closer |
| write 1 B `/tmp` (not matched) | 0.040 | 0.177 | 4.4x closer |
| write 64 B `/tmp` (not matched) | 0.093 | 0.228 | 2.5x closer |
| open+close `/tmp` | 0.406 | 0.657 | 1.6x closer |

`mmap` and page-touch ratios moved in both directions between sessions
(e.g. `mmap` 4 KiB was 1.43 in the baseline and 0.63 here); they are
allocation/host-load bound, not ABI evidence. The two-task `yield` row is
quantum-bound and moved from 0.992 to 0.788 in this loaded session; it is not
used as evidence of entry cost.

## A17 entry-point results

Final kernel, two boots x 3 executions, minimum cycles/op
(`tests/perf/results/a17-final-fast/summary.md`).

| workload | native cyc/op | Linux counterpart | Linux cyc/op | Linux/native |
|---|---:|---|---:|---:|
| getpid (vDSO page) | 28.5 | getpid | 1,646.6 | **57.840** |
| getpid (raw v2 `syscall`) | 1,622.2 | getpid | 1,646.6 | 1.015 |
| getpid (lean `int 0x80`) | 5,576.7 | getpid | 1,646.6 | 0.295 |
| getppid (vDSO page) | 51.6 | getppid | 872.3 | **16.899** |
| getppid (raw v2 `syscall`) | 1,559.0 | getppid | 872.3 | 0.560 |
| getppid (lean `int 0x80`) | 4,148.5 | getppid | 872.3 | 0.210 |
| uptime (vDSO) | 32.9 | clock_gettime | 1,904.4 | **57.950** |
| uptime (raw v2 `syscall`) | 956.2 | clock_gettime | 1,904.4 | 1.992 |
| uptime (lean `int 0x80`) | 4,895.1 | clock_gettime | 1,904.4 | 0.389 |
| ticks (ring-3 `rdtsc`) | 104.5 | ticks_rdtsc | 97.7 | 0.935 |
| ticks (raw v2 `syscall`) | 930.1 | ticks_rdtsc | 97.7 | 0.105 |
| ticks (lean `int 0x80`) | 4,780.4 | ticks_rdtsc | 97.7 | 0.020 |
| read 1 B (raw v2 `syscall`) | 5,110.3 | read 1 B | 2,517.2 | 0.493 |
| read 1 B (lean `int 0x80`) | 6,537.4 | read 1 B | 2,517.2 | 0.385 |
| sched_yield (raw v2 `syscall`) | 1,869.3 | sched_yield | 1,406.4 | 0.752 |
| sched_yield (lean `int 0x80`) | 5,373.5 | sched_yield | 1,406.4 | 0.262 |

Cross-session ranges for the same rows (min-of-reps sessions `min1`, `min2`,
`min5`, `min7`): vDSO `getpid` 16.6-67.9 cycles and Linux `getpid`
552-2,460, so the vDSO ratio was 27-64x; raw v2 `getpid` 519-1,856 versus
Linux 552-2,466 (ratio 0.94-1.70); raw v2 `sched_yield` 1,367-4,252 versus
Linux 923-3,099 (ratio 0.55-1.07). The host-load noise is larger than any
entry difference between native and Linux; the vDSO advantage is far outside
it.

A single boot on the final rebuilt tree (`a17-final-build-fast`) reproduced
the same shape under a heavier host: vDSO `getpid` 29.2x, `getppid` 40.9x,
`uptime` 126.6x (Linux `clock_gettime` happened to measure 4,106 cycles in
that boot), raw v2 `getpid` 0.996, raw `getppid` 1.227, raw `sched_yield`
0.944, read 1 B 1.427 (native faster in that sample), and lean `int 0x80`
3.1-4.2x slower than v2. It is one boot and not used for the headline
numbers, but it shows the rebuild did not change the result.

### What the entry-point table proves

* The vDSO calls are a page read (plus `rdtsc` for `ticks`): they need no
  trap, and they beat the Linux syscall by 17-58x in this emulator.
* The raw v2 entry and the Linux entry are doing comparable work. The `getpid`
  ratio is 1.015; `getppid` at 0.560 is the odd row (Linux `getppid` measured
  872 while Linux `getpid` measured 1,646 in the same binary), and across
  sessions the raw-entry ratios straddle 1. Treat native/Linux raw-entry cost
  as **parity within host noise**, not a win.
* `ticks` is identical on both sides (ring-3 `rdtsc`, 104.5 vs 97.7), which is
  the control that shows the timer reading itself is ABI-free.
* The lean `int 0x80` entry is 2.7-5.1x more expensive than v2 for the same
  syscall in the same binary. The dedicated entry removed the generic
  dispatch path, but it cannot remove the `int`/`iretq` privilege transition;
  under TCG that transition is the dominant cost.

## A17 dedicated `int 0x80` entry before/after

`tests/perf/legacy_int80_bench.rs` uses only ABI v1, so the identical binary
boots on the baseline kernel (generic `isr_common` -> `interrupt_dispatch` ->
`syscall::dispatch`) and the A17 kernel (lean `isr128` ->
`dispatch_native`). Two interleaved base/new boot pairs, 3 executions each,
minimum kept.

Two interleaved base/new boot pairs, 3 executions each, minimum kept
(`tests/perf/results/a17-final-legacy-{base,new}-p{1,2}/`). `spin`
is the in-boot guest-only control loop (cycles/iteration); the last two
columns divide each row by its boot's spin cost to remove the host-speed
factor.

| row | base p1 | new p1 | base p2 | new p2 | spin base/new p1 | spin base/new p2 | norm. p1 | norm. p2 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| getpid (`int 0x80`) | 8,185.0 | 8,727.4 | 5,973.7 | 10,170.3 | 15.1 / 18.1 | 11.3 / 21.4 | 0.89 | 0.90 |
| getppid (`int 0x80`) | 9,192.7 | 6,433.0 | 6,086.4 | 9,540.0 | 15.1 / 18.1 | 11.3 / 21.4 | 0.58 | 0.83 |
| uptime (`int 0x80`) | 9,404.2 | 5,426.3 | 8,343.6 | 8,828.5 | 15.1 / 18.1 | 11.3 / 21.4 | 0.48 | 0.56 |
| ticks (`int 0x80`) | 9,593.3 | 6,432.8 | 8,043.7 | 7,420.1 | 15.1 / 18.1 | 11.3 / 21.4 | 0.56 | 0.49 |
| yield (`int 0x80`) | 10,004.3 | 9,031.3 | 9,238.9 | 5,208.2 | 15.1 / 18.1 | 11.3 / 21.4 | 0.75 | 0.30 |

The raw pairs straddle 1 (0.56-1.70x) because the host ran 1.9x slower during
the second "new" boot (spin 21.4 vs 11.3). Normalising by the in-boot spin
control puts every row below 1 (0.48-0.90 for the four getpid/uptime/ticks/
getppid rows in both pairs; yield 0.30-0.75), which is consistent with the
expected saving of ~12 push/pop pairs plus one dispatch branch. The spin
control is a crude normaliser, so this is treated as **suggestive, not
conclusive**: the dedicated entry is strictly less work and is not measurably
slower, but the `int`/`iretq` transition, not the dispatcher, is the dominant
cost and it is unchanged. The decisive ABI change is v2 `syscall` + the vDSO.



The measured change is within the host noise band; the lean entry is not
measurably faster than the generic entry under TCG even though it executes
about 12 fewer push/pop pairs and skips the vector dispatch. The `int`/`iretq`
transition dominates at ~4-5k cycles, so the ABI-level decision for new code
does not depend on this micro-optimisation: v2 `syscall` is used instead.

## A17 correctness and regressions

At the final tree:

* `make test` - BIOS 12/12 and UEFI 12/12, plus the harness selftest: PASS.
* `make test-linux` - static fixture, static glibc, dynamic glibc through the
  in-tree ld.so, PIE, high anonymous/file mmap: 6/6 PASS.
* `make test-threads` - clone/TLS/futex/condvar/timedwait: 7/7 PASS.
* `make test-browser` - 28 PASS, RESULT: PASS (HTML/CSS, `file://`, HTTP,
  scrolling, screenshots, Ctrl+Q).
* `nm`: `__stack_top = 0x3ee000` (3.93 MiB) below the 4 MiB `ASSERT`;
  kernel `.text` ends at `0x1590d6`, below the 2 MiB limit.
* Section sizes at the final build: `.text 0x590d6`, `.rodata 0x1629a6`,
  `.data 0x4ba48`, `.bss 0x6449a`; `__kernel_end = 0x36e000`.

## A13 historical measurement (`int 0x80` vs Linux `syscall`)

The rest of this document is the A13 study. It is retained because it
established the A13 native entry cost and the Linux hot-path costs; the
current tree no longer uses the `int 0x80` path for newly built native
programs.

### A13 TL;DR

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
* `/disk` open/write/read probes are dominated by FerrumFS + ATA (about
  1.5-17 ms per call under TCG), not by the ABI; they are reported separately
  and are not used as evidence for ABI claims. These A-series numbers were
  measured on the PIO-era kernel; ATA now uses bus-master DMA with a PIO
  fallback, so current storage timings are not directly comparable.
* The native ABI has no fd-based regular-file write, so the write rows compare
  `SYS_WRITE_FILE` (path-based, native) with `write(2)` on an open fd (Linux),
  not identical work. The before/after write improvement is still valid
  because it uses the same Linux workload on the same kernel.

### A13 reproducing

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
`build/ffs2.img` with `hostfs`, builds a disk with `tools/mkdisk.py`,
boots QEMU with a unix serial socket, and runs:

```
run /bin/abibench [all|quick]
linux /disk/bin/abi-bench-linux [all|quick]
spawn /bin/abibench spin
run /bin/abibench yield
linux /disk/bin/abi-bench-linux yield
```

Raw serial logs and machine-generated summaries live in
`tests/perf/results/<tag>/`. The datasets used in the A13 document are:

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

### A13 methodology and fairness rules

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

### A13 environment

* QEMU 8.2.2, `-M pc -cpu max -m 1024`, one IDE disk, `-nic none`,
  `-display none`, unix serial socket. `/dev/kvm` is absent; TCG only.
* Guest: single BSP, PIT 1 kHz (10-tick scheduler quantum), 1 GiB RAM,
  384 MiB FerrumFS in the current tree.
* Host: 4 vCPU Linux 7.0.0-1012-aws. Other work ran concurrently on the host.
* Kernel-calibrated TSC: 2.471-2.667 GHz across the A/B boots, typically
  2.49-2.53 GHz. The kernel calibrates against the PIT for 50 ms at boot and
  prints `TSC x.xxx GHz`; the harness parses that line and converts cycles to
  ns per run. The spread is PIT calibration noise under TCG.

### A13 final native vs Linux table

Optimized kernel, primary 10 paired boots, medians. `ns/op` uses each run's
kernel-calibrated TSC. Ratios below 1 mean Linux is faster.

| workload | native cyc/op | Linux cyc/op | Linux/native | native ns/op | Linux ns/op | note |
|---|---:|---:|---:|---:|---:|---|
| getpid | 3,457.6 | 652.2 | 0.189 | 1,393.7 | 259.8 | matched; 100k |
| getppid | 3,235.4 | 669.6 | 0.207 | 1,295.2 | 266.7 | matched; 100k |
| open+close `/tmp` | 21,912.6 | 5,834.0 | 0.266 | 8,774.6 | 2,338.6 | matched; 2k |
| write 1 B `/tmp` | 36,772.1 | 2,025.1 | 0.055 | 14,767.9 | 814.4 | **not matched** |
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

### A13 baseline table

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

### A13 where the cost comes from

#### Entry and exit

* Native `int 0x80` traps through the IDT: `isr_common` pushes 15 general
  registers plus vector/error (17 qwords), calls `interrupt_dispatch`, pops
  them and executes `iretq`. The native dispatcher also called
  `sched::preempt_point()` after every syscall (an atomic swap plus a
  conditional `yield_now`).
* Linux `syscall` enters `linux_syscall_entry`: `cli`, one global user-RSP
  store, switch to the task's kernel stack, save 9 argument/return registers,
  call `linux_syscall_dispatch`, restore and `sysretq`.
* Under TCG, `int`/`iretq` are emulated through the full interrupt machinery
  and are much more expensive relative to `syscall`/`sysret` than they would
  be on real silicon.

#### Linux per-call work that remained

Even after the optimizations, Linux calls do more work than "return a
constant":

* `group_task()` loads `sched::current()`, checks `thread`, and for a
  CLONE_THREAD sibling looks up the group leader with `sched::task_mut`.
* `sys_read_file`/`sys_write` validate the fd against the group leader's fd
  table, resolve the VFS node, walk user page tables in `copy_from_user`/
  `write_user`, and (for files) call into FerrumFS.
* Path syscalls copy the user string, run `vfs::lookup` (and for `/disk`, the
  FerrumFS directory/inode reads through the ATA driver, bus-master DMA with
  a PIO fallback), then scan fds 3..7.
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

#### A13 optimizations and before/after evidence

Four changes in `kernel/src/linux.rs`:

1. **Path strings without a heap `Vec` and without per-byte walks.**
   `read_cstr` writes into a 512-byte caller `MaybeUninit<u8>` buffer with a
   raw page-validated copy, in 64-byte chunks clipped to page boundaries, and
   stops at the first NUL.
2. **Reads without a per-call allocation.** `sys_read_file` uses a 4 KiB
   stack scratch buffer (`MaybeUninit`, only the current chunk initialized)
   and loops up to the old 64 KiB cap.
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
observed noise band. The replication set (`ab-final-*`, 10 different paired
boots) measured: open+close 0.558, write 1 B 0.572, write 64 B 0.779,
read 1 B 0.746, `clock_gettime` 0.621. Two independent sessions agreeing
within a few points is the strongest A13 evidence.

### A13 caveats

* **TCG, not hardware.** QEMU TCG emulates `int`, `syscall`, `sysret`, `iretq`,
  port I/O and page-table walks. Relative costs are not real-CPU cycle counts.
  In particular, TCG over-charges IDT/`iret` entry.
* **No KVM.** `/dev/kvm` is absent on this machine; the OS cannot be measured
  at native speed here. Do not extrapolate these ns/op values.
* **Host load.** The host is shared. Absolute cycles/op varied by up to ~3x
  between measurement sessions. Only paired/interleaved ratios are used for
  before/after claims.
* **TSC calibration noise.** The kernel calibrates the TSC with a 50 ms PIT
  window; observed frequencies were 2.471-2.667 GHz across boots. Each run's
  ns/op uses its own TSC; cycles/op are unaffected.
* **Single BSP.** No SMP, no parallel syscall load, no cross-CPU TLB
  shootdowns.
* **`/disk` is ATA-bound.** A FerrumFS `write` syncs through the block layer
  (now bus-master DMA with a PIO fallback); the ~15 ms figure was measured on
  the PIO-era kernel and is historical.
* **Writes are not matched.** The native ABI has `SYS_WRITE` for console,
  pipe and socket fds only; its regular-file write is the path-based
  `SYS_WRITE_FILE`. The native write rows therefore include a path lookup and
  file creation that the Linux fd `write` does not. A17 reduced that cost but
  did not change the API mismatch.
* **Native read cost includes implementation details.** `sys_read` caps each
  read at 512 bytes while the Linux path uses a 4 KiB chunk buffer.
* **32 vs 64 MiB mmap.** The native VA window cannot express a 64 MiB mapping;
  the matched row is 32 MiB and the 64 MiB row is Linux-only.
* **One kernel configuration.** These numbers are for the tree at the time of
  measurement, with 1 GiB guest RAM, one BSP, FerrumFS and the ATA driver.

### A13 what the numbers do and do not prove

They **did** show, for this kernel under TCG:

* the Linux `syscall/sysret` entry path is cheaper than native `int 0x80` for
  the same trivial call;
* four concrete Linux hot-path allocations/copies were measurable and were
  removed, with per-pair medians of -23% to -45% on the affected workloads in
  two independent 10-pair sessions;
* page mapping and page touching are ABI-neutral;
* with two runnable tasks, `sched_yield` is dominated by the scheduler
  quantum, not the syscall ABI.

They did **not** show how either ABI performs on real x86_64 hardware, nor
that Linux is intrinsically faster than the native ABI as a whole. A17
replaced the native entry and answered the entry question directly: a
`syscall`/`sysret` native path reaches parity with Linux, and the vDSO page
makes the clock/id calls cheaper than any syscall.
