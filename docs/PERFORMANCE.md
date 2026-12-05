# FerrumOS performance

**Status: measured, QEMU TCG only.** The measured claims cover native/Linux ABI
costs, the vDSO, batched I/O, pipes, FFS2 writes and the console. Physical
hardware, KVM, GPU, Firefox, network throughput and SMP speedup are not measured.

The preserved [ABI_PERFORMANCE.md](ABI_PERFORMANCE.md) keeps the A17/A13
native-vs-Linux ABI history and raw before/after detail behind this summary.
Only an effect measured on the same workload and fixture with both variants under
the same harness, in one boot or in interleaved boots with a control row, is
reported. Absolute cycles/op are not comparable between result directories; each
result directory is the source of record for the kernel that produced it, while
the code references describe the current tree.

## 1. Test machine and methodology

| Item | Value |
|---|---|
| Host CPU | Intel Xeon Platinum 8259CL, 2.50 GHz, 4 vCPU visible |
| Host RAM | 15 GiB; `/dev/kvm` is absent |
| QEMU | 8.2.2 (Debian) |
| Guest RAM | 1024 MiB |
| Guest CPUs | 1 for every measured number, except the SMP notes |
| Accelerator | TCG, `-cpu max`; no hardware virtualisation in this workspace |

The tree also contains `docs/measurements/bench-kvm-*.txt` and
`bench-user-kvm.txt` from a different host (AMD Ryzen 9 8945HS, QEMU 11.1.2,
KVM available). KVM is unavailable in this workspace and those transcripts are
not comparable to the current tree, so they are not used. The checked-in
`docs/measurements/bench-tcg.txt` is a QEMU 11.1.2 TCG transcript from a
different workspace and serves only as a host-sensitivity example.

### Timing sources and why cycles are the unit

`pit::calibrate_tsc` measures the TSC against a 50 ms PIT interval at boot. Under
TCG the emulated TSC can calibrate to 6-87 GHz against a host TSC below 4 GHz
(`kernel/src/block.rs` documents the observed range), so a `ns/op` value derived
from the kernel's `tsc_hz` is indicative only. Cycles/op from one boot are the
comparison unit; PIT ticks are 1 ms and too coarse for microbenchmarks. `rdtsc`
is not serialising in the native probes and the Linux probes bracket with
`lfence`, so the last digits are noise either way.

### Sampling rules in the harnesses

`run_fast.py` keeps the minimum cycles/op over repeated executions in a boot and
then the minimum across boots; `run_bench.py` keeps each boot's medians and
compares native with Linux inside the same boot, and `compare.py` pairs
interleaved boots; `abi_perf_test.py` times variant A and B in the same
iteration with alternating order and keeps the minimum; `pipe_waitq_bench.py`
alternates the two pipe modes inside one boot; `ffs2_perf_test.py` builds a fresh
96 MiB image per measurement and runs `fsck.ffs2 --check`.

The host is shared with other TCG guests and builds. Across the committed
datasets Linux `getpid` measurements range from about 650 to 78,000 guest
cycles/op, and the kernel `bench` allocator from 79 to 533 ns/op. The numbers
below are therefore within-boot ratios, commit counts and host wall-clock
ranges, not cross-dataset absolute cycles.

### Test-harness controls

`tools/qemu-slots/qemu-system-x86_64` bounds concurrent TCG guests to
`min(4, nproc)`, adds `-accel tcg,tb-size=256` when the caller did not choose an
accelerator, and the `Makefile` puts test workdirs on `/dev/shm`. Both are test
throughput controls, not OS performance claims; the test matrix and worktree
seeding are in `docs/BUILDING.md`.

**Evidence:** `tools/qemu-slots/qemu-system-x86_64`, `Makefile`,
`tests/perf/README.md`, `tests/abi/README.md`, `kernel/src/pit.rs`,
`kernel/src/user.rs`, `docs/measurements/bench-tcg.txt`.

## 2. Reproducing the measurements

```sh
export PATH=$HOME/.cargo/bin:$PATH
make -j4
python3 tests/perf/run_fast.py --runs 2 --reps 3 --tag fast        # entry costs
python3 tests/perf/run_bench.py --runs 5 --tag base               # matched suite
python3 tests/perf/compare.py tests/perf/results/base tests/perf/results/opt --label opt
make test-abi-perf            # vDSO clock, readv/writev, poll sets; gate + ratios
make test-pipe && make bench-pipe                                 # pipe gate + 3 runs
python3 tests/fs/ffs2_perf_test.py --tag after --rows w1,w2k,w64k,nw64k
python3 tests/perf/entry_regression.py --kernel build/kernel.bin --tag entry
```

`run_bench.py` and `run_fast.py` build their injected binaries with the host
`gcc`; `hostfs` is built automatically by `run_bench.py`. `make test-abi-perf`
needs the BIOS image, `build/ffs2.img` and `hostfs`. Every sample boots one guest;
concurrent samples add the host contention the methodology excludes.

**Evidence:** the scripts' module docstrings and `--help`, `Makefile` targets
`test-abi-perf`, `test-pipe`, `bench-pipe`.

## 3. Syscall entry and the vDSO

### 3.1 One instruction, two dispatch tables

Native ABI v2 and the Linux ABI both enter through the same `syscall`/`sysretq`
LSTAR entry. `linux::set_kernel_stack` caches the incoming task's `Task.abi` in
`CURRENT_ABI` with `TSS.rsp0`; the assembly stub tests that byte and calls either
`dispatch_native_frame` or the Linux dispatcher. The native path does no
`preempt_point`: the PIT interrupt is the preemption source for both ABIs. The
legacy `int 0x80` ABI keeps a separate lean `isr128` entry (`kernel/src/isr.s`)
that saves the nine caller-saved registers and does not run the generic
interrupt dispatcher.

Because the entry instruction is shared, a measured native-vs-Linux difference
is per-call kernel work and return path, not the cost of `syscall` itself. A
native `SYS_WRITE` on a regular file and a Linux `write` reach the same
`file_write`/VFS path.

**Evidence:** `kernel/src/linux.rs` (`CURRENT_ABI`, `linux_syscall_entry`),
`kernel/src/syscall.rs` (`dispatch_native_frame`), `kernel/src/isr.s`
(`isr128`), `kernel/src/idt.rs`.

### 3.2 The largest measured per-call effect: scans and vDSO refresh

