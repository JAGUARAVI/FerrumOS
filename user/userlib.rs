// FerrumOS userland runtime and syscall wrappers.
//
// This file is included verbatim (`include!("../userlib.rs");`) by every
// program, so it must not contain crate-level inner attributes.  Each program
// supplies `#![no_std] #![no_main]` and its own `user_main`.
//
// ABI: docs/SYSCALL_ABI.md.  The wrappers below use ABI v2 (`syscall`:
// nr in rax, args rdi/rsi/rdx/r10/r8/r9, result rax, negative errno; rcx and
// r11 are architecturally clobbered).  The kernel still accepts the legacy
// v1 `int 0x80` entry, which preserves every register except rax; the
// `syscall*_int80` helpers expose it for old binaries and A/B tests.

use core::arch::{asm, naked_asm};
use core::fmt;

// ---------------------------------------------------------------------------
// syscall numbers
// ---------------------------------------------------------------------------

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
pub const SYS_TICKS: usize = 10;
pub const SYS_GETPPID: usize = 11;
pub const SYS_UNAME: usize = 12;
/// Native credential/authority block (users/permissions M1a).
pub const SYS_CRED: usize = 98;
pub const SYS_SESSION: usize = 99;
pub const SYS_AUDIT: usize = 100;
pub const SYS_PEERCRED: usize = 101;
/// Network-control block (NET-M1b): `netctl` GET/DHCP/SET and hostname
/// GET/SET for the initial UTS namespace.  104 stays reserved.
pub const SYS_NETCTL: usize = 102;
pub const SYS_HOSTNAME: usize = 103;
/// Extended native metadata; 104 remains reserved for networking.
pub const SYS_STAT_META: usize = 105;
/// Per-task working directory: `chdir(path, len)` and `getcwd(buf, len)`.
/// 108-127 remain reserved.
pub const SYS_CHDIR: usize = 106;
pub const SYS_GETCWD: usize = 107;
/// Kernel-mediated ICMP/ICMPv6 echo probe (`SYS_PING`, 109).  Ring-3 has no
/// raw ICMP socket; this is one bounded probe through the kernel's own echo
/// client.  108 is `mmap_info` and 110 is the filesystem transaction.
pub const SYS_PING: usize = 109;
/// Grouped-commit filesystem transaction (`op` 0 begin, 1 end/publish).
/// Native-only; `pkg` uses it to install one package as one FFS2 transaction.
pub const SYS_FS_TXN: usize = 110;

// errno values (negative returns)
pub const EINVAL: isize = -1;
pub const ENOMEM: isize = -2;
pub const ENOENT: isize = -3;
pub const EBADF: isize = -4;
pub const EFAULT: isize = -5;
pub const EAGAIN: isize = -6;
pub const EINTR: isize = -7;
pub const ENOSYS: isize = -8;
pub const EEXIST: isize = -9;
pub const EACCES: isize = -13;
pub const ELOOP: isize = -40;

pub const USER_BASE: u64 = 0x0000_0100_0000_0000;

/// Read-only native vDSO page (see docs/SYSCALL_ABI.md).  Mapped by the
/// kernel at `USER_BASE + 64 MiB - 4 KiB` in every native task, above the
/// anonymous mmap window and below the hard user limit.
pub const USER_VDSO_BASE: usize = USER_BASE as usize + 0x03FF_F000;
pub const VDSO_MAGIC_V1: u64 = 0x0000_0001_4653_5246; // "FRSF", v1
pub const VDSO_MAGIC_V2: u64 = 0x0000_0002_4653_5246; // "FRSF", v2
pub const VDSO_MAGIC_VERSION: u64 = 0x0000_0003_4653_5246; // "FRSF", v3

/// `repr(C)` mirror of `kernel/src/user.rs::Vdso`.
///
/// Version 3 appends a TSC-extrapolated clock to the version-2 layout, so a
/// v2 binary keeps reading the same offsets.  `seq` is a seqlock: the kernel
/// stores an odd value while a refresh is in progress.
#[repr(C)]
pub struct NativeVdso {
    pub magic_version: u64,
    pub pid: u32,
    pub ppid: u32,
    pub uid: u32,
    pub gid: u32,
    pub uptime_ms: u64,
    pub ticks: u64,
    pub tsc_hz: u64,
    pub tsc_at_update: u64,
    pub mono_ns_at_update: u64,
    pub real_ns_at_update: u64,
    pub pit_ns_at_update: u64,
    pub ns_per_tsc_q32: u64,
    pub slew_q32: u64,
    pub slew_ppm: i64,
    pub extrap_max_ns: u64,
    pub lead_max_ns: u64,
    pub seq: u64,
    pub _reserved: [u64; 4],
}

#[inline(always)]
fn vdso_ptr() -> *const NativeVdso {
    USER_VDSO_BASE as *const NativeVdso
}

#[inline(always)]
fn vdso_present() -> bool {
    unsafe {
        let m = core::ptr::read_volatile(core::ptr::addr_of!((*vdso_ptr()).magic_version));
        m == VDSO_MAGIC_VERSION || m == VDSO_MAGIC_V2 || m == VDSO_MAGIC_V1
    }
}

#[inline(always)]
fn rdtsc_now() -> u64 {
    let lo: u32;
    let hi: u32;
    unsafe {
        asm!("rdtsc", out("eax") lo, out("edx") hi,
             options(nostack, preserves_flags));
    }
    ((hi as u64) << 32) | lo as u64
}

#[inline(always)]
fn mul_q32(value: u64, q32: u64) -> u64 {
    ((value as u128 * q32 as u128) >> 32) as u64
}

/// Ring-3 extrapolation of a v3 vDSO clock.  Returns `None` when the page is
/// not version 3, a refresh could not be read consistently, or the TSC delta
/// has reached the published extrapolation cap.  The last case is deliberate:
/// a task that makes no syscall for the whole cap window takes one
/// `SYS_CLOCK_GETTIME` trap, which re-anchors the page, instead of reading a
/// frozen clock forever.
#[inline(always)]
fn vdso_clock(clockid: usize) -> Option<u64> {
    let p = vdso_ptr();
    unsafe {
        if core::ptr::read_volatile(core::ptr::addr_of!((*p).magic_version)) != VDSO_MAGIC_VERSION
        {
            return None;
        }
        for _ in 0..4 {
            let s1 = core::ptr::read_volatile(core::ptr::addr_of!((*p).seq));
            if s1 & 1 != 0 {
                continue;
            }
            let anchor = if clockid == CLOCK_REALTIME {
                core::ptr::read_volatile(core::ptr::addr_of!((*p).real_ns_at_update))
            } else {
                core::ptr::read_volatile(core::ptr::addr_of!((*p).mono_ns_at_update))
            };
            let tsc0 = core::ptr::read_volatile(core::ptr::addr_of!((*p).tsc_at_update));
            let rate = core::ptr::read_volatile(core::ptr::addr_of!((*p).ns_per_tsc_q32));
            let slew = core::ptr::read_volatile(core::ptr::addr_of!((*p).slew_q32));
            let cap = core::ptr::read_volatile(core::ptr::addr_of!((*p).extrap_max_ns));
            let s2 = core::ptr::read_volatile(core::ptr::addr_of!((*p).seq));
            if s1 != s2 {
                continue;
            }
            if cap == 0 || rate == 0 {
                return None;
            }
            let dt = rdtsc_now().wrapping_sub(tsc0);
            let ns = mul_q32(mul_q32(dt, rate), slew);
            if ns >= cap {
                return None;
            }
            return Some(anchor.saturating_add(ns));
        }
        None
    }
}

/// Convert a TSC delta to nanoseconds with a quotient/remainder split, so no
/// intermediate exceeds 64 bits and no `__udivti3` is required.  `hz` is the
/// calibrated TSC frequency published by the vDSO.
#[inline(always)]
fn tsc_delta_ns(delta: u64, hz: u64) -> u64 {
    if hz < 1000 {
        return 0;
    }
    let ticks_per_ms = hz / 1000;
    let ms = delta / ticks_per_ms;
    let rem = delta % ticks_per_ms;
    ms.saturating_mul(1_000_000)
        .saturating_add(rem.saturating_mul(1_000_000) / ticks_per_ms)
}

pub const O_RDONLY: usize = 0;
pub const O_WRONLY: usize = 0o1;
pub const O_RDWR: usize = 0o2;
pub const O_CREAT: usize = 0x40;
pub const O_EXCL: usize = 0x80;
pub const O_TRUNC: usize = 0x200;
pub const O_APPEND: usize = 0x400;
pub const O_DIRECTORY: usize = 0x10000;
pub const O_NOFOLLOW: usize = 0x20000;
/// Native streaming read: bypass the VFS page cache and read through the
/// kernel's bounded direct buffer.  Used by whole-tree package audits.
pub const O_DIRECT: usize = 0x4000;
/// Native `O_NO_SYMLINKS`: reject every symbolic-link path component,
/// including the final one, in one atomic resolution.
pub const O_NO_SYMLINKS: usize = 0x200000;
pub const O_CLOEXEC: usize = 0x80000;

pub const SEEK_SET: usize = 0;
pub const SEEK_CUR: usize = 1;
pub const SEEK_END: usize = 2;

// ---------------------------------------------------------------------------
// raw syscalls
// ---------------------------------------------------------------------------
//
// ABI v2 (`syscall`, preferred): nr in rax, args rdi/rsi/rdx/r10/r8/r9,
// result rax, negative errno.  `syscall` clobbers rcx and r11 by
// architecture, so wrappers model those two as clobbered; every other
// register (including rbx/rbp/r12-r15 and the argument registers) is
// preserved.  `options(nostack)` is valid because the CPU switches to the
// kernel stack and this entry never touches the user stack, so the red zone
// stays intact.
//
// ABI v1 (`int 0x80`, legacy) is still supported by the kernel and by the
// `*_int80` helpers below for binaries built before the switch.  It preserves
// every register except rax.

#[inline(always)]
pub unsafe fn syscall0(nr: usize) -> isize {
    let ret: usize;
    asm!(
        "syscall",
        inlateout("rax") nr => ret,
        lateout("rcx") _,
        lateout("r11") _,
        options(nostack)
    );
    ret as isize
}

#[inline(always)]
pub unsafe fn syscall1(nr: usize, a1: usize) -> isize {
    let ret: usize;
    asm!(
        "syscall",
        inlateout("rax") nr => ret,
        in("rdi") a1,
        lateout("rcx") _,
        lateout("r11") _,
        options(nostack)
    );
    ret as isize
}

#[inline(always)]
pub unsafe fn syscall2(nr: usize, a1: usize, a2: usize) -> isize {
    let ret: usize;
    asm!(
        "syscall",
        inlateout("rax") nr => ret,
        in("rdi") a1,
        in("rsi") a2,
        lateout("rcx") _,
        lateout("r11") _,
        options(nostack)
    );
    ret as isize
}

#[inline(always)]
pub unsafe fn syscall3(nr: usize, a1: usize, a2: usize, a3: usize) -> isize {
    let ret: usize;
    asm!(
        "syscall",
        inlateout("rax") nr => ret,
        in("rdi") a1,
        in("rsi") a2,
        in("rdx") a3,
        lateout("rcx") _,
        lateout("r11") _,
        options(nostack)
    );
    ret as isize
}

#[inline(always)]
pub unsafe fn syscall4(nr: usize, a1: usize, a2: usize, a3: usize, a4: usize) -> isize {
    let ret: usize;
    asm!(
        "syscall",
        inlateout("rax") nr => ret,
        in("rdi") a1,
        in("rsi") a2,
        in("rdx") a3,
        in("r10") a4,
        lateout("rcx") _,
        lateout("r11") _,
        options(nostack)
    );
    ret as isize
}

#[inline(always)]
pub unsafe fn syscall5(
    nr: usize,
    a1: usize,
    a2: usize,
    a3: usize,
    a4: usize,
    a5: usize,
) -> isize {
    let ret: usize;
    asm!(
        "syscall",
        inlateout("rax") nr => ret,
        in("rdi") a1,
        in("rsi") a2,
        in("rdx") a3,
        in("r10") a4,
        in("r8") a5,
        lateout("rcx") _,
        lateout("r11") _,
        options(nostack)
    );
    ret as isize
}

pub unsafe fn syscall6(
    nr: usize,
    a1: usize,
    a2: usize,
    a3: usize,
    a4: usize,
    a5: usize,
    a6: usize,
) -> isize {
    let ret: usize;
    asm!(
        "syscall",
        inlateout("rax") nr => ret,
        in("rdi") a1,
        in("rsi") a2,
        in("rdx") a3,
        in("r10") a4,
        in("r8") a5,
        in("r9") a6,
        lateout("rcx") _,
        lateout("r11") _,
        options(nostack)
    );
    ret as isize
}

// Legacy ABI v1 entry points.  The kernel keeps the lean `int 0x80` path for
// pre-v2 binaries; these helpers let tests compare both entries in one
// program.

#[inline(always)]
pub unsafe fn syscall0_int80(nr: usize) -> isize {
    let ret: usize;
    asm!("int 0x80", inlateout("rax") nr => ret, options(nostack));
    ret as isize
}

#[inline(always)]
pub unsafe fn syscall1_int80(nr: usize, a1: usize) -> isize {
    let ret: usize;
    asm!("int 0x80", inlateout("rax") nr => ret, in("rdi") a1, options(nostack));
    ret as isize
}

#[inline(always)]
pub unsafe fn syscall2_int80(nr: usize, a1: usize, a2: usize) -> isize {
    let ret: usize;
    asm!(
        "int 0x80",
        inlateout("rax") nr => ret,
        in("rdi") a1,
        in("rsi") a2,
        options(nostack)
    );
    ret as isize
}

#[inline(always)]
pub unsafe fn syscall3_int80(nr: usize, a1: usize, a2: usize, a3: usize) -> isize {
    let ret: usize;
    asm!(
        "int 0x80",
        inlateout("rax") nr => ret,
        in("rdi") a1,
        in("rsi") a2,
        in("rdx") a3,
        options(nostack)
    );
    ret as isize
}

#[inline(always)]
pub unsafe fn syscall4_int80(nr: usize, a1: usize, a2: usize, a3: usize, a4: usize) -> isize {
    let ret: usize;
    asm!(
        "int 0x80",
        inlateout("rax") nr => ret,
        in("rdi") a1,
        in("rsi") a2,
        in("rdx") a3,
        in("r10") a4,
        options(nostack)
    );
    ret as isize
}

// ---------------------------------------------------------------------------
// typed wrappers
// ---------------------------------------------------------------------------

pub fn write(fd: usize, buf: &[u8]) -> isize {
    unsafe { syscall3(SYS_WRITE, fd, buf.as_ptr() as usize, buf.len()) }
}

/// Write the whole buffer, retrying on EINTR and short writes.
/// Returns the number of bytes accepted by the kernel.
pub fn write_all(fd: usize, mut buf: &[u8]) -> usize {
    let mut total = 0usize;
    while !buf.is_empty() {
        let n = write(fd, buf);
        if n == EINTR {
            continue;
        }
        if n <= 0 {
            break;
        }
        let n = n as usize;
        total += n;
        if n >= buf.len() {
            break;
        }
        buf = &buf[n..];
    }
    total
}

pub fn read(fd: usize, buf: &mut [u8]) -> isize {
    unsafe { syscall3(SYS_READ, fd, buf.as_mut_ptr() as usize, buf.len()) }
}

pub fn exit(code: usize) -> ! {
    unsafe {
        syscall1(SYS_EXIT, code);
    }
    // The kernel never returns from exit; park forever if it somehow does.
    loop {
        core::hint::spin_loop();
    }
}

pub fn getpid() -> isize {
    let p = vdso_ptr();
    unsafe {
        if vdso_present() {
            core::ptr::read_volatile(core::ptr::addr_of!((*p).pid)) as isize
        } else {
            syscall0(SYS_GETPID)
        }
    }
}

pub fn getppid() -> isize {
    let p = vdso_ptr();
    unsafe {
        if vdso_present() {
            core::ptr::read_volatile(core::ptr::addr_of!((*p).ppid)) as isize
        } else {
            syscall0(SYS_GETPPID)
        }
    }
}

/// Effective uid/gid as published in the native vDSO.  Version 2 publishes
/// the task's real credential (`cred.euid`/`cred.egid`), so a native task
/// created by a privileged context sees the same values as the Linux ABI.
pub fn getuid() -> u32 {
    unsafe { core::ptr::read_volatile(core::ptr::addr_of!((*vdso_ptr()).uid)) }
}

pub fn getgid() -> u32 {
    unsafe { core::ptr::read_volatile(core::ptr::addr_of!((*vdso_ptr()).gid)) }
}

/// Raw TSC frequency published by the vDSO (0 before calibration).
pub fn tsc_hz() -> u64 {
    unsafe { core::ptr::read_volatile(core::ptr::addr_of!((*vdso_ptr()).tsc_hz)) }
}

/// Cooperative yield.  Named `sched_yield` because `yield` is a Rust keyword;
/// `r#yield` is provided as an alias matching the syscall name.
pub fn sched_yield() -> isize {
    unsafe { syscall0(SYS_YIELD) }
}

/// Alias so call sites can spell the syscall exactly as documented.
#[allow(non_snake_case)]
pub fn r#yield() -> isize {
    sched_yield()
}

pub fn sleep(ms: u64) -> isize {
    unsafe { syscall1(SYS_SLEEP, ms as usize) }
}

pub fn uptime() -> u64 {
    let p = vdso_ptr();
    unsafe {
        let magic = core::ptr::read_volatile(core::ptr::addr_of!((*p).magic_version));
        if magic == VDSO_MAGIC_VERSION || magic == VDSO_MAGIC_V2 {
            clock_monotonic_ns() / 1_000_000
        } else if magic == VDSO_MAGIC_V1 {
            core::ptr::read_volatile(core::ptr::addr_of!((*p).uptime_ms))
        } else {
            let v = syscall0(SYS_UPTIME);
            if v < 0 {
                0
            } else {
                v as u64
            }
        }
    }
}

/// Monotonic nanoseconds since boot, read entirely in ring 3 from the vDSO.
///
/// Version 3 returns `anchor + dt_tsc * rate * slew`: the anchor is
/// re-derived from the PIT at every context switch and native time/identity
/// syscall, and the TSC delta supplies sub-millisecond resolution between
/// refreshes.
/// The kernel's `SYS_CLOCK_GETTIME` uses the same page and formula, so the
/// two paths agree.  If a ring-3-only loop exhausts the published
/// extrapolation window, this takes one trap (which re-anchors the page)
/// rather than returning a frozen value.  Version 2 kernels return their
/// PIT snapshot; a kernel without a vDSO falls back to `SYS_TICKS` plus the
/// published TSC frequency.
pub fn clock_monotonic_ns() -> u64 {
    if let Some(ns) = vdso_clock(CLOCK_MONOTONIC) {
        return ns;
    }
    let p = vdso_ptr();
    unsafe {
        let magic = core::ptr::read_volatile(core::ptr::addr_of!((*p).magic_version));
        if magic == VDSO_MAGIC_V2 {
            return core::ptr::read_volatile(core::ptr::addr_of!((*p).mono_ns_at_update));
        }
        if magic == VDSO_MAGIC_VERSION {
            // The ring-3 extrapolation window is exhausted.  `SYS_CLOCK_GETTIME`
            // re-anchors the page and returns the same anchor + TSC delta the
            // fast path computes, so take that trap.  Do not fall through to
            // `tsc_delta_ns(SYS_TICKS, hz)`: that treats the absolute TSC as a
            // delta, i.e. time since CPU reset rather than since boot, which on
            // a machine whose TSC has been running for hours reports hours of
            // uptime (the reported "hours where seconds expected").
            let mut ts = Timespec::zeroed();
            if clock_gettime(CLOCK_MONOTONIC, &mut ts) == 0 {
                return (ts.tv_sec as u64)
                    .saturating_mul(1_000_000_000)
                    .saturating_add(ts.tv_nsec as u64);
            }
        }
        let hz = core::ptr::read_volatile(core::ptr::addr_of!((*p).tsc_hz));
        tsc_delta_ns(syscall0(SYS_TICKS) as u64, hz)
    }
}

