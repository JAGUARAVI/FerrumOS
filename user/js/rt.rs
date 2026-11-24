// FerrumOS native JS runtime: syscall / startup layer.
//
// This crate deliberately does *not* include user/userlib.rs: the vendored
// no_std `std` shim supplies `#[panic_handler]` and the global allocator, so
// the runtime owns `_start`, memory intrinsics, and the platform hooks.

use core::arch::{asm, naked_asm};

pub const SYS_EXIT: usize = 0;
pub const SYS_WRITE: usize = 1;
pub const SYS_READ: usize = 2;
pub const SYS_GETPID: usize = 3;
pub const SYS_YIELD: usize = 4;
pub const SYS_SLEEP: usize = 5;
pub const SYS_UPTIME: usize = 6;
pub const SYS_BRK: usize = 7;
pub const SYS_OPEN: usize = 8;
pub const SYS_CLOSE: usize = 9;
pub const SYS_KILL: usize = 13;
pub const SYS_WAIT: usize = 14;
pub const SYS_SPAWN: usize = 15;
pub const SYS_READDIR: usize = 16;
pub const SYS_STAT: usize = 17;
pub const SYS_TIME: usize = 18;
pub const SYS_MMAP: usize = 23;
pub const SYS_MUNMAP: usize = 24;
pub const SYS_PIPE: usize = 25;
pub const SYS_RANDOM: usize = 26;
pub const SYS_MKDIR: usize = 29;
pub const SYS_UNLINK: usize = 30;
pub const SYS_WRITE_FILE: usize = 31;
pub const SYS_SOCKET: usize = 33;
pub const SYS_CONNECT: usize = 34;
pub const SYS_SEND: usize = 35;
pub const SYS_RECV: usize = 36;
pub const SYS_RESOLVE: usize = 37;
pub const SYS_NETINFO: usize = 38;

pub const EINTR: isize = -7;
pub const EAGAIN: isize = -6;

#[inline]
pub unsafe fn syscall0(n: usize) -> isize {
    let r: isize;
    unsafe {
        asm!("int 0x80", inlateout("rax") n as isize => r, options(nostack));
    }
    r
}

#[inline]
pub unsafe fn syscall1(n: usize, a: usize) -> isize {
    let r: isize;
    unsafe {
        asm!("int 0x80", inlateout("rax") n as isize => r, in("rdi") a, options(nostack));
    }
    r
}

#[inline]
pub unsafe fn syscall2(n: usize, a: usize, b: usize) -> isize {
    let r: isize;
    unsafe {
        asm!("int 0x80", inlateout("rax") n as isize => r, in("rdi") a, in("rsi") b, options(nostack));
    }
    r
}

#[inline]
pub unsafe fn syscall3(n: usize, a: usize, b: usize, c: usize) -> isize {
    let r: isize;
    unsafe {
        asm!("int 0x80", inlateout("rax") n as isize => r, in("rdi") a, in("rsi") b, in("rdx") c,
             lateout("rcx") _, lateout("r11") _, options(nostack));
    }
    r
}

#[inline]
pub unsafe fn syscall4(n: usize, a: usize, b: usize, c: usize, d: usize) -> isize {
    let r: isize;
    unsafe {
        asm!("int 0x80", inlateout("rax") n as isize => r, in("rdi") a, in("rsi") b, in("rdx") c,
             in("r10") d, lateout("rcx") _, lateout("r11") _, options(nostack));
    }
    r
}

pub fn write(fd: usize, buf: &[u8]) -> isize {
    unsafe { syscall3(SYS_WRITE, fd, buf.as_ptr() as usize, buf.len()) }
}

pub fn write_all(fd: usize, mut buf: &[u8]) -> usize {
    let mut total = 0;
    while !buf.is_empty() {
        let n = write(fd, buf);
        if n == EINTR {
            continue;
        }
        if n <= 0 {
            break;
        }
        total += n as usize;
        buf = &buf[n as usize..];
    }
    total
}

pub fn read(fd: usize, buf: &mut [u8]) -> isize {
    unsafe { syscall3(SYS_READ, fd, buf.as_mut_ptr() as usize, buf.len()) }
}

pub fn exit(code: i32) -> ! {
    unsafe {
        syscall1(SYS_EXIT, code as usize);
    }
    loop {
        core::hint::spin_loop();
    }
}

pub fn open(path: &[u8], flags: usize) -> isize {
    // The kernel revision in this tree maps SYS_OPEN to sys_open(b, c), i.e.
    // it reads the path pointer from RSI and the length from RDX.  Newer
    // revisions use the documented RDI/RSI layout.  Try the live layout
    // first and fall back on EFAULT/EINVAL, like user/browser/fs.rs.
    let buggy: isize;
    unsafe {
        asm!(
            "int 0x80",
            inlateout("rax") SYS_OPEN as isize => buggy,
            in("rdi") flags,
            in("rsi") path.as_ptr() as usize,
            in("rdx") path.len(),
            lateout("rcx") _, lateout("r11") _,
            options(nostack)
        );
    }
    if buggy != -1 && buggy != -5 {
        return buggy;
    }
    unsafe { syscall3(SYS_OPEN, path.as_ptr() as usize, path.len(), flags) }
}

