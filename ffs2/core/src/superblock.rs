//! Superblock slot encoding, decoding and geometry validation.
//!
//! Four primary 4 KiB slots live at blocks 0..3. Four backup slots live at
//! `backup_lba .. backup_lba + 4`, where `backup_lba = total_blocks - 4`, inside
//! the reserved final 1 MiB of the volume.

use crate::block::{Block, BLOCK_SIZE};
use crate::crc::{crc32c, CRC32C_SEED};
use crate::error::{Error, Result};
use crate::le::{get_u32, get_u64, put_u32, put_u64};
use crate::uuid::Uuid;

pub const MAGIC: [u8; 8] = *b"FFS2\r\n\0\0";
pub const VERSION: u32 = 2;
pub const SUPERBLOCK_SIZE: usize = BLOCK_SIZE;
pub const PRIMARY_SLOTS: u64 = 4;
pub const BACKUP_RESERVE_BLOCKS: u64 = 256; // final 1 MiB
pub const MIN_TOTAL_BLOCKS: u64 = 8 * 256; // 8 MiB
pub const LOW_RESERVED_BLOCKS: u64 = 8; // slots + four reserved blocks

pub const FEATURE_INCOMPAT_REFCOUNT_TREE: u64 = 1 << 0;
pub const FEATURE_INCOMPAT_CHECKSUM_TREE: u64 = 1 << 1;
pub const FEATURE_INCOMPAT_SUPPORTED: u64 =
    FEATURE_INCOMPAT_REFCOUNT_TREE | FEATURE_INCOMPAT_CHECKSUM_TREE;
pub const FEATURE_INCOMPAT_REQUIRED: u64 =
    FEATURE_INCOMPAT_REFCOUNT_TREE | FEATURE_INCOMPAT_CHECKSUM_TREE;
pub const FEATURE_COMPAT_SUPPORTED: u64 = 0;
pub const FEATURE_RO_SUPPORTED: u64 = 0;

pub const FLAG_CLEAN: u32 = 1 << 0;
pub const FLAG_ERROR: u32 = 1 << 1;
pub const FLAG_READ_ONLY: u32 = 1 << 2;
pub const FLAG_KNOWN: u32 = FLAG_CLEAN | FLAG_ERROR | FLAG_READ_ONLY;

pub const OFF_MAGIC: usize = 0;
pub const OFF_VERSION: usize = 8;
pub const OFF_BLOCK_SIZE: usize = 12;
pub const OFF_TOTAL_BLOCKS: usize = 16;
pub const OFF_UUID: usize = 24;
pub const OFF_LABEL: usize = 40;
pub const OFF_FEATURES_COMPAT: usize = 104;
pub const OFF_FEATURES_RO: usize = 112;
pub const OFF_FEATURES_INCOMPAT: usize = 120;
pub const OFF_GENERATION: usize = 128;
pub const OFF_SEQUENCE: usize = 136;
pub const OFF_OLDEST_LIVE_GEN: usize = 144;
pub const OFF_ROOT_TREE: usize = 152;
pub const OFF_BACKUP_LBA: usize = 160;
pub const OFF_CHECKSUM_SEED: usize = 168;
pub const OFF_FLAGS: usize = 172;
pub const OFF_CHECKSUM: usize = 176;
pub const OFF_RESERVED: usize = 180;

pub const LABEL_LEN: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Superblock {
    pub version: u32,
    pub block_size: u32,
    pub total_blocks: u64,
    pub uuid: Uuid,
    pub label: [u8; LABEL_LEN],
    pub features_compat: u64,
    pub features_ro: u64,
    pub features_incompat: u64,
    pub generation: u64,
    pub sequence: u64,
    pub oldest_live_gen: u64,
    pub root_tree: u64,
    pub backup_lba: u64,
    pub checksum_seed: u32,
    pub flags: u32,
}

impl Superblock {
    pub fn new(
        total_blocks: u64,
        uuid: Uuid,
        label: [u8; LABEL_LEN],
        generation: u64,
        sequence: u64,
        root_tree: u64,
    ) -> Self {
        Self {
            version: VERSION,
            block_size: BLOCK_SIZE as u32,
            total_blocks,
            uuid,
            label,
            features_compat: 0,
            features_ro: 0,
            features_incompat: FEATURE_INCOMPAT_REQUIRED,
            generation,
            sequence,
            oldest_live_gen: generation,
            root_tree,
            backup_lba: total_blocks.saturating_sub(PRIMARY_SLOTS),
            checksum_seed: u32::from_le_bytes([uuid.0[0], uuid.0[1], uuid.0[2], uuid.0[3]]),
            flags: FLAG_CLEAN,
        }
    }

