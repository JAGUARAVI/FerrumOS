//! Physical page allocator: a dynamically sized bitmap with a rotating hint.
//!
//! The bitmap covers every page below `min(64 GiB, highest usable PA)` and is
//! placed in a reserved physical region at or above 32 MiB at boot.  Keeping
//! it out of `.bss` lets the kernel image (and its boot stack) stay below the
//! 4 MiB low window reserved for Linux ELF images, while still managing all
//! RAM up to the 64 GiB design ceiling.  `vmm` identity-maps all of physical
//! memory below that ceiling, so bitmap words are addressed directly.
//!
//! Allocation of single pages is O(1) in the common case; contiguous runs use
//! word scans.

use crate::bootinfo::BootInfo;
use crate::sync::IrqSpinLock;
use core::sync::atomic::{AtomicU64, Ordering};

pub const PAGE: u64 = 4096;
/// Design ceiling for managed / identity-mapped physical memory.  Must match
/// `vmm::PHYS_MAX`.
pub const MAX_PHYS: u64 = 64 * 1024 * 1024 * 1024;
/// Physical memory below 8 GiB is mapped with 2 MiB pages and always managed.
/// Must match `vmm::LOW_MAP_END`.
pub const LOW_MEM_END: u64 = 8 * 1024 * 1024 * 1024;

/// Preferred bitmap placement: clear of the kernel/loader window (1..9 MiB)
/// and the Linux low window (4..16 MiB).
const BITMAP_PREFERRED_PHYS: u64 = 32 * 1024 * 1024;
/// Hard minimum for the bitmap if a small machine has no run at 32 MiB.
/// 16 MiB is the first page above the Linux low window.
const BITMAP_MIN_PHYS: u64 = 16 * 1024 * 1024;
/// Upper bound on the number of distinct reserved ranges `free_pages` refuses
/// to hand back to the allocator.
const MAX_RESERVED_RANGES: usize = 16;
/// MEM_USABLE ranges captured at init.  Used to reject an ACPI-reported MMIO
/// page (IOAPIC) that actually falls inside RAM.
const MAX_USABLE_RANGES: usize = 32;
/// Largest single contiguous request, in pages (256 MiB).  This covers the
/// 64 MiB huge-heap benchmark and future large VFS/initrd buffers; it is a
/// bound on the bitmap scan, not on total memory.
pub const MAX_CONTIG_PAGES: usize = 65536;

static PMM_LOCK: IrqSpinLock = IrqSpinLock::new();
static HINT: AtomicU64 = AtomicU64::new(0);
static FREE_PAGES: AtomicU64 = AtomicU64::new(0);
static TOTAL_USABLE: AtomicU64 = AtomicU64::new(0);
static RESERVED_BYTES: AtomicU64 = AtomicU64::new(0);
static INITIALIZED: AtomicU64 = AtomicU64::new(0);
/// Physical address of the bitmap (identity mapped).
static BITMAP_PA: AtomicU64 = AtomicU64::new(0);
static BITMAP_WORDS: AtomicU64 = AtomicU64::new(0);
/// Highest managed physical address, page aligned.
static MANAGED_BYTES: AtomicU64 = AtomicU64::new(0);

static mut RESERVED_RANGES: [(u64, u64); MAX_RESERVED_RANGES] =
    [(0, 0); MAX_RESERVED_RANGES];
static RESERVED_COUNT: AtomicU64 = AtomicU64::new(0);
static mut USABLE_RANGES: [(u64, u64); MAX_USABLE_RANGES] =
    [(0, 0); MAX_USABLE_RANGES];
static USABLE_RANGE_COUNT: AtomicU64 = AtomicU64::new(0);

#[inline]
fn bitmap() -> (*mut u64, usize) {
    (
        BITMAP_PA.load(Ordering::Relaxed) as *mut u64,
        BITMAP_WORDS.load(Ordering::Relaxed) as usize,
    )
}

