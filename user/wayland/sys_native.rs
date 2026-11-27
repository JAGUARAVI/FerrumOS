//! Native FerrumOS (`int 0x80` / native `syscall`, `Task.abi == 0`) backend.
//!
//! Every operation here goes through the native syscall table: `SYS_OPEN`,
//! `SYS_READ`, `SYS_CLOSE`, `SYS_IOCTL` (58), `SYS_SENDMSG`/`SYS_RECVMSG`
//! (72/73), `SYS_MMAP_FD` (75), `SYS_MUNMAP` (24) and the native monotonic
//! uptime.  There is no libc and no Linux-ABI `syscall`/`sysret` path.

#![allow(dead_code)]

use crate::wire::Msghdr;
use core::ffi::c_int;

pub const EINVAL: c_int = -1;
pub const EIO: c_int = -5;
pub const EAGAIN: c_int = -6;
pub const EINTR: c_int = -7;

pub const O_RDONLY: c_int = 0;
pub const O_RDWR: c_int = 2;
pub const O_NONBLOCK: c_int = 0x800;
pub const O_CLOEXEC: c_int = 0x80000;

pub const PROT_READ: u32 = 1;
pub const PROT_WRITE: u32 = 2;
pub const MAP_SHARED: u32 = 1;

pub fn log(args: core::fmt::Arguments<'_>) {
    // Format first and emit one write so concurrent processes (compositor and
    // desktop client) cannot interleave fragments of a serial log line.
    use core::fmt::Write as _;
    let mut s = alloc::string::String::new();
    let _ = writeln!(s, "{}", args);
    let _ = crate::write_all(1, s.as_bytes());
}

pub fn open(path: &[u8], flags: c_int) -> Result<c_int, c_int> {
    let r = crate::open(path, flags as usize);
    if r < 0 {
        Err(r as c_int)
    } else {
        Ok(r as c_int)
    }
}

pub fn close(fd: c_int) {
    if fd >= 0 {
        let _ = crate::close(fd as usize);
    }
}

pub fn read(fd: c_int, buf: &mut [u8]) -> Result<usize, c_int> {
    let r = crate::read(fd as usize, buf);
    if r < 0 {
        Err(r as c_int)
    } else {
        Ok(r as usize)
    }
}

/// Issue one ioctl whose argument is a pointer-sized integer/pointer.
pub fn ioctl(fd: c_int, cmd: u64, arg: usize) -> Result<isize, c_int> {
    let r = crate::ioctl(fd as usize, cmd as usize, arg);
    if r < 0 {
        Err(r as c_int)
    } else {
        Ok(r)
    }
}

pub fn mmap_shared(fd: c_int, len: usize, prot: u32, off: u64) -> Result<*mut u8, c_int> {
    let r = crate::mmap_fd(fd as usize, len, prot, MAP_SHARED, off);
    if r < 0 {
        Err(r as c_int)
    } else {
        Ok(r as *mut u8)
    }
}

pub fn lseek(fd: c_int, offset: i64, whence: c_int) -> Result<i64, c_int> {
    let r = crate::lseek(fd as usize, offset, whence as usize);
    if r < 0 {
        Err(r as c_int)
    } else {
        Ok(r as i64)
    }
}

pub fn munmap(ptr: *mut u8, len: usize) {
    let _ = crate::munmap(ptr as usize, len);
}

pub unsafe fn sendmsg(fd: c_int, msg: *const Msghdr, flags: c_int) -> Result<usize, c_int> {
    let r = crate::syscall3(
        crate::SYS_SENDMSG,
        fd as usize,
        msg as usize,
        flags as usize,
    );
    if r < 0 {
        Err(r as c_int)
    } else {
        Ok(r as usize)
    }
}

pub unsafe fn recvmsg(fd: c_int, msg: *mut Msghdr, flags: c_int) -> Result<usize, c_int> {
    let r = crate::syscall3(
        crate::SYS_RECVMSG,
        fd as usize,
        msg as usize,
        flags as usize,
    );
    if r < 0 {
        Err(r as c_int)
    } else {
        Ok(r as usize)
    }
}

pub fn now_ms() -> u32 {
    (crate::uptime() & 0xffff_ffff) as u32
}

pub fn is_missing_error(e: c_int) -> bool {
    // A59 native `SYS_OPEN` still propagates Linux ENOENT (-2) for a missing
    // VFS path, which collides with native ENOMEM.  This predicate is used
    // only for the optional `/dev/dri/card0`, where either value means "no
    // DRM, use the documented headless fallback".  Native ENOENT (-3) and
    // ENODEV (-19) are the correct values for the driver/device cases.
    e == -2 || e == -3 || e == -19
}

/// The kernel boot framebuffer as `(mapped_va, width, height, pitch, bpp,
/// rmask, gmask, bmask)`, or `None` when the kernel has none.
///
/// This is the last-resort scanout on boots without a DRM card.  `SYS_FB_MAP`
/// maps the physical framebuffer into the calling address space and returns
/// its user VA; `SYS_FB_INFO` reports geometry and channel masks.
pub fn kernel_fb() -> Option<(usize, u32, u32, u32, u32, u32, u32, u32)> {
    let mut info = crate::FbInfo::zeroed();
    if crate::fb_info(&mut info) < 0 || info.present == 0 {
        return None;
    }
    let base = crate::fb_map();
    if base < 0 {
        return None;
    }
    Some((
        base as usize,
        info.width,
        info.height,
        info.pitch,
        info.bpp,
        info.red_mask,
        info.green_mask,
        info.blue_mask,
    ))
}

pub fn errno_str(e: c_int) -> &'static str {
    match e {
        -1 => "EINVAL",
        -2 => "ENOMEM",
        -3 => "ENOENT",
        -4 => "EBADF",
        -5 => "EIO/EFAULT",
        -6 => "EAGAIN",
        -7 => "EINTR",
        -13 => "EACCES",
        -19 => "ENODEV",
        -25 => "ENOTTY",
        _ => "native-errno",
    }
}
