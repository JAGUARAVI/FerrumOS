//! exFAT driver: read/write, UTF-16 names, allocation bitmap, FAT chains.
//!
//! exFAT is the default filesystem on SDXC cards and most large USB drives.
//! This driver mounts one exFAT volume over a [`VolumeDevice`] and implements
//! the VFS object operations: case-insensitive lookup through the volume's
//! up-case table, directory iteration, arbitrary-offset reads with the
//! valid-data-length zero-fill rule, stat, create/write/truncate/unlink/
//! mkdir/rmdir/rename, allocation-bitmap maintenance, FAT chains for
//! non-contiguous streams and `NoFatChain` for contiguous ones.
//!
//! On-disk structure implemented (Microsoft exFAT specification, revision
//! 1.00):
//!
//! * main boot sector + 10 following boot sectors, the boot-checksum sector
//!   and the backup boot region; the 32-bit checksum excludes VolumeFlags and
//!   PercentInUse;
//! * the root directory as a FAT chain, with the `0x81` allocation-bitmap and
//!   `0x82` up-case-table metadata entries (contiguous metadata streams);
//! * entry sets: primary `0x85`, stream extension `0xC0`, file-name `0xC1`
//!   entries (UTF-16LE, 15 units each), the 16-bit set checksum and the
//!   16-bit up-cased name hash;
//! * the volume label `0x83` (not a file) and benign/vendor entries skipped;
//! * deleted entry sets (bit 7 of every entry type clear) and the end-of-
//!   directory `0x00` marker.
//!
//! Writes maintain the allocation bitmap, the FAT, the entry-set checksums,
//! the volume dirty flag (VolumeFlags bit 1 in both boot regions) and the
//! percent-in-use field.  `sync` flushes the bitmap, clears the dirty flag and
//! flushes the device; unmount calls it.  Rename keeps the VFS object id valid
//! even when a longer name forces the entry set to move: the driver remembers
//! the old-slot -> new-slot forwarding pair for the lifetime of the mount.
//!
//! Deliberately unsupported and reported, never guessed at:
//!
//! * TexFAT (`NumberOfFats == 2`, two allocation bitmaps) is refused;
//! * a dirty volume or one with MediaFailure is refused for read-write and
//!   still mounts read-only;
//! * a boot-region checksum mismatch, a bad up-case-table checksum, a
//!   truncated bitmap, an out-of-range cluster or a cyclic chain is
//!   `Corrupt`; the volume is never reinterpreted as FAT;
//! * no journal, no exFAT compression (there is none), no encryption, no
//!   POSIX owner/mode fields (mode/uid/gid are synthesized as for FAT), no
//!   symlinks, hard links, xattrs or ACLs;
//! * a 512-byte exFAT volume on a 4Kn device is refused because it cannot be
//!   addressed; a matching 4Kn volume is handled by the sector-size checks but
//!   is not exercised by the M1 gate;
//! * directory entry sets are capped at 16,384 entries and metadata streams
//!   at 16 MiB (bitmap) / 128 KiB (up-case), so an absurd volume fails with a
//!   named error instead of exhausting the kernel heap.

use crate::block::{BlockError, VolumeDevice, MAX_SECTOR_SIZE};
use alloc::vec;
use alloc::vec::Vec;
use core::cmp;

/// Entry type: end of directory.  All later entries are free.
pub const ENTRY_END: u8 = 0x00;
/// Entry type: allocation bitmap (critical primary).
pub const ENTRY_BITMAP: u8 = 0x81;
/// Entry type: up-case table (critical primary).
pub const ENTRY_UPCASE: u8 = 0x82;
/// Entry type: volume label (critical primary, not a file).
pub const ENTRY_LABEL: u8 = 0x83;
/// Entry type: file/directory primary entry.
pub const ENTRY_FILE: u8 = 0x85;
/// Entry type: stream extension (critical secondary).
pub const ENTRY_STREAM: u8 = 0xC0;
/// Entry type: file name (critical secondary).
pub const ENTRY_NAME: u8 = 0xC1;
/// Entry type: volume GUID (benign primary).
pub const ENTRY_VOLUME_GUID: u8 = 0xA0;
/// Entry type: TexFAT padding (benign primary).
pub const ENTRY_TEXFAT_PAD: u8 = 0xA1;
/// Entry type: Windows CE access-control entry (benign primary).
pub const ENTRY_WINCE_ACL: u8 = 0xA2;

pub const ATTR_READ_ONLY: u16 = 0x01;
pub const ATTR_HIDDEN: u16 = 0x02;
pub const ATTR_SYSTEM: u16 = 0x04;
pub const ATTR_DIRECTORY: u16 = 0x10;
pub const ATTR_ARCHIVE: u16 = 0x20;

const FAT_FREE: u32 = 0;
const FAT_BAD: u32 = 0xFFFF_FFF7;
const FAT_EOC_MIN: u32 = 0xFFFF_FFF8;
const FAT_EOC: u32 = 0xFFFF_FFFF;

const VOLUME_DIRTY: u16 = 0x0002;
const VOLUME_MEDIA_FAILURE: u16 = 0x0004;

const MAX_NAME_UNITS: usize = 255;
const MAX_SET_ENTRIES: usize = 1 + 1 + 17; // primary + stream + 17 name entries
const MAX_SET_BYTES: usize = 32 * MAX_SET_ENTRIES;
const MAX_DIR_ENTRIES: usize = 16_384;
const MAX_BITMAP_BYTES: u64 = 16 * 1024 * 1024;
const MAX_UPCASE_BYTES: u64 = 256 * 1024;
/// Directory stream offsets are carried in the low 31 bits of a VFS id, so a
/// single directory may not exceed 2 GiB of entry slots.  The 16,384-entry
/// cap above is far smaller.
const MAX_DIR_BYTES: u64 = 0x7FFF_FFE0;
/// Sentinel directory offset for the volume root (which has no entry set).
const ROOT_OFF: u32 = 0x7FFF_FFFF;
/// Upper bound on a single file's length: the cluster heap size.
const MAX_FILE_BYTES: u64 = 0xFFFF_FFFF * 32 * 1024 * 1024;

/// What the exFAT driver makes of a volume's boot sector.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Probe {
    /// No exFAT OEM name at offset 3.
    NotExfat,
    /// A boot region this driver would mount.
    Mountable,
    /// An exFAT-shaped boot region this driver refuses, and why.
    Rejected(Error),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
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
    /// The volume's VolumeDirty flag is set, so a read-write mount is refused.
    Dirty,
}

impl From<BlockError> for Error {
    fn from(e: BlockError) -> Self {
        match e {
            BlockError::ReadOnly => Error::ReadOnly,
            _ => Error::Io,
        }
    }
}

/// Where one file/directory entry set lives: `dir` is the first cluster of
/// the parent directory, `off` the byte offset of the primary entry in that
/// directory's stream.  `dir_nofat` records whether the parent directory uses
/// `NoFatChain` (Linux and this driver both set it for new directories).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileId {
    pub dir: u32,
    pub off: u32,
    pub dir_nofat: bool,
}

/// One parsed file/directory entry set.  The name is kept as UTF-16 code
/// units so lookup can compare through the volume's up-case table without a
/// lossy round trip; the VFS layer converts to UTF-8 when it needs bytes.
#[derive(Clone, Copy)]
pub struct Entry {
    pub id: FileId,
    pub name: [u16; MAX_NAME_UNITS],
    pub name_len: u8,
    pub attr: u16,
    pub first_cluster: u32,
    pub data_length: u64,
    pub valid_length: u64,
    pub no_fat_chain: bool,
    pub create_ts: u32,
    pub modify_ts: u32,
    pub access_ts: u32,
    pub create_10ms: u8,
    pub modify_10ms: u8,
    pub create_off: u8,
    pub modify_off: u8,
    pub access_off: u8,
    pub set_entries: u8,
}

impl Entry {
    pub fn is_dir(&self) -> bool {
        self.attr & ATTR_DIRECTORY != 0
    }

    pub fn name_units(&self) -> &[u16] {
        &self.name[..self.name_len as usize]
    }
}

/// A validated boot region.  Produced only by [`Boot::parse`], so `mount`
/// cannot act on fields the probe did not validate.
struct Boot {
    bps: u32,
    spc_shift: u8,
    cluster_size: u32,
    fat_offset: u32,
    fat_length: u32,
    heap_offset: u32,
    cluster_count: u32,
    root_cluster: u32,
    serial: u32,
    revision: u16,
    flags: u16,
    percent_in_use: u8,
    nfats: u8,
}

/// A resolved directory stream.  `data_len == 0` means "walk the FAT chain"
/// (used for the root, which has no entry set of its own).
#[derive(Clone, Copy)]
struct DirRef {
    first: u32,
    nofat: bool,
    data_len: u64,
}

pub struct Exfat {
    dev: VolumeDevice,
    bps: u32,
    spc_shift: u8,
    cluster_size: u32,
    fat_offset: u32,
    fat_length: u32,
    heap_offset: u32,
    cluster_count: u32,
    root_cluster: u32,
    serial: u32,
    revision: u16,
    volume_flags: u16,
    percent_in_use: u8,
    bitmap_cluster: u32,
    bitmap_len: u64,
    bitmap: Vec<u8>,
    bitmap_dirty: bool,
    upcase_cluster: u32,
    upcase_len: u64,
    upcase_checksum: u32,
    upcase: Vec<u16>,
    free_clusters: u32,
    next_free: u32,
    root_clusters: u32,
    allocatable: bool,
    dirty: bool,
    /// One-entry cache of the most recently reached chain position, keyed by
    /// `(first cluster, index, cluster)`.  Sequential reads and directory
    /// walks then advance one FAT entry per cluster instead of restarting.
    chain_cache: Option<(u32, u32, u32)>,
    fat_cache_lba: u64,
    fat_cache_valid: bool,
    /// One FAT sector.  Heap-backed: as an inline array this made `Exfat`
    /// (and therefore `mount::FsImpl`/`Mount`) 4,280 bytes, so every mount
    /// arm and every in-place `Mount` reset reserved a second 4 KiB
    /// temporary on the kernel stack.
    fat_cache: Vec<u8>,
    /// Old-slot -> new-slot forwarding for renames that had to relocate an
    /// entry set.  The VFS keeps a node's `file_id` across rename, so the
    /// driver must keep the old id resolvable for the lifetime of the mount.
    /// The third field is the old set's entry count; its slots are reserved
    /// from reuse so a new file cannot inherit a stale forwarding id.
    redirects: Vec<(FileId, FileId, u8)>,
}

#[inline]
fn le16(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}

#[inline]
fn le32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}

#[inline]
fn le64(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes([
        b[o],
        b[o + 1],
        b[o + 2],
        b[o + 3],
        b[o + 4],
        b[o + 5],
        b[o + 6],
        b[o + 7],
    ])
}

/// The 32-bit boot-region checksum: rotate right one bit, add the next byte.
/// VolumeFlags (106/107) and PercentInUse (112) are excluded.
fn boot_checksum(region: &[u8]) -> u32 {
    let mut cs = 0u32;
    for (i, &b) in region.iter().enumerate() {
        if i == 106 || i == 107 || i == 112 {
            continue;
        }
        cs = cs.rotate_right(1).wrapping_add(b as u32);
    }
    cs
}

/// The 32-bit up-case-table checksum (same rotate/add rule, no exclusions).
fn table_checksum(data: &[u8]) -> u32 {
    let mut cs = 0u32;
    for &b in data {
        cs = cs.rotate_right(1).wrapping_add(b as u32);
    }
    cs
}

/// The 16-bit entry-set checksum.  Bytes 2 and 3 of the primary entry (the
/// SetChecksum field itself) are excluded.
fn set_checksum(data: &[u8]) -> u16 {
    let mut cs = 0u16;
    for (i, &b) in data.iter().enumerate() {
        if i == 2 || i == 3 {
            continue;
        }
        cs = cs.rotate_right(1).wrapping_add(b as u16);
    }
    cs
}

