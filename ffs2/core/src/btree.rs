//! Copy-on-write-shaped 4 KiB B-tree operations: lookup, ordered iteration,
//! insertion with leaf/internal splits, and root growth.
//!
//! The core has no allocator. Insertion takes an `FnMut() -> Result<u64>`
//! callback that returns a free block for a split; the caller owns allocation
//! policy and refcounts. Insertion writes new nodes in place at the caller's
//! chosen blocks; true COW transaction management is deliberately out of scope
//! for this increment.

use core::cmp::Ordering;

use crate::block::{read_block, write_block, Block, BlockDevice, BLOCK_SIZE};
use crate::error::{Error, Result};
use crate::key::{cmp_keys, MAX_KEY_LEN};
use crate::node::{NodeEncoder, NodeView, MAX_TREE_DEPTH, NODE_HEADER_SIZE, NODE_ITEM_SIZE};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TreeRoot {
    pub block: u64,
    pub level: u8,
    pub generation: u64,
}

impl TreeRoot {
    pub const fn new(block: u64, level: u8, generation: u64) -> Self {
        Self {
            block,
            level,
            generation,
        }
    }
}

/// Write an empty leaf at `root_block` and return its root descriptor.
pub fn create_empty_tree<D: BlockDevice>(
    dev: &mut D,
    tree_id: u8,
    root_block: u64,
    generation: u64,
    seed: u32,
) -> Result<TreeRoot> {
    let mut buf: Block = [0u8; BLOCK_SIZE];
    crate::node::encode_empty_node_seeded(&mut buf, tree_id, 0, generation, 0, seed)?;
    write_block(dev, root_block, &buf)?;
    Ok(TreeRoot::new(root_block, 0, generation))
}

pub fn get<D: BlockDevice>(
    dev: &mut D,
    tree_id: u8,
    root: &TreeRoot,
    key: &[u8],
    out: &mut [u8],
    seed: u32,
) -> Result<Option<usize>> {
    if root.level > MAX_TREE_DEPTH {
        return Err(Error::TreeTooDeep);
    }
    let mut block = root.block;
    let mut level = root.level;
    let mut path = [0u64; MAX_TREE_DEPTH as usize + 2];
    for depth in 0..=MAX_TREE_DEPTH as usize {
        if path[..depth].contains(&block) {
            return Err(Error::Corrupt("B-tree cycle detected"));
        }
        path[depth] = block;
        let mut buf: Block = [0u8; BLOCK_SIZE];
        read_block(dev, block, &mut buf)?;
        let node = NodeView::parse_seeded(&buf, tree_id, seed)?;
        if node.level() != level {
            return Err(Error::Corrupt("B-tree level mismatch"));
        }
        if level == 0 {
            let i = node.lower_bound(tree_id, key);
            if i >= node.len() {
                return Ok(None);
            }
            let (found, value) = node.item(i)?;
            if cmp_keys(tree_id, found, key) != Ordering::Equal {
                return Ok(None);
            }
            if out.len() < value.len() {
                return Err(Error::NoSpace);
            }
            out[..value.len()].copy_from_slice(value);
            return Ok(Some(value.len()));
        }
        block = node.child(node.child_index(tree_id, key))?;
        level -= 1;
    }
    Err(Error::TreeTooDeep)
}

fn write_combined(
    out: &mut Block,
    tree_id: u8,
    level: u8,
    generation: u64,
    seed: u32,
    node: &NodeView<'_>,
    insert_pos: usize,
    key: &[u8],
    value: &[u8],
    start: usize,
    end: usize,
) -> Result<()> {
    let n = end - start;
    let mut enc = NodeEncoder::new(out, tree_id, level, generation, 0, n, seed)?;
    let mut old_i = start;
    if insert_pos < start {
        old_i = start - 1;
    }
    for combined in start..end {
        if combined == insert_pos {
            enc.push(key, value)?;
        } else {
            let (k, v) = node.item(old_i)?;
            enc.push(k, v)?;
            old_i += 1;
        }
    }
    enc.finish()
}

struct Split {
    key: [u8; MAX_KEY_LEN],
    key_len: usize,
    block: u64,
}

