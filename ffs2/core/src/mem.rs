//! In-memory block device for host tests and the crash simulator.
//!
//! Enabled by the `std` feature; the format core itself remains `no_std`.

use std::vec;
use std::vec::Vec;

use crate::block::{Block, BlockDevice, BLOCK_SIZE};
use crate::error::IoError;

pub struct MemDevice {
    data: Vec<u8>,
    flushes: u64,
    discards: Vec<(u64, u64)>,
}

impl MemDevice {
    pub fn new(blocks: u64) -> MemDevice {
        MemDevice {
            data: vec![0u8; blocks as usize * BLOCK_SIZE],
            flushes: 0,
            discards: Vec::new(),
        }
    }

    pub fn from_bytes(data: Vec<u8>) -> MemDevice {
        assert!(data.len() % BLOCK_SIZE == 0, "image is not 4 KiB aligned");
        MemDevice {
            data,
            flushes: 0,
            discards: Vec::new(),
        }
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.data
    }

    pub fn into_bytes(self) -> Vec<u8> {
        self.data
    }

    pub fn flushes(&self) -> u64 {
        self.flushes
    }

    pub fn discards(&self) -> &[(u64, u64)] {
        &self.discards
    }
}

impl BlockDevice for MemDevice {
    fn block_count(&self) -> u64 {
        (self.data.len() / BLOCK_SIZE) as u64
    }

    fn read_block(&mut self, lba: u64, buf: &mut Block) -> Result<(), IoError> {
        let off = lba as usize * BLOCK_SIZE;
        if off + BLOCK_SIZE > self.data.len() {
            return Err(IoError::new("read", lba, -1));
        }
        buf.copy_from_slice(&self.data[off..off + BLOCK_SIZE]);
        Ok(())
    }

    fn write_block(&mut self, lba: u64, buf: &Block) -> Result<(), IoError> {
        let off = lba as usize * BLOCK_SIZE;
        if off + BLOCK_SIZE > self.data.len() {
            return Err(IoError::new("write", lba, -1));
        }
        self.data[off..off + BLOCK_SIZE].copy_from_slice(buf);
        Ok(())
    }

    fn flush(&mut self) -> Result<(), IoError> {
        self.flushes += 1;
        Ok(())
    }

    fn discard(&mut self, lba: u64, count: u64) -> Result<(), IoError> {
        self.discards.push((lba, count));
        Ok(())
    }
}
