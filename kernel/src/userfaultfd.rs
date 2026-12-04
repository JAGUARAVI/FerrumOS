//! Bounded `userfaultfd(2)` for the Linux ABI.
//!
//! This is a deliberately small, honest subset of the Linux userfaultfd
//! contract:
//!
//! * `userfaultfd(O_CLOEXEC|O_NONBLOCK)` returns a real descriptor backed by
//!   one of [`UFFD_MAX`] kernel objects.
//! * `UFFDIO_API` negotiates `UFFD_API` and the optional feature set.  The
//!   only optional feature implemented is `UFFD_FEATURE_THREAD_ID`; every
//!   other feature bit is rejected with `EINVAL`, exactly like a Linux built
//!   without those features.
//! * `UFFDIO_REGISTER`/`UFFDIO_UNREGISTER` attach missing-mode faults to
//!   anonymous private VMAs.  File-backed, memfd, shared-anonymous, sealing
//!   and non-writable ranges are rejected rather than silently half-tracked.
//!   Registration requires the whole range to be mapped by such VMAs (a hole
//!   is `EINVAL`; Linux registers the covered parts); unregistration also
//!   accepts holes.
//! * A fault on a registered hole queues one `UFFD_EVENT_PAGEFAULT` per page
//!   and sleeps the faulting task; the page is installed by `UFFDIO_COPY` or
//!   `UFFDIO_ZEROPAGE`, or the waiter is released by `UFFDIO_WAKE`,
//!   unregistration, `munmap`, address-space teardown or `close`.
//! * `poll`/`read` report and consume events; `read` on an `O_NONBLOCK`
//!   descriptor returns `EAGAIN` when the queue is empty.
//!
//! There is no write-protect, minor fault, poison, move, continue, fork-,
//! remap-, remove- or unmap-event support, no hugetlbfs/shmem support, no
//! kernel-fault interception and no cross-mm `UFFDIO_COPY` through an
//! inherited descriptor.  Every table below is fixed-size
//! (16 objects, 64 ranges and events and 32 waiters per object); exhaustion is
//! reported as `EMFILE`/`ENOMEM`/`EAGAIN` rather than hidden.  Fault waits
//! are bounded (60 s) because this kernel never blocks a task forever; the
//! scheduler ticks the waiter every 2 ms as a lost-wakeup guard and the
//! resolve/wake paths kick it immediately.  `*_MODE_DONTWAKE` is accepted but
//! the 2 ms tick guard can still observe the installed PTE, and a concurrent
//! munmap/unregister that removes the range during COPY/ZEROPAGE is reported
//! as `EINVAL` (Linux reports `EAGAIN` through its `mmap_changing` counter).
//!
//! The fault path is `linux::handle_user_page_fault` -> [`fault`].  It runs in
//! the #PF handler with interrupts disabled, takes no VMA lock across the
//! wait and returns only after the page is resolved, the registration is
//! gone, a signal frame was built, or the bound expired.

use crate::idt::TrapFrame;
use crate::pmm;
use crate::sched;
use crate::sync::IrqSpinLock;
use crate::vmm;

const EAGAIN: i32 = -11;
const EBADF: i32 = -9;
const EEXIST: i32 = -17;
const EFAULT: i32 = -14;
const EINVAL: i32 = -22;
const ENOMEM: i32 = -12;
const ENOTTY: i32 = -25;

/// Machine-wide userfaultfd objects.  Linux has no such cap (the per-process
/// descriptor limit bounds it); a small fixed table keeps the kernel image and
/// `.bss` bounded while still covering a handler thread per process.
const UFFD_MAX: usize = 16;
/// Registered ranges per object.  Adjacent/overlapping registrations are
/// merged, so this is a bound on disjoint intervals, not on calls.
const RANGES_MAX: usize = 64;
/// Queued fault events per object.  One event per distinct faulting page.
const EVENTS_MAX: usize = 64;
/// Simultanously blocked faulting tasks per object.
const WAITERS_MAX: usize = 32;

/// Linux's userfaultfd ABI version.
const UFFD_API: u64 = 0xAA;
const UFFD_FEATURE_THREAD_ID: u64 = 1 << 8;
const SUPPORTED_FEATURES: u64 = UFFD_FEATURE_THREAD_ID;
/// `1 << _UFFDIO_{REGISTER,UNREGISTER,API}`.
const UFFD_API_IOCTLS: u64 = (1 << 0) | (1 << 1) | (1 << 0x3f);
/// `1 << _UFFDIO_{WAKE,COPY,ZEROPAGE}`.
const UFFD_RANGE_IOCTLS: u64 = (1 << 2) | (1 << 3) | (1 << 4);

const UFFD_EVENT_PAGEFAULT: u8 = 0x12;
const UFFD_PAGEFAULT_FLAG_WRITE: u64 = 1 << 0;

