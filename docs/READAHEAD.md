# Readahead and fault-around implementation

Status: **P0 (read/mmap correctness and batching) and P1 (hints and
metadata) are implemented and boot-tested. P2 (async completion, dynamic
cache, large folios, swap readahead) is not implemented.**  This document
records the code that landed, its tunables, the exact test commands, and the
measured results.

Design and literature survey: [`PREFETCHING.md`](PREFETCHING.md).
Page-cache contract: [`PAGE_CACHE.md`](PAGE_CACHE.md).

## What changed

### `read()` — serve first, adaptive lookahead second

- `OpenFile` now carries a `RaState` (`kernel/src/fdtable.rs`) shared by
  `dup`/`fork` like the file offset: current window, async marker, previous
  read position, per-file cap, AIMD counters and `RA_F_RANDOM`/
  `RA_F_SEQUENTIAL` flags.
- `vfs::read_at_cached_inner` fills and copies the requested pages before any
  lookahead.  The old path prefetched three pages *before* serving the first
  page and repeated that for a warm read; that pessimization is gone.
- `vfs::read_at_ra` drives Linux-style windows:
  `get_init_ra_size` (4x up to max/32, 2x up to max/4, then the cap) and
  `get_next_ra_size` (4x below max/16, 2x to max/2, then the cap).  A window
  fires at `start + size - async_size`, so a sequential stream grows without
  paying lookahead on every 4 KiB chunk.
- Default cap: 64 pages (256 KiB), minimum 2 pages.  The page cache is a fixed
  32 MiB, so this deliberately stays below the 1-4 MiB windows that need the
  dynamic cache.
- AIMD guard: a window that cannot be admitted (cache full of referenced or
  dirty pages) halves the per-file cap; eight clean sequential windows grow it
  back.  This is the FerrumOS addition described in the research document.
- Native `read` (`kernel/src/syscall.rs`) uses the same state; kernel-internal
  reads (`vfs::read_at`) pass no state and issue no speculative I/O.

### `pagecache_readahead()` — batch fill

`vfs::pagecache_readahead(idx, first_page, pages, file_size)`:

- finds missing runs up to 64 pages, allocates one physically contiguous PMM
  run, reads the run with one `mount::read_at`, zero-fills and verifies the
  mount generation, then inserts each page unreferenced (evict-first);
- falls back to one-page fills when the contiguous allocation or the batch
  read fails;
- returns `(inserted, attempted)` for the AIMD guard;
- never pins a prefetched page and never holds `PC_LOCK` across I/O.

`MAP_POPULATE` uses the same primitive in 2 MiB batches instead of one cache
fill and one mount call per 4 KiB page.  `readahead(2)`,
`fadvise(FADV_WILLNEED)` and `madvise(MADV_WILLNEED)` use 512-page (2 MiB)
chunks.

### `mmap` — 16-page fault-around

- File read faults still serve the requested page first, then
  `fault_around_file` maps already-cached pages in the 16-page (64 KiB)
  cluster aligned around the fault.
- If the cluster is cold, one batch read fills it; `MADV_RANDOM` disables the
  I/O but still maps cached pages, `MADV_SEQUENTIAL` bypasses the per-mm miss
  threshold, and `MADV_NORMAL` clears both.
- The per-address-space `mmap_miss` counter increments on a cold cluster and
  decrements on a sequential one.  A sequential stream is recognized when the
  next fault is within 16 pages of the previous one, because fault-around maps
  the whole cluster; without that rule a sequential mmap would be mistaken for
  a random one after 100 clusters.
- Clusters are clamped to the VMA and EOF and are only installed for file
  VMAs using the page cache.  A failed cluster page is skipped; the fault
  itself already succeeded.

### Hints

| Call | Behavior |
|---|---|
| `readahead(fd, off, count)` | batch-fills the range in 2 MiB chunks; returns 0, `EINVAL` for non-regular files, `ESTALE` for a reused node |
| `fadvise64(fd, off, len, NORMAL)` | clears random/sequential flags |
| `fadvise64(..., RANDOM)` | disables speculative reads for the description |
| `fadvise64(..., SEQUENTIAL)` | marks the description sequential |
| `fadvise64(..., WILLNEED)` | batch-fills the range |
| `fadvise64(..., DONTNEED)` | drops only clean, unreferenced pages in the range |
| `fadvise64(..., NOREUSE)` | accepted no-op |
| `madvise(MADV_NORMAL/RANDOM/SEQUENTIAL)` | updates the overlapping VMAs' advice flags |
| `madvise(MADV_WILLNEED)` | batch-fills the backing file ranges of overlapping VMAs |
| `madvise(MADV_DONTNEED/FREE)` | existing discard path (unchanged) |

Advice applies to the whole overlapping VMA rather than splitting it: advice
is advisory and a split for a hint costs more than the coarse flag.

### FFS2 / block batch I/O

- `ffs2_core::block::BlockDevice` gained `read_block_range` with a per-block
  default.  `Ffs2Dev` overrides it with one `VolumeDevice::read_sectors` call.
- `Fs2::read_cached` coalesces physically contiguous 4 KiB blocks from
  adjacent extents into 64 KiB (`READ_BATCH_BLOCKS = 16`) runs, fetches each
  run with one `read_block_range`, then still verifies every 4 KiB block's
  CRC32C and the single-block extent checksum before copying.
- The block layer already batches ATA PIO and virtio-blk multi-sector reads;
  AHCI batches up to one page; NVMe still falls back to per-sector commands
  for runs larger than its current PRP path.  This change therefore reduces
  device commands on the default ATA `/disk` path and on virtio, not just page
  cache fills.

## Tunables

