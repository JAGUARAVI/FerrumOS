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
use crate::{audit, authority, session};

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
    // Native processes keep a ProcessCred projection beside the POSIX `Cred`;
    // an exec or setid must not leave `SYS_CRED GET` (or a session record)
    // pointing at the old ids.
    if (*t).abi == 0 {
        sync_proc_ids(c);
    }
    // Publish uid/gid immediately; the context-switch path also refreshes the
    // vDSO, but a setuid caller must not observe the old id after the call.
    crate::user::vdso_refresh();
}

/// Update the attached native ProcessCred row (if any) from `c`.  The
/// principal, session and authorities are deliberately untouched.
unsafe fn sync_proc_ids(c: Cred) {
    let t = sched::current();
    if t.is_null() {
        return;
    }
    let tgid = (*t).tgid;
    let gen = (*t).group_gen;
    for i in 0..PROC_SLOTS {
        let p = &mut PROCS[i];
        if p.used && p.tgid == tgid && p.group_gen == gen {
            p.uid = c.uid;
            p.euid = c.euid;
            p.suid = c.suid;
            p.gid = c.gid;
            p.egid = c.egid;
            p.sgid = c.sgid;
            p.groups = c.groups;
            p.ngroups = c.ngroups;
            p.umask = c.umask;
            p.cred_generation = next_generation(p.cred_generation);
        }
    }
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

// ---------------------------------------------------------------------------
// Native Principal / ProcessCred / ThreadCred (users/permissions M1a)
// ---------------------------------------------------------------------------
//
// Locking: these tables are mutated only from native syscall context.  Native
// ring-3 tasks are BSP-pinned and the syscall entry path is not cross-CPU
// reentrant in M1a (the same assumption `cred::commit` already makes), and no
// IRQ handler touches this state.  A future SMP-capable credential layer must
// take a lock here; the bounded tables make that conversion mechanical.

/// Native-table errno values.  The native table numbers `EINVAL` as -1, so
/// the Linux `cred` helpers above (which return Linux `EPERM` = -1) must be
/// translated before crossing the native ABI.
pub const NATIVE_EINVAL: i32 = -1;
pub const NATIVE_ENOMEM: i32 = -2;
pub const NATIVE_ENOENT: i32 = -3;
pub const NATIVE_EEXIST: i32 = -9;
pub const NATIVE_EACCES: i32 = -13;

pub const PRINCIPAL_SLOTS: usize = 16;
pub const PROC_SLOTS: usize = 64;
pub const THREAD_SLOTS: usize = 64;

pub const ORIGIN_BOOT: u8 = 0;
pub const ORIGIN_LOGIN: u8 = 1;
pub const ORIGIN_SERVICE: u8 = 2;
pub const ORIGIN_CONTAINER: u8 = 3;

pub const NATIVE_CRED_VERSION: u32 = 1;
pub const NATIVE_CRED_SIZE: u32 = 160;

// `NativeCredV1.flags` SET selectors.  A GET returns zero here.
pub const CRED_SET_UID: u32 = 1 << 0;
pub const CRED_SET_GID: u32 = 1 << 1;
pub const CRED_SET_GROUPS: u32 = 1 << 2;
pub const CRED_SET_UMASK: u32 = 1 << 3;
/// Create a new login Principal for the requested ids.  `principal_id` must
/// be [`PRINCIPAL_NEW`]; only a privileged (euid 0) caller may ask.  `login`
/// uses this after authenticating the shadow entry; `su` deliberately does
/// not, so the immutable login identity survives the uid change.
pub const CRED_SET_PRINCIPAL: u32 = 1 << 4;
pub const PRINCIPAL_NEW: u32 = 0xffff_ffff;
pub const CRED_FLAGS_KNOWN: u32 =
    CRED_SET_UID | CRED_SET_GID | CRED_SET_GROUPS | CRED_SET_UMASK | CRED_SET_PRINCIPAL;

pub const CRED_REVOKE_ALL: u32 = 1;

const AUTHORITY_LIST_MAX: usize = authority::AUTHORITY_SLOTS;

/// Pack `(slot, generation)` into a 32-bit ABI handle.  Slot 0 is id 1; a
/// zero handle is always invalid.  Generations are 24 bits and never zero.
pub const fn make_handle32(index: usize, generation: u32) -> u32 {
    ((generation & 0x00ff_ffff) << 8) | ((index as u32 + 1) & 0xff)
}

pub fn split_handle32(handle: u32) -> Option<(usize, u32)> {
    if handle == 0 {
        return None;
    }
    let slot = (handle & 0xff) as usize;
    if slot == 0 {
        return None;
    }
    Some((slot - 1, handle >> 8))
}

/// Pack `(slot, generation)` into a 64-bit kernel-internal handle.  The
/// native ABI does not expose these for process/thread credentials.
pub const fn make_handle64(index: usize, generation: u32) -> u64 {
    ((generation as u64) << 32) | (index as u64 + 1)
}

pub fn split_handle64(handle: u64) -> Option<(usize, u32)> {
    let slot = (handle & 0xffff_ffff) as usize;
    if slot == 0 {
        return None;
    }
    Some((slot - 1, (handle >> 32) as u32))
}

fn next_generation(g: u32) -> u32 {
    let n = g.wrapping_add(1);
    if n == 0 {
        1
    } else {
        n
    }
}

pub fn now_ns() -> u64 {
    crate::pit::uptime_ms().saturating_mul(1_000_000)
}

/// Immutable login identity.  M1a creates exactly one boot principal; a
/// future login path creates new principals.  `audit_id` is assigned once and
/// is never changed by setuid or exec.
#[derive(Clone, Copy)]
pub struct Principal {
    pub used: bool,
    pub generation: u32,
    pub uid: u32,
    pub gid: u32,
    pub orig_uid: u32,
    pub orig_gid: u32,
    pub groups: [u32; NGROUPS_MAX],
    pub ngroups: u8,
    pub audit_id: u64,
    pub origin: u8,
    pub label_len: u8,
    pub label: [u8; 32],
    pub refs: u16,
}

impl Principal {
    const fn new() -> Self {
        Principal {
            used: false,
            generation: 0,
            uid: 0,
            gid: 0,
            orig_uid: 0,
            orig_gid: 0,
            groups: [0; NGROUPS_MAX],
            ngroups: 0,
            audit_id: 0,
            origin: ORIGIN_BOOT,
            label_len: 0,
            label: [0; 32],
            refs: 0,
        }
    }
}

/// Process-wide credential, shared by the thread group.  The POSIX `Cred`
/// above remains the projection used by the Linux ABI/VFS/vDSO.
#[derive(Clone, Copy)]
pub struct ProcessCred {
    pub used: bool,
    pub generation: u32,
    pub tgid: u32,
    pub group_gen: u32,
    pub principal: u32,
    pub uid: u32,
    pub euid: u32,
    pub suid: u32,
    pub gid: u32,
    pub egid: u32,
    pub sgid: u32,
    pub groups: [u32; NGROUPS_MAX],
    pub ngroups: u8,
    pub umask: u16,
    pub session: u32,
    /// Process-wide revocation epoch.  Invalidates all owned authorities.
    pub authority_epoch: u32,
    /// Root bootstrap authority created at first attach when euid == 0.
    pub root_authority: u32,
    /// Bumped by every set-ID transition; invalidates cached views.  The
    /// slot handle generation is separate and only changes on slot reuse.
    pub cred_generation: u32,
    pub flags: u32,
}

impl ProcessCred {
    const fn new() -> Self {
        ProcessCred {
            used: false,
            generation: 0,
            tgid: 0,
            group_gen: 0,
            principal: 0,
            uid: 0,
            euid: 0,
            suid: 0,
            gid: 0,
            egid: 0,
            sgid: 0,
            groups: [0; NGROUPS_MAX],
            ngroups: 0,
            umask: 0o022,
            session: 0,
            authority_epoch: 1,
            root_authority: 0,
            cred_generation: 1,
            flags: 0,
        }
    }
}

/// Per-thread credential.  M1a stores fsuid/fsgid plus inherited nnp/dumpable
/// and a reserved capability projection.  No native capability syscall exists
/// yet; `caps_lo/hi` stay zero.
#[derive(Clone, Copy)]
pub struct ThreadCred {
    pub used: bool,
    pub generation: u32,
    pub pid: u32,
    pub group_gen: u32,
    pub proc: u64,
    pub fsuid: u32,
    pub fsgid: u32,
    pub caps_lo: u32,
    pub caps_hi: u32,
    pub nnp: u8,
    pub dumpable: u8,
    pub flags: u16,
}

impl ThreadCred {
    const fn new() -> Self {
        ThreadCred {
            used: false,
            generation: 0,
            pid: 0,
            group_gen: 0,
            proc: 0,
            fsuid: 0,
            fsgid: 0,
            caps_lo: 0,
            caps_hi: 0,
            nnp: 0,
            dumpable: 1,
            flags: 0,
        }
    }
}

/// Fixed-size 160-byte native credential view.  No field is a pointer; the
/// four `authority` words are bounded handles (0 when unused).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct NativeCredV1 {
    pub version: u32,
    pub size: u32,
    pub uid: u32,
    pub euid: u32,
    pub suid: u32,
    pub fsuid: u32,
    pub gid: u32,
    pub egid: u32,
    pub sgid: u32,
    pub fsgid: u32,
    pub umask: u32,
    pub ngroups: u32,
    pub flags: u32,
    pub groups: [u32; NGROUPS_MAX],
    pub audit_id: u64,
    pub principal_id: u32,
    pub authority: [u32; 4],
    pub revoke_epoch: u32,
    pub reserved: u32,
}

