# Memory management

FerrumOS has five memory layers: a buddy physical-page allocator, a dense
per-frame database, a slab kernel heap, a 64 GiB kernel identity map, and the
Linux-ABI virtual-memory layer (VMAs, demand paging, COW fork, bounded file
page cache, readahead).  The first four are kernel-generic.  Demand paging,
COW fork and file-backed mmap are Linux-ABI only; native tasks map eagerly.

Syscall contracts are in [LINUX_ABI.md](LINUX_ABI.md); this document covers
the machinery and limits.  All gates run on QEMU TCG.  This workspace has no
`/dev/kvm`, and there is no physical-hardware validation of memory paths.

## Status at a glance

| Area | Status | Gate |
|---|---|---|
| Buddy PMM, orders 0–24, per-CPU caches, reservations | Implemented, bounded | `make test-pmm`, `make test` |
| Dense frame database, refcounts, page-cache owner tags | Implemented | boot self-test, `make test-linux` |
| 64 GiB identity map | Implemented, bounded | boot banners, `memtest` |
| Slab + large + huge kernel heap | Implemented, bounded | boot `heap::stress(32)`, `make test` |
| Task stacks: 64 KiB slot, 4 KiB guard, high-water meter | Implemented, bounded | `make check-stack`, `make test-stack` |
| Linux anonymous demand paging and 4 KiB COW fork | Implemented, bounded | `make test-linux` |
| Bounded file page cache, file-backed mmap | Implemented, bounded | `make test-linux` |
| Adaptive readahead, 16-page fault-around | Implemented, synchronous | opt-in `tests/perf/readahead_bench.py` (no committed result) |
| FFS2-file swap, anonymous reclaim, PTE slot reverse map | Implemented, bounded | `make test-swap` |
| Dirty writeback daemon | Not implemented | — |
| THP, user huge leaves, NUMA, hotplug, memory cgroups | Not implemented | — |
| Native demand paging, lazy `PT_LOAD` loading | Not implemented | — |

**Evidence:** `kernel/src/{pmm,frame,heap,vmm,linux,vfs}.rs`; `Makefile`
targets `test-pmm`, `test-pmm-ab`, `test-linux`, `test-swap`.

## Physical address map and the 64 GiB ceiling

`pmm::MAX_PHYS` and `vmm::PHYS_MAX` are 64 GiB.  The PMM manages
`min(highest usable PA, 64 GiB)`; `managed_bytes()` reports the runtime value,
`max_phys()` the ceiling.  The kernel runs on a static PML4 with a full
identity map, so `phys_to_virt(pa) == pa` for every managed page.  There is no
separate direct map and no higher-half kernel text: the kernel executes from
physical 16 MiB.

| Range | Mapping |
|---|---|
| 0 – 8 GiB | identity, 2 MiB huge pages, `PRESENT` + `WRITE` + `GLOBAL` |
| 8 – 64 GiB | identity, 1 GiB pages when CPUID `PDPE1GB` and `CR4.PSE` allow; otherwise 56 PMM-allocated page directories of 2 MiB pages |
| above 64 GiB | unmapped |

`vmm::init` builds the low map and switches CR3; `vmm::init_high` runs after
`pmm::init` because the 2 MiB fallback allocates page directories.  Test CPUs
take the 1 GiB path.  64 GiB is a code limit, not a tested configuration: the
default test guest is 1024 MiB (`FERRUM_TEST_MEMORY`, default `1024`).  The
project documentation records 12 GiB as tested; no committed gate boots more
than 1 GiB by default, and no 64 GiB boot artifact exists.

**Evidence:** `kernel/src/pmm.rs` (`MAX_PHYS`, `LOW_MEM_END`, `init`,
`managed_bytes`, `max_phys`), `kernel/src/vmm.rs` (`init`, `init_high`,
`uses_1g_pages`), `boot/stage2.S`, `boot/uefi/loader.c`.

## PMM metadata

Allocator metadata is one contiguous boot reservation:

| Array | Size at 64 GiB | Purpose |
|---|---:|---|
| allocation bitmap | 2 MiB | one bit per 4 KiB page; exact free/used record |
| state bytes | 16 MiB | `FREE(order)` 0–24, `INTERIOR`, `CACHED`, `RESERVED`, `ALLOC` |
| order bitmaps | ~4 MiB | one block-start bit per order 0–24 |

Total is about 22 MiB at 64 GiB and about 356 KiB on a 1 GiB guest.
`bitmap_bytes()` covers only the allocation bitmap; `metadata_bytes()` covers
the whole reservation, which is marked reserved so frees are refused.  No
free-list metadata lives in free pages: blocks above 8 GiB are created before
the high identity map, so the allocator must not write to them.  Order bitmaps
make every free block a testable bit and allow O(1) split/coalesce.

Placement is first-fit from `BITMAP_PREFERRED_PHYS` (32 MiB) with a minimum of
16 MiB, but every candidate is rejected when it intersects the linked
`__kernel_start..__stack_top` range or the loader's full 16–80 MiB
`kernel_size` reservation.  `BootInfo`, the memory map and the framebuffer are
excluded too, and `init` fails if the chosen region still overlaps the kernel
window.  On the usual guest the metadata therefore lands at 80 MiB, not
32 MiB.  The linker permits image+stack growth to 80 MiB, so keep large
tables on the heap rather than growing the image into the metadata.

**Evidence:** `kernel/src/pmm.rs` (`BITMAP_PREFERRED_PHYS`,
`BITMAP_MIN_PHYS`, `find_bitmap_region`, `init`, `metadata_bytes`),
`kernel/linker.ld`.

## Buddy allocator

Orders 0–24 are tracked (order 24 is 64 GiB).  The contiguous API is capped at
`MAX_CONTIG_PAGES = 65536` pages (256 MiB, order 16); larger blocks make
splitting cheap.  `alloc_page()` pops the current CPU's order-0 cache; a miss
refills 32 pages from the order bitmaps under `PMM_LOCK`.  Each per-CPU cache
holds 64 pages (256 KiB); the table has 16 entries with a draining flag and
even/odd sequence counter.  `drain_caches()` is the barrier.

`alloc_page_below/above` search block-start bits inside the requested window
from the largest order down, split and republish buddies.
`alloc_contig(pages)` drains all caches, allocates `ceil(log2(pages))`, returns
the base and republishes the tail; if no single buddy block fits it falls back
to an unaligned page-by-page scan.  `alloc_contig_below(pages, limit)` is the
32-bit-DMA variant used by the RTL8139 driver: it only considers block starts
whose whole block ends below `limit` (4 GiB for that chip) and re-checks the
candidate against the recorded reserved ranges, so a DMA ring can never alias
the 16–80 MiB kernel window, the 4–16 MiB Linux window, `BootInfo`/the memory
map, the framebuffer, the PMM metadata or a runtime reservation.
`alloc_contig_aligned` asks for a
`max(pages, align)` block, so alignment normally follows from buddy
alignment; the fallback is not alignment-checked, and the heap's huge path
verifies 2 MiB identity coverage before using the result.

`free_page` claims `ALLOC -> CACHED` atomically and pushes to the local cache;
a full cache flushes all 64 pages in one batch.  `free_pages` bypasses caches
for large ranges and coalesces aligned blocks in one lock section.  A reserved
free counts `reserved_frees`; an already-free/interior page counts
`double_frees`; an out-of-range address counts `invalid_frees`.  The page is
not freed; counters are visible through `pmm::faults()` and `mem`.  A double
free remains a caller bug because the PMM has no refcount.

