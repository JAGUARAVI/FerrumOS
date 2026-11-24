//! ATA PIO driver for the primary IDE bus (ports 0x1F0-0x1F7 / 0x3F6).
//!
//! Implements LBA28 single- and multi-sector reads and writes, IDENTIFY, drive
//! presence probing, and MBR partition lookup.  All waits poll BSY/DRQ with a
//! bounded timeout; a missing or non-ATA device makes [`Ata::init`] return
//! `None` instead of panicking.
//!
//! The driver is polled and single-request at a time; [`SpinLock`] protects
//! the register sequence so it can live in a kernel global and be reached from
//! several tasks.  Keeping interrupts enabled lets the PIT advance and lets
//! QEMU process the block AIO completion while a PIO wait yields.  Every wait has a wall-clock bound, and a stuck BSY/DRQ or a
//! task-file error is recovered with an ATA software reset before the failed
//! command is retried (bounded).  There is no DMA, no LBA48 and no secondary
//! channel: the boot disk is a small MBR image, which LBA28 addresses
//! comfortably.

use crate::block::Deadline;
use crate::ferrumfs::{BlockDevice, BlockError, BLOCK_SIZE};
use crate::io::{inb, io_wait, outb};
use crate::sync::SpinLock;
use core::arch::asm;
use core::sync::atomic::{AtomicU32, AtomicU8, Ordering};

pub const SECTOR_SIZE: usize = 512;
pub const PRIMARY_IO: u16 = 0x1F0;
pub const PRIMARY_CTRL: u16 = 0x3F6;
pub const SECONDARY_IO: u16 = 0x170;
pub const SECONDARY_CTRL: u16 = 0x376;
pub const PARTITION_TYPE_FERRUMFS: u8 = 0x99;
pub const PARTITION_TYPE_FAT: u8 = 0xEF;
pub const PARTITION_TYPE_LINUX: u8 = 0x83;
pub const LBA28_MAX: u32 = 0x0FFF_FFFF;

const REG_DATA: u16 = 0;
const REG_ERROR: u16 = 1;
const REG_FEATURES: u16 = 1;
const REG_SECTOR_COUNT: u16 = 2;
const REG_LBA0: u16 = 3;
const REG_LBA1: u16 = 4;
const REG_LBA2: u16 = 5;
const REG_DRIVE: u16 = 6;
const REG_STATUS: u16 = 7;
const REG_COMMAND: u16 = 7;

const ST_ERR: u8 = 0x01;
const ST_DRQ: u8 = 0x08;
const ST_DF: u8 = 0x20;
const ST_BSY: u8 = 0x80;

const CMD_READ_PIO: u8 = 0x20;
const CMD_WRITE_PIO: u8 = 0x30;
const CMD_FLUSH: u8 = 0xE7;
const CMD_IDENTIFY: u8 = 0xEC;

/// Upper bound for one PIO sector/register handshake.  QEMU and real drives
/// complete a sector in well under a millisecond; 10 s only catches a wedged
/// device, after which the channel is reset and the command retried.  The PIT
/// clock makes this a real wall-clock bound now that the ATA lock keeps
/// interrupts enabled, and `poll_yield` lets QEMU complete the pending AIO.
const IO_TIMEOUT_MS: u64 = 10_000;
/// IDENTIFY/probe may need a little longer after power-on, but must not block
/// boot forever on a floating bus.
const PROBE_TIMEOUT_MS: u64 = 5_000;
/// Reset and retry a failed request up to four times: QEMU's IDE emulation can
/// leave a PIO request pending for several guest-clock seconds under TCG, and
/// each reset cancels the stale request.  A persistent failure is logged and
/// returned to the filesystem instead of being retried forever.
const MAX_RETRIES: u32 = 4;
/// Do not flood the serial console if a drive is failing every request.
const MAX_ERROR_LOGS: u32 = 8;

const CTRL_NIEN: u8 = 0x02;
const CTRL_SRST: u8 = 0x04;

