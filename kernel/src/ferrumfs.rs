// FerrumFS: a small persistent filesystem for FerrumOS.
//
// This module is deliberately self-contained: it uses only `core`, takes no
// allocator, and talks to storage through the [`BlockDevice`] trait.  That
// lets the kernel compile it into a `no_std` binary and lets the host test
// crate include the very same source with `include!`.
//
// # On-disk layout (version 1, little-endian)
//
// The device is divided into 4096-byte blocks.
//
// ```text
// block 0                 superblock (512-byte ATA sector friendly)
// block 1 ..              block bitmap   (1 bit per block, LSB first)
// ...                     inode bitmap   (1 bit per inode, LSB first)
// ...                     inode table    (32 inodes of 128 bytes per block)
// data_start ..           data blocks (files and directory contents)
// ```
//
// The exact block numbers are recorded in the superblock, so the layout is
// not hard-coded here; [`format`] derives a deterministic one from the device
// size and `tools/mkfs.py` derives the same layout independently.
//
// ## Superblock (block 0)
//
// ```text
// off  size  field
// 0x00    8  magic = "FERRFS01"
// 0x08    4  version = 1
// 0x0c    4  block_size = 4096
// 0x10    4  total_blocks
// 0x14    4  inode_count
// 0x18    4  block_bitmap          (first bitmap block)
// 0x1c    4  block_bitmap_blocks
// 0x20    4  inode_bitmap
// 0x24    4  inode_bitmap_blocks
// 0x28    4  inode_table
// 0x2c    4  inode_table_blocks
// 0x30    4  data_start
// 0x34    4  root_inode = 1
// 0x38    4  free_blocks          (informational; recomputed at mount)
// 0x3c    4  free_inodes          (informational; recomputed at mount)
// 0x40    4  checksum (FNV-1a over bytes 0x00..0x40)
// 0x44    8  created_mtime (unix seconds, 0 in mkfs output)
// ```
//
// ## Inode (128 bytes, 32 per block)
//
// ```text
// off  size  field
// 0x00    2  mode      (S_IFDIR/S_IFREG plus permission bits)
// 0x02    2  links
// 0x04    4  size in bytes (files and directories; max 256 MiB)
// 0x08   48  direct[12] block numbers
// 0x38    4  indirect  block number (1024 further block numbers)
// 0x3c    8  mtime (unix seconds)
// 0x44    4  flags (0)
// 0x48    4  double_indirect block number (1024 second-level blocks of
//            1024 block numbers each).  This word used to be reserved and is
//            zero in every pre-double-indirect image, so such images mount
//            with no double-indirect tree and their files stay readable.
// 0x4c    4  uid (0 in old images, i.e. root)
// 0x50    4  gid (0 in old images, i.e. root)
// 0x54   44  reserved, zero
// ```
//
// Block map (logical block numbers, 0-based):
//
// ```text
//   0 ..= 11                     direct[logical]
//   12 ..= 1035                  indirect[logical - 12]
//   1036 ..= 1049611             double_indirect[(logical - 1036) / 1024]
//                                     [(logical - 1036) % 1024]
// ```
//
// `MAX_FILE_SIZE` caps the addressable range at 256 MiB, well below the
// 4 GiB single-level limit of the 32-bit `size` field.  Older images (or any
// file that fits in direct + indirect) leave `double_indirect` at zero.
//
// ## Directory entries
//
// Directory data is a sequence of variable-length records inside each block:
//
// ```text
// off  size  field
// 0x00    4  inode (0 = deleted/free record)
// 0x04    2  rec_len (multiple of 4, includes this header and padding)
// 0x06    1  name_len (1..=255)
// 0x07    1  type (1 = regular, 2 = directory)
// 0x08    n  name, NUL padded to a 4-byte boundary
// ```
//
// Root inode is 1 and contains "." and "..", both pointing at inode 1.
// Subdirectories get "." (self) and ".." (parent).
//
// # Failure behaviour
//
// Every on-disk offset and length is bounds-checked before use.  Corruption
// yields [`FsError::Corrupt`] rather than a panic, and allocation failures
// yield [`FsError::NoSpace`].  `write_file` builds a fresh block map before
// committing it, so a full disk leaves the previous file contents intact.
// There is no journal: a power loss between metadata writes can leak blocks
// or lose the in-progress operation, but should not cause out-of-bounds
// access on the next mount.

use core::cmp;

pub const BLOCK_SIZE: usize = 4096;
pub const INODE_SIZE: usize = 128;
pub const INODES_PER_BLOCK: usize = BLOCK_SIZE / INODE_SIZE;
pub const DIRECT_BLOCKS: usize = 12;
pub const INDIRECT_ENTRIES: usize = BLOCK_SIZE / 4;
/// Block pointers reachable through one double-indirect block.
pub const DOUBLE_INDIRECT_ENTRIES: usize = INDIRECT_ENTRIES * INDIRECT_ENTRIES;
/// First logical block covered by the double-indirect tree.
const DOUBLE_INDIRECT_START: usize = DIRECT_BLOCKS + INDIRECT_ENTRIES;
/// Hard cap for one file.  256 MiB fits in a `u32` size field and leaves the
/// kernel's 32-bit block numbers far away from overflow.
pub const MAX_FILE_SIZE: u32 = 256 * 1024 * 1024;
pub const MAX_FILE_BLOCKS: usize = MAX_FILE_SIZE as usize / BLOCK_SIZE;
pub const NAME_MAX: usize = 255;
pub const ROOT_INO: u32 = 1;
pub const MAX_INODES: u32 = 4096;
pub const MAX_PATH_DEPTH: usize = 64;

pub const MAGIC: [u8; 8] = *b"FERRFS01";
pub const VERSION: u32 = 1;
const SUPERBLOCK_COMPLEMENT: usize = 64; // checksummed prefix length

pub const S_IFMT: u16 = 0xF000;
pub const S_IFDIR: u16 = 0x4000;
pub const S_IFREG: u16 = 0x8000;
pub const S_IFLNK: u16 = 0xA000;
pub const MODE_DIR: u16 = 0x41ED; // 040755
pub const MODE_FILE: u16 = 0x81A4; // 0100644
pub const MODE_SYMLINK: u16 = 0xA1FF; // 0120777

pub const FT_REG: u8 = 1;
pub const FT_DIR: u8 = 2;
pub const FT_SYMLINK: u8 = 3;
/// Symlink targets are bounded by the kernel VFS PATH_MAX (512 bytes).
pub const SYMLINK_TARGET_MAX: usize = 512;

const SB_MAGIC: usize = 0x00;
const SB_VERSION: usize = 0x08;
const SB_BLOCK_SIZE: usize = 0x0c;
const SB_TOTAL_BLOCKS: usize = 0x10;
const SB_INODE_COUNT: usize = 0x14;
const SB_BLOCK_BITMAP: usize = 0x18;
const SB_BLOCK_BITMAP_BLOCKS: usize = 0x1c;
const SB_INODE_BITMAP: usize = 0x20;
const SB_INODE_BITMAP_BLOCKS: usize = 0x24;
const SB_INODE_TABLE: usize = 0x28;
const SB_INODE_TABLE_BLOCKS: usize = 0x2c;
const SB_DATA_START: usize = 0x30;
const SB_ROOT_INODE: usize = 0x34;
const SB_FREE_BLOCKS: usize = 0x38;
const SB_FREE_INODES: usize = 0x3c;
const SB_CHECKSUM: usize = 0x40;
const SB_CREATED_MTIME: usize = 0x44;

const INO_MODE: usize = 0x00;
const INO_LINKS: usize = 0x02;
const INO_SIZE: usize = 0x04;
const INO_DIRECT: usize = 0x08;
const INO_INDIRECT: usize = 0x38;
const INO_MTIME: usize = 0x3c;
const INO_FLAGS: usize = 0x44;
const INO_DOUBLE_INDIRECT: usize = 0x48;
/// Owner uid/gid live in the previously reserved tail of the 128-byte inode.
/// Pre-M1 images have zero there, which is exactly "owned by root"; old
/// kernels ignore the fields, so no format version bump is required.
const INO_UID: usize = 0x4c;
const INO_GID: usize = 0x50;

const DE_INODE: usize = 0x00;
const DE_REC_LEN: usize = 0x04;
const DE_NAME_LEN: usize = 0x06;
const DE_TYPE: usize = 0x07;
const DE_NAME: usize = 0x08;
const DE_HEADER: usize = 8;

// ---------------------------------------------------------------------------
// Public types
// ---------------------------------------------------------------------------

/// Storage errors reported by a [`BlockDevice`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockError {
    /// The device reported an I/O failure.
    Io,
    /// The requested block is outside the device.
    OutOfRange,
}

/// A random-access, 4096-byte-block device.
///
/// Implementations live in the kernel and in the host test crate; FerrumFS
/// itself never allocates.  `block_count` is called only at mount/format time.
pub trait BlockDevice {
    /// Number of 4096-byte blocks available.
    fn block_count(&mut self) -> u64;
    /// Read exactly one block into `buf`.
    fn read_block(&mut self, lba: u64, buf: &mut [u8; BLOCK_SIZE]) -> Result<(), BlockError>;
    /// Write exactly one block from `buf`.
    fn write_block(&mut self, lba: u64, buf: &[u8; BLOCK_SIZE]) -> Result<(), BlockError>;
    /// Flush device-level caches.  The default is a no-op.
    fn flush(&mut self) -> Result<(), BlockError> {
        Ok(())
    }
}

/// Filesystem errors.  All parser failures collapse to `Corrupt`; there are
/// deliberately no panics on malformed input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FsError {
    Io,
    BadMagic,
    UnsupportedVersion,
    InvalidSuperblock,
    Corrupt,
    NotFound,
    NotDirectory,
    IsDirectory,
    Exists,
    NoSpace,
    NameTooLong,
    InvalidName,
    DirectoryNotEmpty,
    TooLarge,
    TooDeep,
    ReadOnly,
}

impl From<BlockError> for FsError {
    fn from(_: BlockError) -> Self {
        FsError::Io
    }
}

/// Parsed superblock.  Fields mirror the on-disk record; `free_*` are kept
/// live in memory and rewritten by [`Fs::sync`].
#[derive(Clone, Copy, Debug)]
pub struct Superblock {
    pub version: u32,
    pub block_size: u32,
    pub total_blocks: u32,
    pub inode_count: u32,
    pub block_bitmap: u32,
    pub block_bitmap_blocks: u32,
    pub inode_bitmap: u32,
    pub inode_bitmap_blocks: u32,
    pub inode_table: u32,
    pub inode_table_blocks: u32,
    pub data_start: u32,
    pub root_inode: u32,
    pub free_blocks: u32,
    pub free_inodes: u32,
    pub created_mtime: u64,
}