const UFFDIO_API: u32 = 0xC018_AA3F;
const UFFDIO_REGISTER: u32 = 0xC020_AA00;
const UFFDIO_UNREGISTER: u32 = 0x8010_AA01;
const UFFDIO_WAKE: u32 = 0x8010_AA02;
const UFFDIO_COPY: u32 = 0xC028_AA03;
const UFFDIO_ZEROPAGE: u32 = 0xC020_AA04;

const UFFDIO_REGISTER_MODE_MISSING: u64 = 1 << 0;
const UFFDIO_COPY_MODE_DONTWAKE: u64 = 1 << 0;
const UFFDIO_ZEROPAGE_MODE_DONTWAKE: u64 = 1 << 0;

/// Upper bound of the user address space used by `validate_range()`.  The
/// high mmap arena ends at `linux::HIGH_END` (127 TiB), so anything at or
/// above this cannot name a VMA.
const USER_TOP: u64 = 0x0000_8000_0000_0000;
/// A blocked fault is released after this long so a lost handler can never
/// hang the CPU forever.  Linux blocks indefinitely; this bound is a
/// documented small-kernel limitation, not a silent success.
const UFFD_WAIT_MS: u64 = 60_000;

#[derive(Clone, Copy)]
struct UffdRange {
    used: bool,
    pml4: u64,
    start: u64,
    end: u64,
}

impl UffdRange {
    const NEW: Self = Self { used: false, pml4: 0, start: 0, end: 0 };
}

#[derive(Clone, Copy)]
struct UffdEvent {
    pml4: u64,
    address: u64,
    flags: u64,
    ptid: u32,
}

impl UffdEvent {
    const EMPTY: Self = Self { pml4: 0, address: 0, flags: 0, ptid: 0 };
}

#[derive(Clone, Copy)]
struct UffdWaiter {
    used: bool,
    pid: u32,
    pml4: u64,
    page: u64,
    /// Set by `UFFDIO_WAKE`: the faulting task is asked to retry, so it
    /// republishes a pagefault event if the page is still missing.
    woken: bool,
    deadline: u64,
}

impl UffdWaiter {
    const NEW: Self = Self {
        used: false,
        pid: 0,
        pml4: 0,
        page: 0,
        woken: false,
        deadline: 0,
    };
}

#[derive(Clone, Copy)]
struct Uffd {
    used: bool,
    api_done: bool,
    features: u64,
    /// Bumped on create and release so a blocked fault that captured the slot
    /// never mistakes a recycled object for its own.
    epoch: u64,
    ranges: [UffdRange; RANGES_MAX],
    events: [UffdEvent; EVENTS_MAX],
    ev_head: u8,
    ev_tail: u8,
    ev_count: u8,
    waiters: [UffdWaiter; WAITERS_MAX],
}

impl Uffd {
    const NEW: Self = Self {
        used: false,
        api_done: false,
        features: 0,
        epoch: 0,
        ranges: [UffdRange::NEW; RANGES_MAX],
        events: [UffdEvent::EMPTY; EVENTS_MAX],
        ev_head: 0,
        ev_tail: 0,
        ev_count: 0,
        waiters: [UffdWaiter::NEW; WAITERS_MAX],
    };
}

static UFFD_LOCK: IrqSpinLock = IrqSpinLock::new();
/// Serialises the "check absent then install" window of COPY/ZEROPAGE across
/// CPUs so two handlers cannot leak one page by overwriting the other's PTE.
static UFFD_IO_LOCK: IrqSpinLock = IrqSpinLock::new();
static mut UFFDS: [Uffd; UFFD_MAX] = [Uffd::NEW; UFFD_MAX];

/// Bounded batch of task ids to wake after dropping [`UFFD_LOCK`].
struct WakeBatch {
    pids: [u32; WAITERS_MAX],
    n: usize,
}

impl WakeBatch {
    const fn new() -> Self {
        Self { pids: [0; WAITERS_MAX], n: 0 }
    }

    fn add(&mut self, pid: u32) {
        if self.n < WAITERS_MAX {
            self.pids[self.n] = pid;
            self.n += 1;
        }
    }
}

/// Outcome of a page-fault interception.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum FaultOutcome {
    /// The page is not in a registered range: use the ordinary fault path.
    NotRegistered,
    /// The page is now present, or a signal frame was installed and the
    /// faulting instruction will be retried after the handler returns.
    Resolved,
    /// The registration disappeared while waiting: re-check the VMA and use
    /// the ordinary fault path.
    FallThrough,
    /// The bounded wait expired; the caller reports a real fault.
    Fatal,
}

// ---------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------

unsafe fn wake_pids(batch: &WakeBatch) {
    // `release` can run from fd/mm teardown while the scheduler lock is held;
    // taking it again here would deadlock.  Every uffd wait has a 2 ms tick
    // guard, so a missed explicit kick only delays the re-check.
    if crate::sched::scheduler_lock_held() {
        return;
    }
    for &pid in batch.pids[..batch.n].iter() {
        if let Some(t) = sched::task_mut(pid) {
            if (*t).used != 0 {
                let _ = sched::wake_sleeper(pid);
            }
        }
    }
}

