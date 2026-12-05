//! FerrumFS2 (FFS2) kernel integration over the A14 block layer.
//!
//! The on-disk format lives in `ffs2/core/src` and is compiled into the kernel
//! through `kernel/ffs2_core` (path modules, `no_std`, no crates.io
//! dependency).  This file is the read path and VFS glue; the COW write
//! transaction lives in [`crate::ffs2_rw`].
//!
//! * [`Ffs2Dev`] adapts a [`VolumeDevice`] (512-byte or 4096-byte logical
//!   sectors) to the core's 4096-byte [`ffs2_core::BlockDevice`] trait, eight
//!   sectors per block on 512e media and one on 4Kn media.
//! * [`Fs2`] keeps the validated superblock/root descriptors and implements
//!   `stat`, `lookup`, `readdir`, extent/inline reads and the mutating VFS
//!   entry points (`replace_file`, `write_at`, `truncate`, `create_entry`,
//!   `remove_entry`).
//! * Read-only mount performs a bounded structural scan of the six required
//!   trees.  A writable mount additionally requires all eight superblock slots
//!   to be valid, mirrored and clean, and cross-checks the refcount, checksum
//!   and free-space trees before the first write.
//!
//! Snapshots, permissions/ACLs, fsck repair and mmap remain out of scope.

use crate::block::VolumeDevice;
use crate::ffs2_rw::{self, WError, Writer as Ffs2Writer};
use crate::mount::Error;
use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use ffs2_core::block::{Block, BlockDevice, BLOCK_SIZE};
use ffs2_core::btree;
use ffs2_core::checksum::ChecksumItem;
use ffs2_core::crc::crc32c_seeded;
use ffs2_core::directory::{self, DirEntry};
pub use ffs2_core::directory::DT_DIR;
use ffs2_core::error::{Error as FfsError, IoError};
use ffs2_core::extent::{Extent, EXTENT_SIZE, EXTENT_UNWRITTEN};
use ffs2_core::free_space::FreeExtent;
use ffs2_core::inode::{Inode, INODE_RECORD_SIZE};
use ffs2_core::key::{
    decode_checksum_key, decode_directory_key, decode_extent_key, decode_inode_key,
    decode_refcount_key, decode_root_key, make_checksum_key, make_extent_key, TREE_CHECKSUM,
    TREE_DIRECTORY, TREE_EXTENT, TREE_FREE, TREE_INODE, TREE_REFCOUNT, TREE_ROOT,
};
use ffs2_core::refcount::Refcount;
use ffs2_core::snapshot::{
    list_records, SnapshotRecord, SnapshotView, SNAPSHOT_LABEL_MAX, SNAPSHOT_STATE_LIVE,
    SNAPSHOT_TREE_SLOTS,
};
use ffs2_core::superblock::{
    Superblock, BACKUP_RESERVE_BLOCKS, FLAG_ERROR, FLAG_READ_ONLY, LOW_RESERVED_BLOCKS,
};
use ffs2_core::volume::{
    load_tree_roots, scan_superblock_slots, SlotScan, TreeRoots, Volume,
};

/// The format-defined root inode.  There is no root pointer in the superblock.
pub const ROOT_INO: u64 = 1;

/// Map a format error to the mount/VFS error domain.  Malformed metadata and
/// unsupported on-disk features are reported as `Corrupt` (EIO) at mount time;
/// argument mistakes and non-4K volumes use `Invalid` (EINVAL).
pub fn map_error(e: FfsError) -> Error {
    match e {
        FfsError::Io(_) => Error::Io,
        FfsError::NotFound => Error::NotFound,
        FfsError::NoSpace => Error::NoSpace,
        FfsError::ReadOnly => Error::ReadOnly,
        FfsError::InvalidArgument(_) => Error::Invalid,
        FfsError::UnsupportedIncompat(_) | FfsError::Unsupported(_) => Error::Corrupt,
        FfsError::PermissionDenied | FfsError::QuotaExceeded(_) => Error::Unsupported,
        FfsError::BadMagic { .. }
        | FfsError::BadVersion(_)
        | FfsError::BadCrc { .. }
        | FfsError::OutOfRange { .. }
        | FfsError::Corrupt(_)
        | FfsError::DuplicateKey
        | FfsError::TreeTooDeep => Error::Corrupt,
    }
}

/// Map a write-path error to the mount/VFS domain.  `ReadOnly` is EROFS,
/// malformed/IO state is EIO, and unsupported format features are EOPNOTSUPP.
pub fn map_werror(e: WError) -> Error {
    match e {
        WError::NoSpace => Error::NoSpace,
        WError::NotFound => Error::NotFound,
        WError::Exists => Error::Exists,
        WError::NotDirectory => Error::NotDirectory,
        WError::IsDirectory => Error::IsDirectory,
        WError::NotEmpty => Error::NotEmpty,
        WError::Invalid | WError::TooDeep => Error::Invalid,
        WError::Unsupported => Error::Unsupported,
        WError::Corrupt | WError::Io => Error::Io,
        WError::ReadOnly => Error::ReadOnly,
        WError::Quota => Error::Quota,
    }
}

fn acl_value_get(
    w: &Ffs2Writer,
    ino: u64,
    kind: ffs2_core::acl::AclKind,
) -> ffs2_rw::WResult<Option<ffs2_core::acl::PosixAcl>> {
    let name = ffs2_core::xattr::acl_name(kind);
    let Some(value) = w.xattr_get(ino, ffs2_core::key::XATTR_NS_SYSTEM, name)? else {
        return Ok(None);
    };
    Ok(Some(ffs2_core::acl::PosixAcl::decode(&value)?))
}

fn acl_access_get(
    w: &Ffs2Writer,
    ino: u64,
) -> ffs2_rw::WResult<Option<ffs2_core::acl::PosixAcl>> {
    acl_value_get(w, ino, ffs2_core::acl::AclKind::Access)
}

fn default_acl_get(
    w: &Ffs2Writer,
    ino: u64,
) -> ffs2_rw::WResult<Option<ffs2_core::acl::PosixAcl>> {
    acl_value_get(w, ino, ffs2_core::acl::AclKind::Default)
}

fn set_acl_xattr(
    w: &mut Ffs2Writer,
    ino: u64,
    kind: ffs2_core::acl::AclKind,
    acl: &ffs2_core::acl::PosixAcl,
) -> ffs2_rw::WResult<()> {
    let mut encoded = [0u8; ffs2_core::acl::ACL_XATTR_MAX_SIZE];
    let n = acl.encode(&mut encoded)?;
    w.xattr_set(
        ino,
        ffs2_core::key::XATTR_NS_SYSTEM,
        ffs2_core::xattr::acl_name(kind),
        &encoded[..n],
        0,
    )
}

fn blk_code(e: crate::block::BlockError) -> i32 {    match e {
        crate::block::BlockError::Io => 5,
        crate::block::BlockError::OutOfRange => 34,
        crate::block::BlockError::ReadOnly => 30,
        crate::block::BlockError::Unsupported => 95,
        crate::block::BlockError::NoDevice => 19,
    }
}

/// 4 KiB block adapter over one pinned A14 volume.
#[derive(Clone, Copy)]
pub struct Ffs2Dev {
    vol: VolumeDevice,
}

impl Ffs2Dev {
    pub fn new(vol: VolumeDevice) -> Self {
        Self { vol }
    }

    pub fn sector_count(&self) -> u64 {
        self.vol.sector_count()
    }

    /// Logical sectors per 4 KiB FFS2 block (8 on 512e, 1 on 4Kn).
    fn sectors_per_block(&self) -> u64 {
        let ss = self.vol.sector_size() as u64;
        if ss == 0 {
            0
        } else {
            BLOCK_SIZE as u64 / ss
        }
    }

    pub fn is_read_only(&self) -> bool {
        self.vol.is_read_only()
    }
}

impl BlockDevice for Ffs2Dev {
    fn block_count(&self) -> u64 {
        self.vol.sector_count() / self.sectors_per_block().max(1)
    }

    fn read_block_range(
        &mut self,
        lba: u64,
        out: &mut [u8],
    ) -> Result<(), IoError> {
        let spb = self.sectors_per_block();
        let blocks = (out.len() / BLOCK_SIZE) as u64;
        if spb == 0
            || blocks == 0
            || out.len() % BLOCK_SIZE != 0
            || lba.checked_add(blocks).map_or(true, |e| e > self.block_count())
        {
            return Err(IoError::new("read", lba, 34));
        }
        let sectors = blocks
            .checked_mul(spb)
            .and_then(|n| u32::try_from(n).ok())
            .ok_or_else(|| IoError::new("read", lba, 34))?;
        self.vol
            .read_sectors(lba * spb, sectors, &mut out[..blocks as usize * BLOCK_SIZE])
            .map_err(|e| IoError::new("read", lba, blk_code(e)))
    }

