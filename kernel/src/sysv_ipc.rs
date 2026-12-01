//! System V IPC: shared memory, semaphore sets and message queues.
//!
//! This module owns the live kernel objects and the cross-process wait
//! queues.  The syscall entry points and user-pointer plumbing live in
//! `linux.rs`; everything here is process-independent kernel state.
//!
//! Semantics implemented here:
//!
//! * `shmget`/`shmat`/`shmdt`/`shmctl`: keyed and `IPC_PRIVATE` segments,
//!   `IPC_CREAT`/`IPC_EXCL`, real shared physical pages mapped into every
//!   attaching address space, `IPC_RMID` deferred until the last detach,
//!   classic owner/group/other permissions and per-IPC-namespace lookup.
//! * `semget`/`semop`/`semctl`/`semtimedop`: value arrays, atomic operation
//!   arrays with rollback, blocking wait queues with a real deadline,
//!   `SEM_UNDO` adjustment records applied when the last address space of a
//!   process exits, and `GETVAL/GETALL/SETVAL/SETALL/GETPID/GETNCNT/GETZCNT`.
//! * `msgget`/`msgsnd`/`msgrcv`/`msgctl`: typed/prioritised messages,
//!   `MSG_NOERROR`, `MSG_EXCEPT`, `MSG_COPY`, byte-queue accounting, blocking
//!   send/receive queues and `IPC_RMID`.
//!
//! Limits are deliberately bounded (documented in `docs/LINUX_ABI.md`): 64
//! segments of at most 16 MiB with a 64 MiB system total, 64 semaphore sets
//! of at most 64 semaphores, 32 operations per `semop`, 64 message queues
//! with Linux's `MSGMAX`/`MSGMNB` (8192/16384) byte limits.
//!
//! Ownership: segment pages are mapped with the software `vmm::SHARED` bit so
//! address-space teardown never frees them; the segment frees them when the
//! last attach goes away and the segment has been removed.  A `fork` clones
//! the attach records (Linux inherits `shmat` mappings across fork) and the
//! child address space's PTEs reference the same physical pages.

use crate::pmm;
use crate::sched;
use crate::sync::IrqSpinLock;
use crate::vmm;
use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::vec::Vec;

// ---------------------------------------------------------------------------
// Limits and ABI constants
// ---------------------------------------------------------------------------

pub const IPC_CREAT: u32 = 0o1000;
pub const IPC_EXCL: u32 = 0o2000;
pub const IPC_NOWAIT: u32 = 0o4000;

const IPC_RMID: u32 = 0;
const IPC_SET: u32 = 1;
const IPC_STAT: u32 = 2;
const IPC_INFO: u32 = 3;

const SHM_RDONLY: u32 = 0o10000;
const SHM_RND: u32 = 0o20000;
const SHM_REMAP: u32 = 0o40000;
const SHM_EXEC: u32 = 0o100000;
const SHM_HUGETLB: u32 = 0o4000;
const SHM_NORESERVE: u32 = 0o10000;

const SEM_UNDO: u16 = 0x1000;
const GETPID: u32 = 11;
const GETVAL: u32 = 12;
const GETALL: u32 = 13;
const GETNCNT: u32 = 14;
const GETZCNT: u32 = 15;
const SETVAL: u32 = 16;
const SETALL: u32 = 17;

const MSG_NOERROR: u32 = 0o10000;
const MSG_EXCEPT: u32 = 0o20000;
const MSG_COPY: u32 = 0o40000;
const MSG_STAT: u32 = 11;
const MSG_STAT_ANY: u32 = 13;
const SHM_STAT: u32 = 13;
const SHM_STAT_ANY: u32 = 15;

const EPERM: i32 = -1;
const ENOENT: i32 = -2;
const EINTR: i32 = -4;
const E2BIG: i32 = -7;
const EAGAIN: i32 = -11;
const ENOMEM: i32 = -12;
const EACCES: i32 = -13;
const EFAULT: i32 = -14;
const EBUSY: i32 = -16;
const EEXIST: i32 = -17;
const EINVAL: i32 = -22;
const ERANGE: i32 = -34;
const ENOMSG: i32 = -42;
const EIDRM: i32 = -43;
const EFBIG: i32 = -27;

/// Number of segment/queue/set slots per IPC kind.
const MAX_SHM: usize = 256;
const MAX_SEM: usize = 256;
const MAX_MSG: usize = 256;
const MAX_ATTACH: usize = 1024;

/// Segment bytes, per-segment and system-wide.
const SHM_MAX_SEG_BYTES: u64 = 16 * 1024 * 1024;
const SHM_MAX_TOTAL_BYTES: u64 = 64 * 1024 * 1024;

const SEMMSL: usize = 64;
const SEMOPM: usize = 32;
const SEMVMX: i32 = 32767;

const MSGMAX: usize = 8192;
/// Per-queue byte ceiling (`/proc/sys/kernel/msgmnb` on Linux).  Public so
/// `getrlimit(RLIMIT_MSGQUEUE)` and `/proc/<pid>/limits` report the ceiling a
/// send really hits instead of inventing a larger one.
pub const MSGMNB: usize = 16384;

/// The SysV IPC limits these syscalls enforce.  `/proc/sys/kernel/*` is
/// generated from this snapshot so `ipcs -l` and the syscall table cannot
/// disagree.
#[derive(Clone, Copy)]
pub struct Limits {
    pub shmmax: u64,
    pub shmmin: u64,
    pub shmmni: u64,
    pub shmseg: u64,
    pub shmall: u64,
    pub msgmax: u64,
    pub msgmnb: u64,
    pub msgmni: u64,
    pub semmsl: u64,
    pub semmns: u64,
    pub semopm: u64,
    pub semmni: u64,
}

pub fn limits() -> Limits {
    Limits {
        shmmax: SHM_MAX_SEG_BYTES,
        shmmin: 4096,
        shmmni: MAX_SHM as u64,
        shmseg: MAX_ATTACH as u64,
        shmall: SHM_MAX_TOTAL_BYTES / 4096,
        msgmax: MSGMAX as u64,
        msgmnb: MSGMNB as u64,
        msgmni: MAX_MSG as u64,
        semmsl: SEMMSL as u64,
        semmns: (MAX_SEM * SEMMSL) as u64,
        semopm: SEMOPM as u64,
        semmni: MAX_SEM as u64,
    }
}

/// Per-task wait registration table.  Task ids are dense slots below
/// `sched::MAX_TASKS`, exactly like the futex tables.
const WAIT_SLOTS: usize = sched::MAX_TASKS;
const WAIT_INVALID: u32 = !0;

pub(crate) const WK_SEM_DOWN: u8 = 1;
pub(crate) const WK_SEM_ZERO: u8 = 2;
pub(crate) const WK_MSG_RECV: u8 = 3;
pub(crate) const WK_MSG_SEND: u8 = 4;
/// POSIX mqueue waiters use their own kind space so the two subsystems
/// cannot cross-wake each other.
pub(crate) const WK_MQ_RECV: u8 = 0x11;
pub(crate) const WK_MQ_SEND: u8 = 0x12;

// ---------------------------------------------------------------------------
// Cross-process wait queue
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct Waiter {
    used: bool,
    kind: u8,
    _pad: u8,
    id: u32,
    /// Semaphore index for `GETNCNT`/`GETZCNT`, zero otherwise.
    aux: u16,
    slot: u32,
}

const EMPTY_WAITER: Waiter = Waiter {
    used: false,
    kind: 0,
    _pad: 0,
    id: 0,
    aux: 0,
    slot: 0,
};

static WAIT_LOCK: IrqSpinLock = IrqSpinLock::new();
static mut WAITERS: [Waiter; WAIT_SLOTS] = [EMPTY_WAITER; WAIT_SLOTS];
static mut WAKE_SLOT: [bool; WAIT_SLOTS] = [false; WAIT_SLOTS];

pub(crate) struct WaitToken {
    slot: u32,
}

/// Register the current task as a waiter and mark it sleeping.  The caller
/// must hold the subsystem lock (which also keeps interrupts disabled) so a
/// waker cannot observe the condition between its check and this
/// registration.  The caller must drop that lock and call
/// `sched::schedule()` afterwards.
pub(crate) unsafe fn wait_begin(
    kind: u8,
    id: u32,
    aux: u16,
    deadline: Option<u64>,
) -> Result<WaitToken, i32> {
    let slot = sched::current_pid();
    if slot as usize >= WAIT_SLOTS {
        return Err(EBUSY);
    }
    let _g = WAIT_LOCK.lock();
    let w = &mut WAITERS[slot as usize];
    if w.used {
        return Err(EBUSY);
    }
    *w = Waiter {
        used: true,
        kind,
        _pad: 0,
        id,
        aux,
        slot,
    };
    WAKE_SLOT[slot as usize] = false;
    sched::prepare_sleep(deadline.unwrap_or(u64::MAX));
    Ok(WaitToken { slot })
}

