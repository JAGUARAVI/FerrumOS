//! VFS mount table and filesystem-instance dispatch.
//!
//! A [`Mount`] owns exactly one filesystem instance: a FerrumFS or FAT32
//! driver over a [`VolumeDevice`], or the in-memory root.  Mount points are
//! absolute, normalized paths and path resolution picks the longest matching
//! prefix.  The table is deliberately fixed-size (no allocation during mount),
//! and every entry records source device, read/write state, reference count
//! and the directory node that hosts it so `umount` can restore that node.

use crate::block::{self, VolumeDevice};
use crate::fat32::{self, Fat32, FileId};
use crate::ferrumfs::{self, Fs, FsError, Stat as FerrumStat};
use crate::ffs2::Fs2;
use crate::sync::IrqSpinLock;
use core::sync::atomic::{AtomicU32, Ordering};
use ffs2_core::snapshot::SnapshotRecord;

pub const MAX_MOUNTS: usize = 8;
pub const MOUNT_PATH_MAX: usize = 96;
pub const MOUNT_SOURCE_MAX: usize = 24;
pub const NAME_BUF: usize = 255;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FsKind {
    Mem,
    FerrumFs,
    Fat32,
    FerrumFs2,
    Devtmpfs,
}

impl FsKind {
    pub fn name(self) -> &'static str {
        match self {
            FsKind::Mem => "memfs",
            FsKind::FerrumFs => "ferrumfs",
            FsKind::Fat32 => "fat32",
            FsKind::FerrumFs2 => "ferrumfs2",
            FsKind::Devtmpfs => "devtmpfs",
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
    }
}

impl From<FsError> for Error {
    fn from(e: FsError) -> Self {
        match e {
            FsError::Io => Error::Io,
            FsError::BadMagic
            | FsError::UnsupportedVersion
            | FsError::InvalidSuperblock
            | FsError::Corrupt => Error::Corrupt,
            FsError::NotFound => Error::NotFound,
            FsError::NotDirectory => Error::NotDirectory,
            FsError::IsDirectory => Error::IsDirectory,
            FsError::Exists => Error::Exists,
            FsError::NoSpace => Error::NoSpace,
            FsError::NameTooLong => Error::NameTooLong,
            FsError::InvalidName => Error::InvalidName,
            FsError::DirectoryNotEmpty => Error::NotEmpty,
            FsError::TooLarge => Error::TooLarge,
            FsError::TooDeep => Error::Invalid,
            FsError::ReadOnly => Error::ReadOnly,
        }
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

#[derive(Clone, Copy)]
pub struct StatInfo {
    pub id: u64,
    pub is_dir: bool,
    pub size: u64,
    /// Seconds since the Unix epoch.  A filesystem that stores fewer than
    /// three timestamps repeats the one it has (see the per-driver mapping in
    /// `stat` below); devtmpfs reports zero.
    pub atime: u64,
    pub mtime: u64,
    pub ctime: u64,
    pub mode: u16,
    pub uid: u32,
    pub gid: u32,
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
/// FerrumFS1 and FFS2 directory codecs (1 = regular, 2 = directory,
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
            FsKind::FerrumFs => 0x4645_524d, // "FERM"
            FsKind::Fat32 => 0x0000_4d44,    // MSDOS_SUPER_MAGIC
            FsKind::FerrumFs2 => 0x4646_5332, // "FFS2"
            FsKind::Devtmpfs => 0x6465_7674,  // "devt"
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
    pub refs: u32,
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
    Ferrum(Fs<VolumeDevice>),
    Fat(Fat32),
    Ffs2(Fs2),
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
    dev: u8,
    start_lba: u64,
    sectors: u64,
    refs: u32,
    host_mount: u8,
    host_file: u64,
    root_node: u16,
    root_id: u64,
    /// Monotonic identity for this mount-table slot use.  The file page cache
    /// keys pages by `(mount_id, generation, file_id, page)`, so an unmounted
    /// and re-used slot can never serve another filesystem's stale pages.
    generation: u32,
    fs: FsImpl,
}

impl Mount {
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
            dev: 0,
            start_lba: 0,
            sectors: 0,
            refs: 0,
            host_mount: 0,
            host_file: 0,
            root_node: u16::MAX,
            root_id: 0,
            generation: 0,
            fs: FsImpl::None,
        }
    }
}

