//! VFS mount table and filesystem-instance dispatch.
//!
//! A [`Mount`] owns exactly one filesystem instance: a FerrumFS or FAT32
//! driver over a [`VolumeDevice`], or the in-memory root.  Mount points are
//! absolute, normalized paths and path resolution picks the longest matching
//! prefix.  The table is deliberately fixed-size (no allocation during mount),
//! and every entry records source device, read/write state, reference count
//! and the directory node that hosts it so `umount` can restore that node.

use crate::block::{self, VolumeDevice};
use crate::exfat::{self, Exfat};
use crate::ext4::{self, Ext4};
use crate::fat32::{self, Fat32, FileId};
use crate::ffs2::Fs2;
use crate::ntfs::{self, Ntfs};
use crate::sync::IrqSpinLock;
use core::sync::atomic::{AtomicU32, Ordering};
use ffs2_core::snapshot::SnapshotRecord;

pub const MAX_MOUNTS: usize = 64;
pub const MOUNT_PATH_MAX: usize = 96;
pub const MOUNT_SOURCE_MAX: usize = 24;
pub const NAME_BUF: usize = 255;
/// Sentinel for "this mount slot has no cached VFS root node yet".  Matches
/// [`crate::vfs::NO_NODE`]; kept local so `mount` does not depend on the VFS
/// module's constant at const-eval time.
const NO_ROOT_NODE: u32 = u32::MAX;

/// Mount ids flow through `u8` in the VFS, the page-cache key and the syscall
/// ABI, so the table cannot outgrow that width.  64 leaves `u8::MAX` free and
/// keeps `Mount` small; a future widening must change every one of those
/// carriers at once.
const _: () = assert!(MAX_MOUNTS < u8::MAX as usize);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FsKind {
    Mem,
    Fat32,
    FerrumFs2,
    Devtmpfs,
    /// ext2/ext3/ext4 (inode 2 is the root; see `ext4.rs`).  A writable mount
    /// is accepted only for an unjournaled volume whose checksum scheme the
    /// driver can maintain.
    Ext4,
    /// exFAT (cluster heap + allocation bitmap + up-case table; see
    /// `exfat.rs`).  Writable mounts maintain the bitmap, FAT, entry-set
    /// checksums and the volume dirty flag; TexFAT and dirty volumes are
    /// refused for write.
    Exfat,
    /// NTFS (record 5 is the root; see `ntfs.rs`).  Read-only M1: every
    /// writable mount request is refused with `EROFS`, and a dirty volume is
    /// mounted read-only with a named diagnostic (no `$LogFile` replay).
    Ntfs,
}

impl FsKind {
    pub fn name(self) -> &'static str {
        match self {
            FsKind::Mem => "memfs",
            FsKind::Fat32 => "fat32",
            FsKind::FerrumFs2 => "ferrumfs2",
            FsKind::Devtmpfs => "devtmpfs",
            FsKind::Ext4 => "ext4",
            FsKind::Exfat => "exfat",
            FsKind::Ntfs => "ntfs",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Io,
    Corrupt,
    NotFound,
    Exists,
    NotDirectory,
    IsDirectory,
    NoSpace,
    ReadOnly,
    InvalidName,
    NameTooLong,
    NotEmpty,
    Busy,
    NoDevice,
    Unsupported,
    TooLarge,
    Invalid,
    NotMounted,
    CrossDevice,
    /// DAC denial (EACCES).
    Access,
    /// Privileged operation denied (EPERM).
    Perm,
    /// Too many symbolic links in path resolution (ELOOP).
    Loop,
    /// Quota hard limit exceeded (EDQUOT).
    Quota,
}

/// Linux-style negative errno values shared with the native syscall ABI.
pub fn errno(e: Error) -> i64 {
    match e {
        Error::Io => -5,
        Error::Corrupt => -5,
        Error::NotFound => -2,
        Error::Exists => -17,
        Error::NotDirectory => -20,
        Error::IsDirectory => -21,
        Error::NoSpace => -28,
        Error::ReadOnly => -30,
        Error::InvalidName => -22,
        Error::NameTooLong => -36,
        Error::NotEmpty => -39,
        Error::Busy => -16,
        Error::NoDevice => -19,
        Error::Unsupported => -95,
        Error::TooLarge => -27,
        Error::Invalid => -22,
        Error::NotMounted => -22,
        Error::CrossDevice => -18,
        Error::Access => -13,
        Error::Perm => -1,
        Error::Loop => -40,
        Error::Quota => -122,
    }
}

impl From<fat32::FatError> for Error {
    fn from(e: fat32::FatError) -> Self {
        match e {
            fat32::FatError::Io => Error::Io,
            fat32::FatError::BadBpb | fat32::FatError::Corrupt => Error::Corrupt,
            fat32::FatError::Unsupported => Error::Unsupported,
            fat32::FatError::NotFound => Error::NotFound,
            fat32::FatError::Exists => Error::Exists,
            fat32::FatError::NotDirectory => Error::NotDirectory,
            fat32::FatError::IsDirectory => Error::IsDirectory,
            fat32::FatError::NoSpace => Error::NoSpace,
            fat32::FatError::ReadOnly => Error::ReadOnly,
            fat32::FatError::InvalidName => Error::InvalidName,
            fat32::FatError::NameTooLong => Error::NameTooLong,
            fat32::FatError::NotEmpty => Error::NotEmpty,
            fat32::FatError::TooLarge => Error::TooLarge,
        }
    }
}

impl From<ext4::Error> for Error {
    fn from(e: ext4::Error) -> Self {
        match e {
            ext4::Error::Io => Error::Io,
            ext4::Error::Corrupt => Error::Corrupt,
            ext4::Error::Unsupported => Error::Unsupported,
            ext4::Error::NotFound => Error::NotFound,
            ext4::Error::NotDirectory => Error::NotDirectory,
            ext4::Error::IsDirectory => Error::IsDirectory,
            ext4::Error::ReadOnly => Error::ReadOnly,
            ext4::Error::InvalidName => Error::InvalidName,
            ext4::Error::TooLarge => Error::TooLarge,
            ext4::Error::NoSpace => Error::NoSpace,
            ext4::Error::Exists => Error::Exists,
            ext4::Error::NotEmpty => Error::NotEmpty,
            ext4::Error::Busy => Error::Busy,
            ext4::Error::Invalid => Error::Invalid,
        }
    }
}

impl From<ext4::MountError> for Error {
    fn from(e: ext4::MountError) -> Self {
        match e {
            ext4::MountError::Io => Error::Io,
            // A volume this driver can only read (a journal, or a checksum
            // scheme it cannot maintain) answers a writable request with
            // EROFS, not a generic unsupported-feature error.
            ext4::MountError::Refused(ext4::Refusal::WriteRefused(_)) => Error::ReadOnly,
            ext4::MountError::Refused(_) => Error::Unsupported,
        }
    }
}

impl From<exfat::Error> for Error {
    fn from(e: exfat::Error) -> Self {
        match e {
            exfat::Error::Io => Error::Io,
            exfat::Error::BadBpb | exfat::Error::Corrupt => Error::Corrupt,
            exfat::Error::Unsupported => Error::Unsupported,
            exfat::Error::NotFound => Error::NotFound,
            exfat::Error::Exists => Error::Exists,
            exfat::Error::NotDirectory => Error::NotDirectory,
            exfat::Error::IsDirectory => Error::IsDirectory,
            exfat::Error::NoSpace => Error::NoSpace,
            exfat::Error::ReadOnly | exfat::Error::Dirty => Error::ReadOnly,
            exfat::Error::InvalidName => Error::InvalidName,
            exfat::Error::NameTooLong => Error::NameTooLong,
            exfat::Error::NotEmpty => Error::NotEmpty,
            exfat::Error::TooLarge => Error::TooLarge,
        }
    }
}

impl From<ntfs::Error> for Error {
    fn from(e: ntfs::Error) -> Self {
        match e {
            ntfs::Error::Io => Error::Io,
            ntfs::Error::Corrupt => Error::Corrupt,
            ntfs::Error::Unsupported => Error::Unsupported,
            ntfs::Error::NotFound => Error::NotFound,
            ntfs::Error::NotDirectory => Error::NotDirectory,
            ntfs::Error::IsDirectory => Error::IsDirectory,
            ntfs::Error::ReadOnly => Error::ReadOnly,
            ntfs::Error::InvalidName => Error::InvalidName,
            ntfs::Error::NameTooLong => Error::NameTooLong,
            ntfs::Error::TooLarge => Error::TooLarge,
            ntfs::Error::Exists => Error::Exists,
            ntfs::Error::NotEmpty => Error::NotEmpty,
            ntfs::Error::Busy => Error::Busy,
            ntfs::Error::Invalid => Error::Invalid,
        }
    }
}

/// Linux `new_encode_dev` (the 32-bit dev_t encoding used by `st_dev` and
/// `ustat`): 12-bit major in bits 8..20 and a 20-bit minor split around it.
pub const fn dev_encode(major: u32, minor: u32) -> u32 {
    (minor & 0xff) | (major << 8) | ((minor & !0xff) << 12)
}

/// Inverse of [`dev_encode`].
pub const fn dev_decode(dev: u32) -> (u32, u32) {
    let major = (dev >> 8) & 0xfff;
    let minor = (dev & 0xff) | ((dev >> 12) & 0xfff00);
    (major, minor)

}

impl From<ntfs::MountError> for Error {
    fn from(e: ntfs::MountError) -> Self {
        match e {
            ntfs::MountError::Io => Error::Io,
            // A writable request on the read-only NTFS driver is EROFS; every
            // other refusal (4Kn, unsupported record geometry, $MFT split) is
            // an unsupported volume for this driver.
            ntfs::MountError::Refused(ntfs::Refusal::WriteRefused(_)) => Error::ReadOnly,
            ntfs::MountError::Refused(_) => Error::Unsupported,
        }
    }
}

#[derive(Clone, Copy)]
pub struct StatInfo {
    pub id: u64,
    pub is_dir: bool,
    pub size: u64,
    /// Linux `st_dev` in `new_encode_dev` form.  The root memfs and devtmpfs
    /// are `0:0`; a block-backed mount reports major 240 and the block layer's
    /// stable device index, the same numbering `/proc/partitions` and sysfs
    /// publish.
    pub dev: u32,
    /// Seconds since the Unix epoch.  A filesystem that stores fewer than
    /// three timestamps repeats the one it has (see the per-driver mapping in
    /// `stat` below); devtmpfs reports zero.
    pub atime: u64,
    pub mtime: u64,
    pub ctime: u64,
    /// Birth/creation time in seconds, or 0 when the filesystem does not
    /// record one.  FFS2 stores `btime_ns` per inode, so `statx` can advertise
    /// `STATX_BTIME` instead of leaving `stx_btime` a permanent zero.  FAT32,
    /// memfs, ext4 (kernel read path), exFAT and NTFS report 0 here.
    pub btime: u64,
    pub mode: u16,
    pub uid: u32,
    pub gid: u32,
    /// Allocated size in 512-byte sectors (Linux `st_blocks`).  An FFS2 inode
    /// stores 4 KiB blocks and is converted at this boundary; 0 means the
    /// driver has no block map and callers fall back to `size/512`.
    pub blocks: u32,
    /// Hard-link count (`st_nlink`); 0 from a driver means "one".
    pub nlink: u32,
}

/// One POSIX `utimensat` timestamp argument.  Resolution to a concrete second
/// happens in the driver so `UTIME_NOW` sees the clock at update time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimeSpec {
    Now,
    Omit,
    Set(u64),
}

impl TimeSpec {
    #[inline]
    pub fn resolve(self, now: u64) -> Option<u64> {
        match self {
            TimeSpec::Now => Some(now),
            TimeSpec::Omit => None,
            TimeSpec::Set(secs) => Some(secs),
        }
    }

    /// True when the caller supplied an explicit timestamp.  Linux requires
    /// ownership (or CAP_FOWNER) for that, while `UTIME_NOW`/`UTIME_OMIT` also
    /// accept write permission.
    #[inline]
    pub fn is_explicit(self) -> bool {
        matches!(self, TimeSpec::Set(_))
    }
}

impl StatInfo {
    #[inline]
    pub fn is_symlink(&self) -> bool {
        self.mode & 0o170000 == 0o120000
    }
}

#[derive(Clone, Copy)]
pub struct EntryInfo {
    pub id: u64,
    pub name: [u8; NAME_BUF],
    pub name_len: u16,
    pub is_dir: bool,
    pub size: u64,
    pub mtime: u64,
    pub mode: u16,
    pub uid: u32,
    pub gid: u32,
}

impl EntryInfo {
    pub fn name_bytes(&self) -> &[u8] {
        &self.name[..self.name_len as usize]
    }
}

/// Type-only mode for directory listings.  File types are shared by the
/// FFS2 and FAT32 directory codecs (1 = regular, 2 = directory,
/// 3 = symlink); permissions are refreshed by `lookup`/`stat`.
fn entry_type_mode(file_type: u8) -> u16 {
    match file_type {
        2 => 0o040755,
        3 => 0o120777,
        _ => 0o100644,
    }
}

/// POSIX `statfs` view of one mounted filesystem (Linux ABI fills the
/// x86_64 `struct statfs` from this).
#[derive(Clone, Copy)]
pub struct StatFs {
    pub kind: FsKind,
    pub block_size: u32,
    pub blocks: u64,
    pub free_blocks: u64,
    pub avail_blocks: u64,
    pub files: u64,
    pub free_files: u64,
    pub namelen: u32,
    pub read_only: bool,
}

impl FsKind {
    /// Stable `f_type` values exposed through Linux statfs/fstatfs.
    pub fn magic(self) -> u64 {
        match self {
            FsKind::Mem => 0x0102_1994,     // TMPFS_MAGIC
            FsKind::Fat32 => 0x0000_4d44,    // MSDOS_SUPER_MAGIC
            FsKind::FerrumFs2 => 0x4646_5332, // "FFS2"
            FsKind::Devtmpfs => 0x6465_7674,  // "devt"
            FsKind::Ext4 => 0x0000_EF53,      // EXT2_SUPER_MAGIC
            FsKind::Exfat => 0x2011_BAB0,     // EXFAT_SUPER_MAGIC
            FsKind::Ntfs => 0x5346_544E,      // NTFS_SB_MAGIC
        }
    }
}

