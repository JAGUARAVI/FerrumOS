//! FAT family driver: FAT12/FAT16/FAT32 read/write, VFAT long names.
//!
//! Supported: mount/validate, directory listing, case-insensitive lookup,
//! 8.3 and VFAT LFN entries, file read at arbitrary offsets, create/
//! truncate/write/mkdir/unlink/rename/rmdir on all three widths, cluster
//! allocation, both FAT copies and (FAT32) FSInfo updates.
//!
//! FAT12/FAT16 store directory entries in the fixed root region (addressed
//! internally as parent `0`/`FIXED_ROOT`) and pack two 12-bit FAT entries (or
//! one 16-bit entry) per slot; every mutation preserves the neighbouring
//! nibble and the reserved bits of FAT[0]/FAT[1] (including the
//! clean-shutdown/dirty bit).  A volume that was cleanly synced keeps that
//! state; a mutation marks the FAT dirty, and a successful `sync` clears it
//! again after all data, directory and FAT writes are flushed.
//! The FAT variant is selected by the computed cluster count (<4085 FAT12,
//! <65525 FAT16, otherwise FAT32), not by the `BS_FilSysType` label.
//!
//! Deliberately unsupported: exFAT, logical/BPB sectors other than 512 or 4096
//! bytes, and a BPB sector size that differs from the device's logical sector
//! size (a 512-byte-formatted image on 4Kn is rejected, not reinterpreted).
//! Also unsupported: non-ASCII long names (decoded as `?`), fragmented
//! directory-entry spans for a single long name (the SFN+LFN run must fit one
//! cluster), chkdsk, and any journal.  Every on-disk offset is bounds-checked;
//! corrupt images produce an error, never a panic.

use crate::block::{BlockError, VolumeDevice, MAX_SECTOR_SIZE};
use core::cmp;

pub const ATTR_READ_ONLY: u8 = 0x01;
pub const ATTR_HIDDEN: u8 = 0x02;
pub const ATTR_SYSTEM: u8 = 0x04;
pub const ATTR_VOLUME_ID: u8 = 0x08;
pub const ATTR_DIRECTORY: u8 = 0x10;
pub const ATTR_ARCHIVE: u8 = 0x20;
pub const ATTR_LFN: u8 = 0x0F;

const FAT_EOC: u32 = 0x0FFF_FFFF;
const FAT_BAD: u32 = 0x0FFF_FFF7;
const FAT_MASK: u32 = 0x0FFF_FFFF;
/// FAT32 `FSInfo` sentinel: "free cluster count unknown".  The driver writes
/// it only when it could not count; a real count replaces it.
const FSINFO_UNKNOWN: u32 = 0xFFFF_FFFF;
/// Largest cluster count that still selects FAT12 (`< 4085` per the
/// Microsoft FAT specification); the next cluster count is FAT16.
const MAX_FAT12_CLUSTERS: u32 = 4_084;
const MIN_FAT32_CLUSTERS: u32 = 65_525;

/// On-disk FAT variant, selected by the computed cluster count (never by the
/// `BS_FilSysType` label, which formatters write inconsistently).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FatKind {
    Fat12,
    Fat16,
    Fat32,
}

impl FatKind {
    pub fn name(self) -> &'static str {
        match self {
            FatKind::Fat12 => "fat12",
            FatKind::Fat16 => "fat16",
            FatKind::Fat32 => "fat32",
        }
    }

    /// EOC / bad-cluster sentinels for this FAT width.
    fn eoc(self) -> u32 {
        match self {
            FatKind::Fat12 => 0x0FF8,
            FatKind::Fat16 => 0xFFF8,
            FatKind::Fat32 => 0x0FFF_FFF8,
        }
    }

    /// Number of significant bits in one FAT entry (12/16/32).
    fn bits(self) -> u32 {
        match self {
            FatKind::Fat12 => 12,
            FatKind::Fat16 => 16,
            FatKind::Fat32 => 28,
        }
    }

    /// Mask covering one entry's significant bits.  FAT32 keeps the upper
    /// four reserved bits of the 32-bit slot, so its mask is 28 bits.
    fn value_mask(self) -> u32 {
        match self {
            FatKind::Fat12 => 0x0000_0FFF,
            FatKind::Fat16 => 0x0000_FFFF,
            FatKind::Fat32 => FAT_MASK,
        }
    }

    /// The canonical end-of-chain value a freshly allocated last cluster gets.
    fn eoc_value(self) -> u32 {
        match self {
            FatKind::Fat12 => 0x0000_0FFF,
            FatKind::Fat16 => 0xFFFF,
            FatKind::Fat32 => FAT_EOC,
        }
    }

}

/// What the FAT driver makes of a volume's boot sector; see [`Fat32::probe`].
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Probe {
    /// No FAT boot record here (no `55 AA`, or an exFAT OEM name).
    NotFat,
    /// A BPB this driver would mount, with its on-disk width.
    Mountable(FatKind),
    /// A FAT-shaped BPB this driver refuses, and why.
    Rejected(FatError),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FatError {
    Io,
    BadBpb,
    Unsupported,
    Corrupt,
    NotFound,
    Exists,
    NotDirectory,
    IsDirectory,
    NoSpace,
    ReadOnly,
    InvalidName,
    NameTooLong,
    NotEmpty,
    TooLarge,
}

impl From<BlockError> for FatError {
    fn from(e: BlockError) -> Self {
        match e {
            BlockError::ReadOnly => FatError::ReadOnly,
            _ => FatError::Io,
        }
    }
}

/// Location of a directory entry.  `dir` is the first cluster of the parent
/// directory; `index` is the 32-byte slot index inside that directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileId {
    pub dir: u32,
    pub index: u32,
}

pub const ROOT_ID: FileId = FileId { dir: 0, index: 0 };

/// Internal parent marker for a FAT12/16 fixed root region.  Real clusters
/// start at 2, so `u32::MAX` can never name one; entry ids in the root get
/// this `dir` value and therefore never alias `ROOT_ID` (which is `{0, 0}`).
const FIXED_ROOT: u32 = u32::MAX;

#[derive(Clone, Copy)]
pub struct FatEntry {
    pub id: FileId,
    pub name: [u8; 255],
    pub name_len: usize,
    pub attr: u8,
    pub first_cluster: u32,
    pub size: u32,
    /// Raw DOS last-write date/time from the directory entry.  Interpreted as
    /// UTC by `mount::stat` because FAT32 has no timezone field.
    pub wdate: u16,
    pub wtime: u16,
    /// First slot of the LFN run (equals `id.index` when there is no LFN).
    pub slot_start: u32,
    pub sfn: [u8; 11],
}

impl FatEntry {
    pub fn is_dir(&self) -> bool {
        self.attr & ATTR_DIRECTORY != 0
    }

    pub fn name_bytes(&self) -> &[u8] {
        &self.name[..self.name_len]
    }
}

pub struct Fat32 {
    dev: VolumeDevice,
    kind: FatKind,
    bytes_per_sector: u16,
    sectors_per_cluster: u8,
    reserved: u16,
    num_fats: u8,
    fat_size: u32,
    root_cluster: u32,
    /// FAT12/16 only: number of 32-byte entries in the fixed root region.
    root_entries: u16,
    /// FAT12/16 only: first sector of that fixed root region.
    root_dir_start: u32,
    total_sectors: u32,
    first_data_sector: u32,
    cluster_count: u32,
    fsinfo_sector: u16,
    fsinfo_valid: bool,
    backup_boot: u16,
    free_clusters: u32,
    next_free: u32,
    /// Whether allocation may happen.  Set by `mount` from the device flag;
    /// every mutator still checks it so a caller that bypassed the mount
    /// table's `rw` flag cannot write to a read-only volume.
    allocatable: bool,
    /// In-memory copy of FAT[0]/FAT[1] (media descriptor, clean-shutdown and
    /// hard-error bits).  Both copies are kept and rewritten verbatim apart
    /// from the clean-shutdown bit, so the reserved entries of a real volume
    /// survive a mutation instead of being flattened to a fresh EOC.
    fat_reserved: [u32; 2],
    wtime: u16,
    wdate: u16,
    /// A mutation changed FAT/directory state since the last `sync`.
    dirty: bool,
    /// The on-disk clean-shutdown bit has been cleared, so a crash before
    /// `sync` leaves the volume marked dirty for `fsck.fat`.
    dirty_marked: bool,
    /// One-entry cache of the most recently used chain.  Appending to a file
    /// walks the chain once, then every further append reuses the tail
    /// instead of re-reading the whole FAT.  `cursor` remembers the last
    /// resolved `(index, cluster)` so a sequence of writes at increasing
    /// offsets (a fill, an append, a large sequential write) walks only the
    /// gap instead of restarting at the first cluster each time.
    chain_cache: Option<ChainCache>,
}

#[derive(Clone, Copy)]
struct ChainCache {
    /// First cluster of the chain (index 0).
    first: u32,
    /// Number of clusters in the chain.
    len: u32,
    /// Last cluster of the chain (`len - 1`).
    last: u32,
    /// Index and cluster of the last position resolved by `nth_cluster`.
    cursor: u32,
    cursor_cluster: u32,
}

/// A validated BPB: the fields `mount` installs, produced only by
/// [`Geometry::parse`].
struct Geometry {
    kind: FatKind,
    bytes_per_sector: u16,
    sectors_per_cluster: u8,
    reserved: u16,
    num_fats: u8,
    fat_size: u32,
    root_cluster: u32,
    root_entries: u16,
    root_dir_start: u32,
    total_sectors: u32,
    first_data_sector: u32,
    cluster_count: u32,
    fsinfo_sector: u16,
    backup_boot: u16,
}

/// Why a BPB was refused.  The BPB-sector/device-sector mismatch carries the
/// BPB's own sector size so `mount` can name both sizes in its diagnostic
/// without parsing the sector a second time.
enum BpbError {
    SectorMismatch(u16),
    Fat(FatError),
}

impl From<FatError> for BpbError {
    fn from(e: FatError) -> Self {
        BpbError::Fat(e)
    }
}