    fn read_block(&mut self, lba: u64, buf: &mut Block) -> Result<(), IoError> {
        let spb = self.sectors_per_block();
        if spb == 0 || lba >= self.block_count() {
            return Err(IoError::new("read", lba, 34));
        }
        self.vol
            .read_sectors(lba * spb, spb as u32, &mut buf[..])
            .map_err(|e| IoError::new("read", lba, blk_code(e)))
    }

    fn write_block(&mut self, lba: u64, buf: &Block) -> Result<(), IoError> {
        if self.vol.is_read_only() {
            return Err(IoError::new("write", lba, 30));
        }
        let spb = self.sectors_per_block();
        if spb == 0 || lba >= self.block_count() {
            return Err(IoError::new("write", lba, 34));
        }
        self.vol
            .write_sectors(lba * spb, spb as u32, &buf[..])
            .map_err(|e| IoError::new("write", lba, blk_code(e)))
    }

    fn write_block_range(&mut self, lba: u64, data: &[u8]) -> Result<(), IoError> {
        if self.vol.is_read_only() {
            return Err(IoError::new("write", lba, 30));
        }
        if data.len() % BLOCK_SIZE != 0 {
            return Err(IoError::new("write", lba, 22));
        }
        let blocks = (data.len() / BLOCK_SIZE) as u64;
        if blocks == 0 {
            return Ok(());
        }
        if lba
            .checked_add(blocks)
            .map_or(true, |end| end > self.block_count())
        {
            return Err(IoError::new("write", lba, 34));
        }
        let ss = self.vol.sector_size() as usize;
        let spb = self.sectors_per_block();
        if ss == 0 || spb == 0 || spb != BLOCK_SIZE as u64 / ss as u64 {
            return Err(IoError::new("write", lba, 95));
        }
        let sector = lba
            .checked_mul(spb)
            .ok_or_else(|| IoError::new("write", lba, 34))?;
        let sectors = data.len() / ss;
        if sectors > u32::MAX as usize {
            return Err(IoError::new("write", lba, 22));
        }
        let count = sectors as u32;
        self.vol
            .write_sectors(sector, count, data)
            .map_err(|e| IoError::new("write", lba, blk_code(e)))
    }

