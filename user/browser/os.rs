//! Browser-local native syscall layer.
//!
//! `/bin/browser` is a static native-ABI ELF.  It must not include the full
//! `user/userlib.rs` when it links the vendored Boa engine: that engine's
//! no_std `std` shim owns the `#[panic_handler]` and global allocator, while
//! a second panic handler in the same crate is a duplicate lang item.  This
//! module is the exact native surface the browser needs (plus the Wayland
//! client's descriptor/shm calls), and every entry is the FerrumOS native
//! syscall table through `int 0x80`.  There is no Linux `syscall`, no libc
//! and no dynamic linker.

#![allow(dead_code)]

use core::arch::{asm, naked_asm};
use core::fmt;

pub const SYS_EXIT: usize = 0;
pub const SYS_WRITE: usize = 1;
pub const SYS_READ: usize = 2;
pub const SYS_GETPID: usize = 3;
pub const SYS_SLEEP: usize = 5;
pub const SYS_UPTIME: usize = 6;
pub const SYS_BRK: usize = 7;
pub const SYS_OPEN: usize = 8;
pub const SYS_CLOSE: usize = 9;
pub const SYS_TIME: usize = 18;
pub const SYS_FB_INFO: usize = 20;
pub const SYS_FB_MAP: usize = 21;
pub const SYS_INPUT: usize = 22;
pub const SYS_MMAP: usize = 23;
pub const SYS_MUNMAP: usize = 24;
pub const SYS_RANDOM: usize = 26;
pub const SYS_GUI: usize = 27;
pub const SYS_SOCKET: usize = 33;
pub const SYS_CONNECT: usize = 34;
pub const SYS_SEND: usize = 35;
pub const SYS_RECV: usize = 36;
pub const SYS_RESOLVE: usize = 37;
pub const SYS_LSEEK: usize = 45;
pub const SYS_FTRUNCATE: usize = 47;
pub const SYS_IOCTL: usize = 58;
pub const SYS_SENDMSG: usize = 72;
pub const SYS_RECVMSG: usize = 73;
pub const SYS_MEMFD_CREATE: usize = 74;
pub const SYS_MMAP_FD: usize = 75;
pub const SYS_POLL: usize = 76;
pub const SYS_CLIPBOARD_SET: usize = 43;
pub const SYS_CLIPBOARD_GET: usize = 44;

pub const EINVAL: isize = -1;
pub const EFAULT: isize = -5;
pub const EAGAIN: isize = -6;
pub const EINTR: isize = -7;

pub const O_RDONLY: usize = 0;
pub const AF_INET: u16 = 2;
pub const SOCK_STREAM: usize = 1;
pub const AF_UNIX: u16 = 1;
pub const SOCK_CLOEXEC: usize = 0o2000000;

pub const MFD_CLOEXEC: u32 = 0x0001;
pub const PROT_READ: u32 = 0x1;
pub const PROT_WRITE: u32 = 0x2;
pub const MAP_SHARED: u32 = 0x01;
pub const MAP_PRIVATE: u32 = 0x02;

pub const POLLIN: i16 = 0x001;
pub const POLLERR: i16 = 0x008;
pub const POLLHUP: i16 = 0x010;
pub const POLLNVAL: i16 = 0x020;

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

#[inline]
pub unsafe fn syscall5(n: usize, a: usize, b: usize, c: usize, d: usize, e: usize) -> isize {
    let r: isize;
    unsafe {
        asm!("int 0x80", inlateout("rax") n as isize => r, in("rdi") a, in("rsi") b, in("rdx") c,
             in("r10") d, in("r8") e, lateout("rcx") _, lateout("r11") _, options(nostack));
    }
    r
}

pub fn write(fd: usize, buf: &[u8]) -> isize {
    let r = unsafe { syscall3(SYS_WRITE, fd, buf.as_ptr() as usize, buf.len()) };
    if r > 0 && fd <= 2 {
        notify_write();
    }
    r
}

/// A console write paints the kernel text console onto the framebuffer.  A
/// full-screen GUI program that also writes diagnostics therefore erases the
/// pixels it just blitted.  The browser installs a hook here so the frame loop
/// knows to re-present its backbuffer; without this the page stays buried under
/// the log text until some unrelated event happens to damage the whole screen.
static mut WRITE_HOOK: Option<fn()> = None;

pub fn set_write_hook(f: fn()) {
    unsafe { WRITE_HOOK = Some(f) }
}

#[inline]
fn notify_write() {
    unsafe {
        if let Some(f) = WRITE_HOOK {
            f();
        }
    }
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
    unsafe { syscall3(SYS_OPEN, path.as_ptr() as usize, path.len(), flags) }
}

pub fn close(fd: usize) -> isize {
    unsafe { syscall1(SYS_CLOSE, fd) }
}

pub fn lseek(fd: usize, offset: i64, whence: usize) -> isize {
    unsafe { syscall3(SYS_LSEEK, fd, offset as usize, whence) }
}

pub fn ftruncate(fd: usize, len: u64) -> isize {
    unsafe { syscall2(SYS_FTRUNCATE, fd, len as usize) }
}

pub fn brk(new_break: usize) -> isize {
    unsafe { syscall1(SYS_BRK, new_break) }
}

pub fn sleep(ms: u64) -> isize {
    unsafe { syscall1(SYS_SLEEP, ms as usize) }
}

pub fn uptime() -> u64 {
    unsafe { syscall0(SYS_UPTIME) as u64 }
}

pub fn time(buf: &mut [u8]) -> isize {
    unsafe { syscall2(SYS_TIME, buf.as_mut_ptr() as usize, buf.len()) }
}

