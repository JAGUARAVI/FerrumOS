//! Snapshot records, the in-memory snapshot catalog and a read-only view.
//!
//! Tree 8 key: `snapshot_id u64`; value: a 320-byte [`SnapshotRecord`]. Creating
//! a snapshot copies twelve root descriptors and a label; it does not walk
//! files or extents, so creation is O(1). The record is the durable part the
//! write/COW layer must commit in a transaction; this module supplies the
//! codec, ordering/list helpers, delete state machine and a read-only view.
//!
//! Liveness model: a live snapshot owns no refcount increments by itself. Its
//! generation pins blocks created at or before [`SnapshotRecord::generation`],
//! and the GC model in [`crate::gc`] refuses to free those blocks while the
//! snapshot is live/deleting. Reflink is the separate, refcount-driven sharing
//! mechanism. See `ffs2/SNAPSHOTS.md`.

use crate::block::{read_block, Block, BlockDevice, BLOCK_SIZE};
use crate::btree::{self, TreeRoot};
use crate::crc::crc32c_seeded;
use crate::directory::{dir_hash, DirCursor, DirEntry};
use crate::error::{Error, Result};
use crate::extent::{Extent, EXTENT_UNWRITTEN};
use crate::inode::{Inode, INODE_RECORD_SIZE};
use crate::key::{
    decode_extent_key, decode_snapshot_key, make_directory_key, make_inode_key, make_orphan_key,
    make_quota_key, make_xattr_key, TREE_DIRECTORY, TREE_EXTENT, TREE_INODE, TREE_ORPHAN,
    TREE_QUOTA, TREE_SNAPSHOT, TREE_XATTR,
};
use crate::le::{get_u16, get_u32, get_u64, put_u16, put_u32, put_u64};
use crate::node::{NodeView, MAX_TREE_DEPTH};
use crate::orphan::{OrphanRecord, ORPHAN_VALUE_SIZE};
use crate::quota::{QuotaRecord, QuotaSubject, QUOTA_RECORD_SIZE};
use crate::root::RootEntry;
use crate::superblock::{Superblock, BACKUP_RESERVE_BLOCKS, LOW_RESERVED_BLOCKS};
use crate::xattr::{decode_record, XattrRef, XATTR_RECORD_MAX};

use alloc::collections::BTreeSet;
use alloc::vec::Vec;

pub const SNAPSHOT_RECORD_SIZE: usize = 320;
pub const SNAPSHOT_LABEL_MAX: usize = 64;
pub const SNAPSHOT_TREE_SLOTS: usize = 12;
pub const SNAPSHOT_ROOT_TREE_SLOT: usize = 11;
pub const SNAPSHOT_CHECKSUM_OFFSET: usize = 316;

pub const SNAPSHOT_FLAG_READ_ONLY: u32 = 1 << 0;
pub const SNAPSHOT_FLAG_KNOWN: u32 = SNAPSHOT_FLAG_READ_ONLY;

pub const SNAPSHOT_STATE_LIVE: u8 = 0;
pub const SNAPSHOT_STATE_DELETING: u8 = 1;
pub const SNAPSHOT_STATE_DELETED: u8 = 2;

pub const SNAPSHOT_PARENT_NONE: u64 = 0;

/// Root descriptors captured by a snapshot. Slot 0 is reserved and must stay
/// zero; slot 11 is the snapshot's own root tree; slots 1..10 are the normal
/// trees. Absent optional trees have `{root: 0, generation: 0}`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SnapshotRoots {
    pub roots: [RootEntry; SNAPSHOT_TREE_SLOTS],
}

impl SnapshotRoots {
    pub const fn empty() -> Self {
        Self {
            roots: [RootEntry {
                root: 0,
                generation: 0,
            }; SNAPSHOT_TREE_SLOTS],
        }
    }

    pub fn set(&mut self, tree_id: u8, entry: RootEntry) -> Result<()> {
        if tree_id == 0 || tree_id as usize >= SNAPSHOT_TREE_SLOTS {
            return Err(Error::InvalidArgument("snapshot root slot"));
        }
        self.roots[tree_id as usize] = entry;
        Ok(())
    }

    pub fn get(&self, tree_id: u8) -> Option<RootEntry> {
        if tree_id == 0 || tree_id as usize >= SNAPSHOT_TREE_SLOTS {
            return None;
        }
        let entry = self.roots[tree_id as usize];
        if entry.root == 0 {
            None
        } else {
            Some(entry)
        }
    }

    pub fn root_tree(&self) -> Option<RootEntry> {
        self.get(SNAPSHOT_ROOT_TREE_SLOT as u8)
    }
}

/// One snapshot record. The on-disk layout is documented in
/// `ffs2/SNAPSHOTS.md` and fixed by [`SNAPSHOT_RECORD_SIZE`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SnapshotRecord {
    pub id: u64,
    pub parent: u64,
    pub generation: u64,
    pub root_ino: u64,
    pub flags: u32,
    pub state: u8,
    pub delete_tree: u8,
    pub delete_cursor: u64,
    pub label_len: u8,
    pub label: [u8; SNAPSHOT_LABEL_MAX],
    pub roots: SnapshotRoots,
}

