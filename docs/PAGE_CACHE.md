# Bounded file-backed page cache and demand-paged file mappings

Status: M1 implementation in the live kernel, with the RAM-derived capacity on
branch `pagecache-sizing`.  This is a real VFS/page-fault implementation, not
a userspace shim.  QEMU TCG executes FerrumOS itself; no Linux kernel or VM is
involved.

This document states exactly what is implemented, the capacity and coherency
rules, the PMM evidence, and what remains missing.  It does not claim Firefox,
Zen, libxul loading, swap, writeback, physical-hardware validation or a
general-purpose reclaim subsystem.

> **Read path forward:** the current 3-page, one-shot readahead and the absence
> of mmap fault-around are analyzed in `docs/PREFETCHING.md`, together with the
> adaptive Linux-style readahead design and the FFS2/block batching it needs.

## 1. Why this exists

The previous Linux layer demand-paged anonymous memory and COW-forked it
(`docs/DEMAND_PAGING.md`).  Large private file mappings (>= 1 MiB) were
already lazy, but each fault allocated a **private anonymous copy**; small
private mappings and all shared file mappings were populated eagerly.
`MAP_SHARED` also used the tiny `memfd::file_page` shared-table (4096 pages,
keyed by VFS node index, never invalidated).  So two mappings of one page did
not share unless they used that table, the page was copied per process, and
there was no readahead, invalidation or bounded reclaim.  Loading a large
toolkit or `libxul.so`-sized library that way would copy pages per process or
grow unbounded metadata.

The M1 design adds:

* one bounded global page cache for mounted filesystems;
* cache-backed `read(2)`/`pread(2)` with small sequential readahead;
* demand paging for **all** mounted-file mappings (`MAP_PRIVATE` and
  `MAP_SHARED`), with private COW and shared writable pages;
* mount-generation keys and explicit invalidation on truncate, unlink,
  rename, write and unmount;
* a `/proc/pagecache` counter file and a static glibc probe that measures PMM
  usage and cache behaviour.

## 2. Key and metadata

A cache entry is keyed by:

```
(mount_id, mount_generation, filesystem file_id, file page index)
```

* `mount::create`/`add_synthetic` assigns a monotonically increasing
  `generation` for each use of a mount-table slot.  A slot reused after
  `umount` gets a different generation, so it cannot serve another
  filesystem's pages.
* `file_id` is the filesystem's inode/object identity (the same value the VFS
  node cache uses).  Renaming a file does not change its content, but rename
  is treated conservatively and invalidates both paths anyway.
* The page index is always 4 KiB.  There are no huge cache pages.

Metadata is a fixed open-addressed hash table sized for the maximum cache
bound.  Eviction walks the intrusive LRU list backwards from the tail and
takes the first clean entry with `refs == 0`; this is an M1 LRU, not a global
reclaim policy.

| item | value |
| --- | --- |
| hash slots | 65536 (`PC_SLOTS`, 50% load at the ceiling) |
| data capacity | **runtime**: `clamp(usable_ram_pages / 8, 8192, 32768)` |
| capacity floor | 8192 pages = 32 MiB (the old fixed size) |
| capacity ceiling | 32768 pages = 128 MiB |
| entry | 40 bytes: key, PA, refs, tick, state/flags |
| table size | 2.5 MiB `.bss`, plus 896 KiB of PA-hint/LRU/owner side arrays |
| allocation | data pages come from the PMM only when a page is filled |
| eviction | O(1) LRU tail over clean, unreferenced entries |

The capacity is a bound, not a reservation: a guest with 1 GiB of usable RAM
selects about 127 MiB, a 2 GiB guest selects the 128 MiB ceiling, and a guest
whose RAM/8 is below 32 MiB keeps the floor.  The ceiling is deliberate: it is
1/8 of a 1 GiB guest and 1/16 of a 2 GiB guest, leaves most RAM for user
address spaces (there is no swap or reclaim-to-disk), and still fits the
16-bit slot id packed into the dense frame owner tag.  The hash table is sized
for the ceiling once, so resizing at boot cannot fail and no heap allocation
happens in the page-cache path.

On the current build the page-cache metadata is 2.9 MiB of `.bss` (2.5 MiB
entry table + 128 KiB owner generations + 256 KiB PA hints) plus 512 KiB of
initialized `.data` for the two u32 LRU link arrays.  The loaded `kernel.bin`
grows by about 0.45 MiB; `__stack_top` moves from `0x01d11000` to
`0x01fb1000` (29.1 -> 31.7 MiB), still 48.3 MiB below the linker's 80 MiB
image+stack bound.