#[derive(Clone, Copy)]
pub struct Summary {
    pub point: [u8; MOUNT_PATH_MAX],
    pub point_len: u8,
    pub source: [u8; MOUNT_SOURCE_MAX],
    pub source_len: u8,
    pub snapshot: [u8; 64],
    pub snapshot_len: u8,
    pub kind: FsKind,
    pub rw: bool,
    /// True for a read-only NTFS mount whose `$Volume` dirty flag is set.
    /// The mount is safe to read but is never presented as clean; the shell
    /// prints `dirty` in the mount line.
    pub dirty: bool,
    pub refs: u32,
    /// Encoded `st_dev` for this mount (see [`dev_encode`]).
    pub dev: u32,
    pub free_bytes: u64,
    pub total_bytes: u64,
}

impl Summary {
    pub fn point_str(&self) -> &str {
        core::str::from_utf8(&self.point[..self.point_len as usize]).unwrap_or("?")
    }

    pub fn source_str(&self) -> &str {
        core::str::from_utf8(&self.source[..self.source_len as usize]).unwrap_or("?")
    }

    pub fn snapshot_str(&self) -> Option<&str> {
        if self.snapshot_len == 0 {
            None
        } else {
            core::str::from_utf8(&self.snapshot[..self.snapshot_len as usize]).ok()
        }
    }
}

enum FsImpl {
    None,
    Fat(Fat32),
    Ffs2(Fs2),
    Ext(Ext4),
    Exfat(Exfat),
    Nt(Ntfs),
}

struct Mount {
    used: bool,
    kind: FsKind,
    point: [u8; MOUNT_PATH_MAX],
    point_len: u8,
    source: [u8; MOUNT_SOURCE_MAX],
    source_len: u8,
    snapshot: [u8; 64],
    snapshot_len: u8,
    rw: bool,
    /// Whether the underlying filesystem was opened writable.  A
    /// `mount_setattr` read-only policy flips `rw` without destroying this
    /// fact, so clearing the policy is allowed only when the driver really has
    /// write state.
    fs_writable: bool,
    /// Mount-policy bits applied by the VFS before DAC: `nosuid` suppresses
    /// the setuid/setgid exec transition and file capabilities; `noexec`
    /// refuses a final `execve`.
    nosuid: bool,
    noexec: bool,
    dev: u8,
    start_lba: u64,
    sectors: u64,
    refs: u32,
    host_mount: u8,
    host_file: u64,
    root_node: u32,
    root_id: u64,
    /// Monotonic identity for this mount-table slot use.  The file page cache
    /// keys pages by `(mount_id, generation, file_id, page)`, so an unmounted
    /// and re-used slot can never serve another filesystem's stale pages.
    generation: u32,
    fs: FsImpl,
}

impl Mount {
    /// Reset an existing slot in place.  `Mount` is ~4.5 KiB (the inline
    /// `FsImpl` dominates), and `let mut m = Mount::empty(); ... mnt_at![i] = m`
    /// made the mount path build and copy two more 4.5 KiB temporaries on the
    /// 64 KiB kernel stack.  Assigning the fields through a repository slot
    /// keeps the copy count at zero; the one unavoidable temporary is the
    /// chosen `FsImpl` variant below.
    fn reset(&mut self) {
        self.used = false;
        self.kind = FsKind::Mem;
        self.point = [0; MOUNT_PATH_MAX];
        self.point_len = 0;
        self.source = [0; MOUNT_SOURCE_MAX];
        self.source_len = 0;
        self.snapshot = [0; 64];
        self.snapshot_len = 0;
        self.rw = false;
        self.fs_writable = false;
        self.nosuid = false;
        self.noexec = false;
        self.dev = 0;
        self.start_lba = 0;
        self.sectors = 0;
        self.refs = 0;
        self.host_mount = 0;
        self.host_file = 0;
        self.root_node = NO_ROOT_NODE;
        self.root_id = 0;
        self.generation = 0;
        self.fs = FsImpl::None;
    }

    const fn empty() -> Self {
        Mount {
            used: false,
            kind: FsKind::Mem,
            point: [0; MOUNT_PATH_MAX],
            point_len: 0,
            source: [0; MOUNT_SOURCE_MAX],
            source_len: 0,
            snapshot: [0; 64],
            snapshot_len: 0,
            rw: false,
            fs_writable: false,
            nosuid: false,
            noexec: false,
            dev: 0,
            start_lba: 0,
            sectors: 0,
            refs: 0,
            host_mount: 0,
            host_file: 0,
            root_node: NO_ROOT_NODE,
            root_id: 0,
            generation: 0,
            fs: FsImpl::None,
        }
    }
}

static MOUNT_LOCK: IrqSpinLock = IrqSpinLock::new();
/// Never returns 0, which marks an unused `Mount` slot.
static NEXT_GENERATION: AtomicU32 = AtomicU32::new(1);
/// Native task that owns the active grouped-commit transaction (0 = none).
/// The package installer is the only user; keeping the owner explicit lets
/// the scheduler end the transaction if that task exits or is killed before
/// its guard runs.
static BATCH_OWNER: AtomicU32 = AtomicU32::new(0);
/// Heap-backed mount table (8 entries x ~264 bytes).  Keeping it out of
/// `.bss` preserves space below the kernel's 4 MiB ceiling.
static mut MOUNTS_PTR: *mut Mount = core::ptr::null_mut();
static mut INITIALIZED: bool = false;

macro_rules! mnt_at {
    ($i:expr) => {
        (*MOUNTS_PTR.add($i))
    };
}

#[inline]
unsafe fn mnt_get(i: usize) -> Option<&'static mut Mount> {
    if i >= MAX_MOUNTS || MOUNTS_PTR.is_null() {
        None
    } else {
        Some(&mut *MOUNTS_PTR.add(i))
    }
}

/// Set up the in-memory root entry.  Must run before any path lookup.
pub fn init() {
    let _g = MOUNT_LOCK.lock();
    unsafe {
        if MOUNTS_PTR.is_null() {
            let bytes = MAX_MOUNTS * core::mem::size_of::<Mount>();
            let p = crate::heap::kmalloc(bytes) as *mut Mount;
            if p.is_null() {
                return;
            }
            for i in 0..MAX_MOUNTS {
                p.add(i).write(Mount::empty());
            }
            MOUNTS_PTR = p;
        } else {
            for i in 0..MAX_MOUNTS {
                *MOUNTS_PTR.add(i) = Mount::empty();
            }
        }
        mnt_at![0].used = true;
        mnt_at![0].kind = FsKind::Mem;
        mnt_at![0].point[0] = b'/';
        mnt_at![0].point_len = 1;
        mnt_at![0].source[0] = b'-';
        mnt_at![0].source_len = 1;
        mnt_at![0].rw = true;
        mnt_at![0].fs_writable = true;
        mnt_at![0].root_node = 0;
        mnt_at![0].root_id = 0;
        // A nonzero generation makes mount 0 addressable by the mount-handle
        // API and by the VFS's stale-mount checks; 0 is reserved for "no
        // generation" in `generation()`.
        mnt_at![0].generation = next_generation();
        INITIALIZED = true;
    }
}

pub fn initialized() -> bool {
    unsafe { INITIALIZED }
}

pub fn kind_name(kind: FsKind) -> &'static str {
    kind.name()
}

pub fn probe_kind(volume: usize) -> Option<FsKind> {
    detect(volume).ok().map(|d| d.kind)
}

/// What auto-detection found on a volume.
#[derive(Clone, Copy)]
struct Detection {
    kind: FsKind,
    /// The FAT driver's width, when `kind` is the FAT family.  The mount table
    /// has one FAT kind for all three widths; `create_flagged` needs the width
    /// because FAT12/16 are read-only and FAT32 is writable.
    fat_kind: Option<fat32::FatKind>,
}

/// Identify the filesystem on a volume from its bytes.  A volume is only
/// claimed when the owning driver would actually mount it, so detection cannot
/// report a filesystem that then fails at mount.
///
/// The error is the reason a FAT-shaped volume was declined (the driver's own
/// `BadBpb`/`Corrupt`/`Unsupported`), or `Unsupported` when no probe
/// recognised the volume at all.  This is what makes a bare `mount` name the
/// same failure the explicit `mount fat32` form gives.
fn detect(volume: usize) -> Result<Detection, Error> {
    let v = block::volume(volume).ok_or(Error::NoDevice)?;
    let dev = block::device(v.dev as usize).ok_or(Error::NoDevice)?;
    let ss = dev.sector_size as usize;
    if !block::valid_sector_size(ss) {
        return Err(Error::Unsupported);
    }
    let mut b = [0u8; block::MAX_SECTOR_SIZE];
    if block::read_sectors(volume, 0, 1, &mut b[..ss]).is_err() {
        return Err(Error::Io);
    }
    // FerrumFS2 starts every volume with a 4 KiB superblock slot; the magic is
    // at byte 0, so the first logical sector is enough to probe it.
    if &b[0..8] == b"FFS2\r\n\0\0" {
        return Ok(Detection { kind: FsKind::FerrumFs2, fat_kind: None });
    }
    // exFAT advertises `EXFAT   ` at offset 3.  Its probe reads and checks the
    // full 11-sector boot region (including the checksum) and the backup
    // region, so auto-detection never claims a volume `Exfat::mount` refuses.
    // A rejected exFAT boot region is remembered so the bare `mount` form can
    // report the driver's own reason instead of a generic "unsupported".
    let mut exfat_refusal = None;
    if &b[3..11] == b"EXFAT   " {
        match exfat::probe_volume(volume, ss, v.sectors) {
            exfat::Probe::Mountable => {
                return Ok(Detection { kind: FsKind::Exfat, fat_kind: None })
            }
            exfat::Probe::Rejected(e) => exfat_refusal = Some(Error::from(e)),
            exfat::Probe::NotExfat => {}
        }
    }
    // NTFS is identified by its OEM name and the boot signature.  The NTFS
    // driver re-validates the whole boot sector (bytes/sector, cluster size,
    // $MFT/$MFTMirr, record geometry) when it mounts; this probe only picks
    // the format so a malformed NTFS-shaped volume gets the driver's named
    // refusal instead of being handed to the FAT parser.  The check runs
    // before FAT because both formats use a BPB-shaped first sector.
    if ss >= 512
        && &b[3..11] == b"NTFS    "
        && b[510] == 0x55
        && b[511] == 0xAA
    {
        return Ok(Detection { kind: FsKind::Ntfs, fat_kind: None });
    }
    // The FAT driver's own BPB parser decides the width (FAT12/FAT16/FAT32
    // from the computed cluster count, not the BS_FilSysType label) and
    // rejects a geometry it would not mount.  `FsKind::Fat32` is the FAT
    // family's kind in the mount table; the driver resolves the real width
    // from the same BPB again when it mounts.
    //
    // A refused FAT-shaped BPB does not stop the search: detection order is
    // preserved, so a volume whose first sector carries `55 AA` but which is
    // really ext4 still gets its ext4 magic probed.  The refusal is only
    // reported when nothing else claims the volume, which is what makes a
    // contradictory FAT geometry say `BadBpb` instead of "unsupported".
    let mut fat_refusal = None;
    match fat32::Fat32::probe(&b[..ss], ss, v.sectors) {
        fat32::Probe::Mountable(width) => {
            return Ok(Detection { kind: FsKind::Fat32, fat_kind: Some(width) })
        }
        fat32::Probe::Rejected(e) => fat_refusal = Some(Error::from(e)),
        fat32::Probe::NotFat => {}
    }
    // ext2/3/4 magic lives at byte 1024 + 0x38.  The read-only driver validates
    // the rest of the superblock (geometry, feature bits) when it mounts; this
    // probe only identifies the format so auto-detect can select it.
    let mut sb = [0u8; 4];
    if block::read_bytes(volume, 1024 + 0x38, &mut sb).is_ok() {
        if u16::from_le_bytes([sb[0], sb[1]]) == ext4::SUPER_MAGIC {
            return Ok(Detection { kind: FsKind::Ext4, fat_kind: None });
        }
    }
    Err(exfat_refusal
        .or(fat_refusal)
        .unwrap_or(Error::Unsupported))
}

fn fat_id(id: FileId) -> u64 {
    ((id.dir as u64) << 32) | id.index as u64
}

fn from_fat_id(id: u64) -> FileId {
    FileId {
        dir: (id >> 32) as u32,
        index: id as u32,
    }
}

/// The mount ABI carries 64-bit ids; ext inode numbers are 32-bit and only
/// unique within one mount, which is exactly how the VFS cache keys them.
fn ext4_id(id: u64) -> Result<ext4::FileId, Error> {
    if id > u32::MAX as u64 {
        return Err(Error::NotFound);
    }
    Ok(ext4::FileId(id as u32))
}

fn fill_entry_fat(e: &fat32::FatEntry) -> EntryInfo {
    let mut info = EntryInfo {
        id: fat_id(e.id),
        name: [0; NAME_BUF],
        name_len: e.name_len as u16,
        is_dir: e.is_dir(),
        size: e.size as u64,
        mtime: fat_datetime_secs(e.wdate, e.wtime),
        mode: if e.is_dir() { 0o040755 } else { 0o100644 },
        uid: 0,
        gid: 0,
    };
    let n = e.name_len.min(NAME_BUF);
    info.name[..n].copy_from_slice(&e.name[..n]);
    info
}

fn fill_entry_ext(e: &ext4::Entry) -> EntryInfo {
    let n = (e.name_len as usize).min(NAME_BUF);
    let mut info = EntryInfo {
        id: e.id.0 as u64,
        name: [0; NAME_BUF],
        name_len: n as u16,
        is_dir: e.is_dir(),
        size: e.size,
        mtime: e.mtime as u64,
        mode: e.mode,
        uid: e.uid,
        gid: e.gid,
    };
    info.name[..n].copy_from_slice(&e.name[..n]);
    info
}

/// exFAT ids pack `(parent first cluster, parent NoFatChain, primary entry
/// offset)`.  The offset is 31 bits so the NoFatChain bit fits without
/// overflowing the 64-bit mount id.
fn exfat_id(id: exfat::FileId) -> u64 {
    ((id.dir as u64) << 32)
        | ((id.dir_nofat as u64) << 31)
        | (id.off as u64 & 0x7FFF_FFFF)
}

fn from_exfat_id(id: u64) -> exfat::FileId {
    exfat::FileId {
        dir: (id >> 32) as u32,
        dir_nofat: (id >> 31) & 1 != 0,
        off: (id as u32) & 0x7FFF_FFFF,
    }
}

