//! FerrumFS2 on-disk format core.
//!
//! This crate is `#![no_std]` and adds no third-party dependency. It implements
//! the byte-level format contract in `ffs2/FORMAT.md`: superblock ring, CRC32C,
//! variable-key 4 KiB B-tree, inode/extent/directory/free/checksum/refcount/root
//! tree codecs, and a read-only volume view. The snapshot pin walk uses the
//! `alloc` crate so the kernel and host tools share one implementation. Host
//! CLIs add I/O and policy; the kernel glue is outside this crate.
//!
//! The metadata layer (`posix`, `perm`, `xattr`, `acl`, `quota`, `orphan`,
//! `metadata`, `snapshot`, `refshare`, `gc`) adds POSIX metadata policy, Linux
//! POSIX ACL/xattr and quota codecs, snapshot records and refcount/GC models.
//! It is documented in `ffs2/METADATA.md` and `ffs2/SNAPSHOTS.md`; snapshot
//! records and pinning are persisted by the kernel M2 path.

#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

#[cfg(feature = "std")]
extern crate std;

pub mod acl;
pub mod block;
pub mod btree;
pub mod checksum;
pub mod crc;
pub mod directory;
pub mod error;
pub mod extent;
pub mod free_space;
pub mod gc;
pub mod inode;
pub mod key;
pub mod le;
pub mod metadata;
pub mod node;
pub mod orphan;
pub mod perm;
pub mod posix;
pub mod quota;
pub mod refcount;
pub mod refshare;
pub mod root;
pub mod snapshot;
pub mod superblock;
pub mod uuid;
pub mod volume;
pub mod xattr;

#[cfg(feature = "std")]
pub mod host;
#[cfg(feature = "std")]
pub mod mem;

pub use block::{Block, BlockDevice, BLOCK_SIZE};
pub use error::{Error, IoError, Result};
pub use uuid::Uuid;

/// Format identity, for quick host checks.
pub const FORMAT_NAME: &str = "FerrumFS2";
pub const FORMAT_VERSION: u32 = superblock::VERSION;
pub const CRC32C_POLY: u32 = crc::CRC32C_POLY_REFLECTED;