/// Read a whole file through SYS_OPEN/SYS_READ.
pub fn read_file(path: &str) -> Option<alloc::vec::Vec<u8>> {
    let fd = open(path.as_bytes(), 0);
    if fd < 0 {
        return None;
    }
    let fd = fd as usize;
    let mut out = alloc::vec::Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let n = read(fd, &mut buf);
        if n == EINTR {
            continue;
        }
        if n < 0 {
            close(fd);
            return None;
        }
        if n == 0 {
            break;
        }
        out.extend_from_slice(&buf[..n as usize]);
        if out.len() > 64 * 1024 * 1024 {
            close(fd);
            return None;
        }
    }
    close(fd);
    Some(out)
}

pub fn write_file(path: &str, data: &[u8]) -> isize {
    unsafe {
        syscall4(
            SYS_WRITE_FILE,
            path.as_ptr() as usize,
            path.len(),
            data.as_ptr() as usize,
            data.len(),
        )
    }
}

pub fn close(fd: usize) -> isize {
    unsafe { syscall1(SYS_CLOSE, fd) }
}

pub fn uptime() -> u64 {
    let v = unsafe { syscall0(SYS_UPTIME) };
    if v < 0 {
        0
    } else {
        v as u64
    }
}

pub fn mmap(len: usize, prot: u32) -> isize {
    unsafe { syscall2(SYS_MMAP, len, prot as usize) }
}

pub fn yield_now() {
    unsafe {
        syscall0(SYS_YIELD);
    }
}

pub fn sleep(ms: u64) {
    if ms > 0 {
        unsafe {
            syscall1(SYS_SLEEP, ms as usize);
        }
    }
}

pub fn random(buf: &mut [u8]) -> isize {
    unsafe { syscall2(SYS_RANDOM, buf.as_mut_ptr() as usize, buf.len()) }
}

/// Raw `YYYY-MM-DD HH:MM:SS\n` from the CMOS RTC.
pub fn rtc_string(buf: &mut [u8]) -> usize {
    let n = unsafe { syscall2(SYS_TIME, buf.as_mut_ptr() as usize, buf.len()) };
    if n < 0 {
        0
    } else {
        n as usize
    }
}

// ---------------------------------------------------------------------------
// memory intrinsics (the sysroot core is built with unwinding + libc calls)
// ---------------------------------------------------------------------------
// 8-byte chunks plus a byte tail; `rep movsq` keeps LLVM from recognising the
// forward copy as `llvm.memcpy` and lowering it into a call to itself.
// FERRUM-MEMOPS-BEGIN
#[no_mangle]
pub unsafe extern "C" fn memcpy(d: *mut u8, s: *const u8, n: usize) -> *mut u8 {
    unsafe {
        asm!(
            "mov rcx, rdx",
            "shr rcx, 3",
            "rep movsq",
            "mov rcx, rdx",
            "and rcx, 7",
            "rep movsb",
            inout("rdi") d => _,
            inout("rsi") s => _,
            in("rdx") n,
            lateout("rcx") _,
            options(nostack)
        );
    }
    d
}

#[no_mangle]
pub unsafe extern "C" fn memmove(d: *mut u8, s: *const u8, n: usize) -> *mut u8 {
    if (d as usize) <= (s as usize) || (d as usize) >= (s as usize).wrapping_add(n) {
        return unsafe { memcpy(d, s, n) };
    }
    unsafe {
        asm!(
            "cmp rcx, 8",
            "jb 3f",
            "2:",
            "sub rcx, 8",
            "mov r8, [rsi + rcx]",
            "mov [rdi + rcx], r8",
            "cmp rcx, 8",
            "jae 2b",
            "3:",
            "test rcx, rcx",
            "jz 4f",
            "5:",
            "sub rcx, 1",
            "mov r8b, [rsi + rcx]",
            "mov [rdi + rcx], r8b",
            "test rcx, rcx",
            "jnz 5b",
            "4:",
            inout("rdi") d => _,
            inout("rsi") s => _,
            inout("rcx") n => _,
            lateout("r8") _,
            options(nostack)
        );
    }
    d
}

#[no_mangle]
pub unsafe extern "C" fn memset(d: *mut u8, c: i32, n: usize) -> *mut u8 {
    unsafe {
        asm!(
            "movzx eax, al",
            "mov r8, 0x0101010101010101",
            "imul rax, r8",
            "mov rcx, rdx",
            "shr rcx, 3",
            "rep stosq",
            "mov rcx, rdx",
            "and rcx, 7",
            "rep stosb",
            inout("rdi") d => _,
            inout("rax") c as u64 => _,
            in("rdx") n,
            lateout("rcx") _,
            lateout("r8") _,
            options(nostack)
        );
    }
    d
}

