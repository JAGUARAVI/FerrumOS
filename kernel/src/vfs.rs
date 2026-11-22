//! VFS: initrd files (read-only), a writable tmpfs-like tree, and mounted
//! filesystem instances.
//!
//! Nodes are cached handles.  Memory nodes have `mount_id == 0`; nodes that
//! live on a mounted filesystem carry both the mount index and that
//! filesystem's own object id (`file_id`).  The cache key is therefore
//! `(mount_id, file_id)`, so inode 7 on /disk and inode 7 on /mnt/fs2 are
//! distinct nodes even though their on-disk numbers collide.
//!
//! Path lookup normalizes `.`/`..` once at the VFS boundary and rejects a path
//! that escapes above `/`.  Filesystem drivers only ever see component names,
//! never `..`, so a mounted filesystem cannot be walked above its own root.

use crate::heap;
use crate::mount::{self, Error, FsKind};
use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

pub const MAX_NODES: usize = 1024;
pub const NAME_MAX: usize = 64;
pub const PATH_MAX: usize = 512;
const NO_NODE: u16 = u16::MAX;
const INITRD_MAGIC: u64 = 0x54494E4952524546;

#[repr(C)]
pub struct Node {
    pub used: bool,
    pub is_dir: bool,
    pub writable: bool,
    /// Symbolic link (target bytes are `data[..size]` for memfs, or the
    /// filesystem's symlink payload for mounted nodes).
    pub is_symlink: bool,
    pub parent: u16,
    pub first_child: u16,
    pub next_sibling: u16,
    pub open_refs: u16,
    pub name: [u8; NAME_MAX],
    pub data: *mut u8,
    /// File size in bytes (u64: FFS2 supports files beyond 4 GiB).
    pub size: u64,
    /// Allocated memfs capacity in bytes; 0 for mounted/initrd nodes.
    pub cap: u64,
    /// Permission bits (07777), owner uid and gid.  Type comes from
    /// `is_dir`/`is_symlink`.
    pub mode: u16,
    pub _pad_mode: u16,
    pub uid: u32,
    pub gid: u32,
    /// Memfs hard-link count (0/1 = one name).  Mounted filesystems report
    /// their own count through `stat_info`.
    pub nlink: u16,
    /// Next VFS node used by another name for the same memfs inode; NO_NODE
    /// for a single-link memfs node and for mounted nodes.
    pub link_next: u16,
    /// 0 = in-memory/initrd node, otherwise a mount-table index (1-based).
    pub mount_id: u8,
    pub _pad: u8,
    pub _pad2: u16,
    /// Filesystem-specific object id (FerrumFS inode, FAT directory-entry id).
    pub file_id: u64,
    /// Monotonic slot generation; open-file descriptions pin it so a reused
    /// node index cannot be reached through a stale fd after unlink.
    pub generation: u32,
    /// Unlinked while open: removed from the namespace, freed on last close.
    pub deleted: bool,
    /// 0 = ordinary file/directory, `DEVFS_DIR` = synthetic devtmpfs
    /// directory, otherwise a 1-based devfs device id.
    pub dev: u16,
    /// Memfs timestamps in seconds since the Unix epoch.  Mounted nodes read
    /// authoritative values from their filesystem through `stat_info`; these
    /// fields are only meaningful for `mount_id == 0`.  Reads do not advance
    /// atime (FerrumOS has no relatime policy); create/write/truncate/utimens
    /// do.
    pub atime: u64,
    pub mtime: u64,
    pub ctime: u64,
}

/// Marker in [`Node::dev`] for a devtmpfs directory (`/dev`, `/dev/input`,
/// `/dev/pts`).  Device ids are 1-based so 0 keeps meaning "not a device".
pub const DEVFS_DIR: u16 = u16::MAX;

impl Node {
    pub const fn new() -> Self {
        Node {
            used: false,
            is_dir: false,
            writable: false,
            is_symlink: false,
            parent: NO_NODE,
            first_child: NO_NODE,
            next_sibling: NO_NODE,
            open_refs: 0,
            name: [0; NAME_MAX],
            data: ptr::null_mut(),
            size: 0,
            cap: 0,
            mode: 0,
            _pad_mode: 0,
            uid: 0,
            gid: 0,
            nlink: 0,
            link_next: NO_NODE,
            mount_id: 0,
            _pad: 0,
            _pad2: 0,
            file_id: 0,
            generation: 0,
            deleted: false,
            dev: 0,
            atime: 0,
            mtime: 0,
            ctime: 0,
        }
    }
}

/// The node cache lives on the heap: 1024 `Node`s would otherwise consume
/// ~160 KiB of the kernel's tightly limited `.bss` below the 4 MiB ceiling.
/// `nodes_at!` is a place expression, so `nodes_at![i].field = ...` and
/// `&mut nodes_at![i]` keep working like the old array.
static mut NODES_PTR: *mut Node = core::ptr::null_mut();
static mut INITIALIZED: bool = false;

macro_rules! nodes_at {
    ($i:expr) => {
        (*NODES_PTR.add($i))
    };
}

pub unsafe fn init() -> Result<(), &'static str> {
    mount::init();
    if !mount::initialized() {
        return Err("mount table allocation failed");
    }
    if NODES_PTR.is_null() {
        let bytes = MAX_NODES
            .checked_mul(core::mem::size_of::<Node>())
            .ok_or("node cache too large")?;
        let p = heap::kmalloc(bytes) as *mut Node;
        if p.is_null() {
            return Err("out of memory for node cache");
        }
        for i in 0..MAX_NODES {
            p.add(i).write(Node::new());
        }
        NODES_PTR = p;
    } else {
        for i in 0..MAX_NODES {
            *NODES_PTR.add(i) = Node::new();
        }
    }
    nodes_at![0].used = true;
    nodes_at![0].is_dir = true;
    nodes_at![0].mode = 0o755;
    nodes_at![0].uid = 0;
    nodes_at![0].gid = 0;
    nodes_at![0].name[0] = b'/';
    nodes_at![0].parent = NO_NODE;
    let now = crate::rtc::unix_seconds();
    nodes_at![0].atime = now;
    nodes_at![0].mtime = now;
    nodes_at![0].ctime = now;

    // v2 containers are decompressed once (PMM-backed, retained for the
    // kernel lifetime); plain v1 archives are returned in place.
    let initrd = crate::initrd::image()?;

    if initrd.len() < 24 {
        return Err("initrd too small");
    }
    let magic = u64::from_le_bytes(initrd[0..8].try_into().unwrap());
    if magic != INITRD_MAGIC {
        return Err("bad initrd magic");
    }
    let version = u32::from_le_bytes(initrd[8..12].try_into().unwrap());
    if version != 1 {
        return Err("bad initrd version");
    }
    let count = u32::from_le_bytes(initrd[12..16].try_into().unwrap()) as usize;
    if count > 128 {
        return Err("initrd entry count");
    }
    let table = 24usize;
    if initrd.len() < table + count * 88 {
        return Err("initrd truncated");
    }
    for i in 0..count {
        let off = table + i * 88;
        let name_bytes = &initrd[off..off + 64];
        let name_len = name_bytes.iter().position(|&b| b == 0).unwrap_or(64);
        if name_len == 0 || name_bytes[0] != b'/' {
            return Err("bad initrd path");
        }
        let name = core::str::from_utf8(&name_bytes[..name_len]).map_err(|_| "non-utf8 path")?;
        let data_off = u64::from_le_bytes(initrd[off + 64..off + 72].try_into().unwrap()) as usize;
        let size = u64::from_le_bytes(initrd[off + 72..off + 80].try_into().unwrap()) as usize;
        let mode = u32::from_le_bytes(initrd[off + 80..off + 84].try_into().unwrap());
        if data_off > initrd.len() || size > initrd.len() - data_off {
            return Err("initrd data out of range");
        }
        if mode == 1 {
            let _ = mkdir_p(name)?;
        } else {
            let idx = create_file_p(name)?;
            let n = &mut nodes_at![idx as usize];
            n.data = initrd.as_ptr().add(data_off) as *mut u8;
            n.size = size as u64;
            n.cap = size as u64;
            n.writable = false;
            n.uid = 0;
            n.gid = 0;
            // The initrd only records file/directory in its mode word.  ELF
            // images are executables; everything else is a plain 0644 file.
            let magic_ok = size >= 4
                && !n.data.is_null()
                && n.data.read() == 0x7f
                && n.data.add(1).read() == b'E'
                && n.data.add(2).read() == b'L'
                && n.data.add(3).read() == b'F';
            n.mode = if magic_ok { 0o755 } else { 0o644 };
            if n.parent != NO_NODE {
                nodes_at![n.parent as usize].writable = true;
            }
        }
    }
    // Writable scratch space.  `/tmp` is world-writable with the sticky bit,
    // matching the traditional shared scratch directory.
    let _ = mkdir_p("/tmp");
    if let Some(idx) = lookup("/tmp") {
        nodes_at![idx as usize].mode = 0o1777;
    }
    let _ = mkdir_p("/dev");
    crate::devfs::populate()?;
    let _ = create_file_p("/etc/motd");
    if let Some(idx) = lookup("/etc/motd") {
        // Ensure a default message exists even if the initrd was minimal.
        if nodes_at![idx as usize].size == 0 {
            let msg = b"Welcome to FerrumOS, a monolithic Rust kernel.\n";
            let _ = write_node(idx, msg);
        }
    }
    INITIALIZED = true;
    Ok(())
}

pub fn initialized() -> bool {
    unsafe { INITIALIZED }
}

fn name_of(n: &Node) -> &[u8] {
    let len = n.name.iter().position(|&b| b == 0).unwrap_or(NAME_MAX);
    &n.name[..len]
}

static NODE_GENERATION: AtomicU32 = AtomicU32::new(1);

unsafe fn alloc_node() -> Option<u16> {
    for i in 0..MAX_NODES {
        if !nodes_at![i].used {
            nodes_at![i] = Node::new();
            nodes_at![i].used = true;
            let mut gen = NODE_GENERATION.fetch_add(1, Ordering::Relaxed);
            if gen == 0 {
                gen = NODE_GENERATION.fetch_add(1, Ordering::Relaxed);
            }
            nodes_at![i].generation = gen;
            return Some(i as u16);
        }
    }
    None
}

/// Generation of a live VFS node, or `None` after unlink/teardown.
pub fn node_generation(idx: u16) -> Option<u32> {
    unsafe {
        let n = node(idx)?;
        if n.used { Some(n.generation) } else { None }
    }
}

// ---------------------------------------------------------------------------
// DAC permission helpers
// ---------------------------------------------------------------------------

pub const MAY_READ: u8 = 4;
pub const MAY_WRITE: u8 = 2;
pub const MAY_EXEC: u8 = 1;

const S_ISUID: u16 = 0o4000;
const S_ISGID: u16 = 0o2000;
const S_ISVTX: u16 = 0o1000;

/// Full `st_mode` value for a Node (type plus permission bits).
pub fn node_stat_mode(n: &Node) -> u16 {
    let ty = if n.is_dir {
        0o040000
    } else if n.is_symlink {
        0o120000
    } else {
        0o100000
    };
    ty | (n.mode & 0o7777)
}

fn class_bits(n: &Node, c: &crate::cred::Cred) -> u16 {
    if c.fsuid == n.uid {
        (n.mode >> 6) & 7
    } else if c.in_fs_group(n.gid) {
        (n.mode >> 3) & 7
    } else {
        n.mode & 7
    }
}

/// Linux DAC decision.  Root bypasses read/write and may search any
/// directory, but executing a regular file still needs at least one x bit.
pub fn may_access_node(idx: u16, c: &crate::cred::Cred, want: u8) -> bool {
    let Some(n) = node(idx) else { return false };
    if want & !(MAY_READ | MAY_WRITE | MAY_EXEC) != 0 {
        return false;
    }
    if c.fsuid == 0 {
        if want & MAY_EXEC != 0 && !n.is_dir {
            return n.mode & 0o111 != 0;
        }
        return true;
    }
    class_bits(n, c) & want as u16 == want as u16
}