`FREE_PAGES` includes cached pages; cached pages stay marked used in the
bitmap so contiguous allocation cannot take them.  `stats.cached` is that
subset, `stats.free` includes it, and `stats.used = total - free` includes it.
`stats.reserved` accumulates reserved bytes, not pages.  `free_high`
recomputes free bytes at/above 8 GiB from the bitmap plus cached high pages.
Runtime `reserve()` carves pages out of free blocks and per-CPU caches; its
only runtime caller is the frame database.  Boot uses the simpler
`reserve_range`, which runs before the buddy bitmaps are built.

`pmmselftest` checks reserved refusal, cached and post-drain double-free
detection, cache accounting, every order (up to order 12 = 16 MiB required),
a 12,345-page non-power-of-two run, 2 MiB-aligned allocation, below/above
limits, contiguous reuse and final free-count restoration.  `make test` runs
it as one check; `make test-pmm` also requires four `PMMBENCH` rows and a
clean `mem`.

**Evidence:** `kernel/src/pmm.rs` (`MAX_ORDER`, `CACHE_PAGES`, `alloc_page*`,
`alloc_contig*`, `free_page`, `free_pages`, `reserve`, `self_test`, `bench`,
`stats`), `kernel/src/shell.rs`, `tests/pmm/pmm_test.py`.

## Boot and runtime reservations

The PMM starts with every page unavailable, frees `MEM_USABLE` ranges, then
reserves:

| Range | Reason |
|---|---|
| 0 – 1 MiB | BIOS data, EBDA, VGA, stage1/stage2, boot structures |
| 4 – 16 MiB | Linux low user window (ELF images at `0x400000`); no kernel object may live here |
| 16 – 80 MiB | kernel image plus the loader's 64 MiB growth reservation |
| `BootInfo` page, boot memory map | loader handoff data |
| framebuffer `pitch × height` | MMIO must never be handed out |
| PMM metadata | allocator arrays |
| frame database (runtime `reserve`) | dense per-PFN metadata |

Both loaders pass `kernel_size = 64 MiB` (`boot/stage2.S` writes `0x04000000`;
`boot/uefi/loader.c` sets `KERNEL_RESERVE`/`bi->kernel_size`), and the PMM
applies an 8 MiB floor.  The linker asserts base 16 MiB and
`__stack_top <= kernel_start + 64 MiB`.  `record_reserved` stores at most 16
ranges; boot uses seven and the frame database one, so more runtime
reservations would silently stop being refused.

The PMM metadata is placed above the full 16–80 MiB kernel window (normally
`0x5000000`), not at 32 MiB.  `find_bitmap_region` excludes both the linked
`__kernel_start..__stack_top` range and the loader's `kernel_size` reservation,
and `init` fails if the chosen metadata still intersects either.  This prevents
a larger embedded initrd/BSS (for example the Boa browser build) from being
overwritten by the bitmap, state or order bitmaps.

**Evidence:** `kernel/src/pmm.rs` (`init`, `reserve_range`,
`MAX_RESERVED_RANGES`), `kernel/src/bootinfo.rs`, `boot/stage2.S`,
`boot/uefi/loader.c`, `kernel/linker.ld`.

## Frame database

`kernel/src/frame.rs` keeps one 16-byte `FrameMeta` per managed frame,
indexed by PFN.  It replaces the sparse COW hash and removes the 128 Ki-entry
shared-page cap and global lock.

| Field | Meaning |
|---|---|
| `refs` | mapping count; `0`/`1` mean the implicit single mapping, `>= 2` is tracked |
| `flags` | `FLAG_CACHE`, `FLAG_DIRTY`, `FLAG_REMOVED` mirrors |
| `owner` | `(page-cache slot, generation)` in one word |
| `aux` | reserved for a future reverse map/LRU side table |

`ref_add`/`ref_drop` are CAS loops with no global lock.  `ref_add` moves
`0/1 -> 2`; `ref_drop` returns true when the page should be freed (at
`refs <= 1`).  `remove` clears a frame resolved without a copy; `refs()`
reports `max(1)` so an untracked frame looks single-mapped.  `pageref.rs` is a
compatibility wrapper for all COW/fork/teardown call sites.

The array is allocated from the PMM after `pmm::init`/`vmm::init_high`,
zeroed and converted to `STATE_RESERVED`.  It is not in `.bss` and does not
count against the link bound.  Size is `managed_bytes / 256`: 4 MiB at 1 GiB,
64 MiB at 16 GiB, exactly 256 MiB at 64 GiB.  The ceiling request is 65,536
pages, exactly `MAX_CONTIG_PAGES` (order 16).  If no contiguous run can be
found, `frame::init` prints a fatal message, tracking stays disabled, and
COW/fork fails its `pageref::add` check instead of corrupting memory.

Owner tags are generation-validated: slot generations are bumped on reuse and
never zero, so a stale owner cannot resolve.  `frame::stats()` scans for
diagnostics.  The boot self-test checks `refs()==1`, add to 2, drop to 1 and
removal, owner/generation round-trip and CACHE/DIRTY/REMOVED transitions.  The
database provides reference counts and owner tags, not a reverse map, so it
cannot find every PTE that maps a frame.

**Evidence:** `kernel/src/frame.rs` (`FrameMeta`, `init`, `ref_add`,
`ref_drop`, `set_owner`, `owner`, `stats`), `kernel/src/pageref.rs`,
`kernel/src/linux.rs` (`share_leaf`, `break_cow_page`).

## Kernel heap

`kernel/src/heap.rs` is layered on the PMM and serialized by one
`IrqSpinLock`; it is not an SMP allocator.

* Small objects up to 2048 bytes use eight slab caches (`16`–`2048` bytes).  A
  slab is a 4 KiB page with a 32-byte header and a linked freelist; the fast
  path is a freelist pop.  A full slab triggers a partial-slab scan and then a
  new PMM page.
* Large objects get contiguous PMM pages via `alloc_contig` with a 64-byte
  inline header (magic, size, page count, PA), capped at 256 MiB.
* At and above `HUGE_ALLOC_THRESHOLD` (2 MiB) the allocator first tries a
  2 MiB-aligned run via `alloc_contig_aligned(pages, 512)` and verifies 2 MiB
  identity leaves.  Metadata lives in a 64-entry tracker (1.5 KiB), so the
  pointer is the run base and a 64 MiB request occupies exactly 32 huge pages.
  Any failure falls back to the inline-header 4 KiB-run path.
* `kfree` identifies the path from slab magic and the preceding large header,
  rejecting misaligned pointers, double frees and stale headers.  `krealloc`
  grows by allocate-copy-free and never shrinks in place.
* `KernelAllocator` refuses alignment > 16 because slab objects are 16-byte
  aligned; larger alignment must use the PMM/page APIs.
* `heap::stress(32)` runs at boot and in `selftest`: allocate 64 mixed blocks,
  pattern them, verify and free the even slots, free the odd slots, and repeat
  for 32 rounds.

There are no per-CPU caches, slab reclaim, compaction or fragmentation policy
beyond the buddy allocator.

### VFS node cache

`kernel/src/vfs.rs` owns the node cache, a flat `Node` array allocated through
`kmalloc`.  Each `Node` is 632 bytes (`NAME_MAX = 256` — 255 usable name bytes
plus NUL, a 260-byte cached `PosixAcl`, links and metadata), and the array
starts at `NODE_CAPACITY_INITIAL = 1024` entries (632 KiB).  It doubles when
full, up to
`MAX_NODES = 262,144` entries (2^18, 158 MiB) — the size the old fixed table
reserved eagerly for 1024 entries is now the *initial* allocation, and the
ceiling is only paid when that many nodes are concurrently live.

