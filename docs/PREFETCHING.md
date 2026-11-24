# Prefetching and readahead research for FerrumOS

Status: **research and design. The P0/P1 implementation is in
[`READAHEAD.md`](READAHEAD.md); this document remains the literature survey
and target design. P2 (async completion, dynamic cache, large folios, swap
readahead) is still open.**
Date: 2026-11-24.

Labels: **[M]** measured in this tree, **[I]** inferred from code structure,
**[T]** target/design goal. Local numbers are QEMU TCG unless stated; the host
has no `/dev/kvm`.

Companion documents: `docs/PERFORMANCE_ARCHITECTURE.md` (structural
bottlenecks), `docs/PAGE_CACHE.md` (current cache), `docs/DEMAND_PAGING.md`
(anon/COW), `docs/FFS2_KERNEL.md` (storage).

> Scope: this document is about **page-cache readahead and page-fault
> prefetching**, not CPU cache-line prefetch instructions (`prefetcht0`,
> compiler-generated prefetch, hardware stream prefetchers).  The latter is
> a separate userland/compiler concern and does not replace kernel readahead.

---

## 0. Executive summary

FerrumOS **is** demand-paging Linux file mappings, but the readahead layer is
not doing useful work:

* Only the **Linux ABI** is demand-paged.  Native tasks still map eagerly and
  have no fault path (`user.rs:148-177`, `idt.rs:316-326`), so readahead for
  native apps must wait for the unified VM work in
  `docs/PERFORMANCE_ARCHITECTURE.md`.
* `read_at_cached` prefetches **three pages once per `read()` call**, before
  serving the requested page, and only for a page-aligned read of at least
  4 KiB (`vfs.rs:3227-3262,3620-3624`, `PC_READAHEAD=3`).
* A cold 4 KiB `read()` therefore issues **four page reads** (three ahead,
  then the requested page) before returning.  A 1 MiB `read()` prefetches
  three pages and then takes a **cache miss per remaining page** because
  readahead is only triggered once per syscall.
* File-backed **`mmap` faults fetch exactly one 4 KiB page**; there is no
  fault-around, no read-around and no per-VMA readahead
  (`linux.rs:2940-2961`, `map_file_cache_page`).
* `readahead(2)` is not dispatched, `fadvise64` returns 0, and
  `madvise(MADV_WILLNEED/SEQUENTIAL/RANDOM)` is a no-op
  (`linux.rs:5364`, `3776-3781`, `linux_abi/numbers.rs:225,259`).
* `MAP_POPULATE` file mappings loop one page at a time, with one cache fill
  per page (`linux.rs:3307-3326`).
* The cache is 32 MiB and the FFS2 path reads **one 4 KiB block per command**
  (`ffs2.rs:1365-1382`, `block.rs:1259-1281`), so prefetching more pages does
  not by itself reduce disk commands.

The best-supported general-purpose design is a **hybrid**:

1. **Adaptive per-open-file ondemand readahead** (the Linux `file_ra_state`
   model) for `read()`;
2. **Fault-around/read-around** for file-backed `mmap`, with a miss counter
   and `MADV_RANDOM`/`MADV_SEQUENTIAL` controls;
3. **Explicit hints** (`readahead(2)`, `POSIX_FADV_WILLNEED/SEQUENTIAL/RANDOM`,
   `MADV_WILLNEED`, `MAP_POPULATE`) so applications can disclose intent;
4. **Batch I/O underneath**: FFS2 must read contiguous block runs, and the
   block layer must submit multi-block requests, before readahead can produce
   large throughput gains;
5. **Async completion** (Phase 3) so prefetch overlaps computation rather
   than running before the first byte.

Expect **2-5x** on large sequential reads, **1.5-3x** on file-mmap startup
once the page cache is large enough, and **neutral** results on random
workloads when the hints/miss heuristics disable readahead.  These are
targets, not measured results.

Do **not** start with SysMain-style application prefetch, stride prefetch or
ML prefetch.  They are orthogonal or research-stage; the kernel first needs
correct adaptive readahead, fault-around, batch I/O and a cache large enough
to hold the prefetched pages.

---

## 1. What the current implementation does

| Path | Current behavior | Key code |
|---|---|---|
| Anonymous Linux `mmap` | Demand-zero; one page per fault; no prefetch | `linux.rs:2915-2961`, `DEMAND_PAGING.md` |
| File-backed Linux `mmap` | Demand; one 4 KiB page per fault; no fault-around | `linux.rs:2940-2961` |
| `read()` on a mounted file | Page cache; one 4 KiB fill per miss; 3-page readahead once per call | `vfs.rs:3602-3655,3227-3262` |
| `read()` on memfs/initrd | Direct pointer copy | `vfs.rs:3657-3677` |
| Native file `read`/`write` | 512 B read / 2 KiB write chunks; no readahead state | `syscall.rs:781-829` |
| `MAP_POPULATE` file map | Loop every 4 KiB and fill/map one page | `linux.rs:3307-3326` |
| ELF load | Whole file read into a heap `Vec`; eager segment pages | `linux.rs:575-641`, `user.rs:326-378` |
| `readahead(2)` | Not dispatched (falls to ENOSYS) | `linux_abi/numbers.rs:225` |
| `fadvise64` | Returns 0, does nothing | `linux.rs:5364` |
| `madvise` | WILLNEED/SEQUENTIAL/RANDOM return 0, no effect | `linux.rs:3776-3781` |
| Page cache | 32 MiB, 8,192 pages, 16 Ki hash slots, global lock, clock scan | `vfs.rs:2820-2841,3011-3029` |
| FFS2 read | One 4 KiB block at a time; CRC32C per block; single-inode extent cache | `ffs2.rs:1233-1400` |
| Block layer | `read_bytes` reads one sector at a time; `read_extent` has per-controller limits | `block.rs:1259-1281,318-376` |
| Native tasks | No demand paging at all | `idt.rs:316-326`, `linux.rs:2915-2920` |