pub fn check_node_access(idx: u16, want: u8) -> Result<(), Error> {
    let c = crate::cred::current();
    if may_access_node(idx, &c, want) {
        Ok(())
    } else {
        Err(Error::Access)
    }
}

pub fn check_exec(idx: u16) -> Result<(), Error> {
    if is_dir(idx) {
        return Err(Error::Access);
    }
    check_node_access(idx, MAY_EXEC)
}

fn check_search(idx: u16, c: &crate::cred::Cred) -> Result<(), Error> {
    if may_access_node(idx, c, MAY_EXEC) {
        Ok(())
    } else {
        Err(Error::Access)
    }
}

/// Creating/removing an entry needs W+X on its parent directory.
fn check_dir_mutate(idx: u16, c: &crate::cred::Cred) -> Result<(), Error> {
    if may_access_node(idx, c, MAY_WRITE | MAY_EXEC) {
        Ok(())
    } else {
        Err(Error::Access)
    }
}

fn is_sticky(idx: u16) -> bool {
    node(idx).map(|n| n.mode & S_ISVTX != 0).unwrap_or(false)
}

/// Sticky directory rule: root, the directory owner and the victim owner may
/// remove or rename the entry.  Linux reports EPERM for this denial.
fn sticky_allows(dir: u16, victim: u16, c: &crate::cred::Cred) -> bool {
    if !is_sticky(dir) {
        return true;
    }
    if c.euid == 0 {
        return true;
    }
    let duid = node(dir).map(|n| n.uid).unwrap_or(0);
    let huid = node(victim).map(|n| n.uid).unwrap_or(0);
    c.euid == duid || c.euid == huid
}

/// `access(2)` style check using fsuid/fsgid.  `F_OK` is an empty mask.
pub fn check_path_access(path: &str, want: u8) -> Result<(), Error> {
    let idx = lookup_result(path)?;
    if want == 0 {
        return Ok(());
    }
    check_node_access(idx, want)
}

/// Update the cached in-memory node metadata after a successful filesystem
/// write.  Also refreshes any duplicate cache entries for the same object.
unsafe fn cache_set_meta(mount_id: u8, file_id: u64, mode: u16, uid: u32, gid: u32) {
    for i in 0..MAX_NODES {
        if nodes_at![i].used
            && nodes_at![i].mount_id == mount_id
            && nodes_at![i].file_id == file_id
        {
            nodes_at![i].mode = mode & 0o7777;
            nodes_at![i].uid = uid;
            nodes_at![i].gid = gid;
        }
    }
}

fn stat_of(idx: u16) -> Result<crate::mount::StatInfo, Error> {
    stat_info(idx).ok_or(Error::NotFound)
}

/// `chmod` on an already-resolved node.
pub unsafe fn chmod_node(idx: u16, mode: u16) -> Result<(), Error> {
    let c = crate::cred::current();
    let st = stat_of(idx)?;
    if c.euid != 0 && c.euid != st.uid {
        return Err(Error::Perm);
    }
    let mut new_mode = mode & 0o7777;
    // An unprivileged owner cannot leave setgid set for a group it does not
    // belong to; Linux silently strips that bit.
    if c.euid != 0 && new_mode & S_ISGID != 0 && !c.in_fs_group(st.gid) {
        new_mode &= !S_ISGID;
    }
    let n = node(idx).ok_or(Error::NotFound)?;
    if n.mount_id == 0 {
        nodes_at![idx as usize].mode = new_mode;
        mem_group_propagate(idx);
        return Ok(());
    }
    if crate::mount::is_read_only(n.mount_id) {
        return Err(Error::ReadOnly);
    }
    crate::mount::set_meta(n.mount_id, n.file_id, new_mode, st.uid, st.gid)?;
    cache_set_meta(n.mount_id, n.file_id, new_mode, st.uid, st.gid);
    Ok(())
}

pub unsafe fn chmod_path(path: &str, mode: u16) -> Result<(), Error> {
    let idx = lookup_result(path)?;
    chmod_node(idx, mode)
}

/// `fchmodat(..., AT_SYMLINK_NOFOLLOW)`: Linux returns EOPNOTSUPP because a
/// symlink's mode is not changeable.
pub unsafe fn chmod_path_nofollow(path: &str, mode: u16) -> Result<(), Error> {
    let idx = lookup_nofollow_result(path)?;
    if is_symlink(idx) {
        return Err(Error::Unsupported);
    }
    chmod_node(idx, mode)
}

/// `chown` on a resolved node.  `None` means "leave unchanged" (`-1`).
pub unsafe fn chown_node(idx: u16, uid: Option<u32>, gid: Option<u32>) -> Result<(), Error> {
    let c = crate::cred::current();
    let st = stat_of(idx)?;
    if c.euid != 0 {
        if c.euid != st.uid {
            return Err(Error::Perm);
        }
        if let Some(u) = uid {
            if u != st.uid {
                return Err(Error::Perm);
            }
        }
        if let Some(g) = gid {
            if !c.in_group(g) {
                return Err(Error::Perm);
            }
        }
    }
    let new_uid = uid.unwrap_or(st.uid);
    let new_gid = gid.unwrap_or(st.gid);
    // Linux clears setuid/setgid on every ownership change.
    let new_mode = st.mode & 0o7777 & !(S_ISUID | S_ISGID);
    let n = node(idx).ok_or(Error::NotFound)?;
    if n.mount_id == 0 {
        nodes_at![idx as usize].uid = new_uid;
        nodes_at![idx as usize].gid = new_gid;
        nodes_at![idx as usize].mode = new_mode;
        mem_group_propagate(idx);
        return Ok(());
    }
    if crate::mount::is_read_only(n.mount_id) {
        return Err(Error::ReadOnly);
    }
    crate::mount::set_meta(n.mount_id, n.file_id, new_mode, new_uid, new_gid)?;
    cache_set_meta(n.mount_id, n.file_id, new_mode, new_uid, new_gid);
    Ok(())
}

pub unsafe fn chown_path(
    path: &str,
    uid: Option<u32>,
    gid: Option<u32>,
) -> Result<(), Error> {
    let idx = lookup_result(path)?;
    chown_node(idx, uid, gid)
}

/// `lchown` / `fchownat(..., AT_SYMLINK_NOFOLLOW)`: change the link's own
/// ownership without touching its target.
pub unsafe fn chown_path_nofollow(
    path: &str,
    uid: Option<u32>,
    gid: Option<u32>,
) -> Result<(), Error> {
    let idx = lookup_nofollow_result(path)?;
    chown_node(idx, uid, gid)
}

/// Apply one `utimensat`-style timestamp update to an already-resolved node.
///
/// Permission policy mirrors Linux `setattr_prepare`: root bypasses DAC;
/// otherwise an explicit timestamp requires ownership (or, for legacy
/// `utime(2)`, write permission), while `UTIME_NOW`/`UTIME_OMIT` accept the
/// owner or a caller with write permission.  `utime_semantics` selects the
/// legacy rule where write access also permits explicit values.
///
/// FerrumFS1 and FAT32 cannot store all three fields; their `mount::set_times`
/// implementation documents which field is persisted, and `stat` reports the
/// same value for the missing ones.  Symlink timestamps are supported on
/// memfs, FerrumFS1 and FFS2 (the link inode has its own mtime); FAT32 has no
/// symlinks at all.
pub unsafe fn utimens_node(
    idx: u16,
    atime: mount::TimeSpec,
    mtime: mount::TimeSpec,
    utime_semantics: bool,
) -> Result<(), Error> {
    let c = crate::cred::current();
    let st = stat_of(idx)?;
    let n = node(idx).ok_or(Error::NotFound)?;
    if c.euid != 0 {
        let owner = c.euid == st.uid;
        let explicit = atime.is_explicit() || mtime.is_explicit();
        if !owner {
            if explicit && !utime_semantics {
                return Err(Error::Perm);
            }
            if check_node_access(idx, MAY_WRITE).is_err() {
                return Err(Error::Perm);
            }
        }
    }
    if n.dev != 0 {
        // devtmpfs is synthetic and has no backing inode metadata; stat
        // reports zero timestamps, so the update is a permission-checked no-op.
        return Ok(());
    }
    if atime == mount::TimeSpec::Omit && mtime == mount::TimeSpec::Omit {
        // Both UTIME_OMIT: Linux performs no metadata change at all.
        return Ok(());
    }
    if n.mount_id != 0 {
        let mount_id = n.mount_id;
        let file_id = n.file_id;
        mount::set_times(mount_id, file_id, atime, mtime)?;
        // Refresh the cached copy so a deleted-but-open node keeps reporting
        // the last update (the filesystem itself is authoritative while live).
        let now = crate::rtc::unix_seconds();
        if let Some(a) = atime.resolve(now) {
            nodes_at![idx as usize].atime = a;
        }
        if let Some(m) = mtime.resolve(now) {
            nodes_at![idx as usize].mtime = m;
        }
        nodes_at![idx as usize].ctime = now;
        return Ok(());
    }
    // Initrd files point into the read-only embedded image and have no mutable
    // inode metadata; directories and writable memfs files are fine.
    if !n.is_dir && !n.writable {
        return Err(Error::ReadOnly);
    }
    let now = crate::rtc::unix_seconds();
    if let Some(a) = atime.resolve(now) {
        nodes_at![idx as usize].atime = a;
    }
    if let Some(m) = mtime.resolve(now) {
        nodes_at![idx as usize].mtime = m;
    }
    nodes_at![idx as usize].ctime = now;
    mem_group_propagate(idx);
    Ok(())
}

/// `utimensat` on a path.  `nofollow` selects the link itself.
pub unsafe fn utimens_path(
    path: &str,
    atime: mount::TimeSpec,
    mtime: mount::TimeSpec,
    nofollow: bool,
    utime_semantics: bool,
) -> Result<(), Error> {
    let idx = if nofollow {
        lookup_nofollow_result(path)?
    } else {
        lookup_result(path)?
    };
    utimens_node(idx, atime, mtime, utime_semantics)
}

unsafe fn find_child(parent: u16, name: &[u8]) -> Option<u16> {
    if parent as usize >= MAX_NODES {
        return None;
    }
    let mut cur = nodes_at![parent as usize].first_child;
    while cur != NO_NODE {
        let n = &nodes_at![cur as usize];
        if name_of(n) == name {
            return Some(cur);
        }
        cur = n.next_sibling;
    }
    None
}

unsafe fn cache_find(mount_id: u8, file_id: u64) -> Option<u16> {
    if mount_id == 0 {
        return None;
    }
    for i in 0..MAX_NODES {
        let n = &nodes_at![i];
        if n.used && n.mount_id == mount_id && n.file_id == file_id {
            return Some(i as u16);
        }
    }
    None
}

unsafe fn link_child(parent: u16, child: u16) {
    let c = &mut nodes_at![child as usize];
    c.parent = parent;
    c.next_sibling = nodes_at![parent as usize].first_child;
    nodes_at![parent as usize].first_child = child;
}

pub unsafe fn create_node(parent: u16, name: &[u8], is_dir: bool) -> Option<u16> {
    create_node_meta(
        parent,
        name,
        is_dir,
        if is_dir { 0o755 } else { 0o644 },
        0,
        0,
    )
}

pub unsafe fn create_node_meta(
    parent: u16,
    name: &[u8],
    is_dir: bool,
    mode: u16,
    uid: u32,
    gid: u32,
) -> Option<u16> {
    if name.is_empty() || name.len() >= NAME_MAX || parent as usize >= MAX_NODES {
        return None;
    }
    if find_child(parent, name).is_some() {
        return None;
    }
    let idx = alloc_node()?;
    let now = crate::rtc::unix_seconds();
    {
        let n = &mut nodes_at![idx as usize];
        n.is_dir = is_dir;
        n.is_symlink = false;
        n.writable = !is_dir;
        n.mode = mode & 0o7777;
        n.uid = uid;
        n.gid = gid;
        n.nlink = 1;
        n.atime = now;
        n.mtime = now;
        n.ctime = now;
        // Stable identity for `st_ino`; memfs hard links copy this word.
        n.file_id = idx as u64 + 1;
        n.name[..name.len()].copy_from_slice(name);
    }
    link_child(parent, idx);
    Some(idx)
}

