//! Copy-on-write B-tree updates and exact-shape rebuilds.
//!
//! `apply_changes` path-copies only the nodes on the path to a changed leaf and
//! reuses every untouched subtree block. Old node blocks are handed to the
//! caller's `free` callback (which records them as deferred frees). New nodes
//! are allocated through the caller's `alloc` callback and written immediately;
//! they become reachable only when the superblock commit lands.
//!
//! `TreeShape` and `build_tree` rebuild a whole tree (used for the free,
//! refcount, checksum and root trees) from a sorted item list. The shape is
//! computed exactly before any block is reserved, so the number of metadata
//! blocks reserved equals the number of blocks written: there are no leaked
//! reservations.

use std::collections::HashSet;
use std::vec::Vec;

use ffs2_core::block::{read_block, write_block, Block, BlockDevice, BLOCK_SIZE};
use ffs2_core::error::{Error, Result};
use ffs2_core::key::{cmp_keys, MAX_KEY_LEN};
use ffs2_core::node::{
    encode_empty_node_seeded, NodeEncoder, NodeView, MAX_NODE_ITEMS, MAX_TREE_DEPTH,
    NODE_HEADER_SIZE,
};

use crate::error::{WResult, WriteError};

pub type Item = (Vec<u8>, Vec<u8>);

/// Allocator hooks used while path-copying. Implemented by the writer state.
pub trait TreeOps {
    fn alloc_node(&mut self) -> WResult<u64>;
    fn free_node(&mut self, block: u64) -> WResult<()>;
}

#[derive(Clone, Debug)]
pub enum Change {
    Put(Vec<u8>, Vec<u8>),
    Del(Vec<u8>),
}

impl Change {
    pub fn key(&self) -> &[u8] {
        match self {
            Change::Put(k, _) => k,
            Change::Del(k) => k,
        }
    }
}

fn fits(count: usize, bytes: usize, klen: usize, vlen: usize) -> bool {
    count < MAX_NODE_ITEMS
        && NODE_HEADER_SIZE + (count + 1) * 8 + bytes + klen + vlen <= BLOCK_SIZE
}

/// Greedy packing of entry indices into nodes. `entries` is `(key_len,
/// value_len)` in key order. Returns groups of indices; each group is non-empty
/// and fits one 4 KiB node. This is the single packing rule used by both the
/// shape calculator and the encoder, so node counts always agree.
fn pack_groups(entries: &[(usize, usize)]) -> Result<Vec<Vec<usize>>> {
    if entries.is_empty() {
        return Ok(Vec::new());
    }
    let mut groups = Vec::new();
    let mut cur: Vec<usize> = Vec::new();
    let mut bytes = 0usize;
    for (i, &(klen, vlen)) in entries.iter().enumerate() {
        if !fits(cur.len(), bytes, klen, vlen) {
            if cur.is_empty() {
                return Err(Error::NoSpace);
            }
            groups.push(core::mem::take(&mut cur));
            bytes = 0;
        }
        cur.push(i);
        bytes += klen + vlen;
    }
    if !cur.is_empty() {
        groups.push(cur);
    }
    Ok(groups)
}

pub struct TreeShape<'a> {
    _items: &'a [Item],
    /// Leaf groups of item indices.
    pub leaves: Vec<Vec<usize>>,
    /// Internal levels, bottom-up. Each entry is `(first item index, child
    /// index in the previous level)`.
    pub levels: Vec<Vec<Vec<(usize, usize)>>>,
}

