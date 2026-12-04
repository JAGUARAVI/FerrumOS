//! In-memory filesystem state loaded from a FerrumFS2 image.
//!
//! Loading is authoritative: the trees on disk define the state. The writer
//! keeps item maps, a live free-space map, a deferred-free map for blocks whose
//! freeing is not yet committed, and the authoritative refcount map. Dirty key
//! sets turn mutations into COW B-tree changes at commit time.
//!
//! The inode allocator is a bitmap/free-list rebuilt from the inode tree. The
//! inode tree is the on-disk source of truth, so no extra allocator tree is
//! needed and a crash cannot leak inode numbers.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::vec::Vec;

use ffs2_core::block::{read_block, Block, BlockDevice, BLOCK_SIZE};
use ffs2_core::btree::{self, TreeRoot};
use ffs2_core::checksum::{ChecksumItem, CHECKSUM_BLOCKS};
use ffs2_core::directory::DirEntry;
use ffs2_core::error::Error;
use ffs2_core::extent::{Extent, EXTENT_UNWRITTEN};
use ffs2_core::free_space::FreeExtent;
use ffs2_core::inode::{Inode, INODE_RECORD_SIZE};
use ffs2_core::key::{
    cmp_keys, decode_checksum_key, decode_directory_key, decode_extent_key, decode_free_key,
    decode_inode_key, decode_quota_key, decode_refcount_key, decode_xattr_key,
    make_directory_key, make_extent_key, make_inode_key, make_quota_key, make_xattr_key,
    TREE_CHECKSUM, TREE_DIRECTORY, TREE_EXTENT, TREE_FREE, TREE_INODE, TREE_QUOTA,
    TREE_REFCOUNT, TREE_ROOT, TREE_XATTR,
};
use ffs2_core::quota::{QuotaRecord, QuotaSubject, QUOTA_RECORD_SIZE};
use ffs2_core::refcount::Refcount;
use ffs2_core::superblock::{Superblock, BACKUP_RESERVE_BLOCKS, LOW_RESERVED_BLOCKS};
use ffs2_core::xattr::{decode_record, XATTR_RECORD_MAX};
use ffs2_core::volume::{load_tree_roots, scan_superblock_slots, TreeRoots, Volume};

use crate::error::{WResult, WriteError};
use crate::free_map::{AllocPolicy, FreeSpaceMap};
use crate::hash::{fnv1a, Hash64};
use crate::tree::{self, Change, Item};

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

#[derive(Clone, Debug)]
pub struct State {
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
    /// Blocks freed by the current transaction; not allocatable until commit.
    pub pending_free: FreeSpaceMap,
    pub refs: BTreeMap<u64, u32>,
    pub checksums: BTreeMap<u64, u32>,
    pub used_inodes: BTreeSet<u64>,
    pub free_inodes: BTreeSet<u64>,
    pub max_ino: u64,
    pub dirty_inodes: BTreeSet<u64>,
    pub dirty_extents: BTreeSet<(u64, u64)>,
    pub dirty_dirs: BTreeSet<DirKey>,
    pub dirty_xattrs: BTreeSet<XattrKey>,
    /// Quota subjects whose record changed since the last commit.
    pub dirty_quotas: BTreeSet<QuotaSubject>,
    pub tree_blocks: BTreeMap<u8, Vec<u64>>,
    pub policy: AllocPolicy,
    pub metadata_reserve: u64,
}

