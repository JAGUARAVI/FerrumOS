//! Deterministic FerrumFS2 image builder (format increment 1 fixture).
//!
//! The fixture is fixed: root inode 1; hello.txt (inode 2, inline);
//! data.bin (inode 3, one 4 KiB data block); sub/ (inode 4, empty directory).
//! No timestamps or random values are used, so identical arguments always
//! produce identical bytes. The CLI and the in-memory test helpers share this
//! function so the fixture can be built on any `BlockDevice`.

use ffs2_core::block::{Block, BlockDevice, BLOCK_SIZE};
use ffs2_core::checksum::ChecksumItem;
use ffs2_core::crc::crc32c_seeded;
use ffs2_core::directory::{derive_uuid, dir_hash, DirEntry, DT_DIR, DT_REG};
use ffs2_core::error::Error;
use ffs2_core::extent::Extent;
use ffs2_core::free_space::{FreeExtent, GROUP_BLOCKS};
use ffs2_core::inode::{Inode, INODE_RECORD_SIZE};
use ffs2_core::key::{
    cmp_keys, make_directory_key, make_extent_key, make_inode_key, make_root_key, MAX_KEY_LEN,
};
use ffs2_core::node::encode_node_seeded;
use ffs2_core::refcount::Refcount;
use ffs2_core::root::RootEntry;
use ffs2_core::superblock::{
    make_label, Superblock, BACKUP_RESERVE_BLOCKS, FLAG_CLEAN, LOW_RESERVED_BLOCKS, PRIMARY_SLOTS,
    VERSION,
};
use ffs2_core::uuid::Uuid;

pub const ROOT_BLOCK: u64 = 8;
pub const INODE_BLOCK: u64 = 9;
pub const EXTENT_BLOCK: u64 = 10;
pub const DIR_BLOCK: u64 = 11;
pub const FREE_BLOCK: u64 = 12;
pub const REFCOUNT_BLOCK: u64 = 13;
pub const CHECKSUM_BLOCK: u64 = 14;
pub const DATA_BLOCK: u64 = 15;
pub const NEXT_FREE_BLOCK: u64 = 16;

pub const SUPERBLOCK_GENERATION: u64 = 4;
pub const INODE_GENERATION: u64 = 1;

pub const HELLO: &[u8] = b"Hello, FerrumFS2!\n";

#[derive(Clone, Debug)]
pub struct Options {
    pub size_mb: u64,
    pub label: String,
    pub uuid: Option<String>,
}

#[derive(Clone, Copy, Debug)]
pub struct ImageInfo {
    pub total_blocks: u64,
    pub uuid: Uuid,
    pub checksum_seed: u32,
    pub generation: u64,
    pub root_tree: u64,
}

