//! Read-only live-metadata view over the optional xattr/snapshot/orphan/quota
//! trees.
//!
//! The original reader refuses those trees so the first increment cannot
//! silently ignore reserved metadata. This module is the opt-in loader used by
//! the metadata layer and host tools: it still rejects unknown tree ids, but it
//! loads trees 4, 8, 9 and 10 when present and exposes read-only access. It
//! never writes. A COW transaction layer can reuse [`MetadataRoots`] and the
//! codecs while owning the commit/refcount policy.

use crate::acl::{AclKind, PosixAcl, ACL_XATTR_MAX_SIZE};
use crate::block::{read_block, Block, BlockDevice, BLOCK_SIZE};
use crate::btree::{self, TreeRoot};
use crate::directory::{dir_hash, DirCursor, DirEntry};
use crate::error::{Error, Result};
use crate::inode::{Inode, INODE_RECORD_SIZE};
use crate::key::{
    decode_quota_key, decode_root_key, make_directory_key, make_inode_key, make_orphan_key,
    make_quota_key, make_snapshot_key, make_xattr_key, TREE_DIRECTORY,
    TREE_INODE, TREE_ORPHAN, TREE_QUOTA, TREE_ROOT, TREE_SNAPSHOT, TREE_XATTR,
};
use crate::node::{NodeView, MAX_TREE_DEPTH};
use crate::orphan::{OrphanRecord, ORPHAN_VALUE_SIZE};
use crate::quota::{QuotaRecord, QuotaSubject, QUOTA_RECORD_SIZE};
use crate::refshare::RefcountMap;
use crate::root::RootEntry;
use crate::snapshot::{
    list_records, SnapshotRecord, SnapshotRoots, SnapshotView, SNAPSHOT_RECORD_SIZE,
    SNAPSHOT_TREE_SLOTS,
};
use crate::superblock::{Superblock, BACKUP_RESERVE_BLOCKS, LOW_RESERVED_BLOCKS};
use crate::xattr::{
    acl_name, decode_record, XattrRef, XATTR_NS_SYSTEM, XATTR_RECORD_MAX,
};

pub const OPTIONAL_TREES: [u8; 4] = [TREE_XATTR, TREE_SNAPSHOT, TREE_ORPHAN, TREE_QUOTA];
pub const REQUIRED_METADATA_TREES: [u8; 6] = [
    TREE_INODE,
    crate::key::TREE_EXTENT,
    TREE_DIRECTORY,
    crate::key::TREE_FREE,
    crate::key::TREE_CHECKSUM,
    crate::key::TREE_REFCOUNT,
];

/// Full root table: the root tree plus every present tree. Missing optional
/// trees are `None`; missing required trees are an error.
#[derive(Clone, Copy, Debug)]
pub struct MetadataRoots {
    pub root_tree: TreeRoot,
    pub entries: [Option<RootEntry>; SNAPSHOT_TREE_SLOTS],
    pub trees: [Option<TreeRoot>; SNAPSHOT_TREE_SLOTS],
}