/// Clear this task's waiter record and report whether a waker woke it.  Safe
/// to call after a timeout or a signal; a still-registered record is removed.
pub(crate) unsafe fn wait_end(tok: WaitToken) -> bool {
    let _g = WAIT_LOCK.lock();
    let i = tok.slot as usize;
    if i >= WAIT_SLOTS {
        return false;
    }
    if WAITERS[i].used && WAITERS[i].slot == tok.slot {
        WAITERS[i].used = false;
    }
    let woken = WAKE_SLOT[i];
    WAKE_SLOT[i] = false;
    woken
}

/// Wake every waiter registered on `id` for any of the supplied kinds.
/// Called with the owning subsystem lock held, after the condition changed.
pub(crate) fn wake_waiters(kinds: &[u8], id: u32) {
    unsafe {
        let _g = WAIT_LOCK.lock();
        for w in WAITERS.iter_mut() {
            if !w.used || w.id != id || !kinds.contains(&w.kind) {
                continue;
            }
            let slot = w.slot;
            if (slot as usize) >= WAIT_SLOTS {
                w.used = false;
                continue;
            }
            w.used = false;
            WAKE_SLOT[slot as usize] = true;
            // Deferred wake is safe from address-space teardown and any
            // context that may already hold the scheduler lock; the next
            // schedule()/PIT tick drains it.
            sched::defer_wake(slot);
        }
    }
}

/// Count waiters of one kind on a semaphore index without waking them.
unsafe fn count_waiters(kind: u8, id: u32, aux: u16) -> u32 {
    let _g = WAIT_LOCK.lock();
    let mut n = 0;
    for w in WAITERS.iter() {
        if w.used && w.kind == kind && w.id == id && w.aux == aux {
            n += 1;
        }
    }
    n
}

// ---------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------

fn try_vec(len: usize) -> Result<Vec<u8>, i32> {
    let mut v = Vec::new();
    v.try_reserve_exact(len).map_err(|_| ENOMEM)?;
    v.resize(len, 0);
    Ok(v)
}

unsafe fn read_u64(pml4: u64, ptr: u64) -> Result<u64, i32> {
    if ptr == 0 {
        return Err(EFAULT);
    }
    let mut b = [0u8; 8];
    crate::linux::copy_from_user(pml4, ptr, &mut b)?;
    Ok(u64::from_le_bytes(b))
}

unsafe fn read_timespec_deadline(pml4: u64, ptr: u64) -> Result<Option<u64>, i32> {
    if ptr == 0 {
        return Ok(None);
    }
    let mut b = [0u8; 16];
    crate::linux::copy_from_user(pml4, ptr, &mut b)?;
    let sec = i64::from_le_bytes(b[0..8].try_into().unwrap());
    let nsec = i64::from_le_bytes(b[8..16].try_into().unwrap());
    if sec < 0 || nsec < 0 || nsec >= 1_000_000_000 {
        return Err(EINVAL);
    }
    let ms = (sec as u64)
        .saturating_mul(1000)
        .saturating_add((nsec as u64).saturating_add(999_999) / 1_000_000);
    Ok(Some(crate::pit::ticks().saturating_add(ms)))
}

pub(crate) fn wait_timed_out(deadline: Option<u64>) -> bool {
    match deadline {
        Some(d) => crate::pit::ticks() >= d,
        None => false,
    }
}

fn now_sec() -> i64 {
    let ms = crate::rtc::unix_ms();
    if ms != 0 {
        (ms / 1000) as i64
    } else {
        (crate::pit::uptime_ms() / 1000) as i64
    }
}

fn id_encode(index: usize, seq: u16) -> i32 {
    ((seq as i32) << 16) | index as i32
}

fn id_decode(id: i32, max: usize) -> Option<(usize, u16)> {
    if id < 0 {
        return None;
    }
    let idx = (id & 0xffff) as usize;
    if idx >= max {
        return None;
    }
    Some((idx, ((id >> 16) & 0xffff) as u16))
}

/// Classic IPC permission check.  Root bypasses the mode bits; otherwise
/// owner/group/other classes are selected from the caller's effective IDs.
fn ipc_perms(mode: u16, uid: u32, gid: u32, want_read: bool, want_write: bool) -> bool {
    let c = crate::cred::current();
    if c.euid == 0 {
        return true;
    }
    let bits = if c.euid == uid {
        (mode >> 6) & 7
    } else if c.in_group(gid) {
        (mode >> 3) & 7
    } else {
        mode & 7
    };
    let read_ok = bits & 4 != 0;
    let write_ok = bits & 2 != 0;
    (!want_read || read_ok) && (!want_write || write_ok)
}

fn ipc_owner_ok(uid: u32) -> bool {
    let c = crate::cred::current();
    c.euid == 0 || c.euid == uid
}

unsafe fn current_pid() -> u32 {
    let t = sched::current();
    if t.is_null() {
        0
    } else if (*t).thread != 0 {
        (*t).tgid
    } else {
        (*t).id
    }
}

/// The kernel-side address-space cursor lives in the thread-group leader.
unsafe fn group_mmap_next() -> *mut u64 {
    let t = sched::current();
    if t.is_null() {
        return core::ptr::null_mut();
    }
    if (*t).thread != 0 {
        match sched::task_mut((*t).tgid) {
            Some(g) => &mut (*g).mmap_next,
            None => &mut (*t).mmap_next,
        }
    } else {
        &mut (*t).mmap_next
    }
}

/// Serialize the x86_64 `struct ipc64_perm` (48 bytes) into `out`.
fn write_perm(
    out: &mut [u8],
    key: u32,
    uid: u32,
    gid: u32,
    cuid: u32,
    cgid: u32,
    mode: u16,
    seq: u16,
) {
    out[0..4].copy_from_slice(&key.to_le_bytes());
    out[4..8].copy_from_slice(&uid.to_le_bytes());
    out[8..12].copy_from_slice(&gid.to_le_bytes());
    out[12..16].copy_from_slice(&cuid.to_le_bytes());
    out[16..20].copy_from_slice(&cgid.to_le_bytes());
    out[20..24].copy_from_slice(&(mode as u32).to_le_bytes());
    out[24..26].copy_from_slice(&seq.to_le_bytes());
    // __pad2 (26..28), __unused1 (32..40), __unused2 (40..48) stay zero.
}

/// Read the mutable `ipc64_perm` fields from an `IPC_SET` buffer.
unsafe fn read_perm_set(pml4: u64, ptr: u64) -> Result<(u32, u32, u16), i32> {
    if ptr == 0 {
        return Err(EFAULT);
    }
    let mut b = [0u8; 48];
    crate::linux::copy_from_user(pml4, ptr, &mut b)?;
    let uid = u32::from_le_bytes(b[4..8].try_into().unwrap());
    let gid = u32::from_le_bytes(b[8..12].try_into().unwrap());
    let mode = (u32::from_le_bytes(b[20..24].try_into().unwrap()) & 0x1ff) as u16;
    Ok((uid, gid, mode))
}

// ---------------------------------------------------------------------------
// Shared memory
// ---------------------------------------------------------------------------

struct ShmSeg {
    used: bool,
    key: u32,
    seq: u16,
    ns: u16,
    size: u64,
    pages: Vec<u64>,
    mode: u16,
    uid: u32,
    gid: u32,
    cuid: u32,
    cgid: u32,
    cpid: u32,
    lpid: u32,
    nattch: u32,
    rmid: bool,
    atime: i64,
    dtime: i64,
    ctime: i64,
}

static SHM_LOCK: IrqSpinLock = IrqSpinLock::new();
static mut SHM: [Option<Box<ShmSeg>>; MAX_SHM] = [const { None }; MAX_SHM];
static mut SHM_TOTAL_BYTES: u64 = 0;

#[derive(Clone, Copy)]
struct ShmAttach {
    used: bool,
    pml4: u64,
    addr: u64,
    size: u64,
    id: i32,
    writable: bool,
}

const EMPTY_ATTACH: ShmAttach = ShmAttach {
    used: false,
    pml4: 0,
    addr: 0,
    size: 0,
    id: 0,
    writable: false,
};

static mut ATTACH: [ShmAttach; MAX_ATTACH] = [EMPTY_ATTACH; MAX_ATTACH];

unsafe fn shm_total_locked() -> u64 {
    SHM.iter()
        .filter_map(|s| s.as_ref())
        .filter(|s| s.used)
        .map(|s| s.size)
        .sum()
}

fn shm_lookup_ns_locked(key: u32, ns: u16) -> Option<usize> {
    for (i, slot) in unsafe { SHM.iter() }.enumerate() {
        if let Some(s) = slot {
            if s.used && s.key == key && s.ns == ns {
                return Some(i);
            }
        }
    }
    None
}

fn shm_index_valid(index: usize, seq: u16) -> bool {
    unsafe {
        match SHM.get(index) {
            Some(Some(s)) => s.used && s.seq == seq,
            _ => false,
        }
    }
}

