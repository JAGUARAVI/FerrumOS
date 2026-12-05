//! User address spaces, argv construction, and ELF program spawning.

use crate::elf;
use crate::pmm;
use crate::sched;
use crate::vfs;
use crate::vmm;
use core::ptr;
use core::sync::atomic::{AtomicU64, Ordering};

/// Physical address of the current task's vDSO page, maintained by
/// `vdso_refresh` (the context-switch path) so `SYS_CLOCK_GETTIME` does not
/// repeat a page-table walk.  Zero for kernel/Linux tasks and before the
/// first refresh.  Native ring-3 tasks are BSP-pinned, but the value is
/// atomic because the refresh runs from the scheduler path.
static CURRENT_VDSO_PA: AtomicU64 = AtomicU64::new(0);
/// PML4 that owns `CURRENT_VDSO_PA`.  The cached page is only trusted when
/// the running task's address space still matches, so a destroyed address
/// space can never be refreshed through a stale cache entry.
static CURRENT_VDSO_PML4: AtomicU64 = AtomicU64::new(0);

pub const USER_BASE: u64 = 0x0000_0100_0000_0000; // 1 TiB, PML4 index 2
pub const USER_LIMIT: u64 = USER_BASE + 64 * 1024 * 1024;
pub const USER_STACK_TOP: u64 = USER_BASE + 0x01E0_0000; // 30 MiB
pub const USER_STACK_SIZE: u64 = 0x20_0000; // 2 MiB (Boa parser/VM recursion)
pub const USER_HEAP_LIMIT: u64 = USER_STACK_TOP - USER_STACK_SIZE - 0x1000;
pub const USER_MMAP_BASE: u64 = USER_BASE + 0x01FF_F000; // 32 MiB - 4 KiB (32 MiB window up to vDSO)

/// Native image layout (all inside the 64 MiB user window):
///
/// ```text
///   4 MiB  static ET_EXEC / static-PIE / PT_INTERP interpreter
///   8 MiB  ET_DYN executable that carries PT_INTERP
///  26 MiB  static TLS block (PT_TLS), thread pointer at its end
///  28 MiB  stack (2 MiB)
///  32 MiB  anonymous mmap arena
///  64 MiB - 8 KiB   PT_INTERP startup handoff page (RW+NX, mapped only
///                   for a dynamic executable)
///  64 MiB - 4 KiB   vDSO
/// ```
///
/// Splitting the static and dynamic executable bases lets `/bin/ld-ferrum`
/// stay a plain ET_EXEC at the historical 4 MiB load address (so the normal
/// initrd validator and mkinitrd accept it) while a dynamic executable it
/// relocates starts one image window higher.
pub const USER_IMAGE_BASE: u64 = USER_BASE + 0x0040_0000; // 4 MiB
pub const USER_DYN_BASE: u64 = USER_BASE + 0x0080_0000; // 8 MiB
pub const USER_INTERP_BASE: u64 = USER_BASE + 0x0040_0000; // 4 MiB
/// The interpreter image must end below the dynamic executable's base.
pub const USER_INTERP_LIMIT: u64 = USER_DYN_BASE;
/// Static TLS block.  Its end is the thread pointer (x86_64 variant II), so
/// the block lives at negative offsets from TP.  Bounded to 64 KiB.
pub const USER_TLS_BASE: u64 = USER_BASE + 0x01A0_0000; // 26 MiB
pub const USER_TLS_MAX: u64 = 0x1_0000;

pub const USER_MMAP_LIMIT: u64 = USER_STARTUP_BASE; // reserve startup + vDSO pages

/// Native `mmap` arena granularity.  One occupancy bit describes one 4 KiB
/// page of `[USER_MMAP_BASE, USER_MMAP_LIMIT)`.  The window is 32 MiB - 4 KiB,
/// which is exactly 8191 pages, so the bitmap tiles it with no remainder: any
/// `munmap(base, len)` whose `len` is page-rounded releases precisely the
/// pages the matching `mmap` reserved, including a single-page mapping.
///
/// A coarser (8 KiB) granule was rejected: 33,550,336 / 8192 is 4095.5, so it
/// leaves an untrackable tail and a `munmap` shorter than one granule can
/// never release its reservation without aliasing a neighbour.
pub const MMAP_GRANULE_SIZE: u64 = 4096;
/// Bits in `Task.mmap_used`: 128 words.  Only the first `MMAP_GRANULES` are
/// addressable in the current layout; the rest stay zero.
pub const MMAP_GRANULE_BITS: usize = 8192;
pub const MMAP_GRANULE_WORDS: usize = MMAP_GRANULE_BITS / 64;
/// `(USER_MMAP_LIMIT - USER_MMAP_BASE) / MMAP_GRANULE_SIZE`, exact.
pub const MMAP_GRANULES: usize = ((USER_MMAP_LIMIT - USER_MMAP_BASE) / MMAP_GRANULE_SIZE) as usize;

/// First address the bitmap describes.  `USER_MMAP_BASE` is already page
/// aligned, so the arena covers the whole window; the last granule ends
/// exactly at `USER_MMAP_LIMIT`.
pub const MMAP_ARENA_START: u64 = USER_MMAP_BASE;

/// Bitmap layout: bit `i` covers `[MMAP_ARENA_START + i*4 KiB, +4 KiB)`.
/// `MMAP_ARENA_START + MMAP_GRANULES*4 KiB == USER_MMAP_LIMIT`.
const _: () = assert!(
    MMAP_ARENA_START + (MMAP_GRANULES as u64) * MMAP_GRANULE_SIZE == USER_MMAP_LIMIT,
    "native mmap arena must tile into whole granules"
);
const _: () = assert!(MMAP_GRANULES <= MMAP_GRANULE_BITS);

/// Serializes bitmap and `mmap_next` updates.  The native mmap/munmap paths
/// are entered from BSP-pinned ring-3 tasks and can be preempted between the
/// search and the page-table update, so the reservation itself must be atomic
/// even though the PTE installation happens outside the lock.
static MMAP_ARENA_LOCK: crate::sync::IrqSpinLock = crate::sync::IrqSpinLock::new();

/// `SYS_MMAP_INFO` (108) payload: native arena occupancy for the caller's
/// address space.  Granule counts let a debug log watch for a one-way arena.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct MmapArenaInfo {
    pub version: u32,
    pub granule_size: u32,
    pub total: u32,
    pub used: u32,
    pub free: u32,
    pub reserved: u32,
    pub base: u64,
    pub limit: u64,
}

pub const MMAP_ARENA_INFO_VERSION: u32 = 1;

#[inline]
fn granule_bit(addr: u64) -> Option<usize> {
    if addr < MMAP_ARENA_START || addr >= USER_MMAP_LIMIT {
        return None;
    }
    let i = ((addr - MMAP_ARENA_START) / MMAP_GRANULE_SIZE) as usize;
    if i < MMAP_GRANULES {
        Some(i)
    } else {
        None
    }
}

#[inline]
fn granule_free(words: &[u64; MMAP_GRANULE_WORDS], i: usize) -> bool {
    words[i / 64] & (1u64 << (i % 64)) == 0
}

/// Reserve `len` bytes from the native arena and return the base address.
///
/// The length is rounded up to whole 4 KiB granules and the returned address is
/// granule-aligned, so any later `munmap` of a kernel-returned base can return
/// the exact reservation.  First fit starts at `mmap_next` (the monotone hint
/// that keeps the common grow-only case a single scan) and wraps once, so
/// freed holes below the hint are reclaimed too.  Returns `None` (ENOMEM) when
/// no run fits.
pub unsafe fn mmap_arena_alloc(t: *mut sched::Task, len: u64) -> Option<u64> {
    if t.is_null() || len == 0 {
        return None;
    }
    let needed =
        ((len + MMAP_GRANULE_SIZE - 1) / MMAP_GRANULE_SIZE) as usize;
    if needed == 0 || needed > MMAP_GRANULES {
        return None;
    }
    let _g = MMAP_ARENA_LOCK.lock();
    let words = &mut (*t).mmap_used;
    let start = granule_bit((*t).mmap_next).unwrap_or(0);
    for pass in 0..2 {
        let (from, to) = if pass == 0 {
            (start, MMAP_GRANULES)
        } else {
            (0, start)
        };
        let mut run_start = 0usize;
        let mut run = 0usize;
        for i in from..to {
            if granule_free(words, i) {
                if run == 0 {
                    run_start = i;
                }
                run += 1;
                if run == needed {
                    for j in run_start..run_start + needed {
                        words[j / 64] |= 1u64 << (j % 64);
                    }
                    let base = MMAP_ARENA_START + run_start as u64 * MMAP_GRANULE_SIZE;
                    (*t).mmap_next = base + needed as u64 * MMAP_GRANULE_SIZE;
                    return Some(base);
                }
            } else {
                run = 0;
            }
        }
    }
    None
}