/// Mark an existing directory as the root of the synthetic devtmpfs.  Its
/// children are device nodes and may not be created, renamed or unlinked
/// through the ordinary VFS mutation paths.
pub unsafe fn mark_dev_dir(idx: u16) {
    if let Some(n) = node_mut(idx) {
        n.dev = DEVFS_DIR;
        n.writable = false;
    }
}

/// Create a devtmpfs subdirectory without going through the ordinary
/// `mkdir` path (which correctly rejects writes inside `/dev`).
pub unsafe fn create_dev_dir(parent: u16, name: &[u8]) -> Option<u16> {
    if node(parent).map(|n| n.dev == 0).unwrap_or(true) {
        return None;
    }
    let idx = create_node(parent, name, true)?;
    nodes_at![idx as usize].dev = DEVFS_DIR;
    nodes_at![idx as usize].writable = false;
    Some(idx)
}

/// Install one device node in a devtmpfs directory.  `id` is the devfs table
/// index (0-based); `Node::dev` stores it 1-based.
pub unsafe fn create_dev_node(parent: u16, name: &[u8], id: u8) -> Option<u16> {
    if node(parent).map(|n| n.dev == 0).unwrap_or(true) || name.is_empty() {
        return None;
    }
    let idx = create_node(parent, name, false)?;
    nodes_at![idx as usize].dev = id as u16 + 1;
    nodes_at![idx as usize].writable = false;
    Some(idx)
}

/// Device table id for a device node, or `None` for files and devtmpfs
/// directories.
pub fn node_dev_id(idx: u16) -> Option<u8> {
    let n = node(idx)?;
    if n.dev == 0 || n.dev == DEVFS_DIR {
        None
    } else {
        Some((n.dev - 1) as u8)
    }
}

/// True for any node living in the synthetic devtmpfs (including its
/// directories).  The Linux ABI uses this to refuse ordinary file I/O.
pub fn node_is_dev(idx: u16) -> bool {
    node(idx).map(|n| n.dev != 0).unwrap_or(false)
}

/// True for a devtmpfs directory.
pub fn node_is_dev_dir(idx: u16) -> bool {
    node(idx).map(|n| n.dev == DEVFS_DIR).unwrap_or(false)
}

unsafe fn create_fs_node(
    parent: u16,
    mount_id: u8,
    file_id: u64,
    name: &[u8],
    is_dir: bool,
    size: u64,
    writable: bool,
    mode: u16,
    uid: u32,
    gid: u32,
) -> Option<u16> {
    if name.is_empty() {
        return None;
    }
    if let Some(idx) = cache_find(mount_id, file_id) {
        // One VFS node represents one directory entry.  Hard links are
        // distinct names for the same on-disk inode, so only reuse a cached
        // node when this exact parent/name pair still points at it.
        let same_name = nodes_at![idx as usize].parent == parent
            && name_of(&nodes_at![idx as usize]) == name
            && !nodes_at![idx as usize].deleted;
        if same_name {
            let n = &mut nodes_at![idx as usize];
            n.is_dir = is_dir;
            n.is_symlink = mode & 0o170000 == 0o120000;
            n.size = size;
            n.writable = writable;
            // A directory listing does not carry metadata; only overwrite a
            // cached value when this caller has a real mode.
            if mode != 0 {
                n.mode = mode & 0o7777;
                n.uid = uid;
                n.gid = gid;
            }
            return Some(idx);
        }
    }
    let idx = alloc_node()?;
    let now = crate::rtc::unix_seconds();
    let n = &mut nodes_at![idx as usize];
    n.is_dir = is_dir;
    n.is_symlink = mode & 0o170000 == 0o120000;
    n.writable = writable;
    n.mount_id = mount_id;
    n.file_id = file_id;
    n.size = size;
    n.mode = mode & 0o7777;
    n.uid = uid;
    n.gid = gid;
    n.nlink = 1;
    n.atime = now;
    n.mtime = now;
    n.ctime = now;
    let nlen = name.len().min(NAME_MAX - 1);
    n.name[..nlen].copy_from_slice(&name[..nlen]);
    link_child(parent, idx);
    Some(idx)
}

unsafe fn detach_node(idx: u16) {
    if idx as usize >= MAX_NODES || !nodes_at![idx as usize].used || idx == 0 {
        return;
    }
    // POSIX unlink-while-open: keep the node (and memfs data) alive until the
    // last open description closes.  It is already invisible to path lookup
    // once unlinked from its parent.
    if !nodes_at![idx as usize].deleted && nodes_at![idx as usize].open_refs != 0 {
        let parent = nodes_at![idx as usize].parent;
        if parent != NO_NODE && (parent as usize) < MAX_NODES {
            let mut prev = NO_NODE;
            let mut cur = nodes_at![parent as usize].first_child;
            while cur != NO_NODE {
                if cur == idx {
                    if prev == NO_NODE {
                        nodes_at![parent as usize].first_child = nodes_at![cur as usize].next_sibling;
                    } else {
                        nodes_at![prev as usize].next_sibling = nodes_at![cur as usize].next_sibling;
                    }
                    break;
                }
                prev = cur;
                cur = nodes_at![cur as usize].next_sibling;
            }
        }
        nodes_at![idx as usize].parent = NO_NODE;
        nodes_at![idx as usize].next_sibling = NO_NODE;
        nodes_at![idx as usize].deleted = true;
        return;
    }
    let parent = nodes_at![idx as usize].parent;
    if parent != NO_NODE && (parent as usize) < MAX_NODES {
        let mut prev = NO_NODE;
        let mut cur = nodes_at![parent as usize].first_child;
        while cur != NO_NODE {
            if cur == idx {
                if prev == NO_NODE {
                    nodes_at![parent as usize].first_child = nodes_at![cur as usize].next_sibling;
                } else {
                    nodes_at![prev as usize].next_sibling = nodes_at![cur as usize].next_sibling;
                }
                break;
            }
            prev = cur;
            cur = nodes_at![cur as usize].next_sibling;
        }
    }
    if nodes_at![idx as usize].mount_id == 0 {
        let grouped = nodes_at![idx as usize].link_next != NO_NODE;
        if grouped {
            mem_group_remove(idx);
        } else if !nodes_at![idx as usize].is_dir
            && nodes_at![idx as usize].writable
            && !nodes_at![idx as usize].data.is_null()
        {
            heap::kfree(nodes_at![idx as usize].data);
        }
    }
    nodes_at![idx as usize] = Node::new();
}

// ---------------------------------------------------------------------------
// Memfs hard-link groups
//
// A memfs inode with N names has N VFS nodes.  `link_next` forms a circular
// list and `nlink` is N.  Data, size, capacity and metadata are replicated so
// every name continues to work through the existing node fields; mutations
// propagate through `mem_group_propagate`.
// ---------------------------------------------------------------------------

unsafe fn mem_group_remove(idx: u16) {
    let next = nodes_at![idx as usize].link_next;
    if next == NO_NODE || next == idx {
        nodes_at![idx as usize].link_next = NO_NODE;
        return;
    }
    // Relink the ring without `idx` and decrement every survivor.
    let mut cur = next;
    let mut prev = NO_NODE;
    let mut guard = 0u32;
    loop {
        if cur == idx || cur == NO_NODE || guard > MAX_NODES as u32 {
            break;
        }
        prev = cur;
        cur = nodes_at![cur as usize].link_next;
        guard += 1;
    }
    if prev == NO_NODE || cur != idx {
        // Corrupt ring: fall back to a single node rather than loop forever.
        nodes_at![idx as usize].link_next = NO_NODE;
        return;
    }
    nodes_at![prev as usize].link_next = next;
    let survivors = nodes_at![idx as usize].nlink.max(2) - 1;
    let mut cur = next;
    for _ in 0..survivors {
        if cur == idx || cur == NO_NODE {
            break;
        }
        let n = nodes_at![cur as usize].nlink.saturating_sub(1);
        nodes_at![cur as usize].nlink = n.max(1);
        let following = nodes_at![cur as usize].link_next;
        if n <= 1 {
            nodes_at![cur as usize].link_next = NO_NODE;
        }
        cur = following;
    }
    nodes_at![idx as usize].link_next = NO_NODE;
}

/// Copy the mutable payload/metadata of `src` to every other name in its
/// memfs link group.  The old shared buffer must already be accounted for by
/// the caller: this only propagates pointers, never frees.
unsafe fn mem_group_propagate(src: u16) {
    let next = nodes_at![src as usize].link_next;
    if next == NO_NODE || next == src {
        return;
    }
    let data = nodes_at![src as usize].data;
    let size = nodes_at![src as usize].size;
    let cap = nodes_at![src as usize].cap;
    let writable = nodes_at![src as usize].writable;
    let mode = nodes_at![src as usize].mode;
    let uid = nodes_at![src as usize].uid;
    let gid = nodes_at![src as usize].gid;
    let nlink = nodes_at![src as usize].nlink;
    let is_symlink = nodes_at![src as usize].is_symlink;
    let atime = nodes_at![src as usize].atime;
    let mtime = nodes_at![src as usize].mtime;
    let ctime = nodes_at![src as usize].ctime;
    let mut cur = next;
    let mut guard = 0u32;
    while cur != src && cur != NO_NODE && guard <= MAX_NODES as u32 {
        let n = &mut nodes_at![cur as usize];
        n.data = data;
        n.size = size;
        n.cap = cap;
        n.writable = writable;
        n.mode = mode;
        n.uid = uid;
        n.gid = gid;
        n.nlink = nlink;
        n.is_symlink = is_symlink;
        n.atime = atime;
        n.mtime = mtime;
        n.ctime = ctime;
        cur = n.link_next;
        guard += 1;
    }
}

// ---------------------------------------------------------------------------
// Path normalization and mount lookup
// ---------------------------------------------------------------------------

/// Normalize an absolute path into `out` (no trailing slash, no `.`/`..`).
/// A `..` at `/` is rejected instead of silently clamping: callers get
/// `Error::Invalid` rather than reading a file outside the requested tree.
fn normalize_into(path: &str, out: &mut [u8; PATH_MAX]) -> Result<usize, Error> {
    if path.len() > PATH_MAX - 2 {
        return Err(Error::NameTooLong);
    }
    if path.as_bytes().contains(&0) {
        return Err(Error::InvalidName);
    }
    let mut len = 0usize;
    out[0] = b'/';
    len += 1;
    let mut depth = 0u32;
    for comp in path.split('/') {
        if comp.is_empty() || comp == "." {
            continue;
        }
        if comp == ".." {
            if depth == 0 {
                return Err(Error::Invalid);
            }
            // Drop the last component, leaving its leading slash removed.
            while len > 1 && out[len - 1] != b'/' {
                len -= 1;
            }
            if len > 1 {
                len -= 1;
            }
            depth -= 1;
            continue;
        }
        if comp.len() > 255 {
            return Err(Error::NameTooLong);
        }
        if depth >= 63 {
            return Err(Error::Invalid);
        }
        if len > 1 {
            if len >= out.len() {
                return Err(Error::NameTooLong);
            }
            out[len] = b'/';
            len += 1;
        }
        let b = comp.as_bytes();
        if len + b.len() >= out.len() {
            return Err(Error::NameTooLong);
        }
        out[len..len + b.len()].copy_from_slice(b);
        len += b.len();
        depth += 1;
    }
    Ok(len)
}