pub fn shmget(key: u32, size: u64, flags: u32) -> Result<i32, i32> {
    // Linux accepts SHM_NORESERVE as a no-op and supports SHM_HUGETLB only on
    // hugepage-capable systems; without huge pages it reports ENOMEM.  There
    // is no hugepage pool here, so match that outcome instead of pretending.
    if flags & SHM_HUGETLB != 0 {
        return Err(ENOMEM);
    }
    let ns = crate::linux::ipc_namespace();
    let create = flags & IPC_CREAT != 0;
    let excl = flags & IPC_EXCL != 0;
    let mode = (flags & 0x1ff) as u16;
    let seg_size = (size.saturating_add(0xfff)) & !0xfff;
    unsafe {
        let _g = SHM_LOCK.lock();
        if key != 0 {
            if let Some(i) = shm_lookup_ns_locked(key, ns) {
                if create && excl {
                    return Err(EEXIST);
                }
                let s = SHM[i].as_ref().unwrap();
                if size > s.size {
                    return Err(EINVAL);
                }
                return Ok(id_encode(i, s.seq));
            }
        }
        if !create && key != 0 {
            return Err(ENOENT);
        }
        if size == 0 || seg_size == 0 || seg_size > SHM_MAX_SEG_BYTES {
            return Err(EINVAL);
        }
        if shm_total_locked().saturating_add(seg_size) > SHM_MAX_TOTAL_BYTES {
            return Err(ENOMEM);
        }
        let Some(index) = (0..MAX_SHM).find(|&i| matches!(SHM[i], None)) else {
            return Err(ENOMEM);
        };
        let npages = (seg_size / 4096) as usize;
        let mut pages = Vec::new();
        pages.try_reserve_exact(npages).map_err(|_| ENOMEM)?;
        for _ in 0..npages {
            let Some(pa) = pmm::alloc_zeroed_page() else {
                for p in pages.iter() {
                    pmm::free_page(*p);
                }
                return Err(ENOMEM);
            };
            pages.push(pa);
        }
        let seq = {
            let old = SHM[index].as_ref().map(|s| s.seq).unwrap_or(0);
            let mut s = old.wrapping_add(1);
            if s == 0 {
                s = 1;
            }
            s
        };
        let c = crate::cred::current();
        let pid = current_pid();
        SHM[index] = Some(Box::new(ShmSeg {
            used: true,
            key,
            seq,
            ns,
            size: seg_size,
            pages,
            mode: mode & 0o777,
            uid: c.euid,
            gid: c.egid,
            cuid: c.euid,
            cgid: c.egid,
            cpid: pid,
            lpid: 0,
            nattch: 0,
            rmid: false,
            atime: 0,
            dtime: 0,
            ctime: now_sec(),
        }));
        SHM_TOTAL_BYTES = shm_total_locked();
        Ok(id_encode(index, seq))
    }
}

/// Free a removed segment.  Only called when `nattch == 0` and no new
/// attach can reach it (slot cleared under the lock).
unsafe fn shm_destroy_locked(index: usize) {
    if let Some(s) = SHM[index].take() {
        for pa in s.pages.iter() {
            pmm::free_page(*pa);
        }
        SHM_TOTAL_BYTES = SHM_TOTAL_BYTES.saturating_sub(s.size);
    }
}

/// Remove an attachment record and release its segment reference.
unsafe fn shm_detach_index_locked(ai: usize, pid: u32) {
    let a = ATTACH[ai];
    ATTACH[ai].used = false;
    if let Some((index, seq)) = id_decode(a.id, MAX_SHM) {
        if let Some(Some(s)) = SHM.get_mut(index) {
            if s.used && s.seq == seq {
                s.nattch = s.nattch.saturating_sub(1);
                s.lpid = pid;
                s.dtime = now_sec();
                if s.rmid && s.nattch == 0 {
                    shm_destroy_locked(index);
                }
            }
        }
    }
}

pub fn shmat(pml4: u64, id: i32, addr: u64, flags: u32) -> Result<u64, i32> {
    let Some((index, seq)) = id_decode(id, MAX_SHM) else {
        return Err(EINVAL);
    };
    unsafe {
        let _g = SHM_LOCK.lock();
        let Some(Some(s)) = SHM.get(index) else {
            return Err(EINVAL);
        };
        if !s.used || s.seq != seq {
            return Err(EINVAL);
        }
        // Linux keeps an IPC_RMID-marked segment attachable until its last
        // attachment detaches; the segment is destroyed when nattch reaches
        // zero.  This matters for Mesa's swrast display targets, which call
        // shmctl(IPC_RMID) immediately after their own shmat and then hand
        // the shmid to the X server through XShmAttach.
        let readonly = flags & SHM_RDONLY != 0;
        if !ipc_perms(s.mode, s.uid, s.gid, true, !readonly) {
            return Err(EACCES);
        }
        let writable = !readonly;
        let exec = flags & SHM_EXEC != 0;
        let len = s.size;
        // Pick the attach address.  An explicit address is honoured when it
        // is page-aligned (or rounded with SHM_RND) and free; otherwise the
        // high mmap arena supplies one, as with mmap(NULL).
        let mut base = addr;
        if base != 0 {
            if flags & SHM_RND != 0 {
                base &= !0xfff;
            }
            if base & 0xfff != 0 {
                return Err(EINVAL);
            }
            let Some(end) = base.checked_add(len) else {
                return Err(ENOMEM);
            };
            let in_window = (base >= crate::linux::LOW_START && end <= crate::linux::LOW_END)
                || (base >= crate::linux::HIGH_START && end <= crate::linux::HIGH_END);
            if !in_window {
                return Err(EINVAL);
            }
            if flags & SHM_REMAP != 0 {
                // Take over the range: drop any previous user mapping and
                // detach a shm attach that lives entirely inside it.
                let mut va = base;
                while va < end {
                    if vmm::walk(pml4, va).is_some() {
                        let _ = vmm::unmap_page(pml4, va);
                    }
                    va += 4096;
                }
                for ai in 0..MAX_ATTACH {
                    let a = ATTACH[ai];
                    if a.used
                        && a.pml4 == pml4
                        && a.addr >= base
                        && a.addr + a.size <= end
                    {
                        shm_detach_index_locked(ai, current_pid());
                    }
                }
            } else {
                let mut va = base;
                while va < end {
                    if vmm::walk(pml4, va).is_some() {
                        return Err(EINVAL);
                    }
                    va += 4096;
                }
            }
        } else {
            let cur = group_mmap_next();
            if cur.is_null() {
                return Err(ENOMEM);
            }
            let Some(b) = (*cur).checked_sub(len) else {
                return Err(ENOMEM);
            };
            let b = b & !0xfff;
            if b < crate::linux::HIGH_START {
                return Err(ENOMEM);
            }
            *cur = b;
            base = b;
        }
        let Some(ai) = (0..MAX_ATTACH).find(|&i| !ATTACH[i].used) else {
            return Err(ENOMEM);
        };
        // Map the segment's pages read/write (or read-only) into the caller.
        for (i, pa) in s.pages.iter().enumerate() {
            let va = base + (i as u64) * 4096;
            let mut pte_flags = vmm::PRESENT | vmm::USER | vmm::SHARED | vmm::NX;
            if writable {
                pte_flags |= vmm::WRITE;
            }
            if exec {
                pte_flags &= !vmm::NX;
            }
            if !vmm::map_page(pml4, va, *pa, pte_flags, || pmm::alloc_zeroed_page()) {
                for j in 0..i {
                    let _ = vmm::unmap_page(pml4, base + (j as u64) * 4096);
                }
                return Err(ENOMEM);
            }
        }
        ATTACH[ai] = ShmAttach {
            used: true,
            pml4,
            addr: base,
            size: len,
            id,
            writable,
        };
        let pid = current_pid();
        let s = SHM[index].as_mut().unwrap();
        s.nattch = s.nattch.saturating_add(1);
        s.lpid = pid;
        s.atime = now_sec();
        Ok(base)
    }
}

pub fn shmdt(pml4: u64, addr: u64) -> Result<i32, i32> {
    if addr & 0xfff != 0 {
        return Err(EINVAL);
    }
    unsafe {
        let _g = SHM_LOCK.lock();
        let Some(ai) = (0..MAX_ATTACH).find(|&i| {
            ATTACH[i].used && ATTACH[i].pml4 == pml4 && ATTACH[i].addr == addr
        }) else {
            return Err(EINVAL);
        };
        let a = ATTACH[ai];
        let mut va = a.addr;
        while va < a.addr + a.size {
            let _ = vmm::unmap_page(pml4, va);
            vmm::flush_page(va);
            va += 4096;
        }
        shm_detach_index_locked(ai, current_pid());
        Ok(0)
    }
}

