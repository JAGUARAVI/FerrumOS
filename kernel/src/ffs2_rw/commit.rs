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
use core::sync::atomic::{AtomicU64, Ordering};

use ffs2_core::block::{BlockDevice, BLOCK_SIZE};
use ffs2_core::checksum::{ChecksumItem, CHECKSUM_BLOCKS};
use ffs2_core::key::{
    cmp_keys, make_refcount_key, make_root_key, REQUIRED_TREES, TREE_CHECKSUM, TREE_DIRECTORY,
    TREE_EXTENT, TREE_FREE, TREE_INODE, TREE_REFCOUNT, TREE_ROOT, TREE_SNAPSHOT, TREE_XATTR,
};
use ffs2_core::refcount::Refcount;
use ffs2_core::root::RootEntry;
use ffs2_core::superblock::{FLAG_CLEAN, LOW_RESERVED_BLOCKS};

use super::free_map::FreeSpaceMap;
use super::ring;
use super::state::{StateOps, Writer};
use super::tree::{self, Change, Item};
use super::{crash_point, CrashStage, WError, WResult};

/// A commit that takes this long is reported once on the serial console (and
/// counted).  The hot path must not print a line per commit: at 115200 baud a
/// single `ffs2: commit ...` line costs ~7 ms of the very latency it reports.
pub const SLOW_COMMIT_MS: u64 = 250;

/// Per-boot commit telemetry.  Read by diagnostics and by the write-path
/// benchmark; no per-commit console output.
pub static COMMIT_COUNT: AtomicU64 = AtomicU64::new(0);
pub static COMMIT_TOTAL_MS: AtomicU64 = AtomicU64::new(0);
pub static COMMIT_MAX_MS: AtomicU64 = AtomicU64::new(0);
pub static SLOW_COMMIT_COUNT: AtomicU64 = AtomicU64::new(0);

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
    if state.dirty_count() == 0 && state.pending_free.is_empty() {
        return Ok(CommitStats {
            generation: state.sb.generation,
            sequence: state.sb.sequence,
            slot: (state.sb.sequence % 4) as usize,
            free_blocks: state.live_free(),
            ..Default::default()
        });
    }
    let started = crate::pit::tsc();
    state.validate_light()?;
    if state.live_free() == 0 {
        return Err(WError::NoSpace);
    }
    let generation = state.commit_generation()?;
    let seed = state.seed();
    if state.final_free().range_count() > super::MAX_FREE_RANGES {
        return Err(WError::NoSpace);
    }
    let mut stats = CommitStats {
        generation,
        free_blocks: 0,
        ..Default::default()
    };

    // 1. Data barrier.
    crash_point(CrashStage::PreData, generation, state.sb.sequence);
    dev.flush().map_err(|_| WError::Io)?;
    crash_point(CrashStage::PostDataFlush, generation, state.sb.sequence);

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
        let mut ops = StateOps {
            state,
            allocated: 0,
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

    // 3. Xattr tree (tree 4) is optional. A first xattr builds it from the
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
                items.sort_by(|a, b| cmp_keys(TREE_XATTR, &a.0, &b.0));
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

    // 4. Snapshot tree (tree 8) is path-copied like the other live trees.  The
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
                items.sort_by(|a, b| cmp_keys(TREE_SNAPSHOT, &a.0, &b.0));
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

    // 4. Free the old nodes of every tree rebuilt from scratch.
    for id in [TREE_CHECKSUM, TREE_FREE, TREE_REFCOUNT, TREE_ROOT] {
        let blocks = state.tree_blocks.get(&id).cloned().unwrap_or_default();
        for b in blocks {
            state.free_meta(b)?;
        }
    }

    // 4. Rebuild the packed checksum tree from the live data checksums.
    let cs_items = checksum_items(&state.checksums, state.backup_start())?;
    let cs_nodes = tree::required_nodes(&cs_items)?;
    let cs_blocks = state.alloc_meta(cs_nodes as u64)?;
    stats.meta_allocated += cs_nodes as u64;
    let cs_root = tree::build_tree(dev, TREE_CHECKSUM, &cs_items, &cs_blocks, generation, seed)?;

    // 5. Reserve the single root-tree node before the free tree.
    let root_block = state.alloc_meta_one()?;
    stats.meta_allocated += 1;

    // 6. Reserve refcount-tree and free-tree nodes as one coupled fixed point.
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
        let ref_again = tree::required_nodes(&refcount_items(&state.refs))?;
        let free_again = tree::required_nodes(&state.final_free().items())?;
        if ref_again == ref_blocks.len() && free_again == free_blocks_vec.len() {
            converged = true;
            break;
        }
    }
    if !converged {
        return Err(WError::Corrupt);
    }
    let free_items = state.final_free().items();
    let ref_items = refcount_items(&state.refs);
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
    root_entries.sort_by(|a, b| cmp_keys(TREE_ROOT, &a.0, &b.0));
    let new_root = tree::build_tree(
        dev,
        TREE_ROOT,
        &root_entries,
        &[root_block],
        generation,
        seed,
    )?;

    // 8. Metadata barrier, then publish the next superblock generation.
    dev.flush().map_err(|_| WError::Io)?;
    crash_point(CrashStage::PostMetaFlush, generation, state.sb.sequence);
    let mut sb = state.sb;
    sb.generation = generation;
    sb.sequence = sb.sequence.wrapping_add(1);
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
    let slot = ring::commit_superblock(dev, &sb)?;
    stats.sequence = sb.sequence;
    stats.slot = slot;

    // 9. The commit is durable.  Discard is a hint and never fatal.
    let freed_ranges: Vec<(u64, u64)> = state.pending_free.iter().collect();
    for (start, len) in &freed_ranges {
        let _ = dev.discard(*start, *len);
        stats.freed_blocks += *len;
    }

    // 10. Publish the in-memory state.
    state.sb = sb;
    state.roots.free = free_root;
    state.roots.refcount = ref_root;
    state.roots.checksum = cs_root;
    state.root = new_root;
    state.tree_blocks.insert(TREE_CHECKSUM, cs_blocks);
    state.tree_blocks.insert(TREE_FREE, free_blocks_vec);
    state.tree_blocks.insert(TREE_REFCOUNT, ref_blocks);
    state.tree_blocks.insert(TREE_ROOT, alloc::vec![new_root.block]);
    state.free.merge(&state.pending_free);
    state.pending_free = FreeSpaceMap::new();
    state.clear_dirty();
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