/// Wall-clock nanoseconds since the Unix epoch.  The v3 page publishes an
/// RTC-anchored value extrapolated by the same TSC delta as the monotonic
/// clock; `SYS_CLOCK_GETTIME(CLOCK_REALTIME)` is the fallback on kernels
/// without a v2/v3 page.
pub fn clock_realtime_ns() -> u64 {
    if let Some(ns) = vdso_clock(CLOCK_REALTIME) {
        return ns;
    }
    let p = vdso_ptr();
    unsafe {
        if core::ptr::read_volatile(core::ptr::addr_of!((*p).magic_version))
            == VDSO_MAGIC_V2
        {
            return core::ptr::read_volatile(core::ptr::addr_of!((*p).real_ns_at_update));
        }
    }
    let mut ts = Timespec::zeroed();
    if clock_gettime(CLOCK_REALTIME, &mut ts) == 0 {
        (ts.tv_sec as u64)
            .saturating_mul(1_000_000_000)
            .saturating_add(ts.tv_nsec as u64)
    } else {
        0
    }
}

/// Native `clock_gettime`.  Returns 0 or a negative native errno.
pub fn clock_gettime(clockid: usize, ts: &mut Timespec) -> isize {
    unsafe { syscall2(SYS_CLOCK_GETTIME, clockid, ts as *mut Timespec as usize) }
}

/// Batched scatter read.  On a kernel without `SYS_READV` this falls back to
/// the same sequence of `SYS_READ` calls, so the wrapper is safe to use with
/// an older kernel.
pub fn readv(fd: usize, iov: &[Iovec]) -> isize {
    let r = unsafe { syscall3(SYS_READV, fd, iov.as_ptr() as usize, iov.len()) };
    if r != ENOSYS {
        return r;
    }
    let mut total = 0isize;
    for iv in iov {
        if iv.len == 0 {
            continue;
        }
        let mut done = 0usize;
        while done < iv.len {
            let buf = unsafe {
                core::slice::from_raw_parts_mut((iv.base + done) as *mut u8, iv.len - done)
            };
            let n = read(fd, buf);
            if n < 0 {
                return if total > 0 { total } else { n };
            }
            total = total.saturating_add(n);
            if n == 0 || (n as usize) < iv.len - done {
                return total;
            }
            done += n as usize;
        }
    }
    total
}

/// Batched scatter write.  On a kernel without `SYS_WRITEV` this falls back
/// to one `SYS_WRITE` per iovec and keeps writing each iovec to completion.
pub fn writev(fd: usize, iov: &[Iovec]) -> isize {
    let r = unsafe { syscall3(SYS_WRITEV, fd, iov.as_ptr() as usize, iov.len()) };
    if r != ENOSYS {
        return r;
    }
    let mut total = 0isize;
    for iv in iov {
        let mut done = 0usize;
        while done < iv.len {
            let buf = unsafe {
                core::slice::from_raw_parts((iv.base + done) as *const u8, iv.len - done)
            };
            let n = write_raw(fd, buf);
            if n < 0 {
                return if total > 0 { total } else { n };
            }
            if n == 0 {
                break;
            }
            total = total.saturating_add(n);
            done += n as usize;
        }
    }
    total
}

#[inline(always)]
fn write_raw(fd: usize, buf: &[u8]) -> isize {
    unsafe { syscall3(SYS_WRITE, fd, buf.as_ptr() as usize, buf.len()) }
}

/// Raw TSC, exactly the value `SYS_TICKS` returns, but read in ring 3: no
/// trap is involved.  The vDSO is checked first so the page is authoritative
/// for the ABI version; the TSC itself needs no kernel help.
pub fn ticks() -> u64 {
    if vdso_present() {
        rdtsc_now()
    } else {
        (unsafe { syscall0(SYS_TICKS) }) as u64
    }
}

/// brk(0) queries, brk(new) requests.  Returns the kernel's answer (negative
/// errno on failure).
pub fn brk(new_break: usize) -> isize {
    unsafe { syscall1(SYS_BRK, new_break) }
}

pub fn open(path: &[u8], flags: usize) -> isize {
    unsafe { syscall3(SYS_OPEN, path.as_ptr() as usize, path.len(), flags) }
}

pub fn close(fd: usize) -> isize {
    unsafe { syscall1(SYS_CLOSE, fd) }
}

pub fn lseek(fd: usize, offset: i64, whence: usize) -> isize {
    unsafe { syscall3(SYS_LSEEK, fd, offset as usize, whence) }
}

pub fn fstat(fd: usize, out: &mut FsStat) -> isize {
    unsafe { syscall2(SYS_FSTAT, fd, out as *mut FsStat as usize) }
}

pub fn ftruncate(fd: usize, len: u64) -> isize {
    unsafe { syscall2(SYS_FTRUNCATE, fd, len as usize) }
}

pub fn rmdir(path: &[u8]) -> isize {
    unsafe { syscall2(SYS_RMDIR, path.as_ptr() as usize, path.len()) }
}

pub fn chmod(path: &[u8], mode: u32) -> isize {
    unsafe {
        syscall3(
            SYS_CHMOD,
            path.as_ptr() as usize,
            path.len(),
            mode as usize,
        )
    }
}

pub fn chown(path: &[u8], uid: i32, gid: i32) -> isize {
    unsafe {
        syscall4(
            SYS_CHOWN,
            path.as_ptr() as usize,
            path.len(),
            uid as usize,
            gid as usize,
        )
    }
}

pub fn link(old: &[u8], new: &[u8]) -> isize {
    unsafe {
        syscall4(
            SYS_LINK,
            old.as_ptr() as usize,
            old.len(),
            new.as_ptr() as usize,
            new.len(),
        )
    }
}

pub fn symlink(target: &[u8], linkpath: &[u8]) -> isize {
    unsafe {
        syscall4(
            SYS_SYMLINK,
            target.as_ptr() as usize,
            target.len(),
            linkpath.as_ptr() as usize,
            linkpath.len(),
        )
    }
}

pub fn readlink(path: &[u8], out: &mut [u8]) -> isize {
    unsafe {
        syscall4(
            SYS_READLINK,
            path.as_ptr() as usize,
            path.len(),
            out.as_mut_ptr() as usize,
            out.len(),
        )
    }
}

/// Change the calling process's working directory.  Relative operands resolve
/// against the current cwd; the kernel records the directory node and its
/// generation so a removed directory cannot alias a recycled slot.
pub fn chdir(path: &[u8]) -> isize {
    unsafe { syscall2(SYS_CHDIR, path.as_ptr() as usize, path.len()) }
}

/// Copy the canonical absolute cwd into `buf` and return its length.  A
/// process with no cwd reports `/`.  Returns `ERANGE` (`-34`) when `buf` is
/// too small for the path plus its NUL terminator.
pub fn getcwd(buf: &mut [u8]) -> isize {
    unsafe { syscall2(SYS_GETCWD, buf.as_mut_ptr() as usize, buf.len()) }
}

pub fn uname(buf: &mut [u8]) -> isize {
    unsafe { syscall2(SYS_UNAME, buf.as_mut_ptr() as usize, buf.len()) }
}

/// Read an argv entry as a byte slice.  Defensive: never trusts argc/argv,
/// scans at most 4096 bytes for the terminator.
pub unsafe fn argv_get(argc: usize, argv: *const *const u8, i: usize) -> Option<&'static [u8]> {
    if argv.is_null() || i >= argc {
        return None;
    }
    let p = core::ptr::read_volatile(argv.add(i));
    if p.is_null() {
        return None;
    }
    let mut len = 0usize;
    while len < 4096 {
        if core::ptr::read_volatile(p.add(len)) == 0 {
            break;
        }
        len += 1;
    }
    Some(core::slice::from_raw_parts(p, len))
}

// ---------------------------------------------------------------------------
// freestanding memory primitives
// ---------------------------------------------------------------------------
//
// core/compiler_builtins may emit calls to these.  They are implemented with
// 8-byte (qword) chunks plus a byte tail so LLVM cannot turn them into
// recursive libcalls.  The forward qword copy uses `rep movsq` because a
// plain Rust loop is recognised as `llvm.memcpy` and lowered back into a call
// to this very function.
//
// `strlen` is word-at-a-time and page-safe: the head is byte-scanned until the
// pointer is 8-byte aligned, so an 8-byte load never crosses a page boundary.

// FERRUM-MEMOPS-BEGIN
#[no_mangle]
pub unsafe extern "C" fn memcpy(dst: *mut u8, src: *const u8, n: usize) -> *mut u8 {
    asm!(
        "mov rcx, rdx",
        "shr rcx, 3",
        "rep movsq",
        "mov rcx, rdx",
        "and rcx, 7",
        "rep movsb",
        inout("rdi") dst => _,
        inout("rsi") src => _,
        in("rdx") n,
        lateout("rcx") _,
        options(nostack)
    );
    dst
}

#[no_mangle]
pub unsafe extern "C" fn memmove(dst: *mut u8, src: *const u8, n: usize) -> *mut u8 {
    if (dst as usize) <= (src as usize) || (dst as usize) >= (src as usize).wrapping_add(n) {
        return memcpy(dst, src, n);
    }
    // Overlapping tail copy, highest byte first.  A hand-written asm loop
    // avoids both the libcall idiom and the byte-at-a-time volatile cost.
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
        inout("rdi") dst => _,
        inout("rsi") src => _,
        inout("rcx") n => _,
        lateout("r8") _,
        options(nostack)
    );
    dst
}

#[no_mangle]
pub unsafe extern "C" fn memset(dst: *mut u8, c: i32, n: usize) -> *mut u8 {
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
        inout("rdi") dst => _,
        inout("rax") c as u64 => _,
        in("rdx") n,
        lateout("rcx") _,
        lateout("r8") _,
        options(nostack)
    );
    dst
}

#[no_mangle]
pub unsafe extern "C" fn memcmp(a: *const u8, b: *const u8, n: usize) -> i32 {
    let mut i = 0usize;
    while i + 8 <= n {
        let x = core::ptr::read_unaligned(a.add(i) as *const u64);
        let y = core::ptr::read_unaligned(b.add(i) as *const u64);
        if x != y {
            // x86_64 is little-endian: the lowest differing byte is the
            // lowest set bit of the xor.
            let byte = ((x ^ y).trailing_zeros() / 8) as usize;
            return *a.add(i + byte) as i32 - *b.add(i + byte) as i32;
        }
        i += 8;
    }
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

/// Length of a NUL-terminated string, 8 bytes at a time.  Reads never cross a
/// page boundary because the head is aligned before the word loop.
#[no_mangle]
pub unsafe extern "C" fn strlen(s: *const u8) -> usize {
    let mut p = s;
    while (p as usize) & 7 != 0 {
        if *p == 0 {
            return p as usize - s as usize;
        }
        p = p.add(1);
    }
    loop {
        let w = core::ptr::read_unaligned(p as *const u64);
        let zero = w.wrapping_sub(0x0101_0101_0101_0101) & !w & 0x8080_8080_8080_8080;
        if zero != 0 {
            return p as usize - s as usize + (zero.trailing_zeros() / 8) as usize;
        }
        p = p.add(8);
    }
}
// FERRUM-MEMOPS-END

// The precompiled `core` in the host sysroot is built with unwinding support,
// so fmt/panic paths reference the personality routine even when the final
// crate is panic=abort.  Both are unreachable here but must resolve.
#[no_mangle]
pub extern "C" fn rust_eh_personality() {}

#[no_mangle]
pub extern "C" fn _Unwind_Resume() -> ! {
    loop {
        core::hint::spin_loop();
    }
}

// ---------------------------------------------------------------------------
// output: print!/println! over fd 1, no allocation
// ---------------------------------------------------------------------------

/// Buffered console writer.  `fmt::write_fmt` calls `write_str` once per
/// literal fragment and formatted argument; writing each fragment straight to
/// fd 1 lets another native task interleave its output inside a `println!`
/// line (observed as truncated `AUDIOTONE-WRITE-OK` records under load).
/// Coalescing a whole line into one write keeps normal log lines atomic and
/// cuts the syscall count.
const PRINT_BUF: usize = 512;

pub struct FdWriter {
    pub fd: usize,
    buf: [u8; PRINT_BUF],
    len: usize,
}

impl FdWriter {
    fn new(fd: usize) -> Self {
        Self {
            fd,
            buf: [0; PRINT_BUF],
            len: 0,
        }
    }

    fn flush(&mut self) {
        if self.len != 0 {
            write_all(self.fd, &self.buf[..self.len]);
            self.len = 0;
        }
    }
}

impl fmt::Write for FdWriter {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let bytes = s.as_bytes();
        if bytes.len() >= PRINT_BUF {
            self.flush();
            write_all(self.fd, bytes);
            return Ok(());
        }
        if self.len + bytes.len() > PRINT_BUF {
            self.flush();
        }
        self.buf[self.len..self.len + bytes.len()].copy_from_slice(bytes);
        self.len += bytes.len();
        Ok(())
    }
}

pub fn _print(args: fmt::Arguments<'_>) {
    let mut w = FdWriter::new(1);
    let _ = fmt::Write::write_fmt(&mut w, args);
    w.flush();
}

pub fn _eprint(args: fmt::Arguments<'_>) {
    let mut w = FdWriter::new(2);
    let _ = fmt::Write::write_fmt(&mut w, args);
    w.flush();
}

#[macro_export]
macro_rules! print {
    ($($arg:tt)*) => {{
        $crate::_print(::core::format_args!($($arg)*));
    }};
}

#[macro_export]
macro_rules! println {
    () => {{
        $crate::_print(::core::format_args!("\n"));
    }};
    ($($arg:tt)*) => {{
        $crate::_print(::core::format_args!("{}\n", ::core::format_args!($($arg)*)));
    }};
}

#[macro_export]
macro_rules! eprint {
    ($($arg:tt)*) => {{
        $crate::_eprint(::core::format_args!($($arg)*));
    }};
}

#[macro_export]
macro_rules! eprintln {
    () => {{
        $crate::_eprint(::core::format_args!("\n"));
    }};
    ($($arg:tt)*) => {{
        $crate::_eprint(::core::format_args!("{}\n", ::core::format_args!($($arg)*)));
    }};
}

/// Decimal wrapper: `{:?}` is not used; `{}` prints the signed value.
pub struct Dec(pub i64);

impl fmt::Display for Dec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut buf = [0u8; 24];
        let mut i = buf.len();
        let neg = self.0 < 0;
        let mut v = if neg {
            (self.0 as i128).unsigned_abs() as u128
        } else {
            self.0 as u128
        };
        if v == 0 {
            i -= 1;
            buf[i] = b'0';
        }
        while v != 0 {
            i -= 1;
            buf[i] = b'0' + (v % 10) as u8;
            v /= 10;
        }
        if neg {
            i -= 1;
            buf[i] = b'-';
        }
        f.write_str(unsafe { core::str::from_utf8_unchecked(&buf[i..]) })
    }
}

/// Lowercase hexadecimal wrapper: `Hex(0x1234_abcd)` prints `0x1234abcd`.
pub struct Hex(pub u64);

impl fmt::Display for Hex {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut buf = [0u8; 18];
        let mut i = buf.len();
        let mut v = self.0;
        loop {
            i -= 1;
            let d = (v & 0xf) as u8;
            buf[i] = if d < 10 { b'0' + d } else { b'a' + (d - 10) };
            v >>= 4;
            if v == 0 {
                break;
            }
        }
        i -= 2;
        buf[i] = b'0';
        buf[i + 1] = b'x';
        f.write_str(unsafe { core::str::from_utf8_unchecked(&buf[i..]) })
    }
}

/// Fixed-width zero-padded hexadecimal (16 digits), handy for dumps.
pub struct Hex16(pub u64);

impl fmt::Display for Hex16 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut buf = [0u8; 16];
        let mut v = self.0;
        let mut i = 16;
        while i > 0 {
            i -= 1;
            let d = (v & 0xf) as u8;
            buf[i] = if d < 10 { b'0' + d } else { b'a' + (d - 10) };
            v >>= 4;
        }
        f.write_str(unsafe { core::str::from_utf8_unchecked(&buf[..]) })
    }
}

// ---------------------------------------------------------------------------
// process entry
// ---------------------------------------------------------------------------

mod entry {
    extern "C" {
        // Provided by each program in the crate root.
        pub fn user_main(argc: usize, argv: *const *const u8) -> i32;
    }
}

/// Pointer to the first envp slot, captured by `user_enter`.  The native
/// stack layout is `[argc][argv...][NULL][envp...][NULL][strings]`, so this
/// is `argv + argc + 1`.
static mut ENVP: *const *const u8 = core::ptr::null();

pub fn envp_ptr() -> *const *const u8 {
    unsafe { core::ptr::read_volatile(core::ptr::addr_of!(ENVP)) }
}

/// Number of environment strings captured at process entry.
pub fn env_count() -> usize {
    unsafe {
        let p = envp_ptr();
        if p.is_null() {
            return 0;
        }
        let mut n = 0usize;
        while n < EXEC_MAX_STRINGS {
            if core::ptr::read_volatile(p.add(n)).is_null() {
                break;
            }
            n += 1;
        }
        n
    }
}

/// Indexed environment access used by the native shell and its helpers.
pub fn env_get(i: usize) -> Option<&'static [u8]> {
    unsafe {
        let p = envp_ptr();
        if p.is_null() || i >= env_count() {
            return None;
        }
        let s = core::ptr::read_volatile(p.add(i));
        if s.is_null() {
            return None;
        }
        let mut n = 0usize;
        while n < EXEC_MAX_STRING_LEN
            && core::ptr::read_volatile(s.add(n)) != 0
        {
            n += 1;
        }
        Some(core::slice::from_raw_parts(s, n))
    }
}

/// Look up `NAME` in the environment passed by `SYS_EXEC`/`spawn`.  Returns
/// the bytes after the first `=`.  Bounded to 64 entries and 4096 bytes, the
/// same limits the kernel enforces.
pub fn env_lookup(name: &[u8]) -> Option<&'static [u8]> {
    unsafe {
        let mut p = envp_ptr();
        if p.is_null() {
            return None;
        }
        for _ in 0..EXEC_MAX_STRINGS {
            let s = core::ptr::read_volatile(p);
            if s.is_null() {
                return None;
            }
            let mut n = 0usize;
            while n < EXEC_MAX_STRING_LEN {
                let b = core::ptr::read_volatile(s.add(n));
                if b == 0 || b == b'=' {
                    break;
                }
                n += 1;
            }
            if n == name.len()
                && n < EXEC_MAX_STRING_LEN
                && core::ptr::read_volatile(s.add(n)) == b'='
            {
                let mut ok = true;
                for (i, want) in name.iter().enumerate() {
                    if core::ptr::read_volatile(s.add(i)) != *want {
                        ok = false;
                        break;
                    }
                }
                if ok {
                    let v = s.add(n + 1);
                    let mut len = 0usize;
                    while len < EXEC_MAX_STRING_LEN
                        && core::ptr::read_volatile(v.add(len)) != 0
                    {
                        len += 1;
                    }
                    return Some(core::slice::from_raw_parts(v, len));
                }
            }
            p = p.add(1);
        }
        None
    }
}

/// Naked entry point.  The kernel enters with RDI=argc, RSI=argv, RSP -> argc.
/// We pass the untouched stack pointer in RDX so the runtime can validate the
/// documented layout, then align the stack for the SysV call.
#[unsafe(naked)]
#[no_mangle]
#[link_section = ".text.start"]
pub extern "C" fn _start() -> ! {
    naked_asm!(
        "mov rdx, rsp",
        "xor ebp, ebp",
        "and rsp, -16",
        "call {enter}",
        "ud2",
        enter = sym user_enter,
    )
}