    fn flush(&mut self) -> Result<(), IoError> {
        self.vol
            .flush()
            .map_err(|e| IoError::new("flush", 0, blk_code(e)))
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Stat {
    pub ino: u64,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub size: u64,
    pub blocks: u64,
    pub atime_ns: i64,
    pub mtime_ns: i64,
    pub ctime_ns: i64,
    /// Inode birth/creation time.  FFS2 writes this once on create
    /// (`ffs2/core/src/posix.rs`), and `statx` surfaces it as `STATX_BTIME`.
    pub btime_ns: i64,
    pub is_dir: bool,
    pub nlink: u32,
}

#[derive(Clone, Copy, Debug)]
pub struct Entry {
    pub ino: u64,
    pub file_type: u8,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub size: u64,
    pub mtime_ns: i64,
}

impl Entry {
    pub fn is_dir(&self) -> bool {
        self.file_type == DT_DIR
    }
}

/// Parsed live extent/checksum metadata for one published generation.  Both
/// trees are volume-wide: rebuilding a file's `Cache` by walking them once
/// per file is O(files * tree nodes) block reads.  Build this index once,
/// then each file is two map lookups.  A mutation clears it; the next read
/// rebuilds it from current roots.
struct MetaIndex {
    extents: BTreeMap<u64, Vec<(u64, Extent)>>,
    /// `(physical block, CRC32C)`, sorted by physical block.
    checksums: Vec<(u64, u32)>,
}

struct Cache {
    ino: u64,
    /// The inode record this cache was built from.  `read_at` is called once
    /// per 4 KiB page by the VFS page cache; re-walking the inode B-tree on
    /// every page was a large read amplification on a 1.5 GiB volume.
    inode: Inode,
    extents: Vec<(u64, Extent)>,
    /// `(physical block, CRC32C)` for data blocks covered by this file's
    /// written extents.  Sorted by physical block.
    checksums: Vec<(u64, u32)>,
}

/// One batched FFS2 read window: 16 blocks = 64 KiB, 128 ATA sectors.  Larger
/// windows buy little on the polled ATA path and make a single error discard
/// more verified data.
const READ_BATCH_BLOCKS: usize = 64;

impl Cache {
    fn crc_for(&self, physical: u64) -> Option<u32> {
        self.checksums
            .binary_search_by_key(&physical, |&(p, _)| p)
            .ok()
            .map(|i| self.checksums[i].1)
    }

    fn extent_at(&self, logical: u64) -> Option<(u64, Extent)> {
        let i = self.extents.partition_point(|&(start, _)| start <= logical);
        if i == 0 {
            return None;
        }
        let (start, ext) = self.extents[i - 1];
        if logical < start.saturating_add(ext.length as u64) {
            Some((start, ext))
        } else {
            None
        }
    }
}

pub struct Fs2 {
    dev: Ffs2Dev,
    sb: Superblock,
    scan: SlotScan,
    roots: TreeRoots,
    root: ffs2_core::btree::TreeRoot,
    free_blocks: u64,
    cache: Option<Cache>,
    /// Parsed extent/checksum index for the current published roots.
    meta: Option<MetaIndex>,
    /// Reusable 64 KiB read window.  One contiguous extent run is fetched with
    /// one `read_block_range` call, then each 4 KiB block is CRC-checked.
    read_buf: alloc::vec::Vec<u8>,
    /// Present for a writable mount.  A read-only mount leaves it `None` and
    /// every mutation entry point returns EROFS.
    writer: Option<Ffs2Writer>,
    /// Set when a commit failed after publication may have started.  Reads keep
    /// using the last published roots, but further writes are refused until the
    /// volume is remounted and re-validated.
    write_failed: bool,
    /// True between `batch_begin` and `batch_end`: mutations stay in the
    /// writable writer's in-memory dirty overlay and no metadata or superblock
    /// is written until the final durable sync.
    batching: bool,
    /// Live inode count captured at mount for a read-only statfs.
    inode_count: u64,
    /// Generation that was durable when the batch began.  A reload after a
    /// failed mutation uses it to remember whether a mid-batch sync published
    /// a generation.
    batch_base_gen: u64,
}

impl Fs2 {
    /// Open and structurally validate a FerrumFS2 volume.  The input volume
    /// must be a whole number of 4 KiB format blocks: eight 512-byte logical
    /// sectors or one 4096-byte logical sector.
    /// `rw` requests a writable mount; it fails closed (EIO/EROFS) rather than
    /// downgrading silently.
    pub fn mount(vol: VolumeDevice, rw: bool) -> Result<Fs2, Error> {
        let ss = vol.sector_size() as u64;
        if (ss != 512 && ss != 4096) || vol.sector_count() % (BLOCK_SIZE as u64 / ss) != 0 {
            return Err(Error::Invalid);
        }
        let mut dev = Ffs2Dev::new(vol);
        let (sb, scan, roots, root) = if rw {
            // Strict writable-mount policy: all eight slots valid, mirrored,
            // identity-consistent and clean, no unknown read-only features.
            let sb = match ffs2_rw::ring::scan_strict(&mut dev) {
                Ok(sb) => sb,
                Err(e) => {
                    crate::kprintln!("ffs2: writable mount: strict superblock scan failed: {:?}", e);
                    return Err(map_werror(e));
                }
            };
            let (roots, root) = match load_tree_roots(&mut dev, &sb) {
                Ok(v) => v,
                Err(e) => {
                    crate::kprintln!("ffs2: writable mount: tree roots failed: {:?}", e);
                    return Err(map_error(e));
                }
            };
            let scan = scan_superblock_slots(&mut dev).map_err(map_error)?;
            (sb, scan, roots, root)
        } else {
            let mut volume = Volume::open(&mut dev).map_err(map_error)?;
            (volume.sb, volume.scan, volume.roots, volume.root)
        };
        let mut fs = Fs2 {
            dev,
            sb,
            scan,
            roots,
            root,
            free_blocks: 0,
            cache: None,
            meta: None,
            read_buf: alloc::vec![0u8; READ_BATCH_BLOCKS * BLOCK_SIZE],
            writer: None,
            write_failed: false,
            batching: false,
            inode_count: 0,
            batch_base_gen: 0,
        };
        // A superblock with the error flag set is still readable (read-only
        // mount is the recovery path); only unsupported/unknown state is
        // refused above by Volume::open / scan_strict.
        let root_inode = fs.get_inode(ROOT_INO)?;
        if !root_inode.is_dir() || root_inode.parent_ino != ROOT_INO {
            return Err(Error::Corrupt);
        }
        fs.inode_count = fs.count_inodes()?;
        fs.free_blocks = fs.validate_trees()?;
        if rw {
            match Ffs2Writer::load(&mut fs.dev, fs.sb, fs.roots, fs.root) {
                Ok(writer) => fs.writer = Some(writer),
                Err(e) => {
                    crate::kprintln!("ffs2: writable mount: state validation failed: {:?}", e);
                    return Err(map_werror(e));
                }
            }
        }
        Ok(fs)
    }

    /// Open a read-only view of one named snapshot.  The captured tree roots
    /// are validated with the same owner/generation checks as the host
    /// `SnapshotView`; every mutation entry point then returns EROFS because no
    /// writer is installed.
    pub fn mount_snapshot(vol: VolumeDevice, label: &[u8]) -> Result<Fs2, Error> {
        if label.is_empty() || label.len() > SNAPSHOT_LABEL_MAX {
            return Err(Error::Invalid);
        }
        if vol.sector_count() % 8 != 0 {
            return Err(Error::Invalid);
        }
        let mut dev = Ffs2Dev::new(vol);
        let (sb, scan, snapshot_root) = {
            let mut volume = Volume::open(&mut dev).map_err(map_error)?;
            (volume.sb, volume.scan, volume.roots.snapshot)
        };
        let snapshot_root = snapshot_root.ok_or(Error::NotFound)?;
        let mut found: Option<SnapshotRecord> = None;
        let mut count = 0usize;
        list_records(&mut dev, &sb, &snapshot_root, &mut |rec| {
            if rec.label_len as usize == label.len() && &rec.label[..label.len()] == label {
                if found.is_some() {
                    return Err(FfsError::DuplicateKey);
                }
                found = Some(*rec);
            }
            count += 1;
            Ok(())
        })
        .map_err(map_error)?;
        let record = found.ok_or(Error::NotFound)?;
        if record.state != SNAPSHOT_STATE_LIVE {
            return Err(Error::ReadOnly);
        }
        let mut view = SnapshotView::open(&mut dev, &sb, record).map_err(map_error)?;
        let roots = TreeRoots {
            inode: view.tree_root(1).ok_or(Error::Corrupt)?,
            extent: view.tree_root(2).ok_or(Error::Corrupt)?,
            directory: view.tree_root(3).ok_or(Error::Corrupt)?,
            free: view.tree_root(5).ok_or(Error::Corrupt)?,
            checksum: view.tree_root(6).ok_or(Error::Corrupt)?,
            refcount: view.tree_root(7).ok_or(Error::Corrupt)?,
            xattr: view.tree_root(4),
            snapshot: view.tree_root(8),
            quota: view.tree_root(10),
        };
        let root = view
            .tree_root((SNAPSHOT_TREE_SLOTS - 1) as u8)
            .ok_or(Error::Corrupt)?;
        drop(view);
        let mut fs = Fs2 {
            dev,
            sb,
            scan,
            roots,
            root,
            free_blocks: 0,
            cache: None,
            meta: None,
            read_buf: alloc::vec![0u8; READ_BATCH_BLOCKS * BLOCK_SIZE],
            writer: None,
            write_failed: false,
            batching: false,
            inode_count: 0,
            batch_base_gen: 0,
        };
        let root_inode = fs.get_inode(ROOT_INO)?;
        if !root_inode.is_dir() || root_inode.parent_ino != ROOT_INO {
            return Err(Error::Corrupt);
        }
        fs.inode_count = fs.count_inodes()?;
        fs.free_blocks = fs.validate_trees()?;
        crate::kprintln!(
            "ffs2: snapshot '{}' opened read-only (id={} gen={} records={})",
            core::str::from_utf8(label).unwrap_or("?"),
            record.id,
            record.generation,
            count
        );
        Ok(fs)
    }

    /// True when this mount can mutate the volume.
    pub fn is_writable(&self) -> bool {
        self.writer.is_some() && !self.write_failed
    }

    pub fn write_failed(&self) -> bool {
        self.write_failed
    }

    /// `(generation, sequence, total_blocks, free_blocks, dirty, pending_free)`.
    pub fn statfs(&self) -> (u64, u64, u64, u64, u64, u64) {
        let (dirty, pending, free_blocks) = match self.read_state() {
            Some(w) => (w.dirty_count() as u64, w.pending_free(), w.live_free()),
            None => (0, 0, self.free_blocks),
        };
        (
            self.sb.generation,
            self.sb.sequence,
            self.sb.total_blocks,
            free_blocks,
            dirty,
            pending,
        )
    }

fn ffs2_op_name(op: u8) -> &'static str {
    match op {
        1 => "replace",
        2 => "write",
        3 => "truncate",
        4 => "create",
        5 => "symlink",
        6 => "link",
        7 => "link_inode",
        8 => "set_meta",
        9 => "xattr_set",
        10 => "xattr_remove",
        11 => "set_times",
        12 => "remove",
        13 => "rename",
        14 => "snapshot_create",
        15 => "snapshot_delete",
        16 => "swap_prepare",
        17 => "sync",
        18 => "quota_set",
        19 => "quota_remove",
        20 => "quota_sync",
        21 => "fallocate",
        22 => "punch_hole",
        _ => "unknown",
    }
}

    /// Run a mutation and commit it as one transaction.  On a pre-publication
    /// error the on-disk image is still the previous generation, so the writer
    /// state is reloaded from the published roots; after an I/O error during
    /// commit the mount refuses further writes.
    fn with_writer<R, F>(&mut self, op: u8, f: F) -> Result<R, Error>
    where
        F: FnOnce(&mut Ffs2Writer, &mut Ffs2Dev) -> ffs2_rw::WResult<R>,
    {
        if self.write_failed {
            return Err(Error::Io);
        }
        let mut w = self.writer.take().ok_or(Error::ReadOnly)?;
        // A mutation attempt invalidates the read-side inode/extent cache even
        // if the commit later fails; a failed transaction publishes nothing.
        self.cache = None;
        self.meta = None;
        match f(&mut w, &mut self.dev) {
            Ok(value) => {
                if self.batching && op != 17 {
                    // Inside SYS_FS_TXN the whole batch is one in-memory
                    // dirty overlay.  Do not write COW metadata or a
                    // superblock per operation: the final durable commit
                    // (op 17) path-copies every changed tree once and
                    // publishes one generation.  Data blocks are already on
                    // the device; a crash leaves the previous superblock and
                    // its free/refcount trees authoritative.
                    self.cache = None;
                    self.writer = Some(w);
                    return Ok(value);
                }
                match ffs2_rw::commit::commit(&mut self.dev, &mut w) {
                Ok(_stats) => {
                    self.sb = w.sb;
                    self.roots = w.roots;
                    self.root = w.root;
                    self.free_blocks = w.live_free();
                    self.scan.superblock = w.sb;
                    self.cache = None;
                    self.meta = None;
                    self.writer = Some(w);
                    Ok(value)
                }
                Err(e) => {
                    crate::kprintln!(
                        "ffs2: commit failed: {:?} op={} ({}) step={} iter={} cs={} val={}",
                        e, op, Self::ffs2_op_name(op),
                        ffs2_rw::commit::commit_step(),
                        ffs2_rw::commit::commit_iter(),
                        ffs2_rw::commit::checksum_site(),
                        ffs2_rw::state::validate_site());
                    let mapped = map_werror(e);
                    if e == WError::Io || e == WError::Corrupt {
                        // A failure after the first superblock byte could be
                        // torn; reads use the old roots but writes stop.
                        self.write_failed = true;
                        self.writer = None;
                    } else {
                        self.reload_after_error();
                    }
                    Err(mapped)
                }
                }
            }
            Err(e) => {
                crate::kprintln!("ffs2: write operation failed: {:?}", e);
                if w.dirty_count() == 0 && w.pending_free() == 0 {
                    self.writer = Some(w);
                } else {
                    self.reload_after_error();
                }
                Err(map_werror(e))
            }
        }
    }

    fn reload_after_error(&mut self) {
        match Ffs2Writer::load(&mut self.dev, self.sb, self.roots, self.root) {
            Ok(mut w) => {
                // The reload target may itself be an unpublished group-commit
                // state.  Remember that so the batch's final sync publishes it
                // even though the writer starts with no dirty items.
                w.needs_publish =
                    self.batching && self.sb.generation != self.batch_base_gen;
                self.writer = Some(w);
            }
            Err(_) => {
                self.writer = None;
                self.write_failed = true;
            }
        }
    }

    /// Start a grouped-commit transaction.  Mutations are kept in the
    /// writer's in-memory dirty overlay; reads consult it, and no metadata or
    /// superblock is written until [`Fs2::finish_batch`].  Only one batch may
    /// be active per volume.
    pub fn batch_begin(&mut self) -> Result<(), Error> {
        if self.writer.is_none() {
            return Err(Error::ReadOnly);
        }
        if self.batching {
            return Err(Error::Busy);
        }
        self.batching = true;
        self.batch_base_gen = self.sb.generation;
        Ok(())
    }

    /// Finish a grouped-commit transaction with one durable superblock
    /// publication.  A no-op when no batch is active.
    pub fn finish_batch(&mut self) -> Result<(), Error> {
        if !self.batching {
            return Ok(());
        }
        self.batching = false;
        self.sync()
    }

    pub fn batch_active(&self) -> bool {
        self.batching
    }

    /// The published superblock (group-commit generations included).
    pub fn superblock(&self) -> Option<ffs2_core::superblock::Superblock> {
        self.writer.as_ref().map(|w| w.sb)
    }


    /// Replace a regular file's contents at offset 0 (VFS `write_file`).
    pub fn replace_file(&mut self, ino: u64, data: &[u8]) -> Result<(), Error> {
        self.with_writer(1, |w, dev| {
            let old = w.inode(ino)?.blocks;
            w.replace(dev, ino, data)?;
            w.quota_adjust_blocks(ino, old)?;
            Ok(())
        })
    }

    /// Write at an arbitrary offset, preserving bytes outside the range.
    pub fn write_at(&mut self, ino: u64, offset: u64, data: &[u8]) -> Result<(), Error> {
        self.with_writer(2, |w, dev| {
            let old = w.inode(ino)?.blocks;
            w.write(dev, ino, offset, data)?;
            w.quota_adjust_blocks(ino, old)?;
            Ok(())
        })
    }

    pub fn truncate(&mut self, ino: u64, size: u64) -> Result<(), Error> {
        self.with_writer(3, |w, dev| {
            let old = w.inode(ino)?.blocks;
            w.truncate(dev, ino, size)?;
            w.quota_adjust_blocks(ino, old)?;
            Ok(())
        })
    }

    /// `fallocate(fd, 0, offset, len)`: allocate unwritten extents and grow the
    /// file to at least `offset+len`, keeping existing bytes and holes intact.
    pub fn fallocate(&mut self, ino: u64, offset: u64, len: u64) -> Result<(), Error> {
        self.with_writer(21, |w, dev| w.fallocate(dev, ino, offset, len))
    }

    /// `fallocate(fd, PUNCH_HOLE|KEEP_SIZE, offset, len)`: zero the range and
    /// release the backing blocks; the file size is unchanged.
    pub fn punch_hole(&mut self, ino: u64, offset: u64, len: u64) -> Result<(), Error> {
        self.with_writer(22, |w, dev| w.punch_hole(dev, ino, offset, len))
    }

    /// Persist one quota record.  `subject` is the `(type, id)` pair; limits
    /// use 0 for unlimited.  Usage is recomputed from the inode tree in the
    /// same transaction so the stored counters cannot drift.
    pub fn quota_set(
        &mut self,
        subject: ffs2_core::quota::QuotaSubject,
        soft_bytes: u64,
        hard_bytes: u64,
        soft_inodes: u64,
        hard_inodes: u64,
    ) -> Result<(), Error> {
        self.with_writer(18, |w, _dev| {
            w.quota_set(subject, soft_bytes, hard_bytes, soft_inodes, hard_inodes)?;
            w.refresh_quota_usage()?;
            Ok(())
        })
    }

    /// Delete one quota record; usage then goes unaccounted for that class.
    pub fn quota_remove(&mut self, subject: ffs2_core::quota::QuotaSubject) -> Result<(), Error> {
        self.with_writer(19, |w, _dev| {
            if !w.quota_get(subject).is_some() {
                return Err(WError::NotFound);
            }
            w.quota_remove(subject);
            Ok(())
        })
    }

    /// Recompute every persisted quota record's `used_*` fields from the
    /// inode tree and commit any change.
    pub fn quota_sync(&mut self) -> Result<usize, Error> {
        self.with_writer(20, |w, _dev| w.refresh_quota_usage())
    }

    /// Iterate the persisted quota records.  The callback gets the subject and
    /// the stored record (whose usage fields this mount refreshed at load).
    pub fn quota_list<F>(&self, mut f: F) -> Result<usize, Error>
    where
        F: FnMut(ffs2_core::quota::QuotaSubject, ffs2_core::quota::QuotaRecord),
    {
        let w = self.writer.as_ref().ok_or(Error::ReadOnly)?;
        Ok(w.quota_list(|subject, record| f(subject, record)))
    }

    /// Read one quota record plus its live usage `(blocks, inodes)` from the
    /// inode tree.  `None` when no record exists.
    pub fn quota_get(
        &self,
        subject: ffs2_core::quota::QuotaSubject,
    ) -> Result<Option<(ffs2_core::quota::QuotaRecord, u64, u64)>, Error> {
        let w = self.writer.as_ref().ok_or(Error::ReadOnly)?;
        let Some(record) = w.quota_get(subject) else {
            return Ok(None);
        };
        let (blocks, inodes) = w.quota_usage(subject.quota_type, subject.id);
        Ok(Some((record, blocks, inodes)))
    }

    /// Reserve `blocks` 4 KiB data blocks (including the swap header) for a
    /// swap file.  The extents are unwritten so the swap path can write their
    /// physical blocks directly; see `Writer::swap_prepare`.
    pub fn swap_prepare(&mut self, ino: u64, blocks: u64) -> Result<(), Error> {
        self.with_writer(16, |w, dev| w.swap_prepare(dev, ino, blocks))
    }

    /// Return the `(logical, physical, length)` runs of a prepared swap file.
    /// Every block in `0..blocks` must be covered by an unwritten extent; a
    /// hole or a written block makes the file unsuitable for raw swap I/O.
    pub fn swap_runs(
        &mut self,
        ino: u64,
        blocks: u64,
    ) -> Result<alloc::vec::Vec<(u64, u64, u32)>, Error> {
        let w = self.writer.as_ref().ok_or(Error::ReadOnly)?;
        let inode = w.inode(ino).map_err(map_werror)?;
        let size = blocks
            .checked_mul(BLOCK_SIZE as u64)
            .ok_or(Error::Invalid)?;
        if !inode.is_file() || inode.size != size {
            return Err(Error::Invalid);
        }
        let mut logical = 0u64;
        let mut out = alloc::vec::Vec::new();
        for (start, ext) in w.extents_for(ino) {
            if start != logical || ext.flags & EXTENT_UNWRITTEN == 0 || ext.length == 0 {
                return Err(Error::Invalid);
            }
            logical = logical
                .checked_add(ext.length as u64)
                .ok_or(Error::Invalid)?;
            out.push((start, ext.physical, ext.length));
        }
        if logical != blocks {
            return Err(Error::Invalid);
        }
        Ok(out)
    }

    pub fn create_entry(
        &mut self,
        parent: u64,
        name: &[u8],
        is_dir: bool,
        mode: u32,
        uid: u32,
        gid: u32,
    ) -> Result<u64, Error> {
        self.with_writer(4, |w, _dev| {
            // Linux default-ACL inheritance: when the parent has a default
            // ACL, the child's access ACL is that ACL clamped by the requested
            // mode, and a new directory also inherits the default ACL. This is
            // one COW transaction with the create.
            let parent_default = default_acl_get(w, parent)?;
            let inherit = ffs2_core::acl::inherit(
                parent_default.as_ref(),
                mode as u16,
                is_dir,
            )?;
            let ino = if is_dir {
                w.mkdir_meta(parent, name, inherit.mode as u32, uid, gid)?
            } else {
                w.create_meta(parent, name, inherit.mode as u32, uid, gid)?
            };
            if let Some(acl) = inherit.access {
                set_acl_xattr(w, ino, ffs2_core::acl::AclKind::Access, &acl)?;
            }
            if let Some(acl) = inherit.default {
                set_acl_xattr(w, ino, ffs2_core::acl::AclKind::Default, &acl)?;
            }
            Ok(ino)
        })
    }

    /// Create a symlink.  Short targets use the inline area; longer targets
    /// are written as extents in the same COW transaction.  The format caps a
    /// target at the VFS PATH_MAX (512 bytes).
    pub fn symlink_entry(
        &mut self,
        parent: u64,
        name: &[u8],
        target: &[u8],
        mode: u32,
        uid: u32,
        gid: u32,
    ) -> Result<u64, Error> {
        if target.len() >= crate::vfs::PATH_MAX {
            return Err(Error::NameTooLong);
        }
        self.with_writer(5, |w, dev| {
            let ino = w.symlink_meta(parent, name, target, mode, uid, gid)?;
            if target.len() > ffs2_core::inode::MAX_INLINE {
                w.write(dev, ino, 0, target)?;
            }
            Ok(ino)
        })
    }

    /// Add a hard link to an existing non-directory inode.
    pub fn link_entry(
        &mut self,
        src_parent: u64,
        src_name: &[u8],
        dst_parent: u64,
        dst_name: &[u8],
    ) -> Result<(), Error> {
        self.with_writer(6, |w, _dev| {
            let ent = w.lookup_name(src_parent, src_name)?.ok_or(WError::NotFound)?;
            w.link_meta(dst_parent, dst_name, ent.ino)
        })
    }

    /// Add a hard link by inode id (`linkat` with AT_SYMLINK_FOLLOW resolves
    /// the source to an already-open inode before this call).
    pub fn link_inode(&mut self, dst_parent: u64, dst_name: &[u8], ino: u64) -> Result<(), Error> {
        self.with_writer(7, |w, _dev| w.link_meta(dst_parent, dst_name, ino))
    }

    /// Change permission bits and ownership.  The writer rebuilds the inode
    /// record (which carries the A28 mode/uid/gid codec) in the next COW
    /// transaction, so snapshots retain the previous metadata. When an access
    /// ACL is present, its user/group/other class (and mask) is updated with
    /// the mode in the same transaction, matching Linux `posix_acl_chmod`.
    pub fn set_meta(&mut self, ino: u64, mode: u32, uid: u32, gid: u32) -> Result<(), Error> {
        self.with_writer(8, |w, _dev| {
            let acl = acl_access_get(w, ino)?;
            let before = w.inode(ino)?;
            w.set_meta(ino, mode, uid, gid)?;
            let after = w.inode(ino)?;
            w.quota_rehome(&before, &after);
            if let Some(acl) = acl {
                let updated = acl.with_mode(mode as u16)?;
                let mut encoded = [0u8; ffs2_core::acl::ACL_XATTR_MAX_SIZE];
                let n = updated.encode(&mut encoded)?;
                w.xattr_set(
                    ino,
                    ffs2_core::key::XATTR_NS_SYSTEM,
                    ffs2_core::xattr::XATTR_NAME_POSIX_ACL_ACCESS,
                    &encoded[..n],
                    0,
                )?;
            }
            Ok(())
        })
    }

    /// Read one xattr value. The returned length is the full value length even
    /// when `out` is shorter; VFS/Linux callers use an empty buffer to probe
    /// the required size and then a sized buffer for the actual read.
    pub fn xattr_get(
        &mut self,
        ino: u64,
        namespace: u8,
        name: &[u8],
        out: &mut [u8],
    ) -> Result<Option<usize>, Error> {
        if self.writer.is_some() && !self.write_failed {
            let w = self.writer.as_ref().unwrap();
            let value = w.xattr_get(ino, namespace, name).map_err(map_werror)?;
            return Ok(value.map(|value| {
                let n = value.len().min(out.len());
                out[..n].copy_from_slice(&value[..n]);
                value.len()
            }));
        }
        let Some(root) = self.roots.xattr else {
            return Ok(None);
        };
        let mut key = [0u8; ffs2_core::key::MAX_KEY_LEN];
        let klen = ffs2_core::key::make_xattr_key(ino, namespace, name, &mut key)
            .map_err(map_error)?;
        let mut record = [0u8; ffs2_core::xattr::XATTR_RECORD_MAX];
        match btree::get(
            &mut self.dev,
            ffs2_core::key::TREE_XATTR,
            &root,
            &key[..klen],
            &mut record,
            self.sb.checksum_seed,
        )
        .map_err(map_error)?
        {
            Some(n) => {
                let value = ffs2_core::xattr::decode_record(self.sb.checksum_seed, &record[..n])
                    .map_err(map_error)?;
                let copy = value.len().min(out.len());
                out[..copy].copy_from_slice(&value[..copy]);
                Ok(Some(value.len()))
            }
            None => Ok(None),
        }
    }

    /// Iterate xattrs of one inode. The callback gets `(namespace, name,
    /// value)`; return the item count.
    pub fn xattr_list<F>(&mut self, ino: u64, f: &mut F) -> Result<usize, Error>
    where
        F: FnMut(u8, &[u8], &[u8]) -> Result<(), Error>,
    {
        if self.writer.is_some() && !self.write_failed {
            let w = self.writer.as_ref().unwrap();
            let mut count = 0usize;
            let mut err = None;
            w.xattr_list(ino, &mut |namespace, name, value| {
                if let Err(e) = f(namespace, name, value) {
                    err = Some(e);
                }
                Ok(())
            })
            .map_err(map_werror)?;
            if let Some(e) = err {
                return Err(e);
            }
            // Count separately so a callback error does not change the total.
            let w = self.writer.as_ref().unwrap();
            count += w.xattrs_for(ino).len();
            return Ok(count);
        }
        let Some(root) = self.roots.xattr else {
            return Ok(0);
        };
        let seed = self.sb.checksum_seed;
        let mut count = 0usize;
        let mut err = None;
        btree::iterate(&mut self.dev, ffs2_core::key::TREE_XATTR, &root, seed, &mut |key, value| {
            if err.is_some() {
                return Ok(());
            }
            let (item_ino, namespace, name) =
                ffs2_core::key::decode_xattr_key(key)?;
            if item_ino != ino {
                return Ok(());
            }
            let value = ffs2_core::xattr::decode_record(seed, value)?;
            if let Err(e) = f(namespace, name, value) {
                err = Some(e);
            }
            count += 1;
            Ok(())
        })
        .map_err(map_error)?;
        if let Some(e) = err {
            return Err(e);
        }
        Ok(count)
    }

    pub fn xattr_set(
        &mut self,
        ino: u64,
        namespace: u8,
        name: &[u8],
        value: &[u8],
        flags: u32,
    ) -> Result<(), Error> {
        self.with_writer(9, |w, _dev| w.xattr_set(ino, namespace, name, value, flags))
    }

    pub fn xattr_remove(&mut self, ino: u64, namespace: u8, name: &[u8]) -> Result<(), Error> {
        self.with_writer(10, |w, _dev| w.xattr_remove(ino, namespace, name))
    }

    /// Set atime/mtime (nanoseconds, `None` preserves the field) and stamp
    /// ctime.  Runs as one COW metadata transaction: the inode record is
    /// path-copied, then the new generation is published through the normal
    /// data/metadata/superblock barriers.
    pub fn set_times(
        &mut self,
        ino: u64,
        atime_ns: Option<i64>,
        mtime_ns: Option<i64>,
    ) -> Result<(), Error> {
        self.with_writer(11, |w, _dev| w.set_times(ino, atime_ns, mtime_ns))
    }

    pub fn remove_entry(&mut self, parent: u64, name: &[u8]) -> Result<(), Error> {
        self.with_writer(12, |w, _dev| w.remove(parent, name))
    }

    /// Rename a file or directory within this FFS2 mount.
    pub fn rename(
        &mut self,
        src_parent: u64,
        src_name: &[u8],
        dst_parent: u64,
        dst_name: &[u8],
    ) -> Result<(), Error> {
        self.with_writer(13, |w, _dev| w.rename(src_parent, src_name, dst_parent, dst_name))
    }

    /// Create a snapshot record.  The next commit publishes it; unchanged data
    /// and metadata blocks are pinned rather than copied.
    pub fn snapshot_create(&mut self, label: &[u8]) -> Result<SnapshotRecord, Error> {
        self.with_writer(14, |w, dev| w.snapshot_create(dev, label))
    }

    /// Delete a snapshot by label and sweep blocks only it retained.
    pub fn snapshot_delete(&mut self, label: &[u8]) -> Result<u64, Error> {
        self.with_writer(15, |w, dev| w.snapshot_delete(dev, label))
    }

    /// List snapshots.  A writable mount uses the live writer state; a
    /// read-only mount decodes the on-disk tree directly.
    pub fn snapshot_list<F>(&mut self, f: &mut F) -> Result<usize, Error>
    where
        F: FnMut(&SnapshotRecord) -> Result<(), Error>,
    {
        if let Some(w) = &self.writer {
            for rec in w.snapshots.values() {
                f(rec)?;
            }
            return Ok(w.snapshots.len());
        }
        let root = match self.roots.snapshot {
            Some(root) => root,
            None => return Ok(0),
        };
        let mut count = 0usize;
        let mut user_err: Option<Error> = None;
        list_records(&mut self.dev, &self.sb, &root, &mut |rec| {
            if user_err.is_some() {
                return Ok(());
            }
            if let Err(e) = f(rec) {
                user_err = Some(e);
            }
            count += 1;
            Ok(())
        })
        .map_err(map_error)?;
        if let Some(e) = user_err {
            return Err(e);
        }
        Ok(count)
    }

    /// Push any pending dirty state.  Operations already commit one
    /// transaction each; this exists for the mount-table sync path.
    pub fn sync(&mut self) -> Result<(), Error> {
        // 17 is the durable sync operation; 16 remains `swap_prepare` and is
        // a normal mutation that a batch defers like any other.
        self.with_writer(17, |_w, _dev| Ok(()))
    }

    pub fn total_blocks(&self) -> u64 {
        self.sb.total_blocks
    }

    /// `(used_inodes, free_inodes)` for statfs.  FFS2 has no fixed inode
    /// table, so "free" is the allocator's headroom against the writer's
    /// `MAX_INODES` cap: a volume that already holds the live count can still
    /// create up to the cap.  A read-only mount reports the live count and 0
    /// free because it cannot create anything.
    /// Count live inodes once at mount for a read-only statfs view.  Bounded
    /// by the writable-mount cap so a hostile image cannot make this walk
    /// unbounded.
    fn count_inodes(&mut self) -> Result<u64, Error> {
        let root = self.roots.inode;
        let seed = self.sb.checksum_seed;
        let mut count = 0u64;
        btree::iterate(&mut self.dev, TREE_INODE, &root, seed, &mut |_k, _v| {
            count += 1;
            if count > ffs2_rw::MAX_INODES as u64 {
                return Err(FfsError::NoSpace);
            }
            Ok(())
        })
        .map_err(map_error)?;
        Ok(count)
    }

    pub fn inode_totals(&self) -> (u64, u64) {
        let used = match self.writer.as_ref() {
            Some(w) => w.inodes.len() as u64,
            None => self.inode_count,
        };
        let cap = ffs2_rw::MAX_INODES as u64;
        if self.writer.is_some() {
            (cap.max(used), cap.saturating_sub(used))
        } else {
            // A read-only mount can never create an inode.
            (used, 0)
        }
    }

    pub fn free_blocks(&self) -> u64 {
        self.free_blocks
    }

    pub fn block_size(&self) -> u64 {
        BLOCK_SIZE as u64
    }

    pub fn root_ino(&self) -> u64 {
        ROOT_INO
    }

    pub fn label(&self) -> &[u8] {
        &self.sb.label
    }

    /// True when the selected superblock has the error flag or the format
    /// asked for a read-only view.  A writable mount refuses these at mount
    /// time; a read-only mount is the recovery path.
    pub fn dirty_or_ro_hint(&self) -> bool {
        self.sb.flags & (FLAG_ERROR | FLAG_READ_ONLY) != 0 || self.sb.requires_unknown_ro()
    }

    fn volume(&mut self) -> Volume<'_, Ffs2Dev> {
        Volume {
            dev: &mut self.dev,
            sb: self.sb,
            scan: self.scan,
            roots: self.roots,
            root: self.root,
        }
    }