unsafe fn step_component(cur: u16, comp: &[u8]) -> Result<u16, Error> {
    if cur as usize >= MAX_NODES || !nodes_at![cur as usize].used {
        return Err(Error::NotFound);
    }
    if !nodes_at![cur as usize].is_dir {
        return Err(Error::NotDirectory);
    }
    let m = nodes_at![cur as usize].mount_id;
    if m != 0 {
        let parent_id = nodes_at![cur as usize].file_id;
        let info = mount::lookup(m, parent_id, comp)?;
        let ro = mount::is_read_only(m);
        return create_fs_node(
            cur,
            m,
            info.id,
            info.name_bytes(),
            info.is_dir,
            info.size,
            !ro,
            info.mode,
            info.uid,
            info.gid,
        )
        .ok_or(Error::NoSpace);
    }
    find_child(cur, comp).ok_or(Error::NotFound)
}

fn lookup_norm_cred(norm: &[u8], cred: &crate::cred::Cred) -> Result<u16, Error> {
    let (m, rel) = mount::match_path(norm);
    unsafe {
        let mut cur = if m == 0 {
            0
        } else {
            mount::root_node(m).ok_or(Error::NotMounted)?
        };
        if m != 0 && rel >= norm.len() {
            return Ok(cur);
        }
        if m == 0 && rel >= norm.len() {
            return Ok(0);
        }
        for comp in norm[rel..].split(|&b| b == b'/') {
            if comp.is_empty() {
                continue;
            }
            // Every component is resolved through a directory, so search
            // permission is required on the directory before the next name.
            check_search(cur, cred)?;
            cur = step_component(cur, comp)?;
        }
        Ok(cur)
    }
}

fn lookup_norm(norm: &[u8]) -> Result<u16, Error> {
    lookup_norm_cred(norm, &crate::cred::current())
}

// ---------------------------------------------------------------------------
// Symlink-aware path resolution
//
// The original lookup normalized `.`/`..` textually before touching the
// filesystem.  That is wrong once symlinks exist (`link/..` depends on the
// link target), so public path operations walk one component at a time.
// A symlink expands to its target plus the unconsumed suffix, relative
// targets start at the link's parent directory, and 40 expansions is ELOOP.
// ---------------------------------------------------------------------------

const MAX_SYMLINK_DEPTH: u32 = 40;
const WORK_PATH: usize = PATH_MAX * 2;

fn parent_of_node(idx: u16) -> u16 {
    if idx == 0 {
        return 0;
    }
    match node(idx) {
        Some(n) if n.parent != NO_NODE => n.parent,
        _ => 0,
    }
}

pub fn is_symlink(idx: u16) -> bool {
    node(idx).map(|n| n.is_symlink).unwrap_or(false)
}

fn readlink_node(idx: u16, out: &mut [u8; PATH_MAX]) -> Result<usize, Error> {
    let n = node(idx).ok_or(Error::NotFound)?;
    if !n.is_symlink {
        return Err(Error::Invalid);
    }
    if n.mount_id == 0 {
        let len = n.size as usize;
        if len > out.len() {
            return Err(Error::NameTooLong);
        }
        if len > 0 {
            unsafe {
                ptr::copy_nonoverlapping(n.data, out.as_mut_ptr(), len);
            }
        }
        return Ok(len);
    }
    crate::mount::read_link(n.mount_id, n.file_id, out)
}

/// Walk `path` (absolute) and either return the final node (`want_parent ==
/// false`) or the directory that contains the final component plus its name
/// (`want_parent == true`).  The final component is followed only when
/// `follow_final` says so; intermediate symlinks are always followed.
unsafe fn resolve_walk(
    path: &str,
    follow_final: bool,
    want_parent: bool,
    name_out: &mut [u8; NAME_MAX],
) -> Result<(u16, usize), Error> {
    let bytes = path.as_bytes();
    if bytes.is_empty() {
        return Err(Error::NotFound);
    }
    if bytes[0] != b'/' {
        return Err(Error::Invalid);
    }
    if bytes.len() >= WORK_PATH {
        return Err(Error::NameTooLong);
    }
    let mut buf = [0u8; WORK_PATH];
    let mut next = [0u8; WORK_PATH];
    buf[..bytes.len()].copy_from_slice(bytes);
    let mut len = bytes.len();
    let mut pos = 0usize;
    let mut cur = 0u16;
    let mut depth = 0u32;
    let cred = crate::cred::current();
    loop {
        while pos < len && buf[pos] == b'/' {
            pos += 1;
        }
        if pos >= len {
            if want_parent {
                return Err(Error::Invalid);
            }
            return Ok((cur, 0));
        }
        let start = pos;
        while pos < len && buf[pos] != b'/' {
            pos += 1;
        }
        let comp_start = start;
        let comp_end = pos;
        let mut q = pos;
        while q < len && buf[q] == b'/' {
            q += 1;
        }
        let final_comp = q >= len;
        let comp = &buf[comp_start..comp_end];
        if comp == b"." {
            if final_comp && want_parent {
                return Err(Error::Invalid);
            }
            continue;
        }
        if comp == b".." {
            if final_comp && want_parent {
                return Err(Error::Invalid);
            }
            cur = parent_of_node(cur);
            continue;
        }
        if comp.len() > 255 {
            return Err(Error::NameTooLong);
        }
        check_search(cur, &cred)?;
        if want_parent && final_comp {
            if comp.len() > NAME_MAX {
                return Err(Error::NameTooLong);
            }
            name_out[..comp.len()].copy_from_slice(comp);
            return Ok((cur, comp.len()));
        }
        let idx = match step_component(cur, comp) {
            Ok(i) => i,
            Err(Error::NotFound) => {
                return Err(Error::NotFound);
            }
            Err(e) => return Err(e),
        };
        if is_symlink(idx) && (follow_final || !final_comp) {
            depth += 1;
            if depth > MAX_SYMLINK_DEPTH {
                return Err(Error::Loop);
            }
            let mut target = [0u8; PATH_MAX];
            let tlen = readlink_node(idx, &mut target)?;
            if tlen == 0 {
                return Err(Error::NotFound);
            }
            let rem_start = pos;
            let rem_len = len - rem_start;
            if tlen + rem_len + 1 > WORK_PATH {
                return Err(Error::NameTooLong);
            }
            next[..tlen].copy_from_slice(&target[..tlen]);
            let mut total = tlen;
            if rem_len > 0 {
                next[total] = b'/';
                total += 1;
                next[total..total + rem_len].copy_from_slice(&buf[rem_start..len]);
                total += rem_len;
            }
            cur = if target[0] == b'/' { 0 } else { parent_of_node(idx) };
            buf[..total].copy_from_slice(&next[..total]);
            len = total;
            pos = 0;
            continue;
        }
        if final_comp {
            return Ok((idx, 0));
        }
        cur = idx;
    }
}

/// Resolve a path, following the final symlink (open/stat/execve/chdir).
pub fn lookup_result(path: &str) -> Result<u16, Error> {
    let mut name = [0u8; NAME_MAX];
    unsafe { resolve_walk(path, true, false, &mut name).map(|(idx, _)| idx) }
}

/// Resolve a path but return the final symlink itself when present
/// (`lstat`, `readlink`, `unlink`, `rename` source).
pub fn lookup_nofollow_result(path: &str) -> Result<u16, Error> {
    let mut name = [0u8; NAME_MAX];
    unsafe { resolve_walk(path, false, false, &mut name).map(|(idx, _)| idx) }
}

/// Resolve the parent directory of `path`, following symlinks in every
/// intermediate component but never the final name.  The final component is
/// copied into `name`.
pub unsafe fn resolve_parent(
    path: &str,
    name: &mut [u8; NAME_MAX],
) -> Result<(u16, usize), Error> {
    let (parent, n) = resolve_walk(path, true, true, name)?;
    if n == 0 {
        return Err(Error::Invalid);
    }
    Ok((parent, n))
}

pub unsafe fn lookup(path: &str) -> Option<u16> {
    lookup_result(path).ok()
}

unsafe fn lookup_parent_norm(norm: &[u8]) -> Result<(u16, &[u8]), Error> {
    let pos = match norm.iter().rposition(|&b| b == b'/') {
        Some(p) => p,
        None => return Err(Error::Invalid),
    };
    let name = &norm[pos + 1..];
    if name.is_empty() {
        return Err(Error::Invalid);
    }
    if name.len() > 255 {
        return Err(Error::NameTooLong);
    }
    let parent_path = if pos == 0 { &norm[..1] } else { &norm[..pos] };
    let parent = lookup_norm(parent_path)?;
    if !is_dir(parent) {
        return Err(Error::NotDirectory);
    }
    Ok((parent, name))
}

// ---------------------------------------------------------------------------
// Creation / mutation
// ---------------------------------------------------------------------------

/// Creation metadata: umask-filtered mode, caller ownership, and setgid
/// inheritance from the parent directory.
unsafe fn new_child_meta(parent: u16, is_dir: bool) -> (u16, u32, u32) {
    new_child_meta_mode(parent, is_dir, if is_dir { 0o777 } else { 0o666 })
}

unsafe fn new_child_meta_mode(parent: u16, is_dir: bool, requested: u16) -> (u16, u32, u32) {
    let c = crate::cred::current();
    let (pmode, pgid) = match node(parent) {
        Some(p) => (p.mode, p.gid),
        None => (0o755, c.fsgid),
    };
    let mut mode = c.apply_umask(requested & 0o7777);
    let gid = if pmode & S_ISGID != 0 {
        mode |= if is_dir { S_ISGID } else { 0 };
        pgid
    } else {
        c.fsgid
    };
    (mode, c.fsuid, gid)
}

unsafe fn mkdir_step(cur: u16, comp: &[u8]) -> Result<u16, Error> {
    mkdir_step_mode(cur, comp, 0o777)
}

unsafe fn mkdir_step_mode(cur: u16, comp: &[u8], requested: u16) -> Result<u16, Error> {
    if cur as usize >= MAX_NODES || !nodes_at![cur as usize].used {
        return Err(Error::NotFound);
    }
    if !nodes_at![cur as usize].is_dir {
        return Err(Error::NotDirectory);
    }
    let cred = crate::cred::current();
    check_search(cur, &cred)?;
    if nodes_at![cur as usize].dev != 0 {
        return Err(Error::ReadOnly);
    }
    let m = nodes_at![cur as usize].mount_id;
    if m != 0 {
        let parent_id = nodes_at![cur as usize].file_id;
        match mount::lookup(m, parent_id, comp) {
            Ok(info) => {
                if !info.is_dir {
                    return Err(Error::NotDirectory);
                }
                Ok(create_fs_node(
                    cur,
                    m,
                    info.id,
                    info.name_bytes(),
                    true,
                    info.size,
                    !mount::is_read_only(m),
                    info.mode,
                    info.uid,
                    info.gid,
                )
                .ok_or(Error::NoSpace)?)
            }
            Err(Error::NotFound) => {
                check_dir_mutate(cur, &cred)?;
                let (mode, uid, gid) = new_child_meta_mode(cur, true, requested);
                let id = mount::create_entry(m, parent_id, comp, true, mode, uid, gid)?;
                let ro = mount::is_read_only(m);
                create_fs_node(cur, m, id, comp, true, 0, !ro, mode, uid, gid)
                    .ok_or(Error::NoSpace)
            }
            Err(e) => Err(e),
        }
    } else if let Some(idx) = find_child(cur, comp) {
        if !nodes_at![idx as usize].is_dir {
            return Err(Error::NotDirectory);
        }
        Ok(idx)
    } else {
        check_dir_mutate(cur, &cred)?;
        let (mode, uid, gid) = new_child_meta_mode(cur, true, requested);
        let created = create_node_meta(cur, comp, true, mode, uid, gid).ok_or(Error::NoSpace)?;
        crate::inotify::notify(
            cur,
            crate::inotify::IN_CREATE | crate::inotify::IN_ISDIR,
            0,
            comp,
        );
        Ok(created)
    }
}