extern "C" fn user_enter(reg_argc: usize, reg_argv: *const *const u8, sp: *const usize) -> ! {
    let mut argc = reg_argc;
    let mut argv = reg_argv;

    // Validate the stack layout described in docs/SYSCALL_ABI.md:
    //   [argc][argv0..argvN-1][NULL][envp NULL]
    // The stack copy is authoritative.  Registers are used unless they are
    // implausible, and argc is clamped at the first NULL slot so a bogus
    // count can never walk off the mapped stack.
    if !sp.is_null() {
        let stack_argc = unsafe { core::ptr::read_volatile(sp) };
        if stack_argc <= 4096 {
            argc = stack_argc;
            argv = unsafe { sp.add(1) as *const *const u8 };
        }
    }
    if argv.is_null() {
        argc = 0;
    }
    if argc > 4096 {
        argc = 4096;
    }
    if argc > 0 && !argv.is_null() {
        let mut n = 0usize;
        while n < argc {
            if unsafe { core::ptr::read_volatile(argv.add(n)) }.is_null() {
                break;
            }
            n += 1;
        }
        argc = n;
    }
    unsafe {
        ENVP = if argv.is_null() {
            core::ptr::null()
        } else {
            argv.add(argc + 1)
        };
    }

    let code = unsafe { entry::user_main(argc, argv) };
    exit(code as usize)
}

// ---------------------------------------------------------------------------
// panic
// ---------------------------------------------------------------------------

#[panic_handler]
fn panic_handler(info: &core::panic::PanicInfo) -> ! {
    // The location is the single most useful field when a freestanding
    // userland panic reaches the serial console; print it, then exit.
    if let Some(loc) = info.location() {
        let mut buf = [0u8; 160];
        let mut n = 0usize;
        for &c in b"panic at " {
            buf[n] = c;
            n += 1;
        }
        for &c in loc.file().as_bytes() {
            if n + 16 >= buf.len() {
                break;
            }
            buf[n] = c;
            n += 1;
        }
        buf[n] = b':';
        n += 1;
        let mut v = loc.line();
        let mut tmp = [0u8; 12];
        let mut tn = 0usize;
        if v == 0 {
            tmp[0] = b'0';
            tn = 1;
        } else {
            while v > 0 {
                tmp[tn] = b'0' + (v % 10) as u8;
                v /= 10;
                tn += 1;
            }
        }
        while tn > 0 {
            buf[n] = tmp[tn - 1];
            n += 1;
            tn -= 1;
        }
        buf[n] = b'\n';
        n += 1;
        unsafe {
            syscall3(SYS_WRITE, 2, buf.as_ptr() as usize, n);
            syscall1(SYS_EXIT, 101);
        }
    } else {
        const MSG: &[u8] = b"panic\n";
        unsafe {
            syscall3(SYS_WRITE, 2, MSG.as_ptr() as usize, MSG.len());
            syscall1(SYS_EXIT, 101);
        }
    }
    loop {
        core::hint::spin_loop();
    }
}

// ---------------------------------------------------------------------------
// Extended kernel API (v0.2)
// ---------------------------------------------------------------------------

pub const SYS_KILL: usize = 13;
pub const SYS_WAIT: usize = 14;
pub const SYS_SPAWN: usize = 15;
pub const SYS_READDIR: usize = 16;
pub const SYS_STAT: usize = 17;
pub const SYS_TIME: usize = 18;
pub const SYS_INFO: usize = 19;
pub const SYS_FB_INFO: usize = 20;
pub const SYS_FB_MAP: usize = 21;
pub const SYS_INPUT: usize = 22;
pub const SYS_MMAP: usize = 23;
pub const SYS_MUNMAP: usize = 24;
pub const SYS_PIPE: usize = 25;
pub const SYS_RANDOM: usize = 26;
pub const SYS_GUI: usize = 27;
pub const SYS_PS: usize = 28;
pub const SYS_MKDIR: usize = 29;
pub const SYS_UNLINK: usize = 30;
pub const SYS_RENAME: usize = 42;
pub const SYS_CLIPBOARD_SET: usize = 43;
pub const SYS_CLIPBOARD_GET: usize = 44;
pub const SYS_LSEEK: usize = 45;
pub const SYS_FSTAT: usize = 46;
pub const SYS_FTRUNCATE: usize = 47;
pub const SYS_RMDIR: usize = 48;
pub const SYS_CHMOD: usize = 49;
pub const SYS_CHOWN: usize = 50;
pub const SYS_LINK: usize = 51;
pub const SYS_SYMLINK: usize = 52;
pub const SYS_READLINK: usize = 53;
pub const SYS_DUP2: usize = 54;
pub const SYS_SPAWN_EX: usize = 55;
pub const SYS_EXEC: usize = 56;
pub const SYS_SPAWN_LINUX: usize = 57;

/// One argv/envp string for [`spawn_ex`].  Mirrors kernel `SpawnString`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct SpawnString {
    pub ptr: u64,
    pub len: u64,
}

/// `SYS_SPAWN_EX` request.  -1 in a stdio slot means "keep the inherited
/// descriptor"; any other value names a descriptor in the caller.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct SpawnReq {
    pub path_ptr: u64,
    pub path_len: u64,
    pub argv_ptr: u64,
    pub argc: u64,
    pub envp_ptr: u64,
    pub envc: u64,
    pub stdin_fd: i32,
    pub stdout_fd: i32,
    pub stderr_fd: i32,
    pub flags: u32,
}

/// `spawn_ex_flags` flag: install only the requested stdio descriptors plus
/// the caller's 0/1/2 for unrequested slots, rather than inheriting every
/// descriptor.  A pipe child that keeps the inherited write end never sees
/// EOF; pipe-based helpers must use this flag.
pub const SPAWN_F_EXPLICIT_STDIO: u32 = 1;

/// Spawn with up to [`EXEC_MAX_STRINGS`] argv/envp strings and explicit child
/// stdio.  The old wrapper silently truncated at 32 strings even though the
/// kernel has always accepted 64; a wrapper must not truncate a list the
/// kernel would take.
pub fn spawn_ex(
    path: &[u8],
    argv: &[&[u8]],
    envp: &[&[u8]],
    stdin_fd: isize,
    stdout_fd: isize,
    stderr_fd: isize,
) -> isize {
    spawn_ex_flags(path, argv, envp, stdin_fd, stdout_fd, stderr_fd, 0)
}

/// As [`spawn_ex`], with explicit spawn flags (see [`SPAWN_F_EXPLICIT_STDIO`]).
pub fn spawn_ex_flags(
    path: &[u8],
    argv: &[&[u8]],
    envp: &[&[u8]],
    stdin_fd: isize,
    stdout_fd: isize,
    stderr_fd: isize,
    flags: u32,
) -> isize {
    let mut args = [SpawnString { ptr: 0, len: 0 }; EXEC_MAX_STRINGS];
    let mut envs = [SpawnString { ptr: 0, len: 0 }; EXEC_MAX_STRINGS];
    let ac = argv.len().min(EXEC_MAX_STRINGS);
    let ec = envp.len().min(EXEC_MAX_STRINGS);
    for i in 0..ac {
        args[i].ptr = argv[i].as_ptr() as u64;
        args[i].len = argv[i].len() as u64;
    }
    for i in 0..ec {
        envs[i].ptr = envp[i].as_ptr() as u64;
        envs[i].len = envp[i].len() as u64;
    }
    let mut req = SpawnReq {
        path_ptr: path.as_ptr() as u64,
        path_len: path.len() as u64,
        argv_ptr: args.as_ptr() as u64,
        argc: ac as u64,
        envp_ptr: envs.as_ptr() as u64,
        envc: ec as u64,
        stdin_fd: stdin_fd as i32,
        stdout_fd: stdout_fd as i32,
        stderr_fd: stderr_fd as i32,
        flags,
    };
    unsafe { syscall1(SYS_SPAWN_EX, &mut req as *mut SpawnReq as usize) }
}

/// `dup`: duplicate `oldfd` to the lowest free descriptor.  Both descriptors
/// share one open-file description (offset, flags, refcount).
pub fn dup(oldfd: usize) -> isize {
    unsafe { syscall1(SYS_DUP, oldfd) }
}

/// `dup2`: duplicate `oldfd` onto `newfd`, closing the previous occupant.
pub fn dup2(oldfd: usize, newfd: usize) -> isize {
    unsafe { syscall2(SYS_DUP2, oldfd, newfd) }
}

/// Bounds enforced by the kernel for `SYS_EXEC`/`SYS_SPAWN_LINUX` vectors.
pub const EXEC_MAX_STRINGS: usize = 64;
pub const EXEC_MAX_STRING_LEN: usize = 4096;

/// One `(pointer, length)` string in an exec/spawn request.  Strings do not
/// need a NUL; the kernel copies exactly `len` bytes.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct ExecString {
    pub ptr: usize,
    pub len: usize,
}

/// `SYS_EXEC` request.  `argv`/`envp` point at `ExecString` arrays.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct ExecReq {
    pub path_ptr: usize,
    pub path_len: usize,
    pub argv_ptr: usize,
    pub argc: usize,
    pub envp_ptr: usize,
    pub envc: usize,
    pub flags: u32,
    /* trailing C padding */
}

/// `SYS_SPAWN_LINUX` request.  `stdin_fd`/`stdout_fd`/`stderr_fd` are parent
/// fd numbers; -1 keeps the inherited descriptor.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct SpawnLinuxReq {
    pub path_ptr: usize,
    pub path_len: usize,
    pub argv_ptr: usize,
    pub argc: usize,
    pub envp_ptr: usize,
    pub envc: usize,
    pub stdin_fd: i32,
    pub stdout_fd: i32,
    pub stderr_fd: i32,
    pub flags: u32,
}
pub const SYS_WRITE_FILE: usize = 31;
pub const SYS_SHUTDOWN: usize = 32;
pub const SYS_SOCKET: usize = 33;
pub const SYS_CONNECT: usize = 34;
pub const SYS_SEND: usize = 35;
pub const SYS_RECV: usize = 36;
pub const SYS_RESOLVE: usize = 37;
pub const SYS_NETINFO: usize = 38;

// Socket domains/types (the kernel only implements AF_INET + TCP/UDP).
pub const AF_INET: u16 = 2;
pub const SOCK_STREAM: usize = 1;
pub const SOCK_DGRAM: usize = 2;

pub const USER_FB_BASE: usize = 0x0000_0200_0000_0000;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct FbInfo {
    pub addr: u64,
    pub width: u32,
    pub height: u32,
    pub pitch: u32,
    pub bpp: u32,
    pub red_mask: u32,
    pub green_mask: u32,
    pub blue_mask: u32,
    pub present: u32,
    pub _pad: u64,
}