pub fn shmctl(pml4: u64, id: i32, cmd: u32, buf: u64) -> Result<i32, i32> {
    unsafe {
        let _g = SHM_LOCK.lock();
        if cmd == IPC_INFO {
            // `struct shminfo` (glibc x86_64: 72 bytes of `long`).  The values
            // are the limits `shmget` actually enforces, not arbitrary
            // numbers; the return value is the highest live index like Linux.
            let out = shminfo_bytes();
            crate::linux::write_user(pml4, buf, &out)?;
            return Ok(highest_shm_index_locked());
        }
        if cmd == 14 {
            // SHM_INFO: `struct shm_info` (48 bytes of `int`).  There is no
            // swap, so `shm_rss` equals `shm_tot` and the swap counters are
            // zero - which is exactly what Linux reports on a swapless system.
            let out = shm_info_bytes_locked();
            crate::linux::write_user(pml4, buf, &out)?;
            return Ok(highest_shm_index_locked());
        }
        if cmd == SHM_STAT || cmd == SHM_STAT_ANY {
            let index = (id & 0xffff) as usize;
            let Some(Some(s)) = SHM.get(index) else {
                return Err(EINVAL);
            };
            if !s.used {
                return Err(EINVAL);
            }
            if cmd == SHM_STAT && !ipc_perms(s.mode, s.uid, s.gid, true, false) {
                return Err(EACCES);
            }
            let out = shm_stat_bytes(s);
            crate::linux::write_user(pml4, buf, &out)?;
            return Ok(id_encode(index, s.seq));
        }
        let Some((index, seq)) = id_decode(id, MAX_SHM) else {
            return Err(EINVAL);
        };
        let Some(Some(s)) = SHM.get_mut(index) else {
            return Err(EINVAL);
        };
        if !s.used || s.seq != seq {
            return Err(EINVAL);
        }
        match cmd {
            IPC_RMID => {
                if !ipc_owner_ok(s.uid) {
                    return Err(EPERM);
                }
                s.rmid = true;
                if s.nattch == 0 {
                    shm_destroy_locked(index);
                }
                Ok(0)
            }
            IPC_SET => {
                if !ipc_owner_ok(s.uid) {
                    return Err(EPERM);
                }
                let (uid, gid, mode) = read_perm_set(pml4, buf)?;
                s.mode = mode;
                // Only a privileged caller may change ownership; the caller
                // is the owner here, so keep uid/gid unchanged unless root.
                if crate::cred::current().euid == 0 {
                    s.uid = uid;
                    s.gid = gid;
                }
                s.ctime = now_sec();
                Ok(0)
            }
            IPC_STAT => {
                if !ipc_perms(s.mode, s.uid, s.gid, true, false) {
                    return Err(EACCES);
                }
                let out = shm_stat_bytes(s);
                crate::linux::write_user(pml4, buf, &out)?;
                Ok(0)
            }
            // SHM_LOCK/SHM_UNLOCK: no swap, so residency is already the only
            // state.  Linux's contract is a no-op success on such systems.
            11 | 12 => {
                if !ipc_perms(s.mode, s.uid, s.gid, false, true) {
                    return Err(EACCES);
                }
                Ok(0)
            }
            _ => Err(EINVAL),
        }
    }
}

/// `struct shminfo` exactly as glibc x86_64 lays it out (72 bytes of `long`):
/// `shmmax, shmmin, shmmni, shmseg, shmall`.
///
/// The values are the limits `shmget` really enforces (`SHM_MAX_SEG_BYTES`,
/// `SHM_MAX_TOTAL_BYTES`, `MAX_SHM`, `MAX_ATTACH`) rather than invented
/// numbers, so `ipcs -l` describes this kernel truthfully.
fn shminfo_bytes() -> [u8; 72] {
    let mut out = [0u8; 72];
    out[0..8].copy_from_slice(&SHM_MAX_SEG_BYTES.to_le_bytes());
    out[8..16].copy_from_slice(&4096u64.to_le_bytes()); // shmmin: one page
    out[16..24].copy_from_slice(&(MAX_SHM as u64).to_le_bytes());
    out[24..32].copy_from_slice(&(MAX_ATTACH as u64).to_le_bytes());
    // shmall is in 4 KiB pages.
    out[32..40].copy_from_slice(&(SHM_MAX_TOTAL_BYTES / 4096).to_le_bytes());
    out
}

/// `struct shm_info` (48 bytes of `int`).  No swap exists, so `shm_rss` is
/// `shm_tot` and the swap counters are zero - the same report Linux gives on a
/// swapless machine.
unsafe fn shm_info_bytes_locked() -> [u8; 48] {
    let mut out = [0u8; 48];
    let used = SHM.iter().filter(|s| s.as_ref().map_or(false, |s| s.used)).count();
    let total = shm_total_locked();
    out[0..4].copy_from_slice(&(used as i32).to_le_bytes());
    out[8..12].copy_from_slice(&((total / 4096) as i32).to_le_bytes()); // shm_tot: pages
    out[16..20].copy_from_slice(&((total / 4096) as i32).to_le_bytes()); // shm_rss
    out[24..28].copy_from_slice(&0i32.to_le_bytes()); // shm_swp
    out
}

/// Highest live shared-memory index, the value Linux returns from
/// `IPC_INFO`/`SHM_INFO` so a caller knows where to stop iterating
/// `SHM_STAT`.  `-1` when no segment is live.
unsafe fn highest_shm_index_locked() -> i32 {
    let mut hi: i32 = -1;
    for (i, s) in SHM.iter().enumerate() {
        if s.as_ref().map_or(false, |s| s.used) {
            hi = i as i32;
        }
    }
    // `ipc_result` maps a negative return to `-errno`, and Linux's
    // IPC_INFO returns 0 when nothing is live (a negative value would be
    // reported as EPERM).  Clamping keeps the "iterate 0..=r" contract that
    // `ipcs` relies on.
    hi.max(0)
}

fn shm_stat_bytes(s: &ShmSeg) -> [u8; 112] {
    let mut out = [0u8; 112];
    write_perm(
        &mut out[0..48], s.key, s.uid, s.gid, s.cuid, s.cgid, s.mode, s.seq,
    );
    out[48..56].copy_from_slice(&s.size.to_le_bytes());
    out[56..64].copy_from_slice(&s.atime.to_le_bytes());
    out[64..72].copy_from_slice(&s.dtime.to_le_bytes());
    out[72..80].copy_from_slice(&s.ctime.to_le_bytes());
    out[80..84].copy_from_slice(&s.cpid.to_le_bytes());
    out[84..88].copy_from_slice(&s.lpid.to_le_bytes());
    out[88..96].copy_from_slice(&(s.nattch as u64).to_le_bytes());
    out
}

/// Drop every attach owned by a dying address space.  Called by
/// `linux::destroy_low_address_space` before the page tables are freed.
pub unsafe fn release_space(pml4: u64) {
    {
        let _g = SHM_LOCK.lock();
        let pid = current_pid();
        for ai in 0..MAX_ATTACH {
            let a = ATTACH[ai];
            if a.used && a.pml4 == pml4 {
                shm_detach_index_locked(ai, pid);
            }
        }
    }
    sem_release_space(pml4);
    // A closing address space may have been the last user of an unlinked
    // POSIX queue; sweep its memfd-backed descriptors now.
    crate::linux::mqueue::reap();
}

/// Inherit shared-memory attachments across `fork`.  The caller has already
/// cloned the PTEs (shared leaves keep the same physical pages) and the VMA
/// metadata; the attach table needs a parallel record so `nattch` and
/// `IPC_RMID` lifetime accounting stay correct.
pub unsafe fn fork_space(src: u64, dst: u64) -> bool {
    let _g = SHM_LOCK.lock();
    let mut clones = 0usize;
    for a in ATTACH.iter() {
        if a.used && a.pml4 == src {
            clones += 1;
        }
    }
    let free = ATTACH.iter().filter(|a| !a.used).count();
    if free < clones {
        return false;
    }
    for ai in 0..MAX_ATTACH {
        let a = ATTACH[ai];
        if !a.used || a.pml4 != src {
            continue;
        }
        let Some(bi) = (0..MAX_ATTACH).find(|&i| !ATTACH[i].used) else {
            return false;
        };
        ATTACH[bi] = ShmAttach {
            pml4: dst,
            ..a
        };
        if let Some((index, seq)) = id_decode(a.id, MAX_SHM) {
            if let Some(Some(s)) = SHM.get_mut(index) {
                if s.used && s.seq == seq {
                    s.nattch = s.nattch.saturating_add(1);
                }
            }
        }
    }
    true
}

/// Handle a direct `munmap` of an attached segment.  Linux keeps the object
/// alive until `shmdt`, but the mapping really is gone; drop the attach so
/// `nattch` and `IPC_RMID` do not leak.  Partial unmaps keep the record.
pub unsafe fn munmap_range(pml4: u64, start: u64, end: u64) {
    let _g = SHM_LOCK.lock();
    for ai in 0..MAX_ATTACH {
        let a = ATTACH[ai];
        if !a.used || a.pml4 != pml4 {
            continue;
        }
        if start <= a.addr && end >= a.addr + a.size {
            shm_detach_index_locked(ai, current_pid());
        }
    }
}

// ---------------------------------------------------------------------------
// Semaphores
// ---------------------------------------------------------------------------

struct SemSet {
    used: bool,
    key: u32,
    seq: u16,
    ns: u16,
    nsems: usize,
    values: Vec<u16>,
    mode: u16,
    uid: u32,
    gid: u32,
    cuid: u32,
    cgid: u32,
    cpid: u32,
    sempid: u32,
    otime: i64,
    ctime: i64,
}

static SEM_LOCK: IrqSpinLock = IrqSpinLock::new();
static mut SEMS: [Option<Box<SemSet>>; MAX_SEM] = [const { None }; MAX_SEM];

