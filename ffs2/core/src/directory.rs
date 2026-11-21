//! Directory entries, file types and the seeded SipHash-1-3 name hash.
//!
//! Directory keys are `(dir_ino, hash64, name_len, name)`. `.` and `..` are
//! never stored; readers synthesize them from `parent_ino`.

use crate::error::{Error, Result};
use crate::inode::{Inode, S_IFBLK, S_IFCHR, S_IFDIR, S_IFIFO, S_IFLNK, S_IFMT, S_IFREG, S_IFSOCK};
use crate::key::MAX_NAME_LEN;
use crate::le::{get_u64, put_u64};

pub const DIRENT_SIZE: usize = 16;

pub const DT_UNKNOWN: u8 = 0;
pub const DT_REG: u8 = 1;
pub const DT_DIR: u8 = 2;
pub const DT_LNK: u8 = 3;
pub const DT_CHR: u8 = 4;
pub const DT_BLK: u8 = 5;
pub const DT_FIFO: u8 = 6;
pub const DT_SOCK: u8 = 7;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DirEntry {
    pub ino: u64,
    pub file_type: u8,
}

impl DirEntry {
    pub fn new(ino: u64, file_type: u8) -> Self {
        Self { ino, file_type }
    }

    pub fn encode(&self, out: &mut [u8; DIRENT_SIZE]) -> Result<()> {
        if self.file_type > DT_SOCK {
            return Err(Error::InvalidArgument("directory file type"));
        }
        for b in out.iter_mut() {
            *b = 0;
        }
        put_u64(out, 0, self.ino);
        out[8] = self.file_type;
        Ok(())
    }

    pub fn decode(buf: &[u8; DIRENT_SIZE]) -> Result<DirEntry> {
        if buf[9..].iter().any(|&b| b != 0) {
            return Err(Error::Corrupt("directory value reserved bytes are not zero"));
        }
        if buf[8] > DT_SOCK {
            return Err(Error::Corrupt("directory entry has an unknown file type"));
        }
        Ok(DirEntry {
            ino: get_u64(buf, 0),
            file_type: buf[8],
        })
    }

    pub fn type_name(&self) -> &'static str {
        match self.file_type {
            DT_REG => "file",
            DT_DIR => "dir",
            DT_LNK => "symlink",
            DT_CHR => "char",
            DT_BLK => "block",
            DT_FIFO => "fifo",
            DT_SOCK => "socket",
            _ => "unknown",
        }
    }
}

pub fn file_type_from_mode(mode: u32) -> Option<u8> {
    match mode & S_IFMT {
        S_IFREG => Some(DT_REG),
        S_IFDIR => Some(DT_DIR),
        S_IFLNK => Some(DT_LNK),
        S_IFCHR => Some(DT_CHR),
        S_IFBLK => Some(DT_BLK),
        S_IFIFO => Some(DT_FIFO),
        S_IFSOCK => Some(DT_SOCK),
        _ => None,
    }
}

pub fn file_type_from_inode(inode: &Inode) -> Option<u8> {
    file_type_from_mode(inode.mode)
}

/// Fixed-size readdir cursor. It identifies the last returned entry by
/// `(hash64, name)`; resuming skips that exact entry and continues in B-tree
/// order. The full key includes the directory inode supplied to the readdir
/// call, so the cursor cannot be replayed against another directory silently.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DirCursor {
    pub hash: u64,
    pub name_len: u16,
    pub name: [u8; MAX_NAME_LEN],
}

impl DirCursor {
    pub fn new(hash: u64, name: &[u8]) -> Result<Self> {
        if name.is_empty() || name.len() > MAX_NAME_LEN {
            return Err(Error::InvalidArgument("directory cursor name length"));
        }
        let mut c = DirCursor {
            hash,
            name_len: name.len() as u16,
            name: [0u8; MAX_NAME_LEN],
        };
        c.name[..name.len()].copy_from_slice(name);
        Ok(c)
    }

    pub fn name(&self) -> &[u8] {
        &self.name[..self.name_len as usize]
    }
}

pub const FNV_OFFSET: u64 = 0xCBF2_9CE4_8422_2325;
pub const FNV_PRIME: u64 = 0x0000_0100_0000_01B3;

