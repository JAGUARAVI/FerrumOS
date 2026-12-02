//! `memfd_secret(2)` secret memory.
//!
//! Secret pages are allocated from a boot-reserved physical pool.  The pool
//! range is removed from the kernel identity (direct) map: its 2 MiB leaves
//! are split at boot, the individual 4 KiB leaves are cleared, and every Linux
//! PML4 created afterwards shares the resulting leaf table instead of mapping
//! the range again.  A secret page therefore has no direct-map alias in the
//! kernel or in any user address space; the only user mapping is the
//! `MAP_SHARED` mapping of the secret-memory descriptor.
//!
//! Kernel code that needs the bytes (read/write/ftruncate zeroing) uses a
//! bounded per-CPU scratch window installed supervisor-only in every address
//! space.  The window alias exists only inside the syscall that maps it, and
//! interrupts are disabled while it exists, so no user task can observe it.
//!
//! Semantics implemented: `O_CLOEXEC`, lazy page allocation, `ftruncate`
//! sizing (shrink is refused while the object is mapped), read/write through
//! the descriptor, `MAP_SHARED` mappings, no inheritance of mappings across
//! `fork`, and page release when the last descriptor and mapping reference
//! drops.  Limits: an 8 MiB pool, 64 objects; the pool is a bounded design
//! choice, not Linux's half-of-RAM limit.

use crate::cpu;
use crate::pmm;
use crate::smp;
use crate::sync::IrqSpinLock;
use crate::vmm;
use alloc::boxed::Box;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

const PAGE: u64 = 4096;
const POOL_MAX_PAGES: usize = 2048; // 8 MiB
const POOL_ALIGN_PAGES: usize = 512; // 2 MiB
const MAX_OBJECTS: usize = 64;

static POOL_PA: AtomicU64 = AtomicU64::new(0);
static POOL_PAGES: AtomicU32 = AtomicU32::new(0);
static SCRATCH_READY: AtomicBool = AtomicBool::new(false);

/// One bit per pool page.  The pool is a boot reservation, so the bitmap is a
/// fixed-size array rather than a heap allocation.
static PAGES_LOCK: IrqSpinLock = IrqSpinLock::new();
static mut POOL_USED: [u64; (POOL_MAX_PAGES + 63) / 64] =
    [0; (POOL_MAX_PAGES + 63) / 64];

struct SecretMem {
    used: bool,
    refs: u32,
    /// Mapped user pages; `ftruncate` shrink is refused while non-zero.
    maps: u32,
    size: u64,
    pages: Vec<u64>,
}

static OBJECT_LOCK: IrqSpinLock = IrqSpinLock::new();
static mut OBJECTS: [Option<Box<SecretMem>>; MAX_OBJECTS] = [const { None }; MAX_OBJECTS];