/// One `SEM_UNDO` adjustment owned by an address space (one per process).
#[derive(Clone, Copy)]
struct SemUndo {
    used: bool,
    pml4: u64,
    id: i32,
    sem: u16,
    /// Amount to add to `semval` when the process exits.
    adj: i32,
}

const EMPTY_UNDO: SemUndo = SemUndo {
    used: false,
    pml4: 0,
    id: 0,
    sem: 0,
    adj: 0,
};

static UNDO_LOCK: IrqSpinLock = IrqSpinLock::new();
static mut UNDO: [SemUndo; 256] = [EMPTY_UNDO; 256];

fn sem_lookup_ns_locked(key: u32, ns: u16) -> Option<usize> {
    for (i, slot) in unsafe { SEMS.iter() }.enumerate() {
        if let Some(s) = slot {
            if s.used && s.key == key && s.ns == ns {
                return Some(i);
            }
        }
    }
    None
}

fn sem_index_valid(index: usize, seq: u16) -> bool {
    unsafe {
        match SEMS.get(index) {
            Some(Some(s)) => s.used && s.seq == seq,
            _ => false,
        }
    }
}

pub fn semget(key: u32, nsems: i32, flags: u32) -> Result<i32, i32> {
    if nsems < 0 {
        return Err(EINVAL);
    }
    let ns = crate::linux::ipc_namespace();
    let create = flags & IPC_CREAT != 0;
    let excl = flags & IPC_EXCL != 0;
    let mode = (flags & 0x1ff) as u16;
    unsafe {
        let _g = SEM_LOCK.lock();
        if key != 0 {
            if let Some(i) = sem_lookup_ns_locked(key, ns) {
                if create && excl {
                    return Err(EEXIST);
                }
                let s = SEMS[i].as_ref().unwrap();
                if nsems > 0 && nsems as usize > s.nsems {
                    return Err(EINVAL);
                }
                return Ok(id_encode(i, s.seq));
            }
        }
        if !create && key != 0 {
            return Err(ENOENT);
        }
        if nsems <= 0 || nsems as usize > SEMMSL {
            return Err(EINVAL);
        }
        let Some(index) = (0..MAX_SEM).find(|&i| matches!(SEMS[i], None)) else {
            return Err(ENOMEM);
        };
        let mut values = Vec::new();
        values.try_reserve_exact(nsems as usize).map_err(|_| ENOMEM)?;
        values.resize(nsems as usize, 0);
        let seq = {
            let old = SEMS[index].as_ref().map(|s| s.seq).unwrap_or(0);
            let mut s = old.wrapping_add(1);
            if s == 0 {
                s = 1;
            }
            s
        };
        let c = crate::cred::current();
        let pid = current_pid();
        SEMS[index] = Some(Box::new(SemSet {
            used: true,
            key,
            seq,
            ns,
            nsems: nsems as usize,
            values,
            mode: mode & 0o777,
            uid: c.euid,
            gid: c.egid,
            cuid: c.euid,
            cgid: c.egid,
            cpid: pid,
            sempid: 0,
            otime: 0,
            ctime: now_sec(),
        }));
        Ok(id_encode(index, seq))
    }
}

unsafe fn sem_destroy_locked(index: usize) {
    SEMS[index] = None;
    // Undo records for a removed set can never be applied again.
    let _g = UNDO_LOCK.lock();
    for u in UNDO.iter_mut() {
        if u.used && (u.id & 0xffff) as usize == index {
            u.used = false;
        }
    }
}

fn sem_undo_add_locked(pml4: u64, id: i32, sem: u16, adj: i32) {
    unsafe {
        let _g = UNDO_LOCK.lock();
        for u in UNDO.iter_mut() {
            if u.used && u.pml4 == pml4 && u.id == id && u.sem == sem {
                u.adj = u.adj.saturating_add(adj);
                return;
            }
        }
        for u in UNDO.iter_mut() {
            if !u.used {
                *u = SemUndo {
                    used: true,
                    pml4,
                    id,
                    sem,
                    adj,
                };
                return;
            }
        }
    }
}


/// Apply this address space's `SEM_UNDO` adjustments and wake any waiter that
/// can now proceed.  Called when the last task using the address space exits.
fn sem_release_space(pml4: u64) {
    unsafe {
        loop {
            // Bounded stack copy: applying an adjustment needs SEM_LOCK and
            // the undo table must not be held across a wake.  Process the
            // table in batches so the kernel stack stays small.
            let mut pending: [SemUndo; 64] = [EMPTY_UNDO; 64];
            let mut n = 0usize;
            {
                let _g = UNDO_LOCK.lock();
                for u in UNDO.iter_mut() {
                    if u.used && u.pml4 == pml4 && n < pending.len() {
                        pending[n] = *u;
                        u.used = false;
                        n += 1;
                    }
                }
            }
            if n == 0 {
                return;
            }
            let mut wake: [u32; 64] = [0; 64];
            let mut nwake = 0usize;
            {
                let _g = SEM_LOCK.lock();
                for u in pending.iter().take(n) {
                    let Some((index, seq)) = id_decode(u.id, MAX_SEM) else {
                        continue;
                    };
                    let Some(Some(s)) = SEMS.get_mut(index) else {
                        continue;
                    };
                    if !s.used || s.seq != seq || u.sem as usize >= s.nsems {
                        continue;
                    }
                    let mut v = s.values[u.sem as usize] as i32 + u.adj;
                    if v < 0 {
                        v = 0;
                    }
                    if v > SEMVMX {
                        v = SEMVMX;
                    }
                    s.values[u.sem as usize] = v as u16;
                    s.otime = now_sec();
                    let wid = u.id as u32;
                    if nwake < wake.len() && !wake[..nwake].contains(&wid) {
                        wake[nwake] = wid;
                        nwake += 1;
                    }
                }
            }
            for id in wake.iter().take(nwake) {
                wake_waiters(&[WK_SEM_DOWN, WK_SEM_ZERO], *id);
            }
        }
    }
}

fn sem_wake(index: usize) {
    let seq = unsafe {
        match SEMS.get(index) {
            Some(Some(s)) if s.used => s.seq,
            _ => return,
        }
    };
    wake_waiters(
        &[WK_SEM_DOWN, WK_SEM_ZERO],
        id_encode(index, seq) as u32,
    );
}

/// Common `semop`/`semtimedop` body.  `ptrs` is a copied array of the raw 6
/// byte `struct sembuf` entries; `deadline` is an absolute monotonic-
/// millisecond deadline (`pit::ticks()`/`pit::uptime_ms()`, the same base as
/// Linux `CLOCK_MONOTONIC`).
/// (`None` = wait forever).
pub fn semop(
    pml4: u64,
    id: i32,
    ptrs: &[u8],
    nsops: usize,
    deadline: Option<u64>,
) -> Result<i32, i32> {
    if nsops == 0 || nsops > SEMOPM || ptrs.len() != nsops * 6 {
        if nsops > SEMOPM {
            return Err(E2BIG);
        }
        return Err(EINVAL);
    }
    let mut ops: [(u16, i16, u16); SEMOPM] = [(0, 0, 0); SEMOPM];
    for i in 0..nsops {
        let b = &ptrs[i * 6..i * 6 + 6];
        let sem = u16::from_le_bytes([b[0], b[1]]);
        let op = i16::from_le_bytes([b[2], b[3]]);
        let flg = u16::from_le_bytes([b[4], b[5]]);
        if flg & !(IPC_NOWAIT as u16 | SEM_UNDO) != 0 {
            return Err(EINVAL);
        }
        let op32 = op as i32;
        if op32 > SEMVMX || op32 < -SEMVMX {
            return Err(E2BIG);
        }
        ops[i] = (sem, op, flg);
    }
    if pml4 == 0 {
        return Err(EFAULT);
    }
    let mut waited = false;
    loop {
        let Some((index, seq)) = id_decode(id, MAX_SEM) else {
            return Err(if waited { EIDRM } else { EINVAL });
        };
        unsafe {
            let _g = SEM_LOCK.lock();
            let Some(Some(s)) = SEMS.get_mut(index) else {
                return Err(if waited { EIDRM } else { EINVAL });
            };
            if !s.used || s.seq != seq {
                return Err(if waited { EIDRM } else { EINVAL });
            }
            if !ipc_perms(s.mode, s.uid, s.gid, false, true) {
                return Err(EACCES);
            }
            // Validate indices and magnitudes before simulating.
            for &(sem, _, _) in ops.iter().take(nsops) {
                if sem as usize >= s.nsems {
                    return Err(EFBIG);
                }
            }
            // Simulate the whole array on a stack copy.
            let mut tmp = [0i32; SEMMSL];
            for i in 0..s.nsems {
                tmp[i] = s.values[i] as i32;
            }
            let mut blocked_at: Option<usize> = None;
            for i in 0..nsops {
                let (sem, op, _) = ops[i];
                let si = sem as usize;
                let op32 = op as i32;
                if op32 > 0 {
                    let nv = tmp[si] + op32;
                    if nv > SEMVMX {
                        return Err(ERANGE);
                    }
                    tmp[si] = nv;
                } else if op32 == 0 {
                    if tmp[si] != 0 {
                        blocked_at = Some(i);
                        break;
                    }
                } else {
                    if tmp[si] < -op32 {
                        blocked_at = Some(i);
                        break;
                    }
                    tmp[si] += op32;
                }
            }
            if blocked_at.is_none() {
                for i in 0..nsops {
                    let (sem, op, flg) = ops[i];
                    let si = sem as usize;
                    s.values[si] = tmp[si] as u16;
                    if flg & SEM_UNDO != 0 {
                        // Undo restores the pre-operation value.
                        sem_undo_add_locked(pml4, id, sem, -(op as i32));
                    }
                }
                s.sempid = current_pid();
                s.otime = now_sec();
                drop(_g);
                sem_wake(index);
                return Ok(0);
            }
            // A blocking operation: IPC_NOWAIT anywhere in the array makes the
            // call fail without applying the operations before it.
            if ops[blocked_at.unwrap()].2 as u32 & IPC_NOWAIT != 0 {
                return Err(EAGAIN);
            }
            if crate::linux::signal_pending() {
                return Err(EINTR);
            }
            if wait_timed_out(deadline) {
                return Err(EAGAIN);
            }
            let (bsem, _, _) = ops[blocked_at.unwrap()];
            // Ready-to-block now: release the set lock before sleeping.
            let tok = wait_begin(
                if ops[blocked_at.unwrap()].1 == 0 {
                    WK_SEM_ZERO
                } else {
                    WK_SEM_DOWN
                },
                id_encode(index, seq) as u32,
                bsem,
                deadline,
            )?;
            drop(_g);
            sched::schedule();
            let _ = wait_end(tok);
        }
        waited = true;
    }
}

