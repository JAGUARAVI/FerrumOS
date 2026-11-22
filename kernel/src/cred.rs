//! Per-task UNIX credentials and the Linux set-ID transition rules.
//!
//! M1 models classic DAC credentials only: real/effective/saved/fs uid and
//! gid, a bounded supplementary group list and a per-process umask.  There
//! are no capabilities, ACLs, xattrs, quotas or authenticated logins yet, so
//! every privilege check below is either "euid == 0" or a uid/gid comparison.
//!
//! A task starts as root (uid/gid 0, umask 022).  Linux `fork`/`clone` copy
//! the caller's credential block and `execve` leaves it untouched.  A
//! `CLONE_THREAD` sibling shares the thread group's credentials in practice:
//! setters update every live task with the same `tgid`, and a newly created
//! sibling copies the leader.  This matches how glibc broadcasts setxid
//! calls to all threads without pretending to implement per-thread credentials
//! as an independent Linux feature.

use crate::sched;

/// Maximum supplementary groups, matching the small fixed kernel budget.
pub const NGROUPS_MAX: usize = 16;

pub const ROOT_UID: u32 = 0;
pub const ROOT_GID: u32 = 0;

/// EPERM/EACCES values are Linux negative errno values.
pub const EPERM: i32 = -1;
pub const EACCES: i32 = -13;
pub const EINVAL: i32 = -22;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cred {
    pub uid: u32,
    pub euid: u32,
    pub suid: u32,
    pub fsuid: u32,
    pub gid: u32,
    pub egid: u32,
    pub sgid: u32,
    pub fsgid: u32,
    pub groups: [u32; NGROUPS_MAX],
    pub ngroups: u8,
    pub umask: u16,
}

impl Cred {
    pub const ROOT: Cred = Cred {
        uid: 0,
        euid: 0,
        suid: 0,
        fsuid: 0,
        gid: 0,
        egid: 0,
        sgid: 0,
        fsgid: 0,
        groups: [0; NGROUPS_MAX],
        ngroups: 0,
        umask: 0o022,
    };

    pub const fn is_root(&self) -> bool {
        self.euid == 0
    }

    /// True for the effective gid or any supplementary group.  File access
    /// checks use `fsgid`; callers pass it explicitly through [`in_fs_group`].
    pub fn in_group(&self, gid: u32) -> bool {
        if self.egid == gid || self.gid == gid {
            return true;
        }
        self.groups[..self.ngroups as usize].contains(&gid)
    }

    pub fn in_fs_group(&self, gid: u32) -> bool {
        self.fsgid == gid || self.groups[..self.ngroups as usize].contains(&gid)
    }

    /// Apply the umask to a requested creation mode (already limited to 0777).
    pub fn apply_umask(&self, mode: u16) -> u16 {
        mode & !(self.umask & 0o777)
    }
}

/// Credentials of the current task.  Kernel threads, early boot and the
/// in-kernel shell self-tests run with full root credentials.
pub fn current() -> Cred {
    unsafe {
        let t = sched::current();
        if t.is_null() {
            Cred::ROOT
        } else {
            (*t).cred
        }
    }
}

/// Update the calling task (and, for a thread group, all live siblings).
pub unsafe fn commit(c: Cred) {
    let t = sched::current();
    if t.is_null() {
        return;
    }
    let tgid = (*t).tgid;
    let mut i = 0;
    while i < sched::MAX_TASKS {
        if let Some(task) = sched::task_mut(i as u32) {
            if (*task).used != 0 && (*task).tgid == tgid {
                (*task).cred = c;
            }
        }
        i += 1;
    }
    // A kernel task created before ids were assigned has tgid 0 and would
    // otherwise not match itself.
    (*t).cred = c;
}

/// `setuid(2)`: root sets every uid; an unprivileged caller may only select
/// its real or saved uid as the new effective uid.
pub fn setuid(c: &mut Cred, uid: u32) -> Result<(), i32> {
    if c.euid == ROOT_UID {
        c.uid = uid;
        c.euid = uid;
        c.suid = uid;
        c.fsuid = uid;
        return Ok(());
    }
    if uid == c.uid || uid == c.suid {
        c.euid = uid;
        c.fsuid = uid;
        Ok(())
    } else {
        Err(EPERM)
    }
}