static MOUNT_LOCK: IrqSpinLock = IrqSpinLock::new();
/// Never returns 0, which marks an unused `Mount` slot.
static NEXT_GENERATION: AtomicU32 = AtomicU32::new(1);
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
        mnt_at![0].root_node = 0;
        mnt_at![0].root_id = 0;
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
    detect_kind(volume)
}

fn detect_kind(volume: usize) -> Option<FsKind> {
    let v = block::volume(volume)?;
    let dev = block::device(v.dev as usize)?;
    let ss = dev.sector_size as usize;
    if !block::valid_sector_size(ss) {
        return None;
    }
    let mut b = [0u8; block::MAX_SECTOR_SIZE];
    if block::read_sectors(volume, 0, 1, &mut b[..ss]).is_err() {
        return None;
    }
    if &b[0..8] == b"FERRFS01" {
        return Some(FsKind::FerrumFs);
    }
    // FerrumFS2 starts every volume with a 4 KiB superblock slot; the magic is
    // at byte 0, so the first logical sector is enough to probe it.
    if &b[0..8] == b"FFS2\r\n\0\0" {
        return Some(FsKind::FerrumFs2);
    }
    if b[510] == 0x55 && b[511] == 0xAA {
        let bps = u16::from_le_bytes([b[0x0B], b[0x0C]]);
        let spc = b[0x0D];
        let fat32 = u32::from_le_bytes([b[0x24], b[0x25], b[0x26], b[0x27]]);
        let root = u32::from_le_bytes([b[0x2C], b[0x2D], b[0x2E], b[0x2F]]);
        if bps as usize == ss && spc != 0 && spc & (spc - 1) == 0 && fat32 != 0 && root >= 2 {
            return Some(FsKind::Fat32);
        }
    }
    // ext2 magic lives at byte 1024 + 0x38.  The read-only driver is not
    // present in this build, so an ext2 volume is reported as unsupported
    // rather than misidentified as something else.
    let mut sb = [0u8; 4];
    if block::read_bytes(volume, 1024 + 0x38, &mut sb).is_ok() {
        if u16::from_le_bytes([sb[0], sb[1]]) == 0xEF53 {
            return None;
        }
    }
    None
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
    let fs_kind = match kind {
        Some(k) => {
            if k == FsKind::Mem || k == FsKind::Devtmpfs {
                return Err(Error::Invalid);
            }
            k
        }
        None => detect_kind(volume).ok_or(Error::Unsupported)?,
    };
    if fs_kind == FsKind::FerrumFs {
        // FerrumFS1 stores block numbers as eight 512-byte sectors and its
        // superblock has no logical-sector-size field.  Mounting a 4Kn volume
        // would address the wrong bytes, so refuse it explicitly.
        if devinfo.sector_size != 512 {
            crate::kprintln!(
                "mount: FerrumFS1 requires 512-byte logical sectors; {} reports {}-byte sectors (4Kn), refusing",
                devinfo.name_str(),
                devinfo.sector_size
            );
            return Err(Error::Unsupported);
        }
    }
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
    // The mount table records the requested mode.  A filesystem that cannot
    // support it fails the mount instead of silently downgrading; reads still
    // work through a separate read-only mount.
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
        let (fs, root_id) = match fs_kind {
            FsKind::FerrumFs => {
                let mut fs = Fs::mount(dev).map_err(Error::from)?;
                fs.set_time(crate::rtc::unix_seconds());
                let root = fs.root_ino() as u64;
                (FsImpl::Ferrum(fs), root)
            }
            FsKind::Fat32 => {
                let mut fs = Fat32::mount(dev).map_err(Error::from)?;
                if let Some((y, mo, d, h, mi, s)) = now_datetime() {
                    fs.set_datetime(y, mo, d, h, mi, s);
                }
                let root = fat_id(fs.root_id());
                (FsImpl::Fat(fs), root)
            }
            FsKind::FerrumFs2 => {
                let fs = match snapshot {
                    Some(name) => Fs2::mount_snapshot(dev, name.as_bytes())?,
                    None => Fs2::mount(dev, effective_rw)?,
                };
                let root = fs.root_ino();
                (FsImpl::Ffs2(fs), root)
            }
            FsKind::Mem | FsKind::Devtmpfs => return Err(Error::Invalid),
        };
        let mut m = Mount::empty();
        m.used = true;
        m.kind = fs_kind;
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
        m.dev = vol.dev;
        m.start_lba = vol.start_lba;
        m.sectors = vol.sectors;
        m.host_mount = host_mount;
        m.host_file = host_file;
        m.root_node = u16::MAX;
        m.root_id = root_id;
        m.generation = next_generation();
        m.fs = fs;
        mnt_at![idx] = m;
        Ok((idx as u8, root_id))
    }
}

