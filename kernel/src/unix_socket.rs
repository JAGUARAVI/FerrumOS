//! AF_UNIX sockets: stream, datagram and seqpacket endpoints.
//!
//! Each endpoint owns a bounded receive queue of `Segment`s.  A segment keeps
//! data and any SCM_RIGHTS descriptors together so a message boundary is
//! preserved for SOCK_DGRAM/SOCK_SEQPACKET; SOCK_STREAM simply consumes from
//! the front of the same queue.  Queue limits are 64 KiB / 64 segments /
//! 8 descriptors per message.
//!
//! Endpoints are refcounted by installed file descriptors and by pending
//! connection entries on a listener.  Closing the last descriptor frees the
//! endpoint; any descriptors still queued in its messages are dropped, which
//! can recurse into this module (always after the table lock is released).
//!
//! Blocking sends/receives sleep with a bounded deadline (60 s) and are woken
//! by the peer when space or data appears; they never spin in the kernel.

use crate::cpu;
use crate::sched::fdtable::{self, OpenFile};
use crate::sync::IrqSpinLock;
use crate::waitq::{Waiter, WaitQueue, WakeList};
use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};

pub const MAX_ENDPOINTS: usize = 2048;
pub const MAX_QUEUE_BYTES: usize = 1024 * 1024;
pub const MAX_SEGMENTS: usize = 64;
pub const MAX_FDS_PER_MSG: usize = 200;
pub const NAME_MAX: usize = 108;

pub const SOCK_STREAM: u8 = 1;
pub const SOCK_DGRAM: u8 = 2;
pub const SOCK_SEQPACKET: u8 = 5;

const NONE: u16 = u16::MAX;
const EAGAIN: i32 = -11;
const EINTR: i32 = -4;
const EBADF: i32 = -9;
const ECONNREFUSED: i32 = -111;
const EINVAL: i32 = -22;
const ENOTCONN: i32 = -107;
const EOPNOTSUPP: i32 = -95;
const EPIPE: i32 = -32;
const EADDRINUSE: i32 = -98;
const ENOENT: i32 = -2;

pub struct Segment {
    pub data: Vec<u8>,
    pub fds: Vec<*mut OpenFile>,
    pub pid: u32,
    pub uid: u32,
    pub gid: u32,
    pub from: [u8; NAME_MAX],
    pub from_len: u8,
    pub truncated: bool,
    pub eof: bool,
}

struct Endpoint {
    used: bool,
    refs: u32,
    sock_type: u8,
    listening: bool,
    connected: bool,
    peer: u16,
    /// True once the connected peer endpoint has gone away.  Linux reports
    /// `EPIPE` for stream/seqpacket sends after that, not `ENOTCONN`.
    peer_closed: bool,
    /// Destination installed by `connect` on an unconnected datagram socket.
    dgram_peer: u16,
    backlog: u8,
    pending: VecDeque<u16>,
    rq: VecDeque<Segment>,
    qbytes: usize,
    name: [u8; NAME_MAX],
    namelen: u8,
    pid: u32,
    uid: u32,
    gid: u32,
    passcred: bool,
    shut_rd: bool,
    shut_wr: bool,
    /// Legacy single-waiter slots, used only by the measurement switch.
    rwait: u32,
    wwait: u32,
    /// Pinned intrusive queues.  `read_waiters` covers recv, `write_waiters`
    /// covers senders blocked on *this* endpoint's receive queue, and
    /// `accept_waiters` covers a listening endpoint.
    read_waiters: WaitQueue,
    write_waiters: WaitQueue,
    accept_waiters: WaitQueue,
}

static SOCK_LOCK: IrqSpinLock = IrqSpinLock::new();
static mut ENDPOINTS: [Option<Box<Endpoint>>; MAX_ENDPOINTS] = [const { None }; MAX_ENDPOINTS];

/// Default to the pinned wait-queue path.  `legacy` is the historical
/// single-slot + `block_ticks(2)` implementation, kept only so the matched
/// benchmark can measure both paths in one boot.
static UNIX_WAITQ: AtomicBool = AtomicBool::new(true);

pub fn waitq_enabled() -> bool {
    UNIX_WAITQ.load(Ordering::Relaxed)
}

pub fn set_waitq(on: bool) {
    UNIX_WAITQ.store(on, Ordering::Relaxed);
}

/// Result of the atomic test-and-register helper.
pub const WAIT_READY: u8 = 0;
pub const WAIT_SLEEPING: u8 = 1;
pub const WAIT_NOROOM: u8 = 2;

fn wake_pid(pid: u32) {
    if pid != 0 {
        unsafe {
            crate::sched::wake_task(pid);
        }
    }
}

/// EOF for a connected stream: the peer endpoint is gone or has shut down its
/// write side.  Datagram sockets never report EOF.  The caller holds
/// `SOCK_LOCK`.
fn recv_eof(e: &Endpoint) -> bool {
    if e.sock_type == SOCK_DGRAM {
        return false;
    }
    match (e.connected, e.peer) {
        (true, NONE) => true,
        (true, p) => match unsafe { ENDPOINTS.get(p as usize) } {
            Some(Some(p)) => !p.used || p.shut_wr,
            _ => true,
        },
        _ => false,
    }
}

/// Readiness for epoll/poll: data, EOF, a read shutdown, or a pending
/// connection on a listener.
fn read_ready_now(e: &Endpoint) -> bool {
    e.shut_rd || !e.rq.is_empty() || recv_eof(e) || (e.listening && !e.pending.is_empty())
}