fn adjust_meta(
    state: &mut Writer,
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
        let b = blocks.pop().ok_or(WError::Corrupt)?;
        state.release_meta(b)?;
    }
    Ok(())
}

pub fn checksum_items(
    checksums: &alloc::collections::BTreeMap<u64, u32>,
    backup_start: u64,
) -> WResult<Vec<Item>> {
    let blocks: Vec<u64> = checksums.keys().copied().collect();
    if blocks.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < blocks.len() {
        let first = blocks[i];
        let start = if first < LOW_RESERVED_BLOCKS {
            LOW_RESERVED_BLOCKS
        } else if first
            .checked_add(CHECKSUM_BLOCKS as u64)
            .map(|e| e > backup_start)
            .unwrap_or(true)
        {
            backup_start - CHECKSUM_BLOCKS as u64
        } else {
            first
        };
        if start < LOW_RESERVED_BLOCKS || start + CHECKSUM_BLOCKS as u64 > backup_start {
            return Err(WError::Corrupt);
        }
        let mut crcs = [0u32; CHECKSUM_BLOCKS];
        let mut bitmap = 0u16;
        while i < blocks.len() {
            let b = blocks[i];
            if b < start || b >= start + CHECKSUM_BLOCKS as u64 {
                break;
            }
            let bit = (b - start) as usize;
            crcs[bit] = checksums[&b];
            bitmap |= 1 << bit;
            i += 1;
        }
        if bitmap == 0 {
            return Err(WError::Corrupt);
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

pub fn refcount_items(refs: &alloc::collections::BTreeMap<u64, u32>) -> Vec<Item> {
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
        let kl = match make_refcount_key(start, len as u32, &mut key) {
            Ok(n) => n,
            Err(_) => continue,
        };
        let rc = match Refcount::new(start, len as u32, count) {
            Ok(r) => r,
            Err(_) => continue,
        };
        let mut value = [0u8; ffs2_core::refcount::REFCOUNT_VALUE_SIZE];
        rc.encode_value(&mut value);
        out.push((key[..kl].to_vec(), value.to_vec()));
    }
    out
}

pub fn block_bytes() -> u64 {
    BLOCK_SIZE as u64
}
