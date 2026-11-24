//! Dense physical-frame database.
//!
//! One 16-byte record per managed physical frame, indexed directly by PFN.
//! Phase 1 replaces the sparse 1 MiB open-addressed COW hash in `pageref`
//! with this array: no hash probe, no global spinlock, and no 65 Ki shared-page
//! cap.  The metadata is allocated from the PMM at boot (not `.bss`), so the
//! kernel image and its 64 MiB bound are unaffected.
//!
//! Ownership convention for Phase 1 is byte-compatible with the old
//! `pageref`: `refs == 0` means the frame is untracked (exactly one private
//! mapping), `refs >= 2` is a tracked shared/COW frame, and `refs == 1` is
//! treated as untracked by `ref_drop`/`refs`.  Phase 2+ uses `flags`, `owner`
//! and `aux` for page-cache ownership, LRU and reverse maps.

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

pub const FRAME_SHIFT: u32 = 12;
pub const FRAME_BYTES: usize = 4096;
pub const FRAME_ENTRY_BYTES: usize = 16;

/// Per-frame metadata.  Atomically accessed; the array is allocated zeroed.
#[repr(C)]
pub struct FrameMeta {
    /// Mapping/reference count.  0/1 are the untracked implicit-one state.
    pub refs: AtomicU32,
    /// Phase 2+: shared/COW/page-cache/dirty/rmap flags.
    pub flags: AtomicU32,
    /// Phase 2+: page-cache slot+generation or other owner tag.
    pub owner: AtomicU32,
    /// Phase 2+: LRU/rmap side-table index or auxiliary tag.
    pub aux: AtomicU32,
}

static DB_PA: AtomicU64 = AtomicU64::new(0);
static DB_PAGES: AtomicU64 = AtomicU64::new(0);
static DB_READY: AtomicBool = AtomicBool::new(false);

#[inline]
fn base() -> *mut FrameMeta {
    DB_PA.load(Ordering::Relaxed) as *mut FrameMeta
}

#[inline]
fn page_count() -> u64 {
    DB_PAGES.load(Ordering::Relaxed)
}

/// Validate a page-aligned physical address and return its in-range PFN.
#[inline]
fn pfn_of(pa: u64) -> Option<u32> {
    if pa & (FRAME_BYTES as u64 - 1) != 0 {
        return None;
    }
    let pfn = pa >> FRAME_SHIFT;
    if pfn == 0 || pfn >= page_count() {
        return None;
    }
    Some(pfn as u32)
}

/// Return the metadata record for a valid PFN.  The array is zeroed and
/// page-aligned, so creating references to the atomic fields is sound.
#[inline]
unsafe fn meta(pfn: u32) -> &'static FrameMeta {
    &*base().add(pfn as usize)
}

/// Allocate and zero the dense metadata array.  Must run after `pmm::init`
/// and `vmm::init_high` (the array is addressed by physical identity) and
/// before any Linux fork/COW activity.
pub fn init() {
    if DB_READY.load(Ordering::Acquire) {
        return;
    }
    let managed = crate::pmm::managed_bytes();
    let pages = (managed / FRAME_BYTES as u64) as usize;
    if pages == 0 {
        crate::sprintln!("frame: no managed pages; reference tracking disabled");
        return;
    }
    let Some(meta_bytes) = pages.checked_mul(FRAME_ENTRY_BYTES) else {
        crate::sprintln!("frame: FATAL metadata size overflow");
        return;
    };
    let meta_pages = (meta_bytes + FRAME_BYTES - 1) / FRAME_BYTES;
    let pa = crate::pmm::alloc_contig(meta_pages)
        .or_else(|| crate::pmm::alloc_contig_aligned(meta_pages, 1));
    let Some(pa) = pa else {
        crate::sprintln!(
            "frame: FATAL cannot reserve {} KiB for {} frames; COW tracking disabled",
            meta_pages * 4,
            pages
        );
        return;
    };
    unsafe {
        core::ptr::write_bytes(pa as *mut u8, 0, meta_bytes);
    }
    // The array is boot metadata, not a cache: convert the freshly allocated
    // buddy run to STATE_RESERVED so `free_page(s)` refuses it and `mem`/`free`
    // account for it.  The run stays *outside* .bss and the kernel image.
    crate::pmm::reserve(pa, pa + meta_bytes as u64);
    DB_PA.store(pa, Ordering::Release);
    DB_PAGES.store(pages as u64, Ordering::Release);
    DB_READY.store(true, Ordering::Release);
    crate::sprintln!(
        "frame: dense DB {} frames x {} B = {} KiB @ {:#x} (no hash cap, no global lock)",
        pages,
        FRAME_ENTRY_BYTES,
        meta_pages * 4,
        pa
    );

    // Bounded boot self-test; a failure is visible before Linux starts.
    if let Some(test_pa) = crate::pmm::alloc_zeroed_page() {
        let refs_ok = refs(test_pa) == 1
            && ref_add(test_pa)
            && refs(test_pa) == 2
            && !ref_drop(test_pa)
            && refs(test_pa) == 1
            && ref_drop(test_pa)
            && refs(test_pa) == 1;
        let owner_ok = set_owner(test_pa, 7, 3)
            && owner(test_pa) == Some((7, 3))
            && {
                set_flags(test_pa, FLAG_CACHE | FLAG_DIRTY);
                flags(test_pa) == (FLAG_CACHE | FLAG_DIRTY)
            }
            && {
                clear_flags(test_pa, FLAG_CACHE | FLAG_DIRTY);
                flags(test_pa) == 0
            }
            && {
                clear_owner(test_pa);
                owner(test_pa).is_none()
            };
        let ok = refs_ok && owner_ok;
        crate::pmm::free_page(test_pa);
        crate::sprintln!("frame: selftest {}", if ok { "ok" } else { "FAILED" });
    }
}

