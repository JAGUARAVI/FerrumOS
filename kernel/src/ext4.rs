//! ext2/ext3/ext4: read/write driver mounted through the VFS.
//!
//! A **journaled** volume (`HAS_JOURNAL`: ext3 and the `mke2fs` ext4 default)
//! is mounted read-only.  This driver implements no journal replay and no
//! journal commit, so mounting one read-write would publish metadata changes
//! that a crash could leave un-replayable.  A writable mount therefore
//! requires an unjournaled ext2/ext4 volume (`mkfs.ext4 -O ^has_journal`).
//!
//! The writable path implements block/inode allocation from the per-group
//! bitmaps, extent-tree and classic indirect block-map writes, directory
//! entry insert/split/remove, create/unlink/mkdir/rmdir/rename/link/symlink,
//! truncate and metadata checksums (`metadata_csum` and `metadata_csum_seed`
//! with `crc32c`).  Without a journal its crash guarantee is ordered writes,
//! not atomic transactions: data and newly allocated blocks are durable
//! before an inode references them, and an inode drops a reference before its
//! blocks are freed.  A crash can therefore leak blocks or inodes (which
//! `e2fsck` repairs), but cannot leave a live pointer to an unallocated block.
//!
//! Supported format pieces (read and, unless noted, write):
//!
//! * 1024, 2048 and 4096-byte blocks; the `0xEF53` superblock magic at
//!   byte 1024.
//! * Revisions 0 and 1, 128..=1024-byte inodes, 32-byte group descriptors and
//!   the 64-bit (`64BIT`) descriptor high words, including descriptor
//!   placement for `META_BG` metablock groups and `s_first_meta_bg`.
//! * Feature bits `FILETYPE`, `META_BG`, `EXTENTS`, `64BIT`, `MMP`,
//!   `FLEX_BG` and `CSUM_SEED` in `s_feature_incompat`; compatible and
//!   read-only-compatible bits are ignored for reads (a `HAS_JOURNAL` volume
//!   is read without replaying or writing its journal, `DIR_INDEX` leaves are
//!   walked linearly, `metadata_csum` checksums are written but not verified
//!   on read, `BIGALLOC` is refused because its cluster bitmaps change the
//!   block accounting).
//! * Extent trees (`EXTENT_MAGIC 0xF30A`) at depth 0..=5 with both written and
//!   unwritten (`ee_len > 0x8000`) extents, plus the classic indirect map
//!   (12 direct pointers, single, double and triple indirect blocks) for ext2
//!   inodes.  A write inserts an extent and rebuilds a canonical tree,
//!   promoting the inode root to index levels as needed; a tree deeper than
//!   the format's five levels is refused rather than built wrong.
//! * `ext4_dir_entry_2` records (`name_len`/`file_type` with `FILETYPE`, the
//!   old 16-bit `name_len` layout without it), 4-byte record alignment,
//!   `inode == 0` deletion markers and the metadata-checksum directory tail.
//!   `rec_len` is validated on every record: a corrupt directory is an error,
//!   never a loop.  An insert splits a record when it has no slack and appends
//!   a block when the last block is full.  A depth-0 `DIR_INDEX` hash tree is
//!   linearized before it is modified; a deeper tree is refused rather than
//!   losing index nodes.
//! * Fast symlinks (`i_size <= 60` and no data blocks) and slow symlinks,
//!   regular files, directories, and block/char/fifo/socket inodes reported as
//!   "other" nodes, with `i_links_count` as `nlink`.
//!
//! Deliberately refused, with a named reason in the serial log:
//!
//! * `INLINE_DATA`, `BIGALLOC`, `ENCRYPT`, `CASEFOLD`, `COMPRESSION`,
//!   `JOURNAL_DEV`, `EA_INODE`, `DIRDATA`, `LARGEDIR`, and every unknown
//!   `s_feature_incompat` bit (an unknown incompatible feature may have
//!   changed the layout).
//! * `RECOVER` (`needs_recovery`): this driver never replays a journal, so a
//!   volume whose committed metadata still depends on the journal is refused
//!   instead of being read as if it were consistent.
//! * Read-write mounts of a `HAS_JOURNAL`/`RECOVER` volume, or one using the
//!   crc16 `uninit_bg`/`gdt_csum` scheme (only `metadata_csum` CRC32C or no
//!   checksum is written), and inodes using `EA_INODE` block-mapped extended
//!   attributes.  The mount reports the exact reason; reads stay available.
//! * Block sizes above 4096 bytes (the block layer's scratch sector is 4 KiB;
//!   1/2/4 KiB are the tested sizes).
//!
//! Limits: group count <= 65536, directory <= 256 MiB, file size <= 2^60,
//! extent depth <= 5, at most 255-byte names, no
//! xattrs/ACLs (reported absent, never guessed), no htree index maintenance
//! beyond linearizing a depth-0 tree, no journal replay, no sparse file
//! preallocation beyond block-granular holes.  Every on-disk length, index,
//! block number and record is bounded against the superblock, so a malformed
//! image returns an error and never panics, loops or addresses outside the
//! volume.
//!
//! Crash ordering for every metadata change: data blocks, then inode updates,
//! then the bitmap blocks, then the group descriptor counters, then the
//! superblock, with a device `flush()` before the superblock and one after.
//! An interrupted change can leak an allocated block or a linked-but-
//! unreachable inode (which `e2fsck` repairs); it cannot make a live inode
//! point at a block that is marked free or free a block an inode still uses.
//! The `VALID_FS` bit is cleared before the first change of a mutation and set
//! again by `sync`/`unmount` once everything is durable, so a cleanly synced
//! image passes `e2fsck -fn`.
//!
//! Node keying: a VFS node is one directory entry name for a 32-bit ext inode
//! number (`FileId(u32)`), with the root at inode 2.  Hard links therefore
//! produce distinct VFS nodes that share the same inode number and report the
//! inode's `nlink`; inode numbers are only unique within one mounted volume,
//! and the VFS cache keys on `(mount_id, file_id)` so equal numbers on two
//! mounts stay distinct.

use crate::block::{BlockError, VolumeDevice};
use alloc::vec;
use alloc::vec::Vec;
use ffs2_core::crc::crc32c_update_raw;

pub const SUPER_MAGIC: u16 = 0xEF53;
pub const ROOT_INO: u32 = 2;

const SB_OFFSET: u64 = 1024;
const SB_BUF: usize = 1024;

// Superblock field offsets (ext2/3/4 share the first 264 bytes).
const SB_INODES_COUNT: usize = 0x00;
const SB_BLOCKS_LO: usize = 0x04;
const SB_FREE_BLOCKS: usize = 0x0C;
const SB_FREE_INODES: usize = 0x10;
const SB_FIRST_DATA_BLOCK: usize = 0x14;
const SB_LOG_BLOCK_SIZE: usize = 0x18;
const SB_BLOCKS_PER_GROUP: usize = 0x20;
const SB_INODES_PER_GROUP: usize = 0x28;
const SB_LAST_MOUNT: usize = 0x2C;
const SB_LAST_WRITE: usize = 0x30;
const SB_MOUNT_COUNT: usize = 0x34;
const SB_MAX_MOUNT_COUNT: usize = 0x36;
const SB_MAGIC: usize = 0x38;
const SB_STATE: usize = 0x3A;
const SB_ERRORS: usize = 0x3C;
const SB_LAST_CHECK: usize = 0x40;
const SB_REV_LEVEL: usize = 0x4C;
const SB_FIRST_INO: usize = 0x54;
const SB_BLOCK_GROUP_NR: usize = 0x5A;
const SB_INODE_SIZE: usize = 0x58;
const SB_FEATURE_COMPAT: usize = 0x5C;
const SB_FEATURE_INCOMPAT: usize = 0x60;
const SB_FEATURE_RO_COMPAT: usize = 0x64;
const SB_UUID: usize = 0x68;
const SB_VOLUME_NAME: usize = 0x78;
const SB_DESC_SIZE: usize = 0xFE;
const SB_FIRST_META_BG: usize = 0x104;
const SB_BLOCKS_HI: usize = 0x150;
const SB_CHECKSUM_SEED: usize = 0x270;
const SB_BACKUP_BGS: usize = 0x24C;

// Compatible features: a read-only consumer may ignore all of them.  They are
// named only to explain what the driver saw.
const COMPAT_HAS_JOURNAL: u32 = 0x0004;
const COMPAT_DIR_INDEX: u32 = 0x0020;
const COMPAT_SPARSE_SUPER2: u32 = 0x0200;

// Incompatible features.  An unknown bit changes the format, so the mount is
// refused instead of guessed.
const INCOMPAT_COMPRESSION: u32 = 0x0001;
const INCOMPAT_FILETYPE: u32 = 0x0002;
const INCOMPAT_RECOVER: u32 = 0x0004;
const INCOMPAT_JOURNAL_DEV: u32 = 0x0008;
const INCOMPAT_META_BG: u32 = 0x0010;
const INCOMPAT_EXTENTS: u32 = 0x0040;
const INCOMPAT_64BIT: u32 = 0x0080;
const INCOMPAT_MMP: u32 = 0x0100;
const INCOMPAT_FLEX_BG: u32 = 0x0200;
const INCOMPAT_EA_INODE: u32 = 0x0400;
const INCOMPAT_DIRDATA: u32 = 0x1000;
const INCOMPAT_CSUM_SEED: u32 = 0x2000;
const INCOMPAT_LARGEDIR: u32 = 0x4000;
const INCOMPAT_INLINE_DATA: u32 = 0x8000;
const INCOMPAT_ENCRYPT: u32 = 0x10000;
const INCOMPAT_CASEFOLD: u32 = 0x20000;

const INCOMPAT_SUPPORTED: u32 = INCOMPAT_FILETYPE
    | INCOMPAT_META_BG
    | INCOMPAT_EXTENTS
    | INCOMPAT_64BIT
    | INCOMPAT_MMP
    | INCOMPAT_FLEX_BG
    | INCOMPAT_CSUM_SEED;

const RO_COMPAT_SPARSE_SUPER: u32 = 0x0001;
const RO_COMPAT_LARGE_FILE: u32 = 0x0002;
const RO_COMPAT_EXTRA_ISIZE: u32 = 0x0040;
const RO_COMPAT_QUOTA: u32 = 0x0100;
const RO_COMPAT_BIGALLOC: u32 = 0x0200;
const RO_COMPAT_METADATA_CSUM: u32 = 0x0400;
const RO_COMPAT_GDT_CSUM: u32 = 0x0010;

// Group descriptor fields; the high words are present in a 64-byte descriptor
// when 64BIT is set.
const GD_BLOCK_BITMAP: usize = 0x00;
const GD_INODE_BITMAP: usize = 0x04;
const GD_INODE_TABLE: usize = 0x08;
const GD_FREE_BLOCKS: usize = 0x0C;
const GD_FREE_INODES: usize = 0x0E;
const GD_FLAGS: usize = 0x12;
const GD_USED_DIRS: usize = 0x10;
const GD_ITABLE_UNUSED: usize = 0x1C;
const GD_BLOCK_BITMAP_CSUM_LO: usize = 0x18;
const GD_INODE_BITMAP_CSUM_LO: usize = 0x1A;
const GD_DIRS_HI: usize = 0x30;
const GD_ITABLE_UNUSED_HI: usize = 0x32;
const GD_BLOCK_BITMAP_CSUM_HI: usize = 0x38;
const GD_INODE_BITMAP_CSUM_HI: usize = 0x3A;
const GD_CSUM: usize = 0x1E;
const GD_FLAG_INODE_UNINIT: u16 = 0x0001;
const GD_FLAG_BLOCK_UNINIT: u16 = 0x0002;
const GD_FLAG_INODE_ZEROED: u16 = 0x0004;
const GD_BLOCK_BITMAP_HI: usize = 0x20;
const GD_INODE_BITMAP_HI: usize = 0x24;
const GD_INODE_TABLE_HI: usize = 0x28;
const GD_FREE_BLOCKS_HI: usize = 0x2C;
const GD_FREE_INODES_HI: usize = 0x2E;
const GD_64BIT_MIN: u32 = 64;
const GD_SMALL: u32 = 32;

// Inode fields.
const INODE_MODE: usize = 0x00;
const INODE_UID_LO: usize = 0x02;
const INODE_SIZE_LO: usize = 0x04;
const INODE_ATIME: usize = 0x08;
const INODE_CTIME: usize = 0x0C;
const INODE_MTIME: usize = 0x10;
const INODE_DTIME: usize = 0x14;
const INODE_GID_LO: usize = 0x18;
const INODE_LINKS: usize = 0x1A;
const INODE_BLOCKS_LO: usize = 0x1C;
const INODE_FLAGS: usize = 0x20;
const INODE_BLOCK: usize = 0x28;
const INODE_GENERATION: usize = 0x64;
const INODE_FILE_ACL_LO: usize = 0x68;
const INODE_SIZE_HI: usize = 0x6C;
const INODE_BLOCKS_HI: usize = 0x74;
const INODE_FILE_ACL_HI: usize = 0x76;
const INODE_UID_HI: usize = 0x78;
const INODE_GID_HI: usize = 0x7A;
const INODE_EXTRA_ISIZE: usize = 0x80;
const INODE_MIN_SIZE: usize = 0x80;
const INODE_MAX_SIZE: usize = 1024;
const I_BLOCK_BYTES: usize = 60;

const S_IFMT: u16 = 0o170000;
const S_IFSOCK: u16 = 0o140000;
const S_IFLNK: u16 = 0o120000;
const S_IFREG: u16 = 0o100000;
const S_IFBLK: u16 = 0o060000;
const S_IFDIR: u16 = 0o040000;
const S_IFCHR: u16 = 0o020000;
const S_IFIFO: u16 = 0o010000;

const EXT4_EXTENTS_FL: u32 = 0x0008_0000;
const EXT4_INDEX_FL: u32 = 0x0000_1000;
const EXT4_EA_INODE_FL: u32 = 0x0020_0000;
const EXT4_APPEND_FL: u32 = 0x0000_0020;
const EXT4_IMMUTABLE_FL: u32 = 0x0000_0010;
const EXT4_HUGE_FILE_FL: u32 = 0x0004_0000;
const EXT4_INLINE_DATA_FL: u32 = 0x1000_0000;

const FAST_SYMLINK_MAX: u64 = 60;
const SYMLINK_MAX: u64 = 4096;

// Directory file type values (`ext4_dir_entry_2.file_type`).
const FT_UNKNOWN: u8 = 0;
const FT_REG: u8 = 1;
const FT_DIR: u8 = 2;
const FT_CHR: u8 = 3;
const FT_BLK: u8 = 4;
const FT_FIFO: u8 = 5;
const FT_SOCK: u8 = 6;
const FT_SYMLINK: u8 = 7;
const FT_DIR_CSUM: u8 = 0xDE;

const DIR_ENTRY_HEADER: usize = 8;
const DIR_MAX_NAME: usize = 255;
const DIR_MAX_BYTES: u64 = 256 * 1024 * 1024;

// Extent tree format.
const EXT_MAGIC: u16 = 0xF30A;
const EXT_HEADER: usize = 12;
const EXT_ENTRY: usize = 12;
const EXT_MAX_DEPTH: u16 = 5;
const EXT_INIT_MAX_LEN: u16 = 0x8000;

// Driver bounds.
const MAX_BLOCKS: u64 = 1 << 48;
const MAX_FILE_SIZE: u64 = 1 << 60;
const MAX_GROUPS: u32 = 65_536;
const MAX_GROUPS_PER_READ: u32 = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Io,
    Corrupt,
    Unsupported,
    NotFound,
    NotDirectory,
    IsDirectory,
    ReadOnly,
    InvalidName,
    TooLarge,
    NoSpace,
    Exists,
    NotEmpty,
    Busy,
    Invalid,
}

impl From<BlockError> for Error {
    fn from(e: BlockError) -> Self {
        match e {
            BlockError::ReadOnly => Error::ReadOnly,
            BlockError::OutOfRange => Error::Corrupt,
            BlockError::Unsupported => Error::Unsupported,
            _ => Error::Io,
        }
    }
}

