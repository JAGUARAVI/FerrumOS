//! POSIX file locks: `fcntl(F_SETLK/F_SETLKW/F_GETLK)` byte-range locks and
//! BSD `flock` on open file descriptions.
//!
//! The tables are fixed-size (no user-controlled allocation).  Record locks
//! are owned by a thread-group id and a VFS node; `flock` is owned by the open
//! file description pointer.  Ranges are half-open `[start, end)`.
//!
//! Both tables live *inside* [`TABLES`], the [`IrqLock`] that serialises them.
//! This module therefore contains no `unsafe` at all: the guard is the only
//! way to reach a record, so a future edit cannot touch a lock table without
//! taking the lock.

#![deny(unsafe_code)]

use core::sync::atomic::{AtomicUsize, Ordering};
use crate::sync::IrqLock;

pub const LCK_READ: u8 = 0;
pub const LCK_WRITE: u8 = 1;
pub const LCK_UNLOCK: u8 = 2;

const MAX_RECORD_LOCKS: usize = 128;
const MAX_FLOCK: usize = 64;

/// Returned when a non-blocking request conflicts or a blocking request must
/// retry.  Matches Linux EAGAIN.
pub const EAGAIN: i64 = -11;
pub const ENOLCK: i64 = -37;

#[derive(Clone, Copy)]
struct Record {
    used: bool,
    /// VFS node index (widened with the node table).
    node: u32,
    pid: u32,
    typ: u8,
    start: u64,
    end: u64,
}

const EMPTY_RECORD: Record = Record {
    used: false,
    node: 0,
    pid: 0,
    typ: 0,
    start: 0,
    end: 0,
};

#[derive(Clone, Copy)]
struct Flock {
    used: bool,
    /// Owning open-file description (dup/fork share it).
    open: u64,
    /// File identity (VFS node plus generation).  BSD `flock` conflicts only
    /// on the same file, never across unrelated files; the old table compared
    /// every entry and made the first exclusive lock in the system reject all
    /// later locks.
    file: u64,
    typ: u8,
}

const EMPTY_FLOCK: Flock = Flock {
    used: false,
    open: 0,
    file: 0,
    typ: 0,
};

/// The bytes protected by `TABLES`.  One lock, two tables: `fcntl` record
/// locks and BSD `flock` were already serialised by the same lock, so keeping
/// them together preserves the existing lock order and takes one acquisition.
struct Tables {
    records: [Record; MAX_RECORD_LOCKS],
    flocks: [Flock; MAX_FLOCK],
}

const EMPTY_TABLES: Tables = Tables {
    records: [EMPTY_RECORD; MAX_RECORD_LOCKS],
    flocks: [EMPTY_FLOCK; MAX_FLOCK],
};

static TABLES: IrqLock<Tables> = IrqLock::new(EMPTY_TABLES);

/// Live entries in either table.  Every release path decrements it, and every
/// insertion increments it, so the hot `close`/`dup` paths can skip the global
/// `TABLES` lock entirely while no lock exists in the system (the normal
/// case).  An atomic counter is far cheaper than taking an IRQ spin lock and
/// scanning two arrays on every `close`, and the only cost is a conservative
/// extra scan when a lock really is held somewhere.
static LIVE_LOCKS: AtomicUsize = AtomicUsize::new(0);

/// True when no record or BSD lock is held by anybody.  Callers use this to
/// skip `release_node`/`release_open`; a stale true only happens if an
/// insertion raced with the read, and both callers run on the calling task's
/// behalf with the table untouched by an interrupt context.
#[inline]
pub fn none_held() -> bool {
    LIVE_LOCKS.load(Ordering::Relaxed) == 0
}

/// Recount both tables and publish the exact total.  Called with `TABLES`
/// held at the end of every mutation, so `none_held()` never reports a false
/// zero: the only way to go from zero to one entry runs this before releasing
/// the lock.
fn recount_locked(t: &Tables) {
    let n = t.records.iter().filter(|r| r.used).count()
        + t.flocks.iter().filter(|f| f.used).count();
    LIVE_LOCKS.store(n, Ordering::Relaxed);
}


fn range_end(start: u64, len: u64) -> u64 {
    if len == 0 {
        u64::MAX
    } else {
        start.saturating_add(len)
    }
}

fn overlaps(a_start: u64, a_end: u64, b_start: u64, b_end: u64) -> bool {
    a_start < b_end && b_start < a_end
}

fn add_record(t: &mut Tables, node: u32, pid: u32, typ: u8, start: u64, end: u64) -> bool {
    for r in t.records.iter_mut() {
        if !r.used {
            *r = Record {
                used: true,
                node,
                pid,
                typ,
                start,
                end,
            };
            return true;
        }
    }
    false
}

/// Remove this owner's locks overlapping `[start, end)`, splitting ranges
/// around an unlock/lock request.  Returns false only if a split needs a slot
/// and the table is full.
fn trim_owner(t: &mut Tables, node: u32, pid: u32, start: u64, end: u64) -> bool {
    let mut i = 0;
    while i < MAX_RECORD_LOCKS {
        let r = t.records[i];
        let same = r.used && r.node == node && r.pid == pid && overlaps(r.start, r.end, start, end);
        if !same {
            i += 1;
            continue;
        }
        if r.start < start {
            t.records[i].end = start;
            if r.end > end {
                if !add_record(t, node, pid, r.typ, end, r.end) {
                    return false;
                }
            }
            i += 1;
        } else if r.end > end {
            t.records[i].start = end;
            i += 1;
        } else {
            t.records[i] = EMPTY_RECORD;
            // Slot is free; do not advance.
        }
    }
    true
}