#[inline(always)]
unsafe fn inw(port: u16) -> u16 {
    let value: u16;
    asm!(
        "in ax, dx",
        in("dx") port,
        out("ax") value,
        options(nomem, nostack, preserves_flags)
    );
    value
}

#[inline(always)]
unsafe fn outw(port: u16, value: u16) {
    asm!(
        "out dx, ax",
        in("dx") port,
        in("ax") value,
        options(nomem, nostack, preserves_flags)
    );
}

/// 16-bit PIO block read.  `rep insw` performs one instruction for the whole
/// 256-word sector instead of 256 separate `in`/memory operations, which is
/// the dominant cost of ATA PIO under emulation.  DF is explicitly cleared
/// (the x86-64 ABI requires it on entry, but the instruction is cheap and the
/// loop must never run backwards).
#[inline(always)]
unsafe fn insw(port: u16, dst: *mut u16, words: usize) {
    asm!(
        "cld",
        "rep insw",
        in("dx") port,
        inout("rdi") dst => _,
        inout("rcx") words => _,
        options(nostack)
    );
}

/// 16-bit PIO block write; see [`insw`].
#[inline(always)]
unsafe fn outsw(port: u16, src: *const u16, words: usize) {
    asm!(
        "cld",
        "rep outsw",
        in("dx") port,
        inout("rsi") src => _,
        inout("rcx") words => _,
        options(nostack)
    );
}

/// ATA errors.  No variant implies a panic; callers decide whether to retry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AtaError {
    /// No drive responded (floating bus or IDENTIFY rejected).
    NotPresent,
    /// BSY/DRQ did not change within the poll limit.
    Timeout,
    /// The drive set ERR; contains the error register.
    DeviceError(u8),
    /// The request exceeded LBA28/device bounds or the buffer was too small.
    BadRequest,
    /// Out of range for this drive.
    OutOfRange,
    /// The adapter reported a device fault (DF).
    DeviceFault,
}

/// Summary returned by [`Ata::identify`].
#[derive(Clone, Copy)]
pub struct AtaInfo {
    pub sectors: u32,
    pub lba48: bool,
    pub model: [u8; 41],
    pub serial: [u8; 21],
}

impl AtaInfo {
    pub fn model_str(&self) -> &str {
        let len = self.model.iter().position(|&b| b == 0).unwrap_or(41);
        core::str::from_utf8(&self.model[..len]).unwrap_or("?")
    }

    pub fn serial_str(&self) -> &str {
        let len = self.serial.iter().position(|&b| b == 0).unwrap_or(21);
        core::str::from_utf8(&self.serial[..len]).unwrap_or("?")
    }
}

/// One MBR partition entry.
#[derive(Clone, Copy, Debug, Default)]
pub struct Partition {
    pub bootable: bool,
    pub ty: u8,
    pub start_lba: u32,
    pub sectors: u32,
}

/// Primary-master ATA PIO drive (also used for the other three legacy IDE
/// positions when the block layer probes them).
pub struct Ata {
    lock: SpinLock,
    present: bool,
    sectors: u32,
    lba48: bool,
    model: [u8; 41],
    serial: [u8; 21],
    io_base: u16,
    ctrl_base: u16,
    channel: u8,
    drive: u8,
    timeouts: AtomicU32,
    resets: AtomicU32,
    retries: AtomicU32,
    error_logs: AtomicU32,
    last_status: AtomicU8,
}

// After `init` every field except the lock is immutable; the lock serialises
// register access, so sharing an `Ata` between tasks is sound.
unsafe impl Sync for Ata {}

impl Ata {
    /// Probe the primary master.  Returns `None` when there is no (P)ATA
    /// device, the bus floats, or IDENTIFY fails.  Never panics.
    pub fn init() -> Option<Ata> {
        Self::probe(0, 0)
    }