impl NativeCredV1 {
    pub const fn zeroed() -> Self {
        NativeCredV1 {
            version: 0,
            size: 0,
            uid: 0,
            euid: 0,
            suid: 0,
            fsuid: 0,
            gid: 0,
            egid: 0,
            sgid: 0,
            fsgid: 0,
            umask: 0,
            ngroups: 0,
            flags: 0,
            groups: [0; NGROUPS_MAX],
            audit_id: 0,
            principal_id: 0,
            authority: [0; 4],
            revoke_epoch: 0,
            reserved: 0,
        }
    }
}

const _: () = assert!(core::mem::size_of::<NativeCredV1>() == NATIVE_CRED_SIZE as usize);

static mut PRINCIPALS: [Principal; PRINCIPAL_SLOTS] = [const { Principal::new() }; PRINCIPAL_SLOTS];
static mut PROCS: [ProcessCred; PROC_SLOTS] = [const { ProcessCred::new() }; PROC_SLOTS];
static mut THREADS: [ThreadCred; THREAD_SLOTS] = [const { ThreadCred::new() }; THREAD_SLOTS];
static mut BOOT_PRINCIPAL: u32 = 0;
static mut NEXT_AUDIT_ID: u64 = 1;

fn principal_find(handle: u32) -> Option<(usize, Principal)> {
    let (slot, generation) = split_handle32(handle)?;
    if slot >= PRINCIPAL_SLOTS {
        return None;
    }
    unsafe {
        let p = PRINCIPALS[slot];
        if !p.used || p.generation != generation {
            return None;
        }
        Some((slot, p))
    }
}

