//! Physical page allocator: a compact bitmap with a rotating hint.
//! 8 GiB are directly mapped and managed.  The smaller cap keeps the bitmap
//! at 256 KiB so the kernel image (including its boot stack) stays below the
//! 4 MiB low window reserved for Linux ELF images.  Allocation of single
//! pages is O(1) in the common case; contiguous runs use word scans.

use crate::bootinfo::BootInfo;
use crate::sync::IrqSpinLock;
use core::sync::atomic::{AtomicU64, Ordering};

pub const PAGE: u64 = 4096;
pub const MAX_PHYS: u64 = 8 * 1024 * 1024 * 1024;
pub const MAX_PAGES: usize = (MAX_PHYS / PAGE) as usize;
const WORDS: usize = MAX_PAGES / 64;

static mut BITMAP: [u64; WORDS] = [0; WORDS];
static PMM_LOCK: IrqSpinLock = IrqSpinLock::new();
static HINT: AtomicU64 = AtomicU64::new(0);
static FREE_PAGES: AtomicU64 = AtomicU64::new(0);
static TOTAL_USABLE: AtomicU64 = AtomicU64::new(0);
static RESERVED_BYTES: AtomicU64 = AtomicU64::new(0);
static INITIALIZED: AtomicU64 = AtomicU64::new(0);

#[inline]
fn bit_used(idx: usize) -> bool {
    unsafe { (BITMAP[idx / 64] >> (idx % 64)) & 1 != 0 }
}

#[inline]
unsafe fn set_used(idx: usize) {
    BITMAP[idx / 64] |= 1u64 << (idx % 64);
}

#[inline]
unsafe fn set_free(idx: usize) {
    BITMAP[idx / 64] &= !(1u64 << (idx % 64));
}

fn align_up(x: u64, a: u64) -> u64 {
    (x + a - 1) & !(a - 1)
}

fn align_down(x: u64, a: u64) -> u64 {
    x & !(a - 1)
}

unsafe fn reserve_range(start: u64, end: u64) {
    if end <= start || start >= MAX_PHYS {
        return;
    }
    let start = start.max(0);
    let end = end.min(MAX_PHYS);
    let first = (start / PAGE) as usize;
    let last = (align_up(end, PAGE) / PAGE).min(MAX_PAGES as u64) as usize;
    for idx in first..last {
        if !bit_used(idx) {
            set_used(idx);
            FREE_PAGES.fetch_sub(1, Ordering::Relaxed);
            RESERVED_BYTES.fetch_add(PAGE, Ordering::Relaxed);
        }
    }
}

pub unsafe fn init(bi: &BootInfo) {
    // Everything is initially unavailable; usable memory is then freed.
    for w in BITMAP.iter_mut() {
        *w = !0u64;
    }
    FREE_PAGES.store(0, Ordering::Relaxed);
    TOTAL_USABLE.store(0, Ordering::Relaxed);
    RESERVED_BYTES.store(0, Ordering::Relaxed);

    let mut total = 0u64;
    for e in bi.memmap() {
        if e.kind != crate::bootinfo::MEM_USABLE {
            continue;
        }
        let start = align_up(e.base, PAGE);
        let end = align_down(e.base.saturating_add(e.len), PAGE);
        if end <= start || start >= MAX_PHYS {
            continue;
        }
        let end = end.min(MAX_PHYS);
        total += end - start;
        let first = (start / PAGE) as usize;
        let last = (end / PAGE) as usize;
        for idx in first..last {
            set_free(idx);
        }
        FREE_PAGES.fetch_add(((last - first) as u64), Ordering::Relaxed);
    }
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
        if bi.fb_addr < MAX_PHYS {
            reserve_range(bi.fb_addr, bi.fb_addr + fb_size);
        }
    }

    // ACPI tables are used by the kernel for shutdown/IRQ routing; keep them.
    // (The memory map already marks them reserved/reclaim/NVS and we only free
    // MEM_USABLE regions, so this is just belt and braces.)

    HINT.store(0, Ordering::Relaxed);
    INITIALIZED.store(1, Ordering::Relaxed);
}

pub fn initialized() -> bool {
    INITIALIZED.load(Ordering::Relaxed) != 0
}

pub fn alloc_page() -> Option<u64> {
    let _g = PMM_LOCK.lock();
    let hint = HINT.load(Ordering::Relaxed).min(MAX_PAGES as u64) as usize;
    let start_word = hint / 64;
    let mut found = None;
    unsafe {
        'outer: for pass in 0..2 {
            let (lo, hi) = if pass == 0 {
                (start_word, WORDS)
            } else {
                (0, start_word)
            };
            for w in lo..hi {
                let inv = !BITMAP[w];
                if inv != 0 {
                    let bit = inv.trailing_zeros() as usize;
                    let idx = w * 64 + bit;
                    if idx < MAX_PAGES {
                        BITMAP[w] |= 1u64 << bit;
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

pub fn alloc_zeroed_page() -> Option<u64> {
    let pa = alloc_page()?;
    unsafe { core::ptr::write_bytes(pa as *mut u8, 0, PAGE as usize) };
    Some(pa)
}

/// Allocate `pages` physically contiguous pages (not necessarily aligned to
/// the run length). Returns the physical base.
pub fn alloc_contig(pages: usize) -> Option<u64> {
    if pages == 0 || pages > 4096 {
        return None;
    }
    let _g = PMM_LOCK.lock();
    let hint = HINT.load(Ordering::Relaxed).min(MAX_PAGES as u64) as usize;
    unsafe {
        for pass in 0..2 {
            let (lo, hi) = if pass == 0 {
                (hint, MAX_PAGES)
            } else {
                (0, hint)
            };
            let mut run = 0usize;
            let mut idx = lo;
            while idx < hi {
                if !bit_used(idx) {
                    run += 1;
                    if run == pages {
                        let start = idx + 1 - pages;
                        for i in 0..pages {
                            set_used(start + i);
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

pub fn free_page(pa: u64) {
    free_pages(pa, 1);
}

pub fn free_pages(pa: u64, pages: usize) {
    if pa >= MAX_PHYS || pages == 0 {
        return;
    }
    let start = (pa / PAGE) as usize;
    let _g = PMM_LOCK.lock();
    unsafe {
        for i in 0..pages {
            let idx = start + i;
            if idx >= MAX_PAGES {
                break;
            }
            if bit_used(idx) {
                set_free(idx);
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

#[derive(Clone, Copy)]
pub struct Stats {
    pub total: u64,
    pub free: u64,
    pub used: u64,
    pub reserved: u64,
}

pub fn stats() -> Stats {
    let free = FREE_PAGES.load(Ordering::Relaxed) * PAGE;
    let total = TOTAL_USABLE.load(Ordering::Relaxed);
    Stats {
        total,
        free,
        used: total.saturating_sub(free),
        reserved: RESERVED_BYTES.load(Ordering::Relaxed),
    }
}

pub fn free_bytes() -> u64 {
    FREE_PAGES.load(Ordering::Relaxed) * PAGE
}