fn u64_at(b: &[u8], off: usize) -> u64 {
    u64::from_le_bytes(b[off..off + 8].try_into().unwrap())
}

fn check_aligned_range(start: u64, len: u64) -> Result<(u64, u64), i32> {
    if start & 0xfff != 0 || len == 0 || len & 0xfff != 0 {
        return Err(EINVAL);
    }
    let Some(end) = start.checked_add(len) else { return Err(EINVAL) };
    if end <= start || end > USER_TOP {
        return Err(EINVAL);
    }
    Ok((start, end))
}

/// `copy_from_user` for a length that must fit below `USER_TOP`; the source
/// of `UFFDIO_COPY` may be unaligned (Linux only aligns the length).
fn check_unaligned_src(src: u64, len: u64) -> Result<(), i32> {
    if len == 0 || len & 0xfff != 0 || src >= USER_TOP {
        return Err(EINVAL);
    }
    match src.checked_add(len) {
        Some(end) if end <= USER_TOP => Ok(()),
        _ => Err(EINVAL),
    }
}

fn range_covers(c: &Uffd, pml4: u64, page: u64) -> bool {
    c.ranges
        .iter()
        .any(|r| r.used && r.pml4 == pml4 && page >= r.start && page < r.end)
}

/// Insert `[start, end)`, absorbing touching/overlapping ranges of the same
/// mm.  Returns false only when the fixed table has no room.
fn range_add(c: &mut Uffd, pml4: u64, start: u64, end: u64) -> bool {
    let mut s = start;
    let mut e = end;
    let mut overlaps = 0usize;
    for r in c.ranges.iter() {
        if !r.used || r.pml4 != pml4 {
            continue;
        }
        if r.end < s || r.start > e {
            continue;
        }
        overlaps += 1;
        s = s.min(r.start);
        e = e.max(r.end);
    }
    if overlaps == 0 && c.ranges.iter().all(|r| r.used) {
        return false;
    }
    for r in c.ranges.iter_mut() {
        if !r.used || r.pml4 != pml4 {
            continue;
        }
        if r.end < s || r.start > e {
            continue;
        }
        r.used = false;
    }
    let Some(slot) = c.ranges.iter().position(|r| !r.used) else {
        return false;
    };
    c.ranges[slot] = UffdRange { used: true, pml4, start: s, end: e };
    true
}

/// Remove `[start, end)` from this object's registrations, splitting an
/// enclosing range.  Returns the number of intervals touched.  `ENOMEM` is
/// possible only when a split needs a range slot and the table is full.
fn range_remove(
    c: &mut Uffd, pml4: u64, start: u64, end: u64,
) -> Result<usize, i32> {
    let mut splits = 0usize;
    let mut touched = 0usize;
    for r in c.ranges.iter() {
        if !r.used || r.pml4 != pml4 || r.end <= start || r.start >= end {
            continue;
        }
        touched += 1;
        if r.start < start && r.end > end {
            splits += 1;
        }
    }
    if splits == 0 && touched == 0 {
        return Ok(0);
    }
    let mut free = [0usize; RANGES_MAX];
    let mut nfree = 0usize;
    for (i, r) in c.ranges.iter().enumerate() {
        if !r.used {
            free[nfree] = i;
            nfree += 1;
        }
    }
    if nfree < splits {
        return Err(ENOMEM);
    }
    let mut fi = 0usize;
    for i in 0..RANGES_MAX {
        let r = c.ranges[i];
        if !r.used || r.pml4 != pml4 || r.end <= start || r.start >= end {
            continue;
        }
        if r.start < start && r.end > end {
            let right = UffdRange {
                used: true,
                pml4,
                start: end,
                end: r.end,
            };
            c.ranges[i].end = start;
            c.ranges[free[fi]] = right;
            fi += 1;
        } else if r.start < start {
            c.ranges[i].end = start;
        } else if r.end > end {
            c.ranges[i].start = end;
        } else {
            c.ranges[i].used = false;
        }
    }
    Ok(touched)
}

fn collect_waiters(
    c: &mut Uffd,
    pml4: Option<u64>,
    start: u64,
    end: u64,
    explicit: bool,
    batch: &mut WakeBatch,
) {
    for w in c.waiters.iter_mut() {
        if !w.used {
            continue;
        }
        if let Some(p) = pml4 {
            if w.pml4 != p {
                continue;
            }
        }
        if w.page < start || w.page >= end {
            continue;
        }
        if explicit {
            w.woken = true;
        }
        batch.add(w.pid);
    }
}

fn event_queued(c: &Uffd, pml4: u64, page: u64) -> bool {
    let n = c.ev_count as usize;
    for i in 0..n {
        let e = c.events[(c.ev_head as usize + i) % EVENTS_MAX];
        if e.pml4 == pml4 && e.address == page {
            return true;
        }
    }
    false
}

fn push_event(c: &mut Uffd, pml4: u64, page: u64, flags: u64, ptid: u32) -> bool {
    if c.ev_count as usize >= EVENTS_MAX {
        return false;
    }
    let tail = c.ev_tail as usize;
    c.events[tail] = UffdEvent { pml4, address: page, flags, ptid };
    c.ev_tail = ((tail + 1) % EVENTS_MAX) as u8;
    c.ev_count += 1;
    true
}

