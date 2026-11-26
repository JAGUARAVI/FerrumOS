//! Physical page allocator: order-based buddy allocator + per-CPU caches.
//!
//! The allocator maintains the boot-time allocation bitmap (one bit per 4 KiB
//! page) because `bitmap_phys`/`bitmap_bytes`, the boot logs and the
//! high-memory accounting expose it.  Single-page allocation, however, no
//! longer scans it: free memory is tracked in per-order block-start bitmaps,
//! with a small per-CPU order-0 cache in front.
//!
//! Metadata layout (reserved contiguously at boot, below 8 GiB so it is
//! addressable before `vmm::init_high`):
//!
//! * allocation bitmap: one bit per managed page (2 MiB at 64 GiB),
//! * state: one byte per managed page (16 MiB at 64 GiB) recording
//!   `FREE(order)`, `INTERIOR`, `CACHED`, `RESERVED` or `ALLOC`,
//! * order bitmaps: one bit per possible block start at each order
//!   (~4 MiB total at 64 GiB).
//!
//! The order bitmaps make every free block a directly testable bit, so
//! coalescing/splitting is O(1) and no metadata is stored in free pages.  That
//! matters at boot: free blocks above 8 GiB are created before
//! `vmm::init_high` installs the high identity map, so the allocator must not
//! touch them.
//!
//! The 4..16 MiB Linux window, the kernel image window, the low 1 MiB, the
//! BootInfo/memmap pages, the framebuffer and this metadata are reserved
//! exactly as before.  `free_page` on any of them is counted and refused
//! instead of silently doing nothing.
//!
//! See `docs/MEMORY.md` for the design, invariants, self-tests and A/B results.

use crate::bootinfo::BootInfo;
use crate::sync::IrqSpinLock;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};

pub const PAGE: u64 = 4096;
/// Design ceiling for managed / identity-mapped physical memory.  Must match
/// `vmm::PHYS_MAX`.
pub const MAX_PHYS: u64 = 64 * 1024 * 1024 * 1024;
/// Physical memory below 8 GiB is mapped with 2 MiB pages and always managed.
/// Must match `vmm::LOW_MAP_END`.
pub const LOW_MEM_END: u64 = 8 * 1024 * 1024 * 1024;

extern "C" {
    static __kernel_start: u8;
    static __stack_top: u8;
}

/// The linked kernel image, BSS and boot stack.  The boot loader reports only
/// the file size, so the linker symbols are authoritative for the range that
/// PMM metadata must never overwrite.
fn kernel_reserved_range() -> (u64, u64) {
    let start = core::ptr::addr_of!(__kernel_start) as u64;
    let stack_top = core::ptr::addr_of!(__stack_top) as u64;
    (start, stack_top.max(start))
}

/// Preferred metadata placement: above the Linux low window (4..16 MiB) and
/// preferably clear of the linked kernel/stack.  `find_bitmap_region` also
/// rejects any overlap with the actual `__kernel_start..__stack_top` range.
const BITMAP_PREFERRED_PHYS: u64 = 32 * 1024 * 1024;
/// Hard minimum for the metadata if a small machine has no run at 32 MiB.
/// 16 MiB is the first page above the Linux low window.
const BITMAP_MIN_PHYS: u64 = 16 * 1024 * 1024;
/// Upper bound on the number of distinct reserved ranges `free_pages` refuses
/// to hand back to the allocator.  Boot records one per reservation (low 1 MiB,
/// kernel window, Linux 4..16 MiB window, BootInfo, memmap, framebuffer, PMM
/// metadata) and the frame database adds one at runtime, so 64 leaves ample
/// headroom at 16 bytes per entry.  Overflow is fail-safe: see
/// `RESERVED_OVERFLOW`.
const MAX_RESERVED_RANGES: usize = 64;
/// MEM_USABLE ranges captured at init.  Used to reject an ACPI-reported MMIO
/// page (IOAPIC) that actually falls inside RAM.  Real E820 maps commonly have
/// 6..12 usable entries out of 15..40 total; server firmware with hotplug or
/// NVDIMM can exceed that, so this is generous and overflow is fail-safe.
const MAX_USABLE_RANGES: usize = 64;
/// Largest single contiguous request, in pages (256 MiB).  This is the frame
/// database's metadata request at the 64 GiB ceiling.
pub const MAX_CONTIG_PAGES: usize = 65536;

/// Buddy orders 0..=24 cover a single 64 GiB block at the design ceiling.
/// The contiguous-allocation API is still capped at 256 MiB by
/// `MAX_CONTIG_PAGES`; larger free blocks only make splitting cheap.
const MAX_ORDER: usize = 24;
const MAX_CACHES: usize = 16;
/// Per-CPU order-0 cache depth.  Bounded so a CPU that frees one page in a
/// loop cannot strand a large amount of memory outside the global lists.
const CACHE_PAGES: usize = 64;
/// Pages allocated from the buddy lists in one cache refill.
const CACHE_REFILL: usize = 32;

/// `state` byte values.  Values 0..=MAX_ORDER are valid free-block orders.
const STATE_ALLOC: u8 = 0xff;
const STATE_INTERIOR: u8 = 0xfe;
const STATE_CACHED: u8 = 0xfd;
const STATE_RESERVED: u8 = 0xfc;

static PMM_LOCK: IrqSpinLock = IrqSpinLock::new();
static HINT: AtomicU64 = AtomicU64::new(0);
static FREE_PAGES: AtomicU64 = AtomicU64::new(0);
static TOTAL_USABLE: AtomicU64 = AtomicU64::new(0);
static RESERVED_BYTES: AtomicU64 = AtomicU64::new(0);
static INITIALIZED: AtomicU64 = AtomicU64::new(0);
/// Physical address of the allocation bitmap (identity mapped).
static BITMAP_PA: AtomicU64 = AtomicU64::new(0);
static BITMAP_WORDS: AtomicU64 = AtomicU64::new(0);
/// Physical address of the per-page state bytes (identity mapped).
static STATE_PA: AtomicU64 = AtomicU64::new(0);
/// Physical addresses of the per-order block-start bitmaps (identity mapped).
static ORDER_PA: [AtomicU64; MAX_ORDER + 1] =
    [const { AtomicU64::new(0) }; MAX_ORDER + 1];
/// Total bytes reserved for bitmap + state + order bitmaps.
static META_BYTES: AtomicU64 = AtomicU64::new(0);
/// Highest managed physical address, page aligned.
static MANAGED_BYTES: AtomicU64 = AtomicU64::new(0);

static DOUBLE_FREES: AtomicU64 = AtomicU64::new(0);
static RESERVED_FREES: AtomicU64 = AtomicU64::new(0);
static INVALID_FREES: AtomicU64 = AtomicU64::new(0);

/// Rotating start bit per order, so a dense order-0 bitmap is not rescanned
/// from bit zero on every allocation.
static ORDER_HINT: [AtomicU64; MAX_ORDER + 1] =
    [const { AtomicU64::new(0) }; MAX_ORDER + 1];
/// Number of live block-start bits per order.  Zero lets allocation skip an
/// order without scanning its (possibly sparse) bitmap.
static ORDER_COUNT: [AtomicU64; MAX_ORDER + 1] =
    [const { AtomicU64::new(0) }; MAX_ORDER + 1];

struct CpuCache {
    /// Set by a remote drain while it waits for the owning CPU's in-flight
    /// fast path to finish.  Fast paths that observe it fall back to the
    /// global allocator instead of touching the cache.
    draining: AtomicBool,
    /// Single-writer sequence for the cache ring.  The owning CPU bumps it
    /// before/after a fast path; a drain requires a stable even value after
    /// setting `draining`.
    seq: AtomicU64,
    /// Cached page indices.  Bytes are only meaningful below `count`.
    pages: [AtomicU64; CACHE_PAGES],
    count: AtomicU32,
}

impl CpuCache {
    const fn new() -> Self {
        Self {
            draining: AtomicBool::new(false),
            seq: AtomicU64::new(0),
            pages: [const { AtomicU64::new(0) }; CACHE_PAGES],
            count: AtomicU32::new(0),
        }
    }
}

static CACHES: [CpuCache; MAX_CACHES] = [const { CpuCache::new() }; MAX_CACHES];

static mut RESERVED_RANGES: [(u64, u64); MAX_RESERVED_RANGES] =
    [(0, 0); MAX_RESERVED_RANGES];
static RESERVED_COUNT: AtomicU64 = AtomicU64::new(0);
/// Set when a reservation could not be recorded.  Every contiguity check then
/// refuses, because no block can be proven free of reserved pages.
static RESERVED_OVERFLOW: AtomicU64 = AtomicU64::new(0);
static mut USABLE_RANGES: [(u64, u64); MAX_USABLE_RANGES] =
    [(0, 0); MAX_USABLE_RANGES];
static USABLE_RANGE_COUNT: AtomicU64 = AtomicU64::new(0);
/// Set when a MEM_USABLE entry could not be recorded.  `overlaps_usable` then
/// answers `true`, so firmware MMIO is never placed where RAM might be.
static USABLE_OVERFLOW: AtomicU64 = AtomicU64::new(0);

#[inline]
fn bitmap() -> (*mut u64, usize) {
    (
        BITMAP_PA.load(Ordering::Relaxed) as *mut u64,
        BITMAP_WORDS.load(Ordering::Relaxed) as usize,
    )
}

#[inline]
fn state_base() -> *mut u8 {
    STATE_PA.load(Ordering::Relaxed) as *mut u8
}