### 1.1 The current readahead is a latency pessimization

For a cold page-aligned 4 KiB read:

```
read_at_cached:
    pagecache_prefetch(page + 1, 3)   // 3 synchronous 4 KiB reads
    pagecache_pin/get_page(page)      // 1 more synchronous 4 KiB read
    copy
```

That is four page reads before the caller gets the first byte.  The intent was
to warm the next pages, but the requested page should be fetched first and the
lookahead should not be on the critical path.  The prefetch is also issued
when the requested page is already cached, so a warm read can still touch the
disk three times before serving from memory.

For a 1 MiB read:

```
prefetch pages 1..3
fill page 0, 1, 2, 3  (page 0 miss, pages 1..3 hits)
fill pages 4..255     (252 misses; no further prefetch)
```

So the readahead saves three misses out of 256 and adds three reads of
first-byte latency.  This is not competitive with a real readahead window.
(In total, 253 of the 256 pages still miss.)

### 1.2 There is no mmap readahead

`handle_user_page_fault` finds the VMA and calls `map_file_cache_page` for
one page.  A 64 KiB sequential fault stream is 16 separate page-cache misses,
16 FFS2 block reads, 16 CRC checks and 16 `MOUNT_LOCK` acquisitions.  The
page-cache entry is inserted under the global `PC_LOCK`; the block read happens
with `MOUNT_LOCK` held and interrupts disabled (`mount.rs:1191-1215`).

### 1.3 There are no application hints

Applications cannot say "I will read this file sequentially", "do not read
ahead", or "prefetch this range".  The Linux ABI table lists `readahead` and
`fadvise64`, but the handlers are absent/no-op.  `MADV_WILLNEED` is in the
"known and harmless" list, so it silently does nothing.

### 1.4 Storage limits what prefetching can buy

`read_cached` in FFS2 loops per 4 KiB logical block and calls
`read_block` for each, with a CRC32C check per block.  `block::read_bytes`
reads one sector at a time.  The block layer's `read_extent` does batch ATA
(8 sectors), virtio (up to 64 KiB), and AHCI up to one page, but NVMe falls
back to one 512-byte sector at a time (`block.rs:330-376`).

Consequently, a 64 KiB prefetch is still 16 FFS2 block reads and, on NVMe,
up to 128 single-sector commands.  **Page-level readahead without block-level
batching moves the same I/O earlier; it does not make it faster.**

### 1.5 The cache is too small for aggressive prefetch

The 32 MiB cache holds 8,192 pages.  A 1 MiB readahead window is 256 pages
(3.1% of the cache); a 4 MiB window is 12.5%.  Current readahead pages are
inserted unreferenced and are evict-first, which is correct, but a large
window on a small cache can still evict the hot working set.  The window must
be capped relative to the cache until the cache is dynamic (25-50% of RAM).

---

## 2. What "best" means

There is no single best prefetching algorithm.  The literature and shipping
systems converge on a **layered** approach:

1. **Sequential detection and adaptive window growth** for ordinary buffered
   reads.  This is the Linux ondemand algorithm (originally Wu Fengguang's
   adaptive readahead work); it is the de facto general-purpose baseline.
2. **Fault-around / read-around** for file-backed `mmap`, because one 4 KiB
   fault per page is too expensive even when the data is cached.
3. **Explicit application hints** for patterns the kernel cannot infer
   (informed prefetching, `readahead(2)`, `fadvise`, `MADV_WILLNEED`).
4. **Block/vnode clustering** so a prefetch becomes one large request, not
   N small ones (FreeBSD `cluster_read`, Linux `readahead` bios, blk-mq).
5. **Async completion** so the prefetch is off the critical path.
6. **Optional higher-level prediction** (application launch history, stride
   detection, ML) only after the first five are correct.

The rest of this section summarizes the important algorithms and where they
fit FerrumOS.

---

## 3. Algorithm survey

### 3.1 Linux ondemand / adaptive readahead

