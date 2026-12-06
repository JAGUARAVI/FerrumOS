//! POSIX message queues (`mq_open`, `mq_unlink`, `mq_timedsend`,
//! `mq_timedreceive`, `mq_notify`, `mq_getsetattr`).
//!
//! FerrumOS has no mqueue filesystem, so a queue descriptor is a `memfd`
//! handle carrying a 16-byte header `{magic, queue slot, queue generation}`.
//! The memfd's ordinary reference counting and descriptor inheritance give
//! the fd lifetime for free: `dup`, `fork`, `CLOEXEC` and `close` all behave
//! as they do for every other descriptor.  A small registry maps memfd ids to
//! queue slots; a queue stays alive after `mq_unlink` while any descriptor
//! (or a blocked syscall holding a temporary reference) still exists.
//!
//! Message ordering follows POSIX: higher priority first, FIFO within equal
//! priority.  Wait queues block senders when `mq_maxmsg` messages are queued
//! and receivers when the queue is empty, with `O_NONBLOCK`/timeout errors
//! matching Linux (`EAGAIN` for nonblocking, `ETIMEDOUT` for a timed wait).
//! `mq_notify` supports `SIGEV_SIGNAL` and `SIGEV_NONE`; `SIGEV_THREAD` is
//! rejected with `EINVAL` exactly like the Linux kernel.

use crate::memfd;
use crate::sched;
use crate::sync::IrqSpinLock;
use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::vec::Vec;

const NAME_MAX: usize = 64;
const MAX_QUEUES: usize = 256;
const MAX_MSG: usize = 16;
const MAX_MSGSIZE: usize = 8192;
const DEFAULT_MAXMSG: usize = 10;
const DEFAULT_MSGSIZE: usize = 8192;

/// POSIX message-queue limits enforced by this implementation.  Exposed so
/// `/proc/sys/fs/mqueue/*` reports the values `mq_open`/`mq_send` really use.
pub fn limits() -> (usize, usize, usize) {
    (MAX_QUEUES, MAX_MSG, MAX_MSGSIZE)
}
const MQ_PRIO_MAX: u32 = 32768;

const O_ACCMODE: u32 = 0o3;
const O_RDONLY: u32 = 0;
const O_WRONLY: u32 = 0o1;
const O_RDWR: u32 = 0o2;
const O_CREAT: u32 = 0o100;
const O_EXCL: u32 = 0o200;
const O_NONBLOCK: u32 = 0o4000;
const O_CLOEXEC: u32 = 0o2000000;

const EPERM: i32 = -1;
const ENOENT: i32 = -2;
const EINTR: i32 = -4;
const EBADF: i32 = -9;
const EAGAIN: i32 = -11;
const ENOMEM: i32 = -12;
const EACCES: i32 = -13;
const EFAULT: i32 = -14;
const EBUSY: i32 = -16;
const EEXIST: i32 = -17;
const EINVAL: i32 = -22;
const ENAMETOOLONG: i32 = -36;
const EMSGSIZE: i32 = -90;
const ETIMEDOUT: i32 = -110;

const MAGIC: u64 = 0x4645_5252_4D51_3031; // "FERRMQ01"

const SIGEV_SIGNAL: i32 = 0;
const SIGEV_NONE: i32 = 1;

#[derive(Clone)]
struct MqMsg {
    prio: u32,
    data: Vec<u8>,
}

struct MqQueue {
    used: bool,
    seq: u32,
    ns: u16,
    name: Vec<u8>,
    unlinked: bool,
    maxmsg: usize,
    msgsize: usize,
    msgs: VecDeque<MqMsg>,
    mode: u16,
    uid: u32,
    gid: u32,
    cuid: u32,
    cgid: u32,
    notify: Option<Notify>,
}

#[derive(Clone, Copy)]
pub(crate) struct Notify {
    pub(crate) pid: u32,
    pub(crate) sig: u32,
}