impl State {
    pub fn load<D: BlockDevice>(dev: &mut D, policy: AllocPolicy) -> WResult<State> {
        let (sb, roots, root) = {
            let vol = Volume::open(dev)?;
            (vol.sb, vol.roots, vol.root)
        };
        if roots.snapshot.is_some() {
            return Err(WriteError::Unsupported(
                "host write-back does not support volumes with snapshot records",
            ));
        }
        let seed = sb.checksum_seed;

        let mut inodes = BTreeMap::new();
        btree::iterate(dev, TREE_INODE, &roots.inode, seed, &mut |key, value| {
            let ino = decode_inode_key(key)?;
            if value.len() != INODE_RECORD_SIZE {
                return Err(Error::Corrupt("inode value size"));
            }
            let mut arr = [0u8; INODE_RECORD_SIZE];
            arr.copy_from_slice(value);
            let inode = Inode::decode(&arr, seed)?;
            if inodes.insert(ino, inode).is_some() {
                return Err(Error::DuplicateKey);
            }
            Ok(())
        })?;

        let mut extents = BTreeMap::new();
        btree::iterate(dev, TREE_EXTENT, &roots.extent, seed, &mut |key, value| {
            let (ino, logical) = decode_extent_key(key)?;
            if value.len() != ffs2_core::extent::EXTENT_SIZE {
                return Err(Error::Corrupt("extent value size"));
            }
            let mut arr = [0u8; ffs2_core::extent::EXTENT_SIZE];
            arr.copy_from_slice(value);
            let ext = Extent::decode(&arr)?;
            if extents.insert((ino, logical), ext).is_some() {
                return Err(Error::DuplicateKey);
            }
            Ok(())
        })?;

        let mut dirs = BTreeMap::new();
        btree::iterate(dev, TREE_DIRECTORY, &roots.directory, seed, &mut |key, value| {
            let (dir, hash, name) = decode_directory_key(key)?;
            if value.len() != ffs2_core::directory::DIRENT_SIZE {
                return Err(Error::Corrupt("directory value size"));
            }
            let mut arr = [0u8; ffs2_core::directory::DIRENT_SIZE];
            arr.copy_from_slice(value);
            let ent = DirEntry::decode(&arr)?;
            if dirs.insert(DirKey::new(dir, hash, name), ent).is_some() {
                return Err(Error::DuplicateKey);
            }
            Ok(())
        })?;

        let mut xattrs = BTreeMap::new();
        if let Some(root) = roots.xattr {
            btree::iterate(dev, TREE_XATTR, &root, seed, &mut |key, value| {
                let (ino, namespace, name) = decode_xattr_key(key)?;
                if !inodes.contains_key(&ino) {
                    return Err(Error::Corrupt("xattr for missing inode"));
                }
                if value.len() > XATTR_RECORD_MAX {
                    return Err(Error::Corrupt("xattr record exceeds the format limit"));
                }
                decode_record(seed, value)?;
                let key = XattrKey::new(ino, namespace, name);
                if xattrs.insert(key, value.to_vec()).is_some() {
                    return Err(Error::DuplicateKey);
                }
                Ok(())
            })?;
        }

        let mut quota_map: BTreeMap<QuotaSubject, QuotaRecord> = BTreeMap::new();
        if let Some(root) = roots.quota {
            btree::iterate(dev, TREE_QUOTA, &root, seed, &mut |key, value| {
                let (quota_type, id) = decode_quota_key(key)?;
                let subject = QuotaSubject::new(
                    ffs2_core::quota::QuotaType::from_u8(quota_type)
                        .ok_or(Error::Corrupt("quota type"))?,
                    id,
                );
                if value.len() != QUOTA_RECORD_SIZE {
                    return Err(Error::Corrupt("quota value size"));
                }
                let mut arr = [0u8; QUOTA_RECORD_SIZE];
                arr.copy_from_slice(value);
                let record = QuotaRecord::decode(&arr)?;
                if quota_map.insert(subject, record).is_some() {
                    return Err(Error::DuplicateKey);
                }
                Ok(())
            })?;
        }

        let mut free_extents = Vec::new();
        btree::iterate(dev, TREE_FREE, &roots.free, seed, &mut |key, value| {
            let (_group, _len, _start) = decode_free_key(key)?;
            free_extents.push(FreeExtent::decode(key, value)?);
            Ok(())
        })?;
        let free = FreeSpaceMap::from_extents(&free_extents)?;

        let mut refs: BTreeMap<u64, u32> = BTreeMap::new();
        btree::iterate(dev, TREE_REFCOUNT, &roots.refcount, seed, &mut |key, value| {
            let (_physical, _length) = decode_refcount_key(key)?;
            let rc = Refcount::decode(key, value)?;
            let end = rc.end()?;
            for p in rc.physical..end {
                if refs.insert(p, rc.count).is_some() {
                    return Err(Error::Corrupt("overlapping refcount ranges"));
                }
            }
            Ok(())
        })?;

        let mut checksums: BTreeMap<u64, u32> = BTreeMap::new();
        btree::iterate(dev, TREE_CHECKSUM, &roots.checksum, seed, &mut |key, value| {
            let (physical, _count, _bitmap) = decode_checksum_key(key)?;
            let item = ChecksumItem::decode(key, value)?;
            for i in 0..CHECKSUM_BLOCKS {
                if item.bitmap & (1 << i) != 0 {
                    if checksums.insert(physical + i as u64, item.crcs[i]).is_some() {
                        return Err(Error::Corrupt("duplicate checksum entry"));
                    }
                }
            }
            Ok(())
        })?;

        let mut tree_blocks: BTreeMap<u8, Vec<u64>> = BTreeMap::new();
        for (id, root) in [
            (TREE_ROOT, root),
            (TREE_INODE, roots.inode),
            (TREE_EXTENT, roots.extent),
            (TREE_DIRECTORY, roots.directory),
            (TREE_FREE, roots.free),
            (TREE_CHECKSUM, roots.checksum),
            (TREE_REFCOUNT, roots.refcount),
        ] {
            let mut blocks = Vec::new();
            tree::collect_node_blocks(dev, id, &root, seed, &mut blocks)?;
            tree_blocks.insert(id, blocks);
        }
        if let Some(root) = roots.xattr {
            let mut blocks = Vec::new();
            tree::collect_node_blocks(dev, TREE_XATTR, &root, seed, &mut blocks)?;
            tree_blocks.insert(TREE_XATTR, blocks);
        }
        if let Some(root) = roots.quota {
            let mut blocks = Vec::new();
            tree::collect_node_blocks(dev, TREE_QUOTA, &root, seed, &mut blocks)?;
            tree_blocks.insert(TREE_QUOTA, blocks);
        }

        let used_inodes: BTreeSet<u64> = inodes.keys().copied().collect();
        let max_ino = inodes.keys().next_back().copied().unwrap_or(0);
        let total = sb.total_blocks;
        // ~0.5% of the volume, floored at 128 blocks (512 KiB) and capped at
        // 1024 blocks (4 MiB). Data allocation must leave this many blocks free;
        // metadata COW may consume them.
        let metadata_reserve = core::cmp::max(128, core::cmp::min(1024, total / 200));

        let state = State {
            sb,
            roots,
            root,
            inodes,
            extents,
            dirs,
            xattrs,
            quotas: quota_map,
            free,
            pending_free: FreeSpaceMap::new(),
            refs,
            checksums,
            used_inodes,
            free_inodes: BTreeSet::new(),
            max_ino,
            dirty_inodes: BTreeSet::new(),
            dirty_extents: BTreeSet::new(),
            dirty_dirs: BTreeSet::new(),
            dirty_xattrs: BTreeSet::new(),
            dirty_quotas: BTreeSet::new(),
            tree_blocks,
            policy,
            metadata_reserve,
        };
        state.validate_light()?;
        Ok(state)
    }

