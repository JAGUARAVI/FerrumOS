//! Block-device layer shared by ATA PIO, AHCI/SATA and NVMe.
//!
//! The layer exposes a uniform, polled 512-byte-sector view (`read_sectors`,
//! `write_sectors`, `flush`) plus MBR partition scanning.  Filesystems never
//! talk to a controller directly: they hold a [`VolumeDevice`], which pins one
//! partition (or a whole unpartitioned disk) and carries the read-only flag
//! selected at mount time.
//!
//! ATA exposes four legacy IDE positions (primary/secondary x master/slave).
//! AHCI exposes every port whose `PxSSTS.DET` reported a device; NVMe exposes
//! namespace 1.  A device whose logical sector size is not 512 bytes is listed
//! but filesystem mounting is refused, because both FerrumFS and FAT32 are
//! defined in 512-byte sectors here.

use crate::ata::{Ata, SECTOR_SIZE};
use crate::ferrumfs::{BlockDevice, BlockError as FsBlockError, BLOCK_SIZE};
use crate::sync::IrqSpinLock;

pub const MAX_DEVICES: usize = 8;
pub const MAX_VOLUMES: usize = 32;

pub const PART_TYPE_FERRUMFS: u8 = 0x99;
pub const PART_TYPE_FAT: u8 = 0xEF;
pub const PART_TYPE_LINUX: u8 = 0x83;

/// Errors reported by the block layer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockError {
    Io,
    OutOfRange,
    ReadOnly,
    Unsupported,
    NoDevice,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceKind {
    /// Legacy IDE: channel 0 = 0x1F0, 1 = 0x170; drive 0 = master, 1 = slave.
    Ata { channel: u8, drive: u8 },
    /// AHCI port number stored in `Px` registers (not a disk ordinal).
    Ahci { port: u8 },
    Nvme,
}

#[derive(Clone, Copy)]
pub struct Device {
    pub used: bool,
    pub kind: DeviceKind,
    pub sectors: u64,
    pub sector_size: u16,
    pub read_only: bool,
    pub name: [u8; 8],
    pub name_len: u8,
}

impl Device {
    pub const fn empty() -> Self {
        Device {
            used: false,
            kind: DeviceKind::Nvme,
            sectors: 0,
            sector_size: 512,
            read_only: false,
            name: [0; 8],
            name_len: 0,
        }
    }

    pub fn name_str(&self) -> &str {
        core::str::from_utf8(&self.name[..self.name_len as usize]).unwrap_or("?")
    }
}

/// One mountable extent: an MBR partition (`part` 1..=4) or a whole disk
/// (`part == 0`) whose sector 0 is already a filesystem boot sector.
#[derive(Clone, Copy)]
pub struct Volume {
    pub used: bool,
    pub dev: u8,
    pub start_lba: u64,
    pub sectors: u64,
    pub part: u8,
    pub ty: u8,
}

impl Volume {
    pub const fn empty() -> Self {
        Volume {
            used: false,
            dev: 0,
            start_lba: 0,
            sectors: 0,
            part: 0,
            ty: 0,
        }
    }
}

/// One decoded MBR entry.
#[derive(Clone, Copy, Debug, Default)]
pub struct Partition {
    pub index: u8,
    pub bootable: bool,
    pub ty: u8,
    pub start_lba: u64,
    pub sectors: u64,
}

static mut ATA_DISKS: [Option<Ata>; 4] = [None, None, None, None];
static mut DEVICES: [Device; MAX_DEVICES] = [Device::empty(); MAX_DEVICES];
static mut VOLUMES: [Volume; MAX_VOLUMES] = [Volume::empty(); MAX_VOLUMES];
static mut DEVICE_COUNT: usize = 0;
static mut VOLUME_COUNT: usize = 0;
static mut INITIALIZED: bool = false;
static INIT_LOCK: IrqSpinLock = IrqSpinLock::new();