    /// The writable in-memory state, when this mount is writable and healthy.
    /// A grouped-commit batch keeps all metadata changes here until its final
    /// durable commit, so reads must consult it instead of the published
    /// on-disk roots.
    fn read_state(&self) -> Option<&Ffs2Writer> {
        if self.write_failed {
            None
        } else {
            self.writer.as_ref()
        }
    }

    fn get_inode(&mut self, ino: u64) -> Result<Inode, Error> {
        if ino == 0 {
            return Err(Error::Corrupt);
        }
        if let Some(w) = self.read_state() {
            let inode = w.inode(ino).map_err(map_werror)?;
            inode.validate_local().map_err(map_error)?;
            return Ok(inode);
        }
        let mut inode = Inode::empty();
        let found = self.volume().get_inode(ino, &mut inode).map_err(map_error)?;
        if !found {
            return Err(Error::NotFound);
        }
        inode.validate_local().map_err(map_error)?;
        Ok(inode)
    }

    fn data_limit(&self) -> Result<u64, Error> {
        self.sb
            .total_blocks
            .checked_sub(BACKUP_RESERVE_BLOCKS)
            .ok_or(Error::Corrupt)
    }

    /// Walk every live tree once.  The core B-tree walker verifies node
    /// headers, CRCs, key/value sizes, ordering and cycle freedom.  This adds
    /// the semantic range checks the codecs intentionally leave to callers.
    /// Returns the total free-block count.
    fn validate_trees(&mut self) -> Result<u64, Error> {
        let seed = self.sb.checksum_seed;
        let limit = self.data_limit()?;

        {
            let root = self.roots.inode;
            let mut count = 0u64;
            btree::iterate(&mut self.dev, TREE_INODE, &root, seed, &mut |key, value| {
                let ino = decode_inode_key(key)?;
                if ino == 0 {
                    return Err(FfsError::Corrupt("inode key 0"));
                }
                if value.len() != INODE_RECORD_SIZE {
                    return Err(FfsError::Corrupt("inode value size"));
                }
                let mut arr = [0u8; INODE_RECORD_SIZE];
                arr.copy_from_slice(value);
                let inode = Inode::decode(&arr, seed)?;
                inode.validate_local()?;
                count = count.saturating_add(1);
                Ok(())
            })
            .map_err(map_error)?;
            if count == 0 {
                return Err(Error::Corrupt);
            }
        }

        {
            let root = self.roots.extent;
            btree::iterate(&mut self.dev, TREE_EXTENT, &root, seed, &mut |key, value| {
                let (ino, logical) = decode_extent_key(key)?;
                if ino == 0 {
                    return Err(FfsError::Corrupt("extent key inode 0"));
                }
                if value.len() != EXTENT_SIZE {
                    return Err(FfsError::Corrupt("extent value size"));
                }
                let mut arr = [0u8; EXTENT_SIZE];
                arr.copy_from_slice(value);
                let ext = Extent::decode(&arr)?;
                if ext.physical < LOW_RESERVED_BLOCKS || ext.end()? > limit {
                    return Err(FfsError::OutOfRange {
                        what: "extent physical range",
                        value: ext.physical,
                        limit,
                    });
                }
                Extent::logical_end(logical, ext.length)?;
                Ok(())
            })
            .map_err(map_error)?;
        }

        {
            let root = self.roots.directory;
            btree::iterate(&mut self.dev, TREE_DIRECTORY, &root, seed, &mut |key, value| {
                let (dir, _hash, _name) = decode_directory_key(key)?;
                if dir == 0 {
                    return Err(FfsError::Corrupt("directory key inode 0"));
                }
                if value.len() != directory::DIRENT_SIZE {
                    return Err(FfsError::Corrupt("directory value size"));
                }
                let mut arr = [0u8; directory::DIRENT_SIZE];
                arr.copy_from_slice(value);
                let ent = DirEntry::decode(&arr)?;
                if ent.ino == 0 {
                    return Err(FfsError::Corrupt("directory entry inode 0"));
                }
                Ok(())
            })
            .map_err(map_error)?;
        }

        let mut ranges: Vec<(u64, u64)> = Vec::new();
        let mut free_blocks = 0u64;
        {
            let root = self.roots.free;
            btree::iterate(&mut self.dev, TREE_FREE, &root, seed, &mut |key, value| {
                let fe = FreeExtent::decode(key, value)?;
                let end = fe.end()?;
                if fe.start < LOW_RESERVED_BLOCKS || end > limit {
                    return Err(FfsError::OutOfRange {
                        what: "free extent",
                        value: fe.start,
                        limit,
                    });
                }
                if fe.group != FreeExtent::group_of(fe.start) || fe.crosses_group() {
                    return Err(FfsError::Corrupt("free extent crosses a group boundary"));
                }
                ranges.push((fe.start, end));
                free_blocks = free_blocks
                    .checked_add(fe.length as u64)
                    .ok_or(FfsError::Corrupt("free-block count overflows"))?;
                Ok(())
            })
            .map_err(map_error)?;
        }
        ranges.sort_unstable_by_key(|r| r.0);
        let mut prev_end = 0u64;
        for (start, end) in ranges {
            if start < prev_end {
                return Err(Error::Corrupt);
            }
            prev_end = end;
        }
        if free_blocks > self.sb.total_blocks {
            return Err(Error::Corrupt);
        }

        {
            let root = self.roots.checksum;
            btree::iterate(
                &mut self.dev,
                TREE_CHECKSUM,
                &root,
                seed,
                &mut |key, value| {
                    let item = ChecksumItem::decode(key, value)?;
                    for i in 0..ffs2_core::checksum::CHECKSUM_BLOCKS {
                        if item.bitmap & (1 << i) != 0 {
                            let physical = item.physical + i as u64;
                            if physical < LOW_RESERVED_BLOCKS || physical >= limit {
                                return Err(FfsError::OutOfRange {
                                    what: "checksum data block",
                                    value: physical,
                                    limit,
                                });
                            }
                        }
                    }
                    let _ = decode_checksum_key(key)?;
                    Ok(())
                },
            )
            .map_err(map_error)?;
        }

        {
            let root = self.roots.refcount;
            btree::iterate(
                &mut self.dev,
                TREE_REFCOUNT,
                &root,
                seed,
                &mut |key, value| {
                    let rc = Refcount::decode(key, value)?;
                    if rc.physical < LOW_RESERVED_BLOCKS || rc.end()? > limit {
                        return Err(FfsError::OutOfRange {
                            what: "refcount range",
                            value: rc.physical,
                            limit,
                        });
                    }
                    let _ = decode_refcount_key(key)?;
                    Ok(())
                },
            )
            .map_err(map_error)?;
        }

        if let Some(root) = self.roots.xattr {
            btree::iterate(
                &mut self.dev,
                ffs2_core::key::TREE_XATTR,
                &root,
                seed,
                &mut |key, value| {
                    let (ino, namespace, name) =
                        ffs2_core::key::decode_xattr_key(key)?;
                    if ino == 0 {
                        return Err(FfsError::Corrupt("xattr inode 0"));
                    }
                    if value.len() > ffs2_core::xattr::XATTR_RECORD_MAX {
                        return Err(FfsError::Corrupt("xattr record too large"));
                    }
                    let payload =
                        ffs2_core::xattr::decode_record(seed, value)?;
                    if let Some(kind) =
                        ffs2_core::xattr::acl_kind(namespace, name)
                    {
                        let acl = ffs2_core::acl::PosixAcl::decode(payload)?;
                        let _ = kind;
                        let _ = acl;
                    }
                    Ok(())
                },
            )
            .map_err(map_error)?;
        }

        // The root tree itself was walked by Volume::open; re-check its key
        // shape here so a future core change cannot silently accept extras.
        {
            let root = self.root;
            btree::iterate(&mut self.dev, TREE_ROOT, &root, seed, &mut |key, value| {
                let id = decode_root_key(key)?;
                if id == 0 || id > 10 || value.len() != 16 {
                    return Err(FfsError::Corrupt("root tree entry"));
                }
                Ok(())
            })
            .map_err(map_error)?;
        }

        Ok(free_blocks)
    }