/// Writability as `readiness()` reports it: a peer receive queue with space,
/// or an unconnected datagram socket (which has no queue to fill).
fn writable_now(e: &Endpoint) -> bool {
    if e.shut_wr {
        return false;
    }
    let target = if e.peer != NONE { e.peer } else { e.dgram_peer };
    if target == NONE {
        e.sock_type == SOCK_DGRAM || !e.connected
    } else {
        match unsafe { ENDPOINTS.get(target as usize) } {
            Some(Some(p)) => {
                p.used
                    && !p.shut_rd
                    && p.qbytes < MAX_QUEUE_BYTES
                    && p.rq.len() < MAX_SEGMENTS
            }
            _ => false,
        }
    }
}

/// One AF_UNIX endpoint watched by epoll/poll.  `write_target` is the peer
/// endpoint whose receive queue determines writability; it is filled by
/// `arm_watches` and used by `cancel_watches`.
#[derive(Clone, Copy)]
pub struct Watch {
    pub id: u16,
    pub want_read: bool,
    pub want_write: bool,
    pub write_target: u16,
}

/// Atomically test every watched endpoint and register the task on all of
/// them.  Returns `WAIT_READY` if any watch is already satisfied, otherwise
/// `WAIT_SLEEPING` with the task marked sleeping.
pub fn arm_watches(watches: &mut [Watch], slot: u32, deadline: u64) -> u8 {
    let _g = SOCK_LOCK.lock();
    for w in watches.iter_mut() {
        let e = match unsafe { ENDPOINTS.get(w.id as usize) } {
            Some(Some(e)) if e.used => e,
            _ => return WAIT_READY,
        };
        if (w.want_read && read_ready_now(e)) || (w.want_write && writable_now(e)) {
            return WAIT_READY;
        }
        if w.want_write {
            let target = if e.peer != NONE { e.peer } else { e.dgram_peer };
            if target == NONE {
                return WAIT_READY;
            }
            w.write_target = target;
        }
    }
    let mut armed = 0usize;
    for w in watches.iter() {
        let Some(Some(e)) = (unsafe { ENDPOINTS.get_mut(w.id as usize) }) else {
            for prev in &watches[..armed] {
                cancel_watch_locked(prev, slot);
            }
            return WAIT_READY;
        };
        if w.want_read {
            // A listening endpoint signals new connections on its accept
            // queue, not its data-read queue.  Arming the latter here left
            // Xwayland's epoll sleep blind to a connection that arrived
            // after the watch was armed: the X11 probe (and later xeyes)
            // sat in connect/XOpenDisplay with the listener pending.
            let ok = if e.listening {
                e.accept_waiters.enqueue(Waiter::new(slot))
            } else {
                e.read_waiters.enqueue(Waiter::new(slot))
            };
            if !ok {
                for prev in &watches[..armed] {
                    cancel_watch_locked(prev, slot);
                }
                return WAIT_NOROOM;
            }
        }
        if w.want_write {
            let ok = match unsafe { ENDPOINTS.get_mut(w.write_target as usize) } {
                Some(Some(t)) if t.used => t.write_waiters.enqueue(Waiter::new(slot)),
                _ => false,
            };
            if !ok {
                if w.want_read {
                    e.read_waiters.remove_slot(slot);
                }
                for prev in &watches[..armed] {
                    cancel_watch_locked(prev, slot);
                }
                return WAIT_READY;
            }
        }
        armed += 1;
    }
    unsafe { crate::sched::prepare_sleep(deadline) };
    WAIT_SLEEPING
}

fn cancel_watch_locked(w: &Watch, slot: u32) {
    if w.want_read {
        if let Some(Some(e)) = (unsafe { ENDPOINTS.get_mut(w.id as usize) }) {
            if e.listening {
                e.accept_waiters.remove_slot(slot);
            } else {
                e.read_waiters.remove_slot(slot);
            }
        }
    }
    if w.want_write && w.write_target != NONE {
        if let Some(Some(e)) = (unsafe { ENDPOINTS.get_mut(w.write_target as usize) }) {
            e.write_waiters.remove_slot(slot);
        }
    }
}

pub fn cancel_watches(watches: &[Watch], slot: u32) {
    let _g = SOCK_LOCK.lock();
    for w in watches {
        cancel_watch_locked(w, slot);
    }
}

/// Drain all three queues plus the legacy scalars into an unbounded wake
/// list.  Used only on teardown, where correctness beats the bounded batch.
fn drain_endpoint(e: &mut Endpoint, out: &mut Vec<u32>) {
    e.read_waiters.drain_slots(out);
    e.write_waiters.drain_slots(out);
    e.accept_waiters.drain_slots(out);
    if e.rwait != 0 {
        out.push(e.rwait);
        e.rwait = 0;
    }
    if e.wwait != 0 {
        out.push(e.wwait);
        e.wwait = 0;
    }
}

/// Atomically test "target receive queue is full" and register the sender on
/// the target's write queue.  Returns `(state, target_id)`; the caller
/// schedules and then cancels `target_id`.
pub fn wait_send(
    id: u16,
    dest: Option<&[u8]>,
    len: usize,
    slot: u32,
    deadline: u64,
) -> (u8, u16) {
    let _g = SOCK_LOCK.lock();
    let e = match unsafe { ENDPOINTS.get_mut(id as usize) } {
        Some(Some(e)) if e.used => e,
        _ => return (WAIT_READY, NONE),
    };
    let target = target_of(e, dest);
    if e.shut_wr || target == NONE {
        return (WAIT_READY, NONE);
    }
    let t = match unsafe { ENDPOINTS.get_mut(target as usize) } {
        Some(Some(t)) if t.used && !t.listening => t,
        _ => return (WAIT_READY, NONE),
    };
    if t.shut_rd || (t.qbytes + len <= MAX_QUEUE_BYTES && t.rq.len() < MAX_SEGMENTS) {
        return (WAIT_READY, target);
    }
    if !t.write_waiters.enqueue(Waiter::new(slot)) {
        return (WAIT_NOROOM, target);
    }
    unsafe { crate::sched::prepare_sleep(deadline) };
    (WAIT_SLEEPING, target)
}

