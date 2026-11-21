//! Packed data-block checksum tree.
//!
//! Key: `(physical u64, count u16, bitmap u16)` where bit `i` means block
//! `physical + i` has a stored CRC. Value: `count` little-endian CRC32C values
//! in ascending bit order.

use crate::error::{Error, Result};
use crate::key::{decode_checksum_key, make_checksum_key};
use crate::le::{get_u32, put_u32};

pub const CHECKSUM_BLOCKS: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChecksumItem {
    pub physical: u64,
    pub bitmap: u16,
    pub crcs: [u32; CHECKSUM_BLOCKS],
}

impl ChecksumItem {
    pub fn new(physical: u64, bitmap: u16, crcs: [u32; CHECKSUM_BLOCKS]) -> Result<Self> {
        if bitmap == 0 {
            return Err(Error::InvalidArgument("empty checksum bitmap"));
        }
        Ok(Self {
            physical,
            bitmap,
            crcs,
        })
    }

    pub fn single(physical: u64, crc: u32) -> Self {
        let mut crcs = [0u32; CHECKSUM_BLOCKS];
        crcs[0] = crc;
        Self {
            physical,
            bitmap: 1,
            crcs,
        }
    }

    pub fn count(&self) -> u16 {
        self.bitmap.count_ones() as u16
    }

    pub fn key(&self, out: &mut [u8]) -> Result<usize> {
        make_checksum_key(self.physical, self.count(), self.bitmap, out)
    }

    pub fn value_len(&self) -> usize {
        self.count() as usize * 4
    }

    pub fn encode_value(&self, out: &mut [u8]) -> Result<()> {
        let n = self.value_len();
        if out.len() < n {
            return Err(Error::NoSpace);
        }
        let mut off = 0usize;
        for i in 0..CHECKSUM_BLOCKS {
            if self.bitmap & (1 << i) != 0 {
                put_u32(out, off, self.crcs[i]);
                off += 4;
            }
        }
        Ok(())
    }

    pub fn decode(key: &[u8], value: &[u8]) -> Result<ChecksumItem> {
        let (physical, count, bitmap) = decode_checksum_key(key)?;
        if value.len() != count as usize * 4 {
            return Err(Error::Corrupt("checksum item value length mismatch"));
        }
        let mut crcs = [0u32; CHECKSUM_BLOCKS];
        let mut vi = 0usize;
        for i in 0..CHECKSUM_BLOCKS {
            if bitmap & (1 << i) != 0 {
                crcs[i] = get_u32(value, vi);
                vi += 4;
            }
        }
        Ok(ChecksumItem {
            physical,
            bitmap,
            crcs,
        })
    }

    pub fn crc_for(&self, block: u64) -> Option<u32> {
        if block < self.physical {
            return None;
        }
        let offset = block - self.physical;
        if offset >= CHECKSUM_BLOCKS as u64 {
            return None;
        }
        if self.bitmap & (1 << (offset as u16)) == 0 {
            return None;
        }
        Some(self.crcs[offset as usize])
    }

    pub fn covers(&self, block: u64) -> bool {
        self.crc_for(block).is_some()
    }

    pub fn end(&self) -> u64 {
        self.physical + CHECKSUM_BLOCKS as u64
    }
}
