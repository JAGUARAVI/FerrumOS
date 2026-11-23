# Linux anonymous demand paging and COW fork

Status: M1 implementation in the live kernel.  It replaces the previous
eager anonymous `mmap` and deep-copy `fork` for Linux tasks.  It is a real
page-fault path, not a userspace shim, and it is exercised by
`tests/linux/demand_mmap.c` and `tests/linux/cow_fork.c` as part of
`make test-linux`.

This document states what is implemented, how it is tested, and what is still
missing.  It does not claim Firefox parity, swap, dirty-page writeback, page
reclaim or a reverse mapping.  File-backed demand paging and the bounded VFS
page cache are documented separately in `docs/PAGE_CACHE.md`.

## 1. Address-space metadata: per-process VMA vectors

`kernel/src/linux.rs` keeps one heap-backed, address-sorted `Vma` vector per
Linux address space (one per PML4; `CLONE_VM` threads share it).  The old
design was a single machine-wide `[Vma; 4096]`; a Firefox content process with
~4000 mappings exhausted it before a following shared-`libxul` fork could
clone the table.  Each address space now grows its own vector on demand:

| field | meaning |
| --- | --- |
| `pml4` | owning address space (PML4 physical address); threads share it |
| `start`, `end` | page-aligned user address range |
| `readable`, `writable`, `exec` | current `mprotect` permissions |
| `kind` | `VMA_ANON`, `VMA_FILE`, `VMA_ANON_SHARED`, `VMA_MEMFD` |
| `file_off`, `size`, `node` | backing file/memfd metadata for fault re-reads |

Limits and properties:

* The per-process limit is `VMA_MAX_PER_SPACE = 65530` (the scale of Linux's
  default `vm.max_map_count`), not 4096 entries machine-wide.  Allocation is
  fallible (`try_reserve`), so heap exhaustion or the cap makes `mmap`/`fork`
  fail with ENOMEM instead of corrupting or aborting the kernel.
* Each vector is sorted by `start` and kept non-overlapping, so a fault lookup
  is a binary search within that process, not a scan of every process.
* `vma_clone` allocates and copies the child's vector metadata during fork
  (its data pages still use the COW/REF page-ref path); a failure destroys the
  half-built child address space.
* `vma_set_prot` splits and rewrites the vector on `mprotect`; `vma_add`
  removes/replaces overlapping ranges for `MAP_FIXED`; `vma_remove_range`
  splits an enclosing VMA for a partial `munmap`.
* `vma_clear` drops the vector when the last address-space reference destroys
  the PML4, so process/fork churn cannot leak VMA metadata.  A short
  `IrqSpinLock` protects the table; `/proc` snapshots it before formatting so
  a large maps file does not keep interrupts disabled.

The metadata now tracks:

* private anonymous mmap reservations;
* private VFS-file mappings (previously tracked for fault re-reads);
* private memfd mappings (new: previously their pages had no VMA, so a COW
  child write would have found no permission metadata);
* `MAP_SHARED|MAP_ANONYMOUS` mappings (eager pages with a refcounted shared
  kind);
* loaded ELF segments, the initial stack and the grown `brk`.  These are
  eager, but a VMA is required so a forked child's COW write fault knows the
  range is writable and `/proc/self/maps` can report it.

## 2. Anonymous demand paging

`mmap(MAP_PRIVATE|MAP_ANONYMOUS)` (with or without `PROT_NONE`) now:

1. rounds the length and picks the high-arena base as before;
2. adds a `VMA_ANON` record;
3. maps **no** pages and allocates **no** page tables.

`MAP_POPULATE`, `MAP_SHARED|MAP_ANONYMOUS`, the initial stack, `brk` and the
in-tree ELF loader's copied segments stay eager.  This is deliberate: the
loader and glibc's brk path remain unchanged, while the large anonymous
allocations used by malloc/JIT/thread stacks are lazy.  Mounted-file mappings
of every size are lazy and fault directly from the VFS page cache
(`docs/PAGE_CACHE.md`); they are not part of this anonymous path.

`handle_user_page_fault`:

* rejects a fault from a non-Linux task or without U/S;
* finds the VMA for the faulting page;
* checks write permission against the VMA and NX/execute permission against
  the VMA;
* for a **present** PTE with write=1, enters the COW path (below);
* for an absent PTE, mounts the VFS page-cache page for a mounted-file VMA
  (COW bits for private writable mappings), or allocates a zeroed page for
  anonymous memory/memfd, maps it with the VMA permissions, and invalidates
  the page;