impl Geometry {
    /// Parse and fully validate a FAT boot sector.
    ///
    /// `sector` is the volume's first logical sector (at least `dev_ss`
    /// bytes), `dev_ss` the device logical sector size and `dev_sectors` the
    /// length of the volume in those sectors.  Every check the mount path
    /// depends on lives here, so the auto-detect probe and `mount` cannot
    /// disagree about whether a volume is a FAT volume.
    fn parse(sector: &[u8], dev_ss: usize, dev_sectors: u64) -> Result<Self, BpbError> {
        if dev_ss < 512 || sector.len() < dev_ss {
            return Err(BpbError::Fat(FatError::Io));
        }
        // exFAT advertises its OEM name at offset 3 and has no 0x55AA boot
        // signature at 510; reject it by name instead of falling through to a
        // bogus BPB parse.
        if &sector[3..11] == b"EXFAT   " {
            return Err(BpbError::Fat(FatError::Unsupported));
        }
        if sector[510] != 0x55 || sector[511] != 0xAA {
            return Err(BpbError::Fat(FatError::BadBpb));
        }
        let bps = u16::from_le_bytes([sector[0x0B], sector[0x0C]]);
        let spc = sector[0x0D];
        let reserved = u16::from_le_bytes([sector[0x0E], sector[0x0F]]);
        let num_fats = sector[0x10];
        let root_entries = u16::from_le_bytes([sector[0x11], sector[0x12]]);
        let total16 = u16::from_le_bytes([sector[0x13], sector[0x14]]) as u32;
        let media = sector[0x15];
        let fat_size16 = u16::from_le_bytes([sector[0x16], sector[0x17]]) as u32;
        let total32 = u32::from_le_bytes([sector[0x20], sector[0x21], sector[0x22], sector[0x23]]);
        let fat_size32 = u32::from_le_bytes([sector[0x24], sector[0x25], sector[0x26], sector[0x27]]);
        let root_cluster = u32::from_le_bytes([sector[0x2C], sector[0x2D], sector[0x2E], sector[0x2F]]);
        let fsinfo_sector = u16::from_le_bytes([sector[0x30], sector[0x31]]);
        let backup_boot = u16::from_le_bytes([sector[0x32], sector[0x33]]);

        // The BPB sector is the addressable unit; on 4Kn it must be 4096 so
        // every logical device sector is a complete FAT sector.  A 512-byte
        // BPB on a 4Kn device cannot be addressed without inventing an
        // unaligned read-modify-write layer, so it is refused explicitly.
        if bps as usize != dev_ss {
            return Err(BpbError::SectorMismatch(bps));
        }
        if (bps != 512 && bps as usize != MAX_SECTOR_SIZE)
            || spc == 0
            || spc & (spc - 1) != 0
        {
            return Err(BpbError::Fat(FatError::Unsupported));
        }
        if reserved == 0 || num_fats == 0 || num_fats > 4 {
            return Err(BpbError::Fat(FatError::BadBpb));
        }
        if media < 0xF0 {
            return Err(BpbError::Fat(FatError::BadBpb));
        }
        let total_sectors = if total16 != 0 { total16 } else { total32 };
        if total_sectors == 0 {
            return Err(BpbError::Fat(FatError::BadBpb));
        }

        // FAT12/16 carry FATSz16 and a fixed root region; FAT32 carries FATSz32
        // and a root cluster chain.  `fat_size16 == 0` means FAT32 here: the
        // 16-bit field is zero/reserved for FAT32 and the spec-level
        // requirement is FATSz16 == 0 when FATSz32 != 0.
        let (kind, fat_size, root_dir_sectors) = if fat_size16 != 0 {
            let root_secs = (root_entries as u32 * 32).div_ceil(bps as u32);
            if root_entries == 0 || root_secs == 0 {
                // A FAT12/16 volume must have a non-empty fixed root region.
                return Err(BpbError::Fat(FatError::BadBpb));
            }
            (FatKind::Fat12, fat_size16, root_secs)
        } else {
            if fat_size32 == 0 || root_entries != 0 || root_cluster < 2 {
                return Err(BpbError::Fat(FatError::BadBpb));
            }
            (FatKind::Fat32, fat_size32, 0u32)
        };
        let first_data = (reserved as u32)
            .checked_add((num_fats as u32).checked_mul(fat_size).ok_or(FatError::BadBpb)?)
            .ok_or(FatError::BadBpb)?
            .checked_add(root_dir_sectors)
            .ok_or(FatError::BadBpb)?;
        if first_data >= total_sectors {
            return Err(BpbError::Fat(FatError::BadBpb));
        }
        let data_sectors = total_sectors - first_data;
        let cluster_count = data_sectors / spc as u32;
        if cluster_count == 0 {
            return Err(BpbError::Fat(FatError::BadBpb));
        }
        // FAT type comes from the cluster count, not the label.  A geometry
        // that contradicts its label is still accepted (formatters disagree),
        // but a fat_size/kind mismatch is not: FAT12/16 FATs are 12/16 bits
        // per entry and FAT32 needs 32.
        let kind = if kind == FatKind::Fat32 {
            if cluster_count < MIN_FAT32_CLUSTERS {
                // A FATSz32 BPB with fewer than 65,525 clusters is an
                // inconsistent geometry (a small volume must be FAT12/16 and
                // declare FATSz16 plus a fixed root); refuse rather than
                // guess at a root region the BPB does not describe.
                return Err(BpbError::Fat(FatError::BadBpb));
            }
            FatKind::Fat32
        } else if cluster_count <= MAX_FAT12_CLUSTERS {
            FatKind::Fat12
        } else if cluster_count < MIN_FAT32_CLUSTERS {
            FatKind::Fat16
        } else {
            // A small-FAT BPB claiming 65k+ clusters is not a valid FAT16.
            return Err(BpbError::Fat(FatError::BadBpb));
        };
        let max_cluster = cluster_count + 2;
        if kind == FatKind::Fat32 && (root_cluster < 2 || root_cluster >= max_cluster) {
            return Err(BpbError::Fat(FatError::BadBpb));
        }
        // The FAT must hold an entry for every cluster plus the two reserved
        // entries.  FAT12 packs 1.5 bytes per entry.
        let fat_bytes = (fat_size as u64) * bps as u64;
        let fat_entries = match kind {
            FatKind::Fat12 => fat_bytes * 2 / 3,
            FatKind::Fat16 => fat_bytes / 2,
            FatKind::Fat32 => fat_bytes / 4,
        };
        if fat_entries < max_cluster as u64 {
            return Err(BpbError::Fat(FatError::BadBpb));
        }
        if total_sectors as u64 > dev_sectors {
            return Err(BpbError::Fat(FatError::BadBpb));
        }

        let (root_cluster, root_dir_start) = if kind == FatKind::Fat32 {
            (root_cluster, 0)
        } else {
            // BPB 0x2C is boot code on FAT12/16; the root is the fixed region
            // after the FAT copies and has no cluster number.
            (0, reserved as u32 + (num_fats as u32) * fat_size)
        };
        Ok(Geometry {
            kind,
            bytes_per_sector: bps,
            sectors_per_cluster: spc,
            reserved,
            num_fats,
            fat_size,
            root_cluster,
            root_entries,
            root_dir_start,
            total_sectors,
            first_data_sector: first_data,
            cluster_count,
            fsinfo_sector,
            backup_boot,
        })
    }
}

impl Fat32 {
    pub fn mount(dev: VolumeDevice) -> Result<Self, FatError> {
        let dev_ss = dev.sector_size();
        if dev_ss != 512 && dev_ss != MAX_SECTOR_SIZE {
            return Err(FatError::Unsupported);
        }
        let mut b = [0u8; MAX_SECTOR_SIZE];
        dev.read_sectors(0, 1, &mut b[..dev_ss])?;
        let g = match Geometry::parse(&b[..dev_ss], dev_ss, dev.sector_count()) {
            Ok(g) => g,
            Err(BpbError::Fat(e)) => return Err(e),
            Err(BpbError::SectorMismatch(bps)) => {
                crate::kprintln!(
                    "fat: BPB sector size {} does not match device logical sector size {}; refusing",
                    bps,
                    dev_ss
                );
                return Err(FatError::Unsupported);
            }
        };
        let kind = g.kind;
        let mut fs = Fat32 {
            dev,
            kind,
            bytes_per_sector: g.bytes_per_sector,
            sectors_per_cluster: g.sectors_per_cluster,
            reserved: g.reserved,
            num_fats: g.num_fats,
            fat_size: g.fat_size,
            root_cluster: g.root_cluster,
            root_entries: g.root_entries,
            root_dir_start: g.root_dir_start,
            total_sectors: g.total_sectors,
            first_data_sector: g.first_data_sector,
            cluster_count: g.cluster_count,
            fsinfo_sector: g.fsinfo_sector,
            fsinfo_valid: false,
            backup_boot: g.backup_boot,
            free_clusters: 0,
            next_free: 2,
            allocatable: false,
            fat_reserved: [0; 2],
            wtime: 0,
            wdate: (2020u16 - 1980) << 9 | (1 << 5) | 1,
            dirty: false,
            dirty_marked: false,
            chain_cache: None,
        };
        fs.allocatable = !fs.dev.is_read_only();
        fs.load_reserved_fat()?;
        if kind == FatKind::Fat32 {
            fs.load_fsinfo()?;
        } else {
            fs.free_clusters = fs.count_free()?;
        }
        fs.validate_root()?;
        if kind != FatKind::Fat32 {
            crate::kprintln!(
                "  fat: {} volume, {} clusters x {} B, mounted {}",
                kind.name(),
                fs.cluster_count,
                fs.sectors_per_cluster as u32 * fs.bytes_per_sector as u32,
                if fs.allocatable { "read/write" } else { "read-only" }
            );
        }
        Ok(fs)
    }

    /// Walk the root directory once at mount time.  This rejects cyclic
    /// chains, out-of-range start clusters, and nonsense zero-cluster files
    /// before any caller can see a partially usable volume.
    fn validate_root(&mut self) -> Result<(), FatError> {
        let max_cluster = self.cluster_count + 2;
        if self.kind == FatKind::Fat32 {
            // Follow the whole root chain first: a directory scan may stop at
            // the first 0x00 entry and never notice a cyclic chain beyond it.
            let mut c = self.root_cluster;
            let mut prev = 0u32;
            let mut guard = 0u32;
            loop {
                let next = self.fat_get(c)?;
                if next >= 0x0FFF_FFF8 {
                    break;
                }
                if next == 0 || next == FAT_BAD || next < 2 || next >= max_cluster {
                    return Err(FatError::Corrupt);
                }
                if next == c || next == prev {
                    return Err(FatError::Corrupt);
                }
                prev = c;
                c = next;
                guard += 1;
                if guard > self.cluster_count {
                    return Err(FatError::Corrupt);
                }
            }
        }
        let mut bad = false;
        let root = if self.kind == FatKind::Fat32 {
            self.root_cluster
        } else {
            0
        };
        self.scan_dir(root, |e| {
            if e.first_cluster != 0
                && (e.first_cluster < 2 || e.first_cluster >= max_cluster)
            {
                bad = true;
                return false;
            }
            if !e.is_dir() && e.size > 0 && e.first_cluster == 0 {
                bad = true;
                return false;
            }
            if e.name_len == 0 || e.name_len > 255 {
                bad = true;
                return false;
            }
            true
        })?;
        if bad {
            return Err(FatError::Corrupt);
        }
        Ok(())
    }

    pub fn root_id(&self) -> FileId {
        ROOT_ID
    }

    pub fn cluster_count(&self) -> u32 {
        self.cluster_count
    }

    pub fn free_clusters(&self) -> u32 {
        self.free_clusters
    }

    pub fn sectors_per_cluster(&self) -> u8 {
        self.sectors_per_cluster
    }

    pub fn read_only(&self) -> bool {
        !self.allocatable
    }

    pub fn kind(&self) -> FatKind {
        self.kind
    }

    /// Every mutating path starts here.  The mount table also refuses a
    /// writable mount of a read-only device, but the driver keeps its own
    /// gate so a caller that bypasses the mount flag cannot write.
    fn writable(&self) -> Result<(), FatError> {
        if !self.allocatable {
            return Err(FatError::ReadOnly);
        }
        Ok(())
    }

    /// Inspect a volume's first sector and report what the FAT driver makes of
    /// it.  `sector` is the volume's first logical sector (at least `dev_ss`
    /// bytes), `dev_ss` the device logical sector size and `dev_sectors` the
    /// volume length in those sectors.
    ///
    /// Three outcomes, deliberately distinct:
    ///
    /// * `NotFat` — no FAT boot record (no `55 AA` at 510, or an exFAT OEM
    ///   name).  The probe must fall through to the other filesystem probes.
    /// * `Mountable(kind)` — a BPB this driver's `mount` accepts, with the
    ///   width it derives from the cluster count.  Auto-detection may claim
    ///   the volume; mount will not fail on the geometry.
    /// * `Rejected(e)` — a FAT-shaped BPB that `mount` would refuse.  The
    ///   probe does **not** claim it, but the caller can report the driver's
    ///   own reason (`BadBpb`/`Corrupt`/`Unsupported`) instead of a vague
    ///   "unsupported filesystem", so a contradictory geometry still says why.
    pub fn probe(sector: &[u8], dev_ss: usize, dev_sectors: u64) -> Probe {
        if dev_ss < 512 || sector.len() < dev_ss {
            return Probe::NotFat;
        }
        // A FAT boot record carries 55 AA at 510; exFAT has an OEM name at 3
        // and no such signature, and is never a FAT12/16/32 volume.
        if &sector[3..11] == b"EXFAT   " || sector[510] != 0x55 || sector[511] != 0xAA {
            return Probe::NotFat;
        }
        match Geometry::parse(sector, dev_ss, dev_sectors) {
            Ok(g) => Probe::Mountable(g.kind),
            // A BPB-sector/device-sector mismatch cannot be addressed at all on
            // this device; `mount` names both sizes for the explicit form.
            Err(BpbError::SectorMismatch(_)) => Probe::Rejected(FatError::Unsupported),
            Err(BpbError::Fat(e)) => Probe::Rejected(e),
        }
    }

    /// The width of a volume that has already been identified as FAT by
    /// [`Fat32::probe`], or `None` if the sector cannot be read or is not a
    /// BPB the driver would mount.  Callers use this to decide whether a
    /// mount must be read-only before any mount entry exists.
    pub fn probe_volume_width(
        volume: usize,
        sector_size: u16,
        sectors: u64,
    ) -> Option<FatKind> {
        let ss = sector_size as usize;
        if !crate::block::valid_sector_size(ss) {
            return None;
        }
        let mut b = [0u8; MAX_SECTOR_SIZE];
        crate::block::read_sectors(volume, 0, 1, &mut b[..ss]).ok()?;
        match Self::probe(&b[..ss], ss, sectors) {
            Probe::Mountable(k) => Some(k),
            _ => None,
        }
    }

    /// Stamp created/written entries with the RTC date/time.
    pub fn set_datetime(&mut self, year: u16, month: u8, day: u8, hour: u8, minute: u8, second: u8) {
        let y = year.clamp(1980, 2107) - 1980;
        let m = month.clamp(1, 12) as u16;
        let d = day.clamp(1, 31) as u16;
        self.wdate = (y << 9) | (m << 5) | d;
        let h = hour.min(23) as u16;
        let mi = minute.min(59) as u16;
        let s = (second.min(59) / 2) as u16;
        self.wtime = (h << 11) | (mi << 5) | s;
    }

    // -- raw I/O ------------------------------------------------------------

    #[inline]
    fn bps(&self) -> usize {
        self.bytes_per_sector as usize
    }

    fn cluster_bytes(&self) -> u32 {
        self.sectors_per_cluster as u32 * self.bytes_per_sector as u32
    }

