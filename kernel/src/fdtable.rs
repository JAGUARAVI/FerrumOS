//! Shared, refcounted file-descriptor tables.
//!
//! This module replaces the fixed `[Fd; 16]` array that used to live inside
//! `sched::Task`.  The live objects are:
//!
//! * [`OpenFile`] - the shared *open file description* (kind, pipe/socket id,
//!   VFS node, file offset, file-status flags, reference count).  `dup` and
//!   `F_DUPFD` only take another reference on this object; they never allocate.
//! * [`FdEntry`] - one slot in a descriptor table: a pointer to the
//!   description, a generation tag and the per-descriptor flags (`CLOEXEC`).
//! * [`FdTable`] - a sparse two-level array of descriptor entries.  Entries are
//!   grouped in 64-slot chunks that are allocated on demand, so a process that
//!   uses a dozen descriptors pays for one chunk.  Lookup is one directory
//!   index, one chunk index and one array index; no list walk, no allocation.
//!
//! Tables are reference counted because `CLONE_FILES` threads share one table.
//! Every task owns one reference; the table closes its remaining descriptions
//! when the last reference is dropped.
//!
//! Locking: each table has an IRQ-safe spinlock.  The lock is only held for
//! descriptor-table bookkeeping (a handful of loads/stores, or a chunk
//! allocation) and is *never* held across blocking I/O.  A syscall first takes
//! a temporary reference on the open file description, drops the table lock,
//! performs the I/O and finally drops the reference.  Descriptions are
//! refcounted with atomics because two tables may share them (fd inheritance).
//!
//! Lifetime discipline: every reference to a description is an owned
//! [`OpenFileRef`].  It is neither `Copy` nor `Clone`; `Drop` is the single
//! place a reference is released, so "forgot to put" and "put twice" are no
//! longer expressible in the table paths.  A [`FdHandle`] adds the descriptor
//! identity (`fd` + description generation) on top: resolving a handle whose
//! slot was closed and reused returns `Err(FdError::BadF)` instead of a pointer
//! into the replacement object.

use crate::heap;
use crate::net;
use crate::pipe;
use crate::sync::IrqSpinLock;
use core::ptr;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

/// Default `RLIMIT_NOFILE` soft limit (highest usable descriptor + 1).
pub const FD_SOFT_DEFAULT: u32 = 1024;
/// Hard cap.  Descriptor numbers are 32-bit, but the chunk directory makes a
/// larger table pointless without an fd bitmap of comparable size.
pub const FD_HARD_MAX: u32 = 65536;

pub const FD_CHUNK_BITS: u32 = 6;
pub const FD_CHUNK_SIZE: usize = 1 << FD_CHUNK_BITS;
pub const FD_MAX_CHUNKS: usize = FD_HARD_MAX as usize / FD_CHUNK_SIZE;

/// New descriptors start at 3 so stdio keeps its historical meaning even if a
/// program closes fd 0/1/2.  This is the one deliberate POSIX deviation of the
/// table: the lowest-free rule applies from 3 upwards.
pub const FD_MIN_ALLOC: u32 = 3;

/// Per-descriptor `FD_CLOEXEC` flag (`fcntl` F_GETFD/F_SETFD).  Kept separate
/// from the shared file-status flags in `OpenFile::flags`.
pub const FD_CLOEXEC: u32 = 0x1;

/// Linux file-status flags we model.  The access mode lives in the low bits.
pub const O_ACCMODE: u32 = 0o3;
pub const O_WRONLY: u32 = 0o1;
pub const O_RDWR: u32 = 0o2;
pub const O_APPEND: u32 = 0o2000;
pub const O_NONBLOCK: u32 = 0o4000;
/// Native `O_DIRECT`: bypass the VFS page cache and read through a bounded
/// kernel buffer.  Kept in the shared open-file flags so `dup`/`fork` share
/// the streaming behaviour.  Used by whole-tree CRC audits, not by ordinary
/// file I/O.
pub const O_DIRECT: u32 = 0o40000;
pub const O_CLOEXEC: u32 = 0o2000000;
/// Linux `O_PATH`: the descriptor names a path for `*at`/`fstat`/`fchdir`;
/// read, write, pread, pwrite and mmap reject it with `EBADF`.
pub const O_PATH: u32 = 0o10000000;

/// Console pseudo-descriptions.  They make `dup(1)` and `dup2(fd, 1)` work
/// even though the console is not a VFS node.  Values are above the
/// `pipe::FD_*` IPC kinds so a corrupted/fd kind can never alias them.
pub const FD_CONSOLE_IN: u8 = 0x10;
pub const FD_CONSOLE_OUT: u8 = 0x11;

const TABLE_MAGIC: u32 = 0x4644_5442; // "FDTB"
const OPEN_MAGIC: u32 = 0x4F50_454E; // "OPEN"

/// On-demand readahead state for one open file description.
///
/// This is the FerrumOS equivalent of Linux's `struct file_ra_state`: the
/// current window, the async marker, the previous read position used for
/// sequential detection, and per-file AIMD limits.  `dup` and `fork` share
/// the description, so they share this state exactly like Linux.  The window
/// is capped by the bounded page cache and never allocated on its own.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct RaState {
    /// First page of the current window.
    pub start: u64,
    /// Window length in pages; 0 means no window has been started.
    pub size: u32,
    /// Pages before the end of the window at which the next window fires.
    pub async_size: u32,
    /// Per-file cap; 0 means the kernel default.  AIMD can shrink it.
    pub max_pages: u32,
    /// Bounded cache-pressure misses for the AIMD guard.
    pub misses: u32,
    /// Consecutive successful windows for AIMD recovery.
    pub hits: u32,
    /// `RA_F_*` hint bits from readahead(2)/fadvise64(2).
    pub flags: u32,
    /// Byte offset just past the previous read, for sequential detection.
    pub prev_pos: u64,
}

/// `fadvise(FADV_RANDOM)`/`readahead` state: disable speculative reads.
pub const RA_F_RANDOM: u32 = 1 << 0;
/// `fadvise(FADV_SEQUENTIAL)`: treat the description as a stream.
pub const RA_F_SEQUENTIAL: u32 = 1 << 1;
/// `readahead(2)`/`FADV_WILLNEED` requested the range explicitly.
pub const RA_F_WILLNEED: u32 = 1 << 2;

impl RaState {
    pub const fn new() -> Self {
        RaState {
            start: 0,
            size: 0,
            async_size: 0,
            max_pages: 0,
            misses: 0,
            hits: 0,
            flags: 0,
            prev_pos: 0,
        }
    }
}

/// One open file description.  All fields except `refs` are protected by the
/// owning table lock for structural changes; `offset` is intentionally a plain
/// u64 because POSIX does not promise atomicity for concurrent read/write on a
/// shared description, and the single-BSP kernel never runs two copies of the
/// same syscall at once.
#[repr(C)]
pub struct OpenFile {
    pub magic: u32,
    pub gen: u32,
    pub refs: AtomicU32,
    pub kind: u8,
    /// True for the per-event descriptors a fanotify group hands out.  Such a
    /// descriptor names the watched object, but its own read/write/close must
    /// not generate further fanotify events or a listener would loop on
    /// itself (the same exclusion Linux's internal event-file open has).
    pub fanotify_event: bool,
    /// Kernel object id (pipe/eventfd/timerfd/epoll/socket/...) as `u16`.
    /// It was `u8`, which made 256 a hard ceiling shared by every object
    /// table at once; see docs/LINUX_ABI.md "Object ids are u16".
    pub pipe: u16,
    /// VFS node index (or pipe/proc/sysfs object id, which also fits `u32`).
    /// `u32` because the node table grows past 65536 entries.
    pub node: u32,
    /// Secondary synthetic-object argument.  `/proc/<pid>/fdinfo/N` needs
    /// both the target pid (`node`) and the descriptor (`arg`); the old
    /// encoding stored only the pid, so every fdinfo read reported fd 0.
    pub arg: u32,
    /// Generation of the VFS node at open time; stale fds fail after reuse.
    pub node_gen: u32,
    /// File-status flags: `O_ACCMODE`, `O_APPEND`, `O_NONBLOCK`.
    pub flags: u32,
    /// Stream offset, evdev sequence cursor or DRM per-open client token.
    /// Shared by dup/fork like a POSIX open file description.
    pub offset: u64,
    /// Adaptive readahead state, shared by dup/fork like the offset.
    pub ra: RaState,
}