/// Return a 64-byte-aligned sub-slice of `raw` for an NVMe PRP.
///
/// The kernel heap guarantees only 16-byte alignment, and the global
/// allocator rejects `Layout::align() > 16`; a plain `Box<[u8; 512]>` is
/// therefore both under-aligned and incapable of a custom alignment.  A
/// small over-allocation plus manual alignment avoids both problems, and
/// keeps the DMA buffer off the high-half kernel stack (outside the NVMe
/// driver's 8 GiB window).
fn aligned_sector(raw: &mut [u8]) -> Option<&mut [u8]> {
    let base = raw.as_mut_ptr() as usize;
    let off = (64 - (base & 63)) & 63;
    if off + SECTOR_SIZE > raw.len() {
        return None;
    }
    unsafe { Some(core::slice::from_raw_parts_mut(raw.as_mut_ptr().add(off), SECTOR_SIZE)) }
}

#[inline]
fn ata_index(channel: u8, drive: u8) -> usize {
    channel as usize * 2 + drive as usize
}

impl Device {
    fn read_sector(&self, lba: u64, out: &mut [u8]) -> Result<(), BlockError> {
        if out.len() < SECTOR_SIZE {
            return Err(BlockError::Unsupported);
        }
        if self.sector_size != SECTOR_SIZE as u16 {
            return Err(BlockError::Unsupported);
        }
        if lba >= self.sectors {
            return Err(BlockError::OutOfRange);
        }
        match self.kind {
            DeviceKind::Ata { channel, drive } => {
                let ata = unsafe {
                    (*core::ptr::addr_of!(ATA_DISKS[ata_index(channel, drive)])).as_ref()
                }
                .ok_or(BlockError::NoDevice)?;
                if lba > u32::MAX as u64 {
                    return Err(BlockError::OutOfRange);
                }
                ata.read_sectors(lba as u32, 1, out)
                    .map_err(|_| BlockError::Io)
            }
            DeviceKind::Ahci { port } => {
                crate::ahci::read_port_sector(port as usize, lba, out)
                    .map_err(|_| BlockError::Io)
            }
            DeviceKind::Nvme => {
                // NVMe logical blocks can exceed 512 bytes; the size check
                // above rejects those before this one-block transfer.
                let mut raw = alloc::vec![0u8; SECTOR_SIZE + 64];
                let tmp = aligned_sector(&mut raw).ok_or(BlockError::Io)?;
                crate::nvme::read_sector(lba, tmp).map_err(|_| BlockError::Io)?;
                out[..SECTOR_SIZE].copy_from_slice(tmp);
                Ok(())
            }
        }
    }

    fn write_sector(&self, lba: u64, data: &[u8]) -> Result<(), BlockError> {
        if self.read_only {
            return Err(BlockError::ReadOnly);
        }
        if data.len() < SECTOR_SIZE || self.sector_size != SECTOR_SIZE as u16 {
            return Err(BlockError::Unsupported);
        }
        if lba >= self.sectors {
            return Err(BlockError::OutOfRange);
        }
        match self.kind {
            DeviceKind::Ata { channel, drive } => {
                let ata = unsafe {
                    (*core::ptr::addr_of!(ATA_DISKS[ata_index(channel, drive)])).as_ref()
                }
                .ok_or(BlockError::NoDevice)?;
                if lba > u32::MAX as u64 {
                    return Err(BlockError::OutOfRange);
                }
                ata.write_sectors(lba as u32, 1, data)
                    .map_err(|_| BlockError::Io)
            }
            DeviceKind::Ahci { port } => {
                crate::ahci::write_port_sector(port as usize, lba, data)
                    .map_err(|_| BlockError::Io)
            }
            DeviceKind::Nvme => {
                let mut raw = alloc::vec![0u8; SECTOR_SIZE + 64];
                let tmp = aligned_sector(&mut raw).ok_or(BlockError::Io)?;
                tmp.copy_from_slice(&data[..SECTOR_SIZE]);
                crate::nvme::write_sector(lba, tmp).map_err(|_| BlockError::Io)
            }
        }
    }

