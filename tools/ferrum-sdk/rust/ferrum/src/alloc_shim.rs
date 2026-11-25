//! Global allocator and panic handler for SDK Rust programs.
//!
//! The allocator forwards to the C `malloc`/`free` in `libferrumc.a`, so a
//! Rust program and a C library in the same image share one heap and one set
//! of slabs.  `malloc(0)`/`free(null)` semantics are the C ones.
//!
//! Alignment above 16 bytes is honoured with `aligned_alloc`; Rust's allocator
//! API can request up to `Layout::align()` for over-aligned types.

use core::alloc::{GlobalAlloc, Layout};
use core::panic::PanicInfo;

use crate::abi;

extern "C" {
    fn malloc(n: usize) -> *mut u8;
    fn free(p: *mut u8);
    fn aligned_alloc(align: usize, n: usize) -> *mut u8;
}

pub struct FerrumAllocator;

unsafe impl GlobalAlloc for FerrumAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let align = layout.align();
        if align <= 16 {
            malloc(layout.size())
        } else {
            aligned_alloc(align, layout.size())
        }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, _layout: Layout) {
        free(ptr);
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        extern "C" {
            fn realloc(p: *mut u8, n: usize) -> *mut u8;
        }
        // C realloc preserves the old contents up to min(old, new).
        let _ = layout;
        realloc(ptr, new_size)
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        extern "C" {
            fn calloc(count: usize, size: usize) -> *mut u8;
        }
        calloc(1, layout.size())
    }
}

#[global_allocator]
static ALLOCATOR: FerrumAllocator = FerrumAllocator;

/// Panic: write a fixed message plus the panic location to fd 2 and exit 101.
///
/// There is no unwinding (`panic = "abort"` in the target spec) and no
/// backtrace machinery; the location is the useful part.
#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    let mut buf = [0u8; 256];
    let mut n = 0usize;
    let head = b"ferrum: rust panic: ";
    buf[..head.len()].copy_from_slice(head);
    n += head.len();
    if let Some(loc) = info.location() {
        n += copy_str(&mut buf[n..], loc.file().as_bytes());
        buf[n] = b':';
        n += 1;
        n += copy_u32(&mut buf[n..], loc.line());
        buf[n] = b'\n';
        n += 1;
    } else {
        buf[n] = b'\n';
        n += 1;
    }
    unsafe {
        abi::syscall3(abi::SYS_WRITE, 2, buf.as_ptr() as usize, n);
        abi::syscall1(abi::SYS_EXIT, 101);
    }
    loop {
        core::hint::spin_loop();
    }
}

fn copy_str(dst: &mut [u8], src: &[u8]) -> usize {
    let n = dst.len().min(src.len());
    dst[..n].copy_from_slice(&src[..n]);
    n
}

fn copy_u32(dst: &mut [u8], mut v: u32) -> usize {
    let mut tmp = [0u8; 10];
    let mut i = 0;
    if v == 0 {
        dst[0] = b'0';
        return 1;
    }
    while v > 0 {
        tmp[i] = b'0' + (v % 10) as u8;
        v /= 10;
        i += 1;
    }
    let n = i.min(dst.len());
    for k in 0..n {
        dst[k] = tmp[i - 1 - k];
    }
    n
}

// Allocation failure: `alloc` without `#[alloc_error_handler]` (unstable on
// stable rustc) routes through the C `abort()` below, which is reached from
// the `__rust_alloc_error_handler` shim that `alloc` calls.  The SDK does not
// try to recover from OOM: there is no swap and no overcommit policy to fall
// back to.

/// Abort with the SDK's message.  Kept as a Rust-callable symbol so `drop`
/// paths in the allocator shim can use it without a C dependency.
pub fn oom_abort() -> ! {
    let msg = b"ferrum: rust allocation failed\n";
    unsafe {
        abi::syscall3(abi::SYS_WRITE, 2, msg.as_ptr() as usize, msg.len());
        abi::syscall1(abi::SYS_EXIT, 134);
    }
    loop {
        core::hint::spin_loop();
    }
}