/// Atomically test for a receive segment and register on this endpoint.
pub fn wait_recv(id: u16, slot: u32, deadline: u64) -> u8 {
    let _g = SOCK_LOCK.lock();
    let e = match unsafe { ENDPOINTS.get_mut(id as usize) } {
        Some(Some(e)) if e.used => e,
        _ => return WAIT_READY,
    };
    if e.shut_rd || !e.rq.is_empty() || recv_eof(e) || e.listening {
        return WAIT_READY;
    }
    if !e.read_waiters.enqueue(Waiter::new(slot)) {
        return WAIT_NOROOM;
    }
    unsafe { crate::sched::prepare_sleep(deadline) };
    WAIT_SLEEPING
}

/// Atomically test for a pending connection and register on the listener.
pub fn wait_accept(id: u16, slot: u32, deadline: u64) -> u8 {
    let _g = SOCK_LOCK.lock();
    let e = match unsafe { ENDPOINTS.get_mut(id as usize) } {
        Some(Some(e)) if e.used => e,
        _ => return WAIT_READY,
    };
    if !e.listening || !e.pending.is_empty() {
        return WAIT_READY;
    }
    if !e.accept_waiters.enqueue(Waiter::new(slot)) {
        return WAIT_NOROOM;
    }
    unsafe { crate::sched::prepare_sleep(deadline) };
    WAIT_SLEEPING
}

pub fn cancel_read(id: u16, slot: u32) {
    let _g = SOCK_LOCK.lock();
    if let Some(Some(e)) = unsafe { ENDPOINTS.get_mut(id as usize) } {
        e.read_waiters.remove_slot(slot);
    }
}

pub fn cancel_write(id: u16, slot: u32) {
    let _g = SOCK_LOCK.lock();
    if let Some(Some(e)) = unsafe { ENDPOINTS.get_mut(id as usize) } {
        e.write_waiters.remove_slot(slot);
    }
}

pub fn cancel_accept(id: u16, slot: u32) {
    let _g = SOCK_LOCK.lock();
    if let Some(Some(e)) = unsafe { ENDPOINTS.get_mut(id as usize) } {
        e.accept_waiters.remove_slot(slot);
    }
}

/// True while a listening endpoint has a connection waiting in its accept
/// queue.  Edge-triggered epoll uses this to distinguish a listener that was
/// drained and refilled from a stale readiness bit.
pub fn listener_has_pending(id: u16) -> bool {
    let _g = SOCK_LOCK.lock();
    match unsafe { ENDPOINTS.get(id as usize) } {
        Some(Some(e)) if e.used && e.listening => !e.pending.is_empty(),
        _ => false,
    }
}

/// (blocked readers, blocked senders, blocked acceptors); diagnostics only.
pub fn waiter_stats() -> (usize, usize, usize) {
    let _g = SOCK_LOCK.lock();
    let mut r = 0;
    let mut w = 0;
    let mut a = 0;
    for i in 0..MAX_ENDPOINTS {
        if let Some(Some(e)) = unsafe { ENDPOINTS.get(i) } {
            if e.used {
                r += e.read_waiters.len();
                w += e.write_waiters.len();
                a += e.accept_waiters.len();
            }
        }
    }
    (r, w, a)
}

/// Drop every registration owned by an exiting task; called by
/// `pipe::forget_task`.
pub fn forget_task(slot: u32) {
    let _g = SOCK_LOCK.lock();
    for i in 0..MAX_ENDPOINTS {
        if let Some(Some(e)) = unsafe { ENDPOINTS.get_mut(i) } {
            e.read_waiters.remove_slot(slot);
            e.write_waiters.remove_slot(slot);
            e.accept_waiters.remove_slot(slot);
        }
    }
}

/// Blocking helpers: register under `SOCK_LOCK`, schedule with interrupts
/// disabled, cancel on return.  Mirrors `linux::pipe_block`.
pub fn block_send(
    id: u16,
    dest: Option<&[u8]>,
    len: usize,
    slot: u32,
    deadline: u64,
) -> (u8, u16) {
    unsafe {
        let flags = cpu::save_and_disable();
        let r = wait_send(id, dest, len, slot, deadline);
        if r.0 == WAIT_SLEEPING {
            crate::sched::schedule();
            cancel_write(r.1, slot);
        }
        cpu::restore_flags(flags);
        r
    }
}

pub fn block_recv(id: u16, slot: u32, deadline: u64) -> u8 {
    unsafe {
        let flags = cpu::save_and_disable();
        let r = wait_recv(id, slot, deadline);
        if r == WAIT_SLEEPING {
            crate::sched::schedule();
            cancel_read(id, slot);
        }
        cpu::restore_flags(flags);
        r
    }
}

pub fn block_accept(id: u16, slot: u32, deadline: u64) -> u8 {
    unsafe {
        let flags = cpu::save_and_disable();
        let r = wait_accept(id, slot, deadline);
        if r == WAIT_SLEEPING {
            crate::sched::schedule();
            cancel_accept(id, slot);
        }
        cpu::restore_flags(flags);
        r
    }
}

fn valid_type(t: u8) -> bool {
    matches!(t, SOCK_STREAM | SOCK_DGRAM | SOCK_SEQPACKET)
}

