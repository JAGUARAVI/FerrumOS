// abibench: matched native-ABI (int 0x80) workload timer for the ABI
// comparison against tests/perf/linux_abi_bench.c.
//
// Every timed region contains only the syscall loop; all console output is
// emitted after the corresponding loop.  rdtsc is available in ring 3 on
// FerrumOS (it is used by user/programs/bench.rs too).
//
// Two file locations are measured:
//   * /disk/...  persistent FerrumFS on the ATA disk.  One write costs tens
//                of milliseconds under QEMU TCG because every write_file
//                syncs the filesystem to the PIO disk, so these probes use
//                few iterations and are reported separately.
//   * /tmp/...   heap-backed VFS files.  These isolate the ABI/VFS/allocation
//                cost from ATA latency and carry the high iteration counts.
//
// Modes (argv[1]):
//   all    full iteration counts (default)
//   quick  one tenth of the full counts, for smoke tests
//   yield  only the two-runnable-task sched_yield probe
//   spin   run forever as a CPU-bound second task (no output)
#![no_std]
#![no_main]

include!("../userlib.rs");

const GETPID_N: u64 = 100_000;
const GETPPID_N: u64 = 100_000;
const OPEN_TMP_N: u64 = 2_000;
const WRITE_TMP_N: u64 = 10_000;
const READ_TMP_N: u64 = 4_000;
const OPEN_DISK_N: u64 = 2_000;
const WRITE_DISK_N: u64 = 100;
const READ_DISK_N: u64 = 1_000;
const MMAP4K_N: u64 = 2_000;
const YIELD_N: u64 = 10_000;
const YIELD2_N: u64 = 100;

const PAGE: usize = 4096;
// The native anonymous arena starts at 32 MiB - 4 KiB and ends at the
// PT_INTERP handoff page (64 MiB - 8 KiB), so the largest single mapping is
// just under 30 MiB.  The probe uses 16 MiB so the same workload fits both
// ABIs; the 32 MiB number in older datasets predates the arena shrink.
const MMAP_BIG: usize = 16 * 1024 * 1024;

const TMP_PATH: &[u8] = b"/disk/abibench.tmp";
const DAT_PATH: &[u8] = b"/disk/abibench.dat";
const TMP_FILE: &[u8] = b"/tmp/abibench.tmp";
const TMP_DATA: &[u8] = b"/tmp/abibench.dat";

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