Growth is a single `kmalloc` of the larger array, a `copy_nonoverlapping` of
the live range, and one store to republish the base pointer; it happens under
an `IrqSpinLock` while the caller already holds whatever VFS serialization the
operation needs.  Because indices, `used` flags and generations are copied
verbatim, an open file description still resolves to the same node after a
doubling; `make test-vfs-dynamic --phase growth` re-reads through a descriptor
held across 1024 → 8192 entries to prove it.  A failed allocation returns `ENOSPC` with the old table
fully intact.  The superseded array is not freed, because unlocked readers load
`NODES_PTR` without a generation to validate; growth is geometric and capped,
so the retained total is bounded by roughly twice the ceiling in the worst
case and is normally one or two doublings.

`NODES_USED` is an exact live-slot counter maintained by `alloc_node` and
`free_slot`, so the reserve check is O(1) and `mem` can report usage without
scanning a quarter-million entries.  `mount::mem_statfs` reports the live
capacity (not the ceiling) as the in-memory filesystem's size, so `df /`
never advertises memory the cache has not reserved.

The mount table is separate: `mount::MAX_MOUNTS = 64` fixed `Mount` records
(~264 bytes each, 16.5 KiB) in one heap allocation, because a mount is a
long-lived filesystem instance rather than a cache entry.

**Evidence:** `kernel/src/heap.rs` (`CACHE_SIZES`, `alloc_huge`,
`alloc_large_4k`, `kmalloc`, `kfree`, `KernelAllocator`, `stress`),
`kernel/src/vfs.rs` (`NODE_CAPACITY_INITIAL`, `MAX_NODES`, `node_table_grow`,
`node_table_reserve`, `free_slot`, `count_nodes`), `kernel/src/mount.rs`
(`MAX_MOUNTS`, `mem_statfs`),
`kernel/src/main.rs`, `kernel/src/shell.rs`.

## Kernel virtual map and address-space protection

| Kernel PML4 entry | Range | Contents |
|---|---|---|
| `PML4[0]` | 0 – 512 GiB | identity: PDPT → low 8 × 2 MiB PDs, high 56 × 1 GiB or 2 MiB leaves |
| `PML4[256]` | `0xFFFF_8000_0000_0000` … | kernel stacks, 64 KiB per task, 128 slots, guard page |
| device windows | `0xFFFF_C100_0000_0000` … | MMIO (xHCI BAR0 etc.), uncached |

`vmm::init` enables `EFER.NXE`, `CR4.PGE`, `CR4.SMEP`, `CR4.SMAP` and
`CR0.WP` when available, then loads CR3.  PCID tagging is enabled with
PCID+INVPCID; the scheduler assigns one PCID per address space and shares it
across `CLONE_VM` siblings.  Kernel-stack mappings are visible through every
Linux PML4, so `map_page` also invalidates the kernel PCID when a user context
is current.

`map_page`/`unmap_page` walk four levels, allocate intermediate tables via
`|| pmm::alloc_zeroed_page()`, and refuse to split huge leaves.  `walk` and
`translate` are read-only; `flush_page` is `invlpg` and `flush_tlb` reloads
CR3.

Each Linux task gets a fresh PML4: 0–4 MiB supervisor 2 MiB identity (NX);
4–16 MiB six private 4 KiB tables with U/S for low ELF images; 16 MiB–1 GiB
supervisor identity (NX) except the kernel image/stack range split into 4 KiB
pages (text RX, rodata R+NX, data/BSS/stack RW+NX); 1–64 GiB supervisor 1 GiB
identity (NX); `PML4[256]` shared stacks.  No kernel page is `USER`.  The low
window deliberately does not copy the kernel PML4's huge 4–16 MiB identity
page, which is why each task gets private low page tables.

**Evidence:** `kernel/src/vmm.rs` (`init`, `init_high`, `map_page`,
`unmap_page`, `walk`), `kernel/src/linux.rs` (`build_low_pml4`,
`destroy_low_address_space`), `kernel/src/smp.rs`.

## Kernel task stacks and the stack budget

Every native and Linux task runs on a 64 KiB slot in the `PML4[256]` window:
the lowest 4 KiB page is an unmapped guard and the upper 60 KiB are usable.
`kernel/src/kstack.rs` paints the usable region with an address-dependent
pattern when a slot is handed out, scans for the lowest differing word when
the task is reaped (or on demand), and keeps per-slot and global high-water
marks.  The shell `stack [reset|mark LABEL|trace on|off]` command prints the
meter, the live table and the most recent exit samples.  A reset repaints only
the region below the current `%rsp`, so a reported number includes the shell's
own command frames; it is an absolute depth from `kstack_top`, not a delta.

Two gates keep the budget honest.  `make check-stack` (part of `make test`)
runs `prototypes/analyze_kernel.py gate`, which sums every `sub rsp` on the
deepest direct-call chain from task entry points (shell, netd, kernel workers,
native/Linux syscall dispatch and IRQ dispatch) and fails above
`STACK_BUDGET` (48 KiB, 80% of the usable stack).  The estimator is
conservative in one direction (it counts mutually exclusive branches) and
incomplete in another (indirect calls, tail calls and IRQ nesting are not
modelled), which is why the hard limit is not the slot size.  `make
test-stack` is the measured counterpart: it boots the BIOS image, resets the
shell stack and drives the snapshot-mount, `mount(2)`, `ps` and IPv4-fragment
paths.  On the reference build the worst static task chain is 35,552 B and
the measured peaks are 5,088 B shell baseline, 11,080 B `ps` shell path,
29,192 B snapshot mount, 10,632 B shell `mount(2)` result mark and 14,184 B
IPv4-fragment self-test; the highest live task sample is 16,504 B (netd).
The reaped `ps` child used 2,248 B and the reaped `mount(2)` child 16,712 B.
Repeat runs vary by a few hundred bytes with scheduler/serial timing; the
numbers above are one full passing `make test-stack` transcript.  The guard
page remains the hard fault barrier; a path that overruns the usable 60 KiB
traps there instead of corrupting the next slot.

The boot stack used by `_start`/`kernel_main` is a separate 512 KiB stack and
is deliberately not painted or charged to this budget.

**Evidence:** `kernel/src/kstack.rs`, `kernel/src/sched.rs`
(`alloc_kstack`, `finalize_reap`, `kstack_rows`), `tests/stack/`,
`prototypes/analyze_kernel.py`, `Makefile` (`check-stack`, `test-stack`).

## Native versus Linux user memory

| Property | Native ABI | Linux ABI |
|---|---|---|
| User base | 1 TiB (`USER_BASE`) | low window 4–16 MiB; high arena 64–127 TiB |
| Per-process extent | 64 MiB (`USER_LIMIT`) | high arena `HIGH_START..HIGH_END` |
| Stack | 2 MiB below 30 MiB | 2 MiB near the top of user space, randomized by ASLR M1 |
| `mmap` | 32–64 MiB, eager, **first-fit into freed holes** | high arena, randomized start, demand-paged |
| Page fault | no user demand path; faults become signals | `handle_user_page_fault` backs or COWs |
| Fork/COW | no COW fork | 4 KiB COW `fork` |
| File mapping | `SYS_MMAP_FD` maps eagerly | lazy through the page cache |

The native `SYS_MMAP`/`SYS_MMAP_FD` arena is not a bump pointer.  Each task
owns a `Task.mmap_used` occupancy bitmap with one bit per 4 KiB page over
`USER_MMAP_BASE .. USER_MMAP_LIMIT` (8191 pages in 128 words).  An allocation
rounds its length to pages and first-fits that many clear bits, starting at
`mmap_next` and wrapping once; `munmap` clears the bits for the range it
unmapped, so unmapped virtual address space is reusable.  `mmap_next` is only
a search hint.  `exec` zeroes the bitmap, `fork` copies it (the child's COW
mappings are private), and native threads share the leader's copy through
`mm_task()`.  `SYS_MMAP_INFO` (108) exposes `{used, free, total}` granules so
a leak of this class is observable.