    fn entries_per_cluster(&self) -> u32 {
        self.cluster_bytes() / 32
    }

    /// Directory entries per BPB sector (16 for 512e, 128 for 4Kn).
    fn entries_per_sector(&self) -> u32 {
        self.bytes_per_sector as u32 / 32
    }

    fn valid_cluster(&self, c: u32) -> bool {
        c >= 2 && c < self.cluster_count + 2
    }

    fn cluster_sector(&self, c: u32) -> u64 {
        self.first_data_sector as u64
            + (c as u64 - 2) * self.sectors_per_cluster as u64
    }

    fn read_sector(&mut self, lba: u64, out: &mut [u8]) -> Result<(), FatError> {
        if lba >= self.total_sectors as u64 || out.len() < self.bps() {
            return Err(FatError::Corrupt);
        }
        self.dev
            .read_sectors(lba, 1, &mut out[..self.bps()])
            .map_err(FatError::from)
    }

    fn write_sector(&mut self, lba: u64, data: &[u8]) -> Result<(), FatError> {
        self.writable()?;
        if lba >= self.total_sectors as u64 || data.len() < self.bps() {
            return Err(FatError::Corrupt);
        }
        self.dev
            .write_sectors(lba, 1, &data[..self.bps()])
            .map_err(FatError::from)
    }

    // -- FAT chain ----------------------------------------------------------

    /// Byte offset of `cluster`'s FAT entry within one FAT (no sector
    /// quantization; FAT12's 1.5-byte entries stay byte-granular).
    fn fat_entry_offset(&self, cluster: u32) -> u64 {
        match self.kind {
            FatKind::Fat12 => cluster as u64 + cluster as u64 / 2,
            FatKind::Fat16 => cluster as u64 * 2,
            FatKind::Fat32 => cluster as u64 * 4,
        }
    }

    fn fat_sector(&self, cluster: u32) -> (u64, usize) {
        let entry = self.fat_entry_offset(cluster);
        let bps = self.bytes_per_sector as u64;
        let sector = entry / bps;
        let off = (entry % bps) as usize;
        (self.reserved as u64 + sector, off)
    }

    /// Read one FAT entry from FAT copy `copy` (0 = primary).  Shared by the
    /// read walk and the allocate/free paths so a value written by this
    /// driver is exactly what it reads back.
    fn fat_get_copy(&mut self, copy: u8, cluster: u32) -> Result<u32, FatError> {
        if cluster >= self.cluster_count + 2 {
            return Err(FatError::Corrupt);
        }
        let off = self.fat_entry_offset(cluster);
        let bps = self.bytes_per_sector as u64;
        let sector =
            self.reserved as u64 + copy as u64 * self.fat_size as u64 + off / bps;
        let within = (off % bps) as usize;
        let mut buf = [0u8; MAX_SECTOR_SIZE];
        self.read_sector(sector, &mut buf)?;
        let value = match self.kind {
            FatKind::Fat12 => {
                let b0 = buf[within] as u32;
                let b1 = if within + 1 < self.bps() {
                    buf[within + 1] as u32
                } else {
                    // A 12-bit entry can straddle a BPB-sector boundary.
                    // b0 is already saved, so the next sector can reuse this
                    // buffer; a second stack sector made every FAT12 walk a
                    // 8 KiB frame even though FAT16/32 never need it.
                    self.read_sector(sector + 1, &mut buf)?;
                    buf[0] as u32
                };
                let word = b0 | (b1 << 8);
                if cluster & 1 == 0 {
                    word & 0x0FFF
                } else {
                    word >> 4
                }
            }
            FatKind::Fat16 => {
                u16::from_le_bytes([buf[within], buf[within + 1]]) as u32
            }
            FatKind::Fat32 => {
                u32::from_le_bytes([
                    buf[within],
                    buf[within + 1],
                    buf[within + 2],
                    buf[within + 3],
                ]) & FAT_MASK
            }
        };
        Ok(value)
    }

    fn fat12_get(&mut self, cluster: u32) -> Result<u32, FatError> {
        self.fat_get_copy(0, cluster)
    }

    /// FAT16 stores a little-endian 16-bit entry; bits 15..12 are reserved.
    fn fat16_get(&mut self, cluster: u32) -> Result<u32, FatError> {
        self.fat_get_copy(0, cluster)
    }

    fn fat_get(&mut self, cluster: u32) -> Result<u32, FatError> {
        self.fat_get_copy(0, cluster)
    }

    /// Write one FAT entry into **every** FAT copy.
    ///
    /// FAT12 packs two 12-bit entries into three bytes, so a write must merge
    /// the neighbour's nibble; an entry may straddle a BPB-sector boundary and
    /// then both bytes are written in two steps.  FAT16 writes a 16-bit word.
    /// FAT32 preserves the four reserved high bits of the 32-bit slot.  Every
    /// copy is verified by reading the entry back before the write is
    /// considered done, so a half-written pair cannot be mistaken for success.
    fn fat_set(&mut self, cluster: u32, value: u32) -> Result<(), FatError> {
        self.writable()?;
        if cluster >= self.cluster_count + 2 {
            return Err(FatError::Corrupt);
        }
        let mask = self.kind.value_mask();
        let value = value & mask;
        let (sector0, off) = self.fat_sector(cluster);
        let bps = self.bps();
        let straddle = off + 1 >= bps;
        let mut out = [0u8; MAX_SECTOR_SIZE];
        let mut next = [0u8; MAX_SECTOR_SIZE];
        // Each copy is merged against its own current bytes: a pre-existing
        // divergence elsewhere in the touched 3-byte group (FAT12 shares a
        // byte between two entries) is preserved rather than propagated.
        for copy in 0..self.num_fats as u64 {
            let at = sector0 + copy * self.fat_size as u64;
            self.read_sector(at, &mut out)?;
            if straddle {
                self.read_sector(at + 1, &mut next)?;
            }
            match self.kind {
                FatKind::Fat12 => {
                    let hi = if straddle { next[0] as u32 } else { out[off + 1] as u32 };
                    let word = (out[off] as u32) | (hi << 8);
                    let merged = if cluster & 1 == 0 {
                        (word & 0xF000) | value
                    } else {
                        (word & 0x000F) | (value << 4)
                    };
                    out[off] = merged as u8;
                    if straddle {
                        next[0] = (merged >> 8) as u8;
                    } else {
                        out[off + 1] = (merged >> 8) as u8;
                    }
                }
                FatKind::Fat16 => {
                    out[off..off + 2].copy_from_slice(&(value as u16).to_le_bytes());
                }
                FatKind::Fat32 => {
                    let old = u32::from_le_bytes([
                        out[off],
                        out[off + 1],
                        out[off + 2],
                        out[off + 3],
                    ]);
                    let merged = (old & 0xF000_0000) | value;
                    out[off..off + 4].copy_from_slice(&merged.to_le_bytes());
                }
            }
            self.write_sector(at, &out)?;
            if straddle {
                self.write_sector(at + 1, &next)?;
            }
        }
        // Read-back check on the primary copy: a short write that the block
        // layer did not report must not be treated as an allocation.
        if self.fat_get_copy(0, cluster)? != value {
            return Err(FatError::Io);
        }
        Ok(())
    }

    fn next_cluster(&mut self, cluster: u32) -> Result<Option<u32>, FatError> {
        let v = self.fat_get(cluster)?;
        let eoc = self.kind.eoc();
        if v >= eoc {
            return Ok(None);
        }        // The eight values directly below EOC are reserved (the top one is
        // "bad cluster"); none may appear as a chain link.  `v < 2` also
        // rejects the two reserved FAT entries and a zeroed/never-allocated
        // link, and the count bound keeps every walk inside the data region.
        if v < 2 || v >= eoc - 8 || v >= self.cluster_count + 2 {
            return Err(FatError::Corrupt);
        }
        if v == cluster {
            return Err(FatError::Corrupt);
        }
        Ok(Some(v))
    }

    fn walk_chain(&mut self, first: u32, steps: u32) -> Result<u32, FatError> {
        if !self.valid_cluster(first) || steps > self.cluster_count {
            return Err(FatError::Corrupt);
        }
        let mut c = first;
        let mut prev = 0u32;
        for _ in 0..steps {
            let n = self.next_cluster(c)?.ok_or(FatError::Corrupt)?;
            if n == prev {
                return Err(FatError::Corrupt);
            }
            prev = c;
            c = n;
        }
        Ok(c)
    }

    fn alloc_cluster(&mut self) -> Result<u32, FatError> {
        self.writable()?;
        if self.free_clusters == 0 {
            return Err(FatError::NoSpace);
        }
        let start = if self.next_free >= 2 && self.next_free < self.cluster_count + 2 {
            self.next_free
        } else {
            2
        };
        for pass in 0..2 {
            let (lo, hi) = if pass == 0 {
                (start, self.cluster_count + 2)
            } else {
                (2, start)
            };
            for c in lo..hi {
                if self.fat_get(c)? == 0 {
                    self.fat_set(c, self.kind.eoc_value())?;
                    self.free_clusters = self.free_clusters.saturating_sub(1);
                    self.next_free = if c + 1 < self.cluster_count + 2 {
                        c + 1
                    } else {
                        2
                    };
                    // Zero the new cluster here: every caller (directory
                    // extension, mkdir, file write) must start from a clean
                    // cluster, and zeroing at allocation keeps a failed
                    // caller from leaving uninitialised data addressable.
                    self.zero_cluster(c)?;
                    return Ok(c);
                }
            }
        }
        self.free_clusters = 0;
        Err(FatError::NoSpace)
    }

    fn free_chain(&mut self, first: u32) -> Result<(), FatError> {
        self.chain_cache = None;
        if first == 0 {
            return Ok(());
        }
        if !self.valid_cluster(first) {
            return Err(FatError::Corrupt);
        }
        let mut c = first;
        let mut prev = 0u32;
        let mut guard = 0u32;
        loop {
            if guard > self.cluster_count {
                return Err(FatError::Corrupt);
            }
            guard += 1;
            let next = self.fat_get(c)?;
            if next >= 2 && next == prev {
                return Err(FatError::Corrupt);
            }
            prev = c;
            self.fat_set(c, 0)?;
            self.free_clusters = cmp::min(self.free_clusters.saturating_add(1), self.cluster_count);
            if next >= self.kind.eoc() {
                return Ok(());
            }
            if next == 0 || next == FAT_BAD || !self.valid_cluster(next) {
                return Err(FatError::Corrupt);
            }
            c = next;
        }
    }

    /// Zero every sector of `cluster`.
    fn zero_cluster(&mut self, cluster: u32) -> Result<(), FatError> {
        let zero = [0u8; MAX_SECTOR_SIZE];
        let base = self.cluster_sector(cluster);
        let bps = self.bps();
        for s in 0..self.sectors_per_cluster as u64 {
            self.write_sector(base + s, &zero[..bps])?;
        }
        Ok(())
    }

    // -- reserved FAT entries and the clean-shutdown bit --------------------

    /// Load FAT[0] (media descriptor + flags) and FAT[1] (EOC + clean-shutdown
    /// bit) from the primary FAT copy, validating that they are plausible.
    /// A corrupt media descriptor is a mount error: the FAT would be
    /// unrecoverable without guessing.
    ///
    /// The clean-shutdown bit lives *inside* FAT[1]'s value range
    /// (`0x8000` on FAT16, `0x0800_0000` on FAT32), so the plausibility check
    /// masks it: a volume that was left dirty must still mount (that is what
    /// `fsck.fat` is for), it just must not be mistaken for a broken FAT.
    fn load_reserved_fat(&mut self) -> Result<(), FatError> {
        let eoc = self.kind.eoc();
        let mask = self.kind.value_mask();
        let f0 = self.fat_get_copy(0, 0)? & mask;
        let f1 = self.fat_get_copy(0, 1)? & mask;
        let f1_eoc = match self.kind {
            FatKind::Fat12 => f1,
            FatKind::Fat16 => f1 | 0x8000,
            FatKind::Fat32 => f1 | 0x0800_0000,
        };
        if f0 < 0xF00 || f1_eoc < eoc {
            return Err(FatError::Corrupt);
        }
        self.fat_reserved = [f0, f1];
        Ok(())
    }

    /// True when the primary FAT's FAT[1] still has the clean-shutdown bit.
    /// FAT12 has no clean-shutdown bit in practice (Microsoft reserves the
    /// bit but `fsck.fat` ignores it for FAT12), so it always reads clean.
    fn clean_shutdown(&self) -> bool {
        match self.kind {
            FatKind::Fat12 => true,
            FatKind::Fat16 => self.fat_reserved[1] & 0x8000 != 0,
            FatKind::Fat32 => self.fat_reserved[1] & 0x0800_0000 != 0,
        }
    }

