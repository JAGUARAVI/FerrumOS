//! Kernel FFS2 in-memory transaction state.
//!
//! Loading is authoritative: the six required trees plus the root tree define
//! the state.  A writable mount performs a strict cross-check (tree nodes +
//! extents == refcount tree, data blocks == checksum tree, free map accounts
//! for every remaining block) so a malformed image is refused before any write
//! is attempted.
//!
//! The mutation model matches `ffs2/writer/src/state.rs`: dirty key sets turn
//! operations into COW B-tree changes at commit time; freed blocks are deferred
//! until the superblock publication barrier.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};

use ffs2_core::block::BlockDevice;
use ffs2_core::btree::{self, TreeRoot};
use ffs2_core::checksum::{ChecksumItem, CHECKSUM_BLOCKS};
use ffs2_core::directory::{self, dir_hash, DirEntry};
use ffs2_core::extent::{Extent, EXTENT_SIZE, EXTENT_UNWRITTEN};
use ffs2_core::free_space::FreeExtent;
use ffs2_core::inode::{Inode, INODE_RECORD_SIZE};
use ffs2_core::key::{
    cmp_keys, decode_checksum_key, decode_directory_key, decode_extent_key, decode_free_key,
    decode_inode_key, decode_quota_key, decode_refcount_key, decode_xattr_key,
    make_directory_key, make_extent_key, make_inode_key, make_quota_key, make_xattr_key,
    TREE_CHECKSUM, TREE_DIRECTORY, TREE_EXTENT, TREE_FREE, TREE_INODE, TREE_QUOTA,
    TREE_REFCOUNT, TREE_ROOT, TREE_SNAPSHOT, TREE_XATTR,
};
use ffs2_core::quota::{QuotaRecord, QuotaSubject, QUOTA_RECORD_SIZE};
use ffs2_core::xattr::{decode_record, XATTR_RECORD_MAX};
use ffs2_core::refcount::Refcount;
use ffs2_core::snapshot::{
    collect_live_pins, list_records, SnapshotRecord, SNAPSHOT_STATE_LIVE,
};
use ffs2_core::superblock::{
    Superblock, BACKUP_RESERVE_BLOCKS, LOW_RESERVED_BLOCKS,
};
use ffs2_core::volume::TreeRoots;

use super::free_map::{AllocPolicy, FreeSpaceMap};
use super::ref_runs::RefcountRuns;
use super::tree::{self, Change, Item, TreeOps};
use super::{
    metadata_reserve, WError, WResult, MAX_CHECKSUM_BLOCKS, MAX_DIRENTS, MAX_EXTENTS,
    MAX_FREE_RANGES, MAX_INODES, MAX_QUOTAS, MAX_REFCOUNT_BLOCKS, MAX_TREE_NODES, MAX_XATTRS,
};

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct DirKey {
    pub dir: u64,
    pub hash: u64,
    pub name: Vec<u8>,
}

impl DirKey {
    pub fn new(dir: u64, hash: u64, name: &[u8]) -> Self {
        Self {
            dir,
            hash,
            name: name.to_vec(),
        }
    }