#[inline]
fn order_ptr(order: usize) -> *mut u64 {
    ORDER_PA[order].load(Ordering::Relaxed) as *mut u64
}

#[inline]
#[allow(dead_code)]
fn managed_pages() -> usize {
    (MANAGED_BYTES.load(Ordering::Relaxed) / PAGE) as usize
}

#[inline]
fn max_page_index() -> usize {
    (MANAGED_BYTES.load(Ordering::Relaxed) / PAGE) as usize
}

/// Number of possible block starts at `order`.
#[inline]
fn order_bits(order: usize) -> usize {
    max_page_index() >> order
}

#[inline]
unsafe fn bit_used(bm: *const u64, idx: usize) -> bool {
    (core::ptr::read(bm.add(idx / 64)) >> (idx % 64)) & 1 != 0
}

#[inline]
unsafe fn set_used(bm: *mut u64, idx: usize) {
    let w = bm.add(idx / 64);
    core::ptr::write(w, core::ptr::read(w) | (1u64 << (idx % 64)));
}

#[inline]
unsafe fn set_free(bm: *mut u64, idx: usize) {
    let w = bm.add(idx / 64);
    core::ptr::write(w, core::ptr::read(w) & !(1u64 << (idx % 64)));
}

/// Set or clear a whole page range in the allocation bitmap.
unsafe fn bitmap_set_range(bm: *mut u64, start: usize, pages: usize, used: bool) {
    if pages == 0 {
        return;
    }
    let end = start + pages;
    let mut idx = start;
    while idx < end && idx % 64 != 0 {
        if used {
            set_used(bm, idx);
        } else {
            set_free(bm, idx);
        }
        idx += 1;
    }
    while idx + 64 <= end {
        core::ptr::write(bm.add(idx / 64), if used { !0u64 } else { 0 });
        idx += 64;
    }
    while idx < end {
        if used {
            set_used(bm, idx);
        } else {
            set_free(bm, idx);
        }
        idx += 1;
    }
}

#[inline]
unsafe fn state_get(idx: usize) -> u8 {
    (*(state_base().add(idx) as *const AtomicU8)).load(Ordering::Relaxed)
}

#[inline]
unsafe fn state_set(idx: usize, value: u8) {
    (*(state_base().add(idx) as *const AtomicU8)).store(value, Ordering::Relaxed);
}

#[inline]
unsafe fn state_cas(idx: usize, old: u8, new: u8) -> bool {
    (*(state_base().add(idx) as *const AtomicU8))
        .compare_exchange(old, new, Ordering::AcqRel, Ordering::Relaxed)
        .is_ok()
}

#[inline]
unsafe fn obit_get(order: usize, bit: usize) -> bool {
    let ptr = order_ptr(order) as *const u64;
    (core::ptr::read(ptr.add(bit / 64)) >> (bit % 64)) & 1 != 0
}

#[inline]
unsafe fn obit_set(order: usize, bit: usize) {
    let ptr = order_ptr(order) as *mut u64;
    let w = ptr.add(bit / 64);
    core::ptr::write(w, core::ptr::read(w) | (1u64 << (bit % 64)));
    ORDER_COUNT[order].fetch_add(1, Ordering::Relaxed);
    let hint = ORDER_HINT[order].load(Ordering::Relaxed);
    if (bit as u64) < hint {
        ORDER_HINT[order].store(bit as u64, Ordering::Relaxed);
    }
}

#[inline]
unsafe fn obit_clear(order: usize, bit: usize) {
    let ptr = order_ptr(order) as *mut u64;
    let w = ptr.add(bit / 64);
    core::ptr::write(w, core::ptr::read(w) & !(1u64 << (bit % 64)));
    ORDER_COUNT[order].fetch_sub(1, Ordering::Relaxed);
}

/// Find a set block-start bit at or after `start`, wrapping once.
unsafe fn obit_find(order: usize, start: usize) -> Option<usize> {
    let bits = order_bits(order);
    if bits == 0 {
        return None;
    }
    let start = start % bits;
    for pass in 0..2 {
        let (lo, hi) = if pass == 0 { (start, bits) } else { (0, start) };
        if lo >= hi {
            continue;
        }
        let ptr = order_ptr(order) as *const u64;
        let mut word = lo / 64;
        let mut mask = !0u64 << (lo % 64);
        while word * 64 < hi {
            let value = core::ptr::read(ptr.add(word)) & mask;
            if value != 0 {
                let bit = word * 64 + value.trailing_zeros() as usize;
                if bit < hi {
                    return Some(bit);
                }
            }
            word += 1;
            mask = !0u64;
        }
    }
    None
}

/// Find a set block-start bit in `[lo, hi)`, without wrapping.
unsafe fn obit_find_range(order: usize, lo: usize, hi: usize) -> Option<usize> {
    let bits = order_bits(order);
    let hi = hi.min(bits);
    if lo >= hi {
        return None;
    }
    let ptr = order_ptr(order) as *const u64;
    let mut word = lo / 64;
    let mut mask = !0u64 << (lo % 64);
    while word * 64 < hi {
        let value = core::ptr::read(ptr.add(word)) & mask;
        if value != 0 {
            let bit = word * 64 + value.trailing_zeros() as usize;
            if bit < hi {
                return Some(bit);
            }
        }
        word += 1;
        mask = !0u64;
    }
    None
}

fn align_up(x: u64, a: u64) -> u64 {
    (x.saturating_add(a - 1)) & !(a - 1)
}

fn align_down(x: u64, a: u64) -> u64 {
    x & !(a - 1)
}

fn overlap(a0: u64, a1: u64, b0: u64, b1: u64) -> bool {
    a0 < b1 && b0 < a1
}

#[inline]
fn floor_log2(x: usize) -> usize {
    (usize::BITS - 1 - x.leading_zeros()) as usize
}

#[inline]
fn ceil_log2(x: usize) -> usize {
    if x <= 1 {
        0
    } else {
        floor_log2(x - 1) + 1
    }
}

/// Pick a page-aligned run of `size` bytes inside a MEM_USABLE entry at or
/// above `min_phys`.  Runs that collide with the BootInfo page, the memory map
/// or the framebuffer are skipped.  Nothing else reserved at boot lives above
/// 16 MiB.
unsafe fn find_bitmap_region(
    bi: &BootInfo,
    cap: u64,
    size: u64,
    min_phys: u64,
) -> Option<u64> {
    let bi_start = (bi as *const BootInfo as u64) & !0xfff;
    let bi_end = bi_start + PAGE;
    let map_start = bi.memmap_ptr & !0xfff;
    let map_end = align_up(
        bi.memmap_ptr
            .saturating_add(bi.memmap_count as u64 * bi.memmap_stride as u64),
        PAGE,
    );
    let (fb_start, fb_end) = if bi.fb_present != 0 && bi.fb_addr != 0 {
        let len = bi.fb_pitch as u64 * bi.fb_height as u64;
        (bi.fb_addr, bi.fb_addr.saturating_add(len))
    } else {
        (0, 0)
    };
    let (kernel_start, kernel_end) = kernel_reserved_range();
    // The loader reserves the full 64 MiB kernel window (16..80 MiB), not just
    // the linked bytes.  Metadata must not land anywhere inside it: a future
    // kernel growth would otherwise overwrite the allocator.
    let reserve_start = bi.kernel_phys;
    let reserve_end = bi
        .kernel_phys
        .saturating_add(bi.kernel_size.max(0x80_0000));

    for e in bi.memmap() {
        if e.kind != crate::bootinfo::MEM_USABLE {
            continue;
        }
        let region_end = e.base.saturating_add(e.len).min(cap);
        if region_end <= min_phys {
            continue;
        }
        let lo = align_up(e.base.max(min_phys), PAGE);
        let hi = align_down(region_end, PAGE);
        if hi <= lo || hi - lo < size {
            continue;
        }
        let mut cand = lo;
        while cand + size <= hi {
            let end = cand + size;
            let mut next = None;
            if overlap(cand, end, bi_start, bi_end) {
                next = Some(bi_end);
            }
            if overlap(cand, end, map_start, map_end) {
                next = Some(next.map_or(map_end, |n: u64| n.max(map_end)));
            }
            if overlap(cand, end, fb_start, fb_end) {
                next = Some(next.map_or(fb_end, |n: u64| n.max(fb_end)));
            }
            if overlap(cand, end, kernel_start, kernel_end) {
                next = Some(next.map_or(kernel_end, |n: u64| n.max(kernel_end)));
            }
            if overlap(cand, end, reserve_start, reserve_end) {
                next = Some(next.map_or(reserve_end, |n: u64| n.max(reserve_end)));
            }
            match next {
                None => return Some(cand),
                Some(n) => cand = align_up(n.max(cand + PAGE), PAGE),
            }
        }
    }
    None
}

/// Record a reserved range so `free_pages` refuses to release its pages.
/// Callers hold `PMM_LOCK` (or run single-threaded during init).
unsafe fn record_reserved(start: u64, end: u64) {
    let n = RESERVED_COUNT.load(Ordering::Relaxed);
    if (n as usize) < MAX_RESERVED_RANGES {
        RESERVED_RANGES[n as usize] = (start, end);
        RESERVED_COUNT.store(n + 1, Ordering::Relaxed);
    } else {
        // Overflow must never silently widen the set of pages that look free.
        // The whole point of this table is that `range_is_reserved` can veto a
        // contiguous DMA block over kernel metadata; dropping an entry would
        // hand such a block out.  Record it and make every contiguity check
        // refuse until the boot is fixed.  This is a hard internal limit, not
        // a userspace-reachable one.
        RESERVED_OVERFLOW.store(1, Ordering::Relaxed);
        crate::kprintln!(
            "pmm: reserved-range table full ({}) at [{:#x},{:#x}); contiguous allocation disabled",
            MAX_RESERVED_RANGES,
            start,
            end
        );
    }
}

