//! Bounded native login/session objects (users/permissions M1a).
//!
//! A session records the authenticated identity a native process belongs to:
//! principal (packed handle plus audit identity), seat, state, leader pid and
//! monotonic creation/expiry.  M1a has no `login`/PAM path yet, so session
//! creation and joins are privileged operations (`euid == 0` or a
//! `SESSION_ADMIN` authority); there is no password check or trust-on-connect
//! path here.
//!
//! Session identifiers use the same generation-checked 32-bit handle scheme
//! as authorities: `(generation << 8) | (slot + 1)`.  Leaving a session drops
//! its last reference, invalidates the handle and advances the slot
//! generation, so a stale id/generation pair is rejected rather than joining
//! an unrelated new session.

use crate::cred::{make_handle32, split_handle32};
use crate::pit;

pub const SESSION_SLOTS: usize = 32;

pub const SESSION_ACTIVE: u32 = 1;
pub const SESSION_LOCKED: u32 = 2;

/// `NativeSessionV1.flags` bits currently accepted.  Anything else is
/// `EINVAL`; no flag has behaviour beyond being recorded in M1a.
pub const SESSION_FLAG_INTERACTIVE: u32 = 1 << 0;
pub const SESSION_FLAG_REMOTE: u32 = 1 << 1;
pub const SESSION_FLAGS_KNOWN: u32 = SESSION_FLAG_INTERACTIVE | SESSION_FLAG_REMOTE;

pub const NATIVE_SESSION_VERSION: u32 = 1;
pub const NATIVE_SESSION_SIZE: u32 = 128;

const ENOMEM: i32 = -2;

/// Fixed-size ABI view (128 bytes).  `id`/`generation` form the handle; no
/// field is a pointer.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct NativeSessionV1 {
    pub version: u32,
    pub size: u32,
    pub id: u32,
    pub generation: u32,
    pub principal_id: u32,
    pub principal_gen: u32,
    pub uid: u32,
    pub gid: u32,
    pub state: u32,
    pub seat: u32,
    pub flags: u32,
    pub leader_pid: u32,
    pub audit_id: u64,
    pub created_ns: u64,
    pub ttl_ns: u64,
    pub lock_epoch: u64,
    pub reserved: [u64; 6],
}

impl NativeSessionV1 {
    pub const fn zeroed() -> Self {
        NativeSessionV1 {
            version: 0,
            size: 0,
            id: 0,
            generation: 0,
            principal_id: 0,
            principal_gen: 0,
            uid: 0,
            gid: 0,
            state: 0,
            seat: 0,
            flags: 0,
            leader_pid: 0,
            audit_id: 0,
            created_ns: 0,
            ttl_ns: 0,
            lock_epoch: 0,
            reserved: [0; 6],
        }
    }
}

const _: () = assert!(core::mem::size_of::<NativeSessionV1>() == NATIVE_SESSION_SIZE as usize);

#[derive(Clone, Copy)]
pub struct Session {
    pub used: bool,
    pub generation: u32,
    /// Packed principal handle that owns the session.
    pub principal: u32,
    pub audit_id: u64,
    pub uid: u32,
    pub gid: u32,
    pub state: u32,
    pub seat: u32,
    pub flags: u32,
    pub leader_pid: u32,
    pub created_ns: u64,
    pub ttl_ns: u64,
    pub lock_epoch: u64,
    pub refs: u16,
}

impl Session {
    const fn new() -> Self {
        Session {
            used: false,
            generation: 0,
            principal: 0,
            audit_id: 0,
            uid: 0,
            gid: 0,
            state: SESSION_ACTIVE,
            seat: 0,
            flags: 0,
            leader_pid: 0,
            created_ns: 0,
            ttl_ns: 0,
            lock_epoch: 0,
            refs: 0,
        }
    }
}

static mut SESSIONS: [Session; SESSION_SLOTS] = [const { Session::new() }; SESSION_SLOTS];

fn now_ns() -> u64 {
    pit::uptime_ms().saturating_mul(1_000_000)
}

fn next_generation(g: u32) -> u32 {
    let n = g.wrapping_add(1) & 0x00ff_ffff;
    if n == 0 {
        1
    } else {
        n
    }
}

fn expired(s: &Session) -> bool {
    s.ttl_ns != 0 && now_ns() >= s.created_ns.saturating_add(s.ttl_ns)
}