/// Convert an exFAT UTF-16 name to the VFS's byte string.  A name that does
/// not fit `NAME_BUF` is reported as `NameTooLong` rather than truncated; the
/// listing callback in `list` skips such entries and `lookup` refuses them.
fn exfat_name_bytes(e: &exfat::Entry, out: &mut [u8; NAME_BUF]) -> Result<usize, Error> {
    let n = exfat::utf16_name_to_utf8(&e.name[..e.name_len as usize], out)
        .map_err(Error::from)?;
    Ok(n)
}

fn fill_entry_exfat(e: &exfat::Entry) -> Result<EntryInfo, Error> {
    let mut name = [0u8; NAME_BUF];
    let n = exfat_name_bytes(e, &mut name)?;
    Ok(EntryInfo {
        id: exfat_id(e.id),
        name,
        name_len: n as u16,
        is_dir: e.is_dir(),
        size: e.data_length,
        mtime: exfat::entry_mtime(e),
        mode: if e.is_dir() { 0o040755 } else { 0o100644 },
        uid: 0,
        gid: 0,
    })

}

fn fill_entry_ntfs(e: &ntfs::Entry) -> EntryInfo {
    let n = (e.name_len as usize).min(NAME_BUF);
    let mut info = EntryInfo {
        id: e.id,
        name: [0; NAME_BUF],
        name_len: n as u16,
        is_dir: e.is_dir,
        size: e.size,
        mtime: e.mtime,
        mode: e.mode,
        uid: e.uid,
        gid: e.gid,
    };
    info.name[..n].copy_from_slice(&e.name[..n]);
    info
}

fn now_datetime() -> Option<(u16, u8, u8, u8, u8, u8)> {
    let t = crate::rtc::now()?;
    Some((t.year, t.month, t.day, t.hour, t.minute, t.second))
}

/// FFS2 timestamps are nanoseconds since the Unix epoch; the legacy VFS stat
/// structure stores seconds.
fn fs2_mtime_secs(ns: i64) -> u64 {
    if ns <= 0 {
        0
    } else {
        (ns as u64) / 1_000_000_000
    }
}

/// Convert a POSIX second count to FFS2 nanoseconds without wrapping into a
/// negative timestamp.  The 2262 representable range is far beyond any RTC.
fn secs_to_ns(secs: u64) -> i64 {
    const MAX_SECS: u64 = (i64::MAX as u64) / 1_000_000_000;
    secs.min(MAX_SECS) as i64 * 1_000_000_000
}

/// FAT32 stores a 16-bit DOS date/time pair.  It has no timezone or UTC flag,
/// so FerrumOS interprets it as UTC (QEMU's default RTC is UTC); this is the
/// same convention the FAT writer uses when it stamps new entries.
fn fat_datetime_secs(wdate: u16, wtime: u16) -> u64 {
    if wdate == 0 {
        return 0;
    }
    let year = 1980 + ((wdate >> 9) & 0x7f);
    let month = ((wdate >> 5) & 0x0f).max(1).min(12) as u8;
    let day = (wdate & 0x1f).max(1).min(31) as u8;
    let hour = ((wtime >> 11) & 0x1f).min(23) as u8;
    let minute = ((wtime >> 5) & 0x3f).min(59) as u8;
    // DOS write time has two-second resolution.
    let second = ((wtime & 0x1f).min(29) * 2) as u8;
    let dt = crate::rtc::DateTime {
        year,
        month,
        day,
        hour,
        minute,
        second,
        weekday: 0,
    };
    dt.unix().unwrap_or(0)
}

/// Convert Unix seconds to a FAT32 DOS write date/time pair.
pub(crate) fn fat_unix_to_datetime(secs: u64) -> (u16, u16) {
    let dt = crate::rtc::DateTime::from_unix(secs);
    let year = dt.year.clamp(1980, 2107) - 1980;
    let month = dt.month.clamp(1, 12) as u16;
    let day = dt.day.clamp(1, 31) as u16;
    let wdate = (year << 9) | (month << 5) | day;
    let hour = (dt.hour.min(23) as u16) << 11;
    let minute = (dt.minute.min(59) as u16) << 5;
    let second = (dt.second.min(59) as u16) / 2;
    (wdate, hour | minute | second)
}

/// Mount `source` at an already-validated point.  On success returns the
/// mount index and the filesystem's root object id.  Duplicate points and
/// duplicate volumes are rejected before any state is published; a failed
/// filesystem probe leaves the table untouched.
pub fn create(
    point: &str,
    source: &str,
    kind: Option<FsKind>,
    rw: bool,
    host_mount: u8,
    host_file: u64,
    snapshot: Option<&str>,
) -> Result<(u8, u64), Error> {
    create_flagged(
        point, source, kind, rw, false, false, host_mount, host_file, snapshot,
    )
}

/// [`create`] with the `nosuid`/`noexec` mount-policy bits.  They are stored
/// in the mount record and enforced by the VFS; the Linux `mount(2)` parser
/// must pass `MS_NOSUID`/`MS_NOEXEC` through to reach this path.
#[inline(never)]
pub fn create_flagged(
    point: &str,
    source: &str,
    kind: Option<FsKind>,
    rw: bool,
    nosuid: bool,
    noexec: bool,
    host_mount: u8,
    host_file: u64,
    snapshot: Option<&str>,
) -> Result<(u8, u64), Error> {
    if !point.starts_with('/') || point.len() > MOUNT_PATH_MAX - 1 {
        return Err(Error::InvalidName);
    }
    let volume = block::source_volume(source).map_err(|e| match e {
        block::BlockError::NoDevice => Error::NoDevice,
        block::BlockError::OutOfRange => Error::NotFound,
        _ => Error::Io,
    })?;
    let vol = block::volume(volume).ok_or(Error::NoDevice)?;
    let devinfo = block::device(vol.dev as usize).ok_or(Error::NoDevice)?;
    if !block::valid_sector_size(devinfo.sector_size as usize) {
        return Err(Error::Unsupported);
    }
    // The auto-detected path already knows the FAT width from the sector it
    // read; the explicit `fat32` form (which covers all three widths in the
    // shell) has to ask the driver to read the BPB for it.
    let detected = match kind {
        Some(_) => None,
        // A FAT-shaped BPB the driver refuses is reported with the driver's
        // own reason rather than a generic "unsupported", so a bare `mount`
        // says `BadBpb`/`Corrupt` exactly as the explicit form does instead of
        // silently treating the volume as an unknown filesystem.
        None => Some(detect(volume)?),
    };
    let fs_kind = match kind {
        Some(k) => {
            if k == FsKind::Mem || k == FsKind::Devtmpfs {
                return Err(Error::Invalid);
            }
            k
        }
        None => detected.map(|d| d.kind).ok_or(Error::Unsupported)?,
    };
    if fs_kind == FsKind::FerrumFs2 {
        let block_sectors = 4096u64 / devinfo.sector_size as u64;
        if block_sectors == 0 || vol.sectors % block_sectors != 0 {
            // The FFS2 format block is 4 KiB; a volume that is not a whole
            // number of 4 KiB blocks cannot be addressed safely.
            return Err(Error::Invalid);
        }
    }
    if let Some(name) = snapshot {
        if fs_kind != FsKind::FerrumFs2 {
            return Err(Error::Unsupported);
        }
        if rw {
            return Err(Error::ReadOnly);
        }
        if name.is_empty()
            || name.len() > 64
            || name.contains('/')
            || name.contains('@')
            || name.contains('\0')
        {
            return Err(Error::InvalidName);
        }
    }
    // NTFS is a read-only driver in this milestone.  Refuse a writable
    // request *before* the mount table is touched, so no half-created entry
    // can exist and the serial log names the reason.  `Ntfs::mount` repeats
    // the check for any other caller.
    if fs_kind == FsKind::Ntfs && rw {
        ntfs::log_write_refusal();
        return Err(Error::ReadOnly);
    }
    // The mount table records the requested mode.  A filesystem that cannot
    // support it fails the mount instead of silently downgrading; reads still
    // work through a separate read-only mount.  Both ext4 and the whole FAT
    // family have a write path now: ext4 refuses a journaled or crc16
    // `gdt_csum` volume inside `Ext4::mount`, and FAT12/16 fill their fixed
    // root region instead of extending a root chain, so a writable request
    // needs no refusal here.
    let effective_rw = rw;

    let _g = MOUNT_LOCK.lock();
    unsafe {
        for j in 0..MAX_MOUNTS {
            let m = &*mnt_get(j).unwrap();
            if !m.used {
                continue;
            }
            if m.point_str_eq(point) {
                return Err(Error::Exists);
            }
            if m.kind != FsKind::Mem
                && m.dev == vol.dev
                && m.start_lba == vol.start_lba
                && m.sectors == vol.sectors
                && (snapshot.is_none() || effective_rw)
            {
                return Err(Error::Busy);
            }
        }
        let idx = (1..MAX_MOUNTS)
            .find(|&i| !mnt_at![i].used)
            .ok_or(Error::NoSpace)?;
        let dev = VolumeDevice::new(volume, !effective_rw).ok_or(Error::NoDevice)?;
        // Initialise the repository slot in place.  Writing the filesystem
        // into `m.fs` in each arm avoids the `(FsImpl, u64)` result temporary
        // that made this path allocate three large stack copies.
        let m = mnt_get(idx).ok_or(Error::NoSpace)?;
        m.reset();
        m.kind = fs_kind;
        match fs_kind {
            FsKind::Fat32 => {
                let mut fs = Fat32::mount(dev).map_err(Error::from)?;
                if let Some((y, mo, d, h, mi, s)) = now_datetime() {
                    fs.set_datetime(y, mo, d, h, mi, s);
                }
                m.root_id = fat_id(fs.root_id());
                m.fs = FsImpl::Fat(fs);
            }
            FsKind::FerrumFs2 => {
                let fs = match snapshot {
                    Some(name) => Fs2::mount_snapshot(dev, name.as_bytes())?,
                    None => Fs2::mount(dev, effective_rw)?,
                };
                m.root_id = fs.root_ino();
                m.fs = FsImpl::Ffs2(fs);
            }
            FsKind::Ext4 => {
                let mut fs = Ext4::mount(dev, effective_rw)?;
                // The root directory has to be a directory; an inode 2 that is
                // not one means the metadata is not the tree the VFS assumes.
                let root_id = fs.root_id();
                if !fs.stat(root_id)?.is_dir() {
                    return Err(Error::Corrupt);
                }
                m.root_id = root_id.0 as u64;
                m.fs = FsImpl::Ext(fs);
            }
            FsKind::Exfat => {
                let fs = Exfat::mount(dev, effective_rw)?;
                m.root_id = exfat_id(fs.root_id());
                m.fs = FsImpl::Exfat(fs);
            }
            FsKind::Ntfs => {
                // `effective_rw` is always false here: a writable request was
                // refused above.  `Ntfs::mount` validates the boot sector,
                // $MFT, $Volume (dirty flag), root directory and $UpCase.
                let fs = Ntfs::mount(dev, false)?;
                m.root_id = fs.root_id();
                m.fs = FsImpl::Nt(fs);
            }
            FsKind::Mem | FsKind::Devtmpfs => return Err(Error::Invalid),
        }
        let pb = point.as_bytes();
        m.point[..pb.len()].copy_from_slice(pb);
        m.point_len = pb.len() as u8;
        let sb = source.as_bytes();
        let sl = sb.len().min(MOUNT_SOURCE_MAX);
        m.source[..sl].copy_from_slice(&sb[..sl]);
        m.source_len = sl as u8;
        if let Some(name) = snapshot {
            let nb = name.as_bytes();
            let nl = nb.len().min(64);
            m.snapshot[..nl].copy_from_slice(&nb[..nl]);
            m.snapshot_len = nl as u8;
        }
        m.rw = effective_rw;
        m.fs_writable = effective_rw;
        m.nosuid = nosuid;
        m.noexec = noexec;
        m.dev = vol.dev;
        m.start_lba = vol.start_lba;
        m.sectors = vol.sectors;
        m.host_mount = host_mount;
        m.host_file = host_file;
        m.root_node = NO_ROOT_NODE;
        m.generation = next_generation();
        m.used = true;
        Ok((idx as u8, m.root_id))
    }
}

/// Instantiate a block-backed filesystem without attaching it to the
/// namespace.  This is the storage half of `fsmount(2)`: the record has no
/// point (`point_len == 0`), so `summary`, path matching and every listing
/// skip it, but its volume is marked in use and a `FD_MOUNT` handle pins its
/// generation.  `attach_detached` publishes it at a directory;
/// `remove` destroys it if the handle is closed first.
pub fn create_detached(
    source: &str,
    kind: FsKind,
    rw: bool,
    nosuid: bool,
    noexec: bool,
) -> Result<u8, Error> {
    let volume = block::source_volume(source).map_err(|e| match e {
        block::BlockError::NoDevice => Error::NoDevice,
        block::BlockError::OutOfRange => Error::NotFound,
        _ => Error::Io,
    })?;
    let vol = block::volume(volume).ok_or(Error::NoDevice)?;
    let devinfo = block::device(vol.dev as usize).ok_or(Error::NoDevice)?;
    if !block::valid_sector_size(devinfo.sector_size as usize) {
        return Err(Error::Unsupported);
    }
    let effective_rw = rw;
    if kind == FsKind::Ntfs && effective_rw {
        ntfs::log_write_refusal();
        return Err(Error::ReadOnly);
    }
    if kind == FsKind::Mem || kind == FsKind::Devtmpfs {
        return Err(Error::Invalid);
    }
    if kind == FsKind::FerrumFs2 {
        let block_sectors = 4096u64 / devinfo.sector_size as u64;
        if block_sectors == 0 || vol.sectors % block_sectors != 0 {
            return Err(Error::Invalid);
        }
    }
    let _g = MOUNT_LOCK.lock();
    unsafe {
        for j in 0..MAX_MOUNTS {
            let m = &*mnt_get(j).unwrap();
            if !m.used || m.kind == FsKind::Mem {
                continue;
            }
            if m.dev == vol.dev
                && m.start_lba == vol.start_lba
                && m.sectors == vol.sectors
            {
                return Err(Error::Busy);
            }
        }
        let idx = (1..MAX_MOUNTS)
            .find(|&i| !mnt_at![i].used)
            .ok_or(Error::NoSpace)?;
        let dev = VolumeDevice::new(volume, !effective_rw).ok_or(Error::NoDevice)?;
        let m = mnt_get(idx).ok_or(Error::NoSpace)?;
        m.reset();
        m.kind = kind;
        // point_len stays 0: detached.
        match kind {
            FsKind::Fat32 => {
                let mut fs = Fat32::mount(dev).map_err(Error::from)?;
                if let Some((y, mo, d, h, mi, s)) = now_datetime() {
                    fs.set_datetime(y, mo, d, h, mi, s);
                }
                m.root_id = fat_id(fs.root_id());
                m.fs = FsImpl::Fat(fs);
            }
            FsKind::FerrumFs2 => {
                let fs = Fs2::mount(dev, effective_rw)?;
                m.root_id = fs.root_ino();
                m.fs = FsImpl::Ffs2(fs);
            }
            FsKind::Ext4 => {
                let mut fs = Ext4::mount(dev, effective_rw)?;
                let root_id = fs.root_id();
                if !fs.stat(root_id)?.is_dir() {
                    return Err(Error::Corrupt);
                }
                m.root_id = root_id.0 as u64;
                m.fs = FsImpl::Ext(fs);
            }
            FsKind::Exfat => {
                let fs = Exfat::mount(dev, effective_rw)?;
                m.root_id = exfat_id(fs.root_id());
                m.fs = FsImpl::Exfat(fs);
            }
            FsKind::Ntfs => {
                let fs = Ntfs::mount(dev, false)?;
                m.root_id = fs.root_id();
                m.fs = FsImpl::Nt(fs);
            }
            FsKind::Mem | FsKind::Devtmpfs => return Err(Error::Invalid),
        }
        let sb = source.as_bytes();
        let sl = sb.len().min(MOUNT_SOURCE_MAX);
        m.source[..sl].copy_from_slice(&sb[..sl]);
        m.source_len = sl as u8;
        m.rw = effective_rw;
        m.fs_writable = effective_rw;
        m.nosuid = nosuid;
        m.noexec = noexec;
        m.dev = vol.dev;
        m.start_lba = vol.start_lba;
        m.sectors = vol.sectors;
        m.root_node = NO_ROOT_NODE;
        m.generation = next_generation();
        m.used = true;
        Ok(idx as u8)
    }
}