fn boot_principal() -> Option<u32> {
    unsafe {
        if BOOT_PRINCIPAL != 0 {
            if principal_find(BOOT_PRINCIPAL).is_some() {
                return Some(BOOT_PRINCIPAL);
            }
        }
        let mut slot = None;
        for i in 0..PRINCIPAL_SLOTS {
            if !PRINCIPALS[i].used {
                slot = Some(i);
                break;
            }
        }
        let slot = slot?;
        let generation = next_generation(PRINCIPALS[slot].generation);
        let audit_id = NEXT_AUDIT_ID;
        NEXT_AUDIT_ID = NEXT_AUDIT_ID.wrapping_add(1).max(1);
        let label = b"boot";
        let mut p = Principal::new();
        p.used = true;
        p.generation = generation;
        p.uid = 0;
        p.gid = 0;
        p.orig_uid = 0;
        p.orig_gid = 0;
        p.ngroups = 0;
        p.audit_id = audit_id;
        p.origin = ORIGIN_BOOT;
        p.label_len = label.len() as u8;
        p.label[..label.len()].copy_from_slice(label);
        p.refs = 1;
        PRINCIPALS[slot] = p;
        BOOT_PRINCIPAL = make_handle32(slot, generation);
        Some(BOOT_PRINCIPAL)
    }
}

/// Allocate a fresh login Principal.  Refcount 1 belongs to the new
/// ProcessCred that will reference it.
fn create_principal(
    uid: u32,
    gid: u32,
    groups: &[u32],
    origin: u8,
    label: &[u8],
) -> Option<u32> {
    let mut slot = None;
    unsafe {
        for i in 0..PRINCIPAL_SLOTS {
            if !PRINCIPALS[i].used {
                slot = Some(i);
                break;
            }
            // A principal with no owners can be reused after its process is
            // gone; the boot principal is exempt (audit identity of the boot).
            let boot = split_handle32(BOOT_PRINCIPAL).map(|v| v.0) == Some(i);
            if PRINCIPALS[i].refs == 0 && !boot {
                PRINCIPALS[i].used = false;
                slot = Some(i);
                break;
            }
        }
        let slot = slot?;
        let generation = next_generation(PRINCIPALS[slot].generation);
        let audit_id = NEXT_AUDIT_ID;
        NEXT_AUDIT_ID = NEXT_AUDIT_ID.wrapping_add(1).max(1);
        let mut p = Principal::new();
        p.used = true;
        p.generation = generation;
        p.uid = uid;
        p.gid = gid;
        p.orig_uid = uid;
        p.orig_gid = gid;
        let n = groups.len().min(NGROUPS_MAX);
        p.groups[..n].copy_from_slice(&groups[..n]);
        p.ngroups = n as u8;
        p.audit_id = audit_id;
        p.origin = origin;
        let ln = label.len().min(p.label.len());
        p.label[..ln].copy_from_slice(&label[..ln]);
        p.label_len = ln as u8;
        p.refs = 1;
        PRINCIPALS[slot] = p;
        Some(make_handle32(slot, generation))
    }
}

fn principal_ref(handle: u32) {
    if let Some((slot, _)) = principal_find(handle) {
        unsafe {
            if PRINCIPALS[slot].refs < u16::MAX {
                PRINCIPALS[slot].refs += 1;
            }
        }
    }
}

fn principal_unref(handle: u32) {
    let Some((slot, _)) = principal_find(handle) else {
        return;
    };
    unsafe {
        let boot = split_handle32(BOOT_PRINCIPAL).map(|v| v.0) == Some(slot);
        if PRINCIPALS[slot].refs > 0 {
            PRINCIPALS[slot].refs -= 1;
        }
        // The boot principal is the audit identity of the boot session; it
        // stays allocated for the lifetime of the boot even with no owners
        // yet (for example between a process exit and the next spawn).
        if PRINCIPALS[slot].refs == 0 && !boot {
            PRINCIPALS[slot].used = false;
            PRINCIPALS[slot].generation = next_generation(PRINCIPALS[slot].generation);
        }
    }
}

fn proc_owner_handle(slot: usize) -> u64 {
    unsafe { make_handle64(slot, PROCS[slot].generation) }
}

