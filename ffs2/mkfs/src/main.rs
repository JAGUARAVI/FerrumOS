//! Deterministic `mkfs.ffs2` for the first FerrumFS2 format increment.
//!
//! Fixed fixture: root inode 1; hello.txt (inode 2, inline); data.bin (inode 3,
//! one 4 KiB data block); sub/ (inode 4, empty directory). No timestamps or
//! random values are used, so identical arguments always produce identical
//! bytes.

use std::process::ExitCode;

use ffs2_core::block::{Block, BLOCK_SIZE};
use ffs2_core::checksum::ChecksumItem;
use ffs2_core::crc::crc32c_seeded;
use ffs2_core::directory::{derive_uuid, dir_hash, DirEntry, DT_DIR, DT_REG};
use ffs2_core::error::{Error, Result};
use ffs2_core::extent::Extent;
use ffs2_core::free_space::{FreeExtent, GROUP_BLOCKS};
use ffs2_core::host::FileDevice;
use ffs2_core::inode::{Inode, INODE_RECORD_SIZE};
use ffs2_core::key::{
    cmp_keys, make_directory_key, make_extent_key, make_inode_key, make_root_key, MAX_KEY_LEN,
};
use ffs2_core::node::encode_node_seeded;
use ffs2_core::refcount::Refcount;
use ffs2_core::root::RootEntry;
use ffs2_core::superblock::{
    make_label, Superblock, BACKUP_RESERVE_BLOCKS, FLAG_CLEAN, LOW_RESERVED_BLOCKS,
    PRIMARY_SLOTS, VERSION,
};
use ffs2_core::uuid::Uuid;
use ffs2_core::BlockDevice;

const ROOT_BLOCK: u64 = 8;
const INODE_BLOCK: u64 = 9;
const EXTENT_BLOCK: u64 = 10;
const DIR_BLOCK: u64 = 11;
const FREE_BLOCK: u64 = 12;
const REFCOUNT_BLOCK: u64 = 13;
const CHECKSUM_BLOCK: u64 = 14;
const DATA_BLOCK: u64 = 15;
const NEXT_FREE_BLOCK: u64 = 16;

const SUPERBLOCK_GENERATION: u64 = 4;
const INODE_GENERATION: u64 = 1;

const HELLO: &[u8] = b"Hello, FerrumFS2!\n";

#[derive(Debug)]
struct AppError(String);

impl core::fmt::Display for AppError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<String> for AppError {
    fn from(s: String) -> Self {
        AppError(s)
    }
}

impl From<&str> for AppError {
    fn from(s: &str) -> Self {
        AppError(s.to_string())
    }
}

impl From<ffs2_core::Error> for AppError {
    fn from(e: ffs2_core::Error) -> Self {
        AppError(e.to_string())
    }
}

type AppResult<T> = core::result::Result<T, AppError>;

struct Args {
    size_mb: u64,
    label: String,
    out: String,
    uuid: Option<String>,
}

fn usage() -> &'static str {
    "usage: mkfs.ffs2 --size-mb N --label TEXT --out IMAGE [--uuid UUID]\n\
     \n\
     Creates a deterministic FerrumFS2 (format version 2) host image.\n\
     Minimum size is 8 MiB. --uuid uses the canonical 8-4-4-4-12 form;\n\
     without it a deterministic UUID is derived from size and label.\n"
}

fn parse_args() -> AppResult<Args> {
    let mut size_mb: Option<u64> = None;
    let mut label = String::from("ferrumfs2");
    let mut out: Option<String> = None;
    let mut uuid: Option<String> = None;
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--size-mb" | "--size" => {
                let v = it.next().ok_or("--size-mb needs a value")?;
                size_mb = Some(v.parse().map_err(|_| "--size-mb must be an integer")?);
            }
            "--label" => label = it.next().ok_or("--label needs a value")?,
            "--out" | "-o" => out = Some(it.next().ok_or("--out needs a value")?),
            "--uuid" => uuid = Some(it.next().ok_or("--uuid needs a value")?),
            "--help" | "-h" => {
                print!("{}", usage());
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument {other}").into()),
        }
    }
    Ok(Args {
        size_mb: size_mb.ok_or("--size-mb is required")?,
        label,
        out: out.ok_or("--out is required")?,
        uuid,
    })
}