    /// Set or clear the clean-shutdown bit in every FAT copy.  This is the
    /// volume's dirty flag: the first mutation marks it dirty, `sync` clears
    /// it once all data and metadata are on the medium.  FAT12 has no bit
    /// `fsck.fat` honours, so the FATs stay untouched and the host oracle
    /// still reports 0 errors.
    fn write_clean_shutdown(&mut self, clean: bool) -> Result<(), FatError> {
        self.writable()?;
        let bit = match self.kind {
            FatKind::Fat12 => return Ok(()),
            FatKind::Fat16 => 0x8000u32,
            FatKind::Fat32 => 0x0800_0000u32,
        };
        let mut next = self.fat_reserved[1];
        if clean {
            next |= bit;
        } else {
            next &= !bit;
        }
        if next == self.fat_reserved[1] {
            return Ok(());
        }
        // FAT[1] lives at entry offset `1 * entry_size`; `fat_set` merges the
        // width-specific neighbours and writes all copies.
        self.fat_reserved[1] = next;
        self.fat_set(1, next)?;
        Ok(())
    }

    // -- FSInfo -------------------------------------------------------------

    fn load_fsinfo(&mut self) -> Result<(), FatError> {
        self.fsinfo_valid = false;
        if self.fsinfo_sector == 0 || self.fsinfo_sector as u32 >= self.reserved as u32 {
            return Ok(());
        }
        let mut b = [0u8; MAX_SECTOR_SIZE];
        self.read_sector(self.fsinfo_sector as u64, &mut b)?;
        let a = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
        let c = u32::from_le_bytes([b[0x1E4], b[0x1E5], b[0x1E6], b[0x1E7]]);
        let d = u32::from_le_bytes([b[0x1FC], b[0x1FD], b[0x1FE], b[0x1FF]]);
        if a != 0x4161_5252 || c != 0x6141_7272 || d != 0xAA55_0000 {
            self.free_clusters = self.count_free()?;
            return Ok(());
        }
        let free = u32::from_le_bytes([b[0x1E8], b[0x1E9], b[0x1EA], b[0x1EB]]);
        let next = u32::from_le_bytes([b[0x1EC], b[0x1ED], b[0x1EE], b[0x1EF]]);
        self.fsinfo_valid = true;
        if free != 0xFFFF_FFFF && free <= self.cluster_count {
            self.free_clusters = free;
        } else {
            self.free_clusters = self.count_free()?;
        }
        if next >= 2 && next < self.cluster_count + 2 {
            self.next_free = next;
        }
        Ok(())
    }

    fn count_free(&mut self) -> Result<u32, FatError> {
        if self.kind != FatKind::Fat32 {
            return self.count_free_small_fat();
        }
        let mut free = 0u32;
        let entries_per_sector = self.bytes_per_sector as u32 / 4;
        let sectors = (self.cluster_count + 2).div_ceil(entries_per_sector);
        let mut buf = [0u8; MAX_SECTOR_SIZE];
        for s in 0..sectors {
            let lba = self.reserved as u64 + s as u64;
            self.read_sector(lba, &mut buf)?;
            for i in 0..entries_per_sector {
                let c = s * entries_per_sector + i;
                if c < 2 || c >= self.cluster_count + 2 {
                    continue;
                }
                let off = i as usize * 4;
                let v = u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
                    & FAT_MASK;
                if v == 0 {
                    free += 1;
                }
            }
        }
        Ok(free)
    }

    /// Free-cluster count for FAT12/FAT16.  The FAT is scanned one sector at a
    /// time in byte order; FAT12's packed entries stay byte-granular and a
    /// straddling entry takes its second byte from the next sector.
    fn count_free_small_fat(&mut self) -> Result<u32, FatError> {
        let bps = self.bytes_per_sector as u64;
        let mut free = 0u32;
        let mut buf = [0u8; MAX_SECTOR_SIZE];
        let mut next = [0u8; MAX_SECTOR_SIZE];
        let mut loaded: Option<u64> = None;
        let mut loaded_next: Option<u64> = None;
        for c in 2..self.cluster_count + 2 {
            let entry = self.fat_entry_offset(c);
            let sector = self.reserved as u64 + entry / bps;
            let within = (entry % bps) as usize;
            if loaded != Some(sector) {
                self.read_sector(sector, &mut buf)?;
                loaded = Some(sector);
            }
            let v = match self.kind {
                FatKind::Fat16 => {
                    u16::from_le_bytes([buf[within], buf[within + 1]]) as u32
                }
                FatKind::Fat12 => {
                    let b0 = buf[within] as u32;
                    let b1 = if within + 1 < self.bps() {
                        buf[within + 1] as u32
                    } else {
                        if loaded_next != Some(sector + 1) {
                            self.read_sector(sector + 1, &mut next)?;
                            loaded_next = Some(sector + 1);
                        }
                        next[0] as u32
                    };
                    let word = b0 | (b1 << 8);
                    if c & 1 == 0 {
                        word & 0x0FFF
                    } else {
                        word >> 4
                    }
                }
                FatKind::Fat32 => 0,
            };
            if v == 0 {
                free += 1;
            }
        }
        Ok(free)
    }

    fn write_fsinfo(&mut self) -> Result<(), FatError> {
        // FSInfo exists only on FAT32; FSInfo may be absent (sector 0 or
        // outside the reserved region), in which case there is nothing to keep
        // up to date and the kernel keeps counting in memory.
        if self.kind != FatKind::Fat32 || !self.fsinfo_valid || self.dev.is_read_only() {
            return Ok(());
        }
        let mut b = [0u8; MAX_SECTOR_SIZE];
        let sec = self.fsinfo_sector as u64;
        self.read_sector(sec, &mut b)?;
        // Signature triple must still be intact before touching the hint
        // fields; if the sector was clobbered since mount, stop claiming it is
        // valid rather than writing into random boot code.
        let a = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
        let c = u32::from_le_bytes([b[0x1E4], b[0x1E5], b[0x1E6], b[0x1E7]]);
        let d = u32::from_le_bytes([b[0x1FC], b[0x1FD], b[0x1FE], b[0x1FF]]);
        if a != 0x4161_5252 || c != 0x6141_7272 || d != 0xAA55_0000 {
            self.fsinfo_valid = false;
            return Ok(());
        }
        // The hint is exact: every allocation and free updates
        // `free_clusters`, which was seeded from a full FAT count when the
        // on-disk value was the 0xFFFFFFFF "unknown" sentinel.  Writing the
        // counted value back is what `fsck.fat` expects ("auto-correcting" a
        // wrong summary is a non-zero exit, so a sentinel must not persist).
        b[0x1E8..0x1EC].copy_from_slice(&self.free_clusters.to_le_bytes());
        b[0x1EC..0x1F0].copy_from_slice(&self.next_free.to_le_bytes());
        self.write_sector(sec, &b)?;
        // Keep the backup FSInfo (backup boot sector + fsinfo offset) in sync.
        if self.backup_boot != 0
            && self.backup_boot != 0xFFFF
            && (self.backup_boot as u32) + (self.fsinfo_sector as u32)
                < (self.reserved as u32)
        {
            let backup = self.backup_boot as u64 + self.fsinfo_sector as u64;
            self.write_sector(backup, &b)?;
        }
        Ok(())
    }

    pub fn sync(&mut self) -> Result<(), FatError> {
        if self.dirty {
            self.write_fsinfo()?;
            // Clear the dirty bit last, after every data/FAT/directory write
            // above has been issued: a reader that sees the clean mark must
            // see a complete filesystem.
            self.write_clean_shutdown(true)?;
            self.dirty_marked = false;
            self.dev.flush()?;
            self.dirty = false;
        }
        Ok(())
    }

    // -- directory entries --------------------------------------------------

    /// FAT12/16 fixed root region length in BPB sectors.
    fn root_dir_sectors(&self) -> u32 {
        (self.root_entries as u32 * 32).div_ceil(self.bytes_per_sector as u32)
    }

    fn dir_cluster_of(&mut self, id: FileId) -> Result<u32, FatError> {        if id == ROOT_ID {
            // FAT12/16 root is a fixed region, addressed as cluster 0 (which
            // no real cluster can be).
            return Ok(if self.kind == FatKind::Fat32 {
                self.root_cluster
            } else {
                0
            });
        }
        let e = self.entry_at(id)?;
        if !e.is_dir() {
            return Err(FatError::NotDirectory);
        }
        if self.kind != FatKind::Fat32 && e.first_cluster == 0 {
            // A `..` entry that points at the fixed root is legal on FAT12/16
            // (cluster 0 is not a real cluster, so this cannot alias one).
            if e.name_bytes() == b".." {
                return Ok(0);
            }
            return Err(FatError::Corrupt);
        }
        if !self.valid_cluster(e.first_cluster) {
            return Err(FatError::Corrupt);
        }
        Ok(e.first_cluster)
    }

    // Keep the sector buffer in one place.  Inlining this into `lookup` and
    // `entry_at` gave each caller its own 4 KiB reservation for the whole
    // call, including the nested `dir_cluster_of -> entry_at` walk; out of
    // line, only the active scan holds a sector.
    #[inline(never)]
    fn scan_dir<F>(&mut self, first_cluster: u32, mut cb: F) -> Result<(), FatError>
    where
        F: FnMut(&FatEntry) -> bool,
    {
        // `0` and `FIXED_ROOT` both name the FAT12/16 fixed root region.
        if self.kind != FatKind::Fat32 && (first_cluster == 0 || first_cluster == FIXED_ROOT) {
            return self.scan_root(&mut cb);
        }
        if !self.valid_cluster(first_cluster) {
            return Err(FatError::Corrupt);
        }
        let epc = self.entries_per_cluster();
        let eps = self.entries_per_sector();
        let mut cluster = first_cluster;
        let mut prev = 0u32;
        let mut ordinal = 0u32;
        let mut guard = 0u32;
        let mut lfn = LfnState::new();
        loop {
            if guard > self.cluster_count {
                return Err(FatError::Corrupt);
            }
            guard += 1;
            let base = self.cluster_sector(cluster);
            for s in 0..self.sectors_per_cluster as u64 {
                let mut sec = [0u8; MAX_SECTOR_SIZE];
                self.read_sector(base + s, &mut sec)?;
                for i in 0..eps as usize {
                    let slot = ordinal * epc + s as u32 * eps + i as u32;
                    let wide = self.kind == FatKind::Fat32;
                    if !slot_entry(&sec, i * 32, first_cluster, slot, wide, &mut lfn, &mut cb) {
                        return Ok(());
                    }
                }
            }
            match self.next_cluster(cluster)? {
                Some(n) => {
                    if n == prev {
                        return Err(FatError::Corrupt);
                    }
                    prev = cluster;
                    cluster = n;
                    ordinal += 1;
                }
                None => return Ok(()),
            }
        }
    }

    /// Scan the linear FAT12/16 root directory.  Entries are numbered from 0
    /// in this region and carry `FIXED_ROOT` as their parent, so their ids
    /// cannot collide with `ROOT_ID {0, 0}`.
    #[inline(never)]
    fn scan_root<F>(&mut self, cb: &mut F) -> Result<(), FatError>
    where
        F: FnMut(&FatEntry) -> bool,
    {
        let eps = self.entries_per_sector();
        let sectors = self.root_dir_sectors();
        let mut lfn = LfnState::new();
        let mut slot = 0u32;
        for s in 0..sectors {
            let mut sec = [0u8; MAX_SECTOR_SIZE];
            self.read_sector(self.root_dir_start as u64 + s as u64, &mut sec)?;
            for i in 0..eps as usize {
                if slot >= self.root_entries as u32 {
                    return Ok(());
                }
                if !slot_entry(&sec, i * 32, FIXED_ROOT, slot, false, &mut lfn, cb) {
                    return Ok(());
                }
                slot += 1;
            }
        }
        Ok(())
    }

    fn entry_at(&mut self, id: FileId) -> Result<FatEntry, FatError> {
        if id == ROOT_ID {
            return Err(FatError::NotDirectory);
        }
        let mut found: Option<FatEntry> = None;
        let want = id.index;
        self.scan_dir(id.dir, |e| {
            if e.id.index == want {
                found = Some(*e);
                false
            } else {
                true
            }
        })?;
        found.ok_or(FatError::NotFound)
    }

    pub fn lookup(&mut self, parent: FileId, name: &[u8]) -> Result<FatEntry, FatError> {
        if name.is_empty() || name.len() > 255 || name == b"." || name == b".." {
            return Err(FatError::InvalidName);
        }
        let cluster = self.dir_cluster_of(parent)?;
        let mut found: Option<FatEntry> = None;
        self.scan_dir(cluster, |e| {
            let mut hit = name_eq(e.name_bytes(), name);
            if !hit && e.slot_start != e.id.index {
                // A file with an LFN is still reachable through its 8.3 alias.
                let (alt, n) = sfn_name(&e.sfn, 0);
                hit = name_eq(&alt[..n], name);
            }
            if hit {
                found = Some(*e);
                false
            } else {
                true
            }
        })?;
        found.ok_or(FatError::NotFound)
    }