/// In-memory inode (the serialized form is exactly 128 bytes).
#[derive(Clone, Copy, Debug)]
pub struct Inode {
    pub mode: u16,
    /// Owning user and group.  Zero is root; this is the value used by the
    /// VFS permission checks and by `stat`.
    pub uid: u32,
    pub gid: u32,
    pub links: u16,
    pub size: u32,
    pub direct: [u32; DIRECT_BLOCKS],
    pub indirect: u32,
    pub mtime: u64,
    /// Second-level indirect block (0 when the file never grew past the
    /// single-indirect limit).  Zero in images created before this field
    /// existed, which is exactly the "no double-indirect tree" value.
    pub double_indirect: u32,
}

impl Inode {
    pub const fn empty() -> Self {
        Inode {
            mode: 0,
            uid: 0,
            gid: 0,
            links: 0,
            size: 0,
            direct: [0; DIRECT_BLOCKS],
            indirect: 0,
            mtime: 0,
            double_indirect: 0,
        }
    }

    #[inline]
    pub fn is_dir(&self) -> bool {
        self.mode & S_IFMT == S_IFDIR
    }

    #[inline]
    pub fn is_file(&self) -> bool {
        self.mode & S_IFMT == S_IFREG
    }

    #[inline]
    pub fn is_symlink(&self) -> bool {
        self.mode & S_IFMT == S_IFLNK
    }
}

/// Result of [`Fs::stat`].
#[derive(Clone, Copy, Debug)]
pub struct Stat {
    pub ino: u32,
    pub mode: u16,
    pub uid: u32,
    pub gid: u32,
    pub links: u16,
    pub size: u32,
    pub mtime: u64,
    /// Allocated data blocks, excluding indirect/double-indirect metadata.
    pub blocks: u32,
}

/// One directory entry presented to [`Fs::list`] callbacks.
#[derive(Clone, Copy, Debug)]
pub struct DirEntry<'a> {
    pub ino: u32,
    pub name: &'a [u8],
    pub file_type: u8,
}

impl DirEntry<'_> {
    #[inline]
    pub fn is_dir(&self) -> bool {
        self.file_type == FT_DIR
    }
}

/// Deterministic layout derived from the number of blocks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Layout {
    pub total_blocks: u32,
    pub inode_count: u32,
    pub block_bitmap: u32,
    pub block_bitmap_blocks: u32,
    pub inode_bitmap: u32,
    pub inode_bitmap_blocks: u32,
    pub inode_table: u32,
    pub inode_table_blocks: u32,
    pub data_start: u32,
}

// ---------------------------------------------------------------------------
// Byte helpers
// ---------------------------------------------------------------------------

#[inline]
fn get_u16(buf: &[u8], off: usize) -> u16 {
    (buf[off] as u16) | ((buf[off + 1] as u16) << 8)
}

#[inline]
fn get_u32(buf: &[u8], off: usize) -> u32 {
    (buf[off] as u32)
        | ((buf[off + 1] as u32) << 8)
        | ((buf[off + 2] as u32) << 16)
        | ((buf[off + 3] as u32) << 24)
}

#[inline]
fn get_u64(buf: &[u8], off: usize) -> u64 {
    (get_u32(buf, off) as u64) | ((get_u32(buf, off + 4) as u64) << 32)
}

#[inline]
fn put_u16(buf: &mut [u8], off: usize, val: u16) {
    buf[off] = val as u8;
    buf[off + 1] = (val >> 8) as u8;
}

#[inline]
fn put_u32(buf: &mut [u8], off: usize, val: u32) {
    buf[off] = val as u8;
    buf[off + 1] = (val >> 8) as u8;
    buf[off + 2] = (val >> 16) as u8;
    buf[off + 3] = (val >> 24) as u8;
}

#[inline]
fn put_u64(buf: &mut [u8], off: usize, val: u64) {
    put_u32(buf, off, val as u32);
    put_u32(buf, off + 4, (val >> 32) as u32);
}

fn zero(buf: &mut [u8]) {
    for b in buf.iter_mut() {
        *b = 0;
    }
}

/// FNV-1a 32-bit.  Used only to detect accidental superblock corruption.
pub fn checksum(buf: &[u8]) -> u32 {
    let mut h: u32 = 0x811C_9DC5;
    for &b in buf {
        h ^= b as u32;
        h = h.wrapping_mul(0x0100_0193);
    }
    h
}

#[inline]
fn align4(n: usize) -> usize {
    (n + 3) & !3
}

#[inline]
fn dirent_len(name_len: usize) -> usize {
    align4(DE_HEADER + name_len)
}

// ---------------------------------------------------------------------------
// Superblock / inode / dirent encoding
// ---------------------------------------------------------------------------

fn encode_superblock(sb: &Superblock, buf: &mut [u8; BLOCK_SIZE]) {
    zero(buf);
    buf[SB_MAGIC..SB_MAGIC + 8].copy_from_slice(&MAGIC);
    put_u32(buf, SB_VERSION, sb.version);
    put_u32(buf, SB_BLOCK_SIZE, sb.block_size);
    put_u32(buf, SB_TOTAL_BLOCKS, sb.total_blocks);
    put_u32(buf, SB_INODE_COUNT, sb.inode_count);
    put_u32(buf, SB_BLOCK_BITMAP, sb.block_bitmap);
    put_u32(buf, SB_BLOCK_BITMAP_BLOCKS, sb.block_bitmap_blocks);
    put_u32(buf, SB_INODE_BITMAP, sb.inode_bitmap);
    put_u32(buf, SB_INODE_BITMAP_BLOCKS, sb.inode_bitmap_blocks);
    put_u32(buf, SB_INODE_TABLE, sb.inode_table);
    put_u32(buf, SB_INODE_TABLE_BLOCKS, sb.inode_table_blocks);
    put_u32(buf, SB_DATA_START, sb.data_start);
    put_u32(buf, SB_ROOT_INODE, sb.root_inode);
    put_u32(buf, SB_FREE_BLOCKS, sb.free_blocks);
    put_u32(buf, SB_FREE_INODES, sb.free_inodes);
    put_u64(buf, SB_CREATED_MTIME, sb.created_mtime);
    let c = checksum(&buf[..SUPERBLOCK_COMPLEMENT]);
    put_u32(buf, SB_CHECKSUM, c);
}

fn decode_superblock(buf: &[u8; BLOCK_SIZE]) -> Result<Superblock, FsError> {
    if buf[SB_MAGIC..SB_MAGIC + 8] != MAGIC {
        return Err(FsError::BadMagic);
    }
    let version = get_u32(buf, SB_VERSION);
    if version != VERSION {
        return Err(FsError::UnsupportedVersion);
    }
    if get_u32(buf, SB_CHECKSUM) != checksum(&buf[..SUPERBLOCK_COMPLEMENT]) {
        return Err(FsError::InvalidSuperblock);
    }
    let sb = Superblock {
        version,
        block_size: get_u32(buf, SB_BLOCK_SIZE),
        total_blocks: get_u32(buf, SB_TOTAL_BLOCKS),
        inode_count: get_u32(buf, SB_INODE_COUNT),
        block_bitmap: get_u32(buf, SB_BLOCK_BITMAP),
        block_bitmap_blocks: get_u32(buf, SB_BLOCK_BITMAP_BLOCKS),
        inode_bitmap: get_u32(buf, SB_INODE_BITMAP),
        inode_bitmap_blocks: get_u32(buf, SB_INODE_BITMAP_BLOCKS),
        inode_table: get_u32(buf, SB_INODE_TABLE),
        inode_table_blocks: get_u32(buf, SB_INODE_TABLE_BLOCKS),
        data_start: get_u32(buf, SB_DATA_START),
        root_inode: get_u32(buf, SB_ROOT_INODE),
        free_blocks: get_u32(buf, SB_FREE_BLOCKS),
        free_inodes: get_u32(buf, SB_FREE_INODES),
        created_mtime: get_u64(buf, SB_CREATED_MTIME),
    };
    validate_superblock(&sb)?;
    Ok(sb)
}

fn div_ceil_u64(n: u64, d: u64) -> u64 {
    n / d + if n % d != 0 { 1 } else { 0 }
}

fn validate_superblock(sb: &Superblock) -> Result<(), FsError> {
    if sb.block_size != BLOCK_SIZE as u32 || sb.total_blocks < 8 || sb.root_inode != ROOT_INO {
        return Err(FsError::InvalidSuperblock);
    }
    if sb.inode_count == 0 || sb.inode_count > MAX_INODES {
        return Err(FsError::InvalidSuperblock);
    }
    let total = sb.total_blocks as u64;
    let want_bm = div_ceil_u64(total, (BLOCK_SIZE * 8) as u64) as u32;
    let want_ibm = div_ceil_u64(sb.inode_count as u64, (BLOCK_SIZE * 8) as u64) as u32;
    let want_it = div_ceil_u64(
        sb.inode_count as u64 * INODE_SIZE as u64,
        BLOCK_SIZE as u64,
    ) as u32;
    if sb.block_bitmap_blocks != want_bm
        || sb.inode_bitmap_blocks != want_ibm
        || sb.inode_table_blocks != want_it
    {
        return Err(FsError::InvalidSuperblock);
    }
    if sb.block_bitmap < 1 || sb.inode_bitmap < 1 || sb.inode_table < 1 {
        return Err(FsError::InvalidSuperblock);
    }
    let bm_end = sb.block_bitmap as u64 + sb.block_bitmap_blocks as u64;
    let ibm_end = sb.inode_bitmap as u64 + sb.inode_bitmap_blocks as u64;
    let it_end = sb.inode_table as u64 + sb.inode_table_blocks as u64;
    if (sb.inode_bitmap as u64) < bm_end || (sb.inode_table as u64) < ibm_end {
        return Err(FsError::InvalidSuperblock);
    }
    if (sb.data_start as u64) < it_end || sb.data_start as u64 + 1 > total {
        return Err(FsError::InvalidSuperblock);
    }
    Ok(())
}

fn encode_inode(ino: &Inode, buf: &mut [u8]) {
    zero(buf);
    put_u16(buf, INO_MODE, ino.mode);
    put_u16(buf, INO_LINKS, ino.links);
    put_u32(buf, INO_SIZE, ino.size);
    for i in 0..DIRECT_BLOCKS {
        put_u32(buf, INO_DIRECT + i * 4, ino.direct[i]);
    }
    put_u32(buf, INO_INDIRECT, ino.indirect);
    put_u64(buf, INO_MTIME, ino.mtime);
    put_u32(buf, INO_FLAGS, 0);
    put_u32(buf, INO_DOUBLE_INDIRECT, ino.double_indirect);
    put_u32(buf, INO_UID, ino.uid);
    put_u32(buf, INO_GID, ino.gid);
}