Consequences worth knowing: a native process can now run an unbounded number
of map/unmap cycles at any sizes, and a whole-arena allocation succeeds after
arbitrary churn because first fit coalesces by construction (it only needs one
contiguous run of clear bits).  A native fault still cannot reach the Linux
demand path: `handle_user_page_fault` rejects `Task.abi != ABI_LINUX` and the
IDT delivers a signal.  `mmap_lazy` is the one demand-zero native variant
(page tables only, first touch materialises a frame).  Native layout is in
[SYSCALL_ABI.md](SYSCALL_ABI.md); Linux contract in [LINUX_ABI.md](LINUX_ABI.md).

**Evidence:** `kernel/src/user.rs` (`USER_BASE`, `USER_LIMIT`,
`USER_MMAP_BASE`, `mmap_arena_alloc`, `mmap_arena_release`,
`mmap_arena_usage`), `kernel/src/syscall.rs` (`sys_mmap_inner`,
`sys_mmap_fd`, `sys_munmap`, `sys_mmap_info`), `kernel/src/sched.rs`
(`Task.mmap_used`), `kernel/src/idt.rs`, `kernel/src/linux.rs`;
`tests/mm/arena_test.py` and `tests/desktop/launcher_cycles_test.py` are the
gates.

## Linux address spaces and VMAs

Each Linux address space (one per PML4; `CLONE_VM` threads share it) owns a
heap-backed, sorted, non-overlapping `Vec<Vma>`.  The per-process limit is
`VMA_MAX_PER_SPACE = 65530`, the scale of Linux's `vm.max_map_count`; there is
no machine-wide 4096-entry table.  Allocation is fallible, so heap exhaustion
or the cap fails `mmap`/`fork` with ENOMEM rather than aborting the kernel.

| VMA kind | Backing |
|---|---|
| `VMA_ANON` | zero-filled demand pages |
| `VMA_ANON_SHARED` | eager shared-anonymous pages, refcounted with `REF` |
| `VMA_FILE` | mounted file pages through the page cache (`shared` bit distinct) |
| `VMA_MEMFD` | memfd object pages, re-read on fault |
| `VMA_URING` | `io_uring` ring/SQE pages owned by the ring |

`/proc/self/maps` is generated from this table plus the `[stack]` line glibc
needs.  `/proc/self/statm` reports `size` as VMA bytes/4 KiB and `rss` as
present user pages; the rest is zero.  Mappings live in the low image window
`0x0040_0000..0x0100_0000`, the high arena
`0x4000_0000_0000..0x7f00_0000_0000`, and a 2 MiB stack mapping in the last
1 GiB below `0x8000_0000_0000`. ASLR M1 randomizes the stack base, the initial
high-arena cursor, the PIE bias and the `ld.so` base; `ADDR_NO_RANDOMIZE`
restores the fixed pre-ASLR values.  `munmap` outside them is rejected; `mprotect` accepts any
range below `0x8000_0000_0000` but only rewrites user PTEs or VMA-backed
ranges, returning ENOMEM for a page with neither.

| Mapping | Limit |
|---|---|
| private anonymous, readable/writable | 16 GiB per mapping |
| `PROT_NONE` private anonymous | 64 GiB per mapping |
| mounted-file mapping | `MMAP_MAX` = 256 MiB per mapping |
| VMA count | 65,530 per address space |
| `brk` | `0xDFF000` (`LD_BASE - 0x1000`) |

The 64 GiB `PROT_NONE` limit is metadata-only; no PTE or page table is
created.  `MAP_FIXED` is honored in the low/high windows and syncs dirty shared
cache pages before replacing.

**Evidence:** `kernel/src/linux.rs` (`VMA_*`, `VMA_MAX_PER_SPACE`,
`VmaSpace`, `vma_find`, `vma_add`, `vma_remove_range`, `vma_clone`,
`sys_mmap_inner`), `kernel/src/procfs.rs`.

## Demand paging (Linux ABI)

`mmap(MAP_PRIVATE|MAP_ANONYMOUS)` without `MAP_POPULATE` records a VMA and maps
no pages.  `handle_user_page_fault` rejects non-Linux tasks and faults without
U/S, finds the VMA, rejects a write to a non-writable VMA and a fetch from a
non-executable VMA, then handles a present write fault through
`break_cow_page`.  For an absent PTE in a cacheable file VMA it installs the
cache page with `CACHE`, plus `COW` for a private writable mapping or
`SHARED|WRITE` for a writable shared mapping.  Otherwise it allocates a zeroed
page, reads file/memfd bytes if needed, and installs it with VMA permissions.
A `PROT_NONE` reservation is rejected instead of silently backed.

Linux exec ASLR M1 selects a randomized stack mapping base, high-mmap
cursor, PIE/`ET_DYN` bias and `ld.so` base within the bounds described in
`LINUX_ABI.md`; the pages and VMA machinery below are unchanged. Pages are
always 4 KiB; there are no user huge leaves or THP.  Mounted-file
mappings are lazy for private and shared mappings; `MAP_POPULATE` makes them
resident.  `memfd` mappings re-read the memfd object; `MAP_SHARED` anonymous
memory is eager and refcounted because there is no shared-anonymous pager.

`mincore` walks PTEs and reports `1` for present pages, so untouched
reservations and swapped-out pages are non-resident.  `madvise(MADV_DONTNEED)`
on a private VMA unmaps and releases COW/REF/cache references (and a swap
slot), so the next touch is zero or re-reads the file; a shared cache mapping
is left alone (Linux does not evict a shared file page on `MADV_DONTNEED`
either).  `madvise(MADV_REMOVE)` on a `MAP_SHARED` file mapping zeroes
`[start, end)` through the VFS write path and drops the range's PTEs and cache
references, so the bytes read as zeros and the range is non-resident
afterwards; FFS2 has no sparse block deallocation, so the blocks are not
reclaimed on disk.  Anonymous, private and shared-anonymous mappings are
refused (`EINVAL`/`EACCES`, matching Linux on 7.0 for anonymous and private
file maps), and a hole in the range is `ENOMEM`.  `MADV_PAGEOUT` moves private
anonymous pages into the active swap area now; the demand-fault path also
reclaims below the PMM watermark.  The ELF loader is eager (whole-file read
plus copied `PT_LOAD`), so large executables are not demand-mapped.

**Evidence:** `kernel/src/linux.rs` (`handle_user_page_fault`,
`fault_in_page`, `vma_read_page`, `install_fault_page`,
`map_file_cache_page`), `tests/linux/demand_mmap.c`, `tests/linux/high_mmap.c`.

## munmap, mprotect, mremap, mincore, mlock, madvise

| Operation | Behavior |
|---|---|
| `munmap` | syncs dirty shared cache pages, unmaps with ownership-aware release, removes/splits VMAs; double `munmap` is a no-op |
| `mprotect` | rewrites VMA permissions and present PTE `WRITE`/`NX`; never allocates absent pages; private cache pages stay `COW` read-only, shared cache pages become writable and dirty |
| `mremap` shrink / grow | shrink releases the tail and trims the VMA; grow-in-place extends only the exact VMA and leaves the tail absent (zero for anon, file-backed for `VMA_FILE`/`VMA_MEMFD`); non-VMA stack/brk grows eagerly |
| `mremap` move | installs the destination VMA before moving PTEs, moves present PTEs without copying or changing COW/REF/cache counts, and releases `MREMAP_FIXED` replacements |
| `mremap` restrictions | `MREMAP_DONTUNMAP`, present `SHARED`/`HUGE` leaves, growing `VMA_ANON_SHARED`, and overlap are rejected |
| `mincore` | one byte per page from a PTE walk, batched in 512-byte user copies |
| `mlock`/`mlock2`/`mlockall` | advisory: validates range/flags and returns 0; no page is pinned because there is no reclaim |
| `munlock` | validates the range and returns 0 |
| `madvise(NORMAL/RANDOM/SEQUENTIAL)` | sets/clears `VMA_RA_*` flags on every overlapping VMA (whole VMA) |
| `madvise(WILLNEED)` | batch-fills backing ranges in 512-page chunks; never faults |
| `madvise(DONTNEED/FREE)` | discards private pages, zeroes shared-anonymous pages in place, no-ops shared cache PTEs, zeroes legacy stack/brk pages in place |
| `madvise(REMOVE)` | shared file mappings only: zeroes `[start, end)` through the VFS write path and drops the range's PTEs/cache references, so the range reads as zeros and is non-resident afterwards. Anonymous (`EINVAL`), private file (`EACCES`) and holes (`ENOMEM`) match Linux 7.0; `MAP_SHARED|MAP_ANONYMOUS` is `EINVAL` here because this kernel has no shmem pager to discard from (Linux succeeds there). FFS2 has no sparse block deallocation, so the bytes are zeroed but blocks are **not** reclaimed on disk |
| other `madvise` | known-harmless set returns 0; unknown values `EINVAL` |