pub fn setgid(c: &mut Cred, gid: u32) -> Result<(), i32> {
    if c.euid == ROOT_UID {
        c.gid = gid;
        c.egid = gid;
        c.sgid = gid;
        c.fsgid = gid;
        return Ok(());
    }
    if gid == c.gid || gid == c.sgid {
        c.egid = gid;
        c.fsgid = gid;
        Ok(())
    } else {
        Err(EPERM)
    }
}

fn allowed_id(c: &Cred, id: Option<u32>, real: u32, saved: u32) -> bool {
    match id {
        None => true,
        Some(v) => v == real || v == saved,
    }
}

/// `setreuid(2)`.  `None` means the corresponding argument was `-1`.
pub fn setreuid(c: &mut Cred, ruid: Option<u32>, euid: Option<u32>) -> Result<(), i32> {
    if ruid.is_none() && euid.is_none() {
        return Ok(());
    }
    if c.euid != ROOT_UID
        && (!allowed_id(c, ruid, c.uid, c.suid) || !allowed_id(c, euid, c.uid, c.suid))
    {
        return Err(EPERM);
    }
    let old_uid = c.uid;
    if let Some(v) = ruid {
        c.uid = v;
    }
    if let Some(v) = euid {
        c.euid = v;
    }
    c.fsuid = c.euid;
    if ruid.is_some() || c.euid != old_uid {
        c.suid = c.euid;
    }
    Ok(())
}

pub fn setregid(c: &mut Cred, rgid: Option<u32>, egid: Option<u32>) -> Result<(), i32> {
    if rgid.is_none() && egid.is_none() {
        return Ok(());
    }
    if c.euid != ROOT_UID
        && (!allowed_id(c, rgid, c.gid, c.sgid) || !allowed_id(c, egid, c.gid, c.sgid))
    {
        return Err(EPERM);
    }
    let old_gid = c.gid;
    if let Some(v) = rgid {
        c.gid = v;
    }
    if let Some(v) = egid {
        c.egid = v;
    }
    c.fsgid = c.egid;
    if rgid.is_some() || c.egid != old_gid {
        c.sgid = c.egid;
    }
    Ok(())
}

/// `setresuid(2)`.  An unprivileged caller may only select one of its three
/// current uids for each slot; no implicit saved-uid update occurs.
pub fn setresuid(
    c: &mut Cred,
    ruid: Option<u32>,
    euid: Option<u32>,
    suid: Option<u32>,
) -> Result<(), i32> {
    if c.euid != ROOT_UID {
        for v in [ruid, euid, suid].into_iter().flatten() {
            if v != c.uid && v != c.euid && v != c.suid {
                return Err(EPERM);
            }
        }
    }
    if let Some(v) = ruid {
        c.uid = v;
    }
    if let Some(v) = euid {
        c.euid = v;
    }
    if let Some(v) = suid {
        c.suid = v;
    }
    c.fsuid = c.euid;
    Ok(())
}

pub fn setresgid(
    c: &mut Cred,
    rgid: Option<u32>,
    egid: Option<u32>,
    sgid: Option<u32>,
) -> Result<(), i32> {
    if c.euid != ROOT_UID {
        for v in [rgid, egid, sgid].into_iter().flatten() {
            if v != c.gid && v != c.egid && v != c.sgid {
                return Err(EPERM);
            }
        }
    }
    if let Some(v) = rgid {
        c.gid = v;
    }
    if let Some(v) = egid {
        c.egid = v;
    }
    if let Some(v) = sgid {
        c.sgid = v;
    }
    c.fsgid = c.egid;
    Ok(())
}

/// `setgroups(2)`: root only.  Duplicates are preserved like Linux does; the
/// list is bounded by [`NGROUPS_MAX`].
pub fn setgroups(c: &mut Cred, list: &[u32]) -> Result<(), i32> {
    if c.euid != ROOT_UID {
        return Err(EPERM);
    }
    if list.len() > NGROUPS_MAX {
        return Err(EINVAL);
    }
    c.groups = [0; NGROUPS_MAX];
    c.groups[..list.len()].copy_from_slice(list);
    c.ngroups = list.len() as u8;
    Ok(())
}