impl FbInfo {
    pub const fn zeroed() -> Self {
        FbInfo {
            addr: 0,
            width: 0,
            height: 0,
            pitch: 0,
            bpp: 0,
            red_mask: 0,
            green_mask: 0,
            blue_mask: 0,
            present: 0,
            _pad: 0,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct SysInfo {
    pub uptime_ms: u64,
    pub total_mem: u64,
    pub free_mem: u64,
    pub used_mem: u64,
    pub tsc_hz: u64,
    pub cpu_count: u32,
    pub tasks: u32,
    pub fb_width: u32,
    pub fb_height: u32,
    pub fb_pitch: u32,
    pub fb_bpp: u32,
    pub gui: u32,
    pub _pad: u32,
}

impl SysInfo {
    pub const fn zeroed() -> Self {
        SysInfo {
            uptime_ms: 0,
            total_mem: 0,
            free_mem: 0,
            used_mem: 0,
            tsc_hz: 0,
            cpu_count: 0,
            tasks: 0,
            fb_width: 0,
            fb_height: 0,
            fb_pitch: 0,
            fb_bpp: 0,
            gui: 0,
            _pad: 0,
        }
    }
}

/// One `SYS_READDIR` entry (native `Dirent`, layout v2).
///
/// The layout history matters to every consumer:
///
/// ```text
///   v0  char name[64]; u8 kind; u8 _pad[7]; u64 size;          // 80 bytes
///   v1  char name[64]; u8 kind; u8 version; u8 _pad[2];
///       u32 node; u64 size;                                    // 80 bytes
///   v2  char name[256]; u8 kind; u8 version; u8 _pad[2];
///       u32 node; u64 size;                                    // 272 bytes
/// ```
///
/// v1 only reused pad bytes a v0 consumer ignored, so the two are the same
/// size and the same offsets.  v2 cannot be: the VFS and FerrumFS2 both store
/// 255-byte names, and the old 64-byte field made a longer name list as a
/// truncated prefix that could not be opened.  The stride therefore changed,
/// and a caller selects it explicitly with [`READDIR_V2`]; a caller passing a
/// plain entry count gets legacy 80-byte v1 records whose `version` is 1 (or,
/// if the directory holds a name over 63 bytes, `ENAMETOOLONG`), never a
/// silently mis-parsed v2 record.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Dirent {
    /// NUL-terminated name; at most 255 usable bytes.
    pub name: [u8; 256],
    pub kind: u8,
    /// [`DIRENT_VERSION`] (`2`) at this stride.
    pub version: u8,
    pub _pad: [u8; 2],
    /// VFS node index (`u32` since the node-table widen).  Use
    /// `stat_meta`/`FsMeta.ino` for the persistent filesystem inode.
    pub node: u32,
    pub size: u64,
}
/// `Dirent.version` this userlib was built against.
pub const DIRENT_VERSION: u8 = 2;
/// `SYS_READDIR` `max` flag: ask for 272-byte v2 records.  The entry count is
/// the low bits, so callers pass `READDIR_V2 | out.len()`.
pub const READDIR_V2: usize = 1 << 31;
const _: () = assert!(core::mem::size_of::<Dirent>() == 272);

impl Dirent {
    pub const fn zeroed() -> Self {
        Dirent {
            name: [0; 256],
            kind: 0,
            version: 0,
            _pad: [0; 2],
            node: 0,
            size: 0,
        }
    }
    /// True when the kernel filled the node-index field.
    pub fn node_valid(&self) -> bool {
        self.version >= 1
    }
    pub fn name_bytes(&self) -> &[u8] {
        let n = self.name.iter().position(|&b| b == 0).unwrap_or(256);
        &self.name[..n]
    }
    pub fn is_dir(&self) -> bool {
        self.kind == 1
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct FsStat {
    pub size: u64,
    pub kind: u32,
    pub _pad: u32,
}

/// Extended native VFS metadata (`SYS_STAT_META`, 105).  The caller sets
/// `version` ([`STAT_META_VERSION`]) and `total_size`; the kernel validates
/// them before filling the rest.
///
/// `ino` is a `u64` on purpose.  A mounted filesystem reports its persistent
/// on-disk inode there (FerrumFS2 inodes are `u64`); an in-memory node reports
/// its memfs file id or, failing that, the VFS node index.  Since the node
/// table widened from a fixed 1024 entries to a dynamically grown one with
/// `u32` indices, the identity can exceed `u16::MAX`, which is why nothing
/// here truncates to `u16`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct FsMeta {
    pub version: u32,
    pub total_size: u32,
    pub ino: u64,
    pub size: u64,
    pub atime: u64,
    pub mtime: u64,
    pub ctime: u64,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub nlink: u32,
    pub blocks: u32,
    pub kind: u32,
    pub flags: u32,
}

impl FsMeta {
    pub const fn zeroed() -> Self {
        FsMeta {
            version: 0,
            total_size: 0,
            ino: 0,
            size: 0,
            atime: 0,
            mtime: 0,
            ctime: 0,
            mode: 0,
            uid: 0,
            gid: 0,
            nlink: 0,
            blocks: 0,
            kind: 0,
            flags: 0,
        }
    }
    /// True when the kernel echoed the header this caller sent, i.e. the
    /// struct was filled by a kernel that speaks the same layout version.
    pub fn valid_header(&self) -> bool {
        self.version == STAT_META_VERSION
            && self.total_size == core::mem::size_of::<FsMeta>() as u32
    }
}
const _: () = assert!(core::mem::size_of::<FsMeta>() == 80);
/// `FsMeta.version` this userlib fills in and expects echoed.
pub const STAT_META_VERSION: u32 = 1;
/// `FsMeta.flags` request bit: `lstat` semantics (do not follow the final
/// symlink).  Zero means the historical follow behaviour.
pub const STAT_META_NOFOLLOW: u32 = 1;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct PsEntry {
    pub pid: u32,
    pub ppid: u32,
    pub cpu_ticks: u64,
    pub state: u8,
    pub user: u8,
    pub prio: u8,
    pub _pad: u8,
    pub name: [u8; 32],
    pub _pad2: [u8; 8],
}

impl PsEntry {
    pub const fn zeroed() -> Self {
        PsEntry {
            pid: 0,
            ppid: 0,
            cpu_ticks: 0,
            state: 0,
            user: 0,
            prio: 0,
            _pad: 0,
            name: [0; 32],
            _pad2: [0; 8],
        }
    }
    pub fn name_bytes(&self) -> &[u8] {
        let n = self.name.iter().position(|&b| b == 0).unwrap_or(32);
        &self.name[..n]
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct InputEvent {
    pub kind: u8,
    pub code: u8,
    pub scancode: u8,
    pub pressed: u8,
    pub buttons: u8,
    pub _pad: u8,
    pub dx: i16,
    pub dy: i16,
}

pub const EV_KEY: u8 = 1;
pub const EV_MOUSE: u8 = 2;
pub const EV_MOUSE_ABS: u8 = 3;
pub const KEY_UP: u8 = 0x80;
pub const KEY_DOWN: u8 = 0x81;
pub const KEY_LEFT: u8 = 0x82;
pub const KEY_RIGHT: u8 = 0x83;

pub fn kill(pid: u32, code: i32) -> isize {
    unsafe { syscall2(SYS_KILL, pid as usize, code as usize) }
}

pub fn wait(pid: u32) -> isize {
    unsafe { syscall1(SYS_WAIT, pid as usize) }
}

pub fn spawn(path: &[u8], stdout_fd: isize) -> isize {
    unsafe {
        syscall3(
            SYS_SPAWN,
            path.as_ptr() as usize,
            path.len(),
            stdout_fd as usize,
        )
    }
}

/// Replace this process's image in place.  On success this does not return;
/// on failure the old image, pid and descriptors are unchanged and a negative
/// errno is returned.
pub fn exec(path: &[u8], argv: &[ExecString], envp: &[ExecString]) -> isize {
    let req = ExecReq {
        path_ptr: path.as_ptr() as usize,
        path_len: path.len(),
        argv_ptr: argv.as_ptr() as usize,
        argc: argv.len(),
        envp_ptr: envp.as_ptr() as usize,
        envc: envp.len(),
        flags: 0,
    };
    unsafe { syscall1(SYS_EXEC, &req as *const ExecReq as usize) }
}

/// ABI v1 variant of [`exec`] for probes and pre-v2 binaries.  It must not be
/// mixed with Linux `syscall` calls in a Linux-ABI task.
pub fn exec_int80(path: &[u8], argv: &[ExecString], envp: &[ExecString]) -> isize {
    let req = ExecReq {
        path_ptr: path.as_ptr() as usize,
        path_len: path.len(),
        argv_ptr: argv.as_ptr() as usize,
        argc: argv.len(),
        envp_ptr: envp.as_ptr() as usize,
        envc: envp.len(),
        flags: 0,
    };
    unsafe { syscall1_int80(SYS_EXEC, &req as *const ExecReq as usize) }
}

/// Spawn a Linux x86_64 ABI child from this native process.  Stdio arguments
/// are parent fd numbers (-1 = inherit); the child is a normal waitable pid.
pub fn spawn_linux(
    path: &[u8],
    argv: &[ExecString],
    envp: &[ExecString],
    stdin_fd: i32,
    stdout_fd: i32,
    stderr_fd: i32,
) -> isize {
    let req = SpawnLinuxReq {
        path_ptr: path.as_ptr() as usize,
        path_len: path.len(),
        argv_ptr: argv.as_ptr() as usize,
        argc: argv.len(),
        envp_ptr: envp.as_ptr() as usize,
        envc: envp.len(),
        stdin_fd,
        stdout_fd,
        stderr_fd,
        flags: 0,
    };
    unsafe { syscall1(SYS_SPAWN_LINUX, &req as *const SpawnLinuxReq as usize) }
}

/// List one directory into `out`; returns the entry count.
///
/// The kernel fills at most `out.len()` entries and at most
/// [`READDIR_MAX`] (4096) in one call, in sibling order.  The old kernel cap
/// was 32 entries, which is smaller than a stock `/bin`, so callers that
/// wanted the whole directory had to grow the array and retry; the array is
/// now the only bound a caller normally meets.
///
/// `out` holds [`Dirent`] v2 records (272 bytes each) and this call always
/// asks for that stride via [`READDIR_V2`].  The kernel's own frame is a fixed
/// 8-entry batch (2,176 bytes), so the record size costs the *caller* stack,
/// not the syscall frame.
pub fn readdir(path: &[u8], out: &mut [Dirent]) -> isize {
    unsafe {
        syscall4(
            SYS_READDIR,
            path.as_ptr() as usize,
            path.len(),
            out.as_mut_ptr() as usize,
            out.len() | READDIR_V2,
        )
    }
}

pub fn stat(path: &[u8]) -> isize {
    let mut st = FsStat {
        size: 0,
        kind: 2,
        _pad: 0,
    };
    let r = unsafe {
        syscall3(
            SYS_STAT,
            path.as_ptr() as usize,
            path.len(),
            &mut st as *mut FsStat as usize,
        )
    };
    if r >= 0 {
        st.size as isize
    } else {
        r
    }
}

pub fn stat_ex(path: &[u8], out: &mut FsStat) -> isize {
    unsafe {
        syscall3(
            SYS_STAT,
            path.as_ptr() as usize,
            path.len(),
            out as *mut FsStat as usize,
        )
    }
}

/// Extended native metadata (`SYS_STAT_META` 105).  Initializes the versioned
/// header before the syscall; the kernel fills ino/mode/uid/gid/nlink/times.
/// Extended native metadata (`SYS_STAT_META` 105).  Initializes the versioned
/// header before the syscall; the kernel fills ino/mode/uid/gid/nlink/times.
/// `ino` is a `u64` so a node identity above `u16::MAX` survives.
pub fn stat_meta(path: &[u8], out: &mut FsMeta) -> isize {
    out.version = STAT_META_VERSION;
    out.total_size = core::mem::size_of::<FsMeta>() as u32;
    out.flags = 0;
    unsafe {
        syscall3(
            SYS_STAT_META,
            path.as_ptr() as usize,
            path.len(),
            out as *mut FsMeta as usize,
        )
    }
}

/// `lstat`-style metadata: classify the final component itself instead of
/// following a trailing symlink, so `kind == 2` (symlink) is observable.  A
/// kernel that predates the `STAT_META_NOFOLLOW` request bit rejects the call
/// with `EINVAL` rather than silently following.
pub fn lstat_meta(path: &[u8], out: &mut FsMeta) -> isize {
    out.version = STAT_META_VERSION;
    out.total_size = core::mem::size_of::<FsMeta>() as u32;
    out.flags = STAT_META_NOFOLLOW;
    unsafe {
        syscall3(
            SYS_STAT_META,
            path.as_ptr() as usize,
            path.len(),
            out as *mut FsMeta as usize,
        )
    }
}

pub fn time(buf: &mut [u8]) -> isize {
    unsafe { syscall2(SYS_TIME, buf.as_mut_ptr() as usize, buf.len()) }
}

pub fn info(out: &mut SysInfo) -> isize {
    unsafe { syscall2(SYS_INFO, out as *mut SysInfo as usize, core::mem::size_of::<SysInfo>()) }
}

pub fn fb_info(out: &mut FbInfo) -> isize {
    unsafe { syscall2(SYS_FB_INFO, out as *mut FbInfo as usize, core::mem::size_of::<FbInfo>()) }
}

pub fn fb_map() -> isize {
    unsafe { syscall0(SYS_FB_MAP) }
}

pub fn input(events: &mut [InputEvent], timeout_ms: u64) -> isize {
    unsafe {
        syscall3(
            SYS_INPUT,
            events.as_mut_ptr() as usize,
            events.len(),
            timeout_ms as usize,
        )
    }
}

pub fn mmap(len: usize, prot: u32) -> isize {
    unsafe { syscall2(SYS_MMAP, len, prot as usize) }
}

/// Demand-zero anonymous mapping.  Used by `thread_create` for thread stacks;
/// ordinary callers should use `mmap`, which materialises pages eagerly.
pub fn mmap_lazy(len: usize, prot: u32) -> isize {
    unsafe { syscall2(SYS_MMAP_LAZY, len, prot as usize) }
}

pub fn munmap(addr: usize, len: usize) -> isize {
    unsafe { syscall2(SYS_MUNMAP, addr, len) }
}

/// Change page permissions.  M1 native supports `PROT_NONE` on untouched
/// demand-zero pages (thread-stack guard pages); other transitions return
/// `ENOTSUP`.
pub fn mprotect(addr: usize, len: usize, prot: u32) -> isize {
    unsafe { syscall3(SYS_MPROTECT, addr, len, prot as usize) }
}

pub fn pipe(fds: &mut [i32; 2]) -> isize {
    unsafe { syscall1(SYS_PIPE, fds.as_mut_ptr() as usize) }
}

pub fn random(buf: &mut [u8]) -> isize {
    unsafe { syscall2(SYS_RANDOM, buf.as_mut_ptr() as usize, buf.len()) }
}

pub fn gui(enable: bool) -> isize {
    unsafe { syscall1(SYS_GUI, enable as usize) }
}

pub fn ps(out: &mut [PsEntry]) -> isize {
    unsafe { syscall2(SYS_PS, out.as_mut_ptr() as usize, out.len()) }
}

pub fn mkdir(path: &[u8]) -> isize {
    unsafe { syscall2(SYS_MKDIR, path.as_ptr() as usize, path.len()) }
}

pub fn unlink(path: &[u8]) -> isize {
    unsafe { syscall2(SYS_UNLINK, path.as_ptr() as usize, path.len()) }
}

pub fn rename(old: &[u8], new: &[u8]) -> isize {
    unsafe {
        syscall4(
            SYS_RENAME,
            old.as_ptr() as usize,
            old.len(),
            new.as_ptr() as usize,
            new.len(),
        )
    }
}

pub fn clipboard_set(data: &[u8]) -> isize {
    unsafe { syscall2(SYS_CLIPBOARD_SET, data.as_ptr() as usize, data.len()) }
}

pub fn clipboard_get(out: &mut [u8]) -> isize {
    unsafe { syscall2(SYS_CLIPBOARD_GET, out.as_mut_ptr() as usize, out.len()) }
}

pub fn write_file(path: &[u8], data: &[u8]) -> isize {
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

pub fn shutdown(mode: usize) -> ! {
    unsafe { syscall1(SYS_SHUTDOWN, mode) };
    loop {
        core::hint::spin_loop();
    }
}

// ---------------------------------------------------------------------------
// Networking (ABI v0.3, syscalls 33..38)
// ---------------------------------------------------------------------------
//
// sockaddr_in layout (16 bytes, exactly what `int 0x80` expects):
//   u16 sin_family = 2        (native little endian in memory: 02 00)
//   u16 sin_port              (network byte order in memory)
//   u32 sin_addr              (network byte order in memory: 10.0.2.2 is
//                              0A 00 02 02, so build it with `SockAddrIn::new`)
//   u8  sin_zero[8] = 0
//
// NetInfo is the same 64-byte repr(C) structure as the kernel. The `ip`,
// `mask`, `gw` and `dns` fields hold the network-order value (10.0.2.15 is
// 0x0a00020f); use `to_be_bytes()` / the `*_octets` helpers to print them.

#[repr(C)]
#[derive(Clone, Copy)]
pub struct SockAddrIn {
    pub sin_family: u16,
    pub sin_port: u16,
    pub sin_addr: u32,
    pub sin_zero: [u8; 8],
}

impl SockAddrIn {
    pub fn new(ip: [u8; 4], port: u16) -> Self {
        SockAddrIn {
            sin_family: AF_INET,
            sin_port: port.to_be(),
            // Keep the four address bytes in network order in memory.
            sin_addr: u32::from_ne_bytes(ip),
            sin_zero: [0; 8],
        }
    }

    pub fn octets(&self) -> [u8; 4] {
        self.sin_addr.to_ne_bytes()
    }
}

const _: () = assert!(core::mem::size_of::<SockAddrIn>() == 16);

#[repr(C)]
#[derive(Clone, Copy)]
pub struct NetInfo {
    pub mac: [u8; 6],
    pub link: u8,
    pub pad: u16,
    pub ip: u32,
    pub mask: u32,
    pub gw: u32,
    pub dns: u32,
    pub rx_packets: u64,
    pub tx_packets: u64,
    pub rx_bytes: u64,
    pub tx_bytes: u64,
}

impl NetInfo {
    pub const fn zeroed() -> Self {
        NetInfo {
            mac: [0; 6],
            link: 0,
            pad: 0,
            ip: 0,
            mask: 0,
            gw: 0,
            dns: 0,
            rx_packets: 0,
            tx_packets: 0,
            rx_bytes: 0,
            tx_bytes: 0,
        }
    }

    pub fn ip_octets(&self) -> [u8; 4] {
        self.ip.to_be_bytes()
    }
    pub fn mask_octets(&self) -> [u8; 4] {
        self.mask.to_be_bytes()
    }
    pub fn gw_octets(&self) -> [u8; 4] {
        self.gw.to_be_bytes()
    }
    pub fn dns_octets(&self) -> [u8; 4] {
        self.dns.to_be_bytes()
    }
}

const _: () = assert!(core::mem::size_of::<NetInfo>() == 64);

/// socket(domain, type, proto): domain must be AF_INET, type SOCK_STREAM
/// (TCP) or SOCK_DGRAM (UDP), proto 0/6/17. Returns fd >= 3 or -errno.
pub fn socket(domain: u16, ty: usize, proto: usize) -> isize {
    unsafe { syscall3(SYS_SOCKET, domain as usize, ty, proto) }
}

pub fn connect(fd: usize, addr: &SockAddrIn) -> isize {
    unsafe {
        syscall3(
            SYS_CONNECT,
            fd,
            addr as *const SockAddrIn as usize,
            core::mem::size_of::<SockAddrIn>(),
        )
    }
}

pub fn send(fd: usize, buf: &[u8], flags: usize) -> isize {
    unsafe { syscall4(SYS_SEND, fd, buf.as_ptr() as usize, buf.len(), flags) }
}

/// Blocking receive. Returns >0 bytes, 0 at EOF, or a negative errno
/// (EAGAIN after the kernel's 60 s safety timeout).
pub fn recv(fd: usize, buf: &mut [u8], flags: usize) -> isize {
    unsafe { syscall4(SYS_RECV, fd, buf.as_mut_ptr() as usize, buf.len(), flags) }
}

/// Raw DNS A lookup: the four address bytes are written (network order) to
/// `out`; the syscall returns 0 or -errno.
pub fn resolve(host: &[u8], out: &mut u32) -> isize {
    unsafe {
        syscall3(
            SYS_RESOLVE,
            host.as_ptr() as usize,
            host.len(),
            out as *mut u32 as usize,
        )
    }
}

/// Convenience form of `resolve` returning address octets, e.g.
/// `Ok([93, 184, 216, 34])`.
pub fn resolve_ipv4(host: &[u8]) -> Result<[u8; 4], isize> {
    let mut raw = 0u32;
    let r = resolve(host, &mut raw);
    if r < 0 {
        Err(r)
    } else {
        // `raw` aliases the four network-order bytes in memory.
        Ok(raw.to_ne_bytes())
    }
}

pub fn netinfo(out: &mut NetInfo) -> isize {
    unsafe { syscall1(SYS_NETINFO, out as *mut NetInfo as usize) }
}

// ---------------------------------------------------------------------------
// Host name resolution: /etc/hosts, then a bounded DNS A/AAAA query
// ---------------------------------------------------------------------------
//
// `SYS_RESOLVE` (37) is the kernel's A-only convenience lookup: it answers
// "address or ENOENT", so a caller cannot tell NXDOMAIN from a timeout, and it
// has no AAAA path.  A general-purpose tool needs both, and the native socket
// ABI already exposes connected UDP sockets plus `poll`, so the resolver lives
// in userland instead of adding a syscall:
//
//   1. a numeric IPv4/IPv6 literal is returned directly (no lookup at all),
//   2. `/etc/hosts` answers a name with no network at all,
//   3. otherwise one A or AAAA question is sent to the live DNS server
//      (`SYS_NETINFO` reports the DHCP/static value) over a connected
//      `SOCK_DGRAM` socket with a per-attempt `poll` timeout.
//
// This is the same "hosts file then DNS" order `/etc/nsswitch.conf` declares,
// and no kernel entry point was added or changed.

pub const DNS_PORT: u16 = 53;
pub const DNS_TYPE_A: u16 = 1;
pub const DNS_TYPE_AAAA: u16 = 28;
pub const DNS_CLASS_IN: u16 = 1;
/// Presentation-name bound shared with the kernel resolver.
pub const DNS_NAME_MAX: usize = 200;
/// One wait per transmission.  Two transmissions bound a dead-server lookup.
pub const DNS_ATTEMPT_TIMEOUT_MS: u32 = 1200;
pub const DNS_ATTEMPTS: u32 = 2;

/// Why a name could not be turned into an address.  These are deliberately
/// finer-grained than the kernel syscall's single ENOENT: `ping` must be able
/// to print `NXDOMAIN` and must not present a lookup failure as packet loss.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ResolveError {
    InvalidName,
    /// No NIC, no carrier, or the socket could not be created.
    NoNetwork,
    /// The stack has no DNS server configured at all.
    NoServer,
    /// The configured server could not be reached (no route / no ARP reply),
    /// or the datagram could not be sent.
    Unreachable,
    /// DNS rcode 3.
    NxDomain,
    /// DNS rcode 0 with no answer record of the requested type.
    NoRecord,
    /// Any other non-zero rcode (1 FORMERR, 2 SERVFAIL, 4 NOTIMP, 5 REFUSED).
    Rcode(u8),
    /// TC bit set; this client has no TCP fallback.
    Truncated,
    /// No reply to any transmission.
    Timeout,
    /// The reply failed ID/question/section validation.
    BadResponse,
}

impl ResolveError {
    pub fn text(self) -> &'static str {
        match self {
            ResolveError::InvalidName => "invalid hostname",
            ResolveError::NoNetwork => "network link is down",
            ResolveError::NoServer => "no DNS server configured",
            ResolveError::Unreachable => "DNS server unreachable (no route or ARP reply)",
            ResolveError::NxDomain => "NXDOMAIN (no such host)",
            ResolveError::NoRecord => "no address record",
            ResolveError::Rcode(1) => "FORMERR (DNS server could not parse the query)",
            ResolveError::Rcode(2) => "SERVFAIL (DNS server failure)",
            ResolveError::Rcode(4) => "NOTIMP (DNS server does not implement the query)",
            ResolveError::Rcode(5) => "REFUSED (DNS server refused the query)",
            ResolveError::Rcode(_) => "DNS server returned an error",
            ResolveError::Truncated => "truncated DNS response (no TCP fallback)",
            ResolveError::Timeout => "DNS query timed out",
            ResolveError::BadResponse => "malformed DNS response",
        }
    }

    pub fn rcode(self) -> Option<u8> {
        match self {
            ResolveError::Rcode(rcode) => Some(rcode),
            _ => None,
        }
    }
}

/// Parse a strict dotted-quad IPv4 literal.  No lookup is performed.
pub fn parse_ipv4_literal(bytes: &[u8]) -> Option<[u8; 4]> {
    let mut out = [0u8; 4];
    let mut part = 0usize;
    let mut value: u32 = 0;
    let mut digits = 0usize;
    for &b in bytes {
        if b == b'.' {
            if part >= 3 || digits == 0 || value > 255 {
                return None;
            }
            out[part] = value as u8;
            part += 1;
            value = 0;
            digits = 0;
        } else if b.is_ascii_digit() {
            value = value * 10 + (b - b'0') as u32;
            digits += 1;
            if digits > 3 || value > 255 {
                return None;
            }
        } else {
            return None;
        }
    }
    if part != 3 || digits == 0 || value > 255 {
        return None;
    }
    out[3] = value as u8;
    Some(out)
}

fn hex_group(tok: &[u8]) -> Option<u16> {
    if tok.is_empty() || tok.len() > 4 {
        return None;
    }
    let mut v: u16 = 0;
    for &c in tok {
        let d = match c {
            b'0'..=b'9' => (c - b'0') as u16,
            b'a'..=b'f' => (c - b'a' + 10) as u16,
            b'A'..=b'F' => (c - b'A' + 10) as u16,
            _ => return None,
        };
        v = (v << 4) | d;
    }
    Some(v)
}

fn parse_v6_part(part: &[u8], words: &mut [u16; 8], count: &mut usize) -> Option<()> {
    if part.is_empty() {
        return Some(());
    }
    let mut rest = part;
    loop {
        let mut end = rest.len();
        for (i, &c) in rest.iter().enumerate() {
            if c == b':' {
                end = i;
                break;
            }
        }
        let tok = &rest[..end];
        if tok.is_empty() {
            return None;
        }
        if tok.iter().any(|&c| c == b'.') {
            // An embedded IPv4 tail is legal only as the final component.
            if end != rest.len() || *count + 2 > 8 {
                return None;
            }
            let v4 = parse_ipv4_literal(tok)?;
            words[*count] = u16::from_be_bytes([v4[0], v4[1]]);
            words[*count + 1] = u16::from_be_bytes([v4[2], v4[3]]);
            *count += 2;
        } else {
            if *count >= 8 {
                return None;
            }
            words[*count] = hex_group(tok)?;
            *count += 1;
        }
        if end == rest.len() {
            break;
        }
        rest = &rest[end + 1..];
    }
    Some(())
}

/// Parse a strict IPv6 literal.  Scope IDs (`%eth0`) are rejected: there is no
/// zone-aware lookup, and accepting one would silently ignore the zone.
pub fn parse_ipv6_literal(s: &[u8]) -> Option<[u8; 16]> {
    if s.is_empty() || s.len() > 45 || s.contains(&b'%') {
        return None;
    }
    let mut words = [0u16; 8];
    let mut count = 0usize;
    let mut double_colon = None;
    let mut i = 0usize;
    while i + 1 < s.len() {
        if s[i] == b':' && s[i + 1] == b':' {
            double_colon = Some(i);
            break;
        }
        i += 1;
    }
    if let Some(idx) = double_colon {
        let tail = &s[idx + 2..];
        if tail.windows(2).any(|w| w == b"::") {
            return None;
        }
        let mut head_words = [0u16; 8];
        let mut head_count = 0usize;
        parse_v6_part(&s[..idx], &mut head_words, &mut head_count)?;
        let mut tail_words = [0u16; 8];
        let mut tail_count = 0usize;
        parse_v6_part(tail, &mut tail_words, &mut tail_count)?;
        // `::` must stand for at least one zero group.
        if head_count + tail_count >= 8 {
            return None;
        }
        words[..head_count].copy_from_slice(&head_words[..head_count]);
        words[8 - tail_count..].copy_from_slice(&tail_words[..tail_count]);
    } else {
        parse_v6_part(s, &mut words, &mut count)?;
        if count != 8 {
            return None;
        }
    }
    let mut out = [0u8; 16];
    for (i, w) in words.iter().enumerate() {
        out[i * 2..i * 2 + 2].copy_from_slice(&w.to_be_bytes());
    }
    Some(out)
}

fn be16(buf: &[u8], off: usize) -> u16 {
    u16::from_be_bytes([buf[off], buf[off + 1]])
}

fn eq_ignore_ascii_case(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b.iter())
            .all(|(&x, &y)| x.eq_ignore_ascii_case(&y))
}

/// Strip one trailing root dot so `example.com.` and `example.com` are the
/// same name (the DNS wire form treats the dot as implicit).
fn trim_root_dot(name: &[u8]) -> &[u8] {
    if name.len() > 1 && name[name.len() - 1] == b'.' {
        &name[..name.len() - 1]
    } else {
        name
    }
}

fn valid_dns_name(name: &[u8]) -> bool {
    if name.is_empty() || name.len() > DNS_NAME_MAX {
        return false;
    }
    let mut labels = 0usize;
    for label in name.split(|&b| b == b'.') {
        if label.is_empty() || label.len() > 63 {
            return false;
        }
        for &c in label {
            if !(c.is_ascii_alphanumeric() || c == b'-' || c == b'_') {
                return false;
            }
        }
        labels += 1;
    }
    labels != 0
}

fn read_small_file(path: &[u8], buf: &mut [u8]) -> Option<usize> {
    let fd = open(path, O_RDONLY);
    if fd < 0 {
        return None;
    }
    let mut total = 0usize;
    loop {
        if total == buf.len() {
            break;
        }
        let n = read(fd as usize, &mut buf[total..]);
        if n <= 0 {
            break;
        }
        total += n as usize;
    }
    close(fd as usize);
    Some(total)
}

/// Look `name` up in `/etc/hosts`.  The file is the standard
/// `address name [alias ...]` table with `#` comments; a name that has only a
/// record of the other family is not a hit (DNS may still answer it).
fn hosts_lookup(name: &[u8], want_v6: bool, out: &mut [u8; 16]) -> bool {
    let mut buf = [0u8; 4096];
    let Some(len) = read_small_file(b"/etc/hosts", &mut buf) else {
        return false;
    };
    let mut pos = 0usize;
    while pos < len {
        let end = match buf[pos..len].iter().position(|&b| b == b'\n') {
            Some(i) => pos + i,
            None => len,
        };
        let mut line = &buf[pos..end];
        pos = end + 1;
        if let Some(hash) = line.iter().position(|&b| b == b'#') {
            line = &line[..hash];
        }
        let mut addr_token: Option<&[u8]> = None;
        let mut matched = false;
        let mut field = 0usize;
        let mut start = 0usize;
        while start < line.len() {
            while start < line.len() && (line[start] == b' ' || line[start] == b'\t' || line[start] == b'\r') {
                start += 1;
            }
            let mut stop = start;
            while stop < line.len() && line[stop] != b' ' && line[stop] != b'\t' && line[stop] != b'\r' {
                stop += 1;
            }
            if stop > start {
                let tok = &line[start..stop];
                if field == 0 {
                    addr_token = Some(tok);
                } else if eq_ignore_ascii_case(tok, name) {
                    matched = true;
                }
                field += 1;
            }
            start = stop;
        }
        if !matched {
            continue;
        }
        let Some(addr) = addr_token else { continue };
        if want_v6 {
            if let Some(v6) = parse_ipv6_literal(addr) {
                *out = v6;
                return true;
            }
        } else if let Some(v4) = parse_ipv4_literal(addr) {
            out[..4].copy_from_slice(&v4);
            return true;
        }
    }
    false
}

/// The live DNS server, taken from `SYS_NETINFO` (which reflects the current
/// DHCP lease or `net set`), with `/etc/resolv.conf` only as a fallback.
fn dns_server() -> Result<[u8; 4], ResolveError> {
    let mut info = NetInfo::zeroed();
    let have_info = netinfo(&mut info) == 0;
    if have_info && info.link == 0 {
        // No NIC, or the link is down: report that before consulting
        // resolv.conf, otherwise a configured-but-unreachable server would be
        // diagnosed as an ARP/timeout problem.
        return Err(ResolveError::NoNetwork);
    }
    if have_info && info.dns != 0 {
        return Ok(info.dns_octets());
    }
    let mut buf = [0u8; 512];
    if let Some(len) = read_small_file(b"/etc/resolv.conf", &mut buf) {
        let mut pos = 0usize;
        while pos < len {
            let end = match buf[pos..len].iter().position(|&b| b == b'\n') {
                Some(i) => pos + i,
                None => len,
            };
            let mut line = &buf[pos..end];
            pos = end + 1;
            if let Some(hash) = line.iter().position(|&b| b == b'#') {
                line = &line[..hash];
            }
            let mut fields = line.split(|&b| b == b' ' || b == b'\t' || b == b'\r');
            if let Some(kw) = fields.next() {
                if eq_ignore_ascii_case(kw, b"nameserver") {
                    if let Some(addr) = fields.find(|f| !f.is_empty()) {
                        if let Some(v4) = parse_ipv4_literal(addr) {
                            return Ok(v4);
                        }
                    }
                }
            }
        }
        // A nameserver line may exist as the first token of the line only if
        // there is no leading whitespace; the loop above handles that.
    }
    if !have_info {
        Err(ResolveError::NoNetwork)
    } else {
        Err(ResolveError::NoServer)
    }
}

fn dns_build_query(host: &[u8], qtype: u16, id: u16, out: &mut [u8; 512]) -> Result<usize, ResolveError> {
    if !valid_dns_name(host) {
        return Err(ResolveError::InvalidName);
    }
    for b in out.iter_mut() {
        *b = 0;
    }
    out[0..2].copy_from_slice(&id.to_be_bytes());
    out[2] = 0x01; // recursion desired
    out[3] = 0x00;
    out[5] = 1; // QDCOUNT
    let mut pos = 12usize;
    for label in host.split(|&b| b == b'.') {
        out[pos] = label.len() as u8;
        pos += 1;
        out[pos..pos + label.len()].copy_from_slice(label);
        pos += label.len();
    }
    out[pos] = 0;
    pos += 1;
    out[pos..pos + 2].copy_from_slice(&qtype.to_be_bytes());
    pos += 2;
    out[pos..pos + 2].copy_from_slice(&DNS_CLASS_IN.to_be_bytes());
    pos += 2;
    Ok(pos)
}

/// Skip one possibly-compressed name.  Answer records are only skipped here,
/// so a compression pointer ends the name at that point.
fn dns_skip_name(pkt: &[u8], pos: &mut usize) -> Result<(), ResolveError> {
    loop {
        if *pos >= pkt.len() {
            return Err(ResolveError::BadResponse);
        }
        let l = pkt[*pos];
        if l & 0xc0 == 0xc0 {
            *pos += 2;
            return if *pos <= pkt.len() {
                Ok(())
            } else {
                Err(ResolveError::BadResponse)
            };
        }
        if l & 0xc0 != 0 {
            return Err(ResolveError::BadResponse);
        }
        *pos += 1;
        if l == 0 {
            return Ok(());
        }
        *pos += l as usize;
        if *pos > pkt.len() {
            return Err(ResolveError::BadResponse);
        }
    }
}

fn dns_question_matches(pkt: &[u8], host: &[u8]) -> bool {
    if pkt.len() < 12 {
        return false;
    }
    let mut pos = 12usize;
    for label in host.split(|&b| b == b'.') {
        if pos >= pkt.len() {
            return false;
        }
        let n = pkt[pos] as usize;
        if n != label.len() || pos + 1 + n > pkt.len() {
            return false;
        }
        for (a, b) in pkt[pos + 1..pos + 1 + n].iter().zip(label.iter()) {
            if !a.eq_ignore_ascii_case(b) {
                return false;
            }
        }
        pos += 1 + n;
    }
    pos < pkt.len() && pkt[pos] == 0 && pos + 5 <= pkt.len()
}

/// Extract the first A or AAAA record from the answer section.
fn dns_parse_reply(
    pkt: &[u8],
    host: &[u8],
    qtype: u16,
    out: &mut [u8; 16],
) -> Result<(), ResolveError> {
    if pkt.len() < 12 {
        return Err(ResolveError::BadResponse);
    }
    let flags = be16(pkt, 2);
    if flags & 0x8000 == 0 || (flags >> 11) & 0x0f != 0 {
        // Not a response, or an opcode this client never sends.
        return Err(ResolveError::BadResponse);
    }
    let qdcount = be16(pkt, 4);
    let ancount = be16(pkt, 6);
    if qdcount == 0 || !dns_question_matches(pkt, host) {
        return Err(ResolveError::BadResponse);
    }
    if flags & 0x0200 != 0 {
        return Err(ResolveError::Truncated);
    }
    let rcode = (flags & 0x0f) as u8;
    if rcode != 0 {
        return if rcode == 3 {
            Err(ResolveError::NxDomain)
        } else {
            Err(ResolveError::Rcode(rcode))
        };
    }
    let mut pos = 12usize;
    for _ in 0..qdcount {
        dns_skip_name(pkt, &mut pos)?;
        if pos + 4 > pkt.len() {
            return Err(ResolveError::BadResponse);
        }
        let typ = be16(pkt, pos);
        let class = be16(pkt, pos + 2);
        pos += 4;
        if typ != qtype || class != DNS_CLASS_IN {
            return Err(ResolveError::BadResponse);
        }
    }
    for _ in 0..ancount {
        dns_skip_name(pkt, &mut pos)?;
        if pos + 10 > pkt.len() {
            return Err(ResolveError::BadResponse);
        }
        let typ = be16(pkt, pos);
        let class = be16(pkt, pos + 2);
        let rdlen = be16(pkt, pos + 8) as usize;
        pos += 10;
        if pos + rdlen > pkt.len() {
            return Err(ResolveError::BadResponse);
        }
        if class == DNS_CLASS_IN {
            if typ == qtype {
                let want = if qtype == DNS_TYPE_AAAA { 16 } else { 4 };
                if rdlen == want {
                    out[..want].copy_from_slice(&pkt[pos..pos + want]);
                    return Ok(());
                }
            }
        }
        pos += rdlen;
    }
    Err(ResolveError::NoRecord)
}

/// One bounded DNS exchange: send the question up to `DNS_ATTEMPTS` times and
/// wait at most `per_attempt_ms` for each reply through `poll`.
fn dns_exchange(
    host: &[u8],
    qtype: u16,
    server: [u8; 4],
    per_attempt_ms: u32,
    out: &mut [u8; 16],
) -> Result<(), ResolveError> {
    let fd = socket(AF_INET, SOCK_DGRAM, 0);
    if fd < 3 {
        return Err(ResolveError::NoNetwork);
    }
    let fd = fd as usize;
    let addr = SockAddrIn::new(server, DNS_PORT);
    if connect(fd, &addr) != 0 {
        close(fd);
        // UDP connect resolves the next-hop MAC, so a failure here means no
        // route/ARP for the server, not necessarily a downed link.
        return Err(ResolveError::Unreachable);
    }
    let mut id_bytes = [0u8; 2];
    let mut id = 0u16;
    if random(&mut id_bytes) == 2 {
        id = u16::from_be_bytes(id_bytes);
    }
    if id == 0 {
        // A zero ID is legal, but deriving one from the clock keeps retries
        // distinguishable if SYS_RANDOM is unavailable.
        id = (uptime() as u16).wrapping_mul(40503) ^ 0x5a5a;
    }
    let mut query = [0u8; 512];
    let qlen = match dns_build_query(host, qtype, id, &mut query) {
        Ok(n) => n,
        Err(e) => {
            close(fd);
            return Err(e);
        }
    };
    let mut reply = [0u8; 512];
    let mut result = Err(ResolveError::Timeout);
    for _ in 0..DNS_ATTEMPTS {
        let sent = send(fd, &query[..qlen], 0);
        if sent != qlen as isize {
            result = Err(ResolveError::Unreachable);
            break;
        }
        let mut pfd = [PollFd::new(fd as i32, POLLIN)];
        let ready = poll(&mut pfd, per_attempt_ms as i64);
        if ready < 0 {
            result = Err(ResolveError::BadResponse);
            break;
        }
        if ready == 0 || pfd[0].revents & POLLIN == 0 {
            continue;
        }
        let n = recv(fd, &mut reply, 0);
        if n <= 0 {
            continue;
        }
        let n = n as usize;
        if n < 12 || be16(&reply, 0) != id {
            // A stale/unrelated datagram: keep waiting for a matching one.
            continue;
        }
        result = dns_parse_reply(&reply[..n], host, qtype, out);
        break;
    }
    close(fd);
    result
}

fn resolve_host(host: &[u8], want_v6: bool, timeout_ms: u32) -> Result<[u8; 16], ResolveError> {
    let name = trim_root_dot(host);
    if name.is_empty() || name.len() > DNS_NAME_MAX {
        return Err(ResolveError::InvalidName);
    }
    let mut out = [0u8; 16];
    if hosts_lookup(name, want_v6, &mut out) {
        return Ok(out);
    }
    let server = dns_server()?;
    // Clamp the caller's per-attempt wait: a lookup must stay bounded even if
    // a caller passes 0 or a very large value.
    let per_attempt = if timeout_ms == 0 {
        DNS_ATTEMPT_TIMEOUT_MS
    } else {
        timeout_ms.min(10_000)
    };
    dns_exchange(
        name,
        if want_v6 { DNS_TYPE_AAAA } else { DNS_TYPE_A },
        server,
        per_attempt,
        &mut out,
    )?;
    Ok(out)
}

/// Resolve `host` to IPv4 (`/etc/hosts`, then DNS A).  Numeric literals are
/// returned immediately and never touch the network or the hosts file.
pub fn resolve_host_v4(host: &[u8], timeout_ms: u32) -> Result<[u8; 4], ResolveError> {
    if let Some(ip) = parse_ipv4_literal(host) {
        return Ok(ip);
    }
    if parse_ipv6_literal(host).is_some() {
        return Err(ResolveError::InvalidName);
    }
    let bytes = resolve_host(host, false, timeout_ms)?;
    Ok([bytes[0], bytes[1], bytes[2], bytes[3]])
}

/// Resolve `host` to IPv6 (`/etc/hosts`, then DNS AAAA).  Numeric literals are
/// returned immediately and never touch the network or the hosts file.
pub fn resolve_host_v6(host: &[u8], timeout_ms: u32) -> Result<[u8; 16], ResolveError> {
    if let Some(ip) = parse_ipv6_literal(host) {
        return Ok(ip);
    }
    if parse_ipv4_literal(host).is_some() {
        return Err(ResolveError::InvalidName);
    }
    resolve_host(host, true, timeout_ms)
}

// ---------------------------------------------------------------------------
// Network control (SYS_NETCTL 102) and UTS hostname (SYS_HOSTNAME 103)
// ---------------------------------------------------------------------------
//
// Both structures are fixed-layout and version/size checked by the kernel;
// callers never pass raw kernel pointers.  `ip`/`mask`/`gw`/`dns` use the
// same network-order u32 representation as `NetInfo` (`to_be_bytes()` yields
// the dotted quad).

pub const NETCTL_VERSION: u32 = 1;
pub const NETCTL_OP_GET: u32 = 1;
pub const NETCTL_OP_DHCP: u32 = 2;
pub const NETCTL_OP_SET: u32 = 3;
pub const NETCTL_DHCP_TIMEOUT_MAX_MS: u32 = 15_000;
pub const NETCTL_SOURCE_NONE: u32 = 0;
pub const NETCTL_SOURCE_STATIC: u32 = 1;
pub const NETCTL_SOURCE_DHCP: u32 = 2;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct NetCtlReq {
    pub version: u32,
    pub size: u32,
    pub op: u32,
    pub flags: u32,
    pub timeout_ms: u32,
    pub ip: u32,
    pub mask: u32,
    pub gw: u32,
    pub dns: u32,
    pub _reserved: u32,
}
const _: () = assert!(core::mem::size_of::<NetCtlReq>() == 40);

#[repr(C)]
#[derive(Clone, Copy)]
pub struct NetCtlResp {
    pub version: u32,
    pub size: u32,
    pub err: i32,
    pub source: u32,
    pub present: u32,
    pub link: u32,
    pub ip: u32,
    pub mask: u32,
    pub gw: u32,
    pub dns: u32,
    pub dhcp_leased: u32,
    pub lease_remaining_s: u32,
    pub dhcp_server: u32,
    pub dhcp_attempts: u32,
    pub dhcp_failures: u32,
    pub _reserved: u32,
}
const _: () = assert!(core::mem::size_of::<NetCtlResp>() == 64);

impl NetCtlReq {
    pub const fn zeroed(op: u32) -> Self {
        NetCtlReq {
            version: NETCTL_VERSION,
            size: core::mem::size_of::<NetCtlReq>() as u32,
            op,
            flags: 0,
            timeout_ms: 0,
            ip: 0,
            mask: 0,
            gw: 0,
            dns: 0,
            _reserved: 0,
        }
    }
}

impl NetCtlResp {
    pub const fn zeroed() -> Self {
        NetCtlResp {
            version: NETCTL_VERSION,
            size: core::mem::size_of::<NetCtlResp>() as u32,
            err: 0,
            source: NETCTL_SOURCE_NONE,
            present: 0,
            link: 0,
            ip: 0,
            mask: 0,
            gw: 0,
            dns: 0,
            dhcp_leased: 0,
            lease_remaining_s: 0,
            dhcp_server: 0,
            dhcp_attempts: 0,
            dhcp_failures: 0,
            _reserved: 0,
        }
    }
    pub fn ip_octets(&self) -> [u8; 4] {
        self.ip.to_be_bytes()
    }
    pub fn mask_octets(&self) -> [u8; 4] {
        self.mask.to_be_bytes()
    }
    pub fn gw_octets(&self) -> [u8; 4] {
        self.gw.to_be_bytes()
    }
    pub fn dns_octets(&self) -> [u8; 4] {
        self.dns.to_be_bytes()
    }
}

/// Prefix length to IPv4 netmask (same representation as `NetCtlResp::mask`).
pub fn ipv4_mask(prefix: u8) -> u32 {
    if prefix == 0 {
        0
    } else if prefix >= 32 {
        u32::MAX
    } else {
        u32::MAX << (32 - prefix as u32)
    }
}

/// GET: current link/IP/DHCP state.  Succeeds with `present=0` when no NIC is
/// installed.
pub fn netctl_get(out: &mut NetCtlResp) -> isize {
    let req = NetCtlReq::zeroed(NETCTL_OP_GET);
    unsafe { syscall2(SYS_NETCTL, &req as *const NetCtlReq as usize, out as *mut NetCtlResp as usize) }
}

/// DHCP: bounded DISCOVER/OFFER/REQUEST/ACK.  `timeout_ms` 0 means the kernel
/// default (5000 ms); the kernel caps it at `NETCTL_DHCP_TIMEOUT_MAX_MS`.
pub fn netctl_dhcp(timeout_ms: u32, out: &mut NetCtlResp) -> isize {
    let mut req = NetCtlReq::zeroed(NETCTL_OP_DHCP);
    req.timeout_ms = timeout_ms;
    unsafe { syscall2(SYS_NETCTL, &req as *const NetCtlReq as usize, out as *mut NetCtlResp as usize) }
}

/// SET static IPv4 configuration.  Octets are in presentation order
/// (10.0.2.15 -> `[10, 0, 2, 15]`); `prefix` is 1..=32.
pub fn netctl_set(
    ip: [u8; 4],
    prefix: u8,
    gw: [u8; 4],
    dns: [u8; 4],
    out: &mut NetCtlResp,
) -> isize {
    let mut req = NetCtlReq::zeroed(NETCTL_OP_SET);
    req.ip = u32::from_be_bytes(ip);
    req.mask = ipv4_mask(prefix);
    req.gw = u32::from_be_bytes(gw);
    req.dns = u32::from_be_bytes(dns);
    unsafe { syscall2(SYS_NETCTL, &req as *const NetCtlReq as usize, out as *mut NetCtlResp as usize) }
}

/// `SYS_HOSTNAME` fixed wire buffer (80 bytes, name bounded to 64 bytes).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct HostnameBuf {
    pub version: u32,
    pub size: u32,
    pub len: u32,
    pub flags: u32,
    pub name: [u8; 64],
}
const _: () = assert!(core::mem::size_of::<HostnameBuf>() == 80);
pub const HOSTNAME_VERSION: u32 = 1;

fn hostname_buf() -> HostnameBuf {
    HostnameBuf {
        version: HOSTNAME_VERSION,
        size: core::mem::size_of::<HostnameBuf>() as u32,
        len: 0,
        flags: 0,
        name: [0; 64],
    }
}

/// GET the initial UTS nodename.  Returns the used prefix length; the name is
/// NUL-padded in `out` (64 bytes).
pub fn hostname_get(out: &mut [u8; 64]) -> Result<usize, isize> {
    let mut buf = hostname_buf();
    let r = unsafe { syscall2(SYS_HOSTNAME, 0, &mut buf as *mut HostnameBuf as usize) };
    if r < 0 {
        return Err(r);
    }
    *out = buf.name;
    Ok((buf.len as usize).min(out.len()))
}

/// SET the initial UTS nodename (root only).  `name` is validated by the
/// kernel: 1..=64 bytes of ASCII letters/digits/`-`/`_`/`.`.  This applies the
/// runtime value; `settings hostname` also persists it.
pub fn hostname_set(name: &[u8]) -> isize {
    if name.is_empty() || name.len() > 64 {
        return EINVAL;
    }
    let mut buf = hostname_buf();
    buf.len = name.len() as u32;
    buf.name[..name.len()].copy_from_slice(name);
    unsafe { syscall2(SYS_HOSTNAME, 1, &mut buf as *mut HostnameBuf as usize) }
}

// ---------------------------------------------------------------------------
// Grouped-commit filesystem transaction (SYS_FS_TXN 110)
// ---------------------------------------------------------------------------

/// Begin a grouped-commit transaction on the writable FFS2 mount.  Returns 0
/// on success or a negative errno when the mount has no FFS2 batch (for
/// example a memfs test root); callers keep working unbatched in that case.
pub fn fs_txn_begin() -> isize {
    unsafe { syscall1(SYS_FS_TXN, 0) }
}

/// Publish and end the transaction started by [`fs_txn_begin`].  Returns 0
/// on success or a negative errno; the caller should treat failure as an I/O
/// error on the mount.
pub fn fs_txn_end() -> isize {
    unsafe { syscall1(SYS_FS_TXN, 1) }
}

// ---------------------------------------------------------------------------
// Ping probe (SYS_PING 109)
// ---------------------------------------------------------------------------
// The kernel already owns a complete, tested ICMP/ICMPv6 echo client (route
// selection, ARP/NDP, payload tagging, reassembly length checks, timeouts and
// a typed failure reason).  Ring-3 has no raw ICMP socket, so `ping` is one
// syscall per probe rather than a userspace stack.  The cost is stated in the
// tool's usage text: no `-I` source pinning beyond what the route picks, no
// arbitrary payload injection, no flood mode, no broadcast/multicast.
//
// Honest limits, mirrored from the kernel:
//   * `rtt_ms` is whole PIT milliseconds (1 kHz); a sub-millisecond reply is
//     reported as 0, never as invented precision.
//   * `ttl`/`hop_limit` are 0 = "not reported by this stack".  The receive
//     path does not record them; printing 64 would be a fabrication.
//   * Reply acceptance is `(seq, payload_len, payload tag)`, not the ICMP
//     identifier or the reply source, so this is not spoof-resistant yet.

pub const PING_VERSION: u32 = 1;
pub const PING_OP_ECHO_V4: u32 = 0;
pub const PING_OP_ECHO_V6: u32 = 1;
/// Payload used when `payload_len == 0`.
pub const PING_DEFAULT_PAYLOAD: u16 = 32;
/// Probe timeout used when `timeout_ms == 0`.
pub const PING_DEFAULT_TIMEOUT_MS: u32 = 1000;
pub const PING_TIMEOUT_MIN_MS: u32 = 50;
pub const PING_TIMEOUT_MAX_MS: u32 = 10_000;
/// Smallest accepted ICMP data length.
pub const PING_MIN_PAYLOAD: u16 = 8;
/// Largest accepted ICMP data length (`net::IPV4_MAX_PAYLOAD`).
pub const PING_MAX_PAYLOAD: u16 = 8192;

/// `PingError` discriminants, as carried in `PingResp.status`.  Stable wire
/// numbering; 0 means success.
pub const PING_STATUS_OK: u32 = 0;
pub const PING_STATUS_NOT_READY: u32 = 1;
pub const PING_STATUS_LINK_DOWN: u32 = 2;
pub const PING_STATUS_ARP_TIMEOUT: u32 = 3;
pub const PING_STATUS_NDP_TIMEOUT: u32 = 4;
pub const PING_STATUS_TIMEOUT: u32 = 5;
pub const PING_STATUS_NO_ROUTE: u32 = 6;
pub const PING_STATUS_TOO_LARGE: u32 = 7;

/// Native errno values appended by `SYS_PING` (`ENODEV`/`ETIMEDOUT`/
/// `ENETDOWN` already exist above).  Keep in step with
/// `kernel/src/net.rs::PingError::errno`.
pub const EMSGSIZE: isize = -90;
pub const ENETUNREACH: isize = -101;
pub const EHOSTUNREACH: isize = -113;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct PingReq {
    pub version: u32,
    pub size: u32,
    pub op: u32,
    pub flags: u32,
    pub seq: u16,
    pub payload_len: u16,
    pub timeout_ms: u32,
    pub addr: [u8; 16],
    pub _reserved: [u32; 2],
}
const _: () = assert!(core::mem::size_of::<PingReq>() == 48);

#[repr(C)]
#[derive(Clone, Copy)]
pub struct PingResp {
    pub version: u32,
    pub size: u32,
    pub err: i32,
    pub status: u32,
    pub seq: u16,
    pub payload_len: u16,
    pub rtt_ms: u32,
    pub ttl: u8,
    pub hop_limit: u8,
}
const _: () = assert!(core::mem::size_of::<PingResp>() == 28);

impl PingReq {
    /// IPv4 echo request.  `payload_len == 0` selects the kernel default
    /// (32); `timeout_ms == 0` selects 1000 ms.
    pub const fn echo_v4(addr: [u8; 4], seq: u16, payload_len: u16, timeout_ms: u32) -> Self {
        PingReq {
            version: PING_VERSION,
            size: core::mem::size_of::<PingReq>() as u32,
            op: PING_OP_ECHO_V4,
            flags: 0,
            seq,
            payload_len,
            timeout_ms,
            addr: [addr[0], addr[1], addr[2], addr[3], 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            _reserved: [0, 0],
        }
    }

    /// ICMPv6 echo request.  The kernel's v6 path has no size parameter, so
    /// `payload_len` must be 0 or 32; anything else is `EINVAL` rather than a
    /// silently-ignored size.
    pub const fn echo_v6(addr: [u8; 16], seq: u16, timeout_ms: u32) -> Self {
        PingReq {
            version: PING_VERSION,
            size: core::mem::size_of::<PingReq>() as u32,
            op: PING_OP_ECHO_V6,
            flags: 0,
            seq,
            payload_len: PING_DEFAULT_PAYLOAD,
            timeout_ms,
            addr,
            _reserved: [0, 0],
        }
    }
}

impl PingResp {
    pub const fn zeroed() -> Self {
        PingResp {
            version: PING_VERSION,
            size: core::mem::size_of::<PingResp>() as u32,
            err: 0,
            status: PING_STATUS_OK,
            seq: 0,
            payload_len: 0,
            rtt_ms: 0,
            ttl: 0,
            hop_limit: 0,
        }
    }

    /// `true` when this response carries a measurement.
    pub fn ok(&self) -> bool {
        self.err == 0
    }

    /// Human-readable reason for a failed probe.  These are the kernel's own
    /// `PingError` classes, which is why `ping` can say *why* a probe failed
    /// instead of only `EHOSTUNREACH`.
    pub fn reason(&self) -> &'static str {
        match self.status {
            PING_STATUS_NOT_READY => "networking disabled (no supported NIC)",
            PING_STATUS_LINK_DOWN => "network link is down",
            PING_STATUS_ARP_TIMEOUT => "no ARP reply from the destination",
            PING_STATUS_NDP_TIMEOUT => "no NDP neighbour advertisement",
            PING_STATUS_TIMEOUT => "no ICMP echo reply",
            PING_STATUS_NO_ROUTE => "no IPv6 source/route configured",
            PING_STATUS_TOO_LARGE => "requested payload exceeds the datagram cap",
            _ => "probe failed",
        }
    }
}

/// One `SYS_PING` probe.  Returns the response's `err` (0 or a negative
/// native errno); `out` is always fully written, including on a rejected
/// request.
pub fn ping_probe(req: &PingReq, out: &mut PingResp) -> isize {
    unsafe {
        syscall2(
            SYS_PING,
            req as *const PingReq as usize,
            out as *mut PingResp as usize,
        )
    }
}

// ---------------------------------------------------------------------------
// Mount API (native syscalls 39..41)
// ---------------------------------------------------------------------------

pub const SYS_MOUNT: usize = 39;
pub const SYS_UMOUNT: usize = 40;
pub const SYS_MOUNTS: usize = 41;

pub const EBUSY: isize = -16;
pub const ENODEV: isize = -19;
pub const ENOTDIR: isize = -20;
pub const EISDIR: isize = -21;
pub const ENOSPC: isize = -28;
pub const EROFS: isize = -30;
pub const ENAMETOOLONG: isize = -36;
pub const ENOTEMPTY: isize = -39;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct MountInfo {
    pub point: [u8; 64],
    pub source: [u8; 24],
    pub kind: u8,
    pub rw: u8,
    pub _pad: [u8; 2],
    pub refs: u32,
    pub free_bytes: u64,
    pub total_bytes: u64,
}

impl MountInfo {
    pub fn point_str(&self) -> &[u8] {
        let n = self.point.iter().position(|&b| b == 0).unwrap_or(64);
        &self.point[..n]
    }

    pub fn source_str(&self) -> &[u8] {
        let n = self.source.iter().position(|&b| b == 0).unwrap_or(24);
        &self.source[..n]
    }
}

/// Mount `source` (`ata1m`, `ata1m:1`, `ahci0`, `nvme0`, ...) on `target`.
/// `flags` bit 0 selects read-only.
pub fn mount(source: &[u8], target: &[u8], flags: usize) -> isize {
    unsafe {
        syscall5(
            SYS_MOUNT,
            source.as_ptr() as usize,
            source.len(),
            target.as_ptr() as usize,
            target.len(),
            flags,
        )
    }
}

pub fn umount(target: &[u8]) -> isize {
    unsafe { syscall2(SYS_UMOUNT, target.as_ptr() as usize, target.len()) }
}

/// Fill `out` with the current mount table.  Returns the number of entries.
pub fn mounts(out: &mut [MountInfo]) -> isize {
    unsafe { syscall2(SYS_MOUNTS, out.as_mut_ptr() as usize, out.len()) }
}

// ---------------------------------------------------------------------------
// Terminal / job control (native syscalls 58..67; dup2 lives at 54)
// ---------------------------------------------------------------------------
//
// The kernel surface is documented in docs/SHELL.md.  The PTY and
// ioctl paths deliberately use the Linux errno numbers for EIO (-5), ENXIO
// (-6) and ENOTTY (-25); the native table already reuses Linux numbers for
// file/mount errors.

pub const SYS_IOCTL: usize = 58;
pub const SYS_SETSID: usize = 59;
pub const SYS_GETPGRP: usize = 60;
pub const SYS_GETSID: usize = 61;
pub const SYS_SIGACTION: usize = 62;
pub const SYS_SIGRETURN: usize = 63;
pub const SYS_SIGPROCMASK: usize = 64;
pub const SYS_WAIT_STATUS: usize = 65;
pub const SYS_SETPGID: usize = 67;

pub const O_NOCTTY: usize = 0x100;
pub const O_NONBLOCK: usize = 0x800;

pub const EIO: isize = -5;
pub const ENXIO: isize = -6;
pub const ENOTTY: isize = -25;

pub const SIGHUP: usize = 1;
pub const SIGINT: usize = 2;
pub const SIGQUIT: usize = 3;
pub const SIGKILL: usize = 9;
pub const SIGUSR1: usize = 10;
pub const SIGSEGV: usize = 11;
pub const SIGTERM: usize = 15;
pub const SIGCHLD: usize = 17;
pub const SIGCONT: usize = 18;
pub const SIGSTOP: usize = 19;
pub const SIGTSTP: usize = 20;
pub const SIGTTIN: usize = 21;
pub const SIGTTOU: usize = 22;
pub const SIGWINCH: usize = 28;

pub const SIG_DFL: usize = 0;
pub const SIG_IGN: usize = 1;

pub const SIG_BLOCK: usize = 0;
pub const SIG_UNBLOCK: usize = 1;
pub const SIG_SETMASK: usize = 2;

pub const WNOHANG: usize = 1;
pub const WUNTRACED: usize = 2;
pub const WCONTINUED: usize = 8;

pub const TCGETS: usize = 0x5401;
pub const TCSETS: usize = 0x5402;
pub const TCSETSW: usize = 0x5403;
pub const TCSETSF: usize = 0x5404;
pub const TCFLSH: usize = 0x540B;
pub const TIOCSCTTY: usize = 0x540E;
pub const TIOCGPGRP: usize = 0x540F;
pub const TIOCSPGRP: usize = 0x5410;
pub const TIOCGWINSZ: usize = 0x5413;
pub const TIOCSWINSZ: usize = 0x5414;
pub const FIONREAD: usize = 0x541B;
pub const TIOCNOTTY: usize = 0x5422;
pub const TIOCGPTN: usize = 0x8004_5430;
pub const TIOCSPTLCK: usize = 0x4004_5431;

pub const ICANON: u32 = 0x0002;
pub const ISIG: u32 = 0x0001;
pub const ECHO: u32 = 0x0008;
pub const TOSTOP: u32 = 0x0100;

/// Native kernel termios: 36 bytes, the same layout `kernel/src/pty.rs`
/// stores.  `cc[0..19]` is the control-character array at offset 17.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Termios {
    pub iflag: u32,
    pub oflag: u32,
    pub cflag: u32,
    pub lflag: u32,
    pub line: u8,
    pub cc: [u8; 19],
}

impl Termios {
    pub const fn zeroed() -> Self {
        Termios {
            iflag: 0,
            oflag: 0,
            cflag: 0,
            lflag: 0,
            line: 0,
            cc: [0; 19],
        }
    }
}

const _: () = assert!(core::mem::size_of::<Termios>() == 36);

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Winsize {
    pub ws_row: u16,
    pub ws_col: u16,
    pub ws_xpixel: u16,
    pub ws_ypixel: u16,
}

impl Winsize {
    pub const fn zeroed() -> Self {
        Winsize {
            ws_row: 0,
            ws_col: 0,
            ws_xpixel: 0,
            ws_ypixel: 0,
        }
    }
}

/// Native `struct ferrum_sigaction` (32 bytes).  `handler` is `SIG_DFL`,
/// `SIG_IGN` or a user function address; `restorer` is written below the
/// handler's stack frame and must execute `SYS_SIGRETURN` (the built-in
/// `__ferrum_sigreturn` does).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct SigAction {
    pub handler: u64,
    pub flags: u64,
    pub restorer: u64,
    pub mask: u64,
}