    pub fn stat(&mut self, ino: u64) -> Result<Stat, Error> {
        let inode = self.get_inode(ino)?;
        if !inode.is_dir() && !inode.is_file() && !inode.is_symlink() {
            return Err(Error::Unsupported);
        }
        Ok(Stat {
            ino,
            mode: inode.mode,
            uid: inode.uid,
            gid: inode.gid,
            size: inode.size,
            blocks: inode.blocks,
            atime_ns: inode.atime_ns,
            mtime_ns: inode.mtime_ns,
            ctime_ns: inode.ctime_ns,
            btime_ns: inode.btime_ns,
            is_dir: inode.is_dir(),
            nlink: inode.nlink,
        })
    }

    pub fn lookup(&mut self, dir: u64, name: &[u8]) -> Result<Option<Entry>, Error> {
        if name.is_empty()
            || name.len() > ffs2_core::key::MAX_NAME_LEN
            || name.contains(&0)
            || name.contains(&b'/')
        {
            return Err(Error::InvalidName);
        }
        let parent = self.get_inode(dir)?;
        if !parent.is_dir() {
            return Err(Error::NotDirectory);
        }
        let ent = if let Some(w) = self.read_state() {
            w.lookup_name(dir, name).map_err(map_werror)?
        } else {
            self.volume().lookup(dir, name).map_err(map_error)?
        };
        let Some(ent) = ent else { return Ok(None) };
        if ent.ino == 0 {
            return Err(Error::Corrupt);
        }
        let target = self.get_inode(ent.ino)?;
        if !target.is_dir() && !target.is_file() && !target.is_symlink() {
            return Err(Error::Unsupported);
        }
        if let Some(kind) = directory::file_type_from_inode(&target) {
            if kind != ent.file_type {
                return Err(Error::Corrupt);
            }
        }
        Ok(Some(Entry {
            ino: ent.ino,
            file_type: ent.file_type,
            mode: target.mode,
            uid: target.uid,
            gid: target.gid,
            size: target.size,
            mtime_ns: target.mtime_ns,
        }))
    }