fn rewrite_with_insert<D: BlockDevice, A: FnMut() -> Result<u64>>(
    dev: &mut D,
    tree_id: u8,
    block: u64,
    node_buf: &Block,
    level: u8,
    generation: u64,
    seed: u32,
    key: &[u8],
    value: &[u8],
    alloc: &mut A,
) -> Result<Option<Split>> {
    let node = NodeView::parse_seeded(node_buf, tree_id, seed)?;
    if node.level() != level {
        return Err(Error::Corrupt("B-tree level mismatch"));
    }
    let n = node.len();
    let pos = node.lower_bound(tree_id, key);
    if pos < n {
        let (found, _) = node.item(pos)?;
        if cmp_keys(tree_id, found, key) == Ordering::Equal {
            return Err(Error::DuplicateKey);
        }
    }

    let mut data_total = key.len() + value.len();
    for i in 0..n {
        let (k, v) = node.item(i)?;
        data_total += k.len() + v.len();
    }
    let total = n + 1;

    let combined_len = |j: usize| -> Result<usize> {
        let (k, v) = if j < pos {
            node.item(j)?
        } else if j == pos {
            (key, value)
        } else {
            node.item(j - 1)?
        };
        Ok(k.len() + v.len())
    };
    let full = NODE_HEADER_SIZE + total * NODE_ITEM_SIZE + data_total;
    if full <= BLOCK_SIZE {
        let mut out: Block = [0u8; BLOCK_SIZE];
        write_combined(
            &mut out,
            tree_id,
            level,
            generation,
            seed,
            &node,
            pos,
            key,
            value,
            0,
            total,
        )?;
        write_block(dev, block, &out)?;
        return Ok(None);
    }

    // Pick the split point that minimizes the larger half while both halves
    // fit. Ties choose the lower index for deterministic images.
    let mut best: Option<(usize, usize)> = None;
    let mut prefix = 0usize;
    for m in 1..total {
        prefix += combined_len(m - 1)?;
        let left = NODE_HEADER_SIZE + m * NODE_ITEM_SIZE + prefix;
        let right = NODE_HEADER_SIZE + (total - m) * NODE_ITEM_SIZE + (data_total - prefix);
        if left <= BLOCK_SIZE && right <= BLOCK_SIZE {
            let score = left.max(right);
            if best.map_or(true, |(_, s)| score < s) {
                best = Some((m, score));
            }
        }
    }
    let (m, _) = best.ok_or(Error::NoSpace)?;

    let mut left_buf: Block = [0u8; BLOCK_SIZE];
    let mut right_buf: Block = [0u8; BLOCK_SIZE];
    write_combined(
        &mut left_buf,
        tree_id,
        level,
        generation,
        seed,
        &node,
        pos,
        key,
        value,
        0,
        m,
    )?;
    write_combined(
        &mut right_buf,
        tree_id,
        level,
        generation,
        seed,
        &node,
        pos,
        key,
        value,
        m,
        total,
    )?;
    let right_view = NodeView::parse_seeded(&right_buf, tree_id, seed)?;
    let first = right_view.first_key()?;
    if first.len() > MAX_KEY_LEN {
        return Err(Error::Corrupt("separator key too long"));
    }
    let mut sep = Split {
        key: [0u8; MAX_KEY_LEN],
        key_len: first.len(),
        block: 0,
    };
    sep.key[..first.len()].copy_from_slice(first);
    let right_block = alloc()?;
    sep.block = right_block;
    write_block(dev, block, &left_buf)?;
    write_block(dev, right_block, &right_buf)?;
    Ok(Some(sep))
}

fn insert_rec<D: BlockDevice, A: FnMut() -> Result<u64>>(
    dev: &mut D,
    tree_id: u8,
    block: u64,
    level: u8,
    generation: u64,
    seed: u32,
    key: &[u8],
    value: &[u8],
    alloc: &mut A,
    path: &mut [u64; MAX_TREE_DEPTH as usize + 2],
    depth: usize,
) -> Result<Option<Split>> {
    if depth >= path.len() {
        return Err(Error::TreeTooDeep);
    }
    if path[..depth].contains(&block) {
        return Err(Error::Corrupt("B-tree cycle detected"));
    }
    path[depth] = block;
    let mut buf: Block = [0u8; BLOCK_SIZE];
    read_block(dev, block, &mut buf)?;
    let node = NodeView::parse_seeded(&buf, tree_id, seed)?;
    if node.level() != level {
        return Err(Error::Corrupt("B-tree level mismatch"));
    }
    if level == 0 {
        return rewrite_with_insert(
            dev,
            tree_id,
            block,
            &buf,
            level,
            generation,
            seed,
            key,
            value,
            alloc,
        );
    }
    let child_index = node.child_index(tree_id, key);
    let child_block = node.child(child_index)?;
    drop(node);
    let split = insert_rec(
        dev,
        tree_id,
        child_block,
        level - 1,
        generation,
        seed,
        key,
        value,
        alloc,
        path,
        depth + 1,
    )?;
    if let Some(sp) = split {
        let sep_block = sp.block.to_le_bytes();
        return rewrite_with_insert(
            dev,
            tree_id,
            block,
            &buf,
            level,
            generation,
            seed,
            &sp.key[..sp.key_len],
            &sep_block,
            alloc,
        );
    }
    Ok(None)
}

