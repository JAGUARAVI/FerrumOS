//! Superblock ring mount policy, explicit crash recovery and commit.
//!
//! A writable mount requires all four primary and all four backup slots to be
//! valid and to agree on volume identity. There is no silent fallback to an
//! older generation: a torn newest slot is refused until `repair_ring` copies
//! the highest valid generation into the torn copies. That recovery is explicit
//! (the CLI flag `--repair-ring`) and safe because the metadata of the selected
//! generation was flushed before its superblock was written.
//!
//! Commits write the next ring slot (`sequence % 4`) and its backup in the same
//! flush epoch. The previous generation's slot remains valid throughout, so a
//! crash during the superblock write yields either the old or the new
//! generation, never a mix.

use std::vec::Vec;

use ffs2_core::block::{Block, BlockDevice, BLOCK_SIZE};
use ffs2_core::superblock::{
    Superblock, BACKUP_RESERVE_BLOCKS, FLAG_CLEAN, FLAG_ERROR, FLAG_READ_ONLY,
    LOW_RESERVED_BLOCKS, PRIMARY_SLOTS,
};
use ffs2_core::volume::scan_superblock_slots;

use crate::error::{WResult, WriteError};

const TOTAL_SLOTS: usize = 8;

pub fn slot_lba(slot: usize, total_blocks: u64) -> u64 {
    if slot < PRIMARY_SLOTS as usize {
        slot as u64
    } else {
        total_blocks - PRIMARY_SLOTS + (slot as u64 - PRIMARY_SLOTS)
    }
}

fn identity(sb: &Superblock) -> (u64, [u8; 16], u32, u8, u32, u64) {
    (
        sb.total_blocks,
        sb.uuid.0,
        sb.block_size,
        sb.version as u8,
        sb.checksum_seed,
        sb.features_incompat,
    )
}

/// Strict writable-mount scan. Returns the selected superblock only if all
/// eight slots are valid, each primary/backup pair is byte-identical, all slots
/// are identity-consistent and clean.
pub fn scan_strict<D: BlockDevice>(dev: &mut D) -> WResult<Superblock> {
    let mut decoded: Vec<Superblock> = Vec::new();
    let mut raw: [[u8; BLOCK_SIZE]; TOTAL_SLOTS] = [[0u8; BLOCK_SIZE]; TOTAL_SLOTS];
    let mut total: Option<u64> = None;
    for slot in 0..TOTAL_SLOTS {
        let lba = match slot {
            0..=3 => slot as u64,
            _ => {
                let t = total.ok_or_else(|| {
                    WriteError::Corrupt("no primary superblock slot to locate backups".into())
                })?;
                t - PRIMARY_SLOTS + (slot as u64 - PRIMARY_SLOTS)
            }
        };
        if dev.read_block(lba, &mut raw[slot]).is_err() {
            return Err(WriteError::Corrupt(format!(
                "superblock slot {slot} is torn or invalid; run fsck.ffs2 --recover and ffs2-write --repair-ring"
            )));
        }
        let sb = Superblock::decode(&raw[slot]).map_err(|e| {
            WriteError::Corrupt(format!(
                "superblock slot {slot} is torn or invalid ({e}); run fsck.ffs2 --recover and ffs2-write --repair-ring"
            ))
        })?;
        if slot == 0 {
            total = Some(sb.total_blocks);
        }
        decoded.push(sb);
    }
    for i in 0..PRIMARY_SLOTS as usize {
        if raw[i] != raw[i + PRIMARY_SLOTS as usize] {
            return Err(WriteError::Corrupt(format!(
                "superblock slot pair {i} is not mirrored (torn backup or interrupted commit); run ffs2-write --repair-ring"
            )));
        }
    }
    let first = decoded[0];
    for (i, sb) in decoded.iter().enumerate() {
        if identity(sb) != identity(&first) {
            return Err(WriteError::Corrupt(format!(
                "superblock slot {i} identity disagrees with slot 0"
            )));
        }
        sb.ensure_supported()?;
        if sb.requires_unknown_ro() {
            return Err(WriteError::Unsupported(
                "volume has unknown read-only feature bits; refusing a writable mount",
            ));
        }
        sb.validate_geometry(dev.block_count())?;
        if sb.flags & FLAG_ERROR != 0 {
            return Err(WriteError::Corrupt(format!(
                "superblock slot {i} is marked with an I/O error"
            )));
        }
        if sb.flags & FLAG_READ_ONLY != 0 {
            return Err(WriteError::Corrupt(format!(
                "superblock slot {i} is marked read-only"
            )));
        }
        if sb.flags & FLAG_CLEAN == 0 {
            return Err(WriteError::Corrupt(format!(
                "superblock slot {i} is not marked clean"
            )));
        }
        if sb.root_tree < LOW_RESERVED_BLOCKS
            || sb.root_tree >= sb.total_blocks - BACKUP_RESERVE_BLOCKS
        {
            return Err(WriteError::Corrupt(format!(
                "superblock slot {i} root_tree is out of range"
            )));
        }
        if sb.generation < sb.oldest_live_gen {
            return Err(WriteError::Corrupt(format!(
                "superblock slot {i} is older than oldest_live_gen (generation-pinned fallback refused)"
            )));
        }
    }
    let mut best = decoded[0];
    for sb in decoded.iter().skip(1) {
        if sb.sequence > best.sequence {
            best = *sb;
        }
    }
    Ok(best)
}