pub unsafe fn mkdir_p(path: &str) -> Result<u16, &'static str> {
    let mut buf = [0u8; PATH_MAX];
    let n = normalize_into(path, &mut buf).map_err(|_| "bad path")?;
    let mut cur = 0u16;
    for comp in buf[1..n].split(|&b| b == b'/') {
        if comp.is_empty() {
            continue;
        }
        cur = mkdir_step(cur, comp).map_err(|_| "mkdir failed")?;
    }
    Ok(cur)
}

/// Error-preserving directory creation for syscalls.
pub unsafe fn mkdir_result(path: &str) -> Result<u16, Error> {
    mkdir_result_mode(path, 0o777)
}

/// `mkdir(2)` with the caller's requested mode.  Intermediate components of a
/// multi-level path use the usual 0777 & ~umask default.  Creation walks the
/// parent path recursively, so a symlink in an intermediate component is
/// followed exactly as it would be for open.
pub unsafe fn mkdir_result_mode(path: &str, requested: u16) -> Result<u16, Error> {
    let p = path.trim_end_matches('/');
    if p.is_empty() || p == "/" {
        return Ok(0);
    }
    if let Ok(idx) = lookup_result(p) {
        if is_dir(idx) {
            return Ok(idx);
        }
        return Err(Error::NotDirectory);
    }
    let mut name = [0u8; NAME_MAX];
    let (parent, name_len) = match resolve_parent(p, &mut name) {
        Ok(v) => v,
        Err(Error::NotFound) => {
            // Parent path does not exist yet: create it first (mkdir -p is
            // the documented shell/VFS behaviour) and resolve again.
            let pos = p.rfind('/').ok_or(Error::Invalid)?;
            let parent_path = if pos == 0 { "/" } else { &p[..pos] };
            mkdir_result_mode(parent_path, 0o777)?;
            resolve_parent(p, &mut name)?
        }
        Err(e) => return Err(e),
    };
    mkdir_one(parent, &name[..name_len], requested)
}

unsafe fn mkdir_one(parent: u16, name: &[u8], requested: u16) -> Result<u16, Error> {
    if let Ok(idx) = step_component(parent, name) {
        if is_dir(idx) {
            return Ok(idx);
        }
        if is_symlink(idx) {
            return Err(Error::Exists);
        }
        return Err(Error::NotDirectory);
    }
    let cred = crate::cred::current();
    check_dir_mutate(parent, &cred)?;
    let (mode, uid, gid) = new_child_meta_mode(parent, true, requested);
    let m = nodes_at![parent as usize].mount_id;
    if m != 0 {
        let id = mount::create_entry(
            m,
            nodes_at![parent as usize].file_id,
            name,
            true,
            mode,
            uid,
            gid,
        )?;
        let ro = mount::is_read_only(m);
        create_fs_node(parent, m, id, name, true, 0, !ro, mode, uid, gid)
            .ok_or(Error::NoSpace)
    } else {
        let created = create_node_meta(parent, name, true, mode, uid, gid)
            .ok_or(Error::NoSpace)?;
        crate::inotify::notify(
            parent,
            crate::inotify::IN_CREATE | crate::inotify::IN_ISDIR,
            0,
            name,
        );
        Ok(created)
    }
}

pub unsafe fn create_file_p(path: &str) -> Result<u16, &'static str> {
    create_file_result(path).map_err(|_| "create failed")
}

pub unsafe fn create_file_result(path: &str) -> Result<u16, Error> {
    create_file_mode_result(path, 0o666)
}

/// `open(O_CREAT)` with the caller's requested mode, filtered by umask.
pub unsafe fn create_file_mode_result(path: &str, requested: u16) -> Result<u16, Error> {
    match lookup_nofollow_result(path) {
        Ok(idx) => {
            if is_dir(idx) {
                return Err(Error::IsDirectory);
            }
            if is_symlink(idx) {
                // Follow a live link to its target.  A dangling link is not
                // replaced by O_CREAT here; open reports ENOENT.
                let target = lookup_result(path)?;
                if is_dir(target) {
                    return Err(Error::IsDirectory);
                }
                return Ok(target);
            }
            return Ok(idx);
        }
        Err(Error::NotFound) => {}
        Err(e) => return Err(e),
    }
    let mut name = [0u8; NAME_MAX];
    let (parent, name_len) = resolve_parent(path, &mut name)?;
    let name = &name[..name_len];
    let cred = crate::cred::current();
    check_dir_mutate(parent, &cred)?;
    let (mode, uid, gid) = new_child_meta_mode(parent, false, requested);
    if nodes_at![parent as usize].dev != 0 {
        return Err(Error::ReadOnly);
    }
    let m = nodes_at![parent as usize].mount_id;
    if m != 0 {
        let id = mount::create_entry(m, nodes_at![parent as usize].file_id, &name, false, mode, uid, gid)?;
        let ro = mount::is_read_only(m);
        let node = create_fs_node(parent, m, id, &name, false, 0, !ro, mode, uid, gid)
            .ok_or(Error::NoSpace)?;
        crate::inotify::notify(parent, crate::inotify::IN_CREATE, 0, &name);
        Ok(node)
    } else {
        let node = create_node_meta(parent, &name, false, mode, uid, gid)
            .ok_or(Error::NoSpace)?;
        crate::inotify::notify(parent, crate::inotify::IN_CREATE, 0, &name);
        Ok(node)
    }
}

/// Create a symbolic link at `linkpath`.  `target` is stored verbatim and is
/// resolved later; it may be relative or absolute and may dangle.
pub unsafe fn symlink_result(target: &str, linkpath: &str) -> Result<u16, Error> {
    let tb = target.as_bytes();
    if tb.len() >= PATH_MAX {
        return Err(Error::NameTooLong);
    }
    if tb.contains(&0) {
        return Err(Error::InvalidName);
    }
    match lookup_nofollow_result(linkpath) {
        Ok(_) => return Err(Error::Exists),
        Err(Error::NotFound) => {}
        Err(e) => return Err(e),
    }
    let mut name = [0u8; NAME_MAX];
    let (parent, name_len) = resolve_parent(linkpath, &mut name)?;
    let name = &name[..name_len];
    let cred = crate::cred::current();
    check_dir_mutate(parent, &cred)?;
    // Linux symlink mode is 0777 and is not filtered by umask.  The owner and
    // group still follow the caller and the parent setgid rule.
    let (_, uid, gid) = new_child_meta_mode(parent, false, 0o777);
    let mode = 0o777;
    let m = nodes_at![parent as usize].mount_id;
    let idx = if m != 0 {
        let id = mount::create_symlink(
            m,
            nodes_at![parent as usize].file_id,
            &name,
            tb,
            mode,
            uid,
            gid,
        )?;
        let ro = mount::is_read_only(m);
        create_fs_node(parent, m, id, &name, false, tb.len() as u64, !ro, 0o120777, uid, gid)
            .ok_or(Error::NoSpace)?
    } else {
        let idx = create_node_meta(parent, &name, false, mode, uid, gid)
            .ok_or(Error::NoSpace)?;
        let n = &mut nodes_at![idx as usize];
        n.is_symlink = true;
        n.writable = true;
        n.mode = mode;
        n.size = tb.len() as u64;
        if !tb.is_empty() {
            let buf = heap::kmalloc(tb.len());
            if buf.is_null() {
                detach_node(idx);
                return Err(Error::NoSpace);
            }
            ptr::copy_nonoverlapping(tb.as_ptr(), buf, tb.len());
            nodes_at![idx as usize].data = buf;
            nodes_at![idx as usize].cap = tb.len() as u64;
        }
        idx
    };
    crate::inotify::notify(parent, crate::inotify::IN_CREATE, 0, &name);
    Ok(idx)
}

/// `link(2)`/`linkat(2)`.  `follow` mirrors AT_SYMLINK_FOLLOW: without it a
/// link to a symlink takes the symlink inode itself, not its target.
pub unsafe fn hard_link_result(
    oldpath: &str,
    newpath: &str,
    follow: bool,
) -> Result<(), Error> {
    let src = if follow {
        lookup_result(oldpath)?
    } else {
        lookup_nofollow_result(oldpath)?
    };
    if src == 0 {
        return Err(Error::Busy);
    }
    if is_dir(src) {
        return Err(Error::Perm);
    }
    match lookup_nofollow_result(newpath) {
        Ok(_) => return Err(Error::Exists),
        Err(Error::NotFound) => {}
        Err(e) => return Err(e),
    }
    let mut name = [0u8; NAME_MAX];
    let (parent, name_len) = resolve_parent(newpath, &mut name)?;
    let name = &name[..name_len];
    let cred = crate::cred::current();
    check_dir_mutate(parent, &cred)?;
    let sm = nodes_at![src as usize].mount_id;
    let dm = nodes_at![parent as usize].mount_id;
    if sm != dm {
        return Err(Error::CrossDevice);
    }
    if sm != 0 {
        mount::hard_link(sm, nodes_at![src as usize].file_id, nodes_at![parent as usize].file_id, &name)?;
        let st = stat_info(src).ok_or(Error::NotFound)?;
        let ro = mount::is_read_only(sm);
        create_fs_node(
            parent,
            sm,
            st.id,
            &name,
            false,
            st.size,
            !ro,
            st.mode,
            st.uid,
            st.gid,
        )
        .ok_or(Error::NoSpace)?;
        crate::inotify::notify(parent, crate::inotify::IN_CREATE, 0, &name);
        return Ok(());
    }
    if nodes_at![src as usize].deleted || !nodes_at![src as usize].used {
        return Err(Error::NotFound);
    }
    let is_symlink = nodes_at![src as usize].is_symlink;
    let mode = nodes_at![src as usize].mode;
    let uid = nodes_at![src as usize].uid;
    let gid = nodes_at![src as usize].gid;
    let data = nodes_at![src as usize].data;
    let size = nodes_at![src as usize].size;
    let cap = nodes_at![src as usize].cap;
    let writable = nodes_at![src as usize].writable;
    let src_id = nodes_at![src as usize].file_id.max(src as u64 + 1);
    let idx = create_node_meta(parent, &name, false, mode, uid, gid)
        .ok_or(Error::NoSpace)?;
    {
        let n = &mut nodes_at![idx as usize];
        n.is_symlink = is_symlink;
        n.data = data;
        n.size = size;
        n.cap = cap;
        n.writable = writable;
        n.file_id = src_id;
    }
    let old_nlink = nodes_at![src as usize].nlink.max(1);
    let new_nlink = old_nlink.saturating_add(1);
    if nodes_at![src as usize].link_next == NO_NODE {
        nodes_at![src as usize].link_next = idx;
        nodes_at![idx as usize].link_next = src;
        nodes_at![src as usize].nlink = new_nlink;
        nodes_at![idx as usize].nlink = new_nlink;
    } else {
        // Insert after the source in the existing ring.
        let next = nodes_at![src as usize].link_next;
        nodes_at![idx as usize].link_next = next;
        nodes_at![src as usize].link_next = idx;
        let mut cur = src;
        let mut guard = 0u32;
        loop {
            nodes_at![cur as usize].nlink = new_nlink;
            cur = nodes_at![cur as usize].link_next;
            guard += 1;
            if cur == src || cur == NO_NODE || guard > MAX_NODES as u32 {
                break;
            }
        }
    }
    crate::inotify::notify(parent, crate::inotify::IN_CREATE, 0, &name);
    Ok(())
}

/// Read a symlink target.  `readlink(2)` returns the bytes without NUL and
/// truncates to the caller's buffer rather than failing.
pub fn readlink_result(idx: u16, out: &mut [u8]) -> Result<usize, Error> {
    if !is_symlink(idx) {
        return Err(Error::Invalid);
    }
    let mut target = [0u8; PATH_MAX];
    let n = readlink_node(idx, &mut target)?;
    let take = n.min(out.len());
    out[..take].copy_from_slice(&target[..take]);
    Ok(take)
}

