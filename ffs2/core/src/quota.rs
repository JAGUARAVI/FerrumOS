//! Quota-tree values and pure usage accounting.
//!
//! Key: `(type u8, id u64)` (tree 10). Value: a 64-byte [`QuotaRecord`].
//! This module is a policy/accounting layer only: it does not allocate blocks
//! and does not write the quota tree. A transaction implementation implements
//! [`QuotaStore`] on top of its COW quota tree and calls [`charge`]/[`release`]
//! from the allocation/free hooks. The in-memory [`QuotaTable`] is the tested
//! reference store and is suitable for host tools and small mounts.
//!
//! Limits use 0 for "unlimited". Grace is a single absolute nanosecond
//! deadline per record, shared by the byte and inode soft limits. A charge that
//! first crosses a soft limit starts the grace period; a charge after the
//! deadline fails. Hard limits are never exceeded by this API.

use crate::error::{Error, Result};
use crate::inode::Inode;
use crate::le::{get_i64, get_u32, get_u64, put_i64, put_u32, put_u64};

pub const QUOTA_RECORD_SIZE: usize = 64;
pub const QUOTA_VERSION: u32 = 1;
pub const QUOTA_FLAG_KNOWN: u32 = 0;

pub const QUOTA_TYPE_USER: u8 = 0;
pub const QUOTA_TYPE_GROUP: u8 = 1;
pub const QUOTA_TYPE_PROJECT: u8 = 2;

/// Seven days, the Linux default grace period. Callers may choose another.
pub const DEFAULT_GRACE_NS: i64 = 7 * 24 * 60 * 60 * 1_000_000_000;

/// Layout:
/// `version u32, flags u32, used_bytes u64, soft_bytes u64, hard_bytes u64,
/// used_inodes u64, soft_inodes u64, hard_inodes u64, grace_expiry_ns i64`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QuotaRecord {
    pub used_bytes: u64,
    pub soft_bytes: u64,
    pub hard_bytes: u64,
    pub used_inodes: u64,
    pub soft_inodes: u64,
    pub hard_inodes: u64,
    /// Absolute deadline for the current soft-limit grace, or 0 when not over
    /// a soft limit.
    pub grace_expiry_ns: i64,
}

impl QuotaRecord {
    pub const fn new() -> Self {
        Self {
            used_bytes: 0,
            soft_bytes: 0,
            hard_bytes: 0,
            used_inodes: 0,
            soft_inodes: 0,
            hard_inodes: 0,
            grace_expiry_ns: 0,
        }
    }

    pub fn encode(&self, out: &mut [u8; QUOTA_RECORD_SIZE]) -> Result<()> {
        self.validate_for_encode()?;
        for b in out.iter_mut() {
            *b = 0;
        }
        put_u32(out, 0, QUOTA_VERSION);
        put_u32(out, 4, 0);
        put_u64(out, 8, self.used_bytes);
        put_u64(out, 16, self.soft_bytes);
        put_u64(out, 24, self.hard_bytes);
        put_u64(out, 32, self.used_inodes);
        put_u64(out, 40, self.soft_inodes);
        put_u64(out, 48, self.hard_inodes);
        put_i64(out, 56, self.grace_expiry_ns);
        Ok(())
    }

    pub fn decode(buf: &[u8; QUOTA_RECORD_SIZE]) -> Result<QuotaRecord> {
        if get_u32(buf, 0) != QUOTA_VERSION {
            return Err(Error::Unsupported("quota record version"));
        }
        let flags = get_u32(buf, 4);
        if flags & !QUOTA_FLAG_KNOWN != 0 {
            return Err(Error::Corrupt("quota record has unknown flag bits"));
        }
        let record = QuotaRecord {
            used_bytes: get_u64(buf, 8),
            soft_bytes: get_u64(buf, 16),
            hard_bytes: get_u64(buf, 24),
            used_inodes: get_u64(buf, 32),
            soft_inodes: get_u64(buf, 40),
            hard_inodes: get_u64(buf, 48),
            grace_expiry_ns: get_i64(buf, 56),
        };
        record.validate()?;
        Ok(record)
    }