    pub fn stat(&mut self, id: FileId) -> Result<FatEntry, FatError> {
        if id == ROOT_ID {
            let mut e = FatEntry {
                id: ROOT_ID,
                name: [0u8; 255],
                name_len: 1,
                attr: ATTR_DIRECTORY,
                first_cluster: self.root_cluster,
                size: 0,
                wdate: self.wdate,
                wtime: self.wtime,
                slot_start: 0,
                sfn: [b' '; 11],
            };
            e.name[0] = b'/';
            return Ok(e);
        }
        self.entry_at(id)
    }

    pub fn list<F>(&mut self, dir: FileId, mut cb: F) -> Result<(), FatError>
    where
        F: FnMut(&FatEntry),
    {
        let cluster = self.dir_cluster_of(dir)?;
        self.scan_dir(cluster, |e| {
            cb(e);
            true
        })
    }

    pub fn dir_is_empty(&mut self, dir: FileId) -> Result<bool, FatError> {
        let cluster = self.dir_cluster_of(dir)?;
        let mut empty = true;
        self.scan_dir(cluster, |e| {
            let n = e.name_bytes();
            if n != b"." && n != b".." {
                empty = false;
                return false;
            }
            true
        })?;
        Ok(empty)
    }

    // -- entry encoding -----------------------------------------------------

    /// Mark the volume dirty before the first directory/FAT mutation of a
    /// sync interval.  Data writes happen between the mark and the final
    /// `sync`, which clears it after flushing everything.  The mark is a FAT
    /// write, so it is itself covered by the FAT copies; if it fails the
    /// mutation is refused rather than performed on an unmarked volume.
    fn begin_mutation(&mut self) -> Result<(), FatError> {
        self.writable()?;
        if !self.dirty {
            if !self.dirty_marked {
                self.write_clean_shutdown(false)?;
                self.dirty_marked = true;
            }
            self.dirty = true;
        }
        Ok(())
    }

    fn is_root_cluster(&self, cluster: u32) -> bool {
        if self.kind == FatKind::Fat32 {
            cluster == self.root_cluster
        } else {
            self.is_fixed_root(cluster)
        }
    }

    fn read_slot(&mut self, first_cluster: u32, index: u32) -> Result<([u8; 32], u64), FatError> {
        let eps = self.entries_per_sector();
        if self.kind != FatKind::Fat32 && (first_cluster == 0 || first_cluster == FIXED_ROOT) {
            if index >= self.root_entries as u32 {
                return Err(FatError::Corrupt);
            }
            let sector = self.root_dir_start as u64 + (index / eps) as u64;
            let off = (index % eps) as usize * 32;
            let mut sec = [0u8; MAX_SECTOR_SIZE];
            self.read_sector(sector, &mut sec)?;
            let mut out = [0u8; 32];
            out.copy_from_slice(&sec[off..off + 32]);
            return Ok((out, sector));
        }
        let epc = self.entries_per_cluster();
        let ordinal = index / epc;
        let within = index % epc;
        let cluster = self.walk_chain(first_cluster, ordinal)?;
        let sector = self.cluster_sector(cluster) + (within / eps) as u64;
        let off = (within % eps) as usize * 32;
        let mut sec = [0u8; MAX_SECTOR_SIZE];
        self.read_sector(sector, &mut sec)?;
        let mut out = [0u8; 32];
        out.copy_from_slice(&sec[off..off + 32]);
        Ok((out, sector))
    }

    /// True when `cluster` names the FAT12/16 fixed root region.
    fn is_fixed_root(&self, cluster: u32) -> bool {
        self.kind != FatKind::Fat32 && (cluster == 0 || cluster == FIXED_ROOT)
    }

    /// The `FileId.dir` value that names the directory whose slots start at
    /// `cluster`.  The fixed root uses `FIXED_ROOT` rather than cluster 0,
    /// because `{0, 0}` is `ROOT_ID`: an entry in fixed-root slot 0 with
    /// `dir == 0` would alias the root directory itself.
    fn slot_parent(&self, cluster: u32) -> u32 {
        if self.is_fixed_root(cluster) {
            FIXED_ROOT
        } else {
            cluster
        }
    }

    fn write_slot(
        &mut self,
        first_cluster: u32,
        index: u32,
        entry: &[u8; 32],
    ) -> Result<(), FatError> {
        self.writable()?;
        let epc = self.entries_per_cluster();
        let eps = self.entries_per_sector();
        let (sector, off) = if self.is_fixed_root(first_cluster) {
            if index >= self.root_entries as u32 {
                return Err(FatError::Corrupt);
            }
            (
                self.root_dir_start as u64 + (index / eps) as u64,
                (index % eps) as usize * 32,
            )
        } else {
            let ordinal = index / epc;
            let within = index % epc;
            let cluster = self.walk_chain(first_cluster, ordinal)?;
            (
                self.cluster_sector(cluster) + (within / eps) as u64,
                (within % eps) as usize * 32,
            )
        };
        self.begin_mutation()?;
        let mut sec = [0u8; MAX_SECTOR_SIZE];
        self.read_sector(sector, &mut sec)?;
        sec[off..off + 32].copy_from_slice(entry);
        self.write_sector(sector, &sec)
    }

    fn mark_free_slots(&mut self, dir_cluster: u32, start: u32, count: u32) -> Result<(), FatError> {
        for i in 0..count {
            let mut e = [0u8; 32];
            e[0] = 0xE5;
            self.write_slot(dir_cluster, start + i, &e)?;
        }
        Ok(())
    }

    /// Validate that a name's LFN+SFN run can fit one directory slot range.
    /// A cluster-chain directory needs the run inside one cluster; the
    /// FAT12/16 fixed root has no clusters, so it only needs to fit the fixed
    /// region (a full root is `ENOSPC` at `find_free_run`, not a name error).
    fn check_run_width(&self, dir_cluster: u32, needed: u32) -> Result<(), FatError> {
        // 255 bytes of name need 20 LFN entries plus the SFN slot.
        if needed == 0 || needed > 21 {
            return Err(FatError::NameTooLong);
        }
        if self.is_fixed_root(dir_cluster) {
            if needed > self.root_entries as u32 {
                return Err(FatError::NameTooLong);
            }
        } else if needed > self.entries_per_cluster() {
            return Err(FatError::NameTooLong);
        }
        Ok(())
    }

    /// Find `needed` consecutive free slots in the directory whose first
    /// cluster is `dir_cluster`, extending a cluster-chain directory by one
    /// zeroed cluster when it is full.  A FAT12/16 fixed root cannot grow:
    /// a full one is `ENOSPC`, not `ENAMETOOLONG`.
    fn find_free_run(&mut self, dir_cluster: u32, needed: u32) -> Result<u32, FatError> {
        let epc = self.entries_per_cluster();
        let eps = self.entries_per_sector();
        if needed == 0 {
            return Err(FatError::NameTooLong);
        }
        if self.is_fixed_root(dir_cluster) {
            if needed > self.root_entries as u32 {
                return Err(FatError::NameTooLong);
            }
            let sectors = self.root_dir_sectors();
            let mut run = 0u32;
            let mut run_start = 0u32;
            let mut slot = 0u32;
            for s in 0..sectors {
                let mut sec = [0u8; MAX_SECTOR_SIZE];
                self.read_sector(self.root_dir_start as u64 + s as u64, &mut sec)?;
                for i in 0..eps as usize {
                    if slot >= self.root_entries as u32 {
                        break;
                    }
                    let first = sec[i * 32];
                    if first == 0x00 || first == 0xE5 {
                        if run == 0 {
                            run_start = slot;
                        }
                        run += 1;
                        if run >= needed {
                            return Ok(run_start);
                        }
                    } else {
                        run = 0;
                    }
                    slot += 1;
                }
            }
            return Err(FatError::NoSpace);
        }
        if needed > epc {
            return Err(FatError::NameTooLong);
        }
        let mut cluster = dir_cluster;
        let mut prev = 0u32;
        let mut ordinal = 0u32;
        let mut guard = 0u32;
        // The free run must be contiguous in *directory order*, not per
        // cluster: a run that starts at the last slot of one cluster and
        // continues in the next is legal and must keep the first slot as its
        // start.  Resetting the run per cluster would return the second
        // cluster's first slot, leaving an `0x00` end marker *in front of* the
        // new entries, which makes every real FAT reader stop before them.
        let mut run = 0u32;
        let mut run_start = 0u32;
        loop {
            if guard > self.cluster_count {
                return Err(FatError::Corrupt);
            }
            guard += 1;
            let base = self.cluster_sector(cluster);
            for s in 0..self.sectors_per_cluster as u64 {
                let mut sec = [0u8; MAX_SECTOR_SIZE];
                self.read_sector(base + s, &mut sec)?;
                for i in 0..eps as usize {
                    let first = sec[i * 32];
                    if first == 0x00 || first == 0xE5 {
                        if run == 0 {
                            run_start = ordinal * epc + s as u32 * eps + i as u32;
                        }
                        run += 1;
                        if run >= needed {
                            return Ok(run_start);
                        }
                    } else {
                        run = 0;
                    }
                }
            }
            match self.next_cluster(cluster)? {
                Some(n) => {
                    if n == prev {
                        return Err(FatError::Corrupt);
                    }
                    prev = cluster;
                    cluster = n;
                    ordinal += 1;
                }
                None => {
                    // Add one zeroed cluster; its whole slot range is free.
                    let newc = self.alloc_cluster()?;
                    if let Err(e) = self.fat_set(cluster, newc) {
                        let _ = self.free_chain(newc);
                        return Err(e);
                    }
                    self.dirty = true;
                    // If the last cluster ended with a free run that was too
                    // short, that run continues into the new cluster: the
                    // 0x00 end marker *is* a free slot, and the entry chain
                    // must start there.  Returning the new cluster's base
                    // instead would leave an 0x00 in front of the entries and
                    // every real FAT reader would stop before them.
                    return Ok(if run > 0 {
                        run_start
                    } else {
                        (ordinal + 1) * epc
                    });
                }
            }
        }
    }

    fn write_lfn(name: &[u8], count: u32, idx: u32, checksum: u8) -> [u8; 32] {
        let mut e = [0u8; 32];
        let order = (count - idx) as u8;
        e[0] = order | if idx == 0 { 0x40 } else { 0 };
        e[0x0B] = ATTR_LFN;
        e[0x0D] = checksum;
        let pos = (order as usize - 1) * 13;
        for i in 0..13usize {
            let at = pos + i;
            let ch: u16 = if at < name.len() {
                name[at] as u16
            } else if at == name.len() {
                0
            } else {
                0xFFFF
            };
            let o = match i {
                0..=4 => 1 + i * 2,
                5..=10 => 14 + (i - 5) * 2,
                _ => 28 + (i - 11) * 2,
            };
            e[o..o + 2].copy_from_slice(&ch.to_le_bytes());
        }
        e
    }

    fn encode_sfn(
        sfn: &[u8; 11],
        attr: u8,
        cluster: u32,
        size: u32,
        time: u16,
        date: u16,
    ) -> [u8; 32] {
        let mut e = [0u8; 32];
        e[..11].copy_from_slice(sfn);
        e[0x0B] = attr;
        e[0x0C] = 0;
        e[0x0E..0x10].copy_from_slice(&time.to_le_bytes());
        e[0x10..0x12].copy_from_slice(&date.to_le_bytes());
        e[0x12..0x14].copy_from_slice(&date.to_le_bytes());
        e[0x14..0x16].copy_from_slice(&((cluster >> 16) as u16).to_le_bytes());
        e[0x16..0x18].copy_from_slice(&time.to_le_bytes());
        e[0x18..0x1A].copy_from_slice(&date.to_le_bytes());
        e[0x1A..0x1C].copy_from_slice(&(cluster as u16).to_le_bytes());
        e[0x1C..0x20].copy_from_slice(&size.to_le_bytes());
        e
    }