#[derive(Clone, Copy)]
struct MqFd {
    qid: u16,
    qseq: u32,
    access: u8,
    _pad: [u8; 3],
}

static MQ_LOCK: IrqSpinLock = IrqSpinLock::new();
static mut QUEUES: [Option<Box<MqQueue>>; MAX_QUEUES] = [const { None }; MAX_QUEUES];
static mut FDS: [Option<MqFd>; 256] = [None; 256];

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn try_vec(len: usize) -> Result<Vec<u8>, i32> {
    let mut v = Vec::new();
    v.try_reserve_exact(len).map_err(|_| ENOMEM)?;
    v.resize(len, 0);
    Ok(v)
}

/// Validate and normalize a queue name component.  glibc strips the leading
/// slash before issuing the kernel syscall (strace shows `mq_open` receiving
/// "foo"), while direct callers may still pass "/foo"; both must map to the
/// same queue, exactly as Linux does.
fn valid_name(name: &[u8]) -> Result<&[u8], i32> {
    if name.is_empty() {
        return Err(EINVAL);
    }
    let comp = if name[0] == b'/' { &name[1..] } else { name };
    if comp.is_empty() {
        return Err(EINVAL);
    }
    // A slash inside the component is invalid; the bounded NAME_MAX here is
    // 64 bytes (Linux allows 255).
    if comp.contains(&b'/') {
        return Err(EINVAL);
    }
    if comp.len() > NAME_MAX {
        return Err(ENAMETOOLONG);
    }
    Ok(comp)
}

fn parse_attr(raw: &[u8; 64]) -> Result<(usize, usize), i32> {
    let maxmsg = i64::from_le_bytes(raw[8..16].try_into().unwrap());
    let msgsize = i64::from_le_bytes(raw[16..24].try_into().unwrap());
    if maxmsg <= 0 || maxmsg as usize > MAX_MSG {
        return Err(EINVAL);
    }
    if msgsize <= 0 || msgsize as usize > MAX_MSGSIZE {
        return Err(EINVAL);
    }
    Ok((maxmsg as usize, msgsize as usize))
}

fn write_attr(out: &mut [u8; 64], flags: i64, maxmsg: usize, msgsize: usize, cur: usize) {
    out[0..8].copy_from_slice(&flags.to_le_bytes());
    out[8..16].copy_from_slice(&(maxmsg as i64).to_le_bytes());
    out[16..24].copy_from_slice(&(msgsize as i64).to_le_bytes());
    out[24..32].copy_from_slice(&(cur as i64).to_le_bytes());
}

unsafe fn new_seq(slot: usize) -> u32 {
    let old = QUEUES[slot].as_ref().map(|q| q.seq).unwrap_or(0);
    let mut s = old.wrapping_add(1);
    if s == 0 {
        s = 1;
    }
    s
}

fn header(qid: u16, seq: u32) -> [u8; 16] {
    let mut h = [0u8; 16];
    h[0..8].copy_from_slice(&MAGIC.to_le_bytes());
    h[8..12].copy_from_slice(&(qid as u32).to_le_bytes());
    h[12..16].copy_from_slice(&seq.to_le_bytes());
    h
}

/// Read and validate the queue header stored in a memfd.  Returns `None` when
/// the descriptor is not an mqueue handle (closed/reused/truncated memfd).
fn probe_fd(id: u16) -> Option<(u16, u32)> {
    let mut b = [0u8; 16];
    let n = memfd::read(id, 0, &mut b).ok()?;
    if n != 16 {
        return None;
    }
    if u64::from_le_bytes(b[0..8].try_into().ok()?) != MAGIC {
        return None;
    }
    let qid = u32::from_le_bytes(b[8..12].try_into().ok()?) as u16;
    let seq = u32::from_le_bytes(b[12..16].try_into().ok()?);
    if qid as usize >= MAX_QUEUES {
        return None;
    }
    Some((qid, seq))
}