    pub fn validate(&self) -> Result<()> {
        if self.grace_expiry_ns < 0 {
            return Err(Error::Corrupt("quota grace deadline is negative"));
        }
        if self.soft_bytes != 0 && self.hard_bytes != 0 && self.soft_bytes > self.hard_bytes {
            return Err(Error::Corrupt("quota soft byte limit exceeds hard limit"));
        }
        if self.soft_inodes != 0
            && self.hard_inodes != 0
            && self.soft_inodes > self.hard_inodes
        {
            return Err(Error::Corrupt("quota soft inode limit exceeds hard limit"));
        }
        Ok(())
    }

    fn validate_for_encode(&self) -> Result<()> {
        self.validate().map_err(|_| Error::InvalidArgument("invalid quota limits"))
    }

    pub fn over_soft(&self) -> bool {
        (self.soft_bytes != 0 && self.used_bytes > self.soft_bytes)
            || (self.soft_inodes != 0 && self.used_inodes > self.soft_inodes)
    }

    pub fn over_hard(&self) -> bool {
        (self.hard_bytes != 0 && self.used_bytes > self.hard_bytes)
            || (self.hard_inodes != 0 && self.used_inodes > self.hard_inodes)
    }

    pub fn unlimited(&self) -> bool {
        self.soft_bytes == 0
            && self.hard_bytes == 0
            && self.soft_inodes == 0
            && self.hard_inodes == 0
    }
}

impl Default for QuotaRecord {
    fn default() -> Self {
        Self::new()
    }
}

/// Quota class. The numeric value is the on-disk key byte.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum QuotaType {
    User = QUOTA_TYPE_USER as isize,
    Group = QUOTA_TYPE_GROUP as isize,
    Project = QUOTA_TYPE_PROJECT as isize,
}

impl QuotaType {
    pub const fn as_u8(self) -> u8 {
        match self {
            QuotaType::User => QUOTA_TYPE_USER,
            QuotaType::Group => QUOTA_TYPE_GROUP,
            QuotaType::Project => QUOTA_TYPE_PROJECT,
        }
    }

    pub const fn from_u8(v: u8) -> Option<QuotaType> {
        match v {
            QUOTA_TYPE_USER => Some(QuotaType::User),
            QUOTA_TYPE_GROUP => Some(QuotaType::Group),
            QUOTA_TYPE_PROJECT => Some(QuotaType::Project),
            _ => None,
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            QuotaType::User => "user",
            QuotaType::Group => "group",
            QuotaType::Project => "project",
        }
    }
}

/// The `(type, id)` key of a quota item.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct QuotaSubject {
    pub quota_type: QuotaType,
    pub id: u64,
}

impl QuotaSubject {
    pub const fn new(quota_type: QuotaType, id: u64) -> Self {
        Self { quota_type, id }
    }

    pub const fn user(uid: u32) -> Self {
        Self::new(QuotaType::User, uid as u64)
    }

    pub const fn group(gid: u32) -> Self {
        Self::new(QuotaType::Group, gid as u64)
    }

    pub const fn project(project_id: u32) -> Self {
        Self::new(QuotaType::Project, project_id as u64)
    }

    /// Subject selected by a mount's quota kind for a given inode.
    pub const fn of_inode(inode: &Inode, quota_type: QuotaType) -> Self {
        match quota_type {
            QuotaType::User => Self::user(inode.uid),
            QuotaType::Group => Self::group(inode.gid),
            QuotaType::Project => Self::project(inode.project_id),
        }
    }

    pub fn key(&self, out: &mut [u8]) -> Result<usize> {
        crate::key::make_quota_key(self.quota_type.as_u8(), self.id, out)
    }
}

/// A charge request. `bytes` is allocated data bytes (not 4 KiB blocks);
/// `inodes` is normally 0 or 1.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct QuotaDelta {
    pub bytes: u64,
    pub inodes: u64,
}

