// native-fast-bench: native-ABI entry-point microbenchmark for the A13/A17
// fast-path work.  It is built by tests/perf/run_fast.py with the same flags
// as user/build.sh and injected into a copy of build/ferrumfs.img, so it can
// compare three entries in one binary:
//
//   * the versioned v2 wrapper (`syscall`, used by the rebuilt userland),
//   * the raw v2 `syscall` entry for the same syscall number,
//   * the legacy v1 `int 0x80` entry (`syscall*_int80`).
//
// Output uses the same `NATIVE <name> n= total= cpo100=` format as
// user/programs/abibench.rs so the parser in run_bench.py/run_fast.py works.
#![no_std]
#![no_main]

include!("../../user/userlib.rs");

const PID_N: u64 = 100_000;
const YIELD_N: u64 = 10_000;

#[inline(always)]
fn rdtsc() -> u64 {
    let lo: u32;
    let hi: u32;
    unsafe {
        core::arch::asm!("rdtsc", out("eax") lo, out("edx") hi,
                         options(nostack, preserves_flags));
    }
    ((hi as u64) << 32) | lo as u64
}

#[inline(always)]
fn black<T>(v: T) -> T {
    core::hint::black_box(v)
}

fn report(name: &str, n: u64, total: u64) {
    let cpo100 = if n == 0 { 0 } else { total.saturating_mul(100) / n };
    println!(
        "NATIVE {} n={} total={} cpo100={}",
        name,
        Dec(n as i64),
        Dec(total as i64),
        Dec(cpo100 as i64)
    );
}

fn bench_pid() {
    let n = PID_N;

    let t0 = rdtsc();
    let mut acc = 0i64;
    for _ in 0..n {
        acc = acc.wrapping_add(getpid() as i64);
    }
    let t1 = rdtsc();
    black(acc);
    report("getpid", n, t1.wrapping_sub(t0));

    let t0 = rdtsc();
    let mut acc = 0i64;
    for _ in 0..n {
        acc = acc.wrapping_add(unsafe { syscall0(SYS_GETPID) } as i64);
    }
    let t1 = rdtsc();
    black(acc);
    report("getpid_syscall", n, t1.wrapping_sub(t0));

    let t0 = rdtsc();
    let mut acc = 0i64;
    for _ in 0..n {
        acc = acc.wrapping_add(unsafe { syscall0_int80(SYS_GETPID) } as i64);
    }
    let t1 = rdtsc();
    black(acc);
    report("getpid_int80", n, t1.wrapping_sub(t0));

    let t0 = rdtsc();
    let mut acc = 0i64;
    for _ in 0..n {
        acc = acc.wrapping_add(getppid() as i64);
    }
    let t1 = rdtsc();
    black(acc);
    report("getppid", n, t1.wrapping_sub(t0));

    let t0 = rdtsc();
    let mut acc = 0i64;
    for _ in 0..n {
        acc = acc.wrapping_add(unsafe { syscall0(SYS_GETPPID) } as i64);
    }
    let t1 = rdtsc();
    black(acc);
    report("getppid_syscall", n, t1.wrapping_sub(t0));

    let t0 = rdtsc();
    let mut acc = 0i64;
    for _ in 0..n {
        acc = acc.wrapping_add(unsafe { syscall0_int80(SYS_GETPPID) } as i64);
    }
    let t1 = rdtsc();
    black(acc);
    report("getppid_int80", n, t1.wrapping_sub(t0));
}