impl SnapshotRecord {
    pub const fn empty() -> Self {
        Self {
            id: 0,
            parent: SNAPSHOT_PARENT_NONE,
            generation: 0,
            root_ino: 0,
            flags: SNAPSHOT_FLAG_READ_ONLY,
            state: SNAPSHOT_STATE_LIVE,
            delete_tree: 0,
            delete_cursor: 0,
            label_len: 0,
            label: [0u8; SNAPSHOT_LABEL_MAX],
            roots: SnapshotRoots::empty(),
        }
    }

    /// O(1) snapshot creation: copy the live root descriptors and label. The
    /// caller must allocate a fresh snapshot id and use a generation at or
    /// after the current superblock generation.
    pub fn capture(
        id: u64,
        parent: u64,
        generation: u64,
        root_ino: u64,
        label: &str,
        roots: SnapshotRoots,
    ) -> Result<SnapshotRecord> {
        if label.len() > SNAPSHOT_LABEL_MAX {
            return Err(Error::InvalidArgument("snapshot label exceeds 64 bytes"));
        }
        let mut rec = SnapshotRecord::empty();
        rec.id = id;
        rec.parent = parent;
        rec.generation = generation;
        rec.root_ino = root_ino;
        rec.flags = SNAPSHOT_FLAG_READ_ONLY;
        rec.state = SNAPSHOT_STATE_LIVE;
        rec.label_len = label.len() as u8;
        rec.label[..label.len()].copy_from_slice(label.as_bytes());
        rec.roots = roots;
        rec.validate()?;
        Ok(rec)
    }

    pub fn label_str(&self) -> Result<&str> {
        core::str::from_utf8(&self.label[..self.label_len as usize])
            .map_err(|_| Error::Corrupt("snapshot label is not UTF-8"))
    }

    pub fn root(&self, tree_id: u8) -> Option<RootEntry> {
        self.roots.get(tree_id)
    }

    pub fn is_read_only(&self) -> bool {
        self.flags & SNAPSHOT_FLAG_READ_ONLY != 0
    }

    pub fn is_mountable(&self) -> bool {
        self.state == SNAPSHOT_STATE_LIVE
    }

    pub fn is_deleted(&self) -> bool {
        self.state == SNAPSHOT_STATE_DELETED
    }

    pub fn validate(&self) -> Result<()> {
        if self.id == 0 {
            return Err(Error::Corrupt("snapshot id 0"));
        }
        if self.generation == 0 {
            return Err(Error::Corrupt("snapshot generation 0"));
        }
        if self.root_ino == 0 {
            return Err(Error::Corrupt("snapshot root_ino 0"));
        }
        if self.parent == self.id {
            return Err(Error::Corrupt("snapshot is its own parent"));
        }
        if self.flags & !SNAPSHOT_FLAG_KNOWN != 0 {
            return Err(Error::Corrupt("snapshot has unknown flag bits"));
        }
        match self.state {
            SNAPSHOT_STATE_LIVE | SNAPSHOT_STATE_DELETED => {
                if self.delete_tree != 0 || self.delete_cursor != 0 {
                    return Err(Error::Corrupt("non-deleting snapshot has a delete cursor"));
                }
            }
            SNAPSHOT_STATE_DELETING => {
                if self.delete_tree == 0 || self.delete_tree as usize >= SNAPSHOT_TREE_SLOTS {
                    return Err(Error::Corrupt("deleting snapshot has a bad tree cursor"));
                }
            }
            _ => return Err(Error::Corrupt("unknown snapshot state")),
        }
        if self.label_len as usize > SNAPSHOT_LABEL_MAX {
            return Err(Error::Corrupt("snapshot label length exceeds 64"));
        }
        if self.label[self.label_len as usize..].iter().any(|&b| b != 0) {
            return Err(Error::Corrupt("snapshot label is not NUL-padded"));
        }
        let label = &self.label[..self.label_len as usize];
        if label.contains(&0) {
            return Err(Error::Corrupt("snapshot label contains NUL"));
        }
        core::str::from_utf8(label).map_err(|_| Error::Corrupt("snapshot label is not UTF-8"))?;

        if self.roots.roots[0].root != 0 || self.roots.roots[0].generation != 0 {
            return Err(Error::Corrupt("snapshot root slot 0 is not zero"));
        }
        for id in 1..SNAPSHOT_TREE_SLOTS {
            let entry = self.roots.roots[id];
            let required = matches!(id, 1 | 2 | 3 | 5 | 6 | 7 | SNAPSHOT_ROOT_TREE_SLOT);
            if entry.root == 0 {
                if required {
                    return Err(Error::Corrupt("snapshot is missing a required tree root"));
                }
                if entry.generation != 0 {
                    return Err(Error::Corrupt("absent snapshot root has a generation"));
                }
            } else {
                if entry.generation == 0 {
                    return Err(Error::Corrupt("snapshot root generation 0"));
                }
                if entry.generation > self.generation {
                    return Err(Error::Corrupt(
                        "snapshot root is newer than the snapshot generation",
                    ));
                }
            }
        }
        Ok(())
    }

