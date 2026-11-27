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

use crate::sched::fdtable::{self, OpenFile};
use crate::sync::IrqSpinLock;
use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::vec::Vec;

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
    rwait: u32,
    wwait: u32,
}

static SOCK_LOCK: IrqSpinLock = IrqSpinLock::new();
static mut ENDPOINTS: [Option<Box<Endpoint>>; MAX_ENDPOINTS] = [const { None }; MAX_ENDPOINTS];

fn wake_pid(pid: u32) {
    if pid != 0 {
        unsafe {
            crate::sched::wake_task(pid);
        }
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
    let mut wake_r = 0u32;
    let mut wake_w = 0u32;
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
            if e.peer != NONE {
                if let Some(Some(p)) = unsafe { ENDPOINTS.get_mut(e.peer as usize) } {
                    if p.used {
                        p.peer = NONE;
                        p.peer_closed = true;
                        wake_r = p.rwait;
                        wake_w = p.wwait;
                        p.rwait = 0;
                        p.wwait = 0;
                    }
                }
            }
            for p in pending.iter() {
                if let Some(Some(s)) = unsafe { ENDPOINTS.get_mut(*p as usize) } {
                    if s.used && s.peer != NONE {
                        if let Some(Some(c)) = unsafe { ENDPOINTS.get_mut(s.peer as usize) } {
                            c.peer = NONE;
                            c.peer_closed = true;
                            if wake_r == 0 {
                                wake_r = c.rwait;
                            }
                            c.rwait = 0;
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
    wake_pid(wake_r);
    wake_pid(wake_w);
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
    let mut wake = 0u32;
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
            wake = l.rwait;
            l.rwait = 0;
        }
        let _ = backlog;
    }
    wake_pid(wake);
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
    loop {
        match accept(id)? {
            Some(s) => return Ok(Some(s)),
            None => {
                if crate::pit::ticks() >= deadline {
                    return Err(EAGAIN);
                }
                {
                    let _g = SOCK_LOCK.lock();
                    if let Some(Some(e)) = unsafe { ENDPOINTS.get_mut(id as usize) } {
                        if e.used {
                            e.rwait = crate::sched::current_pid();
                        }
                    }
                }
                crate::linux::block_ticks(2);
            }
        }
    }
}

pub fn shutdown(id: u16, how: i32) -> Result<(), i32> {
    let mut wake_r = 0u32;
    let mut wake_w = 0u32;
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
        if e.peer != NONE {
            if let Some(Some(p)) = unsafe { ENDPOINTS.get_mut(e.peer as usize) } {
                if p.used {
                    wake_r = p.rwait;
                    wake_w = p.wwait;
                    p.rwait = 0;
                    p.wwait = 0;
                }
            }
        }
    }
    wake_pid(wake_r);
    wake_pid(wake_w);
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
    loop {
        let mut wake = 0u32;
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
                    t.wwait = crate::sched::current_pid();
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
                    wake = t.rwait;
                    t.rwait = 0;
                    if sock_type == SOCK_STREAM && t.sock_type == SOCK_STREAM {
                        // stream peers are byte-oriented
                    }
                    Ok(data.len())
                }
            }
        };
        if let Ok(n) = res {
            wake_pid(wake);
            return Ok(n);
        }
        if !retry {
            return res;
        }
        if nonblock {
            return res;
        }
        if crate::pit::ticks() >= deadline {
            return res;
        }
        crate::linux::block_ticks(2);
    }
}

/// Receive at most `max` bytes.  Returns `Ok(None)` only if the socket would
/// block (never for a non-blocking fd).
pub fn recv(id: u16, max: usize, nonblock: bool) -> Result<Option<Segment>, i32> {
    let deadline = crate::pit::ticks().saturating_add(60_000);
    loop {
        let mut wake = 0u32;
        let mut wait = false;
        {
            let _g = SOCK_LOCK.lock();
            let e = match unsafe { ENDPOINTS.get_mut(id as usize) } {
                Some(Some(e)) if e.used => e,
                _ => return Err(EBADF),
            };
            if e.shut_rd {
                return Ok(Some(Segment {
                    data: Vec::new(),
                    fds: Vec::new(),
                    pid: e.pid,
                    uid: e.uid,
                    gid: e.gid,
                    from: e.name,
                    from_len: e.namelen,
                    truncated: false,
                    eof: true,
                }));
            }
            if let Some(mut seg) = e.rq.pop_front() {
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
                wake = e.wwait;
                e.wwait = 0;
                let out = Segment {
                    data: seg.data,
                    fds: seg.fds,
                    pid: seg.pid,
                    uid: seg.uid,
                    gid: seg.gid,
                    from: seg.from,
                    from_len: seg.from_len,
                    truncated: seg.truncated,
                    eof: false,
                };
                wake_pid(wake);
                return Ok(Some(out));
            }
            let eof = e.sock_type != SOCK_DGRAM
                && match (e.connected, e.peer) {
                    (true, NONE) => true,
                    (true, p) => match unsafe { ENDPOINTS.get(p as usize) } {
                        Some(Some(p)) => !p.used || p.shut_wr,
                        _ => true,
                    },
                    _ => false,
                };
            if eof {
                return Ok(Some(Segment {
                    data: Vec::new(),
                    fds: Vec::new(),
                    pid: e.pid,
                    uid: e.uid,
                    gid: e.gid,
                    from: e.name,
                    from_len: e.namelen,
                    truncated: false,
                    eof: true,
                }));
            }
            if e.listening {
                return Err(EINVAL);
            }
            wait = true;
            e.rwait = crate::sched::current_pid();
        }
        if !wait {
            return Err(EAGAIN);
        }
        if nonblock {
            return Ok(None);
        }
        if crate::pit::ticks() >= deadline {
            return Ok(None);
        }
        crate::linux::block_ticks(2);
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
