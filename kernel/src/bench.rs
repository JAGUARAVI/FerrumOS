//! Kernel microbenchmarks.

use crate::heap;
use crate::pit;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

static BENCH_STOP: AtomicBool = AtomicBool::new(false);
static BENCH_COUNT: AtomicU64 = AtomicU64::new(0);

fn ns(cycles: u64) -> u64 {
    let hz = pit::tsc_hz();
    if hz == 0 {
        return 0;
    }
    ((cycles as u128 * 1_000_000_000u128) / hz as u128) as u64
}

pub fn alloc_bench(iterations: u64) -> (u64, u64) {
    let t0 = pit::tsc();
    for i in 0..iterations {
        let p = heap::kmalloc(((i as usize) & 0x7f) + 8);
        if !p.is_null() {
            unsafe {
                *p = (i & 0xff) as u8;
                heap::kfree(p);
            }
        }
    }
    let cycles = pit::tsc().wrapping_sub(t0);
    (cycles, ns(cycles))
}

pub fn mem_bench(size: usize) -> (u64, u64, u64) {
    let a = heap::kmalloc(size);
    let b = heap::kmalloc(size);
    if a.is_null() || b.is_null() {
        if !a.is_null() {
            unsafe { heap::kfree(a) };
        }
        if !b.is_null() {
            unsafe { heap::kfree(b) };
        }
        return (0, 0, 0);
    }
    let t0 = pit::tsc();
    unsafe { core::ptr::write_bytes(a, 0x5a, size) };
    let t1 = pit::tsc();
    unsafe { core::ptr::copy_nonoverlapping(a, b, size) };
    let t2 = pit::tsc();
    let fill_ns = ns(t1.wrapping_sub(t0));
    let copy_ns = ns(t2.wrapping_sub(t1));
    unsafe {
        heap::kfree(a);
        heap::kfree(b);
    }
    (fill_ns, copy_ns, size as u64)
}

extern "C" fn bench_worker() -> ! {
    loop {
        if BENCH_STOP.load(Ordering::Relaxed) {
            unsafe { crate::sched::task_exit(0) };
        }
        BENCH_COUNT.fetch_add(1, Ordering::Relaxed);
        crate::sched::yield_now();
    }
}

pub fn sched_bench(ms: u64) -> u64 {
    BENCH_COUNT.store(0, Ordering::Relaxed);
    BENCH_STOP.store(false, Ordering::Relaxed);
    let a = unsafe { crate::sched::create_kernel("bench-a", bench_worker, 10, 10) };
    let b = unsafe { crate::sched::create_kernel("bench-b", bench_worker, 10, 10) };
    let (Some(a), Some(b)) = (a, b) else { return 0 };
    crate::sched::sleep_ms(ms);
    BENCH_STOP.store(true, Ordering::Relaxed);
    // Let both workers observe the stop flag.
    crate::sched::sleep_ms(10);
    let n = BENCH_COUNT.load(Ordering::Relaxed);
    let _ = crate::sched::kill(a, 0);
    let _ = crate::sched::kill(b, 0);
    crate::sched::sleep_ms(10);
    let _ = crate::sched::reap(a);
    let _ = crate::sched::reap(b);
    n
}

fn median3(v: &[u64; 3]) -> u64 {
    let mut a = *v;
    if a[0] > a[1] {
        a.swap(0, 1);
    }
    if a[1] > a[2] {
        a.swap(1, 2);
    }
    if a[0] > a[1] {
        a.swap(0, 1);
    }
    a[1]
}

pub fn console_bench() {
    let (cols, rows) = crate::console::dims();
    crate::kprintln!(
        "bench: console text rendering ({}x{} cells, {} runs, TSC cycles)",
        cols,
        rows,
        crate::console::CONSOLE_BENCH_RUNS
    );
    let b = crate::console::console_bench();
    let names = [
        "print 16 KiB",
        "1000 lines/17 KB",
        "clear x10",
        "scroll x1000",
        "scroll x1000 line",
    ];
    for (i, name) in names.iter().enumerate() {
        let lm = median3(&b.legacy[i]);
        let fm = median3(&b.fast[i]);
        let lr = &b.legacy[i];
        let fr = &b.fast[i];
        let sp10 = if fm == 0 {
            0
        } else {
            lm.saturating_mul(10) / fm
        };
        crate::kprintln!(
            "  {:<18} legacy {:>10} cyc / {:>8} ns   fast {:>10} cyc / {:>8} ns   {}.{}x faster",
            name,
            lm,
            ns(lm),
            fm,
            ns(fm),
            sp10 / 10,
            sp10 % 10
        );
        crate::kprintln!(
            "    runs legacy [{}, {}, {}]  fast [{}, {}, {}]",
            lr[0],
            lr[1],
            lr[2],
            fr[0],
            fr[1],
            fr[2]
        );
    }
}

pub fn run_all() {
    crate::kprintln!("bench: allocator (100k mixed kmalloc/kfree)");
    let (cyc, ns_total) = alloc_bench(100_000);
    crate::kprintln!(
        "  {} cycles total, {} ns total, {} ns/op",
        cyc,
        ns_total,
        ns_total / 100_000
    );
    crate::kprintln!("bench: memory (4 MiB fill + copy)");
    let (fill, copy, size) = mem_bench(4 * 1024 * 1024);
    if fill > 0 && copy > 0 {
        let mib = size as u128 * 1_000_000_000u128 / 1024 / 1024;
        crate::kprintln!("  fill {} ns ({} MiB/s)", fill, (mib / fill as u128) as u64);
        crate::kprintln!("  copy {} ns ({} MiB/s)", copy, (mib / copy as u128) as u64);
    }
    crate::kprintln!("bench: scheduler (100 ms yield loop)");
    let n = sched_bench(100);
    crate::kprintln!(
        "  {} context switches, {} switches/s",
        n,
        n * 10
    );
    console_bench();
    crate::kprintln!("bench: done");
}