/// Insert `(key, value)`. Duplicate keys are an error, never an overwrite.
/// Splitting allocates one block per new right sibling and one more if the root
/// itself splits. `root` is updated in place.
pub fn insert<D: BlockDevice, A: FnMut() -> Result<u64>>(
    dev: &mut D,
    tree_id: u8,
    root: &mut TreeRoot,
    key: &[u8],
    value: &[u8],
    seed: u32,
    alloc: &mut A,
) -> Result<()> {
    crate::key::validate_key(tree_id, key)?;
    if root.level > MAX_TREE_DEPTH {
        return Err(Error::TreeTooDeep);
    }
    let mut path = [0u64; MAX_TREE_DEPTH as usize + 2];
    let split = insert_rec(
        dev,
        tree_id,
        root.block,
        root.level,
        root.generation,
        seed,
        key,
        value,
        alloc,
        &mut path,
        0,
    )?;
    if let Some(sp) = split {
        if root.level + 1 > MAX_TREE_DEPTH {
            return Err(Error::TreeTooDeep);
        }
        let mut left_buf: Block = [0u8; BLOCK_SIZE];
        read_block(dev, root.block, &mut left_buf)?;
        let left = NodeView::parse_seeded(&left_buf, tree_id, seed)?;
        let first = left.first_key()?;
        let new_level = root.level + 1;
        let new_block = alloc()?;
        let old_block_bytes = root.block.to_le_bytes();
        let mut root_buf: Block = [0u8; BLOCK_SIZE];
        let mut enc = NodeEncoder::new(
            &mut root_buf,
            tree_id,
            new_level,
            root.generation,
            0,
            2,
            seed,
        )?;
        enc.push(first, &old_block_bytes)?;
        enc.push(&sp.key[..sp.key_len], &sp.block.to_le_bytes())?;
        enc.finish()?;
        write_block(dev, new_block, &root_buf)?;
        root.block = new_block;
        root.level = new_level;
    }
    Ok(())
}

fn iterate_node<D: BlockDevice, F: FnMut(&[u8], &[u8]) -> Result<()>>(
    dev: &mut D,
    tree_id: u8,
    block: u64,
    expected_level: u8,
    seed: u32,
    start: Option<&[u8]>,
    f: &mut F,
    count: &mut usize,
    path: &mut [u64; MAX_TREE_DEPTH as usize + 2],
    depth: usize,
) -> Result<()> {
    if depth >= path.len() {
        return Err(Error::TreeTooDeep);
    }
    if path[..depth].contains(&block) {
        return Err(Error::Corrupt("B-tree cycle detected"));
    }
    path[depth] = block;
    let mut buf: Block = [0u8; BLOCK_SIZE];
    read_block(dev, block, &mut buf)?;
    let node = NodeView::parse_seeded(&buf, tree_id, seed)?;
    if node.level() != expected_level {
        return Err(Error::Corrupt("B-tree level mismatch"));
    }
    if expected_level == 0 {
        for i in 0..node.len() {
            let (k, v) = node.item(i)?;
            if let Some(s) = start {
                if cmp_keys(tree_id, k, s) == Ordering::Less {
                    continue;
                }
            }
            f(k, v)?;
            *count += 1;
        }
    } else {
        for i in 0..node.len() {
            iterate_node(
                dev,
                tree_id,
                node.child(i)?,
                expected_level - 1,
                seed,
                start,
                f,
                count,
                path,
                depth + 1,
            )?;
        }
    }
    Ok(())
}

