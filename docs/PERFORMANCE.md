# FerrumOS performance

Everything here was measured on the machine and in the tree this document ships
with. Numbers are labelled **measured** (a real run, output pasted below) or
**estimated** (derived arithmetic, stated as such). Nothing is copied from a
datasheet or a different kernel.

> **Target architecture:** `docs/PERFORMANCE_ARCHITECTURE.md` is the
> research/design companion to this measurement log.  It identifies the
> structural ceilings (single-core user space, IRQ-off I/O locks, static
> capacity tables, split/eager VM, polling waits) and the phased target
> design for both the Linux and native ABIs.  It is a design document, not a
> measurement.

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
2. **Huge-page heap** — 4 MiB (5 rounds) and 64 MiB (3 rounds) allocations
   through `kmalloc`, each checked for 2 MiB physical alignment and huge
   identity-map leaves, then fill/copy/TLB-chase/free. Every buffer is also
   mapped a second time with 4 KiB leaves in the benchmark-only
   `0xffff9000_00000000` window and the same operations run on the identical
   physical pages, so the comparison is within one boot and one allocation.
3. **Huge-page correctness** — deliberately fragment the PMM with 4,096 small
   allocations, allocate/free/re-allocate 64 MiB, force the legacy 4 KiB-run
   path for a 4 MiB request, and request more memory than the machine has to
   check the clean-ENOMEM path.
4. **Scheduler** — create two kernel threads that yield in a loop, run for
   exactly 100 ms of wall time, count the yields and multiply by 10 for a
   per-second figure.
4. **Console** — run the old and new text renderers on the same boot over five
   workloads (16 KiB print, 1000 lines, clear, batched scroll, line-by-line
   scroll), three runs each, with COM1 mirroring and the dmesg ring disabled
   inside the timed region. The legacy reference path is deliberately slow,
   so this test takes several minutes under TCG and seconds under KVM.

The huge-page half of `bench` has its own pass/fail driver:

```sh
python3 tests/perf/huge_heap_test.py --image build/ferrum-bios.img
```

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
`docs/measurements/bench-kvm-1.txt`, `-2.txt` and `-3.txt`. These runs predate
O6: the allocator and scheduler lines are unchanged, while the old
`bench: memory (4 MiB fill + copy)` line has been replaced by the huge-page
section below. One run verbatim:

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

## Measured: userland and presentation quick wins (Phase 0, TCG, no KVM)

This milestone implements the userland/presentation slice of
`docs/PERFORMANCE_ARCHITECTURE.md` Phase 0:

* `user/userlib.rs` and `user/js/rt.rs` now use 8-byte chunks for
  `memcpy`/`memmove`/`memset`, word-at-a-time `memcmp` and a page-safe
  word-at-a-time `strlen`.  `memmove` keeps the backward-overlap path in a
  hand-written asm loop (no `std`, no libc); `strlen` aligns its head before
  the word loop so a load never crosses a page boundary.
* The browser composes the whole scene only into its existing back buffer.
  A frame carries a screen-space damage rectangle: `draw()` clips every
  primitive to it, skips layout commands outside it, and `blit_rect()` copies
  only that rectangle to the live framebuffer.  Pointer motion without a
  hover change damages only the old and new cursor cells; the status clock
  and URL caret damage their own rectangles.
* The browser's fixed 40 ms `SYS_INPUT` call became a frame/timer deadline:
  the wait is the minimum of the next clock update, caret blink and
  `setTimeout`/`setInterval` due time.  Input arrivals still wake the
  syscall immediately.
* The shared Wayland compositor (`user/wayland/compositor.rs`, used by both
  the Linux-ABI and native builds and by the native desktop) coalesces commits
  per poll iteration and presents once.  Ordinary commits damage only the
  committed surface rectangle (plus the old rectangle for a resize); new
  maps, popups, raises and moves keep the full-output path because they
  change stacking or move pixels outside the surface.  Every primitive is
  clipped to the damage rectangle, including the scaled/alpha `draw_item`
  path, and the wallpaper fill walks whole 32x32 cells.
* Native desktop text (`user/desktop/ui.rs`) and the browser font path
  (`user/browser/gfx.rs`) render glyph runs span-by-span and merge contiguous
  runs from adjacent glyphs, instead of one clipped rectangle per lit pixel.

`memops` correctness is gated on the host by
`tests/browser/memops_test.py` (run automatically as a preflight of
`make test-browser-native`).  It extracts the live `FERRUM-MEMOPS-BEGIN/END`
blocks from both files, compiles them, and compares every result against a
reference model: all lengths 0..256, every overlapping `memmove` offset, guard
bytes, the first differing byte and sign of `memcmp`, every `strlen`
alignment, and a NUL in the last byte before a `PROT_NONE` page.  Result:
**74,316 checks, 0 failures, for each of the two copies**.

Guest CPU is read from `/proc/<qemu>/stat` around the measured window; all
numbers are QEMU TCG guest seconds on the same kernel/rootfs, with the
before and after binaries injected into copies of the same image.  Host load
was 13-16 during these runs, so medians/ranges are reported, not a single
sample.

### Browser pointer/motion (1024x768, `-M pc`, TCG)

`tests/browser/perf_test.py` opens a link-free solid page, moves the virtio
tablet through 12 positions and back to the start, and requires the final
frame to be pixel-identical outside the status clock.

