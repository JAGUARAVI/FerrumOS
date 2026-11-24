//! Block-device layer shared by ATA PIO, AHCI/SATA and NVMe.
//!
//! The layer exposes a polled logical-sector view (`read_sectors`,
//! `write_sectors`, `flush`) plus MBR/GPT partition scanning.  Filesystems
//! never talk to a controller directly: they hold a [`VolumeDevice`], which
//! pins one partition (or a whole unpartitioned disk) and carries the
//! read-only flag selected at mount time.
//!
//! ATA exposes four legacy IDE positions (primary/secondary x master/slave).
//! AHCI exposes every port whose `PxSSTS.DET` reported a device; NVMe exposes
//! namespace 1.  All LBAs — partitions, FAT BPB sectors and FFS2 blocks — are
//! counted in the device's logical sectors.  512-byte and 4096-byte logical
//! sectors are supported; FerrumFS1 is 512-byte-only and is refused on 4Kn
//! volumes rather than being misaddressed.

use crate::ata::{Ata, SECTOR_SIZE};

/// Largest logical sector accepted by the block layer and filesystem drivers.
pub const MAX_SECTOR_SIZE: usize = 4096;

/// Yield the CPU while polling a device.
///
/// Under QEMU TCG a tight PIO/MMIO poll can starve the main-loop bottom half
/// that completes block AIO, which shows up as BSY/PxCI/used-ring "hangs" for
/// tens of seconds even though the host file is cached.  With interrupts on,
/// every 256th poll executes `hlt` so the timer/device work can run; the first
/// 255 iterations stay in `pause` so a device that completes quickly pays no
/// timer-tick latency.  With interrupts off (early boot) `hlt` would never
/// wake, so keep the architectural pause.
#[inline]
pub fn poll_yield() {
    if crate::cpu::interrupts_enabled() {
        static POLL_HITS: core::sync::atomic::AtomicU32 =
            core::sync::atomic::AtomicU32::new(0);
        let n = POLL_HITS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        if n & 0xff == 0xff {
            unsafe { crate::cpu::halt() };
            return;
        }
    }
    unsafe { crate::cpu::pause() };
}

/// Completion deadline shared by the polled storage drivers.
///
/// The PIT tick is the primary clock: it is driven by the timer IRQ and does
/// not depend on the TSC calibration.  Under QEMU TCG that calibration has
/// been observed at 6..87 GHz for a host TSC below 4 GHz, which stretches a
/// multi-second device timeout into minutes and makes a recoverable error look
/// like a kernel hang.  A TSC fallback is still needed for waits that run with
/// interrupts masked, but its frequency is clamped to a plausible x86_64
/// range so a bad calibration can only make the bound slightly early/late,
/// never tens of times too long.
///
/// This is a safety net, not the primary error path: a driver that hits it
/// must still report the device state and recover/reset rather than quietly
/// retrying forever.
pub struct Deadline {
    start_ms: u64,
    start_tsc: u64,
    limit_ms: u64,
    spins: u32,
}

impl Deadline {
    pub fn new(limit_ms: u64) -> Self {
        Deadline {
            start_ms: crate::pit::uptime_ms(),
            start_tsc: crate::pit::tsc(),
            limit_ms,
            spins: 0,
        }
    }

    #[inline]
    pub fn limit_ms(&self) -> u64 {
        self.limit_ms
    }

    /// True once `limit_ms` has elapsed.  Bounded even if neither clock
    /// advances (a driver called before the PIT is alive).
    pub fn expired(&mut self) -> bool {
        self.spins = self.spins.wrapping_add(1);
        // No legitimate single polled transfer needs this many iterations;
        // a 300 MiB ATA read is ~600k one-sector commands.  The cap only
        // matters when both clocks are frozen (early boot, IF=0).
        if self.spins >= 2_000_000_000 {
            return true;
        }
        if crate::pit::uptime_ms().wrapping_sub(self.start_ms) >= self.limit_ms {
            return true;
        }
        let hz = crate::pit::tsc_hz();
        // A calibrated TSC below 100 MHz is implausible on x86_64; a value
        // above 4 GHz under TCG is a calibration artifact, not a faster
        // clock.  Clamping keeps the fallback within a small factor of the
        // intended wall-clock bound.
        let hz = if hz == 0 {
            1_000_000_000
        } else {
            hz.clamp(100_000_000, 4_000_000_000)
        };
        let per_ms = (hz / 1000).max(1);
        crate::pit::tsc()
            .wrapping_sub(self.start_tsc)
            / per_ms
            >= self.limit_ms
    }
}

#[inline]
pub fn valid_sector_size(size: usize) -> bool {
    size == 512 || size == MAX_SECTOR_SIZE
}

// ---------------------------------------------------------------------------
// Bounded 4 KiB read-back cache
//
// FFS1/FAT32 metadata lives in 4 KiB blocks that are re-read for every file
// page: the FS layer has no block cache, so an 8 MiB sequential read through
// the 512-byte native read path was measured generating ~300 MiB of ATA PIO
// traffic (QMP blockstats) because the inode/indirect blocks were fetched once
// per 512-byte call.  This cache is deliberately small, direct-mapped and
// write-invalidated; it complements (it does not replace) the VFS page cache.
// Only whole 4 KiB extents are cached, so 4Kn and 512-byte devices share the
// same entry size.
// ---------------------------------------------------------------------------

