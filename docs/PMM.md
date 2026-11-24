# Physical page allocator: buddy orders + per-CPU caches

Status: **Phase 3 implemented and gated**.  This document describes
`kernel/src/pmm.rs`; see `docs/FRAME_DB.md` (frame-database branch) for the
five-phase physical-memory plan.  Phase 3 replaces the single rotating bitmap
scan used for every single-page allocation with an order-based buddy allocator
and per-CPU order-0 caches.  The public PMM API is unchanged.

Measured on the committed `buddy-vs-bitmap` run: single-page alloc/free is at
parity (1.02x), 4 MiB and 64 MiB contiguous allocation are 4.98x/5.45x faster,
and the 64 GiB `PROT_NONE` lazy-reservation workload is unchanged (1.03x).
Batched 256-page alloc/free is 0.42x (2.4x slower) because the bounded
per-CPU cache flushes and buddy-coalesces the overflow; no other speedup is
claimed.

## Why

The historical allocator was one bitmap behind one global `IrqSpinLock`.
Single-page allocation was O(1) in the common case but every allocation and
free serialized on that lock and updated a rotating hint.  Contiguous
allocation was a linear bitmap scan.  Phase 3 keeps the bitmap as the exact
reservation record and stats source, but makes the hot path a per-CPU cache and
replaces the global scan with buddy split/coalesce.

This is a scalability/ownership change, not a claim that ordinary workloads
are twice as fast.  The measured gains are listed below; no other speedup is
claimed.

## Data structures

The metadata is one contiguous boot reservation, placed at 32 MiB when
possible and never below 16 MiB, so it is addressable with the initial 8 GiB
identity map before `vmm::init_high`.

| array | size at 64 GiB | purpose |
|---|---:|---|
| allocation bitmap | 2 MiB | one bit per managed 4 KiB page; exact free/used record |
| state bytes | 16 MiB | `FREE(order)`, `INTERIOR`, `CACHED`, `RESERVED`, `ALLOC` |
| order bitmaps | ~4 MiB | one bit per possible block start at each order 0..24 |

Total metadata is ~22 MiB at the 64 GiB ceiling, ~356 KiB on a 1 GiB guest.
`pmm::bitmap_phys`/`bitmap_bytes` still describe only the allocation bitmap;
`pmm::metadata_bytes` reports the whole reservation.  The reservation is
recorded like every other boot reservation, so `free_pages` refuses it.

Orders 0..24 cover one 64 GiB block.  `alloc_contig` remains capped at
`MAX_CONTIG_PAGES = 65536` pages (256 MiB) by the existing public API; a
256 MiB frame-database metadata request is exactly order 16 and is served by
splitting a larger free block when one exists.  No free-list metadata is stored
inside free pages: this matters because free blocks above 8 GiB are created
before the high identity map exists.

## Allocation

* `alloc_page`: pop from the current CPU's order-0 cache.  On a miss, refill
  32 pages from the buddy bitmaps under `PMM_LOCK` and return one.  The cache is
  per CPU (`smp::cpu_index`, 16 slots, 64 pages each, hard bound 1 MiB per CPU).
* `alloc_page_below` / `alloc_page_above`: scan block-start bits inside the
  requested page window from the largest order down, split the selected block
  down to the target page, and republish the untouched buddies.  Both functions
  honour their limits exactly; boot `vmm::init_high` uses `below` for page
  directories before the high map exists.
* `alloc_zeroed_page*`: unchanged wrappers around the above.
* `alloc_contig(pages)`: drain every per-CPU cache (so cached pages can
  coalesce), allocate `ceil(log2(pages))`, return the block base and republish
  the unused tail as smaller free blocks.
* `alloc_contig_aligned(pages, align)`: allocates a
  `max(pages, align)`-sized power-of-two block, so the base alignment follows
  from buddy alignment; the tail is returned.  This preserves the huge-heap
  caller's 2 MiB alignment and the 256 MiB cap.

## Free