impl MetadataRoots {
    pub fn load<D: BlockDevice>(dev: &mut D, sb: &Superblock) -> Result<MetadataRoots> {
        if sb.root_tree < LOW_RESERVED_BLOCKS
            || sb.root_tree >= sb.total_blocks - BACKUP_RESERVE_BLOCKS
        {
            return Err(Error::OutOfRange {
                what: "root tree block",
                value: sb.root_tree,
                limit: sb.total_blocks - BACKUP_RESERVE_BLOCKS,
            });
        }
        let mut root_buf: Block = [0u8; BLOCK_SIZE];
        read_block(dev, sb.root_tree, &mut root_buf)?;
        let root_node = NodeView::parse_seeded(&root_buf, TREE_ROOT, sb.checksum_seed)?;
        if root_node.owner() != 0 {
            return Err(Error::Corrupt("root tree owner is not 0"));
        }
        if root_node.generation() > sb.generation {
            return Err(Error::Corrupt("root tree generation is newer than the superblock"));
        }
        let root_tree = TreeRoot::new(sb.root_tree, root_node.level(), root_node.generation());
        drop(root_node);

        let mut entries: [Option<RootEntry>; SNAPSHOT_TREE_SLOTS] = [None; SNAPSHOT_TREE_SLOTS];
        btree::iterate(
            dev,
            TREE_ROOT,
            &root_tree,
            sb.checksum_seed,
            &mut |key, value| {
                let id = decode_root_key(key)?;
                if id == 0 || id as usize >= SNAPSHOT_TREE_SLOTS || id == TREE_ROOT {
                    return Err(Error::Corrupt("root tree id is out of range"));
                }
                if entries[id as usize].is_some() {
                    return Err(Error::DuplicateKey);
                }
                let entry = RootEntry::decode(value)?;
                if entry.root == 0 || entry.generation == 0 {
                    return Err(Error::Corrupt("root entry has a zero block or generation"));
                }
                entries[id as usize] = Some(entry);
                Ok(())
            },
        )?;

        let mut trees: [Option<TreeRoot>; SNAPSHOT_TREE_SLOTS] = [None; SNAPSHOT_TREE_SLOTS];
        for id in 1..SNAPSHOT_TREE_SLOTS as u8 {
            if id == TREE_ROOT {
                continue;
            }
            let entry = match entries[id as usize] {
                Some(entry) => entry,
                None => continue,
            };
            let supported = REQUIRED_METADATA_TREES.contains(&id) || OPTIONAL_TREES.contains(&id);
            if !supported {
                return Err(Error::Unsupported("tree id present in the root tree"));
            }
            if entry.root < LOW_RESERVED_BLOCKS
                || entry.root >= sb.total_blocks - BACKUP_RESERVE_BLOCKS
            {
                return Err(Error::OutOfRange {
                    what: "tree root block",
                    value: entry.root,
                    limit: sb.total_blocks - BACKUP_RESERVE_BLOCKS,
                });
            }
            let mut buf: Block = [0u8; BLOCK_SIZE];
            read_block(dev, entry.root, &mut buf)?;
            let node = NodeView::parse_seeded(&buf, id, sb.checksum_seed)?;
            if node.owner() != 0 {
                return Err(Error::Corrupt("live tree node owner is not 0"));
            }
            if node.level() > MAX_TREE_DEPTH {
                return Err(Error::TreeTooDeep);
            }
            if node.generation() != entry.generation {
                return Err(Error::Corrupt(
                    "root entry generation does not match root node",
                ));
            }
            if node.generation() > sb.generation {
                return Err(Error::Corrupt("tree root generation is newer than the superblock"));
            }
            trees[id as usize] = Some(TreeRoot::new(entry.root, node.level(), entry.generation));
        }

        for id in REQUIRED_METADATA_TREES {
            if trees[id as usize].is_none() {
                return Err(Error::Corrupt("required tree root is missing"));
            }
        }

        Ok(MetadataRoots {
            root_tree,
            entries,
            trees,
        })
    }

    pub fn entry(&self, tree_id: u8) -> Option<RootEntry> {
        if tree_id as usize >= SNAPSHOT_TREE_SLOTS {
            return None;
        }
        self.entries[tree_id as usize]
    }

    pub fn tree(&self, tree_id: u8) -> Option<TreeRoot> {
        if tree_id as usize >= SNAPSHOT_TREE_SLOTS {
            return None;
        }
        self.trees[tree_id as usize]
    }

    /// Capture the current roots for an O(1) snapshot. The root tree itself is
    /// recorded in slot 11, so a snapshot remains mountable without consulting
    /// the live superblock's `root_tree` field.
    pub fn snapshot_roots(&self) -> SnapshotRoots {
        let mut roots = SnapshotRoots::empty();
        for id in 1..SNAPSHOT_TREE_SLOTS as u8 {
            if let Some(entry) = self.entries[id as usize] {
                roots.roots[id as usize] = entry;
            }
        }
        roots.roots[SNAPSHOT_TREE_SLOTS - 1] = RootEntry {
            root: self.root_tree.block,
            generation: self.root_tree.generation,
        };
        roots
    }
}

/// Read-only view over a live volume's optional metadata. Writes are not
/// exposed; the caller owns any COW transaction and can reuse the codecs.
pub struct MetadataView<'a, D: BlockDevice> {
    dev: &'a mut D,
    sb: Superblock,
    roots: MetadataRoots,
}