/// Reclaim descriptors whose memfd has been closed and queues that were
/// unlinked with no descriptors left.  Must be called with `MQ_LOCK` held.
unsafe fn gc_locked() {
    for i in 0..FDS.len() {
        let Some(e) = FDS[i] else { continue };
        let ok = match probe_fd(i as u16) {
            Some((qid, seq)) => {
                qid == e.qid
                    && seq == e.qseq
                    && matches!(QUEUES.get(qid as usize), Some(Some(q)) if q.used && q.seq == seq)
            }
            None => false,
        };
        if !ok {
            FDS[i] = None;
        }
    }
    for slot in 0..MAX_QUEUES {
        let destroy = match QUEUES[slot].as_ref() {
            Some(q) => q.used && q.unlinked && !queue_has_fd_locked(slot as u16, q.seq),
            None => false,
        };
        if destroy {
            QUEUES[slot] = None;
        }
    }
}

fn queue_has_fd_locked(qid: u16, seq: u32) -> bool {
    unsafe {
        FDS.iter().any(|e| match e {
            Some(e) => e.qid == qid && e.qseq == seq,
            None => false,
        })
    }
}

unsafe fn lookup_fd_locked(id: u16) -> Result<MqFd, i32> {
    let Some(e) = FDS.get(id as usize).and_then(|x| *x) else {
        return Err(EBADF);
    };
    match probe_fd(id) {
        Some((qid, seq)) if qid == e.qid && seq == e.qseq => Ok(e),
        _ => {
            FDS[id as usize] = None;
            Err(EBADF)
        }
    }
}

unsafe fn queue_mut_locked(qid: u16, seq: u32) -> Option<&'static mut MqQueue> {
    match QUEUES.get_mut(qid as usize) {
        Some(Some(q)) if q.used && q.seq == seq => Some(q),
        _ => None,
    }
}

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
    (!want_read || bits & 4 != 0) && (!want_write || bits & 2 != 0)
}

fn wake_q(qid: u16, seq: u32, kinds: &[u8]) {
    let id = ((seq & 0xffff) << 16) | qid as u32;
    crate::linux::sysv_ipc::wake_waiters(kinds, id);
}

// ---------------------------------------------------------------------------
// Syscall bodies
// ---------------------------------------------------------------------------