    pub fn encode(&self, out: &mut [u8; SNAPSHOT_RECORD_SIZE], seed: u32) -> Result<()> {
        self.validate()?;
        for b in out.iter_mut() {
            *b = 0;
        }
        put_u64(out, 0, self.id);
        put_u64(out, 8, self.parent);
        put_u64(out, 16, self.generation);
        put_u64(out, 24, self.root_ino);
        put_u32(out, 32, self.flags);
        put_u16(out, 36, self.label_len as u16);
        out[38] = self.state;
        out[39] = self.delete_tree;
        put_u64(out, 40, self.delete_cursor);
        out[56..56 + SNAPSHOT_LABEL_MAX].copy_from_slice(&self.label);
        for (i, entry) in self.roots.roots.iter().enumerate() {
            put_u64(out, 120 + i * 16, entry.root);
            put_u64(out, 128 + i * 16, entry.generation);
        }
        put_u32(out, SNAPSHOT_CHECKSUM_OFFSET, 0);
        let crc = crc32c_seeded(seed, &out[..]);
        put_u32(out, SNAPSHOT_CHECKSUM_OFFSET, crc);
        Ok(())
    }

    pub fn decode(buf: &[u8; SNAPSHOT_RECORD_SIZE], seed: u32) -> Result<SnapshotRecord> {
        let stored = get_u32(buf, SNAPSHOT_CHECKSUM_OFFSET);
        let mut tmp = *buf;
        tmp[SNAPSHOT_CHECKSUM_OFFSET..SNAPSHOT_CHECKSUM_OFFSET + 4].fill(0);
        let computed = crc32c_seeded(seed, &tmp);
        if stored != computed {
            return Err(Error::BadCrc {
                what: "snapshot record",
                stored,
                computed,
            });
        }
        if buf[48..56].iter().any(|&b| b != 0) || buf[312..316].iter().any(|&b| b != 0) {
            return Err(Error::Corrupt("snapshot record reserved bytes are not zero"));
        }
        let label_len_u16 = get_u16(buf, 36);
        if label_len_u16 as usize > SNAPSHOT_LABEL_MAX {
            return Err(Error::Corrupt("snapshot label length exceeds 64"));
        }
        let label_len = label_len_u16 as u8;
        let mut label = [0u8; SNAPSHOT_LABEL_MAX];
        label.copy_from_slice(&buf[56..56 + SNAPSHOT_LABEL_MAX]);
        let mut roots = SnapshotRoots::empty();
        for i in 0..SNAPSHOT_TREE_SLOTS {
            roots.roots[i] = RootEntry {
                root: get_u64(buf, 120 + i * 16),
                generation: get_u64(buf, 128 + i * 16),
            };
        }
        let rec = SnapshotRecord {
            id: get_u64(buf, 0),
            parent: get_u64(buf, 8),
            generation: get_u64(buf, 16),
            root_ino: get_u64(buf, 24),
            flags: get_u32(buf, 32),
            state: buf[38],
            delete_tree: buf[39],
            delete_cursor: get_u64(buf, 40),
            label_len,
            label,
            roots,
        };
        rec.validate()?;
        Ok(rec)
    }

    /// Enter the resumable delete state. The first tree with a present root
    /// becomes the cursor; the caller scans it and advances with
    /// [`SnapshotRecord::advance_delete`].
    pub fn start_delete(&mut self) -> Result<()> {
        if self.state != SNAPSHOT_STATE_LIVE {
            return Err(Error::InvalidArgument("snapshot is not live"));
        }
        let mut first = 0u8;
        for id in 1..SNAPSHOT_TREE_SLOTS as u8 {
            if self.roots.roots[id as usize].root != 0 {
                first = id;
                break;
            }
        }
        if first == 0 {
            return Err(Error::Corrupt("snapshot has no roots to delete"));
        }
        self.state = SNAPSHOT_STATE_DELETING;
        self.delete_tree = first;
        self.delete_cursor = 0;
        Ok(())
    }

    /// Record scan progress. `tree` may stay the same (with a nondecreasing
    /// cursor) or move to a later present tree. The cursor is opaque to this
    /// module (for example the last physical block examined).
    pub fn advance_delete(&mut self, tree: u8, cursor: u64) -> Result<()> {
        if self.state != SNAPSHOT_STATE_DELETING {
            return Err(Error::InvalidArgument("snapshot is not deleting"));
        }
        if tree < self.delete_tree || tree == 0 || tree as usize >= SNAPSHOT_TREE_SLOTS {
            return Err(Error::InvalidArgument("snapshot delete tree cursor moved backwards"));
        }
        if self.roots.roots[tree as usize].root == 0 {
            return Err(Error::InvalidArgument("snapshot delete tree has no root"));
        }
        if tree == self.delete_tree && cursor < self.delete_cursor {
            return Err(Error::InvalidArgument("snapshot delete cursor moved backwards"));
        }
        self.delete_tree = tree;
        self.delete_cursor = cursor;
        Ok(())
    }