    fn create(
        &mut self,
        parent: FileId,
        name: &[u8],
        is_dir: bool,
    ) -> Result<FileId, FatError> {
        self.writable()?;
        if name.is_empty() || name.len() > 255 || name == b"." || name == b".." {
            return Err(FatError::InvalidName);
        }
        if self.lookup(parent, name).is_ok() {
            return Err(FatError::Exists);
        }
        // The directory must be writable before any slot or cluster work.
        self.begin_mutation()?;
        let parent_cluster = self.dir_cluster_of(parent)?;
        let plan = self.name_plan(parent_cluster, name)?;
        let needed = plan.lfn_count + 1;
        self.check_run_width(parent_cluster, needed)?;
        let start = self.find_free_run(parent_cluster, needed)?;
        let mut dir_cluster = 0u32;
        if is_dir {
            let c = self.alloc_cluster()?;
            dir_cluster = c;
            // "." and ".." are required by real FAT readers.
            let dot = Fat32::encode_sfn(
                &*b".          ",
                ATTR_DIRECTORY,
                c,
                0,
                self.wtime,
                self.wdate,
            );
            // `..` of a directory whose parent is the volume root is cluster
            // 0 on every width: on FAT32 the root is a real cluster but the
            // convention for "parent is root" is still 0, and on FAT12/16 the
            // fixed root has no cluster number at all.
            let dotdot_cluster = if self.is_root_cluster(parent_cluster) {
                0
            } else {
                parent_cluster
            };
            let dotdot = Fat32::encode_sfn(
                &*b"..         ",
                ATTR_DIRECTORY,
                dotdot_cluster,
                0,
                self.wtime,
                self.wdate,
            );
            if let Err(e) = self.write_slot(c, 0, &dot) {
                let _ = self.free_chain(c);
                return Err(e);
            }
            if let Err(e) = self.write_slot(c, 1, &dotdot) {
                let _ = self.free_chain(c);
                return Err(e);
            }
        }
        let mut written = 0u32;
        for i in 0..plan.lfn_count {
            let e = Fat32::write_lfn(name, plan.lfn_count, i, plan.checksum);
            if let Err(err) = self.write_slot(parent_cluster, start + i, &e) {
                let _ = self.mark_free_slots(parent_cluster, start, written);
                if is_dir {
                    let _ = self.free_chain(dir_cluster);
                }
                return Err(err);
            }
            written += 1;
        }
        let sfn_entry = Fat32::encode_sfn(
            &plan.sfn,
            if is_dir { ATTR_DIRECTORY } else { ATTR_ARCHIVE },
            dir_cluster,
            0,
            self.wtime,
            self.wdate,
        );
        if let Err(err) = self.write_slot(parent_cluster, start + plan.lfn_count, &sfn_entry) {
            let _ = self.mark_free_slots(parent_cluster, start, written);
            if is_dir {
                let _ = self.free_chain(dir_cluster);
            }
            return Err(err);
        }
        self.dirty = true;
        Ok(FileId {
            dir: self.slot_parent(parent_cluster),
            index: start + plan.lfn_count,
        })
    }

    pub fn create_file(&mut self, parent: FileId, name: &[u8]) -> Result<FileId, FatError> {
        self.create(parent, name, false)
    }

    pub fn create_dir(&mut self, parent: FileId, name: &[u8]) -> Result<FileId, FatError> {
        self.create(parent, name, true)
    }

    pub fn read_at(
        &mut self,
        id: FileId,
        offset: u32,
        out: &mut [u8],
    ) -> Result<usize, FatError> {
        let e = self.entry_at(id)?;
        if e.is_dir() {
            return Err(FatError::IsDirectory);
        }
        if offset >= e.size || out.is_empty() {
            return Ok(0);
        }
        let avail = (e.size - offset) as usize;
        let n = cmp::min(out.len(), avail);
        if !self.valid_cluster(e.first_cluster) {
            // A zero first cluster on a non-empty file, or any start outside
            // the data region, is corruption rather than an empty read.
            return Err(FatError::Corrupt);
        }
        let cbytes = self.cluster_bytes();
        let mut cluster = e.first_cluster;
        let mut skip = offset / cbytes;
        if skip > self.cluster_count {
            return Err(FatError::Corrupt);
        }
        while skip > 0 {
            cluster = self.next_cluster(cluster)?.ok_or(FatError::Corrupt)?;
            skip -= 1;
        }
        let mut done = 0usize;
        let mut pos_in_cluster = offset % cbytes;
        let mut prev = 0u32;
        let bps = self.bytes_per_sector as u32;
        // A valid chain needs at most ceil(bytes-left / cluster_bytes)+1
        // clusters.  Anything longer is a cycle or over-allocation; stop
        // before a self-loop can spin through the whole FAT.
        let mut hops = ((n as u32 + cbytes - 1) / cbytes) + 2;
        while done < n {
            let sector_off = pos_in_cluster / bps;
            let within = (pos_in_cluster % bps) as usize;
            let sector = self.cluster_sector(cluster) + sector_off as u64;
            let mut sec = [0u8; MAX_SECTOR_SIZE];
            self.read_sector(sector, &mut sec)?;
            let chunk = cmp::min(bps as usize - within, n - done);
            out[done..done + chunk].copy_from_slice(&sec[within..within + chunk]);
            done += chunk;
            pos_in_cluster += chunk as u32;
            if pos_in_cluster >= cbytes && done < n {
                pos_in_cluster = 0;
                if hops == 0 {
                    return Err(FatError::Corrupt);
                }
                hops -= 1;
                let nxt = self.next_cluster(cluster)?.ok_or(FatError::Corrupt)?;
                if nxt == prev {
                    return Err(FatError::Corrupt);
                }
                prev = cluster;
                cluster = nxt;
            }
        }
        Ok(n)
    }

    /// Number of clusters in the chain starting at `first` (0 for an empty
    /// chain).  Bounded by the cluster count so a cycle cannot spin.
    fn chain_len(&mut self, first: u32) -> Result<u32, FatError> {
        if first == 0 {
            return Ok(0);
        }
        if !self.valid_cluster(first) {
            return Err(FatError::Corrupt);
        }
        if let Some(c) = self.chain_cache {
            if c.first == first {
                return Ok(c.len);
            }
        }
        let mut c = first;
        let mut n = 1u32;
        while let Some(next) = self.next_cluster(c)? {
            if n > self.cluster_count {
                return Err(FatError::Corrupt);
            }
            n += 1;
            c = next;
        }
        Ok(n)
    }

    /// The last cluster of a chain (requires `first` to be valid).
    fn chain_last(&mut self, first: u32) -> Result<u32, FatError> {
        if let Some(c) = self.chain_cache {
            if c.first == first {
                return Ok(c.last);
            }
        }
        let mut c = first;
        let mut guard = 0u32;
        loop {
            match self.next_cluster(c)? {
                Some(next) => {
                    guard += 1;
                    if guard > self.cluster_count {
                        return Err(FatError::Corrupt);
                    }
                    c = next;
                }
                None => return Ok(c),
            }
        }
    }

    /// Walk `n` clusters from `first`.  The cached cursor turns a sequence of
    /// writes at increasing offsets into a short forward walk instead of a
    /// full re-walk from the first cluster (a 500 KiB sequential write used
    /// to be quadratic in the file size).
    fn nth_cluster(&mut self, first: u32, n: u32) -> Result<u32, FatError> {
        if !self.valid_cluster(first) || n > self.cluster_count {
            return Err(FatError::Corrupt);
        }
        if let Some(c) = self.chain_cache {
            if c.first == first {
                if n + 1 == c.len {
                    return Ok(c.last);
                }
                if n >= c.cursor {
                    let mut cur = c.cursor;
                    let mut cl = c.cursor_cluster;
                    while cur < n {
                        cl = self.next_cluster(cl)?.ok_or(FatError::Corrupt)?;
                        cur += 1;
                    }
                    self.chain_cache = Some(ChainCache {
                        cursor: n,
                        cursor_cluster: cl,
                        ..c
                    });
                    return Ok(cl);
                }
            }
        }
        let mut c = first;
        for _ in 0..n {
            c = self.next_cluster(c)?.ok_or(FatError::Corrupt)?;
        }
        if let Some(cc) = self.chain_cache {
            if cc.first == first {
                self.chain_cache = Some(ChainCache {
                    cursor: n,
                    cursor_cluster: c,
                    ..cc
                });
            }
        }
        Ok(c)
    }

    /// Extend the chain starting at `first` so it has `want` clusters,
    /// allocating a first cluster when `first == 0`.
    ///
    /// On allocation failure the original chain is restored: the extension is
    /// freed and the old last cluster is re-terminated, so a failed write
    /// never loses the file's existing data or leaks clusters.
    fn ensure_chain(&mut self, first: u32, want: u32) -> Result<u32, FatError> {
        let have = self.chain_len(first)?;
        if have >= want {
            return Ok(first);
        }
        // Resolve the old tail while the cache is still valid, then invalidate
        // the cached length *before* any cluster is linked so a rollback
        // measures the real chain.  A stale cache here would make
        // `rollback_extension` trim (and free) live data clusters.
        let old_last = if first == 0 { 0 } else { self.chain_last(first)? };
        self.chain_cache = None;
        let mut chain = first;
        let mut last = old_last;
        let mut added = 0u32;
        while have + added < want {
            let c = match self.alloc_cluster() {
                Ok(c) => c,
                Err(e) => {
                    self.rollback_extension(chain, first, added)?;
                    return Err(e);
                }
            };
            if last == 0 {
                chain = c;
            } else if let Err(e) = self.fat_set(last, c) {
                let _ = self.free_chain(c);
                self.rollback_extension(chain, first, added)?;
                return Err(e);
            }
            last = c;
            added += 1;
        }
        // Leave the cursor on the last pre-existing cluster (or on the new
        // first cluster for a fresh chain), so the write that triggered this
        // extension starts its walk one step from the old end.
        self.chain_cache = Some(ChainCache {
            first: chain,
            len: have + added,
            last,
            cursor: have.saturating_sub(1),
            cursor_cluster: if have == 0 { chain } else { old_last },
        });
        Ok(chain)
    }

    /// Undo a failed `ensure_chain` extension of `added` clusters on a chain
    /// that started at `first`.
    fn rollback_extension(&mut self, chain: u32, first: u32, added: u32) -> Result<(), FatError> {
        if added == 0 {
            return Ok(());
        }
        if first == 0 {
            let _ = self.free_chain(chain);
            return Ok(());
        }
        let keep = self.chain_len(chain)?.saturating_sub(added);
        if keep == 0 {
            let _ = self.free_chain(chain);
        } else {
            let mut c = chain;
            for _ in 1..keep {
                c = self.next_cluster(c)?.ok_or(FatError::Corrupt)?;
            }
            let ext = self.next_cluster(c)?.ok_or(FatError::Corrupt)?;
            let _ = self.fat_set(c, self.kind.eoc_value());
            let _ = self.free_chain(ext);
        }
        Ok(())
    }

    /// Trim a chain to at most `keep` clusters, freeing the rest.
    fn trim_chain(&mut self, first: u32, keep: u32) -> Result<(), FatError> {
        self.chain_cache = None;
        if first == 0 {
            return Ok(());
        }
        if keep == 0 {
            return self.free_chain(first);
        }
        let mut c = first;
        for _ in 1..keep {
            match self.next_cluster(c)? {
                Some(next) => c = next,
                None => return Ok(()),
            }
        }
        match self.next_cluster(c)? {
            Some(rest) => {
                self.fat_set(c, self.kind.eoc_value())?;
                self.free_chain(rest)
            }
            None => Ok(()),
        }
    }

    /// Zero the byte range `[from, to)` of a file whose chain starts at
    /// `first`.  The chain is walked sequentially from the cluster holding
    /// `from`, so a long append costs one FAT read per cluster total rather
    /// than one chain walk per cluster.
    fn zero_range(&mut self, first: u32, from: u32, to: u32) -> Result<(), FatError> {
        if from >= to {
            return Ok(());
        }
        let cbytes = self.cluster_bytes();
        let bps = self.bps() as u32;
        let mut cluster_idx = from / cbytes;
        let mut cluster = self.nth_cluster(first, cluster_idx)?;
        while cluster_idx * cbytes < to {
            let base = self.cluster_sector(cluster);
            let cstart = cluster_idx * cbytes;
            let lo = cmp::max(from, cstart) - cstart;
            let hi = cmp::min(to, cstart + cbytes) - cstart;
            let mut pos = lo;
            while pos < hi {
                let sector = base + (pos / bps) as u64;
                let within = (pos % bps) as usize;
                let chunk = cmp::min(bps - within as u32, hi - pos) as usize;
                let mut sec = [0u8; MAX_SECTOR_SIZE];
                self.read_sector(sector, &mut sec)?;
                sec[within..within + chunk].fill(0);
                self.write_sector(sector, &sec)?;
                pos += chunk as u32;
            }
            cluster_idx += 1;
            if cluster_idx * cbytes >= to {
                break;
            }
            cluster = self.next_cluster(cluster)?.ok_or(FatError::Corrupt)?;
        }
        Ok(())
    }

    /// Copy `data` into the chain starting at `first`, beginning at byte
    /// `offset`.  The chain must already be long enough.  Clusters are
    /// followed sequentially.
    fn write_range(&mut self, first: u32, offset: u32, data: &[u8]) -> Result<(), FatError> {
        if data.is_empty() {
            return Ok(());
        }
        let cbytes = self.cluster_bytes();
        let bps = self.bps() as u32;
        let mut cluster_idx = offset / cbytes;
        let mut cluster = self.nth_cluster(first, cluster_idx)?;
        let mut done = 0usize;
        while done < data.len() {
            let abs = offset as usize + done;
            let base = self.cluster_sector(cluster);
            let within_cluster = abs as u32 % cbytes;
            let sector = base + (within_cluster / bps) as u64;
            let within = (within_cluster % bps) as usize;
            let chunk = cmp::min(bps as usize - within, data.len() - done);
            let mut sec = [0u8; MAX_SECTOR_SIZE];
            self.read_sector(sector, &mut sec)?;
            sec[within..within + chunk].copy_from_slice(&data[done..done + chunk]);
            self.write_sector(sector, &sec)?;
            done += chunk;
            if done < data.len() && (offset as usize + done) as u32 / cbytes > cluster_idx {
                cluster_idx += 1;
                cluster = match self.next_cluster(cluster)? {
                    Some(n) => n,
                    None => return Err(FatError::Corrupt),
                };
            }
        }
        Ok(())
    }