#[inline]
#[allow(dead_code)]
fn managed_pages() -> usize {
    (MANAGED_BYTES.load(Ordering::Relaxed) / PAGE) as usize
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

fn align_up(x: u64, a: u64) -> u64 {
    (x.saturating_add(a - 1)) & !(a - 1)
}

fn align_down(x: u64, a: u64) -> u64 {
    x & !(a - 1)
}

fn overlap(a0: u64, a1: u64, b0: u64, b1: u64) -> bool {
    a0 < b1 && b0 < a1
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
    }
}

fn is_reserved(pa: u64) -> bool {
    let n = RESERVED_COUNT.load(Ordering::Relaxed) as usize;
    for i in 0..n {
        let (start, end) = unsafe { RESERVED_RANGES[i] };
        if pa >= start && pa < end {
            return true;
        }
    }
    false
}

unsafe fn reserve_range(start: u64, end: u64) {
    let cap = MANAGED_BYTES.load(Ordering::Relaxed);
    if end <= start || start >= cap {
        return;
    }
    let start = start;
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

/// Initialise the allocator from the boot memory map.
///
/// Runs after `vmm::init` (first 8 GiB identity mapped) and before
/// `vmm::init_high`: the bitmap lives below 8 GiB so it is addressable while
/// the high half of the identity map is still being built.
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
    let size = align_up((words * 8) as u64, PAGE);
    let bitmap_pa = find_bitmap_region(bi, cap, size, BITMAP_PREFERRED_PHYS)
        .or_else(|| find_bitmap_region(bi, cap, size, BITMAP_MIN_PHYS))
        .ok_or("no space for the PMM bitmap")?;

    // Everything is initially unavailable; usable memory is then freed.
    core::ptr::write_bytes(bitmap_pa as *mut u8, 0xff, words * 8);
    BITMAP_PA.store(bitmap_pa, Ordering::Relaxed);
    BITMAP_WORDS.store(words as u64, Ordering::Relaxed);
    MANAGED_BYTES.store(cap, Ordering::Relaxed);
    RESERVED_COUNT.store(0, Ordering::Relaxed);
    FREE_PAGES.store(0, Ordering::Relaxed);
    TOTAL_USABLE.store(0, Ordering::Relaxed);
    RESERVED_BYTES.store(0, Ordering::Relaxed);
    USABLE_RANGE_COUNT.store(0, Ordering::Relaxed);

    let (bm, _) = bitmap();
    let mut total = 0u64;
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
        total += end - start;
        let n = USABLE_RANGE_COUNT.load(Ordering::Relaxed) as usize;
        if n < MAX_USABLE_RANGES {
            USABLE_RANGES[n] = (start, end);
            USABLE_RANGE_COUNT.store((n + 1) as u64, Ordering::Relaxed);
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
    TOTAL_USABLE.store(total, Ordering::Relaxed);

    // Low memory: BIOS data, EBDA, VGA, MBR/stage2, BootInfo, memmap, UEFI
    // trampoline/page tables. Keep the first MiB permanently reserved.
    reserve_range(0, 0x10_0000);

    // Kernel image + reserved 8 MiB window (BSS, boot stack).
    reserve_range(bi.kernel_phys, bi.kernel_phys + bi.kernel_size.max(0x80_0000));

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

    // The bitmap itself is a permanent kernel object.
    reserve_range(bitmap_pa, bitmap_pa + size);

    // ACPI tables are used by the kernel for shutdown/IRQ routing; keep them.
    // (The memory map already marks them reserved/reclaim/NVS and we only free
    // MEM_USABLE regions, so this is just belt and braces.)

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

/// Allocate one page with an index in `[min_idx, max_idx)`, starting at the
/// rotating hint (clamped into range) and wrapping once.
fn alloc_range(min_idx: usize, max_idx: usize) -> Option<u64> {
    if min_idx >= max_idx {
        return None;
    }
    let _g = PMM_LOCK.lock();
    let (bm, words) = bitmap();
    let hint = (HINT.load(Ordering::Relaxed) as usize).clamp(min_idx, max_idx);
    let start_word = hint / 64;
    let first_word = min_idx / 64;
    let end_word = ((max_idx + 63) / 64).min(words);
    let low_mask = !0u64 << (min_idx % 64);
    let mut found = None;
    unsafe {
        'outer: for pass in 0..2 {
            let (lo, hi) = if pass == 0 {
                (start_word, end_word)
            } else {
                (first_word, start_word)
            };
            for w in lo..hi {
                let mut inv = !core::ptr::read(bm.add(w));
                if w == first_word {
                    inv &= low_mask;
                }
                if inv != 0 {
                    let bit = inv.trailing_zeros() as usize;
                    let idx = w * 64 + bit;
                    if idx < max_idx {
                        let word = bm.add(w);
                        core::ptr::write(word, core::ptr::read(word) | (1u64 << bit));
                        found = Some(idx);
                        break 'outer;
                    }
                }
            }
        }
    }
    let idx = found?;
    FREE_PAGES.fetch_sub(1, Ordering::Relaxed);
    HINT.store((idx + 1) as u64, Ordering::Relaxed);
    Some(idx as u64 * PAGE)
}

#[inline]
fn max_page_index() -> usize {
    (MANAGED_BYTES.load(Ordering::Relaxed) / PAGE) as usize
}

pub fn alloc_page() -> Option<u64> {
    let max = max_page_index();
    alloc_range(0, max)
}

/// Allocate a page below `limit`.  Used by `vmm::init_high` for page tables
/// that must be reachable before the extended identity map is installed.
pub fn alloc_page_below(limit: u64) -> Option<u64> {
    let max = ((limit.min(MANAGED_BYTES.load(Ordering::Relaxed))) / PAGE) as usize;
    alloc_range(0, max)
}

/// Allocate a page at or above `min_pa` (used by the high-memory test).
pub fn alloc_page_above(min_pa: u64) -> Option<u64> {
    let cap = MANAGED_BYTES.load(Ordering::Relaxed);
    let min = ((min_pa.min(cap)) / PAGE) as usize;
    alloc_range(min, (cap / PAGE) as usize)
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
    let _g = PMM_LOCK.lock();
    let (bm, _) = bitmap();
    let max_pages = managed_pages();
    let hint = (HINT.load(Ordering::Relaxed) as usize).min(max_pages);
    unsafe {
        for pass in 0..2 {
            let (lo, hi) = if pass == 0 {
                (hint, max_pages)
            } else {
                (0, hint)
            };
            let mut run = 0usize;
            let mut idx = lo;
            while idx < hi {
                if !bit_used(bm, idx) {
                    run += 1;
                    if run == pages {
                        let start = idx + 1 - pages;
                        for i in 0..pages {
                            set_used(bm, start + i);
                        }
                        FREE_PAGES.fetch_sub(pages as u64, Ordering::Relaxed);
                        HINT.store((idx + 1) as u64, Ordering::Relaxed);
                        return Some(start as u64 * PAGE);
                    }
                } else {
                    run = 0;
                }
                idx += 1;
            }
        }
    }
    None
}

#[inline]
unsafe fn range_free(bm: *const u64, start: usize, pages: usize) -> bool {
    let first_word = start / 64;
    let last = start + pages;
    let last_word = (last - 1) / 64;
    for w in first_word..=last_word {
        let word = core::ptr::read(bm.add(w));
        let lo = if w == first_word { start % 64 } else { 0 };
        let hi = if w == last_word { ((last - 1) % 64) + 1 } else { 64 };
        let mask = if hi == 64 {
            !0u64 << lo
        } else {
            ((1u64 << hi) - 1) & (!0u64 << lo)
        };
        if word & mask != 0 {
            return false;
        }
    }
    true
}

/// Allocate `pages` contiguous pages whose physical base is aligned to
/// `align_pages` pages.  Alignment must be a power of two and at least one
/// page.  The bitmap already marks boot reservations (low 1 MiB, kernel
/// window, Linux 4..16 MiB window, BootInfo/memmap, framebuffer, bitmap) as
/// used, so an aligned run can never include a reserved page.
///
/// The scan walks aligned candidate starts from the rotating hint and wraps
/// once.  `pages` is expected to be a multiple of `align_pages` for huge
/// allocations, but that is not required.
pub fn alloc_contig_aligned(pages: usize, align_pages: usize) -> Option<u64> {
    if pages == 0
        || pages > MAX_CONTIG_PAGES
        || align_pages == 0
        || !align_pages.is_power_of_two()
    {
        return None;
    }
    let _g = PMM_LOCK.lock();
    let (bm, _) = bitmap();
    let max_pages = managed_pages();
    if pages > max_pages || align_pages > max_pages {
        return None;
    }
    let last_start = max_pages - pages;
    let hint = (HINT.load(Ordering::Relaxed) as usize).min(max_pages);
    let first = align_up(hint as u64, align_pages as u64) as usize;
    unsafe {
        for pass in 0..2 {
            let (lo, hi) = if pass == 0 {
                (first, last_start)
            } else {
                (0, first.saturating_sub(1).min(last_start))
            };
            if lo > hi {
                continue;
            }
            let mut start = align_up(lo as u64, align_pages as u64) as usize;
            while start <= hi {
                if range_free(bm, start, pages) {
                    for i in 0..pages {
                        set_used(bm, start + i);
                    }
                    FREE_PAGES.fetch_sub(pages as u64, Ordering::Relaxed);
                    HINT.store((start + pages) as u64, Ordering::Relaxed);
                    return Some(start as u64 * PAGE);
                }
                start += align_pages;
            }
        }
    }
    None
}

pub fn free_page(pa: u64) {
    free_pages(pa, 1);
}

/// Free `pages` starting at `pa`.  Pages recorded as reserved at boot are
/// never handed back: `pmm::free_pages` has no refcount and trusts the
/// caller, so this check only guards the fixed boot reservations (low 1 MiB,
/// kernel window, Linux low window, BootInfo/memmap, framebuffer, bitmap).
pub fn free_pages(pa: u64, pages: usize) {
    let cap = MANAGED_BYTES.load(Ordering::Relaxed);
    if pa >= cap || pages == 0 {
        return;
    }
    let start = (pa / PAGE) as usize;
    let max_pages = (cap / PAGE) as usize;
    let _g = PMM_LOCK.lock();
    let (bm, _) = bitmap();
    unsafe {
        for i in 0..pages {
            let idx = start + i;
            if idx >= max_pages {
                break;
            }
            if bit_used(bm, idx) && !is_reserved(idx as u64 * PAGE) {
                set_free(bm, idx);
                FREE_PAGES.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
    let hint = HINT.load(Ordering::Relaxed);
    if (start as u64) < hint {
        HINT.store(start as u64, Ordering::Relaxed);
    }
}

pub fn reserve(start: u64, end: u64) {
    let _g = PMM_LOCK.lock();
    unsafe { reserve_range(start, end) };
}

/// Reset the rotating allocation hint to the bottom of memory.  `memtest`
/// uses this so its deliberate high-memory pass does not leave normal
/// allocations starting above 8 GiB.
pub fn reset_hint() {
    HINT.store(0, Ordering::Relaxed);
}

/// Free bytes above the 8 GiB identity-map boundary (computed by scanning the
/// bitmap; `mem`/`free` are not hot paths).
pub fn high_free_bytes() -> u64 {
    let cap = MANAGED_BYTES.load(Ordering::Relaxed);
    if cap <= LOW_MEM_END {
        return 0;
    }
    let max_pages = (cap / PAGE) as usize;
    let first_page = (LOW_MEM_END / PAGE) as usize;
    let _g = PMM_LOCK.lock();
    let (bm, _) = bitmap();
    let mut free = 0u64;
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
}

pub fn stats() -> Stats {
    let free = FREE_PAGES.load(Ordering::Relaxed) * PAGE;
    let total = TOTAL_USABLE.load(Ordering::Relaxed);
    Stats {
        total,
        free,
        used: total.saturating_sub(free),
        reserved: RESERVED_BYTES.load(Ordering::Relaxed),
        managed: MANAGED_BYTES.load(Ordering::Relaxed),
        cap: MAX_PHYS,
        free_high: high_free_bytes(),
    }
}

pub fn free_bytes() -> u64 {
    FREE_PAGES.load(Ordering::Relaxed) * PAGE
}