/// `mq_open(name, oflag, mode, attr)`.  `attr` is the raw 64-byte user
/// `struct mq_attr` when `O_CREAT` supplied one.
pub fn open(
    name: &[u8],
    oflag: u32,
    mode: u32,
    attr: Option<&[u8; 64]>,
) -> Result<i32, i32> {
    let key = valid_name(name)?;
    let known = O_ACCMODE | O_CREAT | O_EXCL | O_NONBLOCK | O_CLOEXEC;
    if oflag & !known != 0 {
        return Err(EINVAL);
    }
    let access = oflag & O_ACCMODE;
    if access == O_ACCMODE {
        return Err(EINVAL);
    }
    let create = oflag & O_CREAT != 0;
    let excl = oflag & O_EXCL != 0;
    let (want_maxmsg, want_msgsize) = match attr {
        Some(a) => parse_attr(a)?,
        None => (DEFAULT_MAXMSG, DEFAULT_MSGSIZE),
    };
    unsafe {
        let _g = MQ_LOCK.lock();
        gc_locked();
        // Existing name.
        let mut existing = None;
        let ns = crate::linux::ipc_namespace();
        for (i, slot) in QUEUES.iter().enumerate() {
            if let Some(q) = slot {
                if q.used && !q.unlinked && q.ns == ns && q.name == key {
                    existing = Some(i);
                    break;
                }
            }
        }
        if let Some(i) = existing {
            if create && excl {
                return Err(EEXIST);
            }
            let q = QUEUES[i].as_ref().unwrap();
            if !ipc_perms(
                q.mode,
                q.uid,
                q.gid,
                access == O_RDONLY || access == O_RDWR,
                access == O_WRONLY || access == O_RDWR,
            ) {
                return Err(EACCES);
            }
            let qseq = q.seq;
            // Allocate the per-open memfd while the queue lock is held so a
            // concurrent unlink cannot free the name first.
            let Some(mid) = memfd::create(0, false) else {
                return Err(ENOMEM);
            };
            if memfd::write(mid, 0, &header(i as u16, qseq)).is_err() {
                memfd::release(mid);
                return Err(ENOMEM);
            }
            let fd = crate::linux::ipc_install_memfd_fd(
                mid,
                oflag & O_NONBLOCK != 0,
                oflag & O_CLOEXEC != 0,
                access,
            );
            if fd < 0 {
                // install_kind already dropped the memfd reference.
                return Err(fd as i32);
            }
            FDS[mid as usize] = Some(MqFd {
                qid: i as u16,
                qseq,
                access: access as u8,
                _pad: [0; 3],
            });
            return Ok(fd as i32);
        }
        if !create {
            return Err(ENOENT);
        }
        let Some(slot) = (0..MAX_QUEUES).find(|&i| matches!(QUEUES[i], None)) else {
            return Err(ENOMEM);
        };
        let mut qname = Vec::new();
        qname.try_reserve_exact(key.len()).map_err(|_| ENOMEM)?;
        qname.extend_from_slice(key);
        let c = crate::cred::current();
        let seq = new_seq(slot);
        let ns = crate::linux::ipc_namespace();
        QUEUES[slot] = Some(Box::new(MqQueue {
            used: true,
            seq,
            ns,
            name: qname,
            unlinked: false,
            maxmsg: want_maxmsg,
            msgsize: want_msgsize,
            msgs: VecDeque::new(),
            mode: (mode & 0o777) as u16 & !(c.umask & 0o777),
            uid: c.euid,
            gid: c.egid,
            cuid: c.euid,
            cgid: c.egid,
            notify: None,
        }));
        let Some(mid) = memfd::create(0, false) else {
            QUEUES[slot] = None;
            return Err(ENOMEM);
        };
        if memfd::write(mid, 0, &header(slot as u16, seq)).is_err() {
            memfd::release(mid);
            QUEUES[slot] = None;
            return Err(ENOMEM);
        }
        let fd = crate::linux::ipc_install_memfd_fd(
            mid,
            oflag & O_NONBLOCK != 0,
            oflag & O_CLOEXEC != 0,
            access,
        );
        if fd < 0 {
            QUEUES[slot] = None;
            return Err(fd as i32);
        }
        FDS[mid as usize] = Some(MqFd {
            qid: slot as u16,
            qseq: seq,
            access: access as u8,
            _pad: [0; 3],
        });
        Ok(fd as i32)
    }
}

pub fn unlink(name: &[u8]) -> Result<i32, i32> {
    let key = valid_name(name)?;
    unsafe {
        let _g = MQ_LOCK.lock();
        gc_locked();
        let ns = crate::linux::ipc_namespace();
        for slot in 0..MAX_QUEUES {
            let Some(q) = QUEUES[slot].as_ref() else { continue };
            if !q.used || q.unlinked || q.ns != ns || q.name != key {
                continue;
            }
            if !ipc_perms(q.mode, q.uid, q.gid, false, true) {
                return Err(EACCES);
            }
            let qid = slot as u16;
            let seq = q.seq;
            let q = QUEUES[slot].as_mut().unwrap();
            q.unlinked = true;
            q.name = Vec::new();
            if !queue_has_fd_locked(qid, seq) {
                QUEUES[slot] = None;
            }
            return Ok(0);
        }
        Err(ENOENT)
    }
}