    fn flush(&self) -> Result<(), BlockError> {
        match self.kind {
            DeviceKind::Ata { channel, drive } => {
                let ata = unsafe {
                    (*core::ptr::addr_of!(ATA_DISKS[ata_index(channel, drive)])).as_ref()
                }
                .ok_or(BlockError::NoDevice)?;
                ata.flush().map_err(|_| BlockError::Io)
            }
            DeviceKind::Ahci { .. } => Ok(()),
            DeviceKind::Nvme => crate::nvme::flush().map_err(|_| BlockError::Io),
        }
    }
}

fn add_device(kind: DeviceKind, sectors: u64, sector_size: u16, name: &str) -> Option<usize> {
    unsafe {
        if DEVICE_COUNT >= MAX_DEVICES || sectors == 0 {
            return None;
        }
        let idx = DEVICE_COUNT;
        let mut d = Device::empty();
        d.used = true;
        d.kind = kind;
        d.sectors = sectors;
        d.sector_size = sector_size;
        let n = name.len().min(d.name.len());
        d.name[..n].copy_from_slice(&name.as_bytes()[..n]);
        d.name_len = n as u8;
        DEVICES[idx] = d;
        DEVICE_COUNT += 1;
        Some(idx)
    }
}

fn name_ata(channel: u8, drive: u8, out: &mut [u8; 8]) -> &str {
    let s = if channel == 0 {
        if drive == 0 { "ata0m" } else { "ata0s" }
    } else if drive == 0 {
        "ata1m"
    } else {
        "ata1s"
    };
    let n = s.len();
    out[..n].copy_from_slice(s.as_bytes());
    core::str::from_utf8(&out[..n]).unwrap_or("?")
}

fn format_two<'a>(prefix: &str, n: usize, out: &'a mut [u8; 8]) -> &'a str {
    let mut p = 0usize;
    for &b in prefix.as_bytes() {
        if p < out.len() {
            out[p] = b;
            p += 1;
        }
    }
    if n >= 10 && p < out.len() {
        out[p] = b'0' + (n / 10) as u8 % 10;
        p += 1;
    }
    if p < out.len() {
        out[p] = b'0' + (n % 10) as u8;
        p += 1;
    }
    core::str::from_utf8(&out[..p]).unwrap_or("?")
}