impl Boot {
    fn parse(
        volume: usize,
        sector0: &[u8],
        dev_ss: usize,
        dev_sectors: u64,
    ) -> Result<Self, Error> {
        if dev_ss < 512 || sector0.len() < dev_ss {
            return Err(Error::Io);
        }
        if &sector0[3..11] != b"EXFAT   " {
            return Err(Error::BadBpb);
        }
        if sector0[510] != 0x55 || sector0[511] != 0xAA {
            return Err(Error::BadBpb);
        }
        // MustBeZero: bytes 11..64 must be zero.  A nonzero field means this
        // is not a boot sector this driver understands.
        if sector0[11..64].iter().any(|&b| b != 0) {
            return Err(Error::BadBpb);
        }
        let volume_length = le64(sector0, 72);
        let fat_offset = le32(sector0, 80);
        let fat_length = le32(sector0, 84);
        let heap_offset = le32(sector0, 88);
        let cluster_count = le32(sector0, 92);
        let root_cluster = le32(sector0, 96);
        let serial = le32(sector0, 100);
        let revision = le16(sector0, 104);
        let flags = le16(sector0, 106);
        let bps_shift = sector0[108];
        let spc_shift = sector0[109];
        let nfats = sector0[110];
        let percent_in_use = sector0[112];

        if !(9..=12).contains(&bps_shift) {
            return Err(Error::BadBpb);
        }
        let bps = 1u32 << bps_shift;
        if bps as usize != dev_ss {
            // A 512-byte exFAT volume on a 4Kn device (or the reverse) cannot
            // be addressed without an invented sector translation layer.
            crate::kprintln!(
                "exfat: boot sector size {} does not match device logical sector size {}; refusing",
                bps,
                dev_ss
            );
            return Err(Error::BadBpb);
        }
        if spc_shift > 25 {
            return Err(Error::BadBpb);
        }
        let spc = 1u32 << spc_shift;
        let cluster_size = bps.checked_mul(spc).ok_or(Error::BadBpb)?;
        // The specification's maximum cluster size is 32 MiB.
        if cluster_size > 32 * 1024 * 1024 {
            return Err(Error::BadBpb);
        }
        if nfats != 1 && nfats != 2 {
            return Err(Error::BadBpb);
        }
        if percent_in_use > 100 && percent_in_use != 0xFF {
            return Err(Error::BadBpb);
        }
        if volume_length == 0 || volume_length > dev_sectors {
            return Err(Error::BadBpb);
        }
        if fat_offset < 24 || fat_length == 0 {
            return Err(Error::BadBpb);
        }
        if cluster_count == 0 || cluster_count > 0xFFFF_FFF5 {
            return Err(Error::BadBpb);
        }
        if root_cluster < 2 || root_cluster >= cluster_count + 2 {
            return Err(Error::BadBpb);
        }
        let fat_end = (fat_offset as u64)
            .checked_add(fat_length as u64 * nfats as u64)
            .ok_or(Error::BadBpb)?;
        if (heap_offset as u64) < fat_end {
            return Err(Error::BadBpb);
        }
        let heap_end = (heap_offset as u64)
            .checked_add(cluster_count as u64 * spc as u64)
            .ok_or(Error::BadBpb)?;
        if heap_end > volume_length {
            return Err(Error::BadBpb);
        }
        // Every cluster (plus FAT[0]/FAT[1]) needs a 32-bit FAT entry.
        let fat_bytes = fat_length as u64 * bps as u64;
        if fat_bytes < (cluster_count as u64 + 2) * 4 {
            return Err(Error::BadBpb);
        }

        // Main boot region: sector 0 plus sectors 1..10, checksummed into
        // sector 11.  The backup region is sectors 12..22 with its checksum
        // in sector 23.
        let region_len = 11 * dev_ss;
        let mut region = vec![0u8; region_len];
        region[..dev_ss].copy_from_slice(&sector0[..dev_ss]);
        crate::block::read_bytes(volume, dev_ss as u64, &mut region[dev_ss..])
            .map_err(Error::from)?;
        let cs = boot_checksum(&region);
        let mut sec = [0u8; MAX_SECTOR_SIZE];
        crate::block::read_bytes(volume, (11 * dev_ss) as u64, &mut sec[..dev_ss])
            .map_err(Error::from)?;
        for i in 0..(dev_ss / 4) {
            if le32(&sec, i * 4) != cs {
                crate::kprintln!("exfat: boot region checksum mismatch; refusing");
                return Err(Error::Corrupt);
            }
        }

        let mut backup = vec![0u8; region_len];
        crate::block::read_bytes(volume, (12 * dev_ss) as u64, &mut backup)
            .map_err(Error::from)?;
        if &backup[3..11] != b"EXFAT   " || backup[510] != 0x55 || backup[511] != 0xAA {
            crate::kprintln!("exfat: backup boot region is missing or malformed; refusing");
            return Err(Error::Corrupt);
        }
        let bcs = boot_checksum(&backup);
        crate::block::read_bytes(volume, (23 * dev_ss) as u64, &mut sec[..dev_ss])
            .map_err(Error::from)?;
        for i in 0..(dev_ss / 4) {
            if le32(&sec, i * 4) != bcs {
                crate::kprintln!("exfat: backup boot region checksum mismatch; refusing");
                return Err(Error::Corrupt);
            }
        }
        // The backup must describe the same geometry as the main boot sector;
        // a mismatch means one of them is not the volume it claims to be.
        if le64(&backup, 72) != volume_length
            || le32(&backup, 80) != fat_offset
            || le32(&backup, 84) != fat_length
            || le32(&backup, 88) != heap_offset
            || le32(&backup, 92) != cluster_count
            || le32(&backup, 96) != root_cluster
            || backup[108] != bps_shift
            || backup[109] != spc_shift
            || backup[110] != nfats
        {
            crate::kprintln!("exfat: backup boot region geometry differs from main; refusing");
            return Err(Error::Corrupt);
        }

        Ok(Boot {
            bps,
            spc_shift,
            cluster_size,
            fat_offset,
            fat_length,
            heap_offset,
            cluster_count,
            root_cluster,
            serial,
            revision,
            flags,
            percent_in_use,
            nfats,
        })
    }
}

/// Identify an exFAT volume without claiming a boot region the driver would
/// refuse.  Detection order in `mount.rs` calls this only when the OEM name
/// is present, so a non-exFAT volume costs no extra I/O.
pub fn probe_volume(volume: usize, sector_size: usize, sectors: u64) -> Probe {
    if sector_size != 512 && sector_size != MAX_SECTOR_SIZE {
        return Probe::NotExfat;
    }
    let mut s0 = [0u8; MAX_SECTOR_SIZE];
    if crate::block::read_sectors(volume, 0, 1, &mut s0[..sector_size]).is_err() {
        return Probe::NotExfat;
    }
    if &s0[3..11] != b"EXFAT   " {
        return Probe::NotExfat;
    }
    match Boot::parse(volume, &s0[..sector_size], sector_size, sectors) {
        Ok(_) => Probe::Mountable,
        Err(e) => Probe::Rejected(e),
    }
}

/// Decode UTF-8 to UTF-16 code units.  Rejects overlong forms, surrogates,
/// values above U+10FFFF and a zero unit (VFS names are NUL-free).
fn utf8_to_utf16(src: &[u8], out: &mut [u16; MAX_NAME_UNITS]) -> Result<usize, Error> {
    let mut n = 0usize;
    let mut i = 0usize;
    while i < src.len() {
        let b0 = src[i];
        let (cp, len) = if b0 < 0x80 {
            (b0 as u32, 1)
        } else if b0 & 0xE0 == 0xC0 {
            if i + 1 >= src.len() {
                return Err(Error::InvalidName);
            }
            let cp = ((b0 as u32 & 0x1F) << 6) | (src[i + 1] as u32 & 0x3F);
            if cp < 0x80 || src[i + 1] & 0xC0 != 0x80 {
                return Err(Error::InvalidName);
            }
            (cp, 2)
        } else if b0 & 0xF0 == 0xE0 {
            if i + 2 >= src.len() {
                return Err(Error::InvalidName);
            }
            let cp = ((b0 as u32 & 0x0F) << 12)
                | ((src[i + 1] as u32 & 0x3F) << 6)
                | (src[i + 2] as u32 & 0x3F);
            if cp < 0x800
                || cp >= 0xD800 && cp <= 0xDFFF
                || src[i + 1] & 0xC0 != 0x80
                || src[i + 2] & 0xC0 != 0x80
            {
                return Err(Error::InvalidName);
            }
            (cp, 3)
        } else if b0 & 0xF8 == 0xF0 {
            if i + 3 >= src.len() {
                return Err(Error::InvalidName);
            }
            let cp = ((b0 as u32 & 0x07) << 18)
                | ((src[i + 1] as u32 & 0x3F) << 12)
                | ((src[i + 2] as u32 & 0x3F) << 6)
                | (src[i + 3] as u32 & 0x3F);
            if cp < 0x10000
                || cp > 0x10FFFF
                || src[i + 1] & 0xC0 != 0x80
                || src[i + 2] & 0xC0 != 0x80
                || src[i + 3] & 0xC0 != 0x80
            {
                return Err(Error::InvalidName);
            }
            (cp, 4)
        } else {
            return Err(Error::InvalidName);
        };
        if cp == 0 {
            return Err(Error::InvalidName);
        }
        if cp >= 0x10000 {
            if n + 2 > MAX_NAME_UNITS {
                return Err(Error::NameTooLong);
            }
            let v = cp - 0x10000;
            out[n] = 0xD800 | (v >> 10) as u16;
            out[n + 1] = 0xDC00 | (v & 0x3FF) as u16;
            n += 2;
        } else {
            if n + 1 > MAX_NAME_UNITS {
                return Err(Error::NameTooLong);
            }
            out[n] = cp as u16;
            n += 1;
        }
        i += len;
    }
    Ok(n)
}

/// Encode UTF-16 code units as UTF-8.  `out` must have room for the encoded
/// name; a name that cannot fit is `NameTooLong`, never silently truncated.
fn utf16_to_utf8(name: &[u16], out: &mut [u8]) -> Result<usize, Error> {
    let mut n = 0usize;
    let mut i = 0usize;
    while i < name.len() {
        let u = name[i];
        let cp = if u >= 0xD800 && u <= 0xDBFF {
            if i + 1 >= name.len() {
                return Err(Error::Corrupt);
            }
            let lo = name[i + 1];
            if lo < 0xDC00 || lo > 0xDFFF {
                return Err(Error::Corrupt);
            }
            i += 1;
            0x10000 + (((u as u32 - 0xD800) << 10) | (lo as u32 - 0xDC00))
        } else if u >= 0xDC00 && u <= 0xDFFF {
            return Err(Error::Corrupt);
        } else {
            u as u32
        };
        let need = if cp < 0x80 {
            1
        } else if cp < 0x800 {
            2
        } else if cp < 0x10000 {
            3
        } else {
            4
        };
        if n + need > out.len() {
            return Err(Error::NameTooLong);
        }
        match need {
            1 => {
                out[n] = cp as u8;
            }
            2 => {
                out[n] = 0xC0 | (cp >> 6) as u8;
                out[n + 1] = 0x80 | (cp & 0x3F) as u8;
            }
            3 => {
                out[n] = 0xE0 | (cp >> 12) as u8;
                out[n + 1] = 0x80 | ((cp >> 6) & 0x3F) as u8;
                out[n + 2] = 0x80 | (cp & 0x3F) as u8;
            }
            _ => {
                out[n] = 0xF0 | (cp >> 18) as u8;
                out[n + 1] = 0x80 | ((cp >> 12) & 0x3F) as u8;
                out[n + 2] = 0x80 | ((cp >> 6) & 0x3F) as u8;
                out[n + 3] = 0x80 | (cp & 0x3F) as u8;
            }
        }
        n += need;
        i += 1;
    }
    Ok(n)
}