    /// Mark the mark-and-sweep complete. The record remains until the caller
    /// removes it from the snapshot tree in the same COW transaction.
    pub fn finish_delete(&mut self) -> Result<()> {
        if self.state != SNAPSHOT_STATE_DELETING {
            return Err(Error::InvalidArgument("snapshot is not deleting"));
        }
        self.state = SNAPSHOT_STATE_DELETED;
        self.delete_tree = 0;
        self.delete_cursor = 0;
        Ok(())
    }
}

/// Fixed-capacity catalog used by tests, host tools and small mounts. The write
/// layer may instead iterate the B-tree directly; the parent/cycle checks here
/// are the policy it should mirror.
pub struct SnapshotCatalog<const N: usize> {
    entries: [Option<SnapshotRecord>; N],
    len: usize,
}

impl<const N: usize> SnapshotCatalog<N> {
    pub const fn new() -> Self {
        Self {
            entries: [None; N],
            len: 0,
        }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn get(&self, id: u64) -> Option<&SnapshotRecord> {
        self.entries
            .iter()
            .flatten()
            .find(|r| r.id == id)
    }

    pub fn get_mut(&mut self, id: u64) -> Option<&mut SnapshotRecord> {
        self.entries
            .iter_mut()
            .flatten()
            .find(|r| r.id == id)
    }

    pub fn insert(&mut self, record: SnapshotRecord) -> Result<()> {
        record.validate()?;
        if self.get(record.id).is_some() {
            return Err(Error::DuplicateKey);
        }
        if record.parent != SNAPSHOT_PARENT_NONE {
            let parent = self
                .get(record.parent)
                .ok_or(Error::Corrupt("snapshot parent does not exist"))?;
            if record.generation < parent.generation {
                return Err(Error::Corrupt("snapshot generation is older than its parent"));
            }
            // Walk the chain; a cycle is always a corrupt snapshot tree.
            let mut p = parent.parent;
            let mut hops = 0usize;
            while p != SNAPSHOT_PARENT_NONE {
                if p == record.id {
                    return Err(Error::Corrupt("snapshot parent cycle"));
                }
                let next = self
                    .get(p)
                    .ok_or(Error::Corrupt("snapshot ancestor does not exist"))?;
                p = next.parent;
                hops += 1;
                if hops > N {
                    return Err(Error::Corrupt("snapshot parent chain is too long"));
                }
            }
        }
        if self.len == N {
            return Err(Error::NoSpace);
        }
        let slot = self
            .entries
            .iter_mut()
            .find(|e| e.is_none())
            .ok_or(Error::NoSpace)?;
        *slot = Some(record);
        self.len += 1;
        Ok(())
    }

    pub fn remove(&mut self, id: u64) -> Option<SnapshotRecord> {
        let slot = self
            .entries
            .iter_mut()
            .find(|e| e.map(|r| r.id == id).unwrap_or(false))?;
        let rec = slot.take()?;
        self.len -= 1;
        Some(rec)
    }

    /// Copy ids in ascending order. Returns the number written or `NoSpace`.
    pub fn list_ids(&self, out: &mut [u64]) -> Result<usize> {
        if out.len() < self.len {
            return Err(Error::NoSpace);
        }
        let mut n = 0usize;
        for rec in self.entries.iter().flatten() {
            out[n] = rec.id;
            n += 1;
        }
        for i in 1..n {
            let v = out[i];
            let mut j = i;
            while j > 0 && out[j - 1] > v {
                out[j] = out[j - 1];
                j -= 1;
            }
            out[j] = v;
        }
        Ok(n)
    }

    pub fn iter<F>(&self, mut f: F)
    where
        F: FnMut(&SnapshotRecord),
    {
        for rec in self.entries.iter().flatten() {
            f(rec);
        }
    }

    pub fn start_delete(&mut self, id: u64) -> Result<()> {
        self.get_mut(id)
            .ok_or(Error::NotFound)?
            .start_delete()
    }

    pub fn advance_delete(&mut self, id: u64, tree: u8, cursor: u64) -> Result<()> {
        self.get_mut(id)
            .ok_or(Error::NotFound)?
            .advance_delete(tree, cursor)
    }

    pub fn finish_delete(&mut self, id: u64) -> Result<()> {
        self.get_mut(id)
            .ok_or(Error::NotFound)?
            .finish_delete()
    }
}

impl<const N: usize> Default for SnapshotCatalog<N> {
    fn default() -> Self {
        Self::new()
    }
}

/// Decode and list every record in a snapshot tree. The callback receives the
/// decoded record; the key id must match `record.id` or the tree is corrupt.
pub fn list_records<D: BlockDevice, F>(
    dev: &mut D,
    sb: &Superblock,
    root: &TreeRoot,
    f: &mut F,
) -> Result<usize>
where
    F: FnMut(&SnapshotRecord) -> Result<()>,
{
    let mut n = 0usize;
    btree::iterate(dev, TREE_SNAPSHOT, root, sb.checksum_seed, &mut |key, value| {
        let id = decode_snapshot_key(key)?;
        if value.len() != SNAPSHOT_RECORD_SIZE {
            return Err(Error::Corrupt("snapshot value has the wrong size"));
        }
        let mut buf = [0u8; SNAPSHOT_RECORD_SIZE];
        buf.copy_from_slice(value);
        let rec = SnapshotRecord::decode(&buf, sb.checksum_seed)?;
        if rec.id != id {
            return Err(Error::Corrupt("snapshot key and record id disagree"));
        }
        f(&rec)?;
        n += 1;
        Ok(())
    })?;
    Ok(n)
}

/// Every block retained by the snapshot graph.
///
/// `nodes` are metadata B-tree node blocks, `data` are every physical data
/// block referenced by a captured extent tree (including unwritten extents),
/// and `written_data` is the subset that must have a live checksum entry.
/// `records` lists every reachable record, including records that are only
/// reachable through an older snapshot's captured snapshot tree.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SnapshotPins {
    pub nodes: Vec<u64>,
    pub data: Vec<u64>,
    pub written_data: Vec<u64>,
    pub records: Vec<SnapshotRecord>,
}

