//! First-class, attenuable authority handles (users/permissions M1a).
//!
//! An authority is a bounded kernel slot identified by a 32-bit
//! `(generation << 8) | (slot + 1)` handle.  The ABI never exposes a kernel
//! pointer.  A handle carries a rights bitset, an optional scope, an absolute
//! monotonic expiry and the authority's parent handle.  A derived authority
//! may only attenuate: its rights must be a subset of the parent's, its scope
//! must be the parent scope (or any scope when the parent is unscoped), and
//! its expiry may not outlive the parent.
//!
//! Revocation is process-wide in M1a.  `SYS_CRED REVOKE` bumps the owning
//! process-credential revocation epoch and invalidates every authority owned
//! by that process, so a stale handle fails validation instead of being
//! recycled silently.  Exit-time revocation is not wired yet (the scheduler
//! exit hook is owned by another stream); a dead process's slots are reclaimed
//! lazily when a new native process attaches.
//!
//! The rights bits are deliberately defined beyond the operations implemented
//! here.  M1a consumes `SETUID`, `SESSION_ADMIN`, `AUDIT_READ` and
//! `AUDIT_WRITE`; `VFS_*`, `BYPASS_DAC`, `CHOWN`, `MOUNT` and the remaining
//! bits are reserved for the VFS/exec enforcement milestone and are **not**
//! enforced by the current VFS or Linux ABI paths.  Scope values are stored,
//! reported and checked for attenuation, but the four consumed syscalls do not
//! yet narrow their operation to the scope object; that arrives with the VFS
//! `AuthView` work.

use crate::cred::{make_handle32, split_handle32};
use crate::pit;

/// Maximum live authority handles.  Small on purpose; a process that needs
/// more can aggregate rights in one handle.
pub const AUTHORITY_SLOTS: usize = 32;

pub const SCOPE_ANY: u32 = 0;
pub const SCOPE_INODE: u32 = 1;
pub const SCOPE_PATH: u32 = 2;
pub const SCOPE_NAMESPACE: u32 = 3;
pub const SCOPE_SESSION: u32 = 4;
pub const SCOPE_PROCESS: u32 = 5;
pub const SCOPE_MAX: u32 = SCOPE_PROCESS;

pub const RIGHT_VFS_READ: u32 = 1 << 0;
pub const RIGHT_VFS_WRITE: u32 = 1 << 1;
pub const RIGHT_VFS_EXEC: u32 = 1 << 2;
pub const RIGHT_BYPASS_DAC: u32 = 1 << 3;
pub const RIGHT_CHOWN: u32 = 1 << 4;
pub const RIGHT_SETUID: u32 = 1 << 5;
pub const RIGHT_SETGID: u32 = 1 << 6;
pub const RIGHT_MOUNT: u32 = 1 << 7;
pub const RIGHT_NET_BIND: u32 = 1 << 8;
pub const RIGHT_AUDIT_READ: u32 = 1 << 9;
pub const RIGHT_AUDIT_WRITE: u32 = 1 << 10;
pub const RIGHT_SESSION_ADMIN: u32 = 1 << 11;
pub const RIGHT_PROCESS_SPAWN: u32 = 1 << 12;
pub const RIGHT_PROC_SIGNAL: u32 = 1 << 13;
pub const RIGHT_SYS_ADMIN: u32 = 1 << 14;
pub const RIGHTS_KNOWN_LO: u32 = RIGHT_VFS_READ
    | RIGHT_VFS_WRITE
    | RIGHT_VFS_EXEC
    | RIGHT_BYPASS_DAC
    | RIGHT_CHOWN
    | RIGHT_SETUID
    | RIGHT_SETGID
    | RIGHT_MOUNT
    | RIGHT_NET_BIND
    | RIGHT_AUDIT_READ
    | RIGHT_AUDIT_WRITE
    | RIGHT_SESSION_ADMIN
    | RIGHT_PROCESS_SPAWN
    | RIGHT_PROC_SIGNAL
    | RIGHT_SYS_ADMIN;
pub const RIGHTS_ALL: u32 = 0xffff_ffff;

pub const NATIVE_AUTHORITY_VERSION: u32 = 1;
pub const NATIVE_AUTHORITY_SIZE: u32 = 64;