* `free_page`: atomically claims `ALLOC -> CACHED`, pushes onto the local
  cache, and batches the whole cache back to the buddy lists when full.
* `free_pages`: small ranges use the cache; large ranges claim all pages with
  `ALLOC -> INTERIOR`, then free the range as aligned buddy blocks in one
  `PMM_LOCK` section.
* Freeing a reserved page increments `reserved_frees`; freeing an
  already-free/cached page increments `double_frees`; an out-of-range address
  increments `invalid_frees`.  The page is not freed.  This is deliberate:
  the old allocator silently ignored all three, which hid caller bugs.
  `pmm::faults()`/`Stats` expose the counters and `mem` prints them.
* `free_page`/`free_pages` remain `()`-returning, so all existing callers are
  source-compatible.  The old best-effort behavior for a mixed range is kept
  (free the allocated pages), but every skipped page is counted.

## Reservations

Boot still reserves, in this order:

1. low 1 MiB (BIOS/EBDA/VGA/stage2),
2. the kernel image plus its 8 MiB window,
3. the Linux low window 4..16 MiB,
4. the BootInfo page and the boot memory map,
5. the framebuffer if present,
6. the PMM bitmap + state + order-bitmap metadata.

The buddy order bitmaps are built **after** all reservations, from the bitmap.
A reserved page therefore never appears in a free block, and no allocation path
can hand one back.  At runtime `reserve(start, end)` drains/carves any free
block covering the range and marks every page `RESERVED`.

## Invariants

* At most one of these is true for a managed page: it is `ALLOC`/`CACHED` and
  marked used in the allocation bitmap, it is the base of exactly one free
  block and marked free, it is `INTERIOR` in exactly one free block, or it is
  `RESERVED` and marked used.
* A free block of order `k` is naturally aligned to `2^k` pages; its start bit
  is set in order bitmap `k`, and no other order bitmap has a bit inside it.
* `FREE_PAGES` counts pages that are available to callers, including pages
  sitting in per-CPU caches.  Cached pages are marked used in the allocation
  bitmap (so contiguous allocation cannot take them behind the cache's back)
  but reported separately as `stats.cached`; `free_bytes()` includes them,
  matching the old allocator's accounting.
* The 4..16 MiB Linux window, the 16 MiB kernel load address and
  `phys_to_virt(pa) == pa` are unchanged.  The 64 GiB design ceiling is
  unchanged; `pmm::MAX_PHYS`, `managed_bytes()` and `max_phys()` keep their
  values.

## Tests

`make test-pmm` boots BIOS and runs `tests/pmm/pmm_test.py`:

* `pmmselftest` allocates, writes every page of, verifies and frees one block
  at every order 0..24 (orders above 16 MiB may be reported skipped on a small
  guest; orders 0..12 are mandatory),
* non-power-of-two contiguous (`12345` pages) and 2 MiB-aligned contiguous
  allocations,
* `alloc_page_below(32 MiB)` and `alloc_zeroed_page_below(1 MiB)`, plus
  `alloc_page_above(8 GiB)` when the guest has high memory,
* reserved-page refusal (low 1 MiB and Linux window), cached and post-drain
  double-free detection,
* cache fill/drain accounting and final free-count restoration,
* contiguous free/reuse after a full free.

The same self-test runs as one `selftest` check, so `make test` exercises it on
BIOS and UEFI.

## A/B methodology

`tests/pmm/pmm_ab.py` runs the *same* in-kernel `pmmbench 5` source against two
kernels: the candidate buddy build and a baseline built from
`ac03f010` with only the benchmark command added to the old `pmm.rs`.  It also
runs the existing `tests/perf/reserve_bench.c` 64 GiB `PROT_NONE` lazy-mmap
probe on both.  Both boots use a 1024 MiB QEMU TCG guest, the same FFS2 image
and the same loaders.  `pmmbench` reports the minimum of five rounds of:

* 32768 x (`alloc_page` + `free_page`),
* 64 x (256 single-page allocations then frees),
* 64 x (`alloc_contig(1024)` + `free_pages`),
* 8 x (`alloc_contig(16384)` + `free_pages`).

The baseline procedure (kept out of the repository) is:

1. `git worktree add /tmp/ferrum-buddy-base ac03f010`
2. seed it with `SRC=<buddy-worktree> tools/worktree-seed.sh /tmp/ferrum-buddy-base`
3. copy the `Bench`/`bench()` function and the `pmmbench` shell command into
   that tree's old `pmm.rs`/`shell.rs` (benchmark-only change, no allocator
   edit),