    /// Probe one legacy IDE position.  `channel` is 0 for the primary
    /// (0x1F0/0x3F6) and 1 for the secondary (0x170/0x376) bus; `drive` is 0
    /// for master and 1 for slave.  All waits are bounded and a floating bus
    /// or an ATAPI/signature mismatch simply returns `None`.
    pub fn probe(channel: u8, drive: u8) -> Option<Ata> {
        if channel > 1 || drive > 1 {
            return None;
        }
        let (io_base, ctrl_base) = if channel == 0 {
            (PRIMARY_IO, PRIMARY_CTRL)
        } else {
            (SECONDARY_IO, SECONDARY_CTRL)
        };
        let ata = Ata {
            lock: SpinLock::new(),
            present: false,
            sectors: 0,
            lba48: false,
            model: [0; 41],
            serial: [0; 21],
            io_base,
            ctrl_base,
            channel,
            drive,
            timeouts: AtomicU32::new(0),
            resets: AtomicU32::new(0),
            retries: AtomicU32::new(0),
            error_logs: AtomicU32::new(0),
            last_status: AtomicU8::new(0),
        };

        // The driver polls; mask the drive's IRQ14/15 line so a completed
        // command cannot leave an unhandled legacy IRQ asserted.  The ATA
        // control register is write-only, so keep a shadow only for SRST.
        unsafe { outb(ctrl_base, CTRL_NIEN) };

        // Floating bus reads all ones; an absent drive commonly reads zero.
        // Real slave-less channels may still report the master's status, so
        // the IDENTIFY signature below is the authoritative presence test.
        let status = ata.status();
        if status == 0x00 || status == 0xFF {
            return None;
        }
        if ata.wait_not_busy().is_err() {
            return None;
        }
        ata.select(if drive == 0 { 0xA0 } else { 0xB0 });
        ata.delay_400ns();
        if ata.wait_not_busy().is_err() {
            return None;
        }

        ata.write_reg(REG_SECTOR_COUNT, 0);
        ata.write_reg(REG_LBA0, 0);
        ata.write_reg(REG_LBA1, 0);
        ata.write_reg(REG_LBA2, 0);
        ata.write_command(CMD_IDENTIFY);

        // A quick status read distinguishes "no drive" from a slow device.
        if ata.status() == 0 {
            return None;
        }
        ata.delay_400ns();
        if ata.wait_not_busy().is_err() {
            return None;
        }

        // ATAPI/SATA sign the IDENTIFY signature in LBA1/LBA2.
        if ata.read_reg(REG_LBA1) != 0 || ata.read_reg(REG_LBA2) != 0 {
            return None;
        }
        if ata.wait_drq().is_err() {
            return None;
        }

        let mut id = [0u16; 256];
        for word in id.iter_mut() {
            *word = unsafe { inw(io_base + REG_DATA) };
        }

        let lba_supported = id[49] & (1 << 9) != 0;
        let raw_sectors = (id[60] as u32) | ((id[61] as u32) << 16);
        if raw_sectors == 0 || !lba_supported {
            return None;
        }
        // LBA28 can address sectors 0..=0x0FFF_FFFF.
        let sectors = raw_sectors.min(LBA28_MAX + 1);
        let lba48 = (id[83] & (1 << 10) != 0)
            && (id[86] & (1 << 10) != 0)
            && ((id[100] as u32) | ((id[101] as u32) << 16) != 0);

        let mut model = [0u8; 41];
        ata_word_string(&id, 27, 20, &mut model);
        let mut serial = [0u8; 21];
        ata_word_string(&id, 10, 10, &mut serial);

        let mut ata = ata;
        ata.present = true;
        ata.sectors = sectors;
        ata.lba48 = lba48;
        ata.model = model;
        ata.serial = serial;
        Some(ata)
    }

    #[inline]
    pub fn is_present(&self) -> bool {
        self.present
    }

    #[inline]
    pub fn channel(&self) -> u8 {
        self.channel
    }

    #[inline]
    pub fn drive(&self) -> u8 {
        self.drive
    }

    #[inline]
    pub fn sector_count(&self) -> u32 {
        self.sectors
    }

    pub fn identify(&self) -> Option<AtaInfo> {
        if !self.present {
            return None;
        }
        Some(AtaInfo {
            sectors: self.sectors,
            lba48: self.lba48,
            model: self.model,
            serial: self.serial,
        })
    }

