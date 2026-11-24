# Frame database and physical-memory ownership

Status: **Phase 1/2a/2b integrated on top of current main** (branch
`framedb-merge`, not yet merged to `main`). `kernel/src/frame.rs` is a dense
per-PFN database allocated from the buddy PMM; `kernel/src/vfs.rs` tags
page-cache slots with `(slot, generation)` frame owners and keeps an intrusive
LRU.  The branch was started on main `18f8ca5d` and rebased onto main
`76f8df9b`, which already contains the buddy/per-CPU PMM (45266796), adaptive
readahead/fault-around (bbdb129b) and the shared-writable fault-around fix
(e5f67476).  Phase 3's allocator exists independently; Phases 4–5 are still
design only and are not claimed.

## Why

The sparse COW hash (`128 Ki` slots, 1 MiB `.bss`, one global `IrqSpinLock`)
was a scalability cap: every COW/fork/teardown page took the global lock and
at most 65,536 shared private pages were representable. Ownership was split
between that hash, PTE bits, page-cache refs and memfd state. `pc_find_pa`
previously fell back to a 16 Ki-slot scan on a hint miss.

A frame database gives one record per physical frame, direct PFN indexing,
atomic refcounts and a place for owner/page-cache/LRU/rmap state. The large
wins are indirect (reclaim, swap, THP, a page cache that can use most RAM);
the direct VM gains are expected to be roughly 1.05–1.3×, not 2×.

## Phase 1 — dense refcounts

- `kernel/src/frame.rs`: one 16-byte `FrameMeta` per managed frame
  (`refs`, `flags`, `owner`, `aux`, all atomic).
- The array is allocated from PMM after `pmm::init`/`vmm::init_high` and
  **zeroed at boot**; it is not in `.bss` or the 64 MiB kernel bound.
- The run is converted to `STATE_RESERVED` with `pmm::reserve` immediately
  after zeroing, so `free_page(s)` refuses it.  It is a normal `alloc_contig`
  request, bounded by `MAX_CONTIG_PAGES` (256 MiB); the pages leave the free
  count at allocation.  (`pmm::stats().reserved` is the boot-reservation
  counter, so it does not include this runtime reservation.)
- At 14 GiB the metadata is ~56 MiB; at the 64 GiB ceiling it is exactly
  256 MiB (65,536 pages), which fits the PMM contiguous cap.
- `refs == 0/1` preserves the old implicit-one mapping convention;
  `refs >= 2` is tracked. `ref_add`/`ref_drop` use CAS loops; no global lock.
- `pageref.rs` becomes a compatibility wrapper, so fork/COW/teardown call
  sites are unchanged.
- A boot self-test checks add/refs/drop/1/free plus owner/generation and
  CACHE/DIRTY/REMOVED flag transitions.
- Gate: `make`, `make test`, `make test-linux`, `make test-threads`,
  `make test-fs`, `make test-largefile`, `make verify`; A/B fork/COW/exec/
  munmap/teardown. No speed claim without the same workload on the old hash.

## Phase 2 — owner, flags, cache index, LRU

- Use `owner` for `(page-cache slot, generation)` and `flags` for
  CACHE/COW/SHARED/DIRTY/WRITEBACK/RMAP.
- Page-cache `put`/`hold`/`mark_dirty`/lookup become O(1) by PFN; remove the
  `pc_find_pa` 16 Ki scan. A stale owner tag is validated by generation.
- LRU prev/next live in per-slot `u16` arrays, not in `FrameMeta.aux`; the LRU
  is over page-cache slots and the frame owner resolves a PA to its slot in
  O(1).  CACHE/DIRTY/REMOVED are mirrored into frame flags at insert, dirty,
  sync and tombstone transitions.
- Gate: page-cache probe, `test-linux`, `test-fs`, fork/COW/truncate tests.

**Implemented 2a:** `PC_GEN` is a per-slot generation, bumped on every slot
reuse and never zero; `pc_insert_locked` installs `(slot, generation)` in the
frame.  `pc_find_pa` tries the owner first, then the old PA hint as a bounded
fallback, and no longer scans all 16 Ki slots.  A removed-but-mapped page
keeps its owner until the last `pagecache_put`, so the final put can still
find and free it.

**Implemented 2b:** `PC_LRU_PREV`/`PC_LRU_NEXT`/`PC_LRU_HEAD`/`PC_LRU_TAIL`
form an intrusive LRU over cache slots; hits, pins and nested fills move the
slot to the head, and eviction walks back from the tail skipping dirty,
removed or referenced entries.  Insert sets `FLAG_CACHE`; `mark_dirty`,
`sync`, invalidate, truncate, `drop_mount` and tombstone transitions mirror
DIRTY/REMOVED.  The boot self-test covers owner/generation and flag
transitions.