/// In-order iteration. The callback sees borrowed key/value slices; it must not
/// call back into the same device.
pub fn iterate_from<D: BlockDevice, F: FnMut(&[u8], &[u8]) -> Result<()>>(
    dev: &mut D,
    tree_id: u8,
    root: &TreeRoot,
    start: Option<&[u8]>,
    seed: u32,
    f: &mut F,
) -> Result<usize> {
    if root.level > MAX_TREE_DEPTH {
        return Err(Error::TreeTooDeep);
    }
    let mut path = [0u64; MAX_TREE_DEPTH as usize + 2];
    let mut count = 0usize;
    iterate_node(
        dev,
        tree_id,
        root.block,
        root.level,
        seed,
        start,
        f,
        &mut count,
        &mut path,
        0,
    )?;
    Ok(count)
}

/// In-order iteration over `[start, end)`.  Unlike [`iterate_from`], internal
/// nodes whose whole subtree is outside the range are pruned before they are
/// read.  This matters for per-file lookups in large volumes: scanning the
/// whole extent or checksum tree once per file turns a linear walk into
/// O(files * tree nodes) block reads.
fn iterate_range_node<D: BlockDevice, F: FnMut(&[u8], &[u8]) -> Result<()>>(
    dev: &mut D,
    tree_id: u8,
    block: u64,
    expected_level: u8,
    seed: u32,
    start: Option<&[u8]>,
    end: Option<&[u8]>,
    f: &mut F,
    count: &mut usize,
    path: &mut [u64; MAX_TREE_DEPTH as usize + 2],
    depth: usize,
) -> Result<()> {
    if depth >= path.len() {
        return Err(Error::TreeTooDeep);
    }
    if path[..depth].contains(&block) {
        return Err(Error::Corrupt("B-tree cycle detected"));
    }
    path[depth] = block;
    let mut buf: Block = [0u8; BLOCK_SIZE];
    read_block(dev, block, &mut buf)?;
    let node = NodeView::parse_seeded(&buf, tree_id, seed)?;
    if node.level() != expected_level {
        return Err(Error::Corrupt("B-tree level mismatch"));
    }
    if expected_level == 0 {
        for i in 0..node.len() {
            let (k, v) = node.item(i)?;
            if let Some(s) = start {
                if cmp_keys(tree_id, k, s) == Ordering::Less {
                    continue;
                }
            }
            if let Some(e) = end {
                if cmp_keys(tree_id, k, e) != Ordering::Less {
                    break;
                }
            }
            f(k, v)?;
            *count += 1;
        }
    } else {
        // Item `i` is both the lower bound of child `i` and the separator
        // below child `i + 1`; a child's subtree is `[key(i), key(i + 1))`
        // (the last child is unbounded above).
        for i in 0..node.len() {
            let lower = node.key(i)?;
            if let Some(e) = end {
                if cmp_keys(tree_id, lower, e) != Ordering::Less {
                    break;
                }
            }
            if let Some(s) = start {
                if i + 1 < node.len() {
                    let next = node.key(i + 1)?;
                    if cmp_keys(tree_id, next, s) != Ordering::Greater {
                        continue;
                    }
                }
            }
            iterate_range_node(
                dev,
                tree_id,
                node.child(i)?,
                expected_level - 1,
                seed,
                start,
                end,
                f,
                count,
                path,
                depth + 1,
            )?;
        }
    }
    Ok(())
}

/// In-order iteration over keys in `[start, end)`, pruning subtrees that are
/// wholly outside the range.  `None` means unbounded on that side.
pub fn iterate_range<D: BlockDevice, F: FnMut(&[u8], &[u8]) -> Result<()>>(
    dev: &mut D,
    tree_id: u8,
    root: &TreeRoot,
    start: Option<&[u8]>,
    end: Option<&[u8]>,
    seed: u32,
    f: &mut F,
) -> Result<usize> {
    if root.level > MAX_TREE_DEPTH {
        return Err(Error::TreeTooDeep);
    }
    if let (Some(s), Some(e)) = (start, end) {
        if cmp_keys(tree_id, s, e) != Ordering::Less {
            return Ok(0);
        }
    }
    let mut path = [0u64; MAX_TREE_DEPTH as usize + 2];
    let mut count = 0usize;
    iterate_range_node(
        dev,
        tree_id,
        root.block,
        root.level,
        seed,
        start,
        end,
        f,
        &mut count,
        &mut path,
        0,
    )?;
    Ok(count)
}

pub fn iterate<D: BlockDevice, F: FnMut(&[u8], &[u8]) -> Result<()>>(
    dev: &mut D,
    tree_id: u8,
    root: &TreeRoot,
    seed: u32,
    f: &mut F,
) -> Result<usize> {
    iterate_from(dev, tree_id, root, None, seed, f)
}
