//! Linux POSIX ACL xattr encoding, evaluation and default-ACL inheritance.
//!
//! Access ACLs are stored as the `system.posix_acl_access` xattr; default ACLs
//! as `system.posix_acl_default` on directories. The binary value is the Linux
//! version-2 encoding:
//!
//! ```text
//! u32 version = 2
//! repeat: u16 tag, u16 perm, u32 id
//! ```
//!
//! Tags are `USER_OBJ=0x01`, `USER=0x02`, `GROUP_OBJ=0x04`, `GROUP=0x08`,
//! `MASK=0x10`, `OTHER=0x20`; `0xFFFFFFFF` is the undefined id used by the
//! non-named entries. Entries are ordered as user_obj, named users (ascending
//! id), group_obj, named groups (ascending id), optional mask, other.
//!
//! This is access/default ACL support only: no NFSv4 ACLs, no audit entries,
//! no filesystem-specific extended entries. The VFS must call [`PosixAcl::permits`]
//! instead of the mode bits when an access ACL is present, and must use
//! [`inherit`] on create/mkdir before storing mode bits.

use crate::error::{Error, Result};
use crate::le::{get_u16, get_u32, put_u16, put_u32};

pub const ACL_VERSION: u32 = 2;
pub const ACL_MAX_ENTRIES: usize = 32;
pub const ACL_XATTR_MAX_SIZE: usize = 4 + ACL_MAX_ENTRIES * 8; // 260
pub const ACL_UNDEFINED_ID: u32 = 0xFFFF_FFFF;

pub const ACL_USER_OBJ: u16 = 0x01;
pub const ACL_USER: u16 = 0x02;
pub const ACL_GROUP_OBJ: u16 = 0x04;
pub const ACL_GROUP: u16 = 0x08;
pub const ACL_MASK: u16 = 0x10;
pub const ACL_OTHER: u16 = 0x20;

pub const ACL_READ: u16 = 0o4;
pub const ACL_WRITE: u16 = 0o2;
pub const ACL_EXECUTE: u16 = 0o1;
pub const ACL_PERM_MASK: u16 = 0o7;

/// Which Linux ACL xattr is being handled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AclKind {
    Access,
    Default,
}

impl AclKind {
    pub const fn is_default(self) -> bool {
        matches!(self, AclKind::Default)
    }

    pub const fn name(self) -> &'static str {
        match self {
            AclKind::Access => "system.posix_acl_access",
            AclKind::Default => "system.posix_acl_default",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AclEntry {
    pub tag: u16,
    pub perm: u16,
    pub id: u32,
}

impl AclEntry {
    pub const fn new(tag: u16, perm: u16, id: u32) -> Self {
        Self { tag, perm, id }
    }

    pub const fn user_obj(perm: u16) -> Self {
        Self::new(ACL_USER_OBJ, perm, ACL_UNDEFINED_ID)
    }

    pub const fn user(uid: u32, perm: u16) -> Self {
        Self::new(ACL_USER, perm, uid)
    }

    pub const fn group_obj(perm: u16) -> Self {
        Self::new(ACL_GROUP_OBJ, perm, ACL_UNDEFINED_ID)
    }

    pub const fn group(gid: u32, perm: u16) -> Self {
        Self::new(ACL_GROUP, perm, gid)
    }

    pub const fn mask(perm: u16) -> Self {
        Self::new(ACL_MASK, perm, ACL_UNDEFINED_ID)
    }

    pub const fn other(perm: u16) -> Self {
        Self::new(ACL_OTHER, perm, ACL_UNDEFINED_ID)
    }

    fn validate(&self) -> Result<()> {
        if self.perm & !ACL_PERM_MASK != 0 {
            return Err(Error::Corrupt("ACL permission bits exceed 7"));
        }
        match self.tag {
            ACL_USER_OBJ | ACL_GROUP_OBJ | ACL_MASK | ACL_OTHER => {
                if self.id != ACL_UNDEFINED_ID {
                    return Err(Error::Corrupt("ACL object entry has a defined id"));
                }
            }
            ACL_USER | ACL_GROUP => {
                if self.id == ACL_UNDEFINED_ID {
                    return Err(Error::Corrupt("named ACL entry has the undefined id"));
                }
            }
            _ => return Err(Error::Corrupt("unknown ACL tag")),
        }
        Ok(())
    }
}

/// A validated POSIX ACL (3..=32 entries). The internal array is fixed so the
/// type is `Copy`, allocation-free and usable in `no_std` kernel code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PosixAcl {
    entries: [AclEntry; ACL_MAX_ENTRIES],
    len: u8,
}

impl PosixAcl {
    /// An empty slot for `Node`-style caches. It is not a valid ACL (three
    /// entries are the minimum); accessors must check [`Self::is_empty`].
    pub const fn empty() -> Self {
        PosixAcl {
            entries: [AclEntry {
                tag: 0,
                perm: 0,
                id: ACL_UNDEFINED_ID,
            }; ACL_MAX_ENTRIES],
            len: 0,
        }
    }