pub unsafe fn write_node(idx: u16, data: &[u8]) -> Result<(), &'static str> {
    write_node_result(idx, data).map_err(|_| "write failed")
}unsafe fn notify_modify(idx: u16) {
    crate::inotify::notify(idx, crate::inotify::IN_MODIFY, 0, b"");
    let parent = nodes_at![idx as usize].parent;
    if parent != NO_NODE && (parent as usize) < MAX_NODES {
        let mut name = [0u8; NAME_MAX];
        let n = name_of(&nodes_at![idx as usize]).len();
        name[..n].copy_from_slice(&name_of(&nodes_at![idx as usize])[..n]);
        crate::inotify::notify(parent, crate::inotify::IN_MODIFY, 0, &name[..n]);
    }
}

/// Data change on a memfs inode: mtime and ctime advance.  atime is left for
/// explicit `utimensat`/create; FerrumOS does not implement read-atime updates.
unsafe fn stamp_memfs_write(idx: u16) {
    let now = crate::rtc::unix_seconds();
    nodes_at![idx as usize].mtime = now;
    nodes_at![idx as usize].ctime = now;
    mem_group_propagate(idx);
}

pub unsafe fn write_node_result(idx: u16, data: &[u8]) -> Result<(), Error> {
    if idx as usize >= MAX_NODES || !nodes_at![idx as usize].used {
        return Err(Error::NotFound);
    }
    check_node_access(idx, MAY_WRITE)?;
    {
        let n = &nodes_at![idx as usize];
        if n.is_dir {
            return Err(Error::IsDirectory);
        }
        if n.dev != 0 {
            return Err(Error::NoDevice);
        }
        if n.mount_id != 0 {
            let m = n.mount_id;
            mount::write_file(m, n.file_id, data)?;
            nodes_at![idx as usize].size = data.len() as u64;
            notify_modify(idx);
            return Ok(());
        }
    }
    let old_size = nodes_at![idx as usize].size as usize;
    let old_cap = nodes_at![idx as usize].cap as usize;
    if data.len() > old_cap || !nodes_at![idx as usize].writable {
        // Copy-on-write for initrd files, reallocation for writable files.
        let mut new_cap = data.len().max(256);
        new_cap = new_cap.next_power_of_two();
        let new_buf = heap::kmalloc(new_cap);
        if new_buf.is_null() {
            return Err(Error::NoSpace);
        }
        if !nodes_at![idx as usize].data.is_null() && old_size > 0 {
            ptr::copy_nonoverlapping(nodes_at![idx as usize].data, new_buf, old_size.min(data.len()));
        }
        if nodes_at![idx as usize].writable && !nodes_at![idx as usize].data.is_null() {
            heap::kfree(nodes_at![idx as usize].data);
        }
        nodes_at![idx as usize].data = new_buf;
        nodes_at![idx as usize].cap = new_cap as u64;
        nodes_at![idx as usize].writable = true;
    }
    if !data.is_empty() {
        ptr::copy_nonoverlapping(data.as_ptr(), nodes_at![idx as usize].data, data.len());
    }
    nodes_at![idx as usize].size = data.len() as u64;
    stamp_memfs_write(idx);
    notify_modify(idx);
    Ok(())
}

pub unsafe fn write_node_at_result(
    idx: u16,
    offset: u64,
    data: &[u8],
) -> Result<(), Error> {
    if idx as usize >= MAX_NODES || !nodes_at![idx as usize].used {
        return Err(Error::NotFound);
    }
    check_node_access(idx, MAY_WRITE)?;
    let (is_dir, dev, mount_id, file_id, old_size, old_cap, writable, data_ptr) = {
        let n = &nodes_at![idx as usize];
        (n.is_dir, n.dev, n.mount_id, n.file_id,
         n.size as usize, n.cap as usize, n.writable, n.data)
    };
    if is_dir {
        return Err(Error::IsDirectory);
    }
    if dev != 0 {
        return Err(Error::NoDevice);
    }
    let end = offset
        .checked_add(data.len() as u64)
        .ok_or(Error::TooLarge)?;
    // FerrumFS1/FAT32 have no partial-write primitive.  Read-modify-replace
    // the whole file through the normal COW/permission path.  Bounded by the
    // same 256 MiB native file cap as ftruncate.
    if mount_id != 0 && !mount::supports_write_at(mount_id) {
        if offset > u32::MAX as u64 || end > 256 * 1024 * 1024 {
            return Err(Error::TooLarge);
        }
        let old_size = mount::stat(mount_id, file_id)?.size as usize;
        let new_size = core::cmp::max(old_size, end as usize);
        let mut buf = alloc::vec::Vec::new();
        if buf.try_reserve_exact(new_size).is_err() {
            return Err(Error::NoSpace);
        }
        buf.resize(new_size, 0);
        let mut got = 0usize;
        while got < old_size {
            match read_at_result(idx, got as u64, &mut buf[got..old_size]) {
                Ok(0) => break,
                Ok(k) => got += k,
                Err(e) => return Err(e),
            }
        }
        if !data.is_empty() {
            core::ptr::copy_nonoverlapping(
                data.as_ptr(),
                buf.as_mut_ptr().add(offset as usize),
                data.len(),
            );
        }
        return write_node_result(idx, &buf);
    }
    if mount_id == 0 {
        // Memfs/initrd: grow the heap buffer, preserve the prefix and
        // zero-fill a hole between the old end and the write offset.
        if end > 64 * 1024 * 1024 {
            return Err(Error::TooLarge);
        }
        let need = end as usize;
        let mut buf = data_ptr;
        let mut cap = old_cap;
        if need > cap || !writable {
            let new_cap = need.max(256).next_power_of_two();
            let new_buf = heap::kmalloc(new_cap);
            if new_buf.is_null() {
                return Err(Error::NoSpace);
            }
            if old_size > 0 && !buf.is_null() {
                ptr::copy_nonoverlapping(buf, new_buf, old_size);
            }
            if need > old_size {
                ptr::write_bytes(new_buf.add(old_size), 0, need - old_size);
            }
            if writable && !buf.is_null() {
                heap::kfree(buf);
            }
            buf = new_buf;
            cap = new_cap;
        }
        if !data.is_empty() {
            ptr::copy_nonoverlapping(
                data.as_ptr(),
                buf.add(offset as usize),
                data.len(),
            );
        }
        let n = &mut nodes_at![idx as usize];
        n.data = buf;
        n.cap = cap as u64;
        n.writable = true;
        n.size = core::cmp::max(old_size, need) as u64;
        stamp_memfs_write(idx);
        notify_modify(idx);
        return Ok(());
    }
    let old_size = mount::stat(mount_id, file_id)?.size as u64;
    mount::write_file_at(mount_id, file_id, offset, data)?;
    nodes_at![idx as usize].size = core::cmp::max(old_size, end);
    notify_modify(idx);
    Ok(())
}

pub unsafe fn truncate_node_result(idx: u16, size: u64) -> Result<(), Error> {
    if idx as usize >= MAX_NODES || !nodes_at![idx as usize].used {
        return Err(Error::NotFound);
    }
    check_node_access(idx, MAY_WRITE)?;
    let (is_dir, dev, mount_id, file_id, old_size, old_cap, writable, data_ptr) = {
        let n = &nodes_at![idx as usize];
        (n.is_dir, n.dev, n.mount_id, n.file_id,
         n.size as usize, n.cap as usize, n.writable, n.data)
    };
    if is_dir {
        return Err(Error::IsDirectory);
    }
    if dev != 0 {
        return Err(Error::NoDevice);
    }
    if mount_id == 0 {
        if size > 64 * 1024 * 1024 {
            return Err(Error::TooLarge);
        }
        let new_size = size as usize;
        if new_size == old_size {
            return Ok(());
        }
        let mut buf = data_ptr;
        let mut cap = old_cap;
        if new_size > old_size {
            if new_size > cap || !writable {
                let new_cap = new_size.max(256).next_power_of_two();
                let new_buf = heap::kmalloc(new_cap);
                if new_buf.is_null() {
                    return Err(Error::NoSpace);
                }
                if old_size > 0 && !buf.is_null() {
                    ptr::copy_nonoverlapping(buf, new_buf, old_size);
                }
                ptr::write_bytes(new_buf.add(old_size), 0, new_size - old_size);
                if writable && !buf.is_null() {
                    heap::kfree(buf);
                }
                buf = new_buf;
                cap = new_cap;
            } else {
                ptr::write_bytes(buf.add(old_size), 0, new_size - old_size);
            }
        }
        let n = &mut nodes_at![idx as usize];
        n.data = buf;
        n.cap = cap as u64;
        n.writable = true;
        n.size = new_size as u64;
        stamp_memfs_write(idx);
        notify_modify(idx);
        return Ok(());
    }
    if !mount::supports_write_at(mount_id) {
        if size > 256 * 1024 * 1024 {
            return Err(Error::TooLarge);
        }
        let old_size = mount::stat(mount_id, file_id)?.size as usize;
        let new_size = size as usize;
        let mut buf = alloc::vec::Vec::new();
        if buf.try_reserve_exact(new_size).is_err() {
            return Err(Error::NoSpace);
        }
        buf.resize(new_size, 0);
        let keep = core::cmp::min(old_size, new_size);
        let mut got = 0usize;
        while got < keep {
            match read_at_result(idx, got as u64, &mut buf[got..keep]) {
                Ok(0) => break,
                Ok(k) => got += k,
                Err(e) => return Err(e),
            }
        }
        return write_node_result(idx, &buf);
    }
    mount::truncate_file(mount_id, file_id, size)?;
    nodes_at![idx as usize].size = size;
    notify_modify(idx);
    Ok(())
}

pub unsafe fn unlink(path: &str) -> Result<(), &'static str> {
    unlink_result(path).map_err(|_| "unlink failed")
}

pub unsafe fn unlink_result(path: &str) -> Result<(), Error> {
    let mut name = [0u8; NAME_MAX];
    let (parent, name_len) = resolve_parent(path, &mut name)?;
    let name = &name[..name_len];
    let idx = step_component(parent, name)?;
    if idx == 0 {
        return Err(Error::Busy);
    }
    let cred = crate::cred::current();
    check_dir_mutate(parent, &cred)?;
    if !sticky_allows(parent, idx, &cred) {
        return Err(Error::Perm);
    }
    if nodes_at![idx as usize].dev != 0 {
        return Err(Error::ReadOnly);
    }
    let m = nodes_at![idx as usize].mount_id;
    if m != 0 {
        if mount::root_node(m) == Some(idx) {
            return Err(Error::Busy);
        }
        let pm = nodes_at![parent as usize].mount_id;
        if pm != m {
            return Err(Error::Invalid);
        }
        mount::remove_entry(m, nodes_at![parent as usize].file_id, &name)?;
        let mut mask = crate::inotify::IN_DELETE;
        if nodes_at![idx as usize].is_dir {
            mask |= crate::inotify::IN_ISDIR;
        }
        crate::inotify::notify(parent, mask, 0, &name);
        crate::inotify::delete_node(idx);
        detach_node(idx);
        return Ok(());
    }
    if nodes_at![idx as usize].is_dir && nodes_at![idx as usize].first_child != NO_NODE {
        return Err(Error::NotEmpty);
    }
    let mut mask = crate::inotify::IN_DELETE;
    if nodes_at![idx as usize].is_dir {
        mask |= crate::inotify::IN_ISDIR;
    }
    crate::inotify::notify(parent, mask, 0, &name);
    crate::inotify::delete_node(idx);
    detach_node(idx);
    Ok(())
}