fn lookup(handle: u32) -> Option<(usize, Session)> {
    let (slot, generation) = split_handle32(handle)?;
    if slot >= SESSION_SLOTS {
        return None;
    }
    unsafe {
        let s = SESSIONS[slot];
        if !s.used || s.generation != generation || expired(&s) {
            return None;
        }
        Some((slot, s))
    }
}

/// Create a session owned by the caller.  Returns the generation-checked
/// handle; the caller becomes its single reference holder.
pub fn create(
    principal: u32,
    audit_id: u64,
    uid: u32,
    gid: u32,
    seat: u32,
    flags: u32,
    leader_pid: u32,
    ttl_ns: u64,
) -> Option<u32> {
    let mut slot = None;
    unsafe {
        for i in 0..SESSION_SLOTS {
            if !SESSIONS[i].used {
                slot = Some(i);
                break;
            }
        }
        if slot.is_none() {
            // Expired sessions already fail `lookup`; reuse the slot with a
            // new generation instead of wedging the bounded table.
            for i in 0..SESSION_SLOTS {
                if SESSIONS[i].used && expired(&SESSIONS[i]) {
                    SESSIONS[i].used = false;
                    slot = Some(i);
                    break;
                }
            }
        }
    }
    let slot = slot?;
    unsafe {
        let s = &mut SESSIONS[slot];
        let generation = next_generation(s.generation);
        *s = Session {
            used: true,
            generation,
            principal,
            audit_id,
            uid,
            gid,
            state: SESSION_ACTIVE,
            seat,
            flags,
            leader_pid,
            created_ns: now_ns(),
            ttl_ns,
            lock_epoch: 0,
            refs: 1,
        };
        Some(make_handle32(slot, generation))
    }
}

/// Rebind a live session to the authenticated principal that `login` just
/// switched to.  A login session is created while the caller is still root
/// (the only identity that may create one) and then adopts the shadow user's
/// principal/audit identity.  Only the owning process's current session is
/// reidentified; the handle and generation do not change.
pub fn reidentify(
    handle: u32,
    principal: u32,
    audit_id: u64,
    uid: u32,
    gid: u32,
) -> bool {
    let Some((slot, _)) = lookup(handle) else {
        return false;
    };
    unsafe {
        let s = &mut SESSIONS[slot];
        s.principal = principal;
        s.audit_id = audit_id;
        s.uid = uid;
        s.gid = gid;
    }
    true
}

/// Add a reference to a live session.  Expired or stale handles fail.
pub fn add_ref(handle: u32) -> bool {
    let Some((slot, s)) = lookup(handle) else {
        return false;
    };
    unsafe {
        let s = &mut SESSIONS[slot];
        if s.used && s.refs < u16::MAX {
            s.refs += 1;
            true
        } else {
            false
        }
    }
}

/// Drop one reference.  The final reference invalidates the handle and bumps
/// the slot generation.
pub fn drop_ref(handle: u32) -> bool {
    let (slot, generation) = match split_handle32(handle) {
        Some(v) => v,
        None => return false,
    };
    if slot >= SESSION_SLOTS {
        return false;
    }
    unsafe {
        let s = &mut SESSIONS[slot];
        if !s.used || s.generation != generation {
            return false;
        }
        if s.refs > 1 {
            s.refs -= 1;
            true
        } else {
            s.used = false;
            s.generation = next_generation(s.generation);
            s.refs = 0;
            s.principal = 0;
            true
        }
    }
}

/// Copy a live session into the fixed-size ABI view.
pub fn fill(handle: u32, out: &mut NativeSessionV1) -> bool {
    let Some((_, s)) = lookup(handle) else {
        return false;
    };
    *out = NativeSessionV1 {
        version: NATIVE_SESSION_VERSION,
        size: NATIVE_SESSION_SIZE,
        id: handle & 0xff,
        generation: handle >> 8,
        principal_id: s.principal & 0xff,
        principal_gen: s.principal >> 8,
        uid: s.uid,
        gid: s.gid,
        state: s.state,
        seat: s.seat,
        flags: s.flags,
        leader_pid: s.leader_pid,
        audit_id: s.audit_id,
        created_ns: s.created_ns,
        ttl_ns: s.ttl_ns,
        lock_epoch: s.lock_epoch,
        reserved: [0; 6],
    };
    true
}

/// Number of live sessions (introspection for tests/future procfs).
pub fn active_count() -> usize {
    let mut n = 0;
    unsafe {
        for s in SESSIONS.iter() {
            if s.used && !expired(s) {
                n += 1;
            }
        }
    }
    n
}
