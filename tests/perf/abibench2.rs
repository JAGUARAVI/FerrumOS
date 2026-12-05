// abibench2: native-ABI matched workloads for the native-performance lane.
//
// This is the native side of `linux_abi_bench2.c`: identical workload shape,
// identical iteration counts, every timed loop contains only the syscalls.
// Rows are printed as `NATIVE <name> n=<n> total=<cycles> cpo100=<...>` so the
// existing tests/perf/run_bench.py parser and tests/perf/bench2.py harness can
// read them.
//
// Mode argument (argv[1]):
//   all     full iteration counts
//   quick   one tenth
//
// The file rows use /tmp (heap-backed VFS) so the ABI, VFS and fd-table cost
// is not hidden behind ATA latency.
#![no_std]
#![no_main]

include!("../../user/userlib.rs");

// Ring syscall numbers are defined locally so this probe builds and runs
// against a kernel that predates them: submission then fails with ENOSYS and
// the row reports the fallback cost instead of failing the boot.
const PROBE_SYS_RING_SUBMIT: usize = 111;
const PROBE_SYS_RING_WAIT: usize = 112;
const PROBE_RING_OP_READ: usize = 1;

const N_PID: u64 = 20_000;
const N_TID: u64 = 20_000;
const N_CLOCK: u64 = 20_000;
const N_GETTIMEOFDAY: u64 = 20_000;
const N_UNAME: u64 = 20_000;
const N_OPEN_CLOSE: u64 = 20_000;
const N_READ1: u64 = 4_000;
const N_WRITE8: u64 = 4_000;
const N_STAT: u64 = 20_000;
const N_DUP: u64 = 20_000;
const N_CLOSE_USED: u64 = 2_000;
const N_MMAP4K: u64 = 1_000;
const N_PIPE: u64 = 200;
const N_FUTEX: u64 = 10_000;
const N_MANYFD: u64 = 512;
const N_RING_IO: u64 = 2_560;
const N_RING_BATCH: u64 = 16;

const PAGE: usize = 4096;

const TMP_FILE: &[u8] = b"/tmp/abi2.dat";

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

/// Seed a 4 KiB /tmp file through the fd write path (open + write + close).
fn seed_tmp() {
    let data = [0x5au8; PAGE];
    let fd = open(TMP_FILE, O_RDWR | O_CREAT | O_TRUNC);
    if fd < 0 {
        println!("NATIVE seed_bad_open err={}", Dec(fd as i64));
        return;
    }
    let w = write(fd as usize, &data);
    if w != PAGE as isize {
        println!("NATIVE seed_bad_write ret={}", Dec(w as i64));
    }
    let _ = close(fd as usize);
}

fn bench_identity() {
    let mut acc = 0i64;
    let t0 = rdtsc();
    for _ in 0..N_PID {
        acc = acc.wrapping_add(getpid() as i64);
    }
    let t1 = rdtsc();
    black(acc);
    report("getpid", N_PID, t1.wrapping_sub(t0));

    let mut acc = 0i64;
    let t0 = rdtsc();
    for _ in 0..N_TID {
        acc = acc.wrapping_add(gettid() as i64);
    }
    let t1 = rdtsc();
    black(acc);
    report("gettid", N_TID, t1.wrapping_sub(t0));
}

fn bench_clock() {
    let mut ts = Timespec::zeroed();
    let t0 = rdtsc();
    let mut acc = 0i64;
    for _ in 0..N_CLOCK {
        acc = acc.wrapping_add(clock_gettime(CLOCK_MONOTONIC, &mut ts) as i64);
    }
    let t1 = rdtsc();
    black(acc);
    black(ts.tv_nsec);
    report("clock_gettime", N_CLOCK, t1.wrapping_sub(t0));

    // userlib `clock_monotonic_ns` is the ring-3 vDSO read (plus the trap
    // fallback once the extrapolation window is exhausted).  This row is the
    // documented native vDSO fast path.
    let t0 = rdtsc();
    let mut acc = 0u64;
    for _ in 0..N_CLOCK {
        acc = acc.wrapping_add(clock_monotonic_ns());
    }
    let t1 = rdtsc();
    black(acc);
    report("clock_vdso", N_CLOCK, t1.wrapping_sub(t0));
}

fn bench_uname() {
    let mut buf = [0u8; 64];
    let t0 = rdtsc();
    let mut acc = 0i64;
    for _ in 0..N_UNAME {
        acc = acc.wrapping_add(uname(&mut buf) as i64);
    }
    let t1 = rdtsc();
    black(&buf);
    black(acc);
    report("uname", N_UNAME, t1.wrapping_sub(t0));
}