/// Return `[addr, addr+len)` to the native arena.  The range is page-rounded
/// outward and every page it covers is released.  `mmap_arena_alloc` always
/// returns page-aligned bases and page-rounded lengths, and native `munmap`
/// requires page-aligned scalars, so a well-formed free releases exactly what
/// was reserved.  A caller that passes a bogus range is clamped to the arena
/// instead of corrupting the bitmap.  The hint moves down to the freed address
/// so a repeated same-size cycle reuses the same VA.
pub unsafe fn mmap_arena_release(t: *mut sched::Task, addr: u64, len: u64) -> bool {
    if t.is_null() || len == 0 {
        return false;
    }
    let Some(end_addr) = addr.checked_add(len) else {
        return false;
    };
    if end_addr > USER_MMAP_LIMIT || end_addr <= addr {
        return false;
    }
    let lo = addr.max(MMAP_ARENA_START) & !(MMAP_GRANULE_SIZE - 1);
    if lo >= end_addr {
        return false;
    }
    let start = ((lo - MMAP_ARENA_START) / MMAP_GRANULE_SIZE) as usize;
    let mut end = (((end_addr + MMAP_GRANULE_SIZE - 1) & !(MMAP_GRANULE_SIZE - 1))
        - MMAP_ARENA_START) as usize
        / MMAP_GRANULE_SIZE as usize;
    end = end.min(MMAP_GRANULES);
    if start >= end {
        return false;
    }
    let _g = MMAP_ARENA_LOCK.lock();
    let words = &mut (*t).mmap_used;
    for i in start..end {
        words[i / 64] &= !(1u64 << (i % 64));
    }
    let freed = MMAP_ARENA_START + start as u64 * MMAP_GRANULE_SIZE;
    if (*t).mmap_next > freed {
        (*t).mmap_next = freed;
    }
    true
}

/// Occupancy for the instrumentation syscall: `(used, free)` granules.
pub unsafe fn mmap_arena_usage(t: *mut sched::Task) -> (u32, u32) {
    if t.is_null() {
        return (0, MMAP_GRANULES as u32);
    }
    let _g = MMAP_ARENA_LOCK.lock();
    let mut used = 0u32;
    for w in (*t).mmap_used.iter() {
        used += w.count_ones();
    }
    let used = used.min(MMAP_GRANULES as u32);
    (used, MMAP_GRANULES as u32 - used)
}

pub const USER_FB_BASE: u64 = 0x0000_0200_0000_0000; // 2 TiB, PML4 index 4

/// Native `SYS_EXEC`/`SYS_SPAWN_LINUX` request limits.  These are also the
/// limits of the Linux `execve` string-vector reader, so a request can never
/// make the kernel allocate more than 64 * 4096 bytes of argument data.
pub const EXEC_MAX_STRINGS: usize = 64;
pub const EXEC_MAX_STRING_LEN: usize = 4096;

/// Auxiliary-vector tags published on the native initial stack.  Only the
/// standard tags a native program can meaningfully use are emitted; the
/// native ABI has no `AT_RANDOM`/`AT_HWCAP` consumer yet.  The private
/// `AT_FERRUM_LOAD_TSC` tag is a measurement hook: it is the TSC sampled at
/// the start of the spawn/exec, so a native program can report the exact
/// kernel+loader cycles before its first instruction without an extra trap.
pub const AT_NULL: u64 = 0;
pub const AT_PHDR: u64 = 3;
pub const AT_PHENT: u64 = 4;
pub const AT_PHNUM: u64 = 5;
pub const AT_PAGESZ: u64 = 6;
pub const AT_BASE: u64 = 7;
pub const AT_FLAGS: u64 = 8;
pub const AT_ENTRY: u64 = 9;
pub const AT_UID: u64 = 11;
pub const AT_EUID: u64 = 12;
pub const AT_GID: u64 = 13;
pub const AT_EGID: u64 = 14;
pub const AT_SECURE: u64 = 23;
pub const AT_FERRUM_LOAD_TSC: u64 = 0x4653_0001;
/// TSC cycles the kernel spent inside `build_native_image` (mapping, static
/// PIE relocation, TLS, interpreter mapping, auxv/stack prep).  This is the
/// clean load-work metric: it excludes scheduler wait and shell work, so a
/// static, static-PIE and PT_INTERP spawn can be compared directly.
pub const AT_FERRUM_KERNEL_CYCLES: u64 = 0x4653_0002;

/// `PT_INTERP` handoff record written at [`USER_STARTUP_BASE`] before a
/// dynamic native task is made runnable.  The native loader reads it once;
/// it is the only kernel/user contract added for dynamic linking.  The
/// loader mirrors this struct in `user/native_ld/ld.rs`; keep both and
/// `docs/SYSCALL_ABI.md` in sync.
#[repr(C)]
pub struct NativeStartup {
    /// "FERRUMDL" (little endian).
    pub magic: u64,
    pub version: u64,
    pub flags: u64,
    /// TSC sampled at the start of spawn/exec (same value as the auxv tag).
    pub load_tsc: u64,
    pub tsc_hz: u64,
    /// Absolute load bias added to every link-time vaddr of the executable.
    pub main_bias: u64,
    pub main_base: u64,
    pub main_end: u64,
    pub main_entry: u64,
    pub main_phdr: u64,
    pub main_phnum: u64,
    pub main_phentsize: u64,
    pub main_dynamic: u64,
    pub main_argc: u64,
    pub main_argv: u64,
    pub main_rsp: u64,
    pub main_brk: u64,
    pub interp_base: u64,
    pub interp_entry: u64,
    pub stack_top: u64,
    pub stack_size: u64,
    pub vdso: u64,
    /// Thread pointer installed by the kernel for the main executable's
    /// PT_TLS (0 when the executable has no TLS).
    pub tls_tp: u64,
    pub tls_size: u64,
    pub _reserved: [u64; 4],
}

pub const NATIVE_STARTUP_MAGIC: u64 = u64::from_le_bytes(*b"FERRUMDL");
pub const NATIVE_STARTUP_VERSION: u64 = 1;

/// x86_64 FS.base MSR.  `sched.rs` owns the task field and restores FS.base
/// from it on every switch; the exec path in this file must also update the
/// live MSR because the exec'd image starts before any context switch.
const MSR_FS_BASE: u32 = 0xC000_0100;

/// Read-only native vDSO page, mapped at `USER_BASE + 64 MiB - 4 KiB` in
/// every native task.  The stack ends at 30 MiB and mmap grows from 32 MiB up
/// to (but not including) this page, so neither `brk` nor `mmap` can return
/// it.  The `syscall`/`int 0x80` fast wrappers in `user/userlib.rs`
/// read pid/ppid/uptime from here without trapping.
pub const USER_VDSO_BASE: u64 = USER_BASE + 0x03FF_F000;
/// PT_INTERP handoff page, one page below the vDSO.  Mapped RW+NX only for
/// native ET_DYN executables that carry `PT_INTERP`; static programs never
/// see it.  There is no native mprotect, and the page contains no secret:
/// the loader validates the magic/version before using it.  `user/native_ld`
/// mirrors this address and the struct below.
pub const USER_STARTUP_BASE: u64 = USER_VDSO_BASE - 0x1000;
pub const VDSO_MAGIC_VERSION: u64 = 0x0000_0003_4653_5246; // "FRSF", version 3

/// Longest ring-3 extrapolation from one anchor.  A native task re-anchors
/// its page on every native syscall entry and every `SYS_CLOCK_GETTIME`; a
/// program that makes no syscall at all reaches this bound and then the
/// userlib clock takes one trap (which re-anchors) instead of freezing.  The
/// bound keeps a stale anchor from producing an unbounded forward jump.
pub const VDSO_EXTRAP_MAX_NS: u64 = 100_000_000;
/// Maximum distance the published monotonic anchor may lead the PIT clock.
/// The anchor is advanced by TSC deltas (so it keeps real time across a TCG
/// host preemption where PIT ticks are lost) but is clamped to this bound so
/// a native clock can never diverge arbitrarily from the kernel's own PIT
/// time base.  The bound is applied only when it would not move the clock
/// backwards: a monotonic clock never regresses, so the clamp holds the
/// anchor instead.
pub const VDSO_LEAD_MAX_NS: u64 = 100_000_000;
/// Bounded rate correction against the PIT reference: +/-50 %.  The TSC
/// frequency is calibrated once at boot against the PIT; under QEMU TCG the
/// host TSC rate can differ from that single sample by tens of percent, so a
/// narrow oscillator-drift bound (+/-5 %) could not correct it.  The limit is
/// still a bound, and the correction moves by at most 2 % per sample.
const VDSO_SLEW_LIMIT_PPM: i64 = 500_000;
/// Maximum correction change per sample: 2 %.
const VDSO_SLEW_STEP_PPM: i64 = 20_000;
/// Minimum interval before a re-anchor computes a new slew sample.  One PIT
/// millisecond is the quantisation floor; below this the ratio is noise.
const VDSO_SLEW_SAMPLE_NS: u64 = 250_000;
/// Minimum TSC-derived interval between opportunistic re-anchors.  Native
/// syscall entry calls `vdso_tick`; refreshing at most every 2 ms keeps the
/// extrapolation short without adding measurable per-syscall work.
const VDSO_REANCHOR_MIN_NS: u64 = 2_000_000;

