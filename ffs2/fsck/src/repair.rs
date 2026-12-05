//! Bounded, host-only FerrumFS2 repair.
//!
//! `fsck.ffs2 --repair` repairs a deliberately small set of derived-metadata
//! inconsistencies and refuses anything that would require guessing about
//! unique data or reallocating B-tree nodes.  The repair is performed on a
//! complete temporary copy of the image; the copy is flushed, strict-checked
//! with the normal read-only checker, and only then atomically renamed over the
//! original.  A failed or refused repair therefore leaves the original image
//! byte-identical.
//!
//! The implemented classes are:
//!
//! * superblock slots that are invalid, torn, stale or not mirrored are
//!   rewritten from the highest valid generation (both copies of the pair);
//! * the free tree is rebuilt from the authoritative live tree/data block set;
//! * the refcount tree is rebuilt from tree references and extent references;
//! * packed data checksums and single-block extent checksums are corrected
//!   only when the other copy agrees with the actual data block;
//! * an extent for a missing inode is removed (its key cannot name a live
//!   file);
//! * an inode's derived `blocks`, `nlink` and `parent_ino` fields are
//!   recomputed from the retained extent/directory set;
//! * directory entries with a stale name hash, a wrong file type, or a target
//!   inode that does not exist are rewritten or removed.
//!
//! It does not repair data corruption, corrupt B-tree nodes, orphan inodes
//! (there is no lost+found), snapshots, xattrs or compressed/encrypted data.
//! In-place tree reallocation is also out of scope: every rewritten tree must
//! fit the exact node count and root block already allocated.  Those limits are
//! checked before any block is written.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use ffs2_core::block::{read_block, Block, BlockDevice, BLOCK_SIZE};
use ffs2_core::checksum::{ChecksumItem, CHECKSUM_BLOCKS};
use ffs2_core::crc::crc32c_seeded;
use ffs2_core::directory::{
    dir_hash, file_type_from_inode, DirEntry, DT_DIR, DIRENT_SIZE,
};
use ffs2_core::extent::{Extent, EXTENT_UNWRITTEN};
use ffs2_core::free_space::{FreeExtent, GROUP_BLOCKS};
use ffs2_core::host::FileDevice;
use ffs2_core::inode::{Inode, INODE_RECORD_SIZE, INODE_FLAG_KNOWN};
use ffs2_core::key::{
    cmp_keys, decode_checksum_key, decode_directory_key, decode_extent_key, decode_inode_key,
    decode_root_key, make_directory_key, tree_name, TREE_CHECKSUM, TREE_DIRECTORY, TREE_EXTENT,
    TREE_FREE, TREE_INODE, TREE_QUOTA, TREE_REFCOUNT, TREE_ROOT, TREE_SNAPSHOT, TREE_XATTR,
};
use ffs2_core::node::{
    encode_empty_node_seeded, NodeEncoder, NodeView, MAX_NODE_ITEMS, NODE_HEADER_SIZE,
};
use ffs2_core::refcount::{Refcount, REFCOUNT_VALUE_SIZE};
use ffs2_core::root::RootEntry;
use ffs2_core::superblock::{
    Superblock, BACKUP_RESERVE_BLOCKS, FLAG_CLEAN, FLAG_ERROR, FLAG_READ_ONLY, LOW_RESERVED_BLOCKS,
    PRIMARY_SLOTS,
};
use ffs2_core::volume::scan_superblock_slots;

use crate::{check_path, Ctx, Item, Options, Summary};

const TOTAL_SLOTS: usize = 8;

#[derive(Clone, Debug, Default)]
pub struct RepairReport {
    pub image: String,
    pub bytes: u64,
    pub blocks: u64,
    pub selected_index: usize,
    pub selected_sequence: u64,
    pub selected_generation: u64,
    pub dry_run: bool,
    pub actions: Vec<String>,
    pub check: Option<Summary>,
}

impl RepairReport {
    pub fn lines(&self) -> Vec<String> {
        let mut out = Vec::new();
        out.push(format!(
            "fsck.ffs2: repair: image {} ({} bytes, {} blocks)",
            self.image, self.bytes, self.blocks
        ));
        out.push(format!(
            "fsck.ffs2: repair: selected superblock slot {} sequence {} generation {}",
            self.selected_index, self.selected_sequence, self.selected_generation
        ));
        if self.actions.is_empty() {
            out.push("fsck.ffs2: repair: no repairs needed".to_string());
        } else {
            for action in &self.actions {
                out.push(format!("fsck.ffs2: repair: {action}"));
            }
        }
        if let Some(check) = &self.check {
            out.push(format!(
                "fsck.ffs2: repair: strict check passed (inodes {}, directories {}, free blocks {}, refcounts {}, checksums {})",
                check.inodes, check.directories, check.free_blocks, check.refcounts, check.checksums
            ));
        }
        if self.dry_run && !self.actions.is_empty() {
            out.push(
                "fsck.ffs2: repair: dry-run: repaired copy passed strict check; original image unchanged"
                    .to_string(),
            );
        } else if !self.actions.is_empty() {
            out.push(format!(
                "fsck.ffs2: repair: {} change(s) applied atomically; original replaced",
                self.actions.len()
            ));
        } else {
            out.push("fsck.ffs2: clean".to_string());
        }
        out
    }
}

#[derive(Clone, Copy, Debug)]
struct NodeTopo {
    block: u64,
    level: u8,
    children: u16,
}

#[derive(Clone, Debug)]
struct TreeData {
    items: Vec<Item>,
    /// Pre-order block topology: root first, then left-to-right children.
    nodes: Vec<NodeTopo>,
    root: u64,
    generation: u64,
}

struct RepairPlan {
    sb: Superblock,
    selected_index: usize,
    changed_pairs: Vec<usize>,
    trees: Vec<TreePlan>,
    actions: Vec<String>,
}

struct TreePlan {
    tree_id: u8,
    items: Vec<Item>,
    nodes: Vec<NodeTopo>,
    root: u64,
    generation: u64,
}

struct ExtRec {
    ino: u64,
    logical: u64,
    ext: Extent,
}

struct DirRec {
    dir: u64,
    hash: u64,
    name: Vec<u8>,
    ent: DirEntry,
}

fn refused<T>(msg: impl Into<String>) -> Result<T, String> {
    Err(format!("repair refused: {}", msg.into()))
}

fn err<T>(msg: impl Into<String>) -> Result<T, String> {
    Err(msg.into())
}

fn item_vec(items: &[Item]) -> Vec<Item> {
    items.to_vec()
}

fn tree_data(data: &HashMap<u8, TreeData>, id: u8) -> Result<&TreeData, String> {
    data.get(&id)
        .ok_or_else(|| format!("repair refused: tree {id} ({}) is missing", tree_name(id)))
}

fn decode_inode(value: &[u8], seed: u32, ino: u64) -> Result<Inode, String> {
    if value.len() != INODE_RECORD_SIZE {
        return refused(format!(
            "inode {ino}: record size {} (expected {INODE_RECORD_SIZE})",
            value.len()
        ));
    }
    let mut arr = [0u8; INODE_RECORD_SIZE];
    arr.copy_from_slice(value);
    Inode::decode(&arr, seed).map_err(|e| format!("repair refused: inode {ino}: {e}"))
}

fn decode_dir(value: &[u8], dir: u64) -> Result<DirEntry, String> {
    if value.len() != DIRENT_SIZE {
        return refused(format!(
            "directory entry in inode {dir}: value size {} (expected {DIRENT_SIZE})",
            value.len()
        ));
    }
    let mut arr = [0u8; DIRENT_SIZE];
    arr.copy_from_slice(value);
    DirEntry::decode(&arr).map_err(|e| format!("repair refused: directory entry in inode {dir}: {e}"))
}

