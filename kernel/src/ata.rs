//! ATA PIO + PCI bus-master DMA driver for the legacy IDE buses
//! (ports 0x1F0-0x1F7 / 0x3F6 and 0x170-0x177 / 0x376).
//!
//! Implements LBA28 and LBA48 single- and multi-sector reads and writes,
//! IDENTIFY, drive presence probing, and MBR partition lookup.  The normal
//! path uses the controller's bus-master engine (`READ DMA`/`WRITE DMA`) with
//! one PRDT page and a 64 KiB bounce buffer allocated below 4 GiB; the
//! bus-master PRDT address register is only 32 bits wide.  Every transfer is
//! bounded to 128 sectors / 16 PRDT entries.
//!
//! The driver is polled and single-request at a time; [`SpinLock`] protects
//! the register sequence, plus a per-channel lock for the bus-master registers
//! shared by master and slave.  Interrupts stay enabled (`nIEN` is set) and no
//! IRQ handler is installed: completion is `BMIDEA=0`, and errors come from
//! `BMIDEE` plus the task-file `ERR`/`DF` bits.  Keeping interrupts enabled
//! lets the PIT advance and lets QEMU process the block AIO completion while a
//! wait yields.  Every wait has a wall-clock bound, and a stuck BSY/DRQ or a
//! task-file error is recovered with an ATA software reset.
//!
//! A failed or unsupported DMA request is stopped, reset and retried through
//! the validated PIO path for the whole request; a read copies out of the
//! bounce pages only after a command succeeds, and a failed write is rewritten
//! from the caller's buffer.  After three DMA failures the drive stays on PIO.
//! There is no DMA for 4Kn logical sectors (the block layer never registers a
//! non-512-byte ATA disk), no transfer-mode negotiation, no IRQ/MSI/NCQ and no
//! secondary-controller-specific tuning.


use crate::block::Deadline;
use crate::ferrumfs::{BlockDevice, BlockError, BLOCK_SIZE};
use crate::io::{inb, io_wait, outb};
use crate::pci::{self, PciDevice, COMMAND_BUS_MASTER, COMMAND_IO};
use crate::pmm;
use crate::sync::SpinLock;
use core::arch::asm;
use core::sync::atomic::{fence, AtomicU32, AtomicU8, Ordering};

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

// LBA48 variants.
const CMD_READ_PIO_EXT: u8 = 0x24;
const CMD_WRITE_PIO_EXT: u8 = 0x34;
const CMD_FLUSH_EXT: u8 = 0xEA;

// Bus-master DMA variants.
const CMD_READ_DMA: u8 = 0xC8;
const CMD_WRITE_DMA: u8 = 0xCA;
const CMD_READ_DMA_EXT: u8 = 0x25;
const CMD_WRITE_DMA_EXT: u8 = 0x35;

// Legacy Bus Master IDE registers, relative to the channel's 8-byte window.
const BM_COMMAND: u16 = 0;
const BM_STATUS: u16 = 2;
const BM_PRDT: u16 = 4;

const BM_CMD_START: u8 = 0x01;
const BM_CMD_WRITE: u8 = 0x08;
const BM_ST_ACTIVE: u8 = 0x01;
const BM_ST_ERROR: u8 = 0x02;
const BM_ST_IRQ: u8 = 0x04;
const BM_ST_CLEAR: u8 = BM_ST_ERROR | BM_ST_IRQ;

/// The bus-master PRDT base register is 32 bits on legacy IDE, so every DMA
/// page and the PRDT itself must be below 4 GiB.
const DMA_LIMIT: u64 = 0x1_0000_0000;
const DMA_PAGE_BYTES: usize = 4096;
const DMA_DATA_PAGES: usize = 16;
/// 16 pages of 4 KiB = 64 KiB = 128 sectors, the largest single command.
const DMA_MAX_SECTORS: usize = DMA_DATA_PAGES * (DMA_PAGE_BYTES / SECTOR_SIZE);
const DMA_FAILURE_LIMIT: u32 = 3;