fn proc_reclaimable(slot: usize) -> bool {
    unsafe {
        let p = PROCS[slot];
        match sched::task_mut(p.tgid) {
            None => true,
            Some(t) => (*t).group_gen != p.group_gen,
        }
    }
}

/// Exit-time revocation.  Called after the scheduler removes a task from the
/// run queues and before the slot is reused.  Thread rows die with their pid;
/// the ProcessCred row (principal, session ref, authorities) is released only
/// when no live sibling remains in the native thread group.
pub unsafe fn release_task(pid: u32) {
    let Some(t) = sched::task_mut(pid) else {
        return;
    };
    if (*t).abi != 0 {
        return;
    }
    let tgid = (*t).tgid;
    let gen = (*t).group_gen;
    for i in 0..THREAD_SLOTS {
        if THREADS[i].used && THREADS[i].pid == pid && THREADS[i].group_gen == gen {
            THREADS[i].used = false;
            THREADS[i].proc = 0;
        }
    }
    let mut alive = false;
    for i in 0..sched::MAX_TASKS {
        if i as u32 == pid {
            continue;
        }
        if let Some(o) = sched::task_mut(i as u32) {
            if (*o).used != 0
                && (*o).state != sched::TASK_ZOMBIE
                && (*o).tgid == tgid
                && (*o).group_gen == gen
            {
                alive = true;
                break;
            }
        }
    }
    if alive {
        return;
    }
    for slot in 0..PROC_SLOTS {
        if PROCS[slot].used && PROCS[slot].tgid == tgid && PROCS[slot].group_gen == gen {
            release_proc(slot);
        }
    }
}

fn release_proc(slot: usize) {
    let owner = proc_owner_handle(slot);
    unsafe {
        let p = PROCS[slot];
        authority::release_owner(owner);
        if p.session != 0 {
            session::drop_ref(p.session);
        }
        principal_unref(p.principal);
        PROCS[slot].used = false;
        PROCS[slot].session = 0;
    }
}

fn proc_alloc() -> Option<usize> {
    unsafe {
        for i in 0..PROC_SLOTS {
            if !PROCS[i].used {
                return Some(i);
            }
        }
        for i in 0..PROC_SLOTS {
            if proc_reclaimable(i) {
                release_proc(i);
                return Some(i);
            }
        }
    }
    None
}

fn thread_reclaimable(slot: usize) -> bool {
    unsafe {
        let t = THREADS[slot];
        match sched::task_mut(t.pid) {
            None => true,
            Some(task) => (*task).group_gen != t.group_gen,
        }
    }
}

fn thread_alloc() -> Option<usize> {
    unsafe {
        for i in 0..THREAD_SLOTS {
            if !THREADS[i].used {
                return Some(i);
            }
        }
        for i in 0..THREAD_SLOTS {
            if thread_reclaimable(i) {
                THREADS[i].used = false;
                return Some(i);
            }
        }
    }
    None
}

/// Parent ProcessCred row for a freshly spawned native task.  The child's
/// `Task.cred` was already copied by `user::spawn_env`; only the immutable
/// principal, session reference and authorities need explicit inheritance.
unsafe fn parent_proc(t: *mut sched::Task) -> Option<usize> {
    let parent = (*t).parent;
    if parent == 0 {
        return None;
    }
    let pt = sched::task_mut(parent)?;
    if (*pt).used == 0 || (*pt).abi != 0 {
        return None;
    }
    let tgid = (*pt).tgid;
    let gen = (*pt).group_gen;
    for i in 0..PROC_SLOTS {
        if PROCS[i].used && PROCS[i].tgid == tgid && PROCS[i].group_gen == gen {
            return Some(i);
        }
    }
    None
}

unsafe fn attach_proc(t: *mut sched::Task) -> Option<usize> {
    let slot = proc_alloc()?;
    let inherited = parent_proc(t);
    let pr_handle = match inherited {
        Some(ps) => {
            let h = PROCS[ps].principal;
            principal_ref(h);
            h
        }
        None => boot_principal()?,
    };
    let pr = principal_find(pr_handle).map(|v| v.1)?;
    let c = (*t).cred;
    let generation = next_generation(PROCS[slot].generation);
    let owner = make_handle64(slot, generation);
    let root = if c.euid == 0 && inherited.is_none() {
        authority::create_full(owner, pr.audit_id, 1)
    } else {
        None
    };
    let mut p = ProcessCred::new();
    p.used = true;
    p.generation = generation;
    p.tgid = (*t).tgid;
    p.group_gen = (*t).group_gen;
    p.principal = pr_handle;
    p.uid = c.uid;
    p.euid = c.euid;
    p.suid = c.suid;
    p.gid = c.gid;
    p.egid = c.egid;
    p.sgid = c.sgid;
    p.groups = c.groups;
    p.ngroups = c.ngroups;
    p.umask = c.umask;
    p.session = match inherited {
        Some(ps) => {
            let s = PROCS[ps].session;
            // A chained spawn keeps the login session; a stale handle simply
            // leaves the child outside a session instead of wedging attach.
            if s != 0 && session::add_ref(s) { s } else { 0 }
        }
        None => 0,
    };
    p.authority_epoch = 1;
    p.root_authority = root.unwrap_or(0);
    p.cred_generation = 1;
    p.flags = 0;
    PROCS[slot] = p;
    if inherited.is_none() {
        principal_ref(pr_handle);
    }
    if let Some(ps) = inherited {
        let src_owner = proc_owner_handle(ps);
        let src_epoch = PROCS[ps].authority_epoch;
        authority::clone_owned(owner, p.authority_epoch, src_owner, src_epoch);
    }
    audit::append(
        (*t).id,
        c.euid,
        pr.audit_id,
        audit::KIND_CRED_ATTACH,
        0,
        [generation, pr_handle, slot as u32, 0],
    );
    Some(slot)
}