/// Layout shared with `user/userlib.rs` (`NativeVdso`).  Keep the two
/// definitions and `docs/SYSCALL_ABI.md` in sync.
///
/// Version 3 keeps every version-2 field at its old offset and adds a
/// TSC-extrapolated clock: the kernel publishes a PIT/RTC-anchored pair
/// (`mono_ns_at_update`, `real_ns_at_update`) together with the TSC sample
/// they were taken at, a Q32 nanoseconds-per-TSC-tick multiplier, a bounded
/// slew multiplier and an extrapolation cap.  Ring 3 (and the native
/// `SYS_CLOCK_GETTIME`) compute `anchor + min(dt_tsc * rate * slew, cap)`,
/// so the clock has sub-millisecond resolution without a trap while the
/// anchor is re-derived from the PIT/RTC at every context switch and native
/// time/identity syscall.  The elapsed interval is scaled by the previous
/// slew, so a refresh cannot step the clock backwards; the PIT lead clamp
/// holds the anchor instead of regressing it.
///
/// `seq` is a seqlock: the writer stores an odd value before updating and an
/// even value afterwards.  Readers retry when the value changes or is odd,
/// so a context switch cannot produce a torn timestamp pair.
#[repr(C)]
pub struct Vdso {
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
    /// Raw PIT nanoseconds at the last refresh (drift reference/diagnostic).
    pub pit_ns_at_update: u64,
    /// Q32 nanoseconds per TSC tick (`(1e9 << 32) / tsc_hz`).
    pub ns_per_tsc_q32: u64,
    /// Q32 slew multiplier (`((1e6 + slew_ppm) << 32) / 1e6`).
    pub slew_q32: u64,
    /// Signed rate correction in ppm (diagnostic; `slew_q32` is authoritative).
    pub slew_ppm: i64,
    pub extrap_max_ns: u64,
    pub lead_max_ns: u64,
    /// Seqlock counter: odd while a refresh is in progress.
    pub seq: u64,
    pub _reserved: [u64; 4],
}

/// Offset of the fast-path `gettid` slot inside a v3 page.
///
/// `_reserved[3]` was zero in every v3 page ever written, so a reader can
/// treat 0 as "not published on this kernel" and fall back to `SYS_GETTID`.
/// The native tid is `Task.id` (`SYS_GETPID`/`sched::current_pid`), not the
/// Linux thread id in `Task.tid`.  No magic bump: the page remains version 3
/// and older readers are unaffected (they ignore the reserved tail).  A
/// single-threaded native process has tid == pid.
pub const VDSO_OFF_TID: usize = 18 * 8 + 3 * 8;

#[inline(always)]
fn mul_q32(value: u64, q32: u64) -> u64 {
    ((value as u128 * q32 as u128) >> 32) as u64
}

fn ns_per_tsc_q32(hz: u64) -> u64 {
    if hz < 1_000 {
        return 0;
    }
    ((1_000_000_000u128 << 32) / hz as u128) as u64
}

fn slew_q32(ppm: i64) -> u64 {
    ((((1_000_000 + ppm) as u128) << 32) / 1_000_000) as u64
}

/// Write the time fields (and, for a full publish, the identity fields) of
/// one vDSO page under the seqlock.
///
/// `min_dt_ns` skips the write when the page was refreshed too recently (the
/// syscall-entry fast path); a full publish passes 0.  `rtc_anchor` re-derives
/// the wall clock from the CMOS RTC (context switch / spawn); the cheaper
/// syscall-entry path advances it by the same TSC interval so no CMOS access
/// happens on every syscall.
///
/// The elapsed interval is always scaled by the *previous* slew, so the value
/// a ring-3 reader could have observed immediately before this write is
/// exactly the new anchor (or below it).  The lead clamp therefore cannot
/// break monotonicity: when it would, the anchor keeps the reader's value.
/// The slew is then updated for future intervals, which is how a bad boot TSC
/// calibration is corrected without ever stepping the clock backwards.
unsafe fn vdso_write(
    pa: u64,
    ident: Option<(u32, u32, u32, u32)>,
    min_dt_ns: u64,
    rtc_anchor: bool,
) -> bool {
    // `pa` is a physical page reached through the kernel identity map, so it
    // is writable even though the user PTE is read-only (CR0.WP applies to
    // the PTE actually used, and the user mapping is a different one).
    let v = pa as *mut Vdso;
    // No context switch may interleave a second writer into this seqlock;
    // without this the incoming task's refresh could run while the outgoing
    // task's fields are half written.
    let flags = crate::cpu::save_and_disable();

    let magic = ptr::read_volatile(ptr::addr_of!((*v).magic_version));
    let initialized = magic == VDSO_MAGIC_VERSION;
    if !initialized && ident.is_none() {
        // Never publish an identity-less page: spawn/exec writes identity
        // fields before the magic becomes visible.
        crate::cpu::restore_flags(flags);
        return false;
    }
    let prev_seq = ptr::read_volatile(ptr::addr_of!((*v).seq));
    if initialized && prev_seq & 1 != 0 {
        // Another writer is in flight; leave the page alone rather than
        // corrupting its seqlock.  (Interrupts are disabled here, so this is
        // a defensive check, not an expected path.)
        crate::cpu::restore_flags(flags);
        return false;
    }

    let tsc = crate::cpu::read_tsc();
    let pit_ns = crate::pit::uptime_ms().saturating_mul(1_000_000);
    let mut hz = 0u64;
    let mut q32 = 0u64;
    let mut slew_ppm = 0i64;
    let mut mono_ns = pit_ns;
    let mut real_ns;
    let mut extrap_max = VDSO_EXTRAP_MAX_NS;
    let mut lead_max = VDSO_LEAD_MAX_NS;

    if initialized {
        let prev_tsc = ptr::read_volatile(ptr::addr_of!((*v).tsc_at_update));
        let prev_mono = ptr::read_volatile(ptr::addr_of!((*v).mono_ns_at_update));
        let prev_real = ptr::read_volatile(ptr::addr_of!((*v).real_ns_at_update));
        let prev_pit = ptr::read_volatile(ptr::addr_of!((*v).pit_ns_at_update));
        let prev_slew = ptr::read_volatile(ptr::addr_of!((*v).slew_ppm));
        let prev_q32 = ptr::read_volatile(ptr::addr_of!((*v).ns_per_tsc_q32));
        let page_extrap = ptr::read_volatile(ptr::addr_of!((*v).extrap_max_ns));
        let page_lead = ptr::read_volatile(ptr::addr_of!((*v).lead_max_ns));
        if page_extrap != 0 {
            extrap_max = page_extrap;
        }
        if page_lead != 0 {
            lead_max = page_lead;
        }
        // The page's own Q32 is stable after the first publish; using it
        // avoids a 128-bit division on the syscall-entry fast path.
        let rate = if prev_q32 != 0 {
            prev_q32
        } else {
            ns_per_tsc_q32(crate::pit::tsc_hz())
        };
        let dt_ns = mul_q32(tsc.wrapping_sub(prev_tsc), rate);
        if dt_ns < min_dt_ns {
            crate::cpu::restore_flags(flags);
            return false;
        }
        slew_ppm = prev_slew;
        if dt_ns >= VDSO_SLEW_SAMPLE_NS {
            // Compare the PIT interval with the TSC interval.  A single TCG
            // host pause can starve the PIT for one sample, so the correction
            // moves by a bounded step and averages over many refreshes.
            let pit_dt = pit_ns.saturating_sub(prev_pit);
            let err = pit_dt as i64 - dt_ns as i64;
            let inst = (err.saturating_mul(1_000_000) / dt_ns as i64)
                .clamp(-VDSO_SLEW_LIMIT_PPM, VDSO_SLEW_LIMIT_PPM);
            slew_ppm = (prev_slew
                + (inst - prev_slew).clamp(-VDSO_SLEW_STEP_PPM, VDSO_SLEW_STEP_PPM))
                .clamp(-VDSO_SLEW_LIMIT_PPM, VDSO_SLEW_LIMIT_PPM);
        }
        // Elapsed value uses the slew the reader used, not the new one.
        let advance = mul_q32(dt_ns, slew_q32(prev_slew));
        mono_ns = prev_mono.saturating_add(advance);
        let cap = pit_ns.saturating_add(lead_max);
        if mono_ns > cap && cap >= prev_mono {
            mono_ns = cap;
        }
        // The most a reader could have shown is `prev_mono + min(advance,
        // extrap_max)`; never publish less than that.
        let floor = prev_mono.saturating_add(advance.min(extrap_max));
        if mono_ns < floor {
            mono_ns = floor;
        }
        if mono_ns < pit_ns {
            mono_ns = pit_ns;
        }
        if rtc_anchor {
            real_ns = crate::rtc::unix_ms().saturating_mul(1_000_000);
        } else {
            real_ns = prev_real.saturating_add(advance);
        }
    } else {
        // First publish: identity fields and the nominal rate are written.
        real_ns = crate::rtc::unix_ms().saturating_mul(1_000_000);
    }

    if ident.is_some() {
        // Full publish/context-switch refresh also republishes the rate.
        hz = crate::pit::tsc_hz();
        q32 = ns_per_tsc_q32(hz);
    }

    // Seqlock: odd while fields are in flight.  x86 stores are ordered; the
    // fences keep the compiler from moving loads/stores across the markers.
    ptr::write_volatile(ptr::addr_of_mut!((*v).seq), prev_seq.wrapping_add(1));
    core::sync::atomic::fence(core::sync::atomic::Ordering::Release);
    if let Some((pid, ppid, uid, gid)) = ident {
        ptr::write_volatile(ptr::addr_of_mut!((*v).pid), pid);
        ptr::write_volatile(ptr::addr_of_mut!((*v).ppid), ppid);
        ptr::write_volatile(ptr::addr_of_mut!((*v).uid), uid);
        ptr::write_volatile(ptr::addr_of_mut!((*v).gid), gid);
        // The native tid lives in `_reserved[3]` and is published by
        // `vdso_fill`, which knows the *target* pid; this writer runs from
        // the context-switch path where `current()` is the page owner.
        ptr::write_volatile(ptr::addr_of_mut!((*v).ticks), crate::pit::ticks());
        ptr::write_volatile(ptr::addr_of_mut!((*v).tsc_hz), hz);
        ptr::write_volatile(ptr::addr_of_mut!((*v).ns_per_tsc_q32), q32);
        ptr::write_volatile(ptr::addr_of_mut!((*v).extrap_max_ns), extrap_max);
        ptr::write_volatile(ptr::addr_of_mut!((*v).lead_max_ns), lead_max);
        if !initialized {
            for i in 0..3 {
                ptr::write_volatile(&mut (*v)._reserved[i], 0);
            }
        }
    }
    ptr::write_volatile(ptr::addr_of_mut!((*v).uptime_ms), pit_ns / 1_000_000);
    ptr::write_volatile(ptr::addr_of_mut!((*v).tsc_at_update), tsc);
    ptr::write_volatile(ptr::addr_of_mut!((*v).mono_ns_at_update), mono_ns);
    ptr::write_volatile(ptr::addr_of_mut!((*v).real_ns_at_update), real_ns);
    ptr::write_volatile(ptr::addr_of_mut!((*v).pit_ns_at_update), pit_ns);
    ptr::write_volatile(ptr::addr_of_mut!((*v).slew_q32), slew_q32(slew_ppm));
    ptr::write_volatile(ptr::addr_of_mut!((*v).slew_ppm), slew_ppm);
    core::sync::atomic::fence(core::sync::atomic::Ordering::Release);
    ptr::write_volatile(ptr::addr_of_mut!((*v).seq), prev_seq.wrapping_add(2));
    if ident.is_some() {
        // Publish the magic last: a page observed with magic 0 (spawn racing
        // the first context switch) makes userland fall back to the trap.
        ptr::write_volatile(ptr::addr_of_mut!((*v).magic_version), VDSO_MAGIC_VERSION);
    }
    crate::cpu::restore_flags(flags);
    true
}