/// Read and structurally validate all eight superblock slots, comparing them
/// with the lenient scan result. Returns the selected superblock and the slots
/// that are not healthy mirrors of a valid generation.
fn inspect_ring(
    dev: &mut FileDevice,
    sb: &Superblock,
    actions: &mut Vec<String>,
) -> Result<Vec<usize>, String> {
    let total = sb.total_blocks;
    let mut raw: [Block; TOTAL_SLOTS] = [[0u8; BLOCK_SIZE]; TOTAL_SLOTS];
    let mut decoded: [Option<Superblock>; TOTAL_SLOTS] = [None; TOTAL_SLOTS];
    for i in 0..TOTAL_SLOTS {
        let lba = if i < PRIMARY_SLOTS as usize {
            i as u64
        } else {
            total - PRIMARY_SLOTS + (i as u64 - PRIMARY_SLOTS)
        };
        let mut buf: Block = [0u8; BLOCK_SIZE];
        read_block(dev, lba, &mut buf)
            .map_err(|e| format!("repair refused: cannot read superblock slot {i}: {e}"))?;
        raw[i] = buf;
        decoded[i] = Superblock::decode(&buf).ok();
    }

    // Every valid slot must agree with the selected identity. A disagreement
    // is not repairable: the tool cannot know which volume the caller meant.
    for i in 0..TOTAL_SLOTS {
        if let Some(other) = decoded[i] {
            if other.uuid != sb.uuid
                || other.total_blocks != sb.total_blocks
                || other.block_size != sb.block_size
                || other.version != sb.version
                || other.checksum_seed != sb.checksum_seed
                || other.features_incompat != sb.features_incompat
            {
                return refused(format!(
                    "superblock slot {i} identity disagrees with the selected slot"
                ));
            }
        }
    }

    let mut bad = Vec::new();
    for i in 0..PRIMARY_SLOTS as usize {
        let backup = i + PRIMARY_SLOTS as usize;
        let pair_ok = decoded[i].is_some()
            && decoded[backup].is_some()
            && raw[i] == raw[backup]
            && healthy_slot(&decoded[i].unwrap())
            && healthy_slot(&decoded[backup].unwrap());
        if !pair_ok {
            bad.push(i);
            let p = status_text(&decoded[i], &raw[i]);
            let b = status_text(&decoded[backup], &raw[backup]);
            actions.push(format!(
                "superblock pair {i}: rewrote primary and backup from selected sequence {} generation {} (primary: {p}; backup: {b})",
                sb.sequence, sb.generation
            ));
        }
    }
    Ok(bad)
}

fn healthy_slot(sb: &Superblock) -> bool {
    sb.ensure_supported().is_ok()
        && sb.label_str().is_ok()
        && sb.flags & FLAG_ERROR == 0
        && sb.flags & FLAG_READ_ONLY == 0
        && sb.flags & FLAG_CLEAN != 0
}

fn status_text(decoded: &Option<Superblock>, raw: &Block) -> String {
    match decoded {
        Some(sb) if healthy_slot(sb) => format!("valid sequence {} generation {}", sb.sequence, sb.generation),
        Some(sb) => format!("unhealthy sequence {} generation {}", sb.sequence, sb.generation),
        None => match Superblock::decode(raw) {
            Ok(_) => "invalid".to_string(),
            Err(e) => e.to_string(),
        },
    }
}

fn collect_topology(
    dev: &mut FileDevice,
    tree_id: u8,
    order: &[u64],
    seed: u32,
) -> Result<Vec<NodeTopo>, String> {
    let mut out = Vec::with_capacity(order.len());
    for &block in order {
        let mut buf: Block = [0u8; BLOCK_SIZE];
        read_block(dev, block, &mut buf)
            .map_err(|e| format!("repair refused: tree {} block {block}: {e}", tree_name(tree_id)))?;
        let node = NodeView::parse_seeded(&buf, tree_id, seed)
            .map_err(|e| format!("repair refused: tree {} block {block}: {e}", tree_name(tree_id)))?;
        out.push(NodeTopo {
            block,
            level: node.level(),
            children: node.len() as u16,
        });
    }
    Ok(out)
}

fn load_trees(
    dev: &mut FileDevice,
    sb: &Superblock,
) -> Result<(HashMap<u8, TreeData>, HashSet<u64>), String> {
    let ctx = Ctx {
        seed: sb.checksum_seed,
        total: sb.total_blocks,
        backup_start: sb.total_blocks - BACKUP_RESERVE_BLOCKS,
    };
    let mut visited = HashSet::new();
    let mut tree_blocks = HashSet::new();
    let mut root_order = Vec::new();
    let root_items = crate::walk_tree_order(
        dev,
        &ctx,
        TREE_ROOT,
        sb.root_tree,
        sb.generation,
        &mut visited,
        &mut tree_blocks,
        &mut root_order,
    )
    .map_err(|e| format!("repair refused: {e}"))?;
    if root_items.is_empty() {
        return refused("root tree is empty");
    }

    let mut roots: HashMap<u8, RootEntry> = HashMap::new();
    for (key, value) in &root_items {
        let id = decode_root_key(key).map_err(|e| format!("repair refused: {e}"))?;
        if id == TREE_ROOT {
            return refused("root tree lists itself");
        }
        if !matches!(
            id,
            TREE_INODE
                | TREE_EXTENT
                | TREE_DIRECTORY
                | TREE_FREE
                | TREE_CHECKSUM
                | TREE_REFCOUNT
                | TREE_XATTR
                | TREE_SNAPSHOT
                | TREE_QUOTA
        ) {
            return refused(format!("root tree lists unsupported tree id {id}"));
        }
        let entry = RootEntry::decode(value).map_err(|e| format!("repair refused: {e}"))?;
        if entry.generation == 0 || entry.generation > sb.generation {
            return refused(format!(
                "tree {id}: root generation {} is outside 1..={}",
                entry.generation, sb.generation
            ));
        }
        if roots.insert(id, entry).is_some() {
            return refused(format!("root tree has a duplicate entry for tree {id}"));
        }
    }
    for id in [
        TREE_INODE,
        TREE_EXTENT,
        TREE_DIRECTORY,
        TREE_FREE,
        TREE_CHECKSUM,
        TREE_REFCOUNT,
    ] {
        if !roots.contains_key(&id) {
            return refused(format!("root tree is missing tree {id} ({})", tree_name(id)));
        }
    }
    if roots.contains_key(&TREE_SNAPSHOT) {
        return refused("snapshot volumes are not repaired (snapshot pinning is not modeled)");
    }

    let mut data = HashMap::new();
    let root_nodes = collect_topology(dev, TREE_ROOT, &root_order, sb.checksum_seed)?;
    data.insert(
        TREE_ROOT,
        TreeData {
            items: root_items,
            nodes: root_nodes,
            root: sb.root_tree,
            generation: sb.generation,
        },
    );
    let mut ids = vec![
        TREE_INODE,
        TREE_EXTENT,
        TREE_DIRECTORY,
        TREE_FREE,
        TREE_CHECKSUM,
        TREE_REFCOUNT,
    ];
    if roots.contains_key(&TREE_XATTR) {
        ids.push(TREE_XATTR);
    }
    if roots.contains_key(&TREE_QUOTA) {
        ids.push(TREE_QUOTA);
    }
    for id in ids {
        let entry = roots[&id];
        let mut order = Vec::new();
        let items = crate::walk_tree_order(
            dev,
            &ctx,
            id,
            entry.root,
            entry.generation,
            &mut visited,
            &mut tree_blocks,
            &mut order,
        )
        .map_err(|e| format!("repair refused: {e}"))?;
        let nodes = collect_topology(dev, id, &order, sb.checksum_seed)?;
        data.insert(
            id,
            TreeData {
                items,
                nodes,
                root: entry.root,
                generation: entry.generation,
            },
        );
    }
    if roots.contains_key(&TREE_XATTR) {
        // The xattr tree is read for structural validation and left byte
        // identical.  Its payload-level checks run in the post-repair strict
        // check, so a corrupt xattr refuses the repair instead of being edited.
    }
    Ok((data, tree_blocks))
}