/// True when `mount` is a detached fsmount object (no namespace point).
pub fn is_detached(mount: u8) -> bool {
    let _g = MOUNT_LOCK.lock();
    unsafe {
        mnt_get(mount as usize)
            .map(|m| m.used && m.point_len == 0)
            .unwrap_or(false)
    }
}

/// Give a detached mount its namespace point and host-directory identity.
/// The caller has already proved the target is an empty directory and that
/// the mount is still detached.
pub fn attach_detached(
    mount: u8,
    point: &str,
    host_mount: u8,
    host_file: u64,
) -> Result<(), Error> {
    if !point.starts_with('/') || point.len() >= MOUNT_PATH_MAX || point == "/" {
        return Err(Error::InvalidName);
    }
    let _g = MOUNT_LOCK.lock();
    unsafe {
        if mount == 0 || mount as usize >= MAX_MOUNTS || !mnt_at![mount as usize].used {
            return Err(Error::Invalid);
        }
        for j in 0..MAX_MOUNTS {
            let m = &*mnt_get(j).unwrap();
            if m.used && m.point_len != 0 && m.point_str_eq(point) {
                return Err(Error::Exists);
            }
        }
        let m = &mut mnt_at![mount as usize];
        if m.point_len != 0 {
            return Err(Error::Busy);
        }
        let pb = point.as_bytes();
        m.point[..pb.len()].copy_from_slice(pb);
        m.point_len = pb.len() as u8;
        m.host_mount = host_mount;
        m.host_file = host_file;
        Ok(())
    }
}

/// Roll back `attach_detached` when the VFS could not graft the root node.
pub fn detach_point(mount: u8) {
    let _g = MOUNT_LOCK.lock();
    unsafe {
        if let Some(m) = mnt_get(mount as usize) {
            m.point.fill(0);
            m.point_len = 0;
            m.host_mount = 0;
            m.host_file = 0;
            m.root_node = NO_ROOT_NODE;
        }
    }
}

/// True when a block volume is already backing a live mount (including a
/// detached fsmount object).  `fsconfig(FSCONFIG_CMD_CREATE)` uses this to
/// report `EBUSY` before a second superblock is constructed.
pub fn is_volume_mounted(volume: usize) -> bool {
    let Some(v) = block::volume(volume) else { return false; };
    let _g = MOUNT_LOCK.lock();
    unsafe {
        for i in 1..MAX_MOUNTS {
            let m = &*mnt_get(i).unwrap();
            if m.used
                && m.kind != FsKind::Mem
                && m.dev == v.dev
                && m.start_lba == v.start_lba
                && m.sectors == v.sectors
            {
                return true;
            }
        }
    }
    false
}

/// Register a synthetic, block-device-free filesystem instance (devtmpfs).
/// It appears in the mount table and `mount` output, but path matching skips
/// it: the nodes themselves live in the in-memory VFS tree and are never
/// dispatched through [`FsImpl`].
pub fn add_synthetic(
    point: &str,
    source: &str,
    kind: FsKind,
    root_node: u32,
) -> Result<u8, &'static str> {
    if !point.starts_with('/') || point.len() > MOUNT_PATH_MAX - 1 {
        return Err("bad mount point");
    }
    if kind != FsKind::Devtmpfs {
        return Err("not a synthetic filesystem");
    }
    let _g = MOUNT_LOCK.lock();
    unsafe {
        if MOUNTS_PTR.is_null() {
            return Err("mount table not initialised");
        }
        for j in 0..MAX_MOUNTS {
            let m = &*mnt_get(j).unwrap();
            if m.used && m.point_str_eq(point) {
                return Err("mount point in use");
            }
        }
        let idx = (1..MAX_MOUNTS)
            .find(|&i| !mnt_at![i].used)
            .ok_or("no free mount slots")?;
        let m = mnt_get(idx).ok_or("no free mount slots")?;
        m.reset();
        m.kind = kind;
        let pb = point.as_bytes();
        m.point[..pb.len()].copy_from_slice(pb);
        m.point_len = pb.len() as u8;
        let sb = source.as_bytes();
        let sl = sb.len().min(MOUNT_SOURCE_MAX);
        m.source[..sl].copy_from_slice(&sb[..sl]);
        m.source_len = sl as u8;
        m.rw = true;
        m.fs_writable = true;
        m.root_node = root_node;
        m.generation = next_generation();
        m.used = true;
        Ok(idx as u8)
    }
}

impl Mount {
    fn point_str_eq(&self, s: &str) -> bool {
        self.point_len as usize == s.len() && &self.point[..s.len()] == s.as_bytes()
    }
}

/// Change the mount-policy bits of an existing mount (`mount_setattr(2)`).
///
/// Only `ro`, `nosuid` and `noexec` can change.  Clearing `ro` on a mount
/// whose filesystem was opened read-only is refused: the driver never
/// allocated its write state, so claiming it is writable would fail later
/// with a confusing error.  A failed change leaves every bit untouched.
pub fn set_mount_flags(mount: u8, ro: bool, nosuid: bool, noexec: bool) -> Result<(), Error> {
    let _g = MOUNT_LOCK.lock();
    unsafe {
        let Some(m) = mnt_get(mount as usize) else {
            return Err(Error::NotFound);
        };
        if !m.used {
            return Err(Error::NotFound);
        }
        if !ro && !m.fs_writable {
            return Err(Error::ReadOnly);
        }
        m.rw = !ro;
        m.nosuid = nosuid;
        m.noexec = noexec;
        Ok(())
    }
}

/// Current `(ro, nosuid, noexec)` mount-policy bits.
pub fn mount_flags(mount: u8) -> Option<(bool, bool, bool)> {
    let _g = MOUNT_LOCK.lock();
    unsafe {
        let m = mnt_get(mount as usize)?;
        if !m.used {
            return None;
        }
        Some((!m.rw, m.nosuid, m.noexec))
    }
}

/// Attach the cached VFS node that represents a mount point.
pub fn set_root_node(mount: u8, node: u32) {
    let _g = MOUNT_LOCK.lock();
    unsafe {
        if let Some(m) = mnt_get(mount as usize) {
            if m.used && m.kind != FsKind::Mem {
                m.root_node = node;
            }
        }
    }
}

pub fn root_node(mount: u8) -> Option<u32> {
    let _g = MOUNT_LOCK.lock();
    unsafe {
        mnt_get(mount as usize)
            .filter(|m| m.used)
            .map(|m| m.root_node)
    }
}

pub fn root_id(mount: u8) -> Option<u64> {
    let _g = MOUNT_LOCK.lock();
    unsafe {
        mnt_get(mount as usize)
            .filter(|m| m.used)
            .map(|m| m.root_id)
    }
}

pub fn is_read_only(mount: u8) -> bool {
    let _g = MOUNT_LOCK.lock();
    unsafe {
        mnt_get(mount as usize)
            .filter(|m| m.used)
            .map(|m| !m.rw)
            .unwrap_or(true)
    }
}

/// `nosuid` mount policy: the exec transition must ignore S_ISUID/S_ISGID
/// and file capabilities for objects on this mount.
pub fn is_nosuid(mount: u8) -> bool {
    let _g = MOUNT_LOCK.lock();
    unsafe {
        mnt_get(mount as usize)
            .filter(|m| m.used)
            .map(|m| m.nosuid)
            .unwrap_or(false)
    }
}

/// `noexec` mount policy: a final `execve` of an object on this mount is
/// refused.  Directory search and `access(X_OK)` are not affected.
pub fn is_noexec(mount: u8) -> bool {
    let _g = MOUNT_LOCK.lock();
    unsafe {
        mnt_get(mount as usize)
            .filter(|m| m.used)
            .map(|m| m.noexec)
            .unwrap_or(false)
    }
}

/// True for the synthetic `/dev` instance, which cannot be unmounted.
pub fn is_devtmpfs(mount: u8) -> bool {
    let _g = MOUNT_LOCK.lock();
    unsafe {
        mnt_get(mount as usize)
            .filter(|m| m.used)
            .map(|m| m.kind == FsKind::Devtmpfs)
            .unwrap_or(false)
    }
}

/// True when the mount is a read-only view of a snapshot.
pub fn is_snapshot(mount: u8) -> bool {
    let _g = MOUNT_LOCK.lock();
    unsafe {
        mnt_get(mount as usize)
            .filter(|m| m.used)
            .map(|m| m.snapshot_len != 0)
            .unwrap_or(false)
    }
}

pub fn host_info(mount: u8) -> Option<(u8, u64)> {
    let _g = MOUNT_LOCK.lock();
    unsafe {
        mnt_get(mount as usize)
            .filter(|m| m.used && m.kind != FsKind::Mem)
            .map(|m| (m.host_mount, m.host_file))
    }
}

pub fn add_ref(mount: u8) {
    let _g = MOUNT_LOCK.lock();
    unsafe {
        if let Some(m) = mnt_get(mount as usize) {
            if m.used {
                m.refs = m.refs.saturating_add(1);
            }
        }
    }
}

pub fn release_ref(mount: u8) {
    let _g = MOUNT_LOCK.lock();
    unsafe {
        if let Some(m) = mnt_get(mount as usize) {
            if m.used {
                m.refs = m.refs.saturating_sub(1);
            }
        }
    }
}

pub fn refs(mount: u8) -> u32 {
    let _g = MOUNT_LOCK.lock();
    unsafe { mnt_get(mount as usize).filter(|m| m.used).map(|m| m.refs).unwrap_or(0) }
}

/// Identity of the current use of a mount-table slot, for page-cache keys.
/// Returns `None` for an unused slot; the value never repeats within a boot.
pub fn generation(mount: u8) -> Option<u32> {
    let _g = MOUNT_LOCK.lock();
    unsafe {
        mnt_get(mount as usize)
            .filter(|m| m.used && m.generation != 0)
            .map(|m| m.generation)
    }
}

fn next_generation() -> u32 {
    loop {
        let g = NEXT_GENERATION.fetch_add(1, Ordering::Relaxed);
        if g != 0 {
            return g;
        }
    }
}

/// Exact mount-point lookup.  The in-memory root is mount 0 at "/".
pub fn find(point: &str) -> Option<u8> {
    let _g = MOUNT_LOCK.lock();
    unsafe {
        for i in 0..MAX_MOUNTS {
            let m = &*mnt_get(i).unwrap();
            if m.used && m.point_str_eq(point) {
                return Some(i as u8);
            }
        }
    }
    None
}

/// Longest-prefix match against a normalized absolute path.  Returns the
/// mount index and the offset of the first relative path byte.
pub fn match_path(path: &[u8]) -> (u8, usize) {
    let _g = MOUNT_LOCK.lock();
    unsafe {
        let mut best = 0u8;
        let mut best_len = 1usize;
        for i in 1..MAX_MOUNTS {
            let m = &*mnt_get(i).unwrap();
            if !m.used || m.kind == FsKind::Mem || m.kind == FsKind::Devtmpfs {
                continue;
            }
            let plen = m.point_len as usize;
            if plen == 0 || plen > path.len() {
                continue;
            }
            if &path[..plen] != &m.point[..plen] {
                continue;
            }
            if path.len() > plen && path[plen] != b'/' {
                continue;
            }
            if plen > best_len {
                best = i as u8;
                best_len = plen;
            }
        }
        let rel = if best == 0 {
            1usize
        } else if path.len() == best_len {
            best_len
        } else {
            best_len + 1
        };
        (best, rel)
    }
}

pub fn child_mounts(mount: u8) -> bool {
    let _g = MOUNT_LOCK.lock();
    unsafe {
        for i in 1..MAX_MOUNTS {
            let m = &*mnt_get(i).unwrap();
            if m.used && m.kind != FsKind::Mem && m.host_mount == mount {
                return true;
            }
        }
        false
    }
}

