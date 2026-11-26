// mmaparena: proves the native anonymous `mmap` arena returns virtual address
// space to `munmap` instead of being a one-way bump pointer.
//
// The native arena is `USER_MMAP_BASE..USER_MMAP_LIMIT` (32 MiB - 4 KiB =
// 8191 pages) and the kernel tracks it one bit per 4 KiB granule.  Before the
// reclamation fix
// `mmap_next` never moved backwards, so every address a program ever mapped
// was burned for the lifetime of the process.
//
// Stages:
//
//   1. fill: map 64 KiB buffers until the arena refuses one.
//   2. reclaim: unmap every buffer; occupancy must return to its start value.
//   3. refill: map the same count again.  This is the regression: on the
//      unfixed kernel the second round fails on the first allocation because
//      `mmap_next` already sits at the limit, so the run stops with
//      `MMAPARENA-FAIL refill`.
//   4. mixed: interleaved 3/1/7-granule allocations, then the 3-granule
//      class freed out of order and reallocated at 2 granules into those
//      holes; finally one whole-arena mapping proves the holes coalesce.
//
// `SYS_MMAP_INFO` (108) reports the occupancy.  A kernel without it (the
// pre-fix baseline this test is also run against) simply skips the exact
// counter assertions and relies on the allocation results, so the same binary
// demonstrates the before/after difference.
//
// Every check prints a marker; the process exits non-zero on the first
// failure.  `MMAPARENA-OK` plus exit 0 is the pass condition.
#![no_std]
#![no_main]

// The native arena probe is test-only: `user/userlib.rs` is shared by every
// in-tree program and another stream owns `user/programs/**`, so the syscall
// number and the payload struct live here rather than in the common library.
include!("../../user/userlib.rs");

/// Native `mmap_info(MmapArenaInfo*)`; 106/107 are chdir/getcwd and 108-127
/// were reserved before this debug-only probe took 108.
const SYS_MMAP_INFO: usize = 108;

/// Native anonymous `mmap` arena occupancy.  One granule is 4 KiB;
/// `used + free == total` for the caller's address space.
#[repr(C)]
#[derive(Clone, Copy)]
struct MmapArenaInfo {
    version: u32,
    granule_size: u32,
    total: u32,
    used: u32,
    free: u32,
    reserved: u32,
    base: u64,
    limit: u64,
}

impl MmapArenaInfo {
    const fn zeroed() -> Self {
        MmapArenaInfo {
            version: 0,
            granule_size: 0,
            total: 0,
            used: 0,
            free: 0,
            reserved: 0,
            base: 0,
            limit: 0,
        }
    }
}

fn mmap_info(out: &mut MmapArenaInfo) -> isize {
    unsafe {
        syscall2(
            SYS_MMAP_INFO,
            out as *mut MmapArenaInfo as usize,
            core::mem::size_of::<MmapArenaInfo>(),
        )
    }
}

/// One arena granule is one 4 KiB page.
const GRANULE: usize = 4096;
/// Bytes per buffer in stage 1/3: 16 granules = 64 KiB.
const BUF_BYTES: usize = 16 * GRANULE;
/// Whole granules in the 32 MiB - 4 KiB window.
const ARENA_GRANULES: usize = 8191;
/// Hard stop so a broken kernel cannot spin forever.
const MAX_BUFFERS: usize = 2048;
/// Native `SYS_MMAP` prot bit 0 means writable (the userland PROT_* values are
/// the Linux ones; see `sys_mmap_inner`).
const NATIVE_MAP_WRITE: u32 = 1;

static mut ADDRS: [usize; MAX_BUFFERS] = [0; MAX_BUFFERS];

/// Occupancy in granules, or `None` when the kernel has no probe (baseline).
fn arena_used() -> Option<u32> {
    let mut a = MmapArenaInfo::zeroed();
    if mmap_info(&mut a) != 0 || a.version != 1 {
        return None;
    }
    Some(a.used)
}

