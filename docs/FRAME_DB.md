# Frame database and physical-memory ownership

Status: **Phase 1 implementation**. The old `pageref.rs` sparse hash is being
replaced by a dense per-PFN metadata array. Phases 2–5 are specified here and
land in order; none is claimed before its gate passes.

## Why

The sparse COW hash (`128 Ki` slots, 1 MiB `.bss`, one global `IrqSpinLock`)
is a scalability cap: every COW/fork/teardown page takes the global lock and
at most 65,536 shared private pages are representable. Ownership is split
between that hash, PTE bits, page-cache refs and memfd state. `pc_find_pa`
falls back to a 16 Ki-slot scan on a hint miss.

A frame database gives one record per physical frame, direct PFN indexing,
atomic refcounts and a place for owner/page-cache/LRU/rmap state. The large
wins are indirect (reclaim, swap, THP, a page cache that can use most RAM);
the direct VM gains are expected to be roughly 1.05–1.3×, not 2×.

## Phase 1 — dense refcounts

- `kernel/src/frame.rs`: one 16-byte `FrameMeta` per managed frame
  (`refs`, `flags`, `owner`, `aux`, all atomic).
- The array is allocated from PMM after `pmm::init`/`vmm::init_high` and
  **zeroed at boot**; it is not in `.bss` or the 64 MiB kernel bound.
- At 14 GiB the metadata is ~56 MiB; at the 64 GiB ceiling it is exactly
  256 MiB (65,536 pages), which fits the PMM contiguous cap.
- `refs == 0/1` preserves the old implicit-one mapping convention;
  `refs >= 2` is tracked. `ref_add`/`ref_drop` use CAS loops; no global lock.
- `pageref.rs` becomes a compatibility wrapper, so fork/COW/teardown call
  sites are unchanged.
- A boot self-test checks add/refs/drop/1/free.
- Gate: `make`, `make test`, `make test-linux`, `make test-threads`,
  `make test-fs`, `make test-largefile`, `make verify`; A/B fork/COW/exec/
  munmap/teardown. No speed claim without the same workload on the old hash.

## Phase 2 — owner, flags, cache index, LRU

- Use `owner` for `(page-cache slot, generation)` and `flags` for
  CACHE/COW/SHARED/DIRTY/WRITEBACK/RMAP.
- Page-cache `put`/`hold`/`mark_dirty`/lookup become O(1) by PFN; remove the
  `pc_find_pa` 16 Ki scan. A stale owner tag is validated by generation.
- LRU prev/next and rmap links live in side tables indexed from `aux`; hot
  fields stay in the first cache line. Avoid false sharing on adjacent
  frames with per-CPU batching for heavily shared pages.
- Gate: page-cache probe, `test-linux`, `test-fs`, fork/COW/truncate tests.

## Phase 3 — buddy allocator and per-CPU pages

- Replace the rotating bitmap scan with an order-based buddy allocator and
  per-CPU free caches; retain `alloc_page`, `alloc_pages`, `alloc_contig`,
  `alloc_contig_aligned`, `alloc_page_below/above`, `free_page(s)`,
  reservations, `stats`, `bitmap_phys` during migration.
- Frame metadata is initialized by the allocator; contiguous metadata is
  reserved at boot. Keep the 4..16 MiB Linux window, kernel window and PMM
  reservations exact.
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
  `pc_find_pa` has no full-table fallback; the PA hint is only a debug aid.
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