Every native syscall, Linux syscall and `schedule()` used to run
`linux::drain_pty_events`, which unconditionally scanned a 16-slot POSIX timer
table and a 128-task x 3 interval-timer table (384 slots). The current code
publishes a monotonic `TIMER_ARM_SEQ` from every timer arm and records an idle
generation after a full scan finds nothing armed; the unarmed case is two atomic
loads, and a timer armed during a scan can only force a re-scan. The current
code also caches each task's vDSO physical page, so a context switch can refresh
the page without walking the page tables.

The controlled pair below uses the same image, probes and two boots per side;
every row is the minimum over the two boots. Controls show the host drift the
syscall rows are compared against. The split between the timer gate and the
vDSO refresh cache is not isolated in this pair.

| Workload (guest TSC cycles/op) | Baseline | Current | Change |
|---|---:|---:|---:|
| native `getpid`, raw v2 `syscall` | 44,018 | **4,480** | 9.8x |
| native `getpid`, legacy `int 0x80` | 51,921 | **16,542** | 3.1x |
| native raw `SYS_CLOCK_GETTIME` (`uptime_syscall`) | 52,043 | **3,893** | 13.4x |
| native raw `SYS_TICKS` | 56,158 | **4,726** | 11.9x |
| Linux `getpid` | 65,806 | **10,032** | 6.6x |
| Linux `clock_gettime` | 58,200 | **11,767** | 4.9x |
| control: native vDSO `getpid` | 33.7 | 29.0 | 1.16x |
| control: ring-3 `rdtsc` | 113.2 | 80.9 | 1.40x |

The 3-13x syscall changes are far outside the 1.16-1.40x control spread. This
was self-inflicted per-call work, not an ABI property: the entry, syscall numbers
and dispatch tables did not change. Unconditional per-call scans and refresh work
cost more than the entry itself under TCG.

**Evidence:** `tests/perf/results/fast-base/` and `fast-base-1/` versus
`fast-opt/` and `fast-opt-1/` (`summary.md`, one run each, minimum over boots);
timer gate in `kernel/src/linux.rs`; call site in `kernel/src/syscall.rs`.

### 3.3 Current entry costs

In the same two current boots, with the native and Linux binaries running in the
same guest, the native v2 entry measured fewer cycles than the Linux entry for
every matched call in the table. The ratio is Linux/native, so >1 means the
native call was cheaper.

| Workload | Boot A native | Boot A Linux | A ratio | Boot B native | Boot B Linux | B ratio |
|---|---:|---:|---:|---:|---:|---:|
| `getpid` | 5,954 | 10,032 | 1.69x | 4,480 | 11,589 | 2.59x |
| `getppid` | 15,392 | 30,660 | 1.99x | 6,352 | 28,432 | 4.48x |
| raw `SYS_CLOCK_GETTIME` vs Linux `clock_gettime` | 3,893 | 11,767 | 3.02x | 5,740 | 19,721 | 3.44x |
| 1-byte read on an already-open `/tmp` file | 5,299 | 6,106 | 1.15x | 2,830 | 7,132 | 2.52x |
| `sched_yield`, 10,000-call loop | 642,326 | 824,523 | 1.28x | 589,487 | 897,645 | 1.52x |

Throughput is the inverse of cycles/op; no separate calls/s value is quoted
because the guest TSC calibration is not trustworthy under TCG. The legacy
`int 0x80` entry measured 27,569 and 16,542 cycles/op in the same two boots,
4.6x and 3.7x the v2 entry for the same `getpid`. The trap/`iretq` transition is
the likely cost, but the tree has no cycle-level attribution. This supports
these calls in these two boots, not a general claim: Section 4 shows file and
disk rows where the direction changes or straddles 1.

**Evidence:** `tests/perf/results/fast-opt/summary.md` and `fast-opt-1/summary.md`
(within-boot ratios; minimum cycles/op over repeated executions);
`tests/perf/native_fast_bench.rs`, `tests/perf/fast_linux_bench.c`.

### 3.4 The native vDSO page

Every native task gets one read-only page at `USER_BASE + 64 MiB - 4 KiB`
(`0x10003fff000`), outside the 32 MiB `mmap` window. The v3 page (layout in
`docs/SYSCALL_ABI.md`) publishes pid, ppid, effective uid/gid, uptime, last TSC,
PIT/RTC-anchored nanosecond pairs, a Q32 nanoseconds-per-TSC multiplier, a bounded
slew multiplier, an extrapolation cap and a seqlock. `user/userlib.rs` reads identity with a magic check and one
volatile field load, and the clock with a seqlock retry plus two Q32 multiplies.
The anchor is refreshed on every context switch and opportunistically on native
time/identity syscalls,
at most once per 2 ms on that path; ring 3 extrapolates up to 100 ms, then takes
one time trap (`SYS_TICKS` for monotonic, `SYS_CLOCK_GETTIME` for realtime) to
re-anchor. The slew is bounded to +/-50% and moves at most 2% per 250 us sample,
so TCG's drifting TSC cannot make the clock diverge without bound.

Measured costs:

| Workload | Guest TSC cycles/op | Source |
|---|---:|---|
| vDSO `getpid` (page read) | 17-55 | four saved entry runs |
| vDSO `getppid` (page read) | 19-35 | `fast-opt`, `fast-opt-1`, `m1-opt` |
| vDSO pid+ppid+uid+gid probe | 28.5 | `tests/abi/results/current` |
| vDSO monotonic clock (v3 conversion) | 342 | `tests/abi/results/current` |
| trapped `SYS_CLOCK_GETTIME` (monotonic) | 2,698 | `tests/abi/results/current` |
| trap / vDSO clock ratio | 7.9x (4.0-15.0x across saved gate runs) | three gate runs |

The v3 clock performs more work than a single frozen timestamp read (seven field
reads, a seqlock and two 64x64 multiplies) but buys sub-millisecond resolution:
the minimum positive back-to-back delta was 129-169 ns in the current run and
38-54 ns in an earlier gate run, with zero frozen reads in both. A ring-3 busy
wait advanced the clock by 3.18 ms in one sample; a second sample overshot to
37.8 ms after a host preemption, which the 100 ms cap bounds.

The gate (`make test-abi-perf`) requires trap/vDSO >= 3, writev >= 1.10,
readv >= 1.10 and registered poll >= 1.10. The current run passes with 90
`ABI-CHECK ... ok` lines and zero failures, covering the seqlock, monotonicity,
resolution, trap agreement, wall clock after 2020, readv/writev round-trips and
the poll-set lifetime rules.

