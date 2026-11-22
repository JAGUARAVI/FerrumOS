//! Global allocator for FerrumOS user programs that link rustls.
//!
//! The browser already uses the anonymous-mmap window for its framebuffer and
//! PNG arenas, so this heap grows with `brk` instead.  The kernel maps fresh
//! zero pages up to the stack guard; the linked-list allocator is the same one
//! used by rust-embedded projects.  It is single-BSP safe; `LockedHeap` still
//! provides the `GlobalAlloc` locking required by `alloc`.

#![no_std]

use core::sync::atomic::{AtomicUsize, Ordering};
use linked_list_allocator::LockedHeap;

#[global_allocator]
static ALLOCATOR: LockedHeap = LockedHeap::empty();

static HEAP_START: AtomicUsize = AtomicUsize::new(0);
static HEAP_SIZE: AtomicUsize = AtomicUsize::new(0);

const SYS_BRK: usize = 7;

fn brk(new_break: usize) -> isize {
    let ret: usize;
    unsafe {
        core::arch::asm!(
            "syscall",
            inlateout("rax") SYS_BRK => ret,
            in("rdi") new_break,
            lateout("rcx") _,
            lateout("r11") _,
            options(nostack)
        );
    }
    ret as isize
}

/// Reserve `size` bytes from the program break and hand them to the global
/// allocator.  Returns false if the kernel refuses the growth or the size is
/// implausible.  Safe to call once at startup; repeated calls are a no-op.
pub fn init(size: usize) -> bool {
    if HEAP_START.load(Ordering::Acquire) != 0 {
        return true;
    }
    if size < 4096 || size > 32 * 1024 * 1024 {
        return false;
    }
    let cur = brk(0);
    if cur < 0 {
        return false;
    }
    let start = (cur as usize + 4095) & !4095;
    let end = start + size;
    let got = brk(end);
    if got < 0 || (got as usize) < end {
        return false;
    }
    // SAFETY: the kernel mapped [start, end) read/write for this task and the
    // region is not used by anything else; init is called once.
    unsafe { ALLOCATOR.lock().init(start as *mut u8, size) };
    HEAP_START.store(start, Ordering::Release);
    HEAP_SIZE.store(size, Ordering::Release);
    true
}

pub fn heap_start() -> usize {
    HEAP_START.load(Ordering::Acquire)
}

pub fn heap_size() -> usize {
    HEAP_SIZE.load(Ordering::Acquire)
}