/// Remove `mount` after the VFS has proved it empty and unreferenced.  The
/// filesystem is synced first; a sync failure keeps the mount live.
pub fn remove(mount: u8) -> Result<(), Error> {
    let _g = MOUNT_LOCK.lock();
    unsafe {
        if mount == 0 || mount as usize >= MAX_MOUNTS || !mnt_at![mount as usize].used {
            return Err(Error::Invalid);
        }
        if crate::swap::uses_mount(mount) {
            return Err(Error::Busy);
        }
        let generation;
        {
            let m = &mut mnt_at![mount as usize];
            if m.kind == FsKind::Devtmpfs {
                return Err(Error::Busy);
            }
            if m.refs != 0 {
                return Err(Error::Busy);
            }
            if m.rw {
                match &mut m.fs {
                    FsImpl::Fat(fs) => fs.sync().map_err(Error::from)?,
                    FsImpl::Ffs2(fs) => {
                        if fs.batch_active() {
                            fs.finish_batch()?;
                            BATCH_OWNER.store(0, Ordering::Release);
                        }
                        fs.sync()?
                    },
                    FsImpl::Ext(fs) => fs.unmount().map_err(Error::from)?,
                    FsImpl::Exfat(fs) => fs.sync().map_err(Error::from)?,
                    FsImpl::Nt(_) => {}
                    FsImpl::None => {}
                }
            }
            generation = m.generation;
        }
        // Drop every page cached for this mount *before* the slot can be
        // reused.  Dirty pages are discarded, not written back: unmount
        // requires no live mappings and a writable MAP_SHARED caller must
        // have called msync for durability (FerrumOS has no writeback
        // daemon).  The generation check makes a missed page unreachable.
        crate::vfs::pagecache_drop_mount(mount, generation);
        mnt_at![mount as usize] = Mount::empty();
        Ok(())
    }
}

/// Start one grouped-commit transaction on the writable FerrumFS2 mount.
///
/// The package manager brackets its install transaction with this call so
/// hundreds of file/directory mutations produce one durable superblock
/// publication instead of one per operation.  Only one process leader may own
/// a batch (native or Linux ABI), and only one writable FerrumFS2 volume is
/// selected (the data partition on this system).  Non-FFS2 roots simply report
/// that no batch is available; callers must keep working unbatched.
pub fn ffs2_batch_begin(pid: u32) -> Result<(), Error> {
    let _g = MOUNT_LOCK.lock();
    if BATCH_OWNER.load(Ordering::Acquire) != 0 {
        return Err(Error::Busy);
    }
    unsafe {
        for i in 1..MAX_MOUNTS {
            let Some(m) = mnt_get(i) else { continue };
            if !m.used || !m.rw || !m.fs_writable || m.kind != FsKind::FerrumFs2 {
                continue;
            }
            if let FsImpl::Ffs2(fs) = &mut m.fs {
                fs.batch_begin()?;
                BATCH_OWNER.store(pid, Ordering::Release);
                return Ok(());
            }
        }
    }
    Err(Error::Invalid)
}

/// Finish the calling task's grouped-commit transaction with a durable
/// superblock publish.  Returns `Invalid` when `pid` does not own the batch.
pub fn ffs2_batch_end(pid: u32) -> Result<(), Error> {
    let _g = MOUNT_LOCK.lock();
    if BATCH_OWNER.load(Ordering::Acquire) != pid {
        return Err(Error::Invalid);
    }
    unsafe {
        for i in 1..MAX_MOUNTS {
            let Some(m) = mnt_get(i) else { continue };
            if !m.used {
                continue;
            }
            if let FsImpl::Ffs2(fs) = &mut m.fs {
                if fs.batch_active() {
                    let r = fs.finish_batch();
                    BATCH_OWNER.store(0, Ordering::Release);
                    return r;
                }
            }
        }
    }
    BATCH_OWNER.store(0, Ordering::Release);
    Ok(())
}

/// Scheduler hook: a task that exits or is killed inside a batch still
/// publishes what it wrote.  The package database is updated last, so the
/// visible result remains a clean pre-install state plus staged files; the
/// next install's cleanup removes those.
pub fn ffs2_batch_release(pid: u32) {
    let _ = ffs2_batch_end(pid);
}

pub fn ffs2_batch_owner() -> u32 {
    BATCH_OWNER.load(Ordering::Acquire)
}

/// One row of live FerrumFS2 state for `/proc/ffs2stat`.  This is the
/// authoritative per-mount commit surface: `generation`, the committed
/// `sequence`, the total/free block counts and whether a grouped commit is
/// active.  A reader that needs "how many commits did this workload cost"
/// samples `sequence` before and after the work.
pub struct Ffs2Stat {
    pub mount: u8,
    pub point: [u8; MOUNT_PATH_MAX],
    pub point_len: u8,
    pub generation: u64,
    pub sequence: u64,
    pub total_blocks: u64,
    pub free_blocks: u64,
    pub batching: bool,
    pub batch_owner: u32,
}

/// Visit every live FerrumFS2 mount.  The callback runs under the mount lock,
/// so it must not call back into the mount layer.
pub fn ffs2_for_each<F: FnMut(&Ffs2Stat)>(mut f: F) {
    let _g = MOUNT_LOCK.lock();
    unsafe {
        for i in 1..MAX_MOUNTS {
            let Some(m) = mnt_get(i) else { continue };
            if !m.used {
                continue;
            }
            let FsImpl::Ffs2(fs) = &m.fs else { continue };
            let mut row = Ffs2Stat {
                mount: i as u8,
                point: m.point,
                point_len: m.point_len,
                generation: 0,
                sequence: 0,
                total_blocks: 0,
                free_blocks: 0,
                batching: fs.batch_active(),
                batch_owner: BATCH_OWNER.load(Ordering::Acquire),
            };
            if let Some(sb) = fs.superblock() {
                row.generation = sb.generation;
                row.sequence = sb.sequence;
                row.total_blocks = sb.total_blocks;
            }
            row.free_blocks = fs.free_blocks();
            f(&row);
        }
    }
}

/// Encoded `st_dev` for a mount: memfs/devtmpfs are 0:0, block-backed mounts
/// use major 240 and the block-layer device index.
fn mount_dev(m: &Mount) -> u32 {
    match m.kind {
        FsKind::Mem | FsKind::Devtmpfs => 0,
        _ => dev_encode(240, m.dev as u32),
    }
}

/// Find the live mount whose encoded `st_dev` is `dev`.  `ustat(2)` uses this
/// to resolve the old 32-bit device number back to a filesystem instance.
pub fn find_by_dev(dev: u32) -> Option<u8> {
    let _g = MOUNT_LOCK.lock();
    unsafe {
        for i in 0..MAX_MOUNTS {
            if !mnt_at![i].used {
                continue;
            }
            if mount_dev(&mnt_at![i]) == dev {
                return Some(i as u8);
            }
        }
    }
    None
}

pub fn summary(mount: u8) -> Option<Summary> {
    let _g = MOUNT_LOCK.lock();
    unsafe {
        // A mount slot with an empty point is a detached object created by
        // fsmount(2); it is not visible in the namespace until move_mount.
        let m = mnt_get(mount as usize)
            .filter(|m| m.used && (m.point_len != 0 || mount == 0))?;
        let (free_bytes, total_bytes) = match &m.fs {
            FsImpl::Fat(fs) => (fs.free_bytes(), fs.total_bytes()),
            FsImpl::Ffs2(fs) => (
                fs.free_blocks() * fs.block_size(),
                fs.total_blocks() * fs.block_size(),
            ),
            FsImpl::Ext(fs) => (
                fs.free_blocks() * fs.block_size() as u64,
                fs.total_blocks() * fs.block_size() as u64,
            ),
            FsImpl::Exfat(fs) => (fs.free_bytes(), fs.total_bytes()),
            FsImpl::Nt(fs) => (fs.free_bytes(), fs.total_bytes()),
            FsImpl::None => (0, 0),
        };
        Some(Summary {
            point: m.point,
            point_len: m.point_len,
            source: m.source,
            source_len: m.source_len,
            snapshot: m.snapshot,
            snapshot_len: m.snapshot_len,
            kind: m.kind,
            rw: m.rw,
            dirty: match &m.fs {
                FsImpl::Nt(fs) => fs.dirty(),
                _ => false,
            },
            refs: m.refs,
            dev: mount_dev(m),
            free_bytes,
            total_bytes,
        })
    }
}

/// Aggregate live FerrumFS2 counters for `/sys/fs/ferrumfs2`.  A filesystem
/// can be registered in `/sys/fs` without being mounted; the caller sees
/// `mounts == 0` and the other fields as zero.  The label is the first live
/// FFS2 mount's on-disk label, not a string fabricated from the mount point.
#[derive(Clone, Copy)]
pub struct Ffs2Info {
    pub block_size: u64,
    pub free_blocks: u64,
    pub total_blocks: u64,
    pub mounts: u32,
    pub label: [u8; 64],
    pub label_len: usize,
}

pub fn ffs2_info() -> Ffs2Info {
    let _g = MOUNT_LOCK.lock();
    let mut info = Ffs2Info {
        block_size: ffs2_core::BLOCK_SIZE as u64,
        free_blocks: 0,
        total_blocks: 0,
        mounts: 0,
        label: [0; 64],
        label_len: 0,
    };
    unsafe {
        for i in 0..MAX_MOUNTS {
            let Some(m) = mnt_get(i) else { continue };
            if !m.used {
                continue;
            }
            if let FsImpl::Ffs2(fs) = &m.fs {
                info.mounts += 1;
                info.block_size = fs.block_size();
                info.free_blocks = info.free_blocks.saturating_add(fs.free_blocks());
                info.total_blocks = info.total_blocks.saturating_add(fs.total_blocks());
                if info.label_len == 0 {
                    let label = fs.label();
                    let n = label.iter().position(|&b| b == 0).unwrap_or(label.len());
                    let n = n.min(info.label.len());
                    info.label[..n].copy_from_slice(&label[..n]);
                    info.label_len = n;
                }
            }
        }
    }
    info
}

/// Filesystem-wide space/inode numbers for statfs/fstatfs.  `None` means the
/// mount index is not live.
pub fn statfs(mount: u8) -> Option<StatFs> {
    let _g = MOUNT_LOCK.lock();
    unsafe {
        let m = mnt_get(mount as usize).filter(|m| m.used)?;
        let (block_size, blocks, free_blocks) = match &m.fs {
            FsImpl::Fat(fs) => {
                let total = fs.total_bytes();
                let free = fs.free_bytes();
                (512u32, total / 512, free / 512)
            }
            FsImpl::Ffs2(fs) => {
                let bs = fs.block_size();
                (bs as u32, fs.total_blocks(), fs.free_blocks())
            }
            FsImpl::Ext(fs) => (
                fs.block_size(),
                fs.total_blocks(),
                fs.free_blocks(),
            ),
            FsImpl::Exfat(fs) => (
                fs.cluster_size(),
                fs.cluster_count() as u64,
                fs.free_clusters() as u64,
            ),
            FsImpl::Nt(fs) => (
                fs.cluster_size(),
                fs.total_clusters(),
                fs.free_clusters(),
            ),
            FsImpl::None => (4096u32, 0, 0),
        };
        let (files, free_files) = match &m.fs {
            FsImpl::Ext(fs) => (fs.inodes_count() as u64, fs.free_inodes()),
            FsImpl::Ffs2(fs) => fs.inode_totals(),
            _ => (0, 0),
        };
        Some(StatFs {
            kind: m.kind,
            block_size,
            blocks,
            free_blocks,
            avail_blocks: free_blocks,
            files,
            free_files,
            namelen: NAME_BUF as u32,
            read_only: !m.rw,
        })
    }
}

/// Anonymous in-memory filesystem stats for the VFS root/initrd (mount id 0).
pub fn mem_statfs() -> StatFs {
    let mut used = 0u64;
    // The root tree is bounded; report 4 KiB blocks without scanning large
    // structures.  `df /` only needs a plausible nonzero capacity.
    let cap = crate::vfs::node_capacity();
    unsafe {
        for i in 0..cap {
            if crate::vfs::node_used(i as u32) {
                used += 1;
            }
        }
    }
    // The live VFS node table is the effective capacity of the in-memory tree;
    // it reports the current allocation, not the growth ceiling, so `df /`
    // never advertises space the cache has not reserved.
    let total = cap as u64;
    let free = total.saturating_sub(used);
    StatFs {
        kind: FsKind::Mem,
        block_size: 4096,
        blocks: total,
        free_blocks: free,
        avail_blocks: free,
        files: total,
        free_files: free,
        namelen: NAME_BUF as u32,
        read_only: false,
    }
}

pub fn stat(mount: u8, id: u64) -> Result<StatInfo, Error> {
    let _g = MOUNT_LOCK.lock();
    unsafe {
        let m = mnt_get(mount as usize).ok_or(Error::NotMounted)?;
        if !m.used || m.kind == FsKind::Mem {
            return Err(Error::NotMounted);
        }
        let dev = mount_dev(m);
        match &mut m.fs {
            FsImpl::Fat(fs) => {
                let e = fs.stat(from_fat_id(id)).map_err(Error::from)?;
                let mtime = fat_datetime_secs(e.wdate, e.wtime);
                Ok(StatInfo {
                    dev,
                    id,
                    is_dir: e.is_dir(),
                    size: e.size as u64,
                    // FAT32 has a single DOS write timestamp and no access or
                    // change time.  All three POSIX fields therefore report it.
                    atime: mtime,
                    mtime,
                    ctime: mtime,
                    btime: 0,
                    mode: if e.is_dir() { 0o040755 } else { 0o100644 },
                    uid: 0,
                    gid: 0,
                    blocks: 0,
                    nlink: 1,
                })
            }
            FsImpl::Ffs2(fs) => {
                let st = fs.stat(id)?;
                Ok(StatInfo {
                    dev,
                    id,
                    is_dir: st.is_dir,
                    size: st.size,
                    atime: fs2_mtime_secs(st.atime_ns),
                    mtime: fs2_mtime_secs(st.mtime_ns),
                    ctime: fs2_mtime_secs(st.ctime_ns),
                    // FFS2 is the one format that records a real birth time;
                    // statx advertises STATX_BTIME only when this is nonzero.
                    btime: fs2_mtime_secs(st.btime_ns),
                    mode: st.mode as u16,
                    uid: st.uid,
                    gid: st.gid,
                    // FFS2 stores `i_blocks` in 4 KiB filesystem blocks;
                    // Linux `st_blocks` is 512-byte sectors.  Report the real
                    // allocation so a sparse file's `du` and `st_blocks`
                    // match the disk it occupies.
                    blocks: st
                        .blocks
                        .saturating_mul((ffs2_core::block::BLOCK_SIZE / 512) as u64)
                        .min(u32::MAX as u64) as u32,
                    nlink: st.nlink.max(1),
                })
            }
            FsImpl::Ext(fs) => {
                let ino = ext4_id(id)?;
                let st = fs.stat(ino)?;
                Ok(StatInfo {
                    dev,
                    id,
                    is_dir: st.is_dir(),
                    size: st.size,
                    atime: st.atime as u64,
                    mtime: st.mtime as u64,
                    ctime: st.ctime as u64,
                    btime: 0,
                    // The on-disk mode is the full st_mode already; the VFS
                    // keeps only the permission bits in its own node cache.
                    mode: st.mode,
                    uid: st.uid,
                    gid: st.gid,
                    blocks: st.blocks.min(u32::MAX as u64) as u32,
                    nlink: (st.nlink as u32).max(1),
                })
            }
            FsImpl::Exfat(fs) => {
                let e = fs.stat(from_exfat_id(id)).map_err(Error::from)?;
                Ok(StatInfo {
                    dev,
                    id,
                    is_dir: e.is_dir(),
                    size: e.data_length,
                    atime: exfat::entry_atime(&e),
                    mtime: exfat::entry_mtime(&e),
                    ctime: exfat::entry_ctime(&e),
                    btime: 0,
                    mode: if e.is_dir() { 0o040755 } else { 0o100644 },
                    uid: 0,
                    gid: 0,
                    blocks: 0,
                    nlink: 1,

                })
            }
            FsImpl::Nt(fs) => {
                let st = fs.stat(id)?;
                Ok(StatInfo {
                    dev,
                    id,
                    is_dir: st.is_dir,
                    size: st.size,
                    atime: st.atime,
                    mtime: st.mtime,
                    ctime: st.ctime,
                    btime: 0,
                    mode: st.mode,
                    uid: st.uid,
                    gid: st.gid,
                    blocks: st.blocks,
                    nlink: st.nlink,
                })
            }
            FsImpl::None => Err(Error::NotMounted),
        }
    }
}