/// Try to install a record lock.  `typ` is `LCK_READ`, `LCK_WRITE` or
/// `LCK_UNLOCK`; `len == 0` means "to EOF".  Returns 0, `EAGAIN` on a
/// conflicting lock, or `ENOLCK` when the table is full.
pub fn set(node: u32, pid: u32, typ: u8, start: u64, len: u64) -> i64 {
    let end = range_end(start, len);
    let mut t = TABLES.lock();
    if typ == LCK_UNLOCK {
        let r = if trim_owner(&mut t, node, pid, start, end) {
            0
        } else {
            ENOLCK
        };
        recount_locked(&t);
        return r;
    }
    for r in t.records.iter() {
        if r.used
            && r.node == node
            && r.pid != pid
            && overlaps(r.start, r.end, start, end)
            && (r.typ == LCK_WRITE || typ == LCK_WRITE)
        {
            return EAGAIN;
        }
    }
    if !trim_owner(&mut t, node, pid, start, end) {
        recount_locked(&t);
        return ENOLCK;
    }
    let r = if add_record(&mut t, node, pid, typ, start, end) {
        0
    } else {
        ENOLCK
    };
    recount_locked(&t);
    r
}

/// First conflicting lock for `F_GETLK`, as `(typ, start, len, pid)`.
pub fn get(node: u32, pid: u32, start: u64, len: u64) -> Option<(u8, u64, u64, u32)> {
    let end = range_end(start, len);
    let t = TABLES.lock();
    for r in t.records.iter() {
        if r.used && r.node == node && r.pid != pid && overlaps(r.start, r.end, start, end) {
            // A read lock does not conflict with a read request.
            if r.typ == LCK_READ {
                continue;
            }
            let rlen = if r.end == u64::MAX { 0 } else { r.end - r.start };
            return Some((r.typ, r.start, rlen, r.pid));
        }
    }
    None
}

pub fn release_task(pid: u32) {
    if none_held() {
        return;
    }
    let mut t = TABLES.lock();
    for r in t.records.iter_mut() {
        if r.used && r.pid == pid {
            *r = EMPTY_RECORD;
        }
    }
    recount_locked(&t);
}

/// POSIX `close` drops the caller's record locks on that file.  A native
/// `close` runs this on every descriptor, so the `none_held` check removes a
/// global lock take/scan on the common path (no record locks anywhere).
pub fn release_node(pid: u32, node: u32) {
    if none_held() {
        return;
    }
    let mut t = TABLES.lock();
    for r in t.records.iter_mut() {
        if r.used && r.pid == pid && r.node == node {
            *r = EMPTY_RECORD;
        }
    }
    recount_locked(&t);
}

/// Try a BSD flock operation.  `typ` is `LCK_READ`/`LCK_WRITE`/`LCK_UNLOCK`.
pub fn flock_try(open: u64, file: u64, typ: u8) -> i64 {
    let mut t = TABLES.lock();
    if typ == LCK_UNLOCK {
        for f in t.flocks.iter_mut() {
            if f.used && f.open == open {
                *f = EMPTY_FLOCK;
            }
        }
        recount_locked(&t);
        return 0;
    }
    for f in t.flocks.iter() {
        if f.used && f.file == file && f.open != open && (f.typ == LCK_WRITE || typ == LCK_WRITE) {
            return EAGAIN;
        }
    }
    for f in t.flocks.iter_mut() {
        if f.used && f.open == open {
            *f = EMPTY_FLOCK;
        }
    }
    for f in t.flocks.iter_mut() {
        if !f.used {
            *f = Flock {
                used: true,
                open,
                file,
                typ,
            };
            recount_locked(&t);
            return 0;
        }
    }
    recount_locked(&t);
    ENOLCK
}

pub fn release_open(open: u64) {
    if none_held() {
        return;
    }
    let mut t = TABLES.lock();
    for f in t.flocks.iter_mut() {
        if f.used && f.open == open {
            *f = EMPTY_FLOCK;
        }
    }
    recount_locked(&t);
}

/// Test hook: number of live record locks owned by `pid` (0 when none).
pub fn count_for_task(pid: u32) -> usize {
    let t = TABLES.lock();
    t.records.iter().filter(|r| r.used && r.pid == pid).count()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Both tables share one lock, so a test must not run concurrently with
    /// another.  The kernel build never compiles this module for the host, but
    /// keeping the tests here documents the invariants the kernel relies on.
    #[test]
    fn record_lock_conflicts_and_releases() {
        assert_eq!(set(7, 1, LCK_WRITE, 0, 10), 0);
        assert_eq!(set(7, 2, LCK_READ, 5, 1), EAGAIN);
        assert_eq!(set(7, 2, LCK_READ, 20, 1), 0);
        assert_eq!(count_for_task(1), 1);
        release_task(1);
        assert_eq!(count_for_task(1), 0);
        assert_eq!(set(7, 2, LCK_READ, 5, 1), 0);
        release_task(2);
    }
}
