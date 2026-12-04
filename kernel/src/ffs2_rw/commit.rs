//! FFS2 commit: data barrier, COW metadata, derived-tree rebuild, superblock
//! publication.
//!
//! Ordering contract (each `dev.flush` is a durability barrier):
//! 1. data blocks were written by the operation; flush them;
//! 2. write every new metadata node bottom-up; flush them;
//! 3. write the next primary superblock slot and its backup; flush.
//!
//! Old blocks are placed in `pending_free` when they become unreachable from
//! the new roots.  They are encoded into the new free tree by this commit but
//! are not allocatable until the commit barrier has returned.

use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use ffs2_core::block::{BlockDevice, BLOCK_SIZE};
use ffs2_core::checksum::{ChecksumItem, CHECKSUM_BLOCKS};
use ffs2_core::key::{
    cmp_keys, make_refcount_key, make_root_key, REQUIRED_TREES, TREE_CHECKSUM, TREE_DIRECTORY,
    TREE_EXTENT, TREE_FREE, TREE_INODE, TREE_QUOTA, TREE_REFCOUNT, TREE_ROOT, TREE_SNAPSHOT,
    TREE_XATTR,
};
use ffs2_core::refcount::Refcount;
use ffs2_core::root::RootEntry;
use ffs2_core::superblock::{FLAG_CLEAN, LOW_RESERVED_BLOCKS};

use super::free_map::FreeSpaceMap;
use super::ref_runs::RefcountRuns;
use super::ring;
use super::state::{StateOps, Writer};
use super::tree::{self, Change, Item};
use super::{crash_point, CrashStage, WError, WResult};

/// A commit that takes this long is reported once on the serial console (and
/// counted).  The hot path must not print a line per commit: at 115200 baud a
/// single `ffs2: commit ...` line costs ~7 ms of the very latency it reports.
pub const SLOW_COMMIT_MS: u64 = 250;

/// Last high-level commit step, so a failed commit names the phase that
/// rejected the transaction instead of only "Corrupt".
pub static COMMIT_STEP: AtomicU32 = AtomicU32::new(0);
pub static COMMIT_ITER: AtomicU32 = AtomicU32::new(0);
pub static CHECKSUM_SITE: AtomicU32 = AtomicU32::new(0);

pub fn commit_step() -> u32 { COMMIT_STEP.load(Ordering::Relaxed) }
pub fn commit_iter() -> u32 { COMMIT_ITER.load(Ordering::Relaxed) }
pub fn checksum_site() -> u32 { CHECKSUM_SITE.load(Ordering::Relaxed) }

/// Per-boot commit telemetry.  Read by diagnostics and by the write-path
/// benchmark; no per-commit console output.
pub static COMMIT_COUNT: AtomicU64 = AtomicU64::new(0);
pub static COMMIT_TOTAL_MS: AtomicU64 = AtomicU64::new(0);
pub static COMMIT_MAX_MS: AtomicU64 = AtomicU64::new(0);
pub static SLOW_COMMIT_COUNT: AtomicU64 = AtomicU64::new(0);
/// Last commit's shape: newly allocated metadata blocks, deferred-free set
/// size and generation.  The write-path benchmark reads these through
/// `ffs2stat` so a commit can be compared by shape, not only by wall time.
pub static LAST_META_ALLOCATED: AtomicU64 = AtomicU64::new(0);
pub static LAST_FREED_BLOCKS: AtomicU64 = AtomicU64::new(0);
pub static LAST_GENERATION: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Debug, Default)]
pub struct CommitStats {
    pub generation: u64,
    pub sequence: u64,
    pub slot: usize,
    pub meta_allocated: u64,
    pub freed_blocks: u64,
    pub free_blocks: u64,
    pub latency_ms: u64,
}

pub fn commit<D: BlockDevice>(dev: &mut D, state: &mut Writer) -> WResult<CommitStats> {
    commit_with(dev, state, true)
}

/// Group commit: write the transaction's metadata nodes and update the
/// in-memory roots without flushing or publishing a superblock.
///
/// A sequence of these is followed by one [`commit`], which flushes the data
/// and metadata written by every group commit and publishes the final
/// generation.  A crash before that durable commit leaves the previous
/// superblock intact; new data/metadata blocks may leak, but no published
/// pointer refers to them and freed blocks stay in `pending_free`, so the
/// allocator cannot hand them out.
pub fn commit_group<D: BlockDevice>(dev: &mut D, state: &mut Writer) -> WResult<CommitStats> {
    commit_with(dev, state, false)
}

