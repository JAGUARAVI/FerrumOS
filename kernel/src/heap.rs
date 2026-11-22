//! Kernel heap: page-backed slab caches for small objects, 2 MiB-aligned
//! huge-page allocations for large ones, and contiguous 4 KiB page runs as
//! the fallback. Fast path is a single freelist pop.

use crate::pmm;
use crate::sync::IrqSpinLock;
use crate::vmm;
use core::ptr;

pub const CACHE_SIZES: [usize; 8] = [16, 32, 64, 128, 256, 512, 1024, 2048];
const SLAB_MAGIC: u32 = 0x5AB5_AB00;
const LARGE_MAGIC: u64 = 0x4645_5252_4D4C_4152; // "FERRLARG"
const LARGE_HEADER: usize = 64;
const SLAB_HEADER: usize = 32;

/// At or above this size an allocation asks the PMM for a 2 MiB-aligned run
/// and is tracked as a huge allocation.  Small/slab allocations and the
/// fallback path are unchanged.
pub const HUGE_ALLOC_THRESHOLD: usize = 2 * 1024 * 1024;
const HUGE_ALLOC_SIZE: usize = 2 * 1024 * 1024;
const HUGE_ALIGN_PAGES: usize = HUGE_ALLOC_SIZE / pmm::PAGE as usize;
/// Concurrent huge allocations tracked without heap metadata inside the
/// caller's buffer.  64 entries is 1.5 KiB of `.bss`; when it is full the
/// allocation falls back to the inline-header 4 KiB-run path.
const HUGE_SLOTS: usize = 64;

#[derive(Clone, Copy)]
struct HugeAlloc {
    start: u64,
    pages: u64,
    size: u64,
}

const EMPTY_HUGE: HugeAlloc = HugeAlloc {
    start: 0,
    pages: 0,
    size: 0,
};

static mut HUGE_ALLOCS: [HugeAlloc; HUGE_SLOTS] = [EMPTY_HUGE; HUGE_SLOTS];

#[derive(Clone, Copy, Default)]
struct HugeCounters {
    allocs: u64,
    frees: u64,
    fallbacks: u64,
    failures: u64,
}
static mut HUGE_COUNTERS: HugeCounters = HugeCounters {
    allocs: 0,
    frees: 0,
    fallbacks: 0,
    failures: 0,
};

static HEAP_LOCK: IrqSpinLock = IrqSpinLock::new();

#[repr(C)]
struct Slab {
    magic: u32,
    obj_size: u16,
    capacity: u16,
    free: u16,
    _pad: u16,
    next: *mut Slab,
    freelist: *mut u8,
}

#[repr(C)]
struct LargeHeader {
    magic: u64,
    size: u64,
    pages: u64,
    pa: u64,
}

#[repr(C)]
struct Cache {
    obj_size: u16,
    _pad: u16,
    slabs: *mut Slab,
    current: *mut Slab,
    total_objs: u64,
    free_objs: u64,
    allocs: u64,
    frees: u64,
}

static mut CACHES: [Cache; 8] = [const {
    Cache {
        obj_size: 0,
        _pad: 0,
        slabs: ptr::null_mut(),
        current: ptr::null_mut(),
        total_objs: 0,
        free_objs: 0,
        allocs: 0,
        frees: 0,
    }
}; 8];

static mut INITIALIZED: bool = false;

pub unsafe fn init() {
    for (i, size) in CACHE_SIZES.iter().enumerate() {
        CACHES[i].obj_size = *size as u16;
        CACHES[i].slabs = ptr::null_mut();
        CACHES[i].current = ptr::null_mut();
        CACHES[i].total_objs = 0;
        CACHES[i].free_objs = 0;
        CACHES[i].allocs = 0;
        CACHES[i].frees = 0;
    }
    for e in HUGE_ALLOCS.iter_mut() {
        *e = EMPTY_HUGE;
    }
    HUGE_COUNTERS = HugeCounters::default();
    INITIALIZED = true;
}