pub const MAX_SNAPSHOT_RECORDS: usize = 4096;
pub const MAX_SNAPSHOT_PIN_BLOCKS: usize = 1_048_576;

fn check_snapshot_node(
    node: &NodeView<'_>,
    tree_id: u8,
    owner: u64,
    max_generation: u64,
    limit: u64,
) -> Result<()> {
    if node.owner() != 0 && node.owner() != owner {
        return Err(Error::Corrupt("snapshot tree node has a foreign owner"));
    }
    if node.generation() == 0 || node.generation() > max_generation {
        return Err(Error::Corrupt("snapshot tree generation is out of range"));
    }
    if node.level() > MAX_TREE_DEPTH {
        return Err(Error::TreeTooDeep);
    }
    let _ = (tree_id, limit);
    Ok(())
}

fn collect_nodes<D: BlockDevice>(
    dev: &mut D,
    sb: &Superblock,
    tree_id: u8,
    block: u64,
    level: u8,
    owner: u64,
    max_generation: u64,
    nodes: &mut Vec<u64>,
    visited: &mut BTreeSet<u64>,
) -> Result<()> {
    let limit = sb.total_blocks - BACKUP_RESERVE_BLOCKS;
    if block < LOW_RESERVED_BLOCKS || block >= limit {
        return Err(Error::OutOfRange {
            what: "snapshot tree node",
            value: block,
            limit,
        });
    }
    if !visited.insert(block) {
        return Err(Error::Corrupt("snapshot tree has a cycle or shared node"));
    }
    nodes.push(block);
    if nodes.len() > MAX_SNAPSHOT_PIN_BLOCKS {
        return Err(Error::NoSpace);
    }
    let mut buf: Block = [0u8; BLOCK_SIZE];
    read_block(dev, block, &mut buf)?;
    let node = NodeView::parse_seeded(&buf, tree_id, sb.checksum_seed)?;
    check_snapshot_node(&node, tree_id, owner, max_generation, limit)?;
    if node.level() != level {
        return Err(Error::Corrupt("snapshot tree node level mismatch"));
    }
    if level == 0 {
        return Ok(());
    }
    for i in 0..node.len() {
        let child = node.child(i)?;
        collect_nodes(
            dev,
            sb,
            tree_id,
            child,
            level - 1,
            owner,
            max_generation,
            nodes,
            visited,
        )?;
    }
    Ok(())
}

fn root_tree_for<D: BlockDevice>(
    dev: &mut D,
    sb: &Superblock,
    tree_id: u8,
    entry: RootEntry,
    owner: u64,
) -> Result<TreeRoot> {
    let limit = sb.total_blocks - BACKUP_RESERVE_BLOCKS;
    if entry.root < LOW_RESERVED_BLOCKS || entry.root >= limit || entry.generation == 0 {
        return Err(Error::OutOfRange {
            what: "snapshot tree root",
            value: entry.root,
            limit,
        });
    }
    let mut buf: Block = [0u8; BLOCK_SIZE];
    read_block(dev, entry.root, &mut buf)?;
    let node = NodeView::parse_seeded(&buf, tree_id, sb.checksum_seed)?;
    check_snapshot_node(&node, tree_id, owner, entry.generation, limit)?;
    if node.generation() != entry.generation {
        return Err(Error::Corrupt("snapshot root generation does not match its node"));
    }
    Ok(TreeRoot::new(entry.root, node.level(), entry.generation))
}