unsafe fn attach_thread(t: *mut sched::Task, proc_handle: u64) -> Option<usize> {
    let slot = thread_alloc()?;
    let c = (*t).cred;
    let generation = next_generation(THREADS[slot].generation);
    let mut tc = ThreadCred::new();
    tc.used = true;
    tc.generation = generation;
    tc.pid = (*t).id;
    tc.group_gen = (*t).group_gen;
    tc.proc = proc_handle;
    tc.fsuid = c.fsuid;
    tc.fsgid = c.fsgid;
    tc.caps_lo = 0;
    tc.caps_hi = 0;
    tc.nnp = (*t).nnp;
    tc.dumpable = (*t).dumpable;
    THREADS[slot] = tc;
    Some(slot)
}

/// Snapshot of a native task's credential objects.  The process and thread
/// rows are addressed by `(tgid, group_gen)`/`(pid, group_gen)`, not by a
/// kernel pointer.
#[derive(Clone, Copy)]
pub struct Attached {
    pub proc: u64,
    pub thread: u64,
    pub pcred: ProcessCred,
    pub tcred: ThreadCred,
    pub principal: Principal,
}

pub fn attach_current() -> Option<Attached> {
    unsafe {
        let t = sched::current();
        if t.is_null() || (*t).user == 0 || (*t).abi != 0 {
            return None;
        }
        let tgid = (*t).tgid;
        let group_gen = (*t).group_gen;
        let pid = (*t).id;
        let mut proc_slot = None;
        for i in 0..PROC_SLOTS {
            if PROCS[i].used && PROCS[i].tgid == tgid && PROCS[i].group_gen == group_gen {
                proc_slot = Some(i);
                break;
            }
        }
        let proc_slot = match proc_slot {
            Some(i) => i,
            None => attach_proc(t)?,
        };
        let proc_handle = proc_owner_handle(proc_slot);
        let mut thread_slot = None;
        for i in 0..THREAD_SLOTS {
            if THREADS[i].used && THREADS[i].pid == pid && THREADS[i].group_gen == group_gen {
                thread_slot = Some(i);
                break;
            }
        }
        let thread_slot = match thread_slot {
            Some(i) => {
                THREADS[i].proc = proc_handle;
                i
            }
            None => attach_thread(t, proc_handle)?,
        };
        let pcred = PROCS[proc_slot];
        let tcred = THREADS[thread_slot];
        let principal = principal_find(pcred.principal).map(|v| v.1)?;
        Some(Attached {
            proc: make_handle64(proc_slot, pcred.generation),
            thread: make_handle64(thread_slot, tcred.generation),
            pcred,
            tcred,
            principal,
        })
    }
}

/// Audit identity of another native task, for `SYS_PEERCRED`.  Returns
/// `None` when that process has never attached a ProcessCred (it never used
/// the native credential ABI) or is not a native ring-3 task.  The caller
/// must not treat a missing principal as the peer's identity.
pub fn identity_for_pid(pid: u32) -> Option<(u64, u32)> {
    unsafe {
        let t = sched::task_mut(pid)?;
        if (*t).used == 0 || (*t).abi != 0 {
            return None;
        }
        let tgid = (*t).tgid;
        let gen = (*t).group_gen;
        for i in 0..PROC_SLOTS {
            let p = PROCS[i];
            if p.used && p.tgid == tgid && p.group_gen == gen {
                let (_, principal) = principal_find(p.principal)?;
                return Some((principal.audit_id, p.principal));
            }
        }
        None
    }
}

pub fn native_get() -> Result<NativeCredV1, i32> {
    let a = attach_current().ok_or(NATIVE_ENOMEM)?;
    let mut out = NativeCredV1::zeroed();
    out.version = NATIVE_CRED_VERSION;
    out.size = NATIVE_CRED_SIZE;
    out.uid = a.pcred.uid;
    out.euid = a.pcred.euid;
    out.suid = a.pcred.suid;
    out.fsuid = a.tcred.fsuid;
    out.gid = a.pcred.gid;
    out.egid = a.pcred.egid;
    out.sgid = a.pcred.sgid;
    out.fsgid = a.tcred.fsgid;
    out.umask = a.pcred.umask as u32;
    out.ngroups = a.pcred.ngroups as u32;
    out.flags = 0;
    out.groups = a.pcred.groups;
    out.audit_id = a.principal.audit_id;
    out.principal_id = a.pcred.principal;
    authority::handles(a.proc, a.pcred.authority_epoch, &mut out.authority);
    out.revoke_epoch = a.pcred.authority_epoch;
    out.reserved = 0;
    Ok(out)
}