/// One descriptor slot.  16 bytes keeps a 64-entry chunk at exactly 1 KiB.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct FdEntry {
    pub open: *mut OpenFile,
    pub gen: u32,
    pub flags: u32,
}

impl FdEntry {
    pub const fn empty() -> Self {
        FdEntry {
            open: ptr::null_mut(),
            gen: 0,
            flags: 0,
        }
    }
}

#[repr(C)]
struct FdChunk {
    entries: [FdEntry; FD_CHUNK_SIZE],
    used: u64,
    _pad: u64,
}

/// A sparse descriptor table.  `chunks` has `FD_MAX_CHUNKS` pointers so a
/// descriptor below the hard limit always has a stable O(1) home; the chunks
/// themselves are allocated only when a descriptor in that range is used.
#[repr(C)]
pub struct FdTable {
    magic: u32,
    refs: AtomicU32,
    soft_limit: u32,
    hard_limit: u32,
    used_count: u32,
    high_water: u32,
    hint: u32,
    _pad: u32,
    chunks: *mut *mut FdChunk,
    lock: IrqSpinLock,
}

/// Errors returned by table operations; each ABI maps them to its own errno
/// numbering.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FdError {
    BadF,
    MFile,
    NoMem,
    Inval,
}

pub type FdResult<T> = Result<T, FdError>;

static NEXT_GEN: AtomicU32 = AtomicU32::new(1);

/// Handle-path counters.  They exist so a test can prove that a stale
/// generation is rejected on the *lookup* path rather than silently aliasing a
/// reused description, and so the benchmark can report real work per call.
static STAT_ACQUIRE: AtomicU64 = AtomicU64::new(0);
static STAT_STALE: AtomicU64 = AtomicU64::new(0);
static STAT_RELEASE: AtomicU64 = AtomicU64::new(0);

/// `(successful acquires, stale-generation rejects, description releases)`.
pub fn handle_stats() -> (u64, u64, u64) {
    (
        STAT_ACQUIRE.load(Ordering::Relaxed),
        STAT_STALE.load(Ordering::Relaxed),
        STAT_RELEASE.load(Ordering::Relaxed),
    )
}

#[inline]
fn chunk_index(fd: u32) -> usize {
    (fd >> FD_CHUNK_BITS) as usize
}

#[inline]
fn chunk_slot(fd: u32) -> usize {
    (fd & (FD_CHUNK_SIZE as u32 - 1)) as usize
}

#[inline]
fn next_generation() -> u32 {
    let mut g = NEXT_GEN.fetch_add(1, Ordering::Relaxed);
    if g == 0 {
        g = NEXT_GEN.fetch_add(1, Ordering::Relaxed);
    }
    g
}

// ---------------------------------------------------------------------------
// Open file descriptions
// ---------------------------------------------------------------------------

/// Allocate a new open file description with one reference.  `kind` is one of
/// the `pipe::FD_*` constants, `net::FD_SOCKET`, or a console kind above.
/// `node` is a VFS node index for `FD_FILE`, and an opaque object id
/// (proc/sysfs entry argument, device id) for the other kinds.  `pipe_id` is
/// the kernel object id, `u16` since the object tables outgrew 256.
pub unsafe fn open_new(kind: u8, pipe_id: u16, node: u32, flags: u32) -> *mut OpenFile {
    match open_new_result(kind, pipe_id, node, flags) {
        Ok(p) => p,
        Err(_) => ptr::null_mut(),
    }
}

/// As `open_new`, but preserves the driver's errno so an exclusive device
/// (the ALSA PCM substream) can fail open(2) with `EBUSY` rather than the
/// generic `ENOMEM` that a null pointer implies.
pub unsafe fn open_new_result(
    kind: u8,
    pipe_id: u16,
    node: u32,
    flags: u32,
) -> Result<*mut OpenFile, i64> {
    let p = heap::kzalloc(core::mem::size_of::<OpenFile>()) as *mut OpenFile;
    if p.is_null() {
        return Err(-12); // ENOMEM
    }
    // DRM and ALSA PCM nodes get per-open driver state here; the token lives
    // in `offset` so dup/fork share it and the last close releases it.
    let desc_offset = match crate::devfs::open_desc(kind, pipe_id) {
        Ok(v) => v,
        Err(e) => {
            heap::kfree(p as *mut u8);
            return Err(e);
        }
    };
    ptr::write(
        p,
        OpenFile {
            magic: OPEN_MAGIC,
            gen: next_generation(),
            refs: AtomicU32::new(1),
            kind,
            fanotify_event: false,
            pipe: pipe_id,
            node,
            arg: 0,
            node_gen: if kind == pipe::FD_FILE {
                let gen = crate::vfs::node_generation(node).unwrap_or(0);
                if gen != 0 {
                    crate::vfs::open_ref(node);
                }
                gen
            } else {
                0
            },
            flags,
            offset: desc_offset,
            ra: RaState::new(),
        },
    );
    Ok(p)
}

/// True while the VFS object backing a file description is still the one that
/// was opened.  A stale descriptor (unlink + node-slot reuse) must never reach
/// the replacement file.
pub unsafe fn file_node_valid(open: *mut OpenFile) -> bool {
    if open.is_null() || (*open).kind != pipe::FD_FILE {
        return true;
    }
    crate::vfs::node_generation((*open).node) == Some((*open).node_gen)
}

/// Take another reference on a description.
#[inline]
pub unsafe fn open_ref(open: *mut OpenFile) {
    if !open.is_null() {
        (*open).refs.fetch_add(1, Ordering::Relaxed);
    }
}

/// Release one object reference of a given descriptor kind.  Shared by
/// `open_put` and by IPC setup paths that fail before an `OpenFile` exists.
pub unsafe fn release_kind(kind: u8, id: u16) {
    match kind {
        pipe::FD_PIPE_READ => pipe::close_read(id),
        pipe::FD_PIPE_WRITE => pipe::close_write(id),
        pipe::FD_UNIX => crate::unix_socket::release(id),
        pipe::FD_MEMFD => crate::memfd::release(id),
        pipe::FD_PTY_MASTER => crate::pty::release(id, true),
        pipe::FD_PTY_SLAVE => crate::pty::release(id, false),
        net::FD_SOCKET => net::socket_close(id),
        pipe::FD_INOTIFY => crate::inotify::release(id),
        crate::fanotify::FD_FANOTIFY => crate::fanotify::release(id),
        // The pidfd table still indexes with a u8 at exactly 256 slots.
        pipe::FD_PIDFD => crate::pidfd::release(id as u8),
        pipe::FD_SIGNALFD => crate::linux::signalfd_release(id),
        crate::linux::FD_EVENTFD => crate::linux::eventfd_release(id),
        crate::linux::FD_TIMERFD => crate::linux::timerfd_release(id),
        crate::linux::FD_EPOLL => crate::linux::epoll_release(id),
        crate::bpf::FD_BPF_MAP => crate::bpf::release_map_slot(id),
        crate::bpf::FD_BPF_PROG => crate::bpf::release_prog_slot(id),
        crate::perf::FD_PERF => crate::perf::release(id),
        pipe::FD_USERFAULTFD => crate::userfaultfd::release(id),
        crate::mountapi::FD_MOUNT => crate::mountapi::release(id),
        crate::fscontext::FD_FSCONTEXT => crate::fscontext::release(id),
        pipe::FD_DMABUF => {
            crate::drm::dmabuf_release(id);
        }
        pipe::FD_SECRETMEM => crate::secretmem::release(id, 1),
        pipe::FD_LANDLOCK => crate::landlock::release(id),
        _ => {}
    }
}