/// Walk the transitive snapshot graph and return every pinned block.
///
/// The seed records are normally the live snapshot-tree records. Walking each
/// record's captured trees also visits older snapshot records embedded in a
/// captured snapshot tree, so deleting a record from the live tree cannot
/// accidentally unpin blocks that an older snapshot still describes.
pub fn collect_pins<D: BlockDevice>(
    dev: &mut D,
    sb: &Superblock,
    seeds: &[SnapshotRecord],
) -> Result<SnapshotPins> {
    let mut nodes: Vec<u64> = Vec::new();
    let mut data: Vec<u64> = Vec::new();
    let mut written: Vec<u64> = Vec::new();
    let mut records: Vec<SnapshotRecord> = Vec::new();
    let mut queue: Vec<SnapshotRecord> = seeds.to_vec();
    let mut seen: BTreeSet<u64> = BTreeSet::new();
    let mut node_set: BTreeSet<u64> = BTreeSet::new();
    let mut data_set: BTreeSet<u64> = BTreeSet::new();
    let mut written_set: BTreeSet<u64> = BTreeSet::new();
    let limit = sb.total_blocks - BACKUP_RESERVE_BLOCKS;

    while let Some(record) = queue.pop() {
        record.validate()?;
        if record.generation > sb.generation {
            return Err(Error::Corrupt("snapshot is newer than the superblock"));
        }
        if !seen.insert(record.id) {
            continue;
        }
        records.push(record);
        if records.len() > MAX_SNAPSHOT_RECORDS {
            return Err(Error::NoSpace);
        }
        for tree_id in 1..SNAPSHOT_TREE_SLOTS as u8 {
            let entry = match record.root(tree_id) {
                Some(entry) => entry,
                None => continue,
            };
            let root = root_tree_for(dev, sb, tree_id, entry, record.id)?;
            let mut visited: BTreeSet<u64> = BTreeSet::new();
            let mut list: Vec<u64> = Vec::new();
            collect_nodes(
                dev,
                sb,
                tree_id,
                root.block,
                root.level,
                record.id,
                record.generation,
                &mut list,
                &mut visited,
            )?;
            for block in list {
                if node_set.insert(block) {
                    if nodes.len() >= MAX_SNAPSHOT_PIN_BLOCKS {
                        return Err(Error::NoSpace);
                    }
                    nodes.push(block);
                }
            }
            if tree_id == TREE_EXTENT {
                btree::iterate(dev, TREE_EXTENT, &root, sb.checksum_seed, &mut |key, value| {
                    let (ino, logical) = decode_extent_key(key)?;
                    if value.len() != crate::extent::EXTENT_SIZE {
                        return Err(Error::Corrupt("snapshot extent value size"));
                    }
                    let mut arr = [0u8; crate::extent::EXTENT_SIZE];
                    arr.copy_from_slice(value);
                    let ext = Extent::decode(&arr)?;
                    if ext.physical < LOW_RESERVED_BLOCKS || ext.end()? > limit {
                        return Err(Error::OutOfRange {
                            what: "snapshot extent physical range",
                            value: ext.physical,
                            limit,
                        });
                    }
                    Extent::logical_end(logical, ext.length)?;
                    for p in ext.physical..ext.physical + ext.length as u64 {
                        if data_set.insert(p) {
                            data.push(p);
                            if data.len() + nodes.len() > MAX_SNAPSHOT_PIN_BLOCKS {
                                return Err(Error::NoSpace);
                            }
                        }
                        if ext.flags & EXTENT_UNWRITTEN == 0 && written_set.insert(p) {
                            written.push(p);
                        }
                    }
                    let _ = ino;
                    Ok(())
                })?;
            }
            if tree_id == TREE_SNAPSHOT {
                list_records(dev, sb, &root, &mut |rec| {
                    if !seen.contains(&rec.id) {
                        if queue.len() >= MAX_SNAPSHOT_RECORDS {
                            return Err(Error::NoSpace);
                        }
                        queue.push(*rec);
                    }
                    Ok(())
                })?;
            }
        }
    }

    Ok(SnapshotPins {
        nodes,
        data,
        written_data: written,
        records,
    })
}

/// Enumerate the live snapshot-tree records and then walk the graph.
pub fn collect_live_pins<D: BlockDevice>(
    dev: &mut D,
    sb: &Superblock,
    live_snapshot_root: Option<&TreeRoot>,
) -> Result<SnapshotPins> {
    let mut seeds: Vec<SnapshotRecord> = Vec::new();
    if let Some(root) = live_snapshot_root {
        list_records(dev, sb, root, &mut |rec| {
            seeds.push(*rec);
            if seeds.len() > MAX_SNAPSHOT_RECORDS {
                return Err(Error::NoSpace);
            }
            Ok(())
        })?;
    }
    collect_pins(dev, sb, &seeds)
}

/// Read-only snapshot view. Every method issues reads only; there is no write
/// API. Open verifies that each captured root block is in range, has the right
/// tree id/CRC, and is owned by the live tree (owner 0) or this snapshot.
pub struct SnapshotView<'a, D: BlockDevice> {
    dev: &'a mut D,
    seed: u32,
    uuid: [u8; 16],
    record: SnapshotRecord,
    roots: [Option<TreeRoot>; SNAPSHOT_TREE_SLOTS],
}