fn authority_grants(a: &Attached, handle: u32, right_lo: u32) -> bool {
    if handle == 0 {
        return false;
    }
    authority::validate(handle, a.proc, a.pcred.authority_epoch, right_lo, 0).is_ok()
}

/// Validate and apply a `SYS_CRED SET` request atomically.  A privileged
/// caller is either POSIX `euid == 0` or the holder of a live `SETUID`
/// authority.  Unprivileged callers go through the same `setresuid`/
/// `setresgid` rules as the Linux ABI, so they cannot select an id outside the
/// real/effective/saved triplet.
pub fn native_set(req: &NativeCredV1, authority_handle: u32) -> Result<(), i32> {
    if req.version != NATIVE_CRED_VERSION || req.size != NATIVE_CRED_SIZE {
        return Err(NATIVE_EINVAL);
    }
    if req.flags & !CRED_FLAGS_KNOWN != 0 || req.reserved != 0 {
        return Err(NATIVE_EINVAL);
    }
    let a = attach_current().ok_or(NATIVE_ENOMEM)?;
    if req.principal_id != 0
        && req.principal_id != a.pcred.principal
        && !(req.flags & CRED_SET_PRINCIPAL != 0 && req.principal_id == PRINCIPAL_NEW)
    {
        // A principal is an immutable login identity.  It changes only through
        // the explicit `CRED_SET_PRINCIPAL` path implemented below, which
        // `login` uses after a successful shadow check.
        return Err(NATIVE_EACCES);
    }
    let mut privileged = a.pcred.euid == 0;
    if !privileged && authority_grants(&a, authority_handle, authority::RIGHT_SETUID) {
        privileged = true;
    }
    let mut c = Cred {
        uid: a.pcred.uid,
        euid: a.pcred.euid,
        suid: a.pcred.suid,
        fsuid: a.tcred.fsuid,
        gid: a.pcred.gid,
        egid: a.pcred.egid,
        sgid: a.pcred.sgid,
        fsgid: a.tcred.fsgid,
        groups: a.pcred.groups,
        ngroups: a.pcred.ngroups,
        umask: a.pcred.umask,
    };
    let old_euid = c.euid;
    let mut changed = false;
    if req.flags & CRED_SET_UID != 0 {
        if privileged {
            c.uid = req.uid;
            c.euid = req.euid;
            c.suid = req.suid;
            c.fsuid = req.euid;
        } else {
            setresuid(&mut c, Some(req.uid), Some(req.euid), Some(req.suid))
                .map_err(|_| NATIVE_EACCES)?;
        }
        changed = true;
    }
    if req.flags & CRED_SET_GID != 0 {
        if privileged {
            c.gid = req.gid;
            c.egid = req.egid;
            c.sgid = req.sgid;
            c.fsgid = req.egid;
        } else {
            setresgid(&mut c, Some(req.gid), Some(req.egid), Some(req.sgid))
                .map_err(|_| NATIVE_EACCES)?;
        }
        changed = true;
    }
    if req.flags & CRED_SET_GROUPS != 0 {
        let n = req.ngroups as usize;
        if n > NGROUPS_MAX {
            return Err(NATIVE_EINVAL);
        }
        if privileged {
            // A privileged request may carry ids and groups in one SET; the
            // euid may already have been lowered above, so do not re-check it
            // through `setgroups`' euid==0 rule.
            c.groups = [0; NGROUPS_MAX];
            c.groups[..n].copy_from_slice(&req.groups[..n]);
            c.ngroups = n as u8;
        } else {
            // `setgroups` returns the Linux EINVAL (-22); validate here so
            // the native ABI only ever sees native errno values.
            setgroups(&mut c, &req.groups[..n]).map_err(|_| NATIVE_EINVAL)?;
        }
        changed = true;
    }
    if req.flags & CRED_SET_UMASK != 0 {
        c.umask = (req.umask & 0o777) as u16;
        changed = true;
    }
    // A new login Principal is only meaningful together with the matching
    // ids; the request must carry them.
    let mut new_principal = None;
    if req.flags & CRED_SET_PRINCIPAL != 0 {
        if req.principal_id != PRINCIPAL_NEW {
            return Err(NATIVE_EINVAL);
        }
        if !privileged {
            return Err(NATIVE_EACCES);
        }
        if req.flags & (CRED_SET_UID | CRED_SET_GID) != CRED_SET_UID | CRED_SET_GID {
            return Err(NATIVE_EINVAL);
        }
        let n = (c.ngroups as usize).min(NGROUPS_MAX);
        new_principal = Some(
            create_principal(c.uid, c.gid, &c.groups[..n], ORIGIN_LOGIN, b"login")
                .ok_or(NATIVE_ENOMEM)?,
        );
        changed = true;
    }
    if !changed {
        return Ok(());
    }

    let (pi, _) = split_handle64(a.proc).ok_or(NATIVE_EINVAL)?;
    let (ti, _) = split_handle64(a.thread).ok_or(NATIVE_EINVAL)?;
    let old_principal = unsafe { PROCS[pi].principal };
    unsafe {
        let p = &mut PROCS[pi];
        p.uid = c.uid;
        p.euid = c.euid;
        p.suid = c.suid;
        p.gid = c.gid;
        p.egid = c.egid;
        p.sgid = c.sgid;
        p.groups = c.groups;
        p.ngroups = c.ngroups;
        p.umask = c.umask;
        p.cred_generation = next_generation(p.cred_generation);
        let t = &mut THREADS[ti];
        t.fsuid = c.fsuid;
        t.fsgid = c.fsgid;
        // Process-wide setxid: update every live sibling through the same
        // `cred::commit` fan-out the Linux ABI uses.
        commit(c);
        if let Some(handle) = new_principal {
            // Entering a login identity drops every authority minted by the
            // old (root) principal, including the bootstrap handle.  A new
            // full root authority is created only when the target is root.
            authority::revoke_all(a.proc);
            p.authority_epoch = p.authority_epoch.wrapping_add(1).max(1);
            p.root_authority = 0;
            principal_unref(old_principal);
            p.principal = handle;
            p.flags |= 1; // CRED_FLAG_LOGIN_PRINCIPAL
            if let Some((_, np)) = principal_find(handle) {
                if c.euid == 0 {
                    p.root_authority = authority::create_full(
                        a.proc,
                        np.audit_id,
                        p.authority_epoch,
                    )
                    .unwrap_or(0);
                }
                if p.session != 0 {
                    session::reidentify(
                        p.session,
                        handle,
                        np.audit_id,
                        c.euid,
                        c.egid,
                    );
                }
            }
        }
    }
    // Publish the new identity immediately.  `vdso_tick` only re-anchors the
    // clock; `vdso_refresh` rewrites the uid/gid fields from `Task.cred` and
    // updates the task's cached vDSO identity, so `getuid()` cannot observe a
    // stale value until the next context switch.
    crate::user::vdso_refresh();
    let audit_id = match new_principal.and_then(principal_find) {
        Some((_, np)) => np.audit_id,
        None => a.principal.audit_id,
    };
    audit::append(
        sched::current_pid(),
        c.euid,
        audit_id,
        audit::KIND_CRED_SET,
        req.flags,
        [old_euid, c.euid, privileged as u32, authority_handle],
    );
    Ok(())
}

