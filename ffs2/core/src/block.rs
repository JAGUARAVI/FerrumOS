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

    /// Read a contiguous run of 4 KiB blocks.  The default implementation
    /// loops over `read_block`; adapters that can issue a larger transfer
    /// (ATA PIO, virtio-blk, host `pread`) override it.  `out.len()` must be
    /// a multiple of [`BLOCK_SIZE`].  This is the primitive that turns a
    /// 64 KiB readahead window into one device command instead of sixteen.
    fn read_block_range(
        &mut self,
        lba: u64,
        out: &mut [u8],
    ) -> core::result::Result<(), IoError> {
        if out.len() % BLOCK_SIZE != 0 {
            return Err(IoError::new("read", lba, 22));
        }
        let blocks = (out.len() / BLOCK_SIZE) as u64;
        if lba.checked_add(blocks).map_or(true, |end| end > self.block_count()) {
            return Err(IoError::new("read", lba, 34));
        }
        let mut block: Block = [0u8; BLOCK_SIZE];
        for (i, chunk) in out.chunks_exact_mut(BLOCK_SIZE).enumerate() {
            self.read_block(lba + i as u64, &mut block)?;
            chunk.copy_from_slice(&block);
        }
        Ok(())
    }

    /// Write a contiguous run of 4 KiB blocks.  The default implementation
    /// loops over `write_block`; adapters that can issue a larger transfer
    /// (ATA PIO, host `pwrite`) override it.  `data.len()` must be a multiple
    /// of [`BLOCK_SIZE`].
    fn write_block_range(
        &mut self,
        lba: u64,
        data: &[u8],
    ) -> core::result::Result<(), IoError> {
        if data.len() % BLOCK_SIZE != 0 {
            return Err(IoError::new("write", lba, 22));
        }
        let blocks = (data.len() / BLOCK_SIZE) as u64;
        if lba.checked_add(blocks).map_or(true, |end| end > self.block_count()) {
            return Err(IoError::new("write", lba, 34));
        }
        let mut block: Block = [0u8; BLOCK_SIZE];
        for (i, chunk) in data.chunks_exact(BLOCK_SIZE).enumerate() {
            block.copy_from_slice(chunk);
            self.write_block(lba + i as u64, &block)?;
        }
        Ok(())
    }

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