pub fn build_image<D: BlockDevice>(
    dev: &mut D,
    opts: &Options,
) -> core::result::Result<ImageInfo, String> {
    if opts.size_mb < 8 {
        return Err("--size-mb must be at least 8".into());
    }
    let total_blocks = opts
        .size_mb
        .checked_mul(256)
        .ok_or("size overflows a u64 block count")?;
    if total_blocks < 2048 {
        return Err("image is below the 8 MiB minimum".into());
    }
    let backup_start = total_blocks
        .checked_sub(BACKUP_RESERVE_BLOCKS)
        .ok_or("image is too small for the backup reserve")?;
    if NEXT_FREE_BLOCK >= backup_start {
        return Err("image is too small for the fixed metadata layout".into());
    }
    if dev.block_count() != total_blocks {
        return Err(format!(
            "device has {} blocks, expected {total_blocks}",
            dev.block_count()
        ));
    }
    let label = make_label(&opts.label).map_err(|e| e.to_string())?;
    let uuid = match &opts.uuid {
        Some(s) => Uuid::parse(s).ok_or("--uuid must be 8-4-4-4-12 hex")?,
        None => Uuid(derive_uuid(opts.size_mb, &opts.label)),
    };
    let seed = u32::from_le_bytes([uuid.0[0], uuid.0[1], uuid.0[2], uuid.0[3]]);

    let data: Block = {
        let mut b = [0u8; BLOCK_SIZE];
        for (i, byte) in b.iter_mut().enumerate() {
            *byte = (i as u8).wrapping_mul(31).wrapping_add(7);
        }
        b
    };
    let data_crc = crc32c_seeded(seed, &data);

    // Inode tree.
    let mut inodes: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    let root_inode = dir_inode(1, 3);
    let hello_inode = file_inode(1, HELLO.len() as u64, 0, 0o100644, HELLO);
    let data_inode = file_inode(1, BLOCK_SIZE as u64, 1, 0o100644, &[]);
    let sub_inode = dir_inode(1, 2);
    for (ino, inode) in [
        (1u64, &root_inode),
        (2, &hello_inode),
        (3, &data_inode),
        (4, &sub_inode),
    ] {
        let mut key = [0u8; MAX_KEY_LEN];
        let klen = make_inode_key(ino, &mut key).map_err(|e| e.to_string())?;
        inodes.push((key[..klen].to_vec(), make_inode_value(inode, seed)?));
    }
    encode_tree(
        dev,
        INODE_BLOCK,
        ffs2_core::key::TREE_INODE,
        inodes,
        seed,
    )?;

    // Extent tree: data.bin logical 0 -> block 15, one block.
    let mut extent_key = [0u8; MAX_KEY_LEN];
    let ekl = make_extent_key(3, 0, &mut extent_key).map_err(|e| e.to_string())?;
    let mut extent_value = [0u8; ffs2_core::extent::EXTENT_SIZE];
    Extent::new(DATA_BLOCK, 1, 0, data_crc)
        .encode(&mut extent_value)
        .map_err(|e| e.to_string())?;
    encode_tree(
        dev,
        EXTENT_BLOCK,
        ffs2_core::key::TREE_EXTENT,
        vec![(extent_key[..ekl].to_vec(), extent_value.to_vec())],
        seed,
    )?;

    // Directory tree.
    let mut dir_entries: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    for (dir, name, target, dtype) in [
        (1u64, b"hello.txt".as_slice(), 2u64, DT_REG),
        (1, b"data.bin".as_slice(), 3, DT_REG),
        (1, b"sub".as_slice(), 4, DT_DIR),
    ] {
        let hash = dir_hash(seed, &uuid.0, name);
        let mut key = [0u8; MAX_KEY_LEN];
        let klen = make_directory_key(dir, hash, name, &mut key).map_err(|e| e.to_string())?;
        let mut val = [0u8; ffs2_core::directory::DIRENT_SIZE];
        DirEntry::new(target, dtype)
            .encode(&mut val)
            .map_err(|e| e.to_string())?;
        dir_entries.push((key[..klen].to_vec(), val.to_vec()));
    }
    encode_tree(
        dev,
        DIR_BLOCK,
        ffs2_core::key::TREE_DIRECTORY,
        dir_entries,
        seed,
    )?;

    // Free tree: [16, total - 256), split at 128 MiB group boundaries.
    let mut free_entries: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    let mut start = NEXT_FREE_BLOCK;
    while start < backup_start {
        let group = (start / GROUP_BLOCKS) as u32;
        let group_end = ((start / GROUP_BLOCKS) + 1)
            .checked_mul(GROUP_BLOCKS)
            .ok_or("group boundary overflow")?
            .min(backup_start);
        let length = (group_end - start) as u32;
        let fe = FreeExtent::new(group, length, start, 0);
        let mut key = [0u8; MAX_KEY_LEN];
        let klen = fe.key(&mut key).map_err(|e| e.to_string())?;
        let mut val = [0u8; ffs2_core::free_space::FREE_VALUE_SIZE];
        fe.encode_value(&mut val);
        free_entries.push((key[..klen].to_vec(), val.to_vec()));
        start = group_end;
    }
    encode_tree(
        dev,
        FREE_BLOCK,
        ffs2_core::key::TREE_FREE,
        free_entries,
        seed,
    )?;

    // Refcount tree: one refcount of 1 for each allocated block 8..15.
    let mut ref_entries: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    for phys in LOW_RESERVED_BLOCKS..NEXT_FREE_BLOCK {
        let rc = Refcount::new(phys, 1, 1).map_err(|e| e.to_string())?;
        let mut key = [0u8; MAX_KEY_LEN];
        let klen = rc.key(&mut key).map_err(|e| e.to_string())?;
        let mut val = [0u8; ffs2_core::refcount::REFCOUNT_VALUE_SIZE];
        rc.encode_value(&mut val);
        ref_entries.push((key[..klen].to_vec(), val.to_vec()));
    }
    encode_tree(
        dev,
        REFCOUNT_BLOCK,
        ffs2_core::key::TREE_REFCOUNT,
        ref_entries,
        seed,
    )?;

    // Packed checksum tree: data block 15 only.
    let cs = ChecksumItem::single(DATA_BLOCK, data_crc);
    let mut cs_key = [0u8; MAX_KEY_LEN];
    let ckl = cs.key(&mut cs_key).map_err(|e| e.to_string())?;
    let mut cs_val = [0u8; 16 * 4];
    cs.encode_value(&mut cs_val).map_err(|e| e.to_string())?;
    encode_tree(
        dev,
        CHECKSUM_BLOCK,
        ffs2_core::key::TREE_CHECKSUM,
        vec![(cs_key[..ckl].to_vec(), cs_val[..cs.value_len()].to_vec())],
        seed,
    )?;

    // Root tree entries.
    let mut root_entries: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    for (tree_id, root) in [
        (ffs2_core::key::TREE_INODE, INODE_BLOCK),
        (ffs2_core::key::TREE_EXTENT, EXTENT_BLOCK),
        (ffs2_core::key::TREE_DIRECTORY, DIR_BLOCK),
        (ffs2_core::key::TREE_FREE, FREE_BLOCK),
        (ffs2_core::key::TREE_CHECKSUM, CHECKSUM_BLOCK),
        (ffs2_core::key::TREE_REFCOUNT, REFCOUNT_BLOCK),
    ] {
        let mut key = [0u8; MAX_KEY_LEN];
        let klen = make_root_key(tree_id, &mut key).map_err(|e| e.to_string())?;
        let mut val = [0u8; ffs2_core::root::ROOT_VALUE_SIZE];
        RootEntry {
            root,
            generation: SUPERBLOCK_GENERATION,
        }
        .encode(&mut val);
        root_entries.push((key[..klen].to_vec(), val.to_vec()));
    }
    encode_tree(
        dev,
        ROOT_BLOCK,
        ffs2_core::key::TREE_ROOT,
        root_entries,
        seed,
    )?;

    dev.write_block(DATA_BLOCK, &data)
        .map_err(|e| Error::Io(e).to_string())?;

    // Superblock ring: four primary slots and their four backups.
    let mut sb = Superblock::new(
        total_blocks,
        uuid,
        label,
        SUPERBLOCK_GENERATION,
        0,
        ROOT_BLOCK,
    );
    sb.flags = FLAG_CLEAN;
    for seq in 0..PRIMARY_SLOTS {
        sb.sequence = seq;
        let mut buf: Block = [0u8; BLOCK_SIZE];
        sb.encode(&mut buf);
        dev.write_block(seq, &buf)
            .map_err(|e| Error::Io(e).to_string())?;
        let backup = sb.backup_slot_lba(seq).map_err(|e| e.to_string())?;
        dev.write_block(backup, &buf)
            .map_err(|e| Error::Io(e).to_string())?;
    }
    dev.flush().map_err(|e| Error::Io(e).to_string())?;

    Ok(ImageInfo {
        total_blocks,
        uuid,
        checksum_seed: seed,
        generation: SUPERBLOCK_GENERATION,
        root_tree: ROOT_BLOCK,
    })
}