/// Create an endpoint with one reference owned by the caller.
pub fn create(sock_type: u8) -> Option<u16> {
    if !valid_type(sock_type) {
        return None;
    }
    let _g = SOCK_LOCK.lock();
    for i in 0..MAX_ENDPOINTS {
        if unsafe { ENDPOINTS[i].is_none() } {
            let pid = crate::sched::current_tgid();
            let c = crate::cred::current();
            unsafe {
                ENDPOINTS[i] = Some(Box::new(Endpoint {
                    used: true,
                    refs: 1,
                    sock_type,
                    listening: false,
                    connected: false,
                    peer: NONE,
                    peer_closed: false,
                    dgram_peer: NONE,
                    backlog: 0,
                    pending: VecDeque::new(),
                    rq: VecDeque::new(),
                    qbytes: 0,
                    name: [0; NAME_MAX],
                    namelen: 0,
                    pid,
                    uid: c.euid,
                    gid: c.egid,
                    passcred: false,
                    shut_rd: false,
                    shut_wr: false,
                    rwait: 0,
                    wwait: 0,
                    read_waiters: WaitQueue::new(),
                    write_waiters: WaitQueue::new(),
                    accept_waiters: WaitQueue::new(),
                }));
            }
            return Some(i as u16);
        }
    }
    None
}

pub fn retain(id: u16) {
    let _g = SOCK_LOCK.lock();
    if let Some(Some(e)) = unsafe { ENDPOINTS.get_mut(id as usize) } {
        if e.used {
            e.refs = e.refs.saturating_add(1);
        }
    }
}

/// Drop one reference.  Queued descriptors and pending server endpoints are
/// released after the table lock is dropped.
pub fn release(id: u16) {
    let mut fds: Vec<*mut OpenFile> = Vec::new();
    let mut pending: Vec<u16> = Vec::new();
    let mut wakes: Vec<u32> = Vec::new();
    {
        let _g = SOCK_LOCK.lock();
        let Some(slot) = (unsafe { ENDPOINTS.get_mut(id as usize) }) else { return };
        let Some(e) = slot else { return };
        if !e.used {
            return;
        }
        e.refs = e.refs.saturating_sub(1);
        if e.refs == 0 {
            e.used = false;
            for seg in e.rq.drain(..) {
                for f in seg.fds {
                    fds.push(f);
                }
            }
            for p in e.pending.drain(..) {
                pending.push(p);
            }
            // Every task blocked on this endpoint must be woken before the
            // box (and its wait queues) is destroyed; otherwise it would sleep
            // until its 60 s deadline with no object left to wake it.
            drain_endpoint(e, &mut wakes);
            if e.peer != NONE {
                if let Some(Some(p)) = unsafe { ENDPOINTS.get_mut(e.peer as usize) } {
                    if p.used {
                        p.peer = NONE;
                        p.peer_closed = true;
                        drain_endpoint(p, &mut wakes);
                    }
                }
            }
            for p in pending.iter() {
                if let Some(Some(s)) = unsafe { ENDPOINTS.get_mut(*p as usize) } {
                    if s.used && s.peer != NONE {
                        if let Some(Some(c)) = unsafe { ENDPOINTS.get_mut(s.peer as usize) } {
                            c.peer = NONE;
                            c.peer_closed = true;
                            drain_endpoint(c, &mut wakes);
                        }
                        s.peer = NONE;
                        s.peer_closed = true;
                    }
                }
            }
            *slot = None;
        }
    }
    for fd in fds {
        unsafe {
            fdtable::open_put(fd);
        }
    }
    for p in pending {
        release(p);
    }
    // A release can run underneath `SCHED_LOCK` from descriptor teardown, so
    // defer instead of taking the scheduler lock recursively.
    for slot in wakes {
        crate::sched::defer_wake(slot);
    }
}

pub fn getsock_type(id: u16) -> Option<u8> {
    let _g = SOCK_LOCK.lock();
    match unsafe { ENDPOINTS.get(id as usize) } {
        Some(Some(e)) if e.used => Some(e.sock_type),
        _ => None,
    }
}

fn name_matches(e: &Endpoint, name: &[u8]) -> bool {
    e.namelen as usize == name.len() && e.name[..name.len()] == *name
}

/// True when some live endpoint is bound to `name`.
///
/// A bound AF_UNIX address is a registry entry, not a VFS node: `bind` records
/// it in `ENDPOINTS` and nothing is created under `/run`.  A caller that waits
/// for the socket file to appear therefore waits forever, which is how `gui`
/// came to SIGKILL a perfectly healthy compositor.  This is the correct
/// question to ask.  It takes the same `SOCK_LOCK` as `bind`, so the answer
/// cannot disagree with the registry.
pub fn name_bound(name: &[u8]) -> bool {
    if name.is_empty() {
        return false;
    }
    let _g = SOCK_LOCK.lock();
    for i in 0..MAX_ENDPOINTS {
        if let Some(Some(e)) = unsafe { ENDPOINTS.get(i) } {
            if e.used && e.namelen > 0 && name_matches(e, name) {
                return true;
            }
        }
    }
    false
}

pub fn bind(id: u16, name: &[u8]) -> Result<(), i32> {
    if name.is_empty() || name.len() > NAME_MAX {
        return Err(EINVAL);
    }
    let _g = SOCK_LOCK.lock();
    for i in 0..MAX_ENDPOINTS {
        if i == id as usize {
            continue;
        }
        if let Some(Some(o)) = unsafe { ENDPOINTS.get(i) } {
            if o.used && o.namelen > 0 && name_matches(o, name) {
                return Err(EADDRINUSE);
            }
        }
    }
    match unsafe { ENDPOINTS.get_mut(id as usize) } {
        Some(Some(e)) if e.used => {
            if e.namelen > 0 {
                return Err(EINVAL);
            }
            e.name[..name.len()].copy_from_slice(name);
            e.namelen = name.len() as u8;
            Ok(())
        }
        _ => Err(EBADF),
    }
}