const BC_ENTRIES: usize = 512;
const BC_BYTES: usize = 4096;

#[derive(Clone, Copy)]
struct CacheEntry {
    /// 0 = invalid; otherwise the device tag.
    tag: u32,
    lba: u64,
    count: u32,
    /// Owned 4 KiB page; retained across invalidations for reuse.
    pa: u64,
}

impl CacheEntry {
    const fn empty() -> Self {
        CacheEntry {
            tag: 0,
            lba: 0,
            count: 0,
            pa: 0,
        }
    }
}

static BC_LOCK: IrqSpinLock = IrqSpinLock::new();
static mut BC_TABLE: [CacheEntry; BC_ENTRIES] = [CacheEntry::empty(); BC_ENTRIES];

fn cache_tag(kind: DeviceKind) -> u32 {
    // 0 is reserved for "invalid entry"; every live device gets a non-zero tag.
    match kind {
        DeviceKind::Ata { channel, drive } => 1 + channel as u32 * 2 + drive as u32,
        DeviceKind::Ahci { port } => 0x10 + port as u32,
        DeviceKind::Nvme => 0x20,
        DeviceKind::VirtioBlk { index } => 0x30 + index as u32,
        DeviceKind::Usb { index } => 0x40 + index as u32,
    }
}

#[inline]
fn cache_slot(tag: u32, lba: u64) -> usize {
    let h = lba
        .wrapping_mul(0x9E37_79B9_7F4A_7C15)
        ^ (tag as u64).wrapping_mul(0xD6E8_FEB8_6659_FD93);
    (h as usize) & (BC_ENTRIES - 1)
}

/// Copy a cached 4 KiB extent if present.  Holds the IRQ-safe lock across the
/// copy so an invalidation cannot free the page mid-copy.
unsafe fn cache_copy(tag: u32, lba: u64, count: u32, out: &mut [u8]) -> bool {
    let _g = BC_LOCK.lock();
    let e = &BC_TABLE[cache_slot(tag, lba)];
    if e.tag != tag || e.lba != lba || e.count != count || e.pa == 0 {
        return false;
    }
    let src = crate::vmm::phys_to_virt(e.pa) as *const u8;
    core::ptr::copy_nonoverlapping(src, out.as_mut_ptr(), BC_BYTES);
    true
}

unsafe fn cache_store(tag: u32, lba: u64, count: u32, data: &[u8]) {
    if data.len() != BC_BYTES {
        return;
    }
    // Allocate outside the IRQ-safe lock: PMM has its own lock, and a
    // collision may reuse the slot's existing page instead.
    let fresh = crate::pmm::alloc_zeroed_page();
    let mut spare = fresh;
    {
        let _g = BC_LOCK.lock();
        let e = &mut BC_TABLE[cache_slot(tag, lba)];
        let dst = if e.pa != 0 {
            e.pa
        } else if let Some(pa) = fresh {
            e.pa = pa;
            spare = None;
            pa
        } else {
            0
        };
        if dst != 0 {
            let vdst = crate::vmm::phys_to_virt(dst) as *mut u8;
            core::ptr::copy_nonoverlapping(data.as_ptr(), vdst, BC_BYTES);
            e.tag = tag;
            e.lba = lba;
            e.count = count;
        }
    }
    if let Some(pa) = spare {
        crate::pmm::free_page(pa);
    }
}

/// Drop every cached extent for one device.  Called before and after writes so
/// a read cannot serve pre-write bytes; entries keep their pages for reuse.
unsafe fn cache_invalidate(tag: u32) {
    let _g = BC_LOCK.lock();
    for e in BC_TABLE.iter_mut() {
        if e.tag == tag {
            e.tag = 0;
        }
    }
}

/// Drop the whole cache (device (re)registration, USB hotplug).
pub fn cache_clear() {
    let _g = BC_LOCK.lock();
    unsafe {
        for e in BC_TABLE.iter_mut() {
            e.tag = 0;
        }
    }
}

use crate::ferrumfs::{BlockDevice, BlockError as FsBlockError, BLOCK_SIZE};
use crate::sync::IrqSpinLock;
use crate::kprintln;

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
    /// virtio-blk modern PCI function, index in `virtio_blk::DEVICES`.
    VirtioBlk { index: u8 },
    /// USB mass storage (BOT) slot in `usb::STORAGE`.
    Usb { index: u8 },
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
fn aligned_sector(raw: &mut [u8], len: usize) -> Option<&mut [u8]> {
    let base = raw.as_mut_ptr() as usize;
    let off = (64 - (base & 63)) & 63;
    if off + len > raw.len() {
        return None;
    }
    unsafe { Some(core::slice::from_raw_parts_mut(raw.as_mut_ptr().add(off), len)) }
}