unsafe fn vdso_fill(pa: u64, pid: u32, ppid: u32, uid: u32, gid: u32) {
    vdso_write(pa, Some((pid, ppid, uid, gid)), 0, true);
    // The generic writer keeps the seqlock; publish the native tid under the
    // same discipline, from the *target* task (see `vdso_native_tid`).
    let v = pa as *mut Vdso;
    let seq = ptr::read_volatile(ptr::addr_of!((*v).seq));
    ptr::write_volatile(ptr::addr_of_mut!((*v).seq), seq.wrapping_add(1));
    core::sync::atomic::fence(core::sync::atomic::Ordering::Release);
    ptr::write_volatile(
        ptr::addr_of_mut!((*v)._reserved[3]),
        vdso_native_tid(pid),
    );
    core::sync::atomic::fence(core::sync::atomic::Ordering::Release);
    ptr::write_volatile(ptr::addr_of_mut!((*v).seq), seq.wrapping_add(2));
}

/// Native `gettid` value for a task: `Task.id`, the unique task slot the
/// native `SYS_GETPID`/`SYS_GETTID` table returns.  `publish_vdso` runs while
/// the *parent* is still current (spawn builds the child's page before the
/// first switch), so the value must come from the pid argument, never from
/// `sched::current_pid()`.
unsafe fn vdso_native_tid(pid: u32) -> u64 {
    match sched::task_mut(pid) {
        Some(t) if (*t).used != 0 => (*t).id as u64,
        _ => pid as u64,
    }
}

/// Physical address of the current native task's vDSO page, from the
/// switch-time cache when it still belongs to the current address space.
unsafe fn current_vdso_pa() -> Option<u64> {
    let t = sched::current();
    if t.is_null() || (*t).user == 0 || (*t).abi != 0 {
        return None;
    }
    // Main's Phase 0 caches the page in the task so a context switch does
    // not walk the page tables; trust it only for the current address space.
    if (*t).vdso_pa != 0 {
        return Some((*t).vdso_pa);
    }
    let cached = CURRENT_VDSO_PA.load(Ordering::Relaxed);
    if cached != 0 && CURRENT_VDSO_PML4.load(Ordering::Relaxed) == (*t).pml4 {
        (*t).vdso_pa = cached;
        return Some(cached);
    }
    let pa = vmm::translate((*t).pml4, USER_VDSO_BASE)? & !0xfff;
    (*t).vdso_pa = pa;
    Some(pa)
}

/// Cheap opportunistic re-anchor for the current native task.  Called from
/// `SYS_CLOCK_GETTIME` and the native time/identity syscalls
/// (`SYS_GETPID`/`SYS_GETPPID`/`SYS_UPTIME`/`SYS_TICKS`); hot read/write/poll
/// paths do not pay the check.  A ring-3-only program that reaches the
/// extrapolation cap takes one clock trap, which also lands here.  No
/// page-table walk and no CMOS access on the common path.
pub fn vdso_tick() {
    unsafe {
        if let Some(pa) = current_vdso_pa() {
            vdso_write(pa, None, VDSO_REANCHOR_MIN_NS, false);
        }
    }
}

/// Extrapolate a v3 clock in kernel context.  Used by native
/// `SYS_CLOCK_GETTIME` so the trap path and the ring-3 path share one time
/// base (the probe compares them).  Returns `None` for a task without a v3
/// page, letting the caller fall back to the raw PIT/RTC value.
pub unsafe fn vdso_clock_ns(clockid: u64) -> Option<u64> {
    if clockid > 1 {
        return None;
    }
    // Re-anchor before reading: the trap exists to give a fresh value even
    // when ring 3 has exhausted its extrapolation window.
    vdso_tick();
    let pa = current_vdso_pa()?;
    let v = pa as *const Vdso;
    if ptr::read_volatile(ptr::addr_of!((*v).magic_version)) != VDSO_MAGIC_VERSION {
        return None;
    }
    for _ in 0..4 {
        let s1 = ptr::read_volatile(ptr::addr_of!((*v).seq));
        if s1 & 1 != 0 {
            continue;
        }
        let anchor = match clockid {
            0 => ptr::read_volatile(ptr::addr_of!((*v).real_ns_at_update)),
            _ => ptr::read_volatile(ptr::addr_of!((*v).mono_ns_at_update)),
        };
        let tsc0 = ptr::read_volatile(ptr::addr_of!((*v).tsc_at_update));
        let rate = ptr::read_volatile(ptr::addr_of!((*v).ns_per_tsc_q32));
        let slew = ptr::read_volatile(ptr::addr_of!((*v).slew_q32));
        let cap = ptr::read_volatile(ptr::addr_of!((*v).extrap_max_ns));
        let s2 = ptr::read_volatile(ptr::addr_of!((*v).seq));
        if s1 != s2 {
            continue;
        }
        let dt = crate::cpu::read_tsc().wrapping_sub(tsc0);
        let ns = mul_q32(mul_q32(dt, rate), slew).min(cap);
        return Some(anchor.saturating_add(ns));
    }
    None
}

/// Refresh the current native task's vDSO fields.  Called from the context
/// switch path (`linux::set_kernel_stack`, after `sched::CURRENT` is
/// updated); no-op for kernel and Linux tasks.
///
/// The physical page is resolved from the task's own page tables on every
/// switch (the cached address is only trusted for the same PML4), so a pid
/// slot reused by a new process can never refresh the old page.
pub fn vdso_refresh() {
    unsafe {
        let t = sched::current();
        if t.is_null() || (*t).user == 0 || (*t).abi != 0 {
            CURRENT_VDSO_PA.store(0, Ordering::Relaxed);
            return;
        }
        let Some(pa) = current_vdso_pa() else {
            CURRENT_VDSO_PA.store(0, Ordering::Relaxed);
            return;
        };
        CURRENT_VDSO_PA.store(pa, Ordering::Relaxed);
        CURRENT_VDSO_PML4.store((*t).pml4, Ordering::Relaxed);
        let euid = (*t).cred.euid;
        let egid = (*t).cred.egid;
        let ident = if euid != (*t).vdso_uid || egid != (*t).vdso_gid {
            Some(((*t).id, (*t).parent, euid, egid))
        } else {
            None
        };
        vdso_write(pa, ident, 0, true);
        (*t).vdso_uid = euid;
        (*t).vdso_gid = egid;
        (*t).vdso_mono_ms = crate::pit::uptime_ms();
        (*t).vdso_real_ms = crate::rtc::unix_ms();
    }
}