/// Register a synthetic, block-device-free filesystem instance (devtmpfs).
/// It appears in the mount table and `mount` output, but path matching skips
/// it: the nodes themselves live in the in-memory VFS tree and are never
/// dispatched through [`FsImpl`].
pub fn add_synthetic(
    point: &str,
    source: &str,
    kind: FsKind,
    root_node: u16,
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
        let mut m = Mount::empty();
        m.used = true;
        m.kind = kind;
        let pb = point.as_bytes();
        m.point[..pb.len()].copy_from_slice(pb);
        m.point_len = pb.len() as u8;
        let sb = source.as_bytes();
        let sl = sb.len().min(MOUNT_SOURCE_MAX);
        m.source[..sl].copy_from_slice(&sb[..sl]);
        m.source_len = sl as u8;
        m.rw = true;
        m.root_node = root_node;
        m.generation = next_generation();
        mnt_at![idx] = m;
        Ok(idx as u8)
    }
}

impl Mount {
    fn point_str_eq(&self, s: &str) -> bool {
        self.point_len as usize == s.len() && &self.point[..s.len()] == s.as_bytes()
    }
}

/// Attach the cached VFS node that represents a mount point.
pub fn set_root_node(mount: u8, node: u16) {
    let _g = MOUNT_LOCK.lock();
    unsafe {
        if let Some(m) = mnt_get(mount as usize) {
            if m.used && m.kind != FsKind::Mem {
                m.root_node = node;
            }
        }
    }
}

pub fn root_node(mount: u8) -> Option<u16> {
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
                    FsImpl::Ferrum(fs) => fs.sync().map_err(Error::from)?,
                    FsImpl::Fat(fs) => fs.sync().map_err(Error::from)?,
                    FsImpl::Ffs2(fs) => fs.sync()?,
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

pub fn summary(mount: u8) -> Option<Summary> {
    let _g = MOUNT_LOCK.lock();
    unsafe {
        let m = mnt_get(mount as usize).filter(|m| m.used)?;
        let (free_bytes, total_bytes) = match &m.fs {
            FsImpl::Ferrum(fs) => (
                fs.free_blocks() as u64 * ferrumfs::BLOCK_SIZE as u64,
                fs.total_blocks() as u64 * ferrumfs::BLOCK_SIZE as u64,
            ),
            FsImpl::Fat(fs) => (fs.free_bytes(), fs.total_bytes()),
            FsImpl::Ffs2(fs) => (
                fs.free_blocks() * fs.block_size(),
                fs.total_blocks() * fs.block_size(),
            ),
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
            refs: m.refs,
            free_bytes,
            total_bytes,
        })
    }
}