/// True when any byte in `[start, end)` falls inside a recorded reserved
/// range.  The bitmap/free lists exclude those pages as well; contiguous
/// allocation consults this helper before handing out a block so the
/// kernel-window, Linux-window, BootInfo/memmap, framebuffer and PMM metadata
/// reservations are enforced through the same table.
///
/// Returns `true` on overflow: if a reservation could not be recorded, no
/// contiguous block can be proven safe.
fn range_is_reserved(start: u64, end: u64) -> bool {
    if end <= start {
        return false;
    }
    if RESERVED_OVERFLOW.load(Ordering::Relaxed) != 0 {
        return true;
    }
    let n = RESERVED_COUNT.load(Ordering::Relaxed) as usize;
    for i in 0..n {
        let (rstart, rend) = unsafe { RESERVED_RANGES[i] };
        if start < rend && rstart < end {
            return true;
        }
    }
    false
}

#[allow(dead_code)]
fn is_reserved(pa: u64) -> bool {
    range_is_reserved(pa, pa.saturating_add(1))
}

/// Boot-time reservation: only the bitmap and counters are updated.  The
/// buddy order bitmaps are built from the bitmap after every reservation, so
/// there is no free-list state to maintain here.
unsafe fn reserve_range(start: u64, end: u64) {
    let cap = MANAGED_BYTES.load(Ordering::Relaxed);
    if end <= start || start >= cap {
        return;
    }
    let end = end.min(cap);
    let (bm, _) = bitmap();
    let max_pages = managed_pages();
    let first = (start / PAGE) as usize;
    let last = ((align_up(end, PAGE) / PAGE) as usize).min(max_pages);
    let mut newly = 0u64;
    for idx in first..last {
        if !bit_used(bm, idx) {
            set_used(bm, idx);
            newly += 1;
        }
    }
    if newly > 0 {
        FREE_PAGES.fetch_sub(newly, Ordering::Relaxed);
        RESERVED_BYTES.fetch_add(newly * PAGE, Ordering::Relaxed);
    }
    record_reserved(start, end);
}

/// Publish an aligned free block whose pages are already marked free in the
/// bitmap and counted in `FREE_PAGES`, without touching the counters.
unsafe fn publish_free_block(base: usize, order: usize) {
    let size = 1usize << order;
    for i in 0..size {
        state_set(base + i, STATE_INTERIOR);
    }
    state_set(base, order as u8);
    obit_set(order, base >> order);
}

/// Decompose `[start, start+pages)` into aligned buddy blocks and publish them
/// without changing `FREE_PAGES`.  Used only while building the initial order
/// bitmaps and when carving a reserved page out of a free block.
unsafe fn publish_free_range(start: usize, pages: usize) {
    let mut idx = start;
    let mut left = pages;
    while left > 0 {
        let align_bits = if idx == 0 {
            usize::BITS as usize
        } else {
            idx.trailing_zeros() as usize
        };
        let mut order = align_bits.min(MAX_ORDER);
        while (1usize << order) > left {
            order -= 1;
        }
        publish_free_block(idx, order);
        let n = 1usize << order;
        idx += n;
        left -= n;
    }
}

/// Rebuild all buddy order bitmaps from the allocation bitmap after boot
/// reservations have been applied.
unsafe fn build_free_lists() {
    let (bm, _) = bitmap();
    let max_pages = max_page_index();
    for order in 0..=MAX_ORDER {
        let bits = order_bits(order);
        let words = (bits + 63) / 64;
        if words > 0 {
            core::ptr::write_bytes(order_ptr(order), 0, words * 8);
        }
        ORDER_HINT[order].store(0, Ordering::Relaxed);
        ORDER_COUNT[order].store(0, Ordering::Relaxed);
    }
    let mut idx = 0usize;
    while idx < max_pages {
        if bit_used(bm, idx) {
            idx += 1;
            continue;
        }
        let start = idx;
        while idx < max_pages && !bit_used(bm, idx) {
            idx += 1;
        }
        publish_free_range(start, idx - start);
    }
}

/// Split a block of `order` at `base` down to `target_order`, publishing the
/// discarded buddies.  Returns the block base (buddy splits keep the left
/// half).
unsafe fn split_block(base: usize, order: usize, target_order: usize) -> usize {
    let mut o = order;
    while o > target_order {
        o -= 1;
        let right = base + (1usize << o);
        state_set(right, o as u8);
        obit_set(o, right >> o);
        state_set(base, o as u8);
    }
    base
}

/// Split a block down to a particular page, returning the order-0 page.
unsafe fn split_to_page(base: usize, order: usize, target: usize) -> usize {
    let mut b = base;
    let mut o = order;
    while o > 0 {
        o -= 1;
        let half = 1usize << o;
        if target < b + half {
            let right = b + half;
            state_set(right, o as u8);
            obit_set(o, right >> o);
            state_set(b, o as u8);
        } else {
            state_set(b, o as u8);
            obit_set(o, b >> o);
            b += half;
            state_set(b, o as u8);
        }
    }
    b
}

/// Pop a free block of at least `order`, split it to exactly `order`, mark it
/// allocated and update the bitmap/counters.  Caller holds `PMM_LOCK`.
unsafe fn alloc_block(order: usize) -> Option<usize> {
    if order > MAX_ORDER {
        return None;
    }
    let (bm, _) = bitmap();
    for k in order..=MAX_ORDER {
        if ORDER_COUNT[k].load(Ordering::Relaxed) == 0 {
            continue;
        }
        let hint = ORDER_HINT[k].load(Ordering::Relaxed) as usize;
        if let Some(bit) = obit_find(k, hint) {
            obit_clear(k, bit);
            ORDER_HINT[k].store((bit + 1) as u64, Ordering::Relaxed);
            let base = split_block(bit << k, k, order);
            let pages = 1usize << order;
            for i in 0..pages {
                state_set(base + i, STATE_ALLOC);
            }
            bitmap_set_range(bm, base, pages, true);
            FREE_PAGES.fetch_sub(pages as u64, Ordering::Relaxed);
            return Some(base);
        }
    }
    None
}

/// Free one aligned block whose pages currently belong to the caller.
/// Coalesces with free buddies and updates the bitmap.  `count_free` is true
/// when the pages were not already counted in `FREE_PAGES` (a caller
/// allocation); it is false when moving pages that were already counted from a
/// per-CPU cache back to a buddy block.  Caller holds `PMM_LOCK`.
unsafe fn free_block(base: usize, order: usize, count_free: bool) {
    let (bm, _) = bitmap();
    let pages = 1usize << order;
    let freed = pages as u64;
    for i in 0..pages {
        state_set(base + i, STATE_INTERIOR);
    }
    let mut b = base;
    let mut o = order;
    let mut size = pages;
    while o < MAX_ORDER {
        let buddy = b ^ size;
        if buddy + size > max_page_index() || !obit_get(o, buddy >> o) {
            break;
        }
        obit_clear(o, buddy >> o);
        state_set(buddy, STATE_INTERIOR);
        state_set(b, STATE_INTERIOR);
        if buddy < b {
            b = buddy;
        }
        o += 1;
        size <<= 1;
    }
    state_set(b, o as u8);
    obit_set(o, b >> o);
    bitmap_set_range(bm, base, pages, false);
    if count_free {
        FREE_PAGES.fetch_add(freed, Ordering::Relaxed);
    }
}

/// Free a range whose pages all belong to the caller, decomposing it into
/// aligned buddy blocks first.  Caller holds `PMM_LOCK`.
unsafe fn free_range(start: usize, pages: usize) {
    let mut idx = start;
    let mut left = pages;
    while left > 0 {
        let align_bits = if idx == 0 {
            usize::BITS as usize
        } else {
            idx.trailing_zeros() as usize
        };
        let mut order = align_bits.min(MAX_ORDER);
        while (1usize << order) > left {
            order -= 1;
        }
        free_block(idx, order, true);
        let n = 1usize << order;
        idx += n;
        left -= n;
    }
}

fn cache_index() -> usize {
    crate::smp::cpu_index().min(MAX_CACHES - 1)
}

/// Enter a cache fast path on the owning CPU.  Returns the saved interrupt
/// flags and sequence token, or `None` when a remote drain has marked the
/// cache.  The caller must call `cache_leave` exactly once on `Some`.
#[inline]
unsafe fn cache_enter(cpu: usize) -> Option<(u64, u64)> {
    let flags = crate::cpu::save_and_disable();
    let c = &CACHES[cpu];
    let seq = c.seq.load(Ordering::Relaxed);
    c.seq.store(seq.wrapping_add(1), Ordering::Relaxed);
    // Load `draining` *after* publishing the odd sequence.  A drain that sets
    // it concurrently will either see the odd sequence (and wait) or this
    // fast path will see the flag and leave without touching the cache.
    if c.draining.load(Ordering::Acquire) {
        c.seq.store(seq.wrapping_add(2), Ordering::Release);
        crate::cpu::restore_flags(flags);
        return None;
    }
    Some((flags, seq))
}

#[inline]
unsafe fn cache_leave(cpu: usize, flags: u64, seq: u64) {
    CACHES[cpu]
        .seq
        .store(seq.wrapping_add(2), Ordering::Release);
    crate::cpu::restore_flags(flags);
}