    /// Iterate a directory in hash order.  `.`/`..` are synthesized by callers
    /// and never appear here.
    pub fn readdir<F>(&mut self, dir: u64, cb: &mut F) -> Result<usize, Error>
    where
        F: FnMut(u64, &[u8], u8),
    {
        let inode = self.get_inode(dir)?;
        if !inode.is_dir() {
            return Err(Error::NotDirectory);
        }
        if let Some(w) = self.read_state() {
            let mut n = 0usize;
            w.readdir_from(dir, &mut |name, ent| {
                if ent.ino != 0 {
                    cb(ent.ino, name, ent.file_type);
                    n += 1;
                }
            });
            return Ok(n);
        }
        let mut volume = self.volume();
        let n = volume
            .readdir_from(dir, None, &mut |_hash, name, ent| {
                if ent.ino == 0 {
                    return Err(FfsError::Corrupt("directory entry inode 0"));
                }
                cb(ent.ino, name, ent.file_type);
                Ok(())
            })
            .map_err(map_error)?;
        Ok(n)
    }

    pub fn dir_is_empty(&mut self, dir: u64) -> Result<bool, Error> {
        let inode = self.get_inode(dir)?;
        if !inode.is_dir() {
            return Err(Error::NotDirectory);
        }
        if let Some(w) = self.read_state() {
            return Ok(!w.has_dir_children(dir));
        }
        let mut any = false;
        let mut volume = self.volume();
        volume
            .readdir_from(dir, None, &mut |_hash, _name, _ent| {
                any = true;
                Ok(())
            })
            .map_err(map_error)?;
        Ok(!any)
    }

