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
command. It always runs the same four tests in this order:

1. **Allocator** — 100,000 iterations of `kmalloc(((i & 0x7f) + 8))`, write
   one byte, `kfree`. Sizes cycle through 8..135 bytes, so the calls land in
   the 16/32/64/128/256-byte slab caches.
2. **Memory** — allocate two 4 MiB buffers through `kmalloc` (physically
   contiguous large allocations), `write_bytes` 0x5A over the first, then
   `copy_nonoverlapping` into the second.
3. **Scheduler** — create two kernel threads that yield in a loop, run for
   exactly 100 ms of wall time, count the yields and multiply by 10 for a
   per-second figure.
4. **Console** — run the old and new text renderers on the same boot over five
   workloads (16 KiB print, 1000 lines, clear, batched scroll, line-by-line
   scroll), three runs each, with COM1 mirroring and the dmesg ring disabled
   inside the timed region. The legacy reference path is deliberately slow,
   so this test takes several minutes under TCG and seconds under KVM.

For repeat runs without rebooting by hand, `tools/test_qemu.py` can drive one
command (use a long `--timeout` for the console cases under TCG):

```sh
printf 'bench\n' > build/benchcases/cases.txt
python3 tools/test_qemu.py --image build/ferrum-bios.img \
        --commands build/benchcases/cases.txt --log build/bench.log \
        --timeout 900
```

The console-specific harnesses are:

```sh
python3 tests/console/render_test.py   # screenshot glyph-grid decode
python3 tests/console/console_test.py  # parse the console benchmark table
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

## Measured: console text rendering (TCG, no KVM)

The console work in `kernel/src/console.rs` was measured in a different
workspace from the host table above: QEMU 8.2.2, `-M q35 -cpu max -smp 1
-m 1024`, **TCG with no `/dev/kvm`**, on a shared Intel Xeon 8259CL host.
These are emulator numbers, not hardware numbers. TCG's cycle counter is not
a host cycle counter either, so quote the nanoseconds and treat absolute
values as machine-specific.

Both renderers are compiled into the kernel: `legacy` is the old
one-store-per-pixel path, and `fast` is the row-mask + dirty-row path added
here. The `bench` shell command runs both on the same boot, with COM1
mirroring and the dmesg ring disabled inside the timed region, three times per
case, and prints the median plus the three raw runs.

| Workload | Legacy median | Fast median | Ratio (legacy/fast) |
|----------|--------------:|------------:|--------------------:|
| print 16 KiB | 1,874,998,803 ns (1,875.0 ms) | 21,804,830 ns (21.8 ms) | **86×** |
| 1000 lines / 17 KB | 24,038,899,228 ns (24.0 s) | 96,005,736 ns (96.0 ms) | **250×** |
| clear x10 | 48,479,514 ns (48.5 ms) | 23,004,265 ns (23.0 ms) | 2.1× (not stable) |
| scroll x1000, one flush | 31,359,813,489 ns (31.4 s) | 156,175,258 ns (156.2 ms) | **201×** |
| scroll x1000, flush each | same as scroll x1000 | 27,606,632,208 ns (27.6 s) | 1.1× |

The legacy line-by-line column is the same measurement as legacy batched:
the old path had no deferred state, so scrolling and repainting were already
the same work. The fast column becomes the worst case because every scroll is
followed by a flush, which forces one framebuffer row shift per line.

The `clear` row is not a stable win. On a second boot the same three-run
medians were 47.7 ms legacy and 48.7 ms fast (1.0×). Fill is limited by TCG's
memory emulation, not by the store width. Do not quote a clear speed-up.

What the cases do:

* **print 16 KiB** — 16,384 printable bytes, no newlines, wrapped at 128
  columns: 128 lines and roughly 80 scrolled rows.
* **1000 lines/17 KB** — 1000 lines of 16 characters plus a newline: 17,000
  bytes and roughly 952 scrolled rows.
* **clear x10** — ten 1024x768 clears (ten 3 MiB fills).
* **scroll x1000** — 1000 text-row scrolls followed by one flush, the shape of
  a single `dmesg`/`write_bytes` burst.
* **scroll x1000 line** — 1000 times (scroll + flush), the worst case for the
  deferred scheme, as produced by a line-by-line `kprintln!` stream.

Verbatim `bench` console section from the run quoted above:

```
bench: console text rendering (128x48 cells, 3 runs, TSC cycles)
  print 16 KiB       legacy 4831686292 cyc / 1874998803 ns   fast   56188890 cyc / 21804830 ns   85.9x faster
    runs legacy [4831686292, 3474605000, 5317982826]  fast [56188890, 30614106, 71653450]
  1000 lines/17 KB   legacy 61945863460 cyc / 24038899228 ns   fast  247397278 cyc / 96005736 ns   250.3x faster
    runs legacy [61945863460, 43202812772, 105842921030]  fast [247397278, 203535602, 629375330]
  clear x10          legacy  124926910 cyc / 48479514 ns   fast   59279716 cyc / 23004265 ns   2.1x faster
    runs legacy [124926910, 60791436, 184678638]  fast [59279716, 54128632, 164882846]
  scroll x1000       legacy 80811134742 cyc / 31359813489 ns   fast  402448180 cyc / 156175258 ns   200.7x faster
    runs legacy [80811134742, 61535064450, 117434002254]  fast [402448180, 232662754, 442973372]
  scroll x1000 line  legacy 80811134742 cyc / 31359813489 ns   fast 71139558146 cyc / 27606632208 ns   1.1x faster
    runs legacy [80811134742, 61535064450, 117434002254]  fast [57080229112, 71139558146, 86837317080]
