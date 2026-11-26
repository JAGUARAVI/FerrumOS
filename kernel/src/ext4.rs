//! ext2/ext3/ext4: read-only driver mounted through the VFS.
//!
//! Supported format pieces (all read, never guessed):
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
//!   walked linearly, metadata checksums are not verified, `BIGALLOC` is
//!   refused because its cluster bitmaps change the block accounting).
//! * Extent trees (`EXTENT_MAGIC 0xF30A`) at depth 0..=5 with both written
//!   and unwritten (`ee_len > 0x8000`) extents, plus the classic indirect map
//!   (12 direct pointers, single, double and triple indirect blocks) for
//!   ext2 inodes.
//! * `ext4_dir_entry_2` records (`name_len`/`file_type` with `FILETYPE`, the
//!   old 16-bit `name_len` layout without it), 4-byte record alignment,
//!   `inode == 0` deletion markers and the metadata-checksum directory tail.
//!   `rec_len` is validated on every record: a corrupt directory is an error,
//!   never a loop.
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
//! * Block sizes above 4096 bytes (the block layer's scratch sector is 4 KiB;
//!   1/2/4 KiB are the tested sizes).
//!
//! Limits: group count <= 65536, directory <= 256 MiB, file size <= 2^60,
//! extent depth <= 5, at most 255-byte names, no xattrs/ACLs, no htree index
//! use (the first directory block's `dx_root` information lives in the record
//! padding and is skipped by the normal record walk), no journal replay, no
//! write path at all.  Every on-disk length, index, block number and record is
//! bounded against the superblock, so a malformed image returns an error and
//! never panics, loops or addresses outside the volume.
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

pub const SUPER_MAGIC: u16 = 0xEF53;
pub const ROOT_INO: u32 = 2;

const SB_OFFSET: u64 = 1024;
const SB_BUF: usize = 1024;

// Superblock field offsets (ext2/3/4 share the first 264 bytes).
const SB_INODES_COUNT: usize = 0x00;
const SB_BLOCKS_LO: usize = 0x04;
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
const SB_INODE_SIZE: usize = 0x58;
const SB_FEATURE_COMPAT: usize = 0x5C;
const SB_FEATURE_INCOMPAT: usize = 0x60;
const SB_FEATURE_RO_COMPAT: usize = 0x64;
const SB_UUID: usize = 0x68;
const SB_VOLUME_NAME: usize = 0x78;
const SB_DESC_SIZE: usize = 0xFE;
const SB_FIRST_META_BG: usize = 0x104;
const SB_BLOCKS_HI: usize = 0x150;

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

// Group descriptor fields; the high words are present in a 64-byte descriptor
// when 64BIT is set.
const GD_BLOCK_BITMAP: usize = 0x00;
const GD_INODE_BITMAP: usize = 0x04;
const GD_INODE_TABLE: usize = 0x08;
const GD_FREE_BLOCKS: usize = 0x0C;
const GD_FREE_INODES: usize = 0x0E;
const GD_FLAGS: usize = 0x12;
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
}

impl Ext4 {
    /// Probe and mount a volume read-only.  The caller is expected to have
    /// created the `VolumeDevice` with its read-only flag set; this driver has
    /// no write path at all.
    pub fn mount(dev: VolumeDevice) -> Result<Self, MountError> {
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
        fs.log_mounted();
        Ok(fs)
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

    fn desc_inode_table(&self, gd: &[u8; 64]) -> u64 {
        let lo = get_u32(gd, GD_INODE_TABLE) as u64;
        if self.has_64bit && self.desc_size as usize >= GD_INODE_TABLE_HI + 4 {
            lo | ((get_u32(gd, GD_INODE_TABLE_HI) as u64) << 32)
        } else {
            lo
        }
    }

    fn desc_inode_bitmap(&self, gd: &[u8; 64]) -> u64 {
        let lo = get_u32(gd, GD_INODE_BITMAP) as u64;
        if self.has_64bit && self.desc_size as usize >= GD_INODE_BITMAP_HI + 4 {
            lo | ((get_u32(gd, GD_INODE_BITMAP_HI) as u64) << 32)
        } else {
            lo
        }
    }

    fn desc_block_bitmap(&self, gd: &[u8; 64]) -> u64 {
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
        if self.rev_level >= 1 && size >= INODE_GID_HI + 2 {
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
        if size >= INODE_FILE_ACL_HI + 2 {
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