There is no heap growth proportional to file size and no per-file object.
Entries above the runtime capacity are evicted; if every entry is mapped or
dirty, a fill fails and `read(2)` falls back to a direct filesystem read
(mapping faults report ENOMEM).  The kernel binary and boot stack remain far
below the 64 MiB link bound (`__stack_top` is printed by the build gate).

## 3. Ownership, reference counts and PTE bits

A cached page has one PMM allocation owned by the cache.  `refs` counts live
user mappings plus transient copy pins; the cache never evicts or frees an
entry with `refs != 0`.

New software PTE bit (`kernel/src/vmm.rs`):

```
CACHE (1<<52)  page is owned by the VFS page cache
```

Bit 52 is in the x86-64 software-available range (52..58).  Bits 12..51 are
physical address bits; setting one of those would silently change the frame
number, so the implementation deliberately does not reuse the 9..11 range for
CACHE.

`COW` and `SHARED` keep their existing meanings.  The combinations used are:

| mapping | PTE flags | write fault |
| --- | --- | --- |
| private file, read-only VMA | `CACHE` | SIGSEGV |
| private file, writable VMA | `CACHE|COW`, read-only | copy to a private page, clear `CACHE/COW` |
| `MAP_SHARED` read-only | `CACHE|SHARED` | SIGSEGV |
| `MAP_SHARED` writable | `CACHE|SHARED|WRITE` | no fault; cache entry marked dirty |

`release_user_page` checks `CACHE` before `SHARED` and calls
`vfs::pagecache_put`, which drops one mapping reference.  A page invalidated
while mapped is marked `REMOVED` and is freed by the last `put`; this prevents
stale pages or use-after-free during truncate/unlink/unmount.

`fork` handles a `CACHE` leaf before the normal SHARED/COW cases: it calls
`pagecache_hold` (one new mapping reference) and maps the same physical page
with the same flags.  A private COW leaf remains COW; a shared writable page
remains shared.  Child teardown drops its references exactly once.

`mremap` moves present `CACHE` PTEs with their flags and does not change the
cache reference count; it still rejects present `SHARED` leaves, so shared
file mappings cannot be moved by `mremap` (same limitation as before).

## 4. Read path and readahead

`vfs::read_at_result` now routes mounted regular files through
`read_at_cached`:

* full pages are copied from the cache into the caller's buffer;
* a miss fills the page from `mount::read_at` without holding the cache lock,
  rechecks the mount generation, and inserts it;
* a page-aligned read of at least one page prefetches at most **3 following
  pages** (12 KiB).  Readahead pages are inserted unreferenced and can be
  evicted immediately under pressure.
* reads stop at the current file size; bytes in a cached page beyond EOF are
  zero-padded, and a page entirely beyond EOF is a zero page.

`mmap` faults avoid the old copy: the fault installs the cache page itself in
the user page table.  `read(2)` still copies from the cache page into the
caller's kernel bounce buffer and then to user space (two copies), which is
the next place to optimize with a page-cache-to-user copy API.

memfs/initrd nodes are **not** cached: their data already lives in RAM and a
second copy would only double memory.  Their existing direct-pointer read
path is unchanged.

## 5. File-backed `mmap`

All mounted-file mappings are reservations tracked as `VMA_FILE` with a
`shared` bit.  `mmap` allocates no data page; page tables appear on the first
touch.

* `MAP_PRIVATE` (read-only or writable) faults the cache page read-only.
  A writable VMA also sets `COW`, so the first write copies and the cache page
  stays clean and shareable.
* `MAP_SHARED` read-only faults the same `CACHE|SHARED` page.  Two mappings of
  the same file page therefore share one physical page.
* `MAP_SHARED` writable maps that page writable and marks the entry dirty.
  Writes are immediately visible to every mapping of the same page.  `msync`
  and `munmap` write dirty pages back through the mount's native partial-write
  path; FAT32 uses a bounded (8 MiB) whole-file read-modify-replace
  fallback.  `msync` reports an I/O error, `munmap`/teardown cannot (Linux
  `munmap` cannot fail), so the latter only increments `write_errors`.
* `mprotect` never makes a private cache page writable in place: it sets
  `COW` and keeps the PTE read-only.  On a shared cache page it sets `WRITE`
  and marks the page dirty.