fn fnv1a(mut h: u64, data: &[u8]) -> u64 {
    for &b in data {
        h ^= b as u64;
        h = h.wrapping_mul(FNV_PRIME);
    }
    h
}

/// Deterministic default UUID derivation used by mkfs when `--uuid` is not
/// given. It is not part of the on-disk format contract; images record the
/// resulting UUID normally.
pub fn derive_uuid(size_mb: u64, label: &str) -> [u8; 16] {
    let mut h = FNV_OFFSET;
    h = fnv1a(h, &size_mb.to_le_bytes());
    h = fnv1a(h, label.as_bytes());
    let h2 = fnv1a(h ^ 0x9E37_79B9_7F4A_7C15, b"ferrumfs2-default-uuid");
    let mut u = [0u8; 16];
    u[..8].copy_from_slice(&h.to_le_bytes());
    u[8..].copy_from_slice(&h2.to_le_bytes());
    u[6] = (u[6] & 0x0F) | 0x40; // UUID version 4 shape
    u[8] = (u[8] & 0x3F) | 0x80; // RFC 4122 variant
    u
}

#[inline]
fn rotl(x: u64, b: u32) -> u64 {
    x.rotate_left(b)
}

#[inline]
fn sip_round(v0: &mut u64, v1: &mut u64, v2: &mut u64, v3: &mut u64) {
    *v0 = v0.wrapping_add(*v1);
    *v1 = rotl(*v1, 13);
    *v1 ^= *v0;
    *v0 = rotl(*v0, 32);
    *v2 = v2.wrapping_add(*v3);
    *v3 = rotl(*v3, 16);
    *v3 ^= *v2;
    *v0 = v0.wrapping_add(*v3);
    *v3 = rotl(*v3, 21);
    *v3 ^= *v0;
    *v2 = v2.wrapping_add(*v1);
    *v1 = rotl(*v1, 17);
    *v1 ^= *v2;
    *v2 = rotl(*v2, 32);
}

/// SipHash-1-3 (one compression round, three finalization rounds).
pub fn siphash13(k0: u64, k1: u64, msg: &[u8]) -> u64 {
    let mut v0 = 0x736f_6d65_7073_6575u64 ^ k0;
    let mut v1 = 0x646f_7261_6e64_6f6du64 ^ k1;
    let mut v2 = 0x6c79_6765_6e65_7261u64 ^ k0;
    let mut v3 = 0x7465_6462_7974_6573u64 ^ k1;

    let mut i = 0usize;
    while i + 8 <= msg.len() {
        let m = u64::from_le_bytes([
            msg[i],
            msg[i + 1],
            msg[i + 2],
            msg[i + 3],
            msg[i + 4],
            msg[i + 5],
            msg[i + 6],
            msg[i + 7],
        ]);
        v3 ^= m;
        sip_round(&mut v0, &mut v1, &mut v2, &mut v3);
        v0 ^= m;
        i += 8;
    }
    let mut b = ((msg.len() as u64) & 0xff) << 56;
    let mut shift = 0u32;
    while i < msg.len() {
        b |= (msg[i] as u64) << shift;
        shift += 8;
        i += 1;
    }
    v3 ^= b;
    sip_round(&mut v0, &mut v1, &mut v2, &mut v3);
    v0 ^= b;
    v2 ^= 0xff;
    sip_round(&mut v0, &mut v1, &mut v2, &mut v3);
    sip_round(&mut v0, &mut v1, &mut v2, &mut v3);
    sip_round(&mut v0, &mut v1, &mut v2, &mut v3);
    v0 ^ v1 ^ v2 ^ v3
}

/// Per-volume directory hash key derivation. The UUID and the stored
/// superblock `checksum_seed` are the only inputs.
pub fn dir_hash(checksum_seed: u32, uuid: &[u8; 16], name: &[u8]) -> u64 {
    let mut k0_bytes = [0u8; 8];
    let mut k1_bytes = [0u8; 8];
    k0_bytes.copy_from_slice(&uuid[0..8]);
    k1_bytes.copy_from_slice(&uuid[8..16]);
    let k0 = u64::from_le_bytes(k0_bytes) ^ (checksum_seed as u64);
    let k1 = u64::from_le_bytes(k1_bytes) ^ 0xD6E8_FEB8_6659_FD93;
    siphash13(k0, k1, name)
}