pub fn native_derive(req: &mut authority::NativeAuthorityV1) -> Result<u32, i32> {
    if req.version != authority::NATIVE_AUTHORITY_VERSION
        || req.size != authority::NATIVE_AUTHORITY_SIZE
    {
        return Err(NATIVE_EINVAL);
    }
    let a = attach_current().ok_or(NATIVE_ENOMEM)?;
    if req.parent > u32::MAX as u64 {
        return Err(NATIVE_EINVAL);
    }
    let parent = req.parent as u32;
    let handle = if parent == 0 {
        if a.pcred.euid != 0 {
            return Err(NATIVE_EACCES);
        }
        authority::bootstrap(a.proc, a.pcred.authority_epoch, a.principal.audit_id, req)?
    } else {
        authority::derive(
            a.proc,
            a.pcred.authority_epoch,
            a.principal.audit_id,
            parent,
            req,
        )?
    };
    if !authority::fill(handle, a.proc, a.pcred.authority_epoch, req) {
        return Err(NATIVE_EACCES);
    }
    audit::append(
        sched::current_pid(),
        a.pcred.euid,
        a.principal.audit_id,
        audit::KIND_CRED_DERIVE,
        0,
        [handle, req.rights_lo, req.scope_kind, parent],
    );
    Ok(handle)
}

/// Revoke authorities owned by the caller.  `handle == 0` or
/// `flags & CRED_REVOKE_ALL` revokes every handle; a specific handle must be
/// owned by the caller.  M1a revocation is process-wide: the epoch advances
/// and every owned authority becomes stale, including children.
pub fn native_revoke(handle: u32, flags: u32) -> Result<u32, i32> {
    if flags & !CRED_REVOKE_ALL != 0 {
        return Err(NATIVE_EINVAL);
    }
    let a = attach_current().ok_or(NATIVE_ENOMEM)?;
    let all = handle == 0 || flags & CRED_REVOKE_ALL != 0;
    if !all && !authority::owned(handle, a.proc) {
        return Err(NATIVE_EACCES);
    }
    let (pi, _) = split_handle64(a.proc).ok_or(NATIVE_EINVAL)?;
    let count = authority::revoke_all(a.proc);
    let old_epoch = a.pcred.authority_epoch;
    let new_epoch;
    unsafe {
        PROCS[pi].root_authority = 0;
        PROCS[pi].authority_epoch = next_generation(PROCS[pi].authority_epoch);
        new_epoch = PROCS[pi].authority_epoch;
    }
    audit::append(
        sched::current_pid(),
        a.pcred.euid,
        a.principal.audit_id,
        audit::KIND_CRED_REVOKE,
        flags,
        [handle, count, old_epoch, new_epoch],
    );
    Ok(count)
}

pub fn native_list(out: &mut [authority::NativeAuthorityV1]) -> Result<usize, i32> {
    let a = attach_current().ok_or(NATIVE_ENOMEM)?;
    let cap = out.len().min(AUTHORITY_LIST_MAX);
    Ok(authority::fill_active(
        a.proc,
        a.pcred.authority_epoch,
        out,
        cap,
    ))
}