const EACCES: i32 = -13;
const ENOMEM: i32 = -2;
const EINVAL: i32 = -1;

/// Fixed-size ABI view (64 bytes).  `handle` reuses the plan's first reserved
/// word; the second stays reserved and must be zero.  `issuer` is the low 32
/// bits of the issuing principal's 64-bit `audit_id`; no field is a pointer.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct NativeAuthorityV1 {
    pub version: u32,
    pub size: u32,
    pub rights_lo: u32,
    pub rights_hi: u32,
    pub scope_kind: u32,
    pub scope_id: u32,
    pub issuer: u32,
    pub flags: u32,
    pub expiry_ns: u64,
    pub epoch: u64,
    pub parent: u64,
    pub handle: u32,
    pub reserved: u32,
}

impl NativeAuthorityV1 {
    pub const fn zeroed() -> Self {
        NativeAuthorityV1 {
            version: 0,
            size: 0,
            rights_lo: 0,
            rights_hi: 0,
            scope_kind: 0,
            scope_id: 0,
            issuer: 0,
            flags: 0,
            expiry_ns: 0,
            epoch: 0,
            parent: 0,
            handle: 0,
            reserved: 0,
        }
    }
}

const _: () = assert!(core::mem::size_of::<NativeAuthorityV1>() == NATIVE_AUTHORITY_SIZE as usize);

#[derive(Clone, Copy)]
pub struct Authority {
    pub used: bool,
    pub generation: u32,
    /// Packed 64-bit process-credential handle that owns this authority.
    pub owner: u64,
    /// Full 64-bit audit identity of the issuing principal.
    pub issuer_audit: u64,
    pub rights_lo: u32,
    pub rights_hi: u32,
    pub scope_kind: u32,
    pub scope_id: u32,
    pub expiry_ns: u64,
    /// Owning process's revocation epoch at creation.
    pub epoch: u32,
    pub parent: u32,
    pub flags: u32,
}

impl Authority {
    const fn new() -> Self {
        Authority {
            used: false,
            generation: 0,
            owner: 0,
            issuer_audit: 0,
            rights_lo: 0,
            rights_hi: 0,
            scope_kind: SCOPE_ANY,
            scope_id: 0,
            expiry_ns: 0,
            epoch: 0,
            parent: 0,
            flags: 0,
        }
    }
}

static mut AUTHORITIES: [Authority; AUTHORITY_SLOTS] = [const { Authority::new() }; AUTHORITY_SLOTS];

pub fn now_ns() -> u64 {
    pit::uptime_ms().saturating_mul(1_000_000)
}

fn expired(a: &Authority) -> bool {
    a.expiry_ns != 0 && now_ns() >= a.expiry_ns
}

fn next_generation(g: u32) -> u32 {
    let n = g.wrapping_add(1) & 0x00ff_ffff;
    if n == 0 {
        1
    } else {
        n
    }
}

fn find_free() -> Option<usize> {
    unsafe {
        for i in 0..AUTHORITY_SLOTS {
            if !AUTHORITIES[i].used {
                return Some(i);
            }
        }
        // An expired handle already fails `validate`/`fill`; its slot can be
        // reused with a new generation instead of wedging the bounded table.
        for i in 0..AUTHORITY_SLOTS {
            if AUTHORITIES[i].used && expired(&AUTHORITIES[i]) {
                AUTHORITIES[i].used = false;
                return Some(i);
            }
        }
    }
    None
}

/// Create an authority slot.  The caller has already validated attenuation.
pub fn create(
    owner: u64,
    issuer_audit: u64,
    rights_lo: u32,
    rights_hi: u32,
    scope_kind: u32,
    scope_id: u32,
    expiry_ns: u64,
    parent: u32,
    epoch: u32,
) -> Option<u32> {
    let slot = find_free()?;
    unsafe {
        let a = &mut AUTHORITIES[slot];
        let generation = next_generation(a.generation);
        *a = Authority {
            used: true,
            generation,
            owner,
            issuer_audit,
            rights_lo,
            rights_hi,
            scope_kind,
            scope_id,
            expiry_ns,
            epoch,
            parent,
            flags: 0,
        };
        Some(make_handle32(slot, generation))
    }
}