impl QuotaDelta {
    pub const fn bytes(bytes: u64) -> Self {
        Self { bytes, inodes: 0 }
    }

    pub const fn inode() -> Self {
        Self {
            bytes: 0,
            inodes: 1,
        }
    }
}

/// Result of an allowed charge.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QuotaCharge {
    pub over_soft: bool,
    pub grace_started: bool,
    pub grace_expiry_ns: i64,
}

/// Storage backing quota accounting. The COW write layer implements this on
/// its quota tree; [`QuotaTable`] is the in-memory reference implementation.
pub trait QuotaStore {
    fn get(&self, subject: QuotaSubject) -> Option<QuotaRecord>;

    /// Insert or replace the record. Must not partially update on error.
    fn put(&mut self, subject: QuotaSubject, record: &QuotaRecord) -> Result<()>;
}

/// Apply a charge. On `Ok`, usage is committed; on `Err`, the store is
/// unchanged. Hard limits are checked before any mutation. When a soft limit
/// is crossed for the first time, `grace_ns` sets an absolute deadline. A
/// charge after that deadline fails. `grace_ns == 0` means no grace is
/// permitted.
pub fn charge<S: QuotaStore>(
    store: &mut S,
    subject: QuotaSubject,
    delta: QuotaDelta,
    now_ns: i64,
    grace_ns: i64,
) -> Result<QuotaCharge> {
    if grace_ns < 0 {
        return Err(Error::InvalidArgument("negative quota grace period"));
    }
    let mut record = store.get(subject).unwrap_or_default();
    record.validate()?;

    let new_bytes = record
        .used_bytes
        .checked_add(delta.bytes)
        .ok_or(Error::InvalidArgument("quota byte usage overflows"))?;
    let new_inodes = record
        .used_inodes
        .checked_add(delta.inodes)
        .ok_or(Error::InvalidArgument("quota inode usage overflows"))?;

    if record.hard_bytes != 0 && new_bytes > record.hard_bytes {
        return Err(Error::QuotaExceeded("hard byte limit"));
    }
    if record.hard_inodes != 0 && new_inodes > record.hard_inodes {
        return Err(Error::QuotaExceeded("hard inode limit"));
    }

    record.used_bytes = new_bytes;
    record.used_inodes = new_inodes;
    let over_soft = record.over_soft();
    let mut grace_started = false;
    if over_soft {
        if record.grace_expiry_ns == 0 {
            if grace_ns == 0 {
                return Err(Error::QuotaExceeded("soft limit without grace"));
            }
            record.grace_expiry_ns = now_ns.saturating_add(grace_ns);
            grace_started = true;
        } else if now_ns >= record.grace_expiry_ns {
            return Err(Error::QuotaExceeded("soft limit grace expired"));
        }
    } else {
        record.grace_expiry_ns = 0;
    }

    let charge = QuotaCharge {
        over_soft,
        grace_started,
        grace_expiry_ns: record.grace_expiry_ns,
    };
    store.put(subject, &record)?;
    Ok(charge)
}

/// Result of a release. Usage never goes below zero; an underflow is an
/// accounting bug and is reported rather than hidden.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QuotaRelease {
    pub over_soft: bool,
    pub grace_cleared: bool,
}

/// Remove usage. When usage falls back to or below every soft limit the grace
/// deadline is cleared. Releasing a subject that has no quota record is a
/// no-op (the inode was never accounted).
pub fn free<S: QuotaStore>(
    store: &mut S,
    subject: QuotaSubject,
    delta: QuotaDelta,
) -> Result<QuotaRelease> {
    release(store, subject, delta)
}