#[no_mangle]
pub unsafe extern "C" fn memcmp(a: *const u8, b: *const u8, n: usize) -> i32 {
    let mut i = 0;
    while i + 8 <= n {
        let x = unsafe { core::ptr::read_unaligned(a.add(i) as *const u64) };
        let y = unsafe { core::ptr::read_unaligned(b.add(i) as *const u64) };
        if x != y {
            let byte = ((x ^ y).trailing_zeros() / 8) as usize;
            return unsafe { *a.add(i + byte) as i32 - *b.add(i + byte) as i32 };
        }
        i += 8;
    }
    while i < n {
        let x = unsafe { *a.add(i) };
        let y = unsafe { *b.add(i) };
        if x != y {
            return x as i32 - y as i32;
        }
        i += 1;
    }
    0
}

#[no_mangle]
pub unsafe extern "C" fn bcmp(a: *const u8, b: *const u8, n: usize) -> i32 {
    unsafe { memcmp(a, b, n) }
}

/// Page-safe word-at-a-time `strlen`.
#[no_mangle]
pub unsafe extern "C" fn strlen(s: *const u8) -> usize {
    let mut p = s;
    while (p as usize) & 7 != 0 {
        if unsafe { *p } == 0 {
            return p as usize - s as usize;
        }
        p = unsafe { p.add(1) };
    }
    loop {
        let w = unsafe { core::ptr::read_unaligned(p as *const u64) };
        let zero = w.wrapping_sub(0x0101_0101_0101_0101) & !w & 0x8080_8080_8080_8080;
        if zero != 0 {
            return p as usize - s as usize + (zero.trailing_zeros() / 8) as usize;
        }
        p = unsafe { p.add(8) };
    }
}
// FERRUM-MEMOPS-END

#[no_mangle]
pub extern "C" fn rust_eh_personality() {}

#[no_mangle]
pub extern "C" fn _Unwind_Resume() -> ! {
    loop {
        core::hint::spin_loop();
    }
}

// ---------------------------------------------------------------------------
// platform clock
// ---------------------------------------------------------------------------
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    // Howard Hinnant's algorithm, days since 1970-01-01.
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

fn rtc_epoch_ms() -> u64 {
    let mut buf = [0u8; 64];
    let n = rtc_string(&mut buf);
    if n < 19 {
        return 0;
    }
    let digits = |at: usize| -> u64 { (buf[at] - b'0') as u64 };
    let y = digits(0) * 1000 + digits(1) * 100 + digits(2) * 10 + digits(3);
    let mo = digits(5) * 10 + digits(6);
    let d = digits(8) * 10 + digits(9);
    let h = digits(11) * 10 + digits(12);
    let mi = digits(14) * 10 + digits(15);
    let s = digits(17) * 10 + digits(18);
    if !(1970..=4095).contains(&y) || !(1..=12).contains(&mo) || !(1..=31).contains(&d) {
        return 0;
    }
    let days = days_from_civil(y as i64, mo as i64, d as i64) as u64;
    ((days * 86400 + h * 3600 + mi * 60 + s) * 1000) as u64
}

fn epoch_nanos() -> u64 {
    static mut BASE: u64 = 0;
    // SAFETY: single-threaded runtime; only called from the clock hook.
    unsafe {
        if BASE == 0 {
            BASE = rtc_epoch_ms();
        }
        BASE.saturating_mul(1_000_000)
            .saturating_add(uptime().saturating_mul(1_000_000))
    }
}

fn now_nanos() -> u64 {
    uptime().saturating_mul(1_000_000)
}

fn random_u64() -> u64 {
    let mut b = [0u8; 8];
    if random(&mut b) == 8 {
        u64::from_le_bytes(b)
    } else {
        let t = uptime();
        t.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ 0x2545_f491_4f6c_dd1d
    }
}

pub fn init_platform() {
    std::platform::set_write(|b| {
        write_all(1, b);
    });
    std::platform::set_abort(|| exit(134));
    std::platform::set_exit(exit);
    std::platform::set_now_nanos(now_nanos);
    std::platform::set_epoch_nanos(epoch_nanos);
    std::platform::set_random(random_u64);
}

// ---------------------------------------------------------------------------
// entry point
// ---------------------------------------------------------------------------
unsafe extern "C" {
    fn user_main(argc: usize, argv: *const *const u8) -> i32;
}

extern "C" fn start_rust(argc: usize, argv: *const *const u8) -> ! {
    init_platform();
    let code = unsafe { user_main(argc, argv) };
    exit(code)
}

#[unsafe(naked)]
#[no_mangle]
pub extern "C" fn _start() -> ! {
    naked_asm!(
        "xor ebp, ebp",
        "and rsp, -16",
        "call {enter}",
        "ud2",
        enter = sym start_rust,
    )
}
