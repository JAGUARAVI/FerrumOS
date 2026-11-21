//! DAC permission checks for the VFS.
//!
//! The VFS keeps credentials (effective uid/gid + supplementary groups) and
//! calls these helpers before read/write/lookup/create/unlink/rename/chmod.
//! Mode bits are the fallback; when an access ACL is present,
//! [`check_access_with_acl`] evaluates it instead. Sticky-bit, immutable and
//! append-only rules are enforced here so every caller gets the same policy.
//!
//! Root override follows Linux's DAC model closely: uid 0 bypasses read/write
//! checks and may search directories, but executing a regular file still
//! requires at least one execute bit. This module does not model capabilities;
//! callers that want finer root restrictions can pass a non-root credential.

use crate::acl::{PosixAcl, ACL_EXECUTE, ACL_READ, ACL_WRITE};
use crate::error::{Error, Result};
use crate::inode::Inode;
use crate::posix::{self, S_ISGID};
use crate::xattr::{self, XATTR_NS_SECURITY, XATTR_NS_SYSTEM, XATTR_NS_TRUSTED, XATTR_NS_USER};

/// Caller credentials. `groups` is the supplementary group list; the effective
/// gid is checked separately, so callers do not need to duplicate it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cred<'a> {
    pub uid: u32,
    pub gid: u32,
    pub groups: &'a [u32],
}

impl<'a> Cred<'a> {
    pub const fn new(uid: u32, gid: u32) -> Self {
        Self {
            uid,
            gid,
            groups: &[],
        }
    }

    pub const fn with_groups(uid: u32, gid: u32, groups: &'a [u32]) -> Self {
        Self { uid, gid, groups }
    }

    pub const fn root() -> Self {
        Self::new(0, 0)
    }

    pub const fn is_root(&self) -> bool {
        self.uid == 0
    }

    pub fn in_group(&self, gid: u32) -> bool {
        self.gid == gid || self.groups.contains(&gid)
    }
}

/// Requested access bits, matching Linux `MAY_READ`/`MAY_WRITE`/`MAY_EXEC`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Access {
    bits: u8,
}

impl Access {
    pub const NONE: Access = Access { bits: 0 };
    pub const READ: Access = Access { bits: 4 };
    pub const WRITE: Access = Access { bits: 2 };
    pub const EXECUTE: Access = Access { bits: 1 };

    pub const fn new(bits: u8) -> Self {
        Self { bits: bits & 7 }
    }

    pub const fn bits(self) -> u8 {
        self.bits
    }

    pub const fn union(self, other: Access) -> Access {
        Access {
            bits: (self.bits | other.bits) & 7,
        }
    }

    pub const fn contains(self, other: Access) -> bool {
        self.bits & other.bits == other.bits
    }

    pub const fn is_empty(self) -> bool {
        self.bits == 0
    }

    fn acl_bits(self) -> u16 {
        let mut want = 0u16;
        if self.bits & 4 != 0 {
            want |= ACL_READ;
        }
        if self.bits & 2 != 0 {
            want |= ACL_WRITE;
        }
        if self.bits & 1 != 0 {
            want |= ACL_EXECUTE;
        }
        want
    }
}

/// Mode-class permissions selected by ownership. Owner is checked first; an
/// owner with no permission does not fall through to group/other bits.
pub fn class_permissions(inode: &Inode, cred: &Cred) -> u32 {
    if cred.uid == inode.uid {
        inode.owner_perm()
    } else if cred.in_group(inode.gid) {
        inode.group_perm()
    } else {
        inode.other_perm()
    }
}

fn root_allowed(inode: &Inode, access: Access) -> bool {
    if access.contains(Access::READ) || access.contains(Access::WRITE) {
        return true;
    }
    if access.contains(Access::EXECUTE) {
        // Root may search a directory but cannot execute a regular file with no
        // execute bits at all.
        if inode.is_dir() {
            return true;
        }
        return inode.mode & 0o111 != 0;
    }
    true
}

/// Pure DAC decision (no ACL).
pub fn may_access(inode: &Inode, cred: &Cred, access: Access) -> bool {
    if access.is_empty() {
        return true;
    }
    if cred.is_root() {
        return root_allowed(inode, access);
    }
    let perm = class_permissions(inode, cred);
    perm & access.bits() as u32 == access.bits() as u32
}

/// VFS entry point when no access ACL is attached.
pub fn check_access(inode: &Inode, cred: &Cred, access: Access) -> Result<()> {
    if may_access(inode, cred, access) {
        Ok(())
    } else {
        Err(Error::PermissionDenied)
    }
}

