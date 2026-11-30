//! Kernel-stack high-water instrumentation.
//!
//! Every task kernel stack is a 64 KiB slot: page 0 is an unmapped guard page
//! and pages 1..15 (60 KiB) are the usable stack.  A stack overflow therefore
//! faults at the guard page instead of silently corrupting the next slot, but
//! until this module existed there was no way to know how close a real path
//! came to it.  The static estimator in `prototypes/analyze_kernel.py` shows
//! conservative chains; this module provides the runtime measurement that
//! decides whether those chains are real.
//!
//! # How it works
//!
//! `paint_slot` fills the usable region with an address-dependent 64-bit
//! pattern.  A stack only ever grows down from `kstack_top`, so after a path
//! has run the lowest word that differs from its expected pattern marks the
//! deepest byte that path touched.  `scan_slot` finds that word (8-byte
//! resolution) and converts it to "bytes used from the top".  Painting is not
//! cleared by ordinary calls: the deepest clobber survives until the slot is
//! handed to a new task, so a scan at task exit or on demand sees the peak of
//! the whole task lifetime instead of a snapshot of the current frame.
//!
//! The pattern is `PAINT_SEED ^ index * ODD_MULTIPLIER`, not a single repeated
//! value, so a frame that happens to store the paint word at the wrong depth
//! cannot hide real usage.
//!
//! # What is measured and what is not
//!
//! * `record_slot` is called by the scheduler immediately before a dead task's
//!   slot is released; `record_current` is used by the shell's on-demand scan.
//! * Optional per-syscall sampling exists (`set_sampling`) but is off by
//!   default: a 60 KiB scan on every syscall would dominate the benchmark.
//!   Enable it with the shell `stack trace on` around a focused workload.
//! * The scan is 8-byte granular and includes the scan's own caller frame.
//!   It does not observe a stack that is currently executing on another CPU;
//!   the scheduler only scans slots whose task is not running.
//! * The boot stack (`_start`/`kernel_main`, 512 KiB) and AP boot stacks are
//!   not task stacks and are deliberately not painted or gated by this module.

use crate::sync::IrqSpinLock;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

const PAINT_SEED: u64 = 0xA5A5_5A5A_C3C3_3C3C;
const PAINT_MULT: u64 = 0x9E37_79B9_7F4A_7C15;
const WORDS: usize = ((crate::vmm::KSTACK_SLOT - crate::vmm::PAGE_SIZE) / 8) as usize;

#[inline]
fn paint_word(index: usize) -> u64 {
    PAINT_SEED ^ (index as u64).wrapping_mul(PAINT_MULT)
}

#[inline]
fn slot_base(slot: usize) -> u64 {
    crate::vmm::KSTACK_BASE + slot as u64 * crate::vmm::KSTACK_SLOT + crate::vmm::PAGE_SIZE
}

#[inline]
fn slot_top(slot: usize) -> u64 {
    crate::vmm::KSTACK_BASE + (slot as u64 + 1) * crate::vmm::KSTACK_SLOT
}

/// Fill a task stack with the paint pattern.  Called when a slot is mapped or
/// reused.  This also serves as the isolation clear: no byte of the previous
/// task's stack survives into the new task.
pub unsafe fn paint_slot(slot: usize) {
    if slot >= crate::sched::MAX_TASKS {
        return;
    }
    let base = slot_base(slot);
    for i in 0..WORDS {
        core::ptr::write_volatile((base as *mut u64).add(i), paint_word(i));
    }
    core::sync::atomic::compiler_fence(Ordering::SeqCst);
}

/// Paint a slot and clear its recorded high-water mark.  This is what every
/// task allocation calls; a cached slot keeps its PTEs but no previous data.
pub unsafe fn prepare_slot(slot: usize) {
    paint_slot(slot);
    if slot < crate::sched::MAX_TASKS {
        HIGH_WATER[slot].store(0, Ordering::Release);
    }
}

/// Repaint the portion of the current stack below `%rsp`, then forget the
/// current task's recorded peak.  Interrupts are disabled so a timer interrupt
/// cannot push a frame into a region this loop is in the middle of painting.
/// Only the unused part below the current frame is touched.
pub unsafe fn reset_current() {
    use core::arch::asm;
    let rsp: u64;
    asm!("mov {}, rsp", out(reg) rsp, options(nomem, nostack, preserves_flags));
    let Some((slot, _)) = current_slot() else {
        return;
    };
    let base = slot_base(slot);
    let top = slot_top(slot);
    let stop = (rsp & !7).min(top);
    let flags = crate::cpu::save_and_disable();
    if stop > base {
        let start = base as usize;
        let mut a = start;
        while a < stop as usize {
            let i = (a - start) / 8;
            core::ptr::write_volatile(a as *mut u64, paint_word(i));
            a += 8;
        }
    }
    crate::cpu::restore_flags(flags);
    HIGH_WATER[slot].store(0, Ordering::Release);
}

