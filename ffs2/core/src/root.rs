//! Root tree value: the block and generation of one tree root.
//!
//! Key: `tree_id u8`; value: `root u64, generation u64`. The root tree itself is
//! located by `superblock.root_tree`, so it has no entry of its own.

use crate::error::{Error, Result};
use crate::key::make_root_key;
use crate::le::{get_u64, put_u64};

pub const ROOT_VALUE_SIZE: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RootEntry {
    pub root: u64,
    pub generation: u64,
}

impl RootEntry {
    pub fn key(tree_id: u8, out: &mut [u8]) -> Result<usize> {
        make_root_key(tree_id, out)
    }

    pub fn encode(&self, out: &mut [u8; ROOT_VALUE_SIZE]) {
        put_u64(out, 0, self.root);
        put_u64(out, 8, self.generation);
    }

    pub fn decode(value: &[u8]) -> Result<RootEntry> {
        if value.len() != ROOT_VALUE_SIZE {
            return Err(Error::Corrupt("root-tree value is not 16 bytes"));
        }
        Ok(RootEntry {
            root: get_u64(value, 0),
            generation: get_u64(value, 8),
        })
    }
}