/// Probe the ATA buses, enumerate AHCI/NVMe namespaces that were initialised
/// earlier, and scan each device for MBR partitions.  Idempotent and never
/// panics; a machine with no disks simply reports zero volumes.
pub fn init() -> bool {
    let _g = INIT_LOCK.lock();
    unsafe {
        if INITIALIZED {
            return DEVICE_COUNT > 0;
        }
        DEVICE_COUNT = 0;
        VOLUME_COUNT = 0;

        // Legacy IDE.  Each probe is bounded; an empty slave bus is normal.
        let mut ata_names = [[0u8; 8]; 4];
        for channel in 0..2u8 {
            for drive in 0..2u8 {
                if let Some(a) = Ata::probe(channel, drive) {
                    ATA_DISKS[ata_index(channel, drive)] = Some(a);
                    let ata = (*core::ptr::addr_of!(ATA_DISKS[ata_index(channel, drive)]))
                        .as_ref()
                        .unwrap();
                    let name = name_ata(channel, drive, &mut ata_names[ata_index(channel, drive)]);
                    add_device(
                        DeviceKind::Ata { channel, drive },
                        ata.sector_count() as u64,
                        SECTOR_SIZE as u16,
                        name,
                    );
                }
            }
        }

        // AHCI disks were brought up by ahci::init() before this layer runs.
        let mut name_buf = [0u8; 8];
        let ahci_count = crate::ahci::disk_count();
        for i in 0..ahci_count {
            if let Some((port, sectors, sector_size)) = crate::ahci::disk_at(i) {
                let name = format_two("ahci", i, &mut name_buf);
                add_device(
                    DeviceKind::Ahci { port },
                    sectors,
                    sector_size,
                    name,
                );
            }
        }

        if crate::nvme::sector_count() > 0 {
            let name = "nvme0";
            add_device(DeviceKind::Nvme, crate::nvme::sector_count(), crate::nvme::sector_size() as u16, name);
        }

        // Partition scan.  Devices with a plausible MBR expose one volume per
        // non-empty entry; everything else is one whole-disk volume.
        for di in 0..DEVICE_COUNT {
            let dev = DEVICES[di];
            let mut mbr = [0u8; SECTOR_SIZE];
            let mut any = false;
            if dev.read_sector(0, &mut mbr).is_ok() {
                let parts = decode_mbr(&mbr, dev.sectors);
                for p in parts.iter() {
                    if p.ty == 0 || p.sectors == 0 {
                        continue;
                    }
                    if p.start_lba >= dev.sectors || p.start_lba + p.sectors > dev.sectors {
                        continue;
                    }
                    any = true;
                    if VOLUME_COUNT < MAX_VOLUMES {
                        VOLUMES[VOLUME_COUNT] = Volume {
                            used: true,
                            dev: di as u8,
                            start_lba: p.start_lba,
                            sectors: p.sectors,
                            part: p.index,
                            ty: p.ty,
                        };
                        VOLUME_COUNT += 1;
                    }
                }
            }
            if !any && VOLUME_COUNT < MAX_VOLUMES {
                VOLUMES[VOLUME_COUNT] = Volume {
                    used: true,
                    dev: di as u8,
                    start_lba: 0,
                    sectors: dev.sectors,
                    part: 0,
                    ty: 0,
                };
                VOLUME_COUNT += 1;
            }
        }
        INITIALIZED = true;
        DEVICE_COUNT > 0
    }
}

/// Decode up to four primary MBR entries.  Returns zeroed entries when the
/// sector is not an MBR (a FAT boot sector also ends in 0x55AA, so the
/// partition table itself must contain a sane non-empty entry).
pub fn decode_mbr(sector: &[u8; SECTOR_SIZE], device_sectors: u64) -> [Partition; 4] {
    let mut out = [Partition::default(); 4];
    if sector[510] != 0x55 || sector[511] != 0xAA {
        return out;
    }
    for (i, slot) in out.iter_mut().enumerate() {
        let off = 446 + i * 16;
        let ty = sector[off + 4];
        let start = u32::from_le_bytes([
            sector[off + 8],
            sector[off + 9],
            sector[off + 10],
            sector[off + 11],
        ]) as u64;
        let sectors = u32::from_le_bytes([
            sector[off + 12],
            sector[off + 13],
            sector[off + 14],
            sector[off + 15],
        ]) as u64;
        // A boot-sector filesystem can have arbitrary code in this range.
        // Require an aligned, inside-the-disk extent and a nonzero type.
        if ty == 0
            || sectors == 0
            || start == 0
            || start >= device_sectors
            || start + sectors > device_sectors
        {
            continue;
        }
        *slot = Partition {
            index: (i + 1) as u8,
            bootable: sector[off] == 0x80,
            ty,
            start_lba: start,
            sectors,
        };
    }
    out
}

pub fn device_count() -> usize {
    unsafe { DEVICE_COUNT }
}

pub fn device(index: usize) -> Option<Device> {
    unsafe {
        if index < DEVICE_COUNT {
            Some(DEVICES[index])
        } else {
            None
        }
    }
}

pub fn volume_count() -> usize {
    unsafe { VOLUME_COUNT }
}

pub fn volume(index: usize) -> Option<Volume> {
    unsafe {
        if index < VOLUME_COUNT {
            Some(VOLUMES[index])
        } else {
            None
        }
    }
}