/// VFS entry point when an access ACL is present. The ACL replaces the
/// owner/group/other mode decision, while root override and the
/// execute-requires-an-x-bit rule still apply.
pub fn check_access_with_acl(
    inode: &Inode,
    cred: &Cred,
    access: Access,
    acl: Option<&PosixAcl>,
) -> Result<()> {
    if access.is_empty() {
        return Ok(());
    }
    if cred.is_root() {
        return if root_allowed(inode, access) {
            Ok(())
        } else {
            Err(Error::PermissionDenied)
        };
    }
    match acl {
        None => check_access(inode, cred, access),
        Some(acl) => {
            if acl.permits(
                inode.uid,
                inode.gid,
                cred.uid,
                cred.gid,
                cred.groups,
                access.acl_bits(),
            ) {
                Ok(())
            } else {
                Err(Error::PermissionDenied)
            }
        }
    }
}

/// Directory lookup/search requires execute permission.
pub fn check_search(dir: &Inode, cred: &Cred) -> Result<()> {
    check_access(dir, cred, Access::EXECUTE)
}

/// `readdir` requires read permission on the directory; path traversal also
/// needs execute, which callers check separately via [`check_search`].
pub fn check_readdir(dir: &Inode, cred: &Cred) -> Result<()> {
    check_access(dir, cred, Access::READ)
}

/// Creating an entry requires write and execute on the directory.
pub fn check_create(dir: &Inode, cred: &Cred) -> Result<()> {
    check_access(dir, cred, Access::WRITE.union(Access::EXECUTE))
}

/// Sticky-directory delete/rename rule. A sticky directory lets only root, the
/// directory owner, or the victim's owner remove/rename the victim.
pub fn sticky_allows_delete(dir: &Inode, victim: &Inode, cred: &Cred) -> bool {
    if !dir.is_sticky() {
        return true;
    }
    cred.is_root() || cred.uid == dir.uid || cred.uid == victim.uid
}

/// Remove an entry from `dir` pointing at `victim`.
pub fn check_unlink(dir: &Inode, victim: &Inode, cred: &Cred) -> Result<()> {
    check_create(dir, cred)?;
    if victim.is_immutable() || victim.is_append_only() {
        return Err(Error::PermissionDenied);
    }
    if !sticky_allows_delete(dir, victim, cred) {
        return Err(Error::PermissionDenied);
    }
    Ok(())
}

/// Rename `old_victim` out of `old_dir` into `new_dir`, optionally replacing
/// `new_victim`. Both directories need write+execute; immutable/append-only and
/// sticky rules apply to the source and any replaced target.
pub fn check_rename(
    old_dir: &Inode,
    old_victim: &Inode,
    new_dir: &Inode,
    new_victim: Option<&Inode>,
    cred: &Cred,
) -> Result<()> {
    check_create(old_dir, cred)?;
    check_create(new_dir, cred)?;
    if old_victim.is_immutable() || old_victim.is_append_only() {
        return Err(Error::PermissionDenied);
    }
    if !sticky_allows_delete(old_dir, old_victim, cred) {
        return Err(Error::PermissionDenied);
    }
    if let Some(victim) = new_victim {
        if victim.is_immutable() || victim.is_append_only() {
            return Err(Error::PermissionDenied);
        }
        if !sticky_allows_delete(new_dir, victim, cred) {
            return Err(Error::PermissionDenied);
        }
    }
    Ok(())
}

/// chmod: owner or root; immutable inodes reject metadata changes.
pub fn check_chmod(inode: &Inode, cred: &Cred) -> Result<()> {
    if inode.is_immutable() {
        return Err(Error::PermissionDenied);
    }
    if cred.is_root() || cred.uid == inode.uid {
        Ok(())
    } else {
        Err(Error::PermissionDenied)
    }
}

/// chown: root may change uid/gid. An owner may change only the gid, and only
/// to a group they belong to. Immutable inodes reject the change.
pub fn check_chown(
    inode: &Inode,
    cred: &Cred,
    new_uid: u32,
    new_gid: u32,
) -> Result<()> {
    if inode.is_immutable() {
        return Err(Error::PermissionDenied);
    }
    if cred.is_root() {
        return Ok(());
    }
    if cred.uid != inode.uid {
        return Err(Error::PermissionDenied);
    }
    if new_uid != inode.uid {
        return Err(Error::PermissionDenied);
    }
    if new_gid != inode.gid && !cred.in_group(new_gid) {
        return Err(Error::PermissionDenied);
    }
    Ok(())
}