fn cache_for(size: usize) -> Option<usize> {
    for (i, s) in CACHE_SIZES.iter().enumerate() {
        if size <= *s {
            return Some(i);
        }
    }
    None
}

unsafe fn format_slab(page: u64, obj_size: usize) -> *mut Slab {
    let slab = page as *mut Slab;
    let start = ((page as usize + SLAB_HEADER + 15) & !15) as *mut u8;
    let capacity = (pmm::PAGE as usize - (start as usize - page as usize)) / obj_size;
    (*slab).magic = SLAB_MAGIC;
    (*slab).obj_size = obj_size as u16;
    (*slab).capacity = capacity as u16;
    (*slab).free = capacity as u16;
    (*slab)._pad = 0;
    (*slab).next = ptr::null_mut();
    (*slab).freelist = if capacity > 0 { start } else { ptr::null_mut() };

    for i in 0..capacity {
        let obj = start.add(i * obj_size);
        let next = if i + 1 < capacity {
            start.add((i + 1) * obj_size)
        } else {
            ptr::null_mut()
        };
        *(obj as *mut *mut u8) = next;
    }
    slab
}

unsafe fn grow_cache(idx: usize) -> *mut Slab {
    let page = match pmm::alloc_page() {
        Some(p) => p,
        None => return ptr::null_mut(),
    };
    let slab = format_slab(page, CACHES[idx].obj_size as usize);
    (*slab).next = CACHES[idx].slabs;
    CACHES[idx].slabs = slab;
    CACHES[idx].current = slab;
    CACHES[idx].total_objs += (*slab).capacity as u64;
    CACHES[idx].free_objs += (*slab).capacity as u64;
    slab
}

unsafe fn alloc_small(idx: usize) -> *mut u8 {
    let cache = &mut CACHES[idx];
    let mut slab = cache.current;
    if slab.is_null() || (*slab).free == 0 {
        // Search existing slabs for a partial one.
        let mut s = cache.slabs;
        while !s.is_null() {
            if (*s).free > 0 {
                slab = s;
                cache.current = s;
                break;
            }
            s = (*s).next;
        }
        if slab.is_null() || (*slab).free == 0 {
            slab = grow_cache(idx);
            if slab.is_null() {
                return ptr::null_mut();
            }
        }
    }
    let obj = (*slab).freelist;
    if obj.is_null() {
        return ptr::null_mut();
    }
    (*slab).freelist = *(obj as *mut *mut u8);
    (*slab).free -= 1;
    cache.free_objs = cache.free_objs.saturating_sub(1);
    cache.allocs += 1;
    obj
}

unsafe fn huge_slot() -> Option<usize> {
    for (i, e) in HUGE_ALLOCS.iter().enumerate() {
        if e.start == 0 {
            return Some(i);
        }
    }
    None
}

unsafe fn huge_lookup(p: *mut u8) -> Option<usize> {
    if (p as u64) % HUGE_ALLOC_SIZE as u64 != 0 {
        return None;
    }
    for (i, e) in HUGE_ALLOCS.iter().enumerate() {
        if e.start != 0 && e.start == p as u64 {
            return Some(i);
        }
    }
    None
}