pub fn lookup(mount: u8, dir: u64, name: &[u8]) -> Result<EntryInfo, Error> {
    let _g = MOUNT_LOCK.lock();
    unsafe {
        let m = mnt_get(mount as usize).ok_or(Error::NotMounted)?;
        if !m.used || m.kind == FsKind::Mem {
            return Err(Error::NotMounted);
        }
        match &mut m.fs {
            FsImpl::Fat(fs) => {
                let e = fs.lookup(from_fat_id(dir), name).map_err(Error::from)?;
                Ok(fill_entry_fat(&e))
            }
            FsImpl::Ext(fs) => {
                let e = fs
                    .lookup(ext4_id(dir)?, name)?
                    .ok_or(Error::NotFound)?;
                Ok(fill_entry_ext(&e))
            }
            FsImpl::Ffs2(fs) => {
                let e = fs.lookup(dir, name)?.ok_or(Error::NotFound)?;
                let mut info = EntryInfo {
                    id: e.ino,
                    name: [0; NAME_BUF],
                    name_len: name.len() as u16,
                    is_dir: e.is_dir(),
                    size: e.size,
                    mtime: fs2_mtime_secs(e.mtime_ns),
                    mode: e.mode as u16,
                    uid: e.uid,
                    gid: e.gid,
                };
                let n = name.len().min(NAME_BUF);
                info.name[..n].copy_from_slice(&name[..n]);
                Ok(info)
            }
            FsImpl::Exfat(fs) => {
                let e = fs
                    .lookup(from_exfat_id(dir), name)
                    .map_err(Error::from)?;
                fill_entry_exfat(&e)
            }
            FsImpl::Nt(fs) => {
                let e = fs.lookup(dir, name)?.ok_or(Error::NotFound)?;
                Ok(fill_entry_ntfs(&e))
            }
            FsImpl::None => Err(Error::NotMounted),
        }
    }
}

pub fn read_at(mount: u8, id: u64, offset: u64, out: &mut [u8]) -> Result<usize, Error> {
    let _g = MOUNT_LOCK.lock();
    unsafe {
        let m = mnt_get(mount as usize).ok_or(Error::NotMounted)?;
        if !m.used || m.kind == FsKind::Mem {
            return Err(Error::NotMounted);
        }
        match &mut m.fs {
            FsImpl::Fat(fs) => {
                if offset > u32::MAX as u64 {
                    return Ok(0);
                }
                fs.read_at(from_fat_id(id), offset as u32, out).map_err(Error::from)
            }
            FsImpl::Ffs2(fs) => fs.read_at(id, offset, out),
            FsImpl::Ext(fs) => fs.read_at(ext4_id(id)?, offset, out).map_err(Error::from),
            FsImpl::Exfat(fs) => fs
                .read_at(from_exfat_id(id), offset, out)
                .map_err(Error::from),
            FsImpl::Nt(fs) => fs.read_at(id, offset, out).map_err(Error::from),
            FsImpl::None => Err(Error::NotMounted),
        }
    }
}

/// Read a symlink target from a mounted filesystem.  The inode must already
/// have been identified as a symlink (FAT32 has none and returns EOPNOTSUPP).
pub fn read_link(mount: u8, id: u64, out: &mut [u8]) -> Result<usize, Error> {
    let _g = MOUNT_LOCK.lock();
    unsafe {
        let m = mnt_get(mount as usize).ok_or(Error::NotMounted)?;
        if !m.used || m.kind == FsKind::Mem {
            return Err(Error::NotMounted);
        }
        match &mut m.fs {
            FsImpl::Ffs2(fs) => {
                let st = fs.stat(id)?;
                if st.mode & 0o170000 != 0o120000 {
                    return Err(Error::Invalid);
                }
                fs.read_at(id, 0, out)
            }
            FsImpl::Ext(fs) => {
                let st = fs.stat(ext4_id(id)?)?;
                if !st.is_symlink() {
                    return Err(Error::Invalid);
                }
                fs.read_link(ext4_id(id)?, out).map_err(Error::from)
            }
            FsImpl::Fat(_) | FsImpl::Exfat(_) | FsImpl::Nt(_) => Err(Error::Unsupported),
            FsImpl::None => Err(Error::NotMounted),
        }
    }
}

pub fn write_file(mount: u8, id: u64, data: &[u8]) -> Result<(), Error> {
    let _g = MOUNT_LOCK.lock();
    unsafe {
        let m = mnt_get(mount as usize).ok_or(Error::NotMounted)?;
        if !m.used || m.kind == FsKind::Mem {
            return Err(Error::NotMounted);
        }
        if !m.rw {
            return Err(Error::ReadOnly);
        }
        match &mut m.fs {
            FsImpl::Fat(fs) => {
                fs.write_file(from_fat_id(id), data).map_err(Error::from)?;
                fs.sync().map_err(Error::from)?;
            }
            FsImpl::Ffs2(fs) => {
                // VFS `write_file` replaces the file content at offset 0.
                fs.replace_file(id, data)?;
            }
            FsImpl::Ext(fs) => {
                fs.truncate(ext4_id(id)?, 0)?;
                fs.write_at(ext4_id(id)?, 0, data)?;
            }
            FsImpl::Exfat(fs) => {
                fs.truncate_to(from_exfat_id(id), 0).map_err(Error::from)?;
                fs.write_at(from_exfat_id(id), 0, data)
                    .map_err(Error::from)?;
                fs.sync().map_err(Error::from)?;
            }
            FsImpl::Nt(_) => return Err(Error::ReadOnly),
            FsImpl::None => return Err(Error::NotMounted),
        }
        Ok(())
    }
}

/// True when the mount has a native partial-write primitive.  FFS2 and the
/// whole FAT family do; the VFS uses it directly instead of the bounded
/// read-modify-replace fallback.
pub fn supports_write_at(mount: u8) -> bool {
    let _g = MOUNT_LOCK.lock();
    unsafe {
        match mnt_get(mount as usize) {
            Some(m) if m.used => matches!(
                m.fs,
                FsImpl::Ffs2(_) | FsImpl::Ext(_) | FsImpl::Fat(_) | FsImpl::Exfat(_)
            ),
            _ => false,
        }
    }
}

/// Write at an arbitrary file offset, preserving bytes outside `data`.
pub fn write_file_at(mount: u8, id: u64, offset: u64, data: &[u8]) -> Result<(), Error> {
    let _g = MOUNT_LOCK.lock();
    unsafe {
        let m = mnt_get(mount as usize).ok_or(Error::NotMounted)?;
        if !m.used || m.kind == FsKind::Mem {
            return Err(Error::NotMounted);
        }
        if !m.rw {
            return Err(Error::ReadOnly);
        }
        match &mut m.fs {
            FsImpl::Ffs2(fs) => fs.write_at(id, offset, data)?,
            FsImpl::Ext(fs) => fs
                .write_at(ext4_id(id)?, offset, data)
                .map(|_| ())
                .map_err(Error::from)?,
            FsImpl::Fat(fs) => {
                fs.write_at(from_fat_id(id), offset, data)?;
                fs.sync()?;
            }
            FsImpl::Exfat(fs) => {
                fs.write_at(from_exfat_id(id), offset, data)
                    .map_err(Error::from)?;
                fs.sync().map_err(Error::from)?;
            }
            FsImpl::Nt(_) => return Err(Error::ReadOnly),
            FsImpl::None => return Err(Error::NotMounted),
        }
        Ok(())
    }
}

/// True when the live mount is a writable FerrumFS2 volume.  `swapon` accepts
/// only an FFS2 file because the swap block map is built from its extents.
pub fn is_ffs2(mount: u8) -> bool {
    let _g = MOUNT_LOCK.lock();
    unsafe {
        match mnt_get(mount as usize) {
            Some(m) if m.used => matches!(m.fs, FsImpl::Ffs2(_)),
            _ => false,
        }
    }
}

/// Reserve a swap file's blocks and return the backing volume plus its
/// `(logical, physical, length)` runs.  The mount lock is held for the single
/// FFS2 transaction and released before any swap I/O starts.
pub fn swap_prepare_file(
    mount: u8,
    id: u64,
    blocks: u64,
) -> Result<(u8, alloc::vec::Vec<(u64, u64, u32)>), Error> {
    let _g = MOUNT_LOCK.lock();
    unsafe {
        let m = mnt_get(mount as usize).ok_or(Error::NotMounted)?;
        if !m.used || m.kind != FsKind::FerrumFs2 {
            return Err(Error::NotMounted);
        }
        if !m.rw {
            return Err(Error::ReadOnly);
        }
        let volume = block::find_volume(m.dev, m.start_lba, m.sectors)
            .ok_or(Error::NoDevice)?;
        let runs = match &mut m.fs {
            FsImpl::Ffs2(fs) => {
                fs.swap_prepare(id, blocks)?;
                fs.swap_runs(id, blocks)?
            }
            _ => return Err(Error::NotMounted),
        };
        Ok((volume as u8, runs))
    }
}

/// Persist one FFS2 quota record.  `kind` is 0 user, 1 group, 2 project (the
/// on-disk quota type byte).  Only FFS2 has quotas.
pub fn ffs2_quota_set(
    mount: u8,
    kind: u8,
    id: u64,
    soft_bytes: u64,
    hard_bytes: u64,
    soft_inodes: u64,
    hard_inodes: u64,
) -> Result<(), Error> {
    let quota_type = ffs2_core::quota::QuotaType::from_u8(kind).ok_or(Error::Invalid)?;
    let subject = ffs2_core::quota::QuotaSubject::new(quota_type, id);
    let _g = MOUNT_LOCK.lock();
    unsafe {
        let m = mnt_get(mount as usize).ok_or(Error::NotMounted)?;
        if !m.used || m.kind != FsKind::FerrumFs2 {
            return Err(Error::NotMounted);
        }
        if !m.rw {
            return Err(Error::ReadOnly);
        }
        match &mut m.fs {
            FsImpl::Ffs2(fs) => fs.quota_set(subject, soft_bytes, hard_bytes, soft_inodes, hard_inodes),
            _ => Err(Error::NotMounted),
        }
    }
}

pub fn ffs2_quota_remove(mount: u8, kind: u8, id: u64) -> Result<(), Error> {
    let quota_type = ffs2_core::quota::QuotaType::from_u8(kind).ok_or(Error::Invalid)?;
    let subject = ffs2_core::quota::QuotaSubject::new(quota_type, id);
    let _g = MOUNT_LOCK.lock();
    unsafe {
        let m = mnt_get(mount as usize).ok_or(Error::NotMounted)?;
        if !m.used || m.kind != FsKind::FerrumFs2 {
            return Err(Error::NotMounted);
        }
        if !m.rw {
            return Err(Error::ReadOnly);
        }
        match &mut m.fs {
            FsImpl::Ffs2(fs) => fs.quota_remove(subject),
            _ => Err(Error::NotMounted),
        }
    }
}

/// Recompute every FFS2 quota record's usage from the inode tree.
pub fn ffs2_quota_sync(mount: u8) -> Result<usize, Error> {
    let _g = MOUNT_LOCK.lock();
    unsafe {
        let m = mnt_get(mount as usize).ok_or(Error::NotMounted)?;
        if !m.used || m.kind != FsKind::FerrumFs2 {
            return Err(Error::NotMounted);
        }
        if !m.rw {
            return Err(Error::ReadOnly);
        }
        match &mut m.fs {
            FsImpl::Ffs2(fs) => fs.quota_sync(),
            _ => Err(Error::NotMounted),
        }
    }
}

/// List FFS2 quota records as `(kind, id, record, used_blocks, used_inodes)`.
pub fn ffs2_quota_list<F>(mount: u8, mut f: F) -> Result<usize, Error>
where
    F: FnMut(u8, u64, ffs2_core::quota::QuotaRecord, u64, u64),
{
    let _g = MOUNT_LOCK.lock();
    unsafe {
        let m = mnt_get(mount as usize).ok_or(Error::NotMounted)?;
        if !m.used || m.kind != FsKind::FerrumFs2 {
            return Err(Error::NotMounted);
        }
        let fs = match &m.fs {
            FsImpl::Ffs2(fs) => fs,
            _ => return Err(Error::NotMounted),
        };
        let mut count = 0usize;
        fs.quota_list(|subject, record| {
            let (blocks, inodes) = fs
                .quota_get(subject)
                .ok()
                .flatten()
                .map(|(_, b, i)| (b, i))
                .unwrap_or((0, 0));
            f(subject.quota_type.as_u8(), subject.id, record, blocks, inodes);
            count += 1;
        })?;
        Ok(count)
    }
}