    /// Read one 512-byte sector.
    pub fn read_sector(&self, lba: u32, out: &mut [u8; SECTOR_SIZE]) -> Result<(), AtaError> {
        self.read_sectors(lba, 1, &mut out[..])
    }

    /// Write one 512-byte sector.
    pub fn write_sector(&self, lba: u32, data: &[u8; SECTOR_SIZE]) -> Result<(), AtaError> {
        self.write_sectors(lba, 1, &data[..])
    }

    /// Read `count` consecutive sectors into `out` (which must hold
    /// `count * 512` bytes).  Uses PIO, at most 128 sectors per command.
    ///
    /// A timeout or task-file error resets the channel with SRST and retries
    /// the whole request up to [`MAX_RETRIES`] times; the error is returned
    /// (and logged) when recovery fails.  Retrying a read is idempotent.
    pub fn read_sectors(&self, lba: u32, count: usize, out: &mut [u8]) -> Result<(), AtaError> {
        if !self.present || count == 0 {
            return if count == 0 { Ok(()) } else { Err(AtaError::NotPresent) };
        }
        let bytes = count.checked_mul(SECTOR_SIZE).ok_or(AtaError::BadRequest)?;
        if out.len() < bytes {
            return Err(AtaError::BadRequest);
        }
        let end = lba as u64 + count as u64;
        if end > self.sectors as u64 || lba > LBA28_MAX {
            return Err(AtaError::OutOfRange);
        }

        let _guard = self.lock.lock();
        let mut attempt = 0u32;
        loop {
            match self.read_sectors_locked(lba, count, out) {
                Ok(()) => return Ok(()),
                Err(e) if attempt < MAX_RETRIES && retryable(e) => {
                    self.report_error("read", lba, count, e);
                    attempt += 1;
                    self.retries.fetch_add(1, Ordering::Relaxed);
                    if self.reset_locked().is_err() {
                        self.report_error("read reset", lba, count, e);
                        return Err(e);
                    }
                }
                Err(e) => {
                    self.report_error("read", lba, count, e);
                    return Err(e);
                }
            }
        }
    }

    fn read_sectors_locked(&self, lba: u32, count: usize, out: &mut [u8]) -> Result<(), AtaError> {
        let mut cur = lba;
        let mut pos = 0usize;
        let mut remaining = count;
        while remaining > 0 {
            let chunk = remaining.min(128) as u8; // 1..=128, never zero
            self.issue(cur, chunk, CMD_READ_PIO)?;
            for _ in 0..chunk {
                self.wait_drq()?;
                // The sector buffer is contiguous and sector-aligned; one
                // rep instruction replaces 256 inw calls.
                let dst = unsafe { out.as_mut_ptr().add(pos) } as *mut u16;
                unsafe { insw(self.io_base + REG_DATA, dst, SECTOR_SIZE / 2) };
                pos += SECTOR_SIZE;
                self.delay_400ns();
            }
            cur += chunk as u32;
            remaining -= chunk as usize;
        }
        Ok(())
    }

    /// Write `count` consecutive sectors from `data`.  The drive's write cache
    /// is *not* flushed here: a barrier is a property of the caller's commit
    /// protocol, not of every transfer.  FFS2 issues explicit `flush()` calls
    /// between its data, metadata and superblock phases (see
    /// `ffs2_rw/commit.rs`), so a per-write flush only multiplied the device
    /// cache round trips without adding durability.
    pub fn write_sectors(&self, lba: u32, count: usize, data: &[u8]) -> Result<(), AtaError> {
        if !self.present || count == 0 {
            return if count == 0 { Ok(()) } else { Err(AtaError::NotPresent) };
        }
        let bytes = count.checked_mul(SECTOR_SIZE).ok_or(AtaError::BadRequest)?;
        if data.len() < bytes {
            return Err(AtaError::BadRequest);
        }
        let end = lba as u64 + count as u64;
        if end > self.sectors as u64 || lba > LBA28_MAX {
            return Err(AtaError::OutOfRange);
        }

        let _guard = self.lock.lock();
        let mut attempt = 0u32;
        loop {
            match self.write_sectors_locked(lba, count, data) {
                Ok(()) => return Ok(()),
                Err(e) if attempt < MAX_RETRIES && retryable(e) => {
                    self.report_error("write", lba, count, e);
                    attempt += 1;
                    self.retries.fetch_add(1, Ordering::Relaxed);
                    if self.reset_locked().is_err() {
                        self.report_error("write reset", lba, count, e);
                        return Err(e);
                    }
                }
                Err(e) => {
                    self.report_error("write", lba, count, e);
                    return Err(e);
                }
            }
        }
    }