/// Test-only compile-time switch used by `tests/fs/ata_dma_test.py`.  Normal
/// builds never set it; runtime discovery/fallback handles devices without
/// bus-master DMA.
const FORCE_PIO: bool = option_env!("FERRUM_ATA_FORCE_PIO").is_some();

/// Test-only fault injection: the first accepted DMA command reports a
/// timeout after the drive asserts DRQ and before the engine starts.  This
/// exercises the real abort/reset/PIO-fallback path without a failing disk.
const DMA_FAIL_ONCE: bool = option_env!("FERRUM_ATA_DMA_FAIL_ONCE").is_some();

static DMA_FAIL_INJECTED: AtomicU8 = AtomicU8::new(0);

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

/// 32-bit port write, used by the legacy IDE bus-master PRDT address register.
#[inline(always)]
unsafe fn outl(port: u16, value: u32) {
    asm!(
        "out dx, eax",
        in("dx") port,
        in("eax") value,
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
    // Bus-master DMA.  Pages are allocated once at probe time and live for the
    // kernel's lifetime; only the counters change after init.
    bm_base: u16,
    dma_pages: [u64; DMA_DATA_PAGES],
    dma_prdt: u64,
    dma_ok: bool,
    dma_failures: AtomicU32,
    dma_first_read: AtomicU8,
    dma_first_write: AtomicU8,
    dma_first_lba48: AtomicU8,
}

// After `init` every field except the lock is immutable; the lock serialises
// register access, so sharing an `Ata` between tasks is sound.
unsafe impl Sync for Ata {}

/// One lock per IDE channel.  The bus-master command/status registers and the
/// PRDT base are shared by the master and slave on a channel, so per-drive
/// locking alone is not enough once DMA is enabled.  PIO takes it too, which
/// also removes the old theoretical interleave between the two drives.
static CHANNEL_LOCKS: [SpinLock; 2] = [SpinLock::new(), SpinLock::new()];

#[inline]
fn channel_lock(channel: u8) -> &'static SpinLock {
    &CHANNEL_LOCKS[(channel & 1) as usize]
}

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
            bm_base: 0,
            dma_pages: [0; DMA_DATA_PAGES],
            dma_prdt: 0,
            dma_ok: false,
            dma_failures: AtomicU32::new(0),
            dma_first_read: AtomicU8::new(0),
            dma_first_write: AtomicU8::new(0),
            dma_first_lba48: AtomicU8::new(0),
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
        let dma_supported = id[49] & (1 << 8) != 0;
        let raw28 = (id[60] as u32) | ((id[61] as u32) << 16);
        let raw48 = (id[100] as u64)
            | ((id[101] as u64) << 16)
            | ((id[102] as u64) << 32)
            | ((id[103] as u64) << 48);
        let lba48_hw = (id[83] & (1 << 10) != 0)
            && (id[86] & (1 << 10) != 0)
            && raw48 != 0;
        if !lba_supported || (raw28 == 0 && !lba48_hw) {
            return None;
        }
        // LBA28 addresses 2^28 sectors.  An LBA48 drive reports its real
        // capacity in words 100..103; the public sector API is u32, so cap a
        // very large drive at 2^32-1 sectors (2 TiB) rather than truncating.
        let (sectors, lba48) = if lba48_hw {
            (raw48.min(u32::MAX as u64) as u32, true)
        } else {
            (raw28.min(LBA28_MAX + 1), false)
        };
        if sectors == 0 {
            return None;
        }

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
        ata.setup_dma(dma_supported);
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

    /// Bring up the PCI bus-master path if the drive, controller and low
    /// memory all allow it.  Any failure is logged and leaves the drive fully
    /// usable through PIO; it never fails the probe.
    fn setup_dma(&mut self, dma_supported: bool) {
        let ch = self.channel;
        let dm = if self.drive == 0 { 'm' } else { 's' };
        if FORCE_PIO {
            crate::kprintln!("  ata{}{}: DMA disabled at build time (PIO only)", ch, dm);
            return;
        }
        if !dma_supported {
            crate::kprintln!("  ata{}{}: DMA unsupported by drive; PIO only", ch, dm);
            return;
        }
        let Some((dev, bm_base)) = find_ide_bm(ch) else {
            crate::kprintln!(
                "  ata{}{}: DMA unavailable (no PCI bus-master BAR); PIO only",
                ch,
                dm
            );
            return;
        };
        if !self.alloc_dma_pages() {
            crate::kprintln!(
                "  ata{}{}: DMA unavailable (no <4 GiB pages); PIO only",
                ch,
                dm
            );
            return;
        }

        // The firmware normally leaves the controller decoded; make I/O and
        // bus mastering explicit and verify the bit, because a controller that
        // refuses it would let the engine start silently and never complete.
        let cmd = pci::command(&dev);
        pci::set_command(&dev, cmd | COMMAND_IO | COMMAND_BUS_MASTER);
        if pci::command(&dev) & COMMAND_BUS_MASTER == 0 {
            self.free_dma_pages();
            crate::kprintln!(
                "  ata{}{}: DMA unavailable (PCI bus mastering refused); PIO only",
                ch,
                dm
            );
            return;
        }

        // Stop a stale firmware/previous-boot engine and clear the latches.
        unsafe {
            outb(bm_base + BM_COMMAND, 0);
            outb(bm_base + BM_STATUS, BM_ST_CLEAR);
        }
        self.bm_base = bm_base;
        self.dma_ok = true;
        crate::kprintln!(
            "  ata{}{}: bus-master DMA enabled (BAR {:#06x}, {} KiB bounce, {})",
            ch,
            dm,
            bm_base,
            (DMA_DATA_PAGES * (DMA_PAGE_BYTES / 1024)) as u32,
            if self.lba48 { "LBA48" } else { "LBA28" }
        );
    }

    fn alloc_dma_pages(&mut self) -> bool {
        let mut n = 0usize;
        while n < DMA_DATA_PAGES + 1 {
            match pmm::alloc_zeroed_page_below(DMA_LIMIT) {
                Some(pa) if pa < DMA_LIMIT => {
                    if n < DMA_DATA_PAGES {
                        self.dma_pages[n] = pa;
                    } else {
                        self.dma_prdt = pa;
                    }
                    n += 1;
                }
                _ => {
                    for i in 0..n {
                        let pa = if i < DMA_DATA_PAGES {
                            self.dma_pages[i]
                        } else {
                            self.dma_prdt
                        };
                        if pa != 0 {
                            pmm::free_page(pa);
                        }
                    }
                    self.dma_pages = [0; DMA_DATA_PAGES];
                    self.dma_prdt = 0;
                    return false;
                }
            }
        }
        true
    }

    fn free_dma_pages(&mut self) {
        for i in 0..DMA_DATA_PAGES {
            if self.dma_pages[i] != 0 {
                pmm::free_page(self.dma_pages[i]);
                self.dma_pages[i] = 0;
            }
        }
        if self.dma_prdt != 0 {
            pmm::free_page(self.dma_prdt);
            self.dma_prdt = 0;
        }
    }

    #[inline]
    fn dma_ready(&self) -> bool {
        self.dma_ok && self.dma_failures.load(Ordering::Relaxed) < DMA_FAILURE_LIMIT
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
    /// `count * 512` bytes).  Uses bus-master DMA when available, in bounded
    /// 128-sector commands, and falls back to the validated PIO path for the
    /// whole request after any DMA error.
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
        if end > self.sectors as u64 {
            return Err(AtaError::OutOfRange);
        }
        if !self.lba48 && end > LBA28_MAX as u64 + 1 {
            return Err(AtaError::OutOfRange);
        }

        // The bus-master PRDT base and command/status registers are shared by
        // the master and slave on one channel, so the whole request holds the
        // channel lock before the per-drive task-file lock.
        let _chan = channel_lock(self.channel).lock();
        let _guard = self.lock.lock();
        if self.dma_ready() {
            match self.read_sectors_dma_locked(lba, count, out) {
                Ok(()) => return Ok(()),
                Err(e) => {
                    self.report_dma_failure("dma read", lba, count, e);
                    self.abort_dma_locked();
                    if self.reset_locked().is_err() {
                        return Err(e);
                    }
                    // A failed read has copied nothing out of the bounce
                    // pages; the PIO loop below rewrites the whole range.
                }
            }
        }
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
            self.issue(cur, chunk, false)?;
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

    /// Write `count` consecutive sectors from `data`; flushes the drive cache
    /// at the end so a successful return means the data reached the platter
    /// (or QEMU's backing file).  Uses DMA when available and falls back to PIO
    /// for the whole request after a DMA failure; a failed write is safe to
    /// rewrite because the same bytes go to the same sectors.
    pub fn write_sectors(&self, lba: u32, count: usize, data: &[u8]) -> Result<(), AtaError> {
        if !self.present || count == 0 {
            return if count == 0 { Ok(()) } else { Err(AtaError::NotPresent) };
        }
        let bytes = count.checked_mul(SECTOR_SIZE).ok_or(AtaError::BadRequest)?;
        if data.len() < bytes {
            return Err(AtaError::BadRequest);
        }
        let end = lba as u64 + count as u64;
        if end > self.sectors as u64 {
            return Err(AtaError::OutOfRange);
        }
        if !self.lba48 && end > LBA28_MAX as u64 + 1 {
            return Err(AtaError::OutOfRange);
        }

        let _chan = channel_lock(self.channel).lock();
        let _guard = self.lock.lock();
        if self.dma_ready() {
            match self.write_sectors_dma_locked(lba, count, data) {
                Ok(()) => return Ok(()),
                Err(e) => {
                    self.report_dma_failure("dma write", lba, count, e);
                    self.abort_dma_locked();
                    if self.reset_locked().is_err() {
                        return Err(e);
                    }
                    // Rewrite the whole request through PIO; the caller's
                    // buffer is unchanged and the same sectors are rewritten.
                }
            }
        }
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
            self.issue(cur, chunk, true)?;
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
        self.flush_locked()?;
        Ok(())
    }

    /// Flush the drive's write cache, with the same reset/retry policy.
    pub fn flush(&self) -> Result<(), AtaError> {
        if !self.present {
            return Err(AtaError::NotPresent);
        }
        let _chan = channel_lock(self.channel).lock();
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
        self.write_command(if self.lba48 { CMD_FLUSH_EXT } else { CMD_FLUSH });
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

    /// Program the task file and issue a read/write command.  The LBA48 task
    /// file is selected only when the drive supports it and the request needs
    /// more than 28 address bits.
    ///
    /// Device/Head is only written after the currently selected device is no
    /// longer BSY; writing it during a transfer is illegal in ATA and QEMU can
    /// drop the following command, leaving BSY set forever.  If the bus reads
    /// as absent (0x00/0xFF), select the target first so a slave probe does
    /// not make a present master unreachable.
    fn issue(&self, lba: u32, count: u8, write: bool) -> Result<(), AtaError> {
        if count == 0 {
            return Err(AtaError::BadRequest);
        }
        let lba64 = lba as u64;
        let lba48 = self.lba48 && (lba64 + count as u64) > (LBA28_MAX as u64 + 1);
        if !self.lba48 && (lba64 + count as u64) > (LBA28_MAX as u64 + 1) {
            return Err(AtaError::OutOfRange);
        }
        let st = self.status();
        if st != 0 && st != 0xFF && st & ST_BSY != 0 {
            self.wait_not_busy_probe()?;
        }
        self.select(if lba48 {
            0x40 | ((self.drive & 1) << 4)
        } else {
            self.drive_head(lba)
        });
        self.wait_not_busy_probe()?;
        if lba48 {
            // ATA-6 6.20: high-order bytes first, then the low bytes.  Each
            // write to a task-file register shifts the previous value into the
            // HOB, so this order leaves LBA3..5/count-high visible to the
            // command.
            self.write_reg(REG_FEATURES, 0);
            self.write_reg(REG_SECTOR_COUNT, 0); // HOB count high; chunks <= 128
            self.write_reg(REG_LBA0, (lba64 >> 24) as u8);
            self.write_reg(REG_LBA1, (lba64 >> 32) as u8);
            self.write_reg(REG_LBA2, (lba64 >> 40) as u8);
            self.write_reg(REG_FEATURES, 0);
            self.write_reg(REG_SECTOR_COUNT, count);
            self.write_reg(REG_LBA0, lba64 as u8);
            self.write_reg(REG_LBA1, (lba64 >> 8) as u8);
            self.write_reg(REG_LBA2, (lba64 >> 16) as u8);
        } else {
            self.write_reg(REG_FEATURES, 0);
            self.write_reg(REG_SECTOR_COUNT, count);
            self.write_reg(REG_LBA0, lba64 as u8);
            self.write_reg(REG_LBA1, (lba64 >> 8) as u8);
            self.write_reg(REG_LBA2, (lba64 >> 16) as u8);
        }
        self.write_command(match (write, lba48) {
            (false, false) => CMD_READ_PIO,
            (true, false) => CMD_WRITE_PIO,
            (false, true) => CMD_READ_PIO_EXT,
            (true, true) => CMD_WRITE_PIO_EXT,
        });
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

    // -- bus-master DMA ----------------------------------------------------

    fn read_sectors_dma_locked(
        &self,
        lba: u32,
        count: usize,
        out: &mut [u8],
    ) -> Result<(), AtaError> {
        let mut cur = lba;
        let mut pos = 0usize;
        let mut remaining = count;
        while remaining > 0 {
            let chunk = remaining.min(DMA_MAX_SECTORS);
            let bytes = chunk * SECTOR_SIZE;
            let entries = self.fill_prdt(bytes);
            self.dma_command(cur, chunk, false, entries)?;
            // Only copy after a successful command: a failed DMA read must
            // never leave partial engine data looking like valid output.
            unsafe {
                let mut dst = out.as_mut_ptr().add(pos);
                let mut left = bytes;
                for i in 0..entries {
                    let n = left.min(DMA_PAGE_BYTES);
                    core::ptr::copy_nonoverlapping(
                        self.dma_pages[i] as *const u8,
                        dst,
                        n,
                    );
                    dst = dst.add(n);
                    left -= n;
                }
            }
            cur += chunk as u32;
            pos += bytes;
            remaining -= chunk;
        }
        Ok(())
    }

    fn write_sectors_dma_locked(
        &self,
        lba: u32,
        count: usize,
        data: &[u8],
    ) -> Result<(), AtaError> {
        let mut cur = lba;
        let mut pos = 0usize;
        let mut remaining = count;
        while remaining > 0 {
            let chunk = remaining.min(DMA_MAX_SECTORS);
            let bytes = chunk * SECTOR_SIZE;
            self.load_bounce(&data[pos..pos + bytes], bytes);
            let entries = self.fill_prdt(bytes);
            self.dma_command(cur, chunk, true, entries)?;
            cur += chunk as u32;
            pos += bytes;
            remaining -= chunk;
        }
        self.flush_locked()
    }

    fn load_bounce(&self, src: &[u8], bytes: usize) {
        let mut off = 0usize;
        let mut left = bytes;
        let mut page = 0usize;
        while left > 0 {
            let n = left.min(DMA_PAGE_BYTES);
            unsafe {
                core::ptr::copy_nonoverlapping(
                    src.as_ptr().add(off),
                    self.dma_pages[page] as *mut u8,
                    n,
                );
            }
            off += n;
            left -= n;
            page += 1;
        }
    }

    /// Fill the PRDT for `bytes` (<= 64 KiB), one 4 KiB page per entry.
    ///
    /// Legacy BMIDE PRD entries carry the actual byte count (0 means 64 KiB),
    /// not AHCI's `length - 1`; bit 0 is reserved.  Every entry here is a whole
    /// page or a bounded tail, so no entry crosses a 64 KiB boundary.
    fn fill_prdt(&self, bytes: usize) -> usize {
        let entries = (bytes + DMA_PAGE_BYTES - 1) / DMA_PAGE_BYTES;
        debug_assert!(entries <= DMA_DATA_PAGES && entries > 0);
        let prdt = self.dma_prdt as *mut u8;
        let mut left = bytes;
        for i in 0..entries {
            let n = left.min(DMA_PAGE_BYTES);
            let eot = if i + 1 == entries { 1u32 << 31 } else { 0 };
            unsafe {
                core::ptr::write_volatile(
                    prdt.add(i * 8) as *mut u32,
                    self.dma_pages[i] as u32,
                );
                core::ptr::write_volatile(
                    prdt.add(i * 8 + 4) as *mut u32,
                    (n as u32 & 0xFFFF) | eot,
                );
            }
            left -= n;
        }
        entries
    }

    fn dma_command(
        &self,
        lba: u32,
        count: usize,
        write: bool,
        entries: usize,
    ) -> Result<(), AtaError> {
        if count == 0
            || count > DMA_MAX_SECTORS
            || entries == 0
            || entries > DMA_DATA_PAGES
        {
            return Err(AtaError::BadRequest);
        }
        let lba64 = lba as u64;
        let lba48 = self.lba48 && (lba64 + count as u64) > (LBA28_MAX as u64 + 1);
        let head = if lba48 {
            0x40 | ((self.drive & 1) << 4)
        } else {
            self.drive_head(lba)
        };
        let st = self.status();
        if st != 0 && st != 0xFF && st & ST_BSY != 0 {
            self.wait_not_busy_probe()?;
        }
        self.select(head);
        self.wait_not_busy_probe()?;

        // Program the PRDT and direction while the engine is stopped.  The
        // start bit is set only after the ATA command has asserted DRQ: that
        // makes the "engine observed active" and "device busy" states
        // unambiguous and avoids treating a not-yet-started command as a
        // completed transfer.
        let dir = if write { BM_CMD_WRITE } else { 0 };
        unsafe {
            outl(self.bm_base + BM_PRDT, self.dma_prdt as u32);
            outb(self.bm_base + BM_STATUS, BM_ST_CLEAR);
            outb(self.bm_base + BM_COMMAND, dir);
        }
        fence(Ordering::SeqCst);

        self.write_reg(REG_FEATURES, 0);
        if lba48 {
            self.write_reg(REG_SECTOR_COUNT, (count >> 8) as u8);
            self.write_reg(REG_LBA0, (lba64 >> 24) as u8);
            self.write_reg(REG_LBA1, (lba64 >> 32) as u8);
            self.write_reg(REG_LBA2, (lba64 >> 40) as u8);
            self.write_reg(REG_FEATURES, 0);
            self.write_reg(REG_SECTOR_COUNT, count as u8);
            self.write_reg(REG_LBA0, lba64 as u8);
            self.write_reg(REG_LBA1, (lba64 >> 8) as u8);
            self.write_reg(REG_LBA2, (lba64 >> 16) as u8);
        } else {
            self.write_reg(REG_SECTOR_COUNT, count as u8);
            self.write_reg(REG_LBA0, lba64 as u8);
            self.write_reg(REG_LBA1, (lba64 >> 8) as u8);
            self.write_reg(REG_LBA2, (lba64 >> 16) as u8);
        }
        self.write_command(match (write, lba48) {
            (false, false) => CMD_READ_DMA,
            (true, false) => CMD_WRITE_DMA,
            (false, true) => CMD_READ_DMA_EXT,
            (true, true) => CMD_WRITE_DMA_EXT,
        });
        self.delay_400ns();

        let mut st = self.status();
        if st == 0 || st == 0xFF {
            return Err(AtaError::NotPresent);
        }
        if st & ST_ERR != 0 {
            return Err(AtaError::DeviceError(self.read_reg(REG_ERROR)));
        }
        if st & ST_DF != 0 {
            return Err(AtaError::DeviceFault);
        }

        // A DMA command must assert DRQ (or at least BSY) before the engine is
        // started; otherwise there is nothing to transfer and starting would
        // leave the engine waiting until the timeout.
        let mut deadline = Deadline::new(IO_TIMEOUT_MS);
        while st & (ST_BSY | ST_DRQ) == 0 {
            if deadline.expired() {
                self.last_status.store(st, Ordering::Relaxed);
                return Err(AtaError::Timeout);
            }
            crate::block::poll_yield();
            let st2 = self.status();
            if st2 == 0 || st2 == 0xFF {
                return Err(AtaError::NotPresent);
            }
            if st2 & ST_ERR != 0 {
                return Err(AtaError::DeviceError(self.read_reg(REG_ERROR)));
            }
            if st2 & ST_DF != 0 {
                return Err(AtaError::DeviceFault);
            }
            st = st2;
        }

        if DMA_FAIL_ONCE && DMA_FAIL_INJECTED.swap(1, Ordering::Relaxed) == 0 {
            // Test-only: the drive has accepted the command and is waiting
            // for DMA.  Report a controller timeout so the caller runs the
            // real abort + SRST + PIO fallback against a live command.
            self.last_status.store(st, Ordering::Relaxed);
            return Err(AtaError::Timeout);
        }

        fence(Ordering::SeqCst);
        unsafe { outb(self.bm_base + BM_COMMAND, dir | BM_CMD_START) };

        while {
            let bm = unsafe { inb(self.bm_base + BM_STATUS) };
            let st = self.status();
            if bm & BM_ST_ERROR != 0 {
                self.last_status.store(st, Ordering::Relaxed);
                return Err(AtaError::DeviceError(self.read_reg(REG_ERROR)));
            }
            if st == 0 || st == 0xFF {
                return Err(AtaError::NotPresent);
            }
            if deadline.expired() {
                self.last_status.store(st, Ordering::Relaxed);
                return Err(AtaError::Timeout);
            }
            // Completion: the engine is idle and the drive has released both
            // BSY and DRQ.  EOT on the last PRDT entry is what clears BMIDEA.
            bm & BM_ST_ACTIVE != 0 || st & (ST_BSY | ST_DRQ) != 0
        } {
            crate::block::poll_yield();
        }

        // Stop the engine and clear error/interrupt latches; EOT on the last
        // PRDT entry is what made the engine clear BMIDEA above.
        unsafe {
            outb(self.bm_base + BM_COMMAND, 0);
            outb(self.bm_base + BM_STATUS, BM_ST_CLEAR);
        }
        fence(Ordering::SeqCst);

        let st = self.status();
        if st & ST_ERR != 0 {
            return Err(AtaError::DeviceError(self.read_reg(REG_ERROR)));
        }
        if st & ST_DF != 0 {
            return Err(AtaError::DeviceFault);
        }

        let flag = if write {
            &self.dma_first_write
        } else {
            &self.dma_first_read
        };
        if flag.swap(1, Ordering::Relaxed) == 0 {
            crate::kprintln!(
                "  ata{}{}: first DMA {} ok (lba={}, {} sectors)",
                self.channel,
                if self.drive == 0 { 'm' } else { 's' },
                if write { "write" } else { "read" },
                lba,
                count
            );
        }
        if lba48 && self.dma_first_lba48.swap(1, Ordering::Relaxed) == 0 {
            crate::kprintln!(
                "  ata{}{}: first LBA48 DMA {} ok (lba={}, {} sectors)",
                self.channel,
                if self.drive == 0 { 'm' } else { 's' },
                if write { "write" } else { "read" },
                lba,
                count
            );
        }
        Ok(())
    }

    /// Stop the engine and clear its latches after a failed command.
    fn abort_dma_locked(&self) {
        if !self.dma_ok {
            return;
        }
        unsafe {
            outb(self.bm_base + BM_COMMAND, 0);
            outb(self.bm_base + BM_STATUS, BM_ST_CLEAR);
        }
    }

    fn report_dma_failure(&self, op: &str, lba: u32, count: usize, e: AtaError) {
        self.report_error(op, lba, count, e);
        let n = self.dma_failures.fetch_add(1, Ordering::Relaxed) + 1;
        if n == DMA_FAILURE_LIMIT {
            crate::kprintln!(
                "  ata{}{}: DMA failed {} times; continuing with PIO only",
                self.channel,
                if self.drive == 0 { 'm' } else { 's' },
                DMA_FAILURE_LIMIT
            );
        }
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

/// Find the legacy IDE controller's PCI bus-master function.
///
/// The controller normally sits on bus 0 (PIIX3/ICH), but scanning buses 0..3
/// also covers one bridge level without the cost of a full 256-bus walk.
/// PIIX3-class controllers expose the bus-master BAR4 even when the legacy
/// command BARs read as zero, so a matching command BAR is a preference, not a
/// requirement.  Returns the device and the channel's 8-byte register window.
fn find_ide_bm(channel: u8) -> Option<(PciDevice, u16)> {
    let mut fallback: Option<(PciDevice, u16)> = None;
    let cmd_bar = if channel == 0 { 0 } else { 2 };
    for bus in 0..=3u8 {
        for dev in 0..32u8 {
            for func in 0..8u8 {
                let vendor = pci::read16(bus, dev, func, 0x00);
                if vendor == 0xFFFF {
                    continue;
                }
                let class = pci::read8(bus, dev, func, 0x0B);
                let subclass = pci::read8(bus, dev, func, 0x0A);
                let prog_if = pci::read8(bus, dev, func, 0x09);
                if class != 0x01 || subclass != 0x01 || prog_if & 0x80 == 0 {
                    continue;
                }
                let mut d = PciDevice::empty();
                d.bus = bus;
                d.dev = dev;
                d.func = func;
                d.vendor = vendor;
                d.device = pci::read16(bus, dev, func, 0x02);
                d.class = class;
                d.subclass = subclass;
                d.prog_if = prog_if;
                let Some(bm_port) = pci::io_bar(&d, 4) else {
                    continue;
                };
                // BAR4 is a 16-byte window (two 8-byte channels); reject a
                // port whose second channel would wrap the 16-bit I/O space.
                if bm_port > 0xFFFF - 16 {
                    continue;
                }
                let bm_base = bm_port + channel as u16 * 8;
                let matches_legacy = pci::io_bar(&d, cmd_bar) == Some(if channel == 0 { 0x1F0 } else { 0x170 });
                if matches_legacy {
                    return Some((d, bm_base));
                }
                if fallback.is_none() {
                    fallback = Some((d, bm_base));
                }
            }
        }
    }
    fallback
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
        let end = start_lba as u64 + blocks as u64 * 8;
        // LBA28 drives are already capped at 2^28 sectors by `Ata::probe`;
        // LBA48 drives may expose a partition above the old LBA28 limit.
        if end > ata.sector_count() as u64 {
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