/// Large allocation with a 2 MiB-aligned physical run, mapped by the kernel
/// identity map's huge leaves.  The returned pointer is the run base, so a
/// 4 MiB request occupies exactly two 2 MiB pages and a 64 MiB request
/// occupies exactly 32.  Metadata lives in `HUGE_ALLOCS`, never in the
/// caller's buffer, which keeps the whole allocation huge-page aligned.
unsafe fn alloc_huge(size: usize) -> *mut u8 {
    let rounded = match size.checked_add(HUGE_ALLOC_SIZE - 1) {
        Some(v) => v & !(HUGE_ALLOC_SIZE - 1),
        None => {
            HUGE_COUNTERS.failures += 1;
            return ptr::null_mut();
        }
    };
    if !vmm::huge_2m_supported() {
        HUGE_COUNTERS.fallbacks += 1;
        return ptr::null_mut();
    }
    let slot = match huge_slot() {
        Some(s) => s,
        None => {
            HUGE_COUNTERS.fallbacks += 1;
            return ptr::null_mut();
        }
    };
    let pages = rounded / pmm::PAGE as usize;
    let pa = match pmm::alloc_contig_aligned(pages, HUGE_ALIGN_PAGES) {
        Some(p) => p,
        None => {
            HUGE_COUNTERS.fallbacks += 1;
            return ptr::null_mut();
        }
    };
    if !vmm::ensure_identity_huge_2m(pa, rounded as u64) {
        pmm::free_pages(pa, pages);
        HUGE_COUNTERS.fallbacks += 1;
        return ptr::null_mut();
    }
    HUGE_ALLOCS[slot] = HugeAlloc {
        start: pa,
        pages: pages as u64,
        size: size as u64,
    };
    HUGE_COUNTERS.allocs += 1;
    pa as *mut u8
}

/// Legacy large-allocation path: an inline 64-byte header in front of a
/// contiguous run that is only page-aligned.  Still used for sizes below
/// `HUGE_ALLOC_THRESHOLD`, when no 2 MiB-aligned run exists and the tracker
/// table is full, and by the benchmark's forced-fallback test.
unsafe fn alloc_large_4k(size: usize) -> *mut u8 {
    let total = match size.checked_add(LARGE_HEADER) {
        Some(v) => v,
        None => {
            HUGE_COUNTERS.failures += 1;
            return ptr::null_mut();
        }
    };
    let pages = match total.checked_add(pmm::PAGE as usize - 1) {
        Some(v) => v / pmm::PAGE as usize,
        None => {
            HUGE_COUNTERS.failures += 1;
            return ptr::null_mut();
        }
    };
    if pages > pmm::MAX_CONTIG_PAGES {
        HUGE_COUNTERS.failures += 1;
        return ptr::null_mut();
    }
    let pa = match pmm::alloc_contig(pages) {
        Some(p) => p,
        None => {
            HUGE_COUNTERS.failures += 1;
            return ptr::null_mut();
        }
    };
    let header = pa as *mut LargeHeader;
    (*header).magic = LARGE_MAGIC;
    (*header).size = size as u64;
    (*header).pages = pages as u64;
    (*header).pa = pa;
    (pa as usize + LARGE_HEADER) as *mut u8
}

unsafe fn alloc_large(size: usize) -> *mut u8 {
    if size >= HUGE_ALLOC_THRESHOLD {
        let p = alloc_huge(size);
        if !p.is_null() {
            return p;
        }
    }
    alloc_large_4k(size)
}

/// Bridge the kernel heap into Rust's `alloc` crate so `Vec`, `String`, and
/// friends work in kernel and userspace-loading code.
pub struct KernelAllocator;

unsafe impl core::alloc::GlobalAlloc for KernelAllocator {
    unsafe fn alloc(&self, layout: core::alloc::Layout) -> *mut u8 {
        // Slab objects are 16-byte aligned; larger alignments fall back to a
        // fresh page-aligned large allocation path via kmalloc is not
        // guaranteed, so refuse rather than hand back a misaligned pointer.
        if layout.align() > 16 {
            return ptr::null_mut();
        }
        kmalloc(layout.size().max(1))
    }

    unsafe fn dealloc(&self, p: *mut u8, _layout: core::alloc::Layout) {
        kfree(p);
    }

    unsafe fn realloc(
        &self,
        p: *mut u8,
        layout: core::alloc::Layout,
        new_size: usize,
    ) -> *mut u8 {
        if layout.align() > 16 {
            return ptr::null_mut();
        }
        krealloc(p, new_size.max(1))
    }
}