/// `socketpair(2)`: connect two freshly created endpoints.
pub fn pair(a: u16, b: u16) -> Result<(), i32> {
    let _g = SOCK_LOCK.lock();
    let ta = match unsafe { ENDPOINTS.get(a as usize) } {
        Some(Some(e)) if e.used => e.sock_type,
        _ => return Err(EBADF),
    };
    let tb = match unsafe { ENDPOINTS.get(b as usize) } {
        Some(Some(e)) if e.used => e.sock_type,
        _ => return Err(EBADF),
    };
    if ta != tb {
        return Err(EINVAL);
    }
    if let Some(Some(e)) = unsafe { ENDPOINTS.get_mut(a as usize) } {
        e.peer = b as u16;
        e.connected = true;
        e.peer_closed = false;
    }
    if let Some(Some(e)) = unsafe { ENDPOINTS.get_mut(b as usize) } {
        e.peer = a as u16;
        e.connected = true;
        e.peer_closed = false;
    }
    Ok(())
}

pub fn peer_name(id: u16) -> Option<([u8; NAME_MAX], u8)> {
    let _g = SOCK_LOCK.lock();
    let e = match unsafe { ENDPOINTS.get(id as usize) } {
        Some(Some(e)) if e.used => e,
        _ => return None,
    };
    let peer = if e.peer != NONE { e.peer } else { e.dgram_peer };
    if peer == NONE {
        return Some(([0; NAME_MAX], 0));
    }
    match unsafe { ENDPOINTS.get(peer as usize) } {
        Some(Some(p)) if p.used => Some((p.name, p.namelen)),
        _ => Some(([0; NAME_MAX], 0)),
    }
}

pub fn listen(id: u16, backlog: u32) -> Result<(), i32> {
    let _g = SOCK_LOCK.lock();
    match unsafe { ENDPOINTS.get_mut(id as usize) } {
        Some(Some(e)) if e.used => {
            if e.sock_type == SOCK_DGRAM {
                return Err(EOPNOTSUPP);
            }
            e.listening = true;
            // Linux clamps an AF_UNIX backlog to `somaxconn` (4096 by
            // default).  The old cap of 16 was a real incompatibility: D-Bus
            // and Firefox's socket servers call `listen(fd, 128)`, and a
            // 16-deep accept queue drops simultaneous connects.  The queue is
            // a heap `VecDeque`, so this costs nothing until it is used, and
            // `backlog` is a `u8`, which holds 128.
            e.backlog = backlog.min(128) as u8;
            Ok(())
        }
        _ => Err(EBADF),
    }
}

/// True when some live AF_UNIX endpoint has bound `name` and is listening.
/// The native VFS has no socket inodes (a bind is not a file create), so a
/// launcher cannot wait for a socket path with `lookup()`.  This is the
/// kernel-side equivalent for `gui`'s compositor-ready wait.
pub fn listening_name_exists(name: &[u8]) -> bool {
    if name.is_empty() || name.len() > NAME_MAX {
        return false;
    }
    let _g = SOCK_LOCK.lock();
    unsafe { find_bound(name, true) != u16::MAX }
}

fn find_bound(name: &[u8], listening_only: bool) -> u16 {
    for i in 0..MAX_ENDPOINTS {
        if let Some(Some(e)) = unsafe { ENDPOINTS.get(i) } {
            if e.used
                && e.namelen > 0
                && (!listening_only || e.listening)
                && name_matches(e, name)
            {
                return i as u16;
            }
        }
    }
    NONE
}

/// `connect(2)`.  Stream/seqpacket create a new server-side endpoint on the
/// listener; datagram sockets just remember the destination.
pub fn connect(id: u16, name: &[u8]) -> Result<(), i32> {
    if name.is_empty() || name.len() > NAME_MAX {
        return Err(EINVAL);
    }
    let mut wakes = WakeList::new();
    {
        let _g = SOCK_LOCK.lock();
        let (sock_type, dgram) = match unsafe { ENDPOINTS.get(id as usize) } {
            Some(Some(e)) if e.used => (e.sock_type, e.sock_type == SOCK_DGRAM),
            _ => return Err(EBADF),
        };
        let target = find_bound(name, !dgram);
        if target == NONE {
            return Err(if dgram { ECONNREFUSED } else { ENOENT });
        }
        if dgram {
            match unsafe { ENDPOINTS.get_mut(id as usize) } {
                Some(Some(e)) => {
                    e.dgram_peer = target;
                    e.connected = true;
                }
                _ => return Err(EBADF),
            }
            return Ok(());
        }
        let _ = sock_type;
        let (backlog, full) = match unsafe { ENDPOINTS.get(target as usize) } {
            Some(Some(l)) if l.used && l.listening => {
                let cap = (l.backlog as usize).max(1);
                (cap, l.pending.len() >= cap)
            }
            _ => return Err(ECONNREFUSED),
        };
        if full {
            return Err(EAGAIN);
        }
        let Some(server) = alloc_locked() else { return Err(EAGAIN) };
        // alloc_locked installed a new endpoint with refs = 1.
        {
            let s = unsafe { ENDPOINTS[server as usize].as_mut().unwrap() };
            s.sock_type = sock_type;
            s.pid = crate::sched::current_tgid();
            s.peer = id as u16;
            s.connected = true;
            s.peer_closed = false;
        }
        {
            let c = unsafe { ENDPOINTS[id as usize].as_mut().unwrap() };
            c.peer = server as u16;
            c.connected = true;
            c.peer_closed = false;
            c.dgram_peer = NONE;
        }
        {
            let l = unsafe { ENDPOINTS[target as usize].as_mut().unwrap() };
            l.pending.push_back(server as u16);
            // Wake one (or all) acceptors.  A woken task that is merely
            // returning EINTR leaves the pending entry in place, so waking
            // every waiter cannot lose the connection.
            l.accept_waiters.drain_into(&mut wakes);
            if l.rwait != 0 {
                wakes.push(l.rwait);
                l.rwait = 0;
            }
        }
        let _ = backlog;
    }
    wakes.wake_now();
    Ok(())
}