fn build_inode_items(
    inodes: &HashMap<u64, Inode>,
    old: &[Item],
    changed: &HashSet<u64>,
    seed: u32,
) -> Result<Vec<Item>, String> {
    let mut raw: HashMap<u64, Vec<u8>> = HashMap::new();
    for (key, value) in old {
        let ino = decode_inode_key(key).map_err(|e| format!("repair refused: {e}"))?;
        raw.insert(ino, value.clone());
    }
    let mut out = Vec::new();
    let mut sorted: Vec<u64> = inodes.keys().copied().collect();
    sorted.sort_unstable();
    for ino in sorted {
        let inode = &inodes[&ino];
        let mut key = [0u8; ffs2_core::key::MAX_KEY_LEN];
        let klen = ffs2_core::key::make_inode_key(ino, &mut key)
            .map_err(|e| format!("repair refused: inode key {ino}: {e}"))?;
        let value = if changed.contains(&ino) {
            let mut value = [0u8; INODE_RECORD_SIZE];
            inode
                .encode(&mut value, seed)
                .map_err(|e| format!("repair refused: inode {ino}: {e}"))?;
            value.to_vec()
        } else {
            raw.get(&ino)
                .cloned()
                .ok_or_else(|| format!("repair refused: inode {ino} has no source record"))?
        };
        out.push((key[..klen].to_vec(), value));
    }
    out.sort_by(|a, b| cmp_keys(TREE_INODE, &a.0, &b.0));
    Ok(out)
}

fn build_extent_tree(
    extents: &[ExtRec],
    changed: bool,
    old: &[Item],
    seed: u32,
) -> Result<Vec<Item>, String> {
    if !changed {
        return Ok(item_vec(old));
    }
    let mut out = Vec::new();
    for rec in extents {
        let mut key = [0u8; ffs2_core::key::MAX_KEY_LEN];
        let klen = ffs2_core::key::make_extent_key(rec.ino, rec.logical, &mut key)
            .map_err(|e| format!("repair refused: extent key: {e}"))?;
        let mut value = [0u8; ffs2_core::extent::EXTENT_SIZE];
        rec.ext
            .encode(&mut value)
            .map_err(|e| format!("repair refused: extent ino {}: {e}", rec.ino))?;
        out.push((key[..klen].to_vec(), value.to_vec()));
    }
    out.sort_by(|a, b| cmp_keys(TREE_EXTENT, &a.0, &b.0));
    let _ = seed;
    Ok(out)
}

fn build_directory_items(
    dirs: &[DirRec],
    changed: bool,
    old: &[Item],
    seed: u32,
    uuid: &[u8; 16],
) -> Result<Vec<Item>, String> {
    if !changed {
        return Ok(item_vec(old));
    }
    let mut out = Vec::new();
    for rec in dirs {
        let hash = dir_hash(seed, uuid, &rec.name);
        debug_assert_eq!(hash, rec.hash);
        let mut key = [0u8; ffs2_core::key::MAX_KEY_LEN];
        let klen = make_directory_key(rec.dir, rec.hash, &rec.name, &mut key)
            .map_err(|e| format!("repair refused: directory key: {e}"))?;
        let mut value = [0u8; DIRENT_SIZE];
        rec.ent
            .encode(&mut value)
            .map_err(|e| format!("repair refused: directory value: {e}"))?;
        out.push((key[..klen].to_vec(), value.to_vec()));
    }
    out.sort_by(|a, b| cmp_keys(TREE_DIRECTORY, &a.0, &b.0));
    Ok(out)
}

fn free_runs(allocated: &BTreeSet<u64>, start: u64, end: u64) -> Vec<(u64, u64)> {
    let mut runs = Vec::new();
    let mut cursor = start;
    for &b in allocated {
        if b < cursor {
            continue;
        }
        if b > cursor {
            runs.push((cursor, b - cursor));
        }
        cursor = b + 1;
    }
    if cursor < end {
        runs.push((cursor, end - cursor));
    }
    // Split at allocation-group boundaries so every key has group == start / 32768.
    let mut split = Vec::new();
    for (start, len) in runs {
        let mut s = start;
        let mut left = len;
        while left > 0 {
            let group_end = ((s / GROUP_BLOCKS) + 1) * GROUP_BLOCKS;
            let take = core::cmp::min(left, group_end - s);
            split.push((s, take));
            s += take;
            left -= take;
        }
    }
    split
}

fn free_items(runs: &[(u64, u64)]) -> Result<Vec<Item>, String> {
    let mut out = Vec::new();
    for &(start, len) in runs {
        let group = (start / GROUP_BLOCKS) as u32;
        let fe = FreeExtent::new(group, len as u32, start, 0);
        let mut key = [0u8; ffs2_core::key::MAX_KEY_LEN];
        let klen = fe
            .key(&mut key)
            .map_err(|e| format!("repair refused: free key: {e}"))?;
        let mut value = [0u8; 4];
        fe.encode_value(&mut value);
        out.push((key[..klen].to_vec(), value.to_vec()));
    }
    out.sort_by(|a, b| cmp_keys(TREE_FREE, &a.0, &b.0));
    Ok(out)
}

fn free_signature(items: &[Item]) -> Option<Vec<(u32, u32, u64, u32)>> {
    let mut sig = Vec::new();
    for (key, value) in items {
        let fe = FreeExtent::decode(key, value).ok()?;
        if fe.flags != 0 || fe.length == 0 || fe.crosses_group() {
            return None;
        }
        sig.push((fe.group, fe.length, fe.start, fe.flags));
    }
    Some(sig)
}

fn refcount_map(items: &[Item]) -> (BTreeMap<u64, u32>, bool) {
    let mut map = BTreeMap::new();
    let mut valid = true;
    for (key, value) in items {
        let rc = match Refcount::decode(key, value) {
            Ok(rc) => rc,
            Err(_) => {
                valid = false;
                continue;
            }
        };
        let end = match rc.end() {
            Ok(end) => end,
            Err(_) => {
                valid = false;
                continue;
            }
        };
        for p in rc.physical..end {
            if map.insert(p, rc.count).is_some() {
                valid = false;
            }
        }
    }
    (map, valid)
}

fn refcount_items(map: &BTreeMap<u64, u32>) -> Result<Vec<Item>, String> {
    let mut out = Vec::new();
    let mut iter = map.iter().peekable();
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
        let rc = Refcount::new(start, len as u32, count)
            .map_err(|e| format!("repair refused: refcount: {e}"))?;
        let mut key = [0u8; ffs2_core::key::MAX_KEY_LEN];
        let klen = rc
            .key(&mut key)
            .map_err(|e| format!("repair refused: refcount key: {e}"))?;
        let mut value = [0u8; REFCOUNT_VALUE_SIZE];
        rc.encode_value(&mut value);
        out.push((key[..klen].to_vec(), value.to_vec()));
    }
    out.sort_by(|a, b| cmp_keys(TREE_REFCOUNT, &a.0, &b.0));
    Ok(out)
}

