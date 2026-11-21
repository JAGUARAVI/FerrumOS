// legacy_int80_bench: self-contained ABI-v1 (`int 0x80`) microbenchmark.
//
// It deliberately does NOT include user/userlib.rs: every byte it prints and
// every call it makes goes through `int 0x80`, so the same binary boots on
// both the pre-A17 kernel (generic interrupt path) and the A17 kernel (lean
// isr128 path).  That makes it the before/after probe for the dedicated trap
// entry.
//
// Built by tests/perf/run_fast.py and injected as /disk/bin/legacy-int80-bench.
#![no_std]
#![no_main]

use core::arch::{asm, naked_asm};

const SYS_EXIT: usize = 0;
const SYS_WRITE: usize = 1;
const SYS_GETPID: usize = 3;
const SYS_YIELD: usize = 4;
const SYS_UPTIME: usize = 6;
const SYS_TICKS: usize = 10;
const SYS_GETPPID: usize = 11;

#[inline(always)]
unsafe fn sys0(nr: usize) -> isize {
    let ret: usize;
    asm!("int 0x80", inlateout("rax") nr => ret, options(nostack));
    ret as isize
}

#[inline(always)]
unsafe fn sys3(nr: usize, a: usize, b: usize, c: usize) -> isize {
    let ret: usize;
    asm!(
        "int 0x80",
        inlateout("rax") nr => ret,
        in("rdi") a,
        in("rsi") b,
        in("rdx") c,
        options(nostack)
    );
    ret as isize
}

#[inline(always)]
fn rdtsc() -> u64 {
    let lo: u32;
    let hi: u32;
    unsafe {
        asm!("rdtsc", out("eax") lo, out("edx") hi,
             options(nostack, preserves_flags));
    }
    ((hi as u64) << 32) | lo as u64
}

fn put(s: &[u8]) {
    unsafe {
        sys3(SYS_WRITE, 1, s.as_ptr() as usize, s.len());
    }
}

fn put_u64(mut v: u64) {
    let mut buf = [0u8; 20];
    let mut i = buf.len();
    loop {
        i -= 1;
        buf[i] = b'0' + (v % 10) as u8;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    put(&buf[i..]);
}

fn report(name: &[u8], n: u64, total: u64) {
    let cpo100 = if n == 0 { 0 } else { total.saturating_mul(100) / n };
    put(b"NATIVE ");
    put(name);
    put(b" n=");
    put_u64(n);
    put(b" total=");
    put_u64(total);
    put(b" cpo100=");
    put_u64(cpo100);
    put(b"\n");
}

#[no_mangle]
pub extern "C" fn user_main(_argc: usize, _argv: *const *const u8) -> i32 {
    const N: u64 = 100_000;
    const YN: u64 = 10_000;
    const SPIN: u64 = 1_000_000;

    put(b"LEGACY-INT80-BENCH start\n");

    // Host-speed control: no syscalls, identical instruction stream in every
    // benchmark build.  Use it to normalize boots taken at different times.
    let t0 = rdtsc();
    let mut x = 1u64;
    for _ in 0..SPIN {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
    }
    let t1 = rdtsc();
    core::hint::black_box(x);
    report(b"spin_control", SPIN, t1.wrapping_sub(t0));

    let t0 = rdtsc();
    let mut acc = 0i64;
    for _ in 0..N {
        acc = acc.wrapping_add(unsafe { sys0(SYS_GETPID) } as i64);
    }
    let t1 = rdtsc();
    core::hint::black_box(acc);
    report(b"getpid_int80only", N, t1.wrapping_sub(t0));

    let t0 = rdtsc();
    let mut acc = 0i64;
    for _ in 0..N {
        acc = acc.wrapping_add(unsafe { sys0(SYS_GETPPID) } as i64);
    }
    let t1 = rdtsc();
    core::hint::black_box(acc);
    report(b"getppid_int80only", N, t1.wrapping_sub(t0));

    let t0 = rdtsc();
    let mut acc = 0u64;
    for _ in 0..N {
        acc = acc.wrapping_add(unsafe { sys0(SYS_UPTIME) } as u64);
    }
    let t1 = rdtsc();
    core::hint::black_box(acc);
    report(b"uptime_int80only", N, t1.wrapping_sub(t0));

    let t0 = rdtsc();
    let mut acc = 0u64;
    for _ in 0..N {
        acc = acc.wrapping_add(unsafe { sys0(SYS_TICKS) } as u64);
    }
    let t1 = rdtsc();
    core::hint::black_box(acc);
    report(b"ticks_int80only", N, t1.wrapping_sub(t0));

    let t0 = rdtsc();
    let mut acc = 0i64;
    for _ in 0..YN {
        acc = acc.wrapping_add(unsafe { sys0(SYS_YIELD) } as i64);
    }
    let t1 = rdtsc();
    core::hint::black_box(acc);
    report(b"yield_int80only", YN, t1.wrapping_sub(t0));

    put(b"LEGACY-INT80-BENCH done\n");
    0
}

#[unsafe(naked)]
#[no_mangle]
#[link_section = ".text.start"]
pub extern "C" fn _start() -> ! {
    naked_asm!(
        "xor ebp, ebp",
        "and rsp, -16",
        "call {enter}",
        "mov edi, eax",
        "mov eax, 0",
        "int 0x80",
        "ud2",
        enter = sym user_main,
    )
}

#[no_mangle]
pub unsafe extern "C" fn memcpy(dst: *mut u8, src: *const u8, n: usize) -> *mut u8 {
    let mut i = 0usize;
    while i < n {
        core::ptr::write_volatile(dst.add(i), core::ptr::read_volatile(src.add(i)));
        i += 1;
    }
    dst
}

#[no_mangle]
pub unsafe extern "C" fn memset(dst: *mut u8, c: i32, n: usize) -> *mut u8 {
    let mut i = 0usize;
    while i < n {
        core::ptr::write_volatile(dst.add(i), c as u8);
        i += 1;
    }
    dst
}

#[panic_handler]
fn panic_handler(_info: &core::panic::PanicInfo) -> ! {
    put(b"legacy-int80-bench panic\n");
    unsafe {
        sys0(SYS_EXIT);
    }
    loop {
        core::hint::spin_loop();
    }
}

// `core` in the host sysroot is built with unwinding support; both symbols
// are unreachable here but must resolve at link time.
#[no_mangle]
pub extern "C" fn rust_eh_personality() {}

#[no_mangle]
pub extern "C" fn _Unwind_Resume() -> ! {
    loop {
        core::hint::spin_loop();
    }
}
