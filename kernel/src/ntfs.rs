//! NTFS read-only driver (M1).
//!
//! This is a **reader**, not a write implementation: every mount is
//! read-only, a writable mount request is refused before a mount-table entry
//! exists, and there is no `$LogFile` replay.  A volume whose `$Volume`
//! `$VOLUME_INFORMATION` dirty flag is set is still mounted read-only, but the
//! mount prints a named diagnostic and the mount table records `dirty`; this
//! driver never presents a dirty volume as a clean one.
//!
//! Supported on-disk pieces:
//!
//! * The NTFS boot sector (`NTFS    ` OEM name, `0xAA55`, 512-byte logical
//!   sectors, a power-of-two cluster size, the `$MFT`/`$MFTMirr` cluster
//!   numbers, the signed clusters-per-record/index-buffer fields and the
//!   volume serial number).
//! * MFT `FILE` records with the update-sequence array applied to every
//!   512-byte fixup unit, sequence numbers, the in-use/directory flags and
//!   the base-record reference.
//! * `$STANDARD_INFORMATION` (times and DOS file attributes), `$FILE_NAME`
//!   (parent reference, four times, sizes, flags and UTF-16 name),
//!   `$DATA` (resident and non-resident with signed LCN-delta runlist
//!   decoding, sparse runs and the initialized-size zero-fill boundary),
//!   `$INDEX_ROOT`, `$INDEX_ALLOCATION` (`INDX` blocks with their own fixups)
//!   and `$BITMAP`.
//! * `$ATTRIBUTE_LIST` extension records: a resident or single-extent list is
//!   read, and an attribute split across the base and extension records is
//!   merged by `start_vcn` (the fixture in `tests/ntfs/ntfs_test.py` forces a
//!   300-run `$DATA` split and a `$FILE_NAME` moved to an extension record).
//! * The `$UpCase` table (record 10) for full UTF-16 case-insensitive
//!   comparison.  If the table cannot be read, the driver falls back to an
//!   ASCII-only fold and says so on the serial console; the non-ASCII boundary
//!   is therefore explicit rather than silently wrong.
//!
//! Deliberately not implemented (each is reported, never guessed):
//!
//! * Any write path.  `mount(..., writable=true)` returns `EROFS` before the
//!   boot sector is read.
//! * `$LogFile` replay and `$MFTMirr` recovery.  A dirty volume is mounted
//!   read-only with a warning; there is no claim that its metadata is
//!   consistent.
//! * Compressed and encrypted `$DATA` attributes.  `stat` still reports the
//!   size, but `read` returns `EOPNOTSUPP` instead of returning the raw
//!   compressed bytes as if they were file data.
//! * Alternate data streams: only the unnamed `$DATA` stream is exposed.
//!   Named streams are ignored by lookup/read/stat.
//! * Reparse points/symlinks, object ids, quotas, USN, security descriptors
//!   and ACLs.  Mode/uid/gid are synthesized (directories 0755, files 0644,
//!   root-owned); this is not a Windows ACL mapping.
//! * 4Kn media: the boot sector's bytes-per-sector must equal the device
//!   logical sector size and only 512-byte logical sectors are accepted.
//! * `$MFT` attribute lists: record 0's `$DATA` must be wholly in record 0.
//!   A volume that needs an `$MFT` extension list is refused by name.
//! * Names that need more than 255 UTF-8 bytes are not listed (the VFS name
//!   buffer is 255 bytes); they are never truncated into a different name.
//!
//! Every on-disk offset, length, run, index block and record is checked
//! against the boot sector geometry before it is used, so a malformed image
//! returns an error rather than panicking, looping or reading outside the
//! volume.

use crate::block::{BlockError, VolumeDevice};
use alloc::vec;
use alloc::vec::Vec;

pub const ROOT_RECORD: u64 = 5;
const VOLUME_RECORD: u64 = 3;
const MFT_RECORD: u64 = 0;
const UPPER_RECORD: u64 = 10;
const BITMAP_RECORD: u64 = 6;

const ATTR_STANDARD_INFORMATION: u32 = 0x10;
const ATTR_ATTRIBUTE_LIST: u32 = 0x20;
const ATTR_FILE_NAME: u32 = 0x30;
const ATTR_VOLUME_NAME: u32 = 0x60;
const ATTR_VOLUME_INFORMATION: u32 = 0x70;
const ATTR_DATA: u32 = 0x80;
const ATTR_INDEX_ROOT: u32 = 0x90;
const ATTR_INDEX_ALLOCATION: u32 = 0xA0;
const ATTR_BITMAP: u32 = 0xB0;
const ATTR_END: u32 = 0xFFFF_FFFF;

const ATTR_FLAG_COMPRESSED: u16 = 0x0001;
const ATTR_FLAG_ENCRYPTED: u16 = 0x4000;
const ATTR_FLAG_SPARSE: u16 = 0x8000;

const RECORD_IN_USE: u16 = 0x0001;
const RECORD_IS_DIRECTORY: u16 = 0x0002;

const INDEX_HAS_ALLOCATION: u8 = 0x01;
const INDEX_ENTRY_HAS_SUBNODE: u16 = 0x0001;
const INDEX_ENTRY_LAST: u16 = 0x0002;

const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x1000_0000;
const FILE_ATTRIBUTE_SYSTEM: u32 = 0x0000_0004;

/// Raw UTF-16LE bytes for the directory index name `$I30`.
const I30_NAME: [u8; 8] = [0x24, 0x00, 0x49, 0x00, 0x33, 0x00, 0x30, 0x00];

const FIXUP_UNIT: usize = 512;
const MAX_RECORD_SIZE: usize = 4096;
const MAX_INDEX_BLOCK: u32 = 65536;
const MAX_ATTRIBUTES: usize = 512;
const MAX_RUNS: usize = 8192;
const MAX_ATTR_LIST: u64 = 1 << 20;
const MAX_INDEX_ENTRIES: usize = 1 << 20;
const MAX_BITMAP_BYTES: u64 = 64 << 20;
const MAX_EXTENSION_PARTS: usize = 512;

/// FILETIME (100 ns units since 1601-01-01 UTC) to Unix seconds.
const FILETIME_EPOCH_DIFF: u64 = 11_644_473_600;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Io,
    Corrupt,
    Unsupported,
    NotFound,
    NotDirectory,
    IsDirectory,
    ReadOnly,
    InvalidName,
    NameTooLong,
    TooLarge,
    Exists,
    NotEmpty,
    Busy,
    Invalid,
}

impl From<BlockError> for Error {
    fn from(e: BlockError) -> Self {
        match e {
            BlockError::ReadOnly => Error::ReadOnly,
            BlockError::OutOfRange => Error::Corrupt,
            BlockError::Unsupported => Error::Unsupported,
            _ => Error::Io,
        }
    }
}

