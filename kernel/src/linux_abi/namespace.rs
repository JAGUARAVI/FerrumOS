//! Linux namespace identifiers, `clone`/`unshare`/`setns` flags and the
//! synthetic `nsfs` path grammar.
//!
//! This module is intentionally pure: it contains no kernel state and no
//! architecture instructions, so `compat/hosttest.rs` can compile it.  The
//! live implementation (per-task namespace records, mount views, PID
//! translation) lives in `kernel/src/linux.rs`.
//!
//! Implemented namespace kinds are mount, UTS, PID and IPC.  User, network,
//! cgroup and time namespaces are deliberately absent: accepting those flags
//! without the corresponding isolation would be worse than returning
//! `EINVAL`.

/// `CLONE_NEWNS` / `CLONE_NEWMNT` (mount namespace).
pub const CLONE_NEWNS: u64 = 0x0002_0000;
/// `CLONE_NEWUTS` (hostname / domainname).
pub const CLONE_NEWUTS: u64 = 0x0400_0000;
/// `CLONE_NEWIPC` (System V IPC object namespace).
pub const CLONE_NEWIPC: u64 = 0x0800_0000;
/// `CLONE_NEWPID` (PID namespace; `unshare` affects children only).
pub const CLONE_NEWPID: u64 = 0x2000_0000;
/// `CLONE_NEWUSER` is a clone flag but not a namespace this kernel implements.
pub const CLONE_NEWUSER: u64 = 0x1000_0000;
/// `CLONE_NEWNET` is a clone flag but not a namespace this kernel implements.
pub const CLONE_NEWNET: u64 = 0x4000_0000;
/// `CLONE_NEWCGROUP` is a clone flag but not a namespace this kernel implements.
pub const CLONE_NEWCGROUP: u64 = 0x0200_0000;

/// Namespace kinds supported by `unshare`/`setns`.
pub const SUPPORTED_UNSHARE: u64 = CLONE_NEWNS | CLONE_NEWUTS | CLONE_NEWIPC | CLONE_NEWPID;

/// Linux's default UTS nodename on FerrumOS.
pub const DEFAULT_NODENAME: &[u8] = b"ferrum";

/// Maximum UTS field length (`__NEW_UTS_LEN`, excluding the NUL).
pub const UTS_LEN: usize = 64;

/// Maximum number of namespace records of each kind.  The table is static so
/// a namespace operation can never fail inside the allocator; exhaustion is a
/// clean `ENOSPC` from `unshare`.
pub const MAX_NS: usize = 12;

/// Maximum mount overrides in one mount namespace.
pub const MAX_NS_MOUNTS: usize = 8;

/// Namespace handle encoding in an `OpenFile.pipe` byte: kind in bits 5..7,
/// record index in bits 0..4.  Record indices are below [`MAX_NS`].
pub const NS_FD_KIND_SHIFT: u8 = 5;

/// Synthetic `/proc/<pid>/ns/<name>` kinds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NsKind {
    Mnt = 0,
    Uts = 1,
    Pid = 2,
    Ipc = 3,
}

impl NsKind {
    pub const fn from_fd_id(id: u8) -> Option<Self> {
        match id & 0x1f {
            0 => Some(NsKind::Mnt),
            1 => Some(NsKind::Uts),
            2 => Some(NsKind::Pid),
            3 => Some(NsKind::Ipc),
            _ => None,
        }
    }

    pub const fn flag(self) -> u64 {
        match self {
            NsKind::Mnt => CLONE_NEWNS,
            NsKind::Uts => CLONE_NEWUTS,
            NsKind::Pid => CLONE_NEWPID,
            NsKind::Ipc => CLONE_NEWIPC,
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            NsKind::Mnt => "mnt",
            NsKind::Uts => "uts",
            NsKind::Pid => "pid",
            NsKind::Ipc => "ipc",
        }
    }

    pub const fn from_name(name: &[u8]) -> Option<Self> {
        match name {
            b"mnt" => Some(NsKind::Mnt),
            b"uts" => Some(NsKind::Uts),
            b"pid" => Some(NsKind::Pid),
            b"ipc" => Some(NsKind::Ipc),
            _ => None,
        }
    }
}

/// Encode a namespace handle for `OpenFile.pipe`.
pub const fn encode_fd(kind: NsKind, index: u8) -> u8 {
    (index & 0x1f) | ((kind as u8) << NS_FD_KIND_SHIFT)
}

/// Decode a namespace handle.  Returns `(kind, record index)`.
pub const fn decode_fd(raw: u8) -> Option<(NsKind, u8)> {
    let kind = match raw >> NS_FD_KIND_SHIFT {
        0 => NsKind::Mnt,
        1 => NsKind::Uts,
        2 => NsKind::Pid,
        3 => NsKind::Ipc,
        _ => return None,
    };
    Some((kind, raw & 0x1f))
}

/// Parse a synthetic namespace path.
///
/// Accepted forms:
/// * `/proc/self/ns/{mnt,uts,pid,ipc}`
/// * `/proc/<decimal-pid>/ns/{mnt,uts,pid,ipc}`
///
/// Returns `(pid-or-SELF, kind)`.  `SELF` is `u32::MAX`; the kernel resolves
/// it to the calling task's raw slot.
pub const SELF_PID: u32 = u32::MAX;

pub fn parse_proc_ns_path(path: &[u8]) -> Option<(u32, NsKind)> {
    let rest = path.strip_prefix(b"/proc/")?;
    let mut parts = rest.split(|&b| b == b'/');
    let pid_part = parts.next()?;
    if parts.next()? != b"ns" {
        return None;
    }
    let name = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let pid = if pid_part == b"self" {
        SELF_PID
    } else {
        if pid_part.is_empty() || pid_part.len() > 10 {
            return None;
        }
        let mut v: u32 = 0;
        for &b in pid_part {
            if !b.is_ascii_digit() {
                return None;
            }
            v = v.checked_mul(10)?.checked_add((b - b'0') as u32)?;
        }
        v
    };
    NsKind::from_name(name).map(|k| (pid, k))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_parser_accepts_self_and_pid() {
        assert_eq!(
            parse_proc_ns_path(b"/proc/self/ns/mnt"),
            Some((SELF_PID, NsKind::Mnt))
        );
        assert_eq!(
            parse_proc_ns_path(b"/proc/42/ns/uts"),
            Some((42, NsKind::Uts))
        );
        assert_eq!(parse_proc_ns_path(b"/proc/42/ns/net"), None);
        assert_eq!(parse_proc_ns_path(b"/proc/42/mnt"), None);
        assert_eq!(parse_proc_ns_path(b"/proc//ns/mnt"), None);
    }

    #[test]
    fn fd_encoding_round_trips() {
        for kind in [NsKind::Mnt, NsKind::Uts, NsKind::Pid, NsKind::Ipc] {
            for index in 0..MAX_NS as u8 {
                let raw = encode_fd(kind, index);
                assert_eq!(decode_fd(raw), Some((kind, index)));
            }
        }
    }
}