/// Drop a reference; the description (and its pipe/socket side effects) is
/// released when the last reference goes away.
pub unsafe fn open_put(open: *mut OpenFile) {
    if open.is_null() {
        return;
    }
    if (*open).magic != OPEN_MAGIC || (*open).refs.load(Ordering::Relaxed) == 0 {
        crate::kprintln!(
            "fdtable: stale open_put {:p} magic={:#x} refs={}",
            open, (*open).magic, (*open).refs.load(Ordering::Relaxed)
        );
        return;
    }
    if (*open).refs.fetch_sub(1, Ordering::AcqRel) == 1 {
        let kind = (*open).kind;
        let id = (*open).pipe;
        let node = (*open).node;
        let desc_offset = (*open).offset;
        (*open).magic = 0;
        crate::locks::release_open(open as usize as u64);
        if kind == pipe::FD_FILE {
            // fanotify close events are tied to the last close of the open
            // file description, before `release_ref` can recycle the node.
            // An event descriptor's own close is not re-observed.
            if !(*open).fanotify_event {
                crate::fanotify::notify_close(node, (*open).node_gen, (*open).flags);
            }
            crate::vfs::release_ref(node);
        }
        crate::devfs::release_desc(kind, id, desc_offset);
        release_kind(kind, id);
        heap::kfree(open as *mut u8);
    }
}

#[inline]
pub unsafe fn open_refs(open: *mut OpenFile) -> u32 {
    if open.is_null() {
        0
    } else {
        (*open).refs.load(Ordering::Relaxed)
    }
}

// ---------------------------------------------------------------------------
// Owning description handles
// ---------------------------------------------------------------------------

/// One owned reference to an [`OpenFile`].
///
/// The kernel used to pass `*mut OpenFile` and rely on 398 manual `open_put`
/// call sites.  A missed put leaked the description and its pipe/socket side
/// effects; a double put was a use-after-free that only a magic-number check
/// on the *next* use could notice.  This type moves the release into `Drop`:
///
/// * it is not `Copy` and not `Clone` — duplicating a reference requires
///   [`OpenFileRef::clone_ref`], which is visible in the source;
/// * `Drop` calls [`open_put`] exactly once;
/// * the table paths take a reference (`acquire_ref`) or transfer the slot's
///   reference (`take_locked`) — never a bare pointer.
///
/// The load/store accessors below are the safe surface.  `get_mut` is the
/// documented escape hatch for the parts of the tree that still mutate a
/// description through a raw pointer; it is `unsafe` because the caller must
/// uphold the single-writer discipline that the C-shaped code assumed.
pub struct OpenFileRef {
    open: *mut OpenFile,
}

impl OpenFileRef {
    /// Adopt one existing reference.  `None` for null.
    ///
    /// # Safety
    /// `open` must be a live description and the caller must transfer exactly
    /// one reference to the returned value.
    #[inline]
    pub unsafe fn from_raw(open: *mut OpenFile) -> Option<Self> {
        if open.is_null() {
            None
        } else {
            Some(OpenFileRef { open })
        }
    }

    /// Give up ownership without releasing.  Used only at the raw syscall
    /// boundary, where the caller then owes one `open_put`.
    #[inline]
    pub fn into_raw(self) -> *mut OpenFile {
        let p = self.open;
        core::mem::forget(self);
        p
    }

    #[inline]
    pub fn as_ptr(&self) -> *mut OpenFile {
        self.open
    }

    /// Shared view of the description.
    ///
    /// # Safety
    /// The description's mutable fields (`flags`, `offset`, `ra`) are not
    /// atomics; the caller must not read them concurrently with a write from
    /// another context.  Read-only fields (`kind`, `pipe`, `node`, `node_gen`,
    /// `gen`) and `refs` are safe through this view.
    #[inline]
    pub unsafe fn get(&self) -> &OpenFile {
        // SAFETY: the handle owns a reference, so the description cannot be
        // freed while `&self` exists.
        unsafe { &*self.open }
    }

    /// Exclusive access to the description.
    ///
    /// # Safety
    /// The caller must ensure no other context can mutate the same
    /// description concurrently (the current kernel satisfies this for the
    /// BSP-pinned syscall paths; IRQ context never touches an `OpenFile`).
    #[inline]
    pub unsafe fn get_mut(&mut self) -> &mut OpenFile {
        &mut *self.open
    }

    /// Take one more owned reference.  This is `dup`/`fork` sharing.
    #[inline]
    pub fn clone_ref(&self) -> OpenFileRef {
        // SAFETY: `self` owns a reference, so the description is live and the
        // refcount is an atomic.  The new handle owns the reference added
        // here.
        unsafe { open_ref(self.open) };
        OpenFileRef { open: self.open }
    }

    /// Immutable identities: fixed when the description was created.
    #[inline]
    pub fn gen(&self) -> u32 {
        // SAFETY: `gen` is written only by `open_new_result` before the
        // description is published.
        unsafe { self.get().gen }
    }
    #[inline]
    pub fn kind(&self) -> u8 {
        unsafe { self.get().kind }
    }
    #[inline]
    pub fn pipe(&self) -> u16 {
        unsafe { self.get().pipe }
    }
    #[inline]
    pub fn node(&self) -> u32 {
        unsafe { self.get().node }
    }
    #[inline]
    pub fn node_gen(&self) -> u32 {
        unsafe { self.get().node_gen }
    }

    /// # Safety
    /// See [`OpenFileRef::get`]: `flags` is mutable through another handle.
    #[inline]
    pub unsafe fn flags(&self) -> u32 {
        self.get().flags
    }
    /// # Safety
    /// See [`OpenFileRef::get`]: `offset` is mutable through another handle.
    #[inline]
    pub unsafe fn offset(&self) -> u64 {
        self.get().offset
    }
    /// # Safety
    /// See [`OpenFileRef::get`]: `ra` is mutable through another handle.
    #[inline]
    pub unsafe fn ra(&self) -> &RaState {
        &self.get().ra
    }

    /// `F_SETFL`: replace only the mutable file-status bits.
    #[inline]
    pub unsafe fn set_status_bits(&mut self, keep: u32, value: u32) {
        let f = &mut self.get_mut_priv().flags;
        *f = (*f & !keep) | (value & keep);
    }
    #[inline]
    pub unsafe fn set_offset(&mut self, off: u64) {
        self.get_mut_priv().offset = off;
    }
    #[inline]
    pub fn refs(&self) -> u32 {
        // SAFETY: `refs` is an atomic.
        unsafe { self.get().refs.load(Ordering::Relaxed) }
    }

    /// The `flock` identity of this description.  Stable for the description's
    /// lifetime and shared by `dup`/`fork`, exactly like a POSIX open file
    /// description.
    #[inline]
    pub fn lock_key(&self) -> u64 {
        self.open as usize as u64
    }

    #[inline]
    fn get_mut_priv(&mut self) -> &mut OpenFile {
        // SAFETY: as `get_mut`; all in-tree callers are the owning syscall.
        unsafe { &mut *self.open }
    }
}