fn map_usb_error(e: crate::usb::StorageError) -> BlockError {
    match e {
        crate::usb::StorageError::NoDevice => BlockError::NoDevice,
        crate::usb::StorageError::OutOfRange => BlockError::OutOfRange,
        crate::usb::StorageError::Unsupported => BlockError::Unsupported,
        crate::usb::StorageError::ReadOnly => BlockError::ReadOnly,
        crate::usb::StorageError::Io => BlockError::Io,
    }
}

fn map_virtio_blk_error(e: crate::virtio_blk::Error) -> BlockError {
    match e {
        crate::virtio_blk::Error::NoDevice => BlockError::NoDevice,
        crate::virtio_blk::Error::OutOfRange => BlockError::OutOfRange,
        crate::virtio_blk::Error::ReadOnly => BlockError::ReadOnly,
        crate::virtio_blk::Error::Unsupported => BlockError::Unsupported,
        crate::virtio_blk::Error::Io => BlockError::Io,
    }
}

#[inline]
fn ata_index(channel: u8, drive: u8) -> usize {
    channel as usize * 2 + drive as usize
}

impl Device {
    fn read_sector(&self, lba: u64, out: &mut [u8]) -> Result<(), BlockError> {
        let ss = self.sector_size as usize;
        if !valid_sector_size(ss) || out.len() < ss {
            return Err(BlockError::Unsupported);
        }
        if lba >= self.sectors {
            return Err(BlockError::OutOfRange);
        }
        match self.kind {
            DeviceKind::Ata { channel, drive } => {
                // ATA PIO as implemented here is a 512-byte-LBA transport.
                if ss != SECTOR_SIZE {
                    return Err(BlockError::Unsupported);
                }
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
                // NVMe logical blocks can exceed 512 bytes; the namespace
                // geometry selected at init determines the one-block transfer.
                let mut raw = alloc::vec![0u8; ss + 64];
                let tmp = aligned_sector(&mut raw, ss).ok_or(BlockError::Io)?;
                crate::nvme::read_sector(lba, tmp).map_err(|_| BlockError::Io)?;
                out[..ss].copy_from_slice(tmp);
                Ok(())
            }
            DeviceKind::VirtioBlk { index } => {
                crate::virtio_blk::read(index as usize, lba, 1, &mut out[..ss])
                    .map_err(map_virtio_blk_error)
            }
            DeviceKind::Usb { index } => {
                if ss != SECTOR_SIZE {
                    return Err(BlockError::Unsupported);
                }
                crate::usb::storage_read(index as usize, lba, 1, out)
                    .map_err(map_usb_error)
            }
        }
    }

    /// Read a range of 512-byte sectors.  USB storage submits one bounded SCSI
    /// command per up-to-64-KiB burst; the other controllers keep their
    /// per-sector primitive (ATA PIO already batches internally).
    fn read_extent(&self, lba: u64, count: u32, out: &mut [u8]) -> Result<(), BlockError> {
        if count == 0 {
            return Ok(());
        }
        let ss = self.sector_size as usize;
        if !valid_sector_size(ss) {
            return Err(BlockError::Unsupported);
        }
        let bytes = count as usize * ss;
        if out.len() < bytes {
            return Err(BlockError::Unsupported);
        }
        let end = lba.checked_add(count as u64).ok_or(BlockError::OutOfRange)?;
        if end > self.sectors {
            return Err(BlockError::OutOfRange);
        }
        let tag = cache_tag(self.kind);
        let cacheable = bytes == BC_BYTES && !matches!(self.kind, DeviceKind::Usb { .. });
        if cacheable && unsafe { cache_copy(tag, lba, count, &mut out[..bytes]) } {
            return Ok(());
        }
        let result = match self.kind {
            DeviceKind::Usb { index } if ss == SECTOR_SIZE => {
                crate::usb::storage_read(index as usize, lba, count, &mut out[..bytes])
                    .map_err(map_usb_error)
            }
            DeviceKind::Ata { channel, drive } if ss == SECTOR_SIZE => {
                // One ATA command for a whole FFS2 block (8 sectors) instead
                // of eight single-sector commands.  The old loop multiplied
                // the command count (and the chance of a stuck PIO handshake)
                // by the sector size of every filesystem read.
                if lba > u32::MAX as u64 {
                    return Err(BlockError::OutOfRange);
                }
                let ata = unsafe {
                    (*core::ptr::addr_of!(ATA_DISKS[ata_index(channel, drive)])).as_ref()
                }
                .ok_or(BlockError::NoDevice)?;
                ata.read_sectors(lba as u32, count as usize, &mut out[..bytes])
                    .map_err(|_| BlockError::Io)
            }
            DeviceKind::Ahci { port } if bytes <= crate::vmm::PAGE_SIZE as usize => {
                crate::ahci::read_port_sectors(port as usize, lba, count as usize, &mut out[..bytes])
                    .map_err(|_| BlockError::Io)
            }
            DeviceKind::VirtioBlk { index } => {
                // One virtio request chain per driver-sized chunk (64 KiB), not
                // one request per 512-byte sector.
                crate::virtio_blk::read(index as usize, lba, count, &mut out[..bytes])
                    .map_err(map_virtio_blk_error)
            }
            _ => {
                let mut pos = 0usize;
                let mut n = 0u64;
                while n < count as u64 {
                    self.read_sector(lba + n, &mut out[pos..pos + ss])?;
                    pos += ss;
                    n += 1;
                }
                Ok(())
            }
        };
        if result.is_ok() && cacheable {
            unsafe { cache_store(tag, lba, count, &out[..bytes]) };
        }
        result
    }