#[global_allocator]
static KERNEL_ALLOCATOR: KernelAllocator = KernelAllocator;

pub fn kmalloc(size: usize) -> *mut u8 {
    if size == 0 || !unsafe { INITIALIZED } {
        return ptr::null_mut();
    }
    let _g = HEAP_LOCK.lock();
    unsafe {
        if let Some(idx) = cache_for(size) {
            alloc_small(idx)
        } else {
            alloc_large(size)
        }
    }
}

pub fn kzalloc(size: usize) -> *mut u8 {
    let p = kmalloc(size);
    if !p.is_null() {
        unsafe { ptr::write_bytes(p, 0, size) };
    }
    p
}

/// Allocate through the legacy 4 KiB-run path, bypassing the huge path.  Used
/// by the benchmark/fallback test; callers free the result with `kfree`.
pub unsafe fn kmalloc_legacy(size: usize) -> *mut u8 {
    if size == 0 || !INITIALIZED {
        return ptr::null_mut();
    }
    let _g = HEAP_LOCK.lock();
    if let Some(idx) = cache_for(size) {
        alloc_small(idx)
    } else {
        alloc_large_4k(size)
    }
}

#[derive(Clone, Copy, Default)]
pub struct HugeStats {
    pub supported: bool,
    pub threshold: usize,
    pub slots: usize,
    pub active: u64,
    pub active_bytes: u64,
    pub allocs: u64,
    pub frees: u64,
    pub fallbacks: u64,
    pub failures: u64,
}

/// Snapshot of the 2 MiB huge-allocation tracker.
pub fn huge_stats() -> HugeStats {
    let _g = HEAP_LOCK.lock();
    let mut s = HugeStats {
        supported: vmm::huge_2m_supported(),
        threshold: HUGE_ALLOC_THRESHOLD,
        slots: HUGE_SLOTS,
        ..Default::default()
    };
    unsafe {
        for e in HUGE_ALLOCS.iter() {
            if e.start != 0 {
                s.active += 1;
                s.active_bytes += e.pages * pmm::PAGE;
            }
        }
        s.allocs = HUGE_COUNTERS.allocs;
        s.frees = HUGE_COUNTERS.frees;
        s.fallbacks = HUGE_COUNTERS.fallbacks;
        s.failures = HUGE_COUNTERS.failures;
    }
    s
}

pub unsafe fn kfree(p: *mut u8) {
    if p.is_null() || !INITIALIZED {
        return;
    }
    let _g = HEAP_LOCK.lock();
    if let Some(i) = huge_lookup(p) {
        let e = HUGE_ALLOCS[i];
        HUGE_ALLOCS[i] = EMPTY_HUGE;
        HUGE_COUNTERS.frees += 1;
        pmm::free_pages(e.start, e.pages as usize);
        return;
    }
    let page = (p as usize) & !0xfff;
    let slab = page as *mut Slab;
    if (*slab).magic == SLAB_MAGIC {
        let obj_size = (*slab).obj_size as usize;
        let start = ((page + SLAB_HEADER + 15) & !15) as usize;
        let off = p as usize;
        if obj_size == 0 || off < start {
            return;
        }
        if (off - start) % obj_size != 0 {
            return;
        }
        if (*slab).free as u32 >= (*slab).capacity as u32 {
            return; // double free guard
        }
        *(p as *mut *mut u8) = (*slab).freelist;
        (*slab).freelist = p;
        (*slab).free += 1;
        // Find the owning cache via object size.
        for c in CACHES.iter_mut() {
            if c.obj_size as usize == obj_size {
                c.free_objs += 1;
                c.frees += 1;
                break;
            }
        }
        return;
    }

    if (p as usize) >= LARGE_HEADER {
        let header = (p as usize - LARGE_HEADER) as *mut LargeHeader;
        if (*header).magic == LARGE_MAGIC {
            let pages = (*header).pages as usize;
            let pa = (*header).pa;
            (*header).magic = 0;
            crate::pmm::free_pages(pa, pages);
        }
    }
}