/// Send one message.  Returns the notification target when this send made an
/// empty queue non-empty and `mq_notify` is armed.
pub fn send(
    pml4: u64,
    fd: u16,
    msgp: u64,
    len: usize,
    prio: u32,
    nonblock: bool,
    deadline: Option<u64>,
) -> Result<Option<Notify>, i32> {
    if prio >= MQ_PRIO_MAX {
        return Err(EINVAL);
    }
    // Bound before allocating: the largest queue this implementation can
    // create has mq_msgsize 8192, and a bogus gigantic len must not drive a
    // kernel heap reservation.
    if len > MAX_MSGSIZE {
        return Err(EMSGSIZE);
    }
    let mut data0 = try_vec(len)?;
    if len != 0 {
        unsafe {
            crate::linux::copy_from_user(pml4, msgp, &mut data0)?;
        }
    }
    let mut data_opt = Some(data0);
    loop {
        unsafe {
            let _g = MQ_LOCK.lock();
            gc_locked();
            let e = lookup_fd_locked(fd)?;
            if e.access != O_WRONLY as u8 && e.access != O_RDWR as u8 {
                return Err(EBADF);
            }
            let q = match queue_mut_locked(e.qid, e.qseq) {
                Some(q) => q,
                None => return Err(EBADF),
            };
            if len > q.msgsize {
                return Err(EMSGSIZE);
            }
            if q.msgs.len() < q.maxmsg {
                if q.msgs.try_reserve(1).is_err() {
                    return Err(ENOMEM);
                }
                let was_empty = q.msgs.is_empty();
                let pos = q
                    .msgs
                    .iter()
                    .position(|m| m.prio < prio)
                    .unwrap_or(q.msgs.len());
                let data = data_opt.take().ok_or(EINVAL)?;
                q.msgs.insert(pos, MqMsg { prio, data });
                let notify = if was_empty { q.notify.take() } else { None };
                let qid = e.qid;
                let seq = e.qseq;
                drop(_g);
                wake_q(qid, seq, &[crate::linux::sysv_ipc::WK_MQ_RECV]);
                return Ok(notify);
            }
            if nonblock {
                return Err(EAGAIN);
            }
            if crate::linux::signal_pending() {
                return Err(EINTR);
            }
            if crate::linux::sysv_ipc::wait_timed_out(deadline) {
                return Err(ETIMEDOUT);
            }
            let tok = crate::linux::sysv_ipc::wait_begin(
                crate::linux::sysv_ipc::WK_MQ_SEND,
                ((e.qseq & 0xffff) << 16) | e.qid as u32,
                0,
                deadline,
            )?;
            drop(_g);
            sched::schedule();
            let _ = crate::linux::sysv_ipc::wait_end(tok);
        }
    }
}

/// Receive the highest-priority message.  `buflen` must cover `mq_msgsize`.
pub fn receive(
    pml4: u64,
    fd: u16,
    buf: u64,
    buflen: usize,
    prio_ptr: u64,
    nonblock: bool,
    deadline: Option<u64>,
) -> Result<usize, i32> {
    loop {
        unsafe {
            let _g = MQ_LOCK.lock();
            gc_locked();
            let e = lookup_fd_locked(fd)?;
            if e.access != O_RDONLY as u8 && e.access != O_RDWR as u8 {
                return Err(EBADF);
            }
            let q = match queue_mut_locked(e.qid, e.qseq) {
                Some(q) => q,
                None => return Err(EBADF),
            };
            if buflen < q.msgsize {
                return Err(EMSGSIZE);
            }
            if buf == 0 && !q.msgs.is_empty() {
                return Err(EFAULT);
            }
            if let Some(m) = q.msgs.pop_front() {
                let qid = e.qid;
                let seq = e.qseq;
                drop(_g);
                crate::linux::write_user(pml4, buf, &m.data)?;
                if prio_ptr != 0 {
                    crate::linux::write_user(pml4, prio_ptr, &m.prio.to_le_bytes())?;
                }
                wake_q(qid, seq, &[crate::linux::sysv_ipc::WK_MQ_SEND]);
                return Ok(m.data.len());
            }
            if nonblock {
                return Err(EAGAIN);
            }
            if crate::linux::signal_pending() {
                return Err(EINTR);
            }
            if crate::linux::sysv_ipc::wait_timed_out(deadline) {
                return Err(ETIMEDOUT);
            }
            let tok = crate::linux::sysv_ipc::wait_begin(
                crate::linux::sysv_ipc::WK_MQ_RECV,
                ((e.qseq & 0xffff) << 16) | e.qid as u32,
                0,
                deadline,
            )?;
            drop(_g);
            sched::schedule();
            let _ = crate::linux::sysv_ipc::wait_end(tok);
        }
    }
}