impl<'a> TreeShape<'a> {
    pub fn new(items: &'a [Item]) -> Result<TreeShape<'a>> {
        if items.is_empty() {
            return Ok(TreeShape {
                _items: items,
                leaves: vec![Vec::new()],
                levels: Vec::new(),
            });
        }
        let sizes: Vec<(usize, usize)> = items.iter().map(|(k, v)| (k.len(), v.len())).collect();
        let groups = pack_groups(&sizes)?;
        let mut leaves = groups;
        if leaves.is_empty() {
            leaves.push(Vec::new());
        }
        let mut levels: Vec<Vec<Vec<(usize, usize)>>> = Vec::new();
        let mut prev_first: Vec<usize> = leaves
            .iter()
            .map(|g| if g.is_empty() { 0 } else { g[0] })
            .collect();
        let mut prev_count = leaves.len();
        while prev_count > 1 {
            if levels.len() + 1 > MAX_TREE_DEPTH as usize {
                return Err(Error::TreeTooDeep);
            }
            let entries: Vec<(usize, usize)> = (0..prev_count)
                .map(|i| (prev_first[i], i))
                .collect();
            let sizes: Vec<(usize, usize)> = entries
                .iter()
                .map(|&(first, _)| (items[first].0.len(), 8))
                .collect();
            let groups = pack_groups(&sizes)?;
            let mut level = Vec::new();
            let mut next_first = Vec::new();
            for g in groups {
                next_first.push(entries[g[0]].0);
                level.push(g.into_iter().map(|gi| entries[gi]).collect());
            }
            prev_count = level.len();
            prev_first = next_first;
            levels.push(level);
        }
        Ok(TreeShape {
            _items: items,
            leaves,
            levels,
        })
    }

    pub fn node_count(&self) -> usize {
        self.leaves.len() + self.levels.iter().map(|l| l.len()).sum::<usize>()
    }

    pub fn root_level(&self) -> u8 {
        self.levels.len() as u8
    }
}

fn encode_entries(
    buf: &mut Block,
    tree_id: u8,
    level: u8,
    generation: u64,
    entries: &[Item],
    seed: u32,
) -> Result<()> {
    let mut enc = NodeEncoder::new(
        buf,
        tree_id,
        level,
        generation,
        0,
        entries.len(),
        seed,
    )?;
    for (k, v) in entries {
        enc.push(k, v)?;
    }
    enc.finish()
}

/// Rebuild a whole tree using exactly `blocks.len()` node blocks. The caller
/// has already reserved and refcounted every block. Returns the new root.
pub fn build_tree<D: BlockDevice>(
    dev: &mut D,
    tree_id: u8,
    items: &[Item],
    blocks: &[u64],
    generation: u64,
    seed: u32,
) -> WResult<ffs2_core::btree::TreeRoot> {
    let shape = TreeShape::new(items)?;
    if shape.node_count() != blocks.len() {
        return Err(WriteError::Corrupt(format!(
            "tree {tree_id}: shape needs {} blocks, {} reserved",
            shape.node_count(),
            blocks.len()
        )));
    }
    let mut next = 0usize;
    let mut prev_blocks: Vec<u64> = Vec::with_capacity(shape.leaves.len());
    let mut buf: Block = [0u8; BLOCK_SIZE];
    for group in &shape.leaves {
        let block = blocks[next];
        next += 1;
        let entries: Vec<Item> = group.iter().map(|&i| items[i].clone()).collect();
        if entries.is_empty() {
            encode_empty_node_seeded(&mut buf, tree_id, 0, generation, 0, seed)?;
        } else {
            encode_entries(&mut buf, tree_id, 0, generation, &entries, seed)?;
        }
        write_block(dev, block, &buf)?;
        prev_blocks.push(block);
    }
    for (level_idx, level) in shape.levels.iter().enumerate() {
        let level_no = level_idx as u8 + 1;
        let mut cur_blocks = Vec::with_capacity(level.len());
        for node in level {
            let block = blocks[next];
            next += 1;
            let mut entries: Vec<Item> = Vec::with_capacity(node.len());
            for &(first, child) in node {
                let key = items[first].0.clone();
                let child_block = prev_blocks[child].to_le_bytes().to_vec();
                entries.push((key, child_block));
            }
            encode_entries(&mut buf, tree_id, level_no, generation, &entries, seed)?;
            write_block(dev, block, &buf)?;
            cur_blocks.push(block);
        }
        prev_blocks = cur_blocks;
    }
    let root = *prev_blocks
        .first()
        .ok_or_else(|| WriteError::Corrupt("empty rebuilt tree".into()))?;
    Ok(ffs2_core::btree::TreeRoot::new(
        root,
        shape.root_level(),
        generation,
    ))
}

pub fn required_nodes(items: &[Item]) -> WResult<usize> {
    Ok(TreeShape::new(items)?.node_count())
}

/// Collect every node block of a tree, root first. Used for refcount rebuilds
/// and for freeing a tree that is rebuilt wholesale.
pub fn collect_node_blocks<D: BlockDevice>(
    dev: &mut D,
    tree_id: u8,
    root: &ffs2_core::btree::TreeRoot,
    seed: u32,
    out: &mut Vec<u64>,
) -> Result<()> {
    let mut visited = HashSet::new();
    collect_rec(dev, tree_id, root.block, root.level, seed, &mut visited, out)
}

fn collect_rec<D: BlockDevice>(
    dev: &mut D,
    tree_id: u8,
    block: u64,
    level: u8,
    seed: u32,
    visited: &mut HashSet<u64>,
    out: &mut Vec<u64>,
) -> Result<()> {
    if !visited.insert(block) {
        return Err(Error::Corrupt("tree node visited twice"));
    }
    out.push(block);
    if level == 0 {
        return Ok(());
    }
    let mut buf: Block = [0u8; BLOCK_SIZE];
    read_block(dev, block, &mut buf)?;
    let node = NodeView::parse_seeded(&buf, tree_id, seed)?;
    if node.level() != level {
        return Err(Error::Corrupt("tree level mismatch"));
    }
    for i in 0..node.len() {
        collect_rec(
            dev,
            tree_id,
            node.child(i)?,
            level - 1,
            seed,
            visited,
            out,
        )?;
    }
    Ok(())
}

struct NodeData {
    level: u8,
    entries: Vec<Item>,
}

fn load_node<D: BlockDevice>(
    dev: &mut D,
    tree_id: u8,
    block: u64,
    seed: u32,
) -> WResult<NodeData> {
    let mut buf: Block = [0u8; BLOCK_SIZE];
    read_block(dev, block, &mut buf)?;
    let node = NodeView::parse_seeded(&buf, tree_id, seed)?;
    let level = node.level();
    let mut entries = Vec::with_capacity(node.len());
    for i in 0..node.len() {
        let (k, v) = node.item(i)?;
        entries.push((k.to_vec(), v.to_vec()));
    }
    Ok(NodeData { level, entries })
}

#[derive(Clone, Debug)]
struct BuiltNode {
    block: u64,
    first_key: Vec<u8>,
    level: u8,
}

fn write_new_node<D: BlockDevice>(
    dev: &mut D,
    tree_id: u8,
    level: u8,
    generation: u64,
    entries: &[Item],
    ops: &mut dyn TreeOps,
    seed: u32,
) -> WResult<BuiltNode> {
    let block = ops.alloc_node()?;
    let mut buf: Block = [0u8; BLOCK_SIZE];
    encode_entries(&mut buf, tree_id, level, generation, entries, seed)?;
    write_block(dev, block, &buf)?;
    Ok(BuiltNode {
        block,
        first_key: entries.first().map(|e| e.0.clone()).unwrap_or_default(),
        level,
    })
}

fn pack_leaf<D: BlockDevice>(
    dev: &mut D,
    tree_id: u8,
    generation: u64,
    items: &[Item],
    ops: &mut dyn TreeOps,
    seed: u32,
) -> WResult<Vec<BuiltNode>> {
    let sizes: Vec<(usize, usize)> = items.iter().map(|(k, v)| (k.len(), v.len())).collect();
    let groups = pack_groups(&sizes)?;
    let mut out = Vec::with_capacity(groups.len());
    for g in groups {
        let entries: Vec<Item> = g.iter().map(|&i| items[i].clone()).collect();
        out.push(write_new_node(
            dev, tree_id, 0, generation, &entries, ops, seed,
        )?);
    }
    Ok(out)
}

fn merge_leaf(old: &[Item], changes: &[Change], tree_id: u8) -> (Vec<Item>, bool) {
    let mut out: Vec<Item> = Vec::with_capacity(old.len() + changes.len());
    let mut changed = false;
    let mut j = 0usize;
    for (k, v) in old {
        while j < changes.len() && cmp_keys(tree_id, changes[j].key(), k) == core::cmp::Ordering::Less
        {
            match &changes[j] {
                Change::Put(nk, nv) => {
                    out.push((nk.clone(), nv.clone()));
                    changed = true;
                }
                Change::Del(_) => {}
            }
            j += 1;
        }
        if j < changes.len() && cmp_keys(tree_id, changes[j].key(), k) == core::cmp::Ordering::Equal
        {
            match &changes[j] {
                Change::Put(nk, nv) => {
                    if nv.as_slice() != v.as_slice() {
                        changed = true;
                    }
                    out.push((nk.clone(), nv.clone()));
                }
                Change::Del(_) => {
                    changed = true;
                }
            }
            j += 1;
        } else {
            out.push((k.clone(), v.clone()));
        }
    }
    while j < changes.len() {
        match &changes[j] {
            Change::Put(nk, nv) => {
                out.push((nk.clone(), nv.clone()));
                changed = true;
            }
            Change::Del(_) => {}
        }
        j += 1;
    }
    (out, changed)
}

fn pack_internal<D: BlockDevice>(
    dev: &mut D,
    tree_id: u8,
    level: u8,
    generation: u64,
    children: &[BuiltNode],
    ops: &mut dyn TreeOps,
    seed: u32,
) -> WResult<Vec<BuiltNode>> {
    let sizes: Vec<(usize, usize)> = children
        .iter()
        .map(|c| (c.first_key.len(), 8))
        .collect();
    let groups = pack_groups(&sizes)?;
    let mut out = Vec::with_capacity(groups.len());
    for g in groups {
        let entries: Vec<Item> = g
            .iter()
            .map(|&i| {
                (
                    children[i].first_key.clone(),
                    children[i].block.to_le_bytes().to_vec(),
                )
            })
            .collect();
        out.push(write_new_node(
            dev, tree_id, level, generation, &entries, ops, seed,
        )?);
    }
    Ok(out)
}

fn apply_rec<D: BlockDevice>(
    dev: &mut D,
    tree_id: u8,
    block: u64,
    expected_level: u8,
    changes: &[Change],
    generation: u64,
    seed: u32,
    ops: &mut dyn TreeOps,
) -> WResult<Vec<BuiltNode>> {
    let node = load_node(dev, tree_id, block, seed)?;
    if node.level != expected_level {
        return Err(WriteError::Corrupt("B-tree level mismatch".into()));
    }
    if expected_level == 0 {
        let (merged, changed) = merge_leaf(&node.entries, changes, tree_id);
        if !changed {
            return Ok(vec![BuiltNode {
                block,
                first_key: node.entries.first().map(|e| e.0.clone()).unwrap_or_default(),
                level: 0,
            }]);
        }
        ops.free_node(block)?;
        if merged.is_empty() {
            return Ok(Vec::new());
        }
        return pack_leaf(dev, tree_id, generation, &merged, ops, seed);
    }

    // Partition changes by child using the parent separators.
    let mut by_child: Vec<Vec<Change>> = vec![Vec::new(); node.entries.len()];
    for ch in changes {
        let idx = {
            // Greatest separator <= key, else 0.
            let mut best = 0usize;
            for (i, (sep, _)) in node.entries.iter().enumerate() {
                if cmp_keys(tree_id, sep, ch.key()) != core::cmp::Ordering::Greater {
                    best = i;
                } else {
                    break;
                }
            }
            best
        };
        by_child[idx].push(ch.clone());
    }

    let mut children: Vec<BuiltNode> = Vec::new();
    let mut any_changed = false;
    for (i, child_changes) in by_child.iter().enumerate() {
        let (sep, child_val) = &node.entries[i];
        let child_block = u64::from_le_bytes(
            child_val
                .as_slice()
                .try_into()
                .map_err(|_| WriteError::Corrupt("internal child pointer size".into()))?,
        );
        if child_changes.is_empty() {
            children.push(BuiltNode {
                block: child_block,
                first_key: sep.clone(),
                level: expected_level - 1,
            });
            continue;
        }
        let built = apply_rec(
            dev,
            tree_id,
            child_block,
            expected_level - 1,
            child_changes,
            generation,
            seed,
            ops,
        )?;
        if !(built.len() == 1 && built[0].block == child_block) {
            any_changed = true;
        }
        children.extend(built);
    }
    if !any_changed {
        return Ok(vec![BuiltNode {
            block,
            first_key: node.entries.first().map(|e| e.0.clone()).unwrap_or_default(),
            level: expected_level,
        }]);
    }
    ops.free_node(block)?;
    if children.is_empty() {
        return Ok(Vec::new());
    }
    pack_internal(
        dev,
        tree_id,
        expected_level,
        generation,
        &children,
        ops,
        seed,
    )
}

/// Apply a sorted, duplicate-free change list to a tree. Returns the new root.
pub fn apply_changes<D: BlockDevice>(
    dev: &mut D,
    tree_id: u8,
    root: &ffs2_core::btree::TreeRoot,
    changes: &[Change],
    generation: u64,
    seed: u32,
    ops: &mut dyn TreeOps,
) -> WResult<ffs2_core::btree::TreeRoot> {
    if changes.is_empty() {
        return Ok(*root);
    }
    let mut built = apply_rec(
        dev,
        tree_id,
        root.block,
        root.level,
        changes,
        generation,
        seed,
        ops,
    )?;
    if built.is_empty() {
        let block = ops.alloc_node()?;
        let mut buf: Block = [0u8; BLOCK_SIZE];
        encode_empty_node_seeded(&mut buf, tree_id, 0, generation, 0, seed)?;
        write_block(dev, block, &buf)?;
        return Ok(ffs2_core::btree::TreeRoot::new(block, 0, generation));
    }
    // A no-op change set (for example rewriting an inode with identical bytes)
    // reuses the old root node. Do not claim a new generation for a block whose
    // header still carries the old one.
    if built.len() == 1 && built[0].block == root.block {
        return Ok(*root);
    }
    let mut level = built[0].level;
    while built.len() > 1 {
        if level as usize + 1 > MAX_TREE_DEPTH as usize {
            return Err(WriteError::TooDeep);
        }
        level += 1;
        built = pack_internal(dev, tree_id, level, generation, &built, ops, seed)?;
    }
    Ok(ffs2_core::btree::TreeRoot::new(
        built[0].block,
        built[0].level,
        generation,
    ))
}

/// Key-size helper used by tests and the refcount/free tree builders.
pub fn key_max_len() -> usize {
    MAX_KEY_LEN
}

#[cfg(test)]
mod tests {
    use super::*;
    use ffs2_core::key::make_refcount_key;
    use ffs2_core::mem::MemDevice;
    use ffs2_core::refcount::Refcount;