/// Reserve the pool and remove it from every direct map.  Runs once, before
/// SMP startup and before any user task exists.
pub fn init() {
    if POOL_PA.load(Ordering::Relaxed) != 0 {
        return;
    }
    if !vmm::init_secret_window() {
        crate::kprintln!("secretmem: scratch window unavailable; facility off");
        return;
    }
    SCRATCH_READY.store(true, Ordering::SeqCst);

    let want = POOL_MAX_PAGES + POOL_ALIGN_PAGES;
    let Some(base) = pmm::alloc_contig_below(want, 1024 * 1024 * 1024) else {
        crate::kprintln!("secretmem: no contiguous 1 GiB pool; facility off");
        SCRATCH_READY.store(false, Ordering::SeqCst);
        return;
    };
    let alloc_bytes = (want as u64) * PAGE;
    let aligned = (base + 2 * 1024 * 1024 - 1) & !(2 * 1024 * 1024 - 1);
    let pool_bytes = (POOL_MAX_PAGES as u64) * PAGE;
    // Give back the alignment head and the unused tail.
    let head = (aligned - base) / PAGE;
    if head != 0 {
        pmm::free_pages(base, head as usize);
    }
    let tail_start = aligned + pool_bytes;
    let alloc_end = base + alloc_bytes;
    if tail_start < alloc_end {
        pmm::free_pages(tail_start, ((alloc_end - tail_start) / PAGE) as usize);
    }

    // Split the identity map covering the pool and clear each leaf.
    if !unsafe { vmm::split_identity_2m_range(aligned, pool_bytes) } {
        pmm::free_pages(aligned, POOL_MAX_PAGES);
        SCRATCH_READY.store(false, Ordering::SeqCst);
        crate::kprintln!("secretmem: identity split failed; facility off");
        return;
    }
    let mut pa = aligned;
    while pa < aligned + pool_bytes {
        if !unsafe { vmm::clear_identity_4k(pa) } {
            // Put every cleared leaf back before the pages return to the PMM;
            // otherwise a recycled page would have no direct-map alias.
            let mut back = aligned;
            while back < pa {
                unsafe {
                    vmm::set_identity_4k(
                        back,
                        vmm::PRESENT | vmm::WRITE | vmm::GLOBAL | vmm::NX,
                    );
                }
                back += PAGE;
            }
            pmm::free_pages(aligned, POOL_MAX_PAGES);
            SCRATCH_READY.store(false, Ordering::SeqCst);
            crate::kprintln!("secretmem: direct-map removal failed at {:#x}; facility off", pa);
            return;
        }
        pa += PAGE;
    }
    POOL_PA.store(aligned, Ordering::SeqCst);
    POOL_PAGES.store(POOL_MAX_PAGES as u32, Ordering::SeqCst);
    crate::kprintln!(
        "secretmem: {} MiB pool at {:#x}, removed from the direct map",
        POOL_MAX_PAGES * 4 / 1024,
        aligned
    );
}

/// True when a usable, direct-map-free pool exists.
pub fn available() -> bool {
    POOL_PA.load(Ordering::Relaxed) != 0 && SCRATCH_READY.load(Ordering::Relaxed)
}

/// Physical range reserved by [`init`], or `(0, 0)` when disabled.  The Linux
/// PML4 builder uses this to share the split identity table (whose pool leaves
/// are already absent).
pub fn pool_range() -> (u64, u64) {
    let base = POOL_PA.load(Ordering::Relaxed);
    if base == 0 {
        (0, 0)
    } else {
        (base, base + (POOL_PAGES.load(Ordering::Relaxed) as u64) * PAGE)
    }
}

// ---------------------------------------------------------------------------
// Scratch mapping
// ---------------------------------------------------------------------------

unsafe fn with_scratch<R>(pa: u64, f: impl FnOnce(*mut u8) -> R) -> Option<R> {
    if !SCRATCH_READY.load(Ordering::Relaxed) {
        return None;
    }
    let flags = cpu::save_and_disable();
    let slot = smp::cpu_index().min(smp::MAX_CPUS - 1) as u64;
    let va = vmm::SECRET_SCRATCH_BASE + slot * PAGE;
    let pml4 = cpu::read_cr3_base();
    if !vmm::map_page(
        pml4,
        va,
        pa,
        vmm::PRESENT | vmm::WRITE | vmm::NX,
        || None,
    ) {
        cpu::restore_flags(flags);
        return None;
    }
    let out = f(va as *mut u8);
    vmm::unmap_page(pml4, va);
    cpu::restore_flags(flags);
    Some(out)
}

fn zero_page(pa: u64) -> bool {
    unsafe {
        with_scratch(pa, |p| {
            core::ptr::write_bytes(p, 0, PAGE as usize);
        })
        .is_some()
    }
}

fn copy_from_page(pa: u64, off: usize, out: &mut [u8]) -> bool {
    unsafe {
        with_scratch(pa, |p| {
            core::ptr::copy_nonoverlapping(p.add(off), out.as_mut_ptr(), out.len());
        })
        .is_some()
    }
}

fn copy_into_page(pa: u64, off: usize, data: &[u8]) -> bool {
    unsafe {
        with_scratch(pa, |p| {
            core::ptr::copy_nonoverlapping(data.as_ptr(), p.add(off), data.len());
        })
        .is_some()
    }
}

/// Copy bytes from a secret page into a kernel buffer.  Used by the generic
/// user-copy path when the destination PTE carries the `SECRET` software bit.
pub unsafe fn read_page(pa: u64, off: usize, out: &mut [u8]) -> bool {
    copy_from_page(pa, off, out)
}