fn waiter_register(c: &mut Uffd, pid: u32, pml4: u64, page: u64, deadline: u64) {
    for w in c.waiters.iter_mut() {
        if w.used && w.pid == pid {
            w.pml4 = pml4;
            w.page = page;
            w.deadline = deadline;
            return;
        }
    }
    for w in c.waiters.iter_mut() {
        if !w.used {
            *w = UffdWaiter {
                used: true,
                pid,
                pml4,
                page,
                woken: false,
                deadline,
            };
            return;
        }
    }
}

fn waiter_take_woken(c: &mut Uffd, pid: u32) -> bool {
    for w in c.waiters.iter_mut() {
        if w.used && w.pid == pid {
            let woken = w.woken;
            w.woken = false;
            return woken;
        }
    }
    false
}

unsafe fn waiter_clear(cid: usize, pid: u32) {
    let _g = UFFD_LOCK.lock();
    if cid >= UFFD_MAX {
        return;
    }
    for w in UFFDS[cid].waiters.iter_mut() {
        if w.used && w.pid == pid {
            w.used = false;
        }
    }
}

// ---------------------------------------------------------------------------
// Descriptor lifetime
// ---------------------------------------------------------------------------

/// Allocate a userfaultfd object.  `None` means the bounded object table is
/// full; the caller reports `EMFILE`.
pub unsafe fn create() -> Option<u16> {
    let _g = UFFD_LOCK.lock();
    for (i, c) in UFFDS.iter_mut().enumerate() {
        if c.used {
            continue;
        }
        let epoch = c.epoch.wrapping_add(1);
        *c = Uffd::NEW;
        c.used = true;
        c.epoch = epoch.max(1);
        return Some(i as u16);
    }
    None
}

/// Last reference to the descriptor: unregister every range, drop queued
/// events and release blocked faulting tasks.
pub unsafe fn release(id: u16) {
    let cid = id as usize;
    if cid >= UFFD_MAX {
        return;
    }
    let mut batch = WakeBatch::new();
    {
        let _g = UFFD_LOCK.lock();
        let c = &mut UFFDS[cid];
        if !c.used {
            return;
        }
        collect_waiters(c, None, 0, u64::MAX, false, &mut batch);
        let epoch = c.epoch.wrapping_add(1).max(1);
        *c = Uffd::NEW;
        c.epoch = epoch;
    }
    wake_pids(&batch);
}

pub unsafe fn events_pending(id: u16) -> bool {
    let cid = id as usize;
    if cid >= UFFD_MAX {
        return false;
    }
    let _g = UFFD_LOCK.lock();
    let c = &UFFDS[cid];
    c.used && c.ev_count != 0
}

/// `read(2)` returns exactly one 32-byte `struct uffd_msg`.
pub unsafe fn read(id: u16, pml4: u64, ptr: u64, len: usize, nonblock: bool) -> i64 {
    if len < 32 {
        return EINVAL as i64;
    }
    let cid = id as usize;
    if cid >= UFFD_MAX {
        return EBADF as i64;
    }
    loop {
        let ev = {
            let _g = UFFD_LOCK.lock();
            let c = &mut UFFDS[cid];
            if !c.used {
                return EBADF as i64;
            }
            if c.ev_count == 0 {
                None
            } else {
                let head = c.ev_head as usize;
                let e = c.events[head];
                c.ev_head = ((head + 1) % EVENTS_MAX) as u8;
                c.ev_count -= 1;
                Some(e)
            }
        };
        if let Some(e) = ev {
            let mut b = [0u8; 32];
            b[0] = UFFD_EVENT_PAGEFAULT;
            b[8..16].copy_from_slice(&e.flags.to_le_bytes());
            b[16..24].copy_from_slice(&e.address.to_le_bytes());
            b[24..28].copy_from_slice(&e.ptid.to_le_bytes());
            if crate::linux::write_user(pml4, ptr, &b).is_err() {
                return EFAULT as i64;
            }
            return 32;
        }
        if nonblock {
            return EAGAIN as i64;
        }
        if crate::linux::signal_pending() {
            return -4; // EINTR
        }
        crate::linux::block_ticks(2);
    }
}

// ---------------------------------------------------------------------------
// ioctl
// ---------------------------------------------------------------------------

pub unsafe fn ioctl(id: u16, cmd: u32, arg: u64, pml4: u64) -> i64 {
    let cid = id as usize;
    if cid >= UFFD_MAX {
        return EBADF as i64;
    }
    {
        let _g = UFFD_LOCK.lock();
        let c = &UFFDS[cid];
        if !c.used {
            return EBADF as i64;
        }
        // Linux: every command except UFFDIO_API requires a completed
        // UFFDIO_API handshake.
        if cmd != UFFDIO_API && !c.api_done {
            return EINVAL as i64;
        }
    }
    match cmd {
        UFFDIO_API => api(cid, arg, pml4),
        UFFDIO_REGISTER => register(cid, arg, pml4),
        UFFDIO_UNREGISTER => unregister(cid, arg, pml4),
        UFFDIO_WAKE => wake(cid, arg, pml4),
        UFFDIO_COPY => fill(cid, arg, pml4, false),
        UFFDIO_ZEROPAGE => fill(cid, arg, pml4, true),
        _ => ENOTTY as i64,
    }
}