4. `make kernel`
5. `python3 tests/pmm/pmm_ab.py \
      --baseline-kernel /tmp/ferrum-buddy-base/build/kernel.bin \
      --tag buddy-vs-bitmap --attempts 4`

The harness converts the guest `cpo100` value to nanoseconds using the TSC
frequency printed at boot, and reruns the full pair (up to `--attempts`) until
the baseline/candidate TSC calibrations agree within 10%.  A TSC calibration
that drifts more than 10% is reported as an unfair run rather than silently
compared.  Results are written to `tests/pmm/results/<tag>/` (`summary.md`,
`summary.json` and both raw serial logs).  Run the two kernels on the same
host and load class; do not compare numbers from different runs or machines.
QEMU/TCG has no stable cycle source under host load, so treat small
differences as noise.

## Measured results

Committed run: `tests/pmm/results/buddy-vs-bitmap/` (BIOS, 1024 MiB guest,
QEMU TCG; baseline TSC 2.509 GHz, candidate 2.513 GHz, drift 0.2% one attempt).

| workload | baseline ns/op | buddy ns/op | baseline/buddy |
|---|---:|---:|---:|
| `alloc_page` + `free_page` | 304.8 | 298.0 | 1.02x |
| 256-page alloc/free batch | 306.1 | 731.4 | 0.42x |
| `alloc_contig(1024)` = 4 MiB | 82,312.1 | 16,538.8 | 4.98x |
| `alloc_contig(16384)` = 64 MiB | 1,313,972.6 | 241,285.8 | 5.45x |
| 64 GiB `PROT_NONE` lazy reserve | 12,909.5 | 12,569.0 | 1.03x |
| 4 KiB `PROT_NONE` control | 1,597.4 | 1,431.8 | 1.12x |

Interpretation:

* Single-page allocation is at parity with the old bitmap allocator on this
  TCG guest; no single-page speedup is claimed.
* Contiguous allocation is ~5x faster because buddy split/coalesce replaces
  the old linear bitmap run scan.  This includes the 256 MiB order-16 request
  the frame database makes at boot and later.
* The 256-page batch is 2.4x slower: 64 pages fit in the per-CPU cache and the
  overflow is flushed and coalesced one page at a time.  This is the cost of
  maintaining mergeable buddy state; a bigger cache would hide it in this
  benchmark but strand more memory per CPU.
* The existing 64 GiB `PROT_NONE` lazy-reservation workload is unchanged
  (within noise); Phase 3 does not touch VMA metadata, and no VM speedup is
  claimed.

## Not claimed / remaining gaps

* QEMU TCG only; no physical-hardware validation.  TSC-based numbers are noisy
  under host load, hence the TSC-drift retry and the explicit batch regression.
* Single-page allocation is at parity, not faster.  The 256-page batch is
  slower because the bounded cache flushes and coalesces the overflow.
* `free_page`/`free_pages` still have no refcount.  Reserved pages and double
  frees are counted and refused, but a double free remains a caller bug.
* The self-test drains/fills the BSP cache.  Remote per-CPU drain is exercised
  by SMP boots and contiguous allocation, not by a dedicated concurrent
  allocator hammer from multiple CPUs.
* Runtime `reserve(start, end)` is implemented and buddy-aware but has no
  in-tree hot-path caller, so only boot reservations are covered by tests.
* `alloc_contig_aligned` cannot satisfy an alignment larger than the 2^24-page
  (64 GiB) maximum order; all in-tree callers use <=2 MiB alignment.