/// Reserve and map the vDSO page read-only; returns its physical address.
unsafe fn map_vdso(pml4: u64) -> Result<u64, i32> {
    map_range(pml4, USER_VDSO_BASE, 4096, false, false)?;
    match vmm::translate(pml4, USER_VDSO_BASE) {
        Some(pa) => Ok(pa & !0xfff),
        None => Err(ENOMEM),
    }
}

/// Fill the freshly mapped page before the new task is published.  If a
/// preempting timer lets the child run first, its `magic_version` is still
/// zero and the userlib wrappers fall back to the trap syscall until the
/// next refresh writes the real values.  Public so the native fork path can
/// publish the child's fresh vDSO page (the identity fields differ from the
/// parent's).
pub unsafe fn publish_vdso(pid: u32, pa: u64, ppid: u32) {
    let (uid, gid) = match sched::task_mut(pid) {
        Some(t) => ((*t).cred.euid, (*t).cred.egid),
        None => (0, 0),
    };
    let pa = pa & !0xfff;
    if sched::current_pid() == pid {
        CURRENT_VDSO_PA.store(pa, Ordering::Relaxed);
        if let Some(t) = sched::task_mut(pid) {
            CURRENT_VDSO_PML4.store((*t).pml4, Ordering::Relaxed);
        }
    }
    vdso_fill(pa, pid, ppid, uid, gid);
    if let Some(t) = sched::task_mut(pid) {
        (*t).vdso_pa = pa;
        (*t).vdso_uid = uid;
        (*t).vdso_gid = gid;
        (*t).vdso_mono_ms = crate::pit::uptime_ms();
        (*t).vdso_real_ms = crate::rtc::unix_ms();
    }
}

pub const EFAULT: i32 = -5;
pub const ENOENT: i32 = -3;
pub const ENOMEM: i32 = -2;
pub const EINVAL: i32 = -1;
pub const EIO: i32 = -74;
pub const ENOEXEC: i32 = -8;

fn page_mask() -> u64 {
    0x000F_FFFF_FFFF_F000
}

pub unsafe fn new_address_space() -> Option<u64> {
    let pml4 = pmm::alloc_zeroed_page()?;
    let src = &*(vmm::phys_to_virt(vmm::kernel_pml4_phys()) as *const vmm::PageTable);
    let dst = &mut *(vmm::phys_to_virt(pml4) as *mut vmm::PageTable);
    for i in 0..512 {
        dst.entries[i] = src.entries[i];
    }
    Some(pml4)
}

pub unsafe fn map_range(
    pml4: u64,
    va: u64,
    size: u64,
    writable: bool,
    exec: bool,
) -> Result<(), i32> {
    if va < USER_BASE || va.checked_add(size).map_or(true, |e| e > USER_LIMIT) {
        return Err(EINVAL);
    }
    let start = va & !0xfff;
    let end = (va + size + 0xfff) & !0xfff;
    let mut p = start;
    while p < end {
        let pa = pmm::alloc_zeroed_page().ok_or(ENOMEM)?;
        let mut flags = vmm::PRESENT | vmm::USER | vmm::NX;
        if writable {
            flags |= vmm::WRITE;
        }
        if exec {
            flags &= !vmm::NX;
        }
        if !vmm::map_page(pml4, p, pa, flags, || pmm::alloc_zeroed_page()) {
            pmm::free_page(pa);
            return Err(ENOMEM);
        }
        p += 4096;
    }
    Ok(())
}

pub unsafe fn copy_to_user(pml4: u64, va: u64, data: &[u8]) -> Result<(), i32> {
    let mut done = 0usize;
    while done < data.len() {
        let cur = va.checked_add(done as u64).ok_or(EFAULT)?;
        if cur < USER_BASE || cur >= USER_LIMIT {
            return Err(EFAULT);
        }
        let page = cur & !0xfff;
        let Some(pte) = vmm::leaf_pte_ptr(pml4, page) else {
            return Err(EFAULT);
        };
        let mut e = *pte;
        if e & vmm::PRESENT == 0 {
            if e & vmm::ZERO == 0 || !vmm::materialize_zero_page(pte, page) {
                return Err(EFAULT);
            }
            e = *pte;
        }
        // A native `fork` leaves the parent's writable pages read-only COW.
        // A kernel copy into such a page (a syscall result written to the
        // user stack, a signal frame) must give this address space its own
        // copy instead of writing through to the other process.
        if e & vmm::COW != 0 && e & vmm::SHARED == 0 {
            if !vmm::break_cow_page(pml4, page) {
                return Err(EFAULT);
            }
            e = *pte;
        }
        if e & vmm::PRESENT == 0 || e & vmm::USER == 0 || e & vmm::WRITE == 0 {
            return Err(EFAULT);
        }
        let in_page = (cur & 0xfff) as usize;
        let n = (4096 - in_page).min(data.len() - done);
        let pa = (e & page_mask()) | in_page as u64;
        ptr::copy_nonoverlapping(data.as_ptr().add(done), pa as *mut u8, n);
        done += n;
    }
    Ok(())
}

pub unsafe fn read_user(pml4: u64, va: u64, out: &mut [u8]) -> Result<(), i32> {
    let mut done = 0usize;
    while done < out.len() {
        let cur = va.checked_add(done as u64).ok_or(EFAULT)?;
        if cur < USER_BASE || cur >= USER_LIMIT {
            return Err(EFAULT);
        }
        let page = cur & !0xfff;
        let Some(pte) = vmm::leaf_pte_ptr(pml4, page) else {
            return Err(EFAULT);
        };
        let mut e = *pte;
        if e & vmm::PRESENT == 0 {
            if e & vmm::ZERO == 0 || !vmm::materialize_zero_page(pte, page) {
                return Err(EFAULT);
            }
            e = *pte;
        }
        if e & vmm::USER == 0 {
            return Err(EFAULT);
        }
        let in_page = (cur & 0xfff) as usize;
        let n = (4096 - in_page).min(out.len() - done);
        let pa = (e & page_mask()) | in_page as u64;
        ptr::copy_nonoverlapping(pa as *const u8, out.as_mut_ptr().add(done), n);
        done += n;
    }
    Ok(())
}

/// Maximum native path text, in bytes, that one syscall argument may carry.
///
/// This used to be 128, which was smaller than a single legal path component
/// (255 bytes) plus a directory prefix, so no user program could ever open a
/// long FFS2 name even after the VFS learned to store it.  The bound is
/// `vfs::PATH_MAX` (512) because that is the documented on-disk/filesystem
/// path ceiling: `resolve_walk` rejects anything longer with `ENAMETOOLONG`
/// rather than truncating.  The buffer costs 512 bytes of one syscall frame
/// on a 64 KiB kernel stack.
pub const PATH_BUF: usize = 512;

pub unsafe fn read_user_path(pml4: u64, va: u64, len: usize) -> Result<[u8; PATH_BUF], i32> {
    if len == 0 || len >= PATH_BUF {
        return Err(EINVAL);
    }
    // Only the prefix is used by every caller (`&pathbuf[..len]`), so do not
    // zero the whole 512-byte array: under TCG LLVM's out-of-line `memset`
    // costs more than the copy it is guarding.  The unused tail is written as
    // zero anyway (the array must be fully initialised to be returned as
    // `[u8; PATH_BUF]`), but in one unrolled pass without the `memset` call.
    let mut buf = [0u8; PATH_BUF];
    read_user(pml4, va, &mut buf[..len])?;
    if buf[..len].contains(&0) {
        return Err(EINVAL);
    }
    Ok(buf)
}

unsafe fn free_user_tree(pml4: u64, idx: usize, free_leaves: bool) {
    let mask = page_mask();
    let pml4_ptr = vmm::phys_to_virt(pml4) as *mut vmm::PageTable;
    let pml4e = (*pml4_ptr).entries[idx];
    if pml4e & vmm::PRESENT == 0 {
        return;
    }
    let pdpt = vmm::phys_to_virt(pml4e & mask) as *mut vmm::PageTable;
    for i in 0..512 {
        let pdpte = (*pdpt).entries[i];
        if pdpte & vmm::PRESENT == 0 {
            continue;
        }
        let pd = vmm::phys_to_virt(pdpte & mask) as *mut vmm::PageTable;
        for j in 0..512 {
            let pde = (*pd).entries[j];
            if pde & vmm::PRESENT == 0 {
                continue;
            }
            let pt = vmm::phys_to_virt(pde & mask) as *mut vmm::PageTable;
            for k in 0..512 {
                let pte = (*pt).entries[k];
                if pte & vmm::PRESENT != 0 {
                    // `SHARED` leaves belong to a memfd, the file page cache
                    // or a DRM dumb buffer.  Their object owns the page; the
                    // address space only owns the PTE.
                    if free_leaves {
                        let pa = pte & mask;
                        if pte & vmm::CACHE != 0 {
                            // One page-cache mapping reference, shared with
                            // every other mapping of the same file page.
                            crate::vfs::pagecache_put(pa);
                        } else if pte & (vmm::SHARED | vmm::REF) == 0 {
                            // Native fork shares private pages: COW
                            // (writable) and COW_RO (read-only) leaves hold
                            // one frame reference each and are freed only by
                            // the last mapping.
                            if pte & (vmm::COW | vmm::COW_RO) != 0 {
                                if crate::frame::ref_drop(pa) {
                                    pmm::free_page(pa);
                                }
                            } else {
                                pmm::free_page(pa);
                            }
                        }
                    }
                    (*pt).entries[k] = 0;
                }
            }
            pmm::free_page(pde & mask);
        }
        pmm::free_page(pdpte & mask);
    }
    pmm::free_page(pml4e & mask);
    (*pml4_ptr).entries[idx] = 0;
}