    fn write_sectors_locked(&self, lba: u32, count: usize, data: &[u8]) -> Result<(), AtaError> {
        let mut cur = lba;
        let mut pos = 0usize;
        let mut remaining = count;
        while remaining > 0 {
            let chunk = remaining.min(128) as u8;
            self.issue(cur, chunk, CMD_WRITE_PIO)?;
            for _ in 0..chunk {
                self.wait_drq()?;
                let src = unsafe { data.as_ptr().add(pos) } as *const u16;
                unsafe { outsw(self.io_base + REG_DATA, src, SECTOR_SIZE / 2) };
                pos += SECTOR_SIZE;
                self.delay_400ns();
            }
            cur += chunk as u32;
            remaining -= chunk as usize;
        }
        // No cache flush: durability is the caller's barrier (see above).
        Ok(())
    }

    /// Flush the drive's write cache, with the same reset/retry policy.
    pub fn flush(&self) -> Result<(), AtaError> {
        if !self.present {
            return Err(AtaError::NotPresent);
        }
        let _guard = self.lock.lock();
        let mut attempt = 0u32;
        loop {
            match self.flush_locked() {
                Ok(()) => return Ok(()),
                Err(e) if attempt < MAX_RETRIES && retryable(e) => {
                    self.report_error("flush", 0, 0, e);
                    attempt += 1;
                    self.retries.fetch_add(1, Ordering::Relaxed);
                    if self.reset_locked().is_err() {
                        return Err(e);
                    }
                }
                Err(e) => {
                    self.report_error("flush", 0, 0, e);
                    return Err(e);
                }
            }
        }
    }

    /// Driver counters for diagnostics/tests: `(timeouts, resets, retries,
    /// last_status)`.  Recovery is visible even when the retry succeeds.
    pub fn stats(&self) -> (u32, u32, u32, u8) {
        (
            self.timeouts.load(Ordering::Relaxed),
            self.resets.load(Ordering::Relaxed),
            self.retries.load(Ordering::Relaxed),
            self.last_status.load(Ordering::Relaxed),
        )
    }

    fn report_error(&self, op: &str, lba: u32, count: usize, e: AtaError) {
        let st = self.status();
        self.last_status.store(st, Ordering::Relaxed);
        if matches!(e, AtaError::Timeout) {
            self.timeouts.fetch_add(1, Ordering::Relaxed);
        }
        let n = self.error_logs.fetch_add(1, Ordering::Relaxed);
        if n < MAX_ERROR_LOGS {
            crate::kprintln!(
                "  ata{}{}: {} lba={} count={} status={:#04x} error={:?}{}",
                self.channel,
                if self.drive == 0 { 'm' } else { 's' },
                op,
                lba,
                count,
                st,
                e,
                if n + 1 == MAX_ERROR_LOGS {
                    " (further reports suppressed)"
                } else {
                    ""
                }
            );
        }
    }

    fn flush_locked(&self) -> Result<(), AtaError> {
        self.select(if self.drive == 0 { 0xA0 } else { 0xB0 });
        self.wait_not_busy()?;
        self.write_command(CMD_FLUSH);
        self.wait_not_busy()?;
        let st = self.status();
        if st & ST_ERR != 0 {
            return Err(AtaError::DeviceError(self.read_reg(REG_ERROR)));
        }
        if st & ST_DF != 0 {
            return Err(AtaError::DeviceFault);
        }
        Ok(())
    }