pub unsafe fn ksize(p: *mut u8) -> usize {
    if p.is_null() {
        return 0;
    }
    let _g = HEAP_LOCK.lock();
    if let Some(i) = huge_lookup(p) {
        return HUGE_ALLOCS[i].size as usize;
    }
    let page = (p as usize) & !0xfff;
    let slab = page as *mut Slab;
    if (*slab).magic == SLAB_MAGIC {
        return (*slab).obj_size as usize;
    }
    if (p as usize) >= LARGE_HEADER {
        let header = (p as usize - LARGE_HEADER) as *mut LargeHeader;
        if (*header).magic == LARGE_MAGIC {
            return (*header).size as usize;
        }
    }
    0
}

pub unsafe fn krealloc(p: *mut u8, new_size: usize) -> *mut u8 {
    if p.is_null() {
        return kmalloc(new_size);
    }
    if new_size == 0 {
        kfree(p);
        return ptr::null_mut();
    }
    let old = ksize(p);
    if new_size <= old {
        return p;
    }
    let np = kmalloc(new_size);
    if np.is_null() {
        return ptr::null_mut();
    }
    ptr::copy_nonoverlapping(p, np, old.min(new_size));
    kfree(p);
    np
}

#[derive(Clone, Copy, Default)]
pub struct HeapStats {
    pub allocs: u64,
    pub frees: u64,
    pub total_objs: u64,
    pub free_objs: u64,
    pub bytes_in_use: u64,
}

pub fn stats() -> HeapStats {
    let _g = HEAP_LOCK.lock();
    let mut s = HeapStats::default();
    unsafe {
        for c in CACHES.iter() {
            s.allocs += c.allocs;
            s.frees += c.frees;
            s.total_objs += c.total_objs;
            s.free_objs += c.free_objs;
            let used = c.total_objs.saturating_sub(c.free_objs) as usize;
            s.bytes_in_use += (used * c.obj_size as usize) as u64;
        }
    }
    s
}

pub unsafe fn cache_stats() -> [(usize, u64, u64, u64); 8] {
    let _g = HEAP_LOCK.lock();
    let mut out = [(0usize, 0u64, 0u64, 0u64); 8];
    for (i, c) in CACHES.iter().enumerate() {
        out[i] = (
            c.obj_size as usize,
            c.total_objs,
            c.free_objs,
            c.allocs,
        );
    }
    out
}

/// Validate the heap by allocating a mixed set of blocks, filling them with a
/// pattern, verifying, and freeing. Returns (rounds, bytes).
pub unsafe fn stress(rounds: usize) -> bool {
    const SLOTS: usize = 64;
    let mut ptrs = [ptr::null_mut::<u8>(); SLOTS];
    let mut sizes = [0usize; SLOTS];
    for round in 0..rounds {
        for i in 0..SLOTS {
            if !ptrs[i].is_null() {
                continue;
            }
            let size = 8 + ((i * 37 + round * 13) % 4096);
            let p = kmalloc(size);
            if p.is_null() {
                return false;
            }
            ptr::write_bytes(p, (i as u8).wrapping_add(round as u8), size);
            ptrs[i] = p;
            sizes[i] = size;
        }
        // Free every other slot and verify the rest.
        for i in (0..SLOTS).step_by(2) {
            if !ptrs[i].is_null() {
                let mut ok = true;
                for j in 0..sizes[i] {
                    if *ptrs[i].add(j) != (i as u8).wrapping_add(round as u8) {
                        ok = false;
                        break;
                    }
                }
                if !ok {
                    return false;
                }
                kfree(ptrs[i]);
                ptrs[i] = ptr::null_mut();
            }
        }
        for i in (1..SLOTS).step_by(2) {
            if !ptrs[i].is_null() {
                kfree(ptrs[i]);
                ptrs[i] = ptr::null_mut();
            }
        }
    }
    true
}