    fn ref_items(n: u64) -> Vec<Item> {
        let mut out = Vec::new();
        for i in 0..n {
            let mut k = [0u8; MAX_KEY_LEN];
            let kl = make_refcount_key(1000 + i, 1, &mut k).unwrap();
            let mut v = [0u8; 4];
            Refcount::new(1000 + i, 1, 1).unwrap().encode_value(&mut v);
            out.push((k[..kl].to_vec(), v.to_vec()));
        }
        out
    }

    struct Ops {
        next: u64,
        freed: Vec<u64>,
    }

    impl TreeOps for Ops {
        fn alloc_node(&mut self) -> WResult<u64> {
            let b = self.next;
            self.next += 1;
            Ok(b)
        }
        fn free_node(&mut self, block: u64) -> WResult<()> {
            self.freed.push(block);
            Ok(())
        }
    }

    #[test]
    fn shape_count_matches_build_for_many_sizes() {
        for n in [0usize, 1, 2, 100, 504, 505, 1000, 5000] {
            let items = ref_items(n as u64);
            let shape = TreeShape::new(&items).unwrap();
            let count = shape.node_count();
            assert_eq!(count, required_nodes(&items).unwrap());
            let mut dev = MemDevice::new(20000);
            let blocks: Vec<u64> = (0..count as u64).map(|i| 100 + i).collect();
            let root =
                build_tree(&mut dev, ffs2_core::key::TREE_REFCOUNT, &items, &blocks, 7, 0x1234)
                    .unwrap();
            assert_eq!(root.block, 100 + count as u64 - 1);
            let mut seen = 0;
            ffs2_core::btree::iterate(
                &mut dev,
                ffs2_core::key::TREE_REFCOUNT,
                &root,
                0x1234,
                &mut |_, _| {
                    seen += 1;
                    Ok(())
                },
            )
            .unwrap();
            assert_eq!(seen, n);
        }
    }