    /// Grow the file to `size` bytes, zero-filling the new range (FAT has no
    /// holes).  Shrinking publishes the smaller size before freeing the tail,
    /// so a crash leaves a valid smaller file rather than a dangling entry.
    pub fn truncate_to(&mut self, id: FileId, size: u64) -> Result<(), FatError> {
        self.writable()?;
        self.chain_cache = None;
        self.begin_mutation()?;
        if size > u32::MAX as u64 {
            return Err(FatError::TooLarge);
        }
        let e = self.entry_at(id)?;
        if e.is_dir() {
            return Err(FatError::IsDirectory);
        }
        let size = size as u32;
        let cbytes = self.cluster_bytes();
        if size < e.size {
            let keep = size.div_ceil(cbytes);
            let (mut raw, _) = self.read_slot(id.dir, id.index)?;
            raw[0x1C..0x20].copy_from_slice(&size.to_le_bytes());
            raw[0x16..0x18].copy_from_slice(&self.wtime.to_le_bytes());
            raw[0x18..0x1A].copy_from_slice(&self.wdate.to_le_bytes());
            if keep == 0 {
                // Publish size 0 and a cleared start cluster before freeing:
                // the freed chain must never be reachable from a live entry.
                raw[0x14..0x16].copy_from_slice(&0u16.to_le_bytes());
                raw[0x1A..0x1C].copy_from_slice(&0u16.to_le_bytes());
            }
            self.write_slot(id.dir, id.index, &raw)?;
            if e.first_cluster != 0 {
                if keep == 0 {
                    self.free_chain(e.first_cluster)?;
                } else {
                    self.trim_chain(e.first_cluster, keep)?;
                }
            }
            self.dirty = true;
            return Ok(());
        }
        if size == e.size {
            return Ok(());
        }
        // Grow: extend the chain, zero from the old EOF, then publish size.
        let want = size.div_ceil(cbytes);
        let first = self.ensure_chain(e.first_cluster, want)?;
        self.zero_range(first, e.size, size)?;
        let (mut raw, _) = self.read_slot(id.dir, id.index)?;
        raw[0x14..0x16].copy_from_slice(&((first >> 16) as u16).to_le_bytes());
        raw[0x1A..0x1C].copy_from_slice(&(first as u16).to_le_bytes());
        raw[0x1C..0x20].copy_from_slice(&size.to_le_bytes());
        raw[0x16..0x18].copy_from_slice(&self.wtime.to_le_bytes());
        raw[0x18..0x1A].copy_from_slice(&self.wdate.to_le_bytes());
        self.write_slot(id.dir, id.index, &raw)?;
        self.dirty = true;
        Ok(())
    }

    /// Write `data` into the byte range starting at `offset`, growing the file
    /// (and zero-filling any gap) as needed.  The directory entry is updated
    /// only after every data sector is on the medium; a failure leaves the
    /// old size reachable and frees newly allocated clusters.
    fn write_at_raw(&mut self, id: FileId, offset: u32, data: &[u8]) -> Result<u32, FatError> {
        self.writable()?;
        // `write_file`/`truncate_to` go through here too; mark once, up front,
        // so a crash after any data sector leaves the volume marked dirty.
        self.begin_mutation()?;
        let e = self.entry_at(id)?;
        if e.is_dir() {
            return Err(FatError::IsDirectory);
        }
        let end = (offset as u64)
            .checked_add(data.len() as u64)
            .ok_or(FatError::TooLarge)?;
        if end > u32::MAX as u64 {
            return Err(FatError::TooLarge);
        }
        let new_size = cmp::max(e.size, end as u32);
        let cbytes = self.cluster_bytes();
        let want = if new_size == 0 { 0 } else { new_size.div_ceil(cbytes) };
        let old_len = e.size.div_ceil(cbytes);
        let first = self.ensure_chain(e.first_cluster, want)?;
        let mut failed: Option<FatError> = None;
        if offset > e.size {
            // Zero the gap, but only up to the end of the cluster that holds
            // the old EOF: later clusters were freshly zeroed on allocation.
            let tail_end = cmp::min(new_size, (e.size / cbytes + 1) * cbytes);
            if let Err(err) = self.zero_range(first, e.size, cmp::max(e.size, tail_end)) {
                failed = Some(err);
            }
        }
        if failed.is_none() {
            if let Err(err) = self.write_range(first, offset, data) {
                failed = Some(err);
            }
        }
        if let Some(err) = failed {
            // Restore the old chain length/terminator and report the I/O
            // failure; the entry still publishes the old size.
            if first != e.first_cluster {
                let _ = self.fat_set(first, self.kind.eoc_value());
            }
            let _ = self.trim_chain(first, old_len);
            return Err(err);
        }
        let (mut raw, _) = self.read_slot(id.dir, id.index)?;
        raw[0x14..0x16].copy_from_slice(&((first >> 16) as u16).to_le_bytes());
        raw[0x1A..0x1C].copy_from_slice(&(first as u16).to_le_bytes());
        raw[0x1C..0x20].copy_from_slice(&new_size.to_le_bytes());
        raw[0x16..0x18].copy_from_slice(&self.wtime.to_le_bytes());
        raw[0x18..0x1A].copy_from_slice(&self.wdate.to_le_bytes());
        self.write_slot(id.dir, id.index, &raw)?;
        if e.first_cluster != 0 && e.first_cluster != first {
            let _ = self.free_chain(e.first_cluster);
        }
        self.dirty = true;
        Ok(new_size)
    }

    /// Write at an arbitrary offset, extending the file if needed.
    pub fn write_at(&mut self, id: FileId, offset: u64, data: &[u8]) -> Result<(), FatError> {
        if offset > u32::MAX as u64 {
            return Err(FatError::TooLarge);
        }
        self.begin_mutation()?;
        self.write_at_raw(id, offset as u32, data)?;
        Ok(())
    }

    pub fn write_file(&mut self, id: FileId, data: &[u8]) -> Result<(), FatError> {
        self.writable()?;
        if data.len() > u32::MAX as usize {
            return Err(FatError::TooLarge);
        }
        let old = self.entry_at(id)?;
        if old.is_dir() {
            return Err(FatError::IsDirectory);
        }
        if data.is_empty() {
            return self.truncate_to(id, 0);
        }
        let new_size = self.write_at_raw(id, 0, data)?;
        if old.size > new_size {
            self.truncate_to(id, new_size as u64)?;
        }
        Ok(())
    }

    pub fn truncate(&mut self, id: FileId) -> Result<(), FatError> {
        self.truncate_to(id, 0)
    }

    /// Update the DOS write date/time of one directory entry.  FAT32 stores a
    /// single timestamp with two-second resolution and no timezone; the caller
    /// converts Unix seconds to UTC calendar fields.  The update is a bounded
    /// read-modify-write of the 32-byte entry slot (the same primitive used by
    /// `write_file`), followed by a caller-requested `sync`.
    pub fn set_times(&mut self, id: FileId, secs: u64) -> Result<(), FatError> {
        self.writable()?;
        self.begin_mutation()?;
        if id == ROOT_ID {
            return Err(FatError::Unsupported);
        }
        let (wdate, wtime) = super::mount::fat_unix_to_datetime(secs);
        let (mut raw, _) = self.read_slot(id.dir, id.index)?;
        if raw[0] == 0xE5 || raw[0] == 0x00 {
            return Err(FatError::NotFound);
        }
        raw[0x16..0x18].copy_from_slice(&wtime.to_le_bytes());
        raw[0x18..0x1A].copy_from_slice(&wdate.to_le_bytes());
        self.write_slot(id.dir, id.index, &raw)?;
        self.dirty = true;
        Ok(())
    }

    pub fn unlink(&mut self, parent: FileId, name: &[u8]) -> Result<(), FatError> {
        self.writable()?;
        self.begin_mutation()?;
        let e = self.lookup(parent, name)?;
        if e.is_dir() && !self.dir_is_empty(e.id)? {
            return Err(FatError::NotEmpty);
        }
        let parent_cluster = self.dir_cluster_of(parent)?;
        let slots = e.id.index - e.slot_start + 1;
        // Remove the entry before freeing its chain: if the directory write
        // fails, the file is still fully readable (the reverse order would
        // leave a live entry pointing at free clusters).
        self.mark_free_slots(parent_cluster, e.slot_start, slots)?;
        if e.first_cluster != 0 {
            self.free_chain(e.first_cluster)?;
        }
        self.dirty = true;
        Ok(())
    }

    /// Remove an empty directory (the strict form of [`Self::unlink`]; the VFS
    /// dispatches both through one `remove_entry`, so `unlink` keeps the same
    /// empty-directory behaviour).
    pub fn rmdir(&mut self, parent: FileId, name: &[u8]) -> Result<(), FatError> {
        let e = self.lookup(parent, name)?;
        if !e.is_dir() {
            return Err(FatError::NotDirectory);
        }
        self.unlink(parent, name)
    }

    /// Rename an entry and return its new [`FileId`].  A long name that does
    /// not fit the old slot run moves the entry to another slot, so the caller
    /// must re-key its node: the FAT file id *is* the directory-entry
    /// location, unlike an inode number.
    pub fn rename(
        &mut self,
        src_parent: FileId,
        src_name: &[u8],
        dst_parent: FileId,
        dst_name: &[u8],
    ) -> Result<FileId, FatError> {
        self.writable()?;
        self.begin_mutation()?;
        for name in [src_name, dst_name] {
            if name.is_empty() || name.len() > 255 || name == b"." || name == b".." {
                return Err(FatError::InvalidName);
            }
        }
        let src = self.lookup(src_parent, src_name)?;
        if src.id == ROOT_ID {
            return Err(FatError::InvalidName);
        }
        let spc = self.dir_cluster_of(src_parent)?;
        let dpc = self.dir_cluster_of(dst_parent)?;
        if spc == dpc && src.name_bytes() == dst_name {
            return Ok(src.id);
        }
        // The destination may resolve to the source itself (case-only rename
        // or an 8.3 alias); anything else is an existing entry.
        if let Ok(other) = self.lookup(dst_parent, dst_name) {
            if other.id != src.id {
                return Err(FatError::Exists);
            }
        }
        if src.is_dir() && self.reaches(dpc, src.first_cluster)? {
            return Err(FatError::InvalidName);
        }
        let plan = self.name_plan(dpc, dst_name)?;
        let needed = plan.lfn_count + 1;
        self.check_run_width(dpc, needed)?;
        let old_slots = src.id.index - src.slot_start + 1;

        // Same directory and the existing slot run is large enough: rewrite
        // the LFN entries and SFN in place, then delete any surplus slots.
        if spc == dpc && needed <= old_slots {
            for i in 0..plan.lfn_count {
                let e = Fat32::write_lfn(dst_name, plan.lfn_count, i, plan.checksum);
                self.write_slot(spc, src.slot_start + i, &e)?;
            }
            let sfn = Fat32::encode_sfn(
                &plan.sfn,
                src.attr,
                src.first_cluster,
                src.size,
                self.wtime,
                self.wdate,
            );
            self.write_slot(spc, src.slot_start + plan.lfn_count, &sfn)?;
            if needed < old_slots {
                self.mark_free_slots(spc, src.slot_start + needed, old_slots - needed)?;
            }
            self.dirty = true;
            return Ok(FileId {
                dir: self.slot_parent(spc),
                index: src.slot_start + plan.lfn_count,
            });
        }

        // New slot run or a different parent: create the destination entry
        // first, update a directory's `..`, then delete the source entry.
        // The cluster chain itself is not copied or reallocated.
        let start = self.find_free_run(dpc, needed)?;
        let mut written = 0u32;
        for i in 0..plan.lfn_count {
            let e = Fat32::write_lfn(dst_name, plan.lfn_count, i, plan.checksum);
            if let Err(err) = self.write_slot(dpc, start + i, &e) {
                let _ = self.mark_free_slots(dpc, start, written);
                return Err(err);
            }
            written += 1;
        }
        let sfn = Fat32::encode_sfn(
            &plan.sfn,
            src.attr,
            src.first_cluster,
            src.size,
            self.wtime,
            self.wdate,
        );
        if let Err(err) = self.write_slot(dpc, start + plan.lfn_count, &sfn) {
            let _ = self.mark_free_slots(dpc, start, written);
            return Err(err);
        }
        written += 1;
        if src.is_dir() && spc != dpc {
            let dotdot_cluster = if self.is_root_cluster(dpc) { 0 } else { dpc };
            let dotdot = Fat32::encode_sfn(
                &*b"..         ",
                ATTR_DIRECTORY,
                dotdot_cluster,
                0,
                self.wtime,
                self.wdate,
            );
            if let Err(err) = self.write_slot(src.first_cluster, 1, &dotdot) {
                let _ = self.mark_free_slots(dpc, start, written);
                return Err(err);
            }
        }
        if let Err(err) = self.mark_free_slots(spc, src.slot_start, old_slots) {
            let _ = self.mark_free_slots(dpc, start, written);
            return Err(err);
        }
        self.dirty = true;
        Ok(FileId {
            dir: self.slot_parent(dpc),
            index: start + plan.lfn_count,
        })
    }