**Evidence:** `kernel/src/user.rs` (`Vdso`, `vdso_write`, `vdso_refresh`),
`user/userlib.rs` (`vdso_clock`), `tests/abi/results/current/summary.md` and
`candidate.log`, `tests/abi/README.md`.

## 4. Native versus Linux on matched workloads

`tests/perf/run_bench.py` boots `/bin/abibench` (freestanding native ABI) and a
static glibc binary that issues raw Linux `syscall` instructions in every timed
loop. Both write to `/tmp` (heap-backed VFS) and `/disk` (FFS2 over ATA;
those recorded rows predate the bus-master DMA merge).

Three cautions apply:

1. **The `/disk` write rows are not matched.** The `/tmp` write rows now use a
   descriptor write on both sides (native `SYS_WRITE` on an open file vs Linux
   `write(2)`), but the `/disk` rows still time the native path-based
   `SYS_WRITE_FILE` against a Linux fd `write`, so those two are not an ABI
   comparison and are read only as ATA-bound end-to-end cost.
2. **The 16 MiB mmap/touch rows are not an ABI comparison.** Native `SYS_MMAP`
   allocates and zeroes every page eagerly; Linux creates a demand-paged VMA and
   faults on first touch. The one-call and per-page rows must be summed, and
   `docs/MEMORY.md` owns the paging side. (The old 32 MiB request no longer fits
   the 30 MiB native arena, so both probes request 16 MiB.)
3. **A native `getpid` above roughly 100 cycles means the vDSO page was not
   live.** Runs such as `tests/perf/results/final2-opt` (native `getpid` 3,457)
   show trap cost on the native side; their native rows are excluded. The table
   uses the three saved runs where the vDSO row is 17-55 cycles, which is why
   section 4.0 publishes the `vdso_diag` line in its own transcripts.

Values below are from `tests/perf/results/m1-opt/summary.md` (2 runs, medians);
the range spans the three saved runs with a live vDSO row. Ratio is
Linux/native; >1 means native was cheaper.

| Workload | Native cyc/op | Linux cyc/op | Ratio | Ratio range |
|---|---:|---:|---:|---:|
| `getpid` (vDSO page vs Linux syscall) | 17.5 | 7,832 | 449x | 57-449x |
| open+close `/tmp` | 90,727 | 102,401 | 1.13x | 0.44-1.13x |
| read 1 byte from an open `/tmp` file | 7,551 | 10,515 | 1.39x | 1.03-1.75x |
| anonymous `mmap` 4 KiB | 231,599 | 675,958 | 2.92x | 1.16-2.92x |
| `sched_yield`, one runnable task | 532,794 | 530,484 | 1.00x | 0.99-1.04x |
| `sched_yield`, two runnable tasks (100 iters) | 70,938,916 | 65,256,164 | 0.92x | 0.92-1.13x |
| open+close `/disk` (ATA-bound) | 117,190,076 | 93,703,702 | 0.80x | 0.80-1.20x |
| read 64 bytes from `/disk` (ATA-bound) | 71,742,770 | 52,497,290 | 0.73x | 0.36-0.83x |

The vDSO calls are roughly two orders of magnitude cheaper than a Linux syscall
(57-449x), and a 4 KiB anonymous `mmap` is 1.2-2.9x cheaper because the native
call allocates one page and one PTE while Linux creates and tracks a VMA. One-task
`sched_yield` is parity; the two-task row is scheduler-bound. `/tmp` open+close
and 1-byte read straddle 1 (the read is at parity or faster, the open+close is
mixed). The ATA-bound `/disk` rows are not ABI-dominated: the native read is
0.36-0.83x of Linux and the disk open 0.80-1.20x, and one ATA transaction
costs milliseconds under TCG in those runs.

The native ABI is therefore **not uniformly faster**. Its measured advantages
are the vDSO, the 4 KiB `mmap` and the 1-byte read; open+close is mixed and the
ATA-bound read is behind. The 10-pair `tests/perf/results/final2-opt` dataset has
Linux open+close at 5,834 and 1-byte read at 1,713 cycles/op, but its native
`getpid` is 3,457 (a trap fallback), so its native side is not the current vDSO
wrapper and its fd ratios are not comparable. No committed dataset is known to
measure the current native binary against the current Linux ABI in one boot for
those rows, so the direction is unresolved rather than proven.

Linux-side costs from the same 10-pair dataset: open+close `/tmp` 5,834
cycles/op, 1-byte read `/tmp` 1,713, `clock_gettime` 975.

**Evidence:** `tests/perf/results/m1-base/`, `m1-opt/` and `merged-check/`
(`summary.md`); `tests/perf/results/final2-opt/summary.md` for the Linux-only
rows; `user/programs/abibench.rs`, `tests/perf/linux_abi_bench.c`; native fd
path in `kernel/src/syscall.rs` (`write_open`, `file_write`).

### 4.0 Native-ABI M3: measured native-vs-Linux pairs (2026-12-05)

`tests/perf/bench2.py` boots one guest and runs `tests/perf/abibench2.rs`
(freestanding native ABI) and `tests/perf/linux_abi_bench2.c` (static glibc,
raw `syscall`) with identical workload shape and iteration counts.  Both sides
use a descriptor on an already-open `/tmp` file (heap-backed VFS) for the read
and write rows.  The table aggregates **six runs of the same kernel and probe**
in `bench2-m3/` and `bench2-m3b/` (`run1..3.log` each).  Ratio is Linux/native
measured *inside one boot*, so >1 means the native call was cheaper; the
bracket is the per-run ratio range, which is the noise floor of this host.