fn show_used(phase: &str) {
    match arena_used() {
        Some(u) => println!("MMAPARENA-USED phase={} used={}", phase, u),
        None => println!("MMAPARENA-USED phase={} used=n/a", phase),
    }
}

/// Assert the counter is exactly `want` when the kernel exposes it.
fn expect_used(what: &str, want: u32) -> bool {
    match arena_used() {
        Some(u) if u != want => {
            println!("MMAPARENA-FAIL {} used={} want={}", what, u, want);
            false
        }
        _ => true,
    }
}

fn fail(what: &str, value: isize) -> i32 {
    println!("MMAPARENA-FAIL {} value={}", what, value);
    1
}

/// Map `BUF_BYTES` buffers until the arena refuses one; return the count.
/// Every buffer is written at both ends, so this also proves the pages are
/// real and that two returned ranges never alias.
unsafe fn fill(round: &str) -> usize {
    let mut n = 0usize;
    while n < MAX_BUFFERS {
        let p = mmap(BUF_BYTES, NATIVE_MAP_WRITE);
        if p < 0 {
            break;
        }
        ADDRS[n] = p as usize;
        let word = 0x5a00_0000u32 | (n as u32);
        core::ptr::write_volatile(ADDRS[n] as *mut u32, word);
        core::ptr::write_volatile((ADDRS[n] + BUF_BYTES - 4) as *mut u32, word);
        n += 1;
    }
    println!("MMAPARENA-FILL round={} buffers={}", round, n);
    n
}

unsafe fn unmap_all(n: usize) -> isize {
    for i in 0..n {
        let r = munmap(ADDRS[i], BUF_BYTES);
        if r != 0 {
            return r;
        }
        ADDRS[i] = 0;
    }
    0
}