/// Explicit recovery: select the highest valid generation (lenient core scan),
/// copy it into every invalid or non-mirrored primary/backup pair, flush, then
/// require 8/8 strict-clean. Returns the selected superblock and the number of
/// slot copies written.
pub fn repair_ring<D: BlockDevice>(dev: &mut D) -> WResult<(Superblock, usize)> {
    let scan = scan_superblock_slots(dev).map_err(|e| {
        WriteError::Corrupt(format!("no valid superblock generation to recover: {e}"))
    })?;
    let sb = scan.superblock;
    sb.validate_geometry(dev.block_count())?;
    if sb.generation < sb.oldest_live_gen {
        return Err(WriteError::Corrupt(
            "recovery generation is below oldest_live_gen".into(),
        ));
    }
    let mut buf: Block = [0u8; BLOCK_SIZE];
    sb.encode(&mut buf);
    let total = sb.total_blocks;
    let mut repaired = 0usize;
    for i in 0..PRIMARY_SLOTS as usize {
        let primary_lba = i as u64;
        let backup_lba = total - PRIMARY_SLOTS + i as u64;
        let mut p: Block = [0u8; BLOCK_SIZE];
        let mut b: Block = [0u8; BLOCK_SIZE];
        let p_ok = dev.read_block(primary_lba, &mut p).is_ok()
            && Superblock::decode(&p).is_ok();
        let b_ok = dev.read_block(backup_lba, &mut b).is_ok()
            && Superblock::decode(&b).is_ok();
        if p_ok && b_ok && p == b {
            // This pair is already a valid mirror (the selected generation or
            // an older retained one). Leave it alone.
            continue;
        }
        dev.write_block(primary_lba, &buf)?;
        dev.write_block(backup_lba, &buf)?;
        repaired += 2;
    }
    if repaired > 0 {
        dev.flush()?;
    }
    let selected = scan_strict(dev)?;
    if selected.sequence != sb.sequence
        || selected.generation != sb.generation
        || selected.root_tree != sb.root_tree
    {
        return Err(WriteError::Corrupt(
            "ring repair selected a different generation than expected".into(),
        ));
    }
    Ok((selected, repaired))
}

/// Publish a committed generation: write `seq % 4` and its backup, then flush.
/// The caller has already flushed all data and metadata.
pub fn commit_superblock<D: BlockDevice>(dev: &mut D, sb: &Superblock) -> WResult<usize> {
    let slot = (sb.sequence % PRIMARY_SLOTS) as usize;
    let mut buf: Block = [0u8; BLOCK_SIZE];
    sb.encode(&mut buf);
    dev.write_block(slot as u64, &buf)?;
    let backup = sb.backup_slot_lba(slot as u64)?;
    dev.write_block(backup, &buf)?;
    dev.flush()?;
    Ok(slot)
}