/// Register one more mapping of `pa`.  Valid frames never fail; the previous
/// bounded-table-full failure mode is gone.
pub fn ref_add(pa: u64) -> bool {
    let Some(pfn) = pfn_of(pa) else { return false };
    let m = unsafe { meta(pfn) };
    let mut cur = m.refs.load(Ordering::Relaxed);
    loop {
        if cur >= u32::MAX {
            return true;
        }
        let new = if cur < 2 { 2 } else { cur + 1 };
        match m
            .refs
            .compare_exchange_weak(cur, new, Ordering::AcqRel, Ordering::Relaxed)
        {
            Ok(_) => return true,
            Err(actual) => cur = actual,
        }
    }
}

/// Drop one mapping of `pa`.  Returns true when the caller should free the
/// page (the old implicit-single-reference state).
pub fn ref_drop(pa: u64) -> bool {
    let Some(pfn) = pfn_of(pa) else { return true };
    let m = unsafe { meta(pfn) };
    let mut cur = m.refs.load(Ordering::Relaxed);
    loop {
        if cur <= 1 {
            return true;
        }
        let new = cur - 1;
        match m
            .refs
            .compare_exchange_weak(cur, new, Ordering::AcqRel, Ordering::Relaxed)
        {
            Ok(_) => return false,
            Err(actual) => cur = actual,
        }
    }
}

/// Number of mappings known for `pa`; 0/1 both mean one private mapping.
pub fn refs(pa: u64) -> u32 {
    match pfn_of(pa) {
        Some(pfn) => unsafe { meta(pfn) }.refs.load(Ordering::Relaxed).max(1),
        None => 1,
    }
}

/// Forget a frame whose last COW mapping was resolved without a copy.
pub fn remove(pa: u64) {
    if let Some(pfn) = pfn_of(pa) {
        unsafe { meta(pfn) }.refs.store(0, Ordering::Release);
    }
}

/// Phase 2 page-cache owner tag: `(slot, generation)` in one u32.
pub fn set_owner(pa: u64, slot: u16, generation: u16) -> bool {
    let Some(pfn) = pfn_of(pa) else { return false };
    unsafe { meta(pfn) }
        .owner
        .store(((generation as u32) << 16) | slot as u32, Ordering::Release);
    true
}

pub fn owner(pa: u64) -> Option<(u16, u16)> {
    let pfn = pfn_of(pa)?;
    let v = unsafe { meta(pfn) }.owner.load(Ordering::Acquire);
    if v == 0 {
        None
    } else {
        Some(((v & 0xffff) as u16, (v >> 16) as u16))
    }
}

pub fn clear_owner(pa: u64) {
    if let Some(pfn) = pfn_of(pa) {
        unsafe { meta(pfn) }.owner.store(0, Ordering::Release);
    }
}

pub const FLAG_CACHE: u32 = 1 << 0;
pub const FLAG_DIRTY: u32 = 1 << 1;
pub const FLAG_REMOVED: u32 = 1 << 2;

pub fn flags(pa: u64) -> u32 {
    match pfn_of(pa) {
        Some(pfn) => unsafe { meta(pfn) }.flags.load(Ordering::Acquire),
        None => 0,
    }
}

pub fn set_flags(pa: u64, bits: u32) {
    if let Some(pfn) = pfn_of(pa) {
        unsafe { meta(pfn) }.flags.fetch_or(bits, Ordering::AcqRel);
    }
}

pub fn clear_flags(pa: u64, bits: u32) {
    if let Some(pfn) = pfn_of(pa) {
        unsafe { meta(pfn) }.flags.fetch_and(!bits, Ordering::AcqRel);
    }
}

/// (tracked shared frames, maximum reference count) for diagnostics.
/// This is a deliberate full scan; callers are `/proc`/test probes only.
pub fn stats() -> (u32, u32) {
    if !DB_READY.load(Ordering::Acquire) {
        return (0, 0);
    }
    let mut n = 0u32;
    let mut max = 0u32;
    let pages = page_count() as usize;
    for pfn in 0..pages {
        let r = unsafe { meta(pfn as u32) }.refs.load(Ordering::Relaxed);
        if r >= 2 {
            n += 1;
            if r > max {
                max = r;
            }
        }
    }
    (n, max)
}