/// Stop fast paths on `cpu` and wait until no writer is in flight.  Callers
/// hold `PMM_LOCK`, which also serializes this against refill/drain/remove.
unsafe fn cache_stop(cpu: usize) {
    let c = &CACHES[cpu];
    c.draining.store(true, Ordering::Release);
    loop {
        let seq = c.seq.load(Ordering::Acquire);
        if seq & 1 == 0 {
            // A fast path that loaded `draining == false` before our store but
            // has not published its odd sequence yet must publish it before it
            // reads `draining`; it will then observe true and leave without
            // modifying the cache.  A fast path that published after our
            // load leaves the sequence odd next time we look.
            return;
        }
        crate::cpu::pause();
    }
}

#[inline]
unsafe fn cache_release(cpu: usize) {
    CACHES[cpu].draining.store(false, Ordering::Release);
}

/// Pop one page from the owning CPU's cache.  The state byte and free counter
/// are updated by the caller after the cache sequence is closed.
#[inline]
fn cache_try_pop(cpu: usize) -> Option<usize> {
    unsafe {
        let (flags, seq) = cache_enter(cpu)?;
        let c = &CACHES[cpu];
        let n = c.count.load(Ordering::Relaxed) as usize;
        if n == 0 {
            cache_leave(cpu, flags, seq);
            return None;
        }
        let idx = c.pages[n - 1].load(Ordering::Relaxed) as usize;
        c.count.store((n - 1) as u32, Ordering::Relaxed);
        cache_leave(cpu, flags, seq);
        Some(idx)
    }
}

/// Move pages that were just allocated from the buddy bitmaps into this CPU's
/// cache.  Any overflow (only possible if another context filled the cache
/// while the refill was in flight) goes straight back to the buddy lists.
/// Holds `PMM_LOCK` for the insertion so it cannot race a drain/remove.
#[inline(never)]
unsafe fn cache_refill(cpu: usize) {
    let _g = PMM_LOCK.lock();
    let mut batch = [0usize; CACHE_REFILL];
    let mut n = 0usize;
    while n < batch.len() {
        match alloc_block(0) {
            Some(base) => {
                batch[n] = base;
                n += 1;
            }
            None => break,
        }
    }
    if n == 0 {
        return;
    }

    let mut overflow = [0usize; CACHE_REFILL];
    let mut overflow_n = 0usize;
    let c = &CACHES[cpu];
    cache_stop(cpu);
    let mut count = c.count.load(Ordering::Relaxed) as usize;
    for &idx in batch[..n].iter() {
        if count < CACHE_PAGES {
            state_set(idx, STATE_CACHED);
            c.pages[count].store(idx as u64, Ordering::Relaxed);
            count += 1;
            // Cached pages are free from the API's point of view even though
            // the allocation bitmap marks them used so contiguous allocation
            // cannot hand them out behind the cache's back.
            FREE_PAGES.fetch_add(1, Ordering::Relaxed);
        } else {
            overflow[overflow_n] = idx;
            overflow_n += 1;
        }
    }
    c.count.store(count as u32, Ordering::Relaxed);
    cache_release(cpu);
    for &idx in overflow[..overflow_n].iter() {
        free_block(idx, 0, true);
    }
}

/// Return `STATE_CACHED` pages to the buddy lists.  Caller has already removed
/// them from a cache (or never inserted them).  The state deliberately stays
/// CACHED until `free_block` overwrites it, so a concurrent double-free is
/// counted instead of racing us onto a free list.
unsafe fn return_cached(pages: &[usize]) {
    if pages.is_empty() {
        return;
    }
    let _g = PMM_LOCK.lock();
    for &idx in pages {
        free_block(idx, 0, false);
    }
}

/// Remove one page from whichever per-CPU cache holds it.  Caller holds
/// `PMM_LOCK`, which serializes this against refill/drain; the seqlock
/// handshake stops the owning CPU's fast path.
unsafe fn remove_cached_page_locked(idx: usize) -> bool {
    for cpu in 0..MAX_CACHES {
        let c = &CACHES[cpu];
        cache_stop(cpu);
        let n = c.count.load(Ordering::Relaxed) as usize;
        for i in 0..n {
            if c.pages[i].load(Ordering::Relaxed) as usize == idx {
                let last = c.pages[n - 1].load(Ordering::Relaxed);
                c.pages[i].store(last, Ordering::Relaxed);
                c.count.store((n - 1) as u32, Ordering::Relaxed);
                cache_release(cpu);
                return true;
            }
        }
        cache_release(cpu);
    }
    false
}

/// Drain every per-CPU cache into the global buddy lists.  Caller holds
/// `PMM_LOCK`.
unsafe fn drain_caches_locked() {
    for cpu in 0..MAX_CACHES {
        let c = &CACHES[cpu];
        cache_stop(cpu);
        let n = c.count.swap(0, Ordering::Relaxed) as usize;
        for i in 0..n {
            let idx = c.pages[i].load(Ordering::Relaxed) as usize;
            free_block(idx, 0, false);
        }
        cache_release(cpu);
    }
}

pub fn drain_caches() {
    let _g = PMM_LOCK.lock();
    unsafe { drain_caches_locked() };
}

/// Initialise the allocator from the boot memory map.
///
/// Runs after `vmm::init` (first 8 GiB identity mapped) and before
/// `vmm::init_high`: all metadata lives below 8 GiB so it is addressable while
/// the high half of the identity map is still being built, and building the
/// bitmaps does not write into free pages.
pub unsafe fn init(bi: &BootInfo) -> Result<(), &'static str> {
    // Runtime ceiling: highest usable physical address, capped at 64 GiB.
    let mut cap = 0u64;
    for e in bi.memmap() {
        if e.kind != crate::bootinfo::MEM_USABLE {
            continue;
        }
        let end = align_down(e.base.saturating_add(e.len).min(MAX_PHYS), PAGE);
        if end > cap {
            cap = end;
        }
    }
    if cap < PAGE {
        return Err("no usable physical memory");
    }
    let pages = (cap / PAGE) as usize;
    let words = (pages + 63) / 64;
    let bm_bytes = (words * 8) as u64;
    let state_off = align_up(bm_bytes, PAGE);
    let state_bytes = pages as u64;
    let order_off = align_up(state_off + state_bytes, PAGE);
    // Size the per-order block-start bitmaps: floor(pages / 2^order) bits.
    let mut off = order_off;
    for order in 0..=MAX_ORDER {
        let bits = pages >> order;
        let bits = if bits == 0 { 0 } else { bits };
        let bytes = (((bits + 63) / 64) * 8) as u64;
        ORDER_PA[order].store(0, Ordering::Relaxed);
        if bits > 0 {
            ORDER_PA[order].store(off, Ordering::Relaxed);
        }
        off += bytes;
    }
    let total = align_up(off, PAGE);
    let meta_pa = find_bitmap_region(bi, cap, total, BITMAP_PREFERRED_PHYS)
        .or_else(|| find_bitmap_region(bi, cap, total, BITMAP_MIN_PHYS))
        .ok_or("no space for the PMM metadata")?;
    let (k_start, k_end) = kernel_reserved_range();
    let actual_end = bi.kernel_phys.saturating_add(k_end.saturating_sub(k_start));
    let reserve_end = bi
        .kernel_phys
        .saturating_add(bi.kernel_size.max(0x80_0000));
    if overlap(meta_pa, meta_pa + total, bi.kernel_phys, actual_end.max(reserve_end)) {
        return Err("PMM metadata overlaps the kernel image/stack");
    }

    // Everything is initially unavailable; usable memory is then freed.
    core::ptr::write_bytes(meta_pa as *mut u8, 0, total as usize);
    core::ptr::write_bytes(meta_pa as *mut u8, 0xff, words * 8);
    core::ptr::write_bytes(
        (meta_pa + state_off) as *mut u8,
        STATE_RESERVED,
        pages,
    );
    BITMAP_PA.store(meta_pa, Ordering::Relaxed);
    BITMAP_WORDS.store(words as u64, Ordering::Relaxed);
    STATE_PA.store(meta_pa + state_off, Ordering::Relaxed);
    // Rebase the order bitmaps onto the selected metadata region.  The sizing
    // loop above only computed offsets relative to `meta_pa`.
    let mut off = order_off;
    for order in 0..=MAX_ORDER {
        let bits = pages >> order;
        let bytes = (((bits + 63) / 64) * 8) as u64;
        if bits > 0 {
            ORDER_PA[order].store(meta_pa + off, Ordering::Relaxed);
        }
        off += bytes;
    }
    META_BYTES.store(total, Ordering::Relaxed);
    MANAGED_BYTES.store(cap, Ordering::Relaxed);
    RESERVED_COUNT.store(0, Ordering::Relaxed);
    FREE_PAGES.store(0, Ordering::Relaxed);
    TOTAL_USABLE.store(0, Ordering::Relaxed);
    RESERVED_BYTES.store(0, Ordering::Relaxed);
    USABLE_RANGE_COUNT.store(0, Ordering::Relaxed);
    INITIALIZED.store(0, Ordering::Relaxed);
    for c in CACHES.iter() {
        c.draining.store(false, Ordering::Relaxed);
        c.seq.store(0, Ordering::Relaxed);
        c.count.store(0, Ordering::Relaxed);
    }
    for h in ORDER_HINT.iter() {
        h.store(0, Ordering::Relaxed);
    }
    for n in ORDER_COUNT.iter() {
        n.store(0, Ordering::Relaxed);
    }

    let (bm, _) = bitmap();
    let mut total_usable = 0u64;
    let mut freed = 0u64;
    for e in bi.memmap() {
        if e.kind != crate::bootinfo::MEM_USABLE {
            continue;
        }
        let start = align_up(e.base, PAGE);
        let end = align_down(e.base.saturating_add(e.len).min(cap), PAGE);
        if end <= start {
            continue;
        }
        total_usable += end - start;
        let n = USABLE_RANGE_COUNT.load(Ordering::Relaxed) as usize;
        if n < MAX_USABLE_RANGES {
            USABLE_RANGES[n] = (start, end);
            USABLE_RANGE_COUNT.store((n + 1) as u64, Ordering::Relaxed);
        } else {
            // Same fail-safe as the reserved table: a MEM_USABLE range we cannot
            // remember would let `overlaps_usable` say "not RAM" for an address
            // that is RAM, which is how firmware MMIO lands on live memory.
            USABLE_OVERFLOW.store(1, Ordering::Relaxed);
            crate::kprintln!(
                "pmm: usable-range table full ({}) at [{:#x},{:#x}); MMIO placed only below {} MiB",
                MAX_USABLE_RANGES,
                start,
                end,
                16
            );
        }
        let first = (start / PAGE) as usize;
        let last = (end / PAGE) as usize;
        for idx in first..last {
            if bit_used(bm, idx) {
                set_free(bm, idx);
                freed += 1;
            }
        }
    }
    FREE_PAGES.store(freed, Ordering::Relaxed);
    TOTAL_USABLE.store(total_usable, Ordering::Relaxed);

    // Low memory: BIOS data, EBDA, VGA, MBR/stage2, BootInfo, memmap, UEFI
    // trampoline/page tables. Keep the first MiB permanently reserved.
    reserve_range(0, 0x10_0000);

    // Kernel image + BSS + boot stack plus the loader's 64 MiB growth window.
    // The linker range is authoritative for the linked bytes; the loader's
    // `kernel_size` is the 64 MiB reservation.
    let (k_start, k_end) = kernel_reserved_range();
    let actual_end = bi.kernel_phys.saturating_add(k_end.saturating_sub(k_start));
    let reserve_end = bi
        .kernel_phys
        .saturating_add(bi.kernel_size.max(0x80_0000));
    reserve_range(bi.kernel_phys, actual_end.max(reserve_end));

    // Linux low window: 4..16 MiB.  A Linux task's private PML4 maps this
    // range as user pages backing files linked at 0x400000, so no kernel
    // object may ever live in these physical pages.
    reserve_range(0x0040_0000, 0x0100_0000);

    // BootInfo and memory map pages (may be outside the low MiB on UEFI).
    let bi_start = bi as *const BootInfo as u64;
    reserve_range(bi_start & !0xfff, (bi_start & !0xfff) + PAGE);
    let map_start = bi.memmap_ptr;
    let map_len = bi.memmap_count as u64 * bi.memmap_stride as u64;
    reserve_range(map_start & !0xfff, align_up(map_start + map_len, PAGE));

    // Framebuffer MMIO must never be handed out.
    if bi.fb_present != 0 && bi.fb_addr != 0 {
        let fb_size = bi.fb_pitch as u64 * bi.fb_height as u64;
        if bi.fb_addr < cap {
            reserve_range(bi.fb_addr, bi.fb_addr + fb_size);
        }
    }

    // Bitmap + state + order bitmaps are permanent kernel metadata.
    reserve_range(meta_pa, meta_pa + total);

    // ACPI tables are used by the kernel for shutdown/IRQ routing; keep them.
    // (The memory map already marks them reserved/reclaim/NVS and we only free
    // MEM_USABLE regions, so this is just belt and braces.)

    // Now that every reservation is reflected in the bitmap, build the buddy
    // bitmaps.  No write touches a free page, so this is safe before the high
    // identity map exists.
    build_free_lists();

    HINT.store(0, Ordering::Relaxed);
    INITIALIZED.store(1, Ordering::Relaxed);
    Ok(())
}

