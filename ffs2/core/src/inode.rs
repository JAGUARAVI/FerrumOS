//! 256-byte inode record.

use crate::crc::crc32c_seeded;
use crate::error::{Error, Result};
use crate::le::{get_i64, get_u16, get_u32, get_u64, put_i64, put_u16, put_u32, put_u64};

pub const INODE_RECORD_SIZE: usize = 256;
pub const INLINE_DATA_SIZE: usize = 80;
pub const INODE_CHECKSUM_OFFSET: usize = 252;
pub const MAX_INLINE: usize = INLINE_DATA_SIZE;

pub const S_IFMT: u32 = 0o170000;
pub const S_IFREG: u32 = 0o100000;
pub const S_IFDIR: u32 = 0o040000;
pub const S_IFLNK: u32 = 0o120000;
pub const S_IFCHR: u32 = 0o020000;
pub const S_IFBLK: u32 = 0o060000;
pub const S_IFIFO: u32 = 0o010000;
pub const S_IFSOCK: u32 = 0o140000;

pub const INODE_FLAG_IMMUTABLE: u32 = 1 << 0;
pub const INODE_FLAG_APPEND_ONLY: u32 = 1 << 1;
pub const INODE_FLAG_CASEFOLD: u32 = 1 << 2;
pub const INODE_FLAG_COMPRESSED: u32 = 1 << 3;
pub const INODE_FLAG_ENCRYPTED: u32 = 1 << 4;
pub const INODE_FLAG_KNOWN: u32 = INODE_FLAG_IMMUTABLE
    | INODE_FLAG_APPEND_ONLY
    | INODE_FLAG_CASEFOLD
    | INODE_FLAG_COMPRESSED
    | INODE_FLAG_ENCRYPTED;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Inode {
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub nlink: u32,
    pub project_id: u32,
    pub flags: u32,
    pub size: u64,
    pub blocks: u64,
    pub generation: u64,
    pub parent_ino: u64,
    pub rdev: u64,
    pub atime_ns: i64,
    pub mtime_ns: i64,
    pub ctime_ns: i64,
    pub btime_ns: i64,
    pub inline_len: u16,
    pub inline_data: [u8; INLINE_DATA_SIZE],
}

impl Inode {
    pub const fn empty() -> Inode {
        Inode {
            mode: 0,
            uid: 0,
            gid: 0,
            nlink: 0,
            project_id: 0,
            flags: 0,
            size: 0,
            blocks: 0,
            generation: 0,
            parent_ino: 0,
            rdev: 0,
            atime_ns: 0,
            mtime_ns: 0,
            ctime_ns: 0,
            btime_ns: 0,
            inline_len: 0,
            inline_data: [0u8; INLINE_DATA_SIZE],
        }
    }

    pub fn file_type(&self) -> u32 {
        self.mode & S_IFMT
    }

    pub fn is_dir(&self) -> bool {
        self.file_type() == S_IFDIR
    }

    pub fn is_file(&self) -> bool {
        self.file_type() == S_IFREG
    }

    pub fn is_symlink(&self) -> bool {
        self.file_type() == S_IFLNK
    }

    pub fn inline(&self) -> &[u8] {
        let n = self.inline_len as usize;
        &self.inline_data[..n.min(INLINE_DATA_SIZE)]
    }

    pub fn encode(&self, out: &mut [u8; INODE_RECORD_SIZE], seed: u32) -> Result<()> {
        if self.inline_len as usize > INLINE_DATA_SIZE {
            return Err(Error::InvalidArgument("inline length exceeds 80"));
        }
        if (self.flags & !INODE_FLAG_KNOWN) != 0 {
            return Err(Error::InvalidArgument("unknown inode flags"));
        }
        for b in out.iter_mut() {
            *b = 0;
        }
        put_u32(out, 0, self.mode);
        put_u32(out, 4, self.uid);
        put_u32(out, 8, self.gid);
        put_u32(out, 12, self.nlink);
        put_u32(out, 16, self.project_id);
        put_u32(out, 20, self.flags);
        put_u64(out, 24, self.size);
        put_u64(out, 32, self.blocks);
        put_u64(out, 40, self.generation);
        put_u64(out, 48, self.parent_ino);
        put_u64(out, 56, self.rdev);
        put_i64(out, 64, self.atime_ns);
        put_i64(out, 72, self.mtime_ns);
        put_i64(out, 80, self.ctime_ns);
        put_i64(out, 88, self.btime_ns);
        put_u16(out, 96, self.inline_len);
        out[98..98 + INLINE_DATA_SIZE].copy_from_slice(&self.inline_data);
        put_u32(out, INODE_CHECKSUM_OFFSET, 0);
        let crc = crc32c_seeded(seed, &out[..]);
        put_u32(out, INODE_CHECKSUM_OFFSET, crc);
        Ok(())
    }