    /// Write a range of 512-byte sectors (see [`Device::read_extent`]).
    fn write_extent(&self, lba: u64, count: u32, data: &[u8]) -> Result<(), BlockError> {
        if count == 0 {
            return Ok(());
        }
        if self.read_only {
            return Err(BlockError::ReadOnly);
        }
        let ss = self.sector_size as usize;
        if !valid_sector_size(ss) {
            return Err(BlockError::Unsupported);
        }
        let bytes = count as usize * ss;
        if data.len() < bytes {
            return Err(BlockError::Unsupported);
        }
        let end = lba.checked_add(count as u64).ok_or(BlockError::OutOfRange)?;
        if end > self.sectors {
            return Err(BlockError::OutOfRange);
        }
        let tag = cache_tag(self.kind);
        unsafe { cache_invalidate(tag) };
        let result = match self.kind {
            DeviceKind::Usb { index } if ss == SECTOR_SIZE => {
                crate::usb::storage_write(index as usize, lba, count, &data[..bytes])
                    .map_err(map_usb_error)
            }
            DeviceKind::Ata { channel, drive } if ss == SECTOR_SIZE => {
                if lba > u32::MAX as u64 {
                    return Err(BlockError::OutOfRange);
                }
                let ata = unsafe {
                    (*core::ptr::addr_of!(ATA_DISKS[ata_index(channel, drive)])).as_ref()
                }
                .ok_or(BlockError::NoDevice)?;
                ata.write_sectors(lba as u32, count as usize, &data[..bytes])
                    .map_err(|_| BlockError::Io)
            }
            DeviceKind::Ahci { port } if bytes <= crate::vmm::PAGE_SIZE as usize => {
                crate::ahci::write_port_sectors(port as usize, lba, count as usize, &data[..bytes])
                    .map_err(|_| BlockError::Io)
            }
            DeviceKind::VirtioBlk { index } => {
                crate::virtio_blk::write(index as usize, lba, count, &data[..bytes])
                    .map_err(map_virtio_blk_error)
            }
            _ => {
                let mut pos = 0usize;
                let mut n = 0u64;
                while n < count as u64 {
                    self.write_sector(lba + n, &data[pos..pos + ss])?;
                    pos += ss;
                    n += 1;
                }
                Ok(())
            }
        };
        if result.is_ok() {
            unsafe { cache_invalidate(tag) };
        }
        result
    }

    fn write_sector(&self, lba: u64, data: &[u8]) -> Result<(), BlockError> {
        if self.read_only {
            return Err(BlockError::ReadOnly);
        }
        let ss = self.sector_size as usize;
        if data.len() < ss || !valid_sector_size(ss) {
            return Err(BlockError::Unsupported);
        }
        if lba >= self.sectors {
            return Err(BlockError::OutOfRange);
        }
        let tag = cache_tag(self.kind);
        unsafe { cache_invalidate(tag) };
        let result = match self.kind {
            DeviceKind::Ata { channel, drive } => {
                if ss != SECTOR_SIZE {
                    return Err(BlockError::Unsupported);
                }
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
                let mut raw = alloc::vec![0u8; ss + 64];
                let tmp = aligned_sector(&mut raw, ss).ok_or(BlockError::Io)?;
                tmp.copy_from_slice(&data[..ss]);
                crate::nvme::write_sector(lba, tmp).map_err(|_| BlockError::Io)
            }
            DeviceKind::VirtioBlk { index } => {
                crate::virtio_blk::write(index as usize, lba, 1, &data[..ss])
                    .map_err(map_virtio_blk_error)
            }
            DeviceKind::Usb { index } => {
                if ss != SECTOR_SIZE {
                    return Err(BlockError::Unsupported);
                }
                crate::usb::storage_write(index as usize, lba, 1, data)
                    .map_err(map_usb_error)
            }
        };
        if result.is_ok() {
            unsafe { cache_invalidate(tag) };
        }
        result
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
            DeviceKind::VirtioBlk { index } => {
                crate::virtio_blk::flush(index as usize).map_err(map_virtio_blk_error)
            }
            DeviceKind::Usb { index } => crate::usb::storage_flush(index as usize)
                .map_err(map_usb_error),
        }
    }
}

fn add_device(kind: DeviceKind, sectors: u64, sector_size: u16, name: &str) -> Option<usize> {
    unsafe {
        if sectors == 0 {
            return None;
        }
        let mut idx = None;
        for i in 0..DEVICE_COUNT {
            if !DEVICES[i].used {
                idx = Some(i);
                break;
            }
        }
        let idx = match idx {
            Some(i) => i,
            None => {
                if DEVICE_COUNT >= MAX_DEVICES {
                    return None;
                }
                let i = DEVICE_COUNT;
                DEVICE_COUNT += 1;
                i
            }
        };
        let mut d = Device::empty();
        d.used = true;
        d.kind = kind;
        d.sectors = sectors;
        d.sector_size = sector_size;
        let n = name.len().min(d.name.len());
        d.name[..n].copy_from_slice(&name.as_bytes()[..n]);
        d.name_len = n as u8;
        DEVICES[idx] = d;
        // A new device at a reused slot/tag must not inherit cached blocks
        // from the previous one (USB remove/re-add is the live case).
        cache_clear();
        Some(idx)
    }
}

