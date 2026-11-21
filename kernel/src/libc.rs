//! Freestanding mem* routines used by rustc's codegen.
//! Written with rep prefixes; no libc is linked.

use core::arch::asm;

#[allow(unused_assignments)]
#[no_mangle]
pub unsafe extern "C" fn memcpy(dst: *mut u8, src: *const u8, n: usize) -> *mut u8 {
    let mut d = dst as usize;
    let mut s = src as usize;
    let mut c = n;
    if c != 0 {
        asm!(
            "rep movsb",
            inout("rdi") d,
            in("rsi") s,
            inout("rcx") c,
            options(nostack)
        );
    }
    dst
}

#[allow(unused_assignments)]
#[no_mangle]
pub unsafe extern "C" fn memset(dst: *mut u8, value: i32, n: usize) -> *mut u8 {
    let mut d = dst as usize;
    let mut c = n;
    if c != 0 {
        asm!(
            "rep stosb",
            inout("rdi") d,
            in("eax") value as u32,
            inout("rcx") c,
            options(nostack)
        );
    }
    dst
}

#[allow(unused_assignments)]
#[no_mangle]
pub unsafe extern "C" fn memmove(dst: *mut u8, src: *const u8, n: usize) -> *mut u8 {
    if dst as usize <= src as usize || dst as usize >= src as usize + n {
        return memcpy(dst, src, n);
    }
    let mut d = dst as usize + n;
    let mut s = src as usize + n;
    let mut c = n;
    if c != 0 {
        asm!(
            "std",
            "rep movsb",
            "cld",
            inout("rdi") d,
            inout("rsi") s,
            inout("rcx") c,
            options(nostack)
        );
    }
    dst
}

#[no_mangle]
pub unsafe extern "C" fn memcmp(a: *const u8, b: *const u8, n: usize) -> i32 {
    let mut i = 0;
    while i < n {
        let x = *a.add(i);
        let y = *b.add(i);
        if x != y {
            return x as i32 - y as i32;
        }
        i += 1;
    }
    0
}

#[no_mangle]
pub unsafe extern "C" fn bcmp(a: *const u8, b: *const u8, n: usize) -> i32 {
    memcmp(a, b, n)
}

#[no_mangle]
pub unsafe extern "C" fn strlen(s: *const u8) -> usize {
    let mut n = 0;
    while *s.add(n) != 0 {
        n += 1;
    }
    n
}