unsafe fn api(cid: usize, arg: u64, pml4: u64) -> i64 {
    let mut b = [0u8; 24];
    if crate::linux::copy_from_user(pml4, arg, &mut b).is_err() {
        return EFAULT as i64;
    }
    let wanted_api = u64_at(&b, 0);
    let wanted_features = u64_at(&b, 8);
    let zero = [0u8; 24];
    if wanted_api != UFFD_API || wanted_features & !SUPPORTED_FEATURES != 0 {
        let _ = crate::linux::write_user(pml4, arg, &zero);
        return EINVAL as i64;
    }
    {
        let _g = UFFD_LOCK.lock();
        let c = &mut UFFDS[cid];
        if !c.used {
            return EBADF as i64;
        }
        if c.api_done {
            drop(_g);
            let _ = crate::linux::write_user(pml4, arg, &zero);
            return EINVAL as i64;
        }
        c.api_done = true;
        c.features = wanted_features & SUPPORTED_FEATURES;
    }
    // Linux reports the kernel's whole available feature set and ioctl set;
    // `features` in the request only enables the optional ones.
    b[0..8].copy_from_slice(&wanted_api.to_le_bytes());
    b[8..16].copy_from_slice(&SUPPORTED_FEATURES.to_le_bytes());
    b[16..24].copy_from_slice(&UFFD_API_IOCTLS.to_le_bytes());
    if crate::linux::write_user(pml4, arg, &b).is_err() {
        return EFAULT as i64;
    }
    0
}

unsafe fn register(cid: usize, arg: u64, pml4: u64) -> i64 {
    // Linux reads only the first 24 of 32 bytes (the last 8 are the `ioctls`
    // output field), so a read-only mapping works.
    let mut b = [0u8; 24];
    if crate::linux::copy_from_user(pml4, arg, &mut b).is_err() {
        return EFAULT as i64;
    }
    let start = u64_at(&b, 0);
    let len = u64_at(&b, 8);
    let mode = u64_at(&b, 16);
    // UFFDIO_REGISTER_MODE_WP/MINOR are legal mode bits in the API but this
    // kernel implements neither, so they are rejected like a Linux built
    // without the corresponding config option.
    if mode == 0 || mode & !0x7 != 0 || mode & !UFFDIO_REGISTER_MODE_MISSING != 0 {
        return EINVAL as i64;
    }
    let (start, end) = match check_aligned_range(start, len) {
        Ok(v) => v,
        Err(e) => return e as i64,
    };
    if let Err(e) = crate::linux::uffd_check_range(pml4, start, end, true) {
        return e as i64;
    }
    {
        let _g = UFFD_LOCK.lock();
        if !UFFDS[cid].used {
            return EBADF as i64;
        }
        // Linux allows only one userfaultfd object to own a VMA.
        for (j, other) in UFFDS.iter().enumerate() {
            if j == cid || !other.used {
                continue;
            }
            for r in other.ranges.iter() {
                if r.used && r.pml4 == pml4 && r.end > start && r.start < end {
                    return -16; // EBUSY
                }
            }
        }
        if !range_add(&mut UFFDS[cid], pml4, start, end) {
            return ENOMEM as i64;
        }
    }
    let ioctls = UFFD_RANGE_IOCTLS.to_le_bytes();
    if crate::linux::write_user(pml4, arg + 24, &ioctls).is_err() {
        return EFAULT as i64;
    }
    0
}

unsafe fn unregister(cid: usize, arg: u64, pml4: u64) -> i64 {
    let mut b = [0u8; 16];
    if crate::linux::copy_from_user(pml4, arg, &mut b).is_err() {
        return EFAULT as i64;
    }
    let (start, end) = match check_aligned_range(u64_at(&b, 0), u64_at(&b, 8)) {
        Ok(v) => v,
        Err(e) => return e as i64,
    };
    // Linux requires at least one compatible VMA in the range but tolerates
    // holes; unregistering an ordinary mapped-but-unregistered range succeeds
    // as a no-op.
    if let Err(e) = crate::linux::uffd_check_unregister(pml4, start, end) {
        return e as i64;
    }
    let mut batch = WakeBatch::new();
    {
        let _g = UFFD_LOCK.lock();
        let c = &mut UFFDS[cid];
        if !c.used {
            return EBADF as i64;
        }
        match range_remove(c, pml4, start, end) {
            Ok(_) => {}
            Err(e) => return e as i64,
        }
        collect_waiters(c, Some(pml4), start, end, false, &mut batch);
    }
    wake_pids(&batch);
    0
}