pub fn semctl(pml4: u64, id: i32, semnum: i32, cmd: u32, arg: u64) -> Result<i32, i32> {
    unsafe {
        let _g = SEM_LOCK.lock();
        if cmd == 3 || cmd == 19 {
            // IPC_INFO (3) / SEM_INFO (19): both answer with `struct seminfo`.
            // SEM_INFO additionally reports live usage in semusz/semaem.
            //
            // Linux does **not** require a capability for these: they expose
            // system-wide limits and aggregate counts, which `ipcs -l` reads as
            // an ordinary user.  An earlier version of this code checked
            // `euid == 0` and broke `ipcs` for every non-root process, which
            // the probe caught (`semctl(IPC_INFO): Operation not permitted`).
            let out = seminfo_bytes_locked(cmd == 19);
            crate::linux::write_user(pml4, arg, &out)?;
            return Ok(highest_sem_index_locked());
        }
        if cmd == 18 || cmd == 20 {
            // SEM_STAT/SEM_STAT_ANY: id is an index.
            let index = (id & 0xffff) as usize;
            let Some(Some(s)) = SEMS.get(index) else {
                return Err(EINVAL);
            };
            if !s.used {
                return Err(EINVAL);
            }
            if cmd == 18 && !ipc_perms(s.mode, s.uid, s.gid, true, false) {
                return Err(EACCES);
            }
            let out = sem_stat_bytes(s);
            crate::linux::write_user(pml4, arg, &out)?;
            return Ok(id_encode(index, s.seq));
        }
        let Some((index, seq)) = id_decode(id, MAX_SEM) else {
            return Err(EINVAL);
        };
        let Some(Some(s)) = SEMS.get_mut(index) else {
            return Err(EINVAL);
        };
        if !s.used || s.seq != seq {
            return Err(EINVAL);
        }
        if cmd == IPC_RMID {
            if !ipc_owner_ok(s.uid) {
                return Err(EPERM);
            }
            let wid = id_encode(index, seq) as u32;
            sem_destroy_locked(index);
            drop(_g);
            wake_waiters(&[WK_SEM_DOWN, WK_SEM_ZERO], wid);
            return Ok(0);
        }
        let need_read = matches!(cmd, IPC_STAT | GETPID | GETVAL | GETALL | GETNCNT | GETZCNT);
        let need_write = matches!(cmd, IPC_SET | SETVAL | SETALL);
        if need_read && !ipc_perms(s.mode, s.uid, s.gid, true, false) {
            return Err(EACCES);
        }
        if need_write && !ipc_perms(s.mode, s.uid, s.gid, false, true) {
            return Err(EACCES);
        }
        match cmd {
            IPC_STAT => {
                let out = sem_stat_bytes(s);
                crate::linux::write_user(pml4, arg, &out)?;
                Ok(0)
            }
            IPC_SET => {
                if !ipc_owner_ok(s.uid) {
                    return Err(EPERM);
                }
                let (uid, gid, mode) = read_perm_set(pml4, arg)?;
                s.mode = mode;
                if crate::cred::current().euid == 0 {
                    s.uid = uid;
                    s.gid = gid;
                }
                s.ctime = now_sec();
                Ok(0)
            }
            GETPID => Ok(s.sempid as i32),
            GETVAL => {
                if semnum < 0 || semnum as usize >= s.nsems {
                    return Err(EINVAL);
                }
                Ok(s.values[semnum as usize] as i32)
            }
            GETALL => {
                let mut out = [0u8; SEMMSL * 2];
                for i in 0..s.nsems {
                    out[i * 2..i * 2 + 2].copy_from_slice(&s.values[i].to_le_bytes());
                }
                crate::linux::write_user(pml4, arg, &out[..s.nsems * 2])?;
                Ok(0)
            }
            GETNCNT => {
                if semnum < 0 || semnum as usize >= s.nsems {
                    return Err(EINVAL);
                }
                Ok(count_waiters(WK_SEM_DOWN, id_encode(index, seq) as u32, semnum as u16)
                    as i32)
            }
            GETZCNT => {
                if semnum < 0 || semnum as usize >= s.nsems {
                    return Err(EINVAL);
                }
                Ok(count_waiters(WK_SEM_ZERO, id_encode(index, seq) as u32, semnum as u16)
                    as i32)
            }
            SETVAL => {
                if semnum < 0 || semnum as usize >= s.nsems {
                    return Err(EINVAL);
                }
                let v = arg;
                if v > SEMVMX as u64 {
                    return Err(ERANGE);
                }
                s.values[semnum as usize] = v as u16;
                s.sempid = current_pid();
                s.ctime = now_sec();
                drop(_g);
                sem_wake(index);
                Ok(0)
            }
            SETALL => {
                let mut b = [0u8; SEMMSL * 2];
                crate::linux::copy_from_user(pml4, arg, &mut b[..s.nsems * 2])?;
                for i in 0..s.nsems {
                    let v = u16::from_le_bytes([b[i * 2], b[i * 2 + 1]]) as i32;
                    if v > SEMVMX {
                        return Err(ERANGE);
                    }
                }
                for i in 0..s.nsems {
                    s.values[i] = u16::from_le_bytes([b[i * 2], b[i * 2 + 1]]);
                }
                s.sempid = current_pid();
                s.ctime = now_sec();
                drop(_g);
                sem_wake(index);
                Ok(0)
            }
            _ => Err(EINVAL),
        }
    }
}

/// `struct seminfo` exactly as glibc x86_64 lays it out (40 bytes of `int`):
/// `semmap, semmni, semmns, semmnu, semmsl, semopm, semume, semusz, semvmx,
/// semaem`.
///
/// `live` selects the `SEM_INFO` reading, where Linux reports current usage in
/// `semusz` (sets in use) and `semaem` (total semaphores) instead of the
/// configured limits.  Every other field is the limit this kernel enforces.
unsafe fn seminfo_bytes_locked(live: bool) -> [u8; 40] {
    let mut out = [0u8; 40];
    let sets = SEMS.iter().filter(|s| s.as_ref().map_or(false, |s| s.used)).count();
    let total_sems: usize = SEMS
        .iter()
        .filter_map(|s| s.as_ref())
        .filter(|s| s.used)
        .map(|s| s.nsems)
        .sum();
    out[4..8].copy_from_slice(&(MAX_SEM as i32).to_le_bytes()); // semmni
    out[8..12].copy_from_slice(&((MAX_SEM * SEMMSL) as i32).to_le_bytes()); // semmns
    // One undo record per (process, set, semaphore); the table is 256 slots.
    out[12..16].copy_from_slice(&256i32.to_le_bytes()); // semmnu
    out[16..20].copy_from_slice(&(SEMMSL as i32).to_le_bytes()); // semmsl
    out[20..24].copy_from_slice(&(SEMOPM as i32).to_le_bytes()); // semopm
    out[24..28].copy_from_slice(&256i32.to_le_bytes()); // semume
    if live {
        out[28..32].copy_from_slice(&(sets as i32).to_le_bytes()); // semusz
        out[36..40].copy_from_slice(&(total_sems as i32).to_le_bytes()); // semaem
    } else {
        out[28..32].copy_from_slice(&(MAX_SEM as i32).to_le_bytes()); // semusz
        out[36..40].copy_from_slice(&SEMVMX.to_le_bytes()); // semaem
    }
    out
}