/// VFS-facing wrapper around the UTF-16 decoder; the mount layer converts an
/// entry name to its byte string for `EntryInfo`.
pub fn utf16_name_to_utf8(name: &[u16], out: &mut [u8]) -> Result<usize, Error> {
    utf16_to_utf8(name, out)
}

/// Unix seconds of an entry's last-modified timestamp.
pub fn entry_mtime(e: &Entry) -> u64 {
    packed_to_unix(e.modify_ts, e.modify_off)
}

/// Unix seconds of an entry's last-access timestamp.
pub fn entry_atime(e: &Entry) -> u64 {
    packed_to_unix(e.access_ts, e.access_off)
}

/// Unix seconds of an entry's creation timestamp.
pub fn entry_ctime(e: &Entry) -> u64 {
    packed_to_unix(e.create_ts, e.create_off)
}

/// Windows-invalid exFAT name characters plus the two relative names.  The
/// driver is the only writer of the volumes it mounts, so rejecting these is
/// a creation policy, not a reader restriction.
fn validate_name(name: &[u16]) -> Result<(), Error> {
    if name.is_empty() {
        return Err(Error::InvalidName);
    }
    if name.len() > MAX_NAME_UNITS {
        return Err(Error::NameTooLong);
    }
    if name.len() == 1 && name[0] == b'.' as u16 {
        return Err(Error::InvalidName);
    }
    if name.len() == 2 && name[0] == b'.' as u16 && name[1] == b'.' as u16 {
        return Err(Error::InvalidName);
    }
    for &u in name {
        if u < 0x20 {
            return Err(Error::InvalidName);
        }
        match u {
            0x22 | 0x2A | 0x2F | 0x3A | 0x3C | 0x3E | 0x3F | 0x5C | 0x7C => {
                return Err(Error::InvalidName)
            }
            _ => {}
        }
    }
    Ok(())
}

/// Packed exFAT timestamp: 2-second units, minute, hour, day, month, year.
fn packed_datetime(ts: u32) -> Option<(u16, u8, u8, u8, u8, u8)> {
    if ts == 0 {
        return None;
    }
    let sec = ((ts & 0x1F) * 2) as u8;
    let minute = ((ts >> 5) & 0x3F) as u8;
    let hour = ((ts >> 11) & 0x1F) as u8;
    let day = ((ts >> 16) & 0x1F) as u8;
    let month = ((ts >> 21) & 0x0F) as u8;
    let year = 1980 + ((ts >> 25) & 0x7F) as u16;
    Some((year, month, day, hour, minute, sec))
}

/// Convert a packed timestamp plus UTC offset to Unix seconds.  A zero or
/// invalid (bit 7 set) offset is interpreted as UTC, which is QEMU's RTC
/// convention and what this driver writes for new entries.
fn packed_to_unix(ts: u32, off: u8) -> u64 {    let Some((year, month, day, hour, minute, second)) = packed_datetime(ts) else {
        return 0;
    };
    let dt = crate::rtc::DateTime {
        year,
        month: month.max(1).min(12),
        day: day.max(1).min(31),
        hour: hour.min(23),
        minute: minute.min(59),
        second: second.min(59),
        weekday: 0,
    };
    let mut secs = dt.unix().unwrap_or(0) as i64;
    if off & 0x80 == 0 {
        let raw = (off & 0x7F) as i16;
        let v = if raw & 0x40 != 0 { raw - 0x80 } else { raw };
        secs -= v as i64 * 15 * 60;
    }
    if secs < 0 {
        0
    } else {
        secs as u64
    }
}

/// Convert Unix seconds to a packed UTC timestamp (offset byte 0).
fn unix_to_packed(secs: u64) -> u32 {
    let dt = crate::rtc::DateTime::from_unix(secs);
    let year = dt.year.clamp(1980, 2107) as u32;
    let month = dt.month.clamp(1, 12) as u32;
    let day = dt.day.clamp(1, 31) as u32;
    let hour = (dt.hour.min(23)) as u32;
    let minute = (dt.minute.min(59)) as u32;
    let second = (dt.second.min(59) / 2) as u32;
    ((year - 1980) << 25) | (month << 21) | (day << 16) | (hour << 11) | (minute << 5) | second
}

impl Exfat {
    pub fn mount(dev: VolumeDevice, writable: bool) -> Result<Self, Error> {
        let dev_ss = dev.sector_size();
        if dev_ss != 512 && dev_ss != MAX_SECTOR_SIZE {
            return Err(Error::Unsupported);
        }
        let mut s0 = [0u8; MAX_SECTOR_SIZE];
        dev.read_sectors(0, 1, &mut s0[..dev_ss])?;
        let boot = Boot::parse(dev.volume as usize, &s0[..dev_ss], dev_ss, dev.sector_count())?;

        if boot.nfats != 1 {
            crate::kprintln!(
                "exfat: NumberOfFats={} (TexFAT) is not supported; refusing",
                boot.nfats
            );
            return Err(Error::Unsupported);
        }
        if writable && boot.flags & VOLUME_DIRTY != 0 {
            crate::kprintln!(
                "exfat: volume is dirty (VolumeDirty set); refusing read-write mount \
                 (mount read-only or run fsck.exfat)"
            );
            return Err(Error::Dirty);
        }
        if writable && boot.flags & VOLUME_MEDIA_FAILURE != 0 {
            crate::kprintln!(
                "exfat: volume reports MediaFailure; refusing read-write mount"
            );
            return Err(Error::ReadOnly);
        }

        let mut fs = Exfat {
            dev,
            bps: boot.bps,
            spc_shift: boot.spc_shift,
            cluster_size: boot.cluster_size,
            fat_offset: boot.fat_offset,
            fat_length: boot.fat_length,
            heap_offset: boot.heap_offset,
            cluster_count: boot.cluster_count,
            root_cluster: boot.root_cluster,
            serial: boot.serial,
            revision: boot.revision,
            volume_flags: boot.flags,
            percent_in_use: boot.percent_in_use,
            bitmap_cluster: 0,
            bitmap_len: 0,
            bitmap: Vec::new(),
            bitmap_dirty: false,
            upcase_cluster: 0,
            upcase_len: 0,
            upcase_checksum: 0,
            upcase: Vec::new(),
            free_clusters: 0,
            next_free: 2,
            root_clusters: 0,
            allocatable: false,
            dirty: false,
            chain_cache: None,
            fat_cache_lba: 0,
            fat_cache_valid: false,
            fat_cache: alloc::vec![0u8; MAX_SECTOR_SIZE],
            redirects: Vec::new(),
        };
        fs.root_clusters = fs.chain_clusters(fs.root_cluster)?;
        fs.load_root_meta()?;
        fs.load_bitmap()?;
        fs.load_upcase()?;
        fs.validate_root()?;
        fs.allocatable = writable && !fs.dev.is_read_only();
        crate::kprintln!(
            "exfat: {} clusters x {} B, serial 0x{:08x}, rev {}.{}, mounted {}",
            fs.cluster_count,
            fs.cluster_size,
            fs.serial,
            fs.revision >> 8,
            fs.revision & 0xFF,
            if fs.allocatable { "read/write" } else { "read-only" }
        );
        Ok(fs)
    }

    pub fn root_id(&self) -> FileId {
        FileId {
            dir: self.root_cluster,
            off: ROOT_OFF,
            dir_nofat: false,
        }
    }

    pub fn cluster_size(&self) -> u32 {
        self.cluster_size
    }

    pub fn cluster_count(&self) -> u32 {
        self.cluster_count
    }

    pub fn free_clusters(&self) -> u32 {
        self.free_clusters
    }

    pub fn free_bytes(&self) -> u64 {
        self.free_clusters as u64 * self.cluster_size as u64
    }

    pub fn total_bytes(&self) -> u64 {
        self.cluster_count as u64 * self.cluster_size as u64
    }

    pub fn read_only(&self) -> bool {
        !self.allocatable
    }

    #[inline]
    fn bps(&self) -> usize {
        self.bps as usize
    }

    fn writable(&self) -> Result<(), Error> {
        if !self.allocatable {
            return Err(Error::ReadOnly);
        }
        Ok(())
    }

    #[inline]
    fn valid_cluster(&self, c: u32) -> bool {
        c >= 2 && c < self.cluster_count + 2
    }

    #[inline]
    fn max_cluster(&self) -> u32 {
        self.cluster_count + 2
    }

    fn cluster_sector(&self, c: u32) -> u64 {
        self.heap_offset as u64 + (c as u64 - 2) * (1u64 << self.spc_shift)
    }

    fn clusters_for_len(&self, len: u64) -> u32 {
        if len == 0 {
            0
        } else {
            ((len + self.cluster_size as u64 - 1) / self.cluster_size as u64) as u32
        }
    }

    // -- raw FAT and cluster I/O -------------------------------------------

    fn fat_get(&mut self, c: u32) -> Result<u32, Error> {
        if c >= self.cluster_count + 2 {
            return Err(Error::Corrupt);
        }
        let byte = self.fat_offset as u64 * self.bps as u64 + c as u64 * 4;
        let lba = byte / self.bps as u64;
        let within = (byte % self.bps as u64) as usize;
        if !self.fat_cache_valid || self.fat_cache_lba != lba {
            let bps = self.bps();
            self.dev
                .read_sectors(lba, 1, &mut self.fat_cache[..bps])?;
            self.fat_cache_lba = lba;
            self.fat_cache_valid = true;
        }
        Ok(le32(&self.fat_cache, within))
    }

    fn fat_set(&mut self, c: u32, val: u32) -> Result<(), Error> {
        if c >= self.cluster_count + 2 {
            return Err(Error::Corrupt);
        }
        let byte = self.fat_offset as u64 * self.bps as u64 + c as u64 * 4;
        let lba = byte / self.bps as u64;
        let within = (byte % self.bps as u64) as usize;
        if !self.fat_cache_valid || self.fat_cache_lba != lba {
            let bps = self.bps();
            self.dev
                .read_sectors(lba, 1, &mut self.fat_cache[..bps])?;
            self.fat_cache_lba = lba;
            self.fat_cache_valid = true;
        }
        self.fat_cache[within..within + 4].copy_from_slice(&val.to_le_bytes());
        let bps = self.bps();
        self.dev
            .write_sectors(lba, 1, &self.fat_cache[..bps])?;
        Ok(())
    }

    /// Follow one FAT entry.  `None` is end-of-chain; free/bad/out-of-range
    /// values inside a live chain are corruption.
    fn fat_next(&mut self, c: u32) -> Result<Option<u32>, Error> {
        let v = self.fat_get(c)?;
        if v >= FAT_EOC_MIN {
            return Ok(None);
        }
        if v < 2 || v == FAT_BAD || v >= self.max_cluster() {
            return Err(Error::Corrupt);
        }
        Ok(Some(v))
    }

    fn chain_clusters(&mut self, first: u32) -> Result<u32, Error> {
        if !self.valid_cluster(first) {
            return Err(Error::Corrupt);
        }
        let mut c = first;
        let mut n = 0u32;
        loop {
            n += 1;
            if n > self.cluster_count {
                return Err(Error::Corrupt);
            }
            match self.fat_next(c)? {
                Some(next) => c = next,
                None => break,
            }
        }
        Ok(n)
    }

    fn nth_cluster(&mut self, first: u32, index: u32, nofat: bool) -> Result<u32, Error> {
        if !self.valid_cluster(first) {
            return Err(Error::Corrupt);
        }
        if nofat {
            let c = first as u64 + index as u64;
            if c >= self.max_cluster() as u64 {
                return Err(Error::Corrupt);
            }
            return Ok(c as u32);
        }
        let (mut c, mut i) = match self.chain_cache {
            Some((f, ci, cc)) if f == first && ci <= index => (cc, ci),
            _ => (first, 0),
        };
        while i < index {
            c = self.fat_next(c)?.ok_or(Error::Corrupt)?;
            i += 1;
        }
        self.chain_cache = Some((first, index, c));
        Ok(c)
    }