/// Why a mount was refused.  Kept separate from [`Error`] so the serial log
/// can name the exact geometry or feature that failed instead of a generic
/// "unsupported".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    NotNtfs,
    BootSignature,
    SectorSize(u32),
    ClusterSize(u32),
    Geometry(&'static str),
    RecordSize(u32),
    IndexBlockSize(u32),
    Unsupported(&'static str),
    WriteRefused(&'static str),
}

impl Refusal {
    pub fn reason(self) -> &'static str {
        match self {
            Refusal::NotNtfs => "no NTFS boot sector (OEM name is not \"NTFS    \")",
            Refusal::BootSignature => "boot sector does not end in 0xAA55",
            Refusal::SectorSize(_) => {
                "boot sector bytes-per-sector must be 512 or 4096 and match the device"
            }
            Refusal::ClusterSize(_) => "unsupported cluster size",
            Refusal::Geometry(r) => r,
            Refusal::RecordSize(_) => "unsupported MFT record size",
            Refusal::IndexBlockSize(_) => "unsupported index block size",
            Refusal::Unsupported(r) => r,
            Refusal::WriteRefused(r) => r,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MountError {
    Io,
    Refused(Refusal),
}

impl From<Error> for MountError {
    fn from(e: Error) -> Self {
        match e {
            Error::Io => MountError::Io,
            _ => MountError::Refused(Refusal::Geometry("metadata read failed during mount")),
        }
    }
}

pub fn log_write_refusal() {
    crate::kprintln!(
        "ntfs: read-write mount refused: the NTFS driver is read-only (M1); \
         there is no write path and no $LogFile replay"
    );
}

fn log_refusal(r: Refusal) {
    match r {
        Refusal::SectorSize(n) => crate::kprintln!(
            "ntfs: mount refused: boot sector bytes-per-sector {} is not 512/4096 or \
             does not match the device logical sector size",
            n
        ),
        Refusal::ClusterSize(n) => {
            crate::kprintln!("ntfs: mount refused: cluster size {} is not a supported power of two", n)
        }
        Refusal::Geometry(why) => crate::kprintln!("ntfs: mount refused: {}", why),
        Refusal::RecordSize(n) => {
            crate::kprintln!("ntfs: mount refused: MFT record size {} is not 1024/2048/4096", n)
        }
        Refusal::IndexBlockSize(n) => {
            crate::kprintln!("ntfs: mount refused: index block size {} is not a supported power of two", n)
        }
        Refusal::Unsupported(why) => crate::kprintln!("ntfs: mount refused: {}", why),
        Refusal::WriteRefused(why) => crate::kprintln!("ntfs: read-write mount refused: {}", why),
        other => crate::kprintln!("ntfs: mount refused: {}", other.reason()),
    }
}

/// One decoded runlist extent.  `lcn == None` is a sparse run: it reads as
/// zeros and does not advance the LCN delta chain.
#[derive(Clone, Copy, Debug)]
struct Run {
    vcn: u64,
    lcn: Option<u64>,
    len: u64,
}

#[derive(Clone)]
struct Attribute {
    ty: u32,
    non_resident: bool,
    flags: u16,
    id: u16,
    /// Attribute name in raw UTF-16LE bytes (never converted to UTF-8).
    name_len: u8,
    name: [u8; 64],
    /// Resident value bytes; empty for a non-resident attribute.
    resident: Vec<u8>,
    start_vcn: u64,
    last_vcn: u64,
    data_size: u64,
    alloc_size: u64,
    init_size: u64,
    runs: Vec<Run>,
}

impl Attribute {
    fn name_bytes(&self) -> &[u8] {
        &self.name[..self.name_len as usize * 2]
    }

    fn is_compressed_or_encrypted(&self) -> bool {
        self.flags & (ATTR_FLAG_COMPRESSED | ATTR_FLAG_ENCRYPTED) != 0
    }

    fn is_sparse(&self) -> bool {
        self.flags & ATTR_FLAG_SPARSE != 0
    }

    /// True when the runlist covers `data_size` bytes (for a base extent).
    fn runs_cover_data(&self, cluster_size: u64) -> bool {
        if self.data_size == 0 {
            return true;
        }
        let need = (self.data_size + cluster_size - 1) / cluster_size;
        match self.runs.last() {
            Some(r) => r.vcn + r.len >= need,
            None => false,
        }
    }
}

struct Record {
    recno: u64,
    seq: u16,
    flags: u16,
    link_count: u16,
    base_ref: u64,
    attrs: Vec<Attribute>,
}

impl Record {
    fn is_in_use(&self) -> bool {
        self.flags & RECORD_IN_USE != 0
    }

    fn is_dir(&self) -> bool {
        self.flags & RECORD_IS_DIRECTORY != 0
    }

    fn is_extension(&self) -> bool {
        self.base_ref & 0x0000_FFFF_FFFF_FFFF != 0
    }

    fn attr(&self, ty: u32) -> Option<&Attribute> {
        self.attrs.iter().find(|a| a.ty == ty)
    }
}

#[derive(Clone, Copy)]
struct IndexEntry {
    file_ref: u64,
    flags: u16,
    parent_ref: u64,
    ctime: u64,
    mtime: u64,
    mft_change: u64,
    atime: u64,
    alloc_size: u64,
    real_size: u64,
    file_attrs: u32,
    namespace: u8,
    name_len: u8,
    name: [u16; 255],
}

impl IndexEntry {
    fn is_dir(&self) -> bool {
        self.file_attrs & FILE_ATTRIBUTE_DIRECTORY != 0
    }

    fn is_dos(&self) -> bool {
        self.namespace == 2
    }

    /// NTFS metadata files (`$MFT`, `$Extend`, ...) carry the system
    /// attribute and a `$`-prefixed name.  They are not user files; `readdir`
    /// and `lookup` hide them rather than exposing the raw metadata tree.
    /// A user file that merely starts with `$` but lacks the system
    /// attribute stays visible.
    fn is_metadata(&self) -> bool {
        self.file_attrs & FILE_ATTRIBUTE_SYSTEM != 0
            || self.name_units().first() == Some(&(b'$' as u16))
    }

    fn name_units(&self) -> &[u16] {
        &self.name[..self.name_len as usize]
    }

    fn file_id(&self) -> u64 {
        make_id((self.file_ref >> 48) as u16, self.file_ref & 0x0000_FFFF_FFFF_FFFF)
    }
}

/// One directory entry in the form the mount layer consumes.
#[derive(Clone, Copy)]
pub struct Entry {
    pub id: u64,
    pub name: [u8; 255],
    pub name_len: u16,
    pub is_dir: bool,
    pub size: u64,
    pub mtime: u64,
    pub mode: u16,
    pub uid: u32,
    pub gid: u32,
}

impl Entry {
    pub fn name_bytes(&self) -> &[u8] {
        &self.name[..self.name_len as usize]
    }
}

#[derive(Clone, Copy)]
pub struct Stat {
    pub id: u64,
    pub is_dir: bool,
    pub size: u64,
    pub atime: u64,
    pub mtime: u64,
    pub ctime: u64,
    pub mode: u16,
    pub uid: u32,
    pub gid: u32,
    pub blocks: u32,
    pub nlink: u32,
}

#[derive(Clone, Copy)]
enum NameMatch<'a> {
    Unnamed,
    Exact(&'a [u8]),
    Any,
}

impl NameMatch<'_> {
    fn matches(&self, a: &Attribute) -> bool {
        match self {
            NameMatch::Unnamed => a.name_len == 0,
            NameMatch::Exact(name) => a.name_len as usize * 2 == name.len() && a.name_bytes() == *name,
            NameMatch::Any => true,
        }
    }
}

pub struct Ntfs {
    dev: VolumeDevice,
    sector_size: u32,
    cluster_size: u32,
    sectors_per_cluster: u32,
    total_sectors: u64,
    cluster_count: u64,
    mft_lcn: u64,
    mftmirr_lcn: u64,
    record_size: u32,
    index_block_size: u32,
    serial: u64,
    label: [u8; 64],
    label_len: usize,
    dirty: bool,
    mft_data: Attribute,
    upcase: Vec<u16>,
    free_clusters: u64,
}

impl Ntfs {
    /// Probe and mount a volume.  `writable` is refused before any on-disk
    /// state is read; every accepted mount is read-only.
    pub fn mount(dev: VolumeDevice, writable: bool) -> Result<Self, MountError> {
        if writable {
            log_write_refusal();
            return Err(MountError::Refused(Refusal::WriteRefused(
                "no write path (M1); remount read-only",
            )));
        }
        let dev_ss = dev.sector_size() as u32;
        // The NTFS boot sector is the first 512 bytes on every volume; the
        // BPB's own bytes-per-sector field may describe a 4096-byte sector,
        // and the block layer's byte reader handles the split.
        let mut boot = [0u8; 512];
        dev.read_bytes(0, &mut boot).map_err(|_| MountError::Io)?;
        if &boot[3..11] != b"NTFS    " {
            log_refusal(Refusal::NotNtfs);
            return Err(MountError::Refused(Refusal::NotNtfs));
        }
        if boot[510] != 0x55 || boot[511] != 0xAA {
            log_refusal(Refusal::BootSignature);
            return Err(MountError::Refused(Refusal::BootSignature));
        }
        let bps = get_u16(&boot, 0x0B)? as u32;
        // NTFS stores its own logical sector size (512 or 4096).  It must
        // equal the device logical sector size: a 512-byte BPB on a 4Kn
        // device would make every LCN/offset ambiguous, and a 4096-byte BPB
        // on a 512n device is inconsistent with the GPT/MBR it sits on.
        // The update-sequence unit stays NTFS's fixed 512 bytes regardless.
        if (bps != 512 && bps != 4096) || bps != dev_ss {
            log_refusal(Refusal::SectorSize(bps));
            return Err(MountError::Refused(Refusal::SectorSize(bps)));
        }
        let spc = boot[0x0D] as u32;
        if spc == 0 || !spc.is_power_of_two() || spc > 128 {
            log_refusal(Refusal::ClusterSize(spc));
            return Err(MountError::Refused(Refusal::ClusterSize(spc)));
        }
        let cluster_size = bps
            .checked_mul(spc)
            .filter(|v| *v <= 2 * 1024 * 1024)
            .ok_or_else(|| {
                log_refusal(Refusal::ClusterSize(bps * spc));
                MountError::Refused(Refusal::ClusterSize(bps * spc))
            })?;
        let total_sectors = get_u64(&boot, 0x28)?;
        if total_sectors < 16 || total_sectors > dev.sector_count() {
            log_refusal(Refusal::Geometry(
                "boot sector total sectors are zero or exceed the volume",
            ));
            return Err(MountError::Refused(Refusal::Geometry(
                "boot sector total sectors are zero or exceed the volume",
            )));
        }
        let cluster_count = total_sectors / spc as u64;
        if cluster_count == 0 {
            log_refusal(Refusal::Geometry("volume has no addressable clusters"));
            return Err(MountError::Refused(Refusal::Geometry(
                "volume has no addressable clusters",
            )));
        }
        let mft_lcn = get_u64(&boot, 0x30)?;
        let mftmirr_lcn = get_u64(&boot, 0x38)?;
        if mft_lcn >= cluster_count || mftmirr_lcn >= cluster_count {
            log_refusal(Refusal::Geometry(
                "boot sector $MFT or $MFTMirr cluster is outside the volume",
            ));
            return Err(MountError::Refused(Refusal::Geometry(
                "boot sector $MFT or $MFTMirr cluster is outside the volume",
            )));
        }
        let record_size = record_size_from_signed(boot[0x40] as i8, cluster_size)
            .ok_or_else(|| {
                log_refusal(Refusal::RecordSize(0));
                MountError::Refused(Refusal::RecordSize(0))
            })?;
        if !(record_size == 1024 || record_size == 2048 || record_size == 4096) {
            log_refusal(Refusal::RecordSize(record_size));
            return Err(MountError::Refused(Refusal::RecordSize(record_size)));
        }
        let index_block_size = record_size_from_signed(boot[0x44] as i8, cluster_size)
            .ok_or_else(|| {
                log_refusal(Refusal::IndexBlockSize(0));
                MountError::Refused(Refusal::IndexBlockSize(0))
            })?;
        if index_block_size < 512
            || index_block_size > MAX_INDEX_BLOCK
            || !index_block_size.is_power_of_two()
            || index_block_size % FIXUP_UNIT as u32 != 0
        {
            log_refusal(Refusal::IndexBlockSize(index_block_size));
            return Err(MountError::Refused(Refusal::IndexBlockSize(index_block_size)));
        }
        let serial = get_u64(&boot, 0x48)?;

        let mut fs = Ntfs {
            dev,
            sector_size: dev_ss,
            cluster_size,
            sectors_per_cluster: spc,
            total_sectors,
            cluster_count,
            mft_lcn,
            mftmirr_lcn,
            record_size,
            index_block_size,
            serial,
            label: [0; 64],
            label_len: 0,
            dirty: false,
            mft_data: Attribute {
                ty: ATTR_DATA,
                non_resident: true,
                flags: 0,
                id: 0,
                name_len: 0,
                name: [0; 64],
                resident: Vec::new(),
                start_vcn: 0,
                last_vcn: 0,
                data_size: 0,
                alloc_size: 0,
                init_size: 0,
                runs: Vec::new(),
            },
            upcase: Vec::new(),
            free_clusters: 0,
        };

        // The first MFT record is addressed directly from the boot sector, so
        // record 0 can bootstrap the $MFT data runlist for every later read.
        let mut rec0_buf = vec![0u8; record_size as usize];
        fs.read_range(
            mft_lcn
                .checked_mul(cluster_size as u64)
                .ok_or(MountError::Refused(Refusal::Geometry("$MFT offset overflows")))?,
            &mut rec0_buf,
        )
        .map_err(|_| MountError::Refused(Refusal::Geometry("cannot read MFT record 0")))?;
        let rec0 = parse_record(&rec0_buf, MFT_RECORD, cluster_count)
            .map_err(|_| MountError::Refused(Refusal::Geometry("MFT record 0 is not a FILE record")))?;
        if !rec0.is_in_use() || rec0.is_extension() {
            log_refusal(Refusal::Geometry("MFT record 0 is not a base in-use record"));
            return Err(MountError::Refused(Refusal::Geometry(
                "MFT record 0 is not a base in-use record",
            )));
        }
        if rec0.attr(ATTR_ATTRIBUTE_LIST).is_some() {
            log_refusal(Refusal::Unsupported(
                "$MFT attribute lists are not supported (the $MFT $DATA must be in record 0)",
            ));
            return Err(MountError::Refused(Refusal::Unsupported(
                "$MFT attribute lists are not supported (the $MFT $DATA must be in record 0)",
            )));
        }
        let mft = rec0
            .attrs
            .iter()
            .find(|a| a.ty == ATTR_DATA && a.name_len == 0)
            .ok_or_else(|| {
                log_refusal(Refusal::Geometry("MFT record 0 has no unnamed $DATA attribute"));
                MountError::Refused(Refusal::Geometry(
                    "MFT record 0 has no unnamed $DATA attribute",
                ))
            })?;
        if !mft.non_resident || mft.start_vcn != 0 || mft.is_compressed_or_encrypted() {
            log_refusal(Refusal::Unsupported("$MFT $DATA is resident, split or compressed"));
            return Err(MountError::Refused(Refusal::Unsupported(
                "$MFT $DATA is resident, split or compressed",
            )));
        }
        if mft.data_size < 16 * record_size as u64 {
            log_refusal(Refusal::Geometry("$MFT is smaller than the 16 system records"));
            return Err(MountError::Refused(Refusal::Geometry(
                "$MFT is smaller than the 16 system records",
            )));
        }
        if !mft.runs_cover_data(cluster_size as u64) {
            log_refusal(Refusal::Geometry("$MFT runlist does not cover its data size"));
            return Err(MountError::Refused(Refusal::Geometry(
                "$MFT runlist does not cover its data size",
            )));
        }
        fs.mft_data = mft.clone();

        // $Volume: the dirty flag is authoritative.  A missing or malformed
        // $VOLUME_INFORMATION is a refusal, never "assume clean".
        let volume = fs
            .read_record(VOLUME_RECORD, None)
            .map_err(|_| MountError::Refused(Refusal::Geometry("cannot read $Volume record 3")))?;
        if !volume.is_in_use() || volume.is_extension() {
            log_refusal(Refusal::Geometry("$Volume record 3 is not a base in-use record"));
            return Err(MountError::Refused(Refusal::Geometry(
                "$Volume record 3 is not a base in-use record",
            )));
        }
        let vol_info = fs
            .resolve_attr(&volume, ATTR_VOLUME_INFORMATION, NameMatch::Unnamed)
            .map_err(|_| {
                MountError::Refused(Refusal::Geometry("cannot resolve $VOLUME_INFORMATION"))
            })?
            .ok_or_else(|| {
                log_refusal(Refusal::Geometry("$Volume has no $VOLUME_INFORMATION"));
                MountError::Refused(Refusal::Geometry("$Volume has no $VOLUME_INFORMATION"))
            })?;
        let vol_value = fs.read_attr_all(&vol_info, 4096).map_err(|_| {
            MountError::Refused(Refusal::Geometry("cannot read $VOLUME_INFORMATION"))
        })?;
        if vol_value.len() < 12 {
            log_refusal(Refusal::Geometry("$VOLUME_INFORMATION is shorter than 12 bytes"));
            return Err(MountError::Refused(Refusal::Geometry(
                "$VOLUME_INFORMATION is shorter than 12 bytes",
            )));
        }
        fs.dirty = get_u16(&vol_value, 0x0A)? & 0x0001 != 0;
        if let Ok(Some(name_attr)) =
            fs.resolve_attr(&volume, ATTR_VOLUME_NAME, NameMatch::Unnamed)
        {
            if let Ok(name) = fs.read_attr_all(&name_attr, 512) {
                let mut utf8 = [0u8; 64];
                if let Some(n) = utf16_to_utf8_bytes(&name, &mut utf8) {
                    fs.label[..n].copy_from_slice(&utf8[..n]);
                    fs.label_len = n;
                }
            }
        }

        // Root directory (record 5).
        let root = fs
            .read_record(ROOT_RECORD, None)
            .map_err(|_| MountError::Refused(Refusal::Geometry("cannot read the root directory record")))?;
        if !root.is_in_use() || !root.is_dir() || root.is_extension() {
            log_refusal(Refusal::Geometry("MFT record 5 is not an in-use base directory record"));
            return Err(MountError::Refused(Refusal::Geometry(
                "MFT record 5 is not an in-use base directory record",
            )));
        }

        // $UpCase (record 10): full Unicode case folding when available.  A
        // failure here is a documented degradation to ASCII folding, not a
        // mount failure: reads and listings do not depend on it.
        match fs.load_upcase() {
            Ok(table) => fs.upcase = table,
            Err(_) => crate::kprintln!(
                "ntfs: $UpCase is unavailable; case-insensitive lookup falls back to ASCII folding"
            ),
        }

        // $Bitmap (record 6): free-space accounting for statfs/df.  A
        // missing or short bitmap is inconsistent metadata, not "zero free
        // space"; refuse the mount instead of reporting a made-up number.
        let free_clusters = fs.count_free_clusters().map_err(|_| {
            MountError::Refused(Refusal::Geometry("cannot read $Bitmap record 6"))
        })?;
        fs.free_clusters = free_clusters;

        let label: &str = if fs.label_len == 0 {
            "(none)"
        } else {
            core::str::from_utf8(&fs.label[..fs.label_len]).unwrap_or("?")
        };
        crate::kprintln!(
            "ntfs: serial 0x{:016x}, {}-byte sectors, {}-byte clusters, {} clusters, \
             MFT@{} MFTMirr@{} record {} index {}, label \"{}\"",
            fs.serial,
            fs.sector_size,
            fs.cluster_size,
            fs.cluster_count,
            fs.mft_lcn,
            fs.mftmirr_lcn,
            fs.record_size,
            fs.index_block_size,
            label
        );
        if fs.dirty {
            crate::kprintln!(
                "ntfs: WARNING: volume is dirty (0x0001); $LogFile replay is not implemented, \
                 mounted read-only"
            );
        }
        crate::kprintln!(
            "ntfs: mounted read-only; no write path, no $LogFile replay, no compression/encryption/ADS"
        );
        Ok(fs)
    }

    pub fn root_id(&self) -> u64 {
        // The root record's sequence number is stable for a read-only mount.
        // Reading record 5 here would be another I/O; the mount already
        // validated it, so encode the sequence that the record carries by
        // reading it once more only if needed.  A sequence of 0 is accepted by
        // `read_record` as "unchecked", so 5 is always a usable identity.
        let seq = self
            .read_record(ROOT_RECORD, None)
            .map(|r| r.seq)
            .unwrap_or(0);
        make_id(seq, ROOT_RECORD)
    }

    pub fn dirty(&self) -> bool {
        self.dirty
    }

    pub fn label(&self) -> &[u8] {
        &self.label[..self.label_len]
    }

    pub fn cluster_size(&self) -> u32 {
        self.cluster_size
    }

    pub fn total_clusters(&self) -> u64 {
        self.cluster_count
    }

    pub fn free_clusters(&self) -> u64 {
        self.free_clusters
    }

    pub fn total_bytes(&self) -> u64 {
        self.cluster_count.saturating_mul(self.cluster_size as u64)
    }

    pub fn free_bytes(&self) -> u64 {
        self.free_clusters.saturating_mul(self.cluster_size as u64)
    }

    /// Read `out.len()` bytes at `offset`, bounded by the NTFS total sector
    /// count and split on the device's logical sector size.
    fn read_range(&self, offset: u64, out: &mut [u8]) -> Result<(), Error> {
        let end = offset.checked_add(out.len() as u64).ok_or(Error::Corrupt)?;
        if end > self.total_sectors.saturating_mul(self.sector_size as u64) {
            return Err(Error::Corrupt);
        }
        let ss = self.sector_size as u64;
        let mut done = 0usize;
        while done < out.len() {
            let pos = offset + done as u64;
            let lba = pos / ss;
            let within = (pos % ss) as usize;
            if within == 0 && out.len() - done >= ss as usize {
                // Bound one block-layer request so a large read cannot ask a
                // driver for an unbounded descriptor count.
                let nsec = ((out.len() - done) / ss as usize).min(128) as u32;
                let bytes = nsec as usize * ss as usize;
                self.dev
                    .read_sectors(lba, nsec, &mut out[done..done + bytes])
                    .map_err(Error::from)?;
                done += bytes;
            } else {
                let mut sector = [0u8; crate::block::MAX_SECTOR_SIZE];
                self.dev
                    .read_sectors(lba, 1, &mut sector[..ss as usize])
                    .map_err(Error::from)?;
                let n = (ss as usize - within).min(out.len() - done);
                out[done..done + n].copy_from_slice(&sector[within..within + n]);
                done += n;
            }
        }
        Ok(())
    }

    fn read_record(&self, recno: u64, expect_seq: Option<u16>) -> Result<Record, Error> {
        let off = recno
            .checked_mul(self.record_size as u64)
            .ok_or(Error::Corrupt)?;
        if off
            .checked_add(self.record_size as u64)
            .ok_or(Error::Corrupt)?
            > self.mft_data.data_size
        {
            return Err(Error::NotFound);
        }
        let mut buf = vec![0u8; self.record_size as usize];
        self.read_attr(&self.mft_data, off, &mut buf)?;
        let rec = parse_record(&buf, recno, self.cluster_count)?;
        if !rec.is_in_use() {
            return Err(Error::NotFound);
        }
        if let Some(seq) = expect_seq {
            if seq != 0 && rec.seq != seq {
                return Err(Error::NotFound);
            }
        }
        Ok(rec)
    }

    /// Read `out` from one attribute.  Bytes beyond `data_size` and beyond
    /// `init_size` (the NTFS valid-data-length boundary) are zero-filled.
    fn read_attr(&self, attr: &Attribute, offset: u64, out: &mut [u8]) -> Result<(), Error> {
        let limit = if offset >= attr.data_size {
            0usize
        } else {
            out.len().min((attr.data_size - offset) as usize)
        };
        if limit < out.len() {
            out[limit..].fill(0);
        }
        if limit == 0 {
            return Ok(());
        }
        if !attr.non_resident {
            if offset as usize >= attr.resident.len() {
                return Err(Error::Corrupt);
            }
            let avail = attr.resident.len() - offset as usize;
            let n = limit.min(avail);
            out[..n].copy_from_slice(&attr.resident[offset as usize..offset as usize + n]);
            if n < limit {
                out[n..limit].fill(0);
            }
            return Ok(());
        }
        if attr.is_compressed_or_encrypted() {
            return Err(Error::Unsupported);
        }
        let cs = self.cluster_size as u64;
        let mut done = 0usize;
        while done < limit {
            let pos = offset + done as u64;
            if pos >= attr.init_size {
                out[done..limit].fill(0);
                break;
            }
            let vcn = pos / cs;
            let within = (pos % cs) as usize;
            let run = find_run(&attr.runs, vcn).ok_or(Error::Corrupt)?;
            let mut n = ((cs - within as u64) as usize).min(limit - done);
            let init_left = (attr.init_size - pos) as usize;
            n = n.min(init_left);
            if n == 0 {
                return Err(Error::Corrupt);
            }
            match run.lcn {
                None => out[done..done + n].fill(0),
                Some(lcn) => {
                    // `lcn` is the run's first cluster, not the cluster for
                    // this VCN: a multi-cluster run maps VCN `run.vcn + k` to
                    // LCN `run.lcn + k`.  Using the run start for every VCN
                    // reads the same cluster repeatedly (record 5 of a
                    // multi-cluster $MFT run came back as record 1).
                    let delta = vcn.checked_sub(run.vcn).ok_or(Error::Corrupt)?;
                    if delta >= run.len {
                        return Err(Error::Corrupt);
                    }
                    let lcn = lcn.checked_add(delta).ok_or(Error::Corrupt)?;
                    let base = lcn
                        .checked_mul(cs)
                        .and_then(|b| b.checked_add(within as u64))
                        .ok_or(Error::Corrupt)?;
                    self.read_range(base, &mut out[done..done + n])?;
                }
            }
            done += n;
        }
        Ok(())
    }

    fn read_attr_all(&self, attr: &Attribute, max: u64) -> Result<Vec<u8>, Error> {
        if attr.data_size > max {
            return Err(Error::TooLarge);
        }
        let mut buf = vec![0u8; attr.data_size as usize];
        self.read_attr(attr, 0, &mut buf)?;
        Ok(buf)
    }

    /// Resolve an attribute by type/name, following `$ATTRIBUTE_LIST`
    /// extension records and merging non-resident extents by `start_vcn`.
    fn resolve_attr(
        &self,
        rec: &Record,
        ty: u32,
        filter: NameMatch<'_>,
    ) -> Result<Option<Attribute>, Error> {
        let list = rec.attrs.iter().find(|a| a.ty == ATTR_ATTRIBUTE_LIST && a.name_len == 0);
        let Some(list) = list else {
            return Ok(rec
                .attrs
                .iter()
                .find(|a| a.ty == ty && filter.matches(a))
                .cloned());
        };
        // The attribute list itself must be readable without recursion.  A
        // list split into its own extension records is not supported; report
        // that instead of silently seeing only the first part.
        if list.non_resident
            && (list.start_vcn != 0 || !list.runs_cover_data(self.cluster_size as u64))
        {
            return Err(Error::Unsupported);
        }
        let data = self.read_attr_all(list, MAX_ATTR_LIST)?;
        let mut parts: Vec<Attribute> = Vec::new();
        let mut off = 0usize;
        while off + 26 <= data.len() {
            let ety = get_u32(&data, off)?;
            let elen = get_u16(&data, off + 4)? as usize;
            let nlen = get_u8(&data, off + 6)? as usize;
            let noff = get_u8(&data, off + 7)? as usize;
            if elen < 26 || off + elen > data.len() || noff + nlen * 2 > elen {
                return Err(Error::Corrupt);
            }
            if ety == ty {
                let ename = &data[off + noff..off + noff + nlen * 2];
                let wanted = match filter {
                    NameMatch::Unnamed => nlen == 0,
                    NameMatch::Exact(name) => ename == name,
                    NameMatch::Any => true,
                };
                if wanted {
                    let start_vcn = get_u64(&data, off + 8)?;
                    let ref_ = get_u64(&data, off + 16)?;
                    let id = get_u16(&data, off + 24)?;
                    let recno = ref_ & 0x0000_FFFF_FFFF_FFFF;
                    let seq = (ref_ >> 48) as u16;
                    let ext = self.read_record(recno, Some(seq))?;
                    // The list names the base record for attributes that
                    // stayed there, and extension records carry the base
                    // record number in their own base-reference field.
                    if recno != rec.recno
                        && ext.base_ref & 0x0000_FFFF_FFFF_FFFF != rec.recno
                    {
                        return Err(Error::Corrupt);
                    }
                    let a = ext
                        .attrs
                        .iter()
                        .find(|a| {
                            a.ty == ty
                                && a.id == id
                                && a.name_len as usize == nlen
                                && a.name_bytes() == ename
                        })
                        .ok_or(Error::Corrupt)?;
                    // A resident attribute cannot be split; only a
                    // non-resident extent carries a start_vcn.
                    if a.start_vcn != start_vcn && a.non_resident {
                        return Err(Error::Corrupt);
                    }
                    parts.push(a.clone());
                    if parts.len() > MAX_EXTENSION_PARTS {
                        return Err(Error::Corrupt);
                    }
                }
            }
            off += elen;
        }
        if parts.is_empty() {
            return Ok(None);
        }
        if parts.len() == 1 {
            let only = parts.remove(0);
            if only.non_resident && only.start_vcn != 0 {
                return Err(Error::Corrupt);
            }
            return Ok(Some(only));
        }
        parts.sort_by_key(|a| a.start_vcn);
        let mut base = parts[0].clone();
        if !base.non_resident || base.start_vcn != 0 {
            return Err(Error::Corrupt);
        }
        let mut expected = base.last_vcn.checked_add(1).ok_or(Error::Corrupt)?;
        for p in &parts[1..] {
            if !p.non_resident || p.start_vcn != expected || p.data_size != 0 {
                return Err(Error::Corrupt);
            }
            base.runs.extend_from_slice(&p.runs);
            base.last_vcn = p.last_vcn;
            expected = p.last_vcn.checked_add(1).ok_or(Error::Corrupt)?;
        }
        if !base.runs_cover_data(self.cluster_size as u64) {
            return Err(Error::Corrupt);
        }
        Ok(Some(base))
    }

    fn resolve_index_attr(&self, rec: &Record, ty: u32) -> Result<Option<Attribute>, Error> {
        if let Some(a) = self.resolve_attr(rec, ty, NameMatch::Exact(&I30_NAME[..]))? {
            return Ok(Some(a));
        }
        if let Some(a) = self.resolve_attr(rec, ty, NameMatch::Unnamed)? {
            return Ok(Some(a));
        }
        self.resolve_attr(rec, ty, NameMatch::Any)
    }

    fn load_upcase(&self) -> Result<Vec<u16>, Error> {
        let rec = self.read_record(UPPER_RECORD, None)?;
        if !rec.is_in_use() || rec.is_extension() {
            return Err(Error::Corrupt);
        }
        let data = self
            .resolve_attr(&rec, ATTR_DATA, NameMatch::Unnamed)?
            .ok_or(Error::Corrupt)?;
        if data.data_size != 65536 * 2 {
            return Err(Error::Unsupported);
        }
        let bytes = self.read_attr_all(&data, 65536 * 2)?;
        let mut table = vec![0u16; 65536];
        for (i, slot) in table.iter_mut().enumerate() {
            *slot = get_u16(&bytes, i * 2)?;
        }
        Ok(table)
    }

    fn count_free_clusters(&self) -> Result<u64, Error> {
        let rec = self.read_record(BITMAP_RECORD, None)?;
        if !rec.is_in_use() || rec.is_extension() {
            return Err(Error::Corrupt);
        }
        let data = self
            .resolve_attr(&rec, ATTR_DATA, NameMatch::Unnamed)?
            .ok_or(Error::Corrupt)?;
        let need = (self.cluster_count + 7) / 8;
        if data.data_size < need {
            return Err(Error::Corrupt);
        }
        if data.data_size > MAX_BITMAP_BYTES {
            crate::kprintln!(
                "ntfs: $Bitmap is {} bytes; free-space accounting skipped (statfs free=0)",
                data.data_size
            );
            return Ok(0);
        }
        let mut free = 0u64;
        let mut cluster = 0u64;
        let mut buf = [0u8; 4096];
        let mut pos = 0u64;
        while pos < need {
            let n = ((need - pos) as usize).min(buf.len());
            self.read_attr(&data, pos, &mut buf[..n])?;
            for &byte in &buf[..n] {
                if cluster >= self.cluster_count {
                    break;
                }
                let bits = (self.cluster_count - cluster).min(8) as u8;
                let mut mask = 1u8;
                for _ in 0..bits {
                    if byte & mask == 0 {
                        free += 1;
                    }
                    mask <<= 1;
                }
                cluster += bits as u64;
            }
            pos += n as u64;
        }
        Ok(free)
    }

    fn upcase_unit(&self, c: u16) -> u16 {
        if self.upcase.len() == 65536 {
            self.upcase[c as usize]
        } else if c >= b'a' as u16 && c <= b'z' as u16 {
            c - 32
        } else {
            c
        }
    }

    fn name_eq(&self, a: &[u16], b: &[u16]) -> bool {
        a.len() == b.len()
            && a.iter()
                .zip(b.iter())
                .all(|(&x, &y)| self.upcase_unit(x) == self.upcase_unit(y))
    }

    /// Enumerate every index entry of a directory.  The callback returns
    /// `false` to stop early.  The index root's entries and every allocated
    /// `INDX` block selected by the `$BITMAP` are visited exactly once.
    fn for_each_index_entry<F>(&self, rec: &Record, f: &mut F) -> Result<(), Error>
    where
        F: FnMut(&IndexEntry) -> Result<bool, Error>,
    {
        let root = self
            .resolve_index_attr(rec, ATTR_INDEX_ROOT)?
            .ok_or(Error::Corrupt)?;
        let value = &root.resident;
        if !root.non_resident && value.len() >= 0x20 {
            let attr_type = get_u32(value, 0)?;
            let collation = get_u32(value, 4)?;
            let block_size = get_u32(value, 8)?;
            if attr_type != ATTR_FILE_NAME || collation != 1 {
                return Err(Error::Unsupported);
            }
            if block_size != self.index_block_size {
                return Err(Error::Corrupt);
            }
            let entries_off = get_u32(value, 0x10)? as usize;
            let index_len = get_u32(value, 0x14)? as usize;
            let flags = get_u8(value, 0x1C)?;
            let start = 0x10usize
                .checked_add(entries_off)
                .ok_or(Error::Corrupt)?;
            let end = 0x10usize
                .checked_add(index_len)
                .ok_or(Error::Corrupt)?;
            if start < 0x20 || end > value.len() || start > end {
                return Err(Error::Corrupt);
            }
            if !walk_index_entries(value, start, end, f)? {
                return Ok(());
            }
            if flags & INDEX_HAS_ALLOCATION == 0 {
                return Ok(());
            }
        } else {
            return Err(Error::Corrupt);
        }

        let alloc = self
            .resolve_index_attr(rec, ATTR_INDEX_ALLOCATION)?
            .ok_or(Error::Corrupt)?;
        let bitmap = self
            .resolve_index_attr(rec, ATTR_BITMAP)?
            .ok_or(Error::Corrupt)?;
        let bs = self.index_block_size as u64;
        if alloc.data_size == 0 || alloc.data_size % bs != 0 {
            return Err(Error::Corrupt);
        }
        let blocks = alloc.data_size / bs;
        let bm_need = (blocks + 7) / 8;
        if bitmap.data_size < bm_need {
            return Err(Error::Corrupt);
        }
        let bm = self.read_attr_all(&bitmap, MAX_BITMAP_BYTES)?;
        let mut buf = vec![0u8; self.index_block_size as usize];
        let mut vcn = 0u64;
        while vcn < blocks {
            if bm[(vcn / 8) as usize] & (1 << (vcn % 8)) == 0 {
                vcn += 1;
                continue;
            }
            let off = vcn
                .checked_mul(bs)
                .ok_or(Error::Corrupt)?;
            self.read_attr(&alloc, off, &mut buf)?;
            apply_fixup(&mut buf)?;
            if &buf[0..4] != b"INDX" {
                return Err(Error::Corrupt);
            }
            let block_vcn = get_u64(&buf, 0x10)?;
            if block_vcn != vcn && block_vcn != u64::MAX {
                return Err(Error::Corrupt);
            }
            let entries_off = get_u32(&buf, 0x18)? as usize;
            let index_len = get_u32(&buf, 0x1C)? as usize;
            let start = 0x18usize
                .checked_add(entries_off)
                .ok_or(Error::Corrupt)?;
            let end = 0x18usize
                .checked_add(index_len)
                .ok_or(Error::Corrupt)?;
            if start < 0x28 || end > buf.len() || start > end {
                return Err(Error::Corrupt);
            }
            if !walk_index_entries(&buf, start, end, f)? {
                return Ok(());
            }
            vcn += 1;
        }
        Ok(())
    }

    fn entry_from_index(&self, e: &IndexEntry) -> Result<Entry, Error> {
        let mut name = [0u8; 255];
        let n = utf16_to_utf8(e.name_units(), &mut name).ok_or(Error::NameTooLong)?;
        Ok(Entry {
            id: e.file_id(),
            name,
            name_len: n as u16,
            is_dir: e.is_dir(),
            size: e.real_size,
            mtime: filetime_to_unix(e.mtime),
            mode: if e.is_dir() { 0o040755 } else { 0o100644 },
            uid: 0,
            gid: 0,
        })
    }

    // NTFS lookup carries several 4 KiB index/attribute buffers.  Out of
    // line it is only charged to the NTFS path; inlined into
    // `mount::lookup` it made every FAT/FFS2 lookup reserve those bytes too.
    #[inline(never)]
    pub fn lookup(&self, dir: u64, name: &[u8]) -> Result<Option<Entry>, Error> {
        let (seq, recno) = split_id(dir);
        let rec = self.read_record(recno, Some(seq))?;
        if rec.is_extension() {
            return Err(Error::NotFound);
        }
        if !rec.is_dir() {
            return Err(Error::NotDirectory);
        }
        let mut query = [0u16; 255];
        let qn = utf8_to_utf16(name, &mut query).ok_or(Error::NotFound)?;
        if qn == 0 {
            return Err(Error::InvalidName);
        }
        let query = &query[..qn];
        let mut found: Option<Entry> = None;
        self.for_each_index_entry(&rec, &mut |e| {
            if e.name_len as usize == 0 || e.is_metadata() {
                return Ok(true);
            }
            if self.name_eq(query, e.name_units()) {
                found = Some(self.entry_from_index(e)?);
                return Ok(false);
            }
            Ok(true)
        })?;
        Ok(found)
    }

    pub fn list<F>(&self, dir: u64, cb: &mut F) -> Result<(), Error>
    where
        F: FnMut(&Entry),
    {
        let (seq, recno) = split_id(dir);
        let rec = self.read_record(recno, Some(seq))?;
        if rec.is_extension() {
            return Err(Error::NotFound);
        }
        if !rec.is_dir() {
            return Err(Error::NotDirectory);
        }
        let mut count = 0usize;
        self.for_each_index_entry(&rec, &mut |e| {
            // The DOS 8.3 alias namespace duplicates a long name that is
            // present in namespace 0/1/3; listing it twice would be wrong.
            // `lookup` still accepts the alias.
            if e.is_dos()
                || e.name_len == 0
                || is_dot_name(e.name_units())
                || e.is_metadata()
            {
                return Ok(true);
            }
            // The VFS name buffer is 255 bytes.  A longer UTF-8 encoding is
            // skipped rather than truncated into a different, unopenable name
            // (documented in the module header).
            let entry = match self.entry_from_index(e) {
                Ok(entry) => entry,
                Err(Error::NameTooLong) => return Ok(true),
                Err(e) => return Err(e),
            };
            count += 1;
            if count > MAX_INDEX_ENTRIES {
                return Err(Error::Corrupt);
            }
            cb(&entry);
            Ok(true)
        })
    }

    pub fn dir_is_empty(&self, dir: u64) -> Result<bool, Error> {
        let (seq, recno) = split_id(dir);
        let rec = self.read_record(recno, Some(seq))?;
        if rec.is_extension() {
            return Err(Error::NotFound);
        }
        if !rec.is_dir() {
            return Err(Error::NotDirectory);
        }
        let mut empty = true;
        self.for_each_index_entry(&rec, &mut |e| {
            if e.is_dos()
                || e.name_len == 0
                || is_dot_name(e.name_units())
                || e.is_metadata()
            {
                return Ok(true);
            }
            empty = false;
            Ok(false)
        })?;
        Ok(empty)
    }

    pub fn stat(&self, id: u64) -> Result<Stat, Error> {
        let (seq, recno) = split_id(id);
        let rec = self.read_record(recno, Some(seq))?;
        if rec.is_extension() {
            return Err(Error::NotFound);
        }
        let is_dir = rec.is_dir();
        let mut atime = 0u64;
        let mut mtime = 0u64;
        let mut ctime = 0u64;
        if let Some(si) = self.resolve_attr(&rec, ATTR_STANDARD_INFORMATION, NameMatch::Unnamed)? {
            let v = &si.resident;
            if !si.non_resident && v.len() >= 0x20 {
                mtime = filetime_to_unix(get_u64(v, 0x08)?);
                // 0x10 is the MFT-change time; POSIX ctime is the closest
                // analogue and is what the ext4/FAT drivers expose too.  The
                // creation time at 0x00 has no POSIX stat field.
                ctime = filetime_to_unix(get_u64(v, 0x10)?);
                atime = filetime_to_unix(get_u64(v, 0x18)?);
            }
        }
        let data = if is_dir {
            None
        } else {
            self.resolve_attr(&rec, ATTR_DATA, NameMatch::Unnamed)?
        };
        let (size, blocks) = match &data {
            Some(a) => {
                let alloc = a.alloc_size.min(u32::MAX as u64 * 512);
                (a.data_size, (alloc / 512).min(u32::MAX as u64) as u32)
            }
            None => (0, 0),
        };
        Ok(Stat {
            id,
            is_dir,
            size,
            atime,
            mtime,
            ctime,
            mode: if is_dir { 0o040755 } else { 0o100644 },
            uid: 0,
            gid: 0,
            blocks,
            nlink: (rec.link_count as u32).max(1),
        })
    }

    pub fn read_at(&self, id: u64, offset: u64, out: &mut [u8]) -> Result<usize, Error> {
        let (seq, recno) = split_id(id);
        let rec = self.read_record(recno, Some(seq))?;
        if rec.is_extension() {
            return Err(Error::NotFound);
        }
        if rec.is_dir() {
            return Err(Error::IsDirectory);
        }
        let data = self
            .resolve_attr(&rec, ATTR_DATA, NameMatch::Unnamed)?
            .ok_or(Error::NotFound)?;
        if data.is_compressed_or_encrypted() {
            // Never return compressed/encrypted bytes as if they were the
            // file's logical contents.  Sparse-only attributes (0x8000 with
            // no compression flag) are handled by the runlist zero runs.
            return Err(Error::Unsupported);
        }
        if offset >= data.data_size {
            return Ok(0);
        }
        let n = out.len().min((data.data_size - offset) as usize);
        self.read_attr(&data, offset, &mut out[..n])?;
        Ok(n)
    }
}

fn record_size_from_signed(v: i8, cluster_size: u32) -> Option<u32> {
    if v > 0 {
        (v as u32).checked_mul(cluster_size)
    } else if v < 0 {
        let shift = (-(v as i32)) as u32;
        if shift >= 32 {
            None
        } else {
            Some(1u32 << shift)
        }
    } else {
        None
    }
}

fn make_id(seq: u16, recno: u64) -> u64 {
    ((seq as u64) << 48) | (recno & 0x0000_FFFF_FFFF_FFFF)
}

fn split_id(id: u64) -> (u16, u64) {
    ((id >> 48) as u16, id & 0x0000_FFFF_FFFF_FFFF)
}

fn filetime_to_unix(ft: u64) -> u64 {
    if ft == 0 {
        return 0;
    }
    let secs = ft / 10_000_000;
    secs.saturating_sub(FILETIME_EPOCH_DIFF)
}

fn is_dot_name(name: &[u16]) -> bool {
    (name.len() == 1 && name[0] == b'.' as u16)
        || (name.len() == 2 && name[0] == b'.' as u16 && name[1] == b'.' as u16)
}

fn find_run(runs: &[Run], vcn: u64) -> Option<&Run> {
    // Runs are sorted by VCN and non-overlapping.  Binary search for the last
    // run whose start is <= vcn, then check its end.
    let mut lo = 0usize;
    let mut hi = runs.len();
    while lo < hi {
        let mid = (lo + hi) / 2;
        if runs[mid].vcn <= vcn {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    if lo == 0 {
        return None;
    }
    let r = &runs[lo - 1];
    if vcn < r.vcn.saturating_add(r.len) {
        Some(r)
    } else {
        None
    }
}

fn apply_fixup(buf: &mut [u8]) -> Result<(), Error> {
    // A 512-byte index block has one fixup unit; a 1024-byte MFT record has
    // two.  The unit is NTFS's 512-byte update-sequence unit, not the device
    // logical sector size.
    if buf.len() < FIXUP_UNIT || buf.len() % FIXUP_UNIT != 0 {
        return Err(Error::Corrupt);
    }
    let usa_off = get_u16(buf, 4)? as usize;
    let usa_count = get_u16(buf, 6)? as usize;
    if usa_count < 2 {
        return Err(Error::Corrupt);
    }
    let nblocks = usa_count - 1;
    if nblocks * FIXUP_UNIT != buf.len() {
        return Err(Error::Corrupt);
    }
    if usa_off < 8 || usa_off + usa_count * 2 > buf.len() {
        return Err(Error::Corrupt);
    }
    let usn = get_u16(buf, usa_off)?;
    for i in 0..nblocks {
        let off = (i + 1) * FIXUP_UNIT - 2;
        if get_u16(buf, off)? != usn {
            return Err(Error::Corrupt);
        }
        let saved = usa_off + (i + 1) * 2;
        buf[off] = buf[saved];
        buf[off + 1] = buf[saved + 1];
    }
    Ok(())
}

fn parse_record(buf: &[u8], recno: u64, cluster_count: u64) -> Result<Record, Error> {
    if buf.len() < 0x30 || &buf[0..4] != b"FILE" {
        return Err(Error::Corrupt);
    }
    let mut fixed = buf.to_vec();
    apply_fixup(&mut fixed)?;
    let seq = get_u16(&fixed, 0x10)?;
    let link_count = get_u16(&fixed, 0x12)?;
    let attr_off = get_u16(&fixed, 0x14)? as usize;
    let flags = get_u16(&fixed, 0x16)?;
    let used = get_u32(&fixed, 0x18)? as usize;
    let alloc = get_u32(&fixed, 0x1C)? as usize;
    let base_ref = get_u64(&fixed, 0x20)?;
    if used < 0x30 || used > fixed.len() || alloc < used || alloc > fixed.len() {
        return Err(Error::Corrupt);
    }
    if attr_off < 0x18 || attr_off >= used {
        return Err(Error::Corrupt);
    }
    let attrs = parse_attributes(&fixed, attr_off, used, cluster_count)?;
    Ok(Record {
        recno,
        seq,
        flags,
        link_count,
        base_ref,
        attrs,
    })
}

fn parse_attributes(
    buf: &[u8],
    mut off: usize,
    used: usize,
    cluster_count: u64,
) -> Result<Vec<Attribute>, Error> {
    let mut attrs = Vec::new();
    let mut count = 0usize;
    loop {
        if off + 8 > used {
            return Err(Error::Corrupt);
        }
        let ty = get_u32(buf, off)?;
        if ty == ATTR_END {
            break;
        }
        let len = get_u32(buf, off + 4)? as usize;
        if len < 0x18 || len % 8 != 0 || off + len > used {
            return Err(Error::Corrupt);
        }
        let non_resident = get_u8(buf, off + 8)? != 0;
        let name_len = get_u8(buf, off + 9)?;
        let name_off = get_u16(buf, off + 0x0A)? as usize;
        let flags = get_u16(buf, off + 0x0C)?;
        let id = get_u16(buf, off + 0x0E)?;
        let mut name = [0u8; 64];
        if name_len > 0 {
            let nbytes = name_len as usize * 2;
            if nbytes > name.len() || name_off < 0x18 || name_off + nbytes > len {
                return Err(Error::Unsupported);
            }
            name[..nbytes].copy_from_slice(&buf[off + name_off..off + name_off + nbytes]);
        }
        let mut attr = Attribute {
            ty,
            non_resident,
            flags,
            id,
            name_len,
            name,
            resident: Vec::new(),
            start_vcn: 0,
            last_vcn: 0,
            data_size: 0,
            alloc_size: 0,
            init_size: 0,
            runs: Vec::new(),
        };
        if !non_resident {
            let vlen = get_u32(buf, off + 0x10)? as usize;
            let voff = get_u16(buf, off + 0x14)? as usize;
            if voff < 0x18 || voff + vlen > len {
                return Err(Error::Corrupt);
            }
            attr.resident = buf[off + voff..off + voff + vlen].to_vec();
            attr.data_size = vlen as u64;
            attr.alloc_size = vlen as u64;
            attr.init_size = vlen as u64;
        } else {
            attr.start_vcn = get_u64(buf, off + 0x10)?;
            attr.last_vcn = get_u64(buf, off + 0x18)?;
            let run_off = get_u16(buf, off + 0x20)? as usize;
            attr.alloc_size = get_u64(buf, off + 0x28)?;
            attr.data_size = get_u64(buf, off + 0x30)?;
            attr.init_size = get_u64(buf, off + 0x38)?;
            if run_off < 0x40 || run_off > len {
                return Err(Error::Corrupt);
            }
            if attr.init_size > attr.data_size {
                return Err(Error::Corrupt);
            }
            if attr.data_size > 0 && attr.last_vcn < attr.start_vcn {
                return Err(Error::Corrupt);
            }
            attr.runs = decode_runs(
                &buf[off + run_off..off + len],
                attr.start_vcn,
                cluster_count,
            )?;
            if attr.data_size > 0 && attr.runs.is_empty() {
                return Err(Error::Corrupt);
            }
        }
        attrs.push(attr);
        count += 1;
        if count > MAX_ATTRIBUTES {
            return Err(Error::Corrupt);
        }
        off += len;
    }
    Ok(attrs)
}

fn decode_runs(data: &[u8], start_vcn: u64, cluster_count: u64) -> Result<Vec<Run>, Error> {
    let mut runs = Vec::new();
    let mut pos = 0usize;
    let mut vcn = start_vcn;
    let mut lcn: i64 = 0;
    while pos < data.len() {
        let hdr = data[pos];
        pos += 1;
        if hdr == 0 {
            break;
        }
        let len_bytes = (hdr & 0x0F) as usize;
        let off_bytes = (hdr >> 4) as usize;
        if len_bytes == 0 || len_bytes > 8 || off_bytes > 8 {
            return Err(Error::Corrupt);
        }
        if pos + len_bytes + off_bytes > data.len() {
            return Err(Error::Corrupt);
        }
        let len = read_uint_le(&data[pos..pos + len_bytes]);
        pos += len_bytes;
        if len == 0 {
            return Err(Error::Corrupt);
        }
        let lcn_opt = if off_bytes == 0 {
            None
        } else {
            let delta = read_int_le(&data[pos..pos + off_bytes]);
            pos += off_bytes;
            lcn = lcn.checked_add(delta).ok_or(Error::Corrupt)?;
            if lcn < 0 || lcn as u64 >= cluster_count {
                return Err(Error::Corrupt);
            }
            Some(lcn as u64)
        };
        let end = vcn.checked_add(len).ok_or(Error::Corrupt)?;
        if end > cluster_count {
            return Err(Error::Corrupt);
        }
        runs.push(Run {
            vcn,
            lcn: lcn_opt,
            len,
        });
        if runs.len() > MAX_RUNS {
            return Err(Error::Corrupt);
        }
        vcn = end;
    }
    Ok(runs)
}

fn walk_index_entries<F>(
    buf: &[u8],
    start: usize,
    end: usize,
    f: &mut F,
) -> Result<bool, Error>
where
    F: FnMut(&IndexEntry) -> Result<bool, Error>,
{
    let mut off = start;
    let mut saw_last = false;
    let mut count = 0usize;
    while off < end {
        if off + 0x10 > end {
            return Err(Error::Corrupt);
        }
        let file_ref = get_u64(buf, off)?;
        let entry_len = get_u16(buf, off + 8)? as usize;
        let key_len = get_u16(buf, off + 0x0A)? as usize;
        let flags = get_u16(buf, off + 0x0C)?;
        if entry_len < 0x10 || entry_len % 8 != 0 || off + entry_len > end {
            return Err(Error::Corrupt);
        }
        if flags & INDEX_ENTRY_LAST != 0 {
            saw_last = true;
            break;
        }
        if key_len < 0x42 || 0x10 + key_len > entry_len {
            return Err(Error::Corrupt);
        }
        let key = &buf[off + 0x10..off + 0x10 + key_len];
        let e = parse_file_name(key, file_ref, flags)?;
        count += 1;
        if count > MAX_INDEX_ENTRIES {
            return Err(Error::Corrupt);
        }
        if !f(&e)? {
            return Ok(false);
        }
        off += entry_len;
    }
    if !saw_last {
        return Err(Error::Corrupt);
    }
    Ok(true)
}

fn parse_file_name(key: &[u8], file_ref: u64, flags: u16) -> Result<IndexEntry, Error> {
    if key.len() < 0x42 {
        return Err(Error::Corrupt);
    }
    let name_len = get_u8(key, 0x40)?;
    if 0x42 + name_len as usize * 2 > key.len() {
        return Err(Error::Corrupt);
    }
    let mut e = IndexEntry {
        file_ref,
        flags,
        parent_ref: get_u64(key, 0x00)?,
        ctime: get_u64(key, 0x08)?,
        mtime: get_u64(key, 0x10)?,
        mft_change: get_u64(key, 0x18)?,
        atime: get_u64(key, 0x20)?,
        alloc_size: get_u64(key, 0x28)?,
        real_size: get_u64(key, 0x30)?,
        file_attrs: get_u32(key, 0x38)?,
        namespace: get_u8(key, 0x41)?,
        name_len,
        name: [0; 255],
    };
    for i in 0..name_len as usize {
        e.name[i] = get_u16(key, 0x42 + i * 2)?;
    }
    Ok(e)
}

fn read_uint_le(b: &[u8]) -> u64 {
    let mut v = 0u64;
    for (i, &byte) in b.iter().enumerate() {
        v |= (byte as u64) << (i * 8);
    }
    v
}

fn read_int_le(b: &[u8]) -> i64 {
    let mut v = read_uint_le(b) as i64;
    let bits = b.len() * 8;
    if bits < 64 && (v & (1i64 << (bits - 1))) != 0 {
        v |= !0i64 << bits;
    }
    v
}

fn utf16_to_utf8(units: &[u16], out: &mut [u8]) -> Option<usize> {
    let mut n = 0usize;
    let mut i = 0usize;
    while i < units.len() {
        let c = units[i];
        let cp: u32 = if (0xD800..0xDC00).contains(&c) {
            if i + 1 < units.len() && (0xDC00..0xE000).contains(&units[i + 1]) {
                let lo = units[i + 1] as u32;
                i += 2;
                0x1_0000 + (((c as u32) - 0xD800) << 10) + (lo - 0xDC00)
            } else {
                i += 1;
                0xFFFD
            }
        } else if (0xDC00..0xE000).contains(&c) {
            i += 1;
            0xFFFD
        } else {
            i += 1;
            c as u32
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
            return None;
        }
        match need {
            1 => {
                out[n] = cp as u8;
                n += 1;
            }
            2 => {
                out[n] = 0xC0 | (cp >> 6) as u8;
                out[n + 1] = 0x80 | (cp & 0x3F) as u8;
                n += 2;
            }
            3 => {
                out[n] = 0xE0 | (cp >> 12) as u8;
                out[n + 1] = 0x80 | ((cp >> 6) & 0x3F) as u8;
                out[n + 2] = 0x80 | (cp & 0x3F) as u8;
                n += 3;
            }
            _ => {
                out[n] = 0xF0 | (cp >> 18) as u8;
                out[n + 1] = 0x80 | ((cp >> 12) & 0x3F) as u8;
                out[n + 2] = 0x80 | ((cp >> 6) & 0x3F) as u8;
                out[n + 3] = 0x80 | (cp & 0x3F) as u8;
                n += 4;
            }
        }
    }
    Some(n)
}

fn utf16_to_utf8_bytes(bytes: &[u8], out: &mut [u8]) -> Option<usize> {
    if bytes.len() % 2 != 0 {
        return None;
    }
    let mut units = [0u16; 256];
    let n = bytes.len() / 2;
    if n > units.len() {
        return None;
    }
    for i in 0..n {
        units[i] = get_u16(bytes, i * 2).ok()?;
    }
    utf16_to_utf8(&units[..n], out)
}

fn utf8_to_utf16(bytes: &[u8], out: &mut [u16]) -> Option<usize> {
    let mut n = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        let b0 = bytes[i];
        let (cp, len) = if b0 < 0x80 {
            (b0 as u32, 1)
        } else if b0 & 0xE0 == 0xC0 {
            if i + 1 >= bytes.len() || bytes[i + 1] & 0xC0 != 0x80 {
                return None;
            }
            ((((b0 & 0x1F) as u32) << 6) | (bytes[i + 1] & 0x3F) as u32, 2)
        } else if b0 & 0xF0 == 0xE0 {
            if i + 2 >= bytes.len()
                || bytes[i + 1] & 0xC0 != 0x80
                || bytes[i + 2] & 0xC0 != 0x80
            {
                return None;
            }
            (
                (((b0 & 0x0F) as u32) << 12)
                    | (((bytes[i + 1] & 0x3F) as u32) << 6)
                    | (bytes[i + 2] & 0x3F) as u32,
                3,
            )
        } else if b0 & 0xF8 == 0xF0 {
            if i + 3 >= bytes.len()
                || bytes[i + 1] & 0xC0 != 0x80
                || bytes[i + 2] & 0xC0 != 0x80
                || bytes[i + 3] & 0xC0 != 0x80
            {
                return None;
            }
            (
                (((b0 & 0x07) as u32) << 18)
                    | (((bytes[i + 1] & 0x3F) as u32) << 12)
                    | (((bytes[i + 2] & 0x3F) as u32) << 6)
                    | (bytes[i + 3] & 0x3F) as u32,
                4,
            )
        } else {
            return None;
        };
        i += len;
        if cp > 0x10FFFF || (0xD800..0xE000).contains(&cp) {
            return None;
        }
        if cp < 0x1_0000 {
            if n + 1 > out.len() {
                return None;
            }
            out[n] = cp as u16;
            n += 1;
        } else {
            if n + 2 > out.len() {
                return None;
            }
            let v = cp - 0x1_0000;
            out[n] = 0xD800 | (v >> 10) as u16;
            out[n + 1] = 0xDC00 | (v & 0x3FF) as u16;
            n += 2;
        }
    }
    Some(n)
}

fn get_u8(b: &[u8], off: usize) -> Result<u8, Error> {
    b.get(off).copied().ok_or(Error::Corrupt)
}

fn get_u16(b: &[u8], off: usize) -> Result<u16, Error> {
    let s = b.get(off..off + 2).ok_or(Error::Corrupt)?;
    Ok(u16::from_le_bytes([s[0], s[1]]))
}

fn get_u32(b: &[u8], off: usize) -> Result<u32, Error> {
    let s = b.get(off..off + 4).ok_or(Error::Corrupt)?;
    Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

fn get_u64(b: &[u8], off: usize) -> Result<u64, Error> {
    let s = b.get(off..off + 8).ok_or(Error::Corrupt)?;
    Ok(u64::from_le_bytes([
        s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
    ]))
}