pub fn random(buf: &mut [u8]) -> isize {
    unsafe { syscall2(SYS_RANDOM, buf.as_mut_ptr() as usize, buf.len()) }
}

pub fn gui(enable: bool) -> isize {
    unsafe { syscall1(SYS_GUI, enable as usize) }
}

pub fn ioctl(fd: usize, cmd: usize, arg: usize) -> isize {
    unsafe { syscall3(SYS_IOCTL, fd, cmd, arg) }
}

/// Bounded native system text clipboard (kernel SYS_CLIPBOARD_SET 43).
pub fn clipboard_set(data: &[u8]) -> isize {
    unsafe { syscall2(SYS_CLIPBOARD_SET, data.as_ptr() as usize, data.len()) }
}

/// Read up to `out.len()` bytes from the native system clipboard.
pub fn clipboard_get(out: &mut [u8]) -> isize {
    unsafe { syscall2(SYS_CLIPBOARD_GET, out.as_mut_ptr() as usize, out.len()) }
}

pub fn mmap(len: usize, prot: u32) -> isize {
    unsafe { syscall2(SYS_MMAP, len, prot as usize) }
}

pub fn munmap(addr: usize, len: usize) -> isize {
    unsafe { syscall2(SYS_MUNMAP, addr, len) }
}

pub fn socket(domain: u16, ty: usize, proto: usize) -> isize {
    unsafe { syscall3(SYS_SOCKET, domain as usize, ty, proto) }
}

pub fn connect_unix(fd: usize, addr: &[u8]) -> isize {
    unsafe { syscall3(SYS_CONNECT, fd, addr.as_ptr() as usize, addr.len()) }
}

pub fn memfd_create(name: &[u8], flags: u32) -> isize {
    unsafe { syscall3(SYS_MEMFD_CREATE, name.as_ptr() as usize, name.len(), flags as usize) }
}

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

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Iovec {
    pub base: usize,
    pub len: usize,
}

/// `struct msghdr` (56 bytes on x86_64), shared by `sendmsg`/`recvmsg`.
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

pub fn poll(fds: &mut [PollFd], timeout_ms: i64) -> isize {
    unsafe { syscall3(SYS_POLL, fds.as_mut_ptr() as usize, fds.len(), timeout_ms as usize) }
}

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

// ---------------------------------------------------------------------------
// Framebuffer / input ABI (used only by the standalone framebuffer path)
// ---------------------------------------------------------------------------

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
pub const EV_SCROLL: u8 = 4;
pub const KEY_UP: u8 = 0x80;
pub const KEY_DOWN: u8 = 0x81;
pub const KEY_LEFT: u8 = 0x82;
pub const KEY_RIGHT: u8 = 0x83;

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

// ---------------------------------------------------------------------------
// output and process entry
// ---------------------------------------------------------------------------

pub struct FdWriter {
    pub fd: usize,
}

impl fmt::Write for FdWriter {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        write_all(self.fd, s.as_bytes());
        Ok(())
    }
}

pub fn _print(args: fmt::Arguments<'_>) {
    let _ = fmt::Write::write_fmt(&mut FdWriter { fd: 1 }, args);
}

pub fn _eprint(args: fmt::Arguments<'_>) {
    let _ = fmt::Write::write_fmt(&mut FdWriter { fd: 2 }, args);
}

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

#[no_mangle]
pub extern "C" fn rust_eh_personality() {}

#[no_mangle]
pub extern "C" fn _Unwind_Resume() -> ! {
    loop {
        core::hint::spin_loop();
    }
}

#[cfg(not(ferrum_boa_host))]
#[panic_handler]
fn panic_handler(_info: &core::panic::PanicInfo) -> ! {
    crate::write_all(2, b"browser: panic\n");
    exit(101)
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
macro_rules! eprintln {
    ($($arg:tt)*) => {{
        $crate::_eprint(::core::format_args!("{}\n", ::core::format_args!($($arg)*)));
    }};
}

mod entry {
    extern "C" {
        pub fn user_main(argc: usize, argv: *const *const u8) -> i32;
    }
}

static mut ENVP: *const *const u8 = core::ptr::null();

pub fn envp_ptr() -> *const *const u8 {
    unsafe { core::ptr::read_volatile(core::ptr::addr_of!(ENVP)) }
}

pub fn env_lookup(name: &[u8]) -> Option<&'static [u8]> {
    unsafe {
        let mut p = envp_ptr();
        if p.is_null() {
            return None;
        }
        for _ in 0..64 {
            let s = core::ptr::read_volatile(p);
            if s.is_null() {
                return None;
            }
            let mut n = 0usize;
            while n < 4096 {
                let b = core::ptr::read_volatile(s.add(n));
                if b == 0 || b == b'=' {
                    break;
                }
                n += 1;
            }
            if n == name.len()
                && n < 4096
                && core::ptr::read_volatile(s.add(n)) == b'='
                && core::slice::from_raw_parts(s, n) == name
            {
                let v = s.add(n + 1);
                let mut len = 0usize;
                while len < 4096 && core::ptr::read_volatile(v.add(len)) != 0 {
                    len += 1;
                }
                return Some(core::slice::from_raw_parts(v, len));
            }
            p = p.add(1);
        }
        None
    }
}

pub unsafe fn argv_get<'a>(argc: usize, argv: *const *const u8, i: usize) -> Option<&'a [u8]> {
    if i >= argc || argv.is_null() {
        return None;
    }
    let p = unsafe { *argv.add(i) };
    if p.is_null() {
        return None;
    }
    let mut n = 0usize;
    while n < 4096 && unsafe { *p.add(n) } != 0 {
        n += 1;
    }
    Some(unsafe { core::slice::from_raw_parts(p, n) })
}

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
    exit(code)
}