```

The ranges are wide because the host runs other QEMU guests:
legacy 1000 lines ranged from 43.2 to 105.8 Gcycles, fast print from 30.6 to
71.7 Mcycles. The medians are the summary; the ranges are the honesty check.

### What changed

* **Row masks instead of per-pixel branches.** The 8x16 font already stores
  one byte per glyph row. That byte is split into four two-pixel pairs; each
  pair is one of four pre-blended `u64` values, and a glyph row is two
  16-byte stores (32 stores per glyph) instead of eight branches and eight
  4-byte stores per row. Space is a flat background fill.
* **Packed palette.** `init_fb` packs the 16 VGA colours once instead of
  running `pack_channel` twice per glyph.
* **Text shadow and dirty spans.** A 256x96-cell shadow (48 KiB, in `.bss`)
  records char + attribute. `write_str`, `print!` and `write_bytes` batch
  cells and `flush()` repaints only the dirty span of each row. Characters,
  colours, bold, tabs, backspace and the ANSI state machine are unchanged;
  VGA text mode and framebuffers larger than 2048x1536 keep the immediate
  glyph path.
* **Accumulated scrolling.** A scroll moves the small text grid, not 3 MiB of
  framebuffer. `flush()` then either shifts the framebuffer once by the
  accumulated number of text rows (line-by-line output) or, when a full
  screen or more scrolled, repaints the text grid once (a 1000-line burst).
  A physical row shift is `copy_nonoverlapping` per row plus a 16-byte-store
  fill of the exposed rows, never a per-pixel loop.
* **Scroll alignment fix.** The previous `scroll()` moved the framebuffer up
  by one **pixel** row and blanked the bottom 16 pixel rows. Every newline
  therefore moved glyphs 1/16 of a cell, so after a few screens no cell
  matched the 8x16 font any more. The grid and `scroll_fast` paths move by
  `FONT_HEIGHT` rows. `tests/console/render_test.py` decodes every cell
  against `kernel/src/font.rs`: the pre-change image produced **1,583
  mismatched cells out of 6,144** (and its expected text was not on screen),
  while the new image produces **0** mismatches.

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
| **Glyph row masks + deferred scrolling** | `console.rs` | A glyph row becomes four pre-blended two-pixel `u64`s and two 16-byte stores (32 stores per glyph) instead of 128 pixel stores; a 48 KiB text shadow batches dirty spans; accumulated scrolls collapse to one row shift or one repaint. TCG medians: print 16 KiB 86×, 1000 lines 250×, batched scroll 201×, line-by-line scroll 1.1×. |

## What is not optimised (and would matter)

* **SMP.** One core does everything. All the parallelism in the host is unused.
  Making the scheduler, PMM, heap and VFS multi-CPU is the single largest
  available win and the largest correctness risk (`static mut` everywhere).
* **Lazy FPU switching.** `fxsave`/`fxrstor` on every switch, unconditionally.
* **PCID.** The CPU has it; the kernel does not use it, so every `CR3` write
  flushes the TLB.
* **Console drawing beyond the row-mask path.** A glyph still writes 512 B of
  framebuffer; there are no AVX/non-temporal stores, and the shadow covers at
  most 256x96 cells (larger displays use the immediate glyph path). `clear`
  is bandwidth-bound and shows no stable gain under TCG. There is no software
  cursor, underline or inverse attribute in framebuffer mode (there was none
  before either); VGA text mode still uses the hardware cursor.
* **Pipes are polling.** Full/empty pipes sleep in 1–2 ms increments instead of
  using wait queues; throughput is fine, latency is not.
* **No huge pages for the heap.** The 4 MiB benchmark buffers are contiguous
  but mapped 4 KiB at a time; the heap does not use 2 MiB pages for large
  allocations.
* **Initrd is searched linearly** in the VFS (linked-list children), which is
  irrelevant at 14 nodes and would not scale.