* `madvise(MADV_DONTNEED)` drops private file PTEs and decrements the cache
  mapping references; the next fault re-reads the file.  It remains a no-op
  for `SHARED` mappings.
* `mincore` uses the existing PTE walk, so it reports cache-backed pages
  exactly like anonymous resident pages.
* A mapping larger than the file is allowed; pages at/after EOF read as zero.
  This is a documented FerrumOS choice, not Linux SIGBUS parity.

### Executables and libraries

The Linux ELF loader still stays eager: `read_vfs_file` caps an executable at
8 MiB, reads it into a heap `Vec`, validates ELF headers/segments, then copies
each `PT_LOAD` into freshly allocated pages.  That path is now **cached** (a
second exec of the same file hits the page cache instead of disk), but it is
not a demand-mapped `PT_LOAD` yet.  Demand mapping the loader is a separate
milestone because relocations, `AT_PHDR`, BSS and `mprotect` permission
splitting need to agree with the file-backed VMA from the first instruction.
The mmap path itself is proven for a **64 MiB** file.

## 6. Invalidation and coherency limits

Implemented hooks:

| event | action |
| --- | --- |
| `ftruncate`/`truncate` shrink | invalidate pages at/after new EOF; zero tail of the EOF page |
| `unlink` | invalidate all pages of the inode |
| `rename` | invalidate source and replaced destination |
| `write`/`pwrite` (whole or partial) | invalidate the node's cached pages |
| `munmap`/`MAP_FIXED` replacement | write back dirty shared pages in the range |
| `msync` | write back dirty shared pages in the range |
| `umount` | drop every page of `(mount_id, generation)` |
| address-space teardown | drop one mapping reference per PTE |

Coherency limits (honest):

* **No reverse mapping.**  `truncate`/`unlink`/`write(2)` can invalidate the
  cache, but a PTE that is already present in another address space keeps its
  old bytes until unmapped or `madvise`d.  The next *new* fault reads the new
  content.  There is no `rmap` walk to zap all mappings.
* A private write COWs correctly; a `MAP_SHARED` `write(2)` to the same file
  while it is mapped does not update the live mapping (the cache entry is
  marked removed and re-faults see the new content).
* Dirty shared pages are dropped by `umount`; callers must `msync` for
  durability.  There is no writeback daemon, no dirty-page throttling and no
  journal interaction beyond the filesystem's own commit path.
* Dirty pages are never evicted: eviction only considers clean,
  unreferenced entries.  All dirty entries are normally mapped shared pages,
  so this is bounded by the mapping working set; a future writeback thread is
  required for dirty-page reclaim.
* The shared-write/`msync` probe runs on FFS2 only (one 4 KiB page, two
  views) and covers the native partial-write path.  The FAT32 whole-file
  read-modify-replace fallback is implemented but not exercised by the gate;
  large dirty shared ranges and writeback failure injection are not tested.
* No `rmap`, swap, `userfaultfd`, THP/huge cache pages, `MADV_REMOVE`,
  per-mount/cgroup cache limits, page-cache readahead tuning, or
  `posix_fadvise` are implemented.
* The probe is QEMU/TCG evidence only.  It says nothing about real-hardware
  DMA/cache coherency, and Firefox/Zen/libxul still do not run.

## 7. Counters

`/proc/pagecache` prints one line:

```
capacity_pages=N resident_pages=N dirty_pages=N mapped_refs=N
removed_pages=N hits=N misses=N readahead=N evictions=N
invalidations=N writebacks=N write_errors=N
```

`capacity_pages` is the live RAM-derived bound (8192..32768), not a compile
constant.  `resident_pages` includes removed-but-still-mapped entries;
`mapped_refs` is the sum of live PTE/pin references.  The file is generated on
`open(2)` from `vfs::pagecache_stats()` (it is a snapshot, not a live procfs
sequence file).  Boot also prints one `pagecache: capacity ...` line with the
usable-RAM figure and the slot count.

## 8. Proof points

`make test-linux` builds `tests/linux/pagecache_probe.c` as a static glibc
binary, puts it at `/disk/bin/pagecache-probe`, creates a dedicated 128 MiB
FFS2 volume on `ata0s`, and runs two phases.

Phase 1 (`/mnt/pc`, writable FFS2, 512 MiB image):

1. reads `/proc/pagecache` and validates the runtime capacity against
   `sysinfo.totalram`: 32 MiB floor <= capacity <= 128 MiB ceiling, and when
   the RAM-derived branch (not the clamps) is in use the capacity is within
   8 MiB of `totalram/8` (`PC-CAPACITY-OK`);