pub fn initialized() -> bool {
    INITIALIZED.load(Ordering::Relaxed) != 0
}

/// True when `[start, end)` intersects a MEM_USABLE range known at boot.
/// Firmware-reported MMIO (an IOAPIC page) must not be inside RAM.
pub fn overlaps_usable(start: u64, end: u64) -> bool {
    if end <= start {
        return false;
    }
    let n = (USABLE_RANGE_COUNT.load(Ordering::Relaxed) as usize).min(MAX_USABLE_RANGES);
    for i in 0..n {
        let (a, b) = unsafe { USABLE_RANGES[i] };
        if start < b && a < end {
            return true;
        }
    }
    false
}

/// Bytes managed by the PMM: `min(64 GiB, highest usable PA)`.
pub fn managed_bytes() -> u64 {
    MANAGED_BYTES.load(Ordering::Relaxed)
}

/// Design ceiling (64 GiB), also the end of the kernel identity map.
pub fn max_phys() -> u64 {
    MAX_PHYS
}

pub fn bitmap_phys() -> u64 {
    BITMAP_PA.load(Ordering::Relaxed)
}

pub fn bitmap_bytes() -> u64 {
    BITMAP_WORDS.load(Ordering::Relaxed) * 8
}

/// Total boot metadata reserved by the PMM (bitmap + state + order bitmaps).
pub fn metadata_bytes() -> u64 {
    META_BYTES.load(Ordering::Relaxed)
}

fn alloc_cached_page() -> Option<usize> {
    let cpu = cache_index();
    if let Some(idx) = cache_try_pop(cpu) {
        unsafe { state_set(idx, STATE_ALLOC) };
        FREE_PAGES.fetch_sub(1, Ordering::Relaxed);
        return Some(idx);
    }
    // The cache was empty or a drain is in progress.  Refill/insert under
    // PMM_LOCK so it cannot race the drain that may be in flight.
    unsafe { cache_refill(cpu) };
    if let Some(idx) = cache_try_pop(cpu) {
        unsafe { state_set(idx, STATE_ALLOC) };
        FREE_PAGES.fetch_sub(1, Ordering::Relaxed);
        return Some(idx);
    }
    // A drain can keep the cache unavailable; take a page directly.
    let _g = PMM_LOCK.lock();
    unsafe { alloc_block(0) }
}

pub fn alloc_page() -> Option<u64> {
    let idx = alloc_cached_page()?;
    Some(idx as u64 * PAGE)
}

/// Allocate one page whose physical address is below `limit`.
pub fn alloc_page_below(limit: u64) -> Option<u64> {
    let cap = MANAGED_BYTES.load(Ordering::Relaxed);
    let max = ((limit.min(cap)) / PAGE) as usize;
    if max == 0 {
        return None;
    }
    let _g = PMM_LOCK.lock();
    let idx = unsafe { alloc_one_in_range(0, max) }?;
    Some(idx as u64 * PAGE)
}

/// Allocate one page whose physical address is at or above `min_pa`.
pub fn alloc_page_above(min_pa: u64) -> Option<u64> {
    let cap = MANAGED_BYTES.load(Ordering::Relaxed);
    let min = ((align_up(min_pa.min(cap), PAGE)) / PAGE) as usize;
    let max = (cap / PAGE) as usize;
    if min >= max {
        return None;
    }
    let _g = PMM_LOCK.lock();
    let idx = unsafe { alloc_one_in_range(min, max) }?;
    Some(idx as u64 * PAGE)
}

/// Allocate a single page constrained to `[min_page, max_page)`, splitting it
/// out of the largest free block that intersects the range (largest first, so
/// high-order lookups stay short; the split republishes its buddies).
/// Caller holds `PMM_LOCK`.
unsafe fn alloc_one_in_range(min_page: usize, max_page: usize) -> Option<usize> {
    if min_page >= max_page {
        return None;
    }
    let (bm, _) = bitmap();
    for order in (0..=MAX_ORDER).rev() {
        if ORDER_COUNT[order].load(Ordering::Relaxed) == 0 {
            continue;
        }
        let size = 1usize << order;
        let lo = min_page >> order;
        let hi = (max_page + size - 1) >> order;
        if let Some(bit) = obit_find_range(order, lo, hi) {
            let base = bit << order;
            if base >= max_page {
                continue;
            }
            obit_clear(order, bit);
            let target = core::cmp::max(base, min_page);
            let page = split_to_page(base, order, target);
            state_set(page, STATE_ALLOC);
            set_used(bm, page);
            FREE_PAGES.fetch_sub(1, Ordering::Relaxed);
            return Some(page);
        }
    }
    None
}

pub fn alloc_zeroed_page() -> Option<u64> {
    let pa = alloc_page()?;
    unsafe { core::ptr::write_bytes(pa as *mut u8, 0, PAGE as usize) };
    Some(pa)
}

pub fn alloc_zeroed_page_below(limit: u64) -> Option<u64> {
    let pa = alloc_page_below(limit)?;
    unsafe { core::ptr::write_bytes(pa as *mut u8, 0, PAGE as usize) };
    Some(pa)
}

/// Allocate `pages` physically contiguous pages (not necessarily aligned to
/// the run length). Returns the physical base.
pub fn alloc_contig(pages: usize) -> Option<u64> {
    if pages == 0 || pages > MAX_CONTIG_PAGES {
        return None;
    }
    let order = ceil_log2(pages);
    alloc_contig_order(pages, order)
}

