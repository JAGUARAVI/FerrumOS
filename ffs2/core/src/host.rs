//! Host `std::fs::File` block device (enabled by the `std` feature).
//!
//! The core format logic never uses `std`; this is only the host binding used
//! by mkfs/reader/fsck.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::FileExt;
use std::path::Path;

use crate::block::{Block, BlockDevice, BLOCK_SIZE};
use crate::error::IoError;

pub struct FileDevice {
    file: File,
    blocks: u64,
    length: u64,
}

fn io_err(op: &'static str, lba: u64, e: io::Error) -> IoError {
    IoError::new(op, lba, e.raw_os_error().unwrap_or(-1))
}

impl FileDevice {
    pub fn open_read(path: impl AsRef<Path>) -> io::Result<FileDevice> {
        let file = OpenOptions::new().read(true).open(path)?;
        let meta = file.metadata()?;
        Ok(FileDevice {
            file,
            blocks: meta.len() / BLOCK_SIZE as u64,
            length: meta.len(),
        })
    }

    /// Open an existing image read-write. The image length must be a multiple
    /// of 4096 bytes; the file is not truncated or extended.
    pub fn open_rw(path: impl AsRef<Path>) -> io::Result<FileDevice> {
        let file = OpenOptions::new().read(true).write(true).open(path)?;
        let meta = file.metadata()?;
        if meta.len() % BLOCK_SIZE as u64 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "image size is not a multiple of 4096 bytes",
            ));
        }
        Ok(FileDevice {
            file,
            blocks: meta.len() / BLOCK_SIZE as u64,
            length: meta.len(),
        })
    }

    pub fn create(path: impl AsRef<Path>, blocks: u64) -> io::Result<FileDevice> {
        let file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(path)?;
        file.set_len(blocks * BLOCK_SIZE as u64)?;
        Ok(FileDevice {
            file,
            blocks,
            length: blocks * BLOCK_SIZE as u64,
        })
    }

    pub fn len_bytes(&self) -> u64 {
        self.length
    }
}

impl BlockDevice for FileDevice {
    fn block_count(&self) -> u64 {
        self.blocks
    }

    fn read_block(&mut self, lba: u64, buf: &mut Block) -> Result<(), IoError> {
        if lba >= self.blocks {
            return Err(IoError::new("read", lba, -1));
        }
        let mut done = 0usize;
        while done < BLOCK_SIZE {
            let n = self
                .file
                .read_at(&mut buf[done..], lba * BLOCK_SIZE as u64 + done as u64)
                .map_err(|e| io_err("read", lba, e))?;
            if n == 0 {
                return Err(IoError::new("read", lba, -1));
            }
            done += n;
        }
        Ok(())
    }

    fn write_block(&mut self, lba: u64, buf: &Block) -> Result<(), IoError> {
        if lba >= self.blocks {
            return Err(IoError::new("write", lba, -1));
        }
        let mut done = 0usize;
        while done < BLOCK_SIZE {
            let n = self
                .file
                .write_at(&buf[done..], lba * BLOCK_SIZE as u64 + done as u64)
                .map_err(|e| io_err("write", lba, e))?;
            if n == 0 {
                return Err(IoError::new("write", lba, -1));
            }
            done += n;
        }
        Ok(())
    }

    fn write_block_range(&mut self, lba: u64, data: &[u8]) -> Result<(), IoError> {
        if data.len() % BLOCK_SIZE != 0 {
            return Err(IoError::new("write", lba, 22));
        }
        let blocks = (data.len() / BLOCK_SIZE) as u64;
        if lba.checked_add(blocks).map_or(true, |end| end > self.blocks) {
            return Err(IoError::new("write", lba, 34));
        }
        let mut done = 0usize;
        while done < data.len() {
            let n = self
                .file
                .write_at(&data[done..], lba * BLOCK_SIZE as u64 + done as u64)
                .map_err(|e| io_err("write", lba, e))?;
            if n == 0 {
                return Err(IoError::new("write", lba, -1));
            }
            done += n;
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), IoError> {
        self.file.sync_data().map_err(|e| io_err("flush", 0, e))
    }
}