/// Filesystem-wide space/inode numbers for statfs/fstatfs.  `None` means the
/// mount index is not live.
pub fn statfs(mount: u8) -> Option<StatFs> {
    let _g = MOUNT_LOCK.lock();
    unsafe {
        let m = mnt_get(mount as usize).filter(|m| m.used)?;
        let (block_size, blocks, free_blocks) = match &m.fs {
            FsImpl::Ferrum(fs) => (
                ferrumfs::BLOCK_SIZE as u32,
                fs.total_blocks() as u64,
                fs.free_blocks() as u64,
            ),
            FsImpl::Fat(fs) => {
                let total = fs.total_bytes();
                let free = fs.free_bytes();
                (512u32, total / 512, free / 512)
            }
            FsImpl::Ffs2(fs) => {
                let bs = fs.block_size();
                (bs as u32, fs.total_blocks(), fs.free_blocks())
            }
            FsImpl::None => (4096u32, 0, 0),
        };
        let (files, free_files) = match &m.fs {
            FsImpl::Ferrum(fs) => (fs.inode_count() as u64, fs.free_inodes() as u64),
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
    unsafe {
        for i in 0..crate::vfs::MAX_NODES {
            if crate::vfs::node_used(i as u16) {
                used += 1;
            }
        }
    }
    // The VFS node table is the effective capacity of the in-memory tree.
    let total = crate::vfs::MAX_NODES as u64;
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
        match &mut m.fs {
            FsImpl::Ferrum(fs) => {
                let st: FerrumStat = fs.stat(id as u32).map_err(Error::from)?;
                Ok(StatInfo {
                    id,
                    is_dir: st.mode & ferrumfs::S_IFMT == ferrumfs::S_IFDIR,
                    size: st.size as u64,
                    // FerrumFS1 persists only mtime; report it for all three
                    // rather than inventing distinct values.
                    atime: st.mtime,
                    mtime: st.mtime,
                    ctime: st.mtime,
                    mode: st.mode,
                    uid: st.uid,
                    gid: st.gid,
                    blocks: st.blocks,
                    nlink: st.links.max(1) as u32,
                })
            }
            FsImpl::Fat(fs) => {
                let e = fs.stat(from_fat_id(id)).map_err(Error::from)?;
                let mtime = fat_datetime_secs(e.wdate, e.wtime);
                Ok(StatInfo {
                    id,
                    is_dir: e.is_dir(),
                    size: e.size as u64,
                    // FAT32 has a single DOS write timestamp and no access or
                    // change time.  All three POSIX fields therefore report it.
                    atime: mtime,
                    mtime,
                    ctime: mtime,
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
                    id,
                    is_dir: st.is_dir,
                    size: st.size,
                    atime: fs2_mtime_secs(st.atime_ns),
                    mtime: fs2_mtime_secs(st.mtime_ns),
                    ctime: fs2_mtime_secs(st.ctime_ns),
                    mode: st.mode as u16,
                    uid: st.uid,
                    gid: st.gid,
                    blocks: st.blocks.min(u32::MAX as u64) as u32,
                    nlink: st.nlink.max(1),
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
            FsImpl::Ferrum(fs) => {
                let ino = fs.lookup_child(dir as u32, name).map_err(Error::from)?;
                let st = fs.stat(ino).map_err(Error::from)?;
                let mut info = EntryInfo {
                    id: ino as u64,
                    name: [0; NAME_BUF],
                    name_len: name.len() as u16,
                    is_dir: st.mode & ferrumfs::S_IFMT == ferrumfs::S_IFDIR,
                    size: st.size as u64,
                    mtime: st.mtime,
                    mode: st.mode,
                    uid: st.uid,
                    gid: st.gid,
                };
                let n = name.len().min(NAME_BUF);
                info.name[..n].copy_from_slice(&name[..n]);
                Ok(info)
            }
            FsImpl::Fat(fs) => {
                let e = fs.lookup(from_fat_id(dir), name).map_err(Error::from)?;
                Ok(fill_entry_fat(&e))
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
            FsImpl::Ferrum(fs) => {
                if offset > u32::MAX as u64 {
                    return Ok(0);
                }
                fs.read_at(id as u32, offset as u32, out).map_err(Error::from)
            }
            FsImpl::Fat(fs) => {
                if offset > u32::MAX as u64 {
                    return Ok(0);
                }
                fs.read_at(from_fat_id(id), offset as u32, out).map_err(Error::from)
            }
            FsImpl::Ffs2(fs) => fs.read_at(id, offset, out),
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
            FsImpl::Ferrum(fs) => {
                let st = fs.stat(id as u32).map_err(Error::from)?;
                if st.mode & ferrumfs::S_IFMT != ferrumfs::S_IFLNK {
                    return Err(Error::Invalid);
                }
                fs.read_at(id as u32, 0, out).map_err(Error::from)
            }
            FsImpl::Ffs2(fs) => {
                let st = fs.stat(id)?;
                if st.mode & 0o170000 != 0o120000 {
                    return Err(Error::Invalid);
                }
                fs.read_at(id, 0, out)
            }
            FsImpl::Fat(_) => Err(Error::Unsupported),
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
            FsImpl::Ferrum(fs) => {
                fs.set_time(crate::rtc::unix_seconds());
                fs.write_file(id as u32, data).map_err(Error::from)?;
                fs.sync().map_err(Error::from)?;
            }
            FsImpl::Fat(fs) => {
                fs.write_file(from_fat_id(id), data).map_err(Error::from)?;
                fs.sync().map_err(Error::from)?;
            }
            FsImpl::Ffs2(fs) => {
                // VFS `write_file` replaces the file content at offset 0.
                fs.replace_file(id, data)?;
            }
            FsImpl::None => return Err(Error::NotMounted),
        }
        Ok(())
    }
}

/// True when the mount has a native partial-write primitive.  FerrumFS1 and
/// FAT32 do not; the VFS falls back to read-modify-replace there.
pub fn supports_write_at(mount: u8) -> bool {
    let _g = MOUNT_LOCK.lock();
    unsafe {
        match mnt_get(mount as usize) {
            Some(m) if m.used => matches!(m.fs, FsImpl::Ffs2(_)),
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
            FsImpl::Ffs2(fs) => fs.write_at(id, offset, data),
            _ => Err(Error::Unsupported),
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
            FsImpl::Ffs2(fs) => fs.truncate(id, size),
            _ => Err(Error::Unsupported),
        }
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
            FsImpl::Ferrum(fs) => {
                let name = core::str::from_utf8(name).map_err(|_| Error::InvalidName)?;
                fs.set_time(crate::rtc::unix_seconds());
                let ino = if is_dir {
                    fs.mkdir(parent as u32, name).map_err(Error::from)?
                } else {
                    fs.create_file(parent as u32, name).map_err(Error::from)?
                };
                fs.set_meta(ino, mode, uid, gid).map_err(Error::from)?;
                fs.sync().map_err(Error::from)?;
                Ok(ino as u64)
            }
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
            FsImpl::Ferrum(fs) => {
                let name = core::str::from_utf8(name).map_err(|_| Error::InvalidName)?;
                let target = core::str::from_utf8(target).map_err(|_| Error::InvalidName)?;
                fs.set_time(crate::rtc::unix_seconds());
                let ino = fs.create_symlink(parent as u32, name, target).map_err(Error::from)?;
                fs.set_meta(ino, mode, uid, gid).map_err(Error::from)?;
                fs.sync().map_err(Error::from)?;
                Ok(ino as u64)
            }
            FsImpl::Ffs2(fs) => fs.symlink_entry(parent, name, target, mode as u32, uid, gid),
            FsImpl::Fat(_) => Err(Error::Unsupported),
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
            FsImpl::Ferrum(fs) => {
                let d = core::str::from_utf8(dst_name).map_err(|_| Error::InvalidName)?;
                fs.link(dst_parent as u32, d, src_id as u32).map_err(Error::from)?;
                fs.sync().map_err(Error::from)?;
                Ok(())
            }
            FsImpl::Ffs2(fs) => fs.link_inode(dst_parent, dst_name, src_id),
            FsImpl::Fat(_) => Err(Error::Unsupported),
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
            FsImpl::Ferrum(fs) => {
                fs.set_time(crate::rtc::unix_seconds());
                fs.set_meta(id as u32, mode, uid, gid).map_err(Error::from)
            }
            FsImpl::Ffs2(fs) => fs.set_meta(id, mode as u32, uid, gid),
            FsImpl::Fat(_) => Err(Error::Unsupported),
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
            FsImpl::Ferrum(_) | FsImpl::Fat(_) => Err(Error::Unsupported),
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
            FsImpl::Ferrum(_) | FsImpl::Fat(_) => Err(Error::Unsupported),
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
            FsImpl::Ferrum(_) | FsImpl::Fat(_) => Err(Error::Unsupported),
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
            FsImpl::Ferrum(_) | FsImpl::Fat(_) => Err(Error::Unsupported),
            FsImpl::None => Err(Error::NotMounted),
        }
    }
}

/// Update access/modification timestamps on a mounted object.  `atime` and
/// `mtime` are resolved by the driver with the current wall clock.  Drivers
/// that cannot persist a field still accept the call and document the lossy
/// mapping in [`stat`]:
///
/// * FerrumFS1 stores only mtime; atime updates are dropped.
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
            FsImpl::Ferrum(fs) => {
                if let Some(secs) = mtime.resolve(now) {
                    fs.set_time(now);
                    fs.set_mtime(id as u32, secs).map_err(Error::from)?;
                    fs.sync().map_err(Error::from)?;
                }
                // atime is not representable on FerrumFS1 and is ignored.
                Ok(())
            }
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
            FsImpl::Ferrum(fs) => {
                let name = core::str::from_utf8(name).map_err(|_| Error::InvalidName)?;
                fs.set_time(crate::rtc::unix_seconds());
                fs.unlink(parent as u32, name).map_err(Error::from)?;
                fs.sync().map_err(Error::from)?;
            }
            FsImpl::Fat(fs) => {
                fs.unlink(from_fat_id(parent), name).map_err(Error::from)?;
                fs.sync().map_err(Error::from)?;
            }
            FsImpl::Ffs2(fs) => fs.remove_entry(parent, name)?,
            FsImpl::None => return Err(Error::NotMounted),
        }
        Ok(())
    }
}

pub fn rename(
    mount: u8,
    src_parent: u64,
    src_name: &[u8],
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
            FsImpl::Ferrum(fs) => {
                let s = core::str::from_utf8(src_name).map_err(|_| Error::InvalidName)?;
                let d = core::str::from_utf8(dst_name).map_err(|_| Error::InvalidName)?;
                fs.set_time(crate::rtc::unix_seconds());
                fs.rename(src_parent as u32, s, dst_parent as u32, d)
                    .map_err(Error::from)?;
                fs.sync().map_err(Error::from)?;
            }
            FsImpl::Fat(fs) => {
                fs.rename(
                    from_fat_id(src_parent),
                    src_name,
                    from_fat_id(dst_parent),
                    dst_name,
                )
                .map_err(Error::from)?;
                fs.sync().map_err(Error::from)?;
            }
            FsImpl::Ffs2(fs) => {
                fs.rename(src_parent, src_name, dst_parent, dst_name)?;
            }
            FsImpl::None => return Err(Error::NotMounted),
        }
        Ok(())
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
            FsImpl::Ferrum(fs) => {
                fs.list(dir as u32, |e| {
                    if e.name == b"." || e.name == b".." {
                        return;
                    }
                    let mut info = EntryInfo {
                        id: e.ino as u64,
                        name: [0; NAME_BUF],
                        name_len: e.name.len().min(NAME_BUF) as u16,
                        is_dir: e.file_type == ferrumfs::FT_DIR,
                        size: 0,
                        mtime: 0,
                        // A listing carries the entry type but no metadata.
                        mode: entry_type_mode(e.file_type),
                        uid: 0,
                        gid: 0,
                    };
                    let n = info.name_len as usize;
                    info.name[..n].copy_from_slice(&e.name[..n]);
                    cb(&info);
                })
                .map_err(Error::from)
            }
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
                fs.readdir(dir, &mut |ino, name, file_type| {
                    if name == b"." || name == b".." {
                        return;
                    }
                    let n = name.len().min(NAME_BUF);
                    let mut info = EntryInfo {
                        id: ino,
                        name: [0; NAME_BUF],
                        name_len: n as u16,
                        is_dir: file_type == crate::ffs2::DT_DIR,
                        size: 0,
                        mtime: 0,
                        mode: entry_type_mode(file_type),
                        uid: 0,
                        gid: 0,
                    };
                    info.name[..n].copy_from_slice(&name[..n]);
                    cb(&info);
                })?;
                Ok(())
            }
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
            FsImpl::Ferrum(fs) => fs.is_empty_dir(dir as u32).map_err(Error::from),
            FsImpl::Fat(fs) => fs.dir_is_empty(from_fat_id(dir)).map_err(Error::from),
            FsImpl::Ffs2(fs) => fs.dir_is_empty(dir),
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
            FsImpl::Ferrum(fs) => fs.sync().map_err(Error::from),
            FsImpl::Fat(fs) => fs.sync().map_err(Error::from),
            FsImpl::Ffs2(fs) => fs.sync(),
            FsImpl::None => Err(Error::NotMounted),
        }
    }
}

pub fn free_inodes(mount: u8) -> Option<(u32, u32)> {
    let _g = MOUNT_LOCK.lock();
    unsafe {
        let m = mnt_get(mount as usize).filter(|m| m.used)?;
        match &m.fs {
            FsImpl::Ferrum(fs) => Some((fs.free_inodes(), fs.inode_count())),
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
