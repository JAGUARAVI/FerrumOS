//! Refcount tree codecs.
//!
//! Key: `(physical u64, length u32)`; value: `refcount u32`. The refcount tree
//! is authoritative for data extents and metadata tree blocks. This module is
//! the value codec only; mkfs emits one refcount of 1 per allocated
//! extent/block and fsck validates coverage. Reflink/COW range sharing and
//! coalescing are modeled by [`crate::refshare::RefcountMap`], and
//! generation-pinned freeing by [`crate::gc`]. The COW write layer owns the
//! real tree mutation.

use crate::error::{Error, Result};
use crate::key::{decode_refcount_key, make_refcount_key};
use crate::le::{get_u32, put_u32};

pub const REFCOUNT_VALUE_SIZE: usize = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Refcount {
    pub physical: u64,
    pub length: u32,
    pub count: u32,
}

impl Refcount {
    pub fn new(physical: u64, length: u32, count: u32) -> Result<Self> {
        if length == 0 {
            return Err(Error::InvalidArgument("refcount length 0"));
        }
        if count == 0 {
            return Err(Error::InvalidArgument("refcount count 0"));
        }
        Ok(Self {
            physical,
            length,
            count,
        })
    }

    pub fn key(&self, out: &mut [u8]) -> Result<usize> {
        make_refcount_key(self.physical, self.length, out)
    }

    pub fn encode_value(&self, out: &mut [u8; REFCOUNT_VALUE_SIZE]) {
        put_u32(out, 0, self.count);
    }

    pub fn decode(key: &[u8], value: &[u8]) -> Result<Refcount> {
        if value.len() != REFCOUNT_VALUE_SIZE {
            return Err(Error::Corrupt("refcount value is not 4 bytes"));
        }
        let (physical, length) = decode_refcount_key(key)?;
        let count = get_u32(value, 0);
        if count == 0 {
            return Err(Error::Corrupt("refcount value is zero"));
        }
        Ok(Refcount {
            physical,
            length,
            count,
        })
    }

    pub fn end(&self) -> Result<u64> {
        self.physical
            .checked_add(self.length as u64)
            .ok_or(Error::Corrupt("refcount range overflows"))
    }
}