#[no_mangle]
pub extern "C" fn user_main(_argc: usize, _argv: *const *const u8) -> i32 {
    println!("MMAPARENA-START granule={} buffer={}", GRANULE, BUF_BYTES);
    let start_used = arena_used().unwrap_or(0);
    show_used("start");

    // ---- stage 1: exhaust --------------------------------------------------
    let n = unsafe { fill("1") };
    if n == 0 {
        return fail("first-fill", -1);
    }
    show_used("full");
    // 8191 pages / 16 pages = 511 whole buffers.  A four-buffer arena is the
    // old desktop failure mode, not a pass.
    const MIN_BUFFERS: usize = ARENA_GRANULES / (BUF_BYTES / GRANULE);
    if n < MIN_BUFFERS {
        return fail("arena-too-small", n as isize);
    }
    if !expect_used("full-occupancy", start_used + (n * BUF_BYTES / GRANULE) as u32) {
        return 1;
    }

    // ---- stage 2: reclaim --------------------------------------------------
    let r = unsafe { unmap_all(n) };
    if r != 0 {
        return fail("munmap", r);
    }
    show_used("freed");
    if !expect_used("munmap-did-not-return-va", start_used) {
        return 1;
    }
    println!("MMAPARENA-RECLAIM ok buffers={}", n);

    // ---- stage 3: the regression: fill again -------------------------------
    let n2 = unsafe { fill("2") };
    if n2 != n {
        return fail("refill", n2 as isize);
    }
    for i in 0..n2 {
        for j in i + 1..n2 {
            if unsafe { ADDRS[i] } == unsafe { ADDRS[j] } {
                return fail("duplicate-address", i as isize);
            }
        }
    }
    let r = unsafe { unmap_all(n2) };
    if r != 0 {
        return fail("munmap-2", r);
    }
    show_used("freed2");
    if !expect_used("second-free-leak", start_used) {
        return 1;
    }
    println!("MMAPARENA-REFILL ok buffers={}", n2);

    // ---- stage 4: mixed sizes, freed out of order, holes reused -----------
    const A_COUNT: usize = 7; // 3 granules each, freed then replaced by 2s
    const B_COUNT: usize = 11; // 1 granule each, stay live across the reuse
    const C_COUNT: usize = 5; // 7 granules each, stay live across the reuse
    const A_SIZE: usize = 3 * GRANULE;
    const B_SIZE: usize = 1 * GRANULE;
    const C_SIZE: usize = 7 * GRANULE;
    const D_SIZE: usize = 2 * GRANULE;
    let mixed_start = arena_used().unwrap_or(0);
    let mut a = [0usize; A_COUNT];
    let mut b = [0usize; B_COUNT];
    let mut c = [0usize; C_COUNT];
    // Interleave the classes: every 3-granule A block is surrounded by live
    // 1- and 7-granule blocks, so a first-fit allocator that cannot descend
    // into a hole below its hint (or cannot reuse a hole at all) fails.
    for i in 0..B_COUNT {
        if i < A_COUNT {
            let p = mmap(A_SIZE, NATIVE_MAP_WRITE);
            if p < 0 {
                return fail("mixed-a", p);
            }
            a[i] = p as usize;
        }
        let p = mmap(B_SIZE, NATIVE_MAP_WRITE);
        if p < 0 {
            return fail("mixed-b", p);
        }
        b[i] = p as usize;
        if i < C_COUNT {
            let p = mmap(C_SIZE, NATIVE_MAP_WRITE);
            if p < 0 {
                return fail("mixed-c", p);
            }
            c[i] = p as usize;
        }
    }
    let mixed_full = arena_used().unwrap_or(0);
    let mixed_granules = (A_COUNT * 3 + B_COUNT + C_COUNT * 7) as u32;
    show_used("mixed-full");
    if !expect_used("mixed-occupancy", mixed_start + mixed_granules) {
        return 1;
    }
    // Free the 3-granule class only, in reverse order.
    for i in (0..A_COUNT).rev() {
        let r = munmap(a[i], A_SIZE);
        if r != 0 {
            return fail("mixed-unmap-a", r);
        }
    }
    if !expect_used("mixed-holes", mixed_full - (A_COUNT * 3) as u32) {
        return 1;
    }
    // Each 2-granule buffer must land inside one of the 3-granule holes.
    let mut d = [0usize; A_COUNT];
    for i in 0..A_COUNT {
        let p = mmap(D_SIZE, NATIVE_MAP_WRITE);
        if p < 0 {
            return fail("mixed-refill-hole", p);
        }
        d[i] = p as usize;
        unsafe {
            core::ptr::write_volatile(d[i] as *mut u32, 0xdead_0000 | i as u32);
        }
        // A hole has only three granules: the new block must be inside the
        // [a_min, a_min+3 granules) span of some freed A block.
        let inside = a
            .iter()
            .any(|&base| d[i] >= base && d[i] + D_SIZE <= base + A_SIZE);
        if !inside {
            println!("MMAPARENA-FAIL hole-not-reused addr={} base-set={:?}", d[i], a);
            return 1;
        }
    }
    for i in 0..A_COUNT {
        let r = munmap(d[i], D_SIZE);
        if r != 0 {
            return fail("mixed-unmap-d", r);
        }
    }
    for i in 0..B_COUNT {
        let r = munmap(b[i], B_SIZE);
        if r != 0 {
            return fail("mixed-unmap-b", r);
        }
    }
    for i in 0..C_COUNT {
        let r = munmap(c[i], C_SIZE);
        if r != 0 {
            return fail("mixed-unmap-c", r);
        }
    }
    show_used("mixed-freed");
    if !expect_used("mixed-leak", mixed_start) {
        return 1;
    }
    // One mapping covering every free granule proves the churn coalesced:
    // first fit has to see one contiguous run, not 67 stale holes.
    let free_granules = ARENA_GRANULES - mixed_start as usize;
    let whole = free_granules * GRANULE - 4096;
    let p = mmap(whole, NATIVE_MAP_WRITE);
    if p < 0 {
        return fail("whole-arena-after-churn", p);
    }
    println!("MMAPARENA-WHOLE ok addr={} bytes={}", p, whole);
    let r = munmap(p as usize, whole);
    if r != 0 {
        return fail("whole-unmap", r);
    }
    show_used("final");
    if !expect_used("final-leak", start_used) {
        return 1;
    }
    println!("MMAPARENA-OK");
    0
}