    #[test]
    fn cow_insert_and_delete_reuse_untouched_subtrees() {
        let mut dev = MemDevice::new(20000);
        let items = ref_items(900);
        let count = required_nodes(&items).unwrap();
        let blocks: Vec<u64> = (0..count as u64).map(|i| 100 + i).collect();
        let root = build_tree(
            &mut dev,
            ffs2_core::key::TREE_REFCOUNT,
            &items,
            &blocks,
            7,
            0x1234,
        )
        .unwrap();
        let mut ops = Ops {
            next: 10000,
            freed: Vec::new(),
        };
        let mut key = [0u8; MAX_KEY_LEN];
        let kl = make_refcount_key(2000, 1, &mut key).unwrap();
        let mut val = [0u8; 4];
        Refcount::new(2000, 1, 1).unwrap().encode_value(&mut val);
        let new_root = apply_changes(
            &mut dev,
            ffs2_core::key::TREE_REFCOUNT,
            &root,
            &[Change::Put(key[..kl].to_vec(), val.to_vec())],
            8,
            0x1234,
            &mut ops,
        )
        .unwrap();
        assert!(new_root.block != root.block);
        assert!(!ops.freed.is_empty());
        // The inserted key is found.
        let mut out = [0u8; 4];
        assert!(
            ffs2_core::btree::get(
                &mut dev,
                ffs2_core::key::TREE_REFCOUNT,
                &new_root,
                &key[..kl],
                &mut out,
                0x1234
            )
            .unwrap()
            .is_some()
        );
        // Delete every key in one transaction; the tree ends as an empty leaf
        // (a valid root) and every old node is freed.
        let mut changes: Vec<Change> = items
            .iter()
            .map(|(k, _)| Change::Del(k.clone()))
            .collect();
        changes.push(Change::Del(key[..kl].to_vec()));
        let empty_root = apply_changes(
            &mut dev,
            ffs2_core::key::TREE_REFCOUNT,
            &new_root,
            &changes,
            9,
            0x1234,
            &mut ops,
        )
        .unwrap();
        assert_eq!(empty_root.level, 0);
        let mut seen = 0;
        ffs2_core::btree::iterate(
            &mut dev,
            ffs2_core::key::TREE_REFCOUNT,
            &empty_root,
            0x1234,
            &mut |_, _| {
                seen += 1;
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(seen, 0);
    }
}