fn push_volume(v: Volume) -> Option<usize> {
    unsafe {
        if !v.used || v.sectors == 0 {
            return None;
        }
        let mut idx = None;
        for i in 0..VOLUME_COUNT {
            if !VOLUMES[i].used {
                idx = Some(i);
                break;
            }
        }
        let idx = match idx {
            Some(i) => i,
            None => {
                if VOLUME_COUNT >= MAX_VOLUMES {
                    return None;
                }
                let i = VOLUME_COUNT;
                VOLUME_COUNT += 1;
                i
            }
        };
        VOLUMES[idx] = v;
        Some(idx)
    }
}

/// Scan one device for MBR/GPT partitions.  Shared by boot and USB hotplug.
fn scan_device(di: usize) {
    unsafe {
        if di >= DEVICE_COUNT || !DEVICES[di].used {
            return;
        }
        let dev = DEVICES[di];
        let ss = dev.sector_size as usize;
        if !valid_sector_size(ss) {
            return;
        }
        let mut mbr = [0u8; MAX_SECTOR_SIZE];
        let mut any = false;
        let mut is_gpt = false;
        let mut read_ok = false;
        if dev.read_sector(0, &mut mbr[..ss]).is_ok() {
            read_ok = true;
            is_gpt = has_protective_mbr(&mbr[..ss]);
            if is_gpt {
                let mut parts = [Partition::default(); MAX_VOLUMES];
                let n = decode_gpt(&dev, &mut parts);
                for p in parts[..n].iter() {
                    any = true;
                    let _ = push_volume(Volume {
                        used: true,
                        dev: di as u8,
                        start_lba: p.start_lba,
                        sectors: p.sectors,
                        part: p.index,
                        ty: p.ty,
                    });
                }
                // Never fall through to the whole disk when the disk claims
                // GPT: that would expose the backup header or an unrelated
                // region as a filesystem.
            } else {
                let parts = decode_mbr(&mbr[..ss], dev.sectors);
                for p in parts.iter() {
                    if p.ty == 0 || p.sectors == 0 {
                        continue;
                    }
                    if p.start_lba >= dev.sectors || p.start_lba + p.sectors > dev.sectors {
                        continue;
                    }
                    any = true;
                    let _ = push_volume(Volume {
                        used: true,
                        dev: di as u8,
                        start_lba: p.start_lba,
                        sectors: p.sectors,
                        part: p.index,
                        ty: p.ty,
                    });
                }
            }
        }
        if !any && !is_gpt && read_ok {
            let _ = push_volume(Volume {
                used: true,
                dev: di as u8,
                start_lba: 0,
                sectors: dev.sectors,
                part: 0,
                ty: 0,
            });
        }
    }
}

/// Register a USB BOT device after a hotplug probe.  Returns the block device
/// index.  Only valid after `block::init` has run.
pub fn is_initialized() -> bool {
    unsafe { INITIALIZED }
}

pub fn add_usb_storage(index: usize, sectors: u64, sector_size: u16) -> Option<usize> {
    let _g = INIT_LOCK.lock();
    unsafe {
        if !INITIALIZED || sector_size != SECTOR_SIZE as u16 {
            return None;
        }
        for i in 0..DEVICE_COUNT {
            if DEVICES[i].used && DEVICES[i].kind == (DeviceKind::Usb { index: index as u8 }) {
                return Some(i);
            }
        }
        let mut nb = [0u8; 8];
        let name = format_two("usb", index, &mut nb);
        let di = add_device(
            DeviceKind::Usb { index: index as u8 },
            sectors,
            sector_size,
            name,
        )?;
        scan_device(di);
        Some(di)
    }
}

