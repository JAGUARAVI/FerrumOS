//! 4 KiB block device contract.

use crate::error::{Error, IoError, Result};

pub const BLOCK_SIZE: usize = 4096;
pub type Block = [u8; BLOCK_SIZE];

/// Host/kernel block device. Implementations must transfer exactly one 4 KiB
/// block per call and must not silently short-write. Writes need not be
/// durable until `flush` returns `Ok`.
pub trait BlockDevice {
    fn block_count(&self) -> u64;
    fn read_block(&mut self, lba: u64, buf: &mut Block) -> core::result::Result<(), IoError>;
    fn write_block(&mut self, lba: u64, buf: &Block) -> core::result::Result<(), IoError>;
    fn flush(&mut self) -> core::result::Result<(), IoError>;

    /// Hint that `[lba, lba+count)` is no longer live. Devices may implement
    /// TRIM/unmap; the default is a no-op. Callers must only discard blocks
    /// whose freeing transaction is already durable and whose refcount is 0.
    fn discard(&mut self, _lba: u64, _count: u64) -> core::result::Result<(), IoError> {
        Ok(())
    }
}

/// Bounds-checked read with a format-level error.
pub fn read_block<D: BlockDevice>(dev: &mut D, lba: u64, buf: &mut Block) -> Result<()> {
    if lba >= dev.block_count() {
        return Err(Error::OutOfRange {
            what: "block read",
            value: lba,
            limit: dev.block_count(),
        });
    }
    dev.read_block(lba, buf).map_err(Error::Io)
}

/// Bounds-checked write with a format-level error.
pub fn write_block<D: BlockDevice>(dev: &mut D, lba: u64, buf: &Block) -> Result<()> {
    if lba >= dev.block_count() {
        return Err(Error::OutOfRange {
            what: "block write",
            value: lba,
            limit: dev.block_count(),
        });
    }
    dev.write_block(lba, buf).map_err(Error::Io)
}

pub fn zero_block() -> Block {
    [0u8; BLOCK_SIZE]
}