pub unsafe fn destroy_address_space(pml4: u64) {
    // Stop any syscall-entry re-anchor from touching a page this address
    // space is about to free.
    if CURRENT_VDSO_PML4.load(Ordering::Relaxed) == pml4 {
        CURRENT_VDSO_PA.store(0, Ordering::Relaxed);
        CURRENT_VDSO_PML4.store(0, Ordering::Relaxed);
    }
    // Native registered poll sets are owned by the address space, so task
    // exit and `exec` (which destroys the old space) release them here.
    crate::syscall::native_pollset_release_space(pml4);
    let base_idx = ((USER_BASE >> 39) & 0x1ff) as usize;
    let fb_idx = ((USER_FB_BASE >> 39) & 0x1ff) as usize;
    free_user_tree(pml4, base_idx, true);
    // Framebuffer mappings are device memory and must not return to the PMM.
    free_user_tree(pml4, fb_idx, false);
    // Drop object-level references for mappings whose pages the tree walker
    // deliberately kept: a memfd keeps its pages while mappings exist, and a
    // DRM dumb buffer owns its pages until DESTROY_DUMB.
    crate::drm::release_pml4(pml4);
    crate::memfd::unmap_space(pml4);
    pmm::free_page(pml4);
}

/// Map physical device memory into a user address space. Leaf pages are not
/// owned by the process and are never freed by destroy_address_space.
pub unsafe fn map_phys_range(pml4: u64, va: u64, pa: u64, size: u64) -> Result<(), i32> {
    let start = va & !0xfff;
    let end = (va + size + 0xfff) & !0xfff;
    let mut off = 0;
    while start + off < end {
        // PCD: a linear framebuffer is scanned out by the display engine, not
        // read through the CPU cache.  The kernel console maps its own view
        // uncached for the same reason; a write-back user alias could leave
        // the last pixels in cache and the screen a frame behind.
        if !vmm::map_page(
            pml4,
            start + off,
            (pa & !0xfff) + off,
            vmm::PRESENT | vmm::USER | vmm::WRITE | vmm::PCD | vmm::NX,
            || pmm::alloc_zeroed_page(),
        ) {
            return Err(ENOMEM);
        }
        off += 4096;
    }
    Ok(())
}

fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// A loaded native ELF image plus the initial user stack and vDSO page.
/// `spawn_env` publishes it into a new task; `exec_current` installs it into
/// the calling task in place.
pub struct NativeImage {
    pub pml4: u64,
    pub entry: u64,
    pub rsp: u64,
    pub brk: u64,
    pub vdso_pa: u64,
    pub argc: u64,
    pub argv_base: u64,
    /// x86_64 variant-II thread pointer for the executable's PT_TLS (0 when
    /// the image has no TLS).  Installed in the task with `sched::set_fs_base`
    /// and, on the exec path where the task is already running, the live
    /// FS.base MSR too.
    pub tls_tp: u64,
    pub tls_size: u64,
    pub load_tsc: u64,
}

/// Copy an executable from the VFS into a kernel heap buffer.  Files may live
/// in the initrd (a contiguous slice) or on FerrumFS (block-backed).
unsafe fn read_image_file(path: &str) -> Result<alloc::vec::Vec<u8>, i32> {
    let idx = match vfs::lookup_result(path) {
        Ok(i) => i,
        Err(crate::mount::Error::Access) => return Err(-13),
        Err(crate::mount::Error::Perm) => return Err(-1),
        Err(_) => return Err(ENOENT),
    };
    if vfs::is_dir(idx) {
        return Err(EINVAL);
    }
    if let Err(e) = vfs::check_exec(idx) {
        return Err(match e {
            crate::mount::Error::Access => -13,
            crate::mount::Error::Perm => -1,
            _ => -13,
        });
    }
    let mut file: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
    let size = vfs::size(idx) as usize;
    if size == 0 || size > 16 * 1024 * 1024 {
        return Err(ENOEXEC);
    }
    // A user can spawn/exec a large image while the PMM is nearly exhausted;
    // surface ENOMEM instead of letting the infallible allocator panic.
    if file.try_reserve_exact(size).is_err() {
        return Err(ENOMEM);
    }
    file.resize(size, 0);
    let mut got = 0usize;
    while got < size {
        match vfs::read_at(idx, got as u64, &mut file[got..]) {
            Ok(0) => break,
            Ok(n) => got += n,
            Err(_) => return Err(EIO),
        }
    }
    if got != size {
        return Err(EIO);
    }
    Ok(file)
}

/// Build the native initial stack.  The layout is
///
/// ```text
/// [argc][argv0..argvN-1][NULL][envp0..envpM-1][NULL][auxv pairs][strings...]
/// ```
///
/// This is the historical argc/argv layout plus an envp vector between the
/// argv NULL terminator and the strings.  Old binaries that only walk argv
/// keep working because they stop at the first NULL; `env_get` in
/// `user/userlib.rs` starts after that NULL.  The auxv pairs sit between the
/// envp NULL terminator and the strings, so the old envp scan stops before
/// them; `user_enter` never needs to know they exist.
unsafe fn build_native_stack(
    pml4: u64,
    argv: &[&[u8]],
    envp: &[&[u8]],
    auxv: &[u64],
) -> Result<(u64, u64, u64), i32> {
    let stack_bottom = USER_STACK_TOP - USER_STACK_SIZE;
    let argc = argv.len().min(EXEC_MAX_STRINGS);
    let envc = envp.len().min(EXEC_MAX_STRINGS);
    let mut argv_ptrs = [0u64; EXEC_MAX_STRINGS];
    let mut env_ptrs = [0u64; EXEC_MAX_STRINGS];
    let mut sp = USER_STACK_TOP - 0x200;

    for i in (0..envc).rev() {
        let bytes = envp[i];
        if bytes.len() > EXEC_MAX_STRING_LEN {
            return Err(EINVAL);
        }
        sp = match sp.checked_sub(bytes.len() as u64 + 1) {
            Some(v) => v,
            None => return Err(EINVAL),
        };
        if sp < stack_bottom {
            return Err(EINVAL);
        }
        copy_to_user(pml4, sp, bytes)?;
        copy_to_user(pml4, sp + bytes.len() as u64, &[0u8; 1])?;
        env_ptrs[i] = sp;
    }
    for i in (0..argc).rev() {
        let bytes = argv[i];
        if bytes.len() > EXEC_MAX_STRING_LEN {
            return Err(EINVAL);
        }
        sp = match sp.checked_sub(bytes.len() as u64 + 1) {
            Some(v) => v,
            None => return Err(EINVAL),
        };
        if sp < stack_bottom {
            return Err(EINVAL);
        }
        copy_to_user(pml4, sp, bytes)?;
        copy_to_user(pml4, sp + bytes.len() as u64, &[0u8; 1])?;
        argv_ptrs[i] = sp;
    }

    sp &= !15u64;
    if auxv.len() % 2 != 0 {
        return Err(EINVAL);
    }
    let aux_bytes = (auxv.len() * 8) as u64;
    sp = match sp.checked_sub(aux_bytes) {
        Some(v) => v,
        None => return Err(EINVAL),
    };
    if sp < stack_bottom {
        return Err(EINVAL);
    }
    for (i, v) in auxv.iter().enumerate() {
        copy_to_user(pml4, sp + (i * 8) as u64, &v.to_le_bytes())?;
    }

    let zero8 = [0u8; 8];
    sp -= 8;
    copy_to_user(pml4, sp, &zero8)?; // envp NULL terminator
    for i in (0..envc).rev() {
        sp -= 8;
        copy_to_user(pml4, sp, &env_ptrs[i].to_le_bytes())?;
    }
    let mut argv_base = sp;
    sp -= 8;
    copy_to_user(pml4, sp, &zero8)?; // argv NULL terminator
    for i in (0..argc).rev() {
        sp -= 8;
        copy_to_user(pml4, sp, &argv_ptrs[i].to_le_bytes())?;
        argv_base = sp;
    }
    sp -= 8;
    copy_to_user(pml4, sp, &(argc as u64).to_le_bytes())?;
    Ok((sp, argv_base, argc as u64))
}