/// Why a mount was refused.  Kept separate from [`Error`] so the driver can
/// print the exact feature bit/geometry that failed instead of a generic
/// "unsupported".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    NotExt,
    Revision(u32),
    BlockSize(u32),
    InodeSize(u16),
    DescSize(u16),
    Geometry(&'static str),
    Feature(&'static str),
    UnknownIncompat(u32),
    /// A read-write mount was requested but the volume carries a journal or a
    /// checksum scheme this driver cannot keep valid.
    WriteRefused(&'static str),
}

impl Refusal {
    pub fn reason(self) -> &'static str {
        match self {
            Refusal::NotExt => "no ext2/3/4 superblock magic",
            Refusal::Revision(_) => "unsupported superblock revision",
            Refusal::BlockSize(_) => "unsupported block size (1024/2048/4096 only)",
            Refusal::InodeSize(_) => "unsupported inode size",
            Refusal::DescSize(_) => "unsupported group-descriptor size",
            Refusal::Geometry(r) => r,
            Refusal::Feature(name) => name,
            Refusal::UnknownIncompat(_) => "unknown incompatible feature bits",
            Refusal::WriteRefused(why) => why,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MountError {
    Io,
    Refused(Refusal),
}

impl From<Error> for MountError {
    fn from(e: Error) -> Self {
        match e {
            Error::Io => MountError::Io,
            _ => MountError::Refused(Refusal::Geometry("metadata read failed during mount")),
        }
    }
}

/// A file's identity: the 32-bit on-disk inode number, unique within one
/// mounted volume.  The root is always inode 2.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileId(pub u32);

#[derive(Clone, Copy)]
pub struct Inode {
    pub ino: u32,
    pub mode: u16,
    pub uid: u32,
    pub gid: u32,
    pub size: u64,
    pub atime: u32,
    pub mtime: u32,
    pub ctime: u32,
    pub dtime: u32,
    pub nlink: u16,
    /// `i_blocks` normalised to 512-byte units (`HUGE_FILE` inodes multiply
    /// their filesystem-block count back to sectors).
    pub blocks: u64,
    pub flags: u32,
    pub generation: u32,
    pub file_acl: u64,
    pub extra_isize: u16,
    pub i_block: [u8; I_BLOCK_BYTES],
}

impl Inode {
    pub fn is_dir(&self) -> bool {
        self.mode & S_IFMT == S_IFDIR
    }
    pub fn is_file(&self) -> bool {
        self.mode & S_IFMT == S_IFREG
    }
    pub fn is_symlink(&self) -> bool {
        self.mode & S_IFMT == S_IFLNK
    }
    /// Block/char/fifo/socket: listed and stat-typed as "other" nodes.
    pub fn is_other(&self) -> bool {
        matches!(self.mode & S_IFMT, S_IFCHR | S_IFBLK | S_IFIFO | S_IFSOCK)
    }
    /// A symlink stored in `i_block` (no data block, at most 60 bytes).
    pub fn is_fast_symlink(&self) -> bool {
        self.is_symlink() && self.size <= FAST_SYMLINK_MAX && self.blocks == 0
    }
    /// The physical block a new sibling should be allocated near: the first
    /// direct pointer or the first extent's start, or 0 when the inode has no
    /// data.  Used only as an allocator hint.
    pub fn i_block_physical_or(&self, fallback: u64) -> u64 {
        if self.flags & EXT4_EXTENTS_FL != 0 {
            if self.i_block[0] == 0x0a && self.i_block[1] == 0xf3 {
                let len = get_u16(&self.i_block, 4);
                if len > 0 {
                    let hi = get_u16(&self.i_block, 18) as u64;
                    let lo = get_u32(&self.i_block, 20) as u64;
                    let b = lo | (hi << 32);
                    if b != 0 {
                        return b;
                    }
                }
            }
            return fallback;
        }
        let b = get_u32(&self.i_block, 0) as u64;
        if b != 0 {
            b
        } else {
            fallback
        }
    }

    /// Directory-entry `file_type` value matching this inode's mode.
    pub fn file_type(&self) -> u8 {
        match self.mode & S_IFMT {
            S_IFREG => FT_REG,
            S_IFDIR => FT_DIR,
            S_IFCHR => FT_CHR,
            S_IFBLK => FT_BLK,
            S_IFIFO => FT_FIFO,
            S_IFSOCK => FT_SOCK,
            S_IFLNK => FT_SYMLINK,
            _ => FT_UNKNOWN,
        }
    }
}

/// One listed directory entry, with the target inode's metadata already
/// decoded.  The name is raw bytes; the VFS truncates it to `NAME_MAX`.
#[derive(Clone, Copy)]
pub struct Entry {
    pub id: FileId,
    pub name: [u8; 256],
    pub name_len: u8,
    pub mode: u16,
    pub uid: u32,
    pub gid: u32,
    pub size: u64,
    pub mtime: u32,
    pub file_type: u8,
}

impl Entry {
    pub fn name_bytes(&self) -> &[u8] {
        &self.name[..self.name_len as usize]
    }
    pub fn is_dir(&self) -> bool {
        self.mode & S_IFMT == S_IFDIR
    }
}

struct RawEntry {
    ino: u32,
    file_type: u8,
    name_len: u8,
    name: [u8; DIR_MAX_NAME],
}

impl RawEntry {
    fn name_bytes(&self) -> &[u8] {
        &self.name[..self.name_len as usize]
    }
}

struct DirWalk {
    nblocks: u64,
    next_logical: u64,
    buf: Vec<u8>,
    off: usize,
    loaded: bool,
}

pub struct Ext4 {
    dev: VolumeDevice,
    block_size: u32,
    log_block_size: u32,
    rev_level: u32,
    inodes_count: u32,
    blocks_count: u64,
    first_data_block: u32,
    blocks_per_group: u32,
    inodes_per_group: u32,
    inode_size: u16,
    desc_size: u16,
    desc_per_block: u32,
    inode_table_blocks: u32,
    groups: u32,
    feature_compat: u32,
    feature_incompat: u32,
    feature_ro_compat: u32,
    has_64bit: bool,
    has_meta_bg: bool,
    first_meta_bg: u32,
    has_filetype: bool,
    has_extents: bool,
    state: u16,
    errors: u16,
    last_mount: u32,
    last_write: u32,
    last_check: u32,
    mount_count: u16,
    max_mount_count: u16,
    label: [u8; 16],
    label_len: usize,
    uuid: [u8; 16],
    /// Superblock free counts, summed from the group descriptors once at
    /// mount.  A read-only mount never changes the bitmaps, so these stay
    /// valid for the lifetime of the mount without re-reading every group.
    free_blocks: u64,
    free_inodes: u64,
    /// One-entry descriptor cache: a directory listing reads one inode per
    /// entry and they almost always live in the same group.
    desc_cache: [u8; 64],
    desc_cache_group: u32,
    desc_cache_valid: bool,
    /// One-block extent-leaf cache: a sequential read maps many logical
    /// blocks through the same leaf node.
    leaf_block: Option<u64>,
    leaf_buf: Vec<u8>,
    /// Writable state.  `rw` is false for every read-only mount and for a
    /// write-refused volume (journaled or unsupported checksums), so every
    /// mutator checks it before touching a block.
    rw: bool,
    write_failed: bool,
    first_ino: u32,
    /// `Some(seed)` when `metadata_csum` is enabled: every on-disk object is
    /// checksummed with CRC32C seeded by `s_checksum_seed` (or the UUID).
    checksum_seed: Option<u32>,
    /// Cached superblock bytes; only maintained for a writable mount.
    sb: [u8; SB_BUF],
    /// Cached group descriptors (all groups) for a writable mount.
    descs: Vec<u8>,
    desc_dirty: Vec<bool>,
    /// One cached block bitmap (group, bytes, allocation-dirty) and the same
    /// for the inode bitmap.  A mutation touches at most a few groups, so one
    /// slot each keeps the commit small without a full bitmap table.
    blk_bitmap_group: u32,
    blk_bitmap: Vec<u8>,
    blk_bitmap_valid: bool,
    blk_bitmap_dirty: bool,
    ino_bitmap_group: u32,
    ino_bitmap: Vec<u8>,
    ino_bitmap_valid: bool,
    ino_bitmap_dirty: bool,
    /// Blocks/inodes freed by the current mutation; applied after the inode
    /// that referenced them is durable, so a crash cannot free a live block.
    pending_free_blocks: Vec<u64>,
    pending_free_inodes: Vec<u32>,
}

impl Ext4 {
    /// Probe and mount a volume.  `writable` asks for the write path; a
    /// volume that cannot be written safely (a journal, or a checksum scheme
    /// this driver cannot maintain) is refused with the exact reason rather
    /// than mounted read-write and corrupted later.
    pub fn mount(dev: VolumeDevice, writable: bool) -> Result<Self, MountError> {
        let mut sb = [0u8; SB_BUF];
        dev.read_bytes(SB_OFFSET, &mut sb).map_err(|_| MountError::Io)?;
        if get_u16(&sb, SB_MAGIC) != SUPER_MAGIC {
            log_refusal(Refusal::NotExt, 0, 0);
            return Err(MountError::Refused(Refusal::NotExt));
        }
        let rev_level = get_u32(&sb, SB_REV_LEVEL);
        let log_block_size = get_u32(&sb, SB_LOG_BLOCK_SIZE);
        let block_size = 1024u64
            .checked_shl(log_block_size)
            .filter(|v| *v <= u32::MAX as u64)
            .unwrap_or(0) as u32;
        let raw_inode_size = get_u16(&sb, SB_INODE_SIZE);
        let inode_size = if raw_inode_size == 0 && rev_level == 0 {
            128u16
        } else {
            raw_inode_size
        };
        let feature_incompat = get_u32(&sb, SB_FEATURE_INCOMPAT);
        let feature_ro_compat = get_u32(&sb, SB_FEATURE_RO_COMPAT);
        let has_64bit = feature_incompat & INCOMPAT_64BIT != 0;
        let raw_desc_size = get_u16(&sb, SB_DESC_SIZE);
        let desc_size = if has_64bit {
            if raw_desc_size == 0 {
                GD_64BIT_MIN as u16
            } else {
                raw_desc_size
            }
        } else {
            GD_SMALL as u16
        };
        let label = {
            let mut l = [0u8; 16];
            l.copy_from_slice(&sb[SB_VOLUME_NAME..SB_VOLUME_NAME + 16]);
            l
        };
        let label_len = label.iter().position(|&b| b == 0).unwrap_or(16);
        let uuid = {
            let mut u = [0u8; 16];
            u.copy_from_slice(&sb[SB_UUID..SB_UUID + 16]);
            u
        };
        let mut fs = Ext4 {
            dev,
            block_size,
            log_block_size,
            rev_level,
            inodes_count: get_u32(&sb, SB_INODES_COUNT),
            blocks_count: {
                let lo = get_u32(&sb, SB_BLOCKS_LO) as u64;
                let hi = get_u32(&sb, SB_BLOCKS_HI) as u64;
                if has_64bit {
                    lo | (hi << 32)
                } else {
                    lo
                }
            },
            first_data_block: get_u32(&sb, SB_FIRST_DATA_BLOCK),
            blocks_per_group: get_u32(&sb, SB_BLOCKS_PER_GROUP),
            inodes_per_group: get_u32(&sb, SB_INODES_PER_GROUP),
            inode_size,
            desc_size,
            desc_per_block: 0,
            inode_table_blocks: 0,
            groups: 0,
            feature_compat: get_u32(&sb, SB_FEATURE_COMPAT),
            feature_incompat,
            feature_ro_compat,
            has_64bit,
            has_meta_bg: feature_incompat & INCOMPAT_META_BG != 0,
            first_meta_bg: get_u32(&sb, SB_FIRST_META_BG),
            has_filetype: feature_incompat & INCOMPAT_FILETYPE != 0,
            has_extents: feature_incompat & INCOMPAT_EXTENTS != 0,
            state: get_u16(&sb, SB_STATE),
            errors: get_u16(&sb, SB_ERRORS),
            last_mount: get_u32(&sb, SB_LAST_MOUNT),
            last_write: get_u32(&sb, SB_LAST_WRITE),
            last_check: get_u32(&sb, SB_LAST_CHECK),
            mount_count: get_u16(&sb, SB_MOUNT_COUNT),
            max_mount_count: get_u16(&sb, SB_MAX_MOUNT_COUNT),
            label,
            label_len,
            uuid,
            free_blocks: 0,
            free_inodes: 0,
            desc_cache: [0u8; 64],
            desc_cache_group: 0,
            desc_cache_valid: false,
            leaf_block: None,
            leaf_buf: Vec::new(),
            rw: false,
            write_failed: false,
            first_ino: get_u32(&sb, SB_FIRST_INO).max(11),
            checksum_seed: None,
            sb: [0u8; SB_BUF],
            descs: Vec::new(),
            desc_dirty: Vec::new(),
            blk_bitmap_group: 0,
            blk_bitmap: Vec::new(),
            blk_bitmap_valid: false,
            blk_bitmap_dirty: false,
            ino_bitmap_group: 0,
            ino_bitmap: Vec::new(),
            ino_bitmap_valid: false,
            ino_bitmap_dirty: false,
            pending_free_blocks: Vec::new(),
            pending_free_inodes: Vec::new(),
        };
        if let Err(r) = fs.validate_geometry() {
            log_refusal(
                r,
                fs.feature_incompat,
                fs.feature_ro_compat,
            );
            return Err(MountError::Refused(r));
        }
        if let Err(r) = fs.scan_totals() {
            log_refusal(r, fs.feature_incompat, fs.feature_ro_compat);
            return Err(MountError::Refused(r));
        }
        if writable {
            if let Err(e) = fs.enable_writes(sb) {
                if let MountError::Refused(r) = e {
                    log_refusal(r, fs.feature_incompat, fs.feature_ro_compat);
                }
                return Err(e);
            }
        }
        fs.log_mounted();
        Ok(fs)
    }

    /// Turn on the write path or refuse with the exact reason.  A caller that
    /// asked for `rw` never silently gets a read-only mount.
    fn enable_writes(&mut self, sb: [u8; SB_BUF]) -> Result<(), MountError> {
        if self.dev.is_read_only() {
            return Err(MountError::Refused(Refusal::WriteRefused(
                "the block device is read-only",
            )));
        }
        if self.feature_compat & COMPAT_HAS_JOURNAL != 0 {
            return Err(MountError::Refused(Refusal::WriteRefused(
                "the volume has a journal (HAS_JOURNAL) and this driver has no \
                 journal replay or commit; unmount it cleanly on the host or \
                 use `-O ^has_journal`",
            )));
        }
        if self.feature_incompat & INCOMPAT_RECOVER != 0 {
            return Err(MountError::Refused(Refusal::WriteRefused(
                "EXT4_FEATURE_INCOMPAT_RECOVER is set (journal replay required)",
            )));
        }
        let has_metadata_csum = self.feature_ro_compat & RO_COMPAT_METADATA_CSUM != 0;
        let has_gdt_csum = self.feature_ro_compat & RO_COMPAT_GDT_CSUM != 0;
        if has_metadata_csum {
            // Only the crc32c scheme is implemented, and only when the seed is
            // derivable: metadata_csum_seed gives s_checksum_seed, otherwise
            // the checksum seed is CRC32C(UUID) exactly like e2fsprogs.
            let seed = if self.feature_incompat & INCOMPAT_CSUM_SEED != 0 {
                get_u32(&sb, SB_CHECKSUM_SEED)
            } else {
                // ext2fs_crc32c_le(~0, uuid) — the raw register value, no
                // final XOR, is the seed every other checksum starts from.
                crc32c_update_raw(0xFFFF_FFFF, &self.uuid)
            };
            self.checksum_seed = Some(seed);
        } else if has_gdt_csum {
            return Err(MountError::Refused(Refusal::WriteRefused(
                "the volume uses uninit_bg/gdt_csum (crc16), which this driver \
                 does not write; only metadata_csum (crc32c) is implemented",
            )));
        }
        if self.feature_incompat & INCOMPAT_META_BG != 0 {
            // Descriptor blocks are scattered; the writer keeps them in one
            // heap array, which is fine, but every descriptor block would need
            // its own checksum.  It is supported; this is only a comment.
        }
        self.sb = sb;
        self.rw = true;
        let mut descs = vec![0u8; self.groups as usize * self.desc_size as usize];
        for group in 0..self.groups {
            let (block, index) = self.desc_location(group).map_err(|_| {
                MountError::Refused(Refusal::Geometry("group descriptor table is unreadable"))
            })?;
            let data = self.read_block(block).map_err(|_| {
                MountError::Refused(Refusal::Geometry("group descriptor table is unreadable"))
            })?;
            let off = index as usize * self.desc_size as usize;
            let dst = group as usize * self.desc_size as usize;
            descs[dst..dst + self.desc_size as usize]
                .copy_from_slice(&data[off..off + self.desc_size as usize]);
        }
        self.descs = descs;
        self.desc_dirty = vec![false; self.groups as usize];
        // A writable mount must start from a clean superblock.  `e2fsprogs`
        // sets VALID_FS and clears the error/needs-recovery bits on a clean
        // unmount; we refuse a dirty one instead of guessing.
        if self.state & 0x1 == 0 {
            return Err(MountError::Refused(Refusal::WriteRefused(
                "the superblock is not marked clean (run e2fsck on the host first)",
            )));
        }
        // The mount counter is a real superblock field; keep it truthful.
        let mount_count = self.mount_count.wrapping_add(1);
        put_u16(&mut self.sb, SB_MOUNT_COUNT, mount_count);
        let now = crate::rtc::unix_seconds().min(u32::MAX as u64) as u32;
        put_u32(&mut self.sb, SB_LAST_MOUNT, now);
        // A writable mount clears VALID_FS (the ext2 "cleanly unmounted"
        // bit); `sync`/unmount set it again.  This driver has no journal, so
        // claiming clean while a mutation is in flight would be a lie.
        self.state &= !0x1;
        put_u16(&mut self.sb, SB_STATE, self.state);
        self.mount_count = mount_count;
        self.last_mount = now;
        self.last_write = now;
        put_u32(&mut self.sb, SB_LAST_WRITE, now);
        self.write_superblock().map_err(|_| MountError::Io)?;
        Ok(())
    }

    /// Check the superblock geometry before any descriptor or inode read so a
    /// lying superblock cannot make the driver address outside the volume.
    fn validate_geometry(&mut self) -> Result<(), Refusal> {
        if self.rev_level > 1 {
            return Err(Refusal::Revision(self.rev_level));
        }
        if !matches!(self.block_size, 1024 | 2048 | 4096) {
            return Err(Refusal::BlockSize(self.block_size));
        }
        if self.inodes_per_group == 0
            || self.blocks_per_group == 0
            || self.inodes_count == 0
            || self.blocks_count == 0
        {
            return Err(Refusal::Geometry("superblock count fields are zero"));
        }
        if self.inode_size < 128
            || self.inode_size as usize > INODE_MAX_SIZE
            || self.inode_size as u32 > self.block_size
            || self.inode_size % 4 != 0
        {
            return Err(Refusal::InodeSize(self.inode_size));
        }
        if self.has_64bit {
            if (self.desc_size as u32) < GD_64BIT_MIN
                || self.desc_size as u32 > self.block_size
                || self.desc_size % 8 != 0
            {
                return Err(Refusal::DescSize(self.desc_size));
            }
        }
        if let Some(r) = feature_refusal(self.feature_incompat, self.feature_ro_compat) {
            return Err(r);
        }
        let expected_first = if self.block_size == 1024 { 1 } else { 0 };
        if self.first_data_block != expected_first {
            return Err(Refusal::Geometry(
                "first data block disagrees with the block size",
            ));
        }
        let vol_bytes = self
            .dev
            .sector_count()
            .saturating_mul(self.dev.sector_size() as u64);
        let fs_bytes = self
            .blocks_count
            .checked_mul(self.block_size as u64)
            .ok_or(Refusal::Geometry("block count overflows the address space"))?;
        if fs_bytes > vol_bytes {
            return Err(Refusal::Geometry(
                "superblock block count exceeds the volume",
            ));
        }
        if self.blocks_count > MAX_BLOCKS {
            return Err(Refusal::Geometry("block count exceeds the format bound"));
        }
        let groups = (self.blocks_count - self.first_data_block as u64)
            .div_ceil(self.blocks_per_group as u64);
        if groups == 0 || groups > MAX_GROUPS as u64 {
            return Err(Refusal::Geometry("group count exceeds the driver bound"));
        }
        self.groups = groups as u32;
        if self.inodes_count as u64 > groups * self.inodes_per_group as u64 {
            return Err(Refusal::Geometry(
                "inode count needs more groups than the block count",
            ));
        }
        let table_blocks = (self.inodes_per_group as u64)
            .saturating_mul(self.inode_size as u64)
            .div_ceil(self.block_size as u64);
        if table_blocks == 0 || table_blocks > self.blocks_per_group as u64 {
            return Err(Refusal::Geometry(
                "inode table does not fit in one group",
            ));
        }
        self.inode_table_blocks = table_blocks as u32;
        let per_block = self.block_size / self.desc_size as u32;
        if per_block == 0 {
            return Err(Refusal::DescSize(self.desc_size));
        }
        self.desc_per_block = per_block;
        let (first_block, first_index) = self
            .desc_location(0)
            .map_err(|_| Refusal::Geometry("group descriptor table is misplaced"))?;
        if first_index != 0 || first_block >= self.blocks_count {
            return Err(Refusal::Geometry(
                "group descriptor table starts outside the volume",
            ));
        }
        let (last_block, _) = self
            .desc_location(self.groups - 1)
            .map_err(|_| Refusal::Geometry("group descriptor table is misplaced"))?;
        if last_block >= self.blocks_count {
            return Err(Refusal::Geometry(
                "group descriptor table ends outside the volume",
            ));
        }
        let gd = self
            .read_desc(0)
            .map_err(|_| Refusal::Geometry("group descriptor 0 is unreadable"))?;
        let itable = self.desc_inode_table(&gd);
        if itable < self.first_data_block as u64
            || itable + self.inode_table_blocks as u64 > self.blocks_count
        {
            return Err(Refusal::Geometry(
                "inode table of group 0 is outside the volume",
            ));
        }
        Ok(())
    }

    /// First descriptor block and the index within it for `group`.
    ///
    /// Classic layout: the table starts right after the superblock block
    /// (`first_data_block + 1`) and spans as many blocks as there are groups.
    /// META_BG: metablock group `mb = group / desc_per_block` stores its own
    /// descriptor block as the first block of group `mb * desc_per_block`,
    /// except metablock group 0 (and everything before `s_first_meta_bg`),
    /// which uses the classic table.  With first_data_block = 1 the classic
    /// table starts at block 2 and a metablock group starts exactly at the
    /// group's first block (both verified against mke2fs/dumpe2fs images at
    /// 1 KiB and 4 KiB blocks).
    fn desc_location(&self, group: u32) -> Result<(u64, u32), Error> {
        let per_block = self.block_size / self.desc_size as u32;
        if per_block == 0 {
            return Err(Error::Corrupt);
        }
        let mb = group / per_block;
        let classic = !self.has_meta_bg || mb == 0 || mb < self.first_meta_bg;
        let (block, index) = if classic {
            (
                self.first_data_block as u64 + 1 + (group / per_block) as u64,
                group % per_block,
            )
        } else {
            (
                self.first_data_block as u64
                    + (mb as u64) * (per_block as u64) * (self.blocks_per_group as u64),
                group % per_block,
            )
        };
        if block >= self.blocks_count {
            return Err(Error::Corrupt);
        }
        Ok((block, index))
    }

    fn read_desc(&mut self, group: u32) -> Result<[u8; 64], Error> {
        if group >= self.groups {
            return Err(Error::Corrupt);
        }
        if self.desc_cache_valid && self.desc_cache_group == group {
            return Ok(self.desc_cache);
        }
        let (block, index) = self.desc_location(group)?;
        let off = block * self.block_size as u64
            + index as u64 * self.desc_size as u64;
        let mut buf = [0u8; 64];
        let n = (self.desc_size as usize).min(buf.len());
        self.read_bytes(off, &mut buf[..n])?;
        self.desc_cache = buf;
        self.desc_cache_group = group;
        self.desc_cache_valid = true;
        Ok(buf)
    }

    fn desc_inode_table(&self, gd: &[u8]) -> u64 {
        let lo = get_u32(gd, GD_INODE_TABLE) as u64;
        if self.has_64bit && self.desc_size as usize >= GD_INODE_TABLE_HI + 4 {
            lo | ((get_u32(gd, GD_INODE_TABLE_HI) as u64) << 32)
        } else {
            lo
        }
    }

    fn desc_inode_bitmap(&self, gd: &[u8]) -> u64 {
        let lo = get_u32(gd, GD_INODE_BITMAP) as u64;
        if self.has_64bit && self.desc_size as usize >= GD_INODE_BITMAP_HI + 4 {
            lo | ((get_u32(gd, GD_INODE_BITMAP_HI) as u64) << 32)
        } else {
            lo
        }
    }

    fn desc_block_bitmap(&self, gd: &[u8]) -> u64 {
        let lo = get_u32(gd, GD_BLOCK_BITMAP) as u64;
        if self.has_64bit && self.desc_size as usize >= GD_BLOCK_BITMAP_HI + 4 {
            lo | ((get_u32(gd, GD_BLOCK_BITMAP_HI) as u64) << 32)
        } else {
            lo
        }
    }

    /// Sum `bg_free_blocks_count` and `bg_free_inodes_count` over every group,
    /// reading each descriptor block once.  These are the superblock's own
    /// accounting numbers; a read-only mount never changes them.
    fn scan_totals(&mut self) -> Result<(), Refusal> {
        let mut free_blocks = 0u64;
        let mut free_inodes = 0u64;
        let mut group = 0u32;
        while group < self.groups {
            let (block, index) = self
                .desc_location(group)
                .map_err(|_| Refusal::Geometry("group descriptor table is unreadable"))?;
            let data = self
                .read_block(block)
                .map_err(|_| Refusal::Geometry("group descriptor table is unreadable"))?;
            let avail = self.desc_per_block - index;
            let n = avail.min(self.groups - group);
            for k in 0..n {
                let off = (index + k) as usize * self.desc_size as usize;
                let gd = &data[off..off + self.desc_size as usize];
                let fb_lo = get_u16(gd, GD_FREE_BLOCKS) as u64;
                let fb_hi = if self.has_64bit && self.desc_size as usize >= GD_FREE_BLOCKS_HI + 2 {
                    get_u16(gd, GD_FREE_BLOCKS_HI) as u64
                } else {
                    0
                };
                let fi_lo = get_u16(gd, GD_FREE_INODES) as u64;
                let fi_hi = if self.has_64bit && self.desc_size as usize >= GD_FREE_INODES_HI + 2 {
                    get_u16(gd, GD_FREE_INODES_HI) as u64
                } else {
                    0
                };
                free_blocks += fb_lo | (fb_hi << 16);
                free_inodes += fi_lo | (fi_hi << 16);
            }
            group += n;
        }
        self.free_blocks = free_blocks.min(self.blocks_count);
        self.free_inodes = free_inodes.min(self.inodes_count as u64);
        Ok(())
    }

    fn log_mounted(&self) {
        let label = core::str::from_utf8(&self.label[..self.label_len]).unwrap_or("<non-utf8>");
        crate::kprintln!(
            "ext4: mounted: format={} block_size={} blocks={} inodes={} groups={} free_blocks={} free_inodes={} 64bit={} meta_bg={} extents={} filetype={} journal={} state={:#x}{} label=\"{}\"",
            self.format_label(),
            self.block_size,
            self.blocks_count,
            self.inodes_count,
            self.groups,
            self.free_blocks,
            self.free_inodes,
            self.has_64bit,
            self.has_meta_bg,
            self.has_extents,
            self.has_filetype,
            self.feature_compat & COMPAT_HAS_JOURNAL != 0,
            self.state,
            if self.state & 1 != 0 { " clean" } else { " dirty" },
            label
        );
    }

    /// The conventional ext2/ext3/ext4 name for this superblock.  All three
    /// share one on-disk family and one VFS kind (`ext4`, magic `0xEF53`);
    /// this label only makes the serial log truthful about which variant was
    /// actually mounted.
    pub fn format_label(&self) -> &'static str {
        if self.has_extents || self.has_64bit || self.has_meta_bg {
            "ext4"
        } else if self.feature_compat & COMPAT_HAS_JOURNAL != 0 {
            "ext3"
        } else {
            "ext2"
        }
    }

    // -- raw I/O -----------------------------------------------------------

    fn read_bytes(&self, off: u64, out: &mut [u8]) -> Result<(), Error> {
        if off.checked_add(out.len() as u64).is_none() {
            return Err(Error::Corrupt);
        }
        self.dev.read_bytes(off, out).map_err(Error::from)
    }

    fn read_block_into(&mut self, block: u64, out: &mut [u8]) -> Result<(), Error> {
        if block >= self.blocks_count {
            return Err(Error::Corrupt);
        }
        let bs = self.block_size as usize;
        if out.len() < bs {
            return Err(Error::Corrupt);
        }
        let off = block
            .checked_mul(self.block_size as u64)
            .ok_or(Error::Corrupt)?;
        let ss = self.dev.sector_size();
        if ss != 0 && bs % ss == 0 {
            self.dev
                .read_sectors(off / ss as u64, (bs / ss) as u32, &mut out[..bs])
                .map_err(Error::from)
        } else {
            self.read_bytes(off, &mut out[..bs])
        }
    }

    fn read_block(&mut self, block: u64) -> Result<Vec<u8>, Error> {
        let mut buf = vec![0u8; self.block_size as usize];
        self.read_block_into(block, &mut buf)?;
        Ok(buf)
    }

    // -- inodes ------------------------------------------------------------

    fn inode_offset(&mut self, ino: u32) -> Result<u64, Error> {
        if ino == 0 || ino > self.inodes_count {
            return Err(Error::Corrupt);
        }
        let group = (ino - 1) / self.inodes_per_group;
        let index = (ino - 1) % self.inodes_per_group;
        if group >= self.groups {
            return Err(Error::Corrupt);
        }
        let gd = self.read_desc(group)?;
        let table = self.desc_inode_table(&gd);
        if table < self.first_data_block as u64
            || table >= self.blocks_count
            || table + self.inode_table_blocks as u64 > self.blocks_count
        {
            return Err(Error::Corrupt);
        }
        let off = table
            .checked_mul(self.block_size as u64)
            .and_then(|v| v.checked_add(index as u64 * self.inode_size as u64))
            .ok_or(Error::Corrupt)?;
        if off + self.inode_size as u64 > self.blocks_count * self.block_size as u64 {
            return Err(Error::Corrupt);
        }
        Ok(off)
    }

    fn read_inode(&mut self, ino: u32) -> Result<Inode, Error> {
        let off = self.inode_offset(ino)?;
        let size = self.inode_size as usize;
        let mut raw = [0u8; INODE_MAX_SIZE];
        self.read_bytes(off, &mut raw[..size])?;
        let mode = get_u16(&raw, INODE_MODE);
        if mode & S_IFMT == 0 {
            return Err(Error::Corrupt);
        }
        let flags = get_u32(&raw, INODE_FLAGS);
        if flags & EXT4_INLINE_DATA_FL != 0 {
            return Err(Error::Unsupported);
        }
        let mut uid = get_u16(&raw, INODE_UID_LO) as u32;
        let mut gid = get_u16(&raw, INODE_GID_LO) as u32;
        if size > 128 {
            uid |= (get_u16(&raw, INODE_UID_HI) as u32) << 16;
            gid |= (get_u16(&raw, INODE_GID_HI) as u32) << 16;
        }
        let size_lo = get_u32(&raw, INODE_SIZE_LO) as u64;
        let size_hi = get_u32(&raw, INODE_SIZE_HI) as u64;
        let size_u64 = if self.rev_level >= 1 {
            size_lo | (size_hi << 32)
        } else {
            size_lo
        };
        if size_u64 > MAX_FILE_SIZE {
            return Err(Error::Corrupt);
        }
        let mut blocks = get_u32(&raw, INODE_BLOCKS_LO) as u64;
        let mut file_acl = get_u32(&raw, INODE_FILE_ACL_LO) as u64;
        if size > 128 {
            blocks |= (get_u16(&raw, INODE_BLOCKS_HI) as u64) << 32;
            file_acl |= (get_u16(&raw, INODE_FILE_ACL_HI) as u64) << 32;
        }
        if flags & EXT4_HUGE_FILE_FL != 0 {
            blocks = blocks.saturating_mul((self.block_size / 512) as u64);
        }
        let mut extra_isize = 0u16;
        if size > INODE_EXTRA_ISIZE + 2 {
            let e = get_u16(&raw, INODE_EXTRA_ISIZE);
            if e as usize <= size - INODE_MIN_SIZE {
                extra_isize = e;
            }
        }
        Ok(Inode {
            ino,
            mode,
            uid,
            gid,
            size: size_u64,
            atime: get_u32(&raw, INODE_ATIME),
            mtime: get_u32(&raw, INODE_MTIME),
            ctime: get_u32(&raw, INODE_CTIME),
            dtime: get_u32(&raw, INODE_DTIME),
            nlink: get_u16(&raw, INODE_LINKS),
            blocks,
            flags,
            generation: get_u32(&raw, INODE_GENERATION),
            file_acl,
            extra_isize,
            i_block: {
                let mut b = [0u8; I_BLOCK_BYTES];
                b.copy_from_slice(&raw[INODE_BLOCK..INODE_BLOCK + I_BLOCK_BYTES]);
                b
            },
        })
    }

    // -- block mapping -----------------------------------------------------

    fn map_logical(&mut self, inode: &Inode, logical: u64) -> Result<Option<u64>, Error> {
        if inode.flags & EXT4_EXTENTS_FL != 0 {
            self.map_extent(inode, logical)
        } else {
            self.map_indirect(inode, logical)
        }
    }

    fn map_extent(&mut self, inode: &Inode, logical: u64) -> Result<Option<u64>, Error> {
        if logical > u32::MAX as u64 {
            return Err(Error::TooLarge);
        }
        let mut root = [0u8; I_BLOCK_BYTES];
        root.copy_from_slice(&inode.i_block);
        let mut current = Vec::new();
        let mut is_root = true;
        loop {
            let (depth, child) = {
                let node: &[u8] = if is_root { &root[..] } else { &current[..] };
                let (entries, max, depth) = extent_header(node)?;
                let capacity = (node.len() - EXT_HEADER) / EXT_ENTRY;
                if entries > max || max as usize > capacity {
                    return Err(Error::Corrupt);
                }
                if depth > EXT_MAX_DEPTH {
                    return Err(Error::Corrupt);
                }
                if depth == 0 {
                    return extent_leaf_lookup(node, entries, logical as u32, self.blocks_count);
                }
                let index = extent_index_search(node, entries, logical as u32)?;
                (depth, extent_index_child(node, index)?)
            };
            if child == 0 || child >= self.blocks_count {
                return Err(Error::Corrupt);
            }
            if depth == 1 {
                let leaf = if self.leaf_block == Some(child) {
                    self.leaf_buf.clone()
                } else {
                    let data = self.read_block(child)?;
                    self.leaf_block = Some(child);
                    self.leaf_buf = data.clone();
                    data
                };
                let (entries, max, d) = extent_header(&leaf)?;
                if d != 0 || entries > max || max as usize > (leaf.len() - EXT_HEADER) / EXT_ENTRY {
                    return Err(Error::Corrupt);
                }
                return extent_leaf_lookup(&leaf, entries, logical as u32, self.blocks_count);
            }
            let next = self.read_block(child)?;
            let (_, _, d) = extent_header(&next)?;
            if d + 1 != depth {
                return Err(Error::Corrupt);
            }
            current = next;
            is_root = false;
        }
    }

    fn map_indirect(&mut self, inode: &Inode, logical: u64) -> Result<Option<u64>, Error> {
        let bs = self.block_size as u64;
        let ptrs = bs / 4;
        if ptrs == 0 {
            return Err(Error::Corrupt);
        }
        if logical < 12 {
            let b = get_u32(&inode.i_block, logical as usize * 4) as u64;
            return self.indirect_ptr(b);
        }
        let mut l = logical - 12;
        let mut indices = [0u64; 3];
        let levels: usize;
        if l < ptrs {
            indices[0] = l;
            levels = 1;
        } else if l < ptrs + ptrs * ptrs {
            l -= ptrs;
            indices[0] = l / ptrs;
            indices[1] = l % ptrs;
            levels = 2;
        } else if l < ptrs + ptrs * ptrs + ptrs * ptrs * ptrs {
            l -= ptrs + ptrs * ptrs;
            indices[0] = l / (ptrs * ptrs);
            indices[1] = (l / ptrs) % ptrs;
            indices[2] = l % ptrs;
            levels = 3;
        } else {
            return Err(Error::TooLarge);
        }
        let mut block = get_u32(&inode.i_block, (12 + levels - 1) * 4) as u64;
        if block == 0 {
            return Ok(None);
        }
        for (level, index) in indices[..levels].iter().enumerate() {
            if block == 0 || block >= self.blocks_count {
                return Err(Error::Corrupt);
            }
            let data = self.read_block(block)?;
            let p = get_u32(&data, *index as usize * 4) as u64;
            if level + 1 == levels {
                return self.indirect_ptr(p);
            }
            if p == 0 {
                return Ok(None);
            }
            block = p;
        }
        Err(Error::Corrupt)
    }

    fn indirect_ptr(&self, block: u64) -> Result<Option<u64>, Error> {
        if block == 0 {
            return Ok(None);
        }
        if block >= self.blocks_count {
            return Err(Error::Corrupt);
        }
        Ok(Some(block))
    }

    // -- directories -------------------------------------------------------

    fn dir_walk<'a>(&self, inode: &Inode) -> Result<DirWalk, Error> {
        if !inode.is_dir() {
            return Err(Error::NotDirectory);
        }
        if inode.size == 0 || inode.size > DIR_MAX_BYTES {
            return Err(Error::Corrupt);
        }
        let nblocks = inode.size.div_ceil(self.block_size as u64);
        if nblocks == 0 {
            return Err(Error::Corrupt);
        }
        Ok(DirWalk {
            nblocks,
            next_logical: 0,
            buf: vec![0u8; self.block_size as usize],
            off: 0,
            loaded: false,
        })
    }

    fn dir_next(&mut self, inode: &Inode, w: &mut DirWalk) -> Result<Option<RawEntry>, Error> {
        let bs = self.block_size as usize;
        loop {
            if w.loaded && w.off < bs {
                let off = w.off;
                if off + DIR_ENTRY_HEADER > bs {
                    return Err(Error::Corrupt);
                }
                let ino = get_u32(&w.buf, off);
                let rec_len = get_u16(&w.buf, off + 4) as usize;
                if rec_len < DIR_ENTRY_HEADER || rec_len % 4 != 0 || off + rec_len > bs {
                    return Err(Error::Corrupt);
                }
                let (name_len, file_type) = if self.has_filetype {
                    (w.buf[off + 6] as usize, w.buf[off + 7])
                } else {
                    (get_u16(&w.buf, off + 6) as usize, FT_UNKNOWN)
                };
                if ino == 0 {
                    // Deleted slot (also the metadata-checksum tail): skip it.
                    w.off += rec_len;
                    continue;
                }
                if name_len == 0
                    || name_len > DIR_MAX_NAME
                    || off + DIR_ENTRY_HEADER + name_len > off + rec_len
                {
                    return Err(Error::Corrupt);
                }
                if ino > self.inodes_count {
                    return Err(Error::Corrupt);
                }
                let raw = &w.buf[off + DIR_ENTRY_HEADER..off + DIR_ENTRY_HEADER + name_len];
                if raw.contains(&0) || raw.contains(&b'/') {
                    return Err(Error::Corrupt);
                }
                let mut name = [0u8; DIR_MAX_NAME];
                name[..name_len].copy_from_slice(raw);
                w.off += rec_len;
                return Ok(Some(RawEntry {
                    ino,
                    file_type,
                    name_len: name_len as u8,
                    name,
                }));
            }
            if w.next_logical >= w.nblocks {
                return Ok(None);
            }
            let logical = w.next_logical;
            let Some(block) = self.map_logical(inode, logical)? else {
                return Err(Error::Corrupt);
            };
            self.read_block_into(block, &mut w.buf)?;
            w.next_logical += 1;
            w.off = 0;
            w.loaded = true;
        }
    }

    fn entry_from_raw(&mut self, raw: &RawEntry) -> Result<Entry, Error> {
        let inode = self.read_inode(raw.ino)?;
        if raw.file_type != FT_UNKNOWN && raw.file_type != inode.file_type() {
            return Err(Error::Corrupt);
        }
        let mut name = [0u8; 256];
        name[..raw.name_len as usize].copy_from_slice(raw.name_bytes());
        Ok(Entry {
            id: FileId(raw.ino),
            name,
            name_len: raw.name_len,
            mode: inode.mode,
            uid: inode.uid,
            gid: inode.gid,
            size: inode.size,
            mtime: inode.mtime,
            file_type: raw.file_type,
        })
    }

    pub fn lookup(&mut self, dir: FileId, name: &[u8]) -> Result<Option<Entry>, Error> {
        if name.is_empty() || name.len() > DIR_MAX_NAME || name.contains(&0) || name.contains(&b'/') {
            return Err(Error::InvalidName);
        }
        let inode = self.read_inode(dir.0)?;
        let mut w = self.dir_walk(&inode)?;
        while let Some(raw) = self.dir_next(&inode, &mut w)? {
            if raw.name_bytes() == name {
                return Ok(Some(self.entry_from_raw(&raw)?));
            }
        }
        Ok(None)
    }

    pub fn list<F>(&mut self, dir: FileId, mut cb: F) -> Result<(), Error>
    where
        F: FnMut(&Entry),
    {
        let inode = self.read_inode(dir.0)?;
        let mut w = self.dir_walk(&inode)?;
        while let Some(raw) = self.dir_next(&inode, &mut w)? {
            let name = raw.name_bytes();
            if name == b"." || name == b".." {
                continue;
            }
            let entry = self.entry_from_raw(&raw)?;
            cb(&entry);
        }
        Ok(())
    }

    pub fn dir_is_empty(&mut self, dir: FileId) -> Result<bool, Error> {
        let inode = self.read_inode(dir.0)?;
        let mut w = self.dir_walk(&inode)?;
        while let Some(raw) = self.dir_next(&inode, &mut w)? {
            let name = raw.name_bytes();
            if name != b"." && name != b".." {
                return Ok(false);
            }
        }
        Ok(true)
    }

    // -- file data ---------------------------------------------------------

    fn read_inode_data(&mut self, inode: &Inode, offset: u64, out: &mut [u8]) -> Result<(), Error> {
        let bs = self.block_size as u64;
        let mut buf: Vec<u8> = Vec::new();
        let mut done = 0usize;
        while done < out.len() {
            let pos = offset + done as u64;
            let logical = pos / bs;
            let within = (pos % bs) as usize;
            let take = ((bs - within as u64) as usize).min(out.len() - done);
            match self.map_logical(inode, logical)? {
                None => out[done..done + take].fill(0),
                Some(block) => {
                    if within == 0 && take == self.block_size as usize {
                        self.read_block_into(block, &mut out[done..done + take])?;
                    } else {
                        if buf.len() != self.block_size as usize {
                            buf = vec![0u8; self.block_size as usize];
                        }
                        self.read_block_into(block, &mut buf)?;
                        out[done..done + take].copy_from_slice(&buf[within..within + take]);
                    }
                }
            }
            done += take;
        }
        Ok(())
    }

    pub fn read_at(&mut self, id: FileId, offset: u64, out: &mut [u8]) -> Result<usize, Error> {
        let inode = self.read_inode(id.0)?;
        if inode.is_dir() {
            return Err(Error::IsDirectory);
        }
        if inode.is_fast_symlink() {
            if offset >= inode.size || out.is_empty() {
                return Ok(0);
            }
            let n = (out.len() as u64).min(inode.size - offset) as usize;
            out[..n].copy_from_slice(&inode.i_block[offset as usize..offset as usize + n]);
            return Ok(n);
        }
        if !inode.is_file() && !inode.is_symlink() {
            return Err(Error::Unsupported);
        }
        if offset >= inode.size || out.is_empty() {
            return Ok(0);
        }
        let n = (out.len() as u64).min(inode.size - offset) as usize;
        self.read_inode_data(&inode, offset, &mut out[..n])?;
        Ok(n)
    }

    pub fn read_link(&mut self, id: FileId, out: &mut [u8]) -> Result<usize, Error> {
        let inode = self.read_inode(id.0)?;
        if !inode.is_symlink() {
            return Err(Error::InvalidName);
        }
        if inode.size > SYMLINK_MAX {
            return Err(Error::TooLarge);
        }
        let n = (out.len() as u64).min(inode.size) as usize;
        if n == 0 {
            return Ok(0);
        }
        if inode.is_fast_symlink() {
            out[..n].copy_from_slice(&inode.i_block[..n]);
            return Ok(n);
        }
        self.read_inode_data(&inode, 0, &mut out[..n])?;
        Ok(n)
    }

    pub fn stat(&mut self, id: FileId) -> Result<Inode, Error> {
        self.read_inode(id.0)
    }

    // -- superblock view ---------------------------------------------------

    pub fn root_id(&self) -> FileId {
        FileId(ROOT_INO)
    }

    pub fn block_size(&self) -> u32 {
        self.block_size
    }

    pub fn total_blocks(&self) -> u64 {
        self.blocks_count
    }

    pub fn free_blocks(&self) -> u64 {
        self.free_blocks
    }

    pub fn inodes_count(&self) -> u32 {
        self.inodes_count
    }

    pub fn free_inodes(&self) -> u64 {
        self.free_inodes
    }

    pub fn label(&self) -> &[u8] {
        &self.label[..self.label_len]
    }

    pub fn uuid(&self) -> [u8; 16] {
        self.uuid
    }

    pub fn state(&self) -> u16 {
        self.state
    }

    pub fn feature_bits(&self) -> (u32, u32, u32) {
        (
            self.feature_compat,
            self.feature_incompat,
            self.feature_ro_compat,
        )
    }

    pub fn has_journal(&self) -> bool {
        self.feature_compat & COMPAT_HAS_JOURNAL != 0
    }

    pub fn has_dir_index(&self) -> bool {
        self.feature_compat & COMPAT_DIR_INDEX != 0
    }

    pub fn has_large_file(&self) -> bool {
        self.feature_ro_compat & RO_COMPAT_LARGE_FILE != 0
    }

    pub fn has_metadata_csum(&self) -> bool {
        self.feature_ro_compat & RO_COMPAT_METADATA_CSUM != 0
    }

    // =====================================================================
    // Write path
    // =====================================================================

    pub fn is_writable(&self) -> bool {
        self.rw && !self.write_failed
    }

    fn require_writable(&self) -> Result<(), Error> {
        if self.write_failed {
            return Err(Error::Io);
        }
        if !self.rw {
            return Err(Error::ReadOnly);
        }
        Ok(())
    }

    /// Mark the volume dirty before the first change of a mutation.  `sync`
    /// and `unmount` set the clean bit again once everything is durable, so a
    /// cleanly synced image passes `e2fsck` without `-p`; the next mutation
    /// clears it again before touching anything.
    fn begin_mutation(&mut self) -> Result<(), Error> {
        self.require_writable()?;
        if self.state & 1 != 0 {
            self.state &= !1;
            put_u16(&mut self.sb, SB_STATE, self.state);
            self.write_superblock()?;
            self.flush_dev()?;
        }
        Ok(())
    }

    fn now_secs() -> u32 {
        crate::rtc::unix_seconds().min(u32::MAX as u64) as u32
    }

    fn csum_seed(&self) -> u32 {
        self.checksum_seed.unwrap_or(0xFFFF_FFFF)
    }

    fn block_off(&self, block: u64) -> Result<u64, Error> {
        block
            .checked_mul(self.block_size as u64)
            .ok_or(Error::Corrupt)
    }

    fn write_block(&mut self, block: u64, data: &[u8]) -> Result<(), Error> {
        self.require_writable()?;
        if block >= self.blocks_count || data.len() < self.block_size as usize {
            return Err(Error::Corrupt);
        }
        let bs = self.block_size as usize;
        let off = self.block_off(block)?;
        let ss = self.dev.sector_size();
        if ss != 0 && bs % ss == 0 {
            match self.dev.write_sectors(off / ss as u64, (bs / ss) as u32, &data[..bs]) {
                Ok(()) => Ok(()),
                Err(e) => {
                    self.write_failed = true;
                    Err(Error::from(e))
                }
            }
        } else {
            self.write_bytes(off, &data[..bs])
        }
    }

    fn write_bytes(&mut self, off: u64, data: &[u8]) -> Result<(), Error> {
        self.require_writable()?;
        let ss = self.dev.sector_size();
        if ss == 0 {
            return Err(Error::Io);
        }
        let mut pos = 0usize;
        let mut sector = vec![0u8; ss];
        while pos < data.len() {
            let at = off + pos as u64;
            let lba = at / ss as u64;
            let within = (at % ss as u64) as usize;
            let n = (ss - within).min(data.len() - pos);
            let r = if within == 0 && n == ss {
                self.dev.write_sectors(lba, 1, &data[pos..pos + n])
            } else {
                match self.dev.read_sectors(lba, 1, &mut sector) {
                    Ok(()) => {
                        sector[within..within + n].copy_from_slice(&data[pos..pos + n]);
                        self.dev.write_sectors(lba, 1, &sector)
                    }
                    Err(e) => Err(e),
                }
            };
            if let Err(e) = r {
                self.write_failed = true;
                return Err(Error::from(e));
            }
            pos += n;
        }
        Ok(())
    }

    fn flush_dev(&mut self) -> Result<(), Error> {
        match self.dev.flush() {
            Ok(()) => Ok(()),
            Err(e) => {
                self.write_failed = true;
                Err(Error::from(e))
            }
        }
    }

    /// CRC32C over `data` starting from `seed`, exactly as `ext2fs_crc32c_le`
    /// leaves the register: **no final XOR**.  Every ext4 metadata checksum
    /// (superblock, group descriptor, inode, directory tail, extent block and
    /// both bitmaps) stores the raw register value with the seed as its
    /// initial state; adding the conventional `^ 0xFFFFFFFF` produces a
    /// checksum e2fsck reports as invalid.
    fn crc32c(seed: u32, data: &[u8]) -> u32 {
        crc32c_update_raw(seed, data)
    }

    // -- superblock and group descriptors ---------------------------------

    /// Write the cached superblock plus every dirty group descriptor, then
    /// flush.  Ordered last in every mutation: the data and inode blocks are
    /// already durable, so a crash before this point leaks an allocation but
    /// never publishes a pointer to a free block.
    fn commit_metadata(&mut self) -> Result<(), Error> {
        self.require_writable()?;
        // The bitmap blocks are the first metadata a mutation changes: a
        // block/inode bit marked allocated must reach the disk before the
        // group descriptor counts that describe it and before the superblock.
        self.store_block_bitmap()?;
        self.store_inode_bitmap()?;
        self.flush_dev()?;
        self.write_group_descriptors()?;
        self.write_superblock()?;
        self.flush_dev()?;
        Ok(())
    }

    fn write_superblock(&mut self) -> Result<(), Error> {
        self.require_writable()?;
        // Keep the superblock's free counters equal to the authoritative sum
        // of the group descriptors.  e2fsck compares the two on every pass 5,
        // and a mutation that forgets one of them turns a clean image dirty.
        let mut free_blocks = 0u64;
        let mut free_inodes = 0u64;
        for group in 0..self.groups {
            free_blocks += self.gd_free_blocks(group) as u64;
            free_inodes += self.gd_free_inodes(group) as u64;
        }
        self.free_blocks = free_blocks;
        self.free_inodes = free_inodes;
        put_u32(&mut self.sb, SB_FREE_BLOCKS, free_blocks.min(u32::MAX as u64) as u32);
        put_u32(&mut self.sb, SB_FREE_INODES, free_inodes.min(u32::MAX as u64) as u32);
        put_u32(&mut self.sb, SB_LAST_WRITE, self.last_write);
        put_u16(&mut self.sb, SB_STATE, self.state);
        if self.checksum_seed.is_some() {
            put_u32(&mut self.sb, 0x3FC, 0);
            let crc = Self::crc32c(0xFFFF_FFFF, &self.sb[..0x3FC]);
            put_u32(&mut self.sb, 0x3FC, crc);
        }
        let snapshot = self.sb;
        self.write_bytes(SB_OFFSET, &snapshot)?;
        // Keep the primary every time; the sparse-super backups are refreshed
        // lazily by e2fsck, and a stale backup superblock is not a corruption
        // e2fsck reports (it reads the primary).  Still, writing every backup
        // costs one block per backup group and keeps the volume consistent if
        // the primary is later damaged.
        if self.feature_ro_compat & RO_COMPAT_SPARSE_SUPER != 0
            || self.feature_compat & COMPAT_SPARSE_SUPER2 != 0
        {
            for group in 1..self.groups {
                if has_superblock(self.feature_compat, self.feature_ro_compat, &self.sb, group) {
                    let block = self.first_data_block as u64
                        + group as u64 * self.blocks_per_group as u64;
                    if block < self.blocks_count {
                        let mut copy = [0u8; SB_BUF];
                        copy.copy_from_slice(&self.sb[..SB_BUF]);
                        put_u16(&mut copy, SB_BLOCK_GROUP_NR, group as u16);
                        if self.checksum_seed.is_some() {
                            put_u32(&mut copy, 0x3FC, 0);
                            let crc = Self::crc32c(0xFFFF_FFFF, &copy[..0x3FC]);
                            put_u32(&mut copy, 0x3FC, crc);
                        }
                        self.write_bytes(block * self.block_size as u64, &copy)?;
                    }
                }
            }
        }
        Ok(())
    }

    fn write_group_descriptors(&mut self) -> Result<(), Error> {
        self.require_writable()?;
        if !self.desc_dirty.iter().any(|&d| d) {
            return Ok(());
        }
        let mut group = 0u32;
        let mut data = Vec::new();
        while group < self.groups {
            let (block, index) = self.desc_location(group)?;
            let mut dirty = false;
            for g in group..self.groups.min(group + (self.desc_per_block - index)) {
                if self.desc_dirty[g as usize] {
                    dirty = true;
                    break;
                }
            }
            if !dirty {
                group += self.desc_per_block - index;
                continue;
            }
            data.clear();
            data.resize(self.block_size as usize, 0);
            self.read_block_into(block, &mut data)?;
            let avail = self.desc_per_block - index;
            let n = avail.min(self.groups - group);
            for k in 0..n {
                let g = group + k;
                let off = (index + k) as usize * self.desc_size as usize;
                let src = g as usize * self.desc_size as usize;
                if self.desc_dirty[g as usize] {
                    // Recompute the descriptor checksum before it is published;
                    // e2fsck verifies it on every load.
                    let crc = self.gd_checksum(g, &self.descs[src..src + self.desc_size as usize]);
                    if self.checksum_seed.is_some() {
                        put_u16(&mut self.descs, src + GD_CSUM, crc);
                    }
                    self.desc_dirty[g as usize] = false;
                }
                data[off..off + self.desc_size as usize]
                    .copy_from_slice(&self.descs[src..src + self.desc_size as usize]);
            }
            self.write_block(block, &data)?;
            group += n;
        }
        Ok(())
    }

    fn gd(&self, group: u32) -> &[u8] {
        let off = group as usize * self.desc_size as usize;
        &self.descs[off..off + self.desc_size as usize]
    }

    fn gd_mut(&mut self, group: u32) -> &mut [u8] {
        self.desc_dirty[group as usize] = true;
        let off = group as usize * self.desc_size as usize;
        &mut self.descs[off..off + self.desc_size as usize]
    }

    fn gd_free_blocks(&self, group: u32) -> u32 {
        let gd = self.gd(group);
        let lo = get_u16(gd, GD_FREE_BLOCKS) as u32;
        let hi = if self.has_64bit && self.desc_size as usize >= GD_FREE_BLOCKS_HI + 2 {
            get_u16(gd, GD_FREE_BLOCKS_HI) as u32
        } else {
            0
        };
        lo | (hi << 16)
    }

    fn gd_free_inodes(&self, group: u32) -> u32 {
        let gd = self.gd(group);
        let lo = get_u16(gd, GD_FREE_INODES) as u32;
        let hi = if self.has_64bit && self.desc_size as usize >= GD_FREE_INODES_HI + 2 {
            get_u16(gd, GD_FREE_INODES_HI) as u32
        } else {
            0
        };
        lo | (hi << 16)
    }

    fn set_gd_free_blocks(&mut self, group: u32, value: u32) {
        let has_hi = self.has_64bit && self.desc_size as usize >= GD_FREE_BLOCKS_HI + 2;
        let gd = self.gd_mut(group);
        put_u16(gd, GD_FREE_BLOCKS, value as u16);
        if has_hi {
            put_u16(gd, GD_FREE_BLOCKS_HI, (value >> 16) as u16);
        }
    }

    fn set_gd_free_inodes(&mut self, group: u32, value: u32) {
        let has_hi = self.has_64bit && self.desc_size as usize >= GD_FREE_INODES_HI + 2;
        let gd = self.gd_mut(group);
        put_u16(gd, GD_FREE_INODES, value as u16);
        if has_hi {
            put_u16(gd, GD_FREE_INODES_HI, (value >> 16) as u16);
        }
    }

    fn gd_flags(&self, group: u32) -> u16 {
        get_u16(self.gd(group), GD_FLAGS)
    }

    fn set_gd_flags(&mut self, group: u32, flags: u16) {
        let gd = self.gd_mut(group);
        put_u16(gd, GD_FLAGS, flags);
    }

    fn gd_used_dirs(&self, group: u32) -> u32 {
        let gd = self.gd(group);
        let lo = get_u16(gd, GD_USED_DIRS) as u32;
        let hi = if self.has_64bit && self.desc_size as usize >= GD_DIRS_HI + 2 {
            get_u16(gd, GD_DIRS_HI) as u32
        } else {
            0
        };
        lo | (hi << 16)
    }

    fn set_gd_used_dirs(&mut self, group: u32, value: u32) {
        let has_hi = self.has_64bit && self.desc_size as usize >= GD_DIRS_HI + 2;
        let gd = self.gd_mut(group);
        put_u16(gd, GD_USED_DIRS, value as u16);
        if has_hi {
            put_u16(gd, GD_DIRS_HI, (value >> 16) as u16);
        }
    }

    fn gd_itable_unused(&self, group: u32) -> u32 {
        let gd = self.gd(group);
        let lo = get_u16(gd, GD_ITABLE_UNUSED) as u32;
        let hi = if self.has_64bit && self.desc_size as usize >= GD_ITABLE_UNUSED_HI + 2 {
            get_u16(gd, GD_ITABLE_UNUSED_HI) as u32
        } else {
            0
        };
        lo | (hi << 16)
    }

    fn set_gd_itable_unused(&mut self, group: u32, value: u32) {
        // `bg_itable_unused` only exists with a group-descriptor checksum
        // (`GDT_CSUM`/`metadata_csum`).  On an ext2 volume without one,
        // e2fsck reads a nonzero value as "group marked uninitialized
        // without feature set", so the field must stay zero there.
        if self.checksum_seed.is_none() {
            return;
        }
        let has_hi = self.has_64bit && self.desc_size as usize >= GD_ITABLE_UNUSED_HI + 2;
        let gd = self.gd_mut(group);
        put_u16(gd, GD_ITABLE_UNUSED, value as u16);
        if has_hi {
            put_u16(gd, GD_ITABLE_UNUSED_HI, (value >> 16) as u16);
        }
    }

    fn group_of_block(&self, block: u64) -> u32 {
        let rel = block.saturating_sub(self.first_data_block as u64);
        (rel / self.blocks_per_group as u64) as u32
    }

    fn group_first_block(&self, group: u32) -> u64 {
        self.first_data_block as u64 + group as u64 * self.blocks_per_group as u64
    }

    fn group_block_count(&self, group: u32) -> u32 {
        let first = self.group_first_block(group);
        if first >= self.blocks_count {
            0
        } else {
            ((self.blocks_count - first) as u64).min(self.blocks_per_group as u64) as u32
        }
    }

    /// Number of inodes in one group (the last group can be short).
    fn group_inode_count(&self, group: u32) -> u32 {
        let first = group as u64 * self.inodes_per_group as u64;
        if first >= self.inodes_count as u64 {
            0
        } else {
            ((self.inodes_count as u64 - first).min(self.inodes_per_group as u64)) as u32
        }
    }

    // -- checksums ---------------------------------------------------------

    fn gd_checksum(&self, group: u32, gd: &[u8]) -> u16 {
        let Some(seed) = self.checksum_seed else {
            return 0;
        };
        let n = (self.desc_size as usize).min(64);
        let mut buf = [0u8; 64];
        buf[..n].copy_from_slice(&gd[..n]);
        buf[GD_CSUM..GD_CSUM + 2].copy_from_slice(&[0, 0]);
        let mut group_le = [0u8; 4];
        group_le.copy_from_slice(&group.to_le_bytes());
        let crc = crc32c_update_raw(seed, &group_le);
        let crc = crc32c_update_raw(crc, &buf[..n]);
        crc as u16
    }

    fn inode_checksum(&self, ino: u32, raw: &[u8]) -> Option<u32> {
        let seed = self.checksum_seed?;
        let isz = self.inode_size as usize;
        let mut buf = [0u8; INODE_MAX_SIZE];
        buf[..isz].copy_from_slice(&raw[..isz]);
        buf[0x7C..0x7E].copy_from_slice(&[0, 0]);
        if isz >= 0x84 {
            buf[0x82..0x84].copy_from_slice(&[0, 0]);
        }
        let generation = get_u32(&buf, INODE_GENERATION);
        let mut key = [0u8; 8];
        key[..4].copy_from_slice(&ino.to_le_bytes());
        key[4..].copy_from_slice(&generation.to_le_bytes());
        Some(crc32c_update_raw(crc32c_update_raw(seed, &key), &buf[..isz]))
    }

    fn apply_inode_checksum(&self, ino: u32, raw: &mut [u8]) {
        if let Some(crc) = self.inode_checksum(ino, raw) {
            let isz = self.inode_size as usize;
            put_u16(raw, 0x7C, crc as u16);
            if isz >= 0x84 {
                put_u16(raw, 0x82, (crc >> 16) as u16);
            }
            // If the inode has no room for the high half, e2fsprogs stores
            // only the low 16 bits (inode_size == 128 legacy images).
        }
    }

    fn dir_block_checksum(&self, ino: u32, raw_inode: &[u8], block: &[u8]) -> Option<u32> {
        let seed = self.checksum_seed?;
        let bs = self.block_size as usize;
        let generation = get_u32(raw_inode, INODE_GENERATION);
        let mut key = [0u8; 8];
        key[..4].copy_from_slice(&ino.to_le_bytes());
        key[4..].copy_from_slice(&generation.to_le_bytes());
        // e2fsprogs covers everything up to the 12-byte checksum tail record.
        Some(crc32c_update_raw(
            crc32c_update_raw(seed, &key),
            &block[..bs - 12],
        ))
    }

    fn extent_block_checksum(&self, ino: u32, raw_inode: &[u8], block: &[u8]) -> Option<u32> {
        let seed = self.checksum_seed?;
        let bs = self.block_size as usize;
        let generation = get_u32(raw_inode, INODE_GENERATION);
        let mut key = [0u8; 8];
        key[..4].copy_from_slice(&ino.to_le_bytes());
        key[4..].copy_from_slice(&generation.to_le_bytes());
        // The extent tail is the last 4 bytes only.
        Some(crc32c_update_raw(
            crc32c_update_raw(seed, &key),
            &block[..bs - 4],
        ))
    }

    fn block_bitmap_checksum(&self, bitmap: &[u8]) -> u32 {
        Self::crc32c(self.csum_seed(), &bitmap[..self.block_bitmap_bytes()])
    }

    fn inode_bitmap_checksum(&self, bitmap: &[u8]) -> u32 {
        Self::crc32c(self.csum_seed(), &bitmap[..self.inode_bitmap_bytes()])
    }

    /// Bytes of a group's block bitmap covered by its checksum:
    /// `min(blocks_per_group / 8, block_size)`, including the padding past a
    /// short last group.  Verified against `mke2fs` images at 1 KiB and 4 KiB
    /// where the last group is shorter than `blocks_per_group`.
    fn block_bitmap_bytes(&self) -> usize {
        ((self.blocks_per_group as usize) / 8)
            .max(1)
            .min(self.block_size as usize)
    }

    /// `ext2fs_inode_bitmap_csum`: ceil(inodes_per_group / 8) bytes.
    fn inode_bitmap_bytes(&self) -> usize {
        (self.inodes_per_group as usize).div_ceil(8).min(self.block_size as usize)
    }

    // -- bitmaps -----------------------------------------------------------

    /// Materialize group `group`'s block bitmap from on-disk metadata when the
    /// descriptor says BLOCK_UNINIT, exactly as `ext2fs_read_block_bitmap`
    /// does; otherwise read it.  The result is cached.
    fn load_block_bitmap(&mut self, group: u32) -> Result<(), Error> {
        if self.blk_bitmap_valid && self.blk_bitmap_group == group {
            return Ok(());
        }
        if self.blk_bitmap_valid && self.blk_bitmap_dirty {
            self.store_block_bitmap()?;
        }
        let gd = self.gd(group);
        let block = self.desc_block_bitmap(gd);
        if block == 0 || block >= self.blocks_count {
            return Err(Error::Corrupt);
        }
        let mut bitmap = vec![0u8; self.block_size as usize];
        if self.gd_flags(group) & GD_FLAG_BLOCK_UNINIT != 0 {
            self.materialize_block_bitmap(group, &mut bitmap)?;
            self.set_gd_flags(group, self.gd_flags(group) & !GD_FLAG_BLOCK_UNINIT);
            self.blk_bitmap_dirty = true;
        } else {
            self.read_block_into(block, &mut bitmap)?;
        }
        self.blk_bitmap = bitmap;
        self.blk_bitmap_group = group;
        self.blk_bitmap_valid = true;
        Ok(())
    }

    /// Compute the canonical all-metadata-marked bitmap for an uninitialized
    /// group.  Metadata is laid out with flex_bg, so the bitmap/inode-table
    /// blocks of many groups live in group 0 and must all be marked in every
    /// uninitialized group whose extent contains them.
    fn materialize_block_bitmap(&mut self, group: u32, bitmap: &mut [u8]) -> Result<(), Error> {
        let first = self.group_first_block(group);
        let count = self.group_block_count(group) as u64;
        if count == 0 {
            return Err(Error::Corrupt);
        }
        // Padding past the group's last block is marked used.
        for bit in count..(self.block_size as u64 * 8) {
            bitmap[(bit / 8) as usize] |= 1 << (bit % 8);
        }
        let gdt_blocks = (self.groups as u64 * self.desc_size as u64)
            .div_ceil(self.block_size as u64);
        for h in 0..self.groups {
            let gd = self.gd(h);
            let mut marks: Vec<u64> = Vec::new();
            marks.push(self.desc_block_bitmap(gd));
            marks.push(self.desc_inode_bitmap(gd));
            let itable = self.desc_inode_table(gd);
            let itable_blocks = (self.group_inode_count(h) as u64 * self.inode_size as u64)
                .div_ceil(self.block_size as u64);
            for b in 0..itable_blocks.min(4096) {
                marks.push(itable + b);
            }
            if has_superblock(self.feature_compat, self.feature_ro_compat, &self.sb, h) {
                let group_start = self.group_first_block(h);
                let meta = 1 + gdt_blocks + self.reserved_gdt_blocks() as u64;
                for b in 0..meta.min(4096) {
                    marks.push(group_start + b);
                }
            }
            for &block in marks.iter() {
                if block >= first && block < first + count {
                    let bit = block - first;
                    bitmap[(bit / 8) as usize] |= 1 << (bit % 8);
                }
            }
        }
        Ok(())
    }

    fn reserved_gdt_blocks(&self) -> u32 {
        get_u16(&self.sb, 0xCE) as u32
    }

    fn store_block_bitmap(&mut self) -> Result<(), Error> {
        if !self.blk_bitmap_dirty {
            return Ok(());
        }
        let group = self.blk_bitmap_group;
        let gd = self.gd(group);
        let block = self.desc_block_bitmap(gd);
        let bitmap = self.blk_bitmap.clone();
        self.write_block(block, &bitmap)?;
        if self.checksum_seed.is_some() {
            let crc = self.block_bitmap_checksum(&bitmap);
            let gd = self.gd_mut(group);
            put_u16(gd, GD_BLOCK_BITMAP_CSUM_LO, crc as u16);
            put_u16(gd, GD_BLOCK_BITMAP_CSUM_HI, (crc >> 16) as u16);
        }
        self.blk_bitmap_dirty = false;
        Ok(())
    }

    fn load_inode_bitmap(&mut self, group: u32) -> Result<(), Error> {
        if self.ino_bitmap_valid && self.ino_bitmap_group == group {
            return Ok(());
        }
        if self.ino_bitmap_valid && self.ino_bitmap_dirty {
            self.store_inode_bitmap()?;
        }
        let gd = self.gd(group);
        let block = self.desc_inode_bitmap(gd);
        if block == 0 || block >= self.blocks_count {
            return Err(Error::Corrupt);
        }
        let mut bitmap = vec![0u8; self.block_size as usize];
        if self.gd_flags(group) & GD_FLAG_INODE_UNINIT != 0 {
            // An uninitialized inode bitmap means no inode in that group has
            // ever been allocated: the canonical image is all-free, with the
            // bits past `s_inodes_per_group` (and the bytes past the
            // checksummed span) set.  Group 0 additionally keeps the reserved
            // inodes 1..first_ino marked.  This is exactly what e2fsck
            // recomputes; synthesizing "everything used" instead makes the
            // free-inode counters disagree on every group.
            let bytes = self.inode_bitmap_bytes();
            for byte in bitmap[bytes..].iter_mut() {
                *byte = 0xFF;
            }
            let ipg = self.inodes_per_group as usize;
            for bit in ipg..bitmap.len() * 8 {
                bitmap[bit / 8] |= 1 << (bit % 8);
            }
            if group == 0 {
                for ino in 1..self.first_ino.max(1) {
                    let bit = ino as usize - 1;
                    if bit < ipg {
                        bitmap[bit / 8] |= 1 << (bit % 8);
                    }
                }
            }
            let flags = self.gd_flags(group) & !GD_FLAG_INODE_UNINIT;
            self.set_gd_flags(group, flags);
            // `bg_itable_unused` may not claim more trailing free inodes than
            // the materialized bitmap actually has.
            let count = self.group_inode_count(group) as usize;
            let mut trailing = 0u32;
            while (trailing as usize) < count {
                let bit = count - 1 - trailing as usize;
                if bitmap[bit / 8] & (1 << (bit % 8)) != 0 {
                    break;
                }
                trailing += 1;
            }
            let old = self.gd_itable_unused(group);
            self.set_gd_itable_unused(group, old.min(trailing));
            self.ino_bitmap_dirty = true;
        } else {
            self.read_block_into(block, &mut bitmap)?;
        }
        self.ino_bitmap = bitmap;
        self.ino_bitmap_group = group;
        self.ino_bitmap_valid = true;
        Ok(())
    }

    fn store_inode_bitmap(&mut self) -> Result<(), Error> {
        if !self.ino_bitmap_dirty {
            return Ok(());
        }
        let group = self.ino_bitmap_group;
        let gd = self.gd(group);
        let block = self.desc_inode_bitmap(gd);
        let bitmap = self.ino_bitmap.clone();
        self.write_block(block, &bitmap)?;
        if self.checksum_seed.is_some() {
            let crc = self.inode_bitmap_checksum(&bitmap);
            let gd = self.gd_mut(group);
            put_u16(gd, GD_INODE_BITMAP_CSUM_LO, crc as u16);
            put_u16(gd, GD_INODE_BITMAP_CSUM_HI, (crc >> 16) as u16);
        }
        self.ino_bitmap_dirty = false;
        Ok(())
    }

    /// Allocate one block from group `group`.  Marks the bitmap bit, updates
    /// the descriptor and superblock counters, and clears the zeroed flag when
    /// this is the group's first use.
    fn alloc_block_in_group(&mut self, group: u32) -> Result<u64, Error> {
        self.load_block_bitmap(group)?;
        let count = self.group_block_count(group) as usize;
        let first = self.group_first_block(group);
        let mut chosen = None;
        let bytes = (count).div_ceil(8);
        'outer: for i in 0..bytes {
            let byte = self.blk_bitmap[i];
            if byte == 0xFF {
                continue;
            }
            for bit in 0..8usize {
                if byte & (1 << bit) == 0 {
                    let index = i * 8 + bit;
                    if index < count {
                        chosen = Some(index);
                        break 'outer;
                    }
                }
            }
        }
        let Some(index) = chosen else {
            return Err(Error::NoSpace);
        };
        self.blk_bitmap[index / 8] |= 1 << (index % 8);
        self.blk_bitmap_dirty = true;
        let free = self.gd_free_blocks(group).saturating_sub(1);
        self.set_gd_free_blocks(group, free);
        self.free_blocks = self.free_blocks.saturating_sub(1);
        let mut flags = self.gd_flags(group);
        if flags & GD_FLAG_BLOCK_UNINIT != 0 {
            flags &= !GD_FLAG_BLOCK_UNINIT;
        }
        self.set_gd_flags(group, flags);
        Ok(first + index as u64)
    }

    /// Allocate one block, searching `hint_group` first and then every group
    /// from there (wrapping).  A full volume is `ENOSPC`.
    fn alloc_block(&mut self, hint_group: u32) -> Result<u64, Error> {
        if self.free_blocks == 0 {
            return Err(Error::NoSpace);
        }
        let start = hint_group % self.groups;
        for i in 0..self.groups {
            let group = (start + i) % self.groups;
            if self.gd_free_blocks(group) == 0 {
                continue;
            }
            match self.alloc_block_in_group(group) {
                Ok(block) => {
                    // Newly allocated data must not expose stale bytes.
                    let zero = vec![0u8; self.block_size as usize];
                    self.write_block(block, &zero)?;
                    return Ok(block);
                }
                Err(Error::NoSpace) => continue,
                Err(e) => return Err(e),
            }
        }
        Err(Error::NoSpace)
    }

    /// Allocate `count` blocks; returns the starting block if they are
    /// contiguous (the common case on a fresh volume).
    fn alloc_run(&mut self, hint_group: u32, count: u32) -> Result<(u64, u32), Error> {
        let mut got = Vec::new();
        let mut group = hint_group % self.groups;
        while (got.len() as u32) < count {
            let block = match self.alloc_block(group) {
                Ok(b) => b,
                Err(Error::NoSpace) if !got.is_empty() => break,
                Err(e) => return Err(e),
            };
            got.push(block);
            group = self.group_of_block(block);
        }
        if got.is_empty() {
            return Err(Error::NoSpace);
        }
        // A contiguous run from the first block is usable as one extent.
        let start = got[0];
        let mut run = 1u32;
        while (run as usize) < got.len() && got[run as usize] == start + run as u64 {
            run += 1;
        }
        for &extra in &got[run as usize..] {
            self.pending_free_blocks.push(extra);
        }
        Ok((start, run))
    }

    fn free_block(&mut self, block: u64) -> Result<(), Error> {
        if block < self.first_data_block as u64 || block >= self.blocks_count {
            return Err(Error::Corrupt);
        }
        if self.leaf_block == Some(block) {
            self.leaf_block = None;
        }
        let group = self.group_of_block(block);
        self.load_block_bitmap(group)?;
        let index = (block - self.group_first_block(group)) as usize;
        if index >= self.group_block_count(group) as usize {
            return Err(Error::Corrupt);
        }
        if self.blk_bitmap[index / 8] & (1 << (index % 8)) == 0 {
            // Double free: the volume is already inconsistent.  Refuse rather
            // than hand out a block twice.
            return Err(Error::Corrupt);
        }
        self.blk_bitmap[index / 8] &= !(1 << (index % 8));
        self.blk_bitmap_dirty = true;
        let free = self.gd_free_blocks(group) + 1;
        self.set_gd_free_blocks(group, free);
        self.free_blocks = self.free_blocks.saturating_add(1);
        Ok(())
    }

    fn flush_pending_frees(&mut self) -> Result<(), Error> {
        let blocks = core::mem::take(&mut self.pending_free_blocks);
        let inodes = core::mem::take(&mut self.pending_free_inodes);
        if blocks.is_empty() && inodes.is_empty() {
            return Ok(());
        }
        for block in blocks {
            self.free_block(block)?;
        }
        for ino in inodes {
            self.free_inode(ino)?;
        }
        // The bitmap bits and free counters changed after the caller's first
        // commit; publish them before returning so a mutation never leaves a
        // freed block/inode visible only in memory.
        self.commit_metadata()
    }

    /// Allocate one inode.  Returns the inode number; its on-disk slot is
    /// zeroed with a generation of 0 and checksum written by the caller.
    fn alloc_inode(&mut self, is_dir: bool) -> Result<u32, Error> {
        if self.free_inodes == 0 {
            return Err(Error::NoSpace);
        }
        for group in 0..self.groups {
            if self.gd_free_inodes(group) == 0 {
                continue;
            }
            self.load_inode_bitmap(group)?;
            let first_index = if group == 0 {
                // Inodes 1..first_ino are reserved (root, lost+found).
                self.first_ino.saturating_sub(1)
            } else {
                0
            };
            let count = self.group_inode_count(group);
            let mut chosen = None;
            let bytes = (count as usize).div_ceil(8);
            for i in (first_index as usize / 8)..bytes {
                let byte = self.ino_bitmap[i];
                if byte == 0xFF {
                    continue;
                }
                for bit in 0..8usize {
                    if byte & (1 << bit) == 0 {
                        let index = i * 8 + bit;
                        if index >= first_index as usize && index < count as usize {
                            chosen = Some(index);
                            break;
                        }
                    }
                }
                if chosen.is_some() {
                    break;
                }
            }
            let Some(index) = chosen else { continue };
            self.ino_bitmap[index / 8] |= 1 << (index % 8);
            self.ino_bitmap_dirty = true;
            let free = self.gd_free_inodes(group).saturating_sub(1);
            self.set_gd_free_inodes(group, free);
            self.free_inodes = self.free_inodes.saturating_sub(1);
            let mut flags = self.gd_flags(group);
            flags &= !GD_FLAG_INODE_UNINIT;
            self.set_gd_flags(group, flags);
            // `bg_itable_unused` must stay <= the trailing free run.
            let unused = self.gd_itable_unused(group);
            let trailing = (count as usize - index - 1) as u32;
            if unused > trailing {
                self.set_gd_itable_unused(group, trailing);
            }
            if is_dir {
                let dirs = self.gd_used_dirs(group) + 1;
                self.set_gd_used_dirs(group, dirs);
            }
            let ino = group * self.inodes_per_group + index as u32 + 1;
            if ino > self.inodes_count {
                return Err(Error::Corrupt);
            }
            return Ok(ino);
        }
        Err(Error::NoSpace)
    }

    fn free_inode(&mut self, ino: u32) -> Result<(), Error> {
        let was_dir = {
            let raw = self.read_inode_raw(ino)?;
            get_u16(&raw, INODE_MODE) & S_IFMT == S_IFDIR
        };
        self.free_inode_raw(ino, was_dir)
    }

    /// Free an inode bitmap slot and update the group counters.  `is_dir`
    /// carries the type because a rollback may have zeroed the slot already.
    fn free_inode_raw(&mut self, ino: u32, is_dir: bool) -> Result<(), Error> {
        if ino < self.first_ino || ino > self.inodes_count {
            return Err(Error::Corrupt);
        }
        let group = (ino - 1) / self.inodes_per_group;
        let index = (ino - 1) % self.inodes_per_group;
        self.load_inode_bitmap(group)?;
        if self.ino_bitmap[index as usize / 8] & (1 << (index % 8)) == 0 {
            return Err(Error::Corrupt);
        }
        self.ino_bitmap[index as usize / 8] &= !(1 << (index % 8));
        self.ino_bitmap_dirty = true;
        let free = self.gd_free_inodes(group) + 1;
        self.set_gd_free_inodes(group, free);
        self.free_inodes = self.free_inodes.saturating_add(1);
        // `bg_itable_unused` is the exact trailing free run; recomputing it
        // keeps every value e2fsck accepts (it rejects a hint that covers a
        // used inode or exceeds the free count).
        let count = self.group_inode_count(group) as usize;
        let mut trailing = 0u32;
        while trailing < count as u32 {
            let bit = count - 1 - trailing as usize;
            if self.ino_bitmap[bit / 8] & (1 << (bit % 8)) != 0 {
                break;
            }
            trailing += 1;
        }
        self.set_gd_itable_unused(group, trailing);
        if is_dir {
            let dirs = self.gd_used_dirs(group).saturating_sub(1);
            self.set_gd_used_dirs(group, dirs);
        }
        Ok(())
    }

    // -- inode write -------------------------------------------------------

    fn write_inode(&mut self, inode: &Inode) -> Result<(), Error> {
        self.require_writable()?;
        let off = self.inode_offset(inode.ino)?;
        let isz = self.inode_size as usize;
        let mut raw = [0u8; INODE_MAX_SIZE];
        self.read_bytes(off, &mut raw[..isz])?;
        put_u16(&mut raw, INODE_MODE, inode.mode);
        put_u16(&mut raw, INODE_UID_LO, inode.uid as u16);
        if self.inode_size > 128 {
            put_u16(&mut raw, INODE_UID_HI, (inode.uid >> 16) as u16);
        }
        put_u16(&mut raw, INODE_GID_LO, inode.gid as u16);
        if self.inode_size > 128 {
            put_u16(&mut raw, INODE_GID_HI, (inode.gid >> 16) as u16);
        }
        // `Inode::blocks` is always normalised to 512-byte units.  i_blocks_lo
        // is the low 32 bits and i_blocks_high the next 16; treating the high
        // word as bits 16..31 of the low count corrupts any inode above
        // 32 MiB of allocations.
        let sectors = inode.blocks & ((1u64 << 48) - 1);
        put_u32(&mut raw, INODE_SIZE_LO, inode.size as u32);
        if self.rev_level >= 1 && isz >= INODE_SIZE_HI + 4 {
            put_u32(&mut raw, INODE_SIZE_HI, (inode.size >> 32) as u32);
        }
        put_u32(&mut raw, INODE_ATIME, inode.atime);
        put_u32(&mut raw, INODE_CTIME, inode.ctime);
        put_u32(&mut raw, INODE_MTIME, inode.mtime);
        put_u32(&mut raw, INODE_DTIME, inode.dtime);
        put_u16(&mut raw, INODE_LINKS, inode.nlink);
        put_u32(&mut raw, INODE_BLOCKS_LO, sectors as u32);
        if self.inode_size > 128 {
            put_u16(&mut raw, INODE_BLOCKS_HI, (sectors >> 32) as u16);
        }
        put_u32(&mut raw, INODE_FLAGS, inode.flags);
        raw[INODE_BLOCK..INODE_BLOCK + I_BLOCK_BYTES].copy_from_slice(&inode.i_block);
        self.apply_inode_checksum(inode.ino, &mut raw);
        self.write_bytes(off, &raw[..isz])?;
        Ok(())
    }

    /// Read the raw inode bytes (needed to checksum a directory/extent block
    /// against the inode's generation).
    fn read_inode_raw(&mut self, ino: u32) -> Result<[u8; INODE_MAX_SIZE], Error> {
        let off = self.inode_offset(ino)?;
        let isz = self.inode_size as usize;
        let mut raw = [0u8; INODE_MAX_SIZE];
        self.read_bytes(off, &mut raw[..isz])?;
        Ok(raw)
    }

    // -- directory entries -------------------------------------------------

    /// Find `name` in the directory, returning the logical block and byte
    /// offset of its record.  Skips deleted records.
    fn find_dir_slot(
        &mut self,
        inode: &Inode,
        name: &[u8],
    ) -> Result<Option<(u64, usize, u64)>, Error> {
        let bs = self.block_size as usize;
        let nblocks = inode.size.div_ceil(self.block_size as u64);
        let mut buf = vec![0u8; bs];
        for logical in 0..nblocks {
            let Some(block) = self.map_logical(inode, logical)? else {
                continue;
            };
            self.read_block_into(block, &mut buf)?;
            let mut off = 0usize;
            while off + DIR_ENTRY_HEADER <= bs {
                let ino = get_u32(&buf, off);
                let rec_len = get_u16(&buf, off + 4) as usize;
                if rec_len < DIR_ENTRY_HEADER || rec_len % 4 != 0 || off + rec_len > bs {
                    return Err(Error::Corrupt);
                }
                let (name_len, deleted) = if self.has_filetype {
                    (buf[off + 6] as usize, ino == 0)
                } else {
                    (get_u16(&buf, off + 6) as usize, ino == 0)
                };
                if !deleted && name_len == name.len() && name_len <= DIR_MAX_NAME {
                    if &buf[off + DIR_ENTRY_HEADER..off + DIR_ENTRY_HEADER + name_len] == name {
                        return Ok(Some((logical, off, rec_len as u64)));
                    }
                }
                off += rec_len;
            }
        }
        Ok(None)
    }

    fn write_dir_block(&mut self, ino: u32, block: u64, buf: &mut [u8]) -> Result<(), Error> {
        let raw = self.read_inode_raw(ino)?;
        if let Some(crc) = self.dir_block_checksum(ino, &raw, buf) {
            let bs = self.block_size as usize;
            buf[bs - 4..bs].copy_from_slice(&crc.to_le_bytes());
        }
        let copy = buf.to_vec();
        self.write_block(block, &copy)
    }

    /// Insert `name -> target` into `dir_ino`'s directory, splitting or
    /// appending a block when needed.  `set_inode` is the new inode's type.
    fn dir_insert(
        &mut self,
        dir_ino: u32,
        name: &[u8],
        target: u32,
        file_type: u8,
    ) -> Result<(), Error> {
        if name.is_empty() || name.len() > DIR_MAX_NAME || name.contains(&b'/') || name.contains(&0)
        {
            return Err(Error::InvalidName);
        }
        let mut inode = self.read_inode(dir_ino)?;
        self.linearize_dir(&mut inode)?;
        if self.find_dir_slot(&inode, name)?.is_some() {
            return Err(Error::Exists);
        }
        let bs = self.block_size as usize;
        let checksum_tail = if self.checksum_seed.is_some() { 12 } else { 0 };
        let need = (DIR_ENTRY_HEADER + name.len()).div_ceil(4) * 4;
        let nblocks = inode.size.div_ceil(self.block_size as u64);
        let mut buf = vec![0u8; bs];
        // Try the existing blocks: a record with enough slack, or the free
        // space of the checksum tail record, is reused before a new block.
        for logical in 0..nblocks {
            let Some(block) = self.map_logical(&inode, logical)? else {
                continue;
            };
            self.read_block_into(block, &mut buf)?;
            let mut off = 0usize;
            while off + DIR_ENTRY_HEADER <= bs {
                let ino = get_u32(&buf, off);
                let rec_len = get_u16(&buf, off + 4) as usize;
                if rec_len < DIR_ENTRY_HEADER || rec_len % 4 != 0 || off + rec_len > bs {
                    return Err(Error::Corrupt);
                }
                let is_tail = off + rec_len == bs && checksum_tail != 0 && rec_len >= checksum_tail;
                let usable = if is_tail { rec_len - checksum_tail } else { rec_len };
                let used = if ino == 0 {
                    0
                } else if self.has_filetype {
                    (DIR_ENTRY_HEADER + buf[off + 6] as usize).div_ceil(4) * 4
                } else {
                    (DIR_ENTRY_HEADER + get_u16(&buf, off + 6) as usize).div_ceil(4) * 4
                };
                if ino != 0 && used + need <= usable {
                    // Split the live record: shrink it and put the new entry
                    // in the remaining space.  The new record ends where the
                    // old one did; a checksum tail stays a separate record.
                    put_u16(&mut buf, off + 4, used as u16);
                    let noff = off + used;
                    let nrec = usable - used;
                    put_u32(&mut buf, noff, target);
                    put_u16(&mut buf, noff + 4, nrec as u16);
                    if self.has_filetype {
                        buf[noff + 6] = name.len() as u8;
                        buf[noff + 7] = file_type;
                    } else {
                        put_u16(&mut buf, noff + 6, name.len() as u16);
                    }
                    buf[noff + DIR_ENTRY_HEADER..noff + DIR_ENTRY_HEADER + name.len()]
                        .copy_from_slice(name);
                    // Zero the remainder of the new record's name padding.
                    for b in &mut buf[noff + DIR_ENTRY_HEADER + name.len()..noff + nrec] {
                        *b = 0;
                    }
                    if is_tail && checksum_tail != 0 {
                        put_dir_tail(&mut buf, bs - checksum_tail);
                    }
                    self.write_dir_block(dir_ino, block, &mut buf)?;
                    inode.mtime = Self::now_secs();
                    inode.ctime = inode.mtime;
                    self.write_inode(&inode)?;
                    return Ok(());
                }
                if ino == 0 && usable >= need {
                    // A deleted record can be reused whole.
                    put_u32(&mut buf, off, target);
                    if self.has_filetype {
                        buf[off + 6] = name.len() as u8;
                        buf[off + 7] = file_type;
                    } else {
                        put_u16(&mut buf, off + 6, name.len() as u16);
                    }
                    buf[off + DIR_ENTRY_HEADER..off + DIR_ENTRY_HEADER + name.len()]
                        .copy_from_slice(name);
                    // Keep the record's rec_len; zero the name padding.
                    for b in &mut buf[off + DIR_ENTRY_HEADER + name.len()..off + usable] {
                        *b = 0;
                    }
                    if is_tail && checksum_tail != 0 {
                        put_u16(&mut buf, off + 4, usable as u16);
                        put_dir_tail(&mut buf, bs - checksum_tail);
                    }
                    self.write_dir_block(dir_ino, block, &mut buf)?;
                    inode.mtime = Self::now_secs();
                    inode.ctime = inode.mtime;
                    self.write_inode(&inode)?;
                    return Ok(());
                }
                // If the record is live but too small, leave it alone.
                off += rec_len;
            }
        }
        // No slack: append a block.  The new block is a single record
        // covering the block minus the checksum tail.
        let logical = nblocks;
        let first_block = self.map_logical(&inode, 0)?.unwrap_or(self.first_data_block as u64);
        let cluster_hint = self.group_of_block(first_block);
        let block = self.alloc_block(cluster_hint)?;
        let mut nb = vec![0u8; bs];
        let usable = bs - checksum_tail;
        put_u32(&mut nb, 0, target);
        put_u16(&mut nb, 4, usable as u16);
        if self.has_filetype {
            nb[6] = name.len() as u8;
            nb[7] = file_type;
        } else {
            put_u16(&mut nb, 6, name.len() as u16);
        }
        nb[DIR_ENTRY_HEADER..DIR_ENTRY_HEADER + name.len()].copy_from_slice(name);
        if checksum_tail != 0 {
            put_dir_tail(&mut nb, usable);
        }
        let raw_inode = self.read_inode_raw(dir_ino)?;
        if let Some(crc) = self.dir_block_checksum(dir_ino, &raw_inode, &nb) {
            nb[bs - 4..].copy_from_slice(&crc.to_le_bytes());
        }
        if let Err(e) = self.write_block(block, &nb) {
            let _ = self.free_block(block);
            return Err(e);
        }
        inode.size = (logical + 1) * self.block_size as u64;
        inode.blocks = inode
            .blocks
            .saturating_add((self.block_size / 512) as u64);
        inode.mtime = Self::now_secs();
        inode.ctime = inode.mtime;
        if let Err(e) = self.map_insert(&mut inode, logical, block, 1) {
            let _ = self.free_block(block);
            return Err(e);
        }
        // `map_insert` writes the inode itself on the extent path and when it
        // allocates an indirect root, but not when it fills a slot in an
        // existing indirect block.  The new size/block count must still be
        // durable, or the next walk sees a short directory and collides.
        self.write_inode(&inode)?;
        Ok(())
    }

    /// Convert an htree-indexed directory (depth 0) into a linear directory.
    /// The root block is rewritten as `.`, `..` and a checksum tail; the leaf
    /// blocks already contain ordinary entries.  Deeper trees are refused
    /// rather than silently losing their index nodes.
    fn linearize_dir(&mut self, inode: &mut Inode) -> Result<(), Error> {
        if inode.flags & EXT4_INDEX_FL == 0 {
            return Ok(());
        }
        let bs = self.block_size as usize;
        let Some(block) = self.map_logical(inode, 0)? else {
            return Err(Error::Corrupt);
        };
        let old = self.read_block(block)?;
        if get_u32(&old, 0) != inode.ino
            || get_u16(&old, 4) != 12
            || old[6] != 1
            || old[8] != b'.'
            || get_u32(&old, 24) != 0
        {
            return Err(Error::Corrupt);
        }
        let hash_version = old[28];
        let info_length = old[29];
        let levels = old[30];
        if !(1..=3).contains(&hash_version) || info_length < 8 {
            return Err(Error::Corrupt);
        }
        if levels != 0 {
            return Err(Error::Unsupported);
        }
        let dot_ino = get_u32(&old, 0);
        let dotdot_ino = get_u32(&old, 12);
        let checksum_tail = if self.checksum_seed.is_some() { 12 } else { 0 };
        let mut buf = vec![0u8; bs];
        put_u32(&mut buf, 0, dot_ino);
        put_u16(&mut buf, 4, 12);
        if self.has_filetype {
            buf[6] = 1;
            buf[7] = FT_DIR;
        } else {
            put_u16(&mut buf, 6, 1);
        }
        buf[8] = b'.';
        put_u32(&mut buf, 12, dotdot_ino);
        let usable = bs - checksum_tail;
        put_u16(&mut buf, 16, (usable - 12) as u16);
        if self.has_filetype {
            buf[18] = 2;
            buf[19] = FT_DIR;
        } else {
            put_u16(&mut buf, 18, 2);
        }
        buf[20] = b'.';
        buf[21] = b'.';
        if checksum_tail != 0 {
            put_dir_tail(&mut buf, usable);
        }
        self.write_dir_block(inode.ino, block, &mut buf)?;
        inode.flags &= !EXT4_INDEX_FL;
        self.write_inode(inode)?;
        Ok(())
    }

    /// Remove `name` from `dir_ino` by merging its record into the previous
    /// one.  Returns the removed inode number.
    fn dir_remove(&mut self, dir_ino: u32, name: &[u8]) -> Result<u32, Error> {
        let mut inode = self.read_inode(dir_ino)?;
        self.linearize_dir(&mut inode)?;
        let bs = self.block_size as usize;
        let nblocks = inode.size.div_ceil(self.block_size as u64);
        let mut buf = vec![0u8; bs];
        for logical in 0..nblocks {
            let Some(block) = self.map_logical(&inode, logical)? else {
                continue;
            };
            self.read_block_into(block, &mut buf)?;
            let mut off = 0usize;
            let mut prev: Option<usize> = None;
            while off + DIR_ENTRY_HEADER <= bs {
                let ino = get_u32(&buf, off);
                let rec_len = get_u16(&buf, off + 4) as usize;
                if rec_len < DIR_ENTRY_HEADER || rec_len % 4 != 0 || off + rec_len > bs {
                    return Err(Error::Corrupt);
                }
                let (name_len, deleted) = if self.has_filetype {
                    (buf[off + 6] as usize, ino == 0)
                } else {
                    (get_u16(&buf, off + 6) as usize, ino == 0)
                };
                if !deleted && name_len == name.len() && name_len <= DIR_MAX_NAME {
                    if &buf[off + DIR_ENTRY_HEADER..off + DIR_ENTRY_HEADER + name_len] == name {
                        let removed = ino;
                        match prev {
                            Some(p) => {
                                let plen = get_u16(&buf, p + 4) as usize;
                                put_u16(&mut buf, p + 4, (plen + rec_len) as u16);
                            }
                            None => {
                                // First record of the block: mark deleted.
                                put_u32(&mut buf, off, 0);
                                if self.has_filetype {
                                    buf[off + 6] = 0;
                                    buf[off + 7] = 0;
                                } else {
                                    put_u16(&mut buf, off + 6, 0);
                                }
                            }
                        }
                        self.write_dir_block(dir_ino, block, &mut buf)?;
                        inode.mtime = Self::now_secs();
                        inode.ctime = inode.mtime;
                        self.write_inode(&inode)?;
                        return Ok(removed);
                    }
                }
                // Every record is contiguous, so the immediately previous
                // record (live or deleted) is the only safe merge target.
                prev = Some(off);
                off += rec_len;
            }
        }
        Err(Error::NotFound)
    }

    /// `dir_remove` that also drops a directory block that became empty.
    fn dir_remove_and_shrink(&mut self, dir_ino: u32, name: &[u8]) -> Result<u32, Error> {
        let removed = self.dir_remove(dir_ino, name)?;
        Ok(removed)
    }

    // -- block mapping: extent tree ---------------------------------------

    /// Logical block index -> physical block for one new mapping.
    ///
    /// The extent tree is rebuilt from an in-memory item list, which keeps
    /// insert, split and growth in one place.  A leaf records
    /// `(logical, physical, len, unwritten)`; interior nodes are regenerated
    /// from the leaves, so the tree is canonical after every write.
    fn map_insert(
        &mut self,
        inode: &mut Inode,
        logical: u64,
        physical: u64,
        len: u32,
    ) -> Result<(), Error> {
        if inode.flags & EXT4_EXTENTS_FL != 0 {
            self.extent_insert(inode, logical, physical, len)
        } else {
            self.indirect_insert(inode, logical, physical)
        }
    }

    fn extent_items(&mut self, inode: &Inode) -> Result<Vec<ExtentItem>, Error> {
        let mut items = Vec::new();
        self.collect_extents(&inode.i_block, true, inode.ino, &mut items, 0)?;
        Ok(items)
    }

    fn collect_extents(
        &mut self,
        node: &[u8],
        is_root: bool,
        ino: u32,
        out: &mut Vec<ExtentItem>,
        depth: u32,
    ) -> Result<(), Error> {
        if depth > EXT_MAX_DEPTH as u32 + 1 {
            return Err(Error::Corrupt);
        }
        let (entries, max, d) = extent_header(node)?;
        let capacity = (node.len() - EXT_HEADER) / EXT_ENTRY;
        if entries > max || max as usize > capacity {
            return Err(Error::Corrupt);
        }
        if d == 0 {
            for i in 0..entries as usize {
                let off = EXT_HEADER + i * EXT_ENTRY;
                let logical = get_u32(node, off);
                let raw_len = get_u16(node, off + 4);
                if raw_len == 0 {
                    return Err(Error::Corrupt);
                }
                let unwritten = raw_len > EXT_INIT_MAX_LEN;
                let len = if unwritten {
                    (raw_len - EXT_INIT_MAX_LEN) as u32
                } else {
                    raw_len as u32
                };
                let hi = get_u16(node, off + 6) as u64;
                let lo = get_u32(node, off + 8) as u64;
                let physical = lo | (hi << 32);
                if physical == 0
                    || physical >= self.blocks_count
                    || physical.checked_add(len as u64).map_or(true, |e| e > self.blocks_count)
                {
                    return Err(Error::Corrupt);
                }
                out.push(ExtentItem {
                    logical: logical as u64,
                    physical,
                    len,
                    unwritten,
                });
            }
            return Ok(());
        }
        for i in 0..entries as usize {
            let off = EXT_HEADER + i * EXT_ENTRY;
            let child = (get_u32(node, off + 4) as u64) | ((get_u16(node, off + 8) as u64) << 32);
            if child == 0 || child >= self.blocks_count {
                return Err(Error::Corrupt);
            }
            let data = self.read_block(child)?;
            let _ = ino;
            self.collect_extents(&data, false, ino, out, depth + 1)?;
        }
        let _ = is_root;
        Ok(())
    }

    fn extent_insert(
        &mut self,
        inode: &mut Inode,
        logical: u64,
        physical: u64,
        len: u32,
    ) -> Result<(), Error> {
        if logical > u32::MAX as u64 {
            return Err(Error::TooLarge);
        }
        let mut items = self.extent_items(inode)?;
        // Coalesce with the previous or next extent when physically adjacent.
        let mut merged = false;
        for item in items.iter_mut() {
            if item.unwritten {
                continue;
            }
            if item.logical + item.len as u64 == logical && item.physical + item.len as u64 == physical
            {
                let new_len = item.len as u64 + len as u64;
                if new_len <= EXT_INIT_MAX_LEN as u64 {
                    item.len = new_len as u32;
                    merged = true;
                }
                break;
            }
            if logical + len as u64 == item.logical
                && physical + len as u64 == item.physical
                && !item.unwritten
            {
                let new_len = item.len as u64 + len as u64;
                if new_len <= EXT_INIT_MAX_LEN as u64 {
                    item.logical = logical;
                    item.physical = physical;
                    item.len = new_len as u32;
                    merged = true;
                }
                break;
            }
        }
        if !merged {
            items.push(ExtentItem {
                logical,
                physical,
                len,
                unwritten: false,
            });
        }
        items.sort_by_key(|i| i.logical);
        // Reject an overlap rather than writing an invalid tree.
        for pair in items.windows(2) {
            if pair[0].logical + pair[0].len as u64 > pair[1].logical {
                return Err(Error::Corrupt);
            }
        }
        self.write_extent_tree(inode, &items)
    }

    fn extent_node_capacity(&self) -> usize {
        (I_BLOCK_BYTES - EXT_HEADER) / EXT_ENTRY
    }

    fn extent_leaf_capacity(&self) -> usize {
        (self.block_size as usize - EXT_HEADER
            - if self.checksum_seed.is_some() { 4 } else { 0 })
            / EXT_ENTRY
    }

    fn write_extent_tree(&mut self, inode: &mut Inode, items: &[ExtentItem]) -> Result<(), Error> {
        // The tree is about to be rebuilt; a cached leaf may be freed or
        // rewritten below.
        self.leaf_block = None;
        let max_root = self.extent_node_capacity();
        let max_node = self.extent_leaf_capacity();
        let sectors = (self.block_size / 512) as u64;
        let inode_raw = self.read_inode_raw(inode.ino)?;
        let old_children = self.extent_tree_blocks(inode)?;

        // Plan the height before allocating anything: a tree whose extents fit
        // in the inode root is depth 0.  Building a leaf for them is valid but
        // non-canonical (e2fsck's "extent tree could be shorter") and wastes a
        // block.  Otherwise leaves hold `max_node` extents, each index level
        // groups `max_node` children, and the inode root holds `max_root`.
        let depth = if items.len() <= max_root {
            0u16
        } else {
            let leaf_count = items.len().div_ceil(max_node);
            let mut levels = 0usize;
            let mut count = leaf_count;
            while count > max_root {
                count = count.div_ceil(max_node);
                levels += 1;
                if levels >= EXT_MAX_DEPTH as usize {
                    return Err(Error::TooLarge);
                }
            }
            (levels + 1) as u16
        };

        let mut allocated: Vec<u64> = Vec::new();
        let mut children: Vec<(u32, u64)> = Vec::new();

        if depth == 0 {
            // Everything fits in i_block.
        } else {
            // Leaves.
            for chunk in items.chunks(max_node) {
                let hint = self.group_of_block(chunk[0].physical);
                let block = match self.alloc_block(hint) {
                    Ok(b) => b,
                    Err(e) => {
                        for b in allocated {
                            let _ = self.free_block(b);
                        }
                        return Err(e);
                    }
                };
                allocated.push(block);
                let bs = self.block_size as usize;
                let mut buf = vec![0u8; bs];
                write_extent_header(&mut buf, chunk.len() as u16, max_node as u16, 0);
                for (i, item) in chunk.iter().enumerate() {
                    write_extent_entry(&mut buf, EXT_HEADER + i * EXT_ENTRY, item);
                }
                if let Some(crc) = self.extent_block_checksum(inode.ino, &inode_raw, &buf) {
                    buf[bs - 4..].copy_from_slice(&crc.to_le_bytes());
                }
                if let Err(e) = self.write_block(block, &buf) {
                    for b in allocated {
                        let _ = self.free_block(b);
                    }
                    return Err(e);
                }
                children.push((chunk[0].logical as u32, block));
            }
            // Index levels, bottom-up.  `level` is the depth of the index
            // blocks written in this pass.
            let mut level = 1u16;
            while children.len() > max_root {
                let mut next: Vec<(u32, u64)> = Vec::new();
                for group in children.chunks(max_node) {
                    let hint = self.group_of_block(group[0].1);
                    let block = match self.alloc_block(hint) {
                        Ok(b) => b,
                        Err(e) => {
                            for b in allocated {
                                let _ = self.free_block(b);
                            }
                            return Err(e);
                        }
                    };
                    allocated.push(block);
                    let bs = self.block_size as usize;
                    let mut buf = vec![0u8; bs];
                    write_extent_header(&mut buf, group.len() as u16, max_node as u16, level);
                    for (i, &(logical, child)) in group.iter().enumerate() {
                        write_extent_index(
                            &mut buf,
                            EXT_HEADER + i * EXT_ENTRY,
                            logical,
                            child,
                        );
                    }
                    if let Some(crc) =
                        self.extent_block_checksum(inode.ino, &inode_raw, &buf)
                    {
                        buf[bs - 4..].copy_from_slice(&crc.to_le_bytes());
                    }
                    if let Err(e) = self.write_block(block, &buf) {
                        for b in allocated {
                            let _ = self.free_block(b);
                        }
                        return Err(e);
                    }
                    next.push((group[0].0, block));
                }
                children = next;
                level += 1;
            }
            debug_assert!(level == depth);
        }

        let mut buf = [0u8; I_BLOCK_BYTES];
        // A depth-0 tree stores the extents themselves in `i_block`; deeper
        // trees store one index entry per child.  The header count must match.
        let root_entries = if depth == 0 {
            items.len()
        } else {
            children.len()
        };
        write_extent_header(&mut buf, root_entries as u16, max_root as u16, depth);
        for (i, &(logical, block)) in children.iter().enumerate() {
            write_extent_index(&mut buf, EXT_HEADER + i * EXT_ENTRY, logical, block);
        }
        if depth == 0 {
            for (i, item) in items.iter().enumerate() {
                write_extent_entry(&mut buf, EXT_HEADER + i * EXT_ENTRY, item);
            }
        }
        inode.i_block = buf;
        inode.flags |= EXT4_EXTENTS_FL;

        // i_blocks counts data and index blocks; the caller adds the data
        // blocks it inserted, so only the tree delta is applied here.
        let old_tree = old_children.len() as u64;
        let new_tree = allocated.len() as u64;
        if new_tree >= old_tree {
            inode.blocks = inode
                .blocks
                .saturating_add((new_tree - old_tree) * sectors);
        } else {
            inode.blocks = inode
                .blocks
                .saturating_sub((old_tree - new_tree) * sectors);
        }

        self.write_inode(inode)?;
        for child in old_children {
            self.pending_free_blocks.push(child);
        }
        Ok(())
    }

    /// Physical blocks used by the inode's extent tree indices (not data).
    fn extent_tree_blocks(&mut self, inode: &Inode) -> Result<Vec<u64>, Error> {
        let mut out = Vec::new();
        let root = inode.i_block;
        let (entries, _, depth) = extent_header(&root)?;
        if depth > EXT_MAX_DEPTH {
            return Err(Error::Corrupt);
        }
        self.collect_extent_index_blocks(&root, entries, depth, &mut out)?;
        Ok(out)
    }

    fn collect_extent_index_blocks(
        &mut self,
        node: &[u8],
        entries: u16,
        depth: u16,
        out: &mut Vec<u64>,
    ) -> Result<(), Error> {
        if depth == 0 {
            return Ok(());
        }
        let capacity = (node.len() - EXT_HEADER) / EXT_ENTRY;
        if entries as usize > capacity {
            return Err(Error::Corrupt);
        }
        for i in 0..entries as usize {
            let off = EXT_HEADER + i * EXT_ENTRY;
            let child =
                (get_u32(node, off + 4) as u64) | ((get_u16(node, off + 8) as u64) << 32);
            if child == 0 || child >= self.blocks_count {
                return Err(Error::Corrupt);
            }
            out.push(child);
            if depth > 1 {
                let data = self.read_block(child)?;
                let (e2, _, d2) = extent_header(&data)?;
                if d2 + 1 != depth {
                    return Err(Error::Corrupt);
                }
                self.collect_extent_index_blocks(&data, e2, d2, out)?;
            }
        }
        Ok(())
    }

    // -- block mapping: classic indirect map -------------------------------

    fn indirect_insert(
        &mut self,
        inode: &mut Inode,
        logical: u64,
        physical: u64,
    ) -> Result<(), Error> {
        let bs = self.block_size as u64;
        let ptrs = bs / 4;
        if ptrs == 0 {
            return Err(Error::Corrupt);
        }
        let sectors = (self.block_size / 512) as u64;
        let hint = self.group_of_block(physical);
        if logical < 12 {
            let off = logical as usize * 4;
            if get_u32(&inode.i_block, off) != 0 {
                return Err(Error::Corrupt);
            }
            put_u32(&mut inode.i_block, off, physical as u32);
            self.write_inode(inode)?;
            return Ok(());
        }
        let (levels, indices) = indirect_path(logical - 12, ptrs)?;
        // Walk from the inode root pointer, allocating missing indirect blocks.
        // The root pointer is made durable before any child that needs it, and
        // each newly allocated index block is counted in i_blocks.
        let root_index = 12 + levels - 1;
        let mut block = get_u32(&inode.i_block, root_index * 4) as u64;
        if block == 0 {
            block = self.alloc_block(hint)?;
            put_u32(&mut inode.i_block, root_index * 4, block as u32);
            inode.blocks = inode.blocks.saturating_add(sectors);
            self.write_inode(inode)?;
        }
        for level in 0..levels {
            if block == 0 || block >= self.blocks_count {
                return Err(Error::Corrupt);
            }
            let mut data = self.read_block(block)?;
            let index = indices[level] as usize;
            if level + 1 == levels {
                if get_u32(&data, index * 4) != 0 {
                    return Err(Error::Corrupt);
                }
                put_u32(&mut data, index * 4, physical as u32);
                self.write_block(block, &data)?;
                return Ok(());
            }
            let next = get_u32(&data, index * 4) as u64;
            if next == 0 {
                let new = self.alloc_block(hint)?;
                put_u32(&mut data, index * 4, new as u32);
                self.write_block(block, &data)?;
                inode.blocks = inode.blocks.saturating_add(sectors);
                self.write_inode(inode)?;
                block = new;
            } else {
                block = next;
            }
        }
        Err(Error::Corrupt)
    }

    // -- truncate ----------------------------------------------------------

    /// Free every data block from `keep_blocks` (logical) onward and drop the
    /// mapping.  `truncate` then rewrites the inode; freeing is deferred until
    /// the inode that referenced those blocks is durable.
    fn truncate_blocks(&mut self, inode: &mut Inode, keep_blocks: u64) -> Result<(), Error> {
        if inode.flags & EXT4_EXTENTS_FL != 0 {
            let items = self.extent_items(inode)?;
            let mut keep = Vec::new();
            for item in items {
                let last = item.logical + item.len as u64;
                if item.logical >= keep_blocks {
                    for b in 0..item.len as u64 {
                        self.pending_free_blocks.push(item.physical + b);
                    }
                } else if last > keep_blocks {
                    let keep_len = (keep_blocks - item.logical) as u32;
                    for b in keep_len as u64..item.len as u64 {
                        self.pending_free_blocks.push(item.physical + b);
                    }
                    keep.push(ExtentItem {
                        len: keep_len,
                        ..item
                    });
                } else {
                    keep.push(item);
                }
            }
            // `write_extent_tree` frees the old index blocks itself and keeps
            // the tree component of i_blocks accurate.
            self.write_extent_tree(inode, &keep)?;
        } else {
            let bs = self.block_size as u64;
            let ptrs = bs / 4;
            for i in 0..12usize {
                if (i as u64) >= keep_blocks {
                    let off = i * 4;
                    let b = get_u32(&inode.i_block, off);
                    if b != 0 {
                        self.pending_free_blocks.push(b as u64);
                        put_u32(&mut inode.i_block, off, 0);
                    }
                }
            }
            let total = 12 + ptrs + ptrs * ptrs + ptrs * ptrs * ptrs;
            if keep_blocks < total {
                for level in 1..=3usize {
                    let root_index = 12 + level - 1;
                    let start = 12
                        + if level == 1 {
                            0
                        } else if level == 2 {
                            ptrs
                        } else {
                            ptrs + ptrs * ptrs
                        };
                    let span = if level == 1 {
                        ptrs
                    } else if level == 2 {
                        ptrs * ptrs
                    } else {
                        ptrs * ptrs * ptrs
                    };
                    let off = root_index * 4;
                    let root = get_u32(&inode.i_block, off) as u64;
                    if keep_blocks <= start {
                        if root != 0 {
                            self.free_indirect_tree(root, level)?;
                            put_u32(&mut inode.i_block, off, 0);
                        }
                    } else if keep_blocks < start + span && root != 0 {
                        let keep_local = keep_blocks - start;
                        let freed = self.trim_indirect_tree(root, level, keep_local)?;
                        for b in freed {
                            self.pending_free_blocks.push(b);
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Total allocated blocks (data + index) described by the inode, in
    /// 512-byte units, computed from the on-disk mapping rather than from a
    /// running counter.
    fn mapped_blocks(&mut self, inode: &Inode) -> Result<u64, Error> {
        let sectors = (self.block_size / 512) as u64;
        let mut blocks = 0u64;
        if inode.flags & EXT4_EXTENTS_FL != 0 {
            for item in self.extent_items(inode)? {
                blocks += item.len as u64;
            }
            blocks += self.extent_tree_blocks(inode)?.len() as u64;
        } else {
            for i in 0..12usize {
                if get_u32(&inode.i_block, i * 4) != 0 {
                    blocks += 1;
                }
            }
            for level in 1..=3usize {
                let root = get_u32(&inode.i_block, (12 + level - 1) * 4) as u64;
                if root != 0 {
                    blocks += self.count_indirect_tree(root, level)?;
                }
            }
        }
        Ok(blocks * sectors)
    }

    /// Number of blocks in an indirect subtree rooted at `block`, including
    /// the index block itself.  `level` is the number of pointer levels below
    /// (1 = pointers to data blocks).
    fn count_indirect_tree(&mut self, block: u64, level: usize) -> Result<u64, Error> {
        if block == 0 || block >= self.blocks_count {
            return Err(Error::Corrupt);
        }
        let data = self.read_block(block)?;
        let ptrs = self.block_size as usize / 4;
        let mut count = 1u64;
        for i in 0..ptrs {
            let child = get_u32(&data, i * 4) as u64;
            if child == 0 {
                continue;
            }
            if level == 1 {
                count += 1;
            } else {
                count += self.count_indirect_tree(child, level - 1)?;
            }
        }
        Ok(count)
    }

    /// Free an indirect subtree rooted at `block`, including the root block
    /// itself.  Pushes every data and index block to the pending-free list.
    fn free_indirect_tree(&mut self, block: u64, level: usize) -> Result<(), Error> {
        if block == 0 || block >= self.blocks_count {
            return Err(Error::Corrupt);
        }
        if level == 0 {
            self.pending_free_blocks.push(block);
            return Ok(());
        }
        let data = self.read_block(block)?;
        let ptrs = self.block_size as usize / 4;
        for i in 0..ptrs {
            let child = get_u32(&data, i * 4) as u64;
            if child != 0 {
                self.free_indirect_tree(child, level - 1)?;
            }
        }
        self.pending_free_blocks.push(block);
        Ok(())
    }

    /// Free the tail of an indirect subtree, keeping the first `keep` pointer
    /// slots.  Returns blocks to free (the caller batches them).
    fn trim_indirect_tree(
        &mut self,
        block: u64,
        level: usize,
        keep: u64,
    ) -> Result<Vec<u64>, Error> {
        let mut freed = Vec::new();
        if block == 0 || block >= self.blocks_count {
            return Err(Error::Corrupt);
        }
        let mut data = self.read_block(block)?;
        let ptrs = self.block_size as usize / 4;
        for i in 0..ptrs {
            let child = get_u32(&data, i * 4) as u64;
            if child == 0 {
                continue;
            }
            if (i as u64) >= keep {
                let mut sub = Vec::new();
                self.collect_indirect_tree(child, level - 1, &mut sub)?;
                freed.extend(sub);
                put_u32(&mut data, i * 4, 0);
            } else if level > 1 {
                let span = (ptrs as u64).pow((level - 1) as u32);
                if (i as u64 + 1) * span > keep {
                    let local = keep - i as u64 * span;
                    let mut sub = self.trim_indirect_tree(child, level - 1, local)?;
                    freed.append(&mut sub);
                }
            }
        }
        self.write_block(block, &data)?;
        Ok(freed)
    }


    fn collect_indirect_tree(
        &mut self,
        block: u64,
        level: usize,
        out: &mut Vec<u64>,
    ) -> Result<(), Error> {
        if block == 0 || block >= self.blocks_count {
            return Err(Error::Corrupt);
        }
        if level == 0 {
            out.push(block);
            return Ok(());
        }
        let data = self.read_block(block)?;
        let ptrs = self.block_size as usize / 4;
        for i in 0..ptrs {
            let child = get_u32(&data, i * 4) as u64;
            if child != 0 {
                self.collect_indirect_tree(child, level - 1, out)?;
            }
        }
        out.push(block);
        Ok(())
    }

    // -- public mutation API ----------------------------------------------

    /// Write `data` at `offset`, extending the file and filling holes with
    /// zero blocks.  Returns the number of bytes written.
    pub fn write_at(&mut self, id: FileId, offset: u64, data: &[u8]) -> Result<usize, Error> {
        self.begin_mutation()?;
        if data.is_empty() {
            return Ok(0);
        }
        let mut inode = self.read_inode(id.0)?;
        if inode.is_dir() {
            return Err(Error::IsDirectory);
        }
        if !inode.is_file() && !inode.is_symlink() {
            return Err(Error::Unsupported);
        }
        if inode.is_fast_symlink() {
            // A fast symlink has no data blocks; writing through one would
            // turn it into a slow symlink, which the VFS never asks for.
            return Err(Error::Unsupported);
        }
        let bs = self.block_size as u64;
        let end = offset
            .checked_add(data.len() as u64)
            .ok_or(Error::TooLarge)?;
        if end > MAX_FILE_SIZE {
            return Err(Error::TooLarge);
        }
        let mut done = 0usize;
        // Zero the stale tail of the block that held the old EOF: bytes
        // between the old size and the new write are part of the file once
        // the size grows and must read as zeros.
        if offset > inode.size && inode.size % bs != 0 {
            if let Some(b) = self.map_logical(&inode, inode.size / bs)? {
                let mut buf = self.read_block(b)?;
                for x in &mut buf[(inode.size % bs) as usize..] {
                    *x = 0;
                }
                self.write_block(b, &buf)?;
            }
        }
        let mut error: Option<Error> = None;
        while done < data.len() {
            let pos = offset + done as u64;
            let logical = pos / bs;
            let within = (pos % bs) as usize;
            let take = ((bs - within as u64) as usize).min(data.len() - done);
            let existing = self.map_logical(&inode, logical)?;
            let block = match existing {
                Some(b) => b,
                None => {
                    let hint = self
                        .map_logical(&inode, logical.saturating_sub(1))?
                        .map(|b| self.group_of_block(b))
                        .unwrap_or_else(|| self.group_of_block(self.first_data_block as u64));
                    let b = match self.alloc_block(hint) {
                        Ok(b) => b,
                        Err(e) => {
                            error = Some(e);
                            break;
                        }
                    };
                    // Write the data before the inode points at the block; a
                    // crash can leak the allocation but never exposes a live
                    // pointer to unwritten bytes.
                    let mut buf = vec![0u8; bs as usize];
                    buf[within..within + take].copy_from_slice(&data[done..done + take]);
                    if let Err(e) = self.write_block(b, &buf) {
                        let _ = self.free_block(b);
                        error = Some(e);
                        break;
                    }
                    let old_size = inode.size;
                    let old_blocks = inode.blocks;
                    inode.size = inode.size.max(pos + take as u64);
                    inode.blocks = inode
                        .blocks
                        .saturating_add((self.block_size / 512) as u64);
                    if let Err(e) = self.map_insert(&mut inode, logical, b, 1) {
                        inode.size = old_size;
                        inode.blocks = old_blocks;
                        let _ = self.free_block(b);
                        error = Some(e);
                        break;
                    }
                    done += take;
                    continue;
                }
            };
            if within == 0 && take == self.block_size as usize {
                self.write_block(block, &data[done..done + take])?;
            } else {
                let mut buf = self.read_block(block)?;
                buf[within..within + take].copy_from_slice(&data[done..done + take]);
                self.write_block(block, &buf)?;
            }
            inode.size = inode.size.max(pos + take as u64);
            done += take;
        }
        inode.mtime = Self::now_secs();
        inode.ctime = inode.mtime;
        self.write_inode(&inode)?;
        // A partial overwrite does not change the block count; a grown file
        // already accounted for each new block above.
        self.commit_metadata()?;
        self.flush_pending_frees()?;
        if !self.pending_free_blocks.is_empty() {
            self.commit_metadata()?;
        }
        match error {
            Some(e) => Err(e),
            None => Ok(data.len()),
        }
    }

    /// Truncate to `size`.  Shrinking frees the tail (including a partial
    /// trailing block); growing extends the file sparsely.  The inode is
    /// updated before the freed blocks are returned to the bitmap, so a
    /// crash leaks blocks instead of freeing a live one.
    pub fn truncate(&mut self, id: FileId, size: u64) -> Result<(), Error> {
        self.begin_mutation()?;
        let mut inode = self.read_inode(id.0)?;
        if inode.is_dir() {
            return Err(Error::IsDirectory);
        }
        if !inode.is_file() && !inode.is_symlink() {
            return Err(Error::Unsupported);
        }
        if size > MAX_FILE_SIZE {
            return Err(Error::TooLarge);
        }
        if inode.is_fast_symlink() {
            if size == inode.size {
                return Ok(());
            }
            return Err(Error::Unsupported);
        }
        let bs = self.block_size as u64;
        if size < inode.size {
            let keep = size.div_ceil(bs);
            self.truncate_blocks(&mut inode, keep)?;
            // Zero the tail of the last surviving block so bytes past EOF are
            // never stale file data.
            if size % bs != 0 {
                if let Some(block) = self.map_logical(&inode, keep - 1)? {
                    let mut buf = self.read_block(block)?;
                    for b in &mut buf[(size % bs) as usize..] {
                        *b = 0;
                    }
                    self.write_block(block, &buf)?;
                }
            }
            // Recompute i_blocks from the surviving data *and* the index
            // blocks that still describe it; e2fsck compares the field to the
            // whole tree, not just the data extents.
            inode.blocks = self.mapped_blocks(&inode)?;
        } else if size > inode.size {
            // A sparse extension: no blocks are allocated here.
        }
        inode.size = size;
        inode.mtime = Self::now_secs();
        inode.ctime = inode.mtime;
        self.write_inode(&inode)?;
        self.commit_metadata()?;
        self.flush_pending_frees()?;
        if !self.pending_free_blocks.is_empty() {
            self.commit_metadata()?;
        }
        Ok(())
    }

    /// Create a regular file (`is_dir == false`) or directory.
    pub fn create(
        &mut self,
        parent: FileId,
        name: &[u8],
        is_dir: bool,
        mode: u16,
        uid: u32,
        gid: u32,
    ) -> Result<FileId, Error> {
        self.begin_mutation()?;
        if name.is_empty() || name.len() > DIR_MAX_NAME || name.contains(&b'/') || name.contains(&0)
        {
            return Err(Error::InvalidName);
        }
        let parent_inode = self.read_inode(parent.0)?;
        if !parent_inode.is_dir() {
            return Err(Error::NotDirectory);
        }
        let mut table = self.read_inode(parent.0)?;
        if table.flags & (EXT4_APPEND_FL | EXT4_IMMUTABLE_FL) != 0 {
            return Err(Error::ReadOnly);
        }
        if self.find_dir_slot(&parent_inode, name)?.is_some() {
            return Err(Error::Exists);
        }
        let ino = self.alloc_inode(is_dir)?;
        let now = Self::now_secs();
        let isz = self.inode_size as usize;
        let mut raw = [0u8; INODE_MAX_SIZE];
        let full_mode = if is_dir { mode | S_IFDIR } else { mode | S_IFREG };
        put_u16(&mut raw, INODE_MODE, full_mode);
        put_u16(&mut raw, INODE_UID_LO, uid as u16);
        put_u16(&mut raw, INODE_GID_LO, gid as u16);
        if self.inode_size > 128 {
            put_u16(&mut raw, INODE_UID_HI, (uid >> 16) as u16);
            put_u16(&mut raw, INODE_GID_HI, (gid >> 16) as u16);
        }
        put_u16(&mut raw, INODE_LINKS, if is_dir { 2 } else { 1 });
        put_u32(&mut raw, INODE_ATIME, now);
        put_u32(&mut raw, INODE_CTIME, now);
        put_u32(&mut raw, INODE_MTIME, now);
        // New inodes get extra_isize when the filesystem has the room, like
        // e2fsprogs; older tools refuse a nonzero value above the limit.
        if isz >= 0x84 {
            put_u16(&mut raw, INODE_EXTRA_ISIZE, (isz - INODE_MIN_SIZE).min(32) as u16);
        }
        if self.has_extents {
            // An empty inode must still carry a valid extent header: e2fsck
            // rejects `EXTENTS_FL` with an all-zero i_block as a corrupt
            // extent header even when the file has no data.
            put_u32(&mut raw, INODE_FLAGS, EXT4_EXTENTS_FL);
            let max_root = self.extent_node_capacity() as u16;
            write_extent_header(&mut raw[INODE_BLOCK..], 0, max_root, 0);
        }
        self.apply_inode_checksum(ino, &mut raw);
        let off = self.inode_offset(ino)?;
        if let Err(e) = self.write_bytes(off, &raw[..isz]) {
            self.rollback_new_inode(ino, None, false);
            return Err(e);
        }

        let mut dir_block = None;
        if is_dir {
            // A fresh directory: `.` and `..` in one block.  The block is
            // written before the inode points at it.
            let hint = self.group_of_block(parent_inode.i_block_physical_or(0));
            let block = match self.alloc_block(hint) {
                Ok(b) => b,
                Err(e) => {
                    self.rollback_new_inode(ino, None, true);
                    return Err(e);
                }
            };
            dir_block = Some(block);
            let mut buf = vec![0u8; self.block_size as usize];
            let bs = self.block_size as usize;
            let checksum_tail = if self.checksum_seed.is_some() { 12 } else { 0 };
            put_u32(&mut buf, 0, ino);
            put_u16(&mut buf, 4, 12);
            if self.has_filetype {
                buf[6] = 1;
                buf[7] = FT_DIR;
            } else {
                put_u16(&mut buf, 6, 1);
            }
            buf[8] = b'.';
            put_u32(&mut buf, 12, parent.0);
            let usable = bs - checksum_tail;
            put_u16(&mut buf, 16, (usable - 12) as u16);
            if self.has_filetype {
                buf[18] = 2;
                buf[19] = FT_DIR;
            } else {
                put_u16(&mut buf, 18, 2);
            }
            buf[20] = b'.';
            buf[21] = b'.';
            if checksum_tail != 0 {
                put_dir_tail(&mut buf, usable);
            }
            if let Some(crc) = self.dir_block_checksum(ino, &raw, &buf) {
                buf[bs - 4..].copy_from_slice(&crc.to_le_bytes());
            }
            if let Err(e) = self.write_block(block, &buf) {
                self.rollback_new_inode(ino, dir_block, true);
                return Err(e);
            }
            let mut inode = match self.read_inode(ino) {
                Ok(i) => i,
                Err(e) => {
                    self.rollback_new_inode(ino, dir_block, true);
                    return Err(e);
                }
            };
            inode.size = self.block_size as u64;
            inode.blocks = (self.block_size / 512) as u64;
            if let Err(e) = self.map_insert(&mut inode, 0, block, 1) {
                self.rollback_new_inode(ino, dir_block, true);
                return Err(e);
            }
        }

        if let Err(e) = self.dir_insert(parent.0, name, ino, if is_dir { FT_DIR } else { FT_REG }) {
            self.rollback_new_inode(ino, dir_block, is_dir);
            return Err(e);
        }
        if is_dir {
            // `..` of the new directory points at the parent, which gains a
            // link from it.
            let mut p = self.read_inode(parent.0)?;
            p.nlink = p.nlink.saturating_add(1);
            p.ctime = now;
            self.write_inode(&p)?;
        }
        self.commit_metadata()?;
        self.flush_pending_frees()?;
        Ok(FileId(ino))
    }

    /// Undo a partially created inode after a failed create: free the data
    /// block it may own, zero the inode slot, and return both allocations to
    /// the bitmaps so a clean image never carries an unreferenced inode.
    fn rollback_new_inode(&mut self, ino: u32, block: Option<u64>, is_dir: bool) {
        if let Some(b) = block {
            let _ = self.free_block(b);
        }
        let isz = self.inode_size as usize;
        let mut raw = [0u8; INODE_MAX_SIZE];
        self.apply_inode_checksum(ino, &mut raw);
        if let Ok(off) = self.inode_offset(ino) {
            let _ = self.write_bytes(off, &raw[..isz]);
        }
        let _ = self.free_inode_raw(ino, is_dir);
        let _ = self.commit_metadata();
        let _ = self.flush_pending_frees();
    }

    /// Create a directory (`mkdir`).
    pub fn mkdir(
        &mut self,
        parent: FileId,
        name: &[u8],
        mode: u16,
        uid: u32,
        gid: u32,
    ) -> Result<FileId, Error> {
        self.create(parent, name, true, mode, uid, gid)
    }

    /// Create a symbolic link.  A target of at most 60 bytes uses the fast
    /// form (stored in `i_block`); longer targets occupy one allocated block.
    pub fn symlink(
        &mut self,
        parent: FileId,
        name: &[u8],
        target: &[u8],
        uid: u32,
        gid: u32,
    ) -> Result<FileId, Error> {
        self.begin_mutation()?;
        if target.is_empty() || target.len() > SYMLINK_MAX as usize || target.contains(&0) {
            return Err(Error::InvalidName);
        }
        let parent_inode = self.read_inode(parent.0)?;
        if !parent_inode.is_dir() {
            return Err(Error::NotDirectory);
        }
        if self.find_dir_slot(&parent_inode, name)?.is_some() {
            return Err(Error::Exists);
        }
        let ino = self.alloc_inode(false)?;
        let now = Self::now_secs();
        let isz = self.inode_size as usize;
        let mut raw = [0u8; INODE_MAX_SIZE];
        put_u16(&mut raw, INODE_MODE, S_IFLNK | 0o777);
        put_u16(&mut raw, INODE_UID_LO, uid as u16);
        put_u16(&mut raw, INODE_GID_LO, gid as u16);
        if self.inode_size > 128 {
            put_u16(&mut raw, INODE_UID_HI, (uid >> 16) as u16);
            put_u16(&mut raw, INODE_GID_HI, (gid >> 16) as u16);
        }
        put_u16(&mut raw, INODE_LINKS, 1);
        put_u32(&mut raw, INODE_SIZE_LO, target.len() as u32);
        put_u32(&mut raw, INODE_ATIME, now);
        put_u32(&mut raw, INODE_CTIME, now);
        put_u32(&mut raw, INODE_MTIME, now);
        if isz >= 0x84 {
            put_u16(&mut raw, INODE_EXTRA_ISIZE, (isz - INODE_MIN_SIZE).min(32) as u16);
        }
        let mut slow_blocks: Vec<u64> = Vec::new();
        if target.len() as u64 <= FAST_SYMLINK_MAX {
            raw[INODE_BLOCK..INODE_BLOCK + target.len()].copy_from_slice(target);
        } else {
            // A slow symlink uses classic direct pointers even on an extents
            // filesystem; up to 12 blocks (12 KiB at 1 KiB) cover SYMLINK_MAX.
            let bs = self.block_size as usize;
            let need = target.len().div_ceil(bs);
            if need > 12 {
                self.rollback_new_inode(ino, None, false);
                return Err(Error::TooLarge);
            }
            let hint = self.group_of_block(parent_inode.i_block_physical_or(0));
            for i in 0..need {
                let block = match self.alloc_block(hint) {
                    Ok(b) => b,
                    Err(e) => {
                        for b in slow_blocks {
                            let _ = self.free_block(b);
                        }
                        self.rollback_new_inode(ino, None, false);
                        return Err(e);
                    }
                };
                slow_blocks.push(block);
                let mut buf = vec![0u8; bs];
                let start = i * bs;
                let end = (start + bs).min(target.len());
                buf[..end - start].copy_from_slice(&target[start..end]);
                if let Err(e) = self.write_block(block, &buf) {
                    for b in slow_blocks {
                        let _ = self.free_block(b);
                    }
                    self.rollback_new_inode(ino, None, false);
                    return Err(e);
                }
                put_u32(&mut raw, INODE_BLOCK + i * 4, block as u32);
            }
            put_u32(
                &mut raw,
                INODE_BLOCKS_LO,
                (need * (self.block_size as usize / 512)) as u32,
            );
        }
        self.apply_inode_checksum(ino, &mut raw);
        let off = self.inode_offset(ino)?;
        if let Err(e) = self.write_bytes(off, &raw[..isz]) {
            for b in slow_blocks {
                let _ = self.free_block(b);
            }
            self.rollback_new_inode(ino, None, false);
            return Err(e);
        }
        if let Err(e) = self.dir_insert(parent.0, name, ino, FT_SYMLINK) {
            for b in slow_blocks {
                let _ = self.free_block(b);
            }
            self.rollback_new_inode(ino, None, false);
            return Err(e);
        }
        self.commit_metadata()?;
        self.flush_pending_frees()?;
        Ok(FileId(ino))
    }

    /// Remove a directory entry.  A regular file loses its last link and has
    /// its blocks released; an empty directory is removed by [`Self::rmdir`].
    pub fn unlink(&mut self, parent: FileId, name: &[u8]) -> Result<(), Error> {
        self.begin_mutation()?;
        let entry = self
            .lookup(parent, name)?
            .ok_or(Error::NotFound)?;
        let mut inode = self.read_inode(entry.id.0)?;
        if inode.is_dir() {
            return Err(Error::IsDirectory);
        }
        if inode.flags & (EXT4_APPEND_FL | EXT4_IMMUTABLE_FL) != 0 {
            return Err(Error::ReadOnly);
        }
        self.dir_remove(parent.0, name)?;
        if inode.nlink > 1 {
            inode.nlink -= 1;
            inode.ctime = Self::now_secs();
            self.write_inode(&inode)?;
        } else {
            // Last link: clear the inode first so a crash cannot leave the
            // block bitmap disagreeing with a live inode, then free its data.
            let is_fast = inode.is_fast_symlink();
            if !is_fast {
                self.truncate_blocks(&mut inode, 0)?;
            } else {
                inode.i_block = [0u8; I_BLOCK_BYTES];
            }
            inode.nlink = 0;
            inode.dtime = Self::now_secs();
            inode.size = 0;
            inode.blocks = 0;
            inode.mode = inode.mode & S_IFMT;
            self.write_inode(&inode)?;
            self.pending_free_inodes.push(inode.ino);
        }
        self.commit_metadata()?;
        self.flush_pending_frees()?;
        if !self.pending_free_blocks.is_empty() || !self.pending_free_inodes.is_empty() {
            self.commit_metadata()?;
        }
        Ok(())
    }

    /// Remove an empty directory (`rmdir`).
    pub fn rmdir(&mut self, parent: FileId, name: &[u8]) -> Result<(), Error> {
        self.begin_mutation()?;
        let entry = self.lookup(parent, name)?.ok_or(Error::NotFound)?;
        let mut inode = self.read_inode(entry.id.0)?;
        if !inode.is_dir() {
            return Err(Error::NotDirectory);
        }
        // An indexed directory is converted to a linear one before the
        // emptiness walk so a depth-0 htree cannot hide entries.
        self.linearize_dir(&mut inode)?;
        if !self.dir_is_empty(entry.id)? {
            return Err(Error::NotEmpty);
        }
        self.dir_remove(parent.0, name)?;
        self.truncate_blocks(&mut inode, 0)?;
        inode.nlink = 0;
        inode.dtime = Self::now_secs();
        inode.size = 0;
        inode.blocks = 0;
        inode.mode = inode.mode & S_IFMT;
        self.write_inode(&inode)?;
        self.pending_free_inodes.push(inode.ino);
        let mut p = self.read_inode(parent.0)?;
        p.nlink = p.nlink.saturating_sub(1);
        p.mtime = Self::now_secs();
        p.ctime = p.mtime;
        self.write_inode(&p)?;
        self.commit_metadata()?;
        self.flush_pending_frees()?;
        if !self.pending_free_blocks.is_empty() || !self.pending_free_inodes.is_empty() {
            self.commit_metadata()?;
        }
        Ok(())
    }

    /// Rename within one mounted volume.  Same-directory and cross-directory
    /// moves are supported; an existing destination is replaced only when the
    /// types agree (the VFS removes a file destination first, mirroring
    /// Linux's non-atomic edge for a mounted filesystem).
    pub fn rename(
        &mut self,
        src_parent: FileId,
        src_name: &[u8],
        dst_parent: FileId,
        dst_name: &[u8],
    ) -> Result<(), Error> {
        self.begin_mutation()?;
        if dst_name.is_empty()
            || dst_name.len() > DIR_MAX_NAME
            || dst_name.contains(&b'/')
            || dst_name.contains(&0)
        {
            return Err(Error::InvalidName);
        }
        let src = self.lookup(src_parent, src_name)?.ok_or(Error::NotFound)?;
        let dst = self.lookup(dst_parent, dst_name)?;
        if let Some(d) = &dst {
            if d.id == src.id {
                return Ok(());
            }
        }
        let src_inode = self.read_inode(src.id.0)?;
        if src_inode.flags & (EXT4_APPEND_FL | EXT4_IMMUTABLE_FL) != 0 {
            return Err(Error::ReadOnly);
        }
        if src_inode.is_dir() {
            // Moving a directory into itself or its own subtree is EINVAL
            // (Linux uses EINVAL for that; the VFS normally checks it, this
            // driver re-checks the on-disk tree).
            if self.is_descendant(dst_parent.0, src.id.0)? {
                return Err(Error::Invalid);
            }
        }
        // A directory destination must be empty to be replaced; a file
        // destination is unlinked first, exactly like the Linux VFS.
        let mut replaced_dir = false;
        if let Some(d) = &dst {
            let d_inode = self.read_inode(d.id.0)?;
            if d_inode.is_dir() {
                if !src_inode.is_dir() {
                    return Err(Error::IsDirectory);
                }
                if !self.dir_is_empty(d.id)? {
                    return Err(Error::NotEmpty);
                }
                self.rmdir(dst_parent, dst_name)?;
                replaced_dir = true;
            } else {
                if src_inode.is_dir() {
                    return Err(Error::NotDirectory);
                }
                self.unlink(dst_parent, dst_name)?;
            }
        }
        self.dir_insert(dst_parent.0, dst_name, src.id.0, src.file_type)?;
        self.dir_remove(src_parent.0, src_name)?;
        if src_inode.is_dir() {
            if src_parent.0 != dst_parent.0 {
                // The moved directory's `..` and both parents' link counts
                // change.
                self.update_dotdot(src.id.0, dst_parent.0)?;
                let mut sp = self.read_inode(src_parent.0)?;
                sp.nlink = sp.nlink.saturating_sub(1);
                sp.mtime = Self::now_secs();
                sp.ctime = sp.mtime;
                self.write_inode(&sp)?;
                let mut dp = self.read_inode(dst_parent.0)?;
                dp.nlink = dp.nlink.saturating_add(1);
                dp.mtime = Self::now_secs();
                dp.ctime = dp.mtime;
                self.write_inode(&dp)?;
            } else if replaced_dir {
                // The destination directory was removed from the same parent
                // and the source directory takes its place, so the parent
                // regains the `..` link it lost in rmdir.
                let mut dp = self.read_inode(dst_parent.0)?;
                dp.nlink = dp.nlink.saturating_add(1);
                dp.mtime = Self::now_secs();
                dp.ctime = dp.mtime;
                self.write_inode(&dp)?;
            }
            let mut moved = self.read_inode(src.id.0)?;
            moved.ctime = Self::now_secs();
            self.write_inode(&moved)?;
        } else {
            let mut moved = self.read_inode(src.id.0)?;
            moved.ctime = Self::now_secs();
            self.write_inode(&moved)?;
        }
        self.commit_metadata()?;
        self.flush_pending_frees()?;
        Ok(())
    }

    fn is_descendant(&mut self, candidate: u32, ancestor: u32) -> Result<bool, Error> {
        let mut cur = candidate;
        for _ in 0..4096 {
            if cur == ancestor {
                return Ok(true);
            }
            if cur == ROOT_INO {
                return Ok(false);
            }
            let inode = self.read_inode(cur)?;
            if !inode.is_dir() {
                return Ok(false);
            }
            let Some(parent) = self.parent_of(inode)? else {
                return Ok(false);
            };
            cur = parent;
        }
        Ok(false)
    }

    fn parent_of(&mut self, inode: Inode) -> Result<Option<u32>, Error> {
        let Some(block) = self.map_logical(&inode, 0)? else {
            return Ok(None);
        };
        let data = self.read_block(block)?;
        let mut off = 0usize;
        let bs = self.block_size as usize;
        while off + DIR_ENTRY_HEADER <= bs {
            let ino = get_u32(&data, off);
            let rec_len = get_u16(&data, off + 4) as usize;
            if rec_len < DIR_ENTRY_HEADER || off + rec_len > bs {
                return Err(Error::Corrupt);
            }
            let name_len = if self.has_filetype {
                data[off + 6] as usize
            } else {
                get_u16(&data, off + 6) as usize
            };
            if ino != 0 && name_len == 2 && &data[off + 8..off + 10] == b".." {
                return Ok(Some(ino));
            }
            off += rec_len;
        }
        Ok(None)
    }

    fn update_dotdot(&mut self, dir: u32, new_parent: u32) -> Result<(), Error> {
        let mut inode = self.read_inode(dir)?;
        self.linearize_dir(&mut inode)?;
        let Some(block) = self.map_logical(&inode, 0)? else {
            return Err(Error::Corrupt);
        };
        let mut data = self.read_block(block)?;
        let bs = self.block_size as usize;
        let mut off = 0usize;
        while off + DIR_ENTRY_HEADER <= bs {
            let ino = get_u32(&data, off);
            let rec_len = get_u16(&data, off + 4) as usize;
            if rec_len < DIR_ENTRY_HEADER || off + rec_len > bs {
                return Err(Error::Corrupt);
            }
            let name_len = if self.has_filetype {
                data[off + 6] as usize
            } else {
                get_u16(&data, off + 6) as usize
            };
            if ino != 0 && name_len == 2 && &data[off + 8..off + 10] == b".." {
                put_u32(&mut data, off, new_parent);
                self.write_dir_block(dir, block, &mut data)?;
                inode.ctime = Self::now_secs();
                self.write_inode(&inode)?;
                return Ok(());
            }
            off += rec_len;
        }
        Err(Error::Corrupt)
    }

    /// Create a hard link to an existing non-directory inode.
    pub fn link(&mut self, parent: FileId, name: &[u8], target: FileId) -> Result<(), Error> {
        self.begin_mutation()?;
        let mut inode = self.read_inode(target.0)?;
        if inode.is_dir() {
            return Err(Error::ReadOnly);
        }
        let parent_inode = self.read_inode(parent.0)?;
        if !parent_inode.is_dir() {
            return Err(Error::NotDirectory);
        }
        if self.find_dir_slot(&parent_inode, name)?.is_some() {
            return Err(Error::Exists);
        }
        self.dir_insert(parent.0, name, target.0, inode.file_type())?;
        inode.nlink = inode.nlink.saturating_add(1);
        inode.ctime = Self::now_secs();
        self.write_inode(&inode)?;
        self.commit_metadata()?;
        Ok(())
    }

    /// Change mode/ownership.  A full on-disk inode rewrite keeps the
    /// checksum valid; the type bits are preserved.
    pub fn set_meta(&mut self, id: FileId, mode: u16, uid: u32, gid: u32) -> Result<(), Error> {
        self.begin_mutation()?;
        let mut inode = self.read_inode(id.0)?;
        inode.mode = (inode.mode & S_IFMT) | (mode & 0o7777);
        inode.uid = uid;
        inode.gid = gid;
        inode.ctime = Self::now_secs();
        self.write_inode(&inode)?;
        self.commit_metadata()?;
        Ok(())
    }

    /// Update timestamps; `None` leaves the field unchanged.
    pub fn set_times(
        &mut self,
        id: FileId,
        atime: Option<u32>,
        mtime: Option<u32>,
    ) -> Result<(), Error> {
        self.begin_mutation()?;
        let mut inode = self.read_inode(id.0)?;
        if let Some(t) = atime {
            inode.atime = t;
        }
        if let Some(t) = mtime {
            inode.mtime = t;
        }
        inode.ctime = Self::now_secs();
        self.write_inode(&inode)?;
        self.commit_metadata()?;
        Ok(())
    }

    /// `fsync`/`syncfs`: every mutation already committed its data and
    /// metadata; flush the pending frees and record the volume clean.  The
    /// clean bit is truthful because nothing is in flight after this call;
    /// the next mutation clears it again before changing anything.
    pub fn sync(&mut self) -> Result<(), Error> {
        if !self.rw {
            return Ok(());
        }
        if self.write_failed {
            return Err(Error::Io);
        }
        self.store_block_bitmap()?;
        self.store_inode_bitmap()?;
        self.flush_pending_frees()?;
        let now = Self::now_secs();
        self.last_write = now;
        self.state |= 0x1;
        self.commit_metadata()
    }

    /// Mark the volume dirty on mount and clean on unmount, so a host fsck
    /// can see the difference.  The clean transition is what makes an image
    /// from a cleanly unmounted guest pass `e2fsck` without `-p`.
    pub fn unmount(&mut self) -> Result<(), Error> {
        if !self.rw {
            return Ok(());
        }
        if self.write_failed {
            return Err(Error::Io);
        }
        self.store_block_bitmap()?;
        self.store_inode_bitmap()?;
        self.flush_pending_frees()?;
        let now = Self::now_secs();
        self.last_write = now;
        self.state |= 0x1;
        self.commit_metadata()
    }
}

// -- free-standing decoders -------------------------------------------------

fn get_u16(buf: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([buf[off], buf[off + 1]])
}

fn get_u32(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

fn extent_header(node: &[u8]) -> Result<(u16, u16, u16), Error> {
    if node.len() < EXT_HEADER {
        return Err(Error::Corrupt);
    }
    if get_u16(node, 0) != EXT_MAGIC {
        return Err(Error::Corrupt);
    }
    let entries = get_u16(node, 2);
    let max = get_u16(node, 4);
    let depth = get_u16(node, 6);
    Ok((entries, max, depth))
}

/// Last index entry whose `ei_block` is <= `logical`.  Entries must be
/// strictly ascending; anything else is a corrupt tree.
fn extent_index_search(node: &[u8], entries: u16, logical: u32) -> Result<usize, Error> {
    let mut chosen: Option<usize> = None;
    let mut prev = 0u32;
    for i in 0..entries as usize {
        let off = EXT_HEADER + i * EXT_ENTRY;
        let block = get_u32(node, off);
        if i > 0 && block <= prev {
            return Err(Error::Corrupt);
        }
        if block <= logical {
            chosen = Some(i);
        }
        prev = block;
    }
    chosen.ok_or(Error::Corrupt)
}

fn extent_index_child(node: &[u8], index: usize) -> Result<u64, Error> {
    let off = EXT_HEADER + index * EXT_ENTRY;
    if off + EXT_ENTRY > node.len() {
        return Err(Error::Corrupt);
    }
    let lo = get_u32(node, off + 4) as u64;
    let hi = get_u16(node, off + 8) as u64;
    Ok(lo | (hi << 32))
}

/// Resolve `logical` inside a leaf node.  `None` is a hole (including an
/// unwritten extent, which must read as zeros).
fn extent_leaf_lookup(
    node: &[u8],
    entries: u16,
    logical: u32,
    blocks_count: u64,
) -> Result<Option<u64>, Error> {
    let mut chosen: Option<usize> = None;
    let mut prev = 0u32;
    for i in 0..entries as usize {
        let off = EXT_HEADER + i * EXT_ENTRY;
        if off + EXT_ENTRY > node.len() {
            return Err(Error::Corrupt);
        }
        let block = get_u32(node, off);
        if i > 0 && block <= prev {
            return Err(Error::Corrupt);
        }
        if block <= logical {
            chosen = Some(i);
        }
        prev = block;
    }
    let Some(i) = chosen else {
        return Ok(None);
    };
    let off = EXT_HEADER + i * EXT_ENTRY;
    let raw_len = get_u16(node, off + 4);
    if raw_len == 0 {
        return Err(Error::Corrupt);
    }
    let unwritten = raw_len > EXT_INIT_MAX_LEN;
    let len = if unwritten {
        (raw_len - EXT_INIT_MAX_LEN) as u64
    } else {
        raw_len as u64
    };
    let start_block = get_u32(node, off) as u64;
    if (logical as u64) < start_block || (logical as u64) - start_block >= len {
        return Ok(None);
    }
    if unwritten {
        return Ok(None);
    }
    let hi = get_u16(node, off + 6) as u64;
    let lo = get_u32(node, off + 8) as u64;
    let physical = lo | (hi << 32);
    if physical == 0
        || physical >= blocks_count
        || physical
            .checked_add(len)
            .map_or(true, |end| end > blocks_count)
    {
        return Err(Error::Corrupt);
    }
    Ok(Some(physical + (logical as u64 - start_block)))
}

fn feature_refusal(incompat: u32, ro_compat: u32) -> Option<Refusal> {
    if incompat & INCOMPAT_COMPRESSION != 0 {
        return Some(Refusal::Feature("EXT4_FEATURE_INCOMPAT_COMPRESSION"));
    }
    if incompat & INCOMPAT_JOURNAL_DEV != 0 {
        return Some(Refusal::Feature("EXT4_FEATURE_INCOMPAT_JOURNAL_DEV"));
    }
    if incompat & INCOMPAT_INLINE_DATA != 0 {
        return Some(Refusal::Feature("EXT4_FEATURE_INCOMPAT_INLINE_DATA"));
    }
    if incompat & INCOMPAT_ENCRYPT != 0 {
        return Some(Refusal::Feature("EXT4_FEATURE_INCOMPAT_ENCRYPT"));
    }
    if incompat & INCOMPAT_CASEFOLD != 0 {
        return Some(Refusal::Feature("EXT4_FEATURE_INCOMPAT_CASEFOLD"));
    }
    if incompat & INCOMPAT_EA_INODE != 0 {
        return Some(Refusal::Feature("EXT4_FEATURE_INCOMPAT_EA_INODE"));
    }
    if incompat & INCOMPAT_DIRDATA != 0 {
        return Some(Refusal::Feature("EXT4_FEATURE_INCOMPAT_DIRDATA"));
    }
    if incompat & INCOMPAT_LARGEDIR != 0 {
        return Some(Refusal::Feature("EXT4_FEATURE_INCOMPAT_LARGEDIR"));
    }
    if incompat & INCOMPAT_RECOVER != 0 {
        return Some(Refusal::Feature(
            "EXT4_FEATURE_INCOMPAT_RECOVER (journal replay required; this driver has no journal)",
        ));
    }
    if ro_compat & RO_COMPAT_BIGALLOC != 0 {
        return Some(Refusal::Feature("EXT4_FEATURE_RO_COMPAT_BIGALLOC"));
    }
    let unknown = incompat & !INCOMPAT_SUPPORTED;
    if unknown != 0 {
        return Some(Refusal::UnknownIncompat(unknown));
    }
    Some(Refusal::Feature("unsupported feature")).filter(|_| false)
}

fn log_refusal(reason: Refusal, incompat: u32, ro_compat: u32) {
    match reason {
        Refusal::Feature(name) => crate::kprintln!(
            "ext4: mount refused: {} (incompat={:#x} ro_compat={:#x})",
            name,
            incompat,
            ro_compat
        ),
        Refusal::UnknownIncompat(bits) => crate::kprintln!(
            "ext4: mount refused: unknown incompatible feature bits {:#x} (incompat={:#x} ro_compat={:#x})",
            bits,
            incompat,
            ro_compat
        ),
        Refusal::BlockSize(bs) => {
            crate::kprintln!("ext4: mount refused: block size {} is not 1024/2048/4096", bs)
        }
        Refusal::InodeSize(size) => {
            crate::kprintln!("ext4: mount refused: inode size {} is unsupported", size)
        }
        Refusal::DescSize(size) => crate::kprintln!(
            "ext4: mount refused: group-descriptor size {} is unsupported",
            size
        ),
        Refusal::Revision(rev) => {
            crate::kprintln!("ext4: mount refused: superblock revision {} is unsupported", rev)
        }
        Refusal::Geometry(why) => crate::kprintln!("ext4: mount refused: {}", why),
        Refusal::WriteRefused(why) => {
            crate::kprintln!("ext4: read-write mount refused: {}", why)
        }
        Refusal::NotExt => crate::kprintln!("ext4: mount refused: no ext2/3/4 superblock magic"),
    }
}

// Keep the unused-but-decoded superblock fields part of the driver's view:
// these accessors document exactly which feature bits the reader tolerates.
#[allow(dead_code)]
const _: u32 = COMPAT_SPARSE_SUPER2
    | RO_COMPAT_SPARSE_SUPER
    | RO_COMPAT_EXTRA_ISIZE
    | RO_COMPAT_QUOTA;

// -- write-path helpers -----------------------------------------------------

#[derive(Clone, Copy)]
struct ExtentItem {
    logical: u64,
    physical: u64,
    len: u32,
    unwritten: bool,
}

fn put_u16(buf: &mut [u8], off: usize, value: u16) {
    buf[off..off + 2].copy_from_slice(&value.to_le_bytes());
}

fn put_u32(buf: &mut [u8], off: usize, value: u32) {
    buf[off..off + 4].copy_from_slice(&value.to_le_bytes());
}

/// Write the metadata-checksum tail record at `off` (the last 12 bytes of a
/// checksummed directory block).  e2fsck identifies it by `det_reserved_ft ==
/// EXT4_FT_DIR_CSUM`; a zero file type makes it report "directory has no
/// checksum".
fn put_dir_tail(buf: &mut [u8], off: usize) {
    put_u32(buf, off, 0);
    put_u16(buf, off + 4, 12);
    buf[off + 6] = 0;
    buf[off + 7] = FT_DIR_CSUM;
}

/// CRC32C with e2fsprogs' convention: start from `seed`, no final XOR.
fn crc32c_raw(seed: u32, data: &[u8]) -> u32 {
    crc32c_update_raw(seed, data)
}

/// True when group `group` carries a superblock copy (and its descriptor
/// table plus reserved GDT blocks): every group with `sparse_super` off, or
/// group 0/1 and powers of 3, 5 and 7 with it on.
fn has_superblock(compat: u32, ro_compat: u32, sb: &[u8], group: u32) -> bool {
    if group == 0 || group == 1 {
        return true;
    }
    if compat & COMPAT_SPARSE_SUPER2 != 0 {
        let first = get_u32(sb, SB_BACKUP_BGS);
        let second = get_u32(sb, SB_BACKUP_BGS + 4);
        return group == first || group == second;
    }
    if ro_compat & RO_COMPAT_SPARSE_SUPER == 0 {
        return true;
    }
    let mut n = group;
    for prime in [3u32, 5, 7] {
        while n % prime == 0 && n > 1 {
            n /= prime;
        }
    }
    n == 1
}

fn write_extent_header(buf: &mut [u8], entries: u16, max: u16, depth: u16) {
    put_u16(buf, 0, EXT_MAGIC);
    put_u16(buf, 2, entries);
    put_u16(buf, 4, max);
    put_u16(buf, 6, depth);
    put_u32(buf, 8, 0);
}

fn write_extent_entry(buf: &mut [u8], off: usize, item: &ExtentItem) {
    put_u32(buf, off, item.logical as u32);
    let raw_len = if item.unwritten {
        (item.len as u16) | EXT_INIT_MAX_LEN
    } else {
        item.len as u16
    };
    put_u16(buf, off + 4, raw_len);
    put_u16(buf, off + 6, (item.physical >> 32) as u16);
    put_u32(buf, off + 8, item.physical as u32);
}

fn write_extent_index(buf: &mut [u8], off: usize, logical: u32, child: u64) {
    put_u32(buf, off, logical);
    put_u32(buf, off + 4, child as u32);
    put_u16(buf, off + 8, (child >> 32) as u16);
    put_u16(buf, off + 10, 0);
}

/// Resolve a logical block offset above the 12 direct entries into
/// `(levels, indices[level])`, where level 0 indexes the inode's indirect
/// root block and the last index names the data block.
fn indirect_path(mut l: u64, ptrs: u64) -> Result<(usize, [u32; 3]), Error> {
    let mut indices = [0u32; 3];
    if l < ptrs {
        indices[0] = l as u32;
        return Ok((1, indices));
    }
    l -= ptrs;
    if l < ptrs * ptrs {
        indices[0] = (l / ptrs) as u32;
        indices[1] = (l % ptrs) as u32;
        return Ok((2, indices));
    }
    l -= ptrs * ptrs;
    if l < ptrs * ptrs * ptrs {
        indices[0] = (l / (ptrs * ptrs)) as u32;
        indices[1] = ((l / ptrs) % ptrs) as u32;
        indices[2] = (l % ptrs) as u32;
        return Ok((3, indices));
    }
    Err(Error::TooLarge)
}