    pub fn from_entries(entries: &[AclEntry]) -> Result<PosixAcl> {
        if entries.len() < 3 {
            return Err(Error::InvalidArgument("ACL has fewer than 3 entries"));
        }
        if entries.len() > ACL_MAX_ENTRIES {
            return Err(Error::InvalidArgument("ACL has more than 32 entries"));
        }
        let mut acl = PosixAcl {
            entries: [AclEntry::new(0, 0, ACL_UNDEFINED_ID); ACL_MAX_ENTRIES],
            len: entries.len() as u8,
        };
        acl.entries[..entries.len()].copy_from_slice(entries);
        acl.validate()?;
        Ok(acl)
    }

    pub fn entries(&self) -> &[AclEntry] {
        &self.entries[..self.len as usize]
    }

    pub fn len(&self) -> usize {
        self.len as usize
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn is_minimal(&self) -> bool {
        self.len == 3
    }

    pub fn find(&self, tag: u16, id: u32) -> Option<&AclEntry> {
        self.entries()
            .iter()
            .find(|e| e.tag == tag && e.id == id)
    }

    pub fn user_obj(&self) -> &AclEntry {
        &self.entries[0]
    }

    pub fn group_obj(&self) -> &AclEntry {
        self.entries()
            .iter()
            .find(|e| e.tag == ACL_GROUP_OBJ)
            .expect("validated ACL has group_obj")
    }

    pub fn other(&self) -> &AclEntry {
        self.entries()
            .iter()
            .find(|e| e.tag == ACL_OTHER)
            .expect("validated ACL has other")
    }

    pub fn mask(&self) -> Option<&AclEntry> {
        self.entries().iter().find(|e| e.tag == ACL_MASK)
    }

    pub fn has_named_entries(&self) -> bool {
        self.entries()
            .iter()
            .any(|e| e.tag == ACL_USER || e.tag == ACL_GROUP)
    }

    pub fn validate(&self) -> Result<()> {
        let n = self.len as usize;
        if n < 3 || n > ACL_MAX_ENTRIES {
            return Err(Error::Corrupt("ACL entry count out of range"));
        }
        let e = &self.entries[..n];
        for entry in e {
            entry.validate()?;
        }
        if e[0].tag != ACL_USER_OBJ {
            return Err(Error::Corrupt("ACL does not start with user_obj"));
        }
        if e[n - 1].tag != ACL_OTHER {
            return Err(Error::Corrupt("ACL does not end with other"));
        }

        let mut i = 1usize;
        let mut last_id: Option<u32> = None;
        while i < n && e[i].tag == ACL_USER {
            if let Some(prev) = last_id {
                if e[i].id <= prev {
                    return Err(Error::Corrupt("ACL named users are not strictly ordered"));
                }
            }
            last_id = Some(e[i].id);
            i += 1;
        }
        if i >= n || e[i].tag != ACL_GROUP_OBJ {
            return Err(Error::Corrupt("ACL is missing group_obj"));
        }
        i += 1;
        last_id = None;
        while i < n && e[i].tag == ACL_GROUP {
            if let Some(prev) = last_id {
                if e[i].id <= prev {
                    return Err(Error::Corrupt("ACL named groups are not strictly ordered"));
                }
            }
            last_id = Some(e[i].id);
            i += 1;
        }
        let mut has_mask = false;
        if i < n && e[i].tag == ACL_MASK {
            has_mask = true;
            i += 1;
        }
        if i >= n || e[i].tag != ACL_OTHER {
            return Err(Error::Corrupt("ACL has entries after other or a bad mask"));
        }
        i += 1;
        if i != n {
            return Err(Error::Corrupt("ACL has trailing entries"));
        }
        if self.has_named_entries() && !has_mask {
            return Err(Error::Corrupt("ACL with named entries has no mask"));
        }
        Ok(())
    }

    /// Encode the Linux version-2 value. Returns the byte count written; the
    /// buffer must be at least `4 + 8 * len`.
    pub fn encode(&self, out: &mut [u8]) -> Result<usize> {
        self.validate()?;
        let total = 4 + self.len() * 8;
        if out.len() < total {
            return Err(Error::NoSpace);
        }
        put_u32(out, 0, ACL_VERSION);
        for (i, entry) in self.entries().iter().enumerate() {
            let off = 4 + i * 8;
            put_u16(out, off, entry.tag);
            put_u16(out, off + 2, entry.perm);
            put_u32(out, off + 4, entry.id);
        }
        Ok(total)
    }

    pub fn decode(buf: &[u8]) -> Result<PosixAcl> {
        if buf.len() < 4 {
            return Err(Error::Corrupt("ACL value is shorter than its header"));
        }
        if get_u32(buf, 0) != ACL_VERSION {
            return Err(Error::Unsupported("ACL xattr version"));
        }
        if buf.len() > ACL_XATTR_MAX_SIZE {
            return Err(Error::Corrupt("ACL value exceeds 260 bytes"));
        }
        if (buf.len() - 4) % 8 != 0 {
            return Err(Error::Corrupt("ACL value length is not a multiple of 8"));
        }
        let n = (buf.len() - 4) / 8;
        if n < 3 || n > ACL_MAX_ENTRIES {
            return Err(Error::Corrupt("ACL entry count out of range"));
        }
        let mut acl = PosixAcl {
            entries: [AclEntry::new(0, 0, ACL_UNDEFINED_ID); ACL_MAX_ENTRIES],
            len: n as u8,
        };
        for i in 0..n {
            let off = 4 + i * 8;
            acl.entries[i] = AclEntry {
                tag: get_u16(buf, off),
                perm: get_u16(buf, off + 2),
                id: get_u32(buf, off + 4),
            };
        }
        acl.validate()?;
        Ok(acl)
    }

    /// Apply a `chmod` to the ACL (Linux `posix_acl_chmod` shape): the owner
    /// class is assigned to `user_obj`, the group class to `mask` (or
    /// `group_obj` for a minimal ACL), and the other class to `other`. Named
    /// entries keep their permissions; the assigned mask limits them. This is
    /// an assignment, not a clamp, so `chmod 0600` then `chmod 0644` restores
    /// a named-user grant through the mask.
    pub fn with_mode(&self, mode: u16) -> Result<PosixAcl> {
        let mut acl = *self;
        let user_bits = (mode >> 6) & 7;
        let group_bits = (mode >> 3) & 7;
        let other_bits = mode & 7;
        let has_mask = acl.mask().is_some();
        for entry in acl.entries.iter_mut().take(acl.len as usize) {
            match entry.tag {
                ACL_USER_OBJ => entry.perm = user_bits,
                ACL_MASK => entry.perm = group_bits,
                ACL_OTHER => entry.perm = other_bits,
                ACL_GROUP_OBJ if !has_mask => entry.perm = group_bits,
                _ => {}
            }
        }
        acl.validate()?;
        Ok(acl)
    }

    /// Effective permission bits for the mode field: owner from user_obj,
    /// group from the mask when present (Linux convention), other from other.
    pub fn mode_perm_bits(&self) -> u16 {
        let owner = self.user_obj().perm;
        let group = self.mask().map(|m| m.perm).unwrap_or(self.group_obj().perm);
        let other = self.other().perm;
        (owner << 6) | (group << 3) | other
    }

    /// Evaluate the ACL for a credential. `uid`/`gid` are the effective ids;
    /// `groups` are supplementary groups (the effective gid is checked too).
    /// `want` is a mask of [`ACL_READ`]/[`ACL_WRITE`]/[`ACL_EXECUTE`].
    pub fn permits(
        &self,
        owner_uid: u32,
        owner_gid: u32,
        uid: u32,
        gid: u32,
        groups: &[u32],
        want: u16,
    ) -> bool {
        if want & !ACL_PERM_MASK != 0 {
            return false;
        }
        if want == 0 {
            return true;
        }
        if uid == owner_uid {
            return self.user_obj().perm & want == want;
        }
        if let Some(entry) = self.find(ACL_USER, uid) {
            let perm = entry.perm & self.mask().map(|m| m.perm).unwrap_or(ACL_PERM_MASK);
            return perm & want == want;
        }

        let mut group_perm = 0u16;
        let mut group_matched = false;
        if gid == owner_gid || groups.contains(&owner_gid) {
            group_perm |= self.group_obj().perm;
            group_matched = true;
        }
        for entry in self
            .entries()
            .iter()
            .filter(|e| e.tag == ACL_GROUP)
        {
            if entry.id == gid || groups.contains(&entry.id) {
                group_perm |= entry.perm;
                group_matched = true;
            }
        }
        if group_matched {
            let mask = self.mask().map(|m| m.perm).unwrap_or(ACL_PERM_MASK);
            let perm = group_perm & mask;
            return perm & want == want;
        }
        self.other().perm & want == want
    }
}

/// Result of applying a parent's default ACL to a new object.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AclInheritance {
    /// Access ACL to store on the child, or `None` when mode bits alone apply.
    pub access: Option<PosixAcl>,
    /// Default ACL for a new directory; always `None` for non-directories.
    pub default: Option<PosixAcl>,
    /// Permission and special bits (0o7777); the caller supplies the type bits.
    pub mode: u16,
}

/// Apply parent default ACL inheritance.
///
/// * No parent default ACL: the child has no ACL and uses the requested mode.
/// * Otherwise the child's access ACL starts as a copy of the default ACL and
///   is clamped by the requested owner/group/other classes. The ACL mask (or
///   `group_obj` for a minimal ACL) is clamped by the requested group class.
/// * A new directory also inherits a copy of the default ACL. A new
///   non-directory never has a default ACL.
///
/// This is the Linux `posix_acl_create` shape, scoped to the portable class
/// clamping rules. It does not synthesize an ACL when the parent has none.
pub fn inherit(
    parent_default: Option<&PosixAcl>,
    requested_mode: u16,
    is_dir: bool,
) -> Result<AclInheritance> {
    let mode = requested_mode & 0o7777;
    let mut acl = match parent_default {
        None => {
            return Ok(AclInheritance {
                access: None,
                default: None,
                mode,
            })
        }
        Some(acl) => *acl,
    };

    let user_bits = (mode >> 6) & 7;
    let group_bits = (mode >> 3) & 7;
    let other_bits = mode & 7;
    let has_mask = acl.mask().is_some();

    for entry in acl.entries.iter_mut().take(acl.len as usize) {
        match entry.tag {
            ACL_USER_OBJ => entry.perm &= user_bits,
            ACL_MASK => entry.perm &= group_bits,
            ACL_OTHER => entry.perm &= other_bits,
            ACL_GROUP_OBJ if !has_mask => entry.perm &= group_bits,
            _ => {}
        }
    }
    acl.validate()?;

    Ok(AclInheritance {
        access: Some(acl),
        default: if is_dir { parent_default.copied() } else { None },
        mode: acl.mode_perm_bits() | (mode & 0o7000),
    })
}