fn encode_tree(
    dev: &mut FileDevice,
    lba: u64,
    tree_id: u8,
    entries: Vec<(Vec<u8>, Vec<u8>)>,
    seed: u32,
) -> Result<()> {
    let mut sorted = entries;
    sorted.sort_by(|a, b| cmp_keys(tree_id, &a.0, &b.0));
    for pair in sorted.windows(2) {
        if cmp_keys(tree_id, &pair[0].0, &pair[1].0) == core::cmp::Ordering::Equal {
            return Err(Error::DuplicateKey);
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
    )?;
    dev.write_block(lba, &buf)
        .map_err(Error::Io)?;
    Ok(())
}

fn make_inode_value(inode: &Inode, seed: u32) -> Result<Vec<u8>> {
    let mut rec = [0u8; INODE_RECORD_SIZE];
    inode.encode(&mut rec, seed)?;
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

fn run() -> AppResult<()> {
    let args = parse_args()?;
    if args.size_mb < 8 {
        return Err("--size-mb must be at least 8".into());
    }
    let total_blocks = args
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
    let label = make_label(&args.label).map_err(|e| e.to_string())?;
    let uuid = match &args.uuid {
        Some(s) => Uuid::parse(s).ok_or("--uuid must be 8-4-4-4-12 hex")?,
        None => Uuid(derive_uuid(args.size_mb, &args.label)),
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

    let mut dev = FileDevice::create(&args.out, total_blocks)
        .map_err(|e| format!("cannot create {}: {e}", args.out))?;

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
        let klen = make_inode_key(ino, &mut key)?;
        inodes.push((key[..klen].to_vec(), make_inode_value(inode, seed)?));
    }
    encode_tree(&mut dev, INODE_BLOCK, ffs2_core::key::TREE_INODE, inodes, seed)?;

    // Extent tree: data.bin logical 0 -> block 15, one block.
    let mut extent_key = [0u8; MAX_KEY_LEN];
    let ekl = make_extent_key(3, 0, &mut extent_key)?;
    let mut extent_value = [0u8; ffs2_core::extent::EXTENT_SIZE];
    Extent::new(DATA_BLOCK, 1, 0, data_crc).encode(&mut extent_value)?;
    encode_tree(
        &mut dev,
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
        let klen = make_directory_key(dir, hash, name, &mut key)?;
        let mut val = [0u8; ffs2_core::directory::DIRENT_SIZE];
        DirEntry::new(target, dtype).encode(&mut val)?;
        dir_entries.push((key[..klen].to_vec(), val.to_vec()));
    }
    encode_tree(
        &mut dev,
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
        let klen = fe.key(&mut key)?;
        let mut val = [0u8; ffs2_core::free_space::FREE_VALUE_SIZE];
        fe.encode_value(&mut val);
        free_entries.push((key[..klen].to_vec(), val.to_vec()));
        start = group_end;
    }
    encode_tree(
        &mut dev,
        FREE_BLOCK,
        ffs2_core::key::TREE_FREE,
        free_entries,
        seed,
    )?;

    // Refcount tree: one refcount of 1 for each allocated block 8..15.
    let mut ref_entries: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    for phys in LOW_RESERVED_BLOCKS..NEXT_FREE_BLOCK {
        let rc = Refcount::new(phys, 1, 1)?;
        let mut key = [0u8; MAX_KEY_LEN];
        let klen = rc.key(&mut key)?;
        let mut val = [0u8; ffs2_core::refcount::REFCOUNT_VALUE_SIZE];
        rc.encode_value(&mut val);
        ref_entries.push((key[..klen].to_vec(), val.to_vec()));
    }
    encode_tree(
        &mut dev,
        REFCOUNT_BLOCK,
        ffs2_core::key::TREE_REFCOUNT,
        ref_entries,
        seed,
    )?;

    // Packed checksum tree: data block 15 only.
    let cs = ChecksumItem::single(DATA_BLOCK, data_crc);
    let mut cs_key = [0u8; MAX_KEY_LEN];
    let ckl = cs.key(&mut cs_key)?;
    let mut cs_val = [0u8; 16 * 4];
    cs.encode_value(&mut cs_val)?;
    encode_tree(
        &mut dev,
        CHECKSUM_BLOCK,
        ffs2_core::key::TREE_CHECKSUM,
        vec![(cs_key[..ckl].to_vec(), cs_val[..cs.value_len()].to_vec())],
        seed,
    )?;

    // Root tree entries, sorted by tree id later by encode_tree.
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
        let klen = make_root_key(tree_id, &mut key)?;
        let mut val = [0u8; ffs2_core::root::ROOT_VALUE_SIZE];
        RootEntry {
            root,
            generation: SUPERBLOCK_GENERATION,
        }
        .encode(&mut val);
        root_entries.push((key[..klen].to_vec(), val.to_vec()));
    }
    encode_tree(
        &mut dev,
        ROOT_BLOCK,
        ffs2_core::key::TREE_ROOT,
        root_entries,
        seed,
    )?;

    dev.write_block(DATA_BLOCK, &data)
        .map_err(Error::Io)?;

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
        dev.write_block(seq, &buf).map_err(Error::Io)?;
        let backup = sb.backup_slot_lba(seq).unwrap();
        dev.write_block(backup, &buf).map_err(Error::Io)?;
    }
    dev.flush().map_err(Error::Io)?;

    println!("mkfs.ffs2: image {}", args.out);
    println!(
        "mkfs.ffs2: size {} MiB, {} blocks of {} bytes",
        args.size_mb, total_blocks, BLOCK_SIZE
    );
    println!("mkfs.ffs2: uuid {uuid}");
    println!("mkfs.ffs2: label \"{}\"", args.label);
    println!(
        "mkfs.ffs2: format {} generation {}, sequences 0..{} (primary + backup)",
        VERSION,
        SUPERBLOCK_GENERATION,
        PRIMARY_SLOTS - 1
    );
    println!(
        "mkfs.ffs2: roots root={} inode={} extent={} dir={} free={} refcount={} checksum={} data={}",
        ROOT_BLOCK, INODE_BLOCK, EXTENT_BLOCK, DIR_BLOCK, FREE_BLOCK, REFCOUNT_BLOCK,
        CHECKSUM_BLOCK, DATA_BLOCK
    );
    println!(
        "mkfs.ffs2: fixtures hello.txt (inline {} B), data.bin (1 block), sub/ (empty)",
        HELLO.len()
    );
    println!("mkfs.ffs2: done");
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("mkfs.ffs2: ERROR: {e}");
            ExitCode::FAILURE
        }
    }
}