/// Same packing rule as the writer: sorted data blocks are grouped into
/// 16-block windows, with the window clamped inside the data region.
fn checksum_items(map: &BTreeMap<u64, u32>, backup_start: u64) -> Result<Vec<Item>, String> {
    if map.is_empty() {
        return Ok(Vec::new());
    }
    let blocks: Vec<u64> = map.keys().copied().collect();
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < blocks.len() {
        let first = blocks[i];
        // Canonical windows start at their lowest set bit and never overlap.
        // The final window may run past the backup reserve; only set bits
        // must stay inside the data region.
        let start = if first < LOW_RESERVED_BLOCKS {
            LOW_RESERVED_BLOCKS
        } else {
            first
        };
        if start < LOW_RESERVED_BLOCKS || start >= backup_start {
            return refused("cannot place a packed checksum window inside the data region");
        }
        let mut crcs = [0u32; CHECKSUM_BLOCKS];
        let mut bitmap = 0u16;
        while i < blocks.len() {
            let b = blocks[i];
            if b < start || b >= start + CHECKSUM_BLOCKS as u64 {
                break;
            }
            if b >= backup_start {
                return refused("packed checksum window covers the backup reserve");
            }
            let bit = (b - start) as usize;
            crcs[bit] = map[&b];
            bitmap |= 1 << bit;
            i += 1;
        }
        let item = ChecksumItem::new(start, bitmap, crcs)
            .map_err(|e| format!("repair refused: checksum item: {e}"))?;
        let mut key = [0u8; ffs2_core::key::MAX_KEY_LEN];
        let klen = item
            .key(&mut key)
            .map_err(|e| format!("repair refused: checksum key: {e}"))?;
        let mut value = [0u8; CHECKSUM_BLOCKS * 4];
        item.encode_value(&mut value)
            .map_err(|e| format!("repair refused: checksum value: {e}"))?;
        out.push((key[..klen].to_vec(), value[..item.value_len()].to_vec()));
    }
    out.sort_by(|a, b| cmp_keys(TREE_CHECKSUM, &a.0, &b.0));
    Ok(out)
}

fn checksum_map(items: &[Item], backup_start: u64) -> Result<BTreeMap<u64, u32>, String> {
    let mut map = BTreeMap::new();
    for (key, value) in items {
        let item = ChecksumItem::decode(key, value)
            .map_err(|e| format!("repair refused: checksum tree: {e}"))?;
        let (physical, _, _) = decode_checksum_key(key)
            .map_err(|e| format!("repair refused: checksum key: {e}"))?;
        // A window may extend past the backup reserve; only set bits must
        // name data blocks.
        if physical < LOW_RESERVED_BLOCKS || physical >= backup_start {
            return refused("checksum window is outside the data region");
        }
        for i in 0..CHECKSUM_BLOCKS {
            if item.bitmap & (1 << i) != 0 {
                let block = item
                    .physical
                    .checked_add(i as u64)
                    .ok_or_else(|| "repair refused: checksum block overflows".to_string())?;
                if block >= backup_start {
                    return refused("checksum block is outside the data region");
                }
                if map.insert(block, item.crcs[i]).is_some() {
                    return refused(format!(
                        "checksum tree has duplicate entries for block {block}"
                    ));
                }
            }
        }
    }
    Ok(map)
}

fn plan_tree(
    data: &HashMap<u8, TreeData>,
    id: u8,
    items: Vec<Item>,
) -> Result<Option<TreePlan>, String> {
    let d = tree_data(data, id)?;
    if d.items == items {
        return Ok(None);
    }
    validate_topology(id, &d.nodes, d.root, &items)?;
    Ok(Some(TreePlan {
        tree_id: id,
        items,
        nodes: d.nodes.clone(),
        root: d.root,
        generation: d.generation,
    }))
}

/// Build per-level node lists from the pre-order walk and verify that the
/// existing tree is a complete, non-empty topology. The repair never allocates
/// or frees a node, so the old child grouping is preserved.
fn level_lists(
    tree_id: u8,
    nodes: &[NodeTopo],
    root: u64,
) -> Result<Vec<Vec<NodeTopo>>, String> {
    if nodes.is_empty() {
        return refused(format!("tree {} has no node topology", tree_name(tree_id)));
    }
    let root_level = nodes[0].level;
    if nodes[0].block != root {
        return refused(format!("tree {} topology does not start at its root", tree_name(tree_id)));
    }
    if root_level > 8 {
        return refused(format!("tree {} root level {root_level} is too deep", tree_name(tree_id)));
    }
    let mut by_level: Vec<Vec<NodeTopo>> = (0..=root_level).map(|_| Vec::new()).collect();
    for n in nodes {
        if n.level > root_level {
            return refused(format!("tree {} node {} is above the root level", tree_name(tree_id), n.block));
        }
        by_level[n.level as usize].push(*n);
    }
    for level in 1..=root_level as usize {
        let child_sum: usize = by_level[level].iter().map(|n| n.children as usize).sum();
        if by_level[level].is_empty() || by_level[level].iter().any(|n| n.children == 0) {
            return refused(format!("tree {} level {level} has an empty internal node", tree_name(tree_id)));
        }
        if child_sum != by_level[level - 1].len() {
            return refused(format!(
                "tree {} level {level} references {child_sum} child node(s), but level {} has {}",
                tree_name(tree_id),
                level - 1,
                by_level[level - 1].len()
            ));
        }
    }
    if by_level[root_level as usize].len() != 1 {
        return refused(format!("tree {} has more than one root node", tree_name(tree_id)));
    }
    Ok(by_level)
}

/// Return the item ranges for exactly `leaf_count` non-empty leaves.
/// Prefer an even distribution; fall back to greedy packing with one item
/// reserved for each remaining leaf. A tree whose items no longer fit its
/// existing leaf count is refused rather than reallocated.
fn partition_items(items: &[Item], leaf_count: usize) -> Result<Vec<(usize, usize)>, String> {
    let n = items.len();
    if leaf_count == 0 {
        return refused("tree has zero leaves");
    }
    if n == 0 {
        if leaf_count == 1 {
            return Ok(vec![(0, 0)]);
        }
        return refused(format!(
            "tree has no items but {leaf_count} leaves; empty leaves are not allowed"
        ));
    }
    if n < leaf_count {
        return refused(format!(
            "{n} item(s) cannot fill {leaf_count} existing leaf node(s)"
        ));
    }
    let fits = |start: usize, end: usize| -> bool {
        let count = end - start;
        if count > MAX_NODE_ITEMS {
            return false;
        }
        let bytes: usize = items[start..end].iter().map(|(k, v)| k.len() + v.len()).sum();
        NODE_HEADER_SIZE + count * 8 + bytes <= BLOCK_SIZE
    };
    // Even distribution keeps every old leaf in use and is the common case.
    let base = n / leaf_count;
    let extra = n % leaf_count;
    let mut ranges = Vec::with_capacity(leaf_count);
    let mut i = 0usize;
    for g in 0..leaf_count {
        let take = base + usize::from(g < extra);
        ranges.push((i, i + take));
        i += take;
    }
    if ranges.iter().all(|&(a, b)| fits(a, b)) {
        return Ok(ranges);
    }
    // Greedy fallback: take as many as fit while leaving one item for each
    // still-unfilled leaf.
    ranges.clear();
    i = 0;
    for g in 0..leaf_count {
        let remaining_leaves = leaf_count - g - 1;
        let mut end = i;
        let mut bytes = 0usize;
        while end < n && end - i < MAX_NODE_ITEMS {
            let (k, v) = &items[end];
            let next = NODE_HEADER_SIZE + (end - i + 1) * 8 + bytes + k.len() + v.len();
            if next > BLOCK_SIZE {
                break;
            }
            bytes += k.len() + v.len();
            end += 1;
        }
        let allowed = n - i - remaining_leaves;
        let take = core::cmp::min(end - i, allowed);
        if take == 0 || !fits(i, i + take) {
            return refused(format!(
                "tree items do not fit the existing {leaf_count} leaf node(s); reallocation is not implemented"
            ));
        }
        ranges.push((i, i + take));
        i += take;
    }
    if i != n || ranges.iter().any(|&(a, b)| !fits(a, b)) {
        return refused(format!(
            "tree items do not fit the existing {leaf_count} leaf node(s); reallocation is not implemented"
        ));
    }
    Ok(ranges)
}