/// Allocate `pages` physically contiguous pages whose whole range lies below
/// `limit`.  Legacy 32-bit DMA devices (RTL8139) cannot address memory above
/// 4 GiB even when the machine has more RAM, so their rings must be requested
/// through this path rather than `alloc_contig`, which may hand back any
/// managed page.
///
/// Free lists are built after boot reservations and only contain blocks whose
/// pages are all free, so the kernel 16..80 MiB window, Linux 4..16 MiB
/// window, BootInfo/memmap, framebuffer and this allocator's metadata are
/// already excluded.  `range_is_reserved` re-checks the chosen block against
/// the same reserved-range table before it is handed out, so a future
/// reservation path that forgot to split a buddy block cannot leak a reserved
/// page to a DMA ring.
pub fn alloc_contig_below(pages: usize, limit: u64) -> Option<u64> {
    if pages == 0 || pages > MAX_CONTIG_PAGES {
        return None;
    }
    let cap = MANAGED_BYTES.load(Ordering::Relaxed);
    let max_page = ((limit.min(cap)) / PAGE) as usize;
    if max_page == 0 || max_page < pages {
        return None;
    }
    let order = ceil_log2(pages);
    if order > MAX_ORDER {
        return None;
    }
    let _g = PMM_LOCK.lock();
    unsafe {
        drain_caches_locked();
        for k in order..=MAX_ORDER {
            if ORDER_COUNT[k].load(Ordering::Relaxed) == 0 {
                continue;
            }
            let block_pages = 1usize << k;
            if block_pages > max_page {
                continue;
            }
            // Block-start indexes whose whole block ends at or below
            // `max_page`.
            let hi = ((max_page - block_pages) >> k) + 1;
            let mut lo = 0usize;
            loop {
                let Some(bit) = obit_find_range(k, lo, hi) else {
                    break;
                };
                let block_start = bit << k;
                let block_end = block_start + block_pages;
                if range_is_reserved(
                    block_start as u64 * PAGE,
                    block_end as u64 * PAGE,
                ) {
                    // Invariant violation: a reserved page must never appear
                    // in a free block.  Skip it rather than return DMA memory
                    // that aliases kernel metadata or a user window.
                    lo = bit + 1;
                    continue;
                }
                obit_clear(k, bit);
                ORDER_HINT[k].store((bit + 1) as u64, Ordering::Relaxed);
                let base = split_block(block_start, k, order);
                let alloc_pages = 1usize << order;
                for i in 0..alloc_pages {
                    state_set(base + i, STATE_ALLOC);
                }
                let (bm, _) = bitmap();
                bitmap_set_range(bm, base, alloc_pages, true);
                FREE_PAGES.fetch_sub(alloc_pages as u64, Ordering::Relaxed);
                if pages < alloc_pages {
                    free_range(base + pages, alloc_pages - pages);
                }
                HINT.store((base + pages) as u64, Ordering::Relaxed);
                return Some(base as u64 * PAGE);
            }
        }
    }
    None
}

fn alloc_contig_order(pages: usize, order: usize) -> Option<u64> {
    if order > MAX_ORDER {
        return None;
    }
    let _g = PMM_LOCK.lock();
    unsafe {
        // Pages sitting in per-CPU caches must participate in coalescing;
        // otherwise a large request can fail with enough free memory present.
        drain_caches_locked();
        if let Some(base) = alloc_block(order) {
            let block_pages = 1usize << order;
            if pages < block_pages {
                free_range(base + pages, block_pages - pages);
            }
            HINT.store((base + pages) as u64, Ordering::Relaxed);
            return Some(base as u64 * PAGE);
        }
        // Alignment fallback: the request may fit an unaligned run that does
        // not correspond to a single buddy block (the old bitmap scan accepted
        // that).  Reserve each page of the run individually; each call splits
        // whatever block currently covers that page.
        let (bm, _) = bitmap();
        let max_pages = max_page_index();
        let hint = (HINT.load(Ordering::Relaxed) as usize).min(max_pages);
        for pass in 0..2 {
            let (lo, hi) = if pass == 0 {
                (hint, max_pages)
            } else {
                (0, hint)
            };
            if hi < lo + pages {
                continue;
            }
            let mut idx = lo;
            let mut run = 0usize;
            while idx < hi {
                if !bit_used(bm, idx) {
                    run += 1;
                    if run == pages {
                        let start = idx + 1 - pages;
                        for i in 0..pages {
                            if alloc_one_in_range(start + i, start + i + 1).is_none() {
                                free_range(start, i);
                                return None;
                            }
                        }
                        HINT.store((start + pages) as u64, Ordering::Relaxed);
                        return Some(start as u64 * PAGE);
                    }
                } else {
                    run = 0;
                }
                idx += 1;
            }
        }
        None
    }
}

/// Allocate `pages` contiguous pages whose physical base is aligned to
/// `align_pages` pages.  Alignment must be a power of two and at least one
/// page.  Allocating a `max(pages, align_pages)` power-of-two block makes the
/// base alignment automatic; the unused tail is returned to the buddy lists.
pub fn alloc_contig_aligned(pages: usize, align_pages: usize) -> Option<u64> {
    if pages == 0
        || pages > MAX_CONTIG_PAGES
        || align_pages == 0
        || !align_pages.is_power_of_two()
    {
        return None;
    }
    let order = ceil_log2(pages).max(ceil_log2(align_pages));
    if order > MAX_ORDER {
        return None;
    }
    alloc_contig_order(pages, order)
}