unsafe fn highest_sem_index_locked() -> i32 {
    let mut hi: i32 = -1;
    for (i, s) in SEMS.iter().enumerate() {
        if s.as_ref().map_or(false, |s| s.used) {
            hi = i as i32;
        }
    }
    // `ipc_result` maps a negative return to `-errno`, and Linux's
    // IPC_INFO returns 0 when nothing is live (a negative value would be
    // reported as EPERM).  Clamping keeps the "iterate 0..=r" contract that
    // `ipcs` relies on.
    hi.max(0)
}

fn sem_stat_bytes(s: &SemSet) -> [u8; 104] {
    let mut out = [0u8; 104];
    write_perm(
        &mut out[0..48], s.key, s.uid, s.gid, s.cuid, s.cgid, s.mode, s.seq,
    );
    out[48..56].copy_from_slice(&s.otime.to_le_bytes());
    out[64..72].copy_from_slice(&s.ctime.to_le_bytes());
    out[80..88].copy_from_slice(&(s.nsems as u64).to_le_bytes());
    out
}

// ---------------------------------------------------------------------------
// Message queues
// ---------------------------------------------------------------------------

struct Msg {
    mtype: i64,
    data: Vec<u8>,
}

struct MsgQ {
    used: bool,
    key: u32,
    seq: u16,
    ns: u16,
    qbytes: usize,
    cbytes: usize,
    msgs: VecDeque<Msg>,
    mode: u16,
    uid: u32,
    gid: u32,
    cuid: u32,
    cgid: u32,
    cpid: u32,
    lspid: u32,
    lrpid: u32,
    stime: i64,
    rtime: i64,
    ctime: i64,
    rmid: bool,
}

static MSG_LOCK: IrqSpinLock = IrqSpinLock::new();
static mut MSGQ: [Option<Box<MsgQ>>; MAX_MSG] = [const { None }; MAX_MSG];

fn msg_lookup_ns_locked(key: u32, ns: u16) -> Option<usize> {
    for (i, slot) in unsafe { MSGQ.iter() }.enumerate() {
        if let Some(q) = slot {
            if q.used && q.key == key && q.ns == ns {
                return Some(i);
            }
        }
    }
    None
}

pub fn msgget(key: u32, flags: u32) -> Result<i32, i32> {
    let ns = crate::linux::ipc_namespace();
    let create = flags & IPC_CREAT != 0;
    let excl = flags & IPC_EXCL != 0;
    let mode = (flags & 0x1ff) as u16;
    unsafe {
        let _g = MSG_LOCK.lock();
        if key != 0 {
            if let Some(i) = msg_lookup_ns_locked(key, ns) {
                if create && excl {
                    return Err(EEXIST);
                }
                let q = MSGQ[i].as_ref().unwrap();
                return Ok(id_encode(i, q.seq));
            }
        }
        if !create && key != 0 {
            return Err(ENOENT);
        }
        let Some(index) = (0..MAX_MSG).find(|&i| matches!(MSGQ[i], None)) else {
            return Err(ENOMEM);
        };
        let seq = {
            let old = MSGQ[index].as_ref().map(|q| q.seq).unwrap_or(0);
            let mut s = old.wrapping_add(1);
            if s == 0 {
                s = 1;
            }
            s
        };
        let c = crate::cred::current();
        let pid = current_pid();
        MSGQ[index] = Some(Box::new(MsgQ {
            used: true,
            key,
            seq,
            ns,
            qbytes: MSGMNB,
            cbytes: 0,
            msgs: VecDeque::new(),
            mode: mode & 0o777,
            uid: c.euid,
            gid: c.egid,
            cuid: c.euid,
            cgid: c.egid,
            cpid: pid,
            lspid: 0,
            lrpid: 0,
            stime: 0,
            rtime: 0,
            ctime: now_sec(),
            rmid: false,
        }));
        Ok(id_encode(index, seq))
    }
}

fn msg_wake(index: usize) {
    let seq = unsafe {
        match MSGQ.get(index) {
            Some(Some(q)) if q.used => q.seq,
            _ => return,
        }
    };
    wake_waiters(
        &[WK_MSG_RECV, WK_MSG_SEND],
        id_encode(index, seq) as u32,
    );
}

/// Copy a user message header and payload.  The caller already validated
/// `msgsz <= MSGMAX`.
unsafe fn msg_copy_in(pml4: u64, msgp: u64, msgsz: usize) -> Result<(i64, Vec<u8>), i32> {
    if msgp == 0 {
        return Err(EFAULT);
    }
    let mut raw = [0u8; 8];
    crate::linux::copy_from_user(pml4, msgp, &mut raw)?;
    let mtype = i64::from_le_bytes(raw);
    if mtype <= 0 {
        return Err(EINVAL);
    }
    let mut data = try_vec(msgsz)?;
    if msgsz != 0 {
        crate::linux::copy_from_user(pml4, msgp + 8, &mut data)?;
    }
    Ok((mtype, data))
}

pub fn msgsnd(
    pml4: u64,
    id: i32,
    msgp: u64,
    msgsz: usize,
    flags: u32,
) -> Result<i32, i32> {
    if msgsz > MSGMAX {
        return Err(EINVAL);
    }
    if flags & !IPC_NOWAIT != 0 {
        return Err(EINVAL);
    }
    let (mtype, data0) = unsafe { msg_copy_in(pml4, msgp, msgsz)? };
    let mut data_opt = Some(data0);
    let Some((index, seq)) = id_decode(id, MAX_MSG) else {
        return Err(EINVAL);
    };
    let mut waited = false;
    loop {
        unsafe {
            let _g = MSG_LOCK.lock();
            let Some(Some(q)) = MSGQ.get_mut(index) else {
                return Err(if waited { EIDRM } else { EINVAL });
            };
            if !q.used || q.seq != seq {
                return Err(if waited { EIDRM } else { EINVAL });
            }
            if !ipc_perms(q.mode, q.uid, q.gid, false, true) {
                return Err(EACCES);
            }
            if q.cbytes + msgsz <= q.qbytes {
                if q.msgs.try_reserve(1).is_err() {
                    return Err(ENOMEM);
                }
                let data = data_opt.take().ok_or(EINVAL)?;
                q.msgs.push_back(Msg { mtype, data });
                q.cbytes += msgsz;
                q.lspid = current_pid();
                q.stime = now_sec();
                drop(_g);
                msg_wake(index);
                return Ok(0);
            }
            if flags & IPC_NOWAIT != 0 || msgsz > q.qbytes {
                return Err(EAGAIN);
            }
            if crate::linux::signal_pending() {
                return Err(EINTR);
            }
            let tok = wait_begin(WK_MSG_SEND, id_encode(index, seq) as u32, 0, None)?;
            drop(_g);
            sched::schedule();
            let _ = wait_end(tok);
        }
        waited = true;
    }
}

/// Validate and copy an `msgrcv` result to user memory.
fn msg_copy_out(
    pml4: u64,
    msgp: u64,
    mtype: i64,
    data: &[u8],
    msgsz: usize,
    noerror: bool,
) -> Result<usize, i32> {
    if msgp == 0 {
        return Err(EFAULT);
    }
    if data.len() > msgsz && !noerror {
        return Err(E2BIG);
    }
    let n = data.len().min(msgsz);
    unsafe {
        crate::linux::write_user(pml4, msgp, &mtype.to_le_bytes())?;
        if n != 0 {
            crate::linux::write_user(pml4, msgp + 8, &data[..n])?;
        }
    }
    Ok(n)
}

pub fn msgrcv(
    pml4: u64,
    id: i32,
    msgp: u64,
    msgsz: usize,
    msgtyp: i64,
    flags: u32,
) -> Result<i32, i32> {
    if flags & !(IPC_NOWAIT | MSG_NOERROR | MSG_EXCEPT | MSG_COPY) != 0 {
        return Err(EINVAL);
    }
    if flags & MSG_COPY != 0 {
        if flags & IPC_NOWAIT == 0 {
            return Err(EINVAL);
        }
        if msgtyp < 0 {
            return Err(EINVAL);
        }
    }
    let Some((index, seq)) = id_decode(id, MAX_MSG) else {
        return Err(EINVAL);
    };
    let mut waited = false;
    loop {
        unsafe {
            let _g = MSG_LOCK.lock();
            let Some(Some(q)) = MSGQ.get_mut(index) else {
                return Err(if waited { EIDRM } else { EINVAL });
            };
            if !q.used || q.seq != seq {
                return Err(if waited { EIDRM } else { EINVAL });
            }
            if !ipc_perms(q.mode, q.uid, q.gid, true, false) {
                return Err(EACCES);
            }
            let pick = msg_pick(q, msgtyp, flags);
            if let Some(pos) = pick {
                if flags & MSG_COPY != 0 {
                    let m = &q.msgs[pos];
                    let copied = msg_copy_out(pml4, msgp, m.mtype, &m.data, msgsz,
                        flags & MSG_NOERROR != 0)?;
                    return Ok(copied as i32);
                }
                // Check E2BIG before removing the message: Linux leaves it in
                // the queue when the caller did not pass MSG_NOERROR.
                {
                    let m = &q.msgs[pos];
                    if m.data.len() > msgsz && flags & MSG_NOERROR == 0 {
                        return Err(E2BIG);
                    }
                }
                let m = q.msgs.remove(pos).unwrap();
                q.cbytes = q.cbytes.saturating_sub(m.data.len());
                q.lrpid = current_pid();
                q.rtime = now_sec();
                let copied = msg_copy_out(pml4, msgp, m.mtype, &m.data, msgsz,
                    flags & MSG_NOERROR != 0)?;
                drop(_g);
                msg_wake(index);
                return Ok(copied as i32);
            }
            if flags & IPC_NOWAIT != 0 || flags & MSG_COPY != 0 {
                return Err(ENOMSG);
            }
            if crate::linux::signal_pending() {
                return Err(EINTR);
            }
            let tok = wait_begin(WK_MSG_RECV, id_encode(index, seq) as u32, 0, None)?;
            drop(_g);
            sched::schedule();
            let _ = wait_end(tok);
        }
        waited = true;
    }
}

