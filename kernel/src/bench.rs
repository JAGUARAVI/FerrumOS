//! Kernel microbenchmarks.

use crate::heap;
use crate::pit;
use crate::pmm;
use crate::vmm;
use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

static BENCH_STOP: AtomicBool = AtomicBool::new(false);
static BENCH_COUNT: AtomicU64 = AtomicU64::new(0);

/// Context-switch microbenchmark state.  Two kernel workers pinned to CPU 0
/// ping-pong with `yield_now`; the elapsed TSC covers exactly 2*ITERS
/// switches.
static CTX_START: AtomicU64 = AtomicU64::new(0);
static CTX_END: AtomicU64 = AtomicU64::new(0);
static CTX_DONE: AtomicU64 = AtomicU64::new(0);
static CTX_ITERS: AtomicU64 = AtomicU64::new(0);
static CTX_FPU: AtomicBool = AtomicBool::new(false);
/// Set when an FPU worker's accumulated x87 value did not survive the
/// context switches intact.
static CTX_FPU_BAD: AtomicU64 = AtomicU64::new(0);

fn ns(cycles: u64) -> u64 {
    let hz = pit::tsc_hz();
    if hz == 0 {
        return 0;
    }
    ((cycles as u128 * 1_000_000_000u128) / hz as u128) as u64
}

fn mib_per_s(size: usize, ns_val: u64) -> u64 {
    if ns_val == 0 {
        return 0;
    }
    let bytes = size as u128 * 1_000_000_000u128;
    (bytes / ns_val as u128 / 1024 / 1024) as u64
}

fn median_range(vals: &[u64]) -> (u64, u64, u64) {
    let mut sorted = [0u64; 8];
    let n = vals.len().min(8);
    sorted[..n].copy_from_slice(&vals[..n]);
    for i in 0..n {
        for j in i + 1..n {
            if sorted[j] < sorted[i] {
                sorted.swap(i, j);
            }
        }
    }
    (sorted[n / 2], sorted[0], sorted[n - 1])
}