/// First word from the bottom that differs from its paint value, converted to
/// bytes used from `kstack_top`.  `0` means nothing below the current frame
/// was touched (the common case for a fresh task).
pub unsafe fn scan_slot(slot: usize) -> u32 {
    if slot >= crate::sched::MAX_TASKS {
        return 0;
    }
    let base = slot_base(slot);
    let top = slot_top(slot);
    for i in 0..WORDS {
        let got = core::ptr::read_volatile((base as *const u64).add(i));
        if got != paint_word(i) {
            return (top - (base + (i * 8) as u64)) as u32;
        }
    }
    0
}

static HIGH_WATER: [AtomicU32; crate::sched::MAX_TASKS] =
    [const { AtomicU32::new(0) }; crate::sched::MAX_TASKS];
static SAMPLING: AtomicBool = AtomicBool::new(false);

/// Record a slot's high-water mark, keeping the maximum seen since allocation.
pub fn record_used(slot: usize, used: u32) -> u32 {
    if slot >= crate::sched::MAX_TASKS {
        return 0;
    }
    let mut cur = HIGH_WATER[slot].load(Ordering::Acquire);
    while used > cur {
        match HIGH_WATER[slot].compare_exchange_weak(
            cur,
            used,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => {
                cur = used;
                break;
            }
            Err(v) => cur = v,
        }
    }
    cur
}

/// Peak recorded for a slot since its last paint.
pub fn slot_high_water(slot: usize) -> u32 {
    if slot >= crate::sched::MAX_TASKS {
        0
    } else {
        HIGH_WATER[slot].load(Ordering::Acquire)
    }
}

/// Highest value ever recorded for any slot, for a one-line boot summary.
pub static GLOBAL_PEAK: AtomicU32 = AtomicU32::new(0);

fn publish_peak(used: u32) {
    let mut cur = GLOBAL_PEAK.load(Ordering::Acquire);
    while used > cur {
        match GLOBAL_PEAK.compare_exchange_weak(cur, used, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => break,
            Err(v) => cur = v,
        }
    }
}

struct LastSample {
    used: u32,
    pid: u32,
    name: [u8; 32],
}

const RING: usize = 8;
static RING_LOCK: IrqSpinLock = IrqSpinLock::new();
static mut RING_ROWS: [LastSample; RING] = [const {
    LastSample {
        used: 0,
        pid: 0,
        name: [0; 32],
    }
}; RING];
static mut RING_N: usize = 0;
static mut RING_HEAD: usize = 0;

fn remember(used: u32, pid: u32, name: [u8; 32]) {
    if used == 0 {
        return;
    }
    let _g = RING_LOCK.lock();
    unsafe {
        RING_ROWS[RING_HEAD] = LastSample { used, pid, name };
        RING_HEAD = (RING_HEAD + 1) % RING;
        if RING_N < RING {
            RING_N += 1;
        }
    }
}

/// Copy the most recent exit samples, newest first.  Used by `stack`.
pub fn last_samples(out: &mut [(u32, u32, [u8; 32])]) -> usize {
    let _g = RING_LOCK.lock();
    unsafe {
        let n = RING_N.min(out.len());
        for i in 0..n {
            let idx = (RING_HEAD + RING - 1 - i) % RING;
            let r = &RING_ROWS[idx];
            out[i] = (r.used, r.pid, r.name);
        }
        n
    }
}

fn current_slot() -> Option<(usize, u32)> {
    unsafe {
        let t = crate::sched::current();
        if t.is_null() {
            return None;
        }
        let slot = (*t).kstack_slot as usize;
        if slot < crate::sched::MAX_TASKS {
            Some((slot, (*t).id))
        } else {
            None
        }
    }
}

/// Scan the calling task's stack and update its recorded high-water mark.
pub unsafe fn record_current() {
    if let Some((slot, _pid)) = current_slot() {
        let used = scan_slot(slot);
        record_used(slot, used);
        publish_peak(used);
    }
}

/// Scan a task slot that is known not to be executing on any CPU and record
/// the result.  Called by the scheduler during reaping, before the slot can be
/// repainted for a new task.
pub unsafe fn record_dead_task(slot: usize, pid: u32, name: &[u8; 32]) {
    let used = scan_slot(slot);
    record_used(slot, used);
    publish_peak(used);
    remember(used, pid, *name);
}

/// Called after every native/Linux syscall when per-syscall sampling is armed.
#[inline]
pub unsafe fn sample_after_syscall() {
    if SAMPLING.load(Ordering::Relaxed) {
        record_current();
    }
}

pub fn sampling() -> bool {
    SAMPLING.load(Ordering::Relaxed)
}

pub fn set_sampling(on: bool) {
    SAMPLING.store(on, Ordering::Release);
}

/// One-line description of the meter for the shell command header.
pub fn describe() -> (u64, u64) {
    (
        crate::vmm::KSTACK_SLOT,
        crate::vmm::KSTACK_SLOT - crate::vmm::PAGE_SIZE,
    )
}
