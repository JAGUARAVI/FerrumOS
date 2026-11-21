//! POSIX inode metadata helpers: mode bits, timestamps and relatime policy.
//!
//! The 256-byte inode already stores mode/uid/gid/nlink/project_id/flags and
//! nanosecond atime/mtime/ctime/btime; there are no `extent_root`/`xattr_root`
//! fields. This module adds typed accessors and the timestamp policy the VFS
//! must apply. All timestamps are signed nanoseconds since the Unix epoch and
//! cover the full `i64` range (no year-2038 limitation).

use crate::error::{Error, Result};
use crate::inode::{
    Inode, INODE_FLAG_APPEND_ONLY, INODE_FLAG_IMMUTABLE, S_IFMT, S_IFREG,
};

pub const S_ISUID: u32 = 0o4000;
pub const S_ISGID: u32 = 0o2000;
pub const S_ISVTX: u32 = 0o1000;
pub const S_IRWXU: u32 = 0o700;
pub const S_IRWXG: u32 = 0o070;
pub const S_IRWXO: u32 = 0o007;
pub const S_IRUSR: u32 = 0o400;
pub const S_IWUSR: u32 = 0o200;
pub const S_IXUSR: u32 = 0o100;
pub const S_IRGRP: u32 = 0o040;
pub const S_IWGRP: u32 = 0o020;
pub const S_IXGRP: u32 = 0o010;
pub const S_IROTH: u32 = 0o004;
pub const S_IWOTH: u32 = 0o002;
pub const S_IXOTH: u32 = 0o001;
pub const PERM_MASK: u32 = 0o777;
pub const SPECIAL_MASK: u32 = 0o7000;
pub const MODE_BITS_MASK: u32 = 0o7777;

pub const NS_PER_SEC: i64 = 1_000_000_000;
pub const RELATIME_INTERVAL_NS: i64 = 24 * 60 * 60 * NS_PER_SEC;

pub const fn mode_type(mode: u32) -> u32 {
    mode & S_IFMT
}

pub const fn mode_perms(mode: u32) -> u32 {
    mode & MODE_BITS_MASK
}

pub const fn make_mode(file_type: u32, perms: u32) -> u32 {
    (file_type & S_IFMT) | (perms & MODE_BITS_MASK)
}

pub const fn is_regular(mode: u32) -> bool {
    mode & S_IFMT == S_IFREG
}

pub const fn permission_class(mode: u32, class: u8) -> u32 {
    match class {
        0 => (mode >> 6) & 7,
        1 => (mode >> 3) & 7,
        _ => mode & 7,
    }
}

/// Split signed nanoseconds into a normalized `(seconds, nanoseconds)` pair.
pub fn ns_to_timespec(ns: i64) -> (i64, u32) {
    let sec = ns.div_euclid(NS_PER_SEC);
    let nsec = ns.rem_euclid(NS_PER_SEC) as u32;
    (sec, nsec)
}

/// Combine `(seconds, nanoseconds)` with validation. Rejects `nsec >= 1e9`.
pub fn timespec_to_ns(sec: i64, nsec: u32) -> Result<i64> {
    if nsec >= NS_PER_SEC as u32 {
        return Err(Error::InvalidArgument("timespec nanoseconds >= 1e9"));
    }
    sec.checked_mul(NS_PER_SEC)
        .and_then(|v| v.checked_add(nsec as i64))
        .ok_or(Error::InvalidArgument("timestamp overflows i64 nanoseconds"))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AtimePolicy {
    NoAtime,
    Relatime,
    StrictAtime,
}

impl AtimePolicy {
    pub const fn name(self) -> &'static str {
        match self {
            AtimePolicy::NoAtime => "noatime",
            AtimePolicy::Relatime => "relatime",
            AtimePolicy::StrictAtime => "strictatime",
        }
    }
}

/// Relatime decision, matching the Linux rule: update when atime is not newer
/// than mtime or ctime, or when the previous atime is at least 24 hours old.
/// `noatime` never updates; `strictatime` always updates.
pub fn should_update_atime(
    policy: AtimePolicy,
    atime_ns: i64,
    mtime_ns: i64,
    ctime_ns: i64,
    now_ns: i64,
) -> bool {
    match policy {
        AtimePolicy::NoAtime => false,
        AtimePolicy::StrictAtime => true,
        AtimePolicy::Relatime => {
            atime_ns <= mtime_ns
                || atime_ns <= ctime_ns
                || now_ns.saturating_sub(atime_ns) >= RELATIME_INTERVAL_NS
        }
    }
}

/// Apply the atime policy in place. Returns whether the inode changed.
pub fn update_atime(inode: &mut Inode, policy: AtimePolicy, now_ns: i64) -> bool {
    if should_update_atime(
        policy,
        inode.atime_ns,
        inode.mtime_ns,
        inode.ctime_ns,
        now_ns,
    ) {
        inode.atime_ns = now_ns;
        true
    } else {
        false
    }
}

/// A data write updates mtime and ctime.
pub fn touch_write(inode: &mut Inode, now_ns: i64) {
    inode.mtime_ns = now_ns;
    inode.ctime_ns = now_ns;
}

/// Metadata-only changes (chmod, chown, link count, xattr, rename) update
/// ctime but not mtime.
pub fn touch_ctime(inode: &mut Inode, now_ns: i64) {
    inode.ctime_ns = now_ns;
}

/// Creation sets atime/mtime/ctime/btime. btime is never changed afterwards.
pub fn touch_create(inode: &mut Inode, now_ns: i64) {
    inode.atime_ns = now_ns;
    inode.mtime_ns = now_ns;
    inode.ctime_ns = now_ns;
    inode.btime_ns = now_ns;
}

impl Inode {
    pub const fn perm_bits(&self) -> u32 {
        self.mode & MODE_BITS_MASK
    }

    pub const fn owner_perm(&self) -> u32 {
        (self.mode >> 6) & 7
    }

    pub const fn group_perm(&self) -> u32 {
        (self.mode >> 3) & 7
    }

    pub const fn other_perm(&self) -> u32 {
        self.mode & 7
    }

    pub const fn is_immutable(&self) -> bool {
        self.flags & INODE_FLAG_IMMUTABLE != 0
    }

    pub const fn is_append_only(&self) -> bool {
        self.flags & INODE_FLAG_APPEND_ONLY != 0
    }

    /// Sticky bit is meaningful on directories; it is still reported for any
    /// inode so fsck can reject it on regular files if the policy chooses.
    pub const fn is_sticky(&self) -> bool {
        self.mode & S_ISVTX != 0
    }

    pub fn set_perm_bits(&mut self, perms: u32) {
        self.mode = (self.mode & !MODE_BITS_MASK) | (perms & MODE_BITS_MASK);
    }

    pub fn set_type(&mut self, file_type: u32) {
        self.mode = (self.mode & !S_IFMT) | (file_type & S_IFMT);
    }
}