unsafe fn wake(cid: usize, arg: u64, pml4: u64) -> i64 {
    let mut b = [0u8; 16];
    if crate::linux::copy_from_user(pml4, arg, &mut b).is_err() {
        return EFAULT as i64;
    }
    let (start, end) = match check_aligned_range(u64_at(&b, 0), u64_at(&b, 8)) {
        Ok(v) => v,
        Err(e) => return e as i64,
    };
    let mut batch = WakeBatch::new();
    {
        let _g = UFFD_LOCK.lock();
        let c = &mut UFFDS[cid];
        if !c.used {
            return EBADF as i64;
        }
        collect_waiters(c, Some(pml4), start, end, true, &mut batch);
    }
    wake_pids(&batch);
    0
}

/// Check that `page` is registered in `cid` for this mm and in no other
/// object.  Linux's `mfill_atomic` returns `EINVAL` when the VMA is not in a
/// missing-mode registration of the calling context.
unsafe fn check_dst(cid: usize, pml4: u64, page: u64) -> Result<(), i32> {
    let _g = UFFD_LOCK.lock();
    if !UFFDS[cid].used {
        return Err(EBADF);
    }
    for (j, other) in UFFDS.iter().enumerate() {
        if j == cid || !other.used {
            continue;
        }
        if range_covers(other, pml4, page) {
            return Err(EINVAL);
        }
    }
    if !range_covers(&UFFDS[cid], pml4, page) {
        return Err(EINVAL);
    }
    Ok(())
}

/// `UFFDIO_COPY` and `UFFDIO_ZEROPAGE`.  The ioctl convention is Linux's:
/// on success the output field is the byte count and the ioctl returns 0; on
/// a partial run it is the byte count and the ioctl returns `EAGAIN`; on the
/// first failing page it is the negative errno and the ioctl returns that
/// errno.
unsafe fn fill(cid: usize, arg: u64, pml4: u64, zero: bool) -> i64 {
    let mut b = [0u8; 32];
    if crate::linux::copy_from_user(pml4, arg, &mut b).is_err() {
        return EFAULT as i64;
    }
    // `struct uffdio_copy` is {dst, src, len, mode, copy}; `struct
    // uffdio_zeropage` is {range{start,len}, mode, zeropage}.  The two input
    // layouts differ after the first 8 bytes: len is at 16 for COPY and at 8
    // for ZEROPAGE, mode at 24 versus 16.
    let (dst, src, len, mode, out_off) = if zero {
        (u64_at(&b, 0), 0, u64_at(&b, 8), u64_at(&b, 16), 24)
    } else {
        (u64_at(&b, 0), u64_at(&b, 8), u64_at(&b, 16), u64_at(&b, 24), 32)
    };
    let allowed_mode = if zero {
        UFFDIO_ZEROPAGE_MODE_DONTWAKE
    } else {
        UFFDIO_COPY_MODE_DONTWAKE
    };
    if mode & !allowed_mode != 0 {
        return EINVAL as i64;
    }
    let dst_end = match check_aligned_range(dst, len) {
        Ok((_, e)) => e,
        Err(e) => return e as i64,
    };
    if !zero {
        if let Err(e) = check_unaligned_src(src, len) {
            return e as i64;
        }
    }
    let mut done = 0u64;
    let mut err = 0i32;
    while dst + done < dst_end {
        let va = dst + done;
        if let Err(e) = check_dst(cid, pml4, va) {
            err = e;
            break;
        }
        let info = match crate::linux::uffd_vma_info(pml4, va) {
            Some(v) if v.anon_private => v,
            _ => {
                err = EINVAL;
                break;
            }
        };
        // Allocate and fill outside the install lock: copy_from_user may take
        // VMA/page-cache locks for the source page.
        let pa = if zero {
            pmm::alloc_zeroed_page()
        } else {
            pmm::alloc_page()
        };
        let Some(pa) = pa else {
            err = ENOMEM;
            break;
        };
        if !zero {
            let buf = core::slice::from_raw_parts_mut(
                vmm::phys_to_virt(pa) as *mut u8,
                4096,
            );
            if crate::linux::copy_from_user(pml4, src + done, buf).is_err() {
                pmm::free_page(pa);
                err = EFAULT;
                break;
            }
        }
        let mut mapped = false;
        {
            let _g = UFFD_IO_LOCK.lock();
            let mut present = false;
            if let Some(pte) = vmm::leaf_pte_ptr(pml4, va) {
                present = *pte != 0;
            }
            if present {
                err = EEXIST;
            } else {
                let mut flags = vmm::PRESENT | vmm::USER;
                if info.writable {
                    flags |= vmm::WRITE;
                }
                if !info.exec {
                    flags |= vmm::NX;
                }
                if vmm::map_page(pml4, va, pa, flags, || pmm::alloc_zeroed_page()) {
                    mapped = true;
                } else {
                    err = ENOMEM;
                }
            }
        }
        if !mapped {
            pmm::free_page(pa);
            break;
        }
        done += 4096;
    }

    let (field, ret) = if err == 0 {
        (len as i64, 0i64)
    } else if done == 0 {
        (err as i64, err as i64)
    } else {
        (done as i64, EAGAIN as i64)
    };
    if crate::linux::write_user(pml4, arg + out_off as u64, &field.to_le_bytes()).is_err() {
        return EFAULT as i64;
    }
    if done != 0 && mode & allowed_mode == 0 {
        let mut batch = WakeBatch::new();
        {
            let _g = UFFD_LOCK.lock();
            let c = &mut UFFDS[cid];
            if c.used {
                collect_waiters(c, Some(pml4), dst, dst + done, false, &mut batch);
            }
        }
        wake_pids(&batch);
    }
    ret
}