/// Rename or move `old` to `new` on one filesystem.  Existing files at the
/// destination are replaced; directories are not replaced.  The VFS node
/// cache is updated so an open node remains valid across the rename.
pub unsafe fn rename_result(old: &str, new: &str) -> Result<(), Error> {
    let mut sname = [0u8; NAME_MAX];
    let mut dname = [0u8; NAME_MAX];
    let (sp, sname_len) = resolve_parent(old, &mut sname)?;
    let (dp, dname_len) = resolve_parent(new, &mut dname)?;
    let sname = &sname[..sname_len];
    let dname = &dname[..dname_len];
    let idx = step_component(sp, sname)?;
    if idx == 0 {
        return Err(Error::Busy);
    }
    if nodes_at![idx as usize].dev != 0 {
        return Err(Error::ReadOnly);
    }
    if dname.len() >= NAME_MAX {
        return Err(Error::NameTooLong);
    }
    if nodes_at![sp as usize].dev != 0 || nodes_at![dp as usize].dev != 0 {
        return Err(Error::ReadOnly);
    }
    let sm = nodes_at![sp as usize].mount_id;
    let dm = nodes_at![dp as usize].mount_id;
    if sm != dm {
        return Err(Error::CrossDevice);
    }
    let cred = crate::cred::current();
    check_dir_mutate(sp, &cred)?;
    check_dir_mutate(dp, &cred)?;
    if !sticky_allows(sp, idx, &cred) {
        return Err(Error::Perm);
    }
    if let Ok(dst) = step_component(dp, dname) {
        if dst != idx && !sticky_allows(dp, dst, &cred) {
            return Err(Error::Perm);
        }
    }
    if sm == 0 {
        // Memfs/initrd tree: only same-directory renames are supported.
        if sp != dp {
            return Err(Error::Unsupported);
        }
        if let Some(dst) = find_child(dp, dname) {
            if dst != idx {
                return Err(Error::Exists);
            }
        }
        let cookie = crate::inotify::next_cookie();
        crate::inotify::notify(sp, crate::inotify::IN_MOVED_FROM, cookie, sname);
        let n = &mut nodes_at![idx as usize];
        n.name = [0; NAME_MAX];
        n.name[..dname.len()].copy_from_slice(dname);
        crate::inotify::notify(dp, crate::inotify::IN_MOVED_TO, cookie, dname);
        return Ok(());
    }
    if mount::root_node(sm) == Some(idx) {
        return Err(Error::Busy);
    }
    // POSIX rename replaces a non-directory destination.  The FAT/FerrumFS
    // entry is created first; if that fails the destination has already been
    // removed, which is the non-atomic edge of this implementation.
    if let Ok(dst) = step_component(dp, dname) {
        if dst != idx {
            if is_dir(dst) {
                return Err(Error::Exists);
            }
            unlink_result(new)?;
        }
    }
    mount::rename(
        sm,
        nodes_at![sp as usize].file_id,
        sname,
        nodes_at![dp as usize].file_id,
        dname,
    )?;
    let cookie = crate::inotify::next_cookie();
    crate::inotify::notify(sp, crate::inotify::IN_MOVED_FROM, cookie, sname);
    let n = &mut nodes_at![idx as usize];
    n.parent = dp;
    n.name = [0; NAME_MAX];
    n.name[..dname.len()].copy_from_slice(dname);
    crate::inotify::notify(dp, crate::inotify::IN_MOVED_TO, cookie, dname);
    Ok(())
}

// ---------------------------------------------------------------------------
// Mount / umount API used by the shell and syscalls
// ---------------------------------------------------------------------------

fn point_str<'a>(path: &str, buf: &'a mut [u8; PATH_MAX]) -> Result<&'a str, Error> {
    let n = normalize_into(path, buf)?;
    core::str::from_utf8(&buf[..n]).map_err(|_| Error::InvalidName)
}

/// Mount `source` on an existing (or auto-created) empty directory.
pub unsafe fn mount_volume(
    volume: usize,
    point: &str,
    kind: Option<FsKind>,
    rw: bool,
    snapshot: Option<&str>,
) -> Result<u8, Error> {
    let mut pbuf = [0u8; PATH_MAX];
    let point = point_str(point, &mut pbuf)?;
    if point == "/" {
        return Err(Error::Invalid);
    }
    if mount::find(point).is_some() {
        return Err(Error::Exists);
    }
    let mut created = false;
    let idx = match lookup_result(point) {
        Ok(i) => i,
        Err(Error::NotFound) => {
            let i = mkdir_result(point)?;
            created = true;
            i
        }
        Err(e) => return Err(e),
    };
    let result = mount_here(idx, volume, point, kind, rw, snapshot);
    if result.is_err() && created {
        let _ = unlink_result(point);
    }
    result
}

unsafe fn mount_here(
    idx: u16,
    volume: usize,
    point: &str,
    kind: Option<FsKind>,
    rw: bool,
    snapshot: Option<&str>,
) -> Result<u8, Error> {
    if !nodes_at![idx as usize].used {
        return Err(Error::NotFound);
    }
    if !nodes_at![idx as usize].is_dir {
        return Err(Error::NotDirectory);
    }
    let host_mount = nodes_at![idx as usize].mount_id;
    if host_mount != 0 {
        for m in 1..mount::MAX_MOUNTS {
            if mount::root_node(m as u8) == Some(idx) {
                return Err(Error::Exists);
            }
        }
    }
    if host_mount == 0 {
        if nodes_at![idx as usize].first_child != NO_NODE {
            return Err(Error::Busy);
        }
    } else {
        if !mount::dir_is_empty(host_mount, nodes_at![idx as usize].file_id)? {
            return Err(Error::Busy);
        }
    }
    let mut sbuf = [0u8; 24];
    let source = block_source(volume, &mut sbuf)?;
    let host_file = nodes_at![idx as usize].file_id;
    let (m, root_id) = mount::create(point, &source, kind, rw, host_mount, host_file, snapshot)?;
    let st = match mount::stat(m, root_id) {
        Ok(st) => st,
        Err(e) => {
            let _ = mount::remove(m);
            return Err(e);
        }
    };
    nodes_at![idx as usize].mount_id = m;
    nodes_at![idx as usize].file_id = root_id;
    nodes_at![idx as usize].is_dir = true;
    nodes_at![idx as usize].writable = rw;
    nodes_at![idx as usize].mode = st.mode & 0o7777;
    nodes_at![idx as usize].uid = st.uid;
    nodes_at![idx as usize].gid = st.gid;
    nodes_at![idx as usize].size = st.size;
    nodes_at![idx as usize].first_child = NO_NODE;
    mount::set_root_node(m, idx);
    Ok(m)
}

fn block_source<'a>(volume: usize, out: &'a mut [u8; 24]) -> Result<&'a str, Error> {
    let v = crate::block::volume(volume).ok_or(Error::NoDevice)?;
    let d = crate::block::device(v.dev as usize).ok_or(Error::NoDevice)?;
    let name = d.name_str().as_bytes();
    if name.len() + 4 >= out.len() {
        return Err(Error::NameTooLong);
    }
    let mut pos = 0usize;
    out[..name.len()].copy_from_slice(name);
    pos += name.len();
    if v.part != 0 {
        out[pos] = b':';
        pos += 1;
        if v.part >= 10 {
            out[pos] = b'0' + v.part / 10;
            pos += 1;
        }
        out[pos] = b'0' + v.part % 10;
        pos += 1;
    }
    core::str::from_utf8(&out[..pos]).map_err(|_| Error::InvalidName)
}

/// Unmount by path.  Busy when any file is open, a child mount exists, or the
/// root directory still has entries.
pub unsafe fn umount(point: &str) -> Result<(), Error> {
    let mut pbuf = [0u8; PATH_MAX];
    let point = point_str(point, &mut pbuf)?;
    let m = mount::find(point).ok_or(Error::NotMounted)?;
    if m == 0 {
        return Err(Error::Busy);
    }
    if mount::is_devtmpfs(m) {
        return Err(Error::Busy);
    }
    let idx = mount::root_node(m).ok_or(Error::Corrupt)?;
    if idx as usize >= MAX_NODES || !nodes_at![idx as usize].used {
        return Err(Error::Corrupt);
    }
    if nodes_at![idx as usize].open_refs != 0 || mount::refs(m) != 0 {
        return Err(Error::Busy);
    }
    if mount::child_mounts(m) {
        return Err(Error::Busy);
    }
    let root_id = mount::root_id(m).ok_or(Error::Corrupt)?;
    // A writable or ordinary read-only mount must be empty before detaching so
    // no data is hidden.  A snapshot view may still expose files; detaching it
    // is safe because it is read-only and no live tree is hidden.
    if !mount::is_read_only(m) || !mount::is_snapshot(m) {
        if !mount::dir_is_empty(m, root_id)? {
            return Err(Error::Busy);
        }
    }
    let (host_mount, host_file) = mount::host_info(m).ok_or(Error::Corrupt)?;
    mount::remove(m)?;
    nodes_at![idx as usize].mount_id = host_mount;
    nodes_at![idx as usize].file_id = host_file;
    nodes_at![idx as usize].first_child = NO_NODE;
    nodes_at![idx as usize].is_dir = true;
    nodes_at![idx as usize].writable = host_mount == 0 || !mount::is_read_only(host_mount);
    if host_mount != 0 {
        if let Ok(st) = mount::stat(host_mount, host_file) {
            nodes_at![idx as usize].size = st.size;
            nodes_at![idx as usize].mode = st.mode & 0o7777;
            nodes_at![idx as usize].uid = st.uid;
            nodes_at![idx as usize].gid = st.gid;
        }
    } else {
        nodes_at![idx as usize].size = 0;
        nodes_at![idx as usize].mode = 0o755;
        nodes_at![idx as usize].uid = 0;
        nodes_at![idx as usize].gid = 0;
    }
    for i in 0..MAX_NODES {
        if i as u16 == idx {
            continue;
        }
        if nodes_at![i].used && nodes_at![i].mount_id == m {
            nodes_at![i] = Node::new();
        }
    }
    Ok(())
}

/// Boot-time mounts: FerrumFS at `/disk` and the FAT32 ESP read-only at
/// `/esp` when those partitions exist.  Returns true when at least one mount
/// succeeded.
pub unsafe fn mount_boot() -> bool {
    crate::block::init();
    let mut any = false;
    if let Some(vol) = mount::find_typed_volume(crate::block::PART_TYPE_FERRUMFS) {
        // Partition type 0x99 marks the data partition; the on-disk magic
        // decides whether it is FerrumFS1 or FerrumFS2.  The normal build
        // produces FFS2, while explicit FerrumFS1 images remain mountable.
        let kind = mount::probe_kind(vol);
        match kind {
            Some(FsKind::FerrumFs) => {
                match mount_volume(vol, "/disk", Some(FsKind::FerrumFs), true, None) {
                    Ok(m) => {
                        any = true;
                        let s = mount::summary(m);
                        let (free_i, _) = mount::free_inodes(m).unwrap_or((0, 0));
                        if let Some(s) = s {
                            crate::kprintln!(
                                "  disk: FerrumFS mounted at /disk ({} MiB, {} blocks free, {} inodes free)",
                                s.total_bytes / 1024 / 1024,
                                s.free_bytes / crate::ferrumfs::BLOCK_SIZE as u64,
                                free_i
                            );
                        } else {
                            crate::kprintln!("  disk: FerrumFS mounted at /disk");
                        }
                    }
                    Err(e) => crate::kprintln!("  disk: FerrumFS mount failed ({:?})", e),
                }
            }
            Some(FsKind::FerrumFs2) => {
                match mount_volume(vol, "/disk", Some(FsKind::FerrumFs2), true, None) {
                    Ok(m) => {
                        any = true;
                        if let Some(s) = mount::summary(m) {
                            crate::kprintln!(
                                "  disk: FerrumFS2 mounted at /disk ({} MiB, {} blocks free)",
                                s.total_bytes / 1024 / 1024,
                                s.free_bytes / 4096
                            );
                        } else {
                            crate::kprintln!("  disk: FerrumFS2 mounted at /disk");
                        }
                    }
                    Err(e) => crate::kprintln!("  disk: FerrumFS2 mount failed ({:?})", e),
                }
            }
            Some(other) => crate::kprintln!(
                "  disk: type 0x99 partition is {}; refusing to mount at /disk",
                other.name()
            ),
            None => crate::kprintln!("  disk: type 0x99 partition has no recognised filesystem"),
        }
    } else {
        crate::kprintln!("  disk: no FerrumFS partition (type 0x99)");
    }
    if let Some(vol) = mount::find_typed_volume(crate::block::PART_TYPE_FAT) {
        if mount::probe_kind(vol) != Some(FsKind::Fat32) {
            crate::kprintln!("  esp: type 0xEF partition is not a valid FAT32 volume; skipped");
            return any;
        }
        match mount_volume(vol, "/esp", Some(FsKind::Fat32), false, None) {
            Ok(_) => {
                any = true;
                if let Some(s) = mount::summary(mount::find("/esp").unwrap_or(0)) {
                    crate::kprintln!(
                        "  esp: FAT32 mounted read-only at /esp ({} MiB, {} MiB free)",
                        s.total_bytes / 1024 / 1024,
                        s.free_bytes / 1024 / 1024
                    );
                }
            }
            Err(e) => crate::kprintln!("  esp: FAT32 mount failed ({:?})", e),
        }
    }
    any
}