fn arg_is(argc: usize, argv: *const *const u8, want: &[u8]) -> bool {
    match unsafe { argv_get(argc, argv, 1) } {
        Some(a) => a == want,
        None => false,
    }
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

/// Create/truncate a heap-backed /tmp file through SYS_WRITE_FILE.
fn seed_tmp(path: &[u8]) {
    let data = [0x5au8; PAGE];
    let r = unsafe {
        syscall4(
            SYS_WRITE_FILE,
            path.as_ptr() as usize,
            path.len(),
            data.as_ptr() as usize,
            data.len(),
        )
    };
    if r < 0 {
        println!("NATIVE seed_tmp_failed path_len={} err={}", Dec(path.len() as i64), Dec(r as i64));
    }
}

fn bench_getpid(scale: u64) {
    let n = GETPID_N / scale;
    let t0 = rdtsc();
    let mut acc = 0i64;
    for _ in 0..n {
        acc = acc.wrapping_add(getpid() as i64);
    }
    let t1 = rdtsc();
    black(acc);
    report("getpid", n, t1.wrapping_sub(t0));

    let n = GETPPID_N / scale;
    let t0 = rdtsc();
    let mut acc = 0i64;
    for _ in 0..n {
        acc = acc.wrapping_add(getppid() as i64);
    }
    let t1 = rdtsc();
    black(acc);
    report("getppid", n, t1.wrapping_sub(t0));
}

fn bench_open_close_disk(scale: u64) {
    let n = (OPEN_DISK_N / scale).max(2);
    let t0 = rdtsc();
    let mut acc = 0i64;
    for _ in 0..n {
        let fd = open(TMP_PATH, 0);
        if fd >= 0 {
            acc = acc.wrapping_add(fd as i64);
            acc = acc.wrapping_add(close(fd as usize) as i64);
        } else {
            acc = acc.wrapping_add(fd as i64);
        }
    }
    let t1 = rdtsc();
    black(acc);
    report("open_close_disk", n, t1.wrapping_sub(t0));
}

fn bench_open_close_tmp(scale: u64) {
    let n = OPEN_TMP_N / scale;
    let t0 = rdtsc();
    let mut acc = 0i64;
    for _ in 0..n {
        let fd = open(TMP_FILE, 0);
        if fd >= 0 {
            acc = acc.wrapping_add(fd as i64);
            acc = acc.wrapping_add(close(fd as usize) as i64);
        } else {
            acc = acc.wrapping_add(fd as i64);
        }
    }
    let t1 = rdtsc();
    black(acc);
    report("open_close_tmp", n, t1.wrapping_sub(t0));
}

fn bench_write_disk(scale: u64) {
    // The native ABI has no fd write for regular files (SYS_WRITE serves
    // console/pipe/socket fds only); SYS_WRITE_FILE is its path-based file
    // write.  This is therefore not a perfectly matched workload and the
    // docs call it out.
    for &(label, len) in &[("write1_disk", 1usize), ("write64_disk", 64usize)] {
        let n = (WRITE_DISK_N / scale).max(2);
        let mut buf = [0x5au8; 64];
        let t0 = rdtsc();
        let mut acc = 0i64;
        for _ in 0..n {
            acc = acc.wrapping_add(unsafe {
                syscall4(
                    SYS_WRITE_FILE,
                    TMP_PATH.as_ptr() as usize,
                    TMP_PATH.len(),
                    buf.as_mut_ptr() as usize,
                    len,
                ) as i64
            });
        }
        let t1 = rdtsc();
        black(&mut buf);
        black(acc);
        report(label, n, t1.wrapping_sub(t0));
    }
}

fn bench_write_tmp(scale: u64) {
    // Descriptor write on an already-open file, the same shape as the Linux
    // `write(2)` row.  The old probe used path-based SYS_WRITE_FILE (lookup +
    // create + write) and called the difference an ABI result.
    let fd = open(TMP_FILE, O_RDWR);
    if fd < 0 {
        println!("NATIVE write_bad_open err={}", Dec(fd as i64));
        return;
    }
    for &(label, len) in &[("write1_tmp", 1usize), ("write64_tmp", 64usize)] {
        let n = WRITE_TMP_N / scale;
        let buf = [0x5au8; 64];
        let t0 = rdtsc();
        let mut acc = 0i64;
        for _ in 0..n {
            acc = acc.wrapping_add(unsafe {
                syscall3(SYS_WRITE, fd as usize, buf.as_ptr() as usize, len) as i64
            });
        }
        let t1 = rdtsc();
        black(&buf);
        black(acc);
        report(label, n, t1.wrapping_sub(t0));
    }
    let _ = close(fd as usize);
}

fn bench_read(scale: u64) {
    // /disk: the required 64-byte read probe, ATA-bound, few iterations.
    let n = (READ_DISK_N / scale).max(2);
    let fd = open(DAT_PATH, 0);
    if fd < 0 {
        println!("NATIVE read_bad_open err={}", Dec(fd as i64));
    } else {
        let mut buf = [0u8; 64];
        let t0 = rdtsc();
        let mut acc = 0i64;
        for _ in 0..n {
            acc = acc.wrapping_add(unsafe {
                syscall3(SYS_READ, fd as usize, buf.as_mut_ptr() as usize, 64) as i64
            });
        }
        let t1 = rdtsc();
        black(&mut buf);
        black(acc);
        report("read64_disk", n, t1.wrapping_sub(t0));
        let _ = close(fd as usize);
    }

    // /tmp: 1-byte reads from a 4 KiB heap-backed file.  The file is seeded
    // with 4096 bytes, so 4000 reads reach EOF only after the loop.
    let fd = open(TMP_DATA, 0);
    if fd < 0 {
        println!("NATIVE read_tmp_bad_open err={}", Dec(fd as i64));
        return;
    }
    let n = READ_TMP_N / scale;
    let mut buf = [0u8; 8];
    let t0 = rdtsc();
    let mut acc = 0i64;
    for _ in 0..n {
        acc = acc.wrapping_add(unsafe {
            syscall3(SYS_READ, fd as usize, buf.as_mut_ptr() as usize, 1) as i64
        });
    }
    let t1 = rdtsc();
    black(&mut buf);
    black(acc);
    report("read1_tmp", n, t1.wrapping_sub(t0));
    let _ = close(fd as usize);
}

fn bench_mmap4k(scale: u64) {
    let n = MMAP4K_N / scale;
    let t0 = rdtsc();
    let mut acc = 0i64;
    for _ in 0..n {
        acc = acc.wrapping_add(unsafe { syscall2(SYS_MMAP, PAGE, 1) as i64 });
    }
    let t1 = rdtsc();
    black(acc);
    report("mmap4k", n, t1.wrapping_sub(t0));
}

/// Run in a fresh process: the 16 MiB request must fit the native mmap arena
/// from its base (the arena is the window below the vDSO/startup pages).
fn bench_mmap32() {
    let t0 = rdtsc();
    let addr = unsafe { syscall2(SYS_MMAP, MMAP_BIG, 1) };
    let t1 = rdtsc();
    if addr < 0 {
        println!("NATIVE mmap32_bad err={}", Dec(addr as i64));
        return;
    }
    report("mmap32", 1, t1.wrapping_sub(t0));

    let base = addr as usize as *mut u8;
    let pages = (MMAP_BIG / PAGE) as u64;
    let t0 = rdtsc();
    let mut i = 0usize;
    while i < MMAP_BIG {
        unsafe { core::ptr::write_volatile(base.add(i), (i >> 12) as u8) };
        i += PAGE;
    }
    let t1 = rdtsc();
    let sum = unsafe { core::ptr::read_volatile(base.add(MMAP_BIG - PAGE)) } as u64;
    black(sum);
    report("touch32", pages, t1.wrapping_sub(t0));
    let _ = unsafe { syscall2(SYS_MUNMAP, addr as usize, MMAP_BIG) };
}

fn bench_yield(label: &str, n: u64) {
    let t0 = rdtsc();
    let mut acc = 0i64;
    for _ in 0..n {
        acc = acc.wrapping_add(unsafe { syscall0(SYS_YIELD) } as i64);
    }
    let t1 = rdtsc();
    black(acc);
    report(label, n, t1.wrapping_sub(t0));
}

fn spin_forever() -> ! {
    let mut x: u64 = 1;
    loop {
        x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
        unsafe { core::arch::asm!("", inout("rax") x, options(nostack)) };
    }
}

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    let quick = arg_is(argc, argv, b"quick");
    let yield_only = arg_is(argc, argv, b"yield");
    let spin = arg_is(argc, argv, b"spin");
    let mmap32_only = arg_is(argc, argv, b"mmap32");
    if spin {
        spin_forever();
    }

    println!("NATIVE-BENCH start mode={}", if quick { "quick" } else if yield_only { "yield" } else if mmap32_only { "mmap32" } else { "all" });

    if yield_only {
        bench_yield("yield2", YIELD2_N);
        println!("NATIVE-BENCH done");
        return 0;
    }
    if mmap32_only {
        bench_mmap32();
        println!("NATIVE-BENCH done");
        return 0;
    }

    let scale = if quick { 10 } else { 1 };
    seed_tmp(TMP_FILE);
    seed_tmp(TMP_DATA);
    bench_getpid(scale);
    bench_open_close_tmp(scale);
    bench_open_close_disk(scale);
    bench_write_tmp(scale);
    bench_write_disk(scale);
    bench_read(scale);
    bench_mmap4k(scale);
    bench_yield("yield", YIELD_N / scale);
    println!("NATIVE-BENCH done");
    0
}