#[inline]
unsafe fn note_bad_free_state(st: u8) {
    match st {
        STATE_RESERVED => {
            RESERVED_FREES.fetch_add(1, Ordering::Relaxed);
        }
        STATE_CACHED | STATE_INTERIOR => {
            DOUBLE_FREES.fetch_add(1, Ordering::Relaxed);
        }
        _ => {
            if st as usize <= MAX_ORDER {
                DOUBLE_FREES.fetch_add(1, Ordering::Relaxed);
            } else {
                INVALID_FREES.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

pub fn free_page(pa: u64) {
    let cap = MANAGED_BYTES.load(Ordering::Relaxed);
    if pa >= cap {
        INVALID_FREES.fetch_add(1, Ordering::Relaxed);
        return;
    }
    let idx = (pa / PAGE) as usize;
    let cpu = cache_index();
    // Do not zero this buffer on the fast path: only a full-cache flush fills
    // it, and the compiler otherwise emits a 512-byte memset for every free.
    let mut flush = core::mem::MaybeUninit::<[usize; CACHE_PAGES]>::uninit();
    let mut flush_n = 0usize;
    unsafe {
        let Some((flags, seq)) = cache_enter(cpu) else {
            // A drain owns this cache.  Free straight to the buddy lists; the
            // page state is still ALLOC and nobody else can see it.
            let _g = PMM_LOCK.lock();
            let st = state_get(idx);
            if st == STATE_ALLOC {
                state_set(idx, STATE_INTERIOR);
                free_block(idx, 0, true);
            } else {
                note_bad_free_state(st);
            }
            return;
        };
        let st = state_get(idx);
        if st != STATE_ALLOC {
            cache_leave(cpu, flags, seq);
            note_bad_free_state(st);
            return;
        }
        state_set(idx, STATE_CACHED);
        // The page is now free from the API's point of view: cached pages are
        // included in FREE_PAGES while the bitmap keeps them marked used.
        FREE_PAGES.fetch_add(1, Ordering::Relaxed);
        let c = &CACHES[cpu];
        let count = c.count.load(Ordering::Relaxed) as usize;
        if count < CACHE_PAGES {
            c.pages[count].store(idx as u64, Ordering::Relaxed);
            c.count.store((count + 1) as u32, Ordering::Relaxed);
        } else {
            // Flush the whole cache in one batch, then keep the new page.
            let out = flush.as_mut_ptr() as *mut usize;
            for i in 0..CACHE_PAGES {
                core::ptr::write(out.add(i), c.pages[i].load(Ordering::Relaxed) as usize);
            }
            flush_n = CACHE_PAGES;
            c.pages[0].store(idx as u64, Ordering::Relaxed);
            c.count.store(1, Ordering::Relaxed);
        }
        cache_leave(cpu, flags, seq);
    }
    if flush_n > 0 {
        let pages = unsafe {
            core::slice::from_raw_parts(flush.as_ptr() as *const usize, flush_n)
        };
        unsafe { return_cached(pages) };
    }
}

/// Free `pages` starting at `pa`.  Reserved pages, already-free pages and
/// per-CPU cached pages are refused and counted; an allocated page is freed
/// exactly once.  Large ranges bypass the per-CPU caches and coalesce in one
/// pass.
pub fn free_pages(pa: u64, pages: usize) {
    if pages == 0 {
        return;
    }
    let cap = MANAGED_BYTES.load(Ordering::Relaxed);
    if pa >= cap {
        INVALID_FREES.fetch_add(pages as u64, Ordering::Relaxed);
        return;
    }
    let start = (pa / PAGE) as usize;
    let max_pages = (cap / PAGE) as usize;
    let pages = pages.min(max_pages - start);
    if pages == 0 {
        return;
    }
    if pages == 1 {
        free_page(pa);
        return;
    }
    if pages <= CACHE_PAGES / 2 {
        for i in 0..pages {
            free_page(((start + i) as u64) * PAGE);
        }
        return;
    }

    let _g = PMM_LOCK.lock();
    unsafe {
        // Claim pages atomically before publishing them, so a concurrent
        // double free can only observe CACHED/INTERIOR and is counted rather
        // than racing a page onto a free block.
        let mut failed_at = None;
        for i in 0..pages {
            if !state_cas(start + i, STATE_ALLOC, STATE_INTERIOR) {
                failed_at = Some(i);
                break;
            }
        }
        match failed_at {
            None => free_range(start, pages),
            Some(j) => {
                // The claimed prefix belongs to this call.
                if j > 0 {
                    free_range(start, j);
                }
                let idx = start + j;
                match state_get(idx) {
                    STATE_RESERVED => {
                        RESERVED_FREES.fetch_add(1, Ordering::Relaxed);
                    }
                    _ => {
                        DOUBLE_FREES.fetch_add(1, Ordering::Relaxed);
                    }
                }
                // Pages after the first refusal have not been claimed yet.
                for i in (j + 1)..pages {
                    let idx = start + i;
                    if state_cas(idx, STATE_ALLOC, STATE_INTERIOR) {
                        free_block(idx, 0, true);
                    } else {
                        match state_get(idx) {
                            STATE_RESERVED => {
                                RESERVED_FREES.fetch_add(1, Ordering::Relaxed);
                            }
                            _ => {
                                DOUBLE_FREES.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                    }
                }
            }
        }
        let hint = HINT.load(Ordering::Relaxed);
        if (start as u64) < hint {
            HINT.store(start as u64, Ordering::Relaxed);
        }
    }
}

pub fn reserve(start: u64, end: u64) {
    let cap = MANAGED_BYTES.load(Ordering::Relaxed);
    if end <= start || start >= cap {
        return;
    }
    let end = end.min(cap);
    let _g = PMM_LOCK.lock();
    unsafe {
        let first = (start / PAGE) as usize;
        let last = ((align_up(end, PAGE) / PAGE) as usize).min(max_page_index());
        let (bm, _) = bitmap();
        for idx in first..last {
            match state_get(idx) {
                STATE_RESERVED => {}
                STATE_ALLOC => {
                    if !state_cas(idx, STATE_ALLOC, STATE_RESERVED) {
                        // It was freed into a cache concurrently; pull it back
                        // out before marking the page reserved.
                        if remove_cached_page_locked(idx) {
                            FREE_PAGES.fetch_sub(1, Ordering::Relaxed);
                            state_set(idx, STATE_RESERVED);
                            RESERVED_BYTES.fetch_add(PAGE, Ordering::Relaxed);
                        } else {
                            state_set(idx, STATE_RESERVED);
                        }
                    }
                }
                STATE_CACHED => {
                    if remove_cached_page_locked(idx) {
                        FREE_PAGES.fetch_sub(1, Ordering::Relaxed);
                        state_set(idx, STATE_RESERVED);
                        RESERVED_BYTES.fetch_add(PAGE, Ordering::Relaxed);
                    }
                }
                st if st as usize <= MAX_ORDER || st == STATE_INTERIOR => {
                    reserve_free_page(idx);
                }
                _ => {
                    state_set(idx, STATE_RESERVED);
                    INVALID_FREES.fetch_add(1, Ordering::Relaxed);
                }
            }
            set_used(bm, idx);
        }
        record_reserved(start, end);
    }
}

/// Carve one free page out of its containing buddy block, publish the rest of
/// the block as smaller free blocks and mark the page reserved.  Caller holds
/// `PMM_LOCK`.  `FREE_PAGES` is decremented by one; the surrounding blocks stay
/// counted.
unsafe fn reserve_free_page(idx: usize) {
    let max_pages = max_page_index();
    for order in (0..=MAX_ORDER).rev() {
        if ORDER_COUNT[order].load(Ordering::Relaxed) == 0 {
            continue;
        }
        let size = 1usize << order;
        let base = idx & !(size - 1);
        if base + size > max_pages {
            continue;
        }
        if !obit_get(order, base >> order) {
            continue;
        }
        obit_clear(order, base >> order);
        for i in 0..size {
            state_set(base + i, STATE_INTERIOR);
        }
        if idx > base {
            publish_free_range(base, idx - base);
        }
        if idx + 1 < base + size {
            publish_free_range(idx + 1, base + size - idx - 1);
        }
        state_set(idx, STATE_RESERVED);
        FREE_PAGES.fetch_sub(1, Ordering::Relaxed);
        RESERVED_BYTES.fetch_add(PAGE, Ordering::Relaxed);
        return;
    }
    // Unknown free state: be conservative and reserve the page without
    // pretending the free count changed.
    state_set(idx, STATE_RESERVED);
}

/// Reset the allocation hint.  `memtest` uses this after a deliberate
/// high-memory pass.  Per-CPU caches are drained so the pages it freed are
/// visible to the global bitmaps; buddy allocation is LIFO/bitmap order rather
/// than strictly lowest-address-first.
pub fn reset_hint() {
    drain_caches();
    HINT.store(0, Ordering::Relaxed);
}

/// Free bytes above the 8 GiB identity-map boundary.  The allocation bitmap
/// does not mark cached pages free, so per-CPU caches above the boundary are
/// added explicitly.  `mem`/`free` are not hot paths.
pub fn high_free_bytes() -> u64 {
    let cap = MANAGED_BYTES.load(Ordering::Relaxed);
    if cap <= LOW_MEM_END {
        return 0;
    }
    let mut cached_high = 0u64;
    for c in CACHES.iter() {
        let n = c.count.load(Ordering::Relaxed) as usize;
        for i in 0..n {
            let idx = c.pages[i].load(Ordering::Relaxed) as usize;
            if idx as u64 * PAGE >= LOW_MEM_END {
                cached_high += 1;
            }
        }
    }
    let max_pages = (cap / PAGE) as usize;
    let first_page = (LOW_MEM_END / PAGE) as usize;
    let _g = PMM_LOCK.lock();
    let (bm, _) = bitmap();
    let mut free = cached_high;
    unsafe {
        for w in (first_page / 64)..((max_pages + 63) / 64) {
            let mut word = !core::ptr::read(bm.add(w));
            let base = w * 64;
            if base < first_page {
                word &= !0u64 << (first_page - base);
            }
            if base + 64 > max_pages {
                let valid = max_pages - base;
                word &= if valid == 64 {
                    !0u64
                } else {
                    (1u64 << valid) - 1
                };
            }
            free += word.count_ones() as u64;
        }
    }
    free * PAGE
}

/// Pages currently held in per-CPU order-0 caches.
pub fn cached_pages() -> u64 {
    let mut n = 0u64;
    for c in CACHES.iter() {
        n += c.count.load(Ordering::Relaxed) as u64;
    }
    n
}

/// Number of free blocks currently tracked at `order` (diagnostics/self-test).
pub fn free_blocks(order: usize) -> u64 {
    if order > MAX_ORDER {
        return 0;
    }
    ORDER_COUNT[order].load(Ordering::Relaxed)
}

#[derive(Clone, Copy, Default)]
pub struct Faults {
    pub double_frees: u64,
    pub reserved_frees: u64,
    pub invalid_frees: u64,
}

pub fn faults() -> Faults {
    Faults {
        double_frees: DOUBLE_FREES.load(Ordering::Relaxed),
        reserved_frees: RESERVED_FREES.load(Ordering::Relaxed),
        invalid_frees: INVALID_FREES.load(Ordering::Relaxed),
    }
}

#[derive(Clone, Copy)]
pub struct Stats {
    pub total: u64,
    pub free: u64,
    pub used: u64,
    pub reserved: u64,
    /// Runtime managed range (`min(64 GiB, highest usable PA)`).
    pub managed: u64,
    /// Design ceiling (`MAX_PHYS`, 64 GiB).
    pub cap: u64,
    pub free_high: u64,
    /// Pages held in per-CPU caches (a subset of `free`).
    pub cached: u64,
    pub double_frees: u64,
    pub reserved_frees: u64,
    pub invalid_frees: u64,
}

pub fn stats() -> Stats {
    let cached = cached_pages() * PAGE;
    let free = FREE_PAGES.load(Ordering::Relaxed) * PAGE;
    let total = TOTAL_USABLE.load(Ordering::Relaxed);
    let f = faults();
    Stats {
        total,
        free,
        used: total.saturating_sub(free),
        reserved: RESERVED_BYTES.load(Ordering::Relaxed),
        managed: MANAGED_BYTES.load(Ordering::Relaxed),
        cap: MAX_PHYS,
        free_high: high_free_bytes(),
        cached,
        double_frees: f.double_frees,
        reserved_frees: f.reserved_frees,
        invalid_frees: f.invalid_frees,
    }
}

pub fn free_bytes() -> u64 {
    FREE_PAGES.load(Ordering::Relaxed) * PAGE
}

// ---------------------------------------------------------------------------
// Bounded self-test and benchmark
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
pub struct SelfTest {
    pub checks: u32,
    pub failures: u32,
    pub skipped: u32,
    pub first_failure: &'static str,
}

impl SelfTest {
    fn pass(&mut self) {
        self.checks += 1;
    }
    fn fail(&mut self, what: &'static str) {
        self.failures += 1;
        if self.first_failure.is_empty() {
            self.first_failure = what;
        }
    }
    fn check(&mut self, ok: bool, what: &'static str) {
        if ok {
            self.pass();
        } else {
            self.fail(what);
        }
    }
}

/// Bounded allocator self-test.  It never assumes a particular machine size:
/// orders it cannot satisfy are reported as skipped, but every order up to
/// 16 MiB must work on a booted test guest.  All allocations are freed and
/// the final free count is compared with the starting count.
pub fn self_test() -> SelfTest {
    let mut t = SelfTest {
        checks: 0,
        failures: 0,
        skipped: 0,
        first_failure: "",
    };
    if !initialized() {
        t.fail("not initialized");
        return t;
    }
    drain_caches();
    let before = FREE_PAGES.load(Ordering::Relaxed);
    let faults_before = faults();

    // 1. Reserved pages are refused explicitly and do not change free memory.
    let free_before_reserved = FREE_PAGES.load(Ordering::Relaxed);
    free_page(0);
    free_page(0x0040_0000); // first page of the Linux 4..16 MiB window
    let f = faults();
    t.check(
        f.reserved_frees >= faults_before.reserved_frees + 2,
        "reserved free not detected",
    );
    t.check(
        FREE_PAGES.load(Ordering::Relaxed) == free_before_reserved,
        "reserved free changed free count",
    );

    // 2. Double free is detected while cached and again after a drain.
    if let Some(pa) = alloc_page() {
        free_page(pa);
        free_page(pa);
        let f = faults();
        t.check(
            f.double_frees >= faults_before.double_frees + 1,
            "cached double free not detected",
        );
        drain_caches();
        free_page(pa);
        let f = faults();
        t.check(
            f.double_frees >= faults_before.double_frees + 2,
            "free-list double free not detected",
        );
    } else {
        t.fail("double-free probe allocation failed");
    }

    // 3. Cache/drain accounting: free pages disappear from the global free
    // count while cached and return exactly once after a drain.
    drain_caches();
    let free_pre_cache = FREE_PAGES.load(Ordering::Relaxed);
    let mut cache_probe = [0u64; 8];
    let mut got = 0usize;
    for slot in cache_probe.iter_mut() {
        if let Some(pa) = alloc_page() {
            *slot = pa;
            got += 1;
        }
    }
    for &pa in cache_probe[..got].iter() {
        free_page(pa);
    }
    t.check(got == cache_probe.len(), "cache probe allocation failed");
    t.check(cached_pages() as usize >= got, "pages not cached");
    drain_caches();
    t.check(cached_pages() == 0, "cache drain left pages");
    t.check(
        FREE_PAGES.load(Ordering::Relaxed) == free_pre_cache,
        "cache drain free count mismatch",
    );

    // 4. Every order: allocate, check alignment, touch every page, free.
    // Orders above 16 MiB are attempted but may be skipped when the booted
    // guest has no such contiguous run.
    let mut max_required = 12usize;
    for order in 0..=MAX_ORDER {
        let pages = 1usize << order;
        let pa = if order == 0 {
            alloc_page()
        } else {
            alloc_contig(pages)
        };
        let Some(pa) = pa else {
            if order <= max_required {
                t.fail("required order allocation failed");
            } else {
                t.skipped += 1;
            }
            // Do not require increasingly large orders after the first gap.
            max_required = max_required.min(order.saturating_sub(1));
            continue;
        };
        let size = pages as u64 * PAGE;
        t.check(pa % size == 0, "buddy block not naturally aligned");
        let mut ok = true;
        unsafe {
            for i in 0..pages {
                let p = (pa + i as u64 * PAGE) as *mut u64;
                core::ptr::write_volatile(p, i as u64 ^ 0x5a5a_0000_0000_0000);
            }
            for i in 0..pages {
                let p = (pa + i as u64 * PAGE) as *const u64;
                if core::ptr::read_volatile(p) != i as u64 ^ 0x5a5a_0000_0000_0000 {
                    ok = false;
                    break;
                }
            }
        }
        t.check(ok, "contiguous block contents mismatch");
        if order == 0 {
            free_page(pa);
        } else {
            free_pages(pa, pages);
        }
    }

    // 5. Non-power-of-two contiguous request: every page in the run must be
    // distinct and writable.
    if let Some(pa) = alloc_contig(12345) {
        let mut ok = true;
        unsafe {
            for i in 0..12345usize {
                core::ptr::write_volatile((pa as usize + i * PAGE as usize) as *mut u32, i as u32);
            }
            for i in 0..12345usize {
                if core::ptr::read_volatile((pa as usize + i * PAGE as usize) as *const u32)
                    != i as u32
                {
                    ok = false;
                    break;
                }
            }
        }
        t.check(ok, "non-power-of-two contiguous run mismatch");
        free_pages(pa, 12345);
    } else {
        t.skipped += 1;
    }

    // 6. Aligned contiguous allocation (2 MiB alignment).
    if let Some(pa) = alloc_contig_aligned(1024, 512) {
        t.check(pa % (512 * PAGE) == 0, "aligned contiguous base misaligned");
        unsafe { core::ptr::write_volatile(pa as *mut u64, 0xfeed_face) };
        free_pages(pa, 1024);
    } else {
        t.fail("aligned contiguous allocation failed");
    }

    // 7. below/above constraints.
    match alloc_page_below(32 * 1024 * 1024) {
        Some(pa) => {
            t.check(pa + PAGE <= 32 * 1024 * 1024, "alloc_page_below returned above limit");
            t.check(!is_reserved(pa), "alloc_page_below returned a reserved page");
            free_page(pa);
        }
        None => t.fail("alloc_page_below failed"),
    }
    t.check(
        alloc_zeroed_page_below(0x10_0000).is_none(),
        "alloc_page_below ignored the 1 MiB limit",
    );
    if MANAGED_BYTES.load(Ordering::Relaxed) > LOW_MEM_END {
        match alloc_page_above(LOW_MEM_END) {
            Some(pa) => {
                t.check(pa >= LOW_MEM_END, "alloc_page_above returned below limit");
                free_page(pa);
            }
            None => {
                t.skipped += 1;
                crate::kprintln!("pmm: selftest: no page above 8 GiB available");
            }
        }
    } else {
        t.skipped += 1;
    }

    // 8. free_pages coalescing and reuse: a full contiguous re-allocation
    // after a free must succeed.
    let mut reuse_ok = false;
    if let Some(pa) = alloc_contig(1024) {
        free_pages(pa, 1024);
        if let Some(pa2) = alloc_contig(1024) {
            reuse_ok = true;
            free_pages(pa2, 1024);
        }
    }
    t.check(reuse_ok, "contiguous reuse after free failed");

    // Final accounting: every page we allocated is back, and no cache holds a
    // page that should be globally visible.
    drain_caches();
    t.check(
        FREE_PAGES.load(Ordering::Relaxed) == before,
        "free page count not restored",
    );
    t.check(cached_pages() == 0, "cache not empty at end");
    t
}

#[derive(Clone, Copy)]
pub struct Bench {
    pub alloc_free_cycles: u64,
    pub alloc_free_ops: u64,
    pub batch_cycles: u64,
    pub batch_ops: u64,
    pub contig4m_cycles: u64,
    pub contig4m_ops: u64,
    pub contig64m_cycles: u64,
    pub contig64m_ops: u64,
}

#[inline]
fn tsc() -> u64 {
    unsafe { crate::cpu::read_tsc() }
}

#[inline]
fn sink(v: u64) {
    static SINK: AtomicU64 = AtomicU64::new(0);
    SINK.fetch_xor(v, Ordering::Relaxed);
}

/// Bounded allocator benchmark used for the A/B comparison with the former
/// bitmap allocator.  The exact workload is:
///
/// * 32768 x (alloc_page + free_page),
/// * 64 x (allocate 256 pages, then free them),
/// * 64 x (alloc_contig(1024) = 4 MiB, then free_pages),
/// * 8 x (alloc_contig(16384) = 64 MiB, then free_pages).
///
/// The minimum round time is reported so a host hiccup does not dominate.
pub fn bench(rounds: u32) -> Bench {
    let rounds = rounds.clamp(1, 8);
    let mut out = Bench {
        alloc_free_cycles: u64::MAX,
        alloc_free_ops: 0,
        batch_cycles: u64::MAX,
        batch_ops: 0,
        contig4m_cycles: u64::MAX,
        contig4m_ops: 0,
        contig64m_cycles: u64::MAX,
        contig64m_ops: 0,
    };
    for _ in 0..rounds {
        let iters = 32768u64;
        let t0 = tsc();
        for _ in 0..iters {
            match alloc_page() {
                Some(pa) => {
                    sink(pa);
                    free_page(pa);
                }
                None => break,
            }
        }
        let dt = tsc().wrapping_sub(t0);
        if dt < out.alloc_free_cycles {
            out.alloc_free_cycles = dt;
            out.alloc_free_ops = iters;
        }

        let batches = 64u64;
        let mut batch = [0u64; 256];
        let t0 = tsc();
        for _ in 0..batches {
            let mut n = 0usize;
            for slot in batch.iter_mut() {
                match alloc_page() {
                    Some(pa) => {
                        *slot = pa;
                        n += 1;
                    }
                    None => break,
                }
            }
            for &pa in batch[..n].iter() {
                free_page(pa);
            }
        }
        let dt = tsc().wrapping_sub(t0);
        if dt < out.batch_cycles {
            out.batch_cycles = dt;
            out.batch_ops = batches * batch.len() as u64;
        }

        let contigs = 64u64;
        let t0 = tsc();
        for _ in 0..contigs {
            if let Some(pa) = alloc_contig(1024) {
                sink(pa);
                free_pages(pa, 1024);
            }
        }
        let dt = tsc().wrapping_sub(t0);
        if dt < out.contig4m_cycles {
            out.contig4m_cycles = dt;
            out.contig4m_ops = contigs;
        }

        let contigs = 8u64;
        let t0 = tsc();
        for _ in 0..contigs {
            if let Some(pa) = alloc_contig(16384) {
                sink(pa);
                free_pages(pa, 16384);
            }
        }
        let dt = tsc().wrapping_sub(t0);
        if dt < out.contig64m_cycles {
            out.contig64m_cycles = dt;
            out.contig64m_ops = contigs;
        }
    }
    out
}