2. creates a 64 MiB file and maps it `PROT_READ|MAP_PRIVATE`; PMM free bytes
   after `mmap` and after touching four selected pages stay within 512 KiB of
   baseline (`PC-LAZY-OK`);
3. `mincore` reports only the touched pages (`PC-MINCORE-OK`);
4. a second 8-page private read-only mapping reuses the cache pages: PMM drop
   is page-table-sized and the hit counter advances (`PC-SHARE-OK`);
5. two private COW pages are written; each consumes exactly a private page,
   while the read-only mappings still see the original bytes (`PC-COW-OK`);
6. `MADV_DONTNEED` makes the range non-resident and the next read re-fills it
   (`PC-DONTNEED-OK`);
7. a mapping extending 8 MiB past EOF reads zeros while the last in-file
   page still has its data (`PC-EOF-OK`);
8. eight fork/COW cycles over 64 touched cache pages return all PMM bytes and
   do not corrupt the parent (`PC-FORK-OK`);
9. truncating an 8 MiB file to 4 MiB drops the two cached pages at/after the
   new EOF, keeps the prefix, and zero-fills the new tail (`PC-TRUNC-OK`);
10. two `MAP_SHARED` writable mappings agree, and `msync` clears dirty pages
    and increments the writeback counter (`PC-SHARED-WRITE-OK`);
