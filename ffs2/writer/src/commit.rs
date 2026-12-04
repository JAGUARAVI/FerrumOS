//! Transaction commit: data barrier, COW metadata, free/refcount/root rebuild,
//! superblock commit, then durable frees and discard.
//!
//! Ordering contract (each `dev.flush` is a durability barrier):
//! 1. data blocks were written by the operations; flush them;
//! 2. write all new COW metadata nodes; flush them;
//! 3. write the next primary superblock slot and its backup; flush.
//!
//! Old blocks are placed in `state.pending_free` when they stop being
//! reachable from the *new* roots. They are encoded into the new free tree in
//! this same commit (so a crash can never leak them) but are never allocated
//! before that commit is durable. `oldest_live_gen` is set to the new
//! generation: no older generation is retained, so the allocator may reuse
//! them in the next transaction.
//!
//! The free, refcount and root trees are rebuilt from scratch each commit. The
//! inode, extent and directory trees are path-copy updated.

use std::collections::BTreeMap;
use std::vec::Vec;

use ffs2_core::block::{BlockDevice, BLOCK_SIZE};
use ffs2_core::checksum::{ChecksumItem, CHECKSUM_BLOCKS};
use ffs2_core::key::{
    cmp_keys, make_refcount_key, make_root_key, REQUIRED_TREES, TREE_CHECKSUM,
    TREE_DIRECTORY, TREE_EXTENT, TREE_FREE, TREE_INODE, TREE_QUOTA, TREE_REFCOUNT,
    TREE_ROOT, TREE_XATTR,
};
use ffs2_core::refcount::Refcount;
use ffs2_core::root::RootEntry;
use ffs2_core::superblock::{FLAG_CLEAN, LOW_RESERVED_BLOCKS};

use crate::error::{WResult, WriteError};
use crate::free_map::FreeSpaceMap;
use crate::ring;
use crate::state::{State, StateOps};
use crate::tree::{self, Item};

#[derive(Clone, Copy, Debug, Default)]
pub struct CommitStats {
    pub generation: u64,
    pub sequence: u64,
    pub slot: usize,
    pub meta_allocated: u64,
    pub freed_blocks: u64,
    pub free_blocks: u64,
    pub reclaimed: u64,
}

pub fn commit<D: BlockDevice>(dev: &mut D, state: &mut State) -> WResult<CommitStats> {
    commit_inner(dev, state, false)
}

/// Force a transaction even when no item key is dirty. Used to publish a
/// recomputed refcount tree. Derived trees (free/checksum/refcount/root) are
/// always rebuilt, so this is a normal commit with an empty top-tree change set.
pub fn commit_force<D: BlockDevice>(dev: &mut D, state: &mut State) -> WResult<CommitStats> {
    commit_inner(dev, state, true)
}