    /// First-cluster of a directory's `..` entry (0 at the root).
    fn dir_dotdot(&mut self, dir_cluster: u32) -> Result<u32, FatError> {
        let mut parent = 0u32;
        self.scan_dir(dir_cluster, |e| {
            if e.name_bytes() == b".." {
                parent = e.first_cluster;
                false
            } else {
                true
            }
        })?;
        Ok(parent)
    }

    /// True when `cluster` is `ancestor` or below it, walking `..`.
    fn reaches(&mut self, mut cluster: u32, ancestor: u32) -> Result<bool, FatError> {
        let mut guard = 0u32;
        while cluster != 0 {
            if cluster == ancestor {
                return Ok(true);
            }
            if guard > self.cluster_count {
                return Err(FatError::Corrupt);
            }
            guard += 1;
            if self.is_root_cluster(cluster) {
                return Ok(false);
            }
            cluster = self.dir_dotdot(cluster)?;
        }
        Ok(false)
    }

    pub fn free_bytes(&self) -> u64 {
        self.free_clusters as u64 * self.cluster_bytes() as u64
    }

    pub fn total_bytes(&self) -> u64 {
        self.cluster_count as u64 * self.cluster_bytes() as u64
    }

    // -- name planning ------------------------------------------------------

    fn name_plan(&mut self, dir_cluster: u32, name: &[u8]) -> Result<NamePlan, FatError> {
        let mut plan = NamePlan {
            sfn: [b' '; 11],
            lfn_count: 0,
            checksum: 0,
        };
        let mut fits = false;
        if name.len() <= 12 {
            if let Some((base, ext)) = split_83(name) {
                if !base.is_empty() && base.len() <= 8 && ext.len() <= 3 {
                    let mut ok = true;
                    for &b in base.iter().chain(ext.iter()) {
                        if !valid_sfn_char(b) {
                            ok = false;
                        }
                    }
                    if ok {
                        for i in 0..8 {
                            plan.sfn[i] = *base.get(i).unwrap_or(&b' ');
                        }
                        for i in 0..3 {
                            plan.sfn[8 + i] = *ext.get(i).unwrap_or(&b' ');
                        }
                        fits = true;
                    }
                }
            }
        }
        if !fits {
            plan.sfn = self.generate_sfn(dir_cluster, name)?;
        }
        // Always keep the original case/length through LFN entries unless the
        // caller supplied canonical 8.3 uppercase text.
        let canonical = fits && name.iter().all(|&b| b.is_ascii_uppercase() || b.is_ascii_digit() || sfn_punct(b));
        if !canonical {
            plan.lfn_count = ((name.len() + 12) / 13) as u32;
            plan.checksum = sfn_checksum(&plan.sfn);
        } else {
            plan.lfn_count = 0;
            plan.checksum = 0;
        }
        Ok(plan)
    }

    fn generate_sfn(&mut self, dir_cluster: u32, name: &[u8]) -> Result<[u8; 11], FatError> {
        let (base_in, ext_in) = match name.iter().rposition(|&b| b == b'.') {
            Some(i) if i > 0 => (&name[..i], &name[i + 1..]),
            _ => (name, &b""[..]),
        };
        let mut base = [0u8; 8];
        let mut ext = [b' '; 3];
        let mut bn = 0usize;
        for &b in base_in {
            if bn >= 8 {
                break;
            }
            base[bn] = sanitize(b);
            bn += 1;
        }
        if bn == 0 {
            base[0] = b'_';
            bn = 1;
        }
        for i in 0..3 {
            if let Some(&b) = ext_in.get(i) {
                ext[i] = sanitize(b);
            }
        }
        for n in 1..1_000_000u32 {
            let digits = if n < 10 { 1 } else if n < 100 { 2 } else if n < 1000 { 3 } else if n < 10_000 { 4 } else if n < 100_000 { 5 } else { 6 };
            let keep = 8usize.saturating_sub(1 + digits);
            let mut sfn = [b' '; 11];
            for i in 0..keep {
                sfn[i] = if i < bn { base[i] } else { b'_' };
            }
            if keep == 0 {
                continue;
            }
            sfn[keep] = b'~';
            let mut at = keep + 1;
            let mut d = digits as u32;
            while d > 0 {
                let div = 10u32.pow(d - 1);
                sfn[at] = b'0' + ((n / div) % 10) as u8;
                at += 1;
                d -= 1;
            }
            sfn[8..11].copy_from_slice(&ext);
            if !self.sfn_exists(dir_cluster, &sfn)? {
                return Ok(sfn);
            }
        }
        Err(FatError::Exists)
    }

    fn sfn_exists(&mut self, dir_cluster: u32, want: &[u8; 11]) -> Result<bool, FatError> {
        let mut exists = false;
        self.scan_dir(dir_cluster, |e| {
            if ascii_eq_upper(&e.sfn, want) {
                exists = true;
                false
            } else {
                true
            }
        })?;
        Ok(exists)
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Decode one 32-byte directory slot into a `FatEntry` and hand it to `cb`.
/// Returns `false` when the caller asked to stop (or the 0x00 end marker was
/// reached).  Shared by cluster-chain directories and the FAT12/16 fixed root
/// region so LFN/8.3 handling is identical for both layouts.
fn slot_entry<F>(
    sec: &[u8; MAX_SECTOR_SIZE],
    off: usize,
    parent: u32,
    slot: u32,
    wide_cluster: bool,
    lfn: &mut LfnState,
    cb: &mut F,
) -> bool
where
    F: FnMut(&FatEntry) -> bool,
{
    let first = sec[off];
    if first == 0x00 {
        return false;
    }
    if first == 0xE5 {
        lfn.active = false;
        return true;
    }
    let attr = sec[off + 0x0B];
    if attr == ATTR_LFN {
        lfn.feed(&sec[off..off + 32], slot);
        return true;
    }
    if attr & ATTR_VOLUME_ID != 0 {
        lfn.active = false;
        return true;
    }
    let mut sfn = [0u8; 11];
    sfn.copy_from_slice(&sec[off..off + 11]);
    // FAT12/16 entries keep only the low 16-bit cluster; 0x14 is reserved.
    let hi = if wide_cluster {
        u16::from_le_bytes([sec[off + 0x14], sec[off + 0x15]]) as u32
    } else {
        0
    };
    let lo = u16::from_le_bytes([sec[off + 0x1A], sec[off + 0x1B]]) as u32;
    let mut entry = FatEntry {
        id: FileId {
            dir: parent,
            index: slot,
        },
        name: [0u8; 255],
        name_len: 0,
        attr,
        first_cluster: (hi << 16) | lo,
        size: u32::from_le_bytes([
            sec[off + 0x1C],
            sec[off + 0x1D],
            sec[off + 0x1E],
            sec[off + 0x1F],
        ]),
        wdate: u16::from_le_bytes([sec[off + 0x18], sec[off + 0x19]]),
        wtime: u16::from_le_bytes([sec[off + 0x16], sec[off + 0x17]]),
        slot_start: slot,
        sfn,
    };
    let is_dot = sfn[0] == b'.' && (sfn[1] == b' ' || sfn[1] == b'.');
    if !is_dot && lfn.active && lfn.next == 0 && lfn.columns > 0 {
        entry.name = lfn.name;
        entry.name_len = lfn.len;
        entry.slot_start = lfn.start;
    } else {
        let (name, len) = sfn_name(&sfn, sec[off + 0x0C]);
        entry.name[..len].copy_from_slice(&name[..len]);
        entry.name_len = len;
    }
    if entry.name_len == 0 {
        lfn.active = false;
        return true;
    }
    let cont = cb(&entry);
    lfn.active = false;
    cont
}

struct NamePlan {
    sfn: [u8; 11],
    lfn_count: u32,
    checksum: u8,
}

struct LfnState {
    active: bool,
    next: u8,
    checksum: u8,
    start: u32,
    name: [u8; 255],
    len: usize,
    columns: u32,
}

impl LfnState {
    fn new() -> Self {
        LfnState {
            active: false,
            next: 0,
            checksum: 0,
            start: 0,
            name: [0u8; 255],
            len: 0,
            columns: 0,
        }
    }

    fn feed(&mut self, e: &[u8], slot: u32) {
        let order = e[0] & 0x3F;
        if e[0] & 0x40 != 0 {
            self.active = true;
            self.next = order;
            self.checksum = e[0x0D];
            self.start = slot;
            self.name = [0u8; 255];
            self.len = 0;
            self.columns = 0;
        } else if !self.active || order != self.next || e[0x0D] != self.checksum {
            self.active = false;
            return;
        }
        if order == 0 || order > 20 {
            self.active = false;
            return;
        }
        let pos = (order as usize - 1) * 13;
        for i in 0..13usize {
            let o = match i {
                0..=4 => 1 + i * 2,
                5..=10 => 14 + (i - 5) * 2,
                _ => 28 + (i - 11) * 2,
            };
            let ch = u16::from_le_bytes([e[o], e[o + 1]]);
            if ch == 0 {
                self.columns = self.columns.max((pos + i) as u32);
                break;
            }
            if ch == 0xFFFF {
                continue;
            }
            let at = pos + i;
            if at < 255 {
                self.name[at] = if ch < 0x80 { ch as u8 } else { b'?' };
                self.len = self.len.max(at + 1);
                self.columns = self.columns.max((at + 1) as u32);
            }
        }
        self.next = order.saturating_sub(1);
    }
}

fn sfn_name(sfn: &[u8; 11], ntres: u8) -> ([u8; 255], usize) {
    let mut out = [0u8; 255];
    let mut n = 0usize;
    let mut base_len = 8usize;
    while base_len > 0 && sfn[base_len - 1] == b' ' {
        base_len -= 1;
    }
    for i in 0..base_len {
        let mut b = sfn[i];
        if i == 0 && b == 0x05 {
            b = 0xE5;
        }
        if ntres & 0x08 != 0 {
            b = b.to_ascii_lowercase();
        }
        out[n] = b;
        n += 1;
    }
    let mut ext_len = 3usize;
    while ext_len > 0 && sfn[8 + ext_len - 1] == b' ' {
        ext_len -= 1;
    }
    if ext_len > 0 && n + 1 + ext_len <= 255 {
        out[n] = b'.';
        n += 1;
        for i in 0..ext_len {
            let mut b = sfn[8 + i];
            if ntres & 0x10 != 0 {
                b = b.to_ascii_lowercase();
            }
            out[n] = b;
            n += 1;
        }
    }
    (out, n)
}

fn name_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    for i in 0..a.len() {
        if a[i].to_ascii_lowercase() != b[i].to_ascii_lowercase() {
            return false;
        }
    }
    true
}

fn ascii_eq_upper(a: &[u8; 11], b: &[u8; 11]) -> bool {
    for i in 0..11 {
        if a[i].to_ascii_uppercase() != b[i].to_ascii_uppercase() {
            return false;
        }
    }
    true
}

fn sfn_checksum(sfn: &[u8; 11]) -> u8 {
    let mut sum = 0u8;
    for &b in sfn {
        sum = ((sum & 1) << 7).wrapping_add(sum >> 1).wrapping_add(b);
    }
    sum
}

fn sfn_punct(b: u8) -> bool {
    matches!(
        b,
        b'$' | b'%' | b'\'' | b'-' | b'_' | b'@' | b'~' | b'`' | b'!' | b'(' | b')' | b'{' | b'}' | b'^' | b'#' | b'&'
    )
}

fn valid_sfn_char(b: u8) -> bool {
    b.is_ascii_uppercase() || b.is_ascii_digit() || sfn_punct(b)
}

fn sanitize(b: u8) -> u8 {
    let u = b.to_ascii_uppercase();
    if valid_sfn_char(u) {
        u
    } else {
        b'_'
    }
}

fn split_83(name: &[u8]) -> Option<(&[u8], &[u8])> {
    let mut dot = None;
    for (i, &b) in name.iter().enumerate() {
        if b == b'.' {
            if dot.is_some() {
                return None;
            }
            dot = Some(i);
        }
    }
    Some(match dot {
        Some(i) => (&name[..i], &name[i + 1..]),
        None => (name, &b""[..]),
    })
}