## Phase 3 — buddy allocator and per-CPU pages

- Provided independently by main's PMM merge (45266796): order-based buddy
  lists 0..24, per-CPU order-0 caches, per-page state bytes and per-order
  block bitmaps, with the old `alloc_page`/`alloc_pages`/`alloc_contig`/
  `alloc_contig_aligned`/`alloc_page_below/above`/`free_page(s)` API.
- Frame metadata is a boot `alloc_contig` request made after `pmm::init` and
  `vmm::init_high`, then reserved with `pmm::reserve`; it does not replace or
  bypass the buddy allocator.  Keep the 4..16 MiB Linux window, kernel window
  and PMM reservations exact.
- Gate: PMM unit/self-tests, `make test`, `test-linux`, `test-fs`, SMP,
  allocation A/B. Large contiguous allocations must still work.

## Phase 4 — reverse maps and page-cache v2

- Add a bounded reverse map from frame to mappings (or a side table with a
  documented cap) so truncate/unmap can zap PTEs and reclaim can find users.
- Page cache entries reference frames, not a separate PA hash; dirty/
  writeback/LRU state moves with the frame. Writeback remains bounded.
- Gate: page-cache eviction/reclaim/truncate probes, `test-largefile`,
  `test-fs`, `test-linux`; no claim of full reclaim until rmap is proven.

## Phase 5 — THP, reclaim, swap, OOM

- Compound-page metadata, PMD COW, huge zero page; only after rmap.
- Reclaim/zram/disk swap and OOM policy last. Swap must never sit on the
  sparse hash or an unproven rmap.
- Gate: dedicated reclaim/swap/THP tests plus the full suite; physical
  hardware/OOM claims only with measured evidence.

## Phase 4 concrete interfaces

- `FrameMeta.aux` is a bounded head index into a reverse-map side table.
- Side table entry: `RmapEntry { frame: u32, pml4: u64, va: u64, next: u32,
  flags: u16 }`; one table for user mappings, with a per-CPU free list and a
  documented hard cap.  `next = RMAP_NONE` terminates a frame's list.
- Hooks: `vmm::map_page`/`unmap_page` register/unregister USER leaves;
  fork/COW register the new mapping and drop the old one; page-cache
  invalidation/truncate calls `rmap_zap_frame(pa)` to clear PTEs.
- Page-cache v2: the frame owner tag (slot+generation) is authoritative;
  `PcEntry` keeps the file key but no longer owns a separate PA scan.  Dirty/
  writeback/LRU state is mirrored in frame flags and the LRU side list.
  `pc_find_pa` has no full-table scan; a one-slot PA hint remains only as a
  bounded fallback for an untagged/stale entry.
- Reclaim prerequisite: the LRU can find a clean frame, `rmap_zap_frame`
  unmaps every user PTE, then the page is freed/written back.  No reclaim
  claim until a truncate/reclaim probe proves the zaps.
- Gate: page-cache eviction, truncate/unmap, fork/COW, `test-largefile`,
  `test-fs`, `test-linux`, and a deliberate rmap-stress probe.

## Phase 5 concrete prerequisites

- Compound metadata: order/head/tail in `FrameMeta.flags`/side table; the
  frame DB must describe a 2 MiB compound page as one record plus subpages.
- PMD COW requires rmap entries that identify a PMD, not only a PTE; do not
  enable it before the PTE rmap is leak-free.
- Reclaim: anonymous LRU + file page-cache LRU, writeback bounded to a
  dedicated worker/slot, OOM only after reclaim fails.  zram/disk swap uses
  a bounded slot table and a block device with real flush barriers.
- THP/PMD COW, reclaim and swap each get independent gates; a frame database
  alone does not make them safe.

## Merge integration (branch `framedb-merge`, rebase base main `76f8df9b`)

The Phase 1/2a/2b work was rebased/cherry-picked onto main `76f8df9b` (the
tip when the merge started; main advanced to `1a73cda9` during final
verification with clone3/pidfd changes that do not touch these files) rather
than merged as an isolated tree:

- Boot order is unchanged: `vmm::init` (low map) -> `pmm::init` ->
  `vmm::init_high` -> `frame::init` -> `heap::init` -> `gdt`/`idt`/`linux` ->
  drivers/VFS -> `sched`.  `frame::init` is after the buddy PMM exists and
  after the high identity map, so it can allocate and zero the array.
- The buddy PMM is preserved.  `frame::init` uses `pmm::alloc_contig` and
  then `pmm::reserve` on the metadata run; no bitmap-only allocator path was
  reintroduced and `free_pages` refuses the array as `STATE_RESERVED`.