* rejects a `PROT_NONE` reservation instead of silently backing it.

`mincore` reports untouched reservations non-resident.  `madvise(MADV_DONTNEED)`
on a private VMA unmaps the pages (returning COW/REF references) so the next
touch is zero for anonymous memory or re-reads the file/memfd.

### Fault-era limits

* The per-mapping anonymous limit is 16 GiB (64 GiB for `PROT_NONE`), versus
  the old 256 MiB eager cap.
* Pages are always 4 KiB.  User huge-page leaves are not created.
* There is no swap and no anonymous reclaim: a touched anonymous page
  remains resident until `munmap`, `madvise`, or address-space teardown.
* Mounted-file mappings (private and shared) are demand-paged through the
  bounded VFS page cache; memfd mappings keep their eager object pages.
  Small mounted-file mappings are no longer populated eagerly.
* The file page cache is capped at 32 MiB and only evicts clean,
  unreferenced pages.  See `docs/PAGE_CACHE.md` for its refcounts,
  invalidation hooks and coherency limits.

## 3. COW fork

Private user PTEs are never deep-copied by `fork` any more.  `share_leaf`
walks the parent's present 4 KiB user leaves:

* `SHARED` (memfd/file MAP_SHARED/DRM object page): map the same page in the
  child with the same flags.  No COW, no page-ref entry, no free at teardown.
* `REF` (MAP_SHARED anonymous): map the same writable page, add one page-ref
  reference.  Writes remain visible in both directions, as required for a
  shared mapping.
* `COW`: map the same read-only page and add one reference.
* unique private page: insert two references, map the child read-only with
  `COW`, then clear `WRITE` and set `COW` on the parent PTE.  The parent PTE
  is modified only after the child mapping succeeds, so a mid-fork failure
  leaves the parent coherent.
* 2 MiB user huge leaves (not currently produced by the Linux loader) fall
  back to the old deep copy rather than sharing writable memory.

Software PTE bits (`kernel/src/vmm.rs`):

```
SHARED (1<<9)   page belongs to a shared object, never COW/free
COW    (1<<10)  private page shared COW; write faults copy
REF    (1<<11)  private shared-anonymous page; writable, refcounted
```

The page-ref table (`kernel/src/pageref.rs`) is a 1 MiB, 128 Ki-entry
open-addressed hash in `.bss`.  An absent entry means one reference.  `fork`
inserts 2 or increments, teardown decrements and frees only on the last
reference.  Running out of entries fails the fork with ENOMEM; it never loses
a reference silently.

On a write fault to a `COW` PTE, `break_cow_page`:

* if the page has one reference, removes any table entry and simply sets
  `WRITE`, clearing `COW` (no copy);
* otherwise allocates one page, copies 4096 bytes, drops the old page's
  reference, installs the copy writable, and clears `COW`.

Teardown (`destroy_low_address_space`, `munmap`, `mmap` fixed replacement,
`madvise`, `mremap` shrink/move tail) uses `release_user_page`: SHARED pages
are never freed, COW/REF pages drop a reference, and ordinary private pages
are freed immediately.

`fork` from a multithreaded process is safe in the existing single-BSP model:
all threads share the PML4/PCID, the source PTE is made read-only and
invalidated on the one CPU, and the child gets a fresh PML4/PCID.  `exec`
destroys the old address space and releases every COW reference.

### Page-table and PCID rules

* `fork` does not copy leaves into new physical pages; it maps the same
  physical page in the child's fresh page tables and refcounts it.
* The kernel identity map, kernel stacks and MMIO supervisor entries are
  never touched or marked USER; COW is applied only to present user leaves
  below the canonical user limit.
* `vmm::map_page`/`unmap_page` invalidate the current context, and the parent
  PTE conversion calls `vmm::flush_page` for each page.  The source address
  space is the one installed in CR3 during `fork`.
* No kernel page is ever COW or freed by this path.

## 4. `munmap`, `mprotect`, `mremap`, `madvise`, `brk`

* `munmap` unmaps pages with ownership-aware release and removes/splits the
  VMA range.  Double munmap remains a no-op for an already-unmapped range.
* `mprotect` updates the VMA permissions and present PTE `WRITE`/`NX` bits.
  It does **not** allocate absent pages.  A COW PTE stays read-only when the
  VMA becomes writable; the first write performs the copy.
