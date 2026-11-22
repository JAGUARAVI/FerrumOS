//! Thin `no_std` wrapper around the in-tree FerrumFS2 format core.
//!
//! The files under `ffs2/core/src` are shared by the host tools and the
//! kernel.  This crate includes the format modules by path so the kernel
//! compiles exactly the same codecs without copying them or adding a
//! crates.io dependency.  The host-only `std` modules (`host`, `mem`) are
//! deliberately not included; the kernel supplies its own 4 KiB block
//! adapter over the A14 block layer.
//!
//! Keep this module list in sync with `ffs2/core/src/lib.rs` when a new
//! format module is added.  Anything listed there but not here is a kernel
//! compile error only if another module refers to it.

#![no_std]
#![forbid(unsafe_code)]
// The included core files carry `#[cfg(feature = "std")]` on host-only items;
// this wrapper never enables `std` and never declares that feature.
#![allow(unexpected_cfgs)]

extern crate alloc;

#[path = "../../../ffs2/core/src/acl.rs"]
pub mod acl;
#[path = "../../../ffs2/core/src/block.rs"]
pub mod block;
#[path = "../../../ffs2/core/src/btree.rs"]
pub mod btree;
#[path = "../../../ffs2/core/src/checksum.rs"]
pub mod checksum;
#[path = "../../../ffs2/core/src/crc.rs"]
pub mod crc;
#[path = "../../../ffs2/core/src/directory.rs"]
pub mod directory;
#[path = "../../../ffs2/core/src/error.rs"]
pub mod error;
#[path = "../../../ffs2/core/src/extent.rs"]
pub mod extent;
#[path = "../../../ffs2/core/src/free_space.rs"]
pub mod free_space;
#[path = "../../../ffs2/core/src/gc.rs"]
pub mod gc;
#[path = "../../../ffs2/core/src/inode.rs"]
pub mod inode;
#[path = "../../../ffs2/core/src/key.rs"]
pub mod key;
#[path = "../../../ffs2/core/src/le.rs"]
pub mod le;
#[path = "../../../ffs2/core/src/metadata.rs"]
pub mod metadata;
#[path = "../../../ffs2/core/src/node.rs"]
pub mod node;
#[path = "../../../ffs2/core/src/orphan.rs"]
pub mod orphan;
#[path = "../../../ffs2/core/src/perm.rs"]
pub mod perm;
#[path = "../../../ffs2/core/src/posix.rs"]
pub mod posix;
#[path = "../../../ffs2/core/src/quota.rs"]
pub mod quota;
#[path = "../../../ffs2/core/src/refcount.rs"]
pub mod refcount;
#[path = "../../../ffs2/core/src/refshare.rs"]
pub mod refshare;
#[path = "../../../ffs2/core/src/root.rs"]
pub mod root;
#[path = "../../../ffs2/core/src/snapshot.rs"]
pub mod snapshot;
#[path = "../../../ffs2/core/src/superblock.rs"]
pub mod superblock;
#[path = "../../../ffs2/core/src/uuid.rs"]
pub mod uuid;
#[path = "../../../ffs2/core/src/volume.rs"]
pub mod volume;
#[path = "../../../ffs2/core/src/xattr.rs"]
pub mod xattr;

pub use block::{Block, BlockDevice, BLOCK_SIZE};
pub use error::{Error, IoError, Result};
pub use uuid::Uuid;

/// Format identity, for quick kernel checks.
pub const FORMAT_NAME: &str = "FerrumFS2";
pub const FORMAT_VERSION: u32 = superblock::VERSION;
pub const CRC32C_POLY: u32 = crc::CRC32C_POLY_REFLECTED;