Source: `mm/readahead.c`, `mm/filemap.c`, `mm/memory.c`;
[LWN, "Readahead: the documentation I wanted to read"](https://lwn.net/Articles/888715/);
[kernel-internals.org/io/readahead](https://kernel-internals.org/io/readahead).

**State.** Every open file has `struct file_ra_state`:

```c
struct file_ra_state {
    pgoff_t start;          /* first page of the current window */
    unsigned int size;      /* window size in pages */
    unsigned int async_size;/* pages left when the next readahead fires */
    unsigned int ra_pages;  /* max window (0 disables) */
    unsigned int mmap_miss; /* mmap hit/miss heuristic */
    loff_t prev_pos;        /* byte offset of the previous read */
};
```

**Trigger.** Readahead runs when a read/fault misses the page cache, or when
the accessed page carries the `PG_readahead` marker set by a previous
readahead window.

**Sync vs async.** A synchronous readahead is on the critical path of the
miss; it fetches the requested pages plus a lookahead.  An asynchronous
readahead is triggered when the process reaches the marker page (at
`start + size - async_size`), and the next window is submitted while the
process is still consuming the current one.  The marker is a page-cache flag,
not a separate queue.

**Window growth (Linux 6.x source):**

```c
get_init_ra_size(req, max):
    newsize = roundup_pow_of_two(req)
    if newsize <= max/32: newsize *= 4
    elif newsize <= max/4: newsize *= 2
    else: newsize = max
    return newsize

get_next_ra_size(ra, max):
    cur = ra->size
    if cur < max/16: return 4*cur
    if cur <= max/2: return 2*cur
    return max
```

With a 128 KiB default max (`ra_pages = 32`), the initial window is 2-4 pages
for a 1-2 page request, 8 pages for 3-4 pages, 16 pages for 5-8 pages, and
32 pages for larger requests; it then ramps 4x/2x until the cap.

**Sequential detection (simplified):**

* Start of file, request larger than the window, or `index - prev_index <= 1`
  is treated as a sequential start.
* Otherwise Linux scans backward in the page cache for the previous miss
  (`page_cache_prev_miss`) and computes `contig_count = index - miss - 1`.
* If `contig_count <= req_count`, it is a small standalone random read: read
  exactly the request and do not pollute the readahead state.
* If the file is cached from the beginning (`miss == ULONG_MAX`), double the
  contiguous count.
* Otherwise `size = min(contig_count + req_count, max_pages)`, with
  `async_size = 1` for this interleaved/context case.

**mmap path (`filemap_fault` / `do_sync_mmap_readahead`):**

* `VM_RAND_READ` disables readahead.
* `VM_SEQ_READ` uses the full `ra_pages` and skips the miss counter.
* `VM_EXEC` uses a forward-only window bounded by the VMA and sets
  `async_size = 0`; exec memory is treated as random because instruction
  fetch is not reliably sequential.
* Otherwise Linux performs **mmap read-around**: `start = fault_page -
  ra_pages/2`, `size = ra_pages`, `async_size = ra_pages/4`, so it reads
  both behind and ahead of the fault.
* A per-file `mmap_miss` counter increments on faults; after
  `MMAP_LOTSAMISS = 100` misses it stops readahead for that file.  Cache-hit
  mappings decrement it.  The exact details are in `mm/filemap.c` around
  `do_sync_mmap_readahead` / `filemap_map_pages`.

**Fault-around (`do_fault_around` in `mm/memory.c`):**

* Default `fault_around_pages = 65536 / 4096 = 16` pages (64 KiB).
* On a read fault, Linux calls `vma->vm_ops->map_pages()` for an aligned
  range of up to 16 pages, clamped to the VMA and PTE table.  `map_pages`
  **maps already-cached pages**; it skips pages that are not up to date,
  locked, etc.  The fault then falls back to reading the requested page if
  it is still missing.
* This is separate from readahead: readahead fetches; fault-around maps.
  Together they turn 16 faults into one fault and one mapping pass once the
  cluster is cached.
* `fault_around_bytes` is tunable (1 page disables it; maximum 512 pages).

**Large folios.** Modern Linux readahead (`page_cache_ra_order`) allocates
larger folios for sequential streams and can use large folios for executable
mappings (`exec_folio_order`).  This reduces page-cache metadata, mapping and
TLB work.  FerrumOS has no folios; this is a Phase 2+ option after `struct
page` and THP.

**Hints.**

* `readahead(fd, offset, count)`: force readahead for the range.
* `posix_fadvise`: `SEQUENTIAL` doubles `ra_pages`; `RANDOM` sets it to 0;
  `WILLNEED` forces readahead of the range; `DONTNEED` drops pages.
* `madvise`: `MADV_SEQUENTIAL/RANDOM/WILLNEED/DONTNEED` map to the VMA flags
  and the same machinery.

### 3.2 FreeBSD `cluster_read`

Source: `sys/kern/vfs_cluster.c`; the classic BSD buffer-cache readahead.

* It is invoked with `seqcount`, the caller's sequential-access estimate
  (from the vnode's access pattern).
* `maxra = min(read_max=64, seqcount, nbuf/8)`, bounded by the file size.
* On a cache hit, it checks the read-ahead mark (`B_RAM`) on cached buffers
  and, if the stream is still sequential, sets a new `B_RAM` mark every
  `racluster` blocks and skips to the next cache gap.
* On a miss, it issues a **synchronous cluster** of up to `racluster`
  contiguous blocks (`mnt_iosize_max / block_size`) using `VOP_BMAP`, then
  issues **asynchronous read-ahead** from the end of that cluster up to
  `origblkno + maxra`.
* `read_min=1`, `read_max=64`, `write_behind=1` are sysctls.

This is the cleanest description of the block-level half of readahead: a
synchronous cluster for the current request, plus an asynchronous run-ahead
marked for the next trigger.  It maps well to FerrumOS's FFS2 extents, which
already describe contiguous physical runs.

### 3.3 Windows Prefetch / SysMain

Windows has two layers:

* **Prefetch/SysMain** (`%SystemRoot%\Prefetch\*.pf`, `Ag*.db`, service
  `SysMain`) records application launch history, loaded files and boot
  patterns and preloads frequently used applications into unused RAM.  It is
  an *application-level* predictor, not a page-cache sequential readahead.
* **`PrefetchVirtualMemory`** is a per-process API that brings a list of
  virtual-address ranges into physical memory; the pages are cached in
  physical memory, not added to the target process's working set
  ([Microsoft docs](https://learn.microsoft.com/en-us/windows/win32/api/memoryapi/nf-memoryapi-prefetchvirtualmemory)).

Lessons for FerrumOS:

* SysMain-style launch prefetch can help cold app starts on a desktop, but it
  needs a large reclaimable cache and a history service.  It is **not** a
  substitute for readahead and should come after the dynamic page cache.
* A native/`madvise` "prefetch these ranges" API is useful and low-risk;
  `MADV_WILLNEED`/`readahead` already provide it.

### 3.4 Informed prefetching (A9/TIP)

Patterson et al., *Informed Prefetching and Caching* (SOSP 1995) and
*Transparent Informed Prefetching*: applications disclose future I/O
(sequential passes, strides, dependencies), and the OS uses the hints to
schedule aggressive prefetching and caching.  The key result is that hints
can outperform passive detection when the access pattern is not simple
sequential, but the OS must validate and cost-model them so a bad hint cannot
destroy performance.

For FerrumOS this maps to:

* implement `readahead(2)` and `posix_fadvise` honestly;
* add a native "prefetch range" call for the browser/package manager;
* cap hints per process and drop pages that are not used;
* keep passive detection as the default when there is no hint.

### 3.5 Stride and ML prefetching

* **Stride prefetching** (Chen & Baer, 1991/1994) detects constant page or
  cache-line strides with a reference prediction table.  It is a CPU-cache
  technique; at the page-cache level it would help arrays of structs larger
  than a page or columnar scans.  It is not what Linux/FreeBSD do, and it is
  easy to mispredict.  Application hints or `MADV_SEQUENTIAL` are safer.
* **Learned prefetching**: DeepPrefetcher (Ganfure et al., 2020) reports
  +17.2% speedup on flash workloads with a DNN; other work learns LBA deltas
  from cloud traces.  These need training data, inference cost and workload
  stability.  For a general-purpose OS at this stage they are **not** worth
  the complexity; revisit only after the kernel has a page-cache trace and a
  hardware benchmark suite.

### 3.6 Swap readahead (after swap exists)

Linux's VMA-based swap readahead (`do_swap_page_readahead`) reads pages
around the faulting PTE within the same VMA, with a small window and a
direction; the older global `swapin_readahead` is still used for non-VMA
pages.  Aggressive swap readahead can backfire because swap access is often
random and prefetching evicts useful pages
([LWN 716296](https://lwn.net/Articles/716296/)).

FerrumOS has no swap today.  When it does, start with VMA-local cluster
readahead on fault, not a background "prefetch all swapped pages" daemon.

### 3.7 SSD/NVMe considerations

On NVMe, random reads are fast enough that readahead matters less for
latency, but sequential bandwidth still benefits from **queue depth and
multi-block requests**.  A large readahead window on a random workload wastes
I/O and cache; the same hints (`MADV_RANDOM`, `FADV_RANDOM`) and miss
heuristics are required.  On FerrumOS the more urgent issue is that NVMe
currently issues one 512-byte command at a time and flushes per write; fix
the block layer before tuning the window.

### 3.8 Comparison and fit

| Algorithm | Level | Strength | Weakness | FerrumOS decision |
|---|---|---|---|---|
| Linux ondemand/adaptive | Page cache, per open file | Mature, handles sequential, interleaved and random; proven at scale | Heuristic complexity; page-cache scan for interleaved streams | **Adopt** the state machine and growth formulas |
| Linux mmap fault-around/read-around | PTE/VMA | Removes 15/16 faults; maps cached pages cheaply; `mmap_miss` protects random | Read-around can waste on exec/random | **Adopt** 16-page fault-around and miss counter; start forward-only |
| FreeBSD `cluster_read` | Vnode/buffer cache/block | One synchronous cluster + async run-ahead; simple `seqcount` | Needs buffer cache and multi-block I/O; no page-cache state | **Adopt the batching idea** in FFS2/block, not the whole buffer cache |
| Windows SysMain/Prefetch | Application launch history | Helps cold app starts; uses idle RAM | Not sequential readahead; needs history service and reclaimable cache | **Later**, after dynamic page cache |
| Informed prefetching (A9/TIP) | Application hints | Handles non-sequential patterns; can beat passive detection | Hints can be wrong/abused | **Implement** `readahead`/`fadvise`/`MADV_WILLNEED` with caps |
| Stride prefetch | Access pattern | Good for arrays/columnar scans | Mispredicts, page-level complexity | **Later**; hints first |
| Learned/ML prefetch | Trace/model | Reported +17% on flash workloads | Training, inference, workload drift, no data in tree | **Not now**; revisit with traces |
| VMA swap readahead | Swap/PTE | Lowers swap-in latency | Aggressive swap prefetch can thrash | **After swap/rmap** |

The FerrumOS-specific conclusion: **Linux's page-cache algorithm + Linux's
fault-around + FreeBSD-style block clustering + explicit hints**, in that
order.  None of these is useful without the FFS2/block batch path and a cache
large enough to hold the window.

---

## 4. Recommended FerrumOS design

### 4.1 Principles

1. **Serve the requested page first.**  Never do synchronous lookahead before
   the page the caller asked for; that is the current bug.
2. **Per-open-file state for `read()`; per-VMA state for `mmap`.**  This is
   the Linux model and handles multiple processes/files independently.
3. **Batch by extent, not by page.**  FFS2 knows the physical extent; use it
   to issue multi-block reads with one CRC pass.
4. **Prefetched pages are evict-first.**  Keep the current "insert
   unreferenced" rule; stop when the cache is full of referenced/dirty pages.
5. **Disable on random.**  `mmap_miss`, `MADV_RANDOM`, `FADV_RANDOM` and
   `O_DIRECT` must be able to turn it off.
6. **Hints are advisory and capped.**  A process cannot use `readahead` to
   pin arbitrary memory or exhaust the cache.
7. **Async only after the block layer can complete I/O out of line.**
   Until then, batch reads and keep them off the first-byte path where
   possible; do not claim overlap.

### 4.2 Data structures

```rust
// in OpenFile, allocated lazily for regular files
struct RaState {
    start: u64,        // page index of the current window
    size: u32,         // pages in the window
    async_size: u32,   // trigger the next window when this many remain
    prev_pos: u64,     // byte offset of the previous read
    max_pages: u16,    // 0 disables; 16..256
    mmap_miss: u16,    // only used by the mmap path
    flags: u8,         // RA_SEQ, RA_RAND, RA_EXEC
}
```

* For `read()`, store it in `OpenFile` (both ABIs use the same object), lazily
  so pipes/sockets do not pay for it.
* For `mmap`, store a copy in `Vma` (or a per-file `RaState` keyed by
  `(node, file_off)`), because a VMA is the faulting context.
* Add `PC_F_READAHEAD` to the page-cache entry flags (the `PcEntry` already
  has a spare `_pad` byte).  When a hit sees the flag, clear it and trigger
  the next window.

### 4.3 `read()` state machine

Pseudo-code for `read_at_cached(idx, off, out, ra)`:

```rust
let page = off / PAGE;
let req_pages = pages_covered(off, out.len());
let file_pages = ceil(size(idx) / PAGE);

// 1. Serve the requested page first.
if pagecache_miss(page) {
    fill_one(idx, page);                 // synchronous, one page
}

// 2. If this is a miss and we have no current window, start one.
if ra.max_pages != 0 && should_readahead(ra, page, req_pages) {
    let (start, size) = ondemand(ra, page, req_pages, file_pages);
    pagecache_readahead(idx, start, size);   // batch
    ra.start = start;
    ra.size = size;
    ra.async_size = if size > req_pages { size - req_pages } else { size / 2 };
    mark_readahead(idx, start + size - ra.async_size);
}

// 3. If the page we hit is the marker, schedule the next window.
if pagecache_take_marker(idx, page) {
    let next = next_window(ra, page);
    pagecache_readahead_async(idx, next);    // or sync until async exists
}

// 4. Copy the requested bytes from the cache.
copy_from_cache(out);
ra.prev_pos = off + out.len();
```

`ondemand` (a simplified Linux 6.x algorithm that fits FerrumOS):

```rust
fn get_init_ra_size(req: u32, max: u32) -> u32 {
    let mut n = req.next_power_of_two();
    if n <= max / 32 { n *= 4 }
    else if n <= max / 4 { n *= 2 }
    else { n = max }
    n
}
fn get_next_ra_size(cur: u32, max: u32) -> u32 {
    if cur < max / 16 { cur * 4 }
    else if cur <= max / 2 { cur * 2 }
    else { max }
}
```

For FerrumOS, skip Linux's page-cache backward scan (`page_cache_prev_miss`):
the hash table makes it O(window) and the current kernel is single-core.
Use `prev_pos` first; add a bounded cache scan only if measurement shows
interleaved streams matter.

**Thrash feedback (FerrumOS addition).**  Because the cache is 32 MiB, add a
simple AIMD guard: if a prefetch window cannot be inserted because the cache
is full of referenced/dirty pages, or if a later access misses inside the
window that was supposed to be prefetched, halve `ra.max_pages` (down to 2
pages) and stop growing for that file.  Double it again only after a run of
successful sequential hits.  Wu's adaptive readahead used a similar
thrashing threshold; Linux's current code relies more on congestion and the
BDI limits.  For FerrumOS the explicit feedback is cheap and prevents a large
window from evicting the working set.

### 4.4 `mmap` fault-around and read-around

On a file-backed read fault:

```
vma = find_vma(va)
page = (va - vma.start + vma.file_off) / 4096

if vma.random || (vma.mmap_miss > 64 && !vma.seq && !vma.exec) {
    map_one_page(page)
    return
}

cluster = align_down(page, 16) .. min(align_down(page,16)+16, vma_end_page, file_end)
// Map every already-cached page in the cluster.
for p in cluster {
    if pagecache_present(vma.node, p) {
        map_file_cache_page(va_for(p), p)
    }
}
if requested page still absent {
    pagecache_readahead(vma.node, cluster.start, cluster.len)  // batch
    map requested page + any that arrived
}
if no page in cluster was present && !vma.seq && !vma.exec {
    vma.mmap_miss += 1
}
```

Rules:

* **Clamp** to the VMA, the PTE table (2 MiB) and EOF; never read another
  mapping's file range.
* **`VM_RAND_READ`/`MADV_RANDOM`** disables; **`VM_SEQ_READ`/`MADV_SEQUENTIAL`**
  uses the full window; `VM_EXEC` uses forward-only, no async, and a smaller
  window (Linux uses `async_size=0` for exec).
* **`mmap_miss`** (threshold 64-100) stops readahead for a file that misses
  repeatedly; decrement on cache-hit mappings.  Start at 64 because the cache
  is small.
* **Read-around vs forward-only**: Linux reads behind and ahead for data
  maps (`start = page - max/2`) and forward-only for exec.  FerrumOS should
  start forward-only (safer for FFS2 and small cache) and add read-around
  behind the fault only for non-exec data maps after measurement.
* **Fault-around maps present pages even if readahead is disabled.**  It is
  cheap and reversible; it is the 16x fault reduction.

### 4.5 Batch I/O: the prerequisite

Readahead only pays off if one prefetch becomes fewer/larger device
requests.  Add:

1. **FFS2 `read_blocks`**: for a logical range, walk the extent map, group
   contiguous physical runs, call `block::read_sectors(volume, lba, count)`
   for a whole run, then CRC-verify each 4 KiB block.  This is the FFS2
   analogue of FreeBSD `cluster_read`'s synchronous cluster.
2. **`mount::read_pages`**: a batch API that accepts a list of page frames
   (or a contiguous buffer) and calls the filesystem once, without holding
   `MOUNT_LOCK` across the I/O.  The current `mount::read_at` already accepts
   a multi-page buffer; the missing piece is FFS2/block coalescing.
3. **Block layer**: NVMe multi-sector/PRP-list reads; AHCI >4 KiB; ATA
   multi-block already exists; virtio up to 64 KiB.  Until this is done, a
   64 KiB readahead is 16 FFS2 block commands (or 128 NVMe sector commands).
4. **Page-cache batch fill**: insert N pages under one `PC_LOCK` acquisition
   per page (short) or a small batch; never take `PC_LOCK` around the I/O.
5. **FFS2 metadata cache**: `build_cache` iterates the whole extent and
   checksum trees and is discarded on every commit (`ffs2.rs:1260-1342,517`).
   A metadata block cache and an incremental per-inode extent cache are
   arguably more valuable than data prefetch for open/stat-heavy workloads.

### 4.6 Hints and APIs

Implement, in order:

* `readahead(fd, offset, count)` (187): validate the file, cap the count
  (e.g. 4 MiB or 1/16 of the cache), call `pagecache_readahead` and return;
  do not change the file offset.
* `fadvise64` (221): `SEQUENTIAL` doubles `max_pages`; `RANDOM` sets it to 0;
  `WILLNEED` prefetches the range; `DONTNEED` invalidates clean pages;
  `NORMAL` restores.
* `madvise` `WILLNEED/SEQUENTIAL/RANDOM/DONTNEED` for file VMAs: set VMA
  flags; `WILLNEED` triggers a bounded readahead; `RANDOM` disables
  fault-around/readahead; `SEQUENTIAL` increases the window.
* `MAP_POPULATE`: batch-read the mapped range instead of per-page fills;
  clamp to the VMA and a per-process budget.
* Native ABI: a `readahead`/`mmap` hint flag or a native "prefetch range"
  call; reuse the same `RaState` and VMA flags.  Do not add a second
  implementation.

### 4.7 Loader, metadata and directory prefetch

* **ELF**: read the ELF header and program headers in one I/O; when the
  loader is lazy, prefetch the first text pages and map them; do not prefetch
  data/BSS pages the program may never touch.  For the native browser's
  3.8 MiB static ELF, a 64-256 KiB startup window is enough.
* **Shared libraries / `ld.so`**: fault-around handles libxul/GTK text once
  the page cache is dynamic; a 64 KiB exec fault-around is a good default.
* **FFS2 metadata**: cache B-tree nodes and prefetch the path for
  `open`/`stat`/`readdir`; the current single-inode extent cache is rebuilt
  from the full trees, so metadata caching may dominate.
* **Directories**: `getdents64` currently rebuilds the whole directory every
  call; add a cursor and prefetch directory blocks.  This is an O(n²) fix
  before it is a prefetch optimization.
* **Swap**: defer until swap exists; then VMA-local swap readahead.

### 4.8 Async completion

Once the block layer has completion queues/wait queues:

* a readahead request allocates page-cache entries, submits bios, and returns;
* the marker page triggers the next window while the previous I/O is still in
  flight;
* completion wakes the faulting task only for the page it actually needs;
* `io_uring`/native completion rings can use the same backend, and
  `IORING_OP_READ` prefetch can be a real async request.

Until then, batch synchronous reads are still a win because they reduce lock
acquisitions and device commands, but they do not overlap with computation.

### 4.9 Tunables

| Tunable | Initial value | Rationale |
|---|---:|---|
| `ra_pages` default | 16 pages (64 KiB) | 0.2% of the 32 MiB cache; safe |
| `ra_pages` max | 64 pages (256 KiB) | 0.8% of cache; larger after dynamic cache |
| `ra_pages` `SEQUENTIAL` | 256 pages (1 MiB) | explicit hint; dynamic cache only |
| `async_size` | `size/2` (or `size - req`) | pipeline early |
| `fault_around_pages` | 16 | Linux default 64 KiB |
| `mmap_miss` limit | 64-100 | disable after random misses |
| `readahead` syscall cap | 4 MiB or cache/16 | prevent abuse |
| `MAP_POPULATE` budget | 16 MiB/process | prevent cache bombing |
| NVMe window | 128-256 KiB | command batching; not 4 MiB random |
| HDD/IDE window | 64-128 KiB | avoid long queue stalls |

These are starting points; measure and adjust.

---

## 5. Expected benefits

All values are **[T]** targets, not measurements.  The host is TCG; absolute
I/O costs are device-dependent.

| Workload | Current behavior | With the target design | Expected |
|---|---|---|---|
| Cold 4 KiB read | 4 page reads before first byte (3 prefetch + 1 requested) | requested page first; 0-1 lookahead read | lower latency, fewer wasted reads |
| 1 MiB sequential `read` | 1 x 3-page prefetch + 253 misses | 4-16 batch windows; ~16-64 block runs | 2-5x throughput on virtio/NVMe; 1.2-2x on IDE PIO |
| 64 KiB file `mmap` | 16 faults, 16 fills, 16 block reads | 1 fault + 1 cluster read + 16 PTE maps | ~10-16x fewer faults; 1.5-3x startup |
| libxul / Firefox startup | 32 MiB cache thrashes; one page per fault | fault-around + dynamic cache + async | 1.5-3x after cache/async; cache is the limiter |
| `cp`/`cat`/package extract | one prefetch per syscall | continuous adaptive window | 2-5x |
| Build (`make -j`) source/header reads | mostly small reads; current 3-page prefetch | adaptive small-file readahead + hints | 1.2-2x, less syscall/IO overhead |
| Random 4 KiB database reads | 3-page prefetch can waste I/O | `MADV_RANDOM`/`FADV_RANDOM`/`mmap_miss` disables | neutral, no regression |
| Browser cache/HTTP file reads | page at a time | sequential window + `sendfile`/mmap | 1.5-3x |
| Memory | 32 MiB cache | 64-256 KiB windows, evict-first | <1% cache occupancy per stream |
| Swap-in (future) | no swap | VMA-local cluster readahead | 1.5-3x swap-in latency |

The biggest single win is not the window formula; it is **removing the
per-page synchronous read and per-page fault**.  Even a simple 16-page
fault-around and a 64 KiB batch read can remove 15/16 of the faults and most
of the `MOUNT_LOCK`/`PC_LOCK` round trips.

---

## 6. Implementation plan

### P0 — make readahead correct and useful (1-2 weeks)

1. **Serve first, prefetch after.**  Change `read_at_cached` to fill the
   requested page before any lookahead; remove the current "prefetch 3 pages
   before the requested page" behavior.
2. **Add `RaState`** to `OpenFile` (lazy) and pass it through
   `vfs::read_at_result`; implement `get_init_ra_size`/`get_next_ra_size` and
   the sequential check from `prev_pos`.
3. **Batch fill API** `pagecache_readahead(idx, start, pages)` that reads a
   multi-page range in one mount call and inserts pages unreferenced.
4. **FFS2/block batch read** for contiguous extents; drop `MOUNT_LOCK`
   before the I/O; verify CRC per 4 KiB block.
5. **Fault-around** 16 pages for file VMAs, mapping present pages and
   reading the missing cluster; add `mmap_miss`, `MADV_RANDOM`/
   `MADV_SEQUENTIAL` VMA flags.
6. **`MAP_POPULATE`** uses the batch path.
7. **Measure** sequential 4K/64K/1M/16M, mmap fault, startup, random 4K.

### P1 — hints and metadata (2-4 weeks)

1. `readahead(2)` and `fadvise64`; `madvise(WILLNEED/SEQUENTIAL/RANDOM)`.
2. ELF/loader prefetch; FFS2 metadata block cache + B-tree path prefetch;
   directory/getdents cursor.
3. Native ABI hint call and browser/package-manager use.
4. Tune windows using measured hit rate, evictions and I/O commands.

### P2 — async and scale (with block-layer work)

1. Async block completions, marker-page pipeline, readahead worker.
2. Dynamic page cache (25-50% RAM); larger windows (1-4 MiB) and THP/large
   folios; `io_uring` readahead.
3. Swap readahead after swap/rmap.
4. Optional app-launch prefetch (SysMain-like) only after the dynamic cache,
   with a small, reclaimable, user-visible cache.
5. Learned/stride prefetch only if traces show a real opportunity.

---

## 7. Measurement plan

Add `tests/perf/readahead_bench.py` (or extend `run_bench.py`) to boot an
image and run a static probe:

| Test | Measurements |
|---|---|
| Sequential `read` 4K, 64K, 1M, 16M, cold/warm | time, MB/s, page-cache hits/misses/evictions, block commands |
| `mmap` + touch 4K/64K/1M/16M, cold/warm | minor/major faults, time, PTEs mapped per fault |
| `MAP_POPULATE` 64 MiB | time, I/O size distribution |
| `readahead(2)` + read | time saved vs no hint |
| `fadvise(SEQUENTIAL/RANDOM)` | window growth/disable |
| random 4K reads (control) | no regression |
| `make -j` source tree | wall time, I/O commands |
| Firefox/GTK startup | time to first frame, page-fault count |
| 1 MiB `cp`, 100 MiB `cp`, package extract | throughput |
| memory pressure | evictions of prefetched pages, cache hit rate |

Report medians and p99; same-boot A/B; TCG for ratios, hardware/KVM for
absolute numbers.  Count **block commands and bytes**, not just time: the
whole point is to convert 256 4 KiB reads into fewer larger reads.

---

## 8. Risks and anti-patterns

* **Prefetch before the requested page** — the current bug; adds first-byte
  latency.  Serve first, lookahead second.
* **Fixed 3-page window** — too small for sequential, too large for cold
  small reads when done synchronously.  Use adaptive state.
* **No fault-around** — 16x more faults than necessary even when the pages
  are already cached.
* **No block batching** — readahead just moves the same 4 KiB commands.
  Fix FFS2/block first or measure honestly.
* **Large window on a 32 MiB cache** — evicts the working set.  Cap at
  64-256 KiB until the cache is dynamic.
* **Prefetch random workloads** — wasted I/O, cache pollution and SSD
  wear/queue pressure.  Honor `MADV_RANDOM`, `FADV_RANDOM`, `mmap_miss`.
* **Holding `MOUNT_LOCK`/`PC_LOCK` across I/O** — the current design disables
  interrupts; batch and drop locks before I/O.
* **Speculative reads beyond permissions/EOF** — clamp to the VMA, file size
  and process read permission; never read another file's data into a cache
  entry a process can observe.
* **Unbounded `readahead`/`MAP_POPULATE`** — a user can evict the cache; cap
  per process and per call.
* **Checksum bypass** — prefetched FFS2 blocks must be CRC-verified exactly
  like demand-read blocks.
* **Claiming async benefit without async I/O** — synchronous batch reads
  reduce commands, not latency overlap.
* **SysMain/ML first** — high complexity, weak evidence at this stage.

---

## 9. References

Primary source and documentation:

* Linux `mm/readahead.c`: <https://github.com/torvalds/linux/blob/master/mm/readahead.c>
* Linux `mm/filemap.c` (`do_sync_mmap_readahead`, `do_async_mmap_readahead`, `filemap_map_pages`): <https://github.com/torvalds/linux/blob/master/mm/filemap.c>
* Linux `mm/memory.c` (`do_fault_around`): <https://github.com/torvalds/linux/blob/master/mm/memory.c>
* Linux readahead documentation, LWN: <https://lwn.net/Articles/888715/>
* Linux readahead overview: <https://kernel-internals.org/io/readahead>
* Linux `readahead(2)`: <https://man7.org/linux/man-pages/man2/readahead.2.html>
* Linux large-folio readahead discussion: <https://lwn.net/Articles/897786>
* Linux VMA-based swap readahead: <https://lwn.net/Articles/716296>
* FreeBSD `sys/kern/vfs_cluster.c` (`cluster_read`): <https://github.com/freebsd/freebsd-src/blob/main/sys/kern/vfs_cluster.c>
* FreeBSD VM design: <https://docs.freebsd.org/en/articles/vm-design/>
* Microsoft `PrefetchVirtualMemory`: <https://learn.microsoft.com/en-us/windows/win32/api/memoryapi/nf-memoryapi-prefetchvirtualmemory>
* Windows SysMain overview (secondary): <https://learn.microsoft.com/en-us/answers/questions/3914336/will-microsoft-ever-answer-the-question-about-sysm>

Research:

* R. H. Patterson, G. A. Gibson, E. Ginting, D. Stodolsky, J. Zelenka,
  "Informed Prefetching and Caching", SOSP 1995:
  <http://www.cs.columbia.edu/~nieh/teaching/e6118_s00/papers/p79-patterson.pdf>
* F. Wu, H. Xi, J. Li, N. Zou, "Linux readahead: less tricks for more",
  Linux Symposium 2007:
  <https://www.kernel.org/doc/ols/2007/ols2007v2-pages-273-284.pdf>
* F. Wu et al., "On the design of a new Linux readahead framework",
  ACM TOS 2008: <https://dl.acm.org/doi/10.1145/1400097.1400106>
* T.-F. Chen, J.-L. Baer, "Effective hardware-based data prefetching",
  IEEE TC 1995 (stride/RPT background):
  <https://www.ece.lsu.edu/tca/papers/vanderwiel-00.pdf>
* G. O. Ganfure et al., "DeepPrefetcher: A Deep Learning Framework for Data
  Prefetching in Flash Storage Devices", IEEE TCAD 2020:
  <https://scholar.nycu.edu.tw/en/publications/deepprefetcher-a-deep-learning-framework-for-data-prefetching-in->
* C. Chakraborttii, H. Litz, "Learning I/O Access Patterns to Improve
  Prefetching in SSDs", ECML/PKDD 2020:
  <https://hlitz.github.io/papers/ecml2020.pdf>

FerrumOS code references:

* `kernel/src/vfs.rs`: `pagecache_prefetch` (3227), `read_at_cached` (3602),
  page cache (2820-2841), `pagecache_get_page_sized` (3146).
* `kernel/src/linux.rs`: `sys_mmap_inner` (3072), `MAP_POPULATE` (3307),
  `handle_user_page_fault` (2915), `sys_madvise` (3770), `sys_fadvise`
  (5364), `map_file_cache_page` (2734).
* `kernel/src/syscall.rs`: native `file_read` (781), `file_write` (814).
* `kernel/src/ffs2.rs`: `read_at` (1233), `read_cached` (1365), `build_cache`
  (1260).
* `kernel/src/block.rs`: `read_bytes` (1259), `read_extent` (318).
* `kernel/src/fdtable.rs`: `OpenFile` (75); `kernel/src/linux.rs`: `Vma`
  (2427).
