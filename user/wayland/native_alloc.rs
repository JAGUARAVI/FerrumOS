//! Bounded first-fit heap for the native Wayland compositor and test client.
//!
//! `no_std` + `alloc` needs a global allocator.  This is the same design as
//! the Boa runtime heap: 1 MiB chunks from the native `SYS_MMAP` (23) arena,
//! an address-sorted free list with coalescing, a 32-byte allocation header
//! and a single-BSP spin lock.  It never calls libc or the Linux ABI.
//!
//! The compositor's live heap is small (object tables and message payloads);
//! shm pools and the DRM dumb buffer are `mmap_fd` mappings outside the heap.

use core::sync::atomic::{AtomicBool, Ordering};

const PAGE: usize = 4096;
const CHUNK: usize = 1024 * 1024;
const FREE_HDR: usize = 16;
const ALLOC_HDR: usize = 32;
const MIN_SPLIT: usize = FREE_HDR + 16;
const MAGIC: usize = 0x424f_414a_5352_5453; // "BOAJSRTS"

#[repr(C)]
struct FreeBlock {
    size: usize,
    next: *mut FreeBlock,
}

#[repr(C)]
struct AllocHeader {
    size: usize,
    total: usize,
    block: *mut u8,
    magic: usize,
}

static LOCK: AtomicBool = AtomicBool::new(false);

static mut FREE: *mut FreeBlock = core::ptr::null_mut();
static mut CHUNKS: usize = 0;
static mut TOTAL: usize = 0;

#[inline]
fn lock() {
    while LOCK
        .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        core::hint::spin_loop();
    }
}

#[inline]
fn unlock() {
    LOCK.store(false, Ordering::Release);
}

#[inline]
fn align_up(x: usize, a: usize) -> usize {
    (x + a - 1) & !(a - 1)
}

unsafe fn insert_free(ptr: *mut u8, size: usize) {
    if ptr.is_null() || size < FREE_HDR {
        return;
    }
    let block = ptr as *mut FreeBlock;
    unsafe {
        (*block).size = size;
        (*block).next = core::ptr::null_mut();
    }

    let mut prev: *mut FreeBlock = core::ptr::null_mut();
    let mut cur = unsafe { FREE };
    while !cur.is_null() && (cur as usize) < (block as usize) {
        prev = cur;
        cur = unsafe { (*cur).next };
    }

    unsafe {
        (*block).next = cur;
        if prev.is_null() {
            FREE = block;
        } else {
            (*prev).next = block;
        }
    }

    // Coalesce with the next block.
    if !cur.is_null() {
        let end = block as usize + unsafe { (*block).size };
        if end == cur as usize {
            unsafe {
                (*block).size += (*cur).size;
                (*block).next = (*cur).next;
            }
        }
    }

    // Coalesce with the previous block.
    if !prev.is_null() {
        let end = prev as usize + unsafe { (*prev).size };
        if end == block as usize {
            unsafe {
                (*prev).size += (*block).size;
                (*prev).next = (*block).next;
            }
        }
    }
}

unsafe fn grow(min: usize) -> bool {
    let Some(need) = min.checked_add(ALLOC_HDR + PAGE) else {
        return false;
    };
    let mut len = CHUNK.max(need);
    len = align_up(len, PAGE);
    // Native SYS_MMAP (23) uses its own prot bits: 1 = writable, 2 = exec.
    // This is deliberately not PROT_WRITE (2), which is the mmap_fd bit.
    const NATIVE_MAP_WRITE: u32 = 1;
    let p = crate::mmap(len, NATIVE_MAP_WRITE);
    if p <= 0 {
        return false;
    }
    unsafe {
        CHUNKS += 1;
        TOTAL += len;
        insert_free(p as *mut u8, len);
    }
    true
}

