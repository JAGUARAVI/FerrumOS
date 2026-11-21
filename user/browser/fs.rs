// file:// support.  SYS_OPEN in the running kernel reads (ptr,len) from
// RSI/RDX in one revision and RDI/RSI in the documented ABI; try the running
// layout first and fall back to userlib's wrapper, like the desktop does.

use core::arch::asm;

const SYS_OPEN: usize = 8;
const EFAULT: isize = -5;
const EINVAL: isize = -1;
const EINTR: isize = -7;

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

/// Read an entire file into `out`; returns bytes read or a negative errno.
pub fn read_file(path: &[u8], out: &mut [u8]) -> isize {
    let raw = raw_open(path, crate::O_RDONLY);
    let fd = if raw >= 0 {
        raw
    } else if raw == EFAULT || raw == EINVAL {
        crate::open(path, crate::O_RDONLY)
    } else {
        raw
    };
    if fd < 0 {
        return fd;
    }
    let fd = fd as usize;
    let mut total = 0usize;
    while total < out.len() {
        // SYS_READ caps a single call at 512 bytes server-side, and rejects
        // requests over 1 MiB.  Hand it a small slice of the large page
        // buffer every time.
        let want = (out.len() - total).min(512);
        let n = crate::read(fd, &mut out[total..total + want]);
        if n == EINTR {
            continue;
        }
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