* `mremap`:
  * shrink-in-place releases pages and trims the VMA;
  * grow-in-place extends the VMA and leaves the new tail absent (zero for
    anonymous, file-backed for `VMA_FILE`/`VMA_MEMFD`);
  * moves present PTEs to the destination without copying data pages or
    changing COW/REF counts; only the VMA moves;
  * destination pages replaced by `MREMAP_FIXED` are released with the same
    ownership rules;
  * `SHARED` pages and huge leaves are rejected rather than silently split.
* `madvise(MADV_DONTNEED)` unmap+releases private pages, zeroes shared
  anonymous pages in place, and re-reads file-backed private pages on the
  next fault.
* `brk` remains eager.  Growth now records a writable anonymous VMA (needed
  for child COW faults); shrink unmaps and releases the released range.

`/proc/self/maps` is generated from the same VMA table (plus the exact
`[stack]` line glibc's `pthread_getattr_np` requires) and reports permissions,
file/memfd offsets and `[anon]`/`[anon-shared]`/`[memfd]` labels.  It is not a
reverse-map or page-cache report.

## 5. Proof points

`make test-linux` builds and runs:

* `tests/linux/demand_mmap.c`:
  * PMM free bytes immediately after a 16 MiB anonymous mmap show no
    allocation (within 256 KiB);
  * `mincore` reports untouched pages non-resident;
  * all touched pages read zero and then become writable; PMM free bytes
    drop by the touched size;
  * `mprotect` R/RW/PROT_NONE, `mremap` grow/shrink and `MADV_DONTNEED`
    preserve/zero the right pages;
  * `/proc/self/maps` contains the live private VMA.
* `tests/linux/cow_fork.c`:
  * child writes are isolated from the parent; PMM free bytes drop by one
    child copy of the 8 MiB region while the parent waits;
  * after child exit the free count returns (no page/reference leak);
  * a parent write after the child exits does not allocate a copy (last COW
    reference is reused);
  * MEMFD `MAP_SHARED` and `MAP_SHARED|MAP_ANONYMOUS` stay coherent between
    parent and child (never COW'd);
  * forking a process with a 16 MiB reservation of which only one page was
    touched allocates no data pages in the child (PMM drop stays under
    1 MiB), proving `fork` clones the VMA, not the untouched reservation;
  * 24 fork/exit cycles over a touched 2 MiB region leak neither pages nor
    page-ref entries.
* `tests/linux/vma_fork.c`:
  * creates 6000 one-page and 600 two-page `MAP_FIXED` mappings, then
    `mprotect`-splits every region, for exactly 7200 live VMAs — well past
    the retired 4096-entry machine-wide table;
  * `/proc/self/maps` confirms the count, a fork child inherits the same VMA
    count, reads the parent's 7200 pages, COW-writes and reads them back,
    and the parent data is unchanged;
  * `munmap` of every range returns `/proc/self/maps` to the exact pre-map
    line count (split VMAs are removed, not orphaned);
  * 13 fork/exit cycles under the 7200-VMA load keep the parent VMA count
    fixed and PMM free bytes within 2 MiB of the previous cycle.  Each child
    would leak ~400 KiB of VMA vector and ~28 MiB of PTE pages if teardown
    were missing, so the loop is a lifetime test, not just a larger constant.
* The existing `mm_probe.c`, `high_mmap.c`, glibc static/dynamic/PIE and
  pthread tests remain in the same gate.

Concrete serial evidence from the recorded run is in section 7.

## 6. Known gaps (honest)

* **No swap and no page reclaim.**  Touched anonymous pages stay resident.
* **No dirty-page writeback daemon or dirty eviction.**  Mounted-file pages
  are demand-paged and clean pages are reclaimable, but dirty `MAP_SHARED`
  pages are written only by explicit `msync`/`munmap`; see
  `docs/PAGE_CACHE.md`.
* **No shared anonymous pager.**  `MAP_SHARED|MAP_ANONYMOUS` is eager and
  refcounted; there is no shmem object, so it cannot grow lazily or survive
  across address-space teardown other than by the live mappings.
* **No reverse mapping (`rmap`).**  Reclaim/swap would need one.
* **Bounded metadata:** each address space is capped at 65530 VMAs (the
  Linux `vm.max_map_count` scale) and the page-ref table at 128 Ki slots
  (roughly 65 Ki shared pages at the target load).  A huge fork of many
  hundred MiB of touched private pages can hit page-ref capacity and fail
  ENOMEM rather than corrupt; the VMA vector itself is heap-backed per
  process and falls back to ENOMEM if the kernel heap is exhausted.
* **No VMA merging.**  Lookup is a per-process binary search, but adjacent
  ranges with identical attributes are not coalesced, so repeated
  `mprotect` splits grow the vector.  An interval tree/merge pass is future
  work.
* **PROT_NONE is enforced only on absent pages.**  Present pages have no
  read-disable bit in x86-64 PTEs, and the implementation does not park them
  behind a not-present PTE plus a side table.  A present PROT_NONE page can
  still be read (writes and fetches are blocked in the fault path).
* **Only 4 KiB COW.**  2 MiB user leaves would be deep-copied, not COW'd.
* **`mremap(MREMAP_DONTUNMAP)`, THP, userfaultfd, `madvise(MADV_REMOVE)`** are
  not implemented.
* **No demand paging for native tasks.**  This path is gated on
  `Task.abi == ABI_LINUX`; the native ABI stays eager.
* **PCID path not exercised by TCG.**  The tests boot with `PCID=off`, so the
  recorded run used CR3/TLB invalidation without PCID.  The COW code also
  calls `invlpg` and the existing PCID assign/release path for hardware that
  exposes PCID+INVPCID, but that combination still needs a real-hardware run.
* **No Firefox/libxul proof.**  Anonymous demand and COW remove two memory
  blockers, but signals, epoll/eventfd/timerfd coverage, shared memory and the
  remaining loader/runtime work in `compat/docs/FIREFOX_FEASIBILITY.md` are
  still required.  There is no staged Firefox image in this worktree
  (`build/firefox-bios.img` is absent; the harness exits 2 asking for
  `compat/firefox/fetch.sh` + `stage-libs.py` + `make_image.py`), and the last
  recorded headless blocker is the content-process AF_UNIX/Chrome IPC
  (`docs/FIREFOX.md`).  Do not read this document as Firefox parity.

## 7. Recorded evidence

From the final `make test-linux` run on this branch (TCG, 1 GiB guest;
`build/linux-abi.log` holds the full transcript):

```
DEMAND-LAZY-OK drop=0
DEMAND-MINCORE-OK
DEMAND-ZERO-OK used=16818176
DEMAND-PROT-OK
DEMAND-MREMAP-OK
DEMAND-MADV-OK
DEMAND-MAPS-OK
DEMAND-FREE before=986304512 after=986259456
DEMAND-MMAP-OK
COW-WRITE-OK during=969605120 used=8568832
COW-EXIT-FREE-OK before=978173952 after=978173952
COW-MEMFD-SHARED-OK
COW-ANON-SHARED-OK
COW-LAZY-FORK-OK drop=184320
COW-CYCLES-OK before=976060416 after=976060416 leak=0
COW-FORK-OK
```

Interpretation:

* `DEMAND-LAZY-OK drop=0`: a 16 MiB anonymous `mmap` consumed no PMM
  bytes at all.
* `DEMAND-ZERO-OK used=16818176`: touching all 16 MiB (4096 pages) used
  16,818,176 bytes, i.e. exactly 16 MiB of data plus 40 KiB of page tables.
* `COW-WRITE-OK ... used=8568832`: the child's writes to the 8 MiB region
  allocated 8,568,832 bytes (data plus its stack/table pages) while the
  parent still owned its original pages.
* `COW-LAZY-FORK-OK drop=184320`: forking a process with a 16 MiB
  reservation of which one page was touched cost 184,320 bytes (page tables,
  kernel stack and COW metadata), not 16 MiB; the untouched reservation did
  not materialize.
* `COW-EXIT-FREE-OK before=978173952 after=978173952` and
  `COW-CYCLES-OK ... leak=0`: child teardown returned every page and
  `pageref` entry; 24 fork/exit cycles changed the free count by zero bytes.
  This also caught and fixed a pre-existing per-Linux-task leak of the
  per-address-space kernel-image page tables (3 pages per task at this
  kernel layout).

The ABI gate also prints these PASS lines:

```
PASS high anonymous mmap above 4 GiB
PASS anonymous demand paging: lazy mmap, zero faults, mincore, mprotect/mremap/madvise, /proc maps
PASS COW fork: PMM-proven lazy copies, memfd/shared-anon isolation, leak-free cycles
RESULT: PASS
```

Other gates run on the same tree: `make test-threads` (7/7 pthread
clone/TLS/futex/condvar PASS), `make test-ptyjob` (8/8 job-control PASS),
`make test-fs` (all FS suites PASS), `make test` (BIOS and UEFI each
12/12), and `make verify` (20/20 checks on each image).  The exact commands
and logs are in the commit report; no gate was weakened.