| Workload | Before | After | Change |
|---|---|---|---|
| 13 pointer moves, guest CPU (three pairs) | 0.72, 0.86, 0.65 s | 0.19, 0.15, 0.38 s | 1.7x-4.6x less (median 3.8x) |
| Idle 8 s, guest CPU (three pairs) | 0.51, 0.55, 0.54 s | 0.30, 0.47, 0.55 s | no clear change |
| Frame diff after move-and-return | 0 px | 0 px | exact (all 8 runs) |

The spread is host contention, not a code path: the 1.7x pair was measured
while eight other TCG guests were running.  The three interleaved pairs all
used the same image, kernel and tablet path.

The idle figure does **not** show a clean win.  `SYS_INPUT` sleeps in 2 ms
chunks inside the kernel (`syscall.rs::sys_input`), so a longer timeout moves
the poll from 25 calls/s to 2 calls/s but keeps the same ~500
wakeups/s; that path is outside this stream's file scope.  The deadline wait
still removes the 40 ms cap on JS timer servicing (the engine re-arms
intervals from the actual callback time), and the clock/caret frames now copy
only their rectangles instead of 3 MiB.

### Minimal Wayland compositor: 120 wl_shm commits (1280x800 output)

`tests/wayland/perf_test.py` runs the native wire client with `--frames 120`:
it re-commits one released 640x480 ARGB shm buffer and waits for each
`wl_surface.frame` callback, so the client does no painting in the loop.

| Metric | Before | After | Change |
|---|---|---|---|
| Client-measured frame time | 38.8 / 15.8 ms | 19.6 / 7.2 ms | 2.0-2.2x faster |
| QEMU guest CPU for 120 frames | 10.96 / 12.71 s | 5.58 / 8.87 s | -30% to -49% |
| Wall time | 15.15 / 52.23 s | 9.28 / 32.49 s | -38% to -39% |

Each column is two interleaved runs measured under different host load; the
ratios are consistent even though absolute TCG seconds are not.

The compositor still calls `DIRTYFB` once per present and this tree's DRM
ioctl has no clip list, so the host transfer remains full-scanout; the win is
the CPU-side background/surface composition.

### Native desktop startup (1280x800, q35+virtio-gpu)

`tests/desktop/perf_test.py` measures guest CPU from `run ferrum-desktop` to
`DESKTOP-READY` (panel/dock/background maps, two toplevels, chrome, text and
the first focus flush):

| Run | Before | After |
|---|---|---|
| startup guest CPU / wall | 5.03 s / 16.75 s | 2.41 s / 5.75 s |
| startup guest CPU / wall (repeat) | 4.37 s / 11.23 s | 2.17 s / 3.84 s |

That is ~2.1x less guest CPU and ~2.9x less wall time.  The idle desktop
(10 s, four 1 Hz surface commits) is **not** improved in these runs: before
3.59 s / 4.11 s, after 4.70 s / 4.01 s.  Both the compositor `poll(20)` and
the desktop `poll(100)` sleep in the same 2 ms kernel poll loop, which
dominates idle; the commit damage changes the pixels per commit but not the
wakeup floor.  `make test-desktop` remains the pixel/protocol gate.

Glyph span rendering preserved the rendered pixels: the desktop gate's
palette/chrome/text/terminal pixel checks pass unchanged, and the browser
pointer test's full-frame diff is 0.

## Measured: huge-page heap (O6, TCG)

O6 added a 2 MiB-aligned large-allocation path (`heap::alloc_huge`,
`pmm::alloc_contig_aligned`, `vmm::ensure_identity_huge_2m`), a bounded
64-entry tracker, exact 2 MiB-multiple sizing, and raised the contiguous PMM
limit from 4,096 pages (16 MiB) to 65,536 pages (256 MiB). It also corrected a
stale claim in this document: the kernel identity map has used 2 MiB leaves
for 0..8 GiB since `vmm::init`, so heap buffers were **already** TLB-backed by
huge pages before O6. What O6 changes is physical alignment and extent:

* a 4 MiB request is exactly two 2 MiB-aligned leaves (previously it could
  start part-way through a leaf and span three);
* a 64 MiB request is exactly 32 leaves and is now supported at all (the old
  `alloc_contig` cap rejected anything above 16 MiB);
* metadata lives in `HUGE_ALLOCS` rather than a 64-byte inline header, so the
  returned pointer is the aligned run base;
* small allocations and the fallback path are untouched.

The benchmark maps the same physical pages a second time with 4 KiB leaves so
"2 MiB" and "4 KiB" are measured in the same boot. It was run with
`python3 tests/perf/huge_heap_test.py --image build/ferrum-bios.img`.
One run, QEMU TCG, 1 GiB guest, host load average 7.0 (other agents were
building), shows **min / median [range]**:

| Workload | 2 MiB identity map | 4 KiB alias (same PA) |
|----------|--------------------|-----------------------|
| 4 MiB alloc 2× | 26.3 µs / 27.0 µs [26.3..1,890] | — |
| 4 MiB fill | 18.8 / 22.2 ms [18.8..31.8] | 20.0 / 20.3 ms [20.0..30.3] |
| 4 MiB copy | 23.3 / 33.8 ms [23.3..501.7] | 23.2 / 27.0 ms [23.2..839.4] |
| 4 MiB TLB chase | 0.321 / 0.373 ms [0.321..12.47] | 0.301 / 0.343 ms [0.301..20.93] |
| 64 MiB alloc 2× | 236 / 485 µs [236..713] | — |
| 64 MiB fill | 573 / 632 ms [573..658] | 456 / 634 ms [456..642] |
| 64 MiB copy | 453 / 10,740 ms [453..11,257] | 487 / 610 ms [487..13,148] |
| 64 MiB TLB chase | 3.23 / 28.8 ms [3.23..141.3] | 5.78 / 11.9 ms [5.78..195.8] |
| 64 MiB free 2× | 4.80 / 7.24 ms [4.80..9.62] | — |