fn validate_topology(
    tree_id: u8,
    nodes: &[NodeTopo],
    root: u64,
    items: &[Item],
) -> Result<(), String> {
    let by_level = level_lists(tree_id, nodes, root)?;
    partition_items(items, by_level[0].len())?;
    Ok(())
}

fn encode_entries(
    buf: &mut Block,
    tree_id: u8,
    level: u8,
    generation: u64,
    entries: &[Item],
    seed: u32,
) -> Result<(), String> {
    let mut enc = NodeEncoder::new(buf, tree_id, level, generation, 0, entries.len(), seed)
        .map_err(|e| format!("repair refused: tree {tree_id} node: {e}"))?;
    for (k, v) in entries {
        enc.push(k, v)
            .map_err(|e| format!("repair refused: tree {tree_id} node: {e}"))?;
    }
    enc.finish()
        .map_err(|e| format!("repair refused: tree {tree_id} node: {e}"))
}

/// Rewrite a whole tree using exactly the blocks it already owns. The old
/// root block remains the root, the old depth and child grouping are preserved,
/// and the root tree therefore does not need to change.
fn rebuild_tree_in_place(
    dev: &mut FileDevice,
    plan: &TreePlan,
    seed: u32,
) -> Result<(), String> {
    let by_level = level_lists(plan.tree_id, &plan.nodes, plan.root)?;
    let ranges = partition_items(&plan.items, by_level[0].len())?;
    let mut buf: Block = [0u8; BLOCK_SIZE];
    let mut prev: Vec<(u64, Vec<u8>)> = Vec::with_capacity(by_level[0].len());
    for (&(start, end), node) in ranges.iter().zip(&by_level[0]) {
        if start == end {
            encode_empty_node_seeded(&mut buf, plan.tree_id, 0, plan.generation, 0, seed)
                .map_err(|e| format!("repair refused: tree {}: {e}", tree_name(plan.tree_id)))?;
        } else {
            encode_entries(
                &mut buf,
                plan.tree_id,
                0,
                plan.generation,
                &plan.items[start..end],
                seed,
            )?;
        }
        ffs2_core::block::write_block(dev, node.block, &buf)
            .map_err(|e| format!("repair refused: writing tree block {}: {e}", node.block))?;
        let first = if start == end {
            Vec::new()
        } else {
            plan.items[start].0.clone()
        };
        prev.push((node.block, first));
    }
    let root_level = by_level.len() - 1;
    for level in 1..=root_level {
        let mut next = Vec::with_capacity(by_level[level].len());
        let mut cursor = 0usize;
        for node in &by_level[level] {
            let count = node.children as usize;
            if count == 0 || cursor + count > prev.len() {
                return refused(format!(
                    "tree {} level {level} topology changed during apply",
                    tree_name(plan.tree_id)
                ));
            }
            let mut entries: Vec<Item> = Vec::with_capacity(count);
            for (block, first) in &prev[cursor..cursor + count] {
                entries.push((first.clone(), block.to_le_bytes().to_vec()));
            }
            encode_entries(
                &mut buf,
                plan.tree_id,
                level as u8,
                plan.generation,
                &entries,
                seed,
            )?;
            ffs2_core::block::write_block(dev, node.block, &buf)
                .map_err(|e| format!("repair refused: writing tree block {}: {e}", node.block))?;
            next.push((node.block, entries[0].0.clone()));
            cursor += count;
        }
        if cursor != prev.len() {
            return refused(format!(
                "tree {} level {level} did not consume every child node",
                tree_name(plan.tree_id)
            ));
        }
        prev = next;
    }
    if prev.len() != 1 || prev[0].0 != plan.root {
        return refused(format!(
            "tree {} rebuild did not converge on the existing root block",
            tree_name(plan.tree_id)
        ));
    }
    Ok(())
}

