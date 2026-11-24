//! Copy-on-write B-tree updates and exact-shape rebuilds for the kernel FFS2
//! write path.
//!
//! Ported from `ffs2/writer/src/tree.rs`, with `std` replaced by `alloc` and
//! host-only error strings dropped.  `apply_changes` path-copies only the nodes
//! on the path to a changed leaf and reuses untouched subtrees; every replaced
//! node is handed to the caller as a deferred free.  `build_tree` rebuilds a
//! whole tree (free/refcount/checksum/root) from a sorted item list using the
//! same greedy 4 KiB packing rule as `TreeShape`, so the number of reserved
//! blocks and written blocks is always identical.

use alloc::collections::BTreeSet;
use alloc::vec::Vec;

use ffs2_core::block::{read_block, write_block, Block, BlockDevice, BLOCK_SIZE};
use ffs2_core::btree::TreeRoot;
use ffs2_core::key::{cmp_keys, MAX_KEY_LEN};
use ffs2_core::node::{
    encode_empty_node_seeded, NodeEncoder, NodeView, MAX_NODE_ITEMS, MAX_TREE_DEPTH,
    NODE_HEADER_SIZE,
};

use super::WError;

pub type Item = (Vec<u8>, Vec<u8>);

/// Allocator hooks used while path-copying.
pub trait TreeOps {
    fn alloc_node(&mut self) -> Result<u64, WError>;
    fn free_node(&mut self, block: u64) -> Result<(), WError>;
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

/// Count-only equivalent of [`TreeShape::new`]: the exact number of nodes a
/// tree with these items occupies, without materialising every leaf's item
/// index list.  The free/refcount fixed point calls this many times per
/// commit, so it must not allocate O(items) index vectors.
///
/// Level 0 is packed from `(key_len, value_len)` exactly like `pack_groups`.
/// Above level 0 an entry is `(first key of the child node, 8-byte child
/// pointer)`, so only each node's first item index and entry count matter.
pub fn required_nodes(items: &[Item]) -> Result<usize, WError> {
    if items.is_empty() {
        // TreeShape::new(empty) is one empty leaf.
        return Ok(1);
    }
    let mut nodes: Vec<(usize, usize)> = Vec::new();
    let mut first = 0usize;
    let mut count = 0usize;
    let mut bytes = 0usize;
    for (i, (k, v)) in items.iter().enumerate() {
        if !fits(count, bytes, k.len(), v.len()) {
            if count == 0 {
                return Err(WError::NoSpace);
            }
            nodes.push((first, count));
            first = i;
            count = 0;
            bytes = 0;
        }
        count += 1;
        bytes += k.len() + v.len();
    }
    nodes.push((first, count));
    let mut total = nodes.len();
    let mut depth = 0usize;
    while nodes.len() > 1 {
        depth += 1;
        if depth > MAX_TREE_DEPTH as usize {
            return Err(WError::TooDeep);
        }
        let mut next: Vec<(usize, usize)> = Vec::new();
        let mut first = nodes[0].0;
        let mut count = 0usize;
        let mut bytes = 0usize;
        for &(node_first, _) in &nodes {
            let klen = items[node_first].0.len();
            if !fits(count, bytes, klen, 8) {
                next.push((first, count));
                first = node_first;
                count = 0;
                bytes = 0;
            }
            count += 1;
            bytes += klen + 8;
        }
        next.push((first, count));
        total += next.len();
        nodes = next;
    }
    Ok(total)
}

fn pack_groups(entries: &[(usize, usize)]) -> Result<Vec<Vec<usize>>, WError> {
    if entries.is_empty() {
        return Ok(Vec::new());
    }
    let mut groups: Vec<Vec<usize>> = Vec::new();
    let mut cur: Vec<usize> = Vec::new();
    let mut bytes = 0usize;
    for (i, &(klen, vlen)) in entries.iter().enumerate() {
        if !fits(cur.len(), bytes, klen, vlen) {
            if cur.is_empty() {
                return Err(WError::NoSpace);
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
    pub leaves: Vec<Vec<usize>>,
    pub levels: Vec<Vec<Vec<(usize, usize)>>>,
}

impl<'a> TreeShape<'a> {
    pub fn new(items: &'a [Item]) -> Result<TreeShape<'a>, WError> {
        if items.is_empty() {
            return Ok(TreeShape {
                _items: items,
                leaves: alloc::vec![Vec::new()],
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
                return Err(WError::TooDeep);
            }
            let entries: Vec<(usize, usize)> = (0..prev_count).map(|i| (prev_first[i], i)).collect();
            let sizes: Vec<(usize, usize)> = entries
                .iter()
                .map(|&(first, _)| (items[first].0.len(), 8))
                .collect();
            let groups = pack_groups(&sizes)?;
            let mut level: Vec<Vec<(usize, usize)>> = Vec::new();
            let mut next_first: Vec<usize> = Vec::new();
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
) -> Result<(), WError> {
    let mut enc = NodeEncoder::new(buf, tree_id, level, generation, 0, entries.len(), seed)
        .map_err(|_| WError::Corrupt)?;
    for (k, v) in entries {
        enc.push(k, v).map_err(|_| WError::Corrupt)?;
    }
    enc.finish().map_err(|_| WError::Corrupt)?;
    Ok(())
}

/// Rebuild a whole tree using exactly `blocks.len()` node blocks.  The caller
/// has already reserved and refcounted every block.
pub fn build_tree<D: BlockDevice>(
    dev: &mut D,
    tree_id: u8,
    items: &[Item],
    blocks: &[u64],
    generation: u64,
    seed: u32,
) -> Result<TreeRoot, WError> {
    let shape = TreeShape::new(items)?;
    if shape.node_count() != blocks.len() {
        return Err(WError::Corrupt);
    }
    let mut next = 0usize;
    let mut prev_blocks: Vec<u64> = Vec::with_capacity(shape.leaves.len());
    let mut buf: Block = [0u8; BLOCK_SIZE];
    for group in &shape.leaves {
        let block = blocks[next];
        next += 1;
        if group.is_empty() {
            encode_empty_node_seeded(&mut buf, tree_id, 0, generation, 0, seed)
                .map_err(|_| WError::Corrupt)?;
        } else {
            // Encode straight from the caller's items.  The earlier code
            // cloned every item into a temporary `Vec<Item>` per leaf, which
            // for a 99k-block volume was ~6k key/value allocations and a full
            // copy of the checksum tree on every commit.
            let mut enc = NodeEncoder::new(
                &mut buf,
                tree_id,
                0,
                generation,
                0,
                group.len(),
                seed,
            )
            .map_err(|_| WError::Corrupt)?;
            for &i in group {
                let (k, v) = &items[i];
                enc.push(k, v).map_err(|_| WError::Corrupt)?;
            }
            enc.finish().map_err(|_| WError::Corrupt)?;
        }
        write_block(dev, block, &buf).map_err(|_| WError::Io)?;
        prev_blocks.push(block);
    }
    for (level_idx, level) in shape.levels.iter().enumerate() {
        let level_no = level_idx as u8 + 1;
        let mut cur_blocks = Vec::with_capacity(level.len());
        for node in level {
            let block = blocks[next];
            next += 1;
            let mut enc = NodeEncoder::new(
                &mut buf,
                tree_id,
                level_no,
                generation,
                0,
                node.len(),
                seed,
            )
            .map_err(|_| WError::Corrupt)?;
            for &(first, child) in node {
                let ptr = prev_blocks[child].to_le_bytes();
                enc.push(&items[first].0, &ptr)
                    .map_err(|_| WError::Corrupt)?;
            }
            enc.finish().map_err(|_| WError::Corrupt)?;
            write_block(dev, block, &buf).map_err(|_| WError::Io)?;
            cur_blocks.push(block);
        }
        prev_blocks = cur_blocks;
    }
    let root = *prev_blocks.first().ok_or(WError::Corrupt)?;
    Ok(TreeRoot::new(root, shape.root_level(), generation))
}

/// Collect every node block of a tree, root first.  Rejects cycles and
/// out-of-range child pointers; the caller caps the total node count.
pub fn collect_node_blocks<D: BlockDevice>(
    dev: &mut D,
    tree_id: u8,
    root: &TreeRoot,
    seed: u32,
    limit: u64,
    max_generation: u64,
    out: &mut Vec<u64>,
) -> Result<(), WError> {
    let mut visited = BTreeSet::new();
    collect_rec(
        dev,
        tree_id,
        root.block,
        root.level,
        seed,
        limit,
        max_generation,
        &mut visited,
        out,
    )
}

fn collect_rec<D: BlockDevice>(
    dev: &mut D,
    tree_id: u8,
    block: u64,
    level: u8,
    seed: u32,
    limit: u64,
    max_generation: u64,
    visited: &mut BTreeSet<u64>,
    out: &mut Vec<u64>,
) -> Result<(), WError> {
    if block < ffs2_core::superblock::LOW_RESERVED_BLOCKS || block >= limit {
        return Err(WError::Corrupt);
    }
    if !visited.insert(block) {
        return Err(WError::Corrupt);
    }
    out.push(block);
    let mut buf: Block = [0u8; BLOCK_SIZE];
    read_block(dev, block, &mut buf).map_err(|_| WError::Io)?;
    let node = NodeView::parse_seeded(&buf, tree_id, seed).map_err(|_| WError::Corrupt)?;
    if node.level() != level || node.owner() != 0 || node.generation() > max_generation {
        return Err(WError::Corrupt);
    }
    if level == 0 {
        return Ok(());
    }
    for i in 0..node.len() {
        let child = node.child(i).map_err(|_| WError::Corrupt)?;
        collect_rec(
            dev,
            tree_id,
            child,
            level - 1,
            seed,
            limit,
            max_generation,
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
) -> Result<NodeData, WError> {
    let mut buf: Block = [0u8; BLOCK_SIZE];
    read_block(dev, block, &mut buf).map_err(|_| WError::Io)?;
    let node = NodeView::parse_seeded(&buf, tree_id, seed).map_err(|_| WError::Corrupt)?;
    let level = node.level();
    let mut entries = Vec::with_capacity(node.len());
    for i in 0..node.len() {
        let (k, v) = node.item(i).map_err(|_| WError::Corrupt)?;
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
) -> Result<BuiltNode, WError> {
    let block = ops.alloc_node()?;
    let mut buf: Block = [0u8; BLOCK_SIZE];
    encode_entries(&mut buf, tree_id, level, generation, entries, seed)?;
    write_block(dev, block, &buf).map_err(|_| WError::Io)?;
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
) -> Result<Vec<BuiltNode>, WError> {
    let sizes: Vec<(usize, usize)> = items.iter().map(|(k, v)| (k.len(), v.len())).collect();
    let groups = pack_groups(&sizes)?;
    let mut out = Vec::with_capacity(groups.len());
    for g in groups {
        let mut entries: Vec<Item> = Vec::with_capacity(g.len());
        for &i in &g {
            entries.push((items[i].0.clone(), items[i].1.clone()));
        }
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
        while j < changes.len()
            && cmp_keys(tree_id, changes[j].key(), k) == core::cmp::Ordering::Less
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
        if j < changes.len()
            && cmp_keys(tree_id, changes[j].key(), k) == core::cmp::Ordering::Equal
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
) -> Result<Vec<BuiltNode>, WError> {
    let sizes: Vec<(usize, usize)> = children
        .iter()
        .map(|c| (c.first_key.len(), 8))
        .collect();
    let groups = pack_groups(&sizes)?;
    let mut out = Vec::with_capacity(groups.len());
    for g in groups {
        let mut entries: Vec<Item> = Vec::with_capacity(g.len());
        for &i in &g {
            entries.push((
                children[i].first_key.clone(),
                children[i].block.to_le_bytes().to_vec(),
            ));
        }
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
) -> Result<Vec<BuiltNode>, WError> {
    let node = load_node(dev, tree_id, block, seed)?;
    if node.level != expected_level {
        return Err(WError::Corrupt);
    }
    if expected_level == 0 {
        let (merged, changed) = merge_leaf(&node.entries, changes, tree_id);
        if !changed {
            return Ok(alloc::vec![BuiltNode {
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

    let mut by_child: Vec<Vec<Change>> = alloc::vec![Vec::new(); node.entries.len()];
    for ch in changes {
        let mut best = 0usize;
        for (i, (sep, _)) in node.entries.iter().enumerate() {
            if cmp_keys(tree_id, sep, ch.key()) != core::cmp::Ordering::Greater {
                best = i;
            } else {
                break;
            }
        }
        by_child[best].push(ch.clone());
    }

    let mut children: Vec<BuiltNode> = Vec::new();
    let mut any_changed = false;
    for (i, child_changes) in by_child.iter().enumerate() {
        let (sep, child_val) = &node.entries[i];
        let child_block = u64::from_le_bytes(
            child_val
                .as_slice()
                .try_into()
                .map_err(|_| WError::Corrupt)?,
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
        return Ok(alloc::vec![BuiltNode {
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

/// Apply a sorted, duplicate-free change list to a tree.  Returns the new root.
pub fn apply_changes<D: BlockDevice>(
    dev: &mut D,
    tree_id: u8,
    root: &TreeRoot,
    changes: &[Change],
    generation: u64,
    seed: u32,
    ops: &mut dyn TreeOps,
) -> Result<TreeRoot, WError> {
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
        encode_empty_node_seeded(&mut buf, tree_id, 0, generation, 0, seed)
            .map_err(|_| WError::Corrupt)?;
        write_block(dev, block, &buf).map_err(|_| WError::Io)?;
        return Ok(TreeRoot::new(block, 0, generation));
    }
    if built.len() == 1 && built[0].block == root.block {
        return Ok(*root);
    }
    let mut level = built[0].level;
    while built.len() > 1 {
        if level as usize + 1 > MAX_TREE_DEPTH as usize {
            return Err(WError::TooDeep);
        }
        level += 1;
        built = pack_internal(dev, tree_id, level, generation, &built, ops, seed)?;
    }
    Ok(TreeRoot::new(built[0].block, built[0].level, generation))
}

pub fn key_max_len() -> usize {
    MAX_KEY_LEN
}