Read this table carefully:

* The 64 MiB copy **median is host-stall-dominated**: the same code took
  0.45 s (the minimum) and 11.3 s in different rounds while four other QEMU
  guests and a `rustc` were running on four host cores. The 4 KiB alias
  copy suffered the same tails (13.1 s max). Use minima and paired ratios,
  never a single median, on this host.
* The fill/copy numbers are **statistical parity**: the huge and 4 KiB runs
  touch the same physical pages, so the only difference is translation, and
  TCG's soft TLB does not reproduce a hardware large-page bandwidth win at
  this scale. O6 is a **correctness, alignment and capacity** change; this
  benchmark does **not** show a TCG memory-bandwidth win.
* The 64 MiB TLB-chase paired alias/huge ratio was **138%** in this run (the
  4 KiB alias 1.38× slower), with a wide `[41..178]%` range across rounds and
  103–161% in earlier runs. The minimum samples (3.23 vs 5.78 ms) point the
  same way. This is **suggestive but not a hardware claim**: TCG's soft TLB
  is not the real machine's TLB. The TLB-chase loop touches one cache line
  per 4 KiB page in permutation order; the 64 MiB buffer has 16,384 4 KiB
  leaves versus 32 huge leaves, which is the interesting hardware case.

The correctness part always passed in the runs above: 64 MiB was allocated,
freed and re-allocated after 4,096 small blocks fragmented the PMM; the small
blocks kept their patterns; the forced legacy 4 MiB allocation worked; and a
request for `managed + 64 MiB` returned `NULL` cleanly. The tracker reported
16 allocations and 16 frees with zero fallbacks for the benchmark loops.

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

## A33: lazy FPU switching and PCID on the SMP/A21 tree

Rebased onto `709649e4`: A18 per-CPU scheduler/IPIs, A21 fork/vfork/execve
process layer, A14 mounts/FAT32, A26 16 MiB kernel, A30 dynamic fd table,
A31 security/W^X, A32 FFS2 read-only, A34 console and A36 huge-page heap.

* **Lazy FPU switching.**  `Task` carries the 512-byte `FpuState` plus
  `fpu_live` (a saved image exists) and `fpu_active` (the live x87/SSE
  registers belong to this task).  On a switch the outgoing task is
  `fxsave`d only when active; the incoming task is `fxrstor`ed only when it
  has a live image.  A task that has never used x87/SSE runs with `CR0.TS=1`;
  its first FPU instruction raises `#NM` (vector 7), which restores the saved
  image or runs `fninit` + `ldmxcsr` for a fresh task, clears TS, and returns
  so the instruction retries.  Kernel-mode `#NM` takes the same path.
  `CR0.TS` is per-CPU, so migration between cores does not change the rule.
  A21 `fork`, `vfork` and `CLONE_VM` thread creation snapshot the parent's
  live registers through `copy_fpu_state`; `execve` resets the state through
  `reset_fpu_current` and leaves the next user FPU instruction to `#NM`.
  A21 `pgid`/`sig_state`/`vfork_done`/fd-table fields are untouched.
* **PCID.**  `CPUID.1:ECX[17]` (PCID) and `CPUID.7:EBX[10]` (INVPCID) are
  both required before `CR4.PCIDE` is set.  BSP and every AP enable it in
  their own CR4, because CR4 is per-CPU.  PCID 0 belongs to the kernel PML4;
  every private user PML4 gets a unique nonzero PCID, and A21 `CLONE_VM`
  vfork/thread address spaces share one with a refcount.  A switch to a
  different address space writes `CR3 = pml4 | pcid` without flushing; each
  CPU keeps its own `pcid_epoch` so a tagging-mode transition forces one
  retag.  PCID release/reuse uses INVPCID type 1; `flush_tlb()` uses type 2,
  and A18 `on_tlb_ipi`/`tlb_shootdown` now call that PCID-aware flush instead
  of a plain CR3 reload (which does not invalidate with PCIDE=1).  Ring-3
  tasks are pinned to CPU 0 by A18, so user PCID invalidation is local; shared
  kernel-stack PTEs still use the A18 shootdown.  The PGE-toggle fallback is
  preserved when PCID or INVPCID is absent.  A21 `execve` transfers the
  task's PCID reference to the new image and installs it through the same
  tagging path.
* **Benchmark.**  `tests/perf/run_ctx.py` pins both workers to CPU 0, so the
  switch table is a single-CPU measurement even on a multi-core guest.

The QEMU TCG CPU used here does **not** expose PCID/INVPCID, so every row
below executes the PGE-toggle fallback; the `pcid` A/B rows measure the
fallback, not PCID.

### Measured: baseline vs optimized, same `bench` build

Baseline is the optimized tree with `FPU_LAZY=false`; same benchmark code and
an inert PCID path on this host.  Five boots each, 4,000 switches/sample,
3 samples/row:

| row (default mode) | baseline min | baseline med-of-min | lazy FPU min | lazy FPU med-of-min | speedup (medians) |
|---|---:|---:|---:|---:|---:|
| integer ping-pong, cyc/switch | 14,002 | 19,296 | 3,888 | 4,399 | **4.39x** |
| x87 ping-pong, cyc/switch | 13,959 | 20,053 | 11,110 | 13,326 | 1.50x cross-build; A/B neutral |