fn analyze(dev: &mut FileDevice, _image: &str, _len_bytes: u64) -> Result<RepairPlan, String> {
    let scan = scan_superblock_slots(dev)
        .map_err(|e| format!("repair refused: superblock ring: {e}"))?;
    let sb = scan.superblock;
    let selected_index = scan.selected_index;
    if sb.ensure_supported().is_err() {
        return refused("selected superblock has unsupported features");
    }
    if sb.label_str().is_err() {
        return refused("selected superblock label is not valid UTF-8");
    }
    if sb.flags & FLAG_ERROR != 0 {
        return refused("selected superblock is marked with an I/O error");
    }
    if sb.flags & FLAG_CLEAN == 0 {
        return refused("selected superblock is not marked clean");
    }
    if sb.flags & FLAG_READ_ONLY != 0 || sb.requires_unknown_ro() {
        return refused("volume requires read-only handling; repair refuses to write it");
    }
    if sb.generation < sb.oldest_live_gen {
        return refused("selected generation is below oldest_live_gen");
    }

    let mut actions = Vec::new();
    let changed_pairs = inspect_ring(dev, &sb, &mut actions)?;
    let (data, tree_blocks) = load_trees(dev, &sb)?;
    let seed = sb.checksum_seed;
    let backup_start = sb.total_blocks - BACKUP_RESERVE_BLOCKS;

    // ---- inodes ---------------------------------------------------------
    let inode_data = tree_data(&data, TREE_INODE)?;
    let mut inodes: HashMap<u64, Inode> = HashMap::new();
    for (key, value) in &inode_data.items {
        let ino = decode_inode_key(key).map_err(|e| format!("repair refused: {e}"))?;
        let inode = decode_inode(value, seed, ino)?;
        if inode.flags & !INODE_FLAG_KNOWN != 0 {
            return refused(format!("inode {ino} has unknown flag bits"));
        }
        if inode.flags & (ffs2_core::inode::INODE_FLAG_COMPRESSED
            | ffs2_core::inode::INODE_FLAG_ENCRYPTED
            | ffs2_core::inode::INODE_FLAG_CASEFOLD)
            != 0
        {
            return refused(format!("inode {ino} uses compressed/encrypted/casefold flags"));
        }
        match inode.file_type() {
            ffs2_core::inode::S_IFREG | ffs2_core::inode::S_IFDIR | ffs2_core::inode::S_IFLNK => {}
            _ => return refused(format!("inode {ino} has an unsupported type")),
        }
        if inode.inline_len as usize > ffs2_core::inode::INLINE_DATA_SIZE {
            return refused(format!("inode {ino}: inline_len exceeds 80"));
        }
        if inode.inline_len > 0 && inode.inline_len as u64 != inode.size {
            return refused(format!("inode {ino}: inline size does not match inline_len"));
        }
        if inode.is_dir() && (inode.inline_len > 0 || inode.size != 0) {
            return refused(format!("inode {ino}: directory has inline data or nonzero size"));
        }
        inodes.insert(ino, inode);
    }
    match inodes.get(&1) {
        Some(i) if i.is_dir() => {}
        Some(_) => return refused("inode 1 exists but is not a directory"),
        None => return refused("inode 1 (root directory) is missing"),
    }

    // ---- extents --------------------------------------------------------
    let extent_data = tree_data(&data, TREE_EXTENT)?;
    let mut extents: Vec<ExtRec> = Vec::new();
    let mut extent_changed = false;
    for (key, value) in &extent_data.items {
        let (ino, logical) = decode_extent_key(key).map_err(|e| format!("repair refused: {e}"))?;
        if value.len() != ffs2_core::extent::EXTENT_SIZE {
            return refused(format!("extent ino {ino} logical {logical}: wrong value size"));
        }
        let mut arr = [0u8; ffs2_core::extent::EXTENT_SIZE];
        arr.copy_from_slice(value);
        let mut ext = Extent::decode(&arr)
            .map_err(|e| format!("repair refused: extent ino {ino} logical {logical}: {e}"))?;
        if !inodes.contains_key(&ino) {
            actions.push(format!(
                "extent tree: removed extent for missing inode {ino} logical {logical} (physical {}..{})",
                ext.physical,
                ext.physical + ext.length as u64
            ));
            extent_changed = true;
            continue;
        }
        let end = ext
            .end()
            .map_err(|e| format!("repair refused: extent ino {ino}: {e}"))?;
        if ext.physical < LOW_RESERVED_BLOCKS || end > backup_start {
            return refused(format!(
                "extent ino {ino} logical {logical}: physical range {}..{end} is outside the data region",
                ext.physical
            ));
        }
        let inode = &inodes[&ino];
        let nblocks = if inode.size == 0 {
            0
        } else {
            inode.size.saturating_add(BLOCK_SIZE as u64 - 1) / BLOCK_SIZE as u64
        };
        let logical_end = Extent::logical_end(logical, ext.length)
            .map_err(|e| format!("repair refused: extent ino {ino}: {e}"))?;
        if logical_end > nblocks {
            return refused(format!(
                "extent ino {ino} logical {logical}: logical range exceeds file size {}",
                inode.size
            ));
        }
        if ext.length > 1 && ext.checksum != 0 {
            ext.checksum = 0;
            actions.push(format!(
                "extent tree: inode {ino} logical {logical}: cleared checksum on a multi-block extent"
            ));
            extent_changed = true;
        }
        if ext.flags & EXTENT_UNWRITTEN != 0 && ext.checksum != 0 {
            ext.checksum = 0;
            actions.push(format!(
                "extent tree: inode {ino} logical {logical}: cleared checksum on an unwritten extent"
            ));
            extent_changed = true;
        }
        extents.push(ExtRec {
            ino,
            logical,
            ext,
        });
    }
    extents.sort_by_key(|e| (e.ino, e.logical));
    for pair in extents.windows(2) {
        if pair[0].ino == pair[1].ino
            && pair[0].logical + pair[0].ext.length as u64 > pair[1].logical
        {
            return refused(format!(
                "inode {}: overlapping or duplicate logical extents at {} and {}",
                pair[0].ino, pair[0].logical, pair[1].logical
            ));
        }
    }

    let mut extents_by_ino: HashMap<u64, Vec<&ExtRec>> = HashMap::new();
    for e in &extents {
        extents_by_ino.entry(e.ino).or_default().push(e);
    }
    let mut inode_changed: HashSet<u64> = HashSet::new();
    let mut inode_keys: Vec<u64> = inodes.keys().copied().collect();
    inode_keys.sort_unstable();
    for ino in &inode_keys {
        let sum: u64 = extents_by_ino
            .get(ino)
            .map(|v| v.iter().map(|e| e.ext.length as u64).sum())
            .unwrap_or(0);
        let inode = inodes.get_mut(ino).unwrap();
        if inode.blocks != sum {
            actions.push(format!("inode {ino}: blocks {} -> {sum}", inode.blocks));
            inode.blocks = sum;
            inode_changed.insert(*ino);
        }
    }

    // ---- directories ----------------------------------------------------
    let dir_data = tree_data(&data, TREE_DIRECTORY)?;
    let mut dirs: Vec<DirRec> = Vec::new();
    let mut directory_changed = false;
    for (key, value) in &dir_data.items {
        let (dir, hash, name) =
            decode_directory_key(key).map_err(|e| format!("repair refused: {e}"))?;
        let name = name.to_vec();
        if !inodes.contains_key(&dir) {
            actions.push(format!(
                "directory tree: removed entry {:?} under missing inode {dir}",
                String::from_utf8_lossy(&name)
            ));
            directory_changed = true;
            continue;
        }
        if !inodes[&dir].is_dir() {
            return refused(format!(
                "directory tree: entry {:?} is stored under non-directory inode {dir}",
                String::from_utf8_lossy(&name)
            ));
        }
        let mut ent = decode_dir(value, dir)?;
        let target = match inodes.get(&ent.ino) {
            Some(t) => t,
            None => {
                actions.push(format!(
                    "directory tree: removed entry {:?} in inode {dir} (target inode {} does not exist)",
                    String::from_utf8_lossy(&name),
                    ent.ino
                ));
                directory_changed = true;
                continue;
            }
        };
        if ent.ino == 1 || ent.ino == dir {
            return refused(format!(
                "directory inode {dir} entry {:?} links to the root or itself",
                String::from_utf8_lossy(&name)
            ));
        }
        let want = file_type_from_inode(target).ok_or_else(|| {
            format!(
                "repair refused: inode {} has an unknown file type",
                ent.ino
            )
        })?;
        if ent.file_type != want {
            actions.push(format!(
                "directory tree: inode {dir} entry {:?}: type {} -> {want}",
                String::from_utf8_lossy(&name),
                ent.file_type
            ));
            ent.file_type = want;
            directory_changed = true;
        }
        let expected = dir_hash(seed, &sb.uuid.0, &name);
        if expected != hash {
            actions.push(format!(
                "directory tree: inode {dir} entry {:?}: hash 0x{hash:016x} -> 0x{expected:016x}",
                String::from_utf8_lossy(&name)
            ));
            directory_changed = true;
        }
        dirs.push(DirRec {
            dir,
            hash: expected,
            name,
            ent,
        });
    }

    // Derived link counts, parents and reachability.
    let mut incoming: HashMap<u64, Vec<u64>> = HashMap::new();
    let mut child_dirs: HashMap<u64, u32> = HashMap::new();
    for rec in &dirs {
        incoming.entry(rec.ent.ino).or_default().push(rec.dir);
        if rec.ent.file_type == DT_DIR {
            *child_dirs.entry(rec.dir).or_insert(0) += 1;
        }
    }
    for ino in &inode_keys {
        let is_dir = inodes[ino].is_dir();
        let mut new_parent = inodes[ino].parent_ino;
        let new_nlink;
        if *ino == 1 {
            new_parent = 1;
            new_nlink = 2 + child_dirs.get(ino).copied().unwrap_or(0);
        } else if is_dir {
            let parents = incoming.get(ino).cloned().unwrap_or_default();
            if parents.len() != 1 {
                return refused(format!(
                    "directory inode {ino} has {} parent links, expected exactly 1 (lost+found is not implemented)",
                    parents.len()
                ));
            }
            new_parent = parents[0];
            new_nlink = 2 + child_dirs.get(ino).copied().unwrap_or(0);
        } else {
            let links = incoming.get(ino).cloned().unwrap_or_default();
            if links.is_empty() {
                return refused(format!(
                    "inode {ino} is not referenced by any directory (orphan inode; lost+found is not implemented)"
                ));
            }
            new_nlink = links.len() as u32;
            if !links.contains(&new_parent) {
                new_parent = *links.iter().min().unwrap();
            }
        }
        let inode = inodes.get_mut(ino).unwrap();
        if inode.parent_ino != new_parent {
            actions.push(format!("inode {ino}: parent_ino {} -> {new_parent}", inode.parent_ino));
            inode.parent_ino = new_parent;
            inode_changed.insert(*ino);
        }
        if inode.nlink != new_nlink {
            actions.push(format!("inode {ino}: nlink {} -> {new_nlink}", inode.nlink));
            inode.nlink = new_nlink;
            inode_changed.insert(*ino);
        }
    }
    let mut dir_entries: HashMap<u64, Vec<(u64, u8)>> = HashMap::new();
    for rec in &dirs {
        dir_entries
            .entry(rec.dir)
            .or_default()
            .push((rec.ent.ino, rec.ent.file_type));
    }
    let mut reachable: HashSet<u64> = HashSet::new();
    let mut dirs_done: HashSet<u64> = HashSet::new();
    let mut queue = vec![1u64];
    reachable.insert(1);
    dirs_done.insert(1);
    while let Some(dir) = queue.pop() {
        if let Some(entries) = dir_entries.get(&dir) {
            for &(ino, file_type) in entries {
                reachable.insert(ino);
                if file_type == DT_DIR {
                    if !dirs_done.insert(ino) {
                        return refused(format!(
                            "directory inode {ino} is reachable through more than one parent (cycle or hardlink)"
                        ));
                    }
                    queue.push(ino);
                }
            }
        }
    }
    for ino in &inode_keys {
        if !reachable.contains(ino) {
            return refused(format!(
                "inode {ino} is unreachable from the root directory (lost+found is not implemented)"
            ));
        }
    }

    // ---- allocation map -------------------------------------------------
    let mut tree_sorted: Vec<u64> = tree_blocks.iter().copied().collect();
    tree_sorted.sort_unstable();
    let mut all_data: BTreeSet<u64> = BTreeSet::new();
    let mut data_refs: BTreeMap<u64, u32> = BTreeMap::new();
    let mut written: HashSet<u64> = HashSet::new();
    let mut unwritten: HashSet<u64> = HashSet::new();
    let mut inline_crc: HashMap<u64, u32> = HashMap::new();
    for e in &extents {
        if let Some(b) = interval_overlaps_tree(
            e.ext.physical,
            e.ext.physical + e.ext.length as u64,
            &tree_sorted,
        ) {
            return refused(format!(
                "extent ino {} logical {} overlaps metadata tree block {b}",
                e.ino, e.logical
            ));
        }
        let is_unwritten = e.ext.flags & EXTENT_UNWRITTEN != 0;
        for p in e.ext.physical..e.ext.physical + e.ext.length as u64 {
            all_data.insert(p);
            *data_refs.entry(p).or_insert(0) += 1;
            if is_unwritten {
                if written.contains(&p) {
                    return refused(format!(
                        "data block {p} is referenced by both written and unwritten extents"
                    ));
                }
                unwritten.insert(p);
            } else {
                if unwritten.contains(&p) {
                    return refused(format!(
                        "data block {p} is referenced by both written and unwritten extents"
                    ));
                }
                written.insert(p);
            }
        }
        if e.ext.length == 1 && !is_unwritten && e.ext.checksum != 0 {
            match inline_crc.insert(e.ext.physical, e.ext.checksum) {
                Some(old) if old != e.ext.checksum => {
                    return refused(format!(
                        "data block {}: shared extents disagree on the inline checksum",
                        e.ext.physical
                    ))
                }
                _ => {}
            }
        }
    }

    for b in &tree_blocks {
        if let Some(p) = all_data.get(b) {
            return refused(format!("block {p} is both a metadata tree block and a data block"));
        }
    }

    let mut allocated: BTreeSet<u64> = tree_blocks.iter().copied().collect();
    allocated.extend(all_data.iter().copied());
    let runs = free_runs(&allocated, LOW_RESERVED_BLOCKS, backup_start);
    let desired_free = free_items(&runs)?;
    let old_free_sig = free_signature(&tree_data(&data, TREE_FREE)?.items);
    let new_free_sig = free_signature(&desired_free);
    let free_changed = old_free_sig != new_free_sig;
    if free_changed {
        let new_blocks: u64 = runs.iter().map(|r| r.1).sum();
        match &old_free_sig {
            Some(sig) => {
                let old_blocks: u64 = sig.iter().map(|e| e.1 as u64).sum();
                actions.push(format!(
                    "free tree: rebuilt {} -> {} extent(s), free blocks {old_blocks} -> {new_blocks}",
                    sig.len(),
                    runs.len()
                ));
            }
            None => actions.push(format!(
                "free tree: rebuilt (previous entries malformed or flagged) -> {} extent(s), free blocks {new_blocks}",
                runs.len()
            )),
        }
    }

    // ---- refcounts ------------------------------------------------------
    let mut desired_refs: BTreeMap<u64, u32> = BTreeMap::new();
    for b in &tree_blocks {
        desired_refs.insert(*b, 1);
    }
    for (b, count) in &data_refs {
        *desired_refs.entry(*b).or_insert(0) += *count;
    }
    let (old_refs, old_refs_valid) = refcount_map(&tree_data(&data, TREE_REFCOUNT)?.items);
    let refcount_changed = !old_refs_valid || old_refs != desired_refs;
    if refcount_changed {
        let mut corrected = 0usize;
        for (block, count) in &desired_refs {
            if old_refs.get(block) != Some(count) {
                corrected += 1;
            }
        }
        for block in old_refs.keys() {
            if !desired_refs.contains_key(block) {
                corrected += 1;
            }
        }
        let malformed = if old_refs_valid { "" } else { " (previous entries malformed)" };
        actions.push(format!(
            "refcount tree: rebuilt {} -> {} covered block(s), {corrected} block count(s) corrected{malformed}",
            old_refs.len(),
            desired_refs.len()
        ));
    }
    let desired_ref_items = if refcount_changed {
        refcount_items(&desired_refs)?
    } else {
        item_vec(&tree_data(&data, TREE_REFCOUNT)?.items)
    };

    // ---- checksums ------------------------------------------------------
    let old_crc_map = checksum_map(&tree_data(&data, TREE_CHECKSUM)?.items, backup_start)?;
    let mut desired_crc: BTreeMap<u64, u32> = BTreeMap::new();
    let mut data_buf: Block = [0u8; BLOCK_SIZE];
    let mut crc_changed = false;
    let mut sorted_written: Vec<u64> = written.iter().copied().collect();
    sorted_written.sort_unstable();
    for &block in &sorted_written {
        read_block(dev, block, &mut data_buf)
            .map_err(|e| format!("repair refused: data block {block}: {e}"))?;
        let computed = crc32c_seeded(seed, &data_buf);
        let packed = old_crc_map.get(&block).copied();
        let inline = inline_crc.get(&block).copied();
        let packed_ok = packed == Some(computed);
        let inline_ok = inline == Some(computed);
        if !packed_ok && !inline_ok {
            return refused(format!(
                "data block {block}: computed CRC32C 0x{computed:08x} matches neither the packed checksum {} nor the inline extent checksum {} (unique data corruption is not repairable)",
                packed
                    .map(|v| format!("0x{v:08x}"))
                    .unwrap_or_else(|| "missing".to_string()),
                inline
                    .map(|v| format!("0x{v:08x}"))
                    .unwrap_or_else(|| "missing".to_string())
            ));
        }
        if !packed_ok {
            actions.push(format!(
                "checksum tree: data block {block}: {} -> 0x{computed:08x} (inline extent checksum matched)",
                packed
                    .map(|v| format!("0x{v:08x}"))
                    .unwrap_or_else(|| "missing".to_string())
            ));
            crc_changed = true;
        }
        // At least one copy agreed with the data, so the data block is good.
        // Make every single-block extent for this physical block carry the
        // value computed from the data (this also repairs a missing inline
        // checksum when the packed copy is authoritative).
        if !(packed_ok && inline_ok) {
            for e in &mut extents {
                if e.ext.physical == block && e.ext.length == 1 && e.ext.checksum != computed {
                    actions.push(format!(
                        "extent tree: inode {} logical {}: inline checksum 0x{:08x} -> 0x{computed:08x} (packed checksum matched)",
                        e.ino, e.logical, e.ext.checksum
                    ));
                    e.ext.checksum = computed;
                    extent_changed = true;
                }
            }
        }
        desired_crc.insert(block, computed);
    }
    // Checksums for unwritten data blocks are optional; preserve valid old
    // entries instead of deleting harmless bytes.
    for (&block, &crc) in &old_crc_map {
        if unwritten.contains(&block) {
            desired_crc.insert(block, crc);
        } else if !all_data.contains(&block) {
            actions.push(format!(
                "checksum tree: removed entry for unallocated block {block}"
            ));
            crc_changed = true;
        }
    }
    if !crc_changed && old_crc_map != desired_crc {
        crc_changed = true;
    }
    if crc_changed {
        actions.push(format!(
            "checksum tree: rebuilt {} -> {} data block checksum(s)",
            old_crc_map.len(),
            desired_crc.len()
        ));
    }
    let desired_crc_items = if crc_changed {
        checksum_items(&desired_crc, backup_start)?
    } else {
        item_vec(&tree_data(&data, TREE_CHECKSUM)?.items)
    };

    // ---- collect changed trees -----------------------------------------
    let mut trees = Vec::new();
    if !inode_changed.is_empty() {
        let items = build_inode_items(&inodes, &tree_data(&data, TREE_INODE)?.items, &inode_changed, seed)?;
        if let Some(p) = plan_tree(&data, TREE_INODE, items)? {
            trees.push(p);
        }
    }
    if extent_changed {
        let items = build_extent_tree(&extents, true, &tree_data(&data, TREE_EXTENT)?.items, seed)?;
        if let Some(p) = plan_tree(&data, TREE_EXTENT, items)? {
            trees.push(p);
        }
    }
    if directory_changed {
        let items = build_directory_items(
            &dirs,
            true,
            &tree_data(&data, TREE_DIRECTORY)?.items,
            seed,
            &sb.uuid.0,
        )?;
        if let Some(p) = plan_tree(&data, TREE_DIRECTORY, items)? {
            trees.push(p);
        }
    }
    if free_changed {
        if let Some(p) = plan_tree(&data, TREE_FREE, desired_free)? {
            trees.push(p);
        }
    }
    if refcount_changed {
        if let Some(p) = plan_tree(&data, TREE_REFCOUNT, desired_ref_items)? {
            trees.push(p);
        }
    }
    if crc_changed {
        if let Some(p) = plan_tree(&data, TREE_CHECKSUM, desired_crc_items)? {
            trees.push(p);
        }
    }
    trees.sort_by_key(|t| t.tree_id);

    Ok(RepairPlan {
        sb,
        selected_index,
        changed_pairs,
        trees,
        actions,
    })
}