    fn file_clusters(&mut self, e: &Entry) -> Result<u32, Error> {
        if e.first_cluster == 0 {
            return Ok(0);
        }
        if e.no_fat_chain {
            let n = self.clusters_for_len(e.data_length);
            if n == 0 {
                return Ok(0);
            }
            let end = e.first_cluster as u64 + n as u64;
            if end > self.max_cluster() as u64 {
                return Err(Error::Corrupt);
            }
            Ok(n)
        } else {
            self.chain_clusters(e.first_cluster)
        }
    }

    fn read_cluster_sector(&self, c: u32) -> u64 {
        self.cluster_sector(c)
    }

    fn read_bytes_raw(&self, byte_off: u64, out: &mut [u8]) -> Result<(), Error> {
        self.dev.read_bytes(byte_off, out).map_err(Error::from)
    }

    /// Read-modify-write an arbitrary byte range, preserving bytes outside
    /// `data`.  Every write path uses this so a partial sector never clobbers
    /// a neighbouring directory entry or the tail of a file.
    fn write_bytes_raw(&mut self, byte_off: u64, data: &[u8]) -> Result<(), Error> {
        if data.is_empty() {
            return Ok(());
        }
        let ss = self.bps as u64;
        let mut pos = 0usize;
        while pos < data.len() {
            let off = byte_off + pos as u64;
            let lba = off / ss;
            let within = (off % ss) as usize;
            let mut sec = [0u8; MAX_SECTOR_SIZE];
            self.dev.read_sectors(lba, 1, &mut sec[..self.bps()])?;
            let n = cmp::min(data.len() - pos, self.bps() - within);
            sec[within..within + n].copy_from_slice(&data[pos..pos + n]);
            self.dev.write_sectors(lba, 1, &sec[..self.bps()])?;
            pos += n;
        }
        Ok(())
    }

    fn zero_bytes_raw(&mut self, byte_off: u64, len: u64) -> Result<(), Error> {
        let ss = self.bps as u64;
        let zero = [0u8; MAX_SECTOR_SIZE];
        let mut pos = 0u64;
        while pos < len {
            let off = byte_off + pos;
            let lba = off / ss;
            let within = (off % ss) as usize;
            let n = cmp::min(len - pos, ss - within as u64) as usize;
            if within == 0 && n == self.bps() {
                self.dev.write_sectors(lba, 1, &zero[..self.bps()])?;
            } else {
                let mut sec = [0u8; MAX_SECTOR_SIZE];
                self.dev.read_sectors(lba, 1, &mut sec[..self.bps()])?;
                for b in &mut sec[within..within + n] {
                    *b = 0;
                }
                self.dev.write_sectors(lba, 1, &sec[..self.bps()])?;
            }
            pos += n as u64;
        }
        Ok(())
    }

    fn zero_cluster(&mut self, c: u32) -> Result<(), Error> {
        if !self.valid_cluster(c) {
            return Err(Error::Corrupt);
        }
        let lba = self.cluster_sector(c);
        let sectors = 1u32 << self.spc_shift;
        let zero = [0u8; MAX_SECTOR_SIZE];
        let per = (MAX_SECTOR_SIZE / self.bps()) as u32;
        let mut done = 0u32;
        while done < sectors {
            let n = cmp::min(sectors - done, per);
            self.dev
                .write_sectors(lba + done as u64, n, &zero[..n as usize * self.bps()])?;
            done += n;
        }
        Ok(())
    }

    // -- directory entry access --------------------------------------------

    fn read_dir_entry(
        &mut self,
        first: u32,
        nofat: bool,
        off: u64,
        out: &mut [u8; 32],
    ) -> Result<(), Error> {
        if off % 32 != 0 {
            return Err(Error::Corrupt);
        }
        let cs = self.cluster_size as u64;
        let idx = (off / cs) as u32;
        let within = (off % cs) as usize;
        let c = self.nth_cluster(first, idx, nofat)?;
        let byte = self.cluster_sector(c) * self.bps as u64 + within as u64;
        self.read_bytes_raw(byte, out)
    }

    fn dir_write_bytes(
        &mut self,
        first: u32,
        nofat: bool,
        off: u64,
        data: &[u8],
    ) -> Result<(), Error> {
        let cs = self.cluster_size as u64;
        let mut done = 0usize;
        while done < data.len() {
            let o = off + done as u64;
            let idx = (o / cs) as u32;
            let within = (o % cs) as usize;
            let c = self.nth_cluster(first, idx, nofat)?;
            let n = cmp::min(data.len() - done, cs as usize - within);
            let byte = self.cluster_sector(c) * self.bps as u64 + within as u64;
            self.write_bytes_raw(byte, &data[done..done + n])?;
            done += n;
        }
        Ok(())
    }

    fn dir_len_bytes(&mut self, d: DirRef) -> Result<u64, Error> {
        if !self.valid_cluster(d.first) {
            return Err(Error::Corrupt);
        }
        if d.nofat {
            if d.data_len == 0 || d.data_len % self.cluster_size as u64 != 0 {
                return Err(Error::Corrupt);
            }
            if d.data_len > MAX_DIR_BYTES {
                return Err(Error::TooLarge);
            }
            let n = d.data_len / self.cluster_size as u64;
            if d.first as u64 + n > self.max_cluster() as u64 {
                return Err(Error::Corrupt);
            }
            return Ok(d.data_len);
        }
        let n = self.chain_clusters(d.first)?;
        let chain_bytes = n as u64 * self.cluster_size as u64;
        if d.data_len != 0 {
            if d.data_len > chain_bytes || d.data_len % self.cluster_size as u64 != 0 {
                return Err(Error::Corrupt);
            }
            if d.data_len > MAX_DIR_BYTES {
                return Err(Error::TooLarge);
            }
            return Ok(d.data_len);
        }
        if chain_bytes > MAX_DIR_BYTES {
            return Err(Error::TooLarge);
        }
        Ok(chain_bytes)
    }

    fn dir_ref(&mut self, id: FileId) -> Result<DirRef, Error> {
        if id.off == ROOT_OFF {
            if id.dir != self.root_cluster {
                return Err(Error::NotFound);
            }
            return Ok(DirRef {
                first: self.root_cluster,
                nofat: false,
                data_len: 0,
            });
        }
        let e = self.entry(id)?;
        if !e.is_dir() {
            return Err(Error::NotDirectory);
        }
        if !self.valid_cluster(e.first_cluster) {
            return Err(Error::Corrupt);
        }
        Ok(DirRef {
            first: e.first_cluster,
            nofat: e.no_fat_chain,
            data_len: e.data_length,
        })
    }

    fn resolve_id(&self, id: FileId) -> FileId {
        let mut cur = id;
        for _ in 0..8 {
            let mut next = None;
            for &(from, to, _) in self.redirects.iter().rev() {
                if from == cur {
                    next = Some(to);
                    break;
                }
            }
            match next {
                Some(n) => cur = n,
                None => break,
            }
        }
        cur
    }

    /// True when any 32-byte slot in `[start, start + need*32)` is the old
    /// primary/name slot of a relocated entry set.  Reusing such a slot would
    /// make a new file share a `FileId` with the stale forwarding entry.
    fn run_reserved(&self, dir: u32, start: u64, need: usize) -> bool {
        let end = start + (need as u64) * 32;
        for &(old, _, total) in self.redirects.iter() {
            if old.dir != dir {
                continue;
            }
            let rs = old.off as u64;
            let re = rs + (total as u64) * 32;
            if start < re && end > rs {
                return true;
            }
        }
        false
    }

    fn root_entry(&self, id: FileId) -> Entry {
        Entry {
            id,
            name: [0; MAX_NAME_UNITS],
            name_len: 0,
            attr: ATTR_DIRECTORY,
            first_cluster: self.root_cluster,
            data_length: 0,
            valid_length: 0,
            no_fat_chain: false,
            create_ts: 0,
            modify_ts: 0,
            access_ts: 0,
            create_10ms: 0,
            modify_10ms: 0,
            create_off: 0,
            modify_off: 0,
            access_off: 0,
            set_entries: 0,
        }
    }

    /// Read and validate one entry set.  `buf` receives exactly
    /// `total * 32` bytes; the returned value is the total entry count.
    fn read_raw_set(&mut self, id: FileId, buf: &mut [u8; MAX_SET_BYTES]) -> Result<usize, Error> {
        if id.off == ROOT_OFF {
            return Err(Error::NotFound);
        }
        if id.off as u64 >= MAX_DIR_BYTES {
            return Err(Error::TooLarge);
        }
        let mut primary = [0u8; 32];
        self.read_dir_entry(id.dir, id.dir_nofat, id.off as u64, &mut primary)?;
        if primary[0] != ENTRY_FILE {
            return Err(Error::NotFound);
        }
        let sc = primary[1] as usize;
        if sc < 2 || sc > MAX_SET_ENTRIES - 1 {
            return Err(Error::Corrupt);
        }
        let total = sc + 1;
        buf[..32].copy_from_slice(&primary);
        for i in 1..total {
            let mut e = [0u8; 32];
            self.read_dir_entry(
                id.dir,
                id.dir_nofat,
                id.off as u64 + (i as u64) * 32,
                &mut e,
            )?;
            buf[i * 32..(i + 1) * 32].copy_from_slice(&e);
        }
        let want = le16(buf, 2);
        let got = set_checksum(&buf[..total * 32]);
        if want != got {
            return Err(Error::Corrupt);
        }
        Ok(total)
    }

    fn upcase_unit(&self, c: u16) -> u16 {
        match self.upcase.get(c as usize) {
            Some(&u) => u,
            None => c,
        }
    }

    fn name_hash(&self, name: &[u16]) -> u16 {
        let mut h = 0u16;
        for &u in name {
            let u = self.upcase_unit(u);
            for b in u.to_le_bytes() {
                h = h.rotate_right(1).wrapping_add(b as u16);
            }
        }
        h
    }

    fn name_eq(&self, a: &[u16], b: &[u16]) -> bool {
        if a.len() != b.len() {
            return false;
        }
        a.iter()
            .zip(b.iter())
            .all(|(&x, &y)| self.upcase_unit(x) == self.upcase_unit(y))
    }

    fn parse_set(
        &self,
        set: &[u8],
        total: usize,
        id: FileId,
    ) -> Result<Entry, Error> {
        if total < 3 || total > MAX_SET_ENTRIES {
            return Err(Error::Corrupt);
        }
        if set[0] != ENTRY_FILE {
            return Err(Error::NotFound);
        }
        if set[1] as usize + 1 != total {
            return Err(Error::Corrupt);
        }
        if le16(set, 2) != set_checksum(&set[..total * 32]) {
            return Err(Error::Corrupt);
        }
        if set[32] != ENTRY_STREAM {
            return Err(Error::Corrupt);
        }
        for i in 2..total {
            if set[i * 32] != ENTRY_NAME {
                return Err(Error::Corrupt);
            }
        }
        let attr = le16(set, 4);
        let flags = set[33];
        let name_len = set[35] as usize;
        let name_hash = le16(set, 36);
        let valid_length = le64(set, 40);
        let first_cluster = le32(set, 52);
        let data_length = le64(set, 56);
        if name_len == 0 || name_len > MAX_NAME_UNITS {
            return Err(Error::Corrupt);
        }
        if valid_length > data_length {
            return Err(Error::Corrupt);
        }
        if data_length > self.total_bytes() {
            return Err(Error::Corrupt);
        }
        if data_length > 0 {
            if !self.valid_cluster(first_cluster) {
                return Err(Error::Corrupt);
            }
            if attr & ATTR_DIRECTORY != 0 && data_length % self.cluster_size as u64 != 0 {
                return Err(Error::Corrupt);
            }
        }
        let mut name = [0u16; MAX_NAME_UNITS];
        let name_entries = (name_len + 14) / 15;
        if name_entries + 2 != total {
            return Err(Error::Corrupt);
        }
        for i in 0..name_entries {
            let base = (2 + i) * 32 + 2;
            for j in 0..15 {
                let idx = i * 15 + j;
                if idx >= name_len {
                    break;
                }
                name[idx] = le16(set, base + j * 2);
            }
        }
        if self.name_hash(&name[..name_len]) != name_hash {
            return Err(Error::Corrupt);
        }
        Ok(Entry {
            id,
            name,
            name_len: name_len as u8,
            attr,
            first_cluster,
            data_length,
            valid_length,
            no_fat_chain: flags & 0x02 != 0,
            create_ts: le32(set, 8),
            modify_ts: le32(set, 12),
            access_ts: le32(set, 16),
            create_10ms: set[20],
            modify_10ms: set[21],
            create_off: set[22],
            modify_off: set[23],
            access_off: set[24],
            set_entries: (total - 1) as u8,
        })
    }