    pub fn encode(&self, out: &mut Block) {
        for b in out.iter_mut() {
            *b = 0;
        }
        out[OFF_MAGIC..OFF_MAGIC + 8].copy_from_slice(&MAGIC);
        put_u32(out, OFF_VERSION, self.version);
        put_u32(out, OFF_BLOCK_SIZE, self.block_size);
        put_u64(out, OFF_TOTAL_BLOCKS, self.total_blocks);
        out[OFF_UUID..OFF_UUID + 16].copy_from_slice(&self.uuid.0);
        out[OFF_LABEL..OFF_LABEL + LABEL_LEN].copy_from_slice(&self.label);
        put_u64(out, OFF_FEATURES_COMPAT, self.features_compat);
        put_u64(out, OFF_FEATURES_RO, self.features_ro);
        put_u64(out, OFF_FEATURES_INCOMPAT, self.features_incompat);
        put_u64(out, OFF_GENERATION, self.generation);
        put_u64(out, OFF_SEQUENCE, self.sequence);
        put_u64(out, OFF_OLDEST_LIVE_GEN, self.oldest_live_gen);
        put_u64(out, OFF_ROOT_TREE, self.root_tree);
        put_u64(out, OFF_BACKUP_LBA, self.backup_lba);
        put_u32(out, OFF_CHECKSUM_SEED, self.checksum_seed);
        put_u32(out, OFF_FLAGS, self.flags);
        put_u32(out, OFF_CHECKSUM, 0);
        let crc = crc32c(&out[..]);
        put_u32(out, OFF_CHECKSUM, crc);
    }

    /// Structural validation, CRC, and geometry checks that do not depend on
    /// the actual device size. Feature support is checked separately by
    /// [`Superblock::ensure_supported`] so fsck can report every slot.
    pub fn decode(buf: &Block) -> Result<Superblock> {
        if buf[OFF_MAGIC..OFF_MAGIC + 8] != MAGIC {
            return Err(Error::BadMagic { what: "superblock" });
        }
        let version = get_u32(buf, OFF_VERSION);
        if version != VERSION {
            return Err(Error::BadVersion(version));
        }
        let block_size = get_u32(buf, OFF_BLOCK_SIZE);
        if block_size != BLOCK_SIZE as u32 {
            return Err(Error::Corrupt("superblock block_size is not 4096"));
        }
        let stored = get_u32(buf, OFF_CHECKSUM);
        let mut tmp = *buf;
        tmp[OFF_CHECKSUM..OFF_CHECKSUM + 4].fill(0);
        let computed = crc32c(&tmp);
        if stored != computed {
            return Err(Error::BadCrc {
                what: "superblock",
                stored,
                computed,
            });
        }
        if buf[OFF_RESERVED..].iter().any(|&b| b != 0) {
            return Err(Error::Corrupt("superblock reserved bytes are not zero"));
        }
        let flags = get_u32(buf, OFF_FLAGS);
        if flags & !FLAG_KNOWN != 0 {
            return Err(Error::Corrupt("superblock has unknown flag bits"));
        }
        let total_blocks = get_u64(buf, OFF_TOTAL_BLOCKS);
        let backup_lba = get_u64(buf, OFF_BACKUP_LBA);
        if total_blocks < MIN_TOTAL_BLOCKS {
            return Err(Error::Corrupt("superblock total_blocks is below the 8 MiB minimum"));
        }
        if backup_lba != total_blocks - PRIMARY_SLOTS {
            return Err(Error::Corrupt("superblock backup_lba does not equal total_blocks - 4"));
        }
        if backup_lba < BACKUP_RESERVE_BLOCKS {
            return Err(Error::Corrupt("superblock backup ring overlaps the low metadata area"));
        }
        let root_tree = get_u64(buf, OFF_ROOT_TREE);
        if root_tree < LOW_RESERVED_BLOCKS || root_tree >= total_blocks - BACKUP_RESERVE_BLOCKS {
            return Err(Error::OutOfRange {
                what: "superblock root_tree block",
                value: root_tree,
                limit: total_blocks - BACKUP_RESERVE_BLOCKS,
            });
        }
        let generation = get_u64(buf, OFF_GENERATION);
        let oldest = get_u64(buf, OFF_OLDEST_LIVE_GEN);
        if generation == 0 {
            return Err(Error::Corrupt("superblock generation is zero"));
        }
        if oldest > generation {
            return Err(Error::Corrupt("superblock oldest_live_gen exceeds generation"));
        }
        let mut label = [0u8; LABEL_LEN];
        label.copy_from_slice(&buf[OFF_LABEL..OFF_LABEL + LABEL_LEN]);
        if let Some(nul) = label.iter().position(|&b| b == 0) {
            if label[nul..].iter().any(|&b| b != 0) {
                return Err(Error::Corrupt("superblock label is not NUL-padded"));
            }
        }
        let mut uuid = [0u8; 16];
        uuid.copy_from_slice(&buf[OFF_UUID..OFF_UUID + 16]);
        Ok(Superblock {
            version,
            block_size,
            total_blocks,
            uuid: Uuid(uuid),
            label,
            features_compat: get_u64(buf, OFF_FEATURES_COMPAT),
            features_ro: get_u64(buf, OFF_FEATURES_RO),
            features_incompat: get_u64(buf, OFF_FEATURES_INCOMPAT),
            generation,
            sequence: get_u64(buf, OFF_SEQUENCE),
            oldest_live_gen: oldest,
            root_tree,
            backup_lba,
            checksum_seed: get_u32(buf, OFF_CHECKSUM_SEED),
            flags,
        })
    }