/// Remove a USB block device and its volumes.  The caller must have checked
/// that no VFS mount references it.
pub fn remove_usb(di: usize) {
    let _g = INIT_LOCK.lock();
    unsafe {
        if di >= DEVICE_COUNT || !DEVICES[di].used {
            return;
        }
        DEVICES[di].used = false;
        for i in 0..VOLUME_COUNT {
            if VOLUMES[i].used && VOLUMES[i].dev as usize == di {
                VOLUMES[i].used = false;
            }
        }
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

        // Probe modern virtio-blk PCI functions before enumerating the block
        // devices.  The driver owns its DMA/queues; registration goes through
        // the normal `add_device` path below.
        crate::virtio_blk::init();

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

        // virtio-blk devices always register as `vdN`; the index is the PCI
        // probe slot so removal/recovery never renumbers an open volume.
        for i in 0..crate::virtio_blk::MAX_DEVICES {
            if let Some((sectors, sector_size, read_only)) = crate::virtio_blk::info(i) {
                let name = format_two("vd", i, &mut name_buf);
                if let Some(di) = add_device(
                    DeviceKind::VirtioBlk { index: i as u8 },
                    sectors,
                    sector_size,
                    name,
                ) {
                    DEVICES[di].read_only = read_only;
                }
            }
        }

        // USB mass storage was probed by usb::init() earlier in boot.  Slots
        // with a rejected device (4Kn, non-direct-access) are holes and are
        // skipped; the slot index is the stable `usbN` identity.
        for i in 0..crate::usb::storage_slots() {
            if let Some(info) = crate::usb::storage_info(i) {
                if info.sector_size != SECTOR_SIZE as u32 {
                    kprintln!(
                        "  blk: usb{} sector size {} is unsupported, skipped",
                        i,
                        info.sector_size
                    );
                    continue;
                }
                let name = format_two("usb", i, &mut name_buf);
                if let Some(di) = add_device(
                    DeviceKind::Usb { index: i as u8 },
                    info.sectors,
                    info.sector_size as u16,
                    name,
                ) {
                    crate::usb::set_block_dev(i, di as u8);
                }
            }
        }

        // Partition scan.  A protective MBR plus a valid GPT exposes the GPT
        // entries; a plain MBR exposes up to four primaries; everything else
        // is one whole-disk volume.
        for di in 0..DEVICE_COUNT {
            if DEVICES[di].used {
                scan_device(di);
            }
        }
        INITIALIZED = true;
        (0..DEVICE_COUNT).any(|i| DEVICES[i].used)
    }
}

/// Decode up to four primary MBR entries.  Returns zeroed entries when the
/// sector is not an MBR (a FAT boot sector also ends in 0x55AA, so the
/// partition table itself must contain a sane non-empty entry).
pub fn decode_mbr(sector: &[u8], device_sectors: u64) -> [Partition; 4] {
    let mut out = [Partition::default(); 4];
    if sector.len() < 512 || sector[510] != 0x55 || sector[511] != 0xAA {
        return out;
    }
    for (i, slot) in out.iter_mut().enumerate() {
        let off = 446 + i * 16;
        let ty = sector[off + 4];
        // 0xEE is the GPT protective entry, not a real filesystem partition.
        if ty == 0xEE {
            continue;
        }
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

// ---------------------------------------------------------------------------
// GPT (GUID Partition Table)
// ---------------------------------------------------------------------------

/// FerrumOS data partition type GUID, stored in on-disk GPT byte order:
/// canonical `f31e2d3c-4b5a-6978-8a9b-acbdcedfe099`.
pub const GPT_TYPE_FERRUM: [u8; 16] = [
    0xf3, 0x1e, 0x2d, 0x3c, 0x4b, 0x5a, 0x69, 0x78, 0x8a, 0x9b, 0xac, 0xbd, 0xce, 0xdf, 0xe0, 0x99,
];
const GPT_TYPE_ESP: [u8; 16] = [
    0x28, 0x73, 0x2a, 0xc1, 0x1f, 0xf8, 0xd2, 0x11, 0xba, 0x4b, 0x00, 0xa0, 0xc9, 0x3e, 0xc9, 0x3b,
];
const GPT_TYPE_MS_BASIC: [u8; 16] = [
    0xa2, 0xa0, 0xd0, 0xeb, 0xe5, 0xb9, 0x33, 0x44, 0x87, 0xc0, 0x68, 0xb6, 0xb7, 0x26, 0x99, 0xc7,
];
const GPT_TYPE_LINUX: [u8; 16] = [
    0xaf, 0x3d, 0xc6, 0x0f, 0x83, 0x84, 0x72, 0x47, 0x8e, 0x79, 0x3d, 0x69, 0xd8, 0x47, 0x7d, 0xe4,
];

/// GPT type GUIDs are mapped to the MBR type byte used by `source_volume`,
/// so `ata1m:1` and auto-selection keep the same rules.  Unknown types use
/// 0xF1: reachable by explicit `dev:N`, not preferred for auto-mount.
fn gpt_type_to_mbr(ty: &[u8; 16]) -> u8 {
    if *ty == GPT_TYPE_ESP {
        PART_TYPE_FAT
    } else if *ty == GPT_TYPE_MS_BASIC || *ty == GPT_TYPE_LINUX {
        PART_TYPE_LINUX
    } else if *ty == GPT_TYPE_FERRUM {
        PART_TYPE_FERRUMFS
    } else {
        0xF1
    }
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
        b[o], b[o + 1], b[o + 2], b[o + 3], b[o + 4], b[o + 5], b[o + 6], b[o + 7],
    ])
}