/// Live quota usage for one subject `(kind, id)` in 4 KiB blocks and inodes.
pub fn ffs2_quota_usage(mount: u8, kind: u8, id: u64) -> Result<(u64, u64), Error> {
    let quota_type = ffs2_core::quota::QuotaType::from_u8(kind).ok_or(Error::Invalid)?;
    let subject = ffs2_core::quota::QuotaSubject::new(quota_type, id);
    let _g = MOUNT_LOCK.lock();
    unsafe {
        let m = mnt_get(mount as usize).ok_or(Error::NotMounted)?;
        if !m.used || m.kind != FsKind::FerrumFs2 {
            return Err(Error::NotMounted);
        }
        let fs = match &m.fs {
            FsImpl::Ffs2(fs) => fs,
            _ => return Err(Error::NotMounted),
        };
        fs.quota_get(subject)
            .map(|opt| opt.map(|(_, b, i)| (b, i)).unwrap_or((0, 0)))
    }
}

/// `fallocate` on FFS2: allocate unwritten extents (mode 0, or KEEP_SIZE when
/// the range is already inside the file) and grow the size when requested.
pub fn fallocate_file(mount: u8, id: u64, offset: u64, len: u64, keep_size: bool) -> Result<(), Error> {
    let _g = MOUNT_LOCK.lock();
    unsafe {
        let m = mnt_get(mount as usize).ok_or(Error::NotMounted)?;
        if !m.used || m.kind == FsKind::Mem {
            return Err(Error::NotMounted);
        }
        if !m.rw {
            return Err(Error::ReadOnly);
        }
        match &mut m.fs {
            FsImpl::Ffs2(fs) => {
                if keep_size {
                    let size = fs.stat(id)?.size;
                    let end = offset.checked_add(len).ok_or(Error::Invalid)?;
                    if end > size {
                        // Preallocate inside the file only; Linux KEEP_SIZE
                        // beyond EOF needs blocks that exist without a size,
                        // which the inode cannot express.
                        return Err(Error::Unsupported);
                    }
                }
                fs.fallocate(id, offset, len)
            }
            FsImpl::Ext(_) | FsImpl::Fat(_) | FsImpl::Exfat(_) => Err(Error::Unsupported),
            FsImpl::Nt(_) => Err(Error::ReadOnly),
            FsImpl::None => Err(Error::NotMounted),
        }
    }
}

/// `fallocate(PUNCH_HOLE|KEEP_SIZE)`: zero a range and release its blocks.
pub fn punch_hole_file(mount: u8, id: u64, offset: u64, len: u64) -> Result<(), Error> {
    let _g = MOUNT_LOCK.lock();
    unsafe {
        let m = mnt_get(mount as usize).ok_or(Error::NotMounted)?;
        if !m.used || m.kind == FsKind::Mem {
            return Err(Error::NotMounted);
        }
        if !m.rw {
            return Err(Error::ReadOnly);
        }
        match &mut m.fs {
            FsImpl::Ffs2(fs) => fs.punch_hole(id, offset, len),
            FsImpl::Ext(_) | FsImpl::Fat(_) | FsImpl::Exfat(_) => Err(Error::Unsupported),
            FsImpl::Nt(_) => Err(Error::ReadOnly),
            FsImpl::None => Err(Error::NotMounted),
        }
    }
}

pub fn truncate_file(mount: u8, id: u64, size: u64) -> Result<(), Error> {
    let _g = MOUNT_LOCK.lock();
    unsafe {
        let m = mnt_get(mount as usize).ok_or(Error::NotMounted)?;
        if !m.used || m.kind == FsKind::Mem {
            return Err(Error::NotMounted);
        }
        if !m.rw {
            return Err(Error::ReadOnly);
        }
        match &mut m.fs {
            FsImpl::Ffs2(fs) => fs.truncate(id, size)?,
            FsImpl::Ext(fs) => fs.truncate(ext4_id(id)?, size).map_err(Error::from)?,
            FsImpl::Fat(fs) => {
                fs.truncate_to(from_fat_id(id), size)?;
                fs.sync()?;
            }
            FsImpl::Exfat(fs) => {
                fs.truncate_to(from_exfat_id(id), size)
                    .map_err(Error::from)?;
                fs.sync().map_err(Error::from)?;
            }
            FsImpl::Nt(_) => return Err(Error::ReadOnly),
            FsImpl::None => return Err(Error::NotMounted),
        }
        Ok(())
    }
}

/// `(generation, sequence, total_blocks, free_blocks, dirty, pending_free)`.
pub fn ffs2_status(mount: u8) -> Option<(u64, u64, u64, u64, u64, u64)> {
    let _g = MOUNT_LOCK.lock();
    unsafe {
        let m = mnt_get(mount as usize).filter(|m| m.used)?;
        match &m.fs {
            FsImpl::Ffs2(fs) => Some(fs.statfs()),
            _ => None,
        }
    }
}

pub fn ffs2_snapshot_create(mount: u8, label: &[u8]) -> Result<(u64, u64), Error> {
    let _g = MOUNT_LOCK.lock();
    unsafe {
        let m = mnt_get(mount as usize).ok_or(Error::NotMounted)?;
        if !m.used || m.kind == FsKind::Mem {
            return Err(Error::NotMounted);
        }
        if !m.rw {
            return Err(Error::ReadOnly);
        }
        match &mut m.fs {
            FsImpl::Ffs2(fs) => {
                let rec = fs.snapshot_create(label)?;
                Ok((rec.id, rec.generation))
            }
            _ => Err(Error::Unsupported),
        }
    }
}

pub fn ffs2_snapshot_delete(mount: u8, label: &[u8]) -> Result<u64, Error> {
    let _g = MOUNT_LOCK.lock();
    unsafe {
        let m = mnt_get(mount as usize).ok_or(Error::NotMounted)?;
        if !m.used || m.kind == FsKind::Mem {
            return Err(Error::NotMounted);
        }
        if !m.rw {
            return Err(Error::ReadOnly);
        }
        // A mounted snapshot view still reads the captured blocks; deleting it
        // would sweep them.  Require the view to be detached first.
        for i in 1..MAX_MOUNTS {
            let other = &*mnt_get(i).unwrap();
            if other.used
                && other.snapshot_len as usize == label.len()
                && &other.snapshot[..label.len()] == label
            {
                return Err(Error::Busy);
            }
        }
        match &mut mnt_at![mount as usize].fs {
            FsImpl::Ffs2(fs) => fs.snapshot_delete(label),
            _ => Err(Error::Unsupported),
        }
    }
}

pub fn ffs2_snapshot_list<F>(mount: u8, f: &mut F) -> Result<usize, Error>
where
    F: FnMut(&SnapshotRecord) -> Result<(), Error>,
{
    let _g = MOUNT_LOCK.lock();
    unsafe {
        let m = mnt_get(mount as usize).ok_or(Error::NotMounted)?;
        if !m.used || m.kind == FsKind::Mem {
            return Err(Error::NotMounted);
        }
        match &mut m.fs {
            FsImpl::Ffs2(fs) => fs.snapshot_list(f),
            _ => Err(Error::Unsupported),
        }
    }
}

pub fn create_entry(
    mount: u8,
    parent: u64,
    name: &[u8],
    is_dir: bool,
    mode: u16,
    uid: u32,
    gid: u32,
) -> Result<u64, Error> {
    let _g = MOUNT_LOCK.lock();
    unsafe {
        let m = mnt_get(mount as usize).ok_or(Error::NotMounted)?;
        if !m.used || m.kind == FsKind::Mem {
            return Err(Error::NotMounted);
        }
        if !m.rw {
            return Err(Error::ReadOnly);
        }
        match &mut m.fs {
            FsImpl::Fat(fs) => {
                // FAT32 has no on-disk owner/mode fields.  The VFS node keeps
                // the requested metadata for the lifetime of the mount and
                // reports its 0755/0644 defaults again after a remount.
                let id = if is_dir {
                    fs.create_dir(from_fat_id(parent), name).map_err(Error::from)?
                } else {
                    fs.create_file(from_fat_id(parent), name).map_err(Error::from)?
                };
                fs.sync().map_err(Error::from)?;
                Ok(fat_id(id))
            }
            FsImpl::Ffs2(fs) => fs.create_entry(parent, name, is_dir, mode as u32, uid, gid),
            FsImpl::Ext(fs) => {
                let id = fs
                    .create(ext4_id(parent)?, name, is_dir, mode, uid, gid)
                    .map_err(Error::from)?;
                Ok(id.0 as u64)
            }
            FsImpl::Exfat(fs) => {
                let id = if is_dir {
                    fs.create_dir(from_exfat_id(parent), name)
                } else {
                    fs.create_file(from_exfat_id(parent), name)
                }
                .map_err(Error::from)?;
                fs.sync().map_err(Error::from)?;
                Ok(exfat_id(id))
            }
            FsImpl::Nt(_) => Err(Error::ReadOnly),
            FsImpl::None => Err(Error::NotMounted),
        }
    }
}

/// Create a symbolic link on a mounted filesystem.  FAT32 has no symlink
/// representation and returns `EOPNOTSUPP`; the caller's parent directory
/// permissions and existence checks have already run in the VFS.
pub fn create_symlink(
    mount: u8,
    parent: u64,
    name: &[u8],
    target: &[u8],
    mode: u16,
    uid: u32,
    gid: u32,
) -> Result<u64, Error> {
    let _g = MOUNT_LOCK.lock();
    unsafe {
        let m = mnt_get(mount as usize).ok_or(Error::NotMounted)?;
        if !m.used || m.kind == FsKind::Mem {
            return Err(Error::NotMounted);
        }
        if !m.rw {
            return Err(Error::ReadOnly);
        }
        match &mut m.fs {
            FsImpl::Ffs2(fs) => fs.symlink_entry(parent, name, target, mode as u32, uid, gid),
            FsImpl::Fat(_) => Err(Error::Unsupported),
            FsImpl::Exfat(_) => Err(Error::Unsupported),
            FsImpl::Ext(fs) => {
                let id = fs
                    .symlink(ext4_id(parent)?, name, target, uid, gid)
                    .map_err(Error::from)?;
                let _ = mode;
                Ok(id.0 as u64)
            }
            FsImpl::Nt(_) => Err(Error::ReadOnly),
            FsImpl::None => Err(Error::NotMounted),
        }
    }
}

/// Create a hard link to an existing non-directory inode.
pub fn hard_link(
    mount: u8,
    src_id: u64,
    dst_parent: u64,
    dst_name: &[u8],
) -> Result<(), Error> {
    let _g = MOUNT_LOCK.lock();
    unsafe {
        let m = mnt_get(mount as usize).ok_or(Error::NotMounted)?;
        if !m.used || m.kind == FsKind::Mem {
            return Err(Error::NotMounted);
        }
        if !m.rw {
            return Err(Error::ReadOnly);
        }
        match &mut m.fs {
            FsImpl::Ffs2(fs) => fs.link_inode(dst_parent, dst_name, src_id),
            FsImpl::Fat(_) => Err(Error::Unsupported),
            FsImpl::Exfat(_) => Err(Error::Unsupported),
            FsImpl::Ext(fs) => fs
                .link(ext4_id(dst_parent)?, dst_name, ext4_id(src_id)?)
                .map_err(Error::from),
            FsImpl::Nt(_) => Err(Error::ReadOnly),
            FsImpl::None => Err(Error::NotMounted),
        }
    }
}

/// Change mode/ownership through the mounted filesystem.  `mode` is the full
/// permission-bit field (07777); `uid`/`gid` are the resolved new owners.
pub fn set_meta(mount: u8, id: u64, mode: u16, uid: u32, gid: u32) -> Result<(), Error> {
    let _g = MOUNT_LOCK.lock();
    unsafe {
        let m = mnt_get(mount as usize).ok_or(Error::NotMounted)?;
        if !m.used || m.kind == FsKind::Mem {
            return Err(Error::NotMounted);
        }
        if !m.rw {
            return Err(Error::ReadOnly);
        }
        match &mut m.fs {
            FsImpl::Ffs2(fs) => fs.set_meta(id, mode as u32, uid, gid),
            FsImpl::Fat(_) => Err(Error::Unsupported),
            FsImpl::Exfat(_) => Err(Error::Unsupported),
            FsImpl::Ext(fs) => fs
                .set_meta(ext4_id(id)?, mode, uid, gid)
                .map_err(Error::from),
            FsImpl::Nt(_) => Err(Error::ReadOnly),
            FsImpl::None => Err(Error::NotMounted),
        }
    }
}

fn split_xattr_name(full: &[u8]) -> Result<(u8, &[u8]), Error> {
    ffs2_core::xattr::split_full_name(full).map_err(|_| Error::Invalid)
}

/// Read one xattr. The return value is the full value length; `out` receives
/// as much as fits. `None` means the name is absent.
pub fn xattr_get(
    mount: u8,
    id: u64,
    full_name: &[u8],
    out: &mut [u8],
) -> Result<Option<usize>, Error> {
    let (namespace, name) = split_xattr_name(full_name)?;
    let _g = MOUNT_LOCK.lock();
    unsafe {
        let m = mnt_get(mount as usize).ok_or(Error::NotMounted)?;
        if !m.used || m.kind == FsKind::Mem {
            return Err(Error::NotMounted);
        }
        match &mut m.fs {
            FsImpl::Ffs2(fs) => fs.xattr_get(id, namespace, name, out),
            FsImpl::Fat(_) => Err(Error::Unsupported),
            FsImpl::Exfat(_) => Err(Error::Unsupported),
            // ext2/3/4 xattrs live in inode/file-ACL blocks this driver does
            // not decode; reading them would be a guess, so report absent.
            // NTFS security descriptors are not mapped to xattrs either.
            FsImpl::Ext(_) | FsImpl::Nt(_) => Ok(None),
            FsImpl::None => Err(Error::NotMounted),
        }
    }
}

/// Iterate xattrs of one object. The callback sees the full `namespace.name`
/// spelling and the decoded value bytes; the return value is the item count.
pub fn xattr_list<F>(mount: u8, id: u64, f: &mut F) -> Result<usize, Error>
where
    F: FnMut(&[u8], &[u8]) -> Result<(), Error>,
{
    let _g = MOUNT_LOCK.lock();
    unsafe {
        let m = mnt_get(mount as usize).ok_or(Error::NotMounted)?;
        if !m.used || m.kind == FsKind::Mem {
            return Err(Error::NotMounted);
        }
        match &mut m.fs {
            FsImpl::Ffs2(fs) => {
                let mut full = [0u8; ffs2_core::xattr::XATTR_FULL_NAME_MAX];
                let mut err = None;
                let n = fs.xattr_list(id, &mut |namespace, name, value| {
                    let n = match ffs2_core::xattr::full_name(namespace, name, &mut full) {
                        Ok(n) => n,
                        Err(_) => {
                            err = Some(Error::Corrupt);
                            return Ok(());
                        }
                    };
                    if let Err(e) = f(&full[..n], value) {
                        err = Some(e);
                    }
                    Ok(())
                })?;
                if let Some(e) = err {
                    return Err(e);
                }
                Ok(n)
            }
            FsImpl::Fat(_) => Err(Error::Unsupported),
            FsImpl::Exfat(_) => Err(Error::Unsupported),
            FsImpl::Ext(_) | FsImpl::Nt(_) => Ok(0),
            FsImpl::None => Err(Error::NotMounted),
        }
    }
}