fn alloc_locked() -> Option<u16> {
    for i in 0..MAX_ENDPOINTS {
        if unsafe { ENDPOINTS[i].is_none() } {
            unsafe {
                ENDPOINTS[i] = Some(Box::new(Endpoint {
                    used: true,
                    refs: 1,
                    sock_type: SOCK_STREAM,
                    listening: false,
                    connected: false,
                    peer: NONE,
                    peer_closed: false,
                    dgram_peer: NONE,
                    backlog: 0,
                    pending: VecDeque::new(),
                    rq: VecDeque::new(),
                    qbytes: 0,
                    name: [0; NAME_MAX],
                    namelen: 0,
                    pid: crate::sched::current_tgid(),
                    uid: crate::cred::current().euid,
                    gid: crate::cred::current().egid,
                    passcred: false,
                    shut_rd: false,
                    shut_wr: false,
                    rwait: 0,
                    wwait: 0,
                    read_waiters: WaitQueue::new(),
                    write_waiters: WaitQueue::new(),
                    accept_waiters: WaitQueue::new(),
                }));
            }
            return Some(i as u16);
        }
    }
    None
}

/// Accept a pending connection.  Returns the new endpoint id (one reference
/// transferred to the caller) or `None` when the queue is empty.
pub fn accept(id: u16) -> Result<Option<u16>, i32> {
    let mut server = None;
    {
        let _g = SOCK_LOCK.lock();
        match unsafe { ENDPOINTS.get_mut(id as usize) } {
            Some(Some(e)) if e.used => {
                if !e.listening {
                    return Err(EINVAL);
                }
                if let Some(s) = e.pending.pop_front() {
                    server = Some(s);
                }
            }
            _ => return Err(EBADF),
        }
    }
    Ok(server)
}

pub fn accept_wait(id: u16, timeout_ticks: u64) -> Result<Option<u16>, i32> {
    let deadline = crate::pit::ticks().saturating_add(timeout_ticks);
    let slot = crate::sched::current_pid();
    let use_wq = waitq_enabled();
    loop {
        match accept(id)? {
            Some(s) => return Ok(Some(s)),
            None => {
                if crate::linux::signal_pending() {
                    return Err(EINTR);
                }
                if crate::pit::ticks() >= deadline {
                    return Err(EAGAIN);
                }
                if use_wq {
                    block_accept(id, slot, deadline);
                } else {
                    {
                        let _g = SOCK_LOCK.lock();
                        if let Some(Some(e)) = unsafe { ENDPOINTS.get_mut(id as usize) } {
                            if e.used {
                                e.rwait = slot;
                            }
                        }
                    }
                    crate::linux::block_ticks(2);
                }
            }
        }
    }
}

pub fn shutdown(id: u16, how: i32) -> Result<(), i32> {
    let mut wakes: Vec<u32> = Vec::new();
    {
        let _g = SOCK_LOCK.lock();
        let e = match unsafe { ENDPOINTS.get_mut(id as usize) } {
            Some(Some(e)) if e.used => e,
            _ => return Err(EBADF),
        };
        match how {
            0 => e.shut_rd = true,
            1 => e.shut_wr = true,
            2 => {
                e.shut_rd = true;
                e.shut_wr = true;
            }
            _ => return Err(EINVAL),
        }
        // A local read shutdown wakes readers blocked on this endpoint; a
        // write shutdown gives the peer EOF and unblocks senders waiting for
        // space in this endpoint's receive queue.
        e.read_waiters.drain_slots(&mut wakes);
        if e.rwait != 0 {
            wakes.push(e.rwait);
            e.rwait = 0;
        }
        if e.peer != NONE {
            if let Some(Some(p)) = unsafe { ENDPOINTS.get_mut(e.peer as usize) } {
                if p.used {
                    p.read_waiters.drain_slots(&mut wakes);
                    p.write_waiters.drain_slots(&mut wakes);
                    if p.rwait != 0 {
                        wakes.push(p.rwait);
                        p.rwait = 0;
                    }
                    if p.wwait != 0 {
                        wakes.push(p.wwait);
                        p.wwait = 0;
                    }
                }
            }
        }
    }
    for slot in wakes {
        wake_pid(slot);
    }
    Ok(())
}

/// Copy of an endpoint's bound name (raw `sun_path` bytes).
/// The endpoint id on the other side of this connection, or `None` when the
/// socket has no peer (unconnected, or the peer has been released).  Used by
/// the gated IPC diagnostic to trace both directions of one channel without
/// guessing the peer's descriptor number.
pub fn peer_endpoint(id: u16) -> Option<u16> {
    let _g = SOCK_LOCK.lock();
    let e = match unsafe { ENDPOINTS.get(id as usize) } {
        Some(Some(e)) if e.used => e,
        _ => return None,
    };
    let peer = if e.peer != NONE { e.peer } else { e.dgram_peer };
    if peer == NONE {
        return None;
    }
    match unsafe { ENDPOINTS.get(peer as usize) } {
        Some(Some(p)) if p.used => Some(peer),
        _ => None,
    }
}

pub fn get_name(id: u16) -> Option<([u8; NAME_MAX], u8)> {
    let _g = SOCK_LOCK.lock();
    match unsafe { ENDPOINTS.get(id as usize) } {
        Some(Some(e)) if e.used => Some((e.name, e.namelen)),
        _ => None,
    }
}

/// Peer credentials: (pid, uid, gid).
pub fn peer_cred(id: u16) -> Option<(u32, u32, u32)> {
    let _g = SOCK_LOCK.lock();
    let e = match unsafe { ENDPOINTS.get(id as usize) } {
        Some(Some(e)) if e.used => e,
        _ => return None,
    };
    let peer = if e.peer != NONE { e.peer } else { e.dgram_peer };
    let peer = if peer != NONE {
        match unsafe { ENDPOINTS.get(peer as usize) } {
            Some(Some(p)) if p.used => (p.pid, p.uid, p.gid),
            _ => (e.pid, e.uid, e.gid),
        }
    } else {
        (e.pid, e.uid, e.gid)
    };
    Some(peer)
}

