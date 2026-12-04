//! FerrumFS2 host checker library and `--check` / `--recover` / `--repair`
//! implementation.
//!
//! Strict mode requires all eight superblock slots to be valid and checks every
//! tree, inode, extent, directory, free range, refcount and data checksum.
//! `--recover` selects the highest valid generation, ignores invalid slots as
//! torn/uncommitted, and validates the selected generation completely.
//! `--repair` is a bounded derived-metadata repair on an atomic temporary copy;
//! see `repair.rs`.  It is not a general fsck, does not reconstruct unique data
//! or corrupt B-tree nodes, and never changes the tree node count.

mod repair;

pub use repair::{repair_path, RepairReport};

use std::collections::{HashMap, HashSet};
use std::vec::Vec;

use ffs2_core::block::{read_block, Block, BlockDevice, BLOCK_SIZE};
use ffs2_core::checksum::{ChecksumItem, CHECKSUM_BLOCKS};
use ffs2_core::crc::crc32c_seeded;
use ffs2_core::directory::{dir_hash, file_type_from_inode, DirEntry, DT_DIR};
use ffs2_core::error::Error;
use ffs2_core::extent::{Extent, EXTENT_UNWRITTEN};
use ffs2_core::free_space::FreeExtent;
use ffs2_core::host::FileDevice;
use ffs2_core::inode::{Inode, INODE_RECORD_SIZE};
use ffs2_core::key::{
    cmp_keys, decode_checksum_key, decode_directory_key, decode_extent_key, decode_inode_key,
    decode_quota_key, decode_root_key, decode_snapshot_key, decode_xattr_key, tree_name,
    TREE_CHECKSUM, TREE_DIRECTORY, TREE_EXTENT, TREE_FREE, TREE_INODE, TREE_QUOTA, TREE_REFCOUNT,
    TREE_ROOT, TREE_SNAPSHOT, TREE_XATTR,
};
use ffs2_core::mem::MemDevice;
use ffs2_core::node::NodeView;
use ffs2_core::refcount::Refcount;
use ffs2_core::root::RootEntry;
use ffs2_core::snapshot::{
    collect_pins, SnapshotRecord, SNAPSHOT_RECORD_SIZE, SNAPSHOT_STATE_LIVE,
};
use ffs2_core::superblock::{
    Superblock, BACKUP_RESERVE_BLOCKS, FLAG_CLEAN, FLAG_ERROR, LOW_RESERVED_BLOCKS, PRIMARY_SLOTS,
};
use ffs2_core::xattr::{acl_kind, decode_record, XATTR_RECORD_MAX};
use ffs2_core::acl::PosixAcl;

#[derive(Clone, Copy, Debug, Default)]
pub struct Options {
    /// Tolerate invalid superblock slots and validate the highest valid
    /// generation. Used by crash replay; strict `--check` stays the default.
    pub recover: bool,
}

#[derive(Clone, Debug, Default)]
pub struct Summary {
    pub image: String,
    pub bytes: u64,
    pub blocks: u64,
    pub valid_slots: usize,
    pub invalid_slots: Vec<(usize, String)>,
    pub recover_mode: bool,
    pub selected_index: usize,
    pub selected_backup: bool,
    pub selected_sequence: u64,
    pub selected_generation: u64,
    pub tree_blocks: usize,
    pub inodes: usize,
    pub directories: usize,
    pub extents: usize,
    pub data_blocks: usize,
    pub free_blocks: u64,
    pub refcounts: usize,
    pub checksums: usize,
    pub snapshots: usize,
    pub xattrs: usize,
    pub quotas: usize,
}

impl Summary {
    /// The stable human-readable output used by the CLI and the Python tests.
    pub fn lines(&self) -> Vec<String> {
        let mut out = Vec::new();
        out.push(format!(
            "fsck.ffs2: image {} ({} bytes, {} blocks)",
            self.image, self.bytes, self.blocks
        ));
        if self.recover_mode || !self.invalid_slots.is_empty() {
            out.push(format!(
                "fsck.ffs2: superblock: {}/8 slots valid, selected slot {} ({}) sequence {} generation {} (recovered)",
                self.valid_slots,
                self.selected_index,
                if self.selected_backup { "backup" } else { "primary" },
                self.selected_sequence,
                self.selected_generation
            ));
            for (index, why) in &self.invalid_slots {
                out.push(format!(
                    "fsck.ffs2: recover: slot {index} ignored as torn/uncommitted: {why}"
                ));
            }
        } else {
            out.push(format!(
                "fsck.ffs2: superblock: {}/8 slots valid, selected slot {} ({}) sequence {} generation {}",
                self.valid_slots,
                self.selected_index,
                if self.selected_backup { "backup" } else { "primary" },
                self.selected_sequence,
                self.selected_generation
            ));
        }
        out.push(format!(
            "fsck.ffs2: trees: root inode extent directory free checksum refcount xattr snapshot quota ({} tree blocks)",
            self.tree_blocks
        ));
        out.push(format!(
            "fsck.ffs2: inodes {}, directories {}, extents {}, data blocks {}, free blocks {}, refcounts {}, checksums {}, snapshots {}, xattrs {}, quotas {}",
            self.inodes,
            self.directories,
            self.extents,
            self.data_blocks,
            self.free_blocks,
            self.refcounts,
            self.checksums,
            self.snapshots,
            self.xattrs,
            self.quotas
        ));
        out.push("fsck.ffs2: clean".to_string());
        out
    }
}

#[derive(Debug)]
struct CheckError(String);

impl core::fmt::Display for CheckError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<String> for CheckError {
    fn from(s: String) -> Self {
        CheckError(s)
    }
}

impl From<&str> for CheckError {
    fn from(s: &str) -> Self {
        CheckError(s.to_string())
    }
}

impl From<Error> for CheckError {
    fn from(e: Error) -> Self {
        CheckError(e.to_string())
    }
}

type CheckResult<T> = core::result::Result<T, CheckError>;

fn err<T>(msg: impl Into<String>) -> CheckResult<T> {
    Err(CheckError(msg.into()))
}

struct Ctx {
    seed: u32,
    total: u64,
    backup_start: u64,
}

#[derive(Clone)]
struct SlotRecord {
    index: usize,
    backup: bool,
    sequence: u64,
    generation: u64,
}