/// Linux clears setuid/setgid on a non-root chown/chmod that changes the
/// executable class. The caller applies this after a successful chown.
pub fn clear_setid_on_chown(inode: &mut Inode, cred: &Cred) {
    if !cred.is_root() {
        inode.mode &= !(posix::S_ISUID | S_ISGID);
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OpenIntent {
    pub read: bool,
    pub write: bool,
    pub append: bool,
    pub truncate: bool,
}

impl OpenIntent {
    pub const fn read_only() -> Self {
        Self {
            read: true,
            write: false,
            append: false,
            truncate: false,
        }
    }

    pub const fn write_only() -> Self {
        Self {
            read: false,
            write: true,
            append: false,
            truncate: false,
        }
    }

    pub const fn read_write() -> Self {
        Self {
            read: true,
            write: true,
            append: false,
            truncate: false,
        }
    }
}

/// Open-time policy: DAC plus the VFS `ro` mount option and inode flags.
pub fn check_open(
    inode: &Inode,
    cred: &Cred,
    intent: OpenIntent,
    mount_read_only: bool,
) -> Result<()> {
    check_open_with_acl(inode, cred, intent, mount_read_only, None)
}

/// Open-time policy with an access ACL. The ACL replaces the mode-class bits;
/// root override and the inode flags are unchanged.
pub fn check_open_with_acl(
    inode: &Inode,
    cred: &Cred,
    intent: OpenIntent,
    mount_read_only: bool,
    acl: Option<&PosixAcl>,
) -> Result<()> {
    if intent.read {
        check_access_with_acl(inode, cred, Access::READ, acl)?;
    }
    if intent.write || intent.truncate {
        if mount_read_only {
            return Err(Error::ReadOnly);
        }
        check_access_with_acl(inode, cred, Access::WRITE, acl)?;
        check_write_flags(inode, intent.append, intent.truncate)?;
    }
    Ok(())
}

/// Immutable/append-only checks shared by open and write.
pub fn check_write_flags(inode: &Inode, append: bool, truncate: bool) -> Result<()> {
    if inode.is_immutable() {
        return Err(Error::PermissionDenied);
    }
    if inode.is_append_only() && (!append || truncate) {
        return Err(Error::PermissionDenied);
    }
    Ok(())
}

/// Write-at policy after open. An append-only file accepts only append writes
/// at the current end of file; any write must stay in range.
pub fn check_write_at(
    inode: &Inode,
    cred: &Cred,
    offset: u64,
    len: u64,
    append: bool,
) -> Result<()> {
    check_access(inode, cred, Access::WRITE)?;
    check_write_flags(inode, append, false)?;
    offset
        .checked_add(len)
        .ok_or(Error::InvalidArgument("write range overflows"))?;
    if inode.is_append_only() && (!append || offset != inode.size) {
        return Err(Error::PermissionDenied);
    }
    Ok(())
}

/// Truncate requires write permission and is rejected on immutable and
/// append-only inodes.
pub fn check_truncate(inode: &Inode, cred: &Cred, mount_read_only: bool) -> Result<()> {
    if mount_read_only {
        return Err(Error::ReadOnly);
    }
    check_access(inode, cred, Access::WRITE)?;
    check_write_flags(inode, false, true)
}

/// xattr mutation policy. ACL xattrs are owner-or-root; `trusted`/`security`
/// and non-ACL `system` names are root-only; `user` names require write access.
/// An immutable inode rejects every xattr change.
pub fn check_setxattr(
    inode: &Inode,
    cred: &Cred,
    namespace: u8,
    name: &[u8],
) -> Result<()> {
    xattr::validate_name(namespace, name)?;
    if inode.is_immutable() {
        return Err(Error::PermissionDenied);
    }
    if xattr::acl_kind(namespace, name).is_some() {
        if cred.is_root() || cred.uid == inode.uid {
            return Ok(());
        }
        return Err(Error::PermissionDenied);
    }
    match namespace {
        XATTR_NS_USER => {
            if cred.is_root() || cred.uid == inode.uid {
                Ok(())
            } else {
                Err(Error::PermissionDenied)
            }
        }
        XATTR_NS_TRUSTED | XATTR_NS_SECURITY | XATTR_NS_SYSTEM => {
            if cred.is_root() {
                Ok(())
            } else {
                Err(Error::PermissionDenied)
            }
        }
        _ => Err(Error::PermissionDenied),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InheritedOwnership {
    pub uid: u32,
    pub gid: u32,
    /// New directories in a setgid directory inherit the setgid bit.
    pub setgid: bool,
}

/// POSIX setgid-directory inheritance. The caller combines `uid`/`gid` with the
/// new inode's type and permission bits.
pub fn inherit_ownership(parent: &Inode, cred: &Cred, is_dir: bool) -> InheritedOwnership {
    if parent.mode & S_ISGID != 0 {
        InheritedOwnership {
            uid: cred.uid,
            gid: parent.gid,
            setgid: is_dir,
        }
    } else {
        InheritedOwnership {
            uid: cred.uid,
            gid: cred.gid,
            setgid: false,
        }
    }
}

/// ACL kind re-export for callers that only import `perm`.
pub use crate::acl::AclKind;