    fn entry_from_set(
        &mut self,
        dir: DirRef,
        dir_len: u64,
        off: u64,
    ) -> Result<Entry, Error> {
        if off % 32 != 0 || off + 32 > dir_len {
            return Err(Error::Corrupt);
        }
        let mut primary = [0u8; 32];
        self.read_dir_entry(dir.first, dir.nofat, off, &mut primary)?;
        if primary[0] != ENTRY_FILE {
            return Err(Error::NotFound);
        }
        let sc = primary[1] as usize;
        if sc < 2 || sc > MAX_SET_ENTRIES - 1 {
            return Err(Error::Corrupt);
        }
        let total = sc + 1;
        if off + (total as u64) * 32 > dir_len {
            return Err(Error::Corrupt);
        }
        let mut set = [0u8; MAX_SET_BYTES];
        set[..32].copy_from_slice(&primary);
        for i in 1..total {
            let mut e = [0u8; 32];
            self.read_dir_entry(dir.first, dir.nofat, off + (i as u64) * 32, &mut e)?;
            set[i * 32..(i + 1) * 32].copy_from_slice(&e);
        }
        let id = FileId {
            dir: dir.first,
            off: off as u32,
            dir_nofat: dir.nofat,
        };
        self.parse_set(&set, total, id)
    }

    fn entry(&mut self, id: FileId) -> Result<Entry, Error> {
        let id = self.resolve_id(id);
        if id.off == ROOT_OFF {
            return Ok(self.root_entry(id));
        }
        if id.off as u64 >= MAX_DIR_BYTES {
            return Err(Error::TooLarge);
        }
        let mut set = [0u8; MAX_SET_BYTES];
        let total = self.read_raw_set(id, &mut set)?;
        self.parse_set(&set, total, id)
    }

    fn read_dir(&mut self, dir: DirRef) -> Result<Vec<Entry>, Error> {
        let len = self.dir_len_bytes(dir)?;
        let mut out = Vec::new();
        let mut off = 0u64;
        while off + 32 <= len {
            let mut b = [0u8; 32];
            self.read_dir_entry(dir.first, dir.nofat, off, &mut b)?;
            let ty = b[0];
            if ty == ENTRY_END {
                break;
            }
            // Deleted entries (bit 7 clear) are skipped.  This includes the
            // secondaries of a deleted set, which Linux clears too.
            if ty & 0x80 == 0 {
                off += 32;
                continue;
            }
            match ty {
                ENTRY_FILE => {
                    let e = self.entry_from_set(dir, len, off)?;
                    off += (e.set_entries as u64 + 1) * 32;
                    out.push(e);
                    if out.len() > MAX_DIR_ENTRIES {
                        return Err(Error::TooLarge);
                    }
                    continue;
                }
                ENTRY_BITMAP
                | ENTRY_UPCASE
                | ENTRY_LABEL
                | ENTRY_VOLUME_GUID
                | ENTRY_TEXFAT_PAD
                | ENTRY_WINCE_ACL => {}
                0xC0 | 0xC1 => return Err(Error::Corrupt),
                0x84 | 0x86..=0x9F => return Err(Error::Corrupt),
                0x80 | 0xA3..=0xBF | 0xE0..=0xFF => {}
                _ => return Err(Error::Corrupt),
            }
            off += 32;
        }
        Ok(out)
    }

    /// Scan the root directory for the allocation-bitmap and up-case-table
    /// metadata entries.  The volume label is recorded only for diagnostics.
    fn load_root_meta(&mut self) -> Result<(), Error> {
        let dir = DirRef {
            first: self.root_cluster,
            nofat: false,
            data_len: 0,
        };
        let len = self.dir_len_bytes(dir)?;
        let mut off = 0u64;
        let mut bitmap = None;
        let mut upcase = None;
        while off + 32 <= len {
            let mut b = [0u8; 32];
            self.read_dir_entry(dir.first, dir.nofat, off, &mut b)?;
            match b[0] {
                ENTRY_END => break,
                ENTRY_BITMAP => {
                    if bitmap.is_some() {
                        return Err(Error::Corrupt);
                    }
                    if b[1] & 0x01 != 0 {
                        // BitmapIdentifier 1 is the second TexFAT bitmap.
                        return Err(Error::Unsupported);
                    }
                    let first = le32(&b, 20);
                    let length = le64(&b, 24);
                    if !self.valid_cluster(first) || length == 0 {
                        return Err(Error::Corrupt);
                    }
                    bitmap = Some((first, length));
                }
                ENTRY_UPCASE => {
                    if upcase.is_some() {
                        return Err(Error::Corrupt);
                    }
                    let first = le32(&b, 20);
                    let length = le64(&b, 24);
                    if !self.valid_cluster(first) || length == 0 {
                        return Err(Error::Corrupt);
                    }
                    upcase = Some((first, length, le32(&b, 4)));
                }
                _ => {}
            }
            off += 32;
        }
        let (bitmap_cluster, bitmap_len) = bitmap.ok_or(Error::Corrupt)?;
        let (upcase_cluster, upcase_len, upcase_checksum) = upcase.ok_or(Error::Corrupt)?;
        if bitmap_len > MAX_BITMAP_BYTES {
            return Err(Error::Unsupported);
        }
        if bitmap_len < (self.cluster_count as u64 + 7) / 8 {
            return Err(Error::Corrupt);
        }
        if upcase_len > MAX_UPCASE_BYTES || upcase_len % 2 != 0 {
            return Err(Error::Unsupported);
        }
        self.bitmap_cluster = bitmap_cluster;
        self.bitmap_len = bitmap_len;
        self.upcase_cluster = upcase_cluster;
        self.upcase_len = upcase_len;
        self.upcase_checksum = upcase_checksum;
        Ok(())
    }

    fn read_metadata(&mut self, first: u32, declared_len: u64, out: &mut [u8]) -> Result<(), Error> {
        if !self.valid_cluster(first) || out.is_empty() {
            return Err(Error::Corrupt);
        }
        let n = ((declared_len + self.cluster_size as u64 - 1) / self.cluster_size as u64) as u32;
        if n == 0 || first as u64 + n as u64 > self.max_cluster() as u64 {
            return Err(Error::Corrupt);
        }
        // Metadata streams are contiguous; validate that the FAT agrees so a
        // broken chain is never read as a flat byte range.
        for i in 0..n {
            let c = first + i;
            match self.fat_next(c)? {
                Some(next) if i + 1 < n => {
                    if next != c + 1 {
                        return Err(Error::Corrupt);
                    }
                }
                None if i + 1 == n => {}
                _ => return Err(Error::Corrupt),
            }
        }
        let byte = self.cluster_sector(first) * self.bps as u64;
        self.read_bytes_raw(byte, out)
    }

    fn load_bitmap(&mut self) -> Result<(), Error> {
        let need = ((self.cluster_count as u64 + 7) / 8) as usize;
        if need == 0 || need as u64 > MAX_BITMAP_BYTES {
            return Err(Error::Unsupported);
        }
        let mut bm = vec![0u8; need];
        self.read_metadata(self.bitmap_cluster, self.bitmap_len, &mut bm)?;
        self.bitmap = bm;
        self.free_clusters = self.count_free();
        // Every cluster holding filesystem metadata must be marked used.
        let bm_clusters =
            ((self.bitmap_len + self.cluster_size as u64 - 1) / self.cluster_size as u64) as u32;
        for i in 0..bm_clusters {
            if !self.bit_get(self.bitmap_cluster + i) {
                return Err(Error::Corrupt);
            }
        }
        let uc_clusters =
            ((self.upcase_len + self.cluster_size as u64 - 1) / self.cluster_size as u64) as u32;
        for i in 0..uc_clusters {
            if !self.bit_get(self.upcase_cluster + i) {
                return Err(Error::Corrupt);
            }
        }
        let mut c = self.root_cluster;
        let mut guard = 0u32;
        loop {
            if !self.bit_get(c) {
                return Err(Error::Corrupt);
            }
            guard += 1;
            if guard > self.root_clusters {
                return Err(Error::Corrupt);
            }
            match self.fat_next(c)? {
                Some(n) => c = n,
                None => break,
            }
        }
        Ok(())
    }

    fn load_upcase(&mut self) -> Result<(), Error> {
        if self.upcase_len > MAX_UPCASE_BYTES {
            return Err(Error::Unsupported);
        }
        let mut raw = vec![0u8; self.upcase_len as usize];
        self.read_metadata(self.upcase_cluster, self.upcase_len, &mut raw)?;
        let want = self.upcase_checksum;
        if table_checksum(&raw) != want {
            crate::kprintln!("exfat: up-case table checksum mismatch; refusing");
            return Err(Error::Corrupt);
        }
        let mut tab = Vec::with_capacity(raw.len() / 2);
        let mut i = 0usize;
        while i + 1 < raw.len() {
            tab.push(le16(&raw, i));
            i += 2;
        }
        self.upcase = tab;
        Ok(())
    }

    fn count_free(&self) -> u32 {
        let mut n = 0u32;
        for c in 2..self.cluster_count + 2 {
            if !self.bit_get(c) {
                n += 1;
            }
        }
        n
    }

    fn validate_root(&mut self) -> Result<(), Error> {
        let dir = DirRef {
            first: self.root_cluster,
            nofat: false,
            data_len: 0,
        };
        let entries = self.read_dir(dir)?;
        for e in &entries {
            if e.data_length > 0 && !self.valid_cluster(e.first_cluster) {
                return Err(Error::Corrupt);
            }
            if e.is_dir() {
                if e.data_length == 0 || !self.valid_cluster(e.first_cluster) {
                    return Err(Error::Corrupt);
                }
            }
        }
        Ok(())
    }

    fn now_ts(&self) -> (u32, u8) {
        let secs = crate::rtc::unix_seconds();
        (unix_to_packed(secs), 0)
    }

    // -- allocation bitmap --------------------------------------------------

    fn bit_get(&self, c: u32) -> bool {
        let i = (c - 2) as usize;
        let byte = i / 8;
        byte < self.bitmap.len() && self.bitmap[byte] & (1 << (i % 8)) != 0
    }

    fn bit_set(&mut self, c: u32) {
        let i = (c - 2) as usize;
        let byte = i / 8;
        if byte < self.bitmap.len() {
            self.bitmap[byte] |= 1 << (i % 8);
            self.bitmap_dirty = true;
        }
    }

    fn bit_clear(&mut self, c: u32) {
        let i = (c - 2) as usize;
        let byte = i / 8;
        if byte < self.bitmap.len() {
            self.bitmap[byte] &= !(1 << (i % 8));
            self.bitmap_dirty = true;
        }
    }

    fn flush_bitmap(&mut self) -> Result<(), Error> {
        if self.bitmap_dirty {
            let byte = self.cluster_sector(self.bitmap_cluster) * self.bps as u64;
            let bitmap = core::mem::take(&mut self.bitmap);
            let r = self.write_bytes_raw(byte, &bitmap);
            self.bitmap = bitmap;
            r?;
            self.bitmap_dirty = false;
        }
        Ok(())
    }