fn interval_overlaps_tree(start: u64, end: u64, sorted: &[u64]) -> Option<u64> {
    let idx = sorted.partition_point(|&b| b < start);
    if idx < sorted.len() && sorted[idx] < end {
        Some(sorted[idx])
    } else {
        None
    }
}

fn apply_plan(dev: &mut FileDevice, plan: &RepairPlan) -> Result<(), String> {
    let seed = plan.sb.checksum_seed;
    if !plan.changed_pairs.is_empty() {
        let mut buf: Block = [0u8; BLOCK_SIZE];
        plan.sb.encode(&mut buf);
        for &i in &plan.changed_pairs {
            let primary = i as u64;
            let backup = plan.sb.total_blocks - PRIMARY_SLOTS + i as u64;
            ffs2_core::block::write_block(dev, primary, &buf)
                .map_err(|e| format!("repair refused: writing superblock slot {i}: {e}"))?;
            ffs2_core::block::write_block(dev, backup, &buf)
                .map_err(|e| format!("repair refused: writing backup slot {i}: {e}"))?;
        }
    }
    for tree in &plan.trees {
        rebuild_tree_in_place(dev, tree, seed)?;
    }
    dev.flush()
        .map_err(|e| format!("repair refused: flush failed: {e}"))
}

fn temp_path(path: &Path) -> Result<PathBuf, String> {
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let name = path
        .file_name()
        .ok_or_else(|| format!("repair refused: {} has no file name", path.display()))?
        .to_string_lossy();
    Ok(parent.join(format!(
        ".{name}.ffs2-repair-{}.tmp",
        std::process::id()
    )))
}