    /// Scan the MBR for a partition of type `ty`.  Returns
    /// `(start_lba, sector_count)`.
    pub fn find_partition(&self, ty: u8) -> Option<(u32, u32)> {
        if !self.present {
            return None;
        }
        let mut mbr = [0u8; SECTOR_SIZE];
        if self.read_sector(0, &mut mbr).is_err() {
            return None;
        }
        parse_mbr(&mbr, ty)
    }

    /// All four MBR entries (zero entries are left with `ty == 0`).
    pub fn partitions(&self) -> Option<[Partition; 4]> {
        if !self.present {
            return None;
        }
        let mut mbr = [0u8; SECTOR_SIZE];
        self.read_sector(0, &mut mbr).ok()?;
        if mbr[510] != 0x55 || mbr[511] != 0xAA {
            return None;
        }
        let mut out = [Partition::default(); 4];
        for (i, slot) in out.iter_mut().enumerate() {
            let off = 446 + i * 16;
            *slot = Partition {
                bootable: mbr[off] == 0x80,
                ty: mbr[off + 4],
                start_lba: u32::from_le_bytes([
                    mbr[off + 8],
                    mbr[off + 9],
                    mbr[off + 10],
                    mbr[off + 11],
                ]),
                sectors: u32::from_le_bytes([
                    mbr[off + 12],
                    mbr[off + 13],
                    mbr[off + 14],
                    mbr[off + 15],
                ]),
            };
        }
        Some(out)
    }

    // -- register access ----------------------------------------------------

    #[inline]
    fn status(&self) -> u8 {
        unsafe { inb(self.io_base + REG_STATUS) }
    }

    #[inline]
    fn read_reg(&self, reg: u16) -> u8 {
        unsafe { inb(self.io_base + reg) }
    }

    #[inline]
    fn write_reg(&self, reg: u16, value: u8) {
        unsafe { outb(self.io_base + reg, value) }
    }

    #[inline]
    fn write_command(&self, command: u8) {
        unsafe { outb(self.io_base + REG_COMMAND, command) }
    }

    /// 400 ns bus-settle delay: four reads of the alternate status register.
    fn delay_400ns(&self) {
        for _ in 0..4 {
            let _ = unsafe { inb(self.ctrl_base) };
        }
    }

    fn wait_not_busy(&self) -> Result<(), AtaError> {
        let mut deadline = Deadline::new(IO_TIMEOUT_MS);
        loop {
            let st = self.status();
            if st == 0 || st == 0xFF {
                return Err(AtaError::NotPresent);
            }
            if st & ST_BSY == 0 {
                return Ok(());
            }
            if deadline.expired() {
                self.last_status.store(st, Ordering::Relaxed);
                return Err(AtaError::Timeout);
            }
            crate::block::poll_yield();
        }
    }

    fn wait_drq(&self) -> Result<(), AtaError> {
        let mut deadline = Deadline::new(IO_TIMEOUT_MS);
        loop {
            let st = self.status();
            if st == 0 || st == 0xFF {
                return Err(AtaError::NotPresent);
            }
            if st & ST_BSY != 0 {
                if deadline.expired() {
                    self.last_status.store(st, Ordering::Relaxed);
                    return Err(AtaError::Timeout);
                }
                crate::block::poll_yield();
                continue;
            }
            if st & ST_DF != 0 {
                self.last_status.store(st, Ordering::Relaxed);
                return Err(AtaError::DeviceFault);
            }
            if st & ST_ERR != 0 {
                self.last_status.store(st, Ordering::Relaxed);
                return Err(AtaError::DeviceError(self.read_reg(REG_ERROR)));
            }
            if st & ST_DRQ != 0 {
                return Ok(());
            }
            if deadline.expired() {
                self.last_status.store(st, Ordering::Relaxed);
                return Err(AtaError::Timeout);
            }
            crate::block::poll_yield();
        }
    }