fn read_superblock_ring<D: BlockDevice>(
    dev: &mut D,
    len_bytes: u64,
    recover: bool,
) -> CheckResult<(Superblock, Vec<SlotRecord>, Vec<(usize, String)>)> {
    if len_bytes % BLOCK_SIZE as u64 != 0 {
        return err(format!(
            "image size {len_bytes} is not a multiple of {BLOCK_SIZE}"
        ));
    }
    if dev.block_count() == 0 {
        return err("empty image");
    }
    let mut decoded: Vec<Option<Superblock>> = vec![None; 8];
    let mut invalid: Vec<(usize, String)> = Vec::new();
    let mut raw: [Block; 8] = [[0u8; BLOCK_SIZE]; 8];

    // The backup ring requires total_blocks, so read the primaries first and
    // use the first decodable one to locate the backups.
    for i in 0..PRIMARY_SLOTS as usize {
        let mut buf: Block = [0u8; BLOCK_SIZE];
        if let Err(e) = read_block(dev, i as u64, &mut buf) {
            if recover {
                invalid.push((i, e.to_string()));
                continue;
            }
            return err(format!("superblock slot {i}: {e}"));
        }
        raw[i] = buf;
        match Superblock::decode(&buf) {
            Ok(sb) => decoded[i] = Some(sb),
            Err(e) => {
                if recover {
                    invalid.push((i, e.to_string()));
                } else {
                    return err(format!("superblock slot {i}: {e}"));
                }
            }
        }
    }
    let total = decoded
        .iter()
        .flatten()
        .next()
        .map(|s| s.total_blocks)
        .ok_or_else(|| CheckError("no readable superblock slot".into()))?;
    if total < 2048 {
        return err("superblock total_blocks is below 8 MiB");
    }
    if dev.block_count() < total {
        return err(format!(
            "image has {} blocks but superblock total_blocks is {total}",
            dev.block_count()
        ));
    }
    let backup_lba = total - PRIMARY_SLOTS;
    for i in 0..PRIMARY_SLOTS as usize {
        let idx = PRIMARY_SLOTS as usize + i;
        let lba = backup_lba + i as u64;
        let mut buf: Block = [0u8; BLOCK_SIZE];
        if let Err(e) = read_block(dev, lba, &mut buf) {
            if recover {
                invalid.push((idx, e.to_string()));
                continue;
            }
            return err(format!("superblock slot {idx} (backup): {e}"));
        }
        raw[idx] = buf;
        match Superblock::decode(&buf) {
            Ok(sb) => decoded[idx] = Some(sb),
            Err(e) => {
                if recover {
                    invalid.push((idx, e.to_string()));
                } else {
                    return err(format!("superblock slot {idx} (backup): {e}"));
                }
            }
        }
    }
    if !recover {
        for i in 0..PRIMARY_SLOTS as usize {
            if raw[i] != raw[i + PRIMARY_SLOTS as usize] {
                return err(format!(
                    "superblock slot pair {i}: primary and backup differ (torn or interrupted commit)"
                ));
            }
        }
    }

    let first = decoded
        .iter()
        .flatten()
        .next()
        .ok_or_else(|| CheckError("no valid superblock slot".into()))?;
    let mut records: Vec<SlotRecord> = Vec::new();
    for i in 0..8 {
        let sb = match decoded[i].as_ref() {
            Some(sb) => sb,
            None => continue,
        };
        if sb.uuid != first.uuid
            || sb.total_blocks != first.total_blocks
            || sb.block_size != first.block_size
            || sb.version != first.version
            || sb.checksum_seed != first.checksum_seed
            || sb.features_incompat != first.features_incompat
        {
            return err(format!(
                "superblock slot {i}: identity fields disagree with slot {}",
                records.first().map(|r| r.index).unwrap_or(0)
            ));
        }
        sb.ensure_supported()
            .map_err(|e| CheckError(format!("superblock slot {i}: {e}")))?;
        sb.label_str()
            .map_err(|e| CheckError(format!("superblock slot {i}: {e}")))?;
        if sb.flags & FLAG_ERROR != 0 {
            return err(format!("superblock slot {i}: filesystem is marked with an I/O error"));
        }
        if sb.flags & FLAG_CLEAN == 0 {
            return err(format!("superblock slot {i}: filesystem is not marked clean"));
        }
        if sb.root_tree < LOW_RESERVED_BLOCKS
            || sb.root_tree >= sb.total_blocks - BACKUP_RESERVE_BLOCKS
        {
            return err(format!(
                "superblock slot {i}: root_tree block {} is out of range",
                sb.root_tree
            ));
        }
        let backup = i >= PRIMARY_SLOTS as usize;
        records.push(SlotRecord {
            index: i,
            backup,
            sequence: sb.sequence,
            generation: sb.generation,
        });
    }

    if !recover && !invalid.is_empty() {
        return err(format!(
            "{} of 8 superblock slots are invalid; use --recover for crash replay",
            invalid.len()
        ));
    }
    if !recover && records.len() != 8 {
        return err(format!("only {}/8 superblock slots are valid", records.len()));
    }

    let mut best = 0usize;
    for i in 1..records.len() {
        if records[i].sequence > records[best].sequence {
            best = i;
        }
    }
    let selected = records[best].clone();
    let sb = decoded[selected.index].ok_or_else(|| CheckError("selected slot vanished".into()))?;
    sb.validate_geometry(dev.block_count())
        .map_err(|e| CheckError(e.to_string()))?;
    // The selected generation must not be older than a retained generation.
    if sb.generation < sb.oldest_live_gen {
        return err(format!(
            "selected generation {} is below oldest_live_gen {} (generation-pinned fallback refused)",
            sb.generation, sb.oldest_live_gen
        ));
    }
    Ok((sb, records, invalid))
}

type Item = (Vec<u8>, Vec<u8>);