/// Build the auxv pairs for a native initial stack.  Returns the flattened
/// tag/value list (always terminated by AT_NULL/0).
fn native_auxv(
    loaded: &elf::Loaded,
    interp_base: u64,
    load_tsc: u64,
    kernel_cycles: u64,
    ids: (u32, u32, u32, u32, bool),
) -> ([u64; 32], usize) {
    let mut a = [0u64; 32];
    let mut n = 0usize;
    let mut push = |tag: u64, val: u64| {
        if n + 2 <= a.len() {
            a[n] = tag;
            a[n + 1] = val;
            n += 2;
        }
    };
    push(AT_PAGESZ, 4096);
    if loaded.phdr != 0 {
        push(AT_PHDR, loaded.phdr);
        push(AT_PHENT, loaded.phentsize as u64);
        push(AT_PHNUM, loaded.phnum as u64);
    }
    push(AT_BASE, interp_base);
    push(AT_ENTRY, loaded.entry);
    push(AT_FLAGS, 0);
    push(AT_UID, ids.0 as u64);
    push(AT_EUID, ids.1 as u64);
    push(AT_GID, ids.2 as u64);
    push(AT_EGID, ids.3 as u64);
    push(AT_SECURE, ids.4 as u64);
    push(AT_FERRUM_LOAD_TSC, load_tsc);
    push(AT_FERRUM_KERNEL_CYCLES, kernel_cycles);
    push(AT_NULL, 0);
    (a, n)
}

/// Map and initialise the executable's static TLS block.  x86_64 variant II:
/// the thread pointer points at the *start of a TCB* that follows the block,
/// so a variable whose link-time TLS offset is `o` lives at `TP - size + o`.
/// Returns `(tp, size)`; pages are zero-filled by `map_range`, and only the
/// PT_TLS initialisation image is copied over the block's first `filesz`
/// bytes.
///
/// The TCB page at `TP` must be mapped *and* publish the thread pointer in its
/// first word, not just contain the data block.  Compilers routinely
/// materialise the thread pointer with `mov %fs:0, %reg` and then add a
/// negative `@TPOFF`; clang's large code model does exactly that, while the
/// in-tree Rust runtime only ever emitted the single-instruction
/// `fs:[sym@TPOFF]` form.  Leaving `TP` unmapped made the first TLS access of
/// any other producer fault at `CR2 == TP`, and leaving `%fs:0` zero made it
/// fault at `CR2 == -TPOFF`.  The page is zeroed RW+NX apart from the
/// self-pointer; no other TCB fields are defined by this ABI.
unsafe fn map_tls(
    pml4: u64,
    tls: &elf::TlsInfo,
    file: &[u8],
) -> Result<(u64, u64), i32> {
    let align = tls.align.max(1);
    let block = (tls.memsz as u64 + align - 1) & !(align - 1);
    if block == 0 || block > USER_TLS_MAX - 0x1000 {
        return Err(ENOEXEC);
    }
    // Data pages plus one TCB page.  TP is page aligned (and therefore
    // aligned for every PT_TLS alignment up to 4096) and sits at the start of
    // the final page, so both `TP - block .. TP` and `TP .. TP + 0x1000` are
    // mapped.
    let data = (block + 0xfff) & !0xfff;
    let span = data + 0x1000;
    if span > USER_TLS_MAX {
        return Err(ENOEXEC);
    }
    map_range(pml4, USER_TLS_BASE, span, true, false)?;
    let tp = USER_TLS_BASE + data;
    let block_start = tp - block;
    // The first word of the TCB is the thread pointer itself (glibc's
    // `tcbhead_t.tcb`).  Compilers that materialise the thread pointer with
    // `mov %fs:0, %reg` and then add a negative `@TPOFF` -- clang's large code
    // model does exactly that -- read this slot, so a zero here sends the
    // access to address -offset instead of the TLS block.
    copy_to_user(pml4, tp, &tp.to_le_bytes())?;
    if tls.filesz != 0 {
        let bytes = file
            .get(tls.offset..tls.offset + tls.filesz)
            .ok_or(ENOEXEC)?;
        copy_to_user(pml4, block_start, bytes)?;
    }
    if block_start < USER_TLS_BASE || tp > USER_TLS_BASE + USER_TLS_MAX {
        return Err(ENOEXEC);
    }
    Ok((tp, block))
}

/// Write the PT_INTERP handoff page.  The page is writable only while it is
/// being filled; there is no mprotect in the native ABI, so it stays RW+NX.
/// Nothing security-sensitive lives there.
unsafe fn publish_startup(
    pml4: u64,
    loaded: &elf::Loaded,
    interp: &elf::Loaded,
    rsp: u64,
    argc: u64,
    argv_base: u64,
    tls_tp: u64,
    tls_size: u64,
    load_tsc: u64,
) -> Result<(), i32> {
    map_range(pml4, USER_STARTUP_BASE, 4096, true, false)?;
    let s = NativeStartup {
        magic: NATIVE_STARTUP_MAGIC,
        version: NATIVE_STARTUP_VERSION,
        flags: 0,
        load_tsc,
        tsc_hz: crate::pit::tsc_hz(),
        main_bias: loaded.bias,
        main_base: loaded.image_base,
        main_end: loaded.image_end,
        main_entry: loaded.entry,
        main_phdr: loaded.phdr,
        main_phnum: loaded.phnum as u64,
        main_phentsize: loaded.phentsize as u64,
        main_dynamic: loaded.dynamic,
        main_argc: argc,
        main_argv: argv_base,
        main_rsp: rsp,
        main_brk: loaded.brk,
        interp_base: interp.image_base,
        interp_entry: interp.entry,
        stack_top: USER_STACK_TOP,
        stack_size: USER_STACK_SIZE,
        vdso: USER_VDSO_BASE,
        tls_tp,
        tls_size,
        _reserved: [0; 4],
    };
    let bytes = core::slice::from_raw_parts(
        &s as *const NativeStartup as *const u8,
        core::mem::size_of::<NativeStartup>(),
    );
    copy_to_user(pml4, USER_STARTUP_BASE, bytes)
}

/// Load a native ET_EXEC into a fresh native address space using the same
/// rules as `spawn`.  No task state is changed and no old address space is
/// touched; the caller owns `NativeImage::pml4` on success and must destroy
/// it if it decides not to install it.
pub unsafe fn build_native_image(
    file: &[u8],
    path: &str,
    argv: &[&[u8]],
    envp: &[&[u8]],
    aux_ids: (u32, u32, u32, u32, bool),
) -> Result<NativeImage, i32> {
    let pml4 = new_address_space().ok_or(ENOMEM)?;
    let load_tsc = crate::cpu::read_tsc();
    let loaded = match elf::load_image(pml4, file, USER_IMAGE_BASE, USER_DYN_BASE) {
        Ok(l) => l,
        Err(e) => {
            destroy_address_space(pml4);
            return Err(e);
        }
    };
    if loaded.image_base < USER_IMAGE_BASE || loaded.image_end > USER_TLS_BASE {
        destroy_address_space(pml4);
        return Err(ENOEXEC);
    }
    let stack_bottom = USER_STACK_TOP - USER_STACK_SIZE;
    // Demand-zero stack: the initial argv/envp publish materialises the top
    // pages through `copy_to_user`; the rest fault in on use.  This keeps
    // spawn cheap and, more importantly, means a forked child does not clone
    // 512 already-present zero pages the program has never touched.
    if !vmm::map_zero_range(pml4, stack_bottom, USER_STACK_SIZE, true, false) {
        destroy_address_space(pml4);
        return Err(ENOMEM);
    }
    let vdso_pa = match map_vdso(pml4) {
        Ok(pa) => pa,
        Err(e) => {
            destroy_address_space(pml4);
            return Err(e);
        }
    };
    let (tls_tp, tls_size) = match loaded.tls {
        Some(ref t) => match map_tls(pml4, t, file) {
            Ok(v) => v,
            Err(e) => {
                destroy_address_space(pml4);
                return Err(e);
            }
        },
        None => (0, 0),
    };

    // PT_INTERP: map the native loader at its fixed static base and hand
    // control to it.  The kernel must NOT relocate the executable in this
    // case: the loader owns the dynamic process's relocation table.
    let mut entry = loaded.entry;
    let mut interp_loaded: Option<elf::Loaded> = None;
    if let Some(interp) = loaded.interp {
        if loaded.image_base < USER_DYN_BASE {
            destroy_address_space(pml4);
            return Err(ENOEXEC);
        }
        let ipath = match core::str::from_utf8(&interp.path[..interp.len]) {
            Ok(s) => s,
            Err(_) => {
                destroy_address_space(pml4);
                return Err(ENOEXEC);
            }
        };
        let ifile = match read_image_file(ipath) {
            Ok(f) => f,
            Err(e) => {
                destroy_address_space(pml4);
                return Err(e);
            }
        };
        let il = match elf::load_image(pml4, &ifile, USER_INTERP_BASE, 0) {
            Ok(l) => l,
            Err(e) => {
                destroy_address_space(pml4);
                return Err(e);
            }
        };
        if il.et_dyn
            || il.interp.is_some()
            || il.image_base < USER_INTERP_BASE
            || il.image_end > USER_INTERP_LIMIT
            || (il.image_base < loaded.image_end && loaded.image_base < il.image_end)
        {
            destroy_address_space(pml4);
            return Err(ENOEXEC);
        }
        entry = il.entry;
        interp_loaded = Some(il);
    }

    let kernel_cycles = crate::cpu::read_tsc().wrapping_sub(load_tsc);
    let (auxv, auxn) = native_auxv(
        &loaded,
        interp_loaded.as_ref().map_or(0, |l| l.image_base),
        load_tsc,
        kernel_cycles,
        aux_ids,
    );
    let (rsp, argv_base, argc) = match build_native_stack(pml4, argv, envp, &auxv[..auxn]) {
        Ok(v) => v,
        Err(e) => {
            destroy_address_space(pml4);
            return Err(e);
        }
    };
    if let Some(ref il) = interp_loaded {
        if let Err(e) = publish_startup(
            pml4, &loaded, il, rsp, argc, argv_base, tls_tp, tls_size, load_tsc,
        ) {
            destroy_address_space(pml4);
            return Err(e);
        }
    }
    let _ = path;
    Ok(NativeImage {
        pml4,
        entry,
        rsp,
        brk: loaded.brk,
        vdso_pa,
        argc,
        argv_base,
        tls_tp,
        tls_size,
        load_tsc,
    })
}