fn bench_open_close() {
    let t0 = rdtsc();
    let mut acc = 0i64;
    for _ in 0..N_OPEN_CLOSE {
        let fd = open(TMP_FILE, O_RDWR);
        if fd >= 0 {
            acc = acc.wrapping_add(fd as i64);
            acc = acc.wrapping_add(close(fd as usize) as i64);
        } else {
            acc = acc.wrapping_add(fd as i64);
        }
    }
    let t1 = rdtsc();
    black(acc);
    report("open_close", N_OPEN_CLOSE, t1.wrapping_sub(t0));
}

fn bench_stat() {
    let mut st = FsStat { size: 0, kind: 0, _pad: 0 };
    let t0 = rdtsc();
    let mut acc = 0i64;
    for _ in 0..N_STAT {
        acc = acc.wrapping_add(stat(TMP_FILE) as i64);
    }
    let t1 = rdtsc();
    black(acc);
    report("stat_path", N_STAT, t1.wrapping_sub(t0));

    let fd = open(TMP_FILE, O_RDWR);
    if fd < 0 {
        println!("NATIVE fstat_bad_open err={}", Dec(fd as i64));
        return;
    }
    let t0 = rdtsc();
    let mut acc = 0i64;
    for _ in 0..N_STAT {
        acc = acc.wrapping_add(fstat(fd as usize, &mut st) as i64);
    }
    let t1 = rdtsc();
    black(acc);
    black(st.size);
    report("fstat", N_STAT, t1.wrapping_sub(t0));
    let _ = close(fd as usize);
}

fn bench_read1() {
    let fd = open(TMP_FILE, O_RDONLY);
    if fd < 0 {
        println!("NATIVE read_bad_open err={}", Dec(fd as i64));
        return;
    }
    let mut b = [0u8; 8];
    let t0 = rdtsc();
    let mut acc = 0i64;
    for _ in 0..N_READ1 {
        acc = acc.wrapping_add(read(fd as usize, &mut b) as i64);
    }
    let t1 = rdtsc();
    black(&b);
    black(acc);
    report("read1", N_READ1, t1.wrapping_sub(t0));
    let _ = close(fd as usize);
}

fn bench_write8() {
    let fd = open(TMP_FILE, O_RDWR);
    if fd < 0 {
        println!("NATIVE write_bad_open err={}", Dec(fd as i64));
        return;
    }
    let buf = [0x5au8; 8];
    let t0 = rdtsc();
    let mut acc = 0i64;
    for _ in 0..N_WRITE8 {
        acc = acc.wrapping_add(write(fd as usize, &buf) as i64);
    }
    let t1 = rdtsc();
    black(acc);
    report("write8", N_WRITE8, t1.wrapping_sub(t0));
    let _ = close(fd as usize);
}

/// dup/close on an open description: the refcount path.
fn bench_dup() {
    let fd = open(TMP_FILE, O_RDWR);
    if fd < 0 {
        println!("NATIVE dup_bad_open err={}", Dec(fd as i64));
        return;
    }
    let t0 = rdtsc();
    let mut acc = 0i64;
    for _ in 0..N_DUP {
        let d = dup(fd as usize);
        if d >= 0 {
            acc = acc.wrapping_add(close(d as usize) as i64);
        } else {
            acc = acc.wrapping_add(d as i64);
        }
    }
    let t1 = rdtsc();
    black(acc);
    report("dup_close", N_DUP, t1.wrapping_sub(t0));
    let _ = close(fd as usize);
}

/// Open/close churn with many live descriptors: the sparse fd table must not
/// scan the table for a free slot (O(1) hint) and close must not scan locks.
fn bench_manyfd() {
    let mut fds = [0i32; N_MANYFD as usize];
    let mut live = 0usize;
    let t0 = rdtsc();
    for _ in 0..4 {
        for i in 0..N_MANYFD as usize {
            let fd = open(TMP_FILE, O_RDWR);
            if fd >= 0 {
                fds[i] = fd as i32;
                live += 1;
            }
        }
        for i in 0..live {
            let _ = close(fds[i] as usize);
        }
        live = 0;
    }
    let t1 = rdtsc();
    black(&fds);
    report("manyfd_512x4", (N_MANYFD * 4) as u64, t1.wrapping_sub(t0));
}

fn bench_mmap() {
    let t0 = rdtsc();
    let mut acc = 0i64;
    for _ in 0..N_MMAP4K {
        acc = acc.wrapping_add(mmap(PAGE, 1) as i64);
    }
    let t1 = rdtsc();
    black(acc);
    report("mmap4k", N_MMAP4K, t1.wrapping_sub(t0));
}