    /// ATA software reset (SRST) on this channel.  Both devices on the
    /// channel are reset; the caller must re-select the target afterwards.
    /// This is the recovery for a stuck BSY (QEMU `ide_sector_read` that never
    /// completes) and for task-file errors that leave DRQ/ERR latched.
    fn reset_locked(&self) -> Result<(), AtaError> {
        self.resets.fetch_add(1, Ordering::Relaxed);
        // Assert SRST with interrupts masked (nIEN).
        unsafe { outb(self.ctrl_base, CTRL_NIEN | CTRL_SRST) };
        // ATA requires SRST asserted for at least 5 us.
        for _ in 0..16 {
            unsafe { io_wait() };
        }
        unsafe { outb(self.ctrl_base, CTRL_NIEN) };
        // ... and at least 2 ms after release before the task file is valid.
        let mut settle = Deadline::new(5);
        while !settle.expired() {
            unsafe { io_wait() };
        }
        self.select(self.drive_head(0));
        self.wait_not_busy()?;
        let st = self.status();
        if st & (ST_ERR | ST_DF) != 0 {
            return Err(AtaError::DeviceError(self.read_reg(REG_ERROR)));
        }
        Ok(())
    }

    fn select(&self, drive_head: u8) {
        self.write_reg(REG_DRIVE, drive_head);
        self.delay_400ns();
    }

    #[inline]
    fn drive_head(&self, lba: u32) -> u8 {
        0xE0 | ((self.drive & 1) << 4) | ((lba >> 24) as u8 & 0x0F)
    }

    /// Program the task file and issue a read/write command.
    ///
    /// Device/Head is only written after the currently selected device is no
    /// longer BSY; writing it during a transfer is illegal in ATA and QEMU can
    /// drop the following command, leaving BSY set forever.  If the bus reads
    /// as absent (0x00/0xFF), select the target first so a slave probe does
    /// not make a present master unreachable.
    fn issue(&self, lba: u32, count: u8, command: u8) -> Result<(), AtaError> {
        if lba > LBA28_MAX || count == 0 {
            return Err(AtaError::BadRequest);
        }
        let st = self.status();
        if st != 0 && st != 0xFF && st & ST_BSY != 0 {
            self.wait_not_busy_probe()?;
        }
        self.select(self.drive_head(lba));
        self.wait_not_busy_probe()?;
        self.write_reg(REG_FEATURES, 0);
        self.write_reg(REG_SECTOR_COUNT, count);
        self.write_reg(REG_LBA0, lba as u8);
        self.write_reg(REG_LBA1, (lba >> 8) as u8);
        self.write_reg(REG_LBA2, (lba >> 16) as u8);
        self.write_command(command);
        self.delay_400ns();
        // Catch immediate errors (e.g. out-of-range LBA) before data transfer.
        let st = self.status();
        if st == 0 || st == 0xFF {
            return Err(AtaError::NotPresent);
        }
        if st & ST_ERR != 0 {
            return Err(AtaError::DeviceError(self.read_reg(REG_ERROR)));
        }
        if st & ST_DF != 0 {
            return Err(AtaError::DeviceFault);
        }
        Ok(())
    }

    fn wait_not_busy_probe(&self) -> Result<(), AtaError> {
        let mut deadline = Deadline::new(PROBE_TIMEOUT_MS);
        loop {
            let st = self.status();
            if st == 0 || st == 0xFF {
                return Err(AtaError::NotPresent);
            }
            if st & ST_BSY == 0 {
                return Ok(());
            }
            if deadline.expired() {
                self.last_status.store(st, Ordering::Relaxed);
                return Err(AtaError::Timeout);
            }
            crate::block::poll_yield();
        }
    }
}

/// A device error/timeout may be transient; a device fault or an absent drive
/// is not retried.
fn retryable(e: AtaError) -> bool {
    matches!(e, AtaError::Timeout | AtaError::DeviceError(_))
}