pub fn find_device(name: &str) -> Option<usize> {
    unsafe {
        for i in 0..DEVICE_COUNT {
            if DEVICES[i].name_str() == name {
                return Some(i);
            }
        }
    }
    None
}

/// Parse `dev`, `dev:N` (partition N) or `dev:0` (whole disk).  Without a
/// suffix the first partition carrying a recognised filesystem type wins;
/// failing that the first partition, and finally the whole disk.
pub fn source_volume(source: &str) -> Result<usize, BlockError> {
    let (name, part) = match source.rsplit_once(':') {
        Some((n, p)) => {
            let p = p.parse::<u8>().map_err(|_| BlockError::Unsupported)?;
            (n, Some(p))
        }
        None => (source, None),
    };
    let di = find_device(name).ok_or(BlockError::NoDevice)?;
    let mut first: Option<usize> = None;
    let mut fs_like: Option<usize> = None;
    let mut whole: Option<usize> = None;
    for vi in 0..volume_count() {
        let Some(v) = volume(vi) else { continue };
        if v.dev as usize != di {
            continue;
        }
        if let Some(want) = part {
            if v.part == want {
                return Ok(vi);
            }
            continue;
        }
        if v.part == 0 {
            if whole.is_none() {
                whole = Some(vi);
            }
            continue;
        }
        if first.is_none() {
            first = Some(vi);
        }
        if fs_like.is_none()
            && (v.ty == PART_TYPE_FERRUMFS || v.ty == PART_TYPE_FAT || v.ty == PART_TYPE_LINUX)
        {
            fs_like = Some(vi);
        }
    }
    if part.is_some() {
        return Err(BlockError::OutOfRange);
    }
    fs_like.or(first).or(whole).ok_or(BlockError::OutOfRange)
}

/// Read sectors from a volume-relative LBA.
pub fn read_sectors(
    volume_index: usize,
    lba: u64,
    count: u32,
    out: &mut [u8],
) -> Result<(), BlockError> {
    let v = volume(volume_index).ok_or(BlockError::NoDevice)?;
    if count == 0 {
        return Ok(());
    }
    let bytes = count as usize * SECTOR_SIZE;
    if out.len() < bytes {
        return Err(BlockError::Unsupported);
    }
    let end = lba.checked_add(count as u64).ok_or(BlockError::OutOfRange)?;
    if end > v.sectors {
        return Err(BlockError::OutOfRange);
    }
    let dev = device(v.dev as usize).ok_or(BlockError::NoDevice)?;
    let base = v.start_lba.checked_add(lba).ok_or(BlockError::OutOfRange)?;
    let mut pos = 0usize;
    for n in 0..count as u64 {
        dev.read_sector(base + n, &mut out[pos..pos + SECTOR_SIZE])?;
        pos += SECTOR_SIZE;
    }
    Ok(())
}

pub fn write_sectors(
    volume_index: usize,
    lba: u64,
    count: u32,
    data: &[u8],
) -> Result<(), BlockError> {
    let v = volume(volume_index).ok_or(BlockError::NoDevice)?;
    if count == 0 {
        return Ok(());
    }
    let bytes = count as usize * SECTOR_SIZE;
    if data.len() < bytes {
        return Err(BlockError::Unsupported);
    }
    let end = lba.checked_add(count as u64).ok_or(BlockError::OutOfRange)?;
    if end > v.sectors {
        return Err(BlockError::OutOfRange);
    }
    let dev = device(v.dev as usize).ok_or(BlockError::NoDevice)?;
    let base = v.start_lba.checked_add(lba).ok_or(BlockError::OutOfRange)?;
    let mut pos = 0usize;
    for n in 0..count as u64 {
        dev.write_sector(base + n, &data[pos..pos + SECTOR_SIZE])?;
        pos += SECTOR_SIZE;
    }
    Ok(())
}