    fn find_free_from(&self, start: u32) -> Option<u32> {
        let mut c = start.max(2);
        let max = self.cluster_count + 2;
        while c < max {
            if !self.bit_get(c) {
                return Some(c);
            }
            c += 1;
        }
        None
    }

    fn alloc_cluster(&mut self, chain: bool) -> Result<u32, Error> {
        if self.free_clusters == 0 {
            return Err(Error::NoSpace);
        }
        let max = self.cluster_count + 2;
        let start = if self.next_free >= 2 && self.next_free < max {
            self.next_free
        } else {
            2
        };
        let c = match self.find_free_from(start) {
            Some(c) => c,
            None => self.find_free_from(2).ok_or(Error::NoSpace)?,
        };
        self.bit_set(c);
        self.free_clusters -= 1;
        self.next_free = c + 1;
        self.fat_set(c, if chain { FAT_EOC } else { FAT_FREE })?;
        self.zero_cluster(c)?;
        Ok(c)
    }

    /// Allocate `n` consecutive free clusters (for a `NoFatChain` stream).
    fn alloc_run(&mut self, n: u32) -> Result<Option<u32>, Error> {
        if n == 0 {
            return Ok(None);
        }
        if self.free_clusters < n {
            return Ok(None);
        }
        let max = self.cluster_count + 2;
        let mut run = 0u32;
        let mut start = 2u32;
        let mut c = 2u32;
        while c < max {
            if !self.bit_get(c) {
                if run == 0 {
                    start = c;
                }
                run += 1;
                if run == n {
                    for x in start..start + n {
                        self.bit_set(x);
                        self.fat_set(x, FAT_FREE)?;
                        self.zero_cluster(x)?;
                    }
                    self.free_clusters -= n;
                    self.next_free = start + n;
                    return Ok(Some(start));
                }
            } else {
                run = 0;
            }
            c += 1;
        }
        Ok(None)
    }

    fn free_cluster(&mut self, c: u32) -> Result<(), Error> {
        if !self.valid_cluster(c) {
            return Err(Error::Corrupt);
        }
        if self.bit_get(c) {
            self.bit_clear(c);
            self.free_clusters += 1;
        }
        self.fat_set(c, FAT_FREE)?;
        if c < self.next_free {
            self.next_free = c;
        }
        Ok(())
    }

    fn free_chain(&mut self, first: u32, nofat: bool, count: u32) -> Result<(), Error> {
        if first == 0 || count == 0 {
            return Ok(());
        }
        if nofat {
            if first as u64 + count as u64 > self.max_cluster() as u64 {
                return Err(Error::Corrupt);
            }
            for i in 0..count {
                self.free_cluster(first + i)?;
            }
            return Ok(());
        }
        let mut c = first;
        let mut guard = 0u32;
        loop {
            let next = self.fat_next(c)?;
            self.free_cluster(c)?;
            guard += 1;
            if guard > self.cluster_count {
                return Err(Error::Corrupt);
            }
            match next {
                Some(n) => c = n,
                None => break,
            }
        }
        Ok(())
    }

    /// Free clusters from `keep` to `actual` of a stream.
    fn free_tail(
        &mut self,
        first: u32,
        nofat: bool,
        keep: u32,
        actual: u32,
    ) -> Result<(), Error> {
        if keep >= actual || first == 0 {
            return Ok(());
        }
        if nofat {
            for i in keep..actual {
                self.free_cluster(first + i)?;
            }
            return Ok(());
        }
        if keep == 0 {
            self.free_chain(first, false, actual)?;
            return Ok(());
        }
        let mut c = first;
        for _ in 1..keep {
            c = self.fat_next(c)?.ok_or(Error::Corrupt)?;
        }
        let next = self.fat_next(c)?;
        self.fat_set(c, FAT_EOC)?;
        let Some(mut cur) = next else {
            return Ok(());
        };
        let mut guard = 0u32;
        loop {
            let n = self.fat_next(cur)?;
            self.free_cluster(cur)?;
            guard += 1;
            if guard > self.cluster_count {
                return Err(Error::Corrupt);
            }
            match n {
                Some(x) => cur = x,
                None => break,
            }
        }
        Ok(())
    }

    /// Grow a stream to `need` clusters, returning its (possibly converted)
    /// first cluster and chain mode.
    fn ensure_clusters(&mut self, e: &Entry, need: u32) -> Result<(u32, bool), Error> {
        let current = self.file_clusters(e)?;
        if need <= current {
            return Ok((e.first_cluster, e.no_fat_chain));
        }
        let extra = need - current;
        if current == 0 {
            // A stream with no clusters may still carry a stale first-cluster
            // field (for example a foreign writer that zeroed DataLength but
            // not FirstCluster).  Release it rather than aliasing it.
            if e.first_cluster != 0 {
                self.free_cluster(e.first_cluster)?;
            }
            if let Some(first) = self.alloc_run(need)? {
                return Ok((first, true));
            }
            let first = self.alloc_cluster(true)?;
            let mut last = first;
            for _ in 1..need {
                let c = self.alloc_cluster(true)?;
                self.fat_set(last, c)?;
                last = c;
            }
            self.fat_set(last, FAT_EOC)?;
            return Ok((first, false));
        }
        if e.no_fat_chain {
            // Prefer keeping the stream contiguous: extend the run in place.
            let mut contiguous = true;
            for i in 0..extra {
                let c = e.first_cluster as u64 + current as u64 + i as u64;
                if c >= self.max_cluster() as u64 || self.bit_get(c as u32) {
                    contiguous = false;
                    break;
                }
            }
            if contiguous {
                for i in 0..extra {
                    let c = e.first_cluster + current + i;
                    self.bit_set(c);
                    self.fat_set(c, FAT_FREE)?;
                    self.zero_cluster(c)?;
                }
                self.free_clusters -= extra;
                self.next_free = e.first_cluster + need;
                return Ok((e.first_cluster, true));
            }
            // The stream must become a real FAT chain.  Write the links for
            // the existing contiguous clusters first, then allocate the tail.
            for i in 0..current.saturating_sub(1) {
                self.fat_set(e.first_cluster + i, e.first_cluster + i + 1)?;
            }
            let mut last = e.first_cluster + current - 1;
            self.fat_set(last, FAT_EOC)?;
            for _ in 0..extra {
                let c = self.alloc_cluster(true)?;
                self.fat_set(last, c)?;
                last = c;
            }
            self.fat_set(last, FAT_EOC)?;
            return Ok((e.first_cluster, false));
        }
        let mut last = e.first_cluster;
        for _ in 1..current {
            last = self.fat_next(last)?.ok_or(Error::Corrupt)?;
        }
        for _ in 0..extra {
            let c = self.alloc_cluster(true)?;
            self.fat_set(last, c)?;
            last = c;
        }
        self.fat_set(last, FAT_EOC)?;
        Ok((e.first_cluster, false))
    }

    // -- directory writes ---------------------------------------------------

    fn build_set(
        &self,
        name: &[u16],
        attr: u16,
        first: u32,
        data_len: u64,
        vdl: u64,
        nofat: bool,
    ) -> ([u8; MAX_SET_BYTES], usize) {
        let total = 2 + (name.len() + 14) / 15;
        let mut b = [0u8; MAX_SET_BYTES];
        b[0] = ENTRY_FILE;
        b[1] = (total - 1) as u8;
        b[4..6].copy_from_slice(&attr.to_le_bytes());
        let (ts, _) = self.now_ts();
        b[8..12].copy_from_slice(&ts.to_le_bytes());
        b[12..16].copy_from_slice(&ts.to_le_bytes());
        b[16..20].copy_from_slice(&ts.to_le_bytes());
        // Stream extension.
        let s = 32;
        b[s] = ENTRY_STREAM;
        b[s + 1] = 0x01 | if nofat { 0x02 } else { 0 };
        b[s + 3] = name.len() as u8;
        b[s + 4..s + 6].copy_from_slice(&self.name_hash(name).to_le_bytes());
        b[s + 8..s + 16].copy_from_slice(&vdl.to_le_bytes());
        b[s + 20..s + 24].copy_from_slice(&first.to_le_bytes());
        b[s + 24..s + 32].copy_from_slice(&data_len.to_le_bytes());
        // File name entries.
        for i in 0..total - 2 {
            let base = (2 + i) * 32;
            b[base] = ENTRY_NAME;
            for j in 0..15 {
                let idx = i * 15 + j;
                let u = if idx < name.len() { name[idx] } else { 0 };
                b[base + 2 + j * 2..base + 4 + j * 2].copy_from_slice(&u.to_le_bytes());
            }
        }
        let cs = set_checksum(&b[..total * 32]);
        b[2..4].copy_from_slice(&cs.to_le_bytes());
        (b, total)
    }

    /// Advance `start` past any relocated-set slot range in this directory.
    fn first_unreserved(&self, dir: u32, mut start: u64) -> u64 {
        loop {
            let mut moved = false;
            for &(old, _, total) in self.redirects.iter() {
                if old.dir != dir {
                    continue;
                }
                let rs = old.off as u64;
                let re = rs + (total as u64) * 32;
                if start >= rs && start < re {
                    start = re;
                    moved = true;
                }
            }
            if !moved {
                return start;
            }
        }
    }

    /// Find a run of `need` free 32-byte slots, extending the directory with
    /// zeroed clusters when necessary.  Returns the (possibly updated)
    /// directory, slot offset, capacity and whether the run reached the old
    /// end-of-directory marker (so the caller must write a new 0x00 after it).
    fn dir_alloc_slot(
        &mut self,
        parent: FileId,
        need: usize,
    ) -> Result<(DirRef, u64, u64, bool), Error> {
        let mut dir = self.dir_ref(parent)?;
        loop {
            let cap = self.dir_len_bytes(dir)?;
            if cap > MAX_DIR_BYTES {
                return Err(Error::TooLarge);
            }
            let mut run_start = 0u64;
            let mut run_len = 0usize;
            let mut off = 0u64;
            while off + 32 <= cap {
                let mut b = [0u8; 32];
                self.read_dir_entry(dir.first, dir.nofat, off, &mut b)?;
                let ty = b[0];
                if ty == ENTRY_END {
                    if run_len == 0 {
                        run_start = off;
                    }
                    // Everything from here to the chain end is free; skip
                    // any old relocated-set range that must stay reserved.
                    let cand = self.first_unreserved(dir.first, run_start);
                    let slots = if cand <= cap {
                        ((cap - cand) / 32) as usize
                    } else {
                        0
                    };
                    if slots >= need {
                        return Ok((dir, cand, cap, true));
                    }
                    break;
                }
                if ty & 0x80 == 0 {
                    if run_len == 0 {
                        run_start = off;
                    }
                    run_len += 1;
                    if run_len >= need {
                        if !self.run_reserved(dir.first, run_start, need) {
                            return Ok((dir, run_start, cap, false));
                        }
                        // This run overlaps a forwarding slot; start over
                        // after it rather than reusing the stale id.
                        run_len = 0;
                    }
                } else {
                    run_len = 0;
                }
                off += 32;
            }
            dir = self.dir_extend(parent, dir)?;
        }
    }

