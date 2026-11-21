//! FerrumFS2 on-disk format core.
//!
//! This crate is `#![no_std]` and performs no heap allocation. It implements
//! the byte-level format contract in `ffs2/FORMAT.md`: superblock ring, CRC32C,
//! variable-key 4 KiB B-tree, inode/extent/directory/free/checksum/refcount/root
//! tree codecs, and a read-only volume view. Host CLIs add I/O and policy; the
//! kernel glue is not part of this increment.

#![no_std]
#![forbid(unsafe_code)]

#[cfg(feature = "std")]
extern crate std;

pub mod block;
pub mod btree;
pub mod checksum;
pub mod crc;
pub mod directory;
pub mod error;
pub mod extent;
pub mod free_space;
pub mod inode;
pub mod key;
pub mod le;
pub mod node;
pub mod refcount;
pub mod root;
pub mod superblock;
pub mod uuid;
pub mod volume;

#[cfg(feature = "std")]
pub mod host;

pub use block::{Block, BlockDevice, BLOCK_SIZE};
pub use error::{Error, IoError, Result};
pub use uuid::Uuid;

/// Format identity, for quick host checks.
pub const FORMAT_NAME: &str = "FerrumFS2";
pub const FORMAT_VERSION: u32 = superblock::VERSION;
pub const CRC32C_POLY: u32 = crc::CRC32C_POLY_REFLECTED;