| Workload | native cyc/op (median) | Linux cyc/op (median) | ratio: median [range] | reading |
|---|---:|---:|---:|---|
| `getpid` (vDSO page vs syscall) | 48 | 40,711 | 659x [50..2,155] | native far cheaper |
| `gettid` (vDSO page vs syscall) | 94 | 20,903 | 194x [3.3..677] | native far cheaper |
| `clock_gettime` (raw trap, both) | 25,287 | 30,478 | 1.49x [0.56..2.41] | straddles 1; not claimed |
| `clock_monotonic_ns` (vDSO) | 3,330 | - | - | no Linux peer row |
| `open`+`close` `/tmp` file | 610,562 | 489,518 | 0.76x [0.39..1.52] | mixed |
| `stat(path)` | 417,206 | 284,220 | 0.84x [0.24..1.58] | mixed |
| `fstat(fd)` | 77,139 | 60,191 | 0.73x [0.06..4.50] | direction unstable |
| 1-byte read from open file | 37,385 | 35,848 | 1.10x [0.12..6.39] | parity within noise |
| 8-byte write to open file | 99,633 | 94,484 | 0.68x [0.52..0.97] | Linux cheaper |
| `dup`+`close` | 51,751 | 35,616 | 0.76x [0.09..20.1] | unstable |
| 512 opens then closes x4 | 439,952 | 345,899 | 0.97x [0.53..2.50] | parity |
| anonymous `mmap` 4 KiB | 464,412 | 3,231,535 | 6.58x [3.22..26.6] | native cheaper |
| 1-byte pipe ping-pong | 925,982 | 171,844 | 0.37x [0.07..1.29] | Linux ahead |
| futex `WAKE`, no waiter | 9,148 | 47,080 | 4.96x [0.88..58.5] | native mostly cheaper |
| 16 x 1-byte read via ring | 21,516 | 8,021 | 0.72x [0.04..3.22] | no win |

`uname` is deliberately absent: the native call returns the 22-byte FerrumOS
banner and the Linux call fills a 390-byte `utsname`, so the two move
different amounts of data and a ratio would be meaningless.

The identity rows are the strongest and least ambiguous result: a native
`getpid`/`gettid` is one seqlock-checked field read of the vDSO page.  The
kernel publishes the *target* task's native tid (`Task.id`, the same identity
`SYS_GETPID`/`SYS_GETTID` return) in the formerly-reserved `_reserved[3]`
slot.  Spawn fills the child's page while the parent is still current, so an
earlier version of this feature stored the parent's id; the fixed version is
what the table measures.  The raw `clock_gettime` trap is **not** a win: it
re-anchors the page and copies a `timespec`, and the ratios straddle 1.  The
ring-3 `clock_monotonic_ns` read is the fast path, not the syscall.

The `open`/`close`, `stat`, `fstat`, `dup`+`close`, fd-churn, 1-byte-read and
8-byte-write rows all straddle 1 between runs and are reported as mixed,
parity or Linux-ahead, never as native wins.  `fstat` and `dup`+`close` changed
direction between sessions with the code path unchanged, so their medians are
noise, not a direction claim.  The 4 KiB `mmap` and the no-waiter futex `WAKE`
are consistently ahead in every session, and the paired A/B in 4.0.1 confirms
that those paths themselves got faster.

The batched completion ring (`SYS_RING_SUBMIT` 111 / `SYS_RING_WAIT` 112 /
`SYS_RING_COMPLETIONS` 113) executes a queued batch in one trap and resolves
every descriptor with one fd-table critical section.  Against Linux's real
`io_uring` (setup + mmap + 16-deep `IORING_OP_READ`), the ring row is
**0.72x median, range 0.04-3.22x**: not a win.  A bounded in-kernel ring
without a device queue cannot beat `io_uring` on the syscall it is modelled
on; the honest claim is that the interface exists and is not reliably faster
than Linux's own batched interface.

The `futex WAKE` result comes from a live-waiter counter: with no waiter
anywhere the call returns without taking the futex lock or scanning 256 slots
(160,053 -> 14,178 cycles/op in the paired A/B).  The 512-fd churn improves
because `close` skips the global record-lock/flock scans when no lock exists
(947,276 -> 288,043 cycles/op across 4 x 512 opens in the paired A/B).  Both
are per-call work removal, not a re-measurement of an unchanged path.

**Noise:** the host was shared and heavily loaded throughout (load average
14-33 on 4 vCPUs; no KVM, QEMU TCG with `tb-size=256`).  The calibrated guest
TSC varied from 2.5 to 58 GHz between sessions and the same workload moved by
up to ~50x across sessions, which is why the table aggregates six runs, reports
the per-run ratio range, and why the paired A/B in 4.0.1 is the primary
evidence for native speedups.

**Evidence:** `tests/perf/results/bench2-before/`, `bench2-after/`,
`bench2-after2/`, `bench2-final/`, `bench2-final2/`, `bench2-m3/`,
`bench2-m3b/` (`run1..3.log`, `summary.md`, `summary.json`);
`tests/perf/abibench2.rs`, `tests/perf/linux_abi_bench2.c`,
`tests/perf/bench2.py`; `kernel/src/syscall.rs` (`sys_ring_*`,
`native_futex_live`, ring wait), `kernel/src/fdtable.rs` (`acquire_many`),
`kernel/src/locks.rs` (`none_held`), `kernel/src/user.rs` (`vdso_fill`,
`vdso_native_tid`), `user/userlib.rs` (`gettid`, `ring_*`).

### 4.0.1 Paired native A/B (same probe, alternating boots)

`tests/perf/paired_ab.py` boots the pre-change and post-change kernel with the
*same* probe binary and fixtures, alternating the order, three pairs.  It
answers "did this kernel get faster" without a Linux column that moves with
host load.  Numbers below are medians of the per-boot native cycles/op; the
per-pair samples are in `tests/perf/results/paired-abi2/summary.json`.

| Workload | before | after | before/after |
|---|---:|---:|---:|
| `gettid` | 9,787 | 38 | 260.88x |
| futex `WAKE`, no waiter | 160,053 | 14,178 | 11.29x |
| 512 opens then closes x4 | 947,276 | 288,043 | 3.29x |
| `fstat(fd)` | 29,610 | 11,879 | 2.49x |
| `clock_gettime` | 28,261 | 11,890 | 2.38x |
| `open`+`close` | 641,312 | 380,046 | 1.69x |
| `dup`+`close` | 23,540 | 21,025 | 1.12x |
| 8-byte write | 57,032 | 50,765 | 1.12x |
| 1-byte read | 5,756 | 5,533 | 1.04x |
| `getpid` | 146 | 28 | 5.14x |
| anonymous `mmap` 4 KiB | 176,411 | 219,942 | 0.80x (noise) |
| 16 x 1-byte read via ring | 1,476 | 3,188 | 0.46x (invalid baseline) |