    fn dir_extend(&mut self, parent: FileId, dir: DirRef) -> Result<DirRef, Error> {
        let cs = self.cluster_size as u64;
        let old_len = self.dir_len_bytes(dir)?;
        let new_len = old_len + cs;
        if new_len > MAX_DIR_BYTES {
            return Err(Error::TooLarge);
        }
        if parent.off == ROOT_OFF {
            let mut last = dir.first;
            let mut guard = 0u32;
            loop {
                match self.fat_next(last)? {
                    Some(n) => {
                        last = n;
                        guard += 1;
                        if guard > self.cluster_count {
                            return Err(Error::Corrupt);
                        }
                    }
                    None => break,
                }
            }
            let c = self.alloc_cluster(true)?;
            self.fat_set(last, c)?;
            self.root_clusters += 1;
            return Ok(DirRef {
                first: dir.first,
                nofat: false,
                data_len: 0,
            });
        }
        let current = self.file_clusters_from(dir.first, dir.nofat, dir.data_len)?;
        if current == 0 {
            return Err(Error::Corrupt);
        }
        // A FAT-chained directory may have allocated clusters beyond its
        // DataLength.  Zero the part that becomes visible as DataLength grows
        // so stale entries can never appear in the listing.
        if !dir.nofat {
            let chain_bytes = current as u64 * cs;
            if chain_bytes > old_len {
                let end = cmp::min(chain_bytes, new_len);
                if end > old_len {
                    self.zero_file_range(dir.first, false, old_len, end)?;
                }
            }
        }
        let mut first = dir.first;
        let mut nofat = dir.nofat;
        if nofat {
            let c = first + current;
            if self.valid_cluster(c) && !self.bit_get(c) {
                self.bit_set(c);
                self.fat_set(c, FAT_FREE)?;
                self.zero_cluster(c)?;
                self.free_clusters -= 1;
                self.next_free = c + 1;
            } else {
                for i in 0..current.saturating_sub(1) {
                    self.fat_set(first + i, first + i + 1)?;
                }
                let mut last = first + current - 1;
                self.fat_set(last, FAT_EOC)?;
                let c = self.alloc_cluster(true)?;
                self.fat_set(last, c)?;
                nofat = false;
            }
        } else {
            let mut last = first;
            for _ in 1..current {
                last = self.fat_next(last)?.ok_or(Error::Corrupt)?;
            }
            let c = self.alloc_cluster(true)?;
            self.fat_set(last, c)?;
        }
        self.update_stream(parent, first, new_len, new_len, nofat, true)?;
        Ok(DirRef {
            first,
            nofat,
            data_len: new_len,
        })
    }

    fn file_clusters_from(
        &mut self,
        first: u32,
        nofat: bool,
        data_len: u64,
    ) -> Result<u32, Error> {
        if first == 0 {
            return Ok(0);
        }
        if nofat {
            let n = self.clusters_for_len(data_len);
            if n == 0 {
                return Err(Error::Corrupt);
            }
            if first as u64 + n as u64 > self.max_cluster() as u64 {
                return Err(Error::Corrupt);
            }
            Ok(n)
        } else {
            self.chain_clusters(first)
        }
    }

    /// Rewrite the primary timestamp and stream extension of one entry set.
    fn update_stream(
        &mut self,
        id: FileId,
        first: u32,
        data_len: u64,
        vdl: u64,
        nofat: bool,
        touch: bool,
    ) -> Result<(), Error> {
        let id = self.resolve_id(id);
        if id.off == ROOT_OFF {
            return Err(Error::InvalidName);
        }
        let mut set = [0u8; MAX_SET_BYTES];
        let total = self.read_raw_set(id, &mut set)?;
        if touch {
            let (ts, _) = self.now_ts();
            set[12..16].copy_from_slice(&ts.to_le_bytes());
            set[21] = 0;
            set[23] = 0;
        }
        let s = 32;
        let mut flags = set[s + 1];
        flags |= 0x01;
        if nofat {
            flags |= 0x02;
        } else {
            flags &= !0x02;
        }
        set[s + 1] = flags;
        set[s + 8..s + 16].copy_from_slice(&vdl.to_le_bytes());
        set[s + 20..s + 24].copy_from_slice(&first.to_le_bytes());
        set[s + 24..s + 32].copy_from_slice(&data_len.to_le_bytes());
        let cs = set_checksum(&set[..total * 32]);
        set[2..4].copy_from_slice(&cs.to_le_bytes());
        self.dir_write_bytes(id.dir, id.dir_nofat, id.off as u64, &set[..total * 32])
    }

    fn touch(&mut self, id: FileId) -> Result<(), Error> {
        let id = self.resolve_id(id);
        if id.off == ROOT_OFF {
            return Ok(());
        }
        let mut set = [0u8; MAX_SET_BYTES];
        let total = self.read_raw_set(id, &mut set)?;
        let (ts, _) = self.now_ts();
        set[12..16].copy_from_slice(&ts.to_le_bytes());
        set[21] = 0;
        set[23] = 0;
        let cs = set_checksum(&set[..total * 32]);
        set[2..4].copy_from_slice(&cs.to_le_bytes());
        self.dir_write_bytes(id.dir, id.dir_nofat, id.off as u64, &set[..total * 32])
    }

    // -- volume flags -------------------------------------------------------

    fn write_volume_flags(&mut self, flags: u16, percent: u8) -> Result<(), Error> {
        let bps = self.bps();
        for base in [0u64, 12u64] {
            let mut sec = [0u8; MAX_SECTOR_SIZE];
            self.dev.read_sectors(base, 1, &mut sec[..bps])?;
            sec[106..108].copy_from_slice(&flags.to_le_bytes());
            sec[112] = percent;
            self.dev.write_sectors(base, 1, &sec[..bps])?;
        }
        Ok(())
    }

    fn mark_dirty(&mut self) -> Result<(), Error> {
        self.writable()?;
        if !self.dirty {
            let flags = self.volume_flags | VOLUME_DIRTY;
            self.write_volume_flags(flags, self.percent_in_use)?;
            self.volume_flags = flags;
            self.dirty = true;
        }
        Ok(())
    }

    pub fn sync(&mut self) -> Result<(), Error> {
        if self.dirty {
            self.flush_bitmap()?;
            let used = self.cluster_count - self.free_clusters;
            let pct = if self.cluster_count == 0 {
                0
            } else {
                ((used as u64 * 100) / self.cluster_count as u64) as u8
            };
            let flags = self.volume_flags & !VOLUME_DIRTY;
            self.write_volume_flags(flags, pct)?;
            self.volume_flags = flags;
            self.percent_in_use = pct;
            self.dirty = false;
        }
        self.dev.flush().map_err(Error::from)
    }

    // -- VFS operations -----------------------------------------------------

    pub fn stat(&mut self, id: FileId) -> Result<Entry, Error> {
        self.entry(id)
    }

    pub fn lookup(&mut self, dir: FileId, name: &[u8]) -> Result<Entry, Error> {
        let d = self.dir_ref(dir)?;
        let entries = self.read_dir(d)?;
        let mut want = [0u16; MAX_NAME_UNITS];
        let wl = utf8_to_utf16(name, &mut want)?;
        for e in &entries {
            if e.name_len as usize == wl && self.name_eq(&e.name[..wl], &want[..wl]) {
                return Ok(*e);
            }
        }
        Err(Error::NotFound)
    }

    pub fn list<F>(&mut self, id: FileId, mut cb: F) -> Result<(), Error>
    where
        F: FnMut(&Entry),
    {
        let d = self.dir_ref(id)?;
        let entries = self.read_dir(d)?;
        for e in &entries {
            cb(e);
        }
        Ok(())
    }

    pub fn dir_is_empty(&mut self, id: FileId) -> Result<bool, Error> {
        let d = self.dir_ref(id)?;
        Ok(self.read_dir(d)?.is_empty())
    }

    pub fn read_at(&mut self, id: FileId, offset: u64, out: &mut [u8]) -> Result<usize, Error> {
        let e = self.entry(id)?;
        if e.is_dir() {
            return Err(Error::IsDirectory);
        }
        if offset >= e.data_length {
            return Ok(0);
        }
        let end = cmp::min(
            offset.saturating_add(out.len() as u64),
            e.data_length,
        );
        let total = (end - offset) as usize;
        let mut done = 0usize;
        while done < total {
            let o = offset + done as u64;
            if o >= e.valid_length {
                for b in &mut out[done..total] {
                    *b = 0;
                }
                break;
            }
            let cs = self.cluster_size as u64;
            let idx = (o / cs) as u32;
            let within = (o % cs) as usize;
            let c = self.nth_cluster(e.first_cluster, idx, e.no_fat_chain)?;
            let n = cmp::min(
                cmp::min(total - done, cs as usize - within),
                (e.valid_length - o) as usize,
            );
            let byte = self.cluster_sector(c) * self.bps as u64 + within as u64;
            self.read_bytes_raw(byte, &mut out[done..done + n])?;
            done += n;
        }
        Ok(total)
    }

    fn write_file_range(
        &mut self,
        first: u32,
        nofat: bool,
        off: u64,
        data: &[u8],
    ) -> Result<(), Error> {
        let cs = self.cluster_size as u64;
        let mut done = 0usize;
        while done < data.len() {
            let o = off + done as u64;
            let idx = (o / cs) as u32;
            let within = (o % cs) as usize;
            let c = self.nth_cluster(first, idx, nofat)?;
            let n = cmp::min(data.len() - done, cs as usize - within);
            let byte = self.cluster_sector(c) * self.bps as u64 + within as u64;
            self.write_bytes_raw(byte, &data[done..done + n])?;
            done += n;
        }
        Ok(())
    }

    fn zero_file_range(
        &mut self,
        first: u32,
        nofat: bool,
        off: u64,
        end: u64,
    ) -> Result<(), Error> {
        if end <= off {
            return Ok(());
        }
        let cs = self.cluster_size as u64;
        let mut o = off;
        while o < end {
            let idx = (o / cs) as u32;
            let within = (o % cs) as usize;
            let c = self.nth_cluster(first, idx, nofat)?;
            let n = cmp::min(end - o, cs - within as u64);
            let byte = self.cluster_sector(c) * self.bps as u64 + within as u64;
            self.zero_bytes_raw(byte, n)?;
            o += n;
        }
        Ok(())
    }

    pub fn write_at(&mut self, id: FileId, offset: u64, data: &[u8]) -> Result<usize, Error> {
        self.writable()?;
        if data.is_empty() {
            return Ok(0);
        }
        let e = self.entry(id)?;
        if e.is_dir() {
            return Err(Error::IsDirectory);
        }
        let end = offset.checked_add(data.len() as u64).ok_or(Error::TooLarge)?;
        if end > self.total_bytes() || end > MAX_FILE_BYTES {
            return Err(Error::TooLarge);
        }
        self.mark_dirty()?;
        let need = self.clusters_for_len(end);
        let (first, nofat) = self.ensure_clusters(&e, need)?;
        if offset > e.valid_length {
            self.zero_file_range(first, nofat, e.valid_length, offset)?;
        }
        self.write_file_range(first, nofat, offset, data)?;
        let new_len = cmp::max(e.data_length, end);
        let new_vdl = cmp::max(e.valid_length, end);
        if first != e.first_cluster
            || nofat != e.no_fat_chain
            || new_len != e.data_length
            || new_vdl != e.valid_length
        {
            self.update_stream(e.id, first, new_len, new_vdl, nofat, true)?;
        } else {
            self.touch(e.id)?;
        }
        Ok(data.len())
    }

    pub fn truncate_to(&mut self, id: FileId, size: u64) -> Result<(), Error> {
        self.writable()?;
        let e = self.entry(id)?;
        if e.is_dir() {
            return Err(Error::IsDirectory);
        }
        if size > self.total_bytes() || size > MAX_FILE_BYTES {
            return Err(Error::TooLarge);
        }
        if size == e.data_length {
            return Ok(());
        }
        self.mark_dirty()?;
        if size == 0 {
            let n = self.file_clusters(&e)?;
            if n == 0 && e.first_cluster != 0 {
                self.free_cluster(e.first_cluster)?;
            } else {
                self.free_chain(e.first_cluster, e.no_fat_chain, n)?;
            }
            self.update_stream(e.id, 0, 0, 0, true, true)?;
            return Ok(());
        }
        if size < e.data_length {
            let keep = self.clusters_for_len(size);
            let actual = self.file_clusters(&e)?;
            if keep < actual {
                self.free_tail(e.first_cluster, e.no_fat_chain, keep, actual)?;
            }
            let vdl = cmp::min(e.valid_length, size);
            self.update_stream(e.id, e.first_cluster, size, vdl, e.no_fat_chain, true)?;
        } else {
            let need = self.clusters_for_len(size);
            let (first, nofat) = self.ensure_clusters(&e, need)?;
            // Zero from the end of valid data, not merely from the old
            // DataLength: a truncated file may carry VDL < DataLength, and
            // setting VDL = size would otherwise expose those stale bytes.
            self.zero_file_range(first, nofat, e.valid_length, size)?;
            self.update_stream(e.id, first, size, size, nofat, true)?;
        }
        Ok(())
    }

