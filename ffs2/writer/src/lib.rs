//! FerrumFS2 host write path.
//!
//! This crate implements the allocation, COW transaction, refcount and
//! directory mutation layer on top of `ffs2_core`. It is host-only: there is no
//! kernel mount or VFS glue. See `ffs2/WRITE.md`.

#![forbid(unsafe_code)]

pub mod api;
pub mod commit;
pub mod error;
pub mod free_map;
pub mod hash;
pub mod ops;
pub mod ring;
pub mod state;
pub mod tree;

pub use api::{OpenOptions, Writer};
pub use commit::{CommitStats, checksum_items, refcount_items};
pub use error::{WResult, WriteError};
pub use free_map::AllocPolicy;
pub use state::{DirKey, Model, State};

use ffs2_core::block::BlockDevice;
use ffs2_core::superblock::Superblock;

/// Explicit crash recovery for the superblock ring. Returns the selected
/// generation and the number of torn copies repaired.
pub fn repair_ring<D: BlockDevice>(dev: &mut D) -> WResult<(Superblock, usize)> {
    ring::repair_ring(dev)
}

/// Strict ring check used before a writable mount.
pub fn check_ring<D: BlockDevice>(dev: &mut D) -> WResult<Superblock> {
    ring::scan_strict(dev)
}