/// Alias for [`free`], matching the allocation terminology used by the COW
/// write layer. Both names remove usage and clear grace when appropriate.
pub fn release<S: QuotaStore>(
    store: &mut S,
    subject: QuotaSubject,
    delta: QuotaDelta,
) -> Result<QuotaRelease> {
    let mut record = match store.get(subject) {
        Some(record) => record,
        None => {
            return Ok(QuotaRelease {
                over_soft: false,
                grace_cleared: false,
            })
        }
    };
    record.validate()?;
    record.used_bytes = record
        .used_bytes
        .checked_sub(delta.bytes)
        .ok_or(Error::InvalidArgument("quota byte usage underflow"))?;
    record.used_inodes = record
        .used_inodes
        .checked_sub(delta.inodes)
        .ok_or(Error::InvalidArgument("quota inode usage underflow"))?;
    let was_over = record.grace_expiry_ns != 0;
    let over_soft = record.over_soft();
    if !over_soft {
        record.grace_expiry_ns = 0;
    }
    let grace_cleared = was_over && record.grace_expiry_ns == 0;
    store.put(subject, &record)?;
    Ok(QuotaRelease {
        over_soft,
        grace_cleared,
    })
}

#[derive(Clone, Copy, Debug)]
struct QuotaEntry {
    subject: QuotaSubject,
    record: QuotaRecord,
}

/// Fixed-capacity in-memory quota store. Capacity is a host/policy choice; a
/// full table returns [`Error::NoSpace`] without evicting an entry.
pub struct QuotaTable<const N: usize> {
    entries: [Option<QuotaEntry>; N],
    len: usize,
}

impl<const N: usize> QuotaTable<N> {
    pub const fn new() -> Self {
        Self {
            entries: [None; N],
            len: 0,
        }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn get(&self, subject: QuotaSubject) -> Option<&QuotaRecord> {
        self.entries
            .iter()
            .flatten()
            .find(|e| e.subject == subject)
            .map(|e| &e.record)
    }

    pub fn insert(&mut self, subject: QuotaSubject, record: QuotaRecord) -> Result<()> {
        record.validate()?;
        if let Some(slot) = self
            .entries
            .iter_mut()
            .flatten()
            .find(|e| e.subject == subject)
        {
            slot.record = record;
            return Ok(());
        }
        if self.len == N {
            return Err(Error::NoSpace);
        }
        let slot = self
            .entries
            .iter_mut()
            .find(|e| e.is_none())
            .ok_or(Error::NoSpace)?;
        *slot = Some(QuotaEntry { subject, record });
        self.len += 1;
        Ok(())
    }

    pub fn remove(&mut self, subject: QuotaSubject) -> Option<QuotaRecord> {
        let slot = self
            .entries
            .iter_mut()
            .find(|e| e.map(|x| x.subject == subject).unwrap_or(false))?;
        let entry = slot.take()?;
        self.len -= 1;
        Some(entry.record)
    }

    pub fn iter<F>(&self, mut f: F)
    where
        F: FnMut(QuotaSubject, &QuotaRecord),
    {
        for entry in self.entries.iter().flatten() {
            f(entry.subject, &entry.record);
        }
    }
}

impl<const N: usize> Default for QuotaTable<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> QuotaStore for QuotaTable<N> {
    fn get(&self, subject: QuotaSubject) -> Option<QuotaRecord> {
        self.get(subject).copied()
    }

    fn put(&mut self, subject: QuotaSubject, record: &QuotaRecord) -> Result<()> {
        self.insert(subject, *record)
    }
}

/// Convenience: account a newly allocated inode to every configured quota
/// class. Returns the first denial; callers should apply charges in a single
/// transaction so a later failure does not leave earlier classes charged.
pub fn charge_inode_all<S: QuotaStore>(
    store: &mut S,
    inode: &Inode,
    kinds: &[QuotaType],
    data_bytes: u64,
    now_ns: i64,
    grace_ns: i64,
) -> Result<[Option<QuotaCharge>; 3]> {
    let mut out = [None; 3];
    for kind in kinds {
        let subject = QuotaSubject::of_inode(inode, *kind);
        let delta = QuotaDelta {
            bytes: data_bytes,
            inodes: 1,
        };
        out[*kind as usize] = Some(charge(store, subject, delta, now_ns, grace_ns)?);
    }
    Ok(out)
}