The integer minimum-vs-minimum ratio is **3.60x**.  The cross-build integer
median is sensitive to one baseline boot; the controlled same-boot A/B below
is the stable number.  The x87 cross-build ratio reflects host phases and TCG
x87 emulation, not lazy switching (the A/B is ~1.00x).

### Measured: same-boot A/B (optimized binary, 5 boots)

Absolute values are medians of the five per-boot minima.  The ratios are
medians of the five paired per-boot eager/lazy ratios.  `pcid` rows are
identical to `flush` because PCID is unavailable.

| mode | int med-of-min | x87 med-of-min |
|---|---:|---:|
| flush + eager FPU | 11,325 | 11,489 |
| flush + lazy FPU | 4,472 | 13,149 |
| pcid + eager (fallback) | 10,924 | 11,092 |
| pcid + lazy (fallback) | 4,239 | 11,830 |

Per-boot eager/lazy ratios: integer **2.65x** median (2.47–3.38x range),
x87 **0.97x** median (0.55–1.00x range).  Minimum-vs-minimum integer is
2.70x.  So the original 2.4–3.6x integer result is preserved, and lazy FPU is
neutral within noise for FPU-heavy tasks (a live task still saves/restores
each switch; only the first use of a fresh task takes one `#NM`).

All ten boot logs report `fpu state: OK` and none report `FAIL`, so the
self-checking x87 accumulator survived every switch.  `make test`,
`test-linux` (ABI/fdtable/IPC), the A21 `process_test`/`dash_test`,
`test-threads`, `test-fs`, `test-ffs2`, `test-browser`, `test-nativejs`,
`test-dom`, and `tests/smp/smp_test.py` for BIOS `-smp 1/2/4` and UEFI
`-smp 4` all pass.

### PCID status on this host

QEMU 8.2.2 TCG with `-cpu max` prints:

```
qemu-system-x86_64: warning: TCG doesn't support requested feature:
    CPUID.01H:ECX.pcid [bit 17]
qemu-system-x86_64: warning: TCG doesn't support requested feature:
    CPUID.07H:EBX.invpcid [bit 10]
```

The guest reports `pcid=false invpcid=false`, `PCID=off`; there is no
`/dev/kvm`.  The implementation compiles to the expected INVPCID encoding
(`66 0f 38 82 /r`), but **no PCID performance or correctness claim is made**.
The fallback is what all tests and benchmarks exercised.  Validating PCID
requires hardware (or an emulator) that reports both PCID and INVPCID.

## A133: entry/timer/lifecycle quick wins (TCG)

`docs/PERFORMANCE_ARCHITECTURE.md` §0.1 item 10 lists per-call costs that every
syscall and every context switch paid.  This milestone removes four of them
and one VM edge case, without changing the ABI:

1. **Timer-scan gating.**  `drain_pty_events` (called at the end of every
   native syscall, every Linux syscall and every `schedule`) ran
   `posix_timer_poll` (16 slots) and `itimer_poll` (128 task slots x 3 timers
   = 384 slots) unconditionally.  A monotonic generation (`TIMER_ARM_SEQ`) is
   now bumped by `setitimer`/`alarm`, `timer_create`/`timer_settime`/
   `timer_delete` and process timer release; a full poll that finds no slot
   with a deadline records that generation as idle, and `drain_pty_events`
   skips both scans while the two are equal.  An arm racing with a poll can
   only force a re-scan (the poll re-reads the generation after scanning), so
   a live timer can never be hidden.  Behaviour while armed is unchanged:
   signals, overrun accounting and the poll's placement are identical.
2. **Native vDSO page cache.**  `Task` stores the vDSO physical page
   (`vdso_pa`), plus the PIT/RTC milliseconds and the uid/gid last written.
   `publish_vdso` seeds them; the context-switch refresh no longer walks the
   page tables and only rewrites the time fields when the PIT millisecond or
   the wall-clock millisecond changed.  The RTC was already read once at boot
   (`rtc::unix_ms` advances with the PIT), so no CMOS access happens per
   switch; an NTP/wall-clock update changes `unix_ms` and is picked up by the
   next refresh.  `SYS_CLOCK_GETTIME` still calls `rtc::unix_ms`/`pit::
   uptime_ms` directly and is unaffected.
3. **Priority stability.**  `sleep_ms` decremented `Task.priority`
   permanently on every call, so `nanosleep` (10 ms chunks), the network
   poller and the PTY paths slowly outranked the shell.  The decrement is
   gone.  `setpriority`/`nice` now map to a scheduler class
   (`priority_for_nice`: 5 nice units per queue level, clamped to 7..=13), and
   a queued task is re-bucketed immediately.  Nice 0 keeps the historical
   user priority 10.