    pub fn read_at(&mut self, ino: u64, offset: u64, out: &mut [u8]) -> Result<usize, Error> {
        let inode = match self.cache.as_ref().filter(|c| c.ino == ino) {
            Some(c) => c.inode,
            None => self.get_inode(ino)?,
        };
        if inode.is_dir() {
            return Err(Error::IsDirectory);
        }
        if !inode.is_file() && !inode.is_symlink() {
            return Err(Error::Unsupported);
        }
        if offset >= inode.size || out.is_empty() {
            return Ok(0);
        }
        let n = core::cmp::min(out.len() as u64, inode.size - offset) as usize;

        if inode.inline_len > 0 {
            let start = offset as usize;
            let len = inode.inline_len as usize;
            if start >= len {
                return Err(Error::Corrupt);
            }
            let take = n.min(len - start);
            out[..take].copy_from_slice(&inode.inline_data[start..start + take]);
            if take < n {
                out[take..n].fill(0);
            }
            return Ok(n);
        }

        let mut cache = self.cache.take();
        if cache.as_ref().map_or(true, |c| c.ino != ino) {
            cache = Some(self.build_cache(ino, &inode)?);
        }
        let cache = cache.unwrap();
        let result = self.read_cached(&inode, &cache, offset, &mut out[..n]);
        self.cache = Some(cache);
        result?;
        Ok(n)
    }