`brk` is eager: growth maps zeroed pages and records a writable `VMA_ANON`;
shrink unmaps and releases.  The upper bound is `0xDFF000`, one page below
`ld.so` at `0xE00000`.  `PROT_NONE` is enforced only on absent pages: x86-64
PTEs have no read-disable bit and present pages are not parked behind a
not-present PTE plus side table, so a present `PROT_NONE` page can still be
read; writes and fetches are blocked.

**Evidence:** `kernel/src/linux.rs` (`sys_munmap`, `sys_mprotect_inner`,
`sys_mremap`, `sys_mincore`, `sys_mlock*`, `sys_madvise`),
`tests/linux/mm_probe.c`, `tests/linux/demand_mmap.c`,
`tests/linux/mprotect_probe.c`.

## COW fork and page ownership

`fork` does not deep-copy private user pages.  `clone_user_pages` walks the
parent's present leaves and `share_leaf` applies ownership rules:

* `CACHE` leaf: `pagecache_hold` adds one reference and the child maps the
  same page with the same flags; private COW stays COW, shared writable stays
  shared.
* `SHARED` leaf (memfd/file/DRM): map the same page, no COW, no teardown free.
* `REF` leaf (`MAP_SHARED|MAP_ANONYMOUS`): map the same writable page and add
  one page-ref reference; writes are visible both ways.
* `COW` leaf: add one reference and map the same read-only page.
* unique private leaf: add a reference, map the child read-only with `COW`,
  then clear `WRITE` and set `COW` on the parent.  The parent changes only
  after the child mapping succeeds, so a failed fork leaves it coherent.
* 2 MiB user huge leaves (not produced by the loader) are deep-copied page by
  page.

Software PTE bits are `SHARED = 1<<9`, `COW = 1<<10`, `REF = 1<<11` and
`CACHE = 1<<52`.  `break_cow_page` copies a cache page into a new private page
and drops the cache reference; for a COW page with one reference it removes the
frame entry and sets `WRITE`, otherwise it copies 4 KiB, drops one reference
and installs the copy.  `release_user_page` checks `CACHE`, then `SHARED`, then
`COW/REF`, so cache pages return to the cache, object pages are never freed,
and refcounted private pages free on the last reference.

Teardown (`destroy_low_address_space`, `munmap`, `MAP_FIXED` replacement,
`madvise`, `mremap` tails) uses the same path.  Linux address-space destruction
also frees private page-table pages (including 4 KiB kernel-image tables), the
VMA vector, VMA_URING/io_uring references and memfd mappings.  `MmRef` counts
one reference per task that can still enter the PML4; the last frees it.

COW is safe in the single-BSP model: threads sharing a PML4 share a PCID, the
parent PTE is made read-only and invalidated on the one CPU, and the child gets
a fresh PML4/PCID.  `exec` destroys the old space and releases every COW
reference.  Kernel identity, stacks and MMIO are never `USER`, COW'd or freed.

**Evidence:** `kernel/src/linux.rs` (`share_leaf`, `clone_user_pages`,
`break_cow_page`, `release_user_page`, `destroy_low_address_space`),
`kernel/src/frame.rs`, `tests/linux/cow_fork.c`, `tests/linux/vma_fork.c`.

## Swap and anonymous reclaim

`kernel/src/swap.rs` implements a real swap area on one or more regular
FerrumFS2 files (up to four live areas).  The file is reserved as
`EXTENT_UNWRITTEN` extents in one FFS2 transaction; generic reads of the file
therefore return zeroes and never verify a block checksum, while the swap path
writes the physical 4 KiB blocks directly through the block layer.  A
per-page filesystem COW transaction is impossible here: reclaim runs on the
page-fault path and must not allocate metadata or take the mount lock.

Layout: logical block 0 is a header (`FSWAP001`, version, 4 KiB page size,
slot count, UUID, CRC32C), logical blocks 1..N are page slots.  `swapon`
validates the header, creates/sizes a missing or empty file to a bounded
default, refuses a second activation with `EBUSY` and a file with written
extents with `EINVAL`.  `swapoff` first brings every entry back in, then
zeroes every data slot with 64 KiB writes and flushes the volume; on
allocation failure it restores the active state and returns `ENOMEM`.

A swapped PTE is **not present** and carries `vmm::SWAP` (bit 56), a 32-bit
slot number in bits 12..43, a 4-bit area number in bits 44..47, and the
page's write/NX permission.  Demand-zero (`ZERO`), guard (`GUARD`), COW,
CACHE and SHARED markers cannot be confused with it.  Only uniquely-owned
private pages (`pageref::refs <= 1`, no CACHE/SHARED/REF) are reclaimed, so a
slot has exactly one PTE owner; `madvise(MADV_PAGEOUT)` walks a range and the
fault-pressure gate reclaims 64-page batches below `total/32` free memory.
`fork` swaps the parent's entries back in before cloning, then uses the
existing COW/share path; `munmap`, `MADV_DONTNEED`, `exec`, exit and
`process_mrelease` release the slot; `mremap` swaps the source back in before
moving PTEs.  `swap_in` consults the live VMA for protection, so an
`mprotect` applied while a page was out takes effect on the first touch.

`/proc/swaps` lists live areas, `/proc/meminfo` reports real
`SwapTotal`/`SwapFree`, `/proc/<pid>/status` reports `VmSwap`, `smaps`/rollup
report per-VMA `Swap`/`SwapPss`, and `/proc/vmstat` reports `pswpin`/
`pswpout`.  The VFS refuses write/truncate/unlink/rename of an active swap
file and umount of its mount.

Limits: no swap partition/direct block-device area, no swap readahead, no
swap cache, no shared-anonymous or shared-COW swap reference count (fork
swaps in instead of cloning swap entries), no THP swap, no `mlock` pinning
against reclaim, and no hibernation.  The gate is a 320 MiB TCG guest with a
192 MiB FFS2 area allocating `RAM + 48 MiB`; it verifies every byte after
swap-in, forks a parent with live swap entries, and checks the second-process
zero view.  The recorded run (`build/swap-test.log`) reached
`VmSwap=175,800 kB`, `smaps Swap=175,796 kB`, `/proc/swaps Used=175,788 kB`
and `SwapFree=20,772 kB`, with `pswpin=145,935` / `pswpout=189,161`, then
swapped off and created a fresh default-sized area.  See `make test-swap`.

## File-backed page cache

`kernel/src/vfs.rs` keeps one bounded global cache for mounted filesystems,
keyed by `(mount_id, mount_generation, file_id, 4 KiB page index)`.  The mount
generation changes whenever a mount slot is reused, so a remount cannot serve
stale pages.  memfs/initrd nodes are not cached; their data already lives in
RAM.