/// Compatibility shim for the old `/disk` singleton boot path.
pub fn mount_disk() -> bool {
    mount::find("/disk").is_some()
}

pub fn mount_count() -> usize {
    (0..mount::MAX_MOUNTS)
        .filter(|&i| mount::summary(i as u8).is_some())
        .count()
}

// ---------------------------------------------------------------------------
// Node queries
// ---------------------------------------------------------------------------

/// True when a node slot is live (including an unlinked-but-open node).
pub fn node_used(idx: u16) -> bool {
    unsafe { (idx as usize) < MAX_NODES && nodes_at![idx as usize].used }
}

/// Mount index backing a node, or `0` for the in-memory root/initrd tree.
pub fn node_mount(idx: u16) -> Option<u8> {
    unsafe { node(idx).map(|n| n.mount_id) }
}

/// statfs/fstatfs data for the filesystem backing `idx` (mount 0 = memfs).
pub fn statfs_node(idx: u16) -> Option<mount::StatFs> {
    let m = node_mount(idx)?;
    if m == 0 {
        Some(mount::mem_statfs())
    } else {
        mount::statfs(m)
    }
}

/// statfs by path.  The lookup resolves symlinks/dot segments exactly like
/// `open`, then reports the filesystem owning the resulting node.
pub fn statfs_path(path: &str) -> Result<mount::StatFs, Error> {
    let idx = lookup_result(path)?;
    statfs_node(idx).ok_or(Error::NotMounted)
}

pub fn node(idx: u16) -> Option<&'static Node> {
    unsafe {
        if idx as usize >= MAX_NODES || !nodes_at![idx as usize].used {
            None
        } else {
            Some(&nodes_at![idx as usize])
        }
    }
}

pub fn node_mut(idx: u16) -> Option<&'static mut Node> {
    unsafe {
        if idx as usize >= MAX_NODES || !nodes_at![idx as usize].used {
            None
        } else {
            Some(&mut nodes_at![idx as usize])
        }
    }
}

pub fn node_name(idx: u16) -> &'static [u8] {
    node(idx).map(name_of).unwrap_or(b"?")
}

pub fn first_child(dir: u16) -> u16 {
    unsafe {
        let Some(n) = node(dir) else { return NO_NODE };
        if !n.is_dir {
            return NO_NODE;
        }
        if n.mount_id != 0 {
            let m = n.mount_id;
            let id = n.file_id;
            let ro = mount::is_read_only(m);
            // The callback only touches the node cache; it must not call back
            // into the mount table while the filesystem holds its lock.
            let _ = mount::list(m, id, |info| {
                let _ = unsafe {
                    create_fs_node(
                        dir,
                        m,
                        info.id,
                        info.name_bytes(),
                        info.is_dir,
                        info.size,
                        !ro,
                        info.mode,
                        info.uid,
                        info.gid,
                    )
                };
            });
        }
        nodes_at![dir as usize].first_child
    }
}

pub fn next_sibling(idx: u16) -> u16 {
    node(idx).map(|n| n.next_sibling).unwrap_or(NO_NODE)
}

pub fn is_dir(idx: u16) -> bool {
    node(idx).map(|n| n.is_dir).unwrap_or(false)
}

pub fn size(idx: u16) -> u64 {
    unsafe {
        if let Some(n) = node(idx) {
            if n.mount_id != 0 && !n.is_dir {
                if let Ok(st) = mount::stat(n.mount_id, n.file_id) {
                    nodes_at![idx as usize].size = st.size;
                    return st.size;
                }
            }
            return n.size;
        }
    }
    0
}

pub fn stat_info(idx: u16) -> Option<mount::StatInfo> {
    let n = node(idx)?;
    if n.dev != 0 {
        let (mode, _, ino) = crate::devfs::stat_node(idx)?;
        return Some(mount::StatInfo {
            id: ino,
            is_dir: n.is_dir,
            size: 0,
            atime: 0,
            mtime: 0,
            ctime: 0,
            mode: mode as u16,
            uid: 0,
            gid: 0,
            blocks: 0,
            nlink: 1,
        });
    }
    if n.mount_id != 0 {
        // A deleted-but-open node is no longer reachable in the filesystem;
        // report the cached metadata captured at unlink time.
        if n.deleted {
            return Some(mount::StatInfo {
                id: n.file_id,
                is_dir: n.is_dir,
                size: n.size as u64,
                atime: n.atime,
                mtime: n.mtime,
                ctime: n.ctime,
                mode: node_stat_mode(n),
                uid: n.uid,
                gid: n.gid,
                blocks: (n.size as u64).div_ceil(512) as u32,
                nlink: n.nlink.max(1) as u32,
            });
        }
        return mount::stat(n.mount_id, n.file_id).ok();
    }
    Some(mount::StatInfo {
        id: if n.file_id != 0 { n.file_id } else { idx as u64 },
        is_dir: n.is_dir,
        size: n.size as u64,
        atime: n.atime,
        mtime: n.mtime,
        ctime: n.ctime,
        mode: node_stat_mode(n),
        uid: n.uid,
        gid: n.gid,
        blocks: 0,
        nlink: n.nlink.max(1) as u32,
    })
}

pub fn data_slice(idx: u16) -> Option<&'static [u8]> {
    let n = node(idx)?;
    unsafe { Some(core::slice::from_raw_parts(n.data, n.size as usize)) }
}

pub unsafe fn read_at(idx: u16, offset: u64, out: &mut [u8]) -> Result<usize, &'static str> {
    read_at_result(idx, offset, out).map_err(|_| "read failed")
}

pub unsafe fn read_at_result(idx: u16, offset: u64, out: &mut [u8]) -> Result<usize, Error> {
    let n = node(idx).ok_or(Error::NotFound)?;
    if n.is_dir {
        return Err(Error::IsDirectory);
    }
    if n.dev != 0 {
        return Err(Error::NoDevice);
    }
    if n.mount_id != 0 {
        return mount::read_at(n.mount_id, n.file_id, offset, out);
    }
    let off = offset as usize;
    if offset >= n.size {
        return Ok(0);
    }
    let nread = out.len().min((n.size - offset) as usize);
    ptr::copy_nonoverlapping(n.data.add(off), out.as_mut_ptr(), nread);
    Ok(nread)
}

pub fn path_string(idx: u16, out: &mut [u8]) -> usize {
    unsafe {
        let mut parts: [&[u8]; 16] = [b""; 16];
        let mut n = 0;
        let mut cur = idx;
        while cur != NO_NODE && cur != 0 && n < 16 {
            parts[n] = name_of(&nodes_at![cur as usize]);
            n += 1;
            cur = nodes_at![cur as usize].parent;
        }
        let mut pos = 0;
        if pos < out.len() {
            out[pos] = b'/';
            pos += 1;
        }
        for i in (0..n).rev() {
            for &b in parts[i] {
                if pos < out.len() {
                    out[pos] = b;
                    pos += 1;
                }
            }
            if i != 0 && pos < out.len() {
                out[pos] = b'/';
                pos += 1;
            }
        }
        pos
    }
}

// ---------------------------------------------------------------------------
// Open-file references (used to make umount report EBUSY)
// ---------------------------------------------------------------------------

pub fn open_ref(idx: u16) {
    unsafe {
        if idx as usize >= MAX_NODES || !nodes_at![idx as usize].used {
            return;
        }
        nodes_at![idx as usize].open_refs = nodes_at![idx as usize].open_refs.saturating_add(1);
        let m = nodes_at![idx as usize].mount_id;
        if m != 0 {
            mount::add_ref(m);
        }
    }
}

pub fn release_ref(idx: u16) {
    unsafe {
        if idx as usize >= MAX_NODES || !nodes_at![idx as usize].used {
            return;
        }
        nodes_at![idx as usize].open_refs = nodes_at![idx as usize].open_refs.saturating_sub(1);
        let m = nodes_at![idx as usize].mount_id;
        if m != 0 {
            mount::release_ref(m);
        }
        // Last close of an unlinked node: reclaim the VFS slot now.
        if nodes_at![idx as usize].open_refs == 0 && nodes_at![idx as usize].deleted {
            detach_node(idx);
        }
    }
}

/// Create a fresh, empty tree (used by the selftest to avoid polluting /).
pub unsafe fn reset_tmp() {
    let tmp = mkdir_p("/tmp").unwrap_or(0);
    // Remove all memory children of /tmp.  Mount points are left alone.
    let mut cur = nodes_at![tmp as usize].first_child;
    while cur != NO_NODE {
        let next = nodes_at![cur as usize].next_sibling;
        if nodes_at![cur as usize].mount_id == 0 {
            let data = nodes_at![cur as usize].data;
            if nodes_at![cur as usize].writable && !data.is_null() {
                let mut shared = false;
                for j in 0..MAX_NODES {
                    if j as u16 != cur
                        && nodes_at![j].used
                        && nodes_at![j].data == data
                    {
                        shared = true;
                        break;
                    }
                }
                if !shared {
                    heap::kfree(data);
                }
            }
            nodes_at![cur as usize] = Node::new();
        }
        cur = next;
    }
    nodes_at![tmp as usize].first_child = NO_NODE;
}

static SELFTEST_OK: AtomicBool = AtomicBool::new(false);

pub unsafe fn self_test() -> bool {
    reset_tmp();
    let mut ok = true;
    let path = "/tmp/vfs-test.txt";
    let idx = match create_file_p(path) {
        Ok(i) => i,
        Err(_) => return false,
    };
    let payload = b"FerrumOS VFS write/read test 0123456789";
    if write_node(idx, payload).is_err() {
        ok = false;
    }
    let mut buf = [0u8; 128];
    match read_at(idx, 0, &mut buf) {
        Ok(n) if n == payload.len() && &buf[..n] == payload => {}
        _ => ok = false,
    }
    // Overwrite longer than the original capacity forces reallocation.
    let mut big = [0u8; 700];
    for (i, b) in big.iter_mut().enumerate() {
        *b = (i % 251) as u8;
    }
    if write_node(idx, &big).is_err() {
        ok = false;
    }
    let mut readback = [0u8; 700];
    match read_at(idx, 0, &mut readback) {
        Ok(n) if n == 700 && readback == big => {}
        _ => ok = false,
    }
    if unlink(path).is_err() {
        ok = false;
    }
    if lookup(path).is_some() {
        ok = false;
    }
    reset_tmp();
    SELFTEST_OK.store(ok, Ordering::Relaxed);
    ok
}

pub fn selftest_ok() -> bool {
    SELFTEST_OK.load(Ordering::Relaxed)
}

pub fn count_nodes() -> usize {
    unsafe {
        let mut n = 0usize;
        for i in 0..MAX_NODES {
            if nodes_at![i].used {
                n += 1;
            }
        }
        n
    }
}