impl<'a, D: BlockDevice> SnapshotView<'a, D> {
    pub fn open(
        dev: &'a mut D,
        sb: &Superblock,
        record: SnapshotRecord,
    ) -> Result<SnapshotView<'a, D>> {
        record.validate()?;
        if record.generation > sb.generation {
            return Err(Error::Corrupt("snapshot is newer than the superblock"));
        }
        if !record.is_mountable() {
            return Err(Error::InvalidArgument("snapshot is not mountable"));
        }
        let limit = sb.total_blocks - BACKUP_RESERVE_BLOCKS;
        let mut roots: [Option<TreeRoot>; SNAPSHOT_TREE_SLOTS] = [None; SNAPSHOT_TREE_SLOTS];
        for id in 1..SNAPSHOT_TREE_SLOTS as u8 {
            let entry = match record.root(id) {
                Some(entry) => entry,
                None => continue,
            };
            if entry.root < LOW_RESERVED_BLOCKS || entry.root >= limit {
                return Err(Error::OutOfRange {
                    what: "snapshot tree root block",
                    value: entry.root,
                    limit,
                });
            }
            let mut buf: Block = [0u8; BLOCK_SIZE];
            read_block(dev, entry.root, &mut buf)?;
            let node = NodeView::parse_seeded(&buf, id, sb.checksum_seed)?;
            if node.level() > MAX_TREE_DEPTH {
                return Err(Error::TreeTooDeep);
            }
            if node.owner() != 0 && node.owner() != record.id {
                return Err(Error::Corrupt("snapshot tree node has a foreign owner"));
            }
            if node.generation() != entry.generation {
                return Err(Error::Corrupt("snapshot root generation does not match its node"));
            }
            roots[id as usize] = Some(TreeRoot::new(entry.root, node.level(), entry.generation));
        }
        for id in [1u8, 2, 3, 5, 6, 7] {
            if roots[id as usize].is_none() {
                return Err(Error::Corrupt("snapshot is missing a required tree"));
            }
        }
        if roots[SNAPSHOT_ROOT_TREE_SLOT].is_none() {
            return Err(Error::Corrupt("snapshot is missing its root tree"));
        }
        let mut view = SnapshotView {
            dev,
            seed: sb.checksum_seed,
            uuid: sb.uuid.0,
            record,
            roots,
        };
        let mut root_inode = Inode::empty();
        if !view.get_inode(record.root_ino, &mut root_inode)? {
            return Err(Error::Corrupt("snapshot root inode does not exist"));
        }
        Ok(view)
    }

    pub fn record(&self) -> &SnapshotRecord {
        &self.record
    }

    /// Read-only block device access for callers that must iterate a captured
    /// tree with the core B-tree walker.
    pub fn dev(&mut self) -> &mut D {
        self.dev
    }

    pub fn tree_root(&self, tree_id: u8) -> Option<TreeRoot> {
        if tree_id as usize >= SNAPSHOT_TREE_SLOTS {
            return None;
        }
        self.roots[tree_id as usize]
    }

    pub fn get_inode(&mut self, ino: u64, out: &mut Inode) -> Result<bool> {
        let root = self.roots[TREE_INODE as usize].ok_or(Error::NotFound)?;
        let mut key = [0u8; crate::key::MAX_KEY_LEN];
        let klen = make_inode_key(ino, &mut key)?;
        let mut value = [0u8; INODE_RECORD_SIZE];
        match btree::get(
            self.dev,
            TREE_INODE,
            &root,
            &key[..klen],
            &mut value,
            self.seed,
        )? {
            Some(n) => {
                if n != INODE_RECORD_SIZE {
                    return Err(Error::Corrupt("snapshot inode value has the wrong size"));
                }
                *out = Inode::decode(&value, self.seed)?;
                Ok(true)
            }
            None => Ok(false),
        }
    }

    pub fn lookup(&mut self, dir_ino: u64, name: &[u8]) -> Result<Option<DirEntry>> {
        let root = self.roots[TREE_DIRECTORY as usize].ok_or(Error::NotFound)?;
        let hash = dir_hash(self.seed, &self.uuid, name);
        let mut key = [0u8; crate::key::MAX_KEY_LEN];
        let klen = make_directory_key(dir_ino, hash, name, &mut key)?;
        let mut value = [0u8; crate::directory::DIRENT_SIZE];
        match btree::get(
            self.dev,
            TREE_DIRECTORY,
            &root,
            &key[..klen],
            &mut value,
            self.seed,
        )? {
            Some(n) => {
                if n != crate::directory::DIRENT_SIZE {
                    return Err(Error::Corrupt("snapshot directory value has the wrong size"));
                }
                Ok(Some(DirEntry::decode(&value)?))
            }
            None => Ok(None),
        }
    }

    /// Readdir from a `(hash, name)` cursor, matching the live volume API.
    pub fn readdir_from<F>(
        &mut self,
        dir_ino: u64,
        cursor: Option<&DirCursor>,
        f: &mut F,
    ) -> Result<usize>
    where
        F: FnMut(u64, &[u8], DirEntry) -> Result<()>,
    {
        let root = self.roots[TREE_DIRECTORY as usize].ok_or(Error::NotFound)?;
        let mut start = [0u8; crate::key::MAX_KEY_LEN];
        let start_len = match cursor {
            Some(c) => Some(make_directory_key(dir_ino, c.hash, c.name(), &mut start)?),
            None => None,
        };
        let cursor = cursor.copied();
        let seed = self.seed;
        let mut count = 0usize;
        btree::iterate_from(
            self.dev,
            TREE_DIRECTORY,
            &root,
            start_len.map(|n| &start[..n]),
            seed,
            &mut |key, value| {
                let (dir, hash, name) = crate::key::decode_directory_key(key)?;
                if dir != dir_ino {
                    return Ok(());
                }
                if let Some(c) = cursor {
                    if c.hash == hash && c.name() == name {
                        return Ok(());
                    }
                }
                let mut arr = [0u8; crate::directory::DIRENT_SIZE];
                arr.copy_from_slice(value);
                let ent = DirEntry::decode(&arr)?;
                f(hash, name, ent)?;
                count += 1;
                Ok(())
            },
        )?;
        Ok(count)
    }

    pub fn quota_get(&mut self, subject: QuotaSubject) -> Result<Option<QuotaRecord>> {
        let root = match self.roots[TREE_QUOTA as usize] {
            Some(root) => root,
            None => return Ok(None),
        };
        let mut key = [0u8; crate::key::MAX_KEY_LEN];
        let klen = make_quota_key(subject.quota_type.as_u8(), subject.id, &mut key)?;
        let mut value = [0u8; QUOTA_RECORD_SIZE];
        match btree::get(
            self.dev,
            TREE_QUOTA,
            &root,
            &key[..klen],
            &mut value,
            self.seed,
        )? {
            Some(n) => {
                if n != QUOTA_RECORD_SIZE {
                    return Err(Error::Corrupt("snapshot quota value has the wrong size"));
                }
                Ok(Some(QuotaRecord::decode(&value)?))
            }
            None => Ok(None),
        }
    }

    pub fn orphan_get(&mut self, ino: u64) -> Result<Option<OrphanRecord>> {
        let root = match self.roots[TREE_ORPHAN as usize] {
            Some(root) => root,
            None => return Ok(None),
        };
        let mut key = [0u8; crate::key::MAX_KEY_LEN];
        let klen = make_orphan_key(ino, &mut key)?;
        let mut value = [0u8; ORPHAN_VALUE_SIZE];
        match btree::get(
            self.dev,
            TREE_ORPHAN,
            &root,
            &key[..klen],
            &mut value,
            self.seed,
        )? {
            Some(n) => {
                if n != ORPHAN_VALUE_SIZE {
                    return Err(Error::Corrupt("snapshot orphan value has the wrong size"));
                }
                Ok(Some(OrphanRecord::decode(&value)?))
            }
            None => Ok(None),
        }
    }

    /// Read one xattr value into `out`. Returns the value length or `None`.
    pub fn xattr_get(
        &mut self,
        ino: u64,
        namespace: u8,
        name: &[u8],
        out: &mut [u8],
    ) -> Result<Option<usize>> {
        let root = match self.roots[TREE_XATTR as usize] {
            Some(root) => root,
            None => return Ok(None),
        };
        let mut key = [0u8; crate::key::MAX_KEY_LEN];
        let klen = make_xattr_key(ino, namespace, name, &mut key)?;
        let mut record = [0u8; XATTR_RECORD_MAX];
        match btree::get(
            self.dev,
            TREE_XATTR,
            &root,
            &key[..klen],
            &mut record,
            self.seed,
        )? {
            Some(n) => {
                let value = decode_record(self.seed, &record[..n])?;
                if out.len() < value.len() {
                    return Err(Error::NoSpace);
                }
                out[..value.len()].copy_from_slice(value);
                Ok(Some(value.len()))
            }
            None => Ok(None),
        }
    }

    /// Iterate all xattrs of one inode. The current core lacks prefix-bounded
    /// iteration, so this scans the tree and filters; it is read-only and
    /// correct, not the final performance shape.
    pub fn xattr_iter<F>(&mut self, ino: u64, f: &mut F) -> Result<usize>
    where
        F: FnMut(XattrRef<'_>) -> Result<()>,
    {
        let root = match self.roots[TREE_XATTR as usize] {
            Some(root) => root,
            None => return Ok(0),
        };
        let seed = self.seed;
        let mut count = 0usize;
        btree::iterate(self.dev, TREE_XATTR, &root, seed, &mut |key, value| {
            let (item_ino, namespace, name) = crate::key::decode_xattr_key(key)?;
            if item_ino != ino {
                return Ok(());
            }
            let value = decode_record(seed, value)?;
            f(XattrRef {
                ino: item_ino,
                namespace,
                name,
                value,
            })?;
            count += 1;
            Ok(())
        })?;
        Ok(count)
    }
}
