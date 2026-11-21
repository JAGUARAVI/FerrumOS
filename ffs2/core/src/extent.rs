//! Extent tree value: `(physical, length, flags, checksum)`.

use crate::error::{Error, Result};
use crate::le::{get_u16, get_u32, get_u64, put_u16, put_u32, put_u64};

pub const EXTENT_SIZE: usize = 24;

pub const EXTENT_UNWRITTEN: u16 = 1 << 0;
pub const EXTENT_SHARED: u16 = 1 << 1;
pub const EXTENT_COMPRESSED: u16 = 1 << 2;
pub const EXTENT_ENCRYPTED: u16 = 1 << 3;
pub const EXTENT_FLAG_KNOWN: u16 =
    EXTENT_UNWRITTEN | EXTENT_SHARED | EXTENT_COMPRESSED | EXTENT_ENCRYPTED;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Extent {
    pub physical: u64,
    pub length: u32,
    pub flags: u16,
    /// CRC32C of the first data block when `length == 1`; zero otherwise. For
    /// multi-block extents the packed checksum tree is authoritative.
    pub checksum: u32,
}

impl Extent {
    pub const fn new(physical: u64, length: u32, flags: u16, checksum: u32) -> Self {
        Self {
            physical,
            length,
            flags,
            checksum,
        }
    }

    pub fn encode(&self, out: &mut [u8; EXTENT_SIZE]) -> Result<()> {
        if self.length == 0 {
            return Err(Error::InvalidArgument("extent length 0"));
        }
        if self.flags & !EXTENT_FLAG_KNOWN != 0 {
            return Err(Error::InvalidArgument("unknown extent flags"));
        }
        for b in out.iter_mut() {
            *b = 0;
        }
        put_u64(out, 0, self.physical);
        put_u32(out, 8, self.length);
        put_u16(out, 12, self.flags);
        put_u16(out, 14, 0);
        put_u32(out, 16, self.checksum);
        put_u32(out, 20, 0);
        Ok(())
    }

    pub fn decode(buf: &[u8; EXTENT_SIZE]) -> Result<Extent> {
        if get_u16(buf, 14) != 0 || get_u32(buf, 20) != 0 {
            return Err(Error::Corrupt("extent reserved fields are not zero"));
        }
        let flags = get_u16(buf, 12);
        if flags & !EXTENT_FLAG_KNOWN != 0 {
            return Err(Error::Corrupt("extent has unknown flag bits"));
        }
        if flags & (EXTENT_COMPRESSED | EXTENT_ENCRYPTED) != 0 {
            return Err(Error::Unsupported("compressed/encrypted extent flag"));
        }
        let length = get_u32(buf, 8);
        if length == 0 {
            return Err(Error::Corrupt("extent length is zero"));
        }
        Ok(Extent {
            physical: get_u64(buf, 0),
            length,
            flags,
            checksum: get_u32(buf, 16),
        })
    }

    pub fn end(&self) -> Result<u64> {
        self.physical
            .checked_add(self.length as u64)
            .ok_or(Error::Corrupt("extent physical range overflows"))
    }

    pub fn logical_end(logical: u64, length: u32) -> Result<u64> {
        logical
            .checked_add(length as u64)
            .ok_or(Error::Corrupt("extent logical range overflows"))
    }
}