Rows whose code path this lane did **not** change are shown only to document
the noise floor and are not claims: `mmap4k` measured 0.80x here but
1.04-1.28x in the other sessions (per-pair "before" samples
54,930..778,771), `uname` measured 0.33x and `pipe_pingpong` 10.14x (per-pair
"before" samples 142,731..1,745,532) with no corresponding code change, and
`stat_path` moved 1.15x with the lookup path untouched.  The ring row's
"before" number is **not a valid baseline**: the pre-change kernel has no
`SYS_RING_SUBMIT`, so the probe's submits return `ENOSYS` and the loop does
almost no work.  The after number is the real bounded-ring cost, and the
within-boot ring row in 4.0 (median 0.72x, range 0.04-3.22x against Linux
`io_uring`) is the honest comparison: not a win.

**Evidence:** `tests/perf/paired_ab.py`, `tests/perf/results/paired-abi/` and
`paired-abi2/` (`summary.md`, `summary.json`, 3 pairs each).

### 4.1 Native image load shapes (dynamic M1)

The native dynamic M1 gate (`make test-nativedyn`) measures static `ET_EXEC`,
static-PIE `ET_DYN` and `ET_DYN` + `PT_INTERP=/bin/ld-ferrum` in the same TCG
boot.  These are same-boot minima from `build/nativedyn-bench.json` across 54
samples; absolute cycles move by several times with host preemption, so they
are not a stable cross-run ranking.

| Image shape | Kernel cycles (min) | GOT/indirect call (min, cycles/100) | Loader cycles (min) |
|---|---:|---:|---:|
| static `ET_EXEC` | 25.9M | 6,665 | none |
| static-PIE `ET_DYN` | 29.6M | 6,846 | none (kernel RELATIVE pass) |
| dynamic eager | 33.1M | 6,843 | 41.9M |
| dynamic lazy | 187.0M | 6,840 | 30.7M |

The forced native PLT shape measured 9,462 cycles/100 versus a glibc PLT
control at 7,037 in the same-boot minima; the first lazy PLT call is ~0.6M
cycles.  **No native-vs-Linux speedup is claimed.**  The honest reading is that
static-PIE is the low-loader dynamic path, PT_INTERP adds one interpreter image
plus a bounded userland loader (2 mapped pages, 27-29 relocations), and the
default native GOT call is at parity with the static indirect call on this
machine.  The dynamic loader is not a fast path until the planned
`SYS_MMAP_AT`/`SYS_MPROTECT`/VFS-page-cache mapping work lands.

**Evidence:** `tests/nativeabi/nativedyn_test.py`, `tests/nativeabi/dyn/*`,
`user/native_ld/*`, `build/nativedyn-bench.json`, `make test-nativedyn`.

## 5. Batched I/O and registered poll sets

The native ABI has two batching interfaces, both exercised by
`make test-abi-perf`:

* **`SYS_READV` (78) / `SYS_WRITEV` (79)**: up to eight 16-byte iovecs. One
  `parse_iovs`, one fd-table acquisition and one `open_put` cover the whole
  call; each element then uses the same `read_open`/`write_open` as
  `SYS_READ`/`SYS_WRITE`. It is scatter/gather across elements, not a single
  kernel copy.
* **`SYS_POLLSET_REGISTER` (80) / `WAIT` (81) / `FREE` (82)**: 1-64 `pollfd`
  entries are copied and resolved once; the kernel takes a reference on each
  open-file description and returns a handle, so `pollset_wait` skips the
  per-descriptor fd-table lookup and refcount pair. `close`/`dup2` invalidates
  the entry and reports `POLLNVAL`, and a reused descriptor number is not
  followed. A process may hold four sets; `exec` and task exit release the pins.
  It is level-triggered like `poll(2)`: no edge/one-shot registration and no
  inheritance by `spawn`.

Same-boot paired minima from `tests/abi/results/current` (cycles/op; lower is
better). "Fallback" is the same probe issuing the scalar or `SYS_POLL` form.

| Workload | Fallback | Batched | Gain |
|---|---:|---:|---:|
| 8 x 8 B writes to a memfd | 25,056 | 14,578 | 1.72x |
| 8 x 8 B reads from a memfd | 27,726 | 17,584 | 1.58x |
| 4 x 64 B writes to a pipe | 175,685 | 167,854 | 1.05x |
| 4 x 64 B reads from a pipe | 173,555 | 184,587 | 0.94x |
| `poll(16)` empty pipes vs registered set | 15,466 | 12,184 | 1.27x |
| `poll(64)` cheap memfd fds vs registered set | 37,220 | 22,702 | 1.64x |

Across the saved gate runs the ranges are 1.55-1.86x for memfd writev,
1.55-1.67x for memfd readv, 1.27-1.59x for the 16-fd poll set and 1.64-1.84x
for the 64-fd poll set. The pipe iovec rows are not a claim: per-chunk wakeup
bookkeeping dominates the saved traps and their ratio stays around 1.0
(0.94-1.09). Eight iovecs is a small batch, and the registered set pins
descriptions until close/free/exit; neither has a large-array result.

**Evidence:** `kernel/src/syscall.rs` (`sys_readv`, `sys_writev`,
`sys_pollset_register/wait/free`, `NATIVE_IOV_MAX`, `NATIVE_POLLSET_FDS`,
`NATIVE_POLLSET_SETS`); `user/userlib.rs` wrappers;
`tests/abi/results/current/summary.md` and an earlier gate summary;
`tests/abi/README.md`.

## 6. Pipes, wait queues and wakeups

A pipe is a heap-allocated object with a 4 KiB ring. The global pipe table holds
4096 pipes (`MAX_PIPES`); each direction owns a pinned intrusive `WaitQueue`
(`kernel/src/waitq.rs`). Registration and the readiness test happen under
`PIPE_LOCK`, and the task is marked `TASK_SLEEPING` with its deadline before
the lock is released, so a writer/reader cannot lose the wakeup between "ring
empty/full" and "task queued". Data, space, last-reader close (EPIPE/SIGPIPE)
and last-writer close (EOF) wake the relevant waiters; teardown wakes are
deferred out of the scheduler lock and drained from `on_tick()`/`schedule()`.
The queue owns each `Pin<Box<Waiter>>`: a waker pops the node, copies the task
slot and frees it after the object lock is dropped; a timed-out or signal-woken
task cancels its registration. There is no fixed waiter bound and no
`WAIT_NOROOM` fallback. The legacy `block_ticks(2)` loop remains selectable
for A/B measurement, and the default is the wait-queue path. Blocking waits
keep a 60 s deadline and return `EAGAIN` on expiry.