pub fn set_passcred(id: u16, on: bool) {
    let _g = SOCK_LOCK.lock();
    if let Some(Some(e)) = unsafe { ENDPOINTS.get_mut(id as usize) } {
        if e.used {
            e.passcred = on;
        }
    }
}

pub fn get_passcred(id: u16) -> bool {
    let _g = SOCK_LOCK.lock();
    match unsafe { ENDPOINTS.get(id as usize) } {
        Some(Some(e)) if e.used => e.passcred,
        _ => false,
    }
}

fn target_of(e: &Endpoint, dest: Option<&[u8]>) -> u16 {
    if let Some(name) = dest {
        if e.sock_type == SOCK_DGRAM {
            let t = find_bound(name, false);
            if t != NONE {
                return t;
            }
        }
    }
    if e.peer != NONE {
        e.peer
    } else {
        e.dgram_peer
    }
}

/// Queue `data` and pre-retained descriptors.  On error the caller still owns
/// the descriptors and must release them.
pub fn send(
    id: u16,
    dest: Option<&[u8]>,
    data: &[u8],
    fds: &mut Vec<*mut OpenFile>,
    nonblock: bool,
) -> Result<usize, i32> {
    if fds.len() > MAX_FDS_PER_MSG {
        return Err(EINVAL);
    }
    if data.len() > MAX_QUEUE_BYTES {
        return Err(-90); // EMSGSIZE
    }
    let deadline = crate::pit::ticks().saturating_add(60_000);
    let slot = crate::sched::current_pid();
    loop {
        let mut wakes = WakeList::new();
        let mut retry = false;
        let res = {
            let _g = SOCK_LOCK.lock();
            let (sock_type, target, shut_wr, peer_closed, from, from_len) = {
                let e = match unsafe { ENDPOINTS.get_mut(id as usize) } {
                    Some(Some(e)) if e.used => e,
                    _ => return Err(EBADF),
                };
                let target = target_of(e, dest);
                (e.sock_type, target, e.shut_wr, e.peer_closed, e.name, e.namelen)
            };
            if shut_wr {
                Err(EPIPE)
            } else if target == NONE {
                Err(if sock_type == SOCK_DGRAM {
                    ECONNREFUSED
                } else if peer_closed {
                    EPIPE
                } else {
                    ENOTCONN
                })
            } else {
                let t = match unsafe { ENDPOINTS.get_mut(target as usize) } {
                    Some(Some(t)) if t.used && !t.listening => t,
                    _ => return Err(ECONNREFUSED),
                };
                if t.shut_rd {
                    Err(EPIPE)
                } else if t.qbytes + data.len() > MAX_QUEUE_BYTES || t.rq.len() >= MAX_SEGMENTS {
                    retry = true;
                    if !waitq_enabled() {
                        t.wwait = slot;
                    }
                    Err(EAGAIN)
                } else {
                    let c = crate::cred::current();
                    let seg = Segment {
                        data: data.to_vec(),
                        fds: core::mem::take(fds),
                        pid: unsafe { crate::sched::current_tgid() },
                        uid: c.uid,
                        gid: c.gid,
                        from,
                        from_len,
                        truncated: false,
                        eof: false,
                    };
                    t.qbytes += seg.data.len();
                    t.rq.push_back(seg);
                    t.read_waiters.drain_into(&mut wakes);
                    if t.rwait != 0 {
                        wakes.push(t.rwait);
                        t.rwait = 0;
                    }
                    if sock_type == SOCK_STREAM && t.sock_type == SOCK_STREAM {
                        // stream peers are byte-oriented
                    }
                    Ok(data.len())
                }
            }
        };
        wakes.wake_now();
        if let Ok(n) = res {
            return Ok(n);
        }
        if !retry {
            return res;
        }
        if nonblock {
            return res;
        }
        if crate::linux::signal_pending() {
            return Err(EINTR);
        }
        if crate::pit::ticks() >= deadline {
            return res;
        }
        if waitq_enabled() {
            block_send(id, dest, data.len(), slot, deadline);
        } else {
            crate::linux::block_ticks(2);
        }
    }
}