    pub fn decode(buf: &[u8; INODE_RECORD_SIZE], seed: u32) -> Result<Inode> {
        let stored = get_u32(buf, INODE_CHECKSUM_OFFSET);
        let mut tmp = *buf;
        tmp[INODE_CHECKSUM_OFFSET..INODE_CHECKSUM_OFFSET + 4].fill(0);
        let computed = crc32c_seeded(seed, &tmp);
        if stored != computed {
            return Err(Error::BadCrc {
                what: "inode",
                stored,
                computed,
            });
        }
        let inline_len = get_u16(buf, 96);
        if inline_len as usize > INLINE_DATA_SIZE {
            return Err(Error::Corrupt("inode inline_len exceeds 80"));
        }
        if get_u32(buf, 20) & !INODE_FLAG_KNOWN != 0 {
            return Err(Error::Corrupt("inode has unknown flag bits"));
        }
        if buf[178..INODE_CHECKSUM_OFFSET].iter().any(|&b| b != 0) {
            return Err(Error::Corrupt("inode reserved bytes are not zero"));
        }
        let mut inline_data = [0u8; INLINE_DATA_SIZE];
        inline_data.copy_from_slice(&buf[98..98 + INLINE_DATA_SIZE]);
        if inline_data[inline_len as usize..].iter().any(|&b| b != 0) {
            return Err(Error::Corrupt("inode inline data tail is not zero"));
        }
        Ok(Inode {
            mode: get_u32(buf, 0),
            uid: get_u32(buf, 4),
            gid: get_u32(buf, 8),
            nlink: get_u32(buf, 12),
            project_id: get_u32(buf, 16),
            flags: get_u32(buf, 20),
            size: get_u64(buf, 24),
            blocks: get_u64(buf, 32),
            generation: get_u64(buf, 40),
            parent_ino: get_u64(buf, 48),
            rdev: get_u64(buf, 56),
            atime_ns: get_i64(buf, 64),
            mtime_ns: get_i64(buf, 72),
            ctime_ns: get_i64(buf, 80),
            btime_ns: get_i64(buf, 88),
            inline_len,
            inline_data,
        })
    }

    /// Consistency checks that do not need the directory or extent trees.
    pub fn validate_local(&self) -> Result<()> {
        if self.flags & !INODE_FLAG_KNOWN != 0 {
            return Err(Error::Corrupt("inode has unknown flag bits"));
        }
        if self.flags & (INODE_FLAG_COMPRESSED | INODE_FLAG_ENCRYPTED | INODE_FLAG_CASEFOLD) != 0 {
            return Err(Error::Unsupported("compressed/encrypted/casefold inode flag"));
        }
        match self.file_type() {
            S_IFREG | S_IFDIR | S_IFLNK => {}
            _ => return Err(Error::Unsupported("inode type")),
        }
        if self.nlink == 0 {
            return Err(Error::Corrupt("allocated inode has nlink 0"));
        }
        if self.inline_len > 0 && self.inline_len as u64 != self.size {
            return Err(Error::Corrupt("inline inode size does not equal inline_len"));
        }
        if self.inline_len > 0 && self.is_dir() {
            return Err(Error::Corrupt("directory inode has inline data"));
        }
        if self.is_dir() && self.size != 0 {
            return Err(Error::Corrupt("directory inode size is not zero"));
        }
        if self.inline_len > 0 && self.blocks != 0 {
            return Err(Error::Corrupt("inline inode also claims allocated blocks"));
        }
        Ok(())
    }
}
