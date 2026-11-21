//! Read-only `fsck.ffs2 --check`.
//!
//! This pass is deliberately strict: every superblock slot must be valid, every
//! tree node CRCs and levels are checked, tree blocks may be referenced once
//! globally (so cycles and cross-links are rejected), and inode/extent/
//! directory/free/refcount/checksum relations are cross-checked. There is no
//! repair in this increment and no kernel mount.

use std::collections::{HashMap, HashSet};
use std::process::ExitCode;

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
    decode_root_key, tree_name, TREE_CHECKSUM, TREE_DIRECTORY, TREE_EXTENT, TREE_FREE,
    TREE_INODE, TREE_REFCOUNT, TREE_ROOT,
};
use ffs2_core::node::NodeView;
use ffs2_core::refcount::Refcount;
use ffs2_core::root::RootEntry;
use ffs2_core::superblock::{
    Superblock, BACKUP_RESERVE_BLOCKS, FLAG_CLEAN, FLAG_ERROR, LOW_RESERVED_BLOCKS, PRIMARY_SLOTS,
};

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

fn read_superblock_ring(
    dev: &mut FileDevice,
    len_bytes: u64,
) -> CheckResult<(Superblock, Vec<SlotRecord>, u8)> {
    if len_bytes % BLOCK_SIZE as u64 != 0 {
        return err(format!(
            "image size {len_bytes} is not a multiple of {BLOCK_SIZE}"
        ));
    }
    if dev.block_count() == 0 {
        return err("empty image");
    }
    let mut decoded: Vec<Option<Superblock>> = vec![None; 8];
    let mut records: Vec<Option<SlotRecord>> = vec![None; 8];

    for i in 0..PRIMARY_SLOTS as usize {
        let mut buf: Block = [0u8; BLOCK_SIZE];
        if let Err(e) = read_block(dev, i as u64, &mut buf) {
            return err(format!("superblock slot {i}: {e}"));
        }
        match Superblock::decode(&buf) {
            Ok(sb) => {
                records[i] = Some(SlotRecord {
                    index: i,
                    backup: false,
                    sequence: sb.sequence,
                    generation: sb.generation,
                });
                decoded[i] = Some(sb);
            }
            Err(e) => return err(format!("superblock slot {i}: {e}")),
        }
    }
    let total = decoded[0]
        .as_ref()
        .ok_or_else(|| CheckError("no primary superblock slot".into()))?
        .total_blocks;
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
            return err(format!("superblock slot {idx} (backup): {e}"));
        }
        match Superblock::decode(&buf) {
            Ok(sb) => {
                records[idx] = Some(SlotRecord {
                    index: idx,
                    backup: true,
                    sequence: sb.sequence,
                    generation: sb.generation,
                });
                decoded[idx] = Some(sb);
            }
            Err(e) => return err(format!("superblock slot {idx} (backup): {e}")),
        }
    }

    let first = decoded[0].as_ref().unwrap();
    for i in 0..8 {
        let sb = decoded[i]
            .as_ref()
            .ok_or_else(|| CheckError(format!("superblock slot {i}: missing")))?;
        if sb.uuid != first.uuid
            || sb.total_blocks != first.total_blocks
            || sb.block_size != first.block_size
            || sb.version != first.version
            || sb.checksum_seed != first.checksum_seed
            || sb.features_incompat != first.features_incompat
        {
            return err(format!(
                "superblock slot {i}: identity fields disagree with slot 0"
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
    }

    let mut best = 0usize;
    for i in 1..8 {
        if decoded[i].as_ref().unwrap().sequence > decoded[best].as_ref().unwrap().sequence {
            best = i;
        }
    }
    let sb = *decoded[best].as_ref().unwrap();
    sb.validate_geometry(dev.block_count())
        .map_err(|e| CheckError(e.to_string()))?;
    let records = records.into_iter().map(|r| r.unwrap()).collect();
    Ok((sb, records, 8))
}

type Item = (Vec<u8>, Vec<u8>);

fn walk_node(
    dev: &mut FileDevice,
    ctx: &Ctx,
    tree_id: u8,
    block: u64,
    expected_level: Option<u8>,
    max_gen: u64,
    root_gen: u64,
    is_root: bool,
    visited: &mut HashSet<u64>,
    tree_blocks: &mut HashSet<u64>,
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

fn walk_tree(
    dev: &mut FileDevice,
    ctx: &Ctx,
    tree_id: u8,
    root: u64,
    root_gen: u64,
    visited: &mut HashSet<u64>,
    tree_blocks: &mut HashSet<u64>,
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

fn check_image(path: &str) -> CheckResult<()> {
    let mut dev = FileDevice::open_read(path)
        .map_err(|e| CheckError(format!("cannot open {path}: {e}")))?;
    let len_bytes = dev.len_bytes();
    let (sb, slots, valid_count) = read_superblock_ring(&mut dev, len_bytes)?;
    if valid_count != 8 {
        return err(format!("only {valid_count}/8 superblock slots are valid"));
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
        &mut dev,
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
            &mut dev,
            &ctx,
            id,
            entry.root,
            entry.generation,
            &mut visited,
            &mut tree_blocks,
        )?;
        tree_items.insert(id, items);
    }

    // ---- inodes -----------------------------------------------------------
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
        let nblocks = (e.size + BLOCK_SIZE as u64 - 1) / BLOCK_SIZE as u64;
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
    let mut unwritten_blocks: HashSet<u64> = HashSet::new();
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
                if !data_blocks.insert(p) {
                    return err(format!("data block {p} is referenced by more than one extent"));
                }
                if ext.flags & EXTENT_UNWRITTEN != 0 {
                    unwritten_blocks.insert(p);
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
    let mut tree_sorted: Vec<u64> = tree_blocks.iter().copied().collect();
    tree_sorted.sort_unstable();
    for (ino, _, ext) in &extents {
        if let Some(b) = interval_overlaps_tree(ext.physical, ext.physical + ext.length as u64, &tree_sorted) {
            return err(format!(
                "extent ino {ino} physical {}..{} overlaps metadata tree block {b}",
                ext.physical,
                ext.physical + ext.length as u64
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

    // ---- free tree --------------------------------------------------------
    let mut free: Vec<FreeExtent> = Vec::new();
    for (key, value) in &tree_items[&TREE_FREE] {
        let fe = FreeExtent::decode(key, value)
            .map_err(|e| CheckError(format!("free tree: {e}")))?;
        if fe.flags != 0 {
            return err(format!("free extent at {} has nonzero flags", fe.start));
        }
        if fe.start < LOW_RESERVED_BLOCKS * 2 {
            return err(format!("free extent starts below the metadata area: {}", fe.start));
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
        free_blocks += fe.length as u64;
    }
    let allocated = tree_blocks.len() as u64 + data_blocks.len() as u64;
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
            if !tree_blocks.contains(&p) && !data_blocks.contains(&p) {
                return err(format!(
                    "refcount covers block {p}, which is neither a tree block nor a data block"
                ));
            }
            if !covered.insert(p) {
                return err(format!("block {p} has more than one refcount entry"));
            }
            rc_blocks += 1;
        }
    }
    if rc_blocks != allocated {
        return err(format!(
            "refcount tree covers {rc_blocks} blocks but {allocated} are allocated"
        ));
    }
    for p in tree_blocks.iter().chain(data_blocks.iter()) {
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
        if physical < LOW_RESERVED_BLOCKS
            || physical + CHECKSUM_BLOCKS as u64 > ctx.backup_start
        {
            return err(format!(
                "checksum item at {physical} is outside the data region"
            ));
        }
        for i in 0..CHECKSUM_BLOCKS {
            if item.bitmap & (1 << i) != 0 {
                let block = item.physical + i as u64;
                if !data_blocks.contains(&block) {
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
    for p in &data_blocks {
        if !unwritten_blocks.contains(p) && !checksum_map.contains_key(p) {
            return err(format!("data block {p} has no checksum entry"));
        }
    }
    let mut data_buf: Block = [0u8; BLOCK_SIZE];
    for p in &data_blocks {
        if unwritten_blocks.contains(p) {
            continue;
        }
        read_block(&mut dev, *p, &mut data_buf)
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
    println!("fsck.ffs2: image {path} ({len_bytes} bytes, {} blocks)", dev.block_count());
    println!(
        "fsck.ffs2: superblock: 8/8 slots valid, selected slot {} ({}) sequence {} generation {}",
        slots[selected_idx].index,
        if slots[selected_idx].backup { "backup" } else { "primary" },
        slots[selected_idx].sequence,
        slots[selected_idx].generation
    );
    println!(
        "fsck.ffs2: trees: root inode extent directory free checksum refcount ({} tree blocks)",
        tree_blocks.len()
    );
    println!(
        "fsck.ffs2: inodes {}, directories {}, extents {}, data blocks {}, free blocks {}, refcounts {}, checksums {}",
        inodes.len(),
        dir_count,
        extents.len(),
        data_blocks.len(),
        free_blocks,
        refcounts.len(),
        checksum_items.len()
    );
    println!("fsck.ffs2: clean");
    Ok(())
}

fn usage() -> &'static str {
    "usage: fsck.ffs2 --check --image IMAGE\n\
     \n\
     Validates the FerrumFS2 superblock ring, B-trees, inodes, extents,\n\
     directories, free space, refcounts and data checksums. Read-only; no\n\
     repair is implemented in this increment. Exit 0 = clean, 1 = error.\n"
}

fn parse() -> CheckResult<String> {
    let mut image: Option<String> = None;
    let mut check = false;
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--check" => check = true,
            "--image" | "-i" => image = Some(it.next().ok_or("--image needs a value")?),
            "--help" | "-h" => {
                print!("{}", usage());
                std::process::exit(0);
            }
            other => return err(format!("unknown argument {other}\n{}", usage())),
        }
    }
    if !check {
        return err("only --check is implemented (no repair)");
    }
    image.ok_or_else(|| CheckError("--image is required".into()))
}

fn main() -> ExitCode {
    match parse().and_then(|image| check_image(&image)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("fsck.ffs2: ERROR: {e}");
            ExitCode::FAILURE
        }
    }
}
