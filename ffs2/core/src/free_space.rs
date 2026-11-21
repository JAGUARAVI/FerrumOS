//! Free-space tree key/value codecs.
//!
//! Key: `(group u32, length u32, start u64)`; value: `flags u32`. Allocation
//! groups are a fixed 32768 blocks (128 MiB). A free extent never crosses a
//! group boundary.

use crate::error::{Error, Result};
use crate::key::{decode_free_key, make_free_key};
use crate::le::{get_u32, put_u32};

pub const FREE_VALUE_SIZE: usize = 4;
pub const GROUP_BLOCKS: u64 = 32768;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FreeExtent {
    pub group: u32,
    pub length: u32,
    pub start: u64,
    pub flags: u32,
}

impl FreeExtent {
    pub fn new(group: u32, length: u32, start: u64, flags: u32) -> Self {
        Self {
            group,
            length,
            start,
            flags,
        }
    }

    pub fn key(&self, out: &mut [u8]) -> Result<usize> {
        make_free_key(self.group, self.length, self.start, out)
    }

    pub fn encode_value(&self, out: &mut [u8; FREE_VALUE_SIZE]) {
        put_u32(out, 0, self.flags);
    }

    pub fn decode_key(key: &[u8]) -> Result<FreeExtent> {
        let (group, length, start) = decode_free_key(key)?;
        Ok(Self {
            group,
            length,
            start,
            flags: 0,
        })
    }

    pub fn decode(key: &[u8], value: &[u8]) -> Result<FreeExtent> {
        if value.len() != FREE_VALUE_SIZE {
            return Err(Error::Corrupt("free extent value is not 4 bytes"));
        }
        let flags = get_u32(value, 0);
        let (group, length, start) = decode_free_key(key)?;
        Ok(Self {
            group,
            length,
            start,
            flags,
        })
    }

    pub fn end(&self) -> Result<u64> {
        self.start
            .checked_add(self.length as u64)
            .ok_or(Error::Corrupt("free extent range overflows"))
    }

    pub fn group_of(block: u64) -> u32 {
        (block / GROUP_BLOCKS) as u32
    }

    pub fn crosses_group(&self) -> bool {
        match self.end() {
            Ok(end) => {
                Self::group_of(self.start) != Self::group_of(end - 1)
                    || self.group != Self::group_of(self.start)
            }
            Err(_) => true,
        }
    }
}