    /// Build the per-file read cache from the writable in-memory state.  A
    /// batch keeps staged inodes/extents/checksums there, and the maps are
    /// already loaded for a writable mount, so this also avoids B-tree walks
    /// for ordinary reads.
    fn build_cache_from_writer(
        w: &Ffs2Writer,
        ino: u64,
        inode: &Inode,
        limit: u64,
    ) -> Result<Cache, Error> {
        let nblocks = (inode.size + BLOCK_SIZE as u64 - 1) / BLOCK_SIZE as u64;
        let extents = w.extents_for(ino);
        for pair in extents.windows(2) {
            let (prev_start, prev) = pair[0];
            let (logical, _) = pair[1];
            if logical < prev_start.saturating_add(prev.length as u64) {
                return Err(map_error(FfsError::DuplicateKey));
            }
        }
        let mut checksums: Vec<(u64, u32)> = Vec::new();
        for &(logical, ext) in &extents {
            let end = Extent::logical_end(logical, ext.length).map_err(map_error)?;
            let phys_end = ext.end().map_err(map_error)?;
            if ext.physical < LOW_RESERVED_BLOCKS || phys_end > limit {
                return Err(map_error(FfsError::OutOfRange {
                    what: "extent physical range",
                    value: ext.physical,
                    limit,
                }));
            }
            if logical >= nblocks || end > nblocks {
                return Err(map_error(FfsError::Corrupt("extent beyond file size")));
            }
            for physical in ext.physical..ext.physical + ext.length as u64 {
                if let Some(&crc) = w.checksums.get(&physical) {
                    checksums.push((physical, crc));
                }
            }
        }
        checksums.sort_unstable_by_key(|x| x.0);
        for pair in checksums.windows(2) {
            if pair[0].0 == pair[1].0 && pair[0].1 != pair[1].1 {
                return Err(map_error(FfsError::Corrupt("conflicting block checksums")));
            }
        }
        checksums.dedup_by_key(|x| x.0);
        Ok(Cache {
            ino,
            inode: *inode,
            extents,
            checksums,
        })
    }

    fn build_cache(&mut self, ino: u64, inode: &Inode) -> Result<Cache, Error> {
        let limit = self.data_limit()?;
        // A writable mount already has the staged inode/extent/checksum maps
        // in memory; building from them avoids B-tree walks for every read.
        if let Some(w) = self.read_state() {
            return Self::build_cache_from_writer(w, ino, inode, limit);
        }
        let nblocks = (inode.size + BLOCK_SIZE as u64 - 1) / BLOCK_SIZE as u64;
        self.ensure_meta_index()?;
        let index = self.meta.as_ref().ok_or(Error::Io)?;
        let extents = index.extents.get(&ino).cloned().unwrap_or_default();
        for pair in extents.windows(2) {
            let (prev_start, prev) = pair[0];
            let (logical, _) = pair[1];
            if logical < prev_start.saturating_add(prev.length as u64) {
                return Err(map_error(FfsError::DuplicateKey));
            }
        }
        for &(logical, ext) in &extents {
            let end = Extent::logical_end(logical, ext.length).map_err(map_error)?;
            if logical >= nblocks || end > nblocks {
                return Err(map_error(FfsError::Corrupt("extent beyond file size")));
            }
        }
        let mut checksums: Vec<(u64, u32)> = Vec::new();
        for &(_, ext) in &extents {
            let physical = ext.physical;
            let end = physical + ext.length as u64;
            let first = index
                .checksums
                .partition_point(|&(block, _)| block < physical);
            for &(block, crc) in &index.checksums[first..] {
                if block >= end {
                    break;
                }
                checksums.push((block, crc));
            }
        }
        checksums.sort_unstable_by_key(|x| x.0);
        Ok(Cache {
            ino,
            inode: *inode,
            extents,
            checksums,
        })
    }

    fn ensure_meta_index(&mut self) -> Result<(), Error> {
        if self.meta.is_some() {
            return Ok(());
        }
        let seed = self.sb.checksum_seed;
        let limit = self.data_limit()?;
        let mut extents: BTreeMap<u64, Vec<(u64, Extent)>> = BTreeMap::new();
        {
            let root = self.roots.extent;
            btree::iterate(&mut self.dev, TREE_EXTENT, &root, seed, &mut |key, value| {
                let (key_ino, logical) = decode_extent_key(key)?;
                if value.len() != EXTENT_SIZE {
                    return Err(FfsError::Corrupt("extent value size"));
                }
                let mut arr = [0u8; EXTENT_SIZE];
                arr.copy_from_slice(value);
                let ext = Extent::decode(&arr)?;
                if ext.physical < LOW_RESERVED_BLOCKS || ext.end()? > limit {
                    return Err(FfsError::OutOfRange {
                        what: "extent physical range",
                        value: ext.physical,
                        limit,
                    });
                }
                let _ = Extent::logical_end(logical, ext.length)?;
                extents
                    .entry(key_ino)
                    .or_insert_with(Vec::new)
                    .push((logical, ext));
                Ok(())
            })
            .map_err(map_error)?;
        }
        let mut checksums: Vec<(u64, u32)> = Vec::new();
        {
            let root = self.roots.checksum;
            btree::iterate(&mut self.dev, TREE_CHECKSUM, &root, seed, &mut |key, value| {
                let item = ChecksumItem::decode(key, value)?;
                for i in 0..ffs2_core::checksum::CHECKSUM_BLOCKS {
                    if item.bitmap & (1 << i) != 0 {
                        checksums.push((item.physical + i as u64, item.crcs[i]));
                    }
                }
                Ok(())
            })
            .map_err(map_error)?;
        }
        checksums.sort_unstable_by_key(|x| x.0);
        for pair in checksums.windows(2) {
            if pair[0].0 == pair[1].0 && pair[0].1 != pair[1].1 {
                return Err(map_error(FfsError::Corrupt(
                    "conflicting block checksums",
                )));
            }
        }
        checksums.dedup_by_key(|x| x.0);
        self.meta = Some(MetaIndex { extents, checksums });
        Ok(())
    }

    fn read_cached(
        &mut self,
        _inode: &Inode,
        cache: &Cache,
        offset: u64,
        out: &mut [u8],
    ) -> Result<(), Error> {
        let seed = self.sb.checksum_seed;
        let n = out.len();
        let mut done = 0usize;
        while done < n {
            let pos = offset + done as u64;
            let logical = pos / BLOCK_SIZE as u64;
            let within = (pos % BLOCK_SIZE as u64) as usize;
            let take = core::cmp::min(BLOCK_SIZE - within, n - done);
            let Some((start, ext)) = cache.extent_at(logical) else {
                out[done..done + take].fill(0);
                done += take;
                continue;
            };
            if ext.flags & EXTENT_UNWRITTEN != 0 {
                out[done..done + take].fill(0);
                done += take;
                continue;
            }
            let physical = ext.physical + (logical - start);
            // Coalesce physically contiguous blocks from this point, bounded
            // by the remaining request and the 64 KiB window.  Adjacent
            // extents that happen to be contiguous are merged too.
            let need = (within + (n - done) + BLOCK_SIZE - 1) / BLOCK_SIZE;
            let max_run = need.min(READ_BATCH_BLOCKS);
            let mut run = 1usize;
            while run < max_run {
                let l = logical + run as u64;
                let Some((s2, e2)) = cache.extent_at(l) else { break };
                if e2.flags & EXTENT_UNWRITTEN != 0 {
                    break;
                }
                if e2.physical + (l - s2) != physical + run as u64 {
                    break;
                }
                run += 1;
            }
            let bytes = run * BLOCK_SIZE;
            self.dev
                .read_block_range(physical, &mut self.read_buf[..bytes])
                .map_err(|_| Error::Io)?;
            for i in 0..run {
                let block = &self.read_buf[i * BLOCK_SIZE..(i + 1) * BLOCK_SIZE];
                let computed = crc32c_seeded(seed, block);
                let p = physical + i as u64;
                match cache.crc_for(p) {
                    Some(stored) if stored == computed => {}
                    Some(_) | None => return Err(Error::Corrupt),
                }
                let l = logical + i as u64;
                if let Some((_, e2)) = cache.extent_at(l) {
                    if e2.length == 1 && e2.checksum != 0 && e2.checksum != computed {
                        return Err(Error::Corrupt);
                    }
                }
            }
            // Consume the whole coalesced run, not just its first block.
            // Advancing by one block here re-read the same 16-block window for
            // each 4 KiB page of a large read, multiplying device traffic by
            // the batch size (the `pkg check` read amplification).
            let copy = core::cmp::min(run * BLOCK_SIZE - within, n - done);
            out[done..done + copy].copy_from_slice(&self.read_buf[within..within + copy]);
            done += copy;
        }
        Ok(())
    }
}