/// Linux `msgrcv` selection rules.
fn msg_pick(q: &MsgQ, msgtyp: i64, flags: u32) -> Option<usize> {
    if flags & MSG_COPY != 0 {
        let n = msgtyp as usize;
        return if n < q.msgs.len() { Some(n) } else { None };
    }
    if msgtyp == 0 {
        return if q.msgs.is_empty() { None } else { Some(0) };
    }
    if msgtyp > 0 {
        let except = flags & MSG_EXCEPT != 0;
        for (i, m) in q.msgs.iter().enumerate() {
            if (m.mtype == msgtyp) != except {
                return Some(i);
            }
        }
        return None;
    }
    // Negative type: first message with the lowest type <= |msgtyp|.
    let limit = -msgtyp;
    let mut best: Option<(usize, i64)> = None;
    for (i, m) in q.msgs.iter().enumerate() {
        if m.mtype <= limit && best.map(|(_, t)| m.mtype < t).unwrap_or(true) {
            best = Some((i, m.mtype));
        }
    }
    best.map(|(i, _)| i)
}

pub fn msgctl(pml4: u64, id: i32, cmd: u32, buf: u64) -> Result<i32, i32> {
    unsafe {
        let _g = MSG_LOCK.lock();
        if cmd == 3 || cmd == 12 {
            // IPC_INFO (3) / MSG_INFO (12): both answer with `struct msginfo`.
            // MSG_INFO additionally reports live usage in msgpool/msgmap/msgtql.
            //
            // Linux does **not** require a capability for these; they are
            // limit/usage queries that `ipcs -l` reads as an ordinary user.
            let out = msginfo_bytes_locked(cmd == 12);
            crate::linux::write_user(pml4, buf, &out)?;
            return Ok(highest_msg_index_locked());
        }
        if cmd == MSG_STAT || cmd == MSG_STAT_ANY {
            let index = (id & 0xffff) as usize;
            let Some(Some(q)) = MSGQ.get(index) else {
                return Err(EINVAL);
            };
            if !q.used {
                return Err(EINVAL);
            }
            if cmd == MSG_STAT && !ipc_perms(q.mode, q.uid, q.gid, true, false) {
                return Err(EACCES);
            }
            let out = msg_stat_bytes(q);
            crate::linux::write_user(pml4, buf, &out)?;
            return Ok(id_encode(index, q.seq));
        }
        let Some((index, seq)) = id_decode(id, MAX_MSG) else {
            return Err(EINVAL);
        };
        let Some(Some(q)) = MSGQ.get_mut(index) else {
            return Err(EINVAL);
        };
        if !q.used || q.seq != seq {
            return Err(EINVAL);
        }
        match cmd {
            IPC_RMID => {
                if !ipc_owner_ok(q.uid) {
                    return Err(EPERM);
                }
                q.rmid = true;
                let wid = id_encode(index, seq) as u32;
                MSGQ[index] = None;
                drop(_g);
                wake_waiters(&[WK_MSG_RECV, WK_MSG_SEND], wid);
                Ok(0)
            }
            IPC_SET => {
                if !ipc_owner_ok(q.uid) {
                    return Err(EPERM);
                }
                let (uid, gid, mode) = read_perm_set(pml4, buf)?;
                q.mode = mode;
                if crate::cred::current().euid == 0 {
                    q.uid = uid;
                    q.gid = gid;
                }
                // qbytes lives at offset 88 in msqid64_ds; only root may
                // raise it, and never beyond Linux's MSGMNB.
                if buf != 0 {
                    let mut b = [0u8; 120];
                    crate::linux::copy_from_user(pml4, buf, &mut b)?;
                    let want = u64::from_le_bytes(b[88..96].try_into().unwrap()) as usize;
                    if want > 0 && want <= MSGMNB {
                        q.qbytes = want;
                    } else if want > MSGMNB && crate::cred::current().euid != 0 {
                        return Err(EPERM);
                    }
                }
                q.ctime = now_sec();
                Ok(0)
            }
            IPC_STAT => {
                if !ipc_perms(q.mode, q.uid, q.gid, true, false) {
                    return Err(EACCES);
                }
                let out = msg_stat_bytes(q);
                crate::linux::write_user(pml4, buf, &out)?;
                Ok(0)
            }
            _ => Err(EINVAL),
        }
    }
}

/// `struct msginfo` exactly as glibc x86_64 lays it out (32 bytes of `int`):
/// `msgpool, msgmap, msgmax, msgmnb, msgmni, msgssz, msgtql, msgseg`.
///
/// `IPC_INFO` reports the configured limits; `MSG_INFO` reports **live usage**
/// in `msgpool` (queues), `msgmap` (queued messages) and `msgtql` (queued
/// bytes), which is what `ipcs` distinguishes them for.
unsafe fn msginfo_bytes_locked(live: bool) -> [u8; 32] {
    let mut out = [0u8; 32];
    let queues = MSGQ.iter().filter(|q| q.as_ref().map_or(false, |q| q.used)).count();
    let messages: usize = MSGQ
        .iter()
        .filter_map(|q| q.as_ref())
        .filter(|q| q.used)
        .map(|q| q.msgs.len())
        .sum();
    let bytes: usize = MSGQ
        .iter()
        .filter_map(|q| q.as_ref())
        .filter(|q| q.used)
        .map(|q| q.cbytes)
        .sum();
    if live {
        out[0..4].copy_from_slice(&(queues as i32).to_le_bytes()); // msgpool
        out[4..8].copy_from_slice(&(messages as i32).to_le_bytes()); // msgmap
        out[24..28].copy_from_slice(&(bytes as i32).to_le_bytes()); // msgtql
    } else {
        out[0..4].copy_from_slice(&(MAX_MSG as i32).to_le_bytes()); // msgpool
        out[4..8].copy_from_slice(&(MAX_MSG as i32).to_le_bytes()); // msgmap
    }
    out[8..12].copy_from_slice(&(MSGMAX as i32).to_le_bytes()); // msgmax
    out[12..16].copy_from_slice(&(MSGMNB as i32).to_le_bytes()); // msgmnb
    out[16..20].copy_from_slice(&(MAX_MSG as i32).to_le_bytes()); // msgmni
    out[20..24].copy_from_slice(&16i32.to_le_bytes()); // msgssz
    out[28..32].copy_from_slice(&(MAX_MSG as i32).to_le_bytes()); // msgseg
    out
}

unsafe fn highest_msg_index_locked() -> i32 {
    let mut hi: i32 = -1;
    for (i, q) in MSGQ.iter().enumerate() {
        if q.as_ref().map_or(false, |q| q.used) {
            hi = i as i32;
        }
    }
    // `ipc_result` maps a negative return to `-errno`, and Linux's
    // IPC_INFO returns 0 when nothing is live (a negative value would be
    // reported as EPERM).  Clamping keeps the "iterate 0..=r" contract that
    // `ipcs` relies on.
    hi.max(0)
}

fn msg_stat_bytes(q: &MsgQ) -> [u8; 120] {
    let mut out = [0u8; 120];
    write_perm(
        &mut out[0..48], q.key, q.uid, q.gid, q.cuid, q.cgid, q.mode, q.seq,
    );
    out[48..56].copy_from_slice(&q.stime.to_le_bytes());
    out[56..64].copy_from_slice(&q.rtime.to_le_bytes());
    out[64..72].copy_from_slice(&q.ctime.to_le_bytes());
    out[72..80].copy_from_slice(&(q.cbytes as u64).to_le_bytes());
    out[80..88].copy_from_slice(&(q.msgs.len() as u64).to_le_bytes());
    out[88..96].copy_from_slice(&(q.qbytes as u64).to_le_bytes());
    out[96..100].copy_from_slice(&q.lspid.to_le_bytes());
    out[100..104].copy_from_slice(&q.lrpid.to_le_bytes());
    out
}

// ---------------------------------------------------------------------------
// Shared mqueue helpers (implemented in mqueue.rs)
// ---------------------------------------------------------------------------

pub(crate) fn parse_timeout(pml4: u64, ptr: u64) -> Result<Option<u64>, i32> {
    unsafe { read_timespec_deadline(pml4, ptr) }
}
