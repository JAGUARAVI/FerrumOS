//! Sparse physical-page reference counts for Linux copy-on-write fork.
//!
//! A page only needs an entry while more than one address space maps it.  The
//! common case (a private page owned by one process) therefore costs nothing:
//! an absent entry means "one reference".  `fork` inserts `2` or increments an
//! existing count, teardown decrements, and a COW write fault decrements the
//! old page as it installs the private copy.
//!
//! The table is a bounded open-addressed hash (linear probing, tombstones).
//! It deliberately lives in `.bss`: page faults and teardown must never fail
//! or allocate heap metadata.  Running out of slots makes `fork` fail with
//! ENOMEM instead of silently losing a reference.

use crate::sync::IrqSpinLock;

/// 128 KiB entries -> 1 MiB of `.bss`.  At the 50% working load this tracks
/// 65536 shared private pages (256 MiB of forked working set); the table is a
/// documented M1 bound, not a claim of unlimited COW.
const SLOTS: usize = 1 << 17;
const MASK: usize = SLOTS - 1;
const EMPTY: u32 = 0;
const TOMBSTONE: u32 = u32::MAX;
const MAX_REFS: u16 = u16::MAX;

#[derive(Clone, Copy)]
struct Entry {
    /// Page frame number.  Physical page 0 is never a user page, so 0 is a
    /// safe empty sentinel and `u32::MAX` is a tombstone.
    pfn: u32,
    refs: u16,
}

static LOCK: IrqSpinLock = IrqSpinLock::new();
static mut TABLE: [Entry; SLOTS] = [Entry { pfn: EMPTY, refs: 0 }; SLOTS];

#[inline]
fn hash(pfn: u32) -> usize {
    // Fibonacci hashing; the low page-frame bits are usually contiguous, so
    // multiply before masking to spread adjacent forks.
    (pfn.wrapping_mul(0x9E37_79B1) as usize) & MASK
}

#[inline]
unsafe fn entry(idx: usize) -> Entry {
    core::ptr::read(core::ptr::addr_of!(TABLE).cast::<Entry>().add(idx))
}

#[inline]
unsafe fn set_entry(idx: usize, e: Entry) {
    core::ptr::write(core::ptr::addr_of_mut!(TABLE).cast::<Entry>().add(idx), e);
}

/// Find `pfn`; also report the first insertion candidate.
///
/// Linear probing must continue past a tombstone: the live key may sit after
/// it.  Returns `(Some(idx), _)` when present, otherwise `(None, Some(idx))`
/// when a slot is available.
unsafe fn locate(pfn: u32) -> (Option<usize>, Option<usize>) {
    let start = hash(pfn);
    let mut tomb: Option<usize> = None;
    for step in 0..SLOTS {
        let idx = (start + step) & MASK;
        let e = entry(idx);
        if e.pfn == pfn {
            return (Some(idx), None);
        }
        if e.pfn == TOMBSTONE {
            if tomb.is_none() {
                tomb = Some(idx);
            }
        } else if e.pfn == EMPTY {
            return (None, tomb.or(Some(idx)));
        }
    }
    (None, tomb)
}

/// Register one more mapping of `pa`.
///
/// An absent entry means the page already had one untracked mapping, so the
/// new count is two.  Returns false only when the bounded table is full.
pub fn add(pa: u64) -> bool {
    let pfn = (pa >> 12) as u32;
    if pfn == EMPTY || pfn == TOMBSTONE {
        return false;
    }
    let _g = LOCK.lock();
    unsafe {
        let (found, insert) = locate(pfn);
        if let Some(idx) = found {
            let mut e = entry(idx);
            if e.refs < MAX_REFS {
                e.refs += 1;
                set_entry(idx, e);
            }
            return true;
        }
        let Some(idx) = insert else {
            return false;
        };
        set_entry(idx, Entry { pfn, refs: 2 });
        true
    }
}

/// Drop one mapping of `pa`.  Returns true when this was the last reference
/// and the caller must return the page to the PMM.
pub fn drop(pa: u64) -> bool {
    let pfn = (pa >> 12) as u32;
    if pfn == EMPTY || pfn == TOMBSTONE {
        return true;
    }
    let _g = LOCK.lock();
    unsafe {
        let (found, _) = locate(pfn);
        let Some(idx) = found else {
            return true;
        };
        let mut e = entry(idx);
        if e.refs <= 2 {
            // One other address space still maps the page.  Remove the entry:
            // the remaining mapping is now the unique owner and can avoid a
            // later copy (handled by `break_cow`).
            set_entry(idx, Entry { pfn: TOMBSTONE, refs: 0 });
            false
        } else {
            e.refs -= 1;
            set_entry(idx, e);
            false
        }
    }
}

/// Number of mappings known for `pa`; an absent entry means one.
pub fn refs(pa: u64) -> u32 {
    let pfn = (pa >> 12) as u32;
    if pfn == EMPTY || pfn == TOMBSTONE {
        return 1;
    }
    let _g = LOCK.lock();
    unsafe {
        let (found, _) = locate(pfn);
        match found {
            Some(idx) => entry(idx).refs as u32,
            None => 1,
        }
    }
}

/// Forget a page because its last COW mapping was resolved without a copy.
pub fn remove(pa: u64) {
    let pfn = (pa >> 12) as u32;
    if pfn == EMPTY || pfn == TOMBSTONE {
        return;
    }
    let _g = LOCK.lock();
    unsafe {
        let (found, _) = locate(pfn);
        if let Some(idx) = found {
            set_entry(idx, Entry { pfn: TOMBSTONE, refs: 0 });
        }
    }
}

/// (tracked pages, maximum reference count) for diagnostics.
pub fn stats() -> (u32, u32) {
    let _g = LOCK.lock();
    let mut n = 0u32;
    let mut max = 0u32;
    unsafe {
        for idx in 0..SLOTS {
            let e = entry(idx);
            if e.pfn != EMPTY && e.pfn != TOMBSTONE {
                n += 1;
                if e.refs as u32 > max {
                    max = e.refs as u32;
                }
            }
        }
    }
    (n, max)
}