// ---------------------------------------------------------------------------
// mm lifecycle hooks
// ---------------------------------------------------------------------------

/// Remove registrations for `[start, end)` after `munmap`, `MAP_FIXED`,
/// `brk` shrink or a truncating `mremap`.
pub unsafe fn unmap_range(pml4: u64, start: u64, end: u64) {
    if end <= start {
        return;
    }
    let mut batch = WakeBatch::new();
    {
        let _g = UFFD_LOCK.lock();
        for c in UFFDS.iter_mut() {
            if !c.used {
                continue;
            }
            if range_remove(c, pml4, start, end).is_err() {
                // A split ran out of fixed slots.  Drop every overlapping
                // interval instead of leaving a registration that names
                // unmapped memory; correctness beats metadata precision.
                for r in c.ranges.iter_mut() {
                    if r.used && r.pml4 == pml4 && r.end > start && r.start < end {
                        r.used = false;
                    }
                }
                crate::kprintln!(
                    "linux: userfaultfd range table full; dropped split in [{:#x},{:#x})",
                    start, end
                );
            }
            collect_waiters(c, Some(pml4), start, end, false, &mut batch);
        }
    }
    wake_pids(&batch);
}

/// Follow a successful `mremap` that moved `old_len` bytes from `old_start`
/// to `new_start`, keeping at most `new_len` bytes.
pub unsafe fn move_range(
    pml4: u64,
    old_start: u64,
    old_end: u64,
    new_start: u64,
    new_len: u64,
) {
    if old_end <= old_start || new_len == 0 {
        return;
    }
    let mut batch = WakeBatch::new();
    {
        let _g = UFFD_LOCK.lock();
        for c in UFFDS.iter_mut() {
            if !c.used {
                continue;
            }
            let mut pieces = [(0u64, 0u64); RANGES_MAX];
            let mut n = 0usize;
            for r in c.ranges.iter() {
                if !r.used || r.pml4 != pml4 || r.end <= old_start || r.start >= old_end {
                    continue;
                }
                let s = r.start.max(old_start);
                let e = r.end.min(old_end);
                let e = e.min(old_start.saturating_add(new_len));
                if e > s && n < RANGES_MAX {
                    pieces[n] = (new_start + (s - old_start), new_start + (e - old_start));
                    n += 1;
                }
            }
            if n == 0 {
                continue;
            }
            if range_remove(c, pml4, old_start, old_end).is_err() {
                for r in c.ranges.iter_mut() {
                    if r.used && r.pml4 == pml4 && r.end > old_start && r.start < old_end {
                        r.used = false;
                    }
                }
            }
            for &(s, e) in pieces[..n].iter() {
                if !range_add(c, pml4, s, e) {
                    crate::kprintln!(
                        "linux: userfaultfd range table full during mremap; registration dropped"
                    );
                }
            }
            collect_waiters(c, Some(pml4), old_start, old_end, false, &mut batch);
        }
    }
    wake_pids(&batch);
}

/// Duplicate a registration onto a second range in the same address space.
/// `mremap(MREMAP_DONTUNMAP)` keeps the source mapping, so its registration
/// stays live while the new destination range is registered too.
pub unsafe fn copy_range(pml4: u64, start: u64, end: u64, new_start: u64, new_len: u64) {
    if end <= start || new_len == 0 {
        return;
    }
    let _g = UFFD_LOCK.lock();
    for c in UFFDS.iter_mut() {
        if !c.used {
            continue;
        }
        let mut pieces = [(0u64, 0u64); RANGES_MAX];
        let mut n = 0usize;
        for r in c.ranges.iter() {
            if !r.used || r.pml4 != pml4 || r.end <= start || r.start >= end {
                continue;
            }
            let s = r.start.max(start);
            let e = r.end.min(end).min(start.saturating_add(new_len));
            if e > s && n < RANGES_MAX {
                pieces[n] = (new_start + (s - start), new_start + (e - start));
                n += 1;
            }
        }
        for &(s, e) in pieces[..n].iter() {
            if !range_add(c, pml4, s, e) {
                crate::kprintln!(
                    "linux: userfaultfd range table full during mremap DONTUNMAP; registration dropped"
                );
            }
        }
    }
}