pub fn xattr_set(
    mount: u8,
    id: u64,
    full_name: &[u8],
    value: &[u8],
    flags: u32,
) -> Result<(), Error> {
    if flags & !(1 | 2) != 0 {
        return Err(Error::Invalid);
    }
    let (namespace, name) = split_xattr_name(full_name)?;
    let _g = MOUNT_LOCK.lock();
    unsafe {
        let m = mnt_get(mount as usize).ok_or(Error::NotMounted)?;
        if !m.used || m.kind == FsKind::Mem {
            return Err(Error::NotMounted);
        }
        if !m.rw {
            return Err(Error::ReadOnly);
        }
        match &mut m.fs {
            FsImpl::Ffs2(fs) => fs.xattr_set(id, namespace, name, value, flags),
            // ext4 xattrs are stored in inode/file-ACL blocks this driver
            // does not encode; a setxattr must say so, not pretend.  NTFS has
            // no xattr mapping in this driver either.
            FsImpl::Fat(_) | FsImpl::Ext(_) | FsImpl::Exfat(_) | FsImpl::Nt(_) => Err(Error::Unsupported),
            FsImpl::None => Err(Error::NotMounted),
        }
    }
}

pub fn xattr_remove(mount: u8, id: u64, full_name: &[u8]) -> Result<(), Error> {
    let (namespace, name) = split_xattr_name(full_name)?;
    let _g = MOUNT_LOCK.lock();
    unsafe {
        let m = mnt_get(mount as usize).ok_or(Error::NotMounted)?;
        if !m.used || m.kind == FsKind::Mem {
            return Err(Error::NotMounted);
        }
        if !m.rw {
            return Err(Error::ReadOnly);
        }
        match &mut m.fs {
            FsImpl::Ffs2(fs) => fs.xattr_remove(id, namespace, name),
            FsImpl::Fat(_) | FsImpl::Ext(_) | FsImpl::Exfat(_) | FsImpl::Nt(_) => Err(Error::Unsupported),
            FsImpl::None => Err(Error::NotMounted),
        }
    }
}

/// Update access/modification timestamps on a mounted object.  `atime` and
/// `mtime` are resolved by the driver with the current wall clock.  Drivers
/// that cannot persist a field still accept the call and document the lossy
/// mapping in [`stat`]:
///
/// * FFS2 stores all three (plus btime, which POSIX `utimensat` cannot set);
///   the change is one COW metadata transaction.
/// * FAT32 stores only the DOS write time, at two-second UTC resolution.
pub fn set_times(
    mount: u8,
    id: u64,
    atime: TimeSpec,
    mtime: TimeSpec,
) -> Result<(), Error> {
    let _g = MOUNT_LOCK.lock();
    unsafe {
        let m = mnt_get(mount as usize).ok_or(Error::NotMounted)?;
        if !m.used || m.kind == FsKind::Mem {
            return Err(Error::NotMounted);
        }
        if !m.rw {
            return Err(Error::ReadOnly);
        }
        let now = crate::rtc::unix_seconds();
        match &mut m.fs {
            FsImpl::Ffs2(fs) => {
                let a = atime.resolve(now).map(secs_to_ns);
                let mt = mtime.resolve(now).map(secs_to_ns);
                fs.set_times(id, a, mt)
            }
            FsImpl::Fat(fs) => {
                if let Some(secs) = mtime.resolve(now) {
                    fs.set_times(from_fat_id(id), secs).map_err(Error::from)?;
                    fs.sync().map_err(Error::from)?;
                }
                // FAT32 has no atime/ctime fields.
                Ok(())
            }
            FsImpl::Ext(fs) => {
                let a = atime.resolve(now).map(|s| s.min(u32::MAX as u64) as u32);
                let mt = mtime.resolve(now).map(|s| s.min(u32::MAX as u64) as u32);
                fs.set_times(ext4_id(id)?, a, mt).map_err(Error::from)
            }
            FsImpl::Exfat(fs) => {
                fs.set_times(from_exfat_id(id), atime.resolve(now), mtime.resolve(now))
                    .map_err(Error::from)?;
                fs.sync().map_err(Error::from)
            }
            FsImpl::Nt(_) => Err(Error::ReadOnly),
            FsImpl::None => Err(Error::NotMounted),
        }
    }
}

pub fn remove_entry(mount: u8, parent: u64, name: &[u8]) -> Result<(), Error> {
    let _g = MOUNT_LOCK.lock();
    unsafe {
        let m = mnt_get(mount as usize).ok_or(Error::NotMounted)?;
        if !m.used || m.kind == FsKind::Mem {
            return Err(Error::NotMounted);
        }
        if !m.rw {
            return Err(Error::ReadOnly);
        }
        match &mut m.fs {
            FsImpl::Fat(fs) => {
                fs.unlink(from_fat_id(parent), name).map_err(Error::from)?;
                fs.sync().map_err(Error::from)?;
            }
            FsImpl::Ffs2(fs) => fs.remove_entry(parent, name)?,
            FsImpl::Exfat(fs) => {
                fs.unlink(from_exfat_id(parent), name)
                    .map_err(Error::from)?;
                fs.sync().map_err(Error::from)?;
            }
            FsImpl::Ext(fs) => {
                // The VFS uses one remove entry point for both unlink(2) and
                // rmdir(2); the ext4 driver picks the right operation from the
                // target inode's type.
                let parent = ext4_id(parent)?;
                match fs.lookup(parent, name).map_err(Error::from)? {
                    Some(e) if e.is_dir() => {
                        fs.rmdir(parent, name).map_err(Error::from)?
                    }
                    Some(_) => fs.unlink(parent, name).map_err(Error::from)?,
                    None => return Err(Error::NotFound),
                }
            }
            FsImpl::Nt(_) => return Err(Error::ReadOnly),
            FsImpl::None => return Err(Error::NotMounted),
        }
        Ok(())
    }
}

/// Rename an entry.  Returns the entry's new filesystem id when the rename
/// moved it (FAT names the entry by its directory slot, so a longer name can
/// relocate it); the VFS must re-key its node.  `None` means the id is
/// unchanged.
pub fn rename(
    mount: u8,
    src_parent: u64,
    src_name: &[u8],
    dst_parent: u64,
    dst_name: &[u8],
) -> Result<Option<u64>, Error> {
    let _g = MOUNT_LOCK.lock();
    unsafe {
        let m = mnt_get(mount as usize).ok_or(Error::NotMounted)?;
        if !m.used || m.kind == FsKind::Mem {
            return Err(Error::NotMounted);
        }
        if !m.rw {
            return Err(Error::ReadOnly);
        }
        match &mut m.fs {
            FsImpl::Fat(fs) => {
                let id = fs
                    .rename(
                        from_fat_id(src_parent),
                        src_name,
                        from_fat_id(dst_parent),
                        dst_name,
                    )
                    .map_err(Error::from)?;
                fs.sync().map_err(Error::from)?;
                return Ok(Some(fat_id(id)));
            }
            FsImpl::Ffs2(fs) => {
                fs.rename(src_parent, src_name, dst_parent, dst_name)?;
            }
            FsImpl::Ext(fs) => fs
                .rename(
                    ext4_id(src_parent)?,
                    src_name,
                    ext4_id(dst_parent)?,
                    dst_name,
                )
                .map_err(Error::from)?,
            FsImpl::Exfat(fs) => {
                fs.rename(
                    from_exfat_id(src_parent),
                    src_name,
                    from_exfat_id(dst_parent),
                    dst_name,
                )
                .map_err(Error::from)?;
                fs.sync().map_err(Error::from)?;
            }
            FsImpl::Nt(_) => return Err(Error::ReadOnly),
            FsImpl::None => return Err(Error::NotMounted),
        }
        Ok(None)
    }
}

pub fn list<F>(mount: u8, dir: u64, mut cb: F) -> Result<(), Error>
where
    F: FnMut(&EntryInfo),
{
    let _g = MOUNT_LOCK.lock();
    unsafe {
        let m = mnt_get(mount as usize).ok_or(Error::NotMounted)?;
        if !m.used || m.kind == FsKind::Mem {
            return Err(Error::NotMounted);
        }
        match &mut m.fs {
            FsImpl::Fat(fs) => {
                fs.list(from_fat_id(dir), |e| {
                    if e.name_bytes() == b"." || e.name_bytes() == b".." {
                        return;
                    }
                    let info = fill_entry_fat(e);
                    cb(&info);
                })
                .map_err(Error::from)
            }
            FsImpl::Ffs2(fs) => {
                let mut items: alloc::vec::Vec<(u64, [u8; NAME_BUF], u16, u8)> =
                    alloc::vec::Vec::new();
                fs.readdir(dir, &mut |ino, name, file_type| {
                    if name == b"." || name == b".." {
                        return;
                    }
                    let n = name.len().min(NAME_BUF);
                    let mut arr = [0u8; NAME_BUF];
                    arr[..n].copy_from_slice(&name[..n]);
                    items.push((ino, arr, n as u16, file_type));
                })?;
                for (ino, arr, n, file_type) in items {
                    // A direct readdir consumer wants the size too; the
                    // writer owns the inode, so this is a map lookup rather
                    // than a second device read.
                    let size = fs.stat(ino).map(|st| st.size).unwrap_or(0);
                    let mut info = EntryInfo {
                        id: ino,
                        name: arr,
                        name_len: n,
                        is_dir: file_type == crate::ffs2::DT_DIR,
                        size,
                        mtime: 0,
                        mode: entry_type_mode(file_type),
                        uid: 0,
                        gid: 0,
                    };
                    cb(&info);
                }
                Ok(())
            }
            FsImpl::Ext(fs) => fs
                .list(ext4_id(dir)?, |e| cb(&fill_entry_ext(e)))
                .map_err(Error::from),
            FsImpl::Exfat(fs) => {
                let mut err = None;
                fs.list(from_exfat_id(dir), |e| {
                    match fill_entry_exfat(e) {
                        Ok(info) => cb(&info),
                        // A UTF-8 encoding longer than the VFS name buffer is
                        // skipped and reported, never truncated to a name that
                        // could then be opened as a different file.
                        Err(x) => err = Some(x),
                    }
                })
                .map_err(Error::from)?;
                match err {
                    Some(x) => Err(x),
                    None => Ok(()),
                }
            }
            FsImpl::Nt(fs) => fs
                .list(dir, &mut |e| cb(&fill_entry_ntfs(e)))
                .map_err(Error::from),
            FsImpl::None => Err(Error::NotMounted),
        }
    }
}

pub fn dir_is_empty(mount: u8, dir: u64) -> Result<bool, Error> {
    let _g = MOUNT_LOCK.lock();
    unsafe {
        let m = mnt_get(mount as usize).ok_or(Error::NotMounted)?;
        if !m.used || m.kind == FsKind::Mem {
            return Err(Error::NotMounted);
        }
        match &mut m.fs {
            FsImpl::Fat(fs) => fs.dir_is_empty(from_fat_id(dir)).map_err(Error::from),
            FsImpl::Ffs2(fs) => fs.dir_is_empty(dir),
            FsImpl::Ext(fs) => fs.dir_is_empty(ext4_id(dir)?).map_err(Error::from),
            FsImpl::Exfat(fs) => fs
                .dir_is_empty(from_exfat_id(dir))
                .map_err(Error::from),
            FsImpl::Nt(fs) => fs.dir_is_empty(dir).map_err(Error::from),
            FsImpl::None => Err(Error::NotMounted),
        }
    }
}

pub fn sync(mount: u8) -> Result<(), Error> {
    let _g = MOUNT_LOCK.lock();
    unsafe {
        let m = mnt_get(mount as usize).ok_or(Error::NotMounted)?;
        if !m.used || m.kind == FsKind::Mem {
            return Err(Error::NotMounted);
        }
        if !m.rw {
            return Ok(());
        }
        match &mut m.fs {
            FsImpl::Fat(fs) => fs.sync().map_err(Error::from),
            FsImpl::Ffs2(fs) => fs.sync(),
            FsImpl::Ext(fs) => fs.sync().map_err(Error::from),
            FsImpl::Exfat(fs) => fs.sync().map_err(Error::from),
            // Read-only NTFS has nothing to flush; the `!m.rw` early return
            // above already handles every accepted NTFS mount.
            FsImpl::Nt(_) => Ok(()),
            FsImpl::None => Err(Error::NotMounted),
        }
    }
}

pub fn free_inodes(mount: u8) -> Option<(u32, u32)> {
    let _g = MOUNT_LOCK.lock();
    unsafe {
        let m = mnt_get(mount as usize).filter(|m| m.used)?;
        match &m.fs {
            FsImpl::Ext(fs) => Some((fs.inodes_count(), fs.free_inodes() as u32)),
            _ => None,
        }
    }
}

pub fn volume_of_mount(mount: u8) -> Option<(u8, u64, u64)> {
    let _g = MOUNT_LOCK.lock();
    unsafe {
        mnt_get(mount as usize)
            .filter(|m| m.used && m.kind != FsKind::Mem)
            .map(|m| (m.dev, m.start_lba, m.sectors))
    }
}

/// True when any VFS mount is backed by block device `dev`.  USB hotplug uses
/// this to refuse a physical removal of mounted storage (EBUSY); the caller
/// keeps the block registration and marks the device offline.
pub fn device_in_use(dev: u8) -> bool {
    let _g = MOUNT_LOCK.lock();
    unsafe {
        for i in 1..MAX_MOUNTS {
            let m = &*mnt_get(i).unwrap();
            if m.used && m.kind != FsKind::Mem && m.dev == dev {
                return true;
            }
        }
    }
    false
}

/// Find the first volume with the given MBR type.  Used for boot auto-mounts.
pub fn find_typed_volume(ty: u8) -> Option<usize> {
    for i in 0..block::volume_count() {
        if let Some(v) = block::volume(i) {
            if v.ty == ty {
                return Some(i);
            }
        }
    }
    None
}