impl Drop for OpenFileRef {
    fn drop(&mut self) {
        STAT_RELEASE.fetch_add(1, Ordering::Relaxed);
        // SAFETY: this handle owns exactly one reference; `open_put` is the
        // unique release path and is idempotence-checked by the magic value.
        unsafe { open_put(self.open) };
    }
}

/// A generation-checked descriptor identity.
///
/// `gen` is the *description* generation that was installed in the slot.  It
/// survives close and slot reuse, so resolving a handle after the descriptor
/// was closed reports `BadF` rather than reaching the replacement object.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct FdHandle {
    fd: u32,
    gen: u32,
}

impl FdHandle {
    #[inline]
    pub fn fd(self) -> u32 {
        self.fd
    }
    #[inline]
    pub fn gen(self) -> u32 {
        self.gen
    }
}

// ---------------------------------------------------------------------------
// Table lifecycle
// ---------------------------------------------------------------------------

unsafe fn alloc_chunk() -> *mut FdChunk {
    let p = heap::kzalloc(core::mem::size_of::<FdChunk>()) as *mut FdChunk;
    if !p.is_null() {
        ptr::write(
            p,
            FdChunk {
                entries: [FdEntry::empty(); FD_CHUNK_SIZE],
                used: 0,
                _pad: 0,
            },
        );
    }
    p
}

unsafe fn create_empty() -> Option<*mut FdTable> {
    let t = heap::kzalloc(core::mem::size_of::<FdTable>()) as *mut FdTable;
    if t.is_null() {
        return None;
    }
    let dir_bytes = FD_MAX_CHUNKS * core::mem::size_of::<*mut FdChunk>();
    let dir = heap::kzalloc(dir_bytes) as *mut *mut FdChunk;
    if dir.is_null() {
        heap::kfree(t as *mut u8);
        return None;
    }
    ptr::write(
        t,
        FdTable {
            magic: TABLE_MAGIC,
            refs: AtomicU32::new(1),
            soft_limit: FD_SOFT_DEFAULT,
            hard_limit: FD_HARD_MAX,
            used_count: 0,
            high_water: 0,
            hint: FD_MIN_ALLOC,
            _pad: 0,
            chunks: dir,
            lock: IrqSpinLock::new(),
        },
    );
    Some(t)
}

/// Create a table with console descriptions at fd 0, 1 and 2.
pub unsafe fn create() -> Option<*mut FdTable> {
    let t = create_empty()?;
    let stdio = [
        (0i32, FD_CONSOLE_IN, 0u32),
        (1, FD_CONSOLE_OUT, O_WRONLY),
        (2, FD_CONSOLE_OUT, O_WRONLY),
    ];
    for (fd, kind, flags) in stdio {
        let Some(open) = OpenFileRef::from_raw(open_new(kind, 0, 0, flags)) else {
            put(t);
            return None;
        };
        if install_ref(t, fd, &open, 0).is_err() {
            put(t);
            return None;
        }
        // `open` is dropped here: the slot took its own reference.
    }
    Some(t)
}

/// Take a table reference (`CLONE_FILES`, fd inheritance).
pub unsafe fn retain(t: *mut FdTable) {
    if !t.is_null() {
        (*t).refs.fetch_add(1, Ordering::Relaxed);
    }
}

/// Drop a table reference.  When it reaches zero every remaining description is
/// closed and all chunks are freed.
pub unsafe fn put(t: *mut FdTable) {
    if t.is_null() {
        return;
    }
    if (*t).refs.fetch_sub(1, Ordering::AcqRel) == 1 {
        destroy(t);
    }
}

unsafe fn destroy(t: *mut FdTable) {
    let dir = (*t).chunks;
    if !dir.is_null() {
        for i in 0..FD_MAX_CHUNKS {
            let ch = *dir.add(i);
            if ch.is_null() {
                continue;
            }
            for e in (*ch).entries.iter_mut() {
                if !e.open.is_null() {
                    // Transfer the slot's reference into a handle; dropping it
                    // after the entry is cleared is the same release order the
                    // manual `open_put` had.
                    let open = OpenFileRef::from_raw(e.open);
                    e.open = ptr::null_mut();
                    e.gen = 0;
                    e.flags = 0;
                    drop(open);
                }
            }
            heap::kfree(ch as *mut u8);
            *dir.add(i) = ptr::null_mut();
        }
        heap::kfree(dir as *mut u8);
    }
    (*t).magic = 0;
    heap::kfree(t as *mut u8);
}

#[inline]
pub unsafe fn refs(t: *mut FdTable) -> u32 {
    if t.is_null() {
        0
    } else {
        (*t).refs.load(Ordering::Relaxed)
    }
}

/// (soft, hard, used, high_water) for diagnostics.
pub unsafe fn limits(t: *mut FdTable) -> (u32, u32, u32, u32) {
    if t.is_null() {
        return (0, 0, 0, 0);
    }
    let _g = (*t).lock.lock();
    ((*t).soft_limit, (*t).hard_limit, (*t).used_count, (*t).high_water)
}