/// Copy bytes from a kernel buffer into a secret page.
pub unsafe fn write_page(pa: u64, off: usize, data: &[u8]) -> bool {
    copy_into_page(pa, off, data)
}

// ---------------------------------------------------------------------------
// Pool allocation
// ---------------------------------------------------------------------------

fn pool_alloc() -> Option<u64> {
    let base = POOL_PA.load(Ordering::Relaxed);
    if base == 0 {
        return None;
    }
    let _g = PAGES_LOCK.lock();
    unsafe {
        for i in 0..POOL_MAX_PAGES {
            let w = i / 64;
            let b = 1u64 << (i % 64);
            if POOL_USED[w] & b == 0 {
                // Zero before publishing: a recycled page must never leak.
                let pa = base + (i as u64) * PAGE;
                if !zero_page(pa) {
                    return None;
                }
                POOL_USED[w] |= b;
                return Some(pa);
            }
        }
    }
    None
}

fn pool_free(pa: u64) {
    let base = POOL_PA.load(Ordering::Relaxed);
    if base == 0 || pa < base {
        return;
    }
    let i = ((pa - base) / PAGE) as usize;
    if i >= POOL_MAX_PAGES {
        return;
    }
    // Wipe before reuse so the next object starts from zero even if the
    // scratch mapping is the only way to reach the page.
    let _ = zero_page(pa);
    let _g = PAGES_LOCK.lock();
    unsafe {
        POOL_USED[i / 64] &= !(1u64 << (i % 64));
    }
}

// ---------------------------------------------------------------------------
// Objects
// ---------------------------------------------------------------------------

pub fn create() -> Option<u16> {
    if !available() {
        return None;
    }
    let _g = OBJECT_LOCK.lock();
    for i in 0..MAX_OBJECTS {
        let free = match unsafe { &OBJECTS[i] } {
            None => true,
            Some(o) => !o.used,
        };
        if free {
            unsafe {
                OBJECTS[i] = Some(Box::new(SecretMem {
                    used: true,
                    refs: 1,
                    maps: 0,
                    size: 0,
                    pages: Vec::new(),
                }));
            }
            return Some(i as u16);
        }
    }
    None
}

pub fn retain(id: u16, refs: u32) {
    if refs == 0 {
        return;
    }
    let _g = OBJECT_LOCK.lock();
    if let Some(Some(o)) = unsafe { OBJECTS.get_mut(id as usize) } {
        if o.used {
            o.refs = o.refs.saturating_add(refs);
        }
    }
}

pub fn release(id: u16, refs: u32) {
    let mut pages: Vec<u64> = Vec::new();
    let mut clear = false;
    {
        let _g = OBJECT_LOCK.lock();
        if let Some(slot) = unsafe { OBJECTS.get_mut(id as usize) } {
            if let Some(o) = slot {
                if o.used {
                    o.refs = o.refs.saturating_sub(refs);
                    if o.refs == 0 {
                        pages = core::mem::take(&mut o.pages);
                        clear = true;
                    }
                }
            }
            if clear {
                *slot = None;
            }
        }
    }
    for pa in pages {
        if pa != 0 {
            pool_free(pa);
        }
    }
}

pub fn add_map(id: u16, pages: u32) {
    if pages == 0 {
        return;
    }
    let _g = OBJECT_LOCK.lock();
    if let Some(Some(o)) = unsafe { OBJECTS.get_mut(id as usize) } {
        if o.used {
            o.refs = o.refs.saturating_add(pages);
            o.maps = o.maps.saturating_add(pages);
        }
    }
}

pub fn put_map(id: u16, pages: u32) {
    if pages == 0 {
        return;
    }
    let mut freed: Vec<u64> = Vec::new();
    let mut clear = false;
    {
        let _g = OBJECT_LOCK.lock();
        if let Some(slot) = unsafe { OBJECTS.get_mut(id as usize) } {
            if let Some(o) = slot {
                if o.used {
                    o.maps = o.maps.saturating_sub(pages);
                    o.refs = o.refs.saturating_sub(pages);
                    if o.refs == 0 {
                        freed = core::mem::take(&mut o.pages);
                        clear = true;
                    }
                }
            }
            if clear {
                *slot = None;
            }
        }
    }
    for pa in freed {
        if pa != 0 {
            pool_free(pa);
        }
    }
}