impl SigAction {
    pub const fn zeroed() -> Self {
        SigAction {
            handler: 0,
            flags: 0,
            restorer: 0,
            mask: 0,
        }
    }
}

/// Handler-return trampoline.  The kernel puts its address at the top of the
/// signal frame; when the handler returns, `SYS_SIGRETURN` restores the
/// interrupted context.
#[unsafe(naked)]
#[no_mangle]
pub extern "C" fn __ferrum_sigreturn() -> ! {
    naked_asm!("mov rax, 63", "syscall", "ud2")
}

pub fn ioctl(fd: usize, cmd: usize, arg: usize) -> isize {
    unsafe { syscall3(SYS_IOCTL, fd, cmd, arg) }
}

pub fn ioctl_ptr<T>(fd: usize, cmd: usize, arg: &mut T) -> isize {
    ioctl(fd, cmd, arg as *mut T as usize)
}

pub fn ioctl_ptr_const<T>(fd: usize, cmd: usize, arg: &T) -> isize {
    ioctl(fd, cmd, arg as *const T as usize)
}

pub fn setsid() -> isize {
    unsafe { syscall0(SYS_SETSID) }
}

pub fn getpgrp() -> isize {
    unsafe { syscall0(SYS_GETPGRP) }
}

pub fn getsid(pid: usize) -> isize {
    unsafe { syscall1(SYS_GETSID, pid) }
}