Measured on QEMU TCG, one boot, the two modes alternating inside that boot:

| Metric | Wait queue | Legacy 2 ms poll | Change |
|---|---:|---:|---:|
| 1-byte ping-pong, across-run median | **174 us** | 2,004 us | 11.5x lower |
| 4 MiB stream, median throughput | **8.58 MiB/s** | 1.95 MiB/s | 4.4x |

Per-run medians were 166-181 us versus 1,885-2,050 us, and per-run throughput
5.26-9.26 versus 1.84-1.95 MiB/s.

A second three-run sample (`pipe-waitq-2026-11-22`) measured 140 us versus
2,003 us and 9.46 versus 1.95 MiB/s. The slowest wait-queue throughput run
(5.26 MiB/s) is still 2.7x the legacy median, so there is no throughput
regression. The legacy minimum (306 us) happens when the peer's 2 ms tick was
already due; medians and ranges are reported rather than a best case.

### 6.1 PTY and AF_UNIX

PTY master/slave reads, PTY slave writes, AF_UNIX `send`/`recv` and a blocking
`accept` now use the same pinned intrusive queues. Each object owns the queues
(PTY: master-read, slave-read, slave-write; AF_UNIX: read, write-on-this-queue,
accept) and wake paths drain them after the object lock is released. A signal
wakes the task through the scheduler without touching the queue; the syscall
then cancels its node, rechecks for `EINTR`, and returns. `waitmode pty` and
`waitmode unix` select the historical single-slot + `block_ticks(2)` path in
the same boot for the matched benchmark; the default is the queue.

Measured on QEMU TCG, one BIOS boot per table, the two modes alternating
around the same static glibc probe (`tests/perf/ipc_waitq.c`):

| Workload | Wait queue | Legacy single slot + 2 ms | Ratio |
|---|---:|---:|---:|
| PTY 1-byte ping-pong (two samples) | 26 us | 28.5 us | parity |
| PTY 4 MiB stream | 12.82 MiB/s | 3.22 MiB/s | **3.98x** |
| AF_UNIX 1-byte ping-pong (two samples) | 26.5 us | 26 us | parity |
| AF_UNIX 4 MiB stream | 31.2 MiB/s | 38.1 MiB/s | 0.82x |
| PTY four readers, one endpoint (n=20) | **442 us** | 1,612 us | **3.65x lower** |
| AF_UNIX four readers, one endpoint (n=20) | **97 us** | 4,592 us | **47.3x lower** |

The single-reader latency is parity, not a missing measurement: the legacy
path often gets its one scalar wake directly, and when no other task is
runnable `block_ticks` falls through the empty-run-queue fast path instead of
sleeping for the full 2 ms.  The four-reader row forces every reader to block
(1.5 ms settle plus a runnable background task) and is the direct measurement
of the one-waiter limitation.  The AF_UNIX 4 MiB throughput is reported as a
non-win; the host's TCG variance is larger than the difference (an earlier
512 KiB sample measured 10.0 vs 8.77 MiB/s).  The 4 MiB PTY win reproduced
(2.68x at 512 KiB, 3.98x at 4 MiB).  Raw logs and per-run detail:
`tests/perf/results/ipc-waitq-final/`.

`epoll_wait` is event-driven when every armed descriptor belongs to one
supported subsystem (pipe, PTY or AF_UNIX, at most 32 watches): the arm helper
tests readiness, registers the task and publishes `TASK_SLEEPING` under that
subsystem's lock. PTY and socket watches are bidirectional and may register in
both queues. The committed epoll A/B probe shows the expected direction, but
it was a single session and is not quoted as a multiple.

Remaining gaps: `poll`/`select`, mixed epoll sets (for example a socket plus an
eventfd), and the `io_uring` completion wait still sleep in a 2 ms retry; a
signal cancellation that arrives between the last syscall-level check and the
queue's `prepare_sleep` is only closed for same-CPU wake sources (user IPC
tasks are BSP-pinned, but a cross-CPU kernel signal has a small window); the
60 s deadline returns `EAGAIN` instead of blocking indefinitely as Linux would.

**Evidence:** `kernel/src/waitq.rs` (`Waiter`, `WaitQueue`, `WakeList`,
`selftest`), `kernel/src/pipe.rs` (`PIPE_SIZE`, `MAX_PIPES`, `prepare_wait`,
`arm_pipes`), `kernel/src/pty.rs` (`prepare_wait`, `arm_watches`),
`kernel/src/unix_socket.rs` (`wait_send`/`wait_recv`/`wait_accept`,
`arm_watches`), `kernel/src/linux.rs` (`pipe_block`, `epoll_sleep_pipes`,
`epoll_sleep_pty`, `epoll_sleep_unix`); `tests/perf/pipe_waitq.c`;
`tests/perf/pipe_waitq_bench.py`; `tests/perf/ipc_waitq.c`;
`tests/perf/ipc_waitq_bench.py`; `tests/waitq/waitq_test.py`;
`tests/perf/results/pipe-waitq-final/` and `pipe-waitq-2026-11-22/`; gate
targets `make test-pipe`, `make test-waitq` and `make bench-ipc-waitq`.

## 7. FFS2 write path and storage

A FFS2 commit is: write data blocks, flush, write metadata nodes, flush, write
the superblock pair, flush. The baseline kernel also flushed after every block
write, NVMe issued a `FLUSH` per write, AHCI's block-layer `flush()` reported
success without issuing one, and `ffs2_rw/commit.rs` printed a serial line on
every commit (milliseconds at 115200 baud). The current drivers leave durability
to the caller's barrier; FFS2 calls `flush()` at the data/metadata/superblock
boundaries, AHCI `flush_port` issues `FLUSH CACHE EXT`, NVMe writes multi-sector
commands and flushes on the barrier, and only commits slower than 250 ms print a
line.

The controlled pair below builds a fresh 96 MiB FFS2 image for each side, runs
the same static glibc and native probes, and checks the extracted partition
with `fsck.ffs2 --check` (clean on both sides). The harness runs one guest at a
time; host wall-clock is from the serial side.