/// Receive at most `max` bytes.  Returns `Ok(None)` only if the socket would
/// block (never for a non-blocking fd).
pub fn recv(id: u16, max: usize, nonblock: bool) -> Result<Option<Segment>, i32> {
    let deadline = crate::pit::ticks().saturating_add(60_000);
    let slot = crate::sched::current_pid();
    let use_wq = waitq_enabled();
    loop {
        let mut wakes = WakeList::new();
        let mut wait = false;
        let mut ret: Option<Result<Option<Segment>, i32>> = None;
        {
            let _g = SOCK_LOCK.lock();
            let e = match unsafe { ENDPOINTS.get_mut(id as usize) } {
                Some(Some(e)) if e.used => e,
                _ => return Err(EBADF),
            };
            if e.shut_rd {
                ret = Some(Ok(Some(Segment {
                    data: Vec::new(),
                    fds: Vec::new(),
                    pid: e.pid,
                    uid: e.uid,
                    gid: e.gid,
                    from: e.name,
                    from_len: e.namelen,
                    truncated: false,
                    eof: true,
                })));
            } else if let Some(mut seg) = e.rq.pop_front() {
                e.qbytes = e.qbytes.saturating_sub(seg.data.len());
                if seg.data.len() > max {
                    if e.sock_type == SOCK_STREAM {
                        // Stream reads may consume a prefix; keep the rest at
                        // the front.  Ancillary data stays with the first part.
                        let rest = seg.data.split_off(max);
                        let rem = Segment {
                            data: rest,
                            fds: Vec::new(),
                            pid: seg.pid,
                            uid: seg.uid,
                            gid: seg.gid,
                            from: seg.from,
                            from_len: seg.from_len,
                            truncated: false,
                            eof: false,
                        };
                        e.qbytes = e.qbytes.saturating_add(rem.data.len());
                        e.rq.push_front(rem);
                    } else {
                        seg.data.truncate(max);
                        seg.truncated = true;
                    }
                }
                // Space is available now; wake senders blocked on this
                // endpoint's queue.
                e.write_waiters.drain_into(&mut wakes);
                if e.wwait != 0 {
                    wakes.push(e.wwait);
                    e.wwait = 0;
                }
                ret = Some(Ok(Some(Segment {
                    data: seg.data,
                    fds: seg.fds,
                    pid: seg.pid,
                    uid: seg.uid,
                    gid: seg.gid,
                    from: seg.from,
                    from_len: seg.from_len,
                    truncated: seg.truncated,
                    eof: false,
                })));
            } else if recv_eof(e) {
                ret = Some(Ok(Some(Segment {
                    data: Vec::new(),
                    fds: Vec::new(),
                    pid: e.pid,
                    uid: e.uid,
                    gid: e.gid,
                    from: e.name,
                    from_len: e.namelen,
                    truncated: false,
                    eof: true,
                })));
            } else if e.listening {
                ret = Some(Err(EINVAL));
            } else {
                wait = true;
                if !use_wq {
                    e.rwait = slot;
                }
            }
        }
        wakes.wake_now();
        if let Some(r) = ret {
            return r;
        }
        if !wait {
            return Err(EAGAIN);
        }
        if nonblock {
            return Ok(None);
        }
        if crate::linux::signal_pending() {
            return Err(EINTR);
        }
        if crate::pit::ticks() >= deadline {
            return Ok(None);
        }
        if use_wq {
            block_recv(id, slot, deadline);
        } else {
            crate::linux::block_ticks(2);
        }
    }
}

#[derive(Clone, Copy)]
pub struct Readiness {
    pub readable: bool,
    pub writable: bool,
    pub hup: bool,
}

pub fn readiness(id: u16) -> Option<Readiness> {
    let _g = SOCK_LOCK.lock();
    let e = match unsafe { ENDPOINTS.get(id as usize) } {
        Some(Some(e)) if e.used => e,
        _ => return None,
    };
    if e.listening {
        return Some(Readiness {
            readable: !e.pending.is_empty(),
            writable: false,
            hup: false,
        });
    }
    let eof = if e.connected && e.sock_type != SOCK_DGRAM {
        match e.peer {
            NONE => true,
            p => match unsafe { ENDPOINTS.get(p as usize) } {
                Some(Some(p)) => !p.used || p.shut_wr,
                _ => true,
            },
        }
    } else {
        false
    };
    let writable_target = if e.peer != NONE {
        e.peer
    } else {
        e.dgram_peer
    };
    let writable = if e.shut_wr {
        false
    } else if writable_target == NONE {
        e.sock_type == SOCK_DGRAM || !e.connected
    } else {
        match unsafe { ENDPOINTS.get(writable_target as usize) } {
            Some(Some(p)) => p.used && !p.shut_rd
                && p.qbytes < MAX_QUEUE_BYTES && p.rq.len() < MAX_SEGMENTS,
            _ => false,
        }
    };
    Some(Readiness {
        readable: !e.rq.is_empty() || eof || e.shut_rd,
        writable,
        hup: eof,
    })
}

/// One AF_UNIX endpoint, as `/proc/net/unix` reports it.
#[derive(Clone, Copy)]
pub struct UnixSockInfo {
    pub slot: u16,
    pub sock_type: u8,
    pub listening: bool,
    pub connected: bool,
    /// Bytes queued on this endpoint's receive queue (`tx_queue`/`rx_queue`
    /// in the Linux layout are both this value: the stack has one queue).
    pub queued: u32,
    /// Bound path name length and bytes.  An abstract name keeps its leading
    /// NUL here, which is how a reader tells it apart from a filesystem path.
    pub namelen: u8,
    pub name: [u8; NAME_MAX],
    pub pid: u32,
}

impl UnixSockInfo {
    pub const fn zeroed() -> Self {
        UnixSockInfo {
            slot: 0,
            sock_type: 0,
            listening: false,
            connected: false,
            queued: 0,
            namelen: 0,
            name: [0; NAME_MAX],
            pid: 0,
        }
    }
}

/// Copy live AF_UNIX endpoints into `out`, starting at `start`.
///
/// Paged by slot so `/proc/net/unix` can cover the whole 2048-slot table
/// without the caller holding a table-sized stack array.
pub fn unix_sock_snapshot_from(start: usize, out: &mut [UnixSockInfo]) -> (usize, usize) {
    let _g = SOCK_LOCK.lock();
    let mut count = 0usize;
    let mut i = start;
    while i < MAX_ENDPOINTS && count < out.len() {
        let slot = unsafe { ENDPOINTS.get(i) };
        i += 1;
        let Some(Some(e)) = slot else { continue };
        if !e.used {
            continue;
        }
        let queued = e.rq.iter().map(|s| s.data.len()).sum::<usize>() as u32;
        out[count] = UnixSockInfo {
            slot: (i - 1) as u16,
            sock_type: e.sock_type,
            listening: e.listening,
            connected: e.connected,
            queued,
            namelen: e.namelen,
            name: e.name,
            pid: e.pid,
        };
        count += 1;
    }
    if count == 0 {
        i = MAX_ENDPOINTS;
    }
    (count, i)
}

pub fn readable_count(id: u16) -> usize {
    let _g = SOCK_LOCK.lock();
    match unsafe { ENDPOINTS.get(id as usize) } {
        Some(Some(e)) if e.used => e.rq.iter().map(|s| s.data.len()).sum(),
        _ => 0,
    }
}