    pub fn seed(&self) -> u32 {
        self.sb.checksum_seed
    }

    pub fn commit_generation(&self) -> u64 {
        self.sb.generation + 1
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

    /// Final free map that will be encoded in the free tree: live blocks plus
    /// blocks whose freeing becomes durable with this commit.
    pub fn final_free(&self) -> FreeSpaceMap {
        self.free.merged(&self.pending_free)
    }

    pub fn validate_light(&self) -> WResult<()> {
        let root = self
            .inodes
            .get(&1)
            .ok_or_else(|| WriteError::Corrupt("root inode 1 is missing".into()))?;
        if !root.is_dir() {
            return Err(WriteError::Corrupt("inode 1 is not a directory".into()));
        }
        self.free
            .check()
            .map_err(WriteError::Corrupt)?;
        if self.pending_free.check().is_err() {
            return Err(WriteError::Corrupt("deferred free map is invalid".into()));
        }
        for (ino, inode) in &self.inodes {
            if inode.nlink == 0 {
                return Err(WriteError::Corrupt(format!("allocated inode {ino} has nlink 0")));
            }
        }
        Ok(())
    }

    pub fn alloc_ino(&mut self) -> u64 {
        if let Some(ino) = self.free_inodes.iter().next().copied() {
            self.free_inodes.remove(&ino);
            self.used_inodes.insert(ino);
            return ino;
        }
        self.max_ino += 1;
        let ino = self.max_ino;
        self.used_inodes.insert(ino);
        ino
    }

    pub fn release_ino(&mut self, ino: u64) {
        if self.used_inodes.remove(&ino) {
            self.free_inodes.insert(ino);
        }
    }

    pub fn refs_inc(&mut self, block: u64) -> WResult<()> {
        if block < LOW_RESERVED_BLOCKS || block >= self.backup_start() {
            return Err(WriteError::Corrupt(format!(
                "attempt to allocate out-of-range block {block}"
            )));
        }
        let entry = self.refs.entry(block).or_insert(0);
        *entry = entry
            .checked_add(1)
            .ok_or_else(|| WriteError::Corrupt("refcount overflow".into()))?;
        Ok(())
    }

    pub fn refs_dec(&mut self, block: u64) -> WResult<u32> {
        match self.refs.get_mut(&block) {
            Some(count) if *count > 1 => {
                *count -= 1;
                Ok(*count)
            }
            Some(_) => {
                self.refs.remove(&block);
                Ok(0)
            }
            None => Err(WriteError::Corrupt(format!(
                "refcount decrement for unallocated block {block}"
            ))),
        }
    }

    pub fn alloc_meta_one(&mut self) -> WResult<u64> {
        let block = self
            .free
            .alloc_run(1, AllocPolicy::BestFit)
            .map_err(WriteError::from)?;
        self.refs_inc(block)?;
        Ok(block)
    }

    pub fn alloc_meta(&mut self, n: u64) -> WResult<Vec<u64>> {
        if n == 0 {
            return Ok(Vec::new());
        }
        let mut out = Vec::with_capacity(n as usize);
        if let Ok(start) = self.free.alloc_run(n, AllocPolicy::BestFit) {
            for i in 0..n {
                if self.refs.get(&(start + i)).is_some() {
                    return Err(WriteError::Corrupt("allocated range already referenced".into()));
                }
                out.push(start + i);
            }
            for &b in &out {
                self.refs_inc(b)?;
            }
            return Ok(out);
        }
        for _ in 0..n {
            out.push(self.alloc_meta_one()?);
        }
        Ok(out)
    }

    pub fn release_meta(&mut self, block: u64) -> WResult<()> {
        if block >= self.backup_start() || block < LOW_RESERVED_BLOCKS {
            return Err(WriteError::Corrupt("released block out of range".into()));
        }
        let count = self.refs_dec(block)?;
        if count != 0 {
            return Err(WriteError::Corrupt(format!(
                "metadata block {block} is still referenced ({count})"
            )));
        }
        self.free.free_one(block);
        Ok(())
    }

    /// Free a metadata tree block. It must have exactly one reference.
    pub fn free_meta(&mut self, block: u64) -> WResult<()> {
        let count = self.refs_dec(block)?;
        if count != 0 {
            return Err(WriteError::Corrupt(format!(
                "tree block {block} refcount did not reach zero"
            )));
        }
        self.pending_free.free_one(block);
        Ok(())
    }

    /// Free one reference to a data block. The block returns to the free tree,
    /// and its checksum is dropped, only when the last reference is gone.
    pub fn free_data_block(&mut self, block: u64) -> WResult<()> {
        let count = self.refs_dec(block)?;
        if count == 0 {
            self.checksums.remove(&block);
            self.pending_free.free_one(block);
        }
        Ok(())
    }

    pub fn alloc_data_run(&mut self, n: u64) -> WResult<u64> {
        let start = self
            .free
            .alloc_run(n, self.policy)
            .map_err(WriteError::from)?;
        for i in 0..n {
            self.refs_inc(start + i)?;
        }
        Ok(start)
    }

    pub fn require_data_space(&self, need: u64) -> WResult<()> {
        if need == 0 {
            return Ok(());
        }
        let avail = self.free.len();
        if avail < need.saturating_add(self.metadata_reserve) {
            return Err(WriteError::NoSpace);
        }
        Ok(())
    }

    pub fn require_meta_space(&self, need: u64) -> WResult<()> {
        if self.free.len() < need {
            return Err(WriteError::NoSpace);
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

    pub fn dirty_count(&self) -> usize {
        self.dirty_inodes.len()
            + self.dirty_extents.len()
            + self.dirty_dirs.len()
            + self.dirty_xattrs.len()
            + self.dirty_quotas.len()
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
                    let mut val = [0u8; ffs2_core::extent::EXTENT_SIZE];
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
                    let mut val = [0u8; ffs2_core::directory::DIRENT_SIZE];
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
        items.sort_by(|a, b| cmp_keys(TREE_QUOTA, &a.0, &b.0));
        Ok(items)
    }

    pub fn sort_changes(tree_id: u8, changes: &mut [Change]) {
        changes.sort_by(|a, b| cmp_keys(tree_id, a.key(), b.key()));
    }

    pub fn clear_dirty(&mut self) {
        self.dirty_inodes.clear();
        self.dirty_extents.clear();
        self.dirty_dirs.clear();
        self.dirty_xattrs.clear();
        self.dirty_quotas.clear();
    }

    /// Live usage of one quota class across every allocated inode, in 4 KiB
    /// blocks (allocated extents, matching the inode `blocks` field) and
    /// inodes.  This is the authoritative number a `fsquota` report shows; the
    /// records in tree 10 hold the persisted limits and the last committed
    /// usage, but the inode tree is the source of truth for a fresh image
    /// because a crash cannot update both atomically.
    pub fn quota_usage(
        &self,
        quota_type: ffs2_core::quota::QuotaType,
    ) -> BTreeMap<u64, (u64, u64)> {
        let mut out: BTreeMap<u64, (u64, u64)> = BTreeMap::new();
        for inode in self.inodes.values() {
            let subject =
                QuotaSubject::of_inode(inode, quota_type);
            let ent = out.entry(subject.id).or_insert((0, 0));
            ent.0 = ent.0.saturating_add(inode.blocks);
            ent.1 = ent.1.saturating_add(1);
        }
        out
    }

    /// Recompute `used_*` fields of every persisted quota record from the
    /// inode tree and mark changed records dirty.  Called at load and after a
    /// repair pass so the stored usage cannot drift.
    pub fn refresh_quota_usage(&mut self) -> usize {
        let mut changed = 0usize;
        let kinds = [
            ffs2_core::quota::QuotaType::User,
            ffs2_core::quota::QuotaType::Group,
            ffs2_core::quota::QuotaType::Project,
        ];
        for kind in kinds {
            let usage = self.quota_usage(kind);
            let subjects: Vec<QuotaSubject> = self
                .quotas
                .keys()
                .copied()
                .filter(|s| s.quota_type == kind)
                .collect();
            for subject in subjects {
                let (blocks, inodes) = usage.get(&subject.id).copied().unwrap_or((0, 0));
                let record = self.quotas.get_mut(&subject).unwrap();
                let bytes = blocks.saturating_mul(BLOCK_SIZE as u64);
                if record.used_bytes != bytes || record.used_inodes != inodes {
                    record.used_bytes = bytes;
                    record.used_inodes = inodes;
                    self.dirty_quotas.insert(subject);
                    changed += 1;
                }
            }
        }
        changed
    }

    /// Persist one quota record.  Limits are validated; a zero soft or hard
    /// value means "unlimited" in that dimension.  The `used_*` fields are
    /// recomputed from the inode tree so callers cannot forge usage.
    pub fn quota_set(
        &mut self,
        subject: QuotaSubject,
        soft_bytes: u64,
        hard_bytes: u64,
        soft_inodes: u64,
        hard_inodes: u64,
    ) -> WResult<()> {
        if hard_bytes != 0 && soft_bytes > hard_bytes {
            return Err(WriteError::Invalid("soft byte limit exceeds hard limit"));
        }
        if hard_inodes != 0 && soft_inodes > hard_inodes {
            return Err(WriteError::Invalid("soft inode limit exceeds hard limit"));
        }
        let usage = self.quota_usage(subject.quota_type);
        let (blocks, inodes) = usage.get(&subject.id).copied().unwrap_or((0, 0));
        let mut record = self.quotas.get(&subject).copied().unwrap_or_default();
        record.soft_bytes = soft_bytes;
        record.hard_bytes = hard_bytes;
        record.soft_inodes = soft_inodes;
        record.hard_inodes = hard_inodes;
        record.used_bytes = blocks.saturating_mul(BLOCK_SIZE as u64);
        record.used_inodes = inodes;
        record
            .validate()
            .map_err(|_| WriteError::Invalid("invalid quota limits"))?;
        self.quotas.insert(subject, record);
        self.dirty_quotas.insert(subject);
        Ok(())
    }

    pub fn quota_remove(&mut self, subject: QuotaSubject) -> bool {
        let present = self.quotas.remove(&subject).is_some();
        if present {
            self.dirty_quotas.insert(subject);
        }
        present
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

    /// Extent containing `logical`, including blocks inside a multi-block
    /// extent.  `extent_at` remains the exact-key lookup used for hole tests.
    pub fn extent_span_at(&self, ino: u64, logical: u64) -> Option<(u64, Extent)> {
        let ((_, start), _) = self.extents.range((ino, 0)..=(ino, logical)).next_back()?;
        let start = *start;
        let ext = *self.extents.get(&(ino, start))?;
        if logical < start + ext.length as u64 {
            Some((start, ext))
        } else {
            None
        }
    }

    /// Number of bytes of a block that are visible, given the file size.
    pub fn file_blocks(size: u64) -> u64 {
        if size == 0 {
            0
        } else {
            size.saturating_add(BLOCK_SIZE as u64 - 1) / BLOCK_SIZE as u64
        }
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

    /// Recompute the authoritative refcount set from the current roots. Used
    /// by `repair-refcounts`; the subsequent commit rewrites the refcount tree.
    pub fn rebuild_refcounts<D: BlockDevice>(&mut self, dev: &mut D) -> WResult<usize> {
        if !self.pending_free.is_empty() || self.dirty_count() != 0 {
            return Err(WriteError::Invalid(
                "refcount rebuild requires a committed, clean transaction",
            ));
        }
        let mut refs: BTreeMap<u64, u32> = BTreeMap::new();
        // Walk every tree from its current root; cached node lists are for
        // rebuilt trees only and must not be mixed with live top-tree blocks.
        for (id, root) in [
            (TREE_ROOT, self.root),
            (TREE_INODE, self.roots.inode),
            (TREE_EXTENT, self.roots.extent),
            (TREE_DIRECTORY, self.roots.directory),
            (TREE_FREE, self.roots.free),
            (TREE_CHECKSUM, self.roots.checksum),
            (TREE_REFCOUNT, self.roots.refcount),
        ] {
            let mut blocks = Vec::new();
            tree::collect_node_blocks(dev, id, &root, self.seed(), &mut blocks)?;
            for b in blocks {
                if refs.insert(b, 1).is_some() {
                    return Err(WriteError::Corrupt(
                        "tree block is referenced by more than one tree".into(),
                    ));
                }
            }
        }
        if let Some(root) = self.roots.xattr {
            let mut blocks = Vec::new();
            tree::collect_node_blocks(dev, TREE_XATTR, &root, self.seed(), &mut blocks)?;
            for b in blocks {
                if refs.insert(b, 1).is_some() {
                    return Err(WriteError::Corrupt(
                        "tree block is referenced by more than one tree".into(),
                    ));
                }
            }
        }
        for ext in self.extents.values() {
            for p in ext.physical..ext.physical + ext.length as u64 {
                *refs.entry(p).or_insert(0) += 1;
            }
        }
        let changed = refs != self.refs;
        let n = refs.len();
        self.refs = refs;
        Ok(if changed { n } else { 0 })
    }
}

/// Allocator hooks for the path-copying B-tree engine.
pub struct StateOps<'a> {
    pub state: &'a mut State,
    pub allocated: u64,
}

impl<'a> crate::tree::TreeOps for StateOps<'a> {
    fn alloc_node(&mut self) -> WResult<u64> {
        let b = self.state.alloc_meta_one()?;
        self.allocated += 1;
        Ok(b)
    }

    fn free_node(&mut self, block: u64) -> WResult<()> {
        self.state.free_meta(block)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InodeInfo {
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub nlink: u32,
    pub project_id: u32,
    pub flags: u32,
    pub size: u64,
    pub blocks: u64,
    pub generation: u64,
    pub parent_ino: u64,
    pub rdev: u64,
    pub atime_ns: i64,
    pub mtime_ns: i64,
    pub ctime_ns: i64,
    pub btime_ns: i64,
    pub inline_len: u16,
    pub inline_hash: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PathInfo {
    pub ino: u64,
    pub kind: u8,
    pub size: u64,
    pub nlink: u32,
    pub content_hash: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtentInfo {
    pub physical: u64,
    pub length: u32,
    pub flags: u16,
    pub checksum: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Model {
    pub paths: BTreeMap<String, PathInfo>,
    pub inodes: BTreeMap<u64, InodeInfo>,
    pub extents: BTreeMap<(u64, u64), ExtentInfo>,
    pub free: Vec<(u64, u64)>,
    pub refcounts: BTreeMap<u64, u32>,
    pub checksums: BTreeMap<u64, u32>,
    /// Persisted quota limits and usage, so a crash that tears the quota tree
    /// is caught by the old-or-new comparison.
    pub quotas: BTreeMap<(u8, u64), (u64, u64, u64, u64, u64, u64)>,
}

impl Model {
    pub fn from_device<D: BlockDevice>(dev: &mut D) -> WResult<Model> {
        let state = State::load(dev, AllocPolicy::BestFit)?;
        Model::from_state(&state, dev)
    }

    pub fn from_bytes(bytes: &[u8]) -> WResult<Model> {
        let mut dev = ffs2_core::mem::MemDevice::from_bytes(bytes.to_vec());
        Model::from_device(&mut dev)
    }

    /// Filesystem-visible model: every path, inode record, extent, free range,
    /// refcount and data checksum. Tree block identities are deliberately not
    /// part of the model; COW changes them even when the logical state is old.
    pub fn from_state<D: BlockDevice>(state: &State, dev: &mut D) -> WResult<Model> {
        let mut inodes = BTreeMap::new();
        for (&ino, inode) in &state.inodes {
            inodes.insert(ino, inode_info(inode));
        }
        let mut extents = BTreeMap::new();
        for (&(ino, logical), ext) in &state.extents {
            extents.insert(
                (ino, logical),
                ExtentInfo {
                    physical: ext.physical,
                    length: ext.length,
                    flags: ext.flags,
                    checksum: ext.checksum,
                },
            );
        }
        let mut paths = BTreeMap::new();
        let mut stack = vec![(1u64, String::from("/"))];
        let mut seen_dirs: HashSet<u64> = HashSet::new();
        seen_dirs.insert(1);
        while let Some((dir, prefix)) = stack.pop() {
            let mut children: Vec<(&DirKey, &DirEntry)> = state
                .dirs
                .iter()
                .filter(|(k, _)| k.dir == dir)
                .collect();
            children.sort_by(|a, b| a.0.cmp(b.0));
            for (key, ent) in children {
                let name = match core::str::from_utf8(&key.name) {
                    Ok(s) => s,
                    Err(_) => return Err(WriteError::Corrupt("non-UTF-8 name".into())),
                };
                let path = if prefix == "/" {
                    format!("/{name}")
                } else {
                    format!("{prefix}/{name}")
                };
                let inode = state
                    .inodes
                    .get(&ent.ino)
                    .ok_or_else(|| WriteError::Corrupt("dirent target missing".into()))?;
                let content_hash = content_hash(state, dev, ent.ino)?;
                paths.insert(
                    path.clone(),
                    PathInfo {
                        ino: ent.ino,
                        kind: ent.file_type,
                        size: inode.size,
                        nlink: inode.nlink,
                        content_hash,
                    },
                );
                if inode.is_dir() && seen_dirs.insert(ent.ino) {
                    stack.push((ent.ino, path));
                }
            }
        }
        let mut free: Vec<(u64, u64)> = state.final_free().iter().collect();
        free.sort_unstable();
        let quotas = state
            .quotas
            .iter()
            .map(|(s, r)| {
                (
                    (s.quota_type.as_u8(), s.id),
                    (
                        r.used_bytes,
                        r.used_inodes,
                        r.soft_bytes,
                        r.hard_bytes,
                        r.soft_inodes,
                        r.hard_inodes,
                    ),
                )
            })
            .collect();
        Ok(Model {
            paths,
            inodes,
            extents,
            free,
            refcounts: state.refs.clone(),
            checksums: state.checksums.clone(),
            quotas,
        })
    }

    pub fn exists(&self, path: &str) -> bool {
        self.paths.contains_key(path)
    }
}

fn inode_info(i: &Inode) -> InodeInfo {
    InodeInfo {
        mode: i.mode,
        uid: i.uid,
        gid: i.gid,
        nlink: i.nlink,
        project_id: i.project_id,
        flags: i.flags,
        size: i.size,
        blocks: i.blocks,
        generation: i.generation,
        parent_ino: i.parent_ino,
        rdev: i.rdev,
        atime_ns: i.atime_ns,
        mtime_ns: i.mtime_ns,
        ctime_ns: i.ctime_ns,
        btime_ns: i.btime_ns,
        inline_len: i.inline_len,
        inline_hash: fnv1a(&i.inline_data[..i.inline_len as usize]),
    }
}

fn content_hash<D: BlockDevice>(state: &State, dev: &mut D, ino: u64) -> WResult<u64> {
    let inode = state
        .inodes
        .get(&ino)
        .ok_or_else(|| WriteError::Corrupt("missing inode for hash".into()))?;
    let mut h = Hash64::new();
    if inode.size == 0 {
        return Ok(h.finish());
    }
    if inode.inline_len > 0 {
        h.write(inode.inline());
        return Ok(h.finish());
    }
    let extents = state.extents_for(ino);
    let nblocks = State::file_blocks(inode.size);
    let zeros = [0u8; BLOCK_SIZE];
    let mut block: Block = [0u8; BLOCK_SIZE];
    let mut cursor = 0usize;
    for logical in 0..nblocks {
        while cursor < extents.len() && logical >= extents[cursor].0 + extents[cursor].1.length as u64
        {
            cursor += 1;
        }
        let data: &[u8] = if cursor < extents.len() {
            let (start, ext) = &extents[cursor];
            if logical >= *start && logical < *start + ext.length as u64 {
                let physical = ext.physical + (logical - *start);
                read_block(dev, physical, &mut block)?;
                if ext.flags & EXTENT_UNWRITTEN != 0 {
                    &zeros
                } else {
                    &block
                }
            } else {
                &zeros
            }
        } else {
            &zeros
        };
        let offset = logical * BLOCK_SIZE as u64;
        let n = core::cmp::min(inode.size - offset, BLOCK_SIZE as u64) as usize;
        h.write(&data[..n]);
    }
    Ok(h.finish())
}

/// Read a file's bytes from the state/extent map. Host-only; used by tests and
/// the `cat` check in the CLI.
pub fn read_file<D: BlockDevice>(
    state: &State,
    dev: &mut D,
    ino: u64,
) -> WResult<Vec<u8>> {
    let inode = state
        .inodes
        .get(&ino)
        .ok_or(WriteError::NotFound)?;
    let mut out = vec![0u8; inode.size as usize];
    if inode.inline_len > 0 {
        let n = core::cmp::min(inode.inline_len as usize, out.len());
        out[..n].copy_from_slice(&inode.inline_data[..n]);
        return Ok(out);
    }
    let extents = state.extents_for(ino);
    let mut block: Block = [0u8; BLOCK_SIZE];
    for (start, ext) in extents {
        for i in 0..ext.length as u64 {
            let logical = start + i;
            let off = logical * BLOCK_SIZE as u64;
            if off >= inode.size {
                break;
            }
            let n = core::cmp::min(BLOCK_SIZE as u64, inode.size - off) as usize;
            let physical = ext.physical + i;
            if ext.flags & EXTENT_UNWRITTEN != 0 {
                out[off as usize..off as usize + n].fill(0);
            } else {
                read_block(dev, physical, &mut block)?;
                out[off as usize..off as usize + n].copy_from_slice(&block[..n]);
            }
        }
    }
    Ok(out)
}

/// Load just the superblock ring and roots without loading all item maps.
pub fn scan_volume<D: BlockDevice>(dev: &mut D) -> WResult<(Superblock, TreeRoots, TreeRoot)> {
    let scan = scan_superblock_slots(dev)?;
    let sb = scan.superblock;
    let (roots, root) = load_tree_roots(dev, &sb)?;
    Ok((sb, roots, root))
}