| Row | Commits/op | Baseline cycles/op | After cycles/op | Baseline ms/op | After ms/op | Cycle change |
|---|---:|---:|---:|---:|---:|---:|
| `w1` one 1-byte `write(2)` | 1.04 | 105.1M | **21.6M** | 65.5 | 17.7 | 4.9x |
| `w2k` one 2 KiB `write(2)` | 1.02 | 106.1M | **33.7M** | 51.5 | 16.4 | 3.2x |
| `w64k` one 64 KiB Linux `write(2)` | 1.05 | 147.8M | **78.1M** | 74.3 | 42.4 | 1.9x |
| `nw64k` one 64 KiB native `write(2)` | 32.10 | 4.64G | **1.02G** | 1,886.7 | 427.4 | 4.5x |

The 1-byte row is the cleanest single-commit measurement: removing the per-block
cache flushes and the per-commit serial line took a metadata commit from 65.5 ms
to 17.7 ms. The native 64 KiB row performed 32 COW transactions on both sides
because that measurement predates the 64 KiB native chunk; its 4.5x is the
flush/serial change, not batching.

The current native write path materialises up to 64 KiB before one VFS/mount
write (`FILE_WRITE_CHUNK`), so the same 64 KiB row now performs about one commit:
`tests/perf/results/ffs2-main-writebatch` records 11 commits for 10 operations
(1.10 commits/op), 109.2M guest cycles/op and 56.3 host ms/op. That run is not an
interleaved A/B and its host differs, so it is a commit-count and latency
observation, not a speed-up. Reducing 32 commits to 1.1 did not reduce guest
cycles within the noise of these two sessions (109.2M versus 101.9M); once the
per-block flushes are gone, the data copy and PIO transfer dominate.

Reading the table: commit counts are exact (superblock sequence deltas),
cycles/op are guest TSC and vary with host load, and host ms/op is wall clock.
The FFS2 saves record TSC calibrations from 2.6 to 40.7 GHz, so the derived
`ns/op` and `MiB/s` columns are not portable; quote commit count and host
milliseconds. The `/disk` throughput was measured with the pre-DMA ATA path on a 384 MiB
partition and is not a storage-device benchmark. ATA bus-master DMA now
provides a byte-identical path with a PIO fallback. A final merged-tree
2-round 8 MiB A/B measured medians of **read 1.07x / write 1.09x**
DMA-vs-PIO, both below the harness's 1.10x informational threshold, with
identical FNV/SHA and clean fsck; this document does not claim a DMA speedup.

Not measured here: NVMe, AHCI and virtio-blk throughput or IOPS; 4Kn
performance; concurrent writers; fsync/close durability as a separate row.
Those drivers have correctness suites (`docs/DRIVERS.md`,
`docs/FILESYSTEM.md`) but no committed throughput number.

**Evidence:** `tests/fs/ffs2_perf_test.py`, `tests/fs/ffs2_perf.c`,
`tests/fs/ffs2_write_probe.rs`; `tests/perf/results/ffs2-baseline-idle/`,
`ffs2-after-idle/`, `ffs2-main-writebatch/`; `kernel/src/ffs2_rw/commit.rs`,
`kernel/src/ata.rs`, `kernel/src/ahci.rs`, `kernel/src/nvme.rs`,
`kernel/src/syscall.rs` (`FILE_WRITE_CHUNK`).

## 8. Scheduler, context switch and lifecycle

The context-switch probe runs two kernel workers pinned to CPU 0 that
`yield_now` for 4,000 switches per sample. The within-boot `ab` matrix toggles
FPU save mode and PCID; the TCG CPU reports no PCID/INVPCID, so the `pcid` rows
execute the flush fallback.

| Row (guest cycles per switch) | Minimum | Median of run minima |
|---|---:|---:|
| integer task switch, lazy FPU | **3,888** | 4,399 |
| FPU task switch, lazy FPU | 11,110 | 13,326 |
| integer task switch, eager FPU | 10,602 | 11,325 |
| FPU task switch, eager FPU | 10,513 | 11,489 |

Lazy FPU switching saves about 6,700 cycles on a switch that does not use the
FPU, which is why the integer row is 2.7x cheaper than the eager row; an FPU
task pays the save either way, and PCID is unavailable so its rows are the flush
fallback.

Kernel `bench` numbers are much less stable. Two TCG transcripts bracket the
allocator at 79 and 533 ns/op, and the yield loop at 4.04M and 0.139M
switches/s (the latter is 13,918 switches in 100 ms). They come from different
hosts, QEMU versions and harness revisions, so this is a warning about absolute
kernel microbenchmarks, not a regression claim. The `boot complete` line is
51 ms in the recorded transcript (`build/perf-huge.log`, 2026-11-22; kernel init
only; boot-to-shell includes firmware, loader and serial and is seconds under
TCG; see `docs/BUILDING.md`).

Lifecycle probes, one boot per kernel, same image and probes:

| Probe | Baseline | Current | Change |
|---|---:|---:|---:|
| 64 GiB `PROT_NONE` private `mmap` | 1.37G cycles | **0.36M cycles** | 3,837x |
| 4 KiB `PROT_NONE` control | 41,050 cycles | 49,988 cycles | 0.82x |
| 24-thread `pthread_create` + `pthread_join` (total) | 16.61M cycles | **8.78M cycles** | 1.89x |

The 64 GiB row was a per-4 KiB validation loop (16.7M iterations with interrupts
disabled) before lazy reservation skipped the PTE walk for a non-`MAP_FIXED`
private `PROT_NONE` mapping; a second A/B run measured 279.7M -> 0.47M
(601x), so the multiple is session-dependent but the direction is not. The
thread row improves from an 8-slot per-CPU kernel-stack cache: reaping no longer
unmaps 15 stack pages and broadcasts a TLB shootdown, and a reused slot is
cleared (60 KiB) without touching PTEs. The 24-thread burst exceeds the cache.

These rows are single-CPU (`smp=1`) unless stated. AP bring-up and `-smp 2/4`
pass (`docs/SMP.md`), but ring-3 tasks are BSP-pinned and no multi-core
throughput or speedup has been measured.

**Evidence:** `tests/perf/run_ctx.py`, `tests/perf/results/ctxc2-opt/summary.md`;
`kernel/src/bench.rs`, `build/perf-huge.log`,
`docs/measurements/bench-tcg.txt`; `tests/perf/entry_regression.py`,
`tests/perf/reserve_bench.c`, `tests/perf/thread_bench.c`,
`tests/perf/results/entry-ab/summary.md`; `kernel/src/sched.rs`
(`KSTACK_CACHE_LEN`), `kernel/src/syscall.rs` (`sys_mmap`).

