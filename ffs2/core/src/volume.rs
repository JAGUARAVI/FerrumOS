//! Superblock ring selection and read-only volume access.

use crate::block::{read_block, Block, BlockDevice, BLOCK_SIZE};
use crate::btree::{self, TreeRoot};
use crate::directory::{dir_hash, DirCursor, DirEntry};
use crate::error::{Error, Result};
use crate::inode::{Inode, INODE_RECORD_SIZE};
use crate::key::{
    make_directory_key, make_inode_key, REQUIRED_TREES, TREE_DIRECTORY, TREE_INODE, TREE_ROOT,
};
use crate::node::{NodeView, MAX_TREE_DEPTH};
use crate::root::RootEntry;
use crate::superblock::{
    self, BACKUP_RESERVE_BLOCKS, LOW_RESERVED_BLOCKS, Superblock, PRIMARY_SLOTS,
};

pub const TOTAL_SLOTS: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SlotStatus {
    Valid,
    NotReadable,
    BadMagic,
    BadVersion,
    BadCrc,
    BadGeometry,
    BadFeatures,
}

#[derive(Clone, Copy, Debug)]
pub struct SlotReport {
    pub index: usize,
    pub backup: bool,
    pub lba: u64,
    pub valid: bool,
    pub status: SlotStatus,
    pub sequence: u64,
    pub generation: u64,
    pub crc: u32,
}

impl SlotReport {
    const EMPTY: SlotReport = SlotReport {
        index: 0,
        backup: false,
        lba: 0,
        valid: false,
        status: SlotStatus::NotReadable,
        sequence: 0,
        generation: 0,
        crc: 0,
    };