fn commit_with<D: BlockDevice>(
    dev: &mut D,
    state: &mut Writer,
    durable: bool,
) -> WResult<CommitStats> {
    if state.dirty_count() == 0 && state.pending_free.is_empty() {
        if durable && state.needs_publish {
            return publish_pending(dev, state);
        }
        return Ok(CommitStats {
            generation: state.sb.generation,
            sequence: state.sb.sequence,
            slot: (state.sb.sequence % 4) as usize,
            free_blocks: state.live_free(),
            ..Default::default()
        });
    }

    let started = crate::pit::tsc();
    COMMIT_STEP.store(1, Ordering::Relaxed);
    if let Err(e) = state.validate_light() { return Err(e); }
    if state.live_free() == 0 {
        return Err(WError::NoSpace);
    }
    let generation = state.commit_generation()?;
    let seed = state.seed();
    COMMIT_STEP.store(2, Ordering::Relaxed);
    if state
        .free
        .merged_range_count(&state.pending_free)
        .map_err(|_| WError::Corrupt)?
        > super::MAX_FREE_RANGES
    {
        return Err(WError::NoSpace);
    }
    let mut stats = CommitStats {
        generation,
        free_blocks: 0,
        ..Default::default()
    };

    // 1. Data barrier.  A group commit keeps the data in the device queue and
    //    relies on the final durable commit's flush; the COW ordering rule
    //    only requires that data is durable before the superblock that names
    //    it, not before every intermediate metadata node.
    COMMIT_STEP.store(3, Ordering::Relaxed);
    crash_point(CrashStage::PreData, generation, state.sb.sequence);
    if durable {
        dev.flush().map_err(|_| WError::Io)?;
        crash_point(CrashStage::PostDataFlush, generation, state.sb.sequence);
    }

    // 2. Path-copy the three top trees.
    let inode_changes = state.inode_changes()?;
    let extent_changes = state.extent_changes()?;
    let dir_changes = state.dir_changes()?;
    for (id, changes, root) in [
        (TREE_INODE, inode_changes, state.roots.inode),
        (TREE_EXTENT, extent_changes, state.roots.extent),
        (TREE_DIRECTORY, dir_changes, state.roots.directory),
    ] {
        let mut sorted = changes;
        Writer::sort_changes(id, &mut sorted);
        if sorted.is_empty() {
            continue;
        }
        COMMIT_STEP.store(match id {
            TREE_INODE => 4,
            TREE_EXTENT => 5,
            TREE_DIRECTORY => 6,
            _ => 4,
        }, Ordering::Relaxed);
        let mut ops = StateOps {
            state,
            allocated: 0,
            new_nodes: Vec::new(),
            freed_nodes: Vec::new(),
        };
        let new_root = tree::apply_changes(dev, id, &root, &sorted, generation, seed, &mut ops)?;
        stats.meta_allocated += ops.allocated;
        drop(ops);
        match id {
            TREE_INODE => state.roots.inode = new_root,
            TREE_EXTENT => state.roots.extent = new_root,
            TREE_DIRECTORY => state.roots.directory = new_root,
            _ => return Err(WError::Corrupt),
        }
    }

    // 3. Xattr tree (tree 4) is optional.
    COMMIT_STEP.store(7, Ordering::Relaxed);
    // A first xattr builds it from the
    // whole in-memory item set; later changes path-copy it. Removing the last
    // xattr frees its nodes and drops the root entry.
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
        Writer::sort_changes(TREE_XATTR, &mut sorted);
        let new_root = match state.roots.xattr {
            Some(root) => {
                let mut ops = StateOps {
                    state,
                    allocated: 0,
                    new_nodes: Vec::new(),
                    freed_nodes: Vec::new(),
                };
                let new_root = tree::apply_changes(
                    dev,
                    TREE_XATTR,
                    &root,
                    &sorted,
                    generation,
                    seed,
                    &mut ops,
                )?;
                stats.meta_allocated += ops.allocated;
                new_root
            }
            None => {
                let mut items: Vec<Item> = Vec::new();
                for (key, value) in &state.xattrs {
                    items.push((key.key_bytes()?, value.clone()));
                }
                items.sort_unstable_by(|a, b| cmp_keys(TREE_XATTR, &a.0, &b.0));
                let nodes = tree::required_nodes(&items)?;
                let blocks = state.alloc_meta(nodes as u64)?;
                stats.meta_allocated += nodes as u64;
                tree::build_tree(dev, TREE_XATTR, &items, &blocks, generation, seed)?
            }
        };
        state.roots.xattr = Some(new_root);
        let mut blocks = Vec::new();
        tree::collect_node_blocks(
            dev,
            TREE_XATTR,
            &new_root,
            seed,
            state.backup_start(),
            generation,
            &mut blocks,
        )?;
        state.tree_blocks.insert(TREE_XATTR, blocks);
    }

    // 3b. Quota tree (tree 10) is optional and path-copied like xattrs.
    COMMIT_STEP.store(7, Ordering::Relaxed);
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
        Writer::sort_changes(TREE_QUOTA, &mut sorted);
        let new_root = match state.roots.quota {
            Some(root) => {
                let mut ops = StateOps {
                    state,
                    allocated: 0,
                    new_nodes: Vec::new(),
                    freed_nodes: Vec::new(),
                };
                let new_root = tree::apply_changes(
                    dev,
                    TREE_QUOTA,
                    &root,
                    &sorted,
                    generation,
                    seed,
                    &mut ops,
                )?;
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
        tree::collect_node_blocks(
            dev,
            TREE_QUOTA,
            &new_root,
            seed,
            state.backup_start(),
            generation,
            &mut blocks,
        )?;
        state.tree_blocks.insert(TREE_QUOTA, blocks);
    }

    // 4. Snapshot tree (tree 8) is path-copied like the other live trees.
    COMMIT_STEP.store(8, Ordering::Relaxed);
    // The
    // first snapshot builds the tree from the dirty record set.  When the last
    // record is deleted the tree and its root-tree entry are removed together
    // with the old nodes so an empty snapshot tree does not linger.
    let snapshot_changes = state.snapshot_changes()?;
    if state.snapshots.is_empty() && state.snapshot.is_some() {
        let blocks = state
            .tree_blocks
            .remove(&TREE_SNAPSHOT)
            .unwrap_or_default();
        for b in blocks {
            state.free_meta(b)?;
        }
        state.snapshot = None;
        state.roots.snapshot = None;
        state.dirty_snapshots.clear();
    } else if !snapshot_changes.is_empty() {
        let mut sorted = snapshot_changes;
        Writer::sort_changes(TREE_SNAPSHOT, &mut sorted);
        let new_root = match state.snapshot {
            Some(root) => {
                let mut ops = StateOps {
                    state,
                    allocated: 0,
                    new_nodes: Vec::new(),
                    freed_nodes: Vec::new(),
                };
                let new_root =
                    tree::apply_changes(dev, TREE_SNAPSHOT, &root, &sorted, generation, seed, &mut ops)?;
                stats.meta_allocated += ops.allocated;
                new_root
            }
            None => {
                let mut items: Vec<Item> = Vec::new();
                for change in &sorted {
                    match change {
                        Change::Put(k, v) => items.push((k.clone(), v.clone())),
                        Change::Del(_) => return Err(WError::Corrupt),
                    }
                }
                items.sort_unstable_by(|a, b| cmp_keys(TREE_SNAPSHOT, &a.0, &b.0));
                let nodes = tree::required_nodes(&items)?;
                let blocks = state.alloc_meta(nodes as u64)?;
                stats.meta_allocated += nodes as u64;
                tree::build_tree(dev, TREE_SNAPSHOT, &items, &blocks, generation, seed)?
            }
        };
        state.snapshot = Some(new_root);
        state.roots.snapshot = Some(new_root);
        let mut blocks = Vec::new();
        tree::collect_node_blocks(
            dev,
            TREE_SNAPSHOT,
            &new_root,
            seed,
            state.backup_start(),
            generation,
            &mut blocks,
        )?;
        state.tree_blocks.insert(TREE_SNAPSHOT, blocks);
    }

    // 4. Free the old nodes of every tree still rebuilt from scratch.
    COMMIT_STEP.store(9, Ordering::Relaxed);
    // The
    //    checksum tree is now path-copied, so its replaced nodes are freed by
    //    `apply_changes` (through `StateOps::free_node`) instead.
    for id in [TREE_FREE, TREE_REFCOUNT, TREE_ROOT] {
        let blocks = state.tree_blocks.get(&id).cloned().unwrap_or_default();
        for b in blocks {
            state.free_meta(b)?;
        }
    }

    // 4b. Recompute the packed checksum item list for the dirty windows, then
    COMMIT_STEP.store(10, Ordering::Relaxed);
    //     either path-copy only the leaves whose key/value changed or rebuild
    //     the tree from scratch for a large change.  A 1-byte write on a
    //     99k-block volume changes one checksum window out of ~6k; rebuilding
    //     the whole tree rewrote ~130 nodes (~520 KiB) and was the dominant
    //     commit cost.  A large delete (whole file or snapshot GC) instead
    //     takes the from-scratch path so the tree keeps its minimal shape.
    let mut cs_items: Option<Vec<Item>> = None;
    let mut cs_changes: Option<Vec<Change>> = None;
    if state.checksum_canonical {
        match local_checksum_update(state)? {
            Some(changes) => cs_changes = Some(changes),
            None => {
                cs_items = Some(checksum_items(&state.checksums, state.backup_start())?);
            }
        }
    } else {
        // The mounted checksum tree was not the canonical greedy packing.
        cs_items = Some(checksum_items(&state.checksums, state.backup_start())?);
    }
    let force_full = cs_items.is_some()
        || cs_changes
            .as_ref()
            .map(|c| c.len() > CS_MAX_PATHCOPY_CHANGES)
            .unwrap_or(false)
        || (state.published_checksums.len() <= CS_COLLAPSE_AT_ITEMS
            && state.roots.checksum.level > 0);
    let cs_root = if force_full {
        let items = match cs_items {
            Some(items) => items,
            // `local_checksum_update` already spliced the new canonical list
            // into `published_checksums`; take it without a clone.
            None => core::mem::take(&mut state.published_checksums),
        };
        if let Some(blocks) = state.tree_blocks.remove(&TREE_CHECKSUM) {
            for b in blocks {
                state.free_meta(b)?;
            }
        }
        let nodes = tree::required_nodes(&items)?;
        let blocks = state.alloc_meta(nodes as u64)?;
        stats.meta_allocated += nodes as u64;
        let root = tree::build_tree(dev, TREE_CHECKSUM, &items, &blocks, generation, seed)?;
        state.tree_blocks.insert(TREE_CHECKSUM, blocks);
        state.published_checksums = items;
        state.checksum_canonical = true;
        root
    } else {
        let changes = cs_changes.unwrap_or_default();
        if changes.is_empty() {
            state.roots.checksum
        } else {
            let old_root = state.roots.checksum;
            let mut ops = StateOps {
                state,
                allocated: 0,
                new_nodes: Vec::new(),
                freed_nodes: Vec::new(),
            };
            let root = tree::apply_changes(
                dev,
                TREE_CHECKSUM,
                &old_root,
                &changes,
                generation,
                seed,
                &mut ops,
            )?;
            stats.meta_allocated += ops.allocated;
            let new_nodes = core::mem::take(&mut ops.new_nodes);
            let freed_nodes = core::mem::take(&mut ops.freed_nodes);
            drop(ops);
            update_tree_blocks(state, TREE_CHECKSUM, &new_nodes, &freed_nodes);
            root
        }
    };
    state.roots.checksum = cs_root;

    // 5. Reserve the single root-tree node before the free tree.
    let root_block = state.alloc_meta_one()?;
    stats.meta_allocated += 1;

    // 6. Reserve refcount-tree and free-tree nodes as one coupled fixed point.
    //    Each derived item list is rebuilt at most once per mutation revision
    //    and then reused for both the node count and `build_tree`; the old
    //    loop walked `refs` and cloned the merged free map two or three times
    //    per iteration, and ran an extra post-loop pass.
    let mut ref_blocks: Vec<u64> = Vec::new();
    let mut free_blocks_vec: Vec<u64> = Vec::new();
    COMMIT_STEP.store(11, Ordering::Relaxed);
    let mut ref_items: Option<Vec<Item>> = None;
    let mut ref_items_rev = u64::MAX;
    let mut ref_nodes = 0usize;
    let mut free_items: Option<Vec<Item>> = None;
    let mut free_items_rev = u64::MAX;
    let mut free_nodes = 0usize;
    let mut converged = false;
    for iter in 0..64 {
        COMMIT_ITER.store(iter, Ordering::Relaxed);
        if iter >= 60 {
            crate::kprintln!(
                "ffs2: fixpoint iter={} ref={}/{} items={} free={}/{} items={}",
                iter,
                ref_nodes,
                ref_blocks.len(),
                ref_items.as_ref().map(|v| v.len()).unwrap_or(0),
                free_nodes,
                free_blocks_vec.len(),
                free_items.as_ref().map(|v| v.len()).unwrap_or(0)
            );
        }
        if ref_items_rev != state.refs_rev {
            let items = refcount_items(&state.ref_runs)?;
            ref_nodes = tree::required_nodes(&items)?;
            ref_items = Some(items);
            ref_items_rev = state.refs_rev;
        }
        if ref_nodes != ref_blocks.len() {
            adjust_meta(state, &mut ref_blocks, ref_nodes, &mut stats)?;
            continue;
        }
        if free_items_rev != state.free_rev {
            let items = state
                .free
                .merged_items(&state.pending_free)
                .map_err(|_| WError::Corrupt)?;
            free_nodes = tree::required_nodes(&items)?;
            free_items = Some(items);
            free_items_rev = state.free_rev;
        }
        if free_nodes != free_blocks_vec.len() {
            adjust_meta(state, &mut free_blocks_vec, free_nodes, &mut stats)?;
            continue;
        }
        // Both caches were rebuilt after the last mutation that touched them
        // and both counts match their reservations: this is the same fixed
        // point the previous double re-check established.
        converged = true;
        break;
    }
    if !converged {
        return Err(WError::Corrupt);
    }
    let free_items = free_items.ok_or(WError::Corrupt)?;
    let ref_items = ref_items.ok_or(WError::Corrupt)?;
    if tree::required_nodes(&free_items)? != free_blocks_vec.len()
        || tree::required_nodes(&ref_items)? != ref_blocks.len()
    {
        return Err(WError::Corrupt);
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

    // 7. Rebuild the root tree with every tree's new root/generation.
    COMMIT_STEP.store(12, Ordering::Relaxed);
    let mut root_entries: Vec<Item> = Vec::new();
    for id in REQUIRED_TREES {
        let root = state.roots.get(id).ok_or(WError::Corrupt)?;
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
    if let Some(snapshot) = state.snapshot {
        let mut key = [0u8; ffs2_core::key::MAX_KEY_LEN];
        let kl = make_root_key(TREE_SNAPSHOT, &mut key)?;
        let mut value = [0u8; ffs2_core::root::ROOT_VALUE_SIZE];
        RootEntry {
            root: snapshot.block,
            generation: snapshot.generation,
        }
        .encode(&mut value);
        root_entries.push((key[..kl].to_vec(), value.to_vec()));
    }
    root_entries.sort_unstable_by(|a, b| cmp_keys(TREE_ROOT, &a.0, &b.0));
    let new_root = tree::build_tree(
        dev,
        TREE_ROOT,
        &root_entries,
        &[root_block],
        generation,
        seed,
    )?;

    // 8. Metadata barrier, then publish the next superblock generation (or,
    //    for a group commit, retain the new generation in memory only).
    COMMIT_STEP.store(13, Ordering::Relaxed);
    let mut sb = state.sb;
    sb.generation = generation;
    // The oldest generation a retained snapshot can still name.  Reclamation
    // uses the exact pin walk, but publishing an honest floor keeps the
    // superblock compatible with the format's generation-pinning contract.
    sb.oldest_live_gen = state
        .snapshots
        .values()
        .map(|r| r.generation)
        .min()
        .unwrap_or(generation);
    sb.root_tree = new_root.block;
    sb.flags = FLAG_CLEAN;
    if durable {
        dev.flush().map_err(|_| WError::Io)?;
        crash_point(CrashStage::PostMetaFlush, generation, state.sb.sequence);
        sb.sequence = sb.sequence.wrapping_add(1);
        let slot = ring::commit_superblock(dev, &sb)?;
        stats.sequence = sb.sequence;
        stats.slot = slot;
    } else {
        stats.sequence = sb.sequence;
        stats.slot = (sb.sequence % 4) as usize;
    }

    // 9. A durable commit may discard the blocks it just freed.  A group
    //    commit must not: the old superblock still names them and could be
    //    the recovery target after a crash.  They stay in `pending_free` and
    //    are not allocatable until the durable merge below.
    if durable {
        let freed_ranges: Vec<(u64, u64)> = state.pending_free.iter().collect();
        for (start, len) in &freed_ranges {
            let _ = dev.discard(*start, *len);
            stats.freed_blocks += *len;
        }
    }

    // 10. Publish the in-memory state.
    state.sb = sb;
    state.roots.free = free_root;
    state.roots.refcount = ref_root;
    state.roots.checksum = cs_root;
    state.root = new_root;
    state.tree_blocks.insert(TREE_FREE, free_blocks_vec);
    state.tree_blocks.insert(TREE_REFCOUNT, ref_blocks);
    state.tree_blocks.insert(TREE_ROOT, alloc::vec![new_root.block]);
    if durable {
        state.free.merge(&state.pending_free);
        state.pending_free = FreeSpaceMap::new();
        state.needs_publish = false;
    } else {
        // Blocks freed by a group commit stay unavailable until the durable
        // superblock is published.  `pending_free` already participates in
        // the free-tree item list above, so the on-disk (unpublished) tree is
        // accurate without letting the allocator reuse live old blocks.
        state.needs_publish = true;
    }
    state.clear_dirty();
    COMMIT_STEP.store(14, Ordering::Relaxed);
    if let Err(e) = state.validate_light() { return Err(e); }
    stats.free_blocks = state.live_free();
    stats.latency_ms = if crate::pit::tsc_hz() > 0 {
        crate::pit::tsc()
            .wrapping_sub(started)
            .saturating_mul(1000)
            / crate::pit::tsc_hz()
    } else {
        0
    };
    COMMIT_COUNT.fetch_add(1, Ordering::Relaxed);
    COMMIT_TOTAL_MS.fetch_add(stats.latency_ms, Ordering::Relaxed);
    COMMIT_MAX_MS.fetch_max(stats.latency_ms, Ordering::Relaxed);
    LAST_META_ALLOCATED.store(stats.meta_allocated, Ordering::Relaxed);
    LAST_FREED_BLOCKS.store(stats.freed_blocks, Ordering::Relaxed);
    LAST_GENERATION.store(stats.generation, Ordering::Relaxed);
    if stats.latency_ms >= SLOW_COMMIT_MS {
        // A slow commit is a stall worth reporting, but a desktop workload
        // (Firefox profile writes) can produce hundreds in a row.  Log the
        // first few and then a bounded sample; the counters above remain the
        // authoritative per-commit record and the `ffs2stat` surface.
        let n = SLOW_COMMIT_COUNT.fetch_add(1, Ordering::Relaxed) + 1;
        if n <= 3 || n % 64 == 0 {
            crate::kprintln!(
                "ffs2: slow commit gen={} seq={} +meta={} -freed={} free={} ms={} n={}",
                stats.generation,
                stats.sequence,
                stats.meta_allocated,
                stats.freed_blocks,
                stats.free_blocks,
                stats.latency_ms,
                n
            );
        }
    }
    Ok(stats)
}

/// Publish a generation that was built entirely by group commits.
///
/// No tree changes remain, so this only has to flush the data and metadata
/// nodes written since the last durable superblock, write the next primary
/// and backup slots, and merge the deferred free set into the allocator.
fn publish_pending<D: BlockDevice>(
    dev: &mut D,
    state: &mut Writer,
) -> WResult<CommitStats> {
    let started = crate::pit::tsc();
    COMMIT_STEP.store(13, Ordering::Relaxed);
    dev.flush().map_err(|_| WError::Io)?;
    let mut sb = state.sb;
    sb.sequence = sb.sequence.wrapping_add(1);
    sb.oldest_live_gen = state
        .snapshots
        .values()
        .map(|r| r.generation)
        .min()
        .unwrap_or(sb.generation);
    sb.root_tree = state.root.block;
    sb.flags = FLAG_CLEAN;
    let slot = ring::commit_superblock(dev, &sb)?;
    let mut stats = CommitStats {
        generation: sb.generation,
        sequence: sb.sequence,
        slot,
        free_blocks: 0,
        ..Default::default()
    };
    let freed_ranges: Vec<(u64, u64)> = state.pending_free.iter().collect();
    for (start, len) in &freed_ranges {
        let _ = dev.discard(*start, *len);
        stats.freed_blocks += *len;
    }
    state.sb = sb;
    state.free.merge(&state.pending_free);
    state.pending_free = FreeSpaceMap::new();
    state.needs_publish = false;
    state.clear_dirty();
    COMMIT_STEP.store(14, Ordering::Relaxed);
    state.validate_light()?;
    stats.free_blocks = state.live_free();
    stats.latency_ms = if crate::pit::tsc_hz() > 0 {
        crate::pit::tsc()
            .wrapping_sub(started)
            .saturating_mul(1000)
            / crate::pit::tsc_hz()
    } else {
        0
    };
    COMMIT_COUNT.fetch_add(1, Ordering::Relaxed);
    COMMIT_TOTAL_MS.fetch_add(stats.latency_ms, Ordering::Relaxed);
    COMMIT_MAX_MS.fetch_max(stats.latency_ms, Ordering::Relaxed);
    LAST_META_ALLOCATED.store(0, Ordering::Relaxed);
    LAST_FREED_BLOCKS.store(stats.freed_blocks, Ordering::Relaxed);
    LAST_GENERATION.store(stats.generation, Ordering::Relaxed);
    if stats.latency_ms >= SLOW_COMMIT_MS {
        let n = SLOW_COMMIT_COUNT.fetch_add(1, Ordering::Relaxed) + 1;
        if n <= 3 || n % 64 == 0 {
            crate::kprintln!(
                "ffs2: slow publish gen={} seq={} -freed={} free={} ms={} n={}",
                stats.generation,
                stats.sequence,
                stats.freed_blocks,
                stats.free_blocks,
                stats.latency_ms,
                n
            );
        }
    }
    Ok(stats)
}

fn adjust_meta(
    state: &mut Writer,
    blocks: &mut Vec<u64>,
    target: usize,
    stats: &mut CommitStats,
) -> WResult<()> {
    while blocks.len() < target {
        // Reserve the delta as one contiguous run.  One-by-one BestFit
        // allocations consumed singleton free extents, which changed the
        // free-tree item count and made the coupled fixed point flip between
        // one and three nodes forever on a profile-fragmented volume.
        let need = target - blocks.len();
        let got = state.alloc_meta(need as u64)?;
        stats.meta_allocated += got.len() as u64;
        blocks.extend(got);
    }
    while blocks.len() > target {
        let extra = blocks.len() - target;
        let start = blocks.len() - extra;
        for b in blocks[start..].iter().copied() {
            state.release_meta(b)?;
        }
        blocks.truncate(start);
    }
    Ok(())
}

/// Keep the cached live-node list of a path-copied derived tree accurate.
/// Replaced nodes are dropped from the live list (a snapshot-pinned one stays
/// allocated but is no longer part of this tree), and newly written nodes are
/// appended.
fn update_tree_blocks(state: &mut Writer, id: u8, new_nodes: &[u64], freed: &[u64]) {
    let Some(list) = state.tree_blocks.get_mut(&id) else {
        return;
    };
    if !freed.is_empty() {
        list.retain(|b| !freed.contains(b));
    }
    list.extend_from_slice(new_nodes);
}

/// Diff two canonical, `cmp_keys`-sorted item lists into a minimal change set.
/// Equal keys with equal values produce no change, so an unchanged checksum
/// window never rewrites its leaf.
fn item_changes(tree_id: u8, old: &[Item], new: &[Item]) -> Vec<Change> {
    let mut out = Vec::new();
    let (mut i, mut j) = (0usize, 0usize);
    while i < old.len() && j < new.len() {
        match cmp_keys(tree_id, &old[i].0, &new[j].0) {
            core::cmp::Ordering::Less => {
                out.push(Change::Del(old[i].0.clone()));
                i += 1;
            }
            core::cmp::Ordering::Greater => {
                out.push(Change::Put(new[j].0.clone(), new[j].1.clone()));
                j += 1;
            }
            core::cmp::Ordering::Equal => {
                if old[i].1 != new[j].1 {
                    out.push(Change::Put(new[j].0.clone(), new[j].1.clone()));
                }
                i += 1;
                j += 1;
            }
        }
    }
    while i < old.len() {
        out.push(Change::Del(old[i].0.clone()));
        i += 1;
    }
    while j < new.len() {
        out.push(Change::Put(new[j].0.clone(), new[j].1.clone()));
        j += 1;
    }
    out
}

pub fn checksum_items(
    checksums: &alloc::collections::BTreeMap<u64, u32>,
    backup_start: u64,
) -> WResult<Vec<Item>> {
    // Direct iteration over the sorted map: the old version first copied all
    // ~99k keys into a `Vec<u64>` and then re-looked every block up with
    // `checksums[&b]` (an O(log n) tree walk per block).
    checksum_windows(checksums.iter(), backup_start)
}

/// Pack a sorted `(physical, crc)` stream into canonical checksum windows.
/// `checksum_items` uses the whole map; the incremental commit path feeds a
/// bounded `range(lo..hi)`.
fn checksum_windows<'a, I>(iter: I, backup_start: u64) -> WResult<Vec<Item>>
where
    I: Iterator<Item = (&'a u64, &'a u32)>,
{
    let mut out = Vec::new();
    let mut iter = iter.peekable();
    while let Some((&first, &first_crc)) = iter.next() {
        // Canonical windows start at their lowest set bit and therefore never
        // overlap.  The final window may extend past the backup reserve with
        // trailing bits clear; only set bits name data blocks.  Pinning the
        // final window to `backup_start - 16` instead overlapped the previous
        // window, and a later left shift of a dense window chain could then
        // leave the shared boundary block with no checksum entry at all.
        let start = if first < LOW_RESERVED_BLOCKS {
            LOW_RESERVED_BLOCKS
        } else {
            first
        };
        if start < LOW_RESERVED_BLOCKS || start >= backup_start {
            CHECKSUM_SITE.store(1, Ordering::Relaxed);
            return Err(WError::Corrupt);
        }
        let mut crcs = [0u32; CHECKSUM_BLOCKS];
        let mut bitmap = 0u16;
        if first < start || first >= start + CHECKSUM_BLOCKS as u64 {
            CHECKSUM_SITE.store(2, Ordering::Relaxed);
            return Err(WError::Corrupt);
        }
        let bit = (first - start) as usize;
        crcs[bit] = first_crc;
        bitmap |= 1 << bit;
        while let Some(&(&b, &crc)) = iter.peek() {
            if b < start {
                CHECKSUM_SITE.store(3, Ordering::Relaxed);
                return Err(WError::Corrupt);
            }
            if b >= start + CHECKSUM_BLOCKS as u64 {
                break;
            }
            if b >= backup_start {
                CHECKSUM_SITE.store(5, Ordering::Relaxed);
                return Err(WError::Corrupt);
            }
            let bit = (b - start) as usize;
            crcs[bit] = crc;
            bitmap |= 1 << bit;
            iter.next();
        }
        if bitmap == 0 {
            CHECKSUM_SITE.store(4, Ordering::Relaxed);
            return Err(WError::Corrupt);
        }
        let item = ChecksumItem::new(start, bitmap, crcs)?;
        let mut key = [0u8; ffs2_core::key::MAX_KEY_LEN];
        let kl = item.key(&mut key)?;
        let mut value = [0u8; CHECKSUM_BLOCKS * 4];
        item.encode_value(&mut value)?;
        out.push((key[..kl].to_vec(), value[..item.value_len()].to_vec()));
    }
    // Keys are emitted in ascending physical order, which is the canonical
    // checksum-tree key order; no second sort is needed.
    Ok(out)
}

/// Start block encoded in a checksum-tree item key.
fn checksum_item_start(key: &[u8]) -> WResult<u64> {
    Ok(ffs2_core::key::decode_checksum_key(key)?.0)
}

/// Number of dirty checksum blocks that still uses the local path.  Beyond
/// this (a whole-file truncate or snapshot GC) a full canonical rebuild is
/// both simpler and cheaper than tracking hundreds of separate clusters.
const CS_LOCAL_MAX_DIRTY: usize = 512;
const CS_LOCAL_MAX_CLUSTERS: usize = 32;
/// Above this many Del/Put changes a from-scratch canonical build is cheaper
/// than path-copying (and guarantees the minimal tree shape; a path-copied
/// tree can keep an internal level after most of its leaves were deleted).
const CS_MAX_PATHCOPY_CHANGES: usize = 64;
/// A near-empty tree should never stay taller than a single leaf.
const CS_COLLAPSE_AT_ITEMS: usize = 64;
/// Dirty blocks closer than this many blocks belong to one recompute cluster.
const CS_LOCAL_CLUSTER_GAP: u64 = 64;

/// First index whose checksum window starts at or after `block`.
fn first_index_ge(items: &[Item], block: u64) -> WResult<Option<usize>> {
    let mut left = 0usize;
    let mut right = items.len();
    while left < right {
        let mid = left + (right - left) / 2;
        if checksum_item_start(&items[mid].0)? < block {
            left = mid + 1;
        } else {
            right = mid;
        }
    }
    Ok(if left < items.len() { Some(left) } else { None })
}

/// First published window start at or after `block`.
fn first_start_ge(items: &[Item], block: u64) -> WResult<Option<u64>> {
    match first_index_ge(items, block)? {
        Some(i) => Ok(Some(checksum_item_start(&items[i].0)?)),
        None => Ok(None),
    }
}

/// Latest published window start at or before `block`.
fn last_start_le(items: &[Item], block: u64) -> WResult<Option<u64>> {
    let next = block.checked_add(1);
    let idx = match next {
        Some(n) => first_index_ge(items, n)?.unwrap_or(items.len()),
        None => items.len(),
    };
    if idx == 0 {
        return Ok(None);
    }
    Ok(Some(checksum_item_start(&items[idx - 1].0)?))
}

/// Recompute only the checksum windows touched by `state.dirty_checksums`.
///
/// A window `[start, start+16)` can only change if it contains a dirty block
/// or if a dirty block creates/shifts a window within 16 blocks.  Dirty blocks
/// are clustered; each cluster boundary is snapped to an existing published
/// window start, so the local packing is identical to the global packing:
/// a window starting before `lo` can never reach a block at or after `lo`.
/// The published item vector is spliced in place (no per-item clones) and the
/// returned changes are the minimal Del/Put set for `apply_changes`.
///
/// Returns `None` when the dirty set is too large or too scattered, in which
/// case the caller does the full canonical rebuild.
fn local_checksum_update(state: &mut Writer) -> WResult<Option<Vec<Change>>> {
    let dirty = &state.dirty_checksums;
    if dirty.is_empty() {
        return Ok(Some(Vec::new()));
    }
    if dirty.len() > CS_LOCAL_MAX_DIRTY {
        return Ok(None);
    }
    let backup_start = state.backup_start();

    // Cluster the dirty blocks.
    let mut clusters: Vec<(u64, u64)> = Vec::new();
    let mut iter = dirty.iter().copied().peekable();
    while let Some(b) = iter.next() {
        let mut hi = b;
        while let Some(&next) = iter.peek() {
            if next > hi.saturating_add(CS_LOCAL_CLUSTER_GAP) {
                break;
            }
            hi = next;
            iter.next();
        }
        clusters.push((b, hi));
        if clusters.len() > CS_LOCAL_MAX_CLUSTERS {
            return Ok(None);
        }
    }

    // Map each cluster to a safe [lo, hi) recompute interval snapped to
    // published window starts, then merge intervals that touch.  Published
    // starts can be sparse (large free runs), so two clusters that are far
    // apart in block numbers can still select overlapping published ranges.
    let mut ranges: Vec<(u64, u64)> = Vec::new();
    for &(cmin, cmax) in &clusters {
        // `lo`: the published window containing cmin, or the preceding one
        // when cmin falls in a gap.  Any window starting before `lo` ends at
        // or before it, so blocks at/after `lo` cannot belong to it.
        let lo = match last_start_le(&state.published_checksums, cmin)? {
            Some(s) => s,
            None => LOW_RESERVED_BLOCKS,
        };
        // `hi`: first published window start at or after cmax+32.  A window
        // created by the dirty block ends by cmax+16, so nothing at/after
        // `hi` can change.
        let want_hi = cmax.saturating_add(2 * CHECKSUM_BLOCKS as u64);
        let hi = match first_start_ge(&state.published_checksums, want_hi)? {
            Some(s) => s,
            None => backup_start,
        };
        if hi <= lo {
            return Ok(None);
        }
        match ranges.last_mut() {
            Some((_plo, phi)) if lo <= *phi => {
                *phi = (*phi).max(hi);
            }
            _ => ranges.push((lo, hi)),
        }
    }

    // Window starts are not 16-block aligned, so the repacked tail of a range
    // can extend past the next published window start and absorb its first
    // key(s).  Keep `hi` correct by extending it until the last recomputed
    // window ends at or before the next kept window start; when that crosses
    // a later cluster range, merge it and repack.  Without this, a dirty
    // block that shifts a window left leaves the next published window (and
    // its keys) in place: two overlapping windows, or a freed block whose
    // stale checksum entry survives.
    let mut i = 0usize;
    while i < ranges.len() {
        let lo = ranges[i].0;
        let mut hi = ranges[i].1;
        loop {
            let items = checksum_windows(state.checksums.range(lo..hi), backup_start)?;
            let tail_end = match items.last() {
                Some(last) => checksum_item_start(&last.0)?
                    .checked_add(CHECKSUM_BLOCKS as u64)
                    .ok_or(WError::Corrupt)?,
                None => break,
            };
            let next = match first_start_ge(&state.published_checksums, hi)? {
                Some(next) if tail_end > next => next,
                _ => break,
            };
            let after = match first_start_ge(&state.published_checksums, next + 1)? {
                Some(after) => after,
                None => backup_start,
            };
            // The next published start is strictly greater than `next`, so
            // `after > hi`; refuse to spin if that invariant ever breaks.
            if after <= hi {
                return Ok(None);
            }
            hi = after;
            while i + 1 < ranges.len() && ranges[i + 1].0 <= hi {
                hi = hi.max(ranges[i + 1].1);
                ranges.remove(i + 1);
            }
        }
        ranges[i].1 = hi;
        i += 1;
    }

    let mut changes: Vec<Change> = Vec::new();
    // Process from the end so earlier indices stay valid for the splice.
    for &(lo, hi) in ranges.iter().rev() {
        let a = first_index_ge(&state.published_checksums, lo)?.unwrap_or(0);
        let b = first_index_ge(&state.published_checksums, hi)?
            .unwrap_or(state.published_checksums.len());
        if a > b {
            return Ok(None);
        }
        let new_items = checksum_windows(state.checksums.range(lo..hi), backup_start)?;
        // A window produced here must not start before the boundary.
        if let Some(first) = new_items.first() {
            if checksum_item_start(&first.0)? < lo {
                return Ok(None);
            }
        }
        changes.extend(item_changes(
            TREE_CHECKSUM,
            &state.published_checksums[a..b],
            &new_items,
        ));
        state.published_checksums.splice(a..b, new_items);
    }
    changes.sort_unstable_by(|x, y| cmp_keys(TREE_CHECKSUM, x.key(), y.key()));
    Ok(Some(changes))
}

pub fn refcount_items(runs: &RefcountRuns) -> WResult<Vec<Item>> {
    let mut out = Vec::with_capacity(runs.run_count());
    for (start, len, count) in runs.runs() {
        let mut key = [0u8; ffs2_core::key::MAX_KEY_LEN];
        let kl = make_refcount_key(start, len, &mut key)?;
        let rc = Refcount::new(start, len, count)?;
        let mut value = [0u8; ffs2_core::refcount::REFCOUNT_VALUE_SIZE];
        rc.encode_value(&mut value);
        out.push((key[..kl].to_vec(), value.to_vec()));
    }
    Ok(out)
}

pub fn block_bytes() -> u64 {
    BLOCK_SIZE as u64
}
