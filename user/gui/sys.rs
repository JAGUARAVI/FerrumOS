// Syscall compatibility shims.
//
// Kernel bug (reported, not patched here — user land must not modify kernel
// source): dispatch() maps SYS_OPEN and SYS_UNAME to `sys_open(b, c)` /
// `sys_uname(b, c)`, i.e. it reads the buffer pointer from RSI and the length
// from RDX instead of the documented RDI/RSI.  userlib's `open()`/`uname()`
// put the pointer in RDI, so those two syscalls always fail with EFAULT/EINVAL.
//
// These wrappers issue the call with the register layout the running kernel
// actually reads, and fall back to the documented wrappers if that fails (so
// the desktop keeps working once the kernel side is fixed).

use core::arch::asm;

const SYS_OPEN: usize = 8;
const SYS_UNAME: usize = 12;

const EFAULT: isize = -5;
const EINVAL: isize = -1;

#[inline]
fn raw_open(path: &[u8], flags: usize) -> isize {
    let ret: isize;
    unsafe {
        asm!(
            "int 0x80",
            inlateout("rax") SYS_OPEN => ret,
            in("rdi") flags,
            in("rsi") path.as_ptr(),
            in("rdx") path.len(),
            options(nostack)
        );
    }
    ret
}

#[inline]
fn raw_uname(buf: &mut [u8]) -> isize {
    let ret: isize;
    unsafe {
        asm!(
            "int 0x80",
            inlateout("rax") SYS_UNAME => ret,
            in("rdi") 0usize,
            in("rsi") buf.as_mut_ptr(),
            in("rdx") buf.len(),
            options(nostack)
        );
    }
    ret
}

/// open(2) that works with both the current (buggy) and the fixed kernel.
pub fn open(path: &[u8], flags: usize) -> isize {
    let r = raw_open(path, flags);
    if r >= 0 {
        return r;
    }
    if r == EFAULT || r == EINVAL {
        // Kernel reads RDI/RSI: retry through the documented wrapper.
        return crate::open(path, flags);
    }
    r
}

/// uname(2) that works with both the current (buggy) and the fixed kernel.
pub fn uname(buf: &mut [u8]) -> isize {
    let r = raw_uname(buf);
    if r >= 0 {
        return r;
    }
    if r == EFAULT || r == EINVAL {
        return crate::uname(buf);
    }
    r
}

/// Read an entire file into `out`; returns the number of bytes read (or a
/// negative errno).
pub fn read_file(path: &[u8], out: &mut [u8]) -> isize {
    let fd = open(path, 0);
    if fd < 0 {
        return fd;
    }
    let fd = fd as usize;
    let mut total = 0usize;
    loop {
        if total >= out.len() {
            break;
        }
        let n = crate::read(fd, &mut out[total..]);
        if n < 0 {
            crate::close(fd);
            return n;
        }
        if n == 0 {
            break;
        }
        total += n as usize;
    }
    crate::close(fd);
    total as isize
}