fn walk_node<D: BlockDevice>(
    dev: &mut D,
    ctx: &Ctx,
    tree_id: u8,
    block: u64,
    expected_level: Option<u8>,
    max_gen: u64,
    root_gen: u64,
    is_root: bool,
    visited: &mut HashSet<u64>,
    tree_blocks: &mut HashSet<u64>,
    order: &mut Vec<u64>,
    items: &mut Vec<Item>,
) -> CheckResult<Vec<u8>> {
    if block < LOW_RESERVED_BLOCKS || block >= ctx.backup_start {
        return err(format!(
            "tree {} block {block} is outside the metadata region",
            tree_name(tree_id)
        ));
    }
    if !visited.insert(block) {
        return err(format!(
            "tree {} block {block} is referenced more than once (cycle or cross-link)",
            tree_name(tree_id)
        ));
    }
    tree_blocks.insert(block);
    order.push(block);
    let mut buf: Block = [0u8; BLOCK_SIZE];
    read_block(dev, block, &mut buf).map_err(|e| CheckError(e.to_string()))?;
    let node = NodeView::parse_seeded(&buf, tree_id, ctx.seed)
        .map_err(|e| CheckError(format!("tree {} block {block}: {e}", tree_name(tree_id))))?;
    if node.owner() != 0 {
        return err(format!(
            "tree {} block {block}: owner is {} (live nodes must be 0)",
            tree_name(tree_id),
            node.owner()
        ));
    }
    if node.generation() == 0 {
        return err(format!(
            "tree {} block {block}: generation is zero",
            tree_name(tree_id)
        ));
    }
    if is_root {
        if node.generation() != root_gen {
            return err(format!(
                "tree {} block {block}: root generation {} does not match root entry {}",
                tree_name(tree_id),
                node.generation(),
                root_gen
            ));
        }
    } else if node.generation() > max_gen {
        return err(format!(
            "tree {} block {block}: generation {} is newer than its parent {}",
            tree_name(tree_id),
            node.generation(),
            max_gen
        ));
    }
    let level = node.level();
    if let Some(want) = expected_level {
        if level != want {
            return err(format!(
                "tree {} block {block}: level {level}, expected {want}",
                tree_name(tree_id)
            ));
        }
    }
    if node.len() == 0 {
        if expected_level.is_some() {
            return err(format!(
                "tree {} block {block}: non-root empty node",
                tree_name(tree_id)
            ));
        }
        return Ok(Vec::new());
    }
    if level == 0 {
        for i in 0..node.len() {
            let (k, v) = node
                .item(i)
                .map_err(|e| CheckError(format!("tree {} block {block}: {e}", tree_name(tree_id))))?;
            items.push((k.to_vec(), v.to_vec()));
        }
        return Ok(node.first_key()?.to_vec());
    }

    for i in 0..node.len() {
        let child = node
            .child(i)
            .map_err(|e| CheckError(format!("tree {} block {block}: {e}", tree_name(tree_id))))?;
        let key = node
            .key(i)
            .map_err(|e| CheckError(format!("tree {} block {block}: {e}", tree_name(tree_id))))?
            .to_vec();
        let child_first = walk_node(
            dev,
            ctx,
            tree_id,
            child,
            Some(level - 1),
            node.generation(),
            root_gen,
            false,
            visited,
            tree_blocks,
            order,
            items,
        )?;
        if child_first.is_empty() {
            return err(format!(
                "tree {} block {block}: child {child} is empty",
                tree_name(tree_id)
            ));
        }
        if cmp_keys(tree_id, &key, &child_first) != core::cmp::Ordering::Equal {
            return err(format!(
                "tree {} block {block}: separator key does not match child {child} first key",
                tree_name(tree_id)
            ));
        }
    }
    Ok(node.first_key()?.to_vec())
}

fn walk_tree<D: BlockDevice>(
    dev: &mut D,
    ctx: &Ctx,
    tree_id: u8,
    root: u64,
    root_gen: u64,
    visited: &mut HashSet<u64>,
    tree_blocks: &mut HashSet<u64>,
) -> CheckResult<Vec<Item>> {
    let mut order = Vec::new();
    walk_tree_order(
        dev,
        ctx,
        tree_id,
        root,
        root_gen,
        visited,
        tree_blocks,
        &mut order,
    )
}

/// Same validation walk as [`walk_tree`], additionally returning the tree's
/// block numbers in pre-order (root first). Used by the bounded repair path,
/// which reuses exactly the node blocks it already owns.
fn walk_tree_order<D: BlockDevice>(
    dev: &mut D,
    ctx: &Ctx,
    tree_id: u8,
    root: u64,
    root_gen: u64,
    visited: &mut HashSet<u64>,
    tree_blocks: &mut HashSet<u64>,
    order: &mut Vec<u64>,
) -> CheckResult<Vec<Item>> {
    let mut items = Vec::new();
    walk_node(
        dev,
        ctx,
        tree_id,
        root,
        None,
        root_gen,
        root_gen,
        true,
        visited,
        tree_blocks,
        order,
        &mut items,
    )?;

    for pair in items.windows(2) {
        match cmp_keys(tree_id, &pair[0].0, &pair[1].0) {
            core::cmp::Ordering::Less => {}
            core::cmp::Ordering::Equal => {
                return err(format!(
                    "tree {}: duplicate key across leaves",
                    tree_name(tree_id)
                ))
            }
            core::cmp::Ordering::Greater => {
                return err(format!("tree {}: keys out of order", tree_name(tree_id)))
            }
        }
    }
    Ok(items)
}

fn interval_overlaps_tree(
    start: u64,
    end: u64,
    sorted_tree_blocks: &[u64],
) -> Option<u64> {
    let idx = sorted_tree_blocks.partition_point(|&b| b < start);
    if idx < sorted_tree_blocks.len() && sorted_tree_blocks[idx] < end {
        Some(sorted_tree_blocks[idx])
    } else {
        None
    }
}