    pub fn set_times(
        &mut self,
        id: FileId,
        atime: Option<u64>,
        mtime: Option<u64>,
    ) -> Result<(), Error> {
        self.writable()?;
        let id = self.resolve_id(id);
        if id.off == ROOT_OFF {
            return Ok(());
        }
        let mut set = [0u8; MAX_SET_BYTES];
        let total = self.read_raw_set(id, &mut set)?;
        if let Some(secs) = atime {
            let ts = unix_to_packed(secs);
            set[16..20].copy_from_slice(&ts.to_le_bytes());
            set[24] = 0;
        }
        if let Some(secs) = mtime {
            let ts = unix_to_packed(secs);
            set[12..16].copy_from_slice(&ts.to_le_bytes());
            set[21] = 0;
            set[23] = 0;
        }
        let cs = set_checksum(&set[..total * 32]);
        set[2..4].copy_from_slice(&cs.to_le_bytes());
        self.mark_dirty()?;
        self.dir_write_bytes(id.dir, id.dir_nofat, id.off as u64, &set[..total * 32])
    }

    fn create(&mut self, parent: FileId, name: &[u8], is_dir: bool) -> Result<FileId, Error> {
        self.writable()?;
        let mut uname = [0u16; MAX_NAME_UNITS];
        let nl = utf8_to_utf16(name, &mut uname)?;
        validate_name(&uname[..nl])?;
        let d = self.dir_ref(parent)?;
        let entries = self.read_dir(d)?;
        for e in &entries {
            if self.name_eq(&e.name[..e.name_len as usize], &uname[..nl]) {
                return Err(Error::Exists);
            }
        }
        let total = 2 + (nl + 14) / 15;
        self.mark_dirty()?;
        let (d, slot, cap, at_eod) = self.dir_alloc_slot(parent, total)?;
        if slot as u64 >= MAX_DIR_BYTES {
            return Err(Error::TooLarge);
        }
        let (first, data_len, vdl, nofat) = if is_dir {
            let c = self.alloc_cluster(true)?;
            (c, self.cluster_size as u64, self.cluster_size as u64, false)
        } else {
            (0, 0, 0, true)
        };
        let attr = if is_dir { ATTR_DIRECTORY } else { ATTR_ARCHIVE };
        let (set, total2) =
            self.build_set(&uname[..nl], attr, first, data_len, vdl, nofat);
        self.dir_write_bytes(d.first, d.nofat, slot, &set[..total2 * 32])?;
        if at_eod && slot + (total2 as u64) * 32 < cap {
            let zero = [0u8; 32];
            self.dir_write_bytes(d.first, d.nofat, slot + (total2 as u64) * 32, &zero)?;
        }
        if parent.off != ROOT_OFF {
            let _ = self.touch(parent);
        }
        Ok(FileId {
            dir: d.first,
            off: slot as u32,
            dir_nofat: d.nofat,
        })
    }

    pub fn create_file(&mut self, parent: FileId, name: &[u8]) -> Result<FileId, Error> {
        self.create(parent, name, false)
    }

    pub fn create_dir(&mut self, parent: FileId, name: &[u8]) -> Result<FileId, Error> {
        self.create(parent, name, true)
    }

    pub fn unlink(&mut self, parent: FileId, name: &[u8]) -> Result<(), Error> {
        self.writable()?;
        let d = self.dir_ref(parent)?;
        let entries = self.read_dir(d)?;
        let mut uname = [0u16; MAX_NAME_UNITS];
        let nl = utf8_to_utf16(name, &mut uname)?;
        let e = *entries
            .iter()
            .find(|e| self.name_eq(&e.name[..e.name_len as usize], &uname[..nl]))
            .ok_or(Error::NotFound)?;
        if e.is_dir() {
            let child = DirRef {
                first: e.first_cluster,
                nofat: e.no_fat_chain,
                data_len: e.data_length,
            };
            if !self.read_dir(child)?.is_empty() {
                return Err(Error::NotEmpty);
            }
        }
        self.mark_dirty()?;
        let total = e.set_entries as usize + 1;
        // Mark the set deleted first (primary, then secondaries).  A crash
        // after this point leaks clusters, which fsck reclaims; the file is
        // already unreachable.
        for i in 0..total {
            let off = e.id.off as u64 + (i as u64) * 32;
            let mut b = [0u8; 32];
            self.read_dir_entry(d.first, d.nofat, off, &mut b)?;
            b[0] &= 0x7F;
            self.dir_write_bytes(d.first, d.nofat, off, &b)?;
        }
        let clusters = self.file_clusters(&e)?;
        self.free_chain(e.first_cluster, e.no_fat_chain, clusters)?;
        if parent.off != ROOT_OFF {
            let _ = self.touch(parent);
        }
        Ok(())
    }

    fn subtree_contains(
        &mut self,
        ancestor: u32,
        nofat: bool,
        data_len: u64,
        want: u32,
    ) -> Result<bool, Error> {
        let mut seen = Vec::new();
        self.subtree_contains_inner(ancestor, nofat, data_len, want, 0, &mut seen)
    }

    fn subtree_contains_inner(
        &mut self,
        ancestor: u32,
        nofat: bool,
        data_len: u64,
        want: u32,
        depth: u32,
        seen: &mut Vec<u32>,
    ) -> Result<bool, Error> {
        if ancestor == want {
            return Ok(true);
        }
        if depth > 64 || seen.contains(&ancestor) {
            return Err(Error::Corrupt);
        }
        seen.push(ancestor);
        let d = DirRef {
            first: ancestor,
            nofat,
            data_len,
        };
        let entries = self.read_dir(d)?;
        for e in &entries {
            if e.is_dir() && e.first_cluster != 0 {
                if self.subtree_contains_inner(
                    e.first_cluster,
                    e.no_fat_chain,
                    e.data_length,
                    want,
                    depth + 1,
                    seen,
                )? {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    pub fn rename(
        &mut self,
        src_parent: FileId,
        src_name: &[u8],
        dst_parent: FileId,
        dst_name: &[u8],
    ) -> Result<(), Error> {
        self.writable()?;
        let sd = self.dir_ref(src_parent)?;
        let sentries = self.read_dir(sd)?;
        let mut sn = [0u16; MAX_NAME_UNITS];
        let snl = utf8_to_utf16(src_name, &mut sn)?;
        let se = *sentries
            .iter()
            .find(|e| self.name_eq(&e.name[..e.name_len as usize], &sn[..snl]))
            .ok_or(Error::NotFound)?;
        let dd = self.dir_ref(dst_parent)?;
        let dentries = self.read_dir(dd)?;
        let mut dn = [0u16; MAX_NAME_UNITS];
        let dnl = utf8_to_utf16(dst_name, &mut dn)?;
        validate_name(&dn[..dnl])?;
        if dentries
            .iter()
            .any(|e| self.name_eq(&e.name[..e.name_len as usize], &dn[..dnl]))
        {
            return Err(Error::Exists);
        }
        if se.is_dir()
            && self.subtree_contains(
                se.first_cluster,
                se.no_fat_chain,
                se.data_length,
                dd.first,
            )?
        {
            return Err(Error::InvalidName);
        }
        let new_total = 2 + (dnl + 14) / 15;
        let old_total = se.set_entries as usize + 1;
        self.mark_dirty()?;
        let same_dir = sd.first == dd.first && sd.nofat == dd.nofat;
        if same_dir && new_total <= old_total {
            // Rewrite the set in place so the VFS object id stays valid.
            let mut old = [0u8; MAX_SET_BYTES];
            let total = self.read_raw_set(se.id, &mut old)?;
            let mut new = [0u8; MAX_SET_BYTES];
            new[..64].copy_from_slice(&old[..64]);
            new[1] = (new_total - 1) as u8;
            new[35] = dnl as u8;
            new[36..38].copy_from_slice(&self.name_hash(&dn[..dnl]).to_le_bytes());
            for i in 0..new_total - 2 {
                let base = (2 + i) * 32;
                new[base] = ENTRY_NAME;
                for j in 0..15 {
                    let idx = i * 15 + j;
                    let u = if idx < dnl { dn[idx] } else { 0 };
                    new[base + 2 + j * 2..base + 4 + j * 2]
                        .copy_from_slice(&u.to_le_bytes());
                }
            }
            let (ts, _) = self.now_ts();
            new[12..16].copy_from_slice(&ts.to_le_bytes());
            new[21] = 0;
            new[23] = 0;
            let cs = set_checksum(&new[..new_total * 32]);
            new[2..4].copy_from_slice(&cs.to_le_bytes());
            self.dir_write_bytes(sd.first, sd.nofat, se.id.off as u64, &new[..new_total * 32])?;
            for i in new_total..total {
                let off = se.id.off as u64 + (i as u64) * 32;
                let mut b = [0u8; 32];
                self.read_dir_entry(sd.first, sd.nofat, off, &mut b)?;
                b[0] &= 0x7F;
                self.dir_write_bytes(sd.first, sd.nofat, off, &b)?;
            }
        } else {
            // Move the set to a slot in the destination directory and
            // remember the forwarding pair for the old VFS id.
            let (dd2, slot, cap, at_eod) = self.dir_alloc_slot(dst_parent, new_total)?;
            if slot as u64 >= MAX_DIR_BYTES {
                return Err(Error::TooLarge);
            }
            let mut old = [0u8; MAX_SET_BYTES];
            let total = self.read_raw_set(se.id, &mut old)?;
            let mut new = [0u8; MAX_SET_BYTES];
            new[..64].copy_from_slice(&old[..64]);
            new[1] = (new_total - 1) as u8;
            new[35] = dnl as u8;
            new[36..38].copy_from_slice(&self.name_hash(&dn[..dnl]).to_le_bytes());
            for i in 0..new_total - 2 {
                let base = (2 + i) * 32;
                new[base] = ENTRY_NAME;
                for j in 0..15 {
                    let idx = i * 15 + j;
                    let u = if idx < dnl { dn[idx] } else { 0 };
                    new[base + 2 + j * 2..base + 4 + j * 2]
                        .copy_from_slice(&u.to_le_bytes());
                }
            }
            let (ts, _) = self.now_ts();
            new[12..16].copy_from_slice(&ts.to_le_bytes());
            new[21] = 0;
            new[23] = 0;
            let cs = set_checksum(&new[..new_total * 32]);
            new[2..4].copy_from_slice(&cs.to_le_bytes());
            self.dir_write_bytes(dd2.first, dd2.nofat, slot, &new[..new_total * 32])?;
            if at_eod && slot + (new_total as u64) * 32 < cap {
                let zero = [0u8; 32];
                self.dir_write_bytes(
                    dd2.first,
                    dd2.nofat,
                    slot + (new_total as u64) * 32,
                    &zero,
                )?;
            }
            for i in 0..total {
                let off = se.id.off as u64 + (i as u64) * 32;
                let mut b = [0u8; 32];
                self.read_dir_entry(sd.first, sd.nofat, off, &mut b)?;
                b[0] &= 0x7F;
                self.dir_write_bytes(sd.first, sd.nofat, off, &b)?;
            }
            let new_id = FileId {
                dir: dd2.first,
                off: slot as u32,
                dir_nofat: dd2.nofat,
            };
            self.redirects.push((se.id, new_id, old_total as u8));
        }
        if src_parent.off != ROOT_OFF {
            let _ = self.touch(src_parent);
        }
        if dst_parent.off != ROOT_OFF && dst_parent != src_parent {
            let _ = self.touch(dst_parent);
        }
        Ok(())
    }
}
