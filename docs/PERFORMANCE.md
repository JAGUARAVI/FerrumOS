# FerrumOS performance

Everything here was measured on the machine and in the tree this document ships
with. Numbers are labelled **measured** (a real run, output pasted below) or
**estimated** (derived arithmetic, stated as such). Nothing is copied from a
datasheet or a different kernel.

## Measurement setup

| Item | Value |
|------|-------|
| Host CPU | AMD Ryzen 9 8945HS (8 cores / 16 threads, 4.0 GHz nominal, 5.26 GHz boost) |
| Host RAM | 14 GiB usable |
| Host kernel | Linux, `/dev/kvm` available |
| QEMU | 11.1.2 |
| Machine model | `-M q35` |
| vCPUs | `-smp 1` (FerrumOS only uses the BSP; a larger `-smp` changes the MADT count, not throughput) |
| Guest RAM | 1024 MiB |
| Accelerator | KVM with `-cpu host` for the numbers below, TCG `-cpu max` for the comparison |
| Guest timebase | PIT at 1000 Hz for milliseconds, TSC for cycles |

Two timing sources exist in the kernel and they are used for different things:

* **PIT ticks** (`pit::ticks`, 1000 Hz) give milliseconds and drive the
  scheduler quantum and `sleep`. Resolution is 1 ms; that is enough for
  uptime, not for microbenchmarks.
* **TSC** (`cpu::read_tsc` → `rdtsc`) counts cycles. `pit::calibrate_tsc`
  measures the TSC against 50 PIT ticks at boot and stores `tsc_hz`; the
  benchmarks convert cycles to nanoseconds with it. On this host the kernel
  reports **~3.96–3.99 GHz** for the virtual TSC.

`rdtsc` is not serialising. The kernel does not use `rdtscp` or `cpuid`
fencing, so very short measurements can be reordered by a few cycles. The
benchmarks are long enough (100k allocator operations, 100 ms of context
switches, 4 MiB of memory traffic) that this does not change the reported
figures, but it does mean the last digit is not meaningful.

## Reproducing

```sh
make                      # build images
make run                  # boot; at the prompt:
ferrum:/# bench           # kernel microbenchmarks
ferrum:/# run /bin/bench  # userland syscall + memory benchmark
```

The kernel benchmark is `kernel/src/bench.rs`, invoked by the shell's `bench`
command. It always runs the same three tests in this order:

1. **Allocator** — 100,000 iterations of `kmalloc(((i & 0x7f) + 8))`, write
   one byte, `kfree`. Sizes cycle through 8..135 bytes, so the calls land in
   the 16/32/64/128/256-byte slab caches.
2. **Memory** — allocate two 4 MiB buffers through `kmalloc` (physically
   contiguous large allocations), `write_bytes` 0x5A over the first, then
   `copy_nonoverlapping` into the second.
3. **Scheduler** — create two kernel threads that yield in a loop, run for
   exactly 100 ms of wall time, count the yields and multiply by 10 for a
   per-second figure.

For repeat runs without rebooting by hand, `tools/test_qemu.py` can drive one
command:

```sh
printf 'bench\n' > build/benchcases/cases.txt
python3 tools/test_qemu.py --image build/ferrum-bios.img \
        --commands build/benchcases/cases.txt --log build/bench.log
```

## Measured: kernel microbenchmarks (KVM)

Seventeen `bench` runs on three boots. Raw transcripts are checked in under
`docs/measurements/bench-kvm-1.txt`, `-2.txt` and `-3.txt`. One run verbatim:

```
bench: allocator (100k mixed kmalloc/kfree)
  4238720 cycles total, 1065806 ns total, 10 ns/op
bench: memory (4 MiB fill + copy)
  fill 1092781 ns (3660 MiB/s)
  copy 959454 ns (4169 MiB/s)
bench: scheduler (100 ms yield loop)
  1257386 context switches, 12573860 switches/s
bench: done
```

Summary over the 17 runs:

| Metric | min | median | mean | max |
|--------|----:|-------:|-----:|----:|
| Allocator | 10 ns/op | **10 ns/op** | 10 | 10 ns/op |
| 4 MiB fill | 3,660 MiB/s | **21,557 MiB/s** | 22,548 | 48,698 MiB/s |
| 4 MiB copy | 4,169 MiB/s | **11,479 MiB/s** | 15,336 | 36,612 MiB/s |
| Context switches | 12.54 M/s | **12.78 M/s** | 12.75 M | 12.99 M/s |

Two observations:

* The allocator and scheduler numbers are **stable within a few percent**.
  The allocator's 10 ns is about 40 cycles per `kmalloc`+`kfree` pair,
  consistent with a lock, a cache lookup, a freelist pop, a write, a freelist
  push and the free-count bookkeeping.