fn bench_time() {
    let n = PID_N;

    let t0 = rdtsc();
    let mut acc = 0u64;
    for _ in 0..n {
        acc = acc.wrapping_add(uptime());
    }
    let t1 = rdtsc();
    black(acc);
    report("uptime", n, t1.wrapping_sub(t0));

    let t0 = rdtsc();
    let mut acc = 0u64;
    for _ in 0..n {
        acc = acc.wrapping_add(unsafe { syscall0(SYS_UPTIME) } as u64);
    }
    let t1 = rdtsc();
    black(acc);
    report("uptime_syscall", n, t1.wrapping_sub(t0));

    let t0 = rdtsc();
    let mut acc = 0u64;
    for _ in 0..n {
        acc = acc.wrapping_add(unsafe { syscall0_int80(SYS_UPTIME) } as u64);
    }
    let t1 = rdtsc();
    black(acc);
    report("uptime_int80", n, t1.wrapping_sub(t0));

    let t0 = rdtsc();
    let mut acc = 0u64;
    for _ in 0..n {
        acc = acc.wrapping_add(ticks());
    }
    let t1 = rdtsc();
    black(acc);
    report("ticks", n, t1.wrapping_sub(t0));

    let t0 = rdtsc();
    let mut acc = 0u64;
    for _ in 0..n {
        acc = acc.wrapping_add(unsafe { syscall0(SYS_TICKS) } as u64);
    }
    let t1 = rdtsc();
    black(acc);
    report("ticks_syscall", n, t1.wrapping_sub(t0));

    let t0 = rdtsc();
    let mut acc = 0u64;
    for _ in 0..n {
        acc = acc.wrapping_add(unsafe { syscall0_int80(SYS_TICKS) } as u64);
    }
    let t1 = rdtsc();
    black(acc);
    report("ticks_int80", n, t1.wrapping_sub(t0));
}

fn bench_yield() {
    let n = YIELD_N;

    let t0 = rdtsc();
    let mut acc = 0i64;
    for _ in 0..n {
        acc = acc.wrapping_add(unsafe { syscall0(SYS_YIELD) } as i64);
    }
    let t1 = rdtsc();
    black(acc);
    report("yield_syscall", n, t1.wrapping_sub(t0));

    let t0 = rdtsc();
    let mut acc = 0i64;
    for _ in 0..n {
        acc = acc.wrapping_add(unsafe { syscall0_int80(SYS_YIELD) } as i64);
    }
    let t1 = rdtsc();
    black(acc);
    report("yield_int80", n, t1.wrapping_sub(t0));
}

fn bench_read() {
    // Same file and same 1-byte reads as abibench's read1_tmp, but with both
    // entries visible.  The native side seeds through SYS_WRITE_FILE; the
    // Linux side (fast_linux_bench.c) opens the same /tmp file read-only.
    const DAT: &[u8] = b"/tmp/fastbench.dat";
    const N: u64 = 4_000;
    let data = [0x5au8; 4096];
    let r = unsafe {
        syscall4(
            SYS_WRITE_FILE,
            DAT.as_ptr() as usize,
            DAT.len(),
            data.as_ptr() as usize,
            data.len(),
        )
    };
    if r < 0 {
        println!("NATIVE-FAST-BENCH seed_failed err={}", Dec(r as i64));
    }

    let fd = open(DAT, 0);
    if fd >= 0 {
        let mut buf = [0u8; 8];
        let mut acc = 0i64;
        let t0 = rdtsc();
        for _ in 0..N {
            acc = acc.wrapping_add(unsafe {
                syscall3(SYS_READ, fd as usize, buf.as_mut_ptr() as usize, 1)
            } as i64);
        }
        let t1 = rdtsc();
        black(&mut buf);
        black(acc);
        report("read1_syscall", N, t1.wrapping_sub(t0));
        let _ = close(fd as usize);
    } else {
        println!("NATIVE-FAST-BENCH open_failed err={}", Dec(fd as i64));
    }

    let fd = open(DAT, 0);
    if fd >= 0 {
        let mut buf = [0u8; 8];
        let mut acc = 0i64;
        let t0 = rdtsc();
        for _ in 0..N {
            acc = acc.wrapping_add(unsafe {
                syscall3_int80(SYS_READ, fd as usize, buf.as_mut_ptr() as usize, 1)
            } as i64);
        }
        let t1 = rdtsc();
        black(&mut buf);
        black(acc);
        report("read1_int80", N, t1.wrapping_sub(t0));
        let _ = close(fd as usize);
    }
}

#[no_mangle]
pub extern "C" fn user_main(_argc: usize, _argv: *const *const u8) -> i32 {
    println!("NATIVE-FAST-BENCH start");
    // Host-speed control (see tests/perf/legacy_int80_bench.rs).
    let t0 = rdtsc();
    let mut x = 1u64;
    for _ in 0..1_000_000u64 {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
    }
    let t1 = rdtsc();
    black(x);
    report("spin_control", 1_000_000, t1.wrapping_sub(t0));
    bench_pid();
    bench_time();
    bench_read();
    bench_yield();
    println!("NATIVE-FAST-BENCH done");
    0
}