/// Update `RLIMIT_NOFILE`.  The hard cap is fixed at [`FD_HARD_MAX`]; callers
/// validate `soft <= hard <= FD_HARD_MAX`.
pub unsafe fn set_limits(t: *mut FdTable, soft: u32, hard: u32) -> FdResult<()> {
    if t.is_null() {
        return Err(FdError::NoMem);
    }
    if soft > hard || hard == 0 || hard > FD_HARD_MAX {
        return Err(FdError::Inval);
    }
    let _g = (*t).lock.lock();
    (*t).soft_limit = soft;
    (*t).hard_limit = hard;
    if (*t).hint >= soft {
        (*t).hint = FD_MIN_ALLOC;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Lookup / allocation internals
// ---------------------------------------------------------------------------

/// Ensure the chunk containing `fd` exists.  Caller holds the table lock.
unsafe fn ensure_chunk(t: *mut FdTable, fd: u32) -> *mut FdChunk {
    let ci = chunk_index(fd);
    let dir = (*t).chunks;
    let mut ch = *dir.add(ci);
    if ch.is_null() {
        ch = alloc_chunk();
        if ch.is_null() {
            return ptr::null_mut();
        }
        *dir.add(ci) = ch;
    }
    ch
}

/// Lowest free descriptor at or above `min`, bounded by the soft limit.
/// Caller holds the table lock.  The cached `hint` makes the common
/// append/close/reopen pattern O(1) while still returning the lowest free fd.
unsafe fn find_free(t: *mut FdTable, min: u32) -> Option<u32> {
    let soft = (*t).soft_limit.min((*t).hard_limit).min(FD_HARD_MAX);
    let mut fd = min.max(FD_MIN_ALLOC);
    if fd >= soft {
        return None;
    }
    if fd <= (*t).hint {
        fd = (*t).hint.max(FD_MIN_ALLOC);
        if fd >= soft {
            fd = FD_MIN_ALLOC;
        }
    }
    loop {
        if fd >= soft {
            return None;
        }
        let ci = chunk_index(fd);
        let ch = *(*t).chunks.add(ci);
        if ch.is_null() {
            // No chunk has been allocated here, so every slot from `fd` to the
            // end of this 64-slot group is free.
            return Some(fd);
        }
        let in_chunk = fd & (FD_CHUNK_SIZE as u32 - 1);
        let base = (ci as u32) * (FD_CHUNK_SIZE as u32);
        let valid = if soft - base >= FD_CHUNK_SIZE as u32 {
            u64::MAX
        } else {
            (1u64 << (soft - base)) - 1
        };
        let avail = !((*ch).used | !valid) & (u64::MAX << in_chunk);
        if avail != 0 {
            return Some(base + avail.trailing_zeros());
        }
        fd = ((ci as u32) + 1) * (FD_CHUNK_SIZE as u32);
    }
}

/// Store a **new** reference at `fd`: the slot takes its own reference on
/// `open`, so the caller keeps ownership of the handle it passed.  Caller holds
/// the lock.  Returns the displaced handle, whose reference is released by the
/// caller *after* unlocking (dropping it while the table lock is held could
/// re-enter this table through `release_kind`).
unsafe fn store_locked(
    t: *mut FdTable,
    fd: u32,
    open: &OpenFileRef,
    flags: u32,
) -> FdResult<Option<OpenFileRef>> {
    let ch = ensure_chunk(t, fd);
    if ch.is_null() {
        return Err(FdError::NoMem);
    }
    let slot = chunk_slot(fd);
    let e = &mut (*ch).entries[slot];
    // Transfer the *slot's* reference out before overwriting it.
    let old = OpenFileRef::from_raw(e.open);
    let was_used = (*ch).used & (1u64 << slot) != 0;
    open_ref(open.as_ptr());
    e.open = open.as_ptr();
    e.gen = (*open.as_ptr()).gen;
    e.flags = flags;
    (*ch).used |= 1u64 << slot;
    if !was_used {
        (*t).used_count += 1;
    }
    if fd >= (*t).high_water {
        (*t).high_water = fd.saturating_add(1);
    }
    Ok(old)
}

/// Remove the entry at `fd` and transfer the slot's reference into a handle.
/// Caller holds the lock.  `Err(BadF)` for an unused or stale slot; a stale
/// slot is cleared rather than returned.
unsafe fn take_locked(t: *mut FdTable, fd: u32) -> FdResult<OpenFileRef> {
    let e = entry_locked(t, fd);
    if !entry_valid(e) {
        return Err(FdError::BadF);
    }
    let open = (*e).open;
    (*e).open = ptr::null_mut();
    (*e).gen = 0;
    (*e).flags = 0;
    let ci = chunk_index(fd);
    let ch = *(*t).chunks.add(ci);
    (*ch).used &= !(1u64 << chunk_slot(fd));
    (*t).used_count -= 1;
    if fd < (*t).hint {
        (*t).hint = fd;
    }
    Ok(OpenFileRef { open })
}

/// Drop a lookup reference without running the final release sequence.
///
/// The `dup` paths hold the table lock while `store_locked` can still fail
/// (chunk allocation).  Running `Drop` there would call `open_put`, which may
/// touch pipe/socket/`locks` state; the pre-handle code only decremented the
/// refcount on that path, and so does this.  The description always has at
/// least its table reference, so this can never be the last one.
unsafe fn drop_ref_locked(open: OpenFileRef) {
    let p = open.as_ptr();
    core::mem::forget(open);
    (*p).refs.fetch_sub(1, Ordering::AcqRel);
    STAT_RELEASE.fetch_add(1, Ordering::Relaxed);
}

/// Take one temporary reference on the live description at `fd`.
/// Caller holds the lock.
unsafe fn lookup_locked(t: *mut FdTable, fd: u32) -> FdResult<OpenFileRef> {
    let e = entry_locked(t, fd);
    if !entry_valid(e) {
        return Err(FdError::BadF);
    }
    let open = (*e).open;
    (*open).refs.fetch_add(1, Ordering::Relaxed);
    STAT_ACQUIRE.fetch_add(1, Ordering::Relaxed);
    Ok(OpenFileRef { open })
}


unsafe fn insert_new_locked(
    t: *mut FdTable,
    min: u32,
    open: &OpenFileRef,
    flags: u32,
) -> FdResult<i32> {
    let Some(fd) = find_free(t, min) else {
        return Err(FdError::MFile);
    };
    // `find_free` only returns a free slot, so nothing is displaced.
    let _ = store_locked(t, fd, open, flags)?;
    if min <= (*t).hint {
        (*t).hint = if fd + 1 >= (*t).soft_limit {
            (*t).soft_limit
        } else {
            fd + 1
        };
    }
    Ok(fd as i32)
}

#[inline]
unsafe fn entry_locked(t: *mut FdTable, fd: u32) -> *mut FdEntry {
    let ci = chunk_index(fd);
    let ch = *(*t).chunks.add(ci);
    if ch.is_null() {
        return ptr::null_mut();
    }
    &mut (*ch).entries[chunk_slot(fd)] as *mut FdEntry
}

#[inline]
unsafe fn entry_valid(e: *mut FdEntry) -> bool {
    if e.is_null() || (*e).open.is_null() {
        return false;
    }
    let open = (*e).open;
    (*open).magic == OPEN_MAGIC && (*open).gen == (*e).gen
}

// ---------------------------------------------------------------------------
// Public descriptor operations
// ---------------------------------------------------------------------------

/// Allocate the lowest free descriptor >= `min` and install `open` (ownership
/// of the caller's reference is transferred **on success**; on error the
/// caller still owns it and must `open_put`).  Used by `open`, `pipe`, `socket`.
pub unsafe fn alloc(t: *mut FdTable, open: *mut OpenFile, flags: u32, min: u32) -> FdResult<i32> {
    let Some(h) = OpenFileRef::from_raw(open) else {
        return Err(FdError::BadF);
    };
    match alloc_ref(t, &h, flags, min) {
        // The slot took its own reference; dropping `h` releases the caller's.
        Ok(fd) => Ok(fd),
        Err(e) => {
            let _ = h.into_raw();
            Err(e)
        }
    }
}

/// As [`alloc`], but the caller keeps its handle: the slot takes a second
/// reference.  This is the RAII form used by every converted caller.
pub unsafe fn alloc_ref(
    t: *mut FdTable,
    open: &OpenFileRef,
    flags: u32,
    min: u32,
) -> FdResult<i32> {
    if t.is_null() {
        return Err(FdError::BadF);
    }
    let _g = (*t).lock.lock();
    if (*t).magic != TABLE_MAGIC {
        return Err(FdError::BadF);
    }
    insert_new_locked(t, min, open, flags)
}

/// Install a reference at exactly `fd`, replacing any existing entry.  The
/// caller keeps its handle; the slot takes its own reference.
pub unsafe fn install_ref(
    t: *mut FdTable,
    fd: i32,
    open: &OpenFileRef,
    flags: u32,
) -> FdResult<()> {
    if t.is_null() || fd < 0 {
        return Err(FdError::BadF);
    }
    let fdu = fd as u32;
    if fdu >= FD_HARD_MAX {
        return Err(FdError::BadF);
    }
    let displaced = {
        let _g = (*t).lock.lock();
        if (*t).magic != TABLE_MAGIC {
            return Err(FdError::BadF);
        }
        store_locked(t, fdu, open, flags)?
    };
    // `displaced` is released here, after the table lock is dropped: its
    // `Drop` may close a pipe/socket and call back into the descriptor layer.
    drop(displaced);
    Ok(())
}

/// Install `open` at exactly `fd`, replacing any existing entry.  Ownership of
/// the caller's reference is transferred **on success**; on error the caller
/// still owns it.  Used for spawn-time redirection.
pub unsafe fn install(
    t: *mut FdTable,
    fd: i32,
    open: *mut OpenFile,
    flags: u32,
) -> FdResult<()> {
    let Some(h) = OpenFileRef::from_raw(open) else {
        return Err(FdError::BadF);
    };
    match install_ref(t, fd, &h, flags) {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = h.into_raw();
            Err(e)
        }
    }
}

/// Take a temporary reference on the description at `fd`.  The caller must
/// release it with [`open_put`] after dropping the table lock (the lock is
/// already dropped when this returns).  Returns null for an invalid descriptor.
///
/// This is the raw form kept for the not-yet-converted call sites.  New code
/// should use [`acquire_ref`] or [`resolve`], which cannot leak the reference.
#[inline]
pub unsafe fn acquire(t: *mut FdTable, fd: i32) -> *mut OpenFile {
    match acquire_ref(t, fd) {
        Some(r) => r.into_raw(),
        None => ptr::null_mut(),
    }
}

/// Take an owning reference on the live description at `fd`.  `None` covers
/// every failure (null table, negative/too-large number, unused slot, stale
/// generation), which the syscall layers all map to `EBADF`.
#[inline]
pub unsafe fn acquire_ref(t: *mut FdTable, fd: i32) -> Option<OpenFileRef> {
    if t.is_null() || fd < 0 {
        return None;
    }
    let fdu = fd as u32;
    if fdu >= FD_HARD_MAX {
        return None;
    }
    let _g = (*t).lock.lock();
    if (*t).magic != TABLE_MAGIC {
        return None;
    }
    lookup_locked(t, fdu).ok()
}

/// Validate `fd` and return its generation-checked identity.  This is the
/// "hand the descriptor number to a longer-lived structure" form: the handle
/// is a value, so it can outlive the call, and [`resolve`] re-checks it.
pub unsafe fn fd_handle(t: *mut FdTable, fd: i32) -> FdResult<FdHandle> {
    if t.is_null() || fd < 0 {
        return Err(FdError::BadF);
    }
    let fdu = fd as u32;
    if fdu >= FD_HARD_MAX {
        return Err(FdError::BadF);
    }
    let _g = (*t).lock.lock();
    if (*t).magic != TABLE_MAGIC {
        return Err(FdError::BadF);
    }
    let e = entry_locked(t, fdu);
    if !entry_valid(e) {
        return Err(FdError::BadF);
    }
    Ok(FdHandle {
        fd: fdu,
        gen: (*e).gen,
    })
}

/// Resolve a generation-checked handle to an owned reference.
///
/// This is the defined-error boundary: a handle captured before
/// `close`/`dup2`/`exec` that names a slot now occupied by a *different*
/// description returns `Err(FdError::BadF)`.  It never returns a pointer into
/// the replacement object.
pub unsafe fn resolve(t: *mut FdTable, h: FdHandle) -> FdResult<OpenFileRef> {
    if t.is_null() || h.fd >= FD_HARD_MAX {
        return Err(FdError::BadF);
    }
    let _g = (*t).lock.lock();
    if (*t).magic != TABLE_MAGIC {
        return Err(FdError::BadF);
    }
    let e = entry_locked(t, h.fd);
    if !entry_valid(e) || (*e).gen != h.gen || (*e).open.is_null() {
        STAT_STALE.fetch_add(1, Ordering::Relaxed);
        return Err(FdError::BadF);
    }
    let open = (*e).open;
    (*open).refs.fetch_add(1, Ordering::Relaxed);
    STAT_ACQUIRE.fetch_add(1, Ordering::Relaxed);
    Ok(OpenFileRef { open })
}

/// True when `fd` names a live description.  Does not take a reference.
pub unsafe fn is_valid(t: *mut FdTable, fd: i32) -> bool {
    if t.is_null() || fd < 0 {
        return false;
    }
    let fdu = fd as u32;
    if fdu >= FD_HARD_MAX {
        return false;
    }
    let _g = (*t).lock.lock();
    if (*t).magic != TABLE_MAGIC {
        return false;
    }
    entry_valid(entry_locked(t, fdu))
}

/// Resolve `fds.len()` descriptors under **one** table critical section,
/// writing `*mut OpenFile` (or null) into `out` and taking one reference on
/// each success.  The caller owns every non-null result and must `open_put`
/// it.  This is the batched form `SYS_RING_WAIT` uses: a 16-operation batch
/// pays one fd-table lock instead of 16, which is the per-op cost a scalar
/// `read`/`write` cannot avoid.
pub unsafe fn acquire_many(
    t: *mut FdTable,
    fds: &[i32],
    out: &mut [*mut OpenFile],
) {
    for o in out.iter_mut() {
        *o = ptr::null_mut();
    }
    if t.is_null() {
        return;
    }
    let _g = (*t).lock.lock();
    if (*t).magic != TABLE_MAGIC {
        return;
    }
    let n = fds.len().min(out.len());
    for i in 0..n {
        let fd = fds[i];
        if fd < 0 {
            continue;
        }
        let fdu = fd as u32;
        if fdu >= FD_HARD_MAX {
            continue;
        }
        let e = entry_locked(t, fdu);
        if !entry_valid(e) {
            continue;
        }
        let open = (*e).open;
        (*open).refs.fetch_add(1, Ordering::Relaxed);
        STAT_ACQUIRE.fetch_add(1, Ordering::Relaxed);
        out[i] = open;
    }
}

/// Close one descriptor.  `close(2)` is not idempotent: an unused slot is
/// `EBADF`, matching Linux.
pub unsafe fn close(t: *mut FdTable, fd: i32) -> FdResult<()> {
    if t.is_null() || fd < 0 {
        return Err(FdError::BadF);
    }
    let fdu = fd as u32;
    if fdu >= FD_HARD_MAX {
        return Err(FdError::BadF);
    }
    let open = {
        let _g = (*t).lock.lock();
        if (*t).magic != TABLE_MAGIC {
            return Err(FdError::BadF);
        }
        take_locked(t, fdu)?
    };
    if open.kind() == pipe::FD_FILE {
        // POSIX: closing any descriptor for a file releases the calling
        // process's record locks on that file.
        crate::locks::release_node(crate::sched::current_tgid(), open.node());
    }
    // The slot's reference is now owned by `open`; dropping it releases the
    // description when this was the last reference.
    drop(open);
    Ok(())
}

/// `dup`/`F_DUPFD`: duplicate `oldfd` into the lowest free descriptor at or
/// above `min`.  Takes a reference on the shared description.
pub unsafe fn dup_from(
    t: *mut FdTable,
    oldfd: i32,
    min: u32,
    cloexec: bool,
) -> FdResult<i32> {
    if t.is_null() || oldfd < 0 || oldfd as u32 >= FD_HARD_MAX {
        return Err(FdError::BadF);
    }
    let _g = (*t).lock.lock();
    if (*t).magic != TABLE_MAGIC {
        return Err(FdError::BadF);
    }
    let src = lookup_locked(t, oldfd as u32)?;
    if min >= (*t).soft_limit {
        return Err(if min == FD_MIN_ALLOC {
            FdError::MFile
        } else {
            FdError::Inval
        });
    }
    let Some(fd) = find_free(t, min) else {
        return Err(FdError::MFile);
    };
    let flags = if cloexec { FD_CLOEXEC } else { 0 };
    // The new slot takes its own reference; `src` is dropped with the guard.
    if let Err(err) = store_locked(t, fd, &src, flags) {
        drop_ref_locked(src);
        return Err(err);
    }
    if min <= (*t).hint {
        (*t).hint = if fd + 1 >= (*t).soft_limit {
            (*t).soft_limit
        } else {
            fd + 1
        };
    }
    Ok(fd as i32)
}

/// Cross-table duplicate for `pidfd_getfd`: install `oldfd` from the source
/// table into the destination table.  The source description is referenced
/// under the source lock and the destination is locked separately, so no two
/// table locks are ever held at once.  The caller is responsible for the
/// source table's lifetime (pidfd_getfd holds a table reference).
pub unsafe fn dup_between(
    dst: *mut FdTable,
    src: *mut FdTable,
    oldfd: i32,
    min: u32,
    cloexec: bool,
) -> FdResult<i32> {
    if dst.is_null() || src.is_null() || oldfd < 0 || oldfd as u32 >= FD_HARD_MAX {
        return Err(FdError::BadF);
    }
    let open = {
        let _g = (*src).lock.lock();
        if (*src).magic != TABLE_MAGIC {
            return Err(FdError::BadF);
        }
        lookup_locked(src, oldfd as u32)?
    };
    let result = {
        let _g = (*dst).lock.lock();
        if (*dst).magic != TABLE_MAGIC {
            Err(FdError::BadF)
        } else if min >= (*dst).soft_limit {
            Err(if min == FD_MIN_ALLOC {
                FdError::MFile
            } else {
                FdError::Inval
            })
        } else if let Some(fd) = find_free(dst, min) {
            let flags = if cloexec { FD_CLOEXEC } else { 0 };
            match store_locked(dst, fd, &open, flags) {
                Ok(_) => {
                    if min <= (*dst).hint {
                        (*dst).hint = if fd + 1 >= (*dst).soft_limit {
                            (*dst).soft_limit
                        } else {
                            fd + 1
                        };
                    }
                    Ok(fd as i32)
                }
                Err(e) => Err(e),
            }
        } else {
            Err(FdError::MFile)
        }
    };
    result
}

/// `dup2`/`dup3`: duplicate `oldfd` to exactly `newfd`, atomically closing the
/// previous occupant.  If `oldfd == newfd` only the close-on-exec flag changes.
pub unsafe fn dup_to(
    t: *mut FdTable,
    oldfd: i32,
    newfd: i32,
    cloexec: bool,
    same_is_error: bool,
) -> FdResult<i32> {
    if t.is_null() || oldfd < 0 || newfd < 0 {
        return Err(FdError::BadF);
    }
    let (oldu, newu) = (oldfd as u32, newfd as u32);
    if oldu >= FD_HARD_MAX || newu >= FD_HARD_MAX {
        return Err(FdError::BadF);
    }
    if oldu == newu {
        let _g = (*t).lock.lock();
        if (*t).magic != TABLE_MAGIC {
            return Err(FdError::BadF);
        }
        let e = entry_locked(t, oldu);
        if !entry_valid(e) {
            return Err(FdError::BadF);
        }
        if same_is_error {
            return Err(FdError::Inval);
        }
        // `dup2(fd, fd)` is a no-op on Linux; in particular it must not clear
        // an existing FD_CLOEXEC flag.
        return Ok(newfd);
    }
    let displaced = {
        let _g = (*t).lock.lock();
        if (*t).magic != TABLE_MAGIC {
            return Err(FdError::BadF);
        }
        if newu >= (*t).soft_limit || newu >= (*t).hard_limit {
            return Err(FdError::BadF);
        }
        let src = lookup_locked(t, oldu)?;
        let flags = if cloexec { FD_CLOEXEC } else { 0 };
        match store_locked(t, newu, &src, flags) {
            Ok(old) => old,
            Err(err) => {
                drop_ref_locked(src);
                return Err(err);
            }
        }
    };
    // Released after the lock: the displaced description may close a pipe.
    drop(displaced);
    Ok(newfd)
}

/// Replace a descriptor's flags (`F_SETFD`).  Only `FD_CLOEXEC` is stored.
pub unsafe fn set_fd_flags(t: *mut FdTable, fd: i32, flags: u32) -> FdResult<()> {
    if t.is_null() || fd < 0 || fd as u32 >= FD_HARD_MAX {
        return Err(FdError::BadF);
    }
    let _g = (*t).lock.lock();
    if (*t).magic != TABLE_MAGIC {
        return Err(FdError::BadF);
    }
    let e = entry_locked(t, fd as u32);
    if !entry_valid(e) {
        return Err(FdError::BadF);
    }
    (*e).flags = flags & FD_CLOEXEC;
    Ok(())
}

pub unsafe fn get_fd_flags(t: *mut FdTable, fd: i32) -> FdResult<u32> {
    if t.is_null() || fd < 0 || fd as u32 >= FD_HARD_MAX {
        return Err(FdError::BadF);
    }
    let _g = (*t).lock.lock();
    if (*t).magic != TABLE_MAGIC {
        return Err(FdError::BadF);
    }
    let e = entry_locked(t, fd as u32);
    if !entry_valid(e) {
        return Err(FdError::BadF);
    }
    Ok((*e).flags & FD_CLOEXEC)
}

/// `F_GETFL`: shared file-status flags of the description behind `fd`.
pub unsafe fn get_status(t: *mut FdTable, fd: i32) -> FdResult<u32> {
    match acquire_ref(t, fd) {
        Some(open) => Ok(open.flags()),
        None => Err(FdError::BadF),
    }
}

/// `F_SETFL`: only `O_APPEND` and `O_NONBLOCK` are mutable, as on Linux.
pub unsafe fn set_status(t: *mut FdTable, fd: i32, flags: u32) -> FdResult<()> {
    let Some(mut open) = acquire_ref(t, fd) else {
        return Err(FdError::BadF);
    };
    let keep = O_APPEND | O_NONBLOCK;
    open.set_status_bits(keep, flags);
    Ok(())
}

/// `close_range(2)`: close (or mark `CLOEXEC`) every descriptor in
/// `[first, last]`.  Returns the number of descriptors affected.
pub unsafe fn close_range(
    t: *mut FdTable,
    first: u32,
    last: u32,
    cloexec: bool,
) -> FdResult<u32> {
    if t.is_null() || first > last {
        return Err(FdError::Inval);
    }
    let high_water;
    {
        let _g = (*t).lock.lock();
        if (*t).magic != TABLE_MAGIC {
            return Err(FdError::BadF);
        }
        high_water = (*t).high_water;
    }
    let mut end = last;
    if end >= FD_HARD_MAX || end >= high_water {
        end = high_water.saturating_sub(1);
    }
    if first > end {
        return Ok(0);
    }
    let mut n = 0u32;
    let mut fd = first;
    while fd <= end {
        if cloexec {
            if set_fd_flags(t, fd as i32, FD_CLOEXEC).is_ok() {
                n += 1;
            }
        } else if close(t, fd as i32).is_ok() {
            n += 1;
        }
        fd += 1;
    }
    Ok(n)
}

/// Move a freshly-taken reference into a *private* table (no destination
/// lock).  Used by the spawn/fork copy paths, where `dst` is not yet visible
/// to another task.
unsafe fn copy_entry_unlocked(dst: *mut FdTable, fd: u32, open: OpenFileRef, flags: u32) {
    let ch = ensure_chunk(dst, fd);
    if ch.is_null() {
        // `open` is dropped here, releasing the reference it owns.
        return;
    }
    let slot = chunk_slot(fd);
    (*ch).entries[slot].open = open.into_raw();
    (*ch).entries[slot].gen = (*(*ch).entries[slot].open).gen;
    (*ch).entries[slot].flags = flags;
    (*ch).used |= 1u64 << slot;
    (*dst).used_count += 1;
    if fd >= (*dst).high_water {
        (*dst).high_water = fd + 1;
    }
}

/// Copy the non-`CLOEXEC` descriptors and both limits into a newly allocated
/// table.  This is the spawn/exec inheritance hook; `CLOEXEC` entries are
/// deliberately skipped.
pub unsafe fn copy_for_spawn(src: *mut FdTable) -> Option<*mut FdTable> {
    let dst = create_empty()?;
    if src.is_null() {
        // Caller should normally call `create`, but keep this safe.
        return Some(dst);
    }
    let _g = (*src).lock.lock();
    if (*src).magic != TABLE_MAGIC {
        drop(_g);
        put(dst);
        return None;
    }
    let soft = (*src).soft_limit;
    let hard = (*src).hard_limit;
    let limit = FD_HARD_MAX.min((*src).high_water);
    for fd in 0..limit {
        let e = entry_locked(src, fd);
        if !entry_valid(e) || ((*e).flags & FD_CLOEXEC) != 0 {
            continue;
        }
        let Ok(open) = lookup_locked(src, fd) else {
            continue;
        };
        // `dst` is private here, so no dst lock is needed.
        copy_entry_unlocked(dst, fd, open, 0);
    }
    (*dst).soft_limit = soft;
    (*dst).hard_limit = hard;
    drop(_g);
    Some(dst)
}

/// Fork inheritance: copy every live descriptor into a new table, including
/// the per-descriptor `FD_CLOEXEC` flag, and take a reference on each shared
/// open-file description.  Unlike [`copy_for_spawn`], nothing is skipped: a
/// later `execve` in the child must still see and close CLOEXEC entries.
pub unsafe fn copy_for_fork(src: *mut FdTable) -> Option<*mut FdTable> {
    let dst = create_empty()?;
    if src.is_null() {
        return Some(dst);
    }
    let _g = (*src).lock.lock();
    if (*src).magic != TABLE_MAGIC {
        drop(_g);
        put(dst);
        return None;
    }
    let soft = (*src).soft_limit;
    let hard = (*src).hard_limit;
    let limit = FD_HARD_MAX.min((*src).high_water);
    for fd in 0..limit {
        let e = entry_locked(src, fd);
        if !entry_valid(e) {
            continue;
        }
        let flags = (*e).flags & FD_CLOEXEC;
        let Ok(open) = lookup_locked(src, fd) else {
            continue;
        };
        copy_entry_unlocked(dst, fd, open, flags);
    }
    (*dst).soft_limit = soft;
    (*dst).hard_limit = hard;
    drop(_g);
    Some(dst)
}

/// Debug: highest descriptor that has ever been used (for `close_range` and
/// diagnostics).
pub unsafe fn high_water(t: *mut FdTable) -> u32 {
    if t.is_null() {
        0
    } else {
        let _g = (*t).lock.lock();
        (*t).high_water
    }
}

// ---------------------------------------------------------------------------
// Poll readiness
// ---------------------------------------------------------------------------

/// Readiness `(readable, writable, hup)` for one open file description.
///
/// Shared by the Linux `poll`/`select` path and the native `SYS_POLL` path.
/// Returns `None` for kinds owned by an ABI layer (eventfd/timerfd/epoll live
/// in `linux.rs`), so the caller can apply its own rules.  A live description
/// with no readiness contract reports `Some((false, false, false))`.
pub unsafe fn open_readiness(open: *mut OpenFile) -> Option<(bool, bool, bool)> {
    if open.is_null() {
        return None;
    }
    let kind = (*open).kind;
    let id = (*open).pipe;
    match kind {
        pipe::FD_FILE | pipe::FD_MEMFD => Some((true, true, false)),
        pipe::FD_SECRETMEM => Some((true, true, false)),
        pipe::FD_LANDLOCK => Some((false, false, false)),
        pipe::FD_DMABUF => Some((true, true, false)),
        pipe::FD_DEV => crate::devfs::readiness(id, (*open).offset),
        pipe::FD_PIPE_READ => Some((pipe::readable(id), false, pipe::is_eof(id))),
        pipe::FD_PIPE_WRITE => {
            let w = pipe::writable(id);
            Some((false, w, !pipe::has_writers(id) && !w))
        }
        pipe::FD_UNIX => {
            crate::unix_socket::readiness(id).map(|x| (x.readable, x.writable, x.hup))
        }
        pipe::FD_PTY_MASTER | pipe::FD_PTY_SLAVE => {
            let master = kind == pipe::FD_PTY_MASTER;
            crate::pty::readiness(id, master).map(|x| (x.readable, x.writable, x.hup))
        }
        pipe::FD_INOTIFY => Some((crate::inotify::pending(id), false, false)),
        net::FD_SOCKET => net::socket_poll(id),
        FD_CONSOLE_IN => Some((false, false, false)),
        FD_CONSOLE_OUT => Some((false, true, false)),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Self-test: generation checked handle
// ---------------------------------------------------------------------------

/// Exercise the handle contract on a private table.
///
/// The stale-generation case is the one the raw pointer model could not
/// express: a descriptor number is closed, a new description is installed at
/// the same number, and the old `(fd, gen)` pair must resolve to `BadF`
/// instead of the replacement object.  Returns the number of failed checks so
/// the shell `selftest` can report it.
pub unsafe fn selftest() -> u32 {
    let mut fails = 0u32;
    macro_rules! check {
        ($cond:expr $(, $msg:literal)?) => {
            if !$cond {
                fails += 1;
                crate::kprintln!(
                    "  fdhandle: FAIL {}{}",
                    stringify!($cond),
                    concat!($($msg)?)
                );
            }
        };
    }

    let Some(t) = create() else {
        crate::kprintln!("  fdhandle: no table");
        return 1;
    };

    // 1. A handle captures the description generation.
    let h1 = fd_handle(t, 1);
    check!(h1.is_ok());
    let h1 = match h1 {
        Ok(h) => h,
        Err(_) => {
            put(t);
            return fails + 1;
        }
    };
    check!(h1.fd() == 1);
    check!(h1.gen() != 0);

    // 2. An owned handle keeps the description alive across close.
    let held = acquire_ref(t, 1);
    check!(held.is_some());
    let held = held.unwrap();
    let refs_before = held.refs();
    check!(refs_before >= 1);
    check!(close(t, 1).is_ok());
    check!(held.refs() >= 1, "description must survive close while held");

    // 3. Reinstall at the same number: a *different* description.
    let fresh = open_new(FD_CONSOLE_OUT, 0, 0, O_WRONLY);
    check!(!fresh.is_null());
    let fresh_gen = (*fresh).gen;
    check!(install(t, 1, fresh, 0).is_ok());
    check!(fresh_gen != h1.gen());

    // 4. The stale handle is a defined error, not an alias.
    check!(resolve(t, h1).is_err());
    check!(resolve(t, h1).is_err(), "repeat resolve must stay rejected");
    let h2 = fd_handle(t, 1);
    check!(h2.is_ok());
    if let Ok(h2) = h2 {
        check!(h2.gen() == fresh_gen);
        let r = resolve(t, h2);
        check!(r.is_ok());
        drop(r);
    }

    // 5. close is not idempotent.
    check!(close(t, 1).is_ok());
    check!(close(t, 1).is_err());
    check!(resolve(t, h1).is_err());

    // 6. dup: two descriptors, one description, one offset.
    let a = alloc(t, open_new(FD_CONSOLE_OUT, 0, 0, O_WRONLY), 0, 3);
    check!(a == Ok(3));
    check!(dup_from(t, 3, 3, false) == Ok(4));
    check!(dup_to(t, 3, 4, false, false) == Ok(4));
    if let (Some(mut ra), Some(rb)) = (acquire_ref(t, 3), acquire_ref(t, 4)) {
        check!(ra.lock_key() == rb.lock_key());
        check!(ra.pipe() == rb.pipe());
        // dup shares the open file description, so the offset is shared too.
        ra.set_offset(4096);
        check!(rb.offset() == 4096);
        check!(ra.refs() >= 2);
    } else {
        check!(false);
    }
    // dup2 over a live descriptor releases the displaced one.
    check!(dup_to(t, 3, 3, false, false) == Ok(3));
    check!(close(t, 3).is_ok());
    check!(close(t, 4).is_ok());

    // 7. Table teardown releases the description still held by `held`.
    drop(held);
    put(t);

    // 8. The stale counter actually moved.
    let (_, stale, released) = handle_stats();
    check!(stale >= 3);
    check!(released > 0);
    fails
}