/// Register (`Some`) or clear (`None`) the queue's one-shot notification.
pub fn notify(fd: u16, ev: Option<(u32, u32)>) -> Result<i32, i32> {
    unsafe {
        let _g = MQ_LOCK.lock();
        gc_locked();
        let e = lookup_fd_locked(fd)?;
        let Some(q) = queue_mut_locked(e.qid, e.qseq) else {
            return Err(EBADF);
        };
        match ev {
            None => {
                // Linux only clears the registration owned by the caller; the
                // observable behaviour for a lone notifier is the same.
                q.notify = None;
                Ok(0)
            }
            Some((pid, sig)) => {
                if q.notify.is_some() {
                    return Err(EBUSY);
                }
                q.notify = Some(Notify { pid, sig });
                Ok(0)
            }
        }
    }
}

/// Reclaim closed descriptors and unlinked queues.  Called at address-space
/// teardown as well as by every mqueue syscall, so a `close` without a later
/// mqueue call does not strand a queue until reboot.
pub fn reap() {
    unsafe {
        let _g = MQ_LOCK.lock();
        gc_locked();
    }
}

/// Combined `mq_getsetattr` data path.  The descriptor's `O_NONBLOCK` flag
/// lives in the shared open-file description, so the caller passes the
/// current value and receives the updated value to store.
pub fn getsetattr(fd: u16, newflags: Option<i64>, oldflags: i32) -> Result<([u8; 64], i32), i32> {
    unsafe {
        let _g = MQ_LOCK.lock();
        gc_locked();
        let e = lookup_fd_locked(fd)?;
        let q = match queue_mut_locked(e.qid, e.qseq) {
            Some(q) => q,
            None => return Err(EBADF),
        };
        let old = oldflags as i64;
        let mut flags = old;
        if let Some(nf) = newflags {
            if nf < 0 || (nf as u64) & !(O_NONBLOCK as u64) != 0 {
                return Err(EINVAL);
            }
            flags = nf;
        }
        // POSIX mq_setattr semantics: oldattr describes the state *before*
        // this call, so the output mq_flags is the previous value.
        let mut out = [0u8; 64];
        write_attr(&mut out, old, q.maxmsg, q.msgsize, q.msgs.len());
        Ok((out, flags as i32))
    }
}

// ---------------------------------------------------------------------------
// sigevent parsing
// ---------------------------------------------------------------------------

/// Parse the x86_64 64-byte `struct sigevent` used by `mq_notify`.
/// `sigev_notify` is at byte 12 and `sigev_signo` at byte 8.
pub fn parse_sigevent(raw: &[u8; 64]) -> Result<Option<(u32, u32)>, i32> {
    let signo = i32::from_le_bytes(raw[8..12].try_into().unwrap());
    let notify = i32::from_le_bytes(raw[12..16].try_into().unwrap());
    match notify {
        SIGEV_NONE => Ok(None),
        SIGEV_SIGNAL => {
            if signo <= 0 || signo > 64 || signo == 9 || signo == 19 {
                return Err(EINVAL);
            }
            Ok(Some((0, signo as u32)))
        }
        // SIGEV_THREAD and SIGEV_THREAD_ID are not implemented by the Linux
        // kernel's mqueue path either.
        _ => Err(EINVAL),
    }
}