/// Incremental IEEE CRC32 (the polynomial used by GPT, not FFS2's CRC32C).
fn crc32_update(mut crc: u32, data: &[u8]) -> u32 {
    for &byte in data {
        crc ^= byte as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    crc
}

fn crc32(data: &[u8]) -> u32 {
    !crc32_update(0xffff_ffff, data)
}

fn has_protective_mbr(sector: &[u8]) -> bool {
    if sector.len() < 512 || sector[510] != 0x55 || sector[511] != 0xAA {
        return false;
    }
    (0..4).any(|i| sector[446 + i * 16 + 4] == 0xEE)
}

/// Read and validate a primary GPT, appending usable partitions to `out`.
/// Returns the number written.  CRC errors, entry layouts that do not divide
/// the logical sector, truncated tables and out-of-range LBAs yield zero
/// partitions; the caller must then avoid exposing the protective MBR as a
/// whole-disk filesystem.  All LBA fields are device logical sectors.
struct GptHeader {
    entries_lba: u64,
    entry_count: usize,
    entry_size: usize,
    entries_crc: u32,
}

/// Validate one GPT header (primary at LBA 1 or the backup at the last LBA).
/// The header CRC covers the first `header_size` bytes with the CRC field
/// zeroed, and `my_lba` must match the LBA it was read from.
fn parse_gpt_header(dev: &Device, lba: u64) -> Option<GptHeader> {
    let ss = dev.sector_size as usize;
    if !valid_sector_size(ss) {
        return None;
    }
    let mut hdr = [0u8; MAX_SECTOR_SIZE];
    if dev.read_sector(lba, &mut hdr[..ss]).is_err() || &hdr[0..8] != b"EFI PART" {
        return None;
    }
    let header_size = le32(&hdr, 12) as usize;
    if header_size < 92 || header_size > ss {
        return None;
    }
    let stored_hdr_crc = le32(&hdr, 16);
    let mut crc_hdr = [0u8; MAX_SECTOR_SIZE];
    crc_hdr[..header_size].copy_from_slice(&hdr[..header_size]);
    crc_hdr[16..20].fill(0);
    if crc32(&crc_hdr[..header_size]) != stored_hdr_crc {
        return None;
    }
    if le64(&hdr, 24) != lba {
        return None;
    }
    let alternate = le64(&hdr, 32);
    if alternate == 0 || alternate >= dev.sectors {
        return None;
    }
    let entries_lba = le64(&hdr, 72);
    let entry_count = le32(&hdr, 80) as usize;
    let entry_size = le32(&hdr, 84) as usize;
    let entries_crc = le32(&hdr, 88);
    // Accept the standard 128-byte entries and the other sector divisors;
    // reject layouts that would make one entry span logical sectors.
    if entry_count == 0
        || entry_count > 128
        || entry_size < 128
        || entry_size > ss
        || entry_size % 8 != 0
        || ss % entry_size != 0
    {
        return None;
    }
    Some(GptHeader {
        entries_lba,
        entry_count,
        entry_size,
        entries_crc,
    })
}

/// CRC and parse one entry array.  `None` means the table is unreadable or
/// corrupt; `Some(0)` is a valid table with no used entries.
fn parse_gpt_entries(dev: &Device, h: &GptHeader, out: &mut [Partition]) -> Option<usize> {
    let ss = dev.sector_size as usize;
    if !valid_sector_size(ss) {
        return None;
    }
    let bytes = h.entry_count * h.entry_size;
    let sectors = (bytes + ss - 1) / ss;
    if h.entries_lba == 0
        || h.entries_lba
            .checked_add(sectors as u64)
            .map_or(true, |end| end > dev.sectors)
    {
        return None;
    }

    // CRC the whole entry array without allocating it.
    let mut crc = 0xffff_ffffu32;
    let mut left = bytes;
    let mut sec = [0u8; MAX_SECTOR_SIZE];
    for i in 0..sectors {
        if dev
            .read_sector(h.entries_lba + i as u64, &mut sec[..ss])
            .is_err()
        {
            return None;
        }
        let take = left.min(ss);
        crc = crc32_update(crc, &sec[..take]);
        left -= take;
    }
    if !crc != h.entries_crc {
        return None;
    }

    let mut n = 0usize;
    for i in 0..h.entry_count {
        if n >= out.len() {
            break;
        }
        let off = (i * h.entry_size) % ss;
        let lba = h.entries_lba + ((i * h.entry_size) / ss) as u64;
        if dev.read_sector(lba, &mut sec[..ss]).is_err() {
            continue;
        }
        let e = &sec[off..off + h.entry_size];
        let mut ty = [0u8; 16];
        ty.copy_from_slice(&e[0..16]);
        if ty == [0u8; 16] {
            continue;
        }
        let first = le64(e, 32);
        let last = le64(e, 40);
        if last < first {
            continue;
        }
        let count = last - first + 1;
        if first == 0
            || first >= dev.sectors
            || first.checked_add(count).map_or(true, |end| end > dev.sectors)
        {
            continue;
        }
        out[n] = Partition {
            index: (i + 1) as u8,
            bootable: false,
            ty: gpt_type_to_mbr(&ty),
            start_lba: first,
            sectors: count,
        };
        n += 1;
    }
    Some(n)
}

/// Read and validate a GPT, falling back to the backup header/table at the
/// last LBA when the primary is torn or corrupt.  Returns the number of
/// usable partitions written to `out`.
pub fn decode_gpt(dev: &Device, out: &mut [Partition]) -> usize {
    if let Some(h) = parse_gpt_header(dev, 1) {
        if let Some(n) = parse_gpt_entries(dev, &h, out) {
            return n;
        }
    }
    let backup_lba = dev.sectors.saturating_sub(1);
    if backup_lba > 1 {
        if let Some(h) = parse_gpt_header(dev, backup_lba) {
            if let Some(n) = parse_gpt_entries(dev, &h, out) {
                return n;
            }
        }
    }
    0
}

pub fn device_count() -> usize {
    unsafe { DEVICE_COUNT }
}

pub fn device(index: usize) -> Option<Device> {
    unsafe {
        if index < DEVICE_COUNT && DEVICES[index].used {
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
        if index < VOLUME_COUNT && VOLUMES[index].used {
            Some(VOLUMES[index])
        } else {
            None
        }
    }
}

pub fn find_device(name: &str) -> Option<usize> {
    unsafe {
        for i in 0..DEVICE_COUNT {
            if DEVICES[i].used && DEVICES[i].name_str() == name {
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
    let dev = device(v.dev as usize).ok_or(BlockError::NoDevice)?;
    let ss = dev.sector_size as usize;
    if !valid_sector_size(ss) {
        return Err(BlockError::Unsupported);
    }
    let bytes = count as usize * ss;
    if out.len() < bytes {
        return Err(BlockError::Unsupported);
    }
    let end = lba.checked_add(count as u64).ok_or(BlockError::OutOfRange)?;
    if end > v.sectors {
        return Err(BlockError::OutOfRange);
    }
    let base = v.start_lba.checked_add(lba).ok_or(BlockError::OutOfRange)?;
    dev.read_extent(base, count, &mut out[..bytes])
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
    let dev = device(v.dev as usize).ok_or(BlockError::NoDevice)?;
    let ss = dev.sector_size as usize;
    if !valid_sector_size(ss) {
        return Err(BlockError::Unsupported);
    }
    let bytes = count as usize * ss;
    if data.len() < bytes {
        return Err(BlockError::Unsupported);
    }
    let end = lba.checked_add(count as u64).ok_or(BlockError::OutOfRange)?;
    if end > v.sectors {
        return Err(BlockError::OutOfRange);
    }
    let base = v.start_lba.checked_add(lba).ok_or(BlockError::OutOfRange)?;
    dev.write_extent(base, count, &data[..bytes])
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
    let v = volume(volume_index).ok_or(BlockError::NoDevice)?;
    let dev = device(v.dev as usize).ok_or(BlockError::NoDevice)?;
    let ss = dev.sector_size as usize;
    if !valid_sector_size(ss) {
        return Err(BlockError::Unsupported);
    }
    let mut pos = 0usize;
    while pos < out.len() {
        let off = byte_offset + pos as u64;
        let lba = off / ss as u64;
        let within = (off % ss as u64) as usize;
        let mut sector = [0u8; MAX_SECTOR_SIZE];
        read_sectors(volume_index, lba, 1, &mut sector[..ss])?;
        let n = (ss - within).min(out.len() - pos);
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
        let v = self.vol();
        device(v.dev as usize)
            .map(|d| d.sector_size as usize)
            .unwrap_or(SECTOR_SIZE)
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
    /// FerrumFS1 blocks are 4 KiB.  On a 512-byte volume this is eight
    /// logical sectors; on a 4Kn volume it is one.  FerrumFS1 mounting itself
    /// is refused for 4Kn, but the adapter still maps bytes honestly.
    fn block_count(&mut self) -> u64 {
        let v = self.vol();
        let ss = self.sector_size() as u64;
        if ss == 0 {
            return 0;
        }
        v.sectors.saturating_mul(ss) / BLOCK_SIZE as u64
    }

    fn read_block(&mut self, lba: u64, buf: &mut [u8; BLOCK_SIZE]) -> Result<(), FsBlockError> {
        let ss = self.sector_size();
        if !valid_sector_size(ss) {
            return Err(FsBlockError::Io);
        }
        let spb = (BLOCK_SIZE / ss) as u64;
        if lba >= self.block_count() {
            return Err(FsBlockError::OutOfRange);
        }
        let base = lba * spb;
        self.read_sectors(base, spb as u32, &mut buf[..])
            .map_err(|e| match e {
                BlockError::OutOfRange => FsBlockError::OutOfRange,
                _ => FsBlockError::Io,
            })
    }

    fn write_block(&mut self, lba: u64, buf: &[u8; BLOCK_SIZE]) -> Result<(), FsBlockError> {
        if self.read_only {
            return Err(FsBlockError::Io);
        }
        let ss = self.sector_size();
        if !valid_sector_size(ss) {
            return Err(FsBlockError::Io);
        }
        let spb = (BLOCK_SIZE / ss) as u64;
        if lba >= self.block_count() {
            return Err(FsBlockError::OutOfRange);
        }
        let base = lba * spb;
        self.write_sectors(base, spb as u32, &buf[..]).map_err(|e| match e {
            BlockError::OutOfRange => FsBlockError::OutOfRange,
            _ => FsBlockError::Io,
        })
    }

    fn flush(&mut self) -> Result<(), FsBlockError> {
        VolumeDevice::flush(self).map_err(|_| FsBlockError::Io)
    }
}