* The **memory numbers are not stable**: the same code produced 3.6 GiB/s in
  one run and 48.7 GiB/s in another. This is not measurement noise in the
  timer; it is the machine. The first `bench` after boot allocates 8 MiB of
  fresh contiguous pages and writes them for the first time, so every page
  faults through the PMM, hits cold cache lines and — under KVM — triggers
  EPT faults. Later runs reuse pages that are already populated and partially
  cached. Both numbers are real; the median is the fair summary and the
  **range** is what you should quote if you quote anything.

For comparison, the same benchmark under **TCG** (`-cpu max`, no KVM):

```
bench: allocator (100k mixed kmalloc/kfree)
  31755720 cycles total, 7986288 ns total, 79 ns/op
bench: memory (4 MiB fill + copy)
  fill 4553331 ns (878 MiB/s)
  copy 6707123 ns (596 MiB/s)
bench: scheduler (100 ms yield loop)
  404074 context switches, 4040740 switches/s
bench: done
```

TCG is roughly **8× slower for allocation**, **20–30× slower for memory
traffic** (because the emulator interprets `rep movsb`/`rep stosb` byte by
byte) and **3× slower for context switches**. Cycle counts are also inflated:
TCG does not count host cycles, so treat TCG `cycles` as meaningless and only
trust the nanoseconds.

## Measured: userland benchmark (KVM)

`run /bin/bench` from the shell, one run:

```
bench: pid=2
bench: getpid 200000 calls, 59593240 cycles total, 297.96 cycles/call, 13333333 calls/sec (15 ms, chk=400000)
bench: brk ok base=0x10000402000 size=8 MiB
bench: memory 8 MiB write+read, 7387440 cycles, 923430 cycles/MiB (sum=0x52800000)
BENCH OK
```

* **`getpid` round trip: ~298 cycles/call, ~13.3 M calls/s.** That is the full
  `int 0x80` path: gate, `TrapFrame` build, dispatcher `match`, return,
  `preempt_point`. With a 3.96 GHz TSC that is ~75 ns per call (estimated
  arithmetic), which is in the same ballpark as the kernel's context-switch
  cost and confirms that the syscall path is not doing anything pathological
  (no page walk for `getpid`, no allocation, no console).
* **`brk` granted 8 MiB in one call**: the program asks for 64 MiB, the kernel
  refuses because it would cross the stack, and the program halves until it
  fits. This is the 64 MiB user window doing its job.
* **8 MiB write+read: ~923k cycles/MiB**, i.e. about 0.23 ms/MiB at 3.96 GHz
  (estimated). The loop writes 4 KiB per page with `write_bytes` then reads
  every byte, so it measures page-fault-in plus cache-cold traffic, not pure
  bandwidth — it is deliberately the pessimistic number.

## Where the time goes

### Boot

`boot complete in 50 ms` on this machine (both BIOS and UEFI, both KVM and
TCG). That figure is **dominated by one fixed cost**: `pit::calibrate_tsc`
sleeps for 50 PIT ticks (50 ms) to measure the TSC. Everything else — the
E820 walk, PMM bitmap init (2 MiB of `.bss` to fill), heap init and a 32-round
stress test, VFS parsing, ACPI table walks, scheduler creation — fits in the
remaining sub-millisecond-to-few-millisecond window. In other words, **the
kernel's own boot work is under ~2 ms**, and removing the calibration delay
would make the banner honest but the timer less accurate; the 50 ms is a
deliberate trade.

Firmware time is separate and much larger: SeaBIOS takes a few hundred
milliseconds, OVMF typically 1–3 seconds (the UEFI test suite allows for it).

### Allocation

A small allocation is:

1. take the global `IrqSpinLock` (disable interrupts, one CAS);
2. `cache_for(size)` — a linear scan of 8 sizes (effectively a few compares);
3. current slab has a free object → pop freelist head;
4. decrement two counters.

That is why it sits at ~10 ns with the lock included. Large allocations are
much more expensive: `alloc_contig` scans the bitmap for a run, which is
O(pages) in the worst case; they are meant to be rare (the 4 MiB benchmark
buffers, VFS file growth).

### Memory bandwidth

Fill and copy go through the kernel's `memcpy`/`memset` in `libc.rs`, which
are literally `rep movsb` and `rep stosb`. On KVM with `-cpu host` these
become fast-string operations in hardware and reach tens of GiB/s once the
pages are warm. There is no non-temporal store path (`movntdq`) and no
`memcpy` variant selection, so a fully optimised bandwidth benchmark would do
better; the point of this test is to show the allocator handing out 4 MiB
contiguous regions and the copy path working, not to win a bandwidth contest.