unsafe fn alloc_impl(size: usize, align: usize) -> *mut u8 {
    let size = size.max(1);
    let align = align.max(16).next_power_of_two();

    loop {
        let mut prev: *mut FreeBlock = core::ptr::null_mut();
        let mut cur = unsafe { FREE };
        while !cur.is_null() {
            let base = cur as usize;
            let block_size = unsafe { (*cur).size };
            let data = align_up(base + ALLOC_HDR, align);
            let Some(data_end) = data.checked_add(size) else {
                return core::ptr::null_mut();
            };
            if data_end <= base + block_size {
                // The header is ALWAYS immediately before the returned data
                // pointer.  dealloc_impl has no other way to find it; the old
                // code stored it at `total_start`, which differed whenever
                // the alignment prefix was absorbed, so deallocation read a
                // shifted window and either leaked or inserted a bogus block.
                let hdr_addr = data - ALLOC_HDR;
                let keep_prefix = hdr_addr - base >= MIN_SPLIT;
                let total_start = if keep_prefix { hdr_addr } else { base };

                let mut total_end = data_end;
                let suffix = base + block_size - total_end;
                if suffix < MIN_SPLIT {
                    total_end = base + block_size;
                }

                let total = total_end - total_start;

                // Unlink the block.
                unsafe {
                    if prev.is_null() {
                        FREE = (*cur).next;
                    } else {
                        (*prev).next = (*cur).next;
                    }
                }

                // Reinsert the alignment prefix only when it stays free; the
                // rest of [base, hdr_addr) belongs to this allocation.
                if keep_prefix {
                    unsafe { insert_free(base as *mut u8, hdr_addr - base) };
                }
                if total_end < base + block_size {
                    unsafe { insert_free(total_end as *mut u8, base + block_size - total_end) };
                }

                let hdr = hdr_addr as *mut AllocHeader;
                unsafe {
                    (*hdr).size = size;
                    (*hdr).total = total;
                    (*hdr).block = total_start as *mut u8;
                    (*hdr).magic = MAGIC;
                }
                return data as *mut u8;
            }
            prev = cur;
            cur = unsafe { (*cur).next };
        }

        if !unsafe { grow(size.saturating_add(align).saturating_add(ALLOC_HDR)) } {
            return core::ptr::null_mut();
        }
    }
}

unsafe fn dealloc_impl(ptr: *mut u8) {
    if ptr.is_null() {
        return;
    }
    let hdr = (ptr as usize - ALLOC_HDR) as *mut AllocHeader;
    let magic = unsafe { (*hdr).magic };
    if magic != MAGIC {
        return;
    }
    let block = unsafe { (*hdr).block };
    let total = unsafe { (*hdr).total };
    unsafe {
        (*hdr).magic = 0;
        insert_free(block, total);
    }
}

fn ferrum_alloc(size: usize, align: usize) -> *mut u8 {
    lock();
    let p = unsafe { alloc_impl(size, align) };
    unlock();
    p
}

fn ferrum_dealloc(ptr: *mut u8, _size: usize, _align: usize) {
    lock();
    unsafe { dealloc_impl(ptr) };
    unlock();
}

fn ferrum_realloc(
    ptr: *mut u8,
    old_size: usize,
    align: usize,
    new_size: usize,
) -> *mut u8 {
    if ptr.is_null() {
        return ferrum_alloc(new_size, align);
    }
    if new_size <= old_size {
        return ptr;
    }
    lock();
    let np = unsafe { alloc_impl(new_size, align) };
    if !np.is_null() {
        unsafe {
            core::ptr::copy_nonoverlapping(ptr, np, old_size);
            dealloc_impl(ptr);
        }
    }
    unlock();
    np
}


struct Global;

unsafe impl core::alloc::GlobalAlloc for Global {
    unsafe fn alloc(&self, layout: core::alloc::Layout) -> *mut u8 {
        ferrum_alloc(layout.size(), layout.align())
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: core::alloc::Layout) {
        ferrum_dealloc(ptr, layout.size(), layout.align())
    }
    unsafe fn realloc(
        &self,
        ptr: *mut u8,
        layout: core::alloc::Layout,
        new_size: usize,
    ) -> *mut u8 {
        ferrum_realloc(ptr, layout.size(), layout.align(), new_size)
    }
}

#[global_allocator]
static ALLOC: Global = Global;