/// Extend a registration ending exactly at `old_end` when an in-place
/// `mremap` grows the mapped tail.  This approximates Linux's per-VMA
/// ownership: a sub-range registration that ends at the VMA boundary grows
/// with the VMA.
pub unsafe fn extend_range(pml4: u64, old_start: u64, old_end: u64, new_end: u64) {    if new_end <= old_end {
        return;
    }
    let _g = UFFD_LOCK.lock();
    for c in UFFDS.iter_mut() {
        if !c.used {
            continue;
        }
        for r in c.ranges.iter_mut() {
            if r.used && r.pml4 == pml4 && r.end == old_end && r.start >= old_start {
                r.end = new_end;
            }
        }
    }
}

/// Address-space teardown (`exit`, `execve`): drop every registration for the
/// dying mm, discard its queued pagefault events and release waiters.
pub unsafe fn on_mm_release(pml4: u64) {
    if pml4 == 0 {
        return;
    }
    let mut batch = WakeBatch::new();
    {
        let _g = UFFD_LOCK.lock();
        for c in UFFDS.iter_mut() {
            if !c.used {
                continue;
            }
            for r in c.ranges.iter_mut() {
                if r.used && r.pml4 == pml4 {
                    r.used = false;
                }
            }
            let n = c.ev_count as usize;
            let mut kept = [UffdEvent::EMPTY; EVENTS_MAX];
            let mut k = 0usize;
            for i in 0..n {
                let e = c.events[(c.ev_head as usize + i) % EVENTS_MAX];
                if e.pml4 != pml4 {
                    kept[k] = e;
                    k += 1;
                }
            }
            c.events = kept;
            c.ev_head = 0;
            c.ev_tail = k as u8;
            c.ev_count = k as u8;
            collect_waiters(c, Some(pml4), 0, u64::MAX, false, &mut batch);
        }
    }
    wake_pids(&batch);
}

// ---------------------------------------------------------------------------
// Page-fault interception
// ---------------------------------------------------------------------------

/// Deliver a missing-mode fault to the handler and wait for resolution.
///
/// Called from the Linux #PF path after the VMA permission checks and after
/// the swap decode, so a swap-in never reaches here.  Never holds
/// [`UFFD_LOCK`] across the sleep; the task is woken by the resolve paths and
/// re-checks the page on every 2 ms tick as a lost-wakeup guard.
pub unsafe fn fault(
    pml4: u64,
    page: u64,
    writable: bool,
    f: &mut TrapFrame,
) -> FaultOutcome {
    let (cid, epoch) = {
        let _g = UFFD_LOCK.lock();
        let mut found = None;
        for (i, c) in UFFDS.iter().enumerate() {
            if c.used && range_covers(c, pml4, page) {
                found = Some((i, c.epoch));
                break;
            }
        }
        let Some(v) = found else { return FaultOutcome::NotRegistered };
        v
    };
    let t = sched::current();
    let pid = if t.is_null() { 0 } else { (*t).id };
    // Linux reports the namespace-local TID in the pagefault record.  Resolve
    // it before taking UFFD_LOCK: the namespace lookup may allocate.
    let linux_tid = if t.is_null() { 0 } else { crate::linux::ns_gettid() as u32 };
    let deadline = crate::pit::ticks().saturating_add(UFFD_WAIT_MS);
    let mut published = false;
    loop {
        let mut state = 0u8; // 0 wait, 1 resolved, 2 unregistered
        {
            let _g = UFFD_LOCK.lock();
            let c = &mut UFFDS[cid];
            if !c.used || c.epoch != epoch {
                state = 2;
            } else if vmm::walk(pml4, page).is_some() {
                state = 1;
            } else if !range_covers(c, pml4, page) {
                state = 2;
            } else {
                let explicit = waiter_take_woken(c, pid);
                if (!published || explicit)
                    && (c.ev_count as usize) < EVENTS_MAX
                    && !event_queued(c, pml4, page)
                {
                    let flags = if writable { UFFD_PAGEFAULT_FLAG_WRITE } else { 0 };
                    let ptid = if c.features & UFFD_FEATURE_THREAD_ID != 0 {
                        linux_tid
                    } else {
                        0
                    };
                    if push_event(c, pml4, page, flags, ptid) {
                        published = true;
                    }
                }
                waiter_register(c, pid, pml4, page, deadline);
            }
        }
        match state {
            1 => {
                waiter_clear(cid, pid);
                return FaultOutcome::Resolved;
            }
            2 => {
                waiter_clear(cid, pid);
                return FaultOutcome::FallThrough;
            }
            _ => {}
        }
        if crate::linux::signal_pending() && crate::linux::deliver_pending_trap(f) {
            waiter_clear(cid, pid);
            return FaultOutcome::Resolved;
        }
        if crate::pit::ticks() >= deadline {
            crate::kprintln!(
                "linux: userfaultfd fault timeout pid={} addr={:#x} (no COPY/ZEROPAGE/WAKE)",
                pid, page
            );
            waiter_clear(cid, pid);
            return FaultOutcome::Fatal;
        }
        crate::linux::block_ticks(2);
    }
}