/// The exact CLI payload printed by `mkfs.ffs2` for an image built with
/// `opts`. Kept here so tests can reproduce the documented output.
pub fn summary_lines(opts: &Options, info: &ImageInfo) -> Vec<String> {
    vec![
        format!(
            "mkfs.ffs2: size {} MiB, {} blocks of {} bytes",
            opts.size_mb, info.total_blocks, BLOCK_SIZE
        ),
        format!("mkfs.ffs2: uuid {}", info.uuid),
        format!("mkfs.ffs2: label \"{}\"", opts.label),
        format!(
            "mkfs.ffs2: format {} generation {}, sequences 0..{} (primary + backup)",
            VERSION,
            info.generation,
            PRIMARY_SLOTS - 1
        ),
        format!(
            "mkfs.ffs2: roots root={} inode={} extent={} dir={} free={} refcount={} checksum={} data={}",
            ROOT_BLOCK, INODE_BLOCK, EXTENT_BLOCK, DIR_BLOCK, FREE_BLOCK, REFCOUNT_BLOCK,
            CHECKSUM_BLOCK, DATA_BLOCK
        ),
        format!(
            "mkfs.ffs2: fixtures hello.txt (inline {} B), data.bin (1 block), sub/ (empty)",
            HELLO.len()
        ),
    ]
}

fn encode_tree<D: BlockDevice>(
    dev: &mut D,
    lba: u64,
    tree_id: u8,
    entries: Vec<(Vec<u8>, Vec<u8>)>,
    seed: u32,
) -> core::result::Result<(), String> {
    let mut sorted = entries;
    sorted.sort_by(|a, b| cmp_keys(tree_id, &a.0, &b.0));
    for pair in sorted.windows(2) {
        if cmp_keys(tree_id, &pair[0].0, &pair[1].0) == core::cmp::Ordering::Equal {
            return Err("duplicate key in mkfs fixture".into());
        }
    }
    let refs: Vec<(&[u8], &[u8])> = sorted
        .iter()
        .map(|(k, v)| (k.as_slice(), v.as_slice()))
        .collect();
    let mut buf: Block = [0u8; BLOCK_SIZE];
    encode_node_seeded(
        &mut buf,
        tree_id,
        0,
        SUPERBLOCK_GENERATION,
        0,
        &refs,
        seed,
    )
    .map_err(|e| e.to_string())?;
    dev.write_block(lba, &buf)
        .map_err(|e| Error::Io(e).to_string())?;
    Ok(())
}

fn make_inode_value(inode: &Inode, seed: u32) -> core::result::Result<Vec<u8>, String> {
    let mut rec = [0u8; INODE_RECORD_SIZE];
    inode.encode(&mut rec, seed).map_err(|e| e.to_string())?;
    Ok(rec.to_vec())
}

fn file_inode(parent: u64, size: u64, blocks: u64, mode: u32, inline: &[u8]) -> Inode {
    let mut inode = Inode::empty();
    inode.mode = mode;
    inode.nlink = 1;
    inode.size = size;
    inode.blocks = blocks;
    inode.generation = INODE_GENERATION;
    inode.parent_ino = parent;
    inode.inline_len = inline.len() as u16;
    inode.inline_data[..inline.len()].copy_from_slice(inline);
    inode
}

fn dir_inode(parent: u64, nlink: u32) -> Inode {
    let mut inode = Inode::empty();
    inode.mode = 0o040755;
    inode.nlink = nlink;
    inode.generation = INODE_GENERATION;
    inode.parent_ino = parent;
    inode
}