    /// Refuse a volume whose incompatible feature set is not understood, or
    /// whose required features are missing. Unknown compatible bits are ignored;
    /// unknown read-only bits mean the caller must mount read-only.
    pub fn ensure_supported(&self) -> Result<()> {
        let unknown = self.features_incompat & !FEATURE_INCOMPAT_SUPPORTED;
        if unknown != 0 {
            return Err(Error::UnsupportedIncompat(unknown));
        }
        if self.features_incompat & FEATURE_INCOMPAT_REQUIRED != FEATURE_INCOMPAT_REQUIRED {
            return Err(Error::Corrupt(
                "required incompatible features (refcount + checksum trees) are absent",
            ));
        }
        Ok(())
    }

    pub fn requires_unknown_ro(&self) -> bool {
        self.features_ro & !FEATURE_RO_SUPPORTED != 0
    }

    pub fn label_str(&self) -> Result<&str> {
        let end = self.label.iter().position(|&b| b == 0).unwrap_or(LABEL_LEN);
        core::str::from_utf8(&self.label[..end])
            .map_err(|_| Error::Corrupt("superblock label is not valid UTF-8"))
    }

    pub fn validate_geometry(&self, device_blocks: u64) -> Result<()> {
        if device_blocks < self.total_blocks {
            return Err(Error::OutOfRange {
                what: "volume total_blocks",
                value: self.total_blocks,
                limit: device_blocks,
            });
        }
        self.root_tree
            .checked_mul(BLOCK_SIZE as u64)
            .ok_or(Error::Corrupt("superblock root_tree overflows"))?;
        Ok(())
    }

    pub fn backup_slot_lba(&self, slot: u64) -> Result<u64> {
        if slot >= PRIMARY_SLOTS {
            return Err(Error::InvalidArgument("superblock slot index"));
        }
        Ok(self.backup_lba + slot)
    }

    pub fn clean(&self) -> bool {
        self.flags & FLAG_CLEAN != 0
    }
}

pub fn make_label(text: &str) -> Result<[u8; LABEL_LEN]> {
    let bytes = text.as_bytes();
    if bytes.len() > LABEL_LEN - 1 {
        return Err(Error::InvalidArgument("label longer than 63 bytes"));
    }
    if bytes.contains(&0) {
        return Err(Error::InvalidArgument("label contains NUL"));
    }
    let mut out = [0u8; LABEL_LEN];
    out[..bytes.len()].copy_from_slice(bytes);
    Ok(out)
}

/// Fixed-seed CRC of a superblock slot as it would be stored (checksum field
/// zeroed). Useful to host probes; `decode` uses the same rule.
pub fn slot_crc(buf: &Block) -> u32 {
    let mut tmp = *buf;
    tmp[OFF_CHECKSUM..OFF_CHECKSUM + 4].fill(0);
    crc32c(&tmp)
}

/// Read the stored CRC field even when the slot is otherwise invalid.
pub fn stored_crc(buf: &Block) -> u32 {
    crate::le::get_u32(buf, OFF_CHECKSUM)
}

pub const _CRC_SEED: u32 = CRC32C_SEED;
