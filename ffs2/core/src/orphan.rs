//! Orphan-tree value codec.
//!
//! Key: `ino u64`; value: `open_count u32, flags u32` (8 bytes). An orphan item
//! is created when an inode loses its last directory entry while it is still
//! open. The write/COW workstream owns insertion and cleanup; this module only
//! fixes the value layout and the state flags.

use crate::error::{Error, Result};
use crate::le::{get_u32, put_u32};

pub const ORPHAN_VALUE_SIZE: usize = 8;

/// The inode has no directory entry but is still referenced by an open file.
pub const ORPHAN_FLAG_UNLINKED: u32 = 1 << 0;
/// Cleanup must not free the inode until the open count reaches zero.
pub const ORPHAN_FLAG_PENDING: u32 = 1 << 1;
pub const ORPHAN_FLAG_KNOWN: u32 = ORPHAN_FLAG_UNLINKED | ORPHAN_FLAG_PENDING;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OrphanRecord {
    pub open_count: u32,
    pub flags: u32,
}

impl OrphanRecord {
    pub const fn new(open_count: u32, flags: u32) -> Self {
        Self { open_count, flags }
    }

    pub fn encode(&self, out: &mut [u8; ORPHAN_VALUE_SIZE]) -> Result<()> {
        if self.flags & !ORPHAN_FLAG_KNOWN != 0 {
            return Err(Error::InvalidArgument("unknown orphan flags"));
        }
        for b in out.iter_mut() {
            *b = 0;
        }
        put_u32(out, 0, self.open_count);
        put_u32(out, 4, self.flags);
        Ok(())
    }

    pub fn decode(buf: &[u8; ORPHAN_VALUE_SIZE]) -> Result<OrphanRecord> {
        let flags = get_u32(buf, 4);
        if flags & !ORPHAN_FLAG_KNOWN != 0 {
            return Err(Error::Corrupt("orphan record has unknown flag bits"));
        }
        Ok(OrphanRecord {
            open_count: get_u32(buf, 0),
            flags,
        })
    }

    pub fn complete(&self) -> bool {
        self.open_count == 0 && self.flags & ORPHAN_FLAG_PENDING != 0
    }
}