fn bench_pipe() {
    let mut fds = [0i32; 2];
    if pipe(&mut fds) < 0 {
        println!("NATIVE pipe_failed");
        return;
    }
    let (r, w) = (fds[0] as usize, fds[1] as usize);
    let byte = [0xa5u8; 1];
    let mut out = [0u8; 1];
    let t0 = rdtsc();
    let mut acc = 0i64;
    for _ in 0..N_PIPE {
        acc = acc.wrapping_add(write(w, &byte) as i64);
        acc = acc.wrapping_add(read(r, &mut out) as i64);
    }
    let t1 = rdtsc();
    black(acc);
    report("pipe_pingpong", N_PIPE, t1.wrapping_sub(t0));
    let _ = close(r);
    let _ = close(w);
}

/// Futex wake with no waiter (the Linux side measures the same shape).
fn bench_futex() {
    let mut word: u32 = 0;
    let addr = &mut word as *mut u32;
    let t0 = rdtsc();
    let mut acc = 0i64;
    for _ in 0..N_FUTEX {
        acc = acc.wrapping_add(futex_wake(addr, 1) as i64);
    }
    let t1 = rdtsc();
    black(acc);
    report("futex_wake", N_FUTEX, t1.wrapping_sub(t0));
}

/// Batched completion ring: submit N small read/write/stat operations per
/// `SYS_RING_WAIT` and wait for all of them.  Compared against the scalar
/// rows above with the same total operation count.
fn bench_ring() {
    let fd = open(TMP_FILE, O_RDWR);
    if fd < 0 {
        println!("NATIVE ring_bad_open err={}", Dec(fd as i64));
        return;
    }
    let mut bytes = [0u8; 8];
    let t0 = rdtsc();
    let mut acc = 0i64;
    for _ in 0..N_RING_IO / N_RING_BATCH {
        let mut ops = 0u32;
        for _ in 0..N_RING_BATCH {
            let r = unsafe {
                syscall4(
                    PROBE_SYS_RING_SUBMIT,
                    fd as usize,
                    PROBE_RING_OP_READ,
                    bytes.as_mut_ptr() as usize,
                    bytes.len(),
                )
            };
            acc = acc.wrapping_add(r as i64);
            if r >= 0 {
                ops += 1;
            }
        }
        let w = unsafe { syscall2(PROBE_SYS_RING_WAIT, ops as usize, 0) };
        acc = acc.wrapping_add(w as i64);
    }
    let t1 = rdtsc();
    black(&bytes);
    black(acc);
    report("ring_read_batch16", N_RING_IO, t1.wrapping_sub(t0));
    let _ = close(fd as usize);
}

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    let quick = arg_is(argc, argv, b"quick");
    println!("NATIVE2-BENCH start mode={}", if quick { "quick" } else { "all" });
    let scale: u64 = if quick { 10 } else { 1 };
    let _ = scale;

    seed_tmp();
    // Prime the vDSO page before the identity row: a freshly spawned task's
    // page is refreshed on the first context switch or native time/identity
    // syscall, and the shell's prompt may not have switched since `run`.
    // `SYS_GETPID` is that identity syscall and it also re-anchors the page,
    // so one call makes the following timed loop measure the steady-state
    // ring-3 read.  Do not `sleep` here: the extrapolation window is short,
    // and a sleep would leave the clock cold instead of warm.
    black(getpid());
    // Evidence for the identity row: publish what the vDSO page actually
    // says, so a trap-fallback sample is explained from the transcript
    // instead of guessed at.
    unsafe {
        let p = vdso_ptr();
        let magic = core::ptr::read_volatile(core::ptr::addr_of!((*p).magic_version));
        let pid = core::ptr::read_volatile(core::ptr::addr_of!((*p).pid));
        let seq = core::ptr::read_volatile(core::ptr::addr_of!((*p).seq));
        let tid = core::ptr::read_volatile(core::ptr::addr_of!((*p)._reserved[3]));
        println!(
            "NATIVE vdso_diag magic={} pid={} seq={} tid={}",
            Dec(magic as i64), Dec(pid as i64), Dec(seq as i64), Dec(tid as i64)
        );
    }
    bench_identity();
    bench_clock();
    bench_uname();
    bench_open_close();
    bench_stat();
    bench_read1();
    bench_write8();
    bench_dup();
    bench_manyfd();
    bench_mmap();
    bench_pipe();
    bench_futex();
    bench_ring();
    println!("NATIVE2-BENCH done");
    0
}