fn decode_inode(buf: &[u8]) -> Inode {
    let mut direct = [0u32; DIRECT_BLOCKS];
    for i in 0..DIRECT_BLOCKS {
        direct[i] = get_u32(buf, INO_DIRECT + i * 4);
    }
    Inode {
        mode: get_u16(buf, INO_MODE),
        uid: get_u32(buf, INO_UID),
        gid: get_u32(buf, INO_GID),
        links: get_u16(buf, INO_LINKS),
        size: get_u32(buf, INO_SIZE),
        direct,
        indirect: get_u32(buf, INO_INDIRECT),
        mtime: get_u64(buf, INO_MTIME),
        double_indirect: get_u32(buf, INO_DOUBLE_INDIRECT),
    }
}

fn put_dirent(buf: &mut [u8], off: usize, ino: u32, rec_len: u16, name: &[u8], ty: u8) {
    put_u32(buf, off + DE_INODE, ino);
    put_u16(buf, off + DE_REC_LEN, rec_len);
    buf[off + DE_NAME_LEN] = name.len() as u8;
    buf[off + DE_TYPE] = ty;
    let end = off + DE_HEADER + name.len();
    buf[off + DE_HEADER..end].copy_from_slice(name);
    // Padding is left as-is for an insertion into an existing gap, but a fresh
    // record's bytes are normally already zero from the enclosing buffer.
}

/// Validate one directory record located at `off`.
fn dir_record(buf: &[u8; BLOCK_SIZE], off: usize) -> Result<(u32, u16, u8, u8), FsError> {
    if off + DE_HEADER > BLOCK_SIZE {
        return Err(FsError::Corrupt);
    }
    let rec = get_u16(buf, off + DE_REC_LEN);
    let name_len = buf[off + DE_NAME_LEN] as usize;
    let ty = buf[off + DE_TYPE];
    if rec < DE_HEADER as u16
        || rec as usize % 4 != 0
        || off + rec as usize > BLOCK_SIZE
        || name_len > rec as usize - DE_HEADER
        || name_len > NAME_MAX
    {
        return Err(FsError::Corrupt);
    }
    Ok((get_u32(buf, off + DE_INODE), rec, name_len as u8, ty))
}

// ---------------------------------------------------------------------------
// Layout / format
// ---------------------------------------------------------------------------

/// Derive the canonical layout for a device of `total_blocks` blocks.
///
/// Inode count is `clamp(total/8, 64, 4096)` rounded up to a multiple of 32
/// (32 inodes per table block), which keeps `tools/mkfs.py` byte-identical.
pub fn layout(total_blocks: u32) -> Result<Layout, FsError> {
    if total_blocks < 8 {
        return Err(FsError::NoSpace);
    }
    let raw = (total_blocks as u64 / 8).clamp(64, MAX_INODES as u64);
    let inode_count = ((raw + 31) / 32 * 32) as u32;
    let bm_blocks = div_ceil_u64(total_blocks as u64, (BLOCK_SIZE * 8) as u64) as u32;
    let ibm_blocks = div_ceil_u64(inode_count as u64, (BLOCK_SIZE * 8) as u64) as u32;
    let it_blocks = div_ceil_u64(
        inode_count as u64 * INODE_SIZE as u64,
        BLOCK_SIZE as u64,
    ) as u32;
    let block_bitmap = 1u32;
    let inode_bitmap = block_bitmap
        .checked_add(bm_blocks)
        .ok_or(FsError::NoSpace)?;
    let inode_table = inode_bitmap
        .checked_add(ibm_blocks)
        .ok_or(FsError::NoSpace)?;
    let data_start = inode_table
        .checked_add(it_blocks)
        .ok_or(FsError::NoSpace)?;
    if data_start as u64 + 1 > total_blocks as u64 {
        return Err(FsError::NoSpace);
    }
    Ok(Layout {
        total_blocks,
        inode_count,
        block_bitmap,
        block_bitmap_blocks: bm_blocks,
        inode_bitmap,
        inode_bitmap_blocks: ibm_blocks,
        inode_table,
        inode_table_blocks: it_blocks,
        data_start,
    })
}

/// Format `dev` as an empty FerrumFS volume (mtime 0).
pub fn format<D: BlockDevice>(dev: &mut D) -> Result<(), FsError> {
    format_at(dev, 0)
}

