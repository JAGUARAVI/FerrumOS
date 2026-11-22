//! Strict writable-mount superblock policy and commit publication.
//!
//! Ported from `ffs2/writer/src/ring.rs`.  A writable mount requires all four
//! primary and all four backup slots to be valid, mirrored, identity-consistent
//! and clean; there is no silent fallback to an older generation.  A commit
//! writes one primary slot and its backup in one durability epoch, after the
//! caller flushed every data and metadata block the new generation references.

use alloc::vec::Vec;

use ffs2_core::block::{write_block, Block, BlockDevice, BLOCK_SIZE};
use ffs2_core::superblock::{
    Superblock, BACKUP_RESERVE_BLOCKS, FLAG_CLEAN, FLAG_ERROR, FLAG_READ_ONLY,
    LOW_RESERVED_BLOCKS, PRIMARY_SLOTS,
};

use super::{crash_point, CrashStage, WError, WResult};

const TOTAL_SLOTS: usize = 8;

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

fn slot_lba(slot: usize) -> u64 {
    if slot < PRIMARY_SLOTS as usize {
        slot as u64
    } else {
        // The backup ring is located by the total block count, which is read
        // from slot 0 below before any backup slot is addressed.
        0
    }
}

/// Strict writable-mount scan.  Returns the selected superblock only if all
/// eight slots are valid, each primary/backup pair is byte-identical, and every
/// slot is identity-consistent, clean and writable.
pub fn scan_strict<D: BlockDevice>(dev: &mut D) -> WResult<Superblock> {
    let mut raw: Vec<Block> = Vec::with_capacity(TOTAL_SLOTS);
    for _ in 0..TOTAL_SLOTS {
        raw.push([0u8; BLOCK_SIZE]);
    }
    let mut decoded: Vec<Option<Superblock>> = Vec::with_capacity(TOTAL_SLOTS);
    for _ in 0..TOTAL_SLOTS {
        decoded.push(None);
    }

    // Primary slots first.  Slot 0 must be readable to locate the backup ring;
    // since every slot is required to be valid anyway this is not a fallback.
    for i in 0..PRIMARY_SLOTS as usize {
        dev.read_block(i as u64, &mut raw[i])
            .map_err(|_| WError::Corrupt)?;
        decoded[i] = Some(Superblock::decode(&raw[i]).map_err(|_| WError::Corrupt)?);
    }
    let total = decoded[0].as_ref().ok_or(WError::Corrupt)?.total_blocks;
    if total < ffs2_core::superblock::MIN_TOTAL_BLOCKS || total > dev.block_count() {
        return Err(WError::Corrupt);
    }
    let backup_lba = total - PRIMARY_SLOTS;
    for i in 0..PRIMARY_SLOTS as usize {
        let idx = PRIMARY_SLOTS as usize + i;
        let lba = backup_lba + i as u64;
        dev.read_block(lba, &mut raw[idx])
            .map_err(|_| WError::Corrupt)?;
        decoded[idx] = Some(Superblock::decode(&raw[idx]).map_err(|_| WError::Corrupt)?);
    }
    let _ = slot_lba;

    for i in 0..PRIMARY_SLOTS as usize {
        if raw[i] != raw[i + PRIMARY_SLOTS as usize] {
            return Err(WError::Corrupt);
        }
    }
    let first = decoded[0].as_ref().ok_or(WError::Corrupt)?;
    for (i, sb) in decoded.iter().enumerate() {
        let sb = sb.as_ref().ok_or(WError::Corrupt)?;
        if identity(sb) != identity(first) {
            return Err(WError::Corrupt);
        }
        sb.ensure_supported().map_err(|_| WError::Unsupported)?;
        if sb.requires_unknown_ro() {
            return Err(WError::Unsupported);
        }
        sb.validate_geometry(dev.block_count())
            .map_err(|_| WError::Corrupt)?;
        if sb.flags & FLAG_ERROR != 0 {
            return Err(WError::Corrupt);
        }
        if sb.flags & FLAG_READ_ONLY != 0 {
            return Err(WError::ReadOnly);
        }
        if sb.flags & FLAG_CLEAN == 0 {
            return Err(WError::Corrupt);
        }
        if sb.root_tree < LOW_RESERVED_BLOCKS
            || sb.root_tree >= sb.total_blocks - BACKUP_RESERVE_BLOCKS
        {
            return Err(WError::Corrupt);
        }
        if sb.generation < sb.oldest_live_gen {
            return Err(WError::Corrupt);
        }
        let _ = i;
    }
    let mut best = *first;
    for sb in decoded.iter().flatten() {
        if sb.sequence > best.sequence {
            best = *sb;
        }
    }
    Ok(best)
}

/// Publish a committed generation: write `sequence % 4` and its backup.
/// The caller has already flushed all data and metadata.
pub fn commit_superblock<D: BlockDevice>(dev: &mut D, sb: &Superblock) -> WResult<usize> {
    let slot = (sb.sequence % PRIMARY_SLOTS) as usize;
    let mut buf: Block = [0u8; BLOCK_SIZE];
    sb.encode(&mut buf);

    write_block(dev, slot as u64, &buf).map_err(|_| WError::Io)?;
    crash_point(CrashStage::PostSbPrimary, sb.generation, sb.sequence);
    let backup = sb.backup_slot_lba(slot as u64).map_err(|_| WError::Corrupt)?;
    write_block(dev, backup, &buf).map_err(|_| WError::Io)?;
    dev.flush().map_err(|_| WError::Io)?;
    crash_point(CrashStage::PostSb, sb.generation, sb.sequence);
    Ok(slot)
}