/// Native exec credential transition.  A setuid/setgid ELF changes the
/// effective/saved ids (and fsuid/fsgid), exactly like the POSIX rule; scripts
/// are not executable images in the native loader, and `no_new_privs` or a
/// `nosuid` mount suppresses the elevation.
unsafe fn native_exec_cred(
    path: &str,
    mut c: crate::cred::Cred,
    nnp: u8,
) -> (crate::cred::Cred, bool) {
    let mut secure = false;
    if nnp != 0 {
        return (c, false);
    }
    let Ok(idx) = vfs::lookup_result(path) else {
        return (c, false);
    };
    if vfs::node_nosuid(idx) {
        return (c, false);
    }
    let Some(st) = vfs::stat_info(idx) else {
        return (c, false);
    };
    if st.mode & 0o4000 != 0 {
        c.euid = st.uid;
        c.suid = st.uid;
        c.fsuid = st.uid;
        secure = true;
    }
    if st.mode & 0o2000 != 0 && st.mode & 0o0010 != 0 {
        c.egid = st.gid;
        c.sgid = st.gid;
        c.fsgid = st.gid;
        secure = true;
    }
    (c, secure)
}

fn native_aux_ids(c: &crate::cred::Cred, secure: bool) -> (u32, u32, u32, u32, bool) {
    (c.uid, c.euid, c.gid, c.egid, secure)
}

/// Spawn a native ELF with an explicit argv/envp.  `args`/`env` are bounded
/// byte strings already validated by the syscall layer; this function also
/// enforces the bounds for in-kernel callers.
pub unsafe fn spawn_env(
    path: &str,
    args: &[&[u8]],
    env: &[&[u8]],
    parent: u32,
) -> Result<u32, i32> {
    if args.len() > EXEC_MAX_STRINGS || env.len() > EXEC_MAX_STRINGS {
        return Err(EINVAL);
    }
    let file = read_image_file(path)?;
    // A spawned native child inherits the parent's POSIX ids, not the root
    // defaults `create_user` installs.  `parent == 0` keeps the root default
    // used by the boot/init callers.
    let (base_cred, base_nnp) = if parent != 0 {
        match sched::task_mut(parent) {
            Some(p) => ((*p).cred, (*p).nnp),
            None => (crate::cred::Cred::ROOT, 0),
        }
    } else {
        (crate::cred::Cred::ROOT, 0)
    };
    let (child_cred, secure) = native_exec_cred(path, base_cred, base_nnp);
    let aux = native_aux_ids(&child_cred, secure);
    let img = build_native_image(&file, path, args, env, aux)?;
    let name = basename(path);
    let pid = match sched::create_user(
        name,
        img.pml4,
        img.entry,
        img.rsp,
        img.brk,
        10,
        10,
        parent,
        img.argc,
        img.argv_base,
    ) {
        Some(p) => p,
        None => {
            destroy_address_space(img.pml4);
            return Err(ENOMEM);
        }
    };
    if let Some(child) = sched::task_mut(pid) {
        (*child).cred = child_cred;
        (*child).nnp = base_nnp;
        if secure {
            (*child).dumpable = 0;
        }
    }
    // init_task starts with fs_base 0; install the executable's static TLS
    // block before the child can run.  The scheduler writes FS.base from the
    // task field on the first switch, so no MSR write is needed here (and a
    // write here would corrupt the *parent's* live FS.base).
    sched::set_fs_base(pid, img.tls_tp);
    publish_vdso(pid, img.vdso_pa, parent);
    Ok(pid)
}

/// Spawn an ELF from the VFS. Returns the pid or a negative errno.
pub unsafe fn spawn(path: &str, args: &[&str], parent: u32) -> Result<u32, i32> {
    let mut av: alloc::vec::Vec<&[u8]> = alloc::vec::Vec::new();
    if av.try_reserve_exact(args.len()).is_err() {
        return Err(ENOMEM);
    }
    for a in args {
        av.push(a.as_bytes());
    }
    spawn_env(path, &av, &[], parent)
}

/// Replace the calling native task's image in place (`SYS_EXEC`).
///
/// Failure is atomic: the request is validated and the complete new image,
/// descriptor table and PCID tag are allocated before any live task field is
/// changed.  On success the task keeps its pid/tgid/parent/pgid/session,
/// credentials, pinned CPU and non-`FD_CLOEXEC` descriptors; the old address
/// space is freed and `brk`/`mmap` restart at the ABI bases.
pub unsafe fn exec_current(
    path: &str,
    args: &[&[u8]],
    env: &[&[u8]],
) -> Result<(u64, u64), i32> {
    if args.len() > EXEC_MAX_STRINGS || env.len() > EXEC_MAX_STRINGS {
        return Err(EINVAL);
    }
    let cur = sched::current();
    if cur.is_null() || (*cur).abi != 0 || (*cur).thread != 0 {
        return Err(EINVAL);
    }
    let file = read_image_file(path)?;
    let (newcred, secure) = native_exec_cred(path, (*cur).cred, (*cur).nnp);
    let aux = native_aux_ids(&newcred, secure);
    let img = build_native_image(&file, path, args, env, aux)?;

    let oldtable = (*cur).fdtable;
    let newtable = if oldtable.is_null() {
        sched::fdtable::create()
    } else {
        sched::fdtable::copy_for_spawn(oldtable)
    };
    let Some(newtable) = newtable else {
        destroy_address_space(img.pml4);
        return Err(ENOMEM);
    };
    let Some(new_pcid) = vmm::pcid_assign(img.pml4) else {
        sched::fdtable::put(newtable);
        destroy_address_space(img.pml4);
        return Err(ENOMEM);
    };

    // Point of no return.  Every operation below is infallible.
    (*cur).fdtable = newtable;
    if !oldtable.is_null() {
        sched::fdtable::put(oldtable);
    }
    if newcred != (*cur).cred {
        (*cur).cred = newcred;
        crate::cred::commit(newcred);
    }
    if secure {
        // Linux SUID_DUMP_DISABLE for a setuid/setgid exec.
        (*cur).dumpable = 0;
    }
    let old = (*cur).pml4;
    (*cur).pml4 = img.pml4;
    (*cur).pcid = new_pcid;
    (*cur).entry = img.entry;
    (*cur).user_stack = img.rsp;
    (*cur).brk_start = img.brk;
    (*cur).brk = img.brk;
    (*cur).mmap_next = USER_MMAP_BASE;
    (*cur).mmap_used = [0u64; MMAP_GRANULE_WORDS];
    (*cur).fb_mapped = false;
    // A native task is executing in this address space right now, so setting
    // the task field alone would defer the new FS.base to the next context
    // switch.  Install the executable's TLS thread pointer in the live MSR
    // as well; native ring-3 tasks are BSP-pinned, so this is the CPU the
    // syscall is running on.  Linux tasks use their own arch_prctl path.
    (*cur).fs_base = img.tls_tp;
    crate::cpu::wrmsr(MSR_FS_BASE, img.tls_tp);
    (*cur).gs_base = 0;
    (*cur).clear_tid = 0;
    (*cur).exit_sig = 0;
    (*cur).stop_sig = 0;
    (*cur).stop_unreported = 0;
    (*cur).cont_unreported = 0;
    (*cur).vfork_done = 0;
    // POSIX exec: caught signal handlers revert to SIG_DFL, SIG_IGN stays,
    // pending signals are discarded, the blocked mask is preserved.
    crate::native_sig::reset_on_exec();
    let name = basename(path).as_bytes();
    (*cur).name = [0u8; 32];
    let n = name.len().min(31);
    let dst = core::ptr::addr_of_mut!((*cur).name) as *mut u8;
    core::ptr::copy_nonoverlapping(name.as_ptr(), dst, n);
    sched::reset_fpu_current();
    sched::install_pml4(img.pml4, new_pcid);
    vmm::pcid_release(old);
    destroy_address_space(old);
    publish_vdso((*cur).id, img.vdso_pa, (*cur).parent);
    Ok((img.entry, img.rsp))
}

pub fn image_info(pid: u32) -> (u64, u64) {
    let _ = pid;
    (0, 0)
}