/// Pair each huge sample with the 4 KiB alias sample from the same round.
/// The ratio cancels most host/QEMU scheduling noise; 100 means parity and
/// >100 means the 4 KiB mapping was slower.
fn median_ratio_pct(huge: &[u64], alias: &[u64]) -> (u64, u64, u64) {
    let mut ratios = [0u64; 8];
    let n = huge.len().min(alias.len()).min(8);
    for i in 0..n {
        ratios[i] = if huge[i] == 0 {
            0
        } else {
            alias[i].saturating_mul(100) / huge[i]
        };
    }
    median_range(&ratios[..n])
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

/// Touch one cache line in every 4 KiB page in a multiplicative permutation
/// order, repeatedly.  The working set is deliberately sparse (one line per
/// page), so the cost is dominated by address translation and TLB reach, not
/// by cache bandwidth.  `pages` must be a power of two.
fn tlb_chase(p: *mut u8, size: usize, passes: u32) -> u64 {
    let pages = size / 4096;
    if pages == 0 || !pages.is_power_of_two() {
        return 0;
    }
    let mask = (pages - 1) as u64;
    let mut sum = 0u64;
    for _ in 0..passes {
        let mut i = 0u64;
        for _ in 0..pages {
            let idx = (i.wrapping_mul(0x9E37_79B9_7F4A_7C15) & mask) as usize;
            sum = sum.wrapping_add(unsafe { ptr::read_volatile(p.add(idx * 4096)) } as u64);
            i += 1;
        }
    }
    sum
}

fn chase_passes(size: usize) -> u32 {
    if size <= 4 * 1024 * 1024 {
        32
    } else {
        8
    }
}

const MAX_ROUNDS: usize = 5;

#[derive(Clone, Copy)]
struct LargeResults {
    rounds: usize,
    alloc: [u64; MAX_ROUNDS],
    fill: [u64; MAX_ROUNDS],
    copy: [u64; MAX_ROUNDS],
    chase: [u64; MAX_ROUNDS],
    free: [u64; MAX_ROUNDS],
    alias_fill: [u64; MAX_ROUNDS],
    alias_copy: [u64; MAX_ROUNDS],
    alias_chase: [u64; MAX_ROUNDS],
}

impl LargeResults {
    fn new() -> Self {
        Self {
            rounds: 0,
            alloc: [0; MAX_ROUNDS],
            fill: [0; MAX_ROUNDS],
            copy: [0; MAX_ROUNDS],
            chase: [0; MAX_ROUNDS],
            free: [0; MAX_ROUNDS],
            alias_fill: [0; MAX_ROUNDS],
            alias_copy: [0; MAX_ROUNDS],
            alias_chase: [0; MAX_ROUNDS],
        }
    }
}

/// Measure the huge allocator and the same physical pages through a deliberate
/// 4 KiB alias.  Both mappings are live in the same boot and touch identical
/// physical memory, so fill/copy/chase are directly comparable: the only
/// difference is the page size used for translation.
fn run_large_size(size: usize, rounds: usize, out: &mut LargeResults) -> bool {
    out.rounds = rounds.min(MAX_ROUNDS);
    let passes = chase_passes(size);
    for r in 0..out.rounds {
        let t0 = pit::tsc();
        let a = heap::kmalloc(size);
        let b = heap::kmalloc(size);
        out.alloc[r] = ns(pit::tsc().wrapping_sub(t0));
        if a.is_null() || b.is_null() {
            unsafe {
                if !a.is_null() {
                    heap::kfree(a);
                }
                if !b.is_null() {
                    heap::kfree(b);
                }
            }
            crate::kprintln!("bench:   {} MiB allocation failed", size / 1024 / 1024);
            return false;
        }
        if (a as u64) % vmm::HUGE_2M != 0
            || !vmm::identity_huge_2m_range(a as u64, size as u64)
            || !vmm::identity_huge_2m_range(b as u64, size as u64)
        {
            crate::kprintln!(
                "bench:   {} MiB allocation is not 2 MiB-aligned/huge mapped",
                size / 1024 / 1024
            );
            unsafe {
                heap::kfree(a);
                heap::kfree(b);
            }
            return false;
        }

        // Populate both buffers (and their host backing pages) before timing
        // so the huge-vs-4K control compares translation, not first-touch.
        unsafe {
            ptr::write_bytes(a, 0x33, size);
            ptr::write_bytes(b, 0x44, size);
        }

        let t0 = pit::tsc();
        unsafe { ptr::write_bytes(a, 0x5a, size) };
        out.fill[r] = ns(pit::tsc().wrapping_sub(t0));

        let t0 = pit::tsc();
        unsafe { ptr::copy_nonoverlapping(a, b, size) };
        out.copy[r] = ns(pit::tsc().wrapping_sub(t0));

        let t0 = pit::tsc();
        let huge_sum = tlb_chase(a, size, passes);
        out.chase[r] = ns(pit::tsc().wrapping_sub(t0));

        // Control mapping: identical physical pages, 4 KiB supervisor leaves.
        let va_a = vmm::ALIAS_BASE;
        let va_b = vmm::ALIAS_BASE + size as u64;
        let mapped = unsafe {
            vmm::map_alias_4k(va_a, a as u64, size as u64)
                && vmm::map_alias_4k(va_b, b as u64, size as u64)
        };
        if !mapped {
            crate::kprintln!("bench:   4 KiB alias mapping failed");
            unsafe {
                vmm::unmap_alias_4k(va_a, size as u64);
                vmm::unmap_alias_4k(va_b, size as u64);
                heap::kfree(a);
                heap::kfree(b);
            }
            return false;
        }
        let ap = va_a as *mut u8;
        let bp = va_b as *mut u8;

        let t0 = pit::tsc();
        unsafe { ptr::write_bytes(ap, 0x5a, size) };
        out.alias_fill[r] = ns(pit::tsc().wrapping_sub(t0));

        let t0 = pit::tsc();
        unsafe { ptr::copy_nonoverlapping(ap, bp, size) };
        out.alias_copy[r] = ns(pit::tsc().wrapping_sub(t0));

        let t0 = pit::tsc();
        let alias_sum = tlb_chase(ap, size, passes);
        out.alias_chase[r] = ns(pit::tsc().wrapping_sub(t0));

        let same = unsafe {
            *a == 0x5a
                && *b == 0x5a
                && *a.add(size / 2) == 0x5a
                && *b.add(size - 1) == 0x5a
        };
        unsafe {
            vmm::unmap_alias_4k(va_a, size as u64);
            vmm::unmap_alias_4k(va_b, size as u64);
        }
        if !same || huge_sum != alias_sum {
            crate::kprintln!(
                "bench:   {} MiB huge/4K alias mismatch (huge={:#x} alias={:#x})",
                size / 1024 / 1024,
                huge_sum,
                alias_sum
            );
            unsafe {
                heap::kfree(a);
                heap::kfree(b);
            }
            return false;
        }

        let t0 = pit::tsc();
        unsafe {
            heap::kfree(a);
            heap::kfree(b);
        }
        out.free[r] = ns(pit::tsc().wrapping_sub(t0));
    }
    true
}

fn print_results(label: &str, size: usize, r: &LargeResults) {
    if r.rounds == 0 {
        return;
    }
    let (am, alo, ahi) = median_range(&r.alloc[..r.rounds]);
    let (fm, flo, fhi) = median_range(&r.fill[..r.rounds]);
    let (cm, clo, chi) = median_range(&r.copy[..r.rounds]);
    let (tm, tlo, thi) = median_range(&r.chase[..r.rounds]);
    let (xm, xlo, xhi) = median_range(&r.free[..r.rounds]);
    let (afm, aflo, afhi) = median_range(&r.alias_fill[..r.rounds]);
    let (acm, aclo, achi) = median_range(&r.alias_copy[..r.rounds]);
    let (atm, atlo, ati) = median_range(&r.alias_chase[..r.rounds]);
    crate::kprintln!(
        "bench:   {} MiB x{}: alloc 2x {} ns [{}..{}], fill {} ns ({} MiB/s) [{}..{}], free 2x {} ns [{}..{}]",
        size / 1024 / 1024,
        r.rounds,
        am,
        alo,
        ahi,
        fm,
        mib_per_s(size, fm),
        flo,
        fhi,
        xm,
        xlo,
        xhi
    );
    crate::kprintln!(
        "bench:     huge 2 MiB: copy {} ns ({} MiB/s) [{}..{}], tlb {} ns [{}..{}], leaves {}",
        cm,
        mib_per_s(size, cm),
        clo,
        chi,
        tm,
        tlo,
        thi,
        size as u64 / vmm::HUGE_2M
    );
    crate::kprintln!(
        "bench:     4 KiB alias: fill {} ns [{}..{}], copy {} ns [{}..{}], tlb {} ns [{}..{}] ({})",
        afm,
        aflo,
        afhi,
        acm,
        aclo,
        achi,
        atm,
        atlo,
        ati,
        label
    );
    let (fr, flo, fhi) = median_ratio_pct(&r.fill[..r.rounds], &r.alias_fill[..r.rounds]);
    let (cr, clo, chi) = median_ratio_pct(&r.copy[..r.rounds], &r.alias_copy[..r.rounds]);
    let (tr, tlo, thi) = median_ratio_pct(&r.chase[..r.rounds], &r.alias_chase[..r.rounds]);
    crate::kprintln!(
        "bench:     alias/huge paired ratio: fill {}% [{}..{}], copy {}% [{}..{}], tlb {}% [{}..{}]",
        fr,
        flo,
        fhi,
        cr,
        clo,
        chi,
        tr,
        tlo,
        thi
    );
}

fn large_bench() -> bool {
    let hs = heap::huge_stats();
    crate::kprintln!(
        "bench: huge-page heap (threshold {} MiB, {} slots, supported={})",
        hs.threshold / 1024 / 1024,
        hs.slots,
        hs.supported
    );
    let mut four = LargeResults::new();
    if !run_large_size(4 * 1024 * 1024, 5, &mut four) {
        return false;
    }
    print_results("same PA", 4 * 1024 * 1024, &four);
    let mut sixty = LargeResults::new();
    if !run_large_size(64 * 1024 * 1024, 3, &mut sixty) {
        return false;
    }
    print_results("same PA", 64 * 1024 * 1024, &sixty);
    let after = heap::huge_stats();
    crate::kprintln!(
        "bench:   huge stats: allocs={} frees={} active={} ({} KiB) fallbacks={} failures={}",
        after.allocs,
        after.frees,
        after.active,
        after.active_bytes / 1024,
        after.fallbacks,
        after.failures
    );
    true
}

/// Fragmentation, forced-fallback and out-of-memory behaviour.  The huge path
/// is only an optimisation: a failed aligned run must fall back to the legacy
/// 4 KiB path, and an impossible request must return null without corrupting
/// the heap or the PMM.
fn fallback_bench() -> bool {
    let mut ptrs: alloc::vec::Vec<*mut u8> = alloc::vec::Vec::new();
    let mut sizes: alloc::vec::Vec<usize> = alloc::vec::Vec::new();
    for i in 0..4096usize {
        let size = 1024 + (i % 5) * 256;
        let p = heap::kmalloc(size);
        if p.is_null() {
            crate::kprintln!("bench:   fragmentation setup failed at {}", i);
            break;
        }
        unsafe { ptr::write_bytes(p, (i & 0xff) as u8, size) };
        ptrs.push(p);
        sizes.push(size);
    }
    let small_bytes: usize = sizes.iter().sum();
    crate::kprintln!(
        "bench:   fragmented with {} small allocations ({} KiB)",
        ptrs.len(),
        small_bytes / 1024
    );

    let big = heap::kmalloc(64 * 1024 * 1024);
    let frag_ok = !big.is_null();
    if frag_ok {
        unsafe {
            *big = 0x11;
            *big.add(64 * 1024 * 1024 - 1) = 0x22;
        }
        crate::kprintln!("bench:   64 MiB huge allocation under fragmentation: OK");
        unsafe { heap::kfree(big) };
    } else {
        crate::kprintln!("bench:   64 MiB under fragmentation: clean ENOMEM");
    }

    let mut pattern_ok = true;
    for (i, p) in ptrs.iter().enumerate() {
        let q = *p;
        if unsafe { *q } != (i & 0xff) as u8
            || unsafe { *q.add(sizes[i] - 1) } != (i & 0xff) as u8
        {
            pattern_ok = false;
            break;
        }
    }
    for p in ptrs {
        unsafe { heap::kfree(p) };
    }
    crate::kprintln!(
        "bench:   small-block contents after free/reuse: {}",
        if pattern_ok { "OK" } else { "CORRUPT" }
    );

    // Reuse after the fragmentation is gone.
    let again = heap::kmalloc(64 * 1024 * 1024);
    let reuse_ok = !again.is_null();
    if reuse_ok {
        unsafe { *again = 0x33 };
        crate::kprintln!("bench:   64 MiB re-allocation after free: OK");
        unsafe { heap::kfree(again) };
    } else {
        crate::kprintln!("bench:   64 MiB re-allocation after free: FAILED");
    }

    let impossible = heap::kmalloc(pmm::managed_bytes() as usize + 64 * 1024 * 1024);
    let enomem_ok = impossible.is_null();
    crate::kprintln!(
        "bench:   impossible request ({} MiB): {}",
        (pmm::managed_bytes() as usize + 64 * 1024 * 1024) / 1024 / 1024,
        if enomem_ok { "clean ENOMEM" } else { "UNEXPECTED SUCCESS" }
    );
    if !impossible.is_null() {
        unsafe { heap::kfree(impossible) };
    }

    // Force the legacy 4 KiB-run path for a huge-sized request.
    let legacy = unsafe { heap::kmalloc_legacy(4 * 1024 * 1024) };
    let legacy_ok = !legacy.is_null();
    if legacy_ok {
        unsafe {
            ptr::write_bytes(legacy, 0xc3, 4 * 1024 * 1024);
            let ok = *legacy == 0xc3 && *legacy.add(4 * 1024 * 1024 - 1) == 0xc3;
            heap::kfree(legacy);
            if !ok {
                return false;
            }
        }
        crate::kprintln!("bench:   forced 4 KiB fallback for 4 MiB: OK");
    } else {
        crate::kprintln!("bench:   forced 4 KiB fallback for 4 MiB: FAILED");
    }

    frag_ok && pattern_ok && reuse_ok && enomem_ok && legacy_ok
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

extern "C" fn ctx_worker() -> ! {
    unsafe {
        while CTX_START.load(Ordering::Acquire) == 0 {
            crate::sched::yield_now();
        }
        let n = CTX_ITERS.load(Ordering::Relaxed);
        let fpu = CTX_FPU.load(Ordering::Relaxed);
        if fpu {
            // x87 stack: ST0 = running sum (0), ST1 = increment (1).  The
            // kernel is soft-float, so only the scheduler's FXSAVE/FXRSTOR can
            // preserve this across the yields.
            core::arch::asm!("finit", "fld1", "fldz", options(nostack));
        }
        for _ in 0..n {
            if fpu {
                core::arch::asm!("fadd st(0), st(1)", options(nostack));
            }
            crate::sched::yield_now();
        }
        if fpu {
            let mut got = 0.0f64;
            core::arch::asm!(
                "fstp qword ptr [{}]",
                in(reg) &mut got as *mut f64,
                options(nostack)
            );
            core::arch::asm!("finit", options(nostack));
            if got != n as f64 {
                CTX_FPU_BAD.fetch_add(1, Ordering::Relaxed);
            }
        }
        if CTX_DONE.fetch_add(1, Ordering::AcqRel) == 1 {
            CTX_END.store(pit::tsc(), Ordering::Release);
        }
    }
    unsafe { crate::sched::task_exit(0) }
}

/// One ping-pong run: create two CPU-0-pinned kernel workers, let each
/// perform `iters` yields (2*iters context switches), return elapsed TSC.
fn ctx_once(iters: u64, fpu: bool) -> Option<u64> {
    CTX_ITERS.store(iters, Ordering::Relaxed);
    CTX_FPU.store(fpu, Ordering::Relaxed);
    CTX_DONE.store(0, Ordering::Relaxed);
    CTX_END.store(0, Ordering::Relaxed);
    CTX_START.store(0, Ordering::Relaxed);
    let a = unsafe { crate::sched::create_kernel_on("ctx-a", ctx_worker, 10, 10, 0) }?;
    let b = unsafe { crate::sched::create_kernel_on("ctx-b", ctx_worker, 10, 10, 0) }?;
    CTX_START.store(pit::tsc(), Ordering::Release);
    let mut guard = 0u64;
    while CTX_DONE.load(Ordering::Acquire) < 2 && guard < 5_000 {
        crate::sched::sleep_ms(1);
        guard += 1;
    }
    let end = CTX_END.load(Ordering::Acquire);
    let _ = unsafe { crate::sched::reap(a) };
    let _ = unsafe { crate::sched::reap(b) };
    if CTX_DONE.load(Ordering::Acquire) < 2 || end == 0 {
        return None;
    }
    Some(end.wrapping_sub(CTX_START.load(Ordering::Acquire)))
}

/// Median and minimum cycles/switch over `reps` runs of 2*iters switches.
fn ctx_bench(iters: u64, reps: usize, fpu: bool) -> Option<(u64, u64, u64)> {
    let mut v = [0u64; 9];
    let mut ok = 0;
    for _ in 0..reps.min(v.len()) {
        if let Some(cycles) = ctx_once(iters, fpu) {
            v[ok] = cycles / (2 * iters);
            ok += 1;
        }
    }
    if ok == 0 {
        return None;
    }
    v[..ok].sort_unstable();
    let med = v[(ok - 1) / 2];
    let min = v[0];
    let ns = ns(med);
    Some((min, med, ns))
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
    crate::kprintln!("bench: fd handle (200k acquire/drop, raw vs owned)");
    if let Some(((raw, raw_ns), (owned, owned_ns))) = fd_bench(200_000) {
        crate::kprintln!(
            "  raw:   {} cycles, {} ns total, {} ns/op",
            raw,
            raw_ns,
            raw_ns / 200_000
        );
        crate::kprintln!(
            "  owned: {} cycles, {} ns total, {} ns/op",
            owned,
            owned_ns,
            owned_ns / 200_000
        );
    }
    let huge_ok = large_bench();
    let fb_ok = fallback_bench();
    crate::kprintln!(
        "bench: huge-page checks: {}",
        if huge_ok && fb_ok { "PASS" } else { "FAIL" }
    );
    crate::kprintln!("bench: scheduler (100 ms yield loop)");
    let n = sched_bench(100);
    crate::kprintln!(
        "  {} context switches, {} switches/s",
        n,
        n * 10
    );
    crate::kprintln!("bench: context switch (2 CPU-0 tasks, yield ping-pong, 2000 iters)");
    CTX_FPU_BAD.store(0, Ordering::Relaxed);
    if let Some((min, med, ns_med)) = ctx_bench(2000, 3, false) {
        crate::kprintln!(
            "  int: min {} cyc/switch, median {} cyc/switch, {} ns/switch",
            min, med, ns_med
        );
    }
    if let Some((min, med, ns_med)) = ctx_bench(2000, 3, true) {
        crate::kprintln!(
            "  fpu: min {} cyc/switch, median {} cyc/switch, {} ns/switch",
            min, med, ns_med
        );
    }
    crate::kprintln!("bench: context switch A/B (int and FPU ping-pong)");
    let modes: [(&str, bool, bool); 4] = [
        ("flush+eager", false, false),
        ("pcid+eager", true, false),
        ("flush+lazy", false, true),
        ("pcid+lazy", true, true),
    ];
    let mut best = [(u64::MAX, u64::MAX); 4];
    for round in 0..3usize {
        for k in 0..4usize {
            let i = (k + round) % 4;
            let (_, pcid, lazy) = modes[i];
            crate::sched::set_pcid_tagging(pcid);
            crate::sched::set_lazy_fpu(lazy);
            if let Some((imin, _, _)) = ctx_bench(2000, 2, false) {
                if imin < best[i].0 {
                    best[i].0 = imin;
                }
            }
            if let Some((fmin, _, _)) = ctx_bench(2000, 2, true) {
                if fmin < best[i].1 {
                    best[i].1 = fmin;
                }
            }
        }
    }
    for (i, (tag, _, _)) in modes.iter().enumerate() {
        if best[i].0 != u64::MAX && best[i].1 != u64::MAX {
            crate::kprintln!(
                "  ab {}: int min {} cyc/switch, fpu min {} cyc/switch",
                tag, best[i].0, best[i].1
            );
        }
    }
    crate::sched::set_pcid_tagging(true);
    crate::sched::set_lazy_fpu(true);
    let bad = CTX_FPU_BAD.load(Ordering::Relaxed);
    if bad == 0 {
        crate::kprintln!("  fpu state: OK (x87 accumulator survived every switch)");
    } else {
        crate::kprintln!("  fpu state: FAIL ({} corrupted results)", bad);
    }
    console_bench();
    crate::kprintln!("bench: done");
}

/// Descriptor-handle microbenchmark.
///
/// Two loops do the same work on a private table: `acquire` + `open_put` with
/// raw pointers, and `acquire_ref` + `Drop` with the owning [`OpenFileRef`].
/// They compile to the same table lock and refcount operations, so the honest
/// claim is "no measurable regression", not "faster".  The useful number is
/// the absolute cost of an acquire/drop pair relative to the allocator row.
pub fn fd_bench(iterations: u64) -> Option<((u64, u64), (u64, u64))> {
    use crate::sched::fdtable;

    unsafe {
        let table = fdtable::create()?;
        let open = fdtable::open_new(
            fdtable::FD_CONSOLE_OUT,
            0,
            0,
            fdtable::O_WRONLY,
        );
        let fd = match fdtable::alloc(table, open, 0, fdtable::FD_MIN_ALLOC) {
            Ok(fd) => fd,
            Err(_) => {
                fdtable::put(table);
                return None;
            }
        };

        let mut sink = 0u8;

        let t0 = pit::tsc();
        for _ in 0..iterations {
            let p = fdtable::acquire(table, fd);
            if !p.is_null() {
                sink ^= (*p).kind;
                fdtable::open_put(p);
            }
        }
        let raw = pit::tsc() - t0;

        let t1 = pit::tsc();
        for _ in 0..iterations {
            if let Some(r) = fdtable::acquire_ref(table, fd) {
                sink ^= r.kind();
            }
        }
        let owned = pit::tsc() - t1;

        // Keep the loops from being removed as dead code.
        if sink == 0xff {
            crate::sprintln!("fd bench sink {}", sink);
        }

        fdtable::close(table, fd).ok();
        fdtable::put(table);
        Some(((raw, ns(raw)), (owned, ns(owned))))
    }
}