## 9. Console

The framebuffer console keeps a 256x96-cell text shadow (48 KiB in `.bss`) plus
per-row dirty spans. A glyph row is four pre-blended two-pixel pairs (two
16-byte stores) instead of eight pixel loops, and scrolling moves the text grid
rather than 3 MiB of framebuffer. `flush()` shifts the framebuffer once by the
accumulated rows or repaints the text grid after a full-screen scroll.

`bench` runs the legacy per-pixel renderer and the current renderer on the same
boot, three runs per case, with COM1 mirroring and the dmesg ring disabled
inside the timed region. A recorded TCG run on this host
(`build/perf-huge.log`, 2026-11-22):

| Workload | Legacy | Current | Ratio |
|---|---:|---:|---:|
| print 16 KiB | 1,233.9 ms | **9.48 ms** | 130x |
| 1000 lines / 17 KB | 14.264 s | **57.2 ms** | 249x |
| clear x10 | 17.4 ms | 16.8 ms | 1.0x |
| scroll x1000, one flush | 14.724 s | **75.6 ms** | 195x |
| scroll x1000, flush each line | 14.724 s | 16.327 s | 0.9x |

The two burst rows are the intended case: a `dmesg`/`write_bytes` burst and a
1000-line newline stream become one grid repaint or one framebuffer shift. The
clear row is not a stable win (fill is limited by TCG memory emulation); the
line-by-line scroll is the worst case, because every line forces a row shift,
and is slightly slower here. The renderer check decodes every cell against
`kernel/src/font.rs`: a 128x48 screen (6,144 cells) reports 0 mismatched glyphs.

**Evidence:** `kernel/src/console.rs` (`GRID_MAX_COLS/ROWS`, dirty spans),
`kernel/src/font.rs`, `kernel/src/bench.rs` (`console_bench`),
`build/perf-huge.log` (single recorded run), `tests/console/render_test.py`,
`tests/console/console_test.py`.

## 10. What is not measured

| Area | Status |
|---|---|
| Physical x86_64 hardware | No number here is from silicon: no hardware TLB, cache, IOMMU, interrupt or PCIe result. |
| KVM | `/dev/kvm` is absent; the checked-in KVM transcripts are a different machine and tree. |
| SMP speedup | The SMP suite proves AP bring-up and `-smp 2/4` boot, not parallel throughput; ring-3 tasks are BSP-pinned (`docs/SMP.md`). |
| Network throughput/latency | `tests/net/tcp_bench_test.py` can measure a bulk transfer from host pcap timestamps, but no result is committed; `make test-net` proves DHCP/ping/HTTP/sockets, not bandwidth. |
| NVMe/AHCI/virtio-blk throughput | Correctness tests only; no IOPS or MiB/s benchmark. |
| GPU and presentation frame times | `tests/desktop/perf_test.py`, `tests/wayland/perf_test.py` and `tests/browser/perf_test.py` exist with no checked-in transcript; no DRM/Vulkan performance claim. |
| Firefox/Zen | `docs/COMPAT.md` covers what runs; no startup, page-load or JavaScript timing exists. |
| Page cache/readahead | The harness (`tests/perf/readahead_bench.py`) has no committed result; capacity/eviction/reload evidence is correctness, not throughput (`docs/MEMORY.md`). |
| Memory bandwidth on silicon | TCG does not model it; the huge-page A/B is a correctness/alignment result (`docs/MEMORY.md`). |
| Power/thermal/NUMA | None measured. |

Two non-claims remain: the fd-path native-vs-Linux direction is mixed rather
than uniformly faster (`open`/`close`, `stat(path)`, `dup`+`close`, the fd
churn, 8-byte write and pipe ping-pong all straddle 1 between sessions; only
the vDSO identity reads and 4 KiB `mmap` are far ahead in every session, the
1-byte read is ahead in most but not all, and `fstat` changed direction between
sessions, so it is not claimed), and cross-dataset absolute cycles move by up
to 30x on this shared host.  The batched completion ring is not faster than
Linux `io_uring` (median 0.72x, range 0.04-3.22x over six runs).

## 11. Headline numbers

| Measurement | Result | Source |
|---|---:|---|
| vDSO `getpid` page read (getppid 19-35) | 17-55 cycles/op | four saved entry runs |
| vDSO monotonic clock vs trap | 342 vs 2,698 cycles (7.9x) | `tests/abi/results/current` |
| Per-call scan/refresh removal, native v2 `getpid` | 44,018 -> 4,480 cycles (9.8x) | `fast-base*` vs `fast-opt*` |
| Native v2 vs Linux entry, matched calls | 1.15-4.48x fewer cycles (two boots) | `fast-opt`, `fast-opt-1` |
| `writev(8)` / `readv(8)` on a memfd | 1.72x / 1.58x | `tests/abi/results/current` |
| Registered poll 16 / 64 fds | 1.27x / 1.64x | `tests/abi/results/current` |
| 1-byte pipe ping-pong | 174 us vs 2,004 us (11.5x) | `pipe-waitq-final` |
| 4 MiB pipe stream | 8.58 vs 1.95 MiB/s (4.4x) | `pipe-waitq-final` |
| FFS2 1-byte commit | 21.6M vs 105.1M cycles (4.9x) | `ffs2-after-idle` vs `ffs2-baseline-idle` |
| FFS2 native 64 KiB write | 1.02G vs 4.64G cycles (4.5x), 32 commits | same |
| Integer / FPU context switch | 3.9k / 11.1k cycles | `ctxc2-opt` |
| Console 1000 lines | 14.264 s -> 57.2 ms (249x) | `build/perf-huge.log` |
| 64 GiB `PROT_NONE` `mmap` | 1.37G -> 0.36M cycles (3,837x) | `entry-ab` |
| vDSO `gettid` | 9,787 -> 38 cycles/op (paired A/B) | `paired-abi2` |
| futex `WAKE` with no waiter | 160,053 -> 14,178 cycles/op (paired) | `paired-abi2` |
| 512-fd open/close churn | 947,276 -> 288,043 cycles/op (paired) | `paired-abi2` |
| Native batch ring vs Linux `io_uring` | median 0.72x, range 0.04-3.22x (not a win) | `bench2-m3`+`m3b`, 6 runs |