/// Repair `path` (or validate the repair plan only when `dry_run` is set).
///
/// The original file is never opened for writing. All work happens on a
/// same-directory temporary copy which is strict-checked and then renamed over
/// the original only after every write and the final check succeeded.
pub fn repair_path(path: &str, dry_run: bool) -> Result<RepairReport, String> {
    let path_obj = Path::new(path);
    let meta = std::fs::metadata(path_obj)
        .map_err(|e| format!("cannot stat {path}: {e}"))?;
    if meta.len() % BLOCK_SIZE as u64 != 0 {
        return err(format!(
            "image size {} is not a multiple of {BLOCK_SIZE}",
            meta.len()
        ));
    }
    let tmp = temp_path(path_obj)?;
    let _ = std::fs::remove_file(&tmp);
    std::fs::copy(path_obj, &tmp)
        .map_err(|e| format!("cannot copy {path} to {}: {e}", tmp.display()))?;

    let result = repair_copy(path_obj, &tmp, path, dry_run);
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

fn repair_copy(
    path: &Path,
    tmp: &Path,
    label: &str,
    dry_run: bool,
) -> Result<RepairReport, String> {
    let mut dev = FileDevice::open_rw(tmp)
        .map_err(|e| format!("cannot open {}: {e}", tmp.display()))?;
    let len_bytes = dev.len_bytes();
    let plan = analyze(&mut dev, label, len_bytes)?;
    let actions = plan.actions.clone();
    let changed = !actions.is_empty() || !plan.changed_pairs.is_empty();
    if changed {
        apply_plan(&mut dev, &plan)?;
    } else {
        dev.flush()
            .map_err(|e| format!("repair refused: flush failed: {e}"))?;
    }
    drop(dev);

    let summary = check_path(
        tmp.to_str()
            .ok_or_else(|| "repair refused: temporary path is not UTF-8".to_string())?,
        Options::default(),
    )
    .map_err(|e| {
        if changed {
            format!("bounded repair did not converge; strict check failed: {e}")
        } else {
            format!("no bounded repair applies; strict check failed: {e}")
        }
    })?;

    if !changed {
        let _ = std::fs::remove_file(tmp);
        return Ok(RepairReport {
            image: label.to_string(),
            bytes: len_bytes,
            blocks: summary.blocks,
            selected_index: plan.selected_index,
            selected_sequence: plan.sb.sequence,
            selected_generation: plan.sb.generation,
            dry_run,
            actions,
            check: Some(summary),
        });
    }

    if dry_run {
        let _ = std::fs::remove_file(tmp);
        return Ok(RepairReport {
            image: label.to_string(),
            bytes: len_bytes,
            blocks: summary.blocks,
            selected_index: plan.selected_index,
            selected_sequence: plan.sb.sequence,
            selected_generation: plan.sb.generation,
            dry_run: true,
            actions,
            check: Some(summary),
        });
    }

    // Make the fully checked temporary file durable before publishing it.
    {
        let f = std::fs::OpenOptions::new()
            .read(true)
            .open(tmp)
            .map_err(|e| format!("cannot reopen repaired image: {e}"))?;
        f.sync_all()
            .map_err(|e| format!("cannot fsync repaired image: {e}"))?;
    }
    std::fs::rename(tmp, path)
        .map_err(|e| format!("cannot rename repaired image into place: {e}"))?;
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            if let Ok(dir) = std::fs::File::open(parent) {
                let _ = dir.sync_all();
            }
        }
    }
    Ok(RepairReport {
        image: label.to_string(),
        bytes: len_bytes,
        blocks: summary.blocks,
        selected_index: plan.selected_index,
        selected_sequence: plan.sb.sequence,
        selected_generation: plan.sb.generation,
        dry_run: false,
        actions,
        check: Some(summary),
    })
}