    pub fn label(&self) -> &'static str {
        match self.status {
            SlotStatus::Valid => "valid",
            SlotStatus::NotReadable => "not readable",
            SlotStatus::BadMagic => "bad magic",
            SlotStatus::BadVersion => "bad version",
            SlotStatus::BadCrc => "bad CRC",
            SlotStatus::BadGeometry => "bad geometry",
            SlotStatus::BadFeatures => "unsupported features",
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct SlotScan {
    pub reports: [SlotReport; TOTAL_SLOTS],
    pub valid_count: u8,
    pub selected_index: usize,
    pub superblock: Superblock,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TreeRoots {
    pub inode: TreeRoot,
    pub extent: TreeRoot,
    pub directory: TreeRoot,
    pub free: TreeRoot,
    pub checksum: TreeRoot,
    pub refcount: TreeRoot,
    /// Tree 4 is present only when the volume has at least one xattr.
    pub xattr: Option<TreeRoot>,
    /// Tree 8 is present only when the volume has at least one snapshot.
    pub snapshot: Option<TreeRoot>,
    /// Tree 10 is present only when the volume has at least one quota record.
    pub quota: Option<TreeRoot>,
}

impl TreeRoots {
    pub fn get(&self, tree_id: u8) -> Option<TreeRoot> {
        match tree_id {
            crate::key::TREE_INODE => Some(self.inode),
            crate::key::TREE_EXTENT => Some(self.extent),
            crate::key::TREE_DIRECTORY => Some(self.directory),
            crate::key::TREE_FREE => Some(self.free),
            crate::key::TREE_CHECKSUM => Some(self.checksum),
            crate::key::TREE_REFCOUNT => Some(self.refcount),
            crate::key::TREE_XATTR => self.xattr,
            crate::key::TREE_SNAPSHOT => self.snapshot,
            crate::key::TREE_QUOTA => self.quota,
            _ => None,
        }
    }
}

fn classify(err: Error) -> SlotStatus {
    match err {
        Error::BadMagic { .. } => SlotStatus::BadMagic,
        Error::BadVersion(_) => SlotStatus::BadVersion,
        Error::BadCrc { .. } => SlotStatus::BadCrc,
        Error::OutOfRange { .. } | Error::Corrupt(_) => SlotStatus::BadGeometry,
        Error::UnsupportedIncompat(_) => SlotStatus::BadFeatures,
        _ => SlotStatus::BadGeometry,
    }
}

/// Read all eight slots. Selection is the highest valid `sequence`; equal
/// sequences must agree on root/generation. Backup slots live at
/// `total_blocks - 4`.
pub fn scan_superblock_slots<D: BlockDevice>(dev: &mut D) -> Result<SlotScan> {
    let mut reports = [SlotReport::EMPTY; TOTAL_SLOTS];
    let mut decoded: [Option<Superblock>; TOTAL_SLOTS] = [None; TOTAL_SLOTS];

    for i in 0..PRIMARY_SLOTS as usize {
        reports[i].index = i;
        reports[i].backup = false;
        reports[i].lba = i as u64;
        let mut buf: Block = [0u8; BLOCK_SIZE];
        if read_block(dev, i as u64, &mut buf).is_err() {
            continue;
        }
        reports[i].crc = superblock::stored_crc(&buf);
        match Superblock::decode(&buf) {
            Ok(sb) => {
                reports[i].valid = true;
                reports[i].status = SlotStatus::Valid;
                reports[i].sequence = sb.sequence;
                reports[i].generation = sb.generation;
                decoded[i] = Some(sb);
            }
            Err(e) => reports[i].status = classify(e),
        }
    }

    let total = decoded.iter().flatten().next().map(|s| s.total_blocks);
    let total = match total {
        Some(t) if t >= superblock::MIN_TOTAL_BLOCKS && t <= dev.block_count() => t,
        _ => return Err(Error::Corrupt("no readable superblock slot")),
    };
    let backup_lba = total - PRIMARY_SLOTS;
    for i in 0..PRIMARY_SLOTS as usize {
        let idx = PRIMARY_SLOTS as usize + i;
        reports[idx].index = idx;
        reports[idx].backup = true;
        reports[idx].lba = backup_lba + i as u64;
        let mut buf: Block = [0u8; BLOCK_SIZE];
        if read_block(dev, reports[idx].lba, &mut buf).is_err() {
            continue;
        }
        reports[idx].crc = superblock::stored_crc(&buf);
        match Superblock::decode(&buf) {
            Ok(sb) => {
                reports[idx].valid = true;
                reports[idx].status = SlotStatus::Valid;
                reports[idx].sequence = sb.sequence;
                reports[idx].generation = sb.generation;
                decoded[idx] = Some(sb);
            }
            Err(e) => reports[idx].status = classify(e),
        }
    }

    let mut best: Option<usize> = None;
    for i in 0..TOTAL_SLOTS {
        if let Some(sb) = decoded[i] {
            match best {
                None => best = Some(i),
                Some(b) => {
                    let bs = decoded[b].unwrap();
                    if sb.sequence > bs.sequence {
                        best = Some(i);
                    } else if sb.sequence == bs.sequence
                        && (sb.root_tree != bs.root_tree
                            || sb.generation != bs.generation
                            || sb.uuid != bs.uuid
                            || sb.total_blocks != bs.total_blocks)
                    {
                        return Err(Error::Corrupt(
                            "superblock slots with equal sequence disagree",
                        ));
                    }
                }
            }
        }
    }
    let selected_index = best.ok_or(Error::Corrupt("no valid superblock slot"))?;
    let sb = decoded[selected_index].unwrap();
    let first = decoded.iter().flatten().next().unwrap();
    if sb.uuid != first.uuid
        || sb.total_blocks != first.total_blocks
        || sb.block_size != first.block_size
        || sb.version != first.version
    {
        return Err(Error::Corrupt("superblock slots disagree on volume identity"));
    }
    sb.validate_geometry(dev.block_count())?;
    sb.ensure_supported()?;

    let valid_count = decoded.iter().flatten().count() as u8;
    Ok(SlotScan {
        reports,
        valid_count,
        selected_index,
        superblock: sb,
    })
}

/// Load and validate every root entry from the root tree, then read each root
/// node header to recover its level.
pub fn load_tree_roots<D: BlockDevice>(
    dev: &mut D,
    sb: &Superblock,
) -> Result<(TreeRoots, TreeRoot)> {
    if sb.root_tree < LOW_RESERVED_BLOCKS
        || sb.root_tree >= sb.total_blocks - BACKUP_RESERVE_BLOCKS
    {
        return Err(Error::OutOfRange {
            what: "root tree block",
            value: sb.root_tree,
            limit: sb.total_blocks - BACKUP_RESERVE_BLOCKS,
        });
    }
    // One block buffer for the root node and every live tree root below.
    // The root `NodeView` is dropped before the loop, so the second 4 KiB
    // buffer the old code declared (and kept live across the whole
    // function) is unnecessary.
    let mut buf: Block = [0u8; BLOCK_SIZE];
    read_block(dev, sb.root_tree, &mut buf)?;
    let root_node = NodeView::parse_seeded(&buf, TREE_ROOT, sb.checksum_seed)?;
    if root_node.owner() != 0 {
        return Err(Error::Corrupt("root tree owner is not 0"));
    }
    if root_node.generation() > sb.generation {
        return Err(Error::Corrupt("root tree generation is newer than the superblock"));
    }
    if root_node.level() > MAX_TREE_DEPTH {
        return Err(Error::TreeTooDeep);
    }
    let root_tree = TreeRoot::new(sb.root_tree, root_node.level(), root_node.generation());
    drop(root_node);

    let mut entries: [Option<RootEntry>; 12] = [None; 12];
    let mut seen = [false; 12];
    btree::iterate(dev, TREE_ROOT, &root_tree, sb.checksum_seed, &mut |key, value| {
        let tree_id = crate::key::decode_root_key(key)?;
        if tree_id as usize >= entries.len() {
            return Err(Error::Corrupt("root tree id out of range"));
        }
        if seen[tree_id as usize] {
            return Err(Error::DuplicateKey);
        }
        seen[tree_id as usize] = true;
        entries[tree_id as usize] = Some(RootEntry::decode(value)?);
        Ok(())
    })?;

    let mut roots = [TreeRoot::new(0, 0, 0); 12];
    for id in REQUIRED_TREES {
        let e = entries[id as usize].ok_or(Error::Corrupt("required tree root is missing"))?;
        if id == crate::key::TREE_ROOT {
            return Err(Error::Corrupt("root tree lists itself"));
        }
        if e.root < LOW_RESERVED_BLOCKS || e.root >= sb.total_blocks - BACKUP_RESERVE_BLOCKS {
            return Err(Error::OutOfRange {
                what: "tree root block",
                value: e.root,
                limit: sb.total_blocks - BACKUP_RESERVE_BLOCKS,
            });
        }
        read_block(dev, e.root, &mut buf)?;
        let node = NodeView::parse_seeded(&buf, id, sb.checksum_seed)?;
        if node.owner() != 0 {
            return Err(Error::Corrupt("live tree node owner is not 0"));
        }
        if node.generation() != e.generation {
            return Err(Error::Corrupt("root entry generation does not match root node"));
        }
        if node.generation() > sb.generation {
            return Err(Error::Corrupt("tree root generation is newer than the superblock"));
        }
        roots[id as usize] = TreeRoot::new(e.root, node.level(), e.generation);
    }

    // Tree 4 (xattrs) is optional and is tied to an incompat feature bit, so
    // an older kernel that does not know tree 4 refuses the volume instead of
    // treating xattr blocks as free/metadata garbage.
    // Presence is detected from the root tree; the value record's own version
    // is the format discipline. A pre-xattr kernel refuses unknown tree id 4,
    // so no incompatible feature bit is needed (and mkfs bytes stay stable).
    let xattr = if let Some(e) = entries[crate::key::TREE_XATTR as usize] {
        if e.root < LOW_RESERVED_BLOCKS || e.root >= sb.total_blocks - BACKUP_RESERVE_BLOCKS {
            return Err(Error::OutOfRange {
                what: "xattr tree root block",
                value: e.root,
                limit: sb.total_blocks - BACKUP_RESERVE_BLOCKS,
            });
        }
        read_block(dev, e.root, &mut buf)?;
        let node = NodeView::parse_seeded(&buf, crate::key::TREE_XATTR, sb.checksum_seed)?;
        if node.owner() != 0 {
            return Err(Error::Corrupt("xattr tree node owner is not 0"));
        }
        if node.generation() != e.generation {
            return Err(Error::Corrupt("xattr root entry generation does not match root node"));
        }
        if node.generation() > sb.generation {
            return Err(Error::Corrupt("xattr tree generation is newer than the superblock"));
        }
        Some(TreeRoot::new(e.root, node.level(), e.generation))
    } else {
        None
    };

    // Tree 8 (snapshots) is optional.  It is loaded with the same strict
    // root-node checks as the live trees so a snapshot image can be mounted
    // read-only and checked by the host tools.
    let snapshot = if let Some(e) = entries[crate::key::TREE_SNAPSHOT as usize] {
        if e.root < LOW_RESERVED_BLOCKS || e.root >= sb.total_blocks - BACKUP_RESERVE_BLOCKS {
            return Err(Error::OutOfRange {
                what: "snapshot tree root block",
                value: e.root,
                limit: sb.total_blocks - BACKUP_RESERVE_BLOCKS,
            });
        }
        read_block(dev, e.root, &mut buf)?;
        let node = NodeView::parse_seeded(&buf, crate::key::TREE_SNAPSHOT, sb.checksum_seed)?;
        if node.owner() != 0 {
            return Err(Error::Corrupt("snapshot tree node owner is not 0"));
        }
        if node.level() > MAX_TREE_DEPTH {
            return Err(Error::TreeTooDeep);
        }
        if node.generation() != e.generation {
            return Err(Error::Corrupt("snapshot root entry generation does not match root node"));
        }
        if node.generation() > sb.generation {
            return Err(Error::Corrupt("snapshot tree generation is newer than the superblock"));
        }
        roots[crate::key::TREE_SNAPSHOT as usize] =
            TreeRoot::new(e.root, node.level(), e.generation);
        Some(roots[crate::key::TREE_SNAPSHOT as usize])
    } else {
        None
    };

    // Tree 10 (quotas) is optional.  Like tree 4 it is discovered from the
    // root tree, so a pre-quota kernel refuses the id instead of treating
    // quota blocks as free space.  Records are 64 bytes; the tree carries
    // no other metadata.
    let quota = if let Some(e) = entries[crate::key::TREE_QUOTA as usize] {
        if e.root < LOW_RESERVED_BLOCKS || e.root >= sb.total_blocks - BACKUP_RESERVE_BLOCKS {
            return Err(Error::OutOfRange {
                what: "quota tree root block",
                value: e.root,
                limit: sb.total_blocks - BACKUP_RESERVE_BLOCKS,
            });
        }
        read_block(dev, e.root, &mut buf)?;
        let node = NodeView::parse_seeded(&buf, crate::key::TREE_QUOTA, sb.checksum_seed)?;
        if node.owner() != 0 {
            return Err(Error::Corrupt("quota tree node owner is not 0"));
        }
        if node.level() > MAX_TREE_DEPTH {
            return Err(Error::TreeTooDeep);
        }
        if node.generation() != e.generation {
            return Err(Error::Corrupt("quota root entry generation does not match root node"));
        }
        if node.generation() > sb.generation {
            return Err(Error::Corrupt("quota tree generation is newer than the superblock"));
        }
        Some(TreeRoot::new(e.root, node.level(), e.generation))
    } else {
        None
    };

    // Unsupported trees in the root tree are refused rather than ignored.
    for id in 0..entries.len() {
        if seen[id]
            && !REQUIRED_TREES.contains(&(id as u8))
            && id != TREE_ROOT as usize
            && id != crate::key::TREE_XATTR as usize
            && id != crate::key::TREE_SNAPSHOT as usize
            && id != crate::key::TREE_QUOTA as usize
        {
            return Err(Error::Unsupported("tree id present in the root tree"));
        }
    }

    Ok((
        TreeRoots {
            inode: roots[crate::key::TREE_INODE as usize],
            extent: roots[crate::key::TREE_EXTENT as usize],
            directory: roots[crate::key::TREE_DIRECTORY as usize],
            free: roots[crate::key::TREE_FREE as usize],
            checksum: roots[crate::key::TREE_CHECKSUM as usize],
            refcount: roots[crate::key::TREE_REFCOUNT as usize],
            xattr,
            snapshot,
            quota,
        },
        root_tree,
    ))
}

pub struct Volume<'a, D: BlockDevice> {
    pub dev: &'a mut D,
    pub sb: Superblock,
    pub scan: SlotScan,
    pub roots: TreeRoots,
    pub root: TreeRoot,
}

impl<'a, D: BlockDevice> Volume<'a, D> {
    pub fn open(dev: &'a mut D) -> Result<Volume<'a, D>> {
        let scan = scan_superblock_slots(dev)?;
        let sb = scan.superblock;
        let (roots, root) = load_tree_roots(dev, &sb)?;
        Ok(Volume {
            dev,
            sb,
            scan,
            roots,
            root,
        })
    }

    pub fn seed(&self) -> u32 {
        self.sb.checksum_seed
    }

    pub fn read_only_hint(&self) -> bool {
        self.sb.requires_unknown_ro()
    }

    pub fn get_inode(&mut self, ino: u64, out: &mut Inode) -> Result<bool> {
        let mut key = [0u8; crate::key::MAX_KEY_LEN];
        let klen = make_inode_key(ino, &mut key)?;
        let mut value = [0u8; INODE_RECORD_SIZE];
        let root = self.roots.inode;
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
        let hash = dir_hash(self.sb.checksum_seed, &self.sb.uuid.0, name);
        let mut key = [0u8; crate::key::MAX_KEY_LEN];
        let klen = make_directory_key(dir_ino, hash, name, &mut key)?;
        let mut value = [0u8; crate::directory::DIRENT_SIZE];
        let root = self.roots.directory;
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

    pub fn tree_root(&self, tree_id: u8) -> Option<TreeRoot> {
        self.roots.get(tree_id)
    }

    /// Iterate one directory in `(hash64, name)` order, starting after
    /// `cursor` when supplied. `.` and `..` are not stored and are not
    /// returned; callers synthesize them. The callback receives the hash,
    /// name and decoded value.
    pub fn readdir_from<F>(
        &mut self,
        dir_ino: u64,
        cursor: Option<&DirCursor>,
        f: &mut F,
    ) -> Result<usize>
    where
        F: FnMut(u64, &[u8], DirEntry) -> Result<()>,
    {
        let mut start = [0u8; crate::key::MAX_KEY_LEN];
        let start_len = match cursor {
            Some(c) => Some(make_directory_key(dir_ino, c.hash, c.name(), &mut start)?),
            None => None,
        };
        let cursor = cursor.copied();
        let root = self.roots.directory;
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
}