fn commit_inner<D: BlockDevice>(
    dev: &mut D,
    state: &mut State,
    force: bool,
) -> WResult<CommitStats> {
    if !force && state.dirty_count() == 0 && state.pending_free.is_empty() {
        return Ok(CommitStats {
            generation: state.sb.generation,
            sequence: state.sb.sequence,
            slot: (state.sb.sequence % 4) as usize,
            free_blocks: state.live_free(),
            ..Default::default()
        });
    }
    state.validate_light()?;
    if state.live_free() == 0 {
        return Err(WriteError::NoSpace);
    }
    let generation = state.commit_generation();
    let seed = state.seed();
    let mut stats = CommitStats {
        generation,
        free_blocks: 0,
        ..Default::default()
    };

    // 1. Data barrier: data written by write()/fallocate() is durable before
    // any metadata that references it becomes reachable.
    dev.flush()?;

    // 2. Path-copy the top trees. Every changed node allocates a new block and
    // frees the old one into pending_free.
    let inode_changes = state.inode_changes()?;
    let extent_changes = state.extent_changes()?;
    let dir_changes = state.dir_changes()?;
    for (id, changes, root) in [
        (TREE_INODE, inode_changes, state.roots.inode),
        (TREE_EXTENT, extent_changes, state.roots.extent),
        (TREE_DIRECTORY, dir_changes, state.roots.directory),
    ] {
        let mut sorted = changes;
        State::sort_changes(id, &mut sorted);
        if sorted.is_empty() {
            continue;
        }
        let mut ops = StateOps {
            state,
            allocated: 0,
        };
        let new_root =
            tree::apply_changes(dev, id, &root, &sorted, generation, seed, &mut ops)?;
        stats.meta_allocated += ops.allocated;
        drop(ops);
        match id {
            TREE_INODE => state.roots.inode = new_root,
            TREE_EXTENT => state.roots.extent = new_root,
            TREE_DIRECTORY => state.roots.directory = new_root,
            _ => unreachable!(),
        }
    }

    // 3. Xattr tree (tree 4) is optional. A first xattr builds it from the
    // whole in-memory item set; later changes path-copy it. Removing the last
    // xattr frees its nodes and drops the root entry and feature bit together.
    let xattr_changes = state.xattr_changes()?;
    if state.xattrs.is_empty() && state.roots.xattr.is_some() {
        let blocks = state.tree_blocks.remove(&TREE_XATTR).unwrap_or_default();
        for b in blocks {
            state.free_meta(b)?;
        }
        state.roots.xattr = None;
        state.dirty_xattrs.clear();
    } else if !xattr_changes.is_empty() {
        let mut sorted = xattr_changes;
        State::sort_changes(TREE_XATTR, &mut sorted);
        let new_root = match state.roots.xattr {
            Some(root) => {
                let mut ops = StateOps {
                    state,
                    allocated: 0,
                };
                let new_root =
                    tree::apply_changes(dev, TREE_XATTR, &root, &sorted, generation, seed, &mut ops)?;
                stats.meta_allocated += ops.allocated;
                new_root
            }
            None => {
                let mut items: Vec<Item> = Vec::new();
                for (key, value) in &state.xattrs {
                    items.push((key.key_bytes()?, value.clone()));
                }
                items.sort_by(|a, b| cmp_keys(TREE_XATTR, &a.0, &b.0));
                let nodes = tree::required_nodes(&items)?;
                let blocks = state.alloc_meta(nodes as u64)?;
                stats.meta_allocated += nodes as u64;
                tree::build_tree(dev, TREE_XATTR, &items, &blocks, generation, seed)?
            }
        };
        state.roots.xattr = Some(new_root);
        let mut blocks = Vec::new();
        tree::collect_node_blocks(dev, TREE_XATTR, &new_root, seed, &mut blocks)?;
        state.tree_blocks.insert(TREE_XATTR, blocks);
    }

    // 3b. Quota tree (tree 10) is optional and built the same way.  Quota
    // records are small and change rarely (a `fsquota set` or a usage
    // refresh), so a first quota builds the tree from the in-memory map and
    // later changes path-copy it exactly like xattrs.
    let quota_changes = state.quota_changes()?;
    if state.quotas.is_empty() && state.roots.quota.is_some() {
        let blocks = state.tree_blocks.remove(&TREE_QUOTA).unwrap_or_default();
        for b in blocks {
            state.free_meta(b)?;
        }
        state.roots.quota = None;
        state.dirty_quotas.clear();
    } else if !quota_changes.is_empty() {
        let mut sorted = quota_changes;
        State::sort_changes(TREE_QUOTA, &mut sorted);
        let new_root = match state.roots.quota {
            Some(root) => {
                let mut ops = StateOps {
                    state,
                    allocated: 0,
                };
                let new_root =
                    tree::apply_changes(dev, TREE_QUOTA, &root, &sorted, generation, seed, &mut ops)?;
                stats.meta_allocated += ops.allocated;
                new_root
            }
            None => {
                let items = state.quota_items()?;
                let nodes = tree::required_nodes(&items)?;
                let blocks = state.alloc_meta(nodes as u64)?;
                stats.meta_allocated += nodes as u64;
                tree::build_tree(dev, TREE_QUOTA, &items, &blocks, generation, seed)?
            }
        };
        state.roots.quota = Some(new_root);
        let mut blocks = Vec::new();
        tree::collect_node_blocks(dev, TREE_QUOTA, &new_root, seed, &mut blocks)?;
        state.tree_blocks.insert(TREE_QUOTA, blocks);
    }

    // 4. Free the old nodes of every tree that is rebuilt from scratch. These
    // blocks must be in the new free tree, so do this before building it.
    for id in [TREE_CHECKSUM, TREE_FREE, TREE_REFCOUNT, TREE_ROOT] {
        let blocks = state.tree_blocks.get(&id).cloned().unwrap_or_default();
        for b in blocks {
            state.free_meta(b)?;
        }
    }

    // 4. Rebuild the packed checksum tree from the written data blocks.
    let cs_items = checksum_items(&state.checksums, state.backup_start())?;
    let cs_nodes = tree::required_nodes(&cs_items)?;
    let cs_blocks = state.alloc_meta(cs_nodes as u64)?;
    stats.meta_allocated += cs_nodes as u64;
    let cs_root = tree::build_tree(dev, TREE_CHECKSUM, &cs_items, &cs_blocks, generation, seed)?;

    // 5. Reserve the single root-tree node before the free tree is built, so
    // it cannot appear as a free block.
    let root_block = state.alloc_meta_one()?;
    stats.meta_allocated += 1;

    // 6. Reserve refcount-tree and free-tree nodes as one coupled fixed point.
    // Refcount nodes are part of the refcount map; free nodes are allocated
    // blocks (so they add refcount entries) and are removed from the free map
    // (so they change the free-tree item count). Iterate until both counts are
    // simultaneously exact.
    let mut ref_blocks: Vec<u64> = Vec::new();
    let mut free_blocks_vec: Vec<u64> = Vec::new();
    let mut converged = false;
    for _ in 0..64 {
        let ref_need = tree::required_nodes(&refcount_items(&state.refs))?;
        if ref_need != ref_blocks.len() {
            adjust_meta(state, &mut ref_blocks, ref_need, &mut stats)?;
            continue;
        }
        let free_need = tree::required_nodes(&state.final_free().items())?;
        if free_need != free_blocks_vec.len() {
            adjust_meta(state, &mut free_blocks_vec, free_need, &mut stats)?;
            continue;
        }
        // One more check: adjusting either set can change the other.
        let ref_again = tree::required_nodes(&refcount_items(&state.refs))?;
        let free_again = tree::required_nodes(&state.final_free().items())?;
        if ref_again == ref_blocks.len() && free_again == free_blocks_vec.len() {
            converged = true;
            break;
        }
    }
    if !converged {
        return Err(WriteError::Corrupt(
            "free/refcount tree node reservation did not converge".into(),
        ));
    }
    let free_items = state.final_free().items();
    let ref_items = refcount_items(&state.refs);
    if tree::required_nodes(&free_items)? != free_blocks_vec.len()
        || tree::required_nodes(&ref_items)? != ref_blocks.len()
    {
        return Err(WriteError::Corrupt(
            "free/refcount tree item count changed after reservation".into(),
        ));
    }
    let free_root = tree::build_tree(
        dev,
        TREE_FREE,
        &free_items,
        &free_blocks_vec,
        generation,
        seed,
    )?;
    let ref_root = tree::build_tree(
        dev,
        TREE_REFCOUNT,
        &ref_items,
        &ref_blocks,
        generation,
        seed,
    )?;
    state.roots.free = free_root;
    state.roots.refcount = ref_root;
    state.roots.checksum = cs_root;

    // 8. Rebuild the root tree with every tree's new root/generation.
    let mut root_entries: Vec<Item> = Vec::new();
    for id in REQUIRED_TREES {
        let root = check_root(state.roots.get(id), id)?;
        let mut key = [0u8; ffs2_core::key::MAX_KEY_LEN];
        let kl = make_root_key(id, &mut key)?;
        let mut value = [0u8; ffs2_core::root::ROOT_VALUE_SIZE];
        RootEntry {
            root: root.block,
            generation: root.generation,
        }
        .encode(&mut value);
        root_entries.push((key[..kl].to_vec(), value.to_vec()));
    }
    if let Some(xattr) = state.roots.xattr {
        let mut key = [0u8; ffs2_core::key::MAX_KEY_LEN];
        let kl = make_root_key(TREE_XATTR, &mut key)?;
        let mut value = [0u8; ffs2_core::root::ROOT_VALUE_SIZE];
        RootEntry {
            root: xattr.block,
            generation: xattr.generation,
        }
        .encode(&mut value);
        root_entries.push((key[..kl].to_vec(), value.to_vec()));
    }
    if let Some(quota) = state.roots.quota {
        let mut key = [0u8; ffs2_core::key::MAX_KEY_LEN];
        let kl = make_root_key(TREE_QUOTA, &mut key)?;
        let mut value = [0u8; ffs2_core::root::ROOT_VALUE_SIZE];
        RootEntry {
            root: quota.block,
            generation: quota.generation,
        }
        .encode(&mut value);
        root_entries.push((key[..kl].to_vec(), value.to_vec()));
    }
    root_entries.sort_by(|a, b| cmp_keys(TREE_ROOT, &a.0, &b.0));
    let new_root = tree::build_tree(
        dev,
        TREE_ROOT,
        &root_entries,
        &[root_block],
        generation,
        seed,
    )?;

    // 9. Metadata barrier, then publish the next superblock generation.
    dev.flush()?;
    let mut sb = state.sb;
    sb.generation = generation;
    sb.sequence = sb.sequence.wrapping_add(1);
    sb.oldest_live_gen = generation;
    sb.root_tree = new_root.block;
    sb.flags = FLAG_CLEAN;
    let slot = ring::commit_superblock(dev, &sb)?;
    stats.sequence = sb.sequence;
    stats.slot = slot;

    // 10. The commit is durable. Discard is a hint and never fatal.
    let freed_ranges: Vec<(u64, u64)> = state.pending_free.iter().collect();
    for (start, len) in &freed_ranges {
        let _ = dev.discard(*start, *len);
        stats.freed_blocks += *len;
    }

    // 11. Publish the in-memory state.
    state.sb = sb;
    state.roots.free = free_root;
    state.roots.refcount = ref_root;
    state.roots.checksum = cs_root;
    state.root = new_root;
    state
        .tree_blocks
        .insert(TREE_CHECKSUM, cs_blocks);
    state.tree_blocks.insert(TREE_FREE, free_blocks_vec);
    state.tree_blocks.insert(TREE_REFCOUNT, ref_blocks);
    state.tree_blocks.insert(TREE_ROOT, vec![new_root.block]);
    state.free.merge(&state.pending_free);
    state.pending_free = FreeSpaceMap::new();
    state.clear_dirty();
    state.validate_light()?;
    stats.free_blocks = state.live_free();
    Ok(stats)
}