11. a sequential read of `capacity + 16 MiB` unique sparse pages pushes the
    runtime cache to its bound, evicts clean pages, never exceeds capacity,
    and a later `pread` of page 0 (the oldest page of that scan) misses and
    returns the on-disk signature (`PC-EVICT-OK`, `PC-RELOAD-OK`,
    `PC-RELOAD` of the msync'd page still sees the written bytes).

The harness then `umount`s and re-`mount`s the same FFS2 volume.  Phase 2
recreates the same paths with new content and verifies that no old page is
served (`PC-STALE-OK`, `PC-PHASE2-OK`).  The mount-generation key and the
unmount invalidation are both exercised; either alone would prevent the stale
content in this scenario, which is why the key is documented as defense in
depth rather than claimed as the only mechanism.

Exact PASS lines and PMM numbers from the recorded run are in section 9.

The existing gates remain in the same `make test-linux` run:
`tests/linux/mm_probe.c` (file-backed `madvise`/`mremap`), `high_mmap.c`
(2 MiB libc above 4 GiB), `demand_mmap.c`, `cow_fork.c`, the static/dynamic/
PIE glibc binaries and the IPC suite.

### Repeated-read benchmark

`make test-pagecache-bench` runs `tests/linux/pagecache_bench.py`, which boots
the same static probe in `bench` mode with the current kernel:

```
linux /disk/bin/pagecache-probe bench /disk 96 3
```

The probe creates a 96 MiB real file (12 x 8 MiB writes), verifies every
64 KiB read, and times three sequential passes.  Pass 1 is cold because writes
invalidate the file's cached pages.  On a 1 GiB guest the runtime bound is
about 127 MiB, so the whole file is retained and pass 2/3 are hits; on the
baseline kernel (fixed 8192 pages) the cyclic scan thrashes and pass 2/3
re-read it.

It then drops the file's clean pages with `POSIX_FADV_DONTNEED`, sets
`POSIX_FADV_RANDOM` (so adaptive readahead cannot hide fills), and runs 16384
random 4 KiB reads per pass over the same file.  Those reads touch about
64 MiB of unique pages: the baseline 32 MiB cache cannot hold them and must
fetch roughly half from disk, while the runtime bound holds all of them.  This
is the latency-sensitive half of the benchmark; the sequential half reports
disk fills (readahead insertions), because demand misses are hidden by
readahead there.  The script can be pointed at a baseline build:

```
python3 tests/linux/pagecache_bench.py \
    --kernel /tmp/ferrum-pagecache-base/build/kernel.bin \
    --fs /tmp/ferrum-pagecache-base/build/ffs2.img \
    --expect thrash --tag baseline
```

It prints per-pass milliseconds, MiB/s, hits, misses, readahead and evictions
for both kernels; no ratio is reported unless both sides ran the same binary,
workload and guest RAM.  `--memory` selects the guest size so the same command
can show the 1 GiB / 2 GiB capacity selection.

## 9. Recorded evidence

From the `make test-linux` run on this branch (QEMU TCG, 1 GiB guest,
`build/linux-abi.log`):

```
pagecache: capacity 32751 pages = 131004 KiB (RAM 1023 MiB / 8, slots 65536)
PC-CAPACITY-OK capacity=32751 totalram_pages=262015 min=8192 max=32768
PC-LAZY-OK map_drop=0 touch_drop=36864 cache_pages=1829 capacity=32751
PC-MINCORE-OK
PC-SHARE-OK drop=12288 hits_delta=5
PC-COW-OK drop=8192
PC-DONTNEED-OK
PC-EOF-OK
PC-FORK-OK before=963231744 after=963231744 delta=0
PC-TRUNC-OK resident_before=2884 resident_after=2868
PC-SHARED-WRITE-OK writebacks=1 dirty=0
PC-EVICT-OK resident=32751 capacity=32751 evictions=6948 \
  evict_len=150925312 free_before=963219456 free_after=840753152
PC-RELOAD-OK misses_delta=4
PC-PMM start=967479296 final=974901248
PC-PHASE1-OK
PC-STALE-OK first=P resident=231
PC-PHASE2-OK
```

Interpretation:

* `PC-CAPACITY-OK capacity=32751 ... totalram_pages=262015`: the runtime bound
  is `clamp(262015 / 8, 8192, 32768) = 32751` pages, ~127.9 MiB.  The probe
  also passes on a 2 GiB guest (32768 pages, the ceiling) and would fail if
  the kernel returned the old literal 8192 while `totalram/8` was larger.
* `PC-LAZY-OK map_drop=0`: `mmap` of the 64 MiB file allocated **zero** PMM
  bytes.  `touch_drop=36864` after touching four pages (offsets 0, 4 KiB,
  32 MiB, 64 MiB-4 KiB) is 36 KiB = four 4 KiB data pages plus five page-table
  pages; `cache_pages=1829` are the `/disk` executable pages cached by earlier
  tests, not the 64 MiB file.
* `PC-SHARE-OK drop=12288 hits_delta=5`: the second private read-only mapping
  of the same two pages cost three page-table pages (the mapping's
  fault-around touches a wider cluster) and hit the cache five times.
* `PC-COW-OK drop=8192`: two private writes allocated exactly two 4 KiB
  copies, and the shared cache page still read the original bytes.
* `PC-FORK-OK ... delta=0`: eight fork/COW cycles over 64 touched cache pages
  returned every PMM byte.
* `PC-TRUNC-OK resident_before=2884 resident_after=2868`: shrinking 8 MiB to
  4 MiB dropped the cached pages at/after the new EOF.
* `PC-SHARED-WRITE-OK writebacks=1 dirty=0`: two MAP_SHARED views agreed and
  `msync` wrote one page back through FFS2, leaving no dirty page.
* `PC-EVICT-OK resident=32751 capacity=32751 evictions=6948`: a sequential
  read of 150,925,312 bytes (`capacity + 16 MiB` sparse pages) filled the
  cache to its exact runtime bound and evicted 6948 clean pages.  `free_before`
  to `free_after` falls by 122 MiB, matching the ~128 MiB cache bound; resident
  never exceeds capacity.
* `PC-RELOAD-OK misses_delta=4`: the four pages reloaded after the scan (the
  msync'd page, the 32 MiB/2 MiB signatures and page 0 of the pressure file)
  were all evicted and came back from FFS2.  `PC-PMM final` is larger than
  `start` because the pre-existing `/disk` cache pages were evicted during the
  scan; it is not an allocation leak (the fork cycles and post-`munmap` counts
  are the leak checks).
* `PC-STALE-OK first=P`: after `umount`/`mount`, phase 2 saw its new `'P'`
  page and not the phase-1 `"shared-page"` cache content.

The ABI gate prints:

```
PASS file page cache: PMM-proven 64 MiB lazy mmap, shared pages, private COW, mincore/DONTNEED, EOF, fork, truncate, bounded eviction, msync writeback
PASS page cache mount generation: unmount/remount never serves stale file pages
RESULT: PASS
```

### Repeated-read A/B (QEMU TCG, 1 GiB guest)

Both kernels are the same base commit (`e5115f4e`) and ran the same probe
binary against the same 96 MiB file in a throwaway copy of the default FFS2
image.  The baseline kernel has the old fixed 8192-page (32 MiB) cache; the
candidate has the runtime bound (32751 pages = 127.9 MiB on this guest).
Logs: `/tmp/ferrum-pagecache-bench-{baseline,candidate}.log`.

| phase | pass | baseline 32 MiB | candidate runtime |
| --- | --- | --- | --- |
| sequential 96 MiB | 1 | 1609 ms, 24575 disk fills, 16615 evictions | 1591 ms, 24575 disk fills, 0 evictions |
| sequential 96 MiB | 2 | 1603 ms, **24575 disk fills**, 24576 evictions | 1596 ms, **0 disk fills**, 0 evictions |
| sequential 96 MiB | 3 | 1601 ms, **24575 disk fills**, 24576 evictions | 1584 ms, **0 disk fills**, 0 evictions |
| random 4 KiB, 16384 reads | 1 | 15220 ms, 12482 misses | 14904 ms, 11954 misses |
| random 4 KiB, 16384 reads | 2 | 14733 ms, **10931 misses** | 11340 ms, **0 misses** |
| random 4 KiB, 16384 reads | 3 | 14506 ms, **10931 misses** | 12701 ms, **0 misses** |

Interpretation, without overclaiming:

* The sequential 96 MiB working set is 3x the old capacity.  The baseline
  re-reads all 24,575 file pages from FFS2 on every pass; the candidate reads
  them once and then serves the passes from RAM.  That is the direct answer to
  the 3.2 GiB-read Firefox observation: the read traffic, not just the
  resident count, is bounded by capacity.
* Sequential wall time is **flat** (about 1.6 s either way).  Under TCG the
  FFS2/ATA DMA stream and the page-cache-to-user copy both run near 60 MiB/s,
  and the 64 KiB read loop is syscall/lookup-bound; no latency speedup is
  claimed for that half.
* The random phase disables readahead and touches about 64 MiB of unique
  pages.  The baseline's 32 MiB cache misses 10,931 of 16,384 reads on every
  later pass; the candidate misses 0.  The last pass is 14,506 -> 12,701 ms
  (~1.14x), and the pass-2/3 average is 14.6 -> 12.0 s (~1.22x), but the
  candidate run varied by 12% between passes, so this is a modest,
  noise-bounded latency result, not a headline speedup.
* Both guests kept the cache at or below the reported bound (`resident <=
  capacity`) and the probe never observed a fill beyond it.  The cache is a
  bound, not a reservation: free PMM only falls as pages are actually filled.

The A/B was run with `QEMU_SLOTS=1` on the shared host; repeated runs on a
quiet machine may shift the millisecond figures, not the miss/fill counts.

## 10. Building and running a focused probe

```
make test-linux                 # capacity/eviction correctness probe
make test-pagecache-bench       # repeated-read timing/miss benchmark
```

The page-cache phase is inside `tests/linux/abi_test.py`; it shares the fs
image, hostfs injection and QEMU boot with the rest of the Linux ABI gate.
The full serial transcript is `build/linux-abi.log`.  The benchmark target
uses `tests/linux/pagecache_bench.py` and runs on the normal `/disk` image in
a throwaway copy; its log path is printed on success.

## 11. Gaps / next steps, in order

1. **Writeback and dirty reclaim**: a bounded writeback worker (or dirty
   eviction with a pin protocol), `msync(MS_ASYNC)` semantics and dirty-page
   throttling.  M1 only writes back synchronously on `msync`/`munmap`.
2. **Reverse mapping** so truncate/unlink/write can zap live PTEs, then
   `SIGBUS`/zero semantics matching Linux.
3. **Demand-mapped `PT_LOAD`** in the Linux ELF loader (including BSS and
   permission splitting), so a >32 MiB `libxul.so` never needs an 8 MiB heap
   buffer or an eager image copy.
4. **Per-mount/cgroup accounting and policy**, `posix_fadvise`, readahead
   tuning, and page-cache writes that update live mappings.
5. **Scan-resistant eviction**: the cache now holds a 96 MiB working set on a
   1 GiB guest, but plain LRU is still worst-case for a cyclic scan larger
   than the bound (each pass evicts the pages needed by the next).  A
   second-chance/2Q policy is the next capacity-adjacent improvement; the
   benchmark deliberately uses a working set that fits so it does not
   overstate what the larger bound buys.
6. **Real-hardware validation** and a physical disk/IOMMU run; QEMU TCG is the
   only evidence today.

None of these gaps is hidden by the tests, and Firefox/Zen remain explicitly
unsupported.