fn session_privileged(a: &Attached, authority_handle: u32) -> bool {
    a.pcred.euid == 0
        || authority_grants(a, authority_handle, authority::RIGHT_SESSION_ADMIN)
}

pub fn native_session_join(
    req: &mut session::NativeSessionV1,
    authority_handle: u32,
) -> Result<(), i32> {
    if req.version != session::NATIVE_SESSION_VERSION
        || req.size != session::NATIVE_SESSION_SIZE
    {
        return Err(NATIVE_EINVAL);
    }
    if req.flags & !session::SESSION_FLAGS_KNOWN != 0
        || req.reserved.iter().any(|v| *v != 0)
    {
        return Err(NATIVE_EINVAL);
    }
    let a = attach_current().ok_or(NATIVE_ENOMEM)?;
    if !session_privileged(&a, authority_handle) {
        return Err(NATIVE_EACCES);
    }
    if a.pcred.session != 0 {
        return Err(NATIVE_EEXIST);
    }
    let (pi, _) = split_handle64(a.proc).ok_or(NATIVE_EINVAL)?;
    let handle = if req.id == 0 {
        let h = session::create(
            a.pcred.principal,
            a.principal.audit_id,
            a.pcred.euid,
            a.pcred.egid,
            req.seat,
            req.flags,
            sched::current_pid(),
            req.ttl_ns,
        )
        .ok_or(NATIVE_ENOMEM)?;
        audit::append(
            sched::current_pid(),
            a.pcred.euid,
            a.principal.audit_id,
            audit::KIND_SESSION_CREATE,
            req.flags,
            [h, req.seat, 0, 0],
        );
        h
    } else {
        if req.id > 0xff || req.generation & 0xff00_0000 != 0 {
            return Err(NATIVE_EINVAL);
        }
        let h = (req.generation << 8) | (req.id & 0xff);
        if !session::add_ref(h) {
            return Err(NATIVE_EINVAL);
        }
        audit::append(
            sched::current_pid(),
            a.pcred.euid,
            a.principal.audit_id,
            audit::KIND_SESSION_JOIN,
            req.flags,
            [h, req.seat, 0, 0],
        );
        h
    };
    unsafe {
        PROCS[pi].session = handle;
    }
    if !session::fill(handle, req) {
        unsafe {
            PROCS[pi].session = 0;
        }
        session::drop_ref(handle);
        return Err(NATIVE_EINVAL);
    }
    Ok(())
}

pub fn native_session_leave() -> Result<(), i32> {
    let a = attach_current().ok_or(NATIVE_ENOMEM)?;
    if a.pcred.session == 0 {
        return Err(NATIVE_ENOENT);
    }
    let (pi, _) = split_handle64(a.proc).ok_or(NATIVE_EINVAL)?;
    let handle = a.pcred.session;
    session::drop_ref(handle);
    unsafe {
        PROCS[pi].session = 0;
    }
    audit::append(
        sched::current_pid(),
        a.pcred.euid,
        a.principal.audit_id,
        audit::KIND_SESSION_LEAVE,
        0,
        [handle, 0, 0, 0],
    );
    Ok(())
}

pub fn native_session_get(out: &mut session::NativeSessionV1) -> Result<(), i32> {
    let a = attach_current().ok_or(NATIVE_ENOMEM)?;
    if a.pcred.session == 0 {
        return Err(NATIVE_ENOENT);
    }
    if !session::fill(a.pcred.session, out) {
        // Expired between attach and fill: drop the reference and report the
        // session as gone instead of returning a stale view.
        let (pi, _) = split_handle64(a.proc).ok_or(NATIVE_EINVAL)?;
        session::drop_ref(a.pcred.session);
        unsafe {
            PROCS[pi].session = 0;
        }
        return Err(NATIVE_ENOENT);
    }
    Ok(())
}

/// Append a user audit event.  `kind` must be in the user range; actor fields
/// are stamped from the kernel's credential snapshot.
pub fn native_audit_append(
    req: &mut audit::NativeAuditEventV1,
    authority_handle: u32,
) -> Result<u64, i32> {
    if req.version != audit::NATIVE_AUDIT_VERSION || req.size != audit::NATIVE_AUDIT_SIZE {
        return Err(NATIVE_EINVAL);
    }
    if req.kind < audit::KIND_USER_BASE {
        return Err(NATIVE_EINVAL);
    }
    let a = attach_current().ok_or(NATIVE_ENOMEM)?;
    if a.pcred.euid != 0
        && !authority_grants(&a, authority_handle, authority::RIGHT_AUDIT_WRITE)
    {
        return Err(NATIVE_EACCES);
    }
    Ok(audit::append_user(
        sched::current_pid(),
        a.pcred.euid,
        a.principal.audit_id,
        req,
    ))
}

/// Read buffered audit events starting at `start_seq` (0 = oldest).
pub fn native_audit_read(
    out: &mut [audit::NativeAuditEventV1],
    start_seq: u64,
    authority_handle: u32,
) -> Result<usize, i32> {
    let a = attach_current().ok_or(NATIVE_ENOMEM)?;
    if a.pcred.euid != 0
        && !authority_grants(&a, authority_handle, authority::RIGHT_AUDIT_READ)
    {
        return Err(NATIVE_EACCES);
    }
    Ok(audit::read(start_seq, out))
}