fn check_device<D: BlockDevice>(
    dev: &mut D,
    len_bytes: u64,
    image: &str,
    opts: Options,
) -> CheckResult<Summary> {
    let (sb, slots, invalid) = read_superblock_ring(dev, len_bytes, opts.recover)?;
    if !opts.recover && slots.len() != 8 {
        return err(format!("only {}/8 superblock slots are valid", slots.len()));
    }
    let ctx = Ctx {
        seed: sb.checksum_seed,
        total: sb.total_blocks,
        backup_start: sb.total_blocks - BACKUP_RESERVE_BLOCKS,
    };
    let mut selected_idx = 0usize;
    for (i, s) in slots.iter().enumerate() {
        if s.sequence > slots[selected_idx].sequence {
            selected_idx = i;
        }
    }

    let mut visited = HashSet::new();
    let mut tree_blocks = HashSet::new();

    // Root tree and its entries.
    let root_items = walk_tree(
        dev,
        &ctx,
        TREE_ROOT,
        sb.root_tree,
        sb.generation,
        &mut visited,
        &mut tree_blocks,
    )?;
    if root_items.is_empty() {
        return err("root tree is empty");
    }
    let mut roots: HashMap<u8, RootEntry> = HashMap::new();
    for (key, value) in &root_items {
        let id = decode_root_key(key).map_err(|e| CheckError(e.to_string()))?;
        if id == TREE_ROOT {
            return err("root tree lists itself");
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
            return err(format!("root tree lists unsupported tree id {id}"));
        }
        let entry = RootEntry::decode(value).map_err(|e| CheckError(e.to_string()))?;
        if entry.generation == 0 || entry.generation > sb.generation {
            return err(format!(
                "tree {id}: root generation {} is outside 1..={}",
                entry.generation, sb.generation
            ));
        }
        if roots.insert(id, entry).is_some() {
            return err(format!("root tree has a duplicate entry for tree {id}"));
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
            return err(format!("root tree is missing tree {id} ({})", tree_name(id)));
        }
    }
    let mut tree_items: HashMap<u8, Vec<Item>> = HashMap::new();
    for id in [
        TREE_INODE,
        TREE_EXTENT,
        TREE_DIRECTORY,
        TREE_FREE,
        TREE_CHECKSUM,
        TREE_REFCOUNT,
    ] {
        let entry = roots[&id];
        let items = walk_tree(
            dev,
            &ctx,
            id,
            entry.root,
            entry.generation,
            &mut visited,
            &mut tree_blocks,
        )?;
        tree_items.insert(id, items);
    }
    if let Some(entry) = roots.get(&TREE_XATTR).copied() {
        let items = walk_tree(
            dev,
            &ctx,
            TREE_XATTR,
            entry.root,
            entry.generation,
            &mut visited,
            &mut tree_blocks,
        )?;
        tree_items.insert(TREE_XATTR, items);
    }
    if let Some(entry) = roots.get(&TREE_QUOTA).copied() {
        let items = walk_tree(
            dev,
            &ctx,
            TREE_QUOTA,
            entry.root,
            entry.generation,
            &mut visited,
            &mut tree_blocks,
        )?;
        tree_items.insert(TREE_QUOTA, items);
    }

    // ---- snapshots --------------------------------------------------------
    // Tree 8 records are live metadata.  Decode them, reject duplicates and
    // non-live records, then walk the captured trees to compute every block the
    // snapshot graph pins.
    let mut snapshot_records: Vec<SnapshotRecord> = Vec::new();
    let mut pinned_tree: HashSet<u64> = HashSet::new();
    let mut pinned_data: HashSet<u64> = HashSet::new();
    let mut pinned_written: HashSet<u64> = HashSet::new();
    if let Some(entry) = roots.get(&TREE_SNAPSHOT).copied() {
        let items = walk_tree(
            dev,
            &ctx,
            TREE_SNAPSHOT,
            entry.root,
            entry.generation,
            &mut visited,
            &mut tree_blocks,
        )?;
        let mut ids: HashSet<u64> = HashSet::new();
        for (key, value) in &items {
            let id = decode_snapshot_key(key).map_err(|e| CheckError(e.to_string()))?;
            if value.len() != SNAPSHOT_RECORD_SIZE {
                return err(format!("snapshot {id}: record size {}", value.len()));
            }
            let mut buf = [0u8; SNAPSHOT_RECORD_SIZE];
            buf.copy_from_slice(value);
            let rec = SnapshotRecord::decode(&buf, ctx.seed)
                .map_err(|e| CheckError(format!("snapshot {id}: {e}")))?;
            if rec.id != id {
                return err(format!("snapshot {id}: key and record id disagree"));
            }
            if rec.state != SNAPSHOT_STATE_LIVE {
                return err(format!("snapshot {id}: state {} is not live", rec.state));
            }
            if rec.generation > sb.generation {
                return err(format!(
                    "snapshot {id}: generation {} is newer than the superblock {}",
                    rec.generation, sb.generation
                ));
            }
            if !ids.insert(id) {
                return err(format!("duplicate snapshot id {id}"));
            }
            snapshot_records.push(rec);
        }
        tree_items.insert(TREE_SNAPSHOT, items);
        let pins = collect_pins(dev, &sb, &snapshot_records)
            .map_err(|e| CheckError(format!("snapshot graph: {e}")))?;
        for b in pins.nodes {
            pinned_tree.insert(b);
        }
        for b in pins.data {
            pinned_data.insert(b);
        }
        for b in pins.written_data {
            pinned_written.insert(b);
        }
    }

    // ---- quota records ----------------------------------------------------
    // Tree 10 records must decode, use a known type, and their usage must not
    // exceed their own hard limits.  fsck does not demand that the stored
    // `used_*` equals the current inode-tree usage: a crash between a data
    // commit and the quota record update leaves the record stale-but-sane,
    // and the mount heals it.  A stored usage above a hard limit is an
    // accounting bug and is rejected.
    let mut quota_count = 0usize;
    if let Some(items) = tree_items.get(&TREE_QUOTA) {
        let mut seen: HashSet<(u8, u64)> = HashSet::new();
        for (key, value) in items {
            quota_count += 1;
            let (quota_type, id) =
                decode_quota_key(key).map_err(|e| CheckError(e.to_string()))?;
            if ffs2_core::quota::QuotaType::from_u8(quota_type).is_none() {
                return err(format!("quota: unknown type {quota_type}"));
            }
            if !seen.insert((quota_type, id)) {
                return err(format!("quota: duplicate {quota_type}/{id}"));
            }
            if value.len() != ffs2_core::quota::QUOTA_RECORD_SIZE {
                return err(format!("quota {quota_type}/{id}: record size {}", value.len()));
            }
            let mut buf = [0u8; ffs2_core::quota::QUOTA_RECORD_SIZE];
            buf.copy_from_slice(value);
            let rec = ffs2_core::quota::QuotaRecord::decode(&buf)
                .map_err(|e| CheckError(format!("quota {quota_type}/{id}: {e}")))?;
            if rec.over_hard() {
                return err(format!(
                    "quota {quota_type}/{id}: stored usage {}B/{}i exceeds a hard limit {}B/{}i",
                    rec.used_bytes, rec.used_inodes, rec.hard_bytes, rec.hard_inodes
                ));
            }
        }
    }

    let mut inodes: HashMap<u64, Inode> = HashMap::new();
    for (key, value) in &tree_items[&TREE_INODE] {
        let ino = decode_inode_key(key).map_err(|e| CheckError(e.to_string()))?;
        let mut arr = [0u8; INODE_RECORD_SIZE];
        if value.len() != INODE_RECORD_SIZE {
            return err(format!("inode {ino}: record size {}", value.len()));
        }
        arr.copy_from_slice(value);
        let inode = Inode::decode(&arr, ctx.seed)
            .map_err(|e| CheckError(format!("inode {ino}: {e}")))?;
        inode
            .validate_local()
            .map_err(|e| CheckError(format!("inode {ino}: {e}")))?;
        if inodes.insert(ino, inode).is_some() {
            return err(format!("duplicate inode {ino}"));
        }
    }
    let root_inode = match inodes.get(&1) {
        Some(i) if i.is_dir() => *i,
        Some(_) => return err("inode 1 exists but is not a directory"),
        None => return err("inode 1 (root directory) is missing"),
    };
    if root_inode.parent_ino != 1 {
        return err(format!("root inode parent is {}, expected 1", root_inode.parent_ino));
    }
    for (ino, inode) in &inodes {
        if *ino != 1 && !inodes.contains_key(&inode.parent_ino) {
            return err(format!(
                "inode {ino}: parent inode {} does not exist",
                inode.parent_ino
            ));
        }
    }

    // ---- extents ----------------------------------------------------------
    let mut extents: Vec<(u64, u64, Extent)> = Vec::new();
    for (key, value) in &tree_items[&TREE_EXTENT] {
        let (ino, logical) = decode_extent_key(key).map_err(|e| CheckError(e.to_string()))?;
        if !inodes.contains_key(&ino) {
            return err(format!("extent for missing inode {ino}"));
        }
        let mut arr = [0u8; ffs2_core::extent::EXTENT_SIZE];
        arr.copy_from_slice(value);
        let ext = Extent::decode(&arr)
            .map_err(|e| CheckError(format!("extent ino {ino} logical {logical}: {e}")))?;
        let end = ext
            .end()
            .map_err(|e| CheckError(format!("extent ino {ino}: {e}")))?;
        if ext.physical < LOW_RESERVED_BLOCKS || end > ctx.backup_start {
            return err(format!(
                "extent ino {ino} logical {logical}: physical range {}..{} is out of range",
                ext.physical, end
            ));
        }
        if ext.length > 1 && ext.checksum != 0 {
            return err(format!(
                "extent ino {ino} logical {logical}: multi-block extent has a single-block checksum"
            ));
        }
        if ext.length == 1 && ext.flags & EXTENT_UNWRITTEN != 0 && ext.checksum != 0 {
            return err(format!(
                "extent ino {ino} logical {logical}: unwritten extent has a checksum"
            ));
        }
        extents.push((ino, logical, ext));
    }
    extents.sort_by_key(|(ino, logical, _)| (*ino, *logical));

    let mut extents_by_ino: HashMap<u64, Vec<(u64, Extent)>> = HashMap::new();
    for (ino, logical, ext) in &extents {
        let e = &inodes[ino];
        let nblocks = e
            .size
            .checked_add(BLOCK_SIZE as u64 - 1)
            .ok_or_else(|| CheckError(format!("extent ino {ino}: file size overflows")))?
            / BLOCK_SIZE as u64;
        let logical_end = Extent::logical_end(*logical, ext.length)
            .map_err(|err| CheckError(format!("extent ino {ino}: {err}")))?;
        if logical_end > nblocks {
            return err(format!(
                "extent ino {ino}: logical range {logical}..{logical_end} exceeds file size {}",
                e.size
            ));
        }
        extents_by_ino
            .entry(*ino)
            .or_default()
            .push((*logical, *ext));
    }
    let mut data_blocks: HashSet<u64> = HashSet::new();
    let mut data_refs: HashMap<u64, u32> = HashMap::new();
    let mut written_blocks: HashSet<u64> = HashSet::new();
    let mut unwritten_blocks: HashSet<u64> = HashSet::new();
    for p in &pinned_written {
        if unwritten_blocks.contains(p) {
            return err(format!(
                "data block {p} is referenced by both written and unwritten extents"
            ));
        }
        written_blocks.insert(*p);
    }
    for p in &pinned_data {
        if written_blocks.contains(p) {
            continue;
        }
        unwritten_blocks.insert(*p);
    }
    for (ino, list) in &extents_by_ino {
        let mut prev_end = 0u64;
        let mut block_sum = 0u64;
        for (i, (logical, ext)) in list.iter().enumerate() {
            if i > 0 && *logical < prev_end {
                return err(format!(
                    "inode {ino}: overlapping or unsorted logical extents at {logical}"
                ));
            }
            prev_end = *logical + ext.length as u64;
            block_sum += ext.length as u64;
            for p in ext.physical..ext.physical + ext.length as u64 {
                data_blocks.insert(p);
                *data_refs.entry(p).or_insert(0) += 1;
                if ext.flags & EXTENT_UNWRITTEN != 0 {
                    if written_blocks.contains(&p) {
                        return err(format!(
                            "data block {p} is referenced by both written and unwritten extents"
                        ));
                    }
                    unwritten_blocks.insert(p);
                } else {
                    if unwritten_blocks.contains(&p) {
                        return err(format!(
                            "data block {p} is referenced by both written and unwritten extents"
                        ));
                    }
                    written_blocks.insert(p);
                }
            }
        }
        let inode = &inodes[ino];
        if inode.blocks != block_sum {
            return err(format!(
                "inode {ino}: blocks={} but extents cover {block_sum}",
                inode.blocks
            ));
        }
    }
    for (ino, inode) in &inodes {
        if !extents_by_ino.contains_key(ino) && inode.blocks != 0 {
            return err(format!(
                "inode {ino}: blocks={} but it has no extents",
                inode.blocks
            ));
        }
    }
    let mut tree_sorted: Vec<u64> = tree_blocks
        .iter()
        .chain(pinned_tree.iter())
        .copied()
        .collect();
    tree_sorted.sort_unstable();
    tree_sorted.dedup();
    for (ino, _, ext) in &extents {
        if let Some(b) = interval_overlaps_tree(ext.physical, ext.physical + ext.length as u64, &tree_sorted) {
            return err(format!(
                "extent ino {ino} physical {}..{} overlaps metadata tree block {b}",
                ext.physical,
                ext.physical + ext.length as u64
            ));
        }
    }
    for b in &pinned_data {
        if tree_blocks.contains(b) || pinned_tree.contains(b) {
            return err(format!(
                "snapshot data block {b} overlaps metadata"
            ));
        }
    }
    for b in &data_blocks {
        if pinned_tree.contains(b) {
            return err(format!(
                "live data block {b} overlaps snapshot metadata"
            ));
        }
    }

    // ---- directories ------------------------------------------------------
    struct DirRec {
        ent: DirEntry,
    }
    let mut dir_entries: HashMap<u64, Vec<DirRec>> = HashMap::new();
    let mut incoming: HashMap<u64, Vec<u64>> = HashMap::new();
    let mut child_dirs: HashMap<u64, u32> = HashMap::new();
    for (key, value) in &tree_items[&TREE_DIRECTORY] {
        let (dir_ino, hash, name) =
            decode_directory_key(key).map_err(|e| CheckError(e.to_string()))?;
        let dir = inodes
            .get(&dir_ino)
            .ok_or_else(|| CheckError(format!("directory entry in missing inode {dir_ino}")))?;
        if !dir.is_dir() {
            return err(format!("directory entry stored under non-directory inode {dir_ino}"));
        }
        let mut arr = [0u8; ffs2_core::directory::DIRENT_SIZE];
        arr.copy_from_slice(value);
        let ent = DirEntry::decode(&arr)
            .map_err(|e| CheckError(format!("directory entry {dir_ino}: {e}")))?;
        let expected = dir_hash(ctx.seed, &sb.uuid.0, name);
        if expected != hash {
            return err(format!(
                "directory entry ino {dir_ino} name {}: hash 0x{hash:016x} does not match computed 0x{expected:016x}",
                String::from_utf8_lossy(name)
            ));
        }
        let target = inodes.get(&ent.ino).ok_or_else(|| {
            CheckError(format!(
                "directory entry ino {dir_ino} name {} references inode {} which does not exist",
                String::from_utf8_lossy(name),
                ent.ino
            ))
        })?;
        let want_type = file_type_from_inode(target)
            .ok_or_else(|| CheckError(format!("inode {} has an unknown type", ent.ino)))?;
        if want_type != ent.file_type {
            return err(format!(
                "directory entry ino {dir_ino} name {}: type {} does not match inode {} type {}",
                String::from_utf8_lossy(name),
                ent.file_type,
                ent.ino,
                want_type
            ));
        }
        if ent.ino == 1 {
            return err(format!(
                "directory entry ino {dir_ino} name {} links to the root directory",
                String::from_utf8_lossy(name)
            ));
        }
        if ent.ino == dir_ino {
            return err(format!("directory inode {dir_ino} contains a link to itself"));
        }
        if ent.file_type == DT_DIR {
            *child_dirs.entry(dir_ino).or_insert(0) += 1;
        }
        incoming.entry(ent.ino).or_default().push(dir_ino);
        dir_entries
            .entry(dir_ino)
            .or_default()
            .push(DirRec { ent });
    }

    for (ino, inode) in &inodes {
        if inode.is_dir() {
            let expected = 2 + child_dirs.get(ino).copied().unwrap_or(0);
            if inode.nlink != expected {
                return err(format!(
                    "inode {ino}: directory nlink={} expected {expected} (2 + {} subdirectories)",
                    inode.nlink,
                    child_dirs.get(ino).copied().unwrap_or(0)
                ));
            }
            if *ino == 1 {
                if inode.parent_ino != 1 {
                    return err("root inode parent_ino is not 1");
                }
            } else {
                let parents = incoming.get(ino).cloned().unwrap_or_default();
                if parents.len() != 1 {
                    return err(format!(
                        "directory inode {ino} has {} parent links, expected exactly 1",
                        parents.len()
                    ));
                }
                if parents[0] != inode.parent_ino {
                    return err(format!(
                        "directory inode {ino}: parent_ino={} but entry is in {ino_parent}",
                        inode.parent_ino,
                        ino_parent = parents[0]
                    ));
                }
            }
        } else {
            let links = incoming.get(ino).cloned().unwrap_or_default();
            if links.is_empty() {
                return err(format!("inode {ino} is not referenced by any directory"));
            }
            if inode.nlink as usize != links.len() {
                return err(format!(
                    "inode {ino}: nlink={} but {} directory entries reference it",
                    inode.nlink,
                    links.len()
                ));
            }
            if !links.contains(&inode.parent_ino) {
                return err(format!(
                    "inode {ino}: parent_ino={} is not one of its containing directories",
                    inode.parent_ino
                ));
            }
        }
    }

    // Reachability from the root, and directory-cycle rejection.
    let mut reachable: HashSet<u64> = HashSet::new();
    let mut dirs_done: HashSet<u64> = HashSet::new();
    let mut queue = vec![1u64];
    reachable.insert(1);
    dirs_done.insert(1);
    while let Some(dir) = queue.pop() {
        if let Some(entries) = dir_entries.get(&dir) {
            for rec in entries {
                reachable.insert(rec.ent.ino);
                if rec.ent.file_type == DT_DIR {
                    if !dirs_done.insert(rec.ent.ino) {
                        return err(format!(
                            "directory inode {} is reachable through more than one parent (cycle or hardlink)",
                            rec.ent.ino
                        ));
                    }
                    queue.push(rec.ent.ino);
                }
            }
        }
    }
    for ino in inodes.keys() {
        if !reachable.contains(ino) {
            return err(format!("inode {ino} is unreachable from the root directory"));
        }
    }

    // ---- xattr tree -------------------------------------------------------
    // Tree 4 is optional. Every key must name a live inode, every value must
    // be a version-1 FFX1 record whose length and CRC agree, and every ACL
    // value must decode as the Linux v2 encoding. A default ACL is legal only
    // on a directory.
    let mut xattr_count = 0usize;
    if let Some(items) = tree_items.get(&TREE_XATTR) {
        for (key, value) in items {
            let (ino, namespace, name) = decode_xattr_key(key)
                .map_err(|e| CheckError(format!("xattr key: {e}")))?;
            let inode = match inodes.get(&ino) {
                Some(inode) => inode,
                None => return err(format!("xattr for missing inode {ino}")),
            };
            if value.len() > XATTR_RECORD_MAX {
                return err(format!(
                    "xattr ino {ino} namespace {namespace}: record size {} exceeds the format limit",
                    value.len()
                ));
            }
            let payload = decode_record(ctx.seed, value)
                .map_err(|e| CheckError(format!("xattr ino {ino}: {e}")))?;
            if let Some(kind) = acl_kind(namespace, name) {
                let acl = PosixAcl::decode(payload)
                    .map_err(|e| CheckError(format!("ACL ino {ino}: {e}")))?;
                // Linux keeps the mode permission class in sync with the
                // access ACL. A default ACL does not contribute mode bits.
                if kind == ffs2_core::acl::AclKind::Access
                    && (inode.mode & 0o777) != acl.mode_perm_bits() as u32
                {
                    return err(format!(
                        "ACL ino {ino}: mode bits 0o{:o} disagree with ACL-derived 0o{:o}",
                        inode.mode & 0o777,
                        acl.mode_perm_bits()
                    ));
                }
                if kind == ffs2_core::acl::AclKind::Default && !inode.is_dir() {
                    return err(format!("default ACL on non-directory inode {ino}"));
                }
            }
            xattr_count += 1;
        }
    }

    // ---- free tree --------------------------------------------------------
    let mut free: Vec<FreeExtent> = Vec::new();
    for (key, value) in &tree_items[&TREE_FREE] {
        let fe = FreeExtent::decode(key, value)
            .map_err(|e| CheckError(format!("free tree: {e}")))?;
        if fe.flags != 0 {
            return err(format!("free extent at {} has nonzero flags", fe.start));
        }
        let end = fe
            .end()
            .map_err(|e| CheckError(format!("free extent at {}: {e}", fe.start)))?;
        if end > ctx.backup_start {
            return err(format!(
                "free extent {}..{} overlaps the backup reserve",
                fe.start, end
            ));
        }
        // Blocks 8..15 are the low metadata area. A writer may free nodes
        // there once they are unreachable, but a free range may never start in
        // the superblock area (0..8) or claim a still-referenced low block.
        if fe.start < LOW_RESERVED_BLOCKS {
            return err(format!("free extent starts below the metadata area: {}", fe.start));
        }
        if fe.start < LOW_RESERVED_BLOCKS * 2 {
            let low_end = core::cmp::min(end, LOW_RESERVED_BLOCKS * 2);
            if let Some(b) = interval_overlaps_tree(fe.start, low_end, &tree_sorted) {
                return err(format!(
                    "free extent starts below the metadata area: {} (overlaps tree block {b})",
                    fe.start
                ));
            }
            if data_blocks
                .iter()
                .chain(pinned_data.iter())
                .any(|p| *p >= fe.start && *p < low_end)
            {
                return err(format!(
                    "free extent starts below the metadata area: {} (overlaps a data block)",
                    fe.start
                ));
            }
        }
        if fe.crosses_group() {
            return err(format!(
                "free extent {}..{} crosses allocation-group boundary",
                fe.start, end
            ));
        }
        free.push(fe);
    }
    free.sort_by_key(|f| f.start);
    let mut free_blocks = 0u64;
    for (i, fe) in free.iter().enumerate() {
        if i > 0 {
            let prev = &free[i - 1];
            let prev_end = prev.end().unwrap();
            if fe.start < prev_end {
                return err(format!(
                    "free extents overlap: {}..{} and {}..{}",
                    prev.start,
                    prev_end,
                    fe.start,
                    fe.end().unwrap()
                ));
            }
            if fe.start == prev_end && fe.group == prev.group {
                return err(format!(
                    "free extents {}..{} and {}..{} are adjacent and not coalesced",
                    prev.start,
                    prev_end,
                    fe.start,
                    fe.end().unwrap()
                ));
            }
        }
        if let Some(b) = interval_overlaps_tree(fe.start, fe.end().unwrap(), &tree_sorted) {
            return err(format!(
                "free extent {}..{} contains metadata tree block {b}",
                fe.start,
                fe.end().unwrap()
            ));
        }
        for (ino, logical, ext) in &extents {
            let e_end = ext.physical + ext.length as u64;
            if fe.start < e_end && ext.physical < fe.end().unwrap() {
                return err(format!(
                    "free extent {}..{} overlaps extent ino {ino} logical {logical} at {}..{}",
                    fe.start,
                    fe.end().unwrap(),
                    ext.physical,
                    e_end
                ));
            }
        }
        if pinned_data
            .iter()
            .any(|p| *p >= fe.start && *p < fe.end().unwrap())
        {
            return err(format!(
                "free extent {}..{} contains a snapshot data block",
                fe.start,
                fe.end().unwrap()
            ));
        }
        free_blocks += fe.length as u64;
    }
    let mut all_tree: HashSet<u64> = tree_blocks.clone();
    all_tree.extend(pinned_tree.iter().copied());
    let mut all_data: HashSet<u64> = data_blocks.clone();
    all_data.extend(pinned_data.iter().copied());
    let allocated = all_tree.len() as u64 + all_data.len() as u64;
    let accounted = LOW_RESERVED_BLOCKS + BACKUP_RESERVE_BLOCKS + allocated + free_blocks;
    if accounted != ctx.total {
        return err(format!(
            "block accounting mismatch: reserved {} + backup {} + allocated {} + free {} = {}, volume {}",
            LOW_RESERVED_BLOCKS,
            BACKUP_RESERVE_BLOCKS,
            allocated,
            free_blocks,
            accounted,
            ctx.total
        ));
    }

    // ---- refcount tree ----------------------------------------------------
    let mut refcounts: Vec<Refcount> = Vec::new();
    for (key, value) in &tree_items[&TREE_REFCOUNT] {
        let rc = Refcount::decode(key, value)
            .map_err(|e| CheckError(format!("refcount tree: {e}")))?;
        let end = rc
            .end()
            .map_err(|e| CheckError(format!("refcount at {}: {e}", rc.physical)))?;
        if rc.physical < LOW_RESERVED_BLOCKS || end > ctx.backup_start {
            return err(format!(
                "refcount range {}..{} is outside the allocated region",
                rc.physical, end
            ));
        }
        refcounts.push(rc);
    }
    refcounts.sort_by_key(|r| r.physical);
    let mut covered: HashSet<u64> = HashSet::new();
    let mut rc_blocks = 0u64;
    for (i, rc) in refcounts.iter().enumerate() {
        if i > 0 {
            let prev = &refcounts[i - 1];
            if rc.physical < prev.physical + prev.length as u64 {
                return err(format!(
                    "overlapping refcount ranges at {} and {}",
                    prev.physical, rc.physical
                ));
            }
        }
        for p in rc.physical..rc.physical + rc.length as u64 {
            if !all_tree.contains(&p) && !all_data.contains(&p) {
                return err(format!(
                    "refcount covers block {p}, which is neither a tree block nor a data block"
                ));
            }
            if !covered.insert(p) {
                return err(format!("block {p} has more than one refcount entry"));
            }
            let data_refs_p = data_refs.get(&p).copied().unwrap_or(0) as u64;
            let tree_refs_p = u64::from(tree_blocks.contains(&p));
            let live_refs = data_refs_p + tree_refs_p;
            // Snapshot pinning retains the allocation reference; it does not
            // add another reference to a block that is also live.
            let expected = if live_refs > 0 { live_refs } else { 1 };
            if rc.count as u64 != expected {
                return err(format!(
                    "block {p}: refcount is {} but the roots reference it {} time(s) ({data_refs_p} extent ref(s), {tree_refs_p} tree ref(s), snapshot-pinned={})",
                    rc.count,
                    expected,
                    pinned_data.contains(&p)
                ));
            }
            rc_blocks += 1;
        }
    }
    if rc_blocks != allocated {
        return err(format!(
            "refcount tree covers {rc_blocks} blocks but {allocated} are allocated"
        ));
    }
    for p in all_tree.iter().chain(all_data.iter()) {
        if !covered.contains(p) {
            return err(format!("allocated block {p} has no refcount entry"));
        }
    }

    // ---- checksum tree ----------------------------------------------------
    let mut checksum_map: HashMap<u64, u32> = HashMap::new();
    let mut checksum_items: Vec<ChecksumItem> = Vec::new();
    for (key, value) in &tree_items[&TREE_CHECKSUM] {
        let item = ChecksumItem::decode(key, value)
            .map_err(|e| CheckError(format!("checksum tree: {e}")))?;
        let (physical, _, _) = decode_checksum_key(key)?;
        // A window may extend past the backup reserve, but every set bit must
        // name a real data block.  Canonical windows start at their lowest
        // set bit; older images may also have a final overlapping window whose
        // first bit is clear, which this form accepts.
        if physical < LOW_RESERVED_BLOCKS || physical >= ctx.backup_start {
            return err(format!(
                "checksum item at {physical} is outside the data region"
            ));
        }
        for i in 0..CHECKSUM_BLOCKS {
            if item.bitmap & (1 << i) != 0 {
                let block = item
                    .physical
                    .checked_add(i as u64)
                    .ok_or_else(|| CheckError("checksum block overflows".into()))?;
                if block >= ctx.backup_start {
                    return err(format!(
                        "checksum entry for block {block} is outside the data region"
                    ));
                }
                if !all_data.contains(&block) {
                    return err(format!(
                        "checksum entry for block {block}, which is not an allocated data block"
                    ));
                }
                if checksum_map.insert(block, item.crcs[i]).is_some() {
                    return err(format!("duplicate checksum entry for data block {block}"));
                }
            }
        }
        checksum_items.push(item);
    }
    for p in &all_data {
        if !unwritten_blocks.contains(p) && !checksum_map.contains_key(p) {
            return err(format!("data block {p} has no checksum entry"));
        }
    }
    let mut data_buf: Block = [0u8; BLOCK_SIZE];
    for p in &all_data {
        if unwritten_blocks.contains(p) {
            continue;
        }
        read_block(dev, *p, &mut data_buf)
            .map_err(|e| CheckError(format!("data block {p}: {e}")))?;
        let computed = crc32c_seeded(ctx.seed, &data_buf);
        let stored = checksum_map[&p];
        if computed != stored {
            return err(format!(
                "data block {p}: checksum mismatch (stored 0x{stored:08x}, computed 0x{computed:08x})"
            ));
        }
    }
    for (ino, _, ext) in &extents {
        if ext.length == 1 {
            let p = ext.physical;
            if ext.flags & EXTENT_UNWRITTEN != 0 {
                if ext.checksum != 0 {
                    return err(format!("extent ino {ino}: unwritten extent checksum is nonzero"));
                }
            } else {
                let stored = checksum_map
                    .get(&p)
                    .ok_or_else(|| CheckError(format!("extent ino {ino}: block {p} has no checksum")))?;
                if ext.checksum != *stored {
                    return err(format!(
                        "extent ino {ino}: inline checksum 0x{:08x} != checksum item 0x{stored:08x}",
                        ext.checksum
                    ));
                }
            }
        }
    }

    // A simple guard against accidentally accepting a tree with zero payload.
    if tree_items[&TREE_INODE].is_empty() {
        return err("inode tree is empty");
    }

    let dir_count = inodes.values().filter(|i| i.is_dir()).count();
    Ok(Summary {
        image: image.to_string(),
        bytes: len_bytes,
        blocks: dev.block_count(),
        valid_slots: slots.len(),
        invalid_slots: invalid,
        recover_mode: opts.recover,
        selected_index: slots[selected_idx].index,
        selected_backup: slots[selected_idx].backup,
        selected_sequence: slots[selected_idx].sequence,
        selected_generation: slots[selected_idx].generation,
        tree_blocks: tree_blocks.len(),
        inodes: inodes.len(),
        directories: dir_count,
        extents: extents.len(),
        data_blocks: data_blocks.len(),
        free_blocks,
        refcounts: refcounts.len(),
        checksums: checksum_items.len(),
        snapshots: snapshot_records.len(),
        xattrs: xattr_count,
        quotas: quota_count,
    })
}

/// Check an image held in memory. Used by the crash replay harness and fuzzing.
pub fn check_bytes(image: &[u8], label: &str, opts: Options) -> Result<Summary, String> {
    if image.len() % BLOCK_SIZE != 0 {
        return Err(format!(
            "image size {} is not a multiple of {BLOCK_SIZE}",
            image.len()
        ));
    }
    let mut dev = MemDevice::from_bytes(image.to_vec());
    check_device(&mut dev, image.len() as u64, label, opts).map_err(|e| e.0)
}

/// Check an image file. The strict mode is the `fsck.ffs2 --check` contract.
pub fn check_path(path: &str, opts: Options) -> Result<Summary, String> {
    let mut dev = FileDevice::open_read(path)
        .map_err(|e| format!("cannot open {path}: {e}"))?;
    let len_bytes = dev.len_bytes();
    check_device(&mut dev, len_bytes, path, opts).map_err(|e| e.0)
}