pub fn setpgid(pid: usize, pgid: usize) -> isize {
    unsafe { syscall2(SYS_SETPGID, pid, pgid) }
}

pub fn sigaction(sig: usize, act: &SigAction) -> isize {
    unsafe { syscall3(SYS_SIGACTION, sig, act as *const SigAction as usize, 0) }
}

pub fn sigaction_old(sig: usize, act: &SigAction, old: &mut SigAction) -> isize {
    unsafe {
        syscall3(
            SYS_SIGACTION,
            sig,
            act as *const SigAction as usize,
            old as *mut SigAction as usize,
        )
    }
}

/// Install `handler` (or SIG_DFL/SIG_IGN) with the built-in restorer.
pub fn signal(sig: usize, handler: usize) -> isize {
    let mut act = SigAction::zeroed();
    act.handler = handler as u64;
    act.restorer = __ferrum_sigreturn as usize as u64;
    sigaction(sig, &act)
}

pub fn sigprocmask(how: usize, set: &u64, old: Option<&mut u64>) -> isize {
    let oldp = match old {
        Some(o) => o as *mut u64 as usize,
        None => 0,
    };
    unsafe { syscall3(SYS_SIGPROCMASK, how, set as *const u64 as usize, oldp) }
}

pub fn sig_mask(sig: usize) -> u64 {
    1u64 << (sig - 1)
}

/// `wait_status(pid, options, &mut status)`; returns the child pid, 0 for
/// WNOHANG with no event, or a negative errno.
pub fn wait_status(pid: usize, options: usize, status: &mut u32) -> isize {
    unsafe { syscall3(SYS_WAIT_STATUS, pid, options, status as *mut u32 as usize) }
}

/// Signal form of `kill`.  `pid` > 0 targets one process, 0 the caller's
/// process group and a negative value that process group.
pub fn kill_sig(pid: i32, sig: usize) -> isize {
    unsafe { syscall2(SYS_KILL, pid as usize, sig) }
}

pub fn wifexited(status: u32) -> bool {
    status & 0x7f == 0
}

pub fn wexitstatus(status: u32) -> u32 {
    (status >> 8) & 0xff
}

pub fn wifsignaled(status: u32) -> bool {
    (((status & 0x7f) as i32 + 1) >> 1) > 0
}

pub fn wtermsig(status: u32) -> u32 {
    status & 0x7f
}

pub fn wifstopped(status: u32) -> bool {
    status & 0xff == 0x7f
}

pub fn wstopsig(status: u32) -> u32 {
    (status >> 8) & 0xff
}

pub fn wifcontinued(status: u32) -> bool {
    status == 0xffff
}

// ---------------------------------------------------------------------------
// Native IPC and device syscalls (68..76; ioctl is 58, docs/USERLAND.md)
// ---------------------------------------------------------------------------

pub const SYS_SOCKETPAIR: usize = 68;
pub const SYS_BIND: usize = 69;
pub const SYS_LISTEN: usize = 70;
pub const SYS_ACCEPT: usize = 71;
pub const SYS_SENDMSG: usize = 72;
pub const SYS_RECVMSG: usize = 73;
pub const SYS_MEMFD_CREATE: usize = 74;
pub const SYS_RING_SUBMIT: usize = 111;
pub const SYS_RING_WAIT: usize = 112;
pub const SYS_RING_COMPLETIONS: usize = 113;
pub const SYS_DUP: usize = 114;
pub const SYS_MMAP_FD: usize = 75;
pub const SYS_POLL: usize = 76;
/// `clock_gettime(clockid, struct Timespec*)`; added in native ABI M1.
pub const SYS_CLOCK_GETTIME: usize = 77;
/// `readv(fd, struct Iovec*, count)`; added in native ABI M1.
pub const SYS_READV: usize = 78;
/// `writev(fd, struct Iovec*, count)`; added in native ABI M1.
pub const SYS_WRITEV: usize = 79;
/// `pollset_register(pollfd*, count, flags)`; native ABI M2.
pub const SYS_POLLSET_REGISTER: usize = 80;
/// `pollset_wait(handle, u16 *revents, count, timeout_ms)`; native ABI M2.
pub const SYS_POLLSET_WAIT: usize = 81;
/// `pollset_free(handle)`; native ABI M2.
pub const SYS_POLLSET_FREE: usize = 82;