pub fn size(id: u16) -> u64 {
    let _g = OBJECT_LOCK.lock();
    match unsafe { OBJECTS.get(id as usize) } {
        Some(Some(o)) if o.used => o.size,
        _ => 0,
    }
}

pub fn truncate(id: u16, len: u64) -> Result<(), i32> {
    const EBUSY: i32 = -16;
    const ENOSPC: i32 = -28;
    let max = (POOL_PAGES.load(Ordering::Relaxed) as u64) * PAGE;
    if len > max {
        return Err(ENOSPC);
    }
    let _g = OBJECT_LOCK.lock();
    let Some(Some(o)) = (unsafe { OBJECTS.get_mut(id as usize) }) else {
        return Err(-22);
    };
    if !o.used {
        return Err(-22);
    }
    if len < o.size && o.maps != 0 {
        return Err(EBUSY);
    }
    let want = ((len + PAGE - 1) / PAGE) as usize;
    if o.pages.len() < want {
        if o.pages.try_reserve(want - o.pages.len()).is_err() {
            return Err(-12);
        }
        o.pages.resize(want, 0);
    } else if o.pages.len() > want {
        let tail: Vec<u64> = o.pages.drain(want..).collect();
        for pa in tail {
            if pa != 0 {
                pool_free(pa);
            }
        }
    }
    o.size = len;
    Ok(())
}

fn page_for_locked(o: &mut SecretMem, index: usize) -> Option<u64> {
    if index >= o.pages.len() {
        return None;
    }
    if o.pages[index] == 0 {
        o.pages[index] = pool_alloc()?;
    }
    Some(o.pages[index])
}

/// Physical page for `index`, allocated from the secret pool on demand.
pub fn page_for(id: u16, index: usize) -> Option<u64> {
    let _g = OBJECT_LOCK.lock();
    let Some(Some(o)) = (unsafe { OBJECTS.get_mut(id as usize) }) else {
        return None;
    };
    if !o.used || index >= o.pages.len() {
        return None;
    }
    page_for_locked(o, index)
}

pub fn read(id: u16, offset: u64, out: &mut [u8]) -> Result<usize, i32> {
    let _g = OBJECT_LOCK.lock();
    let Some(Some(o)) = (unsafe { OBJECTS.get_mut(id as usize) }) else {
        return Err(-22);
    };
    if !o.used {
        return Err(-22);
    }
    if offset >= o.size {
        return Ok(0);
    }
    let n = out.len().min((o.size - offset) as usize);
    let mut done = 0usize;
    while done < n {
        let cur = offset as usize + done;
        let idx = cur / PAGE as usize;
        let off = cur % PAGE as usize;
        let chunk = (PAGE as usize - off).min(n - done);
        let pa = page_for_locked(o, idx).ok_or(-12)?;
        if !copy_from_page(pa, off, &mut out[done..done + chunk]) {
            return Err(-5);
        }
        done += chunk;
    }
    Ok(n)
}

pub fn write(id: u16, offset: u64, data: &[u8]) -> Result<usize, i32> {
    let max = (POOL_PAGES.load(Ordering::Relaxed) as u64) * PAGE;
    let end = offset.saturating_add(data.len() as u64);
    if end > max {
        return Err(-28);
    }
    let _g = OBJECT_LOCK.lock();
    let Some(Some(o)) = (unsafe { OBJECTS.get_mut(id as usize) }) else {
        return Err(-22);
    };
    if !o.used {
        return Err(-22);
    }
    let want = ((end + PAGE - 1) / PAGE) as usize;
    if o.pages.len() < want {
        if o.pages.try_reserve(want - o.pages.len()).is_err() {
            return Err(-12);
        }
        o.pages.resize(want, 0);
    }
    let mut done = 0usize;
    while done < data.len() {
        let cur = offset as usize + done;
        let idx = cur / PAGE as usize;
        let off = cur % PAGE as usize;
        let chunk = (PAGE as usize - off).min(data.len() - done);
        let pa = page_for_locked(o, idx).ok_or(-28)?;
        if !copy_into_page(pa, off, &data[done..done + chunk]) {
            return Err(-5);
        }
        done += chunk;
    }
    if end > o.size {
        o.size = end;
    }
    Ok(data.len())
}
