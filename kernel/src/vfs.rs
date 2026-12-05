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
use crate::sync::IrqSpinLock;
use ffs2_core::acl::{PosixAcl, ACL_XATTR_MAX_SIZE};
use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};

/// Hard ceiling on the node cache (2^18 entries).  The cache starts at
/// [`NODE_CAPACITY_INITIAL`] and doubles on demand up to this bound; at
/// 632 bytes per `Node` the ceiling costs 158 MiB of kernel heap, and only
/// when that many nodes are actually live.  `NO_NODE` is `u32::MAX`, so every
/// index below the ceiling is addressable and distinguishable from the
/// sentinel.
pub const MAX_NODES: usize = 1 << 18;
/// Capacity of the first node allocation.  This is also the capacity a
/// default boot observes: growth only happens when the tree really needs it.
/// 1024 × 632 bytes = 647,168 bytes (632 KiB), up from 440 KiB at 64-byte
/// names.
pub const NODE_CAPACITY_INITIAL: usize = 1024;
/// Bytes in `Node::name`, including the trailing NUL: **255 usable bytes plus
/// a terminator**, matching Linux `NAME_MAX` and the FerrumFS2 on-disk limit
/// (`ffs2_core::key::MAX_NAME_LEN`).  `Node::name` previously held 64 bytes
/// (63 usable), which made a host-created 64..=255-byte FFS2 name impossible
/// to cache, list or open.  Nothing may truncate into this buffer: a longer
/// component is `ENAMETOOLONG` (`mount::Error::NameTooLong`).
pub const NAME_MAX: usize = 256;
pub const PATH_MAX: usize = 512;
pub const NO_NODE: u32 = u32::MAX;
const INITRD_MAGIC: u64 = 0x54494E4952524546;

#[repr(C)]
pub struct Node {
    pub used: bool,
    pub is_dir: bool,
    pub writable: bool,
    /// Symbolic link (target bytes are `data[..size]` for memfs, or the
    /// filesystem's symlink payload for mounted nodes).
    pub is_symlink: bool,
    pub parent: u32,
    pub first_child: u32,
    pub next_sibling: u32,
    pub open_refs: u32,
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
    /// `system.posix_acl_access` cache: 0 unloaded, 1 absent, 2 present,
    /// 3 unreadable/corrupt.  Loaded lazily by the permission check without
    /// holding the mount lock across user copies.
    pub acl_state: u8,
    pub _pad_acl: [u8; 3],
    pub acl_access: PosixAcl,
    /// Memfs hard-link count (0/1 = one name).  Mounted filesystems report
    /// their own count through `stat_info`.
    pub nlink: u16,
    /// Next VFS node used by another name for the same memfs inode; NO_NODE
    /// for a single-link memfs node and for mounted nodes.
    pub link_next: u32,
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
            acl_state: ACL_UNLOADED,
            _pad_acl: [0; 3],
            acl_access: PosixAcl::empty(),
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

/// The node cache lives on the heap and grows geometrically.  A fixed
/// 1024-entry array was the machine-wide limit on the whole VFS tree; the
/// backing allocation now starts at [`NODE_CAPACITY_INITIAL`] and doubles when
/// full, up to [`MAX_NODES`].  `nodes_at!` is a place expression, so
/// `nodes_at![i].field = ...` and `&mut nodes_at![i]` keep working like the
/// old array.
///
/// All mutation of `NODES_PTR`/`NODES_CAP` happens under [`NODE_GROW_LOCK`].
/// The VFS is not otherwise serialized by a single global lock: the existing
/// design relies on the single-BSP execution model (ring-3 tasks are pinned to
/// the BSP and the syscall path is not cross-CPU reentrant).  Growth still
/// publishes the new array with one store and never returns the old one to
/// the heap, so a reader that already loaded the pointer observes either a
/// complete old array or the complete new one; it can never observe a freed
/// or half-copied table.  The stale allocation is retained rather than freed
/// exactly because a bare `NODES_PTR` read has no generation to validate.
static mut NODES_PTR: *mut Node = core::ptr::null_mut();
/// Live capacity of `NODES_PTR`, in `Node` entries.  Never exceeds [`MAX_NODES`].
static mut NODES_CAP: usize = 0;
/// Number of live (`used`) slots in `NODES_PTR`.  Kept exact by [`alloc_node`]
/// and [`free_slot`]; a growth copy preserves it unchanged.
static mut NODES_USED: usize = 0;
static NODE_GROW_LOCK: IrqSpinLock = IrqSpinLock::new();
static mut INITIALIZED: bool = false;

macro_rules! nodes_at {
    ($i:expr) => {
        (*NODES_PTR.add($i))
    };
}

/// Capacity of the live node cache.  Callers that scan the table use this
/// instead of the hard ceiling so a boot that never grew does not walk a
/// million never-written entries.
pub fn node_capacity() -> usize {
    unsafe { NODES_CAP }
}

/// Allocate and hand-initialise a node array of `cap` entries.  Returns null
/// when the heap cannot provide it.
unsafe fn alloc_node_table(cap: usize) -> *mut Node {
    let bytes = match cap.checked_mul(core::mem::size_of::<Node>()) {
        Some(b) => b,
        None => return core::ptr::null_mut(),
    };
    let p = heap::kmalloc(bytes) as *mut Node;
    if p.is_null() {
        return core::ptr::null_mut();
    }
    for i in 0..cap {
        p.add(i).write(Node::new());
    }
    p
}

/// Grow the node cache to at least `need` entries.
///
/// Capacity doubles from the live value (or from [`NODE_CAPACITY_INITIAL`] for
/// the first allocation) until it covers `need`, clamped to [`MAX_NODES`].
/// The new table is fully built and copied before publication; a failed
/// allocation leaves `NODES_PTR`, `NODES_CAP` and every live node untouched,
/// so a caller reporting `ENOSPC` never exposes partial state.  Indices,
/// `used` flags and generations are preserved byte-for-byte by the copy.
///
/// Returns `false` when the request cannot be satisfied.
unsafe fn node_table_grow(need: usize) -> bool {
    if need <= NODES_CAP {
        return true;
    }
    if need > MAX_NODES {
        return false;
    }
    let _g = NODE_GROW_LOCK.lock();
    // Another CPU/async path may have grown the table while we waited.
    if need <= NODES_CAP {
        return true;
    }
    let mut cap = if NODES_CAP == 0 {
        NODE_CAPACITY_INITIAL
    } else {
        NODES_CAP
    };
    while cap < need {
        cap = match cap.checked_mul(2) {
            Some(c) => c,
            None => MAX_NODES,
        };
        if cap >= MAX_NODES {
            cap = MAX_NODES;
            break;
        }
    }
    let old = NODES_PTR;
    let p = alloc_node_table(cap);
    if p.is_null() {
        return false;
    }
    if !old.is_null() && NODES_CAP != 0 {
        // Preserve indices, used flags and generations exactly.
        core::ptr::copy_nonoverlapping(old, p, NODES_CAP);
        // The superseded array is intentionally not freed: an unlocked reader
        // could still hold its pointer.  Growth is rare (1024 -> 2048 -> ...)
        // and capped, so the retained total is bounded by the ceiling.
    }
    NODES_PTR = p;
    NODES_CAP = cap;
    true
}

/// Reserve capacity for one more node.  Called before a creation path does any
/// work, so a full heap reports `ENOSPC` without leaving a half-created entry.
///
/// `NODES_USED` is maintained by [`alloc_node`] and [`free_slot`], so
/// `used < cap` proves a free slot exists and the reserve is O(1).  Only a
/// genuinely full table grows, and a failed allocation leaves every field of
/// the table untouched.
unsafe fn node_table_reserve() -> bool {
    if NODES_USED < NODES_CAP {
        return true;
    }
    if NODES_CAP >= MAX_NODES {
        return false;
    }
    node_table_grow(NODES_CAP.saturating_mul(2).min(MAX_NODES))
}

/// Publish a slot as free again: reset it and account for it.  Every recycle
/// path in this module ends here so `NODES_USED` cannot drift from reality.
#[inline]
unsafe fn free_slot(idx: u32) {
    let i = idx as usize;
    if i < NODES_CAP && nodes_at![i].used {
        *NODES_PTR.add(i) = Node::new();
        NODES_USED = NODES_USED.saturating_sub(1);
    }
}

pub unsafe fn init() -> Result<(), &'static str> {
    // The page cache bound is RAM-derived and must exist before the first
    // mounted-file read; PMM stats are live by the time VFS init runs.
    pagecache_init_capacity();
    mount::init();
    if !mount::initialized() {
        return Err("mount table allocation failed");
    }
    if !node_table_grow(NODE_CAPACITY_INITIAL) {
        return Err("out of memory for node cache");
    }
    {
        // Re-running init (tests, reset) starts from a clean table at the
        // current capacity; growth state itself is preserved.
        let _g = NODE_GROW_LOCK.lock();
        for i in 0..NODES_CAP {
            *NODES_PTR.add(i) = Node::new();
        }
        NODES_USED = 0;
    }

