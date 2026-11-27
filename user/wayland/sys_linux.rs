//! Linux-ABI backend for the shared Wayland compositor core.
//!
//! Only this file (and `main.rs`) uses the Linux ABI/libc.  The protocol,
//! compositor, DRM and input modules call the same small `crate::sys` surface
//! in both builds, so the native binary cannot silently fall back to a Linux
//! syscall.

#![allow(dead_code)]

use crate::wire::Msghdr;
use core::ffi::{c_int, c_void};

pub const EINVAL: c_int = 22;
pub const EIO: c_int = 5;
pub const EAGAIN: c_int = 11;
pub const EINTR: c_int = 4;

pub const O_RDONLY: c_int = 0;
pub const O_RDWR: c_int = 2;
pub const O_NONBLOCK: c_int = 0o4000;
pub const O_CLOEXEC: c_int = 0o2_000_000;

pub const PROT_READ: u32 = 1;
pub const PROT_WRITE: u32 = 2;
pub const MAP_SHARED: u32 = 1;

pub fn log(args: core::fmt::Arguments<'_>) {
    use std::io::Write;
    let mut out = std::io::stdout().lock();
    let _ = out.write_fmt(args);
    let _ = out.write_all(b"\n");
    let _ = out.flush();
}

extern "C" {
    #[link_name = "open"]
    fn c_open(path: *const i8, flags: c_int, ...) -> c_int;
    #[link_name = "close"]
    fn c_close(fd: c_int) -> c_int;
    #[link_name = "lseek"]
    fn c_lseek(fd: c_int, offset: i64, whence: c_int) -> i64;
    #[link_name = "read"]
    fn c_read(fd: c_int, buf: *mut c_void, len: usize) -> isize;
    #[link_name = "ioctl"]
    fn c_ioctl(fd: c_int, request: u64, ...) -> c_int;
    #[link_name = "mmap"]
    fn c_mmap(
        addr: *mut c_void,
        len: usize,
        prot: c_int,
        flags: c_int,
        fd: c_int,
        off: i64,
    ) -> *mut c_void;
    #[link_name = "munmap"]
    fn c_munmap(addr: *mut c_void, len: usize) -> c_int;
    #[link_name = "sendmsg"]
    fn c_sendmsg(fd: c_int, msg: *const c_void, flags: c_int) -> isize;
    #[link_name = "recvmsg"]
    fn c_recvmsg(fd: c_int, msg: *mut c_void, flags: c_int) -> isize;
    #[link_name = "clock_gettime"]
    fn c_clock_gettime(clk: c_int, ts: *mut TimeSpec) -> c_int;
    fn __errno_location() -> *mut c_int;
}

#[repr(C)]
struct TimeSpec {
    sec: i64,
    nsec: i64,
}

fn errno() -> c_int {
    unsafe { *__errno_location() }
}

pub fn open(path: &[u8], flags: c_int) -> Result<c_int, c_int> {
    let mut buf = [0u8; 256];
    if path.len() + 1 > buf.len() {
        return Err(EINVAL);
    }
    buf[..path.len()].copy_from_slice(path);
    let fd = unsafe { c_open(buf.as_ptr() as *const i8, flags, 0) };
    if fd < 0 {
        Err(errno())
    } else {
        Ok(fd)
    }
}

pub fn lseek(fd: c_int, offset: i64, whence: c_int) -> Result<i64, c_int> {
    let r = unsafe { c_lseek(fd, offset, whence) };
    if r < 0 {
        Err(errno())
    } else {
        Ok(r)
    }
}

pub fn close(fd: c_int) {
    if fd >= 0 {
        unsafe {
            c_close(fd);
        }
    }
}

pub fn read(fd: c_int, buf: &mut [u8]) -> Result<usize, c_int> {
    let n = unsafe { c_read(fd, buf.as_mut_ptr() as *mut c_void, buf.len()) };
    if n < 0 {
        Err(errno())
    } else {
        Ok(n as usize)
    }
}

/// Issue one ioctl whose argument is a pointer-sized integer/pointer.
pub fn ioctl(fd: c_int, cmd: u64, arg: usize) -> Result<isize, c_int> {
    let r = unsafe { c_ioctl(fd, cmd, arg as *mut c_void) };
    if r < 0 {
        Err(errno())
    } else {
        Ok(r as isize)
    }
}

pub fn mmap_shared(fd: c_int, len: usize, prot: u32, off: u64) -> Result<*mut u8, c_int> {
    let p = unsafe {
        c_mmap(
            core::ptr::null_mut(),
            len,
            prot as c_int,
            MAP_SHARED as c_int,
            fd,
            off as i64,
        )
    };
    if p == usize::MAX as *mut c_void {
        Err(errno())
    } else {
        Ok(p as *mut u8)
    }
}

pub fn munmap(ptr: *mut u8, len: usize) {
    unsafe {
        c_munmap(ptr as *mut c_void, len);
    }
}

pub unsafe fn sendmsg(fd: c_int, msg: *const Msghdr, flags: c_int) -> Result<usize, c_int> {
    let n = c_sendmsg(fd, msg as *const c_void, flags);
    if n < 0 {
        Err(errno())
    } else {
        Ok(n as usize)
    }
}

pub unsafe fn recvmsg(fd: c_int, msg: *mut Msghdr, flags: c_int) -> Result<usize, c_int> {
    let n = c_recvmsg(fd, msg as *mut c_void, flags);
    if n < 0 {
        Err(errno())
    } else {
        Ok(n as usize)
    }
}

pub fn now_ms() -> u32 {
    let mut ts = TimeSpec { sec: 0, nsec: 0 };
    unsafe {
        c_clock_gettime(1, &mut ts); // CLOCK_MONOTONIC
    }
    ((ts.sec as u64)
        .wrapping_mul(1000)
        .wrapping_add((ts.nsec / 1_000_000) as u64)
        & 0xffff_ffff) as u32
}

pub fn is_missing_error(e: c_int) -> bool {
    e == 2 || e == 19 // ENOENT, ENODEV
}

/// The kernel boot framebuffer, as `(mapped_va, width, height, pitch, bpp,
/// rmask, gmask, bmask)`.
///
/// The Linux-ABI build has no `SYS_FB_INFO`; its framebuffer access is the
/// DRM node.  Returning `None` keeps the shared compositor honest: this build
/// reports a headless scanout when `/dev/dri/card0` is absent, exactly as
/// before.
pub fn kernel_fb() -> Option<(usize, u32, u32, u32, u32, u32, u32, u32)> {
    None
}

pub fn errno_str(e: c_int) -> &'static str {
    match e {
        1 => "EPERM",
        2 => "ENOENT",
        4 => "EINTR",
        5 => "EIO",
        9 => "EBADF",
        11 => "EAGAIN",
        12 => "ENOMEM",
        13 => "EACCES",
        14 => "EFAULT",
        19 => "ENODEV",
        22 => "EINVAL",
        25 => "ENOTTY",
        95 => "EOPNOTSUPP",
        _ => "errno",
    }
}