fn ata_word_string(id: &[u16; 256], first_word: usize, words: usize, out: &mut [u8]) {
    let mut buf = [0u8; 40];
    let mut n = 0usize;
    for i in 0..words {
        let w = id[first_word + i];
        if n + 2 <= buf.len() {
            buf[n] = (w >> 8) as u8;
            buf[n + 1] = w as u8;
            n += 2;
        }
    }
    // Trim trailing spaces/NULs (IDENTIFY pads strings with spaces).
    while n > 0 && (buf[n - 1] == b' ' || buf[n - 1] == 0) {
        n -= 1;
    }
    for b in out.iter_mut() {
        *b = 0;
    }
    let copy = n.min(out.len().saturating_sub(1));
    out[..copy].copy_from_slice(&buf[..copy]);
}

fn parse_mbr(mbr: &[u8; SECTOR_SIZE], ty: u8) -> Option<(u32, u32)> {
    if mbr[510] != 0x55 || mbr[511] != 0xAA {
        return None;
    }
    for i in 0..4 {
        let off = 446 + i * 16;
        if mbr[off + 4] != ty || ty == 0 {
            continue;
        }
        let start = u32::from_le_bytes([
            mbr[off + 8],
            mbr[off + 9],
            mbr[off + 10],
            mbr[off + 11],
        ]);
        let sectors = u32::from_le_bytes([
            mbr[off + 12],
            mbr[off + 13],
            mbr[off + 14],
            mbr[off + 15],
        ]);
        if sectors > 0 {
            return Some((start, sectors));
        }
    }
    None
}

/// Adapt a partition of an [`Ata`] drive to FerrumFS's 4096-byte block
/// interface (eight 512-byte sectors per block).
pub struct AtaBlockDevice<'a> {
    ata: &'a Ata,
    start_lba: u32,
    blocks: u32,
}

impl<'a> AtaBlockDevice<'a> {
    pub fn new(ata: &'a Ata, start_lba: u32, sectors: u32) -> Option<Self> {
        if !ata.is_present() || sectors < 8 {
            return None;
        }
        let blocks = sectors / 8;
        let end = start_lba.checked_add(blocks.checked_mul(8)?)?;
        if end > ata.sector_count() || end > LBA28_MAX {
            return None;
        }
        Some(AtaBlockDevice {
            ata,
            start_lba,
            blocks,
        })
    }

    /// Find the first MBR partition of `ty` and wrap it.
    pub fn from_partition(ata: &'a Ata, ty: u8) -> Option<Self> {
        let (start, sectors) = ata.find_partition(ty)?;
        Self::new(ata, start, sectors)
    }

    pub fn blocks(&self) -> u32 {
        self.blocks
    }

    pub fn start_lba(&self) -> u32 {
        self.start_lba
    }
}

impl BlockDevice for AtaBlockDevice<'_> {
    fn block_count(&mut self) -> u64 {
        self.blocks as u64
    }

    fn read_block(&mut self, lba: u64, buf: &mut [u8; BLOCK_SIZE]) -> Result<(), BlockError> {
        if lba >= self.blocks as u64 {
            return Err(BlockError::OutOfRange);
        }
        let start = self
            .start_lba
            .checked_add((lba as u32).checked_mul(8).ok_or(BlockError::OutOfRange)?)
            .ok_or(BlockError::OutOfRange)?;
        self.ata
            .read_sectors(start, 8, &mut buf[..])
            .map_err(map_ata_error)
    }

    fn write_block(&mut self, lba: u64, buf: &[u8; BLOCK_SIZE]) -> Result<(), BlockError> {
        if lba >= self.blocks as u64 {
            return Err(BlockError::OutOfRange);
        }
        let start = self
            .start_lba
            .checked_add((lba as u32).checked_mul(8).ok_or(BlockError::OutOfRange)?)
            .ok_or(BlockError::OutOfRange)?;
        self.ata
            .write_sectors(start, 8, &buf[..])
            .map_err(map_ata_error)
    }

    fn flush(&mut self) -> Result<(), BlockError> {
        self.ata.flush().map_err(map_ata_error)
    }
}

#[inline]
fn map_ata_error(e: AtaError) -> BlockError {
    match e {
        AtaError::OutOfRange | AtaError::BadRequest => BlockError::OutOfRange,
        _ => BlockError::Io,
    }
}