// Native process/thread block (additive native ABI entries; never Linux
// numbers).
/// `fork()`: child pid in the parent, 0 in the child.
pub const SYS_FORK: usize = 83;
/// `thread_create(entry, arg, stack_top, tls_base)` -> tid.
pub const SYS_THREAD_CREATE: usize = 84;
/// `thread_join(tid, i32 *status)` -> 0.
pub const SYS_THREAD_JOIN: usize = 85;
/// `thread_detach(tid)` -> 0.
pub const SYS_THREAD_DETACH: usize = 86;
/// `gettid()`.
pub const SYS_GETTID: usize = 87;
/// `set_tls(base)`.
pub const SYS_SET_TLS: usize = 88;
/// `get_tls()`.
pub const SYS_GET_TLS: usize = 89;
/// `mmap_lazy(len, prot)`: demand-zero mapping for thread stacks.
pub const SYS_MMAP_LAZY: usize = 90;
/// `thread_exit(code)`: exit only the calling worker thread.
pub const SYS_THREAD_EXIT: usize = 91;
/// `futex(addr, op, val, timeout_ms, addr2, nr)`.
pub const SYS_FUTEX: usize = 92;
/// `mprotect(addr, len, prot)`; PROT_NONE guard pages in M1.
pub const SYS_MPROTECT: usize = 94;
/// `thread_join_timeout(tid, i32 *status, timeout_ms)`.
pub const SYS_THREAD_JOIN_TIMEOUT: usize = 97;

pub const ETIMEDOUT: isize = -10;
pub const ESRCH: isize = -11;
pub const EDEADLK: isize = -12;
pub const ENOTSUP: isize = -14;
/// `netctl` DHCP while the carrier is down (native errno append).
pub const ENETDOWN: isize = -41;

/// Native `fork`.  The child resumes at the same instruction with the same
/// registers except `rax == 0`; pages are shared copy-on-write.
pub fn fork() -> isize {
    unsafe { syscall0(SYS_FORK) }
}

/// `gettid()`: the vDSO v3 page publishes the calling task's unique tid in a
/// formerly-reserved slot (`user.rs::VDSO_OFF_TID`), so the common case is one
/// seqlock-free field load.  Zero means "this kernel did not publish it" (every
/// pre-existing v3 page left the slot zero), so the wrapper falls back to the
/// `SYS_GETTID` trap.  The value is written under the page seqlock, so read it
/// only when `seq` is even and re-read if it changed; the kernel only writes
/// this field while the seqlock is odd.
pub fn gettid() -> isize {
    let p = vdso_ptr();
    unsafe {
        if vdso_present() {
            for _ in 0..4 {
                let s1 = core::ptr::read_volatile(core::ptr::addr_of!((*p).seq));
                if s1 & 1 != 0 {
                    continue;
                }
                let tid = core::ptr::read_volatile(core::ptr::addr_of!((*p)._reserved[3]));
                let s2 = core::ptr::read_volatile(core::ptr::addr_of!((*p).seq));
                if s1 != s2 {
                    continue;
                }
                if tid != 0 {
                    return tid as isize;
                }
                break;
            }
        }
        syscall0(SYS_GETTID)
    }
}

/// Install the caller's IA32_FS_BASE.  TLS data is user-owned; the kernel only
/// stores the base and restores it on every context switch.
pub fn set_tls(base: usize) -> isize {
    unsafe { syscall1(SYS_SET_TLS, base) }
}

pub fn get_tls() -> isize {
    unsafe { syscall0(SYS_GET_TLS) }
}

pub type ThreadFn = extern "C" fn(usize) -> i32;

#[repr(C)]
struct ThreadStart {
    func: ThreadFn,
    arg: usize,
}

/// One cached thread stack.  `tid` is 0 while the record is free.
struct StackRec {
    tid: core::sync::atomic::AtomicUsize,
    base: core::sync::atomic::AtomicUsize,
    size: core::sync::atomic::AtomicUsize,
}

impl StackRec {
    const fn new() -> Self {
        StackRec {
            tid: core::sync::atomic::AtomicUsize::new(0),
            base: core::sync::atomic::AtomicUsize::new(0),
            size: core::sync::atomic::AtomicUsize::new(0),
        }
    }
}

/// Thread stacks are recycled exactly like a libc pthread stack cache: a
/// join/detach-free design would otherwise pay `mmap` page-table setup (and a
/// demand-zero fault) per thread.  Only the default 64 KiB size is cached;
/// other sizes are unmapped on join.  The free list links blocks through
/// their first word.
const THREAD_CACHE_BYTES: usize = 64 * 1024;
const THREAD_CACHE_TOTAL: usize = THREAD_CACHE_BYTES + 4096; // payload + guard
const THREAD_CACHE_RECS: usize = 64;
static STACK_RECS: [StackRec; THREAD_CACHE_RECS] =
    [const { StackRec::new() }; THREAD_CACHE_RECS];
static STACK_FREE: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
static STACK_LOCK: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

fn stack_lock() {
    use core::sync::atomic::Ordering;
    while STACK_LOCK
        .compare_exchange_weak(0, 1, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        core::hint::spin_loop();
    }
}

fn stack_unlock() {
    STACK_LOCK.store(0, core::sync::atomic::Ordering::Release);
}

unsafe fn stack_alloc(payload: usize) -> Option<usize> {
    use core::sync::atomic::Ordering;
    if payload != THREAD_CACHE_BYTES {
        return None;
    }
    stack_lock();
    let head = STACK_FREE.load(Ordering::Relaxed);
    if head != 0 {
        // The first word of a cached block is the guard page and faults on
        // access; linkage lives in the first usable page above it.
        let next = core::ptr::read_volatile((head + 4096) as *const usize);
        STACK_FREE.store(next, Ordering::Relaxed);
    }
    stack_unlock();
    if head != 0 { Some(head) } else { None }
}

unsafe fn stack_release(base: usize, total: usize) {
    use core::sync::atomic::Ordering;
    if base == 0 {
        return;
    }
    if total != THREAD_CACHE_TOTAL {
        let _ = munmap(base, total);
        return;
    }
    stack_lock();
    let head = STACK_FREE.load(Ordering::Relaxed);
    core::ptr::write_volatile((base + 4096) as *mut usize, head);
    STACK_FREE.store(base, Ordering::Relaxed);
    stack_unlock();
}

unsafe fn stack_record(tid: usize, base: usize, size: usize) {
    use core::sync::atomic::Ordering;
    stack_lock();
    for r in STACK_RECS.iter() {
        if r.tid.load(Ordering::Relaxed) == 0 {
            r.base.store(base, Ordering::Relaxed);
            r.size.store(size, Ordering::Relaxed);
            r.tid.store(tid, Ordering::Release);
            break;
        }
    }
    stack_unlock();
}

unsafe fn stack_take(tid: usize) -> Option<(usize, usize)> {
    use core::sync::atomic::Ordering;
    stack_lock();
    let mut out = None;
    for r in STACK_RECS.iter() {
        if r.tid.load(Ordering::Acquire) == tid {
            out = Some((
                r.base.swap(0, Ordering::Relaxed),
                r.size.swap(0, Ordering::Relaxed),
            ));
            r.tid.store(0, Ordering::Release);
            break;
        }
    }
    stack_unlock();
    out
}

/// First ring-3 code of a native thread.  The kernel enters it with
/// `rdi = *ThreadStart`; it calls the user function and exits the thread with
/// that return value as the join status.
extern "C" fn thread_trampoline(start: *const ThreadStart) -> ! {
    let (f, a) = unsafe { ((*start).func, (*start).arg) };
    let code = f(a);
    thread_exit(code as usize)
}

/// Exit only the calling worker thread; the process and its other threads
/// continue.  A leader calling this gets EINVAL (use `exit` for the process).
pub fn thread_exit(code: usize) -> ! {
    let r = unsafe { syscall1(SYS_THREAD_EXIT, code) };
    if r < 0 {
        // A leader cannot exit only itself; fall back to process exit so a
        // stray call cannot spin forever.
        exit(code);
    }
    loop {
        core::hint::spin_loop();
    }
}

/// Create a native thread that shares the caller's address space and fd table.
/// The stack is a recycled 64 KiB block when available, otherwise a fresh
/// `mmap`.  `tls_base` is installed as IA32_FS_BASE; pass 0 for none.
pub fn thread_create(func: ThreadFn, arg: usize, stack_size: usize, tls_base: usize) -> isize {
    let payload = if stack_size < 16 * 1024 { 16 * 1024 } else { stack_size };
    let payload = (payload + 4095) & !4095;
    let total = payload + 4096;
    let base = match unsafe { stack_alloc(payload) } {
        Some(base) => base,
        None => {
            let p = mmap_lazy(total, PROT_READ | PROT_WRITE);
            if p < 0 {
                return p;
            }
            let base = p as usize;
            // A real guard page: the kernel converts the untouched lazy page
            // to PROT_NONE, so an overflow faults instead of growing.
            if mprotect(base, 4096, PROT_NONE) != 0 {
                let _ = munmap(base, total);
                return ENOTSUP;
            }
            base
        }
    };
    let stack = base + 4096;
    let top = (stack + payload) & !15usize;
    // SYS_THREAD_CREATE requires a 16-byte-aligned stack_top; keep the
    // ThreadStart record inside the stack and pass an aligned pointer.
    let start_ptr =
        ((top - core::mem::size_of::<ThreadStart>() - 16) & !15usize) as *mut ThreadStart;
    unsafe {
        core::ptr::write(start_ptr, ThreadStart { func, arg });
    }
    let tid = unsafe {
        syscall4(
            SYS_THREAD_CREATE,
            thread_trampoline as usize,
            start_ptr as usize,
            start_ptr as usize,
            tls_base,
        )
    };
    if tid < 0 {
        unsafe { stack_release(base, total) };
        return tid;
    }
    unsafe { stack_record(tid as usize, base, total) };
    tid
}

/// Join a native thread and reap its slot.  Writes the thread's i32 return
/// value when `status` is provided.  The cached stack is returned to the free
/// list only after the kernel has reaped the task, so it cannot be reused by
/// a still-running thread.
pub fn thread_join(tid: usize, status: Option<&mut i32>) -> isize {
    let ptr = match status {
        Some(s) => s as *mut i32 as usize,
        None => 0,
    };
    let r = unsafe { syscall2(SYS_THREAD_JOIN, tid, ptr) };
    if r == 0 {
        if let Some((base, size)) = unsafe { stack_take(tid) } {
            unsafe { stack_release(base, size) };
        }
    }
    r
}

/// Detach a native thread; its slot is reaped automatically when it exits.
/// The kernel owns the task after detach, so the stack cache cannot be
/// reclaimed until process exit (same lifetime rule as a detached pthread).
pub fn thread_detach(tid: usize) -> isize {
    unsafe { syscall1(SYS_THREAD_DETACH, tid) }
}

/// Join with a timeout in milliseconds.  `u64::MAX` waits forever; `0` is a
/// non-blocking probe.  Returns 0, `-ETIMEDOUT`, `-ESRCH`, `-EDEADLK` or
/// `-EINTR`; the target's raw i32 exit status is written on success.
pub fn thread_join_timeout(tid: usize, status: Option<&mut i32>, timeout_ms: u64) -> isize {
    let ptr = match status {
        Some(s) => s as *mut i32 as usize,
        None => 0,
    };
    let r = unsafe { syscall3(SYS_THREAD_JOIN_TIMEOUT, tid, ptr, timeout_ms as usize) };
    if r == 0 {
        if let Some((base, size)) = unsafe { stack_take(tid) } {
            unsafe { stack_release(base, size) };
        }
    }
    r
}

pub const FUTEX_WAIT: usize = 0;
pub const FUTEX_WAKE: usize = 1;
pub const FUTEX_REQUEUE: usize = 2;

/// Wait while `*addr == val`.  `timeout_ms` is relative; `u64::MAX` blocks
/// indefinitely.  Returns 0 on wake, `-EAGAIN` when the value differs,
/// `-ETIMEDOUT` or `-EINTR`.
pub fn futex_wait(addr: *const u32, val: u32, timeout_ms: u64) -> isize {
    unsafe {
        syscall4(
            SYS_FUTEX,
            addr as usize,
            FUTEX_WAIT,
            val as usize,
            timeout_ms as usize,
        )
    }
}

/// Wake at most `count` waiters on `addr`; returns the number woken.
pub fn futex_wake(addr: *const u32, count: u32) -> isize {
    unsafe { syscall3(SYS_FUTEX, addr as usize, FUTEX_WAKE, count as usize) }
}

/// Move at most `nr` waiters from `addr` to `addr2` without waking them.
pub fn futex_requeue(addr: *const u32, addr2: *const u32, nr: u32) -> isize {
    unsafe {
        syscall6(
            SYS_FUTEX,
            addr as usize,
            FUTEX_REQUEUE,
            0,
            u64::MAX as usize,
            addr2 as usize,
            nr as usize,
        )
    }
}

/// Maximum descriptors in one `SYS_POLL` array (kernel `NATIVE_POLL_MAX`).
/// The old kernel bound was 1024; a server-style program with a full
/// descriptor table hits that, so the kernel now accepts 8192 and copies the
/// array in 64-entry batches.
pub const POLL_MAX_FDS: usize = 8192;

/// Maximum descriptors in one registered poll set.
pub const POLLSET_MAX_FDS: usize = 64;

pub const CLOCK_REALTIME: usize = 0;
pub const CLOCK_MONOTONIC: usize = 1;
/// Maximum iovec count accepted by `SYS_READV`/`SYS_WRITEV`.
pub const NATIVE_IOV_MAX: usize = 8;
/// Maximum bytes per iovec accepted by `SYS_READV`/`SYS_WRITEV` (kernel
/// `NATIVE_IO_MAX`).  The old kernel bound was 1 MiB, which is smaller than a
/// single mmap'd file window; the kernel now validates 16 MiB and every
/// backend still copies in its own bounded inner chunks.
pub const NATIVE_IOV_LEN_MAX: usize = 16 * 1024 * 1024;
/// Maximum byte count for one `SYS_READ`/`SYS_WRITE`.
pub const NATIVE_IO_MAX: usize = 16 * 1024 * 1024;
/// Maximum entries one `readdir` call can return (kernel `NATIVE_READDIR_MAX`).
pub const READDIR_MAX: usize = 4096;
/// Maximum payload of the one-shot `write_file` helper (kernel
/// `NATIVE_WRITE_FILE_MAX`; it used to be 4096 bytes).
pub const WRITE_FILE_MAX: usize = 64 * 1024;

/// `struct timespec` for `SYS_CLOCK_GETTIME`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Timespec {
    pub tv_sec: i64,
    pub tv_nsec: i64,
}

impl Timespec {
    pub const fn zeroed() -> Self {
        Timespec { tv_sec: 0, tv_nsec: 0 }
    }
}

/// Scatter/gather element, layout-compatible with Linux `struct iovec`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Iovec {
    pub base: usize,
    pub len: usize,
}

impl Iovec {
    pub const fn new(base: usize, len: usize) -> Self {
        Iovec { base, len }
    }
}

pub const AF_UNIX: u16 = 1;
pub const SOCK_SEQPACKET: usize = 5;
pub const SOCK_NONBLOCK: usize = 0o4000;
pub const SOCK_CLOEXEC: usize = 0o2000000;

pub const MSG_DONTWAIT: usize = 0x40;
pub const MSG_CTRUNC: u32 = 0x8;
pub const MSG_TRUNC: u32 = 0x20;
pub const MSG_CMSG_CLOEXEC: usize = 0x4000_0000;
pub const SCM_RIGHTS: i32 = 1;
pub const SOL_SOCKET: i32 = 1;

pub const MFD_CLOEXEC: u32 = 0x0001;
pub const MFD_ALLOW_SEALING: u32 = 0x0002;

pub const PROT_READ: u32 = 0x1;
pub const PROT_WRITE: u32 = 0x2;
pub const PROT_EXEC: u32 = 0x4;
pub const PROT_NONE: u32 = 0x0;
pub const MAP_SHARED: u32 = 0x01;
pub const MAP_PRIVATE: u32 = 0x02;

pub const POLLIN: i16 = 0x001;
pub const POLLOUT: i16 = 0x004;
pub const POLLERR: i16 = 0x008;
pub const POLLHUP: i16 = 0x010;
pub const POLLNVAL: i16 = 0x020;

/// `poll(2)` descriptor entry, 8 bytes.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct PollFd {
    pub fd: i32,
    pub events: i16,
    pub revents: i16,
}

impl PollFd {
    pub const fn new(fd: i32, events: i16) -> Self {
        PollFd {
            fd,
            events,
            revents: 0,
        }
    }
}

const _: () = assert!(core::mem::size_of::<PollFd>() == 8);

/// Linux x86_64 `struct iovec`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct IoVec {
    pub base: usize,
    pub len: usize,
}

/// `struct msghdr` (56 bytes on x86_64), shared by the native `sendmsg` /
/// `recvmsg` ABI.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct MsgHdr {
    pub name: usize,
    pub namelen: u32,
    pub _pad: u32,
    pub iov: usize,
    pub iovlen: usize,
    pub control: usize,
    pub controllen: usize,
    pub flags: u32,
    pub _pad2: u32,
}

impl MsgHdr {
    pub const fn zeroed() -> Self {
        MsgHdr {
            name: 0,
            namelen: 0,
            _pad: 0,
            iov: 0,
            iovlen: 0,
            control: 0,
            controllen: 0,
            flags: 0,
            _pad2: 0,
        }
    }
}

const _: () = assert!(core::mem::size_of::<MsgHdr>() == 56);

/// `sockaddr_un` (110 bytes).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct SockAddrUn {
    pub sun_family: u16,
    pub sun_path: [u8; 108],
}

impl SockAddrUn {
    pub const fn zeroed() -> Self {
        SockAddrUn {
            sun_family: AF_UNIX,
            sun_path: [0; 108],
        }
    }

    /// Abstract name: the first path byte stays NUL and `name` follows it.
    pub fn abstract_name(name: &[u8]) -> Self {
        let mut a = SockAddrUn::zeroed();
        let n = name.len().min(107);
        a.sun_path[1..1 + n].copy_from_slice(&name[..n]);
        a
    }

    /// Filesystem name (NUL-terminated inside `sun_path`).
    pub fn path_name(name: &[u8]) -> Self {
        let mut a = SockAddrUn::zeroed();
        let n = name.len().min(107);
        a.sun_path[..n].copy_from_slice(&name[..n]);
        a
    }

    pub fn as_bytes(&self) -> &[u8] {
        unsafe {
            core::slice::from_raw_parts(
                self as *const SockAddrUn as *const u8,
                core::mem::size_of::<SockAddrUn>(),
            )
        }
    }
}

const _: () = assert!(core::mem::size_of::<SockAddrUn>() == 110);

pub fn socketpair(domain: u16, ty: usize, proto: usize, fds: &mut [i32; 2]) -> isize {
    unsafe {
        syscall4(
            SYS_SOCKETPAIR,
            domain as usize,
            ty,
            proto,
            fds.as_mut_ptr() as usize,
        )
    }
}

pub fn bind(fd: usize, addr: &[u8]) -> isize {
    unsafe { syscall3(SYS_BIND, fd, addr.as_ptr() as usize, addr.len()) }
}

pub fn listen(fd: usize, backlog: u32) -> isize {
    unsafe { syscall2(SYS_LISTEN, fd, backlog as usize) }
}

/// `accept(fd, addr, addrlen)`: pass `0, 0` to ignore the peer address.
pub fn accept(fd: usize, addr: usize, addrlen: usize) -> isize {
    unsafe { syscall3(SYS_ACCEPT, fd, addr, addrlen) }
}