| Item | Value |
|---|---:|
| hash slots / capacity | 65,536 slots / runtime `clamp(usable_ram_pages / 8, 8192, 49152)` pages = 32–192 MiB |
| entry | 40 bytes: key, PA, refs, tick, state/flags |
| metadata | 2.5 MiB entry table, 128 KiB generations, 256 KiB PA hints (2.9 MiB `.bss`) plus 512 KiB `.data` for two u32 LRU arrays |
| allocation / eviction | PMM pages on fill; intrusive LRU tail, clean unreferenced first, then reverse-map reclaim of clean mapped pages |

The bound is derived at `vfs::init` from `pmm::stats().total`:
`clamp(usable_ram_pages / 8, 8192, 49152)`.  The floor is the old fixed
32 MiB; the ceiling is 192 MiB (49,152 pages, still below the 65,536-slot
hash's 75% load and the 16-bit frame-owner slot tag).  Observed capacities:
512 MiB BIOS 16,367 pages (63.9 MiB), 1 GiB BIOS 32,751 (127.9 MiB), 1 GiB
UEFI 29,107 (113.7 MiB; firmware leaves less usable RAM) and 2 GiB BIOS
49,152 (192 MiB).  `/proc/pagecache` reports the live `capacity_pages`; boot
prints `pagecache: capacity ...`.  The hash is sized for the ceiling (50%
maximum load), so a boot-time resize cannot fail.

A cache page that is still mapped by a Linux task has `refs > 0` and is not a
normal eviction candidate.  If the LRU has no clean unreferenced page,
`pagecache_get_page_sized` calls the reverse-map callback installed by
`linux::init`: the Linux VMA walk clears every user PTE naming one of up to
256 clean cache pages and drops the mapping reference, after which the LRU
can evict them.  Only clean, non-removed pages are offered, so a later fault
re-reads the same `(mount, file, page)` identity and `MAP_SHARED` coherence is
preserved.  Dirty pages stay pinned for msync/writeback; the reclaim path does
not silently discard them.  This is what keeps a shared file fault from
turning into SIGSEGV when the cache is full of mapped file pages.

`tests/linux/pagecache_probe.c` validates the formula
(`PC-CAPACITY-OK`), fills `capacity + 16 MiB` sparse pages
(`PC-EVICT-OK`, `resident <= capacity`) and reloads evicted pages
(`PC-RELOAD-OK`).  `make test-pagecache-bench` runs a 96 MiB sequential and
a 16,384-read random 4 KiB A/B against the fixed 32 MiB baseline on the
same 1 GiB guest: sequential pass-2/3 disk fills and evictions fall
**24,575/24,576 -> 0/0**; random last-pass misses fall **10,931 -> 0**
(14,506 -> 12,701 ms; pass-2/3 average 14.6 -> 12.0 s, with 12% candidate
run-to-run variation).  Sequential wall time is flat, so no sequential
speedup is claimed: the measured win is eliminated re-reads.  Plain LRU is
still scan-hostile for cyclic working sets larger than the bound; there is
bounded FFS2-file swap and anonymous reclaim but no swap partition/readahead,
no dirty-page writeback daemon, THP or physical-
hardware claim.

Each cached page is a PMM page owned by the cache; `refs` counts live mappings
plus transient copy pins, and entries with `refs != 0` are never evicted.
`CACHE` is bit 52 in the software range.  The frame `owner` tag stores
`(slot, generation)`, making a PA lookup O(1) with the PA hint as a bounded
fallback.  Insert bumps the generation and sets `FLAG_CACHE`; dirty, sync,
invalidate and truncate mirror `FLAG_DIRTY`/`FLAG_REMOVED`.  Hits/pins move the
slot to the LRU head; a page invalidated while mapped is marked `REMOVED` and
freed by the last `pagecache_put`.

| Mapping | PTE flags | Write fault |
|---|---|---|
| private file, read-only VMA | `CACHE` | `SIGSEGV` |
| private file, writable VMA | `CACHE` + `COW`, read-only | private copy, clear `CACHE`/`COW` |
| `MAP_SHARED` read-only | `CACHE` + `SHARED` | `SIGSEGV` |
| `MAP_SHARED` writable | `CACHE` + `SHARED` + `WRITE` | no fault; entry dirtied when mapped |

`fork` handles `CACHE` first: the child gets the same page and one cache
reference.  `mremap` moves `CACHE` PTEs without changing the reference count
but rejects present `SHARED` leaves.  A miss fills from `mount::read_at`
without `PC_LOCK`, rechecks the mount generation and inserts.  Bytes beyond
EOF in a page are zero, a page past EOF is a zero page, and a mapping larger
than the file is allowed; this is a documented choice, not Linux `SIGBUS`.

Invalidation: shrink truncate drops pages at/after the new EOF and zeroes the
EOF tail; unlink drops the inode's pages; rename drops source and replaced
destination; write/pwrite drops the node's pages; munmap/MAP_FIXED/msync write
back dirty shared pages in range; umount drops the whole mount generation;
teardown drops one reference per PTE.

Writeback is synchronous on `msync` and `munmap`; `msync` ignores flags, so
`MS_ASYNC` behaves like `MS_SYNC`, and `munmap` only counts a failed write.
Dirty pages are never evicted; there is no writeback daemon, dirty throttling
or extra journal interaction.  The FAT32 whole-file fallback is implemented
but not exercised by the gate.  Without rmap, a live PTE keeps old bytes after
truncate/unlink/write; only a new fault sees new content, and a `MAP_SHARED`
`write(2)` does not update the live mapping.

`/proc/pagecache` reports capacity/resident/dirty/removed pages, mapped refs,
hits, misses, readahead, evictions, invalidations, writebacks and write errors.
`resident_pages` includes removed-but-mapped entries; the file is generated at
read time, not stored as a live sequence file.

**Evidence:** `kernel/src/vfs.rs` (`PcEntry`, `pc_insert_locked`,
`pc_evict_locked`, `pagecache_get_page_sized`, `pagecache_readahead`,
`pagecache_hold`, `pagecache_put`, `pagecache_sync_pa`,
`pagecache_invalidate_node`, `pagecache_truncate_node`,
`pagecache_drop_mount`, `pagecache_stats`), `kernel/src/linux.rs`,
`kernel/src/procfs.rs`, `tests/linux/pagecache_probe.c`.

## Readahead, fault-around and prefetch

Readahead is split between the per-open-file read path and the per-VMA mmap
fault path.  Both serve the requested page first and only then issue
speculative I/O.

`OpenFile.ra` is a `RaState` equivalent to Linux `file_ra_state`: window
`start`, `size`, `async_size`, per-file cap, AIMD misses/hits, hint flags and
previous position.  `dup`/`fork` share the open file description, so they
share the window.  `read_at_ra` drives it only for mounted regular files;
memfs/initrd reads clear it, and internal `vfs::read_at` reads issue no
speculative I/O.  The next window fires at `start + size - async_size`.
`get_init_ra_size` uses 4x when the request is at most max/32, 2x when at
most max/4, else the cap; `get_next_ra_size` grows 4x below max/16, 2x to
max/2, then the cap.  Default cap is 64 pages (256 KiB), minimum 2.  A window
that cannot be admitted counts as a miss; two misses halve the per-file cap,
eight clean windows double it.  Windows grow from the reader's current page,
not the old end, so a warm stream is not mistaken for a seek.

`pagecache_readahead` finds missing runs up to 64 pages, allocates one
contiguous PMM run when possible, reads it with one `mount::read_at`, verifies
the generation and inserts pages unreferenced (evict-first).  A failed
allocation or batch read falls back to one-page fills.  It returns `(inserted,
attempted)` for AIMD, never pins, and never holds `PC_LOCK` across I/O.

`FAULT_AROUND_PAGES = 16` (64 KiB).  After the faulting page is served,
`fault_around_file` maps cached pages in the aligned cluster clamped to the VMA
and EOF and batch-reads a cold cluster before mapping the new pages.  It never
delays the fault and skips pages outside the VMA.  `MADV_RANDOM` disables
cluster I/O but still maps cached pages; `MADV_SEQUENTIAL` bypasses the miss
threshold; `MADV_NORMAL` clears both.  A per-address-space `mmap_miss` counter
increments on a cold cluster, decrements when the next fault is within 16
pages, and above `MMAP_LOTSAMISS = 100` cold clusters stop.  Shared writable
mappings are excluded: with no hardware dirty bit, mapping a speculative
cluster would dirty unwritten pages and make `msync` leave dirty pages outside
its range.

| Call | Behavior |
|---|---|
| `readahead(fd, off, count)` | batch-fills up to 1,024 pages in 512-page chunks; `EINVAL` non-regular, `ESTALE` reused node, `EBADF` write-only |
| `fadvise64(NORMAL/RANDOM/SEQUENTIAL)` | clears, disables, or marks sequential speculation |
| `fadvise64(WILLNEED)` | batch-fills in 512-page chunks |
| `fadvise64(DONTNEED)` | drops clean unreferenced pages, capped at 8,192 |
| `fadvise64(NOREUSE)` | accepted no-op |
| `madvise(MADV_WILLNEED)` | batch-fills overlapping VMA backing ranges |
| `MAP_POPULATE` | file mappings batch-fill in 2 MiB chunks and map every page; anonymous maps become eager |

Advice applies to the whole VMA.  `Fs2::read_cached` coalesces contiguous
4 KiB blocks from adjacent extents into 64 KiB runs (`READ_BATCH_BLOCKS = 16`)
fetched with one `read_block_range`, then verifies block CRC32C and extent
checksums.  ATA, virtio and AHCI issue multi-sector commands (one command per
FFS2 block or 64 KiB window); NVMe issues one command per contiguous run,
bounded by MDTS and its DMA window.  `MOUNT_LOCK` is still held across I/O;
batching reduces calls and commands, not lock scope.  Readahead is synchronous:
off the requested page's path, but not overlapped with computation; no
completion-based block layer, async pipeline, dynamic cache, large folios or
swap readahead.

**Evidence:** `kernel/src/fdtable.rs` (`RaState`), `kernel/src/vfs.rs`
(`get_init_ra_size`, `pagecache_ra_after_read`, `read_at_ra`,
`pagecache_readahead`), `kernel/src/linux.rs` (`fault_around_file`,
`sys_fadvise`, `sys_readahead`), `kernel/src/ffs2.rs`,
`tests/perf/readahead_probe.c`.

## Measured effects

The only committed allocator A/B result set is
`tests/pmm/results/buddy-vs-bitmap/`.  It boots the same 1024 MiB QEMU TCG
guest, FFS2 image and loaders with a bitmap baseline and buddy candidate, and
runs the same `pmmbench 5` plus the 64 GiB `PROT_NONE` lazy-reservation probe.
The harness reruns the pair when TSC calibrations differ by more than 10%;
this run used one attempt: baseline 2.509 GHz, candidate 2.513 GHz, drift 0.2%.

| Workload | Baseline ns/op | Buddy ns/op | Baseline / buddy |
|---|---:|---:|---:|
| `alloc_page` + `free_page` | 304.8 | 298.0 | 1.02x |
| 256-page alloc/free batch | 306.1 | 731.4 | 0.42x |
| `alloc_contig(1024)` = 4 MiB | 82,312.1 | 16,538.8 | 4.98x |
| `alloc_contig(16384)` = 64 MiB | 1,313,972.6 | 241,285.8 | 5.45x |
| 64 GiB `PROT_NONE` lazy reserve | 12,909.5 | 12,569.0 | 1.03x |
| 4 KiB `PROT_NONE` control | 1,597.4 | 1,431.8 | 1.12x |

Single-page allocation is at parity; no single-page speedup is claimed.
Contiguous allocation is about 5x faster because buddy split/coalesce replaces
a bitmap run scan.  The 256-page batch is 2.4x slower: 64 pages fit the cache
and the overflow is flushed and coalesced page by page.  A larger cache would
hide that but strand more memory per CPU.  The 64 GiB `PROT_NONE` result is
unchanged within noise because the allocator change does not touch VMA
metadata.

The demand, COW and page-cache gates measure PMM free bytes via `sysinfo(2)`
and fail on a wrong delta rather than printing a score: a 16 MiB anonymous
`mmap` uses no PMM bytes, touching consumes the touched size, a COW child uses
one copy of the written region, and fork/exit cycles return to the starting
count.  Raw logs are under `build/` and not committed.

The readahead runner injects nine distinct 1 MiB files into a copy of the FFS2
image, boots candidate and optional baseline on the same image, and compares
cold 4 KiB/64 KiB/1 MiB reads, a warm read, plain/`MADV_WILLNEED`/
`MADV_RANDOM`/`MADV_SEQUENTIAL` mmaps, all fadvise advices, `readahead(2)` and
a readahead-then-`pread` case.  It fails on a missing `RA-PROBE-OK` marker or
nonzero probe failures, and does not call a ratio a speedup unless both boots
ran the same workload with `fails=0`.  No result directory is committed, so no
timing ratio is asserted.  The structural effect is fault-count reduction:
fault-around maps a 16-page cluster, turning 256 faults/MiB into about 16
passes on a cached stream.  The probe's `minflt` is not evidence because guest
`getrusage` reports zero minor faults.

**Evidence:** `tests/pmm/results/buddy-vs-bitmap/{summary.md,summary.json}`,
`tests/pmm/pmm_ab.py`, `tests/perf/readahead_bench.py`,
`tests/perf/readahead_probe.c`, `tests/linux/{demand_mmap,cow_fork,pagecache_probe}.c`.

## Observability

| Interface | Contents |
|---|---|
| shell `mem` / `free` | PMM totals, free above 8 GiB, reserved/managed/cap bytes, bitmap, metadata, cached bytes, refused/double/invalid free counters, heap/cache rows |
| shell `memtest <MiB>` | allocates/writes/verifies/frees 1–16,384 MiB, including high pages; reports leaks |
| shell `pmmselftest` / `pmmbench` | allocator self-test and four TSC rows |
| `/proc/meminfo` | `MemTotal`, `MemFree`, `MemAvailable`, `Cached`, real `SwapTotal`/`SwapFree` |
| `/proc/swaps` | live file areas (`Filename`, `file`, 1 KiB `Size`/`Used`, priority) |
| `/proc/<pid>/status`, `smaps` | live `VmSwap`, per-VMA `Swap`/`SwapPss` |
| `/proc/pagecache` | live cache counters |
| `/proc/self/maps`, `/proc/self/statm` | VMA ranges and page counts |

`/proc/meminfo` does not report the 32 MiB cache as `Cached`, nor page tables or
slab pages, so `MemFree = MemAvailable` includes evictable cache pages.  Use
`/proc/pagecache` and `mem` for real counters.

**Evidence:** `kernel/src/shell.rs`, `kernel/src/procfs.rs`
(`emit_meminfo`, `emit_pagecache`, `emit_statm`, `emit_maps`).

## Tests and gates

| Target | What it proves |
|---|---|
| `make test` | harness selftest, static task-stack gate, plus BIOS/UEFI suites; kernel `selftest` includes heap stress and the PMM self-test |
| `make check-stack` | static conservative task-stack chain from task entry points, <= 48 KiB |
| `make test-stack` | runtime painted high-water meter on the BIOS image (mount/`mount(2)`/`ps`/IPv4 fragments) |
| `make test-pmm` | boots BIOS, runs `mem`, `pmmselftest`, `pmmbench 3`; requires PASS, >=15 checks, zero failures, four `PMMBENCH` rows, allocator metadata, no refused/double free |
| `make test-pmm-ab` | matched baseline/candidate `pmmbench 5` and 64 GiB `PROT_NONE` probe; requires `PMM_BASELINE_KERNEL` |
| `make test-linux` | `mmprobe`, `demand-mmap`, `cow-fork`, `vma-fork`, page-cache phases 1/2, high mmap, glibc and the wider ABI matrix |
| `make test-swap` | 320 MiB BIOS guest, 192 MiB FFS2 area, RAM+48 MiB anon mapping, PAGEOUT + pressure reclaim, every byte verified, fork with live swap entries, cross-process zero view, `/proc` and swapoff |
| `make test-threads` | glibc pthread clone/TLS/futex/condvar; shared address-space lifetime, not COW |
| `make test-fs` | FFS2/FAT32 VFS; page-cache integration is in `test-linux` |
| `tests/perf/readahead_bench.py` | read/mmap/fadvise probe, candidate versus baseline; opt-in |

Memory markers in the Linux ABI gate: `DEMAND-*`, `COW-WRITE-OK`,
`COW-EXIT-FREE-OK`, `COW-MEMFD-SHARED-OK`, `COW-ANON-SHARED-OK`,
`COW-LAZY-FORK-OK`, `COW-CYCLES-OK`, `COW-FORK-OK`, `VMA-MAPS-OK`,
`VMA-COW-OK`, `VMA-UNMAP-OK`, `VMA-CYCLES-OK`, `VMA-LEAK-OK`, `VMA-FORK-OK`,
and the `PC-*` page-cache markers (`PC-EVICT-OK` checks the 8,192-page bound).

`vma_fork.c` creates 6,000 one-page and 600 two-page `MAP_FIXED` mappings,
splits every two-page region with `mprotect` (7,200 live VMAs), forks and
COW-writes the set, unmaps every range, then runs 12 fork/exit cycles with a
2 MiB free-memory tolerance.  `pagecache_probe.c` maps a 64 MiB file, checks
laziness/mincore/sharing/COW, extends 8 MiB past EOF, forks over 64 touched
pages, truncates a separate 8 MiB file to 4 MiB, checks `msync` writeback, then
reads about 35 MiB (1 MiB + 34 MiB) sequentially to fill the 32 MiB cache and
force clean eviction; phase 2 unmounts/remounts and checks no stale page
survives.

**Evidence:** `Makefile`, `tests/pmm/{pmm_test,pmm_ab}.py`,
`tests/linux/abi_test.py`, `tests/linux/vma_fork.c`,
`tests/linux/pagecache_probe.c`.

## Limits and honest gaps

* **Bounded swap, no OOM killer.**  Up to four FFS2-file areas; touched
  anonymous pages can be reclaimed, but a failing allocation still returns
  ENOMEM (or the fault is SIGSEGV) rather than invoking an OOM killer.  No
  swap partition, swap readahead/cache, THP swap or hibernation.
* **No general reverse map for file truncate/unlink/write.**  Swap has a
  bounded PTE walk of every live Linux address space, and the page cache has
  its clean-mapped-page callback, but a live file mapping still keeps old
  bytes after `truncate`/`unlink`/`write(2)` until unfaulted.  Fork of a
  swapped-out parent first swaps it back in rather than cloning swap entries.
* **No dirty-page writeback daemon.**  Dirty shared pages are written only by
  explicit `msync`/`munmap`; dirty pages are never evicted; `MS_ASYNC` is
  synchronous; no dirty throttling.
* **No shared-anonymous pager.**  `MAP_SHARED|MAP_ANONYMOUS` is eager and
  refcounted; no shmem object, so it cannot grow lazily or outlive mappings.
* **No THP or user huge leaves, sparse hole punching, `MREMAP_DONTUNMAP` or
  page-cache large folios.**  Pages are 4 KiB in PMM, page cache and PTE
  paths; a 2 MiB user leaf would be deep-copied, not COW'd.  `userfaultfd` is
  a bounded missing-mode subset (private anonymous ranges only, bounded
  range/event/waiter tables, 60 s fault-wait bound); it has no write-protect,
  minor-fault, poison, move or continue modes, no fork/remap/remove/unmap
  events and no kernel-fault interception.
  `MADV_REMOVE` zeroes the range through the VFS write path rather than
  deallocating blocks, because FFS2 has no sparse extent removal; it also
  refuses `MAP_SHARED|MAP_ANONYMOUS`, which Linux accepts only because it has a
  shmem pager.
* **No NUMA, memory hotplug, memory cgroups, per-mount limits, quotas or
  `posix_fadvise` policy beyond the advices above.**
* **Runtime-sized 32–192 MiB cache and 256 KiB readahead cap.**  The cache is
  sized from usable RAM (see the table above); readahead is synchronous with no
  block-layer async completion.
* **Eager ELF loader.**  Executables are capped at 8 MiB, read into a heap
  `Vec`, and copied per `PT_LOAD`; only a second exec benefits from the cache.
* **Native tasks have no demand paging or COW fork.**  Native image/mmap is
  eager, 64 MiB, with a 2 MiB stack.
* **`PROT_NONE` is enforced only on absent pages.**  Present pages cannot be
  read-protected by x86-64 PTEs and are not parked behind a side table.
* **`mlock` is advisory; `mincore` reports PTE presence, not cache residency.**
  Clean mapped cache pages can be reclaimed by the reverse-map pass; `mlock`
  does not pin them.
* **Shared writable file pages are dirtied when mapped** (no hardware dirty
  bit); fault-around is disabled for them, and `msync` ignores flags.
* **File mappings larger than the file read zero past EOF, not `SIGBUS`.**
  Page-cache coherency is also bounded by no-rmap: a `write(2)` to a mapped
  file does not update live mappings; only new faults see new data.
* **PMM has no per-page refcount.**  Reserved/double frees are counted and
  refused, but freeing a mapped page is a caller bug.
* **Contiguous alignment is not guaranteed under fragmentation.**  The aligned
  API's page-by-page fallback is not alignment-checked; the huge heap path
  validates and falls back.
* **PMM metadata placement assumptions.**  First-fit excludes the linked
  kernel/stack range and the loader's 16–80 MiB reservation, but does not
  enforce an 8 GiB bound before `init_high`; an unusual memory map can still
  put the arrays above the low identity map's first 8 GiB.
* **Frame database can be disabled** if its contiguous metadata run cannot be
  allocated; COW/fork then fails rather than corrupting.
* **Heap limits.**  One global lock, no per-CPU caches/slab reclaim/compaction,
  alignment > 16 refused, large/huge allocations capped by `MAX_CONTIG_PAGES`
  (256 MiB) and contiguous PMM availability.
* **`/proc/meminfo` is incomplete:** `Slab`, `PageTables`, `Writeback` and
  `SwapCached` are zero; `MemFree` includes cached pages; `SwapTotal`/
  `SwapFree` are live.
* **No physical-hardware validation and no Firefox/Zen parity.**  All evidence
  is QEMU TCG; no `/dev/kvm` here, and no claim about real DRAM, IOMMU,
  DMA/cache coherency, ECC or firmware.  Demand paging and COW remove two
  memory blockers only; see [COMPAT.md](COMPAT.md) and [ROADMAP.md](ROADMAP.md).

**Evidence:** `kernel/src/linux.rs` (`sys_mmap_inner`, `sys_mremap`,
`sys_madvise`, `sys_mlock*`, `read_vfs_file`, `handle_user_page_fault`),
`kernel/src/{vfs,pmm,heap,procfs}.rs`.