4. **Kernel-stack reuse.**  Reaping a task used to unmap 15 kernel-stack
   pages and broadcast a TLB shootdown (6.4 ms of TCG guest time in
   `docs/SMP.md`), then return the pages to the PMM.  Each CPU now keeps a
   LIFO cache of up to eight mapped slots; `alloc_kstack` pops a slot and
   clears its 60 KiB (isolation: the previous task's frames are gone), and
   `finalize_reap` pushes the slot back without touching the PTEs.  Because
   the virtual address keeps mapping the same physical page, no stale TLB
   entry can alias a different mapping; that is why reuse needs no shootdown.
   When a CPU's cache is full the historical unmap + shootdown + PMM-free
   path still runs, which bounds resident stacks (at most 8 per CPU cached).
5. **Lazy reservation is O(1).**  The `mmap` leaf loop walked the whole range
   even when `PROT_NONE`/private-anonymous-lazy installed no PTE; a 64 GiB
   `PROT_NONE` reservation was 16.7M iterations with interrupts disabled.
   A non-`MAP_FIXED` lazy mapping now skips the walk after registering the
   VMA.  `MAP_FIXED` still walks (it must drop replaced leaves).

### Measured A/B

Host: 4-core workspace, no `/dev/kvm`, QEMU TCG.  Sibling agents were running
several test guests throughout (load average ~25), so absolute cycles are
inflated 2-4x versus the quiet-host A33 numbers; every row below is the *same
guest workload* on the two kernels, booted back-to-back from the same image
and probe binaries.  `run_fast.py` rows are the minimum cycles/op over three
100,000-call repetitions inside one boot; the `spin`/`rdtsc`/vDSO control
rows moved by less than 15% between the two boots, which is the noise floor
for the syscall rows.

```
# main e86a641f vs perf-entry (fixed build), same image, same probes.
# Run the pair twice, alternating; the table takes each row's minimum over
# the two boots (per-boot summaries: results/fast-{base,opt}{,-1}).
python3 tests/perf/run_fast.py --runs 1 --reps 3 --no-build --kernel /tmp/perf-entry-base/kernel.bin --tag fast-base
python3 tests/perf/run_fast.py --runs 1 --reps 3 --no-build --kernel /tmp/perf-entry-opt/kernel.bin  --tag fast-opt
python3 tests/perf/entry_regression.py --kernel /tmp/perf-entry-opt/kernel.bin \
    --baseline-kernel /tmp/perf-entry-base/kernel.bin --tag entry-ab
```

| workload (guest TSC cycles/op, min of 2 boots) | main | perf-entry | ratio |
|---|---:|---:|---:|
| native `getpid`, vDSO page (control) | 33.7 | 29.0 | 1.16x |
| native `getpid`, raw v2 `syscall` | 44,018 | 4,480 | **9.8x** |
| native `getpid`, `int 0x80` | 51,921 | 16,542 | **3.1x** |
| native `uptime` (`SYS_CLOCK_GETTIME`) | 52,043 | 3,893 | **13.4x** |
| native `ticks` (raw v2 `syscall`) | 56,158 | 4,726 | **11.9x** |
| native `rdtsc` control | 113.2 | 80.9 | 1.40x |
| Linux `getpid` (`syscall`) | 65,806 | 10,032 | **6.6x** |
| Linux `getppid` | 80,321 | 28,432 | **2.8x** |
| Linux `clock_gettime` | 58,200 | 11,767 | **4.9x** |

The second boot pair reproduced the same direction (native `getpid` 7.4x,
Linux `getpid` 7.8x, Linux `clock_gettime` 4.9x, native `uptime` 15.0x); the
`rdtsc` control's 1.4x spread across the four boots bounds how much of the
ratio can be host drift.  The remaining cost is the syscall entry/exit itself
plus real work; the unarmed-timer scan (a fixed ~400-slot walk) is gone from
all of them.  The within-boot `make test-abi-perf` gate corroborates the native clock split on
the candidate build: `clock_mono_trap` 9,646 vs `clock_mono_vdso` 30
cycles/op (322x), with `vdso_v2=1 clock=1 iovec=1`.

`tests/perf/entry_regression.py` (Linux ABI probes, one boot per kernel):

| workload (guest TSC cycles) | main | perf-entry | ratio |
|---|---:|---:|---:|
| pthread create+join, 24 threads, shared mm (total) | 16,608,832 | 8,783,704 | **1.89x** |
| 64 GiB `PROT_NONE` private reservation | 1,370,184,138 | 357,074 | **3,837x** |
| 4 KiB reservation (control) | 41,050 | 49,988 | 0.82x |
| priority checks passed (11 total) | 4/11 | 11/11 | - |
| priority after 40 x 2 ms `nanosleep` | 1 (FAIL) | 10 (ok) | - |
| scheduler priority for nice 19 / -20 | 1 / 1 (FAIL) | 13 / 7 (ok) | - |

The 64 GiB row is the per-4 KiB validation loop: 16.7M iterations before,
none after.  The thread row is create+join of *concurrent* threads, so the
eight-slot per-CPU cache absorbs the steady state but a 24-release burst
still overflows it; the sequential create/exit case reuses every stack.

Kernel-stack reaping, measured from the 4-CPU serial heartbeat after the boot
stress task creates, kills and reaps four workers
(`tools/test_qemu.py`-style boot, `-smp 4`):

| -smp 4, t=2000 ms | main | perf-entry |
|---|---:|---:|
| `tlb s` (shootdowns) | 5 | 1 (the explicit boot round) |
| `tlb a` (acknowledgements) | 15 | 3 |

Gates on the candidate build: BIOS and UEFI serial 36/36; the full Linux ABI
suite (static/dynamic/PIE glibc, POSIX timers, itimers, priority, fds, IPC,
seccomp, io_uring, namespaces, /proc, /sys) PASS, where the timer probes alone
print `TIMER-OK` and `ADMIN-ITIMER-OK`/`ADMIN-OK`; glibc pthreads PASS; Linux
IPC PASS (109 checks); native ABI perf PASS; SMP 1 and 4 CPUs BIOS+UEFI PASS;
`make verify` 21/21 on both images.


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
much more expensive: the legacy `alloc_contig` scans the bitmap for a run,
which is O(pages) in the worst case, and the O6 2 MiB-aligned path scans
aligned candidate starts (`alloc_contig_aligned`). They are meant to be rare
(the 4 MiB/64 MiB benchmark buffers, VFS file growth). The measured 2×4 MiB
allocation is ~27 µs and 2×64 MiB is ~0.49 ms under TCG, versus 1.25 µs per
small-object alloc/free in the same loaded run.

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

The numbers above are the pre-A33 behaviour: `fxsave`/`fxrstor` were
unconditional on every switch.  A33 is rebased here onto the A18 per-CPU
scheduler and the A21 process layer (on top of A14/A26/A30/A31/A32/A34/A36);
see **A33: lazy FPU switching and PCID on the SMP/A21 tree** below for
same-workload TCG measurements.  The 78 ns KVM figure was not re-measured
because this workspace has no `/dev/kvm`.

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
| **2 MiB-aligned large heap runs (O6)** | `heap::alloc_huge`, `pmm::alloc_contig_aligned`, `vmm::ensure_identity_huge_2m` | A 2 MiB+ request gets an exact 2 MiB-multiple run at a 2 MiB-aligned PA, so it spans exactly `size/2MiB` huge leaves and no inline header offset. A 64-entry tracker (1.5 KiB) frees without touching the buffer; the old inline-header 4 KiB-run path remains the fallback. |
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
* **PCID validation on real hardware.**  The code is implemented but only the
  fallback path could be exercised here (QEMU TCG lacks PCID/INVPCID and this
  workspace has no `/dev/kvm`).  A tagged-switch benchmark is outstanding.
* **FPU-heavy task switching.**  Lazy FPU is neutral for tasks with live
  x87/SSE state; avoiding save/restore on every switch for them would need a
  different policy, not just dirty tracking.
* **Console drawing beyond the row-mask path.** A glyph still writes 512 B of
  framebuffer; there are no AVX/non-temporal stores, and the shadow covers at
  most 256x96 cells (larger displays use the immediate glyph path). `clear`
  is bandwidth-bound and shows no stable gain under TCG. There is no software
  cursor, underline or inverse attribute in framebuffer mode (there was none
  before either); VGA text mode still uses the hardware cursor.
* **Pipes are polling.** Full/empty pipes sleep in 1–2 ms increments instead of
  using wait queues; throughput is fine, latency is not.
* **Large heap allocations are 2 MiB-aligned, but small ones are not.** The
  identity map has used 2 MiB leaves for 0..8 GiB all along (the earlier
  "mapped 4 KiB at a time" claim here was wrong). Since O6, `kmalloc` requests
  of 2 MiB or more get an exact 2 MiB-multiple, 2 MiB-aligned run tracked in
  `HUGE_ALLOCS`; smaller allocations still consume 4 KiB slab pages and may
  share a huge leaf with unrelated objects. The measured TCG result is parity
  with a forced 4 KiB alias, not a bandwidth win; hardware TLB evidence is
  still missing because QEMU cannot provide it.
* **Initrd is searched linearly** in the VFS (linked-list children), which is
  irrelevant at 14 nodes and would not scale.

## Storage: FFS2 commit and block write path (measured 2026-11-24)

Environment: QEMU TCG, no `/dev/kvm`, 4 host cores shared with other build and
test streams (load average 10-21 during these runs), FFS2 image on `/dev/shm`.
The guest's `rdtsc` counts host time, and the kernel's PIT-calibrated TSC
frequency is not trustworthy under TCG, so **cycles/op from the guest are the
comparison metric**; host wall-clock is reported only to show the noise. Every
number below comes from `tests/fs/ffs2_perf_test.py`, which builds a private
96 MiB FFS2 image, injects a static glibc Linux-ABI probe and a freestanding
native probe, runs each timed row as its own guest command, and checks
`fsck.ffs2 --check` on the extracted partition afterwards.

### What was charged per commit

A commit is `write data blocks / flush / write metadata nodes / flush / write
superblock pair / flush`.  Before this change every one of those 4 KiB block
transfers *also* flushed the device cache, and NVMe issued one `FLUSH` command
per 512-byte sector:

* `ata.rs` flushed after every `write_sectors` call (one per 4 KiB block);
* `ahci.rs` issued `FLUSH CACHE EXT` after every DMA write **and**
  `block::Device::flush()` returned `Ok(())` without issuing anything, so the
  FFS2 metadata/commit barrier was a no-op on AHCI;
* `nvme.rs` called `FLUSH` after every `write` command, and the block layer
  issued one NVMe command plus one `alloc::vec!` per 512-byte sector;
* `ffs2_rw/commit.rs` printed `ffs2: commit gen=... ms=...` on every commit.
  At 115200 baud that line costs about 7 ms, i.e. a large fraction of the
  latency it reports.

A temporary phase-instrumented build (not committed) attributed a commit on
this image to 8 block writes (32 KiB of metadata + the superblock pair), 2
block reads and 3 flushes.  Its `trees` phase (path-copy, derived-tree rebuild
and the node writes) was dominated by those block writes; the in-memory tree
construction was a small fraction.  A 4 KiB ATA PIO write costs ~2.7M guest
cycles (~1 ms) on an idle host in this measurement and ~0.16G cycles when the
host is oversubscribed, so removing the per-block flush removed overhead that
sat on top of an already PIO-bound path rather than the path itself.

### Before/after

Workloads: `w1` = one `write(2)` of 1 byte (the inode is inline, so this is a
pure metadata commit), `w2k` = one `write(2)` of 2048 bytes (one commit, one
data block), `w64k` = one `write(2)` of 64 KiB (one transaction, 16 data
blocks), `nw64k` = one **native** `write(2)` of 64 KiB, which the native
dispatch copies in 2048-byte chunks (32 transactions).

The pair below is a fresh build of each kernel on an idle host (load 1.2),
same 96 MiB FFS2 fixture, same probes, run back to back:

| row | commits/op | baseline `e86a641f` | this work | speed-up |
|---|---|---|---|---|
| `w1` (1 B) | 1.04 | 105.1M cyc, 65.5 ms | 21.6M cyc, 17.7 ms | **4.9x** |
| `w2k` (2 KiB) | 1.02 | 106.1M cyc, 51.5 ms | 33.7M cyc, 16.4 ms | **3.2x** |
| `w64k` (64 KiB) | 1.05 | 147.8M cyc, 74.3 ms | 78.1M cyc, 42.4 ms | **1.9x** |
| `nw64k` (native 64 KiB) | 32.10 | 4.64G cyc, 1887 ms | 1.02G cyc, 427 ms | **4.5x** |

`cyc` is guest `rdtsc` per operation, `ms` is host wall clock per operation
(the harness times the guest command from the serial side).  Per commit the
native row went from 58.8 ms to 13.3 ms; the kernel's own per-commit counter
(TSC-calibrated, so only indicative) moved from a 8-11 ms p50 with a 72 ms
maximum to no commit above the 250 ms slow-commit threshold.  The 1-byte row
is the cleanest single-commit measurement: removing ~20 device cache flushes
and one 7 ms serial line per commit took a metadata commit from 63 ms to
17 ms.

Earlier runs on a loaded host (load 10-25, several builds and guests from
other workstreams) showed the same direction with much larger absolute times:
interleaved 3-round medians were 2725M -> 1077M cycles for `w1` (2.53x) and
2500M -> 1780M for `w64k` (1.40x), and the native row 84.5G -> 30.3G (2.79x).
Those numbers are kept in `tests/perf/results/ffs2-ab-*`; the idle pair above
is the one to quote.  Re-running the *same saved image* is not a controlled
comparison (each run adds a 1.3 MiB file, so the free map and checksum tree
differ between runs); build a fresh image per measurement.

Reproduce (from the repo root; one build per kernel):

```sh
python3 tests/fs/ffs2_perf_test.py --tag after --save-image /dev/shm/ab-after.img \
    --rows w1,w2k,w64k,nw64k
# build the baseline kernel, then:
python3 tests/fs/ffs2_perf_test.py --tag baseline --save-image /dev/shm/ab-base.img \
    --rows w1,w2k,w64k,nw64k
```

Each probe prints `FFS2PERF[-(NATIVE)] <row> bytes=.. n=.. total_cyc=.. per_cyc=..`
and the harness records the superblock sequence delta as the commit count, so
"one commit per 64 KiB write" and "32 commits per native 64 KiB write" are
measured, not assumed.

### A trap found on the way: DMA from a kernel virtual address

The first version of the multi-sector AHCI/NVMe change handed the caller's
buffer to the HBA as the PRDT/PRP address, on the assumption that kernel
memory is identity-mapped.  That is true for the heap (and for the boot
stack), but **per-task kernel stacks are mapped in the high half**
(`vmm::map_kstack`), and the FFS2 core reads and writes B-tree nodes through
stack `Block` temporaries (`ffs2/core/src/btree.rs:42,410`,
`volume.rs:127,155,232`).  Mounting a second FFS2 volume from the shell
therefore read metadata into a bogus physical address and failed with
`Corrupt`, while the same mount at boot succeeded.

Both drivers now stage every transfer through a 64 KiB DMA bounce window
(`AHCI` per port, `NVMe` per controller, falling back to one page), which is
what `virtio_blk` has always done.  A caller's virtual address is never given
to a device.  The cost is one `memcpy` per command window, which is noise next
to the command itself; the multi-sector win (1 command per 64 KiB instead of
1 per sector) is unchanged.

### Gates run for this change

| gate | result |
|---|---|
| `make -j1` (full build, BIOS+UEFI) | ok |
| `make test` (mock selftest + BIOS + UEFI) | 36/36 and 36/36, all suites pass |
| `make verify` | 21/21 checks |
| `tests/ffs2/run.sh` (host core + corruption + fuzz) | all pass, 19 write checks, 250-image fuzz |
| `tests/fs/ffs2_mount_test.py` (ATA + AHCI + NVMe) | RESULT: PASS |
| `tests/fs/ffs2_rw_test.py` (COW + power-cut matrix) | 17 PASS, 0 FAIL |
| `tests/fs/ffs2_snapshot_test.py` | 53 PASS, 0 FAIL |
| `tests/fs/ffs2_xattr_test.py` | 9 PASS, 0 FAIL |
| `tests/fs/hostfs_large_test.py` | RESULT: PASS |
| `tests/fs/persistence_test.py` / `links_test.py` | RESULT: PASS |
| `tests/fs/mount_fat_test.py` / `fat_negative_test.py` | RESULT: PASS |
| `tests/fs/ahci_nvme_mount_test.py` (q35 AHCI+NVMe) | RESULT: PASS |
| `tests/nvme/nvme_test.py` | PASS (incl. `nvme read 1 32` PRP list, write verified on host) |
| `tests/ahci/ahci_test.py` | PASS |
| `tests/fs/4kn_test.py` (4Kn NVMe) | RESULT: PASS |
| `make test-largefile` (300 MiB, idle host) | RESULT: PASS |

`make test-fs` was run as its seven component suites (the aggregate target was
killed twice by unrelated host cleanup while other streams were building);
every component passed.  Two earlier `make test-largefile` attempts on a
loaded host failed only the serial-marker assertions (the harness's 1800 s
per-command limit) while every host-side data assertion passed; the idle-host
run passed all assertions.

### Gaps (exact blockers)

* **The native 64 KiB write is still 32 commits.**  The 2048-byte copy loop is
  `syscall.rs` `file_write` (`raw: [MaybeUninit<u8>; 2048]`), and the single
  commit trigger is `Fs2::with_writer` in `kernel/src/ffs2.rs`.  Neither file
  is in this stream's scope.  Batching at the mount layer alone cannot be
  crash-safe here: `close()` does not sync, `SYS_SHUTDOWN` calls
  `acpi::poweroff()` directly, and a deferred tail would be lost on poweroff
  and on the existing `ffs2_rw`/`largefile` write-then-shutdown scenarios.
  The safe sequence is: raise the native chunk to 64 KiB (or add a dirty-range
  `writev`-style API in `mount.rs`), then make `fsync`/`close`/`poweroff`
  flush.  Measured cost of not doing it: 32.1 commits/op, 30.3G cycles vs
  0.44G for the same 64 KiB written as one transaction in this build.
* **ATA PIO is the per-block floor.**  ~12 ms per 4 KiB block on an idle host
  (8 sectors x 256 `outsw` + per-sector status polling).  Bus-master IDE DMA is
  the fix; it is a new driver path (PRD table, BMIDE registers), not a tweak.
* **Free/refcount/root derived trees are still rebuilt every commit.**  The
  packed checksum tree is now path-copied from a published item list (see the
  derived-tree section below), which removed the ~130-node rebuild per small
  write; the remaining trees are 1-2 nodes on the tested volume.  Path-copying
  them would save a few blocks, not the dominant cost.
* **AHCI/NVMe are untested on real hardware here.**  The QEMU evidence is
  `make test-fs` (AHCI/NVMe FAT32 mounts), `make test-4kn`, `make test-ffs2`,
  and the driver suites in `tests/nvme/` and `tests/ahci/`; no physical SATA or
  NVMe device was exercised.

## Follow-up: FFS2 derived-tree commit on a 1.5 GiB volume (measured 2026-11-24)

The 96 MiB fixture above has only a handful of allocated blocks, so it cannot
show the derived-tree cost that dominates a desktop profile.  This measurement
uses `tests/fs/ffs2_commit_perf_test.py` / `make test-ffs2-perf`:

* a raw 1536 MiB FFS2 volume as `ata1s` (whole-volume, not an MBR partition),
  filled by the host writer with a 384 MiB file: **98,304 data blocks**,
  ~6.2k packed checksum windows (~130 checksum-tree nodes);
* the same image bytes (a cached sparse file copied to `/dev/shm`) for every
  run, mounted `ffs2 ata1s /mnt/big`;
* three 4 KiB rows from `tests/fs/ffs2_perf.c`: `w4k` = 24 appends,
  `w4kov` = 24 overwrites of an 8-block window, `w4kfs` = 12 appends with
  `fsync` after each; one commit per write plus the open/truncate commit;
* guest `rdtsc` per operation (median and mean) and the kernel's per-commit
  counters (`+meta`, `-freed`, `total_ms`) read through `ffs2stat`;
* host wall clock per guest operation from the serial harness.

Baseline is main `d0edc7e2` plus the same `ffs2stat` commit-shape telemetry and
the same probe.  Four runs were interleaved (base, final, base, final) because
other workstreams kept two TCG guests on the four host cores; the table uses
the lighter pair (base-2/final-2), which is the conservative comparison.

| row | commits/op | base commit ms/op (median) | final commit ms/op (median) | speed-up | base host ms/op | final host ms/op | base `+meta` | final `+meta` |
|---|---|---|---|---|---|---|---|---|
| `w4k` (4 KiB append) | 1.08 | 173.5 (158.8) | 5.6 (6.1) | **31.0x** | 189.3 | 16.0 | 145 | 8 |
| `w4kov` (4 KiB overwrite) | 1.04 | 130.1 (120.6) | 5.0 (6.3) | **26.0x** | 143.5 | 16.0 | 145 | 9 |
| `w4kfs` (append + fsync) | 1.08 | 198.2 (196.4) | 4.8 (5.4) | **41.3x** | 223.7 | 24.1 | 145 | 8 |

Kernel commit time for the whole 64-commit run fell from **9,665 ms to
310 ms** (31.2x); the worst single commit fell from 248 ms to 21 ms, and the
slow-commit (>250 ms) counter went from 0-54 to 0.  A second final run
(`ab-final-3`) measured 5.8/6.3/5.6 ms per commit.  The heavy-load base
run (base-1) measured 614.8/438.6/286.2 ms, while the final path stayed at
5.0-5.8 ms per commit in both final runs, so the direction is not a load
artifact.  Large
transactions (the 300 MiB write and the whole-file/snapshot deletes in
`make test-largefile`) still take the from-scratch canonical checksum rebuild,
so their tree shape and reclamation match the old implementation exactly.

`+meta` is the load-independent structural number: the old commit wrote
**145** metadata blocks (~580 KiB) for every 4 KiB write because it rebuilt the
whole checksum tree; the new commit path-copies the changed checksum windows
and rewrites the 1-2 node free/refcount/root trees, so it writes **8-9**.
`tests/fs/ffs2_commit_perf_test.py` fails with `--max-meta 32` (the default)
on the baseline kernel for all three rows and passes on the new one.

Host fsck on the resulting volume is clean after every run.  Crash safety is
covered by the unchanged FFS2 gate (`make test-ffs2`: power-cut stages 1-5,
snapshot create/delete/live-write crash matrix, 53 snapshot checks); the
commit still writes data, flushes, writes metadata, flushes, then publishes
the primary+backup superblock pair.