impl<'a, D: BlockDevice> MetadataView<'a, D> {
    pub fn open(dev: &'a mut D, sb: Superblock) -> Result<MetadataView<'a, D>> {
        let roots = MetadataRoots::load(dev, &sb)?;
        Ok(MetadataView { dev, sb, roots })
    }

    pub fn superblock(&self) -> &Superblock {
        &self.sb
    }

    pub fn roots(&self) -> &MetadataRoots {
        &self.roots
    }

    pub fn tree_root(&self, tree_id: u8) -> Option<TreeRoot> {
        self.roots.tree(tree_id)
    }

    pub fn get_inode(&mut self, ino: u64, out: &mut Inode) -> Result<bool> {
        let root = self.roots.tree(TREE_INODE).ok_or(Error::NotFound)?;
        let mut key = [0u8; crate::key::MAX_KEY_LEN];
        let klen = make_inode_key(ino, &mut key)?;
        let mut value = [0u8; INODE_RECORD_SIZE];
        match btree::get(
            self.dev,
            TREE_INODE,
            &root,
            &key[..klen],
            &mut value,
            self.sb.checksum_seed,
        )? {
            Some(n) => {
                if n != INODE_RECORD_SIZE {
                    return Err(Error::Corrupt("inode value has the wrong size"));
                }
                *out = Inode::decode(&value, self.sb.checksum_seed)?;
                Ok(true)
            }
            None => Ok(false),
        }
    }

    pub fn lookup(&mut self, dir_ino: u64, name: &[u8]) -> Result<Option<DirEntry>> {
        let root = self.roots.tree(TREE_DIRECTORY).ok_or(Error::NotFound)?;
        let hash = dir_hash(self.sb.checksum_seed, &self.sb.uuid.0, name);
        let mut key = [0u8; crate::key::MAX_KEY_LEN];
        let klen = make_directory_key(dir_ino, hash, name, &mut key)?;
        let mut value = [0u8; crate::directory::DIRENT_SIZE];
        match btree::get(
            self.dev,
            TREE_DIRECTORY,
            &root,
            &key[..klen],
            &mut value,
            self.sb.checksum_seed,
        )? {
            Some(n) => {
                if n != crate::directory::DIRENT_SIZE {
                    return Err(Error::Corrupt("directory value has the wrong size"));
                }
                Ok(Some(DirEntry::decode(&value)?))
            }
            None => Ok(None),
        }
    }

    pub fn readdir_from<F>(
        &mut self,
        dir_ino: u64,
        cursor: Option<&DirCursor>,
        f: &mut F,
    ) -> Result<usize>
    where
        F: FnMut(u64, &[u8], DirEntry) -> Result<()>,
    {
        let root = self.roots.tree(TREE_DIRECTORY).ok_or(Error::NotFound)?;
        let mut start = [0u8; crate::key::MAX_KEY_LEN];
        let start_len = match cursor {
            Some(c) => Some(make_directory_key(dir_ino, c.hash, c.name(), &mut start)?),
            None => None,
        };
        let cursor = cursor.copied();
        let seed = self.sb.checksum_seed;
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

    pub fn xattr_get(
        &mut self,
        ino: u64,
        namespace: u8,
        name: &[u8],
        out: &mut [u8],
    ) -> Result<Option<usize>> {
        let root = match self.roots.tree(TREE_XATTR) {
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
            self.sb.checksum_seed,
        )? {
            Some(n) => {
                let value = decode_record(self.sb.checksum_seed, &record[..n])?;
                if out.len() < value.len() {
                    return Err(Error::NoSpace);
                }
                out[..value.len()].copy_from_slice(value);
                Ok(Some(value.len()))
            }
            None => Ok(None),
        }
    }

    pub fn xattr_iter<F>(&mut self, ino: u64, f: &mut F) -> Result<usize>
    where
        F: FnMut(XattrRef<'_>) -> Result<()>,
    {
        let root = match self.roots.tree(TREE_XATTR) {
            Some(root) => root,
            None => return Ok(0),
        };
        let seed = self.sb.checksum_seed;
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

    /// Decode `system.posix_acl_access` or `system.posix_acl_default`.
    pub fn acl_get(&mut self, ino: u64, kind: AclKind) -> Result<Option<PosixAcl>> {
        let name = acl_name(kind);
        let mut value = [0u8; ACL_XATTR_MAX_SIZE];
        match self.xattr_get(ino, XATTR_NS_SYSTEM, name, &mut value)? {
            Some(n) => Ok(Some(PosixAcl::decode(&value[..n])?)),
            None => Ok(None),
        }
    }

    pub fn quota_get(&mut self, subject: QuotaSubject) -> Result<Option<QuotaRecord>> {
        let root = match self.roots.tree(TREE_QUOTA) {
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
            self.sb.checksum_seed,
        )? {
            Some(n) => {
                if n != QUOTA_RECORD_SIZE {
                    return Err(Error::Corrupt("quota value has the wrong size"));
                }
                Ok(Some(QuotaRecord::decode(&value)?))
            }
            None => Ok(None),
        }
    }

    pub fn quota_iter<F>(&mut self, f: &mut F) -> Result<usize>
    where
        F: FnMut(QuotaSubject, QuotaRecord) -> Result<()>,
    {
        let root = match self.roots.tree(TREE_QUOTA) {
            Some(root) => root,
            None => return Ok(0),
        };
        let mut count = 0usize;
        btree::iterate(
            self.dev,
            TREE_QUOTA,
            &root,
            self.sb.checksum_seed,
            &mut |key, value| {
                let (quota_type, id) = decode_quota_key(key)?;
                let subject = QuotaSubject::new(
                    crate::quota::QuotaType::from_u8(quota_type)
                        .ok_or(Error::Corrupt("quota type"))?,
                    id,
                );
                if value.len() != QUOTA_RECORD_SIZE {
                    return Err(Error::Corrupt("quota value has the wrong size"));
                }
                let mut buf = [0u8; QUOTA_RECORD_SIZE];
                buf.copy_from_slice(value);
                f(subject, QuotaRecord::decode(&buf)?)?;
                count += 1;
                Ok(())
            },
        )?;
        Ok(count)
    }

    pub fn orphan_get(&mut self, ino: u64) -> Result<Option<OrphanRecord>> {
        let root = match self.roots.tree(TREE_ORPHAN) {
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
            self.sb.checksum_seed,
        )? {
            Some(n) => {
                if n != ORPHAN_VALUE_SIZE {
                    return Err(Error::Corrupt("orphan value has the wrong size"));
                }
                Ok(Some(OrphanRecord::decode(&value)?))
            }
            None => Ok(None),
        }
    }

    pub fn snapshot_get(&mut self, id: u64) -> Result<Option<SnapshotRecord>> {
        let root = match self.roots.tree(TREE_SNAPSHOT) {
            Some(root) => root,
            None => return Ok(None),
        };
        let mut key = [0u8; crate::key::MAX_KEY_LEN];
        let klen = make_snapshot_key(id, &mut key)?;
        let mut value = [0u8; SNAPSHOT_RECORD_SIZE];
        match btree::get(
            self.dev,
            TREE_SNAPSHOT,
            &root,
            &key[..klen],
            &mut value,
            self.sb.checksum_seed,
        )? {
            Some(n) => {
                if n != SNAPSHOT_RECORD_SIZE {
                    return Err(Error::Corrupt("snapshot value has the wrong size"));
                }
                let rec = SnapshotRecord::decode(&value, self.sb.checksum_seed)?;
                if rec.id != id {
                    return Err(Error::Corrupt("snapshot key and record id disagree"));
                }
                Ok(Some(rec))
            }
            None => Ok(None),
        }
    }

    pub fn snapshot_list<F>(&mut self, f: &mut F) -> Result<usize>
    where
        F: FnMut(&SnapshotRecord) -> Result<()>,
    {
        let root = match self.roots.tree(TREE_SNAPSHOT) {
            Some(root) => root,
            None => return Ok(0),
        };
        let sb = self.sb;
        list_records(self.dev, &sb, &root, f)
    }

    /// O(1) in-memory capture from the live roots. Persisting the record is the
    /// caller's transaction; this makes no writes.
    pub fn capture_snapshot(
        &self,
        id: u64,
        parent: u64,
        generation: u64,
        label: &str,
        root_ino: u64,
    ) -> Result<SnapshotRecord> {
        SnapshotRecord::capture(
            id,
            parent,
            generation,
            root_ino,
            label,
            self.roots.snapshot_roots(),
        )
    }

    pub fn snapshot_view(
        &mut self,
        record: SnapshotRecord,
    ) -> Result<SnapshotView<'_, D>> {
        let sb = self.sb;
        SnapshotView::open(self.dev, &sb, record)
    }

    /// Load the persistent refcount tree into the pure sharing model.
    pub fn refcounts<const N: usize>(&mut self) -> Result<RefcountMap<N>> {
        let mut map = RefcountMap::new();
        let root = match self.roots.tree(crate::key::TREE_REFCOUNT) {
            Some(root) => root,
            None => return Ok(map),
        };
        btree::iterate(
            self.dev,
            crate::key::TREE_REFCOUNT,
            &root,
            self.sb.checksum_seed,
            &mut |key, value| {
                if value.len() != crate::refcount::REFCOUNT_VALUE_SIZE {
                    return Err(Error::Corrupt("refcount value has the wrong size"));
                }
                let mut buf = [0u8; crate::refcount::REFCOUNT_VALUE_SIZE];
                buf.copy_from_slice(value);
                let rc = crate::refcount::Refcount::decode(key, &buf)?;
                map.insert(rc.physical, rc.length, rc.count)
            },
        )?;
        Ok(map)
    }
}