pub fn flush(volume_index: usize) -> Result<(), BlockError> {
    let v = volume(volume_index).ok_or(BlockError::NoDevice)?;
    let dev = device(v.dev as usize).ok_or(BlockError::NoDevice)?;
    dev.flush()
}

/// One sector read at a byte offset, for filesystem headers that are not
/// sector aligned (ext2's superblock at byte 1024, for example).
pub fn read_bytes(
    volume_index: usize,
    byte_offset: u64,
    out: &mut [u8],
) -> Result<(), BlockError> {
    let mut pos = 0usize;
    while pos < out.len() {
        let off = byte_offset + pos as u64;
        let lba = off / SECTOR_SIZE as u64;
        let within = (off % SECTOR_SIZE as u64) as usize;
        let mut sector = [0u8; SECTOR_SIZE];
        read_sectors(volume_index, lba, 1, &mut sector)?;
        let n = (SECTOR_SIZE - within).min(out.len() - pos);
        out[pos..pos + n].copy_from_slice(&sector[within..within + n]);
        pos += n;
    }
    Ok(())
}

/// A mountable view of one volume.  Implements FerrumFS's 4096-byte block
/// trait and exposes the same 512-byte sector primitives to FAT32/ext2.
#[derive(Clone, Copy)]
pub struct VolumeDevice {
    pub volume: u8,
    pub read_only: bool,
}

impl VolumeDevice {
    pub fn new(volume: usize, read_only: bool) -> Option<Self> {
        if volume >= volume_count() {
            return None;
        }
        Some(VolumeDevice {
            volume: volume as u8,
            read_only,
        })
    }

    pub fn sector_count(&self) -> u64 {
        self.vol().sectors
    }

    pub fn sector_size(&self) -> usize {
        SECTOR_SIZE
    }

    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    pub fn read_sectors(&self, lba: u64, count: u32, out: &mut [u8]) -> Result<(), BlockError> {
        read_sectors(self.volume as usize, lba, count, out)
    }

    pub fn write_sectors(&self, lba: u64, count: u32, data: &[u8]) -> Result<(), BlockError> {
        if self.read_only {
            return Err(BlockError::ReadOnly);
        }
        write_sectors(self.volume as usize, lba, count, data)
    }

    pub fn read_bytes(&self, byte_offset: u64, out: &mut [u8]) -> Result<(), BlockError> {
        read_bytes(self.volume as usize, byte_offset, out)
    }

    pub fn flush(&self) -> Result<(), BlockError> {
        flush(self.volume as usize)
    }

    fn vol(&self) -> Volume {
        volume(self.volume as usize).unwrap_or(Volume::empty())
    }
}

impl BlockDevice for VolumeDevice {
    fn block_count(&mut self) -> u64 {
        self.vol().sectors / 8
    }

    fn read_block(&mut self, lba: u64, buf: &mut [u8; BLOCK_SIZE]) -> Result<(), FsBlockError> {
        if lba >= self.vol().sectors / 8 {
            return Err(FsBlockError::OutOfRange);
        }
        let base = lba * 8;
        self.read_sectors(base, 8, &mut buf[..])
            .map_err(|e| match e {
                BlockError::OutOfRange => FsBlockError::OutOfRange,
                _ => FsBlockError::Io,
            })
    }

    fn write_block(&mut self, lba: u64, buf: &[u8; BLOCK_SIZE]) -> Result<(), FsBlockError> {
        if self.read_only {
            return Err(FsBlockError::Io);
        }
        if lba >= self.vol().sectors / 8 {
            return Err(FsBlockError::OutOfRange);
        }
        let base = lba * 8;
        self.write_sectors(base, 8, &buf[..]).map_err(|e| match e {
            BlockError::OutOfRange => FsBlockError::OutOfRange,
            _ => FsBlockError::Io,
        })
    }

    fn flush(&mut self) -> Result<(), FsBlockError> {
        VolumeDevice::flush(self).map_err(|_| FsBlockError::Io)
    }
}