### Scheduling

~12.7 M switches/s means **~78 ns per switch** (estimated: 1/12.7M). Each
switch is: save flags, pick next from the bitmap, update `CURRENT`/`TSS`,
compare and possibly write `CR3`, `fxsave` + `fxrstor` (about 512 bytes each),
then the six-register push/pop and `ret`. The two benchmark threads stay in
the same address space, so `CR3` is not rewritten and no TLB flush happens —
that is the best case. Switching between user processes adds a `CR3` write and
its TLB cost.

`fxsave`/`fxrstor` are unconditional on every switch even though almost no
task uses floating point. Skipping them when the FPU is clean (via `CR0.TS`
lazy switching) is the obvious next optimisation; it would cut a meaningful
slice of the 78 ns.

### Userland syscalls

~298 cycles for `getpid` includes the ring transition in both directions. The
dispatcher is a `match` over 33 constants, so it compiles to a jump table; the
`copy_to_user` machinery is only entered for calls that pass pointers. A call
like `write` pays for the user copy (256-byte chunks through the identity map)
plus the console lock and the actual framebuffer drawing, which is orders of
magnitude more expensive than the gate itself.

## Optimisation decisions actually taken

These are visible in the code; they are the reason the numbers look the way
they do.

| Decision | Where | Effect |
|----------|-------|--------|
| **2 MiB identity pages** instead of 4 KiB | `vmm::init` | 8 GiB needs 4,096 PD entries (8 tables, 32 KiB of static tables) instead of 2.1M PTEs. TLB coverage is far better; the cost is that you cannot unmap or change permissions at sub-2 MiB granularity in the identity map. |
| **Bitmap PMM with a rotating hint** | `pmm.rs` | Single-word test + `tzcnt` for the common case, and the hint keeps allocations dense (better locality, fewer zero pages). Contiguous runs are a linear scan, but they are rare. |
| **Slab caches with a per-page freelist** | `heap.rs` | A free/alloc pair is a pointer swap, no metadata search. Eight size classes cover the kernel's actual allocation sizes (the `mem` command shows the distribution). |
| **O(1) ready queue via bitmap + FIFO per priority** | `sched.rs` | Selection is a `tzcnt` and a head pop; no search over 128 tasks. 32 levels is enough granularity without turning the bitmap into a large structure. |
| **Per-task 64 KiB kernel stacks in the high half with a guard page** | `vmm::map_kstack` | Stacks never collide with the identity map, and overflow faults instead of corrupting a neighbour. 4 KiB pages (not huge pages) mean the guard is a real hole. |
| **One copy of the kernel PML4 entries per process** | `user::new_address_space` | Kernel entry/exit needs no page-table switch for kernel code; only `CR3` (for user mappings) changes. The cost is the lack of KPTI. |
| **Eager anonymous mappings, no demand paging** | `user::map_range`, `elf::load` | Simpler and predictable: every page exists before user code can touch it, so there are no kernel-side page-fault paths for user memory. Memory use is the trade. |
| **`rep movsb`/`rep stosb` for memcpy/memset** | `libc.rs` | Compact code that uses the CPU's fast-string engine; good on KVM/ERMS, mediocre on old CPUs without it. |
| **Polling fallbacks for input** | `serial_input::poll` in the PIT handler | Keeps the serial console alive on firmware that leaves the 16550 interrupt latched. Costs a few port reads per tick. |
| **`-cpu host` + KVM only when usable** | `Makefile` | The benchmark numbers above need KVM; the test suite works either way, and the Makefile detects `/dev/kvm` instead of failing. |

## What is not optimised (and would matter)

* **SMP.** One core does everything. All the parallelism in the host is unused.
  Making the scheduler, PMM, heap and VFS multi-CPU is the single largest
  available win and the largest correctness risk (`static mut` everywhere).
* **Lazy FPU switching.** `fxsave`/`fxrstor` on every switch, unconditionally.
* **PCID.** The CPU has it; the kernel does not use it, so every `CR3` write
  flushes the TLB.
* **Console drawing.** Each glyph writes 128 pixels one at a time through
  `ptr::write_unaligned`; scrolling copies whole rows. A glyph cache or
  blitting would speed up text-heavy output a lot (visible when `dmesg`
  prints 16 KiB).
* **Pipes are polling.** Full/empty pipes sleep in 1–2 ms increments instead of
  using wait queues; throughput is fine, latency is not.
* **No huge pages for the heap.** The 4 MiB benchmark buffers are contiguous
  but mapped 4 KiB at a time; the heap does not use 2 MiB pages for large
  allocations.
* **Initrd is searched linearly** in the VFS (linked-list children), which is
  irrelevant at 14 nodes and would not scale.