- Adaptive readahead/fault-around is preserved.  The owner/generation tag and
  slot LRU sit inside the existing PC table and batch-read/eviction paths; all
  fill (single, batch, fault-around) and put/sync/invalidate paths maintain
  the frame owner and flags.
- One integration bug was found and fixed on the branch:
  - `pc_insert_locked` could evict a second victim after the first victim's
    tombstone was not on the key's probe chain, overwriting the first PA and
    leaking it.  The first victim is now returned before the retry.
- A second validation finding was already fixed on main while this branch was
  in progress: fault-around mapped writable `MAP_SHARED` neighbours and
  marked each dirty, so `msync(one page)` left unrelated dirty pages behind.
  It was reproduced on pristine main `18f8ca5d` and is fixed by main
  `e5f67476` (serve only the faulting page for shared-writable VMAs).  The
  branch does not duplicate that change.
- No speed claim is made.  `tests/perf/framedb_ab.py` compares the same probe
  and image on a baseline and candidate kernel and withholds a conclusion when
  either side reports scenario failures.

### Verification (this worktree)

Commands are run from `/tmp/ferrum-framedb-merge` on branch `framedb-merge`.

| Check | Result |
| --- | --- |
| release build | `cd kernel && cargo build --release` RC=0; `build/kernel.bin` 11,901,528 B |
| link bound | `__kernel_start=0x1000000`, `__bss_end=0x1c7b000`, `__stack_top=0x1cfb000` (13.6 MiB, inside the 64 MiB bound) |
| BIOS smoke | 3/3 PASS (`/bin/uname`, `/bin/cow-fork`, clean shutdown); `frame: dense DB 262111 frames x 16 B = 4096 KiB @ 0x3f800000`, `frame: selftest ok`; log `build/framedb-final-smoke.log` |
| COW fork/teardown | `COW-FORK-OK`, `COW-CYCLES-OK ... leak=0`, shared-anon/memfd and lazy-fork markers all present |
| `make test-pmm` | PASS 50 checks, 9 skipped (1 GiB guest); log `build/pmm-test.log` |
| `make test-bios` | 36/36 PASS; log `build/test-bios.log` |
| `make test-ffs2-rw` | 17/17 kernel read-write/crash PASS + 53/53 snapshot M2 PASS on the rebased tree; log `build/ffs2-rw-rebased.log` |
| page-cache probe | phase 1 + phase 2 all 24 markers PASS on the rebased tree, `PC-EVICT-OK resident=8192 capacity=8192 evictions=1069`, `PC-RELOAD-OK`, `PC-STALE-OK`; logs `build/framedb-pagecache-rebased.log`, `/tmp/framedb-pc-rebased.log` |
| frame A/B (same probe/image) | 3 interleaved rounds, baseline main `18f8ca5d` vs candidate, both `fail=0`: fork/COW 321 ms -> 296 ms, teardown 269 ms -> 217 ms, exec 93 ms -> 99 ms, munmap 7 ms -> 6 ms; TCG, not a general speedup claim (see below) |

The page-cache probe was run with a focused copy of the
`tests/linux/abi_test.py` page-cache sequence (same static
`tests/linux/pagecache_probe.c`, same FFS2 volumes and markers), not the whole
Linux ABI matrix.

The frame A/B used `tests/perf/framedb_ab.py --rounds 3` on one 1 GiB TCG
guest with the same probe, image and workload on both kernels.  The medians
above are noisy (fork/COW helped, exec was slower in this sample), so they are
reported as a measurement, not as a claim that the frame database is faster
overall; a real claim needs repeated runs on the target hardware.  The baseline
was main `18f8ca5d`; main `76f8df9b` adds only the shared-writable fault-around
fix and docs, neither exercised by this probe, so the workload is unchanged.

Not run in this worktree: full `make test`, `make test-linux`,
`make test-threads`, `make test-fs`, `make test-largefile`, UEFI boot, SMP,
or a >4 GiB/14 GiB guest.  The 14 GiB/64 GiB metadata sizes in this document
are arithmetic, not boot evidence.

## Costs and traps

- Metadata memory: 0.4–1.5% of RAM at 16/32/64 B entries; reserve at boot.
- Random PFN lookups miss cache; pack hot fields, keep cold rmap/LRU separate.
- Adjacent frames share cache lines at <64 B entries; avoid atomic-refcount
  bouncing with per-CPU batching for shared pages.
- One global lock over the dense array would be worse than the old hash; use
  atomics/per-bucket/per-CPU locking.
- Replace refcounts first, prove leak-free fork/COW/teardown, then add rmap.
- A frame database does not move ring-3 tasks off CPU 0, remove
  MOUNT_LOCK/NET_LOCK stalls, shrink FFS2 commits, enlarge the 32 MiB page
  cache, replace polling, or make ELF loading lazy.