/// AF_UNIX `connect(2)` with a caller-built `sockaddr_un`.
pub fn connect_unix(fd: usize, addr: &[u8]) -> isize {
    unsafe { syscall3(SYS_CONNECT, fd, addr.as_ptr() as usize, addr.len()) }
}

pub fn sendmsg(fd: usize, hdr: &mut MsgHdr, flags: usize) -> isize {
    unsafe { syscall3(SYS_SENDMSG, fd, hdr as *mut MsgHdr as usize, flags) }
}

pub fn recvmsg(fd: usize, hdr: &mut MsgHdr, flags: usize) -> isize {
    unsafe { syscall3(SYS_RECVMSG, fd, hdr as *mut MsgHdr as usize, flags) }
}

pub fn memfd_create(name: &[u8], flags: u32) -> isize {
    unsafe {
        syscall3(
            SYS_MEMFD_CREATE,
            name.as_ptr() as usize,
            name.len(),
            flags as usize,
        )
    }
}

/// `mmap_fd(fd, len, prot, flags, offset)`; native mappings start at the
/// anonymous mmap arena and grow upward.
pub fn mmap_fd(fd: usize, len: usize, prot: u32, flags: u32, offset: u64) -> isize {
    unsafe {
        syscall5(
            SYS_MMAP_FD,
            fd,
            len,
            prot as usize,
            flags as usize,
            offset as usize,
        )
    }
}

// ---------------------------------------------------------------------------
// Native ABI M3: bounded batched completion ring (syscalls 111-113)
// ---------------------------------------------------------------------------
//
// `ring_submit` queues one small operation; `ring_wait` executes the whole
// batch in one trap and returns how many completions are ready; the results
// are collected with `ring_completions`.  The caller's buffer for a
// READ/WRITE operation must stay mapped until `ring_wait` returns.  The ring
// is per-task: a `fork`/`spawn` child starts with an empty ring.

/// Ring operation: `read(fd, buf, len)`.
pub const RING_OP_READ: usize = 1;
/// Ring operation: `write(fd, buf, len)`.
pub const RING_OP_WRITE: usize = 2;
/// Ring operation: copy the 16-byte native `FsStat` for `fd` into `buf`.
pub const RING_OP_FSTAT: usize = 3;

/// One completion record; mirrors the kernel's `NativeCompl`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct RingCompl {
    pub token: u64,
    pub result: i64,
}

/// Queue one operation. `token` is echoed back in the completion.
pub fn ring_submit(fd: usize, op: usize, buf: &mut [u8], token: u64) -> isize {
    unsafe {
        syscall5(
            SYS_RING_SUBMIT,
            fd,
            op,
            buf.as_mut_ptr() as usize,
            buf.len(),
            token as usize,
        )
    }
}

/// Execute the queued batch.  Returns the number of completions ready, or a
/// negative errno.  `min_complete` is reserved for the blocking form.
pub fn ring_wait(min_complete: usize, timeout_ms: u32) -> isize {
    unsafe { syscall2(SYS_RING_WAIT, min_complete, timeout_ms as usize) }
}

/// Collect up to `out.len()` completions; returns how many were written.
pub fn ring_completions(out: &mut [RingCompl]) -> isize {
    unsafe {
        syscall2(
            SYS_RING_COMPLETIONS,
            out.as_mut_ptr() as usize,
            out.len(),
        )
    }
}

/// `poll(fds, nfds, timeout_ms)`; a negative timeout is capped at 60 s.
/// The kernel snapshots the array once, so a blocking call does not re-read
/// user memory on every wakeup.
pub fn poll(fds: &mut [PollFd], timeout_ms: i64) -> isize {
    unsafe {
        syscall3(
            SYS_POLL,
            fds.as_mut_ptr() as usize,
            fds.len(),
            timeout_ms as usize,
        )
    }
}

/// Register up to [`POLLSET_MAX_FDS`] descriptors for repeated polling.
/// Returns a non-negative per-process handle, or a negative errno
/// (`EINVAL` for a malformed/oversized array, `ENOMEM` when all native
/// registration slots are in use).  The set is owned by the calling address
/// space: `exec` and task exit destroy it, and a spawned child does not
/// inherit it.
pub fn pollset_register(fds: &[PollFd]) -> isize {
    unsafe { syscall3(SYS_POLLSET_REGISTER, fds.as_ptr() as usize, fds.len(), 0) }
}

/// Wait on a registered set.  `revents[i]` receives the readiness of the
/// `i`-th registered descriptor; a descriptor that has been closed since
/// registration reports `POLLNVAL`.  Returns the number of ready entries, 0
/// on timeout, or a negative errno.  The kernel snapshots the descriptor
/// numbers at registration time, so this call copies only the output array.
pub fn pollset_wait(handle: usize, revents: &mut [u16], timeout_ms: i64) -> isize {
    unsafe {
        syscall4(
            SYS_POLLSET_WAIT,
            handle,
            revents.as_mut_ptr() as usize,
            revents.len(),
            timeout_ms as usize,
        )
    }
}

/// Release a registered set.  Returns 0 or `EINVAL` for an unknown handle.
pub fn pollset_free(handle: usize) -> isize {
    unsafe { syscall1(SYS_POLLSET_FREE, handle) }
}

// ---------------------------------------------------------------------------
// Native credentials, authorities, sessions and audit (ABI numbers 98-101)
// ---------------------------------------------------------------------------

pub const CRED_GET: usize = 0;
pub const CRED_SET: usize = 1;
pub const CRED_DERIVE: usize = 2;
pub const CRED_REVOKE: usize = 3;
pub const CRED_LIST: usize = 4;

pub const SESSION_JOIN: usize = 0;
pub const SESSION_LEAVE: usize = 1;
pub const SESSION_GET: usize = 2;

pub const AUDIT_APPEND: usize = 0;
pub const AUDIT_READ: usize = 1;

pub const NATIVE_CRED_VERSION: u32 = 1;
pub const NATIVE_CRED_SIZE: u32 = 160;
pub const NATIVE_AUTHORITY_VERSION: u32 = 1;
pub const NATIVE_AUTHORITY_SIZE: u32 = 64;
pub const NATIVE_SESSION_VERSION: u32 = 1;
pub const NATIVE_SESSION_SIZE: u32 = 128;
pub const NATIVE_AUDIT_VERSION: u32 = 1;
pub const NATIVE_AUDIT_SIZE: u32 = 64;

pub const CRED_SET_UID: u32 = 1 << 0;
pub const CRED_SET_GID: u32 = 1 << 1;
pub const CRED_SET_GROUPS: u32 = 1 << 2;
pub const CRED_SET_UMASK: u32 = 1 << 3;
/// Create a new login Principal for the requested ids (privileged only).
pub const CRED_SET_PRINCIPAL: u32 = 1 << 4;
pub const PRINCIPAL_NEW: u32 = 0xffff_ffff;
pub const CRED_REVOKE_ALL: u32 = 1;

pub const AUTH_SCOPE_ANY: u32 = 0;
pub const AUTH_SCOPE_INODE: u32 = 1;
pub const AUTH_SCOPE_PATH: u32 = 2;
pub const AUTH_SCOPE_NAMESPACE: u32 = 3;
pub const AUTH_SCOPE_SESSION: u32 = 4;
pub const AUTH_SCOPE_PROCESS: u32 = 5;

pub const AUTH_RIGHT_VFS_READ: u32 = 1 << 0;
pub const AUTH_RIGHT_VFS_WRITE: u32 = 1 << 1;
pub const AUTH_RIGHT_VFS_EXEC: u32 = 1 << 2;
pub const AUTH_RIGHT_BYPASS_DAC: u32 = 1 << 3;
pub const AUTH_RIGHT_CHOWN: u32 = 1 << 4;
pub const AUTH_RIGHT_SETUID: u32 = 1 << 5;
pub const AUTH_RIGHT_SETGID: u32 = 1 << 6;
pub const AUTH_RIGHT_MOUNT: u32 = 1 << 7;
pub const AUTH_RIGHT_NET_BIND: u32 = 1 << 8;
pub const AUTH_RIGHT_AUDIT_READ: u32 = 1 << 9;
pub const AUTH_RIGHT_AUDIT_WRITE: u32 = 1 << 10;
pub const AUTH_RIGHT_SESSION_ADMIN: u32 = 1 << 11;
pub const AUTH_RIGHT_PROCESS_SPAWN: u32 = 1 << 12;
pub const AUTH_RIGHT_PROC_SIGNAL: u32 = 1 << 13;
pub const AUTH_RIGHT_SYS_ADMIN: u32 = 1 << 14;

pub const SESSION_ACTIVE: u32 = 1;
pub const SESSION_LOCKED: u32 = 2;
pub const SESSION_FLAG_INTERACTIVE: u32 = 1 << 0;
pub const SESSION_FLAG_REMOTE: u32 = 1 << 1;

/// First userland audit-event kind.  Kernels reserve kinds below this value.
pub const AUDIT_KIND_USER_BASE: u32 = 0x1000;
pub const AUDIT_KIND_CRED_ATTACH: u32 = 1;
pub const AUDIT_KIND_CRED_SET: u32 = 2;
pub const AUDIT_KIND_CRED_DERIVE: u32 = 3;
pub const AUDIT_KIND_CRED_REVOKE: u32 = 4;
pub const AUDIT_KIND_SESSION_CREATE: u32 = 5;
pub const AUDIT_KIND_SESSION_JOIN: u32 = 6;
pub const AUDIT_KIND_SESSION_LEAVE: u32 = 7;

/// Fixed-size 160-byte credential view (ABI v1).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct NativeCredV1 {
    pub version: u32,
    pub size: u32,
    pub uid: u32,
    pub euid: u32,
    pub suid: u32,
    pub fsuid: u32,
    pub gid: u32,
    pub egid: u32,
    pub sgid: u32,
    pub fsgid: u32,
    pub umask: u32,
    pub ngroups: u32,
    pub flags: u32,
    pub groups: [u32; 16],
    pub audit_id: u64,
    pub principal_id: u32,
    pub authority: [u32; 4],
    pub revoke_epoch: u32,
    pub reserved: u32,
}

impl NativeCredV1 {
    pub const fn zeroed() -> Self {
        NativeCredV1 {
            version: 0,
            size: 0,
            uid: 0,
            euid: 0,
            suid: 0,
            fsuid: 0,
            gid: 0,
            egid: 0,
            sgid: 0,
            fsgid: 0,
            umask: 0,
            ngroups: 0,
            flags: 0,
            groups: [0; 16],
            audit_id: 0,
            principal_id: 0,
            authority: [0; 4],
            revoke_epoch: 0,
            reserved: 0,
        }
    }
}

/// Fixed-size 64-byte authority view (ABI v1).  `handle` is the bounded
/// generation-checked handle; `reserved` must be zero.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct NativeAuthorityV1 {
    pub version: u32,
    pub size: u32,
    pub rights_lo: u32,
    pub rights_hi: u32,
    pub scope_kind: u32,
    pub scope_id: u32,
    pub issuer: u32,
    pub flags: u32,
    pub expiry_ns: u64,
    pub epoch: u64,
    pub parent: u64,
    pub handle: u32,
    pub reserved: u32,
}

impl NativeAuthorityV1 {
    pub const fn zeroed() -> Self {
        NativeAuthorityV1 {
            version: 0,
            size: 0,
            rights_lo: 0,
            rights_hi: 0,
            scope_kind: 0,
            scope_id: 0,
            issuer: 0,
            flags: 0,
            expiry_ns: 0,
            epoch: 0,
            parent: 0,
            handle: 0,
            reserved: 0,
        }
    }
}

/// Fixed-size 128-byte session view (ABI v1).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct NativeSessionV1 {
    pub version: u32,
    pub size: u32,
    pub id: u32,
    pub generation: u32,
    pub principal_id: u32,
    pub principal_gen: u32,
    pub uid: u32,
    pub gid: u32,
    pub state: u32,
    pub seat: u32,
    pub flags: u32,
    pub leader_pid: u32,
    pub audit_id: u64,
    pub created_ns: u64,
    pub ttl_ns: u64,
    pub lock_epoch: u64,
    pub reserved: [u64; 6],
}

impl NativeSessionV1 {
    pub const fn zeroed() -> Self {
        NativeSessionV1 {
            version: 0,
            size: 0,
            id: 0,
            generation: 0,
            principal_id: 0,
            principal_gen: 0,
            uid: 0,
            gid: 0,
            state: 0,
            seat: 0,
            flags: 0,
            leader_pid: 0,
            audit_id: 0,
            created_ns: 0,
            ttl_ns: 0,
            lock_epoch: 0,
            reserved: [0; 6],
        }
    }
}

/// Fixed-size 64-byte audit event (ABI v1).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct NativeAuditEventV1 {
    pub version: u32,
    pub size: u32,
    pub kind: u32,
    pub flags: u32,
    pub seq: u64,
    pub timestamp_ns: u64,
    pub audit_id: u64,
    pub pid: u32,
    pub uid: u32,
    pub arg0: u32,
    pub arg1: u32,
    pub arg2: u32,
    pub arg3: u32,
}

impl NativeAuditEventV1 {
    pub const fn zeroed() -> Self {
        NativeAuditEventV1 {
            version: 0,
            size: 0,
            kind: 0,
            flags: 0,
            seq: 0,
            timestamp_ns: 0,
            audit_id: 0,
            pid: 0,
            uid: 0,
            arg0: 0,
            arg1: 0,
            arg2: 0,
            arg3: 0,
        }
    }
}

const _: () = assert!(core::mem::size_of::<NativeCredV1>() == NATIVE_CRED_SIZE as usize);
const _: () = assert!(
    core::mem::size_of::<NativeAuthorityV1>() == NATIVE_AUTHORITY_SIZE as usize
);
const _: () = assert!(
    core::mem::size_of::<NativeSessionV1>() == NATIVE_SESSION_SIZE as usize
);
const _: () = assert!(
    core::mem::size_of::<NativeAuditEventV1>() == NATIVE_AUDIT_SIZE as usize
);

/// Read the caller's native credential view.
pub fn cred_get(out: &mut NativeCredV1) -> isize {
    out.version = NATIVE_CRED_VERSION;
    out.size = NATIVE_CRED_SIZE;
    unsafe { syscall2(SYS_CRED, CRED_GET, out as *mut NativeCredV1 as usize) }
}

/// Apply a `SET` selection (`CRED_SET_*` flags).  `authority` may be a
/// `SETUID` authority handle when the caller is not POSIX root.
pub fn cred_set(req: &NativeCredV1, authority: u32) -> isize {
    let mut v = *req;
    v.version = NATIVE_CRED_VERSION;
    v.size = NATIVE_CRED_SIZE;
    unsafe {
        syscall5(
            SYS_CRED,
            CRED_SET,
            &v as *const NativeCredV1 as usize,
            0,
            0,
            authority as usize,
        )
    }
}

/// Derive an attenuated authority from `parent` (0 = root bootstrap).  Returns
/// the child handle (a positive integer) or a negative errno.
pub fn cred_derive(req: &mut NativeAuthorityV1, parent: u32) -> isize {
    req.version = NATIVE_AUTHORITY_VERSION;
    req.size = NATIVE_AUTHORITY_SIZE;
    req.parent = parent as u64;
    unsafe { syscall2(SYS_CRED, CRED_DERIVE, req as *mut NativeAuthorityV1 as usize) }
}

/// Revoke one owned authority (`all == false`) or every authority owned by
/// the process (`all == true`).  M1a revocation advances the process epoch,
/// so all outstanding handles become stale.
pub fn cred_revoke(handle: u32, all: bool) -> isize {
    let flags = if all { CRED_REVOKE_ALL } else { 0 };
    unsafe {
        syscall4(
            SYS_CRED,
            CRED_REVOKE,
            0,
            flags as usize,
            handle as usize,
        )
    }
}

/// List live authorities owned by the caller into `out`; returns the number
/// written (bounded by the slice length).
pub fn cred_list(out: &mut [NativeAuthorityV1]) -> isize {
    unsafe {
        syscall3(
            SYS_CRED,
            CRED_LIST,
            out.as_mut_ptr() as usize,
            out.len(),
        )
    }
}

/// Create a session (`req.id == 0`) or join an existing one.  Requires POSIX
/// root or a `SESSION_ADMIN` authority in M1a.
pub fn session_join(req: &mut NativeSessionV1, authority: u32) -> isize {
    req.version = NATIVE_SESSION_VERSION;
    req.size = NATIVE_SESSION_SIZE;
    unsafe {
        syscall5(
            SYS_SESSION,
            SESSION_JOIN,
            req as *mut NativeSessionV1 as usize,
            0,
            0,
            authority as usize,
        )
    }
}

/// Leave the caller's current session.
pub fn session_leave() -> isize {
    unsafe { syscall1(SYS_SESSION, SESSION_LEAVE) }
}

/// Copy the caller's current session into `out`.
pub fn session_get(out: &mut NativeSessionV1) -> isize {
    out.version = NATIVE_SESSION_VERSION;
    out.size = NATIVE_SESSION_SIZE;
    unsafe { syscall2(SYS_SESSION, SESSION_GET, out as *mut NativeSessionV1 as usize) }
}

/// Append a user audit event (kind >= `AUDIT_KIND_USER_BASE`).  The kernel
/// stamps sequence, timestamp, pid, uid and `audit_id`.  Requires POSIX root
/// or an `AUDIT_WRITE` authority.
pub fn audit_append(ev: &mut NativeAuditEventV1, authority: u32) -> isize {
    ev.version = NATIVE_AUDIT_VERSION;
    ev.size = NATIVE_AUDIT_SIZE;
    unsafe {
        syscall5(
            SYS_AUDIT,
            AUDIT_APPEND,
            ev as *mut NativeAuditEventV1 as usize,
            0,
            0,
            authority as usize,
        )
    }
}

/// Read buffered audit events with `seq >= start_seq` (0 = oldest).  Requires
/// POSIX root or an `AUDIT_READ` authority.
pub fn audit_read(
    out: &mut [NativeAuditEventV1],
    start_seq: u64,
    authority: u32,
) -> isize {
    unsafe {
        syscall5(
            SYS_AUDIT,
            AUDIT_READ,
            out.as_mut_ptr() as usize,
            out.len(),
            start_seq as usize,
            authority as usize,
        )
    }
}

/// Fixed-size 64-byte native AF_UNIX peer identity (`SYS_PEERCRED`).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct NativePeerCredV1 {
    pub version: u32,
    pub size: u32,
    pub pid: u32,
    pub uid: u32,
    pub gid: u32,
    pub flags: u32,
    pub audit_id: u64,
    pub principal_id: u32,
    pub reserved: u32,
    pub reserved2: [u64; 3],
}

impl NativePeerCredV1 {
    pub const fn zeroed() -> Self {
        NativePeerCredV1 {
            version: 0,
            size: 0,
            pid: 0,
            uid: 0,
            gid: 0,
            flags: 0,
            audit_id: 0,
            principal_id: 0,
            reserved: 0,
            reserved2: [0; 3],
        }
    }
}

pub const NATIVE_PEERCRED_VERSION: u32 = 1;
pub const NATIVE_PEERCRED_SIZE: u32 = 64;
pub const PEER_FLAG_PRINCIPAL: u32 = 1;

/// Query the native AF_UNIX peer's pid/uid/gid and, when that peer attached a
/// ProcessCred, its audit id and principal handle (`PEER_FLAG_PRINCIPAL`).
/// `EBADF` and `EINVAL` describe a bad or non-socket descriptor; `ENOSYS` is
/// reserved for a socket whose endpoint has no peer identity at all.
pub fn peercred(fd: i32, out: &mut NativePeerCredV1) -> isize {
    out.version = NATIVE_PEERCRED_VERSION;
    out.size = NATIVE_PEERCRED_SIZE;
    unsafe {
        syscall3(
            SYS_PEERCRED,
            fd as usize,
            out as *mut NativePeerCredV1 as usize,
            NATIVE_PEERCRED_SIZE as usize,
        )
    }
}