/// Full, never-expiring authority used for a root process at first attach.
pub fn create_full(owner: u64, issuer_audit: u64, epoch: u32) -> Option<u32> {
    create(
        owner,
        issuer_audit,
        RIGHTS_ALL,
        RIGHTS_ALL,
        SCOPE_ANY,
        0,
        0,
        0,
        epoch,
    )
}

fn lookup(handle: u32) -> Option<(usize, Authority)> {
    let (slot, generation) = split_handle32(handle)?;
    if slot >= AUTHORITY_SLOTS {
        return None;
    }
    unsafe {
        let a = AUTHORITIES[slot];
        if !a.used || a.generation != generation {
            return None;
        }
        Some((slot, a))
    }
}

/// Validate a handle for `owner` at process revocation `epoch`, optionally
/// requiring rights.  Expired or revoked handles fail with `EACCES`.
pub fn validate(
    handle: u32,
    owner: u64,
    epoch: u32,
    need_lo: u32,
    need_hi: u32,
) -> Result<Authority, i32> {
    let (_, a) = lookup(handle).ok_or(EACCES)?;
    if a.owner != owner || a.epoch != epoch || expired(&a) {
        return Err(EACCES);
    }
    if need_lo & !a.rights_lo != 0 || need_hi & !a.rights_hi != 0 {
        return Err(EACCES);
    }
    Ok(a)
}

/// True when `handle` is a live handle owned by `owner`, regardless of epoch
/// or expiry.  Used by REVOKE so a process can always self-revoke a handle it
/// once held.
pub fn owned(handle: u32, owner: u64) -> bool {
    match lookup(handle) {
        Some((_, a)) => a.owner == owner,
        None => false,
    }
}

/// Derive a child handle with the attenuation rules.
pub fn derive(
    owner: u64,
    epoch: u32,
    issuer_audit: u64,
    parent: u32,
    req: &NativeAuthorityV1,
) -> Result<u32, i32> {
    if req.flags != 0
        || req.scope_kind > SCOPE_MAX
        || req.reserved != 0
        || req.rights_hi != 0
        || req.rights_lo & !RIGHTS_KNOWN_LO != 0
    {
        return Err(EINVAL);
    }
    let p = validate(parent, owner, epoch, 0, 0)?;
    if req.rights_lo & !p.rights_lo != 0 || req.rights_hi & !p.rights_hi != 0 {
        return Err(EACCES);
    }
    if p.scope_kind != SCOPE_ANY && (req.scope_kind != p.scope_kind || req.scope_id != p.scope_id)
    {
        return Err(EACCES);
    }
    if req.expiry_ns != 0 && req.expiry_ns <= now_ns() {
        return Err(EINVAL);
    }
    if p.expiry_ns != 0 && (req.expiry_ns == 0 || req.expiry_ns > p.expiry_ns) {
        return Err(EACCES);
    }
    create(
        owner,
        issuer_audit,
        req.rights_lo,
        req.rights_hi,
        req.scope_kind,
        req.scope_id,
        req.expiry_ns,
        parent,
        epoch,
    )
    .ok_or(ENOMEM)
}

/// Validate the shape of an unscoped bootstrap request from a root process.
pub fn bootstrap(
    owner: u64,
    epoch: u32,
    issuer_audit: u64,
    req: &NativeAuthorityV1,
) -> Result<u32, i32> {
    if req.flags != 0
        || req.scope_kind > SCOPE_MAX
        || req.reserved != 0
        || req.rights_hi != 0
        || req.rights_lo & !RIGHTS_KNOWN_LO != 0
    {
        return Err(EINVAL);
    }
    if req.expiry_ns != 0 && req.expiry_ns <= now_ns() {
        return Err(EINVAL);
    }
    create(
        owner,
        issuer_audit,
        req.rights_lo,
        req.rights_hi,
        req.scope_kind,
        req.scope_id,
        req.expiry_ns,
        0,
        epoch,
    )
    .ok_or(ENOMEM)
}