fn check_root(
    root: Option<ffs2_core::btree::TreeRoot>,
    id: u8,
) -> WResult<ffs2_core::btree::TreeRoot> {
    root.ok_or_else(|| WriteError::Corrupt(format!("missing tree {id} root")))
}

fn adjust_meta(
    state: &mut State,
    blocks: &mut Vec<u64>,
    target: usize,
    stats: &mut CommitStats,
) -> WResult<()> {
    while blocks.len() < target {
        let b = state.alloc_meta_one()?;
        stats.meta_allocated += 1;
        blocks.push(b);
    }
    while blocks.len() > target {
        let b = blocks.pop().expect("nonempty");
        state.release_meta(b)?;
    }
    Ok(())
}

pub fn checksum_items(
    checksums: &BTreeMap<u64, u32>,
    backup_start: u64,
) -> WResult<Vec<Item>> {
    if checksums.is_empty() {
        return Ok(Vec::new());
    }
    let blocks: Vec<u64> = checksums.keys().copied().collect();
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < blocks.len() {
        let first = blocks[i];
        // Canonical windows start at their lowest set bit and therefore never
        // overlap.  The final window may extend past the backup reserve with
        // trailing bits clear; only set bits name data blocks.  Pinning the
        // final window to `backup_start - 16` overlapped the preceding window,
        // and a later left shift of a dense window chain could leave the
        // shared boundary block with no checksum entry at all.
        let start = if first < LOW_RESERVED_BLOCKS {
            LOW_RESERVED_BLOCKS
        } else {
            first
        };
        if start < LOW_RESERVED_BLOCKS || start >= backup_start {
            return Err(WriteError::Corrupt(
                "cannot place a packed checksum window".into(),
            ));
        }
        let mut crcs = [0u32; CHECKSUM_BLOCKS];
        let mut bitmap = 0u16;
        while i < blocks.len() {
            let b = blocks[i];
            if b < start || b >= start + CHECKSUM_BLOCKS as u64 {
                break;
            }
            if b >= backup_start {
                return Err(WriteError::Corrupt(
                    "checksum window covers the backup reserve".into(),
                ));
            }
            let bit = (b - start) as usize;
            crcs[bit] = checksums[&b];
            bitmap |= 1 << bit;
            i += 1;
        }
        if bitmap == 0 {
            return Err(WriteError::Corrupt("empty checksum window".into()));
        }
        let item = ChecksumItem::new(start, bitmap, crcs)?;
        let mut key = [0u8; ffs2_core::key::MAX_KEY_LEN];
        let kl = item.key(&mut key)?;
        let mut value = [0u8; CHECKSUM_BLOCKS * 4];
        item.encode_value(&mut value)?;
        out.push((key[..kl].to_vec(), value[..item.value_len()].to_vec()));
    }
    out.sort_by(|a, b| cmp_keys(TREE_CHECKSUM, &a.0, &b.0));
    Ok(out)
}

pub fn refcount_items(refs: &BTreeMap<u64, u32>) -> Vec<Item> {
    let mut out = Vec::new();
    let mut iter = refs.iter().peekable();
    while let Some((&start, &count)) = iter.next() {
        let mut len = 1u64;
        while let Some(&(&next, &next_count)) = iter.peek() {
            if next == start + len && next_count == count && len < u32::MAX as u64 {
                len += 1;
                iter.next();
            } else {
                break;
            }
        }
        let mut key = [0u8; ffs2_core::key::MAX_KEY_LEN];
        let kl = make_refcount_key(start, len as u32, &mut key).expect("refcount key");
        let rc = Refcount::new(start, len as u32, count).expect("refcount value");
        let mut value = [0u8; ffs2_core::refcount::REFCOUNT_VALUE_SIZE];
        rc.encode_value(&mut value);
        out.push((key[..kl].to_vec(), value.to_vec()));
    }
    out
}

/// Number of bytes in a block, retained here so callers can compute a
/// conservative metadata budget.
pub fn block_bytes() -> u64 {
    BLOCK_SIZE as u64
}