    pub fn key_bytes(&self) -> WResult<Vec<u8>> {
        let mut buf = [0u8; ffs2_core::key::MAX_KEY_LEN];
        let n = make_directory_key(self.dir, self.hash, &self.name, &mut buf)?;
        Ok(buf[..n].to_vec())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct XattrKey {
    pub ino: u64,
    pub namespace: u8,
    pub name: Vec<u8>,
}

impl XattrKey {
    pub fn new(ino: u64, namespace: u8, name: &[u8]) -> Self {
        Self {
            ino,
            namespace,
            name: name.to_vec(),
        }
    }

    pub fn key_bytes(&self) -> WResult<Vec<u8>> {
        let mut buf = [0u8; ffs2_core::key::MAX_KEY_LEN];
        let n = make_xattr_key(self.ino, self.namespace, &self.name, &mut buf)?;
        Ok(buf[..n].to_vec())
    }
}

pub struct Writer {
    pub sb: Superblock,
    pub roots: TreeRoots,
    pub root: TreeRoot,
    pub inodes: BTreeMap<u64, Inode>,
    pub extents: BTreeMap<(u64, u64), Extent>,
    pub dirs: BTreeMap<DirKey, DirEntry>,
    /// On-disk xattr value records, keyed exactly like tree 4.
    pub xattrs: BTreeMap<XattrKey, Vec<u8>>,
    /// Decoded tree-10 quota records, keyed exactly like tree 10.
    pub quotas: BTreeMap<QuotaSubject, QuotaRecord>,
    /// Blocks allocatable by the current transaction.
    pub free: FreeSpaceMap,
    /// Blocks freed by this transaction; not allocatable until commit lands.
    pub pending_free: FreeSpaceMap,
    pub refs: BTreeMap<u64, u32>,
    /// Coalesced runs derived from `refs`; kept in sync by
    /// [`Writer::refs_inc`]/[`Writer::refs_dec`].
    pub ref_runs: RefcountRuns,
    pub checksums: BTreeMap<u64, u32>,
    /// Data blocks whose checksum entry changed since the last published
    /// commit.  The commit path recomputes only the packed windows that
    /// contain them instead of walking every checksum in the volume.
    pub dirty_checksums: BTreeSet<u64>,
    pub free_inodes: BTreeSet<u64>,
    pub max_ino: u64,
    pub dirty_inodes: BTreeSet<u64>,
    pub dirty_extents: BTreeSet<(u64, u64)>,
    pub dirty_dirs: BTreeSet<DirKey>,
    pub dirty_xattrs: BTreeSet<XattrKey>,
    pub dirty_quotas: BTreeSet<QuotaSubject>,
    /// Tree 8 root (present once a snapshot exists) and its decoded records.
    pub snapshot: Option<TreeRoot>,
    pub snapshots: BTreeMap<u64, SnapshotRecord>,
    pub dirty_snapshots: BTreeSet<u64>,
    /// Blocks a live (or transitively retained) snapshot still references.
    /// They stay allocated and are never handed to `pending_free`.
    pub pinned: BTreeSet<u64>,
    pub pinned_data: BTreeSet<u64>,
    pub pinned_written: BTreeSet<u64>,
    pub tree_blocks: BTreeMap<u8, Vec<u64>>,
    pub metadata_reserve: u64,
    /// Canonical on-disk item list of the published checksum tree.  Commits
    /// diff the live checksums against this list and path-copy only the
    /// changed windows instead of rebuilding all ~130 nodes.
    pub published_checksums: Vec<Item>,
    /// True when `published_checksums` is already the canonical greedy packed
    /// window list.  A non-canonical image (for example two items covering the
    /// same 16-block window with disjoint bitmaps) still mounts, but its first
    /// commit takes the full canonical rebuild before the incremental path is
    /// enabled.
    pub checksum_canonical: bool,
    /// Monotonic revisions for the two inputs of the derived free/refcount
    /// tree fixed point.  `commit` caches each item list by revision so one
    /// commit does not walk the same map several times per loop iteration.
    pub refs_rev: u64,
    pub free_rev: u64,
    /// True after a grouped (soft) commit has written metadata nodes and
    /// updated the in-memory roots but has not yet published a superblock.
    /// A later durable commit must flush and publish even when there are no
    /// dirty items left.
    pub needs_publish: bool,
}

fn cap(count: usize, max: usize) -> WResult<()> {
    if count > max {
        return Err(WError::Unsupported);
    }
    Ok(())
}

/// Last failed `validate_light` predicate, printed with a commit failure.
pub static VALIDATE_SITE: AtomicU32 = AtomicU32::new(0);

pub fn validate_site() -> u32 { VALIDATE_SITE.load(Ordering::Relaxed) }

impl Writer {
    /// Load and strictly validate the writable state for a mounted volume.
    pub fn load<D: BlockDevice>(
        dev: &mut D,
        sb: Superblock,
        roots: TreeRoots,
        root: TreeRoot,
    ) -> WResult<Writer> {
        let seed = sb.checksum_seed;
        let backup_start = sb
            .total_blocks
            .checked_sub(BACKUP_RESERVE_BLOCKS)
            .ok_or(WError::Corrupt)?;
        if backup_start <= LOW_RESERVED_BLOCKS {
            return Err(WError::Corrupt);
        }

        let mut inodes: BTreeMap<u64, Inode> = BTreeMap::new();
        btree::iterate(dev, TREE_INODE, &roots.inode, seed, &mut |key, value| {
            let ino = decode_inode_key(key)?;
            if ino == 0 {
                return Err(ffs2_core::Error::Corrupt("inode key 0"));
            }
            if value.len() != INODE_RECORD_SIZE {
                return Err(ffs2_core::Error::Corrupt("inode value size"));
            }
            let mut arr = [0u8; INODE_RECORD_SIZE];
            arr.copy_from_slice(value);
            let inode = Inode::decode(&arr, seed)?;
            inode.validate_local()?;
            if inodes.insert(ino, inode).is_some() {
                return Err(ffs2_core::Error::DuplicateKey);
            }
            if inodes.len() > MAX_INODES {
                return Err(ffs2_core::Error::NoSpace);
            }
            Ok(())
        })?;
        if inodes.is_empty() {
            return Err(WError::Corrupt);
        }

        let mut extents: BTreeMap<(u64, u64), Extent> = BTreeMap::new();
        btree::iterate(dev, TREE_EXTENT, &roots.extent, seed, &mut |key, value| {
            let (ino, logical) = decode_extent_key(key)?;
            if value.len() != EXTENT_SIZE {
                return Err(ffs2_core::Error::Corrupt("extent value size"));
            }
            let mut arr = [0u8; EXTENT_SIZE];
            arr.copy_from_slice(value);
            let ext = Extent::decode(&arr)?;
            if ext.physical < LOW_RESERVED_BLOCKS || ext.end()? > backup_start {
                return Err(ffs2_core::Error::OutOfRange {
                    what: "extent physical range",
                    value: ext.physical,
                    limit: backup_start,
                });
            }
            Extent::logical_end(logical, ext.length)?;
            if extents.insert((ino, logical), ext).is_some() {
                return Err(ffs2_core::Error::DuplicateKey);
            }
            if extents.len() > MAX_EXTENTS {
                return Err(ffs2_core::Error::NoSpace);
            }
            Ok(())
        })?;

        let mut dirs: BTreeMap<DirKey, DirEntry> = BTreeMap::new();
        btree::iterate(dev, TREE_DIRECTORY, &roots.directory, seed, &mut |key, value| {
            let (dir, hash, name) = decode_directory_key(key)?;
            if value.len() != directory::DIRENT_SIZE {
                return Err(ffs2_core::Error::Corrupt("directory value size"));
            }
            if dir_hash(seed, &sb.uuid.0, name) != hash {
                return Err(ffs2_core::Error::Corrupt("directory name hash mismatch"));
            }
            let mut arr = [0u8; directory::DIRENT_SIZE];
            arr.copy_from_slice(value);
            let ent = DirEntry::decode(&arr)?;
            if ent.ino == 0 {
                return Err(ffs2_core::Error::Corrupt("directory entry inode 0"));
            }
            let dk = DirKey::new(dir, hash, name);
            if dirs.insert(dk, ent).is_some() {
                return Err(ffs2_core::Error::DuplicateKey);
            }
            if dirs.len() > MAX_DIRENTS {
                return Err(ffs2_core::Error::NoSpace);
            }
            Ok(())
        })?;

        let mut xattrs: BTreeMap<XattrKey, Vec<u8>> = BTreeMap::new();
        if let Some(xattr_root) = roots.xattr {
            btree::iterate(dev, TREE_XATTR, &xattr_root, seed, &mut |key, value| {
                let (ino, namespace, name) = decode_xattr_key(key)?;
                if !inodes.contains_key(&ino) {
                    return Err(ffs2_core::Error::Corrupt("xattr for missing inode"));
                }
                if value.len() > XATTR_RECORD_MAX {
                    return Err(ffs2_core::Error::Corrupt(
                        "xattr record exceeds the format limit",
                    ));
                }
                decode_record(seed, value)?;
                let key = XattrKey::new(ino, namespace, name);
                if xattrs.insert(key, value.to_vec()).is_some() {
                    return Err(ffs2_core::Error::DuplicateKey);
                }
                if xattrs.len() > MAX_XATTRS {
                    return Err(ffs2_core::Error::NoSpace);
                }
                Ok(())
            })?;
        }

        let mut quotas: BTreeMap<QuotaSubject, QuotaRecord> = BTreeMap::new();
        if let Some(quota_root) = roots.quota {
            btree::iterate(dev, TREE_QUOTA, &quota_root, seed, &mut |key, value| {
                let (quota_type, id) = decode_quota_key(key)?;
                let subject = QuotaSubject::new(
                    ffs2_core::quota::QuotaType::from_u8(quota_type)
                        .ok_or(ffs2_core::Error::Corrupt("quota type"))?,
                    id,
                );
                if value.len() != QUOTA_RECORD_SIZE {
                    return Err(ffs2_core::Error::Corrupt("quota value size"));
                }
                let mut arr = [0u8; QUOTA_RECORD_SIZE];
                arr.copy_from_slice(value);
                let record = QuotaRecord::decode(&arr)?;
                if quotas.insert(subject, record).is_some() {
                    return Err(ffs2_core::Error::DuplicateKey);
                }
                if quotas.len() > MAX_QUOTAS {
                    return Err(ffs2_core::Error::NoSpace);
                }
                Ok(())
            })?;
        }

        let mut free_extents: Vec<FreeExtent> = Vec::new();
        btree::iterate(dev, TREE_FREE, &roots.free, seed, &mut |key, value| {
            let _ = decode_free_key(key)?;
            let fe = FreeExtent::decode(key, value)?;
            let end = fe.end()?;
            if fe.start < LOW_RESERVED_BLOCKS || end > backup_start {
                return Err(ffs2_core::Error::OutOfRange {
                    what: "free extent",
                    value: fe.start,
                    limit: backup_start,
                });
            }
            if fe.group != FreeExtent::group_of(fe.start) || fe.crosses_group() {
                return Err(ffs2_core::Error::Corrupt("free extent crosses a group boundary"));
            }
            free_extents.push(fe);
            if free_extents.len() > MAX_FREE_RANGES {
                return Err(ffs2_core::Error::NoSpace);
            }
            Ok(())
        })?;
        let free = FreeSpaceMap::from_extents(&free_extents).map_err(|_| WError::Corrupt)?;

        let mut refs: BTreeMap<u64, u32> = BTreeMap::new();
        btree::iterate(dev, TREE_REFCOUNT, &roots.refcount, seed, &mut |key, value| {
            let (physical, length) = decode_refcount_key(key)?;
            let rc = Refcount::decode(key, value)?;
            let end = rc.end()?;
            if physical < LOW_RESERVED_BLOCKS || end > backup_start || length == 0 {
                return Err(ffs2_core::Error::OutOfRange {
                    what: "refcount range",
                    value: physical,
                    limit: backup_start,
                });
            }
            if (end - physical) as usize > MAX_REFCOUNT_BLOCKS
                || refs.len() + (end - physical) as usize > MAX_REFCOUNT_BLOCKS
            {
                return Err(ffs2_core::Error::NoSpace);
            }
            for p in physical..end {
                if refs.insert(p, rc.count).is_some() {
                    return Err(ffs2_core::Error::Corrupt("overlapping refcount ranges"));
                }
            }
            Ok(())
        })?;

        let mut checksums: BTreeMap<u64, u32> = BTreeMap::new();
        // The exact published item list is captured here (the tree walk below
        // already decodes every item) so a later commit can diff against it
        // and path-copy only changed windows.
        let mut published_checksums: Vec<Item> = Vec::new();
        btree::iterate(
            dev,
            TREE_CHECKSUM,
            &roots.checksum,
            seed,
            &mut |key, value| {
                let (physical, _count, _bitmap) = decode_checksum_key(key)?;
                let item = ChecksumItem::decode(key, value)?;
                published_checksums.push((key.to_vec(), value.to_vec()));
                // Canonical windows start at their lowest set bit and may
                // extend past the backup reserve with trailing bits clear.
                // Older images pinned the final window to
                // `backup_start - 16`, which could overlap the previous
                // window; that form is still accepted here, but its first
                // commit takes the full canonical rebuild because its item
                // list no longer matches this packer.
                if physical < LOW_RESERVED_BLOCKS || physical >= backup_start {
                    return Err(ffs2_core::Error::OutOfRange {
                        what: "checksum window",
                        value: physical,
                        limit: backup_start,
                    });
                }
                for i in 0..CHECKSUM_BLOCKS {
                    if item.bitmap & (1 << i) != 0 {
                        let block = item
                            .physical
                            .checked_add(i as u64)
                            .ok_or(ffs2_core::Error::Corrupt("checksum block"))?;
                        if block >= backup_start {
                            return Err(ffs2_core::Error::OutOfRange {
                                what: "checksum block",
                                value: block,
                                limit: backup_start,
                            });
                        }
                        if checksums.insert(block, item.crcs[i]).is_some() {
                            return Err(ffs2_core::Error::Corrupt("duplicate checksum entry"));
                        }
                        if checksums.len() > MAX_CHECKSUM_BLOCKS {
                            return Err(ffs2_core::Error::NoSpace);
                        }
                    }
                }
                Ok(())
            },
        )?;

        // Every node of every tree, with cycle/range/CRC validation.  The
        // cross-tree duplicate check catches a block claimed by two trees.
        let mut tree_blocks: BTreeMap<u8, Vec<u64>> = BTreeMap::new();
        let mut all_nodes: BTreeSet<u64> = BTreeSet::new();
        for (id, tree_root) in [
            (TREE_ROOT, root),
            (TREE_INODE, roots.inode),
            (TREE_EXTENT, roots.extent),
            (TREE_DIRECTORY, roots.directory),
            (TREE_FREE, roots.free),
            (TREE_CHECKSUM, roots.checksum),
            (TREE_REFCOUNT, roots.refcount),
        ] {
            let mut blocks = Vec::new();
            tree::collect_node_blocks(dev, id, &tree_root, seed, backup_start, sb.generation, &mut blocks)?;
            if blocks.len() > MAX_TREE_NODES {
                return Err(WError::Unsupported);
            }
            for b in &blocks {
                if !all_nodes.insert(*b) {
                    return Err(WError::Corrupt);
                }
            }
            tree_blocks.insert(id, blocks);
        }
        if let Some(xattr_root) = roots.xattr {
            let mut blocks = Vec::new();
            tree::collect_node_blocks(
                dev,
                TREE_XATTR,
                &xattr_root,
                seed,
                backup_start,
                sb.generation,
                &mut blocks,
            )?;
            if blocks.len() > MAX_TREE_NODES {
                return Err(WError::Unsupported);
            }
            for b in &blocks {
                if !all_nodes.insert(*b) {
                    return Err(WError::Corrupt);
                }
            }
            tree_blocks.insert(TREE_XATTR, blocks);
        }
        if let Some(quota_root) = roots.quota {
            let mut blocks = Vec::new();
            tree::collect_node_blocks(
                dev,
                TREE_QUOTA,
                &quota_root,
                seed,
                backup_start,
                sb.generation,
                &mut blocks,
            )?;
            if blocks.len() > MAX_TREE_NODES {
                return Err(WError::Unsupported);
            }
            for b in &blocks {
                if !all_nodes.insert(*b) {
                    return Err(WError::Corrupt);
                }
            }
            tree_blocks.insert(TREE_QUOTA, blocks);
        }

        // Tree 8 is optional.  Load its records and every block the snapshot
        // graph pins before validating the refcount/checksum accounting.
        let mut snapshots: BTreeMap<u64, SnapshotRecord> = BTreeMap::new();
        let mut pinned: BTreeSet<u64> = BTreeSet::new();
        let mut pinned_data: BTreeSet<u64> = BTreeSet::new();
        let mut pinned_written: BTreeSet<u64> = BTreeSet::new();
        if let Some(snapshot_root) = roots.snapshot {
            let mut blocks = Vec::new();
            tree::collect_node_blocks(
                dev,
                TREE_SNAPSHOT,
                &snapshot_root,
                seed,
                backup_start,
                sb.generation,
                &mut blocks,
            )?;
            if blocks.len() > MAX_TREE_NODES {
                return Err(WError::Unsupported);
            }
            for b in &blocks {
                if !all_nodes.insert(*b) {
                    return Err(WError::Corrupt);
                }
            }
            tree_blocks.insert(TREE_SNAPSHOT, blocks);
            list_records(dev, &sb, &snapshot_root, &mut |rec| {
                if rec.state != SNAPSHOT_STATE_LIVE {
                    return Err(ffs2_core::Error::Unsupported(
                        "deleting snapshot requires a completed delete",
                    ));
                }
                if snapshots.insert(rec.id, *rec).is_some() {
                    return Err(ffs2_core::Error::DuplicateKey);
                }
                if snapshots.len() > ffs2_core::snapshot::MAX_SNAPSHOT_RECORDS {
                    return Err(ffs2_core::Error::NoSpace);
                }
                Ok(())
            })?;
            let pins = collect_live_pins(dev, &sb, roots.snapshot.as_ref())?;
            if pins.nodes.len() + pins.data.len() > MAX_REFCOUNT_BLOCKS {
                return Err(WError::Unsupported);
            }
            let pin_nodes: BTreeSet<u64> = pins.nodes.iter().copied().collect();
            for b in &pins.data {
                if pin_nodes.contains(b) {
                    return Err(WError::Corrupt);
                }
            }
            for b in pins.nodes {
                pinned.insert(b);
            }
            for b in pins.data {
                pinned.insert(b);
                pinned_data.insert(b);
            }
            for b in pins.written_data {
                pinned_written.insert(b);
            }
        }

        let max_ino = inodes.keys().next_back().copied().unwrap_or(0);
        let ref_runs = RefcountRuns::from_refs(refs.iter().map(|(&b, &c)| (b, c)));
        // Confirm the captured item list is in canonical greedy-window order.
        // Normal host/kernel images always are; a hand-edited image can still
        // mount, and its first commit then takes the full rebuild path.
        let checksum_canonical =
            super::commit::checksum_items(&checksums, backup_start)
                .map(|items| items == published_checksums)
                .unwrap_or(false);
        let mut w = Writer {
            sb,
            roots,
            root,
            inodes,
            extents,
            dirs,
            xattrs,
            quotas,
            free,
            pending_free: FreeSpaceMap::new(),
            refs,
            ref_runs,
            checksums,
            dirty_checksums: BTreeSet::new(),
            free_inodes: BTreeSet::new(),
            max_ino,
            dirty_inodes: BTreeSet::new(),
            dirty_extents: BTreeSet::new(),
            dirty_dirs: BTreeSet::new(),
            dirty_xattrs: BTreeSet::new(),
            dirty_quotas: BTreeSet::new(),
            snapshot: roots.snapshot,
            snapshots,
            dirty_snapshots: BTreeSet::new(),
            pinned,
            pinned_data,
            pinned_written,
            tree_blocks,
            metadata_reserve: metadata_reserve(sb.total_blocks),
            published_checksums,
            checksum_canonical,
            refs_rev: 1,
            free_rev: 1,
            needs_publish: false,
        };
        w.validate_semantics(backup_start)?;
        // Heal persisted quota usage against the authoritative inode tree.
        // This only marks records dirty; the first commit persists them.
        w.refresh_quota_usage()?;
        Ok(w)
    }

    /// Semantic/cross-tree validation of a freshly loaded writable state.
    fn validate_semantics(&mut self, backup_start: u64) -> WResult<()> {
        let root = self.inodes.get(&1).ok_or(WError::Corrupt)?;
        if !root.is_dir() || root.parent_ino != 1 {
            return Err(WError::Corrupt);
        }

        // Per-inode extent coverage and the exact refcount expectation.
        let mut expected: BTreeMap<u64, u32> = BTreeMap::new();
        for blocks in self.tree_blocks.values() {
            for &b in blocks {
                let e = expected.entry(b).or_insert(0);
                *e = e.checked_add(1).ok_or(WError::Corrupt)?;
                if expected.len() > MAX_REFCOUNT_BLOCKS {
                    return Err(WError::Unsupported);
                }
            }
        }

        let mut prev_ino = 0u64;
        let mut prev_end = 0u64;
        let mut blocks_for: BTreeMap<u64, u64> = BTreeMap::new();
        for (&(ino, logical), ext) in &self.extents {
            if ino != prev_ino {
                if prev_ino != 0 && prev_end > 0 {
                    // checked below via size
                }
                prev_ino = ino;
                prev_end = 0;
            }
            let inode = self.inodes.get(&ino).ok_or(WError::Corrupt)?;
            if !inode.is_file() {
                return Err(WError::Corrupt);
            }
            if inode.inline_len > 0 {
                return Err(WError::Corrupt);
            }
            let file_blocks = file_blocks(inode.size);
            let lend = Extent::logical_end(logical, ext.length)?;
            if lend > file_blocks {
                return Err(WError::Corrupt);
            }
            if logical < prev_end {
                return Err(WError::Corrupt);
            }
            prev_end = lend;
            *blocks_for.entry(ino).or_insert(0) += ext.length as u64;
            let p_end = ext.physical + ext.length as u64;
            if (p_end - ext.physical) as usize + expected.len() > MAX_REFCOUNT_BLOCKS {
                return Err(WError::Unsupported);
            }
            for p in ext.physical..p_end {
                let e = expected.entry(p).or_insert(0);
                *e = e.checked_add(1).ok_or(WError::Corrupt)?;
            }
        }
        for (&ino, &blocks) in &blocks_for {
            let inode = self.inodes.get(&ino).ok_or(WError::Corrupt)?;
            if inode.blocks != blocks {
                return Err(WError::Corrupt);
            }
        }
        for (&ino, inode) in &self.inodes {
            if inode.is_file() && inode.inline_len == 0 {
                let blocks = blocks_for.get(&ino).copied().unwrap_or(0);
                if inode.blocks != blocks {
                    return Err(WError::Corrupt);
                }
            }
        }

        // Directory targets and types.
        for (key, ent) in &self.dirs {
            let parent = self.inodes.get(&key.dir).ok_or(WError::Corrupt)?;
            if !parent.is_dir() {
                return Err(WError::Corrupt);
            }
            let target = self.inodes.get(&ent.ino).ok_or(WError::Corrupt)?;
            match directory::file_type_from_inode(target) {
                Some(kind) if kind == ent.file_type => {}
                Some(_) => return Err(WError::Corrupt),
                None => return Err(WError::Unsupported),
            }
        }
        for (&ino, inode) in &self.inodes {
            if ino != 1 {
                let parent = self.inodes.get(&inode.parent_ino).ok_or(WError::Corrupt)?;
                if !parent.is_dir() {
                    return Err(WError::Corrupt);
                }
            }
        }

        // Xattrs name live inodes; ACL values must decode and agree with the
        // mode permission class, and a default ACL is directory-only.
        for (key, record) in &self.xattrs {
            let inode = self.inodes.get(&key.ino).ok_or(WError::Corrupt)?;
            let value = decode_record(self.seed(), record).map_err(|_| WError::Corrupt)?;
            if let Some(kind) = ffs2_core::xattr::acl_kind(key.namespace, &key.name) {
                let acl = ffs2_core::acl::PosixAcl::decode(value).map_err(|_| WError::Corrupt)?;
                if kind == ffs2_core::acl::AclKind::Access
                    && (inode.mode & 0o777) != acl.mode_perm_bits() as u32
                {
                    return Err(WError::Corrupt);
                }
                if kind == ffs2_core::acl::AclKind::Default && !inode.is_dir() {
                    return Err(WError::Corrupt);
                }
            }
        }

        // Refcounts are authoritative and must match exactly.  A pinned block
        // is still allocated but is not reachable from the live roots, so it
        // contributes one allocation reference without changing a live block's
        // reference count.
        for &b in &self.pinned {
            expected.entry(b).or_insert(1);
        }
        if expected != self.refs {
            return Err(WError::Corrupt);
        }

        // Checksums cover exactly the written live data blocks plus the
        // written data blocks retained by snapshots.
        let mut data_blocks: BTreeSet<u64> = BTreeSet::new();
        for ext in self.extents.values() {
            if ext.flags & EXTENT_UNWRITTEN != 0 {
                continue;
            }
            for p in ext.physical..ext.physical + ext.length as u64 {
                if !data_blocks.insert(p) {
                    // Shared extents may reference the same physical block
                    // more than once; that still has exactly one checksum.
                }
                if data_blocks.len() > MAX_CHECKSUM_BLOCKS {
                    return Err(WError::Unsupported);
                }
            }
        }
        for &p in &self.pinned_written {
            data_blocks.insert(p);
            if data_blocks.len() > MAX_CHECKSUM_BLOCKS {
                return Err(WError::Unsupported);
            }
        }
        if data_blocks.len() != self.checksums.len() {
            return Err(WError::Corrupt);
        }
        for p in &data_blocks {
            if !self.checksums.contains_key(p) {
                return Err(WError::Corrupt);
            }
        }
        for (&ino, _) in &self.inodes {
            let _ = ino;
        }

        // Block accounting: reserved low blocks + backup reserve + allocated
        // distinct blocks + free blocks must cover the volume exactly.
        let allocated = expected.len() as u64;
        let accounted = LOW_RESERVED_BLOCKS
            .checked_add(BACKUP_RESERVE_BLOCKS)
            .and_then(|v| v.checked_add(allocated))
            .and_then(|v| v.checked_add(self.free.len()))
            .ok_or(WError::Corrupt)?;
        if accounted != self.sb.total_blocks {
            return Err(WError::Corrupt);
        }
        if backup_start + BACKUP_RESERVE_BLOCKS != self.sb.total_blocks {
            return Err(WError::Corrupt);
        }
        let _ = backup_start;

        self.free.check()?;
        Ok(())
    }

    pub fn seed(&self) -> u32 {
        self.sb.checksum_seed
    }

    pub fn commit_generation(&self) -> WResult<u64> {
        self.sb.generation.checked_add(1).ok_or(WError::Corrupt)
    }

    pub fn backup_start(&self) -> u64 {
        self.sb.total_blocks - BACKUP_RESERVE_BLOCKS
    }

    pub fn live_free(&self) -> u64 {
        self.free.len()
    }

    pub fn pending_free(&self) -> u64 {
        self.pending_free.len()
    }

    pub fn final_free(&self) -> FreeSpaceMap {
        self.free.merged(&self.pending_free)
    }

    pub fn dirty_count(&self) -> usize {
        self.dirty_inodes.len()
            + self.dirty_extents.len()
            + self.dirty_dirs.len()
            + self.dirty_xattrs.len()
            + self.dirty_quotas.len()
            + self.dirty_snapshots.len()
            + self.dirty_checksums.len()
    }

    pub fn validate_light(&self) -> WResult<()> {
        let Some(root) = self.inodes.get(&1) else {
            VALIDATE_SITE.store(1, Ordering::Relaxed);
            return Err(WError::Corrupt);
        };
        if !root.is_dir() {
            VALIDATE_SITE.store(2, Ordering::Relaxed);
            return Err(WError::Corrupt);
        }
        if let Err(e) = self.free.check() {
            VALIDATE_SITE.store(3, Ordering::Relaxed);
            return Err(e);
        }
        if let Err(e) = self.pending_free.check() {
            VALIDATE_SITE.store(4, Ordering::Relaxed);
            return Err(e);
        }
        // Cheap aggregate check that the derived run index stays in sync with
        // the per-block refcount map after every mutation.
        if self.ref_runs.block_count() != self.refs.len() as u64 {
            VALIDATE_SITE.store(5, Ordering::Relaxed);
            return Err(WError::Corrupt);
        }
        for (_, inode) in &self.inodes {
            if inode.nlink == 0 {
                VALIDATE_SITE.store(6, Ordering::Relaxed);
                return Err(WError::Corrupt);
            }
        }
        Ok(())
    }

    pub fn alloc_ino(&mut self) -> WResult<u64> {
        if let Some(ino) = self.free_inodes.iter().next().copied() {
            self.free_inodes.remove(&ino);
            return Ok(ino);
        }
        self.max_ino = self.max_ino.checked_add(1).ok_or(WError::Corrupt)?;
        Ok(self.max_ino)
    }

    pub fn release_ino(&mut self, ino: u64) {
        if ino != 0 && !self.inodes.contains_key(&ino) {
            self.free_inodes.insert(ino);
        }
    }

    pub fn refs_inc(&mut self, block: u64) -> WResult<()> {
        if block < LOW_RESERVED_BLOCKS || block >= self.backup_start() {
            return Err(WError::Corrupt);
        }
        let entry = self.refs.entry(block).or_insert(0);
        *entry = entry.checked_add(1).ok_or(WError::Corrupt)?;
        if self.refs.len() > MAX_REFCOUNT_BLOCKS {
            return Err(WError::Unsupported);
        }
        if !self.ref_runs.inc(block) {
            return Err(WError::Corrupt);
        }
        self.refs_rev = self.refs_rev.wrapping_add(1);
        Ok(())
    }

    pub fn refs_dec(&mut self, block: u64) -> WResult<u32> {
        let out = match self.refs.get_mut(&block) {
            Some(count) if *count > 1 => {
                *count -= 1;
                Ok(*count)
            }
            Some(_) => {
                self.refs.remove(&block);
                Ok(0)
            }
            None => Err(WError::Corrupt),
        };
        match out {
            Ok(count) => {
                match self.ref_runs.dec(block) {
                    Some(run_count) if run_count == count => {}
                    _ => return Err(WError::Corrupt),
                }
                self.refs_rev = self.refs_rev.wrapping_add(1);
                Ok(count)
            }
            Err(e) => Err(e),
        }
    }

    /// Increment a fresh contiguous range (a new allocation).  Every block in
    /// `start..start+n` must be absent from `refs`; the free map guarantees
    /// that.  The run index is updated once for the whole range, so a 64 KiB
    /// data extent or a metadata reservation does not pay one run-tree update
    /// per block.
    pub fn refs_inc_run(&mut self, start: u64, n: u64) -> WResult<()> {
        if n == 0 {
            return Ok(());
        }
        let end = start.checked_add(n).ok_or(WError::Corrupt)?;
        if start < LOW_RESERVED_BLOCKS || end > self.backup_start() {
            return Err(WError::Corrupt);
        }
        if n > u32::MAX as u64 {
            return Err(WError::Unsupported);
        }
        for b in start..end {
            if self.refs.contains_key(&b) {
                return Err(WError::Corrupt);
            }
            self.refs.insert(b, 1);
            if self.refs.len() > MAX_REFCOUNT_BLOCKS {
                return Err(WError::Unsupported);
            }
        }
        if !self.ref_runs.inc_run(start, n as u32) {
            return Err(WError::Corrupt);
        }
        self.refs_rev = self.refs_rev.wrapping_add(1);
        Ok(())
    }

    pub fn alloc_meta_one(&mut self) -> WResult<u64> {
        let block = self.free.alloc_run(1, AllocPolicy::LargestFit)?;
        self.free_rev = self.free_rev.wrapping_add(1);
        self.refs_inc(block)?;
        Ok(block)
    }

    pub fn alloc_meta(&mut self, n: u64) -> WResult<Vec<u64>> {
        if n == 0 {
            return Ok(Vec::new());
        }
        if n > MAX_TREE_NODES as u64 {
            return Err(WError::NoSpace);
        }
        let mut out = Vec::with_capacity(n as usize);
        if let Ok(start) = self.free.alloc_run(n, AllocPolicy::LargestFit) {
            self.free_rev = self.free_rev.wrapping_add(1);
            self.refs_inc_run(start, n)?;
            for i in 0..n {
                out.push(start + i);
            }
            return Ok(out);
        }
        for _ in 0..n {
            out.push(self.alloc_meta_one()?);
        }
        Ok(out)
    }

    /// Give back a reservation block that the final tree shape does not use.
    /// It goes to `pending_free`, not the live map: the commit's free-tree
    /// item list must include it, but the block must not be allocatable again
    /// before this transaction publishes.  Returning it to the live map made
    /// the free/refcount fixed point oscillate: a release created a singleton
    /// extent, BestFit immediately reallocated that same block, and the
    /// required node count ping-ponged until the 64-iteration budget failed a
    /// valid Firefox profile write with `Corrupt`.
    pub fn release_meta(&mut self, block: u64) -> WResult<()> {
        if block >= self.backup_start() || block < LOW_RESERVED_BLOCKS {
            return Err(WError::Corrupt);
        }
        let count = self.refs_dec(block)?;
        if count != 0 {
            return Err(WError::Corrupt);
        }
        self.pending_free.free_one(block);
        self.free_rev = self.free_rev.wrapping_add(1);
        Ok(())
    }

    /// Free a metadata tree block.  It must have exactly one reference.  A
    /// block retained by a snapshot stays allocated at refcount 1.
    pub fn free_meta(&mut self, block: u64) -> WResult<()> {
        if self.pinned.contains(&block) {
            return Ok(());
        }
        let count = self.refs_dec(block)?;
        if count != 0 {
            return Err(WError::Corrupt);
        }
        self.pending_free.free_one(block);
        self.free_rev = self.free_rev.wrapping_add(1);
        Ok(())
    }

    pub fn free_data_block(&mut self, block: u64) -> WResult<()> {
        if self.pinned.contains(&block) {
            return Ok(());
        }
        let count = self.refs_dec(block)?;
        if count == 0 {
            if self.checksums.remove(&block).is_some() {
                self.dirty_checksums.insert(block);
            }
            self.pending_free.free_one(block);
            self.free_rev = self.free_rev.wrapping_add(1);
        }
        Ok(())
    }

    /// Update the checksum of one written data block.  The block joins the
    /// dirty set so the commit can recompute just its packed window.
    pub fn set_checksum(&mut self, block: u64, crc: u32) {
        self.checksums.insert(block, crc);
        self.dirty_checksums.insert(block);
    }

    pub fn alloc_data_run(&mut self, n: u64) -> WResult<u64> {
        let start = self.free.alloc_run(n, AllocPolicy::BestFit)?;
        self.free_rev = self.free_rev.wrapping_add(1);
        self.refs_inc_run(start, n)?;
        Ok(start)
    }

    pub fn require_data_space(&self, need: u64) -> WResult<()> {
        if need == 0 {
            return Ok(());
        }
        let avail = self.free.len();
        if avail < need.saturating_add(self.metadata_reserve) {
            return Err(WError::NoSpace);
        }
        Ok(())
    }

    pub fn require_meta_space(&self, need: u64) -> WResult<()> {
        if self.free.len() < need {
            return Err(WError::NoSpace);
        }
        Ok(())
    }

    pub fn touch_inode(&mut self, ino: u64) {
        self.dirty_inodes.insert(ino);
    }

    pub fn touch_extent(&mut self, ino: u64, logical: u64) {
        self.dirty_extents.insert((ino, logical));
    }

    pub fn touch_dir(&mut self, key: DirKey) {
        self.dirty_dirs.insert(key);
    }

    pub fn touch_xattr(&mut self, key: XattrKey) {
        self.dirty_xattrs.insert(key);
    }

    pub fn inode_changes(&self) -> WResult<Vec<Change>> {
        let seed = self.seed();
        let mut out = Vec::new();
        for &ino in &self.dirty_inodes {
            let mut key = [0u8; ffs2_core::key::MAX_KEY_LEN];
            let n = make_inode_key(ino, &mut key)?;
            match self.inodes.get(&ino) {
                Some(inode) => {
                    let mut rec = [0u8; INODE_RECORD_SIZE];
                    inode.encode(&mut rec, seed)?;
                    out.push(Change::Put(key[..n].to_vec(), rec.to_vec()));
                }
                None => out.push(Change::Del(key[..n].to_vec())),
            }
        }
        Ok(out)
    }

    pub fn extent_changes(&self) -> WResult<Vec<Change>> {
        let mut out = Vec::new();
        for &(ino, logical) in &self.dirty_extents {
            let mut key = [0u8; ffs2_core::key::MAX_KEY_LEN];
            let n = make_extent_key(ino, logical, &mut key)?;
            match self.extents.get(&(ino, logical)) {
                Some(ext) => {
                    let mut val = [0u8; EXTENT_SIZE];
                    ext.encode(&mut val)?;
                    out.push(Change::Put(key[..n].to_vec(), val.to_vec()));
                }
                None => out.push(Change::Del(key[..n].to_vec())),
            }
        }
        Ok(out)
    }

    pub fn dir_changes(&self) -> WResult<Vec<Change>> {
        let mut out = Vec::new();
        for key in &self.dirty_dirs {
            let k = key.key_bytes()?;
            match self.dirs.get(key) {
                Some(ent) => {
                    let mut val = [0u8; directory::DIRENT_SIZE];
                    ent.encode(&mut val)?;
                    out.push(Change::Put(k, val.to_vec()));
                }
                None => out.push(Change::Del(k)),
            }
        }
        Ok(out)
    }

    pub fn xattr_changes(&self) -> WResult<Vec<Change>> {
        let mut out = Vec::new();
        for key in &self.dirty_xattrs {
            let k = key.key_bytes()?;
            match self.xattrs.get(key) {
                Some(value) => out.push(Change::Put(k, value.clone())),
                None => out.push(Change::Del(k)),
            }
        }
        Ok(out)
    }

    pub fn xattrs_for(&self, ino: u64) -> Vec<(XattrKey, Vec<u8>)> {
        self.xattrs
            .range(XattrKey::new(ino, 0, &[])..)
            .take_while(|(k, _)| k.ino == ino)
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }

    pub fn quota_changes(&self) -> WResult<Vec<Change>> {
        let mut out = Vec::new();
        for subject in &self.dirty_quotas {
            let mut key = [0u8; ffs2_core::key::MAX_KEY_LEN];
            let n = make_quota_key(subject.quota_type.as_u8(), subject.id, &mut key)?;
            match self.quotas.get(subject) {
                Some(record) => {
                    let mut val = [0u8; QUOTA_RECORD_SIZE];
                    record.encode(&mut val)?;
                    out.push(Change::Put(key[..n].to_vec(), val.to_vec()));
                }
                None => out.push(Change::Del(key[..n].to_vec())),
            }
        }
        Ok(out)
    }

    /// Complete tree-10 item set in key order, used to build the tree the
    /// first time a quota record is written.
    pub fn quota_items(&self) -> WResult<Vec<Item>> {
        let mut items: Vec<Item> = Vec::new();
        for (subject, record) in &self.quotas {
            let mut key = [0u8; ffs2_core::key::MAX_KEY_LEN];
            let n = make_quota_key(subject.quota_type.as_u8(), subject.id, &mut key)?;
            let mut val = [0u8; QUOTA_RECORD_SIZE];
            record.encode(&mut val)?;
            items.push((key[..n].to_vec(), val.to_vec()));
        }
        items.sort_unstable_by(|a, b| cmp_keys(TREE_QUOTA, &a.0, &b.0));
        Ok(items)
    }

    /// Recompute the persisted `used_*` fields from the inode tree.  Called by
    /// the first commit that touches a quota record and by `fsquota sync` so
    /// the stored counters never drift from the extents that actually exist.
    pub fn refresh_quota_usage(&mut self) -> WResult<usize> {
        let mut changed = 0usize;
        let kinds = [
            ffs2_core::quota::QuotaType::User,
            ffs2_core::quota::QuotaType::Group,
            ffs2_core::quota::QuotaType::Project,
        ];
        let block_size = ffs2_core::block::BLOCK_SIZE as u64;
        for kind in kinds {
            let mut usage: BTreeMap<u64, (u64, u64)> = BTreeMap::new();
            for inode in self.inodes.values() {
                let id = QuotaSubject::of_inode(inode, kind).id;
                let ent = usage.entry(id).or_insert((0, 0));
                ent.0 = ent.0.saturating_add(inode.blocks);
                ent.1 = ent.1.saturating_add(1);
            }
            let subjects: Vec<QuotaSubject> = self
                .quotas
                .keys()
                .copied()
                .filter(|s| s.quota_type == kind)
                .collect();
            for subject in subjects {
                let (blocks, inodes) = usage.get(&subject.id).copied().unwrap_or((0, 0));
                let bytes = blocks.saturating_mul(block_size);
                let record = self.quotas.get_mut(&subject).ok_or(WError::Corrupt)?;
                if record.used_bytes != bytes || record.used_inodes != inodes {
                    record.used_bytes = bytes;
                    record.used_inodes = inodes;
                    self.dirty_quotas.insert(subject);
                    changed += 1;
                }
            }
        }
        Ok(changed)
    }

    pub fn quota_set(
        &mut self,
        subject: QuotaSubject,
        soft_bytes: u64,
        hard_bytes: u64,
        soft_inodes: u64,
        hard_inodes: u64,
    ) -> WResult<()> {
        if hard_bytes != 0 && soft_bytes > hard_bytes {
            return Err(WError::Invalid);
        }
        if hard_inodes != 0 && soft_inodes > hard_inodes {
            return Err(WError::Invalid);
        }
        let mut record = self.quotas.get(&subject).copied().unwrap_or_default();
        record.soft_bytes = soft_bytes;
        record.hard_bytes = hard_bytes;
        record.soft_inodes = soft_inodes;
        record.hard_inodes = hard_inodes;
        record.validate().map_err(|_| WError::Invalid)?;
        self.quotas.insert(subject, record);
        self.dirty_quotas.insert(subject);
        Ok(())
    }

    pub fn quota_get(&self, subject: QuotaSubject) -> Option<QuotaRecord> {
        self.quotas.get(&subject).copied()
    }

    pub fn quota_remove(&mut self, subject: QuotaSubject) -> bool {
        let present = self.quotas.remove(&subject).is_some();
        if present {
            self.dirty_quotas.insert(subject);
        }
        present
    }

    pub fn quota_list<F: FnMut(QuotaSubject, QuotaRecord)>(&self, mut f: F) -> usize {
        let mut n = 0;
        for (subject, record) in &self.quotas {
            f(*subject, *record);
            n += 1;
        }
        n
    }

    /// Check that charging `blocks` more 4 KiB blocks to `uid`/`gid` stays
    /// inside every configured hard limit.  A class without a record is not
    /// accounted.  Soft limits are reported by `fsquota` but not enforced
    /// until a grace-deadline implementation lands; the hard limit is the
    /// enforceable ceiling.
    pub fn quota_check_blocks(&self, uid: u32, gid: u32, blocks: u64) -> WResult<()> {
        if self.quotas.is_empty() || blocks == 0 {
            return Ok(());
        }
        let block_size = ffs2_core::block::BLOCK_SIZE as u64;
        for subject in [
            QuotaSubject::user(uid),
            QuotaSubject::group(gid),
        ] {
            if let Some(record) = self.quotas.get(&subject) {
                if record.hard_bytes != 0 {
                    let projected = record
                        .used_bytes
                        .saturating_add(blocks.saturating_mul(block_size));
                    if projected > record.hard_bytes {
                        return Err(WError::Quota);
                    }
                }
            }
        }
        Ok(())
    }

    /// Check that one more inode charged to `uid`/`gid` stays inside every
    /// configured inode hard limit.
    pub fn quota_check_inode(&self, uid: u32, gid: u32) -> WResult<()> {
        if self.quotas.is_empty() {
            return Ok(());
        }
        for subject in [
            QuotaSubject::user(uid),
            QuotaSubject::group(gid),
        ] {
            if let Some(record) = self.quotas.get(&subject) {
                if record.hard_inodes != 0 && record.used_inodes.saturating_add(1) > record.hard_inodes
                {
                    return Err(WError::Quota);
                }
            }
        }
        Ok(())
    }

    /// Apply an inode/block charge delta to the persisted records.  `delta`
    /// may be negative for a release.  Only subjects with a record are
    /// touched; a release can never take usage below zero.
    pub fn quota_apply(
        &mut self,
        uid: u32,
        gid: u32,
        block_delta: i64,
        inode_delta: i64,
    ) {
        if self.quotas.is_empty() {
            return;
        }
        let block_size = ffs2_core::block::BLOCK_SIZE as u64;
        let byte_delta = block_delta.saturating_mul(block_size as i64);
        for subject in [
            QuotaSubject::user(uid),
            QuotaSubject::group(gid),
        ] {
            let Some(record) = self.quotas.get_mut(&subject) else {
                continue;
            };
            if byte_delta >= 0 {
                record.used_bytes = record.used_bytes.saturating_add(byte_delta as u64);
            } else {
                record.used_bytes = record
                    .used_bytes
                    .saturating_sub(byte_delta.unsigned_abs());
            }
            if inode_delta >= 0 {
                record.used_inodes = record.used_inodes.saturating_add(inode_delta as u64);
            } else {
                record.used_inodes = record
                    .used_inodes
                    .saturating_sub(inode_delta.unsigned_abs());
            }
            self.dirty_quotas.insert(subject);
        }
    }

    /// Adjust the quota charge of `ino` after its allocation changed from
    /// `old_blocks` to the current `inode.blocks`, charging the inode's own
    /// uid/gid.  The block delta is signed so growth and shrink share a path.
    pub fn quota_adjust_blocks(&mut self, ino: u64, old_blocks: u64) -> WResult<()> {
        if self.quotas.is_empty() {
            return Ok(());
        }
        let inode = *self.inodes.get(&ino).ok_or(WError::Corrupt)?;
        let new_blocks = inode.blocks;
        if new_blocks > old_blocks {
            self.quota_check_blocks(inode.uid, inode.gid, new_blocks - old_blocks)?;
        }
        let delta = new_blocks as i64 - old_blocks as i64;
        if delta != 0 {
            self.quota_apply(inode.uid, inode.gid, delta, 0);
        }
        Ok(())
    }

    /// Charge a newly created inode (one inode, zero blocks).
    pub fn quota_charge_inode(&mut self, uid: u32, gid: u32) -> WResult<()> {
        self.quota_check_inode(uid, gid)?;
        self.quota_apply(uid, gid, 0, 1);
        Ok(())
    }

    /// Release an inode and its blocks (last unlink / rmdir).
    pub fn quota_release_inode(&mut self, inode: &Inode) {
        self.quota_apply(inode.uid, inode.gid, -(inode.blocks as i64), -1);
    }

    /// Move a chowned inode's charge from its old to its new uid/gid.
    pub fn quota_rehome(&mut self, old: &Inode, new: &Inode) {
        if self.quotas.is_empty() {
            return;
        }
        self.quota_apply(old.uid, old.gid, -(old.blocks as i64), -1);
        self.quota_apply(new.uid, new.gid, new.blocks as i64, 1);
    }

    /// The effective (soft, hard) limits a charge against `subject` must obey,
    /// or `None` when no quota record exists (no accounting for that class).
    pub fn quota_limits(
        &self,
        subject: QuotaSubject,
    ) -> Option<(u64, u64, u64, u64)> {
        self.quotas
            .get(&subject)
            .map(|r| (r.soft_bytes, r.hard_bytes, r.soft_inodes, r.hard_inodes))
    }

    /// Usage of one quota class across all inodes: `(blocks, inodes)` for the
    /// subject id, in 4 KiB blocks.  The persisted record is only a cache; the
    /// inode tree is authoritative.
    pub fn quota_usage(&self, kind: ffs2_core::quota::QuotaType, id: u64) -> (u64, u64) {
        let mut blocks = 0u64;
        let mut inodes = 0u64;
        for inode in self.inodes.values() {
            if QuotaSubject::of_inode(inode, kind).id == id {
                blocks = blocks.saturating_add(inode.blocks);
                inodes += 1;
            }
        }
        (blocks, inodes)
    }

    pub fn sort_changes(tree_id: u8, changes: &mut [Change]) {
        // The change set is keyed by a B-tree key, so every key is unique;
        // stability is not required.  `sort_by` (Rust's stable merge sort)
        // can recurse deeply on a large change set and overflowed the 16 KiB
        // kernel task stack during Firefox profile commits (CR2 == RSP in
        // `core::slice::sort::stable::drift::sort`).  `sort_unstable_by` is
        // in-place introsort with O(log n) stack and no heap scratch.
        changes.sort_unstable_by(|a, b| cmp_keys(tree_id, a.key(), b.key()));
    }

    pub fn clear_dirty(&mut self) {
        self.dirty_inodes.clear();
        self.dirty_extents.clear();
        self.dirty_dirs.clear();
        self.dirty_xattrs.clear();
        self.dirty_quotas.clear();
        self.dirty_snapshots.clear();
        self.dirty_checksums.clear();
    }

    /// Visit one directory's entries in on-disk hash/name order.  This is the
    /// same order the directory B-tree yields, but it reads the in-memory
    /// writable state so a grouped-commit batch can see its own staged
    /// entries before any metadata is written.
    pub fn readdir_from<F: FnMut(&[u8], DirEntry)>(&self, dir: u64, cb: &mut F) {
        let start = DirKey::new(dir, 0, &[]);
        for (key, ent) in self.dirs.range(start..) {
            if key.dir != dir {
                break;
            }
            cb(&key.name, *ent);
        }
    }

    pub fn extents_for(&self, ino: u64) -> Vec<(u64, Extent)> {
        self.extents
            .range((ino, 0)..=(ino, u64::MAX))
            .map(|(&(_, logical), &ext)| (logical, ext))
            .collect()
    }

    pub fn extent_at(&self, ino: u64, logical: u64) -> Option<Extent> {
        self.extents.get(&(ino, logical)).copied()
    }

    pub fn has_dir_children(&self, dir: u64) -> bool {
        self.dirs
            .range(DirKey::new(dir, 0, &[])..)
            .next()
            .map(|(k, _)| k.dir == dir)
            .unwrap_or(false)
    }

    pub fn lookup(&self, dir: u64, hash: u64, name: &[u8]) -> Option<DirEntry> {
        self.dirs.get(&DirKey::new(dir, hash, name)).copied()
    }
}

pub fn file_blocks(size: u64) -> u64 {
    if size == 0 {
        0
    } else {
        size.saturating_add(ffs2_core::block::BLOCK_SIZE as u64 - 1)
            / ffs2_core::block::BLOCK_SIZE as u64
    }
}

/// Allocator hooks for the path-copying B-tree engine.
pub struct StateOps<'a> {
    pub state: &'a mut Writer,
    pub allocated: u64,
    /// Blocks written by this path copy, and replaced blocks handed to the
    /// deferred free.  The caller uses these to keep `tree_blocks` accurate
    /// for an incrementally updated tree.
    pub new_nodes: Vec<u64>,
    pub freed_nodes: Vec<u64>,
}

impl<'a> TreeOps for StateOps<'a> {
    fn alloc_node(&mut self) -> WResult<u64> {
        let b = self.state.alloc_meta_one()?;
        self.allocated += 1;
        self.new_nodes.push(b);
        Ok(b)
    }

    fn free_node(&mut self, block: u64) -> WResult<()> {
        self.freed_nodes.push(block);
        self.state.free_meta(block)
    }
}
