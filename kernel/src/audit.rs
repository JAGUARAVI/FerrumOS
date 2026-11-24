//! Bounded kernel audit ring for native credential/authority events.
//!
//! M1a keeps a fixed 64-entry in-memory ring of structured 64-byte events.
//! The kernel stamps actor identity (`pid`, `audit_id`, current euid) and a
//! monotonic sequence number so userland cannot forge who performed an
//! action.  Userland may append only kinds >= [`KIND_USER_BASE`]; kernel
//! kinds below that range are reserved for events the kernel emits itself.
//!
//! There is no hash chain, persistent log, netlink socket or tamper-proof
//! claim in M1a.  The ring is for integration evidence and future
//! `/var/log` projection; a root process can still read and (once a file
//! backend exists) rewrite logs.

use crate::pit;

/// Fixed ring capacity.  Old events are overwritten by new ones.
pub const AUDIT_EVENTS: usize = 64;

pub const KIND_CRED_ATTACH: u32 = 1;
pub const KIND_CRED_SET: u32 = 2;
pub const KIND_CRED_DERIVE: u32 = 3;
pub const KIND_CRED_REVOKE: u32 = 4;
pub const KIND_SESSION_CREATE: u32 = 5;
pub const KIND_SESSION_JOIN: u32 = 6;
pub const KIND_SESSION_LEAVE: u32 = 7;
/// Userland event kinds start here.
pub const KIND_USER_BASE: u32 = 0x1000;

pub const NATIVE_AUDIT_VERSION: u32 = 1;
pub const NATIVE_AUDIT_SIZE: u32 = 64;

/// Fixed-size ABI view (64 bytes).  Nothing here is a kernel pointer.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct NativeAuditEventV1 {
    pub version: u32,
    pub size: u32,
    pub kind: u32,
    pub flags: u32,
    pub seq: u64,
    pub timestamp_ns: u64,
    pub audit_id: u64,
    pub pid: u32,
    pub uid: u32,
    pub arg0: u32,
    pub arg1: u32,
    pub arg2: u32,
    pub arg3: u32,
}

impl NativeAuditEventV1 {
    pub const fn zeroed() -> Self {
        NativeAuditEventV1 {
            version: 0,
            size: 0,
            kind: 0,
            flags: 0,
            seq: 0,
            timestamp_ns: 0,
            audit_id: 0,
            pid: 0,
            uid: 0,
            arg0: 0,
            arg1: 0,
            arg2: 0,
            arg3: 0,
        }
    }
}

const _: () = assert!(core::mem::size_of::<NativeAuditEventV1>() == NATIVE_AUDIT_SIZE as usize);

static mut EVENTS: [NativeAuditEventV1; AUDIT_EVENTS] =
    [const { NativeAuditEventV1::zeroed() }; AUDIT_EVENTS];
/// Index of the next write.
static mut HEAD: usize = 0;
/// Number of valid entries (<= AUDIT_EVENTS).
static mut COUNT: usize = 0;
static mut NEXT_SEQ: u64 = 1;

fn now_ns() -> u64 {
    pit::uptime_ms().saturating_mul(1_000_000)
}

fn store(event: NativeAuditEventV1) -> u64 {
    unsafe {
        let seq = NEXT_SEQ;
        NEXT_SEQ = NEXT_SEQ.wrapping_add(1).max(1);
        let mut e = event;
        e.version = NATIVE_AUDIT_VERSION;
        e.size = NATIVE_AUDIT_SIZE;
        e.seq = seq;
        EVENTS[HEAD] = e;
        HEAD = (HEAD + 1) % AUDIT_EVENTS;
        if COUNT < AUDIT_EVENTS {
            COUNT += 1;
        }
        seq
    }
}

/// Kernel-authored event.  `args` are event-kind specific.
pub fn append(
    pid: u32,
    uid: u32,
    audit_id: u64,
    kind: u32,
    flags: u32,
    args: [u32; 4],
) -> u64 {
    store(NativeAuditEventV1 {
        version: NATIVE_AUDIT_VERSION,
        size: NATIVE_AUDIT_SIZE,
        kind,
        flags,
        seq: 0,
        timestamp_ns: now_ns(),
        audit_id,
        pid,
        uid,
        arg0: args[0],
        arg1: args[1],
        arg2: args[2],
        arg3: args[3],
    })
}

/// Userland append.  Actor fields and the sequence number are stamped by the
/// kernel; only `kind`, `flags` and the four argument words come from the
/// caller.  The request struct is updated in place so a caller can report the
/// assigned sequence without a second read.
pub fn append_user(pid: u32, uid: u32, audit_id: u64, req: &mut NativeAuditEventV1) -> u64 {
    req.version = NATIVE_AUDIT_VERSION;
    req.size = NATIVE_AUDIT_SIZE;
    req.audit_id = audit_id;
    req.pid = pid;
    req.uid = uid;
    req.timestamp_ns = now_ns();
    let seq = store(*req);
    req.seq = seq;
    seq
}

/// Copy events with `seq >= start_seq` oldest-first.  `start_seq == 0` means
/// every buffered event.  Returns the number written (bounded by `out.len()`).
pub fn read(start_seq: u64, out: &mut [NativeAuditEventV1]) -> usize {
    if out.is_empty() {
        return 0;
    }
    unsafe {
        let n = COUNT;
        let first = if n < AUDIT_EVENTS { 0 } else { HEAD };
        let mut written = 0usize;
        for i in 0..n {
            if written >= out.len() {
                break;
            }
            let e = EVENTS[(first + i) % AUDIT_EVENTS];
            if e.seq >= start_seq {
                out[written] = e;
                written += 1;
            }
        }
        written
    }
}

/// Newest sequence number, 0 before the first event.
pub fn last_seq() -> u64 {
    unsafe { NEXT_SEQ.saturating_sub(1) }
}