/// Copy one live handle into an ABI view.
pub fn fill(handle: u32, owner: u64, epoch: u32, out: &mut NativeAuthorityV1) -> bool {
    let Some((_, a)) = lookup(handle) else {
        return false;
    };
    if a.owner != owner || a.epoch != epoch || expired(&a) {
        return false;
    }
    *out = NativeAuthorityV1 {
        version: NATIVE_AUTHORITY_VERSION,
        size: NATIVE_AUTHORITY_SIZE,
        rights_lo: a.rights_lo,
        rights_hi: a.rights_hi,
        scope_kind: a.scope_kind,
        scope_id: a.scope_id,
        issuer: a.issuer_audit as u32,
        flags: a.flags,
        expiry_ns: a.expiry_ns,
        epoch: a.epoch as u64,
        parent: a.parent as u64,
        handle,
        reserved: 0,
    };
    true
}

/// Number of live, unexpired authorities owned by `owner`.
pub fn active_count(owner: u64, epoch: u32) -> usize {
    let mut n = 0;
    unsafe {
        for i in 0..AUTHORITY_SLOTS {
            let a = &AUTHORITIES[i];
            if a.used && a.owner == owner && a.epoch == epoch && !expired(a) {
                n += 1;
            }
        }
    }
    n
}

/// Fill up to `out.len()` live handles in slot order; returns the count.
pub fn fill_active(
    owner: u64,
    epoch: u32,
    out: &mut [NativeAuthorityV1],
    cap: usize,
) -> usize {
    let limit = cap.min(out.len()).min(AUTHORITY_SLOTS);
    let mut n = 0usize;
    unsafe {
        for i in 0..AUTHORITY_SLOTS {
            if n >= limit {
                break;
            }
            let a = AUTHORITIES[i];
            if !a.used || a.owner != owner || a.epoch != epoch || expired(&a) {
                continue;
            }
            let handle = make_handle32(i, a.generation);
            if fill(handle, owner, epoch, &mut out[n]) {
                n += 1;
            }
        }
    }
    n
}

/// Fill up to four handles into `NativeCredV1.authority`; returns the count.
pub fn handles(owner: u64, epoch: u32, out: &mut [u32; 4]) -> usize {
    let mut n = 0usize;
    unsafe {
        for i in 0..AUTHORITY_SLOTS {
            if n >= out.len() {
                break;
            }
            let a = &AUTHORITIES[i];
            if !a.used || a.owner != owner || a.epoch != epoch || expired(a) {
                continue;
            }
            out[n] = make_handle32(i, a.generation);
            n += 1;
        }
    }
    n
}

/// Fork/spawn inheritance: copy every live authority owned by `src_owner`
/// into `dst_owner` with the destination's fresh revocation epoch.  Rights,
/// scope and expiry are preserved (a child inherits, it does not widen); the
/// `parent` link is reset because the source handle belongs to another
/// process.  Returns the number cloned.
pub fn clone_owned(
    dst_owner: u64,
    dst_epoch: u32,
    src_owner: u64,
    src_epoch: u32,
) -> u32 {
    let mut n = 0u32;
    for i in 0..AUTHORITY_SLOTS {
        unsafe {
            let a = AUTHORITIES[i];
            if !a.used
                || a.owner != src_owner
                || a.epoch != src_epoch
                || expired(&a)
            {
                continue;
            }
            if create(
                dst_owner,
                a.issuer_audit,
                a.rights_lo,
                a.rights_hi,
                a.scope_kind,
                a.scope_id,
                a.expiry_ns,
                0,
                dst_epoch,
            )
            .is_some()
            {
                n += 1;
            }
        }
    }
    n
}

/// Revoke every authority owned by `owner`; returns the number invalidated.
/// The caller bumps the process revocation epoch so any handle not physically
/// reset here still fails validation.
pub fn revoke_all(owner: u64) -> u32 {
    let mut n = 0u32;
    unsafe {
        for i in 0..AUTHORITY_SLOTS {
            let a = &mut AUTHORITIES[i];
            if a.used && a.owner == owner {
                a.used = false;
                a.generation = next_generation(a.generation);
                a.owner = 0;
                n += 1;
            }
        }
    }
    n
}

/// Drop every authority owned by a reaped/reclaimed process credential.
pub fn release_owner(owner: u64) -> u32 {
    revoke_all(owner)
}