    nodes_at![0].used = true;
    NODES_USED = 1;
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
    if count > 192 {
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
    // Linux `shm_open(3)` is implemented by glibc as an open under
    // /dev/shm.  Create the directory before devtmpfs marks /dev, so it
    // stays an ordinary writable memfs directory rather than a devtmpfs
    // subdirectory; wlroots/libwayland use shm_open for keymaps and
    // swapchain buffers.  Mode 1777 matches the tmpfs mount Linux uses.
    let _ = mkdir_p("/dev/shm");
    if let Some(idx) = lookup("/dev/shm") {
        nodes_at![idx as usize].mode = 0o1777;
        nodes_at![idx as usize].writable = true;
    }
    // Linux systems mount a tmpfs on /run at boot; display managers,
    // session launchers and XDG_RUNTIME_DIR consumers expect it to exist.
    let _ = mkdir_p("/run");
    if let Some(idx) = lookup("/run") {
        nodes_at![idx as usize].mode = 0o755;
        nodes_at![idx as usize].writable = true;
    }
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
    // `Node::name` is NUL-padded, so the first zero ends the name.  A name
    // that exactly fills the buffer (255 bytes) has its terminator written by
    // the creation paths; `NAME_MAX` itself is never a legal length.
    let len = n.name.iter().position(|&b| b == 0).unwrap_or(NAME_MAX);
    &n.name[..len]
}

static NODE_GENERATION: AtomicU32 = AtomicU32::new(1);

/// Allocate a free node slot, growing the cache first when `need` exceeds the
/// live capacity.  `need` is the index the caller must be able to address
/// (creation paths pass `NODES_CAP` so the table grows before any entry is
/// written).
unsafe fn alloc_node() -> Option<u32> {
    if !node_table_reserve() {
        // Genuinely full: `used == cap == MAX_NODES`, or growth failed.
        return None;
    }
    for i in 0..NODES_CAP {
        if !nodes_at![i].used {
            nodes_at![i] = Node::new();
            nodes_at![i].used = true;
            let mut gen = NODE_GENERATION.fetch_add(1, Ordering::Relaxed);
            if gen == 0 {
                gen = NODE_GENERATION.fetch_add(1, Ordering::Relaxed);
            }
            nodes_at![i].generation = gen;
            NODES_USED += 1;
            return Some(i as u32);
        }
    }
    // The counter claimed a slot was free but the scan found none.  Repair the
    // accounting rather than returning a bogus "full" to the caller.
    NODES_USED = NODES_CAP;
    None
}

/// Generation of a live VFS node, or `None` after unlink/teardown.
pub fn node_generation(idx: u32) -> Option<u32> {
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

const ACL_UNLOADED: u8 = 0;
const ACL_ABSENT: u8 = 1;
const ACL_PRESENT: u8 = 2;
const ACL_BAD: u8 = 3;

/// Load the cached access ACL for a node. Mounted FFS2 nodes fetch
/// `system.posix_acl_access`; FAT/memfs/initrd nodes have no ACL and fall back
/// to mode bits. A corrupt/unreadable ACL is reported as `Err(())` so a
/// permission check fails closed instead of silently weakening to mode bits.
///
/// The mount lock is held only inside `mount::xattr_get` (a bounded xattr
/// lookup); no VFS/user-copy operation runs while it is held.
fn node_acl(idx: u32) -> Result<Option<PosixAcl>, ()> {
    unsafe {
        if idx as usize >= NODES_CAP || !nodes_at![idx as usize].used {
            return Err(());
        }
        match nodes_at![idx as usize].acl_state {
            ACL_PRESENT => return Ok(Some(nodes_at![idx as usize].acl_access)),
            ACL_ABSENT => return Ok(None),
            ACL_BAD => return Err(()),
            _ => {}
        }
        let (mount_id, file_id, dev) = {
            let n = &nodes_at![idx as usize];
            (n.mount_id, n.file_id, n.dev)
        };
        if mount_id == 0 || dev != 0 {
            nodes_at![idx as usize].acl_state = ACL_ABSENT;
            return Ok(None);
        }
        let mut buf = [0u8; ACL_XATTR_MAX_SIZE];
        match mount::xattr_get(
            mount_id,
            file_id,
            b"system.posix_acl_access",
            &mut buf,
        ) {
            Ok(Some(n)) if n <= ACL_XATTR_MAX_SIZE => {
                match PosixAcl::decode(&buf[..n]) {
                    Ok(acl) => {
                        nodes_at![idx as usize].acl_access = acl;
                        nodes_at![idx as usize].acl_state = ACL_PRESENT;
                        Ok(Some(acl))
                    }
                    Err(_) => {
                        nodes_at![idx as usize].acl_state = ACL_BAD;
                        Err(())
                    }
                }
            }
            Ok(Some(_)) => {
                nodes_at![idx as usize].acl_state = ACL_BAD;
                Err(())
            }
            Ok(None) | Err(Error::Unsupported) | Err(Error::NotFound) => {
                nodes_at![idx as usize].acl_state = ACL_ABSENT;
                Ok(None)
            }
            Err(_) => {
                nodes_at![idx as usize].acl_state = ACL_BAD;
                Err(())
            }
        }
    }
}

unsafe fn invalidate_acl_for(mount_id: u8, file_id: u64) {
    for i in 0..NODES_CAP {
        if nodes_at![i].used
            && nodes_at![i].mount_id == mount_id
            && nodes_at![i].file_id == file_id
        {
            nodes_at![i].acl_state = ACL_UNLOADED;
        }
    }
}

/// Refresh cached mode/uid/gid and invalidate the ACL after an xattr mutation.
/// The ACL is always invalidated: a successful `chmod`/`setxattr` changes it,
/// and a stale cached grant/deny must never survive the mutation.
unsafe fn refresh_node_meta(idx: u32) {
    let Some(n) = node(idx) else { return };
    if n.mount_id == 0 {
        return;
    }
    let (mount_id, file_id) = (n.mount_id, n.file_id);
    invalidate_acl_for(mount_id, file_id);
    if let Ok(st) = mount::stat(mount_id, file_id) {
        cache_set_meta(mount_id, file_id, st.mode, st.uid, st.gid);
    }
}

const S_ISUID: u16 = 0o4000;
const S_ISGID: u16 = 0o2000;
const S_ISVTX: u16 = 0o1000;

/// The credential view every VFS authorization decision uses.  It carries the
/// file-system identity plus a capability projection; no path in this file may
/// consult `euid` alone.
///
/// The projection is deliberately separate from [`crate::cred::Cred`]: the
/// Linux capability sets live in the Linux ABI layer.  A provider can be
/// installed there (`vfs::set_capability_provider`) to return the thread's
/// effective set.  Until then the legacy single-user mapping is preserved:
/// DAC bypass follows `fsuid == 0` (the old `may_access_node` rule) and the
/// metadata rights (`CAP_FOWNER`, `CAP_CHOWN`, `CAP_FSETID`, `CAP_SYS_ADMIN`)
/// follow `euid == 0` (the old chmod/chown/xattr rule).
#[derive(Clone, Copy)]
pub struct AuthView {
    pub fsuid: u32,
    pub fsgid: u32,
    pub groups: [u32; crate::cred::NGROUPS_MAX],
    pub ngroups: u8,
    pub umask: u16,
    /// Effective capability projection: bit `n` is `CAP_*` number `n`.
    pub caps: u64,
}

type CapsProvider = fn() -> u64;
static CAPS_PROVIDER: AtomicUsize = AtomicUsize::new(0);

/// Install the authoritative effective-capability provider.  The Linux ABI
/// credential core owns the per-thread sets and should register a function
/// that returns the current thread's effective mask.
pub fn set_capability_provider(provider: CapsProvider) {
    CAPS_PROVIDER.store(provider as usize, Ordering::Release);
}

fn capability_provider() -> Option<CapsProvider> {
    let p = CAPS_PROVIDER.load(Ordering::Acquire);
    if p == 0 {
        None
    } else {
        // The stored value always came from `provider as usize` above.
        Some(unsafe { core::mem::transmute::<usize, CapsProvider>(p) })
    }
}

fn legacy_caps(c: &crate::cred::Cred) -> u64 {
    use crate::linux_abi::caps;
    let dac_bits =
        (1u64 << caps::CAP_DAC_OVERRIDE) | (1u64 << caps::CAP_DAC_READ_SEARCH);
    let mut caps = 0u64;
    if c.fsuid == 0 {
        caps |= dac_bits;
    }
    if c.euid == 0 {
        caps |= caps::CAP_FULL_SET & !dac_bits;
    }
    caps
}

impl AuthView {
    pub fn from_cred(c: &crate::cred::Cred) -> Self {
        // The installed provider describes the *current thread's* effective
        // Linux set.  A synthetic credential view (access(2)'s real uid,
        // `faccessat`'s AT_EACCESS swap, an in-kernel ownership check) is not
        // the caller's live capability context and must fall back to the
        // classic fsuid/euid mapping; otherwise the provider's
        // CAP_DAC_OVERRIDE would leak across a deliberate identity override.
        let caps = if *c == crate::cred::current() {
            capability_provider().map(|f| f()).unwrap_or_else(|| legacy_caps(c))
        } else {
            legacy_caps(c)
        };
        AuthView {
            fsuid: c.fsuid,
            fsgid: c.fsgid,
            groups: c.groups,
            ngroups: c.ngroups,
            umask: c.umask,
            caps,
        }
    }

    pub fn current() -> Self {
        Self::from_cred(&crate::cred::current())
    }

    pub fn has_cap(&self, cap: u32) -> bool {
        cap <= crate::linux_abi::caps::CAP_LAST_CAP && self.caps & (1u64 << cap) != 0
    }

    pub fn in_fs_group(&self, gid: u32) -> bool {
        self.fsgid == gid || self.groups[..self.ngroups as usize].contains(&gid)
    }

    pub fn apply_umask(&self, mode: u16) -> u16 {
        mode & !(self.umask & 0o777)
    }
}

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

fn class_bits(n: &Node, auth: &AuthView) -> u16 {
    if auth.fsuid == n.uid {
        (n.mode >> 6) & 7
    } else if auth.in_fs_group(n.gid) {
        (n.mode >> 3) & 7
    } else {
        n.mode & 7
    }
}

/// Linux DAC decision for an explicit credential view.  This is the single
/// ACL-or-mode engine; capability bypass is applied before the ACL, except
/// that a regular-file exec still needs at least one x bit (Linux
/// `generic_permission`).
fn may_access_view(idx: u32, auth: &AuthView, want: u8) -> bool {
    use crate::linux_abi::caps;
    let Some(n) = node(idx) else { return false };
    if want & !(MAY_READ | MAY_WRITE | MAY_EXEC) != 0 {
        return false;
    }
    if want == 0 {
        return true;
    }
    let exec = want & MAY_EXEC != 0;
    let exec_bit = n.mode & 0o111 != 0;
    let dac_override = auth.has_cap(caps::CAP_DAC_OVERRIDE);
    let read_search = auth.has_cap(caps::CAP_DAC_READ_SEARCH);

    // Read/write DACs are fully overridable.  An execute check is overridable
    // only when at least one x bit exists; CAP_DAC_READ_SEARCH additionally
    // covers directory search and plain reads.
    if dac_override && (!exec || n.is_dir || exec_bit) {
        return true;
    }
    if n.is_dir {
        if want & MAY_WRITE == 0 && read_search {
            return true;
        }
    } else if want == MAY_READ && read_search {
        return true;
    }

    match node_acl(idx) {
        Ok(Some(acl)) => {
            let groups = &auth.groups[..auth.ngroups as usize];
            acl.permits(n.uid, n.gid, auth.fsuid, auth.fsgid, groups, want as u16)
        }
        Ok(None) => class_bits(n, auth) & want as u16 == want as u16,
        // A corrupt ACL must not silently grant mode-class access.
        Err(()) => false,
    }
}

/// Backwards-compatible `Cred` entry point (the Linux ABI's `access(2)` path
/// builds a real/effective-id view here).  The projection lives in
/// [`AuthView`], so new callers should use the `AuthView` helpers below.
pub fn may_access_node(idx: u32, c: &crate::cred::Cred, want: u8) -> bool {
    may_access_view(idx, &AuthView::from_cred(c), want)
}

/// Mount-policy gate shared by every mutation: a mounted read-only object
/// reports EROFS before ownership/DAC checks.
fn mount_writable(idx: u32) -> Result<(), Error> {
    if let Some(n) = node(idx) {
        // Mount 0 is the memfs root; a `mount_setattr(RDONLY)` on `/` must be
        // enforced here just like a block-backed mount.
        if mount::is_read_only(n.mount_id) {
            return Err(Error::ReadOnly);
        }
    }
    Ok(())
}

/// Central authorization path: mount policy first, then DAC/ACL.
fn authorize_node_view(idx: u32, auth: &AuthView, want: u8) -> Result<(), Error> {
    if want & MAY_WRITE != 0 {
        mount_writable(idx)?;
    }
    if may_access_view(idx, auth, want) {
        Ok(())
    } else {
        Err(Error::Access)
    }
}

pub fn check_node_access(idx: u32, want: u8) -> Result<(), Error> {
    authorize_node_view(idx, &AuthView::current(), want)
}

/// Landlock path-rule check for one VFS node and access mask.  Kept as a
/// small helper so the enforcement points read as the operation they guard.
#[inline]
fn landlock_fs(idx: u32, access: u64) -> Result<(), Error> {
    if crate::landlock::check_node(idx, access) {
        Ok(())
    } else {
        Err(Error::Access)
    }
}

/// Parent node index for the Landlock ancestor walk (root has none).
pub fn node_parent_index(idx: u32) -> Option<u32> {
    unsafe {
        if idx as usize >= NODES_CAP || !nodes_at![idx as usize].used {
            return None;
        }
        let p = nodes_at![idx as usize].parent;
        if p == NO_NODE || p as usize >= NODES_CAP || !nodes_at![p as usize].used {
            None
        } else {
            Some(p)
        }
    }
}

/// Final `execve` check: `noexec` mounts are refused before DAC, followed by
/// the usual execute-permission check.
pub fn check_exec(idx: u32) -> Result<(), Error> {
    if is_dir(idx) {
        return Err(Error::Access);
    }
    if let Some(n) = node(idx) {
        if mount::is_noexec(n.mount_id) {
            return Err(Error::Access);
        }
    }
    landlock_fs(idx, crate::landlock::ACCESS_FS_EXECUTE)?;
    check_node_access(idx, MAY_EXEC)
}

/// `nosuid` policy for the exec transition (the transition itself belongs to
/// the Linux/native exec paths, not to path lookup).
pub fn node_nosuid(idx: u32) -> bool {
    node(idx)
        .map(|n| mount::is_nosuid(n.mount_id))
        .unwrap_or(false)
}

fn check_search(idx: u32, auth: &AuthView) -> Result<(), Error> {
    if may_access_view(idx, auth, MAY_EXEC) {
        Ok(())
    } else {
        Err(Error::Access)
    }
}

/// Creating/removing an entry needs W+X on its parent directory; the mount
/// read-only policy is reported as EROFS before the DAC result.
fn check_dir_mutate(idx: u32, auth: &AuthView) -> Result<(), Error> {
    authorize_node_view(idx, auth, MAY_WRITE | MAY_EXEC)
}

fn is_sticky(idx: u32) -> bool {
    node(idx).map(|n| n.mode & S_ISVTX != 0).unwrap_or(false)
}

/// Sticky directory rule: the directory owner, the victim owner, or a caller
/// with `CAP_FOWNER` may remove or rename the entry.  Linux reports EPERM.
fn sticky_allows(dir: u32, victim: u32, auth: &AuthView) -> bool {
    use crate::linux_abi::caps;
    if !is_sticky(dir) {
        return true;
    }
    if auth.has_cap(caps::CAP_FOWNER) {
        return true;
    }
    let duid = node(dir).map(|n| n.uid).unwrap_or(0);
    let huid = node(victim).map(|n| n.uid).unwrap_or(0);
    auth.fsuid == duid || auth.fsuid == huid
}

/// `access(2)` style check using fsuid/fsgid.  `F_OK` is an empty mask.
pub fn check_path_access(path: &str, want: u8) -> Result<(), Error> {
    let idx = lookup_result(path)?;
    if want == 0 {
        return Ok(());
    }
    check_node_access(idx, want)
}

// ---------------------------------------------------------------------------
// Extended attributes
// ---------------------------------------------------------------------------

/// Linux xattr namespace policy. `system.posix_acl_*` is owner-or-`CAP_FOWNER`
/// for mutation; `trusted`/`security` and non-ACL `system` names need
/// `CAP_SYS_ADMIN`; `user` names follow the owner rule used by
/// `perm::check_setxattr`.
fn xattr_policy(idx: u32, full_name: &[u8], write: bool) -> Result<(), Error> {
    use crate::linux_abi::caps;
    use ffs2_core::key::{XATTR_NS_SECURITY, XATTR_NS_SYSTEM, XATTR_NS_TRUSTED, XATTR_NS_USER};
    let (namespace, name) = ffs2_core::xattr::split_full_name(full_name)
        .map_err(|_| Error::Invalid)?;
    let auth = AuthView::current();
    let st = stat_info(idx).ok_or(Error::NotFound)?;
    match namespace {
        XATTR_NS_TRUSTED | XATTR_NS_SECURITY => {
            if !auth.has_cap(caps::CAP_SYS_ADMIN) {
                return Err(Error::Perm);
            }
        }
        XATTR_NS_SYSTEM => {
            let acl = ffs2_core::xattr::acl_kind(namespace, name).is_some();
            if write && !acl && !auth.has_cap(caps::CAP_SYS_ADMIN) {
                return Err(Error::Perm);
            }
            if write && acl
                && !auth.has_cap(caps::CAP_FOWNER)
                && auth.fsuid != st.uid
            {
                return Err(Error::Perm);
            }
        }
        XATTR_NS_USER => {
            if write && !auth.has_cap(caps::CAP_FOWNER) && auth.fsuid != st.uid {
                return Err(Error::Perm);
            }
        }
        _ => return Err(Error::Invalid),
    }
    Ok(())
}

fn xattr_mount(idx: u32) -> Result<u8, Error> {
    match node(idx) {
        Some(n) if n.mount_id != 0 && n.dev == 0 => Ok(n.mount_id),
        Some(_) => Err(Error::Unsupported),
        None => Err(Error::NotFound),
    }
}

/// Read an xattr by its full `namespace.name` spelling. Returns the full
/// length even when `out` is shorter; `None` means the name is absent.
pub fn xattr_get(idx: u32, full_name: &[u8], out: &mut [u8]) -> Result<Option<usize>, Error> {
    xattr_policy(idx, full_name, false)?;
    let m = xattr_mount(idx)?;
    let n = node(idx).ok_or(Error::NotFound)?;
    mount::xattr_get(m, n.file_id, full_name, out)
}

/// Iterate xattrs with the full name and decoded value.
pub fn xattr_list<F>(idx: u32, f: &mut F) -> Result<usize, Error>
where
    F: FnMut(&[u8], &[u8]) -> Result<(), Error>,
{
    // Names are not known before iteration. The mount layer enforces the
    // namespace on set, and list/get of trusted/security names remain readable
    // only to the caller that can see the inode; per-name filtering happens
    // below by re-checking each candidate.
    let m = xattr_mount(idx)?;
    let n = node(idx).ok_or(Error::NotFound)?;
    let auth = AuthView::current();
    let privileged = auth.has_cap(crate::linux_abi::caps::CAP_SYS_ADMIN);
    let mut count = 0usize;
    mount::xattr_list(m, n.file_id, &mut |full, value| {
        let (namespace, _) =
            ffs2_core::xattr::split_full_name(full).map_err(|_| Error::Corrupt)?;
        if matches!(
            namespace,
            ffs2_core::key::XATTR_NS_TRUSTED | ffs2_core::key::XATTR_NS_SECURITY
        ) && !privileged
        {
            return Ok(());
        }
        f(full, value)?;
        count += 1;
        Ok(())
    })
    .map(|_| count)
}

pub fn xattr_set(idx: u32, full_name: &[u8], value: &[u8], flags: u32) -> Result<(), Error> {
    mount_writable(idx)?;
    xattr_policy(idx, full_name, true)?;
    let m = xattr_mount(idx)?;
    let n = node(idx).ok_or(Error::NotFound)?;
    if !is_dir(idx) {
        if let Ok((namespace, name)) = ffs2_core::xattr::split_full_name(full_name) {
            if ffs2_core::xattr::acl_kind(namespace, name)
                == Some(ffs2_core::acl::AclKind::Default)
            {
                return Err(Error::Invalid);
            }
        }
    }
    let r = mount::xattr_set(m, n.file_id, full_name, value, flags);
    if r.is_ok() {
        // An access ACL changes the inode mode; refresh the cache and drop
        // every hard-link alias' cached ACL.
        unsafe { refresh_node_meta(idx) };
    }
    r
}

pub fn xattr_remove(idx: u32, full_name: &[u8]) -> Result<(), Error> {
    mount_writable(idx)?;
    xattr_policy(idx, full_name, true)?;
    let m = xattr_mount(idx)?;
    let n = node(idx).ok_or(Error::NotFound)?;
    let r = mount::xattr_remove(m, n.file_id, full_name);
    if r.is_ok() {
        unsafe { refresh_node_meta(idx) };
    }
    r
}

/// Update the cached in-memory node metadata after a successful filesystem
/// write.  Also refreshes any duplicate cache entries for the same object.
unsafe fn cache_set_meta(mount_id: u8, file_id: u64, mode: u16, uid: u32, gid: u32) {
    for i in 0..NODES_CAP {
        if nodes_at![i].used
            && nodes_at![i].mount_id == mount_id
            && nodes_at![i].file_id == file_id
        {
            nodes_at![i].mode = mode & 0o7777;
            nodes_at![i].uid = uid;
            nodes_at![i].gid = gid;
            // chmod on FFS2 rewrites an attached access ACL in the same
            // transaction; drop every cached ACL for this inode.
            nodes_at![i].acl_state = ACL_UNLOADED;
        }
    }
}

fn stat_of(idx: u32) -> Result<crate::mount::StatInfo, Error> {
    stat_info(idx).ok_or(Error::NotFound)
}

/// `chmod` on an already-resolved node.
pub unsafe fn chmod_node(idx: u32, mode: u16) -> Result<(), Error> {
    use crate::linux_abi::caps;
    mount_writable(idx)?;
    let auth = AuthView::current();
    let st = stat_of(idx)?;
    if auth.fsuid != st.uid && !auth.has_cap(caps::CAP_FOWNER) {
        return Err(Error::Perm);
    }
    let mut new_mode = mode & 0o7777;
    // An unprivileged owner cannot leave setgid set for a group it does not
    // belong to; Linux silently strips that bit unless CAP_FSETID applies.
    if !auth.has_cap(caps::CAP_FSETID)
        && new_mode & S_ISGID != 0
        && !auth.in_fs_group(st.gid)
    {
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
pub unsafe fn chown_node(idx: u32, uid: Option<u32>, gid: Option<u32>) -> Result<(), Error> {
    use crate::linux_abi::caps;
    mount_writable(idx)?;
    let auth = AuthView::current();
    let st = stat_of(idx)?;
    if !auth.has_cap(caps::CAP_CHOWN) {
        if auth.fsuid != st.uid {
            return Err(Error::Perm);
        }
        if let Some(u) = uid {
            if u != st.uid {
                return Err(Error::Perm);
            }
        }
        if let Some(g) = gid {
            if !auth.in_fs_group(g) {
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
/// FAT32 cannot store all three fields; its `mount::set_times`
/// implementation documents which field is persisted, and `stat` reports the
/// same value for the missing ones.  Symlink timestamps are supported on
/// memfs and FFS2 (the link inode has its own mtime); FAT32 has no
/// symlinks at all.
pub unsafe fn utimens_node(
    idx: u32,
    atime: mount::TimeSpec,
    mtime: mount::TimeSpec,
    utime_semantics: bool,
) -> Result<(), Error> {
    use crate::linux_abi::caps;
    mount_writable(idx)?;
    let auth = AuthView::current();
    let st = stat_of(idx)?;
    let n = node(idx).ok_or(Error::NotFound)?;
    if !auth.has_cap(caps::CAP_FOWNER) {
        let owner = auth.fsuid == st.uid;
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

unsafe fn find_child(parent: u32, name: &[u8]) -> Option<u32> {
    if parent as usize >= NODES_CAP {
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

unsafe fn cache_find(mount_id: u8, file_id: u64) -> Option<u32> {
    if mount_id == 0 {
        return None;
    }
    for i in 0..NODES_CAP {
        let n = &nodes_at![i];
        if n.used && n.mount_id == mount_id && n.file_id == file_id {
            return Some(i as u32);
        }
    }
    None
}

unsafe fn link_child(parent: u32, child: u32) {
    let c = &mut nodes_at![child as usize];
    c.parent = parent;
    c.next_sibling = nodes_at![parent as usize].first_child;
    nodes_at![parent as usize].first_child = child;
}

pub unsafe fn create_node(parent: u32, name: &[u8], is_dir: bool) -> Option<u32> {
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
    parent: u32,
    name: &[u8],
    is_dir: bool,
    mode: u16,
    uid: u32,
    gid: u32,
) -> Option<u32> {
    if name.is_empty() || name.len() >= NAME_MAX || parent as usize >= NODES_CAP {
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
pub unsafe fn mark_dev_dir(idx: u32) {
    if let Some(n) = node_mut(idx) {
        n.dev = DEVFS_DIR;
        n.writable = false;
    }
}

/// Create a devtmpfs subdirectory without going through the ordinary
/// `mkdir` path (which correctly rejects writes inside `/dev`).
pub unsafe fn create_dev_dir(parent: u32, name: &[u8]) -> Option<u32> {
    if node(parent).map(|n| n.dev == 0).unwrap_or(true) {
        return None;
    }
    let idx = create_node(parent, name, true)?;
    nodes_at![idx as usize].dev = DEVFS_DIR;
    nodes_at![idx as usize].writable = false;
    Some(idx)
}

/// Install one device node in a devtmpfs directory.  `id` is the devfs table
/// index (0-based); `Node::dev` stores it 1-based.  `mode` carries the
/// device row's permission bits (the type comes from `Node::dev`).
pub unsafe fn create_dev_node(
    parent: u32,
    name: &[u8],
    id: u8,
    mode: u16,
) -> Option<u32> {
    if node(parent).map(|n| n.dev == 0).unwrap_or(true) || name.is_empty() {
        return None;
    }
    let idx = create_node_meta(parent, name, false, mode & 0o7777, 0, 0)?;
    nodes_at![idx as usize].dev = id as u16 + 1;
    nodes_at![idx as usize].writable = false;
    Some(idx)
}

/// Remove one dynamic device node installed by a loadable module.
///
/// Static devtmpfs rows cannot be removed, and an open description pins the
/// node until its last close.  The caller (module unload) has already checked
/// the module's own open count, so a busy node here means a stale descriptor
/// the module refcount did not see and the unload must be refused.
pub unsafe fn remove_dev_node(idx: u32) -> Result<(), Error> {
    let Some(n) = node(idx) else {
        return Err(Error::NotFound);
    };
    if n.dev == 0 || n.dev == DEVFS_DIR || n.dev < crate::devfs::FIRST_DYNAMIC_DEV + 1 {
        return Err(Error::Invalid);
    }
    if n.open_refs != 0 {
        return Err(Error::Busy);
    }
    detach_node(idx);
    Ok(())
}

/// True for a device node that a loadable module installed (as opposed to the
/// fixed devtmpfs table).  Filesystem mutation paths use this to keep dynamic
/// module nodes out of the ordinary create/unlink surface.
pub fn node_is_dynamic_dev(idx: u32) -> bool {
    node(idx)
        .map(|n| n.dev >= crate::devfs::FIRST_DYNAMIC_DEV + 1)
        .unwrap_or(false)
}

/// Device table id for a device node, or `None` for files and devtmpfs
/// directories.
pub fn node_dev_id(idx: u32) -> Option<u8> {
    let n = node(idx)?;
    if n.dev == 0 || n.dev == DEVFS_DIR {
        None
    } else {
        Some((n.dev - 1) as u8)
    }
}

/// True for any node living in the synthetic devtmpfs (including its
/// directories).  The Linux ABI uses this to refuse ordinary file I/O.
pub fn node_is_dev(idx: u32) -> bool {
    node(idx).map(|n| n.dev != 0).unwrap_or(false)
}

/// True for a devtmpfs directory.
pub fn node_is_dev_dir(idx: u32) -> bool {
    node(idx).map(|n| n.dev == DEVFS_DIR).unwrap_or(false)
}

unsafe fn create_fs_node(
    parent: u32,
    mount_id: u8,
    file_id: u64,
    name: &[u8],
    is_dir: bool,
    size: u64,
    writable: bool,
    mode: u16,
    uid: u32,
    gid: u32,
) -> Option<u32> {
    // Every caller passes a component produced by `resolve_parent` or a
    // mount-table `EntryInfo`, both of which are bounded by `NAME_MAX - 1`
    // (255) usable bytes.  A longer name is a bug, not a name to shorten:
    // truncating here is exactly the bug that made a 200-byte FFS2 name
    // unreachable (the cached node held a name that did not exist on disk).
    if name.is_empty() || name.len() >= NAME_MAX {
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
    // `Node::name` stays NUL-terminated: the buffer is `[0; NAME_MAX]`, so
    // copying at most 255 bytes leaves the terminator in place.
    n.name[..name.len()].copy_from_slice(name);
    link_child(parent, idx);
    Some(idx)
}

unsafe fn detach_node(idx: u32) {
    if idx as usize >= NODES_CAP || !nodes_at![idx as usize].used || idx == 0 {
        return;
    }
    // POSIX unlink-while-open: keep the node (and memfs data) alive until the
    // last open description closes.  It is already invisible to path lookup
    // once unlinked from its parent.
    if !nodes_at![idx as usize].deleted && nodes_at![idx as usize].open_refs != 0 {
        let parent = nodes_at![idx as usize].parent;
        if parent != NO_NODE && (parent as usize) < NODES_CAP {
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
    if parent != NO_NODE && (parent as usize) < NODES_CAP {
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
    free_slot(idx);
}

// ---------------------------------------------------------------------------
// Memfs hard-link groups
//
// A memfs inode with N names has N VFS nodes.  `link_next` forms a circular
// list and `nlink` is N.  Data, size, capacity and metadata are replicated so
// every name continues to work through the existing node fields; mutations
// propagate through `mem_group_propagate`.
// ---------------------------------------------------------------------------

unsafe fn mem_group_remove(idx: u32) {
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
        if cur == idx || cur == NO_NODE || guard > NODES_CAP as u32 {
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
unsafe fn mem_group_propagate(src: u32) {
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
    while cur != src && cur != NO_NODE && guard <= NODES_CAP as u32 {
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
        // `NAME_MAX` is the capacity of a `Node` name including its NUL, and
        // it is also the FFS2/Linux limit; a component of 256 bytes or more
        // is rejected, never shortened.
        if comp.len() >= NAME_MAX {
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

unsafe fn step_component(cur: u32, comp: &[u8]) -> Result<u32, Error> {
    if cur as usize >= NODES_CAP || !nodes_at![cur as usize].used {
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

fn lookup_norm_cred(norm: &[u8], auth: &AuthView) -> Result<u32, Error> {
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
            check_search(cur, auth)?;
            cur = step_component(cur, comp)?;
        }
        Ok(cur)
    }
}

fn lookup_norm(norm: &[u8]) -> Result<u32, Error> {
    lookup_norm_cred(norm, &AuthView::current())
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

/// Absolute prefix for a relative path: the calling task's cwd as a canonical
/// path, or `/` when the task has no cwd (a kernel thread, or a native task
/// that never called `chdir`).  Returns `Err(NotFound)` when the recorded cwd
/// no longer exists, matching the Linux layer's generation check: a recycled
/// node slot must never alias a stale cwd.
fn cwd_prefix(out: &mut [u8; PATH_MAX]) -> Result<usize, Error> {
    let t = unsafe { crate::sched::current() };
    if t.is_null() {
        out[0] = b'/';
        return Ok(1);
    }
    let idx = unsafe { (*t).cwd };
    if idx == 0 {
        out[0] = b'/';
        return Ok(1);
    }
    if unsafe { !node_used(idx) || node_generation(idx) != Some((*t).cwd_gen) } {
        return Err(Error::NotFound);
    }
    let n = path_string(idx, out);
    if n == 0 {
        out[0] = b'/';
        return Ok(1);
    }
    // `path_string` stops at the end of `out`; a full buffer means the real
    // path is longer than PATH_MAX, and resolving a truncated prefix would
    // silently address the wrong directory.
    if n >= out.len() {
        return Err(Error::NameTooLong);
    }
    Ok(n)
}

/// Join a relative path onto the task's cwd.  Component normalisation is
/// left to `resolve_walk`, which is symlink-aware; this only produces the
/// absolute text and enforces the `WORK_PATH` bound, so an over-long
/// result is `NameTooLong` and never a truncated path.
fn join_cwd(path: &[u8], out: &mut [u8; WORK_PATH]) -> Result<usize, Error> {
    let mut base = [0u8; PATH_MAX];
    let blen = cwd_prefix(&mut base)?;
    let mut pos = blen;
    if pos == 0 || base[pos - 1] != b'/' {
        if pos >= out.len() {
            return Err(Error::NameTooLong);
        }
        out[..pos].copy_from_slice(&base[..pos]);
        out[pos] = b'/';
        pos += 1;
    } else {
        out[..pos].copy_from_slice(&base[..pos]);
    }
    if pos + path.len() > out.len() {
        return Err(Error::NameTooLong);
    }
    out[pos..pos + path.len()].copy_from_slice(path);
    Ok(pos + path.len())
}

fn parent_of_node(idx: u32) -> u32 {
    if idx == 0 {
        return 0;
    }
    match node(idx) {
        Some(n) if n.parent != NO_NODE => n.parent,
        _ => 0,
    }
}

pub fn is_symlink(idx: u32) -> bool {
    node(idx).map(|n| n.is_symlink).unwrap_or(false)
}

fn readlink_node(idx: u32, out: &mut [u8; PATH_MAX]) -> Result<usize, Error> {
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

/// Walk `path` and either return the final node (`want_parent == false`) or
/// the directory that contains the final component plus its name
/// (`want_parent == true`).  The final component is followed only when
/// `follow_final` says so; intermediate symlinks are always followed.
///
/// A path starting with `/` is walked as-is.  A relative path is prefixed
/// with the calling task's cwd, so `.`, `..` and bare names resolve the way
/// every native tool expects; a task with no cwd starts at `/`.
unsafe fn resolve_walk(
    path: &str,
    follow_final: bool,
    want_parent: bool,
    name_out: &mut [u8; NAME_MAX],
) -> Result<(u32, usize), Error> {
    let bytes = path.as_bytes();
    if bytes.is_empty() {
        return Err(Error::NotFound);
    }
    if bytes.len() >= WORK_PATH {
        return Err(Error::NameTooLong);
    }
    let mut buf = [0u8; WORK_PATH];
    let mut next = [0u8; WORK_PATH];
    let mut len;
    if bytes[0] == b'/' {
        buf[..bytes.len()].copy_from_slice(bytes);
        len = bytes.len();
    } else {
        let n = join_cwd(bytes, &mut buf)?;
        if n >= WORK_PATH {
            return Err(Error::NameTooLong);
        }
        len = n;
    }
    let mut pos = 0usize;
    let mut cur = 0u32;
    let mut depth = 0u32;
    let auth = AuthView::current();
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
        // A component may use the full 255-byte FFS2/Linux limit.  `NAME_MAX`
        // is the byte capacity including the NUL, so `len == NAME_MAX` is one
        // byte too long and must fail rather than be shortened.
        if comp.len() >= NAME_MAX {
            return Err(Error::NameTooLong);
        }
        check_search(cur, &auth)?;
        if want_parent && final_comp {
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

/// Result of the `openat2(2)` resolve walk.  A missing final component is
/// reported with its parent and name so `O_CREAT` can create it without
/// re-resolving the path (and without re-entering a symlink).
pub enum ResolveAt2 {
    Node(u32),
    Missing {
        parent: u32,
        name: [u8; NAME_MAX],
        name_len: usize,
    },
}

/// Walk `path` from `base` with the `openat2(2)` `RESOLVE_*` restrictions.
///
/// * `beneath` rejects an absolute path, an absolute symlink target, and a
///   `..` that would leave `base` (`EXDEV`).
/// * `in_root` treats `base` as `/`: absolute paths and absolute symlink
///   targets restart there and `..` clamps at it.
/// * `no_xdev` rejects every step that changes `mount_id` (`EXDEV`).
/// * `no_symlinks` rejects every symlink encountered (`ELOOP`).
///
/// Unlike the legacy textual path helpers this walk tracks the node it is
/// actually standing on, so symlink targets and mount crossings are checked
/// component by component.  It is the resolver behind `openat2` only; the
/// older syscalls keep their path-string contract.
pub unsafe fn resolve_at2(
    base: u32,
    path: &[u8],
    follow_final: bool,
    no_xdev: bool,
    no_symlinks: bool,
    beneath: bool,
    in_root: bool,
) -> Result<ResolveAt2, Error> {
    if path.is_empty() {
        return Err(Error::NotFound);
    }
    if path.len() >= WORK_PATH {
        return Err(Error::NameTooLong);
    }
    let mut buf = [0u8; WORK_PATH];
    let mut len;
    let mut cur;
    if path[0] == b'/' {
        if beneath {
            return Err(Error::CrossDevice);
        }
        if in_root {
            let mut i = 0usize;
            while i < path.len() && path[i] == b'/' {
                i += 1;
            }
            len = path.len() - i;
            buf[..len].copy_from_slice(&path[i..]);
            cur = base;
        } else {
            len = path.len();
            buf[..len].copy_from_slice(path);
            cur = 0;
        }
    } else {
        len = path.len();
        buf[..len].copy_from_slice(path);
        cur = base;
    }
    let auth = AuthView::current();
    let mut pos = 0usize;
    let mut symlinks = 0u32;
    let mut next = [0u8; WORK_PATH];
    loop {
        while pos < len && buf[pos] == b'/' {
            pos += 1;
        }
        if pos >= len {
            return Ok(ResolveAt2::Node(cur));
        }
        let start = pos;
        while pos < len && buf[pos] != b'/' {
            pos += 1;
        }
        let comp_len = pos - start;
        if comp_len >= NAME_MAX {
            return Err(Error::NameTooLong);
        }
        let mut comp = [0u8; NAME_MAX];
        comp[..comp_len].copy_from_slice(&buf[start..pos]);
        let comp = &comp[..comp_len];
        let mut q = pos;
        while q < len && buf[q] == b'/' {
            q += 1;
        }
        let final_comp = q >= len;

        if comp == b"." {
            continue;
        }
        if comp == b".." {
            if (beneath || in_root) && cur == base {
                if beneath {
                    return Err(Error::CrossDevice);
                }
                continue;
            }
            let parent = parent_of_node(cur);
            if no_xdev && node_mount(parent) != node_mount(cur) {
                return Err(Error::CrossDevice);
            }
            cur = parent;
            continue;
        }
        // Every component is resolved through a directory, so search
        // permission is required before the name.
        check_search(cur, &auth)?;
        let idx = match step_component(cur, comp) {
            Ok(i) => i,
            Err(Error::NotFound) if final_comp => {
                let mut name = [0u8; NAME_MAX];
                name[..comp_len].copy_from_slice(comp);
                return Ok(ResolveAt2::Missing {
                    parent: cur,
                    name,
                    name_len: comp_len,
                });
            }
            Err(e) => return Err(e),
        };
        if is_symlink(idx) {
            if no_symlinks {
                return Err(Error::Loop);
            }
            if final_comp && !follow_final {
                return Ok(ResolveAt2::Node(idx));
            }
            symlinks += 1;
            if symlinks > MAX_SYMLINK_DEPTH {
                return Err(Error::Loop);
            }
            let mut target = [0u8; PATH_MAX];
            let tlen = readlink_node(idx, &mut target)?;
            if tlen == 0 {
                return Err(Error::NotFound);
            }
            let rem_start = q;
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
            if target[0] == b'/' {
                if beneath {
                    return Err(Error::CrossDevice);
                }
                if in_root {
                    cur = base;
                } else {
                    if no_xdev && node_mount(0) != node_mount(cur) {
                        return Err(Error::CrossDevice);
                    }
                    cur = 0;
                }
            } else {
                cur = parent_of_node(idx);
            }
            buf[..total].copy_from_slice(&next[..total]);
            len = total;
            pos = 0;
            continue;
        }
        if no_xdev && node_mount(cur) != node_mount(idx) {
            return Err(Error::CrossDevice);
        }
        if final_comp {
            return Ok(ResolveAt2::Node(idx));
        }
        cur = idx;
    }
}

/// Resolve a path, following the final symlink (open/stat/execve/chdir).
pub fn lookup_result(path: &str) -> Result<u32, Error> {
    let mut name = [0u8; NAME_MAX];
    unsafe { resolve_walk(path, true, false, &mut name).map(|(idx, _)| idx) }
}

/// Resolve a path but return the final symlink itself when present
/// (`lstat`, `readlink`, `unlink`, `rename` source).
pub fn lookup_nofollow_result(path: &str) -> Result<u32, Error> {
    let mut name = [0u8; NAME_MAX];
    unsafe { resolve_walk(path, false, false, &mut name).map(|(idx, _)| idx) }
}

/// Resolve an absolute path while rejecting every symbolic-link component,
/// including the final one.  This is the atomic `O_NO_SYMLINKS` walk used by
/// whole-tree verification: it replaces a userland readlink() pass over every
/// parent prefix, so a path can never change between the check and the open.
pub fn lookup_nosymlink_result(path: &str) -> Result<u32, Error> {
    unsafe {
        match resolve_at2(0, path.as_bytes(), true, false, true, false, false)? {
            ResolveAt2::Node(idx) => Ok(idx),
            ResolveAt2::Missing { .. } => Err(Error::NotFound),
        }
    }
}

/// Resolve the parent directory of `path`, following symlinks in every
/// intermediate component but never the final name.  The final component is
/// copied into `name`.
pub unsafe fn resolve_parent(
    path: &str,
    name: &mut [u8; NAME_MAX],
) -> Result<(u32, usize), Error> {
    let (parent, n) = resolve_walk(path, true, true, name)?;
    if n == 0 {
        return Err(Error::Invalid);
    }
    Ok((parent, n))
}

pub unsafe fn lookup(path: &str) -> Option<u32> {
    lookup_result(path).ok()
}

unsafe fn lookup_parent_norm(norm: &[u8]) -> Result<(u32, &[u8]), Error> {
    let pos = match norm.iter().rposition(|&b| b == b'/') {
        Some(p) => p,
        None => return Err(Error::Invalid),
    };
    let name = &norm[pos + 1..];
    if name.is_empty() {
        return Err(Error::Invalid);
    }
    if name.len() >= NAME_MAX {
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

/// Read a directory's `system.posix_acl_default` value.  A corrupt value is an
/// error: Linux fails creation (`posix_acl_create`) rather than silently
/// falling back to umask-filtered mode bits.
unsafe fn parent_default_acl(parent: u32) -> Result<Option<PosixAcl>, Error> {
    let n = node(parent).ok_or(Error::NotFound)?;
    if n.mount_id == 0 || n.dev != 0 {
        return Ok(None);
    }
    let mut buf = [0u8; ACL_XATTR_MAX_SIZE];
    match mount::xattr_get(
        n.mount_id,
        n.file_id,
        b"system.posix_acl_default",
        &mut buf,
    ) {
        Ok(Some(len)) if len <= ACL_XATTR_MAX_SIZE => match PosixAcl::decode(&buf[..len]) {
            Ok(acl) => Ok(Some(acl)),
            Err(_) => Err(Error::Io),
        },
        Ok(Some(_)) => Err(Error::Io),
        Ok(None) | Err(Error::Unsupported) | Err(Error::NotFound) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Ownership for a new child: caller fsuid plus the setgid-parent group rule.
unsafe fn new_child_owner(parent: u32, auth: &AuthView) -> (u32, u32) {
    let (pmode, pgid) = match node(parent) {
        Some(p) => (p.mode, p.gid),
        None => (0o755, auth.fsgid),
    };
    let gid = if pmode & S_ISGID != 0 {
        pgid
    } else {
        auth.fsgid
    };
    (auth.fsuid, gid)
}

/// Creation metadata: Linux `posix_acl_create` order is default-ACL
/// inheritance before mode selection, and the umask is not applied when the
/// parent has a default ACL.  The filesystem create stores the inherited
/// access/default ACLs; the returned mode is the pre-inheritance request and
/// is replaced by the on-disk metadata through `refresh_node_meta`.
///
/// A setgid parent supplies the child group and keeps S_ISGID on new
/// directories.
unsafe fn new_child_meta_mode(
    parent: u32,
    is_dir: bool,
    requested: u16,
) -> Result<(u16, u32, u32), Error> {
    let auth = AuthView::current();
    let (pmode, pgid) = match node(parent) {
        Some(p) => (p.mode, p.gid),
        None => (0o755, auth.fsgid),
    };
    let default_acl = parent_default_acl(parent)?;
    let mut mode = if default_acl.is_some() {
        requested & 0o7777
    } else {
        auth.apply_umask(requested & 0o7777)
    };
    let gid = if pmode & S_ISGID != 0 {
        if is_dir {
            mode |= S_ISGID;
        }
        pgid
    } else {
        auth.fsgid
    };
    Ok((mode, auth.fsuid, gid))
}

unsafe fn mkdir_step(cur: u32, comp: &[u8]) -> Result<u32, Error> {
    mkdir_step_mode(cur, comp, 0o777)
}

unsafe fn mkdir_step_mode(cur: u32, comp: &[u8], requested: u16) -> Result<u32, Error> {
    if cur as usize >= NODES_CAP || !nodes_at![cur as usize].used {
        return Err(Error::NotFound);
    }
    if !nodes_at![cur as usize].is_dir {
        return Err(Error::NotDirectory);
    }
    let auth = AuthView::current();
    check_search(cur, &auth)?;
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
                check_dir_mutate(cur, &auth)?;
                let (mode, uid, gid) = new_child_meta_mode(cur, true, requested)?;
                let id = mount::create_entry(m, parent_id, comp, true, mode, uid, gid)?;
                let ro = mount::is_read_only(m);
                let node = create_fs_node(cur, m, id, comp, true, 0, !ro, mode, uid, gid)
                    .ok_or(Error::NoSpace)?;
                // Default-ACL inheritance may clamp the mode after creation.
                refresh_node_meta(node);
                Ok(node)
            }
            Err(e) => Err(e),
        }
    } else if let Some(idx) = find_child(cur, comp) {
        if !nodes_at![idx as usize].is_dir {
            return Err(Error::NotDirectory);
        }
        Ok(idx)
    } else {
        check_dir_mutate(cur, &auth)?;
        let (mode, uid, gid) = new_child_meta_mode(cur, true, requested)?;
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

pub unsafe fn mkdir_p(path: &str) -> Result<u32, &'static str> {
    let mut buf = [0u8; PATH_MAX];
    let n = normalize_into(path, &mut buf).map_err(|_| "bad path")?;
    let mut cur = 0u32;
    for comp in buf[1..n].split(|&b| b == b'/') {
        if comp.is_empty() {
            continue;
        }
        cur = mkdir_step(cur, comp).map_err(|_| "mkdir failed")?;
    }
    Ok(cur)
}

/// Error-preserving directory creation for syscalls.
pub unsafe fn mkdir_result(path: &str) -> Result<u32, Error> {
    mkdir_result_mode(path, 0o777)
}

/// `mkdir(2)` with the caller's requested mode.  Intermediate components of a
/// multi-level path use the usual 0777 & ~umask default.  Creation walks the
/// parent path recursively, so a symlink in an intermediate component is
/// followed exactly as it would be for open.
pub unsafe fn mkdir_result_mode(path: &str, requested: u16) -> Result<u32, Error> {
    let p = path.trim_end_matches('/');
    if p.is_empty() || p == "/" {
        return Ok(0);
    }
    // Linux accepts a trailing `.` or `..` component and reports EEXIST once
    // the directory exists; Qt's QDir::mkpath(".") relies on that shape
    // (`mkdir("<dir>/.")` then stat).  Without this, a perfectly ordinary
    // mkpath fails and the caller cannot create its runtime directory.
    if p == "." || p == ".." || p.ends_with("/.") || p.ends_with("/..") {
        if let Ok(idx) = lookup_result(p) {
            if is_dir(idx) {
                return Ok(idx);
            }
            return Err(Error::NotDirectory);
        }
        // A trailing `.`/`..` whose target does not exist is ENOENT, the same
        // answer Linux gives: no new name is being created.
        return Err(Error::NotFound);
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

unsafe fn mkdir_one(parent: u32, name: &[u8], requested: u16) -> Result<u32, Error> {
    if let Ok(idx) = step_component(parent, name) {
        if is_dir(idx) {
            return Ok(idx);
        }
        if is_symlink(idx) {
            return Err(Error::Exists);
        }
        return Err(Error::NotDirectory);
    }
    let auth = AuthView::current();
    check_dir_mutate(parent, &auth)?;
    landlock_fs(parent, crate::landlock::ACCESS_FS_MAKE_DIR)?;
    let (mode, uid, gid) = new_child_meta_mode(parent, true, requested)?;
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
        let node = create_fs_node(parent, m, id, name, true, 0, !ro, mode, uid, gid)
            .ok_or(Error::NoSpace)?;
        refresh_node_meta(node);
        Ok(node)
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

pub unsafe fn create_file_p(path: &str) -> Result<u32, &'static str> {
    create_file_result(path).map_err(|_| "create failed")
}

pub unsafe fn create_file_result(path: &str) -> Result<u32, Error> {
    create_file_mode_result(path, 0o666)
}

/// Create a regular file in an already-resolved parent directory.  This is
/// the final step of `openat2(O_CREAT)` after the resolve walk reported a
/// missing name; it avoids re-resolving the directory through a path string.
pub unsafe fn create_file_in(
    parent: u32,
    name: &[u8],
    requested: u16,
) -> Result<u32, Error> {
    if name.is_empty() || name.len() >= NAME_MAX || name.contains(&b'/') {
        return Err(Error::InvalidName);
    }
    if !nodes_at![parent as usize].used || !nodes_at![parent as usize].is_dir {
        return Err(Error::NotDirectory);
    }
    let auth = AuthView::current();
    check_dir_mutate(parent, &auth)?;
    landlock_fs(parent, crate::landlock::ACCESS_FS_MAKE_REG)?;
    let (mode, uid, gid) = new_child_meta_mode(parent, false, requested)?;
    if nodes_at![parent as usize].dev != 0 {
        return Err(Error::ReadOnly);
    }
    let m = nodes_at![parent as usize].mount_id;
    let node = if m != 0 {
        let id = mount::create_entry(
            m,
            nodes_at![parent as usize].file_id,
            name,
            false,
            mode,
            uid,
            gid,
        )?;
        let ro = mount::is_read_only(m);
        let node = create_fs_node(parent, m, id, name, false, 0, !ro, mode, uid, gid)
            .ok_or(Error::NoSpace)?;
        refresh_node_meta(node);
        crate::inotify::notify(parent, crate::inotify::IN_CREATE, 0, name);
        node
    } else {
        let node = create_node_meta(parent, name, false, mode, uid, gid)
            .ok_or(Error::NoSpace)?;
        crate::inotify::notify(parent, crate::inotify::IN_CREATE, 0, name);
        node
    };
    Ok(node)
}

/// `open(O_CREAT)` with the caller's requested mode, filtered by umask.
pub unsafe fn create_file_mode_result(path: &str, requested: u16) -> Result<u32, Error> {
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
    let auth = AuthView::current();
    check_dir_mutate(parent, &auth)?;
    landlock_fs(parent, crate::landlock::ACCESS_FS_MAKE_REG)?;
    let (mode, uid, gid) = new_child_meta_mode(parent, false, requested)?;
    if nodes_at![parent as usize].dev != 0 {
        return Err(Error::ReadOnly);
    }
    let m = nodes_at![parent as usize].mount_id;
    if m != 0 {
        let id = mount::create_entry(m, nodes_at![parent as usize].file_id, &name, false, mode, uid, gid)?;
        let ro = mount::is_read_only(m);
        let node = create_fs_node(parent, m, id, &name, false, 0, !ro, mode, uid, gid)
            .ok_or(Error::NoSpace)?;
        refresh_node_meta(node);
        crate::inotify::notify(parent, crate::inotify::IN_CREATE, 0, &name);
        Ok(node)
    } else {
        let node = create_node_meta(parent, &name, false, mode, uid, gid)
            .ok_or(Error::NoSpace)?;
        crate::inotify::notify(parent, crate::inotify::IN_CREATE, 0, &name);
        Ok(node)
    }
}

/// `open(O_CREAT | O_EXCL)`: create only when the final name does not exist.
///
/// The lookup and creation are serialized against other exclusive creators by
/// `EXCL_CREATE_LOCK`, so two `O_EXCL` callers cannot both observe the name as
/// free.  An ordinary `O_CREAT` caller does not take this lock; the native
/// package-manager lock is the only current user and it is the only writer of
/// `var/lib/pkg/.lock`.
pub unsafe fn create_file_exclusive_result(path: &str, requested: u16) -> Result<u32, Error> {
    static EXCL_CREATE_LOCK: IrqSpinLock = IrqSpinLock::new();
    let _g = EXCL_CREATE_LOCK.lock();
    match lookup_nofollow_result(path) {
        Ok(_) => return Err(Error::Exists),
        Err(Error::NotFound) => {}
        Err(e) => return Err(e),
    }
    create_file_mode_result(path, requested)
}

/// Create a symbolic link at `linkpath`.  `target` is stored verbatim and is
/// resolved later; it may be relative or absolute and may dangle.
pub unsafe fn symlink_result(target: &str, linkpath: &str) -> Result<u32, Error> {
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
    let auth = AuthView::current();
    check_dir_mutate(parent, &auth)?;
    landlock_fs(parent, crate::landlock::ACCESS_FS_MAKE_SYM)?;
    // Linux symlink mode is 0777 and is not filtered by umask; symlinks do
    // not inherit access/default ACLs.  The owner and group still follow the
    // caller and the parent setgid rule.
    let (uid, gid) = new_child_owner(parent, &auth);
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
    hard_link_node(src, newpath)
}

/// Hard-link an already-resolved source node to `newpath`.
///
/// This is the `linkat(2)` `AT_EMPTY_PATH` path: the source is the object
/// behind an open descriptor, so there is no pathname to resolve.  The
/// directory/`nlink`/error rules are identical to `hard_link_result`.
pub unsafe fn hard_link_node(src: u32, newpath: &str) -> Result<(), Error> {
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
    let auth = AuthView::current();
    check_dir_mutate(parent, &auth)?;
    landlock_fs(src, crate::landlock::ACCESS_FS_REFER)?;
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
            if cur == src || cur == NO_NODE || guard > NODES_CAP as u32 {
                break;
            }
        }
    }
    crate::inotify::notify(parent, crate::inotify::IN_CREATE, 0, &name);
    Ok(())
}

/// Read a symlink target.  `readlink(2)` returns the bytes without NUL and
/// truncates to the caller's buffer rather than failing.
pub fn readlink_result(idx: u32, out: &mut [u8]) -> Result<usize, Error> {
    if !is_symlink(idx) {
        return Err(Error::Invalid);
    }
    let mut target = [0u8; PATH_MAX];
    let n = readlink_node(idx, &mut target)?;
    let take = n.min(out.len());
    out[..take].copy_from_slice(&target[..take]);
    Ok(take)
}

pub unsafe fn write_node(idx: u32, data: &[u8]) -> Result<(), &'static str> {
    write_node_result(idx, data).map_err(|_| "write failed")
}unsafe fn notify_modify(idx: u32) {
    crate::inotify::notify(idx, crate::inotify::IN_MODIFY, 0, b"");
    let parent = nodes_at![idx as usize].parent;
    if parent != NO_NODE && (parent as usize) < NODES_CAP {
        let mut name = [0u8; NAME_MAX];
        let n = name_of(&nodes_at![idx as usize]).len();
        name[..n].copy_from_slice(&name_of(&nodes_at![idx as usize])[..n]);
        crate::inotify::notify(parent, crate::inotify::IN_MODIFY, 0, &name[..n]);
    }
}

/// Data change on a memfs inode: mtime and ctime advance.  atime is left for
/// explicit `utimensat`/create; FerrumOS does not implement read-atime updates.
unsafe fn stamp_memfs_write(idx: u32) {
    let now = crate::rtc::unix_seconds();
    nodes_at![idx as usize].mtime = now;
    nodes_at![idx as usize].ctime = now;
    mem_group_propagate(idx);
}

pub unsafe fn write_node_result(idx: u32, data: &[u8]) -> Result<(), Error> {
    write_node_result_common(idx, data, true)
}

/// Internal content replacement.  `check_access` is false only for
/// `ftruncate(2)` on an already-open writable description: POSIX authorizes
/// that from the description, and wlroots deliberately `fchmod(fd, 0)`s its
/// keymap shm file before truncating it.
unsafe fn write_node_result_common(
    idx: u32,
    data: &[u8],
    check_access: bool,
) -> Result<(), Error> {
    if idx as usize >= NODES_CAP || !nodes_at![idx as usize].used {
        return Err(Error::NotFound);
    }
    if check_access {
        check_node_access(idx, MAY_WRITE)?;
    }
    if crate::swap::is_busy_node(idx, nodes_at![idx as usize].generation) {
        return Err(Error::Busy);
    }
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
            // The file's content changed outside the cache.  Drop every cached
            // page; a live mapping keeps its old bytes until unmapped (no
            // reverse map), new faults re-read the new content.
            pagecache_invalidate_node(idx);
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
    idx: u32,
    offset: u64,
    data: &[u8],
) -> Result<(), Error> {
    write_node_at_common(idx, offset, data, true)
}

/// Kernel-internal write that bypasses the caller's DAC check.  The BSD
/// accounting path runs at process exit and must append a record to a
/// root-owned file regardless of the exiting process's uid, exactly as
/// Linux's `kernel_write` on the accounting `struct file` does.  Node
/// validity, mount writability and size bounds are still enforced.
pub unsafe fn write_node_at_kernel(
    idx: u32,
    offset: u64,
    data: &[u8],
) -> Result<(), Error> {
    write_node_at_common(idx, offset, data, false)
}

unsafe fn write_node_at_common(
    idx: u32,
    offset: u64,
    data: &[u8],
    check_access: bool,
) -> Result<(), Error> {
    if idx as usize >= NODES_CAP || !nodes_at![idx as usize].used {
        return Err(Error::NotFound);
    }
    if check_access {
        check_node_access(idx, MAY_WRITE)?;
    }
    if crate::swap::is_busy_node(idx, nodes_at![idx as usize].generation) {
        return Err(Error::Busy);
    }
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
    // A filesystem with no partial-write primitive falls back to a bounded
    // whole-file read-modify-replace.  Every mounted filesystem implements
    // `write_at` today, so this path is dead; it is kept as the safety net for
    // a future driver without one.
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
    // A direct write supersedes any cached page in the range.  Invalidating
    // the whole node is conservative but keeps the cache simple and coherent.
    pagecache_invalidate_node(idx);
    notify_modify(idx);
    Ok(())
}

pub unsafe fn truncate_node_result(idx: u32, size: u64) -> Result<(), Error> {
    if idx as usize >= NODES_CAP || !nodes_at![idx as usize].used {
        return Err(Error::NotFound);
    }
    check_node_access(idx, MAY_WRITE)?;
    truncate_node_open_result(idx, size)
}

/// `fallocate` through an open writable file description on an FFS2 mount.
///
/// Only regular files backed by a real block filesystem can preallocate;
/// memfs has no reserved-block concept beyond its heap buffer.  `keep_size`
/// keeps the reported size but requires the range to be inside the file,
/// because an FFS2 inode cannot describe allocated blocks past EOF.
pub unsafe fn fallocate_node_open_result(
    idx: u32,
    offset: u64,
    len: u64,
    keep_size: bool,
) -> Result<(), Error> {
    if idx as usize >= NODES_CAP || !nodes_at![idx as usize].used {
        return Err(Error::NotFound);
    }
    let (is_dir, dev, mount_id, file_id, is_symlink) = {
        let n = &nodes_at![idx as usize];
        (n.is_dir, n.dev, n.mount_id, n.file_id, n.is_symlink)
    };
    if is_dir {
        return Err(Error::IsDirectory);
    }
    if dev != 0 {
        return Err(Error::NoDevice);
    }
    if is_symlink {
        return Err(Error::Unsupported);
    }
    if mount_id == 0 {
        return Err(Error::Unsupported);
    }
    mount_writable(idx)?;
    mount::fallocate_file(mount_id, file_id, offset, len, keep_size)
}

/// `fallocate(PUNCH_HOLE|KEEP_SIZE)` through an open writable description.
pub unsafe fn punch_hole_node_open_result(
    idx: u32,
    offset: u64,
    len: u64,
) -> Result<(), Error> {
    if idx as usize >= NODES_CAP || !nodes_at![idx as usize].used {
        return Err(Error::NotFound);
    }
    let (is_dir, dev, mount_id, file_id, is_symlink) = {
        let n = &nodes_at![idx as usize];
        (n.is_dir, n.dev, n.mount_id, n.file_id, n.is_symlink)
    };
    if is_dir {
        return Err(Error::IsDirectory);
    }
    if dev != 0 {
        return Err(Error::NoDevice);
    }
    if is_symlink {
        return Err(Error::Unsupported);
    }
    if mount_id == 0 {
        return Err(Error::Unsupported);
    }
    mount_writable(idx)?;
    mount::punch_hole_file(mount_id, file_id, offset, len)
}

/// Truncate through an already-open writable file description.
///
/// POSIX/Linux authorize `ftruncate(2)` from the open file description's
/// access mode; a later `fchmod(fd, 0)` must not revoke it.  wlroots relies on
/// exactly that sequence for its keymap shm file, so the path-based DAC check
/// (which belongs to `truncate(2)`) is deliberately not repeated here.  The
/// caller has already validated `O_WRONLY`/`O_RDWR`; the mount read-only
/// policy still applies.
pub unsafe fn truncate_node_open_result(idx: u32, size: u64) -> Result<(), Error> {
    if idx as usize >= NODES_CAP || !nodes_at![idx as usize].used {
        return Err(Error::NotFound);
    }
    if !crate::landlock::check_truncate(idx) {
        return Err(Error::Access);
    }
    if crate::swap::is_busy_node(idx, nodes_at![idx as usize].generation) {
        return Err(Error::Busy);
    }
    mount_writable(idx)?;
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
        return write_node_result_common(idx, &buf, false);
    }
    mount::truncate_file(mount_id, file_id, size)?;
    nodes_at![idx as usize].size = size;
    // Pages beyond the new EOF can never be served again; the page that now
    // contains EOF has its tail zeroed.  Mapped stale pages are marked
    // removed and freed after their last mapping drops.
    pagecache_truncate_node(idx, size);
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
    let auth = AuthView::current();
    check_dir_mutate(parent, &auth)?;
    let ll_access = if nodes_at![idx as usize].is_dir {
        crate::landlock::ACCESS_FS_REMOVE_DIR
    } else {
        crate::landlock::ACCESS_FS_REMOVE_FILE
    };
    landlock_fs(parent, ll_access)?;
    if !sticky_allows(parent, idx, &auth) {
        return Err(Error::Perm);
    }
    if nodes_at![idx as usize].dev != 0 {
        return Err(Error::ReadOnly);
    }
    if crate::swap::is_busy_node(idx, nodes_at![idx as usize].generation) {
        return Err(Error::Busy);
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
        pagecache_invalidate_node(idx);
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
    pagecache_invalidate_node(idx);
    detach_node(idx);
    Ok(())
}

/// Rename or move `old` to `new` on one filesystem.  Existing files at the
/// destination are replaced; directories are not replaced.  The VFS node
/// cache is updated so an open node remains valid across the rename.
pub unsafe fn rename_result(old: &str, new: &str) -> Result<(), Error> {
    rename_flags(old, new, RenameMode::Replace)
}

/// Which `renameat2(2)` variant to perform.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum RenameMode {
    /// Plain `rename(2)`: an existing destination is replaced.
    Replace,
    /// `RENAME_NOREPLACE`: an existing destination yields `EEXIST`.
    NoReplace,
    /// `RENAME_EXCHANGE`: the two names are swapped atomically.
    Exchange,
}

/// `renameat2(2)` with the flags this VFS can honour.
///
/// `noreplace` is the one rename flag every filesystem can honour without
/// extra on-disk state: the destination must not exist, and the check must be
/// atomic with the rename.  It was previously rejected with `EINVAL`, which
/// broke `mv -n`, `mv -T` and the `renameat2(NOREPLACE)` calls modern
/// package managers and `systemd`'s atomic-write path rely on.
///
/// The atomicity comes free here: the whole VFS tree is protected by one lock
/// (`nodes_at!`), so testing the destination and moving the entry cannot
/// interleave with another rename.  `RENAME_EXCHANGE` is implemented as a
/// three-step swap that is likewise unobservable from outside the lock, with
/// full rollback if a step fails.
pub unsafe fn rename_flags(old: &str, new: &str, mode: RenameMode) -> Result<(), Error> {
    let noreplace = mode == RenameMode::NoReplace;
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
    if crate::swap::is_busy_node(idx, nodes_at![idx as usize].generation) {
        return Err(Error::Busy);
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
    let auth = AuthView::current();
    check_dir_mutate(sp, &auth)?;
    check_dir_mutate(dp, &auth)?;
    landlock_fs(sp, crate::landlock::ACCESS_FS_REFER)?;
    landlock_fs(dp, crate::landlock::ACCESS_FS_REFER)?;
    if !sticky_allows(sp, idx, &auth) {
        return Err(Error::Perm);
    }
    if let Ok(dst) = step_component(dp, dname) {
        if dst != idx && crate::swap::is_busy_node(dst, nodes_at![dst as usize].generation) {
            return Err(Error::Busy);
        }
        if dst != idx && !sticky_allows(dp, dst, &auth) {
            return Err(Error::Perm);
        }
    }
    // RENAME_NOREPLACE: the caller wants to be told the destination is taken
    // rather than have it silently replaced.  Test it under the same lock the
    // move takes, so the answer cannot go stale before the rename.
    if noreplace {
        if let Ok(dst) = step_component(dp, dname) {
            if dst != idx {
                return Err(Error::Exists);
            }
        }
    }
    if mode == RenameMode::Exchange {
        return exchange_entries(sp, sname, dp, dname, idx);
    }
    if sm == 0 {
        // Memfs/initrd tree: only same-directory renames are supported.
        if sp != dp {
            return Err(Error::Unsupported);
        }
        if let Some(dst) = find_child(dp, dname) {
            if dst != idx {
                // POSIX rename replaces a non-directory destination.  Git's
                // lockfile commit (config.lock -> config) relies on this, as
                // do editors and package managers.  Keep an open destination
                // alive through its file description exactly like unlink.
                if nodes_at![dst as usize].is_dir {
                    return Err(Error::Exists);
                }
                crate::inotify::notify(dp, crate::inotify::IN_DELETE, 0, dname);
                crate::inotify::delete_node(dst);
                pagecache_invalidate_node(dst);
                detach_node(dst);
            }
        }
        let cookie = crate::inotify::next_cookie();
        crate::inotify::notify(sp, crate::inotify::IN_MOVED_FROM, cookie, sname);
        let n = &mut nodes_at![idx as usize];
        n.name = [0; NAME_MAX];
        n.name[..dname.len()].copy_from_slice(dname);
        crate::inotify::notify(dp, crate::inotify::IN_MOVED_TO, cookie, dname);
        pagecache_invalidate_node(idx);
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
    let new_file_id = mount::rename(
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
    // FAT identifies an entry by its directory slot; a rename that needs a
    // longer slot run moves it, so the node must adopt the new id or later
    // lookups would create a second node for the same file (a ghost `ls`
    // entry) and this node's reads would hit a deleted slot.
    if let Some(id) = new_file_id {
        n.file_id = id;
    }
    n.name = [0; NAME_MAX];
    n.name[..dname.len()].copy_from_slice(dname);
    crate::inotify::notify(dp, crate::inotify::IN_MOVED_TO, cookie, dname);
    // Rename itself does not change file content and the cache key is the
    // inode id, but invalidating here also covers a replace/namespace move
    // and matches the conservative coherency rule in docs/MEMORY.md.
    pagecache_invalidate_node(idx);
    Ok(())
}

/// Atomic swap for `RENAME_EXCHANGE`.
///
/// Both names must already exist; an absent destination is `ENOENT`, which is
/// what Linux returns (unlike plain `rename`, which creates it).  Caller has
/// already validated permissions, same-mount and that neither entry is the
/// mount root.
///
/// Memfs swaps the two node records' names in place, which is genuinely
/// atomic because the lock is held for the whole operation.  A mounted
/// filesystem has no "swap two directory entries" primitive, so the swap is
/// done as move-away / move-in / move-back under the same lock, and any
/// failure is rolled back to the original names before the error is returned.
/// The intermediate state is not observable by another task because every
/// path lookup takes the same tree lock.
unsafe fn exchange_entries(
    sp: u32,
    sname: &[u8],
    dp: u32,
    dname: &[u8],
    idx: u32,
) -> Result<(), Error> {
    let dst = match step_component(dp, dname) {
        Ok(d) if d != idx => d,
        Ok(_) => return Err(Error::InvalidName),
        Err(Error::NotFound) => return Err(Error::NotFound),
        Err(e) => return Err(e),
    };
    if is_dir(idx) != is_dir(dst) {
        // Linux requires both names to be of the same type for an exchange.
        return Err(Error::IsDirectory);
    }
    let sm = nodes_at![sp as usize].mount_id;
    if sm == 0 {
        // A name swap is just the two node records exchanging names.
        let cookie = crate::inotify::next_cookie();
        crate::inotify::notify(sp, crate::inotify::IN_MOVED_FROM, cookie, sname);
        crate::inotify::notify(dp, crate::inotify::IN_MOVED_FROM, cookie, dname);
        let a_name = nodes_at![idx as usize].name;
        let b_name = nodes_at![dst as usize].name;
        nodes_at![idx as usize].name = b_name;
        nodes_at![dst as usize].name = a_name;
        crate::inotify::notify(sp, crate::inotify::IN_MOVED_TO, cookie, &b_name[..name_field_len(&b_name)]);
        crate::inotify::notify(dp, crate::inotify::IN_MOVED_TO, cookie, &a_name[..name_field_len(&a_name)]);
        pagecache_invalidate_node(idx);
        pagecache_invalidate_node(dst);
        return Ok(());
    }
    if mount::root_node(sm) == Some(idx) || mount::root_node(sm) == Some(dst) {
        return Err(Error::Busy);
    }
    // Three-step swap on a real filesystem.  A scratch name is derived from
    // the destination so it stays inside the same directory and cannot
    // collide with a name the caller chose (it is checked and retried).
    let mut scratch = [0u8; NAME_MAX];
    let mut scratch_len = 0usize;
    for attempt in 0u32..8 {
        let want = match fmt_scratch(&mut scratch, dname, attempt) {
            Some(n) => n,
            None => return Err(Error::NameTooLong),
        };
        if step_component(dp, &scratch[..want]) == Err(Error::NotFound) {
            scratch_len = want;
            break;
        }
    }
    if scratch_len == 0 {
        return Err(Error::Exists);
    }
    let scratch = &scratch[..scratch_len];
    let sdir = nodes_at![sp as usize].file_id;
    let ddir = nodes_at![dp as usize].file_id;
    // Step 1: park the destination under the scratch name.  `dname` is now
    // free and `scratch` names the destination node.
    let _ = mount::rename(sm, ddir, dname, ddir, scratch)?;
    // Step 2: move the source onto the destination's old name.
    if let Err(e) = mount::rename(sm, sdir, sname, ddir, dname) {
        // Nothing has moved to `dname` yet, so undoing is one rename: the
        // destination goes back from `scratch` to `dname`.
        let _ = mount::rename(sm, ddir, scratch, ddir, dname);
        return Err(e);
    }
    // Step 3: the parked destination takes the source's old name.
    //
    // If this fails the state is `dname -> source`, `scratch -> dest`,
    // `sname` free.  The source is already correct, so the only repair
    // needed is `scratch -> sname`.  Renaming `dname` anywhere here would
    // replace the entry that holds the destination and unlink it, which is
    // why the first draft of this rollback lost the destination node.
    if let Err(e) = mount::rename(sm, ddir, scratch, sdir, sname) {
        if mount::rename(sm, ddir, scratch, sdir, sname).is_err() {
            // The destination is still reachable under the scratch name and
            // the source is under its own.  Report the failure rather than
            // claim a swap that did not finish.
            crate::kprintln!(
                "vfs: rename exchange left '{}' under a scratch name: {:?}",
                scratch_str(scratch),
                e
            );
        }
        return Err(e);
    }
    // Both nodes are now under the other's old name.  Re-resolve both ids:
    // a filesystem that names an entry by its directory slot (FAT) may have
    // relocated either entry during the swap.
    let a_parent = nodes_at![idx as usize].parent;
    let a_name = nodes_at![idx as usize].name;
    let b_parent = nodes_at![dst as usize].parent;
    let b_name = nodes_at![dst as usize].name;
    let b_pid = nodes_at![b_parent as usize].file_id;
    let a_pid = nodes_at![a_parent as usize].file_id;
    let bn = name_field_len(&b_name);
    let an = name_field_len(&a_name);
    let new_a = mount::lookup(sm, b_pid, &b_name[..bn]).ok().map(|e| e.id);
    let new_b = mount::lookup(sm, a_pid, &a_name[..an]).ok().map(|e| e.id);
    if let Some(id) = new_a {
        nodes_at![idx as usize].file_id = id;
    }
    if let Some(id) = new_b {
        nodes_at![dst as usize].file_id = id;
    }
    {
        let n = &mut nodes_at![idx as usize];
        n.parent = b_parent;
        n.name = b_name;
    }
    {
        let n = &mut nodes_at![dst as usize];
        n.parent = a_parent;
        n.name = a_name;
    }
    let cookie = crate::inotify::next_cookie();
    crate::inotify::notify(sp, crate::inotify::IN_MOVED_FROM, cookie, sname);
    crate::inotify::notify(dp, crate::inotify::IN_MOVED_FROM, cookie, dname);
    crate::inotify::notify(sp, crate::inotify::IN_MOVED_TO, cookie, dname);
    crate::inotify::notify(dp, crate::inotify::IN_MOVED_TO, cookie, sname);
    pagecache_invalidate_node(idx);
    pagecache_invalidate_node(dst);
    Ok(())
}

/// Length of a fixed-width NUL-padded name field.
fn name_field_len(name: &[u8; NAME_MAX]) -> usize {
    name.iter().position(|&b| b == 0).unwrap_or(NAME_MAX)
}

/// Render a raw name field for a diagnostic line.
fn scratch_str(name: &[u8]) -> &str {
    core::str::from_utf8(name).unwrap_or("?")
}

/// Build `.<dest>.ferrum-swap<N>` for the exchange scratch entry.
fn fmt_scratch(out: &mut [u8; NAME_MAX], dname: &[u8], attempt: u32) -> Option<usize> {
    let suffix = b".ferrum-swap";
    let mut n = 0usize;
    let mut push = |b: u8, n: &mut usize| -> bool {
        if *n >= NAME_MAX - 8 {
            return false;
        }
        out[*n] = b;
        *n += 1;
        true
    };
    if !push(b'.', &mut n) {
        return None;
    }
    for &b in dname {
        if !push(b, &mut n) {
            return None;
        }
    }
    for &b in suffix {
        if !push(b, &mut n) {
            return None;
        }
    }
    let mut digits = [0u8; 4];
    let mut d = 0usize;
    let mut v = attempt;
    loop {
        digits[d] = b'0' + (v % 10) as u8;
        d += 1;
        v /= 10;
        if v == 0 || d == digits.len() {
            break;
        }
    }
    while d > 0 {
        d -= 1;
        if !push(digits[d], &mut n) {
            return None;
        }
    }
    Some(n)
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
    mount_volume_flags(volume, point, kind, rw, false, false, snapshot)
}

/// [`mount_volume`] with the `nosuid`/`noexec` mount-policy bits.  The existing
/// native and Linux entry points call the wrapper with both bits clear; the
/// Linux `mount(2)` option parser must accept `MS_NOSUID`/`MS_NOEXEC` and call
/// this function (see docs/report: that parser lives in `kernel/src/linux.rs`).
pub unsafe fn mount_volume_flags(
    volume: usize,
    point: &str,
    kind: Option<FsKind>,
    rw: bool,
    nosuid: bool,
    noexec: bool,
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
    let result = mount_here(idx, volume, point, kind, rw, nosuid, noexec, snapshot);
    if result.is_err() && created {
        let _ = unlink_result(point);
    }
    result
}

unsafe fn mount_here(
    idx: u32,
    volume: usize,
    point: &str,
    kind: Option<FsKind>,
    rw: bool,
    nosuid: bool,
    noexec: bool,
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
    let (m, root_id) = mount::create_flagged(
        point, &source, kind, rw, nosuid, noexec, host_mount, host_file, snapshot,
    )?;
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

/// Publish a detached `fsmount(2)` object at an existing empty directory.
/// The target is validated exactly like `mount_here`: it must be a directory,
/// must not already be another mount's root, and must be empty.  The mount
/// record acquires its point and host identity only after those checks, so a
/// failed attach leaves no visible mount.
pub unsafe fn attach_mount(idx: u32, mount_id: u8, point: &str) -> Result<(), Error> {
    if idx as usize >= NODES_CAP || !nodes_at![idx as usize].used {
        return Err(Error::NotFound);
    }
    if !nodes_at![idx as usize].is_dir {
        return Err(Error::NotDirectory);
    }
    for m in 1..mount::MAX_MOUNTS {
        if mount::root_node(m as u8) == Some(idx) {
            return Err(Error::Exists);
        }
    }
    let host_mount = nodes_at![idx as usize].mount_id;
    let host_file = nodes_at![idx as usize].file_id;
    if host_mount == 0 {
        if nodes_at![idx as usize].first_child != NO_NODE {
            return Err(Error::Busy);
        }
    } else if !mount::dir_is_empty(host_mount, host_file)? {
        return Err(Error::Busy);
    }
    mount::attach_detached(mount_id, point, host_mount, host_file)?;
    let root_id = match mount::root_id(mount_id) {
        Some(r) => r,
        None => {
            mount::detach_point(mount_id);
            return Err(Error::Corrupt);
        }
    };
    let st = match mount::stat(mount_id, root_id) {
        Ok(st) => st,
        Err(e) => {
            mount::detach_point(mount_id);
            return Err(e);
        }
    };
    let ro = mount::is_read_only(mount_id);
    let n = &mut nodes_at![idx as usize];
    n.mount_id = mount_id;
    n.file_id = root_id;
    n.is_dir = true;
    n.writable = !ro;
    n.mode = st.mode & 0o7777;
    n.uid = st.uid;
    n.gid = st.gid;
    n.size = st.size;
    n.first_child = NO_NODE;
    mount::set_root_node(mount_id, idx);
    Ok(())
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
    if idx as usize >= NODES_CAP || !nodes_at![idx as usize].used {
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
    for i in 0..NODES_CAP {
        if i as u32 == idx {
            continue;
        }
        if nodes_at![i].used && nodes_at![i].mount_id == m {
            free_slot(i as u32);
        }
    }
    Ok(())
}

/// Boot-time mounts: FerrumFS2 at `/disk` and the FAT32 ESP read-only at
/// `/esp` when those partitions exist.  Returns true when at least one mount
/// succeeded.
pub unsafe fn mount_boot() -> bool {
    crate::block::init();
    let mut any = false;
    if let Some(vol) = mount::find_typed_volume(crate::block::PART_TYPE_FERRUM) {
        // Partition type 0x99 marks the data partition; FerrumFS2 is the only
        // supported data filesystem.
        let kind = mount::probe_kind(vol);
        match kind {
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
        crate::kprintln!("  disk: no FerrumFS2 partition (type 0x99)");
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
pub fn node_used(idx: u32) -> bool {
    unsafe { (idx as usize) < NODES_CAP && nodes_at![idx as usize].used }
}

/// Mount index backing a node, or `0` for the in-memory root/initrd tree.
pub fn node_mount(idx: u32) -> Option<u8> {
    unsafe { node(idx).map(|n| n.mount_id) }
}

/// statfs/fstatfs data for the filesystem backing `idx` (mount 0 = memfs).
pub fn statfs_node(idx: u32) -> Option<mount::StatFs> {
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

pub fn node(idx: u32) -> Option<&'static Node> {
    unsafe {
        if idx as usize >= NODES_CAP || !nodes_at![idx as usize].used {
            None
        } else {
            Some(&nodes_at![idx as usize])
        }
    }
}

pub fn node_mut(idx: u32) -> Option<&'static mut Node> {
    unsafe {
        if idx as usize >= NODES_CAP || !nodes_at![idx as usize].used {
            None
        } else {
            Some(&mut nodes_at![idx as usize])
        }
    }
}

pub fn node_name(idx: u32) -> &'static [u8] {
    node(idx).map(name_of).unwrap_or(b"?")
}

/// If `idx` is a directory backed by a mounted filesystem, return its
/// `(mount_id, file_id)`.  Used by `SYS_READDIR` to list the filesystem
/// itself instead of the VFS node cache, which can contain nodes created
/// before a package transaction changed the directory.
pub fn mount_dir(idx: u32) -> Option<(u8, u64)> {
    let n = node(idx)?;
    if !n.is_dir || n.mount_id == 0 {
        return None;
    }
    Some((n.mount_id, n.file_id))
}

/// Create or refresh one VFS child node for a mounted directory entry and
/// return its node index.  This is the same node the path lookup will use;
/// readdir uses it so `Dirent.node` stays a real VFS index.
pub fn ensure_child(parent: u32, mount_id: u8, info: &mount::EntryInfo) -> Option<u32> {
    unsafe {
        create_fs_node(
            parent,
            mount_id,
            info.id,
            info.name_bytes(),
            info.is_dir,
            info.size,
            !mount::is_read_only(mount_id),
            info.mode,
            info.uid,
            info.gid,
        )
    }
}

pub fn first_child(dir: u32) -> u32 {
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

pub fn next_sibling(idx: u32) -> u32 {
    node(idx).map(|n| n.next_sibling).unwrap_or(NO_NODE)
}

pub fn is_dir(idx: u32) -> bool {
    node(idx).map(|n| n.is_dir).unwrap_or(false)
}

pub fn size(idx: u32) -> u64 {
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

pub fn stat_info(idx: u32) -> Option<mount::StatInfo> {
    let n = node(idx)?;
    if n.dev != 0 {
        let (mode, _, ino) = crate::devfs::stat_node(idx)?;
        return Some(mount::StatInfo {
            id: ino,
            is_dir: n.is_dir,
            size: 0,
            dev: 0,
            atime: 0,
            mtime: 0,
            ctime: 0,
            btime: 0,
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
                dev: mount::summary(n.mount_id).map(|m| m.dev).unwrap_or(0),
                atime: n.atime,
                mtime: n.mtime,
                ctime: n.ctime,
                btime: 0,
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
        dev: 0,
        atime: n.atime,
        mtime: n.mtime,
        ctime: n.ctime,
        btime: 0,
        mode: node_stat_mode(n),
        uid: n.uid,
        gid: n.gid,
        blocks: 0,
        nlink: n.nlink.max(1) as u32,
    })
}

pub fn data_slice(idx: u32) -> Option<&'static [u8]> {
    let n = node(idx)?;
    unsafe { Some(core::slice::from_raw_parts(n.data, n.size as usize)) }
}

// ---------------------------------------------------------------------------
// Bounded file-backed page cache
//
// Only nodes on a real mounted filesystem are cached.  The in-memory/initrd
// tree already lives in RAM and a copy there would only double the footprint.
// The key is the full mount identity, not just the VFS node index:
//
//     (mount_id, mount_generation, filesystem file_id, 4 KiB page index)
//
// Mount generations are assigned by `mount::create`/`add_synthetic` and change
// on every slot use, so an unmounted image can never serve stale pages to the
// next filesystem mounted in the same slot.  Unlink, rename, truncate and
// write invalidate matching entries (content change), while unmount drops the
// whole mount.
//
// The metadata is a fixed open-addressed table sized for the maximum data
// bound.  The *runtime* data bound is derived from usable RAM at boot and can
// only range over `PC_MIN_CAPACITY_PAGES..=PC_MAX_CAPACITY_PAGES`, so the
// table stays at or below 75% load.  Eviction only takes clean pages with zero
// live user mappings.  Data pages are allocated from the PMM lazily and are
// returned on invalidation/eviction.  There is no heap growth proportional to
// file size and no writeback daemon.

pub const PC_PAGE_SIZE: u64 = 4096;
/// Absolute floor: 8192 pages = 32 MiB, the cache size before sizing was
/// introduced.  A guest too small to justify more keeps this much.
pub const PC_MIN_CAPACITY_PAGES: usize = 8192;
/// Absolute ceiling: 49152 pages = 192 MiB.  The frame owner tag packs a
/// 16-bit slot and a 16-bit generation in one u32, so the hash table can hold
/// at most 65536 entries; 49152 keeps linear probing at or below 75% load.
/// The old 32768 (128 MiB) ceiling was smaller than the touched libLLVM
/// working set of a rustc+lld link, whose mapped file pages cannot be evicted
/// (there is no reverse map), so the page cache filled and a MAP_SHARED
/// output fault had no victim.  192 MiB leaves most RAM for user address
/// spaces while covering that bounded toolchain working set.
pub const PC_MAX_CAPACITY_PAGES: usize = 49152;
/// Usable RAM fraction offered to the file cache.  The cache only allocates
/// a page when it is filled, so this is a bound, not a reservation.
const PC_RAM_DIVISOR: usize = 8;
/// Hash slots: 2x the maximum capacity, so linear probing stays at or below
/// 50% load and tombstones/removed-but-mapped entries still fit.
const PC_SLOTS: usize = 65536;
const PC_MASK: usize = PC_SLOTS - 1;
const PC_EMPTY: u8 = 0;
const PC_LIVE: u8 = 1;
const PC_TOMBSTONE: u8 = 2;
const PC_F_DIRTY: u8 = 1;
const PC_F_REMOVED: u8 = 2;
const PC_ADDR_MASK: u64 = 0x000F_FFFF_FFFF_F000;
/// Default read() window cap: 64 pages = 256 KiB.  It is deliberately
/// independent of the runtime capacity: the AIMD window is about the access
/// stream, not how much RAM the cache happens to own.
const PC_RA_DEFAULT_MAX: u32 = 64;
/// Smallest window the AIMD guard will shrink to.
const PC_RA_MIN: u32 = 2;
/// Largest single batch fill.  Also bounds one contiguous PMM allocation.
const PC_RA_BATCH_PAGES: u64 = 64;
static PC_RA_CALLS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static PC_RA_ATTEMPTED: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static PC_RA_INSERTED: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static PC_RA_CONTIG: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static PC_RA_PAGEWISE: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
/// Largest file the whole-file fallback can write back for FAT32.
const PC_MAX_FALLBACK_WRITEBACK: u64 = 8 * 1024 * 1024;

#[derive(Clone, Copy)]
struct PcEntry {
    file_id: u64,
    /// 4 KiB page index within the file.
    page: u64,
    /// Physical address of the cached page (4 KiB aligned).
    pa: u64,
    mount_gen: u32,
    /// Live user mappings plus transient copy pins.  Never evict while > 0.
    refs: u32,
    /// Clock tick of the last hit/fill.
    tick: u32,
    mount_id: u8,
    state: u8,
    flags: u8,
    _pad: u8,
}

impl PcEntry {
    const fn empty() -> Self {
        PcEntry {
            file_id: 0,
            page: 0,
            pa: 0,
            mount_gen: 0,
            refs: 0,
            tick: 0,
            mount_id: 0,
            state: PC_EMPTY,
            flags: 0,
            _pad: 0,
        }
    }
}

/// Stats returned to `/proc/pagecache` and to focused probes.
#[derive(Clone, Copy)]
pub struct PageCacheStats {
    pub capacity_pages: u64,
    pub resident_pages: u64,
    pub dirty_pages: u64,
    pub mapped_refs: u64,
    pub removed_pages: u64,
    pub hits: u64,
    pub misses: u64,
    pub readahead: u64,
    pub evictions: u64,
    pub invalidations: u64,
    pub writebacks: u64,
    pub write_errors: u64,
}

static PC_LOCK: IrqSpinLock = IrqSpinLock::new();
/// Reverse-map callback used to reclaim clean cache pages that are mapped by
/// a user address space.  The VFS owns the cache metadata but not page tables,
/// so eviction asks the address-space layer to clear the PTEs.  Registered by
/// `linux::init`; zero on a boot with no Linux ABI address spaces.
pub type PcUnmapper = unsafe fn(pages: &[u64]) -> u32;
static PC_UNMAPPER: AtomicUsize = AtomicUsize::new(0);
/// Largest reverse-map batch: 256 pages = 1 MiB of cache data per pass.  It
/// bounds the callback's stack copy and the page-table scan, while still
/// freeing enough entries that a full cache does not rescan for every fault.
pub const PC_RECLAIM_BATCH: usize = 256;
/// Retry bound for one fill: eight batches (8 MiB) of reclaim before giving
/// up.  A round makes no progress when every mapped page is dirty or has no
/// reverse-map entry, so the loop must terminate.
const PC_RECLAIM_ROUNDS: u32 = 8;

/// Install the address-space reverse-map callback.  Called once from
/// `linux::init`, before any Linux task can map a cache page.
pub fn set_pagecache_unmapper(f: PcUnmapper) {
    PC_UNMAPPER.store(f as *const () as usize, Ordering::Release);
}

/// Runtime data-page bound, derived from usable RAM by
/// [`pagecache_init_capacity`].  Starts at the historical 32 MiB floor so a
/// page-cache use before VFS init cannot exceed the old behaviour.
static PC_CAPACITY_PAGES: AtomicUsize = AtomicUsize::new(PC_MIN_CAPACITY_PAGES);
/// 64 Ki entries x 40 bytes = 2.5 MiB of `.bss`.  Sized for the 128 MiB
/// maximum at 50% load; the PA-hint/LRU side arrays add another ~896 KiB.
/// Large tables stay out of the 512 KiB boot stack and below the 64 MiB
/// image+stack link bound.
static mut PC_TABLE: [PcEntry; PC_SLOTS] = [PcEntry::empty(); PC_SLOTS];
/// Fast PA -> slot hint (slot + 1, 0 = none).  Collisions fall back to the
/// frame owner tag.  u32: slot ids now run to 65535.
static mut PC_PA_MAP: [u32; PC_SLOTS] = [0; PC_SLOTS];
/// Per-slot generation for the frame owner tag.  Never zero; incremented on
/// slot reuse so a stale owner cannot resolve to an unrelated page.
static mut PC_GEN: [u16; PC_SLOTS] = [0; PC_SLOTS];
/// Intrusive LRU list over cache slots; u32::MAX is the null link so slot
/// 65535 remains addressable.
const PC_LRU_NONE: u32 = u32::MAX;
static mut PC_LRU_PREV: [u32; PC_SLOTS] = [PC_LRU_NONE; PC_SLOTS];
static mut PC_LRU_NEXT: [u32; PC_SLOTS] = [PC_LRU_NONE; PC_SLOTS];
static mut PC_LRU_HEAD: u32 = PC_LRU_NONE;
static mut PC_LRU_TAIL: u32 = PC_LRU_NONE;
static mut PC_USED: usize = 0;
static mut PC_TICK: u32 = 0;
static mut PC_HITS: u64 = 0;
static mut PC_MISSES: u64 = 0;
static mut PC_READAHEAD_PAGES: u64 = 0;
static mut PC_EVICTIONS: u64 = 0;
static mut PC_INVALIDATIONS: u64 = 0;
static mut PC_WRITEBACKS: u64 = 0;
static mut PC_WRITE_ERRORS: u64 = 0;

/// Runtime data-page bound.
#[inline]
pub fn pagecache_capacity_pages() -> usize {
    PC_CAPACITY_PAGES.load(Ordering::Relaxed)
}

/// Derive the runtime cache bound from usable RAM and publish it.
///
/// Runs after `pmm::init` (and before any mounted-file I/O) from `vfs::init`:
///
/// ```text
/// capacity_pages = clamp(usable_ram_pages / 8, 8192, 49152)
/// ```
///
/// The lower clamp preserves the old fixed 32 MiB cache on tiny guests; the
/// upper clamp is 192 MiB, the largest capacity that keeps the 16-bit slot id
/// addressable at a 75% hash load.  This is a bound, not an allocation: pages
/// are still taken from the PMM one fill at a time.
pub fn pagecache_init_capacity() -> usize {
    let total_pages = (crate::pmm::stats().total / PC_PAGE_SIZE) as usize;
    let mut cap = total_pages / PC_RAM_DIVISOR;
    if cap < PC_MIN_CAPACITY_PAGES {
        cap = PC_MIN_CAPACITY_PAGES;
    }
    if cap > PC_MAX_CAPACITY_PAGES {
        cap = PC_MAX_CAPACITY_PAGES;
    }
    PC_CAPACITY_PAGES.store(cap, Ordering::Release);
    crate::sprintln!(
        "pagecache: capacity {} pages = {} KiB (RAM {} MiB / {}, slots {})",
        cap,
        cap * (PC_PAGE_SIZE as usize) / 1024,
        total_pages * (PC_PAGE_SIZE as usize) / (1024 * 1024),
        PC_RAM_DIVISOR,
        PC_SLOTS
    );
    cap
}

#[inline]
unsafe fn pc_get(idx: usize) -> PcEntry {
    core::ptr::read(core::ptr::addr_of!(PC_TABLE).cast::<PcEntry>().add(idx))
}

#[inline]
unsafe fn pc_put(idx: usize, e: PcEntry) {
    core::ptr::write(
        core::ptr::addr_of_mut!(PC_TABLE).cast::<PcEntry>().add(idx),
        e,
    );
}

#[inline]
unsafe fn pc_gen(idx: usize) -> u16 {
    core::ptr::read(core::ptr::addr_of!(PC_GEN).cast::<u16>().add(idx))
}

#[inline]
unsafe fn pc_gen_bump(idx: usize) -> u16 {
    let mut gen = pc_gen(idx).wrapping_add(1);
    if gen == 0 {
        gen = 1;
    }
    core::ptr::write(
        core::ptr::addr_of_mut!(PC_GEN).cast::<u16>().add(idx),
        gen,
    );
    gen
}

/// Clear a frame's page-cache owner only when it still names this slot and
/// generation.  A removed-but-mapped page keeps its owner until its last
/// `pagecache_put`, so an unconditional clear here would leak the page.
#[inline]
unsafe fn pc_clear_owner(idx: usize, pa: u64) {
    if let Some((slot, gen)) = crate::frame::owner(pa) {
        if slot as usize == idx && pc_gen(idx) == gen {
            crate::frame::clear_owner(pa);
        }
    }
}

#[inline]
unsafe fn pc_lru_prev(idx: usize) -> u32 {
    core::ptr::read(core::ptr::addr_of!(PC_LRU_PREV).cast::<u32>().add(idx))
}

#[inline]
unsafe fn pc_lru_next(idx: usize) -> u32 {
    core::ptr::read(core::ptr::addr_of!(PC_LRU_NEXT).cast::<u32>().add(idx))
}

#[inline]
unsafe fn pc_lru_set_prev(idx: usize, v: u32) {
    core::ptr::write(core::ptr::addr_of_mut!(PC_LRU_PREV).cast::<u32>().add(idx), v);
}

#[inline]
unsafe fn pc_lru_set_next(idx: usize, v: u32) {
    core::ptr::write(core::ptr::addr_of_mut!(PC_LRU_NEXT).cast::<u32>().add(idx), v);
}

unsafe fn pc_lru_unlink(idx: usize) {
    let p = pc_lru_prev(idx);
    let n = pc_lru_next(idx);
    // An unlinked slot has no neighbours.  Do not confuse it with a
    // single-element list (where the head itself has prev=next=NONE).
    if PC_LRU_HEAD != idx as u32 && p == PC_LRU_NONE && n == PC_LRU_NONE {
        return;
    }
    if p != PC_LRU_NONE {
        pc_lru_set_next(p as usize, n);
    } else {
        PC_LRU_HEAD = n;
    }
    if n != PC_LRU_NONE {
        pc_lru_set_prev(n as usize, p);
    } else {
        PC_LRU_TAIL = p;
    }
    pc_lru_set_prev(idx, PC_LRU_NONE);
    pc_lru_set_next(idx, PC_LRU_NONE);
}

unsafe fn pc_lru_push_front(idx: usize) {
    pc_lru_unlink(idx);
    let head = PC_LRU_HEAD;
    pc_lru_set_prev(idx, PC_LRU_NONE);
    pc_lru_set_next(idx, head);
    if head != PC_LRU_NONE {
        pc_lru_set_prev(head as usize, idx as u32);
    } else {
        PC_LRU_TAIL = idx as u32;
    }
    PC_LRU_HEAD = idx as u32;
}

#[inline]
unsafe fn pc_lru_touch(idx: usize) {
    pc_lru_push_front(idx);
}

#[inline]
fn pc_hash(mount_id: u8, mount_gen: u32, file_id: u64, page: u64) -> usize {
    let mut h = file_id.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    h ^= page.wrapping_mul(0xC2B2_AE3D_27D4_EB4F);
    h ^= (mount_gen as u64).rotate_left(17) ^ (mount_id as u64);
    h ^= h >> 29;
    h = h.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    h ^= h >> 32;
    (h as usize) & PC_MASK
}

/// Find an entry by key.  Returns `(present, insertion-candidate)`.
unsafe fn pc_locate(
    mount_id: u8,
    mount_gen: u32,
    file_id: u64,
    page: u64,
) -> (Option<usize>, Option<usize>) {
    let start = pc_hash(mount_id, mount_gen, file_id, page);
    let mut tomb: Option<usize> = None;
    for step in 0..PC_SLOTS {
        let idx = (start + step) & PC_MASK;
        let e = pc_get(idx);
        if e.state == PC_LIVE
            && e.flags & PC_F_REMOVED == 0
            && e.mount_id == mount_id
            && e.mount_gen == mount_gen
            && e.file_id == file_id
            && e.page == page
        {
            return (Some(idx), None);
        }
        if e.state == PC_TOMBSTONE {
            if tomb.is_none() {
                tomb = Some(idx);
            }
        } else if e.state == PC_EMPTY {
            return (None, tomb.or(Some(idx)));
        }
    }
    (None, tomb)
}

/// Find an entry by physical page.  Removed entries stay reachable until their
/// last mapping drops.  The dense frame owner is the primary path; the PA hint
/// is a bounded fallback for a stale owner tag.  There is deliberately no
/// whole-table scan here.
unsafe fn pc_find_pa(pa: u64) -> Option<usize> {
    if let Some((slot, gen)) = crate::frame::owner(pa) {
        let idx = slot as usize;
        if idx < PC_SLOTS && pc_gen(idx) == gen {
            let e = pc_get(idx);
            if e.state == PC_LIVE && e.pa == pa {
                return Some(idx);
            }
        }
    }
    let hint = (pa >> 12) as usize & PC_MASK;
    let cand = core::ptr::read(core::ptr::addr_of!(PC_PA_MAP).cast::<u32>().add(hint)) as usize;
    if cand != 0 {
        let idx = cand - 1;
        let e = pc_get(idx);
        if e.state == PC_LIVE && e.pa == pa {
            let gen = if pc_gen(idx) == 0 { pc_gen_bump(idx) } else { pc_gen(idx) };
            let _ = crate::frame::set_owner(pa, idx as u16, gen);
            return Some(idx);
        }
    }
    None
}

#[inline]
unsafe fn pc_remove_locked(idx: usize) -> Option<u64> {
    let e = pc_get(idx);
    if e.state != PC_LIVE {
        return None;
    }
    pc_lru_unlink(idx);
    if e.pa != 0 {
        pc_clear_owner(idx, e.pa);
        crate::frame::clear_flags(
            e.pa,
            crate::frame::FLAG_CACHE | crate::frame::FLAG_DIRTY | crate::frame::FLAG_REMOVED,
        );
    }
    pc_put(idx, PcEntry { state: PC_TOMBSTONE, ..PcEntry::empty() });
    if PC_USED > 0 {
        PC_USED -= 1;
    }
    if e.pa != 0 {
        Some(e.pa)
    } else {
        None
    }
}

/// Evict the oldest clean, unreferenced entry.  The LRU tail is O(1); dirty,
/// referenced or removed entries are skipped backwards, which keeps eviction
/// deterministic without a whole-table scan.
unsafe fn pc_evict_locked() -> Option<u64> {
    let mut cur = PC_LRU_TAIL;
    while cur != PC_LRU_NONE {
        let idx = cur as usize;
        let prev = pc_lru_prev(idx);
        let e = pc_get(idx);
        if e.state == PC_LIVE
            && e.refs == 0
            && e.flags & (PC_F_DIRTY | PC_F_REMOVED) == 0
        {
            let pa = pc_remove_locked(idx);
            if pa.is_some() {
                PC_EVICTIONS = PC_EVICTIONS.wrapping_add(1);
            }
            return pa;
        }
        cur = prev;
    }
    None
}

/// Reclaim clean cache pages that are currently mapped by a user address
/// space.  Returns the number of entries that became unreferenced.
///
/// `pc_evict_locked` deliberately refuses a page with `refs > 0`, and the
/// cache cannot ask a process to stop using a page.  The address-space layer
/// can: it walks the Linux VMAs, clears every PTE that names one of the
/// offered physical pages, and calls `pagecache_put` for each mapping.  This
/// is the reverse-map half of eviction and is why a cache full of mapped file
/// pages can still admit a new page instead of failing a `MAP_SHARED` fault.
///
/// Only clean, non-removed entries are offered.  Dropping a clean mapping
/// loses no data: the next fault re-reads the same `(mount, file, page)`
/// identity through this cache.  Dirty pages stay pinned for their explicit
/// msync/writeback path; removed pages are already on their way out.
unsafe fn pc_reclaim_clean_mapped() -> usize {
    let mut batch = [0u64; PC_RECLAIM_BATCH];
    let mut n = 0usize;
    {
        let _g = PC_LOCK.lock();
        let mut cur = PC_LRU_TAIL;
        while cur != PC_LRU_NONE && n < PC_RECLAIM_BATCH {
            let idx = cur as usize;
            let prev = pc_lru_prev(idx);
            let mut e = pc_get(idx);
            if e.state == PC_LIVE
                && e.refs != 0
                && e.refs != u32::MAX
                && e.flags & (PC_F_DIRTY | PC_F_REMOVED) == 0
            {
                // Pin the entry across the unlocked page-table scan; the
                // mapping references may all drop while it runs.
                e.refs += 1;
                pc_put(idx, e);
                batch[n] = e.pa;
                n += 1;
            }
            cur = prev;
        }
    }
    if n == 0 {
        return 0;
    }
    let unmapper = PC_UNMAPPER.load(Ordering::Acquire);
    if unmapper != 0 {
        let f: PcUnmapper = core::mem::transmute(unmapper);
        let _ = f(&batch[..n]);
    }
    let mut freed = 0usize;
    {
        let _g = PC_LOCK.lock();
        for &pa in &batch[..n] {
            if let Some(idx) = pc_find_pa(pa) {
                let mut e = pc_get(idx);
                if e.refs > 0 {
                    e.refs -= 1;
                }
                if e.refs == 0 && e.flags & (PC_F_DIRTY | PC_F_REMOVED) == 0 {
                    freed += 1;
                }
                pc_put(idx, e);
            }
        }
    }
    freed
}

/// Try to make room for a new cache page by unmapping clean mapped pages.
/// Returns the number of entries that became evictable.  Dirty mapped pages
/// are not reclaimed here: they stay pinned until their msync/writeback path
/// clears `PC_F_DIRTY`.
unsafe fn pc_reclaim_mapped() -> usize {
    pc_reclaim_clean_mapped()
}

/// Insert a freshly filled page with `refs = 0`.  The caller has verified the
/// mount generation after the (unlocked) read.  Returns `(slot, victim_pa)`.
unsafe fn pc_insert_locked(
    mount_id: u8,
    mount_gen: u32,
    file_id: u64,
    page: u64,
    pa: u64,
) -> Result<(usize, Option<u64>), ()> {
    let mut victim = None;
    if PC_USED >= pagecache_capacity_pages() {
        match pc_evict_locked() {
            Some(v) => victim = Some(v),
            None => return Err(()),
        }
    }
    let (found, mut insert) = pc_locate(mount_id, mount_gen, file_id, page);
    if found.is_some() {
        if let Some(v) = victim {
            crate::pmm::free_page(v);
        }
        return Err(());
    }
    if insert.is_none() {
        // Tombstones should normally provide a slot; reclaim one live entry
        // and retry, but never free a referenced or dirty page.  The first
        // victim's tombstone may sit on a different probe chain than this
        // key, so return it before evicting a second entry: overwriting the
        // victim would leak its physical page.
        if let Some(v) = victim.take() {
            crate::pmm::free_page(v);
        }
        if let Some(v) = pc_evict_locked() {
            victim = Some(v);
            insert = pc_locate(mount_id, mount_gen, file_id, page).1;
        }
    }
    let Some(idx) = insert else {
        // Keep any victim we just evicted: it is no longer in the table.
        if let Some(v) = victim {
            crate::pmm::free_page(v);
        }
        return Err(());
    };
    PC_TICK = PC_TICK.wrapping_add(1);
    let e = PcEntry {
        file_id,
        page,
        pa,
        mount_gen,
        refs: 0,
        tick: PC_TICK,
        mount_id,
        state: PC_LIVE,
        flags: 0,
        _pad: 0,
    };
    pc_put(idx, e);
    let gen = pc_gen_bump(idx);
    let _ = crate::frame::set_owner(pa, idx as u16, gen);
    crate::frame::set_flags(pa, crate::frame::FLAG_CACHE);
    pc_lru_push_front(idx);
    core::ptr::write(
        core::ptr::addr_of_mut!(PC_PA_MAP).cast::<u32>().add((pa >> 12) as usize & PC_MASK),
        (idx + 1) as u32,
    );
    PC_USED += 1;
    Ok((idx, victim))
}

/// Page-cache identity for `idx`; `None` for memfs/initrd, directories and
/// deleted-but-open nodes.
unsafe fn pc_key(idx: u32) -> Option<(u8, u32, u64)> {
    let n = node(idx)?;
    if n.mount_id == 0 || n.is_dir || n.dev != 0 || n.deleted {
        return None;
    }
    let gen = mount::generation(n.mount_id)?;
    Some((n.mount_id, gen, n.file_id))
}

/// True when reads/faults of this node use the bounded page cache.
pub fn node_cacheable(idx: u32) -> bool {
    unsafe { pc_key(idx).is_some() }
}

/// Read one page from the backing filesystem without taking the cache lock.
/// Bytes beyond EOF are zero.  The mount generation is rechecked after the
/// read, so an unmount raced by a fill fails instead of inserting stale data.
unsafe fn pc_read_backing(
    mount_id: u8,
    mount_gen: u32,
    file_id: u64,
    page: u64,
    size: u64,
) -> Option<u64> {
    let pa = crate::pmm::alloc_zeroed_page()?;
    let off = page.saturating_mul(PC_PAGE_SIZE);
    let avail = size.saturating_sub(off).min(PC_PAGE_SIZE) as usize;
    if avail != 0 {
        let dst = core::slice::from_raw_parts_mut(
            crate::vmm::phys_to_virt(pa) as *mut u8,
            avail,
        );
        if mount::read_at(mount_id, file_id, off, dst).is_err() {
            crate::pmm::free_page(pa);
            return None;
        }
    }
    if mount::generation(mount_id) != Some(mount_gen) {
        crate::pmm::free_page(pa);
        return None;
    }
    Some(pa)
}

/// Fetch a page for a user mapping and pin it (`refs += 1`).  The caller must
/// later call [`pagecache_put`] exactly once for this reference.
pub unsafe fn pagecache_get_page(idx: u32, page: u64) -> Option<u64> {
    let file_size = size(idx);
    pagecache_get_page_sized(idx, page, file_size)
}

/// `pagecache_get_page` with a size the caller already read (the buffered read
/// path avoids one `stat` per 4 KiB page under TCG).
pub unsafe fn pagecache_get_page_sized(
    idx: u32,
    page: u64,
    file_size: u64,
) -> Option<u64> {
    let (mount_id, mount_gen, file_id) = pc_key(idx)?;
    {
        let _g = PC_LOCK.lock();
        if let (Some(slot), _) = pc_locate(mount_id, mount_gen, file_id, page) {
            let mut e = pc_get(slot);
            if e.refs == u32::MAX {
                return None;
            }
            e.refs += 1;
            PC_TICK = PC_TICK.wrapping_add(1);
            e.tick = PC_TICK;
            pc_put(slot, e);
            pc_lru_touch(slot);
            PC_HITS = PC_HITS.wrapping_add(1);
            return Some(e.pa);
        }
        PC_MISSES = PC_MISSES.wrapping_add(1);
    }
    let pa = pc_read_backing(mount_id, mount_gen, file_id, page, file_size)?;
    let mut victim = None;
    let mut result = None;
    let mut rounds = 0u32;
    loop {
        let mut retry = false;
        {
            let _g = PC_LOCK.lock();
            if let (Some(slot), _) = pc_locate(mount_id, mount_gen, file_id, page) {
                // A nested fill (or another task on the single CPU) won the race.
                let mut e = pc_get(slot);
                if e.refs != u32::MAX {
                    e.refs += 1;
                    PC_TICK = PC_TICK.wrapping_add(1);
                    e.tick = PC_TICK;
                    pc_put(slot, e);
                    pc_lru_touch(slot);
                    PC_HITS = PC_HITS.wrapping_add(1);
                    result = Some(e.pa);
                }
            } else {
                match pc_insert_locked(mount_id, mount_gen, file_id, page, pa) {
                    Ok((slot, v)) => {
                        victim = v;
                        let mut e = pc_get(slot);
                        e.refs = 1;
                        pc_put(slot, e);
                        result = Some(pa);
                    }
                    Err(()) => {
                        // No unreferenced victim: the cache may be full of
                        // clean pages that are still mapped.  Reclaim a batch
                        // through the address-space reverse map and retry.
                        retry = true;
                    }
                }
            }
        }
        if result.is_some() || !retry || rounds >= PC_RECLAIM_ROUNDS {
            break;
        }
        rounds += 1;
        if pc_reclaim_mapped() == 0 {
            break;
        }
    }
    if result != Some(pa) {
        crate::pmm::free_page(pa);
    }
    if let Some(v) = victim {
        crate::pmm::free_page(v);
    }
    result
}

/// True when a page is resident in the bounded cache.  Does not pin or fill;
/// used by fault-around to map a cluster cheaply.
pub unsafe fn pagecache_present(idx: u32, page: u64) -> bool {
    let Some((mount_id, mount_gen, file_id)) = pc_key(idx) else {
        return false;
    };
    let _g = PC_LOCK.lock();
    pc_locate(mount_id, mount_gen, file_id, page).0.is_some()
}

/// Pin an already-resident page for a kernel copy.  Misses do not fill.
pub unsafe fn pagecache_pin(idx: u32, page: u64) -> Option<u64> {
    let (mount_id, mount_gen, file_id) = pc_key(idx)?;
    let _g = PC_LOCK.lock();
    let (slot, _) = pc_locate(mount_id, mount_gen, file_id, page);
    let slot = slot?;
    let mut e = pc_get(slot);
    if e.refs == u32::MAX {
        return None;
    }
    e.refs += 1;
    PC_TICK = PC_TICK.wrapping_add(1);
    e.tick = PC_TICK;
    pc_put(slot, e);
    pc_lru_touch(slot);
    PC_HITS = PC_HITS.wrapping_add(1);
    Some(e.pa)
}

/// Insert one freshly filled page with `refs = 0` (evict-first).  Frees the
/// page when a racing fill already owns the slot or the cache is full of
/// referenced/dirty pages.  Returns true when the page was inserted.
unsafe fn pc_insert_unreferenced(
    mount_id: u8,
    mount_gen: u32,
    file_id: u64,
    page: u64,
    pa: u64,
) -> bool {
    let mut victim = None;
    let mut inserted = false;
    {
        let _g = PC_LOCK.lock();
        if pc_locate(mount_id, mount_gen, file_id, page).0.is_none() {
            match pc_insert_locked(mount_id, mount_gen, file_id, page, pa) {
                Ok((_, v)) => {
                    victim = v;
                    inserted = true;
                    PC_READAHEAD_PAGES = PC_READAHEAD_PAGES.wrapping_add(1);
                }
                Err(()) => {}
            }
        }
    }
    if let Some(v) = victim {
        crate::pmm::free_page(v);
    }
    inserted
}

/// Batch-fill `pages` pages starting at `first_page`.
///
/// Pages are read from the backing mount into one physically contiguous run
/// (when the PMM can supply it), inserted unreferenced so normal clock
/// eviction can discard them immediately, and never pinned.  Returns
/// `(inserted, attempted)` so the caller's AIMD guard can react to a cache
/// that is full of referenced/dirty pages.  Bounded by `PC_RA_BATCH_PAGES`
/// and the file size; callers must not pass a range outside the file.
pub unsafe fn pagecache_readahead(
    idx: u32,
    first_page: u64,
    pages: u64,
    file_size: u64,
) -> (u64, u64) {
    let Some((mount_id, mount_gen, file_id)) = pc_key(idx) else {
        return (0, 0);
    };
    if pages == 0 || file_size == 0 {
        return (0, 0);
    }
    let file_pages = (file_size + PC_PAGE_SIZE - 1) / PC_PAGE_SIZE;
    let end = first_page.saturating_add(pages).min(file_pages);
    if first_page >= end {
        return (0, 0);
    }
    PC_RA_CALLS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    let mut page = first_page;
    let mut inserted = 0u64;
    let mut attempted = 0u64;
    while page < end {
        // Find the next run of missing pages (bounded by the batch cap).
        let mut run = 0u64;
        {
            let _g = PC_LOCK.lock();
            while page + run < end && run < PC_RA_BATCH_PAGES {
                if pc_locate(mount_id, mount_gen, file_id, page + run).0.is_some() {
                    break;
                }
                run += 1;
            }
        }
        if run == 0 {
            page += 1;
            continue;
        }
        attempted += run;
        let mut done = 0u64;
        if run > 1 {
            if let Some(base) = crate::pmm::alloc_contig(run as usize) {
                let bytes = run as usize * PC_PAGE_SIZE as usize;
                let buf = core::slice::from_raw_parts_mut(
                    crate::vmm::phys_to_virt(base) as *mut u8,
                    bytes,
                );
                buf.fill(0);
                let off = page * PC_PAGE_SIZE;
                let want = (file_size - off).min(bytes as u64) as usize;
                match mount::read_at(mount_id, file_id, off, &mut buf[..want]) {
                    Ok(n) if mount::generation(mount_id) == Some(mount_gen) => {
                        PC_RA_CONTIG.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                        let filled = ((n as u64 + PC_PAGE_SIZE - 1) / PC_PAGE_SIZE)
                            .min(run) as u64;
                        for i in 0..run {
                            let pa = base + i * PC_PAGE_SIZE;
                            if i < filled
                                && pc_insert_unreferenced(
                                    mount_id, mount_gen, file_id, page + i, pa,
                                )
                            {
                                inserted += 1;
                            } else {
                                crate::pmm::free_page(pa);
                            }
                        }
                        done = run;
                    }
                    _ => {
                        crate::pmm::free_pages(base, run as usize);
                    }
                }
            }
        }
        if done == 0 {
            // Fall back to one page at a time when a contiguous run is not
            // available or the batch read failed.
            PC_RA_PAGEWISE.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            for i in 0..run {
                let p = page + i;
                if let Some(pa) = pc_read_backing(mount_id, mount_gen, file_id, p, file_size) {
                    if pc_insert_unreferenced(mount_id, mount_gen, file_id, p, pa) {
                        inserted += 1;
                    } else {
                        crate::pmm::free_page(pa);
                    }
                }
            }
        }
        page += run;
    }
    PC_RA_ATTEMPTED.fetch_add(attempted, core::sync::atomic::Ordering::Relaxed);
    PC_RA_INSERTED.fetch_add(inserted, core::sync::atomic::Ordering::Relaxed);
    (inserted, attempted)
}

/// Diagnostics for `blk`: page-cache readahead call/batch counters.
pub fn pagecache_ra_stats() -> (u64, u64, u64, u64, u64) {
    use core::sync::atomic::Ordering;
    (
        PC_RA_CALLS.load(Ordering::Relaxed),
        PC_RA_ATTEMPTED.load(Ordering::Relaxed),
        PC_RA_INSERTED.load(Ordering::Relaxed),
        PC_RA_CONTIG.load(Ordering::Relaxed),
        PC_RA_PAGEWISE.load(Ordering::Relaxed),
    )
}

/// Fill up to `pages` following pages.  Compatibility wrapper for callers
/// that only want a conservative fixed lookahead.
pub unsafe fn pagecache_prefetch(idx: u32, first_page: u64, pages: u64, file_size: u64) {
    let _ = pagecache_readahead(idx, first_page, pages.min(PC_RA_BATCH_PAGES), file_size);
}

/// Drop one transient or mapping reference.  A removed entry is returned to
/// the PMM when its last reference disappears.
pub unsafe fn pagecache_put(pa: u64) {
    let mut free = None;
    {
        let _g = PC_LOCK.lock();
        if let Some(idx) = pc_find_pa(pa) {
            let mut e = pc_get(idx);
            if e.refs > 0 {
                e.refs -= 1;
            }
            if e.refs == 0 && e.flags & PC_F_REMOVED != 0 {
                pc_lru_unlink(idx);
                pc_clear_owner(idx, pa);
                crate::frame::clear_flags(
                    pa,
                    crate::frame::FLAG_CACHE
                        | crate::frame::FLAG_DIRTY
                        | crate::frame::FLAG_REMOVED,
                );
                pc_put(idx, PcEntry { state: PC_TOMBSTONE, ..PcEntry::empty() });
                if PC_USED > 0 {
                    PC_USED -= 1;
                }
                free = Some(pa);
            } else {
                pc_put(idx, e);
            }
        }
    }
    if let Some(p) = free {
        crate::pmm::free_page(p);
    }
}

/// Register one more mapping of an existing cache page (fork).
pub unsafe fn pagecache_hold(pa: u64) -> bool {
    let _g = PC_LOCK.lock();
    let Some(idx) = pc_find_pa(pa) else { return false };
    let mut e = pc_get(idx);
    if e.refs == u32::MAX {
        return false;
    }
    e.refs += 1;
    pc_put(idx, e);
    true
}

/// Mark a page dirty because a MAP_SHARED writable mapping can modify it.
pub unsafe fn pagecache_mark_dirty(pa: u64) {
    let _g = PC_LOCK.lock();
    if let Some(idx) = pc_find_pa(pa) {
        let mut e = pc_get(idx);
        if e.state == PC_LIVE && e.flags & PC_F_REMOVED == 0 {
            e.flags |= PC_F_DIRTY;
            pc_put(idx, e);
            crate::frame::set_flags(pa, crate::frame::FLAG_DIRTY);
        }
    }
}

/// Write one dirty page through the mount's native partial-write path, or a
/// bounded read-modify-replace fallback for FAT32.  This never
/// extends a file: msync/munmap durability covers only bytes already in it.
unsafe fn pc_writeback_page(
    mount_id: u8,
    mount_gen: u32,
    file_id: u64,
    page: u64,
    pa: u64,
) -> Result<(), ()> {
    if mount::generation(mount_id) != Some(mount_gen) {
        return Err(());
    }
    let file_size = mount::stat(mount_id, file_id).map_err(|_| ())?.size;
    let off = page.saturating_mul(PC_PAGE_SIZE);
    if off >= file_size {
        return Ok(());
    }
    let n = (file_size - off).min(PC_PAGE_SIZE) as usize;
    let src = core::slice::from_raw_parts(crate::vmm::phys_to_virt(pa) as *const u8, n);
    if mount::supports_write_at(mount_id) {
        return mount::write_file_at(mount_id, file_id, off, src).map_err(|_| ());
    }
    if file_size > PC_MAX_FALLBACK_WRITEBACK {
        return Err(());
    }
    let mut buf: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
    if buf.try_reserve_exact(file_size as usize).is_err() {
        return Err(());
    }
    buf.resize(file_size as usize, 0);
    let mut got = 0usize;
    while got < buf.len() {
        match mount::read_at(mount_id, file_id, got as u64, &mut buf[got..]) {
            Ok(0) => break,
            Ok(k) => got += k,
            Err(_) => return Err(()),
        }
    }
    if got != buf.len() {
        return Err(());
    }
    buf[off as usize..off as usize + n].copy_from_slice(src);
    mount::write_file(mount_id, file_id, &buf).map_err(|_| ())
}

/// Flush one cache page if dirty.  The page is pinned across the I/O so it
/// cannot be evicted while the filesystem writes from it.
pub unsafe fn pagecache_sync_pa(pa: u64) -> Result<(), ()> {
    let info = {
        let _g = PC_LOCK.lock();
        let Some(idx) = pc_find_pa(pa) else { return Ok(()) };
        let e = pc_get(idx);
        if e.state != PC_LIVE || e.flags & PC_F_DIRTY == 0 || e.flags & PC_F_REMOVED != 0 {
            return Ok(());
        }
        if e.refs == u32::MAX {
            return Err(());
        }
        let mut pinned = e;
        pinned.refs += 1;
        pc_put(idx, pinned);
        (e.mount_id, e.mount_gen, e.file_id, e.page)
    };
    let res = pc_writeback_page(info.0, info.1, info.2, info.3, pa);
    let mut free = false;
    {
        let _g = PC_LOCK.lock();
        if let Some(idx) = pc_find_pa(pa) {
            let mut e = pc_get(idx);
            match &res {
                Ok(()) => {
                    e.flags &= !PC_F_DIRTY;
                    crate::frame::clear_flags(pa, crate::frame::FLAG_DIRTY);
                    PC_WRITEBACKS = PC_WRITEBACKS.wrapping_add(1);
                }
                Err(()) => {
                    PC_WRITE_ERRORS = PC_WRITE_ERRORS.wrapping_add(1);
                }
            }
            if e.refs > 0 {
                e.refs -= 1;
            }
            if e.refs == 0 && e.flags & PC_F_REMOVED != 0 {
                pc_lru_unlink(idx);
                pc_clear_owner(idx, pa);
                crate::frame::clear_flags(
                    pa,
                    crate::frame::FLAG_CACHE
                        | crate::frame::FLAG_DIRTY
                        | crate::frame::FLAG_REMOVED,
                );
                pc_put(idx, PcEntry { state: PC_TOMBSTONE, ..PcEntry::empty() });
                if PC_USED > 0 {
                    PC_USED -= 1;
                }
                free = true;
            } else {
                pc_put(idx, e);
            }
        }
    }
    if free {
        crate::pmm::free_page(pa);
    }
    res
}

/// `msync(addr, len)` support: write back every dirty cache page in a user
/// range.  Pages owned by memfd/DRM objects have no CACHE bit and are left to
/// their own sync path.
pub unsafe fn pagecache_sync_range(pml4: u64, addr: u64, len: usize) -> Result<(), i32> {
    const EIO: i32 = -5;
    const EINVAL: i32 = -22;
    if len == 0 {
        return Ok(());
    }
    if len > 4 * 1024 * 1024 * 1024 {
        return Err(EINVAL);
    }
    let start = addr & !0xfff;
    let Some(end) = addr.checked_add(len as u64) else { return Err(EINVAL) };
    let end = (end + 0xfff) & !0xfff;
    if end <= start {
        return Err(EINVAL);
    }
    let mut bad = false;
    let mut va = start;
    while va < end {
        if let Some(pte) = crate::vmm::walk(pml4, va) {
            if pte & crate::vmm::CACHE != 0 {
                let pa = pte & PC_ADDR_MASK;
                if pagecache_sync_pa(pa).is_err() {
                    bad = true;
                }
            }
        }
        va += PC_PAGE_SIZE;
    }
    if bad { Err(EIO) } else { Ok(()) }
}

/// Drop clean, unreferenced pages for a file range.  Dirty pages and pages
/// with live mappings are kept: this is the safe subset of `FADV_DONTNEED`.
/// Returns the number of pages returned to the PMM.
pub unsafe fn pagecache_drop_clean(idx: u32, first_page: u64, pages: u64) -> u64 {
    let Some((mount_id, mount_gen, file_id)) = pc_key(idx) else {
        return 0;
    };
    let end = first_page.saturating_add(pages);
    let mut free: alloc::vec::Vec<u64> = alloc::vec::Vec::new();
    {
        let _g = PC_LOCK.lock();
        for i in 0..PC_SLOTS {
            let e = pc_get(i);
            if e.state != PC_LIVE
                || e.flags & (PC_F_DIRTY | PC_F_REMOVED) != 0
                || e.refs != 0
                || e.mount_id != mount_id
                || e.mount_gen != mount_gen
                || e.file_id != file_id
                || e.page < first_page
                || e.page >= end
            {
                continue;
            }
            if let Some(pa) = pc_remove_locked(i) {
                free.push(pa);
                PC_INVALIDATIONS = PC_INVALIDATIONS.wrapping_add(1);
            }
        }
    }
    let n = free.len() as u64;
    for pa in free {
        crate::pmm::free_page(pa);
    }
    n
}

/// Invalidate all pages for a node (write/unlink/rename content hazard).
/// Pages with live mappings are marked removed and freed by the last put.
pub unsafe fn pagecache_invalidate_node(idx: u32) {
    let Some((mount_id, mount_gen, file_id)) = pc_key(idx) else { return };
    let mut free: alloc::vec::Vec<u64> = alloc::vec::Vec::new();
    {
        let _g = PC_LOCK.lock();
        for i in 0..PC_SLOTS {
            let mut e = pc_get(i);
            if e.state != PC_LIVE
                || e.flags & PC_F_REMOVED != 0
                || e.mount_id != mount_id
                || e.mount_gen != mount_gen
                || e.file_id != file_id
            {
                continue;
            }
            e.flags |= PC_F_REMOVED;
            e.flags &= !PC_F_DIRTY;
            if e.pa != 0 {
                crate::frame::set_flags(e.pa, crate::frame::FLAG_REMOVED);
                crate::frame::clear_flags(e.pa, crate::frame::FLAG_DIRTY);
            }
            PC_INVALIDATIONS = PC_INVALIDATIONS.wrapping_add(1);
            pc_put(i, e);
            if e.refs == 0 {
                if let Some(pa) = pc_remove_locked(i) {
                    free.push(pa);
                }
            }
        }
    }
    for pa in free {
        crate::pmm::free_page(pa);
    }
}

/// Invalidate pages at or beyond `new_size`, and zero the tail of the page
/// that contains the new EOF.  Called after the filesystem truncate succeeds.
pub unsafe fn pagecache_truncate_node(idx: u32, new_size: u64) {
    let Some((mount_id, mount_gen, file_id)) = pc_key(idx) else { return };
    let keep_page = new_size / PC_PAGE_SIZE;
    let tail = (new_size % PC_PAGE_SIZE) as usize;
    let mut free: alloc::vec::Vec<u64> = alloc::vec::Vec::new();
    {
        let _g = PC_LOCK.lock();
        for i in 0..PC_SLOTS {
            let mut e = pc_get(i);
            if e.state != PC_LIVE
                || e.mount_id != mount_id
                || e.mount_gen != mount_gen
                || e.file_id != file_id
            {
                continue;
            }
            if e.flags & PC_F_REMOVED != 0 {
                continue;
            }
            if e.page > keep_page || (e.page == keep_page && tail == 0) {
                e.flags |= PC_F_REMOVED;
                e.flags &= !PC_F_DIRTY;
                crate::frame::set_flags(e.pa, crate::frame::FLAG_REMOVED);
                crate::frame::clear_flags(e.pa, crate::frame::FLAG_DIRTY);
                PC_INVALIDATIONS = PC_INVALIDATIONS.wrapping_add(1);
                pc_put(i, e);
                if e.refs == 0 {
                    if let Some(pa) = pc_remove_locked(i) {
                        free.push(pa);
                    }
                }
            } else if e.page == keep_page && tail != 0 {
                core::ptr::write_bytes(
                    (crate::vmm::phys_to_virt(e.pa) as *mut u8).add(tail),
                    0,
                    PC_PAGE_SIZE as usize - tail,
                );
            }
        }
    }
    for pa in free {
        crate::pmm::free_page(pa);
    }
}

/// Drop every page belonging to a mount slot/generation.  Called by
/// `mount::remove` before the slot is reused; dirty pages are discarded
/// because unmount is only possible with no live mappings and callers must
/// have used msync for durability.
pub unsafe fn pagecache_drop_mount(mount_id: u8, mount_gen: u32) {
    let mut free: alloc::vec::Vec<u64> = alloc::vec::Vec::new();
    {
        let _g = PC_LOCK.lock();
        for i in 0..PC_SLOTS {
            let mut e = pc_get(i);
            if e.state != PC_LIVE || e.mount_id != mount_id || e.mount_gen != mount_gen {
                continue;
            }
            e.flags |= PC_F_REMOVED;
            e.flags &= !PC_F_DIRTY;
            if e.pa != 0 {
                crate::frame::set_flags(e.pa, crate::frame::FLAG_REMOVED);
                crate::frame::clear_flags(e.pa, crate::frame::FLAG_DIRTY);
            }
            PC_INVALIDATIONS = PC_INVALIDATIONS.wrapping_add(1);
            pc_put(i, e);
            if e.refs == 0 {
                if let Some(pa) = pc_remove_locked(i) {
                    free.push(pa);
                }
            }
        }
    }
    for pa in free {
        crate::pmm::free_page(pa);
    }
}

pub fn pagecache_stats() -> PageCacheStats {
    let mut s = PageCacheStats {
        capacity_pages: pagecache_capacity_pages() as u64,
        resident_pages: 0,
        dirty_pages: 0,
        mapped_refs: 0,
        removed_pages: 0,
        hits: 0,
        misses: 0,
        readahead: 0,
        evictions: 0,
        invalidations: 0,
        writebacks: 0,
        write_errors: 0,
    };
    let _g = PC_LOCK.lock();
    unsafe {
        for i in 0..PC_SLOTS {
            let e = pc_get(i);
            if e.state != PC_LIVE {
                continue;
            }
            s.resident_pages += 1;
            s.mapped_refs += e.refs as u64;
            if e.flags & PC_F_DIRTY != 0 {
                s.dirty_pages += 1;
            }
            if e.flags & PC_F_REMOVED != 0 {
                s.removed_pages += 1;
            }
        }
        s.hits = PC_HITS;
        s.misses = PC_MISSES;
        s.readahead = PC_READAHEAD_PAGES;
        s.evictions = PC_EVICTIONS;
        s.invalidations = PC_INVALIDATIONS;
        s.writebacks = PC_WRITEBACKS;
        s.write_errors = PC_WRITE_ERRORS;
    }
    s
}

/// Linux-style initial window: 4x the request up to a quarter of the cap,
/// then 2x, then the cap.  `req` is in pages.
fn get_init_ra_size(req: u32, max: u32) -> u32 {
    let mut n = req.max(1).next_power_of_two();
    if n <= max / 32 {
        n = n.saturating_mul(4);
    } else if n <= max / 4 {
        n = n.saturating_mul(2);
    } else {
        n = max;
    }
    n.min(max).max(1)
}

/// Linux-style growth: 4x until max/16, 2x until max/2, then the cap.
fn get_next_ra_size(cur: u32, max: u32) -> u32 {
    let n = if cur < max / 16 {
        cur.saturating_mul(4)
    } else if cur <= max / 2 {
        cur.saturating_mul(2)
    } else {
        max
    };
    n.min(max).max(1)
}

/// Update the per-file readahead window after a read has been served.
///
/// The trigger follows Linux: the next window is fetched when the reader
/// reaches the async marker, so the request that starts a stream never pays
/// for lookahead before its own bytes, and sequential readers grow from
/// `get_init_ra_size` to the 256 KiB cap.  A window that cannot be admitted
/// because the cache is full halves the cap (AIMD) instead of thrashing.
unsafe fn pagecache_ra_after_read(
    idx: u32,
    offset: u64,
    done: usize,
    ra: &mut crate::sched::fdtable::RaState,
    file_size: u64,
) {
    if done == 0 || ra.flags & crate::sched::fdtable::RA_F_RANDOM != 0 {
        return;
    }
    let max = if ra.max_pages == 0 {
        PC_RA_DEFAULT_MAX
    } else {
        ra.max_pages.min(PC_RA_DEFAULT_MAX)
    };
    if max < PC_RA_MIN {
        return;
    }
    let end = offset.saturating_add(done as u64);
    let next_page = (end + PC_PAGE_SIZE - 1) / PC_PAGE_SIZE;
    let file_pages = (file_size + PC_PAGE_SIZE - 1) / PC_PAGE_SIZE;
    if next_page >= file_pages {
        return;
    }
    let sequential = ra.size != 0 && offset == ra.prev_pos;
    ra.prev_pos = end;
    let in_window = ra.size != 0
        && next_page >= ra.start
        && next_page < ra.start + ra.size as u64;
    if sequential && in_window {
        let marker = ra.start + ra.size.saturating_sub(ra.async_size) as u64;
        if next_page < marker {
            return;
        }
    }
    let (start, size) = if sequential && in_window {
        // Grow from the page the reader is on.  Advancing `start` to the old
        // window end would put the state ahead of the reader; the next page
        // would then look like a seek and reset the window (the warm-read
        // regression).  Starting at `next_page` keeps the reader inside the
        // new window and still grows 4x/2x to the cap.
        (next_page, get_next_ra_size(ra.size, max))
    } else {
        let req = ((done as u64 + PC_PAGE_SIZE - 1) / PC_PAGE_SIZE).max(1) as u32;
        (next_page, get_init_ra_size(req, max))
    };
    if start >= file_pages {
        return;
    }
    let size = size.min((file_pages - start).min(u32::MAX as u64) as u32).max(1);
    let (inserted, attempted) = pagecache_readahead(idx, start, size as u64, file_size);
    if attempted != 0 {
        if inserted.saturating_mul(2) < attempted {
            ra.misses = ra.misses.saturating_add(1);
            ra.hits = 0;
            if ra.misses >= 2 {
                ra.max_pages = (max / 2).max(PC_RA_MIN);
                ra.misses = 0;
            }
        } else {
            ra.hits = ra.hits.saturating_add(1);
            ra.misses = 0;
            if ra.hits >= 8 {
                ra.max_pages = (max.saturating_mul(2)).min(PC_RA_DEFAULT_MAX);
                ra.hits = 0;
            }
        }
    }
    ra.start = start;
    ra.size = size;
    ra.async_size = (size / 2).max(1);
}

/// Cached read path.  The requested pages are filled and copied first; the
/// per-open-file lookahead runs only afterwards.  Kernel-internal callers
/// that pass `None` get no speculative I/O.
unsafe fn read_at_cached_inner(
    idx: u32,
    offset: u64,
    out: &mut [u8],
    ra: Option<&mut crate::sched::fdtable::RaState>,
) -> Result<usize, Error> {
    let Some((mount_id, _, file_id)) = pc_key(idx) else {
        // Unlinked-but-open (or otherwise non-cacheable) mounted node: read
        // the filesystem directly instead of failing the descriptor.
        let n = node(idx).ok_or(Error::NotFound)?;
        return mount::read_at(n.mount_id, n.file_id, offset, out);
    };
    let file_size = size(idx);
    if offset >= file_size || out.is_empty() {
        return Ok(0);
    }
    let want = out.len().min((file_size - offset) as usize);
    // A buffered read usually spans several pages.  Fill the pages it will
    // consume in one contiguous backing read so a 256 KiB package read does
    // not become 64 separate 4 KiB FFS2 reads/page-cache misses.  The helper
    // skips pages already cached and falls back to single pages when a
    // contiguous run cannot be allocated.
    if want > PC_PAGE_SIZE as usize {
        let first = offset / PC_PAGE_SIZE;
        let last = (offset + want as u64 - 1) / PC_PAGE_SIZE;
        let pages = (last - first + 1).min(PC_RA_BATCH_PAGES);
        pagecache_readahead(idx, first, pages, file_size);
    }
    let mut done = 0usize;
    while done < want {
        let cur = offset + done as u64;
        let page = cur / PC_PAGE_SIZE;
        let page_off = (cur % PC_PAGE_SIZE) as usize;
        let chunk = (PC_PAGE_SIZE as usize - page_off).min(want - done);
        let pa = match pagecache_get_page_sized(idx, page, file_size) {
            Some(pa) => pa,
            None => {
                // The bounded cache could not admit the page (full of mapped
                // or dirty pages): serve this chunk straight from the mount.
                match mount::read_at(mount_id, file_id, cur, &mut out[done..done + chunk]) {
                    Ok(0) => break,
                    Ok(n) => {
                        done += n;
                        if n < chunk {
                            break;
                        }
                        continue;
                    }
                    Err(e) => return Err(e),
                }
            }
        };
        let src = core::slice::from_raw_parts(
            crate::vmm::phys_to_virt(pa) as *const u8,
            PC_PAGE_SIZE as usize,
        );
        out[done..done + chunk].copy_from_slice(&src[page_off..page_off + chunk]);
        pagecache_put(pa);
        done += chunk;
    }
    if let Some(ra) = ra {
        pagecache_ra_after_read(idx, offset, done, ra, file_size);
    }
    Ok(done)
}

unsafe fn read_at_cached(idx: u32, offset: u64, out: &mut [u8]) -> Result<usize, Error> {
    read_at_cached_inner(idx, offset, out, None)
}

/// Read through the page cache with per-open-file adaptive readahead.
/// Used by the Linux `read`/`pread64` file path; `dup`/`fork` share `ra`
/// because they share the open file description.
pub unsafe fn read_at_ra(
    idx: u32,
    offset: u64,
    out: &mut [u8],
    ra: &mut crate::sched::fdtable::RaState,
) -> Result<usize, Error> {
    let n = node(idx).ok_or(Error::NotFound)?;
    if n.is_dir {
        return Err(Error::IsDirectory);
    }
    if n.dev != 0 {
        return Err(Error::NoDevice);
    }
    if n.mount_id != 0 {
        return read_at_cached_inner(idx, offset, out, Some(ra));
    }
    // memfs/initrd reads are direct copies.  Drop any mounted-file window so
    // a later seek cannot inherit a stale sequential run.
    ra.size = 0;
    read_at_result(idx, offset, out)
}

pub unsafe fn read_at(idx: u32, offset: u64, out: &mut [u8]) -> Result<usize, &'static str> {
    read_at_result(idx, offset, out).map_err(|_| "read failed")
}

pub unsafe fn read_at_result(idx: u32, offset: u64, out: &mut [u8]) -> Result<usize, Error> {
    let n = node(idx).ok_or(Error::NotFound)?;
    if n.is_dir {
        return Err(Error::IsDirectory);
    }
    if n.dev != 0 {
        return Err(Error::NoDevice);
    }
    if n.mount_id != 0 {
        // Mounted filesystems use the bounded page cache, with readahead for
        // page-aligned sequential reads.  memfs/initrd stay on their direct
        // pointer copy below.
        return read_at_cached(idx, offset, out);
    }
    let off = offset as usize;
    if offset >= n.size {
        return Ok(0);
    }
    let nread = out.len().min((n.size - offset) as usize);
    ptr::copy_nonoverlapping(n.data.add(off), out.as_mut_ptr(), nread);
    Ok(nread)
}

/// Direct read for an `O_DIRECT` descriptor: mounted files go straight to the
/// filesystem with the caller's large buffer and bypass the 4 KiB page cache,
/// its copy and its speculative readahead.  Whole-tree audits use this so one
/// 1 MiB read reaches FFS2 as contiguous runs instead of 256 page fills.
pub unsafe fn read_at_uncached(
    idx: u32,
    offset: u64,
    out: &mut [u8],
) -> Result<usize, Error> {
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

pub fn path_string(idx: u32, out: &mut [u8]) -> usize {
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

pub fn open_ref(idx: u32) {
    unsafe {
        if idx as usize >= NODES_CAP || !nodes_at![idx as usize].used {
            return;
        }
        nodes_at![idx as usize].open_refs = nodes_at![idx as usize].open_refs.saturating_add(1);
        let m = nodes_at![idx as usize].mount_id;
        if m != 0 {
            mount::add_ref(m);
        }
    }
}

pub fn release_ref(idx: u32) {
    unsafe {
        if idx as usize >= NODES_CAP || !nodes_at![idx as usize].used {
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
                for j in 0..NODES_CAP {
                    if j as u32 != cur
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
            free_slot(cur);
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

    // Authorization engine: an explicit AuthView (fsuid + capability
    // projection), never euid alone.  A root identity with an empty
    // projection loses DAC bypass; CAP_DAC_OVERRIDE covers read/write but a
    // regular-file exec still needs an x bit.
    let auth_path = "/tmp/vfs-auth.txt";
    if let Ok(aidx) = create_file_p(auth_path) {
        nodes_at![aidx as usize].mode = 0;
        let base = AuthView {
            fsuid: 1000,
            fsgid: 1000,
            groups: [0; crate::cred::NGROUPS_MAX],
            ngroups: 0,
            umask: 0o022,
            caps: 0,
        };
        let root_no_caps = AuthView { fsuid: 0, fsgid: 0, ..base };
        let dac = AuthView {
            caps: 1u64 << crate::linux_abi::caps::CAP_DAC_OVERRIDE,
            ..base
        };
        let read_search = AuthView {
            caps: 1u64 << crate::linux_abi::caps::CAP_DAC_READ_SEARCH,
            ..base
        };
        if may_access_view(aidx, &root_no_caps, MAY_READ)
            || may_access_view(aidx, &root_no_caps, MAY_WRITE)
        {
            ok = false;
        }
        if !may_access_view(aidx, &dac, MAY_READ)
            || !may_access_view(aidx, &dac, MAY_WRITE)
            || may_access_view(aidx, &dac, MAY_EXEC)
        {
            ok = false;
        }
        if !may_access_view(aidx, &read_search, MAY_READ)
            || may_access_view(aidx, &read_search, MAY_WRITE)
        {
            ok = false;
        }
        // Any x bit enables the CAP_DAC_OVERRIDE exec override.
        nodes_at![aidx as usize].mode = 0o100;
        if !may_access_view(aidx, &dac, MAY_EXEC)
            || may_access_view(aidx, &read_search, MAY_EXEC)
        {
            ok = false;
        }
        let _ = unlink(auth_path);
    } else {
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
    // `NODES_USED` is exact by construction; scanning the (up to 2^18 entry)
    // table on every `mem` invocation is unnecessary.
    unsafe { NODES_USED }
}