/// Format `dev` as an empty FerrumFS volume, recording `now` as the creation
/// time.  All metadata blocks are written; data blocks are left untouched.
pub fn format_at<D: BlockDevice>(dev: &mut D, now: u64) -> Result<(), FsError> {
    let total64 = dev.block_count();
    if total64 > u32::MAX as u64 {
        return Err(FsError::TooLarge);
    }
    let total = total64 as u32;
    let lay = layout(total)?;
    let mut buf = [0u8; BLOCK_SIZE];

    // Block bitmap: everything from block 0 through the root data block is in
    // use; everything after it is free.
    for bmi in 0..lay.block_bitmap_blocks {
        zero(&mut buf);
        let base = bmi as u64 * (BLOCK_SIZE as u64 * 8);
        let mut bit = 0usize;
        while bit < BLOCK_SIZE * 8 {
            let block = base + bit as u64;
            if block >= total as u64 {
                break;
            }
            if block <= lay.data_start as u64 {
                buf[bit / 8] |= 1 << (bit % 8);
            }
            bit += 1;
        }
        dev.write_block((lay.block_bitmap + bmi) as u64, &buf)?;
    }

    // Inode bitmap: inode 0 is never used, inode 1 is the root.
    for i in 0..lay.inode_bitmap_blocks {
        zero(&mut buf);
        if i == 0 && lay.inode_count > 1 {
            buf[1 / 8] |= 1 << (1 % 8);
        }
        dev.write_block((lay.inode_bitmap + i) as u64, &buf)?;
    }

    // Zero the inode table, then place the root inode in the first table block.
    zero(&mut buf);
    for i in 0..lay.inode_table_blocks {
        dev.write_block((lay.inode_table + i) as u64, &buf)?;
    }
    let root = Inode {
        mode: MODE_DIR,
        uid: 0,
        gid: 0,
        links: 2,
        size: BLOCK_SIZE as u32,
        direct: {
            let mut d = [0u32; DIRECT_BLOCKS];
            d[0] = lay.data_start;
            d
        },
        indirect: 0,
        mtime: now,
        double_indirect: 0,
    };
    // Inode numbering is one-based: inode 1 occupies slot 0 of the table.
    let root_off = (ROOT_INO as usize - 1) % INODES_PER_BLOCK * INODE_SIZE;
    encode_inode(&root, &mut buf[root_off..root_off + INODE_SIZE]);
    dev.write_block(lay.inode_table as u64, &buf)?;

    // Root directory data: "." and "..", both inode 1.
    zero(&mut buf);
    put_dirent(&mut buf, 0, ROOT_INO, 12, b".", FT_DIR);
    put_dirent(
        &mut buf,
        12,
        ROOT_INO,
        (BLOCK_SIZE - 12) as u16,
        b"..",
        FT_DIR,
    );
    dev.write_block(lay.data_start as u64, &buf)?;

    // Superblock last, so a partially created volume is never mistaken for a
    // valid one.
    let sb = Superblock {
        version: VERSION,
        block_size: BLOCK_SIZE as u32,
        total_blocks: total,
        inode_count: lay.inode_count,
        block_bitmap: lay.block_bitmap,
        block_bitmap_blocks: lay.block_bitmap_blocks,
        inode_bitmap: lay.inode_bitmap,
        inode_bitmap_blocks: lay.inode_bitmap_blocks,
        inode_table: lay.inode_table,
        inode_table_blocks: lay.inode_table_blocks,
        data_start: lay.data_start,
        root_inode: ROOT_INO,
        free_blocks: total - lay.data_start - 1,
        free_inodes: lay.inode_count - 1,
        created_mtime: now,
    };
    encode_superblock(&sb, &mut buf);
    dev.write_block(0, &buf)?;
    dev.flush()?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Mounted filesystem
// ---------------------------------------------------------------------------

/// A mounted FerrumFS volume.  `D` owns the block device; [`Fs::into_inner`]
/// gives it back (useful for remount tests and for handing the device to a
/// kernel-wide lock).
pub struct Fs<D: BlockDevice> {
    dev: D,
    sb: Superblock,
    dev_blocks: u64,
    block_hint: u32,
    inode_hint: u32,
    now: u64,
}

impl<D: BlockDevice> Fs<D> {
    /// Mount an existing volume.  The superblock and root directory are
    /// validated; free counts are recomputed from the bitmaps so a stale
    /// superblock count cannot break allocation.
    pub fn mount(mut dev: D) -> Result<Self, FsError> {
        let dev_blocks = dev.block_count();
        let mut buf = [0u8; BLOCK_SIZE];
        dev.read_block(0, &mut buf)?;
        let sb = decode_superblock(&buf)?;
        if dev_blocks < sb.total_blocks as u64 {
            return Err(FsError::InvalidSuperblock);
        }
        let mut fs = Fs {
            dev,
            sb,
            dev_blocks,
            block_hint: sb.data_start,
            inode_hint: 2,
            now: 0,
        };
        fs.sb.free_blocks = fs.count_free_blocks()?;
        fs.sb.free_inodes = fs.count_free_inodes()?;
        // Metadata must be marked used in the block bitmap; otherwise a later
        // allocation could hand out the superblock or inode table.
        for b in 0..sb.data_start {
            if !fs.block_bit_used(b)? {
                return Err(FsError::Corrupt);
            }
        }
        if !fs.inode_bit_used(ROOT_INO)? {
            return Err(FsError::Corrupt);
        }
        let root = fs.read_inode(ROOT_INO)?;
        if !root.is_dir() || root.size == 0 || root.size as usize % BLOCK_SIZE != 0 {
            return Err(FsError::Corrupt);
        }
        if root.direct[0] == 0 || !fs.block_bit_used(root.direct[0])? {
            return Err(FsError::Corrupt);
        }
        if fs.dir_find(ROOT_INO, b".")? != Some(ROOT_INO)
            || fs.dir_find(ROOT_INO, b"..")? != Some(ROOT_INO)
        {
            return Err(FsError::Corrupt);
        }
        Ok(fs)
    }

    /// Current superblock view (free counts are live).
    pub fn superblock(&self) -> &Superblock {
        &self.sb
    }

    pub fn root_ino(&self) -> u32 {
        ROOT_INO
    }

    /// Timestamp stamped on creates/writes.  The kernel sets this from the RTC;
    /// it defaults to 0 so the host tests and mkfs output are deterministic.
    pub fn set_time(&mut self, now: u64) {
        self.now = now;
    }

    pub fn now(&self) -> u64 {
        self.now
    }

    pub fn total_blocks(&self) -> u32 {
        self.sb.total_blocks
    }

    pub fn inode_count(&self) -> u32 {
        self.sb.inode_count
    }

    pub fn free_blocks(&self) -> u32 {
        self.sb.free_blocks
    }

    pub fn free_inodes(&self) -> u32 {
        self.sb.free_inodes
    }

    pub fn device(&self) -> &D {
        &self.dev
    }

    pub fn device_mut(&mut self) -> &mut D {
        &mut self.dev
    }

    pub fn into_inner(self) -> D {
        self.dev
    }

    /// Flush the superblock's free counts and the device cache.
    pub fn sync(&mut self) -> Result<(), FsError> {
        self.write_superblock()?;
        self.dev.flush()?;
        Ok(())
    }

    /// Sync then return the device.
    pub fn unmount(mut self) -> Result<D, FsError> {
        self.sync()?;
        Ok(self.dev)
    }

    // -- raw block access ---------------------------------------------------

    #[inline]
    fn valid_block(&self, b: u32) -> bool {
        b < self.sb.total_blocks && (b as u64) < self.dev_blocks
    }

    fn read_block(&mut self, lba: u32, buf: &mut [u8; BLOCK_SIZE]) -> Result<(), FsError> {
        if !self.valid_block(lba) {
            return Err(FsError::Corrupt);
        }
        self.dev.read_block(lba as u64, buf)?;
        Ok(())
    }

    fn write_block(&mut self, lba: u32, buf: &[u8; BLOCK_SIZE]) -> Result<(), FsError> {
        if !self.valid_block(lba) {
            return Err(FsError::Corrupt);
        }
        self.dev.write_block(lba as u64, buf)?;
        Ok(())
    }

    fn write_superblock(&mut self) -> Result<(), FsError> {
        let mut buf = [0u8; BLOCK_SIZE];
        encode_superblock(&self.sb, &mut buf);
        if (0u64) >= self.dev_blocks {
            return Err(FsError::Corrupt);
        }
        self.dev.write_block(0, &buf)?;
        Ok(())
    }

    // -- bitmaps ------------------------------------------------------------

    fn count_free_blocks(&mut self) -> Result<u32, FsError> {
        let mut buf = [0u8; BLOCK_SIZE];
        let mut free = 0u32;
        for i in 0..self.sb.block_bitmap_blocks {
            self.read_block(self.sb.block_bitmap + i, &mut buf)?;
            let base = i as u64 * (BLOCK_SIZE as u64 * 8);
            for bit in 0..BLOCK_SIZE * 8 {
                let block = base + bit as u64;
                if block >= self.sb.total_blocks as u64 {
                    break;
                }
                if buf[bit / 8] & (1 << (bit % 8)) == 0 {
                    free += 1;
                }
            }
        }
        Ok(free)
    }

    fn count_free_inodes(&mut self) -> Result<u32, FsError> {
        let mut buf = [0u8; BLOCK_SIZE];
        let mut free = 0u32;
        for i in 0..self.sb.inode_bitmap_blocks {
            self.read_block(self.sb.inode_bitmap + i, &mut buf)?;
            let base = i as u64 * (BLOCK_SIZE as u64 * 8);
            // Inode 0 is reserved and not counted.
            for bit in 0..BLOCK_SIZE * 8 {
                let ino = base + bit as u64;
                if ino == 0 || ino > self.sb.inode_count as u64 {
                    continue;
                }
                if buf[bit / 8] & (1 << (bit % 8)) == 0 {
                    free += 1;
                }
            }
        }
        Ok(free)
    }

    fn block_bit_used(&mut self, b: u32) -> Result<bool, FsError> {
        if b >= self.sb.total_blocks {
            return Err(FsError::Corrupt);
        }
        let idx = b / (BLOCK_SIZE as u32 * 8);
        let bit = b as usize % (BLOCK_SIZE * 8);
        let mut buf = [0u8; BLOCK_SIZE];
        self.read_block(self.sb.block_bitmap + idx, &mut buf)?;
        Ok(buf[bit / 8] & (1 << (bit % 8)) != 0)
    }

    /// Allocate one data block, or `None` when the disk is full.
    fn alloc_block(&mut self) -> Result<Option<u32>, FsError> {
        let total = self.sb.total_blocks;
        let start = self.sb.data_start;
        if start >= total {
            return Ok(None);
        }
        let mut hint = self.block_hint;
        if hint < start || hint >= total {
            hint = start;
        }
        let mut buf = [0u8; BLOCK_SIZE];
        let mut cached: u32 = u32::MAX;
        for pass in 0..2 {
            let (lo, hi) = if pass == 0 {
                (hint, total)
            } else {
                (start, hint)
            };
            for cand in lo..hi {
                let idx = cand / (BLOCK_SIZE as u32 * 8);
                if idx != cached {
                    self.read_block(self.sb.block_bitmap + idx, &mut buf)?;
                    cached = idx;
                }
                let bit = cand as usize % (BLOCK_SIZE * 8);
                let mask = 1u8 << (bit % 8);
                if buf[bit / 8] & mask == 0 {
                    buf[bit / 8] |= mask;
                    self.write_block(self.sb.block_bitmap + idx, &buf)?;
                    self.sb.free_blocks = self.sb.free_blocks.saturating_sub(1);
                    self.block_hint = if cand + 1 < total { cand + 1 } else { start };
                    return Ok(Some(cand));
                }
            }
        }
        Ok(None)
    }

    fn free_block(&mut self, b: u32) -> Result<(), FsError> {
        if b < self.sb.data_start || b >= self.sb.total_blocks {
            return Err(FsError::Corrupt);
        }
        let idx = b / (BLOCK_SIZE as u32 * 8);
        let bit = b as usize % (BLOCK_SIZE * 8);
        let mask = 1u8 << (bit % 8);
        let mut buf = [0u8; BLOCK_SIZE];
        self.read_block(self.sb.block_bitmap + idx, &mut buf)?;
        if buf[bit / 8] & mask == 0 {
            // Double free / stale pointer: refuse rather than corrupt further.
            return Err(FsError::Corrupt);
        }
        buf[bit / 8] &= !mask;
        self.write_block(self.sb.block_bitmap + idx, &buf)?;
        self.sb.free_blocks = self.sb.free_blocks.saturating_add(1);
        if b < self.block_hint {
            self.block_hint = b;
        }
        Ok(())
    }

    fn inode_bit_used(&mut self, ino: u32) -> Result<bool, FsError> {
        if ino == 0 || ino > self.sb.inode_count {
            return Err(FsError::Corrupt);
        }
        let idx = ino / (BLOCK_SIZE as u32 * 8);
        let bit = ino as usize % (BLOCK_SIZE * 8);
        let mut buf = [0u8; BLOCK_SIZE];
        self.read_block(self.sb.inode_bitmap + idx, &mut buf)?;
        Ok(buf[bit / 8] & (1 << (bit % 8)) != 0)
    }

    fn alloc_inode(&mut self) -> Result<Option<u32>, FsError> {
        let count = self.sb.inode_count;
        let mut hint = self.inode_hint;
        if hint < 2 || hint > count {
            hint = 2;
        }
        let mut buf = [0u8; BLOCK_SIZE];
        let mut cached: u32 = u32::MAX;
        for pass in 0..2 {
            let (lo, hi) = if pass == 0 {
                (hint, count + 1)
            } else {
                (2, hint)
            };
            for ino in lo..hi {
                if ino == ROOT_INO {
                    continue;
                }
                let idx = ino / (BLOCK_SIZE as u32 * 8);
                if idx != cached {
                    self.read_block(self.sb.inode_bitmap + idx, &mut buf)?;
                    cached = idx;
                }
                let bit = ino as usize % (BLOCK_SIZE * 8);
                let mask = 1u8 << (bit % 8);
                if buf[bit / 8] & mask == 0 {
                    buf[bit / 8] |= mask;
                    self.write_block(self.sb.inode_bitmap + idx, &buf)?;
                    self.sb.free_inodes = self.sb.free_inodes.saturating_sub(1);
                    self.inode_hint = if ino < count { ino + 1 } else { 2 };
                    return Ok(Some(ino));
                }
            }
        }
        Ok(None)
    }

    fn free_inode_bit(&mut self, ino: u32) -> Result<(), FsError> {
        if ino <= ROOT_INO || ino > self.sb.inode_count {
            return Err(FsError::Corrupt);
        }
        let idx = ino / (BLOCK_SIZE as u32 * 8);
        let bit = ino as usize % (BLOCK_SIZE * 8);
        let mask = 1u8 << (bit % 8);
        let mut buf = [0u8; BLOCK_SIZE];
        self.read_block(self.sb.inode_bitmap + idx, &mut buf)?;
        if buf[bit / 8] & mask == 0 {
            return Err(FsError::Corrupt);
        }
        buf[bit / 8] &= !mask;
        self.write_block(self.sb.inode_bitmap + idx, &buf)?;
        self.sb.free_inodes = self.sb.free_inodes.saturating_add(1);
        if ino < self.inode_hint {
            self.inode_hint = ino;
        }
        Ok(())
    }

    // -- inodes -------------------------------------------------------------

    pub fn read_inode(&mut self, ino: u32) -> Result<Inode, FsError> {
        if ino == 0 || ino > self.sb.inode_count {
            return Err(FsError::NotFound);
        }
        let slot = ino - 1;
        let block = self.sb.inode_table + slot / INODES_PER_BLOCK as u32;
        let off = (slot as usize % INODES_PER_BLOCK) * INODE_SIZE;
        let mut buf = [0u8; BLOCK_SIZE];
        self.read_block(block, &mut buf)?;
        let inode = decode_inode(&buf[off..off + INODE_SIZE]);
        if inode.mode == 0 {
            return Err(FsError::NotFound);
        }
        if !inode.is_dir() && !inode.is_file() && !inode.is_symlink() {
            return Err(FsError::Corrupt);
        }
        Ok(inode)
    }

    pub fn write_inode(&mut self, ino: u32, inode: &Inode) -> Result<(), FsError> {
        if ino == 0 || ino > self.sb.inode_count {
            return Err(FsError::NotFound);
        }
        let slot = ino - 1;
        let block = self.sb.inode_table + slot / INODES_PER_BLOCK as u32;
        let off = (slot as usize % INODES_PER_BLOCK) * INODE_SIZE;
        let mut buf = [0u8; BLOCK_SIZE];
        self.read_block(block, &mut buf)?;
        encode_inode(inode, &mut buf[off..off + INODE_SIZE]);
        self.write_block(block, &buf)?;
        Ok(())
    }

    fn clear_inode(&mut self, ino: u32) -> Result<(), FsError> {
        if ino <= ROOT_INO || ino > self.sb.inode_count {
            return Err(FsError::Corrupt);
        }
        let slot = ino - 1;
        let block = self.sb.inode_table + slot / INODES_PER_BLOCK as u32;
        let off = (slot as usize % INODES_PER_BLOCK) * INODE_SIZE;
        let mut buf = [0u8; BLOCK_SIZE];
        self.read_block(block, &mut buf)?;
        zero(&mut buf[off..off + INODE_SIZE]);
        self.write_block(block, &buf)?;
        self.free_inode_bit(ino)?;
        Ok(())
    }

    // -- block mapping ------------------------------------------------------

    /// Physical block for a logical file block (0-based), or `None` for a hole.
    fn get_block(&mut self, inode: &Inode, logical: u32) -> Result<Option<u32>, FsError> {
        if logical < DIRECT_BLOCKS as u32 {
            let b = inode.direct[logical as usize];
            if b == 0 {
                return Ok(None);
            }
            if !self.valid_block(b) || b < self.sb.data_start {
                return Err(FsError::Corrupt);
            }
            return Ok(Some(b));
        }
        let idx = logical as usize - DIRECT_BLOCKS;
        if idx < INDIRECT_ENTRIES {
            if inode.indirect == 0 {
                return Ok(None);
            }
            if !self.valid_block(inode.indirect) {
                return Err(FsError::Corrupt);
            }
            let mut buf = [0u8; BLOCK_SIZE];
            self.read_block(inode.indirect, &mut buf)?;
            let b = get_u32(&buf, idx * 4);
            if b == 0 {
                return Ok(None);
            }
            if !self.valid_block(b) || b < self.sb.data_start {
                return Err(FsError::Corrupt);
            }
            return Ok(Some(b));
        }
        let didx = idx - INDIRECT_ENTRIES;
        if didx >= DOUBLE_INDIRECT_ENTRIES || inode.double_indirect == 0 {
            return Ok(None);
        }
        if !self.valid_block(inode.double_indirect) {
            return Err(FsError::Corrupt);
        }
        let mut buf = [0u8; BLOCK_SIZE];
        self.read_block(inode.double_indirect, &mut buf)?;
        let level2 = get_u32(&buf, (didx / INDIRECT_ENTRIES) * 4);
        if level2 == 0 {
            return Ok(None);
        }
        if !self.valid_block(level2) || level2 < self.sb.data_start {
            return Err(FsError::Corrupt);
        }
        self.read_block(level2, &mut buf)?;
        let b = get_u32(&buf, (didx % INDIRECT_ENTRIES) * 4);
        if b == 0 {
            return Ok(None);
        }
        if !self.valid_block(b) || b < self.sb.data_start {
            return Err(FsError::Corrupt);
        }
        Ok(Some(b))
    }

    /// Point a logical block at `phys`, allocating indirect metadata lazily.
    ///
    /// Direct and single-indirect mappings must always succeed.  The
    /// double-indirect path may allocate up to two metadata blocks; if a later
    /// step fails, anything it allocated is returned to the bitmap so the
    /// caller only has to release the data block it passed in.
    fn set_block(&mut self, inode: &mut Inode, logical: u32, phys: u32) -> Result<(), FsError> {
        if logical < DIRECT_BLOCKS as u32 {
            inode.direct[logical as usize] = phys;
            return Ok(());
        }
        let idx = logical as usize - DIRECT_BLOCKS;
        if idx < INDIRECT_ENTRIES {
            let mut buf = [0u8; BLOCK_SIZE];
            if inode.indirect == 0 {
                let Some(ib) = self.alloc_block()? else {
                    return Err(FsError::NoSpace);
                };
                // The block is zeroed so unused entries are holes, not stale data.
                zero(&mut buf);
                self.write_block(ib, &buf)?;
                inode.indirect = ib;
            } else {
                if !self.valid_block(inode.indirect) {
                    return Err(FsError::Corrupt);
                }
                self.read_block(inode.indirect, &mut buf)?;
            }
            put_u32(&mut buf, idx * 4, phys);
            self.write_block(inode.indirect, &buf)?;
            return Ok(());
        }

        let didx = idx - INDIRECT_ENTRIES;
        if didx >= DOUBLE_INDIRECT_ENTRIES {
            return Err(FsError::TooLarge);
        }
        let dslot = didx / INDIRECT_ENTRIES;
        let lslot = didx % INDIRECT_ENTRIES;

        // Load (or create) the top-level double-indirect block.  A freshly
        // allocated block is only linked into the inode after the second-level
        // write succeeds, so a failure leaks nothing.
        let mut dind_buf = [0u8; BLOCK_SIZE];
        let dind_fresh = inode.double_indirect == 0;
        if dind_fresh {
            zero(&mut dind_buf);
        } else {
            if !self.valid_block(inode.double_indirect) {
                return Err(FsError::Corrupt);
            }
            self.read_block(inode.double_indirect, &mut dind_buf)?;
        }

        let mut level2 = get_u32(&dind_buf, dslot * 4);
        let level2_fresh = level2 == 0;
        if !level2_fresh && (!self.valid_block(level2) || level2 < self.sb.data_start) {
            return Err(FsError::Corrupt);
        }

        let dind_block = if dind_fresh {
            let Some(b) = self.alloc_block()? else {
                return Err(FsError::NoSpace);
            };
            b
        } else {
            inode.double_indirect
        };

        if level2_fresh {
            let Some(b) = self.alloc_block()? else {
                if dind_fresh {
                    let _ = self.free_block(dind_block);
                }
                return Err(FsError::NoSpace);
            };
            level2 = b;
            put_u32(&mut dind_buf, dslot * 4, level2);
        }

        // Write the leaf pointer first: if this fails, an existing dind block
        // still points at the old (or a zeroed) second-level block only when
        // that block was already part of the tree.
        let mut leaf_buf = [0u8; BLOCK_SIZE];
        if level2_fresh {
            zero(&mut leaf_buf);
        } else {
            self.read_block(level2, &mut leaf_buf)?;
        }
        put_u32(&mut leaf_buf, lslot * 4, phys);
        if let Err(e) = self.write_block(level2, &leaf_buf) {
            if level2_fresh {
                let _ = self.free_block(level2);
                if dind_fresh {
                    let _ = self.free_block(dind_block);
                }
            }
            return Err(e);
        }

        if dind_fresh || level2_fresh {
            if let Err(e) = self.write_block(dind_block, &dind_buf) {
                if level2_fresh {
                    let _ = self.free_block(level2);
                }
                if dind_fresh {
                    let _ = self.free_block(dind_block);
                }
                return Err(e);
            }
        }
        if dind_fresh {
            inode.double_indirect = dind_block;
        }
        Ok(())
    }

    /// Free every data block referenced by `inode` (not the inode itself).
    fn free_inode_data(&mut self, inode: &Inode) -> Result<(), FsError> {
        for i in 0..DIRECT_BLOCKS {
            let b = inode.direct[i];
            if b != 0 {
                self.free_block(b)?;
            }
        }
        if inode.indirect != 0 {
            if !self.valid_block(inode.indirect) {
                return Err(FsError::Corrupt);
            }
            let mut buf = [0u8; BLOCK_SIZE];
            self.read_block(inode.indirect, &mut buf)?;
            for i in 0..INDIRECT_ENTRIES {
                let b = get_u32(&buf, i * 4);
                if b != 0 {
                    self.free_block(b)?;
                }
            }
            self.free_block(inode.indirect)?;
        }
        if inode.double_indirect != 0 {
            if !self.valid_block(inode.double_indirect) {
                return Err(FsError::Corrupt);
            }
            let mut dind_buf = [0u8; BLOCK_SIZE];
            self.read_block(inode.double_indirect, &mut dind_buf)?;
            let mut leaf_buf = [0u8; BLOCK_SIZE];
            for i in 0..INDIRECT_ENTRIES {
                let level2 = get_u32(&dind_buf, i * 4);
                if level2 == 0 {
                    continue;
                }
                if !self.valid_block(level2) || level2 < self.sb.data_start {
                    return Err(FsError::Corrupt);
                }
                self.read_block(level2, &mut leaf_buf)?;
                for j in 0..INDIRECT_ENTRIES {
                    let b = get_u32(&leaf_buf, j * 4);
                    if b != 0 {
                        self.free_block(b)?;
                    }
                }
                self.free_block(level2)?;
            }
            self.free_block(inode.double_indirect)?;
        }
        Ok(())
    }

    /// Metadata blocks a write to `[first, last]` would need beyond data
    /// blocks: the single-indirect block and any missing second-level blocks
    /// (plus the top-level block itself) on the double-indirect path.
    fn missing_metadata(
        &mut self,
        inode: &Inode,
        first: usize,
        last: usize,
    ) -> Result<u64, FsError> {
        let mut extra = 0u64;
        if last >= DIRECT_BLOCKS && first < DOUBLE_INDIRECT_START && inode.indirect == 0 {
            extra += 1;
        }
        if last < DOUBLE_INDIRECT_START {
            return Ok(extra);
        }
        let start = cmp::max(first, DOUBLE_INDIRECT_START);
        let first_slot = (start - DOUBLE_INDIRECT_START) / INDIRECT_ENTRIES;
        let last_slot = (last - DOUBLE_INDIRECT_START) / INDIRECT_ENTRIES;
        if inode.double_indirect == 0 {
            // One top-level block plus one second-level block per slot range.
            return Ok(extra + 1 + (last_slot - first_slot + 1) as u64);
        }
        if !self.valid_block(inode.double_indirect) {
            return Err(FsError::Corrupt);
        }
        let mut buf = [0u8; BLOCK_SIZE];
        self.read_block(inode.double_indirect, &mut buf)?;
        for slot in first_slot..=last_slot {
            if get_u32(&buf, slot * 4) == 0 {
                extra += 1;
            }
        }
        Ok(extra)
    }

    // -- directories --------------------------------------------------------

    fn dir_find(&mut self, dir: u32, name: &[u8]) -> Result<Option<u32>, FsError> {
        if name.is_empty() || name.len() > NAME_MAX {
            return Err(FsError::InvalidName);
        }
        let inode = self.read_inode(dir)?;
        if !inode.is_dir() {
            return Err(FsError::NotDirectory);
        }
        if inode.size as usize % BLOCK_SIZE != 0 {
            return Err(FsError::Corrupt);
        }
        let blocks = inode.size / BLOCK_SIZE as u32;
        let mut buf = [0u8; BLOCK_SIZE];
        for lb in 0..blocks {
            let Some(phys) = self.get_block(&inode, lb)? else {
                continue;
            };
            self.read_block(phys, &mut buf)?;
            let mut off = 0usize;
            while off < BLOCK_SIZE {
                let (ino, rec, nlen, _ty) = dir_record(&buf, off)?;
                if ino != 0 {
                    let n = nlen as usize;
                    if &buf[off + DE_HEADER..off + DE_HEADER + n] == name {
                        return Ok(Some(ino));
                    }
                }
                off += rec as usize;
            }
        }
        Ok(None)
    }

    /// Append/insert a directory record.  Reuses the slack at the end of an
    /// existing record whenever possible, otherwise appends a new data block.
    fn dir_add(
        &mut self,
        parent: u32,
        name: &[u8],
        child: u32,
        ty: u8,
    ) -> Result<(), FsError> {
        let mut inode = self.read_inode(parent)?;
        if !inode.is_dir() {
            return Err(FsError::NotDirectory);
        }
        if inode.size as usize % BLOCK_SIZE != 0 {
            return Err(FsError::Corrupt);
        }
        let need = dirent_len(name.len());
        if need > BLOCK_SIZE {
            return Err(FsError::NameTooLong);
        }
        let mut buf = [0u8; BLOCK_SIZE];
        let blocks = inode.size / BLOCK_SIZE as u32;
        for lb in 0..blocks {
            let Some(phys) = self.get_block(&inode, lb)? else {
                continue;
            };
            self.read_block(phys, &mut buf)?;
            let mut off = 0usize;
            while off < BLOCK_SIZE {
                let (_ino, rec, nlen, _ty) = dir_record(&buf, off)?;
                let used = dirent_len(nlen as usize);
                if rec as usize >= used + need {
                    let new_rec = rec as usize - used;
                    put_u16(&mut buf, off + DE_REC_LEN, used as u16);
                    put_dirent(
                        &mut buf,
                        off + used,
                        child,
                        new_rec as u16,
                        name,
                        ty,
                    );
                    self.write_block(phys, &buf)?;
                    inode.mtime = self.now;
                    self.write_inode(parent, &inode)?;
                    return Ok(());
                }
                off += rec as usize;
            }
        }

        // No directory block has room: grow the directory by one block.
        let Some(new_block) = self.alloc_block()? else {
            return Err(FsError::NoSpace);
        };
        zero(&mut buf);
        put_dirent(&mut buf, 0, child, BLOCK_SIZE as u16, name, ty);
        if let Err(e) = self.write_block(new_block, &buf) {
            let _ = self.free_block(new_block);
            return Err(e);
        }
        let new_size = inode
            .size
            .checked_add(BLOCK_SIZE as u32)
            .ok_or(FsError::TooLarge)?;
        if let Err(e) = self.set_block(&mut inode, blocks, new_block) {
            let _ = self.free_block(new_block);
            return Err(e);
        }
        inode.size = new_size;
        inode.mtime = self.now;
        self.write_inode(parent, &inode)?;
        Ok(())
    }

    /// Remove a directory record, merging its space into the preceding record
    /// (or leaving an inode-0 hole when it is the first in its block).
    fn dir_remove(&mut self, parent: u32, name: &[u8]) -> Result<u32, FsError> {
        let inode = self.read_inode(parent)?;
        if !inode.is_dir() {
            return Err(FsError::NotDirectory);
        }
        if inode.size as usize % BLOCK_SIZE != 0 {
            return Err(FsError::Corrupt);
        }
        let blocks = inode.size / BLOCK_SIZE as u32;
        let mut buf = [0u8; BLOCK_SIZE];
        for lb in 0..blocks {
            let Some(phys) = self.get_block(&inode, lb)? else {
                continue;
            };
            self.read_block(phys, &mut buf)?;
            let mut off = 0usize;
            let mut prev: Option<usize> = None;
            while off < BLOCK_SIZE {
                let (ino, rec, nlen, _ty) = dir_record(&buf, off)?;
                let n = nlen as usize;
                if ino != 0 && &buf[off + DE_HEADER..off + DE_HEADER + n] == name {
                    match prev {
                        Some(poff) => {
                            let prev_rec = get_u16(&buf, poff + DE_REC_LEN);
                            let merged = prev_rec as usize + rec as usize;
                            if merged > BLOCK_SIZE {
                                return Err(FsError::Corrupt);
                            }
                            put_u16(&mut buf, poff + DE_REC_LEN, merged as u16);
                        }
                        None => {
                            put_u32(&mut buf, off + DE_INODE, 0);
                        }
                    }
                    self.write_block(phys, &buf)?;
                    return Ok(ino);
                }
                prev = Some(off);
                off += rec as usize;
            }
        }
        Err(FsError::NotFound)
    }

    fn dir_is_empty(&mut self, dir: u32) -> Result<bool, FsError> {
        let inode = self.read_inode(dir)?;
        if !inode.is_dir() {
            return Err(FsError::NotDirectory);
        }
        if inode.size as usize % BLOCK_SIZE != 0 {
            return Err(FsError::Corrupt);
        }
        let blocks = inode.size / BLOCK_SIZE as u32;
        let mut buf = [0u8; BLOCK_SIZE];
        for lb in 0..blocks {
            let Some(phys) = self.get_block(&inode, lb)? else {
                continue;
            };
            self.read_block(phys, &mut buf)?;
            let mut off = 0usize;
            while off < BLOCK_SIZE {
                let (ino, rec, nlen, _ty) = dir_record(&buf, off)?;
                if ino != 0 {
                    let n = nlen as usize;
                    let name = &buf[off + DE_HEADER..off + DE_HEADER + n];
                    if name != b"." && name != b".." {
                        return Ok(false);
                    }
                }
                off += rec as usize;
            }
        }
        Ok(true)
    }

    fn dir_set_dotdot(&mut self, dir: u32, new_parent: u32) -> Result<(), FsError> {
        let inode = self.read_inode(dir)?;
        if !inode.is_dir() || inode.size < BLOCK_SIZE as u32 {
            return Err(FsError::Corrupt);
        }
        let Some(phys) = self.get_block(&inode, 0)? else {
            return Err(FsError::Corrupt);
        };
        let mut buf = [0u8; BLOCK_SIZE];
        self.read_block(phys, &mut buf)?;
        let mut off = 0usize;
        while off < BLOCK_SIZE {
            let (ino, rec, nlen, _ty) = dir_record(&buf, off)?;
            let n = nlen as usize;
            if ino != 0 && &buf[off + DE_HEADER..off + DE_HEADER + n] == b".." {
                put_u32(&mut buf, off + DE_INODE, new_parent);
                self.write_block(phys, &buf)?;
                return Ok(());
            }
            off += rec as usize;
        }
        Err(FsError::Corrupt)
    }

    // -- public path / inode API -------------------------------------------

    /// Resolve an absolute (or root-relative) path.  Both "/" and "" resolve
    /// to the root inode.
    pub fn lookup(&mut self, path: &str) -> Result<u32, FsError> {
        if path.len() > 1024 {
            return Err(FsError::NameTooLong);
        }
        let mut cur = ROOT_INO;
        let mut depth = 0usize;
        for comp in path.split('/') {
            if comp.is_empty() || comp == "." {
                continue;
            }
            if comp.len() > NAME_MAX {
                return Err(FsError::NameTooLong);
            }
            depth += 1;
            if depth > MAX_PATH_DEPTH {
                return Err(FsError::TooDeep);
            }
            cur = self.dir_find(cur, comp.as_bytes())?.ok_or(FsError::NotFound)?;
        }
        Ok(cur)
    }

    /// Look up one name inside a directory inode.  Added for the generic VFS
    /// mount layer, which resolves one component at a time.
    pub fn lookup_child(&mut self, dir: u32, name: &[u8]) -> Result<u32, FsError> {
        if name.is_empty() || name.len() > NAME_MAX {
            return Err(FsError::InvalidName);
        }
        let inode = self.read_inode(dir)?;
        if !inode.is_dir() {
            return Err(FsError::NotDirectory);
        }
        self.dir_find(dir, name)?.ok_or(FsError::NotFound)
    }

    /// True when a directory has no entries other than "." and "..".
    pub fn is_empty_dir(&mut self, dir: u32) -> Result<bool, FsError> {
        self.dir_is_empty(dir)
    }

    /// Split `path` into (parent inode, final component).
    pub fn parent_of<'a>(&mut self, path: &'a str) -> Result<(u32, &'a str), FsError> {
        let mut p = path;
        while p.len() > 1 && p.ends_with('/') {
            p = &p[..p.len() - 1];
        }
        let (parent, name) = match p.rfind('/') {
            Some(i) => (&p[..i], &p[i + 1..]),
            None => ("", p),
        };
        validate_name(name)?;
        let pino = if parent.is_empty() {
            ROOT_INO
        } else {
            self.lookup(parent)?
        };
        Ok((pino, name))
    }

    /// Create a regular file or directory in `parent`.
    pub fn create(&mut self, parent: u32, name: &str, dir: bool) -> Result<u32, FsError> {
        let name = validate_name(name)?;
        let pino = self.read_inode(parent)?;
        if !pino.is_dir() {
            return Err(FsError::NotDirectory);
        }
        if self.dir_find(parent, name)?.is_some() {
            return Err(FsError::Exists);
        }
        let Some(ino) = self.alloc_inode()? else {
            return Err(FsError::NoSpace);
        };
        let mut new = Inode {
            mode: if dir { MODE_DIR } else { MODE_FILE },
            uid: 0,
            gid: 0,
            links: if dir { 2 } else { 1 },
            size: 0,
            direct: [0; DIRECT_BLOCKS],
            indirect: 0,
            mtime: self.now,
            double_indirect: 0,
        };
        if dir {
            let Some(b) = self.alloc_block()? else {
                let _ = self.free_inode_bit(ino);
                return Err(FsError::NoSpace);
            };
            let mut buf = [0u8; BLOCK_SIZE];
            zero(&mut buf);
            put_dirent(&mut buf, 0, ino, 12, b".", FT_DIR);
            put_dirent(
                &mut buf,
                12,
                parent,
                (BLOCK_SIZE - 12) as u16,
                b"..",
                FT_DIR,
            );
            if let Err(e) = self.write_block(b, &buf) {
                let _ = self.free_block(b);
                let _ = self.free_inode_bit(ino);
                return Err(e);
            }
            new.direct[0] = b;
            new.size = BLOCK_SIZE as u32;
        }
        if let Err(e) = self.write_inode(ino, &new) {
            let _ = self.clear_inode(ino);
            let _ = self.free_inode_data(&new);
            return Err(e);
        }
        let file_type = if dir { FT_DIR } else { FT_REG };
        if let Err(e) = self.dir_add(parent, name, ino, file_type) {
            let _ = self.clear_inode(ino);
            let _ = self.free_inode_data(&new);
            return Err(e);
        }
        if dir {
            let mut p = self.read_inode(parent)?;
            p.links = p.links.saturating_add(1);
            p.mtime = self.now;
            self.write_inode(parent, &p)?;
        }
        Ok(ino)
    }

    #[inline]
    pub fn mkdir(&mut self, parent: u32, name: &str) -> Result<u32, FsError> {
        self.create(parent, name, true)
    }

    #[inline]
    pub fn create_file(&mut self, parent: u32, name: &str) -> Result<u32, FsError> {
        self.create(parent, name, false)
    }

    /// Create a symbolic link whose target is stored in the inode's data
    /// blocks.  The directory entry uses type 3; mode is S_IFLNK|0777, as on
    /// Linux.  Existing readers that only understand regular files still see
    /// a non-directory inode and never read it as a directory.
    pub fn create_symlink(
        &mut self,
        parent: u32,
        name: &str,
        target: &str,
    ) -> Result<u32, FsError> {
        let name = validate_name(name)?;
        if target.len() > MAX_FILE_SIZE as usize || target.len() >= SYMLINK_TARGET_MAX {
            return Err(FsError::NameTooLong);
        }
        let pino = self.read_inode(parent)?;
        if !pino.is_dir() {
            return Err(FsError::NotDirectory);
        }
        if self.dir_find(parent, name)?.is_some() {
            return Err(FsError::Exists);
        }
        let Some(ino) = self.alloc_inode()? else {
            return Err(FsError::NoSpace);
        };
        let new = Inode {
            mode: MODE_SYMLINK,
            uid: 0,
            gid: 0,
            links: 1,
            size: 0,
            direct: [0; DIRECT_BLOCKS],
            indirect: 0,
            mtime: self.now,
            double_indirect: 0,
        };
        if let Err(e) = self.write_inode(ino, &new) {
            let _ = self.clear_inode(ino);
            return Err(e);
        }
        if let Err(e) = self.write_file(ino, target.as_bytes()) {
            let _ = self.clear_inode(ino);
            let _ = self.free_inode_data(&new);
            return Err(e);
        }
        if let Err(e) = self.dir_add(parent, name, ino, FT_SYMLINK) {
            // write_file committed the target blocks; free the live inode's
            // map before clearing the inode so a full directory cannot leak.
            let live = self.read_inode(ino).unwrap_or(new);
            let _ = self.clear_inode(ino);
            let _ = self.free_inode_data(&live);
            return Err(e);
        }
        Ok(ino)
    }

    /// Add a hard link to a non-directory inode.  The inode link count is the
    /// existing on-disk `links` field, so old images remain readable and the
    /// format version does not change.
    pub fn link(&mut self, parent: u32, name: &str, child: u32) -> Result<(), FsError> {
        let name = validate_name(name)?;
        let pino = self.read_inode(parent)?;
        if !pino.is_dir() {
            return Err(FsError::NotDirectory);
        }
        if self.dir_find(parent, name)?.is_some() {
            return Err(FsError::Exists);
        }
        let inode = self.read_inode(child)?;
        if inode.is_dir() {
            return Err(FsError::IsDirectory);
        }
        let ty = if inode.is_symlink() { FT_SYMLINK } else { FT_REG };
        self.dir_add(parent, name, child, ty)?;
        let mut inode = inode;
        inode.links = inode.links.max(1).saturating_add(1);
        inode.mtime = self.now;
        if let Err(e) = self.write_inode(child, &inode) {
            let _ = self.dir_remove(parent, name);
            return Err(e);
        }
        Ok(())
    }

    /// Read up to `out.len()` bytes at `offset`.  Holes read as zeros.
    pub fn read_at(&mut self, ino: u32, offset: u32, out: &mut [u8]) -> Result<usize, FsError> {
        let inode = self.read_inode(ino)?;
        if inode.is_dir() {
            return Err(FsError::IsDirectory);
        }
        if offset >= inode.size || out.is_empty() {
            return Ok(0);
        }
        let avail = (inode.size - offset) as usize;
        let n = cmp::min(out.len(), avail);
        let mut done = 0usize;
        let mut buf = [0u8; BLOCK_SIZE];
        while done < n {
            let pos = offset as usize + done;
            let logical = (pos / BLOCK_SIZE) as u32;
            let within = pos % BLOCK_SIZE;
            let chunk = cmp::min(BLOCK_SIZE - within, n - done);
            match self.get_block(&inode, logical)? {
                Some(phys) => {
                    self.read_block(phys, &mut buf)?;
                }
                None => zero(&mut buf),
            }
            out[done..done + chunk].copy_from_slice(&buf[within..within + chunk]);
            done += chunk;
        }
        Ok(n)
    }

    /// Write at an arbitrary offset, extending the file and allocating blocks
    /// as needed.  Gaps beyond EOF read as zeros.
    pub fn write_at(&mut self, ino: u32, offset: u32, data: &[u8]) -> Result<usize, FsError> {
        let mut inode = self.read_inode(ino)?;
        if inode.is_dir() {
            return Err(FsError::IsDirectory);
        }
        if data.is_empty() {
            return Ok(0);
        }
        let end = (offset as u64)
            .checked_add(data.len() as u64)
            .ok_or(FsError::TooLarge)?;
        if end > MAX_FILE_SIZE as u64 {
            return Err(FsError::TooLarge);
        }
        // Preflight the block demand so running out of space is atomic from
        // the caller's point of view: either the whole write fits or nothing
        // is modified.  (write_file already builds a private map and commits
        // at the end.)
        let first_logical = offset as usize / BLOCK_SIZE;
        let last_logical = (end as usize - 1) / BLOCK_SIZE;
        let mut missing: u64 = 0;
        for logical in first_logical..=last_logical {
            if self.get_block(&inode, logical as u32)?.is_none() {
                missing += 1;
            }
        }
        missing += self.missing_metadata(&inode, first_logical, last_logical)?;
        if missing > self.sb.free_blocks as u64 {
            return Err(FsError::NoSpace);
        }
        let mut pos = offset;
        let mut done = 0usize;
        while done < data.len() {
            match self.write_chunk(&mut inode, pos, &data[done..]) {
                Ok((consumed, next)) => {
                    done += consumed;
                    pos = next;
                }
                Err(e) => {
                    // Persist whatever was successfully mapped so no allocated
                    // block or metadata tree leaks, then report the failure.
                    inode.mtime = self.now;
                    let _ = self.write_inode(ino, &inode);
                    return Err(e);
                }
            }
        }
        inode.mtime = self.now;
        self.write_inode(ino, &inode)?;
        Ok(done)
    }

    /// Write at most one block at `pos`; returns (bytes consumed, new pos).
    fn write_chunk(
        &mut self,
        inode: &mut Inode,
        pos: u32,
        data: &[u8],
    ) -> Result<(usize, u32), FsError> {
        let logical = pos as usize / BLOCK_SIZE;
        if logical >= MAX_FILE_BLOCKS {
            return Err(FsError::TooLarge);
        }
        let within = pos as usize % BLOCK_SIZE;
        let chunk = cmp::min(BLOCK_SIZE - within, data.len());
        let mut buf = [0u8; BLOCK_SIZE];
        let mut fresh = false;
        let phys = match self.get_block(inode, logical as u32)? {
            Some(b) => {
                self.read_block(b, &mut buf)?;
                b
            }
            None => {
                let Some(b) = self.alloc_block()? else {
                    return Err(FsError::NoSpace);
                };
                zero(&mut buf);
                fresh = true;
                b
            }
        };
        buf[within..within + chunk].copy_from_slice(&data[..chunk]);
        if let Err(e) = self.write_block(phys, &buf) {
            if fresh {
                // Not referenced anywhere yet: put it back.
                let _ = self.free_block(phys);
            }
            return Err(e);
        }
        if fresh {
            if let Err(e) = self.set_block(inode, logical as u32, phys) {
                let _ = self.free_block(phys);
                return Err(e);
            }
        }
        let new_end = pos.checked_add(chunk as u32).ok_or(FsError::TooLarge)?;
        if new_end > inode.size {
            inode.size = new_end;
        }
        Ok((chunk, new_end))
    }

    /// Replace a file's contents.  On `NoSpace`/I/O failure the old inode and
    /// its blocks are left untouched (the new map is built in a private inode
    /// and only committed at the end).
    pub fn write_file(&mut self, ino: u32, data: &[u8]) -> Result<(), FsError> {
        let old = self.read_inode(ino)?;
        if old.is_dir() {
            return Err(FsError::IsDirectory);
        }
        if data.len() as u64 > MAX_FILE_SIZE as u64 {
            return Err(FsError::TooLarge);
        }
        let old_was_file = !old.is_dir();
        let mut new = Inode {
            mode: old.mode,
            uid: old.uid,
            gid: old.gid,
            links: old.links,
            size: 0,
            direct: [0; DIRECT_BLOCKS],
            indirect: 0,
            mtime: self.now,
            double_indirect: 0,
        };
        let mut buf = [0u8; BLOCK_SIZE];
        let mut off = 0usize;
        while off < data.len() {
            let logical = off / BLOCK_SIZE;
            let Some(phys) = self.alloc_block()? else {
                let _ = self.free_inode_data(&new);
                return Err(FsError::NoSpace);
            };
            let n = cmp::min(BLOCK_SIZE, data.len() - off);
            zero(&mut buf);
            buf[..n].copy_from_slice(&data[off..off + n]);
            if let Err(e) = self.write_block(phys, &buf) {
                let _ = self.free_block(phys);
                let _ = self.free_inode_data(&new);
                return Err(e);
            }
            if let Err(e) = self.set_block(&mut new, logical as u32, phys) {
                let _ = self.free_block(phys);
                // set_block rolls back metadata it allocated for this call;
                // free_inode_data releases everything linked into `new`.
                let _ = self.free_inode_data(&new);
                return Err(e);
            }
            off += n;
            new.size = off as u32;
        }
        if let Err(e) = self.write_inode(ino, &new) {
            let _ = self.free_inode_data(&new);
            return Err(e);
        }
        // Only now is the old data unreachable.  Free it, ignoring secondary
        // failures: the file itself is already consistent.
        if old_was_file {
            let _ = self.free_inode_data(&old);
        }
        Ok(())
    }

    /// Append bytes to a regular file; returns the number appended.
    pub fn append(&mut self, ino: u32, data: &[u8]) -> Result<usize, FsError> {
        let inode = self.read_inode(ino)?;
        if inode.is_dir() {
            return Err(FsError::IsDirectory);
        }
        self.write_at(ino, inode.size, data)
    }

    /// Truncate a regular file to zero bytes and free its blocks.
    pub fn truncate(&mut self, ino: u32) -> Result<(), FsError> {
        let old = self.read_inode(ino)?;
        if old.is_dir() {
            return Err(FsError::IsDirectory);
        }
        let mut new = old;
        new.size = 0;
        new.direct = [0; DIRECT_BLOCKS];
        new.indirect = 0;
        new.double_indirect = 0;
        new.mtime = self.now;
        self.write_inode(ino, &new)?;
        self.free_inode_data(&old)?;
        Ok(())
    }

    /// Remove a directory entry.  Directories must be empty.
    pub fn unlink(&mut self, parent: u32, name: &str) -> Result<(), FsError> {
        let name = validate_name(name)?;
        let pino = self.read_inode(parent)?;
        if !pino.is_dir() {
            return Err(FsError::NotDirectory);
        }
        let child = self.dir_find(parent, name)?.ok_or(FsError::NotFound)?;
        if child == ROOT_INO {
            return Err(FsError::Corrupt);
        }
        let inode = self.read_inode(child)?;
        if inode.is_dir() {
            if !self.dir_is_empty(child)? {
                return Err(FsError::DirectoryNotEmpty);
            }
        }
        let removed = self.dir_remove(parent, name)?;
        if removed != child {
            return Err(FsError::Corrupt);
        }
        // A non-directory inode may have multiple names.  Decrement the
        // existing on-disk link count and only release the inode and its
        // blocks when the last name is gone.  `max(1)` keeps old images whose
        // link word was never maintained usable.
        if !inode.is_dir() {
            let links = inode.links.max(1).saturating_sub(1);
            if links > 0 {
                let mut live = inode;
                live.links = links;
                live.mtime = self.now;
                self.write_inode(child, &live)?;
                return Ok(());
            }
        }
        // Clear the inode first, then release its blocks.  A failure while
        // freeing leaks blocks but cannot leave a live inode pointing at
        // already-freed data.
        self.clear_inode(child)?;
        self.free_inode_data(&inode)?;
        if inode.is_dir() {
            let mut p = self.read_inode(parent)?;
            p.links = p.links.saturating_sub(1);
            p.mtime = self.now;
            self.write_inode(parent, &p)?;
        }
        Ok(())
    }

    /// Iterate a directory.  The callback sees "." and ".." as well as normal
    /// entries and may not recurse into the filesystem.
    pub fn list<F>(&mut self, dir: u32, mut callback: F) -> Result<(), FsError>
    where
        F: FnMut(DirEntry<'_>),
    {
        let inode = self.read_inode(dir)?;
        if !inode.is_dir() {
            return Err(FsError::NotDirectory);
        }
        if inode.size as usize % BLOCK_SIZE != 0 {
            return Err(FsError::Corrupt);
        }
        let blocks = inode.size / BLOCK_SIZE as u32;
        let mut buf = [0u8; BLOCK_SIZE];
        for lb in 0..blocks {
            let Some(phys) = self.get_block(&inode, lb)? else {
                continue;
            };
            self.read_block(phys, &mut buf)?;
            let mut off = 0usize;
            while off < BLOCK_SIZE {
                let (ino, rec, nlen, ty) = dir_record(&buf, off)?;
                if ino != 0 {
                    let n = nlen as usize;
                    callback(DirEntry {
                        ino,
                        name: &buf[off + DE_HEADER..off + DE_HEADER + n],
                        file_type: ty,
                    });
                }
                off += rec as usize;
            }
        }
        Ok(())
    }

    /// Update permission bits and ownership without touching file contents or
    /// type.  `mode` is masked to the 07777 permission bits.
    pub fn set_meta(&mut self, ino: u32, mode: u16, uid: u32, gid: u32) -> Result<(), FsError> {
        let mut inode = self.read_inode(ino)?;
        inode.mode = (inode.mode & S_IFMT) | (mode & 0o7777);
        inode.uid = uid;
        inode.gid = gid;
        self.write_inode(ino, &inode)?;
        self.sync()?;
        Ok(())
    }

    /// Persist one explicit mtime (seconds since the Unix epoch).  FerrumFS1
    /// has no separate atime/ctime fields; callers use the same value for all
    /// three POSIX timestamps.  The write uses the ordinary inode-table path
    /// followed by a superblock/device flush, matching every other FerrumFS1
    /// metadata update (there is no journal, as documented).
    pub fn set_mtime(&mut self, ino: u32, secs: u64) -> Result<(), FsError> {
        let mut inode = self.read_inode(ino)?;
        inode.mtime = secs;
        self.write_inode(ino, &inode)?;
        self.sync()?;
        Ok(())
    }

    pub fn stat(&mut self, ino: u32) -> Result<Stat, FsError> {
        let inode = self.read_inode(ino)?;
        let mut blocks = 0u32;
        for i in 0..DIRECT_BLOCKS {
            if inode.direct[i] != 0 {
                blocks += 1;
            }
        }
        if inode.indirect != 0 {
            if !self.valid_block(inode.indirect) {
                return Err(FsError::Corrupt);
            }
            let mut buf = [0u8; BLOCK_SIZE];
            self.read_block(inode.indirect, &mut buf)?;
            for i in 0..INDIRECT_ENTRIES {
                if get_u32(&buf, i * 4) != 0 {
                    blocks += 1;
                }
            }
        }
        if inode.double_indirect != 0 {
            if !self.valid_block(inode.double_indirect) {
                return Err(FsError::Corrupt);
            }
            let mut dind_buf = [0u8; BLOCK_SIZE];
            self.read_block(inode.double_indirect, &mut dind_buf)?;
            let mut leaf_buf = [0u8; BLOCK_SIZE];
            for i in 0..INDIRECT_ENTRIES {
                let level2 = get_u32(&dind_buf, i * 4);
                if level2 == 0 {
                    continue;
                }
                if !self.valid_block(level2) || level2 < self.sb.data_start {
                    return Err(FsError::Corrupt);
                }
                self.read_block(level2, &mut leaf_buf)?;
                for j in 0..INDIRECT_ENTRIES {
                    if get_u32(&leaf_buf, j * 4) != 0 {
                        blocks += 1;
                    }
                }
            }
        }
        Ok(Stat {
            ino,
            mode: inode.mode,
            uid: inode.uid,
            gid: inode.gid,
            links: inode.links,
            size: inode.size,
            mtime: inode.mtime,
            blocks,
        })
    }

    /// Rename/move a file or directory.  Existing destinations are not
    /// overwritten; moving a directory into itself is rejected.
    pub fn rename(
        &mut self,
        src_parent: u32,
        src_name: &str,
        dst_parent: u32,
        dst_name: &str,
    ) -> Result<(), FsError> {
        let sname = validate_name(src_name)?;
        let dname = validate_name(dst_name)?;
        if src_parent == dst_parent && sname == dname {
            return Ok(());
        }
        let src = self.dir_find(src_parent, sname)?.ok_or(FsError::NotFound)?;
        if src == ROOT_INO {
            return Err(FsError::InvalidName);
        }
        let dst_dir = self.read_inode(dst_parent)?;
        if !dst_dir.is_dir() {
            return Err(FsError::NotDirectory);
        }
        if self.dir_find(dst_parent, dname)?.is_some() {
            return Err(FsError::Exists);
        }
        let src_inode = self.read_inode(src)?;
        if src_inode.is_dir() && self.reaches(dst_parent, src)? {
            return Err(FsError::InvalidName);
        }
        let ty = if src_inode.is_dir() {
            FT_DIR
        } else if src_inode.is_symlink() {
            FT_SYMLINK
        } else {
            FT_REG
        };
        self.dir_add(dst_parent, dname, src, ty)?;
        if src_inode.is_dir() {
            self.dir_set_dotdot(src, dst_parent)?;
        }
        if let Err(e) = self.dir_remove(src_parent, sname) {
            // Best effort rollback of the destination entry.
            let _ = self.dir_remove(dst_parent, dname);
            return Err(e);
        }
        if src_inode.is_dir() && src_parent != dst_parent {
            let mut sp = self.read_inode(src_parent)?;
            sp.links = sp.links.saturating_sub(1);
            sp.mtime = self.now;
            self.write_inode(src_parent, &sp)?;
            let mut dp = self.read_inode(dst_parent)?;
            dp.links = dp.links.saturating_add(1);
            dp.mtime = self.now;
            self.write_inode(dst_parent, &dp)?;
        }
        let mut si = self.read_inode(src)?;
        si.mtime = self.now;
        self.write_inode(src, &si)?;
        Ok(())
    }

    /// Is `ancestor` reachable by following `node`'s ".." chain?
    fn reaches(&mut self, mut node: u32, ancestor: u32) -> Result<bool, FsError> {
        for _ in 0..MAX_PATH_DEPTH {
            if node == ancestor {
                return Ok(true);
            }
            if node == ROOT_INO {
                return Ok(false);
            }
            let Some(parent) = self.dir_find(node, b"..")? else {
                return Err(FsError::Corrupt);
            };
            if parent == node {
                return Ok(false);
            }
            node = parent;
        }
        Err(FsError::TooDeep)
    }

    /// Convenience: create every component of `path`, returning the final
    /// inode.  Existing directories are accepted, an existing file at the end
    /// is an error unless `dir` is false and it is already a file.
    pub fn mkdir_p(&mut self, path: &str) -> Result<u32, FsError> {
        let mut cur = ROOT_INO;
        for comp in path.split('/') {
            if comp.is_empty() || comp == "." {
                continue;
            }
            if comp.len() > NAME_MAX {
                return Err(FsError::NameTooLong);
            }
            match self.dir_find(cur, comp.as_bytes())? {
                Some(ino) => {
                    let n = self.read_inode(ino)?;
                    if !n.is_dir() {
                        return Err(FsError::NotDirectory);
                    }
                    cur = ino;
                }
                None => {
                    cur = self.create(cur, comp, true)?;
                }
            }
        }
        Ok(cur)
    }
}

fn validate_name(name: &str) -> Result<&[u8], FsError> {
    let b = name.as_bytes();
    if b.is_empty() || b.len() > NAME_MAX {
        return Err(FsError::NameTooLong);
    }
    if b == b"." || b == b".." {
        return Err(FsError::InvalidName);
    }
    for &c in b {
        if c == b'/' || c == 0 {
            return Err(FsError::InvalidName);
        }
    }
    Ok(b)
}

// ---------------------------------------------------------------------------
// Format-layout sanity assertions for the host test (compile-time only)
// ---------------------------------------------------------------------------

const _: () = assert!(INODE_SIZE % 4 == 0);
const _: () = assert!(DIRECT_BLOCKS == 12);
const _: () = assert!(MAX_FILE_SIZE as usize == MAX_FILE_BLOCKS * BLOCK_SIZE);
const _: () = assert!(
    MAX_FILE_BLOCKS <= DIRECT_BLOCKS + INDIRECT_ENTRIES + DOUBLE_INDIRECT_ENTRIES
);
const _: () = assert!(INO_DOUBLE_INDIRECT + 4 <= INODE_SIZE);