| Constant | Value | Where |
|---|---:|---|
| `PC_RA_DEFAULT_MAX` | 64 pages (256 KiB) | `kernel/src/vfs.rs` |
| `PC_RA_MIN` | 2 pages | `kernel/src/vfs.rs` |
| `PC_RA_BATCH_PAGES` | 64 pages | `kernel/src/vfs.rs` |
| `FAULT_AROUND_PAGES` | 16 pages (64 KiB) | `kernel/src/linux.rs` |
| `MMAP_LOTSAMISS` | 100 cold clusters | `kernel/src/linux.rs` |
| `READ_BATCH_BLOCKS` | 16 blocks (64 KiB) | `kernel/src/ffs2.rs` |

## Tests

Probe: `tests/perf/readahead_probe.c` (static Linux-ABI C).  It reads nine
distinct pre-injected 1 MiB files so every first pass is cold, then prints
`RA ...` lines and `RA-PROBE-OK fails=N`.

Runner: `tests/perf/readahead_bench.py`.  It injects the probe and data into a
copy of `build/ffs2.img`, builds BIOS disks for a candidate and an optional
baseline kernel, boots both on the same files, parses the `RA` lines and
prints medians/ratios.  It fails on a missing marker or a nonzero probe count.

```sh
python3 tests/perf/readahead_bench.py \
    --candidate-kernel build/kernel.bin \
    --baseline-kernel /path/to/baseline-kernel.bin \
    --rounds 2
```

The probe checks: cold 4 KiB/64 KiB/1 MiB sequential reads, a warm 4 KiB
control, cold private mmap with plain/`MADV_WILLNEED`/`MADV_RANDOM`/
`MADV_SEQUENTIAL`, `readahead(2)`, all fadvise advices, and a readahead-then-
pread benefit case.

## Measured result

Two interleaved rounds on the shared 4-vCPU TCG host (2026-11-24), candidate
vs the pre-change kernel, same image and probe, `fails=0` on every boot:

| Case | Candidate | Baseline | Ratio (base/cand) |
|---|---:|---:|---:|
| private mmap, plain | 17 ms | 259 ms | **15.24x** |
| private mmap, `MADV_SEQUENTIAL` | 17 ms | 251.5 ms | **14.79x** |
| private mmap, `MADV_WILLNEED` | 16.5 ms | 256.5 ms | **15.55x** |
| private mmap, `MADV_RANDOM` (control) | 252.5 ms | 253.5 ms | 1.00x |
| cold 4 KiB `read` | 152 ms | 260.5 ms | **1.71x** |
| cold 64 KiB `read` | 17 ms | 16 ms | 0.94x (1 ms noise) |
| cold 1 MiB `read` | 17 ms | 16 ms | 0.94x (1 ms noise) |
| warm 4 KiB `read` | 133 ms | 127.5 ms | 0.96x (parity) |

The strong, repeatable effect is fault-around: 256 page faults become ~16
per MiB cluster.  The first version advanced the readahead window to the old
window end while the reader was still at the async marker, so the next page
looked like a seek and reset the state; the warm 4 KiB control regressed to
0.75x.  The window now grows from the reader's current page, and the control
is back to parity (0.96x).  The 64 KiB/1 MiB read numbers are within the 1 ms
guest clock/host-noise band and do not show the 2-5x target; the I/O is not
the dominant cost in this TCG probe.

Hint returns on the candidate: `readahead=0`, `seq/rnd/will/dont=0`; the
baseline returned `readahead=-1/ENOSYS` for the same probe, which is expected
because this branch adds the dispatch.

No `minflt` claim: the guest `getrusage` path reports zero minor faults, so
the probe's `minflt=0` is a gap in rusage, not evidence.  The mmap timing and
the 16-page mapping pass are the observable result.

## Honest gaps / P2

- **No asynchronous block completion.**  Readahead is synchronous when it
  fires; it is off the first requested page's path, but it does not overlap
  device I/O with computation.  The marker/async pipeline needs a completion-
  based block layer.
- **No dynamic page cache.**  The cache is still 32 MiB; windows are capped at
  256 KiB and `FADV_DONTNEED` only drops clean, unmapped pages.
- **No large folios/THP.**  The page cache, PMM and PTE paths are 4 KiB.
- **No swap/rmap readahead.**  Swap does not exist yet; `docs/FRAME_DB.md`
  Phase 4 rmap must precede any swap readahead claim.
- **FFS2 batching is bounded at 64 KiB.**  NVMe large runs still fall back to
  per-sector commands; AHCI is bounded by its current one-page bounce path.
  `MOUNT_LOCK` is still held across the filesystem I/O (the FS object is
  `&mut` inside the mount table); the batch reduces the number of calls but
  does not drop the lock.
- **No block-command counters.**  The docs ask for command/byte counts, but
  the kernel does not expose them yet; only time and the probe markers are
  measured here.
- **`mmap_miss` is per address space**, not per file, and advice applies to
  whole VMAs (no split).  `mmap_miss` is not exposed to `/proc`.
- **ELF/loader and metadata prefetch** are not yet wired: the loader still
  reads its segments through `vfs::read_at` without an explicit batch call.
  FFS2 B-tree nodes and directory reads rely on the ordinary page cache.
- **No app-launch/SysMain or learned prefetch** and no browser/package-manager
  hint integration; those are P2/P3.

## Non-claims

TCG only, no KVM or physical-hardware numbers.  No Firefox/Zen startup,
`cp`/`tar` or browser claim.  No claim that the native ABI beats Linux here.
The mmap win is a fault-count reduction on the same workload; the read wins
are modest and the 64 KiB/1 MiB cases are within the clock-noise band.
