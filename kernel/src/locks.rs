//! POSIX file locks: `fcntl(F_SETLK/F_SETLKW/F_GETLK)` byte-range locks and
//! BSD `flock` on open file descriptions.
//!
//! The tables are fixed-size (no user-controlled allocation).  Record locks
//! are owned by a thread-group id and a VFS node; `flock` is owned by the open
//! file description pointer.  Ranges are half-open `[start, end)`.

use crate::sync::IrqSpinLock;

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
    /// Open file description that owns the lock.  Dup'd fds share it.
    open: u64,
    /// File identity: VFS node for a regular file, memfd id for a memfd.
    /// `flock` conflicts only when the identity matches; a process may hold
    /// write locks on unrelated files at the same time.
    kind: u8,
    id: u32,
    gen: u32,
    typ: u8,
}

const EMPTY_FLOCK: Flock = Flock {
    used: false,
    open: 0,
    kind: 0,
    id: 0,
    gen: 0,
    typ: 0,
};

static LOCKS: IrqSpinLock = IrqSpinLock::new();
static mut RECORDS: [Record; MAX_RECORD_LOCKS] = [EMPTY_RECORD; MAX_RECORD_LOCKS];
static mut FLOCKS: [Flock; MAX_FLOCK] = [EMPTY_FLOCK; MAX_FLOCK];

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

unsafe fn add_record(node: u32, pid: u32, typ: u8, start: u64, end: u64) -> bool {
    for r in RECORDS.iter_mut() {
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
unsafe fn trim_owner(node: u32, pid: u32, start: u64, end: u64) -> bool {
    let mut i = 0;
    while i < MAX_RECORD_LOCKS {
        let r = RECORDS[i];
        let same = r.used && r.node == node && r.pid == pid && overlaps(r.start, r.end, start, end);
        if !same {
            i += 1;
            continue;
        }
        if r.start < start {
            RECORDS[i].end = start;
            if r.end > end {
                if !add_record(node, pid, r.typ, end, r.end) {
                    return false;
                }
            }
            i += 1;
        } else if r.end > end {
            RECORDS[i].start = end;
            i += 1;
        } else {
            RECORDS[i] = EMPTY_RECORD;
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
    let _g = LOCKS.lock();
    unsafe {
        if typ == LCK_UNLOCK {
            return if trim_owner(node, pid, start, end) { 0 } else { ENOLCK };
        }
        for r in RECORDS.iter() {
            if r.used
                && r.node == node
                && r.pid != pid
                && overlaps(r.start, r.end, start, end)
                && (r.typ == LCK_WRITE || typ == LCK_WRITE)
            {
                return EAGAIN;
            }
        }
        if !trim_owner(node, pid, start, end) {
            return ENOLCK;
        }
        if add_record(node, pid, typ, start, end) {
            0
        } else {
            ENOLCK
        }
    }
}

/// First conflicting lock for `F_GETLK`, as `(typ, start, len, pid)`.
pub fn get(node: u32, pid: u32, start: u64, len: u64) -> Option<(u8, u64, u64, u32)> {
    let end = range_end(start, len);
    let _g = LOCKS.lock();
    unsafe {
        for r in RECORDS.iter() {
            if r.used
                && r.node == node
                && r.pid != pid
                && overlaps(r.start, r.end, start, end)
            {
                // A read lock does not conflict with a read request.
                if r.typ == LCK_READ {
                    continue;
                }
                let rlen = if r.end == u64::MAX { 0 } else { r.end - r.start };
                return Some((r.typ, r.start, rlen, r.pid));
            }
        }
    }
    None
}

pub fn release_task(pid: u32) {
    let _g = LOCKS.lock();
    unsafe {
        for r in RECORDS.iter_mut() {
            if r.used && r.pid == pid {
                *r = EMPTY_RECORD;
            }
        }
    }
}

pub fn release_node(pid: u32, node: u32) {
    let _g = LOCKS.lock();
    unsafe {
        for r in RECORDS.iter_mut() {
            if r.used && r.pid == pid && r.node == node {
                *r = EMPTY_RECORD;
            }
        }
    }
}

/// Try a BSD flock operation on `(kind, id, gen)`.  `typ` is
/// `LCK_READ`/`LCK_WRITE`/`LCK_UNLOCK`.  The open file description owns the
/// lock (so dup'd fds share it), but conflicts are scoped to the same file;
/// unrelated files never conflict.
pub fn flock_try(open: u64, kind: u8, id: u32, gen: u32, typ: u8) -> i64 {
    let _g = LOCKS.lock();
    unsafe {
        if typ == LCK_UNLOCK {
            for f in FLOCKS.iter_mut() {
                if f.used && f.open == open {
                    *f = EMPTY_FLOCK;
                }
            }
            return 0;
        }
        for f in FLOCKS.iter() {
            if f.used
                && f.open != open
                && f.kind == kind
                && f.id == id
                && f.gen == gen
                && (f.typ == LCK_WRITE || typ == LCK_WRITE)
            {
                return EAGAIN;
            }
        }
        for f in FLOCKS.iter_mut() {
            if f.used && f.open == open {
                *f = EMPTY_FLOCK;
            }
        }
        for f in FLOCKS.iter_mut() {
            if !f.used {
                *f = Flock {
                    used: true,
                    open,
                    kind,
                    id,
                    gen,
                    typ,
                };
                return 0;
            }
        }
        ENOLCK
    }
}

pub fn release_open(open: u64) {
    let _g = LOCKS.lock();
    unsafe {
        for f in FLOCKS.iter_mut() {
            if f.used && f.open == open {
                *f = EMPTY_FLOCK;
            }
        }
    }
}

/// Test hook: number of live record locks owned by `pid` (0 when none).
pub fn count_for_task(pid: u32) -> usize {
    let _g = LOCKS.lock();
    unsafe {
        RECORDS
            .iter()
            .filter(|r| r.used && r.pid == pid)
            .count()
    }
}